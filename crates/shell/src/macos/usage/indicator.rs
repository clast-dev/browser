//! Only the local app and service are sampled continuously. Engine reads
//! depend on open panels, so mixing them into the trend would invent spikes.
use std::collections::VecDeque;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Instant;

use super::{POLL_EVERY, Reading};

pub(super) static RAM: LazyLock<Option<u64>> = LazyLock::new(|| {
    let mut bytes = 0_u64;
    let mut len = size_of_val(&bytes);
    // SAFETY: hw.memsize returns a uint64_t. Both output pointers are valid
    // for the call and the null input requests a read only.
    let result = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0 && len == size_of_val(&bytes) && bytes > 0).then_some(bytes)
});

impl Reading {
    pub(super) fn memory_share(&self, ram: Option<u64>) -> Option<f64> {
        Some(100. * self.total().memory? as f64 / ram.filter(|n| *n > 0)? as f64)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(super) enum Mode {
    #[default]
    Cpu,
    Memory,
    Both,
}

impl Mode {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Memory => "Memory",
            Self::Both => "Both",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(super) struct Options {
    pub mode: Mode,
    pub history: bool,
}

impl Options {
    pub fn load(dir: &Path) -> Self {
        let Ok(value) = std::fs::read_to_string(dir.join("usage-indicator")) else {
            return Self::default();
        };
        let Some((name, enabled)) = value.trim().split_once(' ') else {
            return Self::default();
        };
        let mode = match name {
            "CPU" => Mode::Cpu,
            "Memory" => Mode::Memory,
            "Both" => Mode::Both,
            _ => return Self::default(),
        };
        Self {
            mode,
            history: enabled == "true",
        }
    }

    pub fn save(self, dir: &Path) -> std::io::Result<()> {
        std::fs::write(
            dir.join("usage-indicator"),
            format!("{} {}\n", self.mode.name(), self.history),
        )
    }
}

const SLOTS: usize = 12;
type Shares = [Option<f64>; 2];

#[derive(Default)]
pub(super) struct Trend(VecDeque<(Instant, Shares)>);

impl Trend {
    pub(super) fn record(&mut self, reading: &Reading) {
        let at = reading.at;
        if let Some((last, _)) = self.0.back()
            && at.duration_since(*last) < POLL_EVERY / 2
        {
            self.0.pop_back();
        }
        self.0
            .push_back((at, [reading.capacity(), reading.memory_share(*RAM)]));
        if self.0.len() > SLOTS {
            self.0.pop_front();
        }
    }

    pub fn slots(&self, now: Instant) -> [Shares; SLOTS] {
        let mut slots = [[None; 2]; SLOTS];
        let Some(&(latest, _)) = self.0.back() else {
            return slots;
        };
        // Anchor intervals to the last poll so a redraw between ticks
        // cannot move two adjacent readings apart.
        let elapsed = now.duration_since(latest).as_secs() / POLL_EVERY.as_secs();
        for &(at, shares) in &self.0 {
            let offset =
                (latest.duration_since(at) + POLL_EVERY / 2).as_secs() / POLL_EVERY.as_secs();
            let age = elapsed + offset;
            if age < SLOTS as u64 && now.duration_since(at) < POLL_EVERY * SLOTS as u32 {
                slots[SLOTS - 1 - age as usize] = shares;
            }
        }
        slots
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_preserves_missing_ticks_and_expires_both_series_together() {
        let now = Instant::now();
        let mut trend = Trend::default();
        trend.0.push_back((now - POLL_EVERY * 2, [Some(95.), None]));
        trend.0.push_back((now, [Some(1.), Some(90.)]));
        assert_eq!(
            &trend.slots(now)[9..],
            &[[Some(95.), None], [None, None], [Some(1.), Some(90.)]]
        );
        assert_eq!(trend.slots(now + POLL_EVERY * 12), [[None; 2]; SLOTS]);
    }

    #[test]
    fn polling_jitter_does_not_invent_a_missing_sample() {
        let now = Instant::now();
        let mut trend = Trend::default();
        for ms in [10100, 4900] {
            trend
                .0
                .push_back((now - std::time::Duration::from_millis(ms), [Some(1.); 2]));
        }
        assert_eq!(&trend.slots(now)[10..], &[[Some(1.); 2]; 2]);
    }

    #[test]
    fn options_survive_restart_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [Mode::Cpu, Mode::Memory, Mode::Both] {
            let options = Options {
                mode,
                history: true,
            };
            options.save(dir.path()).unwrap();
            assert_eq!(Options::load(dir.path()), options);
        }
        Options::default().save(dir.path()).unwrap();
        assert_eq!(Options::load(dir.path()), Options::default());
    }
}
