//! A little room kept next to seeds.json for the day the drive is full. Every command saves the
//! list first, so without it a full drive refused even "remove with files", the one thing that
//! frees it.
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
};

const SMALLEST: u64 = 1 << 20;

fn path_of(list: &Path) -> PathBuf {
    list.with_extension("reserve")
}

fn is_full(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|e| e.downcast_ref::<std::io::Error>())
        .any(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
            )
        })
}

/// Writes the list with `write`. When the drive is full, gives up the reserve and tries once
/// more. `bytes` is about what one write needs.
pub(super) fn with_reserve(
    list: &Path,
    bytes: u64,
    mut write: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let reserve = path_of(list);
    match write() {
        Err(e) if is_full(&e) => {
            if fs::remove_file(&reserve).is_err() {
                return Err(e);
            }
            tracing::warn!("The drive of {} is full: its reserve is used", list.display());
            write()?;
        }
        result => result?,
    }
    // The list and its copy, each written to a new file first.
    let wanted = bytes.saturating_mul(4).max(SMALLEST);
    if fs::metadata(&reserve).map_or(0, |m| m.len()) < wanted {
        let kept = File::create(&reserve)
            .and_then(|f| crate::disk::set_len_with_room(&f, wanted));
        if kept.is_err() {
            let _ = fs::remove_file(&reserve);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_drive_still_saves_the_list_once() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("seeds.json");
        let reserve = path_of(&list);
        let full = || Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into());
        // Nothing is kept yet: the failure is told.
        assert!(with_reserve(&list, 100, full).is_err());
        with_reserve(&list, 100, || Ok(())).unwrap();
        assert_eq!(fs::metadata(&reserve).unwrap().len(), SMALLEST);
        with_reserve(&list, SMALLEST, || Ok(())).unwrap();
        assert_eq!(fs::metadata(&reserve).unwrap().len(), 4 * SMALLEST);

        let mut tries = 0;
        with_reserve(&list, 100, || {
            tries += 1;
            if reserve.exists() { full() } else { Ok(()) }
        })
        .unwrap();
        assert_eq!(tries, 2);
        assert!(reserve.exists(), "kept again once there is room");
        // Any other failure leaves it alone.
        assert!(with_reserve(&list, 100, || anyhow::bail!("no access")).is_err());
        assert!(reserve.exists());
    }
}
