//! Unix 诊断代运行：诊断程序自成进程组，收尾时结束整组。

use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use super::{DiagArgs, Outcome};

fn validate_nul(args: &DiagArgs) -> Result<(), String> {
    if args
        .command
        .iter()
        .any(|value| value.as_os_str().as_bytes().contains(&0))
    {
        return Err("程序路径或参数含空字符".into());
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
    Err("诊断进程退出状态不可识别".into())
}

fn kill_process_group_error(error: std::io::Error) -> Result<(), String> {
    // macOS 对已收到 SIGKILL、正在退出但尚未完全消失的进程组返回 EPERM；这不同于真正的权限不足。
    let already_fatal = cfg!(target_os = "macos") && error.raw_os_error() == Some(libc::EPERM);
    if error.raw_os_error() == Some(libc::ESRCH) || already_fatal {
        Ok(())
    } else {
        Err(format!("终止诊断进程组失败：{error}"))
    }
}

fn kill_process_group(pgid: libc::pid_t) -> Result<(), String> {
    if unsafe { libc::kill(-pgid, libc::SIGKILL) } == 0 {
        return Ok(());
    }
    kill_process_group_error(std::io::Error::last_os_error())
}

fn process_group_exists(pgid: libc::pid_t) -> Result<bool, std::io::Error> {
    if unsafe { libc::kill(-pgid, 0) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(error)
    }
}

fn reap_child(child: &mut Child, deadline: Instant) -> Result<(), String> {
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return Err("诊断主进程收尾超过 2 秒".into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(format!("读取诊断进程收尾失败：{error}")),
        }
    }
}

fn wait_group_empty(pgid: libc::pid_t, deadline: Instant) -> Result<(), String> {
    loop {
        match process_group_exists(pgid) {
            Ok(false) => return Ok(()),
            Ok(true) => {
                if Instant::now() >= deadline {
                    return Err("诊断进程组收尾超过 2 秒".into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(format!("查询诊断进程组收尾失败：{error}")),
        }
    }
}

fn finish_group(child: &mut Child, pgid: libc::pid_t, reaped: bool) -> Result<(), String> {
    kill_process_group(pgid)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    if !reaped {
        reap_child(child, deadline)?;
    }
    wait_group_empty(pgid, deadline)
}

pub(super) fn execute(args: &DiagArgs) -> Result<Outcome, String> {
    validate_nul(args)?;
    let program = args
        .command
        .first()
        .ok_or_else(|| "诊断命令不能为空".to_owned())?;
    let mut command = Command::new(program);
    command
        .args(&args.command[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .process_group(0);
    let mut child = command
        .spawn()
        .map_err(|error| format!("创建诊断进程失败：{error}"))?;
    let pgid = child.id() as libc::pid_t;
    let deadline = Instant::now() + Duration::from_millis(args.timeout_ms);
    let mut reaped = false;
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                reaped = true;
                break exit_outcome(status);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    break Ok(Outcome::Timeout);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => break Err(format!("等待诊断进程失败：{error}")),
        }
    };
    // 正常退出同样要结束后代；先确认进程组归零，再允许发布状态。
    finish_group(&mut child, pgid, reaped)?;
    result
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
                timeout_ms: 100,
                status_file: std::path::PathBuf::from("/tmp/status.json"),
                command: vec![program, arg],
            };
            assert_eq!(validate_nul(&args).unwrap_err(), "程序路径或参数含空字符");
        }
    }
}
