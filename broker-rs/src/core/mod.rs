//! 唯一的核心事件循环。
//!
//! - core 串行持有连接、认领、线程记录、在途计数、空闲计时和关闭阶段。
//! - **core 不 await 任何外部 I/O**：发给 app-server 的请求、写客户端、关闭子进程，都只是投出去，
//!   结果以 [`CoreMsg`] 回到同一个邮箱。处理一条消息期间不让出，因此不存在「await 回来状态已变」的问题。
//! - 所有输入只有一个入口：客户端连接事件、app-server 事件、回包、关闭进度，都进同一个邮箱，按到达顺序处理。
//! - 客户端请求的回包与认领无关：转发时登记 (连接, 客户端 id)，回包一定送回原连接（连接还在的话）。

use crate::i18n::tr;
use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::appserver::{AppError, AppEvent, AppHandle, ServerInfo};
use crate::claim::{
    self, Action, ClaimToken, ClientRequest, Event, Machine, RequestContext, TimerKind,
};
use crate::ipc::server::{AcceptControl, CloseReason, ConnEvent, ConnId, WriterCmd};
use crate::proto::{self, code, Incoming};
use crate::runs::RunTimer;
use crate::store::{DrainReport, Loaded, StoreEvent, StoreHandle};

mod routing;
#[cfg(test)]
mod tests;

/// broker 私有扩展协议版本。
pub const PROTOCOL_VERSION: u64 = 1;

/// 上游 initialize 回包的 userAgent，黑盒测试逐字断言。
pub const USER_AGENT: &str = "cxb-broker";

/// 关闭连接前最多等多久让它写完（上游 1334–1337 行）。
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// 共享关闭的 settling 与停止等待各自最多持续多久（上游 1291–1309 行）。
const SHUTDOWN_SETTLE_WAIT: Duration = Duration::from_secs(5);
const SHUTDOWN_STOP_WAIT: Duration = Duration::from_secs(5);

/// 旧私有 app-server 是否已退出，每隔多久查一次。
const OLD_INSTANCE_POLL: Duration = Duration::from_secs(2);

/// 进入 core 邮箱的全部消息。
#[derive(Debug)]
pub enum CoreMsg {
    /// 客户端连接层的事件。
    Conn(ConnEvent),
    /// app-server 发来的事件，包括 core 所发请求的回包（[`AppEvent::Reply`]）；读入的消息彼此保持读入顺序。
    App(AppEvent),
    /// 带认领代号的下一拍检查与吸收判定重试。
    ClaimTimer {
        token: ClaimToken,
        kind: TimerKind,
    },
    /// 转发超时核对转发编号和独立代号，避免旧计时器误结算。
    ForwardTimer {
        forward_id: String,
        generation: u64,
    },
    BreakerProbeTimer {
        generation: u64,
    },
    /// 关闭流程中，app-server 已关闭（或已放弃等待）。
    AppServerClosed,
    /// 关闭流程中，连接已排空（或等满 2 秒）。
    ConnectionsDrained,
    Store(StoreEvent),
    RunsDeadline,
    StoreDrained(DrainReport),
    /// 共享关闭的 settling 或停止等待期满（只在仍处于该阶段时生效）。
    ShutdownWaitDeadline(ShutdownWait),
    /// 看门狗探针（[`crate::watchdog`]）：处理到即记下 core 仍在前进。
    WatchdogProbe(u64),
    /// 经安全阀计数的 app-server 消息；守卫在处理完、或消息随邮箱丢弃时扣回。
    AppIn {
        event: AppEvent,
        inflight: crate::watchdog::Inflight,
    },
    /// 会话文件读取（[`claim::Action::ReadRollout`]）在阻塞线程上读完。
    RolloutRead {
        id: u64,
        thread: String,
        conn_epoch: u64,
        result: Result<crate::rollout::RolloutChunk, crate::rollout::RolloutError>,
    },
    /// 主动推送投递完成；只携带固定失败分类。
    NotifyDone {
        run_id: String,
        seq: u64,
        outcome: Result<(), crate::notify::DeliverFailure>,
    },
    /// 进程外部的正常关闭请求（Unix 信号；不参与客户端协议）。
    ShutdownRequested,
}

/// 共享关闭的等待阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownWait {
    /// 等 settling 定案。
    Settle,
    /// 等自有 turn 的暂停与中断回包。
    StopOwn,
}

/// core 的静态配置。
#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub idle_timeout: Duration,
    pub server: ServerInfo,
    pub workspace: std::path::PathBuf,
}

#[derive(Debug)]
struct Conn {
    writer: mpsc::UnboundedSender<WriterCmd>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    /// 关闭中：已拒绝新连接、已让客户端连接收尾，正在关 app-server。
    ShuttingDown {
        exit_code: i32,
        app_closed: bool,
        drained: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownStage {
    /// 第 2、3 步（共享专用）：认领仍在，邮箱照常处理；见 `claim::shutdown`。
    Waiting(ShutdownWait),
    Collecting,
    Draining,
    Closing,
}

pub struct Core {
    config: CoreConfig,
    app: AppHandle,
    /// 自己邮箱的发送端：投出去的异步操作完成后把结果投回来。
    mailbox: mpsc::UnboundedSender<CoreMsg>,
    accept: Option<AcceptControl>,
    conns: HashMap<ConnId, Conn>,
    machine: Machine,
    /// 已发给 app-server、尚未回包的请求：编号 → 发起时的上下文（空闲判定和 ifIdle 也看它）。
    pending_app: HashMap<u64, RequestContext>,
    late_app: std::collections::VecDeque<(u64, RequestContext, Instant)>,
    forward_timers: HashMap<(String, u64), tokio::task::AbortHandle>,
    probe_timer: Option<(u64, tokio::task::AbortHandle)>,
    store: Option<StoreHandle>,
    /// 写入任务终态后只保留句柄用于状态查询和排盘，不再投递写入。
    store_terminal: bool,
    loaded: Loaded,
    epoch: u64,
    survives_parent_job: bool,
    /// 外层 Job 的检测依据（[`crate::job::ParentJob`]），health 原样返回。
    parent_job_evidence: Value,
    progress_timers: HashMap<String, (u64, tokio::task::AbortHandle)>,
    /// 在途推送任务；句柄只用于关闭期限兜底，投递结果仍以邮箱事件为准。
    notify_tasks: HashMap<u64, (String, tokio::task::AbortHandle)>,
    /// 带键的可撤销计时（见 `claim::TimerKey`）：同键只保留一个，记登记时的 kind 以便到期时认领。
    keyed_timers: HashMap<claim::TimerKey, (TimerKind, tokio::task::AbortHandle)>,
    daily_timer: Option<tokio::task::AbortHandle>,
    runs_deadline: Option<tokio::task::AbortHandle>,
    shutdown_wait_timer: Option<tokio::task::AbortHandle>,
    /// 看门狗与入站积压计数；测试与未接看门狗时为 None。
    health: Option<std::sync::Arc<crate::watchdog::Health>>,
    shutdown_stage: Option<ShutdownStage>,
    app_disconnected: bool,
    #[cfg(test)]
    fixed_clock: Option<crate::claim::Clock>,
    next_tag: u64,
    last_activity: Instant,
    /// 单调时钟的起点，`Clock.mono_ms` 从这里起算。
    started: Instant,
    phase: Phase,
}

/// 上一个 broker 被强杀后，它的私有 app-server 要先清理再退出，新 broker 启动时可能还在。
/// 新 broker 不是它的父进程，收不到退出通知，只能定期查；查到确切退出才报告，否则归档、删除会一直等下去。
async fn report_old_instance_exits(
    mut pending: Vec<crate::store::lifecycle::Instance>,
    mailbox: mpsc::UnboundedSender<CoreMsg>,
) {
    while !pending.is_empty() {
        tokio::time::sleep(OLD_INSTANCE_POLL).await;
        let checked = tokio::task::spawn_blocking(move || {
            pending
                .into_iter()
                .partition::<Vec<_>, _>(crate::store::lifecycle::instance_exited)
        })
        .await;
        let (exited, running) = match checked {
            Ok(checked) => checked,
            Err(error) => {
                tracing::warn!(%error, "查询旧 app-server 是否退出时出错，不再继续查");
                return;
            }
        };
        pending = running;
        for instance in exited {
            let event = AppEvent::PrivateInstanceExited { instance };
            if mailbox.send(CoreMsg::App(event)).is_err() {
                return;
            }
        }
    }
}

impl Core {
    pub fn new(
        config: CoreConfig,
        app: AppHandle,
        mailbox: mpsc::UnboundedSender<CoreMsg>,
        accept: AcceptControl,
    ) -> Self {
        let mut machine = Machine::new(config.server.is_shared());
        // 生产接线已完成：可信输入、预算准入、异步读取、终态及取消共用同一状态机。
        assert!(
            machine.enable_convergence(crate::claim::converge::ConvergenceReadiness {
                trusted_inputs: true,
                budget_admission: true,
                asynchronous_results: true,
                terminal_mapping: true,
                cancellation_verified: true,
            })
        );
        Self {
            machine,
            config,
            app,
            mailbox,
            accept: Some(accept),
            conns: HashMap::new(),
            pending_app: HashMap::new(),
            late_app: std::collections::VecDeque::new(),
            forward_timers: HashMap::new(),
            probe_timer: None,
            store: None,
            store_terminal: false,
            loaded: Loaded::default(),
            epoch: 0,
            survives_parent_job: false,
            parent_job_evidence: Value::Null,
            progress_timers: HashMap::new(),
            notify_tasks: HashMap::new(),
            keyed_timers: HashMap::new(),
            daily_timer: None,
            runs_deadline: None,
            shutdown_wait_timer: None,
            health: None,
            shutdown_stage: None,
            app_disconnected: false,
            #[cfg(test)]
            fixed_clock: None,
            next_tag: 0,
            last_activity: Instant::now(),
            started: Instant::now(),
            phase: Phase::Running,
        }
    }

    /// 工作区标识（数据目录名里的哈希），gd_ 编号用。
    pub fn with_workspace_key(mut self, key: String) -> Self {
        self.machine.workspace_key = key;
        self
    }

    pub fn with_store(mut self, store: Option<StoreHandle>, mut loaded: Loaded) -> Self {
        if store.is_none() && loaded.lifecycle.is_none() {
            loaded.lifecycle = Some(Err(tr(
                "存储初始化失败，无法核实旧生命周期记录",
                "Storage initialization failed, so old lifecycle records cannot be verified",
            )
            .into()));
        }
        self.epoch = loaded.epoch;
        self.machine.runs.epoch = loaded.epoch;
        self.store = store;
        self.loaded = loaded;
        self
    }

    pub fn with_health(mut self, health: std::sync::Arc<crate::watchdog::Health>) -> Self {
        self.health = Some(health);
        self
    }

    pub fn with_parent_job(mut self, parent_job: &crate::job::ParentJob) -> Self {
        self.survives_parent_job = parent_job.survives;
        self.parent_job_evidence = parent_job.evidence.clone();
        self
    }

    fn restore(&mut self) {
        let loaded = std::mem::take(&mut self.loaded);
        let lifecycle = loaded.lifecycle.unwrap_or_else(|| Ok(Default::default()));
        let old_instances = lifecycle
            .as_ref()
            .map(crate::store::lifecycle::unfinished_instances)
            .unwrap_or_default();
        if !old_instances.is_empty() {
            tokio::spawn(report_old_instance_exits(
                old_instances,
                self.mailbox.clone(),
            ));
        }
        self.machine.lifecycle_restore(lifecycle);
        self.dispatch(Event::Restore {
            index: loaded.index,
            runs: loaded.runs,
            inbox: loaded.inbox,
        });
    }

    /// 运行到关闭完成，返回进程退出码。
    pub async fn run(mut self, mut inbox: mpsc::UnboundedReceiver<CoreMsg>) -> i32 {
        self.restore();
        loop {
            if let Phase::ShuttingDown {
                exit_code,
                app_closed: true,
                drained: true,
            } = self.phase
            {
                if let Some(accept) = self.accept.take() {
                    accept.stop().await;
                }
                return exit_code;
            }
            let idle_deadline = (self.phase == Phase::Running)
                .then(|| self.last_activity + self.config.idle_timeout);
            tokio::select! {
                biased;
                msg = inbox.recv() => match msg {
                    Some(msg) => self.handle(msg),
                    // 发送端至少还有 self.mailbox，正常不会走到这里。
                    None => self.begin_shutdown(1),
                },
                () = sleep_until_opt(idle_deadline) => self.on_idle_deadline(),
            }
        }
    }

    fn handle(&mut self, msg: CoreMsg) {
        match msg {
            CoreMsg::Store(StoreEvent::ThreadsWritten { version, error }) => {
                self.machine.threads_written(version, error);
            }
            CoreMsg::Store(StoreEvent::Superseded { file }) => {
                self.store_terminal = true;
                tracing::error!(%file, "状态文件已由更新的 broker 接管，正常关闭");
                self.begin_shutdown(0);
            }
            CoreMsg::Store(StoreEvent::WriterDied { reason }) => {
                self.store_terminal = true;
                tracing::error!(%reason, "存储写入任务退出，降级继续服务");
            }
            CoreMsg::RunsDeadline => self.finalize_shutdown(),
            CoreMsg::ShutdownRequested => self.begin_shutdown(0),
            CoreMsg::StoreDrained(report) => {
                if self.shutdown_stage == Some(ShutdownStage::Draining) {
                    if !report.abandoned.is_empty() {
                        tracing::warn!(abandoned = ?report.abandoned, "关闭时放弃未写成功的文件");
                    }
                    self.close_transports();
                }
            }
            CoreMsg::Conn(ev) => self.on_conn_event(ev),
            CoreMsg::NotifyDone {
                run_id,
                seq,
                outcome,
            } => {
                self.notify_tasks.remove(&seq);
                self.dispatch(Event::NotifyDone {
                    run_id,
                    seq,
                    outcome,
                });
            }
            CoreMsg::RolloutRead {
                id,
                thread,
                conn_epoch,
                result,
            } => {
                self.dispatch(Event::RolloutRead {
                    id,
                    thread,
                    conn_epoch,
                    result,
                });
            }
            CoreMsg::BreakerProbeTimer { generation } => {
                if self
                    .probe_timer
                    .as_ref()
                    .is_some_and(|(current, _)| *current == generation)
                {
                    self.probe_timer = None;
                }
                self.dispatch(Event::BreakerProbeTimer { generation });
            }
            CoreMsg::App(ev) => self.on_app_event(ev),
            CoreMsg::AppIn { event, inflight } => {
                self.on_app_event(event);
                drop(inflight);
            }
            CoreMsg::WatchdogProbe(seq) => {
                if let Some(health) = &self.health {
                    health.ack(seq);
                }
            }
            CoreMsg::ClaimTimer { token, kind } => {
                match &kind {
                    TimerKind::Run(RunTimer::ProgressFlush { run_id, generation }) => {
                        if self
                            .progress_timers
                            .get(run_id)
                            .is_some_and(|(g, _)| g == generation)
                        {
                            self.progress_timers.remove(run_id);
                        }
                    }
                    TimerKind::Run(RunTimer::DailyCleanup) => {
                        self.daily_timer = None;
                    }
                    _ => {
                        if let Some(key) = kind.key(&token) {
                            if self
                                .keyed_timers
                                .get(&key)
                                .is_some_and(|(registered, _)| *registered == kind)
                            {
                                self.keyed_timers.remove(&key);
                            }
                        }
                    }
                }
                self.dispatch(Event::Timer { token, kind });
            }
            CoreMsg::ForwardTimer {
                forward_id,
                generation,
            } => self.dispatch(Event::ForwardTimeout {
                forward_id,
                generation,
            }),
            CoreMsg::AppServerClosed => {
                if let Phase::ShuttingDown { app_closed, .. } = &mut self.phase {
                    *app_closed = true;
                }
            }
            CoreMsg::ConnectionsDrained => {
                if let Phase::ShuttingDown { drained, .. } = &mut self.phase {
                    *drained = true;
                }
            }
            CoreMsg::ShutdownWaitDeadline(wait) => {
                if self.shutdown_stage == Some(ShutdownStage::Waiting(wait)) {
                    tracing::warn!(?wait, "关闭等待期满，继续下一步");
                    self.shutdown_wait_over(wait);
                }
            }
        }
        self.advance_shutdown_wait();
        if self.shutdown_stage == Some(ShutdownStage::Collecting) && !self.results_pending() {
            self.finalize_shutdown();
        }
    }

    // ─── 客户端连接 ─────────────────────────────────────────────────────

    fn on_conn_event(&mut self, ev: ConnEvent) {
        match ev {
            ConnEvent::Connected { conn, writer } => {
                if self.phase != Phase::Running {
                    // 关闭开始前已接入、但事件晚于关闭到达的连接：直接让它收尾。
                    let _ = writer.send(WriterCmd::Close { done: None });
                    return;
                }
                self.touch();
                self.conns.insert(conn, Conn { writer });
                self.dispatch(Event::Connected { conn });
            }
            ConnEvent::Message { conn, message } => {
                if !self.conns.contains_key(&conn) {
                    return;
                }
                self.touch();
                match message {
                    Ok(value) => self.on_client_message(conn, value),
                    Err(reason) => self.send(conn, &proto::parse_error(reason)),
                }
            }
            ConnEvent::Closed { conn, reason } => {
                if reason == CloseReason::Overflow {
                    tracing::warn!(conn, "客户端缓冲超过上限，已断开");
                }
                // 丢掉写端：写任务随之结束，管道句柄关闭。
                self.conns.remove(&conn);
                self.dispatch(Event::Disconnected { conn });
            }
        }
    }

    fn on_client_message(&mut self, conn: ConnId, value: Value) {
        match Incoming::classify(value) {
            Incoming::Request { id, method, params } => {
                self.on_client_request(conn, id, method, params)
            }
            // 只吞掉 initialized；其余客户端通知一律忽略（上游 1648–1651、1727–1730 行）。
            Incoming::Notification { method, params } if method == "$/cancelRequest" => {
                if let Some(id) = params.as_ref().and_then(|p| p.get("id")) {
                    self.machine.lifecycle_cancel(conn, id);
                }
            }
            Incoming::Notification { method, .. } => {
                tracing::debug!(conn, %method, "忽略客户端通知");
            }
            Incoming::Response { id, result, error } => {
                self.dispatch(Event::ForwardResponse {
                    conn,
                    id,
                    result,
                    error,
                });
            }
            Incoming::Invalid(v) => {
                tracing::debug!(conn, bytes = v.to_string().len(), "忽略不合规范的消息")
            }
        }
    }

    fn on_client_request(
        &mut self,
        conn: ConnId,
        id: Value,
        method: String,
        params: Option<Value>,
    ) {
        match method.as_str() {
            "initialize" => {
                let mut result = json!({
                    "userAgent": USER_AGENT,
                    // 整个 broker 永远不忙；同线程冲突按请求回 -32001。
                    "busy": false,
                    "server": self.config.server,
                });
                let cxb = params
                    .as_ref()
                    .and_then(|p| p.get("capabilities"))
                    .and_then(|c| c.get("cxb"))
                    .is_some_and(|c| !c.is_null());
                if cxb {
                    result["brokerVersion"] = json!(env!("CARGO_PKG_VERSION"));
                    result["protocolVersion"] = json!(PROTOCOL_VERSION);
                    result["epoch"] = json!(self.epoch);
                } else if let Some(server) = result["server"].as_object_mut() {
                    // `via` 是上游没有的字段，按协议版本门控只给 cxb 连接；health 不受门控。
                    server.remove("via");
                }
                self.send(conn, &proto::response_ok(id, result));
                self.dispatch(Event::Initialized { conn, cxb });
            }
            "broker/health" => self.health(conn, id),
            "broker/shutdown" => {
                let if_idle = params
                    .as_ref()
                    .and_then(|p| p.get("ifIdle"))
                    .and_then(Value::as_bool)
                    == Some(true);
                if if_idle && self.is_busy() {
                    let err = proto::error_object(
                        code::THREAD_BUSY,
                        "A turn is running on this broker.",
                        None,
                    );
                    self.send(conn, &proto::response_err(id, err));
                    return;
                }
                self.send(conn, &proto::response_ok(id, json!({})));
                self.begin_shutdown(0);
            }
            _ => {
                let mut params = params;
                let notify = match routing::extract_notify_input(&method, &mut params) {
                    Ok(notify) => notify,
                    Err(()) => {
                        self.send(
                            conn,
                            &proto::response_err(
                                id,
                                proto::error_object(
                                    -32602,
                                    tr("扩展请求参数不合法或超出大小上限", "The extension request's parameters are invalid or too large"),
                                    None,
                                ),
                            ),
                        );
                        return;
                    }
                };
                let run_id = routing::run_id_for(&method, &params);
                self.dispatch(Event::ClientRequest {
                    request: ClientRequest {
                        conn,
                        id,
                        method,
                        params,
                    },
                    run_id,
                    notify: notify.map(crate::notify::registry::NotifyInputValue),
                });
            }
        }
    }

    /// 把请求发给 app-server。回包以 [`AppEvent::Reply`] 和通知走同一条通道，与读入的通知保持
    /// 读入顺序进邮箱，再凭编号找回发起时的上下文。客户端事件、计时器与 app-server
    /// 消息之间没有线上顺序可言，各处按 claim_id 和状态核对，不依赖它们的先后。
    fn forward_request(&mut self, context: RequestContext) {
        self.next_tag += 1;
        let tag = self.next_tag;
        // 上游转发时缺省 params 为 {}。
        let sent = if context.method.starts_with("thread/backgroundTerminals/") {
            self.app.inner.request_ordered(
                &context.method,
                context.params.clone(),
                Some(5_000),
                tag,
            )
        } else {
            self.app.request_ordered(
                &context.method,
                Some(context.params.clone().unwrap_or_else(|| json!({}))),
                tag,
            )
        };
        if let Some(thread) = context
            .params
            .as_ref()
            .and_then(|p| p.get("threadId"))
            .and_then(Value::as_str)
            .or_else(|| context.token.as_ref().map(|token| token.thread_id.as_str()))
        {
            if !matches!(context.operation, claim::Operation::Lifecycle { .. }) {
                self.machine.purge_inflight.insert(tag, thread.to_owned());
            }
        }
        self.pending_app.insert(tag, context);
        if let Err(error) = sent {
            // 连接已关闭：失败也投回邮箱，与正常回包走同一条路径，不在这里重入状态机。
            let _ = self.mailbox.send(CoreMsg::App(AppEvent::Reply {
                tag,
                result: Err(error),
            }));
        }
    }

    fn on_app_reply(&mut self, tag: u64, result: Result<Value, AppError>) {
        self.machine.purge_inflight.remove(&tag);
        if matches!(
            &result,
            Ok(_)
                | Err(AppError::Rpc { .. }
                    | AppError::OversizeResult { .. }
                    | AppError::OversizeError { .. })
        ) {
            self.dispatch(Event::AppResponsive);
        }
        let Some(mut context) = self.pending_app.remove(&tag) else {
            tracing::warn!(tag, "收到未登记的 app-server 回包编号，忽略");
            return;
        };
        context.oversize = oversize_kind(&result);
        if matches!(&result, Err(AppError::Closed(_))) {
            self.dispatch(Event::TransportFailed {
                context,
                error: app_result(result).unwrap_err(),
            });
        } else {
            self.dispatch(Event::Reply {
                context,
                result: app_result(result),
            });
        }
    }

    fn on_timeout(&mut self, tag: u64, error: AppError, deadline: std::time::Instant) {
        let Some(context) = self.pending_app.remove(&tag) else {
            return;
        };
        if matches!(context.operation, claim::Operation::ResultRead(_)) {
            self.machine.purge_inflight.remove(&tag);
            self.app.inner.forget_timeout(tag);
            // 本地超时没有服务器存活证据，不能走会恢复熔断状态的 Reply 入口。
            self.dispatch(Event::TransportFailed {
                context,
                error: app_result(Err(error)).unwrap_err(),
            });
            return;
        }
        self.late_app
            .push_back((tag, context.clone(), Instant::from_std(deadline)));
        self.dispatch(Event::TimedOut {
            tag,
            deadline,
            context,
            error: app_result(Err(error)).unwrap_err(),
        });
    }

    fn forget_late(&mut self, tag: u64) {
        self.machine.purge_inflight.remove(&tag);
        self.app.inner.forget_timeout(tag);
        if let Some(index) = self.late_app.iter().position(|(got, _, _)| *got == tag) {
            let (_, context, _) = self.late_app.remove(index).unwrap();
            self.dispatch(Event::LateDiscarded { context });
        }
    }

    /// RPC 登记表满而挤出最旧一条：线上回包不再交付，但原截止时刻仍有效，
    /// 由状态机决定哪些状态要保留到原截止（例如结果未知的 goal 写入屏障）。
    fn evict_late(&mut self, tag: u64) {
        self.machine.purge_inflight.remove(&tag);
        if let Some(index) = self.late_app.iter().position(|(got, _, _)| *got == tag) {
            let (_, context, deadline) = self.late_app.remove(index).unwrap();
            self.dispatch(Event::LateEvicted {
                context,
                deadline: deadline.into_std(),
            });
        }
    }

    fn on_late_reply(&mut self, tag: u64, result: Result<Value, AppError>) {
        if !matches!(
            &result,
            Ok(_)
                | Err(AppError::Rpc { .. }
                    | AppError::OversizeResult { .. }
                    | AppError::OversizeError { .. })
        ) {
            return;
        }
        self.dispatch(Event::AppResponsive);
        if let Some(index) = self.late_app.iter().position(|(got, _, _)| *got == tag) {
            self.machine.purge_inflight.remove(&tag);
            let (_, mut context, _) = self.late_app.remove(index).unwrap();
            context.oversize = oversize_kind(&result);
            // 入站与 RPC 的截止事件同序；邮箱处理延迟不能改变 RPC 已接收的回包效力。
            if matches!(result, Err(AppError::Closed(_)))
                && matches!(context.operation, claim::Operation::Lifecycle { .. })
            {
                self.dispatch(Event::TransportFailed {
                    context,
                    error: app_result(result).unwrap_err(),
                });
            } else {
                self.dispatch(Event::LateReply {
                    context,
                    result: app_result(result),
                });
            }
        }
    }

    // ─── app-server 事件 ───────────────────────────────────────────────

    fn on_app_event(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::ObservationGap { thread, .. } => {
                self.dispatch(Event::ObservationGap { thread });
            }
            AppEvent::Responsive => {
                self.touch();
                self.dispatch(Event::AppResponsive);
            }
            AppEvent::PrivateInstanceExited { instance } => {
                self.dispatch(Event::PrivateInstanceExited { instance });
            }
            AppEvent::TimedOut {
                tag,
                error,
                deadline,
            } => self.on_timeout(tag, error, deadline),
            AppEvent::LateDiscarded { tag } => self.forget_late(tag),
            AppEvent::LateEvicted { tag } => self.evict_late(tag),
            AppEvent::LateReply { tag, result } => self.on_late_reply(tag, result),
            AppEvent::Notification { method, params } => {
                self.touch();
                self.dispatch(Event::Notification { method, params });
            }
            AppEvent::ServerRequest { id, method, params } => {
                self.touch();
                let forward_id = loop {
                    let candidate = routing::forward_id();
                    if !self.machine.requests.pending.contains_key(&candidate)
                        && !self
                            .machine
                            .claims
                            .values()
                            .any(|c| c.held_requests.iter().any(|r| r.forward_id == candidate))
                    {
                        break candidate;
                    }
                };
                self.dispatch(Event::ServerRequest {
                    id,
                    forward_id,
                    method,
                    params,
                });
            }
            AppEvent::Reply { tag, result } => self.on_app_reply(tag, result),
            AppEvent::ReplyWritten { op, outcome } => {
                self.dispatch(Event::AppReplyWritten { op, outcome })
            }
            AppEvent::Closed { reason } => {
                // 断开前派出的读取不能在关闭期间继续配对。
                self.dispatch(Event::ObservationGap { thread: None });
                self.app_disconnected = true;
                if self.phase == Phase::Running {
                    tracing::error!(%reason, "app-server 意外退出，broker 关闭");
                    eprintln!(
                        "{}",
                        tr(
                            "[cxb-broker] app-server 意外退出，正在关闭",
                            "[cxb-broker] app-server exited unexpectedly; shutting down"
                        )
                    );
                    self.begin_shutdown(1);
                } else if self.shutdown_stage == Some(ShutdownStage::Collecting) {
                    self.finalize_shutdown();
                }
            }
        }
    }

    // ─── 空闲与关闭 ─────────────────────────────────────────────────────

    fn touch(&mut self) {
        self.last_activity = Instant::now();
    }

    /// 空闲判定：活动认领与在途请求阻止空闲退出。
    fn is_busy(&self) -> bool {
        if self.machine.lifecycle_busy() {
            return true;
        }
        // 结果补读与释放后的自动退订都是内部收尾，不代表有 turn 在跑；关闭会断开连接，不必等它们回包。
        self.pending_app.values().any(|c| {
            !matches!(
                c.operation,
                claim::Operation::ResultRead(_) | claim::Operation::Unsubscribe
            )
        }) || !self.machine.claims.is_empty()
            || !self.machine.requests.pending.is_empty()
            || self.machine.stops_busy()
            || self.machine.tree_busy(None)
            || self.machine.app_server_unresponsive
            || self.machine.inbox_busy()
            || self.machine.watched_results_pending()
    }

    /// `broker/health`：storage 取 [`StoreHandle::status`]，没有 store 时为 degraded。
    fn health(&mut self, conn: ConnId, id: Value) {
        let storage = if !self.store_terminal
            && self.machine.lifecycle.degraded.is_none()
            && self
                .store
                .as_ref()
                .is_some_and(|s| s.status() == crate::store::StorageStatus::Ok)
        {
            "ok"
        } else {
            "degraded"
        };
        let inbox_pending = self.machine.inbox_pending_total();
        let pending = self.machine.requests.pending.len() + inbox_pending;
        self.send(conn, &proto::response_ok(id, json!({
            "brokerVersion":env!("CARGO_PKG_VERSION"),"protocolVersion":PROTOCOL_VERSION,"epoch":self.epoch,
            "server":self.config.server,"workspace":self.config.workspace,"claims":self.machine.claims.len(),"pending":pending,
            "uptimeMs":self.started.elapsed().as_millis() as u64,"survivesParentJob":self.survives_parent_job,"parentJob":self.parent_job_evidence,"storage":storage,"storageReason":self.machine.lifecycle.degraded
        })));
    }

    fn on_idle_deadline(&mut self) {
        if self.is_busy() {
            self.touch();
            return;
        }
        tracing::info!("空闲超时，broker 关闭");
        eprintln!(
            "{}",
            tr(
                "[cxb-broker] 空闲超时，正在关闭",
                "[cxb-broker] Idle timeout; shutting down"
            )
        );
        self.begin_shutdown(0);
    }

    /// 先拒绝新连接；共享服务器先等 settling 与自有 turn 停止（[`ShutdownStage::Waiting`]），再进入收尾。
    fn begin_shutdown(&mut self, exit_code: i32) {
        if self.phase != Phase::Running {
            return;
        }
        self.phase = Phase::ShuttingDown {
            exit_code,
            app_closed: false,
            drained: false,
        };
        if let Some(accept) = &self.accept {
            accept.refuse_new();
        }
        if self.machine.shared && !self.app_disconnected {
            self.dispatch(Event::ShutdownBegin);
            self.enter_shutdown_wait(ShutdownWait::Settle);
        } else {
            self.enter_collecting();
        }
    }

    fn enter_shutdown_wait(&mut self, wait: ShutdownWait) {
        self.shutdown_stage = Some(ShutdownStage::Waiting(wait));
        if wait == ShutdownWait::StopOwn {
            self.dispatch(Event::ShutdownStopOwn);
        }
        let limit = match wait {
            ShutdownWait::Settle => SHUTDOWN_SETTLE_WAIT,
            ShutdownWait::StopOwn => SHUTDOWN_STOP_WAIT,
        };
        let mailbox = self.mailbox.clone();
        if let Some(timer) = self.shutdown_wait_timer.replace(
            tokio::spawn(async move {
                tokio::time::sleep(limit).await;
                let _ = mailbox.send(CoreMsg::ShutdownWaitDeadline(wait));
            })
            .abort_handle(),
        ) {
            timer.abort();
        }
        self.advance_shutdown_wait();
    }

    /// 每处理完一条消息检查一次（上游每 50 ms 轮询一次，这里由事件驱动）：等的东西没了就进下一步。
    /// app-server 已断开时不再等任何回包。
    fn advance_shutdown_wait(&mut self) {
        let Some(ShutdownStage::Waiting(wait)) = self.shutdown_stage else {
            return;
        };
        if self.app_disconnected {
            // 等待中 app-server 断开：停止请求只会本地失败，直接进入收尾，不再派发停止动作。
            if let Some(timer) = self.shutdown_wait_timer.take() {
                timer.abort();
            }
            self.enter_collecting();
            return;
        }
        let done = match wait {
            ShutdownWait::Settle => self.machine.settling_count() == 0,
            ShutdownWait::StopOwn => self.machine.shutdown_stops_pending() == 0,
        };
        if done {
            self.shutdown_wait_over(wait);
        }
    }

    fn shutdown_wait_over(&mut self, wait: ShutdownWait) {
        if let Some(timer) = self.shutdown_wait_timer.take() {
            timer.abort();
        }
        match wait {
            ShutdownWait::Settle => self.enter_shutdown_wait(ShutdownWait::StopOwn),
            ShutdownWait::StopOwn => self.enter_collecting(),
        }
    }

    /// 收尾先标 lost 再释放；随后以邮箱事件推进补读与排盘，并并行关闭连接。
    /// 计时在这里才作废：等待 settling 与停止回包期间，认领和 inbox 仍在正常运转。
    fn enter_collecting(&mut self) {
        self.shutdown_stage = Some(ShutdownStage::Collecting);
        if let Some(timer) = self.daily_timer.take() {
            timer.abort();
        }
        for (_, (_, timer)) in self.progress_timers.drain() {
            timer.abort();
        }
        for (_, (_, timer)) in self.keyed_timers.drain() {
            timer.abort();
        }
        self.dispatch(Event::Shutdown);
        self.late_app.clear();
        let wait_for_results = !self.app_disconnected && self.results_pending();
        if wait_for_results || !self.notify_tasks.is_empty() {
            let mailbox = self.mailbox.clone();
            // 结果补读沿用 3 秒；有在途推送时按推送关闭预算最多等 5 秒。
            let wait = if self.notify_tasks.is_empty() { 3 } else { 5 };
            let deadline = Instant::now() + Duration::from_secs(wait);
            self.runs_deadline = Some(
                tokio::spawn(async move {
                    tokio::time::sleep_until(deadline).await;
                    let _ = mailbox.send(CoreMsg::RunsDeadline);
                })
                .abort_handle(),
            );
        } else {
            self.finalize_shutdown();
        }
    }

    fn results_pending(&self) -> bool {
        !self.notify_tasks.is_empty()
            || self.machine.result_reads_pending()
            || self
                .pending_app
                .values()
                .any(|c| matches!(c.operation, claim::Operation::ResultRead(_)))
    }

    fn finalize_shutdown(&mut self) {
        if self.shutdown_stage != Some(ShutdownStage::Collecting) {
            return;
        }
        if let Some(timer) = self.runs_deadline.take() {
            timer.abort();
        }
        // 到期仍未完成的推送按固定分类结算一次；中止任务会随 future 丢弃目标与令牌。
        let notify_tasks: Vec<_> = self.notify_tasks.drain().collect();
        for (seq, (run_id, task)) in notify_tasks {
            task.abort();
            self.dispatch(Event::NotifyDone {
                run_id,
                seq,
                outcome: Err(crate::notify::DeliverFailure::WriteTimeout),
            });
        }
        self.dispatch(Event::RunsFinalize);
        self.pending_app
            .retain(|_, c| !matches!(c.operation, claim::Operation::ResultRead(_)));
        self.shutdown_stage = Some(ShutdownStage::Draining);
        if let Some(store) = self.store.clone() {
            let mailbox = self.mailbox.clone();
            tokio::spawn(async move {
                let report = store.drain(Duration::from_secs(2)).await;
                let _ = mailbox.send(CoreMsg::StoreDrained(report));
            });
        } else {
            self.close_transports();
        }
    }

    fn close_transports(&mut self) {
        self.shutdown_stage = Some(ShutdownStage::Closing);
        let mut done = Vec::new();
        for (_, conn) in self.conns.drain() {
            let (tx, rx) = oneshot::channel();
            if conn
                .writer
                .send(WriterCmd::Close { done: Some(tx) })
                .is_ok()
            {
                done.push(rx);
            }
        }
        let mailbox = self.mailbox.clone();
        tokio::spawn(async move {
            let all = async {
                for rx in done {
                    let _ = rx.await;
                }
            };
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, all).await;
            let _ = mailbox.send(CoreMsg::ConnectionsDrained);
        });

        let app = self.app.clone();
        let mailbox = self.mailbox.clone();
        tokio::spawn(async move {
            app.close().await;
            let _ = mailbox.send(CoreMsg::AppServerClosed);
        });
    }

    fn send(&self, conn: ConnId, message: &Value) {
        if let Some(c) = self.conns.get(&conn) {
            let _ = c.writer.send(WriterCmd::Line(proto::to_line(message)));
        }
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

fn oversize_kind(result: &Result<Value, AppError>) -> Option<proto::UpstreamReply> {
    match result {
        Err(AppError::OversizeResult { .. }) => Some(proto::UpstreamReply::Result),
        Err(AppError::OversizeError { .. }) => Some(proto::UpstreamReply::Error),
        _ => None,
    }
}

fn app_result(result: Result<Value, AppError>) -> Result<Value, Value> {
    match result {
        Ok(value) => Ok(value),
        Err(AppError::Rpc {
            code,
            message,
            data,
        }) => Err(proto::error_object(code, message, data)),
        // 超大回包丢弃：唯一生成端在 proto，这里只把携带的字段传过去。
        Err(AppError::OversizeResult {
            bytes,
            limit,
            method,
            attach_to_source,
        }) => Err(proto::oversize_reply_error(
            proto::UpstreamReply::Result,
            None,
            bytes,
            limit,
            &method,
            attach_to_source,
        )),
        Err(AppError::OversizeError {
            code,
            bytes,
            limit,
            method,
            attach_to_source,
        }) => Err(proto::oversize_reply_error(
            proto::UpstreamReply::Error,
            Some(code),
            bytes,
            limit,
            &method,
            attach_to_source,
        )),
        Err(other) => Err(proto::error_object(
            code::GENERAL_ERROR,
            other.to_string(),
            None,
        )),
    }
}
