/*
 * [INPUT]: depends on AppState from crate::state; depends on Torrent from crate::api; depends on ClassicState, ClassicSortCol, classic_palette, visible_torrents from super; depends on format, present, icons, i18n, theme::size
 * [OUTPUT]: exports torrent_table(state, classic)
 * [POS]: Dense qBittorrent-style sortable torrent table (Name, Size, Progress bar + %, Status, Seeds, Peers, Down, Up, ETA, Ratio, Category) with virtualized rows, hover highlight, selection, and tabular numerals
 * [PROTOCOL]: Update this header on change, then check GEMINI.md
 */

use nsh_core::{element::Position, prelude::*};

use crate::{
    api::Torrent,
    format,
    i18n::tr,
    icons, present,
    state::AppState,
    theme::size,
};

use super::{ClassicSortCol, ClassicState, classic_palette, visible_torrents};

// Fixed column widths in logical pixels (Name takes remaining flex space so all 11 columns fit at 1200px).
const W_SIZE: f32 = 68.0;
const W_PROGRESS: f32 = 106.0;
const W_PROG_TRACK: f32 = 62.0;
const W_STATUS: f32 = 78.0;
const W_SEEDS: f32 = 44.0;
const W_PEERS: f32 = 44.0;
const W_DOWN: f32 = 76.0;
const W_UP: f32 = 76.0;
const W_ETA: f32 = 62.0;
const W_RATIO: f32 = 52.0;
const W_CATEGORY: f32 = 76.0;

/// Dense sortable Classic torrent table.
pub(crate) fn torrent_table(state: AppState, classic: ClassicState) -> impl IntoElement {
    let st_rows = state.clone();
    let cl_rows = classic.clone();
    let rows = computed(move || visible_torrents(&st_rows, &cl_rows));

    let st_empty = state.clone();
    let cl_empty = classic.clone();

    view()
        .flex_1()
        .flex_col()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .overflow_hidden()
        .child(table_header(state.clone(), classic.clone()))
        .child(
            when(
                move || rows.with(|r| r.is_empty()),
                move || empty_table(st_empty.clone(), cl_empty.clone()),
            )
            .otherwise(move || {
                let st_row = state.clone();
                list(
                    move || rows.with(|r| r.len()),
                    move |pos| table_row(pos, rows, st_row.clone()),
                )
                .keys(move || {
                    rows.with(|r| r.iter().map(|t| t.info_hash.clone()).collect::<Vec<_>>())
                })
                .estimated_item_size(px(size::CLASSIC_ROW))
                .flex_1()
            }),
        )
}

fn table_header(state: AppState, classic: ClassicState) -> impl IntoElement {
    let st_bg = state.clone();
    let st_line = state.clone();

    view()
        .h(px(size::CLASSIC_HEAD))
        .flex_shrink_0()
        .px_2()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .bg(move || classic_palette(&st_bg).bg_2)
        .border_b_1()
        .border_color(move || classic_palette(&st_line).line)
        .child(
            header_cell(
                ClassicSortCol::Name,
                "Name",
                "Имя",
                false,
                state.clone(),
                classic.clone(),
            )
            .flex_1()
            .min_w(px(160.0)),
        )
        .child(
            header_cell(
                ClassicSortCol::Size,
                "Size",
                "Размер",
                true,
                state.clone(),
                classic.clone(),
            )
            .w(px(W_SIZE)),
        )
        .child(
            header_cell(
                ClassicSortCol::Progress,
                "Progress",
                "Готово",
                false,
                state.clone(),
                classic.clone(),
            )
            .w(px(W_PROGRESS)),
        )
        .child(
            header_cell(
                ClassicSortCol::Status,
                "Status",
                "Статус",
                false,
                state.clone(),
                classic.clone(),
            )
            .w(px(W_STATUS)),
        )
        .child(
            header_cell(
                ClassicSortCol::Seeds,
                "Seeds",
                "Сиды",
                true,
                state.clone(),
                classic.clone(),
            )
            .w(px(W_SEEDS)),
        )
        .child(
            header_cell(
                ClassicSortCol::Peers,
                "Peers",
                "Пиры",
                true,
                state.clone(),
                classic.clone(),
            )
            .w(px(W_PEERS)),
        )
        .child(
            header_cell(
                ClassicSortCol::DownSpeed,
                "Down",
                "Приём",
                true,
                state.clone(),
                classic.clone(),
            )
            .w(px(W_DOWN)),
        )
        .child(
            header_cell(
                ClassicSortCol::UpSpeed,
                "Up",
                "Отдача",
                true,
                state.clone(),
                classic.clone(),
            )
            .w(px(W_UP)),
        )
        .child(
            header_cell(
                ClassicSortCol::Eta,
                "ETA",
                "Осталось",
                true,
                state.clone(),
                classic.clone(),
            )
            .w(px(W_ETA)),
        )
        .child(
            header_cell(
                ClassicSortCol::Ratio,
                "Ratio",
                "Рейтинг",
                true,
                state.clone(),
                classic.clone(),
            )
            .w(px(W_RATIO)),
        )
        .child(
            header_cell(
                ClassicSortCol::Category,
                "Category",
                "Категория",
                false,
                state.clone(),
                classic.clone(),
            )
            .w(px(W_CATEGORY)),
        )
}

fn header_cell(
    col: ClassicSortCol,
    en: &'static str,
    ru: &'static str,
    align_right: bool,
    state: AppState,
    classic: ClassicState,
) -> View {
    let st_lbl = state.clone();
    let st_fg = state.clone();
    let st_hov = state.clone();
    let cl_lbl = classic.clone();
    let cl_fg = classic.clone();
    let cl_press = classic.clone();

    let cell = view()
        .h(px(24.0))
        .px_1()
        .rounded(px(4.0))
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .gap(px(3.0))
        .hover(move |s| {
            let st = st_hov.clone();
            s.bg(move || classic_palette(&st).raise_2)
        })
        .on_press(move || cl_press.toggle_sort(col))
        .child(
            text(move || {
                let name = tr(st_lbl.lang.get(), en, ru);
                if cl_lbl.sort_col.get() == col {
                    let arrow = if cl_lbl.sort_asc.get() { " ↑" } else { " ↓" };
                    format!("{name}{arrow}")
                } else {
                    name.to_owned()
                }
            })
            .number_of_lines(1)
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(move || {
                let p = classic_palette(&st_fg);
                if cl_fg.sort_col.get() == col {
                    p.text
                } else {
                    p.text_3
                }
            }),
        );

    if align_right {
        cell.justify_end()
    } else {
        cell.justify_start()
    }
}

fn table_row(
    pos: Position,
    rows: Memo<Vec<Torrent>>,
    state: AppState,
) -> impl IntoElement {
    let torrent = computed(move || rows.with(|list| list.get(pos.index()).cloned()));

    let sel_hash = state.selected_hash;
    let is_selected = move || {
        let Some(t) = torrent.get() else {
            return false;
        };
        sel_hash.with(|h| h.as_deref() == Some(t.info_hash.as_str()))
    };

    let st_bg = state.clone();
    let st_hov = state.clone();
    let st_line = state.clone();
    let st_bar = state.clone();
    let st_press = state.clone();
    let st_ico = state.clone();
    let st_name_c = state.clone();
    let st_size_l = state.clone();
    let st_size_c = state.clone();
    let st_prog_track = state.clone();
    let st_prog_fill = state.clone();
    let st_prog_l = state.clone();
    let st_prog_c = state.clone();
    let st_stat_l = state.clone();
    let st_stat_c = state.clone();
    let st_seeds_c = state.clone();
    let st_peers_c = state.clone();
    let st_down_l = state.clone();
    let st_down_c = state.clone();
    let st_up_l = state.clone();
    let st_up_c = state.clone();
    let st_eta_l = state.clone();
    let st_eta_c = state.clone();
    let st_ratio_l = state.clone();
    let st_ratio_c = state.clone();
    let st_cat_c = state.clone();

    view()
        .relative()
        .h(px(size::CLASSIC_ROW))
        .px_2()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .border_b_1()
        .border_color(move || classic_palette(&st_line).line)
        .bg(move || {
            let p = classic_palette(&st_bg);
            if is_selected() {
                p.sel
            } else if pos.index() % 2 == 1 {
                p.raise
            } else {
                p.bg
            }
        })
        .hover(move |s| {
            let st = st_hov.clone();
            s.bg(move || {
                let p = classic_palette(&st);
                if is_selected() { p.sel } else { p.hov }
            })
        })
        .on_press(move || {
            if let Some(t) = torrent.get_untracked() {
                st_press.select_torrent(Some(t.info_hash));
            }
        })
        // Left selection accent bar
        .child(
            view()
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .w(px(2.5))
                .bg(move || classic_palette(&st_bar).select)
                .opacity(move || if is_selected() { 1.0_f32 } else { 0.0 }),
        )
        // 1. Name + state icon
        .child(
            view()
                .flex_1()
                .min_w(px(160.0))
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .overflow_hidden()
                .child(dynamic(move || {
                    let p = classic_palette(&st_ico);
                    if let Some(t) = torrent.get() {
                        let (key, filled) = present::state_icon(&t);
                        let color = present::tone_color(present::tone(&t), &p);
                        icons::icon(key, filled, 16.0, color).into_element()
                    } else {
                        view().w(px(16.0)).h(px(16.0)).into_element()
                    }
                }))
                .child(
                    text(move || torrent.get().map(|t| t.name).unwrap_or_default())
                        .flex_1()
                        .number_of_lines(1)
                        .text_size(px(12.5))
                        .text_color(move || classic_palette(&st_name_c).text),
                ),
        )
        // 2. Size
        .child(
            view()
                .w(px(W_SIZE))
                .flex_shrink_0()
                .flex_row()
                .justify_end()
                .child(
                    text(move || {
                        let l = st_size_l.lang.get();
                        torrent
                            .get()
                            .map(|t| format::bytes_in(l, t.selected_bytes))
                            .unwrap_or_default()
                    })
                    .tabular_nums()
                    .number_of_lines(1)
                    .text_size(px(12.0))
                    .text_color(move || classic_palette(&st_size_c).text_2),
                ),
        )
        // 3. Progress bar + %
        .child(
            view()
                .w(px(W_PROGRESS))
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(
                    view()
                        .w(px(W_PROG_TRACK))
                        .flex_shrink_0()
                        .h(px(6.0))
                        .rounded(px(3.0))
                        .overflow_hidden()
                        .bg(move || classic_palette(&st_prog_track).piece_miss)
                        .child(
                            view()
                                .h_full()
                                .rounded(px(3.0))
                                .w(move || {
                                    let frac = torrent.get().map_or(0.0, |t| present::progress(&t));
                                    px((W_PROG_TRACK * frac).clamp(0.0, W_PROG_TRACK))
                                })
                                .bg(move || {
                                    let p = classic_palette(&st_prog_fill);
                                    torrent.get().map_or(p.gray, |t| {
                                        present::tone_color(present::tone(&t), &p)
                                    })
                                }),
                        ),
                )
                .child(
                    view()
                        .w(px(38.0))
                        .flex_shrink_0()
                        .flex_row()
                        .justify_end()
                        .child(
                            text(move || {
                                let l = st_prog_l.lang.get();
                                torrent
                                    .get()
                                    .map(|t| format::percent_in(l, present::progress(&t) as f64))
                                    .unwrap_or_default()
                            })
                            .tabular_nums()
                            .number_of_lines(1)
                            .text_size(px(11.5))
                            .text_color(move || classic_palette(&st_prog_c).text_2),
                        ),
                ),
        )
        // 4. Status
        .child(
            view()
                .w(px(W_STATUS))
                .flex_shrink_0()
                .overflow_hidden()
                .child(
                    text(move || {
                        let l = st_stat_l.lang.get();
                        torrent
                            .get()
                            .map(|t| present::state_word_in(l, &t))
                            .unwrap_or("")
                    })
                    .number_of_lines(1)
                    .text_size(px(12.0))
                    .text_color(move || {
                        let p = classic_palette(&st_stat_c);
                        torrent.get().map_or(p.text_2, |t| {
                            present::tone_color(present::tone(&t), &p)
                        })
                    }),
                ),
        )
        // 5. Seeds
        .child(
            view()
                .w(px(W_SEEDS))
                .flex_shrink_0()
                .flex_row()
                .justify_end()
                .child(
                    text(move || {
                        torrent
                            .get()
                            .and_then(|t| t.seeders)
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "—".to_owned())
                    })
                    .tabular_nums()
                    .number_of_lines(1)
                    .text_size(px(12.0))
                    .text_color(move || {
                        let p = classic_palette(&st_seeds_c);
                        if torrent.get().and_then(|t| t.seeders).unwrap_or(0) > 0 {
                            p.text_2
                        } else {
                            p.faint
                        }
                    }),
                ),
        )
        // 6. Peers
        .child(
            view()
                .w(px(W_PEERS))
                .flex_shrink_0()
                .flex_row()
                .justify_end()
                .child(
                    text(move || {
                        torrent
                            .get()
                            .map(|t| {
                                if t.peers_connected > 0 {
                                    t.peers_connected.to_string()
                                } else {
                                    "—".to_owned()
                                }
                            })
                            .unwrap_or_default()
                    })
                    .tabular_nums()
                    .number_of_lines(1)
                    .text_size(px(12.0))
                    .text_color(move || {
                        let p = classic_palette(&st_peers_c);
                        if torrent.get().map_or(0, |t| t.peers_connected) > 0 {
                            p.text_2
                        } else {
                            p.faint
                        }
                    }),
                ),
        )
        // 7. Down Speed
        .child(
            view()
                .w(px(W_DOWN))
                .flex_shrink_0()
                .flex_row()
                .justify_end()
                .child(
                    text(move || {
                        let l = st_down_l.lang.get();
                        torrent
                            .get()
                            .map(|t| format::speed_in(l, t.down_bps))
                            .unwrap_or_default()
                    })
                    .tabular_nums()
                    .number_of_lines(1)
                    .text_size(px(12.0))
                    .text_color(move || {
                        let p = classic_palette(&st_down_c);
                        if torrent.get().map_or(0, |t| t.down_bps) > 0 {
                            p.blue_text
                        } else {
                            p.faint
                        }
                    }),
                ),
        )
        // 8. Up Speed
        .child(
            view()
                .w(px(W_UP))
                .flex_shrink_0()
                .flex_row()
                .justify_end()
                .child(
                    text(move || {
                        let l = st_up_l.lang.get();
                        torrent
                            .get()
                            .map(|t| format::speed_in(l, t.up_bps))
                            .unwrap_or_default()
                    })
                    .tabular_nums()
                    .number_of_lines(1)
                    .text_size(px(12.0))
                    .text_color(move || {
                        let p = classic_palette(&st_up_c);
                        if torrent.get().map_or(0, |t| t.up_bps) > 0 {
                            p.green
                        } else {
                            p.faint
                        }
                    }),
                ),
        )
        // 9. ETA
        .child(
            view()
                .w(px(W_ETA))
                .flex_shrink_0()
                .flex_row()
                .justify_end()
                .child(
                    text(move || {
                        let l = st_eta_l.lang.get();
                        torrent
                            .get()
                            .and_then(|t| t.eta_secs.filter(|_| t.down_bps > 0))
                            .map(|s| format::eta_in(l, s))
                            .unwrap_or_else(|| "—".to_owned())
                    })
                    .tabular_nums()
                    .number_of_lines(1)
                    .text_size(px(12.0))
                    .text_color(move || {
                        let p = classic_palette(&st_eta_c);
                        if torrent
                            .get()
                            .is_some_and(|t| t.eta_secs.is_some() && t.down_bps > 0)
                        {
                            p.text_2
                        } else {
                            p.faint
                        }
                    }),
                ),
        )
        // 10. Ratio
        .child(
            view()
                .w(px(W_RATIO))
                .flex_shrink_0()
                .flex_row()
                .justify_end()
                .child(
                    text(move || {
                        let l = st_ratio_l.lang.get();
                        torrent
                            .get()
                            .map(|t| format::ratio_in(l, present::copies(&t)))
                            .unwrap_or_default()
                    })
                    .tabular_nums()
                    .number_of_lines(1)
                    .text_size(px(12.0))
                    .text_color(move || classic_palette(&st_ratio_c).text_2),
                ),
        )
        // 11. Category
        .child(
            view()
                .w(px(W_CATEGORY))
                .flex_shrink_0()
                .overflow_hidden()
                .child(
                    text(move || {
                        torrent
                            .get()
                            .and_then(|t| t.category)
                            .filter(|c| !c.is_empty())
                            .unwrap_or_else(|| "—".to_owned())
                    })
                    .number_of_lines(1)
                    .text_size(px(11.5))
                    .text_color(move || classic_palette(&st_cat_c).text_3),
                ),
        )
}

fn empty_table(state: AppState, classic: ClassicState) -> impl IntoElement {
    let st_ico = state.clone();
    let st_msg = state.clone();
    let st_fg = state.clone();
    let st_has = state.clone();
    let cl_has = classic.clone();
    let st_clr = state.clone();
    let cl_clr = classic.clone();
    let st_btn_bg = state.clone();
    let st_btn_border = state.clone();
    let st_btn_lbl = state.clone();
    let st_btn_fg = state.clone();

    view()
        .flex_1()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_3()
        .child(dynamic(move || {
            let p = classic_palette(&st_ico);
            icons::line_icon("inbox", 24.0, p.text_3)
        }))
        .child(
            text(move || {
                tr(
                    st_msg.lang.get(),
                    "No torrents match the current filter",
                    "Нет торрентов по текущему фильтру",
                )
            })
            .text_size(px(13.0))
            .text_color(move || classic_palette(&st_fg).text_2),
        )
        .child(when(
            move || cl_has.has_active_filter(&st_has),
            move || {
                let s_bg = st_btn_bg.clone();
                let s_bd = st_btn_border.clone();
                let s_l = st_btn_lbl.clone();
                let s_fg = st_btn_fg.clone();
                let s_c = st_clr.clone();
                let c_c = cl_clr.clone();
                view()
                    .px_3()
                    .py_1()
                    .rounded(px(6.0))
                    .bg(move || classic_palette(&s_bg).card)
                    .border_1()
                    .border_color(move || classic_palette(&s_bd).line_2)
                    .on_press(move || c_c.clear_filters(&s_c))
                    .child(
                        text(move || tr(s_l.lang.get(), "Clear", "Сбросить"))
                            .text_size(px(12.0))
                            .text_color(move || classic_palette(&s_fg).text),
                    )
            },
        ))
}
