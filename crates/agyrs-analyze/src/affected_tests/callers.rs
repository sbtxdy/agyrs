//! Bounded reverse search over the same resolved edges as static trace.
use crate::symbol_query::identifier_words;
use crate::trace::{Graph, Scan, ScanOptions, family};
use crate::workspace_io::is_posix_path_in_dir;
use agyrs_core::continuation::Coverage;
use agyrs_core::lang::{FileLang, is_test_path};
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::rev::content_rev;
use agyrs_core::workspace::{FileAstCache, WorkspaceEngine, read_stamped_text_auto_gb};
use agyrs_core::{AstAnalyzer, AstBundleRequest, OutlineSymbol};
use regex::Regex;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Instant;

pub(crate) const TITLE: &str = "Test candidates (static call paths, up to 8 hops)";
const MAX_DEPTH: usize = 8;
const MAX_TESTS: usize = 5;

pub(crate) enum Target<'a> {
    Symbol {
        path: &'a str,
        name: &'a str,
        line: usize,
        pending: Option<&'a crate::trace::PendingCalls>,
    },
    Paths(&'a [String]),
}

pub(crate) fn candidates(
    root: &Path,
    target: Target<'_>,
    analyzer: &dyn AstAnalyzer,
    engine: Option<&WorkspaceEngine>,
    deadline: Instant,
    cancelled: impl Fn() -> bool,
    coverage: &mut Coverage,
) -> Vec<String> {
    let (path, pending) = match target {
        Target::Symbol { path, pending, .. } => (Some(path), pending),
        Target::Paths([path]) => (Some(path.as_str()), None),
        Target::Paths(_) => (None, None),
    };
    let start = path.map(|rel| root.join(rel));
    let start_path = start.as_deref().filter(|path| family(path).is_some());
    if start_path.is_none() && start.as_ref().is_some_and(|path| !path.is_dir()) {
        return Vec::new();
    }
    let options = ScanOptions {
        start_path,
        ..Default::default()
    };
    let scan = Scan::prepare_with_pending(
        &[root.to_owned()],
        analyzer,
        engine,
        options,
        deadline,
        &cancelled,
        pending,
    );
    if scan.as_ref().is_ok_and(|scan| scan.no_call_data) {
        return Vec::new();
    }
    let cache = engine
        .filter(|_| matches!(target, Target::Symbol { .. }) && analyzer.snapshot_abi().is_some())
        .map(WorkspaceEngine::ast_cache);
    match scan.and_then(|scan| scan.finish(None)) {
        Ok(graph) => search(&graph, target, analyzer, cache, coverage, || {
            cancelled() || Instant::now() >= deadline
        }),
        Err(error) => {
            coverage.scan_gap("call_graph_incomplete");
            vec![error]
        }
    }
}

// File names and cfg(test) identify test code, including its helpers. Check
// the declaration before naming an entry point, but still walk all callers.
fn test_entries(
    source: &crate::trace::Source,
    analyzer: &dyn AstAnalyzer,
    cache: Option<&FileAstCache>,
) -> Option<HashSet<(usize, String)>> {
    if canonicalize_best_effort(&source.path) != source.path {
        return None;
    }
    let read = cache.map(|cache| (cache, cache.read_token()));
    let (text, fp, stamp) = read_stamped_text_auto_gb(&source.path, crate::trace::MAX_FILE_BYTES)?;
    if content_rev(&text) != source.revision {
        return None;
    }
    let mut tests = HashSet::new();
    let js = source.family == FileLang::TypeScript;
    let want = AstBundleRequest {
        symbols: true,
        noise_spans: js,
        imports: false,
    };
    // Trace works on the live text. Only share the workspace's normalized
    // symbols when those bytes agree, including for JS handler positions.
    let (symbols, noise): (Arc<[_]>, Arc<[_]>) = if let Some((cache, token)) = read
        && !text.contains("\r\n")
        && !text.starts_with('\u{feff}')
    {
        let bundle = cache.get_or_compute_bundle_for_read(
            &source.path,
            fp,
            &text,
            analyzer,
            want,
            (token, stamp),
        );
        (bundle.symbols?, bundle.noise_spans.unwrap_or_default())
    } else {
        let bundle = analyzer.analyze_bundle(&source.path, &text, want);
        (bundle.symbols.into(), bundle.noise_spans.into())
    };
    let handlers = js.then(|| registered_handlers(&text, &noise));
    let lines: Vec<_> = text.lines().collect();
    let mut pending: Vec<_> = symbols.iter().collect();
    while let Some(symbol) = pending.pop() {
        let line = symbol
            .name_position
            .map_or_else(|| symbol.decl_line_or_start(), |(line, _)| line as usize);
        if handlers
            .as_ref()
            .is_some_and(|names| names.contains(&symbol.name))
            || is_test_entry(source.family, symbol, &lines, line)
        {
            tests.insert((line, symbol.name.clone()));
        }
        pending.extend(&symbol.children);
    }
    Some(tests)
}

// Named test callbacks are separate declarations. Mask strings (including
// test titles) and comments so examples in either cannot register a helper.
fn registered_handlers(text: &str, noise: &[agyrs_core::NoiseSpan]) -> HashSet<String> {
    static REGISTER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^\s*(?:it|test)(?:\.(?:only|skip|concurrent))?\s*\(\s*,\s*([\w$]+)\s*[,)]")
            .expect("valid test registration pattern")
    });
    let mut code = text.as_bytes().to_vec();
    let mut lines: Vec<_> = code.split_mut(|&b| b == b'\n').collect();
    for span in noise {
        if let Some(bytes) = lines
            .get_mut(span.line - 1)
            .and_then(|line| line.get_mut(span.start_byte..span.end_byte))
        {
            bytes.fill(b' ');
        }
    }
    REGISTER
        .captures_iter(&String::from_utf8_lossy(&code))
        .map(|captures| captures[1].to_owned())
        .collect()
}

fn is_test_entry(lang: FileLang, symbol: &OutlineSymbol, lines: &[&str], line: usize) -> bool {
    let name = symbol.name.as_str();
    let kind = symbol.kind.as_str();
    match lang {
        FileLang::Rust => kind == "fn" && symbol.detail.as_deref().is_some_and(has_test_attribute),
        FileLang::Python => {
            matches!(kind, "function" | "method")
                && name.starts_with("test")
                && !symbol
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.contains("@pytest.fixture"))
        }
        FileLang::Go => {
            kind == "function"
                && name != "TestMain"
                && ["Test", "Fuzz", "Example", "Benchmark"]
                    .iter()
                    .any(|prefix| {
                        name.strip_prefix(prefix)
                            .is_some_and(|rest| !rest.starts_with(char::is_lowercase))
                    })
        }
        FileLang::Java | FileLang::CSharp if kind == "method" => {
            let header = lines
                .get(symbol.start_line.saturating_sub(1)..line)
                .unwrap_or_default();
            let marker = if lang == FileLang::Java { '@' } else { '[' };
            header.iter().any(|line| {
                line.trim_start()
                    .strip_prefix(marker)
                    .is_some_and(is_test_annotation)
            })
        }
        FileLang::Cpp => matches!(kind, "function" | "method") && name.starts_with("test_"),
        _ => false,
    }
}

fn is_test_annotation(attr: &str) -> bool {
    let path = attr
        .trim_start()
        .split(['(', ']', ' ', ','])
        .next()
        .unwrap_or_default();
    matches!(
        path.rsplit('.').next(),
        Some(
            "Test"
                | "ParameterizedTest"
                | "RepeatedTest"
                | "TestFactory"
                | "TestTemplate"
                | "TestCase"
                | "TestCaseSource"
                | "Fact"
                | "Theory"
                | "TestMethod"
                | "DataTestMethod"
        )
    )
}

fn has_test_attribute(detail: &str) -> bool {
    detail.split("#[").skip(1).any(|attr| {
        let path = attr.split(['(', ']']).next().unwrap_or_default();
        matches!(
            path.rsplit("::").next().map(str::trim),
            Some("test" | "rstest" | "test_case")
        )
    })
}

fn search(
    graph: &Graph,
    target: Target<'_>,
    analyzer: &dyn AstAnalyzer,
    cache: Option<&FileAstCache>,
    coverage: &mut Coverage,
    expired: impl Fn() -> bool,
) -> Vec<String> {
    // A single multi-source BFS keeps the shortest distance even for recursive
    // helpers and tests reaching several changed functions.
    let mut seen = vec![false; graph.functions.len()];
    let mut queue = VecDeque::new();
    let mut words = HashSet::new();
    let mut tests = Vec::new();
    let mut entries_by_file = HashMap::new();
    let mut partial = graph.partial || !graph.reverse_issues.is_empty();
    let test_files: Vec<_> = graph
        .sources
        .iter()
        .map(|source| source.family != FileLang::Rust && is_test_path(Path::new(&source.display)))
        .collect();
    for (index, function) in graph.functions.iter().enumerate() {
        let def = &function.definition;
        let rel = graph.sources[function.file].display.as_str();
        let selected = match target {
            Target::Symbol {
                path, name, line, ..
            } => rel == path && def.line == line && def.name == name,
            Target::Paths(paths) => paths.iter().any(|path| is_posix_path_in_dir(rel, path)),
        };
        if selected && !def.in_test && !test_files[function.file] {
            seen[index] = true;
            queue.push_back((index, 0));
            words.extend(identifier_words(&def.name).map(str::to_ascii_lowercase));
        }
    }
    // A cutoff or incomplete parse can hide every requested declaration.
    if queue.is_empty() && !graph.partial {
        return Vec::new();
    }
    while let Some((index, depth)) = queue.pop_front() {
        if expired() {
            partial = true;
            break;
        }
        let function = &graph.functions[index];
        let def = &function.definition;
        let source = &graph.sources[function.file];
        let candidate = if def.in_test || test_files[function.file] {
            let entries = entries_by_file
                .entry(function.file)
                .or_insert_with(|| test_entries(source, analyzer, cache));
            partial |= entries.is_none();
            entries
                .as_ref()
                .is_some_and(|items| items.contains(&(def.line, def.name.clone())))
        } else {
            false
        };
        // task_context already reports direct test callers with their call sites.
        if candidate && (depth > 1 || matches!(target, Target::Paths(_))) {
            let overlap = identifier_words(&def.name)
                .filter(|word| words.contains(&word.to_ascii_lowercase()))
                .count();
            let path = &source.display;
            tests.push((Reverse(overlap), depth, path, def.line, &def.name));
        }
        if depth < MAX_DEPTH {
            for edge in &function.incoming {
                if !seen[edge.target] {
                    seen[edge.target] = true;
                    queue.push_back((edge.target, depth + 1));
                }
            }
        }
    }
    tests.sort_unstable();
    let mut rows: Vec<_> = tests
        .iter()
        .take(MAX_TESTS)
        .map(|(_, depth, path, line, name)| {
            let unit = if *depth == 1 { "hop" } else { "hops" };
            format!("{path}:{line}  {name} ({depth} {unit})")
        })
        .collect();
    if tests.len() > MAX_TESTS {
        coverage.omit("test_candidate_limit");
        rows.push(format!("+{} other candidates", tests.len() - MAX_TESTS));
    }
    if partial {
        coverage.scan_gap("call_graph_incomplete");
        let mut note = String::from("Call graph incomplete");
        if !graph.reverse_issues.is_empty() {
            let reasons = graph.reverse_issues.iter().copied().collect::<Vec<_>>();
            note.push_str(&format!(" ({})", reasons.join(", ")));
        }
        rows.push(note);
    }
    rows
}
