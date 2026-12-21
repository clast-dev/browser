//! Other processes, for the tests that start a service: listing them and
//! stopping one. Windows has neither `ps` nor SIGTERM.
#![allow(dead_code)]

use std::process::{Child, Command};
use std::time::{Duration, Instant};

pub struct Process {
    pub pid: u32,
    pub ppid: u32,
    /// The command with its arguments.
    pub args: String,
}

pub fn all() -> Vec<Process> {
    let list = if cfg!(windows) {
        Command::new("powershell")
            .args(["-NoProfile", "-Command"])
            .arg("Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId) $($_.ParentProcessId) $($_.CommandLine)\" }")
            .output()
    } else {
        Command::new("ps")
            .args(["-A", "-ww", "-o", "pid=,ppid=,args="])
            .output()
    };
    let list = list.unwrap();
    assert!(list.status.success(), "{list:?}");
    String::from_utf8_lossy(&list.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(' ')?;
            let (ppid, args) = rest.trim_start().split_once(' ')?;
            Some(Process {
                pid: pid.parse().ok()?,
                ppid: ppid.parse().ok()?,
                args: args.trim().to_owned(),
            })
        })
        .collect()
}

/// SIGTERM, so a service stops its browser. On Windows it is killed, and the
/// browser ends with its pipe.
pub fn terminate(pid: u32) {
    let _ = if cfg!(windows) {
        taskkill(pid)
    } else {
        Command::new("kill").arg(pid.to_string()).status()
    };
}

pub fn kill(pid: u32) {
    let killed = if cfg!(windows) {
        taskkill(pid)
    } else {
        Command::new("kill").args(["-9", &pid.to_string()]).status()
    };
    assert!(killed.unwrap().success());
}

fn taskkill(pid: u32) -> std::io::Result<std::process::ExitStatus> {
    Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .status()
}

/// [`terminate`]s a child not reaped yet, and kills it if it is still there
/// after 10 s.
pub fn stop(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    terminate(child.id());
    let deadline = Instant::now() + Duration::from_secs(10);
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Stops every service with this state directory.
pub fn stop_services(state: &std::path::Path) {
    let flag = format!("--state-dir {}", state.display());
    for process in all() {
        if process.args.contains(&flag) {
            terminate(process.pid);
        }
    }
}
