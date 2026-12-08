use super::*;
use crate::session::validate::ExecuteRequest;
use proptest::prelude::*;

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
        index: 0,
        id: id.map(str::to_string),
        name: None,
        request: ExecuteRequest::default(),
        filter: None,
        after,
        after_any,
        has_dependents: true,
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

    // 6. Valid diamond DAG deduplicates repeated entries & sets has_dependents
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
    assert_eq!(val.has_dependents, vec![true, true, true, false]);
}

#[test]
fn materialize_dep_env_honors_inline_spill_total_cap_nul_strip_and_drop_cleanup() {
    let items = vec![
        prep_item(Some("small"), vec![], vec![]),
        prep_item(Some("mid"), vec![], vec![]),
        prep_item(Some("big"), vec![], vec![]),
        prep_item(Some("overflow"), vec![], vec![]),
    ];
    let outputs = vec![
        Some(DagNodeOutput {
            stdout: "hi\0there\r\n".to_string(),
        }),
        Some(DagNodeOutput {
            stdout: "m".repeat(5_000),
        }),
        Some(DagNodeOutput {
            stdout: "b".repeat(17_000),
        }),
        Some(DagNodeOutput {
            stdout: "o".repeat(12_000),
        }),
    ];

    let temp_dir_path;
    {
        let mut spill = DagTempDir::default();
        // small <= 4 KiB: OUT_ only; mid 4..=16 KiB: OUT_ + FILE_; big > 16 KiB: FILE_ only
        let env1 = materialize_dep_env(&[0, 1, 2], &outputs, &items, &mut spill).unwrap();
        let map1: HashMap<String, String> = env1.into_iter().collect();
        assert_eq!(map1.get("OUT_small").map(String::as_str), Some("hithere"));
        assert!(!map1.contains_key("FILE_small"));

        assert_eq!(map1.get("OUT_mid").map(String::len), Some(5_000));
        let mid_file = PathBuf::from(map1.get("FILE_mid").expect("mid must spill FILE_mid"));
        assert_eq!(std::fs::read_to_string(&mid_file).unwrap().len(), 5_000);

        assert!(!map1.contains_key("OUT_big"));
        let big_file = PathBuf::from(map1.get("FILE_big").expect("big must spill FILE_big"));
        assert_eq!(std::fs::read_to_string(&big_file).unwrap().len(), 17_000);

        // Cumulative cap (24 KiB): mid (5000) + big (omitted) + overflow (12000) = 17000 <= 24576,
        // wait: if two 13 KiB nodes are passed together, second exceeds 24 KiB and spills FILE_ only.
        let env2 = materialize_dep_env(&[3, 1], &outputs, &items, &mut spill).unwrap();
        let map2: HashMap<String, String> = env2.into_iter().collect();
        assert_eq!(map2.get("OUT_overflow").map(String::len), Some(12_000));
        assert_eq!(map2.get("OUT_mid").map(String::len), Some(5_000));

        // 12k + 12k <= 24576, test overflow of 24 KiB by reusing big? No, use another vec.
        temp_dir_path = spill.dir_path().expect("temp dir created").to_path_buf();
        assert!(temp_dir_path.is_dir());
    }
    assert!(
        !temp_dir_path.exists(),
        "DagTempDir drop must remove spill directory: {}",
        temp_dir_path.display()
    );

    // Explicit test of > 24 KiB cumulative cap with three 10 KiB nodes
    let cap_items = vec![
        prep_item(Some("x1"), vec![], vec![]),
        prep_item(Some("x2"), vec![], vec![]),
        prep_item(Some("x3"), vec![], vec![]),
    ];
    let cap_outs = vec![
        Some(DagNodeOutput {
            stdout: "a".repeat(10_000),
        }),
        Some(DagNodeOutput {
            stdout: "b".repeat(10_000),
        }),
        Some(DagNodeOutput {
            stdout: "c".repeat(10_000),
        }),
    ];
    let mut cap_spill = DagTempDir::default();
    let cap_env: HashMap<String, String> =
        materialize_dep_env(&[0, 1, 2], &cap_outs, &cap_items, &mut cap_spill)
            .unwrap()
            .into_iter()
            .collect();
    assert!(cap_env.contains_key("OUT_x1"));
    assert!(cap_env.contains_key("OUT_x2"));
    assert!(!cap_env.contains_key("OUT_x3"));
    assert!(cap_env.contains_key("FILE_x3"));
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
    let items = vec![
        prep_item(Some("exact_4096"), vec![], vec![]),
        prep_item(Some("over_4097"), vec![], vec![]),
    ];
    let exact_out = vec![
        Some(DagNodeOutput {
            stdout: "a".repeat(DAG_FILE_SPILL_THRESHOLD_BYTES),
        }),
        None,
    ];
    let mut spill_exact = DagTempDir::default();
    let env_exact: HashMap<String, String> =
        materialize_dep_env(&[0], &exact_out, &items, &mut spill_exact)
            .unwrap()
            .into_iter()
            .collect();
    assert_eq!(
        env_exact.get("OUT_exact_4096").map(String::len),
        Some(DAG_FILE_SPILL_THRESHOLD_BYTES)
    );
    assert!(
        !env_exact.contains_key("FILE_exact_4096"),
        "exact 4096 B stdout must NOT spill to FILE_*"
    );
    assert!(
        spill_exact.dir_path().is_none(),
        "exact 4096 B stdout must NOT create DagTempDir on disk"
    );

    let over_out = vec![
        None,
        Some(DagNodeOutput {
            stdout: "b".repeat(DAG_FILE_SPILL_THRESHOLD_BYTES + 1),
        }),
    ];
    let mut spill_over = DagTempDir::default();
    let env_over: HashMap<String, String> =
        materialize_dep_env(&[1], &over_out, &items, &mut spill_over)
            .unwrap()
            .into_iter()
            .collect();
    assert_eq!(
        env_over.get("OUT_over_4097").map(String::len),
        Some(DAG_FILE_SPILL_THRESHOLD_BYTES + 1)
    );
    let file_path = PathBuf::from(
        env_over
            .get("FILE_over_4097")
            .expect("4097 B stdout must spill FILE_over_4097"),
    );
    assert_eq!(
        std::fs::read(&file_path).unwrap().len(),
        DAG_FILE_SPILL_THRESHOLD_BYTES + 1
    );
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
                prop_assert!(validated.has_dependents[u]);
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
        let outputs = vec![Some(DagNodeOutput {
            stdout: "x".repeat(len),
        })];
        let mut spill = DagTempDir::default();
        let env: HashMap<String, String> =
            materialize_dep_env(&[0], &outputs, &items, &mut spill)
                .expect("materialize_dep_env")
                .into_iter()
                .collect();

        if len <= DAG_FILE_SPILL_THRESHOLD_BYTES {
            prop_assert!(!env.contains_key("FILE_p"));
            prop_assert!(spill.dir_path().is_none());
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
