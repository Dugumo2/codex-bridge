//! 生命周期的专用单次存储票据；终结失败后绝不重试同一版本。
use super::{disk::read_envelope_limited, disk::Disk, purge::RunHeader, StoreError};
use crate::i18n::tr;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Archive,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    LocalPurging,
    Forwarded,
    UpstreamDone,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Instance {
    pub pid: u32,
    pub created_at: u64,
    /// Linux 的 `created_at` 从开机算起，重启后可能与别的进程重合，所以另记本次开机的编号；
    /// 其他平台的创建时间是绝对时间，不写。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attempt {
    pub attempt: u64,
    /// 线上已结束：不会再有回包或上游副作用；落盘沿用旧键 `settled`。
    #[serde(rename = "settled")]
    pub finished: bool,
    /// 结果已确定；旧记录没有此键时由 `finished` 推导。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided: Option<bool>,
    pub server_kind: String,
    pub instance: Option<Instance>,
}

impl Attempt {
    pub fn decided(&self) -> bool {
        self.decided.unwrap_or(self.finished)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub operation_id: String,
    pub kind: Kind,
    pub thread_id: String,
    pub short_id: String,
    pub preview: Option<String>,
    pub phase: Phase,
    pub attempts: Vec<Attempt>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    pub records: BTreeMap<String, Record>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultValue {
    Written(u64),
    Scanned(Vec<RunHeader>),
    Run(Option<Box<crate::runs::RunRecord>>),
    Failed(String),
}

#[derive(Debug, Clone, Default)]
pub struct Ticket(Arc<Mutex<Option<ResultValue>>>);
impl PartialEq for Ticket {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Ticket {}
impl Ticket {
    pub fn result(&self) -> Option<ResultValue> {
        self.0.lock().unwrap().clone()
    }
    pub fn finish(&self, value: ResultValue) {
        let mut slot = self.0.lock().unwrap();
        if slot.is_none() {
            *slot = Some(value);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkKind {
    Write { version: u64, file: File },
    Scan { seeds: Vec<RunHeader> },
    ReadRun(String),
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Work {
    pub kind: WorkKind,
    pub ticket: Ticket,
}

#[cfg(windows)]
pub(crate) fn instance_from_handle(
    pid: u32,
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> Option<Instance> {
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading::GetProcessTimes};
    let mut created = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exited = created;
    let mut kernel = created;
    let mut user = created;
    // 句柄由调用方持有；所有输出指针均指向本栈帧。
    if unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        return None;
    }
    Some(Instance {
        pid,
        created_at: (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
        boot_id: None,
    })
}

#[cfg(target_os = "macos")]
pub(crate) fn process_start_time_usec(pid: u32) -> Option<u64> {
    if pid == 0 || pid > libc::pid_t::MAX as u32 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>();
    // 所有输出都写入本栈帧中固定大小的 proc_bsdinfo；`proc_pidinfo` 返回实际写入字节数。
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::pid_t,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast::<std::ffi::c_void>(),
            size as i32,
        )
    };
    if written != size as i32 {
        return None;
    }
    Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinuxProcessStat {
    state: char,
    start_time_usec: u64,
}

#[cfg(target_os = "linux")]
fn parse_linux_process_stat(text: &str, clk_tck: i64) -> Option<LinuxProcessStat> {
    if clk_tck <= 0 {
        return None;
    }
    let end = text.rfind(')')?;
    let fields: Vec<&str> = text[end + 1..].split_whitespace().collect();
    if fields.len() < 20 {
        return None;
    }
    let state = fields[0].chars().next()?;
    let ticks = fields[19].parse::<u64>().ok()?;
    let start_time_usec =
        u64::try_from(u128::from(ticks) * 1_000_000 / u128::try_from(clk_tck).ok()?).ok()?;
    Some(LinuxProcessStat {
        state,
        start_time_usec,
    })
}

#[cfg(target_os = "linux")]
fn read_linux_process_stat(pid: u32) -> Option<LinuxProcessStat> {
    if pid == 0 || pid > libc::pid_t::MAX as u32 {
        return None;
    }
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    parse_linux_process_stat(&text, clk_tck)
}

#[cfg(target_os = "linux")]
pub(crate) fn process_start_time_usec(pid: u32) -> Option<u64> {
    read_linux_process_stat(pid).map(|stat| stat.start_time_usec)
}

#[cfg(target_os = "linux")]
fn linux_boot_id() -> Option<String> {
    let text = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = text.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

/// 不是同一次开机、进程已终止、或进程号已被别的进程占用，都算退出；读不到就不下结论。
#[cfg(target_os = "linux")]
fn linux_instance_exited(
    instance: &Instance,
    boot_id: Option<&str>,
    stat: Option<LinuxProcessStat>,
) -> bool {
    let rebooted = matches!((instance.boot_id.as_deref(), boot_id), (Some(a), Some(b)) if a != b);
    rebooted
        || stat.is_some_and(|stat| {
            matches!(stat.state, 'Z' | 'X') || stat.start_time_usec != instance.created_at
        })
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn instance_from_pid(pid: u32) -> Option<Instance> {
    process_start_time_usec(pid).map(|created_at| Instance {
        pid,
        created_at,
        #[cfg(target_os = "linux")]
        boot_id: linux_boot_id(),
        #[cfg(target_os = "macos")]
        boot_id: None,
    })
}

pub(crate) fn instance_exited(instance: &Instance) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, ERROR_INVALID_PARAMETER},
            System::Threading::{
                GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        };
        // 只查询进程身份，不终止进程；权限或查询失败都不能当作退出证据。
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, instance.pid) };
        if handle.is_null() {
            return std::io::Error::last_os_error().raw_os_error()
                == Some(ERROR_INVALID_PARAMETER as i32);
        }
        let observed = instance_from_handle(instance.pid, handle);
        let mut code = 259;
        let exited = unsafe { GetExitCodeProcess(handle, &mut code) } != 0 && code != 259;
        unsafe { CloseHandle(handle) };
        observed.is_some_and(|value| value.created_at != instance.created_at || exited)
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        if instance.pid == 0 || instance.pid > libc::pid_t::MAX as u32 {
            return true;
        }
        let error = (unsafe { libc::kill(instance.pid as libc::pid_t, 0) } != 0)
            .then(|| std::io::Error::last_os_error().raw_os_error());
        if error == Some(Some(libc::ESRCH)) {
            return true;
        }
        // 进程号被其他用户的进程占用时 kill 返回 EPERM，但 /proc 里的状态仍可读，照样能认出不是原来的进程。
        #[cfg(target_os = "linux")]
        {
            linux_instance_exited(
                instance,
                linux_boot_id().as_deref(),
                read_linux_process_stat(instance.pid),
            )
        }
        #[cfg(target_os = "macos")]
        {
            error.is_none()
                && process_start_time_usec(instance.pid)
                    .is_some_and(|created_at| created_at != instance.created_at)
        }
    }
    #[cfg(all(not(windows), not(target_os = "macos"), not(target_os = "linux")))]
    {
        let _ = instance;
        false
    }
}

pub(super) fn recover_instances(file: &mut File) {
    for record in file.records.values_mut() {
        for attempt in &mut record.attempts {
            if attempt.server_kind == "private"
                && attempt.instance.as_ref().is_some_and(instance_exited)
            {
                attempt.finished = true;
                attempt.decided = Some(true);
            }
        }
    }
}

/// 恢复后仍未确认退出的旧私有实例，去重。
pub(crate) fn unfinished_instances(file: &File) -> Vec<Instance> {
    let mut instances = Vec::new();
    for attempt in file.records.values().flat_map(|record| &record.attempts) {
        if let Some(instance) = attempt.instance.as_ref().filter(|i| {
            attempt.server_kind == "private" && !attempt.finished && !instances.contains(*i)
        }) {
            instances.push(instance.clone());
        }
    }
    instances
}

impl Disk {
    /// purge 与生命周期共用只读扫描，损坏和读取失败均向上传递。
    pub(super) fn scan_run_headers(&self) -> Result<BTreeMap<String, RunHeader>, StoreError> {
        let mut headers = BTreeMap::new();
        let mut bytes = 0;
        for entry in std::fs::read_dir(self.dir.join("runs"))? {
            self.gate.check()?;
            let entry = entry?;
            if entry.path().extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            bytes += entry.metadata()?.len();
            if bytes > super::load::MAX_INITIALIZATION_BYTES {
                return Err(std::io::Error::other(tr(
                    "运行头扫描超过字节预算",
                    "Scanning run headers exceeded the byte budget",
                ))
                .into());
            }
            if let Some(header) = read_envelope_limited::<RunHeader>(
                &entry.path(),
                super::load::MAX_INITIALIZATION_BYTES,
            )? {
                if header.epoch > self.epoch {
                    return Err(StoreError::Superseded {
                        file: entry.file_name().to_string_lossy().into(),
                    });
                }
                headers.insert(header.payload.run_id.clone(), header.payload);
            }
        }
        Ok(headers)
    }

    pub(super) fn lifecycle_work(&mut self, work: &Work) -> Result<ResultValue, StoreError> {
        match &work.kind {
            WorkKind::Write { version, file } => {
                if *version <= self.lifecycle_version {
                    return Err(std::io::Error::other(tr(
                        "拒绝过期生命周期版本",
                        "An outdated lifecycle version was refused",
                    ))
                    .into());
                }
                self.lifecycle_version = *version;
                self.write_json(
                    "lifecycle.json",
                    &serde_json::to_vec(file).expect("生命周期记录可序列化"),
                )?;
                Ok(ResultValue::Written(*version))
            }
            WorkKind::Scan { seeds } => {
                let mut headers = self.scan_run_headers()?;
                for seed in seeds {
                    headers.insert(seed.run_id.clone(), seed.clone());
                }
                Ok(ResultValue::Scanned(headers.into_values().collect()))
            }
            WorkKind::ReadRun(id) => {
                if !super::queue::valid_id(id) {
                    return Err(std::io::Error::other(tr("运行编号无效", "Invalid run ID")).into());
                }
                let record = read_envelope_limited::<crate::runs::RunRecord>(
                    &self.dir.join(super::run_file(id)),
                    super::load::MAX_INITIALIZATION_BYTES,
                )?;
                if record.as_ref().is_some_and(|r| r.epoch > self.epoch) {
                    return Err(StoreError::Superseded {
                        file: super::run_file(id),
                    });
                }
                Ok(ResultValue::Run(record.map(|r| Box::new(r.payload))))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        disk::{Disk, Gate},
        tests::{read, run, Temp},
        StoreConfig,
    };
    use std::sync::atomic::AtomicBool;

    fn open(config: &mut StoreConfig) -> (Disk, crate::store::Loaded) {
        Disk::initialize(
            config,
            Gate {
                cancelled: Arc::new(AtomicBool::new(false)),
                initialization: None,
            },
        )
        .unwrap()
    }
    fn record(phase: Phase, private: bool) -> Record {
        Record {
            operation_id: "op-test".into(),
            kind: Kind::Delete,
            thread_id: "P".into(),
            short_id: "12345678".into(),
            preview: Some("待删除线程".into()),
            phase,
            attempts: if phase == Phase::LocalPurging {
                vec![]
            } else {
                vec![Attempt {
                    attempt: 1,
                    finished: false,
                    decided: Some(false),
                    server_kind: if private { "private" } else { "shared" }.into(),
                    instance: private.then_some(Instance {
                        pid: u32::MAX,
                        created_at: 1,
                        boot_id: None,
                    }),
                }]
            },
            created_at: 1,
            updated_at: 2,
        }
    }

    #[test]
    fn 真实磁盘运行头扫描覆盖已淘汰失联运行且损坏不可忽略() {
        let temp = Temp::new();
        let mut disk = temp.disk();
        let mut old = run("old", "P", 1);
        old.state = crate::runs::RunState::Lost;
        old.stop_outcome = Some(crate::runs::StopOutcome::Unconfirmed);
        old.review_thread_id = Some("C".into());
        disk.write_json("runs/old.json", &serde_json::to_vec(&old).unwrap())
            .unwrap();
        let work = Work {
            kind: WorkKind::Scan { seeds: vec![] },
            ticket: Ticket::default(),
        };
        let ResultValue::Scanned(headers) = disk.lifecycle_work(&work).unwrap() else {
            panic!("应返回扫描头")
        };
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0], RunHeader::from(&old));
        std::fs::write(disk.dir.join("runs/broken.json"), b"{").unwrap();
        assert!(disk.lifecycle_work(&work).is_err());
    }

    #[test]
    fn 生命周期损坏或结构无效启动后保留失败而缺失为空() {
        let temp = Temp::new();
        let (disk, loaded) = open(&mut temp.config());
        assert!(loaded.lifecycle.unwrap().unwrap().records.is_empty());
        let path = disk.dir.join("lifecycle.json");
        drop(disk);
        for bytes in [
            b"{".as_slice(),
            br#"{"epoch":1,"revision":1,"payload":{}}"#,
            br#"{"epoch":1,"revision":1,"payload":{"records":{"P":{}}}}"#,
        ] {
            std::fs::write(&path, bytes).unwrap();
            let (_, loaded) = open(&mut temp.config());
            assert!(loaded.lifecycle.unwrap().is_err());
        }
    }

    #[test]
    fn 单次版本失败后不可再发布且新版本不被旧版本覆盖() {
        let temp = Temp::new();
        let mut disk = temp.disk();
        let path = disk.dir.join("lifecycle.json");
        std::fs::create_dir(&path).unwrap();
        let work = |version, file| Work {
            kind: WorkKind::Write { version, file },
            ticket: Ticket::default(),
        };
        let older = File {
            records: BTreeMap::from([("P".into(), record(Phase::Forwarded, false))]),
        };
        assert!(disk.lifecycle_work(&work(1, older.clone())).is_err());
        std::fs::remove_dir(&path).unwrap();
        assert_eq!(
            disk.lifecycle_work(&work(2, File::default())).unwrap(),
            ResultValue::Written(2)
        );
        assert!(disk.lifecycle_work(&work(1, older)).is_err());
        assert!(read::<File>(&path).payload.records.is_empty());
    }

    #[test]
    fn 三种持久阶段重启保留记录与实例终结证据且不重建索引() {
        for phase in [Phase::LocalPurging, Phase::Forwarded, Phase::UpstreamDone] {
            for private in [false, true] {
                let temp = Temp::new();
                let mut disk = temp.disk();
                let record = record(phase, private);
                disk.lifecycle_work(&Work {
                    kind: WorkKind::Write {
                        version: 1,
                        file: File {
                            records: BTreeMap::from([("P".into(), record.clone())]),
                        },
                    },
                    ticket: Ticket::default(),
                })
                .unwrap();
                let old = run("old", "P", 1);
                disk.write_json("runs/old.json", &serde_json::to_vec(&old).unwrap())
                    .unwrap();
                drop(disk);
                let (_, loaded) = open(&mut temp.config());
                let restored = &loaded.lifecycle.as_ref().unwrap().as_ref().unwrap().records["P"];
                assert_eq!(restored.phase, phase);
                assert_eq!(restored.short_id, record.short_id);
                assert_eq!(restored.preview, record.preview);
                assert!(loaded.index.threads.is_empty());
                if phase != Phase::LocalPurging {
                    let instance_recovery =
                        cfg!(windows) || cfg!(target_os = "macos") || cfg!(target_os = "linux");
                    assert_eq!(restored.attempts[0].finished, private && instance_recovery);
                    assert_eq!(restored.attempts[0].decided(), private && instance_recovery);
                }
            }
        }
    }

    #[test]
    #[cfg(windows)]
    fn 私有实例查询区分仍在已退出和编号复用() {
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let current =
            instance_from_handle(std::process::id(), unsafe { GetCurrentProcess() }).unwrap();
        assert!(!instance_exited(&current));
        assert!(instance_exited(&Instance {
            pid: current.pid,
            created_at: current.created_at + 1,
            boot_id: None,
        }));
        assert!(instance_exited(&Instance {
            pid: u32::MAX,
            created_at: 1,
            boot_id: None,
        }));
        let mut file = File {
            records: BTreeMap::from([("P".into(), record(Phase::Forwarded, true))]),
        };
        file.records.get_mut("P").unwrap().attempts[0].instance = None;
        recover_instances(&mut file);
        assert!(!file.records["P"].attempts[0].finished);
    }

    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn 私有实例查询区分仍在已退出和编号复用() {
        let current = instance_from_pid(std::process::id()).unwrap();
        assert!(current.created_at > 0);
        assert!(!instance_exited(&current));
        assert!(instance_exited(&Instance {
            pid: current.pid,
            created_at: current.created_at + 1,
            boot_id: None,
        }));
        assert!(instance_exited(&Instance {
            pid: u32::MAX,
            created_at: 1,
            boot_id: None,
        }));
        #[cfg(target_os = "linux")]
        assert!(instance_exited(&Instance {
            pid: libc::pid_t::MAX as u32,
            created_at: 1,
            boot_id: None,
        }));
        let mut file = File {
            records: BTreeMap::from([("P".into(), record(Phase::Forwarded, true))]),
        };
        file.records.get_mut("P").unwrap().attempts[0].instance = None;
        recover_instances(&mut file);
        assert!(!file.records["P"].attempts[0].finished);
    }

    #[cfg(target_os = "linux")]
    fn linux_stat_text(comm: &str, state: char, starttime: u64) -> String {
        let fillers = (0..18).map(|_| "1").collect::<Vec<_>>().join(" ");
        format!("123 ({comm}) {state} {fillers} {starttime}")
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn 进程状态文本按最后一个括号解析并换算创建时间() {
        let text = linux_stat_text("odd ) ( name", 'R', 200);
        let stat = parse_linux_process_stat(&text, 100).unwrap();
        assert_eq!(stat.state, 'R');
        assert_eq!(stat.start_time_usec, 2_000_000);
        assert!(parse_linux_process_stat(&text, 0).is_none());
        assert!(parse_linux_process_stat("123 (x) S 1 2", 100).is_none());
        let invalid = linux_stat_text("x", 'R', 200).replace(" 200", " no");
        assert!(parse_linux_process_stat(&invalid, 100).is_none());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn 进程退出判定保留读取失败并识别终结状态() {
        let instance = Instance {
            pid: 123,
            created_at: 2_000_000,
            boot_id: None,
        };
        let running = parse_linux_process_stat(&linux_stat_text("worker", 'R', 200), 100).unwrap();
        assert!(!linux_instance_exited(&instance, None, Some(running)));
        let reused = parse_linux_process_stat(&linux_stat_text("worker", 'R', 300), 100).unwrap();
        assert!(linux_instance_exited(&instance, None, Some(reused)));
        for state in ['Z', 'X'] {
            let ended =
                parse_linux_process_stat(&linux_stat_text("worker", state, 200), 100).unwrap();
            assert!(linux_instance_exited(&instance, None, Some(ended)));
        }
        assert!(!linux_instance_exited(&instance, None, None));

        // 重启后进程号与启动时间恰好相同，只有开机编号能分清；任一边缺编号时仍按启动时间判断。
        let saved = Instance {
            boot_id: Some("上次开机".into()),
            ..instance.clone()
        };
        assert!(linux_instance_exited(
            &saved,
            Some("本次开机"),
            Some(running)
        ));
        assert!(linux_instance_exited(&saved, Some("本次开机"), None));
        assert!(!linux_instance_exited(
            &saved,
            Some("上次开机"),
            Some(running)
        ));
        assert!(!linux_instance_exited(&saved, None, Some(running)));
        assert!(!linux_instance_exited(
            &instance,
            Some("本次开机"),
            Some(running)
        ));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn 实例身份带开机编号且其他用户占用进程号时能认出() {
        let current = instance_from_pid(std::process::id()).unwrap();
        assert_eq!(current.boot_id, linux_boot_id());
        assert!(current.boot_id.is_some());
        // 1 号进程通常属于 root：普通用户查询它时 kill 返回 EPERM，仍应按启动时间认出不是原来的进程。
        assert!(instance_exited(&Instance {
            pid: 1,
            created_at: u64::MAX,
            boot_id: linux_boot_id(),
        }));
    }

    #[test]
    fn 未确认退出的私有实例去重且排除已结束与共享尝试() {
        let instance = |pid| Instance {
            pid,
            created_at: 1,
            boot_id: None,
        };
        let attempt = |attempt, kind: &str, finished, pid| Attempt {
            attempt,
            finished,
            decided: Some(finished),
            server_kind: kind.into(),
            instance: Some(instance(pid)),
        };
        let mut first = record(Phase::Forwarded, true);
        first.attempts = vec![
            attempt(1, "private", false, 1),
            attempt(2, "private", false, 1),
            attempt(3, "private", true, 2),
            attempt(4, "shared", false, 3),
        ];
        let mut second = record(Phase::Forwarded, true);
        second.attempts = vec![attempt(1, "private", false, 4)];
        let file = File {
            records: BTreeMap::from([("P".into(), first), ("Q".into(), second)]),
        };
        assert_eq!(unfinished_instances(&file), vec![instance(1), instance(4)]);
        let old: Instance = serde_json::from_str(r#"{"pid":1,"createdAt":1}"#).unwrap();
        assert_eq!(old, instance(1));
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"pid":1,"createdAt":1}"#
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn 当前进程创建时间与系统运行时间一致() {
        let pid = std::process::id();
        let current = instance_from_pid(pid).unwrap();
        let elapsed = std::process::Command::new("ps")
            .args(["-o", "etimes=", "-p"])
            .arg(pid.to_string())
            .output()
            .expect("读取进程已运行时长");
        assert!(elapsed.status.success());
        let elapsed_sec: u64 = String::from_utf8(elapsed.stdout)
            .unwrap()
            .trim()
            .parse()
            .expect("进程已运行时长是秒数");
        let uptime_text = std::fs::read_to_string("/proc/uptime").unwrap();
        let uptime_sec: f64 = uptime_text
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .expect("系统运行时间是秒数");
        let inferred = ((uptime_sec * 1_000_000.0) as u64).saturating_sub(elapsed_sec * 1_000_000);
        let diff = current.created_at.abs_diff(inferred);
        assert!(
            diff <= 2_000_000,
            "创建时间 {} 与推算值 {inferred} 相差 {diff} 微秒",
            current.created_at
        );
    }

    #[test]
    fn 子线程本地删除集合不包含祖先兄弟与共用日志() {
        use crate::store::purge::{PurgeTicket, PurgeWork};
        let temp = Temp::new();
        let mut disk = temp.disk();
        for (id, parent, child) in [("a", "P", "C"), ("b", "P", "S"), ("c", "C", "C2")] {
            let mut r = run(id, parent, 1);
            r.review_thread_id = Some(child.into());
            r.review_short_id = Some(format!("short-{child}"));
            disk.write_json(&format!("runs/{id}.json"), &serde_json::to_vec(&r).unwrap())
                .unwrap();
        }
        let plan = disk
            .prepare_purge(&PurgeWork {
                thread: "C".into(),
                plan: Default::default(),
                index: None,
                ticket: PurgeTicket::default(),
                seeds: vec![],
            })
            .unwrap();
        assert_eq!(
            plan.threads,
            std::collections::BTreeSet::from(["C".into(), "C2".into()])
        );
        assert!(!plan.files.contains("runs/short-P.log"));
        assert!(!plan.files.contains("runs/b.json"));
        assert!(!plan.files.contains("runs/short-S.log"));
    }
}
