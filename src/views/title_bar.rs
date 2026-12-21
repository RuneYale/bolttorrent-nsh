//! Custom frameless Title Bar (`44 px`) for BoltTorrent's Tablo look.
//!
//! Renders the brand mark, top-level navigation tabs, draggable window region, Air VPN status
//! pill, quick Add Torrent & Command Palette buttons, language / theme / look toggles, and
//! reserves right-hand space for Windows system caption controls (`TitleBarControls::System`).

use nsh_core::prelude::*;

use crate::{
    api::{Kind, Link},
    i18n::{Lang, tr},
    icons,
    state::{ActiveDialog, ActiveTab, AppState},
    theme::{self, Look, Palette, ThemeMode},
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

const NAV_TABS: &[(ActiveTab, &str, &str, &str)] = &[
    (ActiveTab::Torrents, "arrow-up-down", "Torrents", "Торренты"),
    (ActiveTab::Air, "radio-tower", "Air", "Эфир"),
    (ActiveTab::Downloads, "inbox", "Downloads", "Загрузки"),
    (ActiveTab::Stats, "chart-column", "Stats", "Статистика"),
    (ActiveTab::Rss, "rss", "RSS", "RSS"),
    (ActiveTab::Search, "search", "Search", "Поиск"),
    (ActiveTab::Achievements, "trophy", "Achievements", "Награды"),
    (ActiveTab::Settings, "settings", "Settings", "Настройки"),
];

/// Renders the custom frameless 44px Title Bar.
pub fn title_bar(state: AppState) -> impl IntoElement {
    let st_bg = state.clone();
    let st_border = state.clone();
    let st_brand = state.clone();
    let st_nav = state.clone();
    let st_right = state.clone();

    view()
        .h(px(theme::size::TITLE_BAR))
        .w_full()
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .px_3()
        .gap_2()
        .bg(move || palette(&st_bg).bg)
        .border_b_1()
        .border_color(move || palette(&st_border).line)
        // Brand mark (draggable)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .pr_2()
                .window_drag(true)
                .child(dynamic(move || {
                    let p = palette(&st_brand);
                    icons::brand_name(12.5, p.text, p.k)
                })),
        )
        // Primary navigation tabs
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(dynamic(move || {
                    let p = palette(&st_nav);
                    let l = st_nav.lang.get();
                    let active = st_nav.active_tab.get();
                    let mut row = view().flex_row().items_center().gap(px(2.0));
                    for &(tab, icon_key, en, ru) in NAV_TABS {
                        let is_active = active == tab;
                        let st_click = st_nav.clone();
                        let bg = if is_active { p.raise_3 } else { transparent_black() };
                        let fg = if is_active { p.text } else { p.text_2 };
                        let ic = if is_active { p.k } else { p.text_3 };
                        row = row.child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(5.0))
                                .px(px(8.0))
                                .h(px(28.0))
                                .rounded(px(6.0))
                                .bg(bg)
                                .hover(move |s| s.bg(p.raise_2))
                                .active(|s| s.opacity(0.8))
                                .cursor(Cursor::Pointer)
                                .on_press(move || st_click.active_tab.set(tab))
                                .child(icons::icon(icon_key, is_active, icons::S, ic))
                                .child(
                                    text(tr(l, en, ru))
                                        .text_size(px(12.0))
                                        .font_weight(if is_active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(fg),
                                ),
                        );
                    }
                    row
                })),
        )
        // Empty flexible drag area
        .child(view().flex_1().h_full().window_drag(true))
        // Right utility controls + room for Windows system caption buttons (140px)
        .child(dynamic(move || {
            let p = palette(&st_right);
            let l = st_right.lang.get();
            let snap = st_right.snapshot.get();
            let is_dark = st_right.theme_mode.get().is_dark(dark());
            let look = st_right.look.get();

            let (vpn_color, vpn_label) = match snap.as_ref().map(|s| &s.link) {
                Some(Link::Up { adapter, .. }) => (p.green, adapter.clone()),
                Some(Link::Waiting { adapter, .. }) => (p.amber, adapter.clone()),
                Some(Link::Starting { adapter, .. }) => (p.text_3, adapter.clone()),
                None => (p.text_3, "VPN".to_owned()),
            };

            let st_health = st_right.clone();
            let st_add = st_right.clone();
            let st_pal = st_right.clone();
            let st_lang = st_right.clone();
            let st_theme = st_right.clone();
            let st_look = st_right.clone();

            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .pr(px(138.0))
                // Air VPN pill
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .px(px(8.0))
                        .h(px(26.0))
                        .rounded(px(999.0))
                        .bg(p.raise_2)
                        .border_1()
                        .border_color(p.line)
                        .hover(move |s| s.bg(p.raise_3))
                        .cursor(Cursor::Pointer)
                        .on_press(move || st_health.open_dialog(ActiveDialog::Health))
                        .child(
                            view()
                                .w(px(6.0))
                                .h(px(6.0))
                                .rounded(px(999.0))
                                .bg(vpn_color),
                        )
                        .child(
                            text(vpn_label)
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text_2),
                        ),
                )
                // Primary "+ Add" button
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(9.0))
                        .h(px(26.0))
                        .rounded(px(6.0))
                        .bg(p.k)
                        .hover(|s| s.opacity(0.9))
                        .active(|s| s.opacity(0.8))
                        .cursor(Cursor::Pointer)
                        .on_press(move || {
                            st_add.open_dialog(ActiveDialog::AddTorrent {
                                initial_source: None,
                            })
                        })
                        .child(icons::line_icon("plus", icons::S, p.k_ink))
                        .child(
                            text(tr(l, "Add", "Добавить"))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.k_ink),
                        ),
                )
                // Command palette trigger (Ctrl+P)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(7.0))
                        .h(px(26.0))
                        .rounded(px(6.0))
                        .bg(p.raise)
                        .border_1()
                        .border_color(p.line)
                        .hover(move |s| s.bg(p.raise_2))
                        .cursor(Cursor::Pointer)
                        .on_press(move || st_pal.palette_open.update(|v| *v = !*v))
                        .child(icons::line_icon("command", icons::S, p.text_2))
                        .child(text("Ctrl+P").text_size(px(10.5)).text_color(p.text_3)),
                )
                // Language pill (EN / RU / 中文)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .px(px(7.0))
                        .h(px(26.0))
                        .rounded(px(6.0))
                        .bg(p.raise)
                        .border_1()
                        .border_color(p.line)
                        .hover(move |s| s.bg(p.raise_2))
                        .cursor(Cursor::Pointer)
                        .on_press(move || {
                            let next = match st_lang.lang.get_untracked() {
                                Lang::ZhCn => Lang::En,
                                Lang::En => Lang::Ru,
                                Lang::Ru => Lang::ZhCn,
                            };
                            st_lang.set_lang(next);
                        })
                        .child(
                            text(match l {
                                Lang::En => "EN",
                                Lang::Ru => "RU",
                                Lang::ZhCn => "中文",
                            })
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_2),
                        ),
                )
                // Look switcher (Tablo / Classic)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(7.0))
                        .h(px(26.0))
                        .rounded(px(6.0))
                        .bg(p.raise)
                        .border_1()
                        .border_color(p.line)
                        .hover(move |s| s.bg(p.raise_2))
                        .cursor(Cursor::Pointer)
                        .on_press(move || {
                            let next = match st_look.look.get_untracked() {
                                Look::Tablo => Look::Classic,
                                Look::Classic => Look::Tablo,
                            };
                            st_look.set_look(next);
                        })
                        .child(icons::line_icon(
                            if look == Look::Tablo {
                                "layout-dashboard"
                            } else {
                                "layout-list"
                            },
                            icons::S,
                            p.text_2,
                        ))
                        .child(
                            text(match look {
                                Look::Tablo => tr(l, "Tablo", "Табло"),
                                Look::Classic => tr(l, "Classic", "Классика"),
                            })
                            .text_size(px(11.0))
                            .text_color(p.text_2),
                        ),
                )
                // Light / Dark theme toggle
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .w(px(26.0))
                        .h(px(26.0))
                        .rounded(px(6.0))
                        .bg(p.raise)
                        .border_1()
                        .border_color(p.line)
                        .hover(move |s| s.bg(p.raise_2))
                        .cursor(Cursor::Pointer)
                        .on_press(move || {
                            let next = if is_dark {
                                ThemeMode::Light
                            } else {
                                ThemeMode::Dark
                            };
                            st_theme.set_theme_mode(next);
                        })
                        .child(icons::line_icon(
                            if is_dark { "sun" } else { "moon" },
                            icons::S,
                            p.text_2,
                        )),
                )
        }))
}
