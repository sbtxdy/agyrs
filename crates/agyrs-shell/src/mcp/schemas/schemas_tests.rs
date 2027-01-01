use super::*;
use crate::shared::tools::{TOOL_NAMES, ToolFilter};
use serde_json::{Map, Value, json};

fn assert_closed_inline_objects(val: &Value, path: &str) {
    if let Some(obj) = val.as_object() {
        assert!(
            obj.get("type").is_some_and(Value::is_string),
            "schema at {path} must declare a single type (including enum nodes)"
        );
        for forbidden in ["$ref", "$defs", "anyOf", "oneOf", "patternProperties"] {
            assert!(
                !obj.contains_key(forbidden),
                "forbidden schema keyword {forbidden} at {path}"
            );
        }
        if obj.get("type").and_then(Value::as_str) == Some("object") {
            assert_eq!(
                obj.get("additionalProperties"),
                Some(&Value::Bool(false)),
                "object schema must set additionalProperties: false at {path}"
            );
        }
        if let Some(props) = obj.get("properties").and_then(Value::as_object) {
            for (key, prop) in props {
                assert_closed_inline_objects(prop, &format!("{path}.{key}"));
            }
        }
        for (key, child) in obj {
            if key != "properties" {
                assert_closed_inline_objects(child, &format!("{path}.{key}"));
            }
        }
    } else if let Some(arr) = val.as_array() {
        for (i, item) in arr.iter().enumerate() {
            assert_closed_inline_objects(item, &format!("{path}[{i}]"));
        }
    }
}

#[test]
fn tool_definitions_cover_exactly_7_closed_inline_tools_with_three_eager() {
    let defs = tool_definitions();
    assert_eq!(defs.len(), 7);

    let names: Vec<&str> = defs.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, TOOL_NAMES);

    let mut eager: Vec<&str> = defs
        .iter()
        .filter(|t| t["_meta"]["anthropic/alwaysLoad"] == Value::Bool(true))
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    eager.sort_unstable();
    assert_eq!(eager, vec!["exec", "exec_batch", "log_read"]);

    for tool in &defs {
        let name = tool["name"].as_str().unwrap();
        assert!(
            tool.get("outputSchema").is_none(),
            "{name} must omit outputSchema"
        );
        assert_closed_inline_objects(&tool["inputSchema"], name);
    }
}

#[test]
fn removed_tool_arguments_are_absent_and_rejected() {
    let defs = tool_definitions();
    for tool in &defs {
        let name = tool["name"].as_str().unwrap();
        let props = tool["inputSchema"]["properties"].as_object().unwrap();
        let mut base = minimal_tool_bases(name, &tool["inputSchema"]).remove(0);
        assert!(!props.contains_key("compact"), "{name}");
        base.insert("compact".into(), json!(true));
        assert!(parse_tool_canonical(name, Value::Object(base)).is_err());
    }
    for key in ["options", "stream", "include_command", "search_resume"] {
        assert!(
            parse_job_wait_args(json!({"job_id":"x", key: null})).is_err(),
            "{key}"
        );
    }
    for key in ["cursor", "page_size", "audit_id"] {
        assert!(parse_job_list_args(json!({key:null})).is_err(), "{key}");
    }
    assert!(
        parse_exec_batch_args(json!({"commands":[{"command":"echo hi", "options":{}}]})).is_ok()
    );
    assert!(
        parse_exec_batch_args(
            json!({"commands":[{"command":"echo hi", "options":{"stdout_encoding":"auto"}}]})
        )
        .is_err()
    );
    for key in ["stdout_encoding", "stderr_encoding"] {
        assert!(parse_exec_args(json!({"command":"echo hi","options":{key:"auto"}})).is_err());
        assert!(parse_job_start_args(json!({"command":"echo hi","options":{key:"auto"}})).is_err());
    }
    let err_enc = parse_exec_batch_args(
        json!({"commands":[{"command":"echo hi","options":{"output_encoding":"auto"}}]}),
    )
    .unwrap_err();
    assert!(err_enc.contains("did you mean 'encoding'?"), "{err_enc}");
    let err_ci = parse_exec_batch_args(
        json!({"commands":[{"command":"echo hi","options":{"case_insensitive":true}}]}),
    )
    .unwrap_err();
    assert!(
        err_ci.contains("did you mean 'case_sensitive'?"),
        "{err_ci}"
    );
}

#[test]
fn job_start_rejects_retired_interactive_field() {
    let filter = ToolFilter::parse(Some("job_start,job_wait"), None).unwrap();
    let defs = tool_definitions_for(&filter);
    assert_eq!(defs[0]["name"], "job_start");
    assert!(
        !defs[0]["inputSchema"]["properties"]
            .get("interactive")
            .is_some()
    );
    assert!(parse_job_start_args(json!({"command":"cat","interactive":true})).is_err());
    assert!(parse_job_start_args(json!({"command":"cat"})).is_ok());
}

#[test]
fn foreground_schemas_distinguish_auto_from_explicit_log_reads() {
    let single = tool_definition_by_name("exec").unwrap();
    let batch = tool_definition_by_name("exec_batch").unwrap();
    let props = &batch["inputSchema"]["properties"];
    let item = &props["commands"]["items"]["properties"];
    let expected = json!(["auto", "always", "off", "on_fail"]);
    for options in [
        &single["inputSchema"]["properties"]["options"],
        &props["options"],
        &item["options"],
    ] {
        assert_eq!(options["properties"]["verify_compact"]["enum"], expected);
    }
    assert!(item.get("reserve_output_bytes").is_none());
    assert!(props.get("reserve_output_bytes").is_none());
    let read = tool_definition_by_name("log_read").unwrap();
    assert_eq!(
        read["inputSchema"]["properties"]["options"]["properties"]["verify_compact"]["enum"],
        json!(["always", "off", "on_fail"])
    );
}

#[test]
fn native_exec_requires_exactly_one_target_and_no_shell_settings() {
    let native = parse_exec_args(json!({"program":"git", "args":[]})).unwrap();
    assert!(native.native_args.unwrap().is_empty());
    assert!(!native.one_shot);
    for invalid in [
        json!({}),
        json!({"program":"git"}),
        json!({"program":" ","args":[]}),
        json!({"program":"git", "command":"", "args":[]}),
        json!({"command":"git status", "args":[]}),
        json!({"program":"git", "args":["x\0"]}),
        json!({"program":"git", "args":[1]}),
        json!({"program":"git", "args":[], "shell":"bash"}),
        json!({"program":"git", "args":[], "login":false}),
        json!({"command":"git", "shell":"native"}),
    ] {
        assert!(parse_exec_args(invalid.clone()).is_err(), "{invalid}");
    }
    assert!(parse_job_start_args(json!({"program":"git", "args":[]})).is_err());
}

#[test]
fn parsers_reject_cross_operation_and_invalid_fields() {
    assert!(parse_exec_args(json!({ "command": "true", "run_in_background": true })).is_err());
    assert!(parse_exec_args(json!({ "command": "true", "ready": { "text": "OK" } })).is_err());
    assert!(parse_job_start_args(json!({ "command": "true", "foreground_wait_ms": 0 })).is_err());
    assert!(
        parse_job_start_args(json!({ "command": "true", "options": { "tail_lines": 1 } })).is_err()
    );
    assert!(parse_log_read_args(json!({ "job_id": "a", "log_id": "b" })).is_err());
    assert!(parse_log_read_args(json!({ "job_id": "a", "wait_ms": 10 })).is_err());
    assert!(
        parse_log_read_args(json!({ "job_id": "a", "options": { "encoding": "latin1" } })).is_err()
    );
    assert!(
        parse_job_wait_args(json!({ "job_id": "a", "search_resume": { "offset_bytes": 0 } }))
            .is_err()
    );
    assert!(
        parse_job_wait_args(json!({
            "job_id": "a",
            "ready": { "text": "OK" },
            "offset_bytes": 0,
            "search_resume": { "offset_bytes": 0 }
        }))
        .is_err()
    );
    assert!(
        parse_job_wait_args(json!({ "job_id": "a", "ready": { "text": "OK", "wait_ms": 5 } }))
            .is_err()
    );
    assert!(parse_job_kill_args(json!({ "job_ids": ["j1", "j1"] }), true).is_err());
    // Removed fields `compact_mode` and `request_id` are strictly rejected by deny_unknown_fields.
    assert!(
        parse_exec_args(
            json!({ "command": "cargo test", "options": { "compact_mode": "verify" } })
        )
        .is_err()
    );
    assert!(parse_exec_args(json!({ "command": "true", "request_id": "req-1" })).is_err());
    assert!(parse_job_start_args(json!({ "command": "true", "request_id": "req-1" })).is_err());
    assert!(
        parse_log_read_args(json!({ "log_id": "log-1", "options": { "compact_mode": "verify" } }))
            .is_err()
    );
    assert!(
        parse_job_wait_args(json!({ "job_id": "job-1", "options": { "compact_mode": "json" } }))
            .is_err()
    );
}

#[test]
fn tool_definitions_for_applies_subset_and_eager_override() {
    let f1 = ToolFilter::parse(Some("exec,log_read,job_list"), Some("none")).unwrap();
    let d1 = tool_definitions_for(&f1);
    let names: Vec<&str> = d1.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["exec", "log_read", "job_list"]);
    assert!(d1.iter().all(|t| t.get("_meta").is_none()));

    let f2 = ToolFilter::parse(Some("exec,job_wait"), Some("job_wait")).unwrap();
    let d2 = tool_definitions_for(&f2);
    assert_eq!(d2.len(), 2);
    assert!(d2[0].get("_meta").is_none());
    assert_eq!(d2[1]["_meta"]["anthropic/alwaysLoad"], Value::Bool(true));
}

#[test]
fn published_shell_limits_match_request_validation() {
    use crate::session::{prepare_batch_items, validate_execute_request};
    use crate::shared::limits::MAX_BATCH_COMMANDS;

    for (tool, field, base) in [
        ("exec", "foreground_wait_ms", json!({"command": "true"})),
        (
            "exec_batch",
            "foreground_wait_ms",
            json!({"commands": [{"command": "true"}]}),
        ),
        (
            "exec_batch",
            "concurrency",
            json!({"commands": [{"command": "true"}]}),
        ),
        ("job_wait", "wait_ms", json!({"job_id": "job-test"})),
    ] {
        let definition = tool_definition_by_name(tool).expect("registered tool");
        let property = &definition["inputSchema"]["properties"][field];
        let min = property["minimum"].as_i64().expect("schema minimum");
        let max = property["maximum"].as_i64().expect("schema maximum");
        for (value, expected) in [(min - 1, false), (min, true), (max, true), (max + 1, false)] {
            let mut args = base.clone();
            args[field] = json!(value);
            let result = match tool {
                "exec" => {
                    parse_exec_args(args).and_then(|req| validate_execute_request(&req).map(|_| ()))
                }
                "exec_batch" => parse_exec_batch_args(args)
                    .and_then(|req| prepare_batch_items(&req).map(|_| ())),
                "job_wait" => parse_job_wait_args(args).map(|_| ()),
                _ => unreachable!(),
            };
            assert_eq!(
                result.is_ok(),
                expected,
                "{tool}.{field}={value}: {result:?}"
            );
        }
    }

    let batch = tool_definition_by_name("exec_batch").expect("registered batch");
    let commands = &batch["inputSchema"]["properties"]["commands"];
    assert_eq!(commands["minItems"], 1);
    assert_eq!(commands["maxItems"], MAX_BATCH_COMMANDS);
    for (count, expected) in [
        (0, false),
        (1, true),
        (MAX_BATCH_COMMANDS, true),
        (MAX_BATCH_COMMANDS + 1, false),
    ] {
        let args = json!({"commands": vec![json!({"command": "true"}); count]});
        let result =
            parse_exec_batch_args(args).and_then(|req| prepare_batch_items(&req).map(|_| ()));
        assert_eq!(result.is_ok(), expected, "batch of {count}: {result:?}");
    }
}
fn parse_tool_canonical(name: &str, args: Value) -> Result<Value, String> {
    match name {
        "exec" => Ok(json!(parse_exec_args(args)?)),
        "exec_batch" if !args["result_cursor"].is_null() => Ok(json!(parse_batch_page_args(args)?)),
        "exec_batch" => Ok(json!(parse_exec_batch_args(args)?)),
        "job_start" => Ok(json!(parse_job_start_args(args)?)),
        "log_read" => Ok(json!(parse_log_read_args(args)?)),
        "job_wait" if !args["job_ids"].is_null() => Ok(json!(super::parse_multi_wait(args)?)),
        "job_wait" => Ok(json!(parse_job_wait_args(args)?)),
        "job_list" => Ok(json!(parse_job_list_args(args)?)),
        "job_kill" => {
            let parsed = parse_job_kill_args(args, false)?;
            let target = match parsed {
                ParsedJobKill::Single(s) => json!({ "single": s }),
                ParsedJobKill::Batch(b) => json!({ "batch": b }),
            };
            Ok(target)
        }
        other => Err(format!("unexpected tool name in test: {other}")),
    }
}

fn minimal_required_value(prop_name: &str) -> Value {
    match prop_name {
        "command" => json!("echo ok"),
        "commands" => json!([{ "command": "echo ok" }]),
        "job_id" => json!("job-1"),
        "port" => json!(8080),
        "path" => json!(r"C:\temp\demo.txt"),
        other => panic!("unexpected required schema property: {other}"),
    }
}

fn minimal_tool_bases(name: &str, schema: &Value) -> Vec<Map<String, Value>> {
    let mut base = Map::new();
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for field in required {
            let key = field.as_str().expect("required entry must be a string");
            base.insert(key.to_string(), minimal_required_value(key));
        }
    }
    match name {
        "exec" => {
            let mut shell = base.clone();
            shell.insert("command".into(), json!("echo ok"));
            base.insert("program".into(), json!("git"));
            base.insert("args".into(), json!(["status"]));
            vec![shell, base]
        }
        "exec_batch" => {
            let mut run = base.clone();
            run.insert("commands".into(), minimal_required_value("commands"));
            base.insert("result_cursor".into(), json!("a".repeat(32)));
            vec![run, base]
        }
        "log_read" => {
            let mut by_job = base.clone();
            by_job.insert("job_id".to_string(), json!("job-1"));
            let mut by_log = base;
            by_log.insert("log_id".to_string(), json!("log-1"));
            vec![by_job, by_log]
        }
        "job_kill" | "job_wait" => {
            let mut single = base.clone();
            single.insert("job_id".to_string(), json!("job-1"));
            let mut batch = base;
            batch.insert("job_ids".to_string(), json!(["job-1"]));
            vec![single, batch]
        }
        _ => vec![base],
    }
}

fn fill_object_optional_nulls(
    schema: &Value,
    base: &Map<String, Value>,
    expand_nested_objects: bool,
) -> Map<String, Value> {
    let props = schema["properties"]
        .as_object()
        .expect("object schema must declare properties");
    let mut out = Map::new();
    for (prop_name, prop_schema) in props {
        if let Some(existing) = base.get(prop_name) {
            if expand_nested_objects
                && prop_schema.get("type").and_then(Value::as_str) == Some("array")
                && let Some(item_schema) = prop_schema.get("items")
                && item_schema.get("type").and_then(Value::as_str) == Some("object")
                && let Some(items) = existing.as_array()
            {
                let filled_items: Vec<Value> = items
                    .iter()
                    .map(|item| {
                        let item_obj = item.as_object().expect("array item must be an object");
                        Value::Object(fill_object_optional_nulls(item_schema, item_obj, true))
                    })
                    .collect();
                out.insert(prop_name.clone(), Value::Array(filled_items));
            } else {
                out.insert(prop_name.clone(), existing.clone());
            }
            continue;
        }
        if expand_nested_objects
            && prop_schema.get("type").and_then(Value::as_str) == Some("object")
        {
            out.insert(
                prop_name.clone(),
                Value::Object(fill_object_optional_nulls(prop_schema, &Map::new(), true)),
            );
        } else {
            out.insert(prop_name.clone(), Value::Null);
        }
    }
    out
}

fn empty_nested_objects_baseline(schema: &Value, base: &Map<String, Value>) -> Map<String, Value> {
    let props = schema["properties"]
        .as_object()
        .expect("object schema must declare properties");
    let mut out = base.clone();
    for (prop_name, prop_schema) in props {
        if let Some(existing) = base.get(prop_name) {
            if prop_schema.get("type").and_then(Value::as_str) == Some("array")
                && let Some(item_schema) = prop_schema.get("items")
                && item_schema.get("type").and_then(Value::as_str) == Some("object")
                && let Some(items) = existing.as_array()
            {
                let normalized: Vec<Value> = items
                    .iter()
                    .map(|item| {
                        let item_obj = item.as_object().expect("array item must be an object");
                        Value::Object(empty_nested_objects_baseline(item_schema, item_obj))
                    })
                    .collect();
                out.insert(prop_name.clone(), Value::Array(normalized));
            }
            continue;
        }
        if prop_schema.get("type").and_then(Value::as_str) == Some("object") {
            out.insert(prop_name.clone(), Value::Object(Map::new()));
        }
    }
    out
}

#[test]
fn schema_parser_bidirectional_consistency_accepts_optional_nulls_and_rejects_unknown_fields() {
    use crate::session::OneShotExecInput;

    let defs = tool_definitions();
    assert_eq!(defs.len(), 7);

    for tool in &defs {
        let name = tool["name"].as_str().unwrap();
        let schema = &tool["inputSchema"];
        let bases = minimal_tool_bases(name, schema);

        for base in &bases {
            let baseline = parse_tool_canonical(name, Value::Object(base.clone()))
                .unwrap_or_else(|e| panic!("{name} minimal baseline failed: {e}"));

            // 1. Every optional top-level property explicitly set to JSON `null` must match omitting it.
            let top_nulls = fill_object_optional_nulls(schema, base, false);
            let parsed_top_nulls = parse_tool_canonical(name, Value::Object(top_nulls.clone()))
                .unwrap_or_else(|e| {
                    panic!("{name} top-level optional nulls failed ({top_nulls:?}): {e}")
                });
            assert_eq!(
                parsed_top_nulls, baseline,
                "{name}: explicit top-level nulls must match omitted optional fields"
            );

            // 2. Nested optional objects (options, ready, search_resume, commands[].options) with all
            //    sub-properties explicitly set to JSON `null` must match empty nested objects.
            let nested_baseline_args = empty_nested_objects_baseline(schema, base);
            let nested_baseline = parse_tool_canonical(name, Value::Object(nested_baseline_args));
            let nested_nulls = fill_object_optional_nulls(schema, base, true);
            let parsed_nested_nulls = parse_tool_canonical(name, Value::Object(nested_nulls));
            if name == "job_wait" && base.contains_key("job_ids") {
                // The ready object is single-job only, even when all its fields are empty.
                assert!(
                    nested_baseline
                        .as_ref()
                        .is_err_and(|e| e.contains("job_ids"))
                );
            } else {
                assert!(nested_baseline.is_ok(), "{name}: {nested_baseline:?}");
            }
            assert_eq!(
                parsed_nested_nulls, nested_baseline,
                "{name}: explicit nested optional nulls must match omitted nested fields"
            );

            // 3. Host-injected `toolSummary` metadata must be tolerated and match baseline.
            let mut with_host_meta = base.clone();
            with_host_meta.insert("toolSummary".to_string(), json!("Run check"));
            let parsed_with_host_meta = parse_tool_canonical(name, Value::Object(with_host_meta))
                .unwrap_or_else(|e| panic!("{name} must tolerate toolSummary: {e}"));
            assert_eq!(
                parsed_with_host_meta, baseline,
                "{name}: host toolSummary must not alter parsed arguments"
            );

            // 4. Unknown top-level field must still be strictly rejected.
            let mut with_unknown = base.clone();
            with_unknown.insert("__unexpected_schema_field__".to_string(), json!(true));
            assert!(
                parse_tool_canonical(name, Value::Object(with_unknown)).is_err(),
                "{name} must reject unknown top-level fields"
            );
        }
    }

    // CLI `exec --stdin-json` (`OneShotExecInput`) optional nulls match omitting them; unknown rejected.
    let one_shot_omitted: OneShotExecInput =
        serde_json::from_value(json!({ "command": "echo ok" })).unwrap();
    let one_shot_nulls: OneShotExecInput = serde_json::from_value(json!({
        "command": "echo ok",
        "shell": null,
        "login": null,
        "options": null,
    }))
    .unwrap();
    assert_eq!(
        serde_json::to_value(one_shot_nulls.into_execute_request().unwrap()).unwrap(),
        serde_json::to_value(one_shot_omitted.into_execute_request().unwrap()).unwrap(),
    );
    assert!(
        serde_json::from_value::<OneShotExecInput>(json!({
            "command": "echo ok",
            "unknown_key": 1,
        }))
        .is_err()
    );
}

#[test]
fn execution_errors_locate_bad_values_without_echoing_payloads() {
    let secret = "PRIVATE_PAYLOAD_642";
    for (bad, path, detail) in [
        (
            json!({"options":{"max_output_bytes":secret}}),
            "options.max_output_bytes",
            "integer (got string)",
        ),
        (
            json!({"options":{"strip_ansi":secret}}),
            "options.strip_ansi",
            "boolean (got string)",
        ),
        (
            json!({"options":{"encoding":secret}}),
            "options.encoding",
            "utf-16le",
        ),
        (json!({"shell":secret}), "shell", "pwsh"),
        (
            json!({"args":["--version", {"token":secret}]}),
            "args[1]",
            "string (got object)",
        ),
    ] {
        let err = parse_exec_batch_args(json!({
            "toolSummary":secret,
            "commands":[
                {"command":secret, "stdin":secret, "options":{"verify_compact":true}},
                {"program":"node", "args":[], "command":null},
                bad
            ]
        }))
        .unwrap_err();
        assert_eq!(err.matches("commands[2]").count(), 1, "{err}");
        assert!(err.contains(&format!("commands[2].{path}")), "{err}");
        assert!(err.contains(detail), "{err}");
        assert!(!err.contains(secret), "{err}");
    }
    let token = format!("ghp_{}", "a".repeat(36));
    let err = parse_exec_batch_args(json!({"commands":[{(token.clone()):secret}]})).unwrap_err();
    assert!(err.contains("commands[0].<invalid key>"), "{err}");
    assert!(!err.contains(&token) && !err.contains(secret), "{err}");

    for (error, field) in [
        (
            parse_exec_args(json!({"command":secret,"foreground_wait_ms":secret})).unwrap_err(),
            "foreground_wait_ms",
        ),
        (
            parse_job_start_args(json!({"command":secret,"ready":{"port":secret}})).unwrap_err(),
            "ready.port",
        ),
    ] {
        assert!(
            error.contains(field) && error.contains("integer") && !error.contains(secret),
            "{error}"
        );
    }
}

#[test]
fn execution_error_follows_the_decoder_past_accepted_values_and_stops_at_page_keys() {
    let err = parse_exec_batch_args(json!({"commands":[
        {"command":"echo ok", "shell":{"bash":null}},
        {"command":"echo ok", "options":{"max_output_bytes":"PRIVATE"}}
    ]}))
    .unwrap_err();
    assert!(
        err.contains("commands[1].options.max_output_bytes"),
        "{err}"
    );
    assert!(!err.contains("PRIVATE"), "{err}");

    let err = parse_batch_page_args(json!({
        "result_cursor":"a".repeat(32), "commands":[{"cmd":"PRIVATE"}]
    }))
    .unwrap_err();
    assert!(err.contains("unknown field `commands`"), "{err}");
    assert!(
        !err.contains("did you mean") && !err.contains("PRIVATE"),
        "{err}"
    );
}

#[test]
fn job_errors_report_the_failing_field_without_echoing_values() {
    let marker = "PRIVATE_49271";
    for (tool, args, field, detail) in [
        (
            "log_read",
            json!({"log_id":"x", "options":{"tail_bytes":marker}}),
            "options.tail_bytes",
            "integer",
        ),
        (
            "job_wait",
            json!({"job_id":"x", "ready":{"port":marker}}),
            "ready.port",
            "integer",
        ),
        ("job_list", json!({"status":marker}), "status", "running"),
        (
            "job_kill",
            json!({"job_id":"x", "graceful_ms":marker}),
            "graceful_ms",
            "integer",
        ),
    ] {
        let err = parse_tool_canonical(tool, args).unwrap_err();
        assert!(
            err.contains(field) && err.contains(detail) && err.contains("got string"),
            "{err}"
        );
        assert!(!err.contains(marker), "{err}");
    }
    for tool in ["job_wait", "job_kill"] {
        let err =
            parse_tool_canonical(tool, json!({"job_ids":[marker, {"key":marker}]})).unwrap_err();
        assert!(
            err.contains("job_ids[1]: expected string (got object)"),
            "{err}"
        );
        assert!(!err.contains(marker), "{err}");
    }
}

#[test]
fn execution_key_hints_are_local_and_never_rename_arguments() {
    for (tool, args, field, target) in [
        ("exec", json!({"cmd":"true"}), "cmd", "command"),
        ("job_start", json!({"cmd":"true"}), "cmd", "command"),
        ("exec_batch", json!({"jobs":[]}), "jobs", "commands"),
        (
            "exec_batch",
            json!({"commands":[{"cmd":"true"}]}),
            "commands[0].cmd",
            "command",
        ),
    ] {
        let err = parse_tool_canonical(tool, args).unwrap_err();
        assert!(
            err.contains(field) && err.contains(&format!("did you mean '{target}'?")),
            "{err}"
        );
    }
    for args in [
        json!({"commands":[{"command":null,"cmd":"true"}]}),
        json!({"commands":[{"command":"true","options":{"cmd":false}}]}),
        json!({"commands":[{"jobs":[]}]}),
        json!({"commands":[],"jobs":[]}),
        json!({"result_cursor":"a".repeat(32),"jobs":[]}),
    ] {
        let err = parse_tool_canonical("exec_batch", args).unwrap_err();
        assert!(!err.contains("did you mean"), "{err}");
    }
}

#[test]
fn batch_string_item_reports_the_index_and_expected_shape() {
    let err = parse_exec_batch_args(json!({"commands": [
        {"command": "echo ok"},
        r#"{"command":"echo retry"}"#
    ]}))
    .unwrap_err();
    assert!(err.contains("commands[1] must be an object"), "{err}");
}
#[test]
fn job_wait_accepts_verify_compact_and_forwards_to_read_options() {
    let wait_def = tool_definition_by_name("job_wait").expect("job_wait schema");
    let vc_schema = &wait_def["inputSchema"]["properties"]["verify_compact"];
    assert_eq!(vc_schema["type"], "string");
    assert_eq!(vc_schema["enum"], json!(["always", "off", "on_fail"]));
    for name in ["always", "off", "on_fail"] {
        let req = parse_job_wait_args(json!({"job_id": "x", "verify_compact": name})).unwrap();
        assert_eq!(
            serde_json::to_value(req.options.verify_compact).unwrap(),
            name
        );
    }
    assert!(
        vc_schema["description"]
            .as_str()
            .is_some_and(|d| !d.is_empty())
    );

    let req_true = parse_job_wait_args(json!({
        "job_id": "job-vc",
        "verify_compact": true,
    }))
    .expect("job_wait verify_compact: true must parse");
    assert_eq!(
        req_true.options.verify_compact,
        Some(crate::exec::VerifyCompact::Always)
    );

    let req_false = parse_job_wait_args(json!({
        "job_id": "job-vc",
        "verify_compact": false,
    }))
    .expect("job_wait verify_compact: false must parse");
    assert_eq!(
        req_false.options.verify_compact,
        Some(crate::exec::VerifyCompact::Off)
    );

    let req_null = parse_job_wait_args(json!({
        "job_id": "job-vc",
        "verify_compact": null,
    }))
    .expect("job_wait verify_compact: null must parse as None");
    assert_eq!(req_null.options.verify_compact, None);

    assert!(
        parse_job_wait_args(json!({
            "job_id": "job-vc",
            "verify_compact": "true",
        }))
        .is_err()
    );

    let log_read_def = tool_definition_by_name("log_read").expect("log_read schema");
    let filter_desc = log_read_def["inputSchema"]["properties"]["options"]["properties"]
        ["filter_regex"]["description"]
        .as_str()
        .expect("log_read filter_regex description");
    assert!(
        filter_desc.contains("forward") && filter_desc.contains("tail_"),
        "expected forward/tail_* clarification in log_read filter_regex desc, got: {filter_desc}"
    );
}

#[test]
fn failure_context_accepts_only_encoding_as_a_read_option() {
    let def = tool_definition_by_name("log_read").unwrap();
    assert!(
        def["inputSchema"]["properties"]["failure_context"]["description"]
            .as_str()
            .unwrap()
            .contains("options.encoding")
    );
    for id in ["job_id", "log_id"] {
        for enc in ["auto", "utf-16le", "gb18030"] {
            let req = parse_log_read_args(json!({
                id: "target", "failure_context": true, "options": {"encoding": enc}
            }))
            .unwrap();
            assert!(req.failure_context);
            assert_eq!(req.options.encoding.unwrap().as_str(), enc);
        }
    }
    let omitted = parse_log_read_args(json!({"job_id":"target","failure_context":true})).unwrap();
    for options in [
        Value::Null,
        json!({}),
        json!({"encoding":null, "tail_bytes":null}),
    ] {
        let req = parse_log_read_args(
            json!({"job_id":"target","failure_context":true,"options":options}),
        )
        .unwrap();
        assert_eq!(req, omitted);
    }
    for extra in [
        json!({"tail_bytes": 1}),
        json!({"tail_lines": 1}),
        json!({"visible_offset_bytes": 0}),
        json!({"stderr_visible_offset_bytes": 0}),
        json!({"filter_regex": "error"}),
        json!({"context_lines": 0}),
        json!({"max_matches": 2}),
        json!({"case_sensitive": false}),
        json!({"strip_ansi": true}),
        json!({"verify_compact": "off"}),
        json!({"digest": false}),
        json!({"unknown": true}),
    ] {
        let mut options = extra;
        options["encoding"] = json!("gb18030");
        assert!(
            parse_log_read_args(json!({
                "log_id": "log-enc", "failure_context": true, "options": options
            }))
            .is_err(),
            "{options}"
        );
    }
    for extra in [
        json!({"stream": "both"}),
        json!({"offset_bytes": 0}),
        json!({"stderr_offset_bytes": 0}),
        json!({"include_output": false}),
        json!({"job_id": "second"}),
        json!({"options": {"encoding": "utf-16be"}}),
    ] {
        let mut args =
            json!({"log_id":"log-enc", "failure_context":true, "options":{"encoding":"auto"}});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(parse_log_read_args(args.clone()).is_err(), "{args}");
    }
}

#[test]
fn log_read_schema_and_parser_accept_encoding_override() {
    use crate::output::StreamEncoding;

    let def = tool_definition_by_name("log_read").expect("log_read schema");
    let enc_schema = &def["inputSchema"]["properties"]["options"]["properties"]["encoding"];
    assert_eq!(enc_schema["enum"], json!(["auto", "utf-16le", "gb18030"]));

    for (raw, expected) in [
        ("auto", StreamEncoding::Auto),
        ("utf-16le", StreamEncoding::Utf16Le),
        ("gb18030", StreamEncoding::Gb18030),
    ] {
        let parsed = parse_log_read_args(json!({
            "log_id": "log-enc",
            "options": { "encoding": raw },
        }))
        .expect("valid encoding must parse");
        assert_eq!(parsed.options.encoding, Some(expected));
    }

    let null_enc = parse_log_read_args(json!({
        "log_id": "log-enc",
        "options": { "encoding": null },
    }))
    .expect("null encoding must parse as None");
    assert_eq!(null_enc.options.encoding, None);

    assert!(
        parse_log_read_args(json!({
            "log_id": "log-enc",
            "options": { "encoding": "utf-8", "unknown_field": true },
        }))
        .is_err()
    );
}

#[test]
fn v4_rejects_v3_legacy_keys_and_retired_text_readiness() {
    let err_enc = parse_exec_args(json!({
        "command": "echo hi",
        "options": { "output_encoding": "auto" }
    }))
    .unwrap_err();
    assert!(err_enc.contains("did you mean 'encoding'?"), "{err_enc}");

    let batch_err = parse_exec_batch_args(json!({
        "commands": [
            { "command": "echo case_insensitive" },
            { "command": "echo hi", "options": { "output_encoding": null } }
        ]
    }))
    .unwrap_err();
    assert_eq!(batch_err, err_enc);

    let err_ci_opt = parse_log_read_args(json!({
        "log_id": "log-1",
        "options": { "case_insensitive": true }
    }))
    .unwrap_err();
    assert!(
        err_ci_opt.contains("did you mean 'case_sensitive'?"),
        "{err_ci_opt}"
    );
    assert!(err_ci_opt.contains("Invert the boolean"), "{err_ci_opt}");

    for field in ["case_insensitive", "output_encoding"] {
        let err = parse_job_start_args(json!({
            "command": "echo hi", "ready": { "port": 8080, field: true }
        }))
        .unwrap_err();
        assert!(
            err.contains("ready.port") && !err.contains("did you mean"),
            "{err}"
        );
    }

    assert!(
        parse_job_wait_args(json!({
            "job_id": "job-1",
            "ready": { "text": "Ready" }
        }))
        .is_err()
    );
    assert!(
        parse_job_wait_args(json!({
            "job_id": "job-1",
            "ready": { "abort_on_error": true }
        }))
        .is_err()
    );

    let started = parse_job_start_args(json!({
        "command": "echo hi",
        "ready": { "port": 8080 }
    }))
    .expect("job_start ready default");
    assert_eq!(started.ready.unwrap().spec.port, Some(8080));

    let started_null = parse_job_start_args(json!({
        "command": "echo hi",
        "ready": { "port": null }
    }))
    .expect("job_start ready null port");
    assert_eq!(started_null.ready.unwrap().spec.port, None);

    let waited_false = parse_job_wait_args(json!({
        "job_id": "job-1",
        "ready": { "port": 9090 }
    }))
    .expect("job_wait ready port");
    assert_eq!(waited_false.ready.unwrap().port, Some(9090));
}

#[test]
fn job_wait_schema_and_parser_expose_incremental_cursors_and_shell_default_clarification() {
    let wait_def = tool_definition_by_name("job_wait").expect("job_wait schema");
    let props = &wait_def["inputSchema"]["properties"];
    assert_eq!(props["offset_bytes"]["type"], json!("integer"));
    assert_eq!(props["stderr_offset_bytes"]["type"], json!("integer"));

    let parsed = parse_job_wait_args(json!({
        "job_id": "job-cur",
        "offset_bytes": 128,
        "stderr_offset_bytes": 64,
    }))
    .expect("job_wait cursors must parse");
    assert_eq!(parsed.offset_bytes, Some(128));
    assert_eq!(parsed.stderr_offset_bytes, Some(64));

    assert!(parse_job_wait_args(json!({ "job_id": "job-cur", "offset_bytes": -1 })).is_err());

    for tool_name in ["exec", "exec_batch", "job_start"] {
        let def = tool_definition_by_name(tool_name).expect("tool schema");
        let desc = def["inputSchema"]["properties"]["shell"]["description"]
            .as_str()
            .expect("shell description");
        assert!(
            desc.contains("bash (default)"),
            "{tool_name}.shell description must clarify bash default, got: {desc}"
        );
    }
}
