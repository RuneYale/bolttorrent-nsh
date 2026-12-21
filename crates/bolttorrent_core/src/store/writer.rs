//! A single ordered writer for both timer snapshots and fallible commands. The writer
//! owns immutable snapshots only; it never takes the engine lock, even on a failed write.
use super::Store;
use anyhow::Context;
use std::sync::mpsc;
use tokio::sync::oneshot;

type Result = anyhow::Result<()>;

struct Write {
    snapshot: Box<Store>,
    reply: Box<dyn FnOnce(Result) + Send>,
}

#[derive(Clone, Debug)]
pub(super) struct Writer(mpsc::SyncSender<Write>);

impl Store {
    pub(crate) fn start_writer(&mut self) -> Result {
        let (tx, rx) = mpsc::sync_channel::<Write>(2);
        std::thread::Builder::new()
            .name("bolttorrent-list".into())
            .spawn(move || {
                for write in rx {
                    let result = write.snapshot.write_direct();
                    // Release large vectors before the next snapshot is submitted.
                    drop(write.snapshot);
                    (write.reply)(result);
                }
            })
            .context("Could not start torrent list writer")?;
        self.writer = Some(Writer(tx));
        Ok(())
    }

    fn submit(&self, reply: impl FnOnce(Result) + Send + 'static) -> Result {
        let Writer(tx) = self
            .writer
            .as_ref()
            .context("List writer was not started")?;
        let mut snapshot = Box::new(self.clone());
        snapshot.writer = None;
        tx.send(Write {
            snapshot,
            reply: Box::new(reply),
        })
        .map_err(|_| anyhow::anyhow!("List writer stopped"))
    }

    /// The caller takes this receipt out of the store lock before awaiting it.
    pub(crate) fn enqueue(&self) -> anyhow::Result<oneshot::Receiver<Result>> {
        let (tx, rx) = oneshot::channel();
        self.submit(move |result| {
            let _ = tx.send(result);
        })?;
        Ok(rx)
    }

    /// Commands that must roll back in memory on failure keep their lock until the
    /// matching commit is acknowledged. They cannot overtake an earlier timer write.
    pub fn save(&self) -> Result {
        if self.writer.is_none() {
            return self.write_direct();
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.submit(move |result| {
            let _ = tx.send(result);
        })?;
        rx.recv()
            .context("List writer stopped before confirming the save")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::Duration};

    #[test]
    fn reader_can_work_while_a_slow_write_waits_and_commands_cannot_overtake_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seeds.json");
        let mut store = Store::load(path.clone()).unwrap();
        store.start_writer().unwrap();
        let (started, ready) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        // Stall the writer deterministically rather than depending on disk speed.
        store
            .submit(move |result| {
                result.unwrap();
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(10)).unwrap();
            })
            .unwrap();
        ready.recv_timeout(Duration::from_secs(10)).unwrap();
        let store = parking_lot::Mutex::new(store);
        let mut first = {
            let mut s = store.lock();
            s.settings.max_active_downloads = 10;
            s.enqueue().unwrap()
        };
        assert!(matches!(
            first.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(store.try_lock().unwrap().settings.max_active_downloads, 10);
        resume.send(()).unwrap();
        let mut s = store.lock();
        s.settings.max_active_downloads = 20;
        s.save().unwrap();
        first.blocking_recv().unwrap().unwrap();
        assert_eq!(
            Store::load(path.clone())
                .unwrap()
                .settings
                .max_active_downloads,
            20
        );
        assert_eq!(
            Store::load(path.with_extension("json.bak"))
                .unwrap()
                .settings
                .max_active_downloads,
            10
        );
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(s.enqueue().unwrap().blocking_recv().unwrap().is_err());
        fs::remove_dir(&path).unwrap();
        s.save().unwrap();
    }
}
