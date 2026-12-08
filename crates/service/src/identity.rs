//! Who a session is to the person (#907): a color, a glyph, a silhouette
//! and an avatar seed the service assigns, and what its agent reported
//! about itself next to what the service could check of that.

use std::time::Duration;

use clast_browser_protocol::{
    AgentContext, AgentInfo, AgentMark, PeerProcess, PidCheck, SESSION_COLORS, SILHOUETTES,
    SessionIdentity,
};
use sha2::{Digest, Sha256};
use tokio::time::Instant;

/// The avatar recipe [`SessionIdentity::avatar_seed`] is for.
pub(crate) const RECIPE: u32 = 1;

/// How long an ended session's color stays reserved for its session key.
pub(crate) const KEEP_COLOR: Duration = Duration::from_secs(120);

/// The colors of sessions that ended lately, by session key digest.
#[derive(Default)]
pub(crate) struct Recent(Vec<([u8; 32], u8, Instant)>);

impl Recent {
    pub(crate) fn freed(&mut self, key: [u8; 32], color: u8) {
        self.prune();
        self.0.retain(|(k, ..)| *k != key);
        self.0.push((key, color, Instant::now()));
    }

    fn prune(&mut self) {
        self.0.retain(|(.., at)| at.elapsed() < KEEP_COLOR);
    }

    fn of(&self, key: &[u8; 32]) -> Option<u8> {
        self.0
            .iter()
            .find(|(k, _, at)| k == key && at.elapsed() < KEEP_COLOR)
            .map(|(_, c, _)| *c)
    }

    fn reserved(&self, color: u8) -> bool {
        self.0
            .iter()
            .any(|(_, c, at)| *c == color && at.elapsed() < KEEP_COLOR)
    }
}

/// A new session's identity, given the live sessions' ones. A session key
/// digest picks the seed and gets back a color it held lately, if free.
pub(crate) fn assign(
    live: &[SessionIdentity],
    key: Option<&[u8; 32]>,
    source: Option<&str>,
    recent: &mut Recent,
) -> SessionIdentity {
    recent.prune();
    let color = color(live, key.and_then(|k| recent.of(k)), recent);
    let glyph = glyph(live.iter().map(|i| i.glyph.as_str()), source);
    let silhouette = silhouette(live, color);
    let avatar_seed = match key {
        Some(key) => {
            let mut h = Sha256::new();
            h.update(b"clast-browser avatar seed v1\0");
            h.update(key);
            hex(&h.finalize()[..16])
        }
        None => {
            let mut bytes = [0u8; 16];
            getrandom::fill(&mut bytes).expect("the OS has randomness");
            hex(&bytes)
        }
    };
    SessionIdentity {
        color,
        glyph,
        silhouette,
        avatar_seed,
        recipe: RECIPE,
    }
}

/// The least used color, `preferred` when it is free. Ties go to a color no
/// ended session holds for its key, then to the lowest.
fn color(live: &[SessionIdentity], preferred: Option<u8>, recent: &Recent) -> u8 {
    let used = |c: u8| live.iter().filter(|i| i.color == c).count();
    if let Some(c) = preferred
        && used(c) == 0
    {
        return c;
    }
    (0..SESSION_COLORS.len() as u8)
        .min_by_key(|&c| (used(c), recent.reserved(c), c))
        .unwrap_or(0)
}

fn silhouette(live: &[SessionIdentity], color: u8) -> u8 {
    let taken: Vec<u8> = live
        .iter()
        .filter(|i| i.color == color)
        .map(|i| i.silhouette)
        .collect();
    (0..SILHOUETTES)
        .find(|s| !taken.contains(s))
        .unwrap_or(taken.len() as u8 % SILHOUETTES)
}

/// Two characters from `source` (a label or a worktree's name), unique
/// among `taken`: the initials of its first two words, or its first two
/// letters. A clash keeps the first and adds a digit (`BD`, `B2`).
pub(crate) fn glyph<'a>(
    taken: impl Iterator<Item = &'a str> + Clone,
    source: Option<&str>,
) -> String {
    let free = |g: &str| !taken.clone().any(|t| t == g);
    let base = base_glyph(source.unwrap_or(""));
    if free(&base) {
        return base;
    }
    let first = base.chars().next().unwrap_or('A');
    let firsts = std::iter::once(first).chain('A'..='Z');
    for f in firsts {
        for d in '2'..='9' {
            let g = format!("{f}{d}");
            if free(&g) {
                return g;
            }
        }
    }
    base
}

fn base_glyph(source: &str) -> String {
    let words: Vec<&str> = source
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let chars: Vec<char> = match words.as_slice() {
        [] => vec!['A', 'G'],
        [one] => one.chars().take(2).collect(),
        [a, b, ..] => vec![
            a.chars().next().unwrap_or('A'),
            b.chars().next().unwrap_or('G'),
        ],
    };
    let mut g: String = chars.iter().map(char::to_ascii_uppercase).collect();
    if g.len() < 2 {
        g.push('G');
    }
    g
}

/// A joined agent's mark, given those of the workspace's other grants: the
/// least used color, and a glyph from its `name` that no other has. The
/// sidebar shows sessions too, and those take the lowest free color: agents
/// start from the other end, with grey last, so few of either share one.
pub(crate) fn mark<'a>(live: impl Iterator<Item = &'a AgentMark> + Clone, name: &str) -> AgentMark {
    let used = |c: u8| live.clone().filter(|m| m.color == c).count();
    let grey = SESSION_COLORS.len() as u8 - 1;
    AgentMark {
        color: (0..grey)
            .rev()
            .chain([grey])
            .min_by_key(|&c| used(c))
            .unwrap_or(grey),
        glyph: glyph(live.clone().map(|m| m.glyph.as_str()), Some(name)),
    }
}

/// What names a session's glyph: its label, else its worktree's name.
pub(crate) fn glyph_source(context: &AgentContext) -> Option<String> {
    let label = context
        .label
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty());
    let worktree = context
        .worktree
        .as_deref()
        .and_then(|w| std::path::Path::new(w).file_name().and_then(|n| n.to_str()));
    label.or(worktree).map(str::to_owned)
}

/// An agent's report checked against its connection's peer.
pub(crate) fn check(reported: AgentContext, peer: PeerProcess) -> AgentInfo {
    let pid = match (reported.pid, peer.pid) {
        (Some(r), Some(p)) if r == p => PidCheck::Verified,
        (Some(_), Some(_)) => PidCheck::Mismatched,
        _ => PidCheck::Unknown,
    };
    AgentInfo {
        reported,
        pid,
        peer,
    }
}

/// The peer process of a Unix socket connection, as far as this OS tells.
pub(crate) fn peer(stream: &tokio::net::UnixStream) -> PeerProcess {
    let pid = stream
        .peer_cred()
        .ok()
        .and_then(|c| c.pid())
        .and_then(|p| u32::try_from(p).ok());
    let (parent_pid, cwd) = pid.map_or((None, None), process);
    PeerProcess {
        pid,
        parent_pid,
        cwd,
    }
}

#[cfg(target_os = "linux")]
fn process(pid: u32) -> (Option<u32>, Option<String>) {
    // The command name in field 2 may hold spaces and parentheses; the
    // parent pid is the second field after its closing one.
    let parent = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let rest = &stat[stat.rfind(')')? + 1..];
            rest.split_whitespace().nth(1)?.parse().ok()
        });
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok());
    (parent, cwd)
}

#[cfg(target_os = "macos")]
fn process(pid: u32) -> (Option<u32>, Option<String>) {
    use std::mem::{size_of, zeroed};
    let pid = pid as libc::c_int;
    // SAFETY: proc_pidinfo writes at most the given size into the buffer.
    let parent = unsafe {
        let mut info: libc::proc_bsdinfo = zeroed();
        let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let n = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size);
        (n == size).then_some(info.pbi_ppid)
    };
    // SAFETY: as above; the path is NUL-terminated within its array.
    let cwd = unsafe {
        let mut info: libc::proc_vnodepathinfo = zeroed();
        let size = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&raw mut info).cast(),
            size,
        );
        (n == size).then(|| {
            std::ffi::CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast())
                .to_string_lossy()
                .into_owned()
        })
    };
    (parent, cwd)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process(_pid: u32) -> (Option<u32>, Option<String>) {
    (None, None)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::{Recent, assign, base_glyph, glyph, mark};

    #[test]
    fn glyphs_come_from_words_and_clash_into_digits() {
        assert_eq!(base_glyph("board-drag"), "BD");
        assert_eq!(base_glyph("clast"), "CL");
        assert_eq!(base_glyph(""), "AG");
        assert_eq!(base_glyph("x"), "XG");
        assert_eq!(glyph(["BD"].into_iter(), Some("board-drag")), "B2");
        assert_eq!(glyph(["BD", "B2"].into_iter(), Some("big-deal")), "B3");
    }

    #[test]
    fn agents_with_one_name_differ_and_leave_the_first_sessions_their_colors() {
        let mut marks = Vec::new();
        for _ in 0..9 {
            marks.push(mark(marks.iter(), "Claude Code"));
        }
        let colors: Vec<_> = marks.iter().map(|m| m.color).collect();
        assert_eq!(colors, [6, 5, 4, 3, 2, 1, 0, 7, 6]);
        let glyphs: std::collections::HashSet<_> = marks.iter().map(|m| &m.glyph).collect();
        assert_eq!(glyphs.len(), 9);
    }

    #[test]
    fn nine_sessions_reuse_a_color_but_never_a_glyph_or_silhouette_of_it() {
        let mut live = Vec::new();
        let mut recent = Recent::default();
        for _ in 0..9 {
            live.push(assign(&live, None, Some("same"), &mut recent));
        }
        let colors: std::collections::HashSet<_> = live[..8].iter().map(|i| i.color).collect();
        assert_eq!(colors.len(), 8);
        let glyphs: std::collections::HashSet<_> = live.iter().map(|i| &i.glyph).collect();
        assert_eq!(glyphs.len(), 9);
        let ninth = &live[8];
        let twin = live[..8].iter().find(|i| i.color == ninth.color).unwrap();
        assert_ne!(twin.silhouette, ninth.silhouette);
    }

    #[test]
    fn a_key_keeps_its_seed_and_gets_its_freed_color_back() {
        let mut recent = Recent::default();
        let key = [7u8; 32];
        let first = assign(&[], Some(&key), None, &mut recent);
        let other = assign(&[], None, None, &mut recent);
        assert_eq!(first.color, other.color, "both take the lowest free color");
        let held = assign(std::slice::from_ref(&other), None, None, &mut recent);
        recent.freed(key, held.color);
        // An unkeyed session avoids the reserved color while others are free.
        let stranger = assign(std::slice::from_ref(&other), None, None, &mut recent);
        assert_ne!(stranger.color, held.color);
        let back = assign(&[other, stranger], Some(&key), None, &mut recent);
        assert_eq!(back.color, held.color);
        assert_eq!(back.avatar_seed, first.avatar_seed);
    }
}
