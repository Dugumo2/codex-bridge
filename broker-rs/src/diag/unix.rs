//! Unix 诊断代运行：诊断程序自成进程组，收尾时结束整组。

use crate::i18n::{tr, trf};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::{DiagArgs, Outcome};

fn validate_nul(args: &DiagArgs) -> Result<(), String> {
    if args
        .command
        .iter()
        .any(|value| value.as_os_str().as_bytes().contains(&0))
    {
        return Err(tr(
            "程序路径或参数含空字符",
            "The program path or arguments contain null characters",
        )
        .into());
    }
    Ok(())
}

fn exit_outcome(status: ExitStatus) -> Result<Outcome, String> {
    if let Some(code) = status.code() {
        return Ok(Outcome::Exited {
            exit_code: code as u32,
        });
    }
    if let Some(signal) = status.signal() {
        return Ok(Outcome::Exited {
            exit_code: 128 + signal as u32,
        });
    }
    Err(tr(
        "诊断进程退出状态不可识别",
        "The diagnostic process's exit status is not recognizable",
    )
    .into())
}

fn kill_process_group_error(error: std::io::Error) -> Result<(), String> {
    // macOS 对已收到 SIGKILL、正在退出但尚未完全消失的进程组返回 EPERM；这不同于真正的权限不足。
    let already_fatal = cfg!(target_os = "macos") && error.raw_os_error() == Some(libc::EPERM);
    if error.raw_os_error() == Some(libc::ESRCH) || already_fatal {
        Ok(())
    } else {
        Err(trf!(
            "终止诊断进程组失败：{error}",
            "Ending the diagnostic process group failed: {error}"
        ))
    }
}

fn kill_process_group(pgid: libc::pid_t) -> Result<(), String> {
    if unsafe { libc::kill(-pgid, libc::SIGKILL) } == 0 {
        return Ok(());
    }
    kill_process_group_error(std::io::Error::last_os_error())
}

static TERMINATE: AtomicBool = AtomicBool::new(false);

extern "C" fn request_terminate(_signal: libc::c_int) {
    TERMINATE.store(true, Ordering::SeqCst);
}

/// 调用方取消时先发 SIGTERM（终端中断与挂断同理）：默认动作会让本进程来不及结束诊断进程组，
/// 改为只记下请求，由等待循环照常结束整组后退出。
fn install_terminate_handlers() -> Result<(), String> {
    let handler = request_terminate as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        if unsafe { libc::signal(signal, handler) } == libc::SIG_ERR {
            return Err(trf!(
                "登记终止信号失败：{}",
                "Registering termination signals failed: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

fn process_group_exists(pgid: libc::pid_t) -> Result<bool, std::io::Error> {
    if unsafe { libc::kill(-pgid, 0) } == 0 {
        return Ok(true);
    }
    group_query_error(std::io::Error::last_os_error())
}

/// 查询进程组失败时的含义：ESRCH 表示组已消失。macOS 对正在退出、尚未完全消失的进程组
/// 同样返回 EPERM（见 [`kill_process_group_error`]），此时组仍算存在，由调用方在期限内继续等待。
fn group_query_error(error: std::io::Error) -> Result<bool, std::io::Error> {
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) if cfg!(target_os = "macos") => Ok(true),
        _ => Err(error),
    }
}

fn reap_child(child: &mut Child, deadline: Instant) -> Result<ExitStatus, String> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return Err(tr(
                        "诊断主进程收尾超过 2 秒",
                        "The main diagnostic process took more than 2 seconds to finish",
                    )
                    .into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                return Err(trf!(
                    "读取诊断进程收尾失败：{error}",
                    "Reading how the diagnostic process finished failed: {error}"
                ))
            }
        }
    }
}

fn wait_group_empty(pgid: libc::pid_t, deadline: Instant) -> Result<(), String> {
    loop {
        match process_group_exists(pgid) {
            Ok(false) => return Ok(()),
            Ok(true) => {
                if Instant::now() >= deadline {
                    return Err(tr(
                        "诊断进程组收尾超过 2 秒",
                        "The diagnostic process group took more than 2 seconds to finish",
                    )
                    .into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                return Err(trf!(
                    "查询诊断进程组收尾失败：{error}",
                    "Querying how the diagnostic process group finished failed: {error}"
                ))
            }
        }
    }
}

/// 首领尚未回收时组号仍归本组：先结束整组，再回收首领，最后等组内其余进程消失。
/// 回收之后只做存在性查询，不再发送任何结束信号，不会误伤复用该组号的进程组。
fn finish_group(child: &mut Child, pgid: libc::pid_t) -> Result<ExitStatus, String> {
    kill_process_group(pgid)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = reap_child(child, deadline)?;
    wait_group_empty(pgid, deadline)?;
    Ok(status)
}

enum Ended {
    Exited,
    Timeout,
    Terminated,
    Failed(String),
}

pub(super) fn execute(args: &DiagArgs) -> Result<Outcome, String> {
    validate_nul(args)?;
    let program = args.command.first().ok_or_else(|| {
        tr(
            "诊断命令不能为空",
            "The diagnostic command must not be empty",
        )
        .to_owned()
    })?;
    install_terminate_handlers()?;
    let mut command = Command::new(program);
    command
        .args(&args.command[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .process_group(0);
    let mut child = command.spawn().map_err(|error| {
        trf!(
            "创建诊断进程失败：{error}",
            "Creating the diagnostic process failed: {error}"
        )
    })?;
    let pgid = child.id() as libc::pid_t;
    let deadline = Instant::now() + Duration::from_millis(args.timeout_ms);
    let ended = loop {
        if TERMINATE.load(Ordering::SeqCst) {
            break Ended::Terminated;
        }
        match crate::job::leader_exited(pgid) {
            Ok(true) => break Ended::Exited,
            Ok(false) => {
                if Instant::now() >= deadline {
                    break Ended::Timeout;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                break Ended::Failed(trf!(
                    "等待诊断进程失败：{error}",
                    "Waiting for the diagnostic process failed: {error}"
                ))
            }
        }
    };
    // 正常退出同样要结束后代；先确认进程组归零，再允许发布状态。
    let status = finish_group(&mut child, pgid)?;
    match ended {
        Ended::Exited => exit_outcome(status),
        Ended::Timeout => Ok(Outcome::Timeout),
        Ended::Terminated => Err(tr("调用方已终止诊断", "The caller ended the diagnosis").into()),
        Ended::Failed(reason) => Err(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn 信号退出按_shell_惯例折合退出码() {
        for (signal, code) in [(libc::SIGTERM, 143), (libc::SIGKILL, 137)] {
            let status = ExitStatus::from_raw(signal & 0x7f);
            assert_eq!(
                exit_outcome(status).unwrap(),
                Outcome::Exited { exit_code: code }
            );
        }
    }

    #[test]
    fn 进程组已消失或已在收尾时不算结束失败() {
        assert!(kill_process_group_error(std::io::Error::from_raw_os_error(libc::ESRCH)).is_ok());
        let eperm = kill_process_group_error(std::io::Error::from_raw_os_error(libc::EPERM));
        if cfg!(target_os = "macos") {
            assert!(eperm.is_ok(), "macOS 对已收到 SIGKILL 的进程组返回 EPERM");
        } else {
            assert!(eperm.is_err(), "其他 Unix 的 EPERM 必须保留为权限错误");
        }
    }

    #[test]
    fn 查询正在收尾的进程组不算失败() {
        let gone = group_query_error(std::io::Error::from_raw_os_error(libc::ESRCH));
        assert!(!gone.unwrap(), "ESRCH 表示进程组已消失");
        let eperm = group_query_error(std::io::Error::from_raw_os_error(libc::EPERM));
        if cfg!(target_os = "macos") {
            assert!(
                eperm.unwrap(),
                "macOS 对正在退出的进程组返回 EPERM，应继续等待"
            );
        } else {
            assert!(eperm.is_err(), "其他 Unix 的 EPERM 必须保留为权限错误");
        }
        let other = group_query_error(std::io::Error::from_raw_os_error(libc::EINVAL));
        assert!(other.is_err(), "其他错误照常报告");
    }

    #[test]
    fn 程序与参数中的空字符都被拒绝() {
        for in_program in [false, true] {
            let program = if in_program {
                std::ffi::OsString::from_vec(vec![b'/', b't', b'm', b'p', 0])
            } else {
                std::ffi::OsString::from("/bin/sh")
            };
            let arg = if in_program {
                std::ffi::OsString::from("有效参数")
            } else {
                std::ffi::OsString::from_vec(vec![b'a', 0, b'b'])
            };
            let args = DiagArgs {
                language: crate::i18n::Language::Zh,
                timeout_ms: 100,
                status_file: std::path::PathBuf::from("/tmp/status.json"),
                command: vec![program, arg],
            };
            assert_eq!(validate_nul(&args).unwrap_err(), "程序路径或参数含空字符");
        }
    }
}
