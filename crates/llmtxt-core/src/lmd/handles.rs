//! View fields are tab-separated. Literal dollars are doubled so user text
//! can never accidentally expand a dictionary entry.
use super::EditConflict;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Handles {
    pub header: String,
    keys: HashMap<String, usize>,
}

fn delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | ',' | '<' | '>'
        )
}

impl Handles {
    fn handle(&mut self, word: &str, out: &mut String) {
        let next = self.keys.len();
        let index = self.keys.get(word).copied().unwrap_or_else(|| {
            self.keys.insert(word.into(), next);
            self.header.push_str(&format!("${next}\t{word}\n"));
            next
        });
        out.push_str(&format!("${index}"));
    }

    /// Intern a repeated cell only when it pays for its declaration.
    pub fn cell(&mut self, text: &str, copies: usize, out: &mut String) {
        let cost = 1 + self.keys.len().to_string().len();
        if !text.contains(['\n', '\t', '\r'])
            && (self.keys.contains_key(text)
                || text.len().saturating_sub(cost).saturating_mul(copies) > cost + 2 + text.len())
        {
            self.handle(text, out);
        } else {
            self.encode(text, out);
        }
    }

    pub fn encode(&mut self, text: &str, out: &mut String) {
        let mut rest = text;
        while !rest.is_empty() {
            let n = rest.find(delimiter).unwrap_or(rest.len());
            let (word, tail) = rest.split_at(n);
            if word.len() >= 24
                && (word.contains(['/', '\\'])
                    || word.bytes().all(|c| c.is_ascii_hexdigit())
                    || word.len() >= 32
                        && word
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')))
            {
                self.handle(word, out);
            } else {
                for c in word.chars() {
                    escape(c, out);
                }
            }
            let Some(separator) = tail.chars().next() else {
                break;
            };
            escape(separator, out);
            rest = &tail[separator.len_utf8()..];
        }
    }
}

fn escape(c: char, out: &mut String) {
    match c {
        '$' => out.push_str("$$"),
        '\\' => out.push_str("\\\\"),
        '\t' => out.push_str("\\t"),
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        _ => out.push(c),
    }
}

// Count expanded bytes across the entire write, including repeated handles.
pub(super) fn decode(
    raw: &str,
    values: &[&str],
    remaining: &mut usize,
) -> Result<String, EditConflict> {
    let invalid = || EditConflict::InvalidView;
    let mut out = String::new();
    let mut input = raw.chars().peekable();
    while let Some(c) = input.next() {
        let literal = match c {
            '\\' => match input.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some('\\') => '\\',
                _ => return Err(invalid()),
            },
            '$' if input.next_if_eq(&'$').is_some() => '$',
            '$' => {
                let mut index = 0usize;
                if !input.peek().is_some_and(char::is_ascii_digit) {
                    return Err(invalid());
                }
                while let Some(c) = input.next_if(char::is_ascii_digit) {
                    index = index
                        .checked_mul(10)
                        .and_then(|n| n.checked_add(c as usize - '0' as usize))
                        .ok_or_else(invalid)?;
                }
                let word = values.get(index).ok_or_else(invalid)?;
                *remaining = remaining.checked_sub(word.len()).ok_or_else(invalid)?;
                out.push_str(word);
                continue;
            }
            c => c,
        };
        *remaining = remaining
            .checked_sub(literal.len_utf8())
            .ok_or_else(invalid)?;
        out.push(literal);
    }
    Ok(out)
}
