//! Silence and interactive-prompt diagnosis for still-running pipe-backed commands.
//! This module only inspects captured output and reports a hint; it never stops a command.

use crate::output::channel::OutputChannel;
use crate::output::window_read::read_retained_tail_text;
use crate::shared::limits::PROMPT_SILENCE_MS;
use regex::Regex;
use serde::Serialize;
use std::sync::LazyLock;
use std::time::Instant;

const PROMPT_TAIL_BYTES: usize = 4096;

struct PromptRule {
    kind: &'static str,
    label: &'static str,
    custom_hint: Option<&'static str>,
    pattern: Regex,
}

static PROMPT_RULES: LazyLock<Vec<PromptRule>> = LazyLock::new(|| {
    vec![
        PromptRule {
            kind: "confirm",
            label: "a yes/no question",
            custom_hint: None,
            pattern: Regex::new(
                r"(?i)(?:\[(?:y/n|yes/no|y,n)\]|\((?:y/n|yes/no(?:/\[fingerprint\])?|y)\))[\s:?？]*$|\[Y\]\s*Yes\b[^\r\n]{0,80}\[N\]\s*No\b|(?:是否继续|确认继续|继续吗)\s*[?？]?\s*(?:[\[(](?:y/n|yes/no)[\])])?\s*[?？:：]?\s*$",
            )
            .expect("confirm prompt regex must compile"),
        },
        PromptRule {
            kind: "press_key",
            label: "a keypress prompt",
            custom_hint: None,
            pattern: Regex::new(
                r"(?i)^\s*[^\r\n]{0,40}(?:press (?:any key|enter|return) to continue|按(?:任意|回车|enter)键继续)[\s.。…!?！？]*$",
            )
            .expect("press_key prompt regex must compile"),
        },
        PromptRule {
            kind: "password",
            label: "a password or credential prompt",
            custom_hint: None,
            pattern: Regex::new(
                r"(?i)^\s*[^\r\n:：]{0,80}(?:password|passphrase|passwd|enter pin|otp|mfa(?: code)?|verification code|请输入密码|密码)\s*(?:for [^\r\n]{1,80})?\s*[:：]\s*$",
            )
            .expect("password prompt regex must compile"),
        },
        PromptRule {
            kind: "username",
            label: "a user name prompt",
            custom_hint: None,
            pattern: Regex::new(
                r"(?i)^\s*[^\r\n:：]{0,80}(?:username|user name|login|请输入用户名|用户名)\s*(?:for [^\r\n]{1,80})?\s*[:：]\s*$",
            )
            .expect("username prompt regex must compile"),
        },
        PromptRule {
            kind: "input",
            label: "an input prompt",
            custom_hint: None,
            pattern: Regex::new(
                r"(?i)^\s*[^\r\n]{0,120}?(?:enter|input|type|provide|specify)[^\r\n]{0,120}:\s*$",
            )
            .expect("input prompt regex must compile"),
        },
        PromptRule {
            kind: "lock_wait",
            label: "a file or build lock wait",
            custom_hint: Some(
                "The process appears blocked waiting for a file or build lock. Check lock holders with `agyrs file-locks` or wait via job_wait.",
            ),
            pattern: Regex::new(
                r"(?i)(?:blocking waiting for file lock|another git process seems to be running|waiting for (?:cache |file |package )?lock|\bindex\.lock\b)",
            )
            .expect("lock_wait prompt regex must compile"),
        },
    ]
});

/// Diagnostic emitted when a running process has gone quiet on an interactive prompt,
/// a lock wait, or prolonged zero-byte silence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SilenceDiagnosis {
    pub kind: &'static str,
    pub last_output_age_ms: u64,
    pub hint: String,
}

impl SilenceDiagnosis {
    /// Returns `true` only for genuine interactive stdin prompts (excluding lock waits and
    /// generic zero-output silence).
    pub fn is_interactive_prompt(&self) -> bool {
        !matches!(self.kind, "lock_wait" | "silent_no_output")
    }
}

fn prompt_rule(text: &str) -> Option<&'static PromptRule> {
    if text.is_empty() {
        return None;
    }
    let tail = text.trim_end();
    let line = match tail.rfind(['\n', '\r']) {
        Some(idx) => &tail[idx + 1..],
        None => tail,
    };
    PROMPT_RULES.iter().find(|rule| rule.pattern.is_match(line))
}

/// Probe silence duration, interactive prompts, lock waits, and prolonged zero-output hangs.
pub fn probe_silence_with_elapsed(
    stdout: &OutputChannel,
    stderr: Option<&OutputChannel>,
    merged: bool,
    elapsed_ms: Option<u64>,
) -> (Option<u64>, Option<SilenceDiagnosis>) {
    probe_silence_at(
        stdout,
        stderr,
        merged,
        Instant::now(),
        PROMPT_SILENCE_MS,
        elapsed_ms,
    )
}

fn probe_silence_at(
    stdout: &OutputChannel,
    stderr: Option<&OutputChannel>,
    merged: bool,
    now: Instant,
    threshold_ms: u64,
    elapsed_ms: Option<u64>,
) -> (Option<u64>, Option<SilenceDiagnosis>) {
    let pair = [Some(stdout), stderr.filter(|_| !merged)];
    let channels = || pair.into_iter().flatten();
    let raw_age_ms = channels()
        .filter_map(OutputChannel::last_output_at)
        .max()
        .map(|latest| now.saturating_duration_since(latest).as_millis() as u64);

    if channels().all(OutputChannel::is_finished) {
        return (raw_age_ms, None);
    }

    if raw_age_ms.is_none() {
        if let Some(elapsed) = elapsed_ms.filter(|&ms| ms >= threshold_ms) {
            return (
                Some(elapsed),
                Some(SilenceDiagnosis {
                    kind: "silent_no_output",
                    last_output_age_ms: elapsed,
                    hint: format!(
                        "No output has been produced after {:.1}s; the process may be waiting for stdin, buffering stdout, or blocked on I/O.",
                        elapsed as f64 / 1000.0
                    ),
                }),
            );
        }
        return (None, None);
    }

    let diag = (|| {
        let age = raw_age_ms.filter(|&ms| ms >= threshold_ms)?;
        // Pick the channel that received the newest non-empty chunk by global arrival sequence.
        let latest = channels()
            .filter(|c| c.last_output_at().is_some())
            .max_by_key(|c| c.last_sequence())?;
        let tail_visible = read_retained_tail_text(latest, PROMPT_TAIL_BYTES, true)?;
        let rule = prompt_rule(&tail_visible)?;
        let hint = match rule.custom_hint {
            Some(h) => h.to_string(),
            None => format!(
                "The last output line resembles {}. The process is still running. Check subsequent output with log_read.",
                rule.label
            ),
        };
        Some(SilenceDiagnosis {
            kind: rule.kind,
            last_output_age_ms: age,
            hint,
        })
    })();

    (raw_age_ms, diag)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::encoding::StreamEncoding;
    use std::time::Duration;

    fn prompt_kind(text: &str) -> Option<&'static str> {
        prompt_rule(text).map(|r| r.kind)
    }

    #[test]
    fn matches_all_expected_interactive_prompt_patterns() {
        assert_eq!(prompt_kind("Proceed? [y/N] "), Some("confirm"));
        assert_eq!(prompt_kind("Continue [Y,N]?"), Some("confirm"));
        assert_eq!(
            prompt_kind("Press any key to continue . . . "),
            Some("press_key")
        );
        assert_eq!(prompt_kind("请按任意键继续..."), Some("press_key"));
        assert_eq!(prompt_kind("[sudo] password for alice: "), Some("password"));
        assert_eq!(
            prompt_kind("Username for 'https://github.com': "),
            Some("username")
        );
        assert_eq!(prompt_kind("Enter destination folder: "), Some("input"));

        // Non-terminal prompt text in earlier lines must not trigger
        assert_eq!(prompt_kind("Proceed? [y/N]\nContinuing build...\n"), None);
        assert_eq!(prompt_kind("normal log output"), None);
    }

    #[test]
    fn matches_ssh_npm_powershell_chinese_lock_wait_and_zero_output_silence() {
        // Extended interactive prompt families
        assert_eq!(
            prompt_kind("Are you sure you want to continue connecting (yes/no/[fingerprint])? "),
            Some("confirm")
        );
        assert_eq!(prompt_kind("Ok to proceed? (y) "), Some("confirm"));
        assert_eq!(
            prompt_kind("[Y] Yes  [A] Yes to All  [N] No  [L] No to All  [S] Suspend"),
            Some("confirm")
        );
        assert_eq!(prompt_kind("是否继续? (y/n) "), Some("confirm"));
        assert_eq!(prompt_kind("Press Enter to continue..."), Some("press_key"));
        assert_eq!(prompt_kind("按回车键继续"), Some("press_key"));
        assert_eq!(prompt_kind("请输入密码："), Some("password"));
        assert_eq!(prompt_kind("Enter PIN: "), Some("password"));
        assert_eq!(prompt_kind("MFA code: "), Some("password"));
        assert_eq!(prompt_kind("请输入用户名："), Some("username"));

        // Lock-wait diagnostics (not classified as interactive stdin prompts)
        assert_eq!(
            prompt_kind("    Blocking waiting for file lock on build directory"),
            Some("lock_wait")
        );
        assert_eq!(
            prompt_kind("fatal: Unable to create '.git/index.lock': File exists."),
            Some("lock_wait")
        );
        assert_eq!(
            prompt_kind("Waiting for cache lock: Could not get lock /var/lib/dpkg/lock"),
            Some("lock_wait")
        );

        // Lock wait sets hint without falsely flagging `is_interactive_prompt()`
        let ch_lock = OutputChannel::new(StreamEncoding::Auto, true);
        ch_lock.push(b"Compiling app...\r    Blocking waiting for file lock on package cache");
        let after = Instant::now() + Duration::from_millis(PROMPT_SILENCE_MS + 100);
        let (_, lock_diag) = probe_silence_at(&ch_lock, None, true, after, PROMPT_SILENCE_MS, None);
        let lock_diag = lock_diag.expect("lock_wait must be diagnosed after threshold");
        assert_eq!(lock_diag.kind, "lock_wait");
        assert!(!lock_diag.is_interactive_prompt());
        assert!(lock_diag.hint.contains("file-locks"));

        // Zero-byte silent process triggers `silent_no_output` only once elapsed >= threshold
        let ch_empty = OutputChannel::new(StreamEncoding::Auto, true);
        let (age_early, early_diag) = probe_silence_at(
            &ch_empty,
            None,
            true,
            Instant::now(),
            PROMPT_SILENCE_MS,
            Some(PROMPT_SILENCE_MS - 100),
        );
        assert!(age_early.is_none());
        assert!(early_diag.is_none());

        let (age_silent, silent_diag) = probe_silence_at(
            &ch_empty,
            None,
            true,
            Instant::now(),
            PROMPT_SILENCE_MS,
            Some(PROMPT_SILENCE_MS + 500),
        );
        assert_eq!(age_silent, Some(PROMPT_SILENCE_MS + 500));
        let silent_diag = silent_diag.expect("prolonged zero-byte silence must diagnose");
        assert_eq!(silent_diag.kind, "silent_no_output");
        assert!(!silent_diag.is_interactive_prompt());
        assert!(silent_diag.hint.contains("No output has been produced"));

        // Finished zero-byte stream never reports silence diagnosis
        ch_empty.finish();
        assert!(
            probe_silence_at(
                &ch_empty,
                None,
                true,
                Instant::now(),
                PROMPT_SILENCE_MS,
                Some(PROMPT_SILENCE_MS + 5_000),
            )
            .1
            .is_none()
        );
    }

    #[test]
    fn selects_latest_channel_by_sequence_and_enforces_silence_threshold() {
        let stdout = OutputChannel::new(StreamEncoding::Auto, true);
        let stderr = OutputChannel::new(StreamEncoding::Auto, true);

        stdout.push(b"normal stdout line\n");
        stderr.push(b"\x1b[33mOverwrite file? [Y,N]?\x1b[0m");

        // Below 4s threshold -> reports silence age without diagnosis
        let too_early = Instant::now() + Duration::from_millis(PROMPT_SILENCE_MS - 100);
        let (age_early, diag_early) = probe_silence_at(
            &stdout,
            Some(&stderr),
            false,
            too_early,
            PROMPT_SILENCE_MS,
            None,
        );
        assert!(age_early.is_some());
        assert!(diag_early.is_none());

        // At/above 4s threshold -> detects confirm from stderr (newer sequence)
        let after_threshold = Instant::now() + Duration::from_millis(PROMPT_SILENCE_MS + 50);
        let (_, diag) = probe_silence_at(
            &stdout,
            Some(&stderr),
            false,
            after_threshold,
            PROMPT_SILENCE_MS,
            None,
        );
        let diag = diag.expect("should detect confirm prompt on stderr");
        assert_eq!(diag.kind, "confirm");
        assert!(diag.is_interactive_prompt());
        assert!(diag.last_output_age_ms >= PROMPT_SILENCE_MS);
        assert!(diag.hint.contains("log_read"));

        // Merged mode only inspects stdout
        assert!(
            probe_silence_at(
                &stdout,
                Some(&stderr),
                true,
                after_threshold,
                PROMPT_SILENCE_MS,
                None,
            )
            .1
            .is_none()
        );

        // Newer stdout output supersedes stderr prompt
        stdout.push(b"actually still working...\n");
        let later = Instant::now() + Duration::from_millis(PROMPT_SILENCE_MS + 50);
        assert!(
            probe_silence_at(
                &stdout,
                Some(&stderr),
                false,
                later,
                PROMPT_SILENCE_MS,
                None
            )
            .1
            .is_none()
        );

        // Finished channels never report silence diagnosis
        stderr.push(b"Password: ");
        stdout.finish();
        stderr.finish();
        let finished_now = Instant::now() + Duration::from_millis(PROMPT_SILENCE_MS + 500);
        assert!(
            probe_silence_at(
                &stdout,
                Some(&stderr),
                false,
                finished_now,
                PROMPT_SILENCE_MS,
                None,
            )
            .1
            .is_none()
        );
    }
}
