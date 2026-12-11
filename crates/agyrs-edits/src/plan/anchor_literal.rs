//! Identify structural text on rows that continue a Rust or JavaScript string or block comment.

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LiteralFlavor {
    Rust,
    JavaScript,
    Other,
}

impl LiteralFlavor {
    pub(super) fn for_path(path: &str) -> Self {
        match path
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase())
            .as_deref()
        {
            Some("rs") => Self::Rust,
            Some("js" | "jsx" | "ts" | "tsx" | "mjs" | "mts" | "cjs" | "cts") => Self::JavaScript,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy)]
enum Region {
    Raw(usize),
    Quoted(u8),
    Template,
    Interpolation(usize),
    BlockComment(usize),
}

#[derive(Default)]
pub(super) struct LiteralScan(Vec<Region>);

impl LiteralScan {
    pub(super) fn is_open(&self) -> bool {
        !self.0.is_empty()
    }

    /// If a row starts inside a continued literal or comment, evaluate a closing brace
    /// after its terminator, but do not interpret its contents or trailing punctuation as a dedent.
    pub(super) fn structural_text<'a>(
        &mut self,
        text: &'a str,
        flavor: LiteralFlavor,
    ) -> Option<&'a str> {
        let continued = self.is_open();
        let starts_in_comment = matches!(self.0.first(), Some(Region::BlockComment(_)));
        let bytes = text.as_bytes();
        let mut i = 0;
        let mut continuation_end = 0;
        while i < bytes.len() {
            let rest = &bytes[i..];
            match self.0.last_mut() {
                Some(Region::Raw(hashes)) => {
                    if rest[0] == b'"'
                        && rest
                            .get(1..1 + *hashes)
                            .is_some_and(|prefix| prefix.iter().all(|&b| b == b'#'))
                    {
                        i += 1 + *hashes;
                        self.0.pop();
                    } else {
                        i += 1;
                    }
                }
                Some(Region::BlockComment(depth)) => {
                    if rest.starts_with(b"*/") {
                        *depth -= 1;
                        if *depth == 0 {
                            self.0.pop();
                        }
                        i += 2;
                    } else if flavor == LiteralFlavor::Rust && rest.starts_with(b"/*") {
                        *depth += 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                Some(Region::Quoted(quote)) => {
                    if rest[0] == *quote {
                        self.0.pop();
                    }
                    i += if rest[0] == b'\\' && rest.len() > 1 {
                        2
                    } else {
                        1
                    };
                }
                Some(Region::Template) => {
                    if rest[0] == b'`' {
                        self.0.pop();
                        i += 1;
                    } else if rest.starts_with(b"${") {
                        self.0.push(Region::Interpolation(1));
                        i += 2;
                    } else {
                        i += if rest[0] == b'\\' && rest.len() > 1 {
                            2
                        } else {
                            1
                        };
                    }
                }
                region => {
                    if rest.starts_with(b"//") {
                        break;
                    }
                    if rest.starts_with(b"/*") {
                        self.0.push(Region::BlockComment(1));
                        i += 2;
                    } else if rest[0] == b'/'
                        && flavor == LiteralFlavor::JavaScript
                        && let Some(len) = js_regex_len(&text[..i], rest)
                    {
                        i += len;
                    } else if flavor == LiteralFlavor::Rust
                        && let Some((hashes, len)) = rust_raw_open(bytes, i)
                    {
                        self.0.push(Region::Raw(hashes));
                        i += len;
                    } else {
                        match (rest[0], region) {
                            (b'{', Some(Region::Interpolation(depth))) => *depth += 1,
                            (b'}', Some(Region::Interpolation(depth))) => {
                                *depth -= 1;
                                if *depth == 0 {
                                    self.0.pop();
                                }
                            }
                            (b'`', _) if flavor == LiteralFlavor::JavaScript => {
                                self.0.push(Region::Template)
                            }
                            (b'"', _) => self.0.push(Region::Quoted(b'"')),
                            (b'\'', _) if flavor != LiteralFlavor::Rust => {
                                self.0.push(Region::Quoted(b'\''))
                            }
                            // In Rust a single quote may begin a lifetime instead.
                            (b'\'', _) => {
                                if let Some(end) = rust_char_end(&text[i + 1..]) {
                                    i += end;
                                }
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                }
            }
            if continued && continuation_end == 0 && self.0.is_empty() {
                continuation_end = i;
            }
        }
        if !continued {
            return Some(text.trim());
        }
        let suffix = (continuation_end > 0)
            .then(|| text[continuation_end..].trim_start_matches([';', ' ', '\t', ',']))?;
        (starts_in_comment || suffix.starts_with('}')).then_some(suffix)
    }
}

fn js_regex_len(before: &str, rest: &[u8]) -> Option<usize> {
    let before = before.trim_end();
    let last_word = before
        .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()?;
    // A regex literal is an expression. Distinguish it from division before
    // looking for its terminator, which may be escaped or lie inside [...].
    if !before.is_empty()
        && !before.ends_with(['(', '[', '{', '=', ',', ':', ';', '!', '&', '|', '?', '>'])
        && !matches!(last_word, "return" | "throw" | "yield" | "case" | "await")
    {
        return None;
    }
    let mut i = 1;
    let mut in_class = false;
    while i < rest.len() {
        match rest[i] {
            b'\\' => i += 1,
            b'[' => in_class = true,
            b']' => in_class = false,
            b'/' if !in_class => return Some(i + 1),
            _ => {}
        }
        i += 1;
    }
    None
}

fn rust_raw_open(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
        return None;
    }
    let rest = &bytes[i..];
    let prefix = if rest.starts_with(b"br") || rest.starts_with(b"cr") {
        2
    } else if rest[0] == b'r' {
        1
    } else {
        return None;
    };
    let hashes = rest[prefix..].iter().take_while(|&&b| b == b'#').count();
    (rest.get(prefix + hashes) == Some(&b'"')).then_some((hashes, prefix + hashes + 1))
}

fn rust_char_end(after_quote: &str) -> Option<usize> {
    let ch = after_quote.chars().next()?;
    let last = if ch == '\\' {
        match after_quote.as_bytes().get(1)? {
            b'u' => after_quote.find('}')? + 1,
            b'x' => 4,
            _ => 2,
        }
    } else {
        ch.len_utf8()
    };
    (after_quote.as_bytes().get(last) == Some(&b'\'')).then_some(last + 1)
}
