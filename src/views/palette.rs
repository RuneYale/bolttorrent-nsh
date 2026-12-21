//! Floating `Ctrl+P` Command Palette with live search filtering across navigation tabs,
//! actions, Look/Theme/Language switchers, and torrents from the live `Snapshot`.

use nsh_base::input;
use nsh_core::prelude::*;

use crate::{
    api::Kind,
    i18n::{Lang, tr},
    icons, present,
    state::{ActiveDialog, ActiveTab, AppState},
    theme::{self, Look, Palette, ThemeMode},
};

fn current_palette(state: &AppState) -> Palette {
    let look = state.look.get();
    let d = match state.theme_mode.get() {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => dark(),
    };
    let preset = state.preset.get();
    let t = theme::tokens(look, d, preset.as_deref());
    Palette::of(&t, d, Kind::Intake, false, look, None)
}

#[derive(Clone)]
enum PaletteAction {
    Nav(ActiveTab),
    OpenDialog(ActiveDialog),
    PauseAll,
    ResumeAll,
    SetLook(Look),
    SetTheme(ThemeMode),
    SetLang(Lang),
    SelectTorrent(String),
}

#[derive(Clone)]
struct PaletteItem {
    group: String,
    label: String,
    subtitle: String,
    icon_key: &'static str,
    action: PaletteAction,
}

impl PaletteAction {
    fn execute(self, state: &AppState) {
        state.palette_open.set(false);
        match self {
            PaletteAction::Nav(tab) => state.active_tab.set(tab),
            PaletteAction::OpenDialog(dialog) => state.open_dialog(dialog),
            PaletteAction::PauseAll => state.pause_all(None, true),
            PaletteAction::ResumeAll => state.pause_all(None, false),
            PaletteAction::SetLook(look) => state.set_look(look),
            PaletteAction::SetTheme(mode) => state.set_theme_mode(mode),
            PaletteAction::SetLang(lang) => state.set_lang(lang),
            PaletteAction::SelectTorrent(hash) => {
                state.active_tab.set(ActiveTab::Torrents);
                state.select_torrent(Some(hash));
            }
        }
    }
}

fn build_items(state: &AppState, query: &str) -> Vec<PaletteItem> {
    let lang = state.lang.get();
    let q = query.trim().to_lowercase();

    let nav_group = tr(lang, "View", "Вид").to_owned();
    let act_group = tr(lang, "Tools", "Инструменты").to_owned();
    let look_group = tr(lang, "Look", "Оформление").to_owned();
    let theme_group = tr(lang, "Theme", "Тема").to_owned();
    let lang_group = tr(lang, "Language", "Язык").to_owned();
    let tor_group = tr(lang, "Torrents", "Торренты").to_owned();

    let mut all = vec![
        // Navigation tabs
        PaletteItem {
            group: nav_group.clone(),
            label: tr(lang, "Torrents", "Торренты").to_owned(),
            subtitle: "Torrents".to_owned(),
            icon_key: "layers",
            action: PaletteAction::Nav(ActiveTab::Torrents),
        },
        PaletteItem {
            group: nav_group.clone(),
            label: tr(lang, "Air", "Эфир").to_owned(),
            subtitle: "Air".to_owned(),
            icon_key: "radio-tower",
            action: PaletteAction::Nav(ActiveTab::Air),
        },
        PaletteItem {
            group: nav_group.clone(),
            label: tr(lang, "Downloads", "Загрузки").to_owned(),
            subtitle: "Downloads".to_owned(),
            icon_key: "download",
            action: PaletteAction::Nav(ActiveTab::Downloads),
        },
        PaletteItem {
            group: nav_group.clone(),
            label: tr(lang, "Stats", "Статистика").to_owned(),
            subtitle: "Stats".to_owned(),
            icon_key: "chart-column",
            action: PaletteAction::Nav(ActiveTab::Stats),
        },
        PaletteItem {
            group: nav_group.clone(),
            label: tr(lang, "RSS", "RSS").to_owned(),
            subtitle: "RSS".to_owned(),
            icon_key: "rss",
            action: PaletteAction::Nav(ActiveTab::Rss),
        },
        PaletteItem {
            group: nav_group.clone(),
            label: tr(lang, "Search", "Поиск").to_owned(),
            subtitle: "Search".to_owned(),
            icon_key: "search",
            action: PaletteAction::Nav(ActiveTab::Search),
        },
        PaletteItem {
            group: nav_group.clone(),
            label: tr(lang, "Achievements", "Награды").to_owned(),
            subtitle: "Achievements".to_owned(),
            icon_key: "trophy",
            action: PaletteAction::Nav(ActiveTab::Achievements),
        },
        PaletteItem {
            group: nav_group,
            label: tr(lang, "Settings", "Настройки").to_owned(),
            subtitle: "Settings".to_owned(),
            icon_key: "settings",
            action: PaletteAction::Nav(ActiveTab::Settings),
        },
        // Actions
        PaletteItem {
            group: act_group.clone(),
            label: tr(lang, "Add torrent", "Добавить торрент").to_owned(),
            subtitle: "Add torrent".to_owned(),
            icon_key: "plus",
            action: PaletteAction::OpenDialog(ActiveDialog::AddTorrent {
                initial_source: None,
            }),
        },
        PaletteItem {
            group: act_group.clone(),
            label: tr(lang, "Add links", "Добавить ссылки").to_owned(),
            subtitle: "Add links".to_owned(),
            icon_key: "link",
            action: PaletteAction::OpenDialog(ActiveDialog::AddLinks),
        },
        PaletteItem {
            group: act_group.clone(),
            label: tr(lang, "Create torrent", "Создать торрент").to_owned(),
            subtitle: "Create torrent".to_owned(),
            icon_key: "file-plus",
            action: PaletteAction::OpenDialog(ActiveDialog::CreateTorrent),
        },
        PaletteItem {
            group: act_group.clone(),
            label: tr(lang, "Pause all", "Приостановить все").to_owned(),
            subtitle: "Pause all".to_owned(),
            icon_key: "pause",
            action: PaletteAction::PauseAll,
        },
        PaletteItem {
            group: act_group.clone(),
            label: tr(lang, "Resume all", "Продолжить все").to_owned(),
            subtitle: "Resume all".to_owned(),
            icon_key: "play",
            action: PaletteAction::ResumeAll,
        },
        PaletteItem {
            group: act_group.clone(),
            label: tr(lang, "Speed", "Скорость").to_owned(),
            subtitle: "Speed limits".to_owned(),
            icon_key: "gauge",
            action: PaletteAction::OpenDialog(ActiveDialog::SpeedLimits),
        },
        PaletteItem {
            group: act_group.clone(),
            label: tr(lang, "Air health", "Состояние Эфира").to_owned(),
            subtitle: "Health".to_owned(),
            icon_key: "heart-pulse",
            action: PaletteAction::OpenDialog(ActiveDialog::Health),
        },
        PaletteItem {
            group: act_group,
            label: tr(lang, "About", "О программе").to_owned(),
            subtitle: "About".to_owned(),
            icon_key: "info",
            action: PaletteAction::OpenDialog(ActiveDialog::About),
        },
        // Look switcher
        PaletteItem {
            group: look_group.clone(),
            label: tr(lang, "Tablo", "Табло").to_owned(),
            subtitle: "Look · Tablo".to_owned(),
            icon_key: "layout-dashboard",
            action: PaletteAction::SetLook(Look::Tablo),
        },
        PaletteItem {
            group: look_group,
            label: tr(lang, "Classic", "Классика").to_owned(),
            subtitle: "Look · Classic".to_owned(),
            icon_key: "table-2",
            action: PaletteAction::SetLook(Look::Classic),
        },
        // Theme switcher
        PaletteItem {
            group: theme_group.clone(),
            label: tr(lang, "Dark", "Тёмная").to_owned(),
            subtitle: "Theme · Dark".to_owned(),
            icon_key: "moon",
            action: PaletteAction::SetTheme(ThemeMode::Dark),
        },
        PaletteItem {
            group: theme_group.clone(),
            label: tr(lang, "Light", "Светлая").to_owned(),
            subtitle: "Theme · Light".to_owned(),
            icon_key: "sun",
            action: PaletteAction::SetTheme(ThemeMode::Light),
        },
        PaletteItem {
            group: theme_group,
            label: tr(lang, "System", "Системная").to_owned(),
            subtitle: "Theme · System".to_owned(),
            icon_key: "sun-moon",
            action: PaletteAction::SetTheme(ThemeMode::System),
        },
        // Language switcher
        PaletteItem {
            group: lang_group.clone(),
            label: "English".to_owned(),
            subtitle: "Language · en".to_owned(),
            icon_key: "languages",
            action: PaletteAction::SetLang(Lang::En),
        },
        PaletteItem {
            group: lang_group.clone(),
            label: "Русский".to_owned(),
            subtitle: "Language · ru".to_owned(),
            icon_key: "languages",
            action: PaletteAction::SetLang(Lang::Ru),
        },
        PaletteItem {
            group: lang_group,
            label: "简体中文".to_owned(),
            subtitle: "Language · zh-CN".to_owned(),
            icon_key: "languages",
            action: PaletteAction::SetLang(Lang::ZhCn),
        },
    ];

    // Matching torrents from Snapshot
    if let Some(snap) = state.snapshot.get() {
        for t in snap.torrents.iter() {
            let word = present::state_word_in(lang, t);
            all.push(PaletteItem {
                group: tor_group.clone(),
                label: t.name.clone(),
                subtitle: word.to_owned(),
                icon_key: present::state_icon(t).0,
                action: PaletteAction::SelectTorrent(t.info_hash.clone()),
            });
        }
    }

    if q.is_empty() {
        all.truncate(30);
        return all;
    }

    all.into_iter()
        .filter(|item| {
            item.label.to_lowercase().contains(&q)
                || item.subtitle.to_lowercase().contains(&q)
                || item.group.to_lowercase().contains(&q)
        })
        .take(30)
        .collect()
}

/// Renders the floating `Ctrl+P` Command Palette overlay when `state.palette_open` is true.
pub fn command_palette(state: AppState) -> impl IntoElement {
    let st_esc = state.clone();
    on_key("Escape", move |_| {
        if st_esc.palette_open.get_untracked() {
            st_esc.palette_open.set(false);
        }
    });

    let st_vis = state.clone();
    when(
        move || st_vis.palette_open.get(),
        move || palette_shell(state.clone()),
    )
}

fn palette_shell(state: AppState) -> impl IntoElement {
    let query_sig = signal(String::new());
    let st_smoke = state.clone();
    let st_close = state.clone();
    let st_card_bg = state.clone();
    let st_card_border = state.clone();
    let st_input_border = state.clone();
    let st_input_color = state.clone();
    let st_input_icon = state.clone();
    let st_placeholder = state.clone();
    let st_submit = state.clone();
    let st_list = state.clone();

    view()
        .absolute()
        .inset_0()
        .items_center()
        .justify_start()
        .pt(px(72.0))
        // Backdrop sibling
        .child(
            view()
                .absolute()
                .inset_0()
                .bg(move || current_palette(&st_smoke).smoke)
                .on_press(move || st_close.palette_open.set(false)),
        )
        // Floating palette card
        .child(
            view()
                .relative()
                .w(px(540.0))
                .max_h(px(440.0))
                .flex_col()
                .rounded(px(12.0))
                .bg(move || current_palette(&st_card_bg).menu)
                .border_1()
                .border_color(move || current_palette(&st_card_border).line_2)
                .shadow_xl()
                .overflow_hidden()
                // Search bar
                .child(
                    view()
                        .px_3()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .border_b_1()
                        .border_color(move || current_palette(&st_input_border).line)
                        .child(dynamic(move || {
                            let p = current_palette(&st_input_icon);
                            icons::line_icon("search", icons::M, p.text_3)
                        }))
                        .child(
                            input()
                                .auto_focus(true)
                                .value(move || query_sig.get())
                                .on_change(move |v: &str| query_sig.set(v.to_owned()))
                                .on_submit(move |v: &str| {
                                    let items = untracked(|| build_items(&st_submit, v));
                                    if let Some(first) = items.into_iter().next() {
                                        first.action.execute(&st_submit);
                                    }
                                })
                                .placeholder(move || {
                                    tr(
                                        st_placeholder.lang.get(),
                                        "Command Palette",
                                        "Палитра команд",
                                    )
                                    .to_owned()
                                })
                                .flex_1()
                                .py_1()
                                .text_size(px(13.5))
                                .text_color(move || current_palette(&st_input_color).text),
                        ),
                )
                // Filtered results list
                .child(scroll().flex_1().child(dynamic(move || {
                    let p = current_palette(&st_list);
                    let q = query_sig.get();
                    let items = build_items(&st_list, &q);

                    if items.is_empty() {
                        return view()
                            .py_6()
                            .items_center()
                            .justify_center()
                            .child(
                                text("—")
                                    .text_size(px(12.5))
                                    .text_color(p.text_3),
                            )
                            .into_element();
                    }

                    let mut list = view().p_2().flex_col().gap(px(2.0));
                    for item in items {
                        let st_exec = st_list.clone();
                        let action = item.action;
                        let hov = p.raise_2;
                        list = list.child(
                            view()
                                .px_3()
                                .py_2()
                                .rounded(px(6.0))
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .hover(move |s| s.bg(hov))
                                .active(|s| s.opacity(0.75))
                                .on_press(move || action.clone().execute(&st_exec))
                                .child(
                                    view()
                                        .flex_1()
                                        .min_w_0()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(icons::line_icon(item.icon_key, icons::M, p.text_2))
                                        .child(
                                            text(item.label)
                                                .flex_1()
                                                .min_w_0()
                                                .text_size(px(12.5))
                                                .text_color(p.text)
                                                .number_of_lines(1),
                                        ),
                                )
                                .child(
                                    text(item.group)
                                        .text_size(px(10.5))
                                        .text_color(p.text_3),
                                ),
                        );
                    }
                    list.into_element()
                }))),
        )
}
