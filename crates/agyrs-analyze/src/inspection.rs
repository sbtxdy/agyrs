pub use crate::affected_tests::tier_one_checks;
use crate::diff_impact::callers::{
    CallerMatchKind, CallerSource, CallerTarget, scan_callers_with_filter,
};
pub use crate::diff_impact::callers_filter::{
    collect_rust_inline_test_ranges, is_non_prod_caller_path,
};
use crate::diff_impact::git::{resolve_repo_root, workspace_changes};
pub use crate::identity::SiteKind;
pub use crate::refs::format::DiscoveredDef;
use crate::refs::{DefDiscoverOpts, discover_definitions_with_cap, parse_symbol_query};
use agyrs_core::AstAnalyzer;
use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
use agyrs_core::workspace::WorkspaceEngine;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub async fn dirty_paths(cwd: &Path, deadline: Instant) -> Result<Vec<PathBuf>, String> {
    let cwd = canonicalize_best_effort(cwd);
    let repo = resolve_repo_root(&cwd, deadline).await?;
    let (files, incomplete) = workspace_changes(&repo, deadline).await;
    if let Some(detail) = incomplete {
        return Err(format!(
            "Error: incomplete dirty file list ({detail}); specify paths explicitly."
        ));
    }
    let mut paths: Vec<_> = files
        .into_iter()
        .map(|file| canonicalize_best_effort(&repo.join(file)))
        .filter(|path| rel_posix_under(&cwd, path).is_some() && path.is_file())
        .collect();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Languages without an import resolver only match their own language.
pub fn compatible_source(language: Option<FileLang>, candidate: &Path) -> bool {
    let (Some(language), Some(other)) = (language, detect_file_lang(candidate)) else {
        return false;
    };
    language == other
        || language
            .dep_family()
            .is_some_and(|family| other.dep_family() == Some(family))
}

pub fn definitions(
    root: &Path,
    symbol: &str,
    analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
) -> Result<(Vec<DiscoveredDef>, bool), String> {
    definitions_with_filter(root, symbol, analyzer, engine, deadline, None)
}

pub fn definitions_with_filter(
    root: &Path,
    symbol: &str,
    analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
    file_filter: Option<&(dyn Fn(&Path) -> bool + Sync)>,
) -> Result<(Vec<DiscoveredDef>, bool), String> {
    let query = parse_symbol_query(symbol)?;
    let missing = parking_lot::Mutex::default();
    let (defs, partial) = discover_definitions_with_cap(
        root,
        None,
        &query,
        analyzer,
        engine,
        deadline,
        DefDiscoverOpts {
            file_filter,
            missing_grammars: Some(&missing),
            ..Default::default()
        },
    );
    let missing = missing.into_inner();
    if !partial && defs.is_empty() && !missing.is_empty() {
        let notes = missing
            .into_iter()
            .map(agyrs_core::lang::grammar_unavailable)
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!(
            "[partial] No definition for '{symbol}' in scanned sources. {notes}"
        ));
    }
    Ok((defs, partial))
}

pub struct UsageLines {
    pub sites: Vec<(PathBuf, usize)>,
    pub truncated: bool,
}

pub fn usage_lines(
    root: &Path,
    symbol: &str,
    declaration: (&str, usize),
    analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
    limit: usize,
) -> Result<UsageLines, String> {
    let (hits, truncated) = classified_uses(
        root,
        symbol,
        (declaration.0, declaration.1, false),
        analyzer,
        engine,
        deadline,
        limit,
    )?;
    let sites = hits.into_iter().map(|hit| (hit.path, hit.line)).collect();
    Ok(UsageLines { sites, truncated })
}

pub struct UsageSite {
    pub path: PathBuf,
    pub line: usize,
    pub kind: SiteKind,
    pub snippet: String,
}

pub fn classified_uses(
    root: &Path,
    symbol: &str,
    declaration: (&str, usize, bool),
    analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
    limit: usize,
) -> Result<(Vec<UsageSite>, bool), String> {
    let query = parse_symbol_query(symbol)?;
    let (file, line, free) = declaration;
    let target = CallerTarget {
        display_name: symbol.to_string(),
        bare_name: query.bare,
        match_kind: if free {
            CallerMatchKind::Call { free }
        } else {
            CallerMatchKind::BareIdent
        },
        exported: true,
        source_paths: vec![file.to_owned()],
        def_exclusions: vec![(file.to_owned(), line, line)],
        qualified_owner: query.owner,
    };
    let language = detect_file_lang(Path::new(file));
    let result = scan_callers_with_filter(
        root,
        &[target],
        limit,
        analyzer,
        CallerSource::Workspace(engine),
        deadline,
        Some(&|rel| compatible_source(language, Path::new(rel))),
    );
    let mut truncated = result.truncated;
    let sites = result
        .reports
        .into_iter()
        .flat_map(|report| {
            let returned_uses = report.hits.iter().filter(|hit| hit.priority < 2).count();
            truncated |= report.total_use_hits > returned_uses;
            report.hits
        })
        .filter(|hit| hit.priority < 2)
        .map(|hit| UsageSite {
            path: root.join(hit.rel_path),
            line: hit.line,
            kind: hit.kind,
            snippet: hit.snippet,
        })
        .collect();
    Ok((sites, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compatible_sources_share_a_known_language_or_import_family() {
        for (source, candidate, expected) in [
            ("caller.mjs", "lib.tsx", true),
            ("caller.mjs", "lib.rs", false),
            ("caller.cpp", "lib.h", true),
            ("caller.ps1", "lib.psm1", true),
            ("caller.java", "Lib.java", true),
            ("caller.java", "lib.php", false),
            ("caller.unknown", "lib.rs", false),
        ] {
            let language = detect_file_lang(Path::new(source));
            assert_eq!(
                compatible_source(language, Path::new(candidate)),
                expected,
                "{source} -> {candidate}"
            );
        }
    }
}
