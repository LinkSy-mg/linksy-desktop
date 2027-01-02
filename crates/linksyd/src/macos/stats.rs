//! This Mac's gauges for a phone's deck: what `stats.rs` is on Linux, from the kernel's counters
//! instead of /proc and /sys, and `pmset` for the battery. Apple lets only root read the
//! processor's temperature, so that gauge is left out.

use std::collections::HashSet;
use std::ffi::CString;
use std::time::Instant;

use linksy_core::DeckState;

/// What the last sample read: CPU time and network bytes are counters, and a gauge is the
/// difference between two samples.
#[derive(Default)]
pub struct Sampler {
    cpu: Option<(u64, u64)>,
    net: Option<(Instant, u64, u64)>,
}

impl Sampler {
    /// The gauges in `wanted` (metric names) that this Mac has, as `stat.<metric>`.
    pub fn sample(&mut self, wanted: &HashSet<String>) -> Vec<DeckState> {
        let mut out = Vec::new();
        let mut put = |metric: &str, value: Option<f64>, text: String| {
            out.push(DeckState { id: format!("stat.{metric}"), on: None, value: value.map(|v| v.clamp(0.0, 1.0)), text: Some(text) });
        };
        let has = |m: &str| wanted.contains(m);
        let part = |used: u64, total: u64| (Some(used as f64 / total as f64), format!("{} / {}", gigabytes(used), gigabytes(total)));
        if has("cpu") {
            let now = cpu();
            if let (Some((busy, total)), Some((busy0, total0))) = (now, self.cpu)
                && total > total0
            {
                let used = busy.saturating_sub(busy0) as f64 / (total - total0) as f64;
                put("cpu", Some(used), format!("{}%", (used * 100.0).round()));
            }
            self.cpu = now.or(self.cpu);
        }
        if (has("ram") || has("swap"))
            && let Some([used, total, swap_used, swap_total]) = memory()
        {
            if has("ram") {
                let (value, text) = part(used, total);
                put("ram", value, text);
            }
            if has("swap") && swap_total > 0 {
                let (value, text) = part(swap_used, swap_total);
                put("swap", value, text);
            }
        }
        if has("disk")
            && let Some((used, total)) = disk()
        {
            let (value, text) = part(used, total);
            put("disk", value, text);
        }
        if has("battery")
            && let Some((level, charging)) = battery()
        {
            put("battery", Some(level), format!("{}%{}", (level * 100.0).round(), if charging { " ⚡" } else { "" }));
        }
        if has("net_down") || has("net_up") {
            let now = network();
            if let (Some((rx, tx)), Some((at, rx0, tx0))) = (now, self.net) {
                let secs = at.elapsed().as_secs_f64();
                for (metric, bytes) in [("net_down", rx.saturating_sub(rx0)), ("net_up", tx.saturating_sub(tx0))] {
                    if secs > 0.0 && has(metric) {
                        put(metric, None, speed(bytes as f64 / secs));
                    }
                }
            }
            if let Some((rx, tx)) = now {
                self.net = Some((Instant::now(), rx, tx));
            }
        }
        if has("uptime")
            && let Some(secs) = uptime()
        {
            put("uptime", None, duration(secs));
        }
        out
    }
}

fn gigabytes(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / f64::from(1 << 30))
}

fn speed(bytes_per_second: f64) -> String {
    if bytes_per_second >= 1e6 { format!("{:.1} MB/s", bytes_per_second / 1e6) } else { format!("{:.0} KB/s", bytes_per_second / 1e3) }
}

fn duration(secs: u64) -> String {
    match (secs / 86_400, secs / 3600 % 24, secs / 60 % 60) {
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

/// Used and total bytes of the startup disk. Of its data volume: the system's own is small and
/// read-only.
fn disk() -> Option<(u64, u64)> {
    let mut s = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: a C string, and `s` is read only when statfs filled it
    let s = unsafe {
        if libc::statfs(c"/System/Volumes/Data".as_ptr(), s.as_mut_ptr()) != 0 {
            return None;
        }
        s.assume_init()
    };
    let total = s.f_blocks * u64::from(s.f_bsize);
    (total > 0).then(|| (total.saturating_sub(s.f_bavail * u64::from(s.f_bsize)), total))
}

/// Time the processors spent working, and in all, since the Mac started.
fn cpu() -> Option<(u64, u64)> {
    let mut info = std::mem::MaybeUninit::<libc::host_cpu_load_info>::zeroed();
    let mut count = (size_of::<libc::host_cpu_load_info>() / size_of::<libc::integer_t>()) as libc::mach_msg_type_number_t;
    // SAFETY: `count` is the room in `info`, in integers
    #[allow(deprecated)]
    let status = unsafe { libc::host_statistics64(libc::mach_host_self(), libc::HOST_CPU_LOAD_INFO, info.as_mut_ptr().cast(), &mut count) };
    if status != libc::KERN_SUCCESS {
        return None;
    }
    // SAFETY: filled by the call above, and valid as zeroes
    let ticks = unsafe { info.assume_init() }.cpu_ticks.map(u64::from);
    let total = ticks.iter().sum();
    Some((total - ticks[libc::CPU_STATE_IDLE as usize], total))
}

/// Bytes of memory used and in all, and the same of swap. Used as Activity Monitor counts it: by
/// apps, wired down and compressed.
fn memory() -> Option<[u64; 4]> {
    let total = sysctl::<u64>("hw.memsize")?;
    let mut info = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = (size_of::<libc::vm_statistics64>() / size_of::<libc::integer_t>()) as libc::mach_msg_type_number_t;
    // SAFETY: `count` is the room in `info`, in integers
    #[allow(deprecated)]
    let status = unsafe { libc::host_statistics64(libc::mach_host_self(), libc::HOST_VM_INFO64, info.as_mut_ptr().cast(), &mut count) };
    if status != libc::KERN_SUCCESS {
        return None;
    }
    // SAFETY: filled by the call above, and valid as zeroes
    let vm = unsafe { info.assume_init() };
    // SAFETY: a plain query
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    let apps = u64::from(vm.internal_page_count).saturating_sub(u64::from(vm.purgeable_count));
    let used = (apps + u64::from(vm.wire_count) + u64::from(vm.compressor_page_count)) * page;
    let swap = sysctl::<libc::xsw_usage>("vm.swapusage");
    let (swap_used, swap_total) = swap.map_or((0, 0), |s| (s.xsu_used, s.xsu_total));
    Some([used, total, swap_used, swap_total])
}

/// Bytes received and sent over the real interfaces (`en0`, `en1`…: not loopback, VPNs or
/// the bridges of virtual machines, which would count the same traffic again).
fn network() -> Option<(u64, u64)> {
    let mut first = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `first` with a list that freeifaddrs gives back below
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return None;
    }
    let (mut rx, mut tx) = (0, 0);
    let mut next = first;
    // SAFETY: each entry of the list is valid until it is freed; for AF_LINK addresses
    // `ifa_data` points to an if_data
    unsafe {
        while let Some(entry) = next.as_ref() {
            next = entry.ifa_next;
            if entry.ifa_addr.is_null() || entry.ifa_data.is_null() || i32::from((*entry.ifa_addr).sa_family) != libc::AF_LINK {
                continue;
            }
            if std::ffi::CStr::from_ptr(entry.ifa_name).to_bytes().starts_with(b"en") {
                let data = &*entry.ifa_data.cast::<libc::if_data>();
                rx += u64::from(data.ifi_ibytes);
                tx += u64::from(data.ifi_obytes);
            }
        }
        libc::freeifaddrs(first);
    }
    Some((rx, tx))
}

/// Seconds since the Mac started.
fn uptime() -> Option<u64> {
    let boot = sysctl::<libc::timeval>("kern.boottime")?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    now.checked_sub(u64::try_from(boot.tv_sec).ok()?)
}

/// The battery's charge (0 to 1) and whether it is charging.
pub fn battery() -> Option<(f64, bool)> {
    let out = std::process::Command::new("pmset").args(["-g", "batt"]).env("LC_ALL", "C").output().ok()?;
    parse_battery(&String::from_utf8_lossy(&out.stdout))
}

/// ` -InternalBattery-0 (id=…)    82%; charging; 0:54 remaining present: true`
fn parse_battery(text: &str) -> Option<(f64, bool)> {
    let line = text.lines().find(|l| l.contains("InternalBattery"))?;
    let (before, after) = line.split_once('%')?;
    let level: f64 = before.rsplit(|c: char| !c.is_ascii_digit()).next()?.parse().ok()?;
    let state = after.trim_start_matches(';').split(';').next()?.trim();
    Some((level / 100.0, matches!(state, "charging" | "finishing charge")))
}

/// A sysctl whose value is plain data of exactly this size.
fn sysctl<T>(name: &str) -> Option<T> {
    let name = CString::new(name).ok()?;
    let mut value = std::mem::MaybeUninit::<T>::uninit();
    let mut size = size_of::<T>();
    // SAFETY: writes at most `size` bytes into `value`
    let status = unsafe { libc::sysctlbyname(name.as_ptr(), value.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
    // SAFETY: wholly written; only used for the kernel's own C structures and integers
    (status == 0 && size == size_of::<T>()).then(|| unsafe { value.assume_init() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_pmset_prints() {
        let of = |state: &str| format!("Now drawing from 'AC Power'\n -InternalBattery-0 (id=23068771)\t82%; {state}; 0:54 remaining present: true\n");
        assert_eq!(parse_battery(&of("charging")), Some((0.82, true)));
        assert_eq!(parse_battery(&of("discharging")), Some((0.82, false)));
        assert_eq!(parse_battery(&of("charged")), Some((0.82, false)));
        assert_eq!(parse_battery("Now drawing from 'AC Power'\n"), None);
    }

    #[test]
    fn reads_this_macs_counters() {
        let wanted: HashSet<String> = ["cpu", "ram", "disk", "uptime", "net_down"].map(String::from).into();
        let mut s = Sampler::default();
        // The gauges that are a difference need a second sample
        assert!(s.sample(&wanted).iter().all(|g| g.id != "stat.cpu" && g.id != "stat.net_down"));
        std::thread::sleep(std::time::Duration::from_millis(300));
        let second = s.sample(&wanted);
        for metric in &wanted {
            let gauge = second.iter().find(|g| g.id == format!("stat.{metric}")).unwrap_or_else(|| panic!("no {metric}: {second:?}"));
            assert!(gauge.value.is_none_or(|v| v > 0.0 || metric == "cpu"), "{gauge:?}");
        }
    }
}
