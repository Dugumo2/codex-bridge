//! 由进程级测试单独编译的无依赖夹具；所有同步点有期限。

use std::io::{Read, Write};
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(any(windows, target_os = "macos"))]
use std::os::raw::c_void;
#[cfg(target_os = "linux")]
use std::os::raw::{c_int, c_long};

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn GetProcessTimes(
        handle: *mut c_void,
        created: *mut u64,
        exit: *mut u64,
        kernel: *mut u64,
        user: *mut u64,
    ) -> i32;
}

#[cfg(windows)]
fn windows_created(handle: *mut c_void) -> u64 {
    let (mut created, mut exit, mut kernel, mut user) = (0, 0, 0, 0);
    assert_ne!(
        unsafe { GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) },
        0,
        "读取进程创建时间失败"
    );
    created
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcBsdInfo {
    pbi_flags: u32,
    pbi_status: u32,
    pbi_xstatus: u32,
    pbi_pid: u32,
    pbi_ppid: u32,
    pbi_uid: u32,
    pbi_gid: u32,
    pbi_ruid: u32,
    pbi_rgid: u32,
    pbi_svuid: u32,
    pbi_svgid: u32,
    rfu_1: u32,
    pbi_comm: [i8; 16],
    pbi_name: [i8; 32],
    pbi_nfiles: u32,
    pbi_pgid: u32,
    pbi_pjobc: u32,
    e_tdev: u32,
    e_tpgid: u32,
    pbi_nice: i32,
    pbi_start_tvsec: u64,
    pbi_start_tvusec: u64,
}

#[cfg(target_os = "macos")]
extern "C" {
    fn proc_pidinfo(
        pid: i32,
        flavor: i32,
        arg: u64,
        buffer: *mut c_void,
        buffersize: i32,
    ) -> i32;
}

#[cfg(target_os = "macos")]
fn unix_created(pid: u32) -> u64 {
    const PROC_PIDTBSDINFO: i32 = 3;
    let mut info: ProcBsdInfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<ProcBsdInfo>() as i32;
    let written = unsafe {
        proc_pidinfo(
            pid as i32,
            PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut ProcBsdInfo).cast(),
            size,
        )
    };
    assert_eq!(written, size, "读取进程创建时间失败");
    info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec
}

#[cfg(target_os = "linux")]
extern "C" {
    fn sysconf(name: c_int) -> c_long;
}

#[cfg(target_os = "linux")]
fn unix_created(pid: u32) -> u64 {
    const SC_CLK_TCK: c_int = 2;
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("读取进程状态失败");
    let end = text.rfind(')').expect("进程状态缺少结束括号");
    let fields: Vec<&str> = text[end + 1..].split_whitespace().collect();
    assert!(fields.len() >= 20, "进程状态字段不足");
    let ticks: u64 = fields[19].parse().expect("进程启动时间不是数字");
    let clk_tck = unsafe { sysconf(SC_CLK_TCK) };
    assert!(clk_tck > 0, "读取时钟频率失败");
    u64::try_from(
        u128::from(ticks) * 1_000_000 / u128::try_from(clk_tck).expect("时钟频率无效"),
    )
    .expect("进程创建时间超出范围")
}

#[cfg(all(unix, not(target_os = "macos"), not(target_os = "linux")))]
fn unix_created(_pid: u32) -> u64 {
    0
}

fn publish(root: &Path, pid: u32, created: u64) {
    let pending = root.join(format!("{pid}.pending"));
    std::fs::write(&pending, format!("{pid} {created}")).expect("写入进程登记");
    std::fs::rename(pending, root.join(format!("{pid}.identity"))).expect("发布进程登记");
}

#[cfg(windows)]
fn register(root: &Path, pid: u32, handle: *mut c_void) {
    publish(root, pid, windows_created(handle));
}

#[cfg(unix)]
fn register(root: &Path, pid: u32) {
    publish(root, pid, unix_created(pid));
}

fn wait_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !path.exists() {
        assert!(Instant::now() < deadline, "等待测试控制点超时");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn json_string(value: &str) -> String {
    let mut result = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => result.push_str("\\\""),
            '\\' => result.push_str("\\\\"),
            ch if ch < ' ' => result.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => result.push(ch),
        }
    }
    result.push('"');
    result
}

fn main() {
    let root =
        std::path::PathBuf::from(std::env::var_os("CXB_DIAG_FIXTURE_ROOT").expect("夹具目录"));
    let mode = std::env::var("CXB_DIAG_FIXTURE_MODE").expect("夹具模式");
    if mode != "leaf" {
        #[cfg(windows)]
        register(&root, std::process::id(), unsafe { GetCurrentProcess() });
        #[cfg(unix)]
        register(&root, std::process::id());
    }
    if mode == "leaf" {
        std::fs::write(root.join("leaf.ready"), "已持有输出句柄").unwrap();
        wait_file(&root.join("leaf.release"));
        return;
    }
    if mode == "tree" {
        let child = Command::new(std::env::current_exe().unwrap())
            .env("CXB_DIAG_FIXTURE_MODE", "leaf")
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("创建后代");
        // 登记创建时间，不能仅保存可能复用的 PID。
        #[cfg(windows)]
        register(&root, child.id(), child.as_raw_handle());
        #[cfg(unix)]
        register(&root, child.id());
        wait_file(&root.join("leaf.ready"));
        std::fs::write(root.join("tree.ready"), "父子均已登记").unwrap();
        wait_file(&root.join("parent.release"));
        return;
    }
    let args: Vec<_> = std::env::args().skip(1).map(|v| json_string(&v)).collect();
    std::fs::write(root.join("argv.json"), format!("[{}]", args.join(","))).unwrap();
    let mut stdin = Vec::new();
    std::io::stdin()
        .read_to_end(&mut stdin)
        .expect("读取空输入");
    assert!(stdin.is_empty(), "诊断标准输入必须为空");
    std::io::stdout().write_all(b"stdout\0\xff\r\n").unwrap();
    std::io::stdout().flush().unwrap();
    std::io::stderr().write_all(b"stderr\0\xfe\r\n").unwrap();
    std::io::stderr().flush().unwrap();
    let code: u32 = std::env::var("CXB_DIAG_FIXTURE_CODE")
        .unwrap_or_else(|_| "0".into())
        .parse()
        .unwrap();
    std::process::exit(code as i32);
}
