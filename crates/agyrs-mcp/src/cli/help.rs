//! Root and per-subcommand CLI help text.

pub fn root_help_text() -> String {
    format!(
        "agyrs {} — Windows unified MCP, code tools and terminal\n\
         \n\
         Usage:\n\
           agyrs [--profile all|code|shell] [--tools batch_search,apply_edits,quick_outline,diff_impact,dep_graph,read_slices,checkpoint] [--eager-tools CSV|none] [--read-only] [--workspace DIR] [--ipc] [--hot-reload]  Start unified MCP stdio server\n\
           agyrs mcp [--profile all|code|shell] [--tools ...] [--eager-tools CSV|none] [--read-only] [--workspace DIR] [--ipc] [--hot-reload]  Start unified MCP stdio server explicitly\n\
           agyrs session-start                                      SessionStart hook (JSON stdin)\n\
           agyrs snapshot [DIR] [OPTIONS]                           Fast bounded workspace briefing\n\
           agyrs search [OPTIONS] [PATTERN]                         In-process ripgrep/glob/git search\n\
           agyrs checkpoint [OPTIONS] <ACTION>                      Inspect or undo session edits\n\
           agyrs affected-tests [--base REF] [PATHS...]             Suggest narrowly scoped tests\n\
           agyrs read [OPTIONS] <SLICES...>                         Read files, lines or symbols with edit revs\n\
           agyrs outline [OPTIONS] [PATHS...]                       Tree-sitter + lightweight AST outlines\n\
           agyrs apply [OPTIONS]                                    Atomic multi-file CAS edits (JSON)\n\
           agyrs verify [OPTIONS] [--] <COMMAND...>                 Run command with noise-compacted output\n\
           agyrs diff-impact [OPTIONS] [PATHS...]                   AST-level git diff & caller blast radius\n\
           agyrs dep-graph [OPTIONS] <PATHS...>                     Static import/reverse-dep graph & cycles\n\
           agyrs exec [OPTIONS] [--] <COMMAND...>                   Execute command in Git Bash / pwsh / python / wsl\n\
           agyrs doctor | wsl-doctor | port-listeners | file-locks  Read-only Windows host diagnostics (--json)\n\
           agyrs audit [OPTIONS]                                    Query or inspect local execution audit logs\n\
           agyrs reload [OPTIONS]                                   Hot-reload an active --hot-reload MCP supervisor\n\
           agyrs schema [TOOL] [--pretty]                           Print single-source MCP tool JSON schemas\n\
           agyrs --build-info                                       Print compile-time build provenance JSON\n\
           agyrs help [SUBCOMMAND]                                  Show help for a subcommand\n\
         \n\
         Exit codes:\n\
           0  Success (result on stdout)\n\
           1  Tool/business failure (diagnostics on stderr)\n\
           2  CLI usage, argument, or JSON input error (details on stderr)",
        env!("CARGO_PKG_VERSION")
    )
}

pub fn subcommand_help_text(subcmd: &str) -> Option<&'static str> {
    match subcmd {
        "mcp" => Some(
            "Usage: agyrs mcp [--profile all|code|shell] [--tools batch_search,apply_edits,quick_outline,diff_impact,dep_graph,read_slices,checkpoint] [--eager-tools CSV|none] [--read-only] [--read-only-dir DIR] [--writable-dir DIR] [--workspace DIR] [--ipc] [--hot-reload]\n\
             \n\
             Runs the unified Windows MCP JSON-RPC stdio server (NDJSON + Content-Length framing).\n\
             Supports both MCP 2026-07-28 (`server/discover`) and 2025-era (`initialize`) clients.\n\
             Equivalent to invoking `agyrs` with no subcommand.\n\
             \n\
             Options:\n\
               --profile <MODE>         Tool surface profile: all (default) | code | shell\n\
               --tools <CSV>            Comma-separated subset of MCP tools to expose\n\
               --eager-tools <CSV|none> Comma-separated subset of eager tools (or `none`)\n\
               --read-only              Expose only read-only tools (annotations.readOnlyHint == true)\n\
               --read-only-dir <DIR>    Forbid apply_edits mutations under DIR (repeatable; or set AGYRS_READ_ONLY_DIRS)\n\
               --writable-dir <DIR>     Allow edits under an additional existing directory (repeatable; or set AGYRS_WRITABLE_DIRS)\n\
               --workspace <DIR>        Default workspace root directory (or set AGYRS_WORKSPACE; avoids roots/list)\n\
               --ipc                    Enable optional local session IPC so CLI calls can reuse the warm index (or set AGYRS_SESSION_IPC=1)\n\
               --hot-reload             Run a thin stdio supervisor supporting zero-disconnect worker hot-reloads\n\
               -h, --help               Show this help",
        ),
        "session-start" => Some(
            "Usage: agyrs session-start\n\
             \n\
             Reads SessionStart hook JSON from stdin and writes fail-open Antigravity (`injectSteps`) JSON to stdout.",
        ),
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
             18 Tree-sitter + 14 lightweight formats).\n\
             \n\
             Options:\n\
               --cwd <DIR>              Base directory for relative paths (default: current dir)\n\
               --view <VIEW>            Output view: auto (default: standard for files, names for dirs) | names | standard\n\
               -k, --kinds <KINDS>      Filter by comma-separated symbol kinds (alias: --type; e.g. struct,enum,fn,method)\n\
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
        "checkpoint" => Some(
            "Usage: agyrs checkpoint [--cwd DIR] mark LABEL | list | diff TARGET [--path FILE]... | rollback TARGET [--path FILE]... [--dry-run] [--force]\nAccepts --json-stdin / --json-file. Connect to the same resident agyrs mcp --ipc session as the edits; rollback restores changes after TARGET. Journal budget defaults to 128 MiB (AGYRS_CHECKPOINT_MAX_BYTES, 16 MiB..=1 GiB).",
        ),
        "affected-tests" => Some(
            "Usage: agyrs affected-tests [--cwd DIR] [--base REF] [--max-bytes N] [--timeout SEC] [PATHS...]\nExplicit paths work without Git. With --base, scope the Git change set to PATHS. Run suggested commands from the workspace root.",
        ),
        "read" => Some(
            "Usage: agyrs read [--cwd DIR] [--encoding ENC] [--max-chars N] [--max-bytes N] [--no-ipc] <SLICES...>\n\
             Use path to read from line 1, path:42 (default radius 8), path:10- to resume, path:10-40, path:42~8 or path::Parent::member. For structured slices, pass --json-stdin or --json-file FILE.",
        ),
        "search" => Some(
            "Usage: agyrs search [OPTIONS] <PATTERN>\n\
                    agyrs search -t git [OPTIONS] [--] <GIT_SUBCOMMAND...>\n\
                    agyrs search --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             In-process ripgrep text/regex/glob/read-only-git search. Supports 1..=20 parallel queries via JSON.\n\
             For `-t git`, place options before <GIT_SUBCOMMAND> (or pass `--` to forward everything verbatim;\n\
             trailing `--cwd`/`--max-chars`/`--max-bytes`/`--timeout`/`--no-ipc` before `--` are also accepted).\n\
             \n\
             Options:\n\
               -t, --type <KIND>        text (default) | regex | glob | git\n\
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
               -C, --context <N>        Context lines around matches (0..=10)\n\
               --max-results <N>        Max matches/files per query (1..=200, default: 40)\n\
               --max-line-chars <N>     Max chars per displayed line (80..=2000)\n\
               --include-ignored        Search ignored directories (dist/build/target/.gitignore)\n\
               --with-stats             Include line counts and sizes on glob queries\n\
               --encoding <ENC>         auto | utf-8 | utf-16le | utf-16be | gb18030 | gbk\n\
               -w, --word               Whole ASCII identifier matching (text and regex)\n\
               --enclosing              Annotate AST enclosing symbols and def/ref counts\n\
               --role <ROLE>            Filter AST enclosing role: all (default) | def | ref\n\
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
             \n\
             Applies 1..=100 file edits in a two-phase atomic CAS transaction with reverse rollback.\n\
             Accepts full {edits,...} JSON object or a bare edits array [...].\n\
             Each entry accepts expectedRev from read/apply. A single-file unified diff in patch replaces hunks[].\n\
             Single-hunk entries may flatten {path,target,replacement,...} in place of hunks[].\n\
             All hunks match against original file content; regex replacements support $1 and \\1.\n\
             Hunk modes: endTarget replaces a whole-line range; insert=before|after inserts whole lines.\n\
             Writes and verify.cwd default to the workspace and configured writable directories.\n\
             \n\
             Options:\n\
               --json-file <FILE>       Read edit payload JSON from file\n\
               --json-stdin             Read edit payload JSON from stdin (auto-used when stdin is piped)\n\
               --cwd <DIR>              Override workspace root (default: JSON cwd or current dir)\n\
               --dry-run                Validate and plan without modifying disk\n\
               --best-effort            Commit valid files even if others fail\n\
               --show-diff              Include compact unified diff in output\n\
               --syntax-check <MODE>    Pre-commit AST syntax check: warn (default) | strict | off\n\
               --no-syntax-check        Shorthand for --syntax-check off\n\
               --rollback-on-verify-fail Atomically roll back edits if inline --verify fails\n\
               --verify <CMD>           Run post-commit verify command (exit 0 once edits commit; check PASS/FAIL)\n\
               --verify-cwd <DIR>       Working directory for --verify (requires --verify; confined to --cwd / writable dirs)\n\
               --verify-timeout <SEC>   Inline verify timeout in seconds (1..=150)\n\
               --max-verify-chars <N>   Max chars reserved for verify output\n\
               --read-only-dir <DIR>    Forbid edits under DIR (repeatable; or set AGYRS_READ_ONLY_DIRS)\n\
               --writable-dir <DIR>     Allow edits under an additional existing directory (repeatable; or set AGYRS_WRITABLE_DIRS)\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "verify" => Some(
            "Usage: agyrs verify [OPTIONS] [--] <COMMAND...>\n\
             \n\
             Executes a shell command with CI=1 NO_COLOR=1 (Git Bash on Windows), captures up to 8 MiB,\n\
             folds noisy passing build output, and extracts failing lines within a strict byte budget.\n\
             Returns exit 0 on PASS, exit 1 on FAIL/TIMEOUT/ERROR.\n\
             \n\
             Options (must appear before <COMMAND>):\n\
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
                                        (e.g. HEAD~1, main..HEAD, main...WORKTREE; default: HEAD..WORKTREE)\n\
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
               --no-cycles              Disable Tarjan SCC cycle detection\n\
               --external               Include external/third-party package imports\n\
               --cwd <DIR>              Repository root (default: current dir)\n\
               --max-chars <N>          Character budget within max-bytes\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Timeout budget in seconds (1..=600, default: 150)\n\
               --json-file <FILE>       Read JSON payload ({paths,...} or string array) from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "schema" => Some(
            "Usage: agyrs schema [TOOL] [--pretty]\n\
             \n\
             Prints single-source MCP tool JSON schemas without starting Tokio.\n\
             Accepts an MCP tool name (e.g. batch_search) or a CLI subcommand name (e.g. search).\n\
             With no [TOOL], prints {\"tools\":[...]} for all tools in registration order.\n\
             \n\
             Options:\n\
               --pretty                 Pretty-print indented JSON (default: compact single-line JSON)\n\
               -h, --help               Show this help\n\
             \n\
             Examples:\n\
               agyrs schema\n\
               agyrs schema batch_search\n\
               agyrs schema search --pretty",
        ),
        _ => None,
    }
}
