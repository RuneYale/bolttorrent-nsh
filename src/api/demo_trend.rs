//! The demo engine's long history (`bolttorrent_core::trend`, the real engine's own store): a
//! month that looks lived in. Evenings are busier than mornings, most nights the computer is
//! asleep, downloads come in bursts, and the last hours lead to the speeds of now. Made from the
//! absolute time, so every span tells the same story.

use std::collections::BTreeMap;

use bolttorrent_core::trend::{Moved, Part, Trend};
use chrono::{Datelike as _, Timelike as _};

use super::{MB, Rng, SPAN, Scenario, State};
use crate::api::{ChartSpan, History, Kind, StateName, UploadDays, WindowShare};

const HOUR: u64 = 3600;
const DAY: u64 = 86_400;
/// How much goes on at each hour of the local day, against the busiest one.
const DAY_SHAPE: [f64; 25] = [
    0.55, 0.40, 0.26, 0.18, 0.15, 0.14, 0.16, 0.22, 0.30, 0.36, 0.40, 0.42, 0.46, 0.44, 0.42, 0.46,
    0.54, 0.66, 0.80, 0.94, 1.00, 0.98, 0.88, 0.72, 0.55,
];
/// The computer slept for a quarter of an hour not two hours ago.
const NAP: std::ops::Range<u64> = 5700..6600;

/// A made-up number in 0..1 that is always the same for the same two.
fn chance(a: u64, b: u64) -> f64 {
    Rng::new((a as u32).wrapping_mul(0x9e37_79b1) ^ (b as u32).wrapping_mul(0x85eb_ca6b)).next()
}

/// Noise that passes smoothly from one stretch of `each` seconds to the next, 0..1.
fn drift(t: u64, each: u64, salt: u64) -> f64 {
    let (n, f) = (t / each, (t % each) as f64 / each as f64);
    let f = f * f * (3. - 2. * f);
    chance(n, salt) * (1. - f) + chance(n + 1, salt) * f
}

/// What each torrent moves a second at a moment; none while the computer sleeps.
struct Life {
    now: u64,
    from: u64,
    /// Hash, name, Air's; its share of the upload and of the downloads of those days.
    who: Vec<(String, String, bool, f64, f64)>,
    up: f64,
}

impl Life {
    fn asleep(&self, t: u64) -> bool {
        let ago = self.now.saturating_sub(t);
        if t < self.from || NAP.contains(&ago) {
            return true;
        }
        if ago < 4 * HOUR {
            return false;
        }
        // A trip, then the nights: to bed after one, up by nine, some nights it runs through.
        if (10 * DAY + 7 * HOUR..11 * DAY + 12 * HOUR).contains(&ago) {
            return true;
        }
        let at = crate::format::local(t);
        let day = at.num_days_from_ce() as u64;
        let hour = f64::from(at.hour()) + f64::from(at.minute()) / 60.;
        let (bed, up) = (0.8 + 1.4 * chance(day, 1), 7.4 + 1.8 * chance(day, 2));
        chance(day, 3) < 0.75 && (bed..up).contains(&hour)
    }

    fn shape(t: u64) -> f64 {
        let at = crate::format::local(t);
        let (h, f) = (at.hour() as usize, f64::from(at.minute()) / 60.);
        let day = DAY_SHAPE[h] * (1. - f) + DAY_SHAPE[h + 1] * f;
        let weekend = if at.weekday().number_from_monday() > 5 { 1.25 } else { 1. };
        day * weekend * (0.7 + 0.6 * drift(t, DAY, 4))
    }

    /// Up and down of every torrent, bytes a second.
    fn at(&self, t: u64, out: &mut [(f64, f64)]) {
        // The last hours rise to the speeds the window opens with.
        let near = 1. - (self.now.saturating_sub(t) as f64 / (3. * HOUR as f64)).min(1.);
        let shape = Self::shape(t) * 0.8 * (1. - near) + near;
        let noise = 0.62 + 0.5 * drift(t, 1500, 5) + 0.26 * drift(t, 170, 6);
        // A download or two in a stretch of a few hours, more of them in the evening.
        let slot = t / (3 * HOUR);
        let busy = near > 0.4 || chance(slot, 7) < 0.25 + 0.5 * Self::shape(t);
        let mut sum = (0., 0.);
        for (i, ((_, _, _, up, down), o)) in self.who.iter().zip(out.iter_mut()).enumerate() {
            // Who gives the most changes from one part of the day to the next.
            let turn = 0.25 + 1.5 * drift(t, 5 * HOUR, 20 + i as u64);
            o.0 = up * (turn * (1. - near) + near);
            let on = chance(slot, 60 + i as u64) < 0.3 + near;
            o.1 = if busy && on { down * (0.4 + 0.9 * drift(t, 900, 90 + i as u64)) } else { 0. };
            sum = (sum.0 + o.0, sum.1 + o.1);
        }
        let k = if sum.0 > 0. { self.up * shape * noise / sum.0 } else { 0. };
        for o in out.iter_mut() {
            o.0 *= k;
        }
    }
}

impl State {
    /// Fills every span but the half hour, whose seconds the chart has already (`hist`).
    pub(super) fn make_trend(&mut self) {
        self.trend = Trend::default();
        if self.opts.scenario.empty() {
            return;
        }
        let now = self.now;
        // On the first day BoltTorrent has run since this morning.
        let from = match self.opts.scenario {
            Scenario::FirstDay => now - 5 * HOUR,
            _ => 0,
        };
        let life = Life {
            now,
            from,
            who: self
                .torrents
                .iter()
                .map(|t| {
                    let air = t.t.kind == Kind::Air;
                    let up = if t.up_base > 0. { t.up_base } else { 0.06 * MB };
                    let down = match t.t.state {
                        _ if air => 0.,
                        StateName::Downloading => t.down_base,
                        _ => 2.6 * MB,
                    };
                    (t.t.info_hash.clone(), t.t.name.clone(), air, up, down)
                })
                .collect(),
            // The half hour the chart opens with, on the whole.
            up: self.hist.up.iter().sum::<f64>() / self.hist.up.len().max(1) as f64,
        };
        // From the finest span to the longest, whose peaks are never below the shorter ones'.
        let mut fastest: BTreeMap<u64, [u64; 3]> = self.fast_tens().into_iter().collect();
        let mut rates = vec![(0., 0.); life.who.len()];
        for span in [ChartSpan::Hours3, ChartSpan::Day, ChartSpan::Week, ChartSpan::Month] {
            let step = span.step();
            // Looks at a few moments of each step; at every second of the shortest.
            let looks = if step == 10 { 10 } else { (step / 300).clamp(5, 12) };
            let first = (now - span.secs()) / step + 1;
            for n in first..=now / step {
                let at = n * step;
                let (mut ran, mut peak) = (0u64, [0f64; 3]);
                let mut sums = vec![(0f64, 0f64); life.who.len()];
                for i in 0..looks {
                    let t = at + (2 * i + 1) * step / (2 * looks);
                    if t > now || life.asleep(t) {
                        continue;
                    }
                    ran += 1;
                    self.rates(&life, t, &mut rates);
                    let mut all = [0f64; 3];
                    for ((sum, r), who) in sums.iter_mut().zip(&rates).zip(&life.who) {
                        *sum = (sum.0 + r.0, sum.1 + r.1);
                        all[0] += r.0;
                        all[1] += if who.2 { r.0 } else { 0. };
                        all[2] += r.1;
                    }
                    for (p, v) in peak.iter_mut().zip(all) {
                        *p = p.max(v);
                    }
                }
                if ran == 0 {
                    continue;
                }
                let secs = ran * step / looks;
                let each = step as f64 / looks as f64;
                let parts: Vec<Part> = sums
                    .iter()
                    .zip(&life.who)
                    .filter(|(s, _)| s.0 + s.1 > 0.)
                    .map(|(s, who)| Part {
                        info_hash: &who.0,
                        name: &who.1,
                        air: who.2,
                        up: (s.0 * each) as u64,
                        down: (s.1 * each) as u64,
                        peers: 2 + (chance(n, 200) * 9.) as u32,
                    })
                    .collect();
                let up = parts.iter().map(|p| p.up).sum();
                let air_up = parts.iter().filter(|p| p.air).map(|p| p.up).sum();
                let down = parts.iter().map(|p| p.down).sum();
                let moved = Moved { up, air_up, down, disk: down };
                // The half hour is known by the second, the rest by the looks; the shortest
                // step is its own peak.
                let mut peak = peak.map(|p| p as u64);
                if step == 10 || self.now - at < SPAN as u64 {
                    peak = [0; 3];
                }
                for (_, p) in fastest.range(at..at + step) {
                    peak = std::array::from_fn(|i| peak[i].max(p[i]));
                }
                let mean = if secs >= 5 { [up, air_up, down].map(|v| v / secs) } else { [0; 3] };
                fastest.insert(at, std::array::from_fn(|i| peak[i].max(mean[i])));
                self.trend.fill(step, at, secs.max(1), moved, peak, &parts);
            }
        }
        self.make_days(&life);
    }

    /// The half hour by ten seconds: when each begins, and its speeds up, of Air, and down.
    fn fast_tens(&self) -> Vec<(u64, [u64; 3])> {
        let first = self.now + 1 - self.hist.up.len() as u64;
        (first.div_ceil(10)..self.now / 10)
            .map(|n| {
                let from = (n * 10 - first) as usize;
                let mean = |v: &[f64]| (v[from..from + 10].iter().sum::<f64>() / 10.) as u64;
                (n * 10, [mean(&self.hist.up), mean(&self.hist.air_up), mean(&self.hist.down)])
            })
            .collect()
    }

    /// The rates of a moment: of the chart's own seconds where it has them.
    fn rates(&self, life: &Life, t: u64, out: &mut [(f64, f64)]) {
        let ago = (self.now - t) as usize;
        if ago < SPAN {
            for (t, o) in self.torrents.iter().zip(out) {
                let i = SPAN - 1 - ago;
                let get = |v: &Vec<f64>| v.get(i).copied().unwrap_or(0.);
                *o = (get(&t.hist.up), get(&t.hist.down));
            }
        } else {
            life.at(t, out);
        }
    }

    /// Each torrent's upload by the quarter of a day: its last day is the hours it shows, and
    /// the rest of what it gave away lies in the days since it was added.
    fn make_days(&mut self, life: &Life) {
        let now = self.now;
        for (n, t) in self.torrents.iter_mut().enumerate() {
            let t = &mut t.t;
            let hours: u64 = t.up_hours.iter().sum();
            // Its last day too has the night asleep and the evening busy.
            let of_day: Vec<f64> = (0..24u64)
                .map(|i| now - (23 - i) * HOUR)
                .map(|at| match life.asleep(at) {
                    true => 0.,
                    false => Life::shape(at) * (0.6 + 0.8 * chance(at / HOUR, 400 + n as u64)),
                })
                .collect();
            let all: f64 = of_day.iter().sum();
            if hours > 0 && all > 0. {
                t.up_hours = of_day.iter().map(|v| (hours as f64 * v / all) as u64).collect();
            }
            let before = t.uploaded_bytes.saturating_sub(hours) as f64 * 0.85;
            let quarters: Vec<(u64, f64)> = (4..120u64)
                .rev()
                .map(|q| now - q * 6 * HOUR)
                .filter(|&at| at > t.added_unix && !life.asleep(at))
                .map(|at| (at, Life::shape(at) * (0.3 + chance(at / DAY, 300 + n as u64))))
                .collect();
            let all: f64 = quarters.iter().map(|q| q.1).sum();
            for (at, v) in quarters {
                self.trend.count_day(&t.info_hash, at, (before * v / all) as u64);
            }
            for (i, &up) in t.up_hours.iter().enumerate().filter(|(_, up)| **up > 0) {
                let at = now - (23 - i as u64) * HOUR;
                self.trend.count_day(&t.info_hash, at, up);
            }
        }
    }

    /// The second that just passed, as the engine counts it.
    pub(super) fn trend_tick(&mut self) {
        let last = |v: &Vec<f64>| v.last().copied().unwrap_or(0.) as u64;
        let moved = Moved {
            up: last(&self.hist.up),
            air_up: last(&self.hist.air_up),
            down: last(&self.hist.down),
            disk: last(&self.hist.disk),
        };
        let parts = self
            .torrents
            .iter()
            .filter(|t| t.t.up_bps > 0 || t.t.down_bps > 0)
            .map(|t| Part {
                info_hash: &t.t.info_hash,
                name: &t.t.name,
                air: t.t.kind == Kind::Air,
                up: t.t.up_bps,
                down: t.t.down_bps,
                peers: t.t.peers_connected,
            });
        self.trend.add(self.now, moved, parts);
        for t in self.torrents.iter().filter(|t| t.t.up_bps > 0) {
            self.trend.count_day(&t.t.info_hash, self.now, t.t.up_bps);
        }
    }

    pub(super) fn long_history(&self, span: ChartSpan) -> History {
        self.trend.history(span, self.hist.end_unix)
    }

    pub(super) fn long_window(&self, span: ChartSpan, from: u64, to: u64) -> Vec<WindowShare> {
        self.trend.window(span, from, to)
    }

    pub(super) fn upload_days(&self, hash: &str) -> UploadDays {
        self.trend.upload_days(hash, self.hist.end_unix)
    }
}

#[cfg(test)]
mod tests {
    use super::super::DemoOptions;
    use super::*;

    fn made(scenario: Scenario) -> State {
        let (tx, _) = async_channel::unbounded();
        State::new(DemoOptions { scenario, ..Default::default() }, tx)
    }

    /// The month of the demo looks lived in: evenings above mornings, nights and naps the
    /// computer slept, and a longer span never says a lower peak than a shorter one.
    #[test]
    fn the_long_history_looks_lived_in() {
        let s = made(Scenario::Normal);
        let month = s.long_history(ChartSpan::Month);
        let mean = |hours: std::ops::Range<u32>| {
            let (mut sum, mut ran) = (0, 0);
            for i in 0..month.up.len() - 4 {
                let at = month.end_unix / HOUR * HOUR - (month.up.len() - 1 - i) as u64 * HOUR;
                if hours.contains(&crate::format::local(at).hour()) {
                    (sum, ran) = (sum + month.up[i], ran + u64::from(month.secs[i]));
                }
            }
            sum / ran.max(1)
        };
        assert!(mean(19..22) > mean(9..12) * 3 / 2);
        let slept = month.secs.iter().filter(|s| **s == 0).count();
        assert!((60..360).contains(&slept), "{slept} hours of 720");
        // The hour that runs now, unless it has only just begun: it is first looked at 150 s in.
        let ran = month.secs.last().copied().unwrap_or(0);
        assert!(ran > 0 || month.end_unix % HOUR < 150, "{ran} s of this hour");

        let mut before = [0; 3];
        for span in [ChartSpan::Hours3, ChartSpan::Hours12, ChartSpan::Day, ChartSpan::Week, ChartSpan::Month] {
            let h = s.long_history(span);
            assert!(h.secs.contains(&0), "{span:?} has a gap");
            let top = |v: &[u64]| v.iter().copied().max().unwrap_or(0);
            let now = [top(&h.peak_up), top(&h.peak_air_up), top(&h.peak_down)];
            assert!(now.iter().zip(before).all(|(a, b)| *a >= b), "{span:?}: {now:?} {before:?}");
            before = now;
            assert!(h.up.iter().zip(&h.air_up).all(|(all, air)| air <= all));
        }
    }

    /// What the details panel shows of a seed: the last day's hours are in the last quarters,
    /// and nothing before it was added.
    #[test]
    fn the_days_of_a_torrent_agree_with_its_hours() {
        for scenario in [Scenario::Normal, Scenario::FirstDay, Scenario::Empty] {
            let s = made(scenario);
            for t in &s.torrents {
                let t = &t.t;
                let d = s.upload_days(&t.info_hash);
                let hours: u64 = t.up_hours.iter().sum();
                let last: u64 = d.quarters.iter().rev().take(5).sum();
                assert!(last + 64 * 1024 >= hours, "{}: {last} {hours}", t.name);
                assert!(d.quarters.iter().sum::<u64>() <= t.uploaded_bytes.max(hours) + 64 * 1024);
            }
        }
    }
}
