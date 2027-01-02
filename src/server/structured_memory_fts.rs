//! Bounded FTS5 MATCH builder for structured-memory facts.
//!
//! Natural-language input is tokenized, length-capped, and quoted. Field
//! prefixes (`title:` / `value:` / `tags:`) keep MATCH from treating the query
//! as a free FTS5 expression that could glue operators across rows. This is
//! not a secret scanner and not episode search.

const FTS_RESERVED: &[&str] = &["AND", "OR", "NOT", "NEAR"];

/// Split `raw` into alphanumeric tokens. Punctuation, quotes, FTS
/// operators, and column selectors are discarded — they never reach MATCH.
pub fn tokenize_query(raw: &str) -> Vec<String> {
    raw.split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty() && !is_reserved(token))
        .map(String::from)
        .collect()
}

fn is_reserved(token: &str) -> bool {
    FTS_RESERVED.iter().any(|word| token.eq_ignore_ascii_case(word))
}

pub fn quote_token(token: &str) -> String {
    format!("\"{}\"", token.replace('"', "\"\""))
}

/// Field-prefixed AND of quoted tokens. `None` means "match nothing" — never
/// a bare `*` or an unquoted operator string.
pub fn match_expression(tokens: &[String]) -> Option<String> {
    joined_expression(tokens, " AND ")
}

fn joined_expression(tokens: &[String], join: &str) -> Option<String> {
    if tokens.is_empty() {
        return None;
    }
    let clauses: Vec<String> = tokens
        .iter()
        .map(|token| {
            let quoted = quote_token(token);
            format!("(title: {quoted} OR value: {quoted} OR tags: {quoted})")
        })
        .collect();
    Some(clauses.join(join))
}

/// AND of every distinct word in `raw`, each whole. A clipped word would hide
/// the fact that stores it and a dropped one would widen the match, so the
/// caller bounds `raw` itself. A repeated word narrows nothing and bm25()
/// charges for every copy.
pub fn safe_match(raw: &str) -> Option<String> {
    match_expression(&distinct(tokenize_query(raw)))
}

fn distinct(mut tokens: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    tokens.retain(|token| seen.insert(token.to_lowercase()));
    tokens
}

/// Words a chat message uses to ask rather than to name a topic. A saved fact
/// rarely contains them, and each one kept would take one of the few token
/// slots and match unrelated facts ("before" in a coding lesson).
const PROMPT_STOP_WORDS: &[&str] = &[
    "a", "about", "after", "again", "all", "also", "am", "an", "and", "any", "are", "as", "at", "be", "been", "before",
    "but", "by", "can", "could", "did", "do", "does", "doing", "for", "from", "get", "give", "go", "got", "had", "has",
    "have", "he", "hello", "her", "here", "hey", "hi", "him", "his", "how", "i", "if", "in", "into", "is", "it", "its",
    "just", "know", "let", "like", "me", "mine", "my", "need", "now", "of", "ok", "okay", "on", "or", "our", "please",
    "question", "quick", "remember", "remind", "say", "she", "should", "so", "some", "tell", "than", "thanks", "that",
    "the", "their", "them", "then", "there", "these", "they", "this", "those", "to", "today", "up", "us", "want",
    "was", "we", "were", "what", "when", "where", "which", "who", "why", "will", "with", "would", "yes", "you", "your",
];

/// Chat contains question words absent from saved facts. Match any meaningful
/// term and let BM25 rank the bounded candidates; explicit keyword search stays AND.
/// The whole message is scanned; when it holds more distinct terms than
/// `max_tokens`, the longest are kept (earlier first among equals): a longer
/// word is usually the more specific one, whatever its position. A word over
/// `max_token_chars` (a pasted hash or base64) is dropped, not clipped: the
/// clipped prefix never equals the whole word a fact stores, and as one of the
/// longest it would take a slot first.
pub fn safe_prompt_match(raw: &str, max_tokens: usize, max_token_chars: usize) -> Option<String> {
    let mut tokens = tokenize_query(raw);
    tokens.retain(|token| token.chars().count() <= max_token_chars.max(1));
    tokens.retain(|token| !PROMPT_STOP_WORDS.iter().any(|word| token.eq_ignore_ascii_case(word)));
    // A repeated word would spend another of the few token slots on nothing new.
    let mut tokens = distinct(tokens);
    // Stable: equal lengths keep message order.
    tokens.sort_by_key(|token| std::cmp::Reverse(token.chars().count()));
    tokens.truncate(max_tokens);
    joined_expression(&tokens, " OR ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn punctuation_operators_quotes_and_unicode_cannot_alter_match() {
        assert_eq!(
            tokenize_query(r#"metric OR NEAR/3 "units" title:secret"#),
            vec!["metric", "3", "units", "title", "secret"]
        );
        assert_eq!(tokenize_query("AND OR NOT NEAR"), Vec::<String>::new());
        assert_eq!(tokenize_query("café-unité"), vec!["café", "unité"]);
        assert_eq!(tokenize_query("foo*bar^baz+quux"), vec!["foo", "bar", "baz", "quux"]);
        let expr = safe_match(r#"Prefer "metric" OR NEAR/3 units"#).unwrap();
        assert!(expr.contains("title: \"Prefer\""));
        assert!(expr.contains("value: \"metric\""));
        assert!(expr.contains("value: \"units\""));
        assert!(!expr.contains("NEAR"));
        assert!(!expr.contains(" OR NEAR"));
        assert!(!expr.contains("title:secret"));
        assert!(safe_match("AND OR NOT * ^ +").is_none());
        assert!(safe_match("").is_none());
    }

    #[test]
    fn prompt_match_spends_token_slots_on_distinct_words() {
        let expr = safe_prompt_match("use /web search and /web research to research hvac near Web", 4, 32).unwrap();
        // Distinct words: use, web, search, research, hvac ("near" is an FTS
        // operator). The four longest win; ties keep message order.
        for word in ["research", "search", "hvac", "use"] {
            assert_eq!(
                expr.matches(&format!("\"{word}\"")).count(),
                3,
                "{word} once per column: {expr}"
            );
        }
        assert!(!expr.contains("\"web\""), "{expr}");
        let expr = safe_prompt_match("web web WEB hvac", 2, 32).unwrap();
        assert!(expr.contains("\"hvac\"") && expr.contains("\"web\""), "{expr}");
    }

    /// Filler words take no slot, and a keyword late in a long message is
    /// still searched.
    #[test]
    fn prompt_match_skips_filler_and_reaches_late_keywords() {
        let message = "Hey, quick question before we start on the refactor today: which units do I like?";
        let tokens: Vec<String> = ["refactor", "start", "units"].iter().map(|t| t.to_string()).collect();
        assert_eq!(
            safe_prompt_match(message, 8, 32),
            joined_expression(&tokens, " OR "),
            "only the topic words remain"
        );
        let late = format!("{} units", "padding ".repeat(40));
        assert!(safe_prompt_match(&late, 2, 32).unwrap().contains("\"units\""));
        for filler in ["remind me of this", "that is like before today", "hey, quick question"] {
            assert_eq!(safe_prompt_match(filler, 8, 32), None, "{filler}");
        }
        // A word past the token cap could only match as a clipped fragment,
        // which never matches the whole word stored in a fact: it takes no slot.
        let shas: Vec<String> = (1..=8u32)
            .map(|i| format!("{:08x}", i.wrapping_mul(0x9e37_79b9)).repeat(5))
            .collect();
        let expr = safe_prompt_match(&format!("units {}", shas.join(" ")), 8, 32).unwrap();
        assert_eq!(expr, joined_expression(&["units".to_string()], " OR ").unwrap());
        assert_eq!(safe_prompt_match(&shas.join(" "), 8, 32), None);
        // Explicit keyword search keeps every word it is given.
        assert!(safe_match("before units").unwrap().contains("\"before\""));
    }

    #[test]
    fn tokens_are_distinct_and_quoted() {
        assert_eq!(safe_match("units Units metric units"), safe_match("units metric"));
        assert_eq!(quote_token(r#"say "hi""#), r#""say ""hi""""#);
    }
}
