//! Statistics screen: lifetime & period totals + vector daily transfer bar chart.

use nsh_core::prelude::*;

use crate::{
    api::{DayTotal, Kind},
    format,
    i18n::tr,
    state::AppState,
    theme::{self, Palette},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlowFilter {
    All,
    Sent,
    Received,
}

fn palette_of(state: &AppState) -> Palette {
    let look = state.look.get();
    let d = state.theme_mode.get().is_dark(dark());
    let preset = state.preset.get();
    let t = theme::tokens(look, d, preset.as_deref());
    Palette::of(&t, d, Kind::Intake, false, look, None)
}

/// Statistics view displaying transfer totals and a daily canvas bar chart.
pub fn stats_view(state: AppState) -> impl IntoElement {
    let days: Signal<Vec<DayTotal>> = signal(Vec::new());
    let flow = signal(FlowFilter::All);

    // Fetch daily history once on mount
    let st_fetch = state.clone();
    spawn(async move {
        if let Ok(hist) = st_fetch.backend.daily().await {
            days.set(hist.days);
        }
    });

    let st_body = state.clone();
    scroll().flex_1().child(
        view()
            .flex_col()
            .p_6()
            .gap_5()
            .child(dynamic(move || {
                render_stats(st_body.clone(), days.get(), flow).into_element()
            })),
    )
}

fn render_stats(
    state: AppState,
    days: Vec<DayTotal>,
    flow: Signal<FlowFilter>,
) -> impl IntoElement {
    let lang = state.lang.get();
    let pal = palette_of(&state);
    let cur_flow = flow.get();
    let total_up: u64 = days.iter().map(|d| d.up).sum();
    let total_down: u64 = days.iter().map(|d| d.down).sum();
    let active_days = days.iter().filter(|d| d.up > 0 || d.down > 0).count();
    let ratio = if total_down > 0 {
        total_up as f64 / total_down as f64
    } else {
        0.0
    };

    let flow_btn = |label: &str, f: FlowFilter| {
        let active = cur_flow == f;
        view()
            .px_3()
            .py_1()
            .rounded(px(6.0))
            .bg(if active { pal.green } else { pal.raise_2 })
            .on_press(move || flow.set(f))
            .child(
                text(label.to_owned())
                    .text_size(px(12.0))
                    .text_color(if active { pal.green_ink } else { pal.text }),
            )
    };

    let stat_tile = |label: &str, value: String, accent: Hsla| {
        view()
            .flex_1()
            .p_4()
            .rounded(px(8.0))
            .border_1()
            .border_color(pal.line)
            .bg(pal.surface)
            .flex_col()
            .gap_1()
            .child(text(label.to_owned()).text_size(px(12.0)).text_color(pal.text_2))
            .child(
                text(value)
                    .text_size(px(24.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(accent),
            )
    };

    let recent: Vec<DayTotal> = days.iter().rev().take(30).cloned().collect::<Vec<_>>().into_iter().rev().collect();

    view()
        .flex_col()
        .gap_5()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text(tr(lang, "Statistics", "Статистика"))
                        .text_size(px(20.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text),
                )
                .child(
                    view()
                        .flex_row()
                        .gap_1()
                        .child(flow_btn(tr(lang, "All", "Все"), FlowFilter::All))
                        .child(flow_btn(tr(lang, "Uploaded", "Отдано"), FlowFilter::Sent))
                        .child(flow_btn(tr(lang, "Downloaded", "Скачано"), FlowFilter::Received)),
                ),
        )
        .child(
            view()
                .flex_row()
                .gap_3()
                .child(stat_tile(
                    tr(lang, "Uploaded", "Отдано"),
                    format::bytes_in(lang, total_up),
                    pal.green,
                ))
                .child(stat_tile(
                    tr(lang, "Downloaded", "Скачано"),
                    format::bytes_in(lang, total_down),
                    pal.blue,
                ))
                .child(stat_tile(
                    tr(lang, "Ratio", "Рейтинг"),
                    format!("{ratio:.2}"),
                    pal.text,
                ))
                .child(stat_tile(
                    tr(lang, "Active days", "Активных дней"),
                    active_days.to_string(),
                    pal.text,
                )),
        )
        .child(
            view()
                .flex_col()
                .p_4()
                .gap_3()
                .rounded(px(8.0))
                .border_1()
                .border_color(pal.line)
                .bg(pal.surface)
                .child(
                    text(tr(lang, "Last 30 days", "Последние 30 дней"))
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.text_2),
                )
                .child(
                    canvas(move || draw_daily_bars(&recent, cur_flow, pal))
                        .h(px(200.0))
                        .w_full(),
                ),
        )
}

fn draw_daily_bars(days: &[DayTotal], flow: FlowFilter, pal: Palette) -> Painter {
    let mut p = Painter::new();
    let w = 720.0_f32;
    let h = 190.0_f32;
    let pad_b = 12.0_f32;
    let chart_h = h - pad_b;

    // Horizontal baseline + grid
    p = p.stroke_color(pal.line).line_width(1.0);
    for i in 0..=3 {
        let y = (chart_h / 3.0) * (i as f32);
        p = p.begin_path().move_to(0.0, y).line_to(w, y).stroke();
    }

    if days.is_empty() {
        return p;
    }

    let max_val = days
        .iter()
        .map(|d| match flow {
            FlowFilter::All => d.up.max(d.down),
            FlowFilter::Sent => d.up,
            FlowFilter::Received => d.down,
        })
        .max()
        .unwrap_or(1)
        .max(1) as f32;

    let step = w / (days.len() as f32);
    let bar_w = (step * 0.65).max(3.0);

    for (idx, d) in days.iter().enumerate() {
        let x = idx as f32 * step + (step - bar_w) * 0.5;
        match flow {
            FlowFilter::All => {
                let half = (bar_w * 0.48).max(2.0);
                let up_h = (d.up as f32 / max_val) * chart_h;
                let dn_h = (d.down as f32 / max_val) * chart_h;
                if up_h > 0.5 {
                    p = p
                        .fill_color(pal.green)
                        .fill_rect(x, chart_h - up_h, half, up_h);
                }
                if dn_h > 0.5 {
                    p = p
                        .fill_color(pal.blue)
                        .fill_rect(x + half + 1.0, chart_h - dn_h, half, dn_h);
                }
            }
            FlowFilter::Sent => {
                let up_h = (d.up as f32 / max_val) * chart_h;
                if up_h > 0.5 {
                    p = p
                        .fill_color(pal.green)
                        .fill_rect(x, chart_h - up_h, bar_w, up_h);
                }
            }
            FlowFilter::Received => {
                let dn_h = (d.down as f32 / max_val) * chart_h;
                if dn_h > 0.5 {
                    p = p
                        .fill_color(pal.blue)
                        .fill_rect(x, chart_h - dn_h, bar_w, dn_h);
                }
            }
        }
    }
    p
}
