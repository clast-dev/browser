//! Other processes, for the tests that start a service: listing them and
//! stopping one. Windows has neither `ps` nor SIGTERM.
#![allow(dead_code)]

use std::process::{Child, Command};
use std::time::{Duration, Instant};

pub struct Process {
    pub pid: u32,
    pub ppid: u32,
    /// The program, on Unix with its arguments.
    pub command: String,
}

/// Every process now. Asking PowerShell takes a second or more, in which a
/// browser that sleeps after one second is gone.
#[cfg(windows)]
pub fn all() -> Vec<Process> {
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    // SAFETY: no pointers; the handle is this function's own.
    let snapshot =
        unsafe { OwnedHandle::from_raw_handle(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = Vec::new();
    // SAFETY: a snapshot, and an entry whose size is set.
    let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while more != 0 {
        let name = entry.szExeFile.split(|&c| c == 0).next().unwrap_or(&[]);
        found.push(Process {
            pid: entry.th32ProcessID,
            ppid: entry.th32ParentProcessID,
            command: String::from_utf16_lossy(name),
        });
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    assert!(!found.is_empty(), "no process snapshot");
    found
}

#[cfg(unix)]
pub fn all() -> Vec<Process> {
    let list = Command::new("ps")
        .args(["-A", "-ww", "-o", "pid=,ppid=,args="])
        .output()
        .unwrap();
    assert!(list.status.success(), "{list:?}");
    String::from_utf8_lossy(&list.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(' ')?;
            let (ppid, command) = rest.trim_start().split_once(' ')?;
            Some(Process {
                pid: pid.parse().ok()?,
                ppid: ppid.parse().ok()?,
                command: command.trim().to_owned(),
            })
        })
        .collect()
}

/// Each process with its arguments.
fn commands() -> Vec<(u32, String)> {
    if cfg!(unix) {
        return all().into_iter().map(|p| (p.pid, p.command)).collect();
    }
    let list = Command::new("powershell")
        .args(["-NoProfile", "-Command"])
        .arg("Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId) $($_.CommandLine)\" }")
        .output()
        .unwrap();
    assert!(list.status.success(), "{list:?}");
    String::from_utf8_lossy(&list.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, command) = line.split_once(' ')?;
            Some((pid.parse().ok()?, command.trim().to_owned()))
        })
        .collect()
}

/// The command of process `pid` with its arguments.
pub fn command(pid: u32) -> String {
    let found = commands().into_iter().find(|(p, _)| *p == pid);
    found.expect("the process runs").1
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
    let state = state.display();
    // Windows quotes a path with a space.
    let flags = [
        format!("--state-dir {state}"),
        format!("--state-dir \"{state}\""),
    ];
    for (pid, command) in commands() {
        if flags.iter().any(|flag| command.contains(flag)) {
            terminate(pid);
        }
    }
}
