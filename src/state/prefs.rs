//! Persisted UI preferences (`window.json` beside `bolttorrent_services` keys).

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{
    i18n::Lang,
    theme::{Look, ThemeMode},
};

/// Saved UI preferences that survive across launches.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub lang: Lang,
    pub look: Look,
    pub theme_mode: ThemeMode,
    pub preset: Option<String>,
    pub hero_compact: bool,
    pub table_mode: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            lang: Lang::ZhCn,
            look: Look::Tablo,
            theme_mode: ThemeMode::Dark,
            preset: None,
            hero_compact: false,
            table_mode: false,
        }
    }
}

impl Prefs {
    pub fn load_from(path: Option<&Path>) -> Self {
        let Some(path) = path else {
            return Self::default();
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        Self::from_json(&text)
    }

    pub fn from_json(text: &str) -> Self {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(text) else {
            return Self::default();
        };
        let mut prefs = Self::default();
        if let Some(s) = val.get("lang").and_then(|v| v.as_str())
            && let Some(l) = Lang::parse(s)
        {
            prefs.lang = l;
        }
        if let Some(s) = val.get("look").and_then(|v| v.as_str()) {
            prefs.look = match s {
                "classic" => Look::Classic,
                _ => Look::Tablo,
            };
        }
        if let Some(s) = val.get("theme").and_then(|v| v.as_str()) {
            prefs.theme_mode = match s {
                "light" => ThemeMode::Light,
                "dark" => ThemeMode::Dark,
                _ => ThemeMode::System,
            };
        }
        if let Some(s) = val.get("preset").and_then(|v| v.as_str()) {
            prefs.preset = Some(s.to_owned());
        }
        if let Some(b) = val.get("hero_compact").and_then(|v| v.as_bool()) {
            prefs.hero_compact = b;
        }
        if let Some(b) = val.get("table_mode").and_then(|v| v.as_bool()) {
            prefs.table_mode = b;
        }
        prefs
    }

    pub fn save_to(&self, path: Option<&Path>) {
        let Some(path) = path else {
            return;
        };
        let lang = self.lang.as_str().to_owned();
        let look = match self.look {
            Look::Tablo => "tablo",
            Look::Classic => "classic",
        };
        let theme = match self.theme_mode {
            ThemeMode::System => "system",
            ThemeMode::Dark => "dark",
            ThemeMode::Light => "light",
        };
        let preset = self.preset.clone();
        let hero_compact = self.hero_compact;
        let table_mode = self.table_mode;

        let mut obj = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&s).ok())
            .unwrap_or_default();
        obj.insert("lang".into(), serde_json::Value::String(lang));
        obj.insert("look".into(), serde_json::Value::String(look.into()));
        obj.insert("theme".into(), serde_json::Value::String(theme.into()));
        if let Some(p) = preset {
            obj.insert("preset".into(), serde_json::Value::String(p));
        } else {
            obj.remove("preset");
        }
        obj.insert("hero_compact".into(), serde_json::Value::Bool(hero_compact));
        obj.insert("table_mode".into(), serde_json::Value::Bool(table_mode));

        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&obj) {
            let _ = std::fs::write(path, json);
        }
    }
}
