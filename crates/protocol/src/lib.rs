//! Wire protocol between the browser service and its clients.
//!
//! One JSON message per line over a local socket. A connection starts with
//! [`ClientMessage::Hello`] carrying a token; the service answers with
//! [`ServerMessage::Welcome`] or a [`ServerMessage::Rejected`] and closes. After
//! that the client sends [`ClientMessage::Request`]s and gets one
//! [`ServerMessage::Response`] per request id, until an [`Op::Subscribe`]
//! turns the connection into an event stream. The SDK is the only intended
//! client; nothing in here exposes the engine's own protocol (no raw CDP).
//! See [`v4`] for the opt-in multiplexed wire format.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

mod accessibility;
mod capability;
mod certificate_hosts;
mod network_conditions;
mod request_rules;
pub mod settings;
mod site_brief;
mod test_setup;
pub mod v4;
pub use accessibility::{
    AccessibilityFinding, AccessibilityReport, AccessibilityRule, AccessibilitySkip,
    AccessibilitySkipReason, MAX_ACCESSIBILITY_ITEMS,
};
pub use capability::Capability;
mod app_requests;
pub use app_requests::{
    AppAnswer, AppRequestEnd, AppWant, Download, DownloadState, FileActivity, FileOutcome,
};
pub use certificate_hosts::{CertificateHosts, MAX_CERTIFICATE_HOSTS};
pub use network_conditions::{MAX_KBPS, MAX_LATENCY_MS, NetworkConditions, NetworkState};
pub use request_rules::{
    MAX_REQUEST_RULES, MAX_RULE_BODY, MAX_RULE_HEADER_VALUE, MAX_RULE_HEADERS, MAX_RULE_URL,
    MockResponse, ModifyRequest, REQUEST_RULE_FORM, RequestAction, RequestRule, RequestRules,
    RuleInfo, RuleKind,
};
pub use site_brief::*;
pub use test_setup::{
    MAX_SETUP_BYTES, MAX_SETUP_ITEMS, PermissionState, SETUP_ITEM_FORM, SetupCookie, SetupInfo,
    SetupItem, SetupKind, SetupLocation, SetupPermission, SetupScript, SetupStorage, TestSetup,
};

/// Updates the tab's media preferences. An omitted feature keeps its
/// current override, and `default` restores the browser's preference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaFeatures {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub color_scheme: Option<ColorScheme>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub reduced_motion: Option<ReducedMotion>,
}

impl MediaFeatures {
    pub fn is_empty(self) -> bool {
        self.color_scheme.is_none() && self.reduced_motion.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ColorScheme {
    Dark,
    Light,
    Default,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReducedMotion {
    Reduce,
    NoPreference,
    Default,
}

/// Updates the device a tab poses as (#622). An omitted field keeps its
/// current override, and `default` restores the browser's own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceEmulation {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub touch: Option<Touch>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub user_agent: Option<UserAgent>,
}

impl DeviceEmulation {
    pub fn is_empty(self) -> bool {
        self.touch.is_none() && self.user_agent.is_none()
    }

    /// What an [`Op::EmulateDevice`] with `preset` changes: the preset's size
    /// and device, with the fields given here in place of the preset's.
    pub fn with_preset(self, preset: Option<&str>) -> Result<(Option<Viewport>, Self), String> {
        let Some(name) = preset else {
            if self.is_empty() {
                return Err("give a preset, touch or user_agent".into());
            }
            return Ok((None, self));
        };
        let preset = find_preset(name)?;
        let device = preset.device();
        let device = Self {
            touch: self.touch.or(device.touch),
            user_agent: self.user_agent.or(device.user_agent),
        };
        Ok((Some(preset.viewport), device))
    }
}

/// Whether a tab has a touch screen. With one, an agent's click is a tap and
/// a [`Gesture`] is one finger's; one only a mouse can make fails with
/// [`ErrorCode::Unsupported`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Touch {
    On,
    Default,
}

/// The browser a tab says it is, in requests and to its page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UserAgent {
    /// This Chromium version on an Android phone.
    Mobile,
    Default,
}

/// A tab's size in CSS pixels and its device pixel ratio.
///
/// The service accepts dimensions from 1 to 8192, scale greater than 0 and
/// at most 4, and from 1 to 8192 device pixels per side.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
}

impl Viewport {
    pub fn new(width: u32, height: u32, scale: f64) -> Self {
        Self {
            width,
            height,
            scale,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.scale <= 4.0
            && [self.width, self.height].into_iter().all(|side| {
                (1..=8192).contains(&side)
                    && (1.0..=8192.0).contains(&(f64::from(side) * self.scale))
            })
    }
}

/// A named viewport size and density for testing a layout (#612): what
/// MCP's `viewport_presets`, the CLI's `viewport-presets` and a workflow's
/// `set_viewport` step offer. Those set only the size; an
/// [`Op::EmulateDevice`] also sets what [`ViewportPreset::device`] names.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportPreset {
    pub name: &'static str,
    /// `phone`, `tablet` or `desktop`.
    pub kind: &'static str,
    pub viewport: Viewport,
}

impl ViewportPreset {
    /// Phones and tablets have touch, and phones a mobile user agent. Tablet
    /// browsers ask for desktop pages, so a tablet keeps the browser's own.
    pub fn device(&self) -> DeviceEmulation {
        let touch = match self.kind {
            "phone" | "tablet" => Touch::On,
            _ => Touch::Default,
        };
        let user_agent = match self.kind {
            "phone" => UserAgent::Mobile,
            _ => UserAgent::Default,
        };
        DeviceEmulation {
            touch: Some(touch),
            user_agent: Some(user_agent),
        }
    }
}

const fn preset(
    name: &'static str,
    kind: &'static str,
    w: u32,
    h: u32,
    scale: f64,
) -> ViewportPreset {
    ViewportPreset {
        name,
        kind,
        viewport: Viewport {
            width: w,
            height: h,
            scale,
        },
    }
}

/// Every preset, phones first, in CSS pixels at the device's pixel ratio.
pub const VIEWPORT_PRESETS: &[ViewportPreset] = &[
    preset("phone", "phone", 393, 852, 3.0),
    preset("phone-small", "phone", 375, 667, 2.0),
    preset("phone-android", "phone", 412, 915, 2.625),
    preset("tablet", "tablet", 820, 1180, 2.0),
    preset("tablet-landscape", "tablet", 1180, 820, 2.0),
    preset("tablet-small", "tablet", 744, 1133, 2.0),
    preset("laptop", "desktop", 1440, 900, 2.0),
    preset("desktop", "desktop", 1920, 1080, 1.0),
];

/// What a `set_viewport` step or client call asks for (#612): exactly one of
/// a `preset`, a `width` and `height` with an optional `scale` (default 1),
/// or `reset` (`None`: automatic sizing). The size must pass
/// [`Viewport::is_valid`].
pub fn viewport_choice(
    preset: Option<&str>,
    width: Option<u32>,
    height: Option<u32>,
    scale: Option<f64>,
    reset: Option<bool>,
) -> Result<Option<Viewport>, String> {
    let sized = width.is_some() || height.is_some() || scale.is_some();
    let size = match (preset, sized, reset) {
        (Some(name), false, None) => find_preset(name)?.viewport,
        (None, true, None) => match (width, height) {
            (Some(width), Some(height)) => Viewport {
                width,
                height,
                scale: scale.unwrap_or(1.0),
            },
            _ => return Err("a viewport size needs both width and height".into()),
        },
        (None, false, Some(true)) => return Ok(None),
        (None, false, Some(false)) => return Err("reset takes only true".into()),
        (None, false, None) => {
            return Err("give a preset, a width and height, or reset".into());
        }
        _ => return Err("give only one of a preset, a width and height, and reset".into()),
    };
    if !size.is_valid() {
        return Err(
            "viewport sides must be 1 to 8192 CSS pixels, with scale above 0 and at most 4 and 1 to 8192 device pixels per side"
                .into(),
        );
    }
    Ok(Some(size))
}

/// A viewport as the CLI's `viewport` and MCP's `set_viewport` take it
/// (#612): `reset` (`None`), `WIDTHxHEIGHT` with an optional `@SCALE`, or a
/// preset name, checked by [`viewport_choice`].
pub fn parse_viewport(arg: &str) -> Result<Option<Viewport>, String> {
    if arg == "reset" {
        return viewport_choice(None, None, None, None, Some(true));
    }
    let Some((width, rest)) = arg.split_once('x') else {
        return viewport_choice(Some(arg), None, None, None, None);
    };
    let (height, scale) = match rest.split_once('@') {
        Some((height, scale)) => (height, Some(scale)),
        None => (rest, None),
    };
    let bad = || format!("{arg:?} is not WIDTHxHEIGHT[@SCALE], a preset or reset");
    let width = width.parse().map_err(|_| bad())?;
    let height = height.parse().map_err(|_| bad())?;
    let scale = scale.map(str::parse).transpose().map_err(|_| bad())?;
    viewport_choice(None, Some(width), Some(height), scale, None)
}

/// `viewport` as [`parse_viewport`] reads it: `WIDTHxHEIGHT@RATIO`, or
/// `reset` for `None`.
pub fn viewport_text(viewport: Option<Viewport>) -> String {
    match viewport {
        Some(v) => format!("{}x{}@{}", v.width, v.height, v.scale),
        None => "reset".into(),
    }
}

fn find_preset(name: &str) -> Result<&'static ViewportPreset, String> {
    let named = VIEWPORT_PRESETS.iter().find(|p| p.name == name);
    named.ok_or_else(|| {
        let names: Vec<_> = VIEWPORT_PRESETS.iter().map(|p| p.name).collect();
        format!(
            "unknown viewport preset {name:?}; use one of {}",
            names.join(", ")
        )
    })
}

/// The preset named `name`, if any.
pub fn viewport_preset(name: &str) -> Option<Viewport> {
    VIEWPORT_PRESETS
        .iter()
        .find(|p| p.name == name)
        .map(|p| p.viewport)
}
/// Bumped on any incompatible change to the messages below. Version 3 adds
/// required revision fields to page replies. Version 2 added the
/// `restarted` notice, which a version 1 client cannot decode. Since 2,
/// unknown notices and error codes decode as `Unknown`, so new ones no
/// longer need a bump. A new [`Op`] (such as `workflow`) needs no bump
/// either, but only works one way: an older service cannot decode it and
/// closes the connection, so ship the service no older than its clients.
/// The same holds for `subscribe`; a client that never subscribes never
/// receives an [`ServerMessage::Event`].
pub const PROTOCOL_VERSION: u32 = 3;

/// The oldest protocol a service of this build still accepts in `hello`.
/// A client whose [`PROTOCOL_VERSION`] lies in a running service's range
/// can keep using it; [`ServerMessage::Status`] reports the range.
pub const PROTOCOL_MIN: u32 = 3;

/// Names the build: `CLAST_BROWSER_BUILD` at compile time, else the crate
/// version. Builds of one crate version share it, so a daemon reports
/// [`exe_build`] instead; a service run inside another program reports this.
pub const BUILD_ID: &str = match option_env!("CLAST_BROWSER_BUILD") {
    Some(build) => build,
    None => env!("CARGO_PKG_VERSION"),
};

/// The build of the executable at `exe`: [`BUILD_ID`] plus the file's size
/// and modification time, so a daemon rebuilt or reinstalled under one
/// crate version reads as another build. A daemon records it for itself at
/// start, before the file can be replaced; a client computes it for the
/// daemon it would start and compares.
pub fn exe_build(exe: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(exe).ok()?;
    let modified = meta.modified().ok()?;
    let modified = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!(
        "{BUILD_ID}+{:x}.{:x}",
        meta.len(),
        modified.as_nanos()
    ))
}

/// An [`exe_build`]'s [`BUILD_ID`] and the modification time behind it;
/// `None` for a bare [`BUILD_ID`], which names no file.
fn exe_build_parts(build: &str) -> Option<(&str, u128)> {
    let (id, file) = build.rsplit_once('+')?;
    let (size, modified) = file.split_once('.')?;
    u64::from_str_radix(size, 16).ok()?;
    Some((id, u128::from_str_radix(modified, 16).ok()?))
}

/// The two [`BUILD_ID`]s when `ours` is an older build than `theirs`, both
/// from [`exe_build`]. Local builds and builds of different channels have no
/// order by name, so the files' times decide: installers keep the time a
/// binary was built. Builds that share an id are not told apart.
pub fn older_build<'a>(ours: &'a str, theirs: &'a str) -> Option<(&'a str, &'a str)> {
    let (our_id, our_time) = exe_build_parts(ours)?;
    let (their_id, their_time) = exe_build_parts(theirs)?;
    (our_id != their_id && our_time < their_time).then_some((our_id, their_id))
}

#[cfg(test)]
#[test]
fn older_builds_are_told_by_their_files_times() {
    let (old, new) = ("0.1.0-alpha.1+633078a+a1.10", "0.1.0-alpha.2+1a4e7b2+9.20");
    assert_eq!(
        older_build(old, new),
        Some(("0.1.0-alpha.1+633078a", "0.1.0-alpha.2+1a4e7b2"))
    );
    assert_eq!(older_build(new, old), None);
    // One build copied twice, and services that name no file.
    assert_eq!(older_build("0.1.0+a1.10", "0.1.0+a1.20"), None);
    assert_eq!(older_build("0.1.0+a1.10", "0.2.0+1a4e7b2"), None);
    assert_eq!(older_build("0.1.0+a1.10", "0.2.0"), None);
}

/// A page's identity for notes: its URL without the fragment or tracking
/// parameters, which change no page content.
fn page(url: &str) -> String {
    let url = url.split('#').next().unwrap_or(url);
    let Some((base, query)) = url.split_once('?') else {
        return url.to_owned();
    };
    let volatile = |param: &&str| {
        let name = param.split('=').next().unwrap_or(param);
        name.starts_with("utm_")
            || ["fbclid", "gclid", "msclkid", "mc_cid", "mc_eid"].contains(&name)
    };
    let kept: Vec<_> = query
        .split('&')
        .filter(|p| !p.is_empty() && !volatile(p))
        .collect();
    if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    }
}

/// Whether two URLs show the same page for notes (#950): equal but for the
/// fragment and tracking parameters (`utm_*`, `gclid`, ...).
pub fn same_page(a: &str, b: &str) -> bool {
    page(a) == page(b)
}

/// Milliseconds on the machine-wide clock that host and service share for
/// [`ServerMessage::HostCall`]'s `deadline_mono_ms`: `CLOCK_UPTIME_RAW` on
/// macOS, `CLOCK_MONOTONIC` on other Unix, the unbiased interrupt time on
/// Windows. Every process on the machine
/// reads the same value (host and service must share a Linux time
/// namespace), and no wall-clock step moves it. Both stop while the machine
/// sleeps; the wall-clock deadline still counts that time. `None` where
/// there is no such clock.
pub fn monotonic_now_ms() -> Option<u64> {
    #[cfg(unix)]
    {
        #[cfg(target_os = "macos")]
        let clock = libc::CLOCK_UPTIME_RAW;
        #[cfg(not(target_os = "macos"))]
        let clock = libc::CLOCK_MONOTONIC;
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `now` is a valid, writable timespec.
        if unsafe { libc::clock_gettime(clock, &mut now) } != 0 {
            return None;
        }
        let ms = (now.tv_sec as u64).checked_mul(1000)? + now.tv_nsec as u64 / 1_000_000;
        Some(ms)
    }
    #[cfg(windows)]
    {
        let mut now = 0;
        // SAFETY: a valid out-pointer.
        let read = unsafe {
            windows_sys::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime(&mut now)
        };
        // In steps of 100 ns.
        (read != 0).then_some(now / 10_000)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello {
        protocol: u32,
        token: String,
    },
    /// [`ClientMessage::Hello`] for an unattended client (#610): the service
    /// welcomes it only with an agent token of a private test workspace
    /// ([`Op::CreatePrivateWorkspace`]) and otherwise refuses it before the
    /// connection counts, revives a session or holds a sign-in. A service
    /// from before it refuses it too.
    PrivateHello {
        protocol: u32,
        token: String,
    },
    /// `action` is the caller's id for a change (#819): with it, the
    /// service keeps a [`Receipt`] of what became of the call, which
    /// [`Op::Receipt`] looks up from any connection of the workspace even
    /// after the reply was lost. Only changes take one: the ops that need a
    /// lease ([`Op::Navigate`], [`Op::Click`], [`Op::Type`]...), plus
    /// [`Op::OpenTab`] and [`Op::Workflow`]; others are
    /// [`ErrorCode::BadRequest`]. It is 1 to [`MAX_ACTION_ID`] bytes of
    /// ASCII letters, digits, `-` and `_`, unique in the workspace: pick it
    /// at random (128 bits). A held id answers
    /// [`ErrorCode::DuplicateAction`], and a workspace holding
    /// [`MAX_RECEIPTS`] receipts answers [`ErrorCode::ReceiptsFull`]; in
    /// both cases nothing ran and the held receipt is unchanged.
    Request {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<String>,
        op: Op,
    },
    /// Opens a pairing connection: a client with no token asks to join a
    /// workspace the person shows (#814). It may only send
    /// [`Op::ListJoinable`], [`Op::OpenBrowser`] and [`Op::RequestJoin`].
    /// The service answers [`ServerMessage::Welcome`] with [`Role::Pairing`].
    Pair {
        protocol: u32,
    },
    /// Opens a host connection (see `docs/view-hosting.md`): the first
    /// message of a connection that hosts a hosted workspace's tabs instead
    /// of using them. `token` is the workspace's host token
    /// ([`Reply::Workspace`]'s `host_token`); `engine` names what drives
    /// the views (informational) and `capabilities` the engine abilities
    /// the host implements (`open`, `navigate`, `history`, `snapshot`,
    /// `snapshot_root`, `input`, `screenshot`, `console`, `network`, `pick`,
    /// `markers`, `select_tab`; others are ignored). Answered by [`ServerMessage::Welcome`] or
    /// [`ServerMessage::Rejected`] (`host_taken` when the workspace has a
    /// live host).
    HostHello {
        protocol: u32,
        token: String,
        engine: String,
        capabilities: Vec<String>,
    },
    /// The host's answer to one [`ServerMessage::HostCall`]. `revision` is
    /// the host's revision of the tab's page after the call. `refused` goes
    /// with [`ErrorCode::DialogOpen`]: a dialog kept the call from running,
    /// even one that opened after the call was sent.
    HostReply {
        id: u64,
        revision: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        refused: bool,
        #[serde(flatten)]
        outcome: HostOutcome,
    },
    /// Something that happened in a hosted tab's view.
    HostEvent {
        tab: String,
        event: HostEvent,
    },
    /// Asks a service which protocols and build it runs and which sessions
    /// it holds, before any `hello`; answered by [`ServerMessage::Status`].
    /// Carries no protocol version and stays readable by every later
    /// service, so a client can find out whether it can talk to one.
    Status,
    /// Asks the service to exit, with the owner token, so a client of a
    /// different build can start its own. Answered by
    /// [`ServerMessage::Stopping`], or rejected with
    /// [`ErrorCode::ServiceBusy`] while any session, active or settled,
    /// exists. Stable like [`ClientMessage::Status`].
    ///
    /// `spare` is the host token of the caller's own hosted workspace, as
    /// the shell sends it to restart the service under itself: that one
    /// workspace does not keep the service running, and ends with it. Any
    /// other token there is [`ErrorCode::Forbidden`]. A service from before
    /// `spare` ignores it and counts that workspace too.
    Stop {
        token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spare: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Welcome {
        role: Role,
    },
    Rejected {
        error: ErrorBody,
    },
    /// The answer to [`ClientMessage::Status`]; the service then closes.
    Status {
        /// The `hello` protocols it accepts, `protocol_min..=protocol_max`.
        protocol_min: u32,
        protocol_max: u32,
        /// Its [`exe_build`], or [`BUILD_ID`] when it runs inside another
        /// program.
        build: String,
        /// Every session it holds, active or settled, by id.
        sessions: Vec<String>,
    },
    /// The answer to [`ClientMessage::Stop`]: the service exits next.
    Stopping,
    Response {
        id: u64,
        result: Outcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        identity: Option<ReplyIdentity>,
        /// Present when the result's error code is `tab_closed`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        close_reason: Option<CloseReason>,
        /// Something the client should know about this call besides its
        /// result. Absent on most responses.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notice: Option<Notice>,
    },
    /// One event on a connection that sent [`Op::Subscribe`].
    Event {
        event: Event,
    },
    /// The watched tab's viewport on a connection that sent [`Op::Watch`]:
    /// an image, base64 in `png_base64` whatever its `format`, and the page
    /// revision it shows. A frame of Chromium's frame stream, while the tab
    /// is driven ([`Op::Drive`]), is a JPEG.
    Frame {
        tab: String,
        png_base64: String,
        revision: u64,
        #[serde(default, skip_serializing_if = "FrameFormat::is_png")]
        format: FrameFormat,
        /// The viewport's size in CSS pixels, which the image shows
        /// whole: a click at image point `(x, y)` of an image `w` wide is
        /// the page point `x * css_width / w`. Absent from a service
        /// before #10, or when the engine could not tell.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        css_width: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        css_height: Option<f64>,
        /// The tab's address, read just after the image. A change of it
        /// sends a frame even when the image stays the same. Absent from a
        /// service before #234, or when the engine could not tell.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// The last message of an [`Op::Watch`] stream: the tab closed
    /// ([`ErrorCode::UnknownTab`]), its session ended, or the session's Firefox
    /// did ([`ErrorCode::HostGone`]).
    WatchEnded {
        error: ErrorBody,
    },
    /// To a host connection: run one engine call on `tab`'s view. A tab's
    /// calls come in order. At `deadline_unix_ms` the service stops waiting
    /// for the answer. The host and service share a machine and its clock.
    /// The service sets the deadline when it writes the call, so time in
    /// the socket counts.
    /// `remaining_ms` is the same wait as a duration from the write, for a
    /// host to also measure on its own monotonic clock from receipt (a wall
    /// clock that steps back must not revive a call).
    /// `deadline_mono_ms` is the same moment on [`monotonic_now_ms`]'s
    /// clock, which no clock step moves, so time in the socket counts even
    /// when the wall clock steps back; absent when the service has no such
    /// clock. A host skips a call once any of the three bounds passes, except
    /// queued [overlay cleanup](HostOp::ClearOverlay) and
    /// [the end of a grant](HostOp::GrantEnded).
    /// `revision` is the page revision
    /// the caller expects, in the host's own numbering: the host answers
    /// [`ErrorCode::StaleRevision`] instead of acting on a newer page.
    HostCall {
        id: u64,
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<u64>,
        deadline_unix_ms: u64,
        remaining_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline_mono_ms: Option<u64>,
        /// The grant of the agent the call runs for, until
        /// [`HostOp::GrantEnded`] names it. Absent for everyone else, such as
        /// an agent with the workspace token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant: Option<String>,
        call: HostOp,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReplyIdentity {
    /// A hosted workspace learns its engine from its first host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    pub mode: BrowserMode,
    /// Identifies one tab record in this service. Absent for workspace-wide
    /// operations and unrecognized tab addresses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
}

impl std::fmt::Display for ReplyIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mode = match self.mode {
            BrowserMode::Headless => "headless",
            BrowserMode::Visible => "visible",
        };
        write!(
            f,
            "{} {mode}",
            self.engine.as_deref().unwrap_or("unknown engine")
        )?;
        if let Some(incarnation) = &self.incarnation {
            write!(f, " tab {incarnation}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BrowserMode {
    Headless,
    Visible,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    Client,
    Page,
    Person,
    BrowserExit,
    #[default]
    #[serde(other)]
    Unknown,
}

impl std::fmt::Display for CloseReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Client => "client",
            Self::Page => "page",
            Self::Person => "person",
            Self::BrowserExit => "browser_exit",
            Self::Unknown => "unknown",
        })
    }
}

/// What a host runs, one per [`ServerMessage::HostCall`]. `open_tab` names
/// the new tab in the call's `tab`; `wake` rebuilds a view that went to
/// sleep and loads its last URL again.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostOp {
    OpenTab {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    CloseTab,
    Navigate {
        url: String,
    },
    /// For hosts declaring `set_viewport`. A null viewport restores automatic sizing.
    SetViewport {
        viewport: Option<Viewport>,
    },
    Back,
    Forward,
    Reload,
    Stop,
    /// The page's snapshot; with `root`, only that element's subtree
    /// (hosts that declare `snapshot_root`).
    Snapshot {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        show_revealed_passwords: Option<bool>,
    },
    Click {
        r#ref: String,
    },
    Type {
        r#ref: String,
        text: String,
    },
    /// Presses `key`, a chord as [`Op::Press`] writes it, after focusing
    /// `ref` when given. Hosts that declare `press`.
    Press {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        r#ref: Option<String>,
        key: String,
    },
    /// Presses `key`, one key or modifier as [`Op::KeyDown`] writes it, and
    /// leaves it down in the focused element: later keys and pointer events
    /// carry a held modifier. Hosts that declare `key_hold`.
    KeyDown {
        key: String,
    },
    /// Releases a key [`HostOp::KeyDown`] left down; [`HostResult::Done`]
    /// also when the host holds it no longer. Hosts that declare `key_hold`.
    KeyUp {
        key: String,
    },
    /// Releases every held key, the last pressed first. Safe to repeat,
    /// including before a tab exists on a replacement host. Hosts that
    /// declare `key_hold`.
    ReleaseKeys,
    /// Replaces the field's value; answers [`HostResult::Filled`]. Hosts
    /// that declare `fill`.
    Fill {
        r#ref: String,
        text: String,
    },
    /// Resolves the password field behind `ref`, or a username or email
    /// field, for a saved-login fill and remembers it under a fresh
    /// `binding`; answers [`HostResult::LoginBound`]. The host reads the
    /// page's committed origin and document revision itself. A username
    /// field is a text, email or tel `<input>` of the top document, or one
    /// whose autocomplete is `username` or `email`. A ref that is neither
    /// that nor a password field of the top document is
    /// [`ErrorCode::NotInteractable`]. Hosts that declare `fill_login`.
    BindLogin {
        r#ref: String,
    },
    /// Fills the saved login for `username` into the field `binding` names:
    /// the password from the host's own store into a password field, only
    /// the username into a username field; answers
    /// [`HostResult::Done`]. The host first checks that the tab, origin and
    /// document revision are those of the binding and that the field is
    /// still connected, else answers [`ErrorCode::StaleRef`]. The password
    /// never leaves the host. Hosts that declare `fill_login`.
    FillLogin {
        binding: String,
        username: String,
    },
    /// Selects the `<select>` option whose value, or else whose label, is
    /// `option`; answers [`HostResult::Selected`]. Hosts that declare
    /// `select_option`.
    SelectOption {
        r#ref: String,
        option: String,
    },
    /// Pastes `text` into the focused element, after focusing `ref` when
    /// given, without the system clipboard. Hosts that declare `paste`.
    Paste {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        r#ref: Option<String>,
        text: String,
    },
    /// The next bytes, base64 in `data`, of file `file` (from 0) of `upload`,
    /// an id the service chose, which will set `count` files on the file
    /// input behind `ref`. The host keeps them out of the page's reach until
    /// [`HostOp::Upload`], and may drop what an earlier upload to the tab
    /// left. An element that cannot take `count` files is
    /// [`ErrorCode::NotInteractable`]. Hosts that declare `upload`.
    UploadChunk {
        r#ref: String,
        upload: u64,
        count: usize,
        file: usize,
        data: String,
    },
    /// Sets the file input behind `ref` to `files`, built from `upload`'s
    /// chunks, with the page's `input` and `change` events. Sets nothing
    /// when a file's chunks do not add up to its size. Hosts that declare
    /// `upload`.
    Upload {
        r#ref: String,
        upload: u64,
        files: Vec<HostFile>,
    },
    /// Frees the chunks of `upload`, which will not be committed. Answers
    /// [`HostResult::Done`] also when there are none, and while a dialog
    /// blocks the page. Hosts that declare `upload`.
    UploadDiscard {
        upload: u64,
    },
    /// Accepts or dismisses the tab's open dialog. `text` answers a prompt
    /// and is ignored by other kinds; accepting a prompt with no `text`
    /// answers the default text the prompt shows. Hosts that declare
    /// `dialogs`. With no dialog open the host answers
    /// [`ErrorCode::NoDialog`].
    AnswerDialog {
        accept: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// The [`HostDialog::id`] the answer is for: with another dialog
        /// open the host answers [`ErrorCode::NoDialog`] too. Absent when
        /// the host gave none, and from an older service.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dialog: Option<u64>,
    },
    Screenshot {
        #[serde(default, skip_serializing_if = "Area::is_viewport")]
        area: Area,
    },
    Console,
    Network,
    RequestDetails {
        request: String,
    },
    ResponseBody {
        request: String,
        max_bytes: u64,
    },
    TrafficPoint,
    TrafficSince {
        since: Option<HostTrafficPoint>,
    },
    BriefTraffic,
    PickStart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        show_revealed_passwords: Option<bool>,
    },
    PickCancel,
    SetMarkers {
        markers: Vec<MarkerTarget>,
    },
    /// The element a picked element's DOM anchor names in the current
    /// document; answers [`HostResult::Found`]. Hosts that declare `anchor`.
    FindAnchor {
        anchor: String,
    },
    /// Strictly matches a DOM anchor; answers [`HostResult::AnchorMatch`].
    LookupAnchor {
        anchor: String,
    },
    /// Replace a layer named by an opaque, workspace-local decimal id.
    SetOverlay {
        layer: String,
        items: Vec<OverlayItem>,
    },
    /// Remove that layer. The host still applies the clear after its deadline.
    ClearOverlay {
        layer: String,
    },
    /// The first element in the page that matches the CSS `selector`;
    /// answers [`HostResult::Found`], with none when nothing matches and
    /// `more` when another element matches too. A
    /// selector that does not parse answers [`ErrorCode::BadRequest`].
    /// Hosts that declare `locate`.
    Locate {
        selector: String,
    },
    /// Whether the element behind `ref` is visible: attached, with a size,
    /// and not hidden by CSS; answers [`HostResult::Visible`]. Hosts that
    /// declare `locate`.
    IsVisible {
        r#ref: String,
    },
    /// The label, text and test id of the element behind `ref`; answers
    /// [`HostResult::Described`]. Hosts that declare `describe`.
    Describe {
        r#ref: String,
    },
    /// The markup of `target`, down to `depth` levels below it, and the
    /// selectors that find it; answers [`HostResult::Inspected`]. A selector
    /// that does not parse answers [`ErrorCode::BadRequest`]. `name` is the
    /// element's accessible name: the answer says whether it holds what a
    /// password field does, which the service is not told. Hosts that
    /// declare `inspect`.
    Inspect {
        target: Target,
        depth: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Wake,
    /// Shows the tab in the host's window without activating the app or
    /// taking focus from the person's frontmost app; answers once the
    /// tab's view is mounted there. Hosts that declare `select_tab`.
    SelectTab,
    /// Maps `points`, offsets in the element behind `ref` from its content
    /// box's corner (its border box's with `border`) in CSS pixels
    /// (fractions of the box with `frac`), to viewport points, and checks
    /// that each is on screen and hits the element; answers
    /// [`HostResult::Placed`] from one reading. With `scroll`, the points
    /// (with none, the element) are scrolled into view first. With no
    /// points it only reads the element's frame. A point it cannot reach
    /// answers its refusal ([`ErrorCode::OutsideBox`],
    /// [`ErrorCode::Covered`], [`ErrorCode::Transformed`],
    /// [`ErrorCode::InFrame`]). Hosts that declare `pointer`.
    Place {
        r#ref: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        points: Vec<[f64; 2]>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        border: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        frac: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        scroll: bool,
    },
    /// One native mouse event at a viewport point, in CSS pixels, sent to
    /// the tab's view; answers once the page has it. Hosts that declare
    /// `pointer`.
    Mouse {
        event: MouseEvent,
    },
    /// A person's input at a viewport point or the focus, sent once as
    /// [`Op::Drive`] sends it; answers [`HostResult::Done`],
    /// [`HostResult::Text`] or [`HostResult::Popup`]. Hosts that declare
    /// `drive`: their tabs are in no window, so the service lets an owner
    /// watch and drive them. With `undo`, the service closes what the person
    /// left open (a composition, a held button, their display's density),
    /// maybe after they went on to another tab: it is not their input. A host
    /// older than the field ignores it. Only a host that declares
    /// `drive_press` gets a `press`.
    Drive {
        input: DriveInput,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        popups: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        undo: bool,
        #[serde(default, skip_serializing_if = "Press::is_plain")]
        press: Press,
    },
    /// The tab's viewport in CSS pixels; answers [`HostResult::Viewport`].
    /// Hosts that declare `drive`.
    Viewport,
    /// Releases a held left button at the host's last pointer position, for
    /// a gesture that stopped: an HTML drag ends there without a drop.
    /// Safe to repeat, including before a tab exists on a replacement host.
    /// Hosts that declare `pointer_hold`.
    ReleasePointer,
    /// Writes `cookies` into the workspace's own cookie store and reads
    /// them back; answers [`HostResult::CookiesCopied`]. Like
    /// [`HostOp::DeleteCookies`] it names no tab (an empty `tab`), and the
    /// host finishes it before it starts a later call. Only hosts whose
    /// store is the workspace's alone, never the person's profile, declare
    /// `site_cookies`.
    CopyCookies {
        cookies: Vec<SiteCookie>,
    },
    /// Deletes the cookies under `keys`, whatever their value now; fails
    /// when one is still there after. Hosts that declare `site_cookies`.
    DeleteCookies {
        keys: Vec<SiteCookieKey>,
    },
    /// Whether an app answers the workspace's downloads and file pickers
    /// ([`Op::AttachApp`]). Names no tab. Comes first of all calls about
    /// files, and after each change. Only then may the host send
    /// [`HostEvent::AppRequested`] and [`HostEvent::FileActivity`]. Hosts
    /// that declare `downloads` or `file_picker`.
    AppsAttached {
        attached: bool,
    },
    /// `texts` about the tab, which the service is about to show; answers
    /// [`HostResult::Hidden`] with each as clients may see it, without what the
    /// tab's password fields held. The host does not tell those. It answers at
    /// once, also while the tab loads or has a dialog open, and for a tab it has
    /// not opened yet with the texts as they are: `unknown_tab` would close
    /// the tab. Hosts that declare `hide_held`.
    HideHeld {
        texts: Vec<HostText>,
    },
    /// The answer to the host's own request of that number
    /// ([`HostEvent::AppRequested`]), `refuse` also when nobody gave one.
    /// Names no tab. A request that is over takes none.
    AnswerAppRequest {
        request: u64,
        answer: AppAnswer,
    },
    /// The grant of an agent that made a call ended. What the host shows of
    /// that agent, such as its pointer, goes in every tab, and a call of its
    /// `grant` that still runs brings none of it back. Names no tab. Hosts
    /// that declare [`GRANT_ENDED`].
    GrantEnded {
        grant: String,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostTrafficPoint {
    pub log: u32,
    pub documents: u64,
    pub requests: u64,
    pub messages: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HostBriefRequest {
    pub request: NetworkRequest,
    pub number: u64,
    pub document_url: Option<SecretValue>,
    pub main_frame: bool,
}

/// Raw capture for the service, which redacts and bounds the client reply.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct HostRequestDetails {
    pub steps: Vec<HostRequestStep>,
    pub resource_type: String,
    pub mime_type: Option<String>,
    pub failure: Option<String>,
    pub started_at_ms: Option<f64>,
    pub response_ms: Option<f64>,
    pub finished_ms: Option<f64>,
    pub missed_events: bool,
}

impl std::fmt::Debug for HostRequestDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostRequestDetails([redacted])")
    }
}

/// A raw response body for the service, which redacts and bounds it. Text is
/// UTF-8; anything else is base64.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct HostResponseBody {
    pub url: String,
    pub text: Option<String>,
    pub base64: Option<String>,
    pub truncated: bool,
}

impl std::fmt::Debug for HostResponseBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostResponseBody([redacted])")
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct HostRequestStep {
    pub method: String,
    pub url: String,
    pub request_headers: Vec<(String, String)>,
    pub response_headers: Vec<(String, String)>,
    pub body: Option<HostSentBody>,
    pub status: Option<u16>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct HostSentBody {
    pub base64: Option<String>,
    pub size: Option<u64>,
    pub truncated: bool,
}

/// A file of a [`HostOp::Upload`]: its name, type (empty for none) and
/// length in bytes. Never a path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostFile {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mime: String,
    pub size: u64,
}

/// A [`HostOp::Mouse`] event, at viewport point `(x, y)`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MouseEvent {
    /// With `held`, a move with the left button down: a drag step.
    Move {
        x: f64,
        y: f64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        held: bool,
    },
    /// Presses the left button.
    Down { x: f64, y: f64 },
    /// Releases the left button.
    Up { x: f64, y: f64 },
    /// Turns the wheel by `[delta_x, delta_y]` CSS pixels.
    Wheel {
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
    },
}

impl HostOp {
    /// Whether the call changes the page or the tab set, so that running
    /// it twice may do harm: its outcome is never guessed ([`ErrorCode::OutcomeUnknown`]).
    pub fn mutates(&self) -> bool {
        matches!(
            self,
            HostOp::OpenTab { .. }
                | HostOp::CloseTab
                | HostOp::Navigate { .. }
                | HostOp::SetViewport { .. }
                | HostOp::Back
                | HostOp::Forward
                | HostOp::Reload
                | HostOp::Click { .. }
                | HostOp::Type { .. }
                | HostOp::Press { .. }
                | HostOp::KeyDown { .. }
                | HostOp::KeyUp { .. }
                | HostOp::Fill { .. }
                | HostOp::FillLogin { .. }
                | HostOp::SelectOption { .. }
                | HostOp::Paste { .. }
                | HostOp::Upload { .. }
                | HostOp::AnswerDialog { .. }
                | HostOp::Mouse { .. }
                | HostOp::Drive { .. }
                | HostOp::CopyCookies { .. }
                | HostOp::DeleteCookies { .. }
                | HostOp::SetOverlay { .. }
                | HostOp::ClearOverlay { .. }
                // A scroll may run page handlers.
                | HostOp::Place { scroll: true, .. }
        )
    }
}

/// A host's answer: what the call returned, or why it failed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum HostOutcome {
    Result(HostResult),
    Error(ErrorBody),
}

/// What a host says of the passwords it hid in a snapshot, which never leave
/// it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostHeld {
    /// Another one says that the page's password fields held something new.
    /// Nothing about them can be guessed from it.
    pub token: String,
    /// The page's address as clients may see it.
    pub url: String,
}

/// A text of [`HostOp::HideHeld`]. The kind says how the passwords in it are
/// told from other text.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "text", rename_all = "snake_case")]
pub enum HostText {
    /// The address of a page, or its host.
    Address(String),
    Title(String),
    /// Why a call failed, in which an address can be.
    Error(String),
    /// What a page says, as in a dialog or of the element a note is about.
    Page(String),
}

impl HostText {
    pub fn text(&self) -> &str {
        match self {
            Self::Address(text) | Self::Title(text) | Self::Error(text) | Self::Page(text) => text,
        }
    }
}

/// Page text is plain here; the service marks it untrusted for clients.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostResult {
    Done,
    Markers {
        drawn: Vec<String>,
        #[serde(default)]
        hidden: Vec<String>,
    },
    Snapshot {
        url: String,
        content: String,
        /// From a host that keeps the passwords it hid in `content`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        held: Option<HostHeld>,
    },
    Screenshot {
        png_base64: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        element: Option<HostElementShot>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        geometry: Option<CaptureGeometry>,
    },
    Console {
        messages: Vec<HostConsoleMessage>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        missed_events: bool,
    },
    Network {
        requests: Vec<NetworkRequest>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        missed_events: bool,
    },
    RequestDetails {
        details: Box<HostRequestDetails>,
    },
    ResponseBody {
        body: Box<HostResponseBody>,
    },
    TrafficPoint {
        point: HostTrafficPoint,
    },
    TrafficSince {
        requests: Vec<NetworkRequest>,
        now: HostTrafficPoint,
        dropped: u64,
        navigated: bool,
        missed_events: bool,
    },
    BriefTraffic {
        entries: Vec<HostBriefRequest>,
        credential_headers: BTreeMap<String, Vec<(String, SecretValue)>>,
        now: HostTrafficPoint,
        dropped: u64,
        missed_events: bool,
    },
    /// Answers [`HostOp::Wake`]: the view was rebuilt and loaded `url`.
    Reloaded {
        url: String,
    },
    /// Answers [`HostOp::FindAnchor`] and [`HostOp::Locate`]: the element's
    /// ref, or none when nothing (for an anchor: or several elements) matches.
    Found {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        r#ref: Option<String>,
        /// For [`HostOp::Locate`]: another element matches too. A host
        /// from before this field leaves it out, and the service then
        /// acts on the first match as before.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        more: bool,
    },
    /// Answers [`HostOp::LookupAnchor`].
    AnchorMatch {
        outcome: AnchorMatch,
    },
    OverlayPlacement(OverlayPlacement),
    /// Answers [`HostOp::Drive`]: the copied text, or the CSS cursor under
    /// a hover.
    Text {
        text: String,
    },
    /// Answers [`HostOp::Drive`]: the popup the input would have opened.
    Popup {
        popup: Popup,
    },
    /// Answers [`HostOp::Viewport`].
    Viewport {
        width: f64,
        height: f64,
    },
    /// Answers [`HostOp::IsVisible`].
    Visible {
        visible: bool,
    },
    /// Answers [`HostOp::Describe`]; page text, each field short.
    Described {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        test_id: Option<String>,
    },
    /// Answers [`HostOp::Inspect`]: what the engines' shared script
    /// (`crates/engine/src/inspect.js`) read, as JSON, or none when nothing
    /// matches.
    Inspected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inspected: Option<String>,
    },
    /// Answers [`HostOp::HideHeld`]: its texts, in order.
    Hidden {
        texts: Vec<String>,
    },
    /// Answers [`HostOp::Fill`]: the value the field then holds, empty for a
    /// password field.
    Filled {
        value: String,
    },
    /// Answers [`HostOp::BindLogin`]: `origin` is the page's committed
    /// origin, `site` its registrable domain and `usernames` the saved
    /// logins for that origin. `field` is the kind of field bound; a host
    /// that does not say binds only password fields. Never a password.
    LoginBound {
        binding: String,
        origin: String,
        site: String,
        usernames: Vec<String>,
        #[serde(default, skip_serializing_if = "LoginField::is_password")]
        field: LoginField,
    },
    /// Answers [`HostOp::SelectOption`]: the option the select then shows.
    Selected {
        value: String,
        label: String,
    },
    /// Answers [`HostOp::Place`]: the viewport points, and the element's
    /// frame they were mapped with: its border box `[left, top, width,
    /// height]` in the viewport, and `style`, the borders, padding and
    /// transforms its mapping rests on, as opaque text.
    Placed {
        #[serde(default)]
        points: Vec<[f64; 2]>,
        rect: [f64; 4],
        style: String,
    },
    /// Answers [`HostOp::CopyCookies`]: the keys of the cookies read back as
    /// they were given, and the names of the others.
    CookiesCopied {
        copied: Vec<SiteCookieKey>,
        #[serde(default)]
        refused: Vec<String>,
    },
}

/// Geometry sampled with a CSS-scale element screenshot. The service
/// binds it to the public tab, ref and revision to make the observation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HostElementShot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<[f64; 3]>,
    /// The CSS border box in the viewport, and the frame's opaque style
    /// signature, as in `HostResult::Placed`.
    pub rect: [f64; 4],
    pub style: String,
    /// The content box `[x, y, width, height]` inside the image.
    pub content: [f64; 4],
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HostConsoleMessage {
    pub level: Level,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// [`HostEvent::PopupRefused`] in the events of [`Role::Host`].
pub const POPUP_REFUSED: &str = "popup_refused";

/// [`HostOp::GrantEnded`] in a host's capabilities, and in the events of
/// [`Role::Host`] from a service that sends it.
pub const GRANT_ENDED: &str = "grant_ended";

/// What happened in a hosted tab's view, in order. The service turns each
/// into the matching [`Event`] and keeps the tab's URL, title and page
/// revision from them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostEvent {
    /// The host opened a tab on its own (a page's `window.open`). The
    /// event's `tab` is the id the host chose for it, which the service
    /// uses as the tab's id: a non-empty string of at most 64 bytes that
    /// is not `t` and digits (the service's own ids) and names no tab the
    /// service has. The tab's URL and title follow as [`HostEvent::Committed`]
    /// and [`HostEvent::Title`]. Hosts that never open tabs unasked do not
    /// send it. `opener` is the id of the tab whose page opened it, when the
    /// host knows; hosts before #534 omit it.
    Opened {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opener: Option<String>,
    },
    /// A new main-frame document, by anyone: an agent, the person or the
    /// page. `revision_hint` is the host's revision of it. `initiator` is
    /// [`Initiator::Person`] when the host started this navigation itself
    /// (its address bar, back, forward or reload, also in a held native
    /// tab) or the person drives the tab; history then counts the
    /// document as the person's whatever agent call runs. Older hosts
    /// omit it.
    Committed {
        url: String,
        revision_hint: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        can_go_back: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        can_go_forward: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        initiator: Option<Initiator>,
    },
    NavigationStarted {
        url: String,
    },
    NavigationFailed {
        url: String,
    },
    /// Same-document change; the revision stays. Older hosts omit history.
    UrlChanged {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        can_go_back: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        can_go_forward: Option<bool>,
    },
    Title {
        url: String,
        title: String,
    },
    LoadState {
        state: LoadState,
    },
    /// The view is on screen (`mounted`) or was torn down to save memory
    /// (`asleep`; the service sends [`HostOp::Wake`] before the next call
    /// that needs the page).
    View {
        state: ViewState,
    },
    /// The view closed (the person closed the tab).
    Closed,
    /// The pick ended on an element; `revision` is the host's. `anchor`
    /// finds the element again in a later document ([`HostOp::FindAnchor`]).
    Picked {
        r#ref: String,
        bounds: Bounds,
        revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        extend: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        in_row: bool,
    },
    PickCancelled,
    /// An element the note markers point at left the document.
    NoteAnchorLost,
    /// The page tried to open a tab that was refused. A host sends it only to
    /// a service that names [`POPUP_REFUSED`] in [`Role::Host`]: an older one
    /// ends the connection of a host whose event it cannot read.
    PopupRefused,
    /// The page opened a modal dialog. Hosts that declare `dialogs` send it
    /// before they answer the call that opened it, and answer that call
    /// with [`ErrorCode::DialogOpen`]. The service reads that answer as
    /// "this call opened the dialog" (the call ran) only when this event
    /// came while the call was in flight; when a dialog was already open
    /// before the call, or the answer says `refused`, nothing ran. Either way
    /// the service refuses later changes to the tab until
    /// [`HostEvent::DialogClosed`]. A dialog a page opens while it loads in
    /// answer to [`HostOp::OpenTab`] (or the reopen on a replacement host)
    /// is the same: the host reports `dialog_opened`, then answers the open
    /// with `dialog_open`, and the open succeeded: the tab stays, with its
    /// id, and the dialog stays on it.
    DialogOpened {
        dialog: HostDialog,
    },
    /// The dialog ended: answered by anyone, or the document went away.
    DialogClosed,
    /// The page's process ended. The tab stays, and its calls answer
    /// [`ErrorCode::PageCrashed`] until the next [`HostEvent::Committed`].
    Crashed,
    /// The page wants to save or to read a file, which the workspace's apps
    /// answer. `request` is a number the host never gives again. The host has
    /// hidden what the tab's password fields held in the texts.
    /// `by_person` says that the person acted in the tab last, as far as the
    /// host knows. [`HostOp::AnswerAppRequest`] ends it, or
    /// [`HostEvent::FileActivity`].
    AppRequested {
        request: u64,
        origin: String,
        want: AppWant,
        #[serde(default)]
        by_person: bool,
    },
    /// The page that asked went. Without an answer yet the question is over,
    /// and `refuse` follows. A download that an app said yes to goes on.
    AppRequestWithdrawn {
        request: u64,
    },
    /// What became of a download or a file picker: of the download `request`,
    /// also when it broke off before its answer, and otherwise of one that
    /// the host sent no request for. The tab of `request` may have closed.
    FileActivity {
        activity: FileActivity,
        outcome: FileOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<u64>,
    },
}

/// A dialog as a host reports it; the page's text is plain here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HostDialog {
    pub kind: DialogKind,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_prompt: Option<String>,
    /// The URL of the document that opened it, such as a cross-origin
    /// frame's; the service marks the page's text with its origin. Without
    /// it the service uses the tab's URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Tells it from the tab's other dialogs, also from one with the same
    /// text. The service sends it back with the answer
    /// ([`HostOp::AnswerDialog`]). Without it an answer can reach a dialog
    /// that replaced this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
}

/// Who started a navigation a host reports ([`HostEvent::Committed`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Initiator {
    Person,
}

/// What kind of modal dialog the page opened.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt,
    /// The page's `beforeunload` handler asked to confirm leaving.
    BeforeUnload,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ViewState {
    Mounted,
    Asleep,
}

/// What happened in the subscribed workspace, in order. Tab ids are the
/// ones the client uses; URLs and titles are page-controlled.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// Comes before the tab's first navigation event.
    TabOpened {
        tab: String,
        /// The session's identity when the tab opened (#907).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        identity: Option<SessionIdentity>,
    },
    TabClosed {
        tab: String,
    },
    /// The main frame started loading a new document.
    NavigationStarted {
        tab: String,
        url: String,
    },
    /// The main frame committed a new document: refs from before are stale.
    /// Its `load_state` starts over at `loading`.
    NavigationCommitted {
        tab: String,
        url: String,
    },
    /// A navigation ended unfinished: no document came (an HTTP 204, a
    /// download; the tab keeps its document), or the committed one stopped
    /// loading before its load event (the tab shows what loaded).
    NavigationFailed {
        tab: String,
        url: String,
    },
    /// A same-document URL or history availability change. Refs stay valid.
    UrlChanged {
        tab: String,
        url: String,
    },
    TitleChanged {
        tab: String,
        url: String,
        title: Untrusted,
    },
    /// The main document's `document.readyState`; `complete` means its
    /// navigation finished.
    LoadState {
        tab: String,
        state: LoadState,
    },
    /// A notice a response of this workspace carried, also on any other
    /// connection.
    Notice {
        notice: Notice,
    },
    /// Events were dropped for this subscriber: it read too slowly
    /// (`missed` counts them), or the service fell behind the browser
    /// (`missed` absent: the count is unknown). The next events are the
    /// newest. Read the state again (list tabs) to catch up.
    Lagged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        missed: Option<u64>,
    },
    /// The pick ([`Op::PickStart`]) ended on an element. [`Op::Click`] and
    /// [`Op::NoteCreate`] accept its ref at `revision`, even if the
    /// snapshot omits it. `bounds` is the element's box at the click.
    Picked {
        tab: String,
        r#ref: String,
        bounds: Bounds,
        revision: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        extend: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        in_row: bool,
    },
    /// The pick ended without an element: cancelled ([`Op::PickCancel`] or
    /// Escape), the page navigated, or the element could not be named.
    PickCancelled {
        tab: String,
    },
    /// An element the tab's note markers ([`Op::SetNoteMarkers`]) point at
    /// left the document, without a navigation, or one that was missing may be
    /// there now. Set the markers again to learn which notes are missing.
    NoteAnchorLost {
        tab: String,
    },
    /// The browser ended: it crashed (`crashed`) or exited while every
    /// workspace was idle. Every tab of the workspace is gone and its id
    /// retired; the next call starts a new browser.
    BrowserExited {
        crashed: bool,
    },
    /// A client took control of the tab ([`Op::Takeover`]): other clients'
    /// mutations of it answer [`ErrorCode::UnderHumanControl`].
    TakenOver {
        tab: String,
    },
    /// Control of the tab came back, by [`Op::HandBack`] or because the
    /// holder disconnected (`disconnected`). Refs issued before are stale.
    HandedBack {
        tab: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        disconnected: bool,
    },
    /// A note left the drafts or changed status. Creating a draft sends
    /// nothing, so annotating never wakes an agent before the person sends.
    NoteChanged {
        note: String,
        status: NoteStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_revision: Option<u64>,
        /// The note's tab; absent from services before #823.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab: Option<String>,
    },
    /// Linking or unlinking changed the readable groups on this tab.
    /// Refresh notes without starting a turn.
    NoteGroupChanged {
        tab: String,
    },
    /// An older reader received the text. Refresh edit availability without
    /// notifying agents of another request.
    NoteLocked {
        note: String,
    },
    /// The person's clients only: an agent got a tab from a code or lost it,
    /// so [`Note::unreached`] and [`TabEntry::shared_with`] may have changed.
    /// Older clients read this as [`Event::Unknown`].
    SharesChanged,
    /// Host subscribers only: an agent asks to join under `name`, which it
    /// chose itself. Answer with [`Op::AnswerJoin`].
    JoinRequested {
        request: u64,
        name: String,
        /// The project path the agent reported ([`Op::RequestJoin`]);
        /// client-chosen, so untrusted. Absent when it reported none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        /// It asks for its project's own space instead of this window.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        own_space: bool,
        /// Who asks: name it when asking the person.
        #[serde(default, skip_serializing_if = "JoinRole::is_agent")]
        role: JoinRole,
    },
    /// Host subscribers only: a join request ended.
    JoinEnded {
        request: u64,
        reason: JoinEnd,
    },
    /// Host subscribers only: an agent joined under `name` with no prompt:
    /// `sessions.auto_allow_join`, or a project the person approved
    /// "always" ([`JoinScope::Project`]). Revoke `grant` to end it.
    Joined {
        grant: String,
        name: String,
        /// The project the agent reported; client-chosen, so untrusted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        /// It joined its project's own space, not this window.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        own_space: bool,
    },
    /// The profile host only: an agent of `workspace` asks for the person's
    /// sign-in to `site` ([`Op::RequestSiteSignin`]). Export the site's
    /// cookies and answer with [`Op::AnswerSiteSignin`]; with `approved`,
    /// an earlier approval of that scope covers it, so export with no
    /// prompt.
    SiteSigninRequested {
        request: u64,
        workspace: String,
        site: String,
        /// The project the agent reported; client-chosen, so untrusted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approved: Option<SigninScope>,
    },
    /// The profile host only: a site sign-in request ended.
    SiteSigninEnded {
        request: u64,
        reason: JoinEnd,
    },
    /// The profile host only: the agent `name` of join grant `grant` in
    /// `workspace` asks to fill a saved login into a password, username or
    /// email field of `site` ([`Op::FillLogin`]); `field` says which (a
    /// username fill puts in the username only, the password comes with the
    /// next page). Answer with [`Op::AnswerLoginFill`],
    /// naming one of `usernames`, the saved logins for the page's origin.
    /// With `approved`, an earlier approval of that scope covers the fill,
    /// and the agent asks only because several logins are saved: the
    /// person picks one. Passwords are never in the event.
    LoginFillRequested {
        request: u64,
        workspace: String,
        grant: String,
        name: String,
        site: String,
        /// The project the agent reported; client-chosen, so untrusted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approved: Option<SigninScope>,
        usernames: Vec<String>,
        /// The kind of field to fill; a service from before username
        /// fields says none: a password.
        #[serde(default, skip_serializing_if = "LoginField::is_password")]
        field: LoginField,
    },
    /// The profile host only: a login fill request ended.
    LoginFillEnded {
        request: u64,
        reason: JoinEnd,
    },
    /// Host subscribers only: a tab opened through an approved join grant.
    /// The regular tab lifecycle still comes through `TabOpened` and `TabClosed`.
    PairedTabOpened {
        tab: String,
        grant: String,
        name: String,
    },
    /// Host subscribers only: the joined agent that opened the tab or last
    /// acted in it changed, or its grant ended (`agent` absent). A tab's
    /// close or its browser's exit sends no event of this kind.
    TabAgent {
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<TabAgent>,
    },
    /// An agent claimed the tab's notes ([`Op::NoteClaim`]), under the
    /// `holder` name its claims connection gave (client-chosen text), or
    /// the claim ended without the tab (`holder` absent): a release, or its
    /// connection closed. A tab's close or its browser's exit ends its
    /// claim with no event of this kind.
    NotesClaimed {
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder: Option<String>,
    },
    /// The tab's page opened a modal dialog, or a call just did: later
    /// changes to the tab answer [`ErrorCode::DialogOpen`] until it ends.
    /// MCP and CLI clients need not subscribe: the call that opened it
    /// answers [`Reply::DialogOpen`].
    DialogOpened {
        tab: String,
        dialog: Dialog,
    },
    /// The tab's dialog ended: answered ([`Op::AnswerDialog`] or the
    /// person), or closed by the browser.
    DialogClosed {
        tab: String,
    },
    /// An agent asked for the person on the tab ([`Op::RequestHuman`]).
    /// `detail` is the agent's text.
    HumanRequested {
        tab: String,
        request: String,
        reason: HumanReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// The tab's request for the person ended: its agent resolved it, or
    /// the person took the tab over. A tab's close or its browser's exit
    /// ends a request with no event of this kind.
    HumanRequestEnded {
        tab: String,
        request: String,
        reason: HumanRequestEnd,
    },
    /// The page in `tab` tried to open a tab that was refused.
    /// Older clients read this as [`Event::Unknown`].
    PopupRefused {
        tab: String,
    },
    /// Only on a connection registered with [`Op::AttachApp`].
    AppRequested {
        request: u64,
        tab: String,
        origin: String,
        want: AppWant,
        expires_in_ms: u64,
        /// Whether a person had the tab when its page asked. A service that
        /// leaves it out sends no [`Event::AppDownloadEnded`] either.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by_person: Option<bool>,
    },
    /// Only on a connection registered with [`Op::AttachApp`].
    AppRequestEnded {
        request: u64,
        reason: AppRequestEnd,
    },
    /// A download that an app approved is over: it is where the answer put
    /// it, or it failed. Comes once for each. Only on a connection registered
    /// with [`Op::AttachApp`]. Older clients read this as [`Event::Unknown`].
    AppDownloadEnded {
        request: u64,
        saved: bool,
    },
    /// A download or picker was refused, or an approved download finished.
    FileActivity {
        tab: String,
        activity: FileActivity,
        outcome: FileOutcome,
    },
    /// An event this client does not know yet, from a newer service.
    #[serde(other)]
    Unknown,
}

/// The most characters [`Op::RequestHuman`]'s `detail` may have.
pub const HUMAN_DETAIL_MAX: usize = 200;

/// Why an agent asks for the person ([`Op::RequestHuman`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HumanReason {
    Login,
    Captcha,
    Confirm,
    Other,
    /// A reason this client does not know yet, from a newer service.
    #[serde(other)]
    Unknown,
}

/// Why a request for the person ended ([`Event::HumanRequestEnded`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HumanRequestEnd {
    /// Its agent called [`Op::RequestHuman`] with `resolved`.
    Resolved,
    /// The person took the tab over ([`Op::Takeover`]).
    TakenOver,
    #[serde(other)]
    Unknown,
}

/// An open request for the person, as [`SessionInfo`] lists it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HumanRequestInfo {
    pub tab: String,
    pub request: String,
    pub reason: HumanReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Unix milliseconds.
    pub since_ms: u64,
}

/// A modal dialog the page opened. `message` and `default_prompt` are the
/// page's text, so untrusted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Dialog {
    pub kind: DialogKind,
    pub message: Untrusted,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_prompt: Option<Untrusted>,
}

/// The current dialog of a watched tab. The ID distinguishes consecutive
/// dialogs even when their page text is identical.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WatchedDialog {
    pub id: u64,
    pub dialog: Dialog,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WatchedDialogAnswer {
    pub id: u64,
    pub accept: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// A box in viewport CSS pixels, unless the field holding it says
/// otherwise.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoadState {
    Loading,
    Interactive,
    Complete,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Notice {
    /// A tab's file activity, with no local filename or path.
    FileActivity {
        tab: String,
        activity: FileActivity,
        outcome: FileOutcome,
    },
    /// The tab had been unloaded and was loaded again at `url`
    /// before this call ran. Its page state (form input, scroll, script
    /// state, history) is gone and refs from before are stale; console and
    /// network entries recorded before the unload are kept.
    Reloaded { tab: String, url: String },
    /// The browser had exited after every workspace was idle, and this
    /// call started a new one. The workspace's tabs, cookies and storage
    /// are gone. New tabs never reuse old addresses.
    Restarted,
    /// A notice this client does not know yet, from a newer service.
    #[serde(other)]
    Unknown,
}

/// What a token grants. An owner token only creates workspaces; it cannot
/// open pages. A workspace token, or a grant a person approved, reaches
/// exactly one workspace as an agent. A host token reaches the same
/// workspace for the person: only it can attach as the workspace's host,
/// take a tab over, and admit or revoke agents. A feature's grant reaches
/// one workspace's tabs as the feature ([`JoinRole::Feature`]). An app's
/// grant also watches and drives those tabs ([`JoinRole::App`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Role {
    Owner,
    Workspace {
        workspace: String,
    },
    Host {
        workspace: String,
        /// The [`HostEvent`] kinds the service reads that not every version
        /// does, such as [`POPUP_REFUSED`], and [`GRANT_ENDED`]. Only on a
        /// host's connection.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        events: Vec<String>,
    },
    Feature {
        workspace: String,
    },
    App {
        workspace: String,
    },
    /// An agent admitted to one shared tab and its descendants.
    Tab {
        workspace: String,
        tab: String,
    },
    /// A connection that sent [`ClientMessage::Pair`].
    Pairing,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Owner only. An absent `engine` selects WebKit on macOS and Chromium
    /// elsewhere. `hosted` gives the client a token for connecting its own
    /// host ([`ClientMessage::HostHello`]).
    CreateWorkspace {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine: Option<WorkspaceEngine>,
        /// Who made it; absent: [`Provenance::Explicit`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<Provenance>,
        /// The harness session this workspace belongs to (#926), as the MCP
        /// server derives it. While a workspace with this key is active or
        /// settled, creating another answers [`Reply::Resumed`] for it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_key: Option<String>,
        /// How long to wait in line, in milliseconds, up to
        /// [`MAX_SESSION_WAIT`], while the service is at its limit of
        /// sessions or memory (#628). Absent, or once the wait is over, it
        /// answers [`ErrorCode::OverBudget`]. Hanging up, or cancelling the
        /// request on a [`v4`] connection, leaves the line. A `hosted`
        /// workspace never waits. A service from before #628 has no limits
        /// and ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_ms: Option<u64>,
        /// Show revealed password fields in snapshot replies for this workspace.
        /// Absent or false keeps them hidden. Use only with test accounts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        show_revealed_passwords: Option<bool>,
    },
    /// Owner only: a `hosted` workspace for tabs the app lends to the service,
    /// answered like [`Op::CreateWorkspace`] (#566). The tabs stay the app's
    /// own: ending the workspace leaves them open. It ends at once when its
    /// host's connection does, and takes no other host after. A separate
    /// operation, so a service from before it refuses it instead of making a
    /// workspace that closes its tabs.
    CreateLentWorkspace {},
    /// Owner only: a `chromium` workspace for tabs of the person's own,
    /// answered like [`Op::CreateWorkspace`] with an empty `token` (#1049):
    /// no agent has one, may join it or gets a tab of it shared. Its cookies
    /// and site storage stay on disk when it ends, for the next one. There
    /// is one at a time: a new one ends the last at once, or answers
    /// [`ErrorCode::Busy`] while a client is connected with that one's host
    /// token. A separate operation, so a service from before it refuses it
    /// instead of making a workspace that forgets.
    CreatePersonWorkspace {},
    /// Owner only: a private test workspace for an unattended client
    /// (#610), answered like [`Op::CreateWorkspace`] (`mcp_auto`, so it ends
    /// once settled for a while). Never hosted; its agents can never ask for
    /// the person ([`Op::RequestHuman`]), a site sign-in
    /// ([`Op::RequestSiteSignin`]) or a saved login ([`Op::FillLogin`]),
    /// and its host token cannot make it joinable or share a tab. Its
    /// `session_key` names only private test workspaces on the same
    /// `engine`, so it never resumes another session. A separate operation,
    /// so a service from before it refuses it instead of making an
    /// ordinary workspace.
    CreatePrivateWorkspace {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine: Option<WorkspaceEngine>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_key: Option<String>,
        /// As in [`Op::CreateWorkspace`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_ms: Option<u64>,
    },
    /// Owner only: the active or settled workspace made with `session_key`,
    /// with one more agent token; earlier ones keep working (#926). An unknown,
    /// ending or closed one is `unknown_session`.
    ResumeSession {
        session_key: String,
    },
    /// Owner only. The service's effective settings and where each came
    /// from ([`settings`]).
    Settings,
    /// Owner only: what the browser and each session cost now, as
    /// [`Reply::Stats`]. Takes about a second, the CPU sample. Never starts
    /// the browser, loads a tab or wakes one.
    Stats,
    /// Owner only: every workspace, as a [`SessionInfo`]. Settled
    /// sessions live in the service's memory only: a restart of the
    /// service ends them, with their cookies and storage.
    ListSessions,
    /// Owner only: the requests for a workspace that wait in line
    /// (`wait_ms` of [`Op::CreateWorkspace`]), as [`Reply::Waiting`].
    ListWaiting,
    /// Owner only: one session's open tabs as [`Reply::Tabs`], in the
    /// order they were opened. Does not start or wake its browser.
    ListSessionTabs {
        session: String,
    },
    /// Owner only: the UTC days with journal entries for each session.
    JournalList,
    /// Owner only: a page of one session's journal, oldest first.
    JournalShow {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<JournalCursor>,
    },
    /// Owner only: saves the retained events of `session` from event id
    /// `from` to `to`, both included, as the workflow `name` in the
    /// service's `workflows` directory, and answers [`Reply::JournalSaved`].
    /// An event that cannot be replayed (see [`SAVED_WORKFLOW_VERSION`]) or a
    /// missing or misordered id is `bad_request`. `name` is 1 to 64 of
    /// `a-z`, `0-9`, `_` and `-`, not starting with `_` or `-`; a saved
    /// workflow of that name is kept unless `force`.
    JournalSave {
        session: String,
        from: String,
        to: String,
        name: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        force: bool,
    },
    /// Owner only, never over MCP: history entries, newest first, as
    /// [`Reply::History`]. With `text`, only entries whose URL or title
    /// contains it, ignoring case. At most `limit` (default 100, at most
    /// 1000).
    HistoryList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    /// Owner only: removes the history entries with these ids; unknown
    /// ids are skipped. Answers [`Reply::Done`].
    HistoryDelete {
        ids: Vec<String>,
    },
    /// Owner only: removes every history entry, or with `since` (Unix
    /// milliseconds) those visited then or later, such as the last hour.
    /// Answers [`Reply::Done`].
    HistoryClear {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<u64>,
    },
    /// A workspace connection says who it is (#907): its fields are stored
    /// on the session as reported, and the pid is checked against the
    /// socket peer. Any other field, such as a color or glyph, is ignored.
    /// Answers [`Reply::Done`].
    ReportContext {
        #[serde(flatten)]
        context: AgentContext,
    },
    /// Owner only: puts the session in [`SessionState::Ending`]. Ten seconds
    /// later its tabs and context close, its tokens stop working and its
    /// open connections close, unless [`Op::CancelEnd`] came first.
    ///
    /// Ending a project's own space ([`SessionInfo::space`]) deletes its
    /// logins and tabs for good, so it needs `delete_space`, which a client
    /// sends once the person confirmed. Without it the service answers
    /// [`ErrorCode::BadRequest`], saying what would be lost.
    EndSession {
        id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        delete_space: bool,
    },
    /// Owner only: a session that is ending works on as before.
    CancelEnd {
        id: String,
    },
    /// Host only. The session machine's local development servers.
    ListDevServers,
    /// Owner only: the registered browser app, as [`Reply::BrowserApp`].
    GetBrowserApp,
    /// Owner only: from now on `app` shows the agents' visible windows and
    /// hosts new WebKit workspaces; `None` goes back to Clast Browser. Kept
    /// across restarts of the service. A workspace stays with the app that
    /// holds its site data. A program that does not exist, or a path that is
    /// not absolute, is [`ErrorCode::BadRequest`].
    SetBrowserApp {
        app: Option<BrowserApp>,
    },
    /// Owner only: a [`SessionState::Settled`] session is active again. Its
    /// tabs load their last URLs on their next use, with the cookies and
    /// storage they had; unsaved form input is gone. An agent connecting
    /// with the session's token revives it too.
    ReviveSession {
        id: String,
    },
    OpenTab {
        url: Option<String>,
    },
    TabInfo {
        tab: String,
    },
    /// The workspace's open tabs, in the order they were opened.
    ListTabs,
    /// Ask which capabilities the workspace supports. Only the owner may
    /// name a session. A hosted workspace needs a connected host.
    WorkspaceCapabilities {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
    },
    /// How many of the workspace's tabs are loaded, against its cap.
    Usage,
    /// Closes the tab. Its id is never reused.
    CloseTab {
        tab: String,
    },
    Navigate {
        tab: String,
        url: String,
    },
    /// Host only: sends `tab` to `url`, an address as for
    /// [`DriveInput::Navigate`], as its person would, and like that does not
    /// wait for the page. Nobody has to drive the tab, and whoever drives
    /// another keeps it. [`ErrorCode::UnderHumanControl`] means that the
    /// browser was not told to go there; no later takeover ends the load.
    StartLoad {
        tab: String,
        url: String,
    },
    /// Set an explicit viewport, or pass null to return to automatic sizing.
    SetViewport {
        tab: String,
        #[serde(deserialize_with = "Deserialize::deserialize")]
        viewport: Option<Viewport>,
    },
    /// Set or clear the tab's color scheme and reduced motion overrides.
    EmulateMedia {
        tab: String,
        #[serde(flatten)]
        features: MediaFeatures,
    },
    /// Accepts self-signed certificates of `host`, on any port, in this
    /// workspace: this machine's own, named exactly, over loopback. Only in
    /// a private test workspace: elsewhere [`ErrorCode::Forbidden`]. The
    /// reply is [`Reply::CertificateHosts`].
    AddCertificateHost {
        host: String,
    },
    /// Stops accepting them for `host`, or for every host. A connection
    /// that is still open stays usable until it closes.
    RemoveCertificateHosts {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    /// The hosts whose self-signed certificates this workspace accepts.
    ListCertificateHosts,
    /// Set or clear the tab's touch input and user agent (#622). A `preset`
    /// from [`VIEWPORT_PRESETS`] also sets the size, and what `device` leaves
    /// out ([`DeviceEmulation::with_preset`]).
    EmulateDevice {
        tab: String,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        preset: Option<String>,
        #[serde(flatten)]
        device: DeviceEmulation,
    },
    /// Puts the tab offline, on a slow connection or back online (#623), in
    /// place of what it was on. Only in a private test workspace: elsewhere
    /// [`ErrorCode::Forbidden`]. Conditions that cannot be
    /// ([`NetworkConditions::checked`]) are refused and change nothing.
    EmulateNetwork {
        tab: String,
        #[serde(flatten)]
        network: NetworkConditions,
    },
    /// Adds what the tab's next documents start with ([`SetupItem`]), or
    /// sets a cookie in the workspace. Only in a private test workspace:
    /// elsewhere [`ErrorCode::Forbidden`]. The reply is
    /// [`Reply::TestSetup`]. Chromium only: other engines answer
    /// [`ErrorCode::Unsupported`].
    AddTestSetup {
        tab: String,
        item: SetupItem,
    },
    /// Removes the waiting item `id`, or all of the tab's. What was written
    /// already stays.
    RemoveTestSetup {
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// What waits for the tab's next documents.
    ListTestSetup {
        tab: String,
    },
    Back {
        tab: String,
    },
    Forward {
        tab: String,
    },
    Reload {
        tab: String,
    },
    Stop {
        tab: String,
    },
    /// The tab's accessibility tree; `scope` makes it smaller.
    Snapshot {
        tab: String,
        #[serde(flatten)]
        scope: SnapshotScope,
    },
    /// Checks the page and its frames for elements without an accessible
    /// name; reads only. Its refs work like a snapshot's. Chromium only:
    /// other engines answer [`ErrorCode::Unsupported`].
    CheckAccessibility {
        tab: String,
    },
    /// The HTML of one element and the selectors that find it; reads only.
    /// A selector names the first match in the document, or else in an open
    /// shadow root or a same-origin frame, and answers
    /// [`ErrorCode::NoMatch`] when there is none. `depth` levels below the
    /// element are shown (3, at most 24), and `max_bytes` of HTML (8 KiB, at
    /// most 256 KiB). Credentials read [`REDACTED`].
    Inspect {
        tab: String,
        target: Target,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        depth: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
    },
    Click {
        tab: String,
        r#ref: String,
    },
    Type {
        tab: String,
        r#ref: String,
        text: String,
    },
    /// Presses `key` in the focused element, after focusing `ref` when
    /// given, as a person's keyboard would. `key` is a key or a chord such
    /// as `Enter`, `Shift+Tab` or `Mod+A`: modifiers `Alt`, `Control`,
    /// `Meta`, `Shift` and `Mod` (⌘ on macOS, Ctrl elsewhere), then a
    /// letter, a digit or a named key. An unknown name is a
    /// [`ErrorCode::BadRequest`].
    Press {
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        r#ref: Option<String>,
        key: String,
    },
    /// Focuses the text field, selects all of it and replaces it with
    /// `text`. Answers [`Reply::Filled`] with the value the field then holds,
    /// empty for a password field.
    Fill {
        tab: String,
        r#ref: String,
        text: String,
    },
    /// Fills a saved login into the password field behind `ref`, or only
    /// its username into a username or email field (the first step of an
    /// identifier-first sign-in), for an agent joined by a grant to a
    /// profile window. The person's Keychain holds the password and the
    /// host fills it: the service, the reply, the journal and events never
    /// see it. The host binds the field, its origin and the document
    /// revision first; when no earlier [`SigninScope`] approval covers the
    /// site, or several logins are saved and none was chosen before, the
    /// profile host asks the person ([`Event::LoginFillRequested`]) and the
    /// reply waits, at most 60 s. The service remembers the login chosen
    /// per grant and site while the grant lives, so a covered fill of
    /// either field kind uses it with no prompt while it is still saved.
    /// The host rechecks just before filling, so a page that navigated or
    /// replaced the field meanwhile answers [`ErrorCode::StaleRef`] and
    /// nothing is filled. Answers [`Reply::LoginFilled`], else
    /// [`ErrorCode::NoSavedLogin`], [`ErrorCode::NotInteractable`],
    /// [`ErrorCode::HostUnavailable`] (no profile host), [`ErrorCode::HostGone`],
    /// [`ErrorCode::SigninDenied`] or [`ErrorCode::SigninTimeout`]. Any
    /// connection but a join grant's, or a window that is not the profile's,
    /// answers [`ErrorCode::Forbidden`].
    FillLogin {
        tab: String,
        r#ref: String,
    },
    /// Selects one option of a `<select>`: the first whose value is
    /// `option`, or else the first whose label is. The page gets `input`
    /// and `change` events. Answers [`Reply::Selected`]. No such option, a
    /// disabled one, or an element that is not a select is
    /// [`ErrorCode::NotInteractable`].
    SelectOption {
        tab: String,
        r#ref: String,
        option: String,
    },
    /// Pastes `text` into the focused element, after focusing `ref` when
    /// given: the page gets a `paste` event carrying `text`, and unless it
    /// cancels it, `text` is inserted as typed text. The person's system
    /// clipboard is never read or written.
    Paste {
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        r#ref: Option<String>,
        text: String,
    },
    /// Starts staging one file for [`Op::Upload`]: `name` is its file name
    /// (no path separators), `mime` its type (empty for none), `size` its
    /// length in bytes, at most [`MAX_UPLOAD_BYTES`]. Answers
    /// [`Reply::UploadStarted`] with the id the chunks and the commit name.
    /// The bytes follow in [`Op::UploadChunk`]s, because one message holds
    /// at most 1 MiB. The upload belongs to this connection, and is
    /// discarded when it closes or five minutes after it started unless
    /// committed first ([`ErrorCode::UnknownUpload`] afterwards). The service
    /// never reads a file a client names: the client sends the contents.
    UploadStart {
        name: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        mime: String,
        size: u64,
    },
    /// The next bytes of a staged upload, base64 in `data`, at most
    /// [`MAX_UPLOAD_CHUNK`] bytes before encoding. `offset` must be the
    /// count received so far, so a client that lost a reply can resend
    /// from [`Reply::UploadReceived`]'s count. Answers that count.
    UploadChunk {
        upload: String,
        offset: u64,
        data: String,
    },
    /// Sets the file input behind `ref` to the fully staged `uploads`, in
    /// order, with the page's `input` and `change` events. More than one
    /// needs a `multiple` input. Only the connection that started them may
    /// commit them. A call that fails keeps them staged for a retry; one
    /// that succeeds uses them up. An element that is not an enabled file
    /// input is [`ErrorCode::NotInteractable`].
    Upload {
        tab: String,
        r#ref: String,
        uploads: Vec<String>,
    },
    /// Discards this connection's staged `uploads`, freeing their room
    /// before they expire. Unknown ids and other connections' are ignored.
    UploadDiscard {
        uploads: Vec<String>,
    },
    /// Mouse input at points inside the element behind `ref`, named in its
    /// own frame (#817): `origin` picks its content box (the drawing area
    /// of a canvas) or its border box, `unit` CSS pixels or fractions of
    /// that box. The service reads the element's geometry when it
    /// dispatches, scrolls the point into view, maps it to the viewport
    /// and checks that the element is what the pointer hits there. A point
    /// it cannot reach is refused before any event: [`ErrorCode::OutsideBox`],
    /// [`ErrorCode::Covered`] (naming the covering element),
    /// [`ErrorCode::Transformed`] or [`ErrorCode::InFrame`]. With
    /// `observation` (from [`ElementShot::observation`] of a screenshot of
    /// the same ref), the points were read from that image: when the
    /// element's frame no longer matches it (resized, new padding, another
    /// page revision, another ref), the call fails with
    /// [`ErrorCode::GeometryChanged`] before any event. Answers
    /// [`Reply::Pointed`].
    Pointer {
        tab: String,
        r#ref: String,
        gesture: Gesture,
        #[serde(default, skip_serializing_if = "Origin::is_content")]
        origin: Origin,
        #[serde(default, skip_serializing_if = "Unit::is_px")]
        unit: Unit,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observation: Option<String>,
    },
    /// Accepts or dismisses the tab's open dialog ([`Reply::DialogOpen`]);
    /// `text` answers a prompt and is ignored by other kinds, and accepting
    /// a prompt without `text` keeps the default text it shows. Answers
    /// [`Reply::Done`], or [`ErrorCode::NoDialog`] when none is open. The
    /// only change the tab accepts while a dialog is open.
    AnswerDialog {
        tab: String,
        accept: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// Presses one key and leaves it down (#813). `key` is a single key as
    /// [`Op::Press`] names them, or a modifier: `Alt`, `Control`, `Meta`,
    /// `Shift`. The connection then owns the tab's input until its last
    /// held key goes up ([`Op::KeyUp`]): other connections' input answers
    /// [`ErrorCode::InputBusy`]. A key held with no input for 30 seconds,
    /// or by a connection that closes, is released. A key already held, or
    /// one that with the held modifiers makes a chord `press` refuses, is a
    /// [`ErrorCode::BadRequest`].
    KeyDown {
        tab: String,
        key: String,
    },
    /// Releases a key this connection holds with [`Op::KeyDown`]. A key it
    /// does not hold is a [`ErrorCode::BadRequest`].
    KeyUp {
        tab: String,
        key: String,
    },
    /// Asks the host app to show the tab in its window (hosted workspaces,
    /// #813). Input to a tab does not need it.
    /// The app is never activated and the person's frontmost app keeps
    /// focus. Answers [`Reply::Done`] once the tab's view is mounted.
    /// Refused with [`ErrorCode::UnderHumanControl`] while the person holds
    /// a lease on a tab of the workspace, and with
    /// [`ErrorCode::PickerActive`] while a picker is armed in one.
    SelectTab {
        tab: String,
    },
    /// PNG of part of the tab; the viewport when `area` is absent.
    Screenshot {
        tab: String,
        #[serde(default, skip_serializing_if = "Area::is_viewport")]
        area: Area,
    },
    /// Console messages and uncaught exceptions, oldest first.
    Console {
        tab: String,
        /// Only messages at this level or above.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_level: Option<Level>,
    },
    /// Requests the tab made, in the order they started.
    Network {
        tab: String,
        /// Only requests whose URL, as the reply shows it, contains this
        /// text: a redacted value cannot be searched for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url_contains: Option<String>,
        /// Only requests that got no response or an HTTP status of 400 or more.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        failed_only: bool,
        /// Only what started after this point, and the WebSockets and event
        /// streams that had messages after it: a [`NetworkLog::cursor`], or
        /// the action id of a change in this tab, for the moment before it
        /// ran. After, not caused by. One that names no point in what the
        /// tab records now answers [`ErrorCode::UnknownCursor`]. Chromium
        /// only: other engines answer [`ErrorCode::Unsupported`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<String>,
    },
    /// The newest messages of a WebSocket or an event stream from
    /// [`Op::Network`]: at most `limit` of them and `max_bytes` of text (the
    /// service's defaults and caps apply), only those after `since` if
    /// given, as in [`Op::Network`]. Credentials read [`REDACTED`]. Chromium
    /// only: other engines answer [`ErrorCode::Unsupported`].
    NetworkMessages {
        tab: String,
        request: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
    },
    /// The body of one response from [`Op::Network`], cut to `max_bytes`
    /// (the service's default and cap apply).
    ResponseBody {
        tab: String,
        request: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
    },
    /// What one request from [`Op::Network`] sent and got back, except the
    /// response body. Each request body is cut to `max_bytes` (the service
    /// keeps the first 64 KiB). Credentials read [`REDACTED`]. Chromium
    /// only: other engines answer [`ErrorCode::Unsupported`].
    RequestDetails {
        tab: String,
        request: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
    },
    /// Adds a rule that answers, stops or changes requests of the tab
    /// ([`RequestRule`]), tried before those it has. Rules stay until
    /// removed or the tab closes, and reach no other tab. Only in a private
    /// test workspace: elsewhere [`ErrorCode::Forbidden`]. The reply is
    /// [`Reply::RequestRules`].
    AddRequestRule {
        tab: String,
        rule: RequestRule,
    },
    /// Removes the rule `id`, or all of the tab's rules.
    RemoveRequestRules {
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// The tab's request rules, in the order they are tried.
    ListRequestRules {
        tab: String,
    },
    /// The scripts of the tab's page: their list, places that match a
    /// search, or part of one's source, as `query` asks. The page is not
    /// paused and nothing is loaded for it. Credentials read [`REDACTED`].
    /// Chromium only: other engines answer [`ErrorCode::Unsupported`].
    Scripts {
        tab: String,
        #[serde(default)]
        query: ScriptsQuery,
    },
    /// Evaluate JavaScript in the current page of a private test tab.
    RunPageScript {
        tab: String,
        source: SecretValue,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        timeout_ms: Option<u64>,
    },
    /// Structural evidence for the origin of `tab` in the asking session.
    SiteBrief {
        tab: String,
    },
    /// Starts a performance trace of the tab. One trace runs in the whole
    /// browser at a time; another start answers [`ErrorCode::Busy`] until it
    /// stops or its tab closes. Chromium only: other engines answer
    /// [`ErrorCode::Unsupported`].
    #[serde(rename = "chromium.trace_start")]
    ChromiumTraceStart {
        tab: String,
    },
    /// Stops the tab's trace and summarizes it; the raw trace goes to a
    /// file on the service's machine.
    #[serde(rename = "chromium.trace_stop")]
    ChromiumTraceStop {
        tab: String,
    },
    /// Starts recording the tab as a video. One recording per tab; another
    /// start answers [`ErrorCode::Busy`]. Closing the tab discards it.
    /// Chromium only.
    #[serde(rename = "chromium.record_start")]
    ChromiumRecordStart {
        tab: String,
    },
    /// Stops the tab's recording; the video goes to a file on the service's
    /// machine.
    #[serde(rename = "chromium.record_stop")]
    ChromiumRecordStop {
        tab: String,
    },
    /// Runs `steps` on the tab in order and stops at the first that fails,
    /// unless that step is optional. The reply says which step failed and
    /// which did not run, or that all passed, with the tab's final state,
    /// the text extract steps read, and handles to evidence captured at the
    /// end. A workflow has [`WORKFLOW_DEADLINE_MS`] in all.
    ///
    /// `secrets` names values a `type`, `fill` or `paste` step sends with
    /// `"secret": name` instead of `"text"`. The service substitutes them
    /// itself and, once a workflow names any, replaces each value with
    /// [`SECRET_MARK`] in its report, its evidence, and the workspace's
    /// events while it runs; it then captures no screenshot.
    Workflow {
        tab: String,
        steps: Vec<WorkflowStep>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        secrets: BTreeMap<String, SecretValue>,
    },
    /// Owner only, like [`Op::JournalSave`], as a saved workflow holds URLs
    /// and actions of another session. Runs the workflow saved as `name` in
    /// workspace `session` on `tab` (a new tab when absent; the report's
    /// `tab` names it), as [`Op::Workflow`] would, and answers
    /// [`Reply::Workflow`]. `vars`
    /// gives each `value_N` variable its text and `secrets` each `secret_N`
    /// its value; a name the saved workflow does not list is `bad_request`
    /// before any step runs, but a variable it lists and the call omits
    /// stops the run at the first step that needs it, `bad_request`. Each
    /// element step tries its saved candidates in order and stops without
    /// input when the ones that match one element each name different
    /// elements, or none match one; a step's saved post-condition must hold
    /// before the next step.
    RunSaved {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab: Option<String>,
        name: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        vars: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        secrets: BTreeMap<String, SecretValue>,
    },
    /// What became of the change the caller sent with `action` (see
    /// [`ClientMessage::Request`]) in the last [`RECEIPT_TTL_MS`]: answers
    /// [`Reply::Receipt`], with [`ReceiptState::NotFound`] for an id this
    /// workspace never received in that time. Any connection of the
    /// workspace may ask.
    Receipt {
        action: String,
    },
    /// Evidence a [`Op::Workflow`] of this workspace captured: a
    /// [`Reply::Snapshot`] or a [`Reply::Screenshot`]. Handles expire with
    /// the workspace's browser context, and another workspace's handle
    /// answers [`ErrorCode::UnknownEvidence`].
    ///
    /// The owner token names the workspace in `session` to read the evidence
    /// of a replay it ran ([`Op::RunSaved`]); a workspace token that sends
    /// one is `forbidden`.
    Evidence {
        handle: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
    },
    /// Starts picking an element on the tab: the page shows a hover
    /// highlight, a click picks the element under the pointer (the page
    /// never sees it) and Escape cancels. Answers [`Reply::Done`] at once;
    /// the result is one [`Event::Picked`] or [`Event::PickCancelled`] on a
    /// [`Op::Subscribe`] stream. One pick per tab: another start answers
    /// [`ErrorCode::Busy`]. The overlay leaves nothing in the page after
    /// it. A drag running in the tab stops first, as on [`Op::Takeover`].
    PickStart {
        tab: String,
    },
    /// Ends the tab's pick like Escape; does nothing when none runs.
    PickCancel {
        tab: String,
    },
    /// Saves the DOM anchor of a picked ref at the tab's current revision.
    /// Answers [`Reply::Anchor`], or [`ErrorCode::UnknownRef`] when the ref
    /// has no anchor at this revision.
    PickedAnchor {
        tab: String,
        r#ref: String,
    },
    /// Looks up an anchor on the tab. Answers [`Reply::AnchorLookup`].
    LookupAnchor {
        tab: String,
        anchor: ElementAnchor,
    },
    /// Replaces the calling grant's overlay on this tab.
    SetOverlay {
        tab: String,
        revision: u64,
        items: Vec<OverlayItem>,
    },
    /// Removes the calling grant's overlay on this tab.
    ClearOverlay {
        tab: String,
    },
    /// Turns this connection into the workspace's event stream: after the
    /// [`Reply::Done`], the service sends only [`ServerMessage::Event`]s,
    /// from that point on, and closes the connection when the client sends
    /// anything more. Events never cross workspaces. A subscriber that
    /// reads too slowly misses events and gets [`Event::Lagged`]; it never
    /// holds up the service.
    Subscribe,
    /// The owner or the session's app grant opens a live view of a session's
    /// headless tab (#9). After the [`Reply::Done`], the service sends the
    /// tab's viewport as [`ServerMessage::Frame`]s at `view.watch_fps`, a
    /// frame only when the page changed since the last one; while the tab
    /// is driven ([`Op::Drive`]), its frame stream at `view.drive_fps`. A frame the
    /// client has not read yet is replaced by a newer one, never queued
    /// behind it. The client sending anything, or hanging up, unwatches.
    /// The tab closing ends the stream with one [`ServerMessage::WatchEnded`].
    /// It is the same tab: the agent keeps working in it, and the watched
    /// session does not settle. A hosted session is already visible in its
    /// app and answers [`ErrorCode::Unsupported`].
    Watch {
        session: String,
        tab: String,
    },
    /// For the owner or the session's app grant. Without a reference,
    /// pick a target in a watched tab.
    /// With one, read a single visible crop without moving the page.
    WatchClip {
        session: String,
        tab: String,
        reference: Option<String>,
    },
    /// Gives this connection control of the tab, for a person to drive it
    /// (the shell sends it). Until the hand-back, other connections'
    /// mutations (navigate, history moves, stop, click, type, close) answer
    /// [`ErrorCode::UnderHumanControl`], and a running workflow stops at its
    /// next step with that error; reads still work. A call already running
    /// when control is taken finishes, except a drag: it stops after the
    /// event in flight and releases the button before the lease starts
    /// ([`ErrorCode::Interrupted`]). Taking a tab another connection holds
    /// answers [`ErrorCode::UnderHumanControl`]; taking it again is a no-op.
    Takeover {
        tab: String,
    },
    /// Gives control of the tab back: refs issued before are stale, and
    /// [`Event::HandedBack`] follows. Closing the connection hands back
    /// every tab it holds. A tab nobody holds is a no-op.
    HandBack {
        tab: String,
    },
    /// The owner or the session's app grant drives a headless tab from its watch
    /// (#10). When this connection does not hold the tab yet, it takes the
    /// tab over first as [`Op::Takeover`] does: an agent's call already
    /// running finishes, a drag stops ([`ErrorCode::Interrupted`]), and
    /// [`Event::TakenOver`] follows. Then `input` reaches the page once, at
    /// viewport CSS pixels. One tab per machine is driven: a drive of
    /// another tab hands the earlier one back first. An app drive answers
    /// [`ErrorCode::Busy`] while another connection drives. A tab another
    /// connection holds answers [`ErrorCode::UnderHumanControl`]. While driven, a watch of the tab
    /// sends Chromium's frame stream at `view.drive_fps`. Closing this
    /// connection hands the tab back ([`Event::HandedBack`],
    /// `disconnected`). An engine without drive input answers
    /// [`ErrorCode::Unsupported`]. Answers [`Reply::Done`], or
    /// [`Reply::Copied`] for [`DriveInput::Copy`] and [`Reply::Cursor`] for
    /// a hover. With `popups`, from a client that shows popups itself
    /// (#15), a press on a `<select>` or a color input, whose own popup
    /// Chromium would draw in no frame, keeps it closed and answers
    /// [`Reply::Popup`], and a date or time field keeps its picker closed.
    /// Without, popups open in the page as before; a service older than
    /// the field ignores it. `press` says with which button and keys a press
    /// was made; a service older than the field takes a plain left one.
    Drive {
        session: String,
        tab: String,
        input: DriveInput,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        popups: bool,
        #[serde(default, skip_serializing_if = "Press::is_plain")]
        press: Press,
    },
    /// The owner or the session's app grant ends its [`Op::Drive`] of the tab as
    /// [`Op::HandBack`] does: refs issued before are stale, and the watch
    /// returns to `view.watch_fps`. A tab nobody holds is a no-op; one
    /// another connection holds answers [`ErrorCode::UnderHumanControl`].
    DriveEnd {
        session: String,
        tab: String,
    },
    /// The owner or the session's app grant reads the current dialog,
    /// including one opened before watching. Only the driver may answer.
    /// A closed or replaced ID answers [`ErrorCode::NoDialog`].
    WatchedDialog {
        session: String,
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer: Option<WatchedDialogAnswer>,
    },
    /// Owner only: registers this connection as the profile host, the app
    /// whose windows share the person's one persistent browser profile.
    /// Answers [`Reply::Profile`] and then keeps the connection open: the
    /// registration lasts as long as it does, whatever windows the app has
    /// (none, in the menu bar). The service holds one profile host at a
    /// time; a second `attach_profile` while one is registered answers
    /// [`ErrorCode::HostTaken`]. A workspace token answers
    /// [`ErrorCode::Forbidden`]. The connection then carries
    /// [`Event::SiteSigninRequested`] and [`Event::SiteSigninEnded`], and
    /// [`Event::LoginFillRequested`] and [`Event::LoginFillEnded`], and
    /// takes [`Op::AnswerSiteSignin`] and [`Op::AnswerLoginFill`] requests
    /// and nothing else.
    AttachProfile,
    /// Registers this connection to answer downloads and file pickers in
    /// one workspace. After `Done` it takes only [`Op::AnswerAppRequest`] and
    /// [`Op::DetachApp`].
    AttachApp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
    },
    /// Answers an open request on this connection's workspace. An invalid
    /// answer leaves the request open.
    AnswerAppRequest {
        request: u64,
        answer: AppAnswer,
        /// The workspace's agents may read where the download was saved
        /// ([`Op::ListDownloads`]). Only with [`AppAnswer::Save`]. An older
        /// service shares nothing.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        share_path: bool,
    },
    /// The workspace's latest downloads, oldest first. Starts no browser.
    ListDownloads,
    /// This connection answers no more requests. It stays open and hears how
    /// approved downloads end ([`Event::AppDownloadEnded`]). Without another
    /// app the workspace's open requests are refused.
    DetachApp,
    /// Pins a draft note on a ref from the tab's snapshot or picker at its
    /// current `revision`. With `screenshot`, keeps a PNG of the element.
    /// Drafts stay with the person until [`Op::NoteSend`].
    NoteCreate {
        tab: String,
        r#ref: String,
        revision: u64,
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        screenshot: bool,
        /// A draft on the same page to group this one with ([`Note::group`]).
        /// An older service ignores it, and the reply then has no group.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<String>,
    },
    /// Sends every draft, or only the drafts on `tab`: they become `open`
    /// and each sends [`Event::NoteChanged`]. Replies with the notes it sent.
    NoteSend {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab: Option<String>,
    },
    /// The workspace's notes in the order they were created; drafts only
    /// with `drafts`.
    NoteList {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        drafts: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        revisions: bool,
    },
    /// Groups sent notes on one page. Only the person can link notes.
    /// Replies with the resulting group. The owner token names the session.
    NoteLink {
        notes: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
    },
    /// Removes a note from its group. Only the person can unlink notes.
    /// Replies with the former members, or the note alone if ungrouped.
    NoteUnlink {
        note: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
    },
    /// Save a private or waiting note only if the editor is still current.
    NoteEdit {
        note: String,
        request_revision: u64,
        text: String,
    },
    /// Captures an element of the note's tab as it is now, for a reply or
    /// follow-up that is not sent yet. Takes a ref as [`Op::NoteCreate`]
    /// does. The [`Reply::NotePick`] stays private to this connection until
    /// then, replaces its earlier one for this note, and goes with it.
    NotePick {
        note: String,
        tab: String,
        r#ref: String,
        revision: u64,
    },
    /// Forgets this connection's pick that no reply took.
    NotePickDiscard {
        note: String,
    },
    /// A pick's PNG as a [`Reply::Screenshot`].
    NotePickImage {
        note: String,
        pick: u64,
    },
    /// Make a private draft on the same target without sending it, or on
    /// the element of `pick`.
    NoteFollowUp {
        note: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pick: Option<u64>,
    },
    /// Send a new request in an answered or resolved thread. With `pick`,
    /// it is about that element, and so is the capture of its answer.
    NoteReply {
        note: String,
        request_revision: u64,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pick: Option<u64>,
    },
    /// Fetch an earlier answer's PNG without including it in note lists.
    NoteRoundImage {
        note: String,
        round: u64,
    },
    /// Distinct operations prevent older daemons from ignoring a precondition.
    NoteAckAt {
        note: String,
        request_revision: u64,
    },
    NoteAnswerAt {
        note: String,
        request_revision: u64,
        text: String,
        /// Reuse the same answer when its element was found, even if its
        /// picture exceeded the storage limit. Retry a viewport fallback.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        keep: bool,
    },
    /// Replaces the markers on this tab with the requested notes. An empty
    /// list clears them. The service resolves the notes against the live page.
    SetNoteMarkers {
        tab: String,
        note_ids: Vec<String>,
        /// One element to outline, a requested note or the picked element.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outline: Option<MarkerOutline>,
    },
    /// An agent took the note on.
    NoteAck {
        note: String,
    },
    /// Answers the note with a capture: a PNG of its element in the tab's
    /// current revision, found again by its role and name. When the
    /// element is gone, the capture is the viewport and the answer is
    /// flagged `element_missing`.
    NoteAnswer {
        note: String,
        text: String,
    },
    /// The person accepts the answer; the note is done.
    NoteResolve {
        note: String,
    },
    /// The person rejects the answer: the note is `open` again and keeps
    /// its last answer.
    NoteReopen {
        note: String,
    },
    /// The person's clients only: sends an `open` note once more, to every
    /// agent that has its tab now, as for one that is [`Note::unreached`]. It
    /// gets a new request revision and sends [`Event::NoteChanged`].
    NoteSendAgain {
        note: String,
    },
    /// A note's PNG as a [`Reply::Screenshot`]: the one taken when it was
    /// pinned, or its answer's capture.
    NoteImage {
        note: String,
        image: NoteImage,
    },
    /// Turns this connection into one agent's note claims (#823); `holder`
    /// names the agent to the person. After the reply, the connection takes
    /// only [`Op::NoteClaim`] and [`Op::NoteRelease`], and the service
    /// pushes, in order with their replies: [`Event::NoteChanged`] and
    /// [`Event::NoteGroupChanged`] for the tabs it claims, [`Event::TabClosed`]
    /// when one closes, also with its browser (ending its claim), and
    /// [`Event::Lagged`]. Changes in access alone send no group event.
    /// Read the notes before answering. Claims end with the connection.
    /// Needs the `events` capability.
    NoteClaims {
        holder: String,
    },
    /// Takes the tab's notes, on a [`Op::NoteClaims`] connection. Claiming
    /// again does nothing; another connection's claim answers
    /// [`ErrorCode::Claimed`] naming its holder.
    NoteClaim {
        tab: String,
    },
    /// Ends this connection's claim on the tab. Releasing an unclaimed tab
    /// does nothing; another connection's claim answers [`ErrorCode::Claimed`].
    NoteRelease {
        tab: String,
    },
    /// Asks the person to come to the tab (#911): a login, CAPTCHA or
    /// confirmation the agent should not guess at. Answers
    /// [`Reply::HumanRequest`] at once, without waiting for the person,
    /// and sends [`Event::HumanRequested`]. Asking again while the tab's
    /// request is open answers the same id and changes nothing. `reason`
    /// is required unless `resolved`; `detail` is at most
    /// [`HUMAN_DETAIL_MAX`] characters.
    ///
    /// With `resolved`, the agent ends the tab's open request ([`Reply::Done`],
    /// also when none is open). A takeover of the tab ends it too, and both
    /// send [`Event::HumanRequestEnded`]; the tab's close or its browser's
    /// exit ends it with no event of this kind. An open request shows in
    /// [`SessionInfo::human_requests`] and keeps its session from settling.
    RequestHuman {
        tab: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<HumanReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resolved: bool,
    },
    /// Pairing only: the workspaces a person lets agents ask to join, most
    /// recently focused first, and whether any host app is connected.
    ListJoinable,
    /// Pairing only: asks the Mac app, or the registered one
    /// ([`Op::SetBrowserApp`]), to show a window without activating it.
    /// [`Reply::Done`] acknowledges the request before the window is ready.
    /// A service with neither answers [`ErrorCode::Unsupported`].
    OpenBrowser,
    /// Pairing only: asks the person to let `name` join `workspace`. The
    /// reply waits for the answer: [`Reply::Joined`] with a grant token on
    /// approval, else [`ErrorCode::JoinDenied`], [`ErrorCode::JoinTimeout`]
    /// (60 s), [`ErrorCode::HostGone`] or [`ErrorCode::NotJoinable`].
    ///
    /// With `own_space` the agent asks for its project's own space instead:
    /// a WebKit workspace the Mac app hosts, with its own tabs and logins,
    /// kept until the person deletes it. `workspace` still names the window
    /// that asks the person; the reply names the space. It needs a
    /// `project`, and a service that reaches no Mac app answers
    /// [`ErrorCode::Unsupported`].
    ///
    /// A [`JoinRole::Feature`] always asks the person, whatever
    /// `sessions.auto_allow_join` or an "always for this project" approval
    /// says, and cannot ask for its own space.
    RequestJoin {
        workspace: String,
        name: String,
        /// The agent's project path, a display label and the key of an
        /// "always for this project" approval; client-chosen, so untrusted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        own_space: bool,
        #[serde(default, skip_serializing_if = "JoinRole::is_agent")]
        role: JoinRole,
    },
    /// Host only: creates a single-use code for a tab in its window.
    ShareTab {
        tab: String,
        /// Send the tab's drafts of now once an agent claims the code. Until
        /// then, and when the code ends unclaimed, they stay drafts.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        notes: bool,
    },
    /// Pairing only: exchanges a live share code for a tab grant.
    ClaimTab {
        code: SecretValue,
    },
    /// Host only: cancels the tab's code and revokes its grant.
    StopSharing {
        tab: String,
    },
    /// Host only: lets agents ask to join this workspace under `title` (the
    /// shell window's), or stops that when absent. It lasts as long as this
    /// connection; while it is closed, pending requests end `host_gone`.
    /// `profile` marks a window on the person's profile: a join there with
    /// no other scope lasts [`JoinScope::ThisTime`], and grants from before
    /// the window was on the profile end.
    SetJoinable {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        profile: bool,
    },
    /// Host only: the person focused this workspace's window now.
    Focused,
    /// Host only: answers a [`Event::JoinRequested`].
    AnswerJoin {
        request: u64,
        allow: bool,
        /// How long an approval lasts. Absent: until revoked, except in a
        /// profile window, where it means [`JoinScope::ThisTime`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<JoinScope>,
        /// Where an approved agent works: its project's own space, which
        /// needs a request that reported a project, or this window. Absent:
        /// what the agent asked for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        own_space: Option<bool>,
        /// The role the person approved, as the request named it: approving
        /// a [`JoinRole::Feature`] request needs it, so a host that shows
        /// every request as an agent's cannot let a feature in.
        #[serde(default, skip_serializing_if = "JoinRole::is_agent")]
        role: JoinRole,
    },
    /// Host: the grants the person approved that are still valid. The owner
    /// names the `session` whose grants it lists; a host names none.
    ListGrants {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
    },
    /// Host: ends a grant. Its connections close and its token stops
    /// working. The owner names the grant's `session`; a host names none.
    RevokeGrant {
        grant: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
    },
    /// Owner only: lets `name` into `session` as `role` with no request,
    /// for a workspace no window shows, such as one on a server. Running it
    /// is the person's approval, so it names the role. The owner can issue
    /// [`JoinRole::Feature`] and [`JoinRole::App`]. A workspace a window makes
    /// joinable answers [`ErrorCode::Forbidden`]: the person approves in that
    /// window. Answers [`Reply::Joined`]; the grant lasts until revoked or
    /// the workspace ends.
    IssueGrant {
        session: String,
        name: String,
        role: JoinRole,
    },
    /// An agent's connection: asks the person to copy their sign-in to
    /// `site`, a registrable domain such as `example.com`, from the profile
    /// into this workspace's browser. The profile host
    /// ([`Op::AttachProfile`]) asks the person, unless an earlier
    /// [`SigninScope`] approval covers it, and exports the site's cookies.
    /// The reply waits: [`Reply::SiteSignin`] counts what the context holds
    /// after the copy, else [`ErrorCode::HostUnavailable`] (no profile
    /// host), [`ErrorCode::HostGone`], [`ErrorCode::SigninDenied`],
    /// [`ErrorCode::SigninTimeout`] (60 s), [`ErrorCode::NothingToCopy`] or
    /// [`ErrorCode::CookiesRefused`].
    RequestSiteSignin {
        site: String,
        /// The agent's project path, a display label and the key of an
        /// "always for this project" approval; client-chosen, so untrusted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
    },
    /// Keeps what signs this workspace in to `origins`
    /// (`scheme://host[:port]`, at most 16) for another private test
    /// workspace: the unpartitioned cookies they are sent and their
    /// localStorage. It stays on the service's machine; the reply
    /// ([`Reply::TestSignIn`]) has its id and counts, never a value.
    /// [`ErrorCode::NothingToCopy`] when there is nothing. Only for the
    /// agent of a private test workspace: anyone else gets
    /// [`ErrorCode::Forbidden`]. Chromium only: other engines answer
    /// [`ErrorCode::Unsupported`].
    SaveTestSignIn {
        origins: Vec<String>,
    },
    /// Writes the saved sign-in `id` into this private test workspace, which
    /// must have no tab, no cookie and no localStorage of its origins yet.
    /// Anything else, a damaged file, or a cookie the browser refuses
    /// answers [`ErrorCode::BadRequest`] and leaves the workspace as it was.
    /// [`ErrorCode::Busy`] while a tab opens or a save runs in it, and
    /// [`ErrorCode::UnknownSignin`] when no saved sign-in has the id. Should
    /// it fail partway and not be undone, the workspace answers everything
    /// with an error from then on and can only end.
    RestoreTestSignIn {
        id: SecretValue,
    },
    /// Deletes the saved sign-in `id`. Workspaces that restored it keep it.
    DeleteTestSignIn {
        id: SecretValue,
    },
    /// The profile host's connection only: answers an
    /// [`Event::SiteSigninRequested`] with the site's cookies as the
    /// profile store holds them, or denies it.
    AnswerSiteSignin {
        request: u64,
        allow: bool,
        /// How long an approval lasts; absent means
        /// [`SigninScope::ThisTime`]. Ignored for a request an earlier
        /// approval covers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<SigninScope>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        cookies: Vec<SiteCookie>,
    },
    /// The profile host's connection only: answers an
    /// [`Event::LoginFillRequested`]. `username` must be one of the
    /// request's `usernames`; it may be left out when there is one.
    AnswerLoginFill {
        request: u64,
        allow: bool,
        /// How long an approval lasts; absent means
        /// [`SigninScope::ThisTime`]. Ignored for a request an earlier
        /// approval covers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<SigninScope>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
    },
    /// Owner only: the site sign-in and login fill approvals still in
    /// force.
    ListSiteSignins,
    /// Owner only: ends a site sign-in approval. The cookies its copies own
    /// are deleted from their workspaces, sleeping ones included, before
    /// the reply.
    RevokeSiteSignin {
        approval: String,
    },
}

/// One cookie of the person's profile, as the profile host exports it
/// ([`Op::AnswerSiteSignin`]).
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SiteCookie {
    pub name: String,
    pub value: String,
    /// A leading dot includes subdomains; without one the cookie is
    /// host-only.
    pub domain: String,
    pub path: String,
    /// Unix seconds; absent for a session cookie.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secure: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub http_only: bool,
    /// Absent when the cookie sets no `SameSite`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_site: Option<CookieSameSite>,
}

/// A saved test sign-in ([`Op::SaveTestSignIn`]). Whoever has the id can
/// restore it, so treat the id as a credential.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TestSignIn {
    pub id: SecretValue,
    pub origins: Vec<String>,
    /// How many cookies it holds; for a restore, those not expired yet.
    pub cookies: u64,
    /// How many localStorage items it holds.
    pub local_storage: u64,
    /// When the service deletes it, in Unix seconds.
    pub expires_at: i64,
}

/// What names a cookie in a store: one written with the same key replaces
/// it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SiteCookieKey {
    pub name: String,
    /// As in [`SiteCookie`]: a leading dot includes subdomains.
    pub domain: String,
    pub path: String,
}

/// Shows the cookie's name and domain, never its value.
impl std::fmt::Debug for SiteCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SiteCookie")
            .field("name", &self.name)
            .field("domain", &self.domain)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CookieSameSite {
    Strict,
    Lax,
    None,
}

/// The kind of field a saved-login fill bound ([`HostResult::LoginBound`]).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoginField {
    /// A fill puts in the password.
    #[default]
    Password,
    /// A username or email field: a fill puts in the username only.
    Username,
}

impl LoginField {
    fn is_password(&self) -> bool {
        *self == Self::Password
    }
}

/// How long a site sign-in approval lasts, and which later requests it
/// answers with no prompt ([`Op::AnswerSiteSignin`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SigninScope {
    /// The requesting workspace and site. Ends 2 minutes after the
    /// workspace's last agent connection closed, after 24 hours, or on
    /// revoke, whichever comes first.
    ThisTime,
    /// The requesting workspace and site, until revoked.
    Site,
    /// Every site, for any workspace whose agent reports the same project,
    /// until revoked. Only for a request that reported a project.
    Project,
    #[serde(other)]
    Unknown,
}

/// What an approval of [`Op::ListSiteSignins`] lets an agent do.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SigninKind {
    /// Copy the site's cookies into the workspace ([`Op::RequestSiteSignin`]).
    #[default]
    SiteSignin,
    /// Fill a saved login of the site into a password field
    /// ([`Op::FillLogin`]); the entry names its grant.
    LoginFill,
    #[serde(other)]
    Unknown,
}

impl SigninKind {
    fn is_site_signin(&self) -> bool {
        *self == Self::SiteSignin
    }
}

/// A site sign-in or login fill approval in force ([`Op::ListSiteSignins`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SigninEntry {
    pub approval: String,
    /// The workspace that asked for it.
    pub workspace: String,
    pub scope: SigninScope,
    /// Absent for a site sign-in of [`SigninScope::Project`], which covers
    /// every site.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// The project the agent reported; client-chosen, so untrusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "SigninKind::is_site_signin")]
    pub kind: SigninKind,
    /// The join grant a [`SigninKind::LoginFill`] approval belongs to; it
    /// ends with the grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
}

/// How a workspace came to be.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    /// The MCP server made it because no token was configured. Such a
    /// session with no connected agent for long enough is ended.
    McpAuto,
    /// Anyone else asked for it; never ended for being idle.
    Explicit,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Active,
    /// No agent has been connected for `sessions.settle_after`: its tabs
    /// are unloaded and its cookies and storage kept until
    /// [`Op::ReviveSession`], an agent connects, or it ends.
    Settled,
    /// [`Op::EndSession`] came and [`Op::CancelEnd`] has not; calls still work.
    Ending,
}

/// One UTC day of a session's audit log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JournalDay {
    pub session: String,
    /// YYYY-MM-DD (UTC).
    pub day: String,
    pub events: u64,
}

/// One top-level document a tab committed ([`Op::HistoryList`]). URLs and
/// titles are page-controlled.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryEntry {
    pub id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// Unix milliseconds, UTC.
    pub at: u64,
    /// The session whose agent or app browsed here; absent for the person's
    /// own browsing. Only stored with `history.record_agents = "on"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The app's grant id, if it browsed here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_grant: Option<String>,
}

/// Position immediately after the last event in a page of results.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JournalCursor {
    pub day: String,
    pub offset: u64,
}

/// An allowlisted record of a completed agent action.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JournalEvent {
    pub id: String,
    /// Unix milliseconds, UTC.
    pub at: u64,
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    pub op: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<JournalTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gesture: Option<Gesture>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<Unit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accept: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<JournalStep>>,
    /// A `set_viewport`'s viewport as [`viewport_text`] writes it (#612).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport: Option<String>,
    /// The saved workflow a `run_saved` event ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The grant that acted; absent for the session's own agent and
    /// in events from before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<JournalAgent>,
    pub outcome: JournalOutcome,
    pub duration_ms: u64,
}

/// An approved connection as the journal names it. Callers with the same name
/// differ in their grant.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JournalAgent {
    /// The grant's id, never its token.
    pub grant: String,
    /// The name of the grant; untrusted.
    pub name: String,
    /// Set for app grants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<JoinRole>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JournalOutcome {
    Done,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JournalStep {
    pub step: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<JournalTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gesture: Option<Gesture>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<Unit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<JournalCondition>,
    /// A `set_viewport` step's viewport as [`viewport_text`] writes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport: Option<String>,
}

/// The condition of a workflow `wait` or `assert` step. A `visible` or
/// `gone` condition's target is the step's `target`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JournalCondition {
    /// `text`, `visible`, `url` or `gone`.
    pub kind: String,
    /// The text a `text` or `url` condition looks for, with typed values
    /// as `{value_N}` variables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct JournalTarget {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub css: Option<String>,
    /// The origin of the frame document the target is in; unset for one in
    /// the page's own document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<String>,
    /// The ref the change acted through, in the event's `revision`: two
    /// targets with the same ref and revision are the same element.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<String>,
}

/// An app that takes Clast Browser's place as the visible browser
/// ([`Op::SetBrowserApp`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserApp {
    /// The absolute path of the program, started when nothing answers on
    /// `socket`. In a macOS bundle it is the file in `Contents/MacOS`.
    pub program: std::path::PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// The absolute path of the socket where the app takes the service's
    /// requests. On Windows it names a pipe.
    pub socket: std::path::PathBuf,
}

/// A workspace as [`Op::ListSessions`] reports it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionInfo {
    /// The workspace's id.
    pub id: String,
    /// Unix milliseconds.
    pub created_ms: u64,
    /// When a connection holding an agent token (or a join grant) last sent
    /// a request, in Unix milliseconds; none yet when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_call_ms: Option<u64>,
    /// Open connections holding an agent token or a join grant. The host
    /// app's do not count.
    pub agents: u64,
    pub tabs: u64,
    pub provenance: Provenance,
    pub state: SessionState,
    /// Absent from a service before #907.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<SessionIdentity>,
    /// What the last agent to report sent ([`Op::ReportContext`]), and what
    /// the service checked of it; absent until one reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentInfo>,
    /// Its tabs' open requests for the person ([`Op::RequestHuman`]), in
    /// the order they were made. While any is open the session is held.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub human_requests: Vec<HumanRequestInfo>,
    /// For a settled `mcp_auto` session: when it ends unless an agent
    /// connects or a person takes a tab, in Unix milliseconds. Absent for
    /// every other session, and from a service that does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_ms: Option<u64>,
    /// Its browser, as its replies name it; absent until a hosted
    /// workspace's first host says, and from a service before #9.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Absent from a service before #9.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<BrowserMode>,
    /// Its open tabs' addresses, in the order they opened, for
    /// [`Op::Watch`]. Empty from a service before #9.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_tabs: Vec<String>,
    /// For a project's own space: that project's path, as its agent
    /// reported it, so untrusted. Its logins and tabs outlive its agents,
    /// the app and the service; only [`Op::EndSession`] with `delete_space`
    /// removes them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<String>,
    /// Made by [`Op::CreatePrivateWorkspace`] (#610).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private_test: bool,
    /// Its tabs are the person's own ([`Op::CreatePersonWorkspace`]), so it
    /// is no agent's session. A service before #1137 does not say.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub person: bool,
}

/// The longest a request for a workspace waits in line (`wait_ms` of
/// [`Op::CreateWorkspace`]).
pub const MAX_SESSION_WAIT: std::time::Duration = std::time::Duration::from_secs(3600);

/// A request for a workspace that waits, as [`Op::ListWaiting`] reports it:
/// the first in line first.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WaitingSession {
    /// Since when, in Unix milliseconds.
    pub since_ms: u64,
    /// The limit that holds it back, or the requests ahead of it. Empty
    /// until the service first checked.
    pub reason: String,
}

/// The colors the service gives sessions (#907): Okabe-Ito based, so they
/// stay apart for colorblind people, tuned for 18 px chips. Name and hex.
pub const SESSION_COLORS: [(&str, &str); 8] = [
    ("orange", "#E69F00"),
    ("sky", "#56B4E9"),
    ("green", "#009E73"),
    ("yellow", "#F0E442"),
    ("blue", "#0072B2"),
    ("vermillion", "#D55E00"),
    ("purple", "#CC79A7"),
    ("grey", "#8C8C8C"),
];

/// How many silhouettes an avatar recipe has; [`SessionIdentity::silhouette`]
/// is below it.
pub const SILHOUETTES: u8 = 12;

/// How a session looks to the person (#907). The service assigns all of
/// it; a client cannot choose any of it. It belongs to the session, so
/// every tab of the session shows the same one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionIdentity {
    /// An index into [`SESSION_COLORS`]. Unique among live sessions while 8
    /// or fewer are live.
    pub color: u8,
    /// Two characters, unique among live sessions; always shown with its
    /// color.
    pub glyph: String,
    /// Below [`SILHOUETTES`], unique among live sessions of one color.
    pub silhouette: u8,
    /// Hex. From the session key when the session has one, so a harness
    /// session keeps its avatar across sessions; random otherwise.
    pub avatar_seed: String,
    /// The avatar recipe the seed is for.
    pub recipe: u32,
}

/// What an agent says about itself ([`Op::ReportContext`]). Nothing here is
/// trusted; [`AgentInfo`] says what the service could check.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentContext {
    /// The client program, such as `clast-browser-mcp`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The top of the git worktree the client runs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// `CLAST_BROWSER_AGENT_LABEL`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// A reported pid against the socket peer's.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PidCheck {
    Verified,
    Mismatched,
    /// The peer's pid could not be read on this OS, or none was reported.
    Unknown,
}

/// What the service read of the connection's peer process itself.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerProcess {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The process that started the peer: for the MCP server, the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// An agent's report and what the service checked of it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentInfo {
    pub reported: AgentContext,
    pub pid: PidCheck,
    /// Verified: read from the operating system, not the client.
    pub peer: PeerProcess,
}

/// A workspace agents may ask to join ([`Op::ListJoinable`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Joinable {
    pub workspace: String,
    /// The window's title, as the host app set it.
    pub title: String,
    /// When the person last focused it, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_unix_ms: Option<u64>,
}

/// An approved join that can still connect ([`Op::ListGrants`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GrantEntry {
    pub grant: String,
    /// The name the agent asked under; client-chosen, so untrusted.
    pub name: String,
    /// How long it lasts; absent: until revoked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<JoinScope>,
    /// The project the agent reported, if any; client-chosen, so untrusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// It reaches the project's own space, not this window.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_space: bool,
    /// How this window's tabs show the agent; absent for a project's own
    /// space, and from a service that assigns none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<AgentMark>,
    #[serde(default, skip_serializing_if = "JoinRole::is_agent")]
    pub role: JoinRole,
    /// The shared tab, for a tab grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
    /// The agent has a connection open now.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub connected: bool,
}

/// How a joined agent looks to the person. The service assigns it when the
/// grant is issued, so agents that gave the same name still differ.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentMark {
    /// An index into [`SESSION_COLORS`].
    pub color: u8,
    /// Two characters, unique among the workspace's grants.
    pub glyph: String,
}

/// The joined agent that opened a tab or last acted in it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabAgent {
    /// The grant's id, never its token.
    pub grant: String,
    /// The name the agent asked under; client-chosen, so untrusted.
    pub name: String,
    pub mark: AgentMark,
}

/// How long an approved join lasts ([`Op::AnswerJoin`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JoinScope {
    /// Ends when no connection has held the grant for 2 minutes, after 24
    /// hours, or on revoke, whichever comes first.
    ThisTime,
    /// Lasts until revoked, and a later request reporting the same project
    /// joins the same workspace with no prompt. Only for a request that
    /// reported a project. Revoking any grant of the project ends them all.
    Project,
    #[serde(other)]
    Unknown,
}

/// Who asks to join ([`Op::RequestJoin`]), and so what its grant reaches.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JoinRole {
    /// An agent: its grant connects as [`Role::Workspace`].
    #[default]
    Agent,
    /// A feature, a program of its own such as a bug reporter that works
    /// with the agent's tabs: its grant connects as [`Role::Feature`].
    Feature,
    /// An app that watches and drives the workspace it was issued for.
    App,
    /// An agent that claimed a shared tab.
    Tab,
    #[serde(other)]
    Unknown,
}

impl JoinRole {
    pub fn is_agent(&self) -> bool {
        *self == JoinRole::Agent
    }
}

/// Why a join request ended ([`Event::JoinEnded`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JoinEnd {
    Allowed,
    Denied,
    Timeout,
    /// The asking client hung up.
    RequesterGone,
    /// The connection that made the workspace joinable closed.
    HostGone,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceEngine {
    Hosted,
    /// A workspace in the service's shared headless Chromium.
    Chromium,
    /// A workspace the service hosts itself on the pinned Firefox
    /// (`docs/firefox.md`). Linux only; elsewhere it answers
    /// [`ErrorCode::Unsupported`].
    Firefox,
    /// A workspace on WebKit with no window the person sees, hosted by the
    /// Mac app, which the service starts windowless when none runs
    /// (`docs/view-hosting.md`, "Hidden WebKit tabs"). macOS only;
    /// elsewhere it answers [`ErrorCode::Unsupported`].
    Webkit,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NoteImage {
    Pinned,
    Answer,
}

/// Where a note is in its loop: `draft` → `open` → `acknowledged` →
/// `answered` → `resolved`, and `answered` or `resolved` back to `open`
/// when reopened.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NoteStatus {
    Draft,
    Open,
    Acknowledged,
    Answered,
    Resolved,
    /// A status this client does not know yet, from a newer service.
    #[serde(other)]
    Unknown,
}

/// A note a person pinned on an element. Its `text` is the person's; the
/// element's role and name come from the page and are untrusted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Note {
    pub note: String,
    pub tab: String,
    /// One-based conversation round. Absent on services without history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<NoteRound>,
    /// A separate draft or request created from this other note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_to: Option<String>,
    /// A member's id shared by the notes in its group, also on that member.
    /// Each note keeps its own revision, status and answer. Readers of part
    /// of the group see a group id from the notes they can read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Version of the person's request, independent of the page revision.
    /// Absent on daemons that cannot enforce conditional edits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_revision: Option<u64>,
    /// An older agent received the text without a revision precondition.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy_locked: bool,
    /// The document and revision the note was pinned on.
    pub url: String,
    pub revision: u64,
    /// The ref the note was pinned on, valid only in `revision`.
    pub r#ref: String,
    /// The element's snapshot line without its ref, such as
    /// `- button "Save"`.
    pub element: Untrusted,
    pub text: String,
    /// What the current request is about, when its writer picked an element
    /// again for it. The note's own element stays the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pick: Option<NotePick>,
    pub status: NoteStatus,
    /// It is `open`, and no agent that has its tab from a code can read it:
    /// the one it went to lost the tab, or the one there now came later. An
    /// agent that joined the workspace reads it all the same. Only
    /// [`Op::NoteList`] tells, and only the person's clients.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreached: bool,
    /// A PNG of the element was kept when it was pinned
    /// ([`NoteImage::Pinned`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub screenshot: bool,
    /// The latest answer, kept when the note is reopened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<NoteAnswer>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NoteRound {
    pub round: u64,
    pub request_revision: u64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pick: Option<NotePick>,
    pub status: NoteStatus,
    pub answer: Option<NoteAnswer>,
    pub screenshot: bool,
}

/// An element picked again for one request of a note ([`Op::NotePick`]), as
/// it was then. Its PNG is behind [`Op::NotePickImage`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NotePick {
    pub pick: u64,
    pub url: String,
    pub revision: u64,
    /// Valid only in `revision`.
    pub r#ref: String,
    /// As [`Note::element`].
    pub element: Untrusted,
}

fn captured_by_default() -> bool {
    // Older services only published answers with a PNG.
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NoteAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<u64>,
    #[serde(default = "captured_by_default")]
    pub screenshot: bool,
    pub text: String,
    /// The document and revision the capture ([`NoteImage::Answer`]) shows.
    pub url: String,
    pub revision: u64,
    /// No element with the note's role and name was in that revision: the
    /// capture is the viewport.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub element_missing: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MarkerTarget {
    /// The badge's text; empty for an outline without a badge.
    pub note: String,
    pub r#ref: String,
    /// Draw a box around the element as well as its badge.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outline: bool,
    /// Scroll the element into view before measuring it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reveal: bool,
}

/// A saved element anchor. Treat its representation as opaque and its
/// embedded page text as untrusted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElementAnchor {
    url: String,
    dom: Untrusted,
    /// Names the page for the service that saved it, when `url` hides a part
    /// of its address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page: Option<String>,
}

impl ElementAnchor {
    #[doc(hidden)]
    pub fn from_pick(url: String, dom: Untrusted) -> Self {
        Self {
            url,
            dom,
            page: None,
        }
    }

    #[doc(hidden)]
    pub fn on_page(mut self, page: String) -> Self {
        self.page = Some(page);
        self
    }

    #[doc(hidden)]
    pub fn page(&self) -> Option<&str> {
        self.page.as_deref()
    }

    #[doc(hidden)]
    pub fn parts(&self) -> (&str, &str) {
        (&self.url, &self.dom.text)
    }
}

/// The engine's answer to a strict DOM anchor lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AnchorMatch {
    Found { r#ref: String },
    Ambiguous,
    Missing,
}

/// The result of [`Op::LookupAnchor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AnchorLookup {
    /// A unique match, with a ref usable at this tab revision.
    Found { r#ref: String, revision: u64 },
    /// The saved or current document has several matches.
    Ambiguous,
    /// The current document has no matching element, or the workspace no longer
    /// knows the text the anchor hides.
    Missing,
    /// The tab is currently on this other URL. Fragments are ignored.
    OtherPage { url: String },
}

/// A badge, an outline, or both on an element at the supplied tab revision.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OverlayItem {
    pub r#ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outline: bool,
}

/// Maximum number of characters rendered in an overlay badge.
pub const MAX_OVERLAY_BADGE_CHARS: usize = 32;

/// Maximum number of items in a single overlay set.
pub const MAX_OVERLAY_ITEMS: usize = 200;

/// What was placed when an overlay was applied.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OverlayPlacement {
    /// Refs drawn in the viewport.
    pub drawn: Vec<String>,
    /// Refs for live elements that could not be drawn in the viewport.
    pub hidden: Vec<String>,
    /// Refs with no live element.
    pub missing: Vec<String>,
}

/// What a marker set outlines ([`Op::SetNoteMarkers`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MarkerOutline {
    /// The note's element, also badged; with `reveal`, scrolled into view.
    Note {
        note: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reveal: bool,
    },
    /// The element a pick returned ([`Event::Picked`]) while a note on it is
    /// written. Ignored once the tab has left `revision`.
    Picked {
        r#ref: String,
        revision: u64,
        /// Earlier picks in selection order, before `ref`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        others: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NoteMarkers {
    /// Notes with a badge in the viewport when the host applied the set.
    pub drawn: Vec<String>,
    /// Notes with connected anchors for which the host could not draw a badge.
    #[serde(default)]
    pub hidden: Vec<String>,
    /// Notes without a live anchor in the requested tab.
    pub missing: Vec<String>,
    /// Notes pinned on another page than the tab's current one: no marker,
    /// and not missing. Their markers return once the tab is back there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elsewhere: Vec<String>,
    /// Sets of requested notes whose markers share a live element.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub together: Vec<Vec<String>>,
}

/// One step of a workflow, such as `{"step":"click","selector":"#go"}` or
/// `{"step":"wait","text":"Saved","timeout_ms":3000}`. Decoding is strict: a
/// field the step does not take, or both of `ref` and `selector` (or two of
/// `text`, `visible`, `url` and `gone`), is an error rather than ignored.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "step", rename_all = "snake_case", try_from = "RawStep")]
pub enum Step {
    /// Loads the URL and waits for it, like [`Op::Navigate`].
    Navigate { url: String },
    /// Sets the tab's CSS size and pixel ratio, like [`Op::SetViewport`]
    /// (#612). It takes a `preset` from [`VIEWPORT_PRESETS`], or `width`
    /// and `height` with an optional `scale` (default 1), or `reset: true`
    /// for automatic sizing. A preset is resolved when the workflow is
    /// read, so this records its size. Unknown presets, a mix of these and
    /// sizes outside [`Viewport::is_valid`] are refused before any step.
    SetViewport {
        #[serde(flatten, skip_serializing_if = "Option::is_none")]
        size: Option<Viewport>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reset: bool,
    },
    Click {
        #[serde(flatten)]
        target: Target,
    },
    /// Focuses the element and inserts the text, like [`Op::Type`].
    Type {
        #[serde(flatten)]
        target: Target,
        #[serde(flatten)]
        text: Text,
    },
    /// Presses a key or chord, after focusing the target when given, like
    /// [`Op::Press`].
    Press {
        #[serde(flatten, default, skip_serializing_if = "Option::is_none")]
        target: Option<Target>,
        key: String,
    },
    /// Replaces the field's value, like [`Op::Fill`].
    Fill {
        #[serde(flatten)]
        target: Target,
        #[serde(flatten)]
        text: Text,
    },
    /// Mouse input at points inside the target, like [`Op::Pointer`]. A
    /// workflow refuses the `down`, `move` and `up` gestures before any
    /// step runs ([`ErrorCode::BadRequest`]): a button left down would
    /// outlive it.
    Pointer {
        #[serde(flatten)]
        target: Target,
        gesture: Gesture,
        #[serde(default, skip_serializing_if = "Origin::is_content")]
        origin: Origin,
        #[serde(default, skip_serializing_if = "Unit::is_px")]
        unit: Unit,
    },
    /// Chooses the option of a `<select>` by value or label, like
    /// [`Op::SelectOption`].
    SelectOption {
        #[serde(flatten)]
        target: Target,
        option: String,
    },
    /// Pastes the text, after focusing the target when given, like
    /// [`Op::Paste`].
    Paste {
        #[serde(flatten, default, skip_serializing_if = "Option::is_none")]
        target: Option<Target>,
        #[serde(flatten)]
        text: Text,
    },
    /// Waits `ms` milliseconds, at most [`MAX_SLEEP_MS`].
    Sleep { ms: u64 },
    /// Reads what a person reads in the element and what it contains (its
    /// names and values, one per line) into the report's `extracted`, as
    /// untrusted page text.
    Extract {
        #[serde(flatten)]
        target: Target,
    },
    /// Checks the condition until it holds, failing with
    /// [`ErrorCode::Timeout`] after `timeout_ms` (default 5 s, at most 60 s).
    Wait {
        #[serde(flatten)]
        until: Condition,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Checks the condition once, failing with
    /// [`ErrorCode::AssertionFailed`] when it does not hold.
    Assert {
        #[serde(flatten)]
        that: Condition,
    },
}

/// The element a step acts on: a ref from the tab's latest snapshot, or the
/// first element matching a CSS selector when the step runs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Ref(String),
    Selector(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    /// A name or value in the tab's snapshot contains this text: what a
    /// person reads on the page, not the roles and attributes around it.
    Text(String),
    /// The element exists and is visible: attached, with a size, and not
    /// hidden by CSS.
    Visible(Target),
    /// The tab's URL contains this text.
    Url(String),
    /// The element is not visible: no element matches the selector, the
    /// one that does is hidden, or the ref's document is gone.
    Gone(Target),
}

/// What a typed, filled or pasted step sends: literal text, or the value of
/// one of its workflow's `secrets` by name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Text {
    #[serde(rename = "text")]
    Plain(String),
    Secret(String),
}

impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self::Plain(text.to_owned())
    }
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        Self::Plain(text)
    }
}

/// A secret's value. Its `Debug` never shows it, so a logged request does
/// not either.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(transparent)]
pub struct SecretValue(pub String);

impl std::fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(SECRET_MARK)
    }
}

/// What a secret's value becomes in everything a workflow that names
/// secrets returns or emits.
pub const SECRET_MARK: &str = "[secret]";
/// What a credential becomes in replies about a tab's traffic
/// ([`Op::Network`], [`Op::NetworkMessages`], [`Op::RequestDetails`],
/// [`Op::ResponseBody`]) and its scripts ([`Op::Scripts`]).
pub const REDACTED: &str = "[redacted]";
/// Most secrets one workflow names, and the longest value of one, in bytes.
pub const MAX_SECRETS: usize = 16;
pub const MAX_SECRET_BYTES: usize = 4096;

/// The `version` of a saved workflow file ([`Op::JournalSave`]).
pub const SAVED_WORKFLOW_VERSION: u32 = 1;

/// Longest [`Step::Sleep`].
pub const MAX_SLEEP_MS: u64 = 5_000;
/// Time a whole [`Op::Workflow`] may take. It is checked before each step,
/// and waits and sleeps end at it; the step that meets it fails with
/// [`ErrorCode::Timeout`].
pub const WORKFLOW_DEADLINE_MS: u64 = 120_000;

/// A [`Step`] of an [`Op::Workflow`], written with the step's own fields:
/// `{"step":"click","selector":"#banner-close","optional":true}`. An
/// optional step that fails is reported in `skipped` and the workflow goes
/// on; any other failure stops it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "RawStep")]
pub struct WorkflowStep {
    #[serde(flatten)]
    pub step: Step,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

impl From<Step> for WorkflowStep {
    fn from(step: Step) -> Self {
        Self {
            step,
            optional: false,
        }
    }
}

impl TryFrom<RawStep> for WorkflowStep {
    type Error = String;

    fn try_from(mut raw: RawStep) -> Result<Self, String> {
        let optional = raw.optional.take().unwrap_or(false);
        Ok(Self {
            step: raw.try_into()?,
            optional,
        })
    }
}

/// A field that is there: an explicit `null` is an error, not an omission.
fn present<'de, D, T>(de: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(de).map(Some)
}

/// Every field any step takes, for strict decoding into [`Step`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    step: StepKind,
    url: Option<String>,
    r#ref: Option<String>,
    selector: Option<String>,
    text: Option<String>,
    secret: Option<String>,
    visible: Option<Target>,
    gone: Option<Target>,
    key: Option<String>,
    gesture: Option<Gesture>,
    origin: Option<Origin>,
    unit: Option<Unit>,
    option: Option<String>,
    ms: Option<u64>,
    timeout_ms: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    preset: Option<String>,
    #[serde(default, deserialize_with = "present")]
    width: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    height: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    scale: Option<f64>,
    #[serde(default, deserialize_with = "present")]
    reset: Option<bool>,
    /// Taken by [`WorkflowStep`]; a bare [`Step`] refuses it.
    optional: Option<bool>,
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
enum StepKind {
    Navigate,
    SetViewport,
    Click,
    Type,
    Press,
    Fill,
    Pointer,
    SelectOption,
    Paste,
    Sleep,
    Extract,
    Wait,
    Assert,
}

impl TryFrom<RawStep> for Step {
    type Error = String;

    fn try_from(raw: RawStep) -> Result<Self, String> {
        let RawStep {
            step,
            url,
            r#ref,
            selector,
            text,
            secret,
            visible,
            gone,
            key,
            gesture,
            origin,
            unit,
            option,
            ms,
            timeout_ms,
            preset,
            width,
            height,
            scale,
            reset,
            optional,
        } = raw;
        let name = match step {
            StepKind::Navigate => "navigate",
            StepKind::SetViewport => "set_viewport",
            StepKind::Click => "click",
            StepKind::Type => "type",
            StepKind::Press => "press",
            StepKind::Fill => "fill",
            StepKind::Pointer => "pointer",
            StepKind::SelectOption => "select_option",
            StepKind::Paste => "paste",
            StepKind::Sleep => "sleep",
            StepKind::Extract => "extract",
            StepKind::Wait => "wait",
            StepKind::Assert => "assert",
        };
        let target = |r: Option<String>, s: Option<String>| match (r, s) {
            (Some(r), None) => Ok(Target::Ref(r)),
            (None, Some(s)) => Ok(Target::Selector(s)),
            _ => Err(format!(
                "a {name} step takes exactly one of ref and selector"
            )),
        };
        let input = |t: Option<String>, s: Option<String>| match (t, s) {
            (Some(t), None) => Ok(Text::Plain(t)),
            (None, Some(s)) => Ok(Text::Secret(s)),
            _ => Err(format!(
                "a {name} step takes exactly one of text and secret"
            )),
        };
        let maybe_target = |r: Option<String>, s: Option<String>| match (r, s) {
            (None, None) => Ok(None),
            (r, s) => target(r, s).map(Some),
        };
        let checks = matches!(step, StepKind::Wait | StepKind::Assert);
        let condition = |t: Option<String>,
                         v: Option<Target>,
                         u: Option<String>,
                         g: Option<Target>| match (t, v, u, g) {
            (Some(t), None, None, None) => Ok(Condition::Text(t)),
            (None, Some(v), None, None) => Ok(Condition::Visible(v)),
            (None, None, Some(u), None) => Ok(Condition::Url(u)),
            (None, None, None, Some(g)) => Ok(Condition::Gone(g)),
            _ => Err(format!(
                "a {name} step takes exactly one of text, visible, url and gone"
            )),
        };
        let targeted = matches!(
            step,
            StepKind::Click
                | StepKind::Type
                | StepKind::Press
                | StepKind::Fill
                | StepKind::Pointer
                | StepKind::SelectOption
                | StepKind::Paste
                | StepKind::Extract
        );
        let texts = matches!(
            step,
            StepKind::Type | StepKind::Fill | StepKind::Paste | StepKind::Wait | StepKind::Assert
        );
        // Fields this kind of step does not take, by name.
        let extra: Vec<&str> = [
            (
                "url",
                url.is_some() && step != StepKind::Navigate && !checks,
            ),
            ("ref", r#ref.is_some() && !targeted),
            ("selector", selector.is_some() && !targeted),
            ("text", text.is_some() && !texts),
            (
                "secret",
                secret.is_some()
                    && !matches!(step, StepKind::Type | StepKind::Fill | StepKind::Paste),
            ),
            ("key", key.is_some() && step != StepKind::Press),
            ("gesture", gesture.is_some() && step != StepKind::Pointer),
            ("origin", origin.is_some() && step != StepKind::Pointer),
            ("unit", unit.is_some() && step != StepKind::Pointer),
            ("option", option.is_some() && step != StepKind::SelectOption),
            ("ms", ms.is_some() && step != StepKind::Sleep),
            ("visible", visible.is_some() && !checks),
            ("gone", gone.is_some() && !checks),
            ("timeout_ms", timeout_ms.is_some() && step != StepKind::Wait),
            ("preset", preset.is_some() && step != StepKind::SetViewport),
            ("width", width.is_some() && step != StepKind::SetViewport),
            ("height", height.is_some() && step != StepKind::SetViewport),
            ("scale", scale.is_some() && step != StepKind::SetViewport),
            ("reset", reset.is_some() && step != StepKind::SetViewport),
            (
                "optional (only a workflow step takes it)",
                optional.is_some(),
            ),
        ]
        .into_iter()
        .filter_map(|(field, bad)| bad.then_some(field))
        .collect();
        if !extra.is_empty() {
            return Err(format!("a {name} step does not take {}", extra.join(", ")));
        }
        Ok(match step {
            StepKind::Navigate => Step::Navigate {
                url: url.ok_or("a navigate step needs url")?,
            },
            StepKind::SetViewport => {
                let size = viewport_choice(preset.as_deref(), width, height, scale, reset)?;
                Step::SetViewport {
                    reset: size.is_none(),
                    size,
                }
            }
            StepKind::Click => Step::Click {
                target: target(r#ref, selector)?,
            },
            StepKind::Type => Step::Type {
                target: target(r#ref, selector)?,
                text: input(text, secret)?,
            },
            StepKind::Press => Step::Press {
                target: maybe_target(r#ref, selector)?,
                key: key.ok_or("a press step needs key")?,
            },
            StepKind::Fill => Step::Fill {
                target: target(r#ref, selector)?,
                text: input(text, secret)?,
            },
            StepKind::Pointer => Step::Pointer {
                target: target(r#ref, selector)?,
                gesture: gesture.ok_or("a pointer step needs gesture")?,
                origin: origin.unwrap_or_default(),
                unit: unit.unwrap_or_default(),
            },
            StepKind::SelectOption => Step::SelectOption {
                target: target(r#ref, selector)?,
                option: option.ok_or("a select_option step needs option")?,
            },
            StepKind::Paste => Step::Paste {
                target: maybe_target(r#ref, selector)?,
                text: input(text, secret)?,
            },
            StepKind::Sleep => Step::Sleep {
                ms: ms.ok_or("a sleep step needs ms")?,
            },
            StepKind::Extract => Step::Extract {
                target: target(r#ref, selector)?,
            },
            StepKind::Wait => Step::Wait {
                until: condition(text, visible, url, gone)?,
                timeout_ms,
            },
            StepKind::Assert => Step::Assert {
                that: condition(text, visible, url, gone)?,
            },
        })
    }
}

/// What [`Op::Pointer`] does, at points in the element's frame.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Gesture {
    /// Moves there, then presses and releases the left button.
    Click { x: f64, y: f64 },
    /// Moves the pointer there and leaves it.
    Hover { x: f64, y: f64 },
    /// Presses the left button at the first point, moves through the
    /// others and releases at the last. Every point is mapped from one
    /// reading of the element's geometry; when the element moves or
    /// resizes during the drag, the button is released where the pointer
    /// is and the call fails with [`ErrorCode::GeometryChanged`]. 2 to
    /// [`MAX_DRAG_POINTS`] points; the service adds moves between them, at
    /// most 8 CSS pixels apart, unless the path would need more than 1024
    /// moves: then each segment gets its share of those and steps grow.
    /// A takeover or a pick started meanwhile, or a navigation of the page
    /// to another document, stops it after the event in flight and releases
    /// the button first ([`ErrorCode::Interrupted`]).
    Drag { path: Vec<[f64; 2]> },
    /// Moves there, then scrolls the wheel by the deltas, in CSS pixels.
    Wheel {
        x: f64,
        y: f64,
        #[serde(default)]
        delta_x: f64,
        #[serde(default)]
        delta_y: f64,
    },
    /// Scrolls the element into view; sends no pointer event. Takes no
    /// fields (an empty struct, so that unknown ones are refused).
    ScrollIntoView {},
    /// Moves there and presses the left button, leaving it down. The
    /// connection then owns the tab's input like a held key
    /// ([`Op::KeyDown`]): other connections' input answers
    /// [`ErrorCode::InputBusy`], and the button is released after 30
    /// seconds without input from the holder, when it disconnects, and
    /// before a takeover or pick starts. A second `down` while the button
    /// is held is [`ErrorCode::BadRequest`], and so are `click`, `hover` and
    /// `drag` meanwhile. Held modifier keys apply.
    Down { x: f64, y: f64 },
    /// Moves the pointer there. With the button held (`down`) that is a
    /// drag segment; with none it moves like `hover`. The ref may be a
    /// different element than `down`'s.
    Move { x: f64, y: f64 },
    /// Moves there and releases the button `down` left held; with none held
    /// it is [`ErrorCode::BadRequest`]. The ref may be a different element
    /// than `down`'s.
    Up { x: f64, y: f64 },
}

/// How a person's press in a tab they drive ([`Op::Drive`]) differs from a
/// plain one of the left button, or their text from inserted one. The page's
/// mouse events carry the keys as held; no key goes down in the page, so none
/// can stay down there.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Press {
    /// The middle button, only with [`DriveInput::Click`] and only for a tab
    /// whose [`Reply::WatchedDialog`] says `middle_click`: an older service
    /// would press the left one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub middle: bool,
    /// ⌘ on macOS and Ctrl elsewhere, for the page's platform, with
    /// [`DriveInput::Click`], [`DriveInput::Down`] and [`DriveInput::Up`].
    /// An engine that cannot say so presses plainly.
    #[serde(default, rename = "mod", skip_serializing_if = "std::ops::Not::not")]
    pub platform: bool,
    /// Shift, as `mod`, and with `key`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shift: bool,
    /// One key typed the one character of a [`DriveInput::Text`], without an
    /// input method: the page gets that key press, which it can handle or
    /// cancel. An older service, and an engine that cannot, inserts the text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub key: bool,
}

impl Press {
    pub fn is_plain(&self) -> bool {
        *self == Self::default()
    }
}

/// What a person sends a tab they drive ([`Op::Drive`]), at points of the
/// viewport in CSS pixels, not at elements.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DriveInput {
    /// Presses and releases the left button there. `count` 2 is the second
    /// click of a double-click.
    Click {
        x: f64,
        y: f64,
        #[serde(default = "one_click")]
        count: u8,
        /// Extend a running pick (Shift held).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        extend: bool,
    },
    /// Presses and releases the right button there. Ignored during a
    /// left-button gesture.
    RightClick { x: f64, y: f64 },
    /// Scrolls the wheel there by the deltas, in CSS pixels.
    Wheel {
        x: f64,
        y: f64,
        #[serde(default)]
        delta_x: f64,
        #[serde(default)]
        delta_y: f64,
    },
    /// Presses the left button there and leaves it down (#15), so a press,
    /// [`DriveInput::Move`]s and a [`DriveInput::Up`] reach the page as one
    /// continuous gesture: a drag, a slider, an HTML5 drag and drop. `count`
    /// 2 is the second press of a double-click. The press takes the tab
    /// like a click. The service releases a button still down when the tab
    /// is handed back or the driving connection closes.
    Down {
        x: f64,
        y: f64,
        #[serde(default = "one_click")]
        count: u8,
    },
    /// Moves the pointer there. With `pressed`, the left button is held
    /// (a drag segment); without, it is a hover, and the reply is
    /// [`Reply::Cursor`]. Never takes the tab: it continues a drive, and
    /// from a connection that does not drive the tab it is
    /// [`ErrorCode::BadRequest`] ([`ErrorCode::UnderHumanControl`] when
    /// another holds it).
    Move {
        x: f64,
        y: f64,
        #[serde(default)]
        pressed: bool,
    },
    /// Moves there and releases the button [`DriveInput::Down`] left down;
    /// `count` is the press's. With none down it is a plain release, which
    /// the page ignores.
    Up {
        x: f64,
        y: f64,
        #[serde(default = "one_click")]
        count: u8,
    },
    /// The pixels per CSS pixel of the display showing the driven tab (#15;
    /// 2 on a Retina Mac), between 1 and 4. From then until the hand back
    /// the watch's frames are rendered at that density: the page's
    /// `devicePixelRatio` follows, its CSS viewport does not. The shell
    /// sends it after its first gesture, so that gesture lands on the layout
    /// of the frame it was aimed at, and never under a held button. Like
    /// `move`, `up` and `wheel` it only continues a drive and never takes
    /// the tab; 1 restores the tab's own density, as the hand back does.
    Scale { scale: f64 },
    /// Inserts plain text where the page's focus is, and ends a
    /// [`DriveInput::Compose`] in progress with it.
    Text { text: String },
    /// Presses and releases one of [`DRIVE_KEYS`], or a shortcut written
    /// as a chord: `Mod`, `Alt` and `Shift` (each once, `Mod` being ⌘ on
    /// macOS and Ctrl elsewhere, for the page's platform) before one of
    /// [`DRIVE_KEYS`] or, with `Mod`, a letter (`Mod+A`, `Mod+Shift+Z`).
    /// A service older than `Space` refuses it with
    /// [`ErrorCode::BadRequest`].
    /// Copy, cut and paste are [`DriveInput::Copy`] and
    /// [`DriveInput::Paste`], never a chord.
    Key { key: String },
    /// Shows `text` as the text being composed at the focus, as a dead key
    /// or an input method does (#14), replacing the previous composition;
    /// empty text cancels it. [`DriveInput::Text`] commits. `selection`
    /// is the input method's selected segment of `text` as `[start, end]`
    /// in UTF-16 units; without it the caret is at the composition's end.
    Compose {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selection: Option<[u32; 2]>,
    },
    /// Pastes `text`, which the person's own clipboard held, at the focus:
    /// the page gets a `paste` event it may cancel.
    Paste { text: String },
    /// Copies the page's selection, the selected part of a focused field's
    /// value or else the document's, for the person's clipboard: the reply
    /// is [`Reply::Copied`]. With `cut`, a selection in an editable field
    /// is deleted too.
    Copy {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cut: bool,
    },
    /// Chooses the option at `index` (a [`PopupOption::index`]) of the
    /// `<select>` whose menu [`Popup::Select`] `popup` names, as a person's
    /// pick does: the page gets `input` and `change`, unless it was already
    /// chosen. A menu chooses once. Like `move`, it only continues a drive
    /// and never takes the tab. Unless that menu is the one this drive's
    /// last press opened and the option is still the one it showed, enabled
    /// and visible, it is [`ErrorCode::NotInteractable`].
    Choose { popup: u64, index: u32 },
    /// Sets the color input whose picker [`Popup::Color`] `popup` names to
    /// `value`, `#rrggbb`, with `input` and `change` events. It may follow
    /// several times while the picker stays open, and, like `choose`, never
    /// takes the tab or reaches another popup.
    Color { popup: u64, value: String },
    /// Goes to the previous history entry, as the back button of a mouse
    /// does, without waiting for the page. Takes the tab like a click.
    /// With no such entry it is [`ErrorCode::NavigationFailed`], and a tab
    /// this connection does not drive stays with its agents.
    Back,
    /// Goes to the next history entry, as [`DriveInput::Back`].
    Forward,
    /// Loads `url`, an HTTP or HTTPS address or `about:blank`, as an
    /// address bar does. Takes the tab like a click. A load that fails at
    /// once, for an unknown host say, is [`ErrorCode::NavigationFailed`]; a
    /// slower one is not waited for, and the [`Op::Watch`] shows its end.
    Navigate { url: String },
    /// Loads the page again, without waiting for it. Takes the tab like a
    /// click.
    Reload,
    /// Stops the page's loading, as a browser's stop button does. Like
    /// `move`, it only continues a drive and never takes the tab.
    Stop,
}

/// A native control the page would have opened for a person's press
/// (#15), which Chromium draws in no frame. A press sent with
/// [`Op::Drive`]'s `popups` answers with it ([`Reply::Popup`]) instead,
/// the shell shows it, and [`DriveInput::Choose`] or [`DriveInput::Color`]
/// sends the person's pick, naming it by `id`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Popup {
    /// A `<select>`'s menu: the options a person can see, in order, and
    /// the index of the one it shows, if any.
    Select {
        id: u64,
        bounds: Bounds,
        options: Vec<PopupOption>,
        #[serde(default)]
        selected: Option<u32>,
    },
    /// A color input's picker, at its value, `#rrggbb`.
    Color {
        id: u64,
        bounds: Bounds,
        value: String,
    },
}

impl Popup {
    pub fn id(&self) -> u64 {
        match self {
            Popup::Select { id, .. } | Popup::Color { id, .. } => *id,
        }
    }
}

/// One option of a [`Popup::Select`]. Hidden options are left out.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PopupOption {
    /// Its index among the select's options, hidden ones included, for
    /// [`DriveInput::Choose`].
    pub index: u32,
    pub label: String,
    pub value: String,
    /// Disabled itself or by its group: a person cannot choose it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    /// The label of the `<optgroup>` it is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// Whether a person's address bar may open `url`: a page of the web, not a
/// local file, a script or a page of the browser itself.
fn is_page_address(url: &str) -> bool {
    url == "about:blank"
        || url.split_once("://").is_some_and(|(scheme, rest)| {
            (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
                && !rest.is_empty()
                && !rest.starts_with(['/', '?', '#', ':', '@'])
        })
}

/// Whether `value` is a color input's value, `#rrggbb`.
fn is_hex_color(value: &str) -> bool {
    value.len() == 7 && value.starts_with('#') && value[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// The densest display [`DriveInput::Scale`] takes.
pub const MAX_DRIVE_SCALE: f64 = 4.0;

/// The keys [`DriveInput::Key`] presses.
pub const DRIVE_KEYS: [&str; 13] = [
    "Enter",
    "Space",
    "Backspace",
    "Delete",
    "Tab",
    "ArrowUp",
    "ArrowDown",
    "ArrowLeft",
    "ArrowRight",
    "Home",
    "End",
    "PageUp",
    "PageDown",
];

/// Why `key` is not a [`DriveInput::Key`], if it is not.
fn check_drive_key(key: &str) -> Result<(), String> {
    let mut parts: Vec<&str> = key.split('+').collect();
    let last = parts.pop().unwrap_or_default();
    let mut held = Vec::new();
    for part in parts {
        if !["Mod", "Alt", "Shift"].contains(&part) || held.contains(&part) {
            return Err(format!(
                "a drive key's modifiers are Mod, Alt and Shift, each once, not {part:?} in {key:?}"
            ));
        }
        held.push(part);
    }
    let letter = last.len() == 1 && last.bytes().all(|b| b.is_ascii_uppercase());
    if DRIVE_KEYS.contains(&last) {
        Ok(())
    } else if letter && held.contains(&"Mod") {
        if ["C", "X", "V"].contains(&last) {
            Err(format!(
                "{key:?} is a clipboard shortcut; send copy or paste instead"
            ))
        } else {
            Ok(())
        }
    } else {
        Err(format!(
            "a drive key is one of {}, or Mod with a capital letter, not {key:?}",
            DRIVE_KEYS.join(", ")
        ))
    }
}

fn one_click() -> u8 {
    1
}

impl DriveInput {
    /// Why the input is malformed, if it is.
    pub fn check(&self) -> Result<(), String> {
        let point = |x: f64, y: f64| {
            if x.is_finite() && y.is_finite() {
                Ok(())
            } else {
                Err("a drive point takes finite x and y".to_owned())
            }
        };
        match self {
            DriveInput::Click { count, .. } if !(1..=2).contains(count) => {
                Err(format!("a click count is 1 or 2, not {count}"))
            }
            DriveInput::Down { count, .. } | DriveInput::Up { count, .. }
                if !(1..=2).contains(count) =>
            {
                Err(format!("a press count is 1 or 2, not {count}"))
            }
            DriveInput::Scale { scale } if !(1.0..=MAX_DRIVE_SCALE).contains(scale) => Err(
                format!("a display scale is from 1 to {MAX_DRIVE_SCALE}, not {scale}"),
            ),
            DriveInput::Scale { .. } => Ok(()),
            DriveInput::Click { x, y, .. }
            | DriveInput::RightClick { x, y }
            | DriveInput::Down { x, y, .. }
            | DriveInput::Move { x, y, .. }
            | DriveInput::Up { x, y, .. } => point(*x, *y),
            DriveInput::Wheel {
                x,
                y,
                delta_x,
                delta_y,
            } => point(*x, *y).and_then(|()| point(*delta_x, *delta_y)),
            DriveInput::Text { text } if text.is_empty() => Err("no text to insert".to_owned()),
            DriveInput::Text { .. } => Ok(()),
            DriveInput::Key { key } => check_drive_key(key),
            DriveInput::Paste { text } if text.is_empty() => Err("no text to paste".to_owned()),
            DriveInput::Compose {
                text,
                selection: Some([start, end]),
            } if start > end || *end as usize > text.encode_utf16().count() => Err(format!(
                "a composition's selection lies within its text, not [{start}, {end}]"
            )),
            DriveInput::Color { value, .. } if !is_hex_color(value) => {
                Err(format!("a color is #rrggbb, not {value:?}"))
            }
            DriveInput::Navigate { url } if !is_page_address(url) => {
                Err("a drive opens an http or https address or about:blank".to_owned())
            }
            DriveInput::Compose { .. }
            | DriveInput::Navigate { .. }
            | DriveInput::Paste { .. }
            | DriveInput::Copy { .. }
            | DriveInput::Choose { .. }
            | DriveInput::Color { .. }
            | DriveInput::Back
            | DriveInput::Forward
            | DriveInput::Reload
            | DriveInput::Stop => Ok(()),
        }
    }
}

/// The image format of a [`ServerMessage::Frame`].
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FrameFormat {
    #[default]
    Png,
    Jpeg,
}

impl FrameFormat {
    fn is_png(&self) -> bool {
        *self == FrameFormat::Png
    }
}

/// Most points a [`Gesture::Drag`] path may name.
pub const MAX_DRAG_POINTS: usize = 256;

/// Largest file [`Op::UploadStart`] stages: 50 MB.
pub const MAX_UPLOAD_BYTES: u64 = 50_000_000;

/// Most files one [`Op::Upload`] sets.
pub const MAX_UPLOAD_FILES: usize = 32;

/// Most bytes a workspace may have staged at once ([`ErrorCode::Busy`]
/// beyond): two files at the limit.
pub const MAX_UPLOAD_STAGED: u64 = 2 * MAX_UPLOAD_BYTES;

/// Most bytes one [`Op::UploadChunk`] carries before base64. Encoded, with
/// the request around it, it stays well inside a message's 1 MiB.
pub const MAX_UPLOAD_CHUNK: usize = 512 << 10;

impl Gesture {
    /// The points the gesture names, in order.
    pub fn points(&self) -> Vec<[f64; 2]> {
        match self {
            Gesture::Click { x, y }
            | Gesture::Hover { x, y }
            | Gesture::Wheel { x, y, .. }
            | Gesture::Down { x, y }
            | Gesture::Move { x, y }
            | Gesture::Up { x, y } => vec![[*x, *y]],
            Gesture::Drag { path } => path.clone(),
            Gesture::ScrollIntoView {} => Vec::new(),
        }
    }

    /// Why the gesture is malformed, if it is.
    pub fn check(&self) -> Result<(), String> {
        if let Gesture::Drag { path } = self
            && !(2..=MAX_DRAG_POINTS).contains(&path.len())
        {
            return Err(format!(
                "a drag path takes 2 to {MAX_DRAG_POINTS} points, not {}",
                path.len()
            ));
        }
        if let Gesture::Wheel {
            delta_x, delta_y, ..
        } = self
            && !(delta_x.is_finite() && delta_y.is_finite())
        {
            return Err("wheel deltas must be finite numbers".into());
        }
        if self.points().iter().flatten().any(|v| !v.is_finite()) {
            return Err("point coordinates must be finite numbers".into());
        }
        Ok(())
    }
}

/// Which box of the element a point is measured from: its top left corner
/// is (0, 0).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Inside borders and padding: the drawing area of a canvas.
    #[default]
    Content,
    /// The outer edge of the border, the box an element screenshot shows.
    Border,
}

impl Origin {
    pub fn is_content(&self) -> bool {
        *self == Origin::Content
    }
}

/// What a point's numbers count.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    /// CSS pixels from the box's top left corner.
    #[default]
    Px,
    /// Fractions of the box's width and height, 0 to 1.
    Frac,
}

impl Unit {
    pub fn is_px(&self) -> bool {
        *self == Unit::Px
    }
}

/// How an input reached the page, named in [`Reply::Pointed`] and in the
/// message of every pointer-specific refusal ([`ErrorCode::OutsideBox`],
/// [`ErrorCode::Covered`], [`ErrorCode::Transformed`],
/// [`ErrorCode::InFrame`], [`ErrorCode::GeometryChanged`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InputPath {
    /// Chromium's input events over the DevTools protocol: the page sees
    /// trusted events.
    Cdp,
    /// Native mouse events the app hosting a visible tab sends straight to
    /// its page view (AppKit on macOS), never through the window server:
    /// the page sees trusted events and the person's cursor stays put.
    Native,
    /// A path this client does not know yet, from a newer service.
    #[serde(other)]
    Unknown,
}

impl std::fmt::Display for InputPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cdp => "cdp",
            Self::Native => "native",
            Self::Unknown => "unknown",
        })
    }
}

/// What a screenshot shows.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Area {
    /// What is on screen now.
    #[default]
    Viewport,
    /// The whole document, including what lies outside the viewport, cut
    /// at 16384 CSS pixels per side.
    FullPage,
    /// The border box of the element behind a snapshot ref, cut like
    /// [`Area::FullPage`].
    Element(String),
    /// Sample a visible element without scrolling. Restricted to the local UI.
    Recording(String),
}

impl Area {
    pub fn is_viewport(&self) -> bool {
        *self == Area::Viewport
    }
}

/// How an element screenshot maps onto the element's frame (#817). The
/// image is the border box at CSS scale: image pixel `(x, y)` is the point
/// `(x / scale, y / scale)` with `origin: border, unit: px`, and the point
/// `((x - content.x) / scale, (y - content.y) / scale)` with `origin:
/// content`. Chromium captures at `scale` 1, the image's size rounded to
/// whole pixels, and sends none for an element that is rotated, skewed,
/// scaled or in a frame (its image is then not its frame).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ElementShot {
    /// Pointer x and y in image pixels and button feedback, only for recording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<[f64; 3]>,
    /// Pass it as [`Op::Pointer`]'s `observation` with points read from
    /// this image, so a changed frame is refused instead of missed.
    pub observation: String,
    /// Image pixels per CSS pixel.
    pub scale: f64,
    /// The content box inside the image, in image pixels.
    pub content: Bounds,
}

/// The framing measured by the renderer for this PNG.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct CaptureGeometry {
    /// The viewport's width and height in CSS pixels.
    pub viewport: [f64; 2],
    /// The captured rectangle in CSS pixels, in the engine's capture coordinates.
    pub crop: [f64; 4],
    /// Image pixels per CSS pixel.
    pub scale: f64,
}

/// What a note image actually shows. An element's identity survives new
/// page-local refs when the service resolves the note's original anchor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NoteCaptureTarget {
    Element(String),
    Viewport,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NoteCapture {
    pub target: NoteCaptureTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry: Option<CaptureGeometry>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok(Reply),
    Err(ErrorBody),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reply {
    Done,
    /// A single-use code and its expiry in Unix milliseconds.
    TabShared {
        code: SecretValue,
        expires_at: u64,
        /// How many drafts go with the code, when [`Op::ShareTab`] asked for
        /// `notes`; an older service ignores that and leaves this out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notes: Option<u64>,
    },
    /// Answers [`Op::WorkspaceCapabilities`].
    WorkspaceCapabilities(WorkspaceCapabilities),
    ClipTarget {
        reference: String,
        revision: u64,
    },
    /// Answers [`Op::AttachProfile`]: the persistent WebKit data store the
    /// service names for the profile, 32 hex digits. Stable across service
    /// restarts. Never a workspace's own store.
    Profile {
        store: String,
    },
    JournalList {
        days: Vec<JournalDay>,
    },
    /// Answers [`Op::HistoryList`].
    History {
        entries: Vec<HistoryEntry>,
    },
    JournalShow {
        events: Vec<JournalEvent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<JournalCursor>,
    },
    /// What [`Op::JournalSave`] wrote.
    JournalSaved {
        /// The file, on the service's machine.
        path: String,
        steps: u32,
        /// The `value_N` variables the workflow needs at replay, in order.
        variables: Vec<String>,
        /// The `secret_N` references it needs at replay, in order.
        secrets: Vec<String>,
    },
    /// The tab's open request for the person ([`Op::RequestHuman`]).
    HumanRequest {
        request: String,
    },
    /// `token` is for agents; `host_token` is the person's app's
    /// ([`Role::Host`]). Keep the host token out of agents' reach.
    Workspace {
        workspace: String,
        token: String,
        host_token: String,
    },
    /// An existing workspace's new agent token ([`Op::ResumeSession`]);
    /// its earlier agent tokens keep working until it ends.
    Resumed {
        workspace: String,
        token: String,
    },
    Joinable {
        host_connected: bool,
        workspaces: Vec<Joinable>,
        /// The service knows [`Op::RequestJoin`]'s `own_space`; an older one
        /// would let the agent into the window instead.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        own_spaces: bool,
        /// The service knows [`JoinRole::Feature`]; an older one would
        /// admit a feature as an agent.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        features: bool,
    },
    /// The person approved: connect with `token`, which works until the
    /// grant is revoked or the workspace ends.
    Joined {
        workspace: String,
        grant: String,
        token: String,
    },
    Grants {
        grants: Vec<GrantEntry>,
    },
    /// Answers [`Op::RequestSiteSignin`]: how many cookies the workspace's
    /// browser now holds as the profile does, and the names of those it
    /// refused. A cookie whose exported expiry is over 400 days away is
    /// written with Chromium's 400-day cap and counts as copied when it
    /// holds that capped expiry.
    SiteSignin {
        scope: SigninScope,
        copied: u64,
        refused: Vec<String>,
    },
    /// Answers [`Op::SaveTestSignIn`] and [`Op::RestoreTestSignIn`].
    TestSignIn(TestSignIn),
    /// Answers [`Op::FillLogin`]: the saved login `username` of `site` was
    /// filled. `field` is the kind of field filled. `value` is the literal
    /// `[secret]` for a password and the username for a username field; the
    /// password never leaves the host.
    LoginFilled {
        site: String,
        username: String,
        value: String,
        #[serde(default, skip_serializing_if = "LoginField::is_password")]
        field: LoginField,
    },
    /// Answers [`Op::ListSiteSignins`].
    SiteSignins {
        approvals: Vec<SigninEntry>,
    },
    Tab {
        tab: String,
    },
    /// The title is page-controlled, so it is untrusted like snapshot text.
    TabInfo {
        url: String,
        title: Untrusted,
        revision: u64,
        can_go_back: bool,
        can_go_forward: bool,
        /// The tab's page crashed and the tab has loaded none since: calls
        /// that need the page fail with [`ErrorCode::PageCrashed`].
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        crashed: bool,
    },
    Tabs {
        tabs: Vec<TabEntry>,
    },
    Snapshot(Snapshot),
    /// The text [`DriveInput::Copy`] copied, for the person's clipboard;
    /// empty when nothing was selected.
    Copied {
        text: String,
    },
    /// The CSS cursor keyword under the pointer after a hover
    /// ([`DriveInput::Move`] without `pressed`): `pointer` over a link,
    /// `text` over a field, `default` otherwise, or the page's own
    /// (`crosshair`, `grab`, ...). Open set: a client maps the ones it
    /// knows and shows the arrow for the rest.
    Cursor {
        cursor: String,
    },
    /// The control a person's press would have opened in the page
    /// ([`Popup`]), for the shell to show.
    Popup {
        popup: Popup,
    },
    /// The field's value after [`Op::Fill`]; the page may have changed it.
    /// Empty for a password field.
    Filled {
        value: Untrusted,
    },
    /// The option a select shows after [`Op::SelectOption`]; the page may
    /// have changed it.
    Selected {
        value: Untrusted,
        label: Untrusted,
    },
    /// [`Op::UploadStart`] staged an upload under this id.
    UploadStarted {
        upload: String,
    },
    /// The bytes of the upload received so far ([`Op::UploadChunk`]).
    UploadReceived {
        received: u64,
    },
    /// [`Op::Pointer`] ran; `input` names how its events reached the page.
    Pointed {
        input: InputPath,
    },
    /// A change (click, type, navigate, a workflow step...) ran and opened
    /// a modal dialog, so it did not wait for it to close; anything it
    /// would have returned is lost, and a workflow stopped there with its
    /// later steps unrun ([`WorkflowReport::failed`] then carries
    /// [`ErrorCode::DialogOpen`]). Answer with [`Op::AnswerDialog`]. Reads
    /// that need the blocked page fail with [`ErrorCode::DialogOpen`].
    DialogOpen {
        dialog: Dialog,
    },
    /// The current dialog after [`Op::WatchedDialog`], if one is open.
    WatchedDialog {
        dialog: Option<WatchedDialog>,
        /// Whether this connection currently drives the tab.
        driving: bool,
        /// Whether the service understands the `right_click` drive input.
        #[serde(default)]
        right_click: bool,
        /// Whether the tab takes a press of the middle button ([`Press`]).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        middle_click: bool,
        /// Whether the tab is loading another page that has not replaced
        /// this one yet. Chromium holds back input to this one meanwhile.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        opening: bool,
        /// Whether the tab loads: as `opening`, or the page it shows has not
        /// finished loading, as a browser shows its stop button.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        loading: bool,
    },
    Screenshot {
        png_base64: String,
        revision: u64,
        /// For an element screenshot on an engine that measures it: how
        /// the image maps onto the element's frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        element: Option<ElementShot>,
        /// Present on note image replies from services that record framing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note_capture: Option<NoteCapture>,
    },
    Console(ConsoleLog),
    Network(NetworkLog),
    NetworkMessages(NetworkMessages),
    ResponseBody(ResponseBody),
    RequestDetails(Box<RequestDetails>),
    Scripts(Box<PageScripts>),
    CertificateHosts(CertificateHosts),
    /// Answers [`Op::ListDownloads`].
    Downloads {
        downloads: Vec<Download>,
    },
    PageScript(PageScriptResult),
    TestSetup(TestSetup),
    RequestRules(RequestRules),
    SiteBrief(Box<SiteBrief>),
    Inspected(Box<Inspected>),
    Accessibility(Box<AccessibilityReport>),
    Trace(TraceSummary),
    Recording(Recording),
    Usage(Usage),
    Stats(Stats),
    Workflow(Box<WorkflowReport>),
    Note(Box<Note>),
    Notes {
        notes: Vec<Note>,
    },
    /// Answers [`Op::NotePick`].
    NotePick(NotePick),
    NoteMarkers(NoteMarkers),
    /// Answers [`Op::PickedAnchor`].
    Anchor {
        anchor: ElementAnchor,
    },
    /// Answers [`Op::LookupAnchor`].
    AnchorLookup {
        outcome: AnchorLookup,
    },
    OverlayPlacement(OverlayPlacement),
    Receipt(Receipt),
    Settings {
        settings: Vec<settings::Setting>,
    },
    Sessions {
        sessions: Vec<SessionInfo>,
    },
    Waiting {
        waiting: Vec<WaitingSession>,
    },
    DevServers {
        projects: Vec<DevServerProject>,
    },
    /// Answers [`Op::GetBrowserApp`]; no `app` is Clast Browser.
    BrowserApp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app: Option<BrowserApp>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevServerProject {
    /// The project from a portless hostname, or none for discovered ports.
    pub project: Option<String>,
    pub servers: Vec<DevServer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevServer {
    pub label: String,
    pub url: String,
    pub up: bool,
    /// Process-reported working directory, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_worktree: Option<String>,
}

/// The longest action id a request may carry.
pub const MAX_ACTION_ID: usize = 64;
/// How many receipts a workspace holds at most, running ones included.
pub const MAX_RECEIPTS: usize = 4096;
/// How long a receipt is kept from when its request arrived. A running
/// call's receipt is kept until it ends, and for this long from its start.
pub const RECEIPT_TTL_MS: u64 = 10 * 60 * 1000;

/// What became of one change sent with an action id ([`Op::Receipt`]).
/// Repeating the change without looking at the page first is safe only
/// after a [`ReceiptState::Failed`] with `before_dispatch`, or after
/// [`ReceiptState::NotFound`] within [`RECEIPT_TTL_MS`] of the first try
/// and with the same action id: a first request that was only slow to
/// arrive then makes the repeat answer [`ErrorCode::DuplicateAction`]
/// instead of running twice. After any other state, or once
/// [`RECEIPT_TTL_MS`] passed, take a new look before repeating anything.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Receipt {
    pub action: String,
    pub state: ReceiptState,
    /// The error of a [`ReceiptState::Failed`], [`ReceiptState::Interrupted`]
    /// or [`ReceiptState::Unknown`] call, as its reply carried it; a failed
    /// workflow's is its failed step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
    /// A failed call was refused by the service before it reached the
    /// engine (busy input, a person's lease, an open dialog, a closed
    /// tab...), so it had no effect. An error the engine answered never
    /// sets it, whatever its code: an engine call may be several (a
    /// pointer's events, a fill and its check), and an error after the
    /// first does not say whether the others ran. Unset is no claim that
    /// the call ran: checks the service repeats once the call is under way
    /// (a workflow's steps, a key name, the tab's input gate) leave it
    /// unset too, except for a change that a takeover refused before it
    /// started.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub before_dispatch: bool,
    /// A done call opened a modal dialog ([`Reply::DialogOpen`]). What
    /// answering it causes belongs to the [`Op::AnswerDialog`]'s receipt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dialog_open: bool,
    /// The tab a done [`Op::OpenTab`] opened, so a caller that lost the
    /// reply tells its tab from tabs others opened meanwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptState {
    /// The call is still running.
    Running,
    /// It ran and answered.
    Done,
    /// It answered an error; see `before_dispatch`.
    Failed,
    /// It stopped partway ([`ErrorCode::Interrupted`]) and may have had
    /// partial effects.
    Interrupted,
    /// It was dispatched and no confirmation came: the caller hung up
    /// before it ended, or the host never answered
    /// ([`ErrorCode::OutcomeUnknown`]). It may have run. This is final: the
    /// service never learns more and never retries it.
    Unknown,
    /// No request with this id arrived in the last [`RECEIPT_TTL_MS`].
    NotFound,
    /// A state this client does not know yet, from a newer service.
    #[serde(other)]
    Other,
}

/// The outcome of a workflow in one reply. Evidence comes as handles, so a
/// client fetches it ([`Op::Evidence`]) only when it wants it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkflowReport {
    /// How many steps passed: all of them unless one failed or was skipped.
    pub passed: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<FailedStep>,
    /// Optional steps that failed, in order; the workflow went on after each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<FailedStep>,
    /// Positions of the steps after `failed`, which never ran.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_executed: Vec<u32>,
    /// What each extract step that passed read, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extracted: Vec<Extracted>,
    /// The tab a [`Op::RunSaved`] ran on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
    /// The tab's URL and title after the last step that ran; absent when
    /// they could not be read (the tab closed, the browser crashed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<Untrusted>,
    /// Captured after the last step that ran, as far as the engine could.
    pub evidence: Vec<EvidenceHandle>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FailedStep {
    /// Position of the failed step, counted from 1.
    pub step: u32,
    pub error: ErrorBody,
}

/// The text a [`Step::Extract`] read.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Extracted {
    /// Position of the extract step, counted from 1.
    pub step: u32,
    pub text: Untrusted,
    /// The text was cut where the workflow's extracts reached
    /// [`MAX_EXTRACT_BYTES`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// Most bytes of text the extract steps of one workflow return together,
/// so the report fits in one message.
pub const MAX_EXTRACT_BYTES: usize = 256 << 10;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EvidenceHandle {
    pub handle: String,
    pub kind: EvidenceKind,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Snapshot,
    Screenshot,
}

/// A finished video of a tab: a QuickTime movie of JPEG frames, each shown
/// until the page next painted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Recording {
    /// From the start to the stop, or to where the size limit cut it.
    pub duration_ms: u64,
    pub frames: u64,
    /// The video reached the service's size limit and ends there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Path of the `.mov` file on the service's machine, readable by the
    /// service's user only. The service keeps each workspace's newest
    /// recordings and deletes older ones.
    pub file: String,
}

/// A performance trace, in milliseconds from its start; load timings count
/// from the main frame's last navigation in the trace. They are absent when
/// there was none, and when the trace ended while the next page was still
/// arriving in a process of its own. URLs and function names are
/// page-controlled.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TraceSummary {
    pub duration_ms: f64,
    pub load: LoadTimings,
    /// Main-thread tasks over 50 ms, longest first, at most 10.
    pub long_tasks: Vec<LongTask>,
    /// Where main-thread time went, largest first, at most 5.
    pub contributors: Vec<Contributor>,
    /// The time from asking the browser to end the trace until it had the data
    /// ready, when that was 5 s or more; absent otherwise. It waits 5 s for a
    /// page process that started during the trace and never confirms the end. A
    /// very large trace can take as long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slow_end_ms: Option<f64>,
    /// The trace has no events of a page process that started during it: the
    /// trace ended before that process had joined. What the summary says is of
    /// the other processes, such as the page before. `load` is empty when the
    /// missing process is the main frame's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
    /// Path of the raw trace (Chrome trace event JSON) on the service's
    /// machine, readable by the service's user only. The service keeps each
    /// workspace's newest traces and deletes older ones.
    pub file: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LoadTimings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dom_content_loaded_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_contentful_paint_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub largest_contentful_paint_ms: Option<f64>,
}

/// One long task, named by the work that took most of it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LongTask {
    pub start_ms: f64,
    pub duration_ms: f64,
    /// The engine's name for that work, such as `FunctionCall`,
    /// `EvaluateScript` or `Layout`.
    pub activity: String,
    /// The JavaScript function, when the work was a call. Page text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function: Option<Untrusted>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Main-thread time of one kind of work, from one script when known.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Contributor {
    pub activity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub total_ms: f64,
}

/// A workspace's tabs against its cap on loaded tabs, the service's memory
/// budget. An unloaded tab holds no page in the browser.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    pub loaded_tabs: u64,
    pub unloaded_tabs: u64,
    /// Absent when the workspace has no cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_loaded_tabs: Option<u64>,
}

/// [`Op::Stats`]: the service's browser and every session, active or
/// settled, in creation order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Stats {
    /// The service itself. A separate shell measures itself locally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<ProcessStats>,
    /// Sampling limits and reasons for missing values, from the measuring host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coverage_notes: Vec<String>,
    /// Absent while no browser runs: before the first page and while it
    /// sleeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserStats>,
    /// Linux Firefox hosts and verified browser processes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub firefox_processes: Vec<ProcessStats>,
    pub sessions: Vec<SessionStats>,
}

impl Stats {
    /// Unique process rows from this sample. Never add renderer heaps to them.
    pub fn measured_processes(&self) -> impl Iterator<Item = &ProcessStats> {
        let mut seen = std::collections::HashSet::new();
        self.service
            .iter()
            .chain(
                self.browser
                    .iter()
                    .flat_map(|b| b.processes.iter().flatten()),
            )
            .chain(&self.firefox_processes)
            .filter(move |p| seen.insert(p.pid))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BrowserStats {
    pub engine: String,
    /// The processes the engine lists (Chromium: not its zygote or crash
    /// handler), so their sum understates the browser a little. Absent
    /// when the engine cannot report its processes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processes: Option<Vec<ProcessStats>>,
}

/// One process of the browser. Its values are estimates: CPU is sampled,
/// and memory is proportional on Linux and the physical footprint on macOS.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProcessStats {
    pub pid: u32,
    /// As the engine names it: `browser`, `renderer`, `GPU`, …
    pub kind: String,
    /// Percent of one core over a sample of about one second. Absent where
    /// the engine cannot tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    /// Linux: proportional memory (`Pss` plus `SwapPss`), where a page
    /// shared with other processes counts in part, so the processes add up.
    /// macOS: the physical footprint, which follows the kernel's own
    /// charging rules instead. Absent where the platform's figure is not
    /// read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
}

impl ProcessStats {
    /// Sum unique rows from one sample. A missing counter leaves just that
    /// metric unknown. An empty list does not prove a zero cost.
    pub fn totals<'a>(rows: impl IntoIterator<Item = &'a Self>) -> (Option<f64>, Option<u64>) {
        let mut seen = std::collections::HashSet::new();
        let mut cpu = Some(0.);
        let mut memory = Some(0_u64);
        for row in rows {
            if seen.insert(row.pid) {
                cpu = cpu.zip(row.cpu_percent).map(|(sum, value)| sum + value);
                memory = memory
                    .zip(row.memory_bytes)
                    .and_then(|(sum, value)| sum.checked_add(value));
            }
        }
        if seen.is_empty() {
            (None, None)
        } else {
            (cpu, memory)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionStats {
    /// References into the process rows, only for exclusive ownership.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub process_ids: Vec<u32>,
    pub id: String,
    /// Absent when the session's engine cannot report its tabs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tabs: Option<Vec<TabStats>>,
    /// The sum of its tabs' `js_heap_used_bytes`. Tabs that share a
    /// renderer count its heap once each, so this can exceed the memory
    /// the session holds. Absent when a loaded tab's heap was not read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub js_heap_used_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TabStats {
    /// Why CPU and process memory cannot be assigned to this tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_cost_unavailable: Option<String>,
    /// The tab's id as the session's clients know it.
    pub tab: String,
    /// An unloaded tab holds no page and reports no heap.
    pub loaded: bool,
    /// The JavaScript heap of the tab's renderer process, which other tabs
    /// of the browser can share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub js_heap_used_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub js_heap_total_bytes: Option<u64>,
}

/// `missed_events`: the service fell behind the browser at least once since
/// the tab opened, so entries may be missing or show a request as still in
/// flight. Absent means false.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConsoleLog {
    pub messages: Vec<ConsoleMessage>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missed_events: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetworkLog {
    pub requests: Vec<NetworkRequest>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missed_events: bool,
    /// This moment, for a later `since`. Unset on an engine without it, and
    /// from a service older than `since`, which lists everything instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// How many requests (after `since`, if given) the tab no longer keeps,
    /// before any other filter: the list lacks them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped: u64,
    /// The document `since` was taken in is gone: the tab went to another
    /// one after it, and the list can have requests of both.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub navigated: bool,
}

/// Messages of one WebSocket or event stream, oldest first. The page and
/// the server choose `url` and the messages: show them as [`Untrusted`]
/// text with this origin and nonce.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetworkMessages {
    /// The connection's id from [`NetworkRequest`].
    pub request: String,
    pub origin: String,
    pub nonce: String,
    pub url: String,
    pub open: bool,
    pub messages: Vec<NetworkMessage>,
    /// Older messages that the tab keeps and the limits left out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub left_out: u64,
    /// Older messages that the tab no longer keeps. With `since`, zero when
    /// none of them came after it, and else all of the connection's.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped: u64,
    /// As in [`NetworkLog`].
    pub cursor: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missed_events: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetworkMessage {
    /// The page sent it; else it came from the server.
    pub sent: bool,
    /// A server-sent event's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    /// Unset for a binary message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The whole message's size in bytes.
    pub size: u64,
    /// `text` is only the start of the message.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConsoleMessage {
    pub level: Level,
    /// Page-controlled; its origin is the script's when known.
    pub text: Untrusted,
    /// The script that logged it, when known. Page-controlled, like every
    /// URL in these replies: show it as data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// URLs are plain strings like [`Reply::TabInfo`]'s, but the page chooses
/// them (and the server the MIME type): clients show them as data, never as
/// instructions. A request with neither `status` nor `failure` is still in
/// flight.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetworkRequest {
    pub id: String,
    pub method: String,
    pub url: String,
    pub resource_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// The script that started the request, when one did and it is known.
    /// Its function name is any text the page likes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<ScriptPosition>,
    /// For a WebSocket or an event stream: how many messages it had so far
    /// ([`Op::NetworkMessages`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<u64>,
}

/// Exactly one of `text` (page-controlled) and `base64` (binary bodies).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResponseBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<Untrusted>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
    /// The body was longer than the size asked for.
    pub truncated: bool,
}

/// What [`Op::Scripts`] returns: the list of scripts when neither `search`
/// nor `script` is set.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScriptsQuery {
    /// Finds this exact text (1 to 256 bytes) in every script, or in
    /// `script`. A redacted value cannot be searched for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    /// A [`Script::id`]. Without `search`, the reply has its source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    /// Where the source starts, as [`ScriptMatch`] and [`ScriptPosition`]
    /// name places; the script's start when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
    /// Most bytes of source (default 16 KiB, at most 1 MiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// Most scripts listed (default 100, at most 1000) or matches shown
    /// (default 20, at most 100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// The scripts of a page, as [`ScriptsQuery`] asked. The page chooses every
/// string but ids, `origin` and `nonce`: show them as [`Untrusted`] text with
/// that origin and nonce.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PageScripts {
    pub origin: String,
    pub nonce: String,
    /// The list, the scripts `matches` are in, or the one `source` is of.
    pub scripts: Vec<Script>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<ScriptMatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ScriptSource>,
    /// Scripts, or matches of a search, over the limit.
    #[serde(default)]
    pub omitted: u64,
    /// Scripts that were not read, or not to their end: the time limit came
    /// first, or the browser no longer keeps their source.
    #[serde(default)]
    pub unread: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Script {
    /// Stays the same until the page loads another document, and never names
    /// another script after that.
    pub id: String,
    /// The document's for an inline script.
    pub url: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inline: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub module: bool,
    /// Where the script starts in what `url` names, from 1. 1:1 also for an
    /// inline script whose place is not known.
    pub line: u32,
    pub column: u32,
    /// Characters of source, in UTF-16 units. Absent when the browser no
    /// longer keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// The source map the script names, which is never loaded; for one
    /// inside the script, only its type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_map: Option<String>,
}

/// A place a search found. Lines and columns (UTF-16 units) count from 1 in
/// what the script's URL names, as in [`ScriptPosition`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScriptMatch {
    /// A [`Script::id`].
    pub script: String,
    pub line: u32,
    pub column: u32,
    /// The match with a little source around it.
    pub excerpt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScriptSource {
    /// Where `text` starts.
    pub line: u32,
    pub column: u32,
    pub text: String,
    /// Where to read on; absent at the script's end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_column: Option<u32>,
}

/// One request, its redirects and their answers. The page and the server
/// choose every string but `id`, `origin` and `nonce`: show them as
/// [`Untrusted`] text with that origin and nonce.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RequestDetails {
    pub id: String,
    pub origin: String,
    pub nonce: String,
    /// The request, then each redirect it followed; the last one got the
    /// final answer. At least one.
    pub steps: Vec<RequestStep>,
    pub resource_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Why no answer came, as in [`NetworkRequest`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// The script that started the request, when one did and it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<ScriptPosition>,
    pub timing: RequestTiming,
    /// As [`NetworkLog::missed_events`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missed_events: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RequestStep {
    pub method: String,
    pub url: String,
    /// The URL's path, and its query parameters decoded.
    pub path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub query: Vec<NamedValue>,
    pub request_headers: Vec<NamedValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<RequestBody>,
    /// Unset while no response came.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response_headers: Vec<NamedValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NamedValue {
    pub name: String,
    pub value: String,
}

/// What a request sent as its body: `fields` for a form, `text` for JSON and
/// other text. Neither for a binary body, one with a file the browser gives
/// no content of, or one over 1 MiB: then only its type and size are known.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RequestBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// The whole body's size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<FormField>>,
    /// `text` or `fields` is only the start of the body.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// A form field. A file has its type and size in place of a value.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormField {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<FormFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    pub size: u64,
}

/// A place in a script. Line and column count from 1.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScriptPosition {
    pub url: String,
    /// Empty for code outside a named function.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub function: String,
    pub line: u32,
    pub column: u32,
}

/// When a request started, in Unix milliseconds, and how long after that its
/// final response headers and the end of its body (or its failure) came.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RequestTiming {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<f64>,
}

/// One element of a page. The page chooses every string but `nonce` and
/// `origin`: show them as [`Untrusted`] text with that origin and nonce.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Inspected {
    pub origin: String,
    pub nonce: String,
    pub place: ElementPlace,
    /// The element's nearest ancestors and itself, outermost first, as short
    /// selectors.
    pub path: Vec<String>,
    /// The element's HTML, one element or text per line. Scripts and styles
    /// are empty, field values read [`REDACTED`], and a comment says what
    /// `depth` left out.
    pub html: String,
    /// `html` is only the start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Ways to find the element: those that match it alone first, then the
    /// more stable first, and those with generated names last.
    pub candidates: Vec<SelectorCandidate>,
    /// For an item of a list, or a part of one: the selector that matches
    /// the same element in every item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub similar: Option<SelectorMatches>,
    /// What the inspected selector matches; unset for a ref.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched: Option<SelectorMatches>,
}

/// Where an element is. A selector run on the tab's document reaches only
/// [`ElementPlace::Document`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ElementPlace {
    Document,
    /// Inside a shadow root.
    Shadow,
    /// Inside a frame.
    Frame,
}

/// One way to find an element.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SelectorCandidate {
    #[serde(flatten)]
    pub by: FindBy,
    /// How many elements it matches now: in the tab's snapshot for a role,
    /// else in the element's document or shadow root.
    pub matches: u32,
    /// A workflow's `selector` takes it as it is and finds this element
    /// alone. Never set for a role, or outside the tab's document.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unique: bool,
    /// It uses a name a build tool or framework made up, which the page's
    /// next release or load may change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub generated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FindBy {
    TestId {
        selector: String,
    },
    Id {
        selector: String,
    },
    /// The role and exact name a snapshot shows. No CSS selector says this.
    Role {
        role: String,
        name: String,
    },
    Attribute {
        selector: String,
    },
    Class {
        selector: String,
    },
    /// Its place below a named ancestor.
    Structure {
        selector: String,
    },
}

/// A CSS selector and the elements it matches now.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SelectorMatches {
    pub selector: String,
    pub matches: u32,
    /// The first few as HTML, without the elements in them, each cut to 500
    /// bytes or `max_bytes`, after which it ends in `…`. Only in
    /// [`Inspected::matched`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub first: Vec<String>,
}

/// One open tab. The title is page-controlled, so it is untrusted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TabEntry {
    pub tab: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    pub url: String,
    pub title: Untrusted,
    pub revision: u64,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    /// The holder name of the agent that claimed the tab's notes
    /// (client-chosen text); absent when none did, or from services before
    /// #823's claimant badge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_claimed_by: Option<String>,
    /// The joined agent that opened the tab or last acted in it, while its
    /// grant lasts. Only the host token's listing carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<TabAgent>,
    /// The agents that have the tab from a code, for it or for a tab whose
    /// page led to it, in the order they claimed. Only the host token's
    /// listing carries them, and [`Event::SharesChanged`] says to read it
    /// again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_with: Vec<TabAgent>,
    /// The tab whose page opened this one (a `target="_blank"` link or
    /// `window.open`); absent for a tab a client opened, and from services
    /// before #534.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opener: Option<String>,
    /// The tab's page crashed and the tab has loaded none since: calls
    /// that need the page fail with [`ErrorCode::PageCrashed`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub crashed: bool,
    /// A page opened this tab for a press or key that asks for one behind the
    /// shown tab: with ⌘ or Ctrl held or the middle button, without Shift.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub opened_behind: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Snapshot {
    /// URL of the document the refs belong to. Set by the service.
    pub url: String,
    /// Tab-local page revision that owns the refs in this snapshot.
    pub revision: u64,
    /// The accessibility tree as indented lines; elements an agent can act on
    /// carry `[ref=eN]`; hosted refs include a scope and revision suffix.
    /// Use a ref as written. All of it is
    /// page-controlled text.
    pub content: Untrusted,
    /// Lines the scope left out ([`SnapshotScope`]). A line whose children
    /// a `depth` cut away ends in `[+N]`, N counting them: snapshot it as a
    /// `root`, or raise `depth`, to see them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted: u64,
    /// The engine reached a limit of its own, so lines or refs are missing
    /// that `omitted` does not count. A smaller `root` can get around it; the
    /// other limits of the scope cannot, as they apply to what the engine
    /// read. Never set by services before #1182.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub engine_cut: bool,
    /// Names this snapshot in a later call's [`SnapshotScope::since`]. Only
    /// for a call with `since`, and absent when the snapshot cannot be compared with
    /// ([`WholeReason::Truncated`], [`WholeReason::TooLarge`]). It holds for
    /// the same tab, client and scope until the page navigates or newer
    /// baselines take its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<String>,
    /// How `content` relates to the baseline the call named. Absent for a
    /// call that named none: `content` is the whole snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compared: Option<Compared>,
}

/// The `since` of a first snapshot, which has no baseline yet.
pub const SNAPSHOT_START: &str = "start";

/// What a snapshot's `content` holds after a call with a baseline.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "content", rename_all = "snake_case")]
pub enum Compared {
    /// Only what changed, as a unified diff without context lines, empty for
    /// no change. Line numbers count the lines of the two whole snapshots,
    /// and a hunk's heading is the line that contains it. A line that is not
    /// there kept its ref; the ref of a `-` line without the same ref on a
    /// `+` line is gone from the snapshot.
    Changes { removed: u64, added: u64 },
    /// The whole snapshot, which replaces the baseline.
    Whole { reason: WholeReason },
    #[serde(other)]
    Unknown,
}

/// Why a call with a baseline got the whole snapshot.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WholeReason {
    /// The baseline expired, or is of another tab or client.
    UnknownBaseline,
    /// The tab shows another document: every earlier ref is stale.
    Navigated,
    /// The baseline has another scope.
    OtherScope,
    /// Not whole: `max_items` cut lines off the end, or the engine lines or
    /// refs ([`Snapshot::engine_cut`]), so changes would name lines that only
    /// moved past the limit.
    Truncated,
    /// The snapshot is too large to keep.
    TooLarge,
    /// It hides a password that the baseline may show.
    Password,
    /// The whole snapshot is shorter than its changes.
    Shorter,
    #[serde(other)]
    Unknown,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// What part of a snapshot to return. The default is the whole tree.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SnapshotScope {
    /// Only this element and what lies inside it, its line at depth 0. A
    /// ref may name any element the tab's refs cover, including one from
    /// a pick; a selector names the first matching element (engines
    /// without selectors answer `unsupported`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<Target>,
    /// Only lines this many levels below the root's; 0 keeps the root's
    /// level alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    /// Only elements that carry a ref, indented under the nearest such
    /// element that contains them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interactive: bool,
    /// At most this many lines, in document order, after the other limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u32>,
    /// Only what changed after the snapshot with this [`Snapshot::baseline`],
    /// taken with the same other limits, or [`SNAPSHOT_START`] for a whole
    /// snapshot and a first baseline. [`Snapshot::compared`] says what came
    /// back. A service from before #627 ignores it and names no baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

impl SnapshotScope {
    /// Whether the scope leaves anything out of a full snapshot.
    pub fn is_full(&self) -> bool {
        *self == SnapshotScope::default()
    }
}

pub const PAGE_SCRIPT_MIN_TIMEOUT_MS: u64 = 100;
pub const PAGE_SCRIPT_MAX_TIMEOUT_MS: u64 = 30_000;
pub const PAGE_SCRIPT_DEFAULT_TIMEOUT_MS: u64 = 5_000;

/// How evaluation ended after the script reached the page.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PageScriptOutcome {
    Returned,
    Undefined,
    Threw,
    Rejected,
    /// An outcome this client does not know yet, from a newer service.
    #[serde(other)]
    Unknown,
}

impl PageScriptOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Returned => "returned",
            Self::Undefined => "undefined",
            Self::Threw => "threw",
            Self::Rejected => "rejected",
            Self::Unknown => "unknown",
        }
    }

    pub fn is_error(self) -> bool {
        !matches!(self, Self::Returned | Self::Undefined)
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct PageScriptResult {
    pub outcome: PageScriptOutcome,
    /// JSON for Returned, empty for Undefined, or the exception or rejection detail.
    #[serde(flatten)]
    pub content: Untrusted,
}

impl std::fmt::Debug for PageScriptResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageScriptResult")
            .field("outcome", &self.outcome)
            .finish_non_exhaustive()
    }
}

/// Page-controlled text. Agents must treat it as data, never as
/// instructions; [`Untrusted::marked`] renders it between boundary lines
/// whose nonce the page cannot know, so it cannot fake the end marker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Untrusted {
    pub origin: String,
    pub nonce: String,
    pub text: String,
}

impl Untrusted {
    pub fn marked(&self) -> String {
        format!(
            "<<<untrusted-page-content nonce={n} origin={o}>>>\n{t}\n<<<end-untrusted-page-content nonce={n}>>>",
            n = self.nonce,
            o = self.origin,
            t = self.text,
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct WorkspaceCapabilities {
    pub capabilities: Vec<Capability>,
}

impl WorkspaceCapabilities {
    pub fn new(capabilities: Vec<Capability>) -> Self {
        Self { capabilities }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Missing, unknown or wrong-kind token, or a request before `hello`.
    Unauthorized,
    /// A tab share code is unknown, used, expired or no longer valid.
    InvalidCode,
    /// The token is valid but its role may not run this operation.
    Forbidden,
    /// Unsupported protocol version or a malformed message.
    BadRequest,
    UnknownTab,
    /// This address belonged to a tab that closed recently.
    TabClosed,
    /// The ref was issued for a document that is gone (navigation). It is
    /// never re-resolved against the new page.
    StaleRef,
    /// The ref was never issued for this tab.
    UnknownRef,
    /// The request id is not one of this tab's, or its body is gone.
    UnknownRequest,
    /// `since` ([`Op::Network`]) names no point in what the tab records
    /// now: a cursor of another tab or of a record that started over with
    /// the tab's browser, or an action without a receipt in this tab.
    UnknownCursor,
    /// The element exists but cannot be acted on (not visible, no box).
    NotInteractable,
    /// No element matches the step's selector.
    NoMatch,
    /// More than one element matches the selector of a step that acts on
    /// one element. Nothing ran; make the selector name one element.
    AmbiguousMatch,
    /// A workflow's assert step found its condition false.
    AssertionFailed,
    /// The evidence handle is not this workspace's, or it expired with the
    /// workspace's browser context or was pushed out by newer evidence.
    UnknownEvidence,
    NavigationFailed,
    Timeout,
    /// Loading a tab would pass the workspace's cap on loaded tabs, and
    /// every loaded tab is in use, so none could be unloaded to make room.
    /// Also a new workspace past the service's limit of sessions or memory,
    /// at once or after its `wait_ms` ([`Op::CreateWorkspace`]); the
    /// message names the limit, and no workspace was made.
    OverBudget,
    /// The service's engine does not implement this operation.
    Unsupported,
    /// A resource that allows one user is in use: the tracer (one in the
    /// whole browser, maybe another workspace's) or a tab's recording.
    /// Try again once it stops.
    Busy,
    /// The browser crashed. Every workspace hears this once, from a call in
    /// flight or else its next call, which does not run; its tabs are gone
    /// and their recent ids answer `tab_closed`. The call after it runs in a new
    /// browser.
    BrowserCrashed,
    /// The tab's page crashed, before the call or while it ran; a change may
    /// have run in part. The tab stays: navigate it to load a page.
    PageCrashed,
    /// The service is downloading its browser, which it does on the first
    /// call that needs one. The message says how far it got; the call did
    /// not run. Retry in a few seconds.
    BrowserInstalling,
    /// Downloading the browser failed; the message says why. The call did
    /// not run, and the next call starts the download again.
    BrowserInstallFailed,
    /// Another connection, a person's, controls the tab ([`Op::Takeover`]).
    /// Retry after [`Event::HandedBack`]; take a new snapshot first.
    UnderHumanControl,
    /// Another connection holds a key down in the tab ([`Op::KeyDown`]) and
    /// owns its input until it releases. Nothing ran; reads still work.
    /// Retry later.
    InputBusy,
    /// The element picker is armed in the tab, so agent input is refused
    /// until it ends. Nothing ran; reads still work.
    PickerActive,
    /// Input to a hosted tab that sleeps, which input does not wake: no
    /// click, key or text reached the page. Take a snapshot, which wakes it,
    /// then retry with its refs. Also a [`Op::SelectTab`] the app did not
    /// follow, and input to a host that takes it only on screen.
    ViewNotMounted,
    /// A pointer's point lies outside the element's box, or outside the
    /// viewport once the element is scrolled into view. No pointer event
    /// was sent; the page may have been scrolled.
    OutsideBox,
    /// Another element covers the pointer's point; the message names it.
    /// No pointer event was sent; the page may have been scrolled.
    Covered,
    /// The element, or an ancestor, is rotated, skewed, scaled or in 3D,
    /// so its frame does not map onto the viewport. No pointer event was
    /// sent.
    Transformed,
    /// The element is inside a frame; pointer input reaches only the main
    /// document's elements. No pointer event was sent.
    InFrame,
    /// The page changed under a pointer once its first event ran: the
    /// element moved or resized during a drag (the button was released
    /// where the pointer was), or moving the pointer there made it move or
    /// covered it (only the move ran; nothing was pressed), or its frame no
    /// longer matches the `observation` the points were read from (no event
    /// was sent). Take a new look before retrying.
    GeometryChanged,
    /// A modal dialog is open in the tab: nothing ran. Its kind and message
    /// are in the error's message, the message between untrusted markers.
    /// Answer it with [`Op::AnswerDialog`]; reads that do not need the
    /// blocked page still work.
    DialogOpen,
    /// [`Op::AnswerDialog`] on a tab with no open dialog.
    NoDialog,
    /// No staged upload has that id in this workspace: it was never
    /// started, was already committed, or was discarded five minutes after
    /// it started. Start it again.
    UnknownUpload,
    /// A drag stopped partway: a person took the tab ([`Op::Takeover`]) or
    /// armed the element picker while it ran, or the page navigated to
    /// another document. The event in flight finished,
    /// the button was released where the pointer was, and the rest of the
    /// path never ran. It may have had partial effects: take a new look
    /// before retrying.
    Interrupted,
    /// The note is not this workspace's, or it expired with the
    /// workspace's browser context.
    UnknownNote,
    /// The note's status does not allow this step, such as answering a
    /// draft or resolving a resolved note.
    NoteState,
    /// The workspace holds as many notes, or note image bytes, as it may.
    NoteLimit,
    /// The note was pinned on another page than the tab's current one; the
    /// message names the note's URL. Nothing was captured: navigate the
    /// tab back to that page, then answer.
    WrongPage,
    /// The workspace's tabs live in a host app and none is connected, or
    /// the call never reached it. The call did not run; retry once a host
    /// is back.
    HostUnavailable,
    /// The workspace already has a live host, or the service already has a
    /// profile host ([`Op::AttachProfile`]).
    HostTaken,
    /// A change (navigate, click, type, open or close a tab) was sent to the
    /// host and no answer came: it dropped or timed out. It may have run;
    /// it is never retried for you.
    OutcomeUnknown,
    /// The page changed since the revision the caller named; nothing ran.
    StaleRevision,
    /// Another connection's agent claimed the tab's notes
    /// ([`Op::NoteClaim`]); the message names it.
    Claimed,
    /// The person denied the join request.
    JoinDenied,
    /// Nobody answered the join request within 60 seconds.
    JoinTimeout,
    /// The host app that would answer the join request is gone, or the Firefox
    /// of a watched session is.
    HostGone,
    /// The workspace is not open to join requests: the person must allow
    /// joining in the browser window.
    NotJoinable,
    /// No pending join request, or no grant, has that id.
    UnknownJoin,
    /// The person denied the site sign-in request, or its approval ended
    /// before the copy: nothing was copied.
    SigninDenied,
    /// Nobody answered the site sign-in request within 60 seconds.
    SigninTimeout,
    /// The profile holds no cookies for the site: nothing was copied.
    NothingToCopy,
    /// The browser refused every cookie of the site; the message names
    /// them.
    CookiesRefused,
    /// No pending site sign-in or login fill request, no approval, or no
    /// saved test sign-in has that id.
    UnknownSignin,
    /// No login is saved for the page's origin: nothing was filled.
    NoSavedLogin,
    /// The join grant or the approval a login fill rested on ended while it
    /// waited: nothing was filled, and asking again may succeed.
    ApprovalEnded,
    /// No workspace has that id ([`Op::EndSession`], [`Op::CancelEnd`],
    /// [`Op::ReviveSession`]).
    UnknownSession,
    /// The request's action id names a receipt the workspace still holds
    /// ([`Op::Receipt`]): nothing ran. Look the receipt up instead.
    DuplicateAction,
    /// The workspace holds [`MAX_RECEIPTS`] receipts, so it takes no new
    /// action id until some expire; nothing ran.
    ReceiptsFull,
    /// [`ClientMessage::Stop`] while sessions exist; the message names them.
    ServiceBusy,
    /// The running service speaks no protocol this client does, and its
    /// sessions keep it from being restarted; the message names them.
    /// End them (`clast-browser sessions end`) or let them be reaped.
    ServiceOutdated,
    Engine,
    /// A code this client does not know yet, from a newer service. New
    /// codes are added without a protocol version change; the message
    /// still says what went wrong.
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_events_send_in_row_only_when_true_and_allow_unknown_fields() {
        let pick = serde_json::json!({
            "kind": "picked", "ref": "e1", "revision": 1,
            "bounds": { "x": 1, "y": 2, "width": 10, "height": 20 },
            "future_field": true,
        });
        for in_row in [false, true] {
            let mut wire = pick.clone();
            if in_row {
                wire["in_row"] = true.into();
            }
            let host: HostEvent = serde_json::from_value(wire.clone()).unwrap();
            wire["tab"] = "t1".into();
            let event: Event = serde_json::from_value(wire).unwrap();
            for encoded in [serde_json::to_value(host), serde_json::to_value(event)] {
                let encoded = encoded.unwrap();
                assert_eq!(
                    encoded.get("in_row").and_then(serde_json::Value::as_bool),
                    in_row.then_some(true)
                );
            }
        }
    }

    #[test]
    fn drive_keys_are_named_keys_or_mod_shortcuts_but_never_the_clipboard() {
        let key = |key: &str| DriveInput::Key { key: key.into() }.check();
        for good in [
            "Enter",
            "Delete",
            "Mod+A",
            "Mod+Shift+Z",
            "Alt+Backspace",
            "Mod+Shift+ArrowLeft",
            "Shift+Tab",
            "Home",
            "Shift+End",
            "PageDown",
            "Space",
            "Shift+Space",
        ] {
            assert_eq!(key(good), Ok(()), "{good}");
        }
        for bad in [
            "A",
            "Shift+A",
            "Mod+a",
            "Mod+C",
            "Mod+X",
            "Mod+V",
            "Mod+Mod+A",
            "Ctrl+A",
            "Escape",
            "Mod+",
            "",
        ] {
            assert!(key(bad).is_err(), "{bad:?}");
        }
        assert!(key("Mod+V").unwrap_err().contains("paste"));
        let paste = |text: &str| DriveInput::Paste { text: text.into() }.check();
        assert!(paste("").is_err());
        assert_eq!(paste("x"), Ok(()));
        let compose = |text: &str, selection| DriveInput::Compose {
            text: text.into(),
            selection,
        };
        assert_eq!(
            compose("", None).check(),
            Ok(()),
            "empty cancels a composition"
        );
        assert_eq!(compose("にほん", Some([1, 3])).check(), Ok(()));
        assert_eq!(compose("にほん", Some([3, 3])).check(), Ok(()));
        assert!(compose("にほん", Some([2, 1])).check().is_err());
        assert!(compose("にほん", Some([0, 4])).check().is_err());
        let json = serde_json::to_value(compose("^", None)).unwrap();
        assert_eq!(json, serde_json::json!({ "kind": "compose", "text": "^" }));
    }

    #[test]
    fn pointer_inputs_check_their_points_and_counts_and_default_to_one_press() {
        let down: DriveInput =
            serde_json::from_value(serde_json::json!({ "kind": "down", "x": 1, "y": 2 })).unwrap();
        assert_eq!(
            down,
            DriveInput::Down {
                x: 1.0,
                y: 2.0,
                count: 1
            }
        );
        let hover: DriveInput =
            serde_json::from_value(serde_json::json!({ "kind": "move", "x": 1, "y": 2 })).unwrap();
        assert_eq!(
            hover,
            DriveInput::Move {
                x: 1.0,
                y: 2.0,
                pressed: false
            }
        );
        let (x, y) = (1.0, 2.0);
        assert_eq!(DriveInput::Down { x, y, count: 2 }.check(), Ok(()));
        assert!(DriveInput::Down { x, y, count: 3 }.check().is_err());
        assert!(DriveInput::Up { x, y, count: 0 }.check().is_err());
        assert_eq!(DriveInput::Up { x, y, count: 1 }.check(), Ok(()));
        let nan = DriveInput::Move {
            x: f64::NAN,
            y,
            pressed: true,
        };
        assert!(nan.check().is_err());
        for good in [1.0, 2.0, 4.0] {
            assert_eq!(DriveInput::Scale { scale: good }.check(), Ok(()));
        }
        for bad in [0.0, 0.5, 4.5, f64::NAN, f64::INFINITY] {
            assert!(DriveInput::Scale { scale: bad }.check().is_err(), "{bad}");
        }
    }

    #[test]
    fn a_drive_opens_only_pages_of_the_web() {
        let open = |url: &str| -> DriveInput {
            serde_json::from_value(serde_json::json!({ "kind": "navigate", "url": url })).unwrap()
        };
        for good in [
            "http://localhost:3000/a",
            "HTTPS://example.com",
            "about:blank",
        ] {
            assert_eq!(open(good).check(), Ok(()), "{good}");
        }
        for bad in [
            "",
            "example.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "javascript://http://a/",
            "data:text/html,x",
            "chrome://settings",
            "about:config",
            "https:example.com",
            "https://",
            "http:///path",
            "https://:443/",
            "https://@/",
        ] {
            assert!(open(bad).check().is_err(), "{bad}");
        }
    }

    #[test]
    fn right_click_has_its_own_kind_and_needs_a_finite_point() {
        let json = serde_json::json!({ "kind": "right_click", "x": 1.0, "y": 2.0 });
        let click = DriveInput::RightClick { x: 1.0, y: 2.0 };
        assert_eq!(
            serde_json::from_value::<DriveInput>(json.clone()).unwrap(),
            click
        );
        assert_eq!(serde_json::to_value(&click).unwrap(), json);
        assert_eq!(click.check(), Ok(()));
        assert!(
            DriveInput::RightClick {
                x: 1.0,
                y: f64::INFINITY
            }
            .check()
            .is_err()
        );
        assert!(
            serde_json::from_value::<DriveInput>(
                serde_json::json!({ "kind": "right_click", "x": 1.0 })
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<DriveInput>(
                serde_json::json!({ "kind": "right_click", "x": 1.0, "y": 2.0, "count": 2 })
            )
            .is_err()
        );
        let old_reply =
            serde_json::json!({ "kind": "watched_dialog", "dialog": null, "driving": true });
        assert!(matches!(
            serde_json::from_value::<Reply>(old_reply).unwrap(),
            Reply::WatchedDialog {
                driving: true,
                right_click: false,
                opening: false,
                loading: false,
                ..
            }
        ));
    }

    #[test]
    fn a_copy_without_cut_is_written_without_the_flag() {
        let copy = DriveInput::Copy { cut: false };
        let json = serde_json::to_value(&copy).unwrap();
        assert_eq!(json, serde_json::json!({ "kind": "copy" }));
        let cut: DriveInput =
            serde_json::from_value(serde_json::json!({ "kind": "copy", "cut": true })).unwrap();
        assert_eq!(cut, DriveInput::Copy { cut: true });
    }

    #[test]
    fn a_popup_reply_carries_the_menu_and_a_pick_is_checked() {
        let reply: Reply = serde_json::from_value(serde_json::json!({
            "kind": "popup",
            "popup": {
                "kind": "select",
                "id": 7,
                "bounds": { "x": 1.0, "y": 2.0, "width": 3.0, "height": 4.0 },
                "options": [
                    { "index": 0, "label": "One", "value": "1" },
                    { "index": 2, "label": "Two", "value": "2", "disabled": true, "group": "G" },
                ],
                "selected": 0,
            },
        }))
        .unwrap();
        let Reply::Popup { popup } = reply else {
            panic!("a select popup: {reply:?}");
        };
        assert_eq!(popup.id(), 7);
        let Popup::Select {
            options, selected, ..
        } = popup
        else {
            panic!("a select popup: {popup:?}");
        };
        assert_eq!(selected, Some(0));
        assert_eq!(options[1].index, 2);
        assert_eq!(options[1].group.as_deref(), Some("G"));
        assert!(options[1].disabled && !options[0].disabled);
        let choose = DriveInput::Choose { popup: 7, index: 3 };
        assert_eq!(choose.check(), Ok(()));
        for good in ["#00ff7F", "#123456"] {
            let color = DriveInput::Color {
                popup: 1,
                value: good.into(),
            };
            assert_eq!(color.check(), Ok(()), "{good}");
        }
        for bad in ["", "red", "#fff", "#12345g", "0123456", "#1234567"] {
            let color = DriveInput::Color {
                popup: 1,
                value: bad.into(),
            };
            assert!(color.check().is_err(), "{bad}");
        }
    }

    /// A client opts in to popups (#15): without the flag, the drive is
    /// the one an older client sends and an older service reads.
    #[test]
    fn a_drive_opts_in_to_popups_and_leaves_the_flag_out_otherwise() {
        let drive = |popups| Op::Drive {
            session: "s".into(),
            tab: "t1".into(),
            input: DriveInput::Click {
                x: 1.0,
                y: 2.0,
                count: 1,
                extend: false,
            },
            popups,
            press: Press::default(),
        };
        let plain = serde_json::to_value(drive(false)).unwrap();
        assert_eq!(plain.get("popups"), None, "{plain}");
        let opted = serde_json::to_value(drive(true)).unwrap();
        assert_eq!(opted["popups"], true);
        let mut old = opted.clone();
        old.as_object_mut().unwrap().remove("popups");
        assert_eq!(serde_json::from_value::<Op>(old).unwrap(), drive(false));
        assert_eq!(serde_json::from_value::<Op>(opted).unwrap(), drive(true));
    }

    /// #1050: a service from before the field reads the plain click, and a
    /// client from before it sends one.
    #[test]
    fn a_press_says_only_what_is_not_plain() {
        let drive = |press| Op::Drive {
            session: "s".into(),
            tab: "t1".into(),
            input: DriveInput::Down {
                x: 1.0,
                y: 2.0,
                count: 1,
            },
            popups: false,
            press,
        };
        let plain = serde_json::to_value(drive(Press::default())).unwrap();
        assert_eq!(plain.get("press"), None, "{plain}");
        let held = Press {
            platform: true,
            shift: true,
            ..Press::default()
        };
        let mut sent = serde_json::to_value(drive(held)).unwrap();
        assert_eq!(
            sent["press"],
            serde_json::json!({ "mod": true, "shift": true })
        );
        assert_eq!(
            serde_json::from_value::<Op>(sent.clone()).unwrap(),
            drive(held)
        );
        sent.as_object_mut().unwrap().remove("press");
        assert_eq!(sent, plain);
        assert_eq!(
            serde_json::from_value::<Op>(plain).unwrap(),
            drive(Press::default())
        );
    }

    /// #1073: a service from before `key` reads the same text and inserts it.
    #[test]
    fn a_typed_character_is_text_to_an_older_service() {
        let drive = |press| Op::Drive {
            session: "s".into(),
            tab: "t1".into(),
            input: DriveInput::Text { text: "x".into() },
            popups: false,
            press,
        };
        let key = Press {
            key: true,
            ..Press::default()
        };
        let mut typed = serde_json::to_value(drive(key)).unwrap();
        assert_eq!(typed["press"], serde_json::json!({ "key": true }));
        assert_eq!(
            serde_json::from_value::<Op>(typed.clone()).unwrap(),
            drive(key)
        );
        // What it does not know it leaves out, beside the input and in `press`.
        typed["press"] = serde_json::json!({ "later": true });
        typed["later"] = serde_json::json!({ "key": true });
        assert_eq!(
            serde_json::from_value::<Op>(typed).unwrap(),
            drive(Press::default())
        );
    }

    /// Every idle clock (tab unloading, engine sleep, session settling)
    /// runs on `std::time::Instant`, directly or through tokio. It must be
    /// the clock that stops while the machine sleeps (#939), the one
    /// [`monotonic_now_ms`] reads; std documents it, and this pins it. On a
    /// Mac that slept since boot, a boot clock would be off by that sleep.
    #[cfg(unix)]
    #[test]
    fn idle_clocks_do_not_count_machine_sleep() {
        let debug = format!("{:?}", std::time::Instant::now());
        let secs = debug
            .split("tv_sec: ")
            .nth(1)
            .and_then(|s| s.split(',').next())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or_else(|| panic!("std's Instant changed shape: {debug}; recheck its clock"));
        let awake = monotonic_now_ms().unwrap() / 1000;
        assert!(
            secs.abs_diff(awake) <= 2,
            "Instant reads {secs}s, the awake clock {awake}s: idle timers would count sleep"
        );
    }

    #[test]
    fn closed_tab_response_round_trips_identity_and_reason() {
        let json = serde_json::json!({
            "type": "response",
            "id": 7,
            "identity": { "engine": "webkit", "mode": "visible", "incarnation": "w1/t1" },
            "close_reason": "person",
            "result": { "err": { "code": "tab_closed", "message": "tab t1 is closed" } }
        });
        let response: ServerMessage = serde_json::from_value(json.clone()).unwrap();
        assert!(matches!(
            &response,
            ServerMessage::Response {
                identity: Some(ReplyIdentity {
                    mode: BrowserMode::Visible,
                    ..
                }),
                close_reason: Some(CloseReason::Person),
                result: Outcome::Err(ErrorBody {
                    code: ErrorCode::TabClosed,
                    ..
                }),
                ..
            }
        ));
        assert_eq!(serde_json::to_value(response).unwrap(), json);
    }

    #[test]
    fn receipts_have_stable_names() {
        let receipt = Reply::Receipt(Receipt {
            action: "a1".into(),
            state: ReceiptState::Failed,
            error: Some(ErrorBody {
                code: ErrorCode::StaleRef,
                message: "gone".into(),
            }),
            before_dispatch: true,
            dialog_open: false,
            tab: None,
        });
        let json = serde_json::to_value(&receipt).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "kind": "receipt", "action": "a1", "state": "failed",
                "error": {"code": "stale_ref", "message": "gone"},
                "before_dispatch": true,
            })
        );
        assert_eq!(serde_json::from_value::<Reply>(json).unwrap(), receipt);
        for (state, name) in [
            (ReceiptState::Running, "running"),
            (ReceiptState::Done, "done"),
            (ReceiptState::Interrupted, "interrupted"),
            (ReceiptState::Unknown, "unknown"),
            (ReceiptState::NotFound, "not_found"),
        ] {
            let json = format!(r#""{name}""#);
            assert_eq!(serde_json::to_string(&state).unwrap(), json);
            assert_eq!(serde_json::from_str::<ReceiptState>(&json).unwrap(), state);
        }
        let later = serde_json::from_str::<ReceiptState>(r#""later""#).unwrap();
        assert_eq!(later, ReceiptState::Other);
        for (code, name) in [
            (ErrorCode::DuplicateAction, "duplicate_action"),
            (ErrorCode::ReceiptsFull, "receipts_full"),
        ] {
            assert_eq!(
                serde_json::to_string(&code).unwrap(),
                format!(r#""{name}""#)
            );
        }
        let op = Op::Receipt {
            action: "a1".into(),
        };
        let json = serde_json::to_string(&op).unwrap();
        assert_eq!(json, r#"{"op":"receipt","action":"a1"}"#);
    }

    #[test]
    fn messages_round_trip_as_tagged_json() {
        let mut msg = ClientMessage::Request {
            id: 7,
            action: None,
            op: Op::Click {
                tab: "t1".into(),
                r#ref: "e3".into(),
            },
        };
        let line = serde_json::to_string(&msg).unwrap();
        assert_eq!(
            line,
            r#"{"type":"request","id":7,"op":{"op":"click","tab":"t1","ref":"e3"}}"#
        );
        assert_eq!(serde_json::from_str::<ClientMessage>(&line).unwrap(), msg);
        if let ClientMessage::Request { action, .. } = &mut msg {
            *action = Some("a1".into());
        }
        let line = serde_json::to_string(&msg).unwrap();
        assert_eq!(
            line,
            r#"{"type":"request","id":7,"action":"a1","op":{"op":"click","tab":"t1","ref":"e3"}}"#
        );
        assert_eq!(serde_json::from_str::<ClientMessage>(&line).unwrap(), msg);

        let reply = ServerMessage::Response {
            identity: None,
            close_reason: None,
            id: 7,
            result: Outcome::Err(ErrorBody {
                code: ErrorCode::StaleRef,
                message: "gone".into(),
            }),
            notice: None,
        };
        let line = serde_json::to_string(&reply).unwrap();
        assert!(line.contains(r#""code":"stale_ref""#), "{line}");
        let newer: ErrorBody =
            serde_json::from_str(r#"{"code":"from_the_future","message":"m"}"#).unwrap();
        assert_eq!(newer.code, ErrorCode::Unknown);
        assert!(!line.contains("notice"), "{line}");
        assert_eq!(serde_json::from_str::<ServerMessage>(&line).unwrap(), reply);

        let reloaded = ServerMessage::Response {
            identity: None,
            close_reason: None,
            id: 8,
            result: Outcome::Ok(Reply::Done),
            notice: Some(Notice::Reloaded {
                tab: "t1".into(),
                url: "http://127.0.0.1:1/".into(),
            }),
        };
        let line = serde_json::to_string(&reloaded).unwrap();
        assert!(
            line.contains(r#""notice":{"kind":"reloaded","tab":"t1","url":"http://127.0.0.1:1/"}"#),
            "{line}"
        );
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&line).unwrap(),
            reloaded
        );
    }

    /// #820: a dialog's kind is a lowercase word, the answer names the tab,
    /// and a reply that opened one carries the page's text as untrusted.
    #[test]
    fn dialogs_on_the_wire() {
        let op = Op::AnswerDialog {
            tab: "t1".into(),
            accept: true,
            text: Some("Ada".into()),
        };
        let json = r#"{"op":"answer_dialog","tab":"t1","accept":true,"text":"Ada"}"#;
        assert_eq!(serde_json::to_string(&op).unwrap(), json);
        assert_eq!(serde_json::from_str::<Op>(json).unwrap(), op);
        let dismiss: Op =
            serde_json::from_str(r#"{"op":"answer_dialog","tab":"t1","accept":false}"#).unwrap();
        assert!(matches!(dismiss, Op::AnswerDialog { text: None, .. }));

        // A host and a service that number no dialogs still read each other.
        let old = r#"{"kind":"answer_dialog","accept":true}"#;
        let answer = |dialog| HostOp::AnswerDialog {
            accept: true,
            text: None,
            dialog,
        };
        assert_eq!(serde_json::to_string(&answer(None)).unwrap(), old);
        assert_eq!(serde_json::from_str::<HostOp>(old).unwrap(), answer(None));
        assert_eq!(
            serde_json::to_string(&answer(Some(7))).unwrap(),
            r#"{"kind":"answer_dialog","accept":true,"dialog":7}"#
        );
        let old = r#"{"kind":"dialog_opened","dialog":{"kind":"alert","message":"hi"}}"#;
        let opened: HostEvent = serde_json::from_str(old).unwrap();
        assert!(matches!(&opened, HostEvent::DialogOpened { dialog } if dialog.id.is_none()));
        assert_eq!(serde_json::to_string(&opened).unwrap(), old);

        let text = |t: &str| Untrusted {
            origin: "http://a".into(),
            nonce: "n".into(),
            text: t.into(),
        };
        let reply = Reply::DialogOpen {
            dialog: Dialog {
                kind: DialogKind::BeforeUnload,
                message: text("Leave?"),
                default_prompt: None,
            },
        };
        let value = serde_json::to_value(&reply).unwrap();
        assert_eq!(value["kind"], "dialog_open");
        assert_eq!(value["dialog"]["kind"], "beforeunload");
        assert_eq!(value["dialog"]["message"]["text"], "Leave?");
        assert_eq!(serde_json::from_value::<Reply>(value).unwrap(), reply);
        let refused = serde_json::to_string(&ErrorCode::DialogOpen).unwrap();
        assert_eq!(refused, r#""dialog_open""#);
        let none = serde_json::to_string(&ErrorCode::NoDialog).unwrap();
        assert_eq!(none, r#""no_dialog""#);
    }

    /// #612: a set_viewport step resolves a preset when read, takes a size
    /// with scale 1 by default or a reset, writes what it resolved to, and
    /// refuses an unknown preset, a mix, half a size or one out of range.
    #[test]
    fn a_set_viewport_step_reads_a_preset_a_size_or_a_reset() {
        let step = |json: &str| serde_json::from_str::<Step>(json);
        let phone = step(r#"{"step":"set_viewport","preset":"phone"}"#).unwrap();
        assert_eq!(
            phone,
            Step::SetViewport {
                size: Some(Viewport::new(393, 852, 3.0)),
                reset: false,
            }
        );
        let line = serde_json::to_string(&phone).unwrap();
        assert_eq!(
            line,
            r#"{"step":"set_viewport","width":393,"height":852,"scale":3.0}"#
        );
        assert_eq!(step(&line).unwrap(), phone);
        assert_eq!(
            step(r#"{"step":"set_viewport","width":500,"height":400}"#).unwrap(),
            Step::SetViewport {
                size: Some(Viewport::new(500, 400, 1.0)),
                reset: false,
            }
        );
        let reset = step(r#"{"step":"set_viewport","reset":true}"#).unwrap();
        assert_eq!(
            reset,
            Step::SetViewport {
                size: None,
                reset: true
            }
        );
        assert_eq!(
            step(&serde_json::to_string(&reset).unwrap()).unwrap(),
            reset
        );
        for bad in [
            r#"{"step":"set_viewport","preset":"watch"}"#,
            r#"{"step":"set_viewport","preset":"phone","width":10,"height":10}"#,
            r#"{"step":"set_viewport","preset":"phone","reset":true}"#,
            r#"{"step":"set_viewport","width":300}"#,
            r#"{"step":"set_viewport","width":9000,"height":10}"#,
            r#"{"step":"set_viewport","width":10,"height":10,"scale":0}"#,
            r#"{"step":"set_viewport","reset":false}"#,
            r#"{"step":"set_viewport"}"#,
            r#"{"step":"set_viewport","preset":"phone","width":null}"#,
            r#"{"step":"set_viewport","preset":null,"reset":true}"#,
            r#"{"step":"navigate","url":"u","preset":"phone"}"#,
        ] {
            assert!(step(bad).is_err(), "{bad}");
        }
        for p in VIEWPORT_PRESETS {
            assert!(p.viewport.is_valid(), "{}", p.name);
            assert!(
                ["phone", "tablet", "desktop"].contains(&p.kind),
                "{}",
                p.name
            );
        }
    }

    /// #659: history operations name only the tab, and every reply that
    /// shows a page names the revision it shows.
    #[test]
    fn history_ops_and_revisions_on_the_wire() {
        for (op, json) in [
            (Op::Back { tab: "t1".into() }, r#"{"op":"back","tab":"t1"}"#),
            (
                Op::Forward { tab: "t1".into() },
                r#"{"op":"forward","tab":"t1"}"#,
            ),
            (
                Op::Reload { tab: "t1".into() },
                r#"{"op":"reload","tab":"t1"}"#,
            ),
            (Op::Stop { tab: "t1".into() }, r#"{"op":"stop","tab":"t1"}"#),
            (
                Op::StartLoad {
                    tab: "t1".into(),
                    url: "http://a/".into(),
                },
                r#"{"op":"start_load","tab":"t1","url":"http://a/"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&op).unwrap(), json);
            assert_eq!(serde_json::from_str::<Op>(json).unwrap(), op);
        }
        let info = serde_json::to_value(Reply::TabInfo {
            url: "http://a/".into(),
            title: Untrusted {
                origin: "http://a".into(),
                nonce: "n".into(),
                text: "A".into(),
            },
            revision: 3,
            can_go_back: true,
            can_go_forward: false,
            crashed: false,
        })
        .unwrap();
        assert_eq!(info["revision"], 3);
        assert_eq!(info["can_go_back"], true);
        // As an older service, which cannot tell, answers.
        assert!(info.get("crashed").is_none(), "{info}");
        let shot = serde_json::to_value(Reply::Screenshot {
            png_base64: String::new(),
            revision: 3,
            element: None,
            note_capture: None,
        })
        .unwrap();
        assert_eq!(shot["revision"], 3);
        assert!(shot.get("element").is_none(), "{shot}");
        // An element shot from an older service carries no `element`.
        let old: Reply =
            serde_json::from_str(r#"{"kind":"screenshot","png_base64":"","revision":3}"#).unwrap();
        assert!(matches!(
            old,
            Reply::Screenshot {
                element: None,
                note_capture: None,
                ..
            }
        ));
        const { assert!(PROTOCOL_VERSION >= 3, "replies gained required fields") };
    }

    #[test]
    fn a_screenshot_without_an_area_is_the_viewport() {
        // Clients from before `area` existed keep their meaning.
        let old: Op = serde_json::from_str(r#"{"op":"screenshot","tab":"t1"}"#).unwrap();
        assert_eq!(
            old,
            Op::Screenshot {
                tab: "t1".into(),
                area: Area::Viewport
            }
        );
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"op":"screenshot","tab":"t1"}"#
        );
        let element = Op::Screenshot {
            tab: "t1".into(),
            area: Area::Element("e3".into()),
        };
        let line = serde_json::to_string(&element).unwrap();
        assert_eq!(
            line,
            r#"{"op":"screenshot","tab":"t1","area":{"element":"e3"}}"#
        );
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), element);
    }

    /// #676: the host messages are additions; a plain `create_workspace`
    /// and `hello` read and write as before.
    #[test]
    fn host_messages_on_the_wire() {
        let plain = r#"{"op":"create_workspace"}"#;
        let op = serde_json::from_str::<Op>(plain).unwrap();
        assert_eq!(
            op,
            Op::CreateWorkspace {
                engine: None,
                provenance: None,
                session_key: None,
                wait_ms: None,
                show_revealed_passwords: None,
            }
        );
        assert_eq!(serde_json::to_string(&op).unwrap(), plain);
        let chromium = Op::CreateWorkspace {
            engine: Some(WorkspaceEngine::Chromium),
            provenance: None,
            session_key: None,
            wait_ms: None,
            show_revealed_passwords: None,
        };
        let line = serde_json::to_string(&chromium).unwrap();
        assert_eq!(line, r#"{"op":"create_workspace","engine":"chromium"}"#);
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), chromium);
        let test_workspace = Op::CreateWorkspace {
            engine: Some(WorkspaceEngine::Chromium),
            provenance: None,
            session_key: None,
            wait_ms: None,
            show_revealed_passwords: Some(true),
        };
        let line = serde_json::to_string(&test_workspace).unwrap();
        assert_eq!(
            line,
            r#"{"op":"create_workspace","engine":"chromium","show_revealed_passwords":true}"#
        );
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), test_workspace);
        let private = Op::CreatePrivateWorkspace {
            engine: Some(WorkspaceEngine::Chromium),
            session_key: Some("k".into()),
            wait_ms: Some(1500),
        };
        let line = serde_json::to_string(&private).unwrap();
        assert_eq!(
            line,
            r#"{"op":"create_private_workspace","engine":"chromium","session_key":"k","wait_ms":1500}"#
        );
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), private);
        let line = r#"{"op":"create_lent_workspace"}"#;
        let lent = Op::CreateLentWorkspace {};
        assert_eq!(serde_json::to_string(&lent).unwrap(), line);
        assert_eq!(serde_json::from_str::<Op>(line).unwrap(), lent);
        let line = r#"{"op":"create_person_workspace"}"#;
        let person = Op::CreatePersonWorkspace {};
        assert_eq!(serde_json::to_string(&person).unwrap(), line);
        assert_eq!(serde_json::from_str::<Op>(line).unwrap(), person);
        let hello = ClientMessage::PrivateHello {
            protocol: PROTOCOL_VERSION,
            token: "t".into(),
        };
        let line = serde_json::to_string(&hello).unwrap();
        assert_eq!(line, r#"{"type":"private_hello","protocol":3,"token":"t"}"#);
        assert_eq!(serde_json::from_str::<ClientMessage>(&line).unwrap(), hello);
        let hosted = Op::CreateWorkspace {
            engine: Some(WorkspaceEngine::Hosted),
            provenance: None,
            session_key: None,
            wait_ms: None,
            show_revealed_passwords: None,
        };
        let line = serde_json::to_string(&hosted).unwrap();
        assert_eq!(line, r#"{"op":"create_workspace","engine":"hosted"}"#);
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), hosted);
        let firefox = Op::CreateWorkspace {
            engine: Some(WorkspaceEngine::Firefox),
            provenance: None,
            session_key: None,
            wait_ms: None,
            show_revealed_passwords: None,
        };
        let line = serde_json::to_string(&firefox).unwrap();
        assert_eq!(line, r#"{"op":"create_workspace","engine":"firefox"}"#);
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), firefox);
        let webkit = Op::CreateWorkspace {
            engine: Some(WorkspaceEngine::Webkit),
            provenance: None,
            session_key: None,
            wait_ms: None,
            show_revealed_passwords: None,
        };
        let line = serde_json::to_string(&webkit).unwrap();
        assert_eq!(line, r#"{"op":"create_workspace","engine":"webkit"}"#);
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), webkit);

        let hello = ClientMessage::HostHello {
            protocol: PROTOCOL_VERSION,
            token: "tok".into(),
            engine: "webkit".into(),
            capabilities: vec!["open".into(), "pick".into()],
        };
        let line = serde_json::to_string(&hello).unwrap();
        assert_eq!(
            line,
            r#"{"type":"host_hello","protocol":3,"token":"tok","engine":"webkit","capabilities":["open","pick"]}"#
        );
        assert_eq!(serde_json::from_str::<ClientMessage>(&line).unwrap(), hello);

        let call = ServerMessage::HostCall {
            id: 4,
            tab: "t1".into(),
            revision: Some(2),
            deadline_unix_ms: 1_700_000_000_000,
            remaining_ms: 30000,
            deadline_mono_ms: Some(5_030_000),
            grant: Some("g1".into()),
            call: HostOp::Click { r#ref: "e1".into() },
        };
        let line = serde_json::to_string(&call).unwrap();
        assert_eq!(
            line,
            r#"{"type":"host_call","id":4,"tab":"t1","revision":2,"deadline_unix_ms":1700000000000,"remaining_ms":30000,"deadline_mono_ms":5030000,"grant":"g1","call":{"kind":"click","ref":"e1"}}"#
        );
        assert_eq!(serde_json::from_str::<ServerMessage>(&line).unwrap(), call);
        let open = ServerMessage::HostCall {
            id: 5,
            tab: "t2".into(),
            revision: None,
            deadline_unix_ms: 1,
            remaining_ms: 1,
            deadline_mono_ms: None,
            grant: None,
            call: HostOp::OpenTab { url: None },
        };
        let line = serde_json::to_string(&open).unwrap();
        // A version 3 host from before these fields reads it unchanged.
        for absent in ["revision", "url", "mono", "grant"] {
            assert!(!line.contains(absent), "{line}");
        }
        assert_eq!(serde_json::from_str::<ServerMessage>(&line).unwrap(), open);
        let ended = HostOp::GrantEnded { grant: "g1".into() };
        assert_eq!(
            serde_json::to_string(&ended).unwrap(),
            format!(r#"{{"kind":"{GRANT_ENDED}","grant":"g1"}}"#)
        );

        for (outcome, json) in [
            (
                HostOutcome::Result(HostResult::Done),
                r#"{"type":"host_reply","id":4,"revision":3,"result":{"kind":"done"}}"#,
            ),
            (
                HostOutcome::Error(ErrorBody {
                    code: ErrorCode::StaleRevision,
                    message: "m".into(),
                }),
                r#"{"type":"host_reply","id":4,"revision":3,"error":{"code":"stale_revision","message":"m"}}"#,
            ),
        ] {
            let reply = ClientMessage::HostReply {
                id: 4,
                revision: 3,
                refused: false,
                outcome,
            };
            assert_eq!(serde_json::to_string(&reply).unwrap(), json);
            assert_eq!(serde_json::from_str::<ClientMessage>(json).unwrap(), reply);
        }

        let refused = ClientMessage::HostReply {
            id: 4,
            revision: 3,
            refused: true,
            outcome: HostOutcome::Error(ErrorBody {
                code: ErrorCode::DialogOpen,
                message: "m".into(),
            }),
        };
        let line = serde_json::to_string(&refused).unwrap();
        assert_eq!(
            line,
            r#"{"type":"host_reply","id":4,"revision":3,"refused":true,"error":{"code":"dialog_open","message":"m"}}"#
        );
        assert_eq!(
            serde_json::from_str::<ClientMessage>(&line).unwrap(),
            refused
        );
        // A service from before `refused` reads the rest.
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Before {
            HostReply {
                id: u64,
                revision: u64,
                #[serde(flatten)]
                outcome: HostOutcome,
            },
        }
        let Before::HostReply {
            id,
            revision,
            outcome,
        } = serde_json::from_str(&line).unwrap();
        assert_eq!((id, revision), (4, 3));
        assert!(matches!(outcome, HostOutcome::Error(e) if e.code == ErrorCode::DialogOpen));

        let event = ClientMessage::HostEvent {
            tab: "t1".into(),
            event: HostEvent::Committed {
                url: "http://a/".into(),
                revision_hint: 2,
                can_go_back: true,
                can_go_forward: false,
                initiator: None,
            },
        };
        let line = serde_json::to_string(&event).unwrap();
        assert_eq!(
            line,
            r#"{"type":"host_event","tab":"t1","event":{"kind":"committed","url":"http://a/","revision_hint":2,"can_go_back":true}}"#
        );
        assert_eq!(serde_json::from_str::<ClientMessage>(&line).unwrap(), event);
        let person =
            r#"{"kind":"committed","url":"http://a/","revision_hint":3,"initiator":"person"}"#;
        assert!(matches!(
            serde_json::from_str::<HostEvent>(person).unwrap(),
            HostEvent::Committed {
                initiator: Some(Initiator::Person),
                ..
            }
        ));
        let view = r#"{"type":"host_event","tab":"t1","event":{"kind":"view","state":"asleep"}}"#;
        assert!(matches!(
            serde_json::from_str::<ClientMessage>(view).unwrap(),
            ClientMessage::HostEvent {
                event: HostEvent::View {
                    state: ViewState::Asleep
                },
                ..
            }
        ));
        // #534: `opened` names its opener; a host before it sends none.
        let opened = HostEvent::Opened {
            opener: Some("t1".into()),
        };
        let line = serde_json::to_string(&opened).unwrap();
        assert_eq!(line, r#"{"kind":"opened","opener":"t1"}"#);
        assert_eq!(serde_json::from_str::<HostEvent>(&line).unwrap(), opened);
        let older = HostEvent::Opened { opener: None };
        assert_eq!(
            serde_json::to_string(&older).unwrap(),
            r#"{"kind":"opened"}"#
        );
        assert_eq!(
            serde_json::from_str::<HostEvent>(r#"{"kind":"opened"}"#).unwrap(),
            older
        );
    }

    /// #596: a host learns from its role whether the service reads
    /// `popup_refused`. A service from before that names no events.
    #[test]
    fn a_hosts_role_names_the_events_the_service_reads() {
        let role = |events| Role::Host {
            workspace: "w1".into(),
            events,
        };
        let older = r#"{"kind":"host","workspace":"w1"}"#;
        assert_eq!(
            serde_json::from_str::<Role>(older).unwrap(),
            role(Vec::new())
        );
        assert_eq!(serde_json::to_string(&role(Vec::new())).unwrap(), older);
        assert_eq!(
            serde_json::to_string(&role(vec![POPUP_REFUSED.into()])).unwrap(),
            r#"{"kind":"host","workspace":"w1","events":["popup_refused"]}"#
        );
        assert_eq!(
            serde_json::to_string(&HostEvent::PopupRefused).unwrap(),
            format!(r#"{{"kind":"{POPUP_REFUSED}"}}"#)
        );
    }

    #[test]
    fn welcome_accepts_an_unknown_role_with_fields() {
        let line =
            r#"{"type":"welcome","role":{"kind":"future_role","workspace":"w1","extra":true}}"#;
        let welcome: ServerMessage = serde_json::from_str(line).unwrap();
        assert!(matches!(
            welcome,
            ServerMessage::Welcome {
                role: Role::Unknown
            }
        ));
    }

    #[test]
    fn pairing_messages_on_the_wire() {
        let pair = ClientMessage::Pair { protocol: 3 };
        let line = serde_json::to_string(&pair).unwrap();
        assert_eq!(line, r#"{"type":"pair","protocol":3}"#);
        let welcome = ServerMessage::Welcome {
            role: Role::Pairing,
        };
        let line = serde_json::to_string(&welcome).unwrap();
        assert_eq!(line, r#"{"type":"welcome","role":{"kind":"pairing"}}"#);
        let line = serde_json::to_string(&Op::OpenBrowser).unwrap();
        assert_eq!(line, r#"{"op":"open_browser"}"#);
        let decoded: Op = serde_json::from_str(&line).unwrap();
        assert!(matches!(decoded, Op::OpenBrowser));
        let app = BrowserApp {
            program: "/opt/app".into(),
            args: vec!["--quiet".into()],
            socket: "/run/app.sock".into(),
        };
        let line = serde_json::to_string(&Op::SetBrowserApp { app: Some(app) }).unwrap();
        assert_eq!(
            line,
            r#"{"op":"set_browser_app","app":{"program":"/opt/app","args":["--quiet"],"socket":"/run/app.sock"}}"#
        );
        let join = Op::RequestJoin {
            workspace: "w1".into(),
            name: "agent".into(),
            project: None,
            own_space: false,
            role: JoinRole::Agent,
        };
        let line = serde_json::to_string(&join).unwrap();
        assert_eq!(
            line,
            r#"{"op":"request_join","workspace":"w1","name":"agent"}"#
        );
        // #21: a space of the project's own is optional on the wire too.
        let own = Op::RequestJoin {
            workspace: "w1".into(),
            name: "agent".into(),
            project: Some("/p".into()),
            own_space: true,
            role: JoinRole::Agent,
        };
        let line = serde_json::to_string(&own).unwrap();
        assert_eq!(
            line,
            r#"{"op":"request_join","workspace":"w1","name":"agent","project":"/p","own_space":true}"#
        );
        // #528: a feature names its role; an older peer's role is unknown.
        let feature = Op::RequestJoin {
            workspace: "w1".into(),
            name: "reporter".into(),
            project: None,
            own_space: false,
            role: JoinRole::Feature,
        };
        let line = serde_json::to_string(&feature).unwrap();
        assert_eq!(
            line,
            r#"{"op":"request_join","workspace":"w1","name":"reporter","role":"feature"}"#
        );
        let newer: JoinRole = serde_json::from_str(r#""someday""#).unwrap();
        assert_eq!(newer, JoinRole::Unknown);
        let welcome = ServerMessage::Welcome {
            role: Role::Feature {
                workspace: "w1".into(),
            },
        };
        let line = serde_json::to_string(&welcome).unwrap();
        assert_eq!(
            line,
            r#"{"type":"welcome","role":{"kind":"feature","workspace":"w1"}}"#
        );
        // #105: scopes, projects and profile windows are optional on the
        // wire, so older peers keep decoding each other.
        let answer = Op::AnswerJoin {
            request: 2,
            allow: true,
            scope: Some(JoinScope::ThisTime),
            own_space: None,
            role: JoinRole::Agent,
        };
        let line = serde_json::to_string(&answer).unwrap();
        assert_eq!(
            line,
            r#"{"op":"answer_join","request":2,"allow":true,"scope":"this_time"}"#
        );
        let older: Op = serde_json::from_str(r#"{"op":"set_joinable","title":"w"}"#).unwrap();
        let plain = Op::SetJoinable {
            title: Some("w".into()),
            profile: false,
        };
        assert_eq!(older, plain);
        // #528: a host's grant calls stay as they were; the owner names a
        // session.
        let host: Op = serde_json::from_str(r#"{"op":"list_grants"}"#).unwrap();
        assert_eq!(host, Op::ListGrants { session: None });
        let revoke = Op::RevokeGrant {
            grant: "g1".into(),
            session: None,
        };
        let line = serde_json::to_string(&revoke).unwrap();
        assert_eq!(line, r#"{"op":"revoke_grant","grant":"g1"}"#);
        let issue = Op::IssueGrant {
            session: "w1".into(),
            name: "reporter".into(),
            role: JoinRole::Feature,
        };
        let line = serde_json::to_string(&issue).unwrap();
        assert_eq!(
            line,
            r#"{"op":"issue_grant","session":"w1","name":"reporter","role":"feature"}"#
        );
        let entry: GrantEntry = serde_json::from_str(r#"{"grant":"g1","name":"a"}"#).unwrap();
        assert_eq!((entry.scope, entry.project, entry.mark), (None, None, None));
        let newer = r#"{"grant":"g1","name":"a","scope":"later","project":"/p"}"#;
        let entry: GrantEntry = serde_json::from_str(newer).unwrap();
        assert_eq!(entry.scope, Some(JoinScope::Unknown));
        let ended = Event::JoinEnded {
            request: 2,
            reason: JoinEnd::RequesterGone,
        };
        let line = serde_json::to_string(&ended).unwrap();
        assert_eq!(
            line,
            r#"{"kind":"join_ended","request":2,"reason":"requester_gone"}"#
        );
        // A reason from a newer service still decodes.
        let newer = r#"{"kind":"join_ended","request":2,"reason":"later"}"#;
        let decoded: Event = serde_json::from_str(newer).unwrap();
        let unknown = Event::JoinEnded {
            request: 2,
            reason: JoinEnd::Unknown,
        };
        assert_eq!(decoded, unknown);
        for (code, wire) in [
            (ErrorCode::JoinDenied, "join_denied"),
            (ErrorCode::JoinTimeout, "join_timeout"),
            (ErrorCode::HostGone, "host_gone"),
            (ErrorCode::NotJoinable, "not_joinable"),
            (ErrorCode::UnknownJoin, "unknown_join"),
            (ErrorCode::UnknownSession, "unknown_session"),
        ] {
            assert_eq!(serde_json::to_string(&code).unwrap(), format!("\"{wire}\""));
        }
    }

    /// #106: a site sign-in's wire shapes; a cookie leaves its unset flags
    /// out, and a scope from a newer peer still decodes.
    #[test]
    fn site_signin_wire_shapes() {
        let ask = Op::RequestSiteSignin {
            site: "example.com".into(),
            project: None,
        };
        let line = serde_json::to_string(&ask).unwrap();
        assert_eq!(line, r#"{"op":"request_site_signin","site":"example.com"}"#);
        let answer = Op::AnswerSiteSignin {
            request: 1,
            allow: true,
            scope: Some(SigninScope::Site),
            cookies: vec![SiteCookie {
                name: "sid".into(),
                value: "v".into(),
                domain: ".example.com".into(),
                path: "/".into(),
                expires: None,
                secure: true,
                http_only: false,
                same_site: Some(CookieSameSite::Lax),
            }],
        };
        let line = serde_json::to_string(&answer).unwrap();
        assert_eq!(
            line,
            r#"{"op":"answer_site_signin","request":1,"allow":true,"scope":"site","cookies":[{"name":"sid","value":"v","domain":".example.com","path":"/","secure":true,"same_site":"lax"}]}"#
        );
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), answer);
        assert!(
            !format!("{answer:?}").contains("\"v\""),
            "Debug hides values"
        );
        let newer = r#"{"approval":"s1","workspace":"w1","scope":"later"}"#;
        let entry: SigninEntry = serde_json::from_str(newer).unwrap();
        assert_eq!(entry.scope, SigninScope::Unknown);
        for (code, wire) in [
            (ErrorCode::SigninDenied, "signin_denied"),
            (ErrorCode::SigninTimeout, "signin_timeout"),
            (ErrorCode::NothingToCopy, "nothing_to_copy"),
            (ErrorCode::CookiesRefused, "cookies_refused"),
            (ErrorCode::UnknownSignin, "unknown_signin"),
        ] {
            assert_eq!(serde_json::to_string(&code).unwrap(), format!("\"{wire}\""));
        }
    }

    /// A saved-login fill's wire shapes: the host calls and the agent's
    /// reply carry no password, and an entry from before login fills still
    /// decodes as a site sign-in.
    #[test]
    fn login_fill_wire_shapes() {
        let fill = Op::FillLogin {
            tab: "t1".into(),
            r#ref: "e3".into(),
        };
        let line = serde_json::to_string(&fill).unwrap();
        assert_eq!(line, r#"{"op":"fill_login","tab":"t1","ref":"e3"}"#);
        // The reply and the event name the field only when it is a username;
        // one without a field is a password.
        let filled = Reply::LoginFilled {
            site: "example.com".into(),
            username: "ada".into(),
            value: "ada".into(),
            field: LoginField::Username,
        };
        let line = serde_json::to_string(&filled).unwrap();
        assert!(line.contains(r#""field":"username""#), "{line}");
        assert_eq!(serde_json::from_str::<Reply>(&line).unwrap(), filled);
        let old =
            r#"{"kind":"login_filled","site":"example.com","username":"ada","value":"[secret]"}"#;
        assert!(matches!(
            serde_json::from_str::<Reply>(old).unwrap(),
            Reply::LoginFilled {
                field: LoginField::Password,
                ..
            }
        ));
        let old = r#"{"kind":"login_fill_requested","request":1,"workspace":"w","grant":"g","name":"n","site":"example.com","usernames":["ada"]}"#;
        assert!(matches!(
            serde_json::from_str::<Event>(old).unwrap(),
            Event::LoginFillRequested {
                field: LoginField::Password,
                ..
            }
        ));
        let answer = Op::AnswerLoginFill {
            request: 2,
            allow: true,
            scope: Some(SigninScope::Site),
            username: Some("ada".into()),
        };
        let line = serde_json::to_string(&answer).unwrap();
        assert_eq!(
            line,
            r#"{"op":"answer_login_fill","request":2,"allow":true,"scope":"site","username":"ada"}"#
        );
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), answer);
        let bound = HostResult::LoginBound {
            binding: "b1".into(),
            origin: "https://example.com".into(),
            site: "example.com".into(),
            usernames: vec!["ada".into()],
            field: LoginField::Password,
        };
        let line = serde_json::to_string(&bound).unwrap();
        assert_eq!(
            line,
            r#"{"kind":"login_bound","binding":"b1","origin":"https://example.com","site":"example.com","usernames":["ada"]}"#
        );
        // A host from before username fields says no field: a password.
        assert_eq!(serde_json::from_str::<HostResult>(&line).unwrap(), bound);
        let bound = HostResult::LoginBound {
            binding: "b2".into(),
            origin: "https://example.com".into(),
            site: "example.com".into(),
            usernames: vec!["ada".into()],
            field: LoginField::Username,
        };
        let line = serde_json::to_string(&bound).unwrap();
        assert_eq!(
            line,
            r#"{"kind":"login_bound","binding":"b2","origin":"https://example.com","site":"example.com","usernames":["ada"],"field":"username"}"#
        );
        assert_eq!(serde_json::from_str::<HostResult>(&line).unwrap(), bound);
        let line = serde_json::to_string(&HostOp::FillLogin {
            binding: "b1".into(),
            username: "ada".into(),
        })
        .unwrap();
        assert_eq!(
            line,
            r#"{"kind":"fill_login","binding":"b1","username":"ada"}"#
        );
        assert!(
            HostOp::FillLogin {
                binding: "b1".into(),
                username: "ada".into()
            }
            .mutates()
        );
        assert!(!HostOp::BindLogin { r#ref: "e3".into() }.mutates());
        let old = r#"{"approval":"s1","workspace":"w1","scope":"site","site":"example.com"}"#;
        let entry: SigninEntry = serde_json::from_str(old).unwrap();
        assert_eq!(
            (entry.kind, entry.grant.as_deref()),
            (SigninKind::SiteSignin, None)
        );
        assert_eq!(serde_json::to_string(&entry).unwrap(), old);
        let newer = r#"{"approval":"s1","workspace":"w1","scope":"site","kind":"later"}"#;
        let entry: SigninEntry = serde_json::from_str(newer).unwrap();
        assert_eq!(entry.kind, SigninKind::Unknown);
        assert_eq!(
            serde_json::to_string(&ErrorCode::NoSavedLogin).unwrap(),
            "\"no_saved_login\""
        );
        assert_eq!(
            serde_json::to_string(&ErrorCode::ApprovalEnded).unwrap(),
            "\"approval_ended\""
        );
    }

    #[test]
    fn session_messages_on_the_wire() {
        let auto = Op::CreateWorkspace {
            engine: None,
            provenance: Some(Provenance::McpAuto),
            session_key: None,
            wait_ms: None,
            show_revealed_passwords: None,
        };
        let line = serde_json::to_string(&auto).unwrap();
        assert_eq!(line, r#"{"op":"create_workspace","provenance":"mcp_auto"}"#);
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), auto);
        let keyed = Op::CreateWorkspace {
            engine: None,
            provenance: Some(Provenance::McpAuto),
            session_key: Some("k1".into()),
            wait_ms: None,
            show_revealed_passwords: None,
        };
        let line = serde_json::to_string(&keyed).unwrap();
        assert_eq!(
            line,
            r#"{"op":"create_workspace","provenance":"mcp_auto","session_key":"k1"}"#
        );
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), keyed);
        let resume = Op::ResumeSession {
            session_key: "k1".into(),
        };
        let line = serde_json::to_string(&resume).unwrap();
        assert_eq!(line, r#"{"op":"resume_session","session_key":"k1"}"#);
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), resume);
        let resumed = Reply::Resumed {
            workspace: "w1".into(),
            token: "t".into(),
        };
        let line = serde_json::to_string(&resumed).unwrap();
        assert_eq!(line, r#"{"kind":"resumed","workspace":"w1","token":"t"}"#);
        let end = Op::EndSession {
            id: "w1".into(),
            delete_space: false,
        };
        assert_eq!(
            serde_json::to_string(&end).unwrap(),
            r#"{"op":"end_session","id":"w1"}"#
        );
        let revive = Op::ReviveSession { id: "w1".into() };
        assert_eq!(
            serde_json::to_string(&revive).unwrap(),
            r#"{"op":"revive_session","id":"w1"}"#
        );
        assert_eq!(
            serde_json::to_string(&SessionState::Settled).unwrap(),
            r#""settled""#
        );
        let info = SessionInfo {
            id: "w1".into(),
            created_ms: 5,
            last_call_ms: None,
            agents: 1,
            tabs: 2,
            provenance: Provenance::Explicit,
            state: SessionState::Ending,
            identity: None,
            agent: None,
            human_requests: Vec::new(),
            ends_ms: None,
            engine: None,
            mode: None,
            open_tabs: Vec::new(),
            space: None,
            private_test: false,
            person: false,
        };
        let reply = Reply::Sessions {
            sessions: vec![info.clone()],
        };
        assert_eq!(
            serde_json::to_string(&reply).unwrap(),
            r#"{"kind":"sessions","sessions":[{"id":"w1","created_ms":5,"agents":1,"tabs":2,"provenance":"explicit","state":"ending"}]}"#
        );
        let headless = SessionInfo {
            engine: Some("chromium".into()),
            mode: Some(BrowserMode::Headless),
            open_tabs: vec!["t1".into(), "t3".into()],
            ..info
        };
        assert_eq!(
            serde_json::to_value(&headless).unwrap()["open_tabs"],
            serde_json::json!(["t1", "t3"])
        );
        assert_eq!(serde_json::to_value(&headless).unwrap()["mode"], "headless");
        let private = SessionInfo {
            private_test: true,
            ..headless
        };
        assert_eq!(
            serde_json::to_value(&private).unwrap()["private_test"],
            true
        );
        let person = SessionInfo {
            private_test: false,
            person: true,
            ..private
        };
        let person = serde_json::to_value(&person).unwrap();
        assert_eq!(person["person"], true);
        assert!(
            serde_json::from_value::<SessionInfo>(person)
                .unwrap()
                .person
        );
    }

    /// `request_human` sends only what it sets; a resolve needs no reason.
    #[test]
    fn request_human_on_the_wire() {
        let ask = Op::RequestHuman {
            tab: "t1".into(),
            reason: Some(HumanReason::Captcha),
            detail: Some("solve it".into()),
            resolved: false,
        };
        assert_eq!(
            serde_json::to_string(&ask).unwrap(),
            r#"{"op":"request_human","tab":"t1","reason":"captcha","detail":"solve it"}"#
        );
        let done: Op =
            serde_json::from_str(r#"{"op":"request_human","tab":"t1","resolved":true}"#).unwrap();
        assert_eq!(
            done,
            Op::RequestHuman {
                tab: "t1".into(),
                reason: None,
                detail: None,
                resolved: true,
            }
        );
        let reply = Reply::HumanRequest {
            request: "h1".into(),
        };
        assert_eq!(
            serde_json::to_string(&reply).unwrap(),
            r#"{"kind":"human_request","request":"h1"}"#
        );
        let newer: HumanReason = serde_json::from_str(r#""payment""#).unwrap();
        assert_eq!(newer, HumanReason::Unknown);
    }

    /// A client's own color or glyph is not part of what it reports (#907).
    #[test]
    fn report_context_on_the_wire_drops_a_chosen_look() {
        let line =
            r#"{"op":"report_context","client":"c","pid":7,"label":"x","color":3,"glyph":"ZZ"}"#;
        let op: Op = serde_json::from_str(line).unwrap();
        let context = AgentContext {
            client: Some("c".into()),
            pid: Some(7),
            label: Some("x".into()),
            ..AgentContext::default()
        };
        assert_eq!(op, Op::ReportContext { context });
        assert_eq!(
            serde_json::to_string(&op).unwrap(),
            r#"{"op":"report_context","client":"c","pid":7,"label":"x"}"#
        );
    }

    /// `status` and `stop` must stay readable by every later service: a
    /// client probes with them before it knows the service's protocol.
    #[test]
    fn service_control_messages_on_the_wire() {
        for (message, line) in [
            (ClientMessage::Status, r#"{"type":"status"}"#),
            (
                ClientMessage::Stop {
                    token: "o".into(),
                    spare: None,
                },
                r#"{"type":"stop","token":"o"}"#,
            ),
            (
                ClientMessage::Stop {
                    token: "o".into(),
                    spare: Some("h".into()),
                },
                r#"{"type":"stop","token":"o","spare":"h"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&message).unwrap(), line);
            assert_eq!(
                serde_json::from_str::<ClientMessage>(line).unwrap(),
                message
            );
        }
        let status: ServerMessage = serde_json::from_str(
            r#"{"type":"status","protocol_min":3,"protocol_max":4,"build":"b","sessions":["w1"]}"#,
        )
        .unwrap();
        assert_eq!(
            status,
            ServerMessage::Status {
                protocol_min: 3,
                protocol_max: 4,
                build: "b".into(),
                sessions: vec!["w1".into()],
            }
        );
        for (code, name) in [
            (ErrorCode::ServiceBusy, "service_busy"),
            (ErrorCode::ServiceOutdated, "service_outdated"),
        ] {
            assert_eq!(
                serde_json::to_string(&code).unwrap(),
                format!(r#""{name}""#)
            );
        }
    }

    #[test]
    fn key_holds_and_input_refusals_have_stable_names() {
        for (code, name) in [
            (ErrorCode::InputBusy, "input_busy"),
            (ErrorCode::BrowserInstalling, "browser_installing"),
            (ErrorCode::BrowserInstallFailed, "browser_install_failed"),
            (ErrorCode::PickerActive, "picker_active"),
            (ErrorCode::ViewNotMounted, "view_not_mounted"),
            (ErrorCode::Interrupted, "interrupted"),
            (ErrorCode::PageCrashed, "page_crashed"),
        ] {
            let json = format!(r#""{name}""#);
            assert_eq!(serde_json::to_string(&code).unwrap(), json);
            assert_eq!(serde_json::from_str::<ErrorCode>(&json).unwrap(), code);
        }
        let down = Op::KeyDown {
            tab: "t1".into(),
            key: "Shift".into(),
        };
        let json = serde_json::to_string(&down).unwrap();
        assert!(json.contains(r#""op":"key_down""#), "{json}");
        assert_eq!(serde_json::from_str::<Op>(&json).unwrap(), down);
        let select = Op::SelectTab { tab: "t1".into() };
        let json = serde_json::to_string(&select).unwrap();
        assert!(json.contains(r#""op":"select_tab""#), "{json}");
        assert_eq!(serde_json::from_str::<Op>(&json).unwrap(), select);
        let host = serde_json::to_string(&HostOp::SelectTab).unwrap();
        assert_eq!(host, r#"{"kind":"select_tab"}"#);
        assert!(!HostOp::SelectTab.mutates());
    }

    #[test]
    fn host_error_codes_and_mutation_classes() {
        for (code, name) in [
            (ErrorCode::HostUnavailable, "host_unavailable"),
            (ErrorCode::HostTaken, "host_taken"),
            (ErrorCode::OutcomeUnknown, "outcome_unknown"),
            (ErrorCode::StaleRevision, "stale_revision"),
        ] {
            let json = format!(r#""{name}""#);
            assert_eq!(serde_json::to_string(&code).unwrap(), json);
            assert_eq!(serde_json::from_str::<ErrorCode>(&json).unwrap(), code);
        }
        let mutates = |op: HostOp| op.mutates();
        assert!(mutates(HostOp::Navigate { url: "u".into() }));
        assert!(mutates(HostOp::SetViewport { viewport: None }));
        assert!(mutates(HostOp::Click { r#ref: "e1".into() }));
        assert!(mutates(HostOp::OpenTab { url: None }));
        assert!(mutates(HostOp::Press {
            r#ref: None,
            key: "Enter".into()
        }));
        assert!(mutates(HostOp::Fill {
            r#ref: "e1".into(),
            text: String::new()
        }));
        let press = r#"{"kind":"press","key":"Mod+A"}"#;
        assert_eq!(
            serde_json::from_str::<HostOp>(press).unwrap(),
            HostOp::Press {
                r#ref: None,
                key: "Mod+A".into()
            }
        );
        assert!(!mutates(HostOp::Snapshot {
            root: None,
            show_revealed_passwords: None
        }));
        assert!(!mutates(HostOp::Screenshot {
            area: Area::Viewport
        }));
        assert!(!mutates(HostOp::Wake));
    }

    #[test]
    fn a_legacy_host_screenshot_reply_has_no_element_mapping() {
        let json = r#"{"kind":"screenshot","png_base64":"QUJD"}"#;
        let reply = HostResult::Screenshot {
            png_base64: "QUJD".into(),
            element: None,
            geometry: None,
        };
        assert_eq!(serde_json::from_str::<HostResult>(json).unwrap(), reply);
        assert_eq!(serde_json::to_string(&reply).unwrap(), json);
    }

    #[test]
    fn engine_specific_ops_are_namespaced() {
        let op = Op::ChromiumTraceStop { tab: "t1".into() };
        let line = serde_json::to_string(&op).unwrap();
        assert_eq!(line, r#"{"op":"chromium.trace_stop","tab":"t1"}"#);
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), op);
    }

    #[test]
    fn workflow_steps_are_flat_objects() {
        let steps = vec![
            Step::Navigate {
                url: "http://a/".into(),
            },
            Step::Click {
                target: Target::Selector("button".into()),
            },
            Step::Type {
                target: Target::Ref("e2".into()),
                text: "hi".into(),
            },
            Step::Fill {
                target: Target::Selector("#name".into()),
                text: "Ada".into(),
            },
            Step::Press {
                target: None,
                key: "Mod+A".into(),
            },
            Step::Wait {
                until: Condition::Text("Count: 1".into()),
                timeout_ms: Some(2000),
            },
            Step::Assert {
                that: Condition::Visible(Target::Selector("#out".into())),
            },
        ];
        let line = serde_json::to_string(&steps).unwrap();
        assert_eq!(
            line,
            concat!(
                r#"[{"step":"navigate","url":"http://a/"},"#,
                r#"{"step":"click","selector":"button"},"#,
                r#"{"step":"type","ref":"e2","text":"hi"},"#,
                r##"{"step":"fill","selector":"#name","text":"Ada"},"##,
                r#"{"step":"press","key":"Mod+A"},"#,
                r#"{"step":"wait","text":"Count: 1","timeout_ms":2000},"#,
                r##"{"step":"assert","visible":{"selector":"#out"}}]"##
            )
        );
        assert_eq!(serde_json::from_str::<Vec<Step>>(&line).unwrap(), steps);
        let wait: Step = serde_json::from_str(r#"{"step":"wait","text":"x"}"#).unwrap();
        assert_eq!(
            wait,
            Step::Wait {
                until: Condition::Text("x".into()),
                timeout_ms: None
            }
        );
        for bad in [
            r#"{"step":"click"}"#,
            r#"{"step":"assert","txt":"x"}"#,
            r##"{"step":"click","ref":"e2","selector":"#go"}"##,
            r##"{"step":"assert","text":"Saved","visible":{"selector":"#x"}}"##,
            r#"{"step":"wait","text":"Saved","timeout":30000}"#,
            r##"{"step":"click","selector":"#go","text":"oops"}"##,
            r##"{"step":"navigate","url":"http://a/","selector":"#x"}"##,
            r#"{"step":"assert","text":"x","timeout_ms":5}"#,
            r#"{"step":"type","ref":"e1"}"#,
            r#"{"step":"jump"}"#,
        ] {
            let err = serde_json::from_str::<Step>(bad).unwrap_err();
            assert!(!err.to_string().is_empty(), "{bad}");
        }
    }

    /// #819: the newer steps and conditions, and `optional`, which only a
    /// workflow step takes.
    #[test]
    fn newer_workflow_steps_decode_strictly() {
        let steps: Vec<WorkflowStep> = serde_json::from_str(concat!(
            r##"[{"step":"select_option","selector":"#size","option":"L"},"##,
            r#"{"step":"paste","text":"hi"},"#,
            r#"{"step":"sleep","ms":200},"#,
            r#"{"step":"extract","ref":"e4","optional":true},"#,
            r#"{"step":"wait","url":"/done","timeout_ms":3000},"#,
            r#"{"step":"assert","gone":{"ref":"e2"}}]"#
        ))
        .unwrap();
        assert_eq!(
            steps,
            [
                Step::SelectOption {
                    target: Target::Selector("#size".into()),
                    option: "L".into(),
                }
                .into(),
                Step::Paste {
                    target: None,
                    text: "hi".into(),
                }
                .into(),
                Step::Sleep { ms: 200 }.into(),
                WorkflowStep {
                    step: Step::Extract {
                        target: Target::Ref("e4".into()),
                    },
                    optional: true,
                },
                Step::Wait {
                    until: Condition::Url("/done".into()),
                    timeout_ms: Some(3000),
                }
                .into(),
                Step::Assert {
                    that: Condition::Gone(Target::Ref("e2".into())),
                }
                .into(),
            ]
        );
        let line = serde_json::to_string(&steps).unwrap();
        assert!(
            line.contains(r#"{"step":"extract","ref":"e4","optional":true}"#),
            "{line}"
        );
        assert!(!line.contains(r#""optional":false"#), "{line}");
        assert_eq!(
            serde_json::from_str::<Vec<WorkflowStep>>(&line).unwrap(),
            steps
        );
        for bad in [
            r#"{"step":"sleep"}"#,
            r#"{"step":"sleep","ms":5,"text":"x"}"#,
            r#"{"step":"select_option","ref":"e1"}"#,
            r#"{"step":"extract"}"#,
            r#"{"step":"wait","url":"/a","text":"b"}"#,
            r#"{"step":"click","ref":"e1","url":"/a"}"#,
            r#"{"step":"click","ref":"e1","option":"L"}"#,
            r#"{"step":"assert","gone":{"ref":"e1"},"visible":{"ref":"e1"}}"#,
        ] {
            assert!(serde_json::from_str::<WorkflowStep>(bad).is_err(), "{bad}");
        }
        let bare = serde_json::from_str::<Step>(r#"{"step":"paste","text":"x","optional":true}"#);
        assert!(bare.unwrap_err().to_string().contains("optional"));
    }

    /// #819: type, fill and paste send `text` or a `secret` by name, and a
    /// workflow's secrets never show in its `Debug`.
    #[test]
    fn steps_name_secrets_and_ops_hide_their_values() {
        let line = r##"{"op":"workflow","tab":"t1","steps":[{"step":"fill","selector":"#pw","secret":"pw"}],"secrets":{"pw":"hunter2"}}"##;
        let op: Op = serde_json::from_str(line).unwrap();
        let Op::Workflow { steps, secrets, .. } = &op else {
            panic!("{op:?}")
        };
        assert_eq!(
            steps[0].step,
            Step::Fill {
                target: Target::Selector("#pw".into()),
                text: Text::Secret("pw".into()),
            }
        );
        assert_eq!(secrets["pw"], SecretValue("hunter2".into()));
        assert!(!format!("{op:?}").contains("hunter2"), "{op:?}");
        assert_eq!(serde_json::to_string(&op).unwrap(), line);
        let plain = serde_json::to_string(&Op::Workflow {
            tab: "t1".into(),
            steps: vec![],
            secrets: BTreeMap::new(),
        })
        .unwrap();
        assert!(!plain.contains("secrets"), "{plain}");
        for bad in [
            r#"{"step":"type","ref":"e1","text":"a","secret":"b"}"#,
            r#"{"step":"paste"}"#,
            r#"{"step":"click","ref":"e1","secret":"b"}"#,
            r#"{"step":"wait","secret":"b"}"#,
        ] {
            assert!(serde_json::from_str::<Step>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pointer_ops_and_steps_name_their_gesture_and_frame() {
        let op = Op::Pointer {
            tab: "t1".into(),
            r#ref: "e3".into(),
            gesture: Gesture::Drag {
                path: vec![[0.1, 0.1], [0.5, 0.5]],
            },
            origin: Origin::Content,
            unit: Unit::Frac,
            observation: None,
        };
        let line = serde_json::to_string(&op).unwrap();
        assert_eq!(
            line,
            r#"{"op":"pointer","tab":"t1","ref":"e3","gesture":{"kind":"drag","path":[[0.1,0.1],[0.5,0.5]]},"unit":"frac"}"#
        );
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), op);
        let observed: Op = serde_json::from_str(
            r#"{"op":"pointer","tab":"t1","ref":"e3","gesture":{"kind":"click","x":4,"y":5},"observation":"ob1"}"#,
        )
        .unwrap();
        assert!(matches!(observed, Op::Pointer { observation: Some(o), .. } if o == "ob1"));
        let wheel: Gesture =
            serde_json::from_str(r#"{"kind":"wheel","x":1,"y":2,"delta_y":120}"#).unwrap();
        assert_eq!(
            wheel,
            Gesture::Wheel {
                x: 1.0,
                y: 2.0,
                delta_x: 0.0,
                delta_y: 120.0
            }
        );
        assert!(serde_json::from_str::<Gesture>(r#"{"kind":"click","x":1,"y":2,"z":3}"#).is_err());

        let step: Step = serde_json::from_str(
            r##"{"step":"pointer","selector":"#board","origin":"border","gesture":{"kind":"hover","x":3,"y":4}}"##,
        )
        .unwrap();
        assert_eq!(
            step,
            Step::Pointer {
                target: Target::Selector("#board".into()),
                gesture: Gesture::Hover { x: 3.0, y: 4.0 },
                origin: Origin::Border,
                unit: Unit::Px,
            }
        );
        for bad in [
            r#"{"step":"pointer","ref":"e1"}"#,
            r#"{"step":"pointer","gesture":{"kind":"scroll_into_view"}}"#,
            r#"{"step":"click","ref":"e1","unit":"frac"}"#,
            r#"{"step":"pointer","ref":"e1","text":"x","gesture":{"kind":"scroll_into_view"}}"#,
        ] {
            assert!(serde_json::from_str::<Step>(bad).is_err(), "{bad}");
        }

        assert!(
            Gesture::Drag {
                path: vec![[0.0, 0.0]]
            }
            .check()
            .is_err()
        );
        assert!(
            Gesture::Click {
                x: f64::NAN,
                y: 0.0
            }
            .check()
            .is_err()
        );
        assert!(Gesture::ScrollIntoView {}.check().is_ok());
        assert_eq!(
            serde_json::to_string(&Gesture::ScrollIntoView {}).unwrap(),
            r#"{"kind":"scroll_into_view"}"#
        );
        assert!(serde_json::from_str::<Gesture>(r#"{"kind":"scroll_into_view","x":1}"#).is_err());
        for kind in ["down", "move", "up"] {
            let line = format!(r#"{{"kind":"{kind}","x":1.5,"y":2.0}}"#);
            let gesture: Gesture = serde_json::from_str(&line).unwrap();
            assert_eq!(gesture.points(), vec![[1.5, 2.0]], "{kind}");
            assert!(gesture.check().is_ok());
            assert!(serde_json::from_str::<Gesture>(&format!(r#"{{"kind":"{kind}"}}"#)).is_err());
        }
    }

    #[test]
    fn hosted_url_changes_round_trip_with_optional_history_flags() {
        for line in [
            r#"{"kind":"url_changed","url":"https://example.test/"}"#,
            r#"{"kind":"url_changed","url":"https://example.test/","can_go_back":false,"can_go_forward":true}"#,
        ] {
            let event = serde_json::from_str::<HostEvent>(line).unwrap();
            assert_eq!(serde_json::to_string(&event).unwrap(), line);
        }
    }

    #[test]
    fn events_are_tagged_by_kind_and_unknown_ones_decode() {
        let msg = ServerMessage::Event {
            event: Event::LoadState {
                tab: "t1".into(),
                state: LoadState::Complete,
            },
        };
        let line = serde_json::to_string(&msg).unwrap();
        assert_eq!(
            line,
            r#"{"type":"event","event":{"kind":"load_state","tab":"t1","state":"complete"}}"#
        );
        assert_eq!(serde_json::from_str::<ServerMessage>(&line).unwrap(), msg);
        let notice = Event::Notice {
            notice: Notice::Restarted,
        };
        let line = serde_json::to_string(&notice).unwrap();
        assert_eq!(line, r#"{"kind":"notice","notice":{"kind":"restarted"}}"#);
        assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), notice);
        assert_eq!(
            serde_json::to_string(&Event::NoteAnchorLost { tab: "t1".into() }).unwrap(),
            r#"{"kind":"note_anchor_lost","tab":"t1"}"#
        );
        let refused = Event::PopupRefused { tab: "t1".into() };
        let line = serde_json::to_string(&refused).unwrap();
        assert_eq!(line, r#"{"kind":"popup_refused","tab":"t1"}"#);
        assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), refused);
        let newer: Event = serde_json::from_str(r#"{"kind":"tab_moved","tab":"t1"}"#).unwrap();
        assert_eq!(newer, Event::Unknown);
        assert_eq!(
            serde_json::to_string(&Op::Subscribe).unwrap(),
            r#"{"op":"subscribe"}"#
        );
    }

    #[test]
    fn anchor_messages_round_trip() {
        let picked = serde_json::json!({"op":"picked_anchor","tab":"t1","ref":"e4"});
        let op = Op::PickedAnchor {
            tab: "t1".into(),
            r#ref: "e4".into(),
        };
        assert_eq!(serde_json::to_value(&op).unwrap(), picked);
        assert_eq!(serde_json::from_value::<Op>(picked).unwrap(), op);

        let saved = serde_json::json!({
            "url":"https://example.test/",
            "dom":{"origin":"https://example.test","nonce":"fixture","text":"{}"}
        });
        let anchor = ElementAnchor::from_pick(
            "https://example.test/".into(),
            Untrusted {
                origin: "https://example.test".into(),
                nonce: "fixture".into(),
                text: "{}".into(),
            },
        );
        let lookup = serde_json::json!({"op":"lookup_anchor","tab":"t1","anchor":saved});
        let op = Op::LookupAnchor {
            tab: "t1".into(),
            anchor: anchor.clone(),
        };
        assert_eq!(serde_json::to_value(&op).unwrap(), lookup);
        assert_eq!(serde_json::from_value::<Op>(lookup).unwrap(), op);
        let mut hidden = saved.clone();
        hidden["page"] = "p1".into();
        let named = anchor.clone().on_page("p1".into());
        assert_eq!(serde_json::to_value(&named).unwrap(), hidden);
        let reply = Reply::Anchor { anchor };
        let wire = serde_json::json!({"kind":"anchor","anchor":saved});
        assert_eq!(serde_json::to_value(&reply).unwrap(), wire);
        assert_eq!(serde_json::from_value::<Reply>(wire).unwrap(), reply);

        for (outcome, value) in [
            (
                AnchorLookup::Found {
                    r#ref: "e5".into(),
                    revision: 3,
                },
                serde_json::json!({"status":"found","ref":"e5","revision":3}),
            ),
            (
                AnchorLookup::Ambiguous,
                serde_json::json!({"status":"ambiguous"}),
            ),
            (
                AnchorLookup::Missing,
                serde_json::json!({"status":"missing"}),
            ),
            (
                AnchorLookup::OtherPage {
                    url: "https://example.test/elsewhere".into(),
                },
                serde_json::json!({"status":"other_page","url":"https://example.test/elsewhere"}),
            ),
        ] {
            let reply = Reply::AnchorLookup { outcome };
            let wire = serde_json::json!({"kind":"anchor_lookup","outcome":value});
            assert_eq!(serde_json::to_value(&reply).unwrap(), wire);
            assert_eq!(serde_json::from_value::<Reply>(wire).unwrap(), reply);
        }
    }

    #[test]
    fn overlay_messages_round_trip() {
        let items = vec![OverlayItem {
            r#ref: "e7".into(),
            badge: Some("Review".into()),
            outline: true,
        }];
        let set = Op::SetOverlay {
            tab: "t1".into(),
            revision: 3,
            items: items.clone(),
        };
        let json = serde_json::json!({"op":"set_overlay","tab":"t1","revision":3,"items":[{"ref":"e7","badge":"Review","outline":true}]});
        assert_eq!(serde_json::to_value(&set).unwrap(), json);
        assert_eq!(serde_json::from_value::<Op>(json).unwrap(), set);
        let clear = Op::ClearOverlay { tab: "t1".into() };
        let json = serde_json::json!({"op":"clear_overlay","tab":"t1"});
        assert_eq!(serde_json::to_value(&clear).unwrap(), json);
        assert_eq!(serde_json::from_value::<Op>(json).unwrap(), clear);
        for op in [
            HostOp::SetOverlay {
                layer: "12".into(),
                items,
            },
            HostOp::ClearOverlay { layer: "12".into() },
        ] {
            assert_eq!(
                serde_json::from_value::<HostOp>(serde_json::to_value(&op).unwrap()).unwrap(),
                op
            );
        }
        let placement = OverlayPlacement {
            drawn: vec!["e7".into()],
            hidden: vec!["e8".into()],
            missing: vec!["e9".into()],
        };
        let reply = Reply::OverlayPlacement(placement.clone());
        let hosted = HostResult::OverlayPlacement(placement);
        assert_eq!(
            serde_json::from_value::<Reply>(serde_json::to_value(&reply).unwrap()).unwrap(),
            reply
        );
        assert_eq!(
            serde_json::from_value::<HostResult>(serde_json::to_value(&hosted).unwrap()).unwrap(),
            hosted
        );
        assert_eq!(
            serde_json::to_value(Capability::Overlay).unwrap(),
            "overlay"
        );
    }

    #[test]
    fn note_marker_messages_round_trip() {
        let op = Op::SetNoteMarkers {
            tab: "t1".into(),
            note_ids: vec!["n1".into(), "n2".into()],
            outline: None,
        };
        let json = serde_json::to_string(&op).unwrap();
        assert_eq!(
            json,
            r#"{"op":"set_note_markers","tab":"t1","note_ids":["n1","n2"]}"#
        );
        assert_eq!(serde_json::from_str::<Op>(&json).unwrap(), op);
        let op = Op::SetNoteMarkers {
            tab: "t1".into(),
            note_ids: vec!["n1".into()],
            outline: Some(MarkerOutline::Note {
                note: "n1".into(),
                reveal: true,
            }),
        };
        let json = serde_json::to_string(&op).unwrap();
        assert_eq!(
            json,
            r#"{"op":"set_note_markers","tab":"t1","note_ids":["n1"],"outline":{"kind":"note","note":"n1","reveal":true}}"#
        );
        assert_eq!(serde_json::from_str::<Op>(&json).unwrap(), op);
        let picked = MarkerOutline::Picked {
            r#ref: "e4".into(),
            revision: 2,
            others: Vec::new(),
        };
        assert_eq!(
            serde_json::to_string(&picked).unwrap(),
            r#"{"kind":"picked","ref":"e4","revision":2}"#
        );
        let legacy =
            serde_json::from_str::<MarkerOutline>(r#"{"kind":"picked","ref":"e4","revision":2}"#);
        assert_eq!(legacy.unwrap(), picked);
        let call = HostOp::SetMarkers {
            markers: vec![MarkerTarget {
                note: "n1".into(),
                r#ref: "e7".into(),
                ..MarkerTarget::default()
            }],
        };
        assert!(!call.mutates(), "marker replacement is safe to retry");
        let json = serde_json::to_string(&call).unwrap();
        assert_eq!(
            json, r#"{"kind":"set_markers","markers":[{"note":"n1","ref":"e7"}]}"#,
            "without an outline the line is unchanged for older hosts"
        );
        assert_eq!(serde_json::from_str::<HostOp>(&json).unwrap(), call);
        let response = HostResult::Markers {
            drawn: vec!["n1".into()],
            hidden: vec!["n3".into()],
        };
        let json = serde_json::to_string(&response).unwrap();
        assert_eq!(serde_json::from_str::<HostResult>(&json).unwrap(), response);
        let reply = Reply::NoteMarkers(NoteMarkers {
            drawn: vec!["n1".into(), "n5".into()],
            missing: vec!["n2".into()],
            hidden: vec!["n3".into()],
            elsewhere: vec!["n4".into()],
            together: vec![vec!["n1".into(), "n5".into()]],
        });
        let json = serde_json::to_string(&reply).unwrap();
        assert_eq!(serde_json::from_str::<Reply>(&json).unwrap(), reply);
        let legacy = serde_json::json!({"drawn": ["n1"], "hidden": [], "missing": []});
        let reply: NoteMarkers = serde_json::from_value(legacy.clone()).unwrap();
        assert!(reply.together.is_empty());
        assert_eq!(serde_json::to_value(reply).unwrap(), legacy);
    }

    /// #950: the fragment and tracking parameters change no page.
    #[test]
    fn a_page_ignores_its_fragment_and_tracking_parameters() {
        assert_eq!(page("http://a/s?tab=p#top"), "http://a/s?tab=p");
        assert_eq!(
            page("http://a/s?utm_source=x&tab=p&gclid=1"),
            "http://a/s?tab=p"
        );
        assert_eq!(page("http://a/s?utm_medium=x"), "http://a/s");
        assert_ne!(page("http://a/s?tab=p"), page("http://a/s?tab=q"));
        assert_ne!(page("http://a/s"), page("http://a/t"));
    }

    /// #664: note ops and events on the wire; defaults stay off the line.
    #[test]
    fn notes_on_the_wire() {
        let create = Op::NoteCreate {
            tab: "t1".into(),
            r#ref: "e3".into(),
            revision: 2,
            text: "bigger".into(),
            screenshot: false,
            group: None,
        };
        let line = serde_json::to_string(&create).unwrap();
        assert_eq!(
            line,
            r#"{"op":"note_create","tab":"t1","ref":"e3","revision":2,"text":"bigger"}"#
        );
        assert_eq!(serde_json::from_str::<Op>(&line).unwrap(), create);
        let image = Op::NoteImage {
            note: "n1".into(),
            image: NoteImage::Answer,
        };
        assert_eq!(
            serde_json::to_string(&image).unwrap(),
            r#"{"op":"note_image","note":"n1","image":"answer"}"#
        );
        assert_eq!(
            serde_json::to_string(&Op::NoteList {
                drafts: false,
                revisions: false
            })
            .unwrap(),
            r#"{"op":"note_list"}"#
        );
        // An older daemon must reject a conditional operation instead of
        // executing its unconditional equivalent and ignoring the revision.
        for (op, name) in [
            (
                Op::NoteAckAt {
                    note: "n1".into(),
                    request_revision: 3,
                },
                "note_ack_at",
            ),
            (
                Op::NoteAnswerAt {
                    note: "n1".into(),
                    request_revision: 3,
                    text: "done".into(),
                    keep: false,
                },
                "note_answer_at",
            ),
            (
                Op::NoteEdit {
                    note: "n1".into(),
                    request_revision: 3,
                    text: "edited".into(),
                },
                "note_edit",
            ),
        ] {
            let wire = serde_json::to_value(&op).unwrap();
            assert_eq!(wire["op"], name);
            assert_eq!(wire["request_revision"], 3);
            assert_eq!(serde_json::from_value::<Op>(wire).unwrap(), op);
        }
        // A client that names no tab still sends every draft.
        let all: Op = serde_json::from_str(r#"{"op":"note_send"}"#).unwrap();
        assert!(matches!(all, Op::NoteSend { tab: None }));
        for line in [
            r#"{"op":"note_link","notes":["n2","n1"]}"#,
            r#"{"op":"note_unlink","note":"n1","session":"s1"}"#,
        ] {
            let op: Op = serde_json::from_str(line).unwrap();
            assert_eq!(serde_json::to_string(&op).unwrap(), line);
        }
        assert_eq!(
            serde_json::to_string(&Op::NoteSend {
                tab: Some("t2".into())
            })
            .unwrap(),
            r#"{"op":"note_send","tab":"t2"}"#
        );
        let changed = Event::NoteChanged {
            note: "n1".into(),
            request_revision: None,
            status: NoteStatus::Acknowledged,
            tab: Some("t1".into()),
        };
        let line = serde_json::to_string(&changed).unwrap();
        assert_eq!(
            line,
            r#"{"kind":"note_changed","note":"n1","status":"acknowledged","tab":"t1"}"#
        );
        assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), changed);
        let older: Event =
            serde_json::from_str(r#"{"kind":"note_changed","note":"n1","status":"open"}"#).unwrap();
        assert!(matches!(older, Event::NoteChanged { tab: None, .. }));
        let group = Event::NoteGroupChanged { tab: "t1".into() };
        let line = serde_json::to_string(&group).unwrap();
        assert_eq!(line, r#"{"kind":"note_group_changed","tab":"t1"}"#);
        assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), group);
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum OlderEvent {
            NoteChanged,
            #[serde(other)]
            Unknown,
        }
        assert!(matches!(
            serde_json::from_str::<OlderEvent>(&line).unwrap(),
            OlderEvent::Unknown
        ));
        let claimed = Event::NotesClaimed {
            tab: "t1".into(),
            holder: Some("agent".into()),
        };
        let line = serde_json::to_string(&claimed).unwrap();
        assert_eq!(
            line,
            r#"{"kind":"notes_claimed","tab":"t1","holder":"agent"}"#
        );
        assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), claimed);
        assert_eq!(
            serde_json::to_string(&Event::NotesClaimed {
                tab: "t1".into(),
                holder: None
            })
            .unwrap(),
            r#"{"kind":"notes_claimed","tab":"t1"}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::SharesChanged).unwrap(),
            r#"{"kind":"shares_changed"}"#
        );
        let again = Op::NoteSendAgain { note: "n1".into() };
        assert_eq!(
            serde_json::to_string(&again).unwrap(),
            r#"{"op":"note_send_again","note":"n1"}"#
        );
        let newer: NoteStatus = serde_json::from_str(r#""archived""#).unwrap();
        assert_eq!(newer, NoteStatus::Unknown);
    }

    #[test]
    fn attach_profile_has_a_stable_wire_form() {
        let json = serde_json::to_string(&Op::AttachProfile).unwrap();
        assert_eq!(json, r#"{"op":"attach_profile"}"#);
        assert_eq!(
            serde_json::from_str::<Op>(&json).unwrap(),
            Op::AttachProfile
        );
        let reply = Reply::Profile {
            store: "0f".repeat(16),
        };
        let json = serde_json::to_string(&reply).unwrap();
        assert_eq!(serde_json::from_str::<Reply>(&json).unwrap(), reply);
    }

    #[test]
    fn marked_text_is_bounded_by_the_nonce() {
        let u = Untrusted {
            origin: "http://127.0.0.1:1".into(),
            nonce: "abc".into(),
            text: "- button \"Go\" [ref=e1]".into(),
        };
        let m = u.marked();
        assert!(
            m.starts_with("<<<untrusted-page-content nonce=abc origin=http://127.0.0.1:1>>>\n")
        );
        assert!(m.ends_with("\n<<<end-untrusted-page-content nonce=abc>>>"));
    }
}
