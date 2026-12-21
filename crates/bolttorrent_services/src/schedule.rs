//! The speed scheduler: inside a time window on chosen days the alternative limits are applied
//! through the engine; outside it the limits from before the window come back. The window may run
//! across midnight (22:00 to 06:00 belongs to the day it starts on).
//!
//! The limits are applied when the window opens (or its limits are edited) and restored when it
//! closes; a change made by hand inside the window holds until the window ends. Whether the
//! window is applied, and the limits to restore, are kept in `schedule.json`, so a restart inside
//! or after the window still ends it properly.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::bail;
use chrono::{Datelike, Timelike};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::{files, state::AppState};

/// Limits in KiB/s as the engine takes them: None (or 0) = unlimited.
pub type Limits = (Option<u32>, Option<u32>);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Schedule {
    pub enabled: bool,
    /// "HH:MM", local time.
    pub from: String,
    pub to: String,
    /// 0 = Sunday … 6 = Saturday.
    pub days: Vec<u8>,
    /// The limits inside the window; null = no limit, as everywhere else in BoltTorrent.
    pub up_kib: Option<u32>,
    pub down_kib: Option<u32>,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            enabled: false,
            from: "09:00".to_owned(),
            to: "18:00".to_owned(),
            days: (0..7).collect(),
            up_kib: None,
            down_kib: None,
        }
    }
}

/// Minutes after midnight of "HH:MM".
pub fn minutes(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

impl Schedule {
    /// Checks the times and tidies the days; refuses what cannot be a window.
    pub fn normalized(mut self) -> anyhow::Result<Self> {
        let (Some(_), Some(_)) = (minutes(&self.from), minutes(&self.to)) else {
            bail!("Use HH:MM (00:00 to 23:59) for the times of the speed schedule");
        };
        self.days.retain(|d| *d < 7);
        self.days.sort_unstable();
        self.days.dedup();
        self.up_kib = self.up_kib.filter(|&k| k > 0);
        self.down_kib = self.down_kib.filter(|&k| k > 0);
        Ok(self)
    }

    /// Whether the moment (day of the week, 0 = Sunday; minutes after midnight) is inside.
    /// Equal start and end mean the whole day.
    pub fn contains(&self, weekday: u8, minute: u32) -> bool {
        let (Some(from), Some(to)) = (minutes(&self.from), minutes(&self.to)) else {
            return false;
        };
        let day = |d: u8| self.days.contains(&d);
        let yesterday = (weekday + 6) % 7;
        match from.cmp(&to) {
            std::cmp::Ordering::Equal => day(weekday),
            std::cmp::Ordering::Less => day(weekday) && minute >= from && minute < to,
            std::cmp::Ordering::Greater => {
                (day(weekday) && minute >= from) || (day(yesterday) && minute < to)
            }
        }
    }

    fn alt(&self) -> Limits {
        (
            self.up_kib.filter(|&k| k > 0),
            self.down_kib.filter(|&k| k > 0),
        )
    }
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Applied {
    pub active: bool,
    /// The limits from before the window.
    pub normal: Limits,
    /// The limits the window set.
    pub alt: Limits,
    /// A change is under way: written before the limits change and cleared after. A start that
    /// finds it makes the change again, and `normal` is right whatever limits it finds.
    pub pending: bool,
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Nothing,
    Apply(Limits),
    Restore(Limits),
}

/// What to do now. `current` = the limits in effect.
pub fn step(st: &mut Applied, sched: &Schedule, inside: bool, current: Limits) -> Step {
    let want = sched.enabled && inside;
    if want {
        let alt = sched.alt();
        if !st.active {
            *st = Applied {
                active: true,
                normal: current,
                alt,
                pending: false,
            };
            return Step::Apply(alt);
        }
        if st.alt != alt || st.pending {
            // the window's own limits were edited while it is open
            st.alt = alt;
            st.pending = false;
            return Step::Apply(alt);
        }
        return Step::Nothing;
    }
    if st.active {
        st.active = false;
        st.pending = false;
        return Step::Restore(st.normal);
    }
    Step::Nothing
}

pub struct Scheduler {
    file: PathBuf,
    applied: Mutex<Applied>,
    pub wake: Notify,
}

impl Scheduler {
    pub fn load(data_dir: &Path) -> Self {
        let file = data_dir.join("schedule.json");
        Self {
            applied: Mutex::new(files::load(&file)),
            file,
            wake: Notify::new(),
        }
    }
}

/// The schedule's hours are on: the limits that come back after them, and when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduleNow {
    pub normal: Limits,
    /// "HH:MM"; None when the hours are the whole day.
    pub until: Option<String>,
}

impl Scheduler {
    pub fn now(&self, sched: &Schedule) -> Option<ScheduleNow> {
        let st = self.applied.lock();
        st.active.then(|| ScheduleNow {
            normal: st.normal,
            until: (sched.from != sched.to).then(|| sched.to.clone()),
        })
    }

    /// Keeps `normal` as the limits that come back after the hours. False when the hours are
    /// not on: then the limits are the engine's to set.
    pub fn set_normal(&self, normal: Limits) -> anyhow::Result<bool> {
        let mut st = self.applied.lock();
        if !st.active {
            return Ok(false);
        }
        let next = Applied {
            normal,
            ..st.clone()
        };
        files::save(&self.file, &next)?;
        *st = next;
        Ok(true)
    }
}

fn now_local() -> (u8, u32) {
    let now = chrono::Local::now();
    (
        now.weekday().num_days_from_sunday() as u8,
        now.hour() * 60 + now.minute(),
    )
}

/// One look at the clock: applies or restores the limits when the window opens or closes.
pub async fn tick(state: &Arc<AppState>) {
    let sched = state.settings.lock().schedule.clone();
    let (weekday, minute) = now_local();
    let settings = state.engine.snapshot().settings.clone();
    let current = (settings.upload_limit_kib, settings.download_limit_kib);
    let sc = &state.schedule;
    let (before, todo, under_way) = {
        let mut st = sc.applied.lock();
        let before = st.clone();
        let todo = step(&mut st, &sched, sched.contains(weekday, minute), current);
        let under_way = Applied {
            active: true,
            pending: true,
            ..st.clone()
        };
        (before, todo, under_way)
    };
    let (limits, what) = match todo {
        Step::Nothing => return,
        Step::Apply(l) => (l, "applied the alternative limits"),
        Step::Restore(l) => (l, "restored the normal limits"),
    };
    let show = |k: Option<u32>| k.map_or("unlimited".to_owned(), |k| format!("{k} KiB/s"));
    // First the limits to go back to: without them on disk, a crash after the change would make
    // the window's limits the normal ones for good.
    if let Err(e) = files::save(&sc.file, &under_way) {
        tracing::warn!("Speed schedule: the limits stay, as its state could not be saved: {e:#}");
        *sc.applied.lock() = before;
        return;
    }
    match state.engine.set_limits(limits.0, limits.1).await {
        Ok(()) => {
            tracing::info!(
                "Speed schedule: {what} (upload {}, download {})",
                show(limits.0),
                show(limits.1)
            );
            let st = sc.applied.lock().clone();
            if let Err(e) = files::save(&sc.file, &st) {
                tracing::warn!("Speed schedule: could not save its state: {e:#}");
            }
        }
        Err(e) => {
            // tried again on the next look
            tracing::warn!("Speed schedule: could not change the limits: {e:#}");
            *sc.applied.lock() = before;
        }
    }
}

/// Looks at the clock every 20 seconds and whenever the settings change.
pub async fn run(state: Arc<AppState>) {
    loop {
        tick(&state).await;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(20)) => {}
            _ = state.schedule.wake.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sched(from: &str, to: &str, days: &[u8]) -> Schedule {
        Schedule {
            enabled: true,
            from: from.to_owned(),
            to: to.to_owned(),
            days: days.to_vec(),
            up_kib: Some(100),
            down_kib: None,
        }
    }

    const H: u32 = 60;

    #[tokio::test]
    async fn the_normal_limits_are_on_disk_before_they_are_changed() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::testserver::offline_state(dir.path());
        let limits = || {
            let s = state.engine.snapshot().settings.clone();
            (s.upload_limit_kib, s.download_limit_kib)
        };
        let normal = (Some(500), Some(2000));
        state.engine.set_limits(normal.0, normal.1).await.unwrap();
        state.settings.lock().schedule = sched("00:00", "00:00", &[0, 1, 2, 3, 4, 5, 6]);
        // the state cannot be saved: nothing is changed
        let file = &state.schedule.file;
        std::fs::create_dir(file).unwrap();
        tick(&state).await;
        assert_eq!(limits(), normal);
        std::fs::remove_dir(file).unwrap();
        tick(&state).await;
        assert_eq!(limits(), (Some(100), None));
        let kept: Applied = files::load(file);
        assert_eq!((kept.active, kept.pending, kept.normal), (true, false, normal));
        state.settings.lock().schedule.enabled = false;
        tick(&state).await;
        assert_eq!(limits(), normal);
        assert!(!files::load::<Applied>(file).active);
    }

    #[test]
    fn windows_by_day_and_across_midnight() {
        let day = sched("09:00", "18:00", &[1, 2, 3, 4, 5]);
        assert!(day.contains(1, 9 * H));
        assert!(day.contains(5, 17 * H + 59));
        assert!(!day.contains(5, 18 * H));
        assert!(!day.contains(6, 12 * H), "Saturday is not chosen");

        // Friday night into Saturday morning
        let night = sched("22:00", "06:00", &[5]);
        assert!(night.contains(5, 23 * H));
        assert!(night.contains(6, 5 * H + 59), "the window began on Friday");
        assert!(!night.contains(6, 6 * H));
        assert!(!night.contains(6, 23 * H), "Saturday night is not chosen");
        assert!(!night.contains(5, 3 * H), "Thursday night is not chosen");
        // Saturday night into Sunday: the week wraps
        let sat = sched("22:00", "06:00", &[6]);
        assert!(sat.contains(0, H));

        assert!(sched("00:00", "00:00", &[3]).contains(3, 0));
        assert!(!sched("00:00", "00:00", &[3]).contains(4, 0));
        assert!(!sched("9:00", "25:00", &[3]).contains(3, 10 * H));
    }

    #[test]
    fn times_are_checked() {
        assert_eq!(minutes("07:30"), Some(450));
        assert_eq!(minutes("7:05"), Some(425));
        assert!(minutes("24:00").is_none() && minutes("ab").is_none());
        let s = Schedule {
            days: vec![6, 1, 1, 9],
            up_kib: Some(0),
            ..Default::default()
        }
        .normalized()
        .unwrap();
        assert_eq!((s.days, s.up_kib), (vec![1, 6], None));
        assert!(
            Schedule {
                from: "x".into(),
                ..Default::default()
            }
            .normalized()
            .is_err()
        );
    }

    #[test]
    fn the_normal_limits_are_edited_while_the_hours_are_on() {
        let dir = tempfile::tempdir().unwrap();
        let s = sched("09:00", "18:00", &[1]);
        let sc = Scheduler::load(dir.path());
        assert!(!sc.set_normal((Some(1), None)).unwrap(), "the engine has them");
        assert_eq!(sc.now(&s), None);
        step(&mut sc.applied.lock(), &s, true, (Some(500), Some(2000)));
        let now = sc.now(&s).unwrap();
        assert_eq!((now.normal, now.until.as_deref()), ((Some(500), Some(2000)), Some("18:00")));
        assert!(sc.set_normal((Some(700), None)).unwrap());
        assert_eq!(
            step(&mut sc.applied.lock(), &s, false, (Some(100), None)),
            Step::Restore((Some(700), None))
        );
        // Kept over a restart inside the hours.
        assert_eq!(Scheduler::load(dir.path()).now(&s).unwrap().normal, (Some(700), None));
    }

    #[test]
    fn applies_on_entry_restores_on_exit() {
        let s = sched("09:00", "18:00", &[1]);
        let mut st = Applied::default();
        let normal = (Some(500), Some(2000));
        assert_eq!(step(&mut st, &s, false, normal), Step::Nothing);
        assert_eq!(
            step(&mut st, &s, true, normal),
            Step::Apply((Some(100), None))
        );
        // a change by hand inside the window holds
        assert_eq!(step(&mut st, &s, true, (Some(300), None)), Step::Nothing);
        // editing the window's own limits applies them at once
        let mut s2 = s.clone();
        s2.down_kib = Some(50);
        assert_eq!(
            step(&mut st, &s2, true, (Some(100), None)),
            Step::Apply((Some(100), Some(50)))
        );
        // the window ends: the limits from before it come back
        assert_eq!(
            step(&mut st, &s2, false, (Some(100), Some(50))),
            Step::Restore(normal)
        );
        assert_eq!(step(&mut st, &s2, false, normal), Step::Nothing);
        // a change that a crash cut short is made again, whatever limits are found
        for found in [normal, (Some(100), None)] {
            let cut = Applied {
                active: true,
                normal,
                alt: (Some(100), None),
                pending: true,
            };
            let mut st = cut.clone();
            assert_eq!(step(&mut st, &s, true, found), Step::Apply((Some(100), None)));
            assert_eq!((st.normal, st.pending), (normal, false));
            assert_eq!(step(&mut st, &s, true, found), Step::Nothing);
            let mut st = cut;
            assert_eq!(step(&mut st, &s, false, found), Step::Restore(normal));
            assert_eq!(step(&mut st, &s, false, normal), Step::Nothing);
        }
        // switching the schedule off inside the window also restores
        assert!(matches!(step(&mut st, &s, true, normal), Step::Apply(_)));
        let mut off = s.clone();
        off.enabled = false;
        assert_eq!(
            step(&mut st, &off, true, (Some(100), None)),
            Step::Restore(normal)
        );
    }
}
