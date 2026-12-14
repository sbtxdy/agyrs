//! Shared LSP request parsing, option normalization and range checks.

use agyrs_core::ToolOutput;
use agyrs_core::args::HOST_TOP_LEVEL_EXTRA_KEYS;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::fmt::Display;

pub(crate) fn trim_opt_str(val: Option<&str>) -> Option<String> {
    val.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

pub(crate) fn deserialize_trimmed_opt_string<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    Ok(trim_opt_str(opt.as_deref()))
}

pub(crate) fn deserialize_null_default_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

pub(super) fn default_true() -> bool {
    true
}

pub(super) fn deserialize_null_default_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(true))
}

pub(crate) fn check_range<T: Copy + Ord + Display>(
    val: Option<T>,
    key: &str,
    min: T,
    max: T,
) -> Result<Option<T>, String> {
    if let Some(v) = val
        && !(min..=max).contains(&v)
    {
        return Err(format!("Error: '{key}' must be between {min} and {max}."));
    }
    Ok(val)
}

pub(crate) fn deserialize_lsp_args<T: DeserializeOwned>(
    mut args: Value,
    tool: &str,
) -> Result<T, ToolOutput> {
    let Some(obj) = args.as_object_mut() else {
        return Err(ToolOutput::err(format!(
            "Error: {tool} arguments must be a JSON object."
        )));
    };
    for key in HOST_TOP_LEVEL_EXTRA_KEYS {
        obj.remove(*key);
    }
    serde_json::from_value::<T>(args)
        .map_err(|err| ToolOutput::err(format!("Error: invalid {tool} arguments: {err}")))
}
