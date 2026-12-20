//! Compiled diagnostic regexes and ordered domain matchers for [`super::diagnose_failure_hint`].

use super::FailureHintContext;
use crate::exec::MAX_DIRECT_COMMAND_BYTES;
use crate::exec::command_classifier::parse_simple_command;
use crate::exec::runtimes::Runtime;
use crate::output::{StreamEncoding, decode_bytes, strip_ansi};
use crate::shared::limits::MAX_PORT;
use agyrs_core::limits::HostKind;
use regex::Regex;
use std::collections::BTreeSet;
use std::sync::LazyLock;

const STATUS_DLL_INIT_FAILED: i32 = -1_073_741_502; // 0xC0000142

static APPLY_PATCH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r": apply_patch: command not found\s*$").expect("valid apply_patch regex")
});

static MSYS_SHM_CONFLICT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)CreateFileMapping\s+S-[^\r\n]*Win32 error 5")
        .expect("valid MSYS shared-section regex")
});

static CRLF_DIAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$'[^'\n]*\\r[^'\n]*'|bad interpreter:[^\n]*\^M").expect("valid CRLF regex")
});

static STORE_PY_DIAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^(?:Python was not found[;,]\s*run without arguments|(?:未找到|找不到)\s*Python[，；;][^\r\n]*参数)[^\r\n]*(?:Microsoft Store|微软商店)",
    )
    .expect("valid store python regex")
});

static WINDOWSAPPS_PY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)WindowsApps[\\/]python(?:3)?\.exe\b").expect("valid WindowsApps python regex")
});

static WINSOCK_10013_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:EACCES|WSAEACCES)\b|(?i:\b(?:WinError|os error) 10013\b|an attempt was made to access a socket in a way forbidden by its access permissions|以一种访问权限不允许的方式做了一个访问套接字的尝试)",
    )
    .expect("valid 10013 regex")
});

static LISTENER_OP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\s:(])(?:listen|bind)(?:$|[\s:(])").expect("valid listener op regex")
});

static ACCESS_DENIED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\bEACCES\b|(?i:\b(?:WinError|os error) 5\b|Access is denied|Permission denied|拒绝访问|对路径的访问被拒绝)",
    )
    .expect("valid access denied regex")
});

static SSH_AUTH_DENIED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)Permission\s+denied\s*\([^)\r\n]*\bpublickey\b")
        .expect("valid ssh publickey auth denied regex")
});

static PATH_TOO_LONG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\bENAMETOOLONG\b|(?i:filename (?:or extension is )?too long|file name too long|文件名或扩展名太长)",
    )
    .expect("valid path too long regex")
});

static PORT_CONFLICT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:EADDRINUSE|WSAEADDRINUSE)\b|(?i:\b(?:WinError|os error) 10048\b|address already in use|通常每个套接字地址[(（][^)\r\n）]*[)）]只允许使用一次|only one usage of each socket address)",
    )
    .expect("valid port conflict regex")
});

static PORT_ENDPOINT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(\bport\s+|(?:\[[a-f\d.]*:[a-f\d:.]*\]|\blocalhost|\b\d{1,3}(?:\.\d{1,3}){3}|::|\*)\s*:)|:)(\d{1,5})\b",
    )
    .expect("valid port endpoint regex")
});

static TIMESTAMP_HMS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:[01]?\d|2[0-3]):[0-5]\d:[0-5]\d(?:[.,]\d+)?(?:Z|[+-](?:[01]\d|2[0-3]):[0-5]\d)?",
    )
    .expect("valid HH:MM:SS timestamp regex")
});

static BASH_SLEEP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:[^\s;&|$`()<>\r\n]*[/\\])?sleep(?:\.exe)?[ \t]+([0-9]+(?:\.[0-9]+)?|\.[0-9]+)([smhd])?$",
    )
    .expect("valid bash sleep regex")
});

static PWSH_SLEEP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^start-sleep(?:[ \t]+-(s|sec|seconds|m|ms|milliseconds))?[ \t]+([0-9]+(?:\.[0-9]+)?|\.[0-9]+)$",
    )
    .expect("valid pwsh sleep regex")
});

fn program_stem(program: &str) -> &str {
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    match base.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("exe") => stem,
        _ => base,
    }
}

fn program_base_in(programs: &[String], names: &[&str]) -> bool {
    programs.iter().any(|word| {
        let stem = program_stem(word);
        names.iter().any(|name| name.eq_ignore_ascii_case(stem))
    })
}

pub(super) fn is_search(program: &str, args: &[String]) -> bool {
    let stem = program_stem(program);
    let args = if stem.eq_ignore_ascii_case("rg") || stem.eq_ignore_ascii_case("grep") {
        args
    } else if stem.eq_ignore_ascii_case("git") && args.first().is_some_and(|cmd| cmd == "grep") {
        &args[1..]
    } else {
        return false;
    };
    // A silent status 1 can mean every file matched (-L), all lines matched
    // (-v), or no search ran (-m0). Only infer a miss for known positive
    // searches. Unknown options include abbreviated long flags in Git/grep.
    let ripgrep = stem.eq_ignore_ascii_case("rg");
    let mut words = args.iter();
    while let Some(arg) = words.next() {
        if arg == "--" {
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or_default();
            match name {
                "ignore-case" | "case-sensitive" | "smart-case" | "fixed-strings"
                | "line-number" | "no-line-number" | "with-filename" | "no-filename"
                | "word-regexp" | "line-regexp" | "quiet" | "silent" | "text"
                | "files-with-matches" | "hidden" | "no-ignore" | "no-heading" | "heading"
                | "no-index" | "color" | "no-color" | "pcre2" => {}
                "regexp" | "file" | "glob" | "iglob" | "type" | "type-not" | "after-context"
                | "before-context" | "context" => {
                    if !long.contains('=') && words.next().is_none() {
                        return false;
                    }
                }
                _ => return false,
            }
        } else if let Some(short) = arg.strip_prefix('-') {
            let mut flags = short.chars();
            while let Some(flag) = flags.next() {
                match flag {
                    'L' if ripgrep => {} // Follow symlinks, unlike grep -L.
                    'g' | 't' | 'T' if !ripgrep => return false,
                    'e' | 'f' | 'g' | 't' | 'T' | 'A' | 'B' | 'C' => {
                        if flags.as_str().is_empty() && words.next().is_none() {
                            return false;
                        }
                        break;
                    }
                    'a' | 'E' | 'F' | 'G' | 'h' | 'H' | 'i' | 'I' | 'l' | 'n' | 'N' | 'P' | 'q'
                    | 'r' | 'R' | 's' | 'S' | 'u' | 'w' | 'x' => {}
                    _ => return false,
                }
            }
        }
    }
    !args.is_empty()
}

pub(super) fn is_empty_search(ctx: &FailureHintContext<'_>, native_search: bool) -> bool {
    // A blank preview alone is insufficient if decoding, filtering or an
    // interrupted drain could have hidden diagnostics.
    if ctx.exit_code != 1
        || !ctx.stdout.is_empty()
        || !ctx.stderr.is_empty()
        || ctx.stdout_tail.is_some_and(|s| !s.is_empty())
        || ctx.stderr_tail.is_some_and(|s| !s.is_empty())
        || [ctx.stdout_channel, ctx.stderr_channel]
            .into_iter()
            .flatten()
            .any(|ch| ch.total_bytes() != 0 || !ch.reached_eof())
    {
        return false;
    }
    if ctx.runtime == Runtime::Native {
        return native_search;
    }
    ctx.command.len() <= MAX_DIRECT_COMMAND_BYTES
        && parse_simple_command(ctx.command, ctx.runtime)
            .is_some_and(|(program, args, _)| is_search(&program, &args))
}

fn carriage_return_hint(detail: &str) -> Option<String> {
    CRLF_DIAG_RE.is_match(detail).then(|| {
        "Bash found a carriage return in the script. Save the script with LF line endings and retry."
            .to_string()
    })
}

pub(super) fn match_apply_patch_hint(
    exit_code: i32,
    programs: &[String],
    detail: &str,
    host: HostKind,
) -> Option<String> {
    if exit_code == 127
        && programs.iter().any(|w| w == "apply_patch")
        && APPLY_PATCH_RE.is_match(detail)
    {
        let editor = match host {
            HostKind::Codex => "Codex's built-in apply_patch tool",
            HostKind::Antigravity => "Antigravity's built-in edit_file or write_file tool",
            HostKind::Generic => "the host's file editing tool",
        };
        return Some(format!(
            "Use {editor} directly, or use apply_edits with patch. For a unified diff, use git apply."
        ));
    }
    None
}

pub(super) fn match_windows_crash_hint(
    ctx: &FailureHintContext<'_>,
    detail: &str,
) -> Option<String> {
    if ctx.exit_code == STATUS_DLL_INIT_FAILED || MSYS_SHM_CONFLICT_RE.is_match(detail) {
        let doctor = crate::shared::DOCTOR_COMMAND;
        return Some(format!(
            "Windows DLL or MSYS shared-section initialization failed (0xC0000142 / Win32 error 5). Check for lingering external MSYS/Bash processes and run {doctor}. Prior side effects may exist; inspect state before retrying and do not switch shells to blindly replay."
        ));
    }
    None
}

pub(super) fn match_runtime_hint(
    ctx: &FailureHintContext<'_>,
    detail: &str,
    programs: &[String],
) -> Option<String> {
    if let Some(crlf) = carriage_return_hint(detail) {
        return Some(crlf);
    }

    // Microsoft Store WindowsApps Python placeholder alias
    if matches!(ctx.runtime, Runtime::Bash | Runtime::Pwsh)
        && program_base_in(programs, &["python", "python3"])
    {
        let output = if ctx.merge_stderr {
            detail.to_string()
        } else {
            format!("{detail}\n{}", strip_ansi(ctx.stdout))
        };
        let alias_exit = matches!(ctx.exit_code, 49 | 9009) && WINDOWSAPPS_PY_RE.is_match(&output);
        if STORE_PY_DIAG_RE.is_match(&output) || alias_exit {
            return Some(match ctx.known_python_dir {
                Some(dir) => format!(
                    "Python resolved to a WindowsApps alias. Use shell: \"python\" for Python source. An installed python.exe was found in {}.",
                    dir.display()
                ),
                None => "Python resolved to a WindowsApps alias. Use shell: \"python\" with an installed python.exe, or run py -3 if available.".to_string(),
            });
        }
    }

    None
}

pub(super) fn match_permission_path_hint(detail: &str) -> Option<String> {
    // Windows 10013 / WSAEACCES on a listener (MUST have `listen` or `bind` on the SAME line!)
    if detail
        .split(['\r', '\n'])
        .any(|line| LISTENER_OP_RE.is_match(line) && WINSOCK_10013_RE.is_match(line))
    {
        return Some("Windows refused the listener. For TCP, run agyrs port-listeners PORT --check-excluded --json with the listener port, or check excluded port ranges with netsh interface ipv4 show excludedportrange protocol=tcp (use ipv6 for IPv6), or choose another port.".to_string());
    }

    let access_detail = SSH_AUTH_DENIED_RE.replace_all(detail, "");
    if ACCESS_DENIED_RE.is_match(&access_detail) {
        return Some(
            "Windows refused access to that path. Check file/directory permissions, whether antivirus blocked execution, or if the directory carries a Low Mandatory Level integrity label (inspect with icacls)."
                .to_string(),
        );
    }

    if PATH_TOO_LONG_RE.is_match(detail) {
        return Some("Retry with a shorter working directory or file path.".to_string());
    }

    None
}

fn hms_timestamp_ranges(line: &str) -> Vec<(usize, usize)> {
    TIMESTAMP_HMS_RE
        .find_iter(line)
        .filter(|m| {
            let before = line[..m.start()].bytes().next_back();
            let after = line[m.end()..].bytes().next();
            let before_ok = before.is_none_or(|b| !b.is_ascii_hexdigit() && b != b':');
            let after_ok = after.is_none_or(|b| {
                (!b.is_ascii_hexdigit() && b != b':')
                    || (b == b':'
                        && line[m.end() + 1..]
                            .bytes()
                            .next()
                            .is_none_or(|n| !n.is_ascii_hexdigit() && n != b':'))
            });
            before_ok && after_ok
        })
        .map(|m| (m.start(), m.end()))
        .collect()
}

pub(super) fn match_port_conflict_hint(detail: &str) -> Option<String> {
    let mut ports: BTreeSet<u16> = BTreeSet::new();
    let mut conflict = false;
    for line in detail.split(['\r', '\n']) {
        if !PORT_CONFLICT_RE.is_match(line) {
            continue;
        }
        conflict = true;
        let ts_ranges = hms_timestamp_ranges(line);
        for caps in PORT_ENDPOINT_RE.captures_iter(line) {
            let (Some(full), Some(port_match)) = (caps.get(0), caps.get(2)) else {
                continue;
            };
            if ts_ranges
                .iter()
                .any(|&(start, end)| port_match.start() >= start && port_match.end() <= end)
            {
                continue;
            }
            if line[port_match.end()..]
                .strip_prefix(':')
                .and_then(|rest| rest.as_bytes().first())
                .is_some_and(u8::is_ascii_digit)
            {
                continue;
            }
            let before = line[..full.start()].bytes().next_back();
            match caps.get(1) {
                None => {
                    if !before.is_none_or(|b| {
                        matches!(
                            b,
                            b' ' | b'\t'
                                | b'"'
                                | b'\''
                                | b'`'
                                | b'('
                                | b'['
                                | b'{'
                                | b'='
                                | b','
                                | b';'
                        )
                    }) {
                        continue;
                    }
                }
                Some(prefix)
                    if prefix.as_str().starts_with("::") || prefix.as_str().starts_with('*') =>
                {
                    if !before.is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_' && b != b':')
                    {
                        continue;
                    }
                }
                Some(_) => {}
            }
            if let Ok(port) = port_match.as_str().parse::<u32>()
                && (1..=u32::from(MAX_PORT)).contains(&port)
            {
                ports.insert(port as u16);
            }
        }
    }
    if !conflict {
        return None;
    }

    let single_port = if ports.len() == 1 {
        ports.iter().next().copied()
    } else {
        None
    };
    let port_suffix = single_port.map_or_else(String::new, |p| format!(" (port {p})"));
    let lookup_port = single_port.map_or_else(|| "PORT".to_string(), |p| p.to_string());
    let lookup = format!("run agyrs port-listeners {lookup_port} --json");
    Some(format!(
        "The address is already in use{port_suffix}. For TCP, {lookup} to inspect the listener."
    ))
}

pub(super) fn match_encoding_hint(ctx: &FailureHintContext<'_>, detail: &str) -> Option<String> {
    let stdout_only = !ctx.merge_stderr
        && ctx.stderr_channel.is_some_and(|ch| ch.total_bytes() == 0)
        && detail.is_empty();
    let enc_channel = if stdout_only || ctx.merge_stderr {
        ctx.stdout_channel
    } else {
        ctx.stderr_channel
    };
    let channel = enc_channel?;
    if channel.encoding() != StreamEncoding::Auto
        || channel.head_bytes() as u64 != channel.total_bytes()
        || channel.total_bytes() == 0
    {
        return None;
    }
    if !stdout_only && !detail.contains('\u{FFFD}') {
        return None;
    }
    let raw = channel.memory_head();
    if std::str::from_utf8(&raw).is_ok() {
        return None;
    }
    if stdout_only {
        let decoded = strip_ansi(&decode_bytes(&raw, StreamEncoding::Auto, true));
        if !decoded.contains('\u{FFFD}') {
            return None;
        }
    }
    Some("Check the program’s output encoding. For known GBK or GB18030 diagnostics, set options.encoding to \"gb18030\".".to_string())
}

/// Returns `true` only for a standalone `sleep >= 20s` or `Start-Sleep >= 20s` command.
pub fn is_long_standalone_sleep(command: &str, runtime: Runtime) -> bool {
    let trimmed = command.trim();
    match runtime {
        Runtime::Bash => BASH_SLEEP_RE.captures(trimmed).is_some_and(|c| {
            let mult = match c
                .get(2)
                .map(|m| m.as_str().as_bytes()[0].to_ascii_lowercase())
            {
                Some(b'm') => 60.0,
                Some(b'h') => 3_600.0,
                Some(b'd') => 86_400.0,
                _ => 1.0,
            };
            c[1].parse::<f64>()
                .ok()
                .is_some_and(|v| v.is_finite() && v * mult >= 20.0)
        }),
        Runtime::Pwsh => PWSH_SLEEP_RE.captures(trimmed).is_some_and(|c| {
            let factor = if c.get(1).is_some_and(|m| m.as_str().starts_with(['m', 'M'])) {
                0.001
            } else {
                1.0
            };
            c[2].parse::<f64>()
                .ok()
                .is_some_and(|v| v.is_finite() && v * factor >= 20.0)
        }),
        Runtime::Python | Runtime::Native => false,
    }
}
