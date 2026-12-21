//! The listening socket a service manager hands the daemon (#933). With
//! `clast-browser install-service`, launchd or systemd owns the socket: it
//! starts `clast-browser serve` on the first connection and keeps the socket
//! when the daemon exits, so the next connection starts it again. The
//! daemon serves that socket as is and never unlinks or rebinds it.
//!
//! - systemd (and any manager that speaks its protocol): `LISTEN_PID` is
//!   this process and `LISTEN_FDS` is 1, the socket is descriptor 3.
//! - launchd: the plist's `Sockets` entry named [`LAUNCHD_SOCKET`], taken
//!   with `launch_activate_socket`.
//!
//! Windows has neither: a named pipe cannot be handed to a process that starts
//! later, so there the service always listens itself.

use std::io;
#[cfg(unix)]
use std::os::fd::{FromRawFd as _, RawFd};
#[cfg(unix)]
use std::os::unix::net::UnixListener;

use clast_browser_os::local::Listener;

/// The socket a service manager handed over.
#[cfg(unix)]
pub(crate) type Inherited = UnixListener;
#[cfg(windows)]
pub(crate) type Inherited = Listener;

/// The `Sockets` key of the launchd plist `install-service` writes (the SDK
/// spells it too).
#[cfg(target_os = "macos")]
pub(crate) const LAUNCHD_SOCKET: &str = "Listener";

/// The socket this process was started with, if any.
///
/// # Safety
///
/// Call before the process starts a thread: it clears systemd's variables,
/// so the browser and other children never see them.
#[cfg(unix)]
pub(crate) unsafe fn take() -> io::Result<Option<Inherited>> {
    // SAFETY: the caller guarantees no other thread reads the environment.
    if let Some(fd) = unsafe { systemd()? } {
        return adopt(fd).map(Some);
    }
    #[cfg(target_os = "macos")]
    if let Some(fd) = launchd()? {
        return adopt(fd).map(Some);
    }
    Ok(None)
}

/// # Safety
///
/// None: it is unsafe for the signature it has on Unix.
#[cfg(windows)]
pub(crate) unsafe fn take() -> io::Result<Option<Inherited>> {
    Ok(None)
}

/// The listener to serve on an inherited socket, within the runtime.
#[cfg(unix)]
pub(crate) fn serve(inherited: Inherited) -> io::Result<Listener> {
    Listener::from_std(inherited)
}

#[cfg(windows)]
pub(crate) fn serve(inherited: Inherited) -> io::Result<Listener> {
    Ok(inherited)
}

/// sd_listen_fds(3): the first passed descriptor is 3.
#[cfg(unix)]
unsafe fn systemd() -> io::Result<Option<RawFd>> {
    let pid = std::env::var("LISTEN_PID").ok();
    let fds = std::env::var("LISTEN_FDS").ok();
    for var in ["LISTEN_PID", "LISTEN_FDS", "LISTEN_FDNAMES"] {
        // SAFETY: the caller guarantees no other thread reads the environment.
        unsafe { std::env::remove_var(var) };
    }
    let (Some(pid), Some(fds)) = (pid, fds) else {
        return Ok(None);
    };
    if pid.parse::<u32>().ok() != Some(std::process::id()) {
        return Ok(None);
    }
    match fds.parse::<u32>() {
        Ok(1) => Ok(Some(3)),
        _ => Err(io::Error::other(format!(
            "the service manager passed LISTEN_FDS={fds}; the service takes one socket"
        ))),
    }
}

#[cfg(target_os = "macos")]
fn launchd() -> io::Result<Option<RawFd>> {
    use std::ffi::{CString, c_char, c_int};
    unsafe extern "C" {
        /// <launch.h>; `fds` is allocated with malloc.
        fn launch_activate_socket(
            name: *const c_char,
            fds: *mut *mut c_int,
            cnt: *mut usize,
        ) -> c_int;
    }
    let name = CString::new(LAUNCHD_SOCKET).expect("no NUL");
    let (mut fds, mut cnt) = (std::ptr::null_mut(), 0usize);
    // SAFETY: valid out-pointers; launchd fills them only on success.
    let rc = unsafe { launch_activate_socket(name.as_ptr(), &mut fds, &mut cnt) };
    match rc {
        0 => {}
        // Not started by launchd, or by a plist with no such socket (the
        // on-demand start's own plist).
        libc::ESRCH | libc::ENOENT => return Ok(None),
        e => return Err(io::Error::from_raw_os_error(e)),
    }
    // SAFETY: launchd returned `cnt` descriptors at `fds`, which we free.
    let passed = unsafe { std::slice::from_raw_parts(fds, cnt) }.to_vec();
    unsafe { libc::free(fds.cast()) };
    let mut passed = passed.into_iter();
    let first = passed.next();
    for extra in passed {
        // SAFETY: passed to this process and used nowhere else.
        unsafe { libc::close(extra) };
    }
    first
        .map(Some)
        .ok_or_else(|| io::Error::other("launchd passed no socket"))
}

#[cfg(unix)]
fn adopt(fd: RawFd) -> io::Result<UnixListener> {
    // SAFETY: the manager passed this descriptor to this process alone.
    let listener = unsafe { UnixListener::from_raw_fd(fd) };
    // Inherited without close-on-exec; Chromium must not hold it.
    // SAFETY: fcntl on a descriptor this function owns.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // Fails unless it is a Unix socket.
    listener.local_addr()?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}
