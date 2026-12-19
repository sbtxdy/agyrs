//! Shared execution options, input validation, stream encoding resolution and filter compilation.

use crate::output::{StreamEncoding, compile_log_pattern};
use crate::shared::limits::{MAX_STDIN_BYTES, OUTPUT_CAP_BYTES};
use crate::shared::settings::is_strip_ansi_default;
use regex::Regex;
use serde::{Deserialize, Serialize};

pub use crate::shared::limits::{MAX_CONTEXT_LINES, MAX_TAIL_LINES};

/// Wire-compatible compaction policy shared by foreground and settled job previews.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "serde_json::Value", into = "serde_json::Value")]
#[repr(u8)]
pub enum VerifyCompact {
    #[default]
    Off,
    Always,
    OnFail,
    /// Only a completed exec with its original command and output can opt into Auto.
    Auto,
}

impl VerifyCompact {
    /// Forced modes can be resolved without examining a command or its output.
    pub fn applies(self, failed: bool) -> bool {
        matches!(self, Self::Always) || (failed && matches!(self, Self::OnFail))
    }
}

impl TryFrom<serde_json::Value> for VerifyCompact {
    type Error = &'static str;
    fn try_from(value: serde_json::Value) -> Result<Self, Self::Error> {
        match value {
            serde_json::Value::Bool(true) => Ok(Self::Always),
            serde_json::Value::Bool(false) => Ok(Self::Off),
            serde_json::Value::String(s) if s == "always" => Ok(Self::Always),
            serde_json::Value::String(s) if s == "off" => Ok(Self::Off),
            serde_json::Value::String(s) if s == "on_fail" => Ok(Self::OnFail),
            serde_json::Value::String(s) if s == "auto" => Ok(Self::Auto),
            _ => Err("verify_compact must be auto, always, off, or on_fail"),
        }
    }
}

impl From<VerifyCompact> for serde_json::Value {
    fn from(mode: VerifyCompact) -> Self {
        match mode {
            VerifyCompact::Off => Self::from("off"),
            VerifyCompact::Always => Self::from("always"),
            VerifyCompact::OnFail => Self::from("on_fail"),
            VerifyCompact::Auto => Self::from("auto"),
        }
    }
}

/// Per-execution output decoding, preview, line selection and stderr-merging options.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecOptions {
    #[serde(default)]
    pub encoding: Option<StreamEncoding>,
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
    #[serde(default)]
    pub tail_bytes: Option<usize>,
    #[serde(default)]
    pub tail_lines: Option<usize>,
    #[serde(default)]
    pub filter_regex: Option<String>,
    #[serde(default)]
    pub context_lines: Option<usize>,
    #[serde(default)]
    pub case_sensitive: Option<bool>,
    #[serde(default)]
    pub strip_ansi: Option<bool>,
    #[serde(default)]
    pub merge_stderr: Option<bool>,
    #[serde(default)]
    pub verify_compact: Option<VerifyCompact>,
    #[serde(default)]
    pub digest: Option<bool>,
}

/// Validate numeric bounds shared by `ExecOptions` and `ReadOptions`.
pub fn validate_common_option_bounds(
    max_output_bytes: Option<usize>,
    tail_bytes: Option<usize>,
    tail_lines: Option<usize>,
    context_lines: Option<usize>,
) -> Result<(), String> {
    if let Some(n) = max_output_bytes
        && (n == 0 || n > OUTPUT_CAP_BYTES)
    {
        return Err(format!(
            "options.max_output_bytes must be between 1 and {OUTPUT_CAP_BYTES}."
        ));
    }
    if let Some(n) = tail_bytes
        && (n == 0 || n > OUTPUT_CAP_BYTES)
    {
        return Err(format!(
            "options.tail_bytes must be between 1 and {OUTPUT_CAP_BYTES}."
        ));
    }
    if let Some(n) = tail_lines
        && (n == 0 || n > MAX_TAIL_LINES)
    {
        return Err(format!(
            "options.tail_lines must be between 1 and {MAX_TAIL_LINES}."
        ));
    }
    if let Some(n) = context_lines
        && n > MAX_CONTEXT_LINES
    {
        return Err(format!(
            "options.context_lines must be between 0 and {MAX_CONTEXT_LINES}."
        ));
    }
    Ok(())
}

impl ExecOptions {
    /// Batch items inherit omitted fields from the top-level execution options.
    pub(crate) fn with_defaults(&self, defaults: Option<&Self>) -> Self {
        let Some(base) = defaults else {
            return self.clone();
        };
        Self {
            encoding: self.encoding.or(base.encoding),
            max_output_bytes: self.max_output_bytes.or(base.max_output_bytes),
            tail_bytes: self.tail_bytes.or(base.tail_bytes),
            tail_lines: self.tail_lines.or(base.tail_lines),
            filter_regex: self
                .filter_regex
                .as_ref()
                .or(base.filter_regex.as_ref())
                .cloned(),
            context_lines: self.context_lines.or(base.context_lines),
            case_sensitive: self.case_sensitive.or(base.case_sensitive),
            strip_ansi: self.strip_ansi.or(base.strip_ansi),
            merge_stderr: self.merge_stderr.or(base.merge_stderr),
            verify_compact: self.verify_compact.or(base.verify_compact),
            digest: self.digest.or(base.digest),
        }
    }

    /// Effective ANSI stripping flag, falling back to `AGYRS_SHELL_STRIP_ANSI` (default `true`).
    pub fn effective_strip_ansi(&self) -> bool {
        self.strip_ansi.unwrap_or_else(is_strip_ansi_default)
    }

    /// Effective stderr merging flag (default `false`).
    pub fn effective_merge_stderr(&self) -> bool {
        self.merge_stderr.unwrap_or(false)
    }

    /// Validate numeric option bounds only (used for shared `exec_batch.options` before per-item merging).
    pub fn validate_bounds_only(&self) -> Result<(), String> {
        validate_common_option_bounds(
            self.max_output_bytes,
            self.tail_bytes,
            self.tail_lines,
            self.context_lines,
        )
    }

    pub(crate) fn selects_tail(&self) -> bool {
        self.tail_lines.is_some() || self.tail_bytes.is_some()
    }

    pub(crate) fn selects_partial_output(&self) -> bool {
        self.filter_regex.is_some() || self.selects_tail()
    }

    /// Validate numeric bounds and encoding compatibility without compiling `filter_regex`.
    pub fn validate_without_filter(&self) -> Result<(), String> {
        self.validate_bounds_only()?;
        let forced = self.verify_compact.unwrap_or_default().applies(true);
        let selected = self.selects_partial_output();
        if forced && selected {
            return Err(
                "options.verify_compact cannot be combined with filter_regex, tail_lines, or tail_bytes."
                    .to_string(),
            );
        }
        if self.digest == Some(true) && (forced || selected) {
            return Err(
                "options.digest cannot be combined with verify_compact, filter_regex, tail_lines, or tail_bytes."
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Validate numeric bounds, encoding compatibility and filter regex syntax.
    pub fn validate(&self) -> Result<Option<Regex>, String> {
        self.validate_without_filter()?;
        compile_exec_filter(self)
    }
}

/// Validate that `command` is non-empty and `stdin` does not exceed `MAX_STDIN_BYTES` (1 MiB UTF-8).
pub fn validate_command_and_stdin(command: &str, stdin: Option<&str>) -> Result<(), String> {
    if command.trim().is_empty() {
        return Err("Expected a non-empty command.".to_string());
    }
    if let Some(input) = stdin
        && input.len() > MAX_STDIN_BYTES
    {
        return Err("stdin exceeds 1 MiB of UTF-8.".to_string());
    }
    Ok(())
}

/// Compile `options.filter_regex` (checking `MAX_PATTERN_LENGTH` and honoring `case_sensitive`).
fn compile_exec_filter(opts: &ExecOptions) -> Result<Option<Regex>, String> {
    let Some(ref pattern) = opts.filter_regex else {
        return Ok(None);
    };
    compile_log_pattern(pattern, !opts.case_sensitive.unwrap_or(true)).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::limits::MAX_PATTERN_LENGTH;

    #[test]
    fn validates_command_and_stdin_limits() {
        assert!(validate_command_and_stdin("echo ok", None).is_ok());
        assert!(validate_command_and_stdin("   \t\r\n ", None).is_err());
        assert!(validate_command_and_stdin("", None).is_err());

        let exact = "a".repeat(MAX_STDIN_BYTES);
        assert!(validate_command_and_stdin("cat", Some(&exact)).is_ok());

        let over = "a".repeat(MAX_STDIN_BYTES + 1);
        assert!(validate_command_and_stdin("cat", Some(&over)).is_err());

        // Multi-byte UTF-8 counts raw UTF-8 bytes, not char count.
        let multibyte_over = "中".repeat(MAX_STDIN_BYTES / 3 + 1);
        assert!(multibyte_over.chars().count() < MAX_STDIN_BYTES);
        assert!(multibyte_over.len() > MAX_STDIN_BYTES);
        assert!(validate_command_and_stdin("cat", Some(&multibyte_over)).is_err());
    }

    #[test]
    fn compiles_exec_filter_with_case_flag_and_length_bound() {
        assert!(
            compile_exec_filter(&ExecOptions::default())
                .unwrap()
                .is_none()
        );

        let ci = ExecOptions {
            filter_regex: Some("error".to_string()),
            case_sensitive: Some(false),
            ..ExecOptions::default()
        };
        let re = compile_exec_filter(&ci).unwrap().unwrap();
        assert!(re.is_match("ERROR happened"));

        let cs = ExecOptions {
            filter_regex: Some("error".to_string()),
            case_sensitive: Some(true),
            ..ExecOptions::default()
        };
        let re_cs = compile_exec_filter(&cs).unwrap().unwrap();
        assert!(!re_cs.is_match("ERROR happened"));
        assert!(re_cs.is_match("error happened"));

        let cs_default = ExecOptions {
            filter_regex: Some("error".to_string()),
            ..ExecOptions::default()
        };
        let re_default = compile_exec_filter(&cs_default).unwrap().unwrap();
        assert!(!re_default.is_match("ERROR happened"));

        let empty = ExecOptions {
            filter_regex: Some(String::new()),
            ..ExecOptions::default()
        };
        assert!(compile_exec_filter(&empty).is_err());

        let too_long = ExecOptions {
            filter_regex: Some("x".repeat(MAX_PATTERN_LENGTH + 1)),
            ..ExecOptions::default()
        };
        assert!(compile_exec_filter(&too_long).is_err());

        let invalid = ExecOptions {
            filter_regex: Some("[unclosed".to_string()),
            ..ExecOptions::default()
        };
        assert!(compile_exec_filter(&invalid).is_err());
    }
}
