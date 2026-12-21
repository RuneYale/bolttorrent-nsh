//! RSS screen: feed subscriptions, add/refresh controls, and article list with one-click download.

use nsh_base::input;
use nsh_core::prelude::*;

use crate::{
    api::{Kind, RssFeed, RssItem},
    format,
    i18n::tr,
    state::{ActiveDialog, AppState, ToastTone},
    theme::{self, Palette},
};

fn palette_of(state: &AppState) -> Palette {
    let look = state.look.get();
    let d = state.theme_mode.get().is_dark(dark());
    let preset = state.preset.get();
    let t = theme::tokens(look, d, preset.as_deref());
    Palette::of(&t, d, Kind::Intake, false, look, None)
}

/// RSS feeds & articles view.
pub fn rss_view(state: AppState) -> impl IntoElement {
    let feeds: Signal<Vec<RssFeed>> = signal(Vec::new());
    let items: Signal<Vec<RssItem>> = signal(Vec::new());
    let selected_feed: Signal<Option<String>> = signal(None);
    let new_url = signal(String::new());

    let reload = {
        let st = state.clone();
        move || {
            let s = st.clone();
            let sel = selected_feed.get_untracked();
            spawn(async move {
                if let Ok(f) = s.backend.rss_feeds().await {
                    feeds.set(f);
                }
                if let Ok(it) = s.backend.rss_items(sel).await {
                    items.set(it);
                }
            });
        }
    };
    reload();

    let st_eff = state.clone();
    effect(move || {
        let _rev = st_eff.rss_rev.get();
        let sel = selected_feed.get();
        let s = st_eff.clone();
        spawn(async move {
            if let Ok(f) = s.backend.rss_feeds().await {
                feeds.set(f);
            }
            if let Ok(it) = s.backend.rss_items(sel).await {
                items.set(it);
            }
        });
    });

    let st_left = state.clone();
    let st_right = state.clone();
    let st_div = state.clone();

    view()
        .flex_1()
        .flex_row()
        .overflow_hidden()
        // Left: feeds rail
        .child(
            view()
                .w(px(260.0))
                .flex_col()
                .p_3()
                .gap_3()
                .border_r_1()
                .border_color(move || palette_of(&st_div).line)
                .bg(move || palette_of(&st_left).bg_2)
                .child(add_feed_bar(state.clone(), new_url))
                .child(
                    scroll().flex_1().child(dynamic({
                        let st = state.clone();
                        move || render_feeds(st.clone(), feeds.get(), selected_feed).into_element()
                    })),
                ),
        )
        // Right: articles list
        .child(
            scroll().flex_1().child(
                view()
                    .flex_col()
                    .p_5()
                    .gap_2()
                    .child(dynamic(move || {
                        render_items(st_right.clone(), items.get()).into_element()
                    })),
            ),
        )
}

fn add_feed_bar(state: AppState, new_url: Signal<String>) -> impl IntoElement {
    let st_bg = state.clone();
    let st_border = state.clone();
    let st_fg = state.clone();
    let st_ph = state.clone();
    let st_add = state.clone();
    let st_ref = state.clone();

    view()
        .flex_col()
        .gap_2()
        .child(
            view()
                .h(px(32.0))
                .px_2()
                .rounded(px(6.0))
                .border_1()
                .border_color(move || palette_of(&st_border).line_2)
                .bg(move || palette_of(&st_bg).raise)
                .justify_center()
                .child(
                    input()
                        .flex_1()
                        .text_size(px(12.0))
                        .text_color(move || palette_of(&st_fg).text)
                        .placeholder(move || {
                            tr(st_ph.lang.get(), "Feed URL…", "URL ленты…").to_owned()
                        })
                        .value(move || new_url.get())
                        .on_change(move |t: &str| new_url.set(t.to_owned())),
                ),
        )
        .child(
            view()
                .flex_row()
                .gap_2()
                .child(
                    view()
                        .flex_1()
                        .h(px(28.0))
                        .rounded(px(6.0))
                        .bg(move || palette_of(&st_add).green)
                        .items_center()
                        .justify_center()
                        .on_press({
                            let st = state.clone();
                            move || {
                                let url = new_url.get_untracked().trim().to_owned();
                                if url.is_empty() {
                                    return;
                                }
                                new_url.set(String::new());
                                let s = st.clone();
                                spawn(async move {
                                    match s.backend.rss_add_feed(url, None).await {
                                        Ok(_) => s.rss_rev.update(|n| *n = n.wrapping_add(1)),
                                        Err(e) => s.push_toast(format!("{e:#}"), ToastTone::Error),
                                    }
                                });
                            }
                        })
                        .child(
                            text(move || tr(state.lang.get(), "Add feed", "Добавить").to_owned())
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(move || palette_of(&state).green_ink),
                        ),
                )
                .child({
                    let st_r1 = st_ref.clone();
                    let st_r2 = st_ref.clone();
                    let st_r3 = st_ref.clone();
                    let st_r4 = st_ref.clone();
                    view()
                        .px_3()
                        .h(px(28.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(move || palette_of(&st_r1).line_2)
                        .bg(move || palette_of(&st_r2).raise_2)
                        .items_center()
                        .justify_center()
                        .on_press({
                            let st = st_ref.clone();
                            move || {
                                let s = st.clone();
                                spawn(async move {
                                    let _ = s.backend.rss_refresh(None).await;
                                    s.rss_rev.update(|n| *n = n.wrapping_add(1));
                                });
                            }
                        })
                        .child(
                            text(move || tr(st_r3.lang.get(), "Refresh", "Обновить").to_owned())
                                .text_size(px(12.0))
                                .text_color(move || palette_of(&st_r4).text),
                        )
                }),
        )
}

fn render_feeds(
    state: AppState,
    feeds: Vec<RssFeed>,
    selected: Signal<Option<String>>,
) -> impl IntoElement {
    let lang = state.lang.get();
    let pal = palette_of(&state);
    let cur = selected.get();

    let mut col = view().flex_col().gap_1().child(
        view()
            .px_3()
            .py_2()
            .rounded(px(6.0))
            .bg(if cur.is_none() { pal.sel } else { pal.bg_2.opacity(0.0) })
            .on_press(move || selected.set(None))
            .child(
                text(tr(lang, "All feeds", "Все ленты"))
                    .text_size(px(13.0))
                    .text_color(pal.text),
            ),
    );

    for feed in feeds {
        let is_sel = cur.as_deref() == Some(feed.id.as_str());
        let fid = feed.id.clone();
        col = col.child(
            view()
                .px_3()
                .py_2()
                .rounded(px(6.0))
                .bg(if is_sel { pal.sel } else { pal.bg_2.opacity(0.0) })
                .flex_row()
                .items_center()
                .justify_between()
                .on_press(move || selected.set(Some(fid.clone())))
                .child(
                    text(feed.name.clone())
                        .text_size(px(13.0))
                        .text_color(pal.text),
                )
                .child(
                    text(feed.items.to_string())
                        .text_size(px(11.0))
                        .text_color(pal.text_2),
                ),
        );
    }
    col
}

fn render_items(state: AppState, items: Vec<RssItem>) -> impl IntoElement {
    let lang = state.lang.get();
    let pal = palette_of(&state);

    if items.is_empty() {
        return view().p_6().child(
            text(tr(lang, "No RSS items yet.", "Записей RSS пока нет."))
                .text_size(px(13.0))
                .text_color(pal.text_2),
        );
    }

    let mut col = view().flex_col().gap_2();
    for item in items {
        let st_dl = state.clone();
        let link = item.link.clone();
        let meta = match item.size {
            Some(sz) => format::bytes_in(lang, sz),
            None => "—".to_owned(),
        };

        col = col.child(
            view()
                .p_3()
                .rounded(px(8.0))
                .border_1()
                .border_color(pal.line)
                .bg(pal.surface)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    view()
                        .flex_1()
                        .flex_col()
                        .gap_1()
                        .child(
                            text(item.title)
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.text),
                        )
                        .child(text(meta).text_size(px(11.0)).text_color(pal.text_2)),
                )
                .child(
                    view()
                        .px_3()
                        .py_1()
                        .rounded(px(6.0))
                        .bg(if item.downloaded { pal.raise_2 } else { pal.green })
                        .on_press(move || {
                            st_dl.open_dialog(ActiveDialog::AddTorrent {
                                initial_source: Some(link.clone()),
                            });
                        })
                        .child(
                            text(if item.downloaded {
                                tr(lang, "Added", "Добавлено")
                            } else {
                                tr(lang, "Download", "Скачать")
                            })
                            .text_size(px(12.0))
                            .text_color(if item.downloaded {
                                pal.text_2
                            } else {
                                pal.green_ink
                            }),
                        ),
                ),
        );
    }
    col
}
