mod disk;
mod links;
mod pending;
mod scan;

pub(crate) use pending::{ImpactAnalyzer, PendingCalls};

pub use scan::{Forward, Scan, ScanOptions, Timings};

use crate::dep_graph::call_cache::{ParsedFile, ParsedImports};
use crate::dep_graph::{
    ManifestFingerprints, cache::CachedRepoDepGraph, is_dep_graph_manifest_rel,
    resolve::ImportResolver, snapshot_manifest_fingerprints,
};
use crate::identity::{Bindings, Resolution};
use crate::workspace_io::MAX_CALLER_SCAN_FILES as MAX_FILES;
use agyrs_core::lang::{FileLang, detect_file_lang, powershell_command_name};
#[cfg(test)]
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::paths::rel_posix_under;
#[cfg(test)]
use agyrs_core::rev::content_rev;
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint, RepoHandle, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, CallDispatch, CallFunction, CallSite};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

// Allow time for mandatory analysis and rendering after optional work.
const OPTIONAL_WORK_MARGIN: Duration = Duration::from_millis(250);
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 150_000;
pub(crate) const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

// Assigned after endpoint promotions settle. The ordered input includes
// forwarding modules without functions, unlike the public Source index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId {
    root: usize,
    input: usize,
}

#[derive(Debug)]
pub struct Source {
    id: FileId,
    deferred: bool,
    pub path: PathBuf,
    pub root: PathBuf,
    pub display: String,
    pub revision: String,
    // The first root displays its relative path. Scan only exposes an
    // immutable graph until all internal path lookups are finished.
    relative: Option<Box<str>>,
    bindings: Arc<Bindings>,
    forwarders: BTreeSet<(PathBuf, String)>,
    pub family: FileLang,
}

impl Source {
    fn relative(&self) -> &str {
        self.relative.as_deref().unwrap_or(&self.display)
    }

    fn same_root(&self, other: &Self) -> bool {
        self.id.root == other.id.root || self.root == other.root
    }

    fn same_file(&self, other: &Self) -> bool {
        // Different slots can share an I/O path, even within a single root
        // after Windows long-path conversion. Only equality is conclusive.
        self.id == other.id || self.path == other.path
    }

    fn lookup_name<'a>(&self, name: &'a str) -> Cow<'a, str> {
        if self.family == FileLang::PowerShell {
            Cow::Owned(powershell_command_name(name).to_lowercase())
        } else {
            Cow::Borrowed(name)
        }
    }

    fn call_name<'a>(&'a self, site: &'a CallSite) -> Result<&'a str, &'static str> {
        match site.dispatch {
            CallDispatch::Macro => Err("macro calls not expanded"),
            CallDispatch::Dynamic if site.receiver.is_none() => {
                Err("dynamic dispatch not resolved statically")
            }
            _ => Ok(self.bindings.call_name(
                &site.name,
                site.receiver.as_deref().or(site.qualifier.as_deref()),
            )),
        }
    }

    fn evidence(
        &self,
        caller: &CallFunction,
        site: &CallSite,
        file: &Source,
        candidate: &CallFunction,
    ) -> Resolution {
        if site.dispatch == CallDispatch::Constructor || site.receiver.is_some() {
            return self.member_evidence(caller, site, file, candidate);
        }
        let qualifier = match site.qualifier.as_deref() {
            Some("Self") => caller.owner.as_deref(),
            other => other,
        };
        let location = (site.line, site.byte_column0);
        if let Some(scope) = &candidate.local_scope {
            return if self.same_file(file) && qualifier.is_none() && scope.contains(&location) {
                Resolution::Local
            } else {
                Resolution::Unrelated
            };
        }
        let module = qualifier.and_then(|path| path.rsplit("::").next());
        if let Some(scope) = &candidate.module_scope {
            let same_file = self.same_file(file);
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
            return if let Some(local) = module.filter(|name| self.bindings.original(name) == owner)
            {
                self.type_evidence(local, file)
            } else if qualifier.is_some() || self.family == FileLang::Rust {
                Resolution::Unrelated
            } else {
                Resolution::Unknown
            };
        }
        if !self.same_root(file) {
            return Resolution::Unknown;
        }
        self.bindings
            .resolve(self.relative(), file.relative(), &site.name, qualifier)
    }

    fn type_evidence(&self, local: &str, file: &Source) -> Resolution {
        if !self.same_root(file) {
            return Resolution::Unrelated;
        }
        match self.bindings.binds_file(local, file.relative()) {
            Some(false)
                if self.family == FileLang::Rust
                    && self.bindings.same_type_origin(
                        local,
                        &file.bindings,
                        self.bindings.original(local),
                    ) =>
            {
                Resolution::Bound
            }
            Some(false) => Resolution::Unrelated,
            _ if self.same_file(file) => Resolution::SameModule,
            _ => Resolution::Bound,
        }
    }

    fn member_evidence(
        &self,
        caller: &CallFunction,
        site: &CallSite,
        file: &Source,
        candidate: &CallFunction,
    ) -> Resolution {
        if !self.same_root(file)
            || candidate.local_scope.is_some()
            || candidate.module_scope.is_some()
        {
            return Resolution::Unrelated;
        }
        let owner = candidate.owner.as_deref();
        if site.dispatch == CallDispatch::Constructor {
            let class = self
                .bindings
                .call_name(&site.name, site.receiver.as_deref());
            if owner.is_some_and(|name| name != class)
                || (candidate.name != class && candidate.name != "constructor")
                || (candidate.name == "constructor" && owner.is_none())
            {
                return Resolution::Unrelated;
            }
            if let Some(receiver) = site.receiver.as_deref() {
                return if self
                    .bindings
                    .namespace_member(receiver, &site.name, file.relative())
                {
                    Resolution::Bound
                } else {
                    Resolution::Unrelated
                };
            }
            return self.type_evidence(&site.name, file);
        }
        let Some(receiver) = site.receiver.as_deref() else {
            return Resolution::Unrelated;
        };
        if matches!(receiver, "self" | "this" | "$this" | "cls") {
            let (Some(local), Some(owner)) = (caller.owner.as_deref(), owner) else {
                return Resolution::Unrelated;
            };
            if caller.module_scope.is_some() {
                return Resolution::Unrelated;
            }
            if local == owner && self.same_file(file) {
                return Resolution::SameModule;
            }
            // Rust impls may import the type from either file or a common module.
            if self.family == FileLang::Rust
                && receiver == "self"
                && self.bindings.original(local) == file.bindings.original(owner)
                && (self.bindings.binds_file(local, file.relative()) == Some(true)
                    || file.bindings.binds_file(owner, self.relative()) == Some(true)
                    || self.bindings.same_type_origin(local, &file.bindings, owner))
            {
                return Resolution::Bound;
            }
            return Resolution::Unrelated;
        }
        // Only a syntactically bound namespace or type can qualify a member.
        // An arbitrary variable with a matching method name is insufficient.
        let imported = self.bindings.binds_file(receiver, file.relative());
        if owner == Some(self.bindings.original(receiver))
            && (imported.is_some() || receiver.starts_with(char::is_uppercase))
        {
            self.type_evidence(receiver, file)
        } else if owner.is_none()
            && self
                .bindings
                .namespace_member(receiver, &site.name, file.relative())
        {
            Resolution::Bound
        } else {
            Resolution::Unrelated
        }
    }
}

#[derive(Debug)]
pub struct Function {
    pub file: usize,
    has_calls: bool,
    pub definition: CallFunction,
    pub utf16_column0: usize,
    pub incoming: Vec<Edge>,
    pub outgoing: Vec<Edge>,
    pub issues: BTreeSet<&'static str>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Edge {
    pub target: usize,
    pub line: usize,
    pub via_closure: bool,
}

#[derive(Debug, Default)]
pub struct Graph {
    pub timings: Timings,
    pub sources: Vec<Source>,
    pub functions: Vec<Function>,
    pub partial: bool,
    pub missing_grammars: BTreeSet<&'static str>,
    pub reverse_issues: BTreeSet<&'static str>,
}

pub(crate) fn family(path: &Path) -> Option<FileLang> {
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
    if !cached.has_workspace_patterns()
        && !catalog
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
    let previous = link_cache.resolver();
    let publish = |resolver, manifests| {
        link_cache.publish_resolver(previous.as_ref(), root, resolver, manifests)
    };
    let own = previous.as_ref().and_then(|entry| entry.fresh(root));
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
                    return publish(resolved, manifests);
                }
                return resolved;
            }
            Err(known) => known,
        },
        None => known,
    };
    let manifests = can_store.then(|| snapshot_trace_manifests(root, &known));
    let built = Arc::new(ImportResolver::build(root, known));
    if let Some(manifests) = manifests
        && built.cacheable
    {
        return publish(built, manifests);
    }
    built
}

struct TraceCache {
    #[cfg(test)]
    stats: Arc<parking_lot::Mutex<crate::dep_graph::call_cache::ScanStats>>,
    disk: Option<disk::Session>,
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
            #[cfg(test)]
            stats: Arc::default(),
            disk: None,
            repo,
            graph,
            prefix,
        })
    }

    #[cfg(test)]
    fn indexed_text(&self, path: &Path, key: &str) -> Option<Arc<str>> {
        let (raw, fp, stamp) =
            agyrs_core::workspace::read_stamped_text_canonical(path, MAX_FILE_BYTES)?;
        self.verified_text(path, key, (fp, stamp), Some(&raw))
    }

    fn verified_text(
        &self,
        path: &Path,
        key: &str,
        live: (FileFingerprint, FileChangeStamp),
        checked_raw: Option<&str>,
    ) -> Option<Arc<str>> {
        let (text, fp, stamp, stable) = {
            let state = self.repo.read_state();
            let file = state.files.get(*state.path_to_idx.get(key)?)?;
            (
                file.text.clone()?,
                file.fingerprint,
                file.stamp,
                file.stamp_stable_at_read,
            )
        };
        if fp.len > MAX_FILE_BYTES || stamp == FileChangeStamp::default() {
            return None;
        }
        if live != (fp, stamp) || checked_raw.is_some_and(|raw| raw != &*text) {
            self.repo.apply_write_through(&[path.to_owned()]);
            return None;
        }
        (stable || checked_raw.is_some()).then_some(text)
    }
}

#[cfg(test)]
thread_local! {
    static REVISION_HASHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn source_digest(source: &str) -> String {
    #[cfg(test)]
    REVISION_HASHES.set(REVISION_HASHES.get() + 1);
    agyrs_core::rev::sha256_hex(source.as_bytes())
}

fn parse_file(
    analyzer: &dyn AstAnalyzer,
    cache: Option<&TraceCache>,
    path: &Path,
    key: &str,
    (source, digest): (&str, Option<String>),
    lines: &[&str],
    pending: Option<&PendingCalls>,
) -> Option<(String, Arc<ParsedFile>)> {
    let calls = cache.map(|cache| &cache.graph.calls);
    let digest = digest.unwrap_or_else(|| source_digest(source));
    let revision = digest[..12].to_owned();
    if let Some(hit) = calls.and_then(|calls| calls.lock().get(key, &revision))
        && hit.digest == digest
    {
        return Some((revision, hit));
    }
    let disk = cache.and_then(|cache| cache.disk.as_ref());
    let (functions, partial, imports) = if let Some((functions, partial, imports)) =
        disk.and_then(|session| session.take(key, &digest))
    {
        (functions, partial, ParsedImports::Owned(imports))
    } else if let Some((functions, partial, imports)) =
        pending.and_then(|pending| pending.take(path, source.len(), &digest))
    {
        (functions, partial, ParsedImports::Shared(imports))
    } else {
        #[cfg(test)]
        if let Some(cache) = cache {
            cache.stats.lock().parses += 1;
        }
        let (graph, imports) = analyzer.extract_calls_and_imports(path, source)?;
        (
            graph.functions,
            graph.partial,
            ParsedImports::Owned(imports),
        )
    };
    let file = Arc::new(ParsedFile {
        digest,
        source_bytes: source.len(),
        utf16_columns: scan::columns(&functions, lines),
        functions: functions.into(),
        partial,
        imports,
        deferred_calls: None,
    });
    Some((revision, file))
}

impl Graph {
    /// Include reexport-only modules, which cannot appear as nodes in a call path.
    pub fn revisions_for(&self, files: &BTreeSet<usize>) -> Vec<(PathBuf, String)> {
        let mut revisions = BTreeSet::new();
        for &index in files {
            let source = &self.sources[index];
            revisions.insert((source.path.clone(), source.revision.clone()));
            revisions.extend(source.forwarders.iter().cloned());
        }
        revisions.into_iter().collect()
    }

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
        Scan::prepare(
            roots,
            analyzer,
            engine,
            ScanOptions::default(),
            deadline,
            &cancelled,
        )?
        .finish(None)
    }

    fn resolve_calls(&mut self, caller: usize, calls: &[CallSite], names: &links::Names) {
        #[cfg(test)]
        links::RELINKED.set(links::RELINKED.get() + 1);
        let source = &self.sources[self.functions[caller].file];
        let family = source.family;
        // Every caller has a declaration in its file's language index.
        let names = &names[&family];
        let mut seen = BTreeSet::new();
        for site in calls {
            let name = match source.call_name(site) {
                Ok(name) => name,
                Err(issue) => {
                    self.functions[caller].issues.insert(issue);
                    continue;
                }
            };
            if matches!(family, FileLang::Java | FileLang::Ruby) {
                let issue = "implicit receiver may dispatch dynamically";
                self.functions[caller].issues.insert(issue);
            }
            let candidates = names
                .get(source.lookup_name(name).as_ref())
                .map_or(&[][..], Vec::as_slice);
            let mut best = Resolution::Unrelated;
            let mut target = None;
            let mut ambiguous = false;
            let constructors = (site.dispatch == CallDispatch::Constructor)
                .then(|| names.get(source.lookup_name(&format!("new {name}")).as_ref()))
                .flatten()
                .map_or(&[][..], Vec::as_slice);
            for &index in candidates.iter().chain(constructors).take(256) {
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
            if candidates.len() + constructors.len() > 256 || ambiguous {
                let issue = "ambiguous calls skipped";
                self.functions[caller].issues.insert(issue);
            } else if let Some(target) = target {
                if seen.insert((target, site.via_closure)) {
                    self.functions[caller].outgoing.push(Edge {
                        target,
                        line: site.line,
                        via_closure: site.via_closure,
                    });
                }
            } else if site.dispatch == CallDispatch::Dynamic {
                self.functions[caller]
                    .issues
                    .insert("dynamic dispatch not resolved statically");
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
        assert_eq!(graph.sources[target.file].relative(), path, "{caller}");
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
    fn file_ids_preserve_paths_across_overlapping_and_repeated_roots() {
        let ws = TempDirGuard::new("trace-root-ids");
        ws.write("same.rs", "fn top() {}");
        ws.write("sub/same.rs", "fn nested() {}");
        let root = canonicalize_best_effort(ws.path());
        let roots = [root.clone(), root.join("sub"), root];
        let graph = Graph::scan(
            &roots,
            &TreeSitterAstAnalyzer,
            Instant::now() + Duration::from_secs(5),
            || false,
        )
        .unwrap();
        assert_eq!(graph.sources.len(), 5);
        for source in &graph.sources {
            let relative = rel_posix_under(&source.root, &source.path).unwrap();
            assert_eq!(source.relative(), relative);
            if source.id.root == 0 {
                assert_eq!(source.display, relative);
            } else {
                assert_eq!(source.display, source.path.display().to_string());
            }
            for other in &graph.sources {
                assert_eq!(source.same_file(other), source.path == other.path);
                assert_eq!(source.same_root(other), source.root == other.root);
            }
        }
    }

    #[test]
    fn cached_links_keep_same_named_targets_separate_across_languages() {
        let ws = TempDirGuard::new("trace-language-slots");
        ws.write(
            "a.rs",
            "fn rust_entry() { shared(); shared(); missing(); }\nfn gap() {}",
        );
        ws.write("b.ts", "function ts_entry() { shared(); }");
        ws.write("c.rs", "fn shared() {}");
        ws.write("d.ts", "function shared() {}");
        let engine = WorkspaceEngine::new_default();
        checked_scan(&ws, &engine, 2);
        let warm = checked_scan(&ws, &engine, 0);
        assert_edge(&warm, "rust_entry", "c.rs", 1);
        assert_edge(&warm, "ts_entry", "d.ts", 1);
        assert!(warm.functions[0].issues.contains(links::UNRESOLVED));
        assert!(warm.functions[1].issues.is_empty());
        assert!(warm.functions[1].outgoing.is_empty());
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
    fn trace_inherits_ts_paths_through_indirect_imports_and_forgets_removed_edges() {
        let ws = TempDirGuard::new("trace-indirect-ts");
        ws.write(
            "tsconfig.json",
            r#"{"files":["main.ts"],"compilerOptions":{"paths":{"@app/*":["./backend/*"]}}}"#,
        );
        ws.write(
            "main.ts",
            "import {worker} from './worker';\nfunction start(){worker()}",
        );
        ws.write(
            "worker.ts",
            "import {item} from '@app/item';\nexport function worker(){item()}",
        );
        ws.write("backend/item.ts", "export function item(){}");
        ws.write("frontend/item.ts", "export function item(){}");
        let engine = WorkspaceEngine::new_default();
        assert_edge(
            &checked_scan(&ws, &engine, 2),
            "worker",
            "backend/item.ts",
            1,
        );
        assert_edge(&checked_scan(&ws, &engine, 0), "start", "worker.ts", 2);
        ws.write("main.ts", "function start(){}\n");
        engine.invalidate_paths(&[ws.path().join("main.ts")]);
        let graph = checked_scan(&ws, &engine, 1);
        assert!(graph.reverse_issues.contains("ambiguous calls skipped"));
    }

    #[test]
    fn trace_uses_the_selected_ts_project_for_a_shared_worker() {
        let ws = TempDirGuard::new("trace-shared-ts");
        ws.write(
            "tsconfig.json",
            r#"{"files":[],"references":[{"path":"./frontend.json"},{"path":"./backend.json"}]}"#,
        );
        let configure = |project: &str, include: &[&str]| {
            let config = serde_json::json!({
                "files": [format!("{project}.ts")],
                "include": include,
                "compilerOptions": {"paths": {"@app/*": [format!("./{project}/*")]}}
            });
            ws.write(&format!("{project}.json"), &config.to_string());
        };
        for project in ["frontend", "backend"] {
            configure(project, &[]);
            ws.write(
                &format!("{project}.ts"),
                &format!("import {{worker}} from './worker';\nfunction {project}(){{worker()}}"),
            );
            ws.write(&format!("{project}/item.ts"), "export function item(){}");
        }
        ws.write(
            "worker.ts",
            "import * as api from './api';\nexport function worker(){api.run()}",
        );
        ws.write("api.ts", "export {item as run} from '@app/item';");
        let engine = WorkspaceEngine::new_default();
        let trace = |entry: &str, explicit_path: bool| {
            let path = canonicalize_best_effort(&ws.path().join(format!("{entry}.ts")));
            let scan = Scan::prepare(
                &[ws.path().to_owned()],
                &TreeSitterAstAnalyzer,
                Some(&engine),
                ScanOptions {
                    forward: true,
                    start_path: explicit_path.then_some(&path),
                    ..Default::default()
                },
                Instant::now() + Duration::from_secs(5),
                &|| false,
            )
            .unwrap();
            let start = scan
                .graph()
                .functions
                .iter()
                .position(|f| f.definition.name == entry)
                .unwrap();
            let graph = scan
                .finish(Some(Forward {
                    start,
                    depth: 2,
                    limit: 10,
                }))
                .unwrap();
            assert_edge(&graph, entry, "worker.ts", 2);
            graph
        };
        let check_entries = || {
            for (entry, explicit_path) in [
                ("frontend", true),
                ("backend", true),
                ("frontend", false),
                ("backend", false),
            ] {
                assert_edge(
                    &trace(entry, explicit_path),
                    "worker",
                    &format!("{entry}/item.ts"),
                    1,
                );
            }
        };
        check_entries();
        let graph = scan(&ws);
        let worker = graph
            .functions
            .iter()
            .find(|f| f.definition.name == "worker")
            .unwrap();
        assert!(worker.outgoing.is_empty());
        for project in ["frontend", "backend"] {
            configure(project, &["worker.ts", "api.ts"]);
        }
        check_entries();
        assert_edge(&scan(&ws), "worker", "frontend/item.ts", 1);
        let _frontend_cache = trace("frontend", false);

        let pathless = Scan::prepare(
            &[ws.path().to_owned()],
            &TreeSitterAstAnalyzer,
            Some(&engine),
            ScanOptions::default(),
            Instant::now() + Duration::from_secs(5),
            &|| false,
        )
        .unwrap();
        let backend = pathless
            .graph()
            .functions
            .iter()
            .position(|function| function.definition.name == "backend")
            .unwrap();
        let reverse = pathless.finish_with_start(None, Some(backend)).unwrap();
        assert_edge(&reverse, "worker", "backend/item.ts", 1);

        configure("backend", &[]);
        assert_edge(&trace("backend", true), "worker", "frontend/item.ts", 1);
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
        // An unowned closure still makes the scan partial. The returned one
        // belongs to entry and must survive both cache hits and cancellation.
        let first =
            "fn one() {} fn two() {} fn entry() { one(); || two() } const F: fn() = || one();";
        ws.write("lib.rs", first);
        assert!(checked_scan(&ws, &engine, 1).partial);
        let cached = checked_scan(&ws, &engine, 0);
        assert!(cached.partial);
        assert!(cached.functions[2].outgoing[1].via_closure);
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
    fn trace_forward_links_only_the_frontier_and_preserves_reverse_results() {
        let ws = TempDirGuard::new("trace-frontier");
        ws.write(
            "lib.rs",
            "fn start(){ mid() } fn mid(){ end() } fn end(){} fn unrelated(){ end() }",
        );
        let engine = WorkspaceEngine::new_default();
        links::RELINKED.set(0);
        let scan = Scan::prepare(
            &[ws.path().to_owned()],
            &TreeSitterAstAnalyzer,
            Some(&engine),
            ScanOptions {
                forward: true,
                ..Default::default()
            },
            Instant::now() + Duration::from_secs(5),
            &|| false,
        )
        .unwrap();
        let result = scan
            .finish(Some(Forward {
                start: 0,
                depth: 1,
                limit: 10,
            }))
            .unwrap();
        assert_eq!(links::RELINKED.get(), 1);
        assert_eq!(result.functions[0].outgoing[0].target, 1);
        assert!(result.functions[1].issues.contains("max_depth reached"));
        assert!(result.functions[3].outgoing.is_empty());
        let full = checked_scan(&ws, &engine, 3);
        assert_eq!(full.functions[2].incoming.len(), 2);
        checked_scan(&ws, &engine, 0);
    }

    #[test]
    fn warm_forward_reloads_only_visited_calls_and_tracks_forwarder_revisions() {
        let ws = TempDirGuard::new("forwarder-revisions");
        ws.write(
            "app.ts",
            "import * as service from './api';\nfunction start(){service.run()}",
        );
        ws.write("api.ts", "export { dispatch as run } from './facade';");
        ws.write("facade.ts", "export { work as dispatch } from './one';");
        ws.write(
            "one.ts",
            "export function work(){ end() }\nfunction end(){}",
        );
        ws.write(
            "two.ts",
            "export function work(){ other() }\nfunction other(){}",
        );
        let engine = WorkspaceEngine::new_default();
        let run = |depth| {
            let scan = Scan::prepare(
                &[ws.path().to_owned()],
                &TreeSitterAstAnalyzer,
                Some(&engine),
                ScanOptions {
                    forward: true,
                    ..Default::default()
                },
                Instant::now() + Duration::from_secs(5),
                &|| false,
            )
            .unwrap();
            let start = scan
                .graph()
                .functions
                .iter()
                .position(|f| f.definition.name == "start")
                .unwrap();
            scan.finish(Some(Forward {
                start,
                depth,
                limit: 10,
            }))
            .unwrap()
        };
        assert_edge(&run(1), "start", "one.ts", 1);
        let warm = run(2);
        assert_edge(&warm, "start", "one.ts", 1);
        let start = warm
            .functions
            .iter()
            .find(|f| f.definition.name == "start")
            .unwrap();
        let target = &warm.functions[start.outgoing[0].target];
        assert_eq!(
            warm.functions[target.outgoing[0].target].definition.name,
            "end"
        );
        let revisions = warm.revisions_for(&BTreeSet::from([start.file, target.file]));
        assert_eq!(revisions.len(), 4, "{revisions:?}");
        ws.write("facade.ts", "export { work as dispatch } from './two';");
        engine.invalidate_paths(&[ws.path().join("facade.ts")]);
        assert_edge(&run(1), "start", "two.ts", 1);
    }

    #[test]
    fn warm_forward_keeps_leaf_imports_and_canonical_long_forwarder_paths() {
        let ws = TempDirGuard::new("trace-long-forwarder");
        let dir = format!("{}/{}", "a".repeat(110), "b".repeat(110));
        ws.write(
            &format!("{dir}/app.ts"),
            "import {leaf} from './leaf';\nfunction start(){leaf()}",
        );
        ws.write(
            &format!("{dir}/leaf.ts"),
            "import {run} from './api';\nexport function leaf(){return run}",
        );
        let api = format!("{dir}/api.ts");
        ws.write(&api, "export {run} from './impl';");
        ws.write(&format!("{dir}/middle.ts"), "export {run} from './impl';");
        ws.write(&format!("{dir}/impl.ts"), "export function run(){}");
        let engine = WorkspaceEngine::new_default();
        let check = |expected| {
            let scan = Scan::prepare(
                &[ws.path().to_owned()],
                &TreeSitterAstAnalyzer,
                Some(&engine),
                ScanOptions {
                    forward: true,
                    ..Default::default()
                },
                Instant::now() + Duration::from_secs(5),
                &|| false,
            )
            .unwrap();
            let start = scan
                .graph()
                .functions
                .iter()
                .position(|f| f.definition.name == "start")
                .unwrap();
            let graph = scan
                .finish(Some(Forward {
                    start,
                    depth: 2,
                    limit: 10,
                }))
                .unwrap();
            assert!(!graph.partial);
            assert_edge(&graph, "start", &format!("{dir}/leaf.ts"), 2);
            let leaf = graph.functions[start].outgoing[0].target;
            let revisions = graph.revisions_for(&BTreeSet::from([graph.functions[leaf].file]));
            assert_eq!(revisions.len(), expected, "{revisions:?}");
            for (path, _) in revisions {
                assert_eq!(canonicalize_best_effort(&path), path);
            }
        };
        check(2);
        ws.write(&api, "export {run} from './middle';");
        engine.invalidate_paths(&[ws.path().join(api)]);
        check(3);
    }

    #[test]
    fn long_scan_endpoints_have_the_same_priority_with_or_without_io_prefixes() {
        let ws = TempDirGuard::new("trace-long-endpoints");
        let dir = format!("{}/{}", "deep".repeat(30), "nested".repeat(20));
        for (file, name) in [("a", "other"), ("y", "target"), ("z", "start")] {
            ws.write(&format!("{dir}/{file}.rs"), &format!("fn {name}() {{}}"));
        }
        // A read gap keeps the promotion order observable in the final graph.
        std::fs::File::create(ws.path().join("oversized.rs"))
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        let root = canonicalize_best_effort(ws.path());
        let start = root.join(format!("{dir}/z.rs"));
        let target = root.join(format!("{dir}/y.rs"));
        let io_start = canonicalize_best_effort(&start);
        let io_target = canonicalize_best_effort(&target);
        assert_ne!(io_start, start);
        let engine = WorkspaceEngine::new_default();
        for (a, b) in [(&io_start, &io_target), (&start, &target)] {
            let scan = Scan::prepare(
                std::slice::from_ref(&root),
                &TreeSitterAstAnalyzer,
                Some(&engine),
                ScanOptions {
                    start_path: Some(a),
                    target_path: Some(b),
                    ..Default::default()
                },
                Instant::now() + Duration::from_secs(10),
                &|| false,
            )
            .unwrap();
            let graph = scan.finish(None).unwrap();
            assert!(graph.partial);
            let order: Vec<_> = graph
                .functions
                .iter()
                .map(|f| f.definition.name.as_str())
                .collect();
            assert_eq!(order, ["start", "target", "other"]);
        }
    }

    #[test]
    fn trace_disk_reopens_validates_inputs_and_falls_back() {
        const CHILD: &str = "AGYRS_TEST_TRACE_CHILD";
        if let Ok(expected) = std::env::var(CHILD) {
            let root = std::env::current_dir().unwrap().join("repo");
            let engine = WorkspaceEngine::new_default();
            if expected == "0" {
                // This fresh process has only the disk snapshot as a scheduling hint.
                let repo = engine.get_or_create_repo(&root);
                assert!(repo.has_trace_cache());
                let (tx, _rx) = tokio::sync::oneshot::channel();
                let path = repo.root().join("main.ts");
                let shared = ImpactAnalyzer::for_target(
                    &TreeSitterAstAnalyzer,
                    Some(&engine),
                    repo.root(),
                    &path,
                    Instant::now() + Duration::from_secs(10),
                    &tx,
                )
                .unwrap();
                let source = std::fs::read_to_string(&path).unwrap();
                let req = agyrs_core::AstBundleRequest {
                    imports: true,
                    ..Default::default()
                };
                let bundle = shared.analyze_shared_bundle(&path, &source, req, source.len() as u64);
                assert!(!bundle.imports.unwrap().is_empty());
                assert!(shared.pending().is_none());
            }
            links::RELINKED.set(0);
            let graph = Graph::scan_with_engine(
                &[root],
                &TreeSitterAstAnalyzer,
                Some(&engine),
                Instant::now() + Duration::from_secs(10),
                || false,
            )
            .unwrap();
            assert_eq!(links::RELINKED.get(), expected.parse::<usize>().unwrap());
            assert_edge(
                &graph,
                "start",
                &std::env::var("AGYRS_TEST_TRACE_TARGET").unwrap(),
                1,
            );
            assert!(graph.reverse_issues.contains("ambiguous calls skipped"));
            return;
        }
        let ws = TempDirGuard::new("trace-persistent");
        let run = |expected: usize, target: &str, enabled: bool| {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .current_dir(ws.path())
                .env(CHILD, expected.to_string())
                .env("AGYRS_TEST_TRACE_TARGET", target)
                .env("AGYRS_INDEX_DISK_CACHE", if enabled { "1" } else { "0" })
                .env("AGYRS_PLUGIN_DATA", ws.path().join("data"))
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout} {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        ws.write(
            "repo/main.ts",
            "import {item} from '@app/item';\nfunction start(){item()}",
        );
        ws.write("repo/other.ts", "function other(){item()}");
        ws.write("repo/a/item.ts", "export function item(){}");
        ws.write("repo/b/item.ts", "export function item(){}");
        let configure = |dir: &str| {
            ws.write(
                "repo/tsconfig.json",
                &format!(r#"{{"compilerOptions":{{"paths":{{"@app/*":["./{dir}/*"]}}}}}}"#),
            )
        };
        configure("a");
        run(2, "a/item.ts", false);
        let dir = ws.path().join("data/index-cache");
        assert!(!dir.exists());
        run(2, "a/item.ts", true);
        run(0, "a/item.ts", true);
        run(2, "a/item.ts", false);
        configure("b");
        run(2, "b/item.ts", true);
        ws.write(
            "repo/main.ts",
            "import {item} from './a/item';\nfunction start(){item()}",
        );
        run(2, "a/item.ts", true);
        run(0, "a/item.ts", true);
        let snapshot = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|path| path.to_string_lossy().ends_with(".trace1.bin"))
            .unwrap();
        std::fs::write(snapshot, b"truncated").unwrap();
        run(2, "a/item.ts", true);
        run(0, "a/item.ts", true);
    }

    #[test]
    fn reverse_switch_reuses_links_and_rechecks_edits() {
        let ws = TempDirGuard::new("reverse-switch");
        ws.write("a.ts", "export function first(){}");
        ws.write("b.ts", "export function second(){}");
        for compact in [false, true] {
            ws.write(
                "z.ts",
                "import {first} from './a';\nfunction entry(){first()}",
            );
            if compact {
                let padding =
                    " ".repeat(crate::dep_graph::call_cache::FULL_TEXT_BUDGET as usize / 4);
                for n in 0..4 {
                    ws.write(&format!("padding{n}.ts"), &padding);
                }
            }
            let engine = WorkspaceEngine::new_default();
            let query = |start: &str, target: Option<&str>, expected, relinks| {
                let start = canonicalize_best_effort(&ws.path().join(start));
                let target = target.map(|path| canonicalize_best_effort(&ws.path().join(path)));
                links::RELINKED.set(0);
                let graph = Scan::prepare(
                    &[ws.path().to_owned()],
                    &TreeSitterAstAnalyzer,
                    Some(&engine),
                    ScanOptions {
                        start_path: Some(&start),
                        target_path: target.as_deref(),
                        ..Default::default()
                    },
                    Instant::now() + Duration::from_secs(10),
                    &|| false,
                )
                .unwrap()
                .finish(None)
                .unwrap();
                assert!(!graph.partial);
                assert_edge(&graph, "entry", expected, 1);
                assert_eq!(
                    links::RELINKED.get(),
                    relinks,
                    "{start:?}, compact={compact}"
                );
            };
            query("z.ts", None, "a.ts", 1);
            query("b.ts", Some("a.ts"), "a.ts", 0);
            query("a.ts", None, "a.ts", 0);
            ws.write(
                "z.ts",
                "import {second} from './b';\nfunction entry(){second()}",
            );
            engine.invalidate_paths(&[ws.path().join("z.ts")]);
            query("b.ts", None, "b.ts", 1);
            query("z.ts", None, "b.ts", 0);
        }
    }

    #[test]
    fn compact_trace_reuses_unchanged_files_but_rechecks_declarations() {
        let ws = TempDirGuard::new("compact-relink");
        let padding = format!(
            "//{}",
            " ".repeat(crate::dep_graph::call_cache::FULL_TEXT_BUDGET as usize / 4)
        );
        for n in 0..4 {
            ws.write(&format!("padding{n}.ts"), &padding);
        }
        let engine = WorkspaceEngine::new_default();
        ws.write(
            "app.ts",
            "import {run} from './api';\nfunction entry(){run()}",
        );
        ws.write("api.ts", "export {one as run} from './lib';");
        ws.write("lib.ts", "export function one(){}\nexport function two(){}");
        ws.write("other.ts", "function other(){one()}");
        checked_scan(&ws, &engine, 2);
        checked_scan(&ws, &engine, 0);
        let edit = |path: &str, text: &str, expected| {
            ws.write(path, text);
            engine.invalidate_paths(&[ws.path().join(path)]);
            checked_scan(&ws, &engine, expected)
        };
        let graph = edit("other.ts", "function other(){two()}", 1);
        assert_edge(&graph, "other", "lib.ts", 2);
        let graph = edit("api.ts", "export {two as run} from './lib';", 1);
        assert_edge(&graph, "entry", "lib.ts", 2);
        edit("other.ts", "function other(){}", 0);
        edit("other.ts", "function other(){two()}", 1);
        edit(
            "lib.ts",
            "export function one(){}\nexport function renamed(){}",
            2,
        );
        checked_scan(&ws, &engine, 0);
    }

    #[test]
    fn large_reverse_index_checks_forwarding_modules_and_reuses_resolved_edges() {
        let ws = TempDirGuard::new("trace-large-reverse");
        let padding = format!(
            "//{}",
            " ".repeat(crate::dep_graph::call_cache::FULL_TEXT_BUDGET as usize / 4)
        );
        for n in 0..4 {
            ws.write(&format!("padding{n}.ts"), &padding);
        }
        ws.write(
            "app.ts",
            "import {run} from './api';\r\nfunction entry(){ return () => run() }",
        );
        ws.write("api.ts", "export {work as run} from './one';");
        ws.write("one.ts", "export function work(){}");
        ws.write("two.ts", "export function work(){}");
        let engine = WorkspaceEngine::new_default();
        let check = |expected, relinks, partial| {
            links::RELINKED.set(0);
            let graph = Graph::scan_with_engine(
                &[ws.path().to_owned()],
                &TreeSitterAstAnalyzer,
                Some(&engine),
                Instant::now() + Duration::from_secs(10),
                || false,
            )
            .unwrap();
            assert_eq!(links::RELINKED.get(), relinks);
            assert_eq!(graph.partial, partial);
            assert_edge(&graph, "entry", expected, 1);
            let caller = graph
                .functions
                .iter()
                .find(|f| f.definition.name == "entry")
                .unwrap();
            assert!(caller.outgoing[0].via_closure);
            let revisions = graph.revisions_for(&BTreeSet::from([caller.file]));
            assert!(revisions.iter().any(|(path, _)| path.ends_with("api.ts")));
        };
        check("one.ts", 1, false);
        check("one.ts", 0, false);
        ws.write("api.ts", "export {work as run} from './two';");
        engine.invalidate_paths(&[ws.path().join("api.ts")]);
        check("two.ts", 1, false);
        check("two.ts", 0, false);

        // Keep each file below the per-file cap. The tenth pushes the ordered
        // scan over the workspace entry budget. The same cutoff must remain
        // visible on a warm hit and disappear once the final file fits.
        let calls = "f();".repeat(MAX_ENTRIES / 10);
        let mut paths = Vec::new();
        for n in 0..10 {
            let path = format!("z{n}.ts");
            ws.write(&path, &format!("function filler{n}(){{{calls}}}"));
            paths.push(ws.path().join(path));
        }
        engine.invalidate_paths(&paths);
        check("two.ts", 10, true);
        check("two.ts", 0, true);
        // Promoting a file already inside the budget preserves the cutoff.
        let inside = canonicalize_best_effort(&ws.path().join("two.ts"));
        links::RELINKED.set(0);
        let switched = Scan::prepare(
            &[ws.path().to_owned()],
            &TreeSitterAstAnalyzer,
            Some(&engine),
            ScanOptions {
                start_path: Some(&inside),
                ..Default::default()
            },
            Instant::now() + Duration::from_secs(10),
            &|| false,
        )
        .unwrap()
        .finish(None)
        .unwrap();
        assert!(switched.partial);
        assert_edge(&switched, "entry", "two.ts", 1);
        assert_eq!(links::RELINKED.get(), 0);
        // Both requested endpoints must survive an otherwise identical cutoff.
        let start = canonicalize_best_effort(&paths[8]);
        let target = canonicalize_best_effort(&paths[9]);
        let selected = Scan::prepare(
            &[ws.path().to_owned()],
            &TreeSitterAstAnalyzer,
            Some(&engine),
            ScanOptions {
                start_path: Some(&start),
                target_path: Some(&target),
                all_languages: true,
                ..Default::default()
            },
            Instant::now() + Duration::from_secs(10),
            &|| false,
        )
        .unwrap();
        let selected = selected.finish(None).unwrap();
        assert!(selected.partial);
        assert!(links::RELINKED.get() > 0);
        for path in [start, target] {
            assert!(selected.sources.iter().any(|s| s.path == path));
        }
        ws.write("z9.ts", "function filler9(){f()}");
        engine.invalidate_paths(&paths[9..]);
        check("two.ts", 11, false);
        check("two.ts", 0, false);
    }

    #[test]
    fn filtered_imports_and_dynamic_objects_do_not_invent_calls() {
        let ws = TempDirGuard::new("trace-dynamic-receivers");
        ws.write("app.ts", "import { run } from './helper.test';\nimport { service } from './prod';\nfunction entry(){run();service.run()}\nclass Foo{constructor(){}}\nfunction make(){new registry.Foo();new a.b.Foo()}");
        ws.write("helper.test.ts", "export function run(){}");
        ws.write(
            "prod.ts",
            "export const service = {run: Math.random}; export function run(){}",
        );
        ws.write("src/lib.rs", "mod prod; mod mock; mod model; mod methods;\nuse crate::prod::run;\nuse crate::model::Client;\nfn production(){run()}\n#[test]\nfn check(){use crate::mock::fake as run; run()}\nfn create(){ Client::open() }");
        ws.write("src/prod.rs", "pub fn run(){}");
        ws.write("src/mock.rs", "pub fn fake(){}");
        ws.write("src/model.rs", "pub struct Client;");
        ws.write(
            "src/methods.rs",
            "use crate::model::Client;\nimpl Client{pub fn open(){}}",
        );
        ws.write("util.py", "def process(): pass\n");
        ws.write("pkg.py", "import util as u\ndef execute(): u.process()\n");
        ws.write(
            "client.py",
            "class Client:\n    def start(self): self.finish()\n    @classmethod\n    def build(cls): cls.finish()\n",
        );
        ws.write("other.py", "class Client:\n    def finish(self): pass\n");
        ws.write(
            "client.php",
            "<?php namespace App; class Client { function send() { $this->finish(); } }",
        );
        ws.write(
            "other.php",
            "<?php namespace Lib; class Client { function finish() {} }",
        );
        let graph = Scan::prepare(
            &[ws.path().to_owned()],
            &TreeSitterAstAnalyzer,
            None,
            ScanOptions {
                exclude_tests: true,
                ..Default::default()
            },
            Instant::now() + Duration::from_secs(5),
            &|| false,
        )
        .unwrap()
        .finish(None)
        .unwrap();
        assert_edge(&graph, "production", "src/prod.rs", 1);
        assert_edge(&graph, "create", "src/methods.rs", 2);
        assert_edge(&graph, "execute", "util.py", 1);
        for caller in ["entry", "make", "start", "build", "send"] {
            let f = graph
                .functions
                .iter()
                .find(|f| f.definition.name == caller)
                .unwrap();
            assert!(f.outgoing.is_empty(), "{caller}: {f:?}");
            assert!(!f.issues.is_empty());
        }
    }

    #[test]
    fn trace_resolves_receivers_constructors_and_transitive_reexports() {
        let ws = TempDirGuard::new("trace-members");
        ws.write("impl.ts", "export class Client {\n constructor() {}\n static open() {}\n run() { this.finish() }\n finish() {}\n}\nexport function process() {}\n");
        ws.write(
            "other.ts",
            "class Client { static open() {} finish() {} } function process() {}",
        );
        ws.write(
            "facade.ts",
            "export { Client, process as execute } from './impl';",
        );
        ws.write(
            "api.ts",
            "export { Client as Service, execute as run } from './facade';",
        );
        ws.write("app.ts", "import { Service as S, run as invoke } from './api';\nimport * as lib from './impl';\nfunction start(){ invoke() }\nfunction init(){ new S() }\nfunction connect(){ S.open() }\nfunction foo(){ lib.process() }\n");
        ws.write("lib.rs", "impl A { fn top(&self) { self.done() } fn done(&self) {} }\nimpl B { fn done(&self) {} }");
        let graph = scan(&ws);
        for (caller, line) in [
            ("start", 7),
            ("init", 2),
            ("connect", 3),
            ("foo", 7),
            ("run", 5),
        ] {
            assert_edge(&graph, caller, "impl.ts", line);
        }
        assert_edge(&graph, "top", "lib.rs", 1);
    }

    #[test]
    fn trace_self_requires_a_shared_type_across_rust_impls() {
        let ws = TempDirGuard::new("trace-split-impl");
        ws.write(
            "src/lib.rs",
            "mod model; mod first; mod second; mod other;\n",
        );
        ws.write(
            "src/model.rs",
            "pub struct Client;\nimpl Client { pub fn start(&self) { self.run() } pub fn done(&self) {} }\n",
        );
        ws.write(
            "src/first.rs",
            "use crate::model::Client as Active;\nimpl Active { pub fn run(&self) { self.finish() } }\n",
        );
        ws.write(
            "src/second.rs",
            "use crate::model::Client;\nimpl Client { pub fn finish(&self) { self.done() } }\n",
        );
        ws.write(
            "src/other.rs",
            "pub struct Client;\nimpl Client { pub fn done(&self) {} }\n",
        );
        let graph = scan(&ws);
        assert_edge(&graph, "start", "src/first.rs", 2);
        assert_edge(&graph, "run", "src/second.rs", 2);
        assert_edge(&graph, "finish", "src/model.rs", 2);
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

    #[test]
    fn scoped_trace_reuses_indexed_revision_and_rejects_a_changed_stamp() {
        use std::fs::{File, FileTimes};
        use std::os::windows::fs::FileTimesExt;
        use std::time::UNIX_EPOCH;

        if !crate::isolated_plugin_data::in_child() {
            return;
        }

        const MODIFIED: u64 = 1_610_002_147;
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
    fn racing_resolver_publications_share_only_a_fresh_matching_walk() {
        let ws = TempDirGuard::new("trace-resolver-race");
        ws.write("app.ts", "export function run() {}");
        ws.write("tsconfig.json", r#"{"extends":"./base.json"}"#);
        ws.write("base.json", "{}");
        let root = ws.path();
        let cache = links::LinkCache::default();
        let files = HashSet::from(["app.ts".to_owned(), "tsconfig.json".to_owned()]);
        // Both scans observed an empty slot before either finished building.
        let publish = |previous, root: &Path, known: HashSet<String>| {
            let manifests = snapshot_trace_manifests(root, &known);
            let built = Arc::new(ImportResolver::build(root, known));
            cache.publish_resolver(previous, root, built, manifests)
        };
        let first = publish(None, root, files.clone());
        let second = publish(None, root, files.clone());
        assert!(Arc::ptr_eq(&first, &second));

        let mut changed = files.clone();
        changed.insert("extra.ts".to_owned());
        assert!(!Arc::ptr_eq(&first, &publish(None, root, changed)));
        let other = TempDirGuard::new("trace-other-root");
        let foreign = publish(None, other.path(), files.clone());
        assert!(!Arc::ptr_eq(&first, &foreign));
        ws.write("base.json", r#"{"compilerOptions":{"baseUrl":"."}}"#);
        assert!(!Arc::ptr_eq(&first, &publish(None, root, files.clone())));
        // A losing scan with different inputs keeps its own resolver local.
        assert!(Arc::ptr_eq(&first, &cache.cached_resolver_arc().unwrap()));

        // Two refreshes of the same stale entry converge on its replacement.
        let old = cache.resolver();
        let refreshed = publish(old.as_ref(), root, files.clone());
        assert!(!Arc::ptr_eq(&first, &refreshed));
        let concurrent = publish(old.as_ref(), root, files.clone());
        assert!(Arc::ptr_eq(&refreshed, &concurrent));
        ws.write("tsconfig.json", "{}");
        let stale = publish(old.as_ref(), root, files);
        assert!(!Arc::ptr_eq(&refreshed, &stale));
        assert!(Arc::ptr_eq(
            &refreshed,
            &cache.cached_resolver_arc().unwrap()
        ));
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
                assert_eq!(file.relative(), format!("src/{name}.rs"));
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
