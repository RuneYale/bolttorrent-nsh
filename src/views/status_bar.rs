//! Bottom Status Bar (`28 px`): live speeds, active count, peers, speed limit mode pill,
//! Air VPN kill-switch badge, free disk space, and demo indicator.

use nsh_core::prelude::*;

use crate::{
    api::{Kind, Link, SpeedMode, StateName},
    format,
    i18n::{Lang, tr},
    icons,
    state::{ActiveDialog, ActiveTab, AppState, SettingsSection},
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

/// Renders the 28px bottom status bar shared by Tablo and Classic.
pub fn status_bar(state: AppState) -> impl IntoElement {
    let st_bg = state.clone();
    let st_border = state.clone();
    let st_body = state.clone();

    view()
        .h(px(theme::size::STATUS_BAR))
        .w_full()
        .flex_shrink_0()
        .flex_row()
        .items_center()
        .px_3()
        .bg(move || palette(&st_bg).bg_2)
        .border_t_1()
        .border_color(move || palette(&st_border).line)
        .child(dynamic(move || {
            let p = palette(&st_body);
            let l = st_body.lang.get();
            let snap = st_body.snapshot.get();
            let stats = st_body.session_stats.get();
            let free = st_body.free_space.get();

            let (down_bps, up_bps, active_count, total_count, quiet_mode, vpn_up, vpn_name) =
                match snap.as_ref() {
                    Some(s) => {
                        let active = s
                            .torrents
                            .iter()
                            .filter(|t| {
                                matches!(
                                    t.state,
                                    StateName::Downloading | StateName::Seeding | StateName::Checking
                                )
                            })
                            .count();
                        let (up, name) = match &s.link {
                            Link::Up { adapter, .. } => (true, adapter.clone()),
                            Link::Waiting { adapter, .. } | Link::Starting { adapter, .. } => {
                                (false, adapter.clone())
                            }
                        };
                        (
                            s.down_bps,
                            s.up_bps,
                            active,
                            s.torrents.len(),
                            s.settings.speed_mode == SpeedMode::Quiet,
                            up,
                            name,
                        )
                    }
                    None => (0, 0, 0, 0, false, false, "VPN".to_owned()),
                };

            let peers_live = stats.as_ref().map(|s| s.peers_live).unwrap_or(0);
            let dl_text = if down_bps > 0 {
                format::speed_in(l, down_bps)
            } else {
                "0 B/s".to_owned()
            };
            let ul_text = if up_bps > 0 {
                format::speed_in(l, up_bps)
            } else {
                "0 B/s".to_owned()
            };

            let active_label = match l {
                Lang::ZhCn => format!("活动 {active_count} / {total_count}"),
                Lang::Ru => format!("Активных {active_count} / {total_count}"),
                Lang::En => format!("{active_count} / {total_count} active"),
            };

            let peers_label = format::count_in(
                l,
                peers_live as u64,
                ["peer", "peers"],
                ["пир", "пира", "пиров"],
                "个节点",
            );

            let free_label = free.map(|b| match l {
                Lang::ZhCn => format!("可用 {}", format::bytes_in(l, b)),
                Lang::Ru => format!("Свободно {}", format::bytes_in(l, b)),
                Lang::En => format!("{} free", format::bytes_in(l, b)),
            });

            let st_limits = st_body.clone();
            let st_health = st_body.clone();
            let st_logs = st_body.clone();

            view()
                .flex_1()
                .flex_row()
                .items_center()
                .justify_between()
                // Left metrics
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        // Download speed
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(icons::line_icon("arrow-down", icons::S, p.blue_text))
                                .child(
                                    text(dl_text)
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if down_bps > 0 { p.text } else { p.text_3 }),
                                ),
                        )
                        // Upload speed
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(icons::line_icon("arrow-up", icons::S, p.green))
                                .child(
                                    text(ul_text)
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if up_bps > 0 { p.text } else { p.text_3 }),
                                ),
                        )
                        // Active count
                        .child(text(active_label).text_size(px(11.0)).text_color(p.text_3))
                        // Connected peers
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(icons::line_icon("users", icons::S, p.text_3))
                                .child(text(peers_label).text_size(px(11.0)).text_color(p.text_3)),
                        ),
                )
                // Right status pills
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        // Demo mode badge
                        .when(st_body.is_demo, |v| {
                            v.child(
                                view()
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(p.amber.opacity(0.18))
                                    .child(
                                        text(match l {
                                            Lang::ZhCn => "演示模式",
                                            Lang::Ru => "ДЕМО",
                                            Lang::En => "DEMO",
                                        })
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.amber),
                                    ),
                            )
                        })
                        // Speed limit / Quiet mode pill
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .px(px(6.0))
                                .h(px(20.0))
                                .rounded(px(4.0))
                                .bg(if quiet_mode {
                                    p.amber.opacity(0.18)
                                } else {
                                    transparent_black()
                                })
                                .hover(move |s| s.bg(p.raise_2))
                                .cursor(Cursor::Pointer)
                                .on_press(move || st_limits.open_dialog(ActiveDialog::SpeedLimits))
                                .child(icons::line_icon(
                                    if quiet_mode { "gauge" } else { "rocket" },
                                    icons::S,
                                    if quiet_mode { p.amber } else { p.text_3 },
                                ))
                                .child(
                                    text(if quiet_mode {
                                        tr(l, "Quiet mode", "Тихий режим")
                                    } else {
                                        tr(l, "Full speed", "Полная скорость")
                                    })
                                    .text_size(px(11.0))
                                    .text_color(if quiet_mode { p.amber } else { p.text_2 }),
                                ),
                        )
                        // Air VPN kill-switch badge
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .px(px(6.0))
                                .h(px(20.0))
                                .rounded(px(4.0))
                                .hover(move |s| s.bg(p.raise_2))
                                .cursor(Cursor::Pointer)
                                .on_press(move || st_health.open_dialog(ActiveDialog::Health))
                                .child(icons::icon(
                                    if vpn_up { "shield-check" } else { "shield-x" },
                                    vpn_up,
                                    icons::S,
                                    if vpn_up { p.green } else { p.amber },
                                ))
                                .child(
                                    text(vpn_name)
                                        .text_size(px(11.0))
                                        .text_color(if vpn_up { p.text_2 } else { p.amber }),
                                ),
                        )
                        // Free disk space
                        .when_some(free_label, |v, fl| {
                            v.child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(icons::line_icon("hard-drive", icons::S, p.text_3))
                                    .child(text(fl).text_size(px(11.0)).text_color(p.text_3)),
                            )
                        })
                        // Logs button
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .px(px(6.0))
                                .h(px(20.0))
                                .rounded(px(4.0))
                                .hover(move |s| s.bg(p.raise_2))
                                .cursor(Cursor::Pointer)
                                .on_press(move || {
                                    st_logs.settings_section.set(SettingsSection::Logs);
                                    st_logs.active_tab.set(ActiveTab::Settings);
                                })
                                .child(icons::line_icon("scroll-text", icons::S, p.text_3))
                                .child(
                                    text(tr(l, "Log", "Журнал"))
                                        .text_size(px(11.0))
                                        .text_color(p.text_2),
                                ),
                        ),
                )
        }))
}
