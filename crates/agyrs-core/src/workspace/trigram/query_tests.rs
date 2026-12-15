use super::*;
use TrigramQueryResult::{All, Candidates};

fn index(docs: &[&str]) -> TrigramIndex {
    TrigramIndex::build_from_files(
        docs.iter()
            .enumerate()
            .map(|(id, doc)| (id as u32, extract_unique_trigrams(doc.as_bytes())))
            .collect(),
    )
}

#[test]
fn caseless_unicode_literals_and_regexes_prune_without_losing_folds() {
    let idx = index(&[
        "缓存状态",
        "Get缓存",
        "中文",
        "other",
        "Kernel",
        "ſtring",
        "ςigma",
        "ΣIGMA",
    ]);
    assert_eq!(
        idx.query_literal("缓存", false),
        Candidates(vec![0, 1, 4, 5])
    );
    assert_eq!(
        idx.query_literal("GET缓存", false),
        Candidates(vec![1, 4, 5])
    );
    assert_eq!(
        idx.query_any_literals(&["中文", "缓存"], false),
        Candidates(vec![0, 1, 2, 4, 5])
    );
    assert_eq!(
        idx.query_regex("^(?:缓存状态|GET缓存)$", false),
        Candidates(vec![0, 1, 4, 5])
    );
    for pattern in ["σigma", "ςigma", "Kernel", "ſtring", "ßeta"] {
        assert_eq!(idx.query_literal(pattern, false), All, "{pattern}");
    }
    assert_eq!(
        idx.query_regex("(?i:σ)igma", false),
        Candidates(vec![4, 5, 6, 7])
    );
    assert_eq!(idx.query_any_literals(&["缓存", "σigma"], false), All);
}

#[test]
fn nested_small_choices_join_neighbors_and_keep_nullable_paths() {
    let idx = index(&[
        "abcz", "abdz", "aefz", "aegz", "abfz", "aecz", "abz", "abcdz", "abcdez",
    ]);
    for sensitive in [true, false] {
        assert_eq!(
            idx.query_regex("a(?:b(c|d)|e[fg])z", sensitive),
            Candidates(vec![0, 1, 2, 3])
        );
    }
    assert_eq!(idx.query_regex("ab(?:cd)?z", true), Candidates(vec![6, 7]));
    assert_eq!(idx.query_regex("a(?:bc|de){2}z", true), Candidates(vec![8]));
    assert_eq!(idx.query_regex("a(?:bc|.)z", true), All);
    assert_eq!(idx.query_regex("a(?:bc|)z", true), All);
    assert_eq!(idx.query_regex("a(?:bc|de)?z", true), All);
    assert_eq!(idx.query_regex("a[01]{1000000}z", true), All);
}

#[test]
fn regex_case_twins_share_branch_budget_even_inside_optional_groups() {
    let idx = index(&["ACE", "bDf", "ACX", "abz", "abFoObArBazZ", "unrelated"]);
    let pattern = "[ab](?:[cd][ef])";
    let branches = extract_sound_regex_literal_branches(pattern, false).expect("folded choices");
    assert_eq!(branches.len(), 8);
    assert_eq!(idx.query_regex(pattern, false), Candidates(vec![0, 1]));
    assert_eq!(
        idx.query_regex("ab(?:foobarbaz)?z", false),
        Candidates(vec![3, 4])
    );
}

#[test]
fn regex_branch_budget_preserves_every_arm_and_outer_constraints() {
    let pattern = "begin[0-3][a-d][0-3]end";
    let branches = extract_sound_regex_literal_branches(pattern, true).expect("outer literals");
    assert!(branches.len() <= MAX_REGEX_BRANCHES);
    let mut docs = Vec::new();
    for i in 0..4 {
        for j in 'a'..='d' {
            for k in 0..4 {
                docs.push(format!("begin{i}{j}{k}end"));
            }
        }
    }
    docs.push("unrelated".to_string());
    let idx = index(&docs.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(
        idx.query_regex(pattern, true),
        Candidates((0..64).collect())
    );
    let too_many = (0..=MAX_REGEX_BRANCHES)
        .map(|i| format!("{i}item"))
        .collect::<Vec<_>>()
        .join("|");
    assert_eq!(idx.query_regex(&too_many, true), All);
}

#[test]
fn intersection_early_exit_checks_late_misses_and_always_merges_overflow() {
    let idx = index(&["abc", "bcd", "K"]);
    assert_eq!(idx.query_literal("abcd", true), Candidates(vec![2]));
    let idx = index(&["abc bcd", "cde bcd", "abcde", "abc cde", "ſtring"]);
    assert_eq!(idx.query_literal("abcde", true), Candidates(vec![2, 4]));
    let idx = index(&["ab cde bcd", "abcde", "abc cde bcd", "abcde", "K"]);
    assert_eq!(
        idx.query_literal("abcde", true),
        Candidates(vec![1, 2, 3, 4])
    );
}
