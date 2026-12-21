//! Tablo look main content area: Hero tile row + Torrent list.
//!
//! `views/mod.rs` places the Details panel beside `tablo_view` when `state.details_open` is true,
//! keeping zero cross-module compile dependencies during parallel development.

pub mod hero;
pub mod list;

use nsh_core::prelude::*;

use crate::state::AppState;

/// Renders Tablo's main column (Hero tiles + Filter/Search/List).
pub fn tablo_view(state: AppState) -> impl IntoElement {
    view()
        .flex_1()
        .min_w_0()
        .flex_col()
        .overflow_hidden()
        .child(hero::hero_view(state.clone()))
        .child(list::list_view(state))
}
