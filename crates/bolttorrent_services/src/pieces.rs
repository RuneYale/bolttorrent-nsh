//! How a download fetches and stores its data (qBittorrent parity, Intake only): piece order,
//! renamed files and folders, and the disk options. Straight through to the engine.

use std::path::PathBuf;

use anyhow::Result;

use crate::Services;

impl Services {
    pub async fn set_sequential(&self, hash: &str, on: bool) -> Result<()> {
        self.state.engine.set_sequential(hash, on).await
    }

    pub async fn set_first_last_pieces(&self, hash: &str, on: bool) -> Result<()> {
        self.state.engine.set_first_last_pieces(hash, on).await
    }

    pub async fn rename_path(&self, hash: &str, from: Vec<String>, new_name: String) -> Result<()> {
        self.state.engine.rename_path(hash, from, new_name).await
    }

    pub async fn set_disk_options(
        &self,
        preallocate: bool,
        incomplete_folder: Option<String>,
        incomplete_ext: bool,
    ) -> Result<()> {
        let folder = incomplete_folder
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty())
            .map(PathBuf::from);
        self.state
            .engine
            .set_disk_options(preallocate, folder, incomplete_ext)
            .await
    }
}
