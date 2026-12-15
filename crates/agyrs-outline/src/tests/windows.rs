//! Regression tests for Windows language outlines and nested configuration data.

use super::{TempWorkspace, block_on, extract};
use crate::{TreeSitterAstAnalyzer, run_quick_outline};
use agyrs_core::{AstAnalyzer, AstBundleRequest, ToolRuntimeConfig};
use serde_json::json;
use std::path::Path;

#[test]
fn powershell_data_classes_enums_and_parameters_are_outlined() {
    let manifest =
        "@{\n  RootModule = 'Demo.psm1'\n  Nested = @{ id = 'worker'; enabled = $true }\n}\n";
    let symbols = extract("Demo.psd1", manifest);
    assert_eq!(
        symbols
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>(),
        ["RootModule", "Nested"]
    );
    assert_eq!(symbols[1].children[0].name, "id");

    let bundle = TreeSitterAstAnalyzer.analyze_bundle(
        Path::new("Demo.psd1"),
        manifest,
        AstBundleRequest {
            symbols: true,
            ..AstBundleRequest::default()
        },
    );
    assert_eq!(bundle.symbols.len(), 2);
    assert_eq!(bundle.symbols[1].children[0].name, "id");

    let source = "enum RunState { Ready; Stopped }\nclass Worker {\n [int] $Value\n hidden [int] $Secret\n [int] Add([int] $Count) { return $Count }\n}\nfunction Invoke-Worker {\n param([string]$Token)\n}\n";
    let symbols = extract("Worker.PS1", source);
    let state = symbols.iter().find(|symbol| symbol.kind == "enum").unwrap();
    assert_eq!(
        state
            .children
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>(),
        ["Ready", "Stopped"]
    );
    let worker = symbols
        .iter()
        .find(|symbol| symbol.name == "Worker")
        .unwrap();
    assert!(
        worker.children.iter().any(|symbol| {
            symbol.kind == "property" && symbol.name == "$Value" && symbol.exported
        })
    );
    assert!(worker.children.iter().any(|symbol| {
        symbol.kind == "property" && symbol.name == "$Secret" && !symbol.exported
    }));
    assert!(
        worker
            .children
            .iter()
            .any(|symbol| symbol.kind == "method" && symbol.name == "Add")
    );
    let function = symbols
        .iter()
        .find(|symbol| symbol.name == "Invoke-Worker")
        .unwrap();
    assert!(
        function
            .children
            .iter()
            .any(|symbol| { symbol.kind == "param" && symbol.name == "$Token" })
    );
}

#[test]
fn xml_and_batch_outlines_ignore_comments_and_preserve_ranges() {
    let xml = extract(
        "Demo.csproj",
        "<!DOCTYPE Project [<!ELEMENT Project ANY>] >\n<Project>\n  <!-- <Fake Name=\"ignored\" /> -->\n  <PropertyGroup>\n    <TargetFramework>net8.0</TargetFramework>\n    <PackageReference Include=\"Demo.Core\" />\n  </PropertyGroup>\n  <Target Name=\"Build\" />\n</Project>\n",
    );
    assert_eq!(xml.len(), 1);
    assert_eq!(xml[0].name, "Project");
    assert_eq!(xml[0].children[0].name, "PropertyGroup");
    assert_eq!(
        xml[0].children[0].children[1].detail.as_deref(),
        Some("Demo.Core")
    );
    assert!(xml[0].children.iter().all(|child| child.name != "Fake"));
    assert_eq!(xml[0].children[1].detail.as_deref(), Some("Build"));

    let lenient = extract(
        "Lenient.csproj",
        "<!DOCTYPE Project [ <!-- unmatched [ inside comment --> <!ELEMENT Project ANY> ]>\n<Project>\n  <Target Unquoted=foo Name=\"Compile\" />\n</Project>\n",
    );
    assert_eq!(lenient.len(), 1);
    assert_eq!(lenient[0].name, "Project");
    assert_eq!(lenient[0].children[0].detail.as_deref(), Some("Compile"));

    let batch = extract(
        "build.CMD",
        "@echo off\n:: comment\n:prepare\necho ready\n:compile\necho done\n:EOF\n",
    );
    assert_eq!(
        batch
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>(),
        ["prepare", "compile"]
    );
    assert_eq!((batch[0].start_line, batch[0].end_line), (3, 4));
    assert_eq!((batch[1].start_line, batch[1].end_line), (5, 7));
}

#[test]
fn batch_label_ranges_agree_across_input_forms() {
    let analyzer = TreeSitterAstAnalyzer;
    for (file, source, end_line) in [
        ("build.bat", ":build\r\necho ready", 2),
        ("build.bat", ":build\r\necho ready\r\n", 2),
        ("build.bat", ":build\r\necho ready\r\n\r\n", 3),
        ("build.cmd", ":build\necho ready\n\n\n", 4),
    ] {
        let path = Path::new(file);
        let labels = extract(file, source);
        assert_eq!(labels.len(), 1, "{source:?}");
        assert_eq!(labels[0].end_line, end_line, "{source:?}");
        assert_eq!(
            analyzer.extract_symbols_from_str(path, source),
            labels,
            "{source:?}"
        );
        for lines in [
            source.split('\n').collect::<Vec<_>>(),
            source.lines().collect(),
        ] {
            assert_eq!(
                analyzer.extract_symbols_with_lines(path, source, &lines),
                labels,
                "{source:?} with {lines:?}"
            );
        }
        let bundle = analyzer.analyze_bundle(
            path,
            source,
            AstBundleRequest {
                symbols: true,
                ..AstBundleRequest::default()
            },
        );
        assert_eq!(bundle.symbols, labels, "{source:?}");
    }
}

#[test]
fn sql_tables_include_columns_and_skip_table_constraints() {
    let symbols = extract(
        "schema.sql",
        "CREATE TABLE users (\n id INT,\n \"display,name\" TEXT,\n [select] INT,\n PRIMARY KEY (id),\n CONSTRAINT users_email_key UNIQUE (email),\n email TEXT\n);\n",
    );
    let table = &symbols[0];
    assert_eq!(table.name, "users");
    assert_eq!(table.fields, ["id", "display,name", "select", "email"]);
    assert_eq!(
        table
            .children
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>(),
        ["id", "display,name", "select", "email"]
    );
}

#[test]
fn json_and_yaml_outline_deep_names_and_named_list_entries() {
    let json_source = r#"{"services":[{"id":"api","settings":{"deploy":{"region":"west","nested":{"hidden":true}}}}],"a":{"b":{"c":{"d":{"tooDeep":true}}}}}"#;
    let json_symbols = extract("services.jsonc", json_source);
    let service = &json_symbols[0].children[0];
    assert_eq!(service.name, "api");
    assert_eq!(service.children[0].name, "id");
    let deep = json_symbols
        .iter()
        .find(|symbol| symbol.name == "a")
        .unwrap();
    let deep = &deep.children[0].children[0].children[0];
    assert_eq!(deep.name, "d");
    assert!(deep.children.is_empty());

    let yaml_source = "services:\n  - name: api\n    id: backend\n    settings:\n      deploy:\n        region: west\n";
    let yaml_symbols = extract("services.yml", yaml_source);
    let service = &yaml_symbols[0].children[0];
    assert_eq!(service.name, "api");
    assert_eq!(service.children[0].name, "name");

    let legacy = extract("legacy.json", r#"{"services":[{"legacyKey":"value"}]}"#);
    assert_eq!(legacy[0].children[0].name, "legacyKey");
}

#[test]
fn default_outline_hides_parameter_rows_and_folds_long_toml_dependencies() {
    let workspace = TempWorkspace::new("windows_outline");
    workspace.write(
        "build.ps1",
        "function Get-Token {\n param([string]$Secret)\n}\n",
    );
    let dependencies = (0..20)
        .map(|index| format!("dep-{index:02} = \"1.0\"\n"))
        .collect::<String>();
    workspace.write("Cargo.toml", &format!("[dependencies]\n{dependencies}"));

    let default = block_on(run_quick_outline(
        json!({"paths":["build.ps1","Cargo.toml"]}),
        &workspace.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!default.is_error, "{}", default.text);
    assert!(!default.text.contains("[param]"), "{}", default.text);
    assert!(default.text.contains("20 dependencies"), "{}", default.text);
    assert!(!default.text.contains("[key] dep-00"), "{}", default.text);

    let selected = block_on(run_quick_outline(
        json!({"paths":["build.ps1"],"kinds":"parameter"}),
        &workspace.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(selected.text.contains("$Secret"), "{}", selected.text);

    let selected_dependency = block_on(run_quick_outline(
        json!({"paths":["Cargo.toml"],"filter":"dep-00"}),
        &workspace.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(
        selected_dependency.text.contains("dep-00"),
        "{}",
        selected_dependency.text
    );
}
