//! Real-time clock kept by the MechaCon.
//!
//! The clock is a start time plus elapsed *emulated* time, so it is
//! deterministic and costs nothing until it is read.

/// EE clock rate; emulated time is measured in EE cycles.
pub const EE_CLOCK_HZ: u64 = 294_912_000;

/// A calendar date and time (years since 2000).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateTime {
    /// 0–99, years since 2000.
    pub year: u8,
    /// 1–12.
    pub month: u8,
    /// 1–31.
    pub day: u8,
    /// 0–23.
    pub hour: u8,
    /// 0–59.
    pub minute: u8,
    /// 0–59.
    pub second: u8,
}

const UNIX_2000: i64 = 946_684_800;

impl DateTime {
    /// Converts seconds since the Unix epoch (clamped to 2000–2099).
    pub fn from_unix(seconds: i64) -> Self {
        let seconds = seconds.clamp(UNIX_2000, UNIX_2000 + 100 * 365 * 86_400);
        let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
        let (year, month, day) = civil_from_days(days);
        Self {
            year: (year - 2000) as u8,
            month,
            day,
            hour: (rest / 3600) as u8,
            minute: (rest / 60 % 60) as u8,
            second: (rest % 60) as u8,
        }
    }

    /// Seconds since the Unix epoch.
    pub fn to_unix(self) -> i64 {
        let days = days_from_civil(2000 + i64::from(self.year), self.month, self.day);
        days * 86_400
            + i64::from(self.hour) * 3600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }
}

/// The MechaCon clock.
#[derive(Debug, Clone)]
pub struct Rtc {
    /// Unix time at EE cycle `base_cycle`.
    base_unix: i64,
    base_cycle: u64,
}

ps2_state::fields!(Rtc { base_unix, base_cycle });

impl Rtc {
    /// A clock showing `start` at EE cycle 0.
    pub fn new(start: DateTime) -> Self {
        Self { base_unix: start.to_unix(), base_cycle: 0 }
    }

    /// Current time at EE cycle `now`.
    pub fn now(&self, now: u64) -> DateTime {
        let elapsed = now.saturating_sub(self.base_cycle) / EE_CLOCK_HZ;
        DateTime::from_unix(self.base_unix + elapsed as i64)
    }

    /// Sets the clock to `time` at EE cycle `now`.
    pub fn set(&mut self, time: DateTime, now: u64) {
        (self.base_unix, self.base_cycle) = (time.to_unix(), now);
    }
}

/// Binary to BCD.
pub(crate) fn to_bcd(value: u8) -> u8 {
    (value / 10) << 4 | (value % 10)
}

/// BCD to binary.
pub(crate) fn from_bcd(value: u8) -> u8 {
    (value >> 4) * 10 + (value & 0xf)
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's algorithm.
fn civil_from_days(days: i64) -> (i64, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// (year, month, day) → days since 1970-01-01.
fn days_from_civil(year: i64, month: u8, day: u8) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let month = i64::from(month);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_known_dates() {
        let date = DateTime::from_unix(1_762_700_000); // 2025-11-09 14:53:20 UTC
        assert_eq!(
            date,
            DateTime { year: 25, month: 11, day: 9, hour: 14, minute: 53, second: 20 }
        );
        assert_eq!(date.to_unix(), 1_762_700_000);
        let leap = DateTime { year: 24, month: 2, day: 29, hour: 0, minute: 0, second: 0 };
        assert_eq!(DateTime::from_unix(leap.to_unix()), leap);
    }

    #[test]
    fn advances_with_emulated_time() {
        let start = DateTime { year: 26, month: 12, day: 31, hour: 23, minute: 59, second: 59 };
        let rtc = Rtc::new(start);
        let next = rtc.now(EE_CLOCK_HZ);
        assert_eq!((next.year, next.month, next.day, next.second), (27, 1, 1, 0));
    }

    #[test]
    fn bcd_round_trips() {
        assert_eq!(to_bcd(59), 0x59);
        assert_eq!(from_bcd(0x59), 59);
    }
}
