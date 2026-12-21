/*
 * [INPUT]: depends on AppState, ActiveTab, ActiveDialog from crate::state; depends on Palette, Look, ThemeMode, size from crate::theme; depends on Snapshot, Torrent, StateName, Kind from crate::api
 * [OUTPUT]: exports classic_view(state, details_pane) and look_picker_dialog(state), plus internal ClassicState and filter/sort types
 * [POS]: root coordinator of the qBittorrent-style Classic desktop view; composes menu_bar, toolbar, sidebar, table, docked details_pane, and look_picker
 * [PROTOCOL]: Update this header on change, then check GEMINI.md
 */

pub mod look_picker;
pub mod menu_bar;
pub mod sidebar;
pub mod table;
pub mod toolbar;

use std::cmp::Ordering;

use nsh_core::prelude::*;

use crate::{
    api::{Kind, StateName, Torrent},
    present,
    state::AppState,
    theme::{self, Palette, ThemeMode, size},
};

pub use look_picker::look_picker_dialog;

/// Which top-level Classic menu dropdown is currently open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuId {
    File,
    Edit,
    View,
    Tools,
    Help,
}

/// Granular qBittorrent-style status filter in the Classic sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum ClassicStatusFilter {
    #[default]
    All,
    Downloading,
    Seeding,
    Completed,
    Active,
    Paused,
    Waiting,
    Error,
}

impl ClassicStatusFilter {
    pub fn matches(self, t: &Torrent) -> bool {
        match self {
            ClassicStatusFilter::All => true,
            ClassicStatusFilter::Downloading => t.state == StateName::Downloading,
            ClassicStatusFilter::Seeding => t.state == StateName::Seeding,
            ClassicStatusFilter::Completed => t.finished || t.state == StateName::Done,
            ClassicStatusFilter::Active => t.down_bps > 0 || t.up_bps > 0,
            ClassicStatusFilter::Paused => t.state == StateName::Paused,
            ClassicStatusFilter::Waiting => matches!(
                t.state,
                StateName::Queued
                    | StateName::Checking
                    | StateName::Moving
                    | StateName::WaitingAdapter
                    | StateName::WaitingNetwork
            ),
            ClassicStatusFilter::Error => t.state == StateName::Error,
        }
    }
}

/// Tag filter in the Classic sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TagFilter {
    Untagged,
    Named(String),
}

/// Tracker filter in the Classic sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TrackerFilter {
    Trackerless,
    Error,
    Warning,
    Host(String),
}

/// Sortable column in the Classic torrent table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum ClassicSortCol {
    #[default]
    Name,
    Size,
    Progress,
    Status,
    Seeds,
    Peers,
    DownSpeed,
    UpSpeed,
    Eta,
    Ratio,
    Category,
}

/// Local reactive UI state for the Classic desktop view.
#[derive(Clone)]
pub(crate) struct ClassicState {
    pub sidebar_open: Signal<bool>,
    pub toolbar_labels: Signal<bool>,
    pub open_menu: Signal<Option<MenuId>>,
    pub status_filter: Signal<ClassicStatusFilter>,
    pub network_filter: Signal<Option<Kind>>,
    pub tag_filter: Signal<Option<TagFilter>>,
    pub tracker_filter: Signal<Option<TrackerFilter>>,
    pub sort_col: Signal<ClassicSortCol>,
    pub sort_asc: Signal<bool>,
}

impl ClassicState {
    pub fn new() -> Self {
        Self {
            sidebar_open: signal(true),
            toolbar_labels: signal(false),
            open_menu: signal(None),
            status_filter: signal(ClassicStatusFilter::All),
            network_filter: signal(None),
            tag_filter: signal(None),
            tracker_filter: signal(None),
            sort_col: signal(ClassicSortCol::Name),
            sort_asc: signal(true),
        }
    }

    pub fn toggle_sort(&self, col: ClassicSortCol) {
        if self.sort_col.get_untracked() == col {
            self.sort_asc.update(|a| *a = !*a);
        } else {
            self.sort_col.set(col);
            let default_asc = matches!(
                col,
                ClassicSortCol::Name | ClassicSortCol::Status | ClassicSortCol::Category
            );
            self.sort_asc.set(default_asc);
        }
    }

    pub fn clear_filters(&self, state: &AppState) {
        self.status_filter.set(ClassicStatusFilter::All);
        self.network_filter.set(None);
        self.tag_filter.set(None);
        self.tracker_filter.set(None);
        state.category_filter.set(None);
        state.search_query.set(String::new());
    }

    pub fn has_active_filter(&self, state: &AppState) -> bool {
        self.status_filter.get() != ClassicStatusFilter::All
            || self.network_filter.get().is_some()
            || self.tag_filter.get().is_some()
            || self.tracker_filter.get().is_some()
            || state.category_filter.get().is_some()
            || !state.search_query.with(|q| q.trim().is_empty())
    }
}

/// Resolves dark mode from `ThemeMode` and system preference.
pub(crate) fn is_dark(mode: ThemeMode) -> bool {
    match mode {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => dark(),
    }
}

/// Resolves the active `Palette` for Classic views.
pub(crate) fn classic_palette(state: &AppState) -> Palette {
    let look = state.look.get();
    let d = is_dark(state.theme_mode.get());
    let preset = state.preset.get();
    let t = theme::tokens(look, d, preset.as_deref());
    Palette::of(&t, d, Kind::Intake, false, look, None)
}

/// Returns the currently selected hashes (falls back to `selected_hash` if `selected_hashes` is empty).
pub(crate) fn active_hashes(state: &AppState) -> Vec<String> {
    let list = state.selected_hashes.get_untracked();
    if !list.is_empty() {
        return list;
    }
    state
        .selected_hash
        .get_untracked()
        .into_iter()
        .collect()
}

/// Filters and sorts snapshot torrents according to Classic sidebar filters, search query, and sort column.
pub(crate) fn visible_torrents(state: &AppState, classic: &ClassicState) -> Vec<Torrent> {
    let Some(snap) = state.snapshot.get() else {
        return Vec::new();
    };
    let status = classic.status_filter.get();
    let net = classic.network_filter.get();
    let cat = state.category_filter.get();
    let tag = classic.tag_filter.get();
    let tracker = classic.tracker_filter.get();
    let query = state.search_query.get().trim().to_ascii_lowercase();
    let sort_col = classic.sort_col.get();
    let sort_asc = classic.sort_asc.get();

    let mut out: Vec<Torrent> = snap
        .torrents
        .iter()
        .filter(|t| {
            if !status.matches(t) {
                return false;
            }
            if let Some(k) = net
                && t.kind != k
            {
                return false;
            }
            if let Some(ref c) = cat {
                if c.is_empty() {
                    if t.category.as_deref().is_some_and(|s| !s.is_empty()) {
                        return false;
                    }
                } else if t.category.as_deref() != Some(c.as_str()) {
                    return false;
                }
            }
            if let Some(ref tf) = tag {
                match tf {
                    TagFilter::Untagged => {
                        if !t.tags.is_empty() {
                            return false;
                        }
                    }
                    TagFilter::Named(name) => {
                        if !t.tags.iter().any(|x| x == name) {
                            return false;
                        }
                    }
                }
            }
            if let Some(ref trf) = tracker {
                match trf {
                    TrackerFilter::Trackerless => {
                        if !t.trackers.is_empty() {
                            return false;
                        }
                    }
                    TrackerFilter::Error => {
                        if !t.trackers.iter().any(|x| x.error.is_some()) {
                            return false;
                        }
                    }
                    TrackerFilter::Warning => {
                        if !t.trackers.iter().any(|x| x.warning.is_some()) {
                            return false;
                        }
                    }
                    TrackerFilter::Host(host) => {
                        if !t.trackers.iter().any(|x| &x.host == host) {
                            return false;
                        }
                    }
                }
            }
            if !query.is_empty() {
                let in_name = t.name.to_ascii_lowercase().contains(&query);
                let in_hash = t.info_hash.to_ascii_lowercase().starts_with(&query);
                let in_cat = t
                    .category
                    .as_deref()
                    .is_some_and(|c| c.to_ascii_lowercase().contains(&query));
                let in_tag = t
                    .tags
                    .iter()
                    .any(|x| x.to_ascii_lowercase().contains(&query));
                if !(in_name || in_hash || in_cat || in_tag) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();

    out.sort_by(|a, b| {
        let ord = match sort_col {
            ClassicSortCol::Name => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
            ClassicSortCol::Size => a.selected_bytes.cmp(&b.selected_bytes),
            ClassicSortCol::Progress => present::progress(a)
                .partial_cmp(&present::progress(b))
                .unwrap_or(Ordering::Equal),
            ClassicSortCol::Status => state_rank(a.state).cmp(&state_rank(b.state)),
            ClassicSortCol::Seeds => a.seeders.unwrap_or(0).cmp(&b.seeders.unwrap_or(0)),
            ClassicSortCol::Peers => a.peers_connected.cmp(&b.peers_connected),
            ClassicSortCol::DownSpeed => a.down_bps.cmp(&b.down_bps),
            ClassicSortCol::UpSpeed => a.up_bps.cmp(&b.up_bps),
            ClassicSortCol::Eta => a
                .eta_secs
                .unwrap_or(u64::MAX)
                .cmp(&b.eta_secs.unwrap_or(u64::MAX)),
            ClassicSortCol::Ratio => present::copies(a)
                .partial_cmp(&present::copies(b))
                .unwrap_or(Ordering::Equal),
            ClassicSortCol::Category => a
                .category
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase()
                .cmp(&b.category.as_deref().unwrap_or("").to_ascii_lowercase()),
        };
        let ord = if sort_asc { ord } else { ord.reverse() };
        ord.then_with(|| a.info_hash.cmp(&b.info_hash))
    });

    out
}

fn state_rank(s: StateName) -> u8 {
    match s {
        StateName::Downloading => 0,
        StateName::Checking => 1,
        StateName::Moving => 2,
        StateName::Seeding => 3,
        StateName::Queued => 4,
        StateName::WaitingAdapter => 5,
        StateName::WaitingNetwork => 6,
        StateName::Paused => 7,
        StateName::Done => 8,
        StateName::Error => 9,
    }
}

/// Root Classic look (qBittorrent-style desktop UI):
/// Top menu bar + icon toolbar + collapsible filter sidebar + dense sortable table + optional docked bottom details pane.
pub fn classic_view(
    state: AppState,
    details_pane: Option<nsh_core::prelude::AnyElement>,
) -> impl IntoElement {
    let classic = ClassicState::new();
    let st_bg = state.clone();
    let st_fg = state.clone();
    let st_side = state.clone();
    let cl_side = classic.clone();
    let st_pane_h = state.clone();
    let st_pane_border = state.clone();
    let st_pane_bg = state.clone();

    view()
        .relative()
        .flex_1()
        .flex_col()
        .min_h(px(0.0))
        .bg(move || classic_palette(&st_bg).bg)
        .text_color(move || classic_palette(&st_fg).text)
        .child(menu_bar::menu_bar(state.clone(), classic.clone()))
        .child(toolbar::toolbar(state.clone(), classic.clone()))
        .child(
            view()
                .flex_1()
                .flex_row()
                .min_h(px(0.0))
                .overflow_hidden()
                .child(when(
                    move || cl_side.sidebar_open.get(),
                    move || sidebar::sidebar(st_side.clone(), cl_side.clone()),
                ))
                .child(
                    view()
                        .flex_1()
                        .flex_col()
                        .min_w(px(0.0))
                        .min_h(px(0.0))
                        .overflow_hidden()
                        .child(table::torrent_table(state.clone(), classic.clone()))
                        .children(details_pane.map(move |pane| {
                            view()
                                .flex_shrink_0()
                                .flex_col()
                                .overflow_hidden()
                                .h(move || {
                                    if st_pane_h.details_open.get() {
                                        px(size::CLASSIC_PANE_H)
                                    } else {
                                        px(0.0)
                                    }
                                })
                                .bg(move || classic_palette(&st_pane_bg).bg_2)
                                .border_t_1()
                                .border_color(move || classic_palette(&st_pane_border).line_2)
                                .child(pane)
                        })),
                ),
        )
        .child(menu_bar::menu_dropdown_overlay(
            state.clone(),
            classic.clone(),
        ))
}
