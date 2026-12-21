//! The demo engine's numbers of «Здоровье Эфира» and of the health mark (round 14): Air's hours
//! for every scenario, and `--scenario unwell`, the moment its pictures were drawn at. The VPN
//! came back on another address 47 minutes ago, port 51413 was busy, and nobody has connected
//! since; a tracker's address is dead at four torrents; three downloads are in trouble.

use super::{EngineEvent, GB, MB, Rng, SPAN, Scenario, Seed, State, make_torrent};
use crate::api::{AirHour, AirReach, ContentHint, EventKind, Kind, Link, StateName, Tracker};

/// Since Air's last start: 14:33 to 15:20.
const RESTARTED: u64 = 47 * 60;
const OTHER_SESSION: u64 = 7700;
/// The two drops before it, seconds ago and for how long: 11:19 for 40 s, 03:02 for 6 min.
const DROPS: [(u64, u64); 2] = [(4 * 3600 + 60, 40), (12 * 3600 + 18 * 60, 360)];
const DEAD: &str = "tracker.example.net";
const NO_HOST: &str =
    "error looking up hostname tracker.example.net: No such host is known. (os error 11001)";

impl State {
    pub(super) fn air_reach(&self) -> AirReach {
        let unwell = self.shut();
        let session = if unwell { RESTARTED } else { OTHER_SESSION };
        AirReach {
            incoming: if unwell || self.opts.reach_none { 0 } else { 37 },
            private_address: true,
            up_since_unix: self.up().then(|| self.started.saturating_sub(session)),
            hours: self.air_hours(session),
        }
    }

    /// Nobody gets in since the port moved.
    fn shut(&self) -> bool {
        matches!(self.opts.scenario, Scenario::Unwell | Scenario::Troubles)
    }

    /// About thirty visitors an hour, fewer at night; none since the start when nobody gets in.
    fn air_hours(&self, session: u64) -> [Option<AirHour>; 24] {
        if self.opts.scenario.empty() {
            return [None; 24];
        }
        let mut r = Rng::new(1433);
        let start = (self.started / 3600).saturating_sub(23) * 3600;
        let up_at = self.started.saturating_sub(session);
        let shut = self.shut() || self.opts.reach_none;
        std::array::from_fn(|h| {
            let (from, to) = (start + h as u64 * 3600, start + (h as u64 + 1) * 3600);
            let wave = 16. + r.next() * 22.;
            // The hour before the restart is the one the window names.
            let whole = if to <= up_at && up_at < to + 3600 { 37. } else { wave };
            let open = if shut { up_at.clamp(from, to) - from } else { self.started.min(to) - from };
            let lost: u64 = DROPS
                .iter()
                .filter(|_| self.opts.scenario == Scenario::Unwell)
                .map(|(ago, secs)| (self.started - ago, *secs))
                .filter(|(at, _)| (from..to).contains(at))
                .map(|(_, secs)| secs)
                .sum();
            Some(AirHour {
                incoming: (whole * open as f64 / 3600.) as u64,
                up_secs: (self.started.min(to) - from).saturating_sub(lost),
            })
        })
    }

    pub(super) fn make_unwell(&mut self) {
        let now = self.now;
        self.link = Link::Up {
            adapter: super::DEMO_ADAPTER.into(),
            address: "10.8.0.6".into(),
            listen_port: Some(50122),
        };
        self.settings.air_port = Some(50122);
        self.settings.air_port_lost = Some(51413);
        self.settings.max_active_downloads = 4;

        let cartoons = Seed {
            down: Some(0.04 * MB),
            queue: Some(3),
            peers: Some(3),
            seeders: Some(0),
            ratio: Some(2.0),
            ..Seed::new(
                "Internet Archive — 1930s cartoons",
                Kind::Intake,
                3.6 * GB,
                ContentHint::Video,
                0.58,
            )
        };
        let mut cartoons = make_torrent(&mut self.r, &mut self.hash_n, &cartoons, now);
        // "Archive" reads as Arch Linux to the demo, with its web seeds.
        cartoons.t.web_seeds = 0;
        cartoons.t.category = Some(crate::i18n::L("Video", "Видео").to_owned());
        cartoons.hist.up = vec![0.; SPAN];
        cartoons.hist.down = vec![0.04 * MB; SPAN];
        cartoons.hist.peers = vec![3; SPAN];
        let at = self
            .torrents
            .iter()
            .position(|t| t.t.name.starts_with("Fedora"))
            .unwrap_or(self.torrents.len());
        self.torrents.insert(at, cartoons);

        let dead = || Tracker {
            host: DEAD.into(),
            seeders: None,
            leechers: None,
            last_ok_secs: Some(3 * 3600),
            next_announce_secs: Some(600),
            error: Some(NO_HOST.into()),
            contacted: true,
            warning: None,
        };
        for t in &mut self.torrents {
            let t = &mut t.t;
            t.running_secs = match t.state {
                StateName::Seeding if t.kind == Kind::Air => RESTARTED,
                StateName::Seeding | StateName::Downloading => 3 * 3600,
                _ => 0,
            };
            t.lone_pieces = (t.state == StateName::Downloading).then_some(0);
            let starts = |names: &[&str]| names.iter().any(|n| t.name.starts_with(n));
            if starts(&["Blender", "MIT", "Debian"]) {
                t.trackers.push(dead());
            } else if starts(&["Photo archive"]) {
                // Its only tracker.
                t.trackers = vec![dead()];
            } else if starts(&["OpenStreetMap"]) {
                t.seeders = Some(1);
                t.availability = Some(1.2);
            } else if starts(&["Internet Archive"]) {
                t.availability = Some(0.87);
                t.lone_pieces = Some(120);
            }
        }
        if let Some(t) = self.torrents.iter_mut().find(|t| t.t.name.starts_with("Kdenlive")) {
            t.down_base = 0.;
            t.t.down_bps = 0;
            t.t.peers_connected = 0;
            t.t.peers.clear();
            t.t.seeders = Some(0);
            t.t.availability = None;
            t.t.lone_pieces = None;
            t.t.stalled_secs = 2 * 3600;
        }

        // The half hour of the chart is past the last drop: no dip in it.
        let dip = SPAN - 840..SPAN - 770;
        let level = |v: &mut Vec<f64>| {
            let before = v[dip.start - 1];
            v[dip.clone()].fill(before);
        };
        level(&mut self.hist.up);
        for t in &mut self.torrents {
            level(&mut t.hist.up);
        }

        self.log.retain(|e| {
            !matches!(
                e.kind,
                EventKind::AdapterLost
                    | EventKind::AdapterBack
                    | EventKind::PortFallback
                    | EventKind::TrackerError
            )
        });
        let mut tell = |ago: u64, kind, text: &str| {
            self.log.push(EngineEvent {
                at_unix: now - ago,
                kind,
                info_hash: None,
                name: None,
                text: text.to_owned(),
                scope: Some(Kind::Air),
            });
        };
        const BACK: &str = "Adapter available again";
        tell(RESTARTED + 5, EventKind::AdapterLost, "Adapter address changed");
        tell(RESTARTED, EventKind::AdapterBack, BACK);
        tell(
            RESTARTED,
            EventKind::PortFallback,
            "Air port 51413 is reserved or in use. Using port 50122.",
        );
        for (ago, secs) in DROPS {
            tell(ago, EventKind::AdapterLost, super::NO_ADAPTER);
            tell(ago - secs, EventKind::AdapterBack, BACK);
        }
        tell(
            4 * 3600 + 18 * 60,
            EventKind::TrackerError,
            &format!("{DEAD} · {NO_HOST}"),
        );
        self.log.sort_by_key(|e| std::cmp::Reverse(e.at_unix));
    }
}

#[cfg(any())]
mod tests {
    use super::super::{DemoBackend, DemoOptions, Scenario};
    use crate::{
        api::{Backend as _, Kind, Snapshot},
        mark::{Mark, mark},
        trouble,
    };

    fn snap(scenario: Scenario) -> Snapshot {
        let d = DemoBackend::without_clock(DemoOptions {
            scenario,
            ..DemoOptions::default()
        });
        // A second on: the made-up engine moves and nothing of the moment is lost.
        d.tick();
        futures::FutureExt::now_or_never(d.snapshot())
            .expect("the demo answers at once")
            .unwrap()
    }

    #[test]
    fn unwell_is_the_moment_of_the_pictures() {
        let s = snap(Scenario::Unwell);
        let moved = trouble::port_moved(&s, Kind::Air).expect("the port moved");
        assert_eq!((moved.wanted, moved.now), (51413, 50122));
        let bad = trouble::bad_trackers(&s, Kind::Air);
        assert_eq!((bad.len(), bad[0].hashes.len()), (1, 4), "{bad:?}");
        assert_eq!(trouble::trackers_answering(&s, Kind::Air), (5, 6));
        assert_eq!(s.air_reach.incoming, 0);
        let of = |name: &str| {
            let t = s.torrents.iter().find(|t| t.name.starts_with(name)).unwrap();
            mark(t)
        };
        assert!(matches!(of("OpenStreetMap"), Some(Mark::Few { seeders: Some(1), .. })));
        assert!(matches!(of("Kdenlive"), Some(Mark::Stands { alone: true, secs: 7200, .. })));
        assert!(matches!(of("Internet Archive"), Some(Mark::WontFinish { .. })));
        assert!(matches!(of("Photo archive"), Some(Mark::Silent { secs: Some(10800) })));
        assert_eq!(s.torrents.iter().filter(|t| mark(t).is_some()).count(), 4);
        // The other scenarios stay as they were: no marks, nothing lost.
        let s = snap(Scenario::Normal);
        assert!(s.torrents.iter().all(|t| mark(t).is_none()));
        assert_eq!(trouble::port_moved(&s, Kind::Air), None);
    }
}
