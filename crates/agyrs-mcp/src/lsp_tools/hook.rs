use super::{LspStatusArgs, display_rel_path, format_lsp_diag, read_text_for_lsp};
use agyrs_core::ToolOutput;
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, short_str_hash};
use agyrs_core::rev::content_rev;
use agyrs_lsp::{LspDiagnosticSeverity, LspManager};
use std::path::Path;
use std::time::Duration;

pub(super) async fn diagnostics(
    manager: &LspManager,
    cwd: &Path,
    target: Option<&Path>,
    args: &LspStatusArgs,
    sessions: Option<&agyrs_edits::WorkspaceSessions>,
) -> Result<ToolOutput, ToolOutput> {
    let root = canonicalize_best_effort(cwd);
    let session = match sessions {
        Some(bindings) => bindings.resolve(&root, None).map_err(ToolOutput::err)?,
        None => agyrs_edits::resolve_session_id(&root, None),
    };
    let Some(target) = target
        .map(canonicalize_best_effort)
        .filter(|path| rel_posix_under(&root, path).is_some())
    else {
        return Err(ToolOutput::err("Hook target must be inside the workspace"));
    };
    if session == "default" || args.hook_session != Some(short_str_hash(&session)) {
        return Err(ToolOutput::err("Hook session unavailable"));
    }
    let check_revision = || {
        let current = read_text_for_lsp(&target).map_err(ToolOutput::err)?;
        if args.hook_rev != Some(content_rev(&normalize_crlf_cow(&current))) {
            return Err(ToolOutput::err("Stale hook diagnostic revision"));
        }
        Ok(())
    };
    check_revision()?;
    let rev = args
        .hook_rev
        .as_deref()
        .ok_or_else(|| ToolOutput::err("Missing hook revision"))?;
    let Some(diagnostics) = manager
        .diagnostics_for_revision_if_warm(
            &target,
            &root,
            rev,
            args.hook_before_rev.as_deref(),
            Duration::from_millis(400),
        )
        .await
    else {
        return Err(ToolOutput::err("No warm diagnostics available"));
    };
    check_revision()?;
    let Some(first) = diagnostics.iter().find(|diag| {
        matches!(
            diag.severity,
            LspDiagnosticSeverity::Error | LspDiagnosticSeverity::Warning
        )
    }) else {
        return Ok(ToolOutput::ok(""));
    };
    let location = display_rel_path(&root, &target);
    Ok(ToolOutput::ok(format!(
        "[warm LSP] [rev:{rev}] {}",
        format_lsp_diag(&location, first)
    )))
}
