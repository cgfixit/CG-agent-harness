//! The http(s) URLs a person wrote in a chat message, goal or `/browse` task.
//! Such a URL is one they named, so a read of it needs no further approval.

/// Scheme starts read per word: a word of thousands of `https://` still parses
/// a bounded number of candidates.
pub(crate) const MAX_URLS_PER_WORD: usize = 8;

/// Marks a URL pasted from markdown or prose can end in that are not its own.
const TRAILING_MARKS: [char; 19] = [
    '.', ',', ';', ':', '!', '?', ')', ']', '}', '>', '"', '\'', '`', '*', '_', '~', '”', '’', '»',
];

/// One-at-a-time strips per word; a longer run of marks still yields the
/// fully trimmed URL, so a word of thousands of `)` parses a bounded number
/// of candidates.
pub(crate) const MAX_TRAILING_STRIPS: usize = 8;

/// http(s) URLs written in `text`, as typed and with trailing punctuation or
/// markup trimmed. The scheme is found in any case (`HTTPS://`), as a URL
/// parser reads it. A word can hold more than one URL
/// (`[https://a/x](https://a/x)`, `https://a/x,https://b/y`,
/// `http://a/go?to=https://b/y`): each scheme start is read, up to
/// MAX_URLS_PER_WORD, both to the word's end and cut where the next starts.
/// Candidates are text, not yet parsed: the caller parses and compares them.
pub fn typed_urls(text: &str) -> impl Iterator<Item = &str> {
    text.split_whitespace().flat_map(|word| {
        // ASCII lowercasing keeps every byte offset.
        let lower = word.to_ascii_lowercase();
        let starts: Vec<usize> = lower
            .match_indices("http")
            .map(|(at, _)| at)
            .filter(|&at| lower[at..].starts_with("https://") || lower[at..].starts_with("http://"))
            .take(MAX_URLS_PER_WORD)
            .collect();
        let mut typed = Vec::with_capacity(starts.len() * 2);
        for (i, &at) in starts.iter().enumerate() {
            typed.push(&word[at..]);
            if let Some(&next) = starts.get(i + 1) {
                // What opens the next URL is not this one's: `](`, `,`, `=`.
                typed.push(word[at..next].trim_end_matches(['(', '[', '<', '{', '=']));
            }
        }
        typed.into_iter().flat_map(trimmed_candidates)
    })
}

/// Both the URL as typed and without trailing punctuation are the operator's
/// own text: `Function_(mathematics)` and `?q=hello!` keep their last
/// character, and `(https://a/b).` still yields `https://a/b`. A URL pasted
/// from markdown or prose ends in a backtick, emphasis marks or a typographic
/// quote (`web_command::with_https` strips the same wrappers from a command's
/// argument). A wrapper can end in the URL's own last character
/// (`` `…/Function_(mathematics)` ``, `[x](…/Set_(mathematics))`,
/// `**…/snake_case_**`), so each prefix with one more trailing mark stripped
/// is a candidate too, up to MAX_TRAILING_STRIPS, then the fully trimmed one.
/// Every candidate is a prefix of what the operator typed.
fn trimmed_candidates(url: &str) -> Vec<&str> {
    let full = url.trim_end_matches(TRAILING_MARKS);
    let mut prefixes = vec![url];
    let mut rest = url;
    while prefixes.len() <= MAX_TRAILING_STRIPS {
        let Some(next) = rest.strip_suffix(TRAILING_MARKS) else {
            break;
        };
        prefixes.push(next);
        rest = next;
    }
    if prefixes.last() != Some(&full) {
        prefixes.push(full);
    }
    prefixes
}
