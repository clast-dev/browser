//! Saved logins in the login Keychain (#102): internet-password items the
//! shell creates. Their security domain names the store; it is part of an
//! internet password's unique key, so the store lists and changes only its
//! own items and never collides with Safari's or another app's.

use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use block2::RcBlock;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2_foundation::{NSArray, NSData, NSDate, NSDictionary, NSError, NSNumber, NSString};
use tokio::sync::oneshot;

use clast_browser_view::SavedLogins;

use crate::logins::{FillOffer, Imported, Login, Site, import_replaces};

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecClass: &'static NSString;
    static kSecClassInternetPassword: &'static NSString;
    static kSecAttrServer: &'static NSString;
    static kSecAttrProtocol: &'static NSString;
    static kSecAttrProtocolHTTP: &'static NSString;
    static kSecAttrProtocolHTTPS: &'static NSString;
    static kSecAttrPort: &'static NSString;
    static kSecAttrAccount: &'static NSString;
    static kSecAttrDescription: &'static NSString;
    static kSecAttrSecurityDomain: &'static NSString;
    static kSecAttrLabel: &'static NSString;
    static kSecAttrModificationDate: &'static NSString;
    static kSecValueData: &'static NSString;
    static kSecReturnAttributes: &'static NSString;
    static kSecReturnData: &'static NSString;
    static kSecMatchLimit: &'static NSString;
    static kSecMatchLimitAll: &'static NSString;
    // Declared as in `import_keychain`; the result is cast to its real type.
    fn SecItemCopyMatching(query: *const c_void, result: *mut *mut NSData) -> i32;
    fn SecItemAdd(attributes: *const c_void, result: *mut *mut AnyObject) -> i32;
    fn SecItemUpdate(query: *const c_void, attributes: *const c_void) -> i32;
    fn SecItemDelete(query: *const c_void) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: &'static AnyObject;
}

#[link(name = "LocalAuthentication", kind = "framework")]
unsafe extern "C" {}

const NOT_FOUND: i32 = -25300;
const DUPLICATE: i32 = -25299;

type Query = Retained<NSDictionary<NSString, AnyObject>>;

fn query(pairs: &[(&NSString, &AnyObject)]) -> Query {
    let (keys, values): (Vec<_>, Vec<_>) = pairs.iter().copied().unzip();
    NSDictionary::from_slices(&keys, &values)
}

fn failure(status: i32) -> String {
    match status {
        -128 | -25293 | -25308 => "Keychain access was not granted.".into(),
        DUPLICATE => "A login for this site and username already exists.".into(),
        NOT_FOUND => "The login is no longer in Keychain.".into(),
        _ => format!("Keychain refused the change ({status})."),
    }
}

fn checked(status: i32) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(failure(status))
    }
}

/// The login store: the Keychain's internet passwords in one security
/// domain.
#[derive(Clone)]
pub struct LoginStore {
    // A String, not an NSString, so an import can run off the main thread.
    domain: String,
    description: &'static str,
}

/// What Keychain Access shows as each item's kind.
const DESCRIPTION: &str = "Clast Browser saved login";
const NEVER_DESCRIPTION: &str = "Clast Browser: never save a password";

impl LoginStore {
    /// The shell's own logins.
    pub fn shell() -> LoginStore {
        LoginStore::marked("clast-browser")
    }

    /// A store in another security domain, so native checks never touch the
    /// person's logins.
    #[doc(hidden)]
    pub fn marked(domain: &str) -> LoginStore {
        LoginStore {
            domain: domain.to_owned(),
            description: DESCRIPTION,
        }
    }

    /// The sites the person chose never to save a password for (#149):
    /// password-less items in a security domain of their own, as Safari
    /// keeps its never-saved sites, so they never list as logins.
    fn never(&self) -> LoginStore {
        LoginStore {
            domain: format!("{} never", self.domain),
            description: NEVER_DESCRIPTION,
        }
    }

    /// Every site the app never offers to save a password for.
    pub fn never_sites(&self) -> Result<Vec<Site>, String> {
        let mut sites: Vec<_> = self
            .never()
            .list()?
            .into_iter()
            .map(|login| login.site)
            .collect();
        sites.dedup();
        Ok(sites)
    }

    /// Whether the person chose never to save a password on `site`.
    pub fn never_saves(&self, site: &Site) -> Result<bool, String> {
        let query = self.never().item(&never_item(site), &[]);
        // SAFETY: NSDictionary bridges to CFDictionary. With no result
        // asked for, the lookup reads no item data, so it never prompts.
        let status =
            unsafe { SecItemCopyMatching(Retained::as_ptr(&query).cast(), ptr::null_mut()) };
        if status == NOT_FOUND {
            return Ok(false);
        }
        checked(status).map(|()| true)
    }

    /// Never offer to save a password on `site` again.
    pub fn never_save(&self, site: &Site) -> Result<(), String> {
        self.never().save(&never_item(site), "")
    }

    /// Offer to save passwords on `site` again.
    pub fn allow_saving(&self, site: &Site) -> Result<(), String> {
        self.never().delete(&never_item(site))
    }

    /// The query that names `login`'s item.
    fn item(&self, login: &Login, extra: &[(&NSString, &AnyObject)]) -> Query {
        let domain = NSString::from_str(&self.domain);
        let server = NSString::from_str(&login.site.host);
        let port = NSNumber::new_u16(login.site.port);
        let account = NSString::from_str(&login.username);
        // SAFETY: Security exports these immutable keys and values.
        let mut pairs: Vec<(&NSString, &AnyObject)> = unsafe {
            vec![
                (kSecClass, kSecClassInternetPassword.as_ref()),
                (kSecAttrSecurityDomain, domain.as_ref()),
                (kSecAttrServer, server.as_ref()),
                (
                    kSecAttrProtocol,
                    if login.site.secure {
                        kSecAttrProtocolHTTPS
                    } else {
                        kSecAttrProtocolHTTP
                    }
                    .as_ref(),
                ),
                (kSecAttrPort, port.as_ref()),
                (kSecAttrAccount, account.as_ref()),
            ]
        };
        pairs.extend_from_slice(extra);
        query(&pairs)
    }

    /// Every login, by site then username. Reads no password.
    pub fn list(&self) -> Result<Vec<Login>, String> {
        let domain = NSString::from_str(&self.domain);
        // SAFETY: as in `item`; kSecMatchLimitAll with kSecReturnAttributes
        // asks for an array of attribute dictionaries and no data.
        let query = unsafe {
            query(&[
                (kSecClass, kSecClassInternetPassword.as_ref()),
                (kSecAttrSecurityDomain, domain.as_ref()),
                (kSecMatchLimit, kSecMatchLimitAll.as_ref()),
                (kSecReturnAttributes, kCFBooleanTrue),
            ])
        };
        let mut found = ptr::null_mut();
        // SAFETY: NSDictionary bridges to CFDictionary. On success the Copy
        // function transfers ownership of a CFArray, which bridges to NSArray.
        let status = unsafe { SecItemCopyMatching(Retained::as_ptr(&query).cast(), &mut found) };
        if status == NOT_FOUND {
            return Ok(Vec::new());
        }
        checked(status)?;
        // SAFETY: the result of kSecMatchLimitAll with attributes is an
        // array of dictionaries keyed by attribute name.
        let items: Retained<NSArray<NSDictionary<NSString, AnyObject>>> =
            unsafe { Retained::from_raw(found.cast()) }.ok_or("Keychain returned no logins.")?;
        let mut logins: Vec<_> = items.iter().filter_map(|item| login(&item)).collect();
        logins.sort();
        logins.dedup();
        Ok(logins)
    }

    /// Saves `login`, replacing the password of an existing one.
    pub fn save(&self, login: &Login, password: &str) -> Result<(), String> {
        let _write = write_lock();
        let status = self.add(login, password);
        if status == DUPLICATE {
            return self.update(login, &login.username, Some(password));
        }
        checked(status)
    }

    /// Adds `login`'s item; the Keychain status.
    fn add(&self, login: &Login, password: &str) -> i32 {
        let data = NSData::with_bytes(password.as_bytes());
        let label = NSString::from_str(&login.site.to_string());
        let description = NSString::from_str(self.description);
        // SAFETY: Security exports these keys.
        let extra = unsafe {
            [
                (kSecValueData, data.as_ref()),
                (kSecAttrLabel, label.as_ref()),
                (kSecAttrDescription, description.as_ref()),
            ]
        };
        let attributes = self.item(login, &extra);
        // SAFETY: NSDictionary bridges to CFDictionary; no result is asked for.
        unsafe { SecItemAdd(Retained::as_ptr(&attributes).cast(), ptr::null_mut()) }
    }

    /// The password of `login`. Settings has macOS confirm the person first.
    pub fn password(&self, login: &Login) -> Result<String, String> {
        self.saved(login)?.ok_or_else(|| failure(NOT_FOUND))
    }

    /// The password of `login`, or `None` when no such login is saved. The
    /// app reads it to tell a new sign-in from one it already holds.
    pub fn saved(&self, login: &Login) -> Result<Option<String>, String> {
        // SAFETY: as in `item`; kSecReturnData asks for the item's NSData.
        let extra = unsafe { [(kSecReturnData, kCFBooleanTrue)] };
        let query = self.item(login, &extra);
        let mut data = ptr::null_mut();
        // SAFETY: on success the Copy function transfers ownership of the
        // CFData, which bridges to NSData.
        let status = unsafe { SecItemCopyMatching(Retained::as_ptr(&query).cast(), &mut data) };
        if status == NOT_FOUND {
            return Ok(None);
        }
        checked(status)?;
        // SAFETY: a successful status leaves an owned NSData in `data`.
        let data: Retained<NSData> =
            unsafe { Retained::from_raw(data.cast()) }.ok_or("Keychain returned no password.")?;
        String::from_utf8(data.to_vec())
            .map(Some)
            .map_err(|_| "The saved password is not text.".into())
    }

    /// Renames `login`'s username and, when given, replaces its password.
    pub fn change(
        &self,
        login: &Login,
        username: &str,
        password: Option<&str>,
    ) -> Result<(), String> {
        let _write = write_lock();
        self.update(login, username, password)
    }

    fn update(&self, login: &Login, username: &str, password: Option<&str>) -> Result<(), String> {
        let account = NSString::from_str(username);
        let data = password.map(|password| NSData::with_bytes(password.as_bytes()));
        // SAFETY: Security exports these keys.
        let mut pairs: Vec<(&NSString, &AnyObject)> =
            unsafe { vec![(kSecAttrAccount, account.as_ref())] };
        if let Some(data) = &data {
            // SAFETY: as above.
            pairs.push(unsafe { (kSecValueData, data.as_ref()) });
        }
        let changes = query(&pairs);
        let query = self.item(login, &[]);
        // SAFETY: both dictionaries bridge to CFDictionary.
        checked(unsafe {
            SecItemUpdate(
                Retained::as_ptr(&query).cast(),
                Retained::as_ptr(&changes).cast(),
            )
        })
    }

    pub fn delete(&self, login: &Login) -> Result<(), String> {
        let _write = write_lock();
        let query = self.item(login, &[]);
        // SAFETY: NSDictionary bridges to CFDictionary.
        checked(unsafe { SecItemDelete(Retained::as_ptr(&query).cast()) })
    }

    /// When `login`'s item last changed: `None` when no such login is
    /// saved, `Some(None)` for an item without that date. Reads no password.
    fn modified(&self, login: &Login) -> Result<Option<Option<SystemTime>>, String> {
        // SAFETY: as in `item`; kSecReturnAttributes asks for one attribute
        // dictionary and no data.
        let extra = unsafe { [(kSecReturnAttributes, kCFBooleanTrue)] };
        let query = self.item(login, &extra);
        let mut found = ptr::null_mut();
        // SAFETY: on success the Copy function transfers ownership of a
        // CFDictionary, which bridges to NSDictionary.
        let status = unsafe { SecItemCopyMatching(Retained::as_ptr(&query).cast(), &mut found) };
        if status == NOT_FOUND {
            return Ok(None);
        }
        checked(status)?;
        // SAFETY: a single match with attributes is a dictionary keyed by
        // attribute name; the modification date is a CFDate (NSDate).
        let item: Retained<NSDictionary<NSString, AnyObject>> =
            unsafe { Retained::from_raw(found.cast()) }.ok_or("Keychain returned no login.")?;
        let date = unsafe { item.objectForKey(kSecAttrModificationDate) }
            .and_then(|value| value.downcast::<NSDate>().ok())
            .map(|date| {
                let secs = date.timeIntervalSince1970();
                let offset = Duration::from_secs_f64(secs.abs());
                if secs >= 0. {
                    UNIX_EPOCH + offset
                } else {
                    UNIX_EPOCH - offset
                }
            });
        Ok(Some(date))
    }

    /// Writes an import's logins (#103). A login not saved yet is added; a
    /// saved one is replaced only when the source changed its password
    /// after the item last changed, so an edit made here survives. Each
    /// check and write holds the write lock, so a save or edit in Settings
    /// cannot land between them. A login Keychain refuses is counted, and
    /// the rest still import.
    pub fn import(&self, logins: &[Imported]) -> ImportCount {
        let mut count = ImportCount::default();
        for item in logins {
            let _write = write_lock();
            let written = match self.modified(&item.login) {
                Ok(None) => match self.add(&item.login, &item.password) {
                    0 => Ok(true),
                    // Saved by another app since the check: keep it.
                    DUPLICATE => Ok(false),
                    status => Err(failure(status)),
                },
                Ok(Some(saved)) if import_replaces(item.modified, saved) => self
                    .update(&item.login, &item.login.username, Some(&item.password))
                    .map(|()| true),
                Ok(Some(_)) => Ok(false),
                Err(error) => Err(error),
            };
            match written {
                Ok(true) => count.imported += 1,
                Ok(false) => count.kept += 1,
                Err(_) => count.refused += 1,
            }
        }
        count
    }
}

/// Serializes the store's writes within the app.
fn write_lock() -> std::sync::MutexGuard<'static, ()> {
    static WRITES: Mutex<()> = Mutex::new(());
    WRITES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// How many logins an import wrote, how many saved ones it kept, and how
/// many Keychain refused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImportCount {
    pub imported: usize,
    pub kept: usize,
    pub refused: usize,
}

/// A never-saved site's item: the site with no username.
fn never_item(site: &Site) -> Login {
    Login {
        site: site.clone(),
        username: String::new(),
    }
}

/// The login an attribute dictionary describes; `None` for an item that is
/// not an HTTP or HTTPS login.
fn login(item: &NSDictionary<NSString, AnyObject>) -> Option<Login> {
    // SAFETY: Security exports these keys; the values are the types its
    // documentation gives for each attribute.
    unsafe {
        let text = |key: &NSString| {
            item.objectForKey(key)
                .and_then(|value| value.downcast::<NSString>().ok())
                .map(|value| value.to_string())
        };
        let protocol = text(kSecAttrProtocol)?;
        let secure = if protocol == kSecAttrProtocolHTTPS.to_string() {
            true
        } else if protocol == kSecAttrProtocolHTTP.to_string() {
            false
        } else {
            return None;
        };
        let port = item
            .objectForKey(kSecAttrPort)
            .and_then(|value| value.downcast::<NSNumber>().ok())
            .map(|port| port.unsignedShortValue())
            .filter(|&port| port != 0)
            .unwrap_or(if secure { 443 } else { 80 });
        Some(Login {
            site: Site {
                host: text(kSecAttrServer)?,
                secure,
                port,
            },
            username: text(kSecAttrAccount).unwrap_or_default(),
        })
    }
}

/// The store agents' fills read: the shell's own, until a native check picks
/// another (by its security domain).
static FILLED_FROM: Mutex<Option<String>> = Mutex::new(None);

pub(super) fn fill_from(store: &LoginStore) {
    *FILLED_FROM.lock().unwrap_or_else(|e| e.into_inner()) = Some(store.domain.to_string());
}

/// The logins an agent may fill into the profile's pages, which the engine
/// reads from the Keychain only at the moment it fills one.
pub(super) struct FillableLogins;

impl FillableLogins {
    fn store() -> LoginStore {
        let domain = FILLED_FROM.lock().unwrap_or_else(|e| e.into_inner());
        domain
            .as_deref()
            .map_or_else(LoginStore::shell, LoginStore::marked)
    }
}

impl SavedLogins for FillableLogins {
    fn usernames(&self, origin: &str) -> Vec<String> {
        // An unreadable Keychain offers nothing.
        let saved = Self::store().list().unwrap_or_default();
        FillOffer::new(origin, &saved).map_or_else(Vec::new, |offer| offer.usernames)
    }

    fn site(&self, origin: &str) -> String {
        let host = Site::parse(origin).map_or_else(|| origin.to_owned(), |site| site.host);
        let is_address = host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[');
        match psl::domain_str(&host) {
            Some(site) if !is_address => site.to_owned(),
            _ => host,
        }
    }

    fn password(&self, origin: &str, username: &str) -> Option<String> {
        let login = Login {
            site: Site::parse(origin)?,
            username: username.to_owned(),
        };
        Self::store().saved(&login).ok().flatten()
    }
}

/// Asks macOS to confirm the person, with Touch ID or the login password,
/// before a password shows. Answers `false` when they cancel or the Mac
/// cannot ask.
pub type Authenticate = Arc<dyn Fn(&str) -> oneshot::Receiver<bool> + Send + Sync>;

pub fn system_authenticate() -> Authenticate {
    Arc::new(|reason| {
        let (tx, rx) = oneshot::channel();
        let Some(class) = AnyClass::get(c"LAContext") else {
            let _ = tx.send(false);
            return rx;
        };
        // SAFETY: LAContext is an NSObject subclass with a plain `new`.
        let context: Retained<AnyObject> = unsafe { msg_send![class, new] };
        let tx = Mutex::new(Some(tx));
        let keep = context.clone();
        let reply = RcBlock::new(move |ok: Bool, _: *mut NSError| {
            let _ = &keep;
            if let Some(tx) = tx.lock().ok().and_then(|mut tx| tx.take()) {
                let _ = tx.send(ok.as_bool());
            }
        });
        let reason = NSString::from_str(reason);
        // LAPolicyDeviceOwnerAuthentication: biometrics or the password.
        let policy: isize = 2;
        // SAFETY: evaluatePolicy:localizedReason:reply: takes an LAPolicy
        // (NSInteger), a non-empty NSString and a (BOOL, NSError *) block it
        // calls once on a private queue.
        unsafe {
            let _: () = msg_send![
                &context,
                evaluatePolicy: policy,
                localizedReason: &*reason,
                reply: &*reply
            ];
        }
        rx
    })
}
