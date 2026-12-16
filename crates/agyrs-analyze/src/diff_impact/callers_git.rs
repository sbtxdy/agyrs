//! Enumerate caller candidates from the same Git tree or index used by the diff.

use super::callers::{CallerSource, CallerTarget, MAX_CALLER_FILE_BYTES, MAX_CALLER_SCAN_FILES};
use super::callers_filter::PowerShellTargets;
use super::git::{ContentSource, GIT_DIFF_TIMEOUT_MS, git_ok, remaining_timeout_ms, run_git};
use super::odb::batch_cat_file;
use agyrs_core::AstAnalyzer;
use agyrs_core::lang::{FileLang, detect_file_lang, is_code_file_for_callers};
use agyrs_core::paths::default_ignored_dir;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

const INVENTORY_BYTES: usize = 4 * 1024 * 1024;
const MAX_RETAINED_TEXT: usize = 32 * 1024 * 1024;

pub(super) async fn load_revision_callers(
    root: &Path,
    source: &ContentSource,
    targets: &[CallerTarget],
    analyzer: &dyn AstAnalyzer,
    missing_grammars: &mut BTreeSet<&'static str>,
    deadline: Instant,
) -> CallerSource<'static> {
    let args = match source {
        ContentSource::GitRef(rev) => vec!["ls-tree", "-r", "-z", "--full-tree", rev],
        ContentSource::GitIndex => vec!["ls-files", "--stage", "-z"],
        _ => unreachable!("caller inventory requires a Git revision or index"),
    };
    let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
    let (inventory, gap) = run_git(
        root,
        &args,
        remaining_timeout_ms(deadline, GIT_DIFF_TIMEOUT_MS),
        INVENTORY_BYTES,
    )
    .await;
    let mut partial =
        !git_ok(&inventory) || gap.is_some() || inventory.stdout.len() > INVENTORY_BYTES;
    let mut entries = Vec::new();
    let mut offset = 0;
    for row in inventory.stdout.split_inclusive('\0') {
        let start = offset;
        offset += row.len();
        if gap.is_some_and(|gap| (start..offset).contains(&gap)) {
            continue;
        }
        let Some(record) = row.strip_suffix('\0') else {
            partial = true;
            break;
        };
        let Some((header, rel)) = record.split_once('\t') else {
            continue;
        };
        let path = Path::new(rel);
        if !is_code_file_for_callers(path)
            || rel
                .split('/')
                .any(|name| name.starts_with('.') || default_ignored_dir(name))
        {
            continue;
        }
        let mut fields = header.split_ascii_whitespace();
        if !matches!(fields.next(), Some("100644" | "100755")) {
            continue;
        }
        if !analyzer.is_supported_path(path) {
            if let Some(name) = agyrs_core::lang::missing_grammar(analyzer, path) {
                missing_grammars.insert(name);
            }
            continue;
        }
        let oid = match (fields.next(), fields.next()) {
            (Some("blob"), Some(oid)) | (Some(oid), Some("0")) => oid,
            _ => {
                partial = true;
                continue;
            }
        };
        if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            partial = true;
            continue;
        }
        if entries.len() == MAX_CALLER_SCAN_FILES || Instant::now() >= deadline {
            partial = true;
            break;
        }
        entries.push((rel, oid));
    }
    let oids: Vec<_> = entries.iter().map(|&(_, oid)| oid).collect();
    let literals: Vec<_> = targets.iter().map(CallerTarget::trigger_literal).collect();
    let powershell = PowerShellTargets::new(targets);
    let mut remaining = MAX_RETAINED_TEXT;
    // Read at most one file body at a time from cat-file, retaining only possible matches.
    let texts = batch_cat_file(
        root,
        &oids,
        deadline,
        MAX_CALLER_FILE_BYTES as usize,
        |index, text| {
            let relevant =
                if detect_file_lang(Path::new(entries[index].0)) == Some(FileLang::PowerShell) {
                    powershell.may_match(text)
                } else {
                    literals.iter().any(|lit| text.contains(lit))
                };
            if !relevant {
                return false;
            }
            if let Some(left) = remaining.checked_sub(text.len()) {
                remaining = left;
                true
            } else {
                partial = true;
                false
            }
        },
    )
    .await;
    let mut files = Vec::new();
    for ((rel, _), text) in entries.into_iter().zip(texts) {
        match text {
            Some(Ok(Some(text))) => files.push((rel.to_owned(), text)),
            Some(Ok(None)) => {}
            Some(Err(reason)) if reason == "binary file" => {}
            _ => partial = true,
        }
    }
    CallerSource::Snapshot { files, partial }
}
