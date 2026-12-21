//! `--scenario troubles`: the moment of round 14's pictures. Air's port was busy, so it listens on
//! another and nobody connects; one tracker of four torrents is gone and another of two keeps
//! silent; a torrent's files do not match (as in Normal); a download stands on a full disk.

use crate::api::types::{EngineEvent, EventKind, Link, StateName};

use super::State;

/// The tracker that is gone, and since when.
const DEAD: &str = "bt3.example.org";
const DEAD_SECS: u64 = 4 * 3600 + 18 * 60;
const SILENT: &str = "bt2.example.org";
const SILENT_SECS: u64 = 35 * 60;
/// librqbit, a write that found no room.
const DISK_FULL: &str =
    "error writing to \"lesson-02.mkv\": There is not enough space on the disk. (os error 112)";

pub(super) fn set(st: &mut State) {
    if let Link::Up { listen_port, .. } = &mut st.link {
        *listen_port = Some(50122);
    }
    st.settings.air_port = Some(50122);
    st.settings.air_port_lost = Some(51413);
    let mut silent = 0;
    for t in &mut st.torrents {
        for x in &mut t.t.trackers {
            if x.host == "retracker.local" {
                x.host = DEAD.into();
                x.error = Some(format!(
                    "error looking up hostname {DEAD}: No such host is known. (os error 11001)"
                ));
                x.last_ok_secs = Some(DEAD_SECS);
            } else if x.host == SILENT && silent < 2 {
                silent += 1;
                x.error = Some("tracker timed out after 20 s".into());
                x.last_ok_secs = Some(SILENT_SECS);
                x.warning = None;
                x.seeders = None;
                x.leechers = None;
            }
        }
        if t.t.name.starts_with("Kdenlive") {
            t.t.state = StateName::Error;
            t.t.error = Some(DISK_FULL.into());
            t.t.down_bps = 0;
            t.t.peers_connected = 0;
            t.t.peers.clear();
            st.log.push(EngineEvent {
                at_unix: st.now - 660,
                kind: EventKind::TorrentError,
                info_hash: Some(t.t.info_hash.clone()),
                name: Some(t.t.name.clone()),
                text: DISK_FULL.into(),
                scope: Some(t.t.kind),
            });
        }
    }
}
