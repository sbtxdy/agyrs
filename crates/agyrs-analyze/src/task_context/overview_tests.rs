use crate::run_analyze;
use crate::tests::TempDirGuard;
use agyrs_core::ToolRuntimeConfig;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::sync::Arc;

async fn overview(ws: &TempDirGuard) -> String {
    let output = run_analyze(
        json!({"action":"task_context"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(
        !output.is_error && output.text.contains("[view_rev:"),
        "{}",
        output.text
    );
    output.text
}

#[tokio::test]
async fn task_context_maps_python_and_go_at_one_root_with_only_local_production_deps() {
    let ws = TempDirGuard::new("mixed-projects");
    ws.write(
        "api/pyproject.toml",
        r#"[project]
name = "billing"
description = "Billing #1"
dependencies = [
  "shared_kit[fast]>=1.0", # not the end of the array
  'other.pkg', 'external',
]
[project.optional-dependencies]
test = ["test-only"]
[tool.poetry]
name = "legacy"
description = "Old description"
"#,
    );
    ws.write("api/pkg/__init__.py", "def bill(): pass\n");
    ws.write("api/tests/test_bill.py", "def test_bill(): pass\n");
    ws.write(
        "lib/pyproject.toml",
        "[tool.poetry]\nname='shared-kit'\n[tool.poetry.dependencies]\nother_pkg = '*'\n",
    );
    ws.write("lib/shared.py", "def shared(): pass\n");
    ws.write("tools/pyproject.toml", "[project]\nname='other-pkg'\n");
    ws.write("mock/pyproject.toml", "[project]\nname='test-only'\n");
    ws.write("api/go.mod", "module example.org/api\nrequire (\n example.org/core v1.0.0\n example.org/mock v0.1.0 // indirect\n)\nrequire example.org/util v1.0.1\nrequire external v1.0.0\n");
    ws.write("api/cmd/main.go", "package main\nfunc main() {}\n");
    ws.write("api/cmd/main_test.go", "package main\n");
    for name in ["core", "mock", "util"] {
        ws.write(
            &format!("go/{name}/go.mod"),
            &format!("module example.org/{name}\n"),
        );
    }
    let text = overview(&ws).await;
    for hint in [
        "api (1)  api/pkg/__init__.py  Billing #1  deps: other-pkg, shared-kit  test files (1): api/tests/test_bill.py  project: billing",
        "api (1)  api/cmd/main.go  deps: example.org/core, example.org/util  test files (1): api/cmd/main_test.go  project: example.org/api",
        "lib (1)  lib/shared.py  deps: other-pkg",
    ] {
        assert!(text.contains(hint), "{text}");
    }
    assert!(!text.contains("external"), "{text}");
}

#[tokio::test]
async fn task_context_maps_csproj_paths_and_cmake_targets_without_executing_manifests() {
    let ws = TempDirGuard::new("native-projects");
    ws.write("desktop/App.csproj", r#"<Project Sdk="Microsoft.NET.Sdk">
<PropertyGroup><AssemblyName>Workbench</AssemblyName><Description>Desktop client</Description></PropertyGroup>
<ItemGroup>
  <ProjectReference
    Include="..\core\Base.csproj" />
  <!-- <ProjectReference Include="..\ignored\Other.csproj" /> -->
  <ProjectReference Include="..\..\ignored\Other.csproj" />
  <PackageReference Include="Other" Version="1.0" />
</ItemGroup></Project>"#);
    ws.write(
        "core/Base.csproj",
        "<Project><PropertyGroup><AssemblyName>Platform</AssemblyName></PropertyGroup></Project>",
    );
    ws.write("ignored/Other.csproj", "<Project/>");
    ws.write(
        "desktop/Program.cs",
        "class Program { static void Main() {} }\n",
    );
    ws.write("desktop/AppTests.cs", "class AppTests {}\n");
    ws.write(
        "native/CMakeLists.txt",
        r#"project(Desk DESCRIPTION "Native host" LANGUAGES CXX)
add_executable(desk main.cpp)
add_subdirectory(engine)
# target_link_libraries(desk PRIVATE Other)
target_link_libraries(desk
    PRIVATE engine external Other
)"#,
    );
    ws.write("native/main.cpp", "int main() { return 0; }\n");
    ws.write("native/tests/check.cpp", "int check() { return 1; }\n");
    ws.write(
        "native/engine/CMakeLists.txt",
        "add_library(engine STATIC api.cpp)\n",
    );
    ws.write("native/engine/api.cpp", "void run() {}\n");
    let text = overview(&ws).await;
    for hint in [
        "desktop (1)  desktop/Program.cs  Desktop client  deps: Platform  test files (1): desktop/AppTests.cs  project: Workbench",
        "native (1)  native/main.cpp  Native host  deps: engine  test files (1): native/tests/check.cpp  project: Desk",
        "native/engine (1)  native/engine/api.cpp  project: engine",
    ] {
        assert!(text.contains(hint), "{text}");
    }
    assert!(!text.contains("external"), "{text}");
}

#[tokio::test]
async fn task_context_maps_colocated_csproj_compile_items_and_shared_sources() {
    let ws = TempDirGuard::new("compile-items");
    ws.write(
        "app/A.csproj",
        r#"<Project Sdk="Microsoft.NET.Sdk">
<PropertyGroup><EnableDefaultCompileItems>false</EnableDefaultCompileItems></PropertyGroup>
<ItemGroup>
  <Compile Include="src\**\*.cs;Shared.cs;..\common\LinkedTests.cs" />
  <Compile Remove="src\B.cs;src\Ignored.cs;src\A.cs" />
  <Compile Include=".\src\A.cs" />
  <!-- <Compile Include="src\B.cs" /> -->
</ItemGroup></Project>"#,
    );
    ws.write(
        "app/B.csproj",
        r#"<Project><ItemGroup>
  <Compile
    Include='src/B.cs;Shared.cs' />
  <ProjectReference Include="A.csproj"/>
</ItemGroup></Project>"#,
    );
    for file in [
        "app/src/A.cs",
        "app/src/B.cs",
        "app/src/Ignored.cs",
        "app/Shared.cs",
        "common/LinkedTests.cs",
    ] {
        ws.write(file, "class File {}\n");
    }
    let text = overview(&ws).await;
    for expected in [
        "app (1)  app/src/A.cs  test files (1): common/LinkedTests.cs  project: A",
        "app (1)  app/src/B.cs  deps: A  project: B",
        "app (1)  app/Shared.cs  shared projects: app/A.csproj, app/B.csproj",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    assert!(!text.contains("Ignored.cs"), "{text}");
}

#[tokio::test]
async fn task_context_marks_ambiguous_csproj_defaults_and_conditional_compile_items() {
    let ws = TempDirGuard::new("ambiguous-projects");
    ws.write("app/A.csproj", r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup><Compile Remove="OnlyB.cs"/></ItemGroup></Project>"#);
    ws.write("app/B.csproj", r#"<Project Sdk="Microsoft.NET.Sdk"/>"#);
    ws.write("app/OnlyB.cs", "class OnlyB {}\n");
    ws.write("app/Mystery.cs", "class Mystery {}\n");
    let text = overview(&ws).await;
    assert!(text.contains("app (1)  app/OnlyB.cs  project: B"), "{text}");
    assert!(text.contains("app (0)  app/A.csproj  project: A"), "{text}");
    assert!(
        text.contains("app (1)  app/Mystery.cs  ambiguous projects: app/A.csproj, app/B.csproj"),
        "{text}"
    );
    ws.write("app/A.csproj", r#"<Project><ItemGroup Condition="'$(Platform)' == 'x64'"><Compile Remove="OnlyB.cs"/></ItemGroup></Project>"#);
    let text = overview(&ws).await;
    assert!(
        text.contains("app (2)") && text.contains("ambiguous projects: app/A.csproj, app/B.csproj"),
        "{text}"
    );
    assert!(text.contains("app (0)  app/B.csproj  project: B"), "{text}");
}

#[tokio::test]
async fn task_context_marks_csproj_defaults_in_conditional_property_groups_as_ambiguous() {
    let ws = TempDirGuard::new("conditional-defaults");
    ws.write("app/Program.cs", "class Program {}\n");
    ws.write(
        "app/A.csproj",
        r#"<Project Sdk="Microsoft.NET.Sdk">
<PropertyGroup Condition="'$(Configuration)' == 'Debug'">
  <EnableDefaultCompileItems>false</EnableDefaultCompileItems>
</PropertyGroup></Project>"#,
    );
    let text = overview(&ws).await;
    assert!(
        text.contains("app (1)  app/Program.cs  ambiguous projects: app/A.csproj"),
        "{text}"
    );

    ws.write("app/B.csproj", r#"<Project Sdk="Microsoft.NET.Sdk"/>"#);
    ws.write(
        "app/A.csproj",
        r#"<Project Sdk="Microsoft.NET.Sdk">
<PropertyGroup><EnableDefaultItems>true</EnableDefaultItems></PropertyGroup>
<PropertyGroup Label="Debug"
    Condition="'$(Configuration)' == 'Debug'">
  <EnableDefaultItems>false</EnableDefaultItems>
</PropertyGroup></Project>"#,
    );
    let text = overview(&ws).await;
    assert!(
        text.contains("app (1)  app/Program.cs  ambiguous projects: app/A.csproj, app/B.csproj"),
        "{text}"
    );
    assert!(text.contains("app (0)  app/B.csproj  project: B"), "{text}");
}

#[tokio::test]
async fn task_context_keeps_unconditional_csproj_defaults_after_unrelated_property_groups() {
    let ws = TempDirGuard::new("unconditional-defaults");
    ws.write(
        "app/A.csproj",
        r#"<Project Sdk="Microsoft.NET.Sdk">
<PropertyGroup Condition="'$(Configuration)' == 'Debug'"><Optimize>false</Optimize></PropertyGroup>
<PropertyGroup><EnableDefaultItems>false</EnableDefaultItems></PropertyGroup>
</Project>"#,
    );
    ws.write(
        "app/B.csproj",
        r#"<Project Sdk="Microsoft.NET.Sdk">
<PropertyGroup Condition="'$(Platform)' == 'x64'" />
<PropertyGroup><EnableDefaultCompileItems>true</EnableDefaultCompileItems></PropertyGroup>
</Project>"#,
    );
    ws.write("app/Program.cs", "class Program {}\n");
    let text = overview(&ws).await;
    assert!(text.contains("app (0)  app/A.csproj  project: A"), "{text}");
    assert!(
        text.contains("app (1)  app/Program.cs  project: B"),
        "{text}"
    );
}

#[tokio::test]
async fn task_context_oversized_csproj_does_not_give_its_sibling_exclusive_ownership() {
    let ws = TempDirGuard::new("unread-project");
    ws.write("app/A.csproj", "<Project/>");
    ws.write(
        "app/B.csproj",
        &" ".repeat(super::MAX_FILE_BYTES as usize + 1),
    );
    ws.write("app/Program.cs", "class Program {}\n");
    let output = run_analyze(
        json!({"action":"task_context"}),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    let text = output.text;
    assert!(
        !output.is_error && text.contains("[partial]") && !text.contains("view_rev:"),
        "{text}"
    );
    assert!(text.contains("app (0)  app/A.csproj  project: A"), "{text}");
    assert!(
        text.contains(
            "app (1)  app/Program.cs  ambiguous projects: incomplete scan of app/B.csproj"
        ),
        "{text}"
    );
}
