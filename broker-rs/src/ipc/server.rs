//! 本机 IPC 服务端与连接读写任务。
//!
//! Windows 使用命名管道，Unix 使用 domain socket；接入后的读写循环、分帧、10 MiB 上限和
//! 关闭期间的拒绝模式只有一份：
//! - **只有第一个实例**能抢占端点。Windows 用 `first_pipe_instance(true)` 抢管道名；Unix 先锁
//!   `<路径>.lock`，再清理崩溃留下的旧套接字文件并绑定新套接字。
//! - **关闭期间不释放端点**：进入拒绝模式后接入循环照常接连接，但连接一进来就立即断开；
//!   只有收到停止信号、监听端点被丢弃时，端点才释放。Unix 在丢弃时先删套接字文件，再释放锁。
//! - 连接一建立就启动读写任务，读到的消息投进 core 的邮箱；core 在 app-server 握手完成之前不处理
//!   邮箱，消息就在邮箱里排队，客户端看到的效果与上游「握手后才 bind」一致。
//!
//! 本模块不认识 core 的类型：事件通过调用方给的 sink 闭包投出，保证与其他来源进入同一个邮箱、
//! 按到达顺序处理。

use std::io;
use std::sync::Arc;
#[cfg(any(windows, test))]
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;

#[cfg(windows)]
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

use crate::ipc::frame::{LineFramer, MAX_PENDING_BYTES};

#[cfg(windows)]
type ConnStream = NamedPipeServer;
#[cfg(unix)]
type ConnStream = UnixStream;

/// 连接编号，在本 broker 进程内单调递增、不复用。
pub type ConnId = u64;

/// core 发给某个连接写任务的指令。
#[derive(Debug)]
pub enum WriterCmd {
    /// 写出一行（调用方已带好结尾的 `\n`）。
    Line(String),
    /// 写完之前排队的内容后关闭连接（本机流没有半关闭，
    /// 这里在写完后同时结束读任务，使传输句柄真正关闭，客户端读到连接结束）。
    /// `done` 在写完、关闭之后被触发，关闭流程据此等连接排空。
    Close { done: Option<oneshot::Sender<()>> },
}

/// 连接为什么结束。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    /// 客户端关闭了连接。
    Eof,
    /// 未换行的数据超过上限，broker 主动断开。
    Overflow,
    /// 读出错（通常是客户端异常断开）。
    ReadError(String),
}

/// 接入层投给 core 的事件。同一连接的事件按发生顺序投出：先 `Connected`，再若干 `Message`，最后 `Closed`。
#[derive(Debug)]
pub enum ConnEvent {
    Connected {
        conn: ConnId,
        writer: mpsc::UnboundedSender<WriterCmd>,
    },
    /// 一行解析后的消息；解析失败时为错误说明，core 据此回 -32700。
    Message {
        conn: ConnId,
        message: Result<Value, String>,
    },
    Closed {
        conn: ConnId,
        reason: CloseReason,
    },
}

/// 抢占端点失败的原因。
#[derive(Debug)]
pub enum BindError {
    /// 端点已被别的进程占用（另一个 broker 已在服务这个工作区）。
    Taken,
    Io(io::Error),
}

/// 持有当前监听端点的服务端。
#[cfg(windows)]
#[derive(Debug)]
pub struct PipeListener {
    name: String,
    current: NamedPipeServer,
}

#[cfg(windows)]
impl PipeListener {
    /// 以首实例抢占管道名。同名管道已存在时返回 [`BindError::Taken`]（实测错误类别为权限不足）。
    pub fn bind_first(name: &str) -> Result<Self, BindError> {
        match ServerOptions::new().first_pipe_instance(true).create(name) {
            Ok(current) => Ok(Self {
                name: name.to_owned(),
                current,
            }),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Err(BindError::Taken),
            Err(e) => Err(BindError::Io(e)),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// 等下一个客户端连上，返回已连接的实例；返回前已建好替补的监听实例。
    async fn accept(&mut self) -> io::Result<ConnStream> {
        let connected = self.current.connect().await;
        // 不论这次接入成败，都先建好下一个实例再交出（或丢弃）当前实例，保证管道名一直被占着。
        let next = self.create_next().await;
        let previous = std::mem::replace(&mut self.current, next);
        connected.map(|()| previous)
    }

    async fn create_next(&self) -> NamedPipeServer {
        let mut delay = Duration::from_millis(10);
        loop {
            match ServerOptions::new().create(&self.name) {
                Ok(server) => return server,
                Err(e) => {
                    tracing::error!(pipe = %self.name, error = %e, "创建下一个监听实例失败，稍后重试");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(1));
                }
            }
        }
    }
}

/// 持有 Unix 监听套接字与单实例锁的服务端。
#[cfg(unix)]
#[derive(Debug)]
pub struct PipeListener {
    name: String,
    listener: UnixListener,
    path: std::path::PathBuf,
    identity: Option<(u64, u64)>,
    _lock: std::fs::File,
}

#[cfg(unix)]
fn fallback_directory() -> std::path::PathBuf {
    std::path::Path::new("/tmp").join(format!("cxb-{}", unsafe { libc::getuid() }))
}

#[cfg(unix)]
fn insecure_fallback(path: &std::path::Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        crate::i18n::trf!(
            "Unix 套接字回退目录不安全：{}（必须归当前用户所有且权限为 0700）", "The fallback directory for Unix sockets is not safe: {} (it must belong to the current user with mode 0700)",
            path.display()
        ),
    )
}

#[cfg(unix)]
fn check_fallback_directory(path: &std::path::Path) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !crate::unix_dir::user_private_directory(&metadata, unsafe { libc::getuid() }) {
        return Err(insecure_fallback(path));
    }
    Ok(())
}

/// 不跟随符号链接地新建单层目录，创建时就带 0700；返回本次是否新建。
#[cfg(unix)]
fn create_private_directory(path: &std::path::Path) -> io::Result<bool> {
    use std::os::unix::fs::DirBuilderExt;

    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn tighten_created_directory(path: &std::path::Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // umask 可能去掉属主位；只对本次新建的目录收紧权限。
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

/// 准备套接字父目录。`/tmp/cxb-<uid>` 是跨数据根共享的回退目录：本次新建才收紧权限，
/// 已有对象先按符号链接本身核验，核验通过前不改任何权限。其他父目录只有在本进程创建时才收紧为 0700，
/// 避免改动调用方已有目录。
#[cfg(unix)]
fn prepare_socket_directory(path: &std::path::Path) -> io::Result<()> {
    prepare_socket_directory_in(path, &fallback_directory())
}

#[cfg(unix)]
fn prepare_socket_directory_in(
    path: &std::path::Path,
    fallback: &std::path::Path,
) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    let Some(parent) = path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            crate::i18n::tr(
                "Unix 套接字路径没有父目录",
                "The Unix socket path has no parent directory",
            ),
        ));
    };
    if parent == fallback {
        if create_private_directory(parent)? {
            tighten_created_directory(parent)?;
        }
        return check_fallback_directory(parent);
    }
    let created = match create_private_directory(parent) {
        Ok(created) => created,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(grandparent) = parent.parent() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(grandparent)?;
            }
            create_private_directory(parent)?
        }
        Err(error) => return Err(error),
    };
    if created {
        tighten_created_directory(parent)?;
    }
    Ok(())
}

/// 文件锁锁住的是打开的文件对象：运行中锁文件被临时目录清理删掉后，新实例能锁住新建的锁文件。
/// 因此删除旧套接字前还要确认它已无人服务：能连上说明另一个 broker 仍在服务，拒绝连接才是崩溃残留。
#[cfg(unix)]
fn stale_socket(path: &std::path::Path) -> io::Result<bool> {
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn file_identity(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    std::fs::symlink_metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

#[cfg(unix)]
impl PipeListener {
    /// 抢占 Unix 套接字端点：先锁 `<路径>.lock`，锁不住说明另一个 broker 仍持有端点；
    /// 拿到锁后才清理崩溃留下的旧套接字文件并绑定。锁文件本身不删除，避免解锁与重新抢占之间出竞态。
    pub fn bind_first(name: &str) -> Result<Self, BindError> {
        use std::fs::{OpenOptions, TryLockError};
        use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};

        let path = std::path::PathBuf::from(name);
        prepare_socket_directory(&path).map_err(BindError::Io)?;
        let mut lock_name = path.as_os_str().to_os_string();
        lock_name.push(".lock");
        let lock_path = std::path::PathBuf::from(lock_name);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(BindError::Io)?;
        let mut permissions = std::fs::metadata(&lock_path)
            .map_err(BindError::Io)?
            .permissions();
        permissions.set_mode(0o600);
        std::fs::set_permissions(&lock_path, permissions).map_err(BindError::Io)?;
        if let Err(error) = lock.try_lock() {
            return match error {
                TryLockError::WouldBlock => Err(BindError::Taken),
                TryLockError::Error(error) => Err(BindError::Io(error)),
            };
        }
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_socket() => {
                if !stale_socket(&path).map_err(BindError::Io)? {
                    return Err(BindError::Taken);
                }
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(BindError::Io(error)),
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(BindError::Io(error)),
        }
        let listener = match UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(error) => return Err(BindError::Io(error)),
        };
        let mut permissions = std::fs::metadata(&path)
            .map_err(BindError::Io)?
            .permissions();
        permissions.set_mode(0o600);
        if let Err(error) = std::fs::set_permissions(&path, permissions) {
            let _ = std::fs::remove_file(&path);
            return Err(BindError::Io(error));
        }
        let identity = file_identity(&path);
        Ok(Self {
            name: name.to_owned(),
            listener,
            path,
            identity,
            _lock: lock,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    async fn accept(&mut self) -> io::Result<ConnStream> {
        self.listener
            .accept()
            .await
            .map(|(stream, _address)| stream)
    }
}

#[cfg(unix)]
impl Drop for PipeListener {
    fn drop(&mut self) {
        // 先删除套接字，之后 `_lock` 随结构释放；锁文件保留，供下次启动重新加锁。
        // 路径上已换成别的实例的套接字时不删：它属于仍在服务的新端点。
        if self.identity.is_some() && file_identity(&self.path) == self.identity {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// 接入循环的控制端。
#[derive(Debug)]
pub struct AcceptControl {
    refuse: watch::Sender<bool>,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl AcceptControl {
    /// 进入拒绝模式：之后接入的连接立即断开，但端点继续占着。
    pub fn refuse_new(&self) {
        let _ = self.refuse.send(true);
    }

    /// 停止接入循环并释放端点，等循环真正退出后返回。
    pub async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = (&mut self.task).await;
    }
}

/// 每个连接任务的配置。
#[derive(Debug, Clone, Copy)]
pub struct ConnConfig {
    /// 单连接未换行数据上限，缺省 10 MiB。
    pub max_pending_bytes: usize,
    /// 读缓冲大小。
    pub read_chunk: usize,
}

impl Default for ConnConfig {
    fn default() -> Self {
        Self {
            max_pending_bytes: MAX_PENDING_BYTES,
            read_chunk: 64 * 1024,
        }
    }
}

/// 启动接入循环。`sink` 收到的事件应原样投进 core 邮箱。
pub fn spawn_accept_loop<F>(
    mut listener: PipeListener,
    config: ConnConfig,
    sink: F,
) -> AcceptControl
where
    F: Fn(ConnEvent) + Send + Sync + 'static,
{
    let sink = Arc::new(sink);
    let (refuse_tx, refuse_rx) = watch::channel(false);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let mut next_conn: ConnId = 1;
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => match accepted {
                    Ok(stream) => {
                        if *refuse_rx.borrow() {
                            tracing::debug!("broker 正在关闭，断开新连接");
                            drop(stream);
                            continue;
                        }
                        let conn = next_conn;
                        next_conn += 1;
                        start_connection(conn, stream, config, Arc::clone(&sink));
                    }
                    Err(e) => tracing::warn!(error = %e, "接入客户端失败"),
                },
            }
        }
        tracing::debug!(endpoint = %listener.name(), "接入循环结束，释放端点");
    });
    AcceptControl {
        refuse: refuse_tx,
        stop: Some(stop_tx),
        task,
    }
}

fn start_connection<F>(conn: ConnId, stream: ConnStream, config: ConnConfig, sink: Arc<F>)
where
    F: Fn(ConnEvent) + Send + Sync + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let (writer_tx, writer_rx) = mpsc::unbounded_channel();
    // 先投 Connected，再启动读任务：同一连接的事件在邮箱里一定先于它的消息。
    sink(ConnEvent::Connected {
        conn,
        writer: writer_tx,
    });
    let read_task = tokio::spawn(read_loop(conn, reader, config, Arc::clone(&sink)));
    tokio::spawn(write_loop(writer, writer_rx, read_task.abort_handle()));
}

async fn read_loop<F>(
    conn: ConnId,
    mut reader: ReadHalf<ConnStream>,
    config: ConnConfig,
    sink: Arc<F>,
) where
    F: Fn(ConnEvent) + Send + Sync + 'static,
{
    let mut framer = LineFramer::with_limit(config.max_pending_bytes);
    let mut buf = vec![0u8; config.read_chunk];
    let reason = loop {
        match reader.read(&mut buf).await {
            Ok(0) => break CloseReason::Eof,
            Ok(n) => match framer.push(&buf[..n]) {
                Ok(lines) => {
                    for line in lines {
                        let message =
                            serde_json::from_str::<Value>(&line).map_err(|e| e.to_string());
                        sink(ConnEvent::Message { conn, message });
                    }
                }
                Err(overflow) => {
                    tracing::warn!(conn, %overflow, "客户端未换行数据超过上限，断开连接");
                    break CloseReason::Overflow;
                }
            },
            Err(e) => break CloseReason::ReadError(e.to_string()),
        }
    };
    sink(ConnEvent::Closed { conn, reason });
}

async fn write_loop(
    mut writer: WriteHalf<ConnStream>,
    mut commands: mpsc::UnboundedReceiver<WriterCmd>,
    reader: AbortHandle,
) {
    while let Some(cmd) = commands.recv().await {
        match cmd {
            WriterCmd::Line(line) => {
                if let Err(e) = writer.write_all(line.as_bytes()).await {
                    tracing::debug!(error = %e, "写客户端失败，连接可能已断开");
                    break;
                }
            }
            WriterCmd::Close { done } => {
                let _ = writer.flush().await;
                // 结束读任务，读写两半都释放后传输句柄才真正关闭。
                reader.abort();
                drop(writer);
                if let Some(done) = done {
                    let _ = done.send(());
                }
                return;
            }
        }
    }
    // 发送端被丢弃（core 已忘记这个连接）时也走到这里：写半随之释放。
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::time::{sleep, timeout, Instant};

    #[cfg(windows)]
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
    #[cfg(unix)]
    use tokio::net::UnixStream;

    #[cfg(windows)]
    type ClientStream = NamedPipeClient;
    #[cfg(unix)]
    type ClientStream = UnixStream;

    #[cfg(windows)]
    fn unique_endpoint_name() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        format!(
            r"\\.\pipe\cxb-ipc-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[cfg(unix)]
    fn unique_endpoint_name() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        // macOS 的套接字路径上限约 104 字节；/var/folders 下的 TMPDIR 太长。
        std::path::Path::new("/tmp")
            .join(format!(
                "cxb-ipc-test-{}-{}.sock",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ))
            .to_string_lossy()
            .into_owned()
    }

    #[cfg(windows)]
    async fn open_client(name: &str) -> ClientStream {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match ClientOptions::new().open(name) {
                Ok(c) => return c,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    sleep(Duration::from_millis(10)).await;
                }
                Err(e) => panic!("连接管道失败：{e}"),
            }
        }
    }

    #[cfg(unix)]
    async fn open_client(name: &str) -> ClientStream {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match UnixStream::connect(name).await {
                Ok(c) => return c,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    sleep(Duration::from_millis(10)).await;
                }
                Err(e) => panic!("连接套接字失败：{e}"),
            }
        }
    }

    type Events = Arc<Mutex<Vec<ConnEvent>>>;

    fn collecting_sink() -> (Events, impl Fn(ConnEvent) + Send + Sync + 'static) {
        let events: Events = Arc::default();
        let sink_events = Arc::clone(&events);
        (events, move |ev| sink_events.lock().unwrap().push(ev))
    }

    async fn wait_until(events: &Events, pred: impl Fn(&[ConnEvent]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pred(&events.lock().unwrap()) {
            assert!(Instant::now() < deadline, "等待事件超时");
            sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn 同名首实例被拒() {
        let name = unique_endpoint_name();
        let _first = PipeListener::bind_first(&name).expect("首实例");
        assert!(matches!(
            PipeListener::bind_first(&name),
            Err(BindError::Taken)
        ));
    }

    #[tokio::test]
    async fn 十个客户端并发连接都能收发() {
        let name = unique_endpoint_name();
        let listener = PipeListener::bind_first(&name).unwrap();
        let (events, sink) = collecting_sink();
        let control = spawn_accept_loop(listener, ConnConfig::default(), sink);

        let mut clients = Vec::new();
        for i in 0..10 {
            let mut c = open_client(&name).await;
            c.write_all(format!("{{\"id\":{i}}}\n").as_bytes())
                .await
                .unwrap();
            clients.push(c);
        }
        wait_until(&events, |evs| {
            evs.iter()
                .filter(|e| matches!(e, ConnEvent::Message { .. }))
                .count()
                == 10
        })
        .await;

        // 通过各自的写任务回一行，客户端都能收到。
        let writers: Vec<_> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                ConnEvent::Connected { writer, .. } => Some(writer.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(writers.len(), 10);
        for w in &writers {
            w.send(WriterCmd::Line("{\"ok\":true}\n".into())).unwrap();
        }
        for c in clients {
            let mut line = String::new();
            timeout(
                Duration::from_secs(5),
                BufReader::new(c).read_line(&mut line),
            )
            .await
            .expect("读回包超时")
            .unwrap();
            assert_eq!(line, "{\"ok\":true}\n");
        }
        control.stop().await;
    }

    #[tokio::test]
    async fn 坏_json_以错误说明投出() {
        let name = unique_endpoint_name();
        let (events, sink) = collecting_sink();
        let control = spawn_accept_loop(
            PipeListener::bind_first(&name).unwrap(),
            ConnConfig::default(),
            sink,
        );
        let mut c = open_client(&name).await;
        c.write_all(b"not json\n").await.unwrap();
        wait_until(&events, |evs| {
            evs.iter().any(|e| {
                matches!(
                    e,
                    ConnEvent::Message {
                        message: Err(_),
                        ..
                    }
                )
            })
        })
        .await;
        control.stop().await;
    }

    #[tokio::test]
    async fn 未换行数据超限时断开() {
        let name = unique_endpoint_name();
        let (events, sink) = collecting_sink();
        let config = ConnConfig {
            max_pending_bytes: 1024,
            read_chunk: 256,
        };
        let control = spawn_accept_loop(PipeListener::bind_first(&name).unwrap(), config, sink);
        let mut c = open_client(&name).await;
        c.write_all(&vec![b'x'; 4096]).await.unwrap();
        wait_until(&events, |evs| {
            evs.iter().any(|e| {
                matches!(
                    e,
                    ConnEvent::Closed {
                        reason: CloseReason::Overflow,
                        ..
                    }
                )
            })
        })
        .await;
        control.stop().await;
    }

    #[tokio::test]
    async fn 拒绝模式下新连接立即断开但端点仍被占用() {
        let name = unique_endpoint_name();
        let (events, sink) = collecting_sink();
        let control = spawn_accept_loop(
            PipeListener::bind_first(&name).unwrap(),
            ConnConfig::default(),
            sink,
        );
        control.refuse_new();
        let c = open_client(&name).await;
        let mut line = String::new();
        let n = timeout(
            Duration::from_secs(5),
            BufReader::new(c).read_line(&mut line),
        )
        .await
        .expect("应很快读到连接结束")
        .unwrap_or(0);
        assert_eq!(n, 0, "被拒绝的连接应直接结束");
        assert!(
            events.lock().unwrap().is_empty(),
            "被拒绝的连接不应投出事件"
        );
        assert!(matches!(
            PipeListener::bind_first(&name),
            Err(BindError::Taken)
        ));

        control.stop().await;
        // 停止后端点立即可以重新抢占。
        assert!(PipeListener::bind_first(&name).is_ok());
    }

    #[tokio::test]
    async fn close_指令写完后关闭连接() {
        let name = unique_endpoint_name();
        let (events, sink) = collecting_sink();
        let control = spawn_accept_loop(
            PipeListener::bind_first(&name).unwrap(),
            ConnConfig::default(),
            sink,
        );
        let c = open_client(&name).await;
        wait_until(&events, |evs| {
            evs.iter().any(|e| matches!(e, ConnEvent::Connected { .. }))
        })
        .await;
        let writer = match &events.lock().unwrap()[0] {
            ConnEvent::Connected { writer, .. } => writer.clone(),
            _ => unreachable!(),
        };
        writer
            .send(WriterCmd::Line("{\"bye\":1}\n".into()))
            .unwrap();
        let (done_tx, done_rx) = oneshot::channel();
        writer
            .send(WriterCmd::Close {
                done: Some(done_tx),
            })
            .unwrap();
        let mut reader = BufReader::new(c);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert_eq!(line, "{\"bye\":1}\n");
        line.clear();
        let n = timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("应读到连接结束")
            .unwrap_or(0);
        assert_eq!(n, 0);
        timeout(Duration::from_secs(5), done_rx)
            .await
            .expect("应收到写完回执")
            .unwrap();
        control.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_残留套接字文件能接管() {
        let name = unique_endpoint_name();
        let stale = std::os::unix::net::UnixListener::bind(&name).expect("制造残留套接字");
        drop(stale);
        assert!(std::path::Path::new(&name).exists());
        let listener = PipeListener::bind_first(&name).expect("应清理残留并接管");
        control_cleanup(listener).await;
    }

    #[cfg(unix)]
    async fn control_cleanup(listener: PipeListener) {
        let (events, sink) = collecting_sink();
        let control = spawn_accept_loop(listener, ConnConfig::default(), sink);
        control.stop().await;
        assert!(events.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_套接字与锁文件是0600_新建父目录是0700() {
        use std::os::unix::fs::PermissionsExt;

        let salt = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::path::Path::new("/tmp")
            .join(format!("cxb-ipc-mode-{}-{salt}", std::process::id()));
        let path = root.join("run").join("broker.sock");
        let name = path.to_string_lossy().into_owned();
        let listener = PipeListener::bind_first(&name).expect("绑定套接字");
        let socket_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let lock_mode = std::fs::metadata(root.join("run/broker.sock.lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let directory_mode = std::fs::metadata(root.join("run"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(socket_mode, 0o600);
        assert_eq!(lock_mode, 0o600);
        assert_eq!(directory_mode, 0o700);
        drop(listener);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    fn unique_directory(label: &str) -> std::path::PathBuf {
        let salt = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::path::Path::new("/tmp")
            .join(format!("cxb-ipc-{label}-{}-{salt}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        root
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_锁文件被清理后仍在服务的端点不被接管() {
        let name = unique_endpoint_name();
        let first = PipeListener::bind_first(&name).expect("首实例绑定");
        std::fs::remove_file(format!("{name}.lock")).expect("模拟临时目录清理删除锁文件");
        assert!(matches!(
            PipeListener::bind_first(&name),
            Err(BindError::Taken)
        ));
        assert!(
            std::os::unix::net::UnixStream::connect(&name).is_ok(),
            "首实例的端点必须仍可连接"
        );
        drop(first);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_端点已被替换时旧实例退出不删除新套接字() {
        let name = unique_endpoint_name();
        let path = std::path::Path::new(&name);
        let first = PipeListener::bind_first(&name).expect("首实例绑定");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(format!("{name}.lock")).unwrap();
        let second = PipeListener::bind_first(&name).expect("新实例绑定");
        drop(first);
        assert!(path.exists(), "旧实例退出不得删除新实例的套接字");
        assert!(std::os::unix::net::UnixStream::connect(&name).is_ok());
        drop(second);
        assert!(!path.exists(), "实例退出时删除自己的套接字");
    }

    #[cfg(unix)]
    #[test]
    fn unix_回退目录是符号链接时拒绝且不改目标权限() {
        use std::os::unix::fs::PermissionsExt;

        let root = unique_directory("fallback-link");
        let target = root.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fallback = root.join("fallback");
        std::os::unix::fs::symlink(&target, &fallback).unwrap();
        let error = prepare_socket_directory_in(&fallback.join("broker.sock"), &fallback)
            .expect_err("指向别处的符号链接必须拒绝");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "核验通过前不得修改链接目标的权限");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unix_已有回退目录权限过宽时拒绝且不收紧() {
        use std::os::unix::fs::PermissionsExt;

        let root = unique_directory("fallback-mode");
        let fallback = root.join("fallback");
        std::fs::create_dir(&fallback).unwrap();
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o755)).unwrap();
        prepare_socket_directory_in(&fallback.join("broker.sock"), &fallback)
            .expect_err("已有目录权限过宽必须拒绝");
        let mode = std::fs::metadata(&fallback).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "已有目录不得被悄悄收紧后放行");
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o700)).unwrap();
        prepare_socket_directory_in(&fallback.join("broker.sock"), &fallback)
            .expect("属主为本用户且 0700 的已有目录可用");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unix_本次新建的回退目录收紧为0700_已有普通父目录不动() {
        use std::os::unix::fs::PermissionsExt;

        let root = unique_directory("fallback-new");
        let fallback = root.join("fallback");
        prepare_socket_directory_in(&fallback.join("broker.sock"), &fallback)
            .expect("新建回退目录");
        let mode = std::fs::symlink_metadata(&fallback)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        let shared = root.join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        prepare_socket_directory_in(&shared.join("broker.sock"), &fallback)
            .expect("已有普通父目录");
        let mode = std::fs::metadata(&shared).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "不是本次创建的普通父目录不改权限");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unix_回退目录不存在时创建为0700() {
        use std::os::unix::fs::PermissionsExt;

        let fallback = fallback_directory();
        let socket = fallback.join("broker-test.sock");
        if fallback.exists() {
            check_fallback_directory(&fallback).expect("已有回退目录必须安全");
        } else {
            prepare_socket_directory(&socket).expect("创建回退目录");
            let metadata = std::fs::symlink_metadata(&fallback).unwrap();
            assert!(metadata.is_dir());
            assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
            assert_eq!(std::os::unix::fs::MetadataExt::uid(&metadata), unsafe {
                libc::getuid()
            });
            // 目录是正式运行也要用的共享回退目录，保留它；并行测试或进程可能同时进入这里。
        }
    }
}
