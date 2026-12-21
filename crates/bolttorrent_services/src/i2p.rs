//! Intake's I2P (qBittorrent 5.3), passed through to the engine.

use bolttorrent_core::{I2pSettings, I2pView};

use crate::Services;

impl Services {
    /// I2P settings and what the SAM session is doing now.
    pub fn i2p(&self) -> I2pView {
        self.state.engine.i2p()
    }

    pub async fn set_i2p(&self, settings: I2pSettings) -> anyhow::Result<()> {
        self.state.engine.set_i2p(settings).await
    }
}
