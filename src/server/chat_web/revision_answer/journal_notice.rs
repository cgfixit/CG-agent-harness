//! Resolve structured fields only within the displayed edition and its matched correction.
use super::affiliation_addition::{
    addition_notice_matches, notice_role, question_urls, record_by_title, requested_notice,
};
use super::{contiguous, passage_index, verify, Citation, Passage};
use std::fmt::Write;

fn same_record(a: &Passage, b: &Passage) -> bool {
    !a.content_hash.is_empty() && a.content_hash == b.content_hash && a.url == b.url && a.source_id == b.source_id
}

fn consecutive<'a>(first: &'a Passage, shown: &'a [Passage]) -> Vec<&'a Passage> {
    let mut parts = vec![first];
    let mut current = first;
    while let Some(next) = shown.iter().find(|p| p.end > p.start && contiguous(current, p)) {
        parts.push(next);
        current = next;
    }
    parts
}

pub(super) fn issue_record(label: &str) -> Option<bool> {
    edition_label(label, &["issue", "date"])
}

pub(super) fn volume_issue_record(label: &str) -> Option<bool> {
    edition_label(&label.replace("volume and issue", "volume issue"), &["volume", "issue"])
}

pub(super) fn url_record(label: &str) -> Option<bool> {
    edition_label(label, &["url"])
}

pub(super) fn edition_label(label: &str, field: &[&str]) -> Option<bool> {
    let mut words = label.trim_end_matches(['?', '.', ':']).split_whitespace().map(|word| {
        word.strip_suffix("'s")
            .or_else(|| word.strip_suffix("’s"))
            .unwrap_or(word)
    });
    if !field.iter().all(|term| words.clone().any(|w| w == *term)) {
        return None;
    }
    let original = words.clone().any(|w| w == "original");
    let notice = words
        .clone()
        .any(|w| matches!(w, "notice" | "correction" | "erratum" | "addendum"));
    (original != notice
        && words.all(|w| {
            field.contains(&w)
                || ((field == ["url"] || field == ["title"]) && w == "record")
                || matches!(
                    w,
                    "the"
                        | "of"
                        | "original"
                        | "article"
                        | "paper"
                        | "journal"
                        | "publication"
                        | "notice"
                        | "correction"
                        | "erratum"
                        | "addendum"
                )
        }))
    .then_some(notice)
}

fn requested_edition(source: &Passage, question: &str, shown: &[Passage]) -> bool {
    let urls = question_urls(question);
    let notice = notice_role(source);
    if notice {
        if requested_notice(source, question, shown) {
            return true;
        }
        if shown.iter().any(|p| !notice_role(p)) {
            return false;
        }
    } else {
        let mut notices = shown.iter().filter(|p| notice_role(p));
        if urls.contains(&source.url.as_str()) {
            return notices
                .filter(|p| urls.contains(&p.url.as_str()))
                .all(|p| addition_notice_matches(source, p, shown));
        }
        if notices.any(|p| requested_notice(p, question, shown) && addition_notice_matches(source, p, shown)) {
            return true;
        }
    }
    urls.is_empty() && record_by_title(question, shown, notice).is_some_and(|target| same_record(target, source))
}

/// The URL is source metadata. Never copy a model-supplied link or a link inside body text.
pub(super) fn edition_source<'a>(notice: bool, question: &str, shown: &'a [Passage]) -> Option<(usize, &'a Passage)> {
    let mut candidates = shown.iter().enumerate().filter(|(_, p)| {
        !p.content_hash.is_empty() && notice_role(p) == notice && requested_edition(p, question, shown)
    });
    let (index, source) = candidates.next()?;
    candidates
        .all(|(_, p)| same_record(source, p))
        .then_some((index + 1, source))
}

/// The notice byline identifies its public issuer. Reporting an error to an editor is a different role.
pub(super) fn public_reporter_label(label: &str) -> bool {
    matches!(
        label.trim_end_matches(['?', '.']),
        "entity that publicly reported the correction"
            | "who publicly reported the correction"
            | "public reporter of the correction"
            | "who issued the correction notice"
    )
}

/// A short journal-and-pagination selection belongs to the named edition only in its
/// publisher's citation block. The complete source line still passes normal quotation verification.
pub(super) fn volume_issue_citation(
    notice: bool,
    selection: &Citation,
    question: &str,
    shown: &[Passage],
) -> Option<Citation> {
    let (_, edition) = edition_source(notice, question, shown)?;
    let selected_index = passage_index(&selection.id, shown)?;
    let selected = &shown[selected_index];
    if !same_record(selected, edition)
        || selection.quote.is_empty()
        || selected.text.match_indices(&selection.quote).count() != 1
    {
        return None;
    }
    let title = edition.title.split('|').next()?.trim().replace(['"', '’'], "'");
    if title.is_empty() {
        return None;
    }
    let mut candidate = None;
    for (index, p) in shown.iter().enumerate().filter(|(_, p)| same_record(p, edition)) {
        let mut lines = p.text.lines().map(str::trim).filter(|s| !s.is_empty());
        while let Some(line) = lines.next() {
            if line != "How to Cite" {
                continue;
            }
            if index != selected_index || candidate.is_some() {
                return None;
            }
            let first = lines.next()?;
            let reference = if first == "[1]" { lines.next()? } else { first };
            let (author, rest) = reference.split_once(", “")?;
            let (subject, journal) = rest.rsplit_once("”, ")?;
            let subject = subject.replace(['‘', '’'], "'");
            let genre = if notice { ": Erratum" } else { ": Scientific paper" };
            static VOLUME_ISSUE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r"(?i)^.+, (vol\. ([1-9][0-9]*), no\. ([1-9][0-9]*))(?:,|\.|$)")
                    .expect("publisher citation volume and issue")
            });
            let values = VOLUME_ISSUE.captures(journal)?;
            let quote = selection.quote.as_str();
            if author.is_empty() || (subject != title && subject.strip_suffix(genre) != Some(title.as_str())) {
                return None;
            }
            if quote != reference && quote != journal && quote != &values[1] {
                // Some publishers also expose the same numbers under the Issue heading.
                let field = format!("Vol. {} No. {} (", &values[2], &values[3]);
                let year = quote.strip_prefix(&field)?.strip_suffix(')')?;
                if year.len() != 4
                    || !year.bytes().all(|c| c.is_ascii_digit())
                    || p.text
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .skip_while(|s| *s != "Issue")
                        .nth(1)
                        != Some(quote)
                {
                    return None;
                }
            }
            candidate = Some(Citation {
                id: selection.id.clone(),
                quote: reference.into(),
            });
        }
    }
    candidate.or_else(|| numbered_issue_citation(selection, selected, shown, &title))
}

// A numbered issue next to a DOI can be the edition's citation or a reference.
// Require one publication-history block for the record and its edition DOI when exposed in the URL.
fn numbered_issue_citation(
    selection: &Citation,
    selected: &Passage,
    shown: &[Passage],
    title: &str,
) -> Option<Citation> {
    let mut found = None;
    for p in shown.iter().filter(|p| same_record(p, selected)) {
        let Some(date) = super::publication_line(p) else {
            continue;
        };
        let mut lines = p.text.lines().map(str::trim).filter(|s| !s.is_empty()).peekable();
        let mut line_index = 0;
        while let Some(line) = lines.next() {
            let first = line_index == 0;
            line_index += 1;
            let Some((citation, doi)) = line.rsplit_once(" https://doi.org/") else {
                continue;
            };
            let work = if let Some(cited) = citation.strip_prefix("Citation: ") {
                if p.start != 0 || lines.peek() != Some(&date) {
                    continue;
                }
                cited.split_once(") ")?.1
            } else {
                if !first || p.start == 0 || !lines.peek().is_some_and(|s| s.starts_with("Editor:")) {
                    continue;
                }
                citation
            };
            // publication_line binds the editor and history to the title-bearing citation on non-header slices.
            if found.is_some() || !std::ptr::eq(p, selected) || citation != selection.quote {
                return None;
            }
            let url = url::Url::parse(&p.url).ok()?;
            let edition_doi = url.query_pairs().find(|(key, _)| key == "id").map(|(_, value)| value);
            if edition_doi
                .as_deref()
                .is_some_and(|id| id.starts_with("10.") && !id.eq_ignore_ascii_case(doi))
                || matches!(url.host_str(), Some("doi.org" | "dx.doi.org"))
                    && !url.path().trim_start_matches('/').eq_ignore_ascii_case(doi)
            {
                return None;
            }
            static NUMBERED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r"^(.+)\. [^:]+? [1-9][0-9]*\([1-9][0-9]*\): .+$").expect("numbered journal issue")
            });
            let subject = NUMBERED.captures(work)?.get(1)?.as_str();
            let words = |c: char| !c.is_alphanumeric();
            if !subject
                .split(words)
                .filter(|w| !w.is_empty())
                .eq(title.split(words).filter(|w| !w.is_empty()))
            {
                return None;
            }
            found = Some(selection.clone());
        }
    }
    found
}

// The publisher's own citation and the article-header byline must agree within one snapshot.
fn notice_byline(notice: &Passage, shown: &[Passage]) -> Option<Citation> {
    let mut headers = shown
        .iter()
        .filter(|p| same_record(p, notice) && p.start == 0)
        .filter_map(|p| {
            p.text
                .split_once("# Main Article Content")?
                .1
                .lines()
                .map(str::trim)
                .find(|s| !s.is_empty())
        });
    let byline = headers.next()?;
    if headers.next().is_some() {
        return None;
    }
    let title = notice.title.split('|').next()?.trim().replace('"', "'");
    let mut found = None;
    for (index, p) in shown.iter().enumerate().filter(|(_, p)| same_record(p, notice)) {
        let mut lines = p.text.lines().map(str::trim).filter(|s| !s.is_empty());
        for line in lines.by_ref() {
            if line == "How to Cite" {
                break;
            }
        }
        let Some(reference) = lines.find(|s| *s != "[1]") else {
            continue;
        };
        let Some((issuer, rest)) = reference.split_once(", “") else {
            continue;
        };
        let Some((subject, _)) = rest.split_once("”, ") else {
            continue;
        };
        let subject = subject.replace(['‘', '’'], "'");
        let title = title.replace('’', "'");
        if issuer != byline || (subject != title && subject.strip_suffix(": Erratum") != Some(&title)) {
            continue;
        }
        let citation = Citation {
            id: format!("S{}", index + 1),
            quote: reference.into(),
        };
        if verify(&citation, shown).is_some() {
            if found.is_some() {
                return None;
            }
            found = Some(citation);
        }
    }
    found
}

fn direct_issuer_statement(text: &str) -> bool {
    let folded = text.to_ascii_lowercase();
    let Some((subject, target)) = folded
        .split_once(" published ")
        .or_else(|| folded.split_once(" issued "))
    else {
        return false;
    };
    matches!(
        subject,
        "the journal" | "the journal editors" | "the publisher" | "journal management"
    ) && matches!(target, "this correction." | "this erratum." | "the correction notice.")
}

pub(super) fn public_reporter(
    selection: &Citation,
    unstated: bool,
    question: &str,
    shown: &[Passage],
) -> Option<Citation> {
    let selected = &shown[verify(selection, shown)?.first];
    let (_, notice) = edition_source(true, question, shown)?;
    if shown
        .iter()
        .any(|p| same_record(p, notice) && p.start == 0 && p.text.lines().any(|l| l.trim() == "# Main Article Content"))
    {
        if !same_record(selected, notice) {
            return None;
        }
        if !unstated && direct_issuer_statement(&selection.quote) {
            return Some(selection.clone());
        }
        let citation = notice_byline(notice, shown)?;
        let issuer = citation.quote.split_once(", “")?.0;
        let byline_selection = selection.quote == issuer
            || selection
                .quote
                .strip_prefix("# Main Article Content")
                .is_some_and(|rest| rest.trim() == issuer);
        return (selection.quote == citation.quote
            || byline_selection
            || (unstated && selection.quote.starts_with("This corrects the article ")))
        .then_some(citation);
    }
    if unstated {
        return None;
    }
    if same_record(selected, notice) && !selection.quote.contains(") ") {
        // Preserve direct statements on the notice. Bibliographic selections must match its own citation.
        return Some(selection.clone());
    }
    if !same_record(selected, notice)
        && !edition_source(false, question, shown).is_some_and(|(_, original)| same_record(selected, original))
    {
        return None;
    }
    let title = notice.title.split(" | ").next()?.trim();
    let mut result: Option<Citation> = None;
    for (index, passage) in shown.iter().enumerate().filter(|(_, p)| same_record(p, notice)) {
        for line in passage.text.lines().map(str::trim) {
            let Some(reference) = line.strip_prefix("Citation: ") else {
                continue;
            };
            let reference = reference.split(" https://doi.org/").next()?.trim_end();
            let Some((author_year, cited_title)) = reference.split_once(") ") else {
                continue;
            };
            let Some((author, year)) = author_year.rsplit_once(" (") else {
                continue;
            };
            if author.trim().is_empty()
                || year.len() != 4
                || !year.bytes().all(|b| b.is_ascii_digit())
                || !cited_title
                    .strip_prefix(title)
                    .is_some_and(|tail| tail.starts_with('.'))
                || !selection
                    .quote
                    .get(selection.quote.len().saturating_sub(reference.len())..)
                    .is_some_and(|listed| listed.eq_ignore_ascii_case(reference))
            {
                continue;
            }
            let citation = Citation {
                id: format!("S{}", index + 1),
                quote: format!("Citation: {reference}"),
            };
            if verify(&citation, shown).is_some() {
                if result.as_ref().is_some_and(|prior| prior.quote != citation.quote) {
                    return None;
                }
                result = Some(citation);
            }
        }
    }
    result
}

fn affected_author_label(label: &str) -> bool {
    matches!(
        label.to_ascii_lowercase().as_str(),
        "affected author"
            | "affected author's full name"
            | "affected author’s full name"
            | "full name of affected author"
            | "full name of the affected author"
            | "author whose record changed"
            | "author with corrected affiliation"
    )
}

fn empty_layout_line(line: &str) -> &str {
    if line.bytes().all(|b| matches!(b, b' ' | b'\t')) {
        ""
    } else {
        line
    }
}

/// An explicit old and corrected list on one notice can identify one newly added institution.
fn listed_addition(
    selection: &Citation,
    source: &Passage,
    plan: &super::FactPlan,
    answer: &super::FactAnswer,
    shown: &[Passage],
) -> Option<Citation> {
    let inventory = plan.prompt();
    let mut authors = inventory
        .as_array()?
        .iter()
        .filter(|row| row["label"].as_str().is_some_and(affected_author_label));
    let id = authors.next()?["id"].as_u64()? as usize;
    if authors.next().is_some() {
        return None;
    }
    let super::FactEvidence::Cited {
        excerpt,
        attribution: None,
    } = super::parse_evidence(answer.unique_row(id)?)?
    else {
        return None;
    };
    if !same_record(&shown[verify(&excerpt, shown)?.first], source) {
        return None;
    }
    let mut result = None;
    for (offset, _) in source.text.match_indices("For author ") {
        let tail = &source.text[offset..];
        let mut block = tail.lines().map(str::trim).filter(|s| !s.is_empty());
        let Some(statement) = block.next() else {
            continue;
        };
        let Some(person) = statement
            .strip_prefix("For author ")
            .and_then(|text| text.strip_suffix(", additional affiliation is added."))
        else {
            continue;
        };
        let heading = format!("Corrected affiliation for {person}:");
        if person.is_empty()
            || ![person, statement, heading.as_str()].contains(&excerpt.quote.as_str())
            || !super::affiliation_addition::affiliation_subject_matches(&plan.question, person)
            || block.next() != Some("Previous affiliation was:")
        {
            continue;
        }
        let previous = block.next()?;
        if block.next() != Some(heading.as_str()) {
            continue;
        }
        let corrected = block.next()?;
        let added = corrected.strip_prefix(previous)?.strip_prefix(", ")?;
        let (number, institution) = added.split_once(' ')?;
        let (old_number, _) = previous.split_once(' ')?;
        if number.parse::<u32>().ok()? == old_number.parse::<u32>().ok()? || institution.is_empty() {
            continue;
        }
        let corrected_offset = tail.find(corrected)?;
        let proof = &tail[..corrected_offset + corrected.len()];
        let institution_offset = corrected_offset + corrected.len() - institution.len();
        // Only blank-line padding may vary. Keep every nonempty line exact
        // and emit only the verified source bytes.
        let first_line = selection.quote.lines().next()?;
        let selection_covers_addition = proof
            .match_indices(&selection.quote)
            .any(|(start, _)| start <= institution_offset && start + selection.quote.len() == proof.len())
            || proof.match_indices(first_line).any(|(start, _)| {
                start <= institution_offset
                    && (start == 0 || proof[..start].ends_with('\n'))
                    && proof[start..]
                        .lines()
                        .map(empty_layout_line)
                        .eq(selection.quote.lines().map(empty_layout_line))
            });
        if !selection_covers_addition {
            continue;
        }
        let citation = Citation {
            id: selection.id.clone(),
            quote: proof.into(),
        };
        if verify(&citation, shown).is_some() {
            if result.is_some() {
                return None;
            }
            result = Some(citation);
        }
    }
    result
}

/// A short selection can inherit only its own immediately preceding omission statement.
/// The affected-author row must independently select that same person on the requested notice.
pub(super) fn missing_affiliation(
    selection: &Citation,
    plan: &super::FactPlan,
    answer: Option<&super::FactAnswer>,
    shown: &[Passage],
) -> Option<Citation> {
    let selected = &shown[passage_index(&selection.id, shown)?];
    let (_, notice) = edition_source(true, &plan.question, shown)?;
    if !same_record(selected, notice) {
        return None;
    }
    let Some((before, institution)) = selection.quote.split_once(" is also affiliated with") else {
        if selection.quote.trim() != selection.quote || selection.quote.chars().count() > super::MAX_EXCERPT_CHARS {
            return None;
        }
        return listed_addition(selection, selected, plan, answer?, shown);
    };
    let source = &shown[verify(selection, shown)?.first];
    let person = before.rsplit_once(". ").map_or(before, |(_, subject)| subject);
    if person.is_empty()
        || institution.trim_matches([' ', ':', '.']).is_empty()
        || !super::affiliation_addition::affiliation_subject_matches(&plan.question, person)
    {
        return None;
    }
    let value = &selection.quote[before.len() - person.len()..];

    let inventory = plan.prompt();
    let mut authors = inventory
        .as_array()?
        .iter()
        .filter(|row| row["label"].as_str().is_some_and(affected_author_label));
    if let Some(row) = authors.next() {
        let author = answer?.unique_row(row["id"].as_u64()? as usize)?;
        let super::FactEvidence::Cited {
            excerpt,
            attribution: None,
        } = super::parse_evidence(author)?
        else {
            return None;
        };
        if authors.next().is_some()
            || !same_record(&shown[verify(&excerpt, shown)?.first], notice)
            || !(excerpt.quote == person || excerpt.quote == value || excerpt.quote.ends_with(&format!(". {value}")))
        {
            return None;
        }
    } else if value == selection.quote {
        return None;
    }
    if value != selection.quote {
        return super::affiliation_addition::states_missing_affiliation(&selection.quote).then(|| selection.clone());
    }
    let mut result: Option<Citation> = None;
    for (index, p) in shown.iter().enumerate().filter(|(_, p)| same_record(p, notice)) {
        let parts = consecutive(p, shown);
        let text: String = parts.iter().map(|part| part.text.as_str()).collect();
        for (offset, _) in text.match_indices(value) {
            // Anchor the expanded quotation to the selected occurrence in its verified passage range.
            if p.start + offset < source.start || p.start + offset >= source.end {
                continue;
            }
            let prefix = text[..offset].trim_end();
            let Some(before_period) = prefix.strip_suffix('.') else {
                continue;
            };
            let start = before_period.rfind(['.', '!', '?', '\n']).map_or(0, |i| i + 1);
            let prefix = text[start..offset].trim_start();
            let citation = Citation {
                id: format!("S{}", index + 1),
                quote: format!("{prefix}{value}"),
            };
            if super::affiliation_addition::states_missing_affiliation(&citation.quote)
                && verify(&citation, shown).is_some()
            {
                if result.as_ref().is_some_and(|prior| prior.quote != citation.quote) {
                    return None;
                }
                result = Some(citation);
            }
        }
    }
    result
}

fn explicit_fields_agree(source: &Passage, field: &str, shown: &[Passage]) -> bool {
    shown
        .iter()
        .filter(|p| same_record(p, source))
        .flat_map(|p| p.text.lines())
        .map(str::trim)
        .filter(|line| line.to_ascii_lowercase().starts_with("issue date"))
        .filter_map(super::super::evidence::journal_issue_line)
        .all(|line| line.as_str().trim() == field)
}

pub(super) fn explicit_issue_line(
    notice: bool,
    selection: &Citation,
    question: &str,
    shown: &[Passage],
) -> Option<Citation> {
    let source = &shown[passage_index(&selection.id, shown)?];
    if source.content_hash.is_empty()
        || notice_role(source) != notice
        || !requested_edition(source, question, shown)
        || !selection.quote.to_ascii_lowercase().starts_with("issue date")
        || super::super::evidence::journal_issue_line(&selection.quote)?
            .as_str()
            .trim()
            != selection.quote
        || !explicit_fields_agree(source, &selection.quote, shown)
    {
        return None;
    }
    verify(selection, shown)?;
    Some(selection.clone())
}

/// The archive article-history line can be in the next slice after its header.
pub(super) fn issue_line(notice: bool, question: &str, shown: &[Passage]) -> Option<Citation> {
    let header = shown
        .iter()
        .filter(|p| p.start == 0 && !p.content_hash.is_empty() && notice_role(p) == notice);
    let mut matches = header.filter(|p| {
        if notice {
            requested_notice(p, question, shown)
        } else {
            shown.iter().any(|n| {
                notice_role(n)
                    && requested_notice(n, question, shown)
                    && super::affiliation_addition::addition_notice_matches(p, n, shown)
            })
        }
    });
    let header = matches.next()?;
    if matches.any(|p| !same_record(header, p)) {
        return None;
    }
    let parts = consecutive(header, shown);
    let text: String = parts.iter().map(|p| p.text.as_str()).collect();
    let field = super::super::evidence::journal_issue_line(&text)?;
    if !explicit_fields_agree(header, field.as_str().trim(), shown) {
        return None;
    }
    let index = shown
        .iter()
        .position(|p| same_record(header, p) && p.start <= field.start() && field.end() <= p.end)?;
    let citation = Citation {
        id: format!("S{}", index + 1),
        quote: field.as_str().trim().into(),
    };
    verify(&citation, shown)?;
    Some(citation)
}

// A model-selected list clause can end at a semicolon inside the reporting
// sentence. Copy the verified full sentence, including the rest of the list.
pub(super) fn reporting_sentence(selection: &Citation, question: &str, shown: &[Passage]) -> Option<Citation> {
    let p = &shown[passage_index(&selection.id, shown)?];
    if !requested_notice(p, question, shown)
        || !selection.quote.starts_with("The authors contacted the editors ")
        || !selection.quote.ends_with(';')
        || !super::mentions_affiliation(&selection.quote)
    {
        return None;
    }
    let parts = consecutive(p, shown);
    let text: String = parts.iter().map(|p| p.text.as_str()).collect();
    let (prefix, tail) = text.split_once(&selection.quote)?;
    if prefix.len() >= p.text.len() {
        return None;
    }
    let end = tail.find(". ").or_else(|| tail.find(".\n"))?;
    let citation = Citation {
        id: selection.id.clone(),
        quote: format!("{}{}", selection.quote, &tail[..=end]),
    };
    verify(&citation, shown)?;
    Some(citation)
}

pub(super) fn write_numbered_addition(
    reply: &mut String,
    selections: &[Citation],
    question: &str,
    fact_label: &str,
    shown: &[Passage],
) -> Option<()> {
    let source = &shown[passage_index(&selections.first()?.id, shown)?];
    if !requested_notice(source, question, shown)
        || !selections.iter().all(|s| {
            passage_index(&s.id, shown).is_some_and(|i| same_record(source, &shown[i])) && verify(s, shown).is_some()
        })
    {
        return None;
    }
    // Do not reinterpret a specific person's affiliation as a collective question.
    let collective_request = question.split(['.', ';', '?', '!', '\n']).any(|clause| {
        let lower = clause.to_lowercase();
        super::mentions_affiliation(clause)
            && ["every author", "which authors", "all authors", "each author"]
                .iter()
                .any(|term| lower.contains(term))
    });
    if !collective_request || super::affiliation_comparison(question) {
        return None;
    }
    static ADDED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?im)^[ \t]*(?:[0-9]+\. )?Affiliation #([1-9][0-9]*) was added(?: as shown below)?[.:][ \t\r]*$",
        )
        .expect("added numbered affiliation")
    });
    static AUTHOR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^([\p{L}][\p{L}. '’\-]*) ([1-9][0-9]*(?:,[1-9][0-9]*)*)$").expect("numbered author byline")
    });
    static SEPARATOR: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r",\s+(?:and )?").expect("author boundary"));
    let mut result = None;
    for p in shown.iter().filter(|p| same_record(source, p)) {
        let parts = consecutive(p, shown);
        let text: String = parts.iter().map(|p| p.text.as_str()).collect();
        for cap in ADDED
            .captures_iter(&text)
            .filter(|cap| cap.get(0).is_some_and(|m| m.start() < p.text.len()))
        {
            // Require the marker, complete following byline and its matching numbered
            // affiliation in the same uninterrupted list. A later list cannot supply it.
            let marker = cap.get(0)?;
            let number = &cap[1];
            let mut lines = text[marker.end()..].lines().map(str::trim).filter(|l| !l.is_empty());
            let byline = lines.next()?;
            let mut people = Vec::new();
            for author in SEPARATOR.split(byline) {
                let entry = AUTHOR.captures(author.trim())?;
                if entry[2].split(',').any(|n| n == number) {
                    people.push(entry.get(1)?.as_str().trim());
                }
            }
            if people.is_empty() || !super::affiliation_addition::planned_people_match(fact_label, &people) {
                return None;
            }
            let mut institutions = lines
                .map_while(|line| {
                    let (num, name) = line.split_once(' ')?;
                    (num.bytes().all(|b| b.is_ascii_digit()) && !name.trim().is_empty()).then_some((num, line))
                })
                .filter(|(num, _)| *num == number);
            let institution = institutions.next()?.1;
            if institutions.next().is_some() || result.is_some() {
                return None;
            }
            if !selections.iter().all(|s| s.quote == byline || s.quote == institution) {
                return None;
            }
            let mut cites = Vec::new();
            for line in [marker.as_str().trim(), byline, institution] {
                let start = p.start + text.find(line)?;
                let i = shown
                    .iter()
                    .position(|a| same_record(source, a) && a.start <= start && start < a.end)?;
                let c = Citation {
                    id: format!("S{}", i + 1),
                    quote: line.to_owned(),
                };
                verify(&c, shown)?;
                cites.push(c);
            }
            result = Some((people.join(", "), cites));
        }
    }
    let (names, cites) = result?;
    writeln!(reply, "Reported addition for {names}\n").expect("write to String");
    for c in cites {
        verify(&c, shown)?.write(reply, &c);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::passage;
    use super::*;

    #[test]
    fn volume_issue_recovers_only_the_requested_editions_publisher_citation() {
        let original_suffix = "Journal, vol. 8, no. 2, pp. 1–9, Mar. 2024.";
        let later_suffix = "Journal, vol. 8, no. 3, pp. 10–11, Apr. 2024.";
        let original_line = format!("A. Author, “A map of the coast: Scientific paper”, {original_suffix}");
        let notice_line = format!("The Editors, “Correction: A map of the coast: Erratum”, {later_suffix}");
        let unrelated = "A. Author, “A map of the valley”, Journal, vol. 8, no. 9, pp. 55–60.";
        let mut original = passage(
            &format!("How to Cite\n[1]\n{original_line}\nIssue\nVol. 8 No. 2 (2024)\nReferences\n{unrelated}\n"),
            1200,
        );
        original.title = "A map of the coast | Journal".into();
        original.url = "https://example.org/original".into();
        let mut notice = passage(&format!("How to Cite\n{notice_line}\n"), 2300);
        notice.title = "Correction: A map of the coast | Journal".into();
        let question =
            "Compare the original https://example.org/original and the correction https://example.org/notice";
        let shown = [original, notice];
        let original_plan = super::super::FactPlan::parse(
            r#"{"facts":[{"label":"original article volume and issue","kind":"fact"}]}"#,
            question,
        )
        .unwrap();
        let answer = |id: &str, quote: &str| {
            serde_json::json!({"facts":[
                {"id":1,"result":"cited","excerpt":{"id":id,"quote":quote}}
            ]})
            .to_string()
        };
        // The same suffix is still refused by the general quote verifier.
        assert!(verify(
            &Citation {
                id: "S1".into(),
                quote: original_suffix.into()
            },
            &shown
        )
        .is_none());
        let result = original_plan.render(&answer("S1", original_suffix), &shown);
        assert!(result.contains(&format!(
            "> {original_line}\n\nSource [S1] https://example.org/original"
        )));
        for selection in ["vol. 8, no. 2", "Vol. 8 No. 2 (2024)"] {
            assert_eq!(original_plan.render(&answer("S1", selection), &shown), result);
        }
        let gap = "Unresolved in the retrieved evidence.";
        for (id, quote) in [
            ("S2", later_suffix),
            ("S2", notice_line.as_str()),
            ("S1", unrelated),
            ("S1", "vol. 8"),
        ] {
            assert!(original_plan.render(&answer(id, quote), &shown).ends_with(gap));
        }
        let mut wrong_title = shown.clone();
        wrong_title[0].text = format!("How to Cite\n{}\n", original_line.replace("coast", "valley"));
        assert!(original_plan
            .render(&answer("S1", original_suffix), &wrong_title)
            .ends_with(gap));
        let mut ambiguous = shown.clone();
        ambiguous[0].text.push_str(&format!("How to Cite\n{original_line}\n"));
        assert!(original_plan
            .render(&answer("S1", original_suffix), &ambiguous)
            .ends_with(gap));
    }

    #[test]
    fn numbered_issue_requires_the_editions_own_doi_and_publication_history() {
        let quote = "Citation: Editorial Staff (2015) Correction: Coastal measurements. Journal 10(1): e12.";
        let doi = "10.1234/e12";
        let citation = format!("{quote} https://doi.org/{doi}");
        let date = "Published: January 21, 2015";
        let url = format!("https://example.org/article?id={doi}");
        let question = format!("What is the correction volume and issue for {url}?");
        let plan = super::super::FactPlan::parse(
            r#"{"facts":[{"label":"correction volume and issue","kind":"fact"}]}"#,
            &question,
        )
        .unwrap();
        let render = |text: &str| {
            let mut record = passage(text, 0);
            record.title = "Correction: Coastal measurements | Journal".into();
            record.url.clone_from(&url);
            let answer = serde_json::json!({"facts":[{"id":1,"result":"cited","excerpt":{"id":"S1","quote":quote}}]});
            plan.render(&answer.to_string(), &[record])
        };
        let metadata = format!("{citation}\n{date}\n");
        assert!(render(&metadata).contains(&format!("> {quote}\n\nSource [S1] {url}")));
        for text in [
            metadata.replace(doi, "10.1234/other-edition"),
            format!("{date}\nReferences\n{citation}\n"),
            format!("{metadata}{metadata}"),
            format!("{metadata}References\n{quote} https://doi.org/10.1234/different\n"),
            format!("{metadata}References\n{citation}\n{date}\n"),
        ] {
            assert!(render(&text).ends_with("Unresolved in the retrieved evidence."));
        }
    }

    #[test]
    fn issue_field_requires_one_identified_record_and_a_date_in_its_own_history() {
        assert_eq!(issue_record("date of original journal issue"), Some(false));
        assert_eq!(issue_record("correction notice issue date"), Some(true));
        assert_eq!(issue_record("original article’s issue date"), Some(false));
        assert_eq!(issue_record("original article issue date?"), Some(false));
        for unrelated in [
            "original tissue date",
            "original issue date dispute",
            "original and correction issue date",
        ] {
            assert_eq!(issue_record(unrelated), None);
        }
        let mut article = passage(". 2021 Apr 23;220(5):e1. doi: 10.1083/example\nArticle notes\n", 0);
        article.title = "Example paper on mapping".into();
        article.url = "https://example.org/article".into();
        let history = "Received 2020 Oct 1; Collection date 2021 May 3.";
        let mut rest = article.clone();
        rest.start = article.end;
        rest.text = format!("{history}\nPMCID: PMC12\n");
        rest.end = rest.start + rest.text.len();
        let mut notice = passage(
            ". 2021 Jun 22;220(8):e2. doi: 10.1083/notice\nArticle notes\nCollection date 2021 Aug 2.\nPMCID: PMC34\n",
            0,
        );
        notice.title = format!("Correction: {}", article.title);
        let question = "Compare https://example.org/article and https://example.org/notice";
        let mut shown = [article, rest, notice];
        assert_eq!(
            issue_line(true, question, &shown).unwrap().quote,
            "Collection date 2021 Aug 2."
        );
        assert_eq!(issue_line(false, question, &shown).unwrap().quote, history);
        shown[1].content_hash = "previous publication snapshot".into();
        assert!(issue_line(false, question, &shown).is_none());
        assert!(issue_line(false, question, &shown[..1]).is_none());
    }

    #[test]
    fn explicit_issue_date_keeps_its_edition_and_does_not_need_a_connected_header() {
        let mut header = passage("Title and online date.\n", 0);
        header.title = "Paper about mapping new measurements".into();
        header.url = "https://example.org/article".into();
        let mut field = passage("Online date 2021 Apr 23.\nIssue date 2021 May 3.\n", 1400);
        field.title.clone_from(&header.title);
        field.url.clone_from(&header.url);
        let selected = Citation {
            id: "S2".into(),
            quote: "Issue date 2021 May 3.".into(),
        };
        let question = "Give the original article's issue date for https://example.org/article";
        let shown = [header.clone(), field.clone()];
        assert!(explicit_issue_line(false, &selected, question, &shown).is_some());
        assert!(explicit_issue_line(
            false,
            &selected,
            "Paper about mapping new measurements: issue date?",
            &shown
        )
        .is_some());
        assert!(explicit_issue_line(true, &selected, question, &shown).is_none());
        assert!(explicit_issue_line(false, &selected, "Compare https://example.org/different", &shown).is_none());
        let online = Citation {
            id: "S2".into(),
            quote: "Online date 2021 Apr 23.".into(),
        };
        assert!(explicit_issue_line(false, &online, question, &shown).is_none());
        let mut notice = field.clone();
        notice.title = format!("Correction: {}", header.title);
        notice.url = "https://example.org/notice".into();
        let only = [notice];
        let single = Citation {
            id: "S1".into(),
            quote: selected.quote.clone(),
        };
        assert!(explicit_issue_line(
            true,
            &single,
            "Give the issue date of https://example.org/notice",
            &only
        )
        .is_some());
        let mut conflicting = field.clone();
        conflicting.text = "Issue date 2021 Jun 7.".into();
        conflicting.start = 2500;
        conflicting.end = conflicting.start + conflicting.text.len();
        assert!(explicit_issue_line(false, &selected, question, &[header, field, conflicting]).is_none());
    }

    #[test]
    fn listed_addition_normalizes_only_blank_padding_and_renders_source_bytes() {
        let statement = "For author Ada Lee, additional affiliation is added.";
        let source = format!(
            "{statement}\n\nPrevious affiliation was:\n\n1 Old lab\n\nCorrected affiliation for Ada Lee: \n\n \n1 Old lab, 2 New lab"
        );
        let mut notice = passage(&format!("{source}\n"), 0);
        notice.title = "Erratum: The measurements".into();
        let plan = super::super::FactPlan::parse(
            r#"{"facts":[{"label":"Full name of affected author","kind":"fact"},{"label":"Missing affiliation","kind":"fact"}]}"#,
            "What affiliation was missing? See https://example.org/notice.",
        ).unwrap();
        let answer = |value: &str, id: &str| {
            serde_json::json!({"facts":[
                {"id":1,"result":"cited","excerpt":{"id":"S1","quote":statement}},
                {"id":2,"result":"cited","excerpt":{"id":id,"quote":value}}
            ]})
            .to_string()
        };
        let model = "Corrected affiliation for Ada Lee: \n \n \n1 Old lab, 2 New lab";
        assert!(plan
            .render(&answer(model, "S1"), &[notice.clone()])
            .contains("1 Old lab, 2 New lab"));
        for (value, id) in [
            (model.replace("New lab", "Different lab"), "S1"),
            (model.replace("Ada Lee", "Nora Fox"), "S1"),
            (model.into(), "S2"),
        ] {
            assert!(plan
                .render(&answer(&value, id), &[notice.clone()])
                .ends_with("Unresolved in the retrieved evidence."));
        }
    }

    #[test]
    fn numbered_addition_binds_every_author_to_the_added_institution_in_one_notice() {
        let question = "From https://example.org/notice give every author who gained the added affiliation.";
        let marker = "1. Affiliation #5 was added as shown below:";
        let byline = "Ada Lee 1,5 , Bo Li 1,5 , Ray Wu 1 , June Ho 1,5 , Eva Park 3,4 , and Dee Cole 1,2,5";
        let value = "5 Example Research Institute, College Park, MD";
        let left = format!("{marker}\n{byline}\n1 Previous Institute\n");
        let records = [passage(&left, 0), passage(&format!("{value}\n"), left.len())];
        let picks = [
            Citation {
                id: "S1".into(),
                quote: byline.into(),
            },
            Citation {
                id: "S2".into(),
                quote: value.into(),
            },
        ];
        let render = |picks: &[Citation], shown: &[Passage]| {
            let mut answer = String::new();
            write_numbered_addition(
                &mut answer,
                picks,
                question,
                "authors who gained the added affiliation",
                shown,
            );
            answer
        };
        let resolved = render(&picks, &records);
        assert!(resolved.starts_with("Reported addition for Ada Lee, Bo Li, June Ho, Dee Cole\n"));
        for field in [marker, byline, value, "Source [S1]", "Source [S2]"] {
            assert!(resolved.contains(field));
        }
        let mut other = records.clone();
        other[1].content_hash = "different snapshot".into();
        assert!(render(&picks, &other).is_empty());
        let mut other = records.clone();
        other[1].url = "https://example.org/unrelated".into();
        assert!(render(&picks, &other).is_empty());
        assert!(render(
            &[Citation {
                id: "S1".into(),
                quote: "Ray Wu 1".into()
            }],
            &records
        )
        .is_empty());
        let mut answer = String::new();
        assert!(write_numbered_addition(
            &mut answer,
            &picks,
            "From https://example.org/notice: What affiliation was added for Michael G. Hanna IV? List every author on the article.",
            "added affiliation",
            &records
        )
        .is_none());
        assert!(answer.is_empty());
        let wrong = records.map(|mut p| {
            p.text = p.text.replace("Affiliation #5", "Affiliation #9");
            p
        });
        assert!(render(&picks, &wrong).is_empty());
    }

    #[test]
    fn reporting_clause_expands_only_to_the_bound_notices_full_sentence() {
        let question = "Who reported the affiliation correction at https://example.org/notice?";
        let clause = "The authors contacted the editors to request these changes: (1) add the missing affiliation;";
        let full = format!("{clause} (2) amend acknowledgments.");
        let p = passage(&format!("{full} The editor later amended the text."), 0);
        let selected = Citation {
            id: "S1".into(),
            quote: clause.into(),
        };
        assert_eq!(
            reporting_sentence(&selected, question, std::slice::from_ref(&p))
                .unwrap()
                .quote,
            full
        );
        assert!(reporting_sentence(&selected, "Who reported https://example.org/unrelated?", &[p]).is_none());
    }
}
