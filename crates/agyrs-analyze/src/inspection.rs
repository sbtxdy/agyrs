pub use crate::affected_tests::tier_one_checks;
use crate::diff_impact::callers::{CallerMatchKind, CallerSource, CallerTarget, scan_callers};
use crate::diff_impact::git::{resolve_repo_root, workspace_changes};
pub use crate::identity::SiteKind;
pub use crate::refs::format::DiscoveredDef;
use crate::refs::{discover_definitions, parse_symbol_query};
use agyrs_core::AstAnalyzer;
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

pub fn definitions(
    root: &Path,
    symbol: &str,
    analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
) -> Result<(Vec<DiscoveredDef>, bool), String> {
    let query = parse_symbol_query(symbol)?;
    Ok(discover_definitions(
        root, None, &query, analyzer, engine, deadline, false,
    ))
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
    let result = scan_callers(
        root,
        &[target],
        limit,
        analyzer,
        CallerSource::Workspace(engine),
        deadline,
    );
    let mut truncated = result.truncated;
    let sites = result
        .reports
        .into_iter()
        .flat_map(|report| {
            truncated |= report.total_hits > report.hits.len();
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
