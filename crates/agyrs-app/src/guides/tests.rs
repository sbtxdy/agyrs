use super::*;
use crate::registry::Profile;

fn export(registry: &Registry) -> Value {
    let outcome = registry.schema(&["--skills".into(), "--pretty".into()]);
    assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
    serde_json::from_str(&outcome.stdout).unwrap()
}

#[test]
fn skill_export_matches_full_sources_and_rejects_schema_targets() {
    let tools = Registry::all_tool_names().join(",");
    let full = Registry::select(Profile::All, Some(&tools), None, false).unwrap();
    let bundle = export(&full);
    for spec in GUIDES {
        let skill = &bundle["skills"][spec.name];
        assert_eq!(skill["text"], spec.raw_markdown);
        assert_eq!(
            skill["source_sha256"],
            sha256_hex(spec.raw_markdown.replace("\r\n", "\n").as_bytes())
        );
    }
    assert!(full.schema(&[]).stdout.starts_with("{\"tools\":"));
    for args in [
        vec!["--skills".into(), "apply_edits".into()],
        vec!["--skills=true".into()],
    ] {
        assert_eq!(full.schema(&args).exit_code, 2);
    }
}

#[test]
fn code_guides_follow_edit_and_evidence_capabilities() {
    for profile in [Profile::Code, Profile::CodeVerify] {
        for read_only in [false, true] {
            let registry = Registry::select(profile, None, None, read_only).unwrap();
            let bundle = export(&registry);
            let edit = &bundle["skills"]["agyrs-edit-shell"]["text"];
            assert_eq!(edit.is_null(), read_only);
            if !read_only {
                let markdown = edit.as_str().unwrap();
                assert!(markdown.contains("apply_edits"));
                assert!(markdown.contains("[effects: applied]"));
            }
            for spec in GUIDES {
                if !is_enabled(spec, &registry) {
                    continue;
                }
                let guide = render(spec, &registry);
                for value in [&guide.description, &guide.text] {
                    assert_eq!(
                        value.contains("verify_delta"),
                        profile == Profile::CodeVerify
                    );
                    for hidden in [
                        "exec_batch",
                        "log_read",
                        "job_",
                        "verify_cwd",
                        "format: true",
                    ] {
                        assert!(!value.contains(hidden), "{hidden} in {}", spec.name);
                    }
                }
            }
        }
    }
}

#[test]
fn custom_selections_only_describe_available_edit_options() {
    for tools in [
        "apply_edits,log_read",
        "rename_symbol,exec",
        "apply_edits,job_start",
        "exec_batch,inspect",
        "checkpoint,code_actions,job_list",
        "code_actions,exec",
    ] {
        let registry = Registry::select(Profile::All, Some(tools), None, false).unwrap();
        let guide = render(GUIDES[1], &registry);
        for tool in [
            "apply_edits",
            "rename_symbol",
            "code_actions",
            "checkpoint",
            "verify_delta",
        ]
        .into_iter()
        .chain(SHELL_TOOL_NAMES)
        {
            assert_eq!(
                guide.text.contains(&format!("`{tool}`")),
                registry.find(tool).is_some(),
                "{tools}: {tool}"
            );
        }
        assert_eq!(
            guide.text.contains("verify_cwd"),
            registry.can_execute()
                && (registry.find("apply_edits").is_some()
                    || registry.find("rename_symbol").is_some())
        );
        assert_eq!(
            guide.text.contains("format: true"),
            registry.can_execute() && registry.find("apply_edits").is_some()
        );
    }
}
