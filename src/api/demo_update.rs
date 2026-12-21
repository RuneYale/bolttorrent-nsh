//! The demo engine's update: a newer version is found, downloaded in a few seconds and
//! «installed» without a restart, so the whole way can be seen (and filmed) offline.

use std::time::Duration;

use futures_timer::Delay;

use super::{Call, DemoBackend, State};
use crate::api::{
    BackendEvent, FoundUpdate, UpdateMode, UpdatePhase, UpdateView,
};

const SIZE: u64 = 61_400_000;

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The version after this one: 2.1.0 → 2.2.0.
fn next_version(now: &str) -> String {
    let mut n = now.split('.').map(|x| x.parse::<u64>().unwrap_or(0));
    let (major, minor) = (n.next().unwrap_or(0), n.next().unwrap_or(0));
    format!("{major}.{}.0", minor + 1)
}

pub(super) fn view(now: u64) -> UpdateView {
    UpdateView {
        installed: true,
        phase: UpdatePhase::Fresh,
        checked_unix: Some(now - 3 * 3600),
        ..UpdateView::default()
    }
}

fn found() -> FoundUpdate {
    let notes = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect();
    FoundUpdate {
        version: next_version(&UpdateView::default().current),
        size: SIZE,
        notes: bolttorrent_services::update::manifest::Notes {
            en: notes(&[
                "Seeding starts a few seconds sooner after the connection comes back",
                "The search remembers which plugins you used last",
                "Fixed: a paused download could keep its place in the queue",
            ]),
            ru: notes(&[
                "Раздача начинается на несколько секунд раньше, когда возвращается связь",
                "Поиск помнит, какими плагинами вы пользовались",
                "Исправлено: загрузка на паузе могла держать место в очереди",
            ]),
        },
    }
}

impl State {
    fn set_update(&mut self, f: impl FnOnce(&mut UpdateView)) {
        f(&mut self.update);
        let _ = self
            .tx
            .try_send(BackendEvent::Update(Box::new(self.update.clone())));
    }
}

impl DemoBackend {
    pub(super) fn demo_update_view(&self) -> UpdateView {
        self.state.lock().update.clone()
    }

    pub(super) fn demo_check_update(&self) -> Call<()> {
        let state = self.state.clone();
        let download = self.demo_download_update();
        Box::pin(async move {
            state.lock().set_update(|v| v.phase = UpdatePhase::Checking);
            Delay::new(Duration::from_millis(900)).await;
            let auto = {
                let mut s = state.lock();
                s.set_update(|v| {
                    v.phase = UpdatePhase::Found;
                    v.found = Some(found());
                    v.checked_unix = Some(unix_now());
                });
                s.app.behaviour.updates == UpdateMode::Auto
            };
            if auto {
                download.await?;
            }
            Ok(())
        })
    }

    pub(super) fn demo_download_update(&self) -> Call<()> {
        let state = self.state.clone();
        Box::pin(async move {
            const STEPS: u64 = 30;
            for i in 0..STEPS {
                {
                    let mut s = state.lock();
                    if i > 0 && s.update.phase == UpdatePhase::Found {
                        return Ok(()); // cancelled
                    }
                    s.set_update(|v| {
                        v.phase = UpdatePhase::Downloading {
                            done: SIZE * i / STEPS,
                            total: SIZE,
                        }
                    });
                }
                Delay::new(Duration::from_millis(100)).await;
            }
            state.lock().set_update(|v| v.phase = UpdatePhase::Ready);
            Ok(())
        })
    }

    pub(super) fn demo_cancel_update(&self) -> Call<()> {
        self.now(|s| {
            s.set_update(|v| v.phase = UpdatePhase::Found);
            Ok(())
        })
    }

    pub(super) fn demo_install_update(&self) -> Call<()> {
        let state = self.state.clone();
        Box::pin(async move {
            state.lock().set_update(|v| v.phase = UpdatePhase::Installing);
            Delay::new(Duration::from_millis(1600)).await;
            state.lock().set_update(|v| {
                let f = v.found.take().unwrap_or_else(found);
                v.updated_from = Some(std::mem::replace(&mut v.current, f.version));
                v.news = Some(f.notes);
                v.phase = UpdatePhase::Fresh;
                v.checked_unix = Some(unix_now());
            });
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_version_is_a_minor_one() {
        assert_eq!(next_version("2.1.0"), "2.2.0");
        assert_eq!(next_version("2.9.7"), "2.10.0");
    }
}
