//! Achievements / Milestones gallery view.

use nsh_core::prelude::*;

use crate::{
    api::{AwardState, Kind},
    i18n::tr,
    state::AppState,
    theme::{self, Palette},
};

fn palette_of(state: &AppState) -> Palette {
    let look = state.look.get();
    let d = state.theme_mode.get().is_dark(dark());
    let preset = state.preset.get();
    let t = theme::tokens(look, d, preset.as_deref());
    Palette::of(&t, d, Kind::Intake, false, look, None)
}

/// Milestones & Achievements grid view.
pub fn achievements_view(state: AppState) -> impl IntoElement {
    let st_open = state.clone();
    spawn(async move {
        let _ = st_open.backend.achievements_opened().await;
    });

    let st_body = state.clone();
    scroll().flex_1().child(
        view()
            .flex_col()
            .p_6()
            .gap_4()
            .child(dynamic(move || {
                render_gallery(st_body.clone(), st_body.achievements.get()).into_element()
            })),
    )
}

fn render_gallery(state: AppState, awards: Vec<AwardState>) -> impl IntoElement {
    let lang = state.lang.get();
    let pal = palette_of(&state);
    let earned = awards.iter().filter(|a| a.earned_unix.is_some()).count();

    let mut grid = view().flex_row().flex_wrap().gap_3();
    for a in &awards {
        let unlocked = a.earned_unix.is_some();
        let pct = if a.target > 0 {
            ((a.value as f32 / a.target as f32) * 100.0).min(100.0)
        } else if unlocked {
            100.0
        } else {
            0.0
        };

        grid = grid.child(
            view()
                .w(px(220.0))
                .p_4()
                .rounded(px(8.0))
                .border_1()
                .border_color(if unlocked { pal.green } else { pal.line })
                .bg(pal.surface)
                .flex_col()
                .gap_2()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            text(format!("{:?}", a.award))
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if unlocked { pal.text } else { pal.text_2 }),
                        )
                        .child(
                            text(if unlocked { "★" } else { "○" })
                                .text_size(px(14.0))
                                .text_color(if unlocked { pal.green } else { pal.faint }),
                        ),
                )
                .child(
                    text(format!("{:?}", a.group))
                        .text_size(px(11.0))
                        .text_color(pal.text_3),
                )
                .child(
                    view()
                        .h(px(4.0))
                        .w_full()
                        .rounded(px(2.0))
                        .bg(pal.piece_miss)
                        .child(
                            view()
                                .h_full()
                                .w(px((188.0 * pct / 100.0).max(0.0)))
                                .rounded(px(2.0))
                                .bg(if unlocked { pal.green } else { pal.blue }),
                        ),
                )
                .child(
                    text(format!("{} / {}", a.value, a.target))
                        .text_size(px(11.0))
                        .text_color(pal.text_2),
                ),
        );
    }

    view()
        .flex_col()
        .gap_4()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text(tr(lang, "Achievements", "Достижения"))
                        .text_size(px(20.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text),
                )
                .child(
                    text(format!("{earned} / {}", awards.len()))
                        .text_size(px(13.0))
                        .text_color(pal.green),
                ),
        )
        .child(grid)
}
