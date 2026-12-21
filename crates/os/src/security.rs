//! Windows access lists: this user's own, and who else a directory lets in.

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle, FromRawHandle as _, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    GetNamedSecurityInfoW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce, GetTokenInformation,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const SYSTEM: &str = "S-1-5-18";
const ADMINISTRATORS: &str = "S-1-5-32-544";
/// Stand for whoever owns the file, not for an account.
const OWNER: [&str; 2] = ["S-1-3-0", "S-1-3-4"];
/// Sandboxed apps. Windows lets one in only where its user has access too.
const APP_PACKAGES: &str = "S-1-15-";
/// `ACCESS_ALLOWED_ACE_TYPE` and `ACCESS_DENIED_ACE_TYPE`.
const ALLOWED: u8 = 0;
const DENIED: u8 = 1;

pub(crate) fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

/// Memory Windows allocated for this process to free.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: each `Local` holds a pointer Windows documents as freed
        // with LocalFree, once.
        unsafe { LocalFree(self.0) };
    }
}

/// # Safety
///
/// `sid` points to a valid SID.
unsafe fn text_of(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: a valid SID and out-pointer.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _free = Local(text.cast());
    // SAFETY: on success `text` is a NUL-terminated string.
    let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
    // SAFETY: as above.
    let units = unsafe { std::slice::from_raw_parts(text, len) };
    Ok(String::from_utf16_lossy(units))
}

/// The user this process runs as.
fn user() -> io::Result<&'static str> {
    static USER: OnceLock<String> = OnceLock::new();
    if let Some(user) = USER.get() {
        return Ok(user);
    }
    let mut token = null_mut();
    // SAFETY: a pseudo handle and a valid out-pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call above opened it for this function alone.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // A SID has at most 68 bytes; `u64` aligns the struct before it.
    let mut buffer = [0u64; 16];
    let mut len = 0;
    // SAFETY: the buffer is writable for the length given.
    let read = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut len,
        )
    };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful call wrote a TOKEN_USER, whose SID is in `buffer`.
    let text = unsafe { text_of((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid) }?;
    Ok(USER.get_or_init(|| text))
}

/// The security of something only this user may open.
pub(crate) struct Only(Local);

impl Only {
    /// `rest` grants more, in the security descriptor definition language.
    fn new(flags: &str, rest: &str) -> io::Result<Self> {
        let user = user()?;
        // P: a parent directory's access list does not add to this one.
        let text = format!("O:{user}D:P(A;{flags};FA;;;{user}){rest}");
        let text = wide(text.as_ref());
        let mut descriptor = null_mut();
        // SAFETY: a NUL-terminated string and a valid out-pointer.
        let made = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        };
        if made == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(Local(descriptor)))
    }

    pub(crate) fn pipe() -> io::Result<Self> {
        Self::new("", "")
    }

    /// Borrows `self`: keep it until the attributes are used.
    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: 0,
        }
    }
}

/// Creates `dir` for this user, administrators and the system. What is
/// created in it gets the same access list.
pub(crate) fn create_dir(dir: &Path) -> io::Result<()> {
    let only = Only::new("OICI", "(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")?;
    let path = wide(std::path::absolute(dir)?.as_os_str());
    // SAFETY: a NUL-terminated path; `only` outlives the call.
    if unsafe { CreateDirectoryW(path.as_ptr(), &only.attributes()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn code(error: u32) -> io::Result<()> {
    match error {
        ERROR_SUCCESS => Ok(()),
        e => Err(io::Error::from_raw_os_error(e as i32)),
    }
}

/// An account other than this user, administrators and the system that owns
/// `path` or has access to it. `None` when there is none.
pub(crate) fn stranger(path: &Path) -> io::Result<Option<String>> {
    let name = wide(path.as_os_str());
    let (mut owner, mut list) = (null_mut(), null_mut::<ACL>());
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: a NUL-terminated path and valid out-pointers.
    code(unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut list,
            null_mut(),
            &mut descriptor,
        )
    })?;
    let _free = Local(descriptor);
    // SAFETY: a successful call set both, within `descriptor`.
    unsafe { stranger_in(owner, list) }
}

/// [`stranger`] for the file that is open, whatever its path names now.
pub(crate) fn stranger_to(file: &impl AsRawHandle) -> io::Result<Option<String>> {
    let (mut owner, mut list) = (null_mut(), null_mut::<ACL>());
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: an open handle and valid out-pointers.
    code(unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut list,
            null_mut(),
            &mut descriptor,
        )
    })?;
    let _free = Local(descriptor);
    // SAFETY: a successful call set both, within `descriptor`.
    unsafe { stranger_in(owner, list) }
}

/// # Safety
///
/// `owner` is a valid SID, and `list` null or a valid access list.
unsafe fn stranger_in(owner: PSID, list: *const ACL) -> io::Result<Option<String>> {
    let user = user()?;
    let trusted = |sid: &str| [user, SYSTEM, ADMINISTRATORS].contains(&sid);
    // SAFETY: the caller's promise.
    let owner = unsafe { text_of(owner) }?;
    if !trusted(&owner) {
        return Ok(Some(owner));
    }
    if list.is_null() {
        return Ok(Some("no access list".into()));
    }
    // SAFETY: a valid access list.
    for i in 0..u32::from(unsafe { (*list).AceCount }) {
        let mut entry = null_mut();
        // SAFETY: `i` is within the list.
        if unsafe { GetAce(list, i, &mut entry) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: every entry starts with this header.
        match unsafe { (*entry.cast::<ACE_HEADER>()).AceType } {
            DENIED => continue,
            ALLOWED => {}
            kind => return Ok(Some(format!("access entry of type {kind}"))),
        }
        let entry = entry.cast::<ACCESS_ALLOWED_ACE>();
        // SAFETY: an entry of this type holds its SID from `SidStart` on.
        let sid = unsafe { text_of((&raw mut (*entry).SidStart).cast()) }?;
        if !trusted(&sid) && !OWNER.contains(&sid.as_str()) && !sid.starts_with(APP_PACKAGES) {
            return Ok(Some(sid));
        }
    }
    Ok(None)
}

/// Whether this user made the pipe `handle` is a connection to. No other
/// account but an administrator can set this user as its owner.
pub(crate) fn is_own_pipe(handle: &impl AsRawHandle) -> io::Result<bool> {
    let mut owner = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: an open handle and valid out-pointers.
    code(unsafe {
        GetSecurityInfo(
            handle.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    })?;
    let _free = Local(descriptor);
    // SAFETY: a successful call set `owner`, within `descriptor`.
    Ok(unsafe { text_of(owner) }? == user()?)
}
