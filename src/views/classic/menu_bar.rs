/*
 * [INPUT]: depends on AppState, ActiveTab, ActiveDialog from crate::state; depends on ClassicState, MenuId, classic_palette, active_hashes, visible_torrents from super; depends on Lang, tr from crate::i18n; depends on Look, ThemeMode, size from crate::theme; depends on icons from crate::icons
 * [OUTPUT]: exports menu_bar(state, classic) and menu_dropdown_overlay(state, classic)
 * [POS]: Classic top title+menu bar (File / Edit / View / Tools / Help) and its clickable dropdown menus
 * [PROTOCOL]: Update this header on change, then check GEMINI.md
 */

use nsh_core::prelude::*;

use crate::{
    i18n::{Lang, tr},
    icons,
    state::{ActiveDialog, ActiveTab, AppState},
    theme::{Look, ThemeMode, size},
};

use super::{ClassicState, MenuId, active_hashes, classic_palette, visible_torrents};

/// Classic frameless top menu bar (`40 px` high) with brand tile and File / Edit / View / Tools / Help triggers.
pub(crate) fn menu_bar(state: AppState, classic: ClassicState) -> impl IntoElement {
    let st_bg = state.clone();
    let st_line = state.clone();
    let st_demo = state.clone();
    let st_demo_c = state.clone();

    view()
        .h(px(size::CLASSIC_TITLE))
        .flex_shrink_0()
        .px_3()
        .flex_row()
        .items_center()
        .justify_between()
        .bg(move || classic_palette(&st_bg).bg_2)
        .border_b_1()
        .border_color(move || classic_palette(&st_line).line)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .mr_2()
                        .child(icons::brand_tile(20.0))
                        .child(
                            text("BoltTorrent")
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD),
                        ),
                )
                .child(menu_trigger(
                    MenuId::File,
                    "File",
                    "Файл",
                    state.clone(),
                    classic.clone(),
                ))
                .child(menu_trigger(
                    MenuId::Edit,
                    "Edit",
                    "Правка",
                    state.clone(),
                    classic.clone(),
                ))
                .child(menu_trigger(
                    MenuId::View,
                    "View",
                    "Вид",
                    state.clone(),
                    classic.clone(),
                ))
                .child(menu_trigger(
                    MenuId::Tools,
                    "Tools",
                    "Инструменты",
                    state.clone(),
                    classic.clone(),
                ))
                .child(menu_trigger(
                    MenuId::Help,
                    "Help",
                    "Справка",
                    state.clone(),
                    classic.clone(),
                )),
        )
        .child(view().flex_1().h_full().window_drag(true))
        .child(
            // Leave room on the right for Windows system caption buttons (3 × 46 px).
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .pr(px(140.0))
                .child(when(
                    move || st_demo.is_demo,
                    move || {
                        let s1 = st_demo_c.clone();
                        let s2 = st_demo_c.clone();
                        let s3 = st_demo_c.clone();
                        view()
                            .px_2()
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(move || classic_palette(&s1).raise_2)
                            .child(
                                text(move || tr(s3.lang.get(), "Demo", "Демо"))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(move || classic_palette(&s2).amber),
                            )
                    },
                )),
        )
}

fn menu_trigger(
    id: MenuId,
    en: &'static str,
    ru: &'static str,
    state: AppState,
    classic: ClassicState,
) -> impl IntoElement {
    let cl_active = classic.clone();
    let cl_bg = classic.clone();
    let cl_hov = classic.clone();
    let cl_press = classic.clone();
    let st_bg = state.clone();
    let st_hov = state.clone();
    let st_fg = state.clone();
    let st_lbl = state.clone();

    view()
        .h(px(26.0))
        .px_2()
        .rounded(px(4.0))
        .flex_row()
        .items_center()
        .bg(move || {
            let p = classic_palette(&st_bg);
            if cl_bg.open_menu.get() == Some(id) {
                p.raise_3
            } else {
                p.bg_2.opacity(0.0)
            }
        })
        .hover(move |s| {
            let st = st_hov.clone();
            let cl = cl_hov.clone();
            s.bg(move || {
                let p = classic_palette(&st);
                if cl.open_menu.get() == Some(id) {
                    p.raise_3
                } else {
                    p.raise_2
                }
            })
        })
        .on_press(move || {
            if cl_press.open_menu.get_untracked() == Some(id) {
                cl_press.open_menu.set(None);
            } else {
                cl_press.open_menu.set(Some(id));
            }
        })
        .child(
            text(move || tr(st_lbl.lang.get(), en, ru))
                .text_size(px(12.5))
                .text_color(move || {
                    let p = classic_palette(&st_fg);
                    if cl_active.open_menu.get() == Some(id) {
                        p.text
                    } else {
                        p.text_2
                    }
                }),
        )
}

/// Overlay rendered at the root of `classic_view` whenever a top menu dropdown is open.
pub(crate) fn menu_dropdown_overlay(state: AppState, classic: ClassicState) -> impl IntoElement {
    let cl_show = classic.clone();
    let cl_close = classic.clone();
    let cl_body = classic.clone();
    let st_body = state.clone();

    when(
        move || cl_show.open_menu.get().is_some(),
        move || {
            let cl_c = cl_close.clone();
            let cl_b = cl_body.clone();
            let st_b = st_body.clone();
            view()
                .absolute()
                .inset_0()
                .on_press(move || cl_c.open_menu.set(None))
                .child(dynamic(move || {
                    let Some(menu) = cl_b.open_menu.get() else {
                        return view().into_element();
                    };
                    let left_px = match menu {
                        MenuId::File => 116.0,
                        MenuId::Edit => 158.0,
                        MenuId::View => 202.0,
                        MenuId::Tools => 250.0,
                        MenuId::Help => 302.0,
                    };
                    let st_panel_bg = st_b.clone();
                    let st_panel_border = st_b.clone();
                    let st_panel_shadow = st_b.clone();

                    view()
                        .absolute()
                        .top(px(size::CLASSIC_TITLE - 2.0))
                        .left(px(left_px))
                        .w(px(236.0))
                        .py_1()
                        .rounded(px(8.0))
                        .bg(move || classic_palette(&st_panel_bg).menu)
                        .border_1()
                        .border_color(move || classic_palette(&st_panel_border).line_2)
                        .shadow(classic_palette(&st_panel_shadow).shadow_sm())
                        .flex_col()
                        .on_press(|| {})
                        .child(build_menu_items(menu, st_b.clone(), cl_b.clone()))
                        .into_element()
                }))
        },
    )
}

fn build_menu_items(menu: MenuId, state: AppState, classic: ClassicState) -> AnyElement {
    match menu {
        MenuId::File => view()
            .flex_col()
            .child(menu_action(
                "file-plus",
                "Add torrent…",
                "Добавить торрент…",
                Some("Ctrl+O"),
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.open_dialog(ActiveDialog::AddTorrent { initial_source: None })
                },
            ))
            .child(menu_action(
                "link",
                "Add links…",
                "Добавить ссылки…",
                None,
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.open_dialog(ActiveDialog::AddLinks)
                },
            ))
            .child(menu_action(
                "square-plus",
                "Create torrent…",
                "Создать торрент…",
                Some("Ctrl+Shift+N"),
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.open_dialog(ActiveDialog::CreateTorrent)
                },
            ))
            .child(menu_sep(state.clone()))
            .child(menu_action(
                "play",
                "Resume all",
                "Возобновить все",
                None,
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.pause_all(None, false)
                },
            ))
            .child(menu_action(
                "pause",
                "Pause all",
                "Приостановить все",
                None,
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.pause_all(None, true)
                },
            ))
            .into_element(),

        MenuId::Edit => view()
            .flex_col()
            .child(menu_action(
                "play",
                "Resume",
                "Возобновить",
                None,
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
            .child(menu_action(
                "pause",
                "Pause",
                "Пауза",
                None,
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
            .child(menu_action(
                "refresh-cw",
                "Recheck",
                "Перепроверить",
                None,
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
            .child(menu_action(
                "trash",
                "Remove…",
                "Удалить…",
                Some("Del"),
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
            .child(menu_sep(state.clone()))
            .child(menu_action(
                "check-check",
                "Select all",
                "Выбрать все",
                Some("Ctrl+A"),
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    let cl = classic.clone();
                    move || {
                        let all: Vec<String> = visible_torrents(&s, &cl)
                            .into_iter()
                            .map(|t| t.info_hash)
                            .collect();
                        if let Some(first) = all.first().cloned() {
                            s.selected_hash.set(Some(first));
                            s.selected_hashes.set(all);
                        }
                    }
                },
            ))
            .into_element(),

        MenuId::View => {
            let cur_look = state.look.get_untracked();
            let cur_theme = state.theme_mode.get_untracked();
            let cur_lang = state.lang.get_untracked();
            view()
                .flex_col()
                .child(menu_check(
                    classic.sidebar_open.get_untracked(),
                    "Sidebar",
                    "Боковая панель",
                    Some("Ctrl+B"),
                    state.clone(),
                    classic.clone(),
                    {
                        let cl = classic.clone();
                        move || cl.sidebar_open.update(|v| *v = !*v)
                    },
                ))
                .child(menu_check(
                    state.details_open.get_untracked(),
                    "Details pane",
                    "Панель подробностей",
                    Some("Ctrl+J"),
                    state.clone(),
                    classic.clone(),
                    {
                        let s = state.clone();
                        move || s.details_open.update(|v| *v = !*v)
                    },
                ))
                .child(menu_check(
                    classic.toolbar_labels.get_untracked(),
                    "Toolbar labels",
                    "Подписи на панели",
                    None,
                    state.clone(),
                    classic.clone(),
                    {
                        let cl = classic.clone();
                        move || cl.toolbar_labels.update(|v| *v = !*v)
                    },
                ))
                .child(menu_sep(state.clone()))
                .child(menu_section_label("Look", "Вид", state.clone()))
                .child(menu_check(
                    cur_look == Look::Tablo,
                    "Tablo",
                    "Табло",
                    None,
                    state.clone(),
                    classic.clone(),
                    {
                        let s = state.clone();
                        move || s.set_look(Look::Tablo)
                    },
                ))
                .child(menu_check(
                    cur_look == Look::Classic,
                    "Classic",
                    "Классика",
                    None,
                    state.clone(),
                    classic.clone(),
                    {
                        let s = state.clone();
                        move || s.set_look(Look::Classic)
                    },
                ))
                .child(menu_action(
                    "layout-template",
                    "How should BoltTorrent look?",
                    "Как будет выглядеть BoltTorrent?",
                    None,
                    state.clone(),
                    classic.clone(),
                    {
                        let s = state.clone();
                        move || s.open_dialog(ActiveDialog::LookPicker)
                    },
                ))
                .child(menu_sep(state.clone()))
                .child(menu_section_label("Theme", "Тема", state.clone()))
                .child(menu_check(
                    cur_theme == ThemeMode::Dark,
                    "Dark",
                    "Тёмная",
                    None,
                    state.clone(),
                    classic.clone(),
                    {
                        let s = state.clone();
                        move || s.set_theme_mode(ThemeMode::Dark)
                    },
                ))
                .child(menu_check(
                    cur_theme == ThemeMode::Light,
                    "Light",
                    "Светлая",
                    None,
                    state.clone(),
                    classic.clone(),
                    {
                        let s = state.clone();
                        move || s.set_theme_mode(ThemeMode::Light)
                    },
                ))
                .child(menu_check(
                    cur_theme == ThemeMode::System,
                    "System",
                    "Системная",
                    None,
                    state.clone(),
                    classic.clone(),
                    {
                        let s = state.clone();
                        move || s.set_theme_mode(ThemeMode::System)
                    },
                ))
                .child(menu_sep(state.clone()))
                .child(menu_section_label("Language", "Язык", state.clone()))
                .child(menu_check_raw(
                    cur_lang == Lang::En,
                    "English",
                    state.clone(),
                    classic.clone(),
                    {
                        let s = state.clone();
                        move || s.set_lang(Lang::En)
                    },
                ))
                .child(menu_check_raw(
                    cur_lang == Lang::Ru,
                    "Русский",
                    state.clone(),
                    classic.clone(),
                    {
                        let s = state.clone();
                        move || s.set_lang(Lang::Ru)
                    },
                ))
                .child(menu_check_raw(
                    cur_lang == Lang::ZhCn,
                    "简体中文",
                    state.clone(),
                    classic.clone(),
                    {
                        let s = state.clone();
                        move || s.set_lang(Lang::ZhCn)
                    },
                ))
                .into_element()
        }

        MenuId::Tools => view()
            .flex_col()
            .child(menu_action(
                "command",
                "Command Palette",
                "Палитра команд",
                Some("Ctrl+P"),
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.palette_open.set(true)
                },
            ))
            .child(menu_action(
                "heart-pulse",
                "Air health",
                "Здоровье Эфира",
                None,
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.open_dialog(ActiveDialog::Health)
                },
            ))
            .child(menu_action(
                "gauge",
                "Limits",
                "Ограничения",
                None,
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.open_dialog(ActiveDialog::SpeedLimits)
                },
            ))
            .child(menu_sep(state.clone()))
            .child(menu_action(
                "search",
                "Search",
                "Поиск",
                Some("Ctrl+K"),
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.active_tab.set(ActiveTab::Search)
                },
            ))
            .child(menu_action(
                "rss",
                "RSS",
                "RSS",
                Some("Ctrl+R"),
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.active_tab.set(ActiveTab::Rss)
                },
            ))
            .child(menu_action(
                "chart-column",
                "Stats",
                "Статистика",
                Some("Ctrl+3"),
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.active_tab.set(ActiveTab::Stats)
                },
            ))
            .child(menu_action(
                "trophy",
                "Achievements",
                "Награды",
                None,
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.active_tab.set(ActiveTab::Achievements)
                },
            ))
            .child(menu_sep(state.clone()))
            .child(menu_action(
                "settings",
                "Settings",
                "Настройки",
                Some("Ctrl+,"),
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.active_tab.set(ActiveTab::Settings)
                },
            ))
            .into_element(),

        MenuId::Help => view()
            .flex_col()
            .child(menu_action(
                "info",
                "About",
                "О программе",
                None,
                state.clone(),
                classic.clone(),
                {
                    let s = state.clone();
                    move || s.open_dialog(ActiveDialog::About)
                },
            ))
            .into_element(),
    }
}

fn menu_sep(state: AppState) -> impl IntoElement {
    view()
        .h(px(1.0))
        .my_1()
        .mx_2()
        .bg(move || classic_palette(&state).line)
}

fn menu_section_label(en: &'static str, ru: &'static str, state: AppState) -> impl IntoElement {
    let st_c = state.clone();
    view().px_3().py(px(3.0)).child(
        text(move || tr(state.lang.get(), en, ru))
            .text_size(px(10.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(move || classic_palette(&st_c).text_3),
    )
}

fn menu_action(
    icon_key: &'static str,
    en: &'static str,
    ru: &'static str,
    shortcut: Option<&'static str>,
    state: AppState,
    classic: ClassicState,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let p = classic_palette(&state);
    let st_hov = state.clone();
    let st_lbl = state.clone();
    let st_fg = state.clone();
    let st_sc = state.clone();

    view()
        .mx_1()
        .px_2()
        .h(px(28.0))
        .rounded(px(5.0))
        .flex_row()
        .items_center()
        .gap_2()
        .hover(move |s| {
            let st = st_hov.clone();
            s.bg(move || classic_palette(&st).raise_2)
        })
        .on_press(move || {
            classic.open_menu.set(None);
            on_click();
        })
        .child(icons::line_icon(icon_key, 14.0, p.text_2))
        .child(
            text(move || tr(st_lbl.lang.get(), en, ru))
                .flex_1()
                .number_of_lines(1)
                .text_size(px(12.5))
                .text_color(move || classic_palette(&st_fg).text),
        )
        .children(shortcut.map(move |sc| {
            text(sc)
                .text_size(px(11.0))
                .text_color(move || classic_palette(&st_sc).text_3)
        }))
}

fn menu_check(
    checked: bool,
    en: &'static str,
    ru: &'static str,
    shortcut: Option<&'static str>,
    state: AppState,
    classic: ClassicState,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let p = classic_palette(&state);
    let st_hov = state.clone();
    let st_lbl = state.clone();
    let st_fg = state.clone();
    let st_sc = state.clone();

    view()
        .mx_1()
        .px_2()
        .h(px(28.0))
        .rounded(px(5.0))
        .flex_row()
        .items_center()
        .gap_2()
        .hover(move |s| {
            let st = st_hov.clone();
            s.bg(move || classic_palette(&st).raise_2)
        })
        .on_press(move || {
            classic.open_menu.set(None);
            on_click();
        })
        .child(view().w(px(14.0)).h(px(14.0)).flex_row().items_center().justify_center().children(
            checked.then(|| icons::line_icon("check", 12.0, p.select)),
        ))
        .child(
            text(move || tr(st_lbl.lang.get(), en, ru))
                .flex_1()
                .number_of_lines(1)
                .text_size(px(12.5))
                .text_color(move || classic_palette(&st_fg).text),
        )
        .children(shortcut.map(move |sc| {
            text(sc)
                .text_size(px(11.0))
                .text_color(move || classic_palette(&st_sc).text_3)
        }))
}

fn menu_check_raw(
    checked: bool,
    label: &'static str,
    state: AppState,
    classic: ClassicState,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let p = classic_palette(&state);
    let st_hov = state.clone();
    let st_fg = state.clone();

    view()
        .mx_1()
        .px_2()
        .h(px(28.0))
        .rounded(px(5.0))
        .flex_row()
        .items_center()
        .gap_2()
        .hover(move |s| {
            let st = st_hov.clone();
            s.bg(move || classic_palette(&st).raise_2)
        })
        .on_press(move || {
            classic.open_menu.set(None);
            on_click();
        })
        .child(view().w(px(14.0)).h(px(14.0)).flex_row().items_center().justify_center().children(
            checked.then(|| icons::line_icon("check", 12.0, p.select)),
        ))
        .child(
            text(label)
                .flex_1()
                .number_of_lines(1)
                .text_size(px(12.5))
                .text_color(move || classic_palette(&st_fg).text),
        )
}
