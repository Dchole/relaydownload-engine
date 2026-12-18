//! When downloads may run: a daily window, on chosen days.

use serde::{Deserialize, Serialize};

/// Downloads run only from `start` to `stop` on the chosen days (when
/// enabled). A window that ends before it starts runs past midnight: 23:00
/// to 07:00 on Friday is Friday night into Saturday morning. Start equal to
/// stop is the whole day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Schedule {
    pub enabled: bool,
    /// Minutes after midnight, local time.
    pub start: u16,
    pub stop: u16,
    /// Monday first.
    pub days: [bool; 7],
}

impl Default for Schedule {
    fn default() -> Self {
        Schedule {
            enabled: false,
            start: 2 * 60,
            stop: 8 * 60,
            days: [true; 7],
        }
    }
}

impl Schedule {
    /// May downloads run at `minute` (after midnight) of `weekday` (0 for
    /// Monday)?
    pub fn allows(&self, weekday: usize, minute: u16) -> bool {
        if !self.enabled {
            return true;
        }
        let (start, stop) = (self.start.min(MINUTES - 1), self.stop.min(MINUTES - 1));
        let today = self.days[weekday % 7];
        let yesterday = self.days[(weekday + 6) % 7];
        match start.cmp(&stop) {
            std::cmp::Ordering::Equal => today,
            std::cmp::Ordering::Less => today && (start..stop).contains(&minute),
            std::cmp::Ordering::Greater => {
                (today && minute >= start) || (yesterday && minute < stop)
            }
        }
    }

    /// May downloads run now?
    pub fn allows_now(&self) -> bool {
        use chrono::{Datelike, Timelike};
        if !self.enabled {
            return true;
        }
        let now = chrono::Local::now();
        self.allows(
            now.weekday().num_days_from_monday() as usize,
            (now.hour() * 60 + now.minute()) as u16,
        )
    }
}

const MINUTES: u16 = 24 * 60;

const DAY_NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

impl Schedule {
    /// In a few words: "Any time", "02:00–08:00, every day",
    /// "23:00–07:00, Mon–Fri", "All day, Sat, Sun".
    pub fn describe(&self) -> String {
        if !self.enabled {
            return "Any time".into();
        }
        let hours = if self.start == self.stop {
            "All day".to_owned()
        } else {
            format!("{}–{}", format_time(self.start), format_time(self.stop))
        };
        // Runs of chosen days: "Mon–Fri", "Sat, Sun".
        let mut runs: Vec<String> = Vec::new();
        let mut d = 0;
        while d < 7 {
            if !self.days[d] {
                d += 1;
                continue;
            }
            let first = d;
            while d + 1 < 7 && self.days[d + 1] {
                d += 1;
            }
            runs.push(match d - first {
                0 => DAY_NAMES[first].to_owned(),
                1 => format!("{}, {}", DAY_NAMES[first], DAY_NAMES[d]),
                _ => format!("{}–{}", DAY_NAMES[first], DAY_NAMES[d]),
            });
            d += 1;
        }
        let days = match self.days.iter().filter(|&&d| d).count() {
            7 => "every day".to_owned(),
            0 => "no day".to_owned(),
            _ => runs.join(", "),
        };
        format!("{hours}, {days}")
    }
}

/// "HH:MM" (or "H:MM", "HH") to minutes after midnight.
pub fn parse_time(text: &str) -> Option<u16> {
    let text = text.trim();
    let (h, m) = text.split_once(':').unwrap_or((text, "0"));
    let (h, m): (u16, u16) = (h.trim().parse().ok()?, m.trim().parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// Minutes after midnight as "HH:MM".
pub fn format_time(minutes: u16) -> String {
    let m = minutes.min(MINUTES - 1);
    format!("{:02}:{:02}", m / 60, m % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_day(start: &str, stop: &str) -> Schedule {
        Schedule {
            enabled: true,
            start: parse_time(start).unwrap(),
            stop: parse_time(stop).unwrap(),
            days: [true; 7],
        }
    }

    #[test]
    fn windows() {
        let day = every_day("09:00", "17:30");
        assert!(day.allows(0, 9 * 60));
        assert!(day.allows(0, 17 * 60 + 29));
        assert!(!day.allows(0, 17 * 60 + 30));
        assert!(!day.allows(0, 8 * 60));

        let mut night = every_day("23:00", "07:00");
        night.days = [false, false, false, false, true, false, false]; // Friday
        assert!(night.allows(4, 23 * 60 + 5)); // Friday night
        assert!(night.allows(5, 6 * 60)); // into Saturday morning
        assert!(!night.allows(5, 23 * 60)); // not Saturday night
        assert!(!night.allows(4, 6 * 60)); // nor Friday morning (Thursday's)

        let mut all_day = every_day("00:00", "00:00");
        all_day.days[6] = false;
        assert!(all_day.allows(5, 0));
        assert!(!all_day.allows(6, 12 * 60));

        let off = Schedule::default();
        assert!(off.allows(6, 12 * 60));
    }

    #[test]
    fn descriptions() {
        assert_eq!(Schedule::default().describe(), "Any time");
        assert_eq!(
            every_day("02:00", "08:00").describe(),
            "02:00–08:00, every day"
        );
        let mut s = every_day("23:00", "07:00");
        s.days = [true, true, true, true, true, false, false];
        assert_eq!(s.describe(), "23:00–07:00, Mon–Fri");
        let mut s = every_day("00:00", "00:00");
        s.days = [false, false, true, false, false, true, true];
        assert_eq!(s.describe(), "All day, Wed, Sat, Sun");
        s.days = [false; 7];
        assert_eq!(s.describe(), "All day, no day");
    }

    #[test]
    fn times() {
        assert_eq!(parse_time("7:05"), Some(425));
        assert_eq!(parse_time(" 23:59 "), Some(1439));
        assert_eq!(parse_time("8"), Some(480));
        assert_eq!(parse_time("24:00"), None);
        assert_eq!(parse_time("12:60"), None);
        assert_eq!(parse_time("x"), None);
        assert_eq!(format_time(425), "07:05");
    }
}
