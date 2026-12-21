//! Tablo Hero tile row (`158 px` expanded, `52 px` compact):
//! - Big tabular speed figures (`Inter Display` + `format::speed_parts_in`)
//! - Live vector speed chart rendered via `nsh_core::prelude::canvas(...)` with upload/download
//!   gradient area curves, subtle gridlines, and `ChartSpan` selector pills
//! - Transfer counts & session totals tile
//! - Air VPN adapter status tile (clickable -> Health dialog)

use nsh_core::canvas::{CanvasGradient, LineJoin};
use nsh_core::prelude::*;

use crate::{
    api::{ChartSpan, Kind, Link, StateName},
    format,
    i18n::{Lang, tr},
    icons,
    state::{ActiveDialog, ActiveTab, AppState},
    theme::{self, Palette},
};

fn palette(state: &AppState) -> Palette {
    let look = state.look.get();
    let is_dark = state.theme_mode.get().is_dark(dark());
    let preset = state.preset.get();
    let t = theme::tokens(look, is_dark, preset.as_deref());
    let kind = match state.active_tab.get() {
        ActiveTab::Air => Kind::Air,
        _ => Kind::Intake,
    };
    Palette::of(&t, is_dark, kind, false, look, None)
}

fn span_short(span: ChartSpan, l: Lang) -> &'static str {
    let (en, ru) = match span {
        ChartSpan::HalfHour => ("30m", "30м"),
        ChartSpan::Hours3 => ("3h", "3ч"),
        ChartSpan::Hours12 => ("12h", "12ч"),
        ChartSpan::Day => ("24h", "24ч"),
        ChartSpan::Week => ("7d", "7д"),
        ChartSpan::Month => ("30d", "30д"),
    };
    tr(l, en, ru)
}

/// Renders the Tablo Hero row (expanded 158px tiles or 52px compact strip).
pub fn hero_view(state: AppState) -> impl IntoElement {
    let chart_width = signal(420.0_f32);
    let st = state.clone();

    view().w_full().flex_shrink_0().child(dynamic(move || {
        let p = palette(&st);
        let l = st.lang.get();
        let compact = st.hero_compact.get();
        let snap = st.snapshot.get();
        let stats = st.session_stats.get();
        let active_tab = st.active_tab.get();

        let (down_bps, up_bps, active_n, dl_n, seed_n, total_n, link) = match snap.as_ref() {
            Some(s) => {
                let mut dl = 0usize;
                let mut seed = 0usize;
                let mut act = 0usize;
                for t in &s.torrents {
                    match t.state {
                        StateName::Downloading => {
                            dl += 1;
                            act += 1;
                        }
                        StateName::Seeding => {
                            seed += 1;
                            act += 1;
                        }
                        StateName::Checking | StateName::Moving => act += 1,
                        _ => {}
                    }
                }
                (
                    s.down_bps,
                    s.up_bps,
                    act,
                    dl,
                    seed,
                    s.torrents.len(),
                    Some(s.link.clone()),
                )
            }
            None => (0, 0, 0, 0, 0, 0, None),
        };

        let (dl_num, dl_unit) = format::speed_parts_in(l, down_bps);
        let (ul_num, ul_unit) = format::speed_parts_in(l, up_bps);

        let (vpn_up, vpn_name, vpn_sub) = match link {
            Some(Link::Up {
                adapter,
                address,
                listen_port,
            }) => {
                let sub = match listen_port {
                    Some(port) => format!("{address}:{port}"),
                    None => address,
                };
                (true, adapter, sub)
            }
            Some(Link::Waiting { adapter, .. }) => (
                false,
                adapter,
                tr(l, "waiting for adapter", "ждёт адаптер").to_owned(),
            ),
            Some(Link::Starting { adapter, .. }) => (
                false,
                adapter,
                tr(l, "waiting for network", "ждёт сеть").to_owned(),
            ),
            None => (false, "VPN".to_owned(), "—".to_owned()),
        };

        if compact {
            let st_toggle = st.clone();
            let st_health = st.clone();
            return view()
                .h(px(theme::size::HERO_COMPACT))
                .w_full()
                .px_4()
                .flex_row()
                .items_center()
                .justify_between()
                .bg(p.bg_2)
                .border_b_1()
                .border_color(p.line)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_4()
                        .child(compact_speed(
                            "arrow-down",
                            &dl_num,
                            &dl_unit,
                            p.blue_text,
                            p,
                        ))
                        .child(compact_speed("arrow-up", &ul_num, &ul_unit, p.green, p))
                        .child(
                            text(match l {
                                Lang::ZhCn => {
                                    format!("下载 {dl_n} · 做种 {seed_n} · 共 {total_n}")
                                }
                                Lang::Ru => {
                                    format!("Загрузка {dl_n} · Раздача {seed_n} · Всего {total_n}")
                                }
                                Lang::En => {
                                    format!("{dl_n} down · {seed_n} seeding · {total_n} total")
                                }
                            })
                            .text_size(px(12.0))
                            .text_color(p.text_2),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(5.0))
                                .px_2()
                                .h(px(26.0))
                                .rounded(px(6.0))
                                .bg(p.raise_2)
                                .cursor(Cursor::Pointer)
                                .on_press(move || st_health.open_dialog(ActiveDialog::Health))
                                .child(
                                    view()
                                        .w(px(6.0))
                                        .h(px(6.0))
                                        .rounded(px(999.0))
                                        .bg(if vpn_up { p.green } else { p.amber }),
                                )
                                .child(text(vpn_name).text_size(px(11.5)).text_color(p.text_2)),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .w(px(26.0))
                                .h(px(26.0))
                                .rounded(px(6.0))
                                .bg(p.raise)
                                .border_1()
                                .border_color(p.line)
                                .hover(move |s| s.bg(p.raise_2))
                                .cursor(Cursor::Pointer)
                                .on_press(move || st_toggle.toggle_hero_compact())
                                .child(icons::line_icon("chevron-down", icons::S, p.text_2)),
                        ),
                );
        }

        // Expanded 158px tile row
        let cur_span = st.chart_span.get();
        let st_toggle = st.clone();
        let st_health = st.clone();
        let st_chart = st.clone();
        let cw = chart_width;

        let (sess_down, sess_up) = stats
            .as_ref()
            .map(|s| {
                (
                    format::bytes_in(l, s.downloaded_bytes),
                    format::bytes_in(l, s.uploaded_bytes),
                )
            })
            .unwrap_or_else(|| ("0 B".to_owned(), "0 B".to_owned()));

        let mut span_pills = view().flex_row().items_center().gap(px(2.0));
        for span in ChartSpan::ALL {
            let active = cur_span == span;
            let st_sp = st.clone();
            span_pills = span_pills.child(
                view()
                    .px(px(6.0))
                    .h(px(20.0))
                    .flex_row()
                    .items_center()
                    .rounded(px(4.0))
                    .bg(if active {
                        p.raise_3
                    } else {
                        transparent_black()
                    })
                    .hover(move |s| s.bg(p.raise_2))
                    .cursor(Cursor::Pointer)
                    .on_press(move || st_sp.set_chart_span(span))
                    .child(
                        text(span_short(span, l))
                            .text_size(px(10.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if active { p.text } else { p.text_3 }),
                    ),
            );
        }

        let is_air_tab = active_tab == ActiveTab::Air;
        let primary_speed_num = if is_air_tab { &ul_num } else { &dl_num };
        let primary_speed_unit = if is_air_tab { &ul_unit } else { &dl_unit };
        let primary_color = if is_air_tab { p.green } else { p.text };

        view()
            .h(px(theme::size::HERO))
            .w_full()
            .px_4()
            .py(px(10.0))
            .flex_row()
            .gap(px(10.0))
            .bg(p.bg)
            .border_b_1()
            .border_color(p.line)
            // Tile 1: Big Speed + Live Canvas Speed Chart
            .child(
                view()
                    .flex_1()
                    .min_w(px(280.0))
                    .h_full()
                    .flex_col()
                    .justify_between()
                    .p_3()
                    .rounded(px(10.0))
                    .bg(p.bg_2)
                    .border_1()
                    .border_color(p.line)
                    // Top header: title + span pills + compact toggle
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        text(tr(l, "Speed and chart", "Скорость и график"))
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_3),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                text(format!("↓ {}", format::speed_in(l, down_bps)))
                                                    .text_size(px(11.0))
                                                    .text_color(p.blue_text),
                                            )
                                            .child(
                                                text(format!("↑ {}", format::speed_in(l, up_bps)))
                                                    .text_size(px(11.0))
                                                    .text_color(p.green),
                                            ),
                                    ),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(span_pills)
                                    .child(
                                        view()
                                            .w(px(20.0))
                                            .h(px(20.0))
                                            .flex_row()
                                            .items_center()
                                            .justify_center()
                                            .rounded(px(4.0))
                                            .hover(move |s| s.bg(p.raise_2))
                                            .cursor(Cursor::Pointer)
                                            .on_press(move || st_toggle.toggle_hero_compact())
                                            .child(icons::line_icon(
                                                "chevron-up",
                                                icons::S,
                                                p.text_3,
                                            )),
                                    ),
                            ),
                    )
                    // Middle: Big figure + live canvas chart side-by-side
                    .child(
                        view()
                            .flex_1()
                            .flex_row()
                            .items_end()
                            .gap_4()
                            .pt_1()
                            .child(
                                view()
                                    .flex_row()
                                    .items_baseline()
                                    .gap(px(5.0))
                                    .flex_shrink_0()
                                    .child(
                                        text(primary_speed_num.clone())
                                            .font_family(theme::INTER_DISPLAY)
                                            .text_size(px(36.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(primary_color),
                                    )
                                    .child(
                                        text(primary_speed_unit.clone())
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_3),
                                    ),
                            )
                            .child(
                                view()
                                    .flex_1()
                                    .h(px(64.0))
                                    .child(
                                        canvas(move || {
                                            draw_speed_chart(&st_chart, cw.get(), 64.0)
                                        })
                                        .w_full()
                                        .h(px(64.0))
                                        .on_layout(move |b: &Bounds<Points>| {
                                            if b.size.width.0 > 10.0 {
                                                cw.set(b.size.width.0);
                                            }
                                        }),
                                    ),
                            ),
                    ),
            )
            // Tile 2: Queue & Session Totals
            .child(
                view()
                    .w(px(180.0))
                    .flex_shrink_0()
                    .h_full()
                    .flex_col()
                    .justify_between()
                    .p_3()
                    .rounded(px(10.0))
                    .bg(p.bg_2)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                text(tr(l, "Queue", "Очередь"))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_3),
                            )
                            .child(icons::line_icon("layers", icons::S, p.text_3)),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_baseline()
                            .gap(px(6.0))
                            .child(
                                text(active_n.to_string())
                                    .font_family(theme::INTER_DISPLAY)
                                    .text_size(px(28.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.text),
                            )
                            .child(
                                text(format!("/ {total_n}"))
                                    .text_size(px(13.0))
                                    .text_color(p.text_3),
                            ),
                    )
                    .child(
                        view()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                text(match l {
                                    Lang::ZhCn => format!("下载 {dl_n} · 做种 {seed_n}"),
                                    Lang::Ru => format!("Приём {dl_n} · Отдача {seed_n}"),
                                    Lang::En => format!("{dl_n} down · {seed_n} seeding"),
                                })
                                .text_size(px(11.0))
                                .text_color(p.text_2),
                            )
                            .child(
                                text(format!("↓ {sess_down} · ↑ {sess_up}"))
                                    .text_size(px(10.5))
                                    .text_color(p.text_3),
                            ),
                    ),
            )
            // Tile 3: Air VPN Adapter
            .child(
                view()
                    .w(px(180.0))
                    .flex_shrink_0()
                    .h_full()
                    .flex_col()
                    .justify_between()
                    .p_3()
                    .rounded(px(10.0))
                    .bg(p.bg_2)
                    .border_1()
                    .border_color(p.line)
                    .hover(move |s| s.border_color(p.line_2))
                    .cursor(Cursor::Pointer)
                    .on_press(move || st_health.open_dialog(ActiveDialog::Health))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                text(tr(l, "Adapter", "Адаптер"))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_3),
                            )
                            .child(icons::icon(
                                if vpn_up { "shield-check" } else { "shield-x" },
                                vpn_up,
                                icons::S,
                                if vpn_up { p.green } else { p.amber },
                            )),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                view()
                                    .w(px(8.0))
                                    .h(px(8.0))
                                    .rounded(px(999.0))
                                    .bg(if vpn_up { p.green } else { p.amber }),
                            )
                            .child(
                                text(vpn_name)
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text),
                            ),
                    )
                    .child(
                        text(vpn_sub)
                            .text_size(px(11.0))
                            .text_color(if vpn_up { p.text_2 } else { p.amber }),
                    ),
            )
    }))
}

fn compact_speed(icon_key: &str, num: &str, unit: &str, color: Hsla, p: Palette) -> View {
    view()
        .flex_row()
        .items_baseline()
        .gap(px(4.0))
        .child(icons::line_icon(icon_key, icons::S, color))
        .child(
            text(num.to_owned())
                .font_family(theme::INTER_DISPLAY)
                .text_size(px(16.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.text),
        )
        .child(
            text(unit.to_owned())
                .text_size(px(11.0))
                .text_color(p.text_3),
        )
}

/// Draws the vector upload/download speed area chart into an NSH `Painter`.
fn draw_speed_chart(state: &AppState, width: f32, height: f32) -> Painter {
    let p_pal = palette(state);
    let hist = state.history.get();
    let w = width.max(60.0);
    let h = height.max(24.0);
    let pad_top = 4.0;
    let pad_bot = 3.0;
    let plot_h = (h - pad_top - pad_bot).max(1.0);

    let mut painter = Painter::new();

    // Subtle horizontal gridlines (top, mid, bottom)
    painter = painter.stroke_color(p_pal.line).line_width(1.0);
    for frac in [0.0_f32, 0.5, 1.0] {
        let y = pad_top + plot_h * frac;
        painter = painter
            .begin_path()
            .move_to(0.0, y)
            .line_to(w, y)
            .stroke();
    }

    let Some(hist) = hist else {
        return painter;
    };

    let n_pts = hist.up.len().max(hist.down.len());
    if n_pts < 2 {
        return painter;
    }

    // Downsample to at most 80 smooth columns for crisp rendering
    let buckets = n_pts.min(80);
    let mut down_vals = Vec::with_capacity(buckets);
    let mut up_vals = Vec::with_capacity(buckets);
    let mut peak = 1.0_f64;

    for b in 0..buckets {
        let start = b * n_pts / buckets;
        let end = ((b + 1) * n_pts / buckets).max(start + 1).min(n_pts);
        let mut d_sum = 0.0_f64;
        let mut u_sum = 0.0_f64;
        let mut s_sum = 0.0_f64;
        for i in start..end {
            let secs = hist.secs.get(i).copied().unwrap_or(1).max(1) as f64;
            d_sum += hist.down.get(i).copied().unwrap_or(0) as f64;
            u_sum += hist.up.get(i).copied().unwrap_or(0) as f64;
            s_sum += secs;
        }
        let d_avg = d_sum / s_sum.max(1.0);
        let u_avg = u_sum / s_sum.max(1.0);
        peak = peak.max(d_avg).max(u_avg);
        down_vals.push(d_avg);
        up_vals.push(u_avg);
    }

    // Draw Download series (blue)
    painter = draw_series(painter, &down_vals, peak, w, pad_top, plot_h, p_pal.blue_text);
    // Draw Upload series (green / Tablo accent)
    painter = draw_series(painter, &up_vals, peak, w, pad_top, plot_h, p_pal.green);

    painter
}

fn draw_series(
    mut p: Painter,
    vals: &[f64],
    peak: f64,
    w: f32,
    pad_top: f32,
    plot_h: f32,
    color: Hsla,
) -> Painter {
    if vals.len() < 2 || peak <= 0.0 {
        return p;
    }
    let bottom = pad_top + plot_h;
    let step_x = w / (vals.len() - 1) as f32;
    let y_of = |v: f64| bottom - ((v / peak).clamp(0.0, 1.0) as f32) * plot_h;

    // Area gradient fill
    let grad = CanvasGradient::linear(point(px(0.0), px(pad_top)), point(px(0.0), px(bottom)))
        .add_color_stop(percentage(0.0), color.opacity(0.26))
        .add_color_stop(percentage(1.0), color.opacity(0.0));

    p = p.begin_path().move_to(0.0, bottom);
    for (i, &v) in vals.iter().enumerate() {
        p = p.line_to(i as f32 * step_x, y_of(v));
    }
    p = p
        .line_to(w, bottom)
        .close_path()
        .fill_style(grad)
        .fill();

    // Stroke curve
    p = p
        .begin_path()
        .move_to(0.0, y_of(vals[0]));
    for (i, &v) in vals.iter().enumerate().skip(1) {
        p = p.line_to(i as f32 * step_x, y_of(v));
    }
    p.line_join(LineJoin::Round)
        .stroke_color(color)
        .line_width(1.5)
        .stroke()
}
