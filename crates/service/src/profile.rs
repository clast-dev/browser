//! The profile host: the one app whose windows share the person's persistent
//! browser profile. It registers with [`Op::AttachProfile`](clast_browser_protocol::Op)
//! and stays registered as long as its connection, whatever windows it has.
//! The service names the profile's WebKit data store and keeps the name in
//! the state directory, so it is the same after a restart. Ending a workspace
//! never touches it: workspace stores have random names of their own.

use std::io;
use std::path::Path;
use std::sync::Mutex;

/// The file in the state directory that names the profile store.
const STORE_FILE: &str = "profile-store";

/// Who is the profile host, by connection.
#[derive(Default)]
pub(crate) struct Profile {
    host: Mutex<Option<u64>>,
}

/// A registration; dropping it frees the role.
pub(crate) struct Registered<'a>(&'a Profile);

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        *self.0.host.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl Profile {
    /// Registers `conn` as the profile host, or `None` while another is.
    pub(crate) fn register(&self, conn: u64) -> Option<Registered<'_>> {
        let mut host = self.host.lock().unwrap_or_else(|e| e.into_inner());
        host.is_none().then(|| {
            *host = Some(conn);
            Registered(self)
        })
    }
}

/// The profile store's name: 32 hex digits, created on first use.
pub(crate) fn store(state_dir: &Path) -> io::Result<String> {
    let path = state_dir.join(STORE_FILE);
    if let Ok(text) = std::fs::read_to_string(&path) {
        let name = text.trim();
        if name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(name.to_owned());
        }
    }
    let name = crate::random_hex()[..32].to_owned();
    std::fs::create_dir_all(state_dir)?;
    std::fs::write(&path, format!("{name}\n"))?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_host_at_a_time_and_the_role_frees_on_drop() {
        let profile = Profile::default();
        let first = profile.register(1).expect("the first registers");
        assert!(profile.register(2).is_none());
        drop(first);
        assert!(profile.register(2).is_some());
    }

    #[test]
    fn the_store_name_is_kept_across_calls() {
        let dir = tempfile::tempdir().unwrap();
        let name = store(dir.path()).unwrap();
        assert_eq!(name.len(), 32);
        assert_eq!(store(dir.path()).unwrap(), name);
    }
}
