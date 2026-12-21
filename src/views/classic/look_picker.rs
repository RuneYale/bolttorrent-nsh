/*
 * [INPUT]: depends on AppState from crate::state; depends on Look, Palette from crate::theme; depends on Kind from crate::api; depends on tr from crate::i18n; depends on icons from crate::icons; depends on classic_palette, is_dark from super
 * [OUTPUT]: exports look_picker_dialog(state)
 * [POS]: Modal overlay comparing Tablo and Classic looks side-by-side with mini schematic wireframe previews so users can switch looks
 * [PROTOCOL]: Update this header on change, then check GEMINI.md
 */

use nsh_core::prelude::*;

use crate::{
    api::Kind,
    i18n::tr,
    icons,
    state::AppState,
    theme::{Look, Palette},
};

use super::{classic_palette, is_dark};

/// Modal overlay comparing **Tablo (看板)** and **Classic (经典)** looks side-by-side with mini schematic previews.
pub fn look_picker_dialog(state: AppState) -> impl IntoElement {
    let st_smoke = state.clone();
    let st_close_bg = state.clone();
    let st_card_bg = state.clone();
    let st_card_border = state.clone();
    let st_card_shadow = state.clone();
    let st_title_l = state.clone();
    let st_title_fg = state.clone();
    let st_x_ico = state.clone();
    let st_x_hov = state.clone();
    let st_x_press = state.clone();
    let st_cancel_bg = state.clone();
    let st_cancel_border = state.clone();
    let st_cancel_l = state.clone();
    let st_cancel_fg = state.clone();
    let st_cancel_press = state.clone();

    view()
        .absolute()
        .inset_0()
        .bg(move || classic_palette(&st_smoke).smoke)
        .flex_col()
        .items_center()
        .justify_center()
        .on_press(move || st_close_bg.close_dialog())
        .child(
            view()
                .w(px(740.0))
                .rounded(px(14.0))
                .bg(move || classic_palette(&st_card_bg).surface)
                .border_1()
                .border_color(move || classic_palette(&st_card_border).line_2)
                .shadow(classic_palette(&st_card_shadow).shadow())
                .p_6()
                .flex_col()
                .gap_5()
                .on_press(|| {})
                // Header
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_3()
                                .child(icons::brand_tile(24.0))
                                .child(
                                    text(move || {
                                        tr(
                                            st_title_l.lang.get(),
                                            "How should BoltTorrent look?",
                                            "Как будет выглядеть BoltTorrent?",
                                        )
                                    })
                                    .text_size(px(17.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(move || classic_palette(&st_title_fg).text),
                                ),
                        )
                        .child(
                            view()
                                .w(px(28.0))
                                .h(px(28.0))
                                .rounded(px(6.0))
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .hover(move |s| {
                                    let st = st_x_hov.clone();
                                    s.bg(move || classic_palette(&st).raise_2)
                                })
                                .on_press(move || st_x_press.close_dialog())
                                .child(dynamic(move || {
                                    let p = classic_palette(&st_x_ico);
                                    icons::line_icon("x", 16.0, p.text_2)
                                })),
                        ),
                )
                // Side-by-side look cards
                .child(
                    view()
                        .flex_row()
                        .gap_4()
                        .child(look_card(
                            Look::Tablo,
                            "Tablo",
                            "Табло",
                            "Tiles, live chart, spacious rows and a right inspector",
                            "Плитки, график скорости, просторный список и инспектор справа",
                            state.clone(),
                        ))
                        .child(look_card(
                            Look::Classic,
                            "Classic",
                            "Классика",
                            "Menu bar, toolbar, filter sidebar, dense table and a bottom pane",
                            "Меню, панель инструментов, фильтры слева, плотная таблица и панель снизу",
                            state.clone(),
                        )),
                )
                // Footer
                .child(
                    view()
                        .flex_row()
                        .justify_end()
                        .child(
                            view()
                                .px_4()
                                .py(px(6.0))
                                .rounded(px(7.0))
                                .bg(move || classic_palette(&st_cancel_bg).raise_2)
                                .border_1()
                                .border_color(move || classic_palette(&st_cancel_border).line_2)
                                .active(|s| s.opacity(0.75))
                                .on_press(move || st_cancel_press.close_dialog())
                                .child(
                                    text(move || tr(st_cancel_l.lang.get(), "Close", "Закрыть"))
                                        .text_size(px(12.5))
                                        .text_color(move || classic_palette(&st_cancel_fg).text),
                                ),
                        ),
                ),
        )
}

fn look_card(
    target: Look,
    title_en: &'static str,
    title_ru: &'static str,
    desc_en: &'static str,
    desc_ru: &'static str,
    state: AppState,
) -> impl IntoElement {
    let st_bg = state.clone();
    let st_border = state.clone();
    let st_hov = state.clone();
    let st_press = state.clone();
    let st_prev = state.clone();
    let st_title_l = state.clone();
    let st_title_fg = state.clone();
    let st_cur = state.clone();
    let st_cur_bg = state.clone();
    let st_cur_fg = state.clone();
    let st_cur_l = state.clone();
    let st_desc_l = state.clone();
    let st_desc_fg = state.clone();

    view()
        .flex_1()
        .p_3()
        .rounded(px(10.0))
        .flex_col()
        .gap_3()
        .bg(move || {
            let p = classic_palette(&st_bg);
            if st_bg.look.get() == target {
                p.raise_2
            } else {
                p.bg_2
            }
        })
        .border_1()
        .border_color(move || {
            let p = classic_palette(&st_border);
            if st_border.look.get() == target {
                p.select
            } else {
                p.line_2
            }
        })
        .hover(move |s| {
            let st = st_hov.clone();
            s.bg(move || classic_palette(&st).raise_2)
        })
        .active(|s| s.opacity(0.85))
        .on_press(move || {
            st_press.set_look(target);
            st_press.close_dialog();
        })
        // Mini wireframe schematic preview
        .child(
            view()
                .h(px(196.0))
                .rounded(px(8.0))
                .overflow_hidden()
                .border_1()
                .border_color(move || classic_palette(&state).line_2)
                .child(dynamic(move || {
                    let dark_on = is_dark(st_prev.theme_mode.get());
                    match target {
                        Look::Tablo => mini_tablo(dark_on).into_element(),
                        Look::Classic => mini_classic(dark_on).into_element(),
                    }
                })),
        )
        // Card title + "Current" badge
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text(move || tr(st_title_l.lang.get(), title_en, title_ru))
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(move || classic_palette(&st_title_fg).text),
                )
                .child(when(
                    move || st_cur.look.get() == target,
                    move || {
                        let s_bg = st_cur_bg.clone();
                        let s_fg = st_cur_fg.clone();
                        let s_l = st_cur_l.clone();
                        view()
                            .px_2()
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(move || classic_palette(&s_bg).k)
                            .child(
                                text(move || tr(s_l.lang.get(), "Current", "Текущий"))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(move || classic_palette(&s_fg).k_ink),
                            )
                    },
                )),
        )
        // Description
        .child(
            text(move || tr(st_desc_l.lang.get(), desc_en, desc_ru))
                .text_size(px(12.0))
                .text_color(move || classic_palette(&st_desc_fg).text_2),
        )
}

// ---- Mini Wireframe Schematic Previews --------------------------------------------------------

fn bar_line(w: f32, h: f32, c: Hsla) -> View {
    view()
        .flex_shrink_0()
        .w(px(w))
        .h(px(h))
        .rounded(px(h / 2.0))
        .bg(c)
}

fn mini_meter(w: f32, frac: f32, h: f32, on: Hsla, off: Hsla) -> View {
    view()
        .flex_shrink_0()
        .w(px(w))
        .h(px(h))
        .rounded(px(h / 2.0))
        .bg(off)
        .overflow_hidden()
        .child(
            view()
                .w(px(w * frac))
                .h_full()
                .rounded(px(h / 2.0))
                .bg(on),
        )
}

fn mini_columns(heights: &[u8], h: f32, c: Hsla) -> View {
    let mut row = view().h(px(h)).flex_row().items_end().gap(px(1.5));
    for &t in heights {
        row = row.child(
            view()
                .flex_shrink_0()
                .w(px(2.5))
                .h(px(h * f32::from(t) / 10.0))
                .rounded(px(1.0))
                .bg(c),
        );
    }
    row
}

/// Schematic wireframe of Tablo: hero tiles + spacious list + right inspector.
fn mini_tablo(dark_on: bool) -> View {
    let p = Palette::new(Look::Tablo, dark_on, Kind::Intake);

    let tile = |w: f32, lit: usize| {
        view()
            .w(px(w))
            .h(px(42.0))
            .rounded(px(5.0))
            .bg(p.bg_2)
            .border_1()
            .border_color(p.line)
            .p(px(5.0))
            .flex_col()
            .justify_between()
            .child(bar_line(24.0, 2.5, p.text_2))
            .child(bar_line(12.0 + 2.5 * lit as f32, 6.0, p.text))
            .child(mini_columns(
                &[3, 5, 4, 6, 8, 5, 7, 9][..lit.min(8)],
                8.0,
                p.text_3,
            ))
    };

    let row = |name_w: f32, lit: usize, selected: bool| {
        let mut r = view()
            .h(px(18.0))
            .px(px(5.0))
            .flex_row()
            .items_center()
            .gap(px(5.0));
        if selected {
            r = r.bg(p.raise_2).rounded(px(4.0));
        }
        r.child(
            view()
                .flex_shrink_0()
                .w(px(5.0))
                .h(px(5.0))
                .rounded(px(2.5))
                .bg(p.green),
        )
        .child(bar_line(name_w, 3.0, p.text.opacity(0.85)))
        .child(view().flex_1())
        .child(mini_meter(36.0, lit as f32 / 14.0, 3.0, p.text, p.piece_miss))
    };

    view()
        .w_full()
        .h_full()
        .bg(p.bg)
        .flex_col()
        // Top title bar
        .child(
            view()
                .h(px(18.0))
                .px(px(8.0))
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .border_b_1()
                .border_color(p.line)
                .child(view().w(px(7.0)).h(px(7.0)).rounded(px(2.0)).bg(p.green))
                .child(bar_line(28.0, 3.0, p.text))
                .child(
                    view()
                        .ml(px(6.0))
                        .w(px(64.0))
                        .h(px(10.0))
                        .rounded(px(4.0))
                        .bg(p.bg_2)
                        .border_1()
                        .border_color(p.line)
                        .p(px(1.5))
                        .child(view().w(px(22.0)).h_full().rounded(px(2.5)).bg(p.menu)),
                ),
        )
        // Body: tiles + list on left, inspector on right
        .child(
            view()
                .flex_1()
                .flex_row()
                .gap(px(6.0))
                .p(px(6.0))
                .child(
                    view()
                        .flex_1()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            view()
                                .flex_row()
                                .gap(px(4.0))
                                .child(tile(68.0, 6))
                                .child(tile(50.0, 4))
                                .child(tile(50.0, 7))
                                .child(tile(50.0, 3)),
                        )
                        .child(
                            view()
                                .flex_1()
                                .rounded(px(5.0))
                                .bg(p.bg_2)
                                .border_1()
                                .border_color(p.line)
                                .py(px(3.0))
                                .flex_col()
                                .child(row(60.0, 9, true))
                                .child(row(74.0, 3, false))
                                .child(row(48.0, 12, false))
                                .child(row(66.0, 5, false))
                                .child(row(54.0, 14, false))
                                .child(row(68.0, 7, false)),
                        ),
                )
                .child(
                    view()
                        .w(px(76.0))
                        .rounded(px(5.0))
                        .bg(p.bg_2)
                        .border_1()
                        .border_color(p.line)
                        .p(px(6.0))
                        .flex_col()
                        .gap(px(5.0))
                        .child(bar_line(46.0, 3.0, p.text))
                        .child(bar_line(28.0, 9.0, p.text))
                        .child(
                            view()
                                .flex_col()
                                .gap(px(2.0))
                                .child(mini_meter(62.0, 1.0, 3.0, p.text, p.piece_miss))
                                .child(mini_meter(62.0, 0.7, 3.0, p.text, p.piece_miss))
                                .child(mini_meter(62.0, 0.35, 3.0, p.text, p.piece_miss)),
                        )
                        .child(bar_line(38.0, 2.5, p.text_3))
                        .child(bar_line(52.0, 2.5, p.text_3))
                        .child(view().flex_1())
                        .child(view().h(px(11.0)).rounded(px(5.5)).bg(p.green).mx(px(4.0))),
                ),
        )
}

/// Schematic wireframe of Classic: menu bar, toolbar, filter sidebar, dense table, bottom pane.
fn mini_classic(dark_on: bool) -> View {
    let p = Palette::new(Look::Classic, dark_on, Kind::Intake);

    let side_item = |c: Hsla, w: f32, on: bool| {
        let mut r = view()
            .h(px(10.0))
            .px(px(4.0))
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .rounded(px(2.5));
        if on {
            r = r.bg(p.card2).border_1().border_color(p.line_2);
        }
        r.child(view().w(px(4.0)).h(px(4.0)).rounded(px(2.0)).bg(c))
            .child(bar_line(w, 2.5, p.text_2.opacity(0.85)))
    };

    let tbl_row = |frac: f32, c: Hsla, name_w: f32, sel: bool| {
        let mut r = view()
            .relative()
            .h(px(13.0))
            .px(px(5.0))
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .border_b_1()
            .border_color(p.line);
        if sel {
            r = r.bg(p.sel).child(
                view()
                    .absolute()
                    .left_0()
                    .top_0()
                    .bottom_0()
                    .w(px(1.5))
                    .bg(p.blue),
            );
        }
        r.child(view().w(px(5.0)).h(px(5.0)).rounded(px(1.5)).bg(c))
            .child(bar_line(name_w, 2.5, p.text.opacity(0.85)))
            .child(view().flex_1())
            .child(bar_line(12.0, 2.0, p.text_3))
            .child(mini_meter(36.0, frac, 4.5, c, p.piece_miss))
            .child(bar_line(14.0, 2.0, p.text_3))
    };

    view()
        .w_full()
        .h_full()
        .bg(p.bg)
        .flex_col()
        // Menu bar
        .child(
            view()
                .h(px(13.0))
                .px(px(6.0))
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .bg(p.bg_2)
                .child(view().w(px(6.0)).h(px(6.0)).rounded(px(1.5)).bg(p.text))
                .child(bar_line(12.0, 2.5, p.text_2))
                .child(bar_line(14.0, 2.5, p.text_2))
                .child(bar_line(10.0, 2.5, p.text_2))
                .child(bar_line(16.0, 2.5, p.text_2)),
        )
        // Toolbar
        .child(
            view()
                .h(px(17.0))
                .px(px(6.0))
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .bg(p.bg_2)
                .border_b_1()
                .border_color(p.line)
                .child(view().w(px(32.0)).h(px(9.0)).rounded(px(2.5)).bg(p.blue))
                .child(
                    view()
                        .w(px(18.0))
                        .h(px(9.0))
                        .rounded(px(2.5))
                        .bg(p.card)
                        .border_1()
                        .border_color(p.line_2),
                )
                .child(view().w(px(1.0)).h(px(8.0)).bg(p.line_2))
                .child(bar_line(12.0, 2.5, p.text_2))
                .child(bar_line(12.0, 2.5, p.text_2))
                .child(view().flex_1())
                .child(
                    view()
                        .w(px(54.0))
                        .h(px(9.0))
                        .rounded(px(2.5))
                        .bg(p.card)
                        .border_1()
                        .border_color(p.line),
                ),
        )
        // Main body: sidebar + table + bottom pane
        .child(
            view()
                .flex_1()
                .flex_row()
                .child(
                    view()
                        .w(px(60.0))
                        .bg(p.bg_2)
                        .border_r_1()
                        .border_color(p.line)
                        .p(px(4.0))
                        .flex_col()
                        .gap(px(1.5))
                        .child(bar_line(18.0, 2.0, p.text_3))
                        .child(side_item(p.text, 18.0, true))
                        .child(side_item(p.blue, 24.0, false))
                        .child(side_item(p.green, 22.0, false))
                        .child(side_item(p.gray, 20.0, false))
                        .child(side_item(p.red, 18.0, false))
                        .child(view().h(px(3.0)))
                        .child(bar_line(16.0, 2.0, p.text_3))
                        .child(side_item(p.blue, 22.0, false))
                        .child(side_item(p.green, 26.0, false)),
                )
                .child(
                    view()
                        .flex_1()
                        .flex_col()
                        .child(
                            view()
                                .h(px(10.0))
                                .px(px(5.0))
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .border_b_1()
                                .border_color(p.line)
                                .child(bar_line(28.0, 2.0, p.text_3))
                                .child(view().flex_1())
                                .child(bar_line(22.0, 2.0, p.text_3)),
                        )
                        .child(tbl_row(0.32, p.blue, 64.0, true))
                        .child(tbl_row(0.72, p.blue, 50.0, false))
                        .child(tbl_row(0.18, p.blue, 58.0, false))
                        .child(tbl_row(0.0, p.gray, 52.0, false))
                        .child(tbl_row(1.0, p.green, 60.0, false))
                        .child(tbl_row(1.0, p.green, 44.0, false))
                        .child(view().flex_1())
                        // Bottom docked details pane
                        .child(
                            view()
                                .h(px(48.0))
                                .bg(p.bg_2)
                                .border_t_1()
                                .border_color(p.line_2)
                                .p(px(5.0))
                                .flex_col()
                                .gap(px(4.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .gap(px(4.0))
                                        .child(
                                            view()
                                                .w(px(22.0))
                                                .h(px(7.0))
                                                .rounded(px(2.0))
                                                .bg(p.card2)
                                                .border_1()
                                                .border_color(p.line_2),
                                        )
                                        .child(bar_line(16.0, 2.5, p.text_3))
                                        .child(bar_line(14.0, 2.5, p.text_3)),
                                )
                                .child(mini_meter(160.0, 0.58, 4.0, p.blue, p.piece_miss))
                                .child(bar_line(96.0, 2.5, p.text_3)),
                        ),
                ),
        )
}
