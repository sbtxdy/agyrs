//! Unit tests for Tree-sitter symbol extraction across code, markup, and config languages.

use super::extract;

#[test]
fn powershell_scopes_params_and_here_strings() {
    let source = r#"param([string]$Root)
function Read-CandidateSchema {
  param([Parameter(Mandatory)][string]$Name, $Other = $Root)
  $example = @'
function Not-Real { }
'@
  function Get-Inner($Item) { return $Item }
  Get-Inner $Name
}
"#;
    for path in ["test.ps1", "test.PSM1"] {
        let symbols = extract(path, source);
        assert_eq!(symbols.len(), 2, "{symbols:?}");
        assert_eq!(symbols[0].name, "$Root");
        let function = &symbols[1];
        assert_eq!(function.name, "Read-CandidateSchema");
        assert_eq!((function.start_line, function.end_line), (2, 9));
        assert_eq!(function.children.len(), 3);
        assert_eq!(function.children[0].kind, "param");
        assert_eq!(function.children[0].name, "$Name");
        assert_eq!(function.children[1].name, "$Other");
        assert_eq!(function.children[2].name, "Get-Inner");
        assert_eq!(function.children[2].children[0].name, "$Item");
    }
}

#[test]
fn extracts_ts_rust_python_go_symbols_and_children() {
    let ts_src = "\
export interface Config {
  port: number;
}

export class Server {
  public start() {
    return 1;
  }
  private stop() {
    return 0;
  }
}

const internalHelper = () => 42;
export const createApp = (cfg: Config) => new Server();
export const VERSION = '1.0';";
    let ts = extract("sample.ts", ts_src);
    assert_eq!(ts.len(), 5);
    assert_eq!(ts[0].kind, "interface");
    assert_eq!(ts[0].name, "Config");
    assert!(ts[0].exported);
    assert_eq!(ts[1].kind, "class");
    assert_eq!(ts[1].name, "Server");
    assert_eq!(ts[1].children.len(), 2);
    assert_eq!(ts[1].children[0].name, "start");
    assert!(ts[1].children[0].exported);
    assert_eq!(ts[1].children[1].name, "stop");
    assert!(!ts[1].children[1].exported);
    assert_eq!(ts[2].name, "internalHelper");
    assert!(!ts[2].exported);
    assert_eq!(ts[3].kind, "function");
    assert_eq!(ts[3].name, "createApp");
    assert!(ts[3].exported);
    assert_eq!(ts[4].kind, "const");
    assert_eq!(ts[4].name, "VERSION");

    let rs_src = "\
pub struct Cache {
    size: usize,
}

impl Cache {
    pub fn new(size: usize) -> Self {
        Self { size }
    }
    fn reset(&mut self) {}
}

fn private_helper() {}";
    let rs = extract("sample.rs", rs_src);
    assert!(
        rs.iter()
            .any(|s| s.kind == "struct" && s.name == "Cache" && s.exported)
    );
    let imp = rs
        .iter()
        .find(|s| s.kind == "impl" && s.name == "Cache")
        .expect("impl Cache");
    assert_eq!(imp.children.len(), 2);
    assert!(imp.children[0].exported && imp.children[0].name == "new");
    assert!(!imp.children[1].exported && imp.children[1].name == "reset");
    assert!(
        rs.iter()
            .any(|s| s.kind == "fn" && s.name == "private_helper" && !s.exported)
    );

    let py_src = "\
class Worker:
    def run(self):
        return 42

    def _internal(self):
        pass

@app.get('/health')
async def health():
    return 'ok'";
    let py = extract("sample.py", py_src);
    assert_eq!(py.len(), 2);
    assert_eq!(py[0].kind, "class");
    assert_eq!(py[0].name, "Worker");
    assert_eq!(py[0].children.len(), 2);
    assert!(py[0].children[0].exported);
    assert!(!py[0].children[1].exported);
    assert_eq!(py[1].kind, "function");
    assert_eq!(py[1].name, "health");
    assert_eq!(py[1].start_line, 8);
    assert!(
        py[1]
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("@app.get"))
    );

    let go_src = "\
package main

type Engine struct {
    Name string
}

func (e *Engine) Start() {}
func helper() {}";
    let go = extract("sample.go", go_src);
    assert_eq!(go.len(), 3);
    assert_eq!(go[0].kind, "struct");
    assert_eq!(go[0].name, "Engine");
    assert!(go[0].exported);
    assert_eq!(go[1].kind, "method");
    assert!(go[1].name.contains("Start"));
    assert!(go[1].exported);
    assert_eq!(go[2].kind, "function");
    assert!(!go[2].exported);
}

#[test]
fn extracts_cpp_java_csharp_php_ruby_and_config_markup() {
    let cpp = extract(
        "engine.hpp",
        "namespace core {\nclass Engine {\npublic:\n  void start();\nprivate:\n  void secret() {}\n};\n}\n",
    );
    assert_eq!(cpp.len(), 1);
    assert_eq!(cpp[0].kind, "namespace");
    assert_eq!(cpp[0].name, "core");

    let cpp_top = extract(
        "vec.cpp",
        "class Vec {\npublic:\n  void push();\nprivate:\n  void grow() {}\n};\nint main() { return 0; }\n",
    );
    assert_eq!(cpp_top.len(), 2);
    assert_eq!(cpp_top[0].kind, "class");
    assert_eq!(cpp_top[0].children.len(), 2);
    assert!(cpp_top[0].children[0].exported);
    assert!(!cpp_top[0].children[1].exported);

    let java = extract(
        "App.java",
        "public class App {\n  public void run() {}\n  private void hide() {}\n}\n",
    );
    assert_eq!(java.len(), 1);
    assert_eq!(java[0].children.len(), 2);
    assert!(java[0].children[0].exported);
    assert!(!java[0].children[1].exported);

    #[cfg(feature = "full")]
    {
        let cs = extract(
            "Service.cs",
            "namespace MyApp {\n  public class Service {\n    public void Run() {}\n    private void Secret() {}\n  }\n}\n",
        );
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].kind, "namespace");
        assert_eq!(cs[0].children.len(), 1);
        assert_eq!(cs[0].children[0].children.len(), 2);
    }

    let json_syms = extract(
        "config.jsonc",
        "{\n  // comment\n  \"server\": {\n    \"host\": \"localhost\"\n  },\n  \"debug\": true\n}",
    );
    assert_eq!(json_syms.len(), 2);
    assert_eq!(json_syms[0].name, "server");
    assert_eq!(json_syms[0].children.len(), 1);
    assert_eq!(json_syms[0].children[0].name, "host");

    let toml_syms = extract(
        "Cargo.toml",
        "[package]\nname = \"demo\"\n\n[[bin]]\nname = \"cli\"\n",
    );
    assert_eq!(toml_syms.len(), 2);
    assert_eq!(toml_syms[0].kind, "table");
    assert_eq!(toml_syms[0].name, "package");
    assert_eq!(toml_syms[1].kind, "array-table");
    assert_eq!(toml_syms[1].name, "bin");

    let yaml_syms = extract(
        "ci.yml",
        "name: ci\njobs:\n  build:\n    runs-on: ubuntu-latest\n",
    );
    assert_eq!(yaml_syms.len(), 2);
    assert_eq!(yaml_syms[1].name, "jobs");
    assert_eq!(yaml_syms[1].children.len(), 1);
    assert_eq!(yaml_syms[1].children[0].name, "build");

    let html_syms = extract(
        "index.html",
        "<html>\n<body>\n<main id=\"app\"><h1>Hi</h1></main>\n<script>\nfunction boot() {}\n</script>\n</body>\n</html>",
    );
    assert!(!html_syms.is_empty());
    assert!(html_syms[0].name.contains("body"));

    let css_syms = extract(
        "styles.css",
        ".btn { color: red; }\n@media (min-width: 768px) {\n  .btn { color: blue; }\n}\n",
    );
    assert_eq!(css_syms.len(), 2);
    assert_eq!(css_syms[0].kind, "rule");
    assert_eq!(css_syms[1].kind, "@media");
    assert_eq!(css_syms[1].children.len(), 1);

    let bash_syms = extract(
        "deploy.sh",
        "build() {\n  echo ok\n}\nfunction clean {\n  rm -rf tmp\n}\n",
    );
    assert_eq!(bash_syms.len(), 2);
    assert_eq!(bash_syms[0].name, "build");
    assert_eq!(bash_syms[1].name, "clean");

    #[cfg(feature = "full")]
    {
        let php_syms = extract(
            "User.php",
            "<?php\nclass User {\n  public function save() {}\n  private function hash() {}\n}\n",
        );
        assert_eq!(php_syms.len(), 1);
        assert_eq!(php_syms[0].children.len(), 2);
        assert!(php_syms[0].children[0].exported);
        assert!(!php_syms[0].children[1].exported);

        let ruby_syms = extract(
            "worker.rb",
            "class Worker\n  def run\n    1\n  end\n  private\n  def secret\n    2\n  end\nend\n",
        );
        assert_eq!(ruby_syms.len(), 1);
        assert_eq!(ruby_syms[0].children.len(), 2);
        assert!(ruby_syms[0].children[0].exported);
        assert!(!ruby_syms[0].children[1].exported);
    }
}

#[test]
fn b5_exported_semantics_for_rust_traits_impls_macros_java_csharp_interfaces_and_python_dunder() {
    // Rust: pub trait members inherit pub, trait impl is exported, inherent impl is not exported,
    // macro_rules! requires #[macro_export].
    let rs_src = "\
pub trait Store {
    type Item;
    const LIMIT: usize;
    fn get(&self) -> Option<Self::Item>;
    fn is_empty(&self) -> bool { true }
}

trait InternalTrait {
    type Raw;
    fn internal_op(&self);
}

pub struct MemStore;

impl Store for MemStore {
    type Item = String;
    const LIMIT: usize = 8;
    fn get(&self) -> Option<Self::Item> { None }
}

impl MemStore {
    pub fn new() -> Self { Self }
    fn reset(&mut self) {}
}

impl PrivOnly {
    fn hidden(&self) {}
}

#[macro_export]
/// Public macro doc
macro_rules! pub_mac {
    () => {};
}

macro_rules! priv_mac {
    () => {};
}
";
    let rs = extract("store.rs", rs_src);

    let pub_trait = rs
        .iter()
        .find(|s| s.kind == "trait" && s.name == "Store")
        .expect("pub trait Store");
    assert!(pub_trait.exported);
    assert_eq!(pub_trait.children.len(), 4);
    assert!(
        pub_trait.children.iter().all(|c| c.exported),
        "all pub trait members must inherit exported=true: {:?}",
        pub_trait.children
    );

    let priv_trait = rs
        .iter()
        .find(|s| s.kind == "trait" && s.name == "InternalTrait")
        .expect("private trait InternalTrait");
    assert!(!priv_trait.exported);
    assert!(
        priv_trait.children.iter().all(|c| !c.exported),
        "private trait members must stay exported=false: {:?}",
        priv_trait.children
    );

    let trait_impl = rs
        .iter()
        .find(|s| s.kind == "impl" && s.name == "Store for MemStore")
        .expect("impl Store for MemStore");
    assert!(trait_impl.exported);
    assert_eq!(trait_impl.children.len(), 3);
    assert!(
        trait_impl.children.iter().all(|c| c.exported),
        "trait impl members must be exported=true: {:?}",
        trait_impl.children
    );

    let inherent = rs
        .iter()
        .find(|s| s.kind == "impl" && s.name == "MemStore")
        .expect("inherent impl MemStore");
    assert!(
        !inherent.exported,
        "inherent impl must not be hardcoded exported=true"
    );
    assert!(
        inherent
            .children
            .iter()
            .any(|c| c.name == "new" && c.exported)
    );
    assert!(
        inherent
            .children
            .iter()
            .any(|c| c.name == "reset" && !c.exported)
    );

    let priv_only = rs
        .iter()
        .find(|s| s.kind == "impl" && s.name == "PrivOnly")
        .expect("inherent impl PrivOnly");
    assert!(!priv_only.exported);
    assert!(priv_only.children.iter().all(|c| !c.exported));

    let pub_mac = rs
        .iter()
        .find(|s| s.kind == "macro" && s.name == "pub_mac")
        .expect("pub_mac");
    assert!(
        pub_mac.exported,
        "#[macro_export] macro must be exported=true"
    );

    let priv_mac = rs
        .iter()
        .find(|s| s.kind == "macro" && s.name == "priv_mac")
        .expect("priv_mac");
    assert!(
        !priv_mac.exported,
        "unexported macro must be exported=false"
    );

    // Java interfaces: members default to public unless explicitly private/protected
    let java_src = "\
public interface Greeter {
    String greet(String name);
    default void ping() {}
    private void helper() {}
}
interface LocalApi {
    void call();
}
public class Outer {
    private interface Hidden {
        void secret();
    }
}
";
    let java = extract("Greeter.java", java_src);
    let greeter = java.iter().find(|s| s.name == "Greeter").expect("Greeter");
    assert!(greeter.exported);
    assert!(
        greeter
            .children
            .iter()
            .any(|c| c.name == "greet" && c.exported)
    );
    assert!(
        greeter
            .children
            .iter()
            .any(|c| c.name == "ping" && c.exported)
    );
    assert!(
        greeter
            .children
            .iter()
            .any(|c| c.name == "helper" && !c.exported)
    );

    let local_api = java
        .iter()
        .find(|s| s.name == "LocalApi")
        .expect("LocalApi");
    assert!(local_api.exported);
    assert!(
        local_api
            .children
            .iter()
            .any(|c| c.name == "call" && c.exported)
    );

    let outer = java.iter().find(|s| s.name == "Outer").expect("Outer");
    let hidden = outer
        .children
        .iter()
        .find(|c| c.name == "Hidden")
        .expect("Hidden");
    assert!(!hidden.exported);
    assert!(hidden.children.iter().all(|c| !c.exported));

    #[cfg(feature = "full")]
    {
        // C# interfaces: methods and properties inherit public semantics unless private/internal/protected
        let cs_src = "\
namespace Demo {
    public interface IUserRepo {
        string Get(int id);
        string Name { get; set; }
        private void Audit() {}
    }
    interface ILocalRepo {
        void Ping();
    }
    internal interface IInternalRepo {
        void Secret();
    }
}
";
        let cs = extract("Repo.cs", cs_src);
        let ns = &cs[0];
        let repo = ns
            .children
            .iter()
            .find(|s| s.name == "IUserRepo")
            .expect("IUserRepo");
        assert!(repo.exported);
        assert!(
            repo.children
                .iter()
                .any(|c| c.kind == "method" && c.name == "Get" && c.exported)
        );
        assert!(
            repo.children
                .iter()
                .any(|c| c.kind == "property" && c.name == "Name" && c.exported)
        );
        assert!(
            repo.children
                .iter()
                .any(|c| c.name == "Audit" && !c.exported)
        );

        let local_repo = ns
            .children
            .iter()
            .find(|s| s.name == "ILocalRepo")
            .expect("ILocalRepo");
        assert!(local_repo.exported);
        assert!(
            local_repo
                .children
                .iter()
                .any(|c| c.name == "Ping" && c.exported)
        );

        let internal_repo = ns
            .children
            .iter()
            .find(|s| s.name == "IInternalRepo")
            .expect("IInternalRepo");
        assert!(!internal_repo.exported);
        assert!(internal_repo.children.iter().all(|c| !c.exported));
    }

    // Python: dunder methods in public classes are exported; _private and __mangled stay private
    let py_src = "\
class Session:
    def __init__(self, uid: int):
        self.uid = uid
    def __enter__(self):
        return self
    def __post_init__(self):
        pass
    def run(self):
        pass
    def _private(self):
        pass
    def __mangled(self):
        pass
    def ____(self):
        pass

class _Internal:
    def __init__(self):
        pass

def __module_helper__():
    pass
";
    let py = extract("session.py", py_src);
    let session = py.iter().find(|s| s.name == "Session").expect("Session");
    assert!(session.exported);
    for pub_name in ["__init__", "__enter__", "__post_init__", "run"] {
        assert!(
            session
                .children
                .iter()
                .any(|c| c.name == pub_name && c.exported),
            "expected Python method {pub_name} to be exported=true: {:?}",
            session.children
        );
    }
    for priv_name in ["_private", "__mangled", "____"] {
        assert!(
            session
                .children
                .iter()
                .any(|c| c.name == priv_name && !c.exported),
            "expected Python method {priv_name} to be exported=false: {:?}",
            session.children
        );
    }
    let internal_cls = py
        .iter()
        .find(|s| s.name == "_Internal")
        .expect("_Internal");
    assert!(!internal_cls.exported);
    assert!(internal_cls.children.iter().all(|c| !c.exported));
    let mod_helper = py
        .iter()
        .find(|s| s.name == "__module_helper__")
        .expect("__module_helper__");
    assert!(!mod_helper.exported);
}

#[test]
fn b10_extracts_c_and_cpp_symbols_inside_header_guards_and_preproc_branches() {
    let c_header = "\
#ifndef FOO_H
#define FOO_H

struct Point {
    int x;
    int y;
};

int add(int a, int b);

#if defined(USE_FAST)
void fast_path(void);
#elif defined(USE_ALT)
void alt_path(void);
#else
void default_path(void);
#endif

#endif
";
    let c_syms = extract("foo.h", c_header);
    let c_names: Vec<&str> = c_syms.iter().map(|s| s.name.as_str()).collect();
    for expected in ["Point", "add", "fast_path", "alt_path", "default_path"] {
        assert!(
            c_names.contains(&expected),
            "missing C header symbol {expected} inside #ifndef guard: {c_names:?}"
        );
    }

    let cpp_header = "\
#ifndef ENGINE_HPP
#define ENGINE_HPP

namespace core {
class Engine {
public:
#ifdef FAST_MODE
    void start_fast();
#else
    void start_safe();
#endif
private:
    void secret();
};
}

#endif
";
    let cpp_syms = extract("engine.hpp", cpp_header);
    assert_eq!(cpp_syms.len(), 1);
    assert_eq!(cpp_syms[0].kind, "namespace");
    assert_eq!(cpp_syms[0].name, "core");
    let engine = cpp_syms[0]
        .children
        .iter()
        .find(|s| s.kind == "class" && s.name == "Engine")
        .expect("class Engine inside #ifndef");
    assert!(
        engine
            .children
            .iter()
            .any(|m| m.name == "start_fast" && m.exported)
    );
    assert!(
        engine
            .children
            .iter()
            .any(|m| m.name == "start_safe" && m.exported)
    );
    assert!(
        engine
            .children
            .iter()
            .any(|m| m.name == "secret" && !m.exported)
    );
}

#[test]
fn extracts_deeply_nested_cpp_namespaces_and_java_csharp_nested_classes() {
    let cpp_src = "\
namespace a {
namespace b {
namespace c {
class Engine {
public:
  void start();
  class Inner {
  public:
    void ping();
  };
private:
  void secret() {}
};
}
}
}
";
    let cpp = extract("deep.hpp", cpp_src);
    assert_eq!(cpp.len(), 1);
    let ns_a = &cpp[0];
    assert_eq!((ns_a.kind.as_str(), ns_a.name.as_str()), ("namespace", "a"));
    let ns_b = ns_a
        .children
        .iter()
        .find(|s| s.name == "b")
        .expect("namespace b");
    let ns_c = ns_b
        .children
        .iter()
        .find(|s| s.name == "c")
        .expect("namespace c");
    let engine = ns_c
        .children
        .iter()
        .find(|s| s.kind == "class" && s.name == "Engine")
        .expect("class Engine");
    assert!(
        engine
            .children
            .iter()
            .any(|m| m.kind == "method" && m.name == "start" && m.exported)
    );
    assert!(
        engine
            .children
            .iter()
            .any(|m| m.kind == "method" && m.name == "secret" && !m.exported)
    );
    let inner = engine
        .children
        .iter()
        .find(|s| s.kind == "class" && s.name == "Inner")
        .expect("nested class Inner");
    assert!(
        inner
            .children
            .iter()
            .any(|m| m.kind == "method" && m.name == "ping" && m.exported)
    );

    let java_src = "\
public class L1 {
  public class L2 {
    public class L3 {
      public void run() {}
      private void hide() {}
    }
  }
}
";
    let java = extract("L1.java", java_src);
    let l1 = java.iter().find(|s| s.name == "L1").expect("L1");
    let l2 = l1.children.iter().find(|s| s.name == "L2").expect("L2");
    let l3 = l2.children.iter().find(|s| s.name == "L3").expect("L3");
    assert!(
        l3.children
            .iter()
            .any(|m| m.kind == "method" && m.name == "run" && m.exported)
    );
    assert!(
        l3.children
            .iter()
            .any(|m| m.kind == "method" && m.name == "hide" && !m.exported)
    );

    #[cfg(feature = "full")]
    {
        let cs_src = "\
namespace N1 {
  namespace N2 {
    public class C1 {
      public class C2 {
        public class C3 {
          public void Execute() {}
        }
      }
    }
  }
}
";
        let cs = extract("Deep.cs", cs_src);
        let n1 = cs.iter().find(|s| s.name == "N1").expect("N1");
        let n2 = n1.children.iter().find(|s| s.name == "N2").expect("N2");
        let c1 = n2.children.iter().find(|s| s.name == "C1").expect("C1");
        let c2 = c1.children.iter().find(|s| s.name == "C2").expect("C2");
        let c3 = c2.children.iter().find(|s| s.name == "C3").expect("C3");
        assert!(
            c3.children
                .iter()
                .any(|m| m.kind == "method" && m.name == "Execute" && m.exported)
        );
    }
}

#[test]
fn java_and_csharp_non_public_class_hides_public_members_under_exported_only() {
    let java_src = "\
class PackagePrivate {
    public void leak() {}
    public static class NestedPub {
        public void deepLeak() {}
    }
}

public class PublicOuter {
    private static class PrivateInner {
        public void innerLeak() {}
    }
    public void ok() {}
}
";
    let java = extract("Pkg.java", java_src);
    let pkg_priv = java
        .iter()
        .find(|s| s.name == "PackagePrivate")
        .expect("PackagePrivate");
    assert!(!pkg_priv.exported);
    assert!(
        pkg_priv.children.iter().all(|c| !c.exported),
        "public members of package-private Java class must not be exported: {:?}",
        pkg_priv.children
    );
    let nested_pub = pkg_priv
        .children
        .iter()
        .find(|c| c.name == "NestedPub")
        .expect("NestedPub");
    assert!(!nested_pub.exported);
    assert!(nested_pub.children.iter().all(|c| !c.exported));

    let pub_outer = java
        .iter()
        .find(|s| s.name == "PublicOuter")
        .expect("PublicOuter");
    assert!(pub_outer.exported);
    assert!(
        pub_outer
            .children
            .iter()
            .any(|c| c.name == "ok" && c.exported)
    );
    let priv_inner = pub_outer
        .children
        .iter()
        .find(|c| c.name == "PrivateInner")
        .expect("PrivateInner");
    assert!(!priv_inner.exported);
    assert!(
        priv_inner.children.iter().all(|c| !c.exported),
        "public method inside private Java inner class must not be exported: {:?}",
        priv_inner.children
    );

    #[cfg(feature = "full")]
    {
        let cs_src = "\
namespace Demo {
    internal class InternalSvc {
        public void Help() {}
        public int Code { get; set; }
        public delegate void OnDone();
        public class NestedPublic {
            public void Run() {}
        }
    }

    public class PublicSvc {
        private class Hidden {
            public void Secret() {}
            public delegate void HiddenCb();
        }
        public delegate void PublicCb();
    }
}
";
        let cs = extract("Svc.cs", cs_src);
        let ns = cs.iter().find(|s| s.name == "Demo").expect("Demo");
        let internal_svc = ns
            .children
            .iter()
            .find(|s| s.name == "InternalSvc")
            .expect("InternalSvc");
        assert!(!internal_svc.exported);
        assert!(
            internal_svc.children.iter().all(|c| !c.exported),
            "public members/delegates inside internal C# class must not be exported: {:?}",
            internal_svc.children
        );
        let cs_nested = internal_svc
            .children
            .iter()
            .find(|c| c.name == "NestedPublic")
            .expect("NestedPublic");
        assert!(!cs_nested.exported);
        assert!(cs_nested.children.iter().all(|c| !c.exported));

        let pub_svc = ns
            .children
            .iter()
            .find(|s| s.name == "PublicSvc")
            .expect("PublicSvc");
        assert!(pub_svc.exported);
        assert!(
            pub_svc
                .children
                .iter()
                .any(|c| c.kind == "delegate" && c.name == "PublicCb" && c.exported)
        );
        let hidden = pub_svc
            .children
            .iter()
            .find(|c| c.name == "Hidden")
            .expect("Hidden");
        assert!(!hidden.exported);
        assert!(
            hidden.children.iter().all(|c| !c.exported),
            "public members/delegates inside private C# class must not be exported: {:?}",
            hidden.children
        );
    }
}
