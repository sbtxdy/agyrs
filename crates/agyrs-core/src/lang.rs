//! Zero-Tree-sitter single source of truth for file language classification,
//! lockfile detection, dependency-resolution families, and `file_type` shorthand globs.

use std::path::Path;

pub fn named_js_test(stem: &str) -> Option<&str> {
    stem.strip_suffix(".test")
        .or_else(|| stem.strip_suffix(".spec"))
}

pub fn test_base(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.to_str()?;
    match path.extension()?.to_str()? {
        "rs" => stem
            .strip_suffix("_tests")
            .or_else(|| stem.strip_suffix("_test"))
            .or_else(|| {
                path.components()
                    .any(|c| c.as_os_str() == "tests")
                    .then_some(stem)
            }),
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" => {
            named_js_test(stem).or_else(|| {
                path.parent()?
                    .components()
                    .any(|c| c.as_os_str() == "tests" || c.as_os_str() == "__tests__")
                    .then_some(stem)
            })
        }
        "py" => stem
            .strip_prefix("test_")
            .or_else(|| stem.strip_suffix("_test")),
        "go" => stem.strip_suffix("_test"),
        _ => None,
    }
}

// Keep runner-specific test_base separate: affected_tests uses it to select commands.
pub fn is_test_path(path: &Path) -> bool {
    if test_base(path).is_some() {
        return true;
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    if ext == "rs" {
        return stem == "tests";
    }
    let has_test_suffix = |name: &str| {
        name.rsplit_once(['.', '_', '-'])
            .is_some_and(|(_, suffix)| {
                suffix.eq_ignore_ascii_case("test") || suffix.eq_ignore_ascii_case("tests")
            })
    };
    let named = match detect_file_lang(path) {
        // JS/TS file names are handled by test_base. A plain test/ directory
        // also contains helpers that should not select a test runner.
        Some(FileLang::JavaScript | FileLang::TypeScript | FileLang::Tsx) => false,
        Some(FileLang::PowerShell) if ext.eq_ignore_ascii_case("ps1") => has_test_suffix(stem),
        Some(FileLang::Cpp | FileLang::CSharp | FileLang::Java) => {
            has_test_suffix(stem)
                || stem.ends_with("Test")
                || stem.ends_with("Tests")
                || stem.ends_with("TestCase")
                || stem.starts_with("test_")
                || stem
                    .strip_prefix("Test")
                    .is_some_and(|s| s.starts_with(char::is_uppercase))
        }
        Some(FileLang::C) if ext.eq_ignore_ascii_case("h") => {
            has_test_suffix(stem) || stem.starts_with("test_")
        }
        _ => return false,
    };
    named
        || path.parent().is_some_and(|parent| {
            parent.iter().filter_map(|part| part.to_str()).any(|dir| {
                dir.eq_ignore_ascii_case("tests")
                    || dir.eq_ignore_ascii_case("test")
                    || (ext.eq_ignore_ascii_case("cs") && has_test_suffix(dir))
            })
        })
}

/// Recognized file languages across `agyrs-outline`, `agyrs-search`, and `agyrs-analyze`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileLang {
    // 19 Tree-sitter AST grammars
    TypeScript,
    Tsx,
    JavaScript,
    Rust,
    Python,
    Go,
    C,
    Cpp,
    Java,
    CSharp,
    Html,
    Css,
    Json,
    Toml,
    Yaml,
    Bash,
    PowerShell,
    Php,
    Ruby,
    // 16 Lightweight / non-TS formats
    Markdown,
    Vue,
    Svelte,
    Astro,
    Sql,
    GdScript,
    Kotlin,
    Swift,
    Dart,
    Diff,
    Csv,
    Tsv,
    Makefile,
    Dockerfile,
    Xml,
    Batch,
}

/// Static import resolver family used by `dep_graph`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DepLangFamily {
    JsTs,
    Rust,
    Python,
    Go,
    CCpp,
    PowerShell,
}

/// A PowerShell scope modifier is part of the spelling, not the command name.
pub fn powershell_command_name(raw: &str) -> &str {
    if let Some((prefix, name)) = raw.split_once(':')
        && ["global", "local", "script", "private"]
            .iter()
            .any(|scope| prefix.eq_ignore_ascii_case(scope))
    {
        return name;
    }
    raw
}

pub fn symbol_name_eq(lang: Option<FileLang>, a: &str, b: &str) -> bool {
    if lang != Some(FileLang::PowerShell) {
        return a == b;
    }
    let a = powershell_command_name(a);
    let b = powershell_command_name(b);
    a.eq_ignore_ascii_case(b)
        || (!a.is_ascii() || !b.is_ascii()) && a.to_lowercase() == b.to_lowercase()
}

/// A recognized source language can lack a parser in a reduced build.
/// File detection, text search and project discovery still recognize its paths.
pub fn missing_grammar(analyzer: &dyn crate::AstAnalyzer, path: &Path) -> Option<&'static str> {
    let name = detect_file_lang(path)?.optional_grammar()?;
    (!analyzer.is_supported_path(path)).then_some(name)
}

pub fn grammar_unavailable(name: &str) -> String {
    format!("Tree-sitter grammar '{name}' unavailable in this build (use the full build)")
}

impl FileLang {
    pub const fn optional_grammar(self) -> Option<&'static str> {
        match self {
            Self::CSharp => Some("c-sharp"),
            Self::Php => Some("php"),
            Self::Ruby => Some("ruby"),
            _ => None,
        }
    }

    /// Returns true for executable source code languages that can define or invoke symbols
    /// (excludes docs, markup, stylesheets, lockfiles, and structured data/build files).
    pub const fn is_executable_code(self) -> bool {
        matches!(
            self,
            Self::TypeScript
                | Self::Tsx
                | Self::JavaScript
                | Self::Vue
                | Self::Svelte
                | Self::Astro
                | Self::Rust
                | Self::Python
                | Self::Go
                | Self::C
                | Self::Cpp
                | Self::Java
                | Self::CSharp
                | Self::Php
                | Self::Ruby
                | Self::Kotlin
                | Self::Swift
                | Self::Dart
                | Self::GdScript
                | Self::Sql
                | Self::Batch
                | Self::Bash
                | Self::PowerShell
        )
    }

    /// Maps a file language to its static import resolver family, if supported by `dep_graph`.
    pub const fn dep_family(self) -> Option<DepLangFamily> {
        match self {
            Self::TypeScript | Self::Tsx | Self::JavaScript | Self::Vue | Self::Svelte => {
                Some(DepLangFamily::JsTs)
            }
            Self::Rust => Some(DepLangFamily::Rust),
            Self::Python => Some(DepLangFamily::Python),
            Self::Go => Some(DepLangFamily::Go),
            Self::C | Self::Cpp => Some(DepLangFamily::CCpp),
            Self::PowerShell => Some(DepLangFamily::PowerShell),
            _ => None,
        }
    }
}

pub(crate) const MAKEFILE_GLOBS: &[&str] =
    &["Makefile", "GNUmakefile", "Makefile.*", "*.mk", "*.mak"];

/// Match a basename, including named variants whose suffix might suggest another language.
pub fn is_makefile_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("Makefile")
        || name.eq_ignore_ascii_case("GNUmakefile")
        || name
            .split_once('.')
            .is_some_and(|(stem, _)| stem.eq_ignore_ascii_case("Makefile"))
        || name.rsplit_once('.').is_some_and(|(_, ext)| {
            ext.eq_ignore_ascii_case("mk") || ext.eq_ignore_ascii_case("mak")
        })
}

/// Detects the canonical `FileLang` from filename or extension without reading disk.
pub fn detect_file_lang(path: &Path) -> Option<FileLang> {
    if let Some(base) = path.file_name()?.to_str() {
        if base.eq_ignore_ascii_case("cargo.lock")
            || base.eq_ignore_ascii_case("pipfile")
            || base.eq_ignore_ascii_case("poetry.lock")
            || base.eq_ignore_ascii_case("uv.lock")
        {
            return Some(FileLang::Toml);
        }
        if base.eq_ignore_ascii_case(".bashrc")
            || base.eq_ignore_ascii_case(".zshrc")
            || base.eq_ignore_ascii_case(".profile")
            || base.eq_ignore_ascii_case(".bash_profile")
            || base.eq_ignore_ascii_case(".zprofile")
        {
            return Some(FileLang::Bash);
        }
        if is_makefile_name(base) {
            return Some(FileLang::Makefile);
        }
        if base.eq_ignore_ascii_case("dockerfile")
            || (base.len() > 11 && base.as_bytes()[..11].eq_ignore_ascii_case(b"dockerfile."))
        {
            return Some(FileLang::Dockerfile);
        }
        if base.eq_ignore_ascii_case("gemfile") || base.eq_ignore_ascii_case("rakefile") {
            return Some(FileLang::Ruby);
        }
    }

    let ext_raw = path.extension()?.to_str()?;
    let ext_bytes = ext_raw.as_bytes();
    if ext_bytes.is_empty() || ext_bytes.len() > 16 || !ext_raw.is_ascii() {
        return None;
    }
    let mut buf = [0u8; 16];
    for (dst, &b) in buf.iter_mut().zip(ext_bytes.iter()) {
        *dst = b.to_ascii_lowercase();
    }
    let ext = std::str::from_utf8(&buf[..ext_bytes.len()]).ok()?;

    match ext {
        "ts" | "mts" | "cts" => Some(FileLang::TypeScript),
        "tsx" => Some(FileLang::Tsx),
        "js" | "jsx" | "mjs" | "cjs" => Some(FileLang::JavaScript),
        "rs" => Some(FileLang::Rust),
        "py" | "pyi" => Some(FileLang::Python),
        "go" => Some(FileLang::Go),
        "c" | "h" => Some(FileLang::C),
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Some(FileLang::Cpp),
        "java" => Some(FileLang::Java),
        "cs" => Some(FileLang::CSharp),
        "html" | "htm" => Some(FileLang::Html),
        "css" | "scss" | "less" | "pcss" => Some(FileLang::Css),
        "json" | "jsonc" => Some(FileLang::Json),
        "toml" => Some(FileLang::Toml),
        "yaml" | "yml" => Some(FileLang::Yaml),
        "sh" | "bash" | "zsh" => Some(FileLang::Bash),
        "ps1" | "psm1" | "psd1" => Some(FileLang::PowerShell),
        "xml" | "csproj" => Some(FileLang::Xml),
        "bat" | "cmd" => Some(FileLang::Batch),
        "php" => Some(FileLang::Php),
        "rb" | "rake" => Some(FileLang::Ruby),
        "md" | "mdx" | "markdown" => Some(FileLang::Markdown),
        "vue" => Some(FileLang::Vue),
        "svelte" => Some(FileLang::Svelte),
        "astro" => Some(FileLang::Astro),
        "sql" => Some(FileLang::Sql),
        "gd" => Some(FileLang::GdScript),
        "kt" | "kts" => Some(FileLang::Kotlin),
        "swift" => Some(FileLang::Swift),
        "dart" => Some(FileLang::Dart),
        "diff" | "patch" => Some(FileLang::Diff),
        "csv" => Some(FileLang::Csv),
        "tsv" => Some(FileLang::Tsv),
        "mk" | "mak" => Some(FileLang::Makefile),
        "dockerfile" => Some(FileLang::Dockerfile),
        _ => None,
    }
}

/// Canonical filenames for generated package-manager lockfiles excluded from code analysis.
pub const LOCKFILE_NAMES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lock",
    "bun.lockb",
    "poetry.lock",
    "uv.lock",
    "Pipfile.lock",
    "composer.lock",
    "Gemfile.lock",
    "flake.lock",
    "go.sum",
    "pubspec.lock",
    "Podfile.lock",
    "mix.lock",
    "paket.lock",
    "packages.lock.json",
];

/// Returns true for generated package-manager lockfiles that should be excluded from code analysis.
pub fn is_lockfile_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| LOCKFILE_NAMES.iter().any(|l| name.eq_ignore_ascii_case(l)))
}

fn has_asset_suffix(path: &Path, suffix: &str) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            name.len() > suffix.len()
                && name.is_char_boundary(name.len() - suffix.len())
                && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
                && !is_makefile_name(name)
        })
}

/// Returns true for common minified JS/CSS bundle artifacts skipped by default in text/regex searches.
pub fn is_minified_asset_path(path: &Path) -> bool {
    const MINIFIED_SUFFIXES: [&str; 4] = [".min.js", ".min.css", ".min.mjs", ".min.cjs"];
    MINIFIED_SUFFIXES
        .iter()
        .any(|suffix| has_asset_suffix(path, suffix))
}

/// Returns true for source-map artifacts (`*.map`) skipped by default in text/regex searches.
pub fn is_sourcemap_path(path: &Path) -> bool {
    has_asset_suffix(path, ".map")
}

/// Returns `true` only when a Rust attribute snippet strictly gates an item to test builds
/// (`#[cfg(test)]` or `#[cfg(all(..., test, ...))]`), excluding `not(test)` and `any(test, ...)`.
pub fn is_rust_cfg_test_attr(raw: &str) -> bool {
    let compact: String = raw.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let mut rest = compact.as_str();
    while let Some(pos) = rest.find("#[cfg(") {
        let after = &rest[pos + "#[cfg(".len()..];
        let mut depth = 1usize;
        let mut inner_end = None;
        for (idx, ch) in after.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        inner_end = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = inner_end else {
            break;
        };
        let inner = &after[..end];
        if inner == "test" {
            return true;
        }
        if let Some(all_args) = inner.strip_prefix("all(").and_then(|s| s.strip_suffix(')')) {
            let mut arg_depth = 0usize;
            let mut arg_start = 0usize;
            for (idx, ch) in all_args.char_indices() {
                match ch {
                    '(' => arg_depth += 1,
                    ')' => arg_depth = arg_depth.saturating_sub(1),
                    ',' if arg_depth == 0 => {
                        if &all_args[arg_start..idx] == "test" {
                            return true;
                        }
                        arg_start = idx + 1;
                    }
                    _ => {}
                }
            }
            if &all_args[arg_start..] == "test" {
                return true;
            }
        }
        rest = &after[end + 1..];
    }
    false
}

/// Returns true only for executable source code files that can define or invoke code symbols.
pub fn is_code_file_for_callers(path: &Path) -> bool {
    !is_lockfile_path(path) && detect_file_lang(path).is_some_and(FileLang::is_executable_code)
}

/// Expands a `file_type` shorthand (e.g. `"ts"`, `"rs"`, `"py"`) into filename glob patterns.
pub fn resolve_file_type_globs(file_type: Option<&str>) -> Result<Option<Vec<String>>, String> {
    let Some(raw) = file_type else {
        return Ok(None);
    };
    let trimmed = raw.trim().to_ascii_lowercase();
    let key = trimmed.strip_prefix('.').unwrap_or(&trimmed);
    if key.is_empty() {
        return Ok(None);
    }
    let mapped: Option<&[&str]> = match key {
        "ts" | "typescript" => Some(&["*.ts", "*.tsx", "*.mts", "*.cts"]),
        "tsx" => Some(&["*.tsx"]),
        "js" | "javascript" => Some(&["*.js", "*.jsx", "*.mjs", "*.cjs"]),
        "jsx" => Some(&["*.jsx"]),
        "py" | "python" => Some(&["*.py", "*.pyi"]),
        "go" => Some(&["*.go"]),
        "gd" | "gdscript" => Some(&["*.gd"]),
        "rust" | "rs" => Some(&["*.rs"]),
        "java" => Some(&["*.java"]),
        "kt" | "kotlin" => Some(&["*.kt", "*.kts"]),
        "c" => Some(&["*.c", "*.h"]),
        "cpp" | "cxx" | "cc" => Some(&["*.cc", "*.cpp", "*.cxx", "*.hpp", "*.hh", "*.hxx", "*.h"]),
        "cs" | "csharp" => Some(&["*.cs"]),
        "swift" => Some(&["*.swift"]),
        "dart" => Some(&["*.dart"]),
        "rb" | "ruby" => Some(&["*.rb", "*.rake"]),
        "php" => Some(&["*.php"]),
        "css" => Some(&["*.css", "*.scss", "*.sass", "*.less", "*.pcss"]),
        "html" | "htm" => Some(&["*.html", "*.htm"]),
        "vue" => Some(&["*.vue"]),
        "svelte" => Some(&["*.svelte"]),
        "astro" => Some(&["*.astro"]),
        "md" | "markdown" => Some(&["*.md", "*.mdx", "*.markdown"]),
        "json" => Some(&["*.json", "*.jsonc"]),
        "yaml" | "yml" => Some(&["*.yml", "*.yaml"]),
        "toml" => Some(&["*.toml"]),
        "xml" => Some(&["*.xml", "*.csproj"]),
        "batch" => Some(&["*.bat", "*.cmd"]),
        "sql" => Some(&["*.sql"]),
        "sh" | "shell" | "bash" => Some(&["*.sh", "*.bash", "*.zsh"]),
        "powershell" | "pwsh" => Some(&["*.ps1", "*.psm1", "*.psd1"]),
        "make" | "makefile" => Some(MAKEFILE_GLOBS),
        _ => None,
    };
    if let Some(exts) = mapped {
        return Ok(Some(exts.iter().map(|s| (*s).to_string()).collect()));
    }
    if key.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Ok(Some(vec![format!("*.{key}")]));
    }
    Err(format!("Unsupported file_type '{raw}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_tests_module_stem_is_not_a_named_test_file() {
        let rust_tests_module = Path::new("crates/a/src/tests.rs");
        assert_eq!(test_base(rust_tests_module), None);
        assert!(is_test_path(rust_tests_module));
        assert_eq!(
            test_base(Path::new("crates/a/tests/tests.rs")),
            Some("tests")
        );
        assert_eq!(
            test_base(Path::new("crates/a/src/parser_tests.rs")),
            Some("parser")
        );
    }

    #[test]
    fn js_test_directory_is_classified_without_selecting_a_runner() {
        for file in [
            "test/res.js",
            "pkg/test/unit/foo.ts",
            "test/helpers/view.tsx",
        ] {
            assert!(is_test_path(Path::new(file)), "{file}");
            assert_eq!(test_base(Path::new(file)), None);
        }
        for file in ["lib/test.js", "contest/app.js", "test-utils/index.ts"] {
            assert!(!is_test_path(Path::new(file)), "{file}");
        }
    }

    #[test]
    fn windows_test_conventions_are_language_specific() {
        for file in [
            "Api/WidgetTests.cs",
            "Api.Tests/Widget.cs",
            "Lib/WidgetTest.CS",
            "build.Tests.ps1",
            "tests/Support.ps1",
            "run.tEsTs.PS1",
            "test_parser.cc",
            "parser_test.cpp",
            "parser_tests.hxx",
            "Tests/fixture.hpp",
            "src/test/java/com/example/Fixture.java",
            "ParserTest.java",
            "TestParser.java",
            "ParserTestCase.java",
        ] {
            assert!(is_test_path(Path::new(file)), "{file}");
            assert_eq!(test_base(Path::new(file)), None, "{file}");
        }
        for file in [
            "Contest.cs",
            "Api.Testing/Program.cs",
            "Test-Path.ps1",
            "demo.Tests.psd1",
            "latest.cpp",
            "Testament.java",
            "src/main/java/Contest.java",
            "parser_test.xml",
        ] {
            assert!(!is_test_path(Path::new(file)), "{file}");
        }
    }

    #[test]
    fn makefile_aliases_and_named_variants_take_priority_over_extensions() {
        for name in [
            "Makefile",
            "lib/GNUmakefile",
            "MaKeFiLe.debug",
            "lib/Makefile.local.RS",
            "Makefile.构建",
            "sub/tool.MK",
            "win/Rules.Mak",
        ] {
            assert_eq!(
                detect_file_lang(Path::new(name)),
                Some(FileLang::Makefile),
                "{name}"
            );
        }
        for name in ["NotMakefile.rs", "src/Makefiles.rs", "Makefile/example.rs"] {
            assert_eq!(
                detect_file_lang(Path::new(name)),
                Some(FileLang::Rust),
                "{name}"
            );
        }
        for alias in ["make", "MAKEFILE", " .Make "] {
            assert_eq!(
                resolve_file_type_globs(Some(alias)).unwrap().unwrap(),
                ["Makefile", "GNUmakefile", "Makefile.*", "*.mk", "*.mak"]
            );
        }
        assert!(!is_sourcemap_path(Path::new("Makefile.map")));
        assert!(!is_minified_asset_path(Path::new("src/Makefile.min.js")));
    }

    #[test]
    fn windows_outline_extensions_and_file_types() {
        for (group, lang, extensions) in [
            (
                "powershell",
                FileLang::PowerShell,
                &["ps1", "psm1", "psd1"][..],
            ),
            ("xml", FileLang::Xml, &["xml", "csproj"][..]),
            ("batch", FileLang::Batch, &["bat", "cmd"][..]),
        ] {
            let globs = resolve_file_type_globs(Some(group)).unwrap().unwrap();
            for extension in extensions {
                let filename = format!("demo.{}", extension.to_ascii_uppercase());
                assert_eq!(detect_file_lang(Path::new(&filename)), Some(lang));
                assert!(globs.contains(&format!("*.{extension}")));
            }
        }
        assert!(!is_code_file_for_callers(Path::new("Lib.csproj")));
        assert!(is_code_file_for_callers(Path::new("build.cmd")));
    }

    #[test]
    fn detects_languages_lockfiles_and_dep_families() {
        assert_eq!(
            detect_file_lang(Path::new("src/main.rs")),
            Some(FileLang::Rust)
        );
        assert_eq!(
            detect_file_lang(Path::new("Dockerfile.prod")),
            Some(FileLang::Dockerfile)
        );
        assert_eq!(
            detect_file_lang(Path::new("Cargo.lock")),
            Some(FileLang::Toml)
        );
        assert!(is_lockfile_path(Path::new("Cargo.lock")));
        assert!(is_minified_asset_path(Path::new("dist/app.min.js")));
        assert!(is_minified_asset_path(Path::new("STYLE.MIN.CSS")));
        assert!(is_minified_asset_path(Path::new("bundle.min.mjs")));
        assert!(is_minified_asset_path(Path::new("lib.min.cjs")));
        assert!(!is_minified_asset_path(Path::new(".min.js")));
        assert!(!is_minified_asset_path(Path::new("src/admin.js")));
        assert!(is_sourcemap_path(Path::new("app.js.map")));
        assert!(is_sourcemap_path(Path::new("APP.MIN.JS.MAP")));
        assert!(!is_sourcemap_path(Path::new(".map")));
        assert!(!is_code_file_for_callers(Path::new("Cargo.lock")));
        assert!(!is_code_file_for_callers(Path::new("README.md")));
        assert!(is_code_file_for_callers(Path::new("src/app.tsx")));
        assert!(is_code_file_for_callers(Path::new("Gemfile")));
        assert_eq!(FileLang::Vue.dep_family(), Some(DepLangFamily::JsTs));
        assert_eq!(
            resolve_file_type_globs(Some("rs")).expect("rs globs"),
            Some(vec!["*.rs".to_string()])
        );
        assert_eq!(
            resolve_file_type_globs(Some("css")).expect("css globs"),
            Some(vec![
                "*.css".to_string(),
                "*.scss".to_string(),
                "*.sass".to_string(),
                "*.less".to_string(),
                "*.pcss".to_string(),
            ])
        );
        for key in ["rb", "ruby"] {
            assert_eq!(
                resolve_file_type_globs(Some(key)).expect("ruby globs"),
                Some(vec!["*.rb".to_string(), "*.rake".to_string()])
            );
        }
        assert!(resolve_file_type_globs(Some("bad/type")).is_err());
        assert!(is_rust_cfg_test_attr("#[cfg(test)]"));
        assert!(is_rust_cfg_test_attr(
            "  #[ cfg( all( unix , test ) ) ] pub fn x() {}"
        ));
        assert!(!is_rust_cfg_test_attr("#[cfg(not(test))]"));
        assert!(!is_rust_cfg_test_attr("#[cfg(any(test, doctest))]"));
        assert!(!is_rust_cfg_test_attr("#[cfg(all(not(test), unix))]"));
    }
}
