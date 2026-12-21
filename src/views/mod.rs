//! Root view shell integrating Tablo, Classic, Details, Dialogs, Command Palette,
//! Settings, Stats, RSS, Search, Achievements, Status Bar, and Toasts.

pub mod achievements;
pub mod classic;
pub mod details;
pub mod dialogs;
pub mod palette;
pub mod rss;
pub mod search;
pub mod settings;
pub mod stats;
pub mod status_bar;
pub mod tablo;
pub mod title_bar;
pub mod toasts;

use nsh_core::prelude::*;

use crate::{
    api::Kind,
    state::{ActiveDialog, ActiveTab, AppState},
    theme::{self, Look, Palette},
};

fn current_palette(state: &AppState) -> Palette {
    let look = state.look.get();
    let d = state.theme_mode.get().is_dark(dark());
    let preset = state.preset.get();
    let t = theme::tokens(look, d, preset.as_deref());
    Palette::of(&t, d, Kind::Intake, false, look, None)
}

/// Root NSH element mounted inside the frameless Win32 window.
pub fn app_root(state: AppState) -> impl IntoElement {
    register_shortcuts(&state);

    let st_bg = state.clone();
    let st_fg = state.clone();
    let st_shell = state.clone();
    let st_dlg = state.clone();
    let st_lp_cond = state.clone();
    let st_lp_body = state.clone();
    let st_pal = state.clone();
    let st_toast = state.clone();

    view()
        .relative()
        .flex_1()
        .flex_col()
        .overflow_hidden()
        .bg(move || current_palette(&st_bg).bg)
        .text_color(move || current_palette(&st_fg).text)
        // Main application layout (Tablo or Classic)
        .child(dynamic(move || {
            let look = st_shell.look.get();
            let tab = st_shell.active_tab.get();
            render_shell(st_shell.clone(), look, tab).into_element()
        }))
        // Global status bar
        .child(status_bar::status_bar(state.clone()))
        // Modal dialogs (all variants except LookPicker)
        .child(dialogs::dialog_overlay(st_dlg))
        // LookPicker modal dialog
        .child(when(
            move || st_lp_cond.active_dialog.get() == Some(ActiveDialog::LookPicker),
            move || classic::look_picker_dialog(st_lp_body.clone()),
        ))
        // Command Palette (Ctrl+P)
        .child(palette::command_palette(st_pal))
        // Floating toast stack
        .child(toasts::toasts_overlay(st_toast))
}

fn render_shell(state: AppState, look: Look, tab: ActiveTab) -> impl IntoElement {
    let is_torrent_tab = matches!(
        tab,
        ActiveTab::Torrents | ActiveTab::Air | ActiveTab::Downloads
    );

    if look == Look::Classic && is_torrent_tab {
        let st_det = state.clone();
        let details_slot = if state.details_open.get() {
            Some(details::details_panel(st_det, true).into_element())
        } else {
            None
        };
        return view()
            .flex_1()
            .flex_col()
            .overflow_hidden()
            .child(classic::classic_view(state, details_slot));
    }

    let content: AnyElement = match tab {
        ActiveTab::Torrents | ActiveTab::Air | ActiveTab::Downloads => {
            let st_tablo = state.clone();
            let st_det_cond = state.clone();
            let st_det_body = state.clone();
            view()
                .flex_1()
                .flex_row()
                .overflow_hidden()
                .child(tablo::tablo_view(st_tablo))
                .child(when(
                    move || st_det_cond.details_open.get(),
                    move || details::details_panel(st_det_body.clone(), false),
                ))
                .into_element()
        }
        ActiveTab::Stats => stats::stats_view(state.clone()).into_element(),
        ActiveTab::Rss => rss::rss_view(state.clone()).into_element(),
        ActiveTab::Search => search::search_view(state.clone()).into_element(),
        ActiveTab::Achievements => achievements::achievements_view(state.clone()).into_element(),
        ActiveTab::Settings => settings::settings_view(state.clone()).into_element(),
    };

    view()
        .flex_1()
        .flex_col()
        .overflow_hidden()
        .child(title_bar::title_bar(state))
        .child(content)
}

fn register_shortcuts(state: &AppState) {
    let st_p = state.clone();
    on_key("mod+p", move |_| {
        st_p.palette_open.update(|v| *v = !*v);
    });

    let st_s = state.clone();
    on_key("mod+,", move |_| {
        st_s.active_tab.set(ActiveTab::Settings);
    });

    let st_o = state.clone();
    on_key("mod+o", move |_| {
        st_o.open_dialog(ActiveDialog::AddTorrent {
            initial_source: None,
        });
    });

    let st_l = state.clone();
    on_key("mod+shift+l", move |_| {
        st_l.toggle_adapter();
    });

    let st_h = state.clone();
    on_key("mod+h", move |_| {
        st_h.toggle_hero_compact();
    });

    let st_esc = state.clone();
    on_key("escape", move |_| {
        if st_esc.palette_open.get_untracked() {
            st_esc.palette_open.set(false);
        } else if st_esc.active_dialog.get_untracked().is_some() {
            st_esc.close_dialog();
        } else if st_esc.details_open.get_untracked() {
            st_esc.details_open.set(false);
        }
    });
}
