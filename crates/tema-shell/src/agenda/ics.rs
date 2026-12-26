use std::{collections::HashSet, fs, path::Path};

use crate::calendar::{
    civil_from_days, days_from_civil, days_in_month, weekday_mon0, CalendarDate,
};

use super::AgendaEvent;

const MAX_RRULE_ITERATIONS: usize = 2000;

/// Resolves the UTC offset (seconds east of UTC) at `unix_secs` for an IANA `TZID`
/// by parsing `/usr/share/zoneinfo/<tzid>` (TZif v2/v3 binary header, rejecting `..` path traversal).
/// Returns `None` if the zone file is missing or malformed (caller falls back to `local_utc_offset_secs`).
pub fn resolve_tzif_offset_secs(tzid: &str, unix_secs: i64) -> Option<i32> {
    let trimmed = tzid.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\0')
        || trimmed.contains('\\')
        || trimmed
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }

    let path = Path::new("/usr/share/zoneinfo").join(trimmed);
    let bytes = fs::read(path).ok()?;
    parse_tzif_offset_secs(&bytes, unix_secs)
}

#[derive(Clone, Copy)]
struct TzifHeader {
    version: u8,
    ttisutcnt: usize,
    ttisstdcnt: usize,
    leapcnt: usize,
    timecnt: usize,
    typecnt: usize,
    charcnt: usize,
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_be_i32(bytes: &[u8], offset: usize) -> Option<i32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_be_i64(bytes: &[u8], offset: usize) -> Option<i64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    Some(i64::from_be_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn parse_tzif_header(bytes: &[u8], offset: usize) -> Option<TzifHeader> {
    let hdr = bytes.get(offset..offset.checked_add(44)?)?;
    if &hdr[0..4] != b"TZif" {
        return None;
    }
    let version = hdr[4];
    Some(TzifHeader {
        version,
        ttisutcnt: read_be_u32(hdr, 20)? as usize,
        ttisstdcnt: read_be_u32(hdr, 24)? as usize,
        leapcnt: read_be_u32(hdr, 28)? as usize,
        timecnt: read_be_u32(hdr, 32)? as usize,
        typecnt: read_be_u32(hdr, 36)? as usize,
        charcnt: read_be_u32(hdr, 40)? as usize,
    })
}

fn parse_tzif_offset_secs(bytes: &[u8], unix_secs: i64) -> Option<i32> {
    let h1 = parse_tzif_header(bytes, 0)?;

    if matches!(h1.version, b'2' | b'3' | b'4') {
        let v1_data_len = h1
            .timecnt
            .checked_mul(5)?
            .checked_add(h1.typecnt.checked_mul(6)?)?
            .checked_add(h1.charcnt)?
            .checked_add(h1.leapcnt.checked_mul(8)?)?
            .checked_add(h1.ttisstdcnt)?
            .checked_add(h1.ttisutcnt)?;
        let h2_off = 44usize.checked_add(v1_data_len)?;
        let h2 = parse_tzif_header(bytes, h2_off)?;
        if !matches!(h2.version, b'2' | b'3' | b'4') || h2.typecnt == 0 {
            return None;
        }
        let data_off = h2_off.checked_add(44)?;
        return lookup_tzif_block(bytes, data_off, h2.timecnt, h2.typecnt, true, unix_secs);
    }

    if h1.version == 0 && h1.typecnt > 0 {
        return lookup_tzif_block(bytes, 44, h1.timecnt, h1.typecnt, false, unix_secs);
    }

    None
}

fn lookup_tzif_block(
    bytes: &[u8],
    data_off: usize,
    timecnt: usize,
    typecnt: usize,
    is_64bit: bool,
    unix_secs: i64,
) -> Option<i32> {
    let time_size = if is_64bit { 8usize } else { 4usize };
    let times_len = timecnt.checked_mul(time_size)?;
    let types_off = data_off.checked_add(times_len)?;
    let ttinfo_off = types_off.checked_add(timecnt)?;
    let ttinfo_len = typecnt.checked_mul(6)?;
    let end_off = ttinfo_off.checked_add(ttinfo_len)?;
    if bytes.len() < end_off {
        return None;
    }

    let first_utoff = read_be_i32(bytes, ttinfo_off)?;
    if timecnt == 0 {
        return Some(first_utoff);
    }

    let read_transition = |idx: usize| -> Option<i64> {
        let off = data_off.checked_add(idx.checked_mul(time_size)?)?;
        if is_64bit {
            read_be_i64(bytes, off)
        } else {
            read_be_i32(bytes, off).map(i64::from)
        }
    };

    let first_trans = read_transition(0)?;
    if unix_secs < first_trans {
        return Some(first_utoff);
    }

    let mut lo = 0usize;
    let mut hi = timecnt;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if read_transition(mid)? <= unix_secs {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let idx = lo.saturating_sub(1);
    let type_idx = *bytes.get(types_off.checked_add(idx)?)? as usize;
    if type_idx >= typecnt {
        return None;
    }
    read_be_i32(bytes, ttinfo_off.checked_add(type_idx.checked_mul(6)?)?)
}

fn unfold_ics_lines(ics_text: &str) -> Vec<String> {
    let text = ics_text.strip_prefix('\u{feff}').unwrap_or(ics_text);
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = line.strip_prefix(' ').or_else(|| line.strip_prefix('\t')) {
            if let Some(prev) = lines.last_mut() {
                prev.push_str(rest);
                continue;
            }
        }
        lines.push(line.to_string());
    }
    lines
}

struct ContentLine<'a> {
    name: String,
    params: Vec<(String, String)>,
    value: &'a str,
}

fn parse_content_line(line: &str) -> Option<ContentLine<'_>> {
    if line.trim().is_empty() {
        return None;
    }
    let mut in_quotes = false;
    let mut colon_idx = None;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ':' if !in_quotes => {
                colon_idx = Some(idx);
                break;
            }
            _ => {}
        }
    }
    let colon = colon_idx?;
    let prop_part = &line[..colon];
    let value = &line[colon + 1..];

    let mut segments = Vec::new();
    let mut start = 0usize;
    in_quotes = false;
    for (idx, ch) in prop_part.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                segments.push(&prop_part[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    segments.push(&prop_part[start..]);

    let name = segments.first()?.trim().to_ascii_uppercase();
    if name.is_empty() {
        return None;
    }

    let mut params = Vec::new();
    for seg in &segments[1..] {
        if let Some((k, v)) = seg.split_once('=') {
            let key = k.trim().to_ascii_uppercase();
            let v_trimmed = v.trim();
            let val = v_trimmed
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(v_trimmed)
                .to_string();
            params.push((key, val));
        }
    }

    Some(ContentLine { name, params, value })
}

fn find_param<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn unescape_ics_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') | Some('N') => out.push('\n'),
                Some(',') => out.push(','),
                Some(';') => out.push(';'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[derive(Clone, Debug)]
enum IcsTime {
    Date(CalendarDate),
    Utc { date: CalendarDate, sec_of_day: i64 },
    Zoned { date: CalendarDate, sec_of_day: i64, tzid: String },
    Floating { date: CalendarDate, sec_of_day: i64 },
}

impl IcsTime {
    fn wall_date(&self) -> CalendarDate {
        match *self {
            Self::Date(d)
            | Self::Utc { date: d, .. }
            | Self::Zoned { date: d, .. }
            | Self::Floating { date: d, .. } => d,
        }
    }

    fn is_all_day(&self) -> bool {
        matches!(self, Self::Date(_))
    }

    fn to_utc_unix(&self, local_utc_offset_secs: i32) -> i64 {
        match self {
            Self::Date(d) => {
                days_from_civil(d.year, d.month, d.day) * 86_400 - i64::from(local_utc_offset_secs)
            }
            Self::Utc { date, sec_of_day } => {
                days_from_civil(date.year, date.month, date.day) * 86_400 + *sec_of_day
            }
            Self::Zoned { date, sec_of_day, tzid } => {
                let wall_unix =
                    days_from_civil(date.year, date.month, date.day) * 86_400 + *sec_of_day;
                let off1 =
                    resolve_tzif_offset_secs(tzid, wall_unix).unwrap_or(local_utc_offset_secs);
                let off2 =
                    resolve_tzif_offset_secs(tzid, wall_unix - i64::from(off1)).unwrap_or(off1);
                wall_unix - i64::from(off2)
            }
            Self::Floating { date, sec_of_day } => {
                days_from_civil(date.year, date.month, date.day) * 86_400 + *sec_of_day
                    - i64::from(local_utc_offset_secs)
            }
        }
    }

    fn with_date(&self, date: CalendarDate) -> Self {
        match self {
            Self::Date(_) => Self::Date(date),
            Self::Utc { sec_of_day, .. } => Self::Utc { date, sec_of_day: *sec_of_day },
            Self::Zoned { sec_of_day, tzid, .. } => {
                Self::Zoned { date, sec_of_day: *sec_of_day, tzid: tzid.clone() }
            }
            Self::Floating { sec_of_day, .. } => Self::Floating { date, sec_of_day: *sec_of_day },
        }
    }
}

fn parse_4_digits(s: &str) -> Option<i32> {
    if s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse::<i32>().ok()
    } else {
        None
    }
}

fn parse_2_digits(s: &str) -> Option<u8> {
    if s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse::<u8>().ok()
    } else {
        None
    }
}

fn parse_ymd(s: &str) -> Option<CalendarDate> {
    if s.len() != 8 || !s.is_ascii() {
        return None;
    }
    let year = parse_4_digits(&s[0..4])?;
    let month = parse_2_digits(&s[4..6])?;
    let day = parse_2_digits(&s[6..8])?;
    if !(1..=12).contains(&month) {
        return None;
    }
    let max_d = days_in_month(year, month);
    if day < 1 || day > max_d {
        return None;
    }
    Some(CalendarDate { year, month, day })
}

fn parse_ics_datetime(value: &str, params: &[(String, String)]) -> Option<IcsTime> {
    let v = value.trim();
    let value_type = find_param(params, "VALUE");
    if value_type.is_some_and(|t| t.eq_ignore_ascii_case("DATE"))
        || (v.len() == 8 && !v.contains('T'))
    {
        let date = parse_ymd(v)?;
        return Some(IcsTime::Date(date));
    }

    if v.len() < 15 || !v.is_ascii() || v.as_bytes()[8] != b'T' {
        return None;
    }
    let date = parse_ymd(&v[0..8])?;
    let hour = parse_2_digits(&v[9..11])?;
    let minute = parse_2_digits(&v[11..13])?;
    let second = parse_2_digits(&v[13..15])?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let sec_of_day = i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second.min(59));

    let rest = &v[15..];
    if rest.eq_ignore_ascii_case("Z") {
        return Some(IcsTime::Utc { date, sec_of_day });
    }
    if !rest.is_empty() {
        return None;
    }

    if let Some(tzid) = find_param(params, "TZID") {
        let clean = tzid
            .trim()
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(tzid.trim());
        if !clean.is_empty() {
            return Some(IcsTime::Zoned { date, sec_of_day, tzid: clean.to_string() });
        }
    }

    Some(IcsTime::Floating { date, sec_of_day })
}

fn parse_ics_duration_secs(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') {
        return None;
    }
    let s = s.strip_prefix('+').unwrap_or(s);
    let body = s.strip_prefix('P').or_else(|| s.strip_prefix('p'))?;
    if body.is_empty() {
        return None;
    }

    let (date_part, time_part) = match body.find(['T', 't']) {
        Some(idx) => (&body[..idx], Some(&body[idx + 1..])),
        None => (body, None),
    };

    let mut total_secs: i64 = 0;
    let mut parsed_any = false;

    if !date_part.is_empty() {
        let mut num_buf = String::new();
        for ch in date_part.chars() {
            if ch.is_ascii_digit() {
                num_buf.push(ch);
            } else {
                let n: i64 = num_buf.parse().ok()?;
                num_buf.clear();
                match ch.to_ascii_uppercase() {
                    'W' => total_secs = total_secs.checked_add(n.checked_mul(7 * 86_400)?)?,
                    'D' => total_secs = total_secs.checked_add(n.checked_mul(86_400)?)?,
                    _ => return None,
                }
                parsed_any = true;
            }
        }
        if !num_buf.is_empty() {
            return None;
        }
    }

    if let Some(tp) = time_part {
        if tp.is_empty() {
            return None;
        }
        let mut num_buf = String::new();
        for ch in tp.chars() {
            if ch.is_ascii_digit() {
                num_buf.push(ch);
            } else {
                let n: i64 = num_buf.parse().ok()?;
                num_buf.clear();
                match ch.to_ascii_uppercase() {
                    'H' => total_secs = total_secs.checked_add(n.checked_mul(3600)?)?,
                    'M' => total_secs = total_secs.checked_add(n.checked_mul(60)?)?,
                    'S' => total_secs = total_secs.checked_add(n)?,
                    _ => return None,
                }
                parsed_any = true;
            }
        }
        if !num_buf.is_empty() {
            return None;
        }
    }

    parsed_any.then_some(total_secs)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Freq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ByDaySpec {
    ord: Option<i8>,
    weekday_mon0: u8,
}

#[derive(Clone, Debug)]
enum UntilBound {
    Date(CalendarDate),
    UtcUnix(i64),
    FloatingUnix(i64),
}

#[derive(Clone, Debug)]
struct RRule {
    freq: Freq,
    interval: u32,
    count: Option<u32>,
    until: Option<UntilBound>,
    byday: Vec<ByDaySpec>,
    bymonthday: Vec<i8>,
    bymonth: Vec<u8>,
    wkst_mon0: u8,
}

fn parse_weekday_code(code: &str) -> Option<u8> {
    match code.to_ascii_uppercase().as_str() {
        "MO" => Some(0),
        "TU" => Some(1),
        "WE" => Some(2),
        "TH" => Some(3),
        "FR" => Some(4),
        "SA" => Some(5),
        "SU" => Some(6),
        _ => None,
    }
}

fn parse_byday_token(token: &str) -> Option<ByDaySpec> {
    let t = token.trim();
    if t.len() < 2 {
        return None;
    }
    let split = t.len() - 2;
    let wd = parse_weekday_code(&t[split..])?;
    let ord = if split == 0 {
        None
    } else {
        let n = t[..split].parse::<i8>().ok()?;
        if n == 0 {
            return None;
        }
        Some(n)
    };
    Some(ByDaySpec { ord, weekday_mon0: wd })
}

fn parse_rrule(raw: &str, dtstart_tzid: Option<&str>, local_utc_offset_secs: i32) -> Option<RRule> {
    let mut freq = None;
    let mut interval = 1u32;
    let mut count = None;
    let mut until = None;
    let mut byday = Vec::new();
    let mut bymonthday = Vec::new();
    let mut bymonth = Vec::new();
    let mut wkst_mon0 = 0u8;

    for part in raw.trim().split(';') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = part.split_once('=')?;
        let key = k.trim().to_ascii_uppercase();
        let val = v.trim();
        match key.as_str() {
            "FREQ" => {
                freq = match val.to_ascii_uppercase().as_str() {
                    "DAILY" => Some(Freq::Daily),
                    "WEEKLY" => Some(Freq::Weekly),
                    "MONTHLY" => Some(Freq::Monthly),
                    "YEARLY" => Some(Freq::Yearly),
                    _ => return None,
                };
            }
            "INTERVAL" => {
                interval = val.parse::<u32>().ok().filter(|&n| n >= 1).unwrap_or(1);
            }
            "COUNT" => {
                count = Some(val.parse::<u32>().ok()?);
            }
            "UNTIL" => {
                let fake_params = dtstart_tzid
                    .map(|tz| vec![("TZID".to_string(), tz.to_string())])
                    .unwrap_or_default();
                let parsed = if val.ends_with('Z') || val.ends_with('z') {
                    parse_ics_datetime(val, &[])?
                } else {
                    parse_ics_datetime(val, &fake_params)?
                };
                until = Some(match parsed {
                    IcsTime::Date(d) => UntilBound::Date(d),
                    IcsTime::Utc { .. } | IcsTime::Zoned { .. } => {
                        UntilBound::UtcUnix(parsed.to_utc_unix(local_utc_offset_secs))
                    }
                    IcsTime::Floating { date, sec_of_day } => UntilBound::FloatingUnix(
                        days_from_civil(date.year, date.month, date.day) * 86_400 + sec_of_day,
                    ),
                });
            }
            "BYDAY" => {
                for tok in val.split(',') {
                    if let Some(spec) = parse_byday_token(tok) {
                        byday.push(spec);
                    }
                }
            }
            "BYMONTHDAY" => {
                for tok in val.split(',') {
                    if let Ok(n) = tok.trim().parse::<i8>() {
                        if (-31..=31).contains(&n) && n != 0 {
                            bymonthday.push(n);
                        }
                    }
                }
            }
            "BYMONTH" => {
                for tok in val.split(',') {
                    if let Ok(m) = tok.trim().parse::<u8>() {
                        if (1..=12).contains(&m) {
                            bymonth.push(m);
                        }
                    }
                }
            }
            "WKST" => {
                if let Some(wd) = parse_weekday_code(val) {
                    wkst_mon0 = wd;
                }
            }
            _ => {}
        }
    }

    Some(RRule {
        freq: freq?,
        interval,
        count,
        until,
        byday,
        bymonthday,
        bymonth,
        wkst_mon0,
    })
}

struct RawVEvent {
    uid: String,
    summary: String,
    location: Option<String>,
    cancelled: bool,
    dtstart: Option<IcsTime>,
    dtend: Option<IcsTime>,
    duration_secs: Option<i64>,
    rrule: Option<String>,
    exdates: Vec<IcsTime>,
}

impl RawVEvent {
    fn new() -> Self {
        Self {
            uid: String::new(),
            summary: String::new(),
            location: None,
            cancelled: false,
            dtstart: None,
            dtend: None,
            duration_secs: None,
            rrule: None,
            exdates: Vec::new(),
        }
    }
}

fn month_days_for_rule(year: i32, month: u8, rrule: &RRule, default_day: u8) -> Vec<u8> {
    let dim = days_in_month(year, month);
    if dim == 0 {
        return Vec::new();
    }

    let mut days = Vec::new();
    if !rrule.bymonthday.is_empty() {
        for &d in &rrule.bymonthday {
            let resolved = if d > 0 { i32::from(d) } else { i32::from(dim) + 1 + i32::from(d) };
            if (1..=i32::from(dim)).contains(&resolved) {
                days.push(resolved as u8);
            }
        }
    } else if !rrule.byday.is_empty() {
        for spec in &rrule.byday {
            let matching: Vec<u8> = (1..=dim)
                .filter(|&day| weekday_mon0(CalendarDate { year, month, day }) == spec.weekday_mon0)
                .collect();
            match spec.ord {
                None => days.extend(matching),
                Some(ord) if ord > 0 => {
                    if let Some(&day) = matching.get((ord - 1) as usize) {
                        days.push(day);
                    }
                }
                Some(ord) => {
                    let back = (-ord) as usize;
                    if back >= 1 && back <= matching.len() {
                        days.push(matching[matching.len() - back]);
                    }
                }
            }
        }
    } else if default_day >= 1 && default_day <= dim {
        days.push(default_day);
    }

    days.sort_unstable();
    days.dedup();
    days
}

fn within_until(
    occ_time: &IcsTime,
    until: Option<&UntilBound>,
    local_utc_offset_secs: i32,
) -> bool {
    let Some(bound) = until else {
        return true;
    };
    match bound {
        UntilBound::Date(until_d) => occ_time.wall_date() <= *until_d,
        UntilBound::UtcUnix(until_u) => occ_time.to_utc_unix(local_utc_offset_secs) <= *until_u,
        UntilBound::FloatingUnix(until_f) => match occ_time {
            IcsTime::Date(d) => days_from_civil(d.year, d.month, d.day) * 86_400 <= *until_f,
            IcsTime::Floating { date, sec_of_day }
            | IcsTime::Utc { date, sec_of_day }
            | IcsTime::Zoned { date, sec_of_day, .. } => {
                days_from_civil(date.year, date.month, date.day) * 86_400 + *sec_of_day <= *until_f
            }
        },
    }
}

fn expand_rrule_dates(
    dtstart: &IcsTime,
    rrule: &RRule,
    search_start: CalendarDate,
    search_end: CalendarDate,
    local_utc_offset_secs: i32,
) -> Vec<CalendarDate> {
    let start_date = dtstart.wall_date();
    let start_days = days_from_civil(start_date.year, start_date.month, start_date.day);
    let search_start_days =
        days_from_civil(search_start.year, search_start.month, search_start.day);
    let search_end_days = days_from_civil(search_end.year, search_end.month, search_end.day);
    let interval = i64::from(rrule.interval.max(1));

    let mut out = Vec::new();
    let mut emitted_count = 0u32;

    if let Some(0) = rrule.count {
        return out;
    }

    let can_fast_forward = rrule.count.is_none() && start_days < search_start_days;

    match rrule.freq {
        Freq::Daily => {
            let mut cur_days = if can_fast_forward {
                let steps = (search_start_days - start_days) / interval;
                start_days + steps * interval
            } else {
                start_days
            };

            for _ in 0..MAX_RRULE_ITERATIONS {
                if cur_days > search_end_days {
                    break;
                }
                let date = civil_from_days(cur_days);
                let occ_time = dtstart.with_date(date);
                if !within_until(&occ_time, rrule.until.as_ref(), local_utc_offset_secs) {
                    break;
                }
                if cur_days >= search_start_days {
                    out.push(date);
                }
                emitted_count += 1;
                if rrule.count.is_some_and(|c| emitted_count >= c) {
                    break;
                }
                cur_days += interval;
            }
        }
        Freq::Weekly => {
            let mut allowed_days: [bool; 7] = [false; 7];
            if rrule.byday.is_empty() {
                allowed_days[usize::from(weekday_mon0(start_date))] = true;
            } else {
                for spec in &rrule.byday {
                    allowed_days[usize::from(spec.weekday_mon0)] = true;
                }
            }

            let wkst = i64::from(rrule.wkst_mon0);
            let week_base_of = |d: i64| -> i64 {
                let wd = (d + 3).rem_euclid(7);
                d - (wd - wkst).rem_euclid(7)
            };
            let dt_week_base = week_base_of(start_days);
            let mut cur_week_base = if can_fast_forward {
                let target_week_base = week_base_of(search_start_days);
                let week_diff = (target_week_base - dt_week_base) / 7;
                let steps = (week_diff / interval).max(0);
                dt_week_base + steps * 7 * interval
            } else {
                dt_week_base
            };

            let mut iterations = 0usize;
            'weekly: while iterations < MAX_RRULE_ITERATIONS {
                iterations += 1;
                if cur_week_base > search_end_days {
                    break;
                }
                for offset in 0..7i64 {
                    let cand_days = cur_week_base + offset;
                    if cand_days < start_days {
                        continue;
                    }
                    if cand_days > search_end_days {
                        break 'weekly;
                    }
                    let wd = (cand_days + 3).rem_euclid(7) as usize;
                    if !allowed_days[wd] {
                        continue;
                    }
                    let date = civil_from_days(cand_days);
                    let occ_time = dtstart.with_date(date);
                    if !within_until(&occ_time, rrule.until.as_ref(), local_utc_offset_secs) {
                        break 'weekly;
                    }
                    if cand_days >= search_start_days {
                        out.push(date);
                    }
                    emitted_count += 1;
                    if rrule.count.is_some_and(|c| emitted_count >= c) {
                        break 'weekly;
                    }
                }
                cur_week_base += 7 * interval;
            }
        }
        Freq::Monthly => {
            let start_m = i64::from(start_date.year) * 12 + i64::from(start_date.month - 1);
            let mut cur_m = if can_fast_forward {
                let target_m =
                    i64::from(search_start.year) * 12 + i64::from(search_start.month - 1);
                let steps = ((target_m - start_m) / interval).max(0);
                start_m + steps * interval
            } else {
                start_m
            };

            let mut iterations = 0usize;
            'monthly: while iterations < MAX_RRULE_ITERATIONS {
                iterations += 1;
                let year = cur_m.div_euclid(12) as i32;
                let month = (cur_m.rem_euclid(12) + 1) as u8;
                let first_of_month = days_from_civil(year, month, 1);
                if first_of_month > search_end_days {
                    break;
                }
                for day in month_days_for_rule(year, month, rrule, start_date.day) {
                    let date = CalendarDate { year, month, day };
                    let cand_days = days_from_civil(year, month, day);
                    if cand_days < start_days {
                        continue;
                    }
                    if cand_days > search_end_days {
                        break 'monthly;
                    }
                    let occ_time = dtstart.with_date(date);
                    if !within_until(&occ_time, rrule.until.as_ref(), local_utc_offset_secs) {
                        break 'monthly;
                    }
                    if cand_days >= search_start_days {
                        out.push(date);
                    }
                    emitted_count += 1;
                    if rrule.count.is_some_and(|c| emitted_count >= c) {
                        break 'monthly;
                    }
                }
                cur_m += interval;
            }
        }
        Freq::Yearly => {
            let mut months = if rrule.bymonth.is_empty() {
                vec![start_date.month]
            } else {
                rrule.bymonth.clone()
            };
            months.sort_unstable();
            months.dedup();

            let mut cur_year = if can_fast_forward && search_start.year > start_date.year {
                let steps = i64::from(search_start.year - start_date.year) / interval;
                start_date.year + (steps * interval) as i32
            } else {
                start_date.year
            };

            let mut iterations = 0usize;
            'yearly: while iterations < MAX_RRULE_ITERATIONS {
                iterations += 1;
                if days_from_civil(cur_year, 1, 1) > search_end_days {
                    break;
                }
                for &month in &months {
                    for day in month_days_for_rule(cur_year, month, rrule, start_date.day) {
                        let date = CalendarDate { year: cur_year, month, day };
                        let cand_days = days_from_civil(cur_year, month, day);
                        if cand_days < start_days {
                            continue;
                        }
                        if cand_days > search_end_days {
                            break 'yearly;
                        }
                        let occ_time = dtstart.with_date(date);
                        if !within_until(&occ_time, rrule.until.as_ref(), local_utc_offset_secs) {
                            break 'yearly;
                        }
                        if cand_days >= search_start_days {
                            out.push(date);
                        }
                        emitted_count += 1;
                        if rrule.count.is_some_and(|c| emitted_count >= c) {
                            break 'yearly;
                        }
                    }
                }
                let Some(next_y) = cur_year.checked_add(interval as i32) else {
                    break;
                };
                cur_year = next_y;
            }
        }
    }

    out
}

/// Expands all non-cancelled `VEVENT`s in `ics_text` whose occurrences intersect
/// `[window_start, window_end]` (inclusive) into local-time `AgendaEvent`s.
pub fn parse_ics_window(
    ics_text: &str,
    source_label: &str,
    window_start: CalendarDate,
    window_end: CalendarDate,
    local_utc_offset_secs: i32,
) -> Vec<AgendaEvent> {
    if window_end < window_start {
        return Vec::new();
    }

    let unfolded = unfold_ics_lines(ics_text);
    let mut cal_name: Option<String> = None;
    let mut events = Vec::new();
    let mut in_vevent = false;
    let mut subcomponent_depth = 0usize;
    let mut current = RawVEvent::new();

    for line in &unfolded {
        let Some(cl) = parse_content_line(line) else {
            continue;
        };

        if !in_vevent {
            match cl.name.as_str() {
                "X-WR-CALNAME" => {
                    let unescaped = unescape_ics_text(cl.value).trim().to_string();
                    if !unescaped.is_empty() {
                        cal_name = Some(unescaped);
                    }
                }
                "BEGIN" if cl.value.trim().eq_ignore_ascii_case("VEVENT") => {
                    in_vevent = true;
                    subcomponent_depth = 0;
                    current = RawVEvent::new();
                }
                _ => {}
            }
            continue;
        }

        if cl.name == "BEGIN" {
            subcomponent_depth += 1;
            continue;
        }
        if cl.name == "END" {
            if subcomponent_depth > 0 {
                subcomponent_depth -= 1;
                continue;
            }
            if cl.value.trim().eq_ignore_ascii_case("VEVENT") {
                in_vevent = false;
                events.push(std::mem::replace(&mut current, RawVEvent::new()));
            }
            continue;
        }

        if subcomponent_depth > 0 {
            continue;
        }

        match cl.name.as_str() {
            "UID" => current.uid = unescape_ics_text(cl.value).trim().to_string(),
            "SUMMARY" => current.summary = unescape_ics_text(cl.value).trim().to_string(),
            "LOCATION" => {
                let loc = unescape_ics_text(cl.value).trim().to_string();
                current.location = if loc.is_empty() { None } else { Some(loc) };
            }
            "STATUS" => {
                if cl.value.trim().eq_ignore_ascii_case("CANCELLED") {
                    current.cancelled = true;
                }
            }
            "DTSTART" => {
                current.dtstart = parse_ics_datetime(cl.value, &cl.params);
            }
            "DTEND" => {
                current.dtend = parse_ics_datetime(cl.value, &cl.params);
            }
            "DURATION" => {
                current.duration_secs = parse_ics_duration_secs(cl.value);
            }
            "RRULE" => {
                current.rrule = Some(cl.value.trim().to_string());
            }
            "EXDATE" => {
                for item in cl.value.split(',') {
                    if let Some(ex) = parse_ics_datetime(item, &cl.params) {
                        current.exdates.push(ex);
                    }
                }
            }
            _ => {}
        }
    }

    let resolved_label = cal_name.unwrap_or_else(|| source_label.to_string());
    let win_start_days = days_from_civil(window_start.year, window_start.month, window_start.day);
    let win_end_days = days_from_civil(window_end.year, window_end.month, window_end.day);
    let mut out = Vec::new();

    for ev in events {
        if ev.cancelled {
            continue;
        }
        let Some(dtstart) = ev.dtstart else {
            continue;
        };

        let summary = if ev.summary.is_empty() { "(No title)".to_string() } else { ev.summary };

        let (all_day_span_days, timed_duration_secs, has_end) = if dtstart.is_all_day() {
            let start_d = dtstart.wall_date();
            let start_days = days_from_civil(start_d.year, start_d.month, start_d.day);
            let span = if let Some(ref dtend) = ev.dtend {
                let end_d = dtend.wall_date();
                let end_days = days_from_civil(end_d.year, end_d.month, end_d.day);
                (end_days - start_days).max(1)
            } else if let Some(dur_secs) = ev.duration_secs {
                (dur_secs / 86_400).max(1)
            } else {
                1
            };
            (span.min(3660), 0i64, ev.dtend.is_some() || ev.duration_secs.is_some())
        } else if let Some(ref dtend) = ev.dtend {
            let start_u = dtstart.to_utc_unix(local_utc_offset_secs);
            let end_u = dtend.to_utc_unix(local_utc_offset_secs);
            (1, (end_u - start_u).max(0), true)
        } else if let Some(dur_secs) = ev.duration_secs {
            (1, dur_secs.max(0), true)
        } else {
            (1, 0, false)
        };

        let mut ex_dates = HashSet::new();
        let mut ex_utc = HashSet::new();
        for ex in &ev.exdates {
            if ex.is_all_day() || dtstart.is_all_day() {
                ex_dates.insert(ex.wall_date());
            } else {
                ex_utc.insert(ex.to_utc_unix(local_utc_offset_secs));
            }
        }

        let dtstart_tzid = match &dtstart {
            IcsTime::Zoned { tzid, .. } => Some(tzid.as_str()),
            _ => None,
        };

        let occ_dates = if let Some(ref raw_rrule) = ev.rrule {
            if let Some(rrule) = parse_rrule(raw_rrule, dtstart_tzid, local_utc_offset_secs) {
                let lookback_days = if dtstart.is_all_day() {
                    all_day_span_days
                } else {
                    (timed_duration_secs / 86_400) + 2
                }
                .clamp(1, 3660);
                let search_start = civil_from_days(win_start_days - lookback_days);
                let search_end = civil_from_days(win_end_days + 1);
                expand_rrule_dates(
                    &dtstart,
                    &rrule,
                    search_start,
                    search_end,
                    local_utc_offset_secs,
                )
            } else {
                vec![dtstart.wall_date()]
            }
        } else {
            vec![dtstart.wall_date()]
        };

        for occ_date in occ_dates {
            if ex_dates.contains(&occ_date) {
                continue;
            }

            if dtstart.is_all_day() {
                let occ_start_days = days_from_civil(occ_date.year, occ_date.month, occ_date.day);
                let occ_last_days = occ_start_days + all_day_span_days - 1;
                let clamped_start = occ_start_days.max(win_start_days);
                let clamped_end = occ_last_days.min(win_end_days);
                for day_num in clamped_start..=clamped_end {
                    out.push(AgendaEvent {
                        uid: ev.uid.clone(),
                        summary: summary.clone(),
                        location: ev.location.clone(),
                        date: civil_from_days(day_num),
                        start_minute: None,
                        end_minute: None,
                        source_label: resolved_label.clone(),
                    });
                }
            } else {
                let occ_time = dtstart.with_date(occ_date);
                let occ_utc = occ_time.to_utc_unix(local_utc_offset_secs);
                if ex_utc.contains(&occ_utc) {
                    continue;
                }

                let local_start = occ_utc + i64::from(local_utc_offset_secs);
                let start_day = local_start.div_euclid(86_400);
                let start_min = (local_start.rem_euclid(86_400) / 60) as u16;

                if timed_duration_secs == 0 {
                    if (win_start_days..=win_end_days).contains(&start_day) {
                        out.push(AgendaEvent {
                            uid: ev.uid.clone(),
                            summary: summary.clone(),
                            location: ev.location.clone(),
                            date: civil_from_days(start_day),
                            start_minute: Some(start_min),
                            end_minute: if has_end { Some(start_min) } else { None },
                            source_label: resolved_label.clone(),
                        });
                    }
                    continue;
                }

                let local_end = local_start + timed_duration_secs;
                let end_day_raw = local_end.div_euclid(86_400);
                let end_sec_of_day = local_end.rem_euclid(86_400);
                let ends_at_subsequent_midnight = end_sec_of_day == 0 && end_day_raw > start_day;
                let last_day =
                    if ends_at_subsequent_midnight { end_day_raw - 1 } else { end_day_raw };

                let clamped_start = start_day.max(win_start_days);
                let clamped_end = last_day.min(win_end_days);
                for day_num in clamped_start..=clamped_end {
                    let s_min = if day_num == start_day { start_min } else { 0 };
                    let e_min = if day_num == last_day {
                        if ends_at_subsequent_midnight {
                            1440
                        } else {
                            (end_sec_of_day / 60) as u16
                        }
                    } else {
                        1440
                    };
                    out.push(AgendaEvent {
                        uid: ev.uid.clone(),
                        summary: summary.clone(),
                        location: ev.location.clone(),
                        date: civil_from_days(day_num),
                        start_minute: Some(s_min),
                        end_minute: Some(e_min),
                        source_label: resolved_label.clone(),
                    });
                }
            }
        }
    }

    out.sort_by(|a, b| {
        (a.date, a.start_minute.is_some(), a.start_minute, &a.summary).cmp(&(
            b.date,
            b.start_minute.is_some(),
            b.start_minute,
            &b.summary,
        ))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(year: i32, month: u8, day: u8) -> CalendarDate {
        CalendarDate { year, month, day }
    }

    #[test]
    fn parse_ics_handles_unfolding_all_day_utc_tzid_and_rrule_exdate() {
        let ics = concat!(
            "BEGIN:VCALENDAR\r\n",
            "VERSION:2.0\r\n",
            "X-WR-CALNAME:Work\\, Team\r\n",
            // Multi-day exclusive DTEND all-day event with folded summary and VALARM trap
            "BEGIN:VEVENT\r\n",
            "UID:all-day-1\r\n",
            "DTSTART;VALUE=DATE:20260402\r\n",
            "DTEND;VALUE=DATE:20260404\r\n",
            "SUMMARY:Offsite\\; Planning\r\n",
            "  Session\r\n",
            "LOCATION:Room\\, 4B\r\n",
            "BEGIN:VALARM\r\n",
            "ACTION:DISPLAY\r\n",
            "SUMMARY:Alarm Summary Should Be Ignored\r\n",
            "DURATION:PT15M\r\n",
            "END:VALARM\r\n",
            "END:VEVENT\r\n",
            // UTC event converted to local UTC+2 (7200s): 2026-04-05 08:30Z -> 10:30..11:45 local
            "BEGIN:VEVENT\r\n",
            "UID:utc-1\r\n",
            "DTSTART:20260405T083000Z\r\n",
            "DURATION:PT1H15M\r\n",
            "SUMMARY:UTC Sync\r\n",
            "END:VEVENT\r\n",
            // TZID=America/New_York event in July (EDT = UTC-4), converted to local UTC+2 -> +6h
            "BEGIN:VEVENT\r\n",
            "UID:ny-1\r\n",
            "DTSTART;TZID=\"America/New_York\":20260715T090000\r\n",
            "DTEND;TZID=\"America/New_York\":20260715T100000\r\n",
            "SUMMARY:NY Call\r\n",
            "END:VEVENT\r\n",
            // Timed event ending at exact local midnight: must not spill onto 2026-04-07
            "BEGIN:VEVENT\r\n",
            "UID:midnight-1\r\n",
            "DTSTART:20260406T220000\r\n",
            "DTEND:20260407T000000\r\n",
            "SUMMARY:Late Deploy\r\n",
            "END:VEVENT\r\n",
            // Cancelled event: must be ignored
            "BEGIN:VEVENT\r\n",
            "UID:cancelled-1\r\n",
            "DTSTART;VALUE=DATE:20260405\r\n",
            "SUMMARY:Cancelled Event\r\n",
            "STATUS:CANCELLED\r\n",
            "END:VEVENT\r\n",
            // Old daily RRULE starting in 2020 (no COUNT) -> must fast-forward into April 2026
            // with EXDATE skipping 2026-04-11
            "BEGIN:VEVENT\r\n",
            "UID:daily-old\r\n",
            "DTSTART:20200101T080000\r\n",
            "DURATION:PT30M\r\n",
            "RRULE:FREQ=DAILY;INTERVAL=2\r\n",
            "EXDATE:20260411T080000\r\n",
            "SUMMARY:Odd Day Standup\r\n",
            "END:VEVENT\r\n",
            // Weekly RRULE with BYDAY + COUNT
            "BEGIN:VEVENT\r\n",
            "UID:weekly-1\r\n",
            "DTSTART:20260401T140000\r\n",
            "RRULE:FREQ=WEEKLY;BYDAY=MO,WE;COUNT=3\r\n",
            "SUMMARY:MW Sync\r\n",
            "END:VEVENT\r\n",
            // Monthly RRULE with BYMONTHDAY=-1
            "BEGIN:VEVENT\r\n",
            "UID:monthly-last\r\n",
            "DTSTART;VALUE=DATE:20260131\r\n",
            "RRULE:FREQ=MONTHLY;BYMONTHDAY=-1\r\n",
            "SUMMARY:Month Close\r\n",
            "END:VEVENT\r\n",
            "END:VCALENDAR\r\n"
        );

        let april = parse_ics_window(ics, "fallback", d(2026, 4, 1), d(2026, 4, 30), 7200);

        // Exclusive DTEND: 2026-04-02 .. 2026-04-04 -> April 2 and April 3 only.
        let offsite: Vec<_> = april.iter().filter(|e| e.uid == "all-day-1").collect();
        assert_eq!(offsite.len(), 2);
        assert_eq!(offsite[0].date, d(2026, 4, 2));
        assert_eq!(offsite[1].date, d(2026, 4, 3));
        assert_eq!(offsite[0].start_minute, None);
        assert_eq!(offsite[0].summary, "Offsite; Planning Session");
        assert_eq!(offsite[0].location.as_deref(), Some("Room, 4B"));
        assert_eq!(offsite[0].source_label, "Work, Team");

        // UTC 08:30Z + 7200s = 10:30 .. 11:45
        let utc_ev = april.iter().find(|e| e.uid == "utc-1").expect("utc event");
        assert_eq!(utc_ev.date, d(2026, 4, 5));
        assert_eq!(utc_ev.start_minute, Some(10 * 60 + 30));
        assert_eq!(utc_ev.end_minute, Some(11 * 60 + 45));

        // Midnight end: only on April 6, 22:00..24:00 (no spill onto April 7)
        let midnight: Vec<_> = april.iter().filter(|e| e.uid == "midnight-1").collect();
        assert_eq!(midnight.len(), 1);
        assert_eq!(midnight[0].date, d(2026, 4, 6));
        assert_eq!(midnight[0].start_minute, Some(22 * 60));
        assert_eq!(midnight[0].end_minute, Some(1440));

        // Cancelled event must be absent
        assert!(!april.iter().any(|e| e.uid == "cancelled-1"));

        // Daily interval=2 from 2020-01-01 -> 2026-04-01 is 2282 days (even) -> April 1, 3, 5, ...,
        // with 2026-04-11 excluded by EXDATE.
        let daily_dates: Vec<_> = april
            .iter()
            .filter(|e| e.uid == "daily-old")
            .map(|e| e.date)
            .collect();
        assert!(daily_dates.contains(&d(2026, 4, 1)));
        assert!(daily_dates.contains(&d(2026, 4, 9)));
        assert!(!daily_dates.contains(&d(2026, 4, 11)));
        assert!(daily_dates.contains(&d(2026, 4, 13)));
        assert_eq!(daily_dates.len(), 14);

        // Weekly BYDAY=MO,WE COUNT=3 starting Wed 2026-04-01 -> Apr 1 (Wed), Apr 6 (Mon), Apr 8 (Wed)
        let weekly_dates: Vec<_> = april
            .iter()
            .filter(|e| e.uid == "weekly-1")
            .map(|e| e.date)
            .collect();
        assert_eq!(weekly_dates, vec![d(2026, 4, 1), d(2026, 4, 6), d(2026, 4, 8)]);

        // Monthly BYMONTHDAY=-1 -> Apr 30
        let monthly_dates: Vec<_> = april
            .iter()
            .filter(|e| e.uid == "monthly-last")
            .map(|e| e.date)
            .collect();
        assert_eq!(monthly_dates, vec![d(2026, 4, 30)]);

        // TZID=America/New_York in July (UTC-4 -> UTC+2 = +6h -> 15:00..16:00)
        let july = parse_ics_window(ics, "fallback", d(2026, 7, 1), d(2026, 7, 31), 7200);
        let ny_ev = july.iter().find(|e| e.uid == "ny-1").expect("ny event");
        assert_eq!(ny_ev.date, d(2026, 7, 15));
        assert_eq!(ny_ev.start_minute, Some(15 * 60));
        assert_eq!(ny_ev.end_minute, Some(16 * 60));
    }

    #[test]
    fn resolve_tzif_offset_reads_utc_and_rejects_traversal() {
        assert_eq!(resolve_tzif_offset_secs("UTC", 1_700_000_000), Some(0));
        // America/New_York: EST (-5h) in Jan, EDT (-4h) in Jul
        assert_eq!(resolve_tzif_offset_secs("America/New_York", 1_768_478_400), Some(-18_000));
        assert_eq!(resolve_tzif_offset_secs("America/New_York", 1_784_116_800), Some(-14_400));

        assert_eq!(resolve_tzif_offset_secs("", 1_700_000_000), None);
        assert_eq!(resolve_tzif_offset_secs("../etc/passwd", 1_700_000_000), None);
        assert_eq!(resolve_tzif_offset_secs("America/../../etc/passwd", 1_700_000_000), None);
        assert_eq!(resolve_tzif_offset_secs("/usr/share/zoneinfo/UTC", 1_700_000_000), None);
        assert_eq!(resolve_tzif_offset_secs("NoSuch/Zone", 1_700_000_000), None);
    }
}
