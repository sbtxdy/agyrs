//! Root and per-subcommand CLI help text.

use crate::tools::TOOL_SPECS;
use std::sync::OnceLock;

fn code_tool_names() -> Vec<&'static str> {
    TOOL_SPECS.iter().map(|spec| spec.name).collect()
}

pub fn root_help_text_for_tools(tool_names: &[&str]) -> String {
    let tools_csv = tool_names.join(",");
    format!(
        "agyrs {} — Windows unified MCP, code tools and terminal\n\
         \n\
         Usage:\n\
           agyrs [MCP_OPTIONS]                                      Start unified MCP stdio server\n\
           agyrs mcp [MCP_OPTIONS]                                  Start unified MCP stdio server explicitly\n\
           agyrs session-start                                      SessionStart hook (JSON stdin)\n\
           agyrs hook-codex [EVENT]                                 Codex lifecycle hook (JSON stdin)\n\
           agyrs hook-pre-tool                                      PreToolUse read-only guard & snapshot hook (JSON stdin)\n\
           agyrs hook-post-tool                                     PostToolUse cache-invalidation, checkpoint & notice hook (JSON stdin)\n\
           agyrs hook-pre-invocation                                PreInvocation notice & git-drift hook (JSON stdin)\n\
           agyrs snapshot [DIR] [OPTIONS]                           Fast bounded workspace briefing\n\
           agyrs analyze [OPTIONS] [ACTION] [PATHS...]              Unified 9-action AST/LSP analysis\n\
           agyrs search [OPTIONS] [PATTERN]                         In-process text, path, Git and AST search\n\
           agyrs checkpoint [OPTIONS] <ACTION>                      Inspect or undo session edits\n\
           agyrs changes [OPTIONS]                                  Read changes without running verification\n\
           agyrs affected-tests [--base REF] [--staged] [PATHS...]  Suggest narrowly scoped tests\n\
           agyrs read [OPTIONS] <SLICES...>                         Read files, lines or symbols with edit revs\n\
           agyrs outline [OPTIONS] [PATHS...]                       Tree-sitter + lightweight AST outlines\n\
           agyrs apply [OPTIONS]                                    Atomic single- or multi-file CAS edits\n\
           agyrs rename-symbol [OPTIONS] <PATH> <NEW_NAME>          Semantic cross-file rename via lazy LSP + CAS\n\
           agyrs inspect --symbol NAME | --path FILE --line N       Definition, type, implementations, callers and tests\n\
           agyrs trace SYMBOL [--to SYMBOL]                         Static call graph; opt in to semantic evidence\n\
           agyrs verify-delta [--checkpoint LABEL]                  Compare recorded runs without executing commands\n\
           agyrs code-actions --path FILE --line N | --symbol NAME  Preview or apply a bound LSP quick fix\n\
           agyrs diagnostics [OPTIONS] [PATHS...]                   LSP diagnostics (defaults to Git dirty files)\n\
           agyrs semantic-refs [OPTIONS] <PATH> [SYMBOL]            LSP semantic references (AST fallback)\n\
           agyrs lsp [status|warmup|restart|stop] [LANG]            Inspect or control lazy LSP servers\n\
           agyrs verify [OPTIONS] [--] <COMMAND...>                 Run command with noise-compacted output\n\
           agyrs diff-impact [OPTIONS] [PATHS...]                   AST-level git diff & caller blast radius\n\
           agyrs dep-graph [OPTIONS] <PATHS...>                     Static import/reverse-dep graph & cycles\n\
           agyrs refs [OPTIONS] <SYMBOL> [PATHS...]                 Zero-LSP definitions & import-ranked references\n\
           agyrs repo-map [OPTIONS] [PATHS...]                      PageRank-ranked repository AST skeleton map\n\
           agyrs pack [OPTIONS] [PATHS...]                          Pack filtered files & deps with token stats\n\
           agyrs exec --command <CMD> | --program EXE | --stdin-json | <JSON|->  Run shell or native argv\n\
           agyrs doctor | port-listeners | file-locks               Read-only Windows host diagnostics (--json)\n\
           agyrs audit [OPTIONS]                                    Query or inspect local execution audit logs\n\
           agyrs reload [OPTIONS]                                   Hot-reload an active --hot-reload MCP supervisor\n\
           agyrs schema [TOOL|--skills] [--host HOST] [--pretty]    Print MCP tool schemas or rendered skills\n\
           agyrs --build-info                                       Print compile-time build provenance JSON\n\
           agyrs help [SUBCOMMAND]                                  Show help for a subcommand\n\
         \n\
         MCP server options:\n\
           --profile all|code|code+verify|shell  --tools CSV  --eager-tools CSV|none  --read-only\n\
           --read-only-dir DIR  --writable-dir DIR  --workspace DIR  --ipc  --hot-reload\n\
           Available --tools: {tools_csv}\n\
         \n\
         Exit codes:\n\
           0  Success (result on stdout)\n\
           1  Tool/business failure (diagnostics on stderr)\n\
           2  CLI usage, argument, or JSON input error (details on stderr)",
        env!("CARGO_PKG_VERSION")
    )
}

pub fn root_help_text() -> String {
    root_help_text_for_tools(&code_tool_names())
}

pub fn mcp_help_text_for_tools(tool_names: &[&str]) -> String {
    let tools_csv = tool_names.join(",");
    format!(
        "Usage: agyrs mcp [--profile all|code|code+verify|shell] [--tools CSV] [--eager-tools CSV|none] [--read-only] [--read-only-dir DIR] [--writable-dir DIR] [--workspace DIR] [--ipc] [--hot-reload]\n\
         \n\
         Runs the unified Windows MCP JSON-RPC stdio server (NDJSON + Content-Length framing).\n\
         Supports both MCP 2026-07-28 (`server/discover`) and 2025-era (`initialize`) clients.\n\
         Equivalent to invoking `agyrs` with no subcommand.\n\
         AGYRS_HOST_PROFILE=codex|antigravity|generic overrides client detection for output and eager defaults, not permissions.\n\
         AGYRS_MAX_INLINE_BYTES overrides the host budget (Codex 16384, Antigravity 10200, generic 9800).\n\
         \n\
         Options:\n\
           --profile <MODE>         all (default) | code | code+verify (comparison only) | shell\n\
           --tools <CSV>            Comma-separated subset of MCP tools to expose:\n\
                                    {tools_csv}\n\
           --eager-tools <CSV|none> Comma-separated subset of eager tools (or `none`)\n\
           --read-only              Expose only read-only tools (annotations.readOnlyHint == true)\n\
           --read-only-dir <DIR>    Forbid apply_edits mutations under DIR (repeatable; or set AGYRS_READ_ONLY_DIRS)\n\
           --writable-dir <DIR>     Allow edits under an additional existing directory (repeatable; or set AGYRS_WRITABLE_DIRS)\n\
           --workspace <DIR>        Default workspace root directory (or set AGYRS_WORKSPACE; avoids roots/list)\n\
           --ipc                    Enable optional local session IPC so CLI calls can reuse the warm index (or set AGYRS_SESSION_IPC=1)\n\
           --hot-reload             Run a thin stdio supervisor supporting zero-disconnect worker hot-reloads\n\
           -h, --help               Show this help"
    )
}

pub fn subcommand_help_text(subcmd: &str) -> Option<&'static str> {
    static MCP_HELP: OnceLock<String> = OnceLock::new();
    static ANALYZE_HELP: OnceLock<String> = OnceLock::new();
    match subcmd {
        "mcp" => Some(
            MCP_HELP
                .get_or_init(|| mcp_help_text_for_tools(&code_tool_names()))
                .as_str(),
        ),
        "session-start" => Some(
            "Usage: agyrs session-start\n\
             \n\
             Reads SessionStart hook JSON from stdin and writes fail-open Antigravity (`injectSteps`) JSON to stdout.",
        ),
        "hook-codex" => Some(
            "Usage: agyrs hook-codex [EVENT]\n\
             Reads a Codex SessionStart, UserPromptSubmit, PreToolUse or PostToolUse event from stdin.\n\
             Pass the registered EVENT to identify the phase even if stdin is truncated.\n\
             Records one apply_patch transaction per workspace root; returns Codex hook JSON.",
        ),
        "hook-pre-tool" => Some(
            "Usage: agyrs hook-pre-tool\n\
             \n\
             Reads PreToolUse hook JSON from stdin, enforces read-only directory policies, and captures\n\
             pre-edit snapshots into PLUGIN_DATA. Writes `{\"decision\":\"allow\"}` or `{\"decision\":\"deny\",\"reason\":...}`.\n\
             \n\
             Options:\n\
               -h, --help               Show this help",
        ),
        "hook-post-tool" => Some(
            "Usage: agyrs hook-post-tool\n\
             \n\
             Reads PostToolUse hook JSON from stdin, invalidates modified file caches in a resident\n\
             `agyrs mcp --ipc` session, commits pending external checkpoints, and queues AST notices.\n\
             Writes `{}` to stdout and fails open on errors.\n\
             \n\
             Options:\n\
               -h, --help               Show this help",
        ),
        "hook-pre-invocation" => Some(
            "Usage: agyrs hook-pre-invocation\n\
             \n\
             Reads PreInvocation hook JSON from stdin, delivers pending hook notices, and checks\n\
             git drift on invocationNum=0. Writes `{}` or `injectSteps` JSON to stdout.\n\
             \n\
             Options:\n\
               -h, --help               Show this help",
        ),
        "analyze" => Some(ANALYZE_HELP.get_or_init(|| {
            "Usage: agyrs analyze --action <ACTION> [OPTIONS] [PATHS...]\n\
                    agyrs analyze --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Unified static code and LSP analysis:\n\
               <ACTIONS>\n\
             \n\
             Options:\n\
               --action <ACTION>        Analysis action (or pass as first positional argument)\n\
               --query <TEXT>           Task keywords (task_context); omit query and symbol for module map\n\
               --since-rev <REV>        Show changed task_context sections since view_rev\n\
               -p, --path <PATH>        Target file or directory scope (repeatable; or positional [PATHS...])\n\
               --line <N>               1-based line number (semantic_refs)\n\
               --character <N>          0-based UTF-16 character column (semantic_refs)\n\
               --include-declaration[=bool] Include declaration in semantic_refs (default: true)\n\
               --severity <LEVEL>       Min diagnostic severity: error|warning|info|hint (diagnostics)\n\
               --base <REF>             Git ref or range (diff_impact/affected_tests/repo_map/pack_context)\n\
               --staged, --cached       Inspect staged index changes\n\
               --with-callers[=bool]    Include cross-file caller blast radius (diff_impact)\n\
               --no-callers             Skip cross-file caller scan\n\
               --with-tests[=bool]      Suggest affected tests (diff_impact)\n\
               --history-impact[=bool]   Include recent co-changed tests (affected_tests)\n\
               --max-callers <N>        Max callers per impacted symbol (1..=30, default: 8)\n\
               -d, --direction <DIR>    both (default) | deps | rdeps (dep_graph)\n\
               --depth <N>              Dependency expansion hops (1..=5, default: 1)\n\
               --cycles[=bool]          Run Tarjan SCC cycle detection (dep_graph)\n\
               --no-cycles              Disable cycle detection\n\
               --external[=bool]        Include external package imports (dep_graph)\n\
               --exclude-tests[=bool]   Skip conventional test files\n\
               --symbol <SYMBOL>        Pre-edit impact (task_context) or target (symbol_refs/semantic_refs)\n\
               --def-file <FILE>        Pin a definition (task_context/symbol_refs)\n\
               --imports[=bool]         Include import lines (symbol_refs)\n\
               --no-imports             Hide import-only lines\n\
               --max-results <N>        Max hits (1..=200; symbol_refs: 40, semantic_refs/diagnostics: 60)\n\
               --focus <PATH>           PageRank seed file or directory (repeatable; repo_map)\n\
               --diff[=bool]            Seed from git diff (repo_map/pack_context)\n\
               -m, --mode <MODE>        auto | signatures | names (repo_map)\n\
               --max-files <N>          Max files to render (1..=200)\n\
               --exported-only[=bool]   Prefer exported symbols only (repo_map)\n\
               --all-symbols            Include non-exported symbols\n\
               --include <GLOB>         Include glob filter (repeatable; pack_context)\n\
               --exclude <GLOB>         Exclude glob filter (repeatable; pack_context)\n\
               --from-deps[=<N>]        Expand dependency closure by N hops (1..=5, pack_context)\n\
               --include-rdeps[=bool]   Also expand reverse dependents (pack_context)\n\
               --compress <MODE>        none | deps | skeleton (pack_context)\n\
               --line-numbers[=bool]    Prefix packed lines with numbers (pack_context)\n\
               --no-line-numbers        Omit line numbers\n\
               --cwd <DIR>              Repository root (default: current dir)\n\
               --max-chars <N>          Character budget within max-bytes\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Timeout budget in seconds (1..=600, default: 150)\n\
               --json-file <FILE>       Read JSON payload ({action,...}) from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help".replace("<ACTIONS>", &crate::tools::ANALYZE_ACTIONS.join(" | "))
        })),
        "snapshot" => Some(
            "Usage: agyrs snapshot [DIR] [OPTIONS]\n\
             \n\
             Produces a bounded workspace summary (manifests, docs, 2-level tree, and optional Git status/commits).\n\
             \n\
             Options:\n\
               --cwd <DIR>              Target directory (alias for positional [DIR], default: current dir)\n\
               --max-bytes <N>          UTF-8 byte ceiling (128..=65536, default: 3600)\n\
               --git-timeout-ms <MS>    Git command timeout in ms (50..=30000, default: 1500)\n\
               --stable-prefix          Omit volatile Git section for byte-identical KV-cache prefixes\n\
               -h, --help               Show this help",
        ),
        "outline" => Some(
            "Usage: agyrs outline [OPTIONS] <PATHS...>\n\
                    agyrs outline --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Extracts symbol/section outlines for 1..=40 file or directory paths (dirs auto-expand up to 200 files;\n\
             19 Tree-sitter + 14 lightweight formats, including PowerShell .ps1 and .psm1).\n\
             \n\
             Options:\n\
               --cwd <DIR>              Base directory for relative paths (default: current dir)\n\
               --view <VIEW>            Output view: auto (default: standard for files, names for dirs) | names | standard\n\
               -k, --kinds <KINDS>      Filter by comma-separated symbol kinds (alias: --type; e.g. struct,enum,fn,method)\n\
                                        callable includes functions and methods. Use param for PowerShell parameters.\n\
               -f, --filter <STR>       Filter by name/detail, Parent.member/Parent::member, or /regex/\n\
               -s, --symbol <NAMES>     Exact symbol filter (repeatable/CSV; supports Parent::member; mutually exclusive with --filter)\n\
               -e, --exported           Show exported/public symbols only\n\
               --no-exported            Include private/internal symbols (overrides directory exported default)\n\
               --signatures             API skeleton mode: docs, declaration signatures, and compact type fields\n\
               --encoding <ENC>         auto | utf-8 | utf-16le | utf-16be | gb18030 | gbk\n\
               --max-chars <N>          Character budget within max-bytes\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --json-file <FILE>       Read JSON object {paths,...} or string array from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "changes" => Some(
            "Usage: agyrs changes [--target LABEL] [--session-id ID] [--cwd DIR]\n\
             Read task evidence from a resident `agyrs mcp --ipc` session. Never runs commands.\n\
             --target LABEL           Checkpoint label, transaction ID, last or initial (default)\n\
             --result-offset N        Next row from cursor.arguments\n\
             --expected-rev REV       Evidence revision from the same cursor\n\
             --resume                 Brief handoff with a full-detail cursor\n\
             --session-id ID          Optional checkpoint session scope ID\n\
             --cwd DIR                Workspace root (default: current dir)\n\
             --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
             --json-stdin             Read JSON object from stdin\n\
             --json-file <FILE>       Read JSON object from file\n\
             --no-ipc                 Disable IPC (no local fallback)\n\
             -h, --help               Show this help",
        ),
        "checkpoint" => Some(
            "Usage: agyrs checkpoint [OPTIONS] mark LABEL | list | diff TARGET [--path FILE]... | rollback TARGET [--path FILE]... [--dry-run | --plan-rev REV] [--force]\n\
             \n\
             Inspects or undoes edits recorded in a resident `agyrs mcp --ipc` session.\n\
             TARGET is a transaction ID, checkpoint label, or `last` (exclusive baseline; rollback restores changes after TARGET).\n\
             Journal budget defaults to 128 MiB (AGYRS_CHECKPOINT_MAX_BYTES, 16 MiB..=1 GiB).\n\
             \n\
             Options:\n\
               --cwd <DIR>              Workspace root (default: current dir)\n\
               --path <FILE>            Limit diff or rollback to specific path(s) (repeatable)\n\
               --dry-run                Preview rollback without modifying disk\n\
               --plan-rev <REV>         Require the transaction, paths, bytes and force option from that preview\n\
               --force                  Overwrite manual changes on rollback\n\
               --session-id <ID>        Optional checkpoint session scope ID\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --json-file <FILE>       Read checkpoint action JSON object from file\n\
               --json-stdin             Read checkpoint action JSON payload from stdin\n\
               --no-ipc                 Disable resident MCP session IPC (checkpoint has no local fallback; fails immediately)\n\
               -h, --help               Show this help",
        ),
        "affected-tests" => Some(
            "Usage: agyrs affected-tests [OPTIONS] [PATHS...]\n\
                    agyrs affected-tests --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Suggests the narrowest executable test commands for changed or explicit paths.\n\
             Explicit paths work without Git; with --base or --staged, scope the Git diff to PATHS.\n\
             Run suggested commands from the workspace root.\n\
             \n\
             Options:\n\
               --history-impact[=bool]   Add co-changes from up to 12 matching non-merge commits\n\
               --base <REF>             Git ref or range: ref, a..b, a...b, or main...WORKTREE\n\
               --staged, --cached       Inspect staged index changes instead of worktree\n\
               --cwd <DIR>              Repository root (default: current dir)\n\
               --max-chars <N>          Character budget within max-bytes\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Timeout budget in seconds (1..=600, default: 150)\n\
               --json-file <FILE>       Read JSON payload from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "read" => Some(
            "Usage: agyrs read [OPTIONS] <SLICES...>\n\
                    agyrs read --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Reads files, line ranges, hits, or exact AST symbols with edit revs.\n\
             \n\
             Slice locators:\n\
               path                     Read from line 1\n\
               path:42                  Read around line 42 (default radius 8)\n\
               path:42~8                Read around line 42 with explicit radius 8\n\
               path:10-                 Resume reading from line 10\n\
               path:10-40               Read inclusive line range 10..=40\n\
               path::Symbol             Read exact symbol (or path::Parent::member)\n\
               path::Symbol~N           Read exact symbol with N lines of surrounding context\n\
               path::::TopSym           Select top-level symbol unambiguously when nested methods share the name\n\
             \n\
             Options:\n\
               --cwd <DIR>              Workspace root (default: current dir)\n\
               --kind <KIND>            Filter positional symbol slices by kind\n\
               --since-rev <REV>        Changed functions since resident read (one plain path)\n\
               --dedup[=bool]           Skip previously delivered ranges at the same revision in this session\n\
               --session-id <ID>        Scope resident read history\n\
               -C, --context <N>        Default context lines around symbol slices (0..=200)\n\
               --encoding <ENC>         auto | utf-8 | utf-16le | utf-16be | gb18030 | gbk\n\
               --skeleton-fallback      Return AST skeleton instead of truncated head when exceeding budget\n\
               --max-chars <N>          Character budget within max-bytes (minimum: 64)\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Timeout budget in seconds (1..=600, default: 150)\n\
               --json-file <FILE>       Read JSON payload ({slices,...} or array) from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "search" => Some(
            "Usage: agyrs search [OPTIONS] <PATTERN>\n\
                    agyrs search --fuzzy [OPTIONS] <NAME_OR_PATH_TERMS...>\n\
                    agyrs search -t git [OPTIONS] [--] <GIT_SUBCOMMAND...>\n\
                    agyrs search --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Search text, paths, read-only Git, symbols or Tree-sitter patterns. Supports 1..=20 parallel queries via JSON.\n\
             Replay search cursor.arguments as JSON with result_offset and expected_rev.\n\
             For `-t git`, place options before <GIT_SUBCOMMAND> (or pass `--` to forward everything verbatim;\n\
             trailing `--cwd`/`--max-chars`/`--max-bytes`/`--timeout`/`--no-ipc` before `--` are also accepted).\n\
             \n\
             Options:\n\
               --fuzzy                  Rank paths by basename, contiguous text and word initials (top 5, MCP fuzzy defaults to 10).\n\
                                        Supports --path, --max-results, --max-depth and --include-ignored.\n\
               -t, --type <KIND>        text (default) | regex | glob | git | fuzzy | symbol (name, path, docs) | ast\n\
               --language <LANG>        Required for ast (rs/js/ts/tsx/py/go/c/cpp/cs/ps1/java/bash).\n\
                                        'pair($X,$X)' matches equal nodes, $_ any node, $$$ARGS a list. Half-open UTF-8 bytes on LF text.\n\
               -p, --path <PATH>        Restrict search to file or subdirectory\n\
               -g, --glob <EXPR>        Glob filter (repeatable; supports !exclusions)\n\
               --kind <KIND>            Glob entry kind: file (default) | directory | all\n\
               --max-depth <N>          Max directory traversal depth (1..=32)\n\
               --file-type <TYPE>       Language/file type shorthand (e.g. rs, ts, py, md)\n\
               -m, --mode <MODE>        content (default) | files_with_matches | count | summary\n\
               --sort <BY>              path (default) | mtime\n\
               -i, --ignore-case        Case-insensitive matching (default for glob)\n\
               -s, --case-sensitive     Case-sensitive matching (default for text/regex)\n\
               -U, --multiline          Enable multiline matching\n\
               -C, --context <N>        Context lines around matches (0..=20)\n\
               --max-results <N>        Max matches/files per query (1..=200, default: 40)\n\
               --max-line-chars <N>     Max chars per displayed line (80..=2000)\n\
               --include-ignored        Search ignored directories (dist/build/target/.gitignore)\n\
               --with-stats             Include line counts and sizes on glob queries\n\
               --encoding <ENC>         auto | utf-8 | utf-16le | utf-16be | gb18030 | gbk\n\
               -w, --word               Whole ASCII identifier matching (text and regex)\n\
               --enclosing              Annotate AST enclosing symbols and def/ref counts\n\
               --role <ROLE>            Filter AST enclosing role: all (default) | def | ref\n\
               --definition-body        Include short definitions and their edit revision\n\
               --exclude-tests          Skip conventional test files (inline tests remain)\n\
               --no-comments            Exclude matches inside AST comments\n\
               --no-strings             Exclude matches inside AST string literals\n\
               --code-only              Shorthand for --no-comments --no-strings\n\
               --cwd <DIR>              Workspace root (default: current dir)\n\
               --max-chars <N>          Character budget within max-bytes\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Query timeout budget in seconds (1..=600, default: 150)\n\
               --json-file <FILE>       Read batch JSON ({queries,...} or query array/object) from file\n\
               --json-stdin             Read batch JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "apply" => Some(
            "Usage: agyrs apply --json-file <FILE> [OPTIONS]\n\
                    agyrs apply --json-stdin [OPTIONS] < patch.json\n\
                    agyrs apply --json-b64 <BASE64> [OPTIONS]\n\
                    agyrs apply --path <FILE> --target <TEXT> --replacement <TEXT> [OPTIONS]\n\
             \n\
             Applies 1..=100 file edits in a two-phase atomic CAS transaction with reverse rollback.\n\
             Accepts full {edits,...} JSON object or a bare edits array [...].\n\
             For create with overwrite:true, a truncation placeholder and a drop of at least half the lines in a file of 60+ lines block the edit.\n\
             Use hunks for partial edits. Set allow_truncation:true on that JSON edit for an intentional full replacement.\n\
             Each entry accepts expected_rev from read/apply. A single-file diff in patch (prefer count-free @@ or @@ <anchor>, optional ignore_indentation) replaces hunks[].\n\
             Single-hunk entries may flatten {path,target,replacement,...} in place of hunks[].\n\
             All hunks match against original file content; regex replacements support $1 and \\1.\n\
             Hunk modes: end_target replaces a whole-line range; insert=before|after inserts whole lines.\n\
             JSON edits[].ast: language, pattern and replacement ($X). Requires expected_rev, strict syntax, no format/best_effort.\n\
             ast.expected_matches checks total hits before ast.match_id selects one hit. Omit match_id to edit all disjoint hits.\n\
             symbol_edits[] accepts replace_symbol/insert_symbol/delete_symbol with the same replacement and insert options.\n\
             config_path selects an existing JSON/JSONC/TOML value by JSON Pointer. Supply a replacement literal in that format.\n\
             A unique exact literal replacement may auto-shift a missed line window by up to 50 lines.\n\
             For literal option names use the equals form, e.g. --target=--help or --replacement=--dry-run.\n\
             Writes and verify_cwd default to the workspace and configured writable directories.\n\
             \n\
             Options:\n\
               --json-file <FILE>       Read edit payload JSON from file\n\
               --json-stdin             Read edit payload JSON from stdin (auto-used when stdin is piped)\n\
               --json-b64 <BASE64>      Read UTF-8 JSON from standard padded base64\n\
               --path <FILE>            File for a single literal edit\n\
               --target <TEXT>          Literal text to locate in the file\n\
               --replacement <TEXT>     Replacement text (use --replacement= for empty)\n\
               --cwd <DIR>              Override workspace root (default: JSON cwd or current dir)\n\
               --dry-run                Validate and plan without modifying disk\n\
               --plan-id <ID>           Commit the same atomic edits/options using the dry-run digest\n\
               --preview-format         With --dry-run --format, execute formatter to bind final bytes\n\
               --auto-mark              Mark first-write before the first resident write in this session\n\
               --best-effort            Commit valid files even if others fail\n\
               --show-diff              Include compact unified diff in output\n\
               --format                 Run project formatter on planned writes before commit\n\
               --session-id <ID>        Optional checkpoint session scope ID\n\
               --syntax-check <MODE>    Pre-commit AST syntax check: warn (default) | strict | off\n\
               --no-syntax-check        Shorthand for --syntax-check off\n\
               --rollback-on-verify-fail Atomically roll back edits if inline --verify fails\n\
               --strict-rev             Reject stale expected_rev and keep literal edits inside the requested line range\n\
               --verify <CMD>           Run post-commit verify command (exit 0 once edits commit; check PASS/FAIL)\n\
               --verify-record          Record synchronous verify for verify-delta\n\
               --verify-cwd <DIR>       Working directory for --verify (requires --verify; confined to --cwd / writable dirs)\n\
               --verify-shell <SHELL>   Verify using bash, pwsh, or python\n\
               --verify-foreground-wait-ms <MS> Return job_id after this wait with resident job_wait and rollback off\n\
               --verify-timeout-ms <MS> Inline verify timeout in ms (1000..=150000, default: 60000)\n\
               --max-verify-chars <N>   Max chars reserved for verify output\n\
               --read-only-dir <DIR>    Forbid edits under DIR (repeatable; or set AGYRS_READ_ONLY_DIRS)\n\
               --writable-dir <DIR>     Allow edits under an additional existing directory (repeatable; or set AGYRS_WRITABLE_DIRS)\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "verify-delta" => Some(
            "Usage: agyrs verify-delta [--cwd DIR] [--session-id ID] [--checkpoint LABEL|TX] [--baseline ID] [--current-id ID] [--json] [--no-ipc]\n\
             Compares the latest recorded run with a prior matching run. No command execution.\n\
             Produce records with authorized verify --record or apply --verify CMD --verify-record.",
        ),
        "verify" => Some(
            "Usage: agyrs verify [OPTIONS] [--] <COMMAND...>\n\
             \n\
             Executes a shell command with CI=1 NO_COLOR=1 (Git Bash on Windows), captures up to 8 MiB,\n\
             folds noisy passing build output, and extracts failing lines within a strict byte budget.\n\
             Returns exit 0 on PASS, exit 1 on FAIL/TIMEOUT/ERROR.\n\
             \n\
             Options (must appear before <COMMAND>):\n\
               --record                 Record fingerprints for verify-delta\n\
               --no-ipc                 Skip resident session lookup for --record\n\
               --session-id <ID>        Scope --record to this checkpoint session\n\
               --cwd <DIR>              Working directory (default: current dir)\n\
               -t, --timeout <SEC>      Timeout in seconds (1..=3600, default: 60)\n\
               --max-chars <N>          Max compacted output chars (300..=1048576, default: 6000)\n\
               --max-bytes <N>          UTF-8 byte ceiling (256..=1048576, default: 9800 / env)\n\
               -h, --help               Show this help",
        ),
        "diff-impact" => Some(
            "Usage: agyrs diff-impact [OPTIONS] [PATHS...]\n\
                    agyrs diff-impact --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Summarizes git diff at AST symbol level (added/removed/modified, [SIG CHANGED]) and\n\
             scans cross-file callers for signature changes or removed symbols.\n\
             \n\
             Options:\n\
               --base <REF>             Git ref or range: ref, a..b, a...b, or main...WORKTREE\n\
                                        Omit --base to compare HEAD with the working tree (equivalent to --base HEAD when HEAD exists).\n\
               --staged, --cached       Inspect staged index changes instead of worktree\n\
               --with-callers           Include cross-file caller blast radius (default)\n\
               --with-tests             Suggest commands for affected tests (default off)\n\
               --no-callers             Skip cross-file caller scan\n\
               --max-callers <N>        Max callers per impacted symbol (1..=30, default: 8)\n\
               --cwd <DIR>              Repository root (default: current dir)\n\
               --max-chars <N>          Character budget within max-bytes\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Timeout budget in seconds (1..=600, default: 150)\n\
               --json-file <FILE>       Read JSON payload from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "dep-graph" => Some(
            "Usage: agyrs dep-graph [OPTIONS] <PATHS...>\n\
                    agyrs dep-graph --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Builds zero-LSP static import/reverse-dependency graphs and detects circular dependencies.\n\
             \n\
             Options:\n\
               -d, --direction <DIR>    both (default) | deps | rdeps\n\
               --depth <N>              Expansion hops (1..=5, default: 1)\n\
               --cycles[=true|false]    Run Tarjan SCC cycle detection (default: true)\n\
               --no-cycles              Disable Tarjan SCC cycle detection\n\
               --external               Include external/third-party package imports\n\
               --exclude-tests          Skip conventional test files\n\
               --cwd <DIR>              Repository root (default: current dir)\n\
               --max-chars <N>          Character budget within max-bytes\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Timeout budget in seconds (1..=600, default: 150)\n\
               --json-file <FILE>       Read JSON payload ({paths,...} or string array) from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "refs" => Some(
            "Usage: agyrs refs [OPTIONS] <SYMBOL> [PATHS...]\n\
                    agyrs refs --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Finds zero-LSP AST definitions and import-ranked cross-file symbol references.\n\
             \n\
             Options:\n\
               --def-file <FILE>        Explicit file defining the symbol (pins importer priority)\n\
               -p, --path <PATH>        Restrict reported references to file or directory (repeatable)\n\
               --exclude-tests          Skip conventional test files and inline Rust #[cfg(test)]\n\
               --no-imports             Hide import-only lines; show usages only\n\
               --imports[=true|false]   Include import lines (default: true)\n\
               --max-results <N>        Max hits to display (1..=200, default: 40)\n\
               --cwd <DIR>              Repository root (default: current dir)\n\
               --max-chars <N>          Character budget within max-bytes\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Timeout budget in seconds (1..=600, default: 150)\n\
               --json-file <FILE>       Read JSON payload ({symbol,...}) from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "repo-map" => Some(
            "Usage: agyrs repo-map [OPTIONS] [PATHS...]\n\
                    agyrs repo-map --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Builds a Personalized PageRank-ranked repository AST skeleton map.\n\
             \n\
             Options:\n\
               -p, --path <PATH>        Scope output files to path/directory (repeatable; ranks full graph)\n\
               --focus <PATH>           Seed Personalized PageRank from file or directory (repeatable)\n\
               --diff                   Seed Personalized PageRank from git working tree/HEAD changes\n\
               --base <REF>             Seed from git diff against <REF> (implies --diff)\n\
               --staged, --cached       Seed from staged git changes (implies --diff)\n\
               -m, --mode <MODE>        auto (default) | signatures | names\n\
               --max-files <N>          Max files to render (1..=100, default: 30)\n\
               --exported-only[=bool]   Prefer exported symbols only (default: true)\n\
               --all-symbols            Include non-exported symbols (--exported-only=false)\n\
               --exclude-tests          Skip conventional test files\n\
               --cwd <DIR>              Repository root (default: current dir)\n\
               --max-chars <N>          Character budget within max-bytes\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Timeout budget in seconds (1..=600, default: 150)\n\
               --json-file <FILE>       Read JSON payload from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "pack" => Some(
            "Usage: agyrs pack [OPTIONS] [PATHS...]\n\
                    agyrs pack --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Packs target modules, globs, git-diff files, and static dependencies into a token-estimated context bundle.\n\
             \n\
             Options:\n\
               -p, --path <PATH>        Target file or directory seed (repeatable)\n\
               --include <GLOB>         Include glob filter (repeatable, e.g. \"*.rs\")\n\
               --exclude <GLOB>         Exclude glob filter (repeatable)\n\
               --diff                   Seed from git working tree/HEAD changes\n\
               --base <REF>             Seed from git diff against <REF> (implies --diff)\n\
               --staged, --cached       Seed from staged git changes (implies --diff)\n\
               --from-deps[=<N>]        Expand static dependency closure by N hops (1..=5, default: 1)\n\
               --deps                   Alias for --from-deps 1\n\
               --include-rdeps          Also expand reverse dependents in --from-deps\n\
               --compress <MODE>        none (default) | deps (skeletonize deps) | skeleton (skeletonize all)\n\
               --line-numbers[=bool]    Prefix packed lines with numbers (default: true)\n\
               --no-line-numbers        Omit line numbers\n\
               --exclude-tests          Skip conventional test files\n\
               --max-files <N>          Max files to include (1..=200, default: 60)\n\
               -o, --out <FILE>         Write packed output to file (relative to --cwd; raises default budget to 512 KiB)\n\
               --cwd <DIR>              Repository root (default: current dir)\n\
               --max-chars <N>          Character budget within max-bytes\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Timeout budget in seconds (1..=600, default: 150)\n\
               --json-file <FILE>       Read JSON payload from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "rename-symbol" => Some(
            "Usage: agyrs rename-symbol [OPTIONS] <PATH> <NEW_NAME>\n\
                    agyrs rename-symbol --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Computes cross-file symbol rename edits via a lazy LSP server and commits them atomically via CAS `apply_edits`.\n\
             \n\
             Options:\n\
               --path <FILE>            Target file containing the symbol (<PATH>)\n\
               --line <N>               1-based line number of the symbol\n\
               --character <N>          0-based UTF-16 character column within the line\n\
               --symbol <NAME>          Symbol name to resolve when --line/--character are omitted\n\
               --new-name <NAME>        Replacement identifier (<NEW_NAME>)\n\
               --dry-run                Preview planned rename edits without modifying files\n\
               --show-diff              Include unified diff preview\n\
               --strict-rev             Enforce strict CAS revision checking\n\
               --syntax-check <MODE>    off | warn (default) | strict\n\
               --verify <CMD>           Run post-commit verify command\n\
               --verify-cwd <DIR>       Working directory for --verify\n\
               --verify-shell <SHELL>   bash | pwsh | python\n\
               --verify-foreground-wait-ms <MS> Wait ms before job_wait handoff\n\
               --verify-timeout-ms <MS> Inline verify timeout in ms\n\
               --max-verify-chars <N>   Max chars reserved for verify output\n\
               --session-id <ID>        Checkpoint session scope ID\n\
               --cwd <DIR>              Workspace root (default: current dir)\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Timeout budget in seconds (1..=600, default: 150)\n\
               --json-file <FILE>       Read JSON payload from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC\n\
               -h, --help               Show this help",
        ),
        "trace" => Some(
            "Usage: agyrs trace SYMBOL [--direction forward|reverse|path] [--to SYMBOL]\n\
             [--path FILE] [--line N] [--to-path FILE] [--to-line N] [--max-depth 1..8]\n\
             [--max-results 1..200] [--max-chars N] [--cwd DIR] [--exclude-tests] [--semantic]\n\
             --exclude-tests skips test paths and Rust test items. via_closure marks deferred calls.\n\
             Static by default; --semantic requests LSP Call Hierarchy when available.",
        ),
        "inspect" => Some(
            "Usage: agyrs inspect --symbol NAME [--path FILE] | --path FILE --line N [--character COL]\n\
             [--mode static|warm|auto|required] [--timeout-ms 1..120000] [--type-hints]\n\
             Static skips LSP, warm borrows a ready server. Auto (default) and required may start it.\n\
             The LSP budget includes startup. Required fails without semantic evidence.\n\
             [--max-results N] [--max-chars N]. Explicit warmup: agyrs inspect --path FILE --warmup.\n\
             Or pass --json-stdin / --json-file FILE. Use --cwd DIR to select the workspace.\n\
             Definition, hover, implementations, callers and Tier-1 tests. Lines start at 1, UTF-16 columns at 0.",
        ),
        "code-actions" => Some(
            "Usage: agyrs code-actions --path FILE (--line N [--character COL] | --symbol NAME) [--cwd DIR]\n\
             [--action-id HEX] [--dry-run] [--max-chars N] [--session-id ID]\n\
             Or pass --json-stdin / --json-file FILE. Preview first, then resubmit the same position\n\
             and --action-id (JSON action_id) to apply with strict revisions. Commands are never executed.",
        ),
        "diagnostics" => Some(
            "Usage: agyrs diagnostics [OPTIONS] [PATHS...]\n\
                    agyrs diagnostics --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Queries lazy LSP diagnostics (Git dirty files if omitted; Tree-sitter syntax fallback).\n\
             \n\
             Options:\n\
               -p, --path <FILE>        Target file (repeatable; or positional)\n\
               --severity <LEVEL>       error | warning | info | hint\n\
               --max-results <N>        Max diagnostics to return (1..=200, default: 60)\n\
               --max-chars <N>          Character budget within max-bytes (64..=200000)\n\
               --cwd <DIR>              Workspace root\n\
               --max-bytes <N>          UTF-8 byte ceiling\n\
               --timeout <SEC>          Timeout budget in seconds\n\
               --json-file <FILE>       Read JSON payload from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC\n\
               -h, --help               Show this help",
        ),
        "semantic-refs" => Some(
            "Usage: agyrs semantic-refs [OPTIONS] <PATH> [SYMBOL]\n\
                    agyrs semantic-refs --symbol <NAME> [--scope <PATH>] [OPTIONS]\n\
                    agyrs semantic-refs --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Queries LSP semantic references at a symbol position (falling back to AST symbol_refs).\n\
             \n\
             Options:\n\
               --path <FILE>            Target file\n\
               --line <N>               1-based line number\n\
               --character <N>          0-based UTF-16 column\n\
               --symbol <NAME>          Symbol name (required if position or LSP unavailable)\n\
               --include-declaration[=bool] Include declaration (default: true)\n\
               --max-results <N>        Max references (1..=200, default: 60)\n\
               --scope <PATH>           Restrict reference search scope (repeatable)\n\
               --def-file <FILE>        Defining file for fallback priority\n\
               --exclude-tests          Skip test files in fallback\n\
               --max-chars <N>          Character budget within max-bytes (64..=200000)\n\
               --cwd <DIR>              Workspace root\n\
               --max-bytes <N>          UTF-8 byte ceiling\n\
               --timeout <SEC>          Timeout budget in seconds\n\
               --json-file <FILE>       Read JSON payload from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC\n\
               -h, --help               Show this help",
        ),
        "lsp" => Some(
            "Usage: agyrs lsp [status|warmup|restart|stop] [--language <LANG>] [--path <FILE>]\n\
             \n\
             Inspects or controls the lazy multi-language LSP proxy.\n\
             \n\
             Options:\n\
               --action <ACT>           status (default) | warmup | restart | stop\n\
               --language <LANG>        rust | typescript | python | go | cpp (AGYRS_LSP_CPP_BIN)\n\
               --path <FILE>            Infer language from file extension\n\
               --cwd <DIR>              Workspace root\n\
               --no-ipc                 Bypass optional resident MCP session IPC\n\
               -h, --help               Show this help",
        ),
        "schema" => Some(
            "Usage: agyrs schema [TOOL|--skills] [--host HOST] [--pretty[=true|false]]\n\
             \n\
             Prints single-source MCP tool JSON schemas without starting Tokio.\n\
             Accepts a bare or host-qualified MCP name (agyrs_agyrs_batch_search, mcp__agyrs__inspect) or a CLI subcommand (search).\n\
             With no [TOOL], prints {\"tools\":[...]} for all enabled tools in registration order.\n\
             \n\
             Options:\n\
               --skills                 Print skill source hashes and capability-scoped text instead of tools\n\
               --host <HOST>            Preview codex, antigravity or generic. A mcp__agyrs__ name implies codex unless overridden.\n\
               --pretty[=true|false]    Pretty-print indented JSON (default: compact single-line JSON)\n\
               -h, --help               Show this help\n\
             \n\
             Examples:\n\
               agyrs schema\n\
               agyrs schema batch_search\n\
               agyrs schema --host codex job_wait\n\
               agyrs schema agyrs_agyrs_batch_search --pretty=true\n\
               agyrs schema search --pretty",
        ),
        _ => None,
    }
}
