//! 与传输无关的 JSON-RPC 客户端；传输层负责帧边界，本层只收发完整 JSON 文本。

use crate::i18n::{tr, trf};
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;

use super::{AppError, AppEvent};
use crate::inbox::ReplyOutcome;
use crate::proto::{self, Incoming};

pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 30_000;

/// 正常关闭时最多等多久把已排队的出站消息写完；超时（例如对端不再读取）就强制中止写任务。
const WRITE_LIMIT: Duration = Duration::from_secs(10);
const MAX_ACKED_REPLIES: usize = crate::inbox::MAX_ITEMS;

/// 传输损坏也必须占据原有入站队列中的位置，不能通过旁路抢先或迟到。
/// `pub(crate)` 是因为 `core` 的集成测试要直接构造 `Oversize` 标记喂入。
pub(crate) enum Inbound {
    Text(String),
    ObservationGap(String),
    /// 超大消息的信封标记；正文已被传输层丢弃。
    Oversize(crate::appserver::envelope::OversizeEnvelope),
}

impl From<String> for Inbound {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&str> for Inbound {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

impl From<crate::ipc::frame::FramedInbound> for Inbound {
    fn from(frame: crate::ipc::frame::FramedInbound) -> Self {
        match frame {
            crate::ipc::frame::FramedInbound::Line(text) => Self::Text(text),
            crate::ipc::frame::FramedInbound::Oversize(envelope) => Self::Oversize(envelope),
        }
    }
}

enum Outbound {
    Message(String),
    Reply(u64),
}

/// payload 被取走即表示开始写出；排队时才能撤回。
struct AckedReply {
    payload: Option<String>,
}

const CLOSE_DRAIN_LIMIT: Duration = Duration::from_secs(2);

/// 写入一条完整 JSON 文本，不含行分隔符。JSONL 和 WebSocket 各自添加传输帧。
pub trait MessageWriter: Send + 'static {
    fn write(&mut self, text: String) -> impl Future<Output = Result<(), String>> + Send;
}

/// 内存传输也走同一写任务，便于测试顺序和连接失败。
impl MessageWriter for mpsc::UnboundedSender<String> {
    async fn write(&mut self, text: String) -> Result<(), String> {
        self.send(text)
            .map_err(|_| tr("出站传输已关闭", "The outbound transport is closed").to_owned())
    }
}

/// 回包交给谁。
enum ReplyTo {
    Durable(u64),
    DurableLate(u64),
    /// 调用方自己等（握手等不需要与通知排序的场合）。
    Oneshot(oneshot::Sender<Result<Value, AppError>>),
    /// 作为 [`AppEvent::Reply`] 放进事件通道：与通知、服务端请求同一条通道、同一把锁下交付。
    /// 保证的是：读任务读入的消息彼此保持读入顺序到达 core。
    /// 超时、断线这类本地产生的结果与入站消息之间只按入锁先后排队，不对应任何线上顺序；
    /// 无论谁先，每个请求都只结算一次。
    Event(u64),
}

struct Pending {
    reply: ReplyTo,
    timer: AbortHandle,
    /// 原请求方法；超大回包按方法生成提示话术（`thread/fork` 多一句「找到新线程」）。
    method: String,
    /// 转发 `thread/fork` 时记下参数是否带 `attachToSource: true`。
    attach_to_source: bool,
}

impl State {
    fn observation_gap(&self, reason: impl Into<String>) {
        self.observation_gap_in(reason.into(), None);
    }
    /// `thread` 是消息携带的线程号（信封能识别时），`None` 记全局缺口。
    fn observation_gap_in(&self, reason: String, thread: Option<String>) {
        if self.closed_reason.is_none() {
            if let Some(events) = &self.events {
                let _ = events.send(AppEvent::ObservationGap { reason, thread });
            }
        }
    }
    fn finish_ack(&mut self, op: u64, outcome: ReplyOutcome) {
        if self.acked.remove(&op).is_some() {
            if let Some(events) = &self.events {
                let _ = events.send(AppEvent::ReplyWritten { op, outcome });
            }
        }
        self.emit_closed();
    }
    fn emit_closed(&mut self) {
        if !self.closed_sent
            && self.acked.is_empty()
            && (!self.private_exit_required || self.private_exit_reported)
        {
            if let Some(reason) = &self.closed_reason {
                self.closed_sent = true;
                // Closed 是事件通道的最后一条：发出后释放发送端，读端随之结束。
                if let Some(events) = self.events.take() {
                    let _ = events.send(AppEvent::Closed {
                        reason: reason.clone(),
                    });
                }
            }
        }
    }
    fn prune_timeouts(&mut self) {
        let now = tokio::time::Instant::now();
        while self
            .timed_out
            .front()
            .is_some_and(|entry| now >= entry.deadline)
        {
            let entry = self.timed_out.pop_front().unwrap();
            self.discard_timeout(entry.tag);
            tracing::warn!("RPC 迟到回包登记已满 10 分钟，丢弃");
        }
    }
    fn discard_timeout(&self, tag: u64) {
        if let Some(events) = &self.events {
            let _ = events.send(AppEvent::LateDiscarded { tag });
        }
    }
    fn evict_timeout(&self, tag: u64) {
        if let Some(events) = &self.events {
            let _ = events.send(AppEvent::LateEvicted { tag });
        }
    }
    /// 迟到回包登记：除编号外保留方法与 `attach_to_source`，超大迟到回包要用它们生成话术。
    fn push_timeout(&mut self, entry: LateEntry) {
        self.timed_out.push_back(entry);
        if self.timed_out.len() > crate::stop::MAX_LATE {
            let retired = self.timed_out.pop_front().unwrap();
            self.evict_timeout(retired.tag);
            tracing::warn!("RPC 迟到回包登记超过 64 条，丢弃最旧登记");
        }
    }
    /// 交付一个请求的结果。必须在持有状态锁时调用，事件通道的入队顺序才与读入顺序一致。
    fn settle(&self, reply: ReplyTo, result: Result<Value, AppError>) {
        match reply {
            ReplyTo::Oneshot(sender) => {
                let _ = sender.send(result);
            }
            ReplyTo::Event(tag) | ReplyTo::Durable(tag) => {
                if let Some(events) = &self.events {
                    let _ = events.send(AppEvent::Reply { tag, result });
                }
            }
            ReplyTo::DurableLate(tag) => {
                if let Some(events) = &self.events {
                    let _ = events.send(AppEvent::LateReply { tag, result });
                }
            }
        }
    }
}

/// 一条迟到回包登记：`id`/`tag` 定位请求，`deadline` 是丢弃时刻；
/// `method`/`attach_to_source` 供超大迟到回包生成错误话术。
struct LateEntry {
    id: u64,
    tag: u64,
    deadline: tokio::time::Instant,
    method: String,
    attach_to_source: bool,
}

struct State {
    next_id: u64,
    acked: HashMap<u64, AckedReply>,
    ack_slots: usize,
    last_ack: Option<u64>,
    closed_sent: bool,
    pending: HashMap<u64, Pending>,
    timed_out: VecDeque<LateEntry>,
    server_requests: HashSet<String>,
    closed_reason: Option<String>,
    // 已受理回答先结算，随后发送 Closed 并释放发送端。
    // 关闭后未受理的回答返回 Err，由 core 补投本地 Failed。
    events: Option<mpsc::UnboundedSender<AppEvent>>,
    /// 私有档等待监督方报告实例退出后再发 Closed。
    private_exit_required: bool,
    private_exit_reported: bool,
}

struct Shared {
    private_instance: Mutex<Option<(crate::store::lifecycle::Instance, watch::Receiver<bool>)>>,
    state: Mutex<State>,
    /// 立即中止读写任务（出错关闭，或正常关闭写不完时）。
    shutdown: watch::Sender<bool>,
    /// 正常关闭：写任务先回完挂起的请求、把关闭前已排队的消息写完，再关 stdin。
    drain: watch::Sender<bool>,
    /// 写任务已离开写循环（之后才释放写入器、执行回收）。
    drained: watch::Sender<bool>,
    done: watch::Sender<bool>,
    timeout_ms: u64,
}

impl Shared {
    /// 出错关闭：转入关闭状态并立即中止读写任务。正常关闭之后又出错时同样立即中止。
    fn fail(&self, reason: String) {
        self.mark_closed(reason);
        self.shutdown.send_replace(true);
        let mut state = self.state.lock().unwrap();
        let reason = state
            .closed_reason
            .clone()
            .unwrap_or_else(|| tr("连接已关闭", "The connection is closed").into());
        let mut ops: Vec<_> = state.acked.keys().copied().collect();
        ops.sort_unstable();
        for op in ops {
            state.finish_ack(op, ReplyOutcome::Failed(reason.clone()));
        }
        state.emit_closed();
    }

    /// 转入关闭状态：在途请求全部失败、Closed 只发一次、之后的调用立即失败或静默丢弃。
    /// 返回本次是否真正发生了状态转换。
    fn mark_closed(&self, reason: String) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.closed_reason.is_some() {
            return false;
        }
        state.closed_reason = Some(reason.clone());
        // 在途请求按发出顺序失败；事件形式的失败回包排在 Closed 之前进入通道。
        let mut pending: Vec<(u64, Pending)> = state.pending.drain().collect();
        pending.sort_unstable_by_key(|(id, _)| *id);
        for (_, pending) in pending {
            pending.timer.abort();
            state.settle(pending.reply, Err(AppError::Closed(reason.clone())));
        }
        state.server_requests.clear();
        state.timed_out.clear();
        let mut queued: Vec<_> = state
            .acked
            .iter()
            .filter(|(_, reply)| reply.payload.is_some())
            .map(|(op, _)| *op)
            .collect();
        queued.sort_unstable();
        for op in queued {
            state.finish_ack(op, ReplyOutcome::Failed(reason.clone()));
        }
        // 写出中的回答在写任务返回或被强制关闭时结算，所有已登记确认先于 Closed。
        state.emit_closed();
        true
    }

    fn dispatch(&self, text: &str) {
        let value = match serde_json::from_str::<Value>(text) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, "app-server 入站 JSON 解析失败，报告观察缺口");
                self.state.lock().unwrap().observation_gap(tr(
                    "app-server 入站 JSON 解析失败",
                    "Failed to parse inbound JSON from app-server",
                ));
                return;
            }
        };
        // 公共分类器保留宽松的透传语义；客户端额外拒绝把回包误当成请求的形状。
        let malformed = !value.is_object()
            || value.get("id").is_some_and(|id| !valid_id(id))
            || (value.get("method").is_some()
                && (value.get("result").is_some() || value.get("error").is_some()));
        if malformed {
            tracing::warn!("app-server 入站消息形状不正确，报告观察缺口");
            // 已能确定为 RPC 回包时，不把无关回包的坏字段升级为消费观察缺口。
            if !value.is_object() || value.get("method").is_some() || value.get("id").is_none() {
                self.state.lock().unwrap().observation_gap(tr(
                    "app-server 入站消息形状不正确",
                    "An inbound message from app-server has an invalid shape",
                ));
            }
            return;
        }
        let incoming = Incoming::classify(value);
        let mut state = self.state.lock().unwrap();
        if state.closed_reason.is_some() {
            return;
        }
        match incoming {
            Incoming::Response { id, result, error } => {
                // 同时有 result 和 error 时沿用上游的 result 优先规则；null 也是结果。
                let reply = if let Some(result) = result {
                    Ok(result)
                } else if let Some(error) = error {
                    match (
                        error.get("code").and_then(Value::as_i64),
                        error.get("message").and_then(Value::as_str),
                    ) {
                        (Some(code), Some(message)) => Err(AppError::Rpc {
                            code,
                            message: message.to_owned(),
                            data: error.get("data").cloned(),
                        }),
                        _ => {
                            tracing::warn!("app-server 错误回包形状不正确，跳过");
                            return;
                        }
                    }
                } else {
                    tracing::warn!("app-server 回包缺少 result 和 error，跳过");
                    return;
                };
                // 请求表保持数字 id 的精确类型；仅服务端请求使用 String(id) 去重。
                let numeric_id = numeric_id(&id);
                let pending = numeric_id.and_then(|id| state.pending.remove(&id));
                if let Some(pending) = pending {
                    pending.timer.abort();
                    state.settle(pending.reply, reply);
                } else if let Some(index) = numeric_id.and_then(|id| {
                    state.prune_timeouts();
                    state.timed_out.iter().position(|entry| entry.id == id)
                }) {
                    let tag = state.timed_out.remove(index).unwrap().tag;
                    if let Some(events) = &state.events {
                        let _ = events.send(AppEvent::LateReply { tag, result: reply });
                    }
                } else if numeric_id.is_some_and(|id| id > 0 && id < state.next_id) {
                    // 本连接的请求编号从 1 单调分配；清理业务登记不抹去服务器已回应的事实。
                    if let Some(events) = &state.events {
                        let _ = events.send(AppEvent::Responsive);
                    }
                } else {
                    tracing::debug!(%id, "忽略 app-server 未知 id 的回包");
                }
            }
            Incoming::Request { id, method, params } => {
                if state.server_requests.insert(proto::request_id_key(&id)) {
                    if let Some(events) = &state.events {
                        let _ = events.send(AppEvent::ServerRequest { id, method, params });
                    }
                }
            }
            Incoming::Notification { method, params } => {
                if let Some(events) = &state.events {
                    let _ = events.send(AppEvent::Notification { method, params });
                }
            }
            Incoming::Invalid(_) => {
                tracing::warn!("app-server 入站消息形状不正确，跳过");
                state.observation_gap(tr(
                    "app-server 入站消息无法分类",
                    "An inbound message from app-server cannot be classified",
                ));
            }
        }
    }

    /// 超大消息标记按信封类别分发：
    /// 结果/错误回包结算对应请求（带结构化错误）；服务端请求回小错误并清去重；
    /// 通知丢弃但记所属线程的缺口；无法识别记全局缺口。
    /// 带 `method` 的标记一律不碰在途请求表，避免把同编号的请求误结算。
    fn dispatch_oversize(
        &self,
        envelope: crate::appserver::envelope::OversizeEnvelope,
        outbound: &mpsc::WeakUnboundedSender<Outbound>,
    ) {
        use crate::appserver::envelope::EnvelopeKind;
        let mut state = self.state.lock().unwrap();
        if state.closed_reason.is_some() {
            return;
        }
        let reason = |kind: &str| {
            trf!(
                "超大入站消息（{} 字节超过 {} 字节上限），信封类别 {kind}，已丢弃", "An oversized inbound message ({} bytes, limit {} bytes), envelope kind {kind}, was dropped",
                envelope.bytes, envelope.limit
            )
        };
        match &envelope.kind {
            EnvelopeKind::Result | EnvelopeKind::Error { .. } => {
                let numeric_id = envelope.id.as_ref().and_then(numeric_id);
                let pending = numeric_id.and_then(|id| state.pending.remove(&id));
                if let Some(pending) = pending {
                    pending.timer.abort();
                    let result =
                        oversize_reply(&envelope, &pending.method, pending.attach_to_source);
                    state.settle(pending.reply, result);
                } else if let Some(index) = numeric_id.and_then(|id| {
                    state.prune_timeouts();
                    state.timed_out.iter().position(|entry| entry.id == id)
                }) {
                    let entry = state.timed_out.remove(index).unwrap();
                    let result = oversize_reply(&envelope, &entry.method, entry.attach_to_source);
                    if let Some(events) = &state.events {
                        let _ = events.send(AppEvent::LateReply {
                            tag: entry.tag,
                            result,
                        });
                    }
                } else if numeric_id.is_some_and(|id| id > 0 && id < state.next_id) {
                    // 本连接的请求编号从 1 单调分配；清理业务登记不抹去服务器已回应的事实。
                    if let Some(events) = &state.events {
                        let _ = events.send(AppEvent::Responsive);
                    }
                } else {
                    tracing::debug!(id = ?envelope.id, "忽略超大回包的未知编号");
                }
            }
            EnvelopeKind::ServerRequest => {
                if let Some(id) = envelope.id.clone() {
                    let key = proto::request_id_key(&id);
                    if state.server_requests.insert(key.clone()) {
                        let message = proto::response_err(
                            id,
                            proto::error_object(
                                proto::code::GENERAL_ERROR,
                                tr(
                                    "服务端请求超过 broker 的消息上限",
                                    "The server request exceeds the broker's message size limit",
                                ),
                                None,
                            ),
                        );
                        // 升级失败说明业务句柄已归零，写任务正在按句柄释放回收；
                        // 无需回复，也不抢占这个关闭原因。
                        let failed = outbound
                            .upgrade()
                            .map(|sender| {
                                sender.send(Outbound::Message(message.to_string())).is_err()
                            })
                            .unwrap_or(false);
                        // `fail` 会再锁同一把 state：先放锁再上报，与另外三处一致。
                        if failed {
                            drop(state);
                            self.fail(
                                tr("出站写任务已结束", "The outbound write task has ended")
                                    .to_owned(),
                            );
                            return;
                        }
                        state.server_requests.remove(&key);
                    }
                }
                state.observation_gap_in(
                    reason(tr("服务端请求", "server request")),
                    envelope.thread_id.clone(),
                );
            }
            EnvelopeKind::Notification => {
                state.observation_gap_in(
                    reason(tr("通知", "notification")),
                    envelope.thread_id.clone(),
                );
            }
            EnvelopeKind::Unrecognized => {
                state.observation_gap_in(reason(tr("无法识别", "unrecognized")), None);
            }
        }
    }
}

fn valid_id(id: &Value) -> bool {
    matches!(id, Value::Null | Value::String(_) | Value::Number(_))
}

/// 请求表保持数字 id 的精确类型；超大回包的 id 字段与 `dispatch` 同一套提取规则。
fn numeric_id(id: &Value) -> Option<u64> {
    id.as_u64().or_else(|| {
        id.as_f64()
            .filter(|n| *n >= 0.0 && n.fract() == 0.0 && *n < u64::MAX as f64)
            .map(|n| n as u64)
    })
}

/// 超大回包的结算值：结果包与错误包分别带传输层的
/// `OversizeResult`/`OversizeError` 类型身份；core 到边界才生成客户端可见的错误对象。
fn oversize_reply(
    envelope: &crate::appserver::envelope::OversizeEnvelope,
    method: &str,
    attach_to_source: bool,
) -> Result<Value, AppError> {
    use crate::appserver::envelope::EnvelopeKind;
    match envelope.kind {
        EnvelopeKind::Result => Err(AppError::OversizeResult {
            bytes: envelope.bytes,
            limit: envelope.limit,
            method: method.to_owned(),
            attach_to_source,
        }),
        EnvelopeKind::Error { code } => Err(AppError::OversizeError {
            code,
            bytes: envelope.bytes,
            limit: envelope.limit,
            method: method.to_owned(),
            attach_to_source,
        }),
        _ => unreachable!("dispatch_oversize 只对结果与错误回包调用"),
    }
}

/// 可克隆的非阻塞句柄；所有调用共用一把短锁和一个出站队列。
#[derive(Clone)]
pub struct ClientHandle {
    shared: Arc<Shared>,
    outbound: mpsc::UnboundedSender<Outbound>,
}

/// 监控任务不持有出站发送端，避免最后一个业务句柄释放后仍把连接留住。
#[derive(Clone)]
pub(crate) struct FailureReporter(Weak<Shared>);

impl FailureReporter {
    pub(crate) fn fail(&self, reason: impl Into<String>) {
        if let Some(shared) = self.0.upgrade() {
            shared.fail(reason.into());
        }
    }
}

impl std::fmt::Debug for ClientHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientHandle")
            .field("closed_reason", &self.closed_reason())
            .finish_non_exhaustive()
    }
}

impl ClientHandle {
    pub(crate) fn set_private_instance(
        &self,
        instance: crate::store::lifecycle::Instance,
        exited: watch::Receiver<bool>,
    ) {
        *self.shared.private_instance.lock().unwrap() = Some((instance, exited));
        let mut state = self.shared.state.lock().unwrap();
        state.private_exit_required = true;
        state.private_exit_reported = false;
    }
    pub(crate) fn private_instance(&self) -> Option<(crate::store::lifecycle::Instance, bool)> {
        self.shared
            .private_instance
            .lock()
            .unwrap()
            .as_ref()
            .map(|(i, e)| (i.clone(), *e.borrow()))
    }
    pub(crate) fn private_instance_exited(&self, instance: crate::store::lifecycle::Instance) {
        let mut state = self.shared.state.lock().unwrap();
        state.private_exit_reported = true;
        if let Some(events) = &state.events {
            let _ = events.send(AppEvent::PrivateInstanceExited { instance });
        }
        state.emit_closed();
    }
    pub(crate) fn failure_reporter(&self) -> FailureReporter {
        FailureReporter(Arc::downgrade(&self.shared))
    }

    /// 发一个请求，结果从返回的 oneshot 取。只用于不需要与通知排序的场合（例如握手）。
    pub fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout_ms: Option<u64>,
    ) -> oneshot::Receiver<Result<Value, AppError>> {
        let (reply, receiver) = oneshot::channel();
        if let Err((ReplyTo::Oneshot(reply), error)) =
            self.start(method, params, timeout_ms, ReplyTo::Oneshot(reply))
        {
            let _ = reply.send(Err(error));
        }
        receiver
    }

    /// 发一个请求，回包（含超时、断线造成的失败）以 `AppEvent::Reply { tag, .. }` 进事件通道，
    /// 与通知按读入顺序交付。连接已关闭或 id 耗尽时立即返回错误，不会再有对应的事件。
    pub fn request_ordered(
        &self,
        method: &str,
        params: Option<Value>,
        timeout_ms: Option<u64>,
        tag: u64,
    ) -> Result<(), AppError> {
        let reply = if matches!(method, "thread/archive" | "thread/delete") {
            ReplyTo::Durable(tag)
        } else {
            ReplyTo::Event(tag)
        };
        self.start(method, params, timeout_ms, reply)
            .map_err(|(_, error)| error)
    }

    /// 登记并发出一个请求。失败时把交付方式原样还给调用方，由调用方决定怎样报告。
    fn start(
        &self,
        method: &str,
        params: Option<Value>,
        timeout_ms: Option<u64>,
        reply: ReplyTo,
    ) -> Result<(), (ReplyTo, AppError)> {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(reason) = &state.closed_reason {
            return Err((reply, AppError::Closed(reason.clone())));
        }
        let id = state.next_id;
        let Some(next_id) = id.checked_add(1) else {
            drop(state);
            self.fail(tr("请求 id 已耗尽", "Request IDs are used up"));
            return Err((
                reply,
                AppError::Closed(tr("请求 id 已耗尽", "Request IDs are used up").into()),
            ));
        };
        state.next_id = next_id;
        let timeout_ms = timeout_ms.unwrap_or(self.shared.timeout_ms);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let shared = Arc::downgrade(&self.shared);
        let method_name = method.to_owned();
        let timer = tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(shared) = shared.upgrade() {
                let mut state = shared.state.lock().unwrap();
                if let Some(pending) = state.pending.remove(&id) {
                    let error = AppError::Timeout {
                        method: method_name,
                        timeout_ms,
                    };
                    if let ReplyTo::Durable(tag) = pending.reply {
                        // 生命周期的迟到回包不能因普通十分钟缓存期限或 64 条上限被丢弃。
                        let deadline = (tokio::time::Instant::now()
                            + Duration::from_millis(crate::stop::LATE_MS))
                        .into_std();
                        state.pending.insert(
                            id,
                            Pending {
                                reply: ReplyTo::DurableLate(tag),
                                timer: pending.timer,
                                method: pending.method,
                                attach_to_source: pending.attach_to_source,
                            },
                        );
                        if let Some(events) = &state.events {
                            let _ = events.send(AppEvent::TimedOut {
                                tag,
                                error,
                                deadline,
                            });
                        }
                    } else if let ReplyTo::Event(tag) = &pending.reply {
                        let tag = *tag;
                        let late_deadline = tokio::time::Instant::now()
                            + Duration::from_millis(crate::stop::LATE_MS);
                        state.prune_timeouts();
                        state.push_timeout(LateEntry {
                            id,
                            tag,
                            deadline: late_deadline,
                            method: pending.method.clone(),
                            attach_to_source: pending.attach_to_source,
                        });
                        if let Some(events) = &state.events {
                            let _ = events.send(AppEvent::TimedOut {
                                tag,
                                error,
                                deadline: late_deadline.into_std(),
                            });
                        }
                        let shared = Arc::downgrade(&shared);
                        tokio::spawn(async move {
                            tokio::time::sleep_until(late_deadline).await;
                            if let Some(shared) = shared.upgrade() {
                                shared.state.lock().unwrap().prune_timeouts();
                            }
                        });
                    } else {
                        state.settle(pending.reply, Err(error));
                    }
                }
            }
        });
        state.pending.insert(
            id,
            Pending {
                reply,
                timer: timer.abort_handle(),
                method: method.to_owned(),
                // 转发 `thread/fork` 时记下参数是否带 `attachToSource: true`。
                attach_to_source: method == "thread/fork"
                    && params
                        .as_ref()
                        .and_then(|p| p.get("attachToSource"))
                        .and_then(Value::as_bool)
                        == Some(true),
            },
        );
        let failed = self
            .outbound
            .send(Outbound::Message(
                proto::request(id.into(), method, params).to_string(),
            ))
            .is_err();
        drop(state);
        if failed {
            // fail 会让刚登记的请求以 Closed 失败（oneshot 或事件），这里不再重复交付。
            self.fail(tr("出站写任务已结束", "The outbound write task has ended"));
        }
        Ok(())
    }

    /// core 已结束跟踪时同时撤销 wire id 登记，不产生第二次请求结算。
    pub(crate) fn forget_timeout(&self, tag: u64) {
        self.shared
            .state
            .lock()
            .unwrap()
            .timed_out
            .retain(|entry| entry.tag != tag);
    }

    /// 不回答某个服务端请求（交给真正的 owner）：把它移出「处理中」，
    /// 关系墓碑已退役，释放对应的 RPC 去重键，不产生线上消息。
    pub(crate) fn forget_server_request(&self, key: &str) {
        self.shared
            .state
            .lock()
            .unwrap()
            .server_requests
            .remove(key);
    }

    /// 同一请求再次到达时会重新交付。与上游一致：处理函数一结束（含返回 NO_RESPONSE）就移除，见 rpc.ts 的 finally。
    pub fn dismiss(&self, id: &Value) {
        let mut state = self.shared.state.lock().unwrap();
        if state.closed_reason.is_none() {
            state.server_requests.remove(&proto::request_id_key(id));
        }
    }

    pub fn notify(&self, method: &str, params: Option<Value>) {
        self.enqueue(proto::notification(method, params), None);
    }

    pub fn respond(&self, id: Value, result: Result<Value, (i64, String, Option<Value>)>) {
        let key = proto::request_id_key(&id);
        let message = match result {
            Ok(value) => proto::response_ok(id, value),
            Err((code, message, data)) => {
                proto::response_err(id, proto::error_object(code, message, data))
            }
        };
        self.enqueue(message, Some(key));
    }

    /// op 由状态机单调分配；一个代号只能受理一次，不保存无限增长的终态墓碑。
    /// 受理失败（连接已关闭、待写回答已满、代号重复）时返回 Err(原因)，不进事件通道：
    /// Closed 之后通道已结束，由调用方自己把这次回答结算为 `Failed`。
    pub fn respond_acked(
        &self,
        op: u64,
        id: Value,
        payload: Result<Value, Value>,
    ) -> Result<(), String> {
        let mut state = self.shared.state.lock().unwrap();
        if state.last_ack.is_some_and(|last| op <= last) {
            tracing::warn!(op, "忽略重复或倒序的回答操作代号");
            return Err(tr(
                "回答操作代号重复或倒序",
                "The answer operation number is repeated or out of order",
            )
            .into());
        }
        state.last_ack = Some(op);
        state.server_requests.remove(&proto::request_id_key(&id));
        let failure = state.closed_reason.clone().or_else(|| {
            (state.ack_slots >= MAX_ACKED_REPLIES).then(|| {
                tr(
                    "待写回答数量已达上限",
                    "The number of answers waiting to be written has reached its limit",
                )
                .into()
            })
        });
        if let Some(reason) = failure {
            return Err(reason);
        }
        let message = match payload {
            Ok(value) => proto::response_ok(id, value),
            Err(error) => proto::response_err(id, error),
        };
        state.acked.insert(
            op,
            AckedReply {
                payload: Some(message.to_string()),
            },
        );
        state.ack_slots += 1;
        let failed = self.outbound.send(Outbound::Reply(op)).is_err();
        drop(state);
        if failed {
            // 已登记的回答由关闭流程以 Failed 结算，仍是恰好一次。
            self.fail(tr("出站写任务已结束", "The outbound write task has ended"));
        }
        Ok(())
    }

    pub fn cancel_reply(&self, op: u64) {
        let mut state = self.shared.state.lock().unwrap();
        if state
            .acked
            .get(&op)
            .is_some_and(|reply| reply.payload.is_some())
        {
            state.finish_ack(op, ReplyOutcome::Cancelled);
        }
    }

    fn enqueue(&self, message: Value, answered: Option<String>) {
        let mut state = self.shared.state.lock().unwrap();
        if state.closed_reason.is_some() {
            return;
        }
        if let Some(key) = answered {
            state.server_requests.remove(&key);
        }
        let failed = self
            .outbound
            .send(Outbound::Message(message.to_string()))
            .is_err();
        drop(state);
        if failed {
            self.fail(tr("出站写任务已结束", "The outbound write task has ended"));
        }
    }

    /// 传输监控可同步报告断开，立即失败所有请求；回收仍由唯一写任务完成。
    pub fn fail(&self, reason: impl Into<String>) {
        self.shared.fail(reason.into());
    }

    pub fn closed_reason(&self) -> Option<String> {
        self.shared.state.lock().unwrap().closed_reason.clone()
    }

    /// 正常关闭：先把已排队的出站消息写完（最多 [`CLOSE_DRAIN_LIMIT`]），再释放写入器并执行回收。
    /// 并发、重复或取消一次等待都不会取消底层回收任务：写不完时的强制中止由独立任务负责。
    pub async fn close(&self) {
        if self.shared.mark_closed("Client is closed".into()) {
            self.shared.drain.send_replace(true);
            let shared = Arc::downgrade(&self.shared);
            let mut drained = self.shared.drained.subscribe();
            tokio::spawn(async move {
                let finished =
                    tokio::time::timeout(CLOSE_DRAIN_LIMIT, drained.wait_for(|d| *d)).await;
                if finished.is_err() {
                    tracing::warn!("关闭时出站消息 2 秒内未写完，强制中止");
                    if let Some(shared) = shared.upgrade() {
                        shared.fail(
                            tr(
                                "关闭时出站写入未完成",
                                "The outbound write had not finished at shutdown",
                            )
                            .into(),
                        );
                    }
                }
            });
        }
        let mut done = self.shared.done.subscribe();
        let _ = done.wait_for(|done| *done).await;
    }
}

/// 从排队转入写出与撤回共用状态锁；整帧写入超过 10 秒后整条传输作废。
async fn write_outbound<W: MessageWriter>(
    shared: &Shared,
    writer: &mut W,
    outgoing: Outbound,
) -> Result<(), String> {
    let (text, op) = match outgoing {
        Outbound::Message(text) => (text, None),
        Outbound::Reply(op) => {
            let mut state = shared.state.lock().unwrap();
            state.ack_slots = state.ack_slots.saturating_sub(1);
            let Some(reply) = state.acked.get_mut(&op) else {
                return Ok(());
            };
            let Some(text) = reply.payload.take() else {
                return Ok(());
            };
            (text, Some(op))
        }
    };
    let result = tokio::time::timeout(WRITE_LIMIT, writer.write(text))
        .await
        .unwrap_or_else(|_| {
            Err(tr(
                "完整消息写入超过 10 秒，关闭传输",
                "Writing a complete message took more than 10 seconds; the transport was closed",
            )
            .into())
        });
    if let Some(op) = op {
        let outcome = match &result {
            Ok(()) => ReplyOutcome::Written,
            Err(error) => ReplyOutcome::Failed(error.clone()),
        };
        shared.state.lock().unwrap().finish_ack(op, outcome);
    }
    result
}

/// 创建客户端。EOF、写失败、fail/close 共用一次关闭状态转换。
/// `cleanup` 在写入器被丢弃之后执行，例如关闭 stdin 后等待子进程退出。
pub fn new_client<W, C, F>(
    inbound: mpsc::UnboundedReceiver<String>,
    writer: W,
    cleanup: C,
    request_timeout_ms: Option<u64>,
) -> (ClientHandle, mpsc::UnboundedReceiver<AppEvent>)
where
    W: MessageWriter,
    C: FnOnce() -> F + Send + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    new_client_inbound(inbound, writer, cleanup, request_timeout_ms)
}

pub(crate) fn new_client_inbound<I, W, C, F>(
    mut inbound: mpsc::UnboundedReceiver<I>,
    mut writer: W,
    cleanup: C,
    request_timeout_ms: Option<u64>,
) -> (ClientHandle, mpsc::UnboundedReceiver<AppEvent>)
where
    I: Into<Inbound> + Send + 'static,
    W: MessageWriter,
    C: FnOnce() -> F + Send + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let (outbound, mut outgoing) = mpsc::unbounded_channel();
    let (events, receiver) = mpsc::unbounded_channel();
    let (shutdown, mut read_shutdown) = watch::channel(false);
    let mut write_shutdown = shutdown.subscribe();
    let (drain, mut read_drain) = watch::channel(false);
    let mut write_drain = drain.subscribe();
    let (drained, _) = watch::channel(false);
    let (done, _) = watch::channel(false);
    let shared = Arc::new(Shared {
        private_instance: Mutex::new(None),
        state: Mutex::new(State {
            next_id: 1,
            acked: HashMap::new(),
            ack_slots: 0,
            last_ack: None,
            closed_sent: false,
            pending: HashMap::new(),
            timed_out: VecDeque::new(),
            server_requests: HashSet::new(),
            closed_reason: None,
            events: Some(events),
            private_exit_required: false,
            private_exit_reported: false,
        }),
        shutdown,
        drain,
        drained,
        done,
        timeout_ms: request_timeout_ms.unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS),
    });
    let reader_shared = shared.clone();
    let reader_outbound = outbound.downgrade();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = read_shutdown.wait_for(|closed| *closed) => break,
                _ = read_drain.wait_for(|draining| *draining) => break,
                text = inbound.recv() => match text {
                    Some(message) => match message.into() {
                        Inbound::Text(text) => reader_shared.dispatch(&text),
                        Inbound::ObservationGap(reason) => reader_shared.state.lock().unwrap().observation_gap(reason),
                        Inbound::Oversize(envelope) => reader_shared.dispatch_oversize(envelope, &reader_outbound),
                    },
                    None => {
                        reader_shared.fail(tr("入站传输已结束", "The inbound transport has ended").into());
                        break;
                    }
                }
            }
        }
    });
    let writer_shared = shared.clone();
    tokio::spawn(async move {
        // 各 wait_for 分支都先丢掉返回的读锁守卫：select! 的输出枚举包含所有分支的类型，
        // 守卫类型不是 Send，而处理分支里还要 await。
        'run: loop {
            let text = tokio::select! {
                biased;
                () = async { let _ = write_shutdown.wait_for(|closed| *closed).await; } => break 'run,
                () = async { let _ = write_drain.wait_for(|draining| *draining).await; } => {
                    // 正常关闭：关闭前已排队的消息照常写完；关闭之后入队的已被 enqueue 丢弃。
                    while let Ok(text) = outgoing.try_recv() {
                        tokio::select! {
                            biased;
                            () = async { let _ = write_shutdown.wait_for(|closed| *closed).await; } => break 'run,
                            result = write_outbound(&writer_shared, &mut writer, text) => if let Err(error) = result {
                                writer_shared.fail(trf!("出站写入失败：{error}", "Outbound write failed: {error}"));
                                break 'run;
                            }
                        }
                    }
                    break 'run;
                }
                text = outgoing.recv() => match text {
                    Some(text) => text,
                    None => {
                        writer_shared.fail(tr("客户端句柄已全部释放", "All client handles have been released").into());
                        break 'run;
                    }
                }
            };
            // 中止也能中断一个被背压阻塞的写操作。
            tokio::select! {
                biased;
                () = async { let _ = write_shutdown.wait_for(|closed| *closed).await; } => break 'run,
                result = write_outbound(&writer_shared, &mut writer, text) => if let Err(error) = result {
                    writer_shared.fail(trf!("出站写入失败：{error}", "Outbound write failed: {error}"));
                    break 'run;
                }
            }
        }
        writer_shared.drained.send_replace(true);
        drop(writer);
        drop(outgoing);
        cleanup().await;
        writer_shared.done.send_replace(true);
    });
    (ClientHandle { shared, outbound }, receiver)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 服务端数字_id_使用_js_字符串格式() {
        for (value, expected) in [
            (json!(1.0), "1"),
            (json!(-0.0), "0"),
            (json!(1e21), "1e+21"),
            (json!(1e20), "100000000000000000000"),
            (json!(1e-6), "0.000001"),
            (json!(1e-7), "1e-7"),
            (json!(-1.25e22), "-1.25e+22"),
            (json!(9007199254740993u64), "9007199254740992"),
            (Value::Null, "null"),
        ] {
            assert_eq!(proto::request_id_key(&value), expected);
            assert_eq!(proto::request_id_key(&json!(expected)), expected);
        }
    }

    struct Memory {
        client: ClientHandle,
        input: mpsc::UnboundedSender<Inbound>,
        output: mpsc::UnboundedReceiver<String>,
        events: mpsc::UnboundedReceiver<AppEvent>,
    }

    impl Memory {
        fn new(timeout_ms: Option<u64>) -> Self {
            let (input, inbound) = mpsc::unbounded_channel();
            let (outbound, output) = mpsc::unbounded_channel();
            let (client, events) = new_client_inbound(inbound, outbound, || async {}, timeout_ms);
            Self {
                client,
                input,
                output,
                events,
            }
        }

        fn feed(&self, value: Value) {
            self.input.send(Inbound::Text(value.to_string())).unwrap();
        }

        /// 超大消息的信封标记（正文已被传输层丢弃），与线上 FramedInbound::Oversize 等价。
        fn feed_oversize(
            &self,
            kind: crate::appserver::envelope::EnvelopeKind,
            id: Option<Value>,
            method: Option<&str>,
            thread_id: Option<&str>,
        ) {
            self.input
                .send(Inbound::Oversize(
                    crate::appserver::envelope::OversizeEnvelope {
                        kind,
                        id,
                        method: method.map(str::to_owned),
                        thread_id: thread_id.map(str::to_owned),
                        bytes: 12_000_000,
                        limit: 10 * 1024 * 1024,
                    },
                ))
                .unwrap();
        }

        async fn sent(&mut self) -> Value {
            // 「不回上游」的实现会在测试里立即断言失败，而不是挂住。
            serde_json::from_str(
                &tokio::time::timeout(Duration::from_secs(10), self.output.recv())
                    .await
                    .expect("等待出站消息超时")
                    .unwrap(),
            )
            .unwrap()
        }

        async fn barrier(&mut self) {
            self.feed(json!({"method":"barrier"}));
            loop {
                match self.events.recv().await.unwrap() {
                    AppEvent::Responsive => {}
                    AppEvent::Notification { method, params } if method == "barrier" => {
                        assert!(params.is_none());
                        break;
                    }
                    other => panic!("接收屏障前出现意外业务事件：{other:?}"),
                }
            }
        }
    }

    #[tokio::test]
    async fn 释放最后句柄后共享连接关闭并执行回收() {
        let (_input, inbound) = mpsc::unbounded_channel::<Inbound>();
        let (writer, _output) = mpsc::unbounded_channel::<String>();
        let (cleanup, cleaned) = oneshot::channel();
        let (client, mut events) = new_client_inbound(
            inbound,
            writer,
            move || async move {
                let _ = cleanup.send(());
            },
            None,
        );
        drop(client.clone());
        drop(client);
        // 入站发送端仍持有，对端没有断开；连接只能因业务句柄归零而回收。
        let closed = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("释放最后句柄后连接没有在超时内关闭");
        assert_eq!(
            closed,
            Some(AppEvent::Closed {
                reason: "客户端句柄已全部释放".into()
            })
        );
        tokio::time::timeout(Duration::from_secs(1), cleaned)
            .await
            .expect("释放最后句柄后回收没有执行")
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn 句柄释放后超大服务端请求不回包() {
        let (input, inbound) = mpsc::unbounded_channel();
        let (entered, mut writing) = mpsc::unbounded_channel();
        let (results, outcomes) = mpsc::unbounded_channel();
        let (client, mut events) = new_client_inbound(
            inbound,
            ControlledWriter {
                entered,
                results: outcomes,
            },
            || async {},
            None,
        );
        let clone = client.clone();
        client.notify("busy", None);
        assert_eq!(
            writing.recv().await.as_deref(),
            Some(r#"{"method":"busy"}"#)
        );

        input
            .send(Inbound::Oversize(
                crate::appserver::envelope::OversizeEnvelope {
                    kind: crate::appserver::envelope::EnvelopeKind::ServerRequest,
                    id: Some(json!(42)),
                    method: Some("item/tool/call".into()),
                    thread_id: Some("t9".into()),
                    bytes: 12_000_000,
                    limit: 10 * 1024 * 1024,
                },
            ))
            .unwrap();
        input
            .send(Inbound::Text(json!({"method":"after"}).to_string()))
            .unwrap();
        drop(clone);
        drop(client);
        // 写任务仍卡在第一条消息上，读任务先处理超大标记；此时业务句柄已经归零。
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        tokio::time::timeout(Duration::from_millis(300), async {
            loop {
                match events.recv().await {
                    Some(AppEvent::Notification { method, .. }) if method == "after" => break,
                    Some(_) => {}
                    None => panic!("事件通道提前关闭"),
                }
            }
        })
        .await
        .expect("超大服务端请求处理后读任务没有继续工作");
        results.send(Ok(())).unwrap();
        if let Ok(Some(text)) =
            tokio::time::timeout(Duration::from_millis(300), writing.recv()).await
        {
            panic!("句柄释放后不应回复超大服务端请求：{text}");
        }
    }

    #[tokio::test]
    async fn 有序请求的回包与通知按读入顺序进事件通道() {
        let mut m = Memory::new(None);
        m.client
            .request_ordered("turn/start", None, None, 7)
            .unwrap();
        let sent = m.sent().await;
        // 同一批读入：先通知、后回包、再通知。
        m.feed(json!({"method":"turn/started","params":{"turn":{"id":"t1"}}}));
        m.feed(json!({"id": sent["id"], "error":{"code":-32000,"message":"失败"}}));
        m.feed(json!({"method":"after"}));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Notification { method, .. }) if method == "turn/started"
        ));
        assert_eq!(
            m.events.recv().await,
            Some(AppEvent::Reply {
                tag: 7,
                result: Err(AppError::Rpc {
                    code: -32000,
                    message: "失败".into(),
                    data: None,
                }),
            })
        );
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Notification { method, .. }) if method == "after"
        ));
        m.client.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn 有序请求超时也以事件交付() {
        let mut m = Memory::new(Some(100));
        m.client.request_ordered("slow", None, None, 3).unwrap();
        m.sent().await;
        tokio::time::advance(Duration::from_millis(150)).await;
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::TimedOut {
                tag: 3,
                error: AppError::Timeout {
                    timeout_ms: 100,
                    ..
                },
                ..
            })
        ));
        m.client.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn 生命周期三十秒超时后迟到登记不受十分钟淘汰且断线不是回包() {
        let mut m = Memory::new(None);
        m.client
            .request_ordered("thread/archive", None, None, 7)
            .unwrap();
        let sent = m.sent().await;
        tokio::time::advance(Duration::from_millis(29_999)).await;
        assert!(m.events.try_recv().is_err());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::TimedOut {
                tag: 7,
                error: AppError::Timeout {
                    timeout_ms: 30_000,
                    ..
                },
                ..
            })
        ));
        tokio::time::advance(Duration::from_millis(crate::stop::LATE_MS + 1)).await;
        assert!(m.events.try_recv().is_err());
        m.feed(json!({"id":sent["id"],"result":{}}));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::LateReply {
                tag: 7,
                result: Ok(_)
            })
        ));
        m.client
            .request_ordered("thread/delete", None, None, 8)
            .unwrap();
        m.sent().await;
        tokio::time::advance(Duration::from_secs(30)).await;
        // 存活通知与迟到回包共用通道，先排空前一个请求的存活证据。
        loop {
            match m.events.recv().await {
                Some(AppEvent::Responsive) => {}
                Some(AppEvent::TimedOut { tag: 8, .. }) => break,
                other => panic!("意外事件：{other:?}"),
            }
        }
        m.client.fail("测试断线");
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::LateReply {
                tag: 8,
                result: Err(AppError::Closed(_))
            })
        ));
        m.client.close().await;
    }

    #[tokio::test]
    async fn 断线时有序请求按发出顺序失败且排在关闭事件之前() {
        let mut m = Memory::new(None);
        m.client.request_ordered("a", None, None, 1).unwrap();
        m.client.request_ordered("b", None, None, 2).unwrap();
        m.client.fail("断线");
        for tag in [1, 2] {
            assert_eq!(
                m.events.recv().await,
                Some(AppEvent::Reply {
                    tag,
                    result: Err(AppError::Closed("断线".into())),
                })
            );
        }
        assert_eq!(
            m.events.recv().await,
            Some(AppEvent::Closed {
                reason: "断线".into()
            })
        );
        assert_eq!(
            m.client.request_ordered("c", None, None, 3),
            Err(AppError::Closed("断线".into()))
        );
        assert!(m.events.try_recv().is_err());
    }

    #[tokio::test]
    async fn 实例退出报告在先_eof_后仍先于_closed_送达() {
        let mut m = Memory::new(None);
        let instance = crate::store::lifecycle::Instance {
            pid: 701,
            created_at: 1,
            boot_id: None,
        };
        let (_tx, exited) = watch::channel(false);
        m.client.set_private_instance(instance.clone(), exited);
        m.client
            .request_ordered("thread/archive", None, None, 1)
            .unwrap();
        m.sent().await;
        m.client.fail("EOF");
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Reply { tag: 1, .. })
        ));
        m.client.private_instance_exited(instance);
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::PrivateInstanceExited { .. })
        ));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Closed { .. })
        ));
    }

    #[tokio::test]
    async fn 实例退出报告在先_eof_后仍保持事件顺序() {
        let mut m = Memory::new(None);
        let instance = crate::store::lifecycle::Instance {
            pid: 702,
            created_at: 2,
            boot_id: None,
        };
        let (_tx, exited) = watch::channel(false);
        m.client.set_private_instance(instance.clone(), exited);
        m.client
            .request_ordered("thread/delete", None, None, 2)
            .unwrap();
        m.sent().await;
        m.client.private_instance_exited(instance);
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::PrivateInstanceExited { .. })
        ));
        m.client.fail("进程已退出");
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Reply { tag: 2, .. })
        ));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Closed { .. })
        ));
    }

    /// 收集事件直到出现名为 barrier 的通知，返回其间收到的、属于 tag 的回包。
    async fn replies_until_barrier(m: &mut Memory, tag: u64) -> Vec<Result<Value, AppError>> {
        m.feed(json!({"method":"barrier"}));
        let mut replies = Vec::new();
        loop {
            match m.events.recv().await.unwrap() {
                AppEvent::Reply { tag: got, result } if got == tag => replies.push(result),
                AppEvent::TimedOut {
                    tag: got, error, ..
                } if got == tag => replies.push(Err(error)),
                AppEvent::Notification { method, .. } if method == "barrier" => return replies,
                _ => {}
            }
        }
    }

    /// 暂停时钟下 advance 只让到期计时器就绪、不等它执行（tokio time/clock.rs 203–215 行）；
    /// 再让出几次，保证超时任务真的跑过。
    async fn pass_deadline(ms: u64) {
        tokio::time::advance(Duration::from_millis(ms)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    /// 断开后排空事件通道，返回 (属于 tag 的回包个数, Closed 个数)。
    async fn drain_after_close(m: &mut Memory, tag: u64) -> (usize, usize) {
        let (mut replies, mut closed) = (0, 0);
        while let Some(event) = m.events.recv().await {
            match event {
                AppEvent::Reply { tag: got, .. } if got == tag => replies += 1,
                AppEvent::Closed { .. } => {
                    closed += 1;
                    break;
                }
                _ => {}
            }
        }
        (replies, closed)
    }

    fn timeout_of(method: &str) -> AppError {
        AppError::Timeout {
            method: method.into(),
            timeout_ms: 100,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn 回包先到之后越过截止时间不再以超时结算() {
        let mut m = Memory::new(Some(100));
        m.client.request_ordered("race", None, None, 5).unwrap();
        let sent = m.sent().await;
        m.feed(json!({"id": sent["id"], "result": "ok"}));
        assert_eq!(
            replies_until_barrier(&mut m, 5).await,
            vec![Ok(json!("ok"))]
        );
        pass_deadline(150).await;
        assert!(replies_until_barrier(&mut m, 5).await.is_empty());
        m.client.fail("结束");
        assert_eq!(drain_after_close(&mut m, 5).await, (0, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn 有序请求超时只结算一次迟到回包按读入顺序送达() {
        let mut m = Memory::new(Some(100));
        m.client.request_ordered("race", None, None, 6).unwrap();
        let sent = m.sent().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::TimedOut {
                tag: 6,
                error: AppError::Timeout { .. },
                ..
            })
        ));
        m.feed(json!({"method":"之前"}));
        m.feed(json!({"id":sent["id"],"result":"迟到"}));
        m.feed(json!({"method":"之后"}));
        assert!(
            matches!(m.events.recv().await,Some(AppEvent::Notification{method,..}) if method=="之前")
        );
        assert_eq!(
            m.events.recv().await,
            Some(AppEvent::LateReply {
                tag: 6,
                result: Ok(json!("迟到"))
            })
        );
        assert!(
            matches!(m.events.recv().await,Some(AppEvent::Notification{method,..}) if method=="之后")
        );
        m.feed(json!({"id":sent["id"],"result":"重复"}));
        m.barrier().await;
        assert!(m.events.try_recv().is_err());
        m.client.fail("结束");
        assert_eq!(drain_after_close(&mut m, 6).await, (0, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn 非有序请求超时后迟到回包仍丢弃() {
        let mut m = Memory::new(Some(100));
        let answer = m.client.request("握手", None, None);
        let sent = m.sent().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(matches!(
            answer.await.unwrap(),
            Err(AppError::Timeout { .. })
        ));
        m.feed(json!({"id":sent["id"],"result":"迟到"}));
        m.barrier().await;
        assert!(m.events.try_recv().is_err());
        assert!(m.client.shared.state.lock().unwrap().timed_out.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn 有序超时登记六十四条上限十分钟过期与关闭清除() {
        let mut m = Memory::new(Some(100));
        let mut ids = Vec::new();
        for tag in 1..=65 {
            m.client.request_ordered("请求", None, None, tag).unwrap();
            ids.push(m.sent().await["id"].clone());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut evicted = false;
        for _ in 0..65 {
            let event = m.events.recv().await.unwrap();
            let event = if matches!(event, AppEvent::LateEvicted { tag: 1 }) {
                evicted = true;
                m.events.recv().await.unwrap()
            } else {
                event
            };
            assert!(matches!(
                Some(event),
                Some(AppEvent::TimedOut {
                    error: AppError::Timeout { .. },
                    ..
                })
            ));
        }
        assert!(evicted);
        assert_eq!(m.client.shared.state.lock().unwrap().timed_out.len(), 64);
        m.feed(json!({"id":ids[0],"result":"已淘汰"}));
        m.barrier().await;
        assert!(m.events.try_recv().is_err());
        m.feed(json!({"id":ids[1],"result":"仍登记"}));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::LateReply { tag: 2, .. })
        ));
        tokio::time::sleep(Duration::from_millis(crate::stop::LATE_MS)).await;
        while matches!(m.events.try_recv(), Ok(AppEvent::LateDiscarded { .. })) {}
        m.feed(json!({"id":ids[2],"result":"已过期"}));
        m.feed(json!({"method":"barrier"}));
        loop {
            match m.events.recv().await.unwrap() {
                AppEvent::LateDiscarded { .. } | AppEvent::Responsive => {}
                AppEvent::Notification { method, .. } if method == "barrier" => break,
                other => panic!("过期后收到意外事件：{other:?}"),
            }
        }
        assert!(m.events.try_recv().is_err());
        assert!(m.client.shared.state.lock().unwrap().timed_out.is_empty());
        m.client.request_ordered("请求", None, None, 66).unwrap();
        m.sent().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        m.events.recv().await.unwrap();
        m.client.fail("结束");
        assert!(m.client.shared.state.lock().unwrap().timed_out.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn 超时事件传递原截止且无入站流量也通知过期() {
        let mut m = Memory::new(Some(100));
        m.client.request_ordered("请求", None, None, 72).unwrap();
        m.sent().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let deadline = match m.events.recv().await.unwrap() {
            AppEvent::TimedOut {
                tag: 72, deadline, ..
            } => deadline,
            other => panic!("预期超时事件：{other:?}"),
        };
        assert_eq!(
            m.client
                .shared
                .state
                .lock()
                .unwrap()
                .timed_out
                .front()
                .unwrap()
                .deadline
                .into_std(),
            deadline
        );
        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
        assert_eq!(
            m.events.recv().await,
            Some(AppEvent::LateDiscarded { tag: 72 })
        );
        assert!(m.client.shared.state.lock().unwrap().timed_out.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn 核心结束跟踪撤销线编号后不再交付迟到回包() {
        let mut m = Memory::new(Some(100));
        m.client.request_ordered("请求", None, None, 73).unwrap();
        let sent = m.sent().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        m.events.recv().await.unwrap();
        m.client.forget_timeout(73);
        m.feed(json!({"id":sent["id"],"result":"迟到"}));
        m.barrier().await;
        assert!(m.events.try_recv().is_err());
        assert!(m.client.shared.state.lock().unwrap().timed_out.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn 已清理请求的成功错误回包只报告存活不恢复业务() {
        for mode in ["忘记", "过期", "淘汰"] {
            for failed in [false, true] {
                let mut m = Memory::new(Some(100));
                m.client.request_ordered("原请求", None, None, 77).unwrap();
                let sent = m.sent().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert!(matches!(
                    m.events.recv().await,
                    Some(AppEvent::TimedOut { tag: 77, .. })
                ));
                match mode {
                    "忘记" => m.client.forget_timeout(77),
                    "过期" => {
                        tokio::time::sleep(Duration::from_millis(crate::stop::LATE_MS)).await;
                        assert_eq!(
                            m.events.recv().await,
                            Some(AppEvent::LateDiscarded { tag: 77 })
                        );
                    }
                    _ => {
                        for tag in 100..164 {
                            m.client
                                .request_ordered("后继请求", None, None, tag)
                                .unwrap();
                            m.sent().await;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        let mut discarded = false;
                        let mut timeouts = 0;
                        while timeouts < 64 || !discarded {
                            match m.events.recv().await.unwrap() {
                                AppEvent::TimedOut { .. } => timeouts += 1,
                                // 容量淘汰与到期分开报告（淘汰不代表原截止已到）。
                                AppEvent::LateEvicted { tag: 77 } => discarded = true,
                                other => panic!("清理阶段意外事件：{other:?}"),
                            }
                        }
                    }
                }
                let message = if failed {
                    proto::response_err(
                        sent["id"].clone(),
                        proto::error_object(-32000, "原请求失败", None),
                    )
                } else {
                    proto::response_ok(sent["id"].clone(), json!({}))
                };
                m.feed(message);
                m.feed(json!({"method":"回包后"}));
                assert_eq!(m.events.recv().await, Some(AppEvent::Responsive));
                assert!(
                    matches!(m.events.recv().await,Some(AppEvent::Notification {method,..}) if method=="回包后")
                );
                m.client.fail("结束");
                assert_eq!(drain_after_close(&mut m, 77).await, (0, 1));
            }
        }
    }

    #[tokio::test]
    async fn 从未分配的编号和本地关闭不产生存活信号() {
        let mut m = Memory::new(None);
        m.feed(json!({"id":1,"result":{}}));
        m.barrier().await;
        assert!(m.events.try_recv().is_err());
        m.client.request_ordered("请求", None, None, 78).unwrap();
        m.sent().await;
        m.feed(json!({"id":0,"result":{}}));
        m.feed(json!({"id":999,"error":{"code":-32000,"message":"未知"}}));
        m.barrier().await;
        assert!(m.events.try_recv().is_err());
        m.client.fail("关闭");
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Reply {
                result: Err(AppError::Closed(_)),
                ..
            })
        ));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Closed { .. })
        ));
        assert!(m.events.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn 超时先于断线时断线不再结算该请求() {
        let mut m = Memory::new(Some(100));
        m.client.request_ordered("race", None, None, 7).unwrap();
        m.sent().await;
        pass_deadline(150).await;
        assert_eq!(
            replies_until_barrier(&mut m, 7).await,
            vec![Err(timeout_of("race"))]
        );
        m.client.fail("断线");
        assert_eq!(drain_after_close(&mut m, 7).await, (0, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn 断线先于超时时失败回包排在关闭之前且截止后不再结算() {
        let mut m = Memory::new(Some(100));
        m.client.request_ordered("race", None, None, 8).unwrap();
        m.sent().await;
        m.client.fail("断线");
        assert_eq!(
            m.events.recv().await,
            Some(AppEvent::Reply {
                tag: 8,
                result: Err(AppError::Closed("断线".into())),
            })
        );
        assert_eq!(
            m.events.recv().await,
            Some(AppEvent::Closed {
                reason: "断线".into()
            })
        );
        pass_deadline(150).await;
        assert!(m.events.try_recv().is_err());
    }

    #[tokio::test]
    async fn 请求递增并匹配乱序回包() {
        let mut m = Memory::new(None);
        let first = m.client.request("one", Some(json!({"a":1})), None);
        let second = m.client.clone().request("two", None, None);
        assert_eq!(
            m.sent().await,
            json!({"id":1,"method":"one","params":{"a":1}})
        );
        assert_eq!(m.sent().await, json!({"id":2,"method":"two"}));
        m.feed(json!({"id":2,"result":"two"}));
        m.feed(json!({"id":1.0,"result":null,"error":{"code":9,"message":"ignored"}}));
        assert_eq!(second.await.unwrap(), Ok(json!("two")));
        assert_eq!(first.await.unwrap(), Ok(Value::Null));
        m.client.close().await;
    }

    #[tokio::test]
    async fn 错误回包原样保留_data() {
        let mut m = Memory::new(None);
        let request = m.client.request("bad", None, None);
        m.sent().await;
        m.feed(json!({"id":1,"error":{"code":-32001,"message":"busy","data":{"detail":[1,null]}}}));
        assert_eq!(
            request.await.unwrap(),
            Err(AppError::Rpc {
                code: -32001,
                message: "busy".into(),
                data: Some(json!({"detail":[1,null]})),
            })
        );
        m.client.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn 默认超时和单次覆盖移除请求且忽略迟到回包() {
        let mut m = Memory::new(None);
        let default = m.client.request("default", None, None);
        let custom = m.client.request("custom", None, Some(7));
        m.sent().await;
        m.sent().await;
        tokio::time::advance(Duration::from_millis(7)).await;
        assert_eq!(
            custom.await.unwrap(),
            Err(AppError::Timeout {
                method: "custom".into(),
                timeout_ms: 7
            })
        );
        m.feed(json!({"id":2,"result":"late"}));
        m.barrier().await;
        assert_eq!(m.client.shared.state.lock().unwrap().pending.len(), 1);
        tokio::time::advance(Duration::from_millis(29_993)).await;
        assert_eq!(
            default.await.unwrap(),
            Err(AppError::Timeout {
                method: "default".into(),
                timeout_ms: 30_000
            })
        );
        assert!(m.client.shared.state.lock().unwrap().pending.is_empty());
        m.client.close().await;
    }

    #[tokio::test]
    async fn 后台能力拒绝只交给匹配请求id() {
        use crate::stop::background::{LIST, TERMINATE};
        for method in [LIST, TERMINATE] {
            for error in [
                json!({"code":-32601,"message":"Method not found"}),
                json!({"code":-32600,"message":format!("Invalid request: unknown variant `{method}`, expected `initialize`")}),
                json!({"code":-32600,"message":format!("{method} requires experimentalApi capability")}),
            ] {
                let mut m = Memory::new(None);
                let mut request = m.client.request(method, None, None);
                let sent = m.sent().await;
                let id = sent["id"].as_u64().unwrap();
                for wrong in [json!(id + 100), json!(id.to_string()), Value::Null] {
                    m.feed(json!({"id":wrong,"error":error}));
                }
                m.barrier().await;
                assert!(matches!(
                    request.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                m.feed(json!({"id":id,"error":error}));
                assert!(matches!(
                    request.await.unwrap(),
                    Err(AppError::Rpc {
                        code: -32601 | -32600,
                        ..
                    })
                ));
                m.client.close().await;
            }
        }
    }

    #[tokio::test]
    async fn 未知_id_及坏消息不影响后续回包和事件() {
        let mut m = Memory::new(None);
        let request = m.client.request("good", None, None);
        m.sent().await;
        m.input.send(Inbound::Text("{bad".into())).unwrap();
        for value in [
            json!([]),
            json!({"id":1}),
            json!({"id":1,"error":{"code":"bad"}}),
            json!({"id":1,"method":"bad","result":1}),
            json!({"method":4}),
            json!({"id":{},"method":"bad"}),
            json!({"id":99,"result":1}),
            json!({"id":"1","result":"wrong type"}),
        ] {
            m.feed(value);
        }
        m.feed(json!({"id":1,"result":42}));
        assert_eq!(request.await.unwrap(), Ok(json!(42)));
        // 无关回包不产生消费缺口；以同一队列的屏障收口，数量不符时直接失败。
        m.feed(json!({"method":"barrier"}));
        let mut gaps = 0;
        loop {
            match m.events.recv().await.unwrap() {
                AppEvent::ObservationGap { .. } => gaps += 1,
                AppEvent::Responsive => {}
                AppEvent::Notification { method, params } if method == "barrier" => {
                    assert!(params.is_none());
                    break;
                }
                other => panic!("屏障前出现意外事件：{other:?}"),
            }
        }
        assert_eq!(gaps, 5, "只有无法分类为无关回包的坏消息才产生消费缺口");
        m.client.close().await;
    }

    #[tokio::test]
    async fn 服务端请求按字符串去重且回答后释放() {
        let mut m = Memory::new(None);
        m.feed(json!({"id":1,"method":"approve","params":{}}));
        assert!(
            matches!(m.events.recv().await, Some(AppEvent::ServerRequest { id, .. }) if id == json!(1))
        );
        m.feed(json!({"id":1,"method":"approve"}));
        m.feed(json!({"id":"1","method":"approve"}));
        m.feed(json!({"id":1.0,"method":"approve"}));
        m.barrier().await;
        m.client.respond(json!("1"), Ok(json!(true)));
        assert_eq!(m.sent().await, json!({"id":"1","result":true}));
        m.feed(json!({"id":1,"method":"approve"}));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::ServerRequest { .. })
        ));
        m.client.respond(
            json!(1),
            Err((-42, "no".into(), Some(json!({"why":"test"})))),
        );
        assert_eq!(
            m.sent().await,
            json!({"id":1,"error":{"code":-42,"message":"no","data":{"why":"test"}}})
        );
        m.feed(json!({"id":"1","method":"approve"}));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::ServerRequest { .. })
        ));
        m.client.close().await;
    }

    #[tokio::test]
    async fn 通知按到达顺序透传未知方法() {
        let mut m = Memory::new(None);
        for i in 0..10 {
            m.feed(json!({"method":"future/notification","params":i}));
        }
        for i in 0..10 {
            assert_eq!(
                m.events.recv().await.unwrap(),
                AppEvent::Notification {
                    method: "future/notification".into(),
                    params: Some(json!(i)),
                }
            );
        }
        m.client.close().await;
    }

    #[tokio::test]
    async fn 关闭失败所有在途请求且只发一次_closed() {
        let mut m = Memory::new(None);
        let a = m.client.request("a", None, None);
        let b = m.client.request("b", None, None);
        m.client.fail("test close");
        m.client.fail("second close");
        m.feed(json!({"method":"ignored"}));
        let ((), ()) = tokio::join!(m.client.close(), m.client.close());
        for request in [a, b] {
            assert_eq!(
                request.await.unwrap(),
                Err(AppError::Closed("test close".into()))
            );
        }
        assert_eq!(
            m.events.recv().await,
            Some(AppEvent::Closed {
                reason: "test close".into()
            })
        );
        assert!(m.events.try_recv().is_err());
        let mut after = m.client.request("after", None, None);
        assert_eq!(
            after.try_recv().unwrap(),
            Err(AppError::Closed("test close".into()))
        );
        m.client.notify("ignored", None);
        m.client.respond(json!(1), Ok(Value::Null));
        assert_eq!(m.output.recv().await, None);
    }

    #[tokio::test]
    async fn 入站_eof_和写失败均关闭客户端() {
        let mut m = Memory::new(None);
        let request = m.client.request("pending", None, None);
        drop(m.input);
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Closed { .. })
        ));
        assert!(matches!(request.await.unwrap(), Err(AppError::Closed(_))));
        m.client.close().await;
        let mut m = Memory::new(None);
        drop(m.output);
        let request = m.client.request("pending", None, None);
        assert!(
            matches!(request.await.unwrap(), Err(AppError::Closed(reason)) if reason.contains("出站写入失败"))
        );
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Closed { .. })
        ));
        m.client.close().await;
    }

    #[tokio::test]
    async fn 出站顺序等于跨克隆句柄的调用顺序() {
        let mut m = Memory::new(None);
        let clone = m.client.clone();
        let a = m.client.request("a", None, None);
        clone.notify("b", None);
        m.client.respond(json!("server"), Ok(json!(3)));
        let d = clone.request("d", None, None);
        assert_eq!(m.sent().await, json!({"id":1,"method":"a"}));
        assert_eq!(m.sent().await, json!({"method":"b"}));
        assert_eq!(m.sent().await, json!({"id":"server","result":3}));
        assert_eq!(m.sent().await, json!({"id":2,"method":"d"}));
        m.client.close().await;
        assert!(matches!(a.await.unwrap(), Err(AppError::Closed(_))));
        assert!(matches!(d.await.unwrap(), Err(AppError::Closed(_))));
    }

    fn parse(text: Option<String>) -> Option<Value> {
        text.map(|t| serde_json::from_str(&t).unwrap())
    }

    #[tokio::test]
    async fn 正常关闭先写完已排队的消息() {
        let mut m = Memory::new(None);
        m.feed(json!({"id":"srv-1","method":"approve"}));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::ServerRequest { .. })
        ));
        m.client.respond(
            json!("srv-1"),
            Err((-32603, "Broker shutting down".into(), None)),
        );
        m.client.notify("last", None);
        m.client.close().await;
        assert_eq!(
            parse(m.output.recv().await),
            Some(json!({"id":"srv-1","error":{"code":-32603,"message":"Broker shutting down"}}))
        );
        assert_eq!(parse(m.output.recv().await), Some(json!({"method":"last"})));
        assert_eq!(m.output.recv().await, None, "关闭之后不应再有出站消息");
    }

    #[tokio::test]
    async fn dismiss_后同一服务端请求可再次交付() {
        let mut m = Memory::new(None);
        let request =
            json!({"id":5,"method":"item/tool/requestUserInput","params":{"threadId":"t"}});
        m.feed(request.clone());
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::ServerRequest { .. })
        ));
        m.feed(request.clone());
        m.barrier().await;
        m.client.dismiss(&json!("5"));
        m.feed(request);
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::ServerRequest { .. })
        ));
        m.client.close().await;
    }

    struct BlockedWriter(Option<oneshot::Sender<()>>);

    impl MessageWriter for BlockedWriter {
        async fn write(&mut self, _: String) -> Result<(), String> {
            self.0.take().unwrap().send(()).unwrap();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn 阻塞写入可中断且取消_close_等待不影响回收() {
        let (_input, inbound) = mpsc::unbounded_channel();
        let (writing, written) = oneshot::channel();
        let (cleaning, cleanup_started) = oneshot::channel();
        let (finish, finished) = oneshot::channel();
        let (client, mut events) = new_client(
            inbound,
            BlockedWriter(Some(writing)),
            move || async move {
                cleaning.send(()).unwrap();
                finished.await.unwrap();
            },
            None,
        );
        let first = client.request("blocked", None, None);
        written.await.unwrap();
        client.notify("queued", None);
        let second = client.request("queued", None, None);
        let closing = client.clone();
        let wait = tokio::spawn(async move { closing.close().await });
        cleanup_started.await.unwrap();
        wait.abort();
        finish.send(()).unwrap();
        client.close().await;
        for pending in [first, second] {
            assert!(matches!(pending.await.unwrap(), Err(AppError::Closed(_))));
        }
        assert!(matches!(events.recv().await, Some(AppEvent::Closed { .. })));
        assert!(events.try_recv().is_err());
    }
    struct ControlledWriter {
        entered: mpsc::UnboundedSender<String>,
        results: mpsc::UnboundedReceiver<Result<(), String>>,
    }
    impl MessageWriter for ControlledWriter {
        async fn write(&mut self, text: String) -> Result<(), String> {
            self.entered.send(text).unwrap();
            self.results
                .recv()
                .await
                .unwrap_or_else(|| Err("测试写入器已关闭".into()))
        }
    }
    struct Controlled {
        client: ClientHandle,
        _input: mpsc::UnboundedSender<String>,
        entered: mpsc::UnboundedReceiver<String>,
        results: mpsc::UnboundedSender<Result<(), String>>,
        events: mpsc::UnboundedReceiver<AppEvent>,
    }
    impl Controlled {
        fn new() -> Self {
            let (input, inbound) = mpsc::unbounded_channel();
            let (entered, writing) = mpsc::unbounded_channel();
            let (results, outcomes) = mpsc::unbounded_channel();
            let (client, events) = new_client(
                inbound,
                ControlledWriter {
                    entered,
                    results: outcomes,
                },
                || async {},
                None,
            );
            Self {
                client,
                _input: input,
                entered: writing,
                results,
                events,
            }
        }
        async fn outcome(&mut self, expected: u64) -> ReplyOutcome {
            match self.events.recv().await.unwrap() {
                AppEvent::ReplyWritten { op, outcome } => {
                    assert_eq!(op, expected);
                    outcome
                }
                other => panic!("应先收到写出确认：{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn 带确认回答成功撤回与写出中的撤回无效() {
        let mut m = Controlled::new();
        m.client
            .shared
            .state
            .lock()
            .unwrap()
            .server_requests
            .insert("7".into());
        m.client
            .respond_acked(1, json!(7.0), Ok(json!({"answer":1})))
            .unwrap();
        assert!(!m
            .client
            .shared
            .state
            .lock()
            .unwrap()
            .server_requests
            .contains("7"));
        let text = m.entered.recv().await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap()["result"]["answer"],
            1
        );
        m.client.cancel_reply(1);
        assert!(m.events.try_recv().is_err());
        m.client.respond_acked(2, json!(8), Ok(json!(2))).unwrap();
        m.client.cancel_reply(2);
        m.client.cancel_reply(2);
        assert_eq!(m.outcome(2).await, ReplyOutcome::Cancelled);
        m.results.send(Ok(())).unwrap();
        assert_eq!(m.outcome(1).await, ReplyOutcome::Written);
        // 同一 op 重复受理也不产生第二次确认；后继消息作为写队列屏障。
        assert!(m.client.respond_acked(1, json!(7), Ok(json!(9))).is_err());
        m.client.respond_acked(3, json!(9), Ok(json!(3))).unwrap();
        let next = serde_json::from_str::<Value>(&m.entered.recv().await.unwrap()).unwrap();
        assert_eq!(next["id"], 9);
        m.results.send(Ok(())).unwrap();
        assert_eq!(m.outcome(3).await, ReplyOutcome::Written);
        assert!(m.events.try_recv().is_err());
        m.client.close().await;
    }

    #[tokio::test]
    async fn 带确认回答写失败时先结算所有_op_再关闭() {
        let mut m = Controlled::new();
        m.client
            .respond_acked(1, json!(1), Ok(json!(true)))
            .unwrap();
        m.entered.recv().await.unwrap();
        m.client
            .respond_acked(2, json!(2), Ok(json!(true)))
            .unwrap();
        m.results.send(Err("测试写失败".into())).unwrap();
        for op in [1, 2] {
            assert!(matches!(m.outcome(op).await, ReplyOutcome::Failed(_)));
        }
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Closed { .. })
        ));
        m.client.fail("重复关闭");
        m.client.cancel_reply(1);
        m.client.cancel_reply(2);
        assert!(m.events.try_recv().is_err());
        // 关闭之后的新回答不被受理，由调用方结算；事件通道在 Closed 之后已结束。
        assert!(m
            .client
            .respond_acked(3, json!(3), Ok(json!(true)))
            .is_err());
        assert!(m.events.recv().await.is_none());
        m.client.close().await;
    }

    #[tokio::test]
    async fn 关闭丢弃排队回答_写出中等待真实结果() {
        let mut m = Controlled::new();
        m.client
            .respond_acked(1, json!(1), Ok(json!(true)))
            .unwrap();
        m.entered.recv().await.unwrap();
        m.client
            .respond_acked(2, json!(2), Ok(json!(true)))
            .unwrap();
        let closing = m.client.clone();
        let close = tokio::spawn(async move { closing.close().await });
        assert!(matches!(m.outcome(2).await, ReplyOutcome::Failed(_)));
        assert!(m.events.try_recv().is_err());
        m.results.send(Ok(())).unwrap();
        assert_eq!(m.outcome(1).await, ReplyOutcome::Written);
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Closed { .. })
        ));
        close.await.unwrap();
        assert!(m.events.try_recv().is_err());
        assert!(m.entered.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn 整帧写入十秒超时关闭传输且全部确认恰好一次() {
        let mut m = Controlled::new();
        m.client
            .respond_acked(1, json!(1), Ok(json!(true)))
            .unwrap();
        m.entered.recv().await.unwrap();
        m.client
            .respond_acked(2, json!(2), Ok(json!(true)))
            .unwrap();
        tokio::time::advance(Duration::from_millis(9999)).await;
        assert!(m.events.try_recv().is_err());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(
            matches!(m.outcome(1).await,ReplyOutcome::Failed(message) if message.contains("10 秒"))
        );
        assert!(matches!(m.outcome(2).await, ReplyOutcome::Failed(_)));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Closed { .. })
        ));
        m.client.close().await;
        assert!(m.events.try_recv().is_err());
        assert!(m.entered.try_recv().is_err());
    }

    #[tokio::test]
    async fn 传输断开在途与排队回答全部失败并先于_closed() {
        let mut m = Controlled::new();
        m.client
            .respond_acked(1, json!(1), Ok(json!(true)))
            .unwrap();
        m.entered.recv().await.unwrap();
        m.client
            .respond_acked(2, json!(2), Ok(json!(true)))
            .unwrap();
        m.client.fail("入站已断开");
        let mut ops = Vec::new();
        for _ in 0..2 {
            match m.events.recv().await.unwrap() {
                AppEvent::ReplyWritten {
                    op,
                    outcome: ReplyOutcome::Failed(_),
                } => ops.push(op),
                other => panic!("关闭过早：{other:?}"),
            }
        }
        ops.sort_unstable();
        assert_eq!(ops, vec![1, 2]);
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Closed { .. })
        ));
        m.client.close().await;
        assert!(m.events.try_recv().is_err());
    }

    #[tokio::test]
    async fn 撤回队列占位也受上限约束() {
        let mut m = Controlled::new();
        m.client.notify("阻塞写出", None);
        m.entered.recv().await.unwrap();
        for op in 1..=MAX_ACKED_REPLIES as u64 {
            m.client
                .respond_acked(op, json!(op), Ok(json!(true)))
                .unwrap();
            m.client.cancel_reply(op);
            assert_eq!(m.outcome(op).await, ReplyOutcome::Cancelled);
        }
        let next = MAX_ACKED_REPLIES as u64 + 1;
        assert!(
            matches!(m.client.respond_acked(next, json!(next), Ok(json!(true))), Err(message) if message.contains("上限"))
        );
        assert!(m.client.shared.state.lock().unwrap().acked.is_empty());
        m.client.fail("测试结束");
        m.client.close().await;
    }

    #[tokio::test]
    async fn 完成关闭后提交带确认回答不被受理() {
        let mut m = Memory::new(None);
        m.client.close().await;
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Closed { .. })
        ));
        assert!(m.events.recv().await.is_none());
        assert!(m.client.respond_acked(1, json!(1), Ok(json!({}))).is_err());
        assert!(m.client.respond_acked(1, json!(1), Ok(json!({}))).is_err());
    }

    // ── 超大消息标记的分发与错误回报 ──

    #[tokio::test]
    async fn 超大结果回包结算在途请求为带结构化原因的错误() {
        let mut m = Memory::new(None);
        m.client
            .request_ordered("thread/read", None, None, 7)
            .unwrap();
        let sent = m.sent().await;
        m.feed_oversize(
            crate::appserver::envelope::EnvelopeKind::Result,
            Some(sent["id"].clone()),
            None,
            None,
        );
        match m.events.recv().await.unwrap() {
            AppEvent::Reply { tag, result } => {
                assert_eq!(tag, 7);
                match &result {
                    Err(AppError::OversizeResult { method, .. }) => {
                        assert_eq!(method, "thread/read")
                    }
                    other => panic!("{other:?}"),
                }
            }
            other => panic!("{other:?}"),
        }
        m.client.close().await;
    }

    #[tokio::test]
    async fn 超大错误回包结算并带上游原码() {
        let mut m = Memory::new(None);
        m.client
            .request_ordered("turn/start", None, None, 8)
            .unwrap();
        m.client
            .request_ordered("turn/list", None, None, 88)
            .unwrap();
        let sent = m.sent().await;
        let other = m.sent().await;
        m.feed_oversize(
            crate::appserver::envelope::EnvelopeKind::Error { code: -32001 },
            Some(sent["id"].clone()),
            None,
            None,
        );
        match m.events.recv().await.unwrap() {
            AppEvent::Reply { tag, result } => {
                assert_eq!(tag, 8);
                match &result {
                    Err(AppError::OversizeError {
                        code,
                        method,
                        attach_to_source,
                        ..
                    }) => {
                        assert_eq!(*code, -32001);
                        assert_eq!(method, "turn/start");
                        assert!(!attach_to_source);
                    }
                    other => panic!("{other:?}"),
                }
            }
            other => panic!("{other:?}"),
        }
        // 编号相邻的其他在途请求不被结算：正常回包照常交付。
        m.feed(json!({"id": other["id"], "result": {"data": []}}));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Reply {
                tag: 88,
                result: Ok(_)
            })
        ));
        m.client.close().await;
    }

    #[tokio::test]
    async fn 超大结果回包按方法与挂源参数选话术() {
        for (attach, want, absent) in [
            (false, "用 `thread/list` 找到它", "attachedToThreadId"),
            (
                true,
                "用 `thread/list` 加 `attachedToThreadId`（填源线程号）找到它",
                "",
            ),
        ] {
            let mut m = Memory::new(None);
            m.client
                .request_ordered(
                    "thread/fork",
                    Some(json!({"attachToSource": attach})),
                    None,
                    9,
                )
                .unwrap();
            let sent = m.sent().await;
            m.feed_oversize(
                crate::appserver::envelope::EnvelopeKind::Result,
                Some(sent["id"].clone()),
                None,
                None,
            );
            match m.events.recv().await.unwrap() {
                AppEvent::Reply { tag, result } => {
                    assert_eq!(tag, 9);
                    let (method, attach_to_source) = match &result {
                        Err(AppError::OversizeResult {
                            method,
                            attach_to_source,
                            ..
                        }) => (method.clone(), *attach_to_source),
                        other => panic!("{other:?}"),
                    };
                    let object = proto::oversize_reply_error(
                        proto::UpstreamReply::Result,
                        None,
                        12_000_000,
                        10 * 1024 * 1024,
                        &method,
                        attach_to_source,
                    );
                    assert_eq!(object["data"]["effect"].as_str(), Some("threadCreated"));
                    let message = object["message"].as_str().unwrap();
                    assert!(message.contains("新线程已创建，重试会再建一个"));
                    assert!(message.contains(want));
                    if !absent.is_empty() {
                        assert!(!message.contains(absent));
                    }
                }
                other => panic!("{other:?}"),
            }
            m.client.close().await;
        }
    }

    #[tokio::test]
    async fn 超大回包的用过编号报存活而未知编号忽略() {
        let mut m = Memory::new(None);
        m.client.request_ordered("ping", None, None, 4).unwrap();
        let sent = m.sent().await;
        // 已结算过的编号：先正常回包，再以超大标记重复到达。
        m.feed(json!({"id": sent["id"], "result": null}));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Reply {
                tag: 4,
                result: Ok(_)
            })
        ));
        m.feed_oversize(
            crate::appserver::envelope::EnvelopeKind::Result,
            Some(sent["id"].clone()),
            None,
            None,
        );
        // 已分配过的编号计为一次上游存活报告。
        assert!(matches!(m.events.recv().await, Some(AppEvent::Responsive)));
        m.feed_oversize(
            crate::appserver::envelope::EnvelopeKind::Result,
            Some(json!(999999)),
            None,
            None,
        );
        m.barrier().await;
        // 未知编号的超大标记什么都没产生。
        assert!(m.events.try_recv().is_err());
        m.client.close().await;
    }

    #[tokio::test]
    async fn 扫描器产出的编号与分发取编号一致() {
        // 接缝用例：用真实 EnvelopeScanner 扫出的标记喂入分发，
        // 核对扫描出的 id 能被 numeric_id 认出（空 result 数组不误判）。
        let mut m = Memory::new(None);
        m.client.request_ordered("ping", None, None, 6).unwrap();
        let sent = m.sent().await;
        let scan = crate::appserver::envelope::EnvelopeScanner::scan(
            format!("{{\"id\":{},\"result\":[]}}", sent["id"].as_u64().unwrap()).as_bytes(),
        );
        assert_eq!(scan.kind, crate::appserver::envelope::EnvelopeKind::Result);
        m.input
            .send(Inbound::Oversize(
                crate::appserver::envelope::OversizeEnvelope {
                    kind: scan.kind,
                    id: scan.id,
                    method: scan.method,
                    thread_id: scan.thread_id,
                    bytes: 12_000_000,
                    limit: 10 * 1024 * 1024,
                },
            ))
            .unwrap();
        // 在途请求被结算成超限错误。
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Reply {
                tag: 6,
                result: Err(AppError::OversizeResult { .. })
            })
        ));
        m.client.close().await;
    }

    #[tokio::test]
    async fn 带方法的超大标记不碰在途请求表() {
        let mut m = Memory::new(None);
        m.client
            .request_ordered("turn/start", None, None, 5)
            .unwrap();
        let sent = m.sent().await;
        // 超大服务端请求标记的编号恰与在途请求相同：不结算它。
        m.feed_oversize(
            crate::appserver::envelope::EnvelopeKind::ServerRequest,
            Some(sent["id"].clone()),
            Some("item/tool/call"),
            None,
        );
        // 随后真正的回包仍正常结算。
        m.feed(json!({"id": sent["id"], "result": {"ok": true}}));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::ObservationGap { thread: None, .. })
        ));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Reply {
                tag: 5,
                result: Ok(_)
            })
        ));
        m.client.close().await;
    }

    #[tokio::test]
    async fn 超大服务端请求回小错误并记所属线程缺口() {
        let mut m = Memory::new(None);
        m.feed_oversize(
            crate::appserver::envelope::EnvelopeKind::ServerRequest,
            Some(json!(42)),
            Some("item/tool/call"),
            Some("t9"),
        );
        let reply = m.sent().await;
        assert_eq!(reply["id"].as_u64(), Some(42));
        assert_eq!(
            reply["error"]["code"].as_i64(),
            Some(proto::code::GENERAL_ERROR)
        );
        assert!(reply["error"].get("data").is_none());
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::ObservationGap { thread: Some(thread), .. }) if thread == "t9"
        ));
        // 同编号的正常服务端请求不被去重表拦住：超大回复已即时清除登记。
        m.feed(json!({"id": 42, "method": "item/tool/call", "params": {}}));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::ServerRequest { .. })
        ));
        m.client.close().await;
    }

    #[tokio::test]
    async fn 超大通知丢弃但记所属线程缺口且顺序不变() {
        let mut m = Memory::new(None);
        m.feed(json!({"method":"before"}));
        m.feed_oversize(
            crate::appserver::envelope::EnvelopeKind::Notification,
            None,
            Some("item/completed"),
            Some("t3"),
        );
        m.feed(json!({"method":"after"}));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Notification { ref method, .. }) if method == "before"
        ));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::ObservationGap { thread: Some(thread), .. }) if thread == "t3"
        ));
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::Notification { ref method, .. }) if method == "after"
        ));
        m.client.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn 无法识别的超大消息记全局缺口且不结算在途请求() {
        let mut m = Memory::new(Some(100));
        m.client.request_ordered("slow", None, None, 6).unwrap();
        m.sent().await;
        m.feed_oversize(
            crate::appserver::envelope::EnvelopeKind::Unrecognized,
            None,
            None,
            Some("t4"),
        );
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::ObservationGap { thread: None, .. })
        ));
        // 在途请求未被结算：正常超时仍按本地截止到达。
        tokio::time::advance(Duration::from_millis(150)).await;
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::TimedOut { tag: 6, .. })
        ));
        m.client.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn 超大迟到回包以迟到事件交付同样形状的错误() {
        let mut m = Memory::new(Some(100));
        m.client.request_ordered("slow", None, None, 7).unwrap();
        let sent = m.sent().await;
        tokio::time::advance(Duration::from_millis(150)).await;
        assert!(matches!(
            m.events.recv().await,
            Some(AppEvent::TimedOut { tag: 7, .. })
        ));
        m.feed_oversize(
            crate::appserver::envelope::EnvelopeKind::Error { code: -32002 },
            Some(sent["id"].clone()),
            None,
            None,
        );
        match m.events.recv().await.unwrap() {
            AppEvent::LateReply { tag, result } => {
                assert_eq!(tag, 7);
                match &result {
                    Err(AppError::OversizeError { code, method, .. }) => {
                        assert_eq!(*code, -32002);
                        assert_eq!(method, "slow");
                    }
                    other => panic!("{other:?}"),
                }
            }
            other => panic!("{other:?}"),
        }
        m.client.close().await;
    }
}

#[cfg(test)]
mod relation_retirement_tests {
    use super::*;
    use crate::claim::{Action, Event, HeldRequest, Machine, TimerKind};
    use crate::relations::{MAX_TOMBSTONES, TOMBSTONE_MS};
    use serde_json::json;

    #[tokio::test]
    async fn rpc去重随关系墓碑有界退役() {
        let (_sender, inbound) = mpsc::unbounded_channel();
        let (output, _receiver) = mpsc::unbounded_channel::<String>();
        let (client, mut events) = new_client(inbound, output, || async {}, None);
        let mut machine = Machine::new(true);
        for id in 0..MAX_TOMBSTONES + 20 {
            let message = proto::request(
                json!(id),
                "item/tool/call",
                Some(json!({"threadId":"外部"})),
            );
            client.shared.dispatch(&message.to_string());
            assert!(matches!(
                events.recv().await,
                Some(AppEvent::ServerRequest { .. })
            ));
            client.shared.dispatch(&message.to_string());
            assert!(events.try_recv().is_err(), "墓碑退役前 RPC 必须去重");
            let (next, actions) = crate::claim::step(
                machine,
                Event::Notification {
                    method: "serverRequest/resolved".into(),
                    params: Some(json!({"threadId":"外部","requestId":id})),
                },
            );
            machine = next;
            for action in actions {
                if let Action::ForgetServerRequest { request_key } = action {
                    client.forget_server_request(&request_key);
                }
            }
            assert!(client.shared.state.lock().unwrap().server_requests.len() <= MAX_TOMBSTONES);
        }
        // resolved 先到时，迟到请求虽进入 RPC 仍由关系墓碑拦住。
        let (_, generation) = machine.relations.aux.tombstone_timer.unwrap();
        let mut actions = Vec::new();
        let id = json!(MAX_TOMBSTONES + 19);
        assert!(machine.route_child_request(
            &HeldRequest {
                id,
                forward_id: "迟到".into(),
                method: "item/tool/call".into(),
                params: Some(json!({"threadId":"外部"}))
            },
            &mut actions
        ));
        assert!(machine.relations.requests.is_empty());
        machine.clock.mono_ms += TOMBSTONE_MS;
        machine.relation_timer(
            TimerKind::TombstoneExpire {
                conn_epoch: 0,
                generation,
            },
            &mut actions,
        );
        for action in actions {
            if let Action::ForgetServerRequest { request_key } = action {
                client.forget_server_request(&request_key);
            }
        }
        assert!(client
            .shared
            .state
            .lock()
            .unwrap()
            .server_requests
            .is_empty());
        assert!(machine.relations.tombstones.is_empty());
    }
}
