use super::*;
use crate::store::{DayHours, DayPeak, UpDown};

/// Noon in December, on a step of every length.
const NOON: u64 = 1_797_249_600;
const MB: u64 = 1 << 20;

fn part(hash: &str, air: bool, up: u64, down: u64) -> Part<'_> {
    Part { info_hash: hash, name: hash, air, up, down, peers: 3 }
}

/// One second of Air's `up` from one torrent.
fn second(t: &mut Trend, at: u64, up: u64) {
    let moved = Moved { up, air_up: up, down: 0, disk: 0 };
    t.add(at, moved, [part("a", true, up, 0)].into_iter().filter(|p| p.up > 0));
}

fn saved(t: &Trend) -> Trend {
    let dir = tempfile::tempdir().unwrap();
    t.clone().save(dir.path()).unwrap();
    let (back, kept) = Trend::load(dir.path());
    assert!(kept);
    back
}

#[test]
fn every_span_is_a_whole_number_of_steps_and_enough_of_them() {
    for span in ChartSpan::ALL {
        assert_eq!(span.secs() % span.step(), 0);
        let n = span.secs() / span.step();
        // The widest tile has about 600 columns (3840 px of them).
        assert!((600..=1800).contains(&n), "{span:?}: {n}");
        assert_eq!(ChartSpan::parse(span.key()), Some(span));
        if span != ChartSpan::HalfHour {
            assert!(TIERS.iter().any(|&(s, k)| s == span.step() && k as u64 >= n), "{span:?}");
        }
    }
    assert_eq!(ChartSpan::parse("1y"), None);
}

#[test]
fn seconds_add_up_in_every_span_with_the_peak_of_ten_seconds() {
    let mut t = Trend::default();
    // Two minutes at 1 MB/s with ten seconds at 5 in them.
    for i in 0..120 {
        let fast = (30..40).contains(&i);
        second(&mut t, NOON + i, if fast { 5 * MB } else { MB });
    }
    let end = NOON + 119;
    for span in ChartSpan::ALL.into_iter().skip(1) {
        let h = t.history(span, end);
        assert_eq!(h.up.len() as u64, span.secs() / span.step());
        assert_eq!(h.up.iter().sum::<u64>(), 160 * MB, "{span:?}");
        assert_eq!(h.air_up, h.up);
        assert_eq!(h.secs.iter().sum::<u32>(), 120, "{span:?}");
        assert_eq!(h.peak_air_up.iter().max(), Some(&(5 * MB)), "{span:?}");
        let who = t.window(span, NOON, end);
        assert_eq!(who.len(), 1);
        assert_eq!((who[0].up, who[0].air, who[0].peers_max), (160 * MB, true, 3));
    }
    // Only what was asked for.
    assert_eq!(t.window(ChartSpan::Hours3, NOON + 30, NOON + 39)[0].up, 50 * MB);
    // The first second of a step is no peak, however fast; the step is, once it has gone on.
    second(&mut t, NOON + 120, 90 * MB);
    let top = |t: &Trend, at| t.history(ChartSpan::Hours3, at).peak_up.into_iter().max();
    assert_eq!(top(&t, NOON + 120), Some(5 * MB));
    for i in 121..130 {
        second(&mut t, NOON + i, 0);
    }
    assert_eq!(top(&t, NOON + 129), Some(9 * MB));
    assert!(t.window(ChartSpan::Hours3, NOON - 900, NOON - 1).is_empty());
}

#[test]
fn time_asleep_is_a_gap_and_a_late_look_is_not() {
    let mut t = Trend::default();
    second(&mut t, NOON, MB);
    // The disk woke up: 25 seconds without a look, all of them run.
    second(&mut t, NOON + 25, MB);
    let h = t.history(ChartSpan::Hours3, NOON + 25);
    assert_eq!(h.secs[1077..], [10, 10, 6]);
    assert_eq!(h.up[1077..], [MB, 0, MB]);
    // Eight hours asleep.
    let woke = NOON + 8 * 3600;
    second(&mut t, woke, 0);
    let h = t.history(ChartSpan::Day, woke);
    let ran: u32 = h.secs.iter().sum();
    assert_eq!(ran, 27, "nothing between");
    assert_eq!(h.secs[1439], 1);
    assert_eq!(h.secs[1439 - 480], 26);
}

#[test]
fn a_restart_goes_on_where_it_was() {
    let mut t = Trend::default();
    for i in 0..600 {
        second(&mut t, NOON + i, MB);
        t.count_day("a", NOON + i, MB);
    }
    let mut back = saved(&t);
    for span in ChartSpan::ALL.into_iter().skip(1) {
        assert_eq!(back.history(span, NOON + 599), t.history(span, NOON + 599), "{span:?}");
        assert_eq!(back.window(span, NOON, NOON + 599), t.window(span, NOON, NOON + 599));
    }
    assert_eq!(back.upload_days("a", NOON), t.upload_days("a", NOON));
    // Twenty seconds later it runs again, in the same minute and hour as before.
    second(&mut back, NOON + 620, MB);
    let h = back.history(ChartSpan::Month, NOON + 620);
    assert_eq!((h.secs[719], h.up[719]), (601, 601 * MB));
    let h = back.history(ChartSpan::Hours3, NOON + 620);
    assert_eq!(h.secs[1076..], [10, 0, 0, 1], "closed: a gap");
    assert_eq!(back.window(ChartSpan::Month, NOON, NOON)[0].up, 601 * MB);
}

#[test]
fn a_damaged_file_and_odd_entries_are_survived() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(FILE);
    assert!(!Trend::load(dir.path()).1, "no file");
    for bad in [&b"\0\0\0\0"[..], b"{\"tiers\": [", b""] {
        std::fs::write(&file, bad).unwrap();
        assert!(!Trend::load(dir.path()).1);
        assert!(!file.exists() && dir.path().join("speeds.json.damaged").exists());
    }
    let at = NOON / 3600;
    let doc = format!(
        r#"{{"v": 9, "new": {{}}, "who": [["h", "Name", 1], 7, ["x"]],
            "tiers": [
                {{"step": 3600, "rows": [[{at}, 3600, 500, 500, 0, 0, 9, 9, 0, 0, 500, 0, 4, 88, 1, 1, 1],
                    "what", [], [{prev}, 99999, 7], [{prev}, 1, 1], [-4], [18446744073709551615]]}},
                {{"step": 7, "rows": [[1, 1]]}}, null],
            "days": {{"h": [10, 0, 3], "bad": "no", "empty": []}}}}"#,
        prev = at - 1
    );
    std::fs::write(&file, doc).unwrap();
    let (t, kept) = Trend::load(dir.path());
    assert!(kept);
    let h = t.history(ChartSpan::Month, NOON);
    assert_eq!((h.up[718], h.secs[718]), (7, 3600), "never more seconds than there are");
    assert_eq!((h.up[719], h.peak_up[719]), (500, 9));
    let who = t.window(ChartSpan::Month, NOON, NOON);
    assert_eq!((who.len(), who[0].name.as_str(), who[0].peers_max), (1, "Name", 4));
    assert_eq!(t.days["h"], [(11, 3 * 1024)]);
}

#[test]
fn a_clock_set_back_moves_what_this_run_recorded_and_nothing_else() {
    let mut t = Trend::default();
    for i in 0..60 {
        second(&mut t, NOON + i, MB);
    }
    let mut t = saved(&t);
    // The next run starts three hours ahead, ten minutes after the first one ended.
    let ahead = NOON + 600 + 3 * 3600;
    for i in 0..60 {
        second(&mut t, ahead + i, 2 * MB);
    }
    t.set_back(3 * 3600);
    second(&mut t, NOON + 660, 2 * MB);
    let h = t.history(ChartSpan::Hours3, NOON + 660);
    assert_eq!(h.up.iter().sum::<u64>(), 60 * MB + 122 * MB);
    assert_eq!(h.up[1079 - 6..], [20 * MB, 20 * MB, 20 * MB, 20 * MB, 20 * MB, 20 * MB, 2 * MB]);
    let h = t.history(ChartSpan::Month, NOON + 660);
    assert_eq!((h.up[719], h.up[718]), (182 * MB, 0));
    // Nothing is left ahead of now.
    assert_eq!(t.tiers[0].steps.back().unwrap().at, NOON + 660);
}

#[test]
fn a_clock_that_starts_years_back_loses_nothing() {
    let mut t = Trend::default();
    for h in 0..800 {
        let moved = Moved { up: h + 1, ..Moved::default() };
        t.fill(3600, NOON - (799 - h) * 3600, 3600, moved, [0; 3], &[]);
    }
    t.count_day("a", NOON, 5 * MB);
    let before = t.history(ChartSpan::Month, NOON);
    let mut t = saved(&t);
    // An empty clock battery: 2010 for two minutes, then the time server answers.
    let y2010 = 1_262_304_000;
    for i in 0..120 {
        second(&mut t, y2010 + i, MB);
        t.count_day("a", y2010 + i, MB);
    }
    second(&mut t, NOON + 3600, 7);
    let h = t.history(ChartSpan::Month, NOON + 3600);
    assert_eq!(h.up[..719], before.up[1..]);
    assert_eq!(h.up[719], 7);
    let end = t.upload_days("a", NOON);
    assert_eq!(end.quarters[QUARTERS_KEPT - 1], 5 * MB);
    assert_eq!(saved(&t).upload_days("a", NOON), end);
}

#[test]
fn steps_of_a_future_that_never_was_go_after_an_hour() {
    let mut t = Trend::default();
    // A run with the clock a day ahead, closed before it was corrected.
    for i in 0..60 {
        second(&mut t, NOON + 86_400 + i, MB);
        t.count_day("a", NOON + 86_400 + i, MB);
    }
    let mut t = saved(&t);
    for i in 0..3500 {
        second(&mut t, NOON + i, 1);
    }
    assert!(t.tiers[3].steps.back().unwrap().at > NOON + 80_000, "not sure yet");
    assert_eq!(t.history(ChartSpan::Hours3, NOON + 3499).up.iter().sum::<u64>(), 3500);
    for i in 3500..3700 {
        second(&mut t, NOON + i, 1);
    }
    for tier in &t.tiers {
        assert!(tier.steps.back().unwrap().at <= NOON + 3700);
    }
    assert!(t.days.is_empty());
}

#[test]
fn a_finished_step_keeps_the_largest_of_each_network() {
    let mut t = Trend::default();
    let names: Vec<String> = (0..40).map(|i| format!("{i:02}")).collect();
    // Twenty of Air's, uploading a little; twenty downloads, much faster.
    let parts = |names: &'_ [String]| -> Vec<(usize, bool, u64, u64)> {
        (0..names.len())
            .map(|i| if i < 20 { (i, true, 10 + i as u64, 0) } else { (i, false, i as u64, 1000 * i as u64) })
            .collect()
    };
    let all = parts(&names);
    let add = |t: &mut Trend, at: u64| {
        t.add(
            at,
            Moved { up: 1, ..Moved::default() },
            all.iter().map(|&(i, air, up, down)| part(&names[i], air, up, down)),
        )
    };
    add(&mut t, NOON);
    assert_eq!(t.window(ChartSpan::Hours3, NOON, NOON).len(), 40, "everyone while it runs");
    add(&mut t, NOON + 10);
    let kept = t.window(ChartSpan::Hours3, NOON, NOON);
    let hashes = |air: bool| -> Vec<&str> {
        kept.iter().filter(|s| s.air == air).map(|s| s.info_hash.as_str()).collect()
    };
    assert_eq!(hashes(true), ["19", "18", "17", "16", "15"]);
    assert_eq!(hashes(false), ["39", "38", "37", "36", "35"]);
}

#[test]
fn the_names_are_bounded_and_the_unused_ones_go() {
    let mut t = Trend::default();
    // A library that rotates: a new torrent every ten seconds for a day.
    for i in 0..8640 {
        let hash = format!("{i:040x}");
        let moved = Moved { up: 1, ..Moved::default() };
        t.add(NOON + i * 10, moved, [part(&hash, true, 1, 0)].into_iter());
    }
    assert!(t.who.len() <= NAMES_KEPT);
    let end = NOON + 86_390;
    assert_eq!(t.window(ChartSpan::Hours3, end, end)[0].info_hash, format!("{:040x}", 8639));
}

/// Round the clock for a month with everyone busy: the most it can take.
#[test]
fn the_most_it_can_take_is_small() {
    let mut t = Trend::default();
    let names: Vec<String> = (0..60).map(|i| format!("{i:040x}")).collect();
    let big = 50 * MB;
    for (step, n) in TIERS {
        for i in 0..n as u64 {
            let parts: Vec<Part> = (0..14)
                .map(|k| part(&names[((i + k) % 60) as usize], k < 6, big * step + k, big * step + k))
                .collect();
            let moved = Moved { up: big * step, air_up: big * step, down: big * step, disk: big * step };
            t.fill(step, NOON - i * step, step, moved, [2 * big; 3], &parts);
        }
    }
    for name in &names {
        for q in 0..QUARTERS_KEPT as u64 {
            t.count_day(name, NOON - q * QUARTER, big * QUARTER);
        }
    }
    let steps: usize = t.tiers.iter().map(|t| t.steps.len()).sum();
    let shares: usize = t.tiers.iter().flat_map(|t| &t.steps).map(|s| s.shares.len()).sum();
    let memory = steps * size_of::<Step>() + shares * size_of::<Share>();
    let file = t.clone().doc().len();
    println!("{steps} steps, {shares} shares: {memory} bytes in memory, {file} in the file");
    assert!(memory < 2 * MB as usize, "{memory}");
    assert!(file < 2 * MB as usize, "{file}");
    // An idle month: a few bytes a step.
    let mut idle = Trend::default();
    for (step, n) in TIERS {
        for i in 0..n as u64 {
            idle.fill(step, NOON - i * step, step, Moved::default(), [0; 3], &[]);
        }
    }
    let file = idle.doc().len();
    println!("idle: {file} bytes");
    assert!(file < 80_000, "{file}");
}

#[test]
fn a_torrents_days_are_quarters_of_the_local_day() {
    let mut t = Trend::default();
    // Local midnight of some day.
    let day = Local.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap().timestamp() as u64;
    for (at, up) in [(day + 60, 1), (day + 3 * 3600, 2), (day + 7 * 3600, 4), (day + 23 * 3600, 8)] {
        t.count_day("a", at, up * 1024);
    }
    let now = day + 2 * 86_400 + 13 * 3600;
    let d = t.upload_days("a", now);
    assert_eq!(d.quarters.len(), QUARTERS_KEPT);
    assert_eq!(d.end % 4, 2, "noon to six");
    let last = QUARTERS_KEPT - 1;
    assert_eq!(d.quarters[last - 10..last - 5], [3 * 1024, 4 * 1024, 0, 8 * 1024, 0]);
    assert_eq!(d.since_unix, Some(day + 60));
    assert_eq!(saved(&t).upload_days("a", now), d);
    // Removed and added again, it begins anew.
    t.forget("a");
    assert_eq!(t.upload_days("a", now).quarters, [0; QUARTERS_KEPT]);
    // A hundred quarters on, the oldest go one by one.
    for q in 0..200 {
        t.count_day("a", day + q * QUARTER, 1);
    }
    assert_eq!(t.days["a"].len(), QUARTERS_KEPT);
}

/// The first start with a history: the hours counted before fill the week and the month.
#[test]
fn the_hours_of_the_daily_totals_fill_the_first_history() {
    let date = |d: u32| format!("2026-12-{d:02}");
    let at = |d: u32, h: u32| Local.with_ymd_and_hms(2026, 12, d, h, 0, 0).unwrap().timestamp() as u64;
    let mut daily = BTreeMap::new();
    let mut hours = DayHours::default();
    hours.up[20] = 3600 * MB;
    hours.up[21] = 1800 * MB;
    daily.insert(date(9), DayTotals {
        up: 5400 * MB,
        air: Some(UpDown { up: 2700 * MB, down: 0 }),
        hours: Some(hours),
        peak: Some(DayPeak { bytes_per_sec: 9 * MB, at_unix: at(9, 20) + 1000, kind: Kind::Air }),
        ..DayTotals::default()
    });
    // Before the hours were kept.
    daily.insert(date(2), DayTotals { up: 77, ..DayTotals::default() });
    let mut seed = Seed { info_hash: "a".into(), name: "Film".into(), ..Seed::default() };
    let now = at(10, 8) + 120;
    seed.up_hours.add(at(9, 21), 1800 * MB);
    let mut t = Trend::default();
    t.import(&daily, std::slice::from_ref(&seed), now, true);

    for (span, per_hour) in [(ChartSpan::Month, 1), (ChartSpan::Week, 4), (ChartSpan::Day, 60)] {
        let h = t.history(span, now);
        assert_eq!(h.up.iter().sum::<u64>(), 5400 * MB, "{span:?}");
        assert_eq!(h.air_up.iter().sum::<u64>(), 2700 * MB, "{span:?}");
        // The hours without traffic may be hours it was closed: not known.
        assert_eq!(h.secs.iter().sum::<u32>(), 7200, "{span:?}");
        assert_eq!(h.secs.iter().filter(|s| **s > 0).count(), 2 * per_hour);
        assert_eq!(h.peak_air_up.iter().max(), Some(&(9 * MB)), "{span:?}");
        assert_eq!(h.peak_air_up.iter().filter(|p| **p == 9 * MB).count(), 1);
    }
    let who = t.window(ChartSpan::Week, at(9, 21), at(9, 22) - 1);
    assert_eq!((who.len(), who[0].name.as_str(), who[0].up), (1, "Film", 1800 * MB));
    assert!(t.window(ChartSpan::Week, at(9, 20), at(9, 21) - 1).is_empty(), "nobody knows");
    let days = t.upload_days("a", now);
    assert_eq!(days.quarters.iter().sum::<u64>(), 1800 * MB);
    assert!(days.since_unix.unwrap() > now - 86_400);

    // The next start finds nothing new, whatever the totals say by then.
    let before = t.history(ChartSpan::Week, now);
    t.import(&daily, std::slice::from_ref(&seed), now, false);
    assert_eq!(t.history(ChartSpan::Week, now), before);
    assert_eq!(t.upload_days("a", now), days);
    // An older build ran for a day in between: its hours are in the totals alone.
    let mut hours = DayHours::default();
    hours.down[12] = 60 * MB;
    daily.insert(date(10), DayTotals { down: 60 * MB, hours: Some(hours), ..DayTotals::default() });
    let now = at(11, 9);
    t.import(&daily, &[seed], now, false);
    let h = t.history(ChartSpan::Week, now);
    assert_eq!(h.down.iter().sum::<u64>(), 60 * MB);
    assert_eq!(h.up.iter().sum::<u64>(), 5400 * MB);
}
