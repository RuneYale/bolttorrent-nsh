/*
 * [INPUT]: depends on AppState, ActiveTab, ActiveDialog from crate::state; depends on SpeedMode from crate::api; depends on ClassicState, classic_palette, active_hashes from super; depends on Lang, tr from crate::i18n; depends on Look, size from crate::theme; depends on icons from crate::icons
 * [OUTPUT]: exports toolbar(state, classic)
 * [POS]: Classic icon toolbar (Add Torrent, Add Links, Remove, Resume, Pause, Recheck, Speed Limits, Settings, Search, RSS, Stats, inline filter input, Tablo/Classic look toggle, Language quick switch)
 * [PROTOCOL]: Update this header on change, then check GEMINI.md
 */

use nsh_base::input;
use nsh_core::prelude::*;

use crate::{
    api::SpeedMode,
    i18n::{Lang, tr},
    icons,
    state::{ActiveDialog, ActiveTab, AppState},
    theme::{Look, size},
};

use super::{ClassicState, active_hashes, classic_palette};

/// Classic `48 px` icon toolbar directly below the menu bar.
pub(crate) fn toolbar(state: AppState, classic: ClassicState) -> impl IntoElement {
    let st_bg = state.clone();
    let st_line = state.clone();
    let st_add_bg = state.clone();
    let st_add_fg = state.clone();
    let st_add_lbl = state.clone();
    let st_add_ico = state.clone();
    let st_add_press = state.clone();

    let st_search_bg = state.clone();
    let st_search_border = state.clone();
    let st_search_fg = state.clone();
    let st_search_val = state.clone();
    let st_search_chg = state.clone();
    let st_search_ph = state.clone();
    let st_search_ico = state.clone();
    let st_search_clr_show = state.clone();
    let st_search_clr = state.clone();
    let st_search_clr_ico = state.clone();

    let st_look_bg = state.clone();
    let st_look_border = state.clone();
    let st_look_hov = state.clone();
    let st_look_lbl = state.clone();
    let st_look_fg = state.clone();
    let st_look_ico = state.clone();
    let st_look_press = state.clone();

    let st_lang_bg = state.clone();
    let st_lang_border = state.clone();
    let st_lang_hov = state.clone();
    let st_lang_lbl = state.clone();
    let st_lang_fg = state.clone();
    let st_lang_ico = state.clone();
    let st_lang_press = state.clone();

    let st_speed_active = state.clone();

    view()
        .h(px(size::CLASSIC_TOOL))
        .flex_shrink_0()
        .px_3()
        .flex_row()
        .items_center()
        .gap_1()
        .bg(move || classic_palette(&st_bg).bg_2)
        .border_b_1()
        .border_color(move || classic_palette(&st_line).line)
        // Primary "+ Add torrent" CTA button
        .child(
            view()
                .h(px(30.0))
                .px_3()
                .mr_1()
                .rounded(px(6.0))
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .bg(move || classic_palette(&st_add_bg).k)
                .active(|s| s.opacity(0.8))
                .on_press(move || {
                    st_add_press.open_dialog(ActiveDialog::AddTorrent {
                        initial_source: None,
                    });
                })
                .child(dynamic(move || {
                    let p = classic_palette(&st_add_ico);
                    icons::line_icon("plus", 16.0, p.k_ink)
                }))
                .child(
                    text(move || tr(st_add_lbl.lang.get(), "Add torrent", "Добавить"))
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || classic_palette(&st_add_fg).k_ink),
                ),
        )
        // Add Links
        .child(tool_btn(
            "link",
            "Add links",
            "Ссылки",
            false,
            state.clone(),
            classic.clone(),
            {
                let s = state.clone();
                move || s.open_dialog(ActiveDialog::AddLinks)
            },
        ))
        // Remove
        .child(tool_btn(
            "trash",
            "Remove",
            "Удалить",
            false,
            state.clone(),
            classic.clone(),
            {
                let s = state.clone();
                move || {
                    let hashes = active_hashes(&s);
                    if !hashes.is_empty() {
                        s.open_dialog(ActiveDialog::RemoveConfirm { hashes });
                    }
                }
            },
        ))
        .child(tool_divider(state.clone()))
        // Resume
        .child(tool_btn(
            "play",
            "Resume",
            "Старт",
            false,
            state.clone(),
            classic.clone(),
            {
                let s = state.clone();
                move || {
                    let hashes = active_hashes(&s);
                    if !hashes.is_empty() {
                        s.set_paused(hashes, false);
                    }
                }
            },
        ))
        // Pause
        .child(tool_btn(
            "pause",
            "Pause",
            "Пауза",
            false,
            state.clone(),
            classic.clone(),
            {
                let s = state.clone();
                move || {
                    let hashes = active_hashes(&s);
                    if !hashes.is_empty() {
                        s.set_paused(hashes, true);
                    }
                }
            },
        ))
        // Recheck
        .child(tool_btn(
            "refresh-cw",
            "Recheck",
            "Проверка",
            false,
            state.clone(),
            classic.clone(),
            {
                let s = state.clone();
                move || {
                    let hashes = active_hashes(&s);
                    if !hashes.is_empty() {
                        s.recheck_many(hashes);
                    }
                }
            },
        ))
        .child(tool_divider(state.clone()))
        // Speed Limits (highlighted when Quiet mode active)
        .child(tool_btn_reactive(
            "gauge",
            "Limits",
            "Лимиты",
            move || {
                st_speed_active
                    .snapshot
                    .get()
                    .is_some_and(|s| s.settings.speed_mode == SpeedMode::Quiet)
            },
            state.clone(),
            classic.clone(),
            {
                let s = state.clone();
                move || s.open_dialog(ActiveDialog::SpeedLimits)
            },
        ))
        // Settings
        .child(tool_btn(
            "settings",
            "Settings",
            "Настройки",
            false,
            state.clone(),
            classic.clone(),
            {
                let s = state.clone();
                move || s.active_tab.set(ActiveTab::Settings)
            },
        ))
        // Search
        .child(tool_btn(
            "search",
            "Search",
            "Поиск",
            false,
            state.clone(),
            classic.clone(),
            {
                let s = state.clone();
                move || s.active_tab.set(ActiveTab::Search)
            },
        ))
        // RSS
        .child(tool_btn(
            "rss",
            "RSS",
            "RSS",
            false,
            state.clone(),
            classic.clone(),
            {
                let s = state.clone();
                move || s.active_tab.set(ActiveTab::Rss)
            },
        ))
        // Stats
        .child(tool_btn(
            "chart-column",
            "Stats",
            "Статистика",
            false,
            state.clone(),
            classic.clone(),
            {
                let s = state.clone();
                move || s.active_tab.set(ActiveTab::Stats)
            },
        ))
        // Spacer
        .child(view().flex_1())
        // Inline filter input
        .child(
            view()
                .w(px(192.0))
                .h(px(28.0))
                .px_2()
                .rounded(px(6.0))
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .bg(move || classic_palette(&st_search_bg).card)
                .border_1()
                .border_color(move || classic_palette(&st_search_border).line_2)
                .child(dynamic(move || {
                    let p = classic_palette(&st_search_ico);
                    icons::line_icon("search", 14.0, p.text_3)
                }))
                .child(
                    input()
                        .flex_1()
                        .value(move || st_search_val.search_query.get())
                        .on_change(move |v: &str| st_search_chg.search_query.set(v.to_owned()))
                        .placeholder(move || tr(st_search_ph.lang.get(), "Find…", "Найти…"))
                        .text_size(px(12.0))
                        .text_color(move || classic_palette(&st_search_fg).text),
                )
                .child(when(
                    move || !st_search_clr_show.search_query.with(|q| q.is_empty()),
                    move || {
                        let s_clr = st_search_clr.clone();
                        let s_ico = st_search_clr_ico.clone();
                        view()
                            .p(px(2.0))
                            .rounded(px(4.0))
                            .on_press(move || s_clr.search_query.set(String::new()))
                            .child(dynamic(move || {
                                let p = classic_palette(&s_ico);
                                icons::line_icon("x", 12.0, p.text_3)
                            }))
                    },
                )),
        )
        // Tablo / Classic Look toggle button
        .child(
            view()
                .h(px(28.0))
                .px(px(9.0))
                .ml_1()
                .rounded(px(6.0))
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .bg(move || classic_palette(&st_look_bg).card)
                .border_1()
                .border_color(move || classic_palette(&st_look_border).line_2)
                .hover(move |s| {
                    let st = st_look_hov.clone();
                    s.bg(move || classic_palette(&st).raise_2)
                })
                .active(|s| s.opacity(0.75))
                .on_press(move || {
                    let next = match st_look_press.look.get_untracked() {
                        Look::Classic => Look::Tablo,
                        Look::Tablo => Look::Classic,
                    };
                    st_look_press.set_look(next);
                })
                .child(dynamic(move || {
                    let p = classic_palette(&st_look_ico);
                    icons::line_icon("layout-dashboard", 14.0, p.text_2)
                }))
                .child(
                    text(move || {
                        let l = st_look_lbl.lang.get();
                        match st_look_lbl.look.get() {
                            Look::Classic => tr(l, "Tablo", "Табло"),
                            Look::Tablo => tr(l, "Classic", "Классика"),
                        }
                    })
                    .text_size(px(12.0))
                    .text_color(move || classic_palette(&st_look_fg).text),
                ),
        )
        // Quick Language toggle button (EN / RU / 中文)
        .child(
            view()
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .bg(move || classic_palette(&st_lang_bg).card)
                .border_1()
                .border_color(move || classic_palette(&st_lang_border).line_2)
                .hover(move |s| {
                    let st = st_lang_hov.clone();
                    s.bg(move || classic_palette(&st).raise_2)
                })
                .active(|s| s.opacity(0.75))
                .on_press(move || {
                    let next = match st_lang_press.lang.get_untracked() {
                        Lang::En => Lang::Ru,
                        Lang::Ru => Lang::ZhCn,
                        Lang::ZhCn => Lang::En,
                    };
                    st_lang_press.set_lang(next);
                })
                .child(dynamic(move || {
                    let p = classic_palette(&st_lang_ico);
                    icons::line_icon("languages", 14.0, p.text_2)
                }))
                .child(
                    text(move || match st_lang_lbl.lang.get() {
                        Lang::En => "EN",
                        Lang::Ru => "RU",
                        Lang::ZhCn => "中文",
                    })
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(move || classic_palette(&st_lang_fg).text),
                ),
        )
}

fn tool_divider(state: AppState) -> impl IntoElement {
    view()
        .w(px(1.0))
        .h(px(20.0))
        .mx_1()
        .bg(move || classic_palette(&state).line_2)
}

fn tool_btn(
    icon_key: &'static str,
    en: &'static str,
    ru: &'static str,
    active: bool,
    state: AppState,
    classic: ClassicState,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    tool_btn_reactive(icon_key, en, ru, move || active, state, classic, on_click)
}

fn tool_btn_reactive(
    icon_key: &'static str,
    en: &'static str,
    ru: &'static str,
    is_active: impl Fn() -> bool + Copy + 'static,
    state: AppState,
    classic: ClassicState,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let st_bg = state.clone();
    let st_hov = state.clone();
    let st_ico = state.clone();
    let st_lbl = state.clone();
    let st_fg = state.clone();
    let cl_lbl = classic.clone();

    view()
        .h(px(30.0))
        .px(px(7.0))
        .rounded(px(6.0))
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .bg(move || {
            let p = classic_palette(&st_bg);
            if is_active() {
                p.raise_3
            } else {
                p.bg_2.opacity(0.0)
            }
        })
        .hover(move |s| {
            let st = st_hov.clone();
            s.bg(move || classic_palette(&st).raise_2)
        })
        .active(|s| s.opacity(0.7))
        .on_press(on_click)
        .child(dynamic(move || {
            let p = classic_palette(&st_ico);
            let on = is_active();
            let c = if on { p.amber } else { p.text_2 };
            icons::icon(icon_key, on, 16.0, c)
        }))
        .child(when(
            move || cl_lbl.toolbar_labels.get(),
            move || {
                let s_l = st_lbl.clone();
                let s_f = st_fg.clone();
                text(move || tr(s_l.lang.get(), en, ru))
                    .text_size(px(12.0))
                    .text_color(move || classic_palette(&s_f).text_2)
            },
        ))
}
