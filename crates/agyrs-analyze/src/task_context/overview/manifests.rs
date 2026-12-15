//! Declaration-only metadata. Resolve names and references against walked
//! manifests, without executing build tooling or opening referenced paths.

use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::paths::{join_posix, normalize_rel_posix, parent_posix};
use agyrs_core::toml::{extract_toml_string_array, parse_toml_string, strip_toml_comment};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Kind {
    Cargo,
    Node,
    Python,
    Go,
    Dotnet,
    Cmake,
}

impl Kind {
    pub(super) fn manifest(path: &str) -> Option<Self> {
        match path.rsplit('/').next()? {
            "Cargo.toml" => Some(Self::Cargo),
            "package.json" => Some(Self::Node),
            "pyproject.toml" => Some(Self::Python),
            "go.mod" => Some(Self::Go),
            "CMakeLists.txt" => Some(Self::Cmake),
            file if file.to_ascii_lowercase().ends_with(".csproj") => Some(Self::Dotnet),
            _ => None,
        }
    }

    pub(super) fn source(path: &str) -> Option<Self> {
        match detect_file_lang(Path::new(path))? {
            FileLang::Rust => Some(Self::Cargo),
            FileLang::JavaScript
            | FileLang::TypeScript
            | FileLang::Tsx
            | FileLang::Vue
            | FileLang::Svelte
            | FileLang::Astro => Some(Self::Node),
            FileLang::Python => Some(Self::Python),
            FileLang::Go => Some(Self::Go),
            FileLang::CSharp => Some(Self::Dotnet),
            FileLang::Cpp | FileLang::C => Some(Self::Cmake),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Membership {
    Included,
    Removed,
    Default,
    Unknown,
}

// Match only paths supplied by the bounded workspace walk. GlobSet returns the
// matching item indices, so Remove and a later re-Include keep document order.
struct CompileItems {
    patterns: GlobSet,
    rules: Vec<Membership>,
    fallback: Membership,
    links_outside_dir: bool,
}

impl CompileItems {
    fn parse(project: &str, xml: &str) -> Option<Self> {
        static ITEM: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?i)<Compile\b[^<>]*?\s(Include|Remove)\s*=\s*["']([^"'<>]+)["']"#)
                .expect("static Compile item")
        });
        static CONDITIONAL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"(?i)<(?:ItemGroup|Compile|EnableDefault(?:Compile)?Items)\b[^<>]*\sCondition\s*=",
                r"|<Compile\b[^<>]*\sExclude\s*=|<Choose\b",
            ))
            .expect("conditional Compile items")
        });
        static DEFAULTS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"(?i)<EnableDefault(?:Compile)?Items\s*>\s*([^<>]+)<",
                r#"|<PropertyGroup\b[^<>]*\sCondition\s*=\s*(?:"[^"]*"|'[^']*')[^<>]*>"#,
                r"|</PropertyGroup\s*>",
            ))
            .expect("default Compile items")
        });
        if CONDITIONAL.is_match(xml) {
            return None;
        }
        let mut disabled = false;
        // A conditional group matters only if it sets a default item switch.
        let mut conditional_group = false;
        for entry in DEFAULTS.captures_iter(xml) {
            let Some(value) = entry.get(1) else {
                let tag = &entry[0];
                conditional_group = !tag.starts_with("</") && !tag.ends_with("/>");
                continue;
            };
            if conditional_group {
                return None;
            }
            match value.as_str().trim().to_ascii_lowercase().as_str() {
                "true" => {}
                "false" => disabled = true,
                _ => return None,
            }
        }
        let mut patterns = GlobSetBuilder::new();
        let mut rules = Vec::new();
        let mut links_outside_dir = false;
        let mut remaining = 32 * 1024usize;
        for item in ITEM.captures_iter(xml) {
            let rule = if item[1].eq_ignore_ascii_case("Include") {
                Membership::Included
            } else {
                Membership::Removed
            };
            for raw in item[2].split(';').map(str::trim).filter(|s| !s.is_empty()) {
                if rules.len() >= 512 || raw.contains(['$', '@', '%', '&', '[', ']', '{', '}']) {
                    return None;
                }
                if raw.starts_with(['/', '\\']) || raw.contains(':') {
                    continue;
                }
                let Some(path) = normalize_rel_posix(&join_posix(parent_posix(project), raw))
                else {
                    continue;
                };
                remaining = remaining.checked_sub(path.len())?;
                if rule == Membership::Included && raw.split(['/', '\\']).any(|part| part == "..") {
                    links_outside_dir = true;
                }
                let glob = GlobBuilder::new(&path)
                    .literal_separator(true)
                    .case_insensitive(cfg!(windows))
                    .build()
                    .ok()?;
                patterns.add(glob);
                rules.push(rule);
            }
        }
        // Legacy projects commonly list their entire source set. SDK projects
        // also have implicit sources unless they explicitly opt out.
        let legacy_list = rules.contains(&Membership::Included) && !xml.contains("Sdk");
        Some(Self {
            patterns: patterns.build().ok()?,
            rules,
            fallback: if disabled || legacy_list {
                Membership::Removed
            } else {
                Membership::Default
            },
            links_outside_dir,
        })
    }
}

pub(super) struct Manifest<'a> {
    pub path: &'a str,
    pub kind: Kind,
    pub name: Option<String>,
    pub description: Option<String>,
    pub dependencies: BTreeSet<String>,
    pub targets: BTreeSet<String>,
    compile: Option<CompileItems>,
}

impl<'a> Manifest<'a> {
    pub(super) fn parse(path: &'a str, text: &str, kind: Kind) -> Option<Self> {
        let text = text.trim_start_matches('\u{feff}');
        let mut info = Self {
            path,
            kind,
            name: None,
            description: None,
            dependencies: BTreeSet::new(),
            targets: BTreeSet::new(),
            compile: None,
        };
        match kind {
            Kind::Node => {
                let package: Value = serde_json::from_str(text).ok()?;
                info.name = package["name"].as_str().map(str::to_owned);
                info.description = package["description"].as_str().map(str::to_owned);
                if let Some(deps) = package["dependencies"].as_object() {
                    info.dependencies.extend(deps.keys().cloned());
                }
            }
            Kind::Cargo | Kind::Python => info.toml(text),
            Kind::Go => info.go(text),
            Kind::Dotnet => info.dotnet(text),
            Kind::Cmake => info.cmake(text),
        }
        if matches!(kind, Kind::Cargo | Kind::Go) && info.name.is_none() {
            return None;
        }
        if let Some(name) = &info.name {
            info.targets.insert(match kind {
                Kind::Python => python_key(name),
                Kind::Dotnet => path.to_ascii_lowercase(),
                _ => name.clone(),
            });
        }
        Some(info)
    }

    fn toml(&mut self, text: &str) {
        let mut section = "";
        let mut requirements = false;
        for line in text.lines().map(|raw| strip_toml_comment(raw).trim()) {
            if line.starts_with('[') {
                section = line;
                requirements = false;
                continue;
            }
            if requirements {
                requirements = self.python_requirements(line);
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            match (self.kind, section, key) {
                (Kind::Cargo, "[package]", "name") | (Kind::Python, "[project]", "name") => {
                    self.name = parse_toml_string(value)
                }
                (Kind::Cargo, "[package]", "description")
                | (Kind::Python, "[project]", "description") => {
                    self.description = parse_toml_string(value)
                }
                (Kind::Python, "[tool.poetry]", "name") if self.name.is_none() => {
                    self.name = parse_toml_string(value)
                }
                (Kind::Python, "[tool.poetry]", "description") if self.description.is_none() => {
                    self.description = parse_toml_string(value)
                }
                (Kind::Cargo, "[dependencies]", name) => {
                    let name = name
                        .split_once('.')
                        .map_or(name, |(name, _)| name.trim_end());
                    self.dependencies
                        .insert(name.trim_matches(['\'', '"']).to_owned());
                }
                (Kind::Python, "[project]", "dependencies") => {
                    if let Some(items) = value.trim().strip_prefix('[') {
                        requirements = self.python_requirements(items);
                    }
                }
                (Kind::Python, "[tool.poetry.dependencies]", name) if name != "python" => {
                    self.dependencies
                        .insert(python_key(name.trim_matches(['\'', '"'])));
                }
                _ => {}
            }
        }
    }

    fn python_requirements(&mut self, line: &str) -> bool {
        for item in extract_toml_string_array(line) {
            let name = item
                .trim_start()
                .split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '-' | '_' | '.'))
                .next()
                .unwrap_or_default();
            if !name.is_empty() {
                self.dependencies.insert(python_key(name));
            }
        }
        !line.trim_end().ends_with(']')
    }

    fn go(&mut self, text: &str) {
        let mut block = false;
        for raw in text.lines() {
            let (line, comment) = raw.split_once("//").unwrap_or((raw, ""));
            let mut words = line.split_whitespace();
            let Some(first) = words.next() else { continue };
            let dependency = match first {
                "module" => {
                    self.name = words
                        .next()
                        .map(|name| name.trim_matches(['"', '`']).to_owned());
                    continue;
                }
                "require" => words.next(),
                ")" => {
                    block = false;
                    continue;
                }
                _ if block => Some(first),
                _ => None,
            };
            if let Some(name) = dependency {
                if name == "(" {
                    block = true;
                } else if !comment.trim_start().starts_with("indirect") {
                    self.dependencies
                        .insert(name.trim_matches(['"', '`']).to_owned());
                }
            }
        }
    }

    pub(super) fn links_sources(&self) -> bool {
        self.compile
            .as_ref()
            .is_some_and(|items| items.links_outside_dir)
    }

    pub(super) fn membership(&self, path: &str) -> Membership {
        let Some(items) = &self.compile else {
            return Membership::Unknown;
        };
        items
            .patterns
            .matches(path)
            .into_iter()
            .max()
            .map_or(items.fallback, |index| items.rules[index])
    }

    fn dotnet(&mut self, text: &str) {
        static COMMENT: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").expect("XML comment"));
        static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"<ProjectReference\b[^>]*?\bInclude\s*=\s*["']([^"'<>]+)["']"#)
                .expect("project reference")
        });
        let xml = COMMENT.replace_all(text, "");
        self.compile = CompileItems::parse(self.path, &xml);
        let element = |tag: &str| {
            let value = xml
                .split_once(&format!("<{tag}>"))?
                .1
                .split_once(&format!("</{tag}>"))?
                .0
                .trim();
            (!value.is_empty() && !value.contains(['<', '$'])).then(|| value.to_owned())
        };
        self.name = element("AssemblyName").or_else(|| {
            Path::new(self.path)
                .file_stem()?
                .to_str()
                .map(str::to_owned)
        });
        self.description = element("Description");
        for capture in REFERENCE.captures_iter(&xml) {
            for path in capture[1].split(';').map(str::trim) {
                if let Some(relative) = local_path(self.path, path) {
                    self.dependencies.insert(relative.to_ascii_lowercase());
                }
            }
        }
    }

    fn cmake(&mut self, text: &str) {
        static COMMAND: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"(?i)\b(project|add_library|add_executable|target_link_libraries|add_subdirectory)",
                r"\s*\(([^()]*)\)",
            ))
            .expect("CMake command")
        });
        let code = text
            .lines()
            .map(strip_toml_comment)
            .collect::<Vec<_>>()
            .join("\n");
        for capture in COMMAND.captures_iter(&code) {
            let mut words = capture[2]
                .split_whitespace()
                .map(|word| word.trim_matches('"'));
            let Some(first) = words.next() else { continue };
            match capture[1].to_ascii_lowercase().as_str() {
                "project" => {
                    self.name = Some(first.to_owned());
                    if let Some((_, description)) = capture[2].split_once("DESCRIPTION") {
                        self.description = parse_toml_string(description);
                    }
                }
                "add_library" | "add_executable" => {
                    if !words.any(|word| word == "IMPORTED") {
                        self.targets.insert(first.to_owned());
                    }
                }
                "add_subdirectory" => {
                    if let Some(dir) = local_path(self.path, first) {
                        self.dependencies.insert(join_posix(&dir, "CMakeLists.txt"));
                    }
                }
                "target_link_libraries" => {
                    self.dependencies.extend(
                        words
                            .filter(|word| {
                                !matches!(
                                    *word,
                                    "PRIVATE"
                                        | "PUBLIC"
                                        | "INTERFACE"
                                        | "debug"
                                        | "optimized"
                                        | "general"
                                )
                            })
                            .map(str::to_owned),
                    );
                }
                _ => {}
            }
        }
        if self.name.is_none() {
            self.name = self.targets.first().cloned();
        }
        self.targets.insert(self.path.to_owned());
    }
}

fn python_key(name: &str) -> String {
    name.split(['-', '_', '.'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}

fn local_path(manifest: &str, path: &str) -> Option<String> {
    if path.is_empty() || path.starts_with(['/', '\\']) || path.contains([':', '$', '*']) {
        return None;
    }
    normalize_rel_posix(&join_posix(parent_posix(manifest), path))
}
