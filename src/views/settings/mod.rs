//! Settings screen: left section rail with live search + right scrollable section content.

pub mod sections;

use nsh_base::input;
use nsh_core::prelude::*;

use crate::{
    api::Kind,
    i18n::{Lang, tr},
    state::{AppState, SettingsSection},
    theme::{self, Palette},
};

const ALL_SECTIONS: &[(SettingsSection, &str, &str)] = &[
    (SettingsSection::General, "General", "Общие"),
    (SettingsSection::Appearance, "Appearance", "Внешний вид"),
    (SettingsSection::Downloads, "Downloads", "Загрузки"),
    (SettingsSection::Air, "Air", "Эфир"),
    (SettingsSection::Speed, "Speed", "Скорость"),
    (SettingsSection::Connection, "Connection", "Соединение"),
    (SettingsSection::BitTorrent, "BitTorrent", "BitTorrent"),
    (SettingsSection::Categories, "Categories", "Категории"),
    (SettingsSection::Rss, "RSS", "RSS"),
    (SettingsSection::Search, "Search", "Поиск"),
    (SettingsSection::WebUi, "Web UI", "Веб-интерфейс"),
    (SettingsSection::Alerts, "Notifications", "Уведомления"),
    (SettingsSection::Logs, "Logs", "Журнал"),
    (SettingsSection::About, "About", "О программе"),
];

pub(crate) fn palette_of(state: &AppState) -> Palette {
    let look = state.look.get();
    let d = state.theme_mode.get().is_dark(dark());
    let preset = state.preset.get();
    let t = theme::tokens(look, d, preset.as_deref());
    Palette::of(&t, d, Kind::Intake, false, look, None)
}

pub(crate) fn section_label(lang: Lang, sec: SettingsSection) -> &'static str {
    for &(s, en, ru) in ALL_SECTIONS {
        if s == sec {
            return tr(lang, en, ru);
        }
    }
    tr(lang, "General", "Общие")
}

/// Full Settings view with searchable left sidebar and scrollable content pane.
pub fn settings_view(state: AppState) -> impl IntoElement {
    let query = signal(String::new());
    let st_rail = state.clone();
    let st_body = state.clone();
    let st_div = state.clone();

    view()
        .flex_1()
        .flex_row()
        .overflow_hidden()
        // Left section sidebar
        .child(
            view()
                .w(px(228.0))
                .flex_col()
                .p_3()
                .gap_2()
                .border_r_1()
                .border_color(move || palette_of(&st_div).line)
                .bg(move || palette_of(&st_rail).bg_2)
                .child(search_box(state.clone(), query))
                .child(
                    scroll()
                        .flex_1()
                        .child(section_list(state.clone(), query)),
                ),
        )
        // Right scrollable section pane
        .child(
            scroll().flex_1().child(
                view()
                    .flex_col()
                    .p_6()
                    .gap_4()
                    .max_w(px(760.0))
                    .child(dynamic(move || {
                        let sec = st_body.settings_section.get();
                        sections::render_section(st_body.clone(), sec).into_element()
                    })),
            ),
        )
}

fn search_box(state: AppState, query: Signal<String>) -> impl IntoElement {
    let st_bg = state.clone();
    let st_border = state.clone();
    let st_fg = state.clone();
    let st_ph = state.clone();

    view()
        .h(px(32.0))
        .px_2()
        .rounded(px(6.0))
        .border_1()
        .border_color(move || palette_of(&st_border).line_2)
        .bg(move || palette_of(&st_bg).raise)
        .justify_center()
        .child(
            input()
                .flex_1()
                .text_size(px(13.0))
                .text_color(move || palette_of(&st_fg).text)
                .placeholder(move || {
                    tr(st_ph.lang.get(), "Search settings", "Поиск в настройках").to_owned()
                })
                .value(move || query.get())
                .on_change(move |text: &str| query.set(text.to_owned())),
        )
}

fn section_list(state: AppState, query: Signal<String>) -> impl IntoElement {
    let st_list = state.clone();
    view().flex_col().gap_1().child(dynamic(move || {
        let q = query.get().trim().to_ascii_lowercase();
        let lang = st_list.lang.get();
        let active = st_list.settings_section.get();
        let pal = palette_of(&st_list);

        let mut col = view().flex_col().gap_1();
        for &(sec, en, ru) in ALL_SECTIONS {
            let label = tr(lang, en, ru);
            if !q.is_empty()
                && !label.to_ascii_lowercase().contains(&q)
                && !en.to_ascii_lowercase().contains(&q)
            {
                continue;
            }
            let selected = sec == active;
            let st_click = st_list.clone();
            let row_bg = if selected { pal.sel } else { pal.bg_2.opacity(0.0) };
            let row_fg = if selected { pal.text } else { pal.text_2 };

            col = col.child(
                view()
                    .h(px(32.0))
                    .px_3()
                    .rounded(px(6.0))
                    .flex_row()
                    .items_center()
                    .bg(row_bg)
                    .hover(move |s| s.bg(pal.raise_2))
                    .on_press(move || st_click.settings_section.set(sec))
                    .child(
                        text(label)
                            .text_size(px(13.0))
                            .font_weight(if selected {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(row_fg),
                    ),
            );
        }
        col.into_element()
    }))
}
