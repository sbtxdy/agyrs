use crate::workspace_io::read_current_text;
use agyrs_core::ignore_rules::build_repo_walk_builder;
use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::paths::{canonicalize_best_effort, find_git_root, rel_posix_under};
use agyrs_core::rev::content_rev;
use agyrs_core::{AstAnalyzer, CallDispatch, CallFunction};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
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
        'roots: for (index, root) in roots.iter().enumerate() {
            check()?;
            let root = canonicalize_best_effort(root);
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
                    continue;
                };
                if files.len() == MAX_FILES {
                    graph.partial = true;
                    break 'roots;
                }
                files.push((entry.into_path(), index, family));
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
            let Some(parsed) = analyzer.extract_call_graph(&path, &source) else {
                graph.partial = true;
                continue;
            };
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
                relative
            } else {
                path.display().to_string()
            };
            graph.sources.push(Source {
                path,
                root: root.to_path_buf(),
                display,
                revision: content_rev(&source),
                family,
            });
            let lines: Vec<_> = source.lines().collect();
            let mut previous = (0, 0, 0);
            for definition in parsed.functions {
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
            let family = self.sources[function.file].family;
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
                let candidates = names
                    .get(&(family, site.name))
                    .map_or(&[][..], Vec::as_slice);
                let qualifier = match site.qualifier.as_deref() {
                    Some("Self") => self.functions[caller].definition.owner.as_deref(),
                    other => other,
                };
                let mut matches = candidates.iter().take(256).copied().filter(|index| {
                    let target = &self.functions[*index];
                    qualifier.is_none_or(|owner| {
                        target.definition.owner.as_deref() == Some(owner)
                            || (target.definition.owner.is_none()
                                && self.sources[target.file]
                                    .path
                                    .file_stem()
                                    .is_some_and(|stem| stem == owner))
                    })
                });
                let target = matches.next();
                if candidates.len() > 256 || matches.next().is_some() {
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
