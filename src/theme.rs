//! BoltTorrent design system for NSH: Tablo & Classic looks, 14 curated dark/light presets,
//! 10 accent swatches, WCAG contrast solver, typography, and Windows layout metrics.

use nsh_core::prelude::*;
use serde::{Deserialize, Serialize};

use crate::api::{Kind, ThemePref};
use crate::i18n::{Lang, tr};

// ---- Look, ThemeMode, Density, Corners, PresetId ----------------------------------------------

/// The two visual looks of the main window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Look {
    /// Tile hero + spacious list/table + right inspector.
    #[default]
    Tablo,
    /// Traditional torrent client: menu bar, toolbar, filter sidebar, dense table, bottom pane.
    Classic,
}

impl Look {
    pub fn parse(s: &str) -> Option<Look> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tablo" => Some(Look::Tablo),
            "classic" => Some(Look::Classic),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Look::Tablo => "tablo",
            Look::Classic => "classic",
        }
    }
}

/// Light / dark / follow-system mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    System,
    Dark,
    Light,
}

impl ThemeMode {
    pub fn parse(s: &str) -> Option<ThemeMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "system" | "auto" => Some(ThemeMode::System),
            "dark" => Some(ThemeMode::Dark),
            "light" => Some(ThemeMode::Light),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ThemeMode::System => "system",
            ThemeMode::Dark => "dark",
            ThemeMode::Light => "light",
        }
    }

    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            ThemeMode::System => system_dark,
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
        }
    }
}

impl From<ThemePref> for ThemeMode {
    fn from(p: ThemePref) -> Self {
        match p {
            ThemePref::System => ThemeMode::System,
            ThemePref::Dark => ThemeMode::Dark,
            ThemePref::Light => ThemeMode::Light,
        }
    }
}

impl From<ThemeMode> for ThemePref {
    fn from(m: ThemeMode) -> Self {
        match m {
            ThemeMode::System => ThemePref::System,
            ThemeMode::Dark => ThemePref::Dark,
            ThemeMode::Light => ThemePref::Light,
        }
    }
}

/// Row spacing density.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Density {
    Compact,
    #[default]
    Normal,
    Comfortable,
}

impl Density {
    pub const ALL: [Density; 3] = [Density::Compact, Density::Normal, Density::Comfortable];

    pub fn factor(self) -> f32 {
        match self {
            Density::Compact => 0.85,
            Density::Normal => 1.0,
            Density::Comfortable => 1.15,
        }
    }

    pub fn row_h(self, base: f32) -> f32 {
        (base * self.factor()).round()
    }
}

/// Corner roundness style.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CornerStyle {
    #[default]
    Rounded,
    Soft,
    Square,
}

impl CornerStyle {
    pub const ALL: [CornerStyle; 3] = [CornerStyle::Rounded, CornerStyle::Soft, CornerStyle::Square];

    pub fn factor(self) -> f32 {
        match self {
            CornerStyle::Rounded => 1.0,
            CornerStyle::Soft => 0.55,
            CornerStyle::Square => 0.2,
        }
    }

    pub fn radius(self, base: f32) -> Points {
        let f = self.factor();
        if f == 1.0 || base <= 3.0 {
            px(base)
        } else {
            px((((base * f) * 2.0).round() / 2.0).max(2.0))
        }
    }
}

/// All 14 built-in theme presets across Tablo & Classic (dark & light).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PresetId {
    #[default]
    Night,
    Graphite,
    Midnight,
    Contrast,
    Paper,
    Sand,
    Chalk,
    ClassicDark,
    Fjord,
    Oled,
    ClassicContrast,
    ClassicLight,
    Frost,
    Parchment,
}

impl PresetId {
    pub const ALL: [PresetId; 14] = [
        PresetId::Night,
        PresetId::Graphite,
        PresetId::Midnight,
        PresetId::Contrast,
        PresetId::Paper,
        PresetId::Sand,
        PresetId::Chalk,
        PresetId::ClassicDark,
        PresetId::Fjord,
        PresetId::Oled,
        PresetId::ClassicContrast,
        PresetId::ClassicLight,
        PresetId::Frost,
        PresetId::Parchment,
    ];

    pub fn parse(s: &str) -> Option<PresetId> {
        match s.trim().to_ascii_lowercase().as_str() {
            "night" => Some(PresetId::Night),
            "graphite" => Some(PresetId::Graphite),
            "midnight" => Some(PresetId::Midnight),
            "contrast" => Some(PresetId::Contrast),
            "paper" => Some(PresetId::Paper),
            "sand" => Some(PresetId::Sand),
            "chalk" => Some(PresetId::Chalk),
            "classic-dark" => Some(PresetId::ClassicDark),
            "fjord" => Some(PresetId::Fjord),
            "oled" => Some(PresetId::Oled),
            "classic-contrast" => Some(PresetId::ClassicContrast),
            "classic-light" => Some(PresetId::ClassicLight),
            "frost" => Some(PresetId::Frost),
            "parchment" => Some(PresetId::Parchment),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PresetId::Night => "night",
            PresetId::Graphite => "graphite",
            PresetId::Midnight => "midnight",
            PresetId::Contrast => "contrast",
            PresetId::Paper => "paper",
            PresetId::Sand => "sand",
            PresetId::Chalk => "chalk",
            PresetId::ClassicDark => "classic-dark",
            PresetId::Fjord => "fjord",
            PresetId::Oled => "oled",
            PresetId::ClassicContrast => "classic-contrast",
            PresetId::ClassicLight => "classic-light",
            PresetId::Frost => "frost",
            PresetId::Parchment => "parchment",
        }
    }

    pub fn look(self) -> Look {
        match self {
            PresetId::Night
            | PresetId::Graphite
            | PresetId::Midnight
            | PresetId::Contrast
            | PresetId::Paper
            | PresetId::Sand
            | PresetId::Chalk => Look::Tablo,
            _ => Look::Classic,
        }
    }

    pub fn dark(self) -> bool {
        matches!(
            self,
            PresetId::Night
                | PresetId::Graphite
                | PresetId::Midnight
                | PresetId::Contrast
                | PresetId::ClassicDark
                | PresetId::Fjord
                | PresetId::Oled
                | PresetId::ClassicContrast
        )
    }

    pub fn default_for(look: Look, dark: bool) -> PresetId {
        match (look, dark) {
            (Look::Tablo, true) => PresetId::Night,
            (Look::Tablo, false) => PresetId::Paper,
            (Look::Classic, true) => PresetId::ClassicDark,
            (Look::Classic, false) => PresetId::ClassicLight,
        }
    }

    pub fn name(self, l: Lang) -> &'static str {
        let (en, ru) = match self {
            PresetId::Night => ("Night", "Ночь"),
            PresetId::Graphite => ("Graphite", "Графит"),
            PresetId::Midnight => ("Midnight", "Полночь"),
            PresetId::Contrast | PresetId::ClassicContrast => {
                ("High contrast", "Высокий контраст")
            }
            PresetId::Paper => ("Paper", "Бумага"),
            PresetId::Sand => ("Sand", "Песок"),
            PresetId::Chalk => ("Chalk", "Мел"),
            PresetId::ClassicDark => ("Dark", "Тёмная"),
            PresetId::Fjord => ("Fjord", "Фьорд"),
            PresetId::Oled => ("OLED black", "OLED-чёрная"),
            PresetId::ClassicLight => ("Light", "Светлая"),
            PresetId::Frost => ("Frost", "Иней"),
            PresetId::Parchment => ("Parchment", "Пергамент"),
        };
        tr(l, en, ru)
    }

    pub fn tokens(self) -> Tokens {
        match self {
            PresetId::Night => DARK,
            PresetId::Graphite => GRAPHITE,
            PresetId::Midnight => MIDNIGHT,
            PresetId::Contrast => TABLO_CONTRAST,
            PresetId::Paper => LIGHT,
            PresetId::Sand => SAND,
            PresetId::Chalk => CHALK,
            PresetId::ClassicDark => CLASSIC_DARK,
            PresetId::Fjord => FJORD,
            PresetId::Oled => OLED,
            PresetId::ClassicContrast => CLASSIC_CONTRAST,
            PresetId::ClassicLight => CLASSIC_LIGHT,
            PresetId::Frost => FROST,
            PresetId::Parchment => PARCHMENT,
        }
    }
}

// ---- Raw Tokens (0xRRGGBBAA) ------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tokens {
    pub bg: u32,
    pub bg_2: u32,
    pub raise: u32,
    pub raise_2: u32,
    pub raise_3: u32,
    pub line: u32,
    pub line_2: u32,
    pub text: u32,
    pub text_2: u32,
    pub text_3: u32,
    pub faint: u32,
    pub green: u32,
    pub green_ink: u32,
    pub blue: u32,
    pub blue_ink: u32,
    pub red: u32,
    pub amber: u32,
    pub gray: u32,
    pub surface: u32,
    pub menu: u32,
    pub piece_miss: u32,
    pub smoke: u32,
    pub shadow: (u32, f32, f32),
    pub shadow_sm: (u32, f32, f32),
    pub card: u32,
    pub card2: u32,
    pub sel: u32,
    pub hov: u32,
}

pub const DARK: Tokens = Tokens {
    bg: 0x0a0a0bff,
    bg_2: 0x131315ff,
    raise: 0xffffff08,
    raise_2: 0xffffff10,
    raise_3: 0xffffff1c,
    line: 0xffffff12,
    line_2: 0xffffff1f,
    text: 0xf2f2f3ff,
    text_2: 0x9a9aa1ff,
    text_3: 0x828289ff,
    faint: 0x6c6c74ff,
    green: 0xe4f21aff,
    green_ink: 0x151600ff,
    blue: 0xdcdde2ff,
    blue_ink: 0x0a0a0bff,
    red: 0xff6159ff,
    amber: 0xffb224ff,
    gray: 0x8b8b93ff,
    surface: 0x131315ff,
    menu: 0x18181bff,
    piece_miss: 0x26262bff,
    smoke: 0x0000008c,
    shadow: (0x000000a6, 30.0, 80.0),
    shadow_sm: (0x00000073, 8.0, 20.0),
    card: 0x18181bff,
    card2: 0x1f1f23ff,
    sel: 0x22241aff,
    hov: 0x141416ff,
};

pub const LIGHT: Tokens = Tokens {
    bg: 0xeeede8ff,
    bg_2: 0xf7f6f2ff,
    raise: 0xfbfaf7ff,
    raise_2: 0x1a170f0d,
    raise_3: 0x1a170f17,
    line: 0x1a170f17,
    line_2: 0x1a170f2b,
    text: 0x141414ff,
    text_2: 0x5a5955ff,
    text_3: 0x6c6a64ff,
    faint: 0x86847cff,
    green: 0x141414ff,
    green_ink: 0xe8f53aff,
    blue: 0x3a3a3dff,
    blue_ink: 0xffffffff,
    red: 0xc3362cff,
    amber: 0x9a5300ff,
    gray: 0x75736cff,
    surface: 0xf7f6f2ff,
    menu: 0xffffffff,
    piece_miss: 0xdcdad2ff,
    smoke: 0x1a170f38,
    shadow: (0x1a170f2e, 24.0, 64.0),
    shadow_sm: (0x1a170f1a, 6.0, 16.0),
    card: 0xf4f3eeff,
    card2: 0xfbfaf7ff,
    sel: 0xe6e8d2ff,
    hov: 0xf2f1ecff,
};

pub const CLASSIC_DARK: Tokens = Tokens {
    bg: 0x111113ff,
    bg_2: 0x161618ff,
    raise: 0xffffff07,
    raise_2: 0xffffff0e,
    raise_3: 0xffffff1a,
    line: 0xffffff10,
    line_2: 0xffffff1c,
    text: 0xf2f2f3ff,
    text_2: 0xa1a1aaff,
    text_3: 0x85858cff,
    faint: 0x6b6b74ff,
    green: 0x3ecf8eff,
    green_ink: 0x04140cff,
    blue: 0x2563ebff,
    blue_ink: 0xffffffff,
    red: 0xf87171ff,
    amber: 0xfbbf24ff,
    gray: 0x8b8b94ff,
    surface: 0x1b1b1eff,
    menu: 0x1c1c1fff,
    piece_miss: 0x26262bff,
    smoke: 0x0000008c,
    shadow: (0x000000a6, 30.0, 80.0),
    shadow_sm: (0x00000073, 8.0, 20.0),
    card: 0x1b1b1eff,
    card2: 0x222226ff,
    sel: 0x1f2633ff,
    hov: 0x1a1a1dff,
};

pub const CLASSIC_LIGHT: Tokens = Tokens {
    bg: 0xffffffff,
    bg_2: 0xf6f6f7ff,
    raise: 0xf7f7f8ff,
    raise_2: 0x18181b0d,
    raise_3: 0x18181b17,
    line: 0x18181b14,
    line_2: 0x18181b24,
    text: 0x18181bff,
    text_2: 0x52525bff,
    text_3: 0x6e6e75ff,
    faint: 0x8e8e97ff,
    green: 0x117f3aff,
    green_ink: 0xffffffff,
    blue: 0x2563ebff,
    blue_ink: 0xffffffff,
    red: 0xd62323ff,
    amber: 0xa65b05ff,
    gray: 0xa1a1aaff,
    surface: 0xffffffff,
    menu: 0xffffffff,
    piece_miss: 0xe7e7eaff,
    smoke: 0x18181b38,
    shadow: (0x18181b24, 24.0, 64.0),
    shadow_sm: (0x18181b14, 6.0, 16.0),
    card: 0xf4f4f5ff,
    card2: 0xffffffff,
    sel: 0xe8f0ffff,
    hov: 0xf6f6f7ff,
};

pub const GRAPHITE: Tokens = Tokens {
    bg: 0x1b1c1fff,
    bg_2: 0x222327ff,
    raise: 0xffffff09,
    raise_2: 0xffffff12,
    raise_3: 0xffffff1f,
    line: 0xffffff14,
    line_2: 0xffffff24,
    text: 0xececeeff,
    text_2: 0xa6a7aeff,
    text_3: 0x909198ff,
    faint: 0x7a7b83ff,
    green: 0x6ee7b7ff,
    green_ink: 0x05201aff,
    blue: 0xd9dbe2ff,
    blue_ink: 0x1b1c1fff,
    red: 0xff7a70ff,
    amber: 0xffbd59ff,
    gray: 0x8e9098ff,
    surface: 0x222327ff,
    menu: 0x28292eff,
    piece_miss: 0x313238ff,
    smoke: 0x0000008c,
    shadow: (0x000000a6, 30.0, 80.0),
    shadow_sm: (0x00000073, 8.0, 20.0),
    card: 0x26272bff,
    card2: 0x2c2d32ff,
    sel: 0x24342fff,
    hov: 0x212226ff,
};

pub const MIDNIGHT: Tokens = Tokens {
    bg: 0x090d17ff,
    bg_2: 0x0f1522ff,
    raise: 0xc8d7ff0a,
    raise_2: 0xc8d7ff12,
    raise_3: 0xc8d7ff1f,
    line: 0xc8d7ff14,
    line_2: 0xc8d7ff24,
    text: 0xe8edf7ff,
    text_2: 0x97a2baff,
    text_3: 0x7b859bff,
    faint: 0x69748cff,
    green: 0x7dd3fcff,
    green_ink: 0x041420ff,
    blue: 0xd6def0ff,
    blue_ink: 0x090d17ff,
    red: 0xff6b7aff,
    amber: 0xfbbf5aff,
    gray: 0x8390a8ff,
    surface: 0x0f1522ff,
    menu: 0x141b2bff,
    piece_miss: 0x1c2436ff,
    smoke: 0x02040a99,
    shadow: (0x000000b3, 30.0, 80.0),
    shadow_sm: (0x00000080, 8.0, 20.0),
    card: 0x131a29ff,
    card2: 0x182033ff,
    sel: 0x13283aff,
    hov: 0x0f1522ff,
};

pub const TABLO_CONTRAST: Tokens = Tokens {
    bg: 0x000000ff,
    bg_2: 0x0a0a0aff,
    raise: 0xffffff0f,
    raise_2: 0xffffff1c,
    raise_3: 0xffffff33,
    line: 0xffffff4d,
    line_2: 0xffffff80,
    text: 0xffffffff,
    text_2: 0xd9d9deff,
    text_3: 0xb0b0b8ff,
    faint: 0x8c8c94ff,
    green: 0xfff200ff,
    green_ink: 0x000000ff,
    blue: 0xffffffff,
    blue_ink: 0x000000ff,
    red: 0xff6b6bff,
    amber: 0xffb020ff,
    gray: 0xb8b8c0ff,
    surface: 0x0a0a0aff,
    menu: 0x121212ff,
    piece_miss: 0x3a3a3fff,
    smoke: 0x000000b3,
    shadow: (0x000000cc, 30.0, 80.0),
    shadow_sm: (0x00000099, 8.0, 20.0),
    card: 0x0d0d0dff,
    card2: 0x1a1a1aff,
    sel: 0x2e2c00ff,
    hov: 0x141414ff,
};

pub const SAND: Tokens = Tokens {
    bg: 0xece3d4ff,
    bg_2: 0xf5efe5ff,
    raise: 0xfaf6efff,
    raise_2: 0x3a28140f,
    raise_3: 0x3a28141a,
    line: 0x3a281419,
    line_2: 0x3a28142e,
    text: 0x2a2118ff,
    text_2: 0x5f5244ff,
    text_3: 0x6f6256ff,
    faint: 0x85776aff,
    green: 0x0e7065ff,
    green_ink: 0xf2fffcff,
    blue: 0x4a3f33ff,
    blue_ink: 0xfffaf3ff,
    red: 0xb42318ff,
    amber: 0x8f5300ff,
    gray: 0x857865ff,
    surface: 0xf5efe5ff,
    menu: 0xfffbf5ff,
    piece_miss: 0xddd2bfff,
    smoke: 0x2a211838,
    shadow: (0x3a281430, 24.0, 64.0),
    shadow_sm: (0x3a28141a, 6.0, 16.0),
    card: 0xf0e8dbff,
    card2: 0xfaf6efff,
    sel: 0xd8e2d8ff,
    hov: 0xf2ebdfff,
};

pub const CHALK: Tokens = Tokens {
    bg: 0xeef0f3ff,
    bg_2: 0xf7f8faff,
    raise: 0xfdfdfeff,
    raise_2: 0x1a22330d,
    raise_3: 0x1a223317,
    line: 0x1a223317,
    line_2: 0x1a22332b,
    text: 0x161a22ff,
    text_2: 0x535b6aff,
    text_3: 0x656c7aff,
    faint: 0x7b8392ff,
    green: 0x3f47d4ff,
    green_ink: 0xffffffff,
    blue: 0x343a46ff,
    blue_ink: 0xffffffff,
    red: 0xc8302bff,
    amber: 0x945500ff,
    gray: 0x737b88ff,
    surface: 0xf7f8faff,
    menu: 0xffffffff,
    piece_miss: 0xd9dde4ff,
    smoke: 0x161a2238,
    shadow: (0x1a22332e, 24.0, 64.0),
    shadow_sm: (0x1a22331a, 6.0, 16.0),
    card: 0xf1f3f6ff,
    card2: 0xffffffff,
    sel: 0xe3e5f7ff,
    hov: 0xf3f4f7ff,
};

pub const FJORD: Tokens = Tokens {
    bg: 0x2e3440ff,
    bg_2: 0x2a303bff,
    raise: 0xeceff40a,
    raise_2: 0xeceff414,
    raise_3: 0xeceff421,
    line: 0xeceff414,
    line_2: 0xeceff424,
    text: 0xeceff4ff,
    text_2: 0xc0c8d6ff,
    text_3: 0xa7b0bfff,
    faint: 0x929cafff,
    green: 0xa3be8cff,
    green_ink: 0x1b2613ff,
    blue: 0x88c0d0ff,
    blue_ink: 0x12232aff,
    red: 0xe79ba1ff,
    amber: 0xebcb8bff,
    gray: 0x939db0ff,
    surface: 0x353c4aff,
    menu: 0x3b4252ff,
    piece_miss: 0x434c5eff,
    smoke: 0x0b0e1499,
    shadow: (0x0000008c, 30.0, 80.0),
    shadow_sm: (0x00000059, 8.0, 20.0),
    card: 0x353c4aff,
    card2: 0x3b4252ff,
    sel: 0x3b4b5fff,
    hov: 0x323845ff,
};

pub const FROST: Tokens = Tokens {
    bg: 0xf3f5f8ff,
    bg_2: 0xe9edf2ff,
    raise: 0xeef1f5ff,
    raise_2: 0x2e34400d,
    raise_3: 0x2e344017,
    line: 0x2e344017,
    line_2: 0x2e344026,
    text: 0x2e3440ff,
    text_2: 0x4c566aff,
    text_3: 0x616a7cff,
    faint: 0x737d90ff,
    green: 0x4a7437ff,
    green_ink: 0xffffffff,
    blue: 0x3b6ea5ff,
    blue_ink: 0xffffffff,
    red: 0xb0434dff,
    amber: 0x8c6100ff,
    gray: 0x8f98a8ff,
    surface: 0xf8f9fbff,
    menu: 0xffffffff,
    piece_miss: 0xdde2e9ff,
    smoke: 0x2e344038,
    shadow: (0x2e344024, 24.0, 64.0),
    shadow_sm: (0x2e344014, 6.0, 16.0),
    card: 0xe9edf2ff,
    card2: 0xffffffff,
    sel: 0xdce6f2ff,
    hov: 0xedf0f4ff,
};

pub const PARCHMENT: Tokens = Tokens {
    bg: 0xfdf6e3ff,
    bg_2: 0xf5eedbff,
    raise: 0xf7f0ddff,
    raise_2: 0x586e7512,
    raise_3: 0x586e751c,
    line: 0x586e751a,
    line_2: 0x586e752e,
    text: 0x2f3d43ff,
    text_2: 0x4a5c63ff,
    text_3: 0x5e6c70ff,
    faint: 0x7d8c8eff,
    green: 0x597200ff,
    green_ink: 0xffffffff,
    blue: 0x1f6fb0ff,
    blue_ink: 0xffffffff,
    red: 0xc0302cff,
    amber: 0x896300ff,
    gray: 0x93a1a1ff,
    surface: 0xfffaedff,
    menu: 0xfffcf3ff,
    piece_miss: 0xe8e0c8ff,
    smoke: 0x2f3d4338,
    shadow: (0x5b4a2a24, 24.0, 64.0),
    shadow_sm: (0x5b4a2a14, 6.0, 16.0),
    card: 0xf3ecd8ff,
    card2: 0xfffaedff,
    sel: 0xe9e1c8ff,
    hov: 0xf7f0dcff,
};

pub const OLED: Tokens = Tokens {
    bg: 0x000000ff,
    bg_2: 0x050506ff,
    raise: 0xffffff08,
    raise_2: 0xffffff10,
    raise_3: 0xffffff1c,
    line: 0xffffff14,
    line_2: 0xffffff22,
    text: 0xf2f2f3ff,
    text_2: 0xa1a1aaff,
    text_3: 0x7e7e87ff,
    faint: 0x6e6e78ff,
    green: 0x3ecf8eff,
    green_ink: 0x04140cff,
    blue: 0x2563ebff,
    blue_ink: 0xffffffff,
    red: 0xf87171ff,
    amber: 0xfbbf24ff,
    gray: 0x8b8b94ff,
    surface: 0x0c0c0dff,
    menu: 0x121214ff,
    piece_miss: 0x1f1f23ff,
    smoke: 0x000000a6,
    shadow: (0x000000b3, 30.0, 80.0),
    shadow_sm: (0x00000080, 8.0, 20.0),
    card: 0x0e0e10ff,
    card2: 0x161618ff,
    sel: 0x0f1a2eff,
    hov: 0x0a0a0bff,
};

pub const CLASSIC_CONTRAST: Tokens = Tokens {
    bg: 0x000000ff,
    bg_2: 0x000000ff,
    raise: 0xffffff0f,
    raise_2: 0xffffff1c,
    raise_3: 0xffffff33,
    line: 0xffffff4d,
    line_2: 0xffffff80,
    text: 0xffffffff,
    text_2: 0xe0e0e0ff,
    text_3: 0xb3b3b3ff,
    faint: 0x8f8f8fff,
    green: 0x3ff58aff,
    green_ink: 0x000000ff,
    blue: 0x4fc3ffff,
    blue_ink: 0x000000ff,
    red: 0xff6b6bff,
    amber: 0xffd21fff,
    gray: 0xbdbdbdff,
    surface: 0x0a0a0aff,
    menu: 0x111111ff,
    piece_miss: 0x3a3a3aff,
    smoke: 0x000000b3,
    shadow: (0x000000cc, 30.0, 80.0),
    shadow_sm: (0x00000099, 8.0, 20.0),
    card: 0x0d0d0dff,
    card2: 0x1a1a1aff,
    sel: 0x003550ff,
    hov: 0x141414ff,
};

/// Resolves the `Tokens` for a given look, dark flag, and optional preset key.
pub fn tokens(look: Look, dark: bool, preset: Option<&str>) -> Tokens {
    let chosen = preset
        .and_then(PresetId::parse)
        .filter(|p| p.look() == look && p.dark() == dark)
        .unwrap_or_else(|| PresetId::default_for(look, dark));
    chosen.tokens()
}

/// Curated accent swatches: `(en, ru, 0xRRGGBB)`.
pub const SWATCHES: [(&str, &str, u32); 10] = [
    ("Lime", "Лайм", 0xe4f21a),
    ("Mint", "Мята", 0x34d399),
    ("Teal", "Бирюза", 0x14b8a6),
    ("Sky", "Небо", 0x38bdf8),
    ("Blue", "Синий", 0x3b82f6),
    ("Violet", "Фиалка", 0x8b5cf6),
    ("Pink", "Розовый", 0xec4899),
    ("Orange", "Апельсин", 0xf97316),
    ("Gold", "Золото", 0xeab308),
    ("Silver", "Серебро", 0xc0c4cc),
];

// ---- Typography & Layout Metrics (Windows Fit::DESIGN) ----------------------------------------

pub const INTER: &str = "Inter";
pub const INTER_DISPLAY: &str = "Inter Display";
pub const MONO: &str = "Cascadia Mono";
pub const MICA_BG_ALPHA: f32 = 0.94;

pub mod size {
    pub const TITLE_BAR: f32 = 44.0;
    pub const HERO: f32 = 158.0;
    pub const HERO_COMPACT: f32 = 52.0;
    pub const STATUS_BAR: f32 = 28.0;
    pub const TABLO_ROW: f32 = 52.0;
    pub const INSPECTOR_W: f32 = 384.0;
    pub const INSPECTOR_NARROW: f32 = 300.0;
    pub const DRAWER: f32 = 520.0;
    pub const CAPTION_BUTTON: f32 = 46.0;

    pub const CLASSIC_TITLE: f32 = 40.0;
    pub const CLASSIC_TOOL: f32 = 48.0;
    pub const CLASSIC_SIDE: f32 = 214.0;
    pub const CLASSIC_HEAD: f32 = 32.0;
    pub const CLASSIC_ROW: f32 = 34.0;
    pub const CLASSIC_STRIP: f32 = 38.0;
    pub const CLASSIC_PANE_H: f32 = 270.0;

    pub const WINDOW_DEFAULT: (f32, f32) = (1200.0, 820.0);
    pub const WINDOW_MIN: (f32, f32) = (960.0, 640.0);
}

/// Scales a design font size by `text_size_pct` (90..=125), dampening large display figures.
pub fn fs(size: f32, text_size_pct: u32) -> Points {
    let scale = text_size_pct.clamp(90, 125) as f32 / 100.0;
    if (scale - 1.0).abs() < f32::EPSILON {
        return px(size);
    }
    let weight = ((40.0 - size) / 24.0).clamp(0.0, 1.0);
    let s = size * (1.0 + (scale - 1.0) * weight);
    px((s * 2.0).round() / 2.0)
}

// ---- Palette & WCAG Contrast Helpers ----------------------------------------------------------

fn to_hsla(c: u32) -> Hsla {
    rgba(c).to_hsla()
}

/// Linear sRGB mix: `a * p + b * (1 - p)`.
pub fn mix(a: Hsla, b: Hsla, p: f32) -> Hsla {
    let a = a.to_rgb();
    let b = b.to_rgb();
    let q = 1.0 - p;
    Rgba {
        r: a.r * p + b.r * q,
        g: a.g * p + b.g * q,
        b: a.b * p + b.b * q,
        a: a.a * p + b.a * q,
    }
    .to_hsla()
}

/// WCAG relative luminance of an opaque color.
pub fn luminance(c: Hsla) -> f32 {
    let lin = |v: f32| {
        if v <= 0.040_45 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let c = c.to_rgb();
    0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
}

/// WCAG contrast ratio (1.0 to 21.0).
pub fn contrast(a: Hsla, b: Hsla) -> f32 {
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

fn readable(c: Hsla, bg: Hsla, min: f32, to: Hsla) -> Hsla {
    (0..=20)
        .map(|i| mix(to, c, i as f32 / 20.0))
        .find(|m| contrast(*m, bg) >= min)
        .unwrap_or(to)
}

fn text_tone(c: u32, t: &Tokens) -> Hsla {
    let grounds = [t.bg, t.bg_2, t.surface, t.menu, t.card].map(to_hsla);
    let (c, to) = (to_hsla(c), to_hsla(t.text));
    (0..=20)
        .map(|i| mix(to, c, i as f32 / 20.0))
        .find(|m| grounds.iter().all(|g| contrast(*m, *g) >= 4.5))
        .unwrap_or(to)
}

/// Readable ink color on a fill of `c`.
pub fn ink_for(c: Hsla) -> Hsla {
    let deep = mix(c, black(), 0.1);
    let pale = mix(c, white(), 0.06);
    let best = if contrast(deep, c) >= contrast(pale, c) {
        deep
    } else {
        pale
    };
    if contrast(best, c) >= 4.5 {
        best
    } else if contrast(black(), c) >= contrast(white(), c) {
        black()
    } else {
        white()
    }
}

/// Computes `(accent, ink)` with guaranteed contrast against `t.bg`.
pub fn accent_pair(c: Hsla, t: &Tokens, dark: bool, look: Look) -> (Hsla, Hsla) {
    let bg = to_hsla(t.bg);
    if dark {
        let k = readable(c, bg, 3.0, white());
        return (k, ink_for(k));
    }
    if look == Look::Tablo && contrast(c, bg) < 3.0 {
        let pill = to_hsla(t.text);
        let ink = readable(c, pill, 7.0, white());
        return (pill, ink);
    }
    let k = readable(c, bg, 3.0, black());
    (k, ink_for(k))
}

/// Parses `"#rgb"`, `"#rrggbb"`, or `"rrggbb"` into `0xRRGGBB`.
pub fn parse_hex(s: &str) -> Option<u32> {
    let h = s.trim().trim_start_matches('#');
    if !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match h.len() {
        6 => u32::from_str_radix(h, 16).ok(),
        3 => {
            let v = u32::from_str_radix(h, 16).ok()?;
            let (r, g, b) = ((v >> 8) & 0xf, (v >> 4) & 0xf, v & 0xf);
            Some(((r * 0x11) << 16) | ((g * 0x11) << 8) | (b * 0x11))
        }
        _ => None,
    }
}

pub fn hex(rgb_val: u32) -> String {
    format!("#{:06x}", rgb_val & 0xff_ffff)
}

/// Resolved NSH `Hsla` color palette ready for views.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub dark: bool,
    pub look: Look,
    pub mica: bool,
    pub bg: Hsla,
    pub bg_2: Hsla,
    pub raise: Hsla,
    pub raise_2: Hsla,
    pub raise_3: Hsla,
    pub line: Hsla,
    pub line_2: Hsla,
    pub text: Hsla,
    pub text_2: Hsla,
    pub text_3: Hsla,
    pub faint: Hsla,
    pub green: Hsla,
    pub green_ink: Hsla,
    pub blue: Hsla,
    pub blue_ink: Hsla,
    pub blue_text: Hsla,
    pub red: Hsla,
    pub amber: Hsla,
    pub gray: Hsla,
    pub surface: Hsla,
    pub menu: Hsla,
    pub piece_miss: Hsla,
    pub smoke: Hsla,
    pub card: Hsla,
    pub card2: Hsla,
    pub sel: Hsla,
    pub hov: Hsla,
    pub select: Hsla,
    pub k: Hsla,
    pub k_ink: Hsla,
    custom: Option<(Hsla, Hsla)>,
    shadow: (u32, f32, f32),
    shadow_sm: (u32, f32, f32),
}

impl Palette {
    pub fn new(look: Look, dark: bool, kind: Kind) -> Self {
        let t = tokens(look, dark, None);
        Self::of(&t, dark, kind, false, look, None)
    }

    pub fn from_preset(
        preset: PresetId,
        kind: Kind,
        mica: bool,
        accent_rgb: Option<u32>,
    ) -> Self {
        let t = preset.tokens();
        Self::of(&t, preset.dark(), kind, mica, preset.look(), accent_rgb)
    }

    pub fn of(
        t: &Tokens,
        dark: bool,
        kind: Kind,
        mica: bool,
        look: Look,
        accent_rgb: Option<u32>,
    ) -> Self {
        let mut p = Palette {
            dark,
            look,
            mica,
            bg: to_hsla(t.bg),
            bg_2: to_hsla(t.bg_2),
            raise: to_hsla(t.raise),
            raise_2: to_hsla(t.raise_2),
            raise_3: to_hsla(t.raise_3),
            line: to_hsla(t.line),
            line_2: to_hsla(t.line_2),
            text: to_hsla(t.text),
            text_2: to_hsla(t.text_2),
            text_3: to_hsla(t.text_3),
            faint: to_hsla(t.faint),
            green: to_hsla(t.green),
            green_ink: to_hsla(t.green_ink),
            blue: to_hsla(t.blue),
            blue_ink: to_hsla(t.blue_ink),
            blue_text: text_tone(t.blue, t),
            red: to_hsla(t.red),
            amber: to_hsla(t.amber),
            gray: to_hsla(t.gray),
            surface: to_hsla(t.surface),
            menu: to_hsla(t.menu),
            piece_miss: to_hsla(t.piece_miss),
            smoke: to_hsla(t.smoke),
            card: to_hsla(t.card),
            card2: to_hsla(t.card2),
            sel: to_hsla(t.sel),
            hov: to_hsla(t.hov),
            select: to_hsla(match look {
                Look::Classic => t.blue,
                Look::Tablo => t.green,
            }),
            k: to_hsla(t.green),
            k_ink: to_hsla(t.green_ink),
            custom: None,
            shadow: t.shadow,
            shadow_sm: t.shadow_sm,
        };
        if let Some(rgb_val) = accent_rgb {
            let pair = accent_pair(rgb(rgb_val).to_hsla(), t, dark, look);
            p.custom = Some(pair);
            p.select = pair.0;
            match look {
                Look::Tablo => (p.green, p.green_ink) = pair,
                Look::Classic => p.sel = mix(pair.0, p.bg, if dark { 0.16 } else { 0.11 }),
            }
        }
        (p.k, p.k_ink) = p.accent(kind);
        p
    }

    pub fn accent(&self, kind: Kind) -> (Hsla, Hsla) {
        if let Some(pair) = self.custom {
            return pair;
        }
        match (self.look, kind) {
            (Look::Classic, Kind::Intake) => (self.blue, self.blue_ink),
            _ => (self.green, self.green_ink),
        }
    }

    pub fn window_bg(&self) -> Hsla {
        if self.mica {
            self.bg.opacity(MICA_BG_ALPHA)
        } else {
            self.bg
        }
    }

    pub fn shadow(&self) -> Vec<BoxShadow> {
        let tight = if self.dark { 0x00000055 } else { 0x0f17201a };
        vec![shadow_of((tight, 2.0, 8.0)), shadow_of(self.shadow)]
    }

    pub fn shadow_sm(&self) -> Vec<BoxShadow> {
        let tight = if self.dark { 0x00000044 } else { 0x0f172012 };
        vec![shadow_of((tight, 1.0, 3.0)), shadow_of(self.shadow_sm)]
    }
}

fn shadow_of((color, y, blur): (u32, f32, f32)) -> BoxShadow {
    BoxShadow {
        offset_x: px(0.0),
        offset_y: px(y),
        blur: px(blur),
        spread: px(0.0),
        color: rgba(color).to_packed(),
        inset: false,
    }
}
