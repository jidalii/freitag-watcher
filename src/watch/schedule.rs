//! When quick scans run, evaluated in New York time.

use chrono::{DateTime, Datelike, Timelike, Utc, Weekday};
use chrono_tz::America::New_York;
use std::time::Duration;

use crate::config::ScanConfig;

#[derive(Clone, Copy, Debug)]
pub struct Schedule {
    pub window: [u32; 2],
    pub all_hours: bool,
    pub weekends: bool,
    pub interval: Duration,
    pub outside_window: Option<Duration>,
    pub jitter_percent: u8,
}

impl From<&ScanConfig> for Schedule {
    fn from(scan: &ScanConfig) -> Self {
        Self {
            window: scan.window,
            all_hours: scan.all_hours,
            weekends: scan.weekends,
            interval: scan.interval,
            outside_window: scan.outside_window,
            jitter_percent: scan.jitter_percent,
        }
    }
}

impl Schedule {
    pub fn allows(&self, day: Weekday, hour: u32) -> bool {
        let weekday = !matches!(day, Weekday::Sat | Weekday::Sun);
        let [start, end] = self.window;
        (weekday || self.weekends) && (self.all_hours || (start..end).contains(&hour))
    }

    pub fn in_window(&self, now: DateTime<Utc>) -> bool {
        let local = now.with_timezone(&New_York);
        self.allows(local.weekday(), local.hour())
    }

    /// Pause before the next quick scan, or `None` to wait for the window.
    pub fn cadence(&self, now: DateTime<Utc>) -> Option<Duration> {
        let base = if self.in_window(now) {
            self.interval
        } else {
            self.outside_window?
        };
        Some(self.jittered(base))
    }

    fn jittered(&self, base: Duration) -> Duration {
        let spread = base.as_secs_f64() * f64::from(self.jitter_percent) / 100.0;
        let offset = (fastrand::f64() * 2.0 - 1.0) * spread;
        Duration::from_secs_f64((base.as_secs_f64() + offset).max(1.0))
    }
}

pub fn eastern_timestamp() -> String {
    Utc::now()
        .with_timezone(&New_York)
        .format("%Y-%m-%d %H:%M:%S %Z")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schedule(all_hours: bool, weekends: bool) -> Schedule {
        Schedule {
            window: [3, 12],
            all_hours,
            weekends,
            interval: Duration::from_secs(60),
            outside_window: None,
            jitter_percent: 10,
        }
    }

    #[test]
    fn window_edges_and_weekends() {
        assert!(!schedule(false, false).allows(Weekday::Mon, 2));
        assert!(schedule(false, false).allows(Weekday::Mon, 3));
        assert!(schedule(false, false).allows(Weekday::Fri, 11));
        assert!(!schedule(false, false).allows(Weekday::Fri, 12));
        assert!(!schedule(false, false).allows(Weekday::Sat, 8));
        assert!(schedule(false, true).allows(Weekday::Sat, 8));
        assert!(schedule(true, false).allows(Weekday::Mon, 22));
    }

    #[test]
    fn jitter_stays_in_bounds() {
        let s = schedule(true, true);
        for _ in 0..1000 {
            let d = s.cadence(Utc::now()).unwrap().as_secs_f64();
            assert!((54.0..=66.0).contains(&d), "{d}");
        }
    }

    #[test]
    fn outside_the_window_waits_or_slows_down() {
        // 2026-12-19 is a Saturday.
        let saturday: DateTime<Utc> = "2026-12-19T15:00:00Z".parse().unwrap();
        let mut s = schedule(false, false);
        assert_eq!(s.cadence(saturday), None);
        s.outside_window = Some(Duration::from_secs(3600));
        s.jitter_percent = 0;
        assert_eq!(s.cadence(saturday), Some(Duration::from_secs(3600)));
    }
}
