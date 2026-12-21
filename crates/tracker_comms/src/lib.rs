mod net;
mod tracker_comms;
mod tracker_comms_http;
mod tracker_comms_udp;

pub use net::{HttpResponse, LimitedTrackerNet, SystemTrackerNet, TrackerNet};
pub use tracker_comms::*;
pub use tracker_comms_udp::UdpTrackerClient;

use std::sync::atomic::{AtomicU32, Ordering};

/// Announces sent and not answered yet, across every session of the process.
static ANNOUNCES_IN_FLIGHT: AtomicU32 = AtomicU32::new(0);

/// How many tracker announces wait for their answer now (the statistics' queued announces).
pub fn announces_in_flight() -> u32 {
    ANNOUNCES_IN_FLIGHT.load(Ordering::Relaxed)
}

/// Counts one announce while it lives.
pub(crate) struct AnnounceInFlight;

impl AnnounceInFlight {
    pub(crate) fn start() -> Self {
        ANNOUNCES_IN_FLIGHT.fetch_add(1, Ordering::Relaxed);
        AnnounceInFlight
    }
}

impl Drop for AnnounceInFlight {
    fn drop(&mut self) {
        ANNOUNCES_IN_FLIGHT.fetch_sub(1, Ordering::Relaxed);
    }
}
