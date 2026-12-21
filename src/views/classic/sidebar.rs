/*
 * [INPUT]: depends on AppState from crate::state; depends on Kind, Torrent from crate::api; depends on ClassicState, ClassicStatusFilter, TagFilter, TrackerFilter, classic_palette from super; depends on format from crate::format; depends on tr from crate::i18n; depends on size from crate::theme; depends on icons from crate::icons
 * [OUTPUT]: exports sidebar(state, classic)
 * [POS]: Collapsible qBittorrent-style left filter sidebar (Status, Network, Categories, Tags, Trackers) with live counts and mini speed footer
 * [PROTOCOL]: Update this header on change, then check GEMINI.md
 */

use std::collections::{BTreeMap, BTreeSet};

use nsh_core::prelude::*;

use crate::{
    api::{Kind, Torrent},
    format,
    i18n::tr,
    icons,
    state::AppState,
    theme::{Palette, size},
};

use super::{ClassicState, ClassicStatusFilter, TagFilter, TrackerFilter, classic_palette};

/// Collapsible qBittorrent-style left filter sidebar (`214 px` wide).
pub(crate) fn sidebar(state: AppState, classic: ClassicState) -> impl IntoElement {
    let status_open = signal(true);
    let network_open = signal(true);
    let categories_open = signal(true);
    let tags_open = signal(true);
    let trackers_open = signal(true);

    let st_bg = state.clone();
    let st_border = state.clone();

    view()
        .w(px(size::CLASSIC_SIDE))
        .flex_shrink_0()
        .flex_col()
        .min_h(px(0.0))
        .bg(move || classic_palette(&st_bg).bg_2)
        .border_r_1()
        .border_color(move || classic_palette(&st_border).line)
        .child(
            scroll().flex_1().child(
                view()
                    .flex_col()
                    .p_2()
                    .gap_2()
                    .child(status_section(state.clone(), classic.clone(), status_open))
                    .child(network_section(state.clone(), classic.clone(), network_open))
                    .child(categories_section(
                        state.clone(),
                        classic.clone(),
                        categories_open,
                    ))
                    .child(tags_section(state.clone(), classic.clone(), tags_open))
                    .child(trackers_section(
                        state.clone(),
                        classic.clone(),
                        trackers_open,
                    )),
            ),
        )
        .child(speed_footer(state))
}

fn section_header(
    en: &'static str,
    ru: &'static str,
    open: Signal<bool>,
    state: AppState,
) -> impl IntoElement {
    let st_ico = state.clone();
    let st_lbl = state.clone();
    let st_fg = state.clone();
    let st_hov = state.clone();

    view()
        .h(px(24.0))
        .px_1()
        .rounded(px(4.0))
        .flex_row()
        .items_center()
        .gap_1()
        .hover(move |s| {
            let st = st_hov.clone();
            s.bg(move || classic_palette(&st).raise_2)
        })
        .on_press(move || open.update(|v| *v = !*v))
        .child(dynamic(move || {
            let p = classic_palette(&st_ico);
            let key = if open.get() {
                "chevron-down"
            } else {
                "chevron-right"
            };
            icons::line_icon(key, 12.0, p.text_3)
        }))
        .child(
            text(move || tr(st_lbl.lang.get(), en, ru))
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || classic_palette(&st_fg).text_3),
        )
}

fn filter_row(
    icon_key: &'static str,
    dot_color: impl Fn(&Palette) -> Hsla + Copy + 'static,
    label: impl Fn() -> String + 'static,
    count: impl Fn() -> usize + 'static,
    is_selected: impl Fn() -> bool + Clone + 'static,
    on_press: impl Fn() + 'static,
    state: AppState,
) -> impl IntoElement {
    let st_bg = state.clone();
    let st_border = state.clone();
    let st_hov = state.clone();
    let st_ico = state.clone();
    let st_fg = state.clone();
    let st_cnt = state.clone();

    let sel_bg = is_selected.clone();
    let sel_border = is_selected.clone();
    let sel_hov = is_selected.clone();
    let sel_fg = is_selected;

    view()
        .h(px(26.0))
        .px_2()
        .rounded(px(5.0))
        .flex_row()
        .items_center()
        .gap(px(7.0))
        .bg(move || {
            let p = classic_palette(&st_bg);
            if sel_bg() {
                p.card2
            } else {
                p.bg_2.opacity(0.0)
            }
        })
        .border_1()
        .border_color(move || {
            let p = classic_palette(&st_border);
            if sel_border() {
                p.line_2
            } else {
                p.bg_2.opacity(0.0)
            }
        })
        .hover(move |s| {
            let st = st_hov.clone();
            let sel = sel_hov.clone();
            s.bg(move || {
                let p = classic_palette(&st);
                if sel() { p.card2 } else { p.raise_2 }
            })
        })
        .on_press(on_press)
        .child(dynamic(move || {
            let p = classic_palette(&st_ico);
            icons::line_icon(icon_key, 12.0, dot_color(&p))
        }))
        .child(
            text(label)
                .flex_1()
                .number_of_lines(1)
                .text_size(px(12.0))
                .text_color(move || {
                    let p = classic_palette(&st_fg);
                    if sel_fg() { p.text } else { p.text_2 }
                }),
        )
        .child(
            text(move || format!("{}", count()))
                .tabular_nums()
                .text_size(px(11.0))
                .text_color(move || classic_palette(&st_cnt).text_3),
        )
}

type ColorFn = fn(&Palette) -> Hsla;
type StatusItem = (ClassicStatusFilter, &'static str, &'static str, &'static str, ColorFn);
type NetworkItem = (Option<Kind>, &'static str, &'static str, &'static str, ColorFn);

fn status_section(state: AppState, classic: ClassicState, open: Signal<bool>) -> impl IntoElement {
    let items: [StatusItem; 8] = [
        (
            ClassicStatusFilter::All,
            "layers",
            "All",
            "Все",
            |p| p.text_2,
        ),
        (
            ClassicStatusFilter::Downloading,
            "arrow-down",
            "Downloading",
            "Загружаются",
            |p| p.blue_text,
        ),
        (
            ClassicStatusFilter::Seeding,
            "arrow-up",
            "Seeding",
            "Раздаются",
            |p| p.green,
        ),
        (
            ClassicStatusFilter::Completed,
            "circle-check",
            "Completed",
            "Завершённые",
            |p| p.green,
        ),
        (
            ClassicStatusFilter::Active,
            "arrow-up-down",
            "Active",
            "Активные",
            |p| p.blue_text,
        ),
        (
            ClassicStatusFilter::Paused,
            "circle-pause",
            "Paused",
            "На паузе",
            |p| p.gray,
        ),
        (
            ClassicStatusFilter::Waiting,
            "clock",
            "Waiting",
            "Ожидают",
            |p| p.amber,
        ),
        (
            ClassicStatusFilter::Error,
            "circle-alert",
            "Error",
            "С ошибкой",
            |p| p.red,
        ),
    ];

    let st_hdr = state.clone();
    view()
        .flex_col()
        .gap(px(1.0))
        .child(section_header("Status", "Статус", open, st_hdr))
        .child(when(
            move || open.get(),
            move || {
                let mut col = view().flex_col().gap(px(1.0));
                for (filt, ico, en, ru, color_fn) in items {
                    let st_lbl = state.clone();
                    let st_cnt = state.clone();
                    let cl_sel = classic.clone();
                    let cl_set = classic.clone();
                    col = col.child(filter_row(
                        ico,
                        color_fn,
                        move || tr(st_lbl.lang.get(), en, ru).to_owned(),
                        move || {
                            st_cnt.snapshot.with(|snap| {
                                snap.as_ref().map_or(0, |s| {
                                    s.torrents.iter().filter(|t| filt.matches(t)).count()
                                })
                            })
                        },
                        move || cl_sel.status_filter.get() == filt,
                        move || cl_set.status_filter.set(filt),
                        state.clone(),
                    ));
                }
                col
            },
        ))
}

fn network_section(state: AppState, classic: ClassicState, open: Signal<bool>) -> impl IntoElement {
    let st_hdr = state.clone();
    view()
        .flex_col()
        .gap(px(1.0))
        .child(section_header("Network", "Сеть", open, st_hdr))
        .child(when(
            move || open.get(),
            move || {
                let entries: [NetworkItem; 3] = [
                    (None, "globe", "All", "Все", |p| p.text_2),
                    (Some(Kind::Intake), "download", "Intake", "Загрузки", |p| p.blue_text),
                    (Some(Kind::Air), "radio-tower", "Air", "Эфир", |p| p.green),
                ];
                let mut col = view().flex_col().gap(px(1.0));
                for (kind, ico, en, ru, color_fn) in entries {
                    let st_lbl = state.clone();
                    let st_cnt = state.clone();
                    let cl_sel = classic.clone();
                    let cl_set = classic.clone();
                    col = col.child(filter_row(
                        ico,
                        color_fn,
                        move || tr(st_lbl.lang.get(), en, ru).to_owned(),
                        move || {
                            st_cnt.snapshot.with(|snap| {
                                snap.as_ref().map_or(0, |s| match kind {
                                    None => s.torrents.len(),
                                    Some(k) => s.torrents.iter().filter(|t| t.kind == k).count(),
                                })
                            })
                        },
                        move || cl_sel.network_filter.get() == kind,
                        move || cl_set.network_filter.set(kind),
                        state.clone(),
                    ));
                }
                col
            },
        ))
}

fn categories_section(
    state: AppState,
    _classic: ClassicState,
    open: Signal<bool>,
) -> impl IntoElement {
    let st_hdr = state.clone();
    view()
        .flex_col()
        .gap(px(1.0))
        .child(section_header("Categories", "Категории", open, st_hdr))
        .child(when(
            move || open.get(),
            move || {
                let st_dyn = state.clone();
                dynamic(move || {
                    let snap = st_dyn.snapshot.get();
                    let torrents: &[Torrent] = snap.as_deref().map_or(&[], |s| &s.torrents);

                    let mut names = BTreeSet::new();
                    if let Some(ref s) = snap {
                        for c in &s.settings.categories {
                            if !c.name.is_empty() {
                                names.insert(c.name.clone());
                            }
                        }
                    }
                    for t in torrents {
                        if let Some(ref c) = t.category
                            && !c.is_empty()
                        {
                            names.insert(c.clone());
                        }
                    }

                    let total = torrents.len();
                    let uncat = torrents
                        .iter()
                        .filter(|t| t.category.as_deref().is_none_or(str::is_empty))
                        .count();

                    let mut col = view().flex_col().gap(px(1.0));

                    // All categories
                    {
                        let s_lbl = st_dyn.clone();
                        let s_sel = st_dyn.clone();
                        let s_set = st_dyn.clone();
                        col = col.child(filter_row(
                            "folder",
                            |p| p.text_2,
                            move || tr(s_lbl.lang.get(), "All", "Все").to_owned(),
                            move || total,
                            move || s_sel.category_filter.get().is_none(),
                            move || s_set.category_filter.set(None),
                            st_dyn.clone(),
                        ));
                    }

                    // Uncategorized
                    {
                        let s_lbl = st_dyn.clone();
                        let s_sel = st_dyn.clone();
                        let s_set = st_dyn.clone();
                        col = col.child(filter_row(
                            "folder-open",
                            |p| p.text_3,
                            move || tr(s_lbl.lang.get(), "Uncategorized", "Без категории").to_owned(),
                            move || uncat,
                            move || s_sel.category_filter.get().as_deref() == Some(""),
                            move || s_set.category_filter.set(Some(String::new())),
                            st_dyn.clone(),
                        ));
                    }

                    for name in names {
                        let cnt = torrents
                            .iter()
                            .filter(|t| t.category.as_deref() == Some(name.as_str()))
                            .count();
                        let n_lbl = name.clone();
                        let n_sel = name.clone();
                        let n_set = name.clone();
                        let s_sel = st_dyn.clone();
                        let s_set = st_dyn.clone();
                        col = col.child(filter_row(
                            "folder",
                            |p| p.blue_text,
                            move || n_lbl.clone(),
                            move || cnt,
                            move || s_sel.category_filter.get().as_deref() == Some(n_sel.as_str()),
                            move || s_set.category_filter.set(Some(n_set.clone())),
                            st_dyn.clone(),
                        ));
                    }

                    col
                })
            },
        ))
}

fn tags_section(state: AppState, classic: ClassicState, open: Signal<bool>) -> impl IntoElement {
    let st_hdr = state.clone();
    view()
        .flex_col()
        .gap(px(1.0))
        .child(section_header("Tags", "Метки", open, st_hdr))
        .child(when(
            move || open.get(),
            move || {
                let st_dyn = state.clone();
                let cl_dyn = classic.clone();
                dynamic(move || {
                    let snap = st_dyn.snapshot.get();
                    let torrents: &[Torrent] = snap.as_deref().map_or(&[], |s| &s.torrents);

                    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
                    let mut untagged = 0usize;
                    for t in torrents {
                        if t.tags.is_empty() {
                            untagged += 1;
                        } else {
                            for tag in &t.tags {
                                *counts.entry(tag.clone()).or_insert(0) += 1;
                            }
                        }
                    }
                    let total = torrents.len();

                    let mut col = view().flex_col().gap(px(1.0));
                    {
                        let s_lbl = st_dyn.clone();
                        let c_sel = cl_dyn.clone();
                        let c_set = cl_dyn.clone();
                        col = col.child(filter_row(
                            "tag",
                            |p| p.text_2,
                            move || tr(s_lbl.lang.get(), "All", "Все").to_owned(),
                            move || total,
                            move || c_sel.tag_filter.get().is_none(),
                            move || c_set.tag_filter.set(None),
                            st_dyn.clone(),
                        ));
                    }
                    {
                        let s_lbl = st_dyn.clone();
                        let c_sel = cl_dyn.clone();
                        let c_set = cl_dyn.clone();
                        col = col.child(filter_row(
                            "tag",
                            |p| p.text_3,
                            move || tr(s_lbl.lang.get(), "Untagged", "Без меток").to_owned(),
                            move || untagged,
                            move || c_sel.tag_filter.get() == Some(TagFilter::Untagged),
                            move || c_set.tag_filter.set(Some(TagFilter::Untagged)),
                            st_dyn.clone(),
                        ));
                    }
                    for (tag, cnt) in counts {
                        let t_lbl = tag.clone();
                        let t_sel = tag.clone();
                        let t_set = tag.clone();
                        let c_sel = cl_dyn.clone();
                        let c_set = cl_dyn.clone();
                        col = col.child(filter_row(
                            "hash",
                            |p| p.green,
                            move || t_lbl.clone(),
                            move || cnt,
                            move || c_sel.tag_filter.get() == Some(TagFilter::Named(t_sel.clone())),
                            move || c_set.tag_filter.set(Some(TagFilter::Named(t_set.clone()))),
                            st_dyn.clone(),
                        ));
                    }
                    col
                })
            },
        ))
}

fn trackers_section(state: AppState, classic: ClassicState, open: Signal<bool>) -> impl IntoElement {
    let st_hdr = state.clone();
    view()
        .flex_col()
        .gap(px(1.0))
        .child(section_header("Trackers", "Трекеры", open, st_hdr))
        .child(when(
            move || open.get(),
            move || {
                let st_dyn = state.clone();
                let cl_dyn = classic.clone();
                dynamic(move || {
                    let snap = st_dyn.snapshot.get();
                    let torrents: &[Torrent] = snap.as_deref().map_or(&[], |s| &s.torrents);

                    let mut hosts: BTreeMap<String, usize> = BTreeMap::new();
                    let mut trackerless = 0usize;
                    let mut err_cnt = 0usize;
                    let mut warn_cnt = 0usize;

                    for t in torrents {
                        if t.trackers.is_empty() {
                            trackerless += 1;
                        }
                        if t.trackers.iter().any(|x| x.error.is_some()) {
                            err_cnt += 1;
                        }
                        if t.trackers.iter().any(|x| x.warning.is_some()) {
                            warn_cnt += 1;
                        }
                        let mut seen = BTreeSet::new();
                        for trk in &t.trackers {
                            if !trk.host.is_empty() && seen.insert(trk.host.as_str()) {
                                *hosts.entry(trk.host.clone()).or_insert(0) += 1;
                            }
                        }
                    }
                    let total = torrents.len();

                    let mut col = view().flex_col().gap(px(1.0));
                    {
                        let s_lbl = st_dyn.clone();
                        let c_sel = cl_dyn.clone();
                        let c_set = cl_dyn.clone();
                        col = col.child(filter_row(
                            "server",
                            |p| p.text_2,
                            move || tr(s_lbl.lang.get(), "All", "Все").to_owned(),
                            move || total,
                            move || c_sel.tracker_filter.get().is_none(),
                            move || c_set.tracker_filter.set(None),
                            st_dyn.clone(),
                        ));
                    }
                    if trackerless > 0 {
                        let s_lbl = st_dyn.clone();
                        let c_sel = cl_dyn.clone();
                        let c_set = cl_dyn.clone();
                        col = col.child(filter_row(
                            "unplug",
                            |p| p.text_3,
                            move || tr(s_lbl.lang.get(), "Trackerless", "Без трекера").to_owned(),
                            move || trackerless,
                            move || c_sel.tracker_filter.get() == Some(TrackerFilter::Trackerless),
                            move || c_set.tracker_filter.set(Some(TrackerFilter::Trackerless)),
                            st_dyn.clone(),
                        ));
                    }
                    if err_cnt > 0 {
                        let s_lbl = st_dyn.clone();
                        let c_sel = cl_dyn.clone();
                        let c_set = cl_dyn.clone();
                        col = col.child(filter_row(
                            "circle-alert",
                            |p| p.red,
                            move || tr(s_lbl.lang.get(), "Tracker error", "Ошибка трекера").to_owned(),
                            move || err_cnt,
                            move || c_sel.tracker_filter.get() == Some(TrackerFilter::Error),
                            move || c_set.tracker_filter.set(Some(TrackerFilter::Error)),
                            st_dyn.clone(),
                        ));
                    }
                    if warn_cnt > 0 {
                        let s_lbl = st_dyn.clone();
                        let c_sel = cl_dyn.clone();
                        let c_set = cl_dyn.clone();
                        col = col.child(filter_row(
                            "triangle-alert",
                            |p| p.amber,
                            move || tr(s_lbl.lang.get(), "Warning", "Предупреждение").to_owned(),
                            move || warn_cnt,
                            move || c_sel.tracker_filter.get() == Some(TrackerFilter::Warning),
                            move || c_set.tracker_filter.set(Some(TrackerFilter::Warning)),
                            st_dyn.clone(),
                        ));
                    }
                    for (host, cnt) in hosts {
                        let h_lbl = host.clone();
                        let h_sel = host.clone();
                        let h_set = host.clone();
                        let c_sel = cl_dyn.clone();
                        let c_set = cl_dyn.clone();
                        col = col.child(filter_row(
                            "globe",
                            |p| p.text_3,
                            move || h_lbl.clone(),
                            move || cnt,
                            move || {
                                c_sel.tracker_filter.get()
                                    == Some(TrackerFilter::Host(h_sel.clone()))
                            },
                            move || {
                                c_set
                                    .tracker_filter
                                    .set(Some(TrackerFilter::Host(h_set.clone())))
                            },
                            st_dyn.clone(),
                        ));
                    }
                    col
                })
            },
        ))
}

fn speed_footer(state: AppState) -> impl IntoElement {
    let st_border = state.clone();
    let st_down = state.clone();
    let st_up = state.clone();
    let st_down_c = state.clone();
    let st_up_c = state.clone();

    view()
        .flex_shrink_0()
        .px_3()
        .py_2()
        .border_t_1()
        .border_color(move || classic_palette(&st_border).line)
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            text(move || {
                let l = st_down.lang.get();
                let bps = st_down.snapshot.with(|s| s.as_ref().map_or(0, |x| x.down_bps));
                format!("↓ {}", format::speed_in(l, bps))
            })
            .tabular_nums()
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(move || classic_palette(&st_down_c).blue_text),
        )
        .child(
            text(move || {
                let l = st_up.lang.get();
                let bps = st_up.snapshot.with(|s| s.as_ref().map_or(0, |x| x.up_bps));
                format!("↑ {}", format::speed_in(l, bps))
            })
            .tabular_nums()
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(move || classic_palette(&st_up_c).green),
        )
}
