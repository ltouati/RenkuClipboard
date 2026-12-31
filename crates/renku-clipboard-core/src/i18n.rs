// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! 5-locale `.catkeys` translation catalog loader for RenkuClipboard.

use crate::fs_util::read_file_capped;
use crate::model::CLIPBOARD_APP_SIGNATURE;
use std::collections::HashMap;
use std::path::PathBuf;

const EMBEDDED_EN: &str = include_str!("../../../data/catalogs/en.catkeys");
const EMBEDDED_FR: &str = include_str!("../../../data/catalogs/fr.catkeys");
const EMBEDDED_DE: &str = include_str!("../../../data/catalogs/de.catkeys");
const EMBEDDED_ES: &str = include_str!("../../../data/catalogs/es.catkeys");
const EMBEDDED_JA: &str = include_str!("../../../data/catalogs/ja.catkeys");

#[derive(Debug, Clone)]
pub struct Catalog {
    locale: String,
    entries: HashMap<String, String>,
}

impl Catalog {
    pub fn load_for_locale(override_locale: Option<&str>) -> Self {
        let raw_loc = override_locale
            .map(str::to_string)
            .or_else(|| std::env::var("LC_ALL").ok().filter(|v| !v.trim().is_empty()))
            .or_else(|| {
                std::env::var("LC_MESSAGES")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
            .or_else(|| std::env::var("LANG").ok().filter(|v| !v.trim().is_empty()))
            .unwrap_or_else(|| "en".to_string());
        let code = safe_locale_code(&raw_loc);

        let disk_path = PathBuf::from("/boot/system/data/locale/catalogs")
            .join(CLIPBOARD_APP_SIGNATURE)
            .join(format!("{code}.catkeys"));

        let text = read_file_capped(&disk_path, 256 * 1024)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_else(|| {
                match code.as_str() {
                    "fr" => EMBEDDED_FR,
                    "de" => EMBEDDED_DE,
                    "es" => EMBEDDED_ES,
                    "ja" => EMBEDDED_JA,
                    _ => EMBEDDED_EN,
                }
                .to_string()
            });

        let mut entries = HashMap::new();
        for (idx, line) in text.lines().enumerate() {
            if idx == 0 || line.trim().is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 4 && !parts[0].is_empty() && !parts[3].is_empty() {
                entries.insert(parts[0].to_string(), parts[3].to_string());
            }
        }
        Self {
            locale: code,
            entries,
        }
    }

    pub fn locale(&self) -> &str {
        &self.locale
    }

    pub fn tr<'a>(&'a self, key: &'a str) -> &'a str {
        self.entries.get(key).map(String::as_str).unwrap_or(key)
    }
}

pub fn safe_locale_code(raw: &str) -> String {
    let base = raw
        .split(['.', '@', '_', '-'])
        .next()
        .unwrap_or("en")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "en" | "fr" | "de" | "es" | "ja" => base,
        _ => "en".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_french_and_english_catalogs() {
        let fr = Catalog::load_for_locale(Some("fr_FR.UTF-8"));
        assert_eq!(fr.locale(), "fr");
        assert_eq!(fr.tr("Clipboard"), "Presse-papiers");
        let en = Catalog::load_for_locale(Some("../evil"));
        assert_eq!(en.locale(), "en");
        assert_eq!(en.tr("Clipboard"), "Clipboard");
    }
}
