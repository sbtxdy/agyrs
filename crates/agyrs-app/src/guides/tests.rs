use super::*;
use crate::registry::Profile;
use agyrs_shell::shared::tools::TOOL_NAMES as SHELL_TOOL_NAMES;

fn export(registry: &Registry) -> Value {
    let outcome = registry.schema(&["--skills".into(), "--pretty".into()]);
    assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
    serde_json::from_str(&outcome.stdout).unwrap()
}

#[test]
fn skill_export_hashes_sources_but_serves_rendered_guides() {
    let tools = Registry::all_tool_names().join(",");
    let full = Registry::select(Profile::All, Some(&tools), None, false).unwrap();
    let bundle = export(&full);
    for spec in GUIDES {
        let skill = &bundle["skills"][spec.name];
        let text = skill["text"].as_str().unwrap();
        assert!(text.starts_with(&format!("---\nname: {}\n", spec.name)));
        assert!(!text.contains("<!-- agyrs:"));
        for heading in spec
            .raw_markdown
            .lines()
            .filter(|line| line.starts_with("## "))
        {
            assert!(text.contains(heading), "missing {heading}");
        }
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
fn host_blocks_reject_malformed_templates_even_in_hidden_sections() {
    let registry = Registry::select(Profile::Code, None, None, true).unwrap();
    for raw_markdown in [
        "<!-- agyrs:host=unknown -->\n<!-- agyrs:end -->",
        "<!-- agyrs:end -->",
        "## `exec`\n<!-- agyrs:host=antigravity -->\nunfinished",
        "<!-- agyrs:host=antigravity -->\n## `exec`\n<!-- agyrs:end -->",
        "<!-- agyrs:host=antigravity -->\n<!-- agyrs:host=generic -->\n<!-- agyrs:end -->\n<!-- agyrs:end -->",
    ] {
        let spec = GuideSpec {
            raw_markdown,
            ..GUIDES[0]
        };
        assert!(
            render_template(spec, &registry, HostKind::Generic).is_err(),
            "{raw_markdown}"
        );
    }
}

#[test]
fn host_blocks_match_only_the_requested_host_and_enabled_tool() {
    let spec = GuideSpec {
        raw_markdown: "## `inspect`\r\nshared\r\n<!-- agyrs:host=generic -->\r\nother\r\n<!-- agyrs:end -->\r\n## `analyze`\r\n<!-- agyrs:host=antigravity -->\r\ncustom\r\n<!-- agyrs:end -->",
        ..GUIDES[0]
    };
    for tools in ["inspect", "inspect,analyze"] {
        let registry = Registry::select(Profile::Code, Some(tools), None, false).unwrap();
        for host in [HostKind::Generic, HostKind::Antigravity] {
            let text = render(spec, &registry, host).text;
            assert!(text.contains("shared"));
            assert!(!text.contains("<!-- agyrs:"));
            assert_eq!(text.contains("other"), host == HostKind::Generic);
            assert_eq!(
                text.contains("custom"),
                host == HostKind::Antigravity && tools.contains("analyze")
            );
        }
    }
}

#[test]
fn code_guides_follow_edit_and_evidence_capabilities() {
    for profile in [Profile::Code, Profile::CodeVerify] {
        for read_only in [false, true] {
            let registry = Registry::select(profile, None, None, read_only).unwrap();
            let bundle = export(&registry);
            let code = &bundle["skills"]["agyrs-code-intel"]["text"];
            assert!(
                code.as_str()
                    .unwrap()
                    .contains("## Read-only CLI fallbacks"),
                "code profile must retain Read-only CLI fallbacks"
            );
            let edit = &bundle["skills"]["agyrs-edit-shell"]["text"];
            assert_eq!(edit.is_null(), read_only);
            if read_only {
                assert!(!code.as_str().unwrap().contains("Edit with file"));
            }
            if !read_only {
                let markdown = edit.as_str().unwrap();
                assert!(markdown.contains("apply_edits"));
                assert!(markdown.contains("[effects: applied]"));
                assert!(!markdown.contains("and `tests`"));
                assert!(!markdown.contains("tests: \"zero\""));
            }
            for spec in GUIDES {
                if !is_enabled(spec, &registry) {
                    continue;
                }
                let guide = render(spec, &registry, HostKind::Generic);
                for value in [guide.description.as_ref(), guide.text.as_str()] {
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
fn edit_only_guide_treats_the_startup_snapshot_as_optional() {
    for tool in ["apply_edits", "checkpoint", "code_actions"] {
        let registry = Registry::select(Profile::Code, Some(tool), None, false).unwrap();
        let guide = render(GUIDES[0], &registry, HostKind::Generic);
        assert!(guide.description.contains("if available"));
        assert!(guide.text.contains("`[agyrs startup snapshot]` if present"));
        assert!(!guide.text.contains("`inspect`"));
    }
}

#[test]
fn custom_selections_only_describe_available_edit_options() {
    for tools in [
        "apply_edits,log_read",
        "apply_edits,job_kill",
        "rename_symbol",
        "rename_symbol,checkpoint",
        "rename_symbol,exec",
        "apply_edits,job_start",
        "exec_batch,inspect",
        "checkpoint,code_actions,job_list",
        "code_actions,exec",
    ] {
        let registry = Registry::select(Profile::All, Some(tools), None, false).unwrap();
        let guide = render(GUIDES[1], &registry, HostKind::Generic);
        for hidden in ["job_list", "job_wait"] {
            if registry.find(hidden).is_none() {
                assert!(!guide.text.contains(hidden), "{hidden} in {tools}");
            }
        }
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
        let inline_checks = registry.can_execute()
            && (registry.find("apply_edits").is_some() || registry.find("rename_symbol").is_some());
        for field in ["verify_cwd", "rollback_on_verify_fail"] {
            assert_eq!(
                guide.text.contains(field),
                inline_checks,
                "{tools}: {field}"
            );
        }
        if tools == "rename_symbol" {
            assert!(!guide.text.contains("rollback"), "{}", guide.text);
        }
        assert_eq!(
            guide.text.contains("format: true"),
            registry.can_execute() && registry.find("apply_edits").is_some()
        );
    }
}

#[test]
fn guides_scope_host_specific_instructions_to_target_host() {
    let all_tools = Registry::all_tool_names().join(",");
    let full = Registry::select(Profile::All, Some(&all_tools), None, false).unwrap();
    let code = Registry::select(Profile::Code, None, None, false).unwrap();

    for registry in [&code, &full] {
        let code_guide = render(GUIDES[0], registry, HostKind::Antigravity);
        assert!(code_guide.text.contains("## Read-only CLI fallbacks"));
        assert!(!code_guide.text.contains("Codex"));
        assert!(!code_guide.text.contains("agyrs-codex"));

        let edit_guide = render(GUIDES[1], registry, HostKind::Antigravity);
        for forbidden in ["Codex", "apply_patch", "exec_command"] {
            assert!(
                !edit_guide.text.contains(forbidden),
                "Antigravity edit-shell guide must omit {forbidden}"
            );
        }
        assert!(edit_guide.text.contains("`edit_file` / `write_file`"));
        assert_eq!(
            edit_guide.text.contains("`run_command`"),
            registry.can_execute()
        );
        assert_eq!(
            edit_guide.text.contains("AGYRS_SHELL_SCRUB_ENV=0"),
            registry.can_execute()
        );
        assert!(!edit_guide.text.contains("-ScrubEnv"));
        assert!(!edit_guide.text.contains("-ShellTools"));
    }

    let generic_code = render(GUIDES[0], &full, HostKind::Generic);
    assert!(!generic_code.text.contains("Antigravity"));
    assert!(!generic_code.text.contains("`read_file`"));

    let generic_edit = render(GUIDES[1], &full, HostKind::Generic);
    assert!(generic_edit.text.contains("ANTIGRAVITY_*"));
    assert!(generic_edit.text.contains("tests: \"zero\""));
    assert!(
        generic_edit
            .text
            .contains("Host editor requirements take precedence")
    );
    for forbidden in [
        "Antigravity",
        "`run_command`",
        "`manage_task`",
        "`edit_file`",
        "`write_file`",
        "-ScrubEnv",
        "-ShellTools",
    ] {
        assert!(
            !generic_edit.text.contains(forbidden),
            "Generic edit-shell guide must omit {forbidden}"
        );
    }
}
