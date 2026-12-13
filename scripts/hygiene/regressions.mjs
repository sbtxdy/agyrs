import fs from "node:fs";
import path from "node:path";
import {
  ROOT,
  addError,
  addIssues,
  getRsFile,
  getSrcRsFiles,
  walkFiles,
} from "./source.mjs";

const REQUIRED_REGRESSION_TESTS = [
  // Frozen historical baseline (#1-#97): do not append new regression test names here;
  // new behavior regressions are enforced by `cargo nextest`, `proptest`, and black-box E2E.
  { id: "#1", name: "wait_for_streams_drain_captures_late_pipe_bytes_without_lost_wakeup" },
  { id: "#2", name: "transient_locked_unreadable_file_self_heals_under_active_watcher_and_caps_permanent_failures" },
  { id: "#3", name: "local_apply_with_dir_policy_notifies_resident_ipc_cache" },
  { id: "#4", name: "batch_cat_file_kills_stalled_child_without_stdin_pipe_deadlock" },
  { id: "#6", name: "supervisor_recovers_from_active_worker_broken_pipe_without_exiting" },
  { id: "#7a", name: "checkpoint_rollback_respects_outside_cwd_opt_in_while_preserving_readonly_guards" },
  { id: "#7b", name: "aliased_workspace_accepts_canonical_paths_verify_cwd_and_checkpoint_paths" },
  { id: "#7c", name: "reload_cli_warns_when_hot_reload_resets_checkpoints" },
  { id: "#8", name: "job_list_sees_retained_job_immediately_after_exit_notification" },
  { id: "#9", name: "hook_post_tool_handles_multi_root_oversized_payload_and_junction_subdir" },
  { id: "#10a", name: "shared_walk_key_skips_caching_when_exclude_filters_present" },
  { id: "#10b", name: "case_only_rename_restores_permissions_and_symlink_on_rollback" },
  { id: "#11", name: "wait_for_streams_drain_captures_delayed_reader_when_job_tree_empty_or_reader_unstarted" },
  { id: "#13", name: "ipc_forwards_client_workspace_roots_for_sibling_apply_and_checkpoint" },
  { id: "#14", name: "hot_reload_env_explicit_disable_overrides_flag_without_affecting_worker" },
  { id: "#15", name: "quota_eviction_advances_floor_baseline_expiry_hint_and_rollback" },
  { id: "#16", name: "demotes_dependency_frames_and_falls_back_when_all_frames_are_in_deps" },
  { id: "#17", name: "names_view_passes_through_scope_containers_and_excludes_impl_from_private_count" },
  { id: "#18", name: "checkpoint_cross_path_rename_rollback_protects_external_before_path" },
  { id: "#19", name: "indexed_search_discloses_walk_blind_spots_like_cold_scan" },
  { id: "#20", name: "glob_incomplete_scan_banner_survives_budget_truncation" },
  { id: "#21", name: "indexed_utf8_search_skips_bomless_utf16_like_cold_scan" },
  { id: "#22", name: "ipc_client_disconnect_cancels_in_flight_tool_call" },
  { id: "#23", name: "log_read_tail_lines_and_filter_regex_render_terminal_cursor_edits" },
  { id: "#24", name: "drain_status_counts_active_ipc_and_inline_verify_calls" },
  { id: "#25", name: "ipc_server_handle_tracks_in_flight_calls_across_request_lifecycle" },
  { id: "#27", name: "port_wait_waits_for_job_finalization_on_fast_crash" },
  { id: "#28", name: "exec_batch_fits_multiple_handoffs_within_compact_screen_budget" },
  { id: "#29", name: "compacts_rust_173_non_assertion_panic_keeping_payload_line" },
  { id: "#30", name: "git_query_honors_explicit_max_results_and_validates_max_line_chars" },
  { id: "#31", name: "log_read_redecodes_retained_utf16le_and_gb18030_across_paging_tail_filter_and_verify_compact" },
  { id: "#32", name: "job_wait_incremental_cursors_and_ready_timeout_diagnostic_tail" },
  { id: "#33", name: "detect_retries_transiently_slow_local_dir_within_remaining_budget" },
  { id: "#34", name: "worker_mode_stdin_eof_drains_in_flight_ipc_inline_verify_before_closing_shell" },
  { id: "#36", name: "text_wait_stops_spinning_on_spill_cap_saturation_and_preserves_port_abort_wait" },
  { id: "#37", name: "exec_filter_regex_keeps_earliest_matches_when_exceeding_preview_budget" },
  { id: "#38", name: "historical_and_staged_callers_follow_the_diff_endpoint" },
  { id: "#39", name: "js_test_titles_are_changed_symbols_without_callers" },
  { id: "#40", name: "finds_js_directory_tests_and_cargo_contracts_without_project_specific_names" },
  { id: "#41", name: "snapshot_honors_workspace_ignore_files_in_precedence_order" },
  { id: "#42", name: "stale_patch_requires_unique_context_across_section_moves" },
  { id: "#43", name: "thin_binary_recommendation_runs_package_tests_and_explains_zero_cases" },
  { id: "#44", name: "create_honors_explicit_utf8_bom_and_overwrite_preserves_disk_bom" },
  { id: "#45", name: "publish_exclusive_new_file_fallback_does_not_delete_existing_target" },
  { id: "#46", name: "branch_and_tag_block_abbreviations_and_list_combinations_while_allowing_readonly" },
  { id: "#47", name: "bash_mode_skips_com_and_resolves_sibling_or_later_exe" },
  { id: "#48", name: "pwsh_rejects_hyphenless_builtins_aliases_and_get_verb_cmdlets_even_with_matching_exe" },
  { id: "#49", name: "real_git_bash_dag_spill_file_persists_through_downstream_handoff_and_cleans_up_on_exit" },
  { id: "#50", name: "drain_status_caches_roots_and_replays_restore_roots_on_reload_and_crash" },
  { id: "#51", name: "cold_scan_seeds_handle_fingerprint_before_concurrent_disk_write_and_never_poisons_new_fp" },
  { id: "#52", name: "invalidates_30s_cache_immediately_when_earlier_path_dir_mtime_changes" },
  { id: "#53", name: "compact_batch_with_deferred_logs_preserves_medium_success_head_and_tail_previews" },
  { id: "#54", name: "utf16le_tail_ring_odd_base_and_odd_min_offset_decode_without_mojibake" },
  { id: "#55", name: "single_tx_replace_file_with_different_case_dir_rolls_back_cleanly" },
  { id: "#56", name: "dep_graph_invalidates_cached_resolver_and_rendered_cache_when_extended_non_tsconfig_changes" },
  { id: "#57", name: "local_apply_fallback_without_dir_policy_notifies_cache" },
  { id: "#58", name: "partial_commit_rollback_failure_invalidates_workspace_ast_cache" },
  { id: "#59", name: "list_untracked_files_strips_truncation_markers_and_reports_timeout_or_failure" },
  { id: "#60", name: "windows_hot_index_aligns_mismatched_sub_prefix_casing_and_keeps_search_scopes_consistent" },
  { id: "#61", name: "edit_scope_accepts_ts_js_decorated_declarations_and_rejects_shared_lines" },
  { id: "#62", name: "ipc_server_drain_then_shutdown_waits_cancel_grace_for_rollback" },
  { id: "#63", name: "checkpoint_lock_wait_does_not_block_has_active_checkpoints" },
  { id: "#64", name: "best_effort_strict_syntax_drops_descendant_create_of_failed_rename" },
  { id: "#65", name: "trailing_ws_fallback_rejects_mid_line_identifier_prefix_match" },
  { id: "#66", name: "direct_spawn_excludes_cmd_exe_and_flags_msys_at_and_plus_pathconv" },
  { id: "#67", name: "redacts_mixed_case_powershell_env_assignments" },
  { id: "#68", name: "quick_outline_binds_ast_cache_entry_to_handle_fingerprint_without_toctou_poisoning" },
  { id: "#69", name: "edit_scope_supports_ts_ambient_go_const_var_python_assignment_and_ruby_singleton" },
  { id: "#70", name: "lowercase_windows_drive_write_through_updates_incrementally_without_full_rescan" },
  { id: "#71", name: "dep_graph_reloads_when_initially_missing_extended_non_tsconfig_is_created" },
  { id: "#72", name: "closed_during_handoff_waits_for_job_settlement_and_discards_without_ghost_records" },
  { id: "#73", name: "cas_phase2_catches_concurrent_create_symlink_change_vacate_propagation_and_rename_boundary" },
  { id: "#74", name: "pack_out_resolves_relative_to_cwd_and_notifies_resident_ipc_cache" },
  { id: "#75", name: "pack_diff_with_directory_scope_only_packs_changed_files" },
  { id: "#76", name: "refs_propagates_definition_truncation_and_pushes_disk_scope_filter" },
  { id: "#77", name: "strip_cwd_prefix_handles_non_ascii_sibling_paths_without_panic" },
  { id: "#78", name: "warning_locations_do_not_hijack_error_anchor_or_drop_real_errors" },
  { id: "#79", name: "apply_edits_cancels_while_waiting_for_file_lock_without_mutating_disk" },
  { id: "#80", name: "hook_post_tool_invalidates_subrepo_session_from_parent_workspace_cwd" },
  { id: "#81", name: "inline_verify_sets_no_ipc_preventing_nested_apply_verify_deadlock" },
  { id: "#82", name: "supervisor_keeps_cancelled_mutating_tool_in_flight_until_worker_reply_or_crash" },
  { id: "#83", name: "utf16le_min_offset_mid_surrogate_skips_orphaned_low_surrogate_without_replacement" },
  { id: "#84", name: "root_tsconfig_base_url_dot_resolves_bare_imports_without_paths" },
  { id: "#85", name: "qualified_caller_filter_keeps_uppercase_const_and_rust_value_receivers" },
  { id: "#86", name: "barrel_expansion_binds_ast_cache_to_handle_fingerprint" },
  { id: "#87", name: "dropped_inline_verify_rollback_still_notifies_workspace_engine_cache" },
  { id: "#88", name: "inline_verify_and_pwsh_which_demote_windowsapps_like_exec" },
  { id: "#89", name: "refs_disk_walk_with_paths_includes_discovered_barrels_in_resolver" },
  { id: "#90", name: "quick_outline_warm_index_falls_back_when_workspace_has_unreadable_entries" },
  { id: "#91", name: "rollback_case_rename_with_edits_atomic_backup_restore_and_recovery_preservation" },
  { id: "#92", name: "rust_pub_mod_only_barrel_promotes_importers_with_real_ts_analyzer" },
  { id: "#93", name: "rust_private_mod_suppresses_inner_exports_while_keeping_macro_export" },
  { id: "#94", name: "pack_tight_budget_caps_tree_and_never_starves_files" },
  { id: "#95", name: "snapshot_full_starts_with_stable_prefix_when_capped" },
  { id: "#96", name: "inline_verify_job_handoff_preserves_warnings_sig_impact_and_diff" },
  { id: "#97", name: "countless_patch_skips_separator_trailing_blanks_and_accepts_context_header" },
];

export function checkRequiredRegressionTests() {
  const remaining = new Set(REQUIRED_REGRESSION_TESTS.map((a) => a.name));
  const rsFiles = walkFiles(path.join(ROOT, "crates"), (_, name) => name.endsWith(".rs"));
  for (const rsFile of rsFiles) {
    if (remaining.size === 0) break;
    const cached = getRsFile(rsFile);
    if (![...remaining].some((name) => cached.raw.includes(name))) continue;
    // Match a function together with its contiguous outer attributes.
    const annotatedFunctions = /((?:#\s*\[[^\[\]]*\]\s*)+)(?:pub(?:\s*\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)\s*\(/g;
    for (const [, attributes, name] of cached.stripped.matchAll(annotatedFunctions)) {
      const registered = /#\s*\[\s*(?:tokio\s*::\s*)?test\s*(?:\([^)]*\)\s*)?\]/.test(attributes);
      const ignored = /#\s*\[\s*ignore\s*(?:=\s*)?\]/.test(attributes);
      if (registered && !ignored) remaining.delete(name);
    }
  }

  for (const { id, name } of REQUIRED_REGRESSION_TESTS) {
    if (remaining.has(name)) {
      addError(
        "REGRESSION_TEST_ANCHOR_MISSING",
        `Required regression test anchor ${id} (\`fn ${name}\`) has no active #[test] or #[tokio::test] annotation under crates/`,
        `Restore \`fn ${name}\` with its test attribute in crates/ or update REQUIRED_REGRESSION_TESTS in scripts/hygiene/regressions.mjs.`
      );
    }
  }
}

// ---------------------------------------------------------------------------
// 2b. Executable Non-Goal invariants (replacing prose rules with static guards)
// ---------------------------------------------------------------------------
export function checkEnforcedNonGoals() {
  // 1. agyrs-core must stay free of MCP tool schema / registry definitions.
  const coreSchemaRe = /\b(?:ToolSpec|TOOL_SPECS|ToolAnnotations)\b|"inputSchema"|"anthropic\/alwaysLoad"/;
  for (const f of getSrcRsFiles(path.join(ROOT, "crates", "agyrs-core", "src"))) {
    if (f.testOnly) continue;
    for (const { lineNo, rawLine } of getRsFile(f.abs).prodEntries) {
      const trimmed = rawLine.trim();
      if (trimmed.startsWith("//")) continue;
      if (coreSchemaRe.test(rawLine)) {
        addError(
          "CORE_NO_TOOL_SCHEMAS",
          `${f.rel}:${lineNo}: ${trimmed}`,
          "Keep MCP tool schemas, ToolSpec, and ToolAnnotations out of L0 agyrs-core (define them in agyrs-mcp or agyrs-shell)."
        );
      }
    }
  }

  // 2. One-shot CLI modules under crates/agyrs-mcp/src/cli must keep workspace_engine = None.
  for (const f of getSrcRsFiles(path.join(ROOT, "crates", "agyrs-mcp", "src"))) {
    if (f.testOnly || f.relInSrc[0] !== "cli") continue;
    for (const { lineNo, rawLine, codeLine } of getRsFile(f.abs).prodEntries) {
      if (/\bWorkspaceEngine::global\b|\bworkspace_engine\s*:\s*Some\s*\(/.test(codeLine)) {
        addError(
          "CLI_NO_WORKSPACE_ENGINE",
          `${f.rel}:${lineNo}: ${rawLine.trim()}`,
          "Keep one-shot CLI calls on workspace_engine = None; reuse warm RAM indexes only via explicit `agyrs mcp --ipc`."
        );
      }
    }
  }

  // 3. Production code across crates/ must never write/reference `.agyrs` hidden repo caches,
  //    must never store `gix_odb::Store` in a struct/enum/static, and must bind
  //    `ServerJob::attach_current_process` into a static OnceLock.
  const allCratesDir = path.join(ROOT, "crates");
  for (const crateEnt of fs.readdirSync(allCratesDir, { withFileTypes: true })) {
    if (!crateEnt.isDirectory()) continue;
    const crateName = crateEnt.name;
    const srcDir = path.join(allCratesDir, crateName, "src");
    if (!fs.existsSync(srcDir)) continue;

    for (const f of getSrcRsFiles(srcDir)) {
      if (f.testOnly) continue;
      const { rel, prodEntries, prodCodeJoined } = getRsFile(f.abs);

      for (const { lineNo, rawLine } of prodEntries) {
        const trimmed = rawLine.trim();
        if (trimmed.startsWith("//")) continue;
        if (/["'](?:[^"'\n]*[\\/])?\.agyrs(?:[\\/][^"'\n]*)?["']/.test(rawLine)) {
          addError(
            "NO_DOT_AGYRS_IN_PROD",
            `${rel}:${lineNo}: ${trimmed}`,
            "Keep persistent indexes, checkpoints, spill files, and hook state in external PLUGIN_DATA private storage; never write `.agyrs` files into user repos."
          );
        }
      }

      if (prodCodeJoined.includes("gix_odb::Store")) {
        for (const sm of prodCodeJoined.matchAll(
          /\b(?:struct|enum)\s+([A-Za-z0-9_]+)[^{;]*\{([\s\S]*?)\n\}/g
        )) {
          if (/\bgix_odb::Store\b/.test(sm[2])) {
            addError(
              "NO_PERSISTENT_ODB_STORE",
              `${rel}: type ${sm[1]} stores gix_odb::Store`,
              "Construct gix_odb::Store ephemerally per request so packfile mmaps are never held across calls."
            );
          }
        }
        for (const { lineNo, rawLine, codeLine } of prodEntries) {
          if (/\bstatic\b/.test(codeLine) && /\bgix_odb::Store\b/.test(codeLine)) {
            addError(
              "NO_PERSISTENT_ODB_STORE",
              `${rel}:${lineNo}: ${rawLine.trim()}`,
              "Never hold gix_odb::Store in a static; open and drop it within a single request."
            );
          }
        }
      }

      if (crateName !== "agyrs-win32" && /\bServerJob::attach_current_process\b/.test(prodCodeJoined)) {
        const hasStaticOnceLock =
          /\bstatic\s+[A-Z0-9_]+\s*:\s*(?:std::sync::)?OnceLock\s*<[^>]*ServerJob[^>]*>/.test(
            prodCodeJoined
          );
        if (!hasStaticOnceLock) {
          addError(
            "SERVER_JOB_GLOBAL_ONCELOCK",
            `${rel}: calls ServerJob::attach_current_process without a static OnceLock<...ServerJob...>`,
            "Bind process-wide ServerJob into a static OnceLock (e.g. OUTER_SERVER_JOB / SUPERVISOR_SERVER_JOB) so it is never dropped early."
          );
        }
      }
    }
  }

  // 4. MCP stdio server modules must never call print! / println! in production code.
  const mcpServerFiles = [
    ...getSrcRsFiles(path.join(ROOT, "crates", "agyrs-shell", "src"))
      .filter((f) => !f.testOnly && f.relInSrc[0] === "mcp")
      .map((f) => f.abs),
    path.join(ROOT, "crates", "agyrs-mcp", "src", "protocol.rs"),
    path.join(ROOT, "crates", "agyrs-app", "src", "session.rs"),
  ];
  for (const rs of mcpServerFiles) {
    if (!fs.existsSync(rs)) continue;
    const { rel, prodEntries } = getRsFile(rs);
    for (const { lineNo, rawLine, codeLine } of prodEntries) {
      if (/\b(?:print|println)!\s*\(/.test(codeLine)) {
        addError(
          "NO_STDOUT_PRINT_IN_MCP_SERVER",
          `${rel}:${lineNo}: ${rawLine.trim()}`,
          "Never write logs to MCP stdout via print!/println!; use structured JSON-RPC framing or stderr."
        );
      }
    }
  }

  // 5. Binary entrypoints must intercept CONSOLE_BREAK_HELPER_ARG before initializing Tokio,
  //    and CLI exit paths must flush stdio and call std::process::exit.
  for (const rel of ["crates/agyrs-app/src/windows.rs"]) {
    const prodCode = getRsFile(path.join(ROOT, ...rel.split("/"))).prodCodeJoined;
    const breakIdx = prodCode.indexOf("CONSOLE_BREAK_HELPER_ARG");
    const runtimeMatch = prodCode.match(/\b(?:tokio::runtime::|build_cli_runtime\s*\(|build_mcp_runtime\s*\()/);
    const runtimeIdx = runtimeMatch ? runtimeMatch.index : -1;
    if (breakIdx === -1 || (runtimeIdx !== -1 && breakIdx > runtimeIdx)) {
      addError(
        "CONSOLE_BREAK_BEFORE_TOKIO",
        `${rel}: CONSOLE_BREAK_HELPER_ARG must be intercepted before Tokio runtime creation`,
        `Check CONSOLE_BREAK_HELPER_ARG at the top of ${rel} before starting any Tokio runtime.`
      );
    }
    if (!prodCode.includes("std::process::exit(")) {
      addError(
        "CLI_FLUSH_AND_EXIT",
        `${rel}: missing explicit std::process::exit(...)`,
        `Flush stdout/stderr and call std::process::exit(...) before exiting ${rel}.`
      );
    }
  }
  const mcpLibRel = "crates/agyrs-mcp/src/lib.rs";
  const mcpLibProd = getRsFile(path.join(ROOT, ...mcpLibRel.split("/"))).prodCodeJoined;
  if (!mcpLibProd.includes(".flush()") || !mcpLibProd.includes("std::process::exit(")) {
    addError(
      "CLI_FLUSH_AND_EXIT",
      `${mcpLibRel}: CLI/MCP exit helper must flush stdio and call std::process::exit(...)`,
      `Ensure ${mcpLibRel} flushes stdout/stderr and exits via std::process::exit(...).`
    );
  }

  // 6. All async audit writes must go through audit::spawn_audit_append (barrier-registered).
  const auditModRel = "crates/agyrs-shell/src/audit/mod.rs";
  const auditModProd = getRsFile(path.join(ROOT, ...auditModRel.split("/"))).prodCodeJoined;
  if (/\bappend_audit_to\b/.test(auditModProd)) {
    addError(
      "AUDIT_SPAWN_BARRIER_ONLY",
      `${auditModRel}: must not re-export raw append_audit_to`,
      "Export only spawn_audit_append from audit/mod.rs so every async audit write registers with the flush barrier synchronously."
    );
  }
  for (const f of getSrcRsFiles(path.join(ROOT, "crates", "agyrs-shell", "src"))) {
    if (f.testOnly || f.rel === "crates/agyrs-shell/src/audit/storage.rs") continue;
    for (const { lineNo, rawLine, codeLine } of getRsFile(f.abs).prodEntries) {
      if (/\bappend_audit_to\b/.test(codeLine)) {
        addError(
          "AUDIT_SPAWN_BARRIER_ONLY",
          `${f.rel}:${lineNo}: ${rawLine.trim()}`,
          "Call audit::spawn_audit_append instead of append_audit_to so flush_audit barrier registration stays synchronous."
        );
      }
    }
  }

  // 7. Production code must pass workspace-relative paths (not absolute/canonical/walk-abs paths)
  //    to `is_test_path` / `test_base`, preventing ancestor `tests/` directories from zeroing scans.
  for (const crateEnt of fs.readdirSync(allCratesDir, { withFileTypes: true })) {
    if (!crateEnt.isDirectory()) continue;
    const srcDir = path.join(allCratesDir, crateEnt.name, "src");
    if (!fs.existsSync(srcDir)) continue;
    for (const f of getSrcRsFiles(srcDir)) {
      if (f.testOnly) continue;
      addIssues(findAbsPathTestPathViolations(f.rel, getRsFile(f.abs).prodEntries));
    }
  }
}

function extractBalancedParens(text, openParenIdx) {
  if (text[openParenIdx] !== "(") return null;
  let depth = 0;
  for (let i = openParenIdx; i < text.length; i += 1) {
    const ch = text[i];
    if (ch === "(") depth += 1;
    else if (ch === ")") {
      depth -= 1;
      if (depth === 0) return { endIdx: i, inner: text.slice(openParenIdx + 1, i) };
    }
  }
  return null;
}

function stripSafeRelHelpers(expr) {
  let out = expr;
  const helperRe = /\b(?:rel_posix_under|relative_prefix)\s*\(/g;
  let m;
  while ((m = helperRe.exec(out)) !== null) {
    const openIdx = m.index + m[0].length - 1;
    const balanced = extractBalancedParens(out, openIdx);
    if (!balanced) break;
    out = out.slice(0, m.index) + "__REL__" + out.slice(balanced.endIdx + 1);
    helperRe.lastIndex = m.index + "__REL__".length;
  }
  return out;
}

export function findAbsPathTestPathViolations(rel, prodEntries) {
  const issues = [];
  const joined = prodEntries.map((e) => e.codeLine).join("\n");
  const lineAtOffset = (offset) => {
    const idx = joined.slice(0, offset).split("\n").length - 1;
    return prodEntries[idx]?.lineNo ?? 1;
  };

  // Balanced-paren scan across multiline `is_test_path(...)` / `test_base(...)` calls.
  const callRe = /\b(?:is_test_path|test_base)\s*\(/g;
  const absExprRe =
    /\babs_path\b|\bcanon(?:_[a-z0-9_]+)?\b|\.join\s*\(|\.strip_prefix\s*\([^)]*\)\s*\.unwrap_or\s*\(/;
  for (const m of joined.matchAll(callRe)) {
    const openIdx = m.index + m[0].length - 1;
    const balanced = extractBalancedParens(joined, openIdx);
    if (!balanced) continue;
    const scrubbedArg = stripSafeRelHelpers(balanced.inner);
    if (absExprRe.test(scrubbedArg)) {
      const lineNo = lineAtOffset(m.index);
      const snippet = joined.slice(m.index, balanced.endIdx + 1).replace(/\s+/g, " ").trim();
      issues.push({
        rule: "NO_ABS_PATH_IN_TEST_PATH_CHECK",
        location: `${rel}:${lineNo}: ${snippet}`,
        fix: "Pass a workspace-relative path (e.g. rel_posix_under(...) or walk callback's 2nd `rel` arg) into is_test_path/test_base, never an absolute path.",
      });
    }
  }

  // Also detect `walk_repo_files(..., |p, _| ... is_test_path(p))` for both braced and brace-less closures.
  const walkCallRe = /\bwalk_repo_files\s*\(/g;
  for (const m of joined.matchAll(walkCallRe)) {
    const openIdx = m.index + m[0].length - 1;
    const balanced = extractBalancedParens(joined, openIdx);
    if (!balanced) continue;
    const closureMatch = balanced.inner.match(/\|\s*([A-Za-z_][A-Za-z0-9_]*)\s*,\s*[^|]*\|([\s\S]*)$/);
    if (!closureMatch) continue;
    const absParam = closureMatch[1];
    if (absParam === "_") continue;
    const body = closureMatch[2];
    const absUseRe = new RegExp(`\\b(?:is_test_path|test_base)\\s*\\(\\s*&?\\s*${absParam}\\b`);
    if (absUseRe.test(body)) {
      const lineNo = lineAtOffset(m.index);
      issues.push({
        rule: "NO_ABS_PATH_IN_TEST_PATH_CHECK",
        location: `${rel}:${lineNo}: walk_repo_files closure passes 1st abs-path parameter '${absParam}' into is_test_path/test_base`,
        fix: "Use the 2nd relative-path parameter `rel` of walk_repo_files (`is_test_path(Path::new(rel))`).",
      });
    }
  }
  return issues;
}
