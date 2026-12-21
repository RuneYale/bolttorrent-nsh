//! Locale-aware numbers, binary byte sizes, speeds, ratios, percents, durations, and timestamps
//! for `En`, `Ru`, and `ZhCn`.

use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Datelike as _, Local, NaiveDate, TimeZone as _, Timelike as _};

pub use crate::i18n::{count, count_in};
use crate::i18n::{Lang, lang, tr};

/// No-break space keeping a number attached to its unit (`4.2\u{a0}GB`).
pub const NB: char = '\u{a0}';

const UNITS_EN: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
const UNITS_RU: [&str; 6] = ["Б", "КБ", "МБ", "ГБ", "ТБ", "ПБ"];

const MONTHS_EN: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTHS_RU: [&str; 12] = [
    "янв", "фев", "мар", "апр", "мая", "июн", "июл", "авг", "сен", "окт", "ноя", "дек",
];
const MONTHS_ZH: [&str; 12] = [
    "1月", "2月", "3月", "4月", "5月", "6月", "7月", "8月", "9月", "10月", "11月", "12月",
];

const WEEKDAYS_EN: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const WEEKDAYS_RU: [&str; 7] = ["вс", "пн", "вт", "ср", "чт", "пт", "сб"];
const WEEKDAYS_ZH: [&str; 7] = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];

fn months_in(l: Lang) -> &'static [&'static str; 12] {
    match l {
        Lang::En => &MONTHS_EN,
        Lang::Ru => &MONTHS_RU,
        Lang::ZhCn => &MONTHS_ZH,
    }
}

fn weekdays_in(l: Lang) -> &'static [&'static str; 7] {
    match l {
        Lang::En => &WEEKDAYS_EN,
        Lang::Ru => &WEEKDAYS_RU,
        Lang::ZhCn => &WEEKDAYS_ZH,
    }
}

/// JS `Number.prototype.toFixed`-compatible half-up rounding.
fn to_fixed(v: f64, digits: usize) -> String {
    const MORE: usize = 25;
    let exact = format!("{:.*}", digits + MORE, v);
    let tail = &exact[exact.len() - MORE..];
    if v.is_finite() && tail.starts_with('5') && tail[1..].bytes().all(|b| b == b'0') {
        let step = 10f64.powi(-(digits as i32));
        return format!("{:.*}", digits, v + step / 2.0);
    }
    format!("{:.*}", digits, v)
}

fn num_in(l: Lang, v: f64, digits: usize) -> String {
    let s = to_fixed(v, digits);
    match l {
        Lang::Ru => s.replace('.', ","),
        Lang::En | Lang::ZhCn => s,
    }
}

/// Thousands-grouped integer (`34,000` in En/ZhCn, `34\u{a0}000` in Ru).
pub fn grouped_in(l: Lang, n: u64) -> String {
    let sep = match l {
        Lang::Ru => "\u{a0}",
        Lang::En | Lang::ZhCn => ",",
    };
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push_str(sep);
        }
        out.push(ch);
    }
    out
}

pub fn grouped(n: u64) -> String {
    grouped_in(lang(), n)
}

/// Binary byte size: `"4.2 GB"` (En/ZhCn) / `"4,2 ГБ"` (Ru).
pub fn bytes_in(l: Lang, n: u64) -> String {
    let units = match l {
        Lang::Ru => &UNITS_RU,
        Lang::En | Lang::ZhCn => &UNITS_EN,
    };
    if n == 0 {
        return format!("0{NB}{}", units[0]);
    }
    let mut i = 0;
    let mut v = n as f64;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        return format!("{}{NB}{}", v.round(), units[0]);
    }
    if v >= 999.5 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!(
        "{}{NB}{}",
        num_in(l, v, if v < 100.0 { 1 } else { 0 }),
        units[i]
    )
}

pub fn bytes(n: u64) -> String {
    bytes_in(lang(), n)
}

fn per_second_in(l: Lang) -> &'static str {
    match l {
        Lang::Ru => "/с",
        Lang::En | Lang::ZhCn => "/s",
    }
}

/// Splits speed into `(number, unit)` for big hero displays.
pub fn speed_parts_in(l: Lang, bps: u64) -> (String, String) {
    let s = bytes_in(l, bps);
    match s.rsplit_once(NB) {
        Some((n, unit)) => (n.to_owned(), format!("{unit}{}", per_second_in(l))),
        None => (s, per_second_in(l).to_owned()),
    }
}

pub fn speed_parts(bps: u64) -> (String, String) {
    speed_parts_in(lang(), bps)
}

/// `"4.2 MB/s"`; `"—"` when idle (`0`).
pub fn speed_in(l: Lang, bps: u64) -> String {
    if bps > 0 {
        format!("{}{}", bytes_in(l, bps), per_second_in(l))
    } else {
        "—".to_owned()
    }
}

pub fn speed(bps: u64) -> String {
    speed_in(lang(), bps)
}

/// `"1.4×"`, `"12×"`, `"0.05×"`, respecting copy milestones (never rounds `0.99` up to `1.0×`).
pub fn ratio_in(l: Lang, r: f64) -> String {
    if !r.is_finite() {
        return "—".to_owned();
    }
    if r > 0.0 && r < 0.095 {
        return format!("{}×", num_in(l, r, 2));
    }
    let digits = if r < 10.0 { 1 } else { 0 };
    let step = 10f64.powi(digits);
    let near = (r * step).round() / step;
    if near > r && bolttorrent_core::copy_milestones().any(|m| f64::from(m) == near) {
        let step = step * 10.0;
        return format!(
            "{}×",
            num_in(l, (r * step).floor() / step, digits as usize + 1)
        );
    }
    if r >= 9999.5 {
        return format!("{}×", grouped_in(l, r.round() as u64));
    }
    format!("{}×", num_in(l, r, digits as usize))
}

pub fn ratio(r: f64) -> String {
    ratio_in(lang(), r)
}

/// `"65%"` (En/ZhCn) / `"65\u{a0}%"` (Ru). Never claims `0%` or `100%` prematurely.
pub fn percent_in(l: Lang, f: f64) -> String {
    let p = f.clamp(0.0, 1.0) * 100.0;
    let sign = match l {
        Lang::Ru => "\u{a0}%",
        Lang::En | Lang::ZhCn => "%",
    };
    if p > 0.0 && p < 1.0 {
        return format!("<1{sign}");
    }
    if p > 99.0 && p < 100.0 {
        return format!("99{sign}");
    }
    format!("{}{sign}", (p + 1e-4).floor())
}

pub fn percent(f: f64) -> String {
    percent_in(lang(), f)
}

/// `"6 min"`, `"1 h 20 min"`, `"2 d 3 h"` / `"1时20分"`, `"2天3时"`.
pub fn duration_in(l: Lang, secs: u64) -> String {
    let [s_, m_, h_, d_] = match l {
        Lang::En => ["s", "min", "h", "d"],
        Lang::Ru => ["с", "мин", "ч", "дн"],
        Lang::ZhCn => ["秒", "分", "时", "天"],
    };
    let sep = if l == Lang::ZhCn { "" } else { "\u{a0}" };
    let gap = if l == Lang::ZhCn { "" } else { " " };
    if secs < 60 {
        return format!("{secs}{sep}{s_}");
    }
    let m = secs / 60;
    if m < 60 {
        return format!("{m}{sep}{m_}");
    }
    let h = m / 60;
    if h < 24 {
        return match m % 60 {
            0 => format!("{h}{sep}{h_}"),
            rest => format!("{h}{sep}{h_}{gap}{rest}{sep}{m_}"),
        };
    }
    let d = h / 24;
    match h % 24 {
        0 => format!("{d}{sep}{d_}"),
        rest => format!("{d}{sep}{d_}{gap}{rest}{sep}{h_}"),
    }
}

pub fn duration(secs: u64) -> String {
    duration_in(lang(), secs)
}

static ETA_SECONDS: AtomicBool = AtomicBool::new(false);

pub fn set_eta_seconds(on: bool) {
    ETA_SECONDS.store(on, Ordering::Relaxed);
}

pub fn eta_in(l: Lang, secs: u64) -> String {
    if ETA_SECONDS.load(Ordering::Relaxed) {
        eta_with_seconds_in(l, secs)
    } else {
        duration_in(l, secs)
    }
}

pub fn eta(secs: u64) -> String {
    eta_in(lang(), secs)
}

fn eta_with_seconds_in(l: Lang, secs: u64) -> String {
    let [s_, m_, h_] = match l {
        Lang::En => ["s", "min", "h"],
        Lang::Ru => ["с", "мин", "ч"],
        Lang::ZhCn => ["秒", "分", "时"],
    };
    let sep = if l == Lang::ZhCn { "" } else { "\u{a0}" };
    let gap = if l == Lang::ZhCn { "" } else { " " };
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if secs < 60 {
        format!("{s}{sep}{s_}")
    } else if h == 0 {
        format!("{m}{sep}{m_}{gap}{s}{sep}{s_}")
    } else if h < 24 {
        format!("{h}{sep}{h_}{gap}{m}{sep}{m_}{gap}{s}{sep}{s_}")
    } else {
        duration_in(l, secs)
    }
}

/// Converts a Unix timestamp (seconds) to local `DateTime`.
pub fn local(unix: u64) -> DateTime<Local> {
    Local
        .timestamp_opt(unix as i64, 0)
        .single()
        .unwrap_or_else(Local::now)
}

/// `"14:02"` or `"14:02:37"`.
pub fn clock(unix: u64, seconds: bool) -> String {
    let d = local(unix);
    if seconds {
        format!("{:02}:{:02}:{:02}", d.hour(), d.minute(), d.second())
    } else {
        format!("{:02}:{:02}", d.hour(), d.minute())
    }
}

/// `"Tue, 3 Dec"` / `"вт, 3 дек"` / `"周二, 12月3日"`.
pub fn day_in(l: Lang, date: NaiveDate) -> String {
    let wd = weekdays_in(l)[date.weekday().num_days_from_sunday() as usize];
    match l {
        Lang::ZhCn => format!("{wd}, {}月{}日", date.month(), date.day()),
        Lang::En | Lang::Ru => format!("{wd}, {} {}", date.day(), month_short_in(l, date)),
    }
}

pub fn day(date: NaiveDate) -> String {
    day_in(lang(), date)
}

pub fn month_short_in(l: Lang, date: NaiveDate) -> &'static str {
    months_in(l)[date.month0() as usize]
}

pub fn month_short(date: NaiveDate) -> &'static str {
    month_short_in(lang(), date)
}

/// Short weekday name, `0 = Sunday`.
pub fn weekday_short_in(l: Lang, i: usize) -> &'static str {
    weekdays_in(l)[i % 7]
}

pub fn weekday_short(i: usize) -> &'static str {
    weekday_short_in(lang(), i)
}

fn days_between(unix: u64, now: u64) -> i64 {
    (local(now).date_naive() - local(unix).date_naive()).num_days()
}

/// Relative timestamp: `"just now"`, `"5 min ago"`, `"today at 14:02"`, `"昨天 14:02"`, `"12月3日"`.
pub fn ago_in(l: Lang, unix: u64, now: u64) -> String {
    let s = now as i64 - unix as i64;
    if s < 45 {
        return tr(l, "just now", "только что").to_owned();
    }
    if s < 3600 {
        let m = (s as f64 / 60.0).round() as u64;
        return match l {
            Lang::En => format!("{m} min ago"),
            Lang::Ru => format!("{m} мин назад"),
            Lang::ZhCn => format!("{m} 分钟前"),
        };
    }
    let d = local(unix);
    let at = clock(unix, false);
    match days_between(unix, now) {
        0 => match l {
            Lang::En => format!("today at {at}"),
            Lang::Ru => format!("сегодня в {at}"),
            Lang::ZhCn => format!("今天 {at}"),
        },
        1 => match l {
            Lang::En => format!("yesterday at {at}"),
            Lang::Ru => format!("вчера в {at}"),
            Lang::ZhCn => format!("昨天 {at}"),
        },
        2..=6 => {
            let wd = d.weekday().num_days_from_sunday() as usize;
            match l {
                Lang::En => format!("{} at {at}", WEEKDAYS_EN[wd]),
                Lang::Ru => format!("{} в {at}", WEEKDAYS_RU[wd]),
                Lang::ZhCn => format!("{} {at}", WEEKDAYS_ZH[wd]),
            }
        }
        _ => match l {
            Lang::ZhCn => {
                if d.year() != local(now).year() {
                    format!("{}年{}月{}日", d.year(), d.month(), d.day())
                } else {
                    format!("{}月{}日", d.month(), d.day())
                }
            }
            Lang::En | Lang::Ru => {
                let year = if d.year() != local(now).year() {
                    format!(" {}", d.year())
                } else {
                    String::new()
                };
                format!("{} {}{year}", d.day(), months_in(l)[d.month0() as usize])
            }
        },
    }
}

pub fn ago(unix: u64, now: u64) -> String {
    ago_in(lang(), unix, now)
}

/// Compact timestamp for journal rows.
pub fn journal_time_in(l: Lang, unix: u64, now: u64) -> String {
    if now.saturating_sub(unix) < 24 * 3600 {
        return clock(unix, false);
    }
    let d = local(unix);
    match l {
        Lang::ZhCn => format!("{}月{}日", d.month(), d.day()),
        Lang::En | Lang::Ru => format!("{}{NB}{}", d.day(), months_in(l)[d.month0() as usize]),
    }
}

pub fn journal_time(unix: u64, now: u64) -> String {
    journal_time_in(lang(), unix, now)
}

/// Compact timestamp for table cells (`"14:02"`, `"昨天"`, `"周四"`, `"12月3日"`, `"2025/12/3"`).
pub fn when_in(l: Lang, unix: u64, now: u64) -> String {
    let d = local(unix);
    match days_between(unix, now) {
        0 => clock(unix, false),
        1 => tr(l, "yesterday", "вчера").to_owned(),
        2..=6 => weekdays_in(l)[d.weekday().num_days_from_sunday() as usize].to_owned(),
        _ if d.year() != local(now).year() => match l {
            Lang::ZhCn => format!("{}/{}/{}", d.year(), d.month(), d.day()),
            Lang::En | Lang::Ru => {
                format!("{} {} {}", d.day(), months_in(l)[d.month0() as usize], d.year())
            }
        },
        _ => match l {
            Lang::ZhCn => format!("{}月{}日", d.month(), d.day()),
            Lang::En | Lang::Ru => format!("{} {}", d.day(), months_in(l)[d.month0() as usize]),
        },
    }
}

pub fn when(unix: u64, now: u64) -> String {
    when_in(lang(), unix, now)
}

/// Parses `"YYYY-MM-DD"` into `NaiveDate` (also used by `api/demo.rs`).
pub fn parse_ymd(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_chinese_correctly() {
        assert_eq!(bytes_in(Lang::ZhCn, 1536), "1.5\u{a0}KB");
        assert_eq!(speed_in(Lang::ZhCn, 2 * 1024 * 1024), "2.0\u{a0}MB/s");
        assert_eq!(percent_in(Lang::ZhCn, 0.42), "42%");
        assert_eq!(duration_in(Lang::ZhCn, 4800), "1时20分");
        assert_eq!(duration_in(Lang::ZhCn, 45), "45秒");
        let date = parse_ymd("2026-12-08").unwrap();
        assert_eq!(day_in(Lang::ZhCn, date), "周二, 12月8日");
    }
}
