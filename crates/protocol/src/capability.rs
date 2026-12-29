/// The portable abilities. An engine declares the ones it implements; the
/// service refuses an operation whose capability is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Capability {
    /// Open, list and close tabs and read their URL and title.
    Open,
    Navigate,
    /// Set a tab's CSS viewport and device pixel ratio.
    SetViewport,
    /// Override a tab's color scheme and reduced motion media features.
    EmulateMedia,
    RunPageScript,
    /// Give a tab touch input or a phone's user agent.
    EmulateDevice,
    /// Put a tab offline or on a slow connection.
    EmulateNetwork,
    /// Give a tab cookies, storage and scripts before its page starts
    /// (`Context::change_setup`).
    TestSetup,
    /// Traverse history, reload the page and stop a load.
    History,
    Snapshot,
    /// Snapshot only the subtree of one element (`Context::snapshot_root`).
    SnapshotRoot,
    /// Click and type by ref.
    Input,
    /// Press a key or chord (`Context::press`).
    Press,
    /// Replace a text field's value and read it back (`Context::fill`).
    Fill,
    /// Fill a saved login into a password field with a password the host
    /// keeps to itself (`Context::bind_login`, `Context::fill_login`).
    FillLogin,
    /// Choose an option of a `<select>` (`Context::select_option`).
    SelectOption,
    /// Paste a payload the client sends, without the system clipboard
    /// (`Context::paste`).
    Paste,
    /// Set a file input from file contents the client sent
    /// (`Context::upload`).
    Upload,
    /// Ask an attached app where to save a download.
    Downloads,
    /// Ask an attached app which files to give to a page's file input.
    FilePicker,
    /// Report the modal dialog a page opened and answer it
    /// (`Context::dialog`, `Context::answer_dialog`); a call that
    /// opens one returns `EngineError::DialogOpened` instead of waiting,
    /// and later calls that need the page `EngineError::DialogOpen`.
    Dialogs,
    /// Leave a key pressed across calls and release it later
    /// (`Context::key_down`).
    KeyHold,
    /// Find an element by CSS selector and tell whether an element is
    /// visible.
    Locate,
    Screenshot,
    /// Read a tab's console messages and uncaught exceptions. Only the
    /// tab's own documents for now: out-of-process iframes and workers are
    /// not recorded.
    Console,
    /// Read a tab's network requests and their response bodies, with the
    /// same limit as [`Capability::Console`].
    Network,
    /// Read what one request sent and got back besides the response body
    /// (`Context::request_details`).
    RequestDetails,
    /// Answer `Context::response_body` as a hosted app: hosts declare it
    /// apart from [`Capability::Network`] because hosts from before the call
    /// cannot parse it. The service still checks `Network` for the call.
    ResponseBody,
    /// Read a tab's requests since a point (`Context::network_since`).
    /// Some engines also report messages (`Context::network_messages`).
    Traffic,
    /// List a page's scripts and read their source (`Context::scripts`),
    /// with the same limit as [`Capability::Console`].
    Scripts,
    /// `chromium.*`: a performance trace of one tab, started and stopped
    /// around an action. Chromium only.
    ChromiumTrace,
    /// `chromium.*`: a video of one tab, started and stopped around an
    /// action. Chromium only.
    ChromiumRecord,
    /// Cap how many tabs a context keeps loaded, and report its usage.
    Budget,
    /// Push tab events (`Context::events`) instead of being polled.
    Events,
    /// Make a tab's refs stale without a navigation
    /// (`Context::forget_refs`), so the service can hand a tab back after
    /// a person drove it.
    Takeover,
    /// Let a person pick an element on the page (`Context::pick_start`).
    Pick,
    /// Add to a running pick with Shift, and walk it with the keyboard, through
    /// `Context::drive`. Without it those keys would reach the page.
    PickExtend,
    /// Non-interactive markers anchored to elements on a tab.
    Markers,
    /// Grant-scoped badges and outlines anchored to elements.
    Overlay,
    /// Find a picked element again by its DOM anchor
    /// (`Context::find_anchor`).
    Anchor,
    /// Save a picked element's anchor and look it up by a unique match.
    AnchorLookup,
    /// Show a tab in the window of the app that hosts it
    /// (`Context::select_tab`).
    SelectTab,
    /// Mouse input at points in an element's frame (`Context::pointer`).
    Pointer,
    /// Read the label, text and test id of the element behind a ref
    /// (`Context::describe`).
    Describe,
    /// Read an element's markup and the selectors that find it
    /// (`Context::inspect`).
    Inspect,
    /// Check a page for elements without an accessible name
    /// (`Context::check_accessibility`). Chromium only.
    Accessibility,
    /// Report the engine's processes and its tabs' heaps
    /// (`Engine::process_stats`, `Context::tab_stats`).
    Stats,
    /// A person's input at viewport points and a live frame stream of the
    /// tab (`Context::drive`, `Context::frames`).
    Drive,
    /// Take the keys held with a person's press and the middle button
    /// (`Context::drive_press`). Without it a press has no keys, and the middle
    /// button is refused.
    DrivePress,
    /// Copy a site's cookies into a context and delete them again
    /// (`Context::copy_cookies`, `Context::delete_cookies`).
    SiteCookies,
    /// Accept self-signed certificates of chosen local hosts
    /// (`Context::change_certificate_hosts`).
    LocalCertificates,
    /// Answer, stop or change a tab's requests by rules
    /// (`Context::change_request_rules`).
    RequestRules,
    /// Save a test sign-in and restore it in another context
    /// (`Context::save_sign_in`, `Context::restore_sign_in`).
    TestSignIn,
    /// A capability this version of the protocol does not recognize.
    #[serde(other)]
    Unknown,
}

impl Capability {
    /// The snake_case name a hosted app declares this capability by.
    pub fn name(self) -> &'static str {
        match self {
            Capability::Open => "open",
            Capability::Navigate => "navigate",
            Capability::SetViewport => "set_viewport",
            Capability::EmulateMedia => "emulate_media",
            Capability::RunPageScript => "run_page_script",
            Capability::EmulateDevice => "emulate_device",
            Capability::EmulateNetwork => "emulate_network",
            Capability::TestSetup => "test_setup",
            Capability::History => "history",
            Capability::Snapshot => "snapshot",
            Capability::SnapshotRoot => "snapshot_root",
            Capability::Input => "input",
            Capability::Press => "press",
            Capability::Fill => "fill",
            Capability::FillLogin => "fill_login",
            Capability::SelectOption => "select_option",
            Capability::Paste => "paste",
            Capability::Upload => "upload",
            Capability::Downloads => "downloads",
            Capability::FilePicker => "file_picker",
            Capability::Dialogs => "dialogs",
            Capability::KeyHold => "key_hold",
            Capability::Locate => "locate",
            Capability::Screenshot => "screenshot",
            Capability::Console => "console",
            Capability::Network => "network",
            Capability::RequestDetails => "request_details",
            Capability::ResponseBody => "response_body",
            Capability::Traffic => "traffic",
            Capability::Scripts => "scripts",
            Capability::ChromiumTrace => "chromium_trace",
            Capability::ChromiumRecord => "chromium_record",
            Capability::Budget => "budget",
            Capability::Events => "events",
            Capability::Takeover => "takeover",
            Capability::Pick => "pick",
            Capability::PickExtend => "pick_extend",
            Capability::Markers => "markers",
            Capability::Overlay => "overlay",
            Capability::Anchor => "anchor",
            Capability::AnchorLookup => "anchor_lookup",
            Capability::SelectTab => "select_tab",
            Capability::Pointer => "pointer",
            Capability::Describe => "describe",
            Capability::Inspect => "inspect",
            Capability::Accessibility => "accessibility",
            Capability::Stats => "stats",
            Capability::Drive => "drive",
            Capability::DrivePress => "drive_press",
            Capability::SiteCookies => "site_cookies",
            Capability::LocalCertificates => "local_certificates",
            Capability::RequestRules => "request_rules",
            Capability::TestSignIn => "test_sign_in",
            Capability::Unknown => "unknown",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ColorScheme, DeviceEmulation, MediaFeatures, Op, ReducedMotion, Reply, Touch, UserAgent,
        VIEWPORT_PRESETS, Viewport, WorkspaceCapabilities, viewport_preset,
    };
    use serde_json::json;

    #[test]
    fn set_viewport_requires_an_explicit_size_or_null() {
        let request = Op::SetViewport {
            tab: "t1".into(),
            viewport: Some(Viewport::new(393, 852, 3.0)),
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({
                "op": "set_viewport", "tab": "t1",
                "viewport": { "width": 393, "height": 852, "scale": 3.0 }
            })
        );
        let op = serde_json::from_value::<Op>(json!({
            "op": "set_viewport", "tab": "t1", "viewport": null
        }))
        .unwrap();
        assert!(matches!(op, Op::SetViewport { viewport: None, .. }));
        assert!(
            serde_json::from_value::<Op>(json!({
                "op": "set_viewport", "tab": "t1"
            }))
            .is_err()
        );
        assert_eq!(
            serde_json::to_value(Capability::SetViewport).unwrap(),
            "set_viewport"
        );
    }

    #[test]
    fn emulate_media_distinguishes_omitting_setting_and_clearing() {
        for (request, features) in [
            (
                json!({"op": "emulate_media", "tab": "t1", "color_scheme": "dark", "reduced_motion": "no-preference"}),
                MediaFeatures {
                    color_scheme: Some(ColorScheme::Dark),
                    reduced_motion: Some(ReducedMotion::NoPreference),
                },
            ),
            (
                json!({"op": "emulate_media", "tab": "t1", "color_scheme": "default"}),
                MediaFeatures {
                    color_scheme: Some(ColorScheme::Default),
                    reduced_motion: None,
                },
            ),
        ] {
            let op: Op = serde_json::from_value(request.clone()).unwrap();
            assert!(matches!(op, Op::EmulateMedia { features: actual, .. } if actual == features));
            assert_eq!(serde_json::to_value(op).unwrap(), request);
        }
        for invalid in [
            json!({"color_scheme": "sepia", "reduced_motion": "reduce"}),
            json!({"color_scheme": "light", "reduced_motion": "off"}),
            json!({"color_scheme": null, "reduced_motion": "reduce"}),
        ] {
            let mut request = json!({"op": "emulate_media", "tab": "t1"});
            request
                .as_object_mut()
                .unwrap()
                .extend(invalid.as_object().unwrap().clone());
            assert!(serde_json::from_value::<Op>(request).is_err());
        }
        assert_eq!(
            serde_json::to_value(Capability::EmulateMedia).unwrap(),
            "emulate_media"
        );
    }

    #[test]
    fn page_script_has_an_explicit_operation_and_redacts_its_source_in_debug() {
        let wire = json!({"op": "run_page_script", "tab": "t1", "source": "'fictional-source'"});
        let op: Op = serde_json::from_value(wire.clone()).unwrap();
        assert!(matches!(op, Op::RunPageScript { .. }));
        assert!(!format!("{op:?}").contains("fictional-source"));
        assert_eq!(serde_json::to_value(op).unwrap(), wire);
        assert_eq!(
            serde_json::to_value(Capability::RunPageScript).unwrap(),
            "run_page_script"
        );
    }

    #[test]
    fn page_script_debug_keeps_exception_details_out_of_protocol_errors() {
        let wire = json!({
            "kind": "page_script", "outcome": "threw", "origin": "https://example.test",
            "nonce": "fixture", "text": "Error: fictional-detail"
        });
        let reply: crate::Reply = serde_json::from_value(wire.clone()).unwrap();
        assert!(!format!("{reply:?}").contains("fictional-detail"));
        assert_eq!(serde_json::to_value(reply).unwrap(), wire);
    }

    #[test]
    fn emulate_device_reads_a_preset_and_each_override_alone() {
        let device = |touch, user_agent| DeviceEmulation { touch, user_agent };
        for (request, name, asked) in [
            (
                json!({"op": "emulate_device", "tab": "t1", "touch": "on"}),
                None,
                device(Some(Touch::On), None),
            ),
            (
                json!({"op": "emulate_device", "tab": "t1", "user_agent": "mobile"}),
                None,
                device(None, Some(UserAgent::Mobile)),
            ),
            (
                json!({"op": "emulate_device", "tab": "t1", "preset": "phone", "touch": "default"}),
                Some("phone"),
                device(Some(Touch::Default), None),
            ),
        ] {
            let op: Op = serde_json::from_value(request.clone()).unwrap();
            assert!(
                matches!(&op, Op::EmulateDevice { preset, device, .. } if preset.as_deref() == name && *device == asked)
            );
            assert_eq!(serde_json::to_value(op).unwrap(), request);
        }
        for invalid in [
            json!({"touch": "off"}),
            json!({"touch": null, "user_agent": "mobile"}),
            json!({"user_agent": "Custom/1.0"}),
            json!({"preset": null, "touch": "on"}),
        ] {
            let mut request = json!({"op": "emulate_device", "tab": "t1"});
            request
                .as_object_mut()
                .unwrap()
                .extend(invalid.as_object().unwrap().clone());
            assert!(serde_json::from_value::<Op>(request).is_err(), "{invalid}");
        }
    }

    #[test]
    fn a_device_preset_fills_in_what_the_call_leaves_out() {
        let none = DeviceEmulation::default();
        assert!(none.with_preset(None).is_err());
        assert!(none.with_preset(Some("watch")).is_err());
        let (size, phone) = none.with_preset(Some("phone")).unwrap();
        assert_eq!(size, viewport_preset("phone"));
        assert_eq!(phone.touch, Some(Touch::On));
        assert_eq!(phone.user_agent, Some(UserAgent::Mobile));
        let mouse = DeviceEmulation {
            touch: Some(Touch::Default),
            user_agent: None,
        };
        let (_, mixed) = mouse.with_preset(Some("phone")).unwrap();
        assert_eq!(mixed.touch, Some(Touch::Default));
        assert_eq!(mixed.user_agent, Some(UserAgent::Mobile));
        assert_eq!(mouse.with_preset(None).unwrap(), (None, mouse));
        for preset in VIEWPORT_PRESETS {
            let device = preset.device();
            let touch = preset.kind != "desktop";
            assert_eq!(device.touch == Some(Touch::On), touch, "{}", preset.name);
            let mobile = preset.kind == "phone";
            assert_eq!(
                device.user_agent == Some(UserAgent::Mobile),
                mobile,
                "{}",
                preset.name
            );
        }
    }

    #[test]
    fn workspace_capabilities_use_snake_case_and_accept_future_names() {
        assert_eq!(
            serde_json::to_value(Op::WorkspaceCapabilities { session: None }).unwrap(),
            json!({"op": "workspace_capabilities"})
        );
        assert_eq!(
            serde_json::to_value(Op::WorkspaceCapabilities {
                session: Some("w1".into())
            })
            .unwrap(),
            json!({"op": "workspace_capabilities", "session": "w1"})
        );
        assert_eq!(
            serde_json::to_value(Reply::WorkspaceCapabilities(WorkspaceCapabilities::new(
                vec![Capability::SnapshotRoot]
            )))
            .unwrap(),
            json!({"kind": "workspace_capabilities", "capabilities": ["snapshot_root"]})
        );
        assert_eq!(
            serde_json::from_value::<Reply>(
                json!({"kind": "workspace_capabilities", "capabilities": ["snapshot_root", "later"]})
            ).unwrap(),
            Reply::WorkspaceCapabilities(WorkspaceCapabilities::new(vec![
                Capability::SnapshotRoot,
                Capability::Unknown,
            ]))
        );
    }
}
