use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::WeekStart;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CalendarDate {
    pub year: i32,
    pub month: u8, // 1..=12
    pub day: u8,   // 1..=31
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DayCell {
    pub date: CalendarDate,
    pub in_current_month: bool,
    pub is_today: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonthGrid {
    pub year: i32,
    pub month: u8,
    pub cells: [DayCell; 42],
    /// ISO 8601 week number for each of the 6 displayed rows.
    pub iso_weeks: [u8; 6],
}

pub fn is_leap_year(year: i32) -> bool {
    year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0)
}

pub fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's branch-free Gregorian `days_from_civil` (1970-01-01 == 0).
pub fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's inverse `civil_from_days` (0 == 1970-01-01).
pub fn civil_from_days(days: i64) -> CalendarDate {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    CalendarDate { year, month: m as u8, day: d as u8 }
}

/// Returns weekday index: 0 = Monday .. 6 = Sunday.
pub fn weekday_mon0(date: CalendarDate) -> u8 {
    let days = days_from_civil(date.year, date.month, date.day);
    // 1970-01-01 (days == 0) was a Thursday (index 3).
    (days + 3).rem_euclid(7) as u8
}

pub fn iso_week_number(date: CalendarDate) -> u8 {
    let days = days_from_civil(date.year, date.month, date.day);
    let wd = weekday_mon0(date);
    // ISO 8601 week belongs to the year of its Thursday; Week 1 contains the first Thursday.
    let thu_days = days + (3 - i64::from(wd));
    let thu = civil_from_days(thu_days);
    let doy = thu_days - days_from_civil(thu.year, 1, 1);
    (doy / 7 + 1) as u8
}

pub fn prev_month(year: i32, month: u8) -> (i32, u8) {
    if month <= 1 {
        (year - 1, 12)
    } else {
        (year, month.min(12) - 1)
    }
}

pub fn next_month(year: i32, month: u8) -> (i32, u8) {
    if month >= 12 {
        (year + 1, 1)
    } else {
        (year, month.max(1) + 1)
    }
}

pub fn month_name(month: u8) -> &'static str {
    match month {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "",
    }
}

pub fn weekday_headers(week_start: WeekStart) -> [&'static str; 7] {
    match week_start {
        WeekStart::Monday => ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"],
        WeekStart::Sunday => ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"],
    }
}

pub fn build_month_grid(
    year: i32,
    month: u8,
    today: CalendarDate,
    week_start: WeekStart,
) -> MonthGrid {
    let month = month.clamp(1, 12);
    let first_wd = weekday_mon0(CalendarDate { year, month, day: 1 });
    let leading_days = match week_start {
        WeekStart::Monday => i64::from(first_wd),
        WeekStart::Sunday => i64::from((first_wd + 1) % 7),
    };
    let start_days = days_from_civil(year, month, 1) - leading_days;

    let cells = std::array::from_fn(|idx| {
        let date = civil_from_days(start_days + idx as i64);
        DayCell {
            date,
            in_current_month: date.year == year && date.month == month,
            is_today: date == today,
        }
    });

    let thu_col = match week_start {
        WeekStart::Monday => 3,
        WeekStart::Sunday => 4,
    };
    let iso_weeks = std::array::from_fn(|row| iso_week_number(cells[row * 7 + thu_col].date));

    MonthGrid { year, month, cells, iso_weeks }
}

pub fn local_today() -> CalendarDate {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let time_t = secs as libc::time_t;

    // SAFETY: `tm` is a C POD struct zero-initialized before `localtime_r` fills it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `time_t` and `tm` are valid pointers for the duration of the call.
    let tm_ptr = unsafe { libc::localtime_r(&time_t, &mut tm) };
    if tm_ptr.is_null() {
        return CalendarDate { year: 1970, month: 1, day: 1 };
    }

    CalendarDate {
        year: tm.tm_year + 1900,
        month: (tm.tm_mon + 1) as u8,
        day: tm.tm_mday as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(year: i32, month: u8, day: u8) -> CalendarDate {
        CalendarDate { year, month, day }
    }

    #[test]
    fn leap_years_and_days_in_month_cover_century_rules() {
        assert!(!is_leap_year(1900));
        assert!(is_leap_year(2000));
        assert!(is_leap_year(2024));
        assert!(!is_leap_year(2025));
        assert!(!is_leap_year(2100));
        assert!(is_leap_year(2400));

        assert_eq!(days_in_month(1900, 2), 28);
        assert_eq!(days_in_month(2000, 2), 29);
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2025, 2), 28);
        assert_eq!(days_in_month(2025, 1), 31);
        assert_eq!(days_in_month(2025, 4), 30);
        assert_eq!(days_in_month(2025, 12), 31);
        assert_eq!(days_in_month(2025, 0), 0);
        assert_eq!(days_in_month(2025, 13), 0);

        assert_eq!(prev_month(2025, 1), (2024, 12));
        assert_eq!(prev_month(2025, 3), (2025, 2));
        assert_eq!(next_month(2024, 12), (2025, 1));
        assert_eq!(next_month(2025, 6), (2025, 7));

        assert_eq!(month_name(1), "January");
        assert_eq!(month_name(12), "December");
        assert_eq!(month_name(0), "");
        assert_eq!(month_name(13), "");
    }

    #[test]
    fn weekday_and_iso_week_cover_year_boundaries() {
        assert_eq!(weekday_mon0(d(1970, 1, 1)), 3); // Thursday
        assert_eq!(weekday_mon0(d(2020, 12, 31)), 3); // Thursday
        assert_eq!(weekday_mon0(d(2021, 1, 1)), 4); // Friday
        assert_eq!(weekday_mon0(d(2024, 2, 29)), 3); // Thursday
        assert_eq!(weekday_mon0(d(2026, 1, 1)), 3); // Thursday
        assert_eq!(weekday_mon0(d(2026, 4, 20)), 0); // Monday
        assert_eq!(weekday_mon0(d(2026, 4, 26)), 6); // Sunday

        assert_eq!(iso_week_number(d(2020, 12, 31)), 53);
        assert_eq!(iso_week_number(d(2021, 1, 1)), 53);
        assert_eq!(iso_week_number(d(2021, 1, 4)), 1);
        assert_eq!(iso_week_number(d(2024, 2, 29)), 9);
        assert_eq!(iso_week_number(d(2025, 12, 29)), 1);
        assert_eq!(iso_week_number(d(2026, 1, 1)), 1);

        let today = local_today();
        assert!(today.year >= 1970);
        assert!((1..=12).contains(&today.month));
        assert!((1..=31).contains(&today.day));
    }

    #[test]
    fn month_grid_monday_and_sunday_starts_are_contiguous_42_cells() {
        assert_eq!(weekday_headers(WeekStart::Monday), ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"]);
        assert_eq!(weekday_headers(WeekStart::Sunday), ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"]);

        // Feb 2024 (leap year, Feb 1 = Thursday) with Monday start
        let today = d(2024, 2, 29);
        let mon_grid = build_month_grid(2024, 2, today, WeekStart::Monday);
        assert_eq!(mon_grid.year, 2024);
        assert_eq!(mon_grid.month, 2);
        assert_eq!(mon_grid.cells[0].date, d(2024, 1, 29));
        assert!(!mon_grid.cells[0].in_current_month);
        assert_eq!(mon_grid.cells[3].date, d(2024, 2, 1));
        assert!(mon_grid.cells[3].in_current_month);
        assert_eq!(mon_grid.cells[31].date, d(2024, 2, 29));
        assert!(mon_grid.cells[31].is_today);
        assert_eq!(mon_grid.cells[32].date, d(2024, 3, 1));
        assert!(!mon_grid.cells[32].in_current_month);
        assert_eq!(mon_grid.cells[41].date, d(2024, 3, 10));
        assert_eq!(mon_grid.iso_weeks, [5, 6, 7, 8, 9, 10]);

        for pair in mon_grid.cells.windows(2) {
            let prev = days_from_civil(pair[0].date.year, pair[0].date.month, pair[0].date.day);
            let next = days_from_civil(pair[1].date.year, pair[1].date.month, pair[1].date.day);
            assert_eq!(next - prev, 1);
        }

        // Same month with Sunday start
        let sun_grid = build_month_grid(2024, 2, today, WeekStart::Sunday);
        assert_eq!(sun_grid.cells[0].date, d(2024, 1, 28));
        assert_eq!(sun_grid.cells[4].date, d(2024, 2, 1));
        assert_eq!(sun_grid.cells[32].date, d(2024, 2, 29));
        assert!(sun_grid.cells[32].is_today);
        assert_eq!(sun_grid.cells[41].date, d(2024, 3, 9));
        assert_eq!(sun_grid.iso_weeks, [5, 6, 7, 8, 9, 10]);

        for pair in sun_grid.cells.windows(2) {
            let prev = days_from_civil(pair[0].date.year, pair[0].date.month, pair[0].date.day);
            let next = days_from_civil(pair[1].date.year, pair[1].date.month, pair[1].date.day);
            assert_eq!(next - prev, 1);
        }
    }
}
