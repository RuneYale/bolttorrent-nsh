//! Torrent visual presentation: semantic tone, localized state word, one-line status story,
//! and human-friendly engine/tracker error translation for `En`, `Ru`, and `ZhCn`.

use nsh_core::prelude::Hsla;

use crate::api::{Kind, StateName, Torrent};
use crate::format::{bytes_in, count_in, duration_in, eta_in, percent_in, ratio_in};
use crate::i18n::{Lang, lang, tr};
use crate::theme::Palette;

/// Semantic state tone for a torrent row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Green,
    Blue,
    Gray,
    Red,
}

pub fn tone(t: &Torrent) -> Tone {
    match t.state {
        StateName::Seeding => Tone::Green,
        StateName::Checking | StateName::Moving | StateName::Downloading => Tone::Blue,
        StateName::Error => Tone::Red,
        _ => Tone::Gray,
    }
}

/// Maps a semantic [`Tone`] to its palette color.
pub fn tone_color(t: Tone, p: &Palette) -> Hsla {
    match t {
        Tone::Green => p.green,
        Tone::Blue => p.blue_text,
        Tone::Gray => p.gray,
        Tone::Red => p.red,
    }
}

/// Icon key (in [`crate::icons`]) for a torrent's state.
pub fn state_icon(t: &Torrent) -> (&'static str, bool) {
    match t.state {
        StateName::Seeding => ("circle-arrow-up", t.up_bps > 0),
        StateName::Downloading => ("circle-arrow-down", t.down_bps > 0),
        StateName::Checking | StateName::Moving => ("loader-circle", false),
        StateName::Queued => ("clock", false),
        StateName::Paused => ("circle-pause", false),
        StateName::Done => ("circle-check", true),
        StateName::Error => ("circle-alert", true),
        StateName::WaitingAdapter | StateName::WaitingNetwork => ("wifi-off", false),
    }
}

/// Localized short state label for an explicit language.
pub fn state_word_in(l: Lang, t: &Torrent) -> &'static str {
    match t.state {
        StateName::Seeding if t.kind == Kind::Intake => tr(l, "seeding", "раздаётся"),
        StateName::Seeding => tr(l, "sharing", "отдаёт"),
        StateName::Checking => tr(l, "checking", "проверка"),
        StateName::Moving => tr(l, "moving files", "перенос файлов"),
        StateName::Downloading => tr(l, "downloading", "качается"),
        StateName::Queued => tr(l, "queued", "в очереди"),
        StateName::Paused => tr(l, "paused", "пауза"),
        StateName::Done => tr(l, "done", "готово"),
        StateName::Error => tr(l, "error", "ошибка"),
        StateName::WaitingAdapter => tr(l, "waiting for adapter", "ждёт адаптер"),
        StateName::WaitingNetwork => tr(l, "waiting for network", "ждёт сеть"),
    }
}

pub fn state_word(t: &Torrent) -> &'static str {
    state_word_in(lang(), t)
}

/// Full copies uploaded (`uploaded_bytes / selected_bytes`).
pub fn copies(t: &Torrent) -> f64 {
    if t.selected_bytes > 0 {
        t.uploaded_bytes as f64 / t.selected_bytes as f64
    } else {
        0.0
    }
}

/// Progress fraction `0.0..=1.0` (uses `check_fraction` while checking or moving).
pub fn progress(t: &Torrent) -> f32 {
    if t.state.on_files() {
        return t.check_fraction.unwrap_or(0.0).clamp(0.0, 1.0);
    }
    if t.selected_bytes == 0 {
        return if t.finished { 1.0 } else { 0.0 };
    }
    (t.progress_bytes as f64 / t.selected_bytes as f64).clamp(0.0, 1.0) as f32
}

fn tracker_host(t: &Torrent) -> Option<&str> {
    t.trackers
        .iter()
        .find(|x| x.error.is_none() && x.contacted)
        .or_else(|| t.trackers.first())
        .map(|x| x.host.as_str())
}

fn peers_in(l: Lang, t: &Torrent) -> String {
    if t.peers_connected > 0 {
        count_in(
            l,
            t.peers_connected as u64,
            ["peer", "peers"],
            ["пир", "пира", "пиров"],
            "个节点",
        )
    } else {
        tr(l, "no peers yet", "пиров пока нет").to_owned()
    }
}

fn ordinal(n: u32) -> String {
    let suffix = if (11..=13).contains(&(n % 100)) {
        "th"
    } else {
        ["th", "st", "nd", "rd"]
            .get((n % 10) as usize)
            .unwrap_or(&"th")
    };
    format!("{n}{suffix}")
}

fn queued_text(l: Lang, n: Option<u32>) -> String {
    match n {
        Some(n) if n > 0 => match l {
            Lang::En => format!("queued, {} in line", ordinal(n)),
            Lang::Ru => format!("в очереди, {n}-я"),
            Lang::ZhCn => format!("排队中，第 {n} 位"),
        },
        _ => tr(l, "queued", "в очереди").to_owned(),
    }
}

/// Second-line story for a Tablo list row.
pub fn line_in(l: Lang, t: &Torrent, queue_no: Option<u32>) -> String {
    match t.state {
        StateName::Error => {
            return t.error.as_deref().map_or_else(
                || tr(l, "error", "ошибка").to_owned(),
                |e| after_colon(&engine_text_in(l, e)),
            );
        }
        StateName::Checking => {
            let p = percent_in(l, t.check_fraction.unwrap_or(0.0) as f64);
            return match l {
                Lang::En => format!("checking files · {p}"),
                Lang::Ru => format!("проверка файлов · {p}"),
                Lang::ZhCn => format!("正在校验文件 · {p}"),
            };
        }
        StateName::Moving => {
            let p = percent_in(l, t.check_fraction.unwrap_or(0.0) as f64);
            return match l {
                Lang::En => format!("moving files · {p}"),
                Lang::Ru => format!("перенос файлов · {p}"),
                Lang::ZhCn => format!("正在移动文件 · {p}"),
            };
        }
        _ => {}
    }

    let mut parts: Vec<String> = Vec::new();
    if t.kind == Kind::Air {
        let sent = bytes_in(l, t.uploaded_bytes);
        parts.push(match l {
            Lang::En => format!("{sent} sent"),
            Lang::Ru => format!("отдано {sent}"),
            Lang::ZhCn => format!("已上传 {sent}"),
        });
        if t.state == StateName::Paused {
            parts.insert(0, tr(l, "paused", "пауза").to_owned());
        } else if t.state != StateName::WaitingAdapter {
            parts.push(peers_in(l, t));
        }
        if let Some(host) = tracker_host(t) {
            parts.push(host.to_owned());
        }
        return parts.join(" · ");
    }

    let of = |a: u64, b: u64| {
        let (a, b) = (bytes_in(l, a), bytes_in(l, b));
        match l {
            Lang::En => format!("{a} of {b}"),
            Lang::Ru => format!("{a} из {b}"),
            Lang::ZhCn => format!("{a} / {b}"),
        }
    };
    let c = ratio_in(l, copies(t));

    match t.state {
        StateName::Downloading => {
            parts.push(of(t.progress_bytes, t.selected_bytes));
            if let Some(eta) = t.eta_secs.filter(|_| t.down_bps > 0) {
                let d = eta_in(l, eta);
                parts.push(match l {
                    Lang::En => format!("{d} left"),
                    Lang::Ru => format!("ещё {d}"),
                    Lang::ZhCn => format!("剩余 {d}"),
                });
            }
            parts.push(peers_in(l, t));
        }
        StateName::Queued => {
            parts.push(queued_text(l, queue_no));
            parts.push(bytes_in(l, t.selected_bytes));
        }
        StateName::Paused => parts.push(if t.finished {
            match l {
                Lang::En => format!("downloaded, shared {c}"),
                Lang::Ru => format!("скачано, роздано {c}"),
                Lang::ZhCn => format!("已下载，分享率 {c}"),
            }
        } else {
            of(t.progress_bytes, t.selected_bytes)
        }),
        StateName::Seeding => {
            parts.push(match t.ratio_limit {
                Some(limit) => {
                    let limit = ratio_in(l, limit as f64);
                    match l {
                        Lang::En => format!("downloaded · seeding to {limit}"),
                        Lang::Ru => format!("скачано · раздаём до {limit}"),
                        Lang::ZhCn => format!("已下载 · 做种至 {limit}"),
                    }
                }
                None => match (t.seed_time_limit_mins, t.inactive_limit_mins) {
                    (Some(m), _) => {
                        let d = duration_in(l, u64::from(m) * 60);
                        match l {
                            Lang::En => format!("downloaded · seeding for {d} at most"),
                            Lang::Ru => format!("скачано · раздаём не дольше {d}"),
                            Lang::ZhCn => format!("已下载 · 做种最多 {d}"),
                        }
                    }
                    (None, Some(m)) => {
                        let d = duration_in(l, u64::from(m) * 60);
                        match l {
                            Lang::En => format!("downloaded · seeding until idle for {d}"),
                            Lang::Ru => format!("скачано · раздаём до простоя в {d}"),
                            Lang::ZhCn => format!("已下载 · 无活动 {d} 后停止"),
                        }
                    }
                    (None, None) => match l {
                        Lang::En => "downloaded · seeding with no limit".to_owned(),
                        Lang::Ru => "скачано · раздаём без предела".to_owned(),
                        Lang::ZhCn => "已下载 · 无上限做种".to_owned(),
                    },
                },
            });
            if t.peers_connected > 0 {
                parts.push(peers_in(l, t));
            }
        }
        StateName::Done => parts.push(match l {
            Lang::En => format!("done · shared {c}, seeding stopped"),
            Lang::Ru => format!("готово · роздано {c}, раздача остановлена"),
            Lang::ZhCn => format!("已完成 · 分享率 {c}，做种已停止"),
        }),
        StateName::WaitingAdapter | StateName::WaitingNetwork => parts.push(if t.finished {
            match l {
                Lang::En => format!("downloaded · shared {c}"),
                Lang::Ru => format!("скачано · роздано {c}"),
                Lang::ZhCn => format!("已下载 · 分享率 {c}"),
            }
        } else {
            of(t.progress_bytes, t.selected_bytes)
        }),
        StateName::Error | StateName::Checking | StateName::Moving => {}
    }

    parts.join(" · ")
}

pub fn line(t: &Torrent, queue_no: Option<u32>) -> String {
    line_in(lang(), t, queue_no)
}

/// Strips a leading prefix before `: ` when showing a compact error summary.
pub fn after_colon(s: &str) -> String {
    let trimmed = s.trim();
    if let Some((_, rest)) = trimmed.split_once(": ")
        && !rest.trim().is_empty()
    {
        return rest.trim().to_owned();
    }
    trimmed.to_owned()
}

/// Translates engine error messages split on `": "` into the target language.
pub fn engine_text_in(l: Lang, text: &str) -> String {
    match l {
        Lang::En => text.to_owned(),
        Lang::ZhCn => text
            .split(": ")
            .map(|part| crate::zh_cn::translate_engine(part).unwrap_or(part))
            .collect::<Vec<_>>()
            .join(": "),
        Lang::Ru => text.to_owned(),
    }
}

pub fn engine_text(text: &str) -> String {
    engine_text_in(lang(), text)
}

/// Human-friendly tracker or torrent error message.
pub fn human_error_in(l: Lang, text: &str) -> String {
    let host = text
        .split_once(" · ")
        .map(|(h, _)| h)
        .filter(|h| !h.is_empty() && !h.contains(char::is_whitespace) && !h.contains('·'));
    let say = |s: &str| match host {
        Some(h) => format!("{h}: {s}"),
        None => s.to_owned(),
    };
    let rest = match host {
        Some(h) => &text[h.len() + " · ".len()..],
        None => text,
    };
    let lower = rest.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if has(&["actively refused", "10061", "connection refused"]) {
        return say(tr(
            l,
            "the tracker refuses connections",
            "трекер не принимает соединения",
        ));
    }
    if has(&["timed out", "timedout", "time out", "timeout", "10060"]) {
        return say(tr(
            l,
            "the tracker did not answer in time",
            "трекер не ответил вовремя",
        ));
    }
    if has(&["no such host", "failed to lookup", "11001", "dns"]) {
        return say(tr(
            l,
            "the tracker's address was not found",
            "адрес трекера не найден",
        ));
    }
    say(&engine_text_in(l, rest))
}

pub fn human_error(text: &str) -> String {
    human_error_in(lang(), text)
}
