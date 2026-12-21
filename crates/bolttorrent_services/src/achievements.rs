//! Achievements («Награды»): the rules over what the app really counts (the daily totals, the
//! torrents, the engine's journal, RSS, search, the schedule), each with its progress and the
//! moment it was earned.
//!
//! What has been earned, and the facts that outlive a torrent (what a removed torrent gave, the
//! nights with upload, the torrents created), are kept in `achievements.json` in the data folder.
//! Every field there has a default and unknown keys are kept, so older and newer files load.
//!
//! The rules run on snapshots, at most every 15 s. The first run (no file yet) measures the
//! history there is: what it already shows is earned «in the past», with the real date where the
//! history has one, and the window greets it with one summary toast. The same goes for the awards
//! a new version brings (`AwardRule::since`): what the history already shows of them is the past.

use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::{DateTime, Datelike as _, Local, NaiveDate, TimeZone as _, Timelike as _, Weekday};
use parking_lot::Mutex;
use bolttorrent_core::{
    DailyArchive, DayTotals, Event, EventKind, Kind, Link, SeedState, Snapshot, SpeedMode,
    TorrentRow,
};
use serde::{Deserialize, Serialize};

use crate::{ServiceEvent, files, state::AppState};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const TIB: u64 = 1 << 40;
const DAY: u64 = 24 * 60 * 60;
/// The rules run at most this often.
const EVERY: Duration = Duration::from_secs(15);
/// The first run after start waits this long.
const FIRST_RUN: Duration = Duration::from_secs(5);
/// The time between two runs counts at most this much: a computer asleep is not seeding.
const MAX_STEP: u64 = 60;
/// What changes all the time (the bytes of each torrent) is written at most this often.
const SAVE_EVERY: Duration = Duration::from_secs(300);
/// A night: upload between these local hours.
const NIGHT: std::ops::Range<u32> = 1..5;
/// The awards of this version: rules with a later `since` than the file's are new to it.
const CATALOGUE: u32 = 2;
/// «Спринтер»: at least this much, in less than this many seconds.
const SPRINT_SIZE: u64 = 100 * MIB;
const SPRINT_SECS: u64 = 60;
/// «Тише едешь»: finished this long after it was added.
const PATIENCE_SECS: u64 = 30 * DAY;
/// «Верный друг»: still seeded this long after it was whole.
const FAITHFUL_SECS: u64 = 365 * DAY;
/// «Кит» and «Муравей»: the size of a torrent.
const WHALE: u64 = 100 * GIB;
const ANT: u64 = MIB;
/// «Равновесие» counts once this much was downloaded: before it the two cross by chance.
const BALANCE_FROM: u64 = 10 * GIB;

/// One achievement. The order is the catalogue's (`RULES`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Award {
    FirstCopy,
    Copies10,
    Copies100,
    Copies1000,
    Copies10000,
    Ratio2,
    Ratio5,
    Ratio10,
    Ratio50,
    Ratio100,
    Up100G,
    Up1T,
    Up10T,
    Up100T,
    FirstDownload,
    Downloads10,
    Downloads100,
    Downloads1000,
    Down100G,
    Down1T,
    Down10T,
    FirstIncoming,
    AirDay,
    AirWeek,
    AirMonth,
    Crowd25,
    Crowd100,
    Streak7,
    Streak30,
    Streak100,
    Streak365,
    Veteran,
    Veteran2,
    Veteran3,
    Rescuer,
    Rescuer10,
    LastSeed,
    Feeds,
    Seeker,
    Author,
    Timetable,
    Order,
    NightShift,
    NightOwl,
    Night100,
    Phoenix,
    SuperSeed,
    Hush,
    Lightspeed,
    Sprint,
    Midnight,
    AllDay,
    BigCatch,
    Patience,
    Whale,
    Ant,
    Jackpot,
    Balance,
    Faithful,
    FullMoon,
    Friday13,
    LeapDay,
    NewYear,
    Anniversary,
}

/// The sections of the gallery. `Secret` ones are hidden until earned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AwardGroup {
    Sharing,
    Intake,
    Network,
    Constancy,
    Rarity,
    Master,
    Night,
    Secret,
}

impl AwardGroup {
    pub const ALL: [AwardGroup; 8] = [
        AwardGroup::Sharing,
        AwardGroup::Intake,
        AwardGroup::Network,
        AwardGroup::Constancy,
        AwardGroup::Rarity,
        AwardGroup::Master,
        AwardGroup::Night,
        AwardGroup::Secret,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Tier {
    Bronze,
    Silver,
    Gold,
    Platinum,
}

/// What a rule measures. Every value only grows: the book keeps the best one reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Metric {
    /// The best uploaded / size of one torrent, in hundredths.
    BestRatio,
    /// Copies given, all torrents together, in hundredths.
    Copies,
    /// Bytes, all time (the daily totals).
    Uploaded,
    Downloaded,
    /// Intake torrents downloaded to the end.
    Downloads,
    /// Incoming connections through Air's adapter in one session.
    Incoming,
    /// Seconds Air has stayed up without a drop.
    AirUptime,
    /// Peers connected at once, all torrents together.
    Peers,
    /// The longest run of days with upload.
    Streak,
    /// Days since the first day in the history.
    Age,
    /// Torrents with at most one seed that got a whole copy from here.
    Rescued,
    /// The longest a torrent has been seeded here as its only seed, in seconds.
    Lonely,
    /// An RSS feed (1) and a rule (2).
    Rss,
    Indexers,
    Created,
    Schedule,
    /// A torrent with a category or a tag.
    Labels,
    /// Nights with upload.
    Nights,
    /// Air came back after its adapter was lost.
    AdapterBack,
    SuperSeeding,
    QuietMode,
    /// The best speed of a day, bytes per second.
    PeakSpeed,
    /// Upload on the 1st of January.
    NewYear,
    /// A download of some size finished within a minute of being added.
    Sprint,
    /// A download finished in the first minute of a day.
    Midnight,
    /// Upload in each of the 24 hours of a day.
    AllDay,
    /// The most downloads finished in one day.
    DayDownloads,
    /// A download finished a month or more after it was added.
    Patience,
    /// A very big torrent downloaded to the end.
    Whale,
    /// A whole copy given of a very small torrent.
    Ant,
    /// All time, as much was uploaded as downloaded: one overtook the other.
    Balance,
    /// A torrent seeded a year after it was whole.
    Faithful,
    /// Upload in the night of a full moon.
    FullMoon,
    /// Upload on a Friday the 13th.
    Friday13,
    /// Upload on the 29th of February.
    LeapDay,
    /// The gallery was opened on the anniversary of the first day.
    Anniversary,
}

impl Metric {
    pub const ALL: [Metric; 36] = [
        Metric::BestRatio,
        Metric::Copies,
        Metric::Uploaded,
        Metric::Downloaded,
        Metric::Downloads,
        Metric::Incoming,
        Metric::AirUptime,
        Metric::Peers,
        Metric::Streak,
        Metric::Age,
        Metric::Rescued,
        Metric::Lonely,
        Metric::Rss,
        Metric::Indexers,
        Metric::Created,
        Metric::Schedule,
        Metric::Labels,
        Metric::Nights,
        Metric::AdapterBack,
        Metric::SuperSeeding,
        Metric::QuietMode,
        Metric::PeakSpeed,
        Metric::NewYear,
        Metric::Sprint,
        Metric::Midnight,
        Metric::AllDay,
        Metric::DayDownloads,
        Metric::Patience,
        Metric::Whale,
        Metric::Ant,
        Metric::Balance,
        Metric::Faithful,
        Metric::FullMoon,
        Metric::Friday13,
        Metric::LeapDay,
        Metric::Anniversary,
    ];

    /// Its name in achievements.json.
    pub fn key(self) -> &'static str {
        match self {
            Metric::BestRatio => "best_ratio",
            Metric::Copies => "copies",
            Metric::Uploaded => "uploaded",
            Metric::Downloaded => "downloaded",
            Metric::Downloads => "downloads",
            Metric::Incoming => "incoming",
            Metric::AirUptime => "air_uptime",
            Metric::Peers => "peers",
            Metric::Streak => "streak",
            Metric::Age => "age",
            Metric::Rescued => "rescued",
            Metric::Lonely => "lonely",
            Metric::Rss => "rss",
            Metric::Indexers => "indexers",
            Metric::Created => "created",
            Metric::Schedule => "schedule",
            Metric::Labels => "labels",
            Metric::Nights => "nights",
            Metric::AdapterBack => "adapter_back",
            Metric::SuperSeeding => "super_seeding",
            Metric::QuietMode => "quiet_mode",
            Metric::PeakSpeed => "peak_speed",
            Metric::NewYear => "new_year",
            Metric::Sprint => "sprint",
            Metric::Midnight => "midnight",
            Metric::AllDay => "all_day",
            Metric::DayDownloads => "day_downloads",
            Metric::Patience => "patience",
            Metric::Whale => "whale",
            Metric::Ant => "ant",
            Metric::Balance => "balance",
            Metric::Faithful => "faithful",
            Metric::FullMoon => "full_moon",
            Metric::Friday13 => "friday_13",
            Metric::LeapDay => "leap_day",
            Metric::Anniversary => "anniversary",
        }
    }

    pub fn unit(self) -> Unit {
        match self {
            Metric::BestRatio => Unit::Ratio,
            Metric::Copies => Unit::Copies,
            Metric::Uploaded | Metric::Downloaded => Unit::Bytes,
            Metric::AirUptime | Metric::Lonely => Unit::Seconds,
            Metric::Streak | Metric::Age => Unit::Days,
            Metric::PeakSpeed => Unit::Speed,
            Metric::Rss => Unit::Steps,
            Metric::Schedule
            | Metric::Labels
            | Metric::AdapterBack
            | Metric::SuperSeeding
            | Metric::QuietMode
            | Metric::NewYear
            | Metric::Sprint
            | Metric::Midnight
            | Metric::AllDay
            | Metric::Patience
            | Metric::Whale
            | Metric::Ant
            | Metric::Balance
            | Metric::Faithful
            | Metric::FullMoon
            | Metric::Friday13
            | Metric::LeapDay
            | Metric::Anniversary => Unit::Flag,
            Metric::Downloads
            | Metric::Incoming
            | Metric::Peers
            | Metric::Rescued
            | Metric::Indexers
            | Metric::Created
            | Metric::Nights
            | Metric::DayDownloads => Unit::Count,
        }
    }

    fn index(self) -> usize {
        Metric::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }
}

/// How a value reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Count,
    /// Hundredths of a copy.
    Copies,
    /// Hundredths of a ratio.
    Ratio,
    Bytes,
    Seconds,
    Days,
    /// Bytes per second.
    Speed,
    /// Steps of a setup, out of the target.
    Steps,
    /// Done or not.
    Flag,
}

/// How one achievement is earned.
#[derive(Clone, Copy, Debug)]
pub struct AwardRule {
    pub award: Award,
    /// Its name in achievements.json.
    pub key: &'static str,
    pub group: AwardGroup,
    pub tier: Option<Tier>,
    pub metric: Metric,
    pub target: u64,
    /// The catalogue it came with: 1 is the first forty, 2 is round 25's.
    pub since: u32,
}

const fn rule(
    award: Award,
    key: &'static str,
    group: AwardGroup,
    tier: Option<Tier>,
    metric: Metric,
    target: u64,
) -> AwardRule {
    AwardRule {
        award,
        key,
        group,
        tier,
        metric,
        target,
        since: 1,
    }
}

/// A rule of the second catalogue.
const fn newer(r: AwardRule) -> AwardRule {
    AwardRule { since: 2, ..r }
}

use AwardGroup as G;
use Tier::{Bronze, Gold, Platinum, Silver};

/// The catalogue, in the order of `Award`.
#[rustfmt::skip]
pub static RULES: [AwardRule; 64] = [
    rule(Award::FirstCopy,     "first_copy",     G::Sharing,    None,           Metric::BestRatio,    100),
    rule(Award::Copies10,      "copies_10",      G::Sharing,    Some(Bronze),   Metric::Copies,       1_000),
    rule(Award::Copies100,     "copies_100",     G::Sharing,    Some(Silver),   Metric::Copies,       10_000),
    rule(Award::Copies1000,    "copies_1000",    G::Sharing,    Some(Gold),     Metric::Copies,       100_000),
    newer(rule(Award::Copies10000,   "copies_10000",   G::Sharing,    Some(Platinum), Metric::Copies,       1_000_000)),
    rule(Award::Ratio2,        "ratio_2",        G::Sharing,    Some(Bronze),   Metric::BestRatio,    200),
    rule(Award::Ratio5,        "ratio_5",        G::Sharing,    Some(Silver),   Metric::BestRatio,    500),
    rule(Award::Ratio10,       "ratio_10",       G::Sharing,    Some(Gold),     Metric::BestRatio,    1_000),
    newer(rule(Award::Ratio50,       "ratio_50",       G::Sharing,    Some(Platinum), Metric::BestRatio,    5_000)),
    newer(rule(Award::Ratio100,      "ratio_100",      G::Sharing,    Some(Platinum), Metric::BestRatio,    10_000)),
    rule(Award::Up100G,        "up_100g",        G::Sharing,    Some(Bronze),   Metric::Uploaded,     100 * GIB),
    rule(Award::Up1T,          "up_1t",          G::Sharing,    Some(Silver),   Metric::Uploaded,     TIB),
    rule(Award::Up10T,         "up_10t",         G::Sharing,    Some(Gold),     Metric::Uploaded,     10 * TIB),
    newer(rule(Award::Up100T,        "up_100t",        G::Sharing,    Some(Platinum), Metric::Uploaded,     100 * TIB)),
    rule(Award::FirstDownload, "first_download", G::Intake,     None,           Metric::Downloads,    1),
    rule(Award::Downloads10,   "downloads_10",   G::Intake,     Some(Bronze),   Metric::Downloads,    10),
    rule(Award::Downloads100,  "downloads_100",  G::Intake,     Some(Silver),   Metric::Downloads,    100),
    newer(rule(Award::Downloads1000, "downloads_1000", G::Intake,     Some(Gold),     Metric::Downloads,    1_000)),
    rule(Award::Down100G,      "down_100g",      G::Intake,     Some(Bronze),   Metric::Downloaded,   100 * GIB),
    rule(Award::Down1T,        "down_1t",        G::Intake,     Some(Silver),   Metric::Downloaded,   TIB),
    newer(rule(Award::Down10T,       "down_10t",       G::Intake,     Some(Gold),     Metric::Downloaded,   10 * TIB)),
    rule(Award::FirstIncoming, "first_incoming", G::Network,    None,           Metric::Incoming,     1),
    rule(Award::AirDay,        "air_day",        G::Network,    Some(Bronze),   Metric::AirUptime,    DAY),
    rule(Award::AirWeek,       "air_week",       G::Network,    Some(Silver),   Metric::AirUptime,    7 * DAY),
    rule(Award::AirMonth,      "air_month",      G::Network,    Some(Gold),     Metric::AirUptime,    30 * DAY),
    rule(Award::Crowd25,       "crowd_25",       G::Network,    Some(Bronze),   Metric::Peers,        25),
    rule(Award::Crowd100,      "crowd_100",      G::Network,    Some(Silver),   Metric::Peers,        100),
    rule(Award::Streak7,       "streak_7",       G::Constancy,  Some(Bronze),   Metric::Streak,       7),
    rule(Award::Streak30,      "streak_30",      G::Constancy,  Some(Silver),   Metric::Streak,       30),
    rule(Award::Streak100,     "streak_100",     G::Constancy,  Some(Gold),     Metric::Streak,       100),
    rule(Award::Streak365,     "streak_365",     G::Constancy,  Some(Platinum), Metric::Streak,       365),
    rule(Award::Veteran,       "veteran",        G::Constancy,  None,           Metric::Age,          365),
    newer(rule(Award::Veteran2,      "veteran_2",      G::Constancy,  None,           Metric::Age,          2 * 365)),
    newer(rule(Award::Veteran3,      "veteran_3",      G::Constancy,  None,           Metric::Age,          3 * 365)),
    rule(Award::Rescuer,       "rescuer",        G::Rarity,     None,           Metric::Rescued,      1),
    newer(rule(Award::Rescuer10,     "rescuer_10",     G::Rarity,     None,           Metric::Rescued,      10)),
    rule(Award::LastSeed,      "last_seed",      G::Rarity,     None,           Metric::Lonely,       DAY),
    rule(Award::Feeds,         "feeds",          G::Master,     None,           Metric::Rss,          2),
    rule(Award::Seeker,        "seeker",         G::Master,     None,           Metric::Indexers,     1),
    rule(Award::Author,        "author",         G::Master,     None,           Metric::Created,      1),
    rule(Award::Timetable,     "timetable",      G::Master,     None,           Metric::Schedule,     1),
    rule(Award::Order,         "order",          G::Master,     None,           Metric::Labels,       1),
    rule(Award::NightShift,    "night_shift",    G::Night,      Some(Bronze),   Metric::Nights,       1),
    rule(Award::NightOwl,      "night_owl",      G::Night,      Some(Silver),   Metric::Nights,       30),
    newer(rule(Award::Night100,      "night_100",      G::Night,      Some(Gold),     Metric::Nights,       100)),
    rule(Award::Phoenix,       "phoenix",        G::Secret,     None,           Metric::AdapterBack,  1),
    rule(Award::SuperSeed,     "super_seed",     G::Secret,     None,           Metric::SuperSeeding, 1),
    rule(Award::Hush,          "hush",           G::Secret,     None,           Metric::QuietMode,    1),
    rule(Award::Lightspeed,    "lightspeed",     G::Secret,     None,           Metric::PeakSpeed,    100 * MIB),
    newer(rule(Award::Sprint,        "sprint",         G::Secret,     None,           Metric::Sprint,       1)),
    newer(rule(Award::Midnight,      "midnight",       G::Secret,     None,           Metric::Midnight,     1)),
    newer(rule(Award::AllDay,        "all_day",        G::Secret,     None,           Metric::AllDay,       1)),
    newer(rule(Award::BigCatch,      "big_catch",      G::Secret,     None,           Metric::DayDownloads, 10)),
    newer(rule(Award::Patience,      "patience",       G::Secret,     None,           Metric::Patience,     1)),
    newer(rule(Award::Whale,         "whale",          G::Secret,     None,           Metric::Whale,        1)),
    newer(rule(Award::Ant,           "ant",            G::Secret,     None,           Metric::Ant,          1)),
    newer(rule(Award::Jackpot,       "jackpot",        G::Secret,     None,           Metric::Uploaded,     777 * GIB)),
    newer(rule(Award::Balance,       "balance",        G::Secret,     None,           Metric::Balance,      1)),
    newer(rule(Award::Faithful,      "faithful",       G::Secret,     None,           Metric::Faithful,     1)),
    newer(rule(Award::FullMoon,      "full_moon",      G::Secret,     None,           Metric::FullMoon,     1)),
    newer(rule(Award::Friday13,      "friday_13",      G::Secret,     None,           Metric::Friday13,     1)),
    newer(rule(Award::LeapDay,       "leap_day",       G::Secret,     None,           Metric::LeapDay,      1)),
    rule(Award::NewYear,       "new_year",       G::Secret,     None,           Metric::NewYear,      1),
    newer(rule(Award::Anniversary,   "anniversary",    G::Secret,     None,           Metric::Anniversary,  1)),
];

impl Award {
    pub fn rule(self) -> &'static AwardRule {
        &RULES[self as usize]
    }

    pub fn all() -> impl Iterator<Item = Award> {
        RULES.iter().map(|r| r.award)
    }

    pub fn from_key(key: &str) -> Option<Award> {
        RULES.iter().find(|r| r.key == key).map(|r| r.award)
    }
}

/// What was measured now, one value per metric.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts([u64; Metric::ALL.len()]);

impl Default for Facts {
    fn default() -> Self {
        Facts([0; Metric::ALL.len()])
    }
}

impl Facts {
    pub fn get(&self, m: Metric) -> u64 {
        self.0[m.index()]
    }

    pub fn set(&mut self, m: Metric, v: u64) {
        self.0[m.index()] = v;
    }

    /// Keeps the larger of the two.
    pub fn raise(&mut self, m: Metric, v: u64) {
        let i = m.index();
        self.0[i] = self.0[i].max(v);
    }
}

/// One achievement as the window shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwardState {
    pub award: Award,
    pub group: AwardGroup,
    pub tier: Option<Tier>,
    pub unit: Unit,
    /// The best value reached; it may be past the target.
    pub value: u64,
    pub target: u64,
    pub earned_unix: Option<u64>,
    /// Earned by the history on the first run, not while the app watched.
    pub past: bool,
    /// The window has shown its toast.
    pub seen: bool,
}

impl AwardState {
    pub fn earned(&self) -> bool {
        self.earned_unix.is_some()
    }

    pub fn secret(&self) -> bool {
        self.group == AwardGroup::Secret
    }

    /// How far along, 0..1.
    pub fn fraction(&self) -> f32 {
        if self.earned() || self.target == 0 {
            1.
        } else {
            (self.value as f64 / self.target as f64).clamp(0., 1.) as f32
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(default)]
struct Earned {
    at: u64,
    past: bool,
    seen: bool,
}

/// What one torrent has done here, kept after it is removed.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(default)]
struct Track {
    /// The bytes a whole copy is (the chosen files; the most there have been, so that a file
    /// unticked later makes no more copies of what was given).
    size: u64,
    /// Given in all, every time it was in the list.
    up: u64,
    /// When it was added, which tells one time in the list from the next.
    added: u64,
    /// Given since then, and in the times before.
    now: u64,
    before: u64,
    /// Downloaded to the end in Intake.
    done: bool,
    /// Gave a whole copy while it had at most one seed.
    rare: bool,
    /// Seconds seeded here as its only seed.
    lonely: u64,
}

/// A torrent as the rules see it.
#[derive(Clone, Copy, Debug)]
pub struct Observed<'a> {
    pub hash: &'a str,
    pub size: u64,
    pub up: u64,
    /// When it was added to the list.
    pub added: u64,
    /// Downloaded to the end in Intake (not found complete on disk).
    pub downloaded: bool,
    pub seeding: bool,
    pub seeders: Option<u32>,
}

/// achievements.json.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Book {
    /// Award key → when it was earned. Unknown keys (from a newer version) are kept.
    earned: BTreeMap<String, Earned>,
    /// Metric key → the best value reached.
    best: BTreeMap<String, u64>,
    /// The newest catalogue this file has been measured by; 0 in a file from before it was kept.
    catalogue: u32,
    /// The first 16 hex digits of an info hash → what that torrent did.
    torrents: BTreeMap<String, Track>,
    nights: u64,
    last_night: Option<String>,
    created: u64,
}

impl Book {
    /// Folds one torrent in; `dt` is the time since the last run. True if anything changed.
    pub fn track(&mut self, t: Observed, dt: u64) -> bool {
        let key = t.hash.get(..16).unwrap_or(t.hash).to_owned();
        let tr = self.torrents.entry(key).or_default();
        let before = *tr;
        tr.size = tr.size.max(t.size);
        if tr.added != 0 && tr.added != t.added {
            // removed and added again: its counter has started anew
            tr.before = tr.before.saturating_add(tr.now);
            tr.now = 0;
        }
        tr.added = t.added;
        tr.now = tr.now.max(t.up);
        tr.up = tr.up.max(tr.before.saturating_add(tr.now));
        tr.done |= t.downloaded;
        let lonely = t.seeders.is_some_and(|n| n <= 1);
        tr.rare |= lonely && tr.size > 0 && tr.up >= tr.size;
        if lonely && t.seeding {
            tr.lonely += dt;
        }
        *tr != before
    }

    /// A download the journal remembers (it may be gone from the list).
    pub fn note_done(&mut self, hash: &str) -> bool {
        let key = hash.get(..16).unwrap_or(hash).to_owned();
        let tr = self.torrents.entry(key).or_default();
        !std::mem::replace(&mut tr.done, true)
    }

    /// A night with upload; dates come in order, so one seen already is skipped.
    pub fn add_night(&mut self, date: &str) -> bool {
        if self.last_night.as_deref().is_some_and(|last| date <= last) {
            return false;
        }
        self.nights += 1;
        self.last_night = Some(date.to_owned());
        true
    }

    pub fn note_created(&mut self) {
        self.created += 1;
    }

    /// What the torrents ever seen add up to.
    fn torrent_facts(&self, f: &mut Facts) {
        let (mut copies, mut downloads, mut rescued) = (0u64, 0u64, 0u64);
        for t in self.torrents.values() {
            if t.size > 0 {
                let x100 = (u128::from(t.up) * 100 / u128::from(t.size)).min(u64::MAX.into());
                let x100 = x100 as u64;
                f.raise(Metric::BestRatio, x100);
                copies = copies.saturating_add(x100);
            }
            downloads += u64::from(t.done);
            rescued += u64::from(t.rare);
            f.raise(Metric::Lonely, t.lonely);
            f.raise(Metric::Whale, u64::from(t.done && t.size >= WHALE));
            let small = t.size > 0 && t.size < ANT;
            f.raise(Metric::Ant, u64::from(small && t.up >= t.size));
        }
        f.raise(Metric::Copies, copies);
        f.raise(Metric::Downloads, downloads);
        f.raise(Metric::Rescued, rescued);
        f.raise(Metric::Nights, self.nights);
        f.raise(Metric::Created, self.created);
    }

    fn value(&self, m: Metric) -> u64 {
        self.best.get(m.key()).copied().unwrap_or(0)
    }

    /// The file has not been measured by this version's awards yet.
    fn behind(&self) -> bool {
        self.catalogue < CATALOGUE
    }

    /// Takes the facts in and returns what is earned now. `past`: this is the history, dated by
    /// `date_of` where it can tell (else now). The awards new to the file are measured by the
    /// history too, the first time.
    pub fn update(
        &mut self,
        facts: &Facts,
        now: u64,
        past: bool,
        date_of: impl Fn(Award) -> Option<u64>,
    ) -> Vec<Award> {
        let mut f = *facts;
        self.torrent_facts(&mut f);
        for m in Metric::ALL {
            let best = self.best.entry(m.key().to_owned()).or_default();
            *best = (*best).max(f.get(m));
        }
        let mut new = Vec::new();
        let known = self.catalogue.max(1);
        self.catalogue = self.catalogue.max(CATALOGUE);
        for r in &RULES {
            if self.earned.contains_key(r.key) || self.value(r.metric) < r.target {
                continue;
            }
            let past = past || r.since > known;
            let at = if past {
                date_of(r.award).map_or(now, |at| at.min(now))
            } else {
                now
            };
            self.earned.insert(
                r.key.to_owned(),
                Earned {
                    at,
                    past,
                    seen: false,
                },
            );
            new.push(r.award);
        }
        new
    }

    pub fn states(&self) -> Vec<AwardState> {
        RULES
            .iter()
            .map(|r| {
                let earned = self.earned.get(r.key);
                AwardState {
                    award: r.award,
                    group: r.group,
                    tier: r.tier,
                    unit: r.metric.unit(),
                    value: self.value(r.metric),
                    target: r.target,
                    earned_unix: earned.map(|e| e.at),
                    past: earned.is_some_and(|e| e.past),
                    seen: earned.is_some_and(|e| e.seen),
                }
            })
            .collect()
    }

    /// The window showed these; true if any was new to it.
    pub fn mark_seen(&mut self, awards: &[Award]) -> bool {
        let mut changed = false;
        for a in awards {
            if let Some(e) = self.earned.get_mut(a.rule().key) {
                changed |= !std::mem::replace(&mut e.seen, true);
            }
        }
        changed
    }
}

// ---- measuring --------------------------------------------------------------------------------

/// What a run reads besides the snapshot.
pub struct Inputs {
    pub now: DateTime<Local>,
    pub days: Vec<(String, DayTotals)>,
    pub archive: DailyArchive,
    pub events: Vec<Event>,
    pub feeds: usize,
    pub rules: usize,
    pub indexers: usize,
    pub schedule: bool,
}

impl Inputs {
    fn now_unix(&self) -> u64 {
        self.now.timestamp().max(0) as u64
    }

    /// The archive with every day added: all-time totals and streaks.
    fn totals(&self) -> DailyArchive {
        let mut t = self.archive.clone();
        for (date, d) in &self.days {
            t.add_day(date, d.up, d.down);
        }
        t
    }
}

fn parse_day(date: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
}

/// Local noon of a day, for a date the history gives without a time.
fn noon(date: &str) -> Option<u64> {
    let at = parse_day(date)?.and_hms_opt(12, 0, 0)?;
    let at = Local.from_local_datetime(&at).single()?;
    Some(at.timestamp().max(0) as u64)
}

fn local(unix: u64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(unix as i64, 0).single()
}

/// Days from the nearest full moon to a moment, at most about 15. The mean moon with the two
/// biggest corrections (Meeus, «Astronomical Algorithms», 49): right to within an hour or so.
fn from_full_moon(unix: u64) -> f64 {
    const MONTH: f64 = 29.530_588_861;
    let day = unix as f64 / 86_400. + 2_440_587.5;
    let full = |k: f64| {
        let rad = |deg: f64| deg.to_radians();
        let sun = rad(2.5534 + 29.105_356_7 * k);
        let moon = rad(201.5643 + 385.816_935_28 * k);
        2_451_550.097_66 + MONTH * k - 0.406_14 * moon.sin() + 0.173_02 * sun.sin()
            + 0.016_14 * (2. * moon).sin()
    };
    let near = ((day - 2_451_550.097_66) / MONTH - 0.5).round() + 0.5;
    [near - 1., near, near + 1.]
        .into_iter()
        .map(|k| (day - full(k)).abs())
        .fold(f64::MAX, f64::min)
}

/// The night of this date (its small hours) is the nearest one to a full moon, or beside it.
fn full_moon_night(date: NaiveDate) -> bool {
    let at = date
        .and_hms_opt(3, 0, 0)
        .and_then(|at| Local.from_local_datetime(&at).earliest());
    at.is_some_and(|at| from_full_moon(at.timestamp().max(0) as u64) < 1.)
}

/// The same day of the year as the first one, in a later year. One who began on the 29th of
/// February has the 28th in the years without it.
fn is_anniversary(first: NaiveDate, today: NaiveDate) -> bool {
    let day = first
        .with_year(today.year())
        .or_else(|| NaiveDate::from_ymd_opt(today.year(), 2, 28));
    today.year() > first.year() && day == Some(today)
}

/// What a day can bring by itself: the metric and whether it has it.
fn day_feats(date: NaiveDate, d: &DayTotals) -> [(Metric, bool); 5] {
    let up = d.up > 0;
    let (month, day) = (date.month(), date.day());
    let by_hour = |pass: &dyn Fn(&[u64; 24]) -> bool| d.hours.as_ref().is_some_and(|h| pass(&h.up));
    let night = by_hour(&|h| NIGHT.into_iter().any(|i| h[i as usize] > 0));
    [
        (Metric::NewYear, up && (month, day) == (1, 1)),
        (Metric::LeapDay, up && (month, day) == (2, 29)),
        (Metric::Friday13, up && day == 13 && date.weekday() == Weekday::Fri),
        (Metric::AllDay, by_hour(&|h| h.iter().all(|up| *up > 0))),
        (Metric::FullMoon, night && full_moon_night(date)),
    ]
}

/// A download that came from the network to the end, and when.
fn finished(t: &TorrentRow) -> Option<u64> {
    (t.kind == Kind::Intake && t.finished && t.downloaded_bytes > 0)
        .then_some(t.finished_unix)
        .flatten()
}

/// What the end of one download can bring.
fn download_feats(t: &TorrentRow, at: u64) -> [(Metric, bool); 3] {
    let took = at.saturating_sub(t.added_unix);
    let timed = t.added_unix > 0;
    // Most of it came in that time: not files that were on the disk already.
    let whole = t.downloaded_bytes >= SPRINT_SIZE && t.downloaded_bytes >= chosen(t) / 10 * 9;
    [
        (Metric::Midnight, at_midnight(at)),
        (Metric::Sprint, timed && whole && took < SPRINT_SECS),
        (Metric::Patience, timed && took >= PATIENCE_SECS),
    ]
}

fn at_midnight(unix: u64) -> bool {
    local(unix).is_some_and(|at| (at.hour(), at.minute()) == (0, 0))
}

/// The bytes of the chosen files.
fn chosen(t: &TorrentRow) -> u64 {
    if t.selected_bytes > 0 {
        t.selected_bytes
    } else {
        t.total_bytes
    }
}

/// Since when a torrent has been whole here.
fn whole_since(t: &TorrentRow) -> u64 {
    t.added_unix.max(t.finished_unix.unwrap_or(0))
}

/// The day the bytes given caught up with the bytes taken, or the other way round: somewhere
/// on it they were the same.
fn balanced_on(inp: &Inputs) -> Option<&str> {
    let (mut up, mut down) = (inp.archive.up, inp.archive.down);
    let mut side = None;
    for (date, d) in &inp.days {
        up = up.saturating_add(d.up);
        down = down.saturating_add(d.down);
        if down < BALANCE_FROM {
            continue;
        }
        let now = up.cmp(&down);
        if now.is_eq() || side.is_some_and(|before| before != now) {
            return Some(date);
        }
        side = Some(now);
    }
    None
}

/// Measures everything; folds the torrents, the journal and the nights into the book. True in
/// the second value if the book changed.
pub fn measure(book: &mut Book, snap: &Snapshot, inp: &Inputs, dt: u64) -> (Facts, bool) {
    let mut f = Facts::default();
    let mut changed = false;
    let now = inp.now_unix();

    let totals = inp.totals();
    f.set(Metric::Uploaded, totals.up);
    f.set(Metric::Downloaded, totals.down);
    f.set(Metric::Streak, totals.longest_upload_streak.into());
    if let Some(first) = totals.first_day.as_deref().and_then(parse_day) {
        let age = (inp.now.date_naive() - first).num_days().max(0) as u64;
        f.set(Metric::Age, age);
    }
    f.set(Metric::Balance, u64::from(balanced_on(inp).is_some()));
    for (date, d) in &inp.days {
        if let Some(date) = parse_day(date) {
            for (metric, has) in day_feats(date, d) {
                f.raise(metric, u64::from(has));
            }
        }
        if let Some(peak) = d.peak {
            f.raise(Metric::PeakSpeed, peak.bytes_per_sec);
            // The busiest moment of a day, on Air, at night: a night with upload.
            if peak.kind == Kind::Air
                && let Some(at) = local(peak.at_unix)
                && NIGHT.contains(&at.hour())
            {
                changed |= book.add_night(&at.date_naive().to_string());
            }
        }
    }
    if snap.total_up_speed_bps > 0 && NIGHT.contains(&inp.now.hour()) {
        let tonight = inp.now.date_naive();
        changed |= book.add_night(&tonight.to_string());
        f.raise(Metric::FullMoon, u64::from(full_moon_night(tonight)));
    }

    // Local day → the torrents downloaded to the end on it.
    let mut done_on: BTreeMap<NaiveDate, HashSet<&str>> = BTreeMap::new();
    let mut note_day = |at: u64, hash| {
        if let Some(at) = local(at) {
            done_on.entry(at.date_naive()).or_default().insert(hash);
        }
    };
    for e in &inp.events {
        match e.kind {
            EventKind::DownloadDone => {
                if let Some(h) = &e.info_hash {
                    changed |= book.note_done(h);
                    note_day(e.at_unix, h.as_str());
                }
                f.raise(Metric::Midnight, u64::from(at_midnight(e.at_unix)));
            }
            EventKind::FirstCopy => f.raise(Metric::BestRatio, 100),
            EventKind::AdapterBack => f.set(Metric::AdapterBack, 1),
            _ => {}
        }
    }

    let mut peers = 0u64;
    for t in &snap.torrents {
        changed |= book.track(
            Observed {
                hash: &t.info_hash,
                size: chosen(t),
                up: t.uploaded_bytes,
                added: t.added_unix,
                downloaded: t.kind == Kind::Intake && t.finished && t.downloaded_bytes > 0,
                seeding: t.state == SeedState::Seeding,
                seeders: t.seeders,
            },
            dt,
        );
        if t.first_copy_unix.is_some() {
            f.raise(Metric::BestRatio, 100);
        }
        if t.super_seeding {
            f.set(Metric::SuperSeeding, 1);
        }
        if t.category.is_some() || !t.tags.is_empty() {
            f.set(Metric::Labels, 1);
        }
        if let Some(at) = finished(t) {
            note_day(at, &t.info_hash);
            for (metric, has) in download_feats(t, at) {
                f.raise(metric, u64::from(has));
            }
        }
        if t.state == SeedState::Seeding && t.uploaded_bytes > 0 && t.added_unix > 0 {
            let long = now.saturating_sub(whole_since(t)) >= FAITHFUL_SECS;
            f.raise(Metric::Faithful, u64::from(long));
        }
        peers += u64::from(t.peers_connected);
    }
    f.set(Metric::Peers, peers);
    let most = done_on.values().map(HashSet::len).max().unwrap_or(0);
    f.set(Metric::DayDownloads, most as u64);

    f.set(Metric::Incoming, snap.air_reach.incoming);
    if let (Link::Up { .. }, Some(since)) = (&snap.link, snap.air_reach.up_since_unix) {
        f.set(Metric::AirUptime, now.saturating_sub(since));
    }
    if snap.settings.speed_mode == SpeedMode::Quiet {
        f.set(Metric::QuietMode, 1);
    }
    f.set(
        Metric::Rss,
        u64::from(inp.feeds > 0) + u64::from(inp.feeds > 0 && inp.rules > 0),
    );
    f.set(Metric::Indexers, inp.indexers as u64);
    f.set(Metric::Schedule, u64::from(inp.schedule));
    (f, changed)
}

/// When the history says an award was earned, for the first run; None: it cannot tell.
pub fn date_of(award: Award, snap: &Snapshot, inp: &Inputs) -> Option<u64> {
    let r = award.rule();
    let first_event = |kind: EventKind| {
        inp.events
            .iter()
            .filter(|e| e.kind == kind)
            .map(|e| e.at_unix)
            .min()
    };
    match r.metric {
        Metric::Uploaded => crossing(&inp.days, inp.archive.up, r.target, |d| d.up),
        Metric::Downloaded => crossing(&inp.days, inp.archive.down, r.target, |d| d.down),
        Metric::Streak => {
            if u64::from(inp.archive.longest_upload_streak) >= r.target {
                return None;
            }
            let mut a = inp.archive.clone();
            inp.days.iter().find_map(|(date, d)| {
                a.add_day(date, d.up, d.down);
                (u64::from(a.longest_upload_streak) >= r.target)
                    .then(|| noon(date))
                    .flatten()
            })
        }
        Metric::BestRatio if r.target == 100 => snap
            .torrents
            .iter()
            .filter_map(|t| t.first_copy_unix)
            .chain(first_event(EventKind::FirstCopy))
            .min(),
        Metric::Downloads if r.target == 1 => snap
            .torrents
            .iter()
            .filter(|t| t.kind == Kind::Intake && t.finished && t.downloaded_bytes > 0)
            .filter_map(|t| t.finished_unix)
            .chain(first_event(EventKind::DownloadDone))
            .min(),
        Metric::AdapterBack => first_event(EventKind::AdapterBack),
        Metric::Age => {
            let first = inp.totals().first_day?;
            let at = parse_day(&first)? + chrono::Days::new(r.target);
            noon(&at.to_string())
        }
        Metric::NewYear
        | Metric::LeapDay
        | Metric::Friday13
        | Metric::AllDay
        | Metric::FullMoon => inp
            .days
            .iter()
            .find(|(date, d)| {
                parse_day(date).is_some_and(|day| day_feats(day, d).contains(&(r.metric, true)))
            })
            .and_then(|(date, _)| noon(date)),
        Metric::Balance => balanced_on(inp).and_then(noon),
        Metric::Midnight | Metric::Sprint | Metric::Patience => snap
            .torrents
            .iter()
            .filter_map(|t| finished(t).map(|at| (t, at)))
            .filter(|(t, at)| download_feats(t, *at).contains(&(r.metric, true)))
            .map(|(_, at)| at)
            .min(),
        Metric::Whale => snap
            .torrents
            .iter()
            .filter(|t| chosen(t) >= WHALE)
            .filter_map(finished)
            .min(),
        Metric::PeakSpeed => inp
            .days
            .iter()
            .filter_map(|(_, d)| d.peak)
            .find(|p| p.bytes_per_sec >= r.target)
            .map(|p| p.at_unix),
        _ => None,
    }
}

/// The day a running total from `base` first reaches `target`.
fn crossing(
    days: &[(String, DayTotals)],
    base: u64,
    target: u64,
    pick: impl Fn(&DayTotals) -> u64,
) -> Option<u64> {
    if base >= target {
        return None;
    }
    let mut sum = base;
    days.iter().find_map(|(date, d)| {
        sum = sum.saturating_add(pick(d));
        (sum >= target).then(|| noon(date)).flatten()
    })
}

// ---- the live book ------------------------------------------------------------------------------

pub struct Achievements {
    file: PathBuf,
    inner: Mutex<Inner>,
}

struct Inner {
    book: Book,
    /// The file was not there: the first run counts the history as the past.
    fresh: bool,
    last_run: Option<Instant>,
    last_save: Instant,
    dirty: bool,
    /// What the window was last sent.
    sent: Vec<AwardState>,
}

impl Achievements {
    pub fn load(data_dir: &Path) -> Self {
        let file = data_dir.join("achievements.json");
        let fresh = !file.exists();
        Self {
            inner: Mutex::new(Inner {
                book: files::load(&file),
                fresh,
                last_run: None,
                last_save: Instant::now(),
                dirty: false,
                sent: Vec::new(),
            }),
            file,
        }
    }

    pub fn states(&self) -> Vec<AwardState> {
        self.inner.lock().book.states()
    }

    fn save_locked(&self, inner: &mut Inner) {
        match files::save(&self.file, &inner.book) {
            Ok(()) => {
                inner.dirty = false;
                inner.last_save = Instant::now();
            }
            Err(e) => tracing::warn!("Could not save achievements.json: {e:#}"),
        }
    }

    /// Writes what changed since the last save (on shutdown).
    pub fn flush(&self) {
        let mut inner = self.inner.lock();
        if inner.dirty {
            self.save_locked(&mut inner);
        }
    }
}

/// Runs the rules over a snapshot, at most every 15 s unless `force`. Sends the window the new
/// list when anything in it changed.
pub fn watch(state: &Arc<AppState>, snap: &Snapshot, force: bool) {
    let ach = &state.achievements;
    let dt = {
        let mut inner = ach.inner.lock();
        let now = Instant::now();
        if !force && inner.last_run.is_some_and(|t| now - t < EVERY) {
            return;
        }
        let dt = inner
            .last_run
            .map_or(0, |t| (now - t).as_secs().min(MAX_STEP));
        inner.last_run = Some(now);
        dt
    };
    let (days, archive) = state.engine.daily();
    let rules = state.rss.rules();
    let inp = Inputs {
        now: Local::now(),
        days,
        archive,
        events: state.engine.events(),
        feeds: state.rss.feeds().len(),
        rules: rules.len(),
        indexers: state.indexers.list().len(),
        schedule: state.settings.lock().schedule.enabled,
    };
    let mut inner = ach.inner.lock();
    let (facts, changed) = measure(&mut inner.book, snap, &inp, dt);
    let past = inner.fresh;
    let behind = inner.book.behind();
    let new = inner
        .book
        .update(&facts, inp.now_unix(), past, |a| date_of(a, snap, &inp));
    inner.dirty |= changed;
    if !new.is_empty() || past || behind {
        inner.fresh = false;
        if !new.is_empty() {
            tracing::info!("Achievements earned: {new:?}");
        }
        ach.save_locked(&mut inner);
    } else if inner.dirty && inner.last_save.elapsed() >= SAVE_EVERY {
        ach.save_locked(&mut inner);
    }
    let states = inner.book.states();
    if states != inner.sent {
        inner.sent = states.clone();
        drop(inner);
        let _ = state.events.send(ServiceEvent::Achievements(states));
    }
}

/// Runs the rules on the engine's snapshots, on a task of their own. The first run waits a few
/// seconds: the engine settles, and the window, which asks for the list when it connects, has
/// usually had it by then.
pub fn start(state: &Arc<AppState>) {
    let st = state.clone();
    state.rt.spawn(async move {
        tokio::time::sleep(FIRST_RUN).await;
        let mut rx = st.engine.subscribe();
        loop {
            let snap = rx.borrow_and_update().clone();
            watch(&st, &snap, false);
            if rx.changed().await.is_err() {
                break;
            }
        }
    });
}

/// A torrent was created here: counted and checked at once.
pub fn note_created(state: &Arc<AppState>) {
    {
        let mut inner = state.achievements.inner.lock();
        inner.book.note_created();
        inner.dirty = true;
    }
    watch(state, &state.engine.snapshot(), true);
}

impl crate::Services {
    /// The window has opened the gallery: on the anniversary of the first day that is a feat.
    pub fn achievements_opened(&self) {
        let (days, archive) = self.state.engine.daily();
        let first = archive
            .first_day
            .or_else(|| days.first().map(|(date, _)| date.clone()))
            .and_then(|date| parse_day(&date));
        if !first.is_some_and(|day| is_anniversary(day, Local::now().date_naive())) {
            return;
        }
        let ach = &self.state.achievements;
        {
            let mut inner = ach.inner.lock();
            let best = &mut inner.book.best;
            if best.insert(Metric::Anniversary.key().to_owned(), 1) == Some(1) {
                return;
            }
            inner.dirty = true;
        }
        watch(&self.state, &self.state.engine.snapshot(), true);
    }

    /// Every achievement with its progress. The first call runs the rules if they have not run.
    pub fn achievements(&self) -> Vec<AwardState> {
        let ran = self.state.achievements.inner.lock().last_run.is_some();
        if !ran {
            watch(&self.state, &self.state.engine.snapshot(), false);
        }
        self.state.achievements.states()
    }

    /// The window has shown these unlocks.
    pub fn achievements_seen(&self, awards: &[Award]) -> anyhow::Result<()> {
        let ach = &self.state.achievements;
        let mut inner = ach.inner.lock();
        if inner.book.mark_seen(awards) {
            files::save(&ach.file, &inner.book)?;
            inner.dirty = false;
            inner.last_save = Instant::now();
            inner.sent = inner.book.states();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bolttorrent_core::{AirReach, store::{DayHours, DayPeak}};

    fn day(date: &str, up: u64, down: u64) -> (String, DayTotals) {
        (
            date.to_owned(),
            DayTotals {
                up,
                down,
                ..DayTotals::default()
            },
        )
    }

    fn inputs(now: &str) -> Inputs {
        let now = chrono::NaiveDateTime::parse_from_str(now, "%Y-%m-%d %H:%M").unwrap();
        Inputs {
            now: Local.from_local_datetime(&now).single().unwrap(),
            days: Vec::new(),
            archive: DailyArchive::default(),
            events: Vec::new(),
            feeds: 0,
            rules: 0,
            indexers: 0,
            schedule: false,
        }
    }

    fn torrent(hash: &str, size: u64, up: u64) -> TorrentRow {
        TorrentRow {
            info_hash: hash.to_owned(),
            kind: Kind::Air,
            state: SeedState::Seeding,
            total_bytes: size,
            selected_bytes: size,
            uploaded_bytes: up,
            ..Default::default()
        }
    }

    fn earned(book: &Book) -> Vec<Award> {
        book.states()
            .into_iter()
            .filter(|s| s.earned())
            .map(|s| s.award)
            .collect()
    }

    #[test]
    fn the_catalogue_is_in_the_order_of_the_awards() {
        for (i, r) in RULES.iter().enumerate() {
            assert_eq!(r.award as usize, i, "{:?}", r.award);
            assert_eq!(Award::from_key(r.key), Some(r.award));
            assert!(r.target > 0);
        }
        let keys: std::collections::HashSet<_> = RULES.iter().map(|r| r.key).collect();
        assert_eq!(keys.len(), RULES.len());
        let metrics: std::collections::HashSet<_> = Metric::ALL.iter().map(|m| m.key()).collect();
        assert_eq!(metrics.len(), Metric::ALL.len());
        for g in AwardGroup::ALL {
            assert!(RULES.iter().any(|r| r.group == g), "{g:?} is empty");
        }
        // Every metric some rule reads.
        for m in Metric::ALL {
            assert!(RULES.iter().any(|r| r.metric == m), "{m:?} is unused");
        }
    }

    #[test]
    fn thresholds_are_exact_and_an_award_is_earned_once() {
        let mut book = Book::default();
        let mut f = Facts::default();
        f.set(Metric::Uploaded, 100 * GIB - 1);
        f.set(Metric::Streak, 7);
        assert_eq!(
            book.update(&f, 1_000, false, |_| None),
            vec![Award::Streak7]
        );
        f.set(Metric::Uploaded, 100 * GIB);
        assert_eq!(book.update(&f, 2_000, false, |_| None), vec![Award::Up100G]);
        // Earned stays earned with its first date, and a lower value never takes progress back.
        f.set(Metric::Uploaded, 0);
        assert!(book.update(&f, 3_000, false, |_| None).is_empty());
        let s = &book.states()[Award::Up100G as usize];
        assert_eq!((s.earned_unix, s.past, s.seen), (Some(2_000), false, false));
        assert_eq!(s.value, 100 * GIB);
        assert_eq!(book.states()[Award::Up1T as usize].value, 100 * GIB);
        assert!(book.states()[Award::Up1T as usize].fraction() < 0.1);
    }

    #[test]
    fn the_past_takes_the_date_the_history_gives() {
        let mut book = Book::default();
        let mut f = Facts::default();
        f.set(Metric::Streak, 30);
        let new = book.update(&f, 5_000, true, |a| (a == Award::Streak7).then_some(1_000));
        assert_eq!(new, vec![Award::Streak7, Award::Streak30]);
        let s = book.states();
        assert_eq!(s[Award::Streak7 as usize].earned_unix, Some(1_000));
        assert_eq!(s[Award::Streak30 as usize].earned_unix, Some(5_000));
        assert!(s[Award::Streak30 as usize].past);
        assert!(book.mark_seen(&[Award::Streak7]));
        assert!(!book.mark_seen(&[Award::Streak7, Award::Up1T]));
        assert!(book.states()[Award::Streak7 as usize].seen);
    }

    #[test]
    fn a_removed_torrent_keeps_what_it_gave() {
        let mut book = Book::default();
        let gb = GIB;
        assert!(book.track(
            Observed {
                hash: "aaaaaaaaaaaaaaaaaaaaaaaa",
                size: gb,
                up: 6 * gb,
                added: 1,
                downloaded: false,
                seeding: true,
                seeders: Some(4),
            },
            0,
        ));
        book.update(&Facts::default(), 1, false, |_| None);
        // Gone from the list: the copies and the best ratio stay.
        let mut f = Facts::default();
        let new = book.update(&f, 2, false, |_| None);
        assert!(new.is_empty());
        let e = earned(&book);
        assert!(e.contains(&Award::FirstCopy));
        assert!(e.contains(&Award::Ratio5));
        assert!(!e.contains(&Award::Ratio10));
        assert_eq!(book.states()[Award::Copies10 as usize].value, 600);
        // Another torrent adds its copies to the sum.
        book.track(
            Observed {
                hash: "bbbbbbbbbbbbbbbbbbbbbbbb",
                size: gb,
                up: 4 * gb,
                added: 1,
                downloaded: false,
                seeding: true,
                seeders: None,
            },
            0,
        );
        f.set(Metric::Uploaded, 10 * gb);
        assert!(
            book.update(&f, 3, false, |_| None)
                .contains(&Award::Copies10)
        );
    }

    #[test]
    fn a_copy_stays_as_big_as_it_was_and_every_time_in_the_list_counts() {
        let mut book = Book::default();
        let mut t = Observed {
            hash: "eeeeeeeeeeeeeeee",
            size: 10 * GIB,
            up: 10 * GIB,
            added: 100,
            downloaded: false,
            seeding: true,
            seeders: None,
        };
        book.track(t, 0);
        // all but one file unticked: still one copy, not ten
        t.size = GIB;
        book.track(t, 0);
        let copies = |book: &mut Book| {
            book.update(&Facts::default(), 1, false, |_| None);
            book.states()[Award::Copies10 as usize].value
        };
        assert_eq!(copies(&mut book), 100);
        // a list restored from a little earlier is the same time in the list
        t.up = 9 * GIB;
        book.track(t, 0);
        assert_eq!(copies(&mut book), 100);
        // removed and added again: what it gives now is on top
        (t.added, t.up) = (200, 0);
        book.track(t, 0);
        t.up = 5 * GIB;
        book.track(t, 0);
        assert_eq!(copies(&mut book), 150);
        // a file of 2.1.0 knows only the sum
        let text = r#"{"torrents": {"eeeeeeeeeeeeeeee": {"size": 10737418240, "up": 21474836480}}}"#;
        let mut old: Book = serde_json::from_str(text).unwrap();
        old.track(t, 0);
        assert_eq!(copies(&mut old), 200);
    }

    #[test]
    fn rescue_and_last_seed_need_a_lonely_torrent() {
        let mut book = Book::default();
        let mut t = Observed {
            hash: "cccccccccccccccc",
            size: 100,
            up: 99,
            added: 1,
            downloaded: false,
            seeding: true,
            seeders: Some(1),
        };
        book.track(t, 60);
        book.update(&Facts::default(), 1, false, |_| None);
        assert!(!earned(&book).contains(&Award::Rescuer));
        t.up = 100;
        t.seeders = Some(2);
        book.track(t, 60);
        book.update(&Facts::default(), 2, false, |_| None);
        assert!(!earned(&book).contains(&Award::Rescuer));
        t.seeders = Some(0);
        for _ in 0..(DAY / 60) {
            book.track(t, 60);
        }
        let new = book.update(&Facts::default(), 3, false, |_| None);
        assert!(new.contains(&Award::Rescuer));
        assert!(new.contains(&Award::LastSeed));
    }

    #[test]
    fn measures_the_snapshot_the_journal_and_the_nights() {
        let mut book = Book::default();
        let mut inp = inputs("2026-01-01 02:30");
        inp.archive.add_day("2025-01-01", 5 * GIB, 0);
        inp.days = vec![day("2025-12-30", GIB, 2 * GIB), day("2025-12-31", GIB, 0)];
        inp.days.push(day("2026-01-01", GIB, 0));
        inp.days[1].1.peak = Some(DayPeak {
            bytes_per_sec: 120 * MIB,
            at_unix: noon("2025-12-31").unwrap() - 9 * 3600,
            kind: Kind::Air,
        });
        inp.events.push(Event {
            at_unix: 10,
            kind: EventKind::DownloadDone,
            scope: Some(Kind::Intake),
            info_hash: Some("dddddddddddddddddddd".into()),
            name: None,
            text: String::new(),
        });
        inp.feeds = 1;
        inp.rules = 1;
        let mut snap = Snapshot::empty("");
        snap.total_up_speed_bps = 1;
        let mut t = torrent("eeeeeeeeeeeeeeeeeeee", 100, 250);
        t.peers_connected = 30;
        t.tags = vec!["linux".into()];
        snap.torrents.push(t);
        snap.air_reach = AirReach {
            incoming: 3,
            private_address: true,
            up_since_unix: Some(0),
            ..AirReach::default()
        };
        let (f, changed) = measure(&mut book, &snap, &inp, 0);
        assert!(changed);
        assert_eq!(f.get(Metric::Uploaded), 8 * GIB);
        assert_eq!(f.get(Metric::Downloaded), 2 * GIB);
        assert_eq!(f.get(Metric::Streak), 3);
        assert_eq!(f.get(Metric::Age), 365);
        assert_eq!(f.get(Metric::NewYear), 1);
        assert_eq!(f.get(Metric::PeakSpeed), 120 * MIB);
        assert_eq!(f.get(Metric::Peers), 30);
        assert_eq!(f.get(Metric::Incoming), 3);
        assert_eq!(f.get(Metric::Labels), 1);
        assert_eq!(f.get(Metric::Rss), 2);
        // The link is not up: no uptime.
        assert_eq!(f.get(Metric::AirUptime), 0);
        // 03:00 on Air the 31st, and the upload going on now at 02:30.
        assert_eq!(book.nights, 2);
        let new = book.update(&f, inp.now_unix(), false, |_| None);
        for a in [
            Award::FirstCopy,
            Award::Ratio2,
            Award::FirstDownload,
            Award::FirstIncoming,
            Award::Crowd25,
            Award::Veteran,
            Award::Feeds,
            Award::Order,
            Award::NightShift,
            Award::Lightspeed,
            Award::NewYear,
        ] {
            assert!(new.contains(&a), "{a:?} not earned");
        }
        assert!(!new.contains(&Award::Streak7));
        // The same night again counts once.
        let (_, changed) = measure(&mut book, &snap, &inp, 0);
        assert!(!changed);
        assert_eq!(book.nights, 2);
    }

    #[test]
    fn the_history_dates_the_first_run() {
        let mut inp = inputs("2026-03-01 12:00");
        inp.archive.add_day("2025-01-01", 60 * GIB, 0);
        inp.days = vec![
            day("2026-02-01", 30 * GIB, 0),
            day("2026-02-02", 30 * GIB, 0),
        ];
        let snap = Snapshot::empty("");
        assert_eq!(
            date_of(Award::Up100G, &snap, &inp),
            noon("2026-02-02"),
            "60 + 30 + 30 GB crosses 100 GB on the second day"
        );
        assert_eq!(date_of(Award::Up1T, &snap, &inp), None);
        assert_eq!(date_of(Award::Veteran, &snap, &inp), noon("2026-01-01"));
        assert_eq!(date_of(Award::Hush, &snap, &inp), None);
    }

    fn date(text: &str) -> NaiveDate {
        parse_day(text).unwrap()
    }

    /// What one day with this upload, hour by hour, brings.
    fn feats(date_: &str, up: [u64; 24]) -> Vec<Metric> {
        let d = DayTotals {
            up: up.iter().sum(),
            hours: Some(DayHours {
                up,
                ..DayHours::default()
            }),
            ..DayTotals::default()
        };
        day_feats(date(date_), &d)
            .into_iter()
            .filter_map(|(m, has)| has.then_some(m))
            .collect()
    }

    #[test]
    fn some_days_are_feats() {
        let noon_only = std::array::from_fn(|h| u64::from(h == 12));
        assert_eq!(feats("2026-01-01", noon_only), [Metric::NewYear]);
        assert_eq!(feats("2028-02-29", noon_only), [Metric::LeapDay]);
        assert_eq!(feats("2026-02-13", noon_only), [Metric::Friday13]);
        assert_eq!(feats("2026-01-13", noon_only), [], "a Tuesday");
        assert_eq!(feats("2026-02-13", [0; 24]), [], "nothing given");
        // All 24 hours, or all but one.
        assert_eq!(feats("2026-06-10", [5; 24]), [Metric::AllDay]);
        assert_eq!(feats("2026-06-10", std::array::from_fn(|h| u64::from(h != 7))), []);
    }

    #[test]
    fn the_full_moon_is_where_the_almanac_has_it() {
        let at = |text: &str| {
            let t = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap();
            t.and_utc().timestamp() as u64
        };
        for full in [
            "2024-08-19 18:26",
            "2025-01-13 22:27",
            "2026-01-03 10:03",
            "2026-12-24 01:28",
        ] {
            assert!(from_full_moon(at(full)) < 0.1, "{full}: {}", from_full_moon(at(full)));
        }
        // A new moon is as far from it as it gets.
        assert!(from_full_moon(at("2026-01-18 19:52")) > 13.5);
        let small_hours = std::array::from_fn(|h| u64::from(h == 3));
        assert_eq!(feats("2026-12-24", small_hours), [Metric::FullMoon]);
        assert_eq!(feats("2026-12-28", small_hours), []);
        let evening = std::array::from_fn(|h| u64::from(h == 20));
        assert_eq!(feats("2026-12-24", evening), [], "not at night");
        // One moon a month: one or two nights of it.
        let nights = (0..354)
            .filter(|i| full_moon_night(date("2026-01-01") + chrono::Days::new(*i)))
            .count();
        assert!((12..=25).contains(&nights), "{nights}");
    }

    /// An Intake download finished `took` seconds after it was added.
    fn download(hash: &str, size: u64, added: u64, took: u64) -> TorrentRow {
        TorrentRow {
            kind: Kind::Intake,
            finished: true,
            downloaded_bytes: size,
            added_unix: added,
            finished_unix: Some(added + took),
            ..torrent(hash, size, 0)
        }
    }

    /// The award keys that a snapshot earns.
    fn earns(rows: Vec<TorrentRow>, inp: &Inputs) -> Vec<Award> {
        let mut book = Book::default();
        let mut snap = Snapshot::empty("");
        snap.torrents = rows;
        let (f, _) = measure(&mut book, &snap, inp, 0);
        book.update(&f, inp.now_unix(), false, |_| None)
    }

    #[test]
    fn downloads_bring_their_feats() {
        let inp = inputs("2026-06-15 18:00");
        let noon = noon("2026-06-10").unwrap();
        let big = 200 * MIB;
        let first = Award::FirstDownload;
        let got = |rows| earns(rows, &inp);
        assert_eq!(got(vec![download("a", big, noon, 59)]), [first, Award::Sprint]);
        assert_eq!(got(vec![download("a", big, noon, 60)]), [first]);
        assert_eq!(got(vec![download("a", 5 * MIB, noon, 5)]), [first], "too small");
        // Nearly all of it was on the disk already.
        let mut half = download("a", 4 * GIB, noon, 30);
        half.downloaded_bytes = big;
        assert_eq!(got(vec![half]), [first]);
        assert_eq!(
            got(vec![download("a", big, noon - 12 * 3600 - 300, 330)]),
            [first, Award::Midnight]
        );
        assert_eq!(
            got(vec![download("a", big, noon - 31 * DAY, 31 * DAY)]),
            [first, Award::Patience]
        );
        assert_eq!(got(vec![download("a", WHALE, noon, 9000)]), [first, Award::Whale]);
        // Ten on one day; nine and one on the next are not.
        let many = |last: u64| {
            (0..10u64)
                .map(|i| {
                    let later = if i == 9 { last } else { 0 };
                    download(&format!("{i:016}"), big, noon + i * 60 + later, 900)
                })
                .collect::<Vec<_>>()
        };
        assert!(got(many(0)).contains(&Award::BigCatch));
        assert!(!got(many(DAY)).contains(&Award::BigCatch));
    }

    #[test]
    fn a_small_copy_and_a_year_with_one_torrent() {
        let inp = inputs("2026-06-15 18:00");
        let year = inp.now_unix() - 365 * DAY;
        let mut t = torrent("aaaaaaaaaaaaaaaa", MIB - 1, MIB - 1);
        t.added_unix = year + 60;
        assert_eq!(earns(vec![t.clone()], &inp), [Award::FirstCopy, Award::Ant]);
        t.added_unix = year;
        assert!(earns(vec![t.clone()], &inp).contains(&Award::Faithful));
        t.state = SeedState::Paused;
        assert!(!earns(vec![t.clone()], &inp).contains(&Award::Faithful));
        // Whole since a week: the year runs from there.
        t.state = SeedState::Seeding;
        t.finished_unix = Some(inp.now_unix() - 7 * DAY);
        assert!(!earns(vec![t], &inp).contains(&Award::Faithful));
    }

    #[test]
    fn the_balance_is_the_day_one_overtakes_the_other() {
        let mut inp = inputs("2026-06-15 18:00");
        inp.archive.add_day("2026-05-01", 2 * GIB, 30 * GIB);
        inp.days = vec![
            day("2026-06-01", 10 * GIB, 0),
            day("2026-06-02", 30 * GIB, GIB),
            day("2026-06-03", 90 * GIB, 0),
        ];
        assert_eq!(balanced_on(&inp), Some("2026-06-02"));
        let snap = Snapshot::empty("");
        assert_eq!(date_of(Award::Balance, &snap, &inp), noon("2026-06-02"));
        // Always ahead: never the same.
        inp.archive.up = 99 * GIB;
        assert_eq!(balanced_on(&inp), None);
        // Small numbers cross by chance.
        inp.archive = DailyArchive::default();
        inp.days = vec![day("2026-06-01", 1, GIB), day("2026-06-02", 5 * GIB, GIB)];
        assert_eq!(balanced_on(&inp), None);
    }

    #[test]
    fn an_anniversary_comes_once_a_year() {
        let first = date("2024-02-29");
        assert!(!is_anniversary(first, first), "the first day itself");
        assert!(is_anniversary(first, date("2025-02-28")));
        assert!(!is_anniversary(first, date("2025-03-01")));
        assert!(is_anniversary(first, date("2028-02-29")));
        assert!(!is_anniversary(first, date("2028-02-28")));
        assert!(is_anniversary(date("2025-12-18"), date("2026-12-18")));
    }

    /// An update brings new awards: what the history already shows of them is the past (one
    /// toast), and only the first time. The old ones go on as they were.
    #[test]
    fn new_awards_count_the_history_once() {
        let text = r#"{"earned":{"streak_7":{"at":5,"seen":true}},"best":{"uploaded":1},"nights":100}"#;
        let mut book: Book = serde_json::from_str(text).unwrap();
        assert!(book.behind());
        let mut f = Facts::default();
        f.set(Metric::Uploaded, 800 * GIB);
        f.set(Metric::Streak, 30);
        f.set(Metric::Age, 800);
        let new = book.update(&f, 9_000, false, |a| (a == Award::Jackpot).then_some(700));
        let s = book.states();
        let of = |a: Award| (s[a as usize].earned_unix, s[a as usize].past);
        assert_eq!(of(Award::Streak7), (Some(5), false));
        assert_eq!(of(Award::Streak30), (Some(9_000), false), "an old award is news");
        assert_eq!(of(Award::Jackpot), (Some(700), true));
        assert_eq!(of(Award::Veteran2), (Some(9_000), true));
        assert_eq!(of(Award::Night100), (Some(9_000), true));
        assert!(new.contains(&Award::Veteran2) && !book.behind());
        // From now on a new award is news like any other.
        f.set(Metric::Age, 3 * 365);
        assert_eq!(book.update(&f, 9_500, false, |_| Some(1)), [Award::Veteran3]);
        let s = &book.states()[Award::Veteran3 as usize];
        assert_eq!((s.earned_unix, s.past), (Some(9_500), false));
    }

    fn services(data: &Path) -> crate::Services {
        use bolttorrent_core::{Config, Engine, SystemProbe};
        let config = Config {
            data_dir: Some(data.into()),
            ..Config::default()
        };
        let rt = tokio::runtime::Handle::current();
        let probe = Arc::new(SystemProbe::new(config.interface.clone()));
        let engine = Arc::new(Engine::start_offline(config, probe, rt.clone()).unwrap());
        crate::Services::new(
            engine,
            rt,
            &data.join("config.toml"),
            crate::Logging::install("info"),
            true,
        )
    }

    #[tokio::test]
    async fn the_first_run_counts_the_history_once() {
        let data = tempfile::tempdir().unwrap();
        let s = services(data.path());
        s.set_indexers(vec![crate::Indexer {
            name: "Jackett".into(),
            url: "http://127.0.0.1:9117/api".into(),
            api_key: String::new(),
            enabled: true,
        }])
        .unwrap();
        let list = s.achievements();
        assert_eq!(list.len(), RULES.len());
        let seeker = &list[Award::Seeker as usize];
        assert!(seeker.earned() && seeker.past && !seeker.seen);
        assert!(data.path().join("achievements.json").exists());
        s.achievements_seen(&[Award::Seeker]).unwrap();
        s.shutdown().await;

        // The next start remembers it, greeted, and counts nothing as the past any more.
        let again = services(data.path());
        let list = again.achievements();
        let seeker = &list[Award::Seeker as usize];
        assert!(seeker.earned() && seeker.past && seeker.seen);
        assert!(!again.state.achievements.inner.lock().fresh);
        again.shutdown().await;
    }

    #[test]
    fn the_file_loads_old_and_new_shapes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("achievements.json");
        // An older file with fewer fields and a newer one's unknown award: both kept.
        std::fs::write(
            &path,
            r#"{"earned":{"streak_7":{"at":5},"from_the_future":{"at":9,"seen":true}},"nights":2}"#,
        )
        .unwrap();
        let ach = Achievements::load(dir.path());
        assert!(!ach.inner.lock().fresh);
        let s = ach.states();
        assert_eq!(s[Award::Streak7 as usize].earned_unix, Some(5));
        assert!(!s[Award::Streak7 as usize].seen);
        assert_eq!(s[Award::NightShift as usize].earned_unix, None);
        {
            let mut inner = ach.inner.lock();
            inner.book.update(&Facts::default(), 50, false, |_| None);
            inner.dirty = true;
        }
        ach.flush();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("from_the_future"));
        let again = Achievements::load(dir.path());
        assert_eq!(
            again.states()[Award::NightShift as usize].earned_unix,
            Some(50)
        );
        assert!(
            Achievements::load(&dir.path().join("none"))
                .inner
                .lock()
                .fresh
        );
    }
}
