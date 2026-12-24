#![cfg(unix)]
//! Unix 独立进程契约验证：登记 PID 与创建时间，清理时逐项确认退出。

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

const BROKER: &str = env!("CARGO_BIN_EXE_cxb-broker");
const GUARD: Duration = Duration::from_secs(12);
const UNKNOWN_CREATED: u64 = u64::MAX;

#[cfg(target_os = "macos")]
fn process_start(pid: u32) -> Option<u64> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

#[cfg(target_os = "linux")]
fn process_start(pid: u32) -> Option<u64> {
    if pid == 0 || pid > libc::pid_t::MAX as u32 {
        return None;
    }
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let end = text.rfind(')')?;
    let fields: Vec<&str> = text[end + 1..].split_whitespace().collect();
    if fields.len() < 20 {
        return None;
    }
    let ticks = fields[19].parse::<u64>().ok()?;
    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if clk_tck <= 0 {
        return None;
    }
    u64::try_from(u128::from(ticks) * 1_000_000 / u128::try_from(clk_tck).ok()?).ok()
}

#[cfg(all(not(target_os = "macos"), not(target_os = "linux")))]
fn process_start(_pid: u32) -> Option<u64> {
    Some(0)
}

fn pid_exists(pid: u32) -> bool {
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[derive(Debug)]
struct Process {
    pid: u32,
    created: u64,
}

impl Process {
    fn from_child(child: &Child) -> Self {
        let pid = child.id().expect("子进程尚未等待");
        Self {
            pid,
            created: process_start(pid).unwrap_or(UNKNOWN_CREATED),
        }
    }

    fn registered(pid: u32, created: u64) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        {
            if created == 0 {
                return Err(format!("进程 {pid} 创建时间无效"));
            }
        }
        if process_start(pid) != Some(created) {
            return Err(format!("进程 {pid} 创建时间不符"));
        }
        Ok(Self { pid, created })
    }

    fn ended(&self) -> bool {
        if self.created == UNKNOWN_CREATED || !pid_exists(self.pid) {
            return true;
        }
        process_start(self.pid) != Some(self.created)
    }

    fn cleanup(&self) -> Result<(), String> {
        if self.created == UNKNOWN_CREATED || self.ended() {
            return Ok(());
        }
        unsafe {
            libc::kill(self.pid as libc::pid_t, libc::SIGKILL);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !self.ended() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if self.ended() {
            Ok(())
        } else {
            Err(format!("进程 {} 未在清理期限内退出", self.pid))
        }
    }
}

struct Harness {
    root: PathBuf,
    processes: Vec<Process>,
}

impl Harness {
    async fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let salt = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "cxb-diag-exec-{}-{salt}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).expect("创建独立临时目录");
        let mut this = Self {
            root,
            processes: Vec::new(),
        };
        let mut command = this.command("rustc");
        command
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/diag-child.rs"))
            .arg("--edition=2021")
            .arg("-o")
            .arg(this.program());
        let mut compiler = this.spawn(command);
        let output = capture(&mut compiler).await;
        assert!(
            output.0.success(),
            "编译诊断夹具失败：{}",
            String::from_utf8_lossy(&output.2)
        );
        this
    }

    fn program(&self) -> PathBuf {
        self.root.join("diagnostic child")
    }
    fn status(&self) -> PathBuf {
        self.root.join("status.json")
    }

    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            if name.starts_with("CXB_")
                || name.starts_with("CODEX_")
                || name.contains("SOCKET")
                || name.contains("ENDPOINT")
            {
                command.env_remove(key);
            }
        }
        for key in ["CXB_HOME", "USERPROFILE", "HOME", "CODEX_HOME"] {
            command.env(key, &self.root);
        }
        command
            .env("CXB_SERVER", "private")
            .env("CXB_DIAG_FIXTURE_ROOT", &self.root)
            .env("CXB_DIAG_FIXTURE_MODE", "echo")
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    fn diag(&self, timeout: u64, program: &Path) -> Command {
        let mut command = self.command(BROKER);
        command
            .args([
                "diag-exec",
                "--timeout-ms",
                &timeout.to_string(),
                "--status-file",
            ])
            .arg(self.status())
            .arg("--")
            .arg(program);
        command
    }

    fn spawn(&mut self, mut command: Command) -> Child {
        let child = command.spawn().expect("启动测试进程");
        self.processes.push(Process::from_child(&child));
        child
    }

    fn status_value(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.status()).expect("必须生成状态文件"))
            .expect("完整状态 JSON")
    }

    fn descendants(&mut self) -> Vec<usize> {
        let mut indexes = Vec::new();
        for entry in std::fs::read_dir(&self.root).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|v| v == "identity") {
                let contents = std::fs::read_to_string(path).unwrap();
                let pair: Vec<_> = contents.split_whitespace().collect();
                let pid = pair[0].parse().unwrap();
                let start: u64 = pair[1].parse().unwrap();
                let process = Process::registered(pid, start).expect("登记仍存活的子进程");
                indexes.push(self.processes.len());
                self.processes.push(process);
            }
        }
        indexes
    }

    fn assert_no_broker_data(&self) {
        for path in ["workspaces", "logs", ".codex-bridge", ".cxb-legacy"] {
            assert!(
                !self.root.join(path).exists(),
                "诊断不能初始化 broker 数据或日志"
            );
        }
    }

    fn assert_no_status_temp_files(&self) {
        for entry in std::fs::read_dir(&self.root).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().starts_with(".cxb-diag-"),
                "状态临时文件不得残留"
            );
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let mut errors = Vec::new();
        for process in &self.processes {
            if let Err(error) = process.cleanup() {
                errors.push(error);
            }
        }
        match std::fs::read_dir(&self.root) {
            Ok(entries) => {
                for entry in entries {
                    let result = (|| -> Result<(), String> {
                        let path = entry.map_err(|e| e.to_string())?.path();
                        if !path.extension().is_some_and(|v| v == "identity") {
                            return Ok(());
                        }
                        let data = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
                        let pair: Vec<_> = data.split_whitespace().collect();
                        let pid = pair[0].parse().map_err(|e| format!("进程登记损坏：{e}"))?;
                        let start: u64 =
                            pair[1].parse().map_err(|e| format!("创建时间损坏：{e}"))?;
                        Process {
                            pid,
                            created: start,
                        }
                        .cleanup()
                    })();
                    if let Err(error) = result {
                        errors.push(error);
                    }
                }
            }
            Err(error) => errors.push(error.to_string()),
        }
        self.processes.clear();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match std::fs::remove_dir_all(&self.root) {
                Ok(()) => break,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(error) => {
                    errors.push(error.to_string());
                    break;
                }
            }
        }
        if self.root.exists() {
            errors.push("临时目录清理后仍存在".into());
        }
        if !errors.is_empty() {
            if std::thread::panicking() {
                eprintln!("测试收尾失败：{errors:?}");
            } else {
                panic!("测试收尾失败：{errors:?}");
            }
        }
    }
}

async fn capture(child: &mut Child) -> (ExitStatus, Vec<u8>, Vec<u8>) {
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    tokio::time::timeout(GUARD, async {
        let (status, output, error) = tokio::join!(
            child.wait(),
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err)
        );
        output.expect("读取标准输出");
        error.expect("读取标准错误");
        (status.expect("等待包装器"), out, err)
    })
    .await
    .expect("进程及输出 EOF 必须在防挂期限内结束")
}

async fn ready(path: &Path) {
    tokio::time::timeout(GUARD, async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("夹具控制点必须按期到达");
}

#[tokio::test]
async fn 正常退出状态与原样输出() {
    let mut harness = Harness::new().await;
    for code in [0u32, 7, 124, 125, 255] {
        let mut command = harness.diag(5000, &harness.program());
        command.env("CXB_DIAG_FIXTURE_CODE", code.to_string());
        let mut child = harness.spawn(command);
        let (status, stdout, stderr) = capture(&mut child).await;
        assert_eq!(
            harness.status_value(),
            json!({"outcome":"exited","exitCode":code}),
            "状态文件必须保留实际退出码"
        );
        assert_eq!(status.code().unwrap() as u32, code, "包装器退出码必须一致");
        assert_eq!(stdout, b"stdout\0\xff\r\n");
        assert_eq!(stderr, b"stderr\0\xfe\r\n");
    }
    harness.assert_no_broker_data();
    harness.assert_no_status_temp_files();
}

#[tokio::test]
async fn 直接执行参数逐字相等() {
    let mut harness = Harness::new().await;
    let args = [
        "",
        "含 空格",
        "尾\\",
        "有 空格\\",
        "含\"引号",
        "反\\\"引号",
        "双\\\\\"引号",
        "制\t表",
        "&|<>^%!()",
        "换\n行",
    ];
    let mut command = harness.diag(5000, &harness.program());
    command.args(args);
    let mut child = harness.spawn(command);
    assert!(capture(&mut child).await.0.success());
    let actual: Vec<String> =
        serde_json::from_slice(&std::fs::read(harness.root.join("argv.json")).unwrap()).unwrap();
    assert_eq!(actual, args);
}

#[tokio::test]
async fn 空字符在操作系统创建前被拒且写_failed() {
    use std::os::unix::ffi::OsStringExt;
    let harness = Harness::new().await;
    for in_program in [false, true] {
        let program = if in_program {
            let mut bytes = harness.program().into_os_string().into_vec();
            bytes.push(0);
            std::ffi::OsString::from_vec(bytes)
        } else {
            harness.program().into_os_string()
        };
        let arg = if in_program {
            std::ffi::OsString::from("有效参数")
        } else {
            std::ffi::OsString::from_vec(vec![b'a', 0, b'b'])
        };
        let args = cxb_broker::cli::diag::DiagArgs {
            language: cxb_broker::i18n::Language::Zh,
            timeout_ms: 100,
            status_file: harness.status(),
            command: vec![program, arg],
        };
        assert_eq!(cxb_broker::cli::diag::run(&args), 125);
        assert_eq!(harness.status_value()["outcome"], "failed");
        assert!(harness.status_value()["reason"]
            .as_str()
            .unwrap()
            .contains("空字符"));
    }
}

#[tokio::test]
async fn 程序不存在写_failed() {
    let mut harness = Harness::new().await;
    let missing = harness.root.join("missing");
    let mut child = harness.spawn(harness.diag(100, &missing));
    assert_eq!(capture(&mut child).await.0.code(), Some(125));
    assert_eq!(harness.status_value()["outcome"], "failed");
    assert!(harness.status_value()["reason"]
        .as_str()
        .unwrap()
        .contains("创建诊断进程失败"));
}

async fn tree(timeout: u64) -> (Harness, Child, Vec<usize>) {
    let mut harness = Harness::new().await;
    let mut command = harness.diag(timeout, &harness.program());
    command.env("CXB_DIAG_FIXTURE_MODE", "tree");
    let child = harness.spawn(command);
    ready(&harness.root.join("tree.ready")).await;
    let indexes = harness.descendants();
    assert_eq!(indexes.len(), 2, "实际子孙均须登记");
    assert!(indexes.iter().all(|&i| !harness.processes[i].ended()));
    (harness, child, indexes)
}

#[tokio::test]
async fn 期限到终止整棵树并发布_timeout() {
    let (harness, mut child, indexes) = tree(1000).await;
    let code = capture(&mut child).await.0.code();
    // 先比对状态文件：失败时断言信息会带出写入的失败原因。
    assert_eq!(harness.status_value(), json!({"outcome":"timeout"}));
    assert_eq!(code, Some(124));
    assert!(
        indexes.iter().all(|&i| harness.processes[i].ended()),
        "发布状态前整棵树必须退出"
    );
}

#[tokio::test]
async fn 父程序先退出仍终止占输出的后代() {
    let (harness, mut child, indexes) = tree(10000).await;
    std::fs::write(harness.root.join("parent.release"), "允许父程序退出").unwrap();
    assert_eq!(capture(&mut child).await.0.code(), Some(0));
    assert_eq!(
        harness.status_value(),
        json!({"outcome":"exited","exitCode":0})
    );
    assert!(
        indexes.iter().all(|&i| harness.processes[i].ended()),
        "后代不得因父程序先退而泄漏"
    );
}

#[tokio::test]
async fn 被信号结束按_shell_惯例记录退出码() {
    let mut harness = Harness::new().await;
    let shell = Path::new("/bin/sh");
    let mut command = harness.diag(5000, shell);
    command.args(["-c", "kill -TERM $$"]);
    let mut child = harness.spawn(command);
    let (status, _, _) = capture(&mut child).await;
    assert_eq!(status.code(), Some(143));
    assert_eq!(
        harness.status_value(),
        json!({"outcome":"exited","exitCode":143})
    );
}

#[tokio::test]
async fn 调用方发_sigterm_时先结束整组再退出() {
    let (harness, mut child, indexes) = tree(10000).await;
    let pid = child.id().expect("diag-exec 尚未退出") as libc::pid_t;
    unsafe {
        assert_eq!(libc::kill(pid, libc::SIGTERM), 0);
    }
    let (status, _, _) = capture(&mut child).await;
    assert!(
        status.code().is_some(),
        "diag-exec 必须收尾后自行退出，而不是被信号直接结束：{status:?}"
    );
    assert!(
        indexes.iter().all(|&i| harness.processes[i].ended()),
        "取消后诊断进程组不得残留"
    );
}
