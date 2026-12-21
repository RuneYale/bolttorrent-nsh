//! Modal dialog overlay dispatcher for all `ActiveDialog` variants except `LookPicker`
//! (which is rendered by `classic::look_picker_dialog` in `views/mod.rs`).

mod forms;

use nsh_core::prelude::*;

use crate::{
    api::Kind,
    i18n::{Lang, tr},
    icons,
    state::{ActiveDialog, AppState},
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

fn dialog_title(dialog: &ActiveDialog, lang: Lang) -> &'static str {
    match dialog {
        ActiveDialog::AddTorrent { .. } => tr(lang, "Add torrent", "Добавить торрент"),
        ActiveDialog::AddLinks => tr(lang, "Add links", "Добавить ссылки"),
        ActiveDialog::CreateTorrent => tr(lang, "Create torrent", "Создать торрент"),
        ActiveDialog::RemoveConfirm { .. } => tr(lang, "Remove", "Удалить"),
        ActiveDialog::SpeedLimits => tr(lang, "Speed", "Скорость"),
        ActiveDialog::Health => tr(lang, "Air health", "Состояние Эфира"),
        ActiveDialog::Relocate { is_air: true, .. } => tr(lang, "Relocate…", "Указать папку…"),
        ActiveDialog::Relocate { is_air: false, .. } => {
            tr(lang, "Move storage…", "Переместить файлы…")
        }
        ActiveDialog::Rename { .. } => tr(lang, "Rename…", "Переименовать…"),
        ActiveDialog::About => tr(lang, "About", "О программе"),
        ActiveDialog::QbImport => tr(lang, "Import", "Импорт"),
        ActiveDialog::LookPicker => tr(lang, "Look", "Вид"),
    }
}

fn dialog_width(dialog: &ActiveDialog) -> f32 {
    match dialog {
        ActiveDialog::CreateTorrent | ActiveDialog::Health => 520.0,
        ActiveDialog::AddTorrent { .. } | ActiveDialog::AddLinks | ActiveDialog::SpeedLimits => {
            480.0
        }
        ActiveDialog::RemoveConfirm { .. }
        | ActiveDialog::Relocate { .. }
        | ActiveDialog::Rename { .. }
        | ActiveDialog::QbImport
        | ActiveDialog::About
        | ActiveDialog::LookPicker => 440.0,
    }
}

/// Renders the centered modal dialog overlay when `state.active_dialog` is `Some(...)`
/// (excluding `LookPicker`, which is handled by `classic::look_picker_dialog`).
pub fn dialog_overlay(state: AppState) -> impl IntoElement {
    let st_esc = state.clone();
    on_key("Escape", move |_| {
        if let Some(d) = st_esc.active_dialog.get_untracked()
            && !matches!(d, ActiveDialog::LookPicker)
        {
            st_esc.close_dialog();
        }
    });

    let st_vis = state.clone();
    when(
        move || {
            matches!(
                st_vis.active_dialog.get(),
                Some(ref d) if !matches!(d, ActiveDialog::LookPicker)
            )
        },
        move || modal_container(state.clone()),
    )
}

fn modal_container(state: AppState) -> impl IntoElement {
    let st_smoke = state.clone();
    let st_close_bg = state.clone();
    let st_card = state.clone();

    view()
        .absolute()
        .inset_0()
        .items_center()
        .justify_center()
        // Backdrop sibling: clicking outside the modal card closes it
        .child(
            view()
                .absolute()
                .inset_0()
                .bg(move || current_palette(&st_smoke).smoke)
                .on_press(move || st_close_bg.close_dialog()),
        )
        // Centered modal card
        .child(dynamic(move || {
            let Some(dialog) = st_card.active_dialog.get() else {
                return view().into_element();
            };
            if matches!(dialog, ActiveDialog::LookPicker) {
                return view().into_element();
            }

            let p = current_palette(&st_card);
            let lang = st_card.lang.get();
            let title = dialog_title(&dialog, lang);
            let width = dialog_width(&dialog);
            let st_close = st_card.clone();

            let body: AnyElement = match dialog {
                ActiveDialog::AddTorrent { initial_source } => {
                    forms::add_torrent_form(st_card.clone(), initial_source).into_element()
                }
                ActiveDialog::AddLinks => forms::add_links_form(st_card.clone()).into_element(),
                ActiveDialog::CreateTorrent => {
                    forms::create_torrent_form(st_card.clone()).into_element()
                }
                ActiveDialog::RemoveConfirm { hashes } => {
                    forms::remove_confirm_form(st_card.clone(), hashes).into_element()
                }
                ActiveDialog::SpeedLimits => {
                    forms::speed_limits_form(st_card.clone()).into_element()
                }
                ActiveDialog::Health => forms::health_form(st_card.clone()).into_element(),
                ActiveDialog::Relocate { hash, is_air } => {
                    forms::relocate_form(st_card.clone(), hash, is_air).into_element()
                }
                ActiveDialog::Rename { hash, current_name } => {
                    forms::rename_form(st_card.clone(), hash, current_name).into_element()
                }
                ActiveDialog::QbImport => forms::qb_import_form(st_card.clone()).into_element(),
                ActiveDialog::About => forms::about_form(st_card.clone()).into_element(),
                ActiveDialog::LookPicker => view().into_element(),
            };

            view()
                .relative()
                .w(px(width))
                .max_h(px(620.0))
                .flex_col()
                .rounded(px(12.0))
                .bg(p.menu)
                .border_1()
                .border_color(p.line_2)
                .shadow(p.shadow())
                .overflow_hidden()
                // Header
                .child(
                    view()
                        .px_4()
                        .py_3()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .border_b_1()
                        .border_color(p.line)
                        .child(
                            text(title)
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text),
                        )
                        .child(
                            view()
                                .w(px(26.0))
                                .h(px(26.0))
                                .rounded(px(6.0))
                                .items_center()
                                .justify_center()
                                .hover(move |s| s.bg(p.raise_2))
                                .active(|s| s.opacity(0.7))
                                .on_press(move || st_close.close_dialog())
                                .child(icons::line_icon("x", icons::S, p.text_2)),
                        ),
                )
                // Body
                .child(scroll().flex_1().child(view().p_4().flex_col().gap_3().child(body)))
                .into_element()
        }))
}
