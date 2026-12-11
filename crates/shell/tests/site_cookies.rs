//! #161: a site sign-in exports only the asked site's cookies from a real
//! WebKit store, as they are. WebKit needs the process's main thread but no
//! window, hence `harness = false`.

#[cfg(target_os = "macos")]
mod macos {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use clast_browser_sdk::CookieSameSite;
    use clast_browser_view::{AppKitHost, SameSite, StoreCookie, StoreId, write_cookies};
    use objc2::MainThreadMarker;
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use objc2_foundation::{NSDate, NSRunLoop, NSString, NSUUID};
    use objc2_web_kit::WKWebsiteDataStore;
    use tokio::runtime::Runtime;

    fn cookie(name: &str, domain: &str, expires: Option<SystemTime>) -> StoreCookie {
        StoreCookie {
            name: name.into(),
            value: format!("{name}-value"),
            domain: domain.into(),
            path: "/account".into(),
            expires,
            secure: true,
            http_only: true,
            same_site: Some(SameSite::Lax),
        }
    }

    /// Runs `work` on the runtime while the main thread serves WebKit.
    fn pump<T: Send + 'static>(
        runtime: &Runtime,
        work: impl Future<Output = T> + Send + 'static,
    ) -> T {
        let task = runtime.spawn(work);
        while !task.is_finished() {
            autoreleasepool(|_| {
                let soon = NSDate::dateWithTimeIntervalSinceNow(0.01);
                NSRunLoop::currentRunLoop().runUntilDate(&soon);
            });
        }
        runtime.block_on(task).unwrap()
    }

    pub(super) fn run() {
        if !objc2::available!(macos = 14.0) {
            println!("skipped site_cookies (macOS 14 or later)");
            return;
        }
        let mtm = MainThreadMarker::new().expect("WebKit needs the process main thread");
        NSApplication::sharedApplication(mtm)
            .setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
        let runtime = Runtime::new().unwrap();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let hex = format!("{nanos:032x}");
        let store = StoreId::parse(&hex).unwrap();
        let later = SystemTime::now() + Duration::from_secs(3600);
        let seeded = vec![
            cookie("sid", ".signin.test", Some(later)),
            cookie("host", "www.signin.test", None),
            cookie("bare", "signin.test", None),
            cookie("other", ".other.test", Some(later)),
            cookie("lookalike", ".notsignin.test", Some(later)),
        ];

        let (written, exported) = autoreleasepool(|_| {
            let uuid = format!(
                "{}-{}-{}-{}-{}",
                &hex[..8],
                &hex[8..12],
                &hex[12..16],
                &hex[16..20],
                &hex[20..]
            );
            let uuid = NSUUID::from_string(&NSString::from_str(&uuid)).unwrap();
            // Held as a window's views hold it: a released store forgets its
            // session cookies.
            // SAFETY: on the main thread, from macOS 14, with a non-zero id.
            let _held = unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&uuid, mtm) };
            pump(&runtime, async move {
                let written = write_cookies(store, seeded).await;
                let exported = clast_browser_shell::export_site_cookies(store, "signin.test").await;
                (written, exported)
            })
        });
        pump(&runtime, AppKitHost::remove_store(mtm, store)).unwrap();

        assert_eq!(written.unwrap(), 5);
        // Only that registrable domain's cookies, as they are.
        let mut exported = exported.unwrap();
        exported.sort_by(|a, b| a.name.cmp(&b.name));
        let shapes: Vec<_> = exported
            .iter()
            .map(|c| (c.name.as_str(), c.domain.as_str(), c.expires.is_some()))
            .collect();
        assert_eq!(
            shapes,
            [
                ("bare", "signin.test", false),
                ("host", "www.signin.test", false),
                ("sid", ".signin.test", true),
            ]
        );
        let sid = &exported[2];
        assert_eq!(
            (
                sid.value.as_str(),
                sid.path.as_str(),
                sid.secure,
                sid.http_only
            ),
            ("sid-value", "/account", true, true)
        );
        assert_eq!(sid.same_site, Some(CookieSameSite::Lax));
        assert_eq!(
            sid.expires,
            Some(later.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64)
        );
        println!("a_site_export_holds_only_that_sites_cookies passed");
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    macos::run();
}
