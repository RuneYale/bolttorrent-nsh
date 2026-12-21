//! The demo engine's session pause and Behaviour options: the made-up torrents stop and come
//! back the engine's way (only what the pause stopped starts again).

use super::{Call, DemoBackend, State};
use crate::api::{EngineBehaviour, Kind, PauseReason, StateName};

impl State {
    fn pause_session(&mut self, kind: Option<Kind>, paused: bool) -> usize {
        // the pause is a state of its own, as in the engine: pausing with nothing running
        // still pauses the session
        for k in [Kind::Air, Kind::Intake] {
            if kind.is_none_or(|x| x == k) {
                self.paused_sessions.retain(|p| *p != k);
                if paused {
                    self.paused_sessions.push(k);
                }
            }
        }
        let mut n = 0;
        for x in self
            .torrents
            .iter_mut()
            .filter(|x| kind.is_none_or(|k| x.t.kind == k))
        {
            let t = &mut x.t;
            if paused && matches!(t.pause_reason, None | Some(PauseReason::Queue)) {
                if t.state == StateName::Error {
                    continue;
                }
                t.pause_reason = Some(PauseReason::Session);
                t.state = StateName::Paused;
                n += 1;
            } else if !paused && t.pause_reason == Some(PauseReason::Session) {
                if t.kind == Kind::Intake && !t.finished {
                    t.pause_reason = Some(PauseReason::Queue);
                    t.state = StateName::Queued;
                } else {
                    t.pause_reason = None;
                    t.state = StateName::Seeding;
                }
                n += 1;
            }
        }
        n
    }

    fn session_paused(&self, kind: Option<Kind>) -> bool {
        self.paused_sessions
            .iter()
            .any(|k| kind.is_none_or(|x| x == *k))
            || self.torrents.iter().any(|x| {
                kind.is_none_or(|k| x.t.kind == k) && x.t.pause_reason == Some(PauseReason::Session)
            })
    }
}

impl DemoBackend {
    pub(super) fn demo_session_paused(&self, kind: Option<Kind>) -> bool {
        self.state.lock().session_paused(kind)
    }

    pub(super) fn demo_pause_session(&self, kind: Option<Kind>, paused: bool) -> Call<usize> {
        self.now(|s| {
            let n = s.pause_session(kind, paused);
            s.emit();
            Ok(n)
        })
    }

    pub(super) fn demo_engine_behaviour(&self, b: EngineBehaviour) -> Call<()> {
        self.now(|s| {
            s.settings.behaviour = b.validated()?;
            s.emit();
            Ok(())
        })
    }
}
