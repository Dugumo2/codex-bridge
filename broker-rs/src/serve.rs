//! `cxb-broker serve` 的启动流程。
//!
//! 顺序：
//! 1. 接入平台级进程回收（Windows 创建 Job 并把自身加入，Unix 为无操作；失败只告警）；
//! 2. **先抢本机端点**（工作区互斥）：抢不到说明已有 broker 在服务这个工作区，静默退出 0，什么都不启动；
//! 3. 立即启动接入循环：客户端此后就能连上，消息在 core 邮箱里排队；
//! 4. 按选档结果接入 app-server（auto 依次试共享第 1、2 档，再拉起私有 app-server）并完成握手；
//!    失败时写明原因、以 1 退出，排队的连接随进程退出断开；
//! 5. 把 app-server 事件接进同一个邮箱，启动 core，直到关闭完成。

use crate::i18n::trf;
use tokio::sync::mpsc;

use crate::appserver::private::PrivateOptions;
use crate::appserver::select::{self, ServerEnv};
use crate::appserver::AppConnection;
use crate::cli::ServeConfig;
use crate::core::{Core, CoreConfig, CoreMsg};
use crate::endpoint::Endpoint;
use crate::error::BrokerError;
use crate::ipc::server::{spawn_accept_loop, BindError, ConnConfig, PipeListener};
use crate::job::BrokerJob;
use crate::store::{self, BrokerInfo, Loaded, StoreConfig, StoreError, StoreHandle};
use crate::watchdog::{self, Health};

/// 运行 serve，返回进程退出码。`launched_breakaway` 来自 launch 的隐藏参数，直接启动时为 None。
pub fn run(config: ServeConfig, launched_breakaway: Option<bool>) -> Result<i32, BrokerError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let code = runtime.block_on(serve(config, launched_breakaway));
    // 不无限等后台任务（例如阻塞读 stderr 的线程）：关闭流程已经回收了子进程，剩下的由 Job 兜底。
    runtime.shutdown_timeout(std::time::Duration::from_millis(500));
    code
}

/// Unix 信号走 core 邮箱，和空闲关闭进入同一条正常关闭流程。
/// 启动期间也通知启动流程停止等待：否则一个不应答握手的 app-server 会让 SIGTERM 排队到 core 启动之后。
#[cfg(unix)]
fn spawn_signal_shutdown(
    mailbox: mpsc::UnboundedSender<CoreMsg>,
    startup_shutdown: std::sync::Arc<tokio::sync::Notify>,
) {
    use tokio::signal::unix::{signal, SignalKind};

    fn stream(kind: SignalKind, label: &str) -> Option<tokio::signal::unix::Signal> {
        match signal(kind) {
            Ok(stream) => Some(stream),
            Err(error) => {
                tracing::warn!(%error, signal = label, "无法监听关闭信号，broker 只能靠客户端或空闲关闭");
                None
            }
        }
    }

    let mut terminate = stream(SignalKind::terminate(), "SIGTERM");
    let mut interrupt = stream(SignalKind::interrupt(), "SIGINT");
    let mut hangup = stream(SignalKind::hangup(), "SIGHUP");
    if terminate.is_none() || interrupt.is_none() || hangup.is_none() {
        return;
    }
    tokio::spawn(async move {
        let received = tokio::select! {
            _ = terminate.as_mut().unwrap().recv() => "SIGTERM",
            _ = interrupt.as_mut().unwrap().recv() => "SIGINT",
            _ = hangup.as_mut().unwrap().recv() => "SIGHUP",
        };
        tracing::info!(signal = received, "收到关闭信号，broker 正常关闭");
        startup_shutdown.notify_one();
        let _ = mailbox.send(CoreMsg::ShutdownRequested);
    });
}

async fn serve(config: ServeConfig, launched_breakaway: Option<bool>) -> Result<i32, BrokerError> {
    let parent_job = crate::job::detect_parent_job(launched_breakaway);
    // Job 句柄保存在进程级静态变量里，活到进程退出；进程退出时由系统关闭，Job 里的子进程随之结束。
    if let Err(e) = BrokerJob::adopt_for_process_lifetime() {
        tracing::warn!(error = %e, "无法把 broker 加入 Job，子进程只能靠关闭流程回收");
    }

    let (transport_name, endpoint) = match &config.endpoint {
        Endpoint::Pipe(name) => (name.clone(), format!("pipe:{name}")),
        Endpoint::Unix(path) => {
            let path = path.to_string_lossy().into_owned();
            (path.clone(), format!("unix:{path}"))
        }
    };
    let supported = match &config.endpoint {
        Endpoint::Pipe(_) => cfg!(windows),
        Endpoint::Unix(_) => cfg!(unix),
    };
    if !supported {
        return Err(BrokerError::UnsupportedEndpoint(endpoint));
    }

    // 关闭信号必须在端点可连接之前登记：绑定后才登记的话，这段时间里收到 SIGTERM 会按默认动作退出并留下套接字。
    let (mailbox, inbox) = mpsc::unbounded_channel::<CoreMsg>();
    #[cfg(unix)]
    let startup_shutdown = std::sync::Arc::new(tokio::sync::Notify::new());
    #[cfg(unix)]
    spawn_signal_shutdown(mailbox.clone(), startup_shutdown.clone());

    let listener = match PipeListener::bind_first(&transport_name) {
        Ok(listener) => listener,
        Err(BindError::Taken) => {
            eprintln!("{}", trf!("[cxb-broker] {transport_name} 已被另一个 broker 占用，本进程退出", "[cxb-broker] {transport_name} is already used by another broker; this process exits"));
            return Ok(0);
        }
        Err(BindError::Io(e)) => return Err(e.into()),
    };

    // 调试构建专用：在端点刚可连接时停留，供测试在这一时段发送关闭信号。
    #[cfg(debug_assertions)]
    if let Some(pause) = std::env::var("CXB_TEST_PAUSE_AFTER_BIND_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
    }
    let conn_mailbox = mailbox.clone();
    let accept = spawn_accept_loop(listener, ConnConfig::default(), move |ev| {
        let _ = conn_mailbox.send(CoreMsg::Conn(ev));
    });
    tracing::info!(endpoint = %transport_name, idle_timeout_ms = config.idle_timeout.as_millis() as u64, "已占用本机端点，等待 app-server 握手");

    let options = PrivateOptions {
        cwd: config.cwd.clone(),
        ..PrivateOptions::default()
    };
    // 环境变量已给出模式时不碰磁盘；否则读 config.json（有字节与时间上限，见 select::load_config）。
    let mut server_env = ServerEnv::from_env();
    if server_env.needs_config() {
        server_env.load_config(store::data_root().ok()).await;
    }
    let resolved = select::resolve(&server_env);
    tracing::info!(mode = ?resolved.mode, source = %resolved.source, socket = %resolved.socket_path.display(), "选定 app-server 接入方式");
    let startup = async {
        tokio::join!(
            select::connect_app_server(&resolved, options),
            open_store(&config, &endpoint, mailbox.clone(), &parent_job)
        )
    };
    #[cfg(unix)]
    let (connection, storage) = tokio::select! {
        _ = startup_shutdown.notified() => {
            tracing::info!("启动期间收到关闭信号，取消 app-server 握手");
            accept.stop().await;
            return Ok(0);
        }
        result = startup => result,
    };
    #[cfg(windows)]
    let (connection, storage) = startup.await;
    let (store, loaded) = match storage {
        Ok(value) => value,
        Err(StoreError::Superseded { file }) => {
            tracing::error!(%file, "已有更新的 broker，启动取消");
            if let Ok(connection) = connection {
                connection.handle.close().await;
            }
            accept.stop().await;
            return Ok(0);
        }
        Err(error) => {
            tracing::warn!(%error, "打开存储失败，本次不写盘并继续服务");
            (None, Loaded::default())
        }
    };
    let AppConnection {
        handle,
        mut events,
        server,
        user_agent,
    } = match connection {
        Ok(connection) => connection,
        Err(e) => {
            tracing::error!(error = %e, "连接 app-server 失败");
            // 两种失败的说明都以「连接 Codex … 失败：」开头，不再加前缀。
            eprintln!("[cxb-broker] {e}");
            return Ok(1);
        }
    };
    tracing::info!(
        ?server,
        user_agent = user_agent.as_deref().unwrap_or(""),
        "app-server 握手完成"
    );
    #[cfg(windows)]
    let listening_endpoint = &transport_name;
    #[cfg(unix)]
    let listening_endpoint = &endpoint;
    eprintln!(
        "[cxb-broker] Listening on {listening_endpoint} (idle timeout: {}ms)",
        config.idle_timeout.as_millis()
    );

    // 入站积压安全阀与 core 看门狗（crate::watchdog）：转发前计字节，core 处理完扣回。
    let health = Health::new();
    let app_mailbox = mailbox.clone();
    let inflow = health.clone();
    tokio::spawn(async move {
        while let Some(ev) = events.recv().await {
            let (inflight, over) = inflow.admit(watchdog::event_bytes(&ev));
            if let Some(reason) = over {
                watchdog::exit_on_trip(reason);
            }
            // 发送失败时消息连同守卫一起被丢弃，守卫扣回。
            if app_mailbox
                .send(CoreMsg::AppIn {
                    event: ev,
                    inflight,
                })
                .is_err()
            {
                break;
            }
        }
    });
    let probe_mailbox = mailbox.clone();
    if let Err(error) = watchdog::spawn(
        health.clone(),
        watchdog::PROBE_INTERVAL,
        watchdog::STALL_LIMIT,
        move |seq| probe_mailbox.send(CoreMsg::WatchdogProbe(seq)).is_ok(),
        watchdog::exit_on_trip,
    ) {
        tracing::warn!(%error, "无法启动 core 看门狗线程，继续运行但不看守");
    }

    let core = Core::new(
        CoreConfig {
            idle_timeout: config.idle_timeout,
            server,
            workspace: config.cwd.clone(),
        },
        handle,
        mailbox,
        accept,
    );
    // 复用有期限初始化得到的工作区目录名；存储不可用时用不碰磁盘的词法标识。
    let workspace_key = Some(loaded.workspace_key.clone())
        .filter(|key| !key.is_empty())
        .unwrap_or_else(|| store::workspace_key_lexical(&config.cwd));
    Ok(core
        .with_health(health)
        .with_parent_job(&parent_job)
        .with_store(store, loaded)
        .with_workspace_key(workspace_key)
        .run(inbox)
        .await)
}

/// 打开数据目录；调用方在抢到管道名之后、与 app-server 握手并发调用。
async fn open_store(
    config: &ServeConfig,
    endpoint: &str,
    mailbox: mpsc::UnboundedSender<CoreMsg>,
    parent_job: &crate::job::ParentJob,
) -> Result<(Option<StoreHandle>, Loaded), StoreError> {
    // 读环境变量与进程创建时间都很快，但仍不占用 tokio 工作线程。
    let (root, proc_start_ft) = tokio::task::spawn_blocking(|| {
        Ok::<_, StoreError>((store::data_root()?, store::process_start_ft()))
    })
    .await
    .map_err(|error| {
        StoreError::Io(std::io::Error::other(trf!(
            "存储初始化任务退出：{error}",
            "The storage initialization task exited: {error}"
        )))
    })??;
    let (handle, loaded) = store::open(StoreConfig {
        root,
        workspace: config.cwd.clone(),
        broker: BrokerInfo {
            pid: std::process::id(),
            proc_start_ft,
            epoch: 0,
            endpoint: endpoint.to_owned(),
            broker_version: env!("CARGO_PKG_VERSION").into(),
            survives_parent_job: Some(parent_job.survives),
            parent_job: Some(parent_job.evidence.clone()),
        },
        on_event: Box::new(move |event| {
            let _ = mailbox.send(CoreMsg::Store(event));
        }),
    })
    .await?;
    Ok((Some(handle), loaded))
}
