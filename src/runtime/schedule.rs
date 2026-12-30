//! Six-field cron subset with only the seconds field configurable.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy)]
pub(crate) struct Schedule {
    first: i128,
    step: i128,
}

impl Schedule {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut fields = text.split_ascii_whitespace();
        let seconds = fields.next()?;
        if !fields.eq(["*"; 5]) {
            return None;
        }
        let (start, step) = match seconds.split_once('/') {
            Some((start, step)) => (start, digits(step)?),
            None if seconds == "*" => ("*", 1),
            None => (seconds, 60), // A fixed second occurs once a minute.
        };
        let first = if start == "*" { 0 } else { digits(start)? };
        if first > 59 || !(1..=60).contains(&step) {
            return None;
        }
        Some(Self { first, step })
    }

    pub(crate) fn delay(&self, now: SystemTime) -> Duration {
        const SECOND: i128 = 1_000_000_000;
        let nanos = match now.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        };
        let elapsed = nanos.rem_euclid(60 * SECOND);
        let second = elapsed / SECOND;
        let mut next = self.first;
        if second >= self.first {
            next += ((second - self.first) / self.step + 1) * self.step;
        }
        // Never carry an incomplete step into the next minute.
        if next >= 60 {
            next = 60 + self.first;
        }
        Duration::from_nanos((next * SECOND - elapsed) as u64)
    }
}

fn digits(text: &str) -> Option<i128> {
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_restart_at_the_first_tick_each_minute() {
        for (seconds, now, next) in [
            ("14/15", 0, 14),
            ("14/15", 14, 29),
            ("14/15", 29, 44),
            ("14/15", 44, 59),
            ("14/15", 59, 74),
            ("14/15", 60, 74),
            ("14/17", 47, 48),
            ("14/17", 48, 74),
            ("14/17", 65, 74),
            ("59/1", 59, 119),
            ("0/60", 60, 120),
            ("*/60", 0, 60),
        ] {
            let schedule = Schedule::parse(&format!("{seconds} * * * * *")).unwrap();
            assert_eq!(
                schedule.delay(UNIX_EPOCH + Duration::from_secs(now)),
                Duration::from_secs(next - now),
                "{seconds} at {now}"
            );
        }
    }

    #[test]
    fn strict_next_tick_before_epoch() {
        let schedule = Schedule::parse("14/15 * * * * *").unwrap();
        for (before_ms, delay_ms) in [(1_001, 1), (1_000, 15_000), (1, 14_001)] {
            assert_eq!(
                schedule.delay(UNIX_EPOCH - Duration::from_millis(before_ms)),
                Duration::from_millis(delay_ms)
            );
        }
    }

    #[test]
    fn rejects_invalid_seconds_and_extra_fields() {
        for seconds in [
            "", "/1", "1/", "*/", "1/2/3", "1/*", "1/0", "1/61", "60/1", "-1/2", "+1", "*/+1",
            "1/-2", "1/2x", "1.5", "1-2", "* *",
        ] {
            assert!(
                Schedule::parse(&format!("{seconds} * * * * *")).is_none(),
                "{seconds}"
            );
        }
    }
}
