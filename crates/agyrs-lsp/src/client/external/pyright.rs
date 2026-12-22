//! Workspace-bounded Pyright configuration inputs. Pyright resolves each extends
//! from the declaring file and reads non-TOML inputs as JSON with comments.
use super::open_doc_key;
use agyrs_core::encoding::TextEncodingError;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
use agyrs_core::rev::content_rev;
use agyrs_core::workspace::read_stamped_text_checked;
use jsonc_parser::{JsonValue, parse_to_value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const MAX_CONFIG_BYTES: u64 = 512 * 1024;
const MAX_CONFIG_FILES: usize = 32;

fn extends(path: &Path, text: &str) -> Option<PathBuf> {
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        let document = toml_edit::Document::parse(text).ok()?;
        let tools = document.get("tool")?;
        let section = tools.get("basedpyright").or_else(|| tools.get("pyright"))?;
        return section.get("extends")?.as_str().map(PathBuf::from);
    }
    let JsonValue::Object(config) = parse_to_value(text, &Default::default()).ok()?? else {
        return None;
    };
    Some(PathBuf::from(config.get_string("extends")?.as_ref()))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Inputs {
    pub watched: HashSet<String>,
    // A project watcher cannot observe siblings inside the workspace. Recheck
    // their content on demand without watching or scanning a larger directory.
    pub recheck: bool,
    pub shared: Vec<(PathBuf, Option<String>)>,
}

pub(super) fn config_inputs(project: &Path, boundary: &Path) -> Inputs {
    let mut inputs = Inputs::default();
    let mut path = project.join("pyrightconfig.json");
    if !path.is_file() {
        path = project.join("pyproject.toml");
    }
    for _ in 0..MAX_CONFIG_FILES {
        inputs.recheck |= rel_posix_under(project, &path).is_none();
        if rel_posix_under(boundary, &path).is_none() {
            break;
        }
        let canonical = canonicalize_best_effort(&path);
        inputs.recheck |= rel_posix_under(project, &canonical).is_none();
        if rel_posix_under(boundary, &canonical).is_none()
            || !inputs.watched.insert(open_doc_key(&path))
        {
            break;
        }
        // Keep missing inputs in the watch set so a later creation is visible.
        inputs.watched.insert(open_doc_key(&canonical));
        let text = match read_stamped_text_checked(&canonical, MAX_CONFIG_BYTES) {
            Ok(Some((text, _, _))) => Some(text),
            Err(TextEncodingError::Io { source, .. })
                if source.kind() != std::io::ErrorKind::NotFound =>
            {
                // An exclusive lock can disappear without producing another event.
                inputs.recheck = true;
                None
            }
            _ => None,
        };
        if inputs.recheck {
            inputs
                .shared
                .push((canonical, text.as_deref().map(content_rev)));
        }
        let Some(parent) = text.and_then(|text| extends(&path, &text)) else {
            break;
        };
        path.pop();
        path.push(parent);
    }
    inputs
}
