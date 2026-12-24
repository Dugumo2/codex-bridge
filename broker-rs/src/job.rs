//! 子进程树回收抽象。
//!
//! Windows 使用 Job Object：broker 启动第一件事是创建一个设了
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 Job，把自身加入。之后 spawn 的子进程
//! （私有 app-server、`cmd.exe` 外壳及其子孙、共享接入时的 proxy）自动属于它；
//! broker 无论怎样退出，最后一个句柄关闭时系统结束整棵树。
//! 这取代上游的 startupGuard 循环和 `taskkill /T /F`。
//!
//! - 句柄不可继承：`CreateJobObjectW` 的安全属性传空，子进程拿不到这个句柄，
//!   所以 broker 退出就是最后一个句柄关闭。
//! - 嵌套 Job 可用：已在 Claude Code 的 Job 里的进程仍能加入自己的 Job。
//! - [`BrokerJob`] 必须一直持有到进程退出；提前 drop 会立刻结束所有子进程以及 broker 自身。
//!
//! Unix 没有等价机制，改为每个子进程自成进程组：[`ChildTree`] 丢弃时向整组发送
//! `SIGKILL`。进程已经退完、组不存在（`ESRCH`）是正常收尾，不算错误。

use std::sync::OnceLock;

#[cfg(windows)]
use win32job::{ExtendedLimitInfo, Job};

#[cfg(windows)]
pub type JobError = win32job::JobError;
#[cfg(unix)]
pub type JobError = std::io::Error;

/// 进程级的 Job：静态变量不会被析构，句柄一直保持到进程退出，由系统关闭。
static PROCESS_JOB: OnceLock<BrokerJob> = OnceLock::new();

/// broker 自己的 Job。只要它还活着，Job 就在；进程退出时由系统关闭句柄。
#[cfg(windows)]
#[derive(Debug)]
pub struct BrokerJob {
    job: Job,
}

/// Unix 上没有进程级 Job；保留同样的调用外形，便于服务流程只有一份。
#[cfg(unix)]
#[derive(Debug)]
pub struct BrokerJob {
    _private: (),
}

#[cfg(windows)]
impl BrokerJob {
    /// 创建设了「关闭即结束」的 Job（尚未加入任何进程）。
    pub fn new_kill_on_close() -> Result<Self, JobError> {
        let mut info = ExtendedLimitInfo::new();
        info.limit_kill_on_job_close();
        let job = Job::create_with_limit_info(&info)?;
        Ok(Self { job })
    }

    /// 创建 Job 并把当前进程加入。失败时调用方记告警后继续运行：没有 Job 时子进程
    /// 只能靠关闭流程回收，崩溃时可能残留，但不影响正常服务。
    fn adopt_current_process() -> Result<Self, JobError> {
        let job = Self::new_kill_on_close()?;
        job.job.assign_current_process()?;
        Ok(job)
    }

    /// 创建 Job、把当前进程加入，并保存到进程级静态变量，保证句柄活到进程退出。
    /// 不能把返回值放在局部变量里：局部变量一释放，Job 关闭，系统会立刻结束包括 broker 自身在内的所有进程。
    /// 重复调用返回第一次创建的那个。
    pub fn adopt_for_process_lifetime() -> Result<&'static BrokerJob, JobError> {
        if let Some(job) = PROCESS_JOB.get() {
            return Ok(job);
        }
        let mut created = Some(Self::adopt_current_process()?);
        let stored = PROCESS_JOB.get_or_init(|| created.take().expect("只取一次"));
        if let Some(extra) = created {
            // 并发调用时多建的那个 Job 也已经包含当前进程，释放它同样会结束进程，只能放着不关。
            std::mem::forget(extra);
        }
        Ok(stored)
    }

    /// 把指定进程加入本 Job（测试和将来的显式加入用）。
    pub fn assign(&self, process_handle: isize) -> Result<(), JobError> {
        self.job.assign_process(process_handle)
    }
}

#[cfg(unix)]
impl BrokerJob {
    /// Unix 没有可接管进程生命周期的 Job；只保持调用形状，不做任何事。
    pub fn adopt_for_process_lifetime() -> Result<&'static BrokerJob, JobError> {
        Ok(PROCESS_JOB.get_or_init(|| Self { _private: () }))
    }
}

/// 丢弃即结束整棵子进程树。
#[cfg(windows)]
#[derive(Debug)]
pub struct ChildTree {
    job: Option<BrokerJob>,
}

#[cfg(windows)]
impl ChildTree {
    /// Windows：独立 Job。创建命令时带挂起标志，加入 Job 后再恢复主线程。
    pub fn isolated() -> Result<Self, JobError> {
        Ok(Self {
            job: Some(BrokerJob::new_kill_on_close()?),
        })
    }

    /// Windows：不建独立 Job，靠 broker 进程级 Job 兜底。
    pub fn inherited() -> Self {
        Self { job: None }
    }

    /// 按本树的创建方式调整命令。
    pub fn prepare(&self, cmd: &mut tokio::process::Command) {
        if self.job.is_some() {
            use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
            // 创建标志没有读取接口，无法只追加；broker 的子进程本来就不应新开可见窗口。
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        }
    }

    /// 纳入刚创建的子进程。Windows 独立 Job 要先加入再恢复挂起的主线程。
    pub fn attach(&mut self, child: &tokio::process::Child) -> Result<(), String> {
        if let Some(job) = &self.job {
            let pid = child.id().ok_or(crate::i18n::tr(
                "子进程已结束",
                "The child process has ended",
            ))?;
            // 独立 Job 目前只用于 proxy；错误文案与既有 proxy 启动路径保持一致。
            job.assign(child.raw_handle().ok_or(crate::i18n::tr(
                "子进程已结束",
                "The child process has ended",
            ))? as isize)
                .map_err(|error| {
                    crate::i18n::trf!(
                        "将 proxy 加入独立 Job 失败：{error}",
                        "Adding the proxy to its separate Job failed: {error}"
                    )
                })?;
            resume_suspended(pid)?;
        }
        Ok(())
    }

    /// 等直接子进程退出并回收。Windows 的 Job 不按编号追踪进程，直接等待即可。
    pub async fn wait(
        &mut self,
        child: &mut tokio::process::Child,
    ) -> std::io::Result<std::process::ExitStatus> {
        child.wait().await
    }
}

#[cfg(windows)]
impl Drop for ChildTree {
    fn drop(&mut self) {
        // 独立 Job 的句柄随字段释放关闭；系统按 KILL_ON_JOB_CLOSE 结束整棵树。
    }
}

/// 丢弃即结束整棵子进程树。
#[cfg(unix)]
#[derive(Debug, Default)]
pub struct ChildTree {
    pgids: Vec<libc::pid_t>,
}

#[cfg(unix)]
impl ChildTree {
    /// Unix：新进程组；是否另有进程级兜底在 Unix 上没有区别。
    pub fn isolated() -> Result<Self, JobError> {
        Ok(Self::inherited())
    }

    /// Unix：新进程组。子进程的子孙默认继承这个组。
    pub fn inherited() -> Self {
        Self::default()
    }

    /// 让子进程以自己的 PID 为组号自成进程组。
    pub fn prepare(&self, cmd: &mut tokio::process::Command) {
        cmd.process_group(0);
    }

    /// 记下刚创建的子进程组号。按 `prepare` 创建时，子进程的组号就是它的 PID。
    pub fn attach(&mut self, child: &tokio::process::Child) -> Result<(), String> {
        let pgid = child.id().ok_or(crate::i18n::tr(
            "子进程已结束",
            "The child process has ended",
        ))? as libc::pid_t;
        if !self.pgids.contains(&pgid) {
            self.pgids.push(pgid);
        }
        Ok(())
    }

    /// 等直接子进程退出后再回收。首领退出而未回收时仍占着组号，这时结束整组不会误伤复用该组号的无关进程组；
    /// 回收前把组号移出登记，之后 `Drop` 不再向它发信号。
    pub async fn wait(
        &mut self,
        child: &mut tokio::process::Child,
    ) -> std::io::Result<std::process::ExitStatus> {
        if let Some(pid) = child.id() {
            let pgid = pid as libc::pid_t;
            if self.pgids.contains(&pgid) {
                loop {
                    match leader_exited(pgid) {
                        Ok(true) => {
                            if let Err(error) = kill_process_group(pgid) {
                                tracing::warn!(%error, pgid, "结束子进程组失败");
                            }
                            break;
                        }
                        Ok(false) => tokio::time::sleep(LEADER_POLL).await,
                        Err(error) => {
                            // 首领已无法查看（例如已被别处回收），组号随时可能被复用，只能放弃结束这一组。
                            tracing::warn!(%error, pgid, "查询子进程组首领失败，不再结束该组");
                            break;
                        }
                    }
                }
                self.pgids.retain(|&registered| registered != pgid);
            }
        }
        child.wait().await
    }
}

#[cfg(unix)]
const LEADER_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// 首领是否已经退出。`WNOWAIT` 只查看不回收：首领留作僵尸期间，它的进程号与组号都不会被复用。
#[cfg(unix)]
pub(crate) fn leader_exited(pid: libc::pid_t) -> std::io::Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) } == -1 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(error);
    }
    // 没有可报告的子进程时 info 保持全零；有退出的首领时 si_signo 为 SIGCHLD。
    Ok(info.si_signo != 0)
}

#[cfg(unix)]
fn kill_process_group_result(error: std::io::Error) -> std::io::Result<()> {
    // macOS 对已收到 SIGKILL、正在退出但尚未完全消失的进程组返回 EPERM；这不同于真正的权限不足。
    let already_fatal = cfg!(target_os = "macos") && error.raw_os_error() == Some(libc::EPERM);
    if error.raw_os_error() == Some(libc::ESRCH) || already_fatal {
        Ok(())
    } else {
        Err(error)
    }
}

#[cfg(unix)]
fn kill_process_group(pgid: libc::pid_t) -> std::io::Result<()> {
    if unsafe { libc::kill(-pgid, libc::SIGKILL) } == 0 {
        return Ok(());
    }
    kill_process_group_result(std::io::Error::last_os_error())
}

#[cfg(unix)]
impl Drop for ChildTree {
    fn drop(&mut self) {
        for &pgid in &self.pgids {
            if let Err(error) = kill_process_group(pgid) {
                tracing::warn!(%error, pgid, "结束子进程组失败");
            }
        }
    }
}

/// 外层 Job 的检测结论与依据。
///
/// 必须在加入自身 Job 前检测；允许脱离不等于已经脱离。依据对象的字段：
/// - `inJob`、`killOnClose`：serve 自查的结果，存活判定只看这两项；
/// - `breakawayAllowed`：所查 Job 的限制标志是否允许脱离（BREAKAWAY_OK 或 SILENT_BREAKAWAY_OK）；
/// - `breakaway`：launch 本次是否带 `CREATE_BREAKAWAY_FROM_JOB` 创建成功，直接启动 serve 时为 null。
///   为 true 也不等于「已证明脱离全部 Job」：调用方原本不在 Job 里时创建同样会成功；
/// - `queryScope`：Windows 固定为 `immediateJob`（只查直接所属的 Job，外层祖先 Job 的设置测不出）；
///   Unix 没有 Job 可查，固定为 `none`。
/// - 检测失败时 `inJob`、`killOnClose`、`breakawayAllowed` 为 null，`breakaway` 与 `queryScope` 照常，另带 `error`。
#[derive(Debug, Clone)]
pub struct ParentJob {
    pub survives: bool,
    pub evidence: serde_json::Value,
}

// ABI 对照 Windows SDK winnt.h 的 JOBOBJECT_BASIC_LIMIT_INFORMATION、
// IO_COUNTERS 与 JOBOBJECT_EXTENDED_LIMIT_INFORMATION；保持现有依赖与功能开关不变。
#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct BasicLimits {
    process_time: i64,
    job_time: i64,
    flags: u32,
    min_working_set: usize,
    max_working_set: usize,
    active_processes: u32,
    affinity: usize,
    priority: u32,
    scheduling: u32,
}
#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct ExtendedLimits {
    basic: BasicLimits,
    io: [u64; 6],
    process_memory: usize,
    job_memory: usize,
    peak_process_memory: usize,
    peak_job_memory: usize,
}
#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn IsProcessInJob(
        process: *mut std::ffi::c_void,
        job: *mut std::ffi::c_void,
        result: *mut i32,
    ) -> i32;
    fn QueryInformationJobObject(
        job: *mut std::ffi::c_void,
        class: i32,
        info: *mut std::ffi::c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}
#[cfg(windows)]
const QUERY_SCOPE: &str = "immediateJob";

#[cfg(windows)]
fn parent_job_result(in_job: bool, flags: u32, launched_breakaway: Option<bool>) -> ParentJob {
    let kill = flags & 0x2000 != 0;
    let allowed = flags & (0x800 | 0x1000) != 0;
    ParentJob {
        survives: !in_job || !kill,
        evidence: serde_json::json!({
            "inJob": in_job,
            "killOnClose": kill,
            "breakawayAllowed": allowed,
            "breakaway": launched_breakaway,
            "queryScope": QUERY_SCOPE,
        }),
    }
}

/// `launched_breakaway` 是 launch 经隐藏参数传来的结果（[`crate::launch`]），只记作依据。
#[cfg(windows)]
pub fn detect_parent_job(launched_breakaway: Option<bool>) -> ParentJob {
    let detect = || -> std::io::Result<ParentJob> {
        let mut in_job = 0;
        // 指针指向可写本地变量；NULL Job 查询当前进程所属 Job，不创建或接管任何句柄。
        unsafe {
            if IsProcessInJob(
                windows_sys::Win32::System::Threading::GetCurrentProcess(),
                std::ptr::null_mut(),
                &mut in_job,
            ) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            if in_job == 0 {
                return Ok(parent_job_result(false, 0, launched_breakaway));
            }
            let mut info = ExtendedLimits::default();
            if QueryInformationJobObject(
                std::ptr::null_mut(),
                9,
                (&mut info as *mut ExtendedLimits).cast(),
                std::mem::size_of::<ExtendedLimits>() as u32,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(parent_job_result(
                true,
                info.basic.flags,
                launched_breakaway,
            ))
        }
    };
    detect().unwrap_or_else(|error| {
        tracing::warn!(%error, "父 Job 检测失败，按不能保证存活报告");
        detection_failed(&error, launched_breakaway)
    })
}

/// Unix 没有外层 Job 可查询；serve 由 launch 放入新会话后即不受调用方进程组影响。
#[cfg(unix)]
pub fn detect_parent_job(launched_breakaway: Option<bool>) -> ParentJob {
    ParentJob {
        survives: true,
        evidence: serde_json::json!({
            "inJob": false,
            "killOnClose": false,
            "breakawayAllowed": null,
            "breakaway": launched_breakaway,
            "queryScope": "none",
        }),
    }
}

#[cfg(windows)]
fn detection_failed(error: &std::io::Error, launched_breakaway: Option<bool>) -> ParentJob {
    ParentJob {
        survives: false,
        evidence: serde_json::json!({
            "inJob": null,
            "killOnClose": null,
            "breakawayAllowed": null,
            "breakaway": launched_breakaway,
            "queryScope": QUERY_SCOPE,
            "error": error.to_string(),
        }),
    }
}

/// 恢复以 `CREATE_SUSPENDED` 创建的进程的主线程。用法：挂起创建 → 加入 Job → 再恢复，
/// 堵住「先生成子孙、再加入 Job」的竞态（launch 测试把进程放进指定 Job 也用它）。
/// 挂起创建的进程只有主线程，所以按进程号在线程快照里找到的第一个线程就是它。
#[cfg(windows)]
pub fn resume_suspended(pid: u32) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(crate::i18n::trf!(
            "获取挂起进程的线程快照失败：{}",
            "Getting a thread snapshot of the suspended process failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    let mut found = unsafe { Thread32First(snapshot, &mut entry) };
    let mut result = Err(crate::i18n::tr(
        "找不到挂起进程的主线程",
        "Cannot find the main thread of the suspended process",
    )
    .into());
    while found != 0 {
        if entry.th32OwnerProcessID == pid {
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if thread.is_null() {
                result = Err(crate::i18n::trf!(
                    "打开挂起进程的主线程失败：{}",
                    "Opening the main thread of the suspended process failed: {}",
                    std::io::Error::last_os_error()
                ));
            } else {
                result = if unsafe { ResumeThread(thread) } == u32::MAX {
                    Err(crate::i18n::trf!(
                        "恢复挂起进程的主线程失败：{}",
                        "Resuming the main thread of the suspended process failed: {}",
                        std::io::Error::last_os_error()
                    ))
                } else {
                    Ok(())
                };
                unsafe {
                    CloseHandle(thread);
                }
            }
            break;
        }
        found = unsafe { Thread32Next(snapshot, &mut entry) };
    }
    unsafe {
        CloseHandle(snapshot);
    }
    result
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    #[test]
    fn 释放_job_时其中的进程被结束() {
        let job = BrokerJob::new_kill_on_close().expect("创建 Job");
        // ping 会持续运行约 30 秒，足够观察是否被 Job 结束。
        let mut child = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // 测试进程没有控制台时（如在后台或 CI 中运行），不隐藏就会给 ping 新开可见控制台窗口。
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("启动 ping");
        job.assign(child.as_raw_handle() as isize)
            .expect("加入 Job");
        assert!(child.try_wait().unwrap().is_none(), "加入后应仍在运行");

        drop(job);
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if status.is_none() {
            let _ = child.kill();
        }
        assert!(status.is_some(), "释放 Job 后 5 秒内子进程应被结束");
    }
}

#[cfg(all(test, windows))]
mod parent_tests {
    use super::*;
    #[test]
    fn 允许脱离不能抵消仍在父任务中的关闭风险() {
        assert!(parent_job_result(false, 0, None).survives);
        assert!(parent_job_result(true, 0, None).survives);
        for flags in [0x2000, 0x2000 | 0x800, 0x2000 | 0x1000] {
            let result = parent_job_result(true, flags, None);
            assert!(!result.survives);
            assert_eq!(result.evidence["killOnClose"], true);
        }
        assert_eq!(std::mem::size_of::<ExtendedLimits>(), 144);
    }

    #[test]
    fn 依据区分允许脱离与实际脱离且只查直接所属_job() {
        let allowed = parent_job_result(true, 0x800, Some(false));
        assert_eq!(
            allowed.evidence,
            serde_json::json!({"inJob": true, "killOnClose": false, "breakawayAllowed": true,
                "breakaway": false, "queryScope": "immediateJob"})
        );
        // 脱离成功只作依据：判定仍看 serve 自查到的 Job。
        let launched = parent_job_result(true, 0x2000, Some(true));
        assert!(!launched.survives);
        assert_eq!(launched.evidence["breakaway"], true);
        assert_eq!(launched.evidence["breakawayAllowed"], false);
        let direct = parent_job_result(false, 0, None);
        assert!(direct.evidence["breakaway"].is_null());
    }

    #[test]
    fn 检测失败按不能保证存活并保留错误与_launch_结果() {
        let failed = detection_failed(&std::io::Error::from_raw_os_error(5), Some(false));
        assert!(!failed.survives);
        assert!(failed.evidence["inJob"].is_null());
        assert!(failed.evidence["breakawayAllowed"].is_null());
        assert_eq!(failed.evidence["breakaway"], false);
        assert_eq!(failed.evidence["queryScope"], "immediateJob");
        assert!(failed.evidence["error"].is_string());
    }

    #[test]
    fn 本进程检测结果字段齐全() {
        let detected = detect_parent_job(None);
        for field in [
            "inJob",
            "killOnClose",
            "breakawayAllowed",
            "breakaway",
            "queryScope",
        ] {
            assert!(detected.evidence.get(field).is_some(), "缺少 {field}");
        }
        assert_eq!(detected.evidence["error"], serde_json::Value::Null);
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;
    use std::io::Error;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;

    fn pid_exists(pid: u32) -> bool {
        if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
            return true;
        }
        Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }

    #[tokio::test]
    async fn 丢弃进程树后整组被结束() {
        let mut tree = ChildTree::isolated().expect("创建进程树");
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("sleep 30 & echo $!; wait")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        tree.prepare(&mut command);
        let mut child = command.spawn().expect("启动进程组");
        tree.attach(&child).expect("登记进程组");
        let mut stdout = BufReader::new(child.stdout.take().expect("标准输出管道"));
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
            .await
            .expect("后代编号必须按期输出")
            .expect("读取后代编号");
        let descendant: u32 = line.trim().parse().expect("后代编号必须是数字");

        drop(tree);
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("进程组首领必须按期退出")
            .expect("等待进程组首领");
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(libc::SIGKILL),
            "进程组首领应被 SIGKILL 结束"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while pid_exists(descendant) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!pid_exists(descendant), "后代必须随进程组结束");
    }

    #[tokio::test]
    async fn 首领退出后回收前结束整组且不再登记组号() {
        let mut tree = ChildTree::inherited();
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("sleep 30 & echo $!; exit 0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        tree.prepare(&mut command);
        let mut child = command.spawn().expect("启动进程组");
        tree.attach(&child).expect("登记进程组");
        let leader = child.id().expect("子进程尚未等待") as libc::pid_t;
        let mut stdout = BufReader::new(child.stdout.take().expect("标准输出管道"));
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
            .await
            .expect("后代编号必须按期输出")
            .expect("读取后代编号");
        let descendant: u32 = line.trim().parse().expect("后代编号必须是数字");
        tokio::time::timeout(Duration::from_secs(5), tree.wait(&mut child))
            .await
            .expect("进程组首领必须按期回收")
            .expect("等待进程组首领");
        assert!(
            !tree.pgids.contains(&leader),
            "首领回收后组号可能被复用，不得留在登记里"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while pid_exists(descendant) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let gone = !pid_exists(descendant);
        if !gone {
            unsafe { libc::kill(descendant as libc::pid_t, libc::SIGKILL) };
        }
        assert!(gone, "首领回收前必须结束整组，仍存活的后代不得泄漏");
    }

    #[test]
    fn 进程组已消失或已在收尾时不算结束失败() {
        assert!(kill_process_group_result(std::io::Error::from_raw_os_error(libc::ESRCH)).is_ok());
        let eperm = kill_process_group_result(std::io::Error::from_raw_os_error(libc::EPERM));
        if cfg!(target_os = "macos") {
            assert!(eperm.is_ok(), "macOS 对已收到 SIGKILL 的进程组返回 EPERM");
        } else {
            assert!(eperm.is_err(), "其他 Unix 的 EPERM 必须保留为权限错误");
        }
    }

    #[tokio::test]
    async fn 已退出的进程组按无组处理() {
        let mut tree = ChildTree::inherited();
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(":").kill_on_drop(true);
        tree.prepare(&mut command);
        let mut child = command.spawn().expect("启动短进程");
        tree.attach(&child).expect("登记进程组");
        let pgid = child.id().expect("子进程尚未等待") as libc::pid_t;
        child.wait().await.expect("等待短进程");
        assert!(kill_process_group(pgid).is_ok(), "无此组必须视为已收尾");
        drop(tree);
    }

    #[test]
    fn 外层任务检测返回无任务依据() {
        for launched in [None, Some(false), Some(true)] {
            let detected = detect_parent_job(launched);
            assert!(detected.survives);
            assert_eq!(
                detected.evidence,
                serde_json::json!({
                    "inJob": false,
                    "killOnClose": false,
                    "breakawayAllowed": null,
                    "breakaway": launched,
                    "queryScope": "none",
                })
            );
        }
    }
}
