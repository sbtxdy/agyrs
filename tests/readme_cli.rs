//! Shared by CLI unit tests. Tokenize examples as data, never as shell input.

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Group {
    Code,
    Host,
    Shell,
}

pub fn examples(group: Group) -> Vec<(String, Vec<String>)> {
    [
        ("README.md", include_str!("../README.md")),
        ("README.zh-CN.md", include_str!("../README.zh-CN.md")),
    ]
    .into_iter()
    .flat_map(|(file, doc)| extract(group, file, doc))
    .collect()
}

fn is_program(word: &str) -> bool {
    matches!(word, "agyrs" | "agyrs.exe" | r".\bin\agyrs.exe")
}

fn is_template(args: &[String]) -> bool {
    // The tool table also contains bare command names and syntax descriptions.
    args.len() < 2
        || args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "EVENT" | "[TOOL]" | "status|warmup|restart|stop"
            ) || arg.starts_with('<')
        })
}

pub fn extract(group: Group, file: &str, doc: &str) -> Vec<(String, Vec<String>)> {
    let mut result = Vec::new();
    let mut fenced = false;
    let mut found = false;
    for (index, line) in doc.lines().enumerate() {
        let line = line.trim();
        if line.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        let snippets: Vec<_> = if fenced {
            vec![line]
        } else {
            line.split('`').skip(1).step_by(2).collect()
        };
        for snippet in snippets {
            if !snippet.split_whitespace().any(is_program) {
                continue;
            }
            let at = format!("{file}:{}", index + 1);
            let words = agyrs_core::git::tokenize_args(snippet)
                .unwrap_or_else(|error| panic!("{at}: {error}"));
            for stage in words.split(|word| word == "|") {
                let [program, args @ ..] = stage else {
                    continue;
                };
                if !is_program(program) || (!fenced && is_template(args)) {
                    continue;
                }
                let command = args
                    .first()
                    .unwrap_or_else(|| panic!("{at}: missing subcommand"));
                let owner = match command.as_str() {
                    "schema" | "reload" => Group::Host,
                    "audit" | "exec" | "doctor" | "file-locks" | "port-listeners" => Group::Shell,
                    _ => Group::Code, // Unknown commands must reach a failing parser.
                };
                if owner == group {
                    found |= fenced;
                    result.push((at.clone(), args.to_vec()));
                }
            }
        }
    }
    assert!(found, "{file}: missing fenced {group:?} CLI examples");
    result
}
