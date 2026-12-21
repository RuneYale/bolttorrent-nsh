//! The engine side of I2P (`crate::i2p`): Intake's I2P settings and what its SAM session is
//! doing. Intake's session gets them in `intake_options`; Air never does.

use super::*;
use crate::i2p::{I2pSettings, I2pState, I2pView};

impl Engine {
    /// Intake's I2P settings and the SAM session's state.
    pub fn i2p(&self) -> I2pView {
        let sh = &self.shared;
        let settings = sh.store.lock().settings.i2p.clone();
        let state = match sh.session(Kind::Intake).and_then(|s| s.i2p_status()) {
            Some(st) => I2pState {
                active: true,
                connected: st.connected,
                b32: st.b32,
                version: st.version,
                error: st.error,
            },
            None => I2pState::default(),
        };
        I2pView { settings, state }
    }

    /// Saves the I2P settings; Intake's session is built again with them (downloads go on
    /// from where they were).
    pub fn set_i2p(
        &self,
        settings: I2pSettings,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.set_i2p(settings).await })
    }
}

impl Shared {
    async fn set_i2p(self: &Arc<Self>, mut next: I2pSettings) -> anyhow::Result<()> {
        next.sam_host = next.sam_host.trim().to_owned();
        next.validate()?;
        let _options = self.options_lock.lock().await;
        let _guard = self.op_lock.lock().await;
        ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
        let before = {
            let mut store = self.store.lock();
            let before = store.settings.i2p.clone();
            if before == next {
                return Ok(());
            }
            store.settings.i2p = next.clone();
            if let Err(e) = store.save() {
                store.settings.i2p = before;
                return Err(e);
            }
            before
        };
        // While I2P stays off, nothing of it is in the session.
        if before.enabled || next.enabled {
            self.restart_session(Kind::Intake, "Changing the I2P settings")
                .await;
        }
        self.publish();
        Ok(())
    }
}
