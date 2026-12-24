//! 第 2 档：经 `codex app-server proxy --sock <控制 socket>` 子进程接入共享 app-server。
//!
//! proxy 只在 stdio 与 socket 之间搬字节、不自己分帧，
//! 所以 stdin/stdout 上要走 WebSocket；直接写 JSONL 会 10 秒无回包。
//!
//! 传输约定：
//! - Windows 上经 `cmd.exe /c codex app-server proxy --sock <路径>` 启动（与 private.rs 的 spawn_process 同一套规则：CREATE_NO_WINDOW、kill_on_drop）；
//!   socket 路径含 cmd 元字符（见 private.rs 的拒绝列表）时这一档直接失败、写明原因，不做转义拼接；
//!   Unix 上直接执行 `codex app-server proxy --sock <路径>`，不经过 shell，也不需要拒绝这些元字符；
//! - stdin、stdout 用 `tokio::io::join` 合成一个双向流交给 [`super::ws::client_over`]；stderr 只保留末尾，
//!   用于失败说明；
//! - 回收顺序与私有档一致：先关 stdin，最多等 5 秒，再强制结束，最多等 3 秒（config.ts:111–117）；
//!   期限内没握手成功（调用方取消）时也要回收子进程；
//! - **回收整棵进程树**：proxy 失败后 auto 会回退到私有档、broker 继续运行，不能等 broker 退出才兜底。
//!   Windows 上每个 proxy 子进程放进自己的 Job（KILL_ON_JOB_CLOSE，支持嵌套 Job），回收时关闭这个 Job；
//!   Unix 上每个 proxy 自成进程组，回收时结束整组。两种平台都覆盖启动壳到 proxy 的整棵树；
//!   「3 秒接入截止」只管什么时候放弃这一档，回收在后台有界完成（上面的 5 + 3 秒），不阻塞回退；
//! - 握手成功才算成功，`ServerInfo::Shared{socket_path, via: Proxy}`。

use crate::i18n::{tr, trf};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::sync::{oneshot, watch};

use super::AppConnection;
use crate::job::ChildTree;

/// 启动 proxy 子进程，经它连接 `socket_path` 上的共享 app-server 并完成握手。
pub async fn connect_proxy(
    cwd: &Path,
    socket_path: &Path,
    request_timeout_ms: u64,
) -> Result<AppConnection, String> {
    let path = validate_path(socket_path)?;
    let (mut child, tree) = spawn_proxy(cwd, path).await?;
    let stdin = child.stdin.take().expect("已配置 proxy stdin");
    let stdout = child.stdout.take().expect("已配置 proxy stdout");
    let stderr = child.stderr.take().expect("已配置 proxy stderr");
    let tail = Arc::new(Mutex::new(String::new()));
    let stderr_task = tokio::spawn(super::private::collect_stderr(stderr, tail.clone()));
    let (stop, stopped) = oneshot::channel();
    let (done, mut finished) = watch::channel(false);
    tokio::spawn(async move {
        supervise(child, tree, stopped).await;
        super::private::finish_pipe(stderr_task).await;
        done.send_replace(true);
    });
    let connected = super::ws::client_over(
        tokio::io::join(stdout, stdin),
        move || async move {
            let _ = stop.send(());
            let _ = finished.wait_for(|done| *done).await;
        },
        Some(request_timeout_ms),
    )
    .await;
    let (client, events) = connected.map_err(|error| with_stderr(error, &tail))?;
    let mut guard = super::ws::StartupGuard(Some(client.clone()));
    let user_agent = match super::initialize(&client).await {
        Ok(agent) => agent,
        Err(error) => {
            client.close().await;
            return Err(with_stderr(
                trf!(
                    "proxy initialize 失败：{error}",
                    "proxy initialize failed: {error}"
                ),
                &tail,
            ));
        }
    };
    guard.0 = None;
    Ok(AppConnection {
        handle: super::AppHandle { inner: client },
        events,
        user_agent,
        server: super::ServerInfo::Shared {
            socket_path: path.into(),
            via: super::SharedVia::Proxy,
        },
    })
}

fn validate_path(path: &Path) -> Result<&str, String> {
    let path = path.to_str().ok_or(tr(
        "proxy socket 路径不是有效 UTF-8",
        "The proxy socket path is not valid UTF-8",
    ))?;
    #[cfg(windows)]
    if path.is_empty() || !crate::cli::diag::cmd_safe(path) {
        return Err(tr("proxy socket 路径不能为空，且不能包含 cmd 元字符或空字符", "The proxy socket path must not be empty or contain cmd metacharacters or null characters").into());
    }
    #[cfg(not(windows))]
    if path.is_empty() || path.contains('\0') {
        return Err(tr(
            "proxy socket 路径不能为空，且不能包含空字符",
            "The proxy socket path must not be empty or contain null characters",
        )
        .into());
    }
    Ok(path)
}

fn with_stderr(reason: String, tail: &Mutex<String>) -> String {
    let tail = tail.lock().unwrap();
    if tail.is_empty() {
        reason
    } else {
        trf!(
            "{reason}\nproxy stderr：\n{tail}",
            "{reason}\nproxy stderr:\n{tail}"
        )
    }
}

async fn spawn_proxy(cwd: &Path, path: &str) -> Result<(Child, ChildTree), String> {
    spawn_command(proxy_command(cwd, path)).await
}

fn proxy_command(cwd: &Path, path: &str) -> Command {
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("cmd.exe");
        // 参数已拒绝全部 cmd 元字符。raw_arg 保留引号，兼容空格及末尾反斜杠。
        command.raw_arg(
            crate::cli::diag::cmd_line(&[
                ("codex", false),
                ("app-server", false),
                ("proxy", false),
                ("--sock", false),
                (path, true),
            ])
            .expect("proxy 路径已经校验"),
        );
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new("codex");
        command.args(["app-server", "proxy", "--sock", path]);
        command
    };
    command
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn spawn_command(mut command: Command) -> Result<(Child, ChildTree), String> {
    let mut tree = ChildTree::isolated().map_err(|error| {
        if cfg!(windows) {
            trf!(
                "创建 proxy 独立 Job 失败：{error}",
                "Failed to create a separate Job for the proxy: {error}"
            )
        } else {
            trf!(
                "创建 proxy 独立进程树失败：{error}",
                "Failed to create a separate process tree for the proxy: {error}"
            )
        }
    })?;
    tree.prepare(&mut command);
    let mut child = command.spawn().map_err(|error| {
        trf!(
            "启动 codex app-server proxy 失败：{error}",
            "Failed to start codex app-server proxy: {error}"
        )
    })?;
    if let Err(error) = tree.attach(&child) {
        // Windows 尚未运行的主线程不可能生成子孙；已加入时关闭独立 Job 同时兜底。
        let _ = child.start_kill();
        drop(tree);
        let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        if cfg!(windows) {
            return Err(error);
        }
        return Err(trf!(
            "登记 proxy 独立进程树失败：{error}",
            "Failed to register the proxy's separate process tree: {error}"
        ));
    }
    Ok((child, tree))
}

async fn supervise(mut child: Child, mut tree: ChildTree, mut stop: oneshot::Receiver<()>) {
    tokio::select! {
        biased;
        result = tree.wait(&mut child) => {
            if let Err(error) = result { tracing::warn!(%error, "等待 proxy 退出失败"); }
            // 直接子进程已退出也要清理仍持有管道的子孙。
            drop(tree);
            return;
        }
        _ = &mut stop => {}
    }
    // ws 已释放 stdin/stdout，最多等 5 秒优雅退出；之后独立进程树结束整棵树。
    let exited = matches!(
        tokio::time::timeout(Duration::from_secs(5), tree.wait(&mut child)).await,
        Ok(Ok(_))
    );
    drop(tree);
    if !exited {
        let _ = child.start_kill();
        match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(%error, "回收 proxy 进程失败"),
            Err(_) if cfg!(windows) => tracing::warn!("关闭 proxy Job 后等待超过 3 秒"),
            Err(_) => tracing::warn!("关闭 proxy 进程树后等待超过 3 秒"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn 路径拒绝元字符但允许空格和反斜杠() {
        for ch in [
            '&', '|', '<', '>', '^', '%', '!', '(', ')', '"', '\r', '\n', '\0',
        ] {
            assert!(validate_path(Path::new(&format!("C:\\a{ch}b.sock"))).is_err());
        }
        assert!(validate_path(Path::new("")).is_err());
        assert_eq!(
            validate_path(Path::new(r"C:\目录 含空格\a.sock")).unwrap(),
            r"C:\目录 含空格\a.sock"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_路径不拒绝shell元字符但拒绝空字符() {
        assert_eq!(
            validate_path(Path::new("/tmp/a&b|sock 参数.sock")).unwrap(),
            "/tmp/a&b|sock 参数.sock"
        );
        assert!(validate_path(Path::new("")).is_err());
        assert!(validate_path(Path::new("/tmp/a\0b.sock")).is_err());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn cmd_原样传递空格路径且独立_job_终止子孙() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
        };
        let dir =
            std::env::temp_dir().join(format!("cxb-shared-proxy space-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // cmd 自带命令检验 argv；ping 是实际的孙进程，测试不依赖 Bun 或真实 Codex。
        std::fs::write(
            dir.join("codex.cmd"),
            "@echo off\r\necho [%~1][%~2][%~3][%~4] 1>&2\r\nping -n 30 127.0.0.1 > nul\r\n",
        )
        .unwrap();
        let path = r"C:\some directory\socket name.sock";
        let mut command = proxy_command(&dir, path);
        // 只给假 codex 和系统命令提供 PATH；不继承任何本机 Codex 安装目录。
        let system = Path::new(&std::env::var_os("SystemRoot").unwrap()).join("System32");
        command.env("PATH", std::env::join_paths([&dir, &system]).unwrap());
        let (mut child, job) = spawn_command(command).await.unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), stderr.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(
            line.contains(&format!("[app-server][proxy][--sock][{path}]")),
            "实际参数：{line:?}"
        );
        let parent = child.id().unwrap();
        let mut descendant = None;
        for _ in 0..100 {
            use windows_sys::Win32::System::Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            };
            let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
            assert_ne!(
                snapshot,
                windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
            );
            let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut found = unsafe { Process32FirstW(snapshot, &mut entry) };
            while found != 0 {
                if entry.th32ParentProcessID == parent {
                    let process =
                        unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, entry.th32ProcessID) };
                    assert!(!process.is_null());
                    descendant = Some(process);
                    break;
                }
                found = unsafe { Process32NextW(snapshot, &mut entry) };
            }
            unsafe {
                CloseHandle(snapshot);
            }
            if descendant.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let descendant = descendant.expect("应生成实际孙进程");
        assert_eq!(
            unsafe { WaitForSingleObject(descendant, 0) },
            windows_sys::Win32::Foundation::WAIT_TIMEOUT
        );
        drop(job);
        tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(descendant, 1000) },
            windows_sys::Win32::Foundation::WAIT_OBJECT_0
        );
        unsafe {
            CloseHandle(descendant);
        }
        drop(stderr);
        drop(child);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 由独立进程写脚本：本进程不持有写句柄，其他线程此刻派生的子进程就不会继承它，
    /// 否则 Linux 会以「文本文件忙」拒绝执行刚写好的脚本。
    #[cfg(unix)]
    fn write_script(path: &std::path::Path, content: &str) {
        let status = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#"printf '%s' "$2" > "$1" && /bin/chmod 755 "$1""#,
                "sh",
            ])
            .arg(path)
            .arg(content)
            .status()
            .unwrap();
        assert!(status.success(), "写测试脚本失败");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 取消接入后_proxy_进程组被回收() {
        static PATH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _path_guard = PATH_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("cxb-proxy-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("codex");
        write_script(
            &fake,
            "#!/bin/sh\n/bin/sleep 30 & echo $! > descendant.pid\nwhile read line; do :; done\nwait\n",
        );
        let original_path = std::env::var_os("PATH");
        std::env::set_var("PATH", &dir);
        let socket = dir.join("proxy.sock");
        let attempt_dir = dir.clone();
        let attempt = tokio::spawn(async move { connect_proxy(&attempt_dir, &socket, 1000).await });
        let descendant_file = dir.join("descendant.pid");
        for _ in 0..200 {
            if descendant_file.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if let Some(original_path) = original_path {
            std::env::set_var("PATH", original_path);
        }
        let descendant: libc::pid_t = std::fs::read_to_string(&descendant_file)
            .expect("应生成孙进程编号")
            .trim()
            .parse()
            .unwrap();
        attempt.abort();
        assert!(attempt.await.unwrap_err().is_cancelled());

        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while unsafe { libc::kill(descendant, 0) } == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_ne!(
            unsafe { libc::kill(descendant, 0) },
            0,
            "取消接入后孙进程必须随 proxy 进程组结束"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn proxy_原样传递路径且进程组终止孙进程() {
        use std::os::unix::process::ExitStatusExt;
        use tokio::io::{AsyncBufReadExt, BufReader};

        let dir =
            std::env::temp_dir().join(format!("cxb-shared-proxy-unix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("codex");
        write_script(
            &fake,
            "#!/bin/sh\nprintf '[%s][%s][%s][%s]\\n' \"$1\" \"$2\" \"$3\" \"$4\" >&2\n/bin/sleep 30 & echo $! > descendant.pid\nwait\n",
        );
        let path = "/tmp/cxb-proxy-参数.sock";
        let mut command = proxy_command(&dir, path);
        command.env("PATH", &dir);
        let (mut child, tree) = spawn_command(command).await.unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), stderr.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line.trim(), format!("[app-server][proxy][--sock][{path}]"));
        let descendant_file = dir.join("descendant.pid");
        for _ in 0..100 {
            if descendant_file.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let descendant: libc::pid_t = std::fs::read_to_string(&descendant_file)
            .expect("应生成孙进程编号")
            .trim()
            .parse()
            .unwrap();

        drop(tree);
        let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while unsafe { libc::kill(descendant, 0) } == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_ne!(unsafe { libc::kill(descendant, 0) }, 0, "孙进程必须结束");
        drop(stderr);
        drop(child);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
