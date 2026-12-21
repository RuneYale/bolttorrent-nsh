//! The torrent engine of bolttorrent.
//!
//! * `engine` runs Air through the configured adapter and Intake through its own adapter or system routing.
//! * `preflight` checks a .torrent against a folder without hashing.
//! * `store` remembers what is being seeded.

pub mod adapter;
pub mod adding;
pub mod behaviour;
pub mod config;
pub mod disk;
pub mod engine;
pub mod i2p;
pub mod miles;
pub mod netx;
pub mod peer_facts;
pub mod preflight;
pub mod qb_import;
pub mod share;
pub mod speed_rules;
pub mod status;
pub mod store;
mod telemetry;
pub mod tracker_server;
pub mod trend;
pub mod web_seeds;

pub use adapter::{AdapterInfo, AdapterProbe, AdapterRow, SystemProbe};
pub use adding::{
    AddOptions, AddingSettings, Carried, ContentLayout, RemoveMode, StopCondition, TmmChange,
    TorrentFileAfter, WatchFolder,
};
pub use config::{Config, DnsServer, EXAMPLE_DIR};
/// BEP 52: the format of a torrent being created (v1, v2, hybrid).
pub use librqbit::TorrentFormat;
pub use engine::{
    AddRequest, Batch, CreateRequest, Created, Engine, EngineOptions, FileStream, Preview,
    PreviewFile, Source, TorrentMeta, validate_proxy,
};
pub use i2p::{I2pSettings, I2pState, I2pView};
pub use miles::copy_milestones;
pub use netx::{BanRule, NetExtras, NetExtrasStatus, NetExtrasView};
pub use preflight::{Analysis, analyze};
pub use share::{LimitChoice, SeedLimits, ShareAction, ShareSettings, ShareTry};
pub use speed_rules::{AltSpeed, PeerRules};
pub use status::{
    AirReach, ConnStat, DhtStats, Event, EventKind, FileRow, History, IntakeLink, Link, PeerDetail,
    PeerRow, RemovedTracker, Sample, SeedState, SessionStats, Snapshot, TorrentInfo, TorrentRow,
    TrackerListRow, TrackerRow, WindowShare, host_of,
};
pub use store::{
    AirHour, Category, DailyArchive, DayHours, DayPeak, DayTotals, EncryptionMode, EngineSettings,
    FilePriority, Kind, PauseReason, SpeedMode, TrackerEntry, UpDown,
};
pub use trend::{ChartSpan, UploadDays};
