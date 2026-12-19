use super::*;
use crate::session::validate::ExecuteRequest;
use proptest::prelude::*;
use std::future::Future;
use std::task::{Context, Poll, Waker};

fn cmd_item(
    id: Option<&str>,
    after: Option<Vec<&str>>,
    after_any: Option<Vec<&str>>,
) -> BatchCommandItem {
    BatchCommandItem {
        id: id.map(str::to_string),
        command: "echo ok".to_string(),
        after: after.map(|v| v.into_iter().map(str::to_string).collect()),
        after_any: after_any.map(|v| v.into_iter().map(str::to_string).collect()),
        ..BatchCommandItem::default()
    }
}

fn prep_item(id: Option<&str>, after: Vec<usize>, after_any: Vec<usize>) -> PreparedBatchItem {
    PreparedBatchItem {
        id: id.map(str::to_string),
        name: None,
        mutex: None,
        request: ExecuteRequest::default(),
        reserve_output_bytes: None,
        filter: None,
        after,
        after_any,
        capture_stdout: true,
        inputs: vec![],
        input_refs: InputRefs::default(),
        finally: false,
        raw_file: false,
    }
}

#[test]
fn validates_dag_ids_references_disjointness_and_cycles() {
    // 1. Invalid ID characters & length
    assert!(validate_dag_graph(&[cmd_item(Some("1bad"), None, None)]).is_err());
    assert!(validate_dag_graph(&[cmd_item(Some("bad-dash"), None, None)]).is_err());
    assert!(validate_dag_graph(&[cmd_item(Some(""), None, None)]).is_err());
    assert!(validate_dag_graph(&[cmd_item(Some(&"a".repeat(33)), None, None)]).is_err());
    assert!(validate_dag_graph(&[cmd_item(Some(&"_ok_32_".repeat(4)), None, None)]).is_ok());

    // 2. Case-insensitive duplicate ID
    let dup = vec![
        cmd_item(Some("Build"), None, None),
        cmd_item(Some("build"), None, None),
    ];
    assert!(
        validate_dag_graph(&dup)
            .unwrap_err()
            .contains("duplicate id")
    );

    // 3. Unknown dep & case-mismatch dep
    let unknown = vec![cmd_item(Some("b"), Some(vec!["missing"]), None)];
    assert!(
        validate_dag_graph(&unknown)
            .unwrap_err()
            .contains("unknown id")
    );
    let mismatch = vec![
        cmd_item(Some("StepA"), None, None),
        cmd_item(Some("b"), Some(vec!["stepa"]), None),
    ];
    assert!(
        validate_dag_graph(&mismatch)
            .unwrap_err()
            .contains("case mismatch")
    );

    // 4. Self-dependency, empty arrays, and overlap between after & after_any
    let self_dep = vec![cmd_item(Some("a"), Some(vec!["a"]), None)];
    assert!(
        validate_dag_graph(&self_dep)
            .unwrap_err()
            .contains("itself")
    );

    let empty_after = vec![cmd_item(Some("a"), Some(vec![]), None)];
    assert!(validate_dag_graph(&empty_after).is_err());

    let overlap = vec![
        cmd_item(Some("a"), None, None),
        cmd_item(Some("b"), Some(vec!["a"]), Some(vec!["a"])),
    ];
    assert!(
        validate_dag_graph(&overlap)
            .unwrap_err()
            .contains("both after and after_any")
    );

    // 5. 2-node and 3-node cycles
    let cyc2 = vec![
        cmd_item(Some("a"), Some(vec!["b"]), None),
        cmd_item(Some("b"), None, Some(vec!["a"])),
    ];
    assert!(validate_dag_graph(&cyc2).unwrap_err().contains("cycle"));

    let cyc3 = vec![
        cmd_item(Some("a"), Some(vec!["c"]), None),
        cmd_item(Some("b"), Some(vec!["a"]), None),
        cmd_item(Some("c"), Some(vec!["b"]), None),
    ];
    let cyc_err = validate_dag_graph(&cyc3).unwrap_err();
    assert!(cyc_err.contains("cycle") && cyc_err.contains("a"));

    let diamond = vec![
        cmd_item(Some("a"), None, None),
        cmd_item(Some("b"), Some(vec!["a", "a"]), None),
        cmd_item(Some("c"), None, Some(vec!["a"])),
        cmd_item(Some("d"), Some(vec!["b", "c"]), None),
    ];
    let val = validate_dag_graph(&diamond).unwrap();
    assert_eq!(val.after[1], vec![0]);
    assert_eq!(val.after_any[2], vec![0]);
    assert_eq!(val.after[3], vec![1, 2]);
    assert!(val.inputs.iter().all(Vec::is_empty));
}

fn poll_ready(scheduler: &DagScheduler) -> Poll<Option<(usize, Option<DagSkip>)>> {
    std::pin::pin!(scheduler.pop_ready())
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn mutex_schedules_ready_peers_without_imposing_dependency_order() {
    let req = serde_json::from_value(serde_json::json!({"commands":[
        {"command":"echo dependent", "mutex":"build", "after_any":["late"]},
        {"command":"echo first", "mutex":"BUILD"},
        {"command":"echo second", "mutex":"build", "id":"late"},
        {"command":"echo other", "mutex":"tests"},
        {"command":"echo free"},
        {"command":"echo cleanup", "mutex":"build", "finally":true}
    ]}))
    .unwrap();
    let items = crate::session::prepare_batch_items(&req).unwrap();
    let scheduler = DagScheduler::from_prepared(items.into());
    let poll = || poll_ready(&scheduler);
    for idx in [1, 3, 4] {
        assert_eq!(poll(), Poll::Ready(Some((idx, None))));
    }
    assert_eq!(poll(), Poll::Pending);
    scheduler.finish_node(1, DagOutcome::Failed, None);
    assert_eq!(poll(), Poll::Ready(Some((2, None))));
    scheduler.finish_node(2, DagOutcome::HandedOff, None);
    assert_eq!(
        poll(),
        Poll::Ready(Some((0, Some(DagSkip::WaitingUpstream))))
    );
    scheduler.finish_node(0, DagOutcome::Deferred, None);
    scheduler.finish_node(3, DagOutcome::Succeeded, None);
    scheduler.finish_node(4, DagOutcome::Succeeded, None);
    assert_eq!(
        poll(),
        Poll::Ready(Some((5, Some(DagSkip::WaitingUpstream))))
    );
    scheduler.finish_node(5, DagOutcome::Deferred, None);
    assert_eq!(poll(), Poll::Ready(None));
}

#[test]
fn deferred_node_neither_claims_nor_releases_another_nodes_mutex() {
    let req = serde_json::from_value(serde_json::json!({"commands":[
        {"command":"echo source", "id":"src"},
        {"command":"echo owner", "mutex":"m"},
        {"command":"echo skipped", "mutex":"m", "after":["src"]},
        {"command":"echo peer", "mutex":"m", "id":"peer"},
        {"command":"echo downstream", "after_any":["peer"]}
    ]}))
    .unwrap();
    let items = crate::session::prepare_batch_items(&req).unwrap();
    let scheduler = DagScheduler::from_prepared(items.into());
    let poll = || poll_ready(&scheduler);
    assert_eq!(poll(), Poll::Ready(Some((0, None))));
    assert_eq!(poll(), Poll::Ready(Some((1, None))));
    scheduler.finish_node(0, DagOutcome::HandedOff, None);
    assert_eq!(
        poll(),
        Poll::Ready(Some((2, Some(DagSkip::WaitingUpstream))))
    );
    scheduler.finish_node(2, DagOutcome::Deferred, None);
    assert_eq!(poll(), Poll::Pending);
    scheduler.finish_node(1, DagOutcome::HandedOff, None);
    assert_eq!(poll(), Poll::Ready(Some((3, Some(DagSkip::WaitingMutex)))));
    scheduler.finish_node(3, DagOutcome::Deferred, None);
    assert_eq!(
        poll(),
        Poll::Ready(Some((4, Some(DagSkip::WaitingUpstream))))
    );
    scheduler.finish_node(4, DagOutcome::Deferred, None);
    assert_eq!(poll(), Poll::Ready(None));
}

proptest! {
    #[test]
    fn dag_scheduler_matches_settlement_model(
        nodes in prop::collection::vec(
            (prop::collection::vec(0..3u8, 12), 0..4u8, any::<usize>()), 1..=12
        )
    ) {
        let items: Arc<[_]> = nodes.iter().enumerate().map(|(idx, (edges, _, _))| {
            let mut after = Vec::new();
            let mut after_any = Vec::new();
            for (parent, edge) in edges.iter().take(idx).enumerate() {
                match edge {
                    1 => after.push(parent),
                    2 => after_any.push(parent),
                    _ => {}
                }
            }
            prep_item(None, after, after_any)
        }).collect();
        let scheduler = DagScheduler::from_prepared(Arc::clone(&items));
        let poll_ready = || poll_ready(&scheduler);
        let mut settled = vec![None; nodes.len()];
        let mut started = vec![false; nodes.len()];
        let mut running = Vec::new();
        for (_, _, next) in &nodes {
            let mut expected: std::collections::BTreeSet<_> = (0..nodes.len()).filter(|&idx| {
                !started[idx] && items[idx].after.iter().chain(&items[idx].after_any)
                    .all(|&p| settled[p].is_some())
            }).collect();
            while !expected.is_empty() {
                let Poll::Ready(Some((idx, skip))) = poll_ready() else {
                    return Err(proptest::test_runner::TestCaseError::fail("ready node not scheduled"));
                };
                prop_assert!(expected.remove(&idx));
                let failed = items[idx].after.iter().any(|&p| {
                    matches!(settled[p], Some(DagOutcome::Failed | DagOutcome::NotStarted))
                });
                let waiting = items[idx].after.iter().chain(&items[idx].after_any).any(|&p| {
                    matches!(settled[p], Some(DagOutcome::HandedOff | DagOutcome::Deferred))
                });
                let expected_skip = if failed {
                    Some(DagSkip::DependencyFailed)
                } else if waiting {
                    Some(DagSkip::WaitingUpstream)
                } else {
                    None
                };
                prop_assert_eq!(skip, expected_skip);
                started[idx] = true;
                running.push((idx, expected_skip));
            }
            prop_assert!(poll_ready().is_pending());
            prop_assert!(!running.is_empty());
            let (idx, skip) = running.swap_remove(*next % running.len());
            let outcome = if skip == Some(DagSkip::WaitingUpstream) {
                DagOutcome::Deferred
            } else if skip.is_some() {
                DagOutcome::NotStarted
            } else {
                match nodes[idx].1 {
                    0 => DagOutcome::Succeeded,
                    1 => DagOutcome::Failed,
                    2 => DagOutcome::HandedOff,
                    _ => DagOutcome::NotStarted,
                }
            };
            settled[idx] = Some(outcome);
            scheduler.finish_node(idx, outcome, None);
        }
        prop_assert_eq!(poll_ready(), Poll::Ready(None));
    }
}

fn text_outputs(
    items: &[PreparedBatchItem],
    texts: &[String],
    spill: &Arc<Mutex<DagTempDir>>,
) -> Vec<Option<Result<DagNodeOutput, String>>> {
    items
        .iter()
        .zip(texts)
        .enumerate()
        .map(|(node_idx, (item, text))| {
            let ch = OutputChannel::new(Default::default(), true);
            ch.push(text.as_bytes());
            ch.finish();
            let capture = DagCapture {
                node_idx,
                id: item.id.clone().unwrap(),
                raw_file: item.raw_file,
                spill: Arc::clone(spill),
            };
            Some(capture.capture(&ch, &ExecOptions::default()))
        })
        .collect()
}

#[test]
fn materialize_dep_env_honors_inline_spill_total_cap_nul_strip_and_drop_cleanup() {
    let items =
        ["small", "mid", "big", "overflow", "extra"].map(|id| prep_item(Some(id), vec![], vec![]));
    let dir = {
        let spill = Arc::default();
        let outputs = text_outputs(
            &items,
            &[
                "hi\0there\r\n".into(),
                "m".repeat(5_000),
                "b".repeat(17_000),
                "o".repeat(16_000),
                "e".repeat(4000),
            ],
            &spill,
        );
        let env =
            materialize_dep_env(&[0, 1, 2, 3, 4], &outputs, &items, &mut spill.lock()).unwrap();
        let env: HashMap<_, _> = env.into_iter().collect();
        assert_eq!(env["OUT_small"], "hithere");
        assert!(!env.contains_key("FILE_small"));
        assert_eq!(env["OUT_mid"].len(), 5000);
        assert_eq!(std::fs::read(&env["FILE_mid"]).unwrap().len(), 5000);
        assert!(!env.contains_key("OUT_big"));
        assert_eq!(std::fs::read(&env["FILE_big"]).unwrap().len(), 17000);
        assert_eq!(env["OUT_overflow"].len(), 16000);
        assert!(!env.contains_key("OUT_extra"));
        assert_eq!(std::fs::read(&env["FILE_extra"]).unwrap().len(), 4000);
        spill.lock().dir_path().unwrap().to_owned()
    };
    assert!(!dir.exists(), "batch spill directory should be cleaned up");
}

#[test]
fn dag_capture_rejects_incomplete_retention_only_for_data_edges() {
    use crate::output::ChannelConfig;
    let ch = OutputChannel::with_config(ChannelConfig {
        memory_cap: 4,
        spill_cap: 0,
        ..Default::default()
    });
    ch.push(b"0123456789");
    ch.finish();
    for raw_file in [false, true] {
        let mut producer = cmd_item(Some("src"), None, None);
        producer.raw_file = Some(raw_file);
        let request = crate::session::batch::BatchRequest {
            commands: vec![
                producer,
                BatchCommandItem {
                    inputs: Some(vec!["src".to_owned()]),
                    ..cmd_item(None, Some(vec!["src"]), None)
                },
                BatchCommandItem {
                    command: "cat \"$FILE_src\"".to_owned(),
                    ..cmd_item(None, None, Some(vec!["src"]))
                },
                cmd_item(None, None, Some(vec!["src"])),
                cmd_item(None, Some(vec!["src"]), None),
            ],
            ..Default::default()
        };
        let items = crate::session::prepare_batch_items(&request).unwrap();
        let scheduler = DagScheduler::from_prepared(Arc::from(items));
        let out = scheduler
            .capture_for(0)
            .unwrap()
            .capture(&ch, &ExecOptions::default());
        scheduler.finish_node(0, DagOutcome::Succeeded, Some(out));
        for idx in [1, 2] {
            let err = scheduler.build_dep_env(idx).unwrap_err();
            assert!(
                err.contains("dependency 'src'") && err.contains("4 of 10 bytes"),
                "{err}"
            );
        }
        for idx in [3, 4] {
            assert!(scheduler.build_dep_env(idx).unwrap().is_empty());
        }
        assert!(scheduler.spill.lock().dir_path().is_none());
    }
}

#[test]
fn batch_unbound_reads_warn_without_injecting_implicit_dependencies() {
    let req = serde_json::from_value(serde_json::json!({
        "commands": [
            {"id":"src", "command":"echo src"},
            {"command":"echo ${OUT_src}"},
            {"command":"$env:FILE_src", "shell":"pwsh"},
            {"command":"import os; print(os.environ['OUT_src'])", "shell":"python"},
            {"command":"echo $OUT_src", "inputs":[]},
            {"command":"echo '$OUT_src'"},
            {"command":"echo $OUT_src_suffix"},
            {"command":"echo OUT_src"},
            {"command":"echo $OUT_src", "after":["src"]},
            {"command":"echo $OUT_SRC", "after":["src"]},
            {"command":"echo ${OUT_src}", "finally":true},
            {"program":"reader.exe", "args":["process.env.FILE_src"]},
            {"command":"echo $OUT_src", "shell":"pwsh", "inputs":["src"]},
            {"command":"echo $env:OUT_src", "shell":"bash", "inputs":["src"]}
        ]
    }))
    .unwrap();
    let items = crate::session::prepare_batch_items(&req).unwrap();
    assert_eq!(items[8].inputs, [0]);
    assert_eq!(items[9].inputs, [0]);
    let scheduler = DagScheduler::from_prepared(Arc::from(items));
    for index in [1, 2, 3, 10, 11] {
        assert!(scheduler.items[index].inputs.is_empty());
        let note = scheduler.input_warning(index, &[]).unwrap();
        assert!(
            note.contains("inputs") && note.contains("src"),
            "{index} {note}"
        );
    }
    for index in [4, 5, 6, 7] {
        assert!(scheduler.input_warning(index, &[]).is_none(), "{index}");
    }
    assert!(
        scheduler
            .input_warning(9, &[])
            .unwrap()
            .contains("case-sensitive")
    );
    assert!(
        scheduler
            .input_warning(12, &[])
            .unwrap()
            .contains("$env:OUT_src")
    );
    assert!(
        scheduler
            .input_warning(13, &[])
            .unwrap()
            .contains("$OUT_src")
    );
}

#[test]
fn batch_diagnostics_follow_actual_input_channels_and_never_expose_values() {
    let request = serde_json::from_value(serde_json::json!({
        "commands": [
            {"id":"big", "command":"true"},
            {"id":"medium", "command":"true"},
            {"id":"extra", "command":"true"},
            {"id":"nul", "command":"true"},
            {"command":"echo $OUT_big", "after":["big"]},
            {"command":"echo $OUT_medium $OUT_extra", "inputs":["medium","extra"]},
            {"command":"echo $OUT_extra", "inputs":["extra"]},
            {"command":"echo $FILE_nul", "after":["nul"]},
            {"command":"echo $OUT_nul", "after":["nul"]},
            {"command":"cat \"$FILE_big\"", "after":["big"]},
            {"command":"echo ${OUT_big:-$FILE_big}", "after":["big"]}
        ]
    }))
    .unwrap();
    let items = crate::session::prepare_batch_items(&request).unwrap();
    let scheduler = DagScheduler::from_prepared(Arc::from(items));
    let inputs = text_outputs(
        &scheduler.items[..4],
        &[
            "x".repeat(DAG_OUT_ENV_MAX_BYTES + 1),
            "y".repeat(DAG_OUT_ENV_MAX_BYTES),
            "z".repeat(DAG_TOTAL_OUT_ENV_CAP_BYTES - DAG_OUT_ENV_MAX_BYTES + 1),
            "super\0secret\r\n".to_owned(),
        ],
        &scheduler.spill,
    );
    for (idx, output) in inputs.into_iter().enumerate() {
        scheduler.finish_node(idx, DagOutcome::Succeeded, output);
    }
    let diagnostic = |index| {
        let env = scheduler.build_dep_env(index).unwrap();
        scheduler.input_warning(index, &env)
    };
    for (index, key, suggestion) in [
        (4, "OUT_big", "FILE_big"),
        (5, "OUT_extra", "24576 bytes total"),
        (7, "FILE_nul", "raw_file"),
        (8, "OUT_nul", "NUL"),
    ] {
        let note = diagnostic(index).unwrap();
        assert!(note.contains(key) && note.contains(suggestion), "{note}");
        assert!(!note.contains("secret"));
    }
    for index in [6, 9, 10] {
        assert!(diagnostic(index).is_none(), "{index}");
    }
}

#[test]
fn dag_decoding_warnings_distinguish_raw_files_from_decoded_text() {
    use crate::output::StreamEncoding;
    for raw_file in [false, true] {
        let request = serde_json::from_value(serde_json::json!({
            "commands":[
                {"id":"x", "command":"true", "raw_file":raw_file},
                {"command":"echo $OUT_x", "inputs":["x"]},
                {"command":"cat \"$FILE_x\"", "inputs":["x"]},
                {"command":"reader", "inputs":["x"]}
            ]
        }))
        .unwrap();
        let items = crate::session::prepare_batch_items(&request).unwrap();
        for (raw, encoding, loss) in [
            (b"A\0B".to_vec(), StreamEncoding::Utf16Le, true),
            (b"X\xffY".to_vec(), StreamEncoding::Gb18030, true),
            (
                "X\u{fffd}Y".as_bytes().to_vec(),
                StreamEncoding::Auto,
                false,
            ),
            (
                [b"B\0".repeat(5000), b"C".to_vec()].concat(),
                StreamEncoding::Utf16Le,
                true,
            ),
        ] {
            let scheduler = DagScheduler::from_prepared(Arc::from(items.clone()));
            let channel = OutputChannel::new(Default::default(), true);
            channel.push(&raw);
            channel.finish();
            let opts = ExecOptions {
                encoding: Some(encoding),
                ..Default::default()
            };
            let output = scheduler.capture_for(0).unwrap().capture(&channel, &opts);
            scheduler.finish_node(0, DagOutcome::Succeeded, Some(output));
            for idx in [1, 2, 3] {
                let env = scheduler.build_dep_env(idx).unwrap();
                let warning = scheduler.input_warning(idx, &env);
                if idx == 2 && raw_file {
                    assert!(warning.is_none());
                    let path = &env.iter().find(|(key, _)| key == "FILE_x").unwrap().1;
                    assert_eq!(std::fs::read(path).unwrap(), raw);
                } else if idx == 2 && !env.iter().any(|(key, _)| key == "FILE_x") {
                    assert!(warning.unwrap().contains("raw_file:true"));
                } else if loss {
                    let message = warning.expect("decoding loss must be disclosed");
                    assert!(
                        message.contains("decoding") && message.contains("FILE_x"),
                        "{message}"
                    );
                    assert_eq!(message.contains("raw_file:true"), !raw_file);
                } else {
                    assert!(warning.is_none(), "{warning:?}");
                }
            }
        }
    }
}

#[test]
fn batch_input_pairs_cannot_inherit_a_stale_alternative_channel() {
    let pairs = |keys: &[&str]| {
        keys.iter()
            .map(|k| (k.to_string(), "value".to_owned()))
            .collect::<Vec<_>>()
    };
    let parent = pairs(&[
        "OUT_source",
        "file_SOURCE",
        "FILE_other",
        "out_other",
        "OUT_distinct",
        "TEMP",
    ]);
    assert_eq!(inherited_env(&parent, &[]), parent);
    let extra = pairs(&["FILE_Source", "OUT_other"]);
    let filtered = inherited_env(&parent, &extra);
    assert_eq!(filtered, pairs(&["OUT_distinct", "TEMP"]));
}

#[test]
fn validates_data_and_cleanup_edges_before_dispatch() {
    let request = |commands| {
        let request = serde_json::from_value(serde_json::json!({"commands":commands})).unwrap();
        crate::session::prepare_batch_items(&request)
    };
    for commands in [
        serde_json::json!([{"command":"true","inputs":["absent"]}]),
        serde_json::json!([{"command":"true","finally":true}]),
        serde_json::json!([{"id":"one","command":"true","inputs":["two"]}, {"id":"two","command":"true","after":["one"]}]),
        serde_json::json!([{"id":"one","command":"true","finally":true}, {"command":"true","after_any":["one"]}]),
        serde_json::json!([{"id":"one","command":"true"}, {"command":"true","finally":true,"after":["one"]}]),
    ] {
        assert!(request(commands).is_err());
    }
    let items = request(serde_json::json!([
        {"command":"true","finally":true},
        {"id":"one","command":"true"},
        {"command":"echo $OUT_one", "inputs":[], "after_any":["one"]}
    ]))
    .unwrap();
    assert_eq!(items[0].after_any, [1, 2]);
    assert!(!items[1].capture_stdout);
    assert!(items[2].inputs.is_empty());
}

#[test]
fn deserializes_null_dag_fields_identically_to_omitted() {
    use crate::session::batch::BatchRequest;
    let req: BatchRequest = serde_json::from_value(serde_json::json!({
        "commands": [
            {
                "id": null,
                "name": null,
                "command": "echo ok",
                "after": null,
                "after_any": null
            }
        ]
    }))
    .expect("null DAG fields must deserialize cleanly");
    assert_eq!(req.commands[0].id, None);
    assert_eq!(req.commands[0].after, None);
    assert_eq!(req.commands[0].after_any, None);
}

#[test]
fn after_any_only_unknown_case_mismatch_empty_and_self_deps_error() {
    let unknown_any = vec![cmd_item(Some("b"), None, Some(vec!["missing_any"]))];
    let err_unknown = validate_dag_graph(&unknown_any).unwrap_err();
    assert!(
        err_unknown.contains("after_any")
            && err_unknown.contains("unknown id")
            && err_unknown.contains("missing_any"),
        "unexpected error: {err_unknown}"
    );

    let after_any_without_id = vec![cmd_item(None, None, Some(vec!["missing_only_any"]))];
    let err_no_id = validate_dag_graph(&after_any_without_id).unwrap_err();
    assert!(
        err_no_id.contains("after_any") && err_no_id.contains("missing_only_any"),
        "after_any without id/after must still validate DAG: {err_no_id}"
    );

    let mismatch_any = vec![
        cmd_item(Some("StepA"), None, None),
        cmd_item(Some("b"), None, Some(vec!["stepa"])),
    ];
    let err_mismatch = validate_dag_graph(&mismatch_any).unwrap_err();
    assert!(
        err_mismatch.contains("after_any") && err_mismatch.contains("case mismatch"),
        "unexpected error: {err_mismatch}"
    );

    let empty_any = vec![cmd_item(Some("b"), None, Some(vec![]))];
    let err_empty = validate_dag_graph(&empty_any).unwrap_err();
    assert!(
        err_empty.contains("after_any"),
        "unexpected error: {err_empty}"
    );

    let self_any = vec![cmd_item(Some("b"), None, Some(vec!["b"]))];
    let err_self = validate_dag_graph(&self_any).unwrap_err();
    assert!(err_self.contains("itself"), "unexpected error: {err_self}");
}

#[test]
fn validate_dag_graph_rejects_raw_file_without_id_or_downstream_dependents() {
    let mut no_id = cmd_item(None, None, None);
    no_id.raw_file = Some(true);
    let err_no_id = validate_dag_graph(&[no_id]).unwrap_err();
    assert!(
        err_no_id.contains("raw_file") && err_no_id.contains("'id'"),
        "unexpected error: {err_no_id}"
    );

    let mut no_deps = cmd_item(Some("producer"), None, None);
    no_deps.raw_file = Some(true);
    let err_no_deps = validate_dag_graph(&[no_deps, cmd_item(None, None, None)]).unwrap_err();
    assert!(
        err_no_deps.contains("raw_file") && err_no_deps.contains("producer"),
        "unexpected error: {err_no_deps}"
    );

    let mut with_after = cmd_item(Some("producer"), None, None);
    with_after.raw_file = Some(true);
    assert!(
        validate_dag_graph(&[
            with_after.clone(),
            cmd_item(None, Some(vec!["producer"]), None)
        ])
        .is_ok()
    );
    assert!(
        validate_dag_graph(&[with_after, cmd_item(None, None, Some(vec!["producer"]))]).is_ok()
    );
}

#[test]
fn cycle_detection_error_names_exact_cycle_nodes_and_excludes_acyclic_root() {
    let graph = vec![
        cmd_item(Some("clean_root"), None, None),
        cmd_item(Some("cyc_a"), Some(vec!["clean_root", "cyc_c"]), None),
        cmd_item(Some("cyc_b"), Some(vec!["cyc_a"]), None),
        cmd_item(Some("cyc_c"), None, Some(vec!["cyc_b"])),
    ];
    let err = validate_dag_graph(&graph).unwrap_err();
    assert!(err.contains("cycle"), "unexpected error: {err}");
    for node in ["cyc_a", "cyc_b", "cyc_c"] {
        assert!(
            err.contains(node),
            "cycle error must name cycle member '{node}': {err}"
        );
    }
    assert!(
        !err.contains("clean_root"),
        "cycle error must not blame acyclic root 'clean_root': {err}"
    );
}

#[test]
fn materialize_dep_env_enforces_exact_4096_vs_4097_spill_boundary() {
    let items = [prep_item(Some("source"), vec![], vec![])];
    for len in [4096, 4097] {
        let spill = Arc::default();
        let outputs = text_outputs(&items, &["a".repeat(len)], &spill);
        let env = materialize_dep_env(&[0], &outputs, &items, &mut spill.lock()).unwrap();
        let env: HashMap<_, _> = env.into_iter().collect();
        assert_eq!(env["OUT_source"].len(), len);
        assert_eq!(env.contains_key("FILE_source"), len > 4096);
        assert_eq!(spill.lock().dir_path().is_some(), len > 4096);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn validate_dag_graph_preserves_topological_order_on_random_dags_and_rejects_cycles(
        edge_modes in proptest::collection::vec(proptest::collection::vec(0u8..=3, 10), 10),
        node_count in 2usize..=10,
        cycle_start in 0usize..8,
        use_after_any_backedge in any::<bool>(),
    ) {
        // 1. Random forward-only edges (u < v) are guaranteed acyclic and topologically sortable.
        let mut dag_items = Vec::with_capacity(node_count);
        for (v, row) in edge_modes.iter().take(node_count).enumerate() {
            let mut after = Vec::new();
            let mut after_any = Vec::new();
            for (u, &mode) in row.iter().take(v).enumerate() {
                match mode {
                    1 => after.push(format!("n_{u}")),
                    2 => after_any.push(format!("n_{u}")),
                    _ => {}
                }
            }
            dag_items.push(BatchCommandItem {
                id: Some(format!("n_{v}")),
                command: "echo ok".to_string(),
                after: (!after.is_empty()).then_some(after),
                after_any: (!after_any.is_empty()).then_some(after_any),
                ..BatchCommandItem::default()
            });
        }
        let validated = validate_dag_graph(&dag_items).expect("forward-only graph must validate");
        let mut in_deg = vec![0usize; node_count];
        let mut adj = vec![Vec::new(); node_count];
        for v in 0..node_count {
            for &u in validated.after[v].iter().chain(validated.after_any[v].iter()) {
                prop_assert!(u < v);
                prop_assert!(validated.inputs[v].is_empty());
                in_deg[v] += 1;
                adj[u].push(v);
            }
        }
        let mut q: VecDeque<usize> = (0..node_count).filter(|&i| in_deg[i] == 0).collect();
        let mut visited = 0usize;
        while let Some(u) = q.pop_front() {
            visited += 1;
            for &v in &adj[u] {
                in_deg[v] -= 1;
                if in_deg[v] == 0 {
                    q.push_back(v);
                }
            }
        }
        prop_assert_eq!(visited, node_count);

        // 2. Adding a back-edge across `cstart..node_count` produces a cycle error naming cycle nodes.
        let cstart = cycle_start.min(node_count - 2);
        let mut cyc_items = (0..node_count)
            .map(|i| cmd_item(Some(&format!("n_{i}")), None, None))
            .collect::<Vec<_>>();
        for (i, item) in cyc_items
            .iter_mut()
            .enumerate()
            .take(node_count)
            .skip(cstart + 1)
        {
            item.after = Some(vec![format!("n_{}", i - 1)]);
        }
        let back_ref = vec![format!("n_{}", node_count - 1)];
        if use_after_any_backedge {
            cyc_items[cstart].after_any = Some(back_ref);
        } else {
            cyc_items[cstart].after = Some(back_ref);
        }
        let err = validate_dag_graph(&cyc_items).unwrap_err();
        prop_assert!(err.contains("cycle"), "missing cycle keyword: {err}");
        for i in cstart..node_count {
            prop_assert!(
                err.contains(&format!("n_{i}")),
                "cycle error missing n_{i}: {err}"
            );
        }
        for i in 0..cstart {
            prop_assert!(
                !err.contains(&format!("n_{i}")),
                "cycle error unexpectedly named acyclic node n_{i}: {err}"
            );
        }
    }

    #[test]
    fn materialize_dep_env_conserves_4096_byte_spill_boundary(
        len in prop_oneof![
            4_095usize..=4_098,
            16_383usize..=16_386,
            0usize..=20_000,
        ]
    ) {
        let items = vec![prep_item(Some("p"), vec![], vec![])];
        let spill = Arc::default();
        let outputs = text_outputs(&items, &["x".repeat(len)], &spill);
        let env: HashMap<String, String> =
            materialize_dep_env(&[0], &outputs, &items, &mut spill.lock())
                .expect("materialize_dep_env")
                .into_iter()
                .collect();

        if len <= DAG_FILE_SPILL_THRESHOLD_BYTES {
            prop_assert!(!env.contains_key("FILE_p"));
            prop_assert!(spill.lock().dir_path().is_none());
        } else {
            let file_path = PathBuf::from(env.get("FILE_p").expect("FILE_p must exist > 4096 B"));
            prop_assert_eq!(std::fs::read(&file_path).unwrap().len(), len);
        }
        if len <= DAG_OUT_ENV_MAX_BYTES {
            prop_assert_eq!(env.get("OUT_p").map(String::len), Some(len));
        } else {
            prop_assert!(!env.contains_key("OUT_p"));
        }
    }
}

#[test]
fn raw_file_rejects_order_only_downstream_without_data_edge() {
    let mut producer = cmd_item(Some("src"), None, None);
    producer.raw_file = Some(true);
    let consumer = BatchCommandItem {
        inputs: Some(vec![]),
        ..cmd_item(None, Some(vec!["src"]), None)
    };
    let err = validate_dag_graph(&[producer, consumer]).unwrap_err();
    assert!(err.contains("raw_file has no effect"), "{err}");
}

#[test]
fn input_scan_tracks_quotes_and_preserves_mixed_style_warnings() {
    let single_quoted = BatchCommandItem {
        command: "echo 'literal $OUT_build'".to_owned(),
        ..cmd_item(None, None, None)
    };
    let validated_sq =
        validate_dag_graph(&[cmd_item(Some("build"), None, None), single_quoted]).unwrap();
    let sched_sq = DagScheduler::from_prepared(Arc::from(vec![
        prep_item(Some("build"), vec![], vec![]),
        PreparedBatchItem {
            input_refs: validated_sq.input_refs[1],
            ..prep_item(None, vec![], vec![])
        },
    ]));
    assert!(
        sched_sq.input_warning(1, &[]).is_none(),
        "single-quoted literal must not trigger unbound OUT_build warning"
    );

    let double_with_single = BatchCommandItem {
        command: "echo \"val '$OUT_build'\"".to_owned(),
        ..cmd_item(None, None, None)
    };
    let validated_nested =
        validate_dag_graph(&[cmd_item(Some("build"), None, None), double_with_single]).unwrap();
    let sched = DagScheduler::from_prepared(Arc::from(vec![
        prep_item(Some("build"), vec![], vec![]),
        PreparedBatchItem {
            input_refs: validated_nested.input_refs[1],
            ..prep_item(None, vec![], vec![])
        },
    ]));
    let warn = sched
        .input_warning(1, &[])
        .expect("unbound inside double quotes");
    assert!(warn.contains("OUT_build was not bound"), "{warn}");

    let mixed_pwsh = BatchCommandItem {
        command: "echo $OUT_build; echo $env:OUT_build".to_owned(),
        inputs: Some(vec!["build".to_owned()]),
        ..cmd_item(None, None, None)
    };
    let validated_mixed =
        validate_dag_graph(&[cmd_item(Some("build"), None, None), mixed_pwsh]).unwrap();
    let mut consumer = prep_item(None, vec![], vec![]);
    consumer.request.shell = crate::exec::Runtime::Pwsh;
    consumer.inputs = vec![0];
    consumer.input_refs = validated_mixed.input_refs[1];
    let sched_mixed = DagScheduler::from_prepared(Arc::from(vec![
        prep_item(Some("build"), vec![], vec![]),
        consumer,
    ]));
    let warn_mixed = sched_mixed
        .input_warning(1, &[("OUT_build".to_owned(), "ok".to_owned())])
        .expect("pwsh bash-style warning must not be overwritten");
    assert!(warn_mixed.contains("Use $env:OUT_build"), "{warn_mixed}");
}
