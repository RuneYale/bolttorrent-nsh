//! What the speed chart remembers past its half hour of seconds: three hours by ten seconds, a
//! day by the minute, a week by the quarter of an hour, a month by the hour, with the torrents
//! that moved the most in each step, and each torrent's upload by the quarter of a day. Kept in
//! `speeds.json`, so a restart does not empty the chart.
//!
//! A step counts for how many of its seconds BoltTorrent ran: the time it was closed or the
//! computer slept is a gap, not a zero.
//!
//! The clock may lie: a computer starts in 2010 and is corrected a minute later, or runs three
//! hours ahead for an evening. So nothing is dropped for its age, only for the number of steps
//! kept; what this run recorded moves with a clock set back; and steps "of the future" left by
//! an earlier run go only once this run has seen an hour of steady time.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::Path,
};

use chrono::{Local, TimeZone as _};
use serde::Serialize;
use serde_json::Value;

use crate::{
    status::{History, WindowShare},
    store::{DayTotals, Kind, Seed, write_atomic},
};

/// How much time the speed chart shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChartSpan {
    #[default]
    HalfHour,
    Hours3,
    Hours12,
    Day,
    Week,
    Month,
}

impl ChartSpan {
    pub const ALL: [ChartSpan; 6] = [
        ChartSpan::HalfHour,
        ChartSpan::Hours3,
        ChartSpan::Hours12,
        ChartSpan::Day,
        ChartSpan::Week,
        ChartSpan::Month,
    ];

    pub const fn secs(self) -> u64 {
        match self {
            ChartSpan::HalfHour => 30 * 60,
            ChartSpan::Hours3 => 3 * 3600,
            ChartSpan::Hours12 => 12 * 3600,
            ChartSpan::Day => 86_400,
            ChartSpan::Week => 7 * 86_400,
            ChartSpan::Month => 30 * 86_400,
        }
    }

    /// The seconds in one step of its history.
    pub const fn step(self) -> u64 {
        match self {
            ChartSpan::HalfHour => 1,
            ChartSpan::Hours3 => 10,
            ChartSpan::Hours12 | ChartSpan::Day => 60,
            ChartSpan::Week => 900,
            ChartSpan::Month => 3600,
        }
    }

    /// How it is written in window.json and on the command line.
    pub const fn key(self) -> &'static str {
        match self {
            ChartSpan::HalfHour => "30m",
            ChartSpan::Hours3 => "3h",
            ChartSpan::Hours12 => "12h",
            ChartSpan::Day => "24h",
            ChartSpan::Week => "7d",
            ChartSpan::Month => "30d",
        }
    }

    pub fn parse(s: &str) -> Option<ChartSpan> {
        Self::ALL.into_iter().find(|v| v.key() == s)
    }
}

/// The steps kept: seconds in one, and how many of them.
const TIERS: [(u64, usize); 4] = [(10, 1080), (60, 1440), (900, 672), (3600, 720)];
/// A longer wait between two looks is time BoltTorrent did not run.
const LONGEST_STEP: u64 = 60;
/// This long without a jump of the clock, and it is believed.
const TRUST_SECS: u64 = 3600;
/// The torrents a finished step remembers: Air's by upload, the regular network's by download
/// and by upload. Apart, so a big download does not push Air's seeds out.
const AIR_KEPT: usize = 5;
const DOWN_KEPT: usize = 5;
const UP_KEPT: usize = 2;
/// The torrents named in all the steps together.
const NAMES_KEPT: usize = 4096;
/// Seconds in a quarter of a day, and how many of them a torrent keeps (30 days).
const QUARTER: u64 = 6 * 3600;
const QUARTERS_KEPT: usize = 120;
const FILE: &str = "speeds.json";

/// Bytes moved in a stretch of time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moved {
    /// Both networks together.
    pub up: u64,
    /// Air's part of `up`.
    pub air_up: u64,
    pub down: u64,
    pub disk: u64,
}

impl Moved {
    fn values(self) -> [u64; 4] {
        [self.up, self.air_up, self.down, self.disk]
    }

    fn of([up, air_up, down, disk]: [u64; 4]) -> Self {
        Self { up, air_up, down, disk }
    }

    fn plus(self, o: Self) -> Self {
        let (a, b) = (self.values(), o.values());
        Self::of(std::array::from_fn(|i| a[i].saturating_add(b[i])))
    }
}

/// What one torrent moved in a stretch of time.
#[derive(Clone, Copy, Debug)]
pub struct Part<'a> {
    pub info_hash: &'a str,
    pub name: &'a str,
    pub air: bool,
    pub up: u64,
    pub down: u64,
    pub peers: u32,
}

/// A torrent's upload by the quarter of a day (`Engine::upload_days`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UploadDays {
    /// Oldest first; the last is the current quarter so far.
    pub quarters: Vec<u64>,
    /// Which quarter the last one is: whole quarters of local time since 1970.
    pub end: u64,
    /// Since when they are counted.
    pub since_unix: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Share {
    who: u32,
    up: u64,
    down: u64,
    peers: u32,
}

impl Share {
    fn join(&mut self, o: &Share) {
        self.up = self.up.saturating_add(o.up);
        self.down = self.down.saturating_add(o.down);
        self.peers = self.peers.max(o.peers);
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Step {
    /// Its first second, a whole number of steps.
    at: u64,
    /// For how many of its seconds BoltTorrent ran.
    secs: u64,
    moved: Moved,
    /// The fastest ten seconds in it, bytes a second: up, Air's up, down.
    peak: [u64; 3],
    shares: Vec<Share>,
}

impl Step {
    fn new(at: u64) -> Self {
        Self { at, secs: 0, moved: Moved::default(), peak: [0; 3], shares: Vec::new() }
    }

    fn lift(&mut self, peak: [u64; 3]) {
        self.peak = std::array::from_fn(|i| self.peak[i].max(peak[i]));
    }

    /// Bytes a second while it ran: up, Air's up, down.
    fn rates(&self) -> [u64; 3] {
        let secs = self.secs.max(1);
        [self.moved.up / secs, self.moved.air_up / secs, self.moved.down / secs]
    }
}

#[derive(Clone, Debug)]
struct Known {
    info_hash: String,
    name: String,
    air: bool,
}

/// The largest shares of a finished step, the largest first.
fn largest(mut all: Vec<Share>, who: &[Known]) -> Vec<Share> {
    let air = |s: &Share| who.get(s.who as usize).is_some_and(|k| k.air);
    let mut keep: Vec<u32> = Vec::new();
    let mut take = |all: &mut Vec<Share>, of: &dyn Fn(&Share) -> u64, n: usize| {
        all.sort_unstable_by_key(|s| (std::cmp::Reverse(of(s)), s.who));
        keep.extend(all.iter().take(n).filter(|s| of(s) > 0).map(|s| s.who));
    };
    take(&mut all, &|s| if air(s) { s.up } else { 0 }, AIR_KEPT);
    take(&mut all, &|s| if air(s) { 0 } else { s.down }, DOWN_KEPT);
    take(&mut all, &|s| if air(s) { 0 } else { s.up }, UP_KEPT);
    all.retain(|s| keep.contains(&s.who));
    all.sort_unstable_by_key(|s| (std::cmp::Reverse(s.up.saturating_add(s.down)), s.who));
    all
}

/// The steps of one length, in the order of time.
#[derive(Clone, Debug)]
struct Tier {
    step: u64,
    cap: usize,
    steps: VecDeque<Step>,
    /// The step being counted, with everyone who moved anything in it: only the largest stay
    /// once it is over.
    open: Option<(u64, HashMap<u32, Share>)>,
}

impl Tier {
    fn new((step, n): (u64, usize)) -> Self {
        // One more: the step that runs now.
        Self { step, cap: n + 1, steps: VecDeque::new(), open: None }
    }

    fn start(&self, at: u64) -> u64 {
        at / self.step * self.step
    }

    fn find(&mut self, start: u64) -> Option<&mut Step> {
        let i = self.steps.partition_point(|s| s.at < start);
        self.steps.get_mut(i).filter(|s| s.at == start)
    }

    /// The step that begins at `start`, made if need be; none when it is older than all a full
    /// store keeps.
    fn step_at(&mut self, start: u64) -> Option<&mut Step> {
        let i = match self.steps.back() {
            Some(last) if last.at >= start => self.steps.partition_point(|s| s.at < start),
            _ => self.steps.len(),
        };
        if self.steps.get(i).is_none_or(|s| s.at != start) {
            if i == 0 && self.steps.len() >= self.cap {
                return None;
            }
            self.steps.insert(i, Step::new(start));
        }
        let over = self.steps.len().saturating_sub(self.cap);
        self.steps.drain(..over);
        self.steps.get_mut(i.checked_sub(over)?)
    }

    /// Everyone counted so far in the step that begins at `start`.
    fn opened(&mut self, start: u64, who: &[Known]) -> &mut HashMap<u32, Share> {
        if self.open.as_ref().is_none_or(|(at, _)| *at != start) {
            self.close(who);
            let had = self.find(start).map(|s| s.shares.clone()).unwrap_or_default();
            self.open = Some((start, had.into_iter().map(|s| (s.who, s)).collect()));
        }
        &mut self.open.as_mut().expect("opened above").1
    }

    fn close(&mut self, who: &[Known]) {
        if let Some((at, all)) = self.open.take()
            && let Some(step) = self.find(at)
        {
            step.shares = largest(all.into_values().collect(), who);
        }
    }

    /// Adds a whole step to what is there for its time.
    fn merge(&mut self, s: Step, who: &[Known]) {
        let cap = self.step;
        let Some(into) = self.step_at(s.at) else {
            return;
        };
        into.secs = (into.secs + s.secs).min(cap);
        into.moved = into.moved.plus(s.moved);
        into.lift(s.peak);
        if into.shares.is_empty() {
            into.shares = largest(s.shares, who);
        } else {
            let mut all: HashMap<u32, Share> = into.shares.iter().map(|s| (s.who, *s)).collect();
            for share in &s.shares {
                all.entry(share.who).and_modify(|x| x.join(share)).or_insert(*share);
            }
            into.shares = largest(all.into_values().collect(), who);
        }
    }
}

#[derive(Clone, Debug)]
pub struct Trend {
    tiers: [Tier; 4],
    who: Vec<Known>,
    index: HashMap<String, u32>,
    /// Each torrent's upload: (quarter of a day, bytes), in the order of time.
    days: HashMap<String, Vec<(u64, u64)>>,
    days_since: Option<u64>,
    /// The last look.
    last: Option<u64>,
    /// Since when the clock runs without a jump, and for how long BoltTorrent saw it do so.
    run_from: u64,
    run_secs: u64,
    /// The ten seconds being counted, for the peaks of the longer steps.
    ten: Option<u64>,
    /// The local time's offset, and the quarter of an hour it was asked for.
    zone: (u64, i64),
}

impl Default for Trend {
    fn default() -> Self {
        Self {
            tiers: TIERS.map(Tier::new),
            who: Vec::new(),
            index: HashMap::new(),
            days: HashMap::new(),
            days_since: None,
            last: None,
            run_from: 0,
            run_secs: 0,
            ten: None,
            zone: (u64::MAX, 0),
        }
    }
}

/// Fewer seconds of a ten-second step than this are no peak: one fast second is not.
const PEAK_SECS: u64 = 5;

impl Trend {
    // ---- counting --------------------------------------------------------------------------------

    /// What moved since the look before this one.
    pub fn add<'a>(&mut self, at: u64, moved: Moved, parts: impl Iterator<Item = Part<'a>>) {
        let gap = self.last.map_or(1, |last| at.saturating_sub(last));
        if self.last.is_none() || gap > LONGEST_STEP {
            (self.run_from, self.run_secs) = (at, 0);
        }
        let at = self.last.map_or(at, |last| at.max(last));
        self.last = Some(at);
        self.trust(at, gap.min(LONGEST_STEP));
        self.take_peak(at);
        // After a jump only the last second is known to have run.
        let secs = if gap > LONGEST_STEP { 1 } else { gap };
        for tier in &mut self.tiers {
            let now = tier.start(at);
            if secs > 1 {
                // A look that came late: the steps it skipped ran too.
                let from = (at + 1).saturating_sub(secs);
                let mut start = tier.start(from);
                while start < now {
                    let ran = start + tier.step - start.max(from);
                    let cap = tier.step;
                    if let Some(s) = tier.step_at(start) {
                        s.secs = (s.secs + ran).min(cap);
                    }
                    start += tier.step;
                }
            }
            let cap = tier.step;
            if let Some(s) = tier.step_at(now) {
                s.secs = (s.secs + secs.min(at + 1 - now)).min(cap);
                s.moved = s.moved.plus(moved);
            }
        }
        for part in parts {
            self.room(1);
            let who = self.intern(&part);
            let share = Share { who, up: part.up, down: part.down, peers: part.peers };
            for tier in &mut self.tiers {
                let all = tier.opened(tier.start(at), &self.who);
                all.entry(who).and_modify(|s| s.join(&share)).or_insert(share);
            }
        }
    }

    /// An hour of steady time: what lies after `at` was recorded by a clock that ran ahead.
    fn trust(&mut self, at: u64, secs: u64) {
        let before = self.run_secs;
        self.run_secs = before.saturating_add(secs);
        if before >= TRUST_SECS || self.run_secs < TRUST_SECS {
            return;
        }
        for tier in &mut self.tiers {
            while tier.steps.back().is_some_and(|s| s.at > at) {
                tier.steps.pop_back();
            }
        }
        let now = self.quarter(at);
        self.days.retain(|_, v| {
            v.retain(|&(q, _)| q <= now);
            !v.is_empty()
        });
    }

    /// Ten seconds are over: the fastest of them is the peak of the longer steps around it.
    fn take_peak(&mut self, at: u64) {
        let now = self.tiers[0].start(at);
        let Some(over) = self.ten.replace(now).filter(|&ten| ten != now) else {
            return;
        };
        let Some(rates) =
            self.tiers[0].find(over).filter(|s| s.secs >= PEAK_SECS).map(|s| s.rates())
        else {
            return;
        };
        for tier in &mut self.tiers[1..] {
            let start = tier.start(over);
            if let Some(s) = tier.find(start) {
                s.lift(rates);
            }
        }
    }

    /// The clock went `back` seconds back: what this run recorded goes with it.
    pub fn set_back(&mut self, back: u64) {
        self.ten = None;
        if self.last.is_none() {
            return;
        }
        for tier in &mut self.tiers {
            tier.close(&self.who);
            let by = (back + tier.step / 2) / tier.step * tier.step;
            if by == 0 {
                continue;
            }
            let (step, from) = (tier.step, self.run_from);
            let first = tier.steps.partition_point(|s| s.at + step <= from);
            let moved: Vec<Step> = tier.steps.drain(first..).collect();
            for s in moved {
                tier.merge(Step { at: s.at.saturating_sub(by), ..s }, &self.who);
            }
        }
        self.last = self.last.map(|last| last.saturating_sub(back));
        self.run_from = self.run_from.saturating_sub(back);
        self.run_secs = 0;
    }

    /// A stretch known from elsewhere, for the steps of `step` seconds alone.
    pub fn fill(&mut self, step: u64, at: u64, secs: u64, moved: Moved, peak: [u64; 3], parts: &[Part]) {
        self.room(parts.len());
        let shares = parts
            .iter()
            .map(|p| {
                let who = self.intern(p);
                Share { who, up: p.up, down: p.down, peers: p.peers }
            })
            .collect();
        if let Some(tier) = self.tiers.iter_mut().find(|t| t.step == step) {
            let at = tier.start(at);
            tier.merge(Step { at, secs: secs.min(step), moved, peak, shares }, &self.who);
        }
    }

    /// Room for `n` more names. Changes the numbers of those there are: only before `intern`.
    fn room(&mut self, n: usize) {
        if self.who.len() + n <= NAMES_KEPT {
            return;
        }
        self.pack();
        // A library that rotates by the thousand: the older steps forget who it was.
        while self.who.len() > NAMES_KEPT * 3 / 4 {
            self.thin();
            self.pack();
        }
    }

    fn intern(&mut self, p: &Part) -> u32 {
        if let Some(&i) = self.index.get(p.info_hash) {
            let known = &mut self.who[i as usize];
            if known.name != p.name {
                known.name = p.name.to_owned();
            }
            known.air = p.air;
            return i;
        }
        let i = self.who.len() as u32;
        self.who.push(Known {
            info_hash: p.info_hash.to_owned(),
            name: p.name.to_owned(),
            air: p.air,
        });
        self.index.insert(p.info_hash.to_owned(), i);
        i
    }

    /// The older half of the steps that name anyone keep their figures alone.
    fn thin(&mut self) {
        for tier in &mut self.tiers {
            let named = || |s: &&mut Step| !s.shares.is_empty();
            let n = tier.steps.iter_mut().filter(named()).count();
            for s in tier.steps.iter_mut().filter(named()).take(n.div_ceil(2)) {
                s.shares = Vec::new();
            }
        }
    }

    /// Forgets the torrents no step names any more.
    fn pack(&mut self) {
        let mut to: Vec<Option<u32>> = vec![None; self.who.len()];
        let mut who = Vec::new();
        for tier in &mut self.tiers {
            tier.close(&self.who);
            for share in tier.steps.iter_mut().flat_map(|s| &mut s.shares) {
                let old = share.who as usize;
                share.who = *to[old].get_or_insert_with(|| {
                    who.push(self.who[old].clone());
                    who.len() as u32 - 1
                });
            }
        }
        self.who = who;
        self.index = self
            .who
            .iter()
            .enumerate()
            .map(|(i, k)| (k.info_hash.clone(), i as u32))
            .collect();
    }

    // ---- a torrent's days ------------------------------------------------------------------------

    /// The quarter of a local day `at` falls into.
    fn quarter(&mut self, at: u64) -> u64 {
        if self.zone.0 != at / 900 {
            self.zone = (at / 900, offset_at(at));
        }
        at.saturating_add_signed(self.zone.1) / QUARTER
    }

    pub fn count_day(&mut self, info_hash: &str, at: u64, up: u64) {
        self.days_since.get_or_insert(at);
        let q = self.quarter(at);
        if !self.days.contains_key(info_hash) {
            self.days.insert(info_hash.to_owned(), Vec::new());
        }
        let Some(days) = self.days.get_mut(info_hash) else {
            return;
        };
        let i = days.partition_point(|&(x, _)| x < q);
        if let Some((_, bytes)) = days.get_mut(i).filter(|(x, _)| *x == q) {
            *bytes = bytes.saturating_add(up);
        } else if i > 0 || days.len() < QUARTERS_KEPT {
            days.insert(i, (q, up));
        }
        if days.len() > QUARTERS_KEPT {
            days.remove(0);
        }
    }

    pub fn upload_days(&self, info_hash: &str, now: u64) -> UploadDays {
        let end = now.saturating_add_signed(offset_at(now)) / QUARTER;
        let mut quarters = vec![0; QUARTERS_KEPT];
        for &(q, bytes) in self.days.get(info_hash).into_iter().flatten() {
            if let Some(age) = end.checked_sub(q)
                && let Some(i) = (QUARTERS_KEPT - 1).checked_sub(age as usize)
            {
                quarters[i] = bytes;
            }
        }
        UploadDays { quarters, end, since_unix: self.days_since }
    }

    /// The torrent left the list: added again, it begins anew.
    pub fn forget(&mut self, info_hash: &str) {
        self.days.remove(info_hash);
    }

    pub(crate) fn keep_only(&mut self, seeds: &[Seed]) {
        let there: std::collections::HashSet<&str> =
            seeds.iter().map(|s| s.info_hash.as_str()).collect();
        self.days.retain(|hash, _| there.contains(hash.as_str()));
    }

    // ---- reading ---------------------------------------------------------------------------------

    fn tier(&self, step: u64) -> Option<&Tier> {
        self.tiers.iter().find(|t| t.step == step)
    }

    /// The whole of `span` up to `now`, a value a step; `secs` is 0 where nothing was counted.
    pub fn history(&self, span: ChartSpan, now: u64) -> History {
        let n = (span.secs() / span.step()) as usize;
        let mut h = History {
            end_unix: now,
            step: span.step(),
            secs: vec![0; n],
            up: vec![0; n],
            air_up: vec![0; n],
            down: vec![0; n],
            disk: vec![0; n],
            peak_up: vec![0; n],
            peak_air_up: vec![0; n],
            peak_down: vec![0; n],
        };
        let Some(tier) = self.tier(span.step()) else {
            return h;
        };
        let last = tier.start(now);
        for s in tier.steps.iter().rev().skip_while(|s| s.at > last) {
            let Some(i) = (n - 1).checked_sub(((last - s.at) / tier.step) as usize) else {
                break;
            };
            h.secs[i] = s.secs as u32;
            [h.up[i], h.air_up[i], h.down[i], h.disk[i]] = s.moved.values();
            // A step that has only begun says nothing of a peak yet, as in the longer steps.
            let rates = if s.secs >= PEAK_SECS { s.rates() } else { [0; 3] };
            let peak: [u64; 3] = std::array::from_fn(|k| s.peak[k].max(rates[k]));
            [h.peak_up[i], h.peak_air_up[i], h.peak_down[i]] = peak;
        }
        h
    }

    /// Who moved the most between two moments, the largest first.
    pub fn window(&self, span: ChartSpan, from: u64, to: u64) -> Vec<WindowShare> {
        let mut all: HashMap<u32, Share> = HashMap::new();
        if let Some(tier) = self.tier(span.step()) {
            let from = tier.start(from);
            let mut take = |share: &Share| {
                all.entry(share.who).and_modify(|s| s.join(share)).or_insert(*share);
            };
            for s in tier.steps.iter().filter(|s| (from..=to).contains(&s.at)) {
                match &tier.open {
                    Some((at, open)) if *at == s.at => open.values().for_each(&mut take),
                    _ => s.shares.iter().for_each(&mut take),
                }
            }
        }
        let mut out: Vec<WindowShare> = all
            .into_values()
            .filter(|s| s.up > 0 || s.down > 0)
            .filter_map(|s| {
                let known = self.who.get(s.who as usize)?;
                Some(WindowShare {
                    info_hash: known.info_hash.clone(),
                    name: known.name.clone(),
                    air: known.air,
                    up: s.up,
                    down: s.down,
                    peers_max: s.peers,
                })
            })
            .collect();
        crate::status::largest_first(&mut out);
        out
    }

    /// The ten-second steps of the half hour before `now`, for the chart's seconds after a
    /// restart: each with its first second, how long it ran, what moved, and who.
    pub(crate) fn recent(&self, now: u64) -> Vec<(u64, u64, Moved, Vec<WindowShare>)> {
        let from = now.saturating_sub(ChartSpan::HalfHour.secs());
        self.tiers[0]
            .steps
            .iter()
            .filter(|s| s.at >= from && s.at + s.secs <= now && s.secs > 0)
            .map(|s| (s.at, s.secs, s.moved, self.window(ChartSpan::Hours3, s.at, s.at)))
            .collect()
    }

    // ---- the hours counted elsewhere -------------------------------------------------------------

    /// The hours the month knows nothing of, from the daily totals and each torrent's last day:
    /// all of them at the first start with this file (`fresh`), those of an older build between
    /// two runs. The daily totals split Air's part by the day, not by the hour, so it is spread
    /// over the day's hours by their upload.
    pub(crate) fn import(
        &mut self,
        daily: &BTreeMap<String, DayTotals>,
        seeds: &[Seed],
        now: u64,
        fresh: bool,
    ) {
        let this_hour = now / 3600;
        let mut who: HashMap<u64, Vec<Part>> = HashMap::new();
        for seed in seeds {
            for (i, &up) in seed.up_hours.aligned(now).iter().enumerate().filter(|(_, up)| **up > 0) {
                let Some(hour) = this_hour.checked_sub(23 - i as u64) else {
                    continue;
                };
                if fresh {
                    self.count_day(&seed.info_hash, hour * 3600, up);
                }
                who.entry(hour).or_default().push(Part {
                    info_hash: &seed.info_hash,
                    name: seed.shown_name(),
                    air: seed.kind == Kind::Air,
                    up,
                    down: 0,
                    peers: 0,
                });
            }
        }
        if fresh {
            self.days_since = Some(this_hour.saturating_sub(23) * 3600);
        }
        for (date, day) in daily.iter().rev().take(32) {
            let Some((hours, date)) = day
                .hours
                .zip(chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
            else {
                continue;
            };
            for h in 0..24u32 {
                let (up, down) = (hours.up[h as usize], hours.down[h as usize]);
                let at = date
                    .and_hms_opt(h, 0, 0)
                    .and_then(|t| Local.from_local_datetime(&t).earliest())
                    .and_then(|t| u64::try_from(t.timestamp()).ok())
                    .filter(|at| *at <= now);
                let Some(at) = at.filter(|_| up > 0 || down > 0) else {
                    continue;
                };
                if self.tiers[3].find(at / 3600 * 3600).is_some() {
                    continue;
                }
                let air = day.air.map_or(up, |air| {
                    (up as f64 * (air.up as f64 / day.up.max(1) as f64).min(1.)) as u64
                });
                let moved = Moved { up, air_up: air, down, disk: down };
                let ran = (now - at).clamp(1, 3600);
                let mut peak = [0; 3];
                if let Some(p) = day.peak.filter(|p| (at..at + 3600).contains(&p.at_unix)) {
                    let fast = p.bytes_per_sec;
                    peak = match p.kind {
                        Kind::Air => [fast, fast, 0],
                        Kind::Intake if down >= up => [0, 0, fast],
                        Kind::Intake => [fast, 0, 0],
                    };
                }
                let parts = who.get(&(at / 3600)).cloned().unwrap_or_default();
                for (step, kept) in TIERS.into_iter().skip(1) {
                    if at + step * (kept as u64) < now {
                        continue;
                    }
                    let n = ran.div_ceil(step);
                    let cut = |v: u64| v / n;
                    let part = Moved::of(moved.values().map(cut));
                    let parts: Vec<Part> =
                        parts.iter().map(|p| Part { up: cut(p.up), ..*p }).collect();
                    for i in 0..n {
                        let start = at + i * step;
                        // The fastest moment belongs to the step it was in.
                        let peak = match day.peak {
                            Some(p) if (start..start + step).contains(&p.at_unix) => peak,
                            _ => [0; 3],
                        };
                        self.fill(step, start, step.min(now + 1 - start), part, peak, &parts);
                    }
                }
            }
        }
    }

    // ---- the file --------------------------------------------------------------------------------

    /// What was kept, and whether there was anything to read.
    pub(crate) fn load(data_dir: &Path) -> (Self, bool) {
        let path = data_dir.join(FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!("cannot read {}: {e}", path.display());
                }
                return (Self::default(), false);
            }
        };
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(doc) => (Self::from_doc(&doc), true),
            Err(e) => {
                tracing::warn!("{} is damaged ({e}); starting a new one", path.display());
                let _ = std::fs::rename(&path, path.with_extension("json.damaged"));
                (Self::default(), false)
            }
        }
    }

    /// Reads what it can: a step or a torrent it does not understand is left out.
    fn from_doc(doc: &Value) -> Self {
        let mut out = Self::default();
        let list = |v: Option<&Value>| v.and_then(Value::as_array).cloned().unwrap_or_default();
        let numbers = |v: &Value| -> Option<Vec<u64>> {
            v.as_array()?.iter().map(Value::as_u64).collect()
        };
        // The places of the list are what the steps point at: a bad entry keeps its own.
        for v in list(doc.get("who")).iter().take(NAMES_KEPT) {
            let text = |i: usize| v.get(i).and_then(Value::as_str).unwrap_or_default().to_owned();
            let known = Known {
                info_hash: text(0),
                name: text(1),
                air: v.get(2).and_then(Value::as_u64) == Some(1),
            };
            if !known.info_hash.is_empty() {
                out.index.insert(known.info_hash.clone(), out.who.len() as u32);
            }
            out.who.push(known);
        }
        for v in list(doc.get("tiers")) {
            let step = v.get("step").and_then(Value::as_u64);
            let Some(tier) = out.tiers.iter_mut().find(|t| Some(t.step) == step) else {
                continue;
            };
            let mut steps: Vec<Step> = list(v.get("rows"))
                .iter()
                .filter_map(numbers)
                .filter_map(|row| {
                    let get = |i: usize| row.get(i).copied().unwrap_or(0);
                    let mut s = Step::new(row.first()?.checked_mul(tier.step)?);
                    s.secs = get(1).min(tier.step);
                    s.moved = Moved::of([get(2), get(3), get(4), get(5)]);
                    s.peak = [get(6), get(7), get(8)];
                    let (parts, _) = row.get(9..).unwrap_or_default().as_chunks::<4>();
                    for &[who, up, down, peers] in parts {
                        let known = usize::try_from(who)
                            .ok()
                            .and_then(|i| out.who.get(i))
                            .is_some_and(|k| !k.info_hash.is_empty());
                        if known {
                            let peers = u32::try_from(peers).unwrap_or(u32::MAX);
                            s.shares.push(Share { who: who as u32, up, down, peers });
                        }
                    }
                    Some(s)
                })
                .collect();
            steps.sort_by_key(|s| s.at);
            steps.dedup_by_key(|s| s.at);
            steps.drain(..steps.len().saturating_sub(tier.cap));
            tier.steps = steps.into();
        }
        out.days_since = doc.get("days_since").and_then(Value::as_u64);
        for (hash, v) in doc.get("days").and_then(Value::as_object).into_iter().flatten() {
            let Some(row) = numbers(v) else {
                continue;
            };
            let Some((&first, kib)) = row.split_first() else {
                continue;
            };
            let mut days: Vec<(u64, u64)> = (first..)
                .zip(kib)
                .filter(|(_, kib)| **kib > 0)
                .map(|(q, kib)| (q, kib.saturating_mul(1024)))
                .collect();
            days.drain(..days.len().saturating_sub(QUARTERS_KEPT));
            out.days.insert(hash.clone(), days);
        }
        out
    }

    fn doc(mut self) -> Vec<u8> {
        #[derive(Serialize)]
        struct Rows {
            step: u64,
            rows: Vec<Vec<u64>>,
        }
        #[derive(Serialize)]
        struct Doc<'a> {
            v: u32,
            /// Info hash, name, 1 for Air's.
            who: Vec<(&'a str, &'a str, u8)>,
            /// A row: its number of whole steps since 1970, the seconds it ran, up, Air's up,
            /// down, written to disk, the three peaks, then four numbers a torrent (its place
            /// in `who`, up, down, peers). Zeros at the end are left out.
            tiers: Vec<Rows>,
            days_since: Option<u64>,
            /// A torrent's first quarter of a day, then KiB in it and in each after it.
            days: BTreeMap<&'a str, Vec<u64>>,
        }
        self.pack();
        let tiers = self
            .tiers
            .iter()
            .map(|t| Rows {
                step: t.step,
                rows: t
                    .steps
                    .iter()
                    .map(|s| {
                        let mut row = vec![s.at / t.step, s.secs];
                        row.extend(s.moved.values());
                        row.extend(s.peak);
                        if s.shares.is_empty() {
                            while row.last() == Some(&0) {
                                row.pop();
                            }
                        }
                        for x in &s.shares {
                            row.extend([u64::from(x.who), x.up, x.down, u64::from(x.peers)]);
                        }
                        row
                    })
                    .collect(),
            })
            .collect();
        let days = self
            .days
            .iter()
            .filter_map(|(hash, v)| {
                let (first, last) = (v.first()?.0, v.last()?.0);
                // A clock that was years off left a lone quarter far from the others: the row
                // would be all zeros between them.
                let first = first.max(last.saturating_sub(QUARTERS_KEPT as u64 * 2));
                let mut row = vec![0; (last - first) as usize + 2];
                row[0] = first;
                for &(q, bytes) in v.iter().filter(|(q, _)| *q >= first) {
                    row[(q - first) as usize + 1] = bytes.div_ceil(1024);
                }
                Some((hash.as_str(), row))
            })
            .collect();
        let doc = Doc {
            v: 1,
            who: self
                .who
                .iter()
                .map(|k| (k.info_hash.as_str(), k.name.as_str(), u8::from(k.air)))
                .collect(),
            tiers,
            days_since: self.days_since,
            days,
        };
        serde_json::to_vec(&doc).unwrap_or_default()
    }

    /// Takes a copy: the engine's lock is not held while it is written.
    pub(crate) fn save(self, data_dir: &Path) -> anyhow::Result<()> {
        write_atomic(&data_dir.join(FILE), &self.doc())
    }
}

/// How far the local time is from UTC at `at`, in seconds.
fn offset_at(at: u64) -> i64 {
    use chrono::Offset as _;
    i64::try_from(at)
        .ok()
        .and_then(|at| Local.timestamp_opt(at, 0).single())
        .map_or(0, |t| i64::from(t.offset().fix().local_minus_utc()))
}

#[cfg(test)]
mod tests;
