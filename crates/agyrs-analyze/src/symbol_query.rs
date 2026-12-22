//! Shared parsing and identifier rules for qualified symbol queries.
use agyrs_core::lang::powershell_command_name;

// Keep numbered identifiers (key00, sha256) intact. Split lower-to-upper
// transitions and the final capital of an acronym followed by a lowercase word.
pub(crate) fn identifier_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .flat_map(|mut token| {
            std::iter::from_fn(move || {
                if token.is_empty() {
                    return None;
                }
                let bytes = token.as_bytes();
                let cut = (1..bytes.len())
                    .find(|&i| {
                        let prev = bytes[i - 1];
                        let cur = bytes[i];
                        (prev.is_ascii() != cur.is_ascii() && token.is_char_boundary(i))
                            || (cur.is_ascii_uppercase()
                                && (prev.is_ascii_lowercase()
                                    || prev.is_ascii_digit()
                                    || prev.is_ascii_uppercase()
                                        && bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase)))
                    })
                    .unwrap_or(bytes.len());
                let (word, tail) = token.split_at(cut);
                token = tail;
                Some(word)
            })
        })
}

pub(crate) fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

pub(crate) fn is_valid_ident_chars(bare_name: &str) -> bool {
    !bare_name.is_empty()
        && !bare_name.chars().next().is_some_and(|c| c.is_ascii_digit())
        && bare_name.chars().all(is_ident_char)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SymbolSep {
    ColonColon,
    Dot,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedSymbolQuery {
    pub(crate) owner: Option<String>,
    pub(crate) bare: String,
    pub(crate) sep: Option<SymbolSep>,
}

pub(crate) fn clean_owner_segment(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .rsplit_once(" for ")
        .map_or(raw.trim(), |(_, ty)| ty.trim());
    let no_generics = trimmed.split('<').next().unwrap_or(trimmed).trim();
    let seg = no_generics
        .rsplit("::")
        .next()
        .unwrap_or(no_generics)
        .rsplit('.')
        .next()
        .unwrap_or(no_generics)
        .trim();
    if seg.is_empty() || !is_valid_ident_chars(seg) {
        return None;
    }
    Some(seg.to_string())
}

pub(crate) fn parse_symbol_query(raw: &str) -> Result<ParsedSymbolQuery, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(
            "Error: 'symbol' must be a non-empty identifier (e.g. 'foo' or 'Type::foo')."
                .to_string(),
        );
    }
    let (owner_raw, bare_raw, sep) = if let Some((left, right)) = trimmed.rsplit_once("::") {
        (Some(left), right, Some(SymbolSep::ColonColon))
    } else if let Some((left, right)) = trimmed.rsplit_once('.') {
        (Some(left), right, Some(SymbolSep::Dot))
    } else {
        (None, trimmed, None)
    };

    let bare = powershell_command_name(bare_raw.trim());
    if !bare.split('-').all(is_valid_ident_chars) {
        return Err(format!(
            "Error: invalid symbol '{trimmed}' (expected identifier like 'foo' or 'Type::foo' / 'Type.foo')."
        ));
    }
    let owner = match owner_raw {
        Some(raw_owner) => {
            let Some(cleaned) = clean_owner_segment(raw_owner) else {
                return Err(format!(
                    "Error: invalid owner qualifier in symbol '{trimmed}'."
                ));
            };
            Some(cleaned)
        }
        None => None,
    };

    Ok(ParsedSymbolQuery {
        owner,
        bare: bare.to_string(),
        sep,
    })
}
