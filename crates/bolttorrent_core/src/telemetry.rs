use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use chrono::{DateTime, Local, NaiveDate};

use crate::{
    miles::copy_milestones,
    status::{Event, EventKind, History, Sample, WindowShare, largest_first, sanitize},
    store::{AirHours, CopyMark, DayTotals, Kind, Seed, UpDown, save_json},
    trend::{ChartSpan, Moved, Part, Trend, UploadDays},
};

const EVENT_CAP: usize = 1000;
/// What comes by the hundred (a list of dead trackers, the checks of every start) leaves a full
/// journal before anything else does, until this many of the kind are left.
const ROUTINE_CAPS: [(EventKind, usize); 3] = [
    (EventKind::TrackerError, 200),
    (EventKind::CheckDone, 100),
    (EventKind::Upload, 400),
];
const HISTORY_MINUTES: usize = 30;
const SECONDS_PER_MINUTE: usize = 60;
const HISTORY_SECONDS: usize = HISTORY_MINUTES * SECONDS_PER_MINUTE;

#[derive(Default)]
pub(crate) struct Observation {
    pub traffic: (u64, u64, u64),
    pub checking: bool,
    pub finished: Option<bool>,
    pub errored: bool,
    /// When the torrent was last seen seeding, to add the time since to `seeding_secs`.
    pub seeding_mark: Option<Instant>,
    /// Milliseconds of seeding not yet counted as a whole second.
    pub seeding_carry_ms: u64,
    /// When the download was last seen receiving nothing, and the milliseconds not counted yet.
    stall_mark: Option<Instant>,
    stall_carry_ms: u64,
    /// Since when it runs (not checking, not paused).
    running_since: Option<Instant>,
}

/// What a download is doing, for the time it stands (`Seed::stalled_secs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fetching {
    /// Running and unfinished.
    Going,
    /// Not running, and nobody stopped it: the session starts or stops, or the check every start
    /// begins with. The time stands still, so a restart does not begin it again.
    Held,
    /// Paused, queued, finished or failed.
    Over,
}

/// The longest step of a counter: the PC slept, or the program hung, for the rest.
const LONGEST_STEP_SECS: u64 = 60;

/// How far back the clock may step as part of its ordinary correction.
const CLOCK_SLACK_SECS: u64 = 5;

impl Observation {
    /// Adds the time seeding since the last look to the seed's total.
    pub fn count_seeding(&mut self, seed: &mut Seed, seeding: bool, now: Instant) {
        if !seeding {
            self.seeding_mark = None;
            return;
        }
        if let Some(mark) = self.seeding_mark {
            // `Instant` runs on while the PC sleeps. A night asleep is neither seeding nor idle
            // time: counted, it would reach a share limit (and its action) at the first look.
            let step = u64::try_from(now.saturating_duration_since(mark).as_millis()).unwrap_or(0);
            let ms = self.seeding_carry_ms + step.min(LONGEST_STEP_SECS * 1000);
            seed.seeding_secs = seed.seeding_secs.saturating_add(ms / 1000);
            self.seeding_carry_ms = ms % 1000;
        }
        self.seeding_mark = Some(now);
    }

    /// Adds the time without a received byte since the last look to the seed's `stalled_secs`.
    pub fn count_stall(&mut self, seed: &mut Seed, fetching: Fetching, received: bool, now: Instant) {
        if fetching == Fetching::Over || received {
            seed.stalled_secs = 0;
            self.stall_carry_ms = 0;
        }
        if fetching != Fetching::Going {
            self.stall_mark = None;
            return;
        }
        if let Some(mark) = self.stall_mark.filter(|_| !received) {
            let step = u64::try_from(now.saturating_duration_since(mark).as_millis()).unwrap_or(0);
            let ms = self.stall_carry_ms + step.min(LONGEST_STEP_SECS * 1000);
            seed.stalled_secs = seed.stalled_secs.saturating_add(ms / 1000);
            self.stall_carry_ms = ms % 1000;
        }
        self.stall_mark = Some(now);
    }

    pub fn note_running(&mut self, running: bool, now: Instant) {
        self.running_since = running.then(|| self.running_since.unwrap_or(now));
    }

    pub fn running_secs(&self, now: Instant) -> u64 {
        self.running_since
            .map_or(0, |since| now.saturating_duration_since(since).as_secs())
    }
}

#[derive(Default)]
pub(crate) struct PendingTraffic {
    name: String,
    /// An Air torrent's: the daily history keeps Air's part apart.
    air: bool,
    up: u64,
    down: u64,
    disk: u64,
    peers_max: u32,
}

/// What a tick adds to the day besides its sample: Air's part of the traffic and how many peers
/// exchanged data in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TickDetail {
    pub air: UpDown,
    pub peers: u32,
}

struct Frame {
    sample: Sample,
    /// BoltTorrent ran in this second; false for the time it was closed or the computer slept.
    ran: bool,
    shares: HashMap<String, PendingTraffic>,
}

impl Frame {
    fn empty(at_unix: u64, ran: bool) -> Self {
        Self {
            sample: Sample {
                at_unix,
                up: 0,
                air_up: 0,
                down: 0,
                disk: 0,
            },
            ran,
            shares: HashMap::new(),
        }
    }
}

struct UploadSpell {
    name: String,
    kind: Kind,
    start: u64,
    date: Option<NaiveDate>,
    last: u64,
    bytes: u64,
    peers: u32,
}

impl UploadSpell {
    fn ended(&self, at_unix: u64, date: Option<NaiveDate>) -> bool {
        at_unix.saturating_sub(self.last) >= 600 || date != self.date
    }
}

pub(crate) struct Telemetry {
    path: PathBuf,
    /// Newest first, each with the revision it made.
    events: VecDeque<(u64, Event)>,
    events_rev: u64,
    dirty: bool,
    /// The last half hour, a frame a second without holes.
    history: VecDeque<Frame>,
    /// This run has counted a second: the ones before it are an earlier run's.
    counted: bool,
    /// What is remembered past the half hour; `trend_new`: nothing was kept before this start.
    trend: Trend,
    trend_new: bool,
    pub observed: HashMap<String, Observation>,
    pending: HashMap<String, PendingTraffic>,
    spells: HashMap<String, UploadSpell>,
    /// The incoming counter of Air's session at the last look, and when that was.
    air_seen: Option<(u64, u64)>,
}

impl Telemetry {
    pub fn load(data_dir: &Path) -> anyhow::Result<Self> {
        let path = data_dir.join("events.json");
        let mut events: VecDeque<Event> = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(events) => events,
                Err(e) => {
                    tracing::warn!(
                        "{} is damaged ({e}); starting a new journal",
                        path.display()
                    );
                    let _ = std::fs::rename(&path, path.with_extension("json.damaged"));
                    VecDeque::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => VecDeque::new(),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        events.truncate(EVENT_CAP);
        let events_rev = events.len() as u64;
        let (trend, kept) = Trend::load(data_dir);
        let mut out = Self {
            path,
            events_rev,
            events: (1..=events_rev).rev().zip(events).collect(),
            dirty: false,
            history: VecDeque::new(),
            counted: false,
            trend,
            trend_new: !kept,
            observed: HashMap::new(),
            pending: HashMap::new(),
            spells: HashMap::new(),
            air_seen: None,
        };
        out.resume(unix_now());
        Ok(out)
    }

    /// The half hour goes on over a restart: its seconds before this start are those of the ten
    /// second steps kept.
    fn resume(&mut self, now: u64) {
        for (at, secs, moved, shares) in self.trend.recent(now) {
            self.pad(at, false);
            // The whole of a step, the rest of the division in its first second.
            let of = |v: u64, i: u64| v / secs + if i == 0 { v % secs } else { 0 };
            for i in 0..secs {
                let mut frame = Frame::empty(at + i, true);
                frame.sample.up = of(moved.up, i);
                frame.sample.air_up = of(moved.air_up, i);
                frame.sample.down = of(moved.down, i);
                frame.sample.disk = of(moved.disk, i);
                frame.shares = shares
                    .iter()
                    .map(|s| {
                        let share = PendingTraffic {
                            name: s.name.clone(),
                            air: s.air,
                            up: of(s.up, i),
                            down: of(s.down, i),
                            disk: 0,
                            peers_max: s.peers_max,
                        };
                        (s.info_hash.clone(), share)
                    })
                    .collect();
                self.push_frame(frame);
            }
        }
    }

    /// Frames for the seconds between the last one and `at_unix`, with nothing moved in them.
    fn pad(&mut self, at_unix: u64, ran: bool) {
        let Some(last) = self.history.back().map(|f| f.sample.at_unix) else {
            return;
        };
        let start = (last + 1).max(at_unix.saturating_sub(HISTORY_SECONDS as u64 - 1));
        for at_unix in start..at_unix {
            self.push_frame(Frame::empty(at_unix, ran));
        }
    }

    /// What the list knows, at the start: the hours the long history misses, and the torrents
    /// that are still there.
    pub fn settle(&mut self, daily: &BTreeMap<String, DayTotals>, seeds: &[Seed], now: u64) {
        self.trend.import(daily, seeds, now, self.trend_new);
        self.trend.keep_only(seeds);
    }

    /// A copy to write with no lock held.
    pub fn trend(&self) -> Trend {
        self.trend.clone()
    }

    pub fn record_event(&mut self, kind: EventKind, seed: Option<&Seed>, text: &str) {
        self.record_event_at(kind, seed, text, unix_now());
    }

    fn record_event_at(&mut self, kind: EventKind, seed: Option<&Seed>, text: &str, at_unix: u64) {
        self.push_event(
            kind,
            seed.map(|s| s.kind),
            seed.map(|s| (s.info_hash.as_str(), s.shown_name())),
            text,
            at_unix,
        );
    }

    pub fn record_link_event(&mut self, kind: EventKind, scope: Kind, text: &str) {
        self.push_event(kind, Some(scope), None, text, unix_now());
    }

    fn push_event(
        &mut self,
        kind: EventKind,
        scope: Option<Kind>,
        torrent: Option<(&str, &str)>,
        text: &str,
        at_unix: u64,
    ) {
        self.events_rev += 1;
        let event = Event {
            at_unix,
            kind,
            scope,
            info_hash: torrent.map(|(hash, _)| hash.to_owned()),
            name: torrent.map(|(_, name)| name.to_owned()),
            text: sanitize(text),
        };
        self.events.push_front((self.events_rev, event));
        if self.events.len() > EVENT_CAP {
            self.drop_one_event();
        }
        self.dirty = true;
    }

    /// Makes room in a full journal: the oldest of a routine kind that has more than its share,
    /// else the oldest of all.
    fn drop_one_event(&mut self) {
        let too_many = |kind: EventKind| {
            ROUTINE_CAPS.iter().any(|&(routine, cap)| {
                routine == kind && self.events.iter().filter(|(_, e)| e.kind == kind).count() > cap
            })
        };
        let crowded: Vec<EventKind> = ROUTINE_CAPS
            .iter()
            .map(|&(kind, _)| kind)
            .filter(|&kind| too_many(kind))
            .collect();
        match self
            .events
            .iter()
            .rposition(|(_, e)| crowded.contains(&e.kind))
        {
            Some(oldest) => {
                self.events.remove(oldest);
            }
            None => {
                self.events.pop_back();
            }
        }
    }

    pub fn save_events(&mut self) -> anyhow::Result<()> {
        if self.dirty {
            let events: Vec<&Event> = self.events.iter().map(|(_, e)| e).collect();
            save_json(&self.path, &events)?;
            self.dirty = false;
        }
        Ok(())
    }

    pub fn events_rev(&self) -> u64 {
        self.events_rev
    }

    pub fn events(&self) -> Vec<Event> {
        self.events.iter().map(|(_, e)| e.clone()).collect()
    }

    pub fn events_since(&self, revision: u64) -> (u64, Vec<Event>) {
        let new = self.events.iter().take_while(|(rev, _)| *rev > revision);
        (self.events_rev, new.map(|(_, e)| e.clone()).collect())
    }

    pub fn update_copy_marks(
        &mut self,
        seed: &mut Seed,
        selected_bytes: u64,
        at_unix: u64,
    ) -> bool {
        let total = seed.uploaded_total.checked_div(selected_bytes).unwrap_or(0);
        let first_copy_unix = seed.first_copy_unix;
        let reached = copy_milestones().take_while(|&copies| {
            u64::from(copies) <= total || (copies == 1 && first_copy_unix.is_some())
        });
        if seed.copy_marks_since.is_none() {
            seed.copy_marks.extend(reached.map(|copies| CopyMark {
                copies,
                at_unix: if copies == 1 { first_copy_unix } else { None },
            }));
            seed.copy_marks_since = Some(at_unix);
            return true;
        }
        let mut highest = None;
        for copies in reached {
            if seed.copy_marks.iter().any(|mark| mark.copies == copies) {
                continue;
            }
            seed.copy_marks.push(CopyMark {
                copies,
                at_unix: Some(if copies == 1 {
                    first_copy_unix.unwrap_or(at_unix)
                } else {
                    at_unix
                }),
            });
            if copies == 1 && first_copy_unix.is_none() {
                seed.first_copy_unix = Some(at_unix);
                self.record_event_at(
                    EventKind::FirstCopy,
                    Some(seed),
                    "Uploaded one full copy",
                    at_unix,
                );
            }
            highest = Some(copies);
        }
        if let Some(copies) = highest.filter(|&copies| copies > 1) {
            self.record_event_at(EventKind::Copies, Some(seed), &copies.to_string(), at_unix);
        }
        highest.is_some()
    }

    pub fn add_traffic(&mut self, seed: &mut Seed, now: (u64, u64, u64), peers: u32, at_unix: u64) {
        let last = &mut self
            .observed
            .entry(seed.info_hash.clone())
            .or_default()
            .traffic;
        let up = counter_delta(last.0, now.0);
        let down = counter_delta(last.1, now.1);
        let disk = counter_delta(last.2, now.2);
        *last = now;
        seed.uploaded_total = seed.uploaded_total.saturating_add(up);
        seed.downloaded_total = seed.downloaded_total.saturating_add(down);
        if up > 0 {
            seed.up_hours.add(at_unix, up);
            self.trend.count_day(&seed.info_hash, at_unix, up);
            self.add_spell_upload(seed, up, peers, at_unix);
        }
        if up != 0 || down != 0 || disk != 0 {
            let pending = self
                .pending
                .entry(seed.info_hash.clone())
                .or_insert_with(|| PendingTraffic {
                    name: seed.shown_name().to_owned(),
                    air: seed.kind == Kind::Air,
                    ..Default::default()
                });
            pending.up = pending.up.saturating_add(up);
            pending.down = pending.down.saturating_add(down);
            pending.disk = pending.disk.saturating_add(disk);
            pending.peers_max = pending.peers_max.max(peers);
        }
    }

    /// A look at Air's running session: the peers that connected since the last one, and the
    /// time it ran.
    pub fn count_air(&mut self, hours: &mut AirHours, incoming: u64, at_unix: u64) {
        let (seen, last) = self.air_seen.unwrap_or((0, at_unix));
        let secs = at_unix.saturating_sub(last).min(LONGEST_STEP_SECS);
        hours.add(at_unix, counter_delta(seen, incoming), secs);
        self.air_seen = Some((incoming, at_unix));
    }

    /// Air's session is over: the next one counts from zero.
    pub fn air_stopped(&mut self) {
        self.air_seen = None;
    }

    fn add_spell_upload(&mut self, seed: &Seed, up: u64, peers: u32, at_unix: u64) {
        let date = local_date(at_unix);
        // A refresh can see fresh traffic before the next tick closes the previous spell.
        if self
            .spells
            .get(&seed.info_hash)
            .is_some_and(|s| s.ended(at_unix, date))
            && let Some(spell) = self.spells.remove(&seed.info_hash)
        {
            self.record_upload_spell(&seed.info_hash, spell);
        }
        let spell = self
            .spells
            .entry(seed.info_hash.clone())
            .or_insert_with(|| UploadSpell {
                name: seed.shown_name().to_owned(),
                kind: seed.kind,
                start: at_unix,
                date,
                last: at_unix,
                bytes: 0,
                peers: 0,
            });
        spell.last = spell.last.max(at_unix);
        spell.bytes = spell.bytes.saturating_add(up);
        spell.peers = spell.peers.max(peers);
    }

    /// A spell that ended goes into the journal at the time of its last upload, so it stays on
    /// the day its traffic went out (a spell cut by midnight is dated 23:59, not 00:00).
    fn record_upload_spell(&mut self, hash: &str, spell: UploadSpell) {
        if spell.bytes >= 64 * 1024 {
            let secs = spell.last.saturating_sub(spell.start).saturating_add(1);
            let text = format!("bytes={};secs={secs};peers={}", spell.bytes, spell.peers);
            self.push_event(
                EventKind::Upload,
                Some(spell.kind),
                Some((hash, &spell.name)),
                &text,
                spell.last,
            );
        }
    }

    /// A tab's session stops (the app closes, the adapter goes): its spells of uploading end
    /// here and go into the journal, instead of being lost with the memory they live in.
    pub fn close_spells(&mut self, kind: Kind) {
        let ended: Vec<_> = self
            .spells
            .extract_if(|_, spell| spell.kind == kind)
            .collect();
        for (hash, spell) in ended {
            self.record_upload_spell(&hash, spell);
        }
    }

    pub fn remove_seed(&mut self, hash: &str) {
        self.observed.remove(hash);
        self.spells.remove(hash);
        self.trend.forget(hash);
    }

    pub fn tick(&mut self, at_unix: u64) -> (Sample, TickDetail) {
        self.follow_clock(at_unix);
        if !self.spells.is_empty() {
            let date = local_date(at_unix);
            let ended: Vec<_> = self
                .spells
                .extract_if(|_, spell| spell.ended(at_unix, date))
                .collect();
            for (hash, spell) in ended {
                self.record_upload_spell(&hash, spell);
            }
        }
        let mut sample = Sample {
            at_unix,
            up: 0,
            air_up: 0,
            down: 0,
            disk: 0,
        };
        let mut detail = TickDetail::default();
        let shares = std::mem::take(&mut self.pending);
        for traffic in shares.values() {
            sample.up = sample.up.saturating_add(traffic.up);
            sample.down = sample.down.saturating_add(traffic.down);
            sample.disk = sample.disk.saturating_add(traffic.disk);
            if traffic.air {
                detail.air.up = detail.air.up.saturating_add(traffic.up);
                detail.air.down = detail.air.down.saturating_add(traffic.down);
            }
            detail.peers = detail.peers.saturating_add(traffic.peers_max);
        }
        sample.air_up = detail.air.up;
        let moved = Moved {
            up: sample.up,
            air_up: sample.air_up,
            down: sample.down,
            disk: sample.disk,
        };
        let parts = shares
            .iter()
            .filter(|(_, s)| s.up > 0 || s.down > 0)
            .map(|(hash, s)| Part {
                info_hash: hash,
                name: &s.name,
                air: s.air,
                up: s.up,
                down: s.down,
                peers: s.peers_max,
            });
        self.trend.add(at_unix, moved, parts);
        let first = !std::mem::replace(&mut self.counted, true);
        if let Some(last) = self.history.back_mut()
            && sample.at_unix <= last.sample.at_unix
        {
            sample.at_unix = last.sample.at_unix;
            last.sample.up = last.sample.up.saturating_add(sample.up);
            last.sample.air_up = last.sample.air_up.saturating_add(sample.air_up);
            last.sample.down = last.sample.down.saturating_add(sample.down);
            last.sample.disk = last.sample.disk.saturating_add(sample.disk);
            last.ran = true;
            for (hash, share) in shares {
                let prev = last.shares.entry(hash).or_insert_with(|| PendingTraffic {
                    name: share.name.clone(),
                    air: share.air,
                    ..Default::default()
                });
                prev.up = prev.up.saturating_add(share.up);
                prev.down = prev.down.saturating_add(share.down);
                prev.peers_max = prev.peers_max.max(share.peers_max);
            }
        } else {
            // A look that came late still looked; after a minute the computer slept, and before
            // the first look BoltTorrent was closed.
            let late = self
                .history
                .back()
                .is_some_and(|f| at_unix - f.sample.at_unix <= LONGEST_STEP_SECS);
            self.pad(at_unix, late && !first);
            self.push_frame(Frame { sample, ran: true, shares });
        }
        (sample, detail)
    }

    /// The clock was set back (a PC that started with a wrong time, then asked a time server):
    /// what was recorded moves with it, so the graph goes on from here. Without this every
    /// second would be added to the last one until the clock is there again.
    fn follow_clock(&mut self, at_unix: u64) {
        let Some(last) = self.history.back().map(|f| f.sample.at_unix) else {
            return;
        };
        if at_unix.saturating_add(CLOCK_SLACK_SECS) >= last {
            return;
        }
        let back = last - at_unix + 1;
        for frame in &mut self.history {
            frame.sample.at_unix = frame.sample.at_unix.saturating_sub(back);
        }
        for spell in self.spells.values_mut() {
            spell.start = spell.start.saturating_sub(back);
            spell.last = spell.last.saturating_sub(back);
            spell.date = local_date(spell.start);
        }
        self.trend.set_back(back);
    }

    fn push_frame(&mut self, frame: Frame) {
        if self.history.len() == HISTORY_SECONDS {
            self.history.pop_front();
        }
        self.history.push_back(frame);
    }

    /// The last second this run counted.
    pub fn sample(&self) -> Option<Sample> {
        self.history
            .back()
            .filter(|_| self.counted)
            .map(|frame| frame.sample)
    }

    pub fn history(&self, span: ChartSpan) -> History {
        let last = self.history.back().map(|f| f.sample.at_unix);
        if span != ChartSpan::HalfHour {
            return self.trend.history(span, last.unwrap_or_else(unix_now));
        }
        History {
            end_unix: last.unwrap_or(0),
            step: 1,
            secs: self.history.iter().map(|f| u32::from(f.ran)).collect(),
            up: self.history.iter().map(|f| f.sample.up).collect(),
            air_up: self.history.iter().map(|f| f.sample.air_up).collect(),
            down: self.history.iter().map(|f| f.sample.down).collect(),
            disk: self.history.iter().map(|f| f.sample.disk).collect(),
            ..History::default()
        }
    }

    pub fn minutes(&self, hash: &str) -> Vec<u64> {
        let mut buckets = vec![0u64; HISTORY_MINUTES];
        for (age, frame) in self.history.iter().rev().enumerate() {
            if let Some(share) = frame.shares.get(hash) {
                let bucket = &mut buckets[HISTORY_MINUTES - 1 - age / SECONDS_PER_MINUTE];
                *bucket = bucket.saturating_add(share.up);
            }
        }
        buckets
    }

    pub fn upload_days(&self, hash: &str) -> UploadDays {
        self.trend.upload_days(hash, unix_now())
    }

    pub fn window(&self, span: ChartSpan, from_unix: u64, to_unix: u64) -> Vec<WindowShare> {
        if span != ChartSpan::HalfHour {
            return self.trend.window(span, from_unix, to_unix);
        }
        let mut totals: HashMap<&str, WindowShare> = HashMap::new();
        for frame in &self.history {
            if !(from_unix..=to_unix).contains(&frame.sample.at_unix) {
                continue;
            }
            for (hash, share) in &frame.shares {
                let total = totals.entry(hash).or_insert_with(|| WindowShare {
                    info_hash: hash.clone(),
                    name: share.name.clone(),
                    air: share.air,
                    up: 0,
                    down: 0,
                    peers_max: 0,
                });
                total.up = total.up.saturating_add(share.up);
                total.down = total.down.saturating_add(share.down);
                total.peers_max = total.peers_max.max(share.peers_max);
            }
        }
        let mut shares: Vec<_> = totals
            .into_values()
            .filter(|s| s.up > 0 || s.down > 0)
            .collect();
        largest_first(&mut shares);
        shares
    }
}

fn counter_delta(last: u64, now: u64) -> u64 {
    now.checked_sub(last).unwrap_or(now)
}

fn local_date(at_unix: u64) -> Option<NaiveDate> {
    DateTime::from_timestamp(i64::try_from(at_unix).ok()?, 0)
        .map(|time| time.with_timezone(&Local).date_naive())
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn a_tick_tells_airs_part_and_the_peers_that_exchanged_data() {
        let dir = tempfile::tempdir().unwrap();
        let mut telemetry = Telemetry::load(dir.path()).unwrap();
        let seed = |hash: &str, kind| Seed {
            info_hash: hash.into(),
            kind,
            ..Seed::default()
        };
        let (mut air, mut intake, mut idle) = (
            seed("a", Kind::Air),
            seed("b", Kind::Intake),
            seed("c", Kind::Intake),
        );
        telemetry.add_traffic(&mut air, (100, 0, 0), 7, 1000);
        telemetry.add_traffic(&mut intake, (30, 500, 500), 20, 1000);
        telemetry.add_traffic(&mut idle, (0, 0, 0), 50, 1000);
        let (sample, detail) = telemetry.tick(1000);
        assert_eq!((sample.up, sample.down), (130, 500));
        assert_eq!(detail.air, UpDown { up: 100, down: 0 });
        assert_eq!(sample.air_up, 100);
        assert_eq!(telemetry.history(ChartSpan::HalfHour).air_up, [100]);
        // The idle torrent moved nothing: its peers did not exchange data.
        assert_eq!(detail.peers, 27);
        let (sample, detail) = telemetry.tick(1001);
        assert_eq!((sample.up, detail), (0, TickDetail::default()));
    }

    #[test]
    fn live_copy_marks_keep_all_crossings_and_log_the_highest() {
        let dir = tempfile::tempdir().unwrap();
        let mut telemetry = Telemetry::load(dir.path()).unwrap();
        let mut seed = Seed {
            info_hash: "copies".into(),
            copy_marks_since: Some(98),
            ..Seed::default()
        };
        for (uploaded, at_unix, new_marks, event, text) in [
            (
                100,
                100,
                &[1][..],
                EventKind::FirstCopy,
                "Uploaded one full copy",
            ),
            (210, 110, &[2][..], EventKind::Copies, "2"),
            (510, 120, &[5][..], EventKind::Copies, "5"),
            (5000, 130, &[10, 20, 50][..], EventKind::Copies, "50"),
            // The marks do not stop at a thousand.
            (
                210_000,
                140,
                &[100, 200, 500, 1000, 2000][..],
                EventKind::Copies,
                "2000",
            ),
        ] {
            let revision = telemetry.events_rev();
            let previous_marks = seed.copy_marks.len();
            seed.uploaded_total = uploaded;
            assert!(telemetry.update_copy_marks(&mut seed, 100, at_unix));
            let expected: Vec<_> = new_marks
                .iter()
                .map(|&copies| CopyMark {
                    copies,
                    at_unix: Some(at_unix),
                })
                .collect();
            assert_eq!(seed.copy_marks[previous_marks..], expected);
            let (_, events) = telemetry.events_since(revision);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].kind, event);
            assert_eq!(events[0].text, text);
            assert_eq!(events[0].at_unix, at_unix);
            assert_eq!(events[0].info_hash.as_deref(), Some("copies"));
            assert!(!telemetry.update_copy_marks(&mut seed, 100, at_unix + 1));
            assert_eq!(telemetry.events_rev(), revision + 1);
        }
        assert_eq!(seed.first_copy_unix, Some(100));
    }

    #[test]
    fn hourly_upload_uses_deltas_and_keeps_a_rolling_clock_window() {
        let dir = tempfile::tempdir().unwrap();
        let mut telemetry = Telemetry::load(dir.path()).unwrap();
        let mut seed = Seed::default();
        let hour = 3600;
        telemetry.add_traffic(&mut seed, (11, 0, 0), 0, 10 * hour + 59);
        telemetry.add_traffic(&mut seed, (11, 5, 0), 0, 10 * hour + 60);
        telemetry.add_traffic(&mut seed, (18, 5, 0), 0, 11 * hour - 1);
        telemetry.add_traffic(&mut seed, (49, 5, 0), 0, 12 * hour);
        assert_eq!(&seed.up_hours.aligned(12 * hour)[21..], &[18, 0, 31]);
        assert_eq!(&seed.up_hours.aligned(13 * hour)[20..], &[18, 0, 31, 0]);

        let stored = serde_json::to_string(&seed).unwrap();
        let mut seed: Seed = serde_json::from_str(&stored).unwrap();
        let aligned = seed.up_hours.aligned(34 * hour);
        assert_eq!(aligned.len(), 24);
        assert_eq!(&aligned[..2], &[0, 31]);
        assert_eq!(aligned[2..], [0; 22]);
        telemetry.add_traffic(&mut seed, (52, 5, 0), 0, 36 * hour);
        assert_eq!(seed.up_hours.aligned(36 * hour)[23], 3);
        assert_eq!(seed.up_hours.aligned(36 * hour)[..23], [0; 23]);
        assert_eq!(seed.up_hours.aligned(60 * hour), [0; 24]);
    }

    #[test]
    fn airs_incoming_is_counted_by_the_clock_hour_and_unknown_before() {
        let dir = tempfile::tempdir().unwrap();
        let mut telemetry = Telemetry::load(dir.path()).unwrap();
        let mut hours = AirHours::default();
        let hour = 3600;
        let cell = |incoming, up_secs| Some(crate::store::AirHour { incoming, up_secs });
        assert_eq!(hours.aligned(100 * hour), [None; 24], "nothing counted yet");

        telemetry.count_air(&mut hours, 0, 100 * hour + 3590);
        telemetry.count_air(&mut hours, 2, 100 * hour + 3595);
        telemetry.count_air(&mut hours, 5, 101 * hour + 5);
        let now = hours.aligned(101 * hour + 5);
        assert_eq!(now[21], None, "before the counting began");
        assert_eq!(now[22..], [cell(2, 5), cell(3, 10)]);

        // The next session counts from zero, and the time between them is not Air's.
        telemetry.air_stopped();
        telemetry.count_air(&mut hours, 1, 103 * hour);
        telemetry.count_air(&mut hours, 1, 103 * hour + 1);
        let now = hours.aligned(103 * hour + 1);
        assert_eq!(now[20..], [cell(2, 5), cell(3, 10), cell(0, 0), cell(1, 1)]);
        // A PC that slept for hours did not listen all that time.
        telemetry.count_air(&mut hours, 1, 106 * hour);
        assert_eq!(hours.aligned(106 * hour)[23], cell(0, LONGEST_STEP_SECS));

        // Saved and read back; a day later nothing of it is left, and the zeros are facts.
        let text = serde_json::to_string(&hours).unwrap();
        let back: AirHours = serde_json::from_str(&text).unwrap();
        assert_eq!(back.aligned(106 * hour), hours.aligned(106 * hour));
        assert_eq!(back.aligned(200 * hour), [cell(0, 0); 24]);
    }

    #[test]
    fn a_download_stands_until_a_byte_comes_or_it_is_stopped() {
        let start = Instant::now();
        let at = |secs: u64| start + std::time::Duration::from_secs(secs);
        let mut obs = Observation::default();
        let mut seed = Seed::default();
        let mut look = |obs: &mut Observation, fetching, received, secs| {
            obs.count_stall(&mut seed, fetching, received, at(secs));
            seed.stalled_secs
        };
        use Fetching::*;
        assert_eq!(look(&mut obs, Going, false, 0), 0, "the first look starts the clock");
        assert_eq!(look(&mut obs, Going, false, 20), 20);
        // The session restarts: the time waits for it, and the stop itself is not counted.
        assert_eq!(look(&mut obs, Held, false, 30), 20);
        let mut obs = Observation::default();
        assert_eq!(look(&mut obs, Held, false, 500), 20, "the check at a start");
        assert_eq!(look(&mut obs, Going, false, 510), 20);
        assert_eq!(look(&mut obs, Going, false, 515), 25);
        // The PC slept for ten hours: a minute of it counts.
        assert_eq!(look(&mut obs, Going, false, 36_515), 25 + LONGEST_STEP_SECS);
        assert_eq!(look(&mut obs, Going, true, 36_516), 0, "a byte came");
        assert_eq!(look(&mut obs, Going, false, 36_520), 4);
        assert_eq!(look(&mut obs, Over, false, 36_521), 0, "paused, queued or finished");
        assert_eq!(look(&mut obs, Going, false, 36_600), 0);

        obs.note_running(true, at(100));
        obs.note_running(true, at(160));
        assert_eq!(obs.running_secs(at(161)), 61);
        obs.note_running(false, at(170));
        assert_eq!(obs.running_secs(at(171)), 0);
    }

    #[test]
    fn dead_trackers_and_checks_do_not_empty_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let mut telemetry = Telemetry::load(dir.path()).unwrap();
        let seed = Seed::default();
        telemetry.record_link_event(EventKind::AdapterLost, Kind::Air, "gone");
        telemetry.record_event(EventKind::DownloadDone, Some(&seed), "done");
        for i in 0..1500 {
            telemetry.record_event(EventKind::TrackerError, Some(&seed), &i.to_string());
            telemetry.record_event(EventKind::CheckDone, Some(&seed), "");
        }
        let events = telemetry.events();
        assert_eq!(events.len(), EVENT_CAP);
        let last = &events[EVENT_CAP - 2..];
        assert_eq!(last[0].kind, EventKind::DownloadDone);
        assert_eq!(last[1].kind, EventKind::AdapterLost);
        let newest = events.iter().find(|e| e.kind == EventKind::TrackerError);
        assert_eq!(newest.unwrap().text, "1499");

        // What is new since a revision is told by the revision, not by the place in the list
        // or the clock.
        let rev = telemetry.events_rev();
        telemetry.record_event_at(EventKind::Added, Some(&seed), "", 5);
        telemetry.record_event_at(EventKind::TrackerError, Some(&seed), "", 4);
        let (now, new) = telemetry.events_since(rev);
        let kinds: Vec<_> = new.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [EventKind::TrackerError, EventKind::Added]);
        assert!(telemetry.events_since(now).1.is_empty());
        assert!(telemetry.events_since(u64::MAX).1.is_empty());

        // Read back in the same order.
        telemetry.save_events().unwrap();
        let back = Telemetry::load(dir.path()).unwrap();
        let order = |t: &Telemetry| -> Vec<_> {
            let events = t.events();
            events.into_iter().map(|e| (e.at_unix, e.kind, e.text)).collect()
        };
        assert_eq!(order(&back), order(&telemetry));
        assert!(back.events_since(back.events_rev()).1.is_empty());
        assert_eq!(back.events_since(back.events_rev() - 1).1.len(), 1);
    }

    #[test]
    fn a_clock_set_back_takes_the_graph_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut telemetry = Telemetry::load(dir.path()).unwrap();
        let mut seed = Seed {
            info_hash: "a".into(),
            ..Seed::default()
        };
        for (at_unix, up) in [(20_000, 100), (20_001, 300)] {
            telemetry.add_traffic(&mut seed, (up, 0, 0), 1, at_unix);
            telemetry.tick(at_unix);
        }
        // Nearly three hours back.
        for (at_unix, up) in [(10_000, 700), (10_001, 800), (10_002, 800)] {
            telemetry.add_traffic(&mut seed, (up, 0, 0), 1, at_unix);
            telemetry.tick(at_unix);
        }
        let history = telemetry.history(ChartSpan::HalfHour);
        assert_eq!(history.up, [100, 200, 400, 100, 0], "a second stays a second");
        assert_eq!(history.end_unix, 10_002);
        assert_eq!(telemetry.window(ChartSpan::HalfHour, 9_998, 9_999)[0].up, 300, "the old seconds moved along");

        // An ordinary correction of a second is folded into the last one, as before.
        telemetry.add_traffic(&mut seed, (850, 0, 0), 1, 10_001);
        telemetry.tick(10_001);
        assert_eq!(telemetry.history(ChartSpan::HalfHour).up, [100, 200, 400, 100, 50]);
        assert_eq!(telemetry.history(ChartSpan::HalfHour).end_unix, 10_002);
    }

    #[test]
    fn a_night_asleep_is_not_seeding_time_and_reaches_no_limit() {
        let start = Instant::now();
        let at = |secs: u64| start + std::time::Duration::from_secs(secs);
        let mut obs = Observation::default();
        let mut seed = Seed::default();
        obs.count_seeding(&mut seed, true, at(0));
        obs.count_seeding(&mut seed, true, at(10));
        assert_eq!(seed.seeding_secs, 10);
        // Ten hours of sleep between two looks.
        let before = seed.seeding_secs;
        obs.count_seeding(&mut seed, true, at(36_010));
        assert_eq!(seed.seeding_secs, 10 + LONGEST_STEP_SECS);
        // The idle time grows by the same step (`collect`): an hour's limit is far away.
        let step = seed.seeding_secs - before;
        crate::share::count_idle(&mut seed, step, false);
        let limits = crate::share::Resolved {
            ratio: None,
            seed_time_mins: Some(60),
            inactive_mins: Some(60),
            action: crate::share::ShareAction::RemoveWithFiles,
            match_all: false,
        };
        assert_eq!(crate::share::reached(&seed, 1, &limits), None);
        obs.count_seeding(&mut seed, true, at(36_015));
        assert_eq!(seed.seeding_secs, 15 + LONGEST_STEP_SECS);
    }

    #[test]
    fn minutes_are_per_torrent_and_end_at_the_last_frame() {
        let dir = tempfile::tempdir().unwrap();
        let mut telemetry = Telemetry::load(dir.path()).unwrap();
        let mut a = Seed {
            info_hash: "a".into(),
            ..Seed::default()
        };
        let mut b = Seed {
            info_hash: "b".into(),
            ..Seed::default()
        };
        assert_eq!(telemetry.minutes("a"), vec![0; 30]);
        for (at_unix, a_up, b_up) in [
            (1000, 5, 60),
            (1059, 15, 70),
            (1060, 40, 100),
            (1060, 42, 101),
            (1119, 49, 103),
        ] {
            telemetry.add_traffic(&mut a, (a_up, 200, 0), 0, at_unix);
            telemetry.add_traffic(&mut b, (b_up, 0, 0), 0, at_unix);
            telemetry.tick(at_unix);
        }
        let mut expected = vec![0; 30];
        expected[28..].copy_from_slice(&[15, 34]);
        assert_eq!(telemetry.minutes("a"), expected);
        expected[28..].copy_from_slice(&[70, 33]);
        assert_eq!(telemetry.minutes("b"), expected);
        assert_eq!(telemetry.minutes("missing"), vec![0; 30]);
        telemetry.tick(2859);
        let mut expected = vec![0; 30];
        expected[0] = 34;
        assert_eq!(telemetry.minutes("a"), expected);
    }

    #[test]
    fn upload_spells_end_after_ten_quiet_minutes_and_skip_small_or_removed_spells() {
        let dir = tempfile::tempdir().unwrap();
        let mut telemetry = Telemetry::load(dir.path()).unwrap();
        let mut seed = Seed {
            info_hash: "upload".into(),
            display_name: Some("Shown name".into()),
            kind: Kind::Intake,
            ..Seed::default()
        };
        let start = Local
            .with_ymd_and_hms(2025, 1, 15, 12, 0, 0)
            .unwrap()
            .timestamp() as u64;
        telemetry.add_traffic(&mut seed, (40_000, 0, 0), 7, start);
        telemetry.add_traffic(&mut seed, (65_536, 0, 0), 3, start + 5);
        telemetry.tick(start + 604);
        assert!(telemetry.events().is_empty());
        telemetry.tick(start + 605);
        let events = telemetry.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::Upload);
        assert_eq!(events[0].scope, Some(Kind::Intake));
        assert_eq!(events[0].info_hash.as_deref(), Some("upload"));
        assert_eq!(events[0].name.as_deref(), Some("Shown name"));
        assert_eq!(events[0].text, "bytes=65536;secs=6;peers=7");

        telemetry.add_traffic(&mut seed, (131_071, 0, 0), 1, start + 606);
        telemetry.tick(start + 1206);
        telemetry.add_traffic(&mut seed, (262_144, 0, 0), 1, start + 1207);
        telemetry.remove_seed("upload");
        telemetry.tick(start + 1807);
        assert_eq!(telemetry.events().len(), 1);
    }

    #[test]
    fn local_midnight_splits_a_continuous_upload() {
        let dir = tempfile::tempdir().unwrap();
        let mut telemetry = Telemetry::load(dir.path()).unwrap();
        let mut seed = Seed::default();
        let midnight = Local
            .with_ymd_and_hms(2025, 1, 16, 0, 0, 0)
            .unwrap()
            .timestamp() as u64;
        telemetry.add_traffic(&mut seed, (70_000, 0, 0), 2, midnight - 1);
        telemetry.tick(midnight);
        let events = telemetry.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "bytes=70000;secs=1;peers=2");
        // It stays on the day its traffic went out.
        assert_eq!(events[0].at_unix, midnight - 1);

        let midnight = Local
            .with_ymd_and_hms(2025, 1, 17, 0, 0, 0)
            .unwrap()
            .timestamp() as u64;
        telemetry.add_traffic(&mut seed, (145_000, 0, 0), 3, midnight - 1);
        telemetry.add_traffic(&mut seed, (225_000, 0, 0), 4, midnight);
        telemetry.tick(midnight);
        let events = telemetry.events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].text, "bytes=75000;secs=1;peers=3");
        telemetry.tick(midnight + 600);
        assert_eq!(telemetry.events()[0].text, "bytes=80000;secs=1;peers=4");
    }

    #[test]
    fn a_stopping_session_ends_its_spells_and_keeps_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let mut telemetry = Telemetry::load(dir.path()).unwrap();
        let mut air = Seed {
            info_hash: "air".into(),
            kind: Kind::Air,
            ..Seed::default()
        };
        let mut intake = Seed {
            info_hash: "intake".into(),
            kind: Kind::Intake,
            ..Seed::default()
        };
        telemetry.add_traffic(&mut air, (100_000, 0, 0), 2, 1_000);
        telemetry.add_traffic(&mut air, (200_000, 0, 0), 2, 1_030);
        telemetry.add_traffic(&mut intake, (100_000, 0, 0), 1, 1_030);
        telemetry.close_spells(Kind::Air);
        let events = telemetry.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].info_hash.as_deref(), Some("air"));
        assert_eq!(events[0].text, "bytes=200000;secs=31;peers=2");
        assert_eq!(events[0].at_unix, 1_030);
        // Intake's spell goes on.
        telemetry.close_spells(Kind::Air);
        assert_eq!(telemetry.events().len(), 1);
        telemetry.close_spells(Kind::Intake);
        assert_eq!(telemetry.events().len(), 2);
    }

    /// The half hour over sleep, a slow disk and a restart: only the time BoltTorrent ran counts.
    #[test]
    fn the_half_hour_knows_when_it_was_not_running_and_goes_on_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let now = unix_now();
        let mut t = Telemetry::load(dir.path()).unwrap();
        let mut seed = Seed {
            info_hash: "a".into(),
            name: "Film".into(),
            kind: Kind::Intake,
            ..Seed::default()
        };
        // A step of ten seconds begins here: twenty seconds of it, 15 minutes ago.
        let start = (now - 900) / 10 * 10;
        for i in 0..20 {
            t.add_traffic(&mut seed, (0, (i + 1) * 100, 0), 2, start + i);
            t.tick(start + i);
        }
        // Twenty seconds without a look are zeros; two minutes asleep are not.
        t.tick(start + 39);
        t.tick(start + 160);
        let h = t.history(ChartSpan::HalfHour);
        assert_eq!((h.step, h.secs.len()), (1, 161));
        assert!(h.secs[..40].iter().all(|&s| s == 1));
        assert!(h.secs[40..160].iter().all(|&s| s == 0));
        assert_eq!(h.secs[160], 1);

        t.trend().save(dir.path()).unwrap();
        let mut back = Telemetry::load(dir.path()).unwrap();
        assert!(back.sample().is_none(), "this run has counted nothing yet");
        let h = back.history(ChartSpan::HalfHour);
        assert_eq!(h.down.iter().sum::<u64>(), 2000);
        assert_eq!(h.secs[..40].iter().sum::<u32>(), 40);
        back.tick(start + 200);
        let h = back.history(ChartSpan::HalfHour);
        assert_eq!((h.end_unix, h.secs.len()), (start + 200, 201));
        assert_eq!(h.secs[161..200].iter().sum::<u32>(), 0, "closed");
        assert_eq!(back.sample().map(|s| s.at_unix), Some(start + 200));
        let who = back.window(ChartSpan::HalfHour, start, start + 9);
        assert_eq!((who[0].name.as_str(), who[0].down, who[0].air), ("Film", 1000, false));
        assert_eq!(back.window(ChartSpan::Week, start, start + 19)[0].down, 2000);
    }

    /// Midnight and a day change split nothing: the long history counts unix time.
    #[test]
    fn midnight_does_not_break_the_long_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = Telemetry::load(dir.path()).unwrap();
        let mut seed = Seed { info_hash: "a".into(), ..Seed::default() };
        let midnight = Local
            .with_ymd_and_hms(2025, 1, 16, 0, 0, 0)
            .unwrap()
            .timestamp() as u64;
        for i in 0..120 {
            t.add_traffic(&mut seed, ((i + 1) * 10, 0, 0), 1, midnight - 60 + i);
            t.tick(midnight - 60 + i);
        }
        let h = t.history(ChartSpan::Day);
        assert_eq!(h.up[1438..], [600, 600]);
        assert_eq!(h.secs[1438..], [60, 60]);
        assert_eq!(t.window(ChartSpan::Day, midnight, midnight)[0].up, 600);
    }
}
