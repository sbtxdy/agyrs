//! Unit tests for lightweight non-Tree-sitter outline scanners (Markdown, Vue, SQL, Diff, CSV, etc.).

use super::extract;

#[test]
fn extracts_lightweight_formats_and_vue_shifted_ts_lines() {
    let md = extract(
        "README.md",
        "---\ntitle: demo\n---\n# Intro\ntext\n```sh\n# not heading\n```\n## Usage\nmore\n",
    );
    assert_eq!(md.len(), 1);
    assert_eq!(md[0].kind, "h1");
    assert_eq!(md[0].name, "Intro");
    assert_eq!(md[0].start_line, 4);
    assert_eq!(md[0].children.len(), 1);
    assert_eq!(md[0].children[0].kind, "h2");
    assert_eq!(md[0].children[0].name, "Usage");
    assert_eq!(md[0].children[0].start_line, 9);

    let vue_src = "\
<template>
  <div>
    <template v-if=\"ok\">hi</template>
  </div>
</template>
<script setup lang=\"ts\">
export interface Props {
  title: string;
}
export function greet(name: string) {
  return name;
}
</script>
<style scoped>
.title { color: red; }
</style>";
    let vue = extract("App.vue", vue_src);
    assert_eq!(vue.len(), 3);
    assert_eq!(vue[0].kind, "template");
    assert_eq!(vue[0].start_line, 1);
    assert_eq!(vue[0].end_line, 5);
    assert_eq!(vue[1].kind, "script");
    assert_eq!(vue[1].start_line, 6);
    assert_eq!(vue[1].end_line, 13);
    assert_eq!(vue[1].children.len(), 2);
    assert_eq!(vue[1].children[0].name, "Props");
    assert_eq!(vue[1].children[0].start_line, 7);
    assert_eq!(vue[1].children[0].end_line, 9);
    assert_eq!(vue[1].children[1].name, "greet");
    assert_eq!(vue[1].children[1].start_line, 10);
    assert_eq!(vue[1].children[1].end_line, 12);
    assert_eq!(vue[2].kind, "style");
    assert_eq!(vue[2].children.len(), 1);
    assert_eq!(vue[2].children[0].start_line, 15);

    let sql = extract(
        "schema.sql",
        "CREATE TABLE users (\n  id INT PRIMARY KEY\n);\nCREATE OR REPLACE VIEW active_users AS SELECT * FROM users;\n",
    );
    assert_eq!(sql.len(), 2);
    assert_eq!(sql[0].kind, "table");
    assert_eq!(sql[0].name, "users");
    assert_eq!(sql[0].end_line, 3);
    assert_eq!(sql[1].kind, "view");
    assert_eq!(sql[1].name, "active_users");

    let diff = extract(
        "change.diff",
        "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,2 +1,2 @@ fn main()\n-let a = 1;\n+let a = 2;\n let b = 3;\n",
    );
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].kind, "file");
    assert_eq!(diff[0].name, "src/a.rs");
    assert_eq!(diff[0].children.len(), 1);
    assert_eq!(diff[0].children[0].kind, "hunk");

    let csv = extract("data.csv", "id,name,score\n1,alice,99\n2,bob,88\n");
    assert_eq!(csv.len(), 1);
    assert_eq!(csv[0].kind, "csv");
    assert!(
        csv[0]
            .name
            .contains("columns (3): id, name, score [2 rows]")
    );

    let make = extract(
        "Makefile",
        ".PHONY: build\nbuild:\n\tcargo build\ntest:\n\tcargo test\n",
    );
    assert_eq!(make.len(), 2);
    assert_eq!(make[0].name, "build");
    assert_eq!(make[0].start_line, 2);
    assert_eq!(make[0].end_line, 3);

    let docker = extract(
        "Dockerfile",
        "FROM rust:1.85 AS builder\nRUN cargo build\n\nFROM debian:bookworm-slim\nCOPY --from=builder /app /app\n",
    );
    assert_eq!(docker.len(), 2);
    assert_eq!(docker[0].name, "rust:1.85 AS builder");
    assert_eq!(docker[0].end_line, 2);
    assert_eq!(docker[1].name, "debian:bookworm-slim");

    let gd = extract(
        "player.gd",
        "class_name Player\nconst SPEED = 10\nsignal hit(dmg)\nenum State { IDLE, RUN }\nfunc _ready():\n\tpass\n",
    );
    assert_eq!(gd.len(), 5);
    assert_eq!(gd[0].kind, "class_name");
    assert_eq!(gd[1].kind, "const");
    assert_eq!(gd[2].kind, "signal");
    assert_eq!(gd[3].kind, "enum");
    assert_eq!(gd[4].kind, "function");

    let kt = extract(
        "Repo.kt",
        "data class User(val id: Int)\nclass Repo {\n  fun findAll(): List<User> {\n    return emptyList()\n  }\n}\n",
    );
    assert_eq!(kt.len(), 2);
    assert_eq!(kt[1].children.len(), 1);
    assert_eq!(kt[1].children[0].name, "findAll");
}

#[test]
fn makefile_skips_assignments_and_nested_defines_but_keeps_rule_ranges() {
    let make = extract(
        "Makefile",
        concat!(
            "A := one\nB ::= two\nC :::= three\n",
            "define OUTER\nfake:\n  define INNER\nnested:\n  endef\nalso_fake:\nendef # outer\n",
            "clean:: first \\\nsecond\n",
            "\t@echo \\\ncontinued:\n",
            "# between recipes\n\t@rm temp\n",
            "define UNFINISHED\nbuild:\n\t@echo done",
        ),
    );
    let targets: Vec<_> = make
        .iter()
        .map(|s| (s.name.as_str(), s.start_line, s.end_line))
        .collect();
    assert_eq!(targets, [("clean", 11, 16), ("build", 18, 19)]);
}

#[test]
fn makefile_only_joins_unescaped_backslashes_at_the_physical_line_end() {
    let make = extract(
        "Makefile",
        concat!(
            "define BODY\nfake:\n\t@echo \\\nendef\nstill_hidden:\nendef\n",
            "VAR := value\\ \nclean::\n\t@echo ok\\\t\nbuild:\n\t@echo done",
        ),
    );
    let targets: Vec<_> = make
        .iter()
        .map(|s| (s.name.as_str(), s.start_line, s.end_line))
        .collect();
    assert_eq!(targets, [("clean", 8, 9), ("build", 10, 11)]);
}

#[test]
fn makefile_unclosed_define_keeps_rules_around_a_closed_inner_block() {
    let make = extract(
        "sub/Makefile",
        concat!(
            "define UNFINISHED\n",
            "DIR := bin\\\\\n",
            "define:\n",
            "override define INNER\n\tendef\nhidden:\nendef\n",
            "endef::",
        ),
    );
    let names: Vec<_> = make.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["define", "endef"]);
}

#[test]
fn extracts_kotlin_and_swift_inline_annotations_and_deeply_indented_methods() {
    let kt_src = "\
@Composable fun Header(title: String) {
    fun localHelper() {}
}

class Outer {
    class Inner {
        companion object {
            @JvmStatic fun create(): Inner = Inner()
        }

        @Suppress(\"UNCHECKED_CAST\") fun deeplyNested(): Int {
            fun localIgnored(): Int {
                return 0
            }
            return 1
        }
    }
}
";
    let kt = extract("Ui.kt", kt_src);
    assert!(
        kt.iter()
            .any(|s| s.kind == "function" && s.name == "Header" && s.exported)
    );
    assert!(
        !kt.iter().any(|s| s.name == "localHelper"),
        "local fn leaked: {kt:?}"
    );
    let outer = kt
        .iter()
        .find(|s| s.kind == "class" && s.name == "Outer")
        .expect("Outer");
    let inner = outer
        .children
        .iter()
        .find(|s| s.kind == "class" && s.name == "Inner")
        .expect("Inner");
    let comp = inner
        .children
        .iter()
        .find(|s| s.kind == "object" && s.name == "companion")
        .expect("companion");
    assert!(
        comp.children
            .iter()
            .any(|m| m.kind == "method" && m.name == "create" && m.exported),
        "missing @JvmStatic create in companion: {comp:?}"
    );
    assert!(
        inner
            .children
            .iter()
            .any(|m| m.kind == "method" && m.name == "deeplyNested" && m.exported),
        "missing deeply indented @Suppress method: {inner:?}"
    );
    assert!(
        !inner.children.iter().any(|m| m.name == "localIgnored"),
        "function-local Kotlin fn leaked: {inner:?}"
    );

    let swift_src = "\
@MainActor final class Screen {
    struct Section {
        struct Row {
            @MainActor func render() {
                func innerIgnored() {}
            }
            @objc(handleTap:) public func handleTap() {}
        }
    }
}
";
    let swift = extract("Screen.swift", swift_src);
    let screen = swift
        .iter()
        .find(|s| s.kind == "class" && s.name == "Screen")
        .expect("Screen");
    let section = screen
        .children
        .iter()
        .find(|s| s.kind == "struct" && s.name == "Section")
        .expect("Section");
    let row = section
        .children
        .iter()
        .find(|s| s.kind == "struct" && s.name == "Row")
        .expect("Row");
    assert!(
        row.children
            .iter()
            .any(|m| m.kind == "method" && m.name == "render" && m.exported)
    );
    assert!(
        row.children
            .iter()
            .any(|m| m.kind == "method" && m.name == "handleTap" && m.exported)
    );
    assert!(
        !row.children.iter().any(|m| m.name == "innerIgnored"),
        "function-local Swift fn leaked: {row:?}"
    );
}

#[test]
fn extracts_dart_and_astro_lightweight_symbols() {
    let dart_src = "\
typedef JsonMap = Map<String, dynamic>;

mixin Loggable {
  void log(String msg) => print(msg);
}

abstract class AuthService with Loggable {
  void Function(int)? onTap;
  factory AuthService.create() => _AuthServiceImpl();
  String get token => _token;
  Future<int> get count async { // => comment should not confuse brace scan
    return 1;
  }
  Map<String, dynamic> toJson() => {'ok': true};
  (int, int) pos() => (1, 2);
  Future<bool> verify(String input) async {
    bool localCheck() => input.isNotEmpty;
    return localCheck();
  }
  void _internalReset() {}
}

final docBlock = '''
class FakeInsideTripleSingleQuote {}
''';

extension<T> on List<T> {
  T? get firstOrNull => isEmpty ? null : first;
}

enum AuthState { idle, signedIn }

extension StringExt on String {
  bool get isBlank => trim().isEmpty;
}

void main() {
  print('boot');
}
";
    let dart = extract("lib/auth.dart", dart_src);
    assert!(
        dart.iter()
            .any(|s| s.kind == "type" && s.name == "JsonMap" && s.exported),
        "missing typedef JsonMap: {dart:?}"
    );
    assert!(
        dart.iter()
            .any(|s| s.kind == "mixin" && s.name == "Loggable"),
        "missing mixin Loggable: {dart:?}"
    );
    let auth = dart
        .iter()
        .find(|s| s.kind == "class" && s.name == "AuthService")
        .expect("AuthService class");
    assert!(
        auth.children
            .iter()
            .any(|m| m.kind == "method" && m.name == "AuthService.create" && m.exported),
        "missing factory constructor: {auth:?}"
    );
    assert!(
        auth.children
            .iter()
            .any(|m| m.kind == "method" && m.name == "token" && m.exported),
        "missing getter token: {auth:?}"
    );
    assert!(
        auth.children
            .iter()
            .any(|m| m.kind == "method" && m.name == "count" && m.exported),
        "missing async getter count: {auth:?}"
    );
    assert!(
        auth.children
            .iter()
            .any(|m| m.kind == "method" && m.name == "toJson" && m.exported),
        "missing Map<String, dynamic> toJson: {auth:?}"
    );
    assert!(
        auth.children
            .iter()
            .any(|m| m.kind == "method" && m.name == "pos" && m.exported),
        "missing record return pos: {auth:?}"
    );
    assert!(
        !auth.children.iter().any(|m| m.name == "Function"),
        "Function-typed field misclassified as method: {auth:?}"
    );
    assert!(
        !dart.iter().any(|s| s.name == "FakeInsideTripleSingleQuote"),
        "triple-single-quote string leaked fake class: {dart:?}"
    );
    assert!(
        dart.iter()
            .any(|s| s.kind == "extension" && s.name == "on List<T>"),
        "missing generic anon extension: {dart:?}"
    );
    assert!(
        auth.children
            .iter()
            .any(|m| m.kind == "method" && m.name == "verify" && m.exported),
        "missing verify method: {auth:?}"
    );
    assert!(
        auth.children
            .iter()
            .any(|m| m.kind == "method" && m.name == "_internalReset" && !m.exported),
        "expected private _internalReset with exported=false: {auth:?}"
    );
    assert!(
        !auth.children.iter().any(|m| m.name == "localCheck"),
        "local Dart fn leaked: {auth:?}"
    );
    assert!(
        dart.iter()
            .any(|s| s.kind == "enum" && s.name == "AuthState"),
        "missing AuthState enum: {dart:?}"
    );
    assert!(
        dart.iter()
            .any(|s| s.kind == "extension" && s.name == "StringExt"),
        "missing StringExt extension: {dart:?}"
    );
    assert!(
        dart.iter()
            .any(|s| s.kind == "function" && s.name == "main" && s.exported),
        "missing main fn: {dart:?}"
    );

    let astro_src = "\
---
export interface Props {
  title: string;
}
function formatTitle(t: string) {
  return t.trim();
}
---
<section class=\"hero\">
  <h1>{formatTitle(Astro.props.title)}</h1>
</section>
<script>
export function hydrateHero() {
  return true;
}
</script>
<style>
.hero { color: navy; }
</style>
";
    let astro = extract("src/pages/index.astro", astro_src);
    assert_eq!(astro[0].kind, "frontmatter");
    assert_eq!(astro[0].start_line, 1);
    assert_eq!(astro[0].end_line, 8);
    assert!(
        astro[0]
            .children
            .iter()
            .any(|s| s.name == "Props" && s.start_line == 2),
        "missing Props in astro frontmatter: {:?}",
        astro[0].children
    );
    assert!(
        astro[0]
            .children
            .iter()
            .any(|s| s.name == "formatTitle" && s.start_line == 5),
        "missing formatTitle in astro frontmatter: {:?}",
        astro[0].children
    );
    let script = astro
        .iter()
        .find(|s| s.kind == "script")
        .expect("astro <script>");
    assert_eq!(script.start_line, 12);
    assert!(
        script
            .children
            .iter()
            .any(|s| s.name == "hydrateHero" && s.start_line == 13),
        "missing hydrateHero in astro script: {:?}",
        script.children
    );
    let style = astro
        .iter()
        .find(|s| s.kind == "style")
        .expect("astro <style>");
    assert_eq!(style.start_line, 17);
    assert!(
        style.children.iter().any(|s| s.start_line == 18),
        "missing css rule in astro style: {:?}",
        style.children
    );
}

#[test]
fn dart_nested_generics_triple_single_strings_and_kotlin_generic_extensions() {
    let dart_src = "\
class User {}

class UserRepo {
  Future<List<User>> fetchUsers() async {
    return [];
  }

  Future<Map<String, List<User>>> get users async {
    return {};
  }

  Future<Map<String, List<User>>>? loadMaybe<T extends Comparable<T>>(T key) => null;
}

extension<T extends List<User>> on Stream<List<User>> {
  int countItems() => 0;
}

String renderTpl() {
  final a = '''
}}}}
class FakeFromTripleSingle {}
''';
  final b = r'''
{{{
void fakeRawFn() {}
\\''';
  return a + b;
}

void afterTpl() {}

class TemplateBox {
  String body() {
    final s = '''
}
''';
    return s;
  }

  void nextMethod() {}
}
";
    let dart = extract("lib/repo.dart", dart_src);
    let repo = dart
        .iter()
        .find(|s| s.kind == "class" && s.name == "UserRepo")
        .expect("UserRepo");
    for expected in ["fetchUsers", "users", "loadMaybe"] {
        assert!(
            repo.children
                .iter()
                .any(|m| m.kind == "method" && m.name == expected && m.exported),
            "missing Dart nested-generic member {expected}: {:?}",
            repo.children
        );
    }
    assert!(
        dart.iter()
            .any(|s| s.kind == "extension" && s.name == "on Stream<List<User>>"),
        "missing nested-generic anonymous Dart extension: {dart:?}"
    );
    assert!(
        !dart
            .iter()
            .any(|s| s.name == "FakeFromTripleSingle" || s.name == "fakeRawFn"),
        "Dart triple-single/raw string leaked fake symbols: {dart:?}"
    );
    let render_tpl = dart
        .iter()
        .find(|s| s.kind == "function" && s.name == "renderTpl")
        .expect("renderTpl");
    let after_tpl = dart
        .iter()
        .find(|s| s.kind == "function" && s.name == "afterTpl")
        .expect("afterTpl");
    assert!(
        render_tpl.end_line < after_tpl.start_line,
        "renderTpl must close before afterTpl: render={render_tpl:?}, after={after_tpl:?}"
    );
    let tpl_box = dart
        .iter()
        .find(|s| s.kind == "class" && s.name == "TemplateBox")
        .expect("TemplateBox");
    assert!(
        tpl_box.children.iter().any(|m| m.name == "body")
            && tpl_box.children.iter().any(|m| m.name == "nextMethod"),
        "triple-single string inside TemplateBox broke method extraction: {:?}",
        tpl_box.children
    );

    let kt_src = "\
fun <T> List<T>.foo(): T? {
    return null
}

suspend fun <T : Comparable<T>> List<List<T>>.sortedPick(n: Int): T {
    return first().first()
}

fun <K, V> Map<K, List<V>>.getOrDefaultList(key: K): List<V> {
    return emptyList()
}

fun <T> (List<T>?).safeFirst(): T? {
    return null
}
";
    let kt = extract("Ext.kt", kt_src);
    for expected in ["foo", "sortedPick", "getOrDefaultList", "safeFirst"] {
        assert!(
            kt.iter()
                .any(|s| s.kind == "function" && s.name == expected && s.exported),
            "expected Kotlin generic extension fn {expected}: {kt:?}"
        );
    }
    assert!(
        !kt.iter().any(|s| matches!(s.name.as_str(), "List" | "Map")),
        "Kotlin generic extension receiver leaked as fn name: {kt:?}"
    );
}
