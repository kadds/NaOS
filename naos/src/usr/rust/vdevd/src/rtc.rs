//! RTC value validation and calendar conversion.
//!
//! vdevd owns the wall-clock presentation, while the host/emulator or a
//! platform service supplies the hardware time. Keeping the validation and
//! alarm state machine here lets host tests cover the RtcClock contract.

pub const EACCES: i64 = -13;
pub const EINVAL: i64 = -22;
pub const ENOTSUP: i64 = -95;
pub const EIO: i64 = -5;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RtcTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub weekday: u8,
}

impl RtcTime {
    pub fn validate(&self) -> Result<(), i64> {
        if self.month == 0 || self.month > 12 || self.day == 0 || self.hour >= 24 {
            return Err(EINVAL);
        }
        if self.minute >= 60 || self.second >= 60 || self.weekday > 6 || self.year == 0 {
            return Err(EINVAL);
        }
        let month_days = [
            31,
            if is_leap_year(self.year) { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        if self.day > month_days[(self.month - 1) as usize] {
            return Err(EINVAL);
        }
        if self.year > 9999 {
            return Err(EINVAL);
        }
        Ok(())
    }
}

pub fn is_leap_year(year: u16) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Convert Unix seconds to a civil UTC RTC value.
pub fn from_unix_seconds(seconds: i64) -> RtcTime {
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let weekday = (days + 4).rem_euclid(7) as u8; // 1970-01-01 was Thursday.
    let (year, month, day) = civil_from_days(days);
    RtcTime {
        year: year.clamp(0, u16::MAX as i64) as u16,
        month: month as u8,
        day: day as u8,
        hour: (day_seconds / 3600) as u8,
        minute: ((day_seconds % 3600) / 60) as u8,
        second: (day_seconds % 60) as u8,
        weekday,
    }
}

/// Convert a civil date to days relative to 1970-01-01 (Howard Hinnant).
pub fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - if month <= 2 { 1 } else { 0 };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month_prime = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * month_prime + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let month_prime = (5 * doy + 2) / 153;
    let day = doy - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    (year + if month <= 2 { 1 } else { 0 }, month, day)
}

/// vdevd's RTC state: current wall-clock value plus an optional one-shot alarm.
#[derive(Clone, Debug)]
pub struct RtcState {
    time: RtcTime,
    alarm_enabled: bool,
    alarm_time: RtcTime,
    alarm_supported: bool,
}

impl RtcState {
    pub fn new(time: RtcTime, alarm_supported: bool) -> Self {
        Self {
            time,
            alarm_enabled: false,
            alarm_time: RtcTime::default(),
            alarm_supported,
        }
    }

    pub fn read_time(&self) -> Result<RtcTime, i64> {
        Ok(self.time)
    }

    pub fn set_time(&mut self, time: RtcTime, authorized: bool) -> Result<(), i64> {
        if !authorized {
            return Err(EACCES);
        }
        time.validate()?;
        self.time = time;
        Ok(())
    }

    pub fn get_alarm(&self) -> Result<(bool, RtcTime), i64> {
        if !self.alarm_supported {
            return Err(ENOTSUP);
        }
        Ok((self.alarm_enabled, self.alarm_time))
    }

    pub fn set_alarm(
        &mut self,
        enabled: bool,
        time: RtcTime,
        authorized: bool,
    ) -> Result<(), i64> {
        if !authorized {
            return Err(EACCES);
        }
        if !self.alarm_supported {
            return Err(ENOTSUP);
        }
        if enabled {
            time.validate()?;
        }
        self.alarm_enabled = enabled;
        if enabled {
            self.alarm_time = time;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_calendar_ranges_including_leap_days() {
        let valid = RtcTime {
            year: 2024,
            month: 2,
            day: 29,
            hour: 23,
            minute: 59,
            second: 59,
            weekday: 4,
        };
        assert_eq!(valid.validate(), Ok(()));
        let mut invalid = valid;
        invalid.year = 2023;
        assert_eq!(invalid.validate(), Err(EINVAL));
        invalid = valid;
        invalid.month = 13;
        assert_eq!(invalid.validate(), Err(EINVAL));
        invalid = valid;
        invalid.weekday = 7;
        assert_eq!(invalid.validate(), Err(EINVAL));
    }

    #[test]
    fn unix_epoch_and_known_dates_convert() {
        let epoch = from_unix_seconds(0);
        assert_eq!(
            epoch,
            RtcTime {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
                weekday: 4,
            }
        );
        let time = from_unix_seconds(1_700_000_000);
        assert_eq!(
            time,
            RtcTime {
                year: 2023,
                month: 11,
                day: 14,
                hour: 22,
                minute: 13,
                second: 20,
                weekday: 2,
            }
        );
        assert_eq!(days_from_civil(2023, 11, 14), 19_675);
    }

    #[test]
    fn alarm_requires_admin_and_support() {
        let mut state = RtcState::new(from_unix_seconds(0), true);
        let alarm = RtcTime {
            weekday: 4,
            ..state.read_time().unwrap()
        };
        assert_eq!(state.set_time(alarm, false), Err(EACCES));
        assert_eq!(state.set_alarm(true, alarm, false), Err(EACCES));
        assert_eq!(state.set_alarm(true, alarm, true), Ok(()));
        assert_eq!(state.get_alarm(), Ok((true, alarm)));

        let mut unsupported = RtcState::new(from_unix_seconds(0), false);
        assert_eq!(unsupported.get_alarm(), Err(ENOTSUP));
        assert_eq!(unsupported.set_alarm(false, alarm, true), Err(ENOTSUP));
    }
}
