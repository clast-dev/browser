//! Whether a newer build of the installed channel is out: the channel and
//! version [`BUILD_ID`](clast_browser_sdk::BUILD_ID) names, the newest
//! release of that channel on GitHub, and what the sidebar's update button
//! shows for it. A nightly is offered nightlies, an alpha alphas, and a
//! release only releases; a local build names no channel and never checks.

use std::time::{Duration, SystemTime};

use serde_json::Value;

/// The repository's releases, newest first. One page holds every channel:
/// only one nightly exists at a time (`docs/releases.md`).
pub const FEED: &str = "https://api.github.com/repos/clast-dev/browser/releases?per_page=100";
/// Points the check at another feed of the same shape, for tests.
pub const FEED_ENV: &str = "CLAST_BROWSER_UPDATE_FEED";
/// How often a running window checks again.
pub const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_FEED_BYTES: u64 = 4 << 20;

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
}

/// The newest published release of `channel` in a GitHub releases list.
/// Drafts never count, nor, for the release channel, a prerelease.
pub fn newest(feed: &str, channel: Channel) -> Result<Option<Release>, String> {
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
            (build.channel == channel).then_some(Release { build, page })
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
/// build's channel when it is newer. Blocks: run it off the UI thread.
pub fn check(installed: &Build, url: &str) -> Result<Option<Release>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .build()
        .into();
    let reply = agent
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|error| match error {
            ureq::Error::StatusCode(code) => format!("the release list answered HTTP {code}"),
            error => error.to_string(),
        })?;
    let feed = reply
        .into_body()
        .with_config()
        .limit(MAX_FEED_BYTES)
        .read_to_string()
        .map_err(|error| error.to_string())?;
    Ok(newest(&feed, installed.channel)?.filter(|release| release.build.newer_than(installed)))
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
    /// check found.
    pub fn finish(&mut self, result: Result<Option<Release>, String>, at: SystemTime) {
        self.checking = false;
        match result {
            Ok(available) => {
                self.available = available;
                self.last = Some((at, None));
            }
            Err(error) => self.last = Some((at, Some(error))),
        }
    }

    /// The sidebar's button; none for a local build. A failed check shows
    /// as never checked: errors belong in the settings.
    pub fn button(&self) -> Option<UpdateButton> {
        let installed = self.installed.as_ref()?;
        Some(if self.checking {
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
        })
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
        let pick = |channel| newest(&list, channel).unwrap().map(|r| r.build.label);
        assert_eq!(
            pick(Channel::Nightly).as_deref(),
            Some("0.1.0-nightly.20261207.abc1234")
        );
        assert_eq!(pick(Channel::Alpha).as_deref(), Some("0.2.0-alpha.3"));
        // The draft v0.3.0 and the prerelease v0.2.0 do not count.
        assert_eq!(pick(Channel::Release).as_deref(), Some("0.1.10"));
        let alpha = newest(&list, Channel::Alpha).unwrap().unwrap();
        assert_eq!(
            alpha.page,
            "https://github.com/clast-dev/browser/releases/tag/v0.2.0-alpha.3"
        );
        assert_eq!(newest("[]", Channel::Release), Ok(None));
        assert!(newest(r#"{"message":"Not Found"}"#, Channel::Release).is_err());
    }

    /// Serves `body` with `status` to each request until dropped.
    fn serve(status: &'static str, body: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/releases", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        url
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

    #[test]
    fn a_private_or_missing_feed_fails_the_check() {
        let url = serve("404 Not Found", r#"{"message":"Not Found"}"#.to_owned());
        assert_eq!(
            check(&installed("0.1.0+633078a"), &url),
            Err("the release list answered HTTP 404".to_owned())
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
