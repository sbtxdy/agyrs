mod links;

use crate::dep_graph::call_cache::ParsedFile;
use crate::dep_graph::{
    ManifestFingerprints, cache::CachedRepoDepGraph, is_dep_graph_manifest_rel,
    resolve::ImportResolver, snapshot_manifest_fingerprints,
};
use crate::identity::{Bindings, Resolution};
use crate::workspace_io::read_current_text;
use agyrs_core::ignore_rules::build_repo_walk_builder;
use agyrs_core::lang::{FileLang, detect_file_lang, powershell_command_name};
use agyrs_core::paths::{canonicalize_best_effort, find_git_root, join_posix, rel_posix_under};
use agyrs_core::rev::content_rev;
use agyrs_core::workspace::{FileChangeStamp, RepoHandle, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, CallDispatch, CallFunction, CallSite};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

const MAX_FILES: usize = crate::diff_impact::callers::MAX_CALLER_SCAN_FILES;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 150_000;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug)]
pub struct Source {
    pub path: PathBuf,
    pub root: PathBuf,
    pub display: String,
    pub revision: String,
    relative: String,
    bindings: Arc<Bindings>,
    pub family: FileLang,
}

impl Source {
    fn lookup_key(&self, name: &str) -> (FileLang, String) {
        let name = if self.family == FileLang::PowerShell {
            powershell_command_name(name).to_lowercase()
        } else {
            name.to_owned()
        };
        (self.family, name)
    }

    fn evidence(
        &self,
        caller: &CallFunction,
        site: &CallSite,
        file: &Source,
        candidate: &CallFunction,
    ) -> Resolution {
        let qualifier = match site.qualifier.as_deref() {
            Some("Self") => caller.owner.as_deref(),
            other => other,
        };
        let location = (site.line, site.byte_column0);
        if let Some(scope) = &candidate.local_scope {
            return if file.path == self.path && qualifier.is_none() && scope.contains(&location) {
                Resolution::Local
            } else {
                Resolution::Unrelated
            };
        }
        let module = qualifier.and_then(|path| path.rsplit("::").next());
        if let Some(scope) = &candidate.module_scope {
            let same_file = file.path == self.path;
            if same_file
                && matches!(qualifier, None | Some("self"))
                && scope.contains(&location)
                && caller
                    .module_scope
                    .as_ref()
                    .is_none_or(|caller_scope| caller_scope == scope)
            {
                return Resolution::SameModule;
            }
            let imported = module.or_else(|| self.bindings.imported_module(&site.name));
            if imported != candidate.owner.as_deref() {
                return Resolution::Unrelated;
            }
            if same_file || qualifier.is_some() {
                return Resolution::Bound;
            }
        } else if let Some(owner) = &candidate.owner {
            return if module == Some(owner) {
                Resolution::Bound
            } else if qualifier.is_some() || self.family == FileLang::Rust {
                Resolution::Unrelated
            } else {
                Resolution::Unknown
            };
        }
        if file.root != self.root {
            return Resolution::Unknown;
        }
        self.bindings
            .resolve(&self.relative, &file.relative, &site.name, qualifier)
    }
}

#[derive(Debug)]
pub struct Function {
    pub file: usize,
    pub definition: CallFunction,
    pub utf16_column0: usize,
    pub incoming: Vec<Edge>,
    pub outgoing: Vec<Edge>,
    pub issues: BTreeSet<&'static str>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Edge {
    pub target: usize,
    pub line: usize,
}

#[derive(Debug, Default)]
pub struct Graph {
    pub sources: Vec<Source>,
    pub functions: Vec<Function>,
    pub partial: bool,
    pub reverse_issues: BTreeSet<&'static str>,
}

fn family(path: &Path) -> Option<FileLang> {
    match detect_file_lang(path)? {
        FileLang::JavaScript | FileLang::Tsx | FileLang::TypeScript => Some(FileLang::TypeScript),
        FileLang::C | FileLang::Cpp => Some(FileLang::Cpp),
        lang @ (FileLang::Rust
        | FileLang::Python
        | FileLang::Go
        | FileLang::Java
        | FileLang::CSharp
        | FileLang::Ruby
        | FileLang::PowerShell
        | FileLang::Php) => Some(lang),
        _ => None,
    }
}

fn is_trace_config(path: &str) -> bool {
    is_dep_graph_manifest_rel(path)
        || matches!(
            path.rsplit('/').next(),
            Some("pyproject.toml" | "setup.py" | "setup.cfg")
        )
}

fn reuse_cached_resolver(
    known: HashSet<String>,
    cached: Arc<ImportResolver>,
) -> Result<(Arc<ImportResolver>, bool), HashSet<String>> {
    let catalog = cached.known_files();
    if catalog == &known {
        return Ok((cached, false));
    }
    // Even files outside trace's language set can shadow a target, e.g.
    // api.vue before api/index.ts. Use exactly the cold walk's candidates.
    if !catalog
        .symmetric_difference(&known)
        .any(|path| is_trace_config(path))
    {
        return Ok((Arc::new(cached.with_updated_known_files(known)), true));
    }
    Err(known)
}

#[cfg(test)]
fn resolver_for_walk(
    root: &Path,
    known: HashSet<String>,
    cached: Option<Arc<ImportResolver>>,
) -> Arc<ImportResolver> {
    let known = match cached {
        Some(resolver) => match reuse_cached_resolver(known, resolver) {
            Ok((resolver, _)) => return resolver,
            Err(known) => known,
        },
        None => known,
    };
    Arc::new(ImportResolver::build(root, known))
}

fn snapshot_trace_manifests(root: &Path, known: &HashSet<String>) -> ManifestFingerprints {
    let manifest_paths: Vec<PathBuf> = known
        .iter()
        .filter(|rel| is_dep_graph_manifest_rel(rel))
        .map(|rel| root.join(rel))
        .collect();
    snapshot_manifest_fingerprints(root, &manifest_paths)
}

fn resolve_for_root(
    root: &Path,
    known: HashSet<String>,
    cache: Option<&TraceCache>,
    can_store: bool,
) -> Arc<ImportResolver> {
    let Some(cache) = cache.filter(|cache| cache.prefix.is_empty()) else {
        return Arc::new(ImportResolver::build(root, known));
    };
    let link_cache = cache.repo.dep_graph_extension(links::LinkCache::default);
    let own = link_cache.fresh_resolver(root);
    let from_own = own.is_some();
    let cached = own.or_else(|| {
        cache.repo.sync_if_needed(false);
        let (catalog, manifest) = {
            let state = cache.repo.read_state();
            (state.catalog_generation, state.manifest_generation)
        };
        cache
            .graph
            .cached_resolver_with_manifests_if_fresh(catalog, manifest)
    });
    let known = match cached {
        Some((resolver, manifests)) => match reuse_cached_resolver(known, resolver) {
            Ok((resolved, updated)) => {
                if can_store && (!from_own || updated) {
                    link_cache.store_resolver(root.to_path_buf(), Arc::clone(&resolved), manifests);
                }
                return resolved;
            }
            Err(known) => known,
        },
        None => known,
    };
    let manifests = can_store.then(|| snapshot_trace_manifests(root, &known));
    let built = Arc::new(ImportResolver::build(root, known));
    if let Some(manifests) = manifests {
        link_cache.store_resolver(root.to_path_buf(), Arc::clone(&built), manifests);
    }
    built
}

struct TraceCache {
    repo: Arc<RepoHandle>,
    graph: Arc<CachedRepoDepGraph>,
    prefix: String,
}

impl TraceCache {
    fn new(engine: &WorkspaceEngine, root: &Path) -> Option<Self> {
        let repo = engine.get_or_create_repo(root);
        let prefix = rel_posix_under(repo.root(), root)?;
        let graph = repo.dep_graph_extension(CachedRepoDepGraph::new);
        Some(Self {
            repo,
            graph,
            prefix,
        })
    }

    fn indexed_text(&self, path: &Path, key: &str) -> Option<Arc<str>> {
        let (text, fp, stamp) = {
            let state = self.repo.read_state();
            let file = state.files.get(*state.path_to_idx.get(key)?)?;
            if file.fingerprint.len > MAX_FILE_BYTES || file.stamp == FileChangeStamp::default() {
                return None;
            }
            (file.text.clone()?, file.fingerprint, file.stamp)
        };
        // Watcher events can lag behind the walk, even for same-size replacements.
        // The handle probe also checks the fingerprint. Never do I/O under the catalog lock.
        if FileChangeStamp::for_path(path, fp) != Some(stamp) {
            self.repo.apply_write_through(&[path.to_owned()]);
            return None;
        }
        Some(text)
    }
}

#[cfg(test)]
thread_local! {
    static REVISION_HASHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn parse_file(
    analyzer: &dyn AstAnalyzer,
    cache: Option<&TraceCache>,
    path: &Path,
    key: &str,
    source: &str,
    indexed: Option<&Arc<str>>,
) -> Option<(String, Arc<ParsedFile>)> {
    let calls = cache.map(|cache| &cache.graph.calls);
    if let (Some(calls), Some(text)) = (calls, indexed)
        && let Some(hit) = calls.lock().get_indexed(key, text)
    {
        return Some(hit);
    }
    #[cfg(test)]
    REVISION_HASHES.set(REVISION_HASHES.get() + 1);
    let revision = content_rev(source);
    let file = match calls.and_then(|calls| calls.lock().get(key, &revision)) {
        Some(hit) if indexed.is_none() => return Some((revision, hit)),
        // Associate an existing parse with the newly loaded indexed text.
        Some(hit) => hit,
        None => {
            let (graph, imports) = analyzer.extract_calls_and_imports(path, source)?;
            // Trace links named callers. Module-level sites are used only by caller searches.
            Arc::new(ParsedFile {
                functions: graph.functions.into(),
                partial: graph.partial,
                imports,
            })
        }
    };
    if let Some(calls) = calls {
        calls
            .lock()
            .insert(key, &revision, indexed, Arc::clone(&file));
    }
    Some((revision, file))
}

impl Graph {
    pub fn scan(
        roots: &[PathBuf],
        analyzer: &dyn AstAnalyzer,
        deadline: Instant,
        cancelled: impl Fn() -> bool,
    ) -> Result<Self, String> {
        Self::scan_with_engine(roots, analyzer, None, deadline, cancelled)
    }

    pub fn scan_with_engine(
        roots: &[PathBuf],
        analyzer: &dyn AstAnalyzer,
        engine: Option<&WorkspaceEngine>,
        deadline: Instant,
        cancelled: impl Fn() -> bool,
    ) -> Result<Self, String> {
        let mut graph = Self::default();
        let check = || {
            if cancelled() {
                return Err("Cancelled while tracing calls.".to_owned());
            }
            if Instant::now() >= deadline {
                return Err("[partial] Trace timed out; narrow cwd.".to_owned());
            }
            Ok(())
        };
        let mut files = Vec::new();
        let mut contexts = Vec::new();
        for (index, root) in roots.iter().enumerate() {
            check()?;
            let root = canonicalize_best_effort(root);
            let mut known = HashSet::new();
            let mut walk_partial = false;
            let builder = build_repo_walk_builder(&root, 32, find_git_root(&root).is_some());
            for entry in builder.build() {
                check()?;
                let Ok(entry) = entry else {
                    graph.partial = true;
                    walk_partial = true;
                    continue;
                };
                if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                    continue;
                }
                let Some(family) = family(entry.path()) else {
                    if entry.file_name().to_str().is_some_and(is_trace_config)
                        && let Some(relative) = rel_posix_under(&root, entry.path())
                    {
                        known.insert(relative);
                    }
                    continue;
                };
                if files.len() == MAX_FILES {
                    graph.partial = true;
                    walk_partial = true;
                    break;
                }
                if let Some(relative) = rel_posix_under(&root, entry.path()) {
                    known.insert(relative);
                }
                files.push((entry.into_path(), index, family));
            }
            let cache = engine.and_then(|engine| TraceCache::new(engine, &root));
            // Subdirectory scans can share syntax, but resolve imports within their own root.
            let resolver = resolve_for_root(&root, known, cache.as_ref(), !walk_partial);
            contexts.push((root, cache, resolver));
            if files.len() == MAX_FILES && graph.partial {
                break;
            }
        }
        files.sort_by(|left, right| left.0.cmp(&right.0));
        let mut syntax = Vec::new();
        let mut positions = Vec::new();
        let mut partial_syntax = false;
        let mut bytes = 0;
        let mut entries = 0;
        let mut reexports = HashMap::<_, HashMap<_, _>>::new();
        for (path, index, family) in files {
            check()?;
            let (root, cache, resolver) = &contexts[index];
            let path = canonicalize_best_effort(&path);
            let Some(relative) = rel_posix_under(root, &path) else {
                graph.partial = true;
                continue;
            };
            let cache = cache.as_ref();
            let scoped_key = cache
                .filter(|cache| !cache.prefix.is_empty())
                .map(|cache| join_posix(&cache.prefix, &relative));
            let key = scoped_key.as_deref().unwrap_or(&relative);
            let indexed = cache.and_then(|cache| cache.indexed_text(&path, key));
            let source = if let Some(text) = indexed.as_deref() {
                Cow::Borrowed(text)
            } else if let Some((text, _)) = read_current_text(&path, MAX_FILE_BYTES, None) {
                text
            } else {
                graph.partial = true;
                continue;
            };
            bytes += source.len();
            if bytes > MAX_BYTES {
                graph.partial = true;
                break;
            }
            let Some((revision, parsed)) =
                parse_file(analyzer, cache, &path, key, &source, indexed.as_ref())
            else {
                graph.partial = true;
                continue;
            };
            let lines: Vec<_> = source.lines().collect();
            let mut bindings =
                Bindings::collect(&relative, &lines, &parsed.imports, Some(resolver));
            if family == FileLang::Rust {
                bindings.bind_inline_aliases(&parsed.imports, &parsed.functions);
            }
            if !bindings.exports.is_empty() {
                reexports
                    .entry(root.as_path())
                    .or_default()
                    .insert(relative.clone(), std::mem::take(&mut bindings.exports));
            }
            partial_syntax |= parsed.partial;
            if parsed.functions.is_empty() {
                continue;
            }
            entries += parsed
                .functions
                .iter()
                .map(|item| 1 + item.calls.len())
                .sum::<usize>();
            if entries > MAX_ENTRIES {
                graph.partial = true;
                break;
            }
            let file = graph.sources.len();
            let display = if index == 0 {
                relative.clone()
            } else {
                path.display().to_string()
            };
            graph.sources.push(Source {
                path,
                root: root.to_path_buf(),
                display,
                revision,
                relative,
                bindings: Arc::new(bindings),
                family,
            });
            let mut previous = (0, 0, 0);
            for (position, definition) in parsed.functions.iter().enumerate() {
                let Some(prefix) = lines
                    .get(definition.line.saturating_sub(1))
                    .and_then(|line| line.get(..definition.byte_column0))
                else {
                    graph.partial = true;
                    continue;
                };
                if previous.0 != definition.line || previous.1 > prefix.len() {
                    previous = (definition.line, 0, 0);
                }
                let utf16_column0 = previous.2 + prefix[previous.1..].encode_utf16().count();
                previous = (definition.line, prefix.len(), utf16_column0);
                positions.push(position);
                graph.functions.push(Function {
                    file,
                    // Link against the immutable parse instead of copying every call site.
                    definition: CallFunction {
                        name: definition.name.clone(),
                        owner: definition.owner.clone(),
                        module_scope: definition.module_scope.clone(),
                        line: definition.line,
                        byte_column0: definition.byte_column0,
                        local_scope: definition.local_scope.clone(),
                        calls: Vec::new(),
                    },
                    utf16_column0,
                    incoming: Vec::new(),
                    outgoing: Vec::new(),
                    issues: BTreeSet::new(),
                });
            }
            syntax.push(Arc::clone(&parsed.functions));
        }
        for source in &mut graph.sources {
            check()?;
            if let Some(exports) = reexports.get(source.root.as_path()) {
                Arc::make_mut(&mut source.bindings).expand_reexports(|path, _| exports.get(path));
            }
        }
        let cache = match contexts.as_slice() {
            [(_, Some(cache), _)] if !graph.partial => Some(cache),
            _ => None,
        };
        graph.link(cache, syntax, positions, check)?;
        // An unowned closure, for example, marks syntax partial but does not
        // invalidate the ordered slots of the named functions we did extract.
        graph.partial |= partial_syntax;
        Ok(graph)
    }

    fn resolve_calls(
        &mut self,
        caller: usize,
        calls: &[CallSite],
        names: &HashMap<(FileLang, String), Vec<usize>>,
    ) {
        let source = &self.sources[self.functions[caller].file];
        let family = source.family;
        let mut seen = BTreeSet::new();
        for site in calls {
            let issue = match site.dispatch {
                CallDispatch::Macro => Some("macro calls not expanded"),
                CallDispatch::Dynamic => Some("dynamic dispatch not resolved statically"),
                CallDispatch::Direct => None,
            };
            if let Some(issue) = issue {
                self.functions[caller].issues.insert(issue);
                continue;
            }
            if matches!(family, FileLang::Java | FileLang::Ruby) {
                let issue = "implicit receiver may dispatch dynamically";
                self.functions[caller].issues.insert(issue);
            }
            let name = source
                .bindings
                .call_name(&site.name, site.qualifier.as_deref());
            let candidates = names
                .get(&source.lookup_key(name))
                .map_or(&[][..], Vec::as_slice);
            let mut best = Resolution::Unrelated;
            let mut target = None;
            let mut ambiguous = false;
            for &index in candidates.iter().take(256) {
                let candidate = &self.functions[index];
                let file = &self.sources[candidate.file];
                let evidence = source.evidence(
                    &self.functions[caller].definition,
                    site,
                    file,
                    &candidate.definition,
                );
                if evidence > best {
                    best = evidence;
                    target = Some(index);
                    ambiguous = false;
                } else if target.is_some() && evidence == best {
                    ambiguous = true;
                }
            }
            if candidates.len() > 256 || ambiguous {
                let issue = "ambiguous calls skipped";
                self.functions[caller].issues.insert(issue);
            } else if let Some(target) = target {
                if seen.insert(target) {
                    self.functions[caller].outgoing.push(Edge {
                        target,
                        line: site.line,
                    });
                }
            } else {
                self.functions[caller].issues.insert(links::UNRESOLVED);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDirGuard;
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::time::Duration;

    fn scan(ws: &TempDirGuard) -> Graph {
        Graph::scan(
            &[canonicalize_best_effort(ws.path())],
            &TreeSitterAstAnalyzer,
            Instant::now() + Duration::from_secs(5),
            || false,
        )
        .unwrap()
    }

    fn assert_edge(graph: &Graph, caller: &str, path: &str, line: usize) {
        let index = graph
            .functions
            .iter()
            .position(|f| f.definition.name == caller)
            .unwrap();
        let outgoing = &graph.functions[index].outgoing;
        assert_eq!(outgoing.len(), 1, "{caller}: {graph:?}");
        let target = &graph.functions[outgoing[0].target];
        assert_eq!(graph.sources[target.file].relative, path, "{caller}");
        assert_eq!(target.definition.line, line, "{caller}");
        assert!(
            target.incoming.iter().any(|edge| edge.target == index),
            "{caller}"
        );
    }

    fn checked_scan(ws: &TempDirGuard, engine: &WorkspaceEngine, expected_relinks: usize) -> Graph {
        let cold = scan(ws);
        links::RELINKED.set(0);
        let graph = Graph::scan_with_engine(
            &[canonicalize_best_effort(ws.path())],
            &TreeSitterAstAnalyzer,
            Some(engine),
            Instant::now() + Duration::from_secs(5),
            || false,
        )
        .unwrap();
        assert_eq!(links::RELINKED.get(), expected_relinks);
        assert_eq!(graph.partial, cold.partial);
        assert_eq!(graph.reverse_issues, cold.reverse_issues);
        assert_eq!(graph.functions.len(), cold.functions.len());
        for (actual, expected) in graph.functions.iter().zip(&cold.functions) {
            assert_eq!(actual.outgoing, expected.outgoing);
            assert_eq!(actual.incoming, expected.incoming);
            assert_eq!(actual.issues, expected.issues);
            assert_eq!(actual.definition.line, expected.definition.line);
            assert_eq!(actual.utf16_column0, expected.utf16_column0);
        }
        graph
    }

    #[test]
    fn trace_relinks_only_the_changed_caller_in_a_reparsed_file() {
        let ws = TempDirGuard::new("trace-relink");
        let engine = WorkspaceEngine::new_default();
        let write = |call: &str| {
            ws.write("lib.rs", &format!(
                "fn one() {{}}\nfn two() {{}}\nfn edit() {{ {call} }}\nfn keep() {{ one(); one(); }}\nfn pending() {{ missing(); }}\nfn noisy() {{ custom!(); }}\n"
            ));
        };
        write("one();");
        checked_scan(&ws, &engine, 4);
        let warm = checked_scan(&ws, &engine, 0);
        assert!(warm.reverse_issues.contains("macro calls not expanded"));
        assert!(!warm.reverse_issues.contains(links::UNRESOLVED));
        write("two();");
        let edited = checked_scan(&ws, &engine, 1);
        assert_edge(&edited, "edit", "lib.rs", 2);
        assert_edge(&edited, "keep", "lib.rs", 1);
        write("");
        checked_scan(&ws, &engine, 0);
        write("edit();");
        let recursive = checked_scan(&ws, &engine, 1);
        assert_edge(&recursive, "edit", "lib.rs", 3);
    }

    #[test]
    fn trace_rechecks_changed_reexports_and_new_or_ambiguous_targets() {
        let ws = TempDirGuard::new("trace-relink-bindings");
        let engine = WorkspaceEngine::new_default();
        ws.write("one.ts", "export function run() {}\n");
        ws.write("two.ts", "export function run() {}\n");
        ws.write("api.ts", "export { run } from './one';\n");
        ws.write(
            "app.ts",
            "import { run } from './api';\nfunction app() { run(); }\n",
        );
        ws.write("other.ts", "function other() { later(); }\n");
        assert_edge(&checked_scan(&ws, &engine, 2), "app", "one.ts", 1);
        ws.write("api.ts", "export { run } from './two';\n");
        assert_edge(&checked_scan(&ws, &engine, 1), "app", "two.ts", 1);
        ws.write("a.ts", "function later() {}\n");
        assert_edge(&checked_scan(&ws, &engine, 2), "other", "a.ts", 1);
        ws.write("two.ts", "export function run() {}\nfunction later() {}\n");
        checked_scan(&ws, &engine, 2);
        let warm = checked_scan(&ws, &engine, 0);
        assert!(warm.reverse_issues.contains("ambiguous calls skipped"));
        ws.write("a.ts", "function earlier() {}\n");
        assert_edge(&checked_scan(&ws, &engine, 2), "other", "two.ts", 2);
    }

    #[test]
    fn trace_rejects_a_resolver_with_a_deleted_module_or_missing_package_manifest() {
        use crate::dep_graph::resolve::ResolvedImport;

        let ws = TempDirGuard::new("trace-catalog");
        ws.write("package.json", r#"{"workspaces":["packages/*"]}"#);
        ws.write("packages/ui/index.ts", "export function run() {}\n");
        let mut walked = HashSet::from([
            "app.ts".to_owned(),
            "api/index.ts".to_owned(),
            "package.json".to_owned(),
            "packages/ui/index.ts".to_owned(),
        ]);
        let current = Arc::new(ImportResolver::build(ws.path(), walked.clone()));
        let same = resolver_for_walk(ws.path(), walked.clone(), Some(Arc::clone(&current)));
        assert!(Arc::ptr_eq(&current, &same));
        let import = agyrs_core::ImportedModule {
            specifier: "./api".to_owned(),
            alias: None,
            kind: "import".to_owned(),
            line: 1,
            end_line: 1,
            is_reexport: false,
        };
        for deleted in ["api.ts", "api.vue", "api.svelte"] {
            let mut catalog = walked.clone();
            catalog.insert(deleted.to_owned());
            let stale = Arc::new(ImportResolver::build(ws.path(), catalog));
            assert_eq!(
                stale.resolve("app.ts", &import),
                ResolvedImport::Local(vec![deleted.to_owned()])
            );
            let refreshed = resolver_for_walk(ws.path(), walked.clone(), Some(stale));
            assert_eq!(
                refreshed.resolve("app.ts", &import),
                current.resolve("app.ts", &import)
            );
        }
        let package = agyrs_core::ImportedModule {
            specifier: "@test/ui".to_owned(),
            ..import
        };
        ws.write(
            "packages/ui/package.json",
            r#"{"name":"@test/ui","main":"index.ts"}"#,
        );
        walked.insert("packages/ui/package.json".to_owned());
        let fresh = resolver_for_walk(ws.path(), walked, Some(current));
        assert_eq!(
            fresh.resolve("app.ts", &package),
            ResolvedImport::Local(vec!["packages/ui/index.ts".to_owned()])
        );
    }

    #[test]
    fn trace_preserves_partial_syntax_and_discards_cancelled_links() {
        let ws = TempDirGuard::new("trace-cancel");
        let engine = WorkspaceEngine::new_default();
        let first = "fn one() {} fn two() {} fn entry() { one(); || two() }";
        ws.write("lib.rs", first);
        assert!(checked_scan(&ws, &engine, 1).partial);
        assert!(checked_scan(&ws, &engine, 0).partial);
        ws.write("lib.rs", &first.replace("one();", "two();"));
        links::RELINKED.set(0);
        let cancelled = Graph::scan_with_engine(
            &[ws.path().to_owned()],
            &TreeSitterAstAnalyzer,
            Some(&engine),
            Instant::now() + Duration::from_secs(5),
            || links::RELINKED.get() > 0,
        );
        assert!(cancelled.unwrap_err().contains("Cancelled"));
        ws.write("lib.rs", first);
        checked_scan(&ws, &engine, 0);
    }

    #[test]
    fn inline_modules_resolve_local_and_imported_functions_but_not_methods() {
        let ws = TempDirGuard::new("trace-inline-mod");
        ws.write(
            "src/lib.rs",
            r#"mod inner {
    pub fn helper() {}
    fn local() { helper(); }
}
mod other { pub fn helper() {} }
use inner::helper;
fn imported() { helper(); }
#[cfg(test)] mod tests {
    fn helper() {}
    fn test_case() { helper(); }
}
impl Demo { fn helper() {} }
fn typed() { Demo::helper(); }
use inner::helper as call_inner;
fn aliased() { call_inner(); }
"#,
        );
        ws.write("other/src/lib.rs", "fn helper() {}\n");
        let graph = scan(&ws);
        assert_edge(&graph, "local", "src/lib.rs", 2);
        assert_edge(&graph, "imported", "src/lib.rs", 2);
        assert_edge(&graph, "test_case", "src/lib.rs", 9);
        assert_edge(&graph, "typed", "src/lib.rs", 12);
        assert_edge(&graph, "aliased", "src/lib.rs", 2);
    }

    #[test]
    fn reexports_keep_sibling_definitions_distinct_even_in_functionless_modules() {
        let ws = TempDirGuard::new("trace-forwarding");
        ws.write("other/src/api.rs", "pub fn run() {}\n");
        ws.write("src/lib.rs", "mod one; mod two; mod api; mod app;\n");
        ws.write("src/one.rs", "pub fn run() {}\npub fn other() {}\n");
        ws.write("src/two.rs", "pub fn run() {}\npub fn other() {}\n");
        ws.write(
            "src/api.rs",
            "pub use crate::one::run;\npub use crate::two::{other, run as renamed};\n",
        );
        ws.write(
            "src/app.rs",
            r#"use crate::api::{run as invoke, other};
use crate::one::other as renamed;
fn named() { invoke(); }
fn qualified() { crate::api::run(); }
fn second() { other(); }
fn qualified_alias() { crate::api::renamed(); }
fn bare_alias() { renamed(); }
"#,
        );
        ws.write(
            "ui/index.ts",
            "export { run } from './one';\nexport { other } from './two';\n",
        );
        ws.write("ui/one.ts", "export function run() {}\n");
        ws.write(
            "ui/two.ts",
            "export function run() {}\nexport function other() {}\n",
        );
        ws.write(
            "app.ts",
            "import { run } from './ui';\nfunction render() { run(); }\n",
        );
        ws.write(
            "pkg/__init__.py",
            "from .one import (\n    run as invoke,  # * in comment\n    other,\n)\n",
        );
        ws.write("pkg/one.py", "def run(): pass\ndef other(): pass\n");
        ws.write("pkg/two.py", "def run(): pass\n");
        ws.write(
            "app.py",
            "from pkg import invoke as go\ndef python_app(): go()\n",
        );
        let graph = scan(&ws);
        assert_edge(&graph, "named", "src/one.rs", 1);
        assert_edge(&graph, "qualified", "src/one.rs", 1);
        assert_edge(&graph, "second", "src/two.rs", 2);
        assert_edge(&graph, "qualified_alias", "src/two.rs", 1);
        assert_edge(&graph, "bare_alias", "src/one.rs", 2);
        assert_edge(&graph, "render", "ui/one.ts", 1);
        assert_edge(&graph, "python_app", "pkg/one.py", 1);
    }

    #[test]
    fn python_imports_bind_each_item_to_its_own_module() {
        let ws = TempDirGuard::new("trace-python-identity");
        ws.write("pkg/a.py", "def a(): pass\ndef b(): pass\n");
        ws.write("pkg/b.py", "def a(): pass\ndef b(): pass\n");
        ws.write(
            "pkg/app.py",
            "from . import a, b as renamed\ndef call_a(): a()\ndef call_b(): renamed()\n",
        );
        let graph = scan(&ws);
        assert_edge(&graph, "call_a", "pkg/a.py", 1);
        assert_edge(&graph, "call_b", "pkg/b.py", 2);
    }

    #[cfg(windows)]
    #[test]
    fn scoped_trace_reuses_indexed_revision_and_rejects_a_changed_stamp() {
        use agyrs_core::workspace::{FileFingerprint, register_file_change_probe};
        use std::fs::{File, FileTimes};
        use std::os::windows::fs::FileTimesExt;
        use std::time::UNIX_EPOCH;

        if !crate::isolated_plugin_data::in_child() {
            return;
        }

        // The library test binary has no native host. Restrict its probe to this fixture.
        const MODIFIED: u64 = 1_610_002_147;
        register_file_change_probe(|file| {
            let meta = file.metadata().ok()?;
            if meta.modified().ok()? != UNIX_EPOCH + Duration::from_secs(MODIFIED) {
                return None;
            }
            let stamp = meta.created().ok()?.duration_since(UNIX_EPOCH).ok()?;
            Some([1, 1, stamp.as_secs()])
        });
        let ws = TempDirGuard::new("trace-stamp");
        let root = canonicalize_best_effort(ws.path());
        let key = "src/lib.rs";
        let path = root.join(key);
        let write = |name: &str, created| {
            let source =
                format!("fn one() {{}}\r\nfn two() {{}}\r\nfn entry() {{ {name}(); }}\r\n");
            ws.write(key, &source);
            let times = FileTimes::new()
                .set_created(UNIX_EPOCH + Duration::from_secs(created))
                .set_modified(UNIX_EPOCH + Duration::from_secs(MODIFIED));
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(times)
                .unwrap();
            source
        };
        let first = write("one", MODIFIED - 2);
        let engine = WorkspaceEngine::new_default();
        let cache = TraceCache::new(&engine, &root).unwrap();
        cache.repo.sync_if_needed(true);
        let text = cache.indexed_text(&path, key).unwrap();
        let fp = FileFingerprint::from_path(&path).unwrap();
        assert_eq!(&*text, first);
        let scan = || {
            Graph::scan_with_engine(
                &[root.join("src")],
                &TreeSitterAstAnalyzer,
                Some(&engine),
                Instant::now() + Duration::from_secs(5),
                || false,
            )
            .unwrap()
        };
        assert_edge(&scan(), "entry", "lib.rs", 1);
        let (rev, parsed) = cache.graph.calls.lock().get_indexed(key, &text).unwrap();
        assert_eq!(rev, content_rev(&first));
        let hashes = REVISION_HASHES.get();
        assert_eq!(scan().sources[0].revision, rev);
        assert_eq!(REVISION_HASHES.get(), hashes);
        let (_, reused) = cache.graph.calls.lock().get_indexed(key, &text).unwrap();
        assert!(Arc::ptr_eq(&parsed, &reused));

        // Explicit write-through forces a new allocation even if both clocks match.
        let second = write("two", MODIFIED - 2);
        cache.repo.apply_write_through(std::slice::from_ref(&path));
        cache.repo.sync_if_needed(true);
        let fresh = cache.indexed_text(&path, key).unwrap();
        assert!(!Arc::ptr_eq(&fresh, &text));
        assert_eq!(FileFingerprint::from_path(&path), Some(fp));
        let refreshed = scan();
        assert_edge(&refreshed, "entry", "lib.rs", 2);
        assert_eq!(refreshed.sources[0].revision, content_rev(&second));
        assert_eq!(REVISION_HASHES.get(), hashes + 1);

        // The parent catalog still holds the old text when the scoped trace starts.
        let third = write("one", MODIFIED - 1);
        assert_eq!(FileFingerprint::from_path(&path), Some(fp));
        let changed = scan();
        assert_edge(&changed, "entry", "lib.rs", 1);
        assert_eq!(changed.sources[0].revision, content_rev(&third));
        assert!(cache.graph.calls.lock().get_indexed(key, &fresh).is_none());
    }

    #[test]
    fn trace_reuses_resolver_arc_and_preserves_root_cache_across_scoped_and_body_edits() {
        let ws = TempDirGuard::new("trace-cache-reuse");
        ws.write("README.md", "# non-code file in catalog\n");
        ws.write("Cargo.lock", "# lockfile in catalog\n");
        ws.write("docs/notes.md", "no functions here\n");
        ws.write("src/lib.rs", "mod one;\nmod app;\n");
        ws.write("src/one.rs", "pub fn helper() { let x = 1; }\n");
        ws.write(
            "src/app.rs",
            "use crate::one::helper;\nfn entry() { helper(); }\n",
        );
        let engine = WorkspaceEngine::new_default();
        let root = canonicalize_best_effort(ws.path());
        let repo = engine.get_or_create_repo(&root);
        let link_cache = repo.dep_graph_extension(links::LinkCache::default);

        // Warm dep_graph first so its catalog holds README.md and Cargo.lock.
        let dep_snap = crate::dep_graph::load_full_dep_graph(
            &root,
            &TreeSitterAstAnalyzer,
            Some(&engine),
            Instant::now() + Duration::from_secs(5),
        );
        assert!(!dep_snap.scan_truncated);

        // First trace derives its walk-matched resolver; second trace reuses the exact Arc.
        assert_edge(&checked_scan(&ws, &engine, 1), "entry", "src/one.rs", 1);
        let resolver_first = link_cache.cached_resolver_arc().expect("cached resolver");
        links::DEEP_CHECKS.set(0);
        assert_edge(&checked_scan(&ws, &engine, 0), "entry", "src/one.rs", 1);
        assert_eq!(links::DEEP_CHECKS.get(), 0);
        let resolver_second = link_cache.cached_resolver_arc().expect("cached resolver");
        assert!(Arc::ptr_eq(&resolver_first, &resolver_second));

        // Scoped and functionless subdirectory scans must not clobber the root link cache.
        for sub in ["src", "docs"] {
            let scoped = Graph::scan_with_engine(
                &[root.join(sub)],
                &TreeSitterAstAnalyzer,
                Some(&engine),
                Instant::now() + Duration::from_secs(5),
                || false,
            )
            .unwrap();
            assert!(!scoped.partial);
        }
        links::DEEP_CHECKS.set(0);
        assert_edge(&checked_scan(&ws, &engine, 0), "entry", "src/one.rs", 1);
        assert_eq!(links::DEEP_CHECKS.get(), 0);

        // Editing a call-free function body reparses the file without relinking callers,
        // and refreshes the root snapshot's syntax Arc so subsequent scans skip deep checks.
        ws.write("src/one.rs", "pub fn helper() { let x = 2; }\n");
        let old_syntax = link_cache.root_syntax_arc("src/one.rs").unwrap();
        links::DEEP_CHECKS.set(0);
        assert_edge(&checked_scan(&ws, &engine, 0), "entry", "src/one.rs", 1);
        assert_eq!(links::DEEP_CHECKS.get(), 1);
        let refreshed_syntax = link_cache.root_syntax_arc("src/one.rs").unwrap();
        assert!(!Arc::ptr_eq(&old_syntax, &refreshed_syntax));
        links::DEEP_CHECKS.set(0);
        assert_edge(&checked_scan(&ws, &engine, 0), "entry", "src/one.rs", 1);
        assert_eq!(links::DEEP_CHECKS.get(), 0);

        // Adding a root manifest invalidates the cached resolver.
        ws.write("tsconfig.json", "{}");
        assert_edge(&checked_scan(&ws, &engine, 0), "entry", "src/one.rs", 1);
        let resolver_after_manifest = link_cache.cached_resolver_arc().expect("cached resolver");
        assert!(!Arc::ptr_eq(&resolver_second, &resolver_after_manifest));
    }

    #[test]
    fn cached_edges_relink_changed_aliases_and_preserve_async_calls() {
        let ws = TempDirGuard::new("trace-alias-cache");
        ws.write("src/lib.rs", "mod one;\nmod two;\nmod service;\n");
        ws.write("src/one.rs", "pub async fn serve() {}\n");
        ws.write("src/two.rs", "pub async fn serve() {}\n");
        let engine = WorkspaceEngine::new_default();
        let root = canonicalize_best_effort(ws.path());
        let cache = engine
            .get_or_create_repo(&root)
            .dep_graph_extension(CachedRepoDepGraph::new);
        let scan = |engine| {
            Graph::scan_with_engine(
                std::slice::from_ref(&root),
                &TreeSitterAstAnalyzer,
                engine,
                Instant::now() + Duration::from_secs(5),
                || false,
            )
            .unwrap()
        };
        let mut previous = None;
        for name in ["one", "two"] {
            ws.write("src/service.rs", &format!("use crate::{name}::serve as handle;\nasync fn run_accept_loop() {{ tokio::spawn(async move {{ handle().await; }}); }}\n"));
            for graph in [scan(None), scan(Some(&engine))] {
                let caller = graph
                    .functions
                    .iter()
                    .find(|f| f.definition.name == "run_accept_loop")
                    .unwrap();
                assert_eq!(caller.outgoing.len(), 1, "{graph:?}");
                let file = &graph.sources[graph.functions[caller.outgoing[0].target].file];
                assert_eq!(file.relative, format!("src/{name}.rs"));
            }
            let unchanged = cache
                .calls
                .lock()
                .get("src/one.rs", &content_rev("pub async fn serve() {}\n"))
                .unwrap();
            if let Some(earlier) = previous {
                assert!(Arc::ptr_eq(&unchanged, &earlier));
            }
            previous = Some(unchanged);
        }
    }
}
