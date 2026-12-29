// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Smart content classification (Color, Link, Code, Plain Text) and privacy
//! secret-detection heuristics.

use crate::model::ClipKind;

/// Parsed color metadata for `#RGB`, `#RRGGBB`, `#RRGGBBAA`, or `rgb(r, g, b)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub hex: String,
    pub rgb_label: String,
    pub hsl_label: String,
    pub rgb_u32: u32,
}

impl ParsedColor {
    pub fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        let hex = format!("#{r:02X}{g:02X}{b:02X}");
        let rgb_label = format!("RGB({r}, {g}, {b})");
        let (h, s, l) = rgb_to_hsl(r, g, b);
        let hsl_label = format!("HSL({h}°, {s}%, {l}%)");
        let rgb_u32 = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
        Self {
            r,
            g,
            b,
            hex,
            rgb_label,
            hsl_label,
            rgb_u32,
        }
    }
}

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (u16, u8, u8) {
    let rf = f32::from(r) / 255.0;
    let gf = f32::from(g) / 255.0;
    let bf = f32::from(b) / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;
    let l = (max + min) / 2.0;

    let (h, s) = if delta < 1e-6 {
        (0.0f32, 0.0f32)
    } else {
        let s = delta / (1.0 - (2.0 * l - 1.0).abs()).max(1e-6);
        let mut h = if (max - rf).abs() < 1e-6 {
            ((gf - bf) / delta) % 6.0
        } else if (max - gf).abs() < 1e-6 {
            (bf - rf) / delta + 2.0
        } else {
            (rf - gf) / delta + 4.0
        };
        h *= 60.0;
        if h < 0.0 {
            h += 360.0;
        }
        (h, s)
    };

    (
        (h.round() as u16) % 360,
        (s.clamp(0.0, 1.0) * 100.0).round() as u8,
        (l.clamp(0.0, 1.0) * 100.0).round() as u8,
    )
}

/// Parses a single-token color string (`#RGB`, `#RRGGBB`, `#RRGGBBAA`, `rgb(r, g, b)`).
pub fn parse_color(raw: &str) -> Option<ParsedColor> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 40 || s.contains('\n') {
        return None;
    }
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 3 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            return Some(ParsedColor::from_rgb(r, g, b));
        }
        if (hex.len() == 6 || hex.len() == 8) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some(ParsedColor::from_rgb(r, g, b));
        }
        return None;
    }

    let lower = s.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgb(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() == 3 {
            let r = parts[0].parse::<u8>().ok()?;
            let g = parts[1].parse::<u8>().ok()?;
            let b = parts[2].parse::<u8>().ok()?;
            return Some(ParsedColor::from_rgb(r, g, b));
        }
    }
    None
}

/// Returns true if `raw` is a clean single-line URL.
pub fn is_url(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s.len() > 2048 || s.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    for scheme in [
        "https://",
        "http://",
        "webcal://",
        "ssh://",
        "ftp://",
        "mailto:",
    ] {
        if let Some(rest) = lower.strip_prefix(scheme) {
            return !rest.is_empty() && (rest.contains('.') || rest.starts_with("localhost"));
        }
    }
    false
}

/// Heuristic detector for CLI commands, JSON, SQL, and source code snippets.
pub fn looks_like_code(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    let first_line = s.lines().next().unwrap_or("").trim();
    let lower_first = first_line.to_ascii_lowercase();

    const CLI_PREFIXES: &[&str] = &[
        "cargo ",
        "git ",
        "ssh ",
        "scp ",
        "sudo ",
        "pkgman ",
        "renku-",
        "curl ",
        "wget ",
        "docker ",
        "kubectl ",
        "npm ",
        "pnpm ",
        "python ",
        "python3 ",
        "rustc ",
        "jam ",
        "make ",
        "cmake ",
        "#!/",
        "$ ",
    ];
    if CLI_PREFIXES.iter().any(|p| lower_first.starts_with(p)) {
        return true;
    }

    // Bounded JSON object / array check (avoid 2 MiB DOM parse on huge text)
    if s.len() <= 64 * 1024
        && ((s.starts_with('{') && s.ends_with('}')) || (s.starts_with('[') && s.ends_with(']')))
        && serde_json::from_str::<serde_json::Value>(s).is_ok()
    {
        return true;
    }

    const CODE_PREFIXES: &[&str] = &[
        "fn ",
        "pub fn ",
        "pub struct ",
        "struct ",
        "enum ",
        "impl ",
        "use ",
        "const ",
        "let ",
        "import ",
        "from ",
        "def ",
        "class ",
        "function ",
        "export ",
        "select ",
        "#include",
    ];
    if CODE_PREFIXES.iter().any(|p| lower_first.starts_with(p)) {
        return true;
    }

    let syntax_hits = ["::", "->", "=>", "&&", " || ", "--", "();", "==", "!="]
        .iter()
        .filter(|tok| s.contains(**tok))
        .count();
    syntax_hits >= 2 || (s.contains('{') && s.contains('}') && s.contains(';'))
}

/// Classifies plain text into `Color`, `Link`, `Code`, or `Text`.
pub fn classify_text(raw: &str) -> ClipKind {
    if parse_color(raw).is_some() {
        ClipKind::Color
    } else if is_url(raw) {
        ClipKind::Link
    } else if looks_like_code(raw) {
        ClipKind::Code
    } else {
        ClipKind::Text
    }
}

fn is_known_secret_token(tok: &str) -> bool {
    let tok = tok.trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';' | ')' | '('));
    if tok.len() < 20 {
        return false;
    }
    const TOKEN_PREFIXES: &[&str] = &[
        "ghp_",
        "gho_",
        "ghs_",
        "ghu_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "AKIA",
        "ASIA",
        "sk-",
        "sk_live_",
        "rk_live_",
        "whsec_",
        "npm_",
        "pypi-",
        "hf_",
        "SG.",
        "xoxb-",
        "xoxp-",
        "AIzaSy",
    ];
    if TOKEN_PREFIXES.iter().any(|p| tok.starts_with(p)) {
        return true;
    }
    // 3-segment base64url JWT (`eyJ...`)
    if tok.starts_with("eyJ") && tok.matches('.').count() == 2 && tok.len() >= 40 {
        let parts: Vec<&str> = tok.split('.').collect();
        if parts.len() == 3 && parts.iter().all(|p| p.len() >= 10) {
            return true;
        }
    }
    false
}

fn has_credential_in_url(s: &str) -> bool {
    let Some(scheme_pos) = s.find("://") else {
        return false;
    };
    let rest = &s[scheme_pos + 3..];
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if let Some((userinfo, host)) = authority.split_once('@')
        && !host.is_empty()
        && let Some((user, pass)) = userinfo.split_once(':')
    {
        return !user.is_empty() && !pass.is_empty();
    }
    false
}

fn is_plain_email_or_git_scp(s: &str) -> bool {
    if s.starts_with("git@") && s.contains(':') {
        return true;
    }
    if let Some((local, domain)) = s.split_once('@')
        && !local.is_empty()
        && domain.contains('.')
        && !domain.contains('@')
        && !domain.contains(':')
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
        && domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return true;
    }
    false
}

/// Conservative privacy heuristic to avoid capturing passwords, API keys, JWTs,
/// auth headers, credential URLs, or PEM/PGP private keys.
pub fn looks_like_secret(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    // PEM & PGP private keys
    if s.contains("-----BEGIN ") && s.contains("PRIVATE KEY") {
        return true;
    }
    // HTTP Authorization headers
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("authorization:")
        && (lower.contains("bearer ") || lower.contains("basic "))
    {
        return true;
    }
    // Scan whitespace/assignment-separated tokens (capped for performance)
    for chunk in s.split_whitespace().take(64) {
        if has_credential_in_url(chunk) || is_known_secret_token(chunk) {
            return true;
        }
        if let Some((_k, v)) = chunk.split_once('=')
            && is_known_secret_token(v)
        {
            return true;
        }
    }
    // High-entropy single-token password heuristic: 12..=128 chars, no whitespace,
    // not URL/path/email/git-scp, containing upper + lower + digit + symbol.
    if !s.chars().any(char::is_whitespace)
        && s.len() >= 12
        && s.len() <= 128
        && !s.contains("://")
        && !s.starts_with('/')
        && !s.starts_with('.')
        && !is_plain_email_or_git_scp(s)
    {
        let has_upper = s.bytes().any(|b| b.is_ascii_uppercase());
        let has_lower = s.bytes().any(|b| b.is_ascii_lowercase());
        let has_digit = s.bytes().any(|b| b.is_ascii_digit());
        let has_sym = s.bytes().any(|b| b.is_ascii_punctuation());
        if has_upper && has_lower && has_digit && has_sym {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_colors_links_code_and_plain_text() {
        assert_eq!(classify_text("#FFCB00"), ClipKind::Color);
        assert_eq!(classify_text("rgb(47, 124, 246)"), ClipKind::Color);
        let c = parse_color("#FFCB00").unwrap();
        assert_eq!(c.rgb_label, "RGB(255, 203, 0)");
        assert_eq!(c.rgb_u32, 0xFFCB00);

        assert_eq!(
            classify_text("https://github.com/ltouati/RenkuCalendar"),
            ClipKind::Link
        );
        assert_eq!(
            classify_text("cargo test --locked --workspace"),
            ClipKind::Code
        );
        assert_eq!(classify_text("{\"ok\": true}"), ClipKind::Code);
        assert_eq!(
            classify_text("Let's ship the clipboard manager today."),
            ClipKind::Text
        );
    }

    #[test]
    fn secret_filter_blocks_keys_tokens_jwts_headers_and_cred_urls() {
        assert!(looks_like_secret(
            "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----"
        ));
        assert!(looks_like_secret(
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\nabc\n-----END PGP PRIVATE KEY BLOCK-----"
        ));
        assert!(looks_like_secret("ghp_1234567890abcdef1234567890abcdef1234"));
        assert!(looks_like_secret("export OPENAI_API_KEY=sk-proj-1234567890abcdef1234567890"));
        assert!(looks_like_secret("Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghijkl"));
        assert!(looks_like_secret("postgres://admin:supersecret@db.internal:5432/prod"));
        assert!(looks_like_secret("K9#mP2!vQ8$zL4@wX1"));
        assert!(looks_like_secret("Ab1-Cd2-Ef3-Gh4"));
        // Non-secrets must NOT be blocked
        assert!(!looks_like_secret("https://example.com/a?b=1&c=2"));
        assert!(!looks_like_secret("cargo test --locked --workspace"));
        assert!(!looks_like_secret("git@github.com:ltouati/RenkuClipboard.git"));
        assert!(!looks_like_secret("User1@example.com"));
    }
}
