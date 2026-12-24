//! 私有 app-server 初始化互斥量。
//!
//! 不同工作区的 broker 共用同一个 CODEX_HOME，私有 app-server 的初始化要串行。上游用按
//! CODEX_HOME 分的锁文件，这里只在启动私有 app-server 到握手完成
//! 这段时间持有互斥锁，最多等 10 秒，等不到就照常启动并告警（与上游「锁失败仍启动」一致）。
//!
//! 互斥锁约定：
//! - **Windows 互斥量归线程所有**：获取和释放必须在同一个线程上。tokio 任务会在工作线程间迁移，
//!   所以 `CreateMutexW`、`WaitForSingleObject`、`ReleaseMutex`、`CloseHandle` 全部放在一个专用线程里，
//!   守卫被丢弃时通知该线程释放并退出；互斥量名是 `Local\cxb-init-<CODEX_HOME 哈希>`；
//! - **Unix 用文件锁**：锁文件是 `/tmp/cxb-<uid>/init-<CODEX_HOME 哈希>.lock`。目录不存在时以
//!   0700 创建；已存在时必须是当前用户拥有的 0700 目录，否则按锁不可用处理。专用线程每 50 毫秒
//!   `try_lock` 一次；文件句柄随守卫关闭，持有者进程死后内核自动解锁；
//! - `WAIT_ABANDONED`（上一个持有者没释放就退出）视同拿到，记一条告警；Unix 没有这种状态；
//! - 等待期间 tokio 任务不阻塞（用 oneshot 等专用线程的结果）；**`acquire` 的 future 被取消、守卫还没交出去时，
//!   专用线程随后拿到锁也要立即释放并退出**；
//! - 哈希：CODEX_HOME 取绝对路径、去掉末尾分隔符、Windows 上转小写，sha256 后取前 16 个十六进制字符
//!   （与 store 的工作区目录名同一写法）。

use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;

/// 获取初始化互斥量最多等多久。
pub const INIT_LOCK_WAIT: Duration = Duration::from_secs(10);

/// 获取结果；只有 `Owned`、`Abandoned` 真正持有互斥量，其余照常启动。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Acquired {
    Owned,
    /// 上一个持有者异常退出后留下的互斥量，视同拿到。
    Abandoned,
    /// 等满期限仍未拿到。
    TimedOut,
    /// 创建或等待失败（原因给人看）。
    Failed(String),
    Unsupported,
}

/// 守卫：丢弃时释放互斥量（若持有）。
#[derive(Debug)]
pub struct InitGuard {
    pub acquired: Acquired,
    // Windows：发送端随守卫丢弃，专用线程的 recv 随即结束，在原线程释放互斥量。
    release: Option<std::sync::mpsc::Sender<()>>,
    // Unix：文件句柄随守卫关闭，内核锁随即释放。
    #[cfg(unix)]
    file: Option<std::fs::File>,
}

impl Drop for InitGuard {
    fn drop(&mut self) {
        self.release.take();
    }
}

fn home_hash(codex_home: &Path) -> String {
    let absolute = std::path::absolute(codex_home).unwrap_or_else(|_| codex_home.to_path_buf());
    let text = absolute.to_string_lossy();
    #[cfg(windows)]
    let text = text.replace('/', "\\").to_lowercase();
    let text = text.trim_end_matches(if cfg!(windows) {
        &['/', '\\'][..]
    } else {
        &['/'][..]
    });
    let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
    hash[..16].to_owned()
}

/// 互斥量名：`Local\cxb-init-<CODEX_HOME 哈希>`。
pub fn mutex_name(codex_home: &Path) -> String {
    format!("Local\\cxb-init-{}", home_hash(codex_home))
}

/// 获取初始化互斥量，最多等 `wait`。任何失败都不阻止启动，由调用方记告警。
pub async fn acquire(codex_home: &Path, wait: Duration) -> InitGuard {
    #[cfg(windows)]
    {
        let name = mutex_name(codex_home);
        let (result, received) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        // 取消 acquire 会丢弃 release；结果尚未交给调用方也不会留下持有者。
        let mut guard = InitGuard {
            acquired: Acquired::TimedOut,
            release: Some(release),
            #[cfg(unix)]
            file: None,
        };
        if let Err(error) = std::thread::Builder::new()
            .name("cxb-init-lock".into())
            .spawn(move || {
                hold_mutex(&name, wait.min(INIT_LOCK_WAIT), result, released);
            })
        {
            guard.acquired = Acquired::Failed(crate::i18n::trf!(
                "启动初始化互斥量线程失败：{error}",
                "Failed to start the initialization mutex thread: {error}"
            ));
            guard.release.take();
            return guard;
        }
        guard.acquired = received.await.unwrap_or_else(|_| {
            Acquired::Failed(
                crate::i18n::tr(
                    "初始化互斥量线程提前退出",
                    "The initialization mutex thread exited early",
                )
                .into(),
            )
        });
        guard
    }
    #[cfg(unix)]
    {
        let (result, received) = tokio::sync::oneshot::channel();
        let home = codex_home.to_path_buf();
        let mut guard = InitGuard {
            acquired: Acquired::TimedOut,
            release: None,
            file: None,
        };
        if let Err(error) = std::thread::Builder::new()
            .name("cxb-init-lock".into())
            .spawn(move || hold_file_lock(&home, wait.min(INIT_LOCK_WAIT), result))
        {
            guard.acquired = Acquired::Failed(crate::i18n::trf!(
                "启动初始化文件锁线程失败：{error}",
                "Failed to start the initialization file lock thread: {error}"
            ));
            return guard;
        }
        match received.await {
            Ok((acquired, file)) => {
                guard.acquired = acquired;
                guard.file = file;
            }
            Err(_) => {
                guard.acquired = Acquired::Failed(
                    crate::i18n::tr(
                        "初始化文件锁线程提前退出",
                        "The initialization file lock thread exited early",
                    )
                    .into(),
                );
            }
        }
        guard
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (codex_home, wait);
        InitGuard {
            acquired: Acquired::Unsupported,
            release: None,
        }
    }
}

#[cfg(unix)]
fn lock_file_path(codex_home: &Path) -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::fs::PermissionsExt;

    let uid = unsafe { libc::getuid() };
    let dir = std::path::PathBuf::from(format!("/tmp/cxb-{uid}"));
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    let created = match builder.create(&dir) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(error) => {
            return Err(crate::i18n::trf!(
                "创建初始化文件锁目录失败：{error}",
                "Failed to create the initialization file lock directory: {error}"
            ))
        }
    };
    if created {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(
            |error| {
                crate::i18n::trf!(
                    "设置初始化文件锁目录权限失败：{error}",
                    "Failed to set permissions on the initialization file lock directory: {error}"
                )
            },
        )?;
    }
    let metadata = std::fs::symlink_metadata(&dir).map_err(|error| {
        crate::i18n::trf!(
            "读取初始化文件锁目录失败：{error}",
            "Failed to read the initialization file lock directory: {error}"
        )
    })?;
    if !metadata.file_type().is_dir() {
        return Err(crate::i18n::tr(
            "初始化文件锁路径存在但不是目录",
            "The initialization file lock path exists but is not a directory",
        )
        .into());
    }
    if !crate::unix_dir::user_private_directory(&metadata, uid) {
        return Err(crate::i18n::tr(
            "初始化文件锁目录必须归当前用户所有且权限为 0700",
            "The initialization file lock directory must belong to the current user with mode 0700",
        )
        .into());
    }
    Ok(dir.join(format!("init-{}.lock", home_hash(codex_home))))
}

#[cfg(unix)]
fn open_lock_file(codex_home: &Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;

    let path = lock_file_path(codex_home)?;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|error| {
            crate::i18n::trf!(
                "打开初始化文件锁失败：{error}",
                "Failed to open the initialization file lock: {error}"
            )
        })
}

#[cfg(unix)]
fn hold_file_lock(
    codex_home: &Path,
    wait: Duration,
    result: tokio::sync::oneshot::Sender<(Acquired, Option<std::fs::File>)>,
) {
    let file = match open_lock_file(codex_home) {
        Ok(file) => file,
        Err(reason) => {
            let _ = result.send((Acquired::Failed(reason), None));
            return;
        }
    };
    let start = std::time::Instant::now();
    loop {
        // 调用方取消后结果接收端关闭；即便这一轮刚拿到锁，file 也随本线程丢弃而释放。
        if result.is_closed() {
            return;
        }
        match file.try_lock() {
            Ok(()) => {
                let _ = result.send((Acquired::Owned, Some(file)));
                return;
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let elapsed = start.elapsed();
                if elapsed >= wait {
                    let _ = result.send((Acquired::TimedOut, None));
                    return;
                }
                std::thread::sleep(wait.saturating_sub(elapsed).min(Duration::from_millis(50)));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                let _ = result.send((
                    Acquired::Failed(crate::i18n::trf!(
                        "等待初始化文件锁失败：{error}",
                        "Failed to wait for the initialization file lock: {error}"
                    )),
                    None,
                ));
                return;
            }
        }
    }
}

#[cfg(windows)]
fn hold_mutex(
    name: &str,
    wait: Duration,
    result: tokio::sync::oneshot::Sender<Acquired>,
    released: std::sync::mpsc::Receiver<()>,
) {
    use windows_sys::Win32::Foundation::{
        CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
    let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // 句柄不跨线程；每一个创建成功的出口都 CloseHandle。
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        let _ = result.send(Acquired::Failed(crate::i18n::trf!(
            "创建初始化互斥量失败：{}",
            "Failed to create the initialization mutex: {}",
            std::io::Error::last_os_error()
        )));
        return;
    }
    let start = std::time::Instant::now();
    let acquired = loop {
        if result.is_closed() {
            unsafe {
                CloseHandle(handle);
            }
            return;
        }
        let remaining = wait.saturating_sub(start.elapsed());
        let millis = remaining.as_millis().min(20) as u32;
        match unsafe { WaitForSingleObject(handle, millis) } {
            WAIT_OBJECT_0 => break Acquired::Owned,
            WAIT_ABANDONED => {
                tracing::warn!("初始化互斥量原持有线程异常退出，已接管");
                break Acquired::Abandoned;
            }
            WAIT_TIMEOUT if start.elapsed() < wait => continue,
            WAIT_TIMEOUT => break Acquired::TimedOut,
            _ => {
                break Acquired::Failed(crate::i18n::trf!(
                    "等待初始化互斥量失败：{}",
                    "Failed to wait for the initialization mutex: {}",
                    std::io::Error::last_os_error()
                ))
            }
        }
    };
    let owned = matches!(acquired, Acquired::Owned | Acquired::Abandoned);
    if result.send(acquired).is_ok() && owned {
        let _ = released.recv();
    }
    if owned {
        unsafe {
            ReleaseMutex(handle);
        }
    }
    unsafe {
        CloseHandle(handle);
    }
}
