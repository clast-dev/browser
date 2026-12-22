//! Whether a newer build of the installed channel is out: the channel and
//! version [`BUILD_ID`](clast_browser_sdk::BUILD_ID) names, the newest
//! release of that channel on GitHub, and what the sidebar's update button
//! shows for it. A nightly is offered nightlies, an alpha alphas, and a
//! release only releases; a local build names no channel and never checks.

use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use serde_json::Value;

/// The repository's releases, newest first, a page at a time. Every nightly
/// is kept (`docs/releases.md`), so an alpha or release can be pages back.
pub const FEED: &str = "https://api.github.com/repos/clast-dev/browser/releases?per_page=100";
/// The most pages a check reads: far more releases than exist.
const MAX_PAGES: usize = 100;
/// The only origin a GitHub token is sent to.
const GITHUB_API: &str = "https://api.github.com/";
/// Where the GitHub CLI may live: an app opened from Finder has no shell `PATH`.
const GH: [&str; 3] = ["gh", "/opt/homebrew/bin/gh", "/usr/local/bin/gh"];
/// Points the check at another feed of the same shape, for tests.
pub const FEED_ENV: &str = "CLAST_BROWSER_UPDATE_FEED";
/// How often a running window checks again.
pub const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_FEED_BYTES: u64 = 4 << 20;
const MAX_SUMS_BYTES: u64 = 64 << 10;
const MAX_APP_BYTES: u64 = 2 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Nightly,
    Alpha,
    Release,
}

impl Channel {
    pub fn label(self) -> &'static str {
        match self {
            Channel::Nightly => "nightly",
            Channel::Alpha => "alpha",
            Channel::Release => "release",
        }
    }
}

/// A build of a channel, ordered against the other builds of its channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Build {
    pub channel: Channel,
    /// The version as its release tag names it, without the `v`:
    /// `0.1.0-nightly.20261206.633078a`, `0.1.0-alpha.1` or `0.1.0`.
    pub label: String,
    /// Compared field by field: nightlies by date, then version; alphas by
    /// version, then number; releases by version.
    rank: [u64; 4],
}

impl Build {
    /// The installed build from its id: `0.1.0-nightly.20261206.633078a`,
    /// `0.1.0-alpha.1+633078a` or `0.1.0+633078a`. `None` for a local
    /// build: a bare commit, or a plain `cargo build`'s crate version.
    pub fn installed(id: &str) -> Option<Self> {
        let (label, commit) = match id.split_once('+') {
            Some((label, commit)) => (label, Some(commit)),
            None => (id, None),
        };
        let build = Self::parse(label)?;
        // Alphas and releases carry their commit as build metadata; a
        // nightly's label already ends with it.
        (build.channel == Channel::Nightly || commit.is_some_and(|commit| !commit.is_empty()))
            .then_some(build)
    }

    /// A release's build from its tag: `v0.1.0-nightly.20261206.633078a`,
    /// `v0.1.0-alpha.1` or `v0.1.0`. Other tags name no channel.
    pub fn from_tag(tag: &str) -> Option<Self> {
        Self::parse(tag.strip_prefix('v')?)
    }

    fn parse(label: &str) -> Option<Self> {
        let (version, pre) = match label.split_once('-') {
            Some((version, pre)) => (version, Some(pre)),
            None => (label, None),
        };
        let mut parts = version.split('.');
        let mut part = || parts.next().and_then(number);
        let (major, minor, patch) = (part()?, part()?, part()?);
        if parts.next().is_some() {
            return None;
        }
        let (channel, rank) = match pre.map(|pre| pre.split('.').collect::<Vec<_>>()) {
            None => (Channel::Release, [major, minor, patch, 0]),
            Some(fields) => match fields.as_slice() {
                ["alpha", n] => (Channel::Alpha, [major, minor, patch, number(n)?]),
                ["nightly", date, commit]
                    if date.len() == 8
                        && !commit.is_empty()
                        && commit.bytes().all(|b| b.is_ascii_hexdigit()) =>
                {
                    (Channel::Nightly, [number(date)?, major, minor, patch])
                }
                _ => return None,
            },
        };
        Some(Self {
            channel,
            label: label.to_owned(),
            rank,
        })
    }

    /// Whether this is a later build of `other`'s channel.
    pub fn newer_than(&self, other: &Build) -> bool {
        self.channel == other.channel && self.rank > other.rank
    }
}

fn number(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// A published release and its page on GitHub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub build: Build,
    pub page: String,
    /// Its Mac app and checksums, when it has both.
    pub download: Option<Download>,
}

/// Where a release's Mac app and its `SHA256SUMS` download from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Download {
    /// The zip's asset name, as `SHA256SUMS` lists it.
    pub name: String,
    pub zip: String,
    pub sums: String,
    /// The URLs are GitHub API asset URLs, read with a token: the release
    /// came from a private repository.
    pub private: bool,
}

/// The Mac app's asset name for a release label (`docs/releases.md`).
pub fn mac_asset(label: &str) -> String {
    format!("Clast-Browser-{label}-macos-arm64.zip")
}

fn download(release: &Value, label: &str, private: bool) -> Option<Download> {
    let name = mac_asset(label);
    // A private repository's browser URLs need a browser session; its API
    // asset URLs take the token.
    let field = if private {
        "url"
    } else {
        "browser_download_url"
    };
    let url = |wanted: &str| {
        release["assets"].as_array()?.iter().find_map(|asset| {
            (asset["name"].as_str()? == wanted).then(|| asset[field].as_str().map(str::to_owned))?
        })
    };
    Some(Download {
        zip: url(&name)?,
        sums: url("SHA256SUMS")?,
        name,
        private,
    })
}

/// A GitHub token for `url`, only when it is GitHub's API: `GH_TOKEN` or
/// `GITHUB_TOKEN`, else the GitHub CLI's login (`gh auth token`).
pub fn github_token(url: &str) -> Option<String> {
    if !url.starts_with(GITHUB_API) {
        return None;
    }
    let env = ["GH_TOKEN", "GITHUB_TOKEN"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok());
    let gh = GH.into_iter().filter_map(|gh| {
        let out = Command::new(gh)
            .args(["auth", "token", "--hostname", "github.com"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then_some(String::from_utf8(out.stdout).ok()?)
    });
    env.chain(gh)
        .map(|token| token.trim().to_owned())
        .find(|token| !token.is_empty())
}

/// Finds the token for a URL; [`github_token`] outside tests.
type Token<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The newest published release of `channel` in a GitHub releases list,
/// read from a `private` repository or a public one. Drafts never count,
/// nor, for the release channel, a prerelease.
pub fn newest(feed: &str, channel: Channel, private: bool) -> Result<Option<Release>, String> {
    let releases: Vec<Value> =
        serde_json::from_str(feed).map_err(|error| format!("unreadable release list: {error}"))?;
    Ok(releases
        .iter()
        .filter(|release| release["draft"].as_bool() != Some(true))
        .filter(|release| {
            channel != Channel::Release || release["prerelease"].as_bool() != Some(true)
        })
        .filter_map(|release| {
            let build = Build::from_tag(release["tag_name"].as_str()?)?;
            let page = release["html_url"].as_str()?.to_owned();
            let download = download(release, &build.label, private);
            (build.channel == channel).then_some(Release {
                build,
                page,
                download,
            })
        })
        .max_by(|a, b| a.build.rank.cmp(&b.build.rank)))
}

/// The feed a check reads: [`FEED_ENV`] when set, else [`FEED`].
pub fn feed_url() -> String {
    std::env::var(FEED_ENV)
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| FEED.to_owned())
}

/// Reads the feed at `url` and returns the newest release of the installed
/// build's channel when it is newer. It follows the list's next pages until
/// one holds a build of that channel. A private repository's list answers
/// 404 without a token; the check then asks again with [`github_token`].
/// Blocks: run it off the UI thread.
pub fn check(installed: &Build, url: &str) -> Result<Option<Release>, String> {
    check_with(installed, url, &github_token)
}

fn check_with(installed: &Build, url: &str, token: Token) -> Result<Option<Release>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .build()
        .into();
    let read = |url: &str, token: Option<&str>| {
        let mut request = agent
            .get(url)
            .header("Accept", "application/vnd.github+json");
        if let Some(token) = token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        request.call()
    };
    let mut bearer = None;
    let mut reply = read(url, None);
    if let Err(ureq::Error::StatusCode(404)) = reply
        && let Some(found) = token(url)
    {
        reply = read(url, Some(&found));
        bearer = Some(found);
    }
    // Later pages go to the first one's origin only, the token with them.
    let origin = format!(
        "{}/",
        url.splitn(4, '/').take(3).collect::<Vec<_>>().join("/")
    );
    for read_pages in 1..=MAX_PAGES {
        let page = reply.map_err(|error| match error {
            ureq::Error::StatusCode(code) => format!("the release list answered HTTP {code}"),
            error => error.to_string(),
        })?;
        let next = page
            .headers()
            .get("link")
            .and_then(|link| link.to_str().ok())
            .and_then(|link| next_page(link, &origin));
        let feed = page
            .into_body()
            .with_config()
            .limit(MAX_FEED_BYTES)
            .read_to_string()
            .map_err(|error| error.to_string())?;
        // GitHub lists releases newest first, so the first page with a
        // build of the channel holds its latest ones. A build published
        // pages after a higher version, such as a fix to an older line,
        // hides that version, as it did when the check read one page.
        if let Some(release) = newest(&feed, installed.channel, bearer.is_some())? {
            return Ok(release.build.newer_than(installed).then_some(release));
        }
        let Some(next) = next else {
            return Ok(None);
        };
        if read_pages == MAX_PAGES {
            break;
        }
        reply = read(&next, bearer.as_deref());
    }
    Err(format!("the release list has more than {MAX_PAGES} pages"))
}

/// The `rel="next"` target of a `Link` header, when it is under `origin`.
fn next_page(link: &str, origin: &str) -> Option<String> {
    link.split(',').find_map(|part| {
        let (target, params) = part.split_once(';')?;
        let target = target.trim().strip_prefix('<')?.strip_suffix('>')?;
        (params
            .split(';')
            .any(|param| param.trim() == r#"rel="next""#)
            && target.starts_with(origin))
        .then(|| target.to_owned())
    })
}

/// The SHA-256 that `sums` lists for `name`, in the format `shasum -a 256`
/// writes: `<hex>  <name>`, or `<hex> *<name>` for binary mode.
pub fn listed_sum(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.split_once(' ')?;
        let file = file.strip_prefix([' ', '*'])?;
        (file == name && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

/// Downloads a release's Mac app into `dir` and checks it against the
/// release's `SHA256SUMS`, reporting the bytes so far and the total, when
/// known, to `progress`. Returns the zip's path. Blocks: run it off the UI
/// thread.
pub fn fetch_app(
    download: &Download,
    dir: &std::path::Path,
    progress: &dyn Fn(u64, Option<u64>),
) -> Result<std::path::PathBuf, String> {
    fetch_app_with(download, dir, progress, &github_token)
}

fn fetch_app_with(
    download: &Download,
    dir: &std::path::Path,
    progress: &dyn Fn(u64, Option<u64>),
    token: Token,
) -> Result<std::path::PathBuf, String> {
    use sha2::{Digest as _, Sha256};
    use std::io::{Read as _, Write as _};

    // A redirect drops the token: ureq forwards no Authorization header by
    // default, and GitHub's redirect to the asset's storage needs none.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(TIMEOUT))
        .timeout_recv_response(Some(TIMEOUT))
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .build()
        .into();
    let get = |url: &str, what: &str| {
        let mut request = agent.get(url);
        if download.private {
            let token = token(url).ok_or_else(|| {
                format!("{what}: the release is private; sign in with `gh auth login`")
            })?;
            request = request
                .header("Accept", "application/octet-stream")
                .header("Authorization", format!("Bearer {token}"));
        }
        request.call().map_err(|error| match error {
            ureq::Error::StatusCode(code) => format!("{what} answered HTTP {code}"),
            error => format!("{what}: {error}"),
        })
    };
    let sums = get(&download.sums, "SHA256SUMS")?
        .into_body()
        .with_config()
        .limit(MAX_SUMS_BYTES)
        .read_to_string()
        .map_err(|error| format!("SHA256SUMS: {error}"))?;
    let want = listed_sum(&sums, &download.name)
        .ok_or_else(|| format!("SHA256SUMS does not list {}", download.name))?;
    let reply = get(&download.zip, &download.name)?;
    let total = reply.body().content_length();
    let mut body = reply
        .into_body()
        .into_with_config()
        .limit(MAX_APP_BYTES)
        .reader();
    let io = |error: std::io::Error| format!("{}: {error}", download.name);
    std::fs::create_dir_all(dir).map_err(io)?;
    let zip = dir.join(&download.name);
    let part = dir.join(format!("{}.part", download.name));
    let mut file = std::fs::File::create(&part).map_err(io)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 << 10];
    let mut done = 0;
    loop {
        let read = body.read(&mut buffer).map_err(io)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
        file.write_all(&buffer[..read]).map_err(io)?;
        done += read as u64;
        progress(done, total);
    }
    drop(file);
    let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if got != want {
        let _ = std::fs::remove_file(&part);
        return Err(format!("{} does not match SHA256SUMS", download.name));
    }
    std::fs::rename(&part, &zip).map_err(io)?;
    Ok(zip)
}

/// A download's progress in whole percent, when its size is known.
pub fn percent(done: u64, total: Option<u64>) -> Option<u8> {
    let total = total.filter(|&total| total > 0)?;
    Some((done.min(total) * 100 / total) as u8)
}

/// The app bundle an install replaces, and where its download waits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub bundle: std::path::PathBuf,
    pub cache: std::path::PathBuf,
}

/// Installing the update a check found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Install {
    /// The bytes so far and the total, when the server sent it.
    Downloading(u64, Option<u64>),
    /// The new app, unpacked and checked, waiting for a restart.
    Ready(std::path::PathBuf),
    Failed(String),
}

/// The update check's state, which the sidebar and the settings show.
#[derive(Clone, Debug, Default)]
pub struct Updates {
    /// `None` for a local build, which never checks.
    pub installed: Option<Build>,
    pub checking: bool,
    /// When the last check ended, and why it failed if it did.
    pub last: Option<(SystemTime, Option<String>)>,
    /// The newer release the last successful check found.
    pub available: Option<Release>,
    /// Where the app replaces itself; `None` when it does not run from its
    /// bundle, and then Update opens the release page.
    pub target: Option<Target>,
    /// The release list to read in place of [`feed_url`], for checks.
    #[doc(hidden)]
    pub feed: Option<String>,
    /// The release being installed, and how far it got.
    installing: Option<(Build, Install)>,
}

/// What the sidebar's update button shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateButton {
    /// Checks on click; the tooltip says what the last check found.
    Check {
        tooltip: String,
    },
    Checking,
    /// Updates on click.
    Update {
        tooltip: String,
        release: Release,
    },
    Downloading {
        tooltip: String,
        percent: Option<u8>,
    },
    /// Quits, replaces the app and opens it again on click.
    Restart {
        tooltip: String,
    },
}

impl Updates {
    pub fn new(installed: Option<Build>) -> Self {
        Self {
            installed,
            ..Self::default()
        }
    }

    /// Marks a check as running and returns the build to check, unless one
    /// runs already or the build checks for nothing.
    pub fn start(&mut self) -> Option<Build> {
        if self.checking {
            return None;
        }
        let build = self.installed.clone()?;
        self.checking = true;
        Some(build)
    }

    /// Records a check's result. A failure keeps the update an earlier
    /// check found. A newer release drops an install of the older one,
    /// unless it is downloading.
    pub fn finish(&mut self, result: Result<Option<Release>, String>, at: SystemTime) {
        self.checking = false;
        match result {
            Ok(available) => {
                if available != self.available
                    && !matches!(self.install(), Some(Install::Downloading(..)))
                {
                    self.installing = None;
                }
                self.available = available;
                self.last = Some((at, None));
            }
            Err(error) => self.last = Some((at, Some(error))),
        }
    }

    /// Marks the install of the available release as started and returns
    /// where to download it from; `None` when the app cannot install it
    /// (then Update opens its page) or an install is under way or done.
    pub fn start_install(&mut self) -> Option<(Release, Download)> {
        if self.target.is_none()
            || matches!(
                self.install(),
                Some(Install::Downloading(..) | Install::Ready(_))
            )
        {
            return None;
        }
        let release = self.available.clone()?;
        let download = release.download.clone()?;
        self.installing = Some((release.build.clone(), Install::Downloading(0, None)));
        Some((release, download))
    }

    /// How far the install got; it is always for [`Updates::available`],
    /// except while a download outlives a check that found a newer release.
    pub fn install(&self) -> Option<&Install> {
        self.installing.as_ref().map(|(_, install)| install)
    }

    /// The bytes downloaded so far, while downloading.
    pub fn downloaded(&mut self, done: u64, total: Option<u64>) {
        if let Some((_, install @ Install::Downloading(..))) = &mut self.installing {
            *install = Install::Downloading(done, total);
        }
    }

    /// The new app for `build`, or why it could not be downloaded or
    /// checked. A result for a release that is no longer the available one
    /// is dropped, so Restart never installs another release than it names.
    pub fn finish_install(&mut self, build: &Build, result: Result<std::path::PathBuf, String>) {
        if !self.installing.as_ref().is_some_and(|(b, _)| b == build) {
            return;
        }
        if !self.available.as_ref().is_some_and(|r| r.build == *build) {
            self.installing = None;
            return;
        }
        let install = match result {
            Ok(app) => Install::Ready(app),
            Err(error) => Install::Failed(error),
        };
        self.installing = Some((build.clone(), install));
    }

    /// The sidebar's button; none for a local build. A failed check shows
    /// as never checked, and a failed install as Update again: errors
    /// belong in the settings.
    pub fn button(&self) -> Option<UpdateButton> {
        let installed = self.installed.as_ref()?;
        let installing = self.installing.as_ref();
        Some(
            match installing.map(|(build, install)| (build.label.as_str(), install)) {
                Some((label, Install::Ready(_))) => UpdateButton::Restart {
                    tooltip: format!("Restart to update to {label}"),
                },
                Some((label, Install::Downloading(done, total))) => {
                    let percent = percent(*done, *total);
                    UpdateButton::Downloading {
                        tooltip: match percent {
                            Some(percent) => format!("Downloading {label}… {percent}%"),
                            None => format!("Downloading {label}…"),
                        },
                        percent,
                    }
                }
                _ => self.check_button(installed),
            },
        )
    }

    fn check_button(&self, installed: &Build) -> UpdateButton {
        if self.checking {
            UpdateButton::Checking
        } else if let Some(release) = &self.available {
            UpdateButton::Update {
                tooltip: format!("Update to {}", release.build.label),
                release: release.clone(),
            }
        } else if matches!(self.last, Some((_, None))) {
            UpdateButton::Check {
                tooltip: format!("Up to date · {}", installed.label),
            }
        } else {
            UpdateButton::Check {
                tooltip: "Check for updates".to_owned(),
            }
        }
    }
}

/// How long ago `then` was, in words: "just now", "5 minutes ago".
pub fn ago(then: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(then).unwrap_or_default().as_secs();
    let (n, unit) = match secs {
        0..60 => return "just now".to_owned(),
        60..3600 => (secs / 60, "minute"),
        3600..86400 => (secs / 3600, "hour"),
        _ => (secs / 86400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    use super::*;

    fn installed(id: &str) -> Build {
        Build::installed(id).unwrap_or_else(|| panic!("{id} names a channel"))
    }

    fn tag(tag: &str) -> Build {
        Build::from_tag(tag).unwrap_or_else(|| panic!("{tag} names a channel"))
    }

    fn release(tag: &str, draft: bool, prerelease: bool) -> String {
        format!(
            r#"{{"tag_name":"{tag}","draft":{draft},"prerelease":{prerelease},"html_url":"https://github.com/clast-dev/browser/releases/tag/{tag}"}}"#
        )
    }

    fn feed(releases: &[String]) -> String {
        format!("[{}]", releases.join(","))
    }

    #[test]
    fn build_ids_name_their_channel() {
        let nightly = installed("0.1.0-nightly.20261206.633078a");
        assert_eq!(nightly.channel, Channel::Nightly);
        assert_eq!(nightly.label, "0.1.0-nightly.20261206.633078a");
        let alpha = installed("0.1.0-alpha.1+633078a");
        assert_eq!(alpha.channel, Channel::Alpha);
        assert_eq!(alpha.label, "0.1.0-alpha.1");
        let release = installed("0.1.0+633078a");
        assert_eq!(release.channel, Channel::Release);
        assert_eq!(release.label, "0.1.0");
    }

    #[test]
    fn local_builds_name_no_channel() {
        for id in [
            "633078a",
            "633078a-dirty",
            // A plain cargo build: the crate version, no commit.
            "0.1.0",
            "0.1.0+",
            "0.1.0-local+633078a",
            "0.1.0-preview.633078a",
            "0.1.0-alpha+633078a",
            "0.1.0-alpha.x+633078a",
            "0.1.0-nightly.2026120.633078a",
            "0.1.0-nightly.20261206.xyz",
            "0.1+633078a",
            "0.1.0.0+633078a",
        ] {
            assert_eq!(Build::installed(id), None, "{id}");
        }
    }

    #[test]
    fn tags_name_their_channel() {
        assert_eq!(
            tag("v0.1.0-nightly.20261206.633078a"),
            installed("0.1.0-nightly.20261206.633078a")
        );
        assert_eq!(tag("v0.1.0-alpha.2"), installed("0.1.0-alpha.2+633078a"));
        assert_eq!(tag("v0.2.0"), installed("0.2.0+633078a"));
        for other in [
            "0.1.0",
            "v0.1.0-preview.633078a",
            "v0.1.0+633078a",
            "latest",
        ] {
            assert_eq!(Build::from_tag(other), None, "{other}");
        }
    }

    #[test]
    fn builds_order_within_their_channel() {
        let newer = |a: &str, b: &str| tag(a).newer_than(&tag(b));
        // Nightlies by date, whatever their commit.
        assert!(newer(
            "v0.1.0-nightly.20261207.0000000",
            "v0.1.0-nightly.20261206.fffffff"
        ));
        assert!(newer(
            "v0.1.0-nightly.20270101.633078a",
            "v0.2.0-nightly.20261231.633078a"
        ));
        assert!(!newer(
            "v0.1.0-nightly.20261206.aaaaaaa",
            "v0.1.0-nightly.20261206.bbbbbbb"
        ));
        // Alphas by version, then number.
        assert!(newer("v0.1.0-alpha.10", "v0.1.0-alpha.9"));
        assert!(newer("v0.2.0-alpha.1", "v0.1.0-alpha.9"));
        // Releases by version, numerically.
        assert!(newer("v0.10.0", "v0.9.9"));
        assert!(newer("v1.0.0", "v0.99.0"));
        assert!(!newer("v0.1.0", "v0.1.0"));
        // Never across channels.
        assert!(!newer("v9.0.0", "v0.1.0-alpha.1"));
        assert!(!newer("v0.1.0-alpha.9", "v0.1.0-nightly.20261206.633078a"));
    }

    #[test]
    fn the_newest_release_of_the_channel_wins() {
        let list = feed(&[
            release("v0.3.0", true, false),
            release("v0.2.0-alpha.3", false, true),
            release("v0.1.0-nightly.20261207.abc1234", false, true),
            release("v0.2.0-alpha.1", false, true),
            release("v0.1.2", false, false),
            release("v0.2.0", false, true),
            release("v0.1.10", false, false),
            release("v0.1.0-preview.633078a", false, true),
        ]);
        let pick = |channel| {
            newest(&list, channel, false)
                .unwrap()
                .map(|r| r.build.label)
        };
        assert_eq!(
            pick(Channel::Nightly).as_deref(),
            Some("0.1.0-nightly.20261207.abc1234")
        );
        assert_eq!(pick(Channel::Alpha).as_deref(), Some("0.2.0-alpha.3"));
        // The draft v0.3.0 and the prerelease v0.2.0 do not count.
        assert_eq!(pick(Channel::Release).as_deref(), Some("0.1.10"));
        let alpha = newest(&list, Channel::Alpha, false).unwrap().unwrap();
        assert_eq!(
            alpha.page,
            "https://github.com/clast-dev/browser/releases/tag/v0.2.0-alpha.3"
        );
        assert_eq!(newest("[]", Channel::Release, false), Ok(None));
        assert!(newest(r#"{"message":"Not Found"}"#, Channel::Release, false).is_err());
    }

    /// Serves `body` with `status` to each request.
    fn serve(status: &'static str, body: String) -> String {
        let origin = serve_paths(vec![("/releases", status, body.into_bytes())]);
        format!("{origin}/releases")
    }

    /// Serves each path's status and body, 404 for others; returns the origin.
    fn serve_paths(paths: Vec<(&'static str, &'static str, Vec<u8>)>) -> String {
        serve_private(paths, None)
    }

    /// [`serve_paths`], answering 404 to requests without `token`, when
    /// given, as GitHub does for a private repository.
    fn serve_private(
        paths: Vec<(&'static str, &'static str, Vec<u8>)>,
        token: Option<&'static str>,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line.split(' ').nth(1).unwrap_or("/").to_owned();
                let mut signed_in = token.is_none();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() <= 2 {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap_or_default();
                    signed_in |= name.eq_ignore_ascii_case("authorization")
                        && token.is_some_and(|token| value.trim() == format!("Bearer {token}"));
                }
                let (status, body) = paths
                    .iter()
                    .find(|(p, ..)| signed_in && *p == path)
                    .map_or(("404 Not Found", &[][..]), |(_, s, b)| (*s, &b[..]));
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(body);
            }
        });
        origin
    }

    #[test]
    fn a_release_offers_its_mac_app_with_checksums() {
        let assets = |names: &[&str]| {
            let assets: Vec<_> = names
                .iter()
                .map(|name| {
                    format!(
                        r#"{{"name":"{name}","url":"https://api.test/{name}","browser_download_url":"https://dl.test/{name}"}}"#
                    )
                })
                .collect();
            format!(
                r#"[{{"tag_name":"v0.1.0-alpha.2","draft":false,"prerelease":true,"html_url":"https://x.test","assets":[{}]}}]"#,
                assets.join(",")
            )
        };
        let zip = "Clast-Browser-0.1.0-alpha.2-macos-arm64.zip";
        let all = assets(&[
            "clast-browser-0.1.0-alpha.2-linux-x86_64.tar.gz",
            zip,
            "SHA256SUMS",
        ]);
        let found = |private| newest(&all, Channel::Alpha, private).unwrap().unwrap();
        assert_eq!(
            found(false).download,
            Some(Download {
                name: zip.to_owned(),
                zip: format!("https://dl.test/{zip}"),
                sums: "https://dl.test/SHA256SUMS".to_owned(),
                private: false,
            })
        );
        // A private repository's assets download through the API.
        assert_eq!(
            found(true).download,
            Some(Download {
                name: zip.to_owned(),
                zip: format!("https://api.test/{zip}"),
                sums: "https://api.test/SHA256SUMS".to_owned(),
                private: true,
            })
        );
        for partial in [&[zip][..], &["SHA256SUMS"][..], &[][..]] {
            let found = newest(&assets(partial), Channel::Alpha, false)
                .unwrap()
                .unwrap();
            assert_eq!(found.download, None, "{partial:?}");
        }
    }

    #[test]
    fn sums_list_each_file_once() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let sums = format!("{a}  app.zip\n{b} *other.tar.gz\nnot a line\n");
        assert_eq!(listed_sum(&sums, "app.zip"), Some(a));
        assert_eq!(listed_sum(&sums, "other.tar.gz"), Some("b".repeat(64)));
        assert_eq!(listed_sum(&sums, "missing.zip"), None);
        assert_eq!(listed_sum("abc  app.zip", "app.zip"), None);
    }

    #[test]
    fn a_download_must_match_its_listed_sum() {
        use sha2::{Digest as _, Sha256};

        let app = b"pretend this is a zip".to_vec();
        let sum: String = Sha256::digest(&app)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let origin = serve_paths(vec![
            ("/good.zip", "200 OK", app.clone()),
            ("/bad.zip", "200 OK", b"tampered".to_vec()),
            (
                "/SHA256SUMS",
                "200 OK",
                format!("{sum}  good.zip\n{sum}  bad.zip\n").into_bytes(),
            ),
        ]);
        let download = |name: &str| Download {
            name: name.to_owned(),
            zip: format!("{origin}/{name}"),
            sums: format!("{origin}/SHA256SUMS"),
            private: false,
        };
        let dir = tempfile::tempdir().unwrap();
        let seen = std::cell::RefCell::new(Vec::new());
        let progress = |done, total| seen.borrow_mut().push((done, total));
        let zip = fetch_app(&download("good.zip"), dir.path(), &progress).unwrap();
        assert_eq!(std::fs::read(&zip).unwrap(), app);
        let len = app.len() as u64;
        assert_eq!(seen.borrow().last(), Some(&(len, Some(len))));

        assert_eq!(
            fetch_app(&download("bad.zip"), dir.path(), &progress),
            Err("bad.zip does not match SHA256SUMS".to_owned())
        );
        assert!(!dir.path().join("bad.zip").exists());
        assert!(!dir.path().join("bad.zip.part").exists());
        assert_eq!(
            fetch_app(&download("other.zip"), dir.path(), &progress),
            Err("SHA256SUMS does not list other.zip".to_owned())
        );
        let missing = Download {
            sums: format!("{origin}/nothing"),
            ..download("good.zip")
        };
        assert_eq!(
            fetch_app(&missing, dir.path(), &progress),
            Err("SHA256SUMS answered HTTP 404".to_owned())
        );
    }

    #[test]
    fn the_button_follows_the_install() {
        let now = SystemTime::now();
        let found = Release {
            build: tag("v0.1.0-alpha.2"),
            page: "https://example.test/alpha.2".to_owned(),
            download: Some(Download {
                name: "a.zip".to_owned(),
                zip: "https://example.test/a.zip".to_owned(),
                sums: "https://example.test/SHA256SUMS".to_owned(),
                private: false,
            }),
        };
        let mut updates = Updates::new(Build::installed("0.1.0-alpha.1+633078a"));
        updates.start();
        updates.finish(Ok(Some(found.clone())), now);
        assert_eq!(updates.start_install(), None, "not from target/");

        updates.target = Some(Target {
            bundle: "/Applications/Clast Browser.app".into(),
            cache: "/tmp/updates".into(),
        });
        assert!(updates.start_install().is_some());
        assert_eq!(updates.start_install(), None, "one install at a time");
        assert_eq!(
            updates.button(),
            Some(UpdateButton::Downloading {
                tooltip: "Downloading 0.1.0-alpha.2…".to_owned(),
                percent: None
            })
        );
        updates.downloaded(42, Some(100));
        assert_eq!(
            updates.button(),
            Some(UpdateButton::Downloading {
                tooltip: "Downloading 0.1.0-alpha.2… 42%".to_owned(),
                percent: Some(42)
            })
        );
        let alpha2 = tag("v0.1.0-alpha.2");
        updates.finish_install(&alpha2, Err("offline".to_owned()));
        assert!(
            matches!(updates.button(), Some(UpdateButton::Update { .. })),
            "a failed install offers Update again"
        );
        assert!(updates.start_install().is_some(), "and tries again");
        updates.finish_install(&alpha2, Ok("/tmp/new.app".into()));
        let restart = UpdateButton::Restart {
            tooltip: "Restart to update to 0.1.0-alpha.2".to_owned(),
        };
        assert_eq!(updates.button(), Some(restart.clone()));
        assert_eq!(updates.start_install(), None);
        updates.start();
        assert_eq!(
            updates.button(),
            Some(restart.clone()),
            "while checking again"
        );
        updates.finish(Ok(Some(found.clone())), now);
        assert_eq!(updates.button(), Some(restart), "the same release keeps it");

        let newer = Release {
            build: tag("v0.1.0-alpha.3"),
            ..found.clone()
        };
        updates.finish(Ok(Some(newer.clone())), now);
        assert!(
            matches!(updates.button(), Some(UpdateButton::Update { .. })),
            "a newer release drops the older install"
        );

        // A check that finds alpha.3 while alpha.2 downloads: the button
        // keeps naming alpha.2, and its finished download is dropped rather
        // than offered as Restart to alpha.3.
        let mut updates = Updates::new(Build::installed("0.1.0-alpha.1+633078a"));
        updates.target = Some(Target {
            bundle: "/Applications/Clast Browser.app".into(),
            cache: "/tmp/updates".into(),
        });
        updates.start();
        updates.finish(Ok(Some(found)), now);
        assert!(updates.start_install().is_some());
        updates.start();
        updates.finish(Ok(Some(newer)), now);
        assert_eq!(
            updates.button(),
            Some(UpdateButton::Downloading {
                tooltip: "Downloading 0.1.0-alpha.2…".to_owned(),
                percent: None
            })
        );
        updates.finish_install(&alpha2, Ok("/tmp/alpha.2.app".into()));
        assert_eq!(updates.install(), None);
        assert_eq!(
            updates.button().map(|b| matches!(b, UpdateButton::Update { tooltip, .. } if tooltip == "Update to 0.1.0-alpha.3")),
            Some(true)
        );
        assert_eq!(percent(5, Some(0)), None);
        assert_eq!(percent(150, Some(100)), Some(100));
    }

    #[test]
    fn a_check_offers_only_a_newer_build() {
        let url = serve(
            "200 OK",
            feed(&[
                release("v0.1.0-nightly.20261207.abc1234", false, true),
                release("v0.1.0", false, false),
            ]),
        );
        let found = check(&installed("0.1.0-nightly.20261206.633078a"), &url).unwrap();
        assert_eq!(
            found.map(|r| r.build.label).as_deref(),
            Some("0.1.0-nightly.20261207.abc1234")
        );
        assert_eq!(
            check(&installed("0.1.0-nightly.20261207.abc1234"), &url),
            Ok(None)
        );
        assert_eq!(check(&installed("0.1.0+633078a"), &url), Ok(None));
        // An alpha is not offered a release, nor a nightly.
        assert_eq!(check(&installed("0.1.0-alpha.1+633078a"), &url), Ok(None));
    }

    /// Serves each of `pages` at `/releases?page=<n>`, linking to the next as
    /// GitHub does; returns the first page's URL.
    fn serve_pages(pages: Vec<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let next = origin.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let n: usize = line
                    .split(' ')
                    .nth(1)
                    .and_then(|path| path.strip_prefix("/releases?page="))
                    .and_then(|n| n.parse().ok())
                    .unwrap();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() <= 2 {
                        break;
                    }
                }
                let link = if n < pages.len() {
                    format!(
                        "link: <{next}/releases?page={}>; rel=\"next\", <{next}/releases?page={}>; rel=\"last\"\r\n",
                        n + 1,
                        pages.len()
                    )
                } else {
                    String::new()
                };
                let body = &pages[n - 1];
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\n{link}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        format!("{origin}/releases?page=1")
    }

    #[test]
    fn a_check_reads_past_pages_of_newer_nightlies() {
        // Newest first: nightlies of 240 to 101 days, then an alpha and a
        // release, more than a page behind.
        let nightlies = |days: std::ops::RangeInclusive<u32>| {
            days.rev()
                .map(|day| {
                    release(
                        &format!("v0.3.0-nightly.{}.abc1234", 20270000 + day),
                        false,
                        true,
                    )
                })
                .collect::<Vec<_>>()
        };
        let mut second = nightlies(101..=140);
        second.extend([
            release("v0.2.0-alpha.3", false, true),
            release("v0.2.0", false, false),
            release("v0.2.0-alpha.2", false, true),
        ]);
        let url = serve_pages(vec![feed(&nightlies(141..=240)), feed(&second)]);
        let found = |id| check(&installed(id), &url).map(|r| r.map(|r| r.build.label));
        assert_eq!(found("0.1.0+633078a"), Ok(Some("0.2.0".to_owned())));
        assert_eq!(
            found("0.2.0-alpha.1+633078a"),
            Ok(Some("0.2.0-alpha.3".to_owned()))
        );
        assert_eq!(
            found("0.3.0-nightly.20270100.633078a"),
            Ok(Some("0.3.0-nightly.20270240.abc1234".to_owned()))
        );
        assert_eq!(found("0.2.0+633078a"), Ok(None));

        // The last page ends the search.
        let url = serve_pages(vec![
            feed(&nightlies(141..=240)),
            feed(&nightlies(101..=140)),
        ]);
        assert_eq!(check(&installed("0.1.0+633078a"), &url), Ok(None));
    }

    #[test]
    fn only_a_next_page_on_the_same_origin_is_read() {
        let origin = "https://api.github.com/";
        let link = r#"<https://api.github.com/repositories/1/releases?page=2>; rel="next", <https://api.github.com/repositories/1/releases?page=9>; rel="last""#;
        assert_eq!(
            next_page(link, origin).as_deref(),
            Some("https://api.github.com/repositories/1/releases?page=2")
        );
        assert_eq!(
            next_page(r#"<https://api.github.com/x?page=1>; rel="prev""#, origin),
            None
        );
        assert_eq!(
            next_page(r#"<https://api.github.com.example/x>; rel="next""#, origin),
            None
        );
    }

    #[test]
    fn a_missing_feed_fails_the_check() {
        // Not GitHub's API, so no token is looked up or sent.
        let url = serve("404 Not Found", r#"{"message":"Not Found"}"#.to_owned());
        assert_eq!(
            check(&installed("0.1.0+633078a"), &url),
            Err("the release list answered HTTP 404".to_owned())
        );
        assert_eq!(github_token(&url), None);
    }

    #[test]
    fn a_private_repository_updates_with_a_token() {
        use sha2::{Digest as _, Sha256};

        let label = "0.1.0-nightly.20261211.abc1234";
        let zip = mac_asset(label);
        let app = b"pretend this is a private zip".to_vec();
        let sum: String = Sha256::digest(&app)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let assets = serve_private(
            vec![
                ("/assets/1", "200 OK", app.clone()),
                (
                    "/assets/2",
                    "200 OK",
                    format!("{sum}  {zip}\n").into_bytes(),
                ),
            ],
            Some("t0k"),
        );
        let list = format!(
            r#"[{{"tag_name":"v{label}","draft":false,"prerelease":true,"html_url":"https://x.test","assets":[{{"name":"{zip}","url":"{assets}/assets/1","browser_download_url":"https://x.test/{zip}"}},{{"name":"SHA256SUMS","url":"{assets}/assets/2","browser_download_url":"https://x.test/SHA256SUMS"}}]}}]"#
        );
        let origin = serve_private(
            vec![("/releases", "200 OK", list.into_bytes())],
            Some("t0k"),
        );
        let url = format!("{origin}/releases");
        let old = installed("0.1.0-nightly.20261210.09de9b9");
        let signed_out = |_: &str| None;
        let signed_in = |_: &str| Some("t0k".to_owned());

        assert_eq!(
            check_with(&old, &url, &signed_out),
            Err("the release list answered HTTP 404".to_owned())
        );
        let download = check_with(&old, &url, &signed_in)
            .unwrap()
            .and_then(|release| release.download)
            .unwrap();
        assert!(download.private);
        assert_eq!(download.zip, format!("{assets}/assets/1"));

        let dir = tempfile::tempdir().unwrap();
        let fetched = fetch_app_with(&download, dir.path(), &|_, _| {}, &signed_in).unwrap();
        assert_eq!(std::fs::read(fetched).unwrap(), app);
        assert_eq!(
            fetch_app_with(&download, dir.path(), &|_, _| {}, &signed_out),
            Err("SHA256SUMS: the release is private; sign in with `gh auth login`".to_owned())
        );
    }

    #[test]
    fn the_button_follows_the_check() {
        let now = SystemTime::now();
        let mut updates = Updates::new(Build::installed("0.1.0-alpha.1+633078a"));
        let check = || UpdateButton::Check {
            tooltip: "Check for updates".to_owned(),
        };
        assert_eq!(updates.button(), Some(check()));
        assert!(updates.start().is_some());
        assert_eq!(updates.start(), None, "one check at a time");
        assert_eq!(updates.button(), Some(UpdateButton::Checking));
        updates.finish(Ok(None), now);
        assert_eq!(
            updates.button(),
            Some(UpdateButton::Check {
                tooltip: "Up to date · 0.1.0-alpha.1".to_owned()
            })
        );
        updates.start();
        updates.finish(Err("offline".to_owned()), now);
        assert_eq!(
            updates.button(),
            Some(check()),
            "errors stay out of the sidebar"
        );
        let found = Release {
            build: tag("v0.1.0-alpha.2"),
            page: "https://example.test/alpha.2".to_owned(),
            download: None,
        };
        updates.start();
        updates.finish(Ok(Some(found.clone())), now);
        let update = UpdateButton::Update {
            tooltip: "Update to 0.1.0-alpha.2".to_owned(),
            release: found,
        };
        assert_eq!(updates.button(), Some(update.clone()));
        updates.start();
        updates.finish(Err("offline".to_owned()), now);
        assert_eq!(updates.button(), Some(update), "a failure keeps the update");

        let mut local = Updates::new(Build::installed("633078a"));
        assert_eq!(local.button(), None);
        assert_eq!(local.start(), None, "a local build never checks");
    }

    #[test]
    fn ago_reads_as_words() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let ago = |secs| ago(now - Duration::from_secs(secs), now);
        assert_eq!(ago(5), "just now");
        assert_eq!(ago(60), "1 minute ago");
        assert_eq!(ago(59 * 60), "59 minutes ago");
        assert_eq!(ago(2 * 3600), "2 hours ago");
        assert_eq!(ago(3 * 86400), "3 days ago");
        assert_eq!(super::ago(now + Duration::from_secs(9), now), "just now");
    }
}
