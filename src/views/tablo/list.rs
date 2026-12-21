//! Tablo Torrent List: filter chips with live counts, search input, sort controls,
//! Rows vs Table mode toggle, and interactive torrent rows with quick hover actions.

use std::cmp::Ordering;

use nsh_core::prelude::*;

use crate::{
    api::{Kind, StateName, Torrent},
    format,
    i18n::{Lang, tr},
    icons, present,
    state::{ActiveDialog, ActiveTab, AppState, ListViewMode, SortBy, TorrentFilter},
    theme::{self, Palette},
};

fn palette(state: &AppState) -> Palette {
    let look = state.look.get();
    let is_dark = state.theme_mode.get().is_dark(dark());
    let preset = state.preset.get();
    let t = theme::tokens(look, is_dark, preset.as_deref());
    let kind = match state.active_tab.get() {
        ActiveTab::Air => Kind::Air,
        _ => Kind::Intake,
    };
    Palette::of(&t, is_dark, kind, false, look, None)
}

fn matches_tab(t: &Torrent, tab: ActiveTab) -> bool {
    match tab {
        ActiveTab::Air => t.kind == Kind::Air,
        ActiveTab::Downloads => t.kind == Kind::Intake,
        _ => true,
    }
}

fn matches_filter(t: &Torrent, f: TorrentFilter) -> bool {
    match f {
        TorrentFilter::All => true,
        TorrentFilter::Active => matches!(
            t.state,
            StateName::Downloading | StateName::Seeding | StateName::Checking | StateName::Moving
        ),
        TorrentFilter::Waiting => matches!(
            t.state,
            StateName::Queued | StateName::Paused | StateName::WaitingAdapter | StateName::WaitingNetwork
        ),
        TorrentFilter::Done => t.finished || t.state == StateName::Done,
        TorrentFilter::Attention => {
            t.state == StateName::Error
                || t.error.is_some()
                || t.trackers.iter().any(|tr| tr.error.is_some())
        }
    }
}

fn matches_search(t: &Torrent, query: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    if t.name.to_ascii_lowercase().contains(&q) {
        return true;
    }
    if t.info_hash.to_ascii_lowercase().starts_with(&q) {
        return true;
    }
    if t.category
        .as_deref()
        .is_some_and(|c| c.to_ascii_lowercase().contains(&q))
    {
        return true;
    }
    if t.tags
        .iter()
        .any(|tag| tag.to_ascii_lowercase().contains(&q))
    {
        return true;
    }
    false
}

fn state_rank(s: StateName) -> u8 {
    match s {
        StateName::Error => 0,
        StateName::Downloading => 1,
        StateName::Checking | StateName::Moving => 2,
        StateName::Seeding => 3,
        StateName::Queued => 4,
        StateName::WaitingAdapter | StateName::WaitingNetwork => 5,
        StateName::Paused => 6,
        StateName::Done => 7,
    }
}

fn cmp_torrents(a: &Torrent, b: &Torrent, by: SortBy, asc: bool) -> Ordering {
    let ord = match by {
        SortBy::State => state_rank(a.state)
            .cmp(&state_rank(b.state))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())),
        SortBy::Name => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
        SortBy::Speed => (b.down_bps + b.up_bps).cmp(&(a.down_bps + a.up_bps)),
        SortBy::Size => b.selected_bytes.cmp(&a.selected_bytes),
        SortBy::Progress => present::progress(b)
            .partial_cmp(&present::progress(a))
            .unwrap_or(Ordering::Equal),
        SortBy::Added => b.added_unix.cmp(&a.added_unix),
        SortBy::Ratio => present::copies(b)
            .partial_cmp(&present::copies(a))
            .unwrap_or(Ordering::Equal),
    };
    if asc { ord.reverse() } else { ord }
}

const FILTERS: &[(TorrentFilter, &str, &str)] = &[
    (TorrentFilter::All, "All", "Все"),
    (TorrentFilter::Active, "Active", "Активные"),
    (TorrentFilter::Waiting, "Waiting", "Ждут"),
    (TorrentFilter::Done, "Done", "Готово"),
    (TorrentFilter::Attention, "Attention", "Внимание"),
];

const SORTS: &[(SortBy, &str, &str)] = &[
    (SortBy::State, "Status", "Статус"),
    (SortBy::Name, "Name", "Название"),
    (SortBy::Speed, "Speed", "Скорость"),
    (SortBy::Size, "Size", "Размер"),
    (SortBy::Progress, "Progress", "Прогресс"),
    (SortBy::Ratio, "Ratio", "Рейтинг"),
];

/// Renders the Tablo torrent list (controls bar + scrollable rows or dense table).
pub fn list_view(state: AppState) -> impl IntoElement {
    let st_bar = state.clone();
    let st_search = state.clone();
    let st_search_p = state.clone();
    let st_body = state.clone();

    view()
        .flex_1()
        .flex_col()
        .overflow_hidden()
        // Filter chips + Search + Sort + View mode bar
        .child(
            view()
                .w_full()
                .flex_shrink_0()
                .px_4()
                .py_2()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .border_b_1()
                .border_color({
                    let s = state.clone();
                    move || palette(&s).line
                })
                // Filter pills (reactive)
                .child(dynamic(move || {
                    let p = palette(&st_bar);
                    let l = st_bar.lang.get();
                    let cur_filter = st_bar.filter.get();
                    let tab = st_bar.active_tab.get();
                    let snap = st_bar.snapshot.get();

                    let mut row = view().flex_row().items_center().gap(px(4.0));
                    for &(f, en, ru) in FILTERS {
                        let count = snap.as_ref().map_or(0, |s| {
                            s.torrents
                                .iter()
                                .filter(|t| matches_tab(t, tab) && matches_filter(t, f))
                                .count()
                        });
                        let active = cur_filter == f;
                        let st_f = st_bar.clone();
                        row = row.child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(5.0))
                                .px(px(9.0))
                                .h(px(26.0))
                                .rounded(px(999.0))
                                .bg(if active { p.k } else { p.raise_2 })
                                .hover(move |s| {
                                    if active {
                                        s.opacity(0.92)
                                    } else {
                                        s.bg(p.raise_3)
                                    }
                                })
                                .cursor(Cursor::Pointer)
                                .on_press(move || st_f.filter.set(f))
                                .child(
                                    text(tr(l, en, ru))
                                        .text_size(px(11.5))
                                        .font_weight(if active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(if active { p.k_ink } else { p.text_2 }),
                                )
                                .child(
                                    text(count.to_string())
                                        .text_size(px(10.5))
                                        .text_color(if active {
                                            p.k_ink.opacity(0.8)
                                        } else {
                                            p.text_3
                                        }),
                                ),
                        );
                    }
                    row
                }))
                // Right controls: Search input + Sort selector + Rows/Table toggle
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        // Search input
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .px_2()
                                .h(px(28.0))
                                .w(px(190.0))
                                .rounded(px(6.0))
                                .bg({
                                    let s = st_search_p.clone();
                                    move || palette(&s).card
                                })
                                .border_1()
                                .border_color({
                                    let s = st_search_p.clone();
                                    move || palette(&s).line_2
                                })
                                .child(dynamic({
                                    let s = st_search_p.clone();
                                    move || icons::line_icon("search", icons::S, palette(&s).text_3)
                                }))
                                .child(
                                    nsh_core::element::input()
                                        .flex_1()
                                        .text_size(px(12.0))
                                        .text_color({
                                            let s = st_search_p.clone();
                                            move || palette(&s).text
                                        })
                                        .placeholder({
                                            let s = st_search_p.clone();
                                            move || tr(s.lang.get(), "Find…", "Поиск…").to_owned()
                                        })
                                        .placeholder_color({
                                            let s = st_search_p.clone();
                                            move || palette(&s).text_3
                                        })
                                        .value({
                                            let s = st_search.clone();
                                            move || s.search_query.get()
                                        })
                                        .on_change({
                                            let s = st_search.clone();
                                            move |v: &str| s.search_query.set(v.to_owned())
                                        }),
                                ),
                        )
                        // Sort cycle button + Rows/Table toggle
                        .child(dynamic({
                            let s = state.clone();
                            move || {
                                let p = palette(&s);
                                let l = s.lang.get();
                                let cur_sort = s.sort_by.get();
                                let sort_asc = s.sort_asc.get();
                                let vm = s.view_mode.get();

                                let sort_label = SORTS
                                    .iter()
                                    .find(|x| x.0 == cur_sort)
                                    .map(|x| tr(l, x.1, x.2))
                                    .unwrap_or("Status");

                                let st_sort = s.clone();
                                let st_dir = s.clone();
                                let st_rows = s.clone();
                                let st_tbl = s.clone();

                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    // Cycle sort key
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.0))
                                            .px_2()
                                            .h(px(28.0))
                                            .rounded(px(6.0))
                                            .bg(p.raise)
                                            .border_1()
                                            .border_color(p.line)
                                            .hover(move |st| st.bg(p.raise_2))
                                            .cursor(Cursor::Pointer)
                                            .on_press(move || {
                                                let idx = SORTS
                                                    .iter()
                                                    .position(|x| x.0 == st_sort.sort_by.get_untracked())
                                                    .unwrap_or(0);
                                                let next = SORTS[(idx + 1) % SORTS.len()].0;
                                                st_sort.sort_by.set(next);
                                            })
                                            .child(icons::line_icon("list-filter", icons::S, p.text_3))
                                            .child(
                                                text(sort_label)
                                                    .text_size(px(11.5))
                                                    .text_color(p.text_2),
                                            ),
                                    )
                                    // Flip sort direction
                                    .child(
                                        view()
                                            .w(px(26.0))
                                            .h(px(28.0))
                                            .flex_row()
                                            .items_center()
                                            .justify_center()
                                            .rounded(px(6.0))
                                            .bg(p.raise)
                                            .border_1()
                                            .border_color(p.line)
                                            .hover(move |st| st.bg(p.raise_2))
                                            .cursor(Cursor::Pointer)
                                            .on_press(move || st_dir.sort_asc.update(|v| *v = !*v))
                                            .child(icons::line_icon(
                                                if sort_asc { "arrow-up" } else { "arrow-down" },
                                                icons::S,
                                                p.text_2,
                                            )),
                                    )
                                    // Rows / Table segmented switch
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .p(px(2.0))
                                            .h(px(28.0))
                                            .rounded(px(6.0))
                                            .bg(p.raise_2)
                                            .child(
                                                view()
                                                    .w(px(24.0))
                                                    .h(px(24.0))
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(px(4.0))
                                                    .bg(if vm == ListViewMode::Rows {
                                                        p.raise_3
                                                    } else {
                                                        transparent_black()
                                                    })
                                                    .cursor(Cursor::Pointer)
                                                    .on_press(move || {
                                                        st_rows.set_view_mode(ListViewMode::Rows)
                                                    })
                                                    .child(icons::icon(
                                                        "rows",
                                                        vm == ListViewMode::Rows,
                                                        icons::S,
                                                        if vm == ListViewMode::Rows {
                                                            p.text
                                                        } else {
                                                            p.text_3
                                                        },
                                                    )),
                                            )
                                            .child(
                                                view()
                                                    .w(px(24.0))
                                                    .h(px(24.0))
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(px(4.0))
                                                    .bg(if vm == ListViewMode::Table {
                                                        p.raise_3
                                                    } else {
                                                        transparent_black()
                                                    })
                                                    .cursor(Cursor::Pointer)
                                                    .on_press(move || {
                                                        st_tbl.set_view_mode(ListViewMode::Table)
                                                    })
                                                    .child(icons::icon(
                                                        "table-2",
                                                        vm == ListViewMode::Table,
                                                        icons::S,
                                                        if vm == ListViewMode::Table {
                                                            p.text
                                                        } else {
                                                            p.text_3
                                                        },
                                                    )),
                                            ),
                                    )
                            }
                        })),
                ),
        )
        // Scrollable list body
        .child(
            scroll().flex_1().child(dynamic(move || {
                let p = palette(&st_body);
                let l = st_body.lang.get();
                let snap = st_body.snapshot.get();
                let tab = st_body.active_tab.get();
                let filter = st_body.filter.get();
                let query = st_body.search_query.get();
                let sort_by = st_body.sort_by.get();
                let sort_asc = st_body.sort_asc.get();
                let cat_filter = st_body.category_filter.get();
                let selected = st_body.selected_hash.get();
                let vm = st_body.view_mode.get();

                let Some(snap) = snap else {
                    return empty_box(
                        tr(l, "Waiting for engine…", "Ожидание движка…"),
                        p,
                    );
                };

                let mut items: Vec<&Torrent> = snap
                    .torrents
                    .iter()
                    .filter(|t| matches_tab(t, tab))
                    .filter(|t| matches_filter(t, filter))
                    .filter(|t| matches_search(t, &query))
                    .filter(|t| match &cat_filter {
                        Some(cat) => t.category.as_deref() == Some(cat.as_str()),
                        None => true,
                    })
                    .collect();

                items.sort_by(|a, b| cmp_torrents(a, b, sort_by, sort_asc));

                if items.is_empty() {
                    let msg = if !query.trim().is_empty() {
                        match l {
                            Lang::ZhCn => "没有匹配的任务",
                            Lang::Ru => "Ничего не найдено",
                            Lang::En => "No matching torrents",
                        }
                    } else {
                        match l {
                            Lang::ZhCn => "暂无任务，点击右上角「添加」开始",
                            Lang::Ru => "Раздач пока нет — нажмите «Добавить»",
                            Lang::En => "No torrents yet — click Add to start",
                        }
                    };
                    return empty_box(msg, p);
                }

                match vm {
                    ListViewMode::Rows => {
                        let mut col = view().w_full().flex_col().px_4().py_2().gap(px(4.0));
                        for t in items {
                            let is_sel = selected.as_deref() == Some(t.info_hash.as_str());
                            col = col.child(torrent_row(&st_body, t, is_sel, p, l));
                        }
                        col
                    }
                    ListViewMode::Table => {
                        let mut col = view().w_full().flex_col();
                        col = col.child(table_header(&st_body, p, l, sort_by, sort_asc));
                        for t in items {
                            let is_sel = selected.as_deref() == Some(t.info_hash.as_str());
                            col = col.child(table_row(&st_body, t, is_sel, p, l));
                        }
                        col
                    }
                }
            })),
        )
}

fn empty_box(msg: &str, p: Palette) -> View {
    view()
        .w_full()
        .py(px(64.0))
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .child(icons::line_icon("inbox", icons::XL, p.faint))
        .child(text(msg.to_owned()).text_size(px(13.0)).text_color(p.text_3))
}

/// Spacious 52px Tablo row with icon, name, story line, progress bar, speeds, ratio, and actions.
fn torrent_row(
    state: &AppState,
    t: &Torrent,
    selected: bool,
    p: Palette,
    l: Lang,
) -> View {
    let tone = present::tone(t);
    let tone_col = present::tone_color(tone, &p);
    let (icon_key, icon_filled) = present::state_icon(t);
    let prog = present::progress(t);
    let subtitle = present::line_in(l, t, t.queue_pos);
    let ratio_str = format::ratio_in(l, present::copies(t));
    let dl_str = format::speed_in(l, t.down_bps);
    let ul_str = format::speed_in(l, t.up_bps);

    let hash_sel = t.info_hash.clone();
    let hash_pause = t.info_hash.clone();
    let hash_rem = t.info_hash.clone();
    let folder = t.folder.clone();
    let is_paused = t.state == StateName::Paused;

    let st_sel = state.clone();
    let st_pause = state.clone();
    let st_reveal = state.clone();
    let st_rem = state.clone();

    view()
        .w_full()
        .h(px(theme::size::TABLO_ROW))
        .px_3()
        .flex_row()
        .items_center()
        .gap_3()
        .rounded(px(8.0))
        .bg(if selected { p.sel } else { p.bg_2 })
        .border_1()
        .border_color(if selected { p.line_2 } else { p.line })
        .hover(move |s| {
            if selected {
                s
            } else {
                s.bg(p.hov).border_color(p.line_2)
            }
        })
        .cursor(Cursor::Pointer)
        .on_press(move || st_sel.select_torrent(Some(hash_sel.clone())))
        // State icon
        .child(icons::icon(icon_key, icon_filled, icons::M, tone_col))
        // Name + subtitle + category badge
        .child(
            view()
                .flex_1()
                .min_w_0()
                .flex_col()
                .gap(px(2.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            text(t.name.clone())
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text),
                        )
                        .when_some(t.category.clone(), |v, cat| {
                            v.child(
                                view()
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(p.raise_2)
                                    .child(text(cat).text_size(px(10.0)).text_color(p.text_3)),
                            )
                        }),
                )
                .child(
                    text(subtitle)
                        .text_size(px(11.5))
                        .text_color(if tone == present::Tone::Red {
                            p.red
                        } else {
                            p.text_3
                        }),
                ),
        )
        // Progress bar + %
        .child(
            view()
                .w(px(110.0))
                .flex_shrink_0()
                .flex_col()
                .gap(px(4.0))
                .child(
                    view()
                        .flex_row()
                        .justify_between()
                        .child(
                            text(format::percent_in(l, prog as f64))
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_2),
                        )
                        .child(
                            text(ratio_str)
                                .text_size(px(10.5))
                                .text_color(p.text_3),
                        ),
                )
                .child(
                    view()
                        .w_full()
                        .h(px(4.0))
                        .rounded(px(2.0))
                        .bg(p.piece_miss)
                        .overflow_hidden()
                        .child(
                            view()
                                .h_full()
                                .w(percentage(prog * 100.0))
                                .rounded(px(2.0))
                                .bg(tone_col),
                        ),
                ),
        )
        // DL / UL speeds
        .child(
            view()
                .w(px(92.0))
                .flex_shrink_0()
                .flex_col()
                .items_end()
                .gap(px(1.0))
                .child(
                    text(if t.down_bps > 0 {
                        format!("↓ {dl_str}")
                    } else {
                        "—".to_owned()
                    })
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if t.down_bps > 0 { p.blue_text } else { p.faint }),
                )
                .child(
                    text(if t.up_bps > 0 {
                        format!("↑ {ul_str}")
                    } else {
                        "—".to_owned()
                    })
                    .text_size(px(11.0))
                    .text_color(if t.up_bps > 0 { p.green } else { p.faint }),
                ),
        )
        // Quick action buttons (Pause/Resume, Reveal, Remove)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .flex_shrink_0()
                .child(row_icon_btn(
                    if is_paused { "play" } else { "pause" },
                    p,
                    move || st_pause.set_paused(vec![hash_pause.clone()], !is_paused),
                ))
                .child(row_icon_btn("folder-open", p, move || {
                    st_reveal.reveal_path(folder.clone());
                }))
                .child(row_icon_btn("trash", p, move || {
                    st_rem.open_dialog(ActiveDialog::RemoveConfirm {
                        hashes: vec![hash_rem.clone()],
                    });
                })),
        )
}

fn row_icon_btn(icon_key: &'static str, p: Palette, on_click: impl Fn() + 'static) -> View {
    view()
        .w(px(26.0))
        .h(px(26.0))
        .flex_row()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .hover(move |s| s.bg(p.raise_2))
        .active(|s| s.opacity(0.75))
        .cursor(Cursor::Pointer)
        .on_press(on_click)
        .child(icons::line_icon(icon_key, icons::S, p.text_2))
}

fn table_header(
    state: &AppState,
    p: Palette,
    l: Lang,
    sort_by: SortBy,
    sort_asc: bool,
) -> View {
    let col_hdr = |label: &'static str, key: SortBy, w: Option<f32>, align_right: bool| {
        let active = sort_by == key;
        let st = state.clone();
        let arrow = if active {
            if sort_asc { " ↑" } else { " ↓" }
        } else {
            ""
        };
        let mut cell = view()
            .flex_row()
            .items_center()
            .cursor(Cursor::Pointer)
            .on_press(move || {
                if st.sort_by.get_untracked() == key {
                    st.sort_asc.update(|v| *v = !*v);
                } else {
                    st.sort_by.set(key);
                    st.sort_asc.set(false);
                }
            });
        if align_right {
            cell = cell.justify_end();
        }
        if let Some(width) = w {
            cell = cell.w(px(width)).flex_shrink_0();
        } else {
            cell = cell.flex_1().min_w_0();
        }
        cell.child(
            text(format!("{label}{arrow}"))
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if active { p.text } else { p.text_3 }),
        )
    };

    view()
        .w_full()
        .h(px(theme::size::CLASSIC_HEAD))
        .px_4()
        .flex_row()
        .items_center()
        .gap_2()
        .bg(p.bg_2)
        .border_b_1()
        .border_color(p.line)
        .child(col_hdr(tr(l, "Name", "Название"), SortBy::Name, None, false))
        .child(col_hdr(tr(l, "Size", "Размер"), SortBy::Size, Some(74.0), true))
        .child(col_hdr(
            tr(l, "Progress", "Прогресс"),
            SortBy::Progress,
            Some(104.0),
            false,
        ))
        .child(col_hdr(
            tr(l, "Status", "Статус"),
            SortBy::State,
            Some(84.0),
            false,
        ))
        .child(col_hdr(
            tr(l, "Down", "Приём"),
            SortBy::Speed,
            Some(78.0),
            true,
        ))
        .child(col_hdr(tr(l, "Up", "Отдача"), SortBy::Speed, Some(78.0), true))
        .child(col_hdr(
            tr(l, "Ratio", "Рейт."),
            SortBy::Ratio,
            Some(54.0),
            true,
        ))
}

fn table_row(state: &AppState, t: &Torrent, selected: bool, p: Palette, l: Lang) -> View {
    let tone_col = present::tone_color(present::tone(t), &p);
    let (icon_key, icon_filled) = present::state_icon(t);
    let prog = present::progress(t);
    let hash_sel = t.info_hash.clone();
    let st_sel = state.clone();

    view()
        .w_full()
        .h(px(theme::size::CLASSIC_ROW))
        .px_4()
        .flex_row()
        .items_center()
        .gap_2()
        .bg(if selected { p.sel } else { transparent_black() })
        .border_b_1()
        .border_color(p.line)
        .hover(move |s| if selected { s } else { s.bg(p.hov) })
        .cursor(Cursor::Pointer)
        .on_press(move || st_sel.select_torrent(Some(hash_sel.clone())))
        // Name
        .child(
            view()
                .flex_1()
                .min_w_0()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(icons::icon(icon_key, icon_filled, icons::S, tone_col))
                .child(
                    text(t.name.clone())
                        .text_size(px(12.5))
                        .text_color(p.text),
                ),
        )
        // Size
        .child(
            view()
                .w(px(74.0))
                .flex_shrink_0()
                .flex_row()
                .justify_end()
                .child(
                    text(format::bytes_in(l, t.selected_bytes))
                        .text_size(px(11.5))
                        .text_color(p.text_2),
                ),
        )
        // Progress bar + %
        .child(
            view()
                .w(px(104.0))
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    view()
                        .flex_1()
                        .h(px(5.0))
                        .rounded(px(2.0))
                        .bg(p.piece_miss)
                        .overflow_hidden()
                        .child(
                            view()
                                .h_full()
                                .w(percentage(prog * 100.0))
                                .bg(tone_col),
                        ),
                )
                .child(
                    text(format::percent_in(l, prog as f64))
                        .w(px(32.0))
                        .text_size(px(11.0))
                        .text_color(p.text_2),
                ),
        )
        // Status
        .child(
            view()
                .w(px(84.0))
                .flex_shrink_0()
                .child(
                    text(present::state_word_in(l, t))
                        .text_size(px(11.5))
                        .text_color(tone_col),
                ),
        )
        // Down
        .child(
            view()
                .w(px(78.0))
                .flex_shrink_0()
                .flex_row()
                .justify_end()
                .child(
                    text(format::speed_in(l, t.down_bps))
                        .text_size(px(11.5))
                        .text_color(if t.down_bps > 0 { p.blue_text } else { p.faint }),
                ),
        )
        // Up
        .child(
            view()
                .w(px(78.0))
                .flex_shrink_0()
                .flex_row()
                .justify_end()
                .child(
                    text(format::speed_in(l, t.up_bps))
                        .text_size(px(11.5))
                        .text_color(if t.up_bps > 0 { p.green } else { p.faint }),
                ),
        )
        // Ratio
        .child(
            view()
                .w(px(54.0))
                .flex_shrink_0()
                .flex_row()
                .justify_end()
                .child(
                    text(format::ratio_in(l, present::copies(t)))
                        .text_size(px(11.5))
                        .text_color(p.text_2),
                ),
        )
}
