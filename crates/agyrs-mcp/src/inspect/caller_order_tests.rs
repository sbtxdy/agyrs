use super::*;
use agyrs_lsp::{InspectionSite, LspInspection};

fn caller_files(fixture: &Fixture) {
    fs::write(fixture.0.join("src/use_id.rs"), "").unwrap();
    for dir in ["examples", "samples", "tests"] {
        fs::create_dir(fixture.0.join(dir)).unwrap();
        fs::write(
            fixture.0.join(dir).join("early.rs"),
            format!(
                "use crate::parse_id;\n{}",
                "fn probe() { parse_id(1); }\n".repeat(14)
            ),
        )
        .unwrap();
    }
    fs::write(
        fixture.0.join("src/example.rs"),
        "use crate::parse_id;\nfn example() { parse_id(4); }\n",
    )
    .unwrap();
    fs::write(fixture.0.join("src/aaa.rs"), format!(
        "use crate::parse_id;\n#[cfg(test)]\nmod tests {{\n{} }}\n#[test]\nfn unit() {{ parse_id(9); }}\n",
        "    fn sample() { parse_id(1); }\n".repeat(24)
    )).unwrap();
    fs::write(
        fixture.0.join("src/zzz.rs"),
        "use crate::parse_id;\nfn production() { parse_id(2); }\nfn secondary() { parse_id(3); }\n",
    )
    .unwrap();
}

#[tokio::test]
async fn static_callers_prefer_production_before_the_scan_and_result_limits() {
    let fixture = Fixture::new();
    caller_files(&fixture);
    let mut ctx = fixture.ctx();
    ctx.limit = 1;
    let out = disabled(
        ctx,
        json!({"path":"src/lib.rs", "symbol":"parse_id", "mode":"static"}),
    )
    .await
    .unwrap();
    assert!(out.contains("src/zzz.rs:2 production (L2)"), "{out}");
    assert!(out.contains("[partial] Caller scan"), "{out}");
    assert!(!out.contains("early.rs:"), "{out}");
    assert!(!out.contains("example.rs:"), "{out}");
    assert!(!out.contains("aaa.rs:"), "{out}");
}

#[test]
fn semantic_callers_prioritize_production_before_truncation_and_keep_samples() {
    let fixture = Fixture::new();
    caller_files(&fixture);
    let mut ctx = fixture.ctx();
    let request = json!({"path":"src/lib.rs", "symbol":"parse_id"});
    for limit in [1, 2, 50] {
        ctx.limit = limit;
        let target = ctx
            .resolve(serde_json::from_value(request.clone()).unwrap())
            .unwrap();
        let mut sites = Vec::new();
        for row in 1..=14 {
            sites.push(InspectionSite::from_utf16(
                fixture.0.join("examples/early.rs"),
                row,
                13,
            ));
        }
        for row in 3..=26 {
            sites.push(InspectionSite::from_utf16(
                fixture.0.join("src/aaa.rs"),
                row,
                18,
            ));
        }
        sites.push(InspectionSite::from_utf16(
            fixture.0.join("src/zzz.rs"),
            1,
            18,
        ));
        sites.push(InspectionSite::from_utf16(
            fixture.0.join("src/zzz.rs"),
            2,
            17,
        ));
        let out = ctx
            .report(
                target,
                Some(Ok(LspInspection {
                    server: "mock".into(),
                    definitions: Ok(None),
                    references: Ok(Some(sites)),
                    hover: Ok(None),
                    implementations: Ok(None),
                    type_hints: Ok(None),
                })),
            )
            .unwrap();
        let callers = out
            .split_once("[semantic] refs + [static] grouping")
            .unwrap()
            .1;
        assert!(callers.contains("src/zzz.rs:2 production (L2)"), "{out}");
        if limit >= 2 {
            assert!(callers.contains("src/zzz.rs:3 secondary (L3)"), "{out}");
        }
        if limit <= 2 {
            assert!(
                !callers.contains("early.rs:") && !callers.contains("aaa.rs:"),
                "{out}"
            );
            assert!(callers.contains("[partial] Caller scan"), "{out}");
        } else {
            for sample in ["examples/early.rs:", "src/aaa.rs:"] {
                assert!(
                    callers.find("production").unwrap() < callers.find(sample).unwrap(),
                    "{out}"
                );
            }
        }
    }
}

#[test]
fn semantic_inline_test_files_cannot_use_up_the_production_site_cap() {
    let fixture = Fixture::new();
    let mut ctx = fixture.ctx();
    ctx.limit = 1;
    let mut sites = Vec::new();
    for i in 0..10 {
        let path = fixture.0.join(format!("src/a{i:02}.rs"));
        fs::write(
            &path,
            "#[cfg(test)]\nmod tests {\n    fn sample() { parse_id(1); }\n}\n",
        )
        .unwrap();
        sites.push(InspectionSite::from_utf16(path, 2, 18));
    }
    let path = fixture.0.join("src/zzz.rs");
    fs::write(&path, "fn production() { parse_id(2); }\n").unwrap();
    sites.push(InspectionSite::from_utf16(path, 0, 18));
    let target = ctx
        .resolve(serde_json::from_value(json!({"path":"src/lib.rs", "symbol":"parse_id"})).unwrap())
        .unwrap();
    let out = ctx
        .report(
            target,
            Some(Ok(LspInspection {
                server: "mock".into(),
                definitions: Ok(None),
                references: Ok(Some(sites)),
                hover: Ok(None),
                implementations: Ok(None),
                type_hints: Ok(None),
            })),
        )
        .unwrap();
    assert!(out.contains("src/zzz.rs:1 production (L1)"), "{out}");
    assert!(out.contains("[partial] Caller scan"), "{out}");
    assert!(!out.contains("sample (L"), "{out}");
}

#[test]
fn semantic_inline_tests_cannot_hide_a_later_call_in_the_same_file() {
    let fixture = Fixture::new();
    let mut ctx = fixture.ctx();
    ctx.limit = 1;
    let path = fixture.0.join("src/mixed.rs");
    fs::write(
        &path,
        format!(
            "#[cfg(test)]\nmod cases {{\n{} }}\nfn production() {{ parse_id(3); }}\n",
            "    fn sample() { parse_id(1); }\n".repeat(14)
        ),
    )
    .unwrap();
    let target = ctx
        .resolve(serde_json::from_value(json!({"path":"src/lib.rs", "symbol":"parse_id"})).unwrap())
        .unwrap();
    let mut sites: Vec<_> = (2..=15)
        .map(|line| InspectionSite::from_utf16(path.clone(), line, 18))
        .collect();
    sites.push(InspectionSite::from_utf16(path, 17, 18));
    let out = ctx
        .report(
            target,
            Some(Ok(LspInspection {
                server: "mock".into(),
                definitions: Ok(None),
                references: Ok(Some(sites)),
                hover: Ok(None),
                implementations: Ok(None),
                type_hints: Ok(None),
            })),
        )
        .unwrap();
    assert!(out.contains("src/mixed.rs:18 production (L18)"), "{out}");
    assert!(!out.contains("sample (L"), "{out}");
}
