use crate::dep_graph::CargoWorkspace;
use crate::workspace_io::read_bounded_text;
use agyrs_core::toml::{CargoManifestInfo, parse_cargo_toml_str};
use rayon::prelude::*;
use serde_json::Value;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

const MAX_MANIFEST: u64 = 512 * 1024;
pub(super) const PYTEST_MARKERS: &[&str] = &["pyproject.toml", "pytest.ini", "setup.cfg"];
const BUN_MARKERS: &[&str] = &["bunfig.toml", "bun.lock", "bun.lockb"];

/// The suggestions are copied to both Bash and PowerShell. Emit only arguments
/// that have identical literal meaning in both, and quote spaces.
fn argument(s: &str) -> Option<String> {
    if s.is_empty()
        || s.starts_with('-')
        || !s
            .chars()
            .all(|c| c.is_alphanumeric() || " ._/:@+-".contains(c))
    {
        return None;
    }
    Some(if s.contains(' ') {
        format!("\"{s}\"")
    } else {
        s.to_owned()
    })
}

fn from_directory(root: &Path, dir: &Path, command: String) -> Option<String> {
    let rel = dir.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
    if rel.is_empty() {
        Some(command)
    } else {
        Some(format!(
            "cd {} && {command}",
            argument(&format!("./{rel}"))?
        ))
    }
}

pub(super) fn nearest_manifest(root: &Path, path: &Path, name: &str) -> Option<PathBuf> {
    path.parent()?
        .ancestors()
        .take_while(|p| p.starts_with(root))
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

fn has_cargo_manifest(dir: &Path) -> bool {
    dir.join("Cargo.toml").is_file()
}

pub(super) fn nearest_python_project_dir(root: &Path, path: &Path) -> Option<PathBuf> {
    path.parent()?
        .ancestors()
        .take_while(|p| p.starts_with(root))
        .find(|dir| PYTEST_MARKERS.iter().any(|m| dir.join(m).is_file()))
        .map(Path::to_path_buf)
}

fn parse_leading_major(s: &str) -> Option<u32> {
    let trimmed = s.trim().trim_start_matches(['v', 'V']);
    let digits_end = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits_end == 0 {
        return None;
    }
    trimmed[..digits_end].parse().ok()
}

fn node_engines_supports_native_ts(spec: &str) -> bool {
    let mut saw_branch = false;
    for branch in spec.split("||") {
        let branch = branch.trim();
        if branch.is_empty() {
            return false;
        }
        saw_branch = true;
        if let Some((low, _)) = branch.split_once(" - ") {
            if parse_leading_major(low).is_none_or(|m| m < 22) {
                return false;
            }
            continue;
        }
        let mut tokens = branch.split_whitespace();
        let mut branch_ok = false;
        while let Some(tok) = tokens.next() {
            if tok == "<" || tok == "<=" {
                let _ = tokens.next();
                continue;
            }
            if tok.starts_with('<') {
                continue;
            }
            let ver = if matches!(tok, ">=" | ">" | "=" | "^" | "~") {
                match tokens.next() {
                    Some(next) => next,
                    None => continue,
                }
            } else {
                tok.trim_start_matches(['>', '=', '^', '~'])
            };
            if parse_leading_major(ver).is_some_and(|m| m >= 22) {
                branch_ok = true;
            }
        }
        if !branch_ok {
            return false;
        }
    }
    saw_branch
}

struct JsPackage {
    name: Option<String>,
    runner: Option<&'static str>,
    node_native_ts: Option<bool>,
}

fn parse_js_package(manifest: &Path) -> Option<JsPackage> {
    let doc: Value = serde_json::from_str(&read_bounded_text(manifest, MAX_MANIFEST)?).ok()?;
    let script = doc
        .pointer("/scripts/test")
        .and_then(Value::as_str)
        .unwrap_or("");
    let declares = |name: &str| {
        ["dependencies", "devDependencies"]
            .iter()
            .any(|key| doc[key].get(name).is_some())
    };
    let runner = if script.contains("vitest") {
        Some("npx --no-install vitest run")
    } else if script.contains("jest") {
        Some("npx --no-install jest --runTestsByPath")
    } else if script.contains("bun test") {
        Some("bun test")
    } else if script.contains("tsx --test")
        || ((script.contains("--import tsx") || script.contains("--import=tsx"))
            && script.contains("--test"))
    {
        Some("npx --no-install tsx --test")
    } else if script.contains("node --experimental-strip-types --test")
        || script.contains("node --test --experimental-strip-types")
    {
        Some("node --experimental-strip-types --test")
    } else if script.contains("node --test") {
        Some("node --test")
    } else if declares("vitest") {
        Some("npx --no-install vitest run")
    } else if declares("jest") {
        Some("npx --no-install jest --runTestsByPath")
    } else if declares("tsx") {
        Some("npx --no-install tsx --test")
    } else if declares("bun-types") || declares("@types/bun") {
        Some("bun test")
    } else {
        None
    };
    let node_native_ts = doc
        .pointer("/engines/node")
        .and_then(Value::as_str)
        .map(node_engines_supports_native_ts);
    let name = doc
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| {
            s.len() <= 100
                && s.chars()
                    .all(|c| c.is_alphanumeric() || "@/_-.".contains(c))
        })
        .map(str::to_owned);
    Some(JsPackage {
        name,
        runner,
        node_native_ts,
    })
}

pub(super) struct Check {
    pub text: String,
    pub covered_by: Vec<String>,
}

impl Check {
    pub fn new(text: String) -> Self {
        Self {
            text,
            covered_by: Vec::new(),
        }
    }
}

struct CargoPackage {
    command: String,
    default_tests: bool,
    has_lib: bool,
}

impl CargoPackage {
    fn new(
        root: &Path,
        dir: &Path,
        workspace: &CargoWorkspace,
        info: &CargoManifestInfo,
        raw: &str,
    ) -> Option<Self> {
        let pkg = argument(info.package_name.as_deref()?)?;
        let command = format!("cargo test -p {pkg}");
        let command = if workspace.contains(root, dir) {
            command
        } else {
            from_directory(root, dir, command)?
        };
        let default_tests = !raw.lines().any(|line| {
            line.contains("required-features") || line.contains("test") && line.contains("false")
        });
        let has_lib = dir
            .join(info.lib_path.as_deref().unwrap_or("src/lib.rs"))
            .is_file();
        Some(Self {
            command,
            default_tests,
            has_lib,
        })
    }
}

pub(super) struct Packages<'a> {
    root: &'a Path,
    workspace: CargoWorkspace,
    cargo: HashMap<PathBuf, Option<CargoPackage>>,
    // Sibling directories share presence probes. Files in the same directory
    // also reuse the nearest manifest until the next selection pass.
    cargo_probes: HashMap<PathBuf, bool>,
    cargo_manifests: HashMap<PathBuf, Option<PathBuf>>,
    js: HashMap<PathBuf, Option<JsPackage>>,
}

impl<'a> Packages<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        let mut workspace = CargoWorkspace::default();
        let mut cargo = HashMap::new();
        let manifest = root.join("Cargo.toml");
        if let Some(raw) = read_bounded_text(&manifest, MAX_MANIFEST) {
            let info = parse_cargo_toml_str(&raw);
            if info.is_workspace {
                workspace = CargoWorkspace::new(&info);
            }
            cargo.insert(
                manifest,
                CargoPackage::new(root, root, &workspace, &info, &raw),
            );
        }
        Self {
            root,
            workspace,
            cargo,
            cargo_probes: HashMap::new(),
            cargo_manifests: HashMap::new(),
            js: HashMap::new(),
        }
    }

    pub(super) fn cargo_manifest(&mut self, path: &Path) -> Option<PathBuf> {
        let dir = path.parent()?;
        if let Some(manifest) = self.cargo_manifests.get(dir) {
            return manifest.clone();
        }
        let manifest = dir
            .ancestors()
            .take_while(|p| p.starts_with(self.root))
            .find(|ancestor| {
                *self
                    .cargo_probes
                    .entry(ancestor.to_path_buf())
                    .or_insert_with(|| has_cargo_manifest(ancestor))
            })
            .map(|ancestor| ancestor.join("Cargo.toml"));
        self.cargo_manifests
            .insert(dir.to_owned(), manifest.clone());
        manifest
    }

    // Probe each directory once in parallel. Only misses need another level.
    pub(super) fn cache_cargo_manifests(&mut self, sources: &[String], deadline: Instant) {
        let mut dirs: HashSet<_> = sources
            .iter()
            .filter(|rel| rel.ends_with(".rs"))
            .filter_map(|rel| Path::new(rel).parent())
            .collect::<HashSet<_>>()
            .into_iter()
            .map(|rel| self.root.join(rel))
            .filter(|dir| dir.starts_with(self.root))
            .collect();
        while !dirs.is_empty() && Instant::now() < deadline {
            let probes: Vec<_> = dirs
                .par_drain()
                .filter(|dir| !self.cargo_probes.contains_key(dir) && Instant::now() < deadline)
                .map(|dir| {
                    let found = has_cargo_manifest(&dir);
                    (dir, found)
                })
                .collect();
            for (dir, found) in probes {
                if !found
                    && dir != self.root
                    && let Some(parent) = dir.parent()
                {
                    dirs.insert(parent.to_owned());
                }
                self.cargo_probes.insert(dir, found);
            }
        }
    }

    pub(super) fn rust(&mut self, rel: &str) -> Option<(Check, bool)> {
        let path = self.root.join(rel);
        let manifest = self.cargo_manifest(&path)?;
        let dir = manifest.parent()?;
        let package = self
            .cargo
            .entry(manifest.clone())
            .or_insert_with(|| {
                let raw = read_bounded_text(&manifest, MAX_MANIFEST)?;
                let info = parse_cargo_toml_str(&raw);
                CargoPackage::new(self.root, dir, &self.workspace, &info, &raw)
            })
            .as_ref()?;
        let local = path.strip_prefix(dir).ok()?;
        let target = integration_target(local).filter(|_| path.is_file());
        let mut check = Check::new(package.command.clone());
        if let Some(target) = target {
            check
                .text
                .push_str(&format!(" --test {}", argument(target)?));
        } else if local.starts_with("tests") {
            check.text.push_str(" --tests");
        } else if local != Path::new("src/main.rs")
            && !local.starts_with("src/bin")
            && package.has_lib
        {
            check.text.push_str(" --lib");
        }
        if package.default_tests && check.text != package.command {
            if !check.text.ends_with(" --tests") {
                check
                    .covered_by
                    .push(format!("{} --tests", package.command));
            }
            check.covered_by.push(package.command.clone());
        }
        Some((check, target.is_some()))
    }

    pub(super) fn js(&mut self, rel: &str) -> Option<(String, Option<String>)> {
        let root = self.root;
        let path = root.join(rel);
        let mut nearest_dir: Option<&Path> = None;
        let mut bun_dir: Option<&Path> = None;
        let mut package_name: Option<String> = None;
        let mut node_native_ts: Option<bool> = None;
        let mut resolved: Option<(&Path, &'static str)> = None;

        for ancestor in path
            .parent()?
            .ancestors()
            .take_while(|p| p.starts_with(root))
        {
            if bun_dir.is_none() && BUN_MARKERS.iter().any(|m| ancestor.join(m).is_file()) {
                bun_dir = Some(ancestor);
            }
            let manifest = ancestor.join("package.json");
            if !manifest.is_file() {
                continue;
            }
            if nearest_dir.is_none() {
                nearest_dir = Some(ancestor);
            }
            let package = match self.js.entry(manifest) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let parsed = parse_js_package(entry.key());
                    entry.insert(parsed)
                }
            };
            if let Some(pkg) = package.as_ref() {
                if package_name.is_none() {
                    package_name = pkg.name.clone();
                }
                if node_native_ts.is_none() {
                    node_native_ts = pkg.node_native_ts;
                }
                if let Some(runner) = pkg.runner {
                    resolved = Some((ancestor, runner));
                    break;
                }
            }
        }

        let (dir, runner) = resolved.or_else(|| {
            if let Some(bun_root) = bun_dir {
                return Some((bun_root, "bun test"));
            }
            let ext = path.extension()?.to_str()?;
            if matches!(ext, "js" | "mjs" | "cjs")
                || (matches!(ext, "ts" | "mts" | "cts") && node_native_ts == Some(true))
            {
                Some((nearest_dir.unwrap_or(root), "node --test"))
            } else {
                None
            }
        })?;
        let subpath = path.strip_prefix(dir).ok()?.to_str()?.replace('\\', "/");
        let cmd = from_directory(
            root,
            dir,
            format!("{runner} {}", argument(&format!("./{subpath}"))?),
        )?;
        Some((cmd, package_name))
    }

    pub(super) fn pytest(&self, rel: &str) -> Option<String> {
        let path = self.root.join(rel);
        let project_dir = nearest_python_project_dir(self.root, &path);
        let dir = project_dir.as_deref().unwrap_or(self.root);
        let subpath = path.strip_prefix(dir).ok()?.to_str()?.replace('\\', "/");
        from_directory(
            self.root,
            dir,
            format!("pytest {}", argument(&format!("./{subpath}"))?),
        )
    }

    pub(super) fn go(&self, rel: &str) -> Option<Check> {
        let path = self.root.join(rel);
        let module = nearest_manifest(self.root, &path, "go.mod")?;
        let dir = module.parent()?;
        let pkg_dir = path.parent()?;
        let package = if pkg_dir.is_dir() { pkg_dir } else { dir }
            .strip_prefix(dir)
            .ok()?;
        let command = |path: &Path| {
            let pkg = path.to_str()?.replace('\\', "/");
            let pattern = if pkg.is_empty() {
                "./...".into()
            } else {
                format!("./{pkg}/...")
            };
            from_directory(self.root, dir, format!("go test {}", argument(&pattern)?))
        };
        let mut check = Check::new(command(package)?);
        for ancestor in package.ancestors() {
            let Some(name) = ancestor.file_name().and_then(|name| name.to_str()) else {
                break;
            };
            if name.starts_with(['.', '_']) || matches!(name, "testdata" | "vendor") {
                break;
            }
            if let Some(parent) = ancestor.parent().and_then(command) {
                check.covered_by.push(parent);
            }
        }
        Some(check)
    }
}

pub(super) fn integration_target(local: &Path) -> Option<&str> {
    let rest = local.strip_prefix("tests").ok()?;
    if rest.extension()?.to_str()? != "rs" {
        return None;
    }
    if rest.components().count() == 1 {
        rest.file_stem()?.to_str()
    } else if rest.components().count() == 2 && rest.file_name()? == "main.rs" {
        rest.parent()?.file_name()?.to_str()
    } else {
        None
    }
}
