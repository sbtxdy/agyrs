use crate::parse::types::{OutputMode, QueryBudget, SearchQuery, SearchQueryType};
use crate::scan::discover::TargetFile;
use crate::scan::engine::FileScanOutcome;
use crate::scan::glob_filter::parse_glob_filter;
use crate::scan::literal_counts::LiteralCounts;
use proptest::prelude::*;
use std::path::PathBuf;

fn lite_cfg() -> ProptestConfig {
    ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn glob_clause_strategy() -> impl Strategy<Value = String> {
    prop::sample::select(
        &[
            "*.rs",
            "*.ts",
            "src/**",
            "!target/**",
            "!tests/",
            "!**/gen/**",
            "!out",
            "!{tmp,cache}/**",
            "!a/b/**",
            "!*.log",
            "src/*.rs",
        ][..],
    )
    .prop_map(str::to_string)
}

fn dir_seg_strategy() -> impl Strategy<Value = String> {
    prop::sample::select(
        &[
            "src", "target", "tests", "gen", "out", "tmp", "cache", "a", "b", "sub",
        ][..],
    )
    .prop_map(str::to_string)
}

fn file_seg_strategy() -> impl Strategy<Value = String> {
    prop::sample::select(&["main.rs", "app.ts", "debug.log", "out", "gen.txt"][..])
        .prop_map(str::to_string)
}

fn literal_pattern_strategy() -> impl Strategy<Value = String> {
    prop::sample::select(
        &[
            "a", "aa", "ab", "aba", "foo", "bar", "中文", "foo bar", "123",
        ][..],
    )
    .prop_map(str::to_string)
}

fn content_line_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop::sample::select(&["a", "b", "foo", "bar", "中文", " ", "123", ";"][..]),
        0..10,
    )
    .prop_map(|v| v.concat())
}

proptest! {
    #![proptest_config(lite_cfg())]

    #[test]
    fn glob_filter_excludes_dir_is_sound_for_all_descendant_files(
        clauses in prop::collection::vec(glob_clause_strategy(), 1..5),
        case_sensitive in any::<bool>(),
        files_only in any::<bool>(),
        d1 in dir_seg_strategy(),
        d2 in dir_seg_strategy(),
        file in file_seg_strategy(),
    ) {
        let raw_glob = clauses.join(",");
        let filter = parse_glob_filter(Some(&raw_glob), case_sensitive)
            .expect("valid test glob")
            .expect("non-empty glob");
        let nested_dir = format!("{d1}/{d2}");
        let deep_file = format!("{d1}/{d2}/{file}");
        let shallow_file = format!("{d1}/{file}");

        if filter.excludes_dir(&d1, None, files_only) {
            prop_assert!(
                !filter.matches_paths(&shallow_file, None, false),
                "excludes_dir({}) pruned matching file {} for glob={:?} cs={}",
                d1,
                shallow_file,
                raw_glob,
                case_sensitive
            );
            prop_assert!(
                !filter.matches_paths(&deep_file, None, false),
                "excludes_dir({}) pruned matching deep file {} for glob={:?} cs={}",
                d1,
                deep_file,
                raw_glob,
                case_sensitive
            );
        }
        if filter.excludes_dir(&nested_dir, None, files_only) {
            prop_assert!(
                !filter.matches_paths(&deep_file, None, false),
                "excludes_dir({}) pruned matching deep file {} for glob={:?} cs={}",
                nested_dir,
                deep_file,
                raw_glob,
                case_sensitive
            );
        }
    }

    #[test]
    fn literal_counts_scan_matches_naive_line_count_oracle(
        patterns in prop::collection::vec(literal_pattern_strategy(), 2..=5),
        lines in prop::collection::vec((content_line_strategy(), any::<bool>()), 1..12),
        trailing_nl in any::<bool>(),
    ) {
        let mut content = String::new();
        for (i, (body, is_crlf)) in lines.iter().enumerate() {
            content.push_str(body);
            if i + 1 < lines.len() || trailing_nl {
                content.push_str(if *is_crlf { "\r\n" } else { "\n" });
            }
        }

        let queries: Vec<SearchQuery> = patterns
            .iter()
            .map(|p| {
                let mut q = SearchQuery::new(SearchQueryType::Text, p.as_str());
                q.output_mode = OutputMode::Count;
                q.case_sensitive = true;
                q
            })
            .collect();
        let fused = LiteralCounts::build(queries.iter()).expect("build fused LiteralCounts");
        let target = TargetFile {
            abs: PathBuf::from("prop.txt"),
            rel: "prop.txt".to_string(),
        };
        let budget = QueryBudget::from_timeout_secs(30);
        let wanted = (1u32 << queries.len()) - 1;
        let mut out = Vec::new();
        let handled = fused.scan(&target, &content, wanted, &budget, &mut out);

        if handled != 0 {
            for (slot, pat) in patterns.iter().enumerate() {
                if handled & (1 << slot) == 0 {
                    continue;
                }
                let expected_count = content.split('\n').filter(|l| l.contains(pat)).count();
                let actual_count = out
                    .iter()
                    .find(|(s, _, _)| *s == slot)
                    .map_or(0, |(_, _, outcome)| match outcome {
                        FileScanOutcome::Matched(m) => m.count,
                        _ => usize::MAX,
                    });
                prop_assert_eq!(
                    actual_count,
                    expected_count,
                    "slot={} pat={:?} content={:?}",
                    slot,
                    pat,
                    content
                );
            }
        }
    }
}
