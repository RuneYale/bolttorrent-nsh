//! Floating bottom-right toast stack above the status bar.

use nsh_core::prelude::*;

use crate::{
    api::Kind,
    icons,
    state::{AppState, ToastTone},
    theme::{self, Palette},
};

fn palette(state: &AppState) -> Palette {
    let look = state.look.get();
    let is_dark = state.theme_mode.get().is_dark(dark());
    let preset = state.preset.get();
    let t = theme::tokens(look, is_dark, preset.as_deref());
    Palette::of(&t, is_dark, Kind::Intake, false, look, None)
}

/// Renders floating toast notifications in the bottom-right corner.
pub fn toasts_overlay(state: AppState) -> impl IntoElement {
    let st = state.clone();

    view()
        .absolute()
        .right(px(16.0))
        .bottom(px(theme::size::STATUS_BAR + 12.0))
        .w(px(320.0))
        .pointer_events(PointerEvents::BoxNone)
        .child(dynamic(move || {
            let list = st.toasts.get();
            if list.is_empty() {
                return view();
            }
            let p = palette(&st);
            let mut stack = view()
                .flex_col()
                .gap_2()
                .pointer_events(PointerEvents::BoxNone);
            for toast in list {
                let (accent, icon_key) = match toast.tone {
                    ToastTone::Info => (p.blue_text, "info"),
                    ToastTone::Success => (p.green, "circle-check"),
                    ToastTone::Warning => (p.amber, "triangle-alert"),
                    ToastTone::Error => (p.red, "circle-alert"),
                };
                let id = toast.id;
                let st_dismiss = st.clone();
                stack = stack.child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py(px(9.0))
                        .rounded(px(8.0))
                        .bg(p.menu)
                        .border_1()
                        .border_color(p.line_2)
                        .shadow(p.shadow_sm())
                        .cursor(Cursor::Pointer)
                        .on_press(move || st_dismiss.dismiss_toast(id))
                        .child(
                            view()
                                .w(px(3.0))
                                .h(px(18.0))
                                .rounded(px(2.0))
                                .bg(accent),
                        )
                        .child(icons::icon(icon_key, true, icons::M, accent))
                        .child(
                            text(toast.message)
                                .flex_1()
                                .text_size(px(12.5))
                                .text_color(p.text),
                        )
                        .child(icons::line_icon("x", icons::S, p.text_3)),
                );
            }
            stack
        }))
}
