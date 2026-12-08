use super::*;
use crate::session::validate::ExecuteRequest;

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
