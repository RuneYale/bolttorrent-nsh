//! Torrent Search screen: query bar, category filter, and results table with one-click download.

use nsh_base::input;
use nsh_core::prelude::*;

use crate::{
    api::{Kind, SearchResult},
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

/// Search & Plugins view.
pub fn search_view(state: AppState) -> impl IntoElement {
    let query = signal(String::new());
    let category = signal(Option::<String>::None);
    let results: Signal<Vec<SearchResult>> = signal(Vec::new());
    let searching = signal(false);

    let run_search = {
        let st = state.clone();
        move || {
            let q = query.get_untracked().trim().to_owned();
            if q.is_empty() {
                return;
            }
            let cat = category.get_untracked();
            searching.set(true);
            let s = st.clone();
            spawn(async move {
                match s.backend.search(q, cat).await {
                    Ok(resp) => results.set(resp.results),
                    Err(e) => s.push_toast(format!("{e:#}"), ToastTone::Error),
                }
                searching.set(false);
            });
        }
    };

    let st_bar = state.clone();
    let st_res = state.clone();

    view()
        .flex_1()
        .flex_col()
        .p_5()
        .gap_4()
        .overflow_hidden()
        .child(search_header(st_bar, query, searching, run_search))
        .child(
            scroll().flex_1().child(dynamic(move || {
                render_results(st_res.clone(), results.get(), searching.get()).into_element()
            })),
        )
}

fn search_header(
    state: AppState,
    query: Signal<String>,
    searching: Signal<bool>,
    run_search: impl Fn() + Clone + 'static,
) -> impl IntoElement {
    let st_bg = state.clone();
    let st_border = state.clone();
    let st_fg = state.clone();
    let st_ph = state.clone();
    let st_btn = state.clone();
    let run_submit = run_search.clone();

    view()
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            view()
                .flex_1()
                .h(px(36.0))
                .px_3()
                .rounded(px(8.0))
                .border_1()
                .border_color(move || palette_of(&st_border).line_2)
                .bg(move || palette_of(&st_bg).surface)
                .justify_center()
                .child(
                    input()
                        .flex_1()
                        .text_size(px(13.0))
                        .text_color(move || palette_of(&st_fg).text)
                        .placeholder(move || {
                            tr(
                                st_ph.lang.get(),
                                "Search torrents across plugins…",
                                "Поиск торрентов по плагинам…",
                            )
                            .to_owned()
                        })
                        .value(move || query.get())
                        .on_change(move |t: &str| query.set(t.to_owned()))
                        .on_submit(move |_: &str| run_submit()),
                ),
        )
        .child(
            view()
                .px_4()
                .h(px(36.0))
                .rounded(px(8.0))
                .bg(move || palette_of(&st_btn).green)
                .items_center()
                .justify_center()
                .active(|s| s.opacity(0.75))
                .on_press(run_search)
                .child(
                    text(move || {
                        let lang = state.lang.get();
                        if searching.get() {
                            tr(lang, "Searching…", "Поиск…").to_owned()
                        } else {
                            tr(lang, "Search", "Найти").to_owned()
                        }
                    })
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(move || palette_of(&state).green_ink),
                ),
        )
}

fn render_results(
    state: AppState,
    results: Vec<SearchResult>,
    searching: bool,
) -> impl IntoElement {
    let lang = state.lang.get();
    let pal = palette_of(&state);

    if searching && results.is_empty() {
        return view().p_6().child(
            text(tr(lang, "Searching…", "Поиск…"))
                .text_size(px(13.0))
                .text_color(pal.text_2),
        );
    }

    if results.is_empty() {
        return view().p_6().child(
            text(tr(
                lang,
                "Enter a query to search configured indexers and plugins.",
                "Введите запрос для поиска по индексаторам и плагинам.",
            ))
            .text_size(px(13.0))
            .text_color(pal.text_2),
        );
    }

    let mut table = view().flex_col().gap_2();
    for hit in results {
        let st_dl = state.clone();
        let link = hit.link.clone();
        let sz = hit
            .size
            .map_or_else(|| "—".to_owned(), |b| format::bytes_in(lang, b));
        let seeds = hit.seeders.map_or_else(|| "—".to_owned(), |n| n.to_string());
        let leech = hit
            .leechers
            .map_or_else(|| "—".to_owned(), |n| n.to_string());

        table = table.child(
            view()
                .p_3()
                .rounded(px(8.0))
                .border_1()
                .border_color(pal.line)
                .bg(pal.surface)
                .flex_row()
                .items_center()
                .gap_3()
                .child(
                    view()
                        .flex_1()
                        .flex_col()
                        .gap_1()
                        .child(
                            text(hit.title)
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.text),
                        )
                        .child(
                            text(format!(
                                "{} · {} · S: {} · L: {}",
                                hit.indexer, sz, seeds, leech
                            ))
                            .text_size(px(11.0))
                            .text_color(pal.text_2),
                        ),
                )
                .child(
                    view()
                        .px_3()
                        .py_1()
                        .rounded(px(6.0))
                        .bg(pal.green)
                        .on_press(move || {
                            st_dl.open_dialog(ActiveDialog::AddTorrent {
                                initial_source: Some(link.clone()),
                            });
                        })
                        .child(
                            text(tr(lang, "Download", "Скачать"))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.green_ink),
                        ),
                ),
        );
    }
    table
}
