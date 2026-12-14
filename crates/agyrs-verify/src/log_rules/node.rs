//! Count actual Node.js test outcomes across TAP and spec output.
use super::{OnceLock, Regex};

#[derive(Default)]
pub(crate) struct NodeTests {
    pub ran: bool,
    pub discovered: bool,
    pub zero: bool,
    pub file_only: bool,
    pub ambiguous: bool,
    pub passed_count: Option<u64>,
}

pub(crate) fn node_tests<'a>(lines: impl Iterator<Item = &'a str>) -> NodeTests {
    let mut result = NodeTests::default();
    let mut previous = "";
    let mut before = "";
    let mut files = 0u64;
    let mut possible_files = 0u64;
    let mut total = 0;
    let mut placeholders = 0;
    let mut uncertain = 0;
    for line in lines {
        // Node 26 wraps a file with no matching tests in a successful TAP item.
        // Only discount the item paired with the empty plan and matching label.
        if before == "1..0"
            && let Some(name) = previous.strip_prefix("# Subtest: ")
            && let Some((number, label)) =
                line.strip_prefix("ok ").and_then(|s| s.split_once(" - "))
            && number.parse::<u64>().is_ok()
            && name == label
        {
            files += 1;
        } else if line.starts_with("✔ ")
            && static_re!(r"^✔ .+\.[cm]?[jt]s \([0-9.]+m?s\)$").is_match(line)
        {
            // The spec reporter cannot distinguish a file wrapper from a test
            // deliberately named after a file. Only TAP carries the empty plan.
            possible_files += 1;
        }
        before = previous;
        previous = line;
        let Some((key, count)) = line
            .strip_prefix("# ")
            .or_else(|| line.strip_prefix("ℹ "))
            .and_then(|summary| summary.split_once(' '))
        else {
            continue;
        };
        let Ok(count) = count.parse::<u64>() else {
            continue;
        };
        match key {
            "tests" => {
                total = count;
                placeholders = std::mem::take(&mut files).min(total);
                uncertain = std::mem::take(&mut possible_files).min(total - placeholders);
                result.discovered |= total > placeholders;
                result.zero |= total == 0;
            }
            "pass" if count <= total => {
                let confirmed = count.saturating_sub(placeholders + uncertain);
                result.ran |= confirmed > 0;
                result.ambiguous |= uncertain > 0;
                result.file_only |= placeholders > 0 && count == placeholders && total == count;
                if count > 0 || result.zero {
                    result.passed_count = Some(
                        result
                            .passed_count
                            .unwrap_or_default()
                            .saturating_add(confirmed),
                    );
                }
            }
            "fail" if (1..=total).contains(&count) => result.ran = true,
            _ => {}
        }
    }
    result
}
