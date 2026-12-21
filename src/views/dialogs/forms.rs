//! Modal dialog form implementations wired to `AppState` and `Backend`.

use nsh_base::input;
use nsh_core::{
    file_dialog::{FileFilter, OpenDialog, SaveDialog},
    prelude::*,
};

use crate::{
    api::{
        AddOptions, AddRequest, CreateRequest, IntakeLink, Kind, Link, QbLook, Source, SpeedMode,
        TorrentFormat,
    },
    format,
    i18n::tr,
    icons,
    state::{AppState, ToastTone},
    theme::{self, Palette},
};

use super::current_palette;

fn default_save_folder(state: &AppState) -> String {
    state
        .app_settings
        .get_untracked()
        .map(|s| s.download_dir)
        .unwrap_or_default()
}

fn parse_source(raw: &str) -> Option<Source> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.starts_with("magnet:") {
        Some(Source::Magnet(s.to_owned()))
    } else if s.starts_with("http://") || s.starts_with("https://") {
        Some(Source::Url(s.to_owned()))
    } else {
        Some(Source::File(s.to_owned()))
    }
}

// ===============================================================================================
// AddTorrent
// ===============================================================================================

pub(super) fn add_torrent_form(
    state: AppState,
    initial_source: Option<String>,
) -> impl IntoElement {
    let source_sig = signal(initial_source.unwrap_or_default());
    let folder_sig = signal(default_save_folder(&state));
    let kind_sig = signal(Kind::Intake);
    let paused_sig = signal(false);

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let kind = kind_sig.get();
        let paused = paused_sig.get();

        let st_add = state.clone();
        let st_cancel = state.clone();

        view()
            .flex_col()
            .gap_3()
            // Source path / magnet + Browse
            .child(
                view()
                    .flex_col()
                    .gap_1()
                    .child(field_label(
                        tr(lang, "Choose a .torrent file", "Выберите файл .torrent"),
                        &p,
                    ))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(text_field(
                                source_sig,
                                tr(lang, "Paste a magnet link or URL", "Вставьте magnet-ссылку или URL"),
                                &p,
                            ))
                            .child(secondary_btn(tr(lang, "Browse…", "Обзор…"), &p, move || {
                                spawn(async move {
                                    if let Ok(Some(paths)) = pick_paths(
                                        OpenDialog::files()
                                            .filter(FileFilter::new("Torrent", ["torrent"])),
                                    )
                                    .await
                                        && let Some(path) = paths.into_iter().next()
                                    {
                                        source_sig.set(path.to_string_lossy().into_owned());
                                    }
                                });
                            })),
                    ),
            )
            // Kind selector
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(seg_pill(
                        tr(lang, "Intake", "Загрузки"),
                        kind == Kind::Intake,
                        &p,
                        move || kind_sig.set(Kind::Intake),
                    ))
                    .child(seg_pill(
                        tr(lang, "Air", "Эфир"),
                        kind == Kind::Air,
                        &p,
                        move || kind_sig.set(Kind::Air),
                    )),
            )
            // Save folder + Browse
            .child(
                view()
                    .flex_col()
                    .gap_1()
                    .child(field_label(tr(lang, "Save to", "Сохранить в"), &p))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(text_field(folder_sig, tr(lang, "Folder", "Папка"), &p))
                            .child(secondary_btn(tr(lang, "Browse…", "Обзор…"), &p, move || {
                                spawn(async move {
                                    if let Ok(Some(paths)) = pick_paths(OpenDialog::folders()).await
                                        && let Some(dir) = paths.into_iter().next()
                                    {
                                        folder_sig.set(dir.to_string_lossy().into_owned());
                                    }
                                });
                            })),
                    ),
            )
            // Start paused
            .child(checkbox_row(
                tr(lang, "Start paused", "Добавить на паузе"),
                paused,
                &p,
                move || paused_sig.update(|v| *v = !*v),
            ))
            // Footer
            .child(
                view()
                    .pt_2()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(secondary_btn(tr(lang, "Cancel", "Отмена"), &p, move || {
                        st_cancel.close_dialog();
                    }))
                    .child(primary_btn(tr(lang, "Add", "Добавить"), &p, move || {
                        let raw = source_sig.get_untracked();
                        let Some(src) = parse_source(&raw) else {
                            return;
                        };
                        let req = AddRequest {
                            source: src,
                            kind: kind_sig.get_untracked(),
                            folder: folder_sig.get_untracked().trim().to_owned(),
                            only_files: None,
                            start_paused: paused_sig.get_untracked(),
                            ratio_limit: None,
                            opts: AddOptions::default(),
                        };
                        st_add.add_torrent(req);
                    })),
            )
            .into_element()
    })
}

// ===============================================================================================
// AddLinks
// ===============================================================================================

pub(super) fn add_links_form(state: AppState) -> impl IntoElement {
    let links_sig = signal(String::new());
    let folder_sig = signal(default_save_folder(&state));
    let paused_sig = signal(false);

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let paused = paused_sig.get();
        let st_add = state.clone();
        let st_cancel = state.clone();

        view()
            .flex_col()
            .gap_3()
            .child(
                view()
                    .flex_col()
                    .gap_1()
                    .child(field_label(
                        tr(lang, "Paste a magnet link or URL", "Вставьте magnet-ссылку или URL"),
                        &p,
                    ))
                    .child(
                        input()
                            .multiline(true)
                            .value(move || links_sig.get())
                            .on_change(move |v: &str| links_sig.set(v.to_owned()))
                            .placeholder("magnet:?xt=urn:btih:…")
                            .w_full()
                            .h(px(120.0))
                            .p_2()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(p.line_2)
                            .bg(p.bg_2)
                            .text_size(px(12.0))
                            .font_family(theme::MONO)
                            .text_color(p.text),
                    ),
            )
            .child(
                view()
                    .flex_col()
                    .gap_1()
                    .child(field_label(tr(lang, "Save to", "Сохранить в"), &p))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(text_field(folder_sig, tr(lang, "Folder", "Папка"), &p))
                            .child(secondary_btn(tr(lang, "Browse…", "Обзор…"), &p, move || {
                                spawn(async move {
                                    if let Ok(Some(paths)) = pick_paths(OpenDialog::folders()).await
                                        && let Some(dir) = paths.into_iter().next()
                                    {
                                        folder_sig.set(dir.to_string_lossy().into_owned());
                                    }
                                });
                            })),
                    ),
            )
            .child(checkbox_row(
                tr(lang, "Start paused", "Добавить на паузе"),
                paused,
                &p,
                move || paused_sig.update(|v| *v = !*v),
            ))
            .child(
                view()
                    .pt_2()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(secondary_btn(tr(lang, "Cancel", "Отмена"), &p, move || {
                        st_cancel.close_dialog();
                    }))
                    .child(primary_btn(tr(lang, "Add", "Добавить"), &p, move || {
                        let raw = links_sig.get_untracked();
                        let folder = folder_sig.get_untracked().trim().to_owned();
                        let start_paused = paused_sig.get_untracked();
                        let sources: Vec<Source> = raw
                            .lines()
                            .filter_map(parse_source)
                            .collect();
                        if sources.is_empty() {
                            return;
                        }
                        let st = st_add.clone();
                        st.close_dialog();
                        spawn(async move {
                            for src in sources {
                                let req = AddRequest {
                                    source: src,
                                    kind: Kind::Intake,
                                    folder: folder.clone(),
                                    only_files: None,
                                    start_paused,
                                    ratio_limit: None,
                                    opts: AddOptions::default(),
                                };
                                if let Err(e) = st.backend.add(req).await {
                                    st.push_toast(format!("{e:#}"), ToastTone::Error);
                                }
                            }
                        });
                    })),
            )
            .into_element()
    })
}

// ===============================================================================================
// CreateTorrent
// ===============================================================================================

const PIECE_SIZES: [(Option<u64>, &str); 7] = [
    (None, "Auto"),
    (Some(256 * 1024), "256 KB"),
    (Some(512 * 1024), "512 KB"),
    (Some(1024 * 1024), "1 MB"),
    (Some(2 * 1024 * 1024), "2 MB"),
    (Some(4 * 1024 * 1024), "4 MB"),
    (Some(8 * 1024 * 1024), "8 MB"),
];

pub(super) fn create_torrent_form(state: AppState) -> impl IntoElement {
    let source_sig = signal(String::new());
    let trackers_sig = signal(String::new());
    let output_sig = signal(String::new());
    let private_sig = signal(false);
    let piece_sig: Signal<Option<u64>> = signal(None);
    let busy_sig = signal(false);

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let private = private_sig.get();
        let piece_len = piece_sig.get();
        let busy = busy_sig.get();
        let st_create = state.clone();
        let st_cancel = state.clone();

        let mut piece_row = view().flex_row().flex_wrap().gap_1();
        for (sz, label) in PIECE_SIZES {
            piece_row = piece_row.child(seg_pill(label, piece_len == sz, &p, move || {
                piece_sig.set(sz);
            }));
        }

        view()
            .flex_col()
            .gap_3()
            // Source path
            .child(
                view()
                    .flex_col()
                    .gap_1()
                    .child(field_label(tr(lang, "Folder", "Папка"), &p))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(text_field(source_sig, tr(lang, "Folder", "Папка"), &p))
                            .child(secondary_btn(tr(lang, "Browse…", "Обзор…"), &p, move || {
                                spawn(async move {
                                    if let Ok(Some(paths)) = pick_paths(OpenDialog::folders()).await
                                        && let Some(dir) = paths.into_iter().next()
                                    {
                                        let s = dir.to_string_lossy().into_owned();
                                        if output_sig.get_untracked().is_empty() {
                                            output_sig.set(format!("{s}.torrent"));
                                        }
                                        source_sig.set(s);
                                    }
                                });
                            })),
                    ),
            )
            // Trackers
            .child(
                view()
                    .flex_col()
                    .gap_1()
                    .child(field_label(tr(lang, "Trackers", "Трекеры"), &p))
                    .child(
                        input()
                            .multiline(true)
                            .value(move || trackers_sig.get())
                            .on_change(move |v: &str| trackers_sig.set(v.to_owned()))
                            .placeholder("https://tracker.example/announce")
                            .w_full()
                            .h(px(76.0))
                            .p_2()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(p.line_2)
                            .bg(p.bg_2)
                            .text_size(px(11.5))
                            .font_family(theme::MONO)
                            .text_color(p.text),
                    ),
            )
            // Piece size
            .child(
                view()
                    .flex_col()
                    .gap_1()
                    .child(field_label(tr(lang, "Piece size", "Размер части"), &p))
                    .child(piece_row),
            )
            // Private flag
            .child(checkbox_row(
                tr(lang, "Private", "Приватный"),
                private,
                &p,
                move || private_sig.update(|v| *v = !*v),
            ))
            // Output path
            .child(
                view()
                    .flex_col()
                    .gap_1()
                    .child(field_label(tr(lang, "Save to", "Сохранить в"), &p))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(text_field(output_sig, "output.torrent", &p))
                            .child(secondary_btn(tr(lang, "Browse…", "Обзор…"), &p, move || {
                                spawn(async move {
                                    if let Ok(Some(path)) = pick_save_path(
                                        SaveDialog::default()
                                            .filter(FileFilter::new("Torrent", ["torrent"])),
                                    )
                                    .await
                                    {
                                        output_sig.set(path.to_string_lossy().into_owned());
                                    }
                                });
                            })),
                    ),
            )
            // Footer
            .child(
                view()
                    .pt_2()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(secondary_btn(tr(lang, "Cancel", "Отмена"), &p, move || {
                        st_cancel.close_dialog();
                    }))
                    .child(primary_btn(
                        if busy {
                            tr(lang, "Checking", "Проверка")
                        } else {
                            tr(lang, "Create", "Создать")
                        },
                        &p,
                        move || {
                            if busy_sig.get_untracked() {
                                return;
                            }
                            let src = source_sig.get_untracked().trim().to_owned();
                            if src.is_empty() {
                                return;
                            }
                            let out = {
                                let o = output_sig.get_untracked().trim().to_owned();
                                if o.is_empty() {
                                    format!("{src}.torrent")
                                } else {
                                    o
                                }
                            };
                            let trackers: Vec<String> = trackers_sig
                                .get_untracked()
                                .lines()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                                .collect();
                            let req = CreateRequest {
                                path: src,
                                trackers,
                                private: private_sig.get_untracked(),
                                piece_length: piece_sig.get_untracked(),
                                output: out,
                                format: TorrentFormat::V1,
                                ..Default::default()
                            };
                            busy_sig.set(true);
                            let st = st_create.clone();
                            spawn(async move {
                                match st.backend.create_torrent(req).await {
                                    Ok(created) => {
                                        st.close_dialog();
                                        st.push_toast(
                                            format!("{} ({})", created.name, created.file),
                                            ToastTone::Success,
                                        );
                                    }
                                    Err(e) => {
                                        busy_sig.set(false);
                                        st.push_toast(format!("{e:#}"), ToastTone::Error);
                                    }
                                }
                            });
                        },
                    )),
            )
            .into_element()
    })
}

// ===============================================================================================
// RemoveConfirm
// ===============================================================================================

pub(super) fn remove_confirm_form(state: AppState, hashes: Vec<String>) -> impl IntoElement {
    let delete_files_sig = signal(false);

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let delete_files = delete_files_sig.get();

        let snap = state.snapshot.get();
        let names: Vec<String> = hashes
            .iter()
            .map(|h| {
                snap.as_ref()
                    .and_then(|s| s.torrents.iter().find(|t| &t.info_hash == h))
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| h.clone())
            })
            .collect();
        let has_air = snap.as_ref().is_some_and(|s| {
            hashes.iter().any(|h| {
                s.torrents
                    .iter()
                    .any(|t| &t.info_hash == h && t.kind == Kind::Air)
            })
        });

        let mut list = view()
            .p_2()
            .rounded(px(6.0))
            .bg(p.card)
            .border_1()
            .border_color(p.line)
            .flex_col()
            .gap_1();
        for name in names.iter().take(6) {
            list = list.child(
                text(name.clone())
                    .text_size(px(12.0))
                    .text_color(p.text)
                    .number_of_lines(1),
            );
        }
        if names.len() > 6 {
            list = list.child(
                text(format!("+{}", names.len() - 6))
                    .text_size(px(11.0))
                    .text_color(p.text_3),
            );
        }

        let st_cancel = state.clone();
        let st_remove = state.clone();
        let hashes_rm = hashes.clone();

        let mut col = view()
            .flex_col()
            .gap_3()
            .child(
                text(format!(
                    "{}: {}",
                    tr(lang, "The picked torrents", "Выбранные торренты"),
                    hashes.len()
                ))
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text),
            )
            .child(list)
            .child(checkbox_row(
                tr(lang, "Also delete downloaded files", "Также удалить скачанные файлы"),
                delete_files,
                &p,
                move || delete_files_sig.update(|v| *v = !*v),
            ));

        if has_air {
            col = col.child(
                text(tr(
                    lang,
                    "Files seeded in Air are never deleted.",
                    "Файлы на раздаче в Эфире никогда не удаляются.",
                ))
                .text_size(px(11.0))
                .text_color(p.text_3),
            );
        }

        col.child(
            view()
                .pt_2()
                .flex_row()
                .items_center()
                .justify_end()
                .gap_2()
                .child(secondary_btn(tr(lang, "Cancel", "Отмена"), &p, move || {
                    st_cancel.close_dialog();
                }))
                .child(danger_btn(tr(lang, "Remove", "Удалить"), &p, move || {
                    let del = delete_files_sig.get_untracked();
                    st_remove.remove_many(hashes_rm.clone(), del);
                    st_remove.close_dialog();
                })),
        )
        .into_element()
    })
}

// ===============================================================================================
// SpeedLimits
// ===============================================================================================

pub(super) fn speed_limits_form(state: AppState) -> impl IntoElement {
    let (init_dl, init_ul, init_alt_dl, init_alt_ul, init_mode) = state
        .snapshot
        .get_untracked()
        .map(|s| {
            let (ul, dl) = s.settings.normal_limits();
            (
                dl.map(|v| v.to_string()).unwrap_or_default(),
                ul.map(|v| v.to_string()).unwrap_or_default(),
                s.settings.alt.down_kib.map(|v| v.to_string()).unwrap_or_default(),
                s.settings.alt.up_kib.map(|v| v.to_string()).unwrap_or_default(),
                s.settings.speed_mode,
            )
        })
        .unwrap_or((
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            SpeedMode::Full,
        ));

    let dl_sig = signal(init_dl);
    let ul_sig = signal(init_ul);
    let alt_dl_sig = signal(init_alt_dl);
    let alt_ul_sig = signal(init_alt_ul);
    let mode_sig = signal(init_mode);

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let mode = mode_sig.get();
        let st_cancel = state.clone();
        let st_apply = state.clone();
        let saved_msg = tr(lang, "Saved", "Сохранено").to_owned();

        let parse_kib = |s: &str| s.trim().parse::<u32>().ok().filter(|&v| v > 0);

        view()
            .flex_col()
            .gap_3()
            // Mode selector
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(seg_pill(
                        tr(lang, "Full speed", "Полная скорость"),
                        mode == SpeedMode::Full,
                        &p,
                        move || mode_sig.set(SpeedMode::Full),
                    ))
                    .child(seg_pill(
                        tr(lang, "Quiet mode", "Тихий режим"),
                        mode == SpeedMode::Quiet,
                        &p,
                        move || mode_sig.set(SpeedMode::Quiet),
                    )),
            )
            // Normal limits
            .child(
                view()
                    .p_3()
                    .rounded(px(8.0))
                    .bg(p.card)
                    .border_1()
                    .border_color(p.line)
                    .flex_col()
                    .gap_2()
                    .child(field_label(tr(lang, "Full speed", "Полная скорость"), &p))
                    .child(speed_row(
                        tr(lang, "Download limits", "Лимит загрузки"),
                        dl_sig,
                        tr(lang, "Unlimited", "Без лимита"),
                        &p,
                    ))
                    .child(speed_row(
                        tr(lang, "Upload limits", "Лимит отдачи"),
                        ul_sig,
                        tr(lang, "Unlimited", "Без лимита"),
                        &p,
                    )),
            )
            // Quiet / Alt limits
            .child(
                view()
                    .p_3()
                    .rounded(px(8.0))
                    .bg(p.card)
                    .border_1()
                    .border_color(p.line)
                    .flex_col()
                    .gap_2()
                    .child(field_label(tr(lang, "Quiet mode", "Тихий режим"), &p))
                    .child(speed_row(
                        tr(lang, "Download limits", "Лимит загрузки"),
                        alt_dl_sig,
                        tr(lang, "Unlimited", "Без лимита"),
                        &p,
                    ))
                    .child(speed_row(
                        tr(lang, "Upload limits", "Лимит отдачи"),
                        alt_ul_sig,
                        tr(lang, "Unlimited", "Без лимита"),
                        &p,
                    )),
            )
            // Footer
            .child(
                view()
                    .pt_2()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(secondary_btn(tr(lang, "Cancel", "Отмена"), &p, move || {
                        st_cancel.close_dialog();
                    }))
                    .child(primary_btn(tr(lang, "Apply", "Применить"), &p, move || {
                        let dl = parse_kib(&dl_sig.get_untracked());
                        let ul = parse_kib(&ul_sig.get_untracked());
                        let alt_dl = parse_kib(&alt_dl_sig.get_untracked());
                        let alt_ul = parse_kib(&alt_ul_sig.get_untracked());
                        let m = mode_sig.get_untracked();
                        let st = st_apply.clone();
                        let ok = saved_msg.clone();
                        spawn(async move {
                            let r1 = st.backend.set_normal_limits(ul, dl).await;
                            let r2 = st.backend.set_alt_limits(alt_ul, alt_dl).await;
                            let r3 = st.backend.set_speed_mode(m).await;
                            if let Err(e) = r1.and(r2).and(r3) {
                                st.push_toast(format!("{e:#}"), ToastTone::Error);
                            } else {
                                st.close_dialog();
                                st.push_toast(ok, ToastTone::Success);
                            }
                        });
                    })),
            )
            .into_element()
    })
}

// ===============================================================================================
// Health (Network / Port / VPN / DHT Diagnostics)
// ===============================================================================================

pub(super) fn health_form(state: AppState) -> impl IntoElement {
    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let snap = state.snapshot.get();
        let stats = state.session_stats.get();
        let st_close = state.clone();

        let (air_ok, air_detail) = match snap.as_ref().map(|s| &s.link) {
            Some(Link::Up {
                adapter,
                address,
                listen_port,
            }) => {
                let port = listen_port
                    .map(|n| format!(":{n}"))
                    .unwrap_or_default();
                (true, format!("{adapter} · {address}{port}"))
            }
            Some(Link::Waiting { adapter, reason }) => (false, format!("{adapter} · {reason}")),
            Some(Link::Starting { adapter, reason }) => (false, format!("{adapter} · {reason}")),
            None => (false, "—".to_owned()),
        };

        let (intake_ok, intake_detail) = match snap.as_ref().map(|s| &s.intake_link) {
            Some(IntakeLink::Up { listen_port }) => (
                true,
                listen_port
                    .map(|n| format!("Port {n}"))
                    .unwrap_or_else(|| tr(lang, "Live", "На связи").to_owned()),
            ),
            Some(IntakeLink::Starting { reason }) => (false, reason.clone()),
            Some(IntakeLink::Error { reason }) => (false, reason.clone()),
            None => (false, "—".to_owned()),
        };

        let (reach_ok, reach_detail) = match snap.as_ref().map(|s| s.air_reach) {
            Some(r) => (
                r.incoming > 0 && !r.private_address,
                format!(
                    "{} ({})",
                    format::grouped_in(lang, r.incoming),
                    if r.private_address { "NAT / Private IP" } else { "Direct" }
                ),
            ),
            None => (false, "—".to_owned()),
        };

        let dht_nodes = stats
            .as_ref()
            .and_then(|s| s.dht.map(|d| d.nodes))
            .unwrap_or(0);
        let dht_on = snap
            .as_ref()
            .is_some_and(|s| s.settings.dht || s.settings.intake_dht);

        let peers_live = stats.as_ref().map(|s| s.peers_live).unwrap_or(0);

        view()
            .flex_col()
            .gap_2()
            .child(health_row(
                tr(lang, "Adapter", "Адаптер"),
                air_detail,
                air_ok,
                &p,
            ))
            .child(health_row(
                tr(lang, "Connection and port", "Соединение и порт"),
                intake_detail,
                intake_ok,
                &p,
            ))
            .child(health_row(
                tr(lang, "Air health", "Состояние Эфира"),
                reach_detail,
                reach_ok,
                &p,
            ))
            .child(health_row(
                tr(lang, "DHT nodes", "Узлы DHT"),
                if dht_on {
                    format::grouped_in(lang, dht_nodes as u64)
                } else {
                    tr(lang, "Off", "Выкл").to_owned()
                },
                dht_on && dht_nodes > 0,
                &p,
            ))
            .child(health_row(
                tr(lang, "Connected peers", "Подключённые пиры"),
                format::grouped_in(lang, peers_live as u64),
                peers_live > 0,
                &p,
            ))
            .child(
                view()
                    .pt_2()
                    .flex_row()
                    .justify_end()
                    .child(primary_btn(tr(lang, "Close", "Закрыть"), &p, move || {
                        st_close.close_dialog();
                    })),
            )
            .into_element()
    })
}

fn health_row(label: &'static str, detail: String, ok: bool, p: &Palette) -> impl IntoElement {
    let dot_col = if ok { p.green } else { p.amber };
    view()
        .p_3()
        .rounded(px(8.0))
        .bg(p.card)
        .border_1()
        .border_color(p.line)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(view().w(px(8.0)).h(px(8.0)).rounded(px(4.0)).bg(dot_col))
                .child(
                    text(label)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text),
                ),
        )
        .child(
            text(detail)
                .text_size(px(11.5))
                .font_family(theme::MONO)
                .text_color(p.text_2)
                .number_of_lines(1),
        )
}

// ===============================================================================================
// Relocate / Move storage
// ===============================================================================================

pub(super) fn relocate_form(state: AppState, hash: String, is_air: bool) -> impl IntoElement {
    let current_folder = state
        .snapshot
        .get_untracked()
        .and_then(|s| s.torrents.iter().find(|t| t.info_hash == hash).map(|t| t.folder.clone()))
        .unwrap_or_default();
    let folder_sig = signal(current_folder);

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let st_cancel = state.clone();
        let st_ok = state.clone();
        let hash_ok = hash.clone();
        let saved_msg = tr(lang, "Saved", "Сохранено").to_owned();

        view()
            .flex_col()
            .gap_3()
            .child(
                view()
                    .flex_col()
                    .gap_1()
                    .child(field_label(tr(lang, "Save to", "Сохранить в"), &p))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(text_field(folder_sig, tr(lang, "Folder", "Папка"), &p))
                            .child(secondary_btn(tr(lang, "Browse…", "Обзор…"), &p, move || {
                                spawn(async move {
                                    if let Ok(Some(paths)) = pick_paths(OpenDialog::folders()).await
                                        && let Some(dir) = paths.into_iter().next()
                                    {
                                        folder_sig.set(dir.to_string_lossy().into_owned());
                                    }
                                });
                            })),
                    ),
            )
            .child(
                view()
                    .pt_2()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(secondary_btn(tr(lang, "Cancel", "Отмена"), &p, move || {
                        st_cancel.close_dialog();
                    }))
                    .child(primary_btn(tr(lang, "OK", "ОК"), &p, move || {
                        let folder = folder_sig.get_untracked().trim().to_owned();
                        if folder.is_empty() {
                            return;
                        }
                        let st = st_ok.clone();
                        let h = hash_ok.clone();
                        let ok = saved_msg.clone();
                        spawn(async move {
                            let res = if is_air {
                                st.backend.relocate(&h, folder).await
                            } else {
                                st.backend.move_storage(&h, folder).await
                            };
                            match res {
                                Ok(_) => {
                                    st.close_dialog();
                                    st.push_toast(ok, ToastTone::Success);
                                }
                                Err(e) => st.push_toast(format!("{e:#}"), ToastTone::Error),
                            }
                        });
                    })),
            )
            .into_element()
    })
}

// ===============================================================================================
// Rename
// ===============================================================================================

pub(super) fn rename_form(
    state: AppState,
    hash: String,
    current_name: String,
) -> impl IntoElement {
    let name_sig = signal(current_name);

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let st_cancel = state.clone();
        let st_ok = state.clone();
        let hash_ok = hash.clone();
        let saved_msg = tr(lang, "Saved", "Сохранено").to_owned();

        view()
            .flex_col()
            .gap_3()
            .child(
                view()
                    .flex_col()
                    .gap_1()
                    .child(field_label(tr(lang, "Name", "Имя"), &p))
                    .child(text_field(name_sig, tr(lang, "Name", "Имя"), &p)),
            )
            .child(
                view()
                    .pt_2()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(secondary_btn(tr(lang, "Cancel", "Отмена"), &p, move || {
                        st_cancel.close_dialog();
                    }))
                    .child(primary_btn(tr(lang, "Save", "Сохранить"), &p, move || {
                        let next_name = name_sig.get_untracked().trim().to_owned();
                        if next_name.is_empty() {
                            return;
                        }
                        let (cat, tags) = st_ok
                            .snapshot
                            .get_untracked()
                            .and_then(|s| {
                                s.torrents
                                    .iter()
                                    .find(|t| t.info_hash == hash_ok)
                                    .map(|t| (t.category.clone(), t.tags.clone()))
                            })
                            .unwrap_or((None, Vec::new()));
                        let st = st_ok.clone();
                        let h = hash_ok.clone();
                        let ok = saved_msg.clone();
                        spawn(async move {
                            match st.backend.set_torrent_meta(&h, Some(next_name), cat, tags).await {
                                Ok(_) => {
                                    st.close_dialog();
                                    st.push_toast(ok, ToastTone::Success);
                                }
                                Err(e) => st.push_toast(format!("{e:#}"), ToastTone::Error),
                            }
                        });
                    })),
            )
            .into_element()
    })
}

// ===============================================================================================
// QbImport
// ===============================================================================================

pub(super) fn qb_import_form(state: AppState) -> impl IntoElement {
    let look_sig: Signal<Option<QbLook>> = signal(None);
    let stopped_sig = signal(false);
    let busy_sig = signal(false);

    {
        let b = state.backend.clone();
        spawn(async move {
            if let Ok(look) = b.qb_look().await {
                look_sig.set(Some(look));
            }
        });
    }

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let look = look_sig.get();
        let stopped = stopped_sig.get();
        let busy = busy_sig.get();
        let st_cancel = state.clone();
        let st_imp = state.clone();

        let summary = match look.as_ref() {
            Some(l) if l.fresh > 0 => format!("qBittorrent: {} / {}", l.fresh, l.total),
            Some(l) if l.total > 0 => format!("qBittorrent: 0 / {}", l.total),
            Some(_) => "qBittorrent: 0".to_owned(),
            None => "…".to_owned(),
        };

        view()
            .flex_col()
            .gap_3()
            .child(
                view()
                    .p_3()
                    .rounded(px(8.0))
                    .bg(p.card)
                    .border_1()
                    .border_color(p.line)
                    .child(text(summary).text_size(px(12.5)).text_color(p.text)),
            )
            .child(checkbox_row(
                tr(lang, "Start paused", "Добавить на паузе"),
                stopped,
                &p,
                move || stopped_sig.update(|v| *v = !*v),
            ))
            .child(
                view()
                    .pt_2()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(secondary_btn(tr(lang, "Cancel", "Отмена"), &p, move || {
                        st_cancel.close_dialog();
                    }))
                    .child(primary_btn(
                        if busy {
                            tr(lang, "Checking", "Проверка")
                        } else {
                            tr(lang, "Import", "Импорт")
                        },
                        &p,
                        move || {
                            if busy_sig.get_untracked() {
                                return;
                            }
                            busy_sig.set(true);
                            let st = st_imp.clone();
                            let stop = stopped_sig.get_untracked();
                            spawn(async move {
                                match st.backend.qb_import(stop).await {
                                    Ok(res) => {
                                        st.close_dialog();
                                        st.push_toast(
                                            format!("+{} ({})", res.added, res.already),
                                            ToastTone::Success,
                                        );
                                    }
                                    Err(e) => {
                                        busy_sig.set(false);
                                        st.push_toast(format!("{e:#}"), ToastTone::Error);
                                    }
                                }
                            });
                        },
                    )),
            )
            .into_element()
    })
}

// ===============================================================================================
// About
// ===============================================================================================

pub(super) fn about_form(state: AppState) -> impl IntoElement {
    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let st_close = state.clone();
        let data_dir = state
            .app_settings
            .get()
            .map(|s| s.data_dir)
            .unwrap_or_default();

        view()
            .flex_col()
            .gap_3()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(icons::brand_tile(44.0))
                    .child(
                        view()
                            .flex_col()
                            .gap_1()
                            .child(icons::brand_name(18.0, p.text, p.k))
                            .child(
                                text(format!("v{} · Apache-2.0", env!("CARGO_PKG_VERSION")))
                                    .text_size(px(12.0))
                                    .text_color(p.text_2),
                            ),
                    ),
            )
            .child(
                view()
                    .p_3()
                    .rounded(px(8.0))
                    .bg(p.card)
                    .border_1()
                    .border_color(p.line)
                    .flex_col()
                    .gap_1()
                    .child(
                        text("BoltTorrent · Native Shell (NSH 0.10.1) · Pure Rust")
                            .text_size(px(12.0))
                            .text_color(p.text),
                    )
                    .when(!data_dir.is_empty(), |v| {
                        v.child(
                            text(format!(
                                "{}: {data_dir}",
                                tr(lang, "BoltTorrent's data folder", "Папка данных BoltTorrent")
                            ))
                            .text_size(px(11.0))
                            .font_family(theme::MONO)
                            .text_color(p.text_3)
                            .number_of_lines(2),
                        )
                    }),
            )
            .child(
                view()
                    .pt_2()
                    .flex_row()
                    .justify_end()
                    .child(primary_btn(tr(lang, "Close", "Закрыть"), &p, move || {
                        st_close.close_dialog();
                    })),
            )
            .into_element()
    })
}

// ===============================================================================================
// Shared Form Controls
// ===============================================================================================

fn field_label(label: &'static str, p: &Palette) -> impl IntoElement {
    text(label)
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.text_2)
}

fn text_field(sig: Signal<String>, placeholder: &'static str, p: &Palette) -> impl IntoElement {
    input()
        .value(move || sig.get())
        .on_change(move |v: &str| sig.set(v.to_owned()))
        .placeholder(placeholder)
        .flex_1()
        .px_3()
        .py(px(6.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(p.line_2)
        .bg(p.bg_2)
        .text_size(px(12.0))
        .text_color(p.text)
}

fn speed_row(
    label: &'static str,
    sig: Signal<String>,
    placeholder: &'static str,
    p: &Palette,
) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .child(text(label).text_size(px(12.0)).text_color(p.text_2))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    input()
                        .value(move || sig.get())
                        .on_change(move |v: &str| sig.set(v.to_owned()))
                        .placeholder(placeholder)
                        .w(px(120.0))
                        .px_2()
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(p.line_2)
                        .bg(p.bg_2)
                        .text_size(px(12.0))
                        .text_color(p.text),
                )
                .child(text("KiB/s").text_size(px(11.0)).text_color(p.text_3)),
        )
}

fn checkbox_row(
    label: &'static str,
    checked: bool,
    p: &Palette,
    on_toggle: impl Fn() + 'static,
) -> impl IntoElement {
    let box_bg = if checked { p.k } else { p.bg_2 };
    let box_border = if checked { p.k } else { p.line_2 };

    view()
        .flex_row()
        .items_center()
        .gap_2()
        .py(px(2.0))
        .active(|s| s.opacity(0.75))
        .on_press(on_toggle)
        .child(
            view()
                .w(px(16.0))
                .h(px(16.0))
                .rounded(px(4.0))
                .bg(box_bg)
                .border_1()
                .border_color(box_border)
                .items_center()
                .justify_center()
                .when(checked, |v| {
                    v.child(icons::line_icon("check", icons::S, p.k_ink))
                }),
        )
        .child(text(label).text_size(px(12.0)).text_color(p.text))
}

fn seg_pill(
    label: &'static str,
    active: bool,
    p: &Palette,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .px_3()
        .py(px(5.0))
        .rounded(px(6.0))
        .bg(if active { p.k } else { p.raise_2 })
        .active(|s| s.opacity(0.75))
        .on_press(on_click)
        .child(
            text(label)
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if active { p.k_ink } else { p.text_2 }),
        )
}

fn primary_btn(label: &'static str, p: &Palette, on_click: impl Fn() + 'static) -> impl IntoElement {
    view()
        .px_4()
        .py(px(6.0))
        .rounded(px(6.0))
        .bg(p.k)
        .active(|s| s.opacity(0.75))
        .on_press(on_click)
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.k_ink),
        )
}

fn secondary_btn(
    label: &'static str,
    p: &Palette,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .px_3()
        .py(px(6.0))
        .rounded(px(6.0))
        .bg(p.raise_2)
        .border_1()
        .border_color(p.line_2)
        .active(|s| s.opacity(0.75))
        .on_press(on_click)
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text),
        )
}

fn danger_btn(label: &'static str, p: &Palette, on_click: impl Fn() + 'static) -> impl IntoElement {
    view()
        .px_4()
        .py(px(6.0))
        .rounded(px(6.0))
        .bg(p.red)
        .active(|s| s.opacity(0.75))
        .on_press(on_click)
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(white()),
        )
}
