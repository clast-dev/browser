use std::ffi::c_void;
use std::ptr;

use clast_browser_import::{Browser, KeySource};
use objc2::{rc::Retained, runtime::AnyObject};
use objc2_foundation::{NSData, NSDictionary, NSString};

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecClass: &'static NSString;
    static kSecClassGenericPassword: &'static NSString;
    static kSecAttrService: &'static NSString;
    static kSecReturnData: &'static NSString;
    fn SecItemCopyMatching(query: *const c_void, result: *mut *mut NSData) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: &'static AnyObject;
}

pub(super) struct Keychain;

impl KeySource for Keychain {
    fn password(&self, browser: Browser) -> Result<Vec<u8>, String> {
        let service = NSString::from_str(browser.safe_storage_service());
        // SAFETY: Security exports these immutable query keys. The class is a
        // generic password and kSecReturnData requests just its NSData value.
        let query: Retained<NSDictionary<NSString, AnyObject>> = unsafe {
            NSDictionary::from_slices(
                &[kSecClass, kSecAttrService, kSecReturnData],
                &[kSecClassGenericPassword, &*service, kCFBooleanTrue],
            )
        };
        let mut data = ptr::null_mut();
        // SAFETY: NSDictionary bridges to CFDictionary. On success the Copy
        // function transfers ownership of the CFData, which bridges to NSData.
        let status = unsafe { SecItemCopyMatching(Retained::as_ptr(&query).cast(), &mut data) };
        match status {
            0 => unsafe { Retained::from_raw(data) }
                .map(|data| data.to_vec())
                .ok_or_else(|| "Keychain returned no password.".into()),
            -128 | -25293 | -25308 => Err("Keychain access was not granted.".into()),
            -25300 => Err("No Safe Storage entry was found in Keychain.".into()),
            _ => Err(format!("Keychain could not read the entry ({status}).")),
        }
    }
}
