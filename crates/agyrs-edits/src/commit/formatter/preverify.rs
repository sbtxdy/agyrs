//! Preverification only formats stdin, with configuration from the frozen inputs.
//! Reuse the normal byte conversion, but propagate every formatter failure.

use super::{
    OsString, Path, PlannedWrite, RUST_EDITION_WHITELIST, apply_formatted, clean_cli_path,
    format_input, formatted_text, read_small_config,
};

fn check_config(raw: &str) -> Result<(), &'static str> {
    let doc = toml_edit::Document::parse(raw.strip_prefix('\u{FEFF}').unwrap_or(raw))
        .map_err(|_| "invalid TOML")?;
    if !doc
        .get("edition")
        .and_then(toml_edit::Item::as_str)
        .is_some_and(|edition| RUST_EDITION_WHITELIST.contains(&edition))
    {
        return Err("declare an explicit Rust edition");
    }
    if doc.get("license_template_path").is_some() {
        return Err("external license templates are unsupported");
    }
    Ok(())
}

fn command(
    root: &Path,
    target: &str,
    inputs: &[String],
) -> Result<(&'static str, Vec<OsString>), String> {
    let target = Path::new(target);
    let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("");
    if ext.eq_ignore_ascii_case("go") {
        return Ok(("gofmt", Vec::new()));
    }
    if !ext.eq_ignore_ascii_case("rs") {
        return Err("preverify formatting supports only .go and .rs targets".into());
    }

    // Inputs have already been validated as canonical relative paths. Never
    // discover dotfiles, ancestors, Cargo metadata or toolchains in the tree.
    let config = target.with_file_name("rustfmt.toml");
    let name = inputs
        .iter()
        .find(|name| Path::new(name) == config)
        .ok_or_else(|| {
            format!(
                "declare {} in preverify.inputs",
                config.to_string_lossy().replace('\\', "/")
            )
        })?;
    let path = root.join(name);
    let raw = read_small_config(&path)
        .ok_or_else(|| format!("expected UTF-8 {name} of at most 1 MiB"))?;
    check_config(&raw).map_err(|reason| format!("{name}: {reason}"))?;
    Ok((
        "rustfmt",
        vec![
            "--config-path".into(),
            clean_cli_path(&path).into_os_string(),
            "--emit".into(),
            "stdout".into(),
        ],
    ))
}

pub(crate) struct FormatRequest {
    pub label: &'static str,
    pub args: Vec<OsString>,
    input: super::FormatInput,
}

impl FormatRequest {
    pub(crate) fn text(&self) -> &str {
        &self.input.text
    }

    pub(crate) fn finish(self, plan: &mut PlannedWrite, bytes: &[u8]) -> Result<bool, String> {
        let label = self.label;
        let body = formatted_text(bytes, label)?;
        if body.is_empty()
            || body.contains('\0')
            || (body.trim().is_empty() && !self.input.text.trim().is_empty())
        {
            return Err(format!("{label} returned empty or binary output"));
        }
        apply_formatted(plan, self.input, label, body)
    }
}

pub(crate) fn prepare_preverified_format(
    plan: &PlannedWrite,
    root: &Path,
    inputs: &[String],
) -> Result<Option<FormatRequest>, String> {
    if plan.is_delete() || (plan.is_rename() && plan.hunk_count == 0) {
        return Ok(None);
    }
    let target = plan.effective_rel_path();
    let (label, args) = command(root, target, inputs)?;
    if plan.is_no_op {
        return Ok(None);
    }
    let input = format_input(plan)
        .filter(|input| !input.text.contains('\0'))
        .ok_or_else(|| format!("cannot format {target} as text"))?;
    Ok(Some(FormatRequest { label, args, input }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_requires_a_top_level_edition_and_no_external_files() {
        assert!(check_config("\u{FEFF}edition = '2021' # local\nhard_tabs = true").is_ok());
        for raw in [
            "# edition = '2021'",
            "[other]\nedition = '2021'",
            "edition = 2021",
            "edition = '2021'\nedition = '2024'",
            "edition = '2021'\nlicense_template_path = '../other'",
        ] {
            assert!(check_config(raw).is_err(), "{raw}");
        }
    }
}
