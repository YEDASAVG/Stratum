//! Turns `LogQuery::text` into a safe FTS5 query (lite.md 4.3).
//!
//! Rules from the `LogQuery::text` docs: split on whitespace, every word must
//! match (AND), case-insensitive, whole word or start of a word, query syntax
//! taken literally, and a word with no letters or digits matches nothing.
//!
//! Each word is split further into its runs of letters and digits, the same
//! way the `unicode61` tokenizer splits stored messages, and every run
//! becomes a quoted prefix term (`"run"*`). User text is never spliced into
//! the query unquoted, so `NEAR`, `OR`, `-`, `:` and `*` are plain text. This
//! matches `logai_store::memory::MemoryStore` exactly.

/// What the text part of a query asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TextFilter {
    /// No text, or only whitespace: no filter.
    None,
    /// Some word has no letters or digits: the query matches no row.
    MatchNothing,
    /// An FTS5 `MATCH` expression.
    Fts(String),
}

pub(crate) fn text_filter(text: Option<&str>) -> TextFilter {
    let Some(text) = text else {
        return TextFilter::None;
    };
    let mut terms: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let mut runs = word
            .split(|c: char| !c.is_alphanumeric())
            .filter(|run| !run.is_empty())
            .peekable();
        if runs.peek().is_none() {
            return TextFilter::MatchNothing;
        }
        for run in runs {
            let term = format!("\"{}\"*", run.replace('"', "\"\""));
            if !terms.contains(&term) {
                terms.push(term);
            }
        }
    }
    if terms.is_empty() {
        TextFilter::None
    } else {
        TextFilter::Fts(terms.join(" AND "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_words_become_prefix_terms() {
        assert_eq!(
            text_filter(Some("  Connection refused ")),
            TextFilter::Fts("\"Connection\"* AND \"refused\"*".into())
        );
    }

    #[test]
    fn whitespace_or_none_is_no_filter() {
        assert_eq!(text_filter(None), TextFilter::None);
        assert_eq!(text_filter(Some("   \t\n")), TextFilter::None);
    }

    #[test]
    fn a_word_without_letters_or_digits_matches_nothing() {
        for text in ["\"", "*", "-", "connection \"", "' OR 1=1 --", "%", "{}"] {
            assert_eq!(
                text_filter(Some(text)),
                TextFilter::MatchNothing,
                "{text:?}"
            );
        }
    }

    #[test]
    fn query_syntax_is_literal() {
        assert_eq!(
            text_filter(Some("NEAR(connection refused)")),
            TextFilter::Fts("\"NEAR\"* AND \"connection\"* AND \"refused\"*".into())
        );
        assert_eq!(
            text_filter(Some("message:connection a\"b")),
            TextFilter::Fts("\"message\"* AND \"connection\"* AND \"a\"* AND \"b\"*".into())
        );
        assert_eq!(
            text_filter(Some("connection* NOT")),
            TextFilter::Fts("\"connection\"* AND \"NOT\"*".into())
        );
    }

    #[test]
    fn non_ascii_words_are_kept() {
        assert_eq!(
            text_filter(Some("日本語 привет")),
            TextFilter::Fts("\"日本語\"* AND \"привет\"*".into())
        );
    }
}
