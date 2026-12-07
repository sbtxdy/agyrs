#!/usr/bin/env node
/**
 * agyrs repository hygiene & architecture guard.
 * Every failure prints: WHAT failed, WHERE it is, and HOW to fix it.
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "..");

const MAX_AGENTS_LINES = 150;
const MAX_NON_GOALS_LINES = 120;
const MAX_RULE_BYTES = 24_000;
const MAX_PROD_LINES = 1_000;
const MAX_SRC_DEPTH = 3;

const ALLOWED_PRELUDE_GLOBS = new Set(["rayon::prelude::*"]);
const CODE_ENGINE_CRATES = [
  "agyrs-core",
  "agyrs-verify",
  "agyrs-search",
  "agyrs-outline",
  "agyrs-edits",
  "agyrs-snapshot",
  "agyrs-analyze",
  "agyrs-mcp",
];
const CODE_ENGINE_CRATE_SET = new Set(CODE_ENGINE_CRATES);
const WINDOWS_ONLY_CRATES = new Set(["agyrs-shell", "agyrs-win32", "agyrs-app"]);
const FORBIDDEN_ROOT_DOCS = ["HANDOFF.md", "TODO.md", "NOTES.md"];
const FORBIDDEN_BUCKET_NAMES = new Set([
  "utils.rs",
  "helpers.rs",
  "util.rs",
  "helper.rs",
  "common.rs",
  "misc.rs",
  "utils",
  "helpers",
  "common",
  "misc",
]);

/**
 * Explicit ratchet baseline for pre-existing items scheduled for removal.
 * If an exempted item is fixed, this script fails and instructs you to delete the stale exemption.
 */
const BASELINE_EXEMPTIONS = {
  badNames: [],
  prodUnwrap: [],
  intraCrateCycles: [],
};

const errors = [];
const matchedExemptions = {
  badNames: new Set(),
  prodUnwrap: new Set(),
  intraCrateCycles: new Set(),
};

function addError(rule, location, fix) {
  errors.push(`[${rule}] ${location}\n  -> Fix: ${fix}`);
}

function toPosix(p) {
  return path.relative(ROOT, p).split(path.sep).join("/");
}

function readUtf8(filePath) {
  return fs.readFileSync(filePath, "utf8");
}

function splitFileLines(text) {
  if (!text) return [];
  return text.replace(/\r?\n$/, "").split(/\r?\n/);
}

function countLines(text) {
  return splitFileLines(text).length;
}

function walkFiles(dir, predicate = () => true) {
  const out = [];
  if (!fs.existsSync(dir)) return out;
  const stack = [dir];
  while (stack.length > 0) {
    const cur = stack.pop();
    for (const ent of fs.readdirSync(cur, { withFileTypes: true })) {
      const full = path.join(cur, ent.name);
      if (ent.isDirectory()) {
        if (ent.name === "target" || ent.name === ".git" || ent.name === "node_modules") {
          continue;
        }
        stack.push(full);
      } else if (ent.isFile() && predicate(full, ent.name)) {
        out.push(full);
      }
    }
  }
  out.sort();
  return out;
}

function parseWorkspaceMembers(cargoToml) {
  const m = cargoToml.match(/members\s*=\s*\[([\s\S]*?)\]/);
  if (!m) return [];
  return [...m[1].matchAll(/"([^"]+)"/g)].map((x) => x[1]);
}

function parseWorkspaceVersion(cargoToml) {
  const sec = cargoToml.match(/\[workspace\.package\]([\s\S]*?)(?:\n\[|$)/);
  if (!sec) return null;
  const vm = sec[1].match(/^\s*version\s*=\s*"([^"]+)"/m);
  return vm ? vm[1] : null;
}

function isAnyDepSectionHeader(sec) {
  return (
    sec === "dependencies" ||
    sec === "dev-dependencies" ||
    sec === "build-dependencies" ||
    /^target\.[^.]+\.(?:dev-|build-)?dependencies$/.test(sec) ||
    /^target\.['"][^'"]+['"]\.(?:dev-|build-)?dependencies$/.test(sec)
  );
}

function parseAllWorkspaceDependencies(cargoToml) {
  const deps = new Set();
  const lines = splitFileLines(cargoToml);
  let inDepSection = false;
  let inSubtable = false;
  for (const line of lines) {
    const code = line.replace(/#.*$/, "").trim();
    if (!code) continue;
    const header = code.match(/^\[([^\]]+)\]$/);
    if (header) {
      const sec = header[1].trim();
      const dotIdx = sec.lastIndexOf(".");
      if (dotIdx > 0 && isAnyDepSectionHeader(sec.slice(0, dotIdx).trim())) {
        inDepSection = true;
        inSubtable = true;
        const dep = sec
          .slice(dotIdx + 1)
          .trim()
          .replace(/^['"]|['"]$/g, "");
        if (dep.startsWith("agyrs-")) deps.add(dep);
      } else {
        inDepSection = isAnyDepSectionHeader(sec);
        inSubtable = false;
      }
      continue;
    }
    if (!inDepSection) continue;
    const eqIdx = code.indexOf("=");
    if (eqIdx === -1) continue;
    const key = code
      .slice(0, eqIdx)
      .trim()
      .replace(/^['"]|['"]$/g, "");
    const keyRoot = key.split(".")[0];
    const rhs = code.slice(eqIdx + 1);
    if (!inSubtable && keyRoot.startsWith("agyrs-")) {
      deps.add(keyRoot);
    }
    if (key === "package") {
      const pm = rhs.trim().match(/^['"](agyrs-[a-zA-Z0-9_-]+)['"]/);
      if (pm) deps.add(pm[1]);
    }
    for (const pm of rhs.matchAll(/\bpackage\s*=\s*['"](agyrs-[a-zA-Z0-9_-]+)['"]/g)) {
      deps.add(pm[1]);
    }
  }
  return [...deps].sort();
}

function parseCrateDependenciesSection(cargoToml) {
  const deps = [];
  const lines = splitFileLines(cargoToml);
  let inDepSection = false;
  for (const line of lines) {
    const trimmed = line.trim();
    const header = trimmed.match(/^\[([^\]]+)\]$/);
    if (header) {
      const sec = header[1].trim();
      inDepSection =
        sec === "dependencies" ||
        /^target\.[^.]+\.dependencies$/.test(sec) ||
        /^target\.['"][^'"]+['"]\.dependencies$/.test(sec);
      continue;
    }
    if (!inDepSection || trimmed.startsWith("#")) continue;
    const m = trimmed.match(/^([a-zA-Z0-9_-]+)\s*=/);
    if (m) deps.push(m[1]);
  }
  return deps;
}

function isTestOnlyRs(filePath, srcDir) {
  const relParts = path.relative(srcDir, filePath).split(path.sep);
  if (relParts.includes("tests")) return true;
  const base = path.basename(filePath);
  return (
    base === "tests.rs" ||
    base === "test_support.rs" ||
    base === "test_helpers.rs" ||
    base.endsWith("_tests.rs") ||
    base.endsWith("_test.rs")
  );
}

/**
 * Strips Rust comments, strings, raw strings, and char literals while preserving
 * exact line breaks so line numbers remain 1:1 with the source file.
 */
function stripRustCommentsAndStrings(src) {
  const out = [];
  const n = src.length;
  let i = 0;

  while (i < n) {
    const ch = src[i];
    const next = i + 1 < n ? src[i + 1] : "";

    // Line comment
    if (ch === "/" && next === "/") {
      i += 2;
      while (i < n && src[i] !== "\n") {
        out.push(" ");
        i++;
      }
      continue;
    }

    // Nested block comment
    if (ch === "/" && next === "*") {
      let depth = 1;
      out.push(" ", " ");
      i += 2;
      while (i < n && depth > 0) {
        if (src[i] === "/" && i + 1 < n && src[i + 1] === "*") {
          depth++;
          out.push(" ", " ");
          i += 2;
        } else if (src[i] === "*" && i + 1 < n && src[i + 1] === "/") {
          depth--;
          out.push(" ", " ");
          i += 2;
        } else {
          out.push(src[i] === "\n" ? "\n" : " ");
          i++;
        }
      }
      continue;
    }

    // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
    const isRawPrefix =
      (ch === "r" ||
        ((ch === "b" || ch === "c") && next === "r")) &&
      (i === 0 || !/[A-Za-z0-9_]/.test(src[i - 1]));
    if (isRawPrefix) {
      let j = ch === "r" ? i + 1 : i + 2;
      let hashes = 0;
      while (j < n && src[j] === "#") {
        hashes++;
        j++;
      }
      if (j < n && src[j] === '"') {
        const prefixLen = j + 1 - i;
        for (let k = 0; k < prefixLen; k++) out.push(" ");
        i = j + 1;
        while (i < n) {
          if (src[i] === '"') {
            let matched = 0;
            while (matched < hashes && i + 1 + matched < n && src[i + 1 + matched] === "#") {
              matched++;
            }
            if (matched === hashes) {
              for (let k = 0; k < 1 + hashes; k++) out.push(" ");
              i += 1 + hashes;
              break;
            }
          }
          out.push(src[i] === "\n" ? "\n" : " ");
          i++;
        }
        continue;
      }
    }

    // Normal or byte/c string literal
    if (ch === '"') {
      out.push(" ");
      i++;
      while (i < n) {
        if (src[i] === "\\") {
          out.push(" ");
          i++;
          if (i < n) {
            out.push(src[i] === "\n" ? "\n" : " ");
            i++;
          }
          continue;
        }
        if (src[i] === '"') {
          out.push(" ");
          i++;
          break;
        }
        out.push(src[i] === "\n" ? "\n" : " ");
        i++;
      }
      continue;
    }

    // Char literal ('a', '\n', '\u{...}') — avoid swallowing lifetimes ('a, 'static)
    if (ch === "'") {
      if (next === "\\") {
        out.push(" ", " ");
        i += 2;
        while (i < n && src[i] !== "\n") {
          const c = src[i];
          out.push(" ");
          i++;
          if (c === "'") break;
        }
        continue;
      }
      if (i + 2 < n && src[i + 2] === "'" && next !== "\n") {
        out.push(" ", " ", " ");
        i += 3;
        continue;
      }
    }

    out.push(ch);
    i++;
  }

  return out.join("");
}

/**
 * Extracts only production lines from a Rust source file, skipping every
 * `#[cfg(test)]`-annotated item (whether a top-level `use`, helper `fn`, or
 * trailing `mod tests { ... }`) without truncating production code that follows.
 */
function extractProdEntries(rawText) {
  const rawLines = splitFileLines(rawText);
  const codeLines = splitFileLines(stripRustCommentsAndStrings(rawText));
  const entries = [];

  let skipping = false;
  let seenBrace = false;
  let braceDepth = 0;
  let pendingAttrBracketDepth = 0;

  function scanItemText(segment) {
    let idx = 0;
    while (idx < segment.length && skipping) {
      const ch = segment[idx];
      if (!seenBrace && pendingAttrBracketDepth === 0 && ch === "#" && segment[idx + 1] === "[") {
        pendingAttrBracketDepth = 1;
        idx += 2;
        continue;
      }
      if (pendingAttrBracketDepth > 0) {
        if (ch === "[") pendingAttrBracketDepth++;
        else if (ch === "]") pendingAttrBracketDepth--;
        idx++;
        continue;
      }
      if (ch === "{") {
        seenBrace = true;
        braceDepth++;
      } else if (ch === "}") {
        if (braceDepth > 0) braceDepth--;
        if (seenBrace && braceDepth === 0) {
          skipping = false;
          seenBrace = false;
        }
      } else if (!seenBrace && ch === ";") {
        skipping = false;
      }
      idx++;
    }
  }

  for (let i = 0; i < rawLines.length; i++) {
    const rawLine = rawLines[i];
    const codeLine = codeLines[i] ?? "";

    if (!skipping) {
      const m = codeLine.match(/^\s*#\[cfg\(\s*test\s*\)\](.*)$/);
      if (m) {
        skipping = true;
        seenBrace = false;
        braceDepth = 0;
        pendingAttrBracketDepth = 0;
        if (m[1].trim().length > 0) {
          scanItemText(m[1]);
        }
        continue;
      }
      entries.push({ lineNo: i + 1, rawLine, codeLine });
    } else {
      scanItemText(codeLine);
    }
  }

  return entries;
}

// ---------------------------------------------------------------------------
// 1. Root constitution, rule size limits, forbidden shadow docs, version sync
// ---------------------------------------------------------------------------
function checkDocsAndManifests(members) {
  const agentsPath = path.join(ROOT, "AGENTS.md");
  if (!fs.existsSync(agentsPath)) {
    addError(
      "CONSTITUTION",
      "AGENTS.md missing",
      "Create root AGENTS.md (<= 150 lines) with navigation table and core rules."
    );
  } else {
    const text = readUtf8(agentsPath);
    const lineCount = countLines(text);
    const byteSize = Buffer.byteLength(text, "utf8");
    if (lineCount > MAX_AGENTS_LINES) {
      addError(
        "CONSTITUTION_LINES",
        `AGENTS.md has ${lineCount} lines (limit ${MAX_AGENTS_LINES})`,
        "Keep AGENTS.md concise (<= 150 lines) by retaining only irreducible rules and spec links."
      );
    }
    if (byteSize >= MAX_RULE_BYTES) {
      addError(
        "RULE_SIZE_CAP",
        `AGENTS.md is ${byteSize} bytes (limit < ${MAX_RULE_BYTES})`,
        "Trim AGENTS.md below 24,000 bytes to prevent host truncation."
      );
    }
  }

  for (const forbidden of FORBIDDEN_ROOT_DOCS) {
    if (fs.existsSync(path.join(ROOT, forbidden))) {
      addError(
        "SHADOW_DOC",
        `Forbidden root file ${forbidden} exists`,
        "Merge any active notes into AGENTS.md or specs/NON_GOALS.md, then delete this file."
      );
    }
  }

  for (const dirName of ["plugin", "skills"]) {
    for (const md of walkFiles(path.join(ROOT, dirName), (_, name) => name.endsWith(".md"))) {
      const sz = fs.statSync(md).size;
      if (sz >= MAX_RULE_BYTES) {
        addError(
          "RULE_SIZE_CAP",
          `${toPosix(md)} is ${sz} bytes (limit < ${MAX_RULE_BYTES})`,
          "Shorten or split reference details so each rule/skill file stays under 24,000 bytes."
        );
      }
    }
  }

  const rootCargo = readUtf8(path.join(ROOT, "Cargo.toml"));
  const wsVersion = parseWorkspaceVersion(rootCargo);
  const pluginJson = JSON.parse(readUtf8(path.join(ROOT, "plugin", "plugin.json")));
  if (pluginJson.name !== "agyrs") {
    addError(
      "PLUGIN_NAME_LOCK",
      `plugin/plugin.json name is "${pluginJson.name}" (expected "agyrs")`,
      'Keep "name": "agyrs" in plugin/plugin.json.'
    );
  }
  if (!wsVersion || wsVersion !== pluginJson.version) {
    addError(
      "VERSION_LOCKSTEP",
      `Cargo.toml (${wsVersion}) != plugin/plugin.json (${pluginJson.version})`,
      "Update [workspace.package].version in Cargo.toml and version in plugin/plugin.json to match."
    );
  }

  const nonGoalsPath = path.join(ROOT, "specs", "NON_GOALS.md");
  if (!fs.existsSync(nonGoalsPath)) {
    addError(
      "NON_GOALS_MISSING",
      "specs/NON_GOALS.md is missing",
      `Create specs/NON_GOALS.md (<= ${MAX_NON_GOALS_LINES} lines) capturing irreducible non-goals and cross-module invariants.`
    );
  } else {
    const text = readUtf8(nonGoalsPath);
    const lineCount = countLines(text);
    const byteSize = Buffer.byteLength(text, "utf8");
    if (lineCount > MAX_NON_GOALS_LINES) {
      addError(
        "NON_GOALS_LINES",
        `specs/NON_GOALS.md has ${lineCount} lines (limit ${MAX_NON_GOALS_LINES})`,
        `Trim specs/NON_GOALS.md to <= ${MAX_NON_GOALS_LINES} lines; keep prose minimal and let tests/guards enforce code rules.`
      );
    }
    if (byteSize >= MAX_RULE_BYTES) {
      addError(
        "RULE_SIZE_CAP",
        `specs/NON_GOALS.md is ${byteSize} bytes (limit < ${MAX_RULE_BYTES})`,
        "Trim specs/NON_GOALS.md below 24,000 bytes."
      );
    }
  }
}

// ---------------------------------------------------------------------------
// 2. Relative markdown link integrity, HTML media/logo & spec test anchors
// ---------------------------------------------------------------------------
function checkRelativeAssetPath(fromDir, rawUrl, rule, sourceLabel) {
  const clean = rawUrl.split("#")[0].split("?")[0].trim();
  if (!clean || /^(https?:|mailto:|data:)/i.test(clean)) return;
  const target = path.resolve(fromDir, clean);
  if (!fs.existsSync(target)) {
    addError(
      rule,
      `${sourceLabel} -> (${rawUrl})`,
      `Update or remove the broken relative reference in ${sourceLabel}.`
    );
  }
}

const REQUIRED_REGRESSION_TESTS = [
  // Regression test anchors (moved out of prose in specs/NON_GOALS.md into executable guard)
  { id: "#1", name: "wait_for_streams_drain_captures_late_pipe_bytes_without_lost_wakeup" },
  { id: "#2", name: "transient_locked_unreadable_file_self_heals_under_active_watcher_and_caps_permanent_failures" },
  { id: "#3", name: "local_apply_with_dir_policy_notifies_resident_ipc_cache" },
  { id: "#4", name: "batch_cat_file_kills_stalled_child_without_stdin_pipe_deadlock" },
  { id: "#5", name: "wsl_session_guard_marks_unhealthy_on_timeout_and_deducts_admission_budget" },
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
  { id: "#26", name: "wsl_short_grace_window_timeout_does_not_mark_shared_guard_unhealthy" },
  { id: "#27", name: "port_wait_waits_for_job_finalization_on_fast_crash" },
  { id: "#28", name: "exec_batch_fits_multiple_handoffs_within_compact_screen_budget" },
  { id: "#29", name: "compacts_rust_173_non_assertion_panic_keeping_payload_line" },
  { id: "#30", name: "git_query_honors_explicit_max_results_and_validates_max_line_chars" },
  { id: "#31", name: "log_read_redecodes_retained_utf16le_and_gb18030_across_paging_tail_filter_and_verify_compact" },
  { id: "#32", name: "job_wait_incremental_cursors_and_ready_timeout_diagnostic_tail" },
  { id: "#33", name: "detect_retries_transiently_slow_local_dir_within_remaining_budget" },
  { id: "#34", name: "worker_mode_stdin_eof_drains_in_flight_ipc_inline_verify_before_closing_shell" },
  { id: "#35", name: "wsl_short_cwd_budget_with_active_sibling_does_not_evict_shared_guard" },
  { id: "#36", name: "text_wait_stops_spinning_on_spill_cap_saturation_and_preserves_port_abort_wait" },
  { id: "#37", name: "exec_filter_regex_keeps_earliest_matches_when_exceeding_preview_budget" },
  { id: "#38", name: "historical_and_staged_callers_follow_the_diff_endpoint" },
  { id: "#39", name: "js_test_titles_are_changed_symbols_without_callers" },
  { id: "#40", name: "finds_js_directory_tests_and_cargo_contracts_without_project_specific_names" },
  { id: "#41", name: "snapshot_honors_workspace_ignore_files_in_precedence_order" },
];

function checkRequiredRegressionTests() {
  const remaining = new Set(REQUIRED_REGRESSION_TESTS.map((a) => a.name));
  const rsFiles = walkFiles(path.join(ROOT, "crates"), (_, name) => name.endsWith(".rs"));
  for (const rsFile of rsFiles) {
    if (remaining.size === 0) break;
    const raw = readUtf8(rsFile);
    let maybeHit = false;
    for (const fnName of remaining) {
      if (raw.includes(fnName)) {
        maybeHit = true;
        break;
      }
    }
    if (!maybeHit) continue;
    const stripped = stripRustCommentsAndStrings(raw);
    for (const m of stripped.matchAll(/\bfn\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?:<|\()/g)) {
      if (remaining.has(m[1])) {
        remaining.delete(m[1]);
      }
    }
  }

  for (const { id, name } of REQUIRED_REGRESSION_TESTS) {
    if (remaining.has(name)) {
      addError(
        "REGRESSION_TEST_ANCHOR_MISSING",
        `Required regression test anchor ${id} (\`fn ${name}\`) not found under crates/`,
        `Restore \`fn ${name}\` in crates/ or update REQUIRED_REGRESSION_TESTS in scripts/check-hygiene.mjs.`
      );
    }
  }
}

// ---------------------------------------------------------------------------
// 2b. Executable Non-Goal invariants (replacing prose rules with static guards)
// ---------------------------------------------------------------------------
function checkEnforcedNonGoals() {
  // 1. agyrs-core must stay free of MCP tool schema / registry definitions.
  const coreSchemaRe = /\b(?:ToolSpec|TOOL_SPECS|ToolAnnotations)\b|"inputSchema"|"anthropic\/alwaysLoad"/;
  const coreSrcDir = path.join(ROOT, "crates", "agyrs-core", "src");
  for (const rs of walkFiles(coreSrcDir, (_, n) => n.endsWith(".rs"))) {
    if (isTestOnlyRs(rs, coreSrcDir)) continue;
    const rel = toPosix(rs);
    for (const { lineNo, rawLine } of extractProdEntries(readUtf8(rs))) {
      const trimmed = rawLine.trim();
      if (trimmed.startsWith("//")) continue;
      if (coreSchemaRe.test(rawLine)) {
        addError(
          "CORE_NO_TOOL_SCHEMAS",
          `${rel}:${lineNo}: ${trimmed}`,
          "Keep MCP tool schemas, ToolSpec, and ToolAnnotations out of L0 agyrs-core (define them in agyrs-mcp or agyrs-shell)."
        );
      }
    }
  }

  // 2. One-shot CLI modules under crates/agyrs-mcp/src/cli must keep workspace_engine = None.
  const cliSrcDir = path.join(ROOT, "crates", "agyrs-mcp", "src", "cli");
  for (const rs of walkFiles(cliSrcDir, (_, n) => n.endsWith(".rs"))) {
    if (isTestOnlyRs(rs, cliSrcDir)) continue;
    const rel = toPosix(rs);
    for (const { lineNo, rawLine, codeLine } of extractProdEntries(readUtf8(rs))) {
      if (/\bWorkspaceEngine::global\b|\bworkspace_engine\s*:\s*Some\s*\(/.test(codeLine)) {
        addError(
          "CLI_NO_WORKSPACE_ENGINE",
          `${rel}:${lineNo}: ${rawLine.trim()}`,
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

    for (const rs of walkFiles(srcDir, (_, n) => n.endsWith(".rs"))) {
      if (isTestOnlyRs(rs, srcDir)) continue;
      const rel = toPosix(rs);
      const rawText = readUtf8(rs);
      const prodEntries = extractProdEntries(rawText);
      const prodCodeJoined = prodEntries.map((e) => e.codeLine).join("\n");

      for (const { lineNo, rawLine } of prodEntries) {
        const trimmed = rawLine.trim();
        if (trimmed.startsWith("//")) continue;
        if (/["'](?:[^"'\n]*[\\/])?\.agyrs(?:[\\/][^"'\n]*)?["']/.test(rawLine)) {
          addError(
            "NO_DOT_AGYRS_IN_PROD",
            `${rel}:${lineNo}: ${trimmed}`,
            "Keep all indexes/AST caches in RAM and checkpoints in user-private temp storage; never write `.agyrs` files into user repos."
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
    ...walkFiles(path.join(ROOT, "crates", "agyrs-shell", "src", "mcp"), (_, n) => n.endsWith(".rs")),
    path.join(ROOT, "crates", "agyrs-mcp", "src", "protocol.rs"),
    path.join(ROOT, "crates", "agyrs-app", "src", "session.rs"),
  ];
  for (const rs of mcpServerFiles) {
    if (!fs.existsSync(rs)) continue;
    const srcDir = path.join(ROOT, "crates", path.relative(path.join(ROOT, "crates"), rs).split(path.sep)[0], "src");
    if (isTestOnlyRs(rs, srcDir)) continue;
    const rel = toPosix(rs);
    for (const { lineNo, rawLine, codeLine } of extractProdEntries(readUtf8(rs))) {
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
  for (const rel of ["crates/agyrs-shell/src/main.rs", "crates/agyrs-app/src/windows.rs"]) {
    const abs = path.join(ROOT, ...rel.split("/"));
    const prodCode = extractProdEntries(readUtf8(abs))
      .map((e) => e.codeLine)
      .join("\n");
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
  const mcpLibProd = extractProdEntries(readUtf8(path.join(ROOT, ...mcpLibRel.split("/"))))
    .map((e) => e.codeLine)
    .join("\n");
  if (!mcpLibProd.includes(".flush()") || !mcpLibProd.includes("std::process::exit(")) {
    addError(
      "CLI_FLUSH_AND_EXIT",
      `${mcpLibRel}: CLI/MCP exit helper must flush stdio and call std::process::exit(...)`,
      `Ensure ${mcpLibRel} flushes stdout/stderr and exits via std::process::exit(...).`
    );
  }

  // 6. All async audit writes must go through audit::spawn_audit_append (barrier-registered).
  const auditModRel = "crates/agyrs-shell/src/audit/mod.rs";
  const auditModProd = extractProdEntries(readUtf8(path.join(ROOT, ...auditModRel.split("/"))))
    .map((e) => e.codeLine)
    .join("\n");
  if (/\bappend_audit_to\b/.test(auditModProd)) {
    addError(
      "AUDIT_SPAWN_BARRIER_ONLY",
      `${auditModRel}: must not re-export raw append_audit_to`,
      "Export only spawn_audit_append from audit/mod.rs so every async audit write registers with the flush barrier synchronously."
    );
  }
  const shellSrcDir = path.join(ROOT, "crates", "agyrs-shell", "src");
  for (const rs of walkFiles(shellSrcDir, (_, n) => n.endsWith(".rs"))) {
    if (isTestOnlyRs(rs, shellSrcDir)) continue;
    const rel = toPosix(rs);
    if (rel === "crates/agyrs-shell/src/audit/storage.rs") continue;
    for (const { lineNo, rawLine, codeLine } of extractProdEntries(readUtf8(rs))) {
      if (/\bappend_audit_to\b/.test(codeLine)) {
        addError(
          "AUDIT_SPAWN_BARRIER_ONLY",
          `${rel}:${lineNo}: ${rawLine.trim()}`,
          "Call audit::spawn_audit_append instead of append_audit_to so flush_audit barrier registration stays synchronous."
        );
      }
    }
  }
}

function checkMarkdownLinksAndSpecs() {
  const mdFiles = [
    path.join(ROOT, "AGENTS.md"),
    path.join(ROOT, "README.md"),
    path.join(ROOT, "README.zh-CN.md"),
    path.join(ROOT, "CONTRIBUTING.md"),
    path.join(ROOT, "SECURITY.md"),
    path.join(ROOT, "CHANGELOG.md"),
    ...walkFiles(path.join(ROOT, "docs"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(ROOT, "specs"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(ROOT, "plugin"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(ROOT, "skills"), (_, n) => n.endsWith(".md")),
  ];

  for (const md of mdFiles) {
    if (!fs.existsSync(md)) continue;
    const text = readUtf8(md);
    const rel = toPosix(md);
    const mdDir = path.dirname(md);

    for (const m of text.matchAll(/\[[^\]]+\]\(([^)]+)\)/g)) {
      checkRelativeAssetPath(mdDir, m[1], "BROKEN_LINK", rel);
    }
    for (const m of text.matchAll(/<img\b[^>]*\bsrc\s*=\s*(?:"([^"]+)"|'([^']+)')/gi)) {
      checkRelativeAssetPath(mdDir, m[1] ?? m[2] ?? "", "BROKEN_MEDIA_LINK", rel);
    }
    for (const m of text.matchAll(/<source\b[^>]*\bsrcset\s*=\s*(?:"([^"]+)"|'([^']+)')/gi)) {
      const srcset = m[1] ?? m[2] ?? "";
      for (const candidate of srcset.split(",")) {
        const url = candidate.trim().split(/\s+/)[0];
        if (url) {
          checkRelativeAssetPath(mdDir, url, "BROKEN_MEDIA_LINK", rel);
        }
      }
    }
  }

  const pluginJsonPath = path.join(ROOT, "plugin", "plugin.json");
  if (fs.existsSync(pluginJsonPath)) {
    const pluginJson = JSON.parse(readUtf8(pluginJsonPath));
    const logo = typeof pluginJson.logo === "string" ? pluginJson.logo.trim() : "";
    if (!logo) {
      addError(
        "BROKEN_PLUGIN_LOGO",
        "plugin/plugin.json is missing a non-empty `logo` path",
        'Set "logo" in plugin/plugin.json to a valid relative asset path (e.g. "assets/logo.svg").'
      );
    } else if (!/^(https?:|data:)/i.test(logo)) {
      const logoTarget = path.resolve(path.dirname(pluginJsonPath), logo);
      if (!fs.existsSync(logoTarget) || !fs.statSync(logoTarget).isFile()) {
        addError(
          "BROKEN_PLUGIN_LOGO",
          `plugin/plugin.json logo -> (${logo})`,
          `Ensure ${toPosix(logoTarget)} exists or update "logo" in plugin/plugin.json.`
        );
      }
    }
  }

  checkRequiredRegressionTests();
  checkEnforcedNonGoals();
}

// ---------------------------------------------------------------------------
// 3. Crate dependency boundaries & Rust production code hygiene
// ---------------------------------------------------------------------------
function checkCratesAndRustHygiene(members) {
  const noOutlineDeps = new Set(["agyrs-search", "agyrs-edits", "agyrs-analyze"]);

  for (const member of members) {
    const crateName = path.basename(member);
    const crateDir = path.join(ROOT, member);
    const cargoText = readUtf8(path.join(crateDir, "Cargo.toml"));
    const deps = parseCrateDependenciesSection(cargoText);
    const allWorkspaceDeps = parseAllWorkspaceDependencies(cargoText);

    if (crateName === "agyrs-win32" && allWorkspaceDeps.length > 0) {
      addError(
        "WIN32_INTERNAL_DEP",
        `${member}/Cargo.toml depends on workspace crate(s): ${allWorkspaceDeps.join(", ")}`,
        "Keep agyrs-win32 completely free of workspace agyrs-* dependencies."
      );
    }
    if (crateName === "agyrs-shell") {
      for (const dep of allWorkspaceDeps) {
        if (dep !== "agyrs-win32" && dep !== "agyrs-core") {
          addError(
            "SHELL_REVERSE_DEP",
            `${member}/Cargo.toml depends on ${dep}`,
            "Keep agyrs-shell isolated from downstream code-engine crates and agyrs-app (only agyrs-win32 and agyrs-core are allowed)."
          );
        }
      }
    }
    if (CODE_ENGINE_CRATE_SET.has(crateName)) {
      for (const dep of allWorkspaceDeps) {
        if (WINDOWS_ONLY_CRATES.has(dep)) {
          addError(
            "CROSS_ENGINE_REVERSE_DEP",
            `${member}/Cargo.toml reverse-depends on Windows-only crate ${dep}`,
            "Remove Windows-only dependencies from code-engine crates; wire Windows integrations in agyrs-app."
          );
        }
      }
    } else if (!WINDOWS_ONLY_CRATES.has(crateName)) {
      addError(
        "UNCLASSIFIED_WORKSPACE_CRATE",
        `${member}/Cargo.toml is not registered in CODE_ENGINE_CRATES or WINDOWS_ONLY_CRATES`,
        "Classify the crate in scripts/check-hygiene.mjs so reverse-dependency boundaries stay enforced."
      );
    }

    if (crateName === "agyrs-core" && deps.some((d) => d.startsWith("tree-sitter"))) {
      addError(
        "CORE_NO_TREESITTER",
        `${member}/Cargo.toml depends on tree-sitter`,
        "Remove tree-sitter from agyrs-core; keep C grammars quarantined to agyrs-outline."
      );
    }
    if (noOutlineDeps.has(crateName) && deps.includes("agyrs-outline")) {
      addError(
        "STAR_LAYER_VIOLATION",
        `${member}/Cargo.toml directly depends on agyrs-outline`,
        "Consume AST exclusively via Arc<dyn agyrs_core::AstAnalyzer>."
      );
    }

    const srcDir = path.join(crateDir, "src");
    if (!fs.existsSync(srcDir)) continue;

    for (const rs of walkFiles(srcDir, (_, n) => n.endsWith(".rs"))) {
      const rel = toPosix(rs);
      const relInSrc = path.relative(srcDir, rs).split(path.sep);
      const testOnly = isTestOnlyRs(rs, srcDir);

      // Check forbidden bucket names (both files & dirs in src/)
      if (relInSrc.some((seg) => FORBIDDEN_BUCKET_NAMES.has(seg.toLowerCase()))) {
        if (BASELINE_EXEMPTIONS.badNames.includes(rel)) {
          matchedExemptions.badNames.add(rel);
        } else {
          addError(
            "FORBIDDEN_BUCKET_NAME",
            rel,
            "Rename this file/directory to a specific capability name (never utils/helpers/common/misc)."
          );
        }
      }

      if (testOnly) continue;

      if (relInSrc.length > MAX_SRC_DEPTH) {
        addError(
          "SRC_DEPTH",
          `${rel} has src/ depth ${relInSrc.length} (limit ${MAX_SRC_DEPTH})`,
          "Flatten nested module directories so every production file stays within 3 levels under src/."
        );
      }

      const rawText = readUtf8(rs);
      const prodEntries = extractProdEntries(rawText);

      if (prodEntries.length > MAX_PROD_LINES) {
        addError(
          "FILE_TOO_LONG",
          `${rel} has ${prodEntries.length} production lines (limit ${MAX_PROD_LINES})`,
          "Split this file along clear sub-usecases into cohesive sibling modules (target 400-600 lines)."
        );
      }

      for (const { lineNo, rawLine, codeLine } of prodEntries) {
        const trimmedCode = codeLine.trim();
        if (!trimmedCode) continue;

        if (/\bcfg\s*\(\s*unix\s*\)|\btarget_os\s*=\s*"(?:linux|macos)"/.test(trimmedCode)) {
          addError(
            "WINDOWS_ONLY_CFG",
            `${rel}:${lineNo}: ${rawLine.trim()}`,
            "agyrs is Windows-only; remove Linux/macOS/Unix conditional compilation branches from production code."
          );
        }

        if (/\bpub\s+use\s+[^;]*::\*/.test(trimmedCode)) {
          addError(
            "GLOB_REEXPORT",
            `${rel}:${lineNo}: ${rawLine.trim()}`,
            "Replace `pub use ...::*` with explicit named re-exports."
          );
        } else {
          const gm = trimmedCode.match(/\buse\s+([^;]+::\*)/);
          if (gm && !ALLOWED_PRELUDE_GLOBS.has(gm[1].trim())) {
            addError(
              "GLOB_IMPORT",
              `${rel}:${lineNo}: ${rawLine.trim()}`,
              "Replace wildcard import with explicit named imports (only rayon::prelude::* is allowed)."
            );
          }
        }

        if (/\.unwrap\(\)/.test(trimmedCode)) {
          const key = `${rel}:${lineNo}`;
          if (BASELINE_EXEMPTIONS.prodUnwrap.includes(key)) {
            matchedExemptions.prodUnwrap.add(key);
          } else {
            addError(
              "PROD_UNWRAP",
              `${key}: ${rawLine.trim()}`,
              "Avoid bare .unwrap() in production paths; handle None/Err via if-let, match, ?, or a documented invariant."
            );
          }
        }
      }

      // Production #[allow(...)] check on stripped production code
      // (only #![allow(unsafe_code)] in crates/agyrs-win32/src/win32/mod.rs is allowed).
      const prodCodeJoined = prodEntries.map((e) => e.codeLine).join("\n");
      for (const am of prodCodeJoined.matchAll(/#(!?)\[allow\(([^)]*)\)\]/g)) {
        const isInner = am[1] === "!";
        const args = am[2].trim();
        if (rel === "crates/agyrs-win32/src/win32/mod.rs" && isInner && args === "unsafe_code") {
          continue;
        }
        const entryIdx = prodCodeJoined.slice(0, am.index).split("\n").length - 1;
        const entry = prodEntries[entryIdx] ?? { lineNo: 1, rawLine: am[0] };
        addError(
          "PROD_ALLOW",
          `${rel}:${entry.lineNo}: ${entry.rawLine.trim()}`,
          "Remove #[allow(...)] in production code and fix the underlying lint/warning cleanly."
        );
      }

      // Check serde(deny_unknown_fields) combined with serde(flatten) on the same struct
      for (const sm of prodCodeJoined.matchAll(
        /#\[serde\([^\]]*deny_unknown_fields[^\]]*\)\][\s\S]{0,300}?struct\s+([A-Za-z0-9_]+)\s*\{([\s\S]*?)\n\}/g
      )) {
        if (/#\[serde\([^\]]*flatten[^\]]*\)\]/.test(sm[2])) {
          addError(
            "SERDE_FLATTEN_DENY",
            `${rel} struct ${sm[1]} combines deny_unknown_fields with flatten`,
            "Remove #[serde(deny_unknown_fields)] on flattened structs or perform manual strict field parsing."
          );
        }
      }
    }

    // Intra-crate top-level module cycle check for code engine crates
    // (agyrs-shell already enforces a stricter 7-tier DAG via tests/architecture.rs)
    if (crateName !== "agyrs-shell") {
      checkIntraCrateModuleCycles(crateName, srcDir);
    }
  }
}

function splitTopLevelCommas(body) {
  const parts = [];
  let depth = 0;
  let start = 0;
  for (let i = 0; i < body.length; i++) {
    const ch = body[i];
    if (ch === "{") depth++;
    else if (ch === "}") depth--;
    else if (ch === "," && depth === 0) {
      parts.push(body.slice(start, i));
      start = i + 1;
    }
  }
  parts.push(body.slice(start));
  return parts;
}

function extractCrateTargets(prodCodeText) {
  const targets = new Set();

  // Direct crate::<module> references (use statements and qualified paths)
  for (const m of prodCodeText.matchAll(/\bcrate::([a-zA-Z0-9_]+)/g)) {
    targets.add(m[1]);
  }

  // Grouped imports: use crate::{a::b, c, d::{e, f}};
  for (const m of prodCodeText.matchAll(/\buse\s+crate::\{([\s\S]*?)\}\s*;/g)) {
    for (const part of splitTopLevelCommas(m[1])) {
      const seg = part.trim().match(/^([a-zA-Z0-9_]+)/);
      if (seg && seg[1] !== "self") {
        targets.add(seg[1]);
      }
    }
  }

  return targets;
}

function tarjanScc(nodes, adj) {
  let index = 0;
  const indices = new Map();
  const lowlink = new Map();
  const onStack = new Set();
  const stack = [];
  const sccs = [];

  function strongConnect(v) {
    indices.set(v, index);
    lowlink.set(v, index);
    index++;
    stack.push(v);
    onStack.add(v);

    for (const w of [...adj.get(v)].sort()) {
      if (!indices.has(w)) {
        strongConnect(w);
        lowlink.set(v, Math.min(lowlink.get(v), lowlink.get(w)));
      } else if (onStack.has(w)) {
        lowlink.set(v, Math.min(lowlink.get(v), indices.get(w)));
      }
    }

    if (lowlink.get(v) === indices.get(v)) {
      const comp = [];
      while (true) {
        const w = stack.pop();
        onStack.delete(w);
        comp.push(w);
        if (w === v) break;
      }
      sccs.push(comp.sort());
    }
  }

  for (const v of nodes) {
    if (!indices.has(v)) {
      strongConnect(v);
    }
  }
  return sccs;
}

function findShortestCycleInScc(scc, adj) {
  const members = new Set(scc);
  const start = scc[0];
  const queue = [[start, [start]]];
  const visited = new Set([start]);

  while (queue.length > 0) {
    const [node, pathNodes] = queue.shift();
    for (const next of [...adj.get(node)].sort()) {
      if (!members.has(next)) continue;
      if (next === start) {
        return [...pathNodes, start];
      }
      if (!visited.has(next)) {
        visited.add(next);
        queue.push([next, [...pathNodes, next]]);
      }
    }
  }
  return [...scc, start];
}

function checkIntraCrateModuleCycles(crateName, srcDir) {
  const mods = new Set();
  for (const ent of fs.readdirSync(srcDir, { withFileTypes: true })) {
    if (
      ent.name === "lib.rs" ||
      ent.name === "main.rs" ||
      ent.name === "tests" ||
      ent.name === "tests.rs" ||
      ent.name.endsWith("_tests.rs")
    ) {
      continue;
    }
    if (ent.isDirectory()) mods.add(ent.name);
    else if (ent.isFile() && ent.name.endsWith(".rs")) mods.add(ent.name.slice(0, -3));
  }

  const adj = new Map([...mods].map((m) => [m, new Set()]));
  for (const m of mods) {
    const dirPath = path.join(srcDir, m);
    const files =
      fs.existsSync(dirPath) && fs.statSync(dirPath).isDirectory()
        ? walkFiles(dirPath, (_, n) => n.endsWith(".rs"))
        : [path.join(srcDir, `${m}.rs`)];
    for (const f of files) {
      if (!fs.existsSync(f) || isTestOnlyRs(f, srcDir)) continue;
      const prodEntries = extractProdEntries(readUtf8(f));
      const prodCode = prodEntries.map((e) => e.codeLine).join("\n");
      for (const target of extractCrateTargets(prodCode)) {
        if (mods.has(target) && target !== m) {
          adj.get(m).add(target);
        }
      }
    }
  }

  const sortedMods = [...mods].sort();
  const sccs = tarjanScc(sortedMods, adj).filter((comp) => comp.length >= 2);
  const canonicalCycles = sccs
    .map((comp) => `${crateName}: ${findShortestCycleInScc(comp, adj).join(" -> ")}`)
    .sort();

  for (const cyc of canonicalCycles) {
    if (BASELINE_EXEMPTIONS.intraCrateCycles.includes(cyc)) {
      matchedExemptions.intraCrateCycles.add(cyc);
    } else {
      addError(
        "INTRA_CRATE_CYCLE",
        cyc,
        "Break this mutual module import by extracting shared types/helpers into a lower-level module or moving orchestration upward."
      );
    }
  }
}

function checkStaleExemptions() {
  for (const [kind, list] of Object.entries(BASELINE_EXEMPTIONS)) {
    for (const item of list) {
      if (!matchedExemptions[kind].has(item)) {
        addError(
          "STALE_EXEMPTION",
          `BASELINE_EXEMPTIONS.${kind} still lists fixed item "${item}"`,
          `Delete "${item}" from BASELINE_EXEMPTIONS.${kind} in scripts/check-hygiene.mjs to lock in the ratchet.`
        );
      }
    }
  }
}

function checkWindowsScripts() {
  const scriptsDir = path.join(ROOT, "scripts");
  const ps1Files = walkFiles(scriptsDir, (_, name) => name.endsWith(".ps1"));
  for (const file of ps1Files) {
    const rel = toPosix(file);
    const buf = fs.readFileSync(file);
    const hasBom = buf.length >= 3 && buf[0] === 0xef && buf[1] === 0xbb && buf[2] === 0xbf;
    let hasNonAscii = false;
    for (let i = hasBom ? 3 : 0; i < buf.length; i += 1) {
      if (buf[i] >= 0x80) {
        hasNonAscii = true;
        break;
      }
    }
    if (hasNonAscii && !hasBom) {
      addError(
        "PS1_NON_ASCII_NO_BOM",
        rel,
        "Either keep `.ps1` scripts pure ASCII or save with a UTF-8 BOM so Windows PowerShell 5.1 does not misdecode them under the system ANSI/GBK code page."
      );
    }
  }
}

// ---------------------------------------------------------------------------
// 5. Reachable failure-hint exits, Rust SSOT lockstep & build provenance
// ---------------------------------------------------------------------------
function parseRustConstInt(src, name, fileRel) {
  const re = new RegExp(`\\bpub\\s+const\\s+${name}\\s*:\\s*[a-z0-9_]+\\s*=\\s*([^;]+);`);
  const m = src.match(re);
  if (!m) {
    addError(
      "SSOT_CONST_PARSE",
      `Could not parse \`pub const ${name}\` from ${fileRel}`,
      `Keep \`pub const ${name}: ... = ...;\` in ${fileRel} or update scripts/check-hygiene.mjs.`
    );
    return null;
  }
  const expr = m[1].trim();
  const parts = expr.split("*").map((s) => s.trim().replace(/_/g, ""));
  if (parts.length === 0 || parts.some((p) => !/^\d+$/.test(p))) {
    addError(
      "SSOT_CONST_PARSE",
      `Unsupported integer expression for \`${name}\` in ${fileRel}: ${expr}`,
      `Use a plain integer literal or product expression in ${fileRel} or update parser in scripts/check-hygiene.mjs.`
    );
    return null;
  }
  return parts.reduce((acc, p) => acc * Number(p), 1);
}

function parsePsStringArray(src, varName, fileRel) {
  const re = new RegExp(`\\$${varName}\\s*=\\s*@\\(([\\s\\S]*?)\\)`);
  const m = src.match(re);
  if (!m) {
    addError(
      "SYNC_CONST_PARSE",
      `Could not parse \`$${varName} = @(...)\` from ${fileRel}`,
      `Keep \`$${varName} = @(...)\` in ${fileRel} or update scripts/check-hygiene.mjs.`
    );
    return null;
  }
  return [...m[1].matchAll(/"([a-z0-9_]+)"/g)].map((x) => x[1]);
}

function diffSets(actualIterable, expectedIterable) {
  const actual = new Set(actualIterable);
  const expected = new Set(expectedIterable);
  const missing = [...expected].filter((x) => !actual.has(x)).sort();
  const extra = [...actual].filter((x) => !expected.has(x)).sort();
  return { ok: missing.length === 0 && extra.length === 0, missing, extra };
}

function assertExactStringSet(rule, location, actualIterable, expectedIterable, fix) {
  const diff = diffSets(actualIterable, expectedIterable);
  if (!diff.ok) {
    const details = [];
    if (diff.missing.length > 0) details.push(`missing=[${diff.missing.join(", ")}]`);
    if (diff.extra.length > 0) details.push(`extra=[${diff.extra.join(", ")}]`);
    addError(rule, `${location} (${details.join("; ")})`, fix);
  }
}

function loadRustSsot() {
  const coreLimitsRel = "crates/agyrs-core/src/limits.rs";
  const shellLimitsRel = "crates/agyrs-shell/src/shared/limits.rs";
  const checkpointStorageRel = "crates/agyrs-edits/src/journal/storage.rs";
  const codeToolsRel = "crates/agyrs-mcp/src/tools.rs";
  const shellToolsRel = "crates/agyrs-shell/src/shared/tools.rs";
  const appRegistryRel = "crates/agyrs-app/src/registry.rs";

  const coreLimitsSrc = readUtf8(path.join(ROOT, ...coreLimitsRel.split("/")));
  const shellLimitsSrc = readUtf8(path.join(ROOT, ...shellLimitsRel.split("/")));
  const checkpointStorageSrc = readUtf8(path.join(ROOT, ...checkpointStorageRel.split("/")));
  const codeToolsSrc = readUtf8(path.join(ROOT, ...codeToolsRel.split("/")));
  const shellToolsSrc = readUtf8(path.join(ROOT, ...shellToolsRel.split("/")));
  const appRegistrySrc = readUtf8(path.join(ROOT, ...appRegistryRel.split("/")));

  const defaultInlineMaxBytes = parseRustConstInt(coreLimitsSrc, "DEFAULT_INLINE_MAX_BYTES", coreLimitsRel);
  const defaultVerifyMaxChars = parseRustConstInt(coreLimitsSrc, "DEFAULT_VERIFY_MAX_CHARS", coreLimitsRel);
  const maxSnapshotBytes = parseRustConstInt(coreLimitsSrc, "MAX_SNAPSHOT_BYTES", coreLimitsRel);

  const defaultPluginPreviewBytes = parseRustConstInt(
    shellLimitsSrc,
    "DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES",
    shellLimitsRel
  );
  const maxCompactScreenBytes = parseRustConstInt(shellLimitsSrc, "MAX_COMPACT_SCREEN_BYTES", shellLimitsRel);
  const foregroundMs = parseRustConstInt(shellLimitsSrc, "FOREGROUND_MS", shellLimitsRel);
  const maxJobWaitMs = parseRustConstInt(shellLimitsSrc, "MAX_JOB_WAIT_MS", shellLimitsRel);
  const maxBatchCommands = parseRustConstInt(shellLimitsSrc, "MAX_BATCH_COMMANDS", shellLimitsRel);
  const maxConcurrency = parseRustConstInt(shellLimitsSrc, "MAX_CONCURRENCY", shellLimitsRel);
  const maxBackgroundJobs = parseRustConstInt(shellLimitsSrc, "MAX_BACKGROUND_JOBS", shellLimitsRel);

  const defaultCheckpointMaxBytes = parseRustConstInt(
    checkpointStorageSrc,
    "DEFAULT_CHECKPOINT_MAX_BYTES",
    checkpointStorageRel
  );
  const defaultCheckpointMaxMiB =
    defaultCheckpointMaxBytes !== null ? Math.floor(defaultCheckpointMaxBytes / (1024 * 1024)) : null;

  if (
    defaultInlineMaxBytes !== null &&
    maxCompactScreenBytes !== null &&
    defaultInlineMaxBytes !== maxCompactScreenBytes
  ) {
    addError(
      "SSOT_LIMIT_MISMATCH",
      `${coreLimitsRel} DEFAULT_INLINE_MAX_BYTES (${defaultInlineMaxBytes}) != ${shellLimitsRel} MAX_COMPACT_SCREEN_BYTES (${maxCompactScreenBytes})`,
      "Keep code and shell inline screen caps synchronized."
    );
  }

  const codeSpecsMatch = codeToolsSrc.match(/pub\s+const\s+TOOL_SPECS:\s*&\[ToolSpec\]\s*=\s*&\[([\s\S]*?)\];/);
  const codeTools = codeSpecsMatch
    ? [...codeSpecsMatch[1].matchAll(/\bname:\s*"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  if (codeTools.length === 0) {
    addError(
      "SSOT_TOOLS_PARSE",
      `Could not parse TOOL_SPECS tool names from ${codeToolsRel}`,
      `Keep pub const TOOL_SPECS in ${codeToolsRel} or update scripts/check-hygiene.mjs.`
    );
  }

  const shellNamesMatch = shellToolsSrc.match(
    /pub\s+const\s+TOOL_NAMES:\s*\[&str;\s*\d+\]\s*=\s*\[([\s\S]*?)\];/
  );
  const shellTools = shellNamesMatch
    ? [...shellNamesMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  if (shellTools.length === 0) {
    addError(
      "SSOT_TOOLS_PARSE",
      `Could not parse TOOL_NAMES from ${shellToolsRel}`,
      `Keep pub const TOOL_NAMES in ${shellToolsRel} or update scripts/check-hygiene.mjs.`
    );
  }

  const codeEagerMatch = appRegistrySrc.match(/let\s+code\s*=\s*TOOL_SPECS[\s\S]*?default_eager:\s*([\s\S]*?)\n\s*\}\);/);
  const codeEager = codeEagerMatch
    ? [...codeEagerMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  const shellEagerMatch = appRegistrySrc.match(/let\s+shell\s*=\s*TOOL_NAMES[\s\S]*?default_eager:\s*([\s\S]*?)\n\s*\}\);/);
  const shellEager = shellEagerMatch
    ? [...shellEagerMatch[1].matchAll(/"([a-z0-9_]+)"/g)].map((m) => m[1])
    : [];
  if (codeEager.length === 0 || shellEager.length === 0) {
    addError(
      "SSOT_EAGER_PARSE",
      `Could not parse default_eager code/shell tool sets from ${appRegistryRel}`,
      `Keep default_eager declarations in ${appRegistryRel} or update scripts/check-hygiene.mjs.`
    );
  }

  return {
    defaultInlineMaxBytes,
    defaultVerifyMaxChars,
    maxSnapshotBytes,
    defaultPluginPreviewBytes,
    maxCompactScreenBytes,
    foregroundMs,
    maxJobWaitMs,
    maxBatchCommands,
    maxConcurrency,
    maxBackgroundJobs,
    defaultCheckpointMaxMiB,
    codeTools,
    shellTools,
    codeEager,
    shellEager,
  };
}

function checkReachableExitsAndProvenance(ssot) {
  // 5a. Provenance-providing crates must emit compile-time build metadata, and agyrs-app must embed
  //     the Windows longPathAware application manifest via build.rs.
  const requiredBuildEnvs = [
    "AGYRS_BUILD_GIT_SHA",
    "AGYRS_BUILD_GIT_DIRTY",
    "AGYRS_BUILD_PROFILE",
    "AGYRS_BUILD_TARGET",
  ];
  for (const crateRel of ["crates/agyrs-mcp", "crates/agyrs-shell"]) {
    const buildRs = path.join(ROOT, ...crateRel.split("/"), "build.rs");
    if (!fs.existsSync(buildRs)) {
      addError(
        "BUILD_PROVENANCE_MISSING",
        `${crateRel}/build.rs is missing`,
        `Add ${crateRel}/build.rs emitting ${requiredBuildEnvs.join(", ")} for --build-info verification.`
      );
      continue;
    }
    const content = readUtf8(buildRs);
    for (const envKey of requiredBuildEnvs) {
      if (!content.includes(`cargo:rustc-env=${envKey}=`)) {
        addError(
          "BUILD_PROVENANCE_ENV",
          `${crateRel}/build.rs does not emit ${envKey}`,
          `Emit cargo:rustc-env=${envKey}=... in ${crateRel}/build.rs so build provenance stays complete.`
        );
      }
    }
  }
  const appBuildRs = path.join(ROOT, "crates", "agyrs-app", "build.rs");
  const appManifest = path.join(ROOT, "crates", "agyrs-app", "agyrs.exe.manifest");
  if (!fs.existsSync(appBuildRs) || !readUtf8(appBuildRs).includes("agyrs.exe.manifest")) {
    addError(
      "APP_MANIFEST_EMBED_MISSING",
      "crates/agyrs-app/build.rs must embed agyrs.exe.manifest",
      "Keep crates/agyrs-app/build.rs embedding agyrs.exe.manifest into agyrs.exe."
    );
  }
  if (!fs.existsSync(appManifest) || !/<longPathAware\b[^>]*>true<\/longPathAware>/.test(readUtf8(appManifest))) {
    addError(
      "APP_MANIFEST_LONG_PATH",
      "crates/agyrs-app/agyrs.exe.manifest is missing <longPathAware ...>true</longPathAware>",
      "Keep <longPathAware ...>true</longPathAware> in crates/agyrs-app/agyrs.exe.manifest."
    );
  }

  // 5b. Code engine production string literals must never point at CLI-only MCP tools hidden by default.
  const hiddenDiagHintRe =
    /"[^"\n]*\b(?:via|use|call|run)\s+`?(?:doctor|file_locks|port_listeners|wsl_doctor|diff_impact|dep_graph)`?\b[^"\n]*"/i;
  for (const crateName of CODE_ENGINE_CRATES) {
    const srcDir = path.join(ROOT, "crates", crateName, "src");
    for (const rs of walkFiles(srcDir, (_, name) => name.endsWith(".rs"))) {
      if (isTestOnlyRs(rs, srcDir)) continue;
      const rel = toPosix(rs);
      const prodEntries = extractProdEntries(readUtf8(rs));
      for (const { lineNo, rawLine } of prodEntries) {
        const trimmed = rawLine.trim();
        if (trimmed.startsWith("//")) continue;
        if (hiddenDiagHintRe.test(rawLine)) {
          addError(
            "UNREACHABLE_EXIT_HINT",
            `${rel}:${lineNo}: ${trimmed}`,
            "Guide callers to the always-reachable CLI `agyrs <diag> --json` instead of a hidden default MCP diagnostic tool."
          );
        }
      }
    }
  }

  // 5c. Rule templates (AGENTS.windows.md, AGENTS.windows-code.md) must list
  //     every code/shell tool from Rust SSOT with exact eager/lazy partitioning and CLI diag routes.
  const syncPs1Path = path.join(ROOT, "scripts", "sync-plugin.ps1");
  const winRulePath = path.join(ROOT, "plugin", "rules", "AGENTS.windows.md");
  const winCodeRulePath = path.join(ROOT, "plugin", "rules", "AGENTS.windows-code.md");

  const expectedUnifiedTools = [...ssot.codeTools, ...ssot.shellTools];
  const expectedUnifiedEager = [...ssot.codeEager, ...ssot.shellEager];
  const expectedUnifiedLazy = expectedUnifiedTools.filter((t) => !expectedUnifiedEager.includes(t));
  const expectedCodeLazy = ssot.codeTools.filter((t) => !ssot.codeEager.includes(t));

  if (fs.existsSync(winRulePath)) {
    const ruleRaw = readUtf8(winRulePath);
    const mcpIntroLine = splitFileLines(ruleRaw).find((l) => l.includes("single `agyrs` MCP")) ?? "";
    const eagerClause = mcpIntroLine.match(/Eager tools are ([^.]+)\./)?.[1] ?? "";
    const lazyClause = mcpIntroLine.match(/Lazy tools are ([^.]+)\./)?.[1] ?? "";
    const ruleEager = [...eagerClause.matchAll(/`([a-z0-9_]+)`/g)].map((m) => m[1]);
    const ruleLazy = [...lazyClause.matchAll(/`([a-z0-9_]+)`/g)].map((m) => m[1]);

    assertExactStringSet(
      "RULE_EAGER_DRIFT",
      "plugin/rules/AGENTS.windows.md eager tools disagree with Rust SSOT",
      ruleEager,
      expectedUnifiedEager,
      "Keep the `Eager tools are ...` list in plugin/rules/AGENTS.windows.md aligned with crates/agyrs-app/src/registry.rs."
    );
    assertExactStringSet(
      "RULE_TOOL_DRIFT",
      "plugin/rules/AGENTS.windows.md lazy tools disagree with Rust SSOT",
      ruleLazy,
      expectedUnifiedLazy,
      "Keep the `Lazy tools are ...` list in plugin/rules/AGENTS.windows.md aligned with TOOL_SPECS and TOOL_NAMES."
    );

    const codeToolSet = new Set(ssot.codeTools);
    const shellToolSet = new Set(ssot.shellTools);
    for (const [cliOnlyMcp, cliSubcmd] of [
      ["doctor", "doctor"],
      ["wsl_doctor", "wsl-doctor"],
      ["port_listeners", "port-listeners"],
      ["file_locks", "file-locks"],
      ["diff_impact", "diff-impact"],
      ["dep_graph", "dep-graph"],
    ]) {
      if (!shellToolSet.has(cliOnlyMcp) && !codeToolSet.has(cliOnlyMcp)) {
        if (mcpIntroLine.includes(`\`${cliOnlyMcp}\``)) {
          addError(
            "UNREACHABLE_RULE_TOOL",
            `plugin/rules/AGENTS.windows.md advertises CLI-only MCP tool \`${cliOnlyMcp}\``,
            `Route \`${cliOnlyMcp}\` to CLI \`agyrs ${cliSubcmd}\` unless enabled in default MCP tools.`
          );
        }
        if (!ruleRaw.includes(cliSubcmd)) {
          addError(
            "MISSING_CLI_DIAG_ROUTE",
            `plugin/rules/AGENTS.windows.md omits CLI subcommand \`${cliSubcmd}\``,
            `Document CLI \`agyrs ${cliSubcmd}\` in plugin/rules/AGENTS.windows.md.`
          );
        }
      }
    }
  }

  if (fs.existsSync(winCodeRulePath)) {
    const rel = toPosix(winCodeRulePath);
    const codeRuleRaw = readUtf8(winCodeRulePath);
    const introLine =
      splitFileLines(codeRuleRaw).find((l) => l.includes("eager:") && l.includes("lazy:")) ?? "";
    const m = introLine.match(/eager:\s*([^;)]+);\s*lazy:\s*([^)]+)/);
    if (!m) {
      addError(
        "RULE_TOOL_PARSE",
        `${rel} missing "(eager: ...; lazy: ...)" code tool inventory line`,
        `Keep the eager/lazy code tool inventory in ${rel} aligned with crates/agyrs-mcp/src/tools.rs.`
      );
    } else {
      const ruleEager = [...m[1].matchAll(/`([a-z0-9_]+)`/g)].map((x) => x[1]);
      const ruleLazy = [...m[2].matchAll(/`([a-z0-9_]+)`/g)].map((x) => x[1]);
      assertExactStringSet(
        "RULE_EAGER_DRIFT",
        `${rel} eager code tools disagree with Rust SSOT`,
        ruleEager,
        ssot.codeEager,
        `Keep eager tools in ${rel} aligned with crates/agyrs-app/src/registry.rs.`
      );
      assertExactStringSet(
        "RULE_TOOL_DRIFT",
        `${rel} lazy code tools disagree with Rust SSOT`,
        ruleLazy,
        expectedCodeLazy,
        `Keep all code tools from crates/agyrs-mcp/src/tools.rs listed across eager/lazy in ${rel}.`
      );
      for (const cliSubcmd of ["diff-impact", "dep-graph"]) {
        if (!codeRuleRaw.includes(cliSubcmd)) {
          addError(
            "MISSING_CLI_DIAG_ROUTE",
            `${rel} omits CLI subcommand \`${cliSubcmd}\``,
            `Document CLI \`agyrs ${cliSubcmd}\` in ${rel}.`
          );
        }
      }
    }
  }

  // 5d. Plugin MCP templates & installer scripts must match Rust SSOT limits and tool catalogs.
  const winTplPath = path.join(ROOT, "plugin", "mcp_config.template.json");
  if (fs.existsSync(winTplPath)) {
    const tpl = JSON.parse(readUtf8(winTplPath));
    const agyrsSrv = tpl?.mcpServers?.agyrs ?? {};
    const env = agyrsSrv.env ?? {};
    if (ssot.defaultInlineMaxBytes !== null && env.AGYRS_MAX_INLINE_BYTES !== String(ssot.defaultInlineMaxBytes)) {
      addError(
        "TEMPLATE_LIMIT_DRIFT",
        `plugin/mcp_config.template.json AGYRS_MAX_INLINE_BYTES=${JSON.stringify(env.AGYRS_MAX_INLINE_BYTES)} (SSOT ${ssot.defaultInlineMaxBytes})`,
        `Set AGYRS_MAX_INLINE_BYTES to "${ssot.defaultInlineMaxBytes}" in plugin/mcp_config.template.json.`
      );
    }
    if (
      ssot.defaultPluginPreviewBytes !== null &&
      env.AGYRS_SHELL_DEFAULT_PREVIEW_BYTES !== String(ssot.defaultPluginPreviewBytes)
    ) {
      addError(
        "TEMPLATE_LIMIT_DRIFT",
        `plugin/mcp_config.template.json AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=${JSON.stringify(env.AGYRS_SHELL_DEFAULT_PREVIEW_BYTES)} (SSOT ${ssot.defaultPluginPreviewBytes})`,
        `Set AGYRS_SHELL_DEFAULT_PREVIEW_BYTES to "${ssot.defaultPluginPreviewBytes}" in plugin/mcp_config.template.json.`
      );
    }
    if (env.AGYRS_SHELL_SCRUB_ENV !== "1") {
      addError(
        "TEMPLATE_SCRUB_ENV_DRIFT",
        `plugin/mcp_config.template.json AGYRS_SHELL_SCRUB_ENV=${JSON.stringify(env.AGYRS_SHELL_SCRUB_ENV)} (expected "1")`,
        'Keep AGYRS_SHELL_SCRUB_ENV set to "1" by default in plugin/mcp_config.template.json.'
      );
    }
    const tplTools = Object.keys(agyrsSrv.tools ?? {});
    const unifiedSet = new Set(expectedUnifiedTools);
    for (const name of tplTools) {
      if (!unifiedSet.has(name)) {
        addError(
          "TEMPLATE_UNKNOWN_TOOL",
          `plugin/mcp_config.template.json lists unknown tool \`${name}\` in tools`,
          "Keep plugin/mcp_config.template.json tools keys within Rust TOOL_SPECS + TOOL_NAMES."
        );
      }
    }
    const tplEager = Object.entries(agyrsSrv.tools ?? {})
      .filter(([, cfg]) => cfg?.eager === true)
      .map(([name]) => name);
    assertExactStringSet(
      "TEMPLATE_EAGER_DRIFT",
      "plugin/mcp_config.template.json eager tools disagree with Rust SSOT",
      tplEager,
      expectedUnifiedEager,
      "Align plugin/mcp_config.template.json tools.*.eager with crates/agyrs-app/src/registry.rs."
    );
  }

  if (fs.existsSync(syncPs1Path)) {
    const syncRaw = readUtf8(syncPs1Path);
    const toolsMatch = syncRaw.match(/\[string\]\$ShellTools\s*=\s*"([^"]+)"/);
    const eagerMatch = syncRaw.match(/\[string\]\$ShellEagerTools\s*=\s*"([^"]+)"/);
    if (!toolsMatch || !eagerMatch) {
      addError(
        "SYNC_SHELL_TOOLS_PARSE",
        "scripts/sync-plugin.ps1 missing default $ShellTools / $ShellEagerTools parameter",
        "Keep default [string]$ShellTools and [string]$ShellEagerTools literals in scripts/sync-plugin.ps1."
      );
    } else {
      const psShellTools = toolsMatch[1].split(",").map((s) => s.trim()).filter(Boolean);
      const psShellEager = eagerMatch[1]
        .split(",")
        .map((s) => s.trim())
        .filter((s) => s && s.toLowerCase() !== "none");
      assertExactStringSet(
        "SYNC_TOOL_DRIFT",
        "scripts/sync-plugin.ps1 default $ShellTools disagrees with Rust SSOT",
        psShellTools,
        ssot.shellTools,
        "Align [string]$ShellTools in scripts/sync-plugin.ps1 with crates/agyrs-shell/src/shared/tools.rs TOOL_NAMES."
      );
      assertExactStringSet(
        "SYNC_EAGER_DRIFT",
        "scripts/sync-plugin.ps1 default $ShellEagerTools disagrees with Rust SSOT",
        psShellEager,
        ssot.shellEager,
        "Align [string]$ShellEagerTools in scripts/sync-plugin.ps1 with crates/agyrs-app/src/registry.rs."
      );
    }

    const psDefaultCode = parsePsStringArray(syncRaw, "DefaultCodeTools", "scripts/sync-plugin.ps1");
    if (psDefaultCode) {
      assertExactStringSet(
        "SYNC_TOOL_DRIFT",
        "scripts/sync-plugin.ps1 $DefaultCodeTools disagrees with Rust SSOT",
        psDefaultCode,
        ssot.codeTools,
        "Align $DefaultCodeTools in scripts/sync-plugin.ps1 with crates/agyrs-mcp/src/tools.rs TOOL_SPECS."
      );
    }
    const psDefaultCodeEager = parsePsStringArray(syncRaw, "DefaultCodeEagerTools", "scripts/sync-plugin.ps1");
    if (psDefaultCodeEager) {
      assertExactStringSet(
        "SYNC_EAGER_DRIFT",
        "scripts/sync-plugin.ps1 $DefaultCodeEagerTools disagrees with Rust SSOT",
        psDefaultCodeEager,
        ssot.codeEager,
        "Align $DefaultCodeEagerTools in scripts/sync-plugin.ps1 with crates/agyrs-app/src/registry.rs."
      );
    }
    const psDefaultShellEager = parsePsStringArray(syncRaw, "DefaultShellEagerTools", "scripts/sync-plugin.ps1");
    if (psDefaultShellEager) {
      assertExactStringSet(
        "SYNC_EAGER_DRIFT",
        "scripts/sync-plugin.ps1 $DefaultShellEagerTools disagrees with Rust SSOT",
        psDefaultShellEager,
        ssot.shellEager,
        "Align $DefaultShellEagerTools in scripts/sync-plugin.ps1 with crates/agyrs-app/src/registry.rs."
      );
    }
    const psValidShell = parsePsStringArray(syncRaw, "ValidShellTools", "scripts/sync-plugin.ps1");
    if (psValidShell) {
      assertExactStringSet(
        "SYNC_TOOL_DRIFT",
        "scripts/sync-plugin.ps1 $ValidShellTools disagrees with Rust SSOT",
        psValidShell,
        ssot.shellTools,
        "Align $ValidShellTools in scripts/sync-plugin.ps1 with crates/agyrs-shell/src/shared/tools.rs TOOL_NAMES."
      );
    }

    if (ssot.defaultPluginPreviewBytes !== null) {
      const expectedPreview = String(ssot.defaultPluginPreviewBytes);
      const previewAssign = syncRaw.match(/\$envMap\["AGYRS_SHELL_DEFAULT_PREVIEW_BYTES"\]\s*=\s*"(\d+)"/);
      if (!previewAssign || previewAssign[1] !== expectedPreview) {
        addError(
          "SYNC_LIMIT_DRIFT",
          `scripts/sync-plugin.ps1 AGYRS_SHELL_DEFAULT_PREVIEW_BYTES assignment=${previewAssign?.[1] ?? "missing"} (SSOT ${expectedPreview})`,
          `Set $envMap["AGYRS_SHELL_DEFAULT_PREVIEW_BYTES"] = "${expectedPreview}" in scripts/sync-plugin.ps1.`
        );
      }
      for (const [label, re, expectedVal] of [
        ["missing-preview hint", /missing AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=(\d+)/, expectedPreview],
        ["legacy-preview hint", /legacy AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=[^\n]*\(default is now (\d+)\)/, expectedPreview],
        ["legacy-inline hint", /legacy AGYRS_MAX_INLINE_BYTES=[^\n]*\(default is now (\d+)\)/, String(ssot.defaultInlineMaxBytes)],
      ]) {
        const hm = syncRaw.match(re);
        if (!hm || hm[1] !== expectedVal) {
          addError(
            "SYNC_LIMIT_DRIFT",
            `scripts/sync-plugin.ps1 ${label} bytes=${hm?.[1] ?? "missing"} (SSOT ${expectedVal})`,
            `Update ${label} in scripts/sync-plugin.ps1 to ${expectedVal}.`
          );
        }
      }
    }

    if (
      !syncRaw.includes('$envMap["AGYRS_SHELL_SCRUB_ENV"] = "1"') ||
      !syncRaw.includes('$envMap["AGYRS_SHELL_SCRUB_ENV"] = "0"')
    ) {
      addError(
        "SYNC_SCRUB_ENV_DRIFT",
        'scripts/sync-plugin.ps1 must support both enabling ("1") and disabling ("0") AGYRS_SHELL_SCRUB_ENV',
        'Keep both AGYRS_SHELL_SCRUB_ENV="1" (-ScrubEnv) and "0" (-ScrubEnv:$false) branches in scripts/sync-plugin.ps1.'
      );
    }
  }
}

// ---------------------------------------------------------------------------
// 6. Orphan docs/scripts, stale doc patterns, and source-to-skill sync
// ---------------------------------------------------------------------------
function checkDocDriftAndOrphans(ssot) {
  const indexDocs = ["AGENTS.md", "README.md", "README.zh-CN.md", "CONTRIBUTING.md"]
    .map((rel) => path.join(ROOT, rel))
    .filter((p) => fs.existsSync(p));
  const indexCorpus = indexDocs.map((p) => readUtf8(p)).join("\n");

  // 6a. Every evergreen doc under docs/ must be indexed from root AGENTS/README/CONTRIBUTING.
  for (const docFile of walkFiles(path.join(ROOT, "docs"), (_, n) => n.endsWith(".md"))) {
    const rel = toPosix(docFile);
    if (!indexCorpus.includes(rel)) {
      addError(
        "ORPHAN_DOC",
        `${rel} is not indexed in root AGENTS.md / README*.md / CONTRIBUTING.md`,
        "Either index this evergreen doc from AGENTS.md (or README.md), or move one-off records to commit/PR notes and delete the file."
      );
    }
  }

  // 6b. Every non-test script under scripts/ must be referenced outside itself and its paired test.
  const scriptExts = /\.(?:mjs|ps1|sh|bash)$/i;
  const isTestScript = (name) => /\.(?:test|spec)\.[a-z0-9]+$/i.test(name);
  const allScripts = walkFiles(path.join(ROOT, "scripts"), (_, n) => scriptExts.test(n));

  const managedDocFiles = [
    path.join(ROOT, "AGENTS.md"),
    path.join(ROOT, "README.md"),
    path.join(ROOT, "README.zh-CN.md"),
    path.join(ROOT, "CONTRIBUTING.md"),
    path.join(ROOT, "SECURITY.md"),
    path.join(ROOT, "CHANGELOG.md"),
    ...walkFiles(path.join(ROOT, "docs"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(ROOT, "specs"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(ROOT, "plugin"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(ROOT, "skills"), (_, n) => n.endsWith(".md")),
  ].filter((p) => fs.existsSync(p));

  const refSources = [
    ...managedDocFiles,
    ...walkFiles(path.join(ROOT, ".github", "workflows"), (_, n) => /\.ya?ml$/i.test(n)),
    ...walkFiles(path.join(ROOT, "tests"), (_, n) => /\.(?:m?js|ps1|sh)$/i.test(n)),
    ...allScripts.filter((p) => toPosix(p) !== "scripts/check-hygiene.mjs"),
  ];
  const refEntries = refSources.map((p) => ({ rel: toPosix(p), text: readUtf8(p) }));

  for (const scriptFile of allScripts) {
    const base = path.basename(scriptFile);
    if (isTestScript(base)) continue;
    const rel = toPosix(scriptFile);
    const stem = base.replace(scriptExts, "");
    const pairedTestPrefix = `scripts/${stem}.test.`;
    const pairedSpecPrefix = `scripts/${stem}.spec.`;
    const referenced = refEntries.some(
      (src) =>
        src.rel !== rel &&
        !src.rel.startsWith(pairedTestPrefix) &&
        !src.rel.startsWith(pairedSpecPrefix) &&
        src.text.includes(base)
    );
    if (!referenced) {
      addError(
        "ORPHAN_SCRIPT",
        `${rel} is not referenced by any doc, workflow, test suite, or other script`,
        "Document and wire this script into docs/CI, or delete it (along with any paired test) if deprecated."
      );
    }
  }

  // 6c. Ratchet stale command/path patterns out of evergreen docs, SVGs, templates, scripts & issue templates.
  const staleDocTargets = [
    ...managedDocFiles.filter((p) => toPosix(p) !== "CHANGELOG.md"),
    ...walkFiles(path.join(ROOT, "docs", "assets"), (_, n) => /\.svg$/i.test(n)),
    ...walkFiles(path.join(ROOT, "plugin"), (_, n) => /\.json$/i.test(n)),
    ...allScripts.filter((p) => toPosix(p) !== "scripts/check-hygiene.mjs"),
    ...walkFiles(path.join(ROOT, ".github", "ISSUE_TEMPLATE"), (_, n) => /\.ya?ml$/i.test(n)),
  ];
  const stalePatterns = [
    {
      re: /\bcargo\s+test\s+--test\s+(?:architecture|contract_snapshot)\b/,
      fix: "Pass `-p agyrs-shell` (e.g. `cargo test -p agyrs-shell --test architecture`) so the command works from workspace root.",
    },
    {
      re: /\bcargo\s+test(?:\s+-p\s+agyrs-shell)?\s+win32::/,
      fix: "Win32 FFI unit tests live in `agyrs-win32`; use `cargo test -p agyrs-win32`.",
    },
    {
      re: /Windows Shell MCP server \(agyrs-shell\)/,
      fix: "Windows uses the unified `agyrs` MCP service (`Unified Windows MCP server (agyrs)`).",
    },
    {
      re: /(?<![A-Za-z0-9_/-])`src\/win32\/`/,
      fix: "Win32 FFI lives in `crates/agyrs-win32/src/win32/`, not `src/win32/`.",
    },
    {
      re: /diagnostics.*re-enabled on MCP/i,
      fix: "Diagnostics are CLI-only (`agyrs doctor|wsl-doctor|port-listeners|file-locks`); `-ShellTools` only accepts the 7 stateful shell MCP tools.",
    },
    {
      re: /\b(?:agyrs-code|AGENTS\.unix\.md|mcp_config\.unix\.template\.json|install-plugin\.sh|check\.sh|Claude Code|hookSpecificOutput)\b|Unix pipe(?:line)?s|agyrs-shell:\/\/logs\//i,
      fix: "Remove references to retired Unix/macOS cross-platform artifacts (`agyrs-code`, `AGENTS.unix.md`, `install-plugin.sh`, `check.sh`, `Unix pipelines`), retired Claude Code hooks, and removed `agyrs-shell://logs/` resource templates.",
    },
    {
      re: /`(?:wsl_doctor|port_listeners|file_locks)`/,
      only: new Set(["README.md", "README.zh-CN.md"]),
      fix: "Use CLI hyphenated diagnostic subcommand names (`agyrs doctor`, `wsl-doctor`, `port-listeners`, `file-locks`) in README tool tables instead of legacy underscore MCP names.",
    },
    {
      re: /\b(?:syntaxCheck|expectedRev|output_encoding|case_insensitive|timeoutSec|maxChars|wordBoundary|outputMode|caseSensitive|dryRun|bestEffort|showDiff|rollbackOnVerifyFail|verifyTimeoutMs|maxVerifyChars|renameTo|endTarget|exportedOnly|withTests|withCallers|detectCycles|verifyCompact|tailLines|filterRegex)\b|\bverify\.cwd\b/,
      fix: "Use v4 snake_case parameter names (`syntax_check`, `expected_rev`, `encoding`, `case_sensitive`, `verify_cwd`, `timeout_ms`, etc.) instead of retired v3 names.",
    },
  ];

  for (const targetFile of staleDocTargets) {
    const rel = toPosix(targetFile);
    const lines = splitFileLines(readUtf8(targetFile));
    for (let i = 0; i < lines.length; i += 1) {
      const line = lines[i];
      for (const rule of stalePatterns) {
        if (rule.exclude?.has(rel)) continue;
        if (rule.only && !rule.only.has(rel)) continue;
        if (rule.re.test(line)) {
          addError("STALE_DOC_REF", `${rel}:${i + 1}: ${line.trim()}`, rule.fix);
        }
      }
    }
  }

  // 6d. Source-driven sync guard for high-value MCP/CLI features in skills/*/SKILL.md.
  const shellSchemasPath = path.join(ROOT, "crates", "agyrs-shell", "src", "shared", "schemas.rs");
  const codeToolsPath = path.join(ROOT, "crates", "agyrs-mcp", "src", "tools.rs");
  const diffImpactCliPath = path.join(ROOT, "crates", "agyrs-mcp", "src", "cli", "diff_impact.rs");
  const sigImpactPath = path.join(ROOT, "crates", "agyrs-edits", "src", "plan", "sig_impact.rs");
  const skillCache = new Map();
  const readSkill = (rel) => {
    if (!skillCache.has(rel)) {
      const full = path.join(ROOT, ...rel.split("/"));
      skillCache.set(rel, fs.existsSync(full) ? readUtf8(full) : "");
    }
    return skillCache.get(rel);
  };
  const requireSkillFeature = (sourceText, sourceMarker, skillRel, skillToken) => {
    if (!sourceText.includes(sourceMarker)) {
      addError(
        "SKILL_FEATURE_GUARD_STALE",
        `Guard marker \`${sourceMarker}\` no longer exists in source (checked for ${skillRel})`,
        "Update the sourceMarker in scripts/check-hygiene.mjs so this sync guard stays active."
      );
      return;
    }
    if (!readSkill(skillRel).includes(skillToken)) {
      addError(
        "SKILL_FEATURE_DRIFT",
        `${skillRel} omits active feature \`${skillToken}\` (present in source as \`${sourceMarker}\`)`,
        `Document \`${skillToken}\` in ${skillRel} so agent playbooks stay in sync with tool schemas.`
      );
    }
  };

  if (fs.existsSync(shellSchemasPath)) {
    const shellSchemas = readUtf8(shellSchemasPath);
    requireSkillFeature(shellSchemas, '"verify_compact"', "skills/agyrs-shell/SKILL.md", "verify_compact");
    requireSkillFeature(shellSchemas, '"abort_on_error"', "skills/agyrs-shell/SKILL.md", "abort_on_error");
  }
  if (fs.existsSync(codeToolsPath)) {
    const codeTools = readUtf8(codeToolsPath);
    requireSkillFeature(codeTools, '"symbols"', "skills/agyrs-recon/SKILL.md", "symbols");
    requireSkillFeature(codeTools, '"symbols"', "skills/agyrs-cli/SKILL.md", "--symbol");
    requireSkillFeature(codeTools, "flat target+replacement", "skills/agyrs-atomic-refactor/SKILL.md", "shorthand");
    requireSkillFeature(codeTools, '"read_slices"', "skills/agyrs-cli/SKILL.md", "agyrs read");
    requireSkillFeature(codeTools, '"checkpoint"', "skills/agyrs-cli/SKILL.md", "agyrs checkpoint");
    requireSkillFeature(codeTools, '"checkpoint"', "skills/agyrs-atomic-refactor/SKILL.md", "checkpoint");
  }
  if (fs.existsSync(diffImpactCliPath)) {
    const diffImpactCli = readUtf8(diffImpactCliPath);
    requireSkillFeature(diffImpactCli, '"--with-tests"', "skills/agyrs-cli/SKILL.md", "agyrs affected-tests");
  }
  if (fs.existsSync(sigImpactPath)) {
    const sigImpact = readUtf8(sigImpactPath);
    requireSkillFeature(sigImpact, "[api-impact:", "skills/agyrs-atomic-refactor/SKILL.md", "api-impact");
  }

  // 6e. Anchored numeric limit drift checks across skills/ and plugin/rules/ against Rust SSOT.
  const limitChecks = [
    {
      file: "skills/agyrs-cli/SKILL.md",
      re: /Default\s+`(\d+)\s*B`\s+protects context windows/g,
      expected: ssot.defaultInlineMaxBytes,
      constName: "DEFAULT_INLINE_MAX_BYTES",
    },
    {
      file: "skills/agyrs-cli/SKILL.md",
      re: /\(`(\d+)\s*B`\s+cap;\s+`--stable-prefix`/g,
      expected: ssot.maxSnapshotBytes,
      constName: "MAX_SNAPSHOT_BYTES",
    },
    {
      file: "skills/agyrs-atomic-refactor/SKILL.md",
      re: /defaulting to\s+`(\d+)`\s+compacted chars/g,
      expected: ssot.defaultVerifyMaxChars,
      constName: "DEFAULT_VERIFY_MAX_CHARS",
    },
    {
      file: "skills/agyrs-atomic-refactor/SKILL.md",
      re: /Checkpoint journal storage defaults to\s+`(\d+)\s*MiB`/g,
      expected: ssot.defaultCheckpointMaxMiB,
      constName: "DEFAULT_CHECKPOINT_MAX_BYTES (MiB)",
    },
    {
      file: "skills/agyrs-shell/SKILL.md",
      re: /AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=(\d+)/g,
      expected: ssot.defaultPluginPreviewBytes,
      constName: "DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES",
    },
    {
      file: "skills/agyrs-shell/SKILL.md",
      re: /unified plugin default\s+`(\d+)`/g,
      expected: ssot.defaultPluginPreviewBytes,
      constName: "DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES",
    },
    {
      file: "skills/agyrs-shell/SKILL.md",
      re: /`AGYRS_SHELL_DEFAULT_PREVIEW_BYTES`\s*\(`(\d+)\s*B`\s+in the plugin/g,
      expected: ssot.defaultPluginPreviewBytes,
      constName: "DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES",
    },
    {
      file: "skills/agyrs-shell/SKILL.md",
      re: /1024\.\.=(\d+)/g,
      expected: ssot.maxCompactScreenBytes,
      constName: "MAX_COMPACT_SCREEN_BYTES",
    },
    {
      file: "skills/agyrs-shell/SKILL.md",
      re: /`foreground_wait_ms`\s*\(`0`[–-]`(\d+)`\)/g,
      expected: ssot.foregroundMs,
      constName: "FOREGROUND_MS",
    },
    {
      file: "skills/agyrs-shell/SKILL.md",
      re: /combine\s+2[–-](\d+)\s+independent commands/gi,
      expected: ssot.maxBatchCommands,
      constName: "MAX_BATCH_COMMANDS",
    },
    {
      file: "skills/agyrs-shell/SKILL.md",
      re: /`exec_batch`\s*\(1[–-](\d+)\s+`commands\[\]`\)/g,
      expected: ssot.maxBatchCommands,
      constName: "MAX_BATCH_COMMANDS",
    },
    {
      file: "skills/agyrs-shell/SKILL.md",
      re: /independent commands\s*\(up to\s+(\d+)\s+concurrent\)/g,
      expected: ssot.maxConcurrency,
      constName: "MAX_CONCURRENCY",
    },
    {
      file: "skills/agyrs-shell/SKILL.md",
      re: /Explicit background service\s*\(up to\s+(\d+)\s+concurrent\)/g,
      expected: ssot.maxBackgroundJobs,
      constName: "MAX_BACKGROUND_JOBS",
    },
    {
      file: "plugin/rules/AGENTS.windows.md",
      re: /batch\s+2[–-](\d+)\s+checks\s+in\s+lazy\s+`exec_batch`/g,
      expected: ssot.maxBatchCommands,
      constName: "MAX_BATCH_COMMANDS",
    },
    {
      file: "plugin/rules/AGENTS.windows.md",
      re: /`wait_ms:\s*(\d+)`\s+to\s+`job_wait`/g,
      expected: ssot.maxJobWaitMs,
      constName: "MAX_JOB_WAIT_MS",
    },
    {
      file: "plugin/rules/AGENTS.windows.md",
      re: /`>(\d+)s`\s+suites/g,
      expected: ssot.maxJobWaitMs !== null ? Math.floor(ssot.maxJobWaitMs / 1000) : null,
      constName: "MAX_JOB_WAIT_MS / 1000",
    },
  ];

  for (const check of limitChecks) {
    if (check.expected === null) continue;
    const text = readSkill(check.file);
    const matches = [...text.matchAll(check.re)];
    if (matches.length === 0) {
      addError(
        "LIMIT_GUARD_STALE",
        `${check.file}: anchored limit pattern ${check.re} for ${check.constName} matched 0 times`,
        `Update the limit prose in ${check.file} or adjust the anchored regex in scripts/check-hygiene.mjs.`
      );
      continue;
    }
    for (const m of matches) {
      const actual = Number(m[1]);
      if (actual !== check.expected) {
        const lineNo = text.slice(0, m.index).split("\n").length;
        addError(
          "LIMIT_DOC_DRIFT",
          `${check.file}:${lineNo}: documented ${actual} disagrees with Rust SSOT ${check.constName}=${check.expected} (${m[0]})`,
          `Update ${check.file}:${lineNo} to ${check.expected} (matching Rust SSOT ${check.constName}).`
        );
      }
    }
  }
}

function checkUtf8NoBomAndLf() {
  const targetExts = new Set([
    ".rs",
    ".md",
    ".mjs",
    ".js",
    ".ts",
    ".toml",
    ".yml",
    ".yaml",
    ".json",
    ".sh",
    ".py",
  ]);
  const isTarget = (_, name) => targetExts.has(path.extname(name).toLowerCase());
  const candidateFiles = [];

  for (const ent of fs.readdirSync(ROOT, { withFileTypes: true })) {
    if (ent.isFile() && isTarget(path.join(ROOT, ent.name), ent.name)) {
      candidateFiles.push(path.join(ROOT, ent.name));
    }
  }
  for (const dirName of ["crates", "scripts", "specs", "docs", "plugin", "skills", "tests", ".github"]) {
    candidateFiles.push(...walkFiles(path.join(ROOT, dirName), isTarget));
  }

  for (const file of candidateFiles) {
    const rel = toPosix(file);
    const buf = fs.readFileSync(file);
    if (buf.length >= 3 && buf[0] === 0xef && buf[1] === 0xbb && buf[2] === 0xbf) {
      addError(
        "UTF8_BOM",
        rel,
        "Save this file as UTF-8 without BOM."
      );
    }
    if (buf.includes(Buffer.from("\r\n"))) {
      addError(
        "CRLF_EOL",
        rel,
        "Convert line endings from CRLF to LF."
      );
    }
  }
}

const rootCargo = readUtf8(path.join(ROOT, "Cargo.toml"));
const members = parseWorkspaceMembers(rootCargo);
const rustSsot = loadRustSsot();
checkDocsAndManifests(members);
checkMarkdownLinksAndSpecs();
checkCratesAndRustHygiene(members);
checkWindowsScripts();
checkUtf8NoBomAndLf();
checkReachableExitsAndProvenance(rustSsot);
checkDocDriftAndOrphans(rustSsot);
checkStaleExemptions();

if (errors.length > 0) {
  console.error(`agyrs hygiene check FAILED (${errors.length} issue(s)):\n`);
  for (const err of errors) {
    console.error(err + "\n");
  }
  process.exit(1);
}

const activeExemptions = Object.values(BASELINE_EXEMPTIONS).reduce(
  (sum, arr) => sum + arr.length,
  0
);
console.log(
  `agyrs hygiene check PASSED (crates=${members.length}, active_baseline_exemptions=${activeExemptions}).`
);
