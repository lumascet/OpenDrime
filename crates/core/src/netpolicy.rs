//! Network manners: bandwidth limits (shared by every transfer of this process, optionally only
//! in the daytime) and automatic pausing on metered connections or on battery.

use crate::config::Config;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Token bucket: callers reserve time for their bytes and sleep until their slot.
pub struct Limiter {
    bps: AtomicU64,
    next: Mutex<Instant>,
}

impl Limiter {
    fn new() -> Self {
        Limiter { bps: AtomicU64::new(0), next: Mutex::new(Instant::now()) }
    }

    pub async fn take(&self, n: usize) {
        let bps = self.bps.load(Ordering::Relaxed);
        if bps == 0 || n == 0 {
            return;
        }
        let wait = {
            let mut next = self.next.lock();
            let now = Instant::now();
            let start = (*next).max(now);
            *next = start + Duration::from_secs_f64(n as f64 / bps as f64);
            start.saturating_duration_since(now)
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    fn set(&self, bps: u64) {
        if self.bps.swap(bps, Ordering::Relaxed) != bps {
            *self.next.lock() = Instant::now();
        }
    }
}

fn up_limiter() -> &'static Limiter {
    static L: OnceLock<Limiter> = OnceLock::new();
    L.get_or_init(Limiter::new)
}

fn down_limiter() -> &'static Limiter {
    static L: OnceLock<Limiter> = OnceLock::new();
    L.get_or_init(Limiter::new)
}

static UP_TOTAL: AtomicU64 = AtomicU64::new(0);
static DOWN_TOTAL: AtomicU64 = AtomicU64::new(0);

/// Wait for permission to send `n` bytes.
pub async fn up(n: usize) {
    UP_TOTAL.fetch_add(n as u64, Ordering::Relaxed);
    up_limiter().take(n).await
}

/// Account for `n` received bytes (slows down the next request when over the limit).
pub async fn down(n: usize) {
    DOWN_TOTAL.fetch_add(n as u64, Ordering::Relaxed);
    down_limiter().take(n).await
}

/// Bytes sent / received by this process so far (for the live speed display).
pub fn totals() -> (u64, u64) {
    (UP_TOTAL.load(Ordering::Relaxed), DOWN_TOTAL.load(Ordering::Relaxed))
}

/// Current limits in bytes/s (0 = unlimited).
pub fn limits() -> (u64, u64) {
    (up_limiter().bps.load(Ordering::Relaxed), down_limiter().bps.load(Ordering::Relaxed))
}

pub fn on_battery() -> bool {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut s = SYSTEM_POWER_STATUS::default();
    // ACLineStatus: 0 = offline (battery), 1 = online, 255 = unknown (desktop PCs report 1)
    unsafe { GetSystemPowerStatus(&mut s) }.is_ok() && s.ACLineStatus == 0
}

/// Is the internet connection metered (mobile data, a hotspot or a connection set as metered)?
pub fn metered() -> bool {
    use windows::Networking::Connectivity::{NetworkCostType, NetworkInformation};
    let cost = || -> windows::core::Result<NetworkCostType> {
        let profile = NetworkInformation::GetInternetConnectionProfile()?;
        profile.GetConnectionCost()?.NetworkCostType()
    };
    matches!(cost(), Ok(c) if c == NetworkCostType::Fixed || c == NetworkCostType::Variable)
}

pub fn local_hour() -> u32 {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    t.wHour as u32
}

fn auto_pause_cell() -> &'static Mutex<Option<&'static str>> {
    static S: OnceLock<Mutex<Option<&'static str>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

/// Why syncing and backups are paused automatically right now, if they are.
pub fn auto_paused() -> Option<&'static str> {
    *auto_pause_cell().lock()
}

/// Apply the configuration now: set the limits for this hour and decide about auto-pausing.
/// Returns the auto-pause reason.
pub fn apply(cfg: &Config) -> Option<&'static str> {
    let limited = !cfg.limit_daytime_only || (7..23).contains(&local_hour());
    let mbit = |m: u64| if limited { m * 125_000 } else { 0 };
    up_limiter().set(mbit(cfg.up_limit_mbit));
    down_limiter().set(mbit(cfg.down_limit_mbit));
    let reason = if cfg.pause_on_metered && metered() {
        Some("metered connection")
    } else if cfg.pause_on_battery && on_battery() {
        Some("on battery")
    } else {
        None
    };
    *auto_pause_cell().lock() = reason;
    reason
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn limiter_paces() {
        let l = Limiter::new();
        l.set(1_000_000); // 1 MB/s
        let t = Instant::now();
        for _ in 0..4 {
            l.take(100_000).await;
        }
        // 4 x 100 kB at 1 MB/s: the last slot starts after ~300 ms
        let e = t.elapsed();
        assert!(e >= Duration::from_millis(280) && e < Duration::from_millis(600), "{e:?}");
        l.set(0);
        let t = Instant::now();
        l.take(10_000_000).await;
        assert!(t.elapsed() < Duration::from_millis(20));
    }

    #[test]
    fn system_queries_dont_panic() {
        let _ = on_battery();
        let _ = metered();
        assert!(local_hour() < 24);
    }
}
