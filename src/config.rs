//! Конфиг проверяется целиком до открытия устройств ввода.

use std::{collections::HashSet, fs, path::Path};

use crate::keys;

/// Терминалы, хранилища паролей и запросы пароля: исключены по умолчанию.
pub const EXCLUDE_APPS: [&str; 20] = [
    "konsole",
    "yakuake",
    "alacritty",
    "kitty",
    "foot",
    "wezterm",
    "ghostty",
    "xterm",
    "keepassxc",
    "1password",
    "bitwarden",
    "kwalletmanager",
    "kwalletmanager5",
    "kwalletd5",
    "kwalletd6",
    "ksshaskpass",
    "pinentry-qt",
    "pinentry-qt5",
    "polkit-kde-authentication-agent-1",
    "virt-manager",
];

#[derive(Debug)]
pub struct Config {
    /// Исправлять слово само на пробеле; по умолчанию выключено.
    pub auto_switch: bool,
    /// Классы окон в нижнем регистре, где автоисправление не работает.
    pub exclude_apps: Vec<String>,
    /// Классы окон, где слово исправляется, даже если вид поля неизвестен.
    pub unknown_field_apps: Vec<String>,
    pub hotkey: Vec<u16>,
    pub phrase_hotkey: Vec<u16>,
    pub pause_hotkey: Vec<u16>,
    pub layout_switch: Vec<u16>,
    pub key_delay_ms: u64,
    pub post_backspace_ms: u64,
    pub switch_delay_ms: u64,
    pub devices: Vec<String>,
    pub max_strokes: usize,
    pub track_mouse: bool,
    pub session_guard: bool,
    pub buffer_timeout_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auto_switch: false,
            exclude_apps: EXCLUDE_APPS.iter().map(|app| app.to_string()).collect(),
            unknown_field_apps: Vec::new(),
            hotkey: vec![keys::KEY_INSERT],
            phrase_hotkey: vec![keys::KEY_LEFTMETA, keys::KEY_INSERT],
            pause_hotkey: vec![keys::KEY_LEFTMETA, 119],
            layout_switch: vec![keys::KEY_LEFTMETA, keys::KEY_SPACE],
            key_delay_ms: 1,
            post_backspace_ms: 0,
            switch_delay_ms: 120,
            devices: Vec::new(),
            max_strokes: 512,
            track_mouse: true,
            session_guard: true,
            buffer_timeout_ms: 30_000,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|err| format!("конфиг {} не прочитан: {err}", path.display()))?;
        Self::parse(&text)
    }

    fn parse(text: &str) -> Result<Self, String> {
        let mut cfg = Self::default();
        let mut errors = Vec::new();
        let mut seen = HashSet::new();
        for (lineno, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let error = |message: &str| format!("строка {}: {message}", lineno + 1);
            let Some((key, value)) = line.split_once('=') else {
                errors.push(error("нет '='"));
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(value)
                .trim();
            if !seen.insert(key) {
                errors.push(error(&format!("повтор ключа '{key}'")));
                continue;
            }
            let applied = match key {
                "auto-switch" => assign_bool(value, &mut cfg.auto_switch),
                "exclude-apps" => {
                    cfg.exclude_apps = list(&value.to_lowercase());
                    true
                }
                "unknown-field-apps" => {
                    cfg.unknown_field_apps = list(&value.to_lowercase());
                    true
                }
                "hotkey" => assign_combo(value, &mut cfg.hotkey),
                "phrase-hotkey" => assign_combo(value, &mut cfg.phrase_hotkey),
                "pause-hotkey" => assign_combo(value, &mut cfg.pause_hotkey),
                "layout-switch" => assign_combo(value, &mut cfg.layout_switch),
                "key-delay" => assign_number(value, &mut cfg.key_delay_ms, 1, 100),
                "post-backspace-delay" => assign_number(value, &mut cfg.post_backspace_ms, 0, 2000),
                "switch-delay" => assign_number(value, &mut cfg.switch_delay_ms, 0, 2000),
                "buffer-timeout" => assign_number(value, &mut cfg.buffer_timeout_ms, 1000, 300_000),
                "max-strokes" => value
                    .parse::<usize>()
                    .ok()
                    .filter(|v| (1..=4096).contains(v))
                    .map(|v| cfg.max_strokes = v)
                    .is_some(),
                "track-mouse" => assign_bool(value, &mut cfg.track_mouse),
                "session-guard" => assign_bool(value, &mut cfg.session_guard),
                "devices" => {
                    cfg.devices = list(value);
                    true
                }
                _ => {
                    errors.push(error(&format!("неизвестный ключ '{key}'")));
                    continue;
                }
            };
            if !applied {
                errors.push(error(&format!(
                    "недопустимое значение '{value}' для '{key}'"
                )));
            }
        }
        let combos = [
            ("hotkey", &cfg.hotkey),
            ("phrase-hotkey", &cfg.phrase_hotkey),
            ("pause-hotkey", &cfg.pause_hotkey),
            ("layout-switch", &cfg.layout_switch),
        ];
        for (i, (name, combo)) in combos.iter().enumerate() {
            for (other_name, other) in &combos[..i] {
                if combo.len() == other.len() && combo.iter().all(|code| other.contains(code)) {
                    errors.push(format!("'{name}' и '{other_name}' совпадают"));
                }
            }
            // Все префиксные клавиши должны быть модификаторами: иначе они
            // изменят текст/сбросят буфер ещё до распознавания комбинации.
            if combo[..combo.len() - 1]
                .iter()
                .any(|code| !keys::is_shift(*code) && !keys::is_command_modifier(*code))
            {
                errors.push(format!(
                    "'{name}': перед последней клавишей допустимы только модификаторы"
                ));
            }
        }
        if cfg.auto_switch && !cfg.session_guard {
            errors.push("'auto-switch=yes' требует 'session-guard=yes'".to_string());
        }
        if errors.is_empty() {
            Ok(cfg)
        } else {
            Err(errors.join("\n"))
        }
    }
}

fn list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

fn assign_combo(value: &str, target: &mut Vec<u16>) -> bool {
    keys::parse_combo(value).map(|v| *target = v).is_some()
}

fn assign_number(value: &str, target: &mut u64, min: u64, max: u64) -> bool {
    value
        .parse::<u64>()
        .ok()
        .filter(|v| (min..=max).contains(v))
        .map(|v| *target = v)
        .is_some()
}

fn assign_bool(value: &str, target: &mut bool) -> bool {
    match value.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" | "1" => {
            *target = true;
            true
        }
        "no" | "false" | "off" | "0" => {
            *target = false;
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_config_matches_defaults() {
        let cfg = Config::parse(include_str!("../config/punto-rs.conf")).unwrap();
        assert_eq!(cfg.hotkey, Config::default().hotkey);
        assert_eq!(cfg.pause_hotkey, Config::default().pause_hotkey);
        assert!(cfg.session_guard);
        assert!(!cfg.auto_switch);
        assert_eq!(cfg.exclude_apps, Config::default().exclude_apps);
        assert_eq!(cfg.key_delay_ms, Config::default().key_delay_ms);
        assert_eq!(cfg.post_backspace_ms, Config::default().post_backspace_ms);
    }

    #[test]
    fn parses_names_numbers_comments_and_devices() {
        let cfg = Config::parse("hotkey=119 # Pause\nlayout-switch=29+42\ndevices=\"Keyboard A, Keyboard B\"\ntrack-mouse=no\nswitch-delay=200\n").unwrap();
        assert_eq!(cfg.hotkey, vec![119]);
        assert_eq!(cfg.layout_switch, vec![29, 42]);
        assert_eq!(cfg.devices, vec!["Keyboard A", "Keyboard B"]);
        assert!(!cfg.track_mouse);
        assert_eq!(cfg.switch_delay_ms, 200);
    }

    #[test]
    fn auto_switch_is_opt_in_and_needs_session_guard() {
        assert!(!Config::parse("").unwrap().auto_switch);
        let cfg = Config::parse("auto-switch=yes\nexclude-apps=Org.KDE.Konsole, kitty").unwrap();
        assert!(cfg.auto_switch);
        assert_eq!(cfg.exclude_apps, vec!["org.kde.konsole", "kitty"]);
        assert!(cfg.unknown_field_apps.is_empty());
        let cfg = Config::parse("unknown-field-apps=Steam, jetbrains-idea").unwrap();
        assert_eq!(cfg.unknown_field_apps, vec!["steam", "jetbrains-idea"]);
        assert!(Config::parse("exclude-apps=")
            .unwrap()
            .exclude_apps
            .is_empty());
        assert!(Config::parse("auto-switch=yes\nsession-guard=no").is_err());
        assert!(Config::parse("auto-switch=maybe").is_err());
    }

    #[test]
    fn rejects_invalid_and_ambiguous_config() {
        for text in [
            "hotkey=hyperkey",
            "hotkey=0",
            "layout-switch=65535",
            "hotkey=256",
            "hotkey=super+super+insert",
            "hotkey=",
            "hotkey=insert+super",
            "hotkey=super+insert",
            "phrase-hotkey=super+pause",
            "layout-switch=insert",
            "hotkey=insert\nhotkey=pause",
            "unknown=1",
            "missing equals",
            "key-delay=0",
            "key-delay=101",
            "switch-delay=2001",
            "max-strokes=0",
            "max-strokes=4097",
            "buffer-timeout=999",
            "session-guard=maybe",
        ] {
            assert!(Config::parse(text).is_err(), "accepted {text:?}");
        }
    }

    #[test]
    fn accepts_bounds_and_modifier_only_switch() {
        Config::parse("key-delay=1\npost-backspace-delay=0\nswitch-delay=2000\nmax-strokes=4096\nbuffer-timeout=300000\nlayout-switch=ctrl+shift").unwrap();
    }

    #[test]
    fn missing_file_is_an_error() {
        assert!(Config::load(Path::new("/nonexistent/punto-rs.conf")).is_err());
    }
}
