//! Optional read-only co-change evidence. Keep heuristic history separate from
//! the dependency- and package-based recommendations, including on failure.
use crate::workspace_io::{DualBudget, Report};
use agyrs_core::git::{build_hardened_git_args, exec_hardened_git_capture};
use agyrs_core::lang::is_test_path;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

const MAX_BYTES: usize = 512 * 1024;
const MAX_CANDIDATES: usize = 5;

#[derive(Default)]
struct History<'a> {
    commits: usize,
    discounted: usize,
    tests: BTreeMap<&'a str, (usize, usize)>,
}

fn parse<'a>(raw: &'a str, paths: &[String]) -> Option<History<'a>> {
    let mut result = History::default();
    if raw.is_empty() {
        return Some(result);
    }
    // The explicit empty field before each hash cannot occur inside a Git path.
    // Prefix the subject so even an empty subject occupies its own field.
    for record in raw.strip_prefix('\0')?.strip_suffix('\0')?.split("\0\0") {
        let mut fields = record.split('\0');
        let hash = fields.next()?;
        if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let title = fields.next()?.strip_prefix('s')?.to_ascii_lowercase();
        let mut files = 0;
        let mut renames = 0;
        let mut candidates = BTreeSet::new();
        while let Some(status) = fields.next() {
            let status = status.trim_start();
            if status.starts_with(['R', 'C']) {
                fields.next()?; // previous name
                renames += 1;
            }
            let path = fields.next()?;
            files += 1;
            if status != "D"
                && !path.chars().any(char::is_control)
                && is_test_path(Path::new(path))
                && !paths.iter().any(|seed| seed == path)
            {
                candidates.insert(path);
            }
        }
        let discounted = files > 24
            || renames > 3
            || [
                "format",
                "rustfmt",
                "prettier",
                "whitespace",
                "重命名",
                "格式化",
            ]
            .iter()
            .any(|word| title.contains(word));
        result.commits += 1;
        result.discounted += usize::from(discounted);
        for path in candidates {
            let (count, weight) = result.tests.entry(path).or_default();
            *count += 1;
            *weight += if discounted { 1 } else { 4 };
        }
    }
    Some(result)
}

pub(super) async fn append(
    mut report: Report,
    root: &Path,
    paths: &[String],
    revision: &str,
    deadline: Instant,
    budget: DualBudget,
) -> Report {
    let mut args = build_hardened_git_args(&[
        "--literal-pathspecs",
        "log",
        "--no-merges",
        "--max-count=12",
        "--no-ext-diff",
        "--no-textconv",
        "--no-show-signature",
        "--no-color",
        "--no-decorate",
        "--relative",
        "--full-diff",
        "--name-status",
        "-z",
        "--find-renames=80%",
        "--format=%x00%H%x00s%s",
        revision,
        "--",
    ]);
    // The inventory uses an empty prefix for the root. Git requires a nonempty pathspec.
    let mut seeds: Vec<_> = paths
        .iter()
        .map(|path| if path.is_empty() { "." } else { path.as_str() })
        .collect();
    seeds.sort();
    seeds.dedup();
    let mut section = String::from("\n## History");
    let timeout = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .min(4000) as u64;
    if seeds.iter().map(|path| path.len() + 3).sum::<usize>() > 20_000 || timeout == 0 {
        section.push_str(" [partial] path or time limit reached");
        report.coverage.scan_gap("history_limit");
    } else {
        args.extend(seeds.into_iter().map(str::to_owned));
        let (out, gap) = exec_hardened_git_capture(&args, root, timeout, MAX_BYTES).await;
        if out.exit_code == Some(0)
            && out.error.is_none()
            && !out.timed_out
            && gap.is_none()
            && out.stdout.len() <= MAX_BYTES
            && let Some(history) = parse(&out.stdout, paths)
        {
            section.push_str(&format!(
                " ({revision}; {} matching non-merge commits, {} downweighted)",
                history.commits, history.discounted
            ));
            let mut ranked: Vec<_> = history.tests.into_iter().collect();
            ranked.sort_by_key(|(_, (count, weight))| Reverse((*weight, *count)));
            let mut shown = 0;
            let canon_root = canonicalize_best_effort(root);
            for (path, (count, _)) in ranked {
                if Instant::now() >= deadline {
                    section.push_str("\n[partial] time limit reached");
                    report.coverage.scan_gap("history_limit");
                    break;
                }
                let file = root.join(path);
                if rel_posix_under(&canon_root, &canonicalize_best_effort(&file)).is_none()
                    || !file.is_file()
                {
                    continue;
                }
                if shown == MAX_CANDIDATES {
                    section.push_str("\n... further historical candidates omitted");
                    report.coverage.omit("history_limit");
                    break;
                }
                section.push_str(&format!(
                    "\n- [co-change] {path} ({count}/{} commits)",
                    history.commits
                ));
                shown += 1;
            }
            if shown == 0 && Instant::now() < deadline {
                section.push_str("\nNo co-changed test files found in this sample.");
            }
        } else {
            report.coverage.scan_gap("history_unavailable");
            section.push_str(" [partial] unavailable or incomplete Git log");
        }
    }
    // Optional history must not clip a command or the omission count already rendered.
    let history = Report::bounded(section, budget.sub(&report.text), report.coverage);
    report.text.push_str(&history.text);
    report.coverage = history.coverage;
    report
}
