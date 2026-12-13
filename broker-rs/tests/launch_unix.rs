#![cfg(unix)]
//! Unix `launch`/`serve` 黑盒用例：独立会话、占用判定与信号关闭。

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const BROKER: &str = env!("CARGO_BIN_EXE_cxb-broker");
const WAIT: Duration = Duration::from_secs(10);

fn unique_root(label: &str) -> PathBuf {
    let salt = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    // macOS 的套接字路径上限约 104 字节；不能走 /var/folders 下很长的临时目录。
    PathBuf::from("/tmp").join(format!(
        "cxb-launch-unix-{label}-{}-{salt}",
        std::process::id()
    ))
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn pid_exists(pid: u32) -> bool {
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn wait_until(mut ready: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("等待超时：{what}");
}

fn wait_pid_exit(pid: u32, what: &str) {
    wait_until(|| !pid_exists(pid), what);
}

fn wait_child(child: &mut std::process::Child, what: &str) -> ExitStatus {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(status) = child.try_wait().expect("检查子进程状态") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what}未在期限内退出");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn process_group(pid: u32) -> i32 {
    let group = unsafe { libc::getpgid(pid as libc::pid_t) };
    assert!(group >= 0, "读取进程 {pid} 的进程组失败");
    group
}

fn session_id(pid: u32) -> i32 {
    let session = unsafe { libc::getsid(pid as libc::pid_t) };
    assert!(session >= 0, "读取进程 {pid} 的会话失败");
    session
}

struct Env {
    root: PathBuf,
    bin: PathBuf,
    cxb_home: PathBuf,
    codex_home: PathBuf,
    fixture_log: PathBuf,
    workspace: PathBuf,
    serve_pids: Vec<u32>,
}

fn bun_program() -> PathBuf {
    if let Ok(path) = std::env::var("BUN") {
        return PathBuf::from(path);
    }
    let executable = |path: &Path| {
        std::fs::metadata(path)
            .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    };
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join("bun");
            if executable(&candidate) {
                return candidate;
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let candidate = PathBuf::from(home).join(".bun/bin/bun");
        if executable(&candidate) {
            return candidate;
        }
    }
    panic!("找不到 bun；launch_unix 需要 bun 运行模拟 app-server");
}

impl Env {
    fn new(label: &str) -> Self {
        let root = unique_root(label);
        let bin = root.join("bin");
        let cxb_home = root.join("cxb-home");
        let codex_home = root.join("codex-home");
        let workspace = root.join("workspace");
        for path in [&root, &bin, &cxb_home, &codex_home, &workspace] {
            std::fs::create_dir_all(path).expect("创建测试目录");
        }
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/launch-app-server.ts");
        let entry = bin.join("codex");
        std::fs::write(
            &entry,
            format!(
                "#!/bin/sh\nexec {} {} \"$@\"\n",
                shell_quote(&bun_program()),
                shell_quote(&fixture)
            ),
        )
        .expect("写入模拟 codex 入口");
        let mut permissions = std::fs::metadata(&entry).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&entry, permissions).unwrap();
        let fixture_log = root.join("fixture.log");
        Self {
            root,
            bin,
            cxb_home,
            codex_home,
            fixture_log,
            workspace,
            serve_pids: Vec::new(),
        }
    }

    fn endpoint(&self) -> (PathBuf, String) {
        let path = self.root.join("run").join("broker.sock");
        (path.clone(), format!("unix:{}", path.display()))
    }

    fn command(&self, subcommand: &str, endpoint: &str) -> Command {
        let mut command = Command::new(BROKER);
        for name in [
            "CXB_SERVER",
            "CXB_SERVER_SOCKET",
            "CXB_PEER",
            "FIXTURE_INIT_ERROR",
            "FIXTURE_HOLD_EXIT",
        ] {
            command.env_remove(name);
        }
        command
            .arg(subcommand)
            .arg("--endpoint")
            .arg(endpoint)
            .arg("--cwd")
            .arg(&self.workspace)
            .arg("--idle-timeout")
            .arg("60000")
            .env("CXB_HOME", &self.cxb_home)
            .env("CODEX_HOME", &self.codex_home)
            .env("CXB_SERVER", "private")
            .env("CXB_PEER", "off")
            .env("FIXTURE_PID_LOG", &self.fixture_log)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
        command
    }

    fn run_launch(&mut self, endpoint: &str) -> Value {
        let mut command = self.command("launch", endpoint);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("启动 launch");
        let mut stdout_pipe = child.stdout.take().unwrap();
        let mut stderr_pipe = child.stderr.take().unwrap();
        let (stdout_tx, stdout_rx) = mpsc::channel();
        let (stderr_tx, stderr_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut data = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut data);
            let _ = stdout_tx.send(data);
        });
        std::thread::spawn(move || {
            let mut data = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut data);
            let _ = stderr_tx.send(data);
        });
        let status = wait_child(&mut child, "launch");
        let stdout = stdout_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("launch 的 stdout 必须在进程退出后结束");
        let stderr = stderr_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("launch 的 stderr 必须在进程退出后结束");
        assert!(
            status.success(),
            "launch 失败：status={status:?} stderr={}",
            String::from_utf8_lossy(&stderr)
        );
        let text = String::from_utf8(stdout).expect("launch 输出必须是 UTF-8");
        assert_eq!(
            text.lines().count(),
            1,
            "launch 只能输出一行 JSON：{text:?}"
        );
        assert!(text.ends_with('\n'), "launch JSON 必须以换行结尾：{text:?}");
        let value: Value = serde_json::from_str(text.trim_end()).expect("launch 输出必须是 JSON");
        let object = value.as_object().expect("launch 输出必须是对象");
        assert_eq!(object.len(), 2, "launch JSON 只能有 pid 与 breakaway");
        assert!(object.contains_key("pid") && object.contains_key("breakaway"));
        let pid = value["pid"].as_u64().expect("pid 必须是数字") as u32;
        self.serve_pids.push(pid);
        value
    }

    fn connect(&self, path: &Path) -> Client {
        let deadline = Instant::now() + WAIT;
        let mut last_error = String::new();
        while Instant::now() < deadline {
            match UnixStream::connect(path) {
                Ok(stream) => {
                    let mut client = Client { stream, next_id: 1 };
                    let result = client.request(
                        "initialize",
                        json!({
                            "clientInfo": {"name": "launch-unix-test", "version": "0"},
                            "capabilities": {"cxb": {"protocolVersion": 1}},
                        }),
                    );
                    client.notify("initialized", json!({}));
                    assert!(result.is_ok(), "initialize 失败：{}", result.err().unwrap());
                    return client;
                }
                Err(error) => {
                    last_error = error.to_string();
                    std::thread::sleep(Duration::from_millis(30));
                }
            }
        }
        panic!("serve 未在期限内接受连接：{last_error}");
    }

    fn fixture_start_pid(&self) -> u32 {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&self.fixture_log) {
                for line in text.lines() {
                    if let Ok(value) = serde_json::from_str::<Value>(line) {
                        if value["event"] == "start" {
                            return value["pid"].as_u64().expect("夹具 pid 必须是数字") as u32;
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("模拟 app-server 未在期限内登记启动");
    }

    fn broker_info_endpoint(&self) -> String {
        wait_until(
            || self.cxb_home.join("workspaces").is_dir(),
            "broker 写入工作区数据目录",
        );
        for entry in std::fs::read_dir(self.cxb_home.join("workspaces")).unwrap() {
            let path = entry.unwrap().path().join("broker.json");
            if path.exists() {
                let value: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                return value["payload"]["endpoint"]
                    .as_str()
                    .expect("endpoint 必须是字符串")
                    .to_owned();
            }
        }
        panic!("未找到 broker.json");
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let mut pids = self.serve_pids.clone();
        if let Ok(text) = std::fs::read_to_string(&self.fixture_log) {
            for line in text.lines() {
                if let Ok(value) = serde_json::from_str::<Value>(line) {
                    if let Some(pid) = value["pid"].as_u64() {
                        pids.push(pid as u32);
                    }
                }
            }
        }
        for &pid in &pids {
            if pid_exists(pid) {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
        for &pid in &pids {
            if pid_exists(pid) {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Client {
    stream: UnixStream,
    next_id: u64,
}

impl Client {
    fn write_line(&mut self, value: Value) {
        let mut text = serde_json::to_string(&value).unwrap();
        text.push('\n');
        self.stream.write_all(text.as_bytes()).unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_line(json!({"id": id, "method": method, "params": params}));
        self.wait_response(id)
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.write_line(json!({"method": method, "params": params}));
    }

    fn wait_response(&mut self, wanted: u64) -> Result<Value, String> {
        self.stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut pending = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            match self.stream.read(&mut byte) {
                Ok(0) => return Err("连接提前结束".into()),
                Ok(_) => {
                    if byte[0] == b'\n' {
                        let line = std::str::from_utf8(&pending).map_err(|e| e.to_string())?;
                        let value: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
                        pending.clear();
                        if value["id"].as_u64() == Some(wanted) {
                            if let Some(error) = value.get("error") {
                                return Err(error.to_string());
                            }
                            return Ok(value["result"].clone());
                        }
                    } else {
                        pending.push(byte[0]);
                    }
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }

    fn shutdown(&mut self) {
        self.request("broker/shutdown", json!({}))
            .expect("broker/shutdown 必须成功");
    }
}

fn wait_socket_removed(path: &Path) {
    wait_until(|| !path.exists(), "serve 退出后删除套接字");
}

fn start_ready(env: &mut Env, endpoint: &str, socket: &Path) -> (u32, Client) {
    let launched = env.run_launch(endpoint);
    assert_eq!(
        launched["breakaway"],
        json!(true),
        "Unix 脱离必须使用 setsid 成功"
    );
    let pid = launched["pid"].as_u64().unwrap() as u32;
    let client = env.connect(socket);
    (pid, client)
}

#[test]
fn launch_输出一行_json_且_serve_在新会话中就绪() {
    let mut env = Env::new("ready");
    let (socket, endpoint) = env.endpoint();
    let (pid, mut client) = start_ready(&mut env, &endpoint, &socket);

    assert_eq!(process_group(pid), pid as i32, "serve 必须自成进程组组长");
    assert_eq!(session_id(pid), pid as i32, "serve 必须自成会话首领");
    assert_ne!(
        process_group(pid),
        process_group(std::process::id()),
        "serve 不得留在调用方进程组"
    );
    let health = client.request("broker/health", json!({})).unwrap();
    assert_eq!(health["server"]["kind"], json!("private"));
    assert_eq!(health["parentJob"]["queryScope"], json!("none"));
    assert_eq!(health["parentJob"]["breakaway"], json!(true));
    assert_eq!(health["survivesParentJob"], json!(true));
    assert_eq!(
        env.broker_info_endpoint(),
        endpoint,
        "broker.json 必须记录客户端连接的完整端点"
    );

    client.shutdown();
    wait_pid_exit(pid, "收到 broker/shutdown 后 serve 退出");
    wait_socket_removed(&socket);
}

#[test]
fn 端点被占用时后续_serve_退出0且不接管() {
    let mut env = Env::new("occupied");
    let (socket, endpoint) = env.endpoint();
    let (first_pid, mut client) = start_ready(&mut env, &endpoint, &socket);

    let mut direct = env
        .command("serve", &endpoint)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("直接启动第二个 serve");
    let status = wait_child(&mut direct, "第二个 serve");
    assert!(
        status.success(),
        "端点被占用时第二个 serve 必须退出 0：{status:?}"
    );
    assert_eq!(status.code(), Some(0));

    let second = env.run_launch(&endpoint);
    let second_pid = second["pid"].as_u64().unwrap() as u32;
    wait_pid_exit(second_pid, "第二个 launch 拉起的 serve 应因端点占用而退出");
    assert!(pid_exists(first_pid), "原 serve 必须继续存活");
    let health = client.request("broker/health", json!({}));
    assert!(health.is_ok(), "原 serve 必须继续响应");

    client.shutdown();
    wait_pid_exit(first_pid, "原 serve 正常退出");
    wait_socket_removed(&socket);
}

#[test]
fn sigterm_正常关闭并清理套接字与_app_server() {
    let mut env = Env::new("sigterm");
    let (socket, endpoint) = env.endpoint();
    let (pid, client) = start_ready(&mut env, &endpoint, &socket);
    let app_pid = env.fixture_start_pid();
    assert!(pid_exists(app_pid), "模拟 app-server 必须已启动");
    let lock_path = PathBuf::from(format!("{}.lock", socket.display()));

    unsafe {
        assert_eq!(libc::kill(pid as libc::pid_t, libc::SIGTERM), 0);
    }
    wait_pid_exit(pid, "SIGTERM 后 serve 正常退出");
    wait_socket_removed(&socket);
    assert!(lock_path.exists(), "锁文件可以留给下次启动重新加锁");
    wait_pid_exit(app_pid, "正常关闭必须回收 app-server");
    drop(client);
}

#[test]
fn 绑定后启动期间收到_sigterm_也正常退出并清理套接字() {
    let env = Env::new("startup-sigterm");
    let (socket, endpoint) = env.endpoint();
    let mut serve = env
        .command("serve", &endpoint)
        .env("CXB_TEST_PAUSE_AFTER_BIND_MS", "5000")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("直接启动 serve");
    wait_until(|| socket.exists(), "serve 绑定套接字");
    unsafe {
        assert_eq!(libc::kill(serve.id() as libc::pid_t, libc::SIGTERM), 0);
    }
    let status = wait_child(&mut serve, "启动期间收到 SIGTERM 的 serve");
    assert_eq!(
        status.code(),
        Some(0),
        "绑定后、开始服务前收到 SIGTERM 也必须走正常关闭：{status:?}"
    );
    wait_socket_removed(&socket);
}
