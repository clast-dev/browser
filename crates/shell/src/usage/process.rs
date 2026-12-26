//! What one process has used so far, and the memory the machine has. The
//! only part of the usage screen that differs per system.

use std::sync::LazyLock;

/// The machine's memory in bytes.
pub(crate) static RAM: LazyLock<Option<u64>> =
    LazyLock::new(|| system::physical_memory().filter(|bytes| *bytes > 0));

#[derive(Clone, Copy)]
pub(super) struct Sample {
    /// When the process started, which tells it from a later one with its pid.
    pub start: u64,
    /// CPU time so far and the time now, in one unit.
    pub cpu: u64,
    pub wall: u64,
    pub memory: Option<u64>,
}

impl Sample {
    pub fn read(pid: u32) -> Option<Self> {
        system::sample(pid)
    }
}

#[cfg(not(target_os = "macos"))]
fn nanoseconds() -> u64 {
    static START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);
    START.elapsed().as_nanos() as u64
}

#[cfg(target_os = "macos")]
mod system {
    use super::Sample;

    pub fn sample(pid: u32) -> Option<Sample> {
        let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
        // SAFETY: the output buffer matches the selected Darwin flavor.
        let read = unsafe {
            libc::proc_pid_rusage(pid as i32, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast())
        };
        if read != 0 {
            return None;
        }
        // SAFETY: the kernel filled the buffer on success.
        let info = unsafe { info.assume_init() };
        // SAFETY: this clock takes no arguments and uses the same Mach ticks as rusage.
        #[allow(
            deprecated,
            reason = "use libc's Darwin clock alongside proc_pid_rusage"
        )]
        let wall = unsafe { libc::mach_absolute_time() };
        Some(Sample {
            start: info.ri_proc_start_abstime,
            cpu: info.ri_user_time + info.ri_system_time,
            wall,
            memory: Some(info.ri_phys_footprint),
        })
    }

    pub fn physical_memory() -> Option<u64> {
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
        (result == 0 && len == size_of_val(&bytes)).then_some(bytes)
    }
}

#[cfg(target_os = "linux")]
mod system {
    use std::fs::read_to_string;

    use super::Sample;

    pub fn sample(pid: u32) -> Option<Sample> {
        // The name in parentheses may hold spaces and parentheses itself. The
        // start is field 22 and the name field 2.
        let stat = read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let start = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?;
        Some(Sample {
            start: start.parse().ok()?,
            cpu: cpu(pid)?,
            wall: super::nanoseconds(),
            memory: memory(pid),
        })
    }

    /// In nanoseconds; `stat` counts in hundredths of a second.
    fn cpu(pid: u32) -> Option<u64> {
        let pid = libc::pid_t::try_from(pid).ok()?;
        let mut clock = 0;
        // SAFETY: a valid out-pointer.
        if unsafe { libc::clock_getcpuclockid(pid, &mut clock) } != 0 {
            return None;
        }
        let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
        // SAFETY: a valid out-pointer.
        if unsafe { libc::clock_gettime(clock, time.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: the call above succeeded.
        let time = unsafe { time.assume_init() };
        Some(time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64)
    }

    /// As the service counts its own: shared pages count in part.
    fn memory(pid: u32) -> Option<u64> {
        let rollup = read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
        Some(bytes(&rollup, "Pss:")? + bytes(&rollup, "SwapPss:").unwrap_or(0))
    }

    pub fn physical_memory() -> Option<u64> {
        bytes(&read_to_string("/proc/meminfo").ok()?, "MemTotal:")
    }

    /// The figure after `key` in a file that counts in kB.
    fn bytes(text: &str, key: &str) -> Option<u64> {
        let line = text.lines().find_map(|line| line.strip_prefix(key))?;
        let kilobytes: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
        Some(kilobytes * 1024)
    }

    #[cfg(test)]
    #[test]
    fn reads_the_line_of_the_key_only() {
        let text = "Rss:  100 kB\nPss:   40 kB\nPss_Anon:  10 kB\nSwapPss:   2 kB\n";
        assert_eq!(bytes(text, "Pss:"), Some(40 * 1024));
        assert_eq!(bytes(text, "SwapPss:"), Some(2 * 1024));
        assert_eq!(bytes(text, "Swap:"), None);
    }
}

#[cfg(windows)]
mod system {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::Sample;

    pub fn sample(pid: u32) -> Option<Sample> {
        let none = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut start, mut end, mut kernel, mut user) = (none, none, none, none);
        let mut memory = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        // SAFETY: no pointers.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return None;
        }
        // SAFETY: the handle opened above, closed once, valid out-pointers,
        // and the size of the larger struct the call may fill.
        let (timed, sized) = unsafe {
            let timed = GetProcessTimes(process, &mut start, &mut end, &mut kernel, &mut user);
            let counters = (&raw mut memory).cast::<PROCESS_MEMORY_COUNTERS>();
            let sized = K32GetProcessMemoryInfo(process, counters, memory.cb);
            CloseHandle(process);
            (timed != 0, sized != 0)
        };
        // In steps of 100 nanoseconds.
        let steps =
            |time: FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
        timed.then(|| Sample {
            start: steps(start),
            cpu: (steps(kernel) + steps(user)) * 100,
            wall: super::nanoseconds(),
            memory: sized.then_some(memory.PrivateUsage as u64),
        })
    }

    pub fn physical_memory() -> Option<u64> {
        let mut status = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: the struct says its own size.
        let read = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
        read.then_some(status.ullTotalPhys)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn a_busy_process_uses_cpu_time_and_a_part_of_the_memory() {
        let pid = std::process::id();
        let before = Sample::read(pid).unwrap();
        let since = Instant::now();
        while since.elapsed() < Duration::from_millis(200) {
            std::hint::black_box(0);
        }
        let after = Sample::read(pid).unwrap();
        assert_eq!(after.start, before.start);
        // Other tests of this process may run beside it, on every core.
        let cores = std::thread::available_parallelism().unwrap().get() as f64;
        let used = (after.cpu - before.cpu) as f64 / (after.wall - before.wall) as f64;
        assert!(used > 0.1 && used < cores * 1.2, "{used} of one core");
        let (memory, all) = (after.memory.unwrap(), RAM.unwrap());
        assert!(memory > 1 << 20 && memory < all, "{memory} of {all}");
    }

    #[test]
    fn no_process_has_no_sample() {
        assert!(Sample::read(u32::MAX).is_none());
    }
}
