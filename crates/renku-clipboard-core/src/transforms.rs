// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! One-click pure-Rust clipboard text transformations.

use crate::fs_util::sanitize_display_text;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickTransform {
    TrimWhitespace,
    Uppercase,
    Lowercase,
    FormatJson,
    UrlDecode,
    OneLine,
    StripFormatting,
}

impl QuickTransform {
    pub fn from_cli_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "trim" | "trim-whitespace" => Some(Self::TrimWhitespace),
            "upper" | "uppercase" => Some(Self::Uppercase),
            "lower" | "lowercase" => Some(Self::Lowercase),
            "json" | "format-json" => Some(Self::FormatJson),
            "urldecode" | "url-decode" => Some(Self::UrlDecode),
            "oneline" | "one-line" => Some(Self::OneLine),
            "plain" | "strip" | "strip-formatting" => Some(Self::StripFormatting),
            _ => None,
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::TrimWhitespace => "Trim Whitespace",
            Self::Uppercase => "UPPERCASE",
            Self::Lowercase => "lowercase",
            Self::FormatJson => "Format JSON",
            Self::UrlDecode => "URL Decode",
            Self::OneLine => "One Line",
            Self::StripFormatting => "Plain Text",
        }
    }
}

pub fn apply_transform(input: &str, op: QuickTransform) -> Result<String, String> {
    match op {
        QuickTransform::TrimWhitespace => {
            let trimmed: Vec<&str> = input.trim().lines().map(str::trim_end).collect();
            Ok(trimmed.join("\n"))
        }
        QuickTransform::Uppercase => Ok(input.to_uppercase()),
        QuickTransform::Lowercase => Ok(input.to_lowercase()),
        QuickTransform::FormatJson => {
            let val: serde_json::Value =
                serde_json::from_str(input.trim()).map_err(|_| "Not valid JSON".to_string())?;
            serde_json::to_string_pretty(&val)
                .map_err(|e| format!("Failed to format JSON: {e}"))
        }
        QuickTransform::UrlDecode => percent_decode_utf8(input),
        QuickTransform::OneLine => {
            let collapsed: Vec<&str> = input.split_whitespace().collect();
            Ok(collapsed.join(" "))
        }
        QuickTransform::StripFormatting => Ok(sanitize_display_text(input, true)),
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_utf8(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "Decoded bytes are not valid UTF-8".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_transforms_work_end_to_end() {
        assert_eq!(
            apply_transform("  hello   \n  world  \n", QuickTransform::TrimWhitespace).unwrap(),
            "hello\n  world"
        );
        assert_eq!(
            apply_transform("RenkuOS", QuickTransform::Uppercase).unwrap(),
            "RENKUOS"
        );
        assert_eq!(
            apply_transform("RenkuOS", QuickTransform::Lowercase).unwrap(),
            "renkuos"
        );
        assert_eq!(
            apply_transform("{\"a\":1,\"b\":[2]}", QuickTransform::FormatJson).unwrap(),
            "{\n  \"a\": 1,\n  \"b\": [\n    2\n  ]\n}"
        );
        assert!(apply_transform("not json", QuickTransform::FormatJson).is_err());
        assert_eq!(
            apply_transform("hello%20world+caf%C3%A9", QuickTransform::UrlDecode).unwrap(),
            "hello world café"
        );
        assert_eq!(
            apply_transform("line1\n   line2\t\tline3", QuickTransform::OneLine).unwrap(),
            "line1 line2 line3"
        );
    }
}
