//! Processes: starting one that outlives this one, and whether one runs.

#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::process::{Child, Command};

/// For a log: how [`spawn_detached`] starts a process, and what still ends
/// the process with its caller.
#[cfg(unix)]
pub const DETACHED: [&str; 2] = ["with setsid", "the caller's cgroup"];
#[cfg(windows)]
pub const DETACHED: [&str; 2] = ["detached", "a job of the caller that keeps its processes"];

/// Call before `spawn` on a command with a `pre_exec`, which makes it fork.
///
/// On macOS the C library runs code of its own in the new process before
/// anything else. If another thread is using libnotify for the first time at
/// that moment, this code finds it half set up and ends the process with
/// signal 9, while `spawn` still answers `Ok`. This sets libnotify up, or
/// waits for the thread that does.
#[cfg(unix)]
pub fn ready_to_fork() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            safe fn notify_is_valid_token(token: libc::c_int) -> bool;
        }
        notify_is_valid_token(0);
    }
}

/// Starts `command` in its own session, so it leaves the caller's terminal
/// and process group.
#[cfg(unix)]
pub fn spawn_detached(command: &mut Command) -> io::Result<Child> {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    ready_to_fork();
    command.spawn()
}

/// Whether process `pid` exists, also one this user may not signal.
#[cfg(unix)]
pub fn exists(pid: u32) -> bool {
    // A larger number would become negative, which names a process group.
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that `pid` exists; nothing is sent.
    let signalled = unsafe { libc::kill(pid, 0) } == 0;
    signalled || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(windows)]
pub use windows::{exists, give, spawn_detached, spawn_with};

#[cfg(windows)]
mod windows {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::{AsRawHandle, BorrowedHandle};
    use std::os::windows::process::CommandExt as _;
    use std::process::{Child, Command};
    use std::sync::Mutex;

    use windows_sys::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ACCESS_DENIED, HANDLE,
        HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS,
        GetCurrentProcess, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    fn inherit(handle: HANDLE, on: bool) -> io::Result<()> {
        let flags = if on { HANDLE_FLAG_INHERIT } else { 0 };
        // SAFETY: a wrong handle only makes the call fail.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flags) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Starts `command` with no console, in its own process group, and out
    /// of the caller's job where the job lets it go: a harness may end every
    /// process of its job with the agent.
    pub fn spawn_detached(command: &mut Command) -> io::Result<Child> {
        // A process gets every inheritable handle of this one. An agent
        // reads this process's output to its end, which would not come while
        // the started one holds it too.
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: a constant; there may be no such handle.
            let _ = inherit(unsafe { GetStdHandle(id) }, false);
        }
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        match command
            .creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
        {
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
                command.creation_flags(flags).spawn()
            }
            started => started,
        }
    }

    /// Starts `command` with `handles`, under the numbers they have here, and
    /// without the console window a console program would open.
    pub fn spawn_with(command: &mut Command, handles: &[BorrowedHandle]) -> io::Result<Child> {
        // Two at once would each get the other's handles too.
        static ONE: Mutex<()> = Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let started = handles
            .iter()
            .try_for_each(|h| inherit(h.as_raw_handle(), true))
            .and_then(|()| command.creation_flags(CREATE_NO_WINDOW).spawn());
        for handle in handles {
            let _ = inherit(handle.as_raw_handle(), false);
        }
        started
    }

    /// Has `child` keep `file` open until it is gone. Unlike a handle it
    /// inherits, no process started at the same moment gets it too.
    pub fn give(child: &Child, file: &File) -> io::Result<()> {
        let mut given: HANDLE = std::ptr::null_mut();
        // SAFETY: both handles are open, and `given` is a number for the
        // child only.
        let done = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                file.as_raw_handle(),
                child.as_raw_handle(),
                &mut given,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Whether process `pid` runs, also one this user may not open.
    pub fn exists(pid: u32) -> bool {
        // SAFETY: no pointers.
        let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if process.is_null() {
            return io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
        }
        // An ended process stays known while anyone has it open.
        // SAFETY: the handle opened above, closed once.
        unsafe {
            let ended = WaitForSingleObject(process, 0) == WAIT_OBJECT_0;
            CloseHandle(process);
            !ended
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn this_process_exists_and_an_ended_one_does_not() {
        assert!(super::exists(std::process::id()));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        let pid = child.id();
        drop(child);
        assert!(!super::exists(pid));
        assert!(!super::exists(u32::MAX));
    }
}
