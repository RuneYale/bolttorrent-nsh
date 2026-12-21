use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use bitvec::{boxed::BitBox, order::Msb0, slice::BitSlice, vec::BitVec};
use tokio::sync::Notify;
use tracing::debug_span;

use crate::{spawn_utils::BlockingSpawner, storage::filesystem::OurFileExt};

/// Brings the data written so far from the system's cache to the disk itself
/// (`TorrentStorage::data_flusher`). It waits for the disk.
pub type DataFlusher = Arc<dyn Fn() -> anyhow::Result<()> + Send + Sync>;

pub trait BitV: Send + Sync {
    /// Runs `flusher` before this bitfield is saved, each time. Without it a power cut could
    /// leave a saved bitfield that vouches for pieces which never reached the disk. While
    /// `flusher` fails, the last bitfield saved stays.
    fn flush_data_first(&mut self, _flusher: DataFlusher) {}
    fn as_slice(&self) -> &BitSlice<u8, Msb0>;
    fn as_slice_mut(&mut self) -> &mut BitSlice<u8, Msb0>;
    fn into_dyn(self) -> Box<dyn BitV>;
    fn as_bytes(&self) -> &[u8];
    /// Saves the bitfield, in the background. `flush_async`: on a slow disk it may wait a
    /// little and go together with the next one.
    fn flush(&mut self, flush_async: bool) -> anyhow::Result<()>;
}

pub type BoxBitV = Box<dyn BitV>;

/// The bitfields on their way to the disk, for `BitVFactory::finish_flushing`.
#[derive(Default)]
pub(crate) struct PendingFlushes {
    count: AtomicUsize,
    done: Notify,
    closing: AtomicBool,
    closing_now: Notify,
}

impl PendingFlushes {
    fn start(self: &Arc<Self>) -> PendingFlush {
        self.count.fetch_add(1, Ordering::SeqCst);
        PendingFlush(self.clone())
    }

    /// Nothing waits for a better moment any more; returns when all are on the disk.
    pub(crate) async fn finish(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.closing_now.notify_waiters();
        Self::until(&self.done, || self.count.load(Ordering::SeqCst) == 0).await;
    }

    async fn closing(&self) {
        Self::until(&self.closing_now, || self.closing.load(Ordering::SeqCst)).await;
    }

    async fn until(changed: &Notify, met: impl Fn() -> bool) {
        loop {
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if met() {
                return;
            }
            notified.await;
        }
    }
}

struct PendingFlush(Arc<PendingFlushes>);

impl Drop for PendingFlush {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.done.notify_waiters();
        }
    }
}

struct DiskFlushRequest {
    snapshot: BitBox<u8, Msb0>,
    data: Option<DataFlusher>,
    can_wait: bool,
    _pending: PendingFlush,
}

/// While Windows flushes a file nobody writes to it. A flush that took some time is followed by
/// this many times as long without one, so that a download to a slow disk stands still for a
/// quarter of the time at most.
const REST_AFTER_FLUSH: u32 = 3;
const LONGEST_REST: Duration = Duration::from_secs(10);

pub struct DiskBackedBitV {
    bv: BitBox<u8, Msb0>,
    flush_tx: tokio::sync::mpsc::UnboundedSender<DiskFlushRequest>,
    data: Option<DataFlusher>,
    pending: Arc<PendingFlushes>,
    /// Changed since the last flush.
    changed: bool,
}

impl Drop for DiskBackedBitV {
    fn drop(&mut self) {
        if self.changed && self.flush_tx.send(self.request(false)).is_err() {
            tracing::warn!("error flushing bitv on drop: flusher task is dead")
        }
    }
}

// NOTE on mmap. rqbit used it for a while, but it has issues on slow disks.
// We want writes to bitv to be instant in RAM. However when disk is slow, occasionally
// the writes stall which blocks the executor.
// Thus this separate "thread" of flushing was implemented.
impl DiskBackedBitV {
    fn request(&self, can_wait: bool) -> DiskFlushRequest {
        DiskFlushRequest {
            snapshot: self.bv.clone(),
            data: self.data.clone(),
            can_wait,
            _pending: self.pending.start(),
        }
    }

    pub(crate) async fn new(
        filename: PathBuf,
        spawner: BlockingSpawner,
        pending: Arc<PendingFlushes>,
    ) -> anyhow::Result<Self> {
        let buf = tokio::fs::read(&filename)
            .await
            .with_context(|| format!("error reading {filename:?}"))?;
        let bv = BitVec::from_vec(buf).into_boxed_bitslice();

        // blocking file to avoid double-buffering and double-memcpy
        let file = spawner
            .block_in_place_with_semaphore(|| {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(false)
                    .open(&filename)
            })
            .await
            .with_context(|| format!("error opening {filename:?}"))?;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DiskFlushRequest>();
        let flushes = pending.clone();
        librqbit_core::spawn_utils::spawn(
            debug_span!("diskbitv-flusher", ?filename),
            format!("DiskBackedBitV::flusher {filename:?}"),
            async move {
                let mut failing = false;
                let mut rested = tokio::time::Instant::now();
                loop {
                    let Some(mut req) = rx.recv().await else {
                        break;
                    };
                    // The last request has the pieces of all before it.
                    while req.can_wait {
                        tokio::select! {
                            biased;
                            next = rx.recv() => match next {
                                Some(next) => req = next,
                                None => break,
                            },
                            _ = tokio::time::sleep_until(rested) => break,
                            _ = flushes.closing() => break,
                        }
                    }
                    while let Ok(next) = rx.try_recv() {
                        req = next;
                    }

                    if let Some(data) = req.data.take() {
                        let started = tokio::time::Instant::now();
                        // Waits for the disk: not in the way of reads and writes, which share
                        // the spawner's places.
                        let flushed = tokio::task::spawn_blocking(move || data())
                            .await
                            .context("the flusher of the data stopped")
                            .and_then(|r| r);
                        if let Err(e) = flushed {
                            if !std::mem::replace(&mut failing, true) {
                                tracing::warn!(?filename, "the checked pieces are not saved: {e:#}");
                            }
                            continue;
                        }
                        failing = false;
                        let rest = started.elapsed() * REST_AFTER_FLUSH;
                        rested = tokio::time::Instant::now() + rest.min(LONGEST_REST);
                    }

                    if let Err(e) = spawner
                        .block_in_place_with_semaphore(|| {
                            file.pwrite_all(0, req.snapshot.as_raw_slice())
                        })
                        .await
                    {
                        tracing::error!(?filename, "error writing to bitv: {e:#}");
                        if let Err(e) = tokio::fs::remove_file(&filename).await {
                            tracing::error!(?filename, "error removing bitv: {e:#}");
                        }
                        break;
                    }

                    if let Err(e) = spawner
                        .block_in_place_with_semaphore(|| file.sync_all())
                        .await
                    {
                        tracing::error!(?filename, "error fsyncing bitv: {e:#}");
                    }
                }

                Ok::<_, anyhow::Error>(())
            },
        );
        Ok(Self {
            bv,
            flush_tx: tx,
            data: None,
            pending,
            changed: false,
        })
    }
}

#[async_trait::async_trait]
impl BitV for BitBox<u8, Msb0> {
    fn as_slice(&self) -> &BitSlice<u8, Msb0> {
        self.as_bitslice()
    }

    fn as_slice_mut(&mut self) -> &mut BitSlice<u8, Msb0> {
        self.as_mut_bitslice()
    }

    fn as_bytes(&self) -> &[u8] {
        self.as_raw_slice()
    }

    fn flush(&mut self, _flush_async: bool) -> anyhow::Result<()> {
        Ok(())
    }

    fn into_dyn(self) -> Box<dyn BitV> {
        Box::new(self)
    }
}

impl BitV for DiskBackedBitV {
    fn as_slice(&self) -> &BitSlice<u8, Msb0> {
        self.bv.as_bitslice()
    }

    fn as_slice_mut(&mut self) -> &mut BitSlice<u8, Msb0> {
        self.changed = true;
        self.bv.as_mut_bitslice()
    }

    fn as_bytes(&self) -> &[u8] {
        self.bv.as_raw_slice()
    }

    fn flush(&mut self, flush_async: bool) -> anyhow::Result<()> {
        self.flush_tx
            .send(self.request(flush_async))
            .ok()
            .context("flusher task is dead")?;
        self.changed = false;
        Ok(())
    }

    fn flush_data_first(&mut self, flusher: DataFlusher) {
        self.data = Some(flusher);
    }

    fn into_dyn(self) -> Box<dyn BitV> {
        Box::new(self)
    }
}

impl BitV for Box<dyn BitV> {
    fn as_slice(&self) -> &BitSlice<u8, Msb0> {
        (**self).as_slice()
    }

    fn as_slice_mut(&mut self) -> &mut BitSlice<u8, Msb0> {
        (**self).as_slice_mut()
    }

    fn as_bytes(&self) -> &[u8] {
        (**self).as_bytes()
    }

    fn flush(&mut self, flush_async: bool) -> anyhow::Result<()> {
        (**self).flush(flush_async)
    }

    fn flush_data_first(&mut self, flusher: DataFlusher) {
        (**self).flush_data_first(flusher)
    }

    fn into_dyn(self) -> Box<dyn BitV> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The data of the pieces must be on the disk before the bitfield that vouches for them:
    // otherwise a power cut leaves a file with holes that counts as checked.
    #[tokio::test]
    async fn the_data_reaches_the_disk_before_the_bitfield() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.bitv");
        std::fs::write(&file, [0u8; 2]).unwrap();
        let pending = Arc::new(PendingFlushes::default());
        let spawner = BlockingSpawner::new(1);
        let mut bitv = DiskBackedBitV::new(file.clone(), spawner, pending.clone())
            .await
            .unwrap();
        let fails = Arc::new(AtomicBool::new(false));
        // What the saved bitfield held each time the data was flushed.
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        bitv.flush_data_first(Arc::new({
            let (file, fails, seen) = (file.clone(), fails.clone(), seen.clone());
            move || {
                seen.lock().push(std::fs::read(&file).unwrap());
                anyhow::ensure!(!fails.load(Ordering::SeqCst), "the disk is gone");
                Ok(())
            }
        }));

        bitv.as_slice_mut().set(0, true);
        bitv.flush(false).unwrap();
        pending.finish().await;
        assert_eq!(*seen.lock(), [vec![0, 0]]);
        assert_eq!(std::fs::read(&file).unwrap(), [0x80, 0]);

        // While the data cannot be flushed, the last bitfield stays.
        fails.store(true, Ordering::SeqCst);
        bitv.as_slice_mut().set(1, true);
        bitv.flush(false).unwrap();
        pending.finish().await;
        assert_eq!(std::fs::read(&file).unwrap(), [0x80, 0]);

        // The end of the torrent saves what is left, the data first again.
        fails.store(false, Ordering::SeqCst);
        bitv.as_slice_mut().set(2, true);
        drop(bitv);
        pending.finish().await;
        assert_eq!(seen.lock().len(), 3);
        assert_eq!(std::fs::read(&file).unwrap(), [0xE0, 0]);
    }

    // A slow disk is not flushed all the time, and the end of the session does not wait.
    #[tokio::test]
    async fn a_slow_flush_is_followed_by_a_rest() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.bitv");
        std::fs::write(&file, [0u8; 4]).unwrap();
        let pending = Arc::new(PendingFlushes::default());
        let mut bitv = DiskBackedBitV::new(file.clone(), BlockingSpawner::new(1), pending.clone())
            .await
            .unwrap();
        let flushes = Arc::new(AtomicUsize::new(0));
        bitv.flush_data_first(Arc::new({
            let flushes = flushes.clone();
            move || {
                flushes.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_secs(1));
                Ok(())
            }
        }));
        for bit in 0..20 {
            bitv.as_slice_mut().set(bit, true);
            bitv.flush(true).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(flushes.load(Ordering::SeqCst), 1, "one second, then three of rest");
        let started = std::time::Instant::now();
        pending.finish().await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(flushes.load(Ordering::SeqCst), 2);
        assert_eq!(std::fs::read(&file).unwrap(), [0xff, 0xff, 0xf0, 0]);
    }
}
