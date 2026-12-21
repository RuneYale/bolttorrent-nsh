//! Intake's network extras (qBittorrent 5.3), passed through to the engine.

use bolttorrent_core::{NetExtras, NetExtrasView};

use crate::Services;

impl Services {
    /// Trackers added to new downloads, anonymous mode, the embedded tracker, tracker
    /// behaviour, and what NAT-PMP and the embedded tracker are doing now.
    pub fn net_extras(&self) -> NetExtrasView {
        self.state.engine.net_extras()
    }

    pub async fn set_net_extras(&self, settings: NetExtras) -> anyhow::Result<()> {
        self.state.engine.set_net_extras(settings).await
    }
}
