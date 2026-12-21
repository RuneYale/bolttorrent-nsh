//! Torrent Details panel: header with quick actions, tab strip, and active tab body.
//!
//! Supports both Tablo right-docked inspector (`docked_bottom = false`) and Classic
//! bottom-docked pane (`docked_bottom = true`).

mod tabs;

use nsh_core::prelude::*;

use crate::{
    api::{Kind, StateName, Torrent},
    i18n::{Lang, tr},
    icons, present,
    state::{ActiveDialog, AppState, DetailsTab},
    theme::{self, Palette, ThemeMode},
};

pub(crate) fn current_palette(state: &AppState) -> Palette {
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

pub(crate) fn selected_torrent(state: &AppState) -> Option<Torrent> {
    let hash = state.selected_hash.get()?;
    let snap = state.snapshot.get()?;
    snap.torrents.iter().find(|t| t.info_hash == hash).cloned()
}

fn tab_label(tab: DetailsTab, lang: Lang) -> &'static str {
    match tab {
        DetailsTab::Overview => tr(lang, "Overview", "Обзор"),
        DetailsTab::Files => tr(lang, "Files", "Файлы"),
        DetailsTab::Peers => tr(lang, "Peers", "Пиры"),
        DetailsTab::Trackers => tr(lang, "Trackers", "Трекеры"),
        DetailsTab::Pieces => tr(lang, "Pieces", "Части"),
        DetailsTab::Options => tr(lang, "Options", "Параметры"),
        DetailsTab::Journal => tr(lang, "Journal", "Журнал"),
        DetailsTab::Sources => tr(lang, "Sources", "Источники"),
    }
}

const VISIBLE_TABS: [DetailsTab; 7] = [
    DetailsTab::Overview,
    DetailsTab::Files,
    DetailsTab::Peers,
    DetailsTab::Trackers,
    DetailsTab::Pieces,
    DetailsTab::Options,
    DetailsTab::Journal,
];

/// Renders the torrent Details panel when `state.details_open` is true and a torrent is selected.
pub fn details_panel(state: AppState, docked_bottom: bool) -> impl IntoElement {
    let st_vis = state.clone();
    when(
        move || st_vis.details_open.get() && st_vis.selected_hash.get().is_some(),
        move || panel_shell(state.clone(), docked_bottom),
    )
}

fn panel_shell(state: AppState, docked_bottom: bool) -> impl IntoElement {
    let st_bg = state.clone();
    let st_border = state.clone();
    let st_header = state.clone();
    let st_strip = state.clone();
    let st_body = state.clone();

    let base = view()
        .flex_col()
        .flex_shrink_0()
        .bg(move || current_palette(&st_bg).surface)
        .border_color(move || current_palette(&st_border).line);

    let sized = if docked_bottom {
        base.w_full()
            .h(px(theme::size::CLASSIC_PANE_H))
            .border_t_1()
    } else {
        base.w(px(theme::size::INSPECTOR_W))
            .h_full()
            .border_l_1()
    };

    sized
        .child(panel_header(st_header))
        .child(tab_strip(st_strip))
        .child(tabs::tab_body(st_body, docked_bottom))
}

fn panel_header(state: AppState) -> impl IntoElement {
    let st_border = state.clone();
    let st_name = state.clone();
    let st_name_color = state.clone();
    let st_badge = state.clone();
    let st_actions = state.clone();

    view()
        .px_3()
        .py_2()
        .flex_col()
        .gap_2()
        .border_b_1()
        .border_color(move || current_palette(&st_border).line)
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    view()
                        .flex_1()
                        .min_w_0()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            text(move || {
                                selected_torrent(&st_name)
                                    .map(|t| t.name)
                                    .unwrap_or_default()
                            })
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(move || current_palette(&st_name_color).text)
                            .number_of_lines(1),
                        ),
                )
                .child(close_button(state.clone())),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(state_badge(st_badge))
                .child(quick_actions(st_actions)),
        )
}

fn close_button(state: AppState) -> impl IntoElement {
    let st_icon = state.clone();
    let st_hov = state.clone();
    let st_click = state.clone();

    view()
        .w(px(24.0))
        .h(px(24.0))
        .rounded(px(6.0))
        .items_center()
        .justify_center()
        .hover(move |s| s.bg(move || current_palette(&st_hov).raise_2))
        .active(|s| s.opacity(0.7))
        .on_press(move || st_click.details_open.set(false))
        .child(dynamic(move || {
            let p = current_palette(&st_icon);
            icons::line_icon("x", icons::S, p.text_2)
        }))
}

fn state_badge(state: AppState) -> impl IntoElement {
    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let Some(t) = selected_torrent(&state) else {
            return view().into_element();
        };
        let tone = present::tone(&t);
        let col = present::tone_color(tone, &p);
        let (icon_key, filled) = present::state_icon(&t);
        let word = present::state_word_in(lang, &t);
        let kind_label = match t.kind {
            Kind::Air => tr(lang, "Air", "Эфир"),
            Kind::Intake => tr(lang, "Intake", "Загрузки"),
        };

        view()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py(px(2.0))
                    .rounded(px(999.0))
                    .bg(col.opacity(0.14))
                    .child(icons::icon(icon_key, filled, icons::S, col))
                    .child(
                        text(word)
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(col),
                    ),
            )
            .child(
                view()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(p.raise_2)
                    .child(
                        text(kind_label)
                            .text_size(px(10.0))
                            .text_color(p.text_2),
                    ),
            )
            .into_element()
    })
}

fn quick_actions(state: AppState) -> impl IntoElement {
    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let Some(t) = selected_torrent(&state) else {
            return view().into_element();
        };
        let is_paused = matches!(t.state, StateName::Paused | StateName::Done);
        let hash_pause = t.info_hash.clone();
        let hash_recheck = t.info_hash.clone();
        let folder_reveal = t.folder.clone();
        let hash_remove = t.info_hash.clone();

        let st_pause = state.clone();
        let st_recheck = state.clone();
        let st_reveal = state.clone();
        let st_remove = state.clone();

        view()
            .flex_row()
            .items_center()
            .gap_1()
            .child(icon_action_btn(
                if is_paused { "play" } else { "pause" },
                if is_paused {
                    tr(lang, "Resume", "Продолжить")
                } else {
                    tr(lang, "Pause", "Пауза")
                },
                p.text_2,
                p.raise_2,
                move || st_pause.set_paused(vec![hash_pause.clone()], !is_paused),
            ))
            .child(icon_action_btn(
                "refresh-cw",
                tr(lang, "Recheck", "Перепроверить"),
                p.text_2,
                p.raise_2,
                move || st_recheck.recheck(hash_recheck.clone()),
            ))
            .child(icon_action_btn(
                "folder-open",
                tr(lang, "Open folder", "Открыть папку"),
                p.text_2,
                p.raise_2,
                move || st_reveal.reveal_path(folder_reveal.clone()),
            ))
            .child(icon_action_btn(
                "trash",
                tr(lang, "Remove", "Удалить"),
                p.red,
                p.red.opacity(0.12),
                move || {
                    st_remove.open_dialog(ActiveDialog::RemoveConfirm {
                        hashes: vec![hash_remove.clone()],
                    });
                },
            ))
            .into_element()
    })
}

fn icon_action_btn(
    icon_key: &'static str,
    tip: &'static str,
    color: Hsla,
    hover_bg: Hsla,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .w(px(26.0))
        .h(px(26.0))
        .rounded(px(6.0))
        .items_center()
        .justify_center()
        .hover(move |s| s.bg(hover_bg))
        .active(|s| s.opacity(0.7))
        .tooltip(text(tip))
        .on_press(on_click)
        .child(icons::line_icon(icon_key, icons::M, color))
}

fn tab_strip(state: AppState) -> impl IntoElement {
    let st_border = state.clone();

    let mut row = view()
        .flex_row()
        .items_center()
        .gap_1()
        .px_2()
        .py(px(4.0))
        .border_b_1()
        .border_color(move || current_palette(&st_border).line);

    for tab in VISIBLE_TABS {
        let st_active = state.clone();
        let st_click = state.clone();
        let st_pal = state.clone();
        let st_lang = state.clone();

        row = row.child(
            view()
                .px_2()
                .py(px(4.0))
                .rounded(px(5.0))
                .bg(move || {
                    let p = current_palette(&st_pal);
                    if st_active.details_tab.get() == tab {
                        p.raise_3
                    } else {
                        transparent_black()
                    }
                })
                .active(|s| s.opacity(0.75))
                .on_press(move || st_click.details_tab.set(tab))
                .child({
                    let st_txt = state.clone();
                    text(move || tab_label(tab, st_lang.lang.get()).to_owned())
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || {
                            let p = current_palette(&st_txt);
                            if st_txt.details_tab.get() == tab {
                                p.text
                            } else {
                                p.text_2
                            }
                        })
                }),
        );
    }

    scroll().horizontal().child(row)
}
