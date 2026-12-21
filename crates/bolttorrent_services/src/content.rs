use std::collections::HashMap;

use parking_lot::Mutex;
use bolttorrent_core::TorrentRow;

use crate::state::AppState;

impl AppState {
    /// Content of the largest selected file, cached once per torrent.
    pub fn content_hint(&self, t: &TorrentRow) -> &'static str {
        self.content.get_or(&t.info_hash, || {
            let files = self.engine.files(&t.info_hash).ok()?;
            let list: Vec<_> = files
                .into_iter()
                .filter(|f| f.included)
                .map(|f| (f.path, f.length))
                .collect();
            Some(content_of(&list))
        })
    }
}

/// What the biggest file of a torrent is, by its extension; for the library tiles.
pub fn content_of(files: &[(Vec<String>, u64)]) -> &'static str {
    let Some((path, _)) = files.iter().max_by_key(|(_, len)| *len) else {
        return "other";
    };
    let ext = path
        .last()
        .and_then(|n| n.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mkv" | "mp4" | "avi" | "mov" | "m4v" | "webm" | "ts" | "m2ts" | "wmv" | "mpg" => "video",
        "flac" | "mp3" | "m4a" | "ogg" | "opus" | "wav" | "ape" | "aac" | "wv" | "dsf" => "audio",
        "jpg" | "jpeg" | "png" | "cr2" | "cr3" | "nef" | "arw" | "dng" | "raw" | "tif" | "tiff"
        | "heic" | "webp" => "image",
        "zip" | "rar" | "7z" | "tar" | "gz" | "xz" | "bz2" | "zst" => "archive",
        "iso" | "img" | "vhd" | "vhdx" | "dmg" | "bin" | "mdf" => "disk",
        "pdf" | "epub" | "fb2" | "djvu" | "mobi" | "azw3" | "cbz" | "cbr" => "book",
        "exe" | "msi" | "apk" | "appimage" | "deb" | "rpm" | "pck" => "app",
        _ => "other",
    }
}

/// Content hints are computed once per torrent from its file list.
#[derive(Default)]
pub struct ContentCache(Mutex<HashMap<String, &'static str>>);

impl ContentCache {
    pub fn get_or(
        &self,
        hash: &str,
        compute: impl FnOnce() -> Option<&'static str>,
    ) -> &'static str {
        if let Some(c) = self.0.lock().get(hash) {
            return c;
        }
        match compute() {
            Some(c) => {
                self.0.lock().insert(hash.to_owned(), c);
                c
            }
            None => "other",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_follows_the_biggest_file() {
        let f = |n: &str, l: u64| (vec!["dir".to_owned(), n.to_owned()], l);
        assert_eq!(content_of(&[f("a.nfo", 10), f("movie.MKV", 1000)]), "video");
        assert_eq!(content_of(&[f("disk.iso", 10)]), "disk");
        assert_eq!(content_of(&[f("readme", 10)]), "other");
        assert_eq!(content_of(&[]), "other");
    }
}
