//! Code CLI help. Public formatters share the unified CLI templates for library callers.

use crate::tools::TOOL_SPECS;
use agyrs_analyze::{
    DEFAULT_PACK_FILES, MAX_DEP_GRAPH_DEPTH, MAX_PACK_FILES, MAX_PACK_PATHS, MIN_DEP_GRAPH_DEPTH,
    MIN_PACK_FILES,
};
use std::sync::OnceLock;

fn code_tool_names() -> Vec<&'static str> {
    TOOL_SPECS.iter().map(|spec| spec.name).collect()
}

const ROOT_HELP_TEMPLATE: &str = include_str!("../../templates/root.txt");
const MCP_HELP_TEMPLATE: &str = include_str!("../../templates/mcp.txt");
pub(super) const PACK_INPUTS: &str =
    "(<PATHS...> | --path PATH | --include GLOB | --diff | --base REF | --staged)";

fn render_help_template(template: &str, replacements: &[(&str, &str)]) -> String {
    let mut rendered = template.replace("\r\n", "\n");
    while rendered.ends_with(['\r', '\n']) {
        rendered.pop();
    }
    for &(placeholder, value) in replacements {
        rendered = rendered.replace(placeholder, value);
    }
    rendered
}

pub fn root_help_text_for_tools(tool_names: &[&str]) -> String {
    let tools_csv = tool_names.join(",");
    render_help_template(
        ROOT_HELP_TEMPLATE,
        &[
            ("{version}", env!("CARGO_PKG_VERSION")),
            ("{tools_csv}", tools_csv.as_str()),
            ("{pack_inputs}", PACK_INPUTS),
        ],
    )
}

pub fn root_help_text() -> String {
    root_help_text_for_tools(&code_tool_names())
}

pub fn mcp_help_text_for_tools(tool_names: &[&str]) -> String {
    let tools_csv = tool_names.join(",");
    render_help_template(MCP_HELP_TEMPLATE, &[("{tools_csv}", tools_csv.as_str())])
}

pub fn subcommand_help_text(subcmd: &str) -> Option<&'static str> {
    static MCP_HELP: OnceLock<String> = OnceLock::new();
    static ANALYZE_HELP: OnceLock<String> = OnceLock::new();
    static PACK_HELP: OnceLock<String> = OnceLock::new();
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
            "Usage: agyrs hook-post-tool [--preview-lines N]\n\
             \n\
             Reads PostToolUse hook JSON from stdin, invalidates modified file caches in a resident\n\
             `agyrs mcp --ipc` session, commits pending external checkpoints, and queues AST notices.\n\
             Writes `{}` to stdout and fails open on errors.\n\
             Use --preview-lines N only in a separate read_file PostToolUse matcher. It returns\n\
             overwriteResult for unbounded source reads and `{}` for unknown formats or explicit ranges.\n\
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
        "analyze" => Some(ANALYZE_HELP.get_or_init(|| super::analyze::help_text(None))),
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
             19 Tree-sitter grammars + 16 lightweight formats, including PowerShell .ps1, .psm1 and .psd1).\n\
             \n\
             Options:\n\
               --cwd <DIR>              Base directory for relative paths (default: current dir)\n\
               --view <VIEW>            auto (default) | names | standard. Any directory defaults the entire batch to names and exported symbols\n\
               -k, --kinds <KINDS>      Filter by comma-separated symbol kinds (alias: --type; e.g. struct,enum,fn,method)\n\
                                        callable includes functions and methods. Rust impl members use fn. Use param for PowerShell parameters.\n\
               -f, --filter <STR>       Filter by name/detail, Parent.member/Parent::member, or /regex/\n\
               -s, --symbol <NAMES>     Exact symbol filter (repeatable/CSV; supports Parent::member; mutually exclusive with --filter)\n\
               -e, --exported           Show exported/public symbols only\n\
               --no-exported            Include private/internal symbols (overrides directory exported default)\n\
               --signatures             API skeleton mode: docs, declaration signatures, and compact type fields\n\
               --encoding <ENC>         auto | utf-8 | utf-16le | utf-16be | gb18030 | gbk\n\
               --max-chars <N>          Character budget within max-bytes. Smaller values round up to 1000\n\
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
             --result-offset N        Next row from result_offset or cursor.arguments\n\
             --expected-rev REV       Pass expected_rev from the same response\n\
             --resume                 Brief handoff with read coverage and a full-detail cursor\n\
             --read-coverage          Include source ranges read, unread or changed\n\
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
             A transaction ID or checkpoint label selects only transactions after that baseline.\n\
             `last` selects the latest transaction in this workspace. `initial` selects all transactions\n\
             since session start and expires if earlier history has been evicted.\n\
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
               --timeout <SEC>          Request budget in seconds (1..=600, default: 150). Static analysis uses 5..=300 seconds\n\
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
               --skeleton-fallback      Try an AST outline only for symbol slices that exceed the budget\n\
               --preview-lines <N>      Show up to N leading lines of one plain path, omitted names and a cursor\n\
               --max-chars <N>          Character budget within max-bytes (minimum: 64)\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          IPC call budget in seconds (1..=600, default: 150). Local file reads have no deadline\n\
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
             If [next page] appears, repeat the same single query via --json-stdin with result_offset and expected_rev beside queries. Otherwise narrow the search.\n\
             For `-t git`, place options before <GIT_SUBCOMMAND> (or pass `--` to forward everything verbatim;\n\
             trailing `--cwd`/`--max-chars`/`--max-bytes`/`--timeout`/`--no-ipc` before `--` are also accepted).\n\
             \n\
             Options:\n\
               --fuzzy                  Rank paths by basename, contiguous text and word initials (top 5 by default).\n\
                                        Positional -t fuzzy defaults to 40 results. JSON and MCP fuzzy queries default to 10.\n\
                                        Supports --path, --max-results, --max-depth and --include-ignored.\n\
               -t, --type <KIND>        text (default) | regex | glob | git | fuzzy | symbol (name, path, docs) | ast\n\
               --language <LANG>        Required for ast (rs/js/ts/tsx/py/go/c/cpp/ps1/java/bash/cs).\n\
                                        'pair($X,$X)' matches equal nodes, $_ any node, $$$ARGS a list. Half-open UTF-8 bytes on LF text.\n\
               -p, --path <PATH>        Restrict search to file or subdirectory\n\
               -g, --glob <EXPR>        Glob filter (repeatable; supports !exclusions)\n\
               --kind <KIND>            Glob entry kind: file (default) | directory | all\n\
               --max-depth <N>          Max directory traversal depth (1..=32)\n\
               --file-type <TYPE>       Language/file type shorthand (e.g. rs, ts, py, md)\n\
               -m, --mode <MODE>        content (default) | files_with_matches | count | summary | totals\n\
               --sort <BY>              path (default) | mtime\n\
               -i, --ignore-case        Case-insensitive matching (default for glob)\n\
               -s, --case-sensitive     Case-sensitive matching (default for text/regex)\n\
               -U, --multiline          Enable multiline matching\n\
               -C, --context <N>        Text/regex context lines (0..=20)\n\
               --max-results <N>        Max matches/files per query (1..=200, default: 40 except Git, --fuzzy and JSON fuzzy)\n\
                                        Git has no default line limit. Set this before the Git subcommand to limit line-oriented output\n\
                                        such as ls-files. Patch output ignores this option. Output budgets still apply.\n\
               --max-line-chars <N>     Max chars per displayed line (80..=2000)\n\
               --include-ignored        Search ignored directories (dist/build/target/.gitignore)\n\
               --with-stats             Include line counts and sizes on glob queries\n\
               --encoding <ENC>         auto | utf-8 | utf-16le | utf-16be | gb18030 | gbk\n\
               -w, --word               Whole ASCII identifier matching (text and regex)\n\
               --enclosing              Annotate AST enclosing symbols and def/ref counts\n\
               --role <ROLE>            Filter AST enclosing role: all (default) | def | ref\n\
               --definition-body[=bool] Preview short definitions and their edit revision in text/regex content results. Set false to skip automatic previews\n\
               --exclude-tests          Skip conventional test files (inline tests remain)\n\
               --no-comments            Exclude matches inside AST comments\n\
               --no-strings             Exclude matches inside AST string literals\n\
               --code-only              Shorthand for --no-comments --no-strings\n\
               --cwd <DIR>              Workspace root (default: current dir)\n\
               --max-chars <N>          Character budget within max-bytes. Smaller values round up to 500 except with --fuzzy\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Query timeout budget in seconds (1..=600, default: 150)\n\
               --json-file <FILE>       Read batch JSON ({queries,...} or query array/object) from file\n\
               --json-stdin             Read batch JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "apply" => Some(
            "Usage: agyrs apply --json-file <FILE> [OPTIONS]\n\
                    agyrs apply --json-stdin [OPTIONS]\n\
                    agyrs apply --json-b64 <BASE64> [OPTIONS]\n\
                    agyrs apply --path <FILE> --target <TEXT> --replacement <TEXT> [OPTIONS]\n\
             \n\
             Applies 1..=100 file edits in a two-phase atomic CAS transaction with reverse rollback.\n\
             Accepts an {edits,...} JSON object or a bare edits array [...].\n\
             To preview edits in PowerShell, run `agyrs apply --json-file patch.json --dry-run --show-diff`.\n\
             Only resident MCP apply_edits accepts preverify and candidate_id.\n\
             For create with overwrite:true, a truncation placeholder and a drop of at least half the lines in a file of 60+ lines block the edit.\n\
             Use hunks for partial edits. Set allow_truncation:true on that JSON edit for an intentional full replacement.\n\
             Each entry accepts expected_rev from read/apply. A single-file diff in patch (prefer count-free @@ or @@ <anchor>, optional ignore_indentation) replaces hunks[].\n\
             Single-hunk entries may flatten {path,target,replacement,...} in place of hunks[].\n\
             All hunks match the original content. Use $1 or \\1 for regex groups. A valid $1-style reference keeps backslashes literal.\n\
             Hunk modes: end_target replaces a whole-line range; insert=before|after inserts whole lines.\n\
             JSON edits[].ast requires pattern and replacement ($X). Language defaults to the file type.\n\
             Supply expected_rev on the edit. AST rewrites enforce strict revisions and syntax checks.\n\
             --format is supported with execution permission. AST rewrites reject --best-effort.\n\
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
               --dry-run                Plan without committing edits. --preview-format runs project code and may have side effects\n\
               --plan-id <ID>           Bind to dry run. Same resident session may omit cached edits for 5 min\n\
               --preview-format         Use with --dry-run --format to bind formatted bytes. Commit with --format --plan-id ID, omitting both preview flags\n\
               --auto-mark              Mark first-write before the first resident write in this session\n\
               --best-effort            Commit valid files even if others fail. A partial write skips verification and exits 1\n\
               --show-diff              Include compact unified diff in output\n\
               --format                 Run project formatter on planned writes before commit\n\
               --session-id <ID>        Optional checkpoint session scope ID\n\
               --syntax-check <MODE>    Pre-commit AST syntax check: warn (default) | strict | off\n\
               --no-syntax-check        Shorthand for --syntax-check off\n\
               --rollback-on-verify-fail Attempt rollback if synchronous --verify fails. Check effects and disk on rollback errors\n\
               --strict-rev             Reject stale expected_rev and keep literal edits inside the requested line range\n\
               --verify <CMD>           Run post-commit. A failed check alone returns 0 if edits stay applied. Check PASS/FAIL and effects\n\
               --verify-record          Record synchronous verify for verify-delta\n\
               --verify-cwd <DIR>       Working directory for --verify (requires --verify; confined to --cwd / writable dirs)\n\
               --verify-shell <SHELL>   Verify using bash, pwsh, or python\n\
               --verify-foreground-wait-ms <MS> Return a job_id for unfinished verification if a slot is available.\n\
                                        Requires resident job_wait. Omit both --verify-record and --rollback-on-verify-fail.\n\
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
             Defaults CI and NO_COLOR to 1 if unset. Windows uses Git Bash or falls back to cmd.exe.\n\
             The verifier captures up to 8 MiB per stream, folds passing build output and extracts failures within the byte budget.\n\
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
               --timeout <SEC>          Request budget in seconds (1..=600, default: 150). Static analysis uses 5..=300 seconds\n\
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
               --timeout <SEC>          Request budget in seconds (1..=600, default: 150). Static analysis uses 5..=300 seconds\n\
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
               --timeout <SEC>          Request budget in seconds (1..=600, default: 150). Static analysis uses 5..=300 seconds\n\
               --json-file <FILE>       Read JSON payload ({symbol,...}) from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help",
        ),
        "repo-map" => Some(
            "Error: subcommand 'repo-map' is retired; use 'analyze task_context' with 'dep-graph' and 'outline'.",
        ),
        "reload" => Some(
            "Error: subcommand 'reload' is retired; replace the binary in its directory and start a new MCP session.",
        ),
        "pack" => Some(PACK_HELP.get_or_init(|| format!(
            "Usage: agyrs pack [OPTIONS] {PACK_INPUTS}\n\
                    agyrs pack --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Packs target modules, globs, git-diff files, and static dependencies into a token-estimated context bundle.\n\
             \n\
             Options:\n\
               -p, --path <PATH>        Target file or directory seed (repeatable, max {MAX_PACK_PATHS})\n\
               --include <GLOB>         Include glob filter (repeatable, e.g. \"*.rs\")\n\
               --exclude <GLOB>         Exclude glob filter (repeatable)\n\
               --diff                   Seed from git working tree/HEAD changes\n\
               --base <REF>             Seed from git diff against <REF> (implies --diff)\n\
               --staged, --cached       Seed from staged git changes (implies --diff)\n\
               --from-deps[=<N>]        Expand static dependency closure by N hops ({MIN_DEP_GRAPH_DEPTH}..={MAX_DEP_GRAPH_DEPTH}, default: 1)\n\
               --deps                   Alias for --from-deps 1\n\
               --include-rdeps          Also expand reverse dependents in --from-deps\n\
               --compress <MODE>        none (default) | deps (skeletonize deps) | skeleton (skeletonize all)\n\
               --line-numbers[=bool]    Prefix packed lines with numbers (default: true)\n\
               --no-line-numbers        Omit line numbers\n\
               --exclude-tests          Skip conventional test files\n\
               --max-files <N>          Max files to include ({MIN_PACK_FILES}..={MAX_PACK_FILES}, default: {DEFAULT_PACK_FILES})\n\
               -o, --out <FILE>         Write packed output to file (relative to --cwd; raises default budget to 512 KiB)\n\
               --cwd <DIR>              Repository root (default: current dir)\n\
               --max-chars <N>          Character budget within max-bytes\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Request budget in seconds (1..=600, default: 150). Static analysis uses 5..=300 seconds\n\
               --json-file <FILE>       Read JSON payload from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n\
               -h, --help               Show this help"
        ))),
        "rename-symbol" => Some(
            "Usage: agyrs rename-symbol [OPTIONS] <PATH> <NEW_NAME> (--line N | --symbol NAME)\n\
                    agyrs rename-symbol --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Computes cross-file symbol rename edits via a lazy LSP server and commits them atomically via CAS `apply_edits`.\n\
             \n\
             Options:\n\
               --path <FILE>            Target file containing the symbol (<PATH>)\n\
               --line <N>               1-based line number of the symbol\n\
               --character <N>          0-based UTF-16 column with --line. Omit --symbol\n\
               --symbol <NAME>          Symbol name, optionally restricted by --line\n\
               --new-name <NAME>        Replacement identifier (<NEW_NAME>)\n\
               --dry-run                Preview planned rename edits without modifying files\n\
               --show-diff              Include unified diff preview\n\
               --strict-rev[=bool]      Enforce strict CAS revision checking (default true)\n\
               --auto-mark              Mark first-write before committing the rename\n\
               --plan-id <ID>           Bind this rename to the preview digest\n\
               --rollback-on-verify-fail Undo the rename on synchronous verification failure\n\
               --syntax-check <MODE>    off | warn (default) | strict\n\
               --verify <CMD>           Run post-commit verify command\n\
               --verify-cwd <DIR>       Working directory for --verify\n\
               --verify-shell <SHELL>   bash | pwsh | python\n\
               --verify-foreground-wait-ms <MS> Return a job_id for unfinished verification if a slot is available.\n\
                                        Requires resident job_wait. Omit --rollback-on-verify-fail.\n\
               --verify-timeout-ms <MS> Inline verify timeout in ms\n\
               --max-verify-chars <N>   Max chars reserved for verify output\n\
               --session-id <ID>        Checkpoint session scope ID\n\
               --cwd <DIR>              Workspace root (default: current dir)\n\
               --max-bytes <N>          UTF-8 byte ceiling (1024..=1048576, default: 9800 / env)\n\
               --timeout <SEC>          Call budget in seconds (1..=600, default: 150). LSP capped at 150s, individual queries at 120s or less\n\
               --json-file <FILE>       Read JSON payload from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC\n\
               -h, --help               Show this help",
        ),
        "trace" => Some(
            "Usage: agyrs trace SYMBOL [--direction forward|reverse|path] [--to SYMBOL]\n\
             [--path FILE] [--line N] [--to-path FILE] [--to-line N] [--max-depth 1..8]\n\
             [--max-results 1..200] [--max-chars N] [--cwd DIR] [--exclude-tests] [--semantic] [--no-ipc]\n\
             Or pass --json-stdin / --json-file FILE instead of the positional symbol.\n\
             --exclude-tests skips test paths and Rust test items. via_closure marks deferred calls.\n\
             Static by default; --semantic requests LSP Call Hierarchy when available.",
        ),
        "inspect" => Some(
            "Usage: agyrs inspect --symbol NAME [--path FILE] | --path FILE --line N [--character COL]\n\
             [--mode static|warm|auto|required] [--timeout-ms 1..120000] [--type-hints]\n\
             Static skips LSP, warm borrows a ready server. Auto (default) and required may start it.\n\
             The LSP budget includes startup. Required fails without semantic evidence.\n\
             [--max-results N] [--max-chars N]. Explicit warmup: agyrs inspect --path FILE --warmup. Reuse requires resident IPC.\n\
             Or pass --json-stdin / --json-file FILE. Use --cwd DIR to select the workspace and --no-ipc to bypass reuse.\n\
             Definition, hover, implementations, callers and Tier-1 tests. Lines start at 1, UTF-16 columns at 0.",
        ),
        "code-actions" => Some(
            "Usage: agyrs code-actions --path FILE (--line N [--character COL] | --symbol NAME) [--cwd DIR]\n\
             [--action-id HEX] [--dry-run] [--max-chars N] [--session-id ID] [--no-ipc]\n\
             Or pass --json-stdin / --json-file FILE. Preview first, then resubmit the same position\n\
             and --action-id (JSON action_id) to apply with strict revisions. Commands are never executed.",
        ),
        "diagnostics" => Some(
            "Usage: agyrs diagnostics [OPTIONS] [PATHS...]\n\
                    agyrs diagnostics --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Queries lazy LSP diagnostics (Git dirty files if omitted, Tree-sitter syntax fallback). Check skipped paths before relying on zero issues.\n\
             \n\
             Options:\n\
               -p, --path <FILE>        Target file (repeatable; or positional)\n\
               --severity <LEVEL>       error | warning | info | hint\n\
               --max-results <N>        Max diagnostics to return (1..=200, default: 60)\n\
               --max-chars <N>          Character budget within max-bytes (64..=200000)\n\
               --cwd <DIR>              Workspace root\n\
               --max-bytes <N>          UTF-8 byte ceiling\n\
               --timeout <SEC>          Call budget in seconds (1..=600). LSP capped at 150s, individual queries at 120s or less\n\
               --json-file <FILE>       Read JSON payload from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC\n\
               -h, --help               Show this help",
        ),
        "semantic-refs" => Some(
            "Usage: agyrs semantic-refs [OPTIONS] <FILE> (SYMBOL | --line N [--character COL])\n\
                    agyrs semantic-refs [--path <FILE>] --symbol <NAME> [--scope <PATH>] [OPTIONS]\n\
                    agyrs semantic-refs --json-stdin|--json-file <FILE> [OPTIONS]\n\
             \n\
             Queries LSP semantic references at a symbol position (falling back to AST symbol_refs).\n\
             \n\
             Options:\n\
               --path <FILE>            Locate the symbol in this file. Use --scope to limit results.\n\
               --line <N>               1-based line number\n\
               --character <N>          0-based UTF-16 column with --line. Omit --symbol\n\
               --symbol <NAME>          Symbol name (required without a line or if fallback cannot infer it)\n\
               --include-declaration[=bool] Include declaration (default: true)\n\
               --max-results <N>        Max references (1..=200, default: 60)\n\
               --scope <PATH>           Restrict reference search scope (repeatable)\n\
               --def-file <FILE>        Defining file for fallback priority\n\
               --exclude-tests          Skip test files in both LSP and AST results\n\
               --max-chars <N>          Character budget within max-bytes (64..=200000)\n\
               --cwd <DIR>              Workspace root\n\
               --max-bytes <N>          UTF-8 byte ceiling\n\
               --timeout <SEC>          Call budget in seconds (1..=600). LSP capped at 150s, individual queries at 120s or less\n\
               --json-file <FILE>       Read JSON payload from file\n\
               --json-stdin             Read JSON payload from stdin\n\
               --no-ipc                 Bypass optional resident MCP session IPC\n\
               -h, --help               Show this help",
        ),
        "lsp" => Some(
            "Usage: agyrs lsp [status|warmup|restart|stop] [--language <LANG>] [--path <PATH>]\n\
             \n\
             Bare 'agyrs lsp stop' stops all servers in this proxy. Pass scope flags directly. JSON input is unsupported.\n\
             Only a resident IPC server retains a warmed language server after this command exits.\n\
             Stopping by directory requires --language, e.g. agyrs lsp stop --path . --language rust\n\
             \n\
             Options:\n\
               --action <ACT>           status (default) | warmup | restart | stop\n\
               --language <LANG>        rust | typescript | python | go | cpp (AGYRS_LSP_CPP_BIN)\n\
               --path <PATH>            Infer language from a supported file extension\n\
               --cwd <DIR>              Workspace root\n\
               --no-ipc                 Bypass optional resident MCP session IPC\n\
               -h, --help               Show this help",
        ),
        "schema" => Some(
            "Usage: agyrs schema [TOOL|--skills|--manifest] [--host HOST] [--pretty[=true|false]]\n\
             \n\
             Prints single-source MCP tool JSON schemas without starting Tokio.\n\
             Accepts a bare or host-qualified MCP name (agyrs_agyrs_batch_search) or a CLI subcommand (search).\n\
             With no [TOOL], prints {\"tools\":[...]} for all enabled tools in registration order.\n\
             \n\
             Options:\n\
               --skills/--manifest       Print skill content or compiled registry metadata as JSON\n\
               --host <HOST>            Preview antigravity or generic.\n\
               --pretty[=true|false]    Pretty-print indented JSON (default: compact single-line JSON)\n\
               -h, --help               Show this help\n\
             \n\
             Examples:\n\
               agyrs schema\n\
               agyrs schema batch_search\n\
               agyrs schema --host antigravity inspect\n\
               agyrs schema agyrs_agyrs_batch_search --pretty=true\n\
               agyrs schema search --pretty",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_templates_substitute_placeholders_without_trailing_newlines() {
        assert!(ROOT_HELP_TEMPLATE.contains("{version}"));
        assert!(ROOT_HELP_TEMPLATE.contains("{tools_csv}"));
        assert!(ROOT_HELP_TEMPLATE.contains("{pack_inputs}"));
        assert!(MCP_HELP_TEMPLATE.contains("{tools_csv}"));

        let root = root_help_text_for_tools(&["batch_search", "exec"]);
        assert!(!root.contains('\r'));
        assert!(!root.ends_with('\n'));
        assert!(!root.contains("{version}"));
        assert!(!root.contains("{tools_csv}"));
        assert!(root.contains(PACK_INPUTS));
        assert!(root.contains(env!("CARGO_PKG_VERSION")));
        assert!(root.contains("Available --tools: batch_search,exec"));

        let mcp = mcp_help_text_for_tools(&["batch_search", "exec"]);
        assert!(!mcp.contains('\r'));
        assert!(!mcp.ends_with('\n'));
        assert!(!mcp.contains("{tools_csv}"));
        assert!(mcp.contains("batch_search,exec"));
    }

    #[test]
    fn render_help_template_ignores_crlf_trailing_newlines_and_literal_braces() {
        let rendered = render_help_template(
            "agyrs {version}\r\nExample: {\"ok\":true}\r\nTools: {tools_csv}\r\n\r\n",
            &[("{version}", "6.0.0"), ("{tools_csv}", "a,b")],
        );
        assert_eq!(rendered, "agyrs 6.0.0\nExample: {\"ok\":true}\nTools: a,b");
    }
}
