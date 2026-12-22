use regex::Regex;
use std::sync::LazyLock;

use crate::template_fold::normalize_volatile_tokens;

static RULE_CODE: LazyLock<Regex> = LazyLock::new(|| {
    // A pair of slash-separated words can be a private directory, not a rule.
    Regex::new(r"(?:^|[\s\[])(TS[0-9]{1,8}|[A-Z]{1,5}[0-9]{2,5}|no-[a-z0-9-]{2,48})(?:[\s\]:,]|$)")
        .expect("diagnostic rule code")
});

pub(super) fn label(raw: &str, fingerprint: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let category = if raw.starts_with("[-] ") {
        "pester"
    } else if raw.starts_with("Failed ") {
        "dotnet-test"
    } else if raw.contains('×') || raw.contains('✗') || lower.contains("biome") {
        "biome"
    } else if lower.contains("eslint") || lower.contains("no-undef") {
        "eslint"
    } else if lower.contains("ruff") || lower.contains("pyright") || RULE_CODE.is_match(raw) {
        "lint"
    } else if lower.contains("pester") {
        "pester"
    } else if lower.contains("dotnet") {
        "dotnet-test"
    } else if raw.starts_with("FAIL") || raw.starts_with("test ") || raw.starts_with("not ok ") {
        "test"
    } else if lower.contains("error") || lower.contains("exception") {
        "compiler"
    } else {
        "failure"
    };
    let code = if category == "biome" {
        static BIOME_RULE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?:^|\s)(lint/[a-z0-9-]{1,48}/[A-Za-z][A-Za-z0-9]{1,63}):?(?:\s|$)")
                .expect("Biome rule")
        });
        BIOME_RULE
            .captures(raw)
            .map(|captures| captures[1].to_owned())
            .unwrap_or_else(|| "error".into())
    } else {
        RULE_CODE
            .captures(raw)
            .map(|captures| captures[1].to_ascii_lowercase())
            .unwrap_or_else(|| "error".into())
    };
    format!(
        "{category}:{code} #{}",
        &fingerprint[..12.min(fingerprint.len())]
    )
}

// Match the redacted codes emitted by label(). Only Biome rule
// names contain mixed case, and only their two fixed separators are allowed.
fn safe_error_code(kind: &str, code: &str) -> bool {
    if code == "error" {
        return true;
    }
    let slug = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if kind == "biome" {
        let Some((group, rule)) = code.strip_prefix("lint/").and_then(|s| s.split_once('/')) else {
            return false;
        };
        return (1..=48).contains(&group.len())
            && slug(group)
            && (2..=64).contains(&rule.len())
            && rule.as_bytes()[0].is_ascii_alphabetic()
            && rule.bytes().all(|b| b.is_ascii_alphanumeric());
    }
    if let Some(rule) = code.strip_prefix("no-") {
        return (2..=48).contains(&rule.len()) && slug(rule);
    }
    let Some(index) = code.find(|ch: char| ch.is_ascii_digit()) else {
        return false;
    };
    let (prefix, digits) = code.split_at(index);
    let length = if prefix == "ts" { 1..=8 } else { 2..=5 };
    (1..=5).contains(&prefix.len())
        && prefix.bytes().all(|b| b.is_ascii_lowercase())
        && length.contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Validate and bound labels from persisted records before exposing them in a report.
pub fn safe_error_labels(labels: &[String]) -> Vec<String> {
    labels
        .iter()
        .filter_map(|label| {
            let (kind_and_code, digest) = label.split_once(" #")?;
            if digest.len() != 12 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            let (kind, code) = kind_and_code.split_once(':')?;
            if !matches!(
                kind,
                "biome"
                    | "eslint"
                    | "lint"
                    | "pester"
                    | "dotnet-test"
                    | "test"
                    | "compiler"
                    | "failure"
            ) || !safe_error_code(kind, code)
            {
                return None;
            }
            Some(format!("{kind}:{code} #{}", digest.to_ascii_lowercase()))
        })
        .take(5)
        .collect()
}

pub(super) fn stable_text(raw: &str) -> String {
    normalize_volatile_tokens(raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_labels_reject_paths_and_preserve_legacy_rule_case() {
        let labels = [
            "biome:lint/suspicious/noDebugger/private #abcdef012345",
            "biome:lint/private/User.ts #abcdef012345",
            "lint:src/private #abcdef012345",
            "compiler:secret_token #abcdef012345",
            "biome:lint/suspicious/noDebugger #abcdef01234g",
            "lint:F401 #abcdef012345",
            "biome:lint/suspicious/nodebugger #ABCDEF012345",
            "lint:ts2339 #abcdef012345",
            "biome:error #abcdef012345",
        ]
        .map(str::to_owned);
        assert_eq!(
            safe_error_labels(&labels),
            [
                "biome:lint/suspicious/nodebugger #abcdef012345",
                "lint:ts2339 #abcdef012345",
                "biome:error #abcdef012345",
            ]
        );
    }

    #[test]
    fn safe_labels_keep_rule_codes_but_drop_diagnostic_contents() {
        let secret =
            r"C:\Users\alice\private\app.py:12:4: F401 Imported secret_token from /private/data";
        let label = label(secret, "0123456789abcdef");
        assert_eq!(label, "lint:f401 #0123456789ab");
        assert!(!label.contains("alice") && !label.contains("secret_token"));
    }
}
