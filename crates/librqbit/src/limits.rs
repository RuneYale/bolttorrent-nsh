use arc_swap::ArcSwapOption;
use governor::DefaultDirectRateLimiter as RateLimiter;
use governor::Quota;
use serde::Deserialize;
use serde::Serialize;
use std::num::NonZeroU32;
use std::sync::Arc;

#[derive(Default, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct LimitsConfig {
    pub upload_bps: Option<NonZeroU32>,
    pub download_bps: Option<NonZeroU32>,
}

/// A token bucket and its size (one second of the limit).
struct Bucket {
    rl: RateLimiter,
    burst: NonZeroU32,
}

struct Limit {
    limiter: ArcSwapOption<Bucket>,
    current_bps: std::sync::atomic::AtomicU32,
}

impl Limit {
    fn new_inner(bps: Option<NonZeroU32>) -> Option<Arc<Bucket>> {
        let bps = bps?;
        Some(Arc::new(Bucket {
            rl: RateLimiter::direct(Quota::per_second(bps)),
            burst: bps,
        }))
    }

    fn new(bps: Option<NonZeroU32>) -> Self {
        use std::sync::atomic::AtomicU32;
        Self {
            limiter: ArcSwapOption::new(Self::new_inner(bps)),
            current_bps: AtomicU32::new(bps.map(|v| v.get()).unwrap_or(0)),
        }
    }

    async fn acquire(&self, size: NonZeroU32) -> crate::Result<()> {
        let lim = self.limiter.load().clone();
        if let Some(b) = lim.as_ref() {
            // BoltTorrent: a limit below one request (a 16 KiB block at 8 KiB/s) used to fail
            // the request outright ("insufficient capacity"), which ended the torrent's
            // upload or download task; the bucket holds one second, so a bigger request is
            // taken in parts of at most that.
            let mut left = size.get();
            while let Some(part) = NonZeroU32::new(left.min(b.burst.get())) {
                b.rl.until_n_ready(part).await?;
                left -= part.get();
            }
        }
        Ok(())
    }

    fn set(&self, limit: Option<NonZeroU32>) {
        use std::sync::atomic::Ordering;
        let new = Self::new_inner(limit);
        self.limiter.swap(new);
        self.current_bps
            .store(limit.map(|v| v.get()).unwrap_or(0), Ordering::Relaxed);
    }

    fn get(&self) -> Option<NonZeroU32> {
        use std::sync::atomic::Ordering;
        NonZeroU32::new(self.current_bps.load(Ordering::Relaxed))
    }
}

pub struct Limits {
    down: Limit,
    up: Arc<Limit>,
}

impl Limits {
    pub fn new(config: LimitsConfig) -> Self {
        Self {
            down: Limit::new(config.download_bps),
            up: Arc::new(Limit::new(config.upload_bps)),
        }
    }

    /// Use the same upload bucket with an independent download limit.
    pub fn share_upload(&self, download_bps: Option<NonZeroU32>) -> Self {
        Self {
            down: Limit::new(download_bps),
            up: self.up.clone(),
        }
    }

    pub async fn prepare_for_upload(&self, len: NonZeroU32) -> crate::Result<()> {
        self.up.acquire(len).await
    }

    pub async fn prepare_for_download(&self, len: NonZeroU32) -> crate::Result<()> {
        self.down.acquire(len).await
    }

    pub fn set_upload_bps(&self, bps: Option<NonZeroU32>) {
        self.up.set(bps);
    }

    pub fn set_download_bps(&self, bps: Option<NonZeroU32>) {
        self.down.set(bps);
    }

    pub fn get_upload_bps(&self) -> Option<NonZeroU32> {
        self.up.get()
    }

    pub fn get_download_bps(&self) -> Option<NonZeroU32> {
        self.down.get()
    }

    pub fn get_config(&self) -> LimitsConfig {
        LimitsConfig {
            upload_bps: self.get_upload_bps(),
            download_bps: self.get_download_bps(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request bigger than a second of the limit waits for it instead of failing.
    #[tokio::test]
    async fn a_request_above_the_limit_is_taken_in_parts() {
        let limits = Limits::new(LimitsConfig {
            upload_bps: NonZeroU32::new(1024),
            download_bps: NonZeroU32::new(1024),
        });
        let t0 = std::time::Instant::now();
        limits
            .prepare_for_upload(NonZeroU32::new(2048).unwrap())
            .await
            .unwrap();
        limits
            .prepare_for_download(NonZeroU32::new(3072).unwrap())
            .await
            .unwrap_or_else(|e| panic!("{e:#}"));
        // the first second is in the bucket already; the rest comes at the limit
        assert!(t0.elapsed() >= std::time::Duration::from_millis(900));
    }
}
