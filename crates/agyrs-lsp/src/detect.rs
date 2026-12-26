use crate::types::{LspDetectedServer, LspError, LspLanguage};
use agyrs_core::paths::{
    canonicalize_best_effort, find_git_root, get_home_dir, rel_posix_under,
    strip_windows_verbatim_if_short,
};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf, Prefix};

/// Resolves the project root for `file_or_dir` without crossing above `boundary_root`.
pub fn find_project_root(file_or_dir: &Path, lang: LspLanguage, boundary_root: &Path) -> PathBuf {
    let boundary = canonicalize_best_effort(boundary_root);
    let canon = canonicalize_best_effort(file_or_dir);
    let start_dir = if canon.is_file() {
        canon.parent().unwrap_or(&boundary)
    } else {
        canon.as_path()
    };

    if rel_posix_under(&boundary, start_dir).is_none() {
        return boundary;
    }

    let mut ancestors: Vec<PathBuf> = Vec::new();
    let mut cur = Some(start_dir);
    while let Some(dir) = cur {
        if rel_posix_under(&boundary, dir).is_none() {
            break;
        }
        ancestors.push(dir.to_path_buf());
        if dir == boundary {
            break;
        }
        cur = dir.parent();
    }

    match lang {
        LspLanguage::Rust => {
            let mut nearest_manifest: Option<PathBuf> = None;
            for dir in &ancestors {
                let manifest = dir.join("Cargo.toml");
                if manifest.is_file() {
                    if nearest_manifest.is_none() {
                        nearest_manifest = Some(dir.clone());
                    }
                    if let Ok(text) = std::fs::read_to_string(&manifest)
                        && text.contains("[workspace]")
                    {
                        return dir.clone();
                    }
                }
            }
            nearest_manifest.unwrap_or(boundary)
        }
        LspLanguage::TypeScript => {
            for marker in ["tsconfig.json", "jsconfig.json"] {
                if let Some(found) = ancestors.iter().find(|d| d.join(marker).is_file()) {
                    return found.clone();
                }
            }
            if let Some(found) = ancestors.iter().find(|d| d.join("package.json").is_file()) {
                return found.clone();
            }
            boundary
        }
        LspLanguage::Python => {
            for marker in [
                "pyrightconfig.json",
                "pyproject.toml",
                "setup.py",
                "setup.cfg",
            ] {
                if let Some(found) = ancestors.iter().find(|d| d.join(marker).is_file()) {
                    return found.clone();
                }
            }
            boundary
        }
        LspLanguage::Go => {
            if let Some(found) = ancestors.iter().rev().find(|d| d.join("go.work").is_file()) {
                return found.clone();
            }
            if let Some(found) = ancestors.iter().find(|d| d.join("go.mod").is_file()) {
                return found.clone();
            }
            boundary
        }
        LspLanguage::Cpp => ancestors
            .into_iter()
            .find(|dir| {
                [
                    "compile_commands.json",
                    "compile_flags.txt",
                    ".clangd",
                    "CMakeLists.txt",
                ]
                .iter()
                .any(|marker| dir.join(marker).is_file())
            })
            .unwrap_or(boundary),
    }
}

pub fn candidate_specs(lang: LspLanguage) -> &'static [(&'static str, &'static [&'static str])] {
    match lang {
        LspLanguage::Rust => &[("rust-analyzer", &[])],
        LspLanguage::TypeScript => &[("typescript-language-server", &["--stdio"])],
        LspLanguage::Python => &[
            ("basedpyright-langserver", &["--stdio"]),
            ("pyright-langserver", &["--stdio"]),
        ],
        LspLanguage::Go => &[("gopls", &[])],
        LspLanguage::Cpp => &[(
            "clangd",
            &["--background-index=false", "--enable-config=false"],
        )],
    }
}

/// Resolves the executable (and unwrapped Windows `.cmd` node target when applicable) for `lang`.
pub fn resolve_language_server(
    lang: LspLanguage,
    project_root: &Path,
) -> Result<LspDetectedServer, LspError> {
    let specs = candidate_specs(lang);

    if lang == LspLanguage::Cpp {
        return resolve_clangd(
            project_root,
            std::env::var_os(lang.env_override_var()).as_deref(),
            std::env::var_os("PATH").as_deref(),
        );
    }

    if let Some(raw_override) = std::env::var_os(lang.env_override_var()) {
        let trimmed = raw_override.to_string_lossy().trim().to_string();
        if !trimmed.is_empty() {
            let default_args: Vec<String> = specs
                .first()
                .map(|(_, args)| args.iter().map(|s| (*s).to_string()).collect())
                .unwrap_or_default();
            return resolve_explicit_override(lang, &trimmed, default_args, project_root);
        }
    }

    let search_dirs = build_search_dirs(lang, project_root);
    if lang == LspLanguage::TypeScript {
        return resolve_typescript_server(project_root, &search_dirs);
    }
    for (bin_name, extra_args) in specs {
        if let Some(exe_path) = find_windows_executable_in_dirs(bin_name, &search_dirs) {
            let base_args: Vec<String> = extra_args.iter().map(|s| (*s).to_string()).collect();
            return finalize_launch_spec(lang, bin_name, exe_path, base_args, project_root);
        }
    }

    let tried = specs
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ");
    Err(LspError::ServerNotInstalled {
        language: lang.as_str().to_string(),
        tried,
    })
}

fn resolve_clangd(
    project_root: &Path,
    configured: Option<&OsStr>,
    search_path: Option<&OsStr>,
) -> Result<LspDetectedServer, LspError> {
    let lang = LspLanguage::Cpp;
    let missing = |tried| LspError::ServerNotInstalled {
        language: lang.as_str().to_string(),
        tried,
    };
    // A broken explicit configuration must never select a different executable.
    if let Some(raw) = configured.filter(|value| !value.is_empty()) {
        let path = Path::new(raw);
        if !path.is_absolute() || !path.is_file() {
            return Err(missing(format!(
                "{} (absolute clangd executable)",
                lang.env_override_var()
            )));
        }
        return resolve_explicit_path(lang, path, project_root);
    }

    // PATH discovery accepts native binaries only. Resolve links before checking containment
    // so an external shim cannot redirect startup into the project.
    let project = canonicalize_best_effort(project_root);
    let boundary = find_git_root(&project).unwrap_or(project);
    for dir in search_path.into_iter().flat_map(std::env::split_paths) {
        if !is_drive_absolute(&dir) || rel_posix_under(&boundary, &dir).is_some() {
            continue;
        }
        let Ok(target) = std::fs::canonicalize(dir.join("clangd.exe")) else {
            continue;
        };
        let target = strip_windows_verbatim_if_short(target);
        if is_drive_absolute(&target)
            && target
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            && rel_posix_under(&boundary, &target).is_none()
            && target.is_file()
        {
            return resolve_explicit_path(lang, &target, project_root);
        }
    }
    Err(missing(format!(
        "{} or clangd.exe on PATH",
        lang.env_override_var()
    )))
}

fn is_drive_absolute(path: &Path) -> bool {
    path.is_absolute()
        && matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
}
fn resolve_typescript_server(
    project_root: &Path,
    search_dirs: &[PathBuf],
) -> Result<LspDetectedServer, LspError> {
    let ts_ls_exe = find_windows_executable_in_dirs("typescript-language-server", search_dirs);
    let tsserver = find_tsserver_js(project_root, ts_ls_exe.as_deref());

    if let Some(ref exe_path) = ts_ls_exe
        && let Some((tsserver_path, is_local)) = tsserver
    {
        let mut srv = finalize_launch_spec(
            LspLanguage::TypeScript,
            "typescript-language-server",
            exe_path.clone(),
            vec!["--stdio".to_string()],
            project_root,
        )?;
        if !is_local {
            srv.tsserver_path = Some(tsserver_path);
        }
        return Ok(srv);
    }

    if let Some(tsgo) = find_windows_executable_in_dirs("tsgo", search_dirs) {
        return finalize_launch_spec(
            LspLanguage::TypeScript,
            "tsgo",
            tsgo,
            vec!["--lsp".to_string(), "--stdio".to_string()],
            project_root,
        );
    }

    if let Some(native_tsc) = find_native_ts_lsp_exe(project_root) {
        return finalize_launch_spec(
            LspLanguage::TypeScript,
            "typescript-native-lsp",
            native_tsc,
            vec!["--lsp".to_string(), "--stdio".to_string()],
            project_root,
        );
    }

    if let Some(exe_path) = ts_ls_exe {
        return finalize_launch_spec(
            LspLanguage::TypeScript,
            "typescript-language-server",
            exe_path,
            vec!["--stdio".to_string()],
            project_root,
        );
    }

    Err(LspError::ServerNotInstalled {
        language: LspLanguage::TypeScript.as_str().to_string(),
        tried: "typescript-language-server, tsgo, typescript-native-lsp".to_string(),
    })
}

fn find_tsserver_js(project_root: &Path, ts_ls_exe: Option<&Path>) -> Option<(PathBuf, bool)> {
    let local = project_root
        .join("node_modules")
        .join("typescript")
        .join("lib")
        .join("tsserver.js");
    if local.is_file() {
        return Some((local, true));
    }
    if let Some(exe) = ts_ls_exe
        && let Some(dir) = exe.parent()
    {
        let sibling = dir
            .join("node_modules")
            .join("typescript")
            .join("lib")
            .join("tsserver.js");
        if sibling.is_file() {
            return Some((sibling, false));
        }
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let global = PathBuf::from(appdata)
            .join("npm")
            .join("node_modules")
            .join("typescript")
            .join("lib")
            .join("tsserver.js");
        if global.is_file() {
            return Some((global, false));
        }
    }
    None
}

fn find_native_ts_lsp_exe(project_root: &Path) -> Option<PathBuf> {
    let mut bases = vec![project_root.to_path_buf()];
    if let Some(appdata) = std::env::var_os("APPDATA") {
        bases.push(PathBuf::from(appdata).join("npm"));
    }
    let packages = if cfg!(target_arch = "aarch64") {
        ["typescript-win32-arm64", "typescript-win32-x64"]
    } else {
        ["typescript-win32-x64", "typescript-win32-arm64"]
    };
    for base in bases {
        for package in packages {
            for rel in [
                base.join("node_modules")
                    .join("typescript")
                    .join("node_modules")
                    .join("@typescript")
                    .join(package)
                    .join("lib")
                    .join("tsc.exe"),
                base.join("node_modules")
                    .join("@typescript")
                    .join(package)
                    .join("lib")
                    .join("tsc.exe"),
            ] {
                if rel.is_file() {
                    return Some(rel);
                }
            }
        }
    }
    None
}

pub fn resolve_explicit_path(
    lang: LspLanguage,
    exe_or_script: &Path,
    project_root: &Path,
) -> Result<LspDetectedServer, LspError> {
    let specs = candidate_specs(lang);
    let base_args: Vec<String> = specs
        .first()
        .map(|(_, args)| args.iter().map(|s| (*s).to_string()).collect())
        .unwrap_or_default();
    let server_name = exe_or_script
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(lang.as_str())
        .to_string();
    finalize_launch_spec(
        lang,
        &server_name,
        exe_or_script.to_path_buf(),
        base_args,
        project_root,
    )
}

/// Probes all supported languages under `workspace_root` without launching processes.
pub fn detect_available_servers(
    workspace_root: &Path,
) -> Vec<(LspLanguage, Option<LspDetectedServer>)> {
    [
        LspLanguage::Rust,
        LspLanguage::TypeScript,
        LspLanguage::Python,
        LspLanguage::Go,
        LspLanguage::Cpp,
    ]
    .into_iter()
    .map(|lang| {
        let root = find_project_root(workspace_root, lang, workspace_root);
        let detected = resolve_language_server(lang, &root).ok();
        (lang, detected)
    })
    .collect()
}

fn resolve_explicit_override(
    lang: LspLanguage,
    raw: &str,
    base_args: Vec<String>,
    project_root: &Path,
) -> Result<LspDetectedServer, LspError> {
    let candidate = PathBuf::from(raw);
    if candidate.components().count() > 1 || candidate.is_absolute() {
        if !candidate.is_file() {
            return Err(LspError::ServerNotInstalled {
                language: lang.as_str().to_string(),
                tried: raw.to_string(),
            });
        }
        let server_name = candidate
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(lang.as_str())
            .to_string();
        return finalize_launch_spec(lang, &server_name, candidate, base_args, project_root);
    }

    let search_dirs = build_search_dirs(lang, project_root);
    if let Some(exe_path) = find_windows_executable_in_dirs(raw, &search_dirs) {
        return finalize_launch_spec(lang, raw, exe_path, base_args, project_root);
    }
    Err(LspError::ServerNotInstalled {
        language: lang.as_str().to_string(),
        tried: raw.to_string(),
    })
}

fn finalize_launch_spec(
    language: LspLanguage,
    server_name: &str,
    exe_path: PathBuf,
    base_args: Vec<String>,
    project_root: &Path,
) -> Result<LspDetectedServer, LspError> {
    let ext = exe_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());

    match ext.as_deref() {
        Some("mjs" | "js" | "cjs") => {
            let node =
                find_node_executable(exe_path.parent()).ok_or_else(|| LspError::SpawnFailed {
                    server: server_name.to_string(),
                    reason: "node.exe not found on PATH to run JS LSP script".to_string(),
                })?;
            let mut args = vec![exe_path.to_string_lossy().into_owned()];
            args.extend(base_args);
            Ok(LspDetectedServer {
                language,
                server_name: server_name.to_string(),
                program: node,
                args,
                project_root: project_root.to_path_buf(),
                unwrapped_shim: Some(exe_path),
                tsserver_path: None,
            })
        }
        Some("cmd" | "bat") => {
            if let Some((node, script)) = unwrap_npm_cmd_shim(&exe_path) {
                let mut args = vec![script.to_string_lossy().into_owned()];
                args.extend(base_args);
                return Ok(LspDetectedServer {
                    language,
                    server_name: server_name.to_string(),
                    program: node,
                    args,
                    project_root: project_root.to_path_buf(),
                    unwrapped_shim: Some(exe_path),
                    tsserver_path: None,
                });
            }
            let comspec = std::env::var_os("COMSPEC")
                .map(PathBuf::from)
                .filter(|p| p.is_file())
                .unwrap_or_else(|| PathBuf::from("cmd.exe"));
            let cmd_tail = build_cmd_batch_tail(&exe_path, &base_args, server_name)?;
            let args = vec![
                "/d".to_string(),
                "/e:on".to_string(),
                "/v:off".to_string(),
                "/s".to_string(),
                "/c".to_string(),
                cmd_tail,
            ];
            Ok(LspDetectedServer {
                language,
                server_name: server_name.to_string(),
                program: comspec,
                args,
                project_root: project_root.to_path_buf(),
                unwrapped_shim: None,
                tsserver_path: None,
            })
        }
        _ => Ok(LspDetectedServer {
            language,
            server_name: server_name.to_string(),
            program: exe_path,
            args: base_args,
            project_root: project_root.to_path_buf(),
            unwrapped_shim: None,
            tsserver_path: None,
        }),
    }
}

/// Parses standard npm-generated `.cmd` shims containing `"%dp0%\node_modules\...\file.(m|c)?js"`.
pub fn unwrap_npm_cmd_shim(cmd_path: &Path) -> Option<(PathBuf, PathBuf)> {
    let shim_dir = cmd_path.parent()?;
    let content = std::fs::read_to_string(cmd_path).ok()?;
    let script_rel = extract_dp0_js_target(&content)?;
    let script_abs = canonicalize_best_effort(&shim_dir.join(script_rel));
    if !script_abs.is_file() {
        return None;
    }
    let node = find_node_executable(Some(shim_dir))?;
    Some((node, script_abs))
}

fn extract_dp0_js_target(shim_text: &str) -> Option<String> {
    for marker in ["%dp0%\\", "%dp0%/", "%~dp0\\", "%~dp0"] {
        let mut search_from = 0usize;
        while let Some(rel_idx) = shim_text[search_from..].find(marker) {
            let after_start = search_from + rel_idx + marker.len();
            let after = &shim_text[after_start..];
            let end = after.find(['"', '\'', '\r', '\n']).unwrap_or(after.len());
            let rel = after[..end].trim();
            let lower = rel.to_ascii_lowercase();
            if (lower.ends_with(".mjs") || lower.ends_with(".js") || lower.ends_with(".cjs"))
                && !rel.contains('%')
            {
                return Some(rel.to_string());
            }
            search_from = after_start;
        }
    }
    None
}

fn find_node_executable(preferred_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = preferred_dir {
        let sibling = dir.join("node.exe");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("node.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn build_search_dirs(lang: LspLanguage, project_root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    match lang {
        LspLanguage::TypeScript => dirs.push(project_root.join("node_modules").join(".bin")),
        LspLanguage::Python => {
            dirs.push(project_root.join(".venv").join("Scripts"));
            dirs.push(project_root.join("venv").join("Scripts"));
            dirs.push(project_root.join("node_modules").join(".bin"));
        }
        LspLanguage::Rust | LspLanguage::Go | LspLanguage::Cpp => {}
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path_var));
    }

    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join("npm"));
    }
    if let Some(home) = get_home_dir() {
        dirs.push(home.join(".cargo").join("bin"));
        dirs.push(home.join("go").join("bin"));
        dirs.push(home.join(".local").join("bin"));
    }
    dirs
}

fn build_cmd_batch_tail(
    batch_path: &Path,
    base_args: &[String],
    server_name: &str,
) -> Result<String, LspError> {
    let batch_str = batch_path.to_str().ok_or_else(|| LspError::SpawnFailed {
        server: server_name.to_string(),
        reason: "batch shim path must be valid UTF-8".to_string(),
    })?;
    if batch_str.is_empty()
        || batch_str.ends_with('\\')
        || batch_str
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '%' | '!'))
    {
        return Err(LspError::SpawnFailed {
            server: server_name.to_string(),
            reason: format!("unsafe characters in batch shim path: {batch_str}"),
        });
    }
    // `cmd.exe /S /C` strips the first and last `"` when quotes are present, so wrap the full
    // inner command in an extra pair of quotes (`""batch_path" arg..."`).
    let mut out = String::with_capacity(batch_str.len() + 16);
    out.push_str("\"\"");
    out.push_str(batch_str);
    out.push('"');
    for arg in base_args {
        out.push(' ');
        append_cmd_batch_arg(&mut out, arg, server_name)?;
    }
    out.push('"');
    Ok(out)
}

fn append_cmd_batch_arg(out: &mut String, arg: &str, server_name: &str) -> Result<(), LspError> {
    if arg
        .chars()
        .any(|c| matches!(c, '"' | '\r' | '\n' | '\0') || (c.is_control() && c != '\t'))
    {
        return Err(LspError::SpawnFailed {
            server: server_name.to_string(),
            reason: "batch shim argument contains unsupported quote or control character"
                .to_string(),
        });
    }
    let needs_quote = arg.is_empty()
        || arg.chars().any(|c| {
            matches!(
                c,
                ' ' | '\t' | '&' | '|' | '<' | '>' | '(' | ')' | '^' | '%' | '!' | ';' | ',' | '='
            )
        });
    if !needs_quote {
        out.push_str(arg);
        return Ok(());
    }
    out.push('"');
    for ch in arg.chars() {
        if ch == '%' {
            out.push_str("%%cd:~,%");
        } else {
            out.push(ch);
        }
    }
    let trailing_slashes = arg.bytes().rev().take_while(|&b| b == b'\\').count();
    for _ in 0..trailing_slashes {
        out.push('\\');
    }
    out.push('"');
    Ok(())
}

fn find_windows_executable_in_dirs(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let has_known_ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "exe" | "cmd" | "bat" | "mjs" | "js" | "cjs"
            )
        });

    for dir in dirs {
        if has_known_ext {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
            continue;
        }
        for ext in [".exe", ".cmd", ".bat"] {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn clangd_uses_trusted_path_entries_in_order_and_honors_explicit_configuration() {
        let root = std::env::temp_dir().join(format!("agyrs-clangd-{}", std::process::id()));
        let project = root.join("project");
        let wrappers = root.join("wrappers");
        let first = root.join("first installation");
        let second = root.join("second");
        for dir in [&project, &wrappers, &first, &second] {
            fs::create_dir_all(dir).unwrap();
        }
        for dir in [&project, &first, &second] {
            fs::write(dir.join("clangd.exe"), b"").unwrap();
        }
        fs::write(wrappers.join("clangd.cmd"), b"").unwrap();
        let untrusted = [Path::new(""), Path::new("."), &project, &wrappers];
        let skipped = std::env::join_paths(untrusted).unwrap();
        assert!(resolve_clangd(&project, None, Some(&skipped)).is_err());
        let path =
            std::env::join_paths(untrusted.into_iter().chain([first.as_path(), &second])).unwrap();
        let detected = resolve_clangd(&project, None, Some(&path)).unwrap();
        assert_eq!(
            detected.program,
            canonicalize_best_effort(&first.join("clangd.exe"))
        );
        assert_eq!(
            detected.args,
            ["--background-index=false", "--enable-config=false"]
        );
        assert!(detected.unwrapped_shim.is_none());
        let explicit = second.join("clangd.exe");
        let configured = resolve_clangd(&project, Some(explicit.as_os_str()), Some(&path)).unwrap();
        assert_eq!(configured.program, explicit);
        assert_eq!(configured.args, detected.args);
        for invalid in [
            Path::new("clangd.exe"),
            &second.join("missing.exe"),
            &second,
        ] {
            assert!(resolve_clangd(&project, Some(invalid.as_os_str()), Some(&path)).is_err());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unwrap_npm_cmd_shim_extracts_js_target_with_sibling_node() {
        let dir = std::env::temp_dir().join(format!("agyrs-lsp-shim-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mod_dir = dir.join("node_modules").join("demo-lsp");
        fs::create_dir_all(&mod_dir).expect("create mod dir");
        fs::write(dir.join("node.exe"), b"").expect("create fake node");
        fs::write(mod_dir.join("cli.mjs"), b"// mock").expect("create cli.mjs");
        let shim = dir.join("demo-lsp.cmd");
        fs::write(
            &shim,
            "@ECHO off\r\n\"%_prog%\"  \"%dp0%\\node_modules\\demo-lsp\\cli.mjs\" %*\r\n",
        )
        .expect("write shim");

        let (node, script) = unwrap_npm_cmd_shim(&shim).expect("unwrap npm shim");
        assert!(node.ends_with("node.exe"));
        assert!(script.ends_with("cli.mjs"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unwrap_npm_cmd_shim_skips_node_exe_header_in_real_npm_shim() {
        let dir =
            std::env::temp_dir().join(format!("agyrs-lsp-real-npm-shim-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mod_dir = dir.join("node_modules").join("basedpyright");
        fs::create_dir_all(&mod_dir).expect("create mod dir");
        fs::write(dir.join("node.exe"), b"").expect("create fake node");
        fs::write(mod_dir.join("langserver.index.js"), b"// mock").expect("create langserver");
        let shim = dir.join("basedpyright-langserver.cmd");
        let real_shim = concat!(
            "@ECHO off\r\n",
            "GOTO start\r\n",
            ":find_dp0\r\n",
            "SET dp0=%~dp0\r\n",
            "EXIT /b\r\n",
            ":start\r\n",
            "SETLOCAL\r\n",
            "CALL :find_dp0\r\n",
            "\r\n",
            "IF EXIST \"%dp0%\\node.exe\" (\r\n",
            "  SET \"_prog=%dp0%\\node.exe\"\r\n",
            ") ELSE (\r\n",
            "  SET \"_prog=node\"\r\n",
            "  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n",
            ")\r\n",
            "\r\n",
            "endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\basedpyright\\langserver.index.js\" %*\r\n",
        );
        fs::write(&shim, real_shim).expect("write real npm shim");

        let (node, script) = unwrap_npm_cmd_shim(&shim).expect("unwrap real npm shim");
        assert!(node.ends_with("node.exe"));
        assert!(script.ends_with("langserver.index.js"));
        assert_eq!(
            extract_dp0_js_target("@\"%~dp0\\cli.mjs"),
            Some("cli.mjs".to_string())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_typescript_prefers_target_architecture_and_keeps_local_fallback() {
        let dir = std::env::temp_dir().join(format!("agyrs-ts-native-{}", std::process::id()));
        let modules = dir.join("node_modules");
        let arm = modules.join("@typescript/typescript-win32-arm64/lib/tsc.exe");
        let x64 =
            modules.join("typescript/node_modules/@typescript/typescript-win32-x64/lib/tsc.exe");
        for exe in [&arm, &x64] {
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::write(exe, b"").unwrap();
        }
        let (native, fallback) = if cfg!(target_arch = "aarch64") {
            (arm, x64)
        } else {
            (x64, arm)
        };
        assert_eq!(find_native_ts_lsp_exe(&dir).as_ref(), Some(&native));
        fs::remove_file(native).unwrap();
        assert_eq!(find_native_ts_lsp_exe(&dir), Some(fallback));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn windows_executable_lookup_ignores_extensionless_sh_wrapper() {
        let dir = std::env::temp_dir().join(format!("agyrs-lsp-ext-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create dir");
        fs::write(dir.join("typescript-language-server"), b"#!/bin/sh\n").expect("sh shim");
        fs::write(dir.join("typescript-language-server.cmd"), b"@ECHO off\n").expect("cmd shim");

        let found = find_windows_executable_in_dirs(
            "typescript-language-server",
            std::slice::from_ref(&dir),
        )
        .expect("find .cmd");
        assert_eq!(
            found.file_name().and_then(|s| s.to_str()),
            Some("typescript-language-server.cmd")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_npm_cmd_with_spaces_quotes_for_cmd_s_flag() {
        let dir = std::env::temp_dir().join(format!("agyrs lsp cmd space {}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create spaced dir");
        let cmd_path = dir.join("my lsp wrapper.cmd");
        fs::write(&cmd_path, "@ECHO off\r\necho ok\r\n").expect("write non-npm cmd");

        let ts_spec =
            resolve_explicit_path(LspLanguage::TypeScript, &cmd_path, &dir).expect("ts cmd spec");
        assert!(ts_spec.unwrapped_shim.is_none());
        assert_eq!(&ts_spec.args[..5], &["/d", "/e:on", "/v:off", "/s", "/c"]);
        assert_eq!(
            ts_spec.args[5],
            format!("\"\"{}\" --stdio\"", cmd_path.display())
        );

        let rs_spec =
            resolve_explicit_path(LspLanguage::Rust, &cmd_path, &dir).expect("rust cmd spec");
        assert_eq!(rs_spec.args[5], format!("\"\"{}\"\"", cmd_path.display()));

        let _ = fs::remove_dir_all(&dir);
    }
}
