//! All 14 Settings sections wired to `AppState` and `Backend`.

use nsh_core::prelude::*;

use crate::{
    api::{AfterDone, LogLevel, SpeedMode, UpdatePhase},
    format,
    i18n::{Lang, tr},
    state::{AppState, SettingsSection, ToastTone},
    theme::{self, Look, PresetId, ThemeMode},
    views::settings::{palette_of, section_label},
};

pub fn render_section(state: AppState, sec: SettingsSection) -> impl IntoElement {
    let lang = state.lang.get();
    let pal = palette_of(&state);
    let title = section_label(lang, sec);

    let body: AnyElement = match sec {
        SettingsSection::General => section_general(state.clone()).into_element(),
        SettingsSection::Appearance => section_appearance(state.clone()).into_element(),
        SettingsSection::Downloads => section_downloads(state.clone()).into_element(),
        SettingsSection::Air => section_air(state.clone()).into_element(),
        SettingsSection::Speed => section_speed(state.clone()).into_element(),
        SettingsSection::Connection => section_connection(state.clone()).into_element(),
        SettingsSection::BitTorrent => section_bittorrent(state.clone()).into_element(),
        SettingsSection::Categories => section_categories(state.clone()).into_element(),
        SettingsSection::Rss => section_rss(state.clone()).into_element(),
        SettingsSection::Search => section_search(state.clone()).into_element(),
        SettingsSection::WebUi => section_webui(state.clone()).into_element(),
        SettingsSection::Alerts => section_alerts(state.clone()).into_element(),
        SettingsSection::Logs => section_logs(state.clone()).into_element(),
        SettingsSection::About => section_about(state.clone()).into_element(),
    };

    view()
        .flex_col()
        .gap_4()
        .child(
            text(title)
                .text_size(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text),
        )
        .child(body)
}

// ---- Reusable Setting Row Helpers ------------------------------------------------------------

fn card(state: &AppState) -> View {
    let pal = palette_of(state);
    view()
        .flex_col()
        .p_4()
        .gap_3()
        .rounded(px(8.0))
        .border_1()
        .border_color(pal.line)
        .bg(pal.surface)
}

fn setting_row(
    state: &AppState,
    label: &str,
    hint: Option<&str>,
    control: impl IntoElement,
) -> impl IntoElement {
    let pal = palette_of(state);
    let mut left = view().flex_1().flex_col().gap_1().child(
        text(label.to_owned())
            .text_size(px(13.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(pal.text),
    );
    if let Some(h) = hint {
        left = left.child(
            text(h.to_owned())
                .text_size(px(12.0))
                .text_color(pal.text_2),
        );
    }

    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_4()
        .child(left)
        .child(control)
}

fn seg_btn(
    state: &AppState,
    label: &str,
    active: bool,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let pal = palette_of(state);
    let bg = if active { pal.green } else { pal.raise_2 };
    let fg = if active { pal.green_ink } else { pal.text };
    view()
        .px_3()
        .py_1()
        .rounded(px(6.0))
        .bg(bg)
        .active(|s| s.opacity(0.75))
        .on_press(on_click)
        .child(
            text(label.to_owned())
                .text_size(px(12.0))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(fg),
        )
}

fn toggle_pill(
    state: &AppState,
    on: bool,
    on_toggle: impl Fn() + 'static,
) -> impl IntoElement {
    let lang = state.lang.get();
    let label = if on {
        tr(lang, "On", "Вкл")
    } else {
        tr(lang, "Off", "Выкл")
    };
    seg_btn(state, label, on, on_toggle)
}

fn action_btn(
    state: &AppState,
    label: &str,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let pal = palette_of(state);
    view()
        .px_3()
        .py_1()
        .rounded(px(6.0))
        .border_1()
        .border_color(pal.line_2)
        .bg(pal.raise_2)
        .hover(move |s| s.bg(pal.raise_3))
        .active(|s| s.opacity(0.75))
        .on_press(on_click)
        .child(
            text(label.to_owned())
                .text_size(px(12.0))
                .text_color(pal.text),
        )
}

// ---- 1. General ------------------------------------------------------------------------------

fn section_general(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let app = state.app_settings.get();
    let data_dir = app.as_ref().map_or_else(String::new, |s| s.data_dir.clone());
    let start_min = app.as_ref().is_some_and(|s| s.start_minimized);
    let close_tray = app.as_ref().is_some_and(|s| s.tray);
    let start_win = app.as_ref().is_some_and(|s| s.start_with_windows);

    let mut lang_row = view().flex_row().gap_1();
    for l in Lang::ALL {
        let st = state.clone();
        lang_row = lang_row.child(seg_btn(&state, l.display_name(), l == lang, move || {
            st.set_lang(l);
        }));
    }

    let st_open = state.clone();
    let dir_for_open = data_dir.clone();

    card(&state)
        .child(setting_row(
            &state,
            tr(lang, "Language", "Язык"),
            Some(tr(
                lang,
                "Switch interface language immediately",
                "Переключить язык интерфейса сразу",
            )),
            lang_row,
        ))
        .child(setting_row(
            &state,
            tr(lang, "Start minimized", "Запускать свёрнутым"),
            None,
            toggle_pill(&state, start_min, {
                let st = state.clone();
                move || {
                    if let Some(mut s) = st.app_settings.get_untracked() {
                        s.start_minimized = !s.start_minimized;
                        st.save_app_settings(s);
                    }
                }
            }),
        ))
        .child(setting_row(
            &state,
            tr(lang, "Close to tray", "Сворачивать в трей при закрытии"),
            None,
            toggle_pill(&state, close_tray, {
                let st = state.clone();
                move || {
                    if let Some(mut s) = st.app_settings.get_untracked() {
                        s.tray = !s.tray;
                        st.save_app_settings(s);
                    }
                }
            }),
        ))
        .child(setting_row(
            &state,
            tr(lang, "Launch at startup", "Запускать вместе с Windows"),
            None,
            toggle_pill(&state, start_win, {
                let st = state.clone();
                move || {
                    if let Some(mut s) = st.app_settings.get_untracked() {
                        s.start_with_windows = !s.start_with_windows;
                        st.save_app_settings(s);
                    }
                }
            }),
        ))
        .child(setting_row(
            &state,
            tr(lang, "Data folder", "Папка данных"),
            Some(if data_dir.is_empty() { "—" } else { &data_dir }),
            action_btn(&state, tr(lang, "Open folder", "Открыть папку"), move || {
                if !dir_for_open.is_empty() {
                    st_open.reveal_path(dir_for_open.clone());
                }
            }),
        ))
}

// ---- 2. Appearance ---------------------------------------------------------------------------

fn section_appearance(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let look = state.look.get();
    let mode = state.theme_mode.get();
    let cur_preset = state.preset.get();
    let pal = palette_of(&state);

    let look_row = view()
        .flex_row()
        .gap_1()
        .child(seg_btn(
            &state,
            tr(lang, "Tablo", "Табло"),
            look == Look::Tablo,
            {
                let st = state.clone();
                move || st.set_look(Look::Tablo)
            },
        ))
        .child(seg_btn(
            &state,
            tr(lang, "Classic", "Классика"),
            look == Look::Classic,
            {
                let st = state.clone();
                move || st.set_look(Look::Classic)
            },
        ));

    let mode_row = view()
        .flex_row()
        .gap_1()
        .child(seg_btn(
            &state,
            tr(lang, "System", "Система"),
            mode == ThemeMode::System,
            {
                let st = state.clone();
                move || st.set_theme_mode(ThemeMode::System)
            },
        ))
        .child(seg_btn(
            &state,
            tr(lang, "Dark", "Тёмная"),
            mode == ThemeMode::Dark,
            {
                let st = state.clone();
                move || st.set_theme_mode(ThemeMode::Dark)
            },
        ))
        .child(seg_btn(
            &state,
            tr(lang, "Light", "Светлая"),
            mode == ThemeMode::Light,
            {
                let st = state.clone();
                move || st.set_theme_mode(ThemeMode::Light)
            },
        ));

    let mut presets_grid = view().flex_row().flex_wrap().gap_2();
    for p in PresetId::ALL {
        let tok = p.tokens();
        let active = cur_preset.as_deref() == Some(p.as_str());
        let st = state.clone();
        presets_grid = presets_grid.child(
            view()
                .w(px(148.0))
                .p_2()
                .rounded(px(6.0))
                .border_1()
                .border_color(if active { pal.green } else { pal.line_2 })
                .bg(rgba(tok.bg))
                .flex_row()
                .items_center()
                .gap_2()
                .on_press(move || {
                    st.set_look(p.look());
                    st.set_theme_mode(if p.dark() {
                        ThemeMode::Dark
                    } else {
                        ThemeMode::Light
                    });
                    st.set_preset(Some(p.as_str().to_owned()));
                })
                .child(
                    view()
                        .w(px(14.0))
                        .h(px(14.0))
                        .rounded(px(7.0))
                        .bg(rgba(tok.green)),
                )
                .child(
                    text(p.as_str())
                        .text_size(px(12.0))
                        .text_color(rgba(tok.text)),
                ),
        );
    }

    let mut swatches = view().flex_row().flex_wrap().gap_2();
    for &(en, ru, hex) in &theme::SWATCHES {
        let st = state.clone();
        swatches = swatches.child(
            view()
                .px_2()
                .py_1()
                .rounded(px(6.0))
                .border_1()
                .border_color(pal.line)
                .bg(pal.raise)
                .flex_row()
                .items_center()
                .gap_1()
                .on_press(move || {
                    st.push_toast(
                        format!("{}: #{hex:06x}", tr(lang, en, ru)),
                        ToastTone::Info,
                    );
                })
                .child(
                    view()
                        .w(px(12.0))
                        .h(px(12.0))
                        .rounded(px(6.0))
                        .bg(rgb(hex)),
                )
                .child(text(tr(lang, en, ru)).text_size(px(11.0)).text_color(pal.text_2)),
        );
    }

    view()
        .flex_col()
        .gap_4()
        .child(
            card(&state)
                .child(setting_row(&state, tr(lang, "Look", "Вид"), None, look_row))
                .child(setting_row(&state, tr(lang, "Theme", "Тема"), None, mode_row)),
        )
        .child(
            card(&state)
                .child(
                    text(tr(lang, "Presets", "Пресеты"))
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.text),
                )
                .child(presets_grid),
        )
        .child(
            card(&state)
                .child(
                    text(tr(lang, "Accent color", "Акцентный цвет"))
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.text),
                )
                .child(swatches),
        )
}

// ---- 3. Downloads ----------------------------------------------------------------------------

fn section_downloads(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let app = state.app_settings.get();
    let dl_dir = app
        .as_ref()
        .map_or_else(String::new, |s| s.download_dir.clone());
    let watch_on = app.as_ref().is_some_and(|s| s.watch_enabled);
    let after = app.as_ref().map_or(AfterDone::Nothing, |s| s.after_done);

    let after_row = view()
        .flex_row()
        .gap_1()
        .child(seg_btn(
            &state,
            tr(lang, "Nothing", "Ничего"),
            after == AfterDone::Nothing,
            {
                let st = state.clone();
                move || {
                    if let Some(mut s) = st.app_settings.get_untracked() {
                        s.after_done = AfterDone::Nothing;
                        st.save_app_settings(s);
                    }
                }
            },
        ))
        .child(seg_btn(
            &state,
            tr(lang, "Sleep", "Сон"),
            after == AfterDone::Sleep,
            {
                let st = state.clone();
                move || {
                    if let Some(mut s) = st.app_settings.get_untracked() {
                        s.after_done = AfterDone::Sleep;
                        st.save_app_settings(s);
                    }
                }
            },
        ))
        .child(seg_btn(
            &state,
            tr(lang, "Shut down", "Выключить"),
            after == AfterDone::Shutdown,
            {
                let st = state.clone();
                move || {
                    if let Some(mut s) = st.app_settings.get_untracked() {
                        s.after_done = AfterDone::Shutdown;
                        st.save_app_settings(s);
                    }
                }
            },
        ));

    let st_open = state.clone();
    let dir_open = dl_dir.clone();

    card(&state)
        .child(setting_row(
            &state,
            tr(lang, "Default save folder", "Папка загрузок по умолчанию"),
            Some(if dl_dir.is_empty() { "—" } else { &dl_dir }),
            action_btn(&state, tr(lang, "Open folder", "Открыть папку"), move || {
                if !dir_open.is_empty() {
                    st_open.reveal_path(dir_open.clone());
                }
            }),
        ))
        .child(setting_row(
            &state,
            tr(lang, "Watch folder", "Папка отслеживания"),
            None,
            toggle_pill(&state, watch_on, {
                let st = state.clone();
                move || {
                    if let Some(mut s) = st.app_settings.get_untracked() {
                        s.watch_enabled = !s.watch_enabled;
                        st.save_app_settings(s);
                    }
                }
            }),
        ))
        .child(setting_row(
            &state,
            tr(lang, "When downloads finish", "По завершении загрузок"),
            None,
            after_row,
        ))
}

// ---- 4. Air (VPN Seeding) --------------------------------------------------------------------

fn section_air(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let snap = state.snapshot.get();
    let pal = palette_of(&state);
    let iface = state
        .app_settings
        .get()
        .map(|s| s.interface)
        .unwrap_or_default();
    let status_text = match snap.as_ref().map(|s| &s.link) {
        Some(link) => format!("{link:?}"),
        None => "—".to_owned(),
    };

    card(&state)
        .child(setting_row(
            &state,
            tr(lang, "Network adapter", "Сетевой адаптер"),
            Some(if iface.is_empty() { "—" } else { &iface }),
            text(status_text).text_size(px(12.0)).text_color(pal.green),
        ))
        .child(
            text(tr(
                lang,
                "Air binds seeding traffic strictly to the selected VPN adapter and stops automatically if the tunnel drops.",
                "Эфир привязывает раздачу строго к выбранному VPN-адаптеру и останавливается при обрыве.",
            ))
            .text_size(px(12.0))
            .text_color(pal.text_2),
        )
        .child(action_btn(
            &state,
            tr(lang, "Toggle demo adapter", "Переключить демо-адаптер"),
            {
                let st = state.clone();
                move || st.toggle_adapter()
            },
        ))
}

// ---- 5. Speed --------------------------------------------------------------------------------

fn section_speed(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let snap = state.snapshot.get();
    let pal = palette_of(&state);
    let mode = snap
        .as_ref()
        .map_or(SpeedMode::Full, |s| s.settings.speed_mode);
    let up_cap = snap.as_ref().and_then(|s| s.settings.upload_limit_kib);
    let dn_cap = snap.as_ref().and_then(|s| s.settings.download_limit_kib);

    let mode_row = view()
        .flex_row()
        .gap_1()
        .child(seg_btn(
            &state,
            tr(lang, "Full speed", "Полная скорость"),
            mode == SpeedMode::Full,
            {
                let st = state.clone();
                move || st.set_speed_mode(SpeedMode::Full)
            },
        ))
        .child(seg_btn(
            &state,
            tr(lang, "Quiet mode", "Тихий режим"),
            mode == SpeedMode::Quiet,
            {
                let st = state.clone();
                move || st.set_speed_mode(SpeedMode::Quiet)
            },
        ));

    let fmt_cap = |cap: Option<u32>| match cap {
        Some(k) => format!("{k} KiB/s"),
        None => tr(lang, "Unlimited", "Без лимита").to_owned(),
    };

    card(&state)
        .child(setting_row(
            &state,
            tr(lang, "Speed mode", "Режим скорости"),
            None,
            mode_row,
        ))
        .child(setting_row(
            &state,
            tr(lang, "Upload limit", "Лимит отдачи"),
            None,
            text(fmt_cap(up_cap))
                .text_size(px(13.0))
                .text_color(pal.text),
        ))
        .child(setting_row(
            &state,
            tr(lang, "Download limit", "Лимит загрузки"),
            None,
            text(fmt_cap(dn_cap))
                .text_size(px(13.0))
                .text_color(pal.text),
        ))
}

// ---- 6. Connection & 7. BitTorrent -----------------------------------------------------------

fn section_connection(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let snap = state.snapshot.get();
    let pal = palette_of(&state);
    let upnp = snap.as_ref().is_some_and(|s| s.settings.intake_upnp);
    let max_active = snap.as_ref().map_or(3, |s| s.settings.max_active_downloads);

    card(&state)
        .child(setting_row(
            &state,
            "UPnP / NAT-PMP",
            None,
            text(if upnp {
                tr(lang, "Enabled", "Включено")
            } else {
                tr(lang, "Disabled", "Выключено")
            })
            .text_size(px(12.0))
            .text_color(pal.text_2),
        ))
        .child(setting_row(
            &state,
            tr(lang, "Max active downloads", "Макс. активных загрузок"),
            None,
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(action_btn(&state, "-", {
                    let st = state.clone();
                    move || st.set_max_active(max_active.saturating_sub(1).max(1))
                }))
                .child(
                    text(max_active.to_string())
                        .text_size(px(13.0))
                        .text_color(pal.text),
                )
                .child(action_btn(&state, "+", {
                    let st = state.clone();
                    move || st.set_max_active(max_active + 1)
                })),
        ))
}

fn section_bittorrent(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let snap = state.snapshot.get();
    let pal = palette_of(&state);
    let dht = snap.as_ref().is_some_and(|s| s.settings.intake_dht);
    let utp = snap.as_ref().is_some_and(|s| s.settings.intake_utp);
    let lsd = snap.as_ref().is_some_and(|s| s.settings.intake_lsd);

    let flag = |on: bool| {
        text(if on {
            tr(lang, "Enabled", "Включено")
        } else {
            tr(lang, "Disabled", "Выключено")
        })
        .text_size(px(12.0))
        .text_color(if on { pal.green } else { pal.text_2 })
    };

    card(&state)
        .child(setting_row(&state, "DHT", None, flag(dht)))
        .child(setting_row(&state, "uTP", None, flag(utp)))
        .child(setting_row(&state, "LSD", None, flag(lsd)))
}

// ---- 8–12. Categories, RSS, Search, WebUI, Alerts --------------------------------------------

fn section_categories(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let pal = palette_of(&state);
    card(&state).child(
        text(tr(
            lang,
            "Categories organize torrents and automatic save paths.",
            "Категории организуют торренты и папки сохранения.",
        ))
        .text_size(px(13.0))
        .text_color(pal.text_2),
    )
}

fn section_rss(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let pal = palette_of(&state);
    card(&state).child(
        text(tr(
            lang,
            "Manage RSS feeds and auto-download rules in the RSS tab.",
            "Управляйте RSS-лентами и правилами во вкладке RSS.",
        ))
        .text_size(px(13.0))
        .text_color(pal.text_2),
    )
}

fn section_search(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let pal = palette_of(&state);
    card(&state).child(
        text(tr(
            lang,
            "Search plugins and indexers can be queried from the Search tab.",
            "Поисковые плагины и индексаторы доступны во вкладке Поиск.",
        ))
        .text_size(px(13.0))
        .text_color(pal.text_2),
    )
}

fn section_webui(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let app = state.app_settings.get();
    let pal = palette_of(&state);
    let enabled = app.as_ref().is_some_and(|s| s.api_enabled);
    let port = app.as_ref().map_or(3030, |s| s.api_port);

    card(&state)
        .child(setting_row(
            &state,
            tr(lang, "Local HTTP API / Web UI", "Локальный HTTP API / Веб-интерфейс"),
            Some("127.0.0.1"),
            toggle_pill(&state, enabled, {
                let st = state.clone();
                move || {
                    if let Some(mut s) = st.app_settings.get_untracked() {
                        s.api_enabled = !s.api_enabled;
                        st.save_app_settings(s);
                    }
                }
            }),
        ))
        .child(setting_row(
            &state,
            tr(lang, "Port", "Порт"),
            None,
            text(port.to_string()).text_size(px(13.0)).text_color(pal.text),
        ))
}

fn section_alerts(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let pal = palette_of(&state);
    card(&state).child(
        text(tr(
            lang,
            "Desktop notifications fire when downloads finish or disk space runs low.",
            "Уведомления приходят при завершении загрузок или нехватке места на диске.",
        ))
        .text_size(px(13.0))
        .text_color(pal.text_2),
    )
}

// ---- 13. Logs --------------------------------------------------------------------------------

fn section_logs(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let logs = state.logs.get();
    let pal = palette_of(&state);

    let mut list = view().flex_col().gap_1();
    if logs.is_empty() {
        list = list.child(
            text(tr(lang, "No log entries yet.", "Записей журнала пока нет."))
                .text_size(px(12.0))
                .text_color(pal.text_2),
        );
    } else {
        for line in logs.iter().rev().take(80) {
            let color = match line.level {
                LogLevel::Error => pal.red,
                LogLevel::Warn => pal.amber,
                _ => pal.text_2,
            };
            list = list.child(
                text(format!("[{}] {}", line.target, line.text))
                    .text_size(px(11.0))
                    .text_color(color),
            );
        }
    }

    card(&state).child(list)
}

// ---- 14. About -------------------------------------------------------------------------------

fn section_about(state: AppState) -> impl IntoElement {
    let lang = state.lang.get();
    let upd = state.update_view.get();
    let pal = palette_of(&state);

    let phase_label = match upd.phase {
        UpdatePhase::Idle => tr(lang, "Not checked", "Не проверялось").to_owned(),
        UpdatePhase::Checking => tr(lang, "Checking…", "Проверка…").to_owned(),
        UpdatePhase::Fresh => tr(lang, "Up to date", "Актуальная версия").to_owned(),
        UpdatePhase::Found => tr(lang, "Update available", "Доступно обновление").to_owned(),
        UpdatePhase::Downloading { done, total } => format!(
            "{} / {}",
            format::bytes_in(lang, done),
            format::bytes_in(lang, total)
        ),
        UpdatePhase::Ready => tr(lang, "Ready to install", "Готово к установке").to_owned(),
        UpdatePhase::Installing => tr(lang, "Installing…", "Установка…").to_owned(),
    };

    card(&state)
        .child(setting_row(
            &state,
            "BoltTorrent (NSH)",
            Some(tr(
                lang,
                "Native Shell desktop client powered by bolttorrent-core",
                "Нативный клиент на Native Shell с движком bolttorrent-core",
            )),
            text(format!("v{}", upd.current))
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.green),
        ))
        .child(setting_row(
            &state,
            tr(lang, "Updates", "Обновления"),
            Some(&phase_label),
            action_btn(
                &state,
                tr(lang, "Check for updates", "Проверить обновления"),
                {
                    let st = state.clone();
                    move || {
                        let s = st.clone();
                        spawn(async move {
                            let _ = s.backend.check_update().await;
                        });
                    }
                },
            ),
        ))
}
