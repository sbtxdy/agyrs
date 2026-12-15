//! Decode batch targets with the same item index used by pre-dispatch validation.

use super::{BatchCommandItem, MAX_BATCH_COMMANDS};
use serde::Deserialize;
use serde::de::{Deserializer, Error, SeqAccess, Visitor};
use std::fmt;

// Existing Rust callers use String. Only omission or null can mean no shell command.
pub(super) fn command<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let command = Option::<String>::deserialize(de)?;
    if command.as_deref() == Some("") {
        return Err(D::Error::custom("Expected a non-empty command."));
    }
    Ok(command.unwrap_or_default())
}

pub(super) fn commands<'de, D: Deserializer<'de>>(
    de: D,
) -> Result<Vec<BatchCommandItem>, D::Error> {
    de.deserialize_seq(Commands)
}

struct Commands;

impl<'de> Visitor<'de> for Commands {
    type Value = Vec<BatchCommandItem>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of command objects")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let capacity = seq.size_hint().unwrap_or_default().min(MAX_BATCH_COMMANDS);
        let mut items = Vec::with_capacity(capacity);
        while let Some(item) = seq
            .next_element()
            .map_err(|err| A::Error::custom(format_args!("commands[{}]: {err}", items.len())))?
        {
            items.push(item);
        }
        Ok(items)
    }
}
