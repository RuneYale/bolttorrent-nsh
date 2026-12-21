//! The program's log for the window: every tracing event goes into a ring of the last lines and
//! out to the page in small batches; the level can be changed while running.

use std::{
    collections::VecDeque,
    fmt::Write as _,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex;
use serde::Serialize;
use tracing::{Event, Level, Subscriber, field::Field};
use tracing_subscriber::{
    EnvFilter, Layer, Registry, layer::Context, layer::SubscriberExt, reload,
    util::SubscriberInitExt,
};

const KEEP: usize = 2000;

#[derive(Serialize, Clone)]
pub struct LogLine {
    pub at_ms: u64,
    pub level: &'static str,
    pub target: String,
    pub text: String,
}

#[derive(Default)]
pub struct LogBuffer {
    lines: Mutex<VecDeque<LogLine>>,
    /// Lines not yet sent to the page.
    fresh: Mutex<Vec<LogLine>>,
    /// Lines dropped from the front so far: the id of the first kept line (Web UI log).
    dropped: std::sync::atomic::AtomicU64,
    /// The log file, when it is on (`log_file`).
    pub file: crate::log_file::Sink,
}

impl LogBuffer {
    pub fn all(&self) -> Vec<LogLine> {
        self.lines.lock().iter().cloned().collect()
    }

    /// Every kept line with its number since the start (qBittorrent's log ids).
    pub fn numbered(&self) -> Vec<(u64, LogLine)> {
        let lines = self.lines.lock();
        let first = self.dropped.load(std::sync::atomic::Ordering::Relaxed);
        lines
            .iter()
            .enumerate()
            .map(|(i, l)| (first + i as u64, l.clone()))
            .collect()
    }

    pub fn take_fresh(&self) -> Vec<LogLine> {
        std::mem::take(&mut *self.fresh.lock())
    }

    fn push(&self, line: LogLine) {
        self.file.write(&line);
        let mut lines = self.lines.lock();
        if lines.len() >= KEEP {
            lines.pop_front();
            self.dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        lines.push_back(line.clone());
        let mut fresh = self.fresh.lock();
        if fresh.len() < KEEP {
            fresh.push(line);
        }
    }
}

struct Text(String);

impl tracing::field::Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        } else {
            let _ = write!(self.0, " {}={value}", field.name());
        }
    }
}

struct Capture(Arc<LogBuffer>);

impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut text = Text(String::new());
        event.record(&mut text);
        let level = match *meta.level() {
            Level::ERROR => "ERROR",
            Level::WARN => "WARN",
            Level::INFO => "INFO",
            Level::DEBUG => "DEBUG",
            Level::TRACE => "TRACE",
        };
        let at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or_default();
        self.0.push(LogLine {
            at_ms,
            level,
            target: meta.target().to_owned(),
            // the same masking the engine uses for tracker keys in URLs
            text: bolttorrent_core::status::sanitize(&text.0),
        });
    }
}

pub struct Logging {
    pub buffer: Arc<LogBuffer>,
    filter: reload::Handle<EnvFilter, Registry>,
}

fn filter_for(level: &str) -> EnvFilter {
    let level = match level {
        "error" | "warn" | "info" | "debug" | "trace" => level,
        _ => "info",
    };
    // our crates at the chosen level; the noisy ones underneath one step quieter
    EnvFilter::new(format!(
        "warn,bolttorrent={level},bolttorrent_core={level},bolttorrent_services={level},bolttorrent_desktop={level},librqbit={level},tracker_comms={level}"
    ))
}

impl Logging {
    /// Installs the global subscriber. Call once, before anything logs.
    pub fn install(level: &str) -> Self {
        let buffer = Arc::new(LogBuffer::default());
        let (filter, handle) = reload::Layer::new(filter_for(level));
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(Capture(buffer.clone()))
            .try_init();
        Self {
            buffer,
            filter: handle,
        }
    }

    pub fn set_level(&self, level: &str) -> anyhow::Result<()> {
        self.filter
            .modify(|f| *f = filter_for(level))
            .map_err(|e| anyhow::anyhow!("{e}"))
    }
}
