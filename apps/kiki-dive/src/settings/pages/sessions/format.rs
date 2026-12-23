//! Numbers and times as the page writes them.

use nsh_core::prelude::SharedString;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

pub fn duration(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms} ms");
    }
    if ms < 59_950 {
        return format!("{:.1} s", ms as f64 / 1000.0);
    }
    let seconds = (ms + 500) / 1000;
    format!("{}m {}s", seconds / 60, seconds % 60)
}

pub fn bytes(bytes: u64) -> String {
    let size = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", size / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.2} MB", size / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", size / (1024.0 * 1024.0 * 1024.0))
    }
}

/// With separators between the thousands.
pub fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// How long ago `at` was. A date once it is a week.
pub fn ago(at: i64, now: i64) -> SharedString {
    if at <= 0 {
        return SharedString::default();
    }
    let past = (now - at).max(0);
    if past < MINUTE {
        "刚刚".into()
    } else if past < HOUR {
        format!("{}分前", past / MINUTE).into()
    } else if past < DAY {
        format!("{}时前", past / HOUR).into()
    } else if past < 7 * DAY {
        format!("{}天前", past / DAY).into()
    } else {
        let (then, today) = (local(at), local(now));
        if then.year == today.year {
            format!("{:02}-{:02}", then.month, then.day).into()
        } else {
            format!("{}-{:02}-{:02}", then.year, then.month, then.day).into()
        }
    }
}

pub fn date_time(at: i64) -> SharedString {
    if at <= 0 {
        return SharedString::default();
    }
    let t = local(at);
    format!(
        "{}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    )
    .into()
}

/// The number of the day `at` falls on here.
pub fn day(at: i64) -> i64 {
    let t = local(at);
    days_from_civil(t.year, t.month, t.day)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Civil {
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
}

fn utc(at: i64) -> Civil {
    let seconds = at.div_euclid(1000);
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    Civil {
        year: year_of_era + era * 400 + i64::from(month <= 2),
        month,
        day,
        hour: rest / 3_600,
        minute: rest % 3_600 / 60,
        second: rest % 60,
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    era * 146_097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year - 719_468
}

/// `at` in the system's time zone, with the daylight saving of that day.
fn local(at: i64) -> Civil {
    zone::local(at).unwrap_or_else(|| utc(at))
}

#[cfg(windows)]
mod zone {
    use super::Civil;

    /// `SYSTEMTIME`.
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SystemTimeToTzSpecificLocalTime(
            zone: *const core::ffi::c_void,
            universal: *const SystemTime,
            local: *mut SystemTime,
        ) -> i32;
    }

    pub fn local(at: i64) -> Option<Civil> {
        let t = super::utc(at);
        let universal = SystemTime {
            year: u16::try_from(t.year).ok()?,
            month: t.month as u16,
            day: t.day as u16,
            hour: t.hour as u16,
            minute: t.minute as u16,
            second: t.second as u16,
            ..SystemTime::default()
        };
        let mut local = SystemTime::default();
        // SAFETY: both point to a `SYSTEMTIME` that outlives the call; no zone
        // is the current one.
        let done = unsafe { SystemTimeToTzSpecificLocalTime(core::ptr::null(), &raw const universal, &raw mut local) };
        (done != 0).then(|| Civil {
            year: local.year.into(),
            month: local.month.into(),
            day: local.day.into(),
            hour: local.hour.into(),
            minute: local.minute.into(),
            second: local.second.into(),
        })
    }
}

#[cfg(unix)]
mod zone {
    use core::ffi::{c_char, c_int, c_long};

    use super::Civil;

    /// `struct tm`, as macOS, the BSDs and glibc lay it out.
    #[repr(C)]
    struct Tm {
        sec: c_int,
        min: c_int,
        hour: c_int,
        mday: c_int,
        mon: c_int,
        year: c_int,
        wday: c_int,
        yday: c_int,
        isdst: c_int,
        gmtoff: c_long,
        zone: *const c_char,
    }

    unsafe extern "C" {
        fn localtime_r(time: *const i64, result: *mut Tm) -> *mut Tm;
    }

    pub fn local(at: i64) -> Option<Civil> {
        let seconds = at.div_euclid(1000);
        let mut tm = core::mem::MaybeUninit::<Tm>::uninit();
        // SAFETY: `time_t` is 64 bits on the systems the app runs on, and the
        // call fills `tm` when it returns it.
        let tm = unsafe {
            if localtime_r(&raw const seconds, tm.as_mut_ptr()).is_null() {
                return None;
            }
            tm.assume_init()
        };
        Some(Civil {
            year: i64::from(tm.year) + 1900,
            month: i64::from(tm.mon) + 1,
            day: tm.mday.into(),
            hour: tm.hour.into(),
            minute: tm.min.into(),
            second: tm.sec.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_take_the_unit_that_reads() {
        assert_eq!(duration(0), "0 ms");
        assert_eq!(duration(999), "999 ms");
        assert_eq!(duration(1_250), "1.2 s");
        assert_eq!(duration(59_990), "1m 0s");
        assert_eq!(duration(119_800), "2m 0s");
        assert_eq!(duration(185_000), "3m 5s");
    }

    #[test]
    fn sizes_and_counts() {
        assert_eq!(bytes(12), "12 B");
        assert_eq!(bytes(1536), "1.5 KB");
        assert_eq!(bytes(5 * 1024 * 1024), "5.00 MB");
        assert_eq!(count(7), "7");
        assert_eq!(count(1_234_567), "1,234,567");
        assert_eq!(count(123_456), "123,456");
    }

    #[test]
    fn a_day_and_its_number() {
        // 2024-02-29T12:34:56Z
        let at = 1_709_210_096_000;
        let t = utc(at);
        assert_eq!((t.year, t.month, t.day), (2024, 2, 29));
        assert_eq!((t.hour, t.minute, t.second), (12, 34, 56));
        assert_eq!(days_from_civil(2024, 2, 29), at / DAY);
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        // Zones are at most 14 hours from UTC.
        assert!((day(at) - at / DAY).abs() <= 1);
    }

    #[test]
    fn time_passed_becomes_a_date_after_a_week() {
        let now = 1_709_210_096_000;
        assert_eq!(ago(now - 59_000, now), "刚刚");
        assert_eq!(ago(now + 5_000, now), "刚刚");
        assert_eq!(ago(now - 60_000, now), "1分前");
        assert_eq!(ago(now - 3 * HOUR, now), "3时前");
        assert_eq!(ago(now - 6 * DAY, now), "6天前");
        assert_eq!(ago(now - 9 * DAY, now).len(), "02-20".len());
        assert_eq!(ago(now - 400 * DAY, now).len(), "2023-01-25".len());
        assert_eq!(ago(0, now), "");
    }
}
