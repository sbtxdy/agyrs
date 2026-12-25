//! Collect declaration slots in deterministic order. A caller chooses which
//! links to materialize after it has resolved the starting selector.
use super::links::ExactKey;
use super::{
    Bindings, CallFunction, Function, Graph, MAX_BYTES, MAX_ENTRIES, MAX_FILE_BYTES, MAX_FILES,
    Source, TraceCache, family, is_trace_config, resolve_for_root,
};
use crate::dep_graph::call_cache::{BoundFile, FULL_TEXT_BUDGET, Version, declaration};
use crate::dep_graph::resolve::ImportResolver;
use crate::dep_graph::resolve::js_ts::TsProject;
use agyrs_core::AstAnalyzer;
use agyrs_core::ignore_rules::build_repo_walk_builder;
use agyrs_core::lang::{FileLang, is_test_path};
use agyrs_core::paths::{
    canonicalize_best_effort, find_git_root, join_posix, rel_posix_under, to_windows_io_path,
};
use agyrs_core::workspace::{FileChangeStamp, WorkspaceEngine, read_stamped_text_auto_gb};
use rayon::prelude::*;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Default)]
pub struct Timings {
    pub walk_ms: u64,
    pub parse_ms: u64,
    pub resolve_ms: u64,
    pub link_ms: u64,
}

#[derive(Default)]
pub struct ScanOptions<'a> {
    pub forward: bool,
    pub start_path: Option<&'a Path>,
    pub target_path: Option<&'a Path>,
    /// LSP edges and separately selected path endpoints can span languages.
    pub all_languages: bool,
    pub exclude_tests: bool,
}

pub struct Forward {
    pub start: usize,
    pub depth: usize,
    pub limit: usize,
}

pub struct Scan<'a> {
    graph: Graph,
    // Some AstAnalyzer implementations omit call extraction entirely. A
    // successful parse, even without named functions, rules that out.
    pub(crate) no_call_data: bool,
    syntax: Vec<Arc<[CallFunction]>>,
    positions: Vec<usize>,
    inputs: Inputs<'a>,
    start_input: Option<usize>,
    cache_links: bool,
    exact: Option<ExactKey>,
    deadline: Instant,
    cancelled: &'a dyn Fn() -> bool,
}

struct Context {
    root: PathBuf,
    cache: Option<TraceCache>,
    resolver: Arc<ImportResolver>,
    exports: HashMap<String, Exporter>,
    ts_modules: Vec<TsModule>,
}

struct TsModule {
    input: usize,
    source: Option<usize>,
    bound: BoundFile,
}

impl TsModule {
    fn bindings(
        &self,
        path: &str,
        resolver: &ImportResolver,
        project: &TsProject,
    ) -> Arc<Bindings> {
        let Some(source) = &self.bound.ts_source else {
            return Arc::clone(&self.bound.bindings);
        };
        let parsed = &self.bound.parsed;
        let mut bindings = Bindings::collect_in_project(
            path,
            &source.lines().collect::<Vec<_>>(),
            &parsed.imports,
            Some(resolver),
            Some(project),
        );
        bindings.bind_namespace_members(&parsed.functions);
        Arc::new(bindings)
    }
}

impl Context {
    fn record_exports(&mut self, input: &Input, bindings: &Arc<Bindings>, revision: &str) {
        if !bindings.exports.is_empty() {
            self.exports.insert(
                input.relative.clone(),
                Exporter {
                    bindings: Arc::clone(bindings),
                    path: input.path.clone(),
                    revision: revision.to_owned(),
                },
            );
        }
    }

    fn bind_ts_projects(
        &mut self,
        files: &[Input],
        sources: &mut [Source],
        start: Option<&str>,
        check: &impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let modules = std::mem::take(&mut self.ts_modules);
        if !modules
            .iter()
            .any(|module| module.bound.ts_source.is_some())
        {
            return Ok(());
        }
        let mut queue = VecDeque::new();
        let mut pending = HashMap::new();
        let selected = start.and_then(|path| self.resolver.ts_project(path));
        let preferred = selected.map(|project| project.order);
        for (index, module) in modules.iter().enumerate() {
            check()?;
            let path = files[module.input].relative.as_str();
            if let Some((default, owners)) = self.resolver.ts_projects(path) {
                // The entry point only breaks ties between equally specific roots.
                let project = selected
                    .filter(|project| project.mask() & owners != 0)
                    .unwrap_or(default);
                queue.push_back((index, project));
            } else {
                pending.insert(path, index);
            }
        }
        // Finish one project before the next, starting with the selected entry.
        // A single previous owner per module then also breaks cycles.
        queue
            .make_contiguous()
            .sort_unstable_by_key(|(_, project)| (Some(project.order) != preferred, project.order));
        let mut visited = vec![None; modules.len()];
        let mut resolved = HashMap::new();
        while let Some((index, project)) = queue.pop_front() {
            check()?;
            if let Some(previous) = visited[index]
                && (previous == project.order || Some(previous) == preferred)
            {
                continue;
            }
            visited[index] = Some(project.order);
            let module = &modules[index];
            let bindings = module.bindings(&files[module.input].relative, &self.resolver, project);
            for path in &bindings.files {
                if let Some(&next) = pending.get(path.as_str())
                    && project.accepts_dependency(path)
                {
                    queue.push_front((next, project));
                }
            }
            if module.bound.ts_source.is_some() {
                // Without a selected owner, conflicting paths must remain ambiguous.
                let current = resolved
                    .entry(index)
                    .or_insert_with(|| Arc::clone(&bindings));
                if *current != bindings {
                    *current = Arc::clone(&module.bound.bindings);
                }
            }
        }
        for (index, bindings) in resolved {
            let module = &modules[index];
            let input = &files[module.input];
            if bindings.exports.is_empty() {
                self.exports.remove(&input.relative);
            } else {
                self.record_exports(input, &bindings, &module.bound.revision);
            }
            if let Some(source) = module.source {
                sources[source].bindings = bindings;
            }
        }
        Ok(())
    }
}

struct Exporter {
    bindings: Arc<Bindings>,
    path: PathBuf,
    revision: String,
}

struct Input {
    path: PathBuf,
    relative: String,
    root: usize,
    family: FileLang,
    catalog_version: Option<u64>,
}

struct Inputs<'a> {
    analyzer: &'a dyn AstAnalyzer,
    missing_grammars: BTreeSet<&'static str>,
    files: Vec<Input>,
    indexed_bytes: u64,
    contexts: Vec<Context>,
    family: Option<FileLang>,
    exclude_tests: bool,
    partial: bool,
}

impl Inputs<'_> {
    fn load_calls(
        &self,
        source: &mut Source,
        syntax: &mut Arc<[CallFunction]>,
        compact: bool,
    ) -> Result<(), String> {
        if !source.deferred {
            return Ok(());
        }
        let input = &self.files[source.input];
        let cx = &self.contexts[input.root];
        let bound = input
            .read(cx, false)
            .and_then(|data| input.parse(cx, self.analyzer, data, compact, None))
            .filter(|bound| {
                bound.revision == source.revision && bound.parsed.functions.len() == syntax.len()
            })
            .ok_or_else(|| {
                format!(
                    "Trace source changed while resolving {}. Retry.",
                    source.display
                )
            })?;
        *syntax = Arc::clone(&bound.parsed.functions);
        source.deferred = false;
        Ok(())
    }

    fn add(
        &mut self,
        path: &Path,
        rel: &str,
        version: Option<u64>,
        known: &mut HashSet<String>,
    ) -> bool {
        let Some(family) = family(path) else {
            if is_trace_config(rel) {
                known.insert(rel.to_owned());
            }
            return true;
        };
        // Filter declarations, but keep import identities even for excluded tests.
        known.insert(rel.to_owned());
        if self.family.is_some_and(|wanted| wanted != family)
            || self.exclude_tests && is_test_path(Path::new(rel))
        {
            return true;
        }
        if let Some(name) = family.optional_grammar()
            && !self.analyzer.is_supported_path(path)
        {
            self.missing_grammars.insert(name);
            return true;
        }
        if self.files.len() == MAX_FILES {
            self.partial = true;
            return false;
        }
        self.files.push(Input {
            path: to_windows_io_path(path).into_owned(),
            relative: rel.to_owned(),
            root: self.contexts.len(),
            family,
            catalog_version: version,
        });
        true
    }

    fn catalog(&mut self, cache: &TraceCache, known: &mut HashSet<String>) -> bool {
        // Scoped walks have their own ignore rules and depth origin.
        if !cache.prefix.is_empty() {
            return false;
        }
        cache.repo.sync_if_needed(false);
        cache.repo.recheck_catalog_membership();
        let state = cache.repo.read_state();
        if !state.has_healthy_catalog() || state.skipped_errors != 0 || state.unreachable_dirs != 0
        {
            return false;
        }
        for file in &state.files {
            let before = self.files.len();
            if !self.add(&file.abs_path, &file.rel_posix, Some(file.version), known) {
                break;
            }
            if self.files.len() != before {
                self.indexed_bytes = self.indexed_bytes.saturating_add(file.fingerprint.len);
            }
        }
        true
    }

    fn walk(
        &mut self,
        root: &Path,
        known: &mut HashSet<String>,
        check: &impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let builder = build_repo_walk_builder(root, 32, find_git_root(root).is_some());
        for entry in builder.build() {
            check()?;
            let Ok(entry) = entry else {
                self.partial = true;
                continue;
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let Some(rel) = rel_posix_under(root, entry.path()) else {
                self.partial = true;
                continue;
            };
            if !self.add(entry.path(), &rel, None, known) {
                break;
            }
        }
        Ok(())
    }
}

fn check_budget(deadline: Instant, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    if cancelled() {
        return Err("Cancelled while tracing calls.".to_owned());
    }
    if Instant::now() >= deadline {
        return Err("[partial] Trace timed out; narrow cwd.".to_owned());
    }
    Ok(())
}

enum Loaded {
    Ready(BoundFile, Version),
    Text {
        source: Arc<str>,
        indexed: bool,
        version: Option<Version>,
    },
}

impl Loaded {
    fn bytes(&self) -> usize {
        match self {
            Self::Ready(file, _) => file.parsed.source_bytes,
            Self::Text { source, .. } => source.len(),
        }
    }

    fn version(&self) -> Option<Version> {
        match self {
            Self::Ready(_, version) => Some(*version),
            Self::Text { version, .. } => *version,
        }
    }
}

impl Input {
    fn key<'a>(&'a self, cx: &Context) -> std::borrow::Cow<'a, str> {
        match cx.cache.as_ref() {
            Some(cache) if !cache.prefix.is_empty() => {
                join_posix(&cache.prefix, &self.relative).into()
            }
            _ => self.relative.as_str().into(),
        }
    }

    fn read(&self, cx: &Context, declarations_only: bool) -> Option<Loaded> {
        let cache = cx.cache.as_ref();
        let key = self.key(cx);
        let (fp, stamp) = FileChangeStamp::probe_regular_file(&self.path)?;
        if fp.len > MAX_FILE_BYTES {
            return None;
        }
        // A disk walk can still have an indexed version. Without it, compare
        // the text identity or revision instead of trusting a shared sentinel.
        let generation = self.catalog_version.or_else(|| {
            let state = cache?.repo.read_state();
            Some(state.files.get(*state.path_to_idx.get(&*key)?)?.version)
        });
        let version = generation.map(|id| (fp, stamp, id));
        if let Some(cache) = cache
            && let Some(version) = version
        {
            if let Some(hit) =
                cache
                    .graph
                    .calls
                    .lock()
                    .get_bound(&key, version, &cx.resolver, declarations_only)
            {
                return Some(Loaded::Ready(hit, version));
            }
            if let Some(source) = cache.verified_text(&self.path, &key, version) {
                return Some(Loaded::Text {
                    source,
                    indexed: true,
                    version: Some(version),
                });
            }
        }
        // A directory in the catalog could have been replaced by a junction.
        if canonicalize_best_effort(&self.path) != self.path {
            return None;
        }
        let (source, fp, stamp) = read_stamped_text_auto_gb(&self.path, MAX_FILE_BYTES)?;
        Some(Loaded::Text {
            source: source.into(),
            indexed: false,
            version: generation.map(|id| (fp, stamp, id)),
        })
    }

    fn parse(
        &self,
        cx: &Context,
        analyzer: &dyn AstAnalyzer,
        loaded: Loaded,
        declarations_only: bool,
        pending: Option<&super::PendingCalls>,
    ) -> Option<BoundFile> {
        let (source, indexed, version) = match loaded {
            Loaded::Ready(file, _) => return Some(file),
            Loaded::Text {
                source,
                indexed,
                version,
            } => (source, indexed, version),
        };
        let key = self.key(cx);
        let cache = cx.cache.as_ref();
        let indexed = indexed.then_some(&source);
        let (revision, parsed) =
            super::parse_file(analyzer, cache, &self.path, &key, &source, indexed, pending)?;
        let lines: Vec<_> = source.lines().collect();
        let mut bindings =
            Bindings::collect(&self.relative, &lines, &parsed.imports, Some(&cx.resolver));
        if self.family == FileLang::Rust {
            bindings.bind_inline_aliases(&parsed.imports, &parsed.functions);
        }
        bindings.bind_namespace_members(&parsed.functions);
        let file = BoundFile {
            revision,
            ts_source: cx
                .resolver
                .needs_ts_project(&self.relative, &parsed.imports)
                .then(|| Arc::clone(&source)),
            parsed,
            bindings: Arc::new(bindings),
        };
        if let Some(cache) = cache {
            let compact = declarations_only
                && file.ts_source.is_none()
                && version.is_some_and(|(_, stamp, _)| stamp != FileChangeStamp::default());
            // This request retains its parse. Forward traces visit a subset of
            // these calls, and large reverse traces can replay linked edges.
            let (cached, indexed) = if compact {
                (file.declarations(), None)
            } else {
                (file.clone(), indexed)
            };
            cache
                .graph
                .calls
                .lock()
                .insert(&key, indexed, version, &cx.resolver, cached);
        }
        Some(file)
    }
}

pub(super) fn columns(functions: &[CallFunction], lines: &[&str]) -> Box<[Option<usize>]> {
    let mut previous = (0, 0, 0);
    functions
        .iter()
        .map(|definition| {
            let prefix = lines
                .get(definition.line.checked_sub(1)?)?
                .get(..definition.byte_column0)?;
            if previous.0 != definition.line || previous.1 > prefix.len() {
                previous = (definition.line, 0, 0);
            }
            let utf16 = previous.2 + prefix[previous.1..].encode_utf16().count();
            previous = (definition.line, prefix.len(), utf16);
            Some(utf16)
        })
        .collect()
}

impl Source {
    fn expand_bindings(&mut self, cx: &Context) -> bool {
        if !self.bindings.imports_any(&cx.exports) {
            return true;
        }
        Arc::make_mut(&mut self.bindings).expand_reexports(|path, name| {
            let module = cx.exports.get(path)?;
            let exports = &module.bindings.exports;
            if exports.contains_key(name) || exports.contains_key("*") {
                self.forwarders
                    .insert((module.path.clone(), module.revision.clone()));
            }
            Some(exports)
        })
    }
}

impl<'a> Scan<'a> {
    pub fn graph(&self) -> &Graph {
        &self.graph
    }

    pub fn prepare(
        roots: &[PathBuf],
        analyzer: &'a dyn AstAnalyzer,
        engine: Option<&WorkspaceEngine>,
        options: ScanOptions<'_>,
        deadline: Instant,
        cancelled: &'a dyn Fn() -> bool,
    ) -> Result<Self, String> {
        Self::prepare_with_pending(roots, analyzer, engine, options, deadline, cancelled, None)
    }

    pub(crate) fn prepare_with_pending(
        roots: &[PathBuf],
        analyzer: &'a dyn AstAnalyzer,
        engine: Option<&WorkspaceEngine>,
        options: ScanOptions<'_>,
        deadline: Instant,
        cancelled: &'a dyn Fn() -> bool,
        pending: Option<&super::PendingCalls>,
    ) -> Result<Self, String> {
        let check = || check_budget(deadline, cancelled);
        for path in options.start_path.into_iter().chain(options.target_path) {
            if let Some(name) = agyrs_core::lang::missing_grammar(analyzer, path) {
                return Err(agyrs_core::lang::grammar_unavailable(name));
            }
        }
        let mut inputs = Inputs {
            analyzer,
            missing_grammars: BTreeSet::new(),
            files: Vec::new(),
            indexed_bytes: 0,
            contexts: Vec::new(),
            family: options
                .start_path
                .filter(|_| !options.all_languages)
                .and_then(family),
            exclude_tests: options.exclude_tests,
            partial: false,
        };
        let mut timings = Timings::default();
        for root in roots {
            check()?;
            let start = Instant::now();
            let root = canonicalize_best_effort(root);
            let mut known = HashSet::new();
            let cache = engine.and_then(|engine| TraceCache::new(engine, &root));
            if !cache
                .as_ref()
                .is_some_and(|c| inputs.catalog(c, &mut known))
            {
                inputs.walk(&root, &mut known, &check)?;
            }
            timings.walk_ms += start.elapsed().as_millis() as u64;
            check()?;
            let start = Instant::now();
            let resolver = resolve_for_root(&root, known, cache.as_ref(), !inputs.partial);
            inputs.contexts.push(Context {
                root,
                cache,
                resolver,
                exports: HashMap::new(),
                ts_modules: Vec::new(),
            });
            timings.resolve_ms += start.elapsed().as_millis() as u64;
            if inputs.files.len() == MAX_FILES && inputs.partial {
                break;
            }
        }
        inputs.files.sort_by(|a, b| a.path.cmp(&b.path));
        // Only an unfiltered single-root graph has a stable mapping from
        // declarations to caller slots. Warm scans use the resident caches.
        if !inputs.files.is_empty()
            && !inputs.partial
            && !options.forward
            && !options.exclude_tests
            && let [context] = inputs.contexts.as_mut_slice()
            && let Some(cache) = &mut context.cache
            && cache.prefix.is_empty()
            && let Some(abi) = analyzer.call_graph_abi()
        {
            cache.disk = super::disk::Session::open(&cache.repo, abi, deadline);
        }
        // Admit explicit endpoints before the byte and call budgets are spent
        // on unrelated files. Only promote files already accepted by the walk.
        let single_root = !options.forward && !inputs.partial && inputs.contexts.len() == 1;
        let mut promotions = Vec::new();
        for path in [options.target_path, options.start_path]
            .into_iter()
            .flatten()
        {
            if let Some(index) = inputs.files.iter().position(|file| file.path == path)
                && index > 0
            {
                inputs.files[..=index].rotate_right(1);
                if single_root {
                    promotions.push(index);
                }
            }
        }
        let compact_root = single_root && inputs.indexed_bytes > FULL_TEXT_BUDGET;
        let exact = compact_root.then(|| ExactKey {
            resolver: Arc::downgrade(&inputs.contexts[0].resolver),
            files: Vec::with_capacity(inputs.files.len()),
            exclude_tests: options.exclude_tests,
        });
        let mut scan = Self {
            no_call_data: !inputs.partial && inputs.missing_grammars.is_empty(),
            graph: Graph {
                partial: inputs.partial || !inputs.missing_grammars.is_empty(),
                missing_grammars: std::mem::take(&mut inputs.missing_grammars),
                timings,
                ..Default::default()
            },
            syntax: Vec::new(),
            positions: Vec::new(),
            start_input: inputs
                .files
                .first()
                .is_some_and(|file| options.start_path == Some(&file.path))
                .then_some(0),
            inputs,
            cache_links: false,
            exact,
            deadline,
            cancelled,
        };
        let mut bytes = 0;
        let mut entries = 0;
        let mut partial_syntax = false;
        let mut exhausted = false;
        let mut admitted = Vec::new();
        let started = Instant::now();
        let mut offset = 0;
        while offset < scan.inputs.files.len() {
            check()?;
            // Limit speculative reads to the remaining byte budget. Decoded
            // bytes, including files the parser rejects, count before parsing.
            let count = ((MAX_BYTES - bytes) / MAX_FILE_BYTES as usize).clamp(1, 48);
            let end = (offset + count).min(scan.inputs.files.len());
            let inputs = &scan.inputs;
            let files = &inputs.files[offset..end];
            let compact = |file: &Input| {
                compact_root || options.forward && options.start_path != Some(&file.path)
            };
            let read = |file: &Input| {
                let cx = &inputs.contexts[file.root];
                let need_full = cx.cache.as_ref().is_some_and(|cache| cache.disk.is_some());
                file.read(cx, compact(file) && !need_full)
            };
            let mut loaded: Vec<_> = if files.len() >= 8 {
                files.par_iter().map(read).collect()
            } else {
                files.iter().map(read).collect()
            };
            for (index, item) in loaded.iter().enumerate() {
                let Some(item) = item else {
                    scan.no_call_data = false;
                    continue;
                };
                if item.bytes() > MAX_BYTES - bytes {
                    loaded.truncate(index);
                    exhausted = true;
                    break;
                }
                bytes += item.bytes();
                if let Some(key) = &mut scan.exact {
                    if let Some(version) =
                        item.version().filter(|v| v.1 != FileChangeStamp::default())
                    {
                        key.files.push((files[index].relative.clone(), version));
                    } else {
                        scan.exact = None;
                    }
                }
            }
            check()?;
            let parse = |(i, item): (usize, Option<Loaded>)| {
                let file = &files[i];
                if Instant::now() >= deadline {
                    return None;
                }
                file.parse(
                    &inputs.contexts[file.root],
                    analyzer,
                    item?,
                    compact(file),
                    pending,
                )
            };
            let parsed: Vec<_> = if loaded.len() >= 8 {
                loaded.into_par_iter().enumerate().map(parse).collect()
            } else {
                loaded.into_iter().enumerate().map(parse).collect()
            };
            for (i, result) in parsed.into_iter().enumerate() {
                check()?;
                let Some(bound) = result else {
                    scan.graph.partial = true;
                    continue;
                };
                scan.no_call_data = false;
                let input = &scan.inputs.files[offset + i];
                let cx = &mut scan.inputs.contexts[input.root];
                if let Some(session) = cx.cache.as_mut().and_then(|cache| cache.disk.as_mut()) {
                    session.record(&input.relative, Arc::clone(&bound.parsed));
                }
                cx.record_exports(input, &bound.bindings, &bound.revision);
                partial_syntax |= bound.parsed.partial;
                entries += (0..bound.parsed.functions.len())
                    .map(|i| 1 + bound.parsed.call_count(i))
                    .sum::<usize>();
                if entries > MAX_ENTRIES {
                    exhausted = true;
                    break;
                }
                if promotions.is_empty() {
                    scan.push(offset + i, bound);
                } else {
                    admitted.push((offset + i, bound));
                }
            }
            if exhausted {
                break;
            }
            offset = end;
        }
        if let Some(pending) = pending {
            pending.release_unused();
        }
        // Undo promotions wholly inside the admitted prefix before assigning
        // function slots. If a promoted endpoint displaced a file at the cutoff,
        // keep that distinct order in both the graph and its exact key.
        let restore_order = !promotions.is_empty()
            && !scan.graph.partial
            && promotions.iter().all(|&index| index < admitted.len());
        if restore_order {
            for index in promotions.into_iter().rev() {
                scan.inputs.files[..=index].rotate_left(1);
                admitted[..=index].rotate_left(1);
                if let Some(key) = &mut scan.exact {
                    key.files[..=index].rotate_left(1);
                }
            }
            scan.start_input = options
                .start_path
                .and_then(|path| scan.inputs.files.iter().position(|file| file.path == path));
        }
        for (slot, (input, bound)) in admitted.into_iter().enumerate() {
            check()?;
            scan.push(if restore_order { slot } else { input }, bound);
        }
        scan.graph.timings.parse_ms = started.elapsed().as_millis() as u64;
        // The same ordered prefix with identical versions and resolver produces
        // the same bounded graph. Only the exact key may reuse it. Recompute the
        // cutoff and report the gap on every request, including cache hits.
        scan.cache_links = scan.inputs.contexts.len() == 1
            && !scan.graph.partial
            && (scan.exact.is_some() || !options.exclude_tests && !exhausted);
        scan.no_call_data &= !exhausted;
        scan.graph.partial |= partial_syntax || exhausted;
        Ok(scan)
    }

    fn push(&mut self, index: usize, bound: BoundFile) {
        let input = &self.inputs.files[index];
        let cx = &mut self.inputs.contexts[input.root];
        let has_functions = !bound.parsed.functions.is_empty();
        if input.family == FileLang::TypeScript
            && cx.resolver.has_scoped_ts_paths()
            && (bound.ts_source.is_some() || !bound.bindings.files.is_empty())
        {
            cx.ts_modules.push(TsModule {
                input: index,
                source: has_functions.then_some(self.graph.sources.len()),
                bound: bound.clone(),
            });
        }
        if !has_functions {
            return;
        }
        let root = &cx.root;
        let BoundFile {
            revision,
            bindings,
            parsed,
            ..
        } = bound;
        let file = self.graph.sources.len();
        self.graph.sources.push(Source {
            input: index,
            deferred: parsed.deferred_calls.is_some(),
            path: input.path.clone(),
            root: root.clone(),
            display: if input.root == 0 {
                input.relative.clone()
            } else {
                input.path.display().to_string()
            },
            revision,
            relative: input.relative.clone(),
            bindings,
            forwarders: BTreeSet::new(),
            family: input.family,
        });
        for (position, definition) in parsed.functions.iter().enumerate() {
            if self.inputs.exclude_tests && definition.in_test {
                continue;
            }
            let Some(utf16_column0) = parsed.utf16_columns[position] else {
                self.graph.partial = true;
                continue;
            };
            self.positions.push(position);
            self.graph.functions.push(Function {
                file,
                has_calls: parsed.call_count(position) > 0,
                definition: declaration(definition),
                utf16_column0,
                incoming: Vec::new(),
                outgoing: Vec::new(),
                issues: BTreeSet::new(),
            });
        }
        self.syntax.push(Arc::clone(&parsed.functions));
    }

    fn link_forward(&mut self, query: Forward) -> Result<(), String> {
        let names = self
            .graph
            .index_names(&|| check_budget(self.deadline, self.cancelled))?;
        let mut pending = VecDeque::from([(query.start, 0)]);
        let mut visited = HashSet::from([query.start]);
        let mut examined = 0;
        while let Some((caller, depth)) = pending.pop_front() {
            check_budget(self.deadline, self.cancelled)?;
            let Some(function) = self.graph.functions.get_mut(caller) else {
                return Err("Trace start is outside the declaration index.".into());
            };
            if !function.has_calls {
                continue;
            }
            if depth == query.depth {
                function.issues.insert("max_depth reached");
                continue;
            }
            let file = function.file;
            self.inputs
                .load_calls(&mut self.graph.sources[file], &mut self.syntax[file], false)?;
            let calls = &self.syntax[file][self.positions[caller]].calls;
            self.graph.resolve_calls(caller, calls, &names);
            for index in 0..self.graph.functions[caller].outgoing.len() {
                let edge = self.graph.functions[caller].outgoing[index];
                self.graph.functions[edge.target]
                    .incoming
                    .push(super::Edge {
                        target: caller,
                        ..edge
                    });
                examined += 1;
                if examined > query.limit {
                    return check_budget(self.deadline, self.cancelled);
                }
                if visited.insert(edge.target) {
                    pending.push_back((edge.target, depth + 1));
                }
            }
        }
        check_budget(self.deadline, self.cancelled)
    }

    pub fn finish(self, forward: Option<Forward>) -> Result<Graph, String> {
        self.finish_with_start(forward, None)
    }

    /// Finish the trace using the resolved selector as the TypeScript project
    /// context when a caller did not provide an explicit source path.
    pub fn finish_with_start(
        mut self,
        forward: Option<Forward>,
        selected_start: Option<usize>,
    ) -> Result<Graph, String> {
        let started = Instant::now();
        let check = || check_budget(self.deadline, self.cancelled);
        let start_input = forward
            .as_ref()
            .and_then(|query| self.graph.functions.get(query.start))
            .map(|function| self.graph.sources[function.file].input)
            .or_else(|| {
                selected_start
                    .and_then(|index| self.graph.functions.get(index))
                    .map(|function| self.graph.sources[function.file].input)
            })
            .or(self.start_input)
            .map(|index| &self.inputs.files[index])
            .filter(|input| input.family == FileLang::TypeScript);
        // Exact snapshots do not include the selected TS project. A selected
        // entry can therefore not share an exact graph with another entry.
        if self.exact.is_some()
            && start_input.is_some()
            && self.inputs.contexts.iter().any(|context| {
                context
                    .ts_modules
                    .iter()
                    .any(|module| module.bound.ts_source.is_some())
            })
        {
            self.cache_links = false;
        }
        for (root, cx) in self.inputs.contexts.iter_mut().enumerate() {
            cx.bind_ts_projects(
                &self.inputs.files,
                &mut self.graph.sources,
                start_input
                    .filter(|input| input.root == root)
                    .map(|input| input.relative.as_str()),
                &check,
            )?;
        }
        for source in &mut self.graph.sources {
            check()?;
            let root = self.inputs.files[source.input].root;
            if !source.expand_bindings(&self.inputs.contexts[root]) {
                self.graph.partial = true;
                self.cache_links = false;
            }
        }
        self.graph.timings.resolve_ms += started.elapsed().as_millis() as u64;
        let start = Instant::now();
        if let Some(query) = forward {
            self.link_forward(query)?;
        } else {
            let cache = if self.cache_links {
                self.inputs.contexts[0].cache.as_ref()
            } else {
                None
            };
            let check = || check_budget(self.deadline, self.cancelled);
            let restored = cache
                .zip(self.exact.as_ref())
                .is_some_and(|(cache, key)| self.graph.restore_exact(cache, key));
            if !restored {
                let compact = self.exact.is_some();
                self.graph.link(
                    cache,
                    self.exact,
                    self.syntax,
                    self.positions,
                    |source, calls| self.inputs.load_calls(source, calls, compact),
                    check,
                )?;
            }
            check()?;
        }
        self.graph.timings.link_ms = start.elapsed().as_millis() as u64;
        Ok(self.graph)
    }
}
