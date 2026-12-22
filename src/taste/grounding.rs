use crate::db::models::{DimensionKind, PreferencePolarity, PreferenceScope, PreferenceStrength};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

pub fn normalize_whitespace(text: &str) -> String {
    let lower = text.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut in_ws = true;
    for ch in lower.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Shared canonical normalizer matching `liquid-core/src/grounding.ts::normalizeDimensionKey`.
pub fn normalize_dimension_key(raw: &str) -> String {
    let replaced = raw.trim().replace('ß', "ss").replace('ẞ', "ss");
    let stripped: String = replaced
        .nfkd()
        .filter(|c| !unicode_normalization::char::is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase();

    let mut out = String::with_capacity(36);
    let mut prev_underscore = true;
    for ch in stripped.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.len() > 36 {
        out.truncate(36);
    }
    out
}

pub fn format_default_dimension_label(key: &str) -> String {
    let words = key.replace('_', " ");
    let trimmed = words.trim();
    if trimmed.is_empty() {
        return key.to_string();
    }
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => key.to_string(),
    }
}

/// Verifies that `quote` appears verbatim (case/whitespace-normalized, NFC) inside `source`,
/// respecting Unicode letter/number word boundaries at edges.
/// Matches `liquid-core/src/grounding.ts::verifyQuote`.
pub fn verify_quote(source: &str, quote: &str) -> bool {
    let clean_source: String = normalize_whitespace(source).nfc().collect();
    let clean_quote: String = normalize_whitespace(quote).nfc().collect();
    if clean_quote.chars().count() < 2 || clean_source.is_empty() {
        return false;
    }

    let starts_word = clean_quote
        .chars()
        .next()
        .map(|c| c.is_alphanumeric())
        .unwrap_or(false);
    let ends_word = clean_quote
        .chars()
        .last()
        .map(|c| c.is_alphanumeric())
        .unwrap_or(false);

    for (start_idx, matched) in clean_source.match_indices(&clean_quote) {
        let end_idx = start_idx + matched.len();
        let before_ok = if starts_word {
            clean_source[..start_idx]
                .chars()
                .next_back()
                .map(|c| !c.is_alphanumeric())
                .unwrap_or(true)
        } else {
            true
        };
        let after_ok = if ends_word {
            clean_source[end_idx..]
                .chars()
                .next()
                .map(|c| !c.is_alphanumeric())
                .unwrap_or(true)
        } else {
            true
        };
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

fn is_grouped_thousands(s: &str, sep: char) -> bool {
    let body = s.strip_prefix('-').unwrap_or(s);
    let parts: Vec<&str> = body.split(sep).collect();
    if parts.len() < 2 {
        return false;
    }
    let first_ok = !parts[0].is_empty()
        && parts[0].len() <= 3
        && parts[0].bytes().all(|b| b.is_ascii_digit());
    if !first_ok {
        return false;
    }
    parts[1..]
        .iter()
        .all(|p| p.len() == 3 && p.bytes().all(|b| b.is_ascii_digit()))
}

fn parse_numeric_token_candidates(raw_token: &str) -> Vec<f64> {
    let compact: String = raw_token
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '\u{00A0}' && *c != '\u{202F}')
        .collect();
    let mut candidates = Vec::new();
    let has_dot = compact.contains('.');
    let has_comma = compact.contains(',');

    let mut push_finite = |s: String| {
        if let Ok(v) = s.parse::<f64>() {
            if v.is_finite() && !candidates.iter().any(|x: &f64| (*x - v).abs() < 1e-12) {
                candidates.push(v);
            }
        }
    };

    if has_dot && has_comma {
        let last_comma = compact.rfind(',').unwrap();
        let last_dot = compact.rfind('.').unwrap();
        if last_comma > last_dot {
            push_finite(compact.replace('.', "").replace(',', "."));
        } else {
            push_finite(compact.replace(',', ""));
        }
    } else if has_comma {
        if is_grouped_thousands(&compact, ',') {
            push_finite(compact.replace(',', ""));
        }
        push_finite(compact.replace(',', "."));
    } else if has_dot {
        if is_grouped_thousands(&compact, '.') {
            push_finite(compact.replace('.', ""));
        }
        push_finite(compact);
    } else {
        push_finite(compact);
    }

    candidates
}

fn is_num_sep(c: char) -> bool {
    c == '.' || c == ',' || c == ' ' || c == '\u{00A0}' || c == '\u{202F}' || c == '\t'
}

/// Verifies that a numeric value appears in `quote` (US, EU, and `k`-shorthand).
/// Matches `liquid-core/src/grounding.ts::quoteContainsNumber`.
pub fn quote_contains_number(quote: &str, expected: f64) -> bool {
    if !expected.is_finite() {
        return false;
    }
    let chars: Vec<char> = quote.chars().collect();
    let n = chars.len();
    let mut i = 0;

    while i < n {
        let start = i;
        if chars[i] == '-' && i + 1 < n && chars[i + 1].is_ascii_digit() {
            i += 1;
        }
        if i >= n || !chars[i].is_ascii_digit() {
            i = start + 1;
            continue;
        }
        while i < n && chars[i].is_ascii_digit() {
            i += 1;
        }
        // Consume grouped separator + digits pairs: ([\s\u00A0\u202F.,]\d+)*
        loop {
            if i + 1 < n && is_num_sep(chars[i]) && chars[i + 1].is_ascii_digit() {
                i += 1;
                while i < n && chars[i].is_ascii_digit() {
                    i += 1;
                }
            } else {
                break;
            }
        }
        let num_end = i;

        // Optional trailing `\s*k\b`
        let mut k_idx = num_end;
        while k_idx < n && chars[k_idx].is_whitespace() {
            k_idx += 1;
        }
        let has_k = if k_idx < n && (chars[k_idx] == 'k' || chars[k_idx] == 'K') {
            let after_k = k_idx + 1;
            let word_boundary = after_k >= n || !(chars[after_k].is_ascii_alphanumeric() || chars[after_k] == '_');
            if word_boundary {
                i = after_k;
                true
            } else {
                false
            }
        } else {
            false
        };

        let num_part: String = chars[start..num_end].iter().collect();
        for num in parse_numeric_token_candidates(&num_part) {
            if !has_k && (num - expected).abs() < 1e-6 {
                return true;
            }
            if has_k && (num * 1000.0 - expected).abs() < 1e-3 {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GroundedPreference {
    pub dim: String,
    pub label: String,
    pub kind: DimensionKind,
    pub polarity: PreferencePolarity,
    pub strength: PreferenceStrength,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<PreferenceScope>,
    #[serde(default)]
    pub supersede: bool,
    pub quote: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
}

/// Validates an extracted preference against raw authenticated operator text.
/// Rejects any item whose quote is not verbatim in `source_text`. Ignores model confidence.
pub fn validate_grounded_preference(
    source_text: &str,
    raw: &serde_json::Value,
) -> Option<GroundedPreference> {
    let obj = raw.as_object()?;
    let raw_dim = obj.get("dim").and_then(|v| v.as_str())?;
    let raw_quote = obj.get("quote").and_then(|v| v.as_str())?;

    let dim = normalize_dimension_key(raw_dim);
    if dim.is_empty() {
        return None;
    }

    let quote = raw_quote.trim().to_string();
    if !verify_quote(source_text, &quote) {
        return None;
    }

    let kind = obj
        .get("kind")
        .and_then(|v| v.as_str())
        .map(DimensionKind::parse)
        .unwrap_or(DimensionKind::Bool);

    let polarity = obj
        .get("polarity")
        .and_then(|v| v.as_str())
        .map(PreferencePolarity::parse)
        .unwrap_or(PreferencePolarity::Want);

    let strength = obj
        .get("strength")
        .and_then(|v| v.as_str())
        .map(PreferenceStrength::parse)
        .unwrap_or(PreferenceStrength::Nice);

    let scope = obj
        .get("scope")
        .and_then(|v| v.as_str())
        .and_then(|s| match s {
            "user" => Some(PreferenceScope::User),
            "context" | "project" => Some(PreferenceScope::Context),
            "session" => Some(PreferenceScope::Session),
            _ => None,
        });

    let supersede = obj
        .get("supersede")
        .and_then(|v| v.as_bool())
        .unwrap_or(polarity == PreferencePolarity::Indifferent);

    let label = obj
        .get("label")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(42).collect::<String>())
        .unwrap_or_else(|| format_default_dimension_label(&dim));

    let rule_summary = obj
        .get("rule_summary")
        .or_else(|| obj.get("proposed_rule"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().chars().take(240).collect::<String>())
        .filter(|s| !s.is_empty());

    let target_kind = obj
        .get("target_kind")
        .and_then(|v| v.as_str())
        .filter(|s| {
            matches!(
                *s,
                "taste_rule" | "bloom_decision" | "second_brain_capture" | "skill_patch"
            )
        })
        .map(|s| s.to_string());

    let target_path = obj
        .get("target_path")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Some(GroundedPreference {
        dim,
        label,
        kind,
        polarity,
        strength,
        scope,
        supersede,
        quote,
        rule_summary,
        target_kind,
        target_path,
    })
}
