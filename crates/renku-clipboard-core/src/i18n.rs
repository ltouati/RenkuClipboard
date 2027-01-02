// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! 5-locale `.catkeys` translation catalog loader for RenkuClipboard with
//! Haiku `HMF1` `Locale settings` detection and single-pass placeholder formatting.

use crate::fs_util::{read_file_capped, read_file_capped_opt, user_home_dir};
use crate::model::CLIPBOARD_APP_SIGNATURE;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const EMBEDDED_EN: &str = include_str!("../../../data/catalogs/en.catkeys");
const EMBEDDED_FR: &str = include_str!("../../../data/catalogs/fr.catkeys");
const EMBEDDED_DE: &str = include_str!("../../../data/catalogs/de.catkeys");
const EMBEDDED_ES: &str = include_str!("../../../data/catalogs/es.catkeys");
const EMBEDDED_JA: &str = include_str!("../../../data/catalogs/ja.catkeys");

const MAX_LOCALE_SETTINGS_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub struct Catalog {
    locale: String,
    entries: HashMap<String, String>,
}

impl Catalog {
    pub fn load_for_locale(override_locale: Option<&str>) -> Self {
        let code = detect_system_locale(override_locale);
        let disk_path = PathBuf::from("/boot/system/data/locale/catalogs")
            .join(CLIPBOARD_APP_SIGNATURE)
            .join(format!("{code}.catkeys"));
        Self::load_with_disk_overlay(code, &disk_path)
    }

    fn load_with_disk_overlay(code: String, disk_path: &Path) -> Self {
        let mut entries = parse_catkeys(embedded_catalog_text(&code));
        if let Ok(bytes) = read_file_capped(disk_path, 256 * 1024)
            && let Ok(disk_text) = String::from_utf8(bytes)
        {
            entries.extend(parse_catkeys(&disk_text));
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

    /// Translates `key` and substitutes placeholders in a single pass so
    /// substituted values are never re-scanned for subsequent tokens.
    pub fn tr_fmt(&self, key: &str, pairs: &[(&str, &str)]) -> String {
        format_localized_single_pass(self.tr(key), pairs)
    }
}

fn embedded_catalog_text(code: &str) -> &'static str {
    match code {
        "fr" => EMBEDDED_FR,
        "de" => EMBEDDED_DE,
        "es" => EMBEDDED_ES,
        "ja" => EMBEDDED_JA,
        _ => EMBEDDED_EN,
    }
}

fn parse_catkeys(text: &str) -> HashMap<String, String> {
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
    entries
}

/// Normalizes an untrusted locale string (`LC_ALL`/`LC_MESSAGES`/`LANG`/`--locale`)
/// to one of the supported RenkuClipboard language codes, falling back to `"en"`.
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

/// Parses Haiku's flattened `BMessage` (`HMF1`) locale settings file for the
/// `"language"` string entry (e.g. `fr_FR`, `de-DE`, `ja_JP`) and returns the
/// sanitized supported lowercase language code via [`safe_locale_code`].
pub fn parse_haiku_locale_settings(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 16 || &bytes[0..4] != b"HMF1" {
        return None;
    }
    let needle = b"language\0";
    let pos = bytes.windows(needle.len()).position(|w| w == needle)?;
    let tail = &bytes[pos + needle.len()..];
    for start in 0..tail.len().min(32) {
        let slice = &tail[start..];
        let end = slice
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(slice.len().min(32));
        if (2..=16).contains(&end)
            && slice[..end]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            && slice[0].is_ascii_lowercase()
            && slice[1].is_ascii_lowercase()
        {
            let tag = std::str::from_utf8(&slice[..end]).ok()?;
            return Some(safe_locale_code(tag));
        }
    }
    None
}

/// Detects the active UI language code using canonical RenkuOS resolution order:
/// 1. Explicit `override_locale` (if non-empty),
/// 2. `LC_ALL`, `LC_MESSAGES`, then `LANG` environment variables,
/// 3. Haiku's flattened `BMessage` (`HMF1`) `Locale settings` file under
///    `$HOME/config/settings/Locale settings` or `/boot/home/config/settings/Locale settings`,
/// 4. Fallback `"en"`.
pub fn detect_system_locale(override_locale: Option<&str>) -> String {
    let home_settings = user_home_dir().join("config/settings/Locale settings");
    let boot_settings = PathBuf::from("/boot/home/config/settings/Locale settings");
    let env_vals = [
        std::env::var("LC_ALL").ok(),
        std::env::var("LC_MESSAGES").ok(),
        std::env::var("LANG").ok(),
    ];
    detect_system_locale_with_sources(
        override_locale,
        &env_vals,
        &[home_settings.as_path(), boot_settings.as_path()],
    )
}

fn detect_system_locale_with_sources(
    override_locale: Option<&str>,
    env_vals: &[Option<String>],
    settings_paths: &[&Path],
) -> String {
    if let Some(raw) = override_locale
        && !raw.trim().is_empty()
    {
        return safe_locale_code(raw);
    }
    for val in env_vals.iter().flatten() {
        if !val.trim().is_empty() {
            return safe_locale_code(val);
        }
    }
    for path in settings_paths {
        if let Ok(Some(raw)) = read_file_capped_opt(path, MAX_LOCALE_SETTINGS_BYTES)
            && let Some(lang) = parse_haiku_locale_settings(&raw)
        {
            return lang;
        }
    }
    "en".to_string()
}

/// Performs single-pass placeholder substitution on a localized template string
/// so substituted values are never re-scanned for later placeholder tokens.
pub fn format_localized_single_pass(template: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut idx = 0usize;
    while idx < template.len() {
        let rest = &template[idx..];
        let mut matched = None;
        for &(needle, value) in pairs {
            if !needle.is_empty() && rest.starts_with(needle) {
                matched = Some((needle.len(), value));
                break;
            }
        }
        if let Some((nlen, value)) = matched {
            out.push_str(value);
            idx += nlen;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            idx += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn make_hmf1_locale(lang_tag: &str) -> Vec<u8> {
        let mut buf = b"HMF1\x00\x00\x00\x01\x00\x00\x00\x00".to_vec();
        buf.extend_from_slice(b"language\0");
        buf.extend_from_slice(&[0x00, 0x00, 0x04, 0x00]); // header padding before value
        buf.extend_from_slice(lang_tag.as_bytes());
        buf.push(0);
        buf
    }

    #[test]
    fn loads_french_and_english_catalogs() {
        let fr = Catalog::load_for_locale(Some("fr_FR.UTF-8"));
        assert_eq!(fr.locale(), "fr");
        assert_eq!(fr.tr("Clipboard"), "Presse-papiers");
        let en = Catalog::load_for_locale(Some("../evil"));
        assert_eq!(en.locale(), "en");
        assert_eq!(en.tr("Clipboard"), "Clipboard");
    }

    #[test]
    fn parses_haiku_hmf1_locale_settings_and_rejects_invalid_headers() {
        assert_eq!(
            parse_haiku_locale_settings(&make_hmf1_locale("fr_FR")),
            Some("fr".to_string())
        );
        assert_eq!(
            parse_haiku_locale_settings(&make_hmf1_locale("de-DE")),
            Some("de".to_string())
        );
        assert_eq!(
            parse_haiku_locale_settings(&make_hmf1_locale("ja_JP")),
            Some("ja".to_string())
        );
        // Unsupported language normalizes safely to "en"
        assert_eq!(
            parse_haiku_locale_settings(&make_hmf1_locale("it_IT")),
            Some("en".to_string())
        );
        // Invalid magic or truncated header returns None
        assert_eq!(parse_haiku_locale_settings(b"BAD1\0\0language\0fr_FR\0"), None);
        assert_eq!(parse_haiku_locale_settings(b"HMF1short"), None);
    }

    #[test]
    fn detect_system_locale_uses_hmf1_file_when_env_unset_and_rejects_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "renku_clip_hmf1_locale_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let settings = dir.join("Locale settings");
        std::fs::write(&settings, make_hmf1_locale("es_ES")).unwrap();

        let no_env: [Option<String>; 3] = [None, None, None];
        assert_eq!(
            detect_system_locale_with_sources(None, &no_env, &[settings.as_path()]),
            "es"
        );
        // Env var takes precedence over HMF1 file
        let de_env = [None, None, Some("de_DE.UTF-8".to_string())];
        assert_eq!(
            detect_system_locale_with_sources(None, &de_env, &[settings.as_path()]),
            "de"
        );
        // Explicit override takes precedence over both
        assert_eq!(
            detect_system_locale_with_sources(Some("ja"), &de_env, &[settings.as_path()]),
            "ja"
        );

        // Symlinked Locale settings is refused by read_file_capped_opt (O_NOFOLLOW)
        let sym = dir.join("Locale settings link");
        std::os::unix::fs::symlink(&settings, &sym).unwrap();
        assert_eq!(
            detect_system_locale_with_sources(None, &no_env, &[sym.as_path()]),
            "en"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_localized_single_pass_prevents_placeholder_injection() {
        let formatted = format_localized_single_pass(
            "{a} -> {b}",
            &[("{a}", "{b}"), ("{b}", "INJECTED")],
        );
        assert_eq!(formatted, "{b} -> INJECTED");

        let fr = Catalog::load_for_locale(Some("fr"));
        assert_eq!(fr.tr_fmt("{n}m ago", &[("{n}", "5")]), "il y a 5 min");
    }

    #[test]
    fn disk_catalog_overlays_embedded_entries_without_dropping_new_keys() {
        let dir = std::env::temp_dir().join(format!(
            "renku_clip_catkeys_overlay_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let disk_cat = dir.join("fr.catkeys");
        std::fs::write(
            &disk_cat,
            "1\tfrench\tapplication/x-vnd.RenkuOS-Clipboard\t0\nClipboard\tApp\t\tMon Presse-papiers\n",
        )
        .unwrap();

        let cat = Catalog::load_with_disk_overlay("fr".to_string(), &disk_cat);
        assert_eq!(cat.tr("Clipboard"), "Mon Presse-papiers");
        assert_eq!(cat.tr("Passwords included"), "Mots de passe inclus");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_five_embedded_catalogs_share_identical_key_set() {
        let en_keys: BTreeSet<String> = parse_catkeys(EMBEDDED_EN).into_keys().collect();
        for (code, raw) in [
            ("fr", EMBEDDED_FR),
            ("de", EMBEDDED_DE),
            ("es", EMBEDDED_ES),
            ("ja", EMBEDDED_JA),
        ] {
            let keys: BTreeSet<String> = parse_catkeys(raw).into_keys().collect();
            let missing: Vec<&String> = en_keys.difference(&keys).collect();
            let extra: Vec<&String> = keys.difference(&en_keys).collect();
            assert!(
                missing.is_empty() && extra.is_empty(),
                "catalog '{code}' out of sync with en.catkeys: missing={missing:?}, extra={extra:?}"
            );
        }
    }
}
