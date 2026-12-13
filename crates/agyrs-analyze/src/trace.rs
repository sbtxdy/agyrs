use crate::dep_graph::call_cache::ParsedFile;
use crate::dep_graph::{cache::CachedRepoDepGraph, resolve::ImportResolver};
use crate::identity::{Bindings, Resolution};
use crate::workspace_io::read_current_text;
use agyrs_core::ignore_rules::build_repo_walk_builder;
use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::paths::{canonicalize_best_effort, find_git_root, rel_posix_under};
use agyrs_core::rev::content_rev;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{AstAnalyzer, CallDispatch, CallFunction};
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
    bindings: Bindings,
    family: FileLang,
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

#[derive(Debug, Copy, Clone)]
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
            let builder = build_repo_walk_builder(&root, 32, find_git_root(&root).is_some());
            for entry in builder.build() {
                check()?;
                let Ok(entry) = entry else {
                    graph.partial = true;
                    continue;
                };
                if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                    continue;
                }
                let Some(family) = family(entry.path()) else {
                    if matches!(
                        entry.file_name().to_str(),
                        Some(
                            "Cargo.toml"
                                | "tsconfig.json"
                                | "jsconfig.json"
                                | "go.mod"
                                | "pyproject.toml"
                                | "setup.py"
                                | "setup.cfg"
                        )
                    ) && let Some(relative) = rel_posix_under(&root, entry.path())
                    {
                        known.insert(relative);
                    }
                    continue;
                };
                if files.len() == MAX_FILES {
                    graph.partial = true;
                    break;
                }
                if let Some(relative) = rel_posix_under(&root, entry.path()) {
                    known.insert(relative);
                }
                files.push((entry.into_path(), index, family));
            }
            let repository = engine
                .map(|engine| engine.get_or_create_repo(&root))
                .filter(|repo| repo.root() == root);
            let cache = repository
                .as_ref()
                .map(|repo| repo.dep_graph_extension(CachedRepoDepGraph::new));
            let resolver = cache
                .as_ref()
                .zip(repository.as_ref())
                .and_then(|(cache, repo)| {
                    repo.sync_if_needed(false);
                    let state = repo.read_state();
                    cache
                        .cached_resolver_if_fresh(
                            state.catalog_generation,
                            state.manifest_generation,
                        )
                        .filter(|resolver| {
                            known.iter().all(|file| resolver.contains_known_file(file))
                        })
                })
                .unwrap_or_else(|| Arc::new(ImportResolver::build(&root, known)));
            contexts.push((cache, resolver));
            if files.len() == MAX_FILES && graph.partial {
                break;
            }
        }
        files.sort_by(|left, right| left.0.cmp(&right.0));
        let mut bytes = 0;
        let mut entries = 0;
        for (path, index, family) in files {
            check()?;
            let root = &roots[index];
            let path = canonicalize_best_effort(&path);
            let Some(relative) = rel_posix_under(root, &path) else {
                graph.partial = true;
                continue;
            };
            let Some((source, _)) = read_current_text(&path, MAX_FILE_BYTES, None) else {
                graph.partial = true;
                continue;
            };
            bytes += source.len();
            if bytes > MAX_BYTES {
                graph.partial = true;
                break;
            }
            let revision = content_rev(&source);
            let (cache, resolver) = &contexts[index];
            let parsed = if let Some(hit) = cache
                .as_ref()
                .and_then(|cache| cache.calls.lock().get(&relative, &revision))
            {
                hit
            } else {
                let Some((calls, imports)) = analyzer.extract_calls_and_imports(&path, &source)
                else {
                    graph.partial = true;
                    continue;
                };
                let file = Arc::new(ParsedFile {
                    graph: calls,
                    imports,
                });
                if let Some(cache) = cache {
                    cache
                        .calls
                        .lock()
                        .insert(&relative, &revision, Arc::clone(&file));
                }
                file
            };
            let lines: Vec<_> = source.lines().collect();
            let bindings = Bindings::collect(&relative, &lines, &parsed.imports, Some(resolver));
            let parsed = &parsed.graph;
            graph.partial |= parsed.partial;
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
                bindings,
                family,
            });
            let mut previous = (0, 0, 0);
            for definition in parsed.functions.iter().cloned() {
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
                graph.functions.push(Function {
                    file,
                    definition,
                    utf16_column0,
                    incoming: Vec::new(),
                    outgoing: Vec::new(),
                    issues: BTreeSet::new(),
                });
            }
        }
        graph.link(check)?;
        Ok(graph)
    }

    fn link(&mut self, check: impl Fn() -> Result<(), String>) -> Result<(), String> {
        let mut names: HashMap<_, Vec<usize>> = HashMap::new();
        for (index, function) in self.functions.iter().enumerate() {
            let key = (
                self.sources[function.file].family,
                function.definition.name.clone(),
            );
            names.entry(key).or_default().push(index);
        }
        for caller in 0..self.functions.len() {
            check()?;
            let function = &mut self.functions[caller];
            let source = &self.sources[function.file];
            let family = source.family;
            let calls = std::mem::take(&mut function.definition.calls);
            let mut seen = BTreeSet::new();
            for site in calls {
                let issue = match site.dispatch {
                    CallDispatch::Macro => Some("macro calls not expanded"),
                    CallDispatch::Dynamic => Some("dynamic dispatch not resolved statically"),
                    CallDispatch::Direct => None,
                };
                if let Some(issue) = issue {
                    self.functions[caller].issues.insert(issue);
                    self.reverse_issues.insert(issue);
                    continue;
                }
                if matches!(family, FileLang::Java | FileLang::Ruby) {
                    let issue = "implicit receiver may dispatch dynamically";
                    self.functions[caller].issues.insert(issue);
                    self.reverse_issues.insert(issue);
                }
                let name = source.bindings.original(&site.name);
                let candidates = names
                    .get(&(family, name.to_owned()))
                    .map_or(&[][..], Vec::as_slice);
                let qualifier = match site.qualifier.as_deref() {
                    Some("Self") => self.functions[caller].definition.owner.as_deref(),
                    other => other,
                };
                let mut best = Resolution::Unrelated;
                let mut target = None;
                let mut ambiguous = false;
                for &index in candidates.iter().take(256) {
                    let candidate = &self.functions[index];
                    let file = &self.sources[candidate.file];
                    let evidence = if let Some(scope) = &candidate.definition.local_scope {
                        if file.path == source.path
                            && qualifier.is_none()
                            && scope.contains(&(site.line, site.byte_column0))
                        {
                            Resolution::Local
                        } else {
                            Resolution::Unrelated
                        }
                    } else {
                        match candidate.definition.owner.as_deref() {
                            Some(owner) if qualifier == Some(owner) => Resolution::Bound,
                            Some(_) if qualifier.is_some() || family == FileLang::Rust => {
                                Resolution::Unrelated
                            }
                            Some(_) => Resolution::Unknown,
                            None if file.root != source.root => Resolution::Unknown,
                            None => source.bindings.resolve(
                                &source.relative,
                                &file.relative,
                                &site.name,
                                qualifier,
                            ),
                        }
                    };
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
                    self.reverse_issues.insert(issue);
                } else if let Some(target) = target {
                    if seen.insert(target) {
                        self.functions[caller].outgoing.push(Edge {
                            target,
                            line: site.line,
                        });
                        self.functions[target].incoming.push(Edge {
                            target: caller,
                            line: site.line,
                        });
                    }
                } else {
                    self.functions[caller]
                        .issues
                        .insert("unresolved or external calls");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDirGuard;
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::time::Duration;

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
