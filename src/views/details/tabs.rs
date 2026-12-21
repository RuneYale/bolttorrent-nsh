//! Individual tab views inside the Details panel:
//! Overview, Files, Peers, Trackers, Pieces (Canvas heatmap), Options, Journal, and Sources.

use std::time::{SystemTime, UNIX_EPOCH};

use nsh_base::input;
use nsh_core::prelude::*;

use crate::{
    api::{
        EngineEvent, EventKind, FileRow, Haves, HttpSource, PeerDetail, Priority, TorrentInfo,
    },
    format,
    i18n::tr,
    icons, present,
    state::{ActiveDialog, AppState, DetailsTab, ToastTone},
    theme::{self, Palette},
};

use super::{current_palette, selected_torrent};

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Renders the scrollable body of the currently active Details tab.
pub(super) fn tab_body(state: AppState, docked_bottom: bool) -> impl IntoElement {
    let st_tab = state.clone();
    scroll().flex_1().child(
        view().p_3().flex_col().gap_3().child(dynamic(move || {
            let tab = st_tab.details_tab.get();
            match tab {
                DetailsTab::Overview => overview_tab(st_tab.clone(), docked_bottom).into_element(),
                DetailsTab::Files => files_tab(st_tab.clone()).into_element(),
                DetailsTab::Peers => peers_tab(st_tab.clone()).into_element(),
                DetailsTab::Trackers => trackers_tab(st_tab.clone()).into_element(),
                DetailsTab::Pieces => pieces_tab(st_tab.clone(), docked_bottom).into_element(),
                DetailsTab::Options => options_tab(st_tab.clone()).into_element(),
                DetailsTab::Journal => journal_tab(st_tab.clone()).into_element(),
                DetailsTab::Sources => sources_tab(st_tab.clone()).into_element(),
            }
        })),
    )
}

// ===============================================================================================
// Overview Tab
// ===============================================================================================

fn overview_tab(state: AppState, _docked_bottom: bool) -> impl IntoElement {
    let info_sig: Signal<Option<TorrentInfo>> = signal(None);

    {
        let st = state.clone();
        effect(move || {
            let hash = st.selected_hash.get();
            if let Some(h) = hash {
                let backend = st.backend.clone();
                spawn(async move {
                    if let Ok(info) = backend.torrent_info(&h).await {
                        info_sig.set(Some(info));
                    } else {
                        info_sig.set(None);
                    }
                });
            } else {
                info_sig.set(None);
            }
        });
    }

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let Some(t) = selected_torrent(&state) else {
            return view().into_element();
        };
        let info = info_sig.get();
        let now = now_unix();
        let prog = present::progress(&t);
        let tone_col = present::tone_color(present::tone(&t), &p);

        let mut col = view().flex_col().gap_3();

        // Error callout if present
        if let Some(err) = t.error.as_deref() {
            let msg = present::human_error_in(lang, err);
            col = col.child(
                view()
                    .p_2()
                    .rounded(px(8.0))
                    .bg(p.red.opacity(0.12))
                    .border_1()
                    .border_color(p.red.opacity(0.35))
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(icons::solid_icon("circle-alert", icons::M, p.red))
                    .child(
                        text(msg)
                            .flex_1()
                            .text_size(px(12.0))
                            .text_color(p.red),
                    ),
            );
        }

        // Progress bar block
        col = col.child(
            view()
                .flex_col()
                .gap_1()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            text(format::percent_in(lang, prog as f64))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text),
                        )
                        .child(
                            text(format!(
                                "{} / {}",
                                format::bytes_in(lang, t.progress_bytes),
                                format::bytes_in(lang, t.selected_bytes)
                            ))
                            .text_size(px(11.5))
                            .text_color(p.text_2),
                        ),
                )
                .child(
                    view()
                        .w_full()
                        .h(px(6.0))
                        .rounded(px(3.0))
                        .bg(p.raise_3)
                        .overflow_hidden()
                        .child(
                            view()
                                .h_full()
                                .w(relative(prog))
                                .rounded(px(3.0))
                                .bg(tone_col),
                        ),
                ),
        );

        // Transfer stats grid
        let eta_str = match t.eta_secs {
            Some(secs) if t.down_bps > 0 => format::eta_in(lang, secs),
            _ => "—".to_owned(),
        };
        let peers_str = match (t.seeders, t.leechers) {
            (Some(s), Some(l)) => format!("{} ({s} / {l})", t.peers_connected),
            _ => t.peers_connected.to_string(),
        };

        col = col.child(
            view()
                .flex_col()
                .gap(px(6.0))
                .p_2()
                .rounded(px(8.0))
                .bg(p.card)
                .border_1()
                .border_color(p.line)
                .child(kv_pair_row(
                    tr(lang, "Download speed", "Скорость загрузки"),
                    format::speed_in(lang, t.down_bps),
                    tr(lang, "Upload speed", "Скорость отдачи"),
                    format::speed_in(lang, t.up_bps),
                    &p,
                ))
                .child(kv_pair_row(
                    tr(lang, "Received", "Скачано"),
                    format::bytes_in(lang, t.downloaded_bytes),
                    tr(lang, "Sent", "Отдано"),
                    format::bytes_in(lang, t.uploaded_bytes),
                    &p,
                ))
                .child(kv_pair_row(
                    tr(lang, "Size", "Размер"),
                    format::bytes_in(lang, t.total_bytes),
                    tr(lang, "Ratio", "Рейтинг"),
                    format::ratio_in(lang, present::copies(&t)),
                    &p,
                ))
                .child(kv_pair_row(
                    tr(lang, "ETA", "Осталось"),
                    eta_str,
                    tr(lang, "Peers", "Пиры"),
                    peers_str,
                    &p,
                )),
        );

        // Save path with Reveal + Copy
        let folder_reveal = t.folder.clone();
        let folder_copy = t.folder.clone();
        let st_reveal = state.clone();
        let st_copy_path = state.clone();
        let copied_msg = tr(lang, "Copied", "Скопировано").to_owned();

        col = col.child(
            view()
                .flex_col()
                .gap_1()
                .child(section_label(tr(lang, "Folder", "Папка"), &p))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .p_2()
                        .rounded(px(6.0))
                        .bg(p.card)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            text(t.folder.clone())
                                .flex_1()
                                .min_w_0()
                                .text_size(px(11.5))
                                .text_color(p.text)
                                .number_of_lines(2),
                        )
                        .child(small_icon_btn("folder-open", p.text_2, p.raise_2, move || {
                            st_reveal.reveal_path(folder_reveal.clone());
                        }))
                        .child(small_icon_btn("copy", p.text_2, p.raise_2, move || {
                            let text = folder_copy.clone();
                            spawn(async move {
                                let _ = set_clipboard_text(text).await;
                            });
                            st_copy_path.push_toast(copied_msg.clone(), ToastTone::Info);
                        })),
                ),
        );

        // Info hash + Dates + Metadata
        let hash_copy = t.info_hash.clone();
        let st_copy_hash = state.clone();
        let copied_hash_msg = tr(lang, "Copied", "Скопировано").to_owned();

        let mut meta_box = view()
            .flex_col()
            .gap(px(5.0))
            .p_2()
            .rounded(px(8.0))
            .bg(p.card)
            .border_1()
            .border_color(p.line)
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        view()
                            .flex_1()
                            .min_w_0()
                            .flex_col()
                            .child(
                                text(tr(lang, "Info hash", "Хеш"))
                                    .text_size(px(10.5))
                                    .text_color(p.text_3),
                            )
                            .child(
                                text(t.info_hash.clone())
                                    .text_size(px(11.0))
                                    .font_family(theme::MONO)
                                    .text_color(p.text_2)
                                    .number_of_lines(1),
                            ),
                    )
                    .child(small_icon_btn("copy", p.text_2, p.raise_2, move || {
                        let text = hash_copy.clone();
                        spawn(async move {
                            let _ = set_clipboard_text(text).await;
                        });
                        st_copy_hash.push_toast(copied_hash_msg.clone(), ToastTone::Info);
                    })),
            )
            .child(kv_single_row(
                tr(lang, "Added on", "Добавлен"),
                format::ago_in(lang, t.added_unix, now),
                &p,
            ));

        if let Some(done_at) = t.finished_unix {
            meta_box = meta_box.child(kv_single_row(
                tr(lang, "Completed on", "Завершён"),
                format::ago_in(lang, done_at, now),
                &p,
            ));
        }

        if let Some(info) = info {
            meta_box = meta_box
                .child(kv_single_row(
                    tr(lang, "Piece size", "Размер части"),
                    format!(
                        "{} × {}",
                        format::grouped_in(lang, info.pieces as u64),
                        format::bytes_in(lang, info.piece_length)
                    ),
                    &p,
                ))
                .child(kv_single_row(
                    tr(lang, "Private", "Приватный"),
                    if info.private {
                        tr(lang, "Yes", "Да").to_owned()
                    } else {
                        tr(lang, "No", "Нет").to_owned()
                    },
                    &p,
                ));
            if let Some(by) = info.created_by.filter(|s| !s.is_empty()) {
                meta_box = meta_box.child(kv_single_row(
                    tr(lang, "Created by", "Создано в"),
                    by,
                    &p,
                ));
            }
            if let Some(comment) = info.comment.filter(|s| !s.is_empty()) {
                meta_box = meta_box.child(kv_single_row(
                    tr(lang, "Comment", "Комментарий"),
                    comment,
                    &p,
                ));
            }
        }

        col.child(meta_box).into_element()
    })
}

// ===============================================================================================
// Files Tab
// ===============================================================================================

fn files_tab(state: AppState) -> impl IntoElement {
    let files_sig: Signal<Vec<FileRow>> = signal(Vec::new());
    let rev_sig: Signal<u64> = signal(0);

    {
        let st = state.clone();
        effect(move || {
            let _ = rev_sig.get();
            let hash = st.selected_hash.get();
            let _ = st.snapshot.get();
            if let Some(h) = hash {
                let backend = st.backend.clone();
                spawn(async move {
                    if let Ok(list) = backend.files(&h).await {
                        files_sig.set(list);
                    }
                });
            } else {
                files_sig.set(Vec::new());
            }
        });
    }

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let files = files_sig.get();
        let Some(t) = selected_torrent(&state) else {
            return view().into_element();
        };

        if files.is_empty() {
            return empty_hint(tr(lang, "Files", "Файлы"), &p).into_element();
        }

        let mut list = view().flex_col().gap(px(6.0));
        for f in files {
            let rel_path = f.path.join("/");
            let full_path = if t.folder.is_empty() {
                rel_path.clone()
            } else {
                format!("{}\\{}", t.folder.trim_end_matches(['\\', '/']), f.path.join("\\"))
            };
            let frac = if f.length > 0 {
                (f.have_bytes as f64 / f.length as f64).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let prio_label = match f.priority {
                Priority::Skip => tr(lang, "Skip", "Пропустить"),
                Priority::Normal => tr(lang, "Normal", "Обычный"),
                Priority::High => tr(lang, "High", "Высокий"),
            };
            let next_prio = match f.priority {
                Priority::Skip => Priority::Normal,
                Priority::Normal => Priority::High,
                Priority::High => Priority::Skip,
            };
            let prio_col = match f.priority {
                Priority::Skip => p.text_3,
                Priority::Normal => p.text_2,
                Priority::High => p.green,
            };

            let hash_p = t.info_hash.clone();
            let idx = f.index;
            let st_prio = state.clone();
            let st_rev = state.clone();

            list = list.child(
                view()
                    .p_2()
                    .rounded(px(6.0))
                    .bg(p.card)
                    .border_1()
                    .border_color(p.line)
                    .flex_col()
                    .gap_1()
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                text(rel_path)
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.0))
                                    .text_color(if f.included { p.text } else { p.text_3 })
                                    .number_of_lines(1),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        view()
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .bg(p.raise_2)
                                            .active(|s| s.opacity(0.7))
                                            .on_press(move || {
                                                let b = st_prio.backend.clone();
                                                let h = hash_p.clone();
                                                let st_toast = st_prio.clone();
                                                spawn(async move {
                                                    if let Err(e) =
                                                        b.set_file_priority(&h, vec![idx], next_prio).await
                                                    {
                                                        st_toast.push_toast(
                                                            format!("{e:#}"),
                                                            ToastTone::Error,
                                                        );
                                                    } else {
                                                        rev_sig.update(|n| *n = n.wrapping_add(1));
                                                    }
                                                });
                                            })
                                            .child(
                                                text(prio_label)
                                                    .text_size(px(10.5))
                                                    .text_color(prio_col),
                                            ),
                                    )
                                    .child(small_icon_btn(
                                        "folder-open",
                                        p.text_2,
                                        p.raise_2,
                                        move || st_rev.reveal_path(full_path.clone()),
                                    )),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                view()
                                    .flex_1()
                                    .h(px(4.0))
                                    .rounded(px(2.0))
                                    .bg(p.raise_3)
                                    .overflow_hidden()
                                    .child(
                                        view()
                                            .h_full()
                                            .w(relative(frac as f32))
                                            .bg(if frac >= 1.0 { p.green } else { p.blue }),
                                    ),
                            )
                            .child(
                                text(format!(
                                    "{} · {}",
                                    format::percent_in(lang, frac),
                                    format::bytes_in(lang, f.length)
                                ))
                                .text_size(px(10.5))
                                .text_color(p.text_3),
                            ),
                    ),
            );
        }

        list.into_element()
    })
}

// ===============================================================================================
// Peers Tab
// ===============================================================================================

fn peers_tab(state: AppState) -> impl IntoElement {
    let peers_sig: Signal<Vec<PeerDetail>> = signal(Vec::new());

    {
        let st = state.clone();
        effect(move || {
            let hash = st.selected_hash.get();
            let _ = st.snapshot.get();
            if let Some(h) = hash {
                let backend = st.backend.clone();
                spawn(async move {
                    if let Ok(list) = backend.peers(&h).await {
                        peers_sig.set(list);
                    }
                });
            } else {
                peers_sig.set(Vec::new());
            }
        });
    }

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let peers = peers_sig.get();

        if peers.is_empty() {
            return empty_hint(tr(lang, "no peers yet", "пиров пока нет"), &p).into_element();
        }

        let mut table = view().flex_col().gap(px(4.0)).child(
            view()
                .flex_row()
                .items_center()
                .px_2()
                .py(px(4.0))
                .border_b_1()
                .border_color(p.line)
                .child(col_hdr(tr(lang, "Address", "Адрес"), 120.0, &p))
                .child(col_hdr(tr(lang, "Client", "Клиент"), 86.0, &p))
                .child(col_hdr(tr(lang, "Flags", "Флаги"), 44.0, &p))
                .child(col_hdr(tr(lang, "Progress", "Прогресс"), 46.0, &p))
                .child(col_hdr(tr(lang, "Down", "Загр."), 60.0, &p))
                .child(col_hdr(tr(lang, "Up", "Отд."), 60.0, &p)),
        );

        for peer in peers {
            let addr_text = match peer.country.as_deref() {
                Some(cc) if !cc.is_empty() => format!("[{cc}] {}", peer.addr),
                _ => peer.addr.clone(),
            };
            let client_text = peer.client.unwrap_or_else(|| "—".to_owned());
            let prog_text = peer
                .progress
                .map(|v| format::percent_in(lang, v as f64))
                .unwrap_or_else(|| "—".to_owned());

            table = table.child(
                view()
                    .flex_row()
                    .items_center()
                    .px_2()
                    .py(px(5.0))
                    .rounded(px(5.0))
                    .bg(p.card)
                    .child(
                        text(addr_text)
                            .w(px(120.0))
                            .text_size(px(11.0))
                            .font_family(theme::MONO)
                            .text_color(p.text)
                            .number_of_lines(1),
                    )
                    .child(
                        text(client_text)
                            .w(px(86.0))
                            .text_size(px(11.0))
                            .text_color(p.text_2)
                            .number_of_lines(1),
                    )
                    .child(
                        text(if peer.flags.is_empty() {
                            "—".to_owned()
                        } else {
                            peer.flags
                        })
                        .w(px(44.0))
                        .text_size(px(10.5))
                        .font_family(theme::MONO)
                        .text_color(p.text_3)
                        .number_of_lines(1),
                    )
                    .child(
                        text(prog_text)
                            .w(px(46.0))
                            .text_size(px(11.0))
                            .text_color(p.text_2),
                    )
                    .child(
                        text(format::speed_in(lang, peer.down_bps))
                            .w(px(60.0))
                            .text_size(px(11.0))
                            .text_color(if peer.down_bps > 0 { p.blue_text } else { p.text_3 }),
                    )
                    .child(
                        text(format::speed_in(lang, peer.up_bps))
                            .w(px(60.0))
                            .text_size(px(11.0))
                            .text_color(if peer.up_bps > 0 { p.green } else { p.text_3 }),
                    ),
            );
        }

        table.into_element()
    })
}

// ===============================================================================================
// Trackers Tab
// ===============================================================================================

fn trackers_tab(state: AppState) -> impl IntoElement {
    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let Some(t) = selected_torrent(&state) else {
            return view().into_element();
        };

        let hash_reann = t.info_hash.clone();
        let st_reann = state.clone();

        let mut col = view().flex_col().gap_2().child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(section_label(tr(lang, "Trackers", "Трекеры"), &p))
                .child(action_pill(
                    tr(lang, "Reannounce", "Анонсировать"),
                    p.raise_2,
                    p.text,
                    move || {
                        let b = st_reann.backend.clone();
                        let h = hash_reann.clone();
                        let st_t = st_reann.clone();
                        spawn(async move {
                            if let Err(e) = b.reannounce(&h).await {
                                st_t.push_toast(format!("{e:#}"), ToastTone::Error);
                            }
                        });
                    },
                )),
        );

        if t.trackers.is_empty() {
            return col
                .child(empty_hint(tr(lang, "Trackerless", "Без трекеров"), &p))
                .into_element();
        }

        for trk in t.trackers {
            let (status_txt, status_col) = if trk.error.is_some() {
                (tr(lang, "Error", "Ошибка"), p.red)
            } else if trk.warning.is_some() {
                (tr(lang, "Warning", "Предупреждение"), p.amber)
            } else if trk.contacted {
                (tr(lang, "Live", "На связи"), p.green)
            } else {
                (tr(lang, "Waiting", "Ожидание"), p.text_3)
            };

            let seeds_str = trk
                .seeders
                .map(|n| n.to_string())
                .unwrap_or_else(|| "—".to_owned());
            let peers_str = trk
                .leechers
                .map(|n| n.to_string())
                .unwrap_or_else(|| "—".to_owned());

            let mut card = view()
                .p_2()
                .rounded(px(6.0))
                .bg(p.card)
                .border_1()
                .border_color(p.line)
                .flex_col()
                .gap_1()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            text(trk.host)
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text)
                                .number_of_lines(1),
                        )
                        .child(
                            text(status_txt)
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(status_col),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .child(
                            text(format!("{}: {seeds_str}", tr(lang, "Seeds", "Сиды")))
                                .text_size(px(11.0))
                                .text_color(p.text_2),
                        )
                        .child(
                            text(format!("{}: {peers_str}", tr(lang, "Peers", "Пиры")))
                                .text_size(px(11.0))
                                .text_color(p.text_2),
                        ),
                );

            if let Some(err) = trk.error.as_deref() {
                card = card.child(
                    text(present::human_error_in(lang, err))
                        .text_size(px(11.0))
                        .text_color(p.red),
                );
            } else if let Some(warn) = trk.warning.as_deref() {
                card = card.child(
                    text(present::human_error_in(lang, warn))
                        .text_size(px(11.0))
                        .text_color(p.amber),
                );
            }

            col = col.child(card);
        }

        col.into_element()
    })
}

// ===============================================================================================
// Pieces Tab (NSH Canvas Heatmap)
// ===============================================================================================

fn pieces_tab(state: AppState, docked_bottom: bool) -> impl IntoElement {
    let haves_sig: Signal<Option<Haves>> = signal(None);
    let info_sig: Signal<Option<TorrentInfo>> = signal(None);

    {
        let st = state.clone();
        effect(move || {
            let hash = st.selected_hash.get();
            let _ = st.snapshot.get();
            if let Some(h) = hash {
                let b1 = st.backend.clone();
                let h1 = h.clone();
                spawn(async move {
                    if let Ok(hv) = b1.haves(&h1).await {
                        haves_sig.set(Some(hv));
                    }
                });
                let b2 = st.backend.clone();
                spawn(async move {
                    if let Ok(info) = b2.torrent_info(&h).await {
                        info_sig.set(Some(info));
                    }
                });
            } else {
                haves_sig.set(None);
                info_sig.set(None);
            }
        });
    }

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let haves = haves_sig.get();
        let info = info_sig.get();

        let total = haves
            .as_ref()
            .map(|h| h.pieces)
            .or_else(|| info.as_ref().map(|i| i.pieces))
            .unwrap_or(0);
        let have_count = haves
            .as_ref()
            .map(|h| (0..h.pieces).filter(|&i| h.has(i)).count() as u32)
            .unwrap_or(0);
        let piece_len = info.as_ref().map(|i| i.piece_length).unwrap_or(0);
        let pct = if total > 0 {
            have_count as f64 / total as f64
        } else {
            0.0
        };

        let canvas_w: f32 = if docked_bottom { 640.0 } else { 340.0 };
        let cols: usize = if docked_bottom { 64 } else { 32 };
        let max_cells = cols * 16;
        let cell_count = if total == 0 {
            0
        } else {
            (total as usize).min(max_cells)
        };
        let rows = if cell_count == 0 {
            1
        } else {
            cell_count.div_ceil(cols)
        };
        let gap: f32 = 2.0;
        let cell_w = ((canvas_w - gap * (cols as f32 - 1.0)) / cols as f32).max(2.0);
        let cell_h: f32 = 8.0;
        let canvas_h = (rows as f32 * (cell_h + gap)).max(24.0);

        let painter = build_piece_heatmap(
            haves.as_ref(),
            total,
            cell_count,
            cols,
            cell_w,
            cell_h,
            gap,
            p.green,
            p.piece_miss,
        );

        view()
            .flex_col()
            .gap_3()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        text(format!(
                            "{}: {} / {} ({})",
                            tr(lang, "Pieces", "Части"),
                            format::grouped_in(lang, have_count as u64),
                            format::grouped_in(lang, total as u64),
                            format::percent_in(lang, pct)
                        ))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text),
                    )
                    .child(
                        text(format!(
                            "{}: {}",
                            tr(lang, "Piece size", "Размер части"),
                            format::bytes_in(lang, piece_len)
                        ))
                        .text_size(px(11.5))
                        .text_color(p.text_2),
                    ),
            )
            .child(
                view()
                    .p_2()
                    .rounded(px(8.0))
                    .bg(p.card)
                    .border_1()
                    .border_color(p.line)
                    .child(canvas(painter).w(px(canvas_w)).h(px(canvas_h))),
            )
            .into_element()
    })
}

#[allow(clippy::too_many_arguments)]
fn build_piece_heatmap(
    haves: Option<&Haves>,
    total: u32,
    cell_count: usize,
    cols: usize,
    cell_w: f32,
    cell_h: f32,
    gap: f32,
    have_col: Hsla,
    miss_col: Hsla,
) -> Painter {
    let mut painter = Painter::new();
    if total == 0 || cell_count == 0 {
        return painter;
    }

    for cell in 0..cell_count {
        let start = (cell as u64 * total as u64 / cell_count as u64) as u32;
        let end = (((cell + 1) as u64 * total as u64) / cell_count as u64)
            .max(start as u64 + 1)
            .min(total as u64) as u32;

        let frac = match haves {
            Some(hv) => {
                let mut got = 0u32;
                for idx in start..end {
                    if hv.has(idx) {
                        got += 1;
                    }
                }
                got as f32 / (end - start).max(1) as f32
            }
            None => 0.0,
        };

        let col = if frac >= 0.999 {
            have_col
        } else if frac <= 0.001 {
            miss_col
        } else {
            theme::mix(have_col, miss_col, frac)
        };

        let c = (cell % cols) as f32;
        let r = (cell / cols) as f32;
        let x = c * (cell_w + gap);
        let y = r * (cell_h + gap);

        painter = painter.fill_color(col).fill_rect(x, y, cell_w, cell_h);
    }

    painter
}

// ===============================================================================================
// Options Tab
// ===============================================================================================

fn options_tab(state: AppState) -> impl IntoElement {
    let dl_draft = signal(String::new());
    let ul_draft = signal(String::new());
    let ratio_draft = signal(String::new());

    {
        let st = state.clone();
        effect(move || {
            let _hash = st.selected_hash.get();
            if let Some(t) = untracked(|| selected_torrent(&st)) {
                dl_draft.set(t.down_limit_kib.map(|v| v.to_string()).unwrap_or_default());
                ul_draft.set(t.up_limit_kib.map(|v| v.to_string()).unwrap_or_default());
                ratio_draft.set(
                    t.ratio_limit
                        .map(|v| format!("{v:.2}"))
                        .unwrap_or_default(),
                );
            }
        });
    }

    let st_form = state.clone();
    dynamic(move || {
        let p = current_palette(&st_form);
        let lang = st_form.lang.get();
        let Some(t) = selected_torrent(&st_form) else {
            return view().into_element();
        };

        let hash_apply = t.info_hash.clone();
        let peer_lim = t.peer_limit;
        let st_apply = st_form.clone();
        let saved_msg = tr(lang, "Saved", "Сохранено").to_owned();

        let hash_seq = t.info_hash.clone();
        let seq_on = t.sequential;
        let st_seq = st_form.clone();

        let hash_fl = t.info_hash.clone();
        let fl_on = t.first_last_pieces;
        let st_fl = st_form.clone();

        let hash_ss = t.info_hash.clone();
        let ss_on = t.super_seeding;
        let st_ss = st_form.clone();

        let hash_rename = t.info_hash.clone();
        let cur_name = t.name.clone();
        let st_rename = st_form.clone();

        let hash_reloc = t.info_hash.clone();
        let is_air = t.kind == crate::api::Kind::Air;
        let st_reloc = st_form.clone();

        let mut tags_row = view().flex_row().flex_wrap().gap_1();
        if let Some(cat) = t.category.clone() {
            tags_row = tags_row.child(chip(cat, p.k.opacity(0.18), p.text));
        } else {
            tags_row = tags_row.child(chip(
                tr(lang, "Uncategorized", "Без категории").to_owned(),
                p.raise_2,
                p.text_3,
            ));
        }
        for tag in t.tags.iter() {
            tags_row = tags_row.child(chip(format!("#{tag}"), p.raise_2, p.text_2));
        }

        view()
            .flex_col()
            .gap_3()
            // Speed & ratio limits
            .child(
                view()
                    .p_2()
                    .rounded(px(8.0))
                    .bg(p.card)
                    .border_1()
                    .border_color(p.line)
                    .flex_col()
                    .gap_2()
                    .child(section_label(tr(lang, "Limits", "Ограничения"), &p))
                    .child(labeled_input(
                        tr(lang, "Download limits", "Лимит загрузки"),
                        dl_draft,
                        tr(lang, "Unlimited", "Без лимита"),
                        &p,
                    ))
                    .child(labeled_input(
                        tr(lang, "Upload limits", "Лимит отдачи"),
                        ul_draft,
                        tr(lang, "Unlimited", "Без лимита"),
                        &p,
                    ))
                    .child(labeled_input(
                        tr(lang, "Ratio", "Рейтинг"),
                        ratio_draft,
                        tr(lang, "Unlimited", "Без лимита"),
                        &p,
                    ))
                    .child(
                        view().flex_row().justify_end().child(action_pill(
                            tr(lang, "Apply", "Применить"),
                            p.k,
                            p.k_ink,
                            move || {
                                let dl = dl_draft.get_untracked().trim().parse::<u32>().ok().filter(|&v| v > 0);
                                let ul = ul_draft.get_untracked().trim().parse::<u32>().ok().filter(|&v| v > 0);
                                let ratio = ratio_draft
                                    .get_untracked()
                                    .trim()
                                    .replace(',', ".")
                                    .parse::<f32>()
                                    .ok()
                                    .filter(|&v| v >= 0.0);
                                let b = st_apply.backend.clone();
                                let h = hash_apply.clone();
                                let st_t = st_apply.clone();
                                let ok_msg = saved_msg.clone();
                                spawn(async move {
                                    let r1 = b.set_torrent_limits(&h, ul, dl, peer_lim).await;
                                    let r2 = b.set_ratio(&h, ratio).await;
                                    if let Err(e) = r1.and(r2) {
                                        st_t.push_toast(format!("{e:#}"), ToastTone::Error);
                                    } else {
                                        st_t.push_toast(ok_msg, ToastTone::Success);
                                    }
                                });
                            },
                        )),
                    ),
            )
            // Toggles
            .child(
                view()
                    .p_2()
                    .rounded(px(8.0))
                    .bg(p.card)
                    .border_1()
                    .border_color(p.line)
                    .flex_col()
                    .gap_2()
                    .child(toggle_row(
                        tr(lang, "Sequential download", "Последовательная загрузка"),
                        seq_on,
                        &p,
                        move || {
                            let b = st_seq.backend.clone();
                            let h = hash_seq.clone();
                            let st_t = st_seq.clone();
                            spawn(async move {
                                if let Err(e) = b.set_sequential(&h, !seq_on).await {
                                    st_t.push_toast(format!("{e:#}"), ToastTone::Error);
                                }
                            });
                        },
                    ))
                    .child(toggle_row(
                        tr(lang, "First and last pieces first", "Сначала крайние части"),
                        fl_on,
                        &p,
                        move || {
                            let b = st_fl.backend.clone();
                            let h = hash_fl.clone();
                            let st_t = st_fl.clone();
                            spawn(async move {
                                if let Err(e) = b.set_first_last_pieces(&h, !fl_on).await {
                                    st_t.push_toast(format!("{e:#}"), ToastTone::Error);
                                }
                            });
                        },
                    ))
                    .child(toggle_row(
                        tr(lang, "Super seeding", "Суперсидирование"),
                        ss_on,
                        &p,
                        move || {
                            let b = st_ss.backend.clone();
                            let h = hash_ss.clone();
                            let st_t = st_ss.clone();
                            spawn(async move {
                                if let Err(e) = b.set_super_seeding(&h, !ss_on).await {
                                    st_t.push_toast(format!("{e:#}"), ToastTone::Error);
                                }
                            });
                        },
                    )),
            )
            // Category & tags + Rename/Relocate
            .child(
                view()
                    .p_2()
                    .rounded(px(8.0))
                    .bg(p.card)
                    .border_1()
                    .border_color(p.line)
                    .flex_col()
                    .gap_2()
                    .child(section_label(tr(lang, "Category", "Категория"), &p))
                    .child(tags_row)
                    .child(
                        view()
                            .flex_row()
                            .gap_2()
                            .child(action_pill(
                                tr(lang, "Rename…", "Переименовать…"),
                                p.raise_2,
                                p.text,
                                move || {
                                    st_rename.open_dialog(ActiveDialog::Rename {
                                        hash: hash_rename.clone(),
                                        current_name: cur_name.clone(),
                                    });
                                },
                            ))
                            .child(action_pill(
                                if is_air {
                                    tr(lang, "Relocate…", "Указать папку…")
                                } else {
                                    tr(lang, "Move storage…", "Переместить файлы…")
                                },
                                p.raise_2,
                                p.text,
                                move || {
                                    st_reloc.open_dialog(ActiveDialog::Relocate {
                                        hash: hash_reloc.clone(),
                                        is_air,
                                    });
                                },
                            )),
                    ),
            )
            .into_element()
    })
}

// ===============================================================================================
// Journal Tab
// ===============================================================================================

fn journal_tab(state: AppState) -> impl IntoElement {
    let events_sig: Signal<Vec<EngineEvent>> = signal(Vec::new());

    {
        let st = state.clone();
        effect(move || {
            let _ = st.selected_hash.get();
            let _ = st.snapshot.get();
            let backend = st.backend.clone();
            spawn(async move {
                if let Ok(ev) = backend.engine_events().await {
                    events_sig.set(ev);
                }
            });
        });
    }

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let now = now_unix();
        let sel_hash = state.selected_hash.get();
        let all_events = events_sig.get();

        let filtered: Vec<EngineEvent> = all_events
            .into_iter()
            .filter(|e| match (&sel_hash, &e.info_hash) {
                (Some(h), Some(eh)) => eh == h,
                (_, None) => true,
                _ => false,
            })
            .take(80)
            .collect();

        if !filtered.is_empty() {
            let mut col = view().flex_col().gap(px(4.0));
            for ev in filtered {
                let kind_col = match ev.kind {
                    EventKind::TorrentError
                    | EventKind::TrackerError
                    | EventKind::SessionError
                    | EventKind::AdapterLost => p.red,
                    EventKind::DownloadDone
                    | EventKind::CheckDone
                    | EventKind::FirstCopy
                    | EventKind::AdapterBack => p.green,
                    _ => p.text_2,
                };
                col = col.child(
                    view()
                        .flex_row()
                        .items_start()
                        .gap_2()
                        .px_2()
                        .py(px(4.0))
                        .rounded(px(5.0))
                        .bg(p.card)
                        .child(
                            text(format::journal_time_in(lang, ev.at_unix, now))
                                .w(px(52.0))
                                .text_size(px(10.5))
                                .font_family(theme::MONO)
                                .text_color(p.text_3),
                        )
                        .child(
                            text(present::engine_text_in(lang, &ev.text))
                                .flex_1()
                                .text_size(px(11.5))
                                .text_color(kind_col),
                        ),
                );
            }
            return col.into_element();
        }

        // Fallback to recent engine log lines from state.logs
        let logs = state.logs.get();
        if logs.is_empty() {
            return empty_hint(tr(lang, "Journal", "Журнал"), &p).into_element();
        }

        let mut col = view().flex_col().gap(px(4.0));
        for line in logs.iter().rev().take(60) {
            col = col.child(
                view()
                    .flex_row()
                    .items_start()
                    .gap_2()
                    .px_2()
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .bg(p.card)
                    .child(
                        text(line.level.as_str())
                            .w(px(42.0))
                            .text_size(px(10.0))
                            .font_family(theme::MONO)
                            .text_color(p.text_3),
                    )
                    .child(
                        text(line.text.clone())
                            .flex_1()
                            .text_size(px(11.0))
                            .text_color(p.text_2),
                    ),
            );
        }
        col.into_element()
    })
}

// ===============================================================================================
// Sources Tab (HTTP Web Seeds)
// ===============================================================================================

fn sources_tab(state: AppState) -> impl IntoElement {
    let sources_sig: Signal<Vec<HttpSource>> = signal(Vec::new());

    {
        let st = state.clone();
        effect(move || {
            if let Some(h) = st.selected_hash.get() {
                let backend = st.backend.clone();
                spawn(async move {
                    if let Ok(list) = backend.web_seeds(&h).await {
                        sources_sig.set(list);
                    }
                });
            } else {
                sources_sig.set(Vec::new());
            }
        });
    }

    dynamic(move || {
        let p = current_palette(&state);
        let lang = state.lang.get();
        let list = sources_sig.get();
        if list.is_empty() {
            return empty_hint(tr(lang, "Sources", "Источники"), &p).into_element();
        }
        let mut col = view().flex_col().gap(px(4.0));
        for src in list {
            col = col.child(
                view()
                    .p_2()
                    .rounded(px(6.0))
                    .bg(p.card)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        text(src.url)
                            .text_size(px(11.5))
                            .font_family(theme::MONO)
                            .text_color(p.text_2)
                            .number_of_lines(2),
                    ),
            );
        }
        col.into_element()
    })
}

// ===============================================================================================
// Shared Small UI Primitives
// ===============================================================================================

fn section_label(label: &'static str, p: &Palette) -> impl IntoElement {
    text(label)
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.text_3)
}

fn empty_hint(label: &'static str, p: &Palette) -> impl IntoElement {
    view()
        .py_6()
        .items_center()
        .justify_center()
        .child(text(label).text_size(px(12.0)).text_color(p.text_3))
}

fn col_hdr(label: &'static str, width: f32, p: &Palette) -> impl IntoElement {
    text(label)
        .w(px(width))
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.text_3)
}

fn kv_pair_row(
    k1: &'static str,
    v1: String,
    k2: &'static str,
    v2: String,
    p: &Palette,
) -> impl IntoElement {
    view()
        .flex_row()
        .gap_3()
        .child(
            view()
                .flex_1()
                .flex_col()
                .child(text(k1).text_size(px(10.5)).text_color(p.text_3))
                .child(
                    text(v1)
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text),
                ),
        )
        .child(
            view()
                .flex_1()
                .flex_col()
                .child(text(k2).text_size(px(10.5)).text_color(p.text_3))
                .child(
                    text(v2)
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text),
                ),
        )
}

fn kv_single_row(k: &'static str, v: String, p: &Palette) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(text(k).text_size(px(11.0)).text_color(p.text_3))
        .child(
            text(v)
                .text_size(px(11.5))
                .text_color(p.text_2)
                .number_of_lines(1),
        )
}

fn small_icon_btn(
    icon_key: &'static str,
    color: Hsla,
    hover_bg: Hsla,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .w(px(22.0))
        .h(px(22.0))
        .rounded(px(4.0))
        .items_center()
        .justify_center()
        .hover(move |s| s.bg(hover_bg))
        .active(|s| s.opacity(0.7))
        .on_press(on_click)
        .child(icons::line_icon(icon_key, icons::S, color))
}

fn action_pill(
    label: &'static str,
    bg_col: Hsla,
    fg_col: Hsla,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .px_3()
        .py(px(5.0))
        .rounded(px(6.0))
        .bg(bg_col)
        .active(|s| s.opacity(0.75))
        .on_press(on_click)
        .child(
            text(label)
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg_col),
        )
}

fn chip(label: String, bg_col: Hsla, fg_col: Hsla) -> impl IntoElement {
    view()
        .px_2()
        .py(px(2.0))
        .rounded(px(4.0))
        .bg(bg_col)
        .child(text(label).text_size(px(11.0)).text_color(fg_col))
}

fn labeled_input(
    label: &'static str,
    sig: Signal<String>,
    placeholder: &'static str,
    p: &Palette,
) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(text(label).text_size(px(11.5)).text_color(p.text_2))
        .child(
            input()
                .value(move || sig.get())
                .on_change(move |v: &str| sig.set(v.to_owned()))
                .placeholder(placeholder)
                .w(px(120.0))
                .px_2()
                .py(px(4.0))
                .rounded(px(5.0))
                .border_1()
                .border_color(p.line_2)
                .bg(p.bg_2)
                .text_size(px(11.5))
                .text_color(p.text),
        )
}

fn toggle_row(
    label: &'static str,
    checked: bool,
    p: &Palette,
    on_toggle: impl Fn() + 'static,
) -> impl IntoElement {
    let track_bg = if checked { p.k } else { p.raise_3 };
    let thumb_bg = if checked { p.k_ink } else { p.text_2 };

    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .py(px(2.0))
        .active(|s| s.opacity(0.75))
        .on_press(on_toggle)
        .child(text(label).text_size(px(12.0)).text_color(p.text))
        .child(
            view()
                .w(px(32.0))
                .h(px(18.0))
                .rounded(px(9.0))
                .p(px(2.0))
                .bg(track_bg)
                .flex_row()
                .items_center()
                .justify_end()
                .when(!checked, |v| v.justify_start())
                .child(view().w(px(14.0)).h(px(14.0)).rounded(px(7.0)).bg(thumb_bg)),
        )
}
