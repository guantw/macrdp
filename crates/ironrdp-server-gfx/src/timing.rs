//! Millisecond stage measurements, never media payloads.
use std::time::{Duration, Instant};

/// SCK presentation times use the host uptime clock, not UNIX time.
pub(crate) fn host_ms() -> u64 {
    #[cfg(target_os = "macos")]
    {
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: time is writable for the duration of the call.
        if unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut time) } == 0 {
            return (time.tv_sec * 1000 + time.tv_nsec / 1_000_000) as u64;
        }
    }
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

#[derive(Debug, Default)]
pub(crate) struct Timings(Vec<u32>);

impl Timings {
    pub fn add(&mut self, elapsed: Duration) {
        self.0.push(elapsed.as_millis() as u32);
    }

    pub fn report(&mut self) -> String {
        let n = self.0.len();
        if n == 0 { return "n/a".into(); }
        self.0.sort_unstable();
        let over = n - self.0.partition_point(|&ms| ms <= 200);
        let text = format!("{}/{}/{} ms ({} of {} >200)", self.0[n/2], self.0[(95*n).div_ceil(100)-1],
            self.0[n-1], over, n);
        self.0.clear();
        text
    }
}
