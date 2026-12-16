use super::clap_args::{
    CommonClapArgs, DefFileArg, ExcludeTestsArg, MaxResultsArg, SemanticPositionArgs,
    parse_cli_bool, parse_subcommand_args,
};
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_cli_ipc};
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::paths::resolve_checked_path;
use agyrs_lsp::LspManager;
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::{Args, Parser};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Default, Args)]
pub(super) struct SemanticRefsFlags {
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub include_declaration: Option<bool>,
}

impl SemanticRefsFlags {
    pub(super) fn insert_into_payload(&self, payload: &mut Map<String, Value>) {
        insert_opt(payload, "include_declaration", self.include_declaration);
    }
}

#[derive(Debug, Parser)]
pub(super) struct SemanticRefsCliArgs {
    #[arg(long, allow_hyphen_values = true)]
    path: Option<String>,
    #[command(flatten)]
    position: SemanticPositionArgs,
    #[command(flatten)]
    flags: SemanticRefsFlags,
    #[command(flatten)]
    max_results: MaxResultsArg,
    #[arg(long = "scope", allow_hyphen_values = true)]
    scopes: Vec<String>,
    #[command(flatten)]
    def_file: DefFileArg,
    #[command(flatten)]
    exclude_tests: ExcludeTestsArg,
    #[command(flatten)]
    common: CommonClapArgs,
    positionals: Vec<String>,
}

fn split_trailing_uint(raw: &str) -> Option<(&str, usize)> {
    let (head, tail) = raw.rsplit_once(':')?;
    if head.is_empty()
        || head.ends_with(':')
        || (head.len() == 1 && head.as_bytes()[0].is_ascii_alphabetic())
        || tail.is_empty()
        || !tail.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let num = tail.parse::<usize>().ok()?;
    Some((head, num))
}

fn parse_file_line_col(raw: &str) -> Option<(&str, usize, Option<usize>)> {
    let (head, last_num) = split_trailing_uint(raw)?;
    if let Some((base, line)) = split_trailing_uint(head) {
        (line >= 1).then_some((base, line, Some(last_num)))
    } else {
        (last_num >= 1).then_some((head, last_num, None))
    }
}

fn resolve_positional_file_target(
    pos: &str,
    cwd: &Path,
) -> Option<(String, Option<usize>, Option<usize>)> {
    if pos.trim().is_empty() {
        return None;
    }
    if cwd.join(pos).is_file() {
        return Some((pos.to_string(), None, None));
    }
    if let Some((base, line, col)) = parse_file_line_col(pos)
        && cwd.join(base).is_file()
    {
        return Some((base.to_string(), Some(line), col));
    }
    if pos.contains('/') || pos.contains('\\') {
        return Some((pos.to_string(), None, None));
    }
    None
}

struct PreparedSemanticRefsCli {
    payload: Map<String, Value>,
    cwd: PathBuf,
    cfg: ToolRuntimeConfig,
    no_ipc: bool,
}

enum PrepareSemanticRefsOutcome {
    Ready(Box<PreparedSemanticRefsCli>),
    Immediate(CliOutcome),
}

async fn prepare_semantic_refs_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<PrepareSemanticRefsOutcome, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<SemanticRefsCliArgs>("semantic-refs", args)? else {
        return Ok(PrepareSemanticRefsOutcome::Immediate(CliOutcome::ok(
            super::subcommand_help_text("semantic-refs").unwrap_or_default(),
        )));
    };

    let mut path = cli.path;
    let mut position = cli.position;
    let mut paths = cli.scopes;
    let has_explicit_scope = !paths.is_empty();
    let mut common = cli.common.into_common_flags();

    let used_json = common.wants_json(!cli.positionals.is_empty(), stdin_override);
    let (mut payload, json_cwd) = if used_json {
        if !cli.positionals.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional arguments with --json-stdin / --json-file.",
            ));
        }
        common
            .load_json_object(
                stdin_override,
                "semantic-refs",
                None,
                None,
                "Error: `semantic-refs` JSON input must be an object ({path|symbol,...}).",
            )
            .await?
    } else {
        (Map::new(), None)
    };

    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;

    if !used_json {
        for (idx, pos) in cli.positionals.into_iter().enumerate() {
            if idx == 0 && path.is_none() && cwd.join(&pos).is_dir() {
                paths.push(pos);
            } else if idx == 0
                && path.is_none()
                && let Some((resolved_path, parsed_line, parsed_col)) =
                    resolve_positional_file_target(&pos, &cwd)
            {
                path = Some(resolved_path);
                if position.line.is_none() {
                    position.line = parsed_line;
                }
                if position.character.is_none() {
                    position.character = parsed_col;
                }
            } else if position.symbol.is_none() {
                position.symbol = Some(pos);
            } else {
                paths.push(pos);
            }
        }
    }

    insert_opt(&mut payload, "path", path);
    position.insert_into_payload(&mut payload);
    cli.flags.insert_into_payload(&mut payload);
    insert_opt(&mut payload, "max_results", cli.max_results.max_results);
    if !paths.is_empty() {
        payload.insert("paths".to_string(), json!(paths));
    }
    insert_opt(&mut payload, "def_file", cli.def_file.def_file);
    insert_opt(
        &mut payload,
        "exclude_tests",
        cli.exclude_tests.exclude_tests,
    );
    let cfg = common.lsp_runtime_config(&mut payload)?;

    // Pair the cursor with its explicit scope for both LSP and static lookup.
    if has_explicit_scope
        && let [file] = paths.as_slice()
        && payload.get("path").is_none_or(|value| {
            value.is_null() || value.as_str().is_some_and(|path| path.trim().is_empty())
        })
        && resolve_checked_path(file.trim(), &cwd).is_ok_and(|path| path.is_file())
    {
        payload.insert("path".to_string(), json!(file));
    }

    if payload.get("path").is_none()
        && payload.get("symbol").is_none()
        && !(payload.contains_key("paths") && payload.contains_key("line"))
    {
        return Err(CliOutcome::usage_err(
            "Error: `semantic-refs` requires --path / positional <FILE> or --symbol <NAME>. Run `agyrs semantic-refs --help`.",
        ));
    }

    Ok(PrepareSemanticRefsOutcome::Ready(Box::new(
        PreparedSemanticRefsCli {
            payload,
            cwd,
            cfg,
            no_ipc: common.no_ipc,
        },
    )))
}

pub(super) async fn run_semantic_refs_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let mut prepared = match prepare_semantic_refs_cli(args, stdin_override).await? {
        PrepareSemanticRefsOutcome::Immediate(out) => return Ok(out),
        PrepareSemanticRefsOutcome::Ready(p) => *p,
    };
    if let Some(out) = try_forward_cli_ipc(
        "semantic_refs",
        &mut prepared.payload,
        &prepared.cwd,
        &prepared.cfg,
        prepared.no_ipc,
    )
    .await
    {
        return Ok(out);
    }

    let out = crate::lsp_tools::run_semantic_refs_tool(
        Value::Object(prepared.payload),
        &prepared.cwd,
        prepared.cfg,
        Arc::new(TreeSitterAstAnalyzer),
        None,
    )
    .await;
    LspManager::global().shutdown_all().await;
    Ok(CliOutcome::from_tool_output(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::limits::resolve_inline_max_bytes;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[tokio::test]
    async fn single_file_scope_limits_fallback_while_paths_promotes_the_target() {
        let dir = std::env::temp_dir().join(format!("agyrs-semrefs-scope-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("api.ps1"), "function Read-Data { return 42 }\n").unwrap();
        std::fs::write(dir.join("caller.ps1"), "Read-Data\n").unwrap();
        std::fs::write(dir.join("another.ps1"), "Read-Data\n").unwrap();
        std::fs::write(dir.join("empty.ps1"), "Write-Output 1\n").unwrap();
        let cwd = dir.to_string_lossy();
        let base = vec_s(&["--cwd", &cwd, "--no-ipc", "--symbol", "Read-Data"]);
        let mut args = base.clone();
        args.extend(vec_s(&["--scope", "api.ps1"]));
        let scoped = run_semantic_refs_cli(&args, None).await.unwrap();
        assert_eq!(scoped.exit_code, 0, "{}", scoped.stderr);
        assert!(scoped.stdout.contains("[scoped]"), "{}", scoped.stdout);
        assert!(!scoped.stdout.contains("caller.ps1:1"), "{}", scoped.stdout);

        for (file, expected) in [("caller.ps1", "caller.ps1:1"), ("empty.ps1", "0/0 hits")] {
            let mut args = base.clone();
            args.extend(vec_s(&["--scope", file]));
            let scoped = run_semantic_refs_cli(&args, None).await.unwrap();
            assert_eq!(scoped.exit_code, 0, "{}", scoped.stderr);
            assert!(scoped.stdout.contains(expected), "{}", scoped.stdout);
            assert!(scoped.stdout.contains("[scoped]"), "{}", scoped.stdout);
            assert!(!scoped.stdout.contains("another.ps1"), "{}", scoped.stdout);
            assert!(!scoped.stdout.contains("api.ps1"), "{}", scoped.stdout);
        }

        let by_line = run_semantic_refs_cli(
            &vec_s(&["--cwd", &cwd, "--no-ipc", "--json-stdin"]),
            Some(r#"{"paths":["api.ps1"],"line":1}"#),
        )
        .await
        .unwrap();
        assert_eq!(by_line.exit_code, 0, "{}", by_line.stderr);
        assert!(
            by_line.stdout.contains("caller.ps1:1"),
            "{}",
            by_line.stdout
        );

        let mut args = base;
        args.push("--json-stdin".into());
        let promoted = run_semantic_refs_cli(&args, Some(r#"{"paths":["api.ps1"]}"#))
            .await
            .unwrap();
        assert_eq!(promoted.exit_code, 0, "{}", promoted.stderr);
        assert!(
            promoted.stdout.contains("caller.ps1:1"),
            "{}",
            promoted.stdout
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn semantic_refs_cli_disambiguates_dotted_symbol_vs_cwd_file_and_forwards_max_chars() {
        let dir = std::env::temp_dir().join(format!("agyrs-semrefs-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("mkdir src");
        std::fs::write(
            dir.join("widget.ts"),
            "export class Widget {\n  render() { return 1; }\n}\nexport function call(w: Widget) { return w.render(); }\n",
        )
        .expect("write widget.ts");
        let cwd = dir.to_string_lossy().into_owned();
        std::fs::write(
            dir.join("src/scoped.ts"),
            "export function scopedName() {}\n".repeat(100),
        )
        .unwrap();
        for scope in [vec!["--scope", "src"], vec!["./src"]] {
            let mut args = vec_s(&[
                "--cwd",
                &cwd,
                "--no-ipc",
                "--symbol",
                "scopedName",
                "--max-chars",
                "500",
            ]);
            args.extend(vec_s(&scope));
            let result = run_semantic_refs_cli(&args, None).await.unwrap();
            assert_eq!(result.exit_code, 0, "{}", result.stderr);
            assert!(
                result.stdout.contains("src/scoped.ts") && result.stdout.chars().count() <= 500,
                "{}",
                result.stdout
            );
        }
        let bad = run_semantic_refs_cli(
            &vec_s(&["--max-chars", "63", "--symbol", "foo", "--no-ipc"]),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(bad.exit_code, 2);
        let PrepareSemanticRefsOutcome::Ready(named_like_dir) =
            prepare_semantic_refs_cli(&vec_s(&["--cwd", &cwd, "widget.ts", "src"]), None)
                .await
                .unwrap()
        else {
            panic!("expected Ready");
        };
        assert_eq!(named_like_dir.payload["symbol"], "src");

        // 1. Dotted identifier not existing on disk in --cwd is treated as symbol, not file path.
        let PrepareSemanticRefsOutcome::Ready(dotted) = prepare_semantic_refs_cli(
            &vec_s(&["--cwd", &cwd, "--max-chars", "15000", "Widget.render"]),
            None,
        )
        .await
        .expect("parse dotted symbol") else {
            panic!("expected Ready");
        };
        assert!(dotted.payload.get("path").is_none(), "{:?}", dotted.payload);
        assert_eq!(dotted.payload.get("symbol"), Some(&json!("Widget.render")));
        assert_eq!(dotted.payload.get("max_chars"), Some(&json!(15000)));
        assert_eq!(
            dotted.cfg.inline_max_bytes,
            resolve_inline_max_bytes(None).max(15_000)
        );

        // 2. Existing bare filename under --cwd resolves as path (even though not in process cwd).
        let PrepareSemanticRefsOutcome::Ready(existing_file) =
            prepare_semantic_refs_cli(&vec_s(&["--cwd", &cwd, "widget.ts", "Widget.render"]), None)
                .await
                .expect("parse existing file")
        else {
            panic!("expected Ready");
        };
        assert_eq!(existing_file.payload.get("path"), Some(&json!("widget.ts")));
        assert_eq!(
            existing_file.payload.get("symbol"),
            Some(&json!("Widget.render"))
        );

        // 3. Existing bare filename with :line:col suffix under --cwd strips suffix into line/character.
        let PrepareSemanticRefsOutcome::Ready(with_pos) =
            prepare_semantic_refs_cli(&vec_s(&["--cwd", &cwd, "widget.ts:2:2"]), None)
                .await
                .expect("parse file:line:col")
        else {
            panic!("expected Ready");
        };
        assert_eq!(with_pos.payload.get("path"), Some(&json!("widget.ts")));
        assert_eq!(with_pos.payload.get("line"), Some(&json!(2)));
        assert_eq!(with_pos.payload.get("character"), Some(&json!(2)));

        // 4. End-to-end execution of `agyrs semantic-refs --cwd <dir> --no-ipc Widget.render`
        //    must fall back to AST symbol_refs cleanly instead of failing as a missing file path.
        let outcome = run_semantic_refs_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--no-ipc",
                "--max-chars",
                "1024",
                "Widget.render",
            ]),
            None,
        )
        .await
        .expect("run semantic-refs for dotted symbol");
        assert_eq!(
            outcome.exit_code, 0,
            "stdout={}, stderr={}",
            outcome.stdout, outcome.stderr
        );
        assert!(
            outcome.stdout.contains("widget.ts"),
            "expected widget.ts match in output:\n{}",
            outcome.stdout
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
