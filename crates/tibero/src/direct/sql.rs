//! The little that a client has to know about the text of a statement.

use super::charset::Charset;
use crate::Error;
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Code,
    /// A comment, a quoted name or a literal.
    Quoted,
    /// The inside of `N'…'`.
    National,
}

/// Splits a statement where quoting starts and ends.
fn parts(sql: &str) -> Vec<(Part, &str)> {
    let mut parts = Vec::new();
    let mut rest = sql;
    let mut code = 0;
    while let Some(next) = rest[code..].find(['\'', '"', '-', '/']) {
        let at = code + next;
        let tail = &rest[at..];
        let before = |count: usize| rest[..at].chars().rev().nth(count).map(|ch| ch.to_ascii_uppercase());
        let word = |ch: Option<char>| ch.is_some_and(|ch| ch.is_alphanumeric() || "_$#".contains(ch));
        // How much of `tail` opens the quoted part, and what closes it.
        let (kind, open, close) = if tail.starts_with("--") {
            (Part::Quoted, 0, Cow::Borrowed("\n"))
        } else if tail.starts_with("/*") {
            (Part::Quoted, 0, "*/".into())
        } else if tail.starts_with('"') {
            (Part::Quoted, 1, "\"".into())
        } else if let Some(inside) = tail.strip_prefix('\'') {
            let national = before(0) == Some('N') && !word(before(1));
            let own = before(0) == Some('Q') && (!word(before(1)) || (before(1) == Some('N') && !word(before(2))));
            match inside.chars().next().filter(|_| own) {
                Some(mark) => {
                    let mark = match mark {
                        '[' => ']',
                        '(' => ')',
                        '{' => '}',
                        '<' => '>',
                        other => other,
                    };
                    let kind = if before(1) == Some('N') { Part::National } else { Part::Quoted };
                    (kind, 1 + mark.len_utf8(), format!("{mark}'").into())
                }
                None => (if national { Part::National } else { Part::Quoted }, 1, "'".into()),
            }
        } else {
            code = at + 1;
            continue;
        };
        // The opening mark stays with the code when the inside is treated differently.
        let start = if kind == Part::National { at + open } else { at };
        let open = at + open.max(1);
        let end = rest
            .get(open..)
            .and_then(|inside| inside.find(&*close))
            .map_or(rest.len(), |end| open + end + if kind == Part::National { 0 } else { close.len() });
        let start = start.min(end);
        parts.push((Part::Code, &rest[..start]));
        parts.push((kind, &rest[start..end]));
        rest = &rest[end..];
        // The mark that closes a national literal must not open another one.
        code = if kind == Part::National { close.len().min(rest.len()) } else { 0 };
    }
    parts.push((Part::Code, rest));
    parts
}

/// Whether this is a block of procedural code. The server cannot prepare one without running it.
pub(super) fn is_block(sql: &str) -> bool {
    for (part, text) in parts(sql) {
        let text = text.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '(');
        match part {
            Part::Code if text.is_empty() => {}
            Part::Quoted if text.starts_with("--") || text.starts_with("/*") => {}
            Part::Code => {
                let word = text.split(|ch: char| !ch.is_alphanumeric() && ch != '_').next().unwrap_or("");
                return text.starts_with("<<")
                    || ["BEGIN", "DECLARE"].iter().any(|start| word.eq_ignore_ascii_case(start));
            }
            _ => return false,
        }
    }
    false
}

/// Whether this query locks the rows that it reads.
pub(crate) fn locks_rows(sql: &str) -> bool {
    let parts = parts(sql);
    let words = parts.iter().filter(|(part, _)| *part == Part::Code).flat_map(|(_, text)| {
        text.split(|ch: char| !ch.is_alphanumeric() && !"_$#".contains(ch)).filter(|word| !word.is_empty())
    });
    let words: Vec<_> = words.collect();
    words.windows(2).any(|pair| pair[0].eq_ignore_ascii_case("FOR") && pair[1].eq_ignore_ascii_case("UPDATE"))
}

/// The number of `?` in a block. For other statements the server says it.
pub(super) fn parameters(sql: &str) -> usize {
    parts(sql).iter().filter(|(part, _)| *part == Part::Code).map(|(_, text)| text.matches('?').count()).sum()
}

/// The text for the server, which expects `N'…'` in UTF-8 and the rest in its own character set.
pub(super) fn encode(sql: &str, charset: Charset) -> Result<Vec<u8>, Error> {
    if matches!(charset, Charset::Utf8) {
        return charset.encode(sql).map(Cow::into_owned);
    }
    let mut bytes = Vec::with_capacity(sql.len());
    for (part, text) in parts(sql) {
        match part {
            Part::National => bytes.extend(text.as_bytes()),
            _ => bytes.extend_from_slice(&charset.encode(text)?),
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_marks_in_the_code_are_parameters() {
        for (sql, count) in [
            ("BEGIN p(?, ?); END;", 2),
            ("BEGIN p('?', \"?\", ?); -- ?\n /* ? */ q(?); END;", 2),
            ("BEGIN p('it''s ?', q'[it's ?]', nq'!a'?!', N'?', ?); END;", 1),
            ("BEGIN x := 1-?/2; END;", 1),
            ("BEGIN p('?", 0),
            ("BEGIN p(q'", 0),
            ("BEGIN p('é?é', N'é?', ?) --é", 1),
        ] {
            assert_eq!(parameters(sql), count, "{sql}");
            assert_eq!(parts(sql).iter().map(|part| part.1).collect::<String>(), sql);
        }
    }

    #[test]
    fn blocks_are_recognised_behind_comments() {
        for sql in ["begin null; end;", " -- a\n/* b */ DECLARE x NUMBER; BEGIN NULL; END;", "<<a>> BEGIN NULL; END;"] {
            assert!(is_block(sql), "{sql}");
        }
        for sql in ["SELECT 1 FROM DUAL", "BEGINNING", "\"BEGIN\"", "", "/* BEGIN", "(SELECT 'BEGIN' FROM DUAL)"] {
            assert!(!is_block(sql), "{sql}");
        }
    }

    #[test]
    fn locking_queries_are_recognised() {
        for sql in ["SELECT 1 FROM T for /* x */ update", "SELECT A FROM T WHERE B='x' FOR\nUPDATE OF A NOWAIT"] {
            assert!(locks_rows(sql), "{sql}");
        }
        for sql in
            ["SELECT 'FOR UPDATE' FROM T", "SELECT \"FOR UPDATE\" FROM T -- for update", "SELECT FOR_UPDATE FROM T"]
        {
            assert!(!locks_rows(sql), "{sql}");
        }
    }

    #[test]
    fn national_literals_are_sent_in_utf_8() {
        let korean = Charset::from_number(2).unwrap();
        let mut expected = b"SELECT N'".to_vec();
        expected.extend("한".as_bytes());
        expected.extend(b"', '");
        expected.extend_from_slice(&korean.encode("한").unwrap());
        expected.extend(b"' FROM DUAL");
        assert_eq!(encode("SELECT N'한', '한' FROM DUAL", korean).unwrap(), expected);
        assert!(encode("SELECT N'é日' FROM DUAL", korean).is_ok());
    }
}
