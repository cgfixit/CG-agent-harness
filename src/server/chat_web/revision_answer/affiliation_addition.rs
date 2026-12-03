use super::{contiguous, identifies_pair, mentions_affiliation, passage_index, verify, Citation, Passage};

pub(super) fn affiliation_comparison(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("before and after") || lower.contains("before-and-after") {
        return true;
    }
    lower.split(['.', '?', '!', '\n']).any(|clause| {
        let lower = clause
            .replace("original article", "article")
            .replace("original paper", "paper")
            .replace("original publication date", "publication date");
        mentions_affiliation(clause)
            && lower.split(|c: char| !c.is_alphabetic()).any(|word| {
                matches!(
                    word,
                    "original"
                        | "old"
                        | "previous"
                        | "before"
                        | "versus"
                        | "vs"
                        | "compare"
                        | "comparison"
                        | "replaced"
                )
            })
    })
}

pub(in crate::server::chat_web) fn notice_role(passage: &Passage) -> bool {
    let title = passage.title.trim().to_ascii_lowercase();
    [
        "correction",
        "author correction",
        "publisher correction",
        "erratum",
        "corrigendum",
        "addendum",
    ]
    .iter()
    .any(|prefix| {
        title
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', ' ']))
    })
}

pub(super) fn addition_notice_matches(original: &Passage, notice: &Passage, shown: &[Passage]) -> bool {
    if original.url == notice.url {
        return false;
    }
    if identifies_pair(original, notice, shown) {
        return true;
    }
    // A descriptive erratum title can quote the original verbatim. Require the same DOI
    // in its explicit correction statement and the original's own header.
    let article_title = original.title.split('|').next().unwrap_or_default().trim();
    if notice_role(notice) && !article_title.is_empty() && notice.title.contains(&format!("\"{article_title}\"")) {
        let target = format!("This corrects the article “{article_title}”");
        if shown
            .iter()
            .filter(|p| p.url == original.url && p.content_hash == original.content_hash && p.start == 0)
            .flat_map(|p| p.text.lines())
            .filter_map(|line| {
                line.trim()
                    .strip_prefix("DOI:")?
                    .trim()
                    .strip_prefix("https://doi.org/")
            })
            .filter(|doi| doi.starts_with("10.") && doi.contains('/') && !doi.contains(char::is_whitespace))
            .any(|doi| {
                shown
                    .iter()
                    .filter(|p| p.url == notice.url && p.content_hash == notice.content_hash)
                    .flat_map(|p| p.text.lines())
                    .any(|line| {
                        line.trim().starts_with(&target)
                            && line
                                .split_whitespace()
                                .any(|word| word.strip_prefix("https://doi.org/") == Some(doi))
                    })
            })
        {
            return true;
        }
    }
    if !notice
        .title
        .trim()
        .strip_prefix("Correction for ")
        .and_then(|rest| rest.strip_suffix(original.title.trim()))
        .is_some_and(|authors| authors.ends_with(", "))
    {
        return false;
    }
    // An author-prefixed title is not enough: the visible notice must cite this article's DOI.
    static DOI: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"10\.[0-9]{4,9}/[^\s;,)]+").expect("publication DOI"));
    shown
        .iter()
        .filter(|p| p.url == original.url && p.content_hash == original.content_hash && p.start == 0)
        .any(|header| {
            header
                .text
                .lines()
                .filter(|line| line.to_ascii_lowercase().contains("doi:"))
                .any(|line| {
                    DOI.find_iter(line).any(|doi| {
                        shown
                            .iter()
                            .filter(|p| p.url == notice.url && p.content_hash == notice.content_hash)
                            .any(|p| {
                                DOI.find_iter(&p.text).any(|cited| {
                                    cited.as_str().trim_end_matches('.') == doi.as_str().trim_end_matches('.')
                                })
                            })
                    })
                })
        })
}

static URL: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r#"https?://[^\s<>\"]+"#).expect("question URL"));

pub(super) fn question_urls(question: &str) -> Vec<&str> {
    URL.find_iter(question)
        .map(|url| url.as_str().trim_end_matches(['.', ',', ';', '?', '!', ')', ']', '}']))
        .collect()
}

pub(super) fn requested_notice(source: &Passage, question: &str, shown: &[Passage]) -> bool {
    if !notice_role(source) {
        return false;
    }
    let urls = question_urls(question);
    if urls.contains(&source.url.as_str()) {
        return shown
            .iter()
            .filter(|p| urls.contains(&p.url.as_str()) && !notice_role(p))
            .all(|original| addition_notice_matches(original, source, shown));
    }
    if !urls.is_empty() {
        let mut candidates = shown
            .iter()
            .filter(|passage| urls.contains(&passage.url.as_str()) && !notice_role(passage));
        let Some(original) = candidates.next() else {
            return false;
        };
        if candidates.any(|passage| passage.url != original.url || passage.content_hash != original.content_hash) {
            return false;
        }
        return addition_notice_matches(original, source, shown);
    }
    record_by_title(question, shown, false).is_some_and(|original| addition_notice_matches(original, source, shown))
}

pub(super) fn record_by_title<'a>(question: &str, shown: &'a [Passage], notice: bool) -> Option<&'a Passage> {
    let significant = |text: &str| -> std::collections::BTreeSet<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .map(str::to_lowercase)
            .filter(|word| {
                word.chars().count() >= 3
                    && !crate::server::retrieval_ranking::is_stopword(word)
                    && !matches!(
                        word.as_str(),
                        "article" | "correction" | "original" | "paper" | "publication" | "record"
                    )
            })
            .collect()
    };
    let lower = question.to_lowercase();
    let question_terms = significant(question);
    // A complete operator-specified topic can identify a long article title.
    // Keep this fallback unique across different records, even if one title is longer.
    let topic = lower
        .split_once("paper on ")
        .or_else(|| lower.split_once("article on "))
        .and_then(|(_, rest)| rest.split(['.', '?', '!', ';', '\n']).next())
        .map(significant)
        .filter(|terms| terms.len() >= 4);
    let mut topic_record: Option<&Passage> = None;
    let mut ambiguous_topic = false;
    let mut candidates = Vec::new();
    for passage in shown.iter().filter(|passage| notice_role(passage) == notice) {
        if candidates.iter().any(|(_, _, prior): &(_, _, &Passage)| {
            prior.url == passage.url && prior.content_hash == passage.content_hash
        }) {
            continue;
        }
        let title_terms = significant(&passage.title);
        if topic.as_ref().is_some_and(|terms| terms.is_subset(&title_terms)) {
            if topic_record.is_some_and(|p| p.url != passage.url || p.content_hash != passage.content_hash) {
                ambiguous_topic = true;
            }
            topic_record = Some(passage);
        }
        let overlap = title_terms.intersection(&question_terms).count();
        let words: Vec<_> = passage.title.split_whitespace().collect();
        let prefix = words.len() >= 4 && lower.contains(&words[..words.len().min(5)].join(" ").to_lowercase());
        let substantial = overlap >= 4 && overlap.saturating_mul(2) >= title_terms.len();
        if prefix || substantial {
            candidates.push((prefix, overlap, passage));
        }
    }
    candidates.sort_by_key(|(prefix, overlap, _)| std::cmp::Reverse((*prefix, *overlap)));
    let Some((prefix, score, record)) = candidates.first() else {
        return topic_record.filter(|_| !ambiguous_topic);
    };
    if candidates
        .get(1)
        .is_some_and(|(other_prefix, other_score, _)| other_prefix == prefix && other_score == score)
    {
        return None;
    }
    Some(*record)
}

fn matches_requested_person(question: &str, person: &str) -> bool {
    static NAME_WORD: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\b\p{Lu}[\p{L}'’-]*").expect("capitalized name word"));
    URL.replace_all(question, " ")
        .split(['.', '?', '!', '\n'])
        .filter(|clause| mentions_affiliation(clause))
        .all(|clause| {
            let clause = clause.trim();
            NAME_WORD.find_iter(clause).all(|word| {
                let name = word
                    .as_str()
                    .strip_suffix("'s")
                    .or_else(|| word.as_str().strip_suffix("’s"))
                    .unwrap_or(word.as_str());
                let opening = word.start() == 0
                    && matches!(
                        name,
                        "What"
                            | "Which"
                            | "Whose"
                            | "Who"
                            | "Give"
                            | "Name"
                            | "Find"
                            | "Report"
                            | "For"
                            | "Was"
                            | "Did"
                            | "Does"
                            | "List"
                            | "Identify"
                            | "Please"
                            | "Using"
                            | "The"
                    );
                opening || person.split_whitespace().any(|part| part == name)
            })
        })
}

fn named_people(text: &str) -> Vec<&str> {
    static PERSON: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\p{Lu}[\p{L}’'-]+(?: \p{Lu}[\p{L}’'-]+){1,4}").expect("person name")
    });
    PERSON.find_iter(text).map(|name| name.as_str()).collect()
}

/// Bind explicit affiliation subjects without treating a paper's title or publisher as a person's name.
pub(super) fn affiliation_subject_matches(question: &str, person: &str) -> bool {
    static SUBJECT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        let name = r"\p{Lu}[\p{L}’'-]+(?: \p{Lu}[\p{L}’'-]+){1,4}";
        regex::Regex::new(&format!(
            r"(?i:affiliations?(?: (?:was|is) (?:missing|omitted))? (?:for|of) )(?P<after>{name})|(?P<before>{name})['’]s (?i:(?:(?:missing|omitted|additional) )?affiliation)"
        )).expect("named affiliation subject")
    });
    SUBJECT.captures_iter(question).all(|c| {
        if let Some(after) = c.name("after") {
            return after.as_str() == person;
        }
        let Some(before) = c.name("before") else {
            return false;
        };
        let named = before.as_str();
        named == person
            || named.split_once(' ').is_some_and(|(verb, rest)| {
                matches!(
                    verb,
                    "Give" | "Name" | "Identify" | "Describe" | "Was" | "Is" | "Did" | "Report"
                ) && rest == person
            })
    })
}

pub(super) fn planned_people_match(label: &str, people: &[&str]) -> bool {
    let requested = named_people(label);
    requested.is_empty()
        || requested.iter().all(|requested| {
            people
                .iter()
                .any(|person| person.to_lowercase() == requested.to_lowercase())
        })
}

/// Require the notice to connect an omission with an affirmative, named affiliation.
pub(super) fn states_missing_affiliation(quote: &str) -> bool {
    let Some((omission, value)) = quote.split_once(". ") else {
        return false;
    };
    let Some((subject, institution)) = value.split_once(" is also affiliated with") else {
        return false;
    };
    if !matches!(named_people(subject).as_slice(), [name] if *name == subject)
        || institution.trim_matches([' ', ':', '.']).is_empty()
    {
        return false;
    }
    static OMISSION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(?:one of the affiliations|one affiliation|an affiliation|the affiliation)(?: (?:for|of) (?P<owner>.+?))? (?:is|was) (?:omitted|missing|not indicated)$").expect("affiliation omission")
    });
    OMISSION.captures(omission).is_some_and(|c| {
        c.name("owner").is_none_or(|owner| {
            let owner = owner.as_str();
            static ORDINAL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r"^the [1-9][0-9]*(?:st|nd|rd|th) author$").expect("ordinal author")
            });
            owner == subject || ORDINAL.is_match(owner)
        })
    })
}

pub(super) fn reported_addition(
    selections: &[Citation],
    subjects: &[Citation],
    question: &str,
    fact_label: &str,
    shown: &[Passage],
) -> Option<Citation> {
    let source = &shown[passage_index(&selections.first()?.id, shown)?];
    if source.content_hash.is_empty()
        || !requested_notice(source, question, shown)
        || selections.iter().any(|citation| {
            passage_index(&citation.id, shown)
                .is_none_or(|index| shown[index].url != source.url || shown[index].content_hash != source.content_hash)
        })
    {
        return None;
    }
    static ADDITION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        let name = r"\p{Lu}[\p{L}’'-]+(?: \p{Lu}[\p{L}’'-]+){1,4}";
        let people = format!(r"{name}(?:(?:, |,? and ){name}){{0,11}}");
        regex::Regex::new(&format!(r"(?:The authors note that an|An) additional affiliation should be listed for (?P<people>{people})\.\s+The new affiliation should appear as (?P<institution>[^.!?\n]+)\.|(?P<direct_people>{people}) (?:has an additional affiliation with|added an affiliation with) (?P<direct_institution>[^.!?\n]+)\.")).expect("reported affiliation addition")
    });
    let mut selected: Option<Citation> = None;
    for (index, passage) in shown
        .iter()
        .enumerate()
        .filter(|(_, p)| p.url == source.url && p.content_hash == source.content_hash)
    {
        let mut texts = vec![passage.text.clone()];
        for right in shown.iter().filter(|right| contiguous(passage, right)) {
            texts.push(format!("{}{}", passage.text, right.text));
        }
        for text in texts {
            for capture in ADDITION.captures_iter(&text) {
                let quote = capture.get(0)?.as_str();
                let people_text = capture
                    .name("people")
                    .or_else(|| capture.name("direct_people"))?
                    .as_str();
                let people = named_people(people_text);
                let institution = capture
                    .name("institution")
                    .or_else(|| capture.name("direct_institution"))?
                    .as_str();
                if people.is_empty()
                    || !matches_requested_person(question, people_text)
                    || !planned_people_match(fact_label, &people)
                    || subjects.iter().any(|subject| {
                        verify(subject, shown).is_none() || !people.iter().any(|person| subject.quote.contains(person))
                    })
                {
                    continue;
                }
                // A complete sentence or numbered institution selects a span; fragments cannot.
                let supports = |citation: &Citation| {
                    let p = &shown[passage_index(&citation.id, shown).expect("checked selection")];
                    let numbered = citation.quote.split_once(' ').is_some_and(|(marker, value)| {
                        marker.len() == 1
                            && marker.chars().all(char::is_alphanumeric)
                            && value.strip_suffix(';') == Some(institution)
                    });
                    (quote.contains(&citation.quote) && verify(citation, shown).is_some())
                        || (numbered && p.text.contains(&citation.quote))
                };
                let excerpt = Citation {
                    id: format!("S{}", index + 1),
                    quote: quote.into(),
                };
                if selections.iter().any(|citation| citation.quote.contains(institution))
                    && selections.iter().all(supports)
                    && (selections.len() == 2 || selections[0].quote == quote)
                    && verify(&excerpt, shown).is_some()
                {
                    if selected.as_ref().is_some_and(|previous| previous.quote != quote) {
                        return None;
                    }
                    selected = Some(excerpt);
                }
            }
        }
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::super::{tests::passage, *};
    use super::{matches_requested_person, named_people, planned_people_match, requested_notice};

    const ADDITION_QUESTION: &str = "Find the original Giguère-Croteau PNAS paper on North America’s oldest boreal trees and its correction. Give the online and issue dates for each. Who reported the change, whose record changed and how? Who first discovered the omission? Cite the records and identify anything they leave unresolved.";
    const ADDITION_TITLE: &str = "North America’s oldest boreal trees are more efficient water users due to increased [CO2], but do not grow faster - PMC";
    const ADDITION_PERSON: &str =
        "The authors note that an additional affiliation should be listed for Igor Drobyshev.";
    const ADDITION_VALUE: &str = "The new affiliation should appear as Swedish University of Agricultural Sciences, Southern Swedish Forest Research Centre, SE-230 53 Alnarp, Sweden.";
    const ADDITION_LINE: &str = "h Swedish University of Agricultural Sciences, Southern Swedish Forest Research Centre, SE-230 53 Alnarp, Sweden;";

    fn addition_plan(question: &str) -> FactPlan {
        // The four captured planners all classified the added affiliation this way.
        let labels = [
            ("original publication online date", "fact"),
            ("original publication issue date", "fact"),
            ("correction notice online date", "fact"),
            ("correction notice issue date", "fact"),
            ("correcting actor", "correcting_actor"),
            ("author whose record changed", "fact"),
            ("nature of the correction", "fact"),
            ("new affiliation added", "affiliation_change"),
            ("who first discovered the omission", "fact"),
            ("original article citation", "fact"),
            ("correction article citation", "fact"),
            ("unresolved aspects of the correction", "fact"),
        ];
        let facts: Vec<_> = labels
            .iter()
            .map(|(label, kind)| serde_json::json!({"label":label,"kind":kind}))
            .collect();
        FactPlan::parse(&serde_json::json!({"facts":facts}).to_string(), question).unwrap()
    }

    fn addition_sources() -> Vec<Passage> {
        let original = Passage {
            url: "https://example.org/original".into(),
            title: ADDITION_TITLE.into(),
            ..passage(
                "Publication date: January 28, 2019. doi: 10.1234/original\nOriginal article record.",
                0,
            )
        };
        let header = Passage {
            title: format!("Correction for Giguère-Croteau et al., {ADDITION_TITLE}"),
            ..passage("Publication date: February 25, 2019.\nCorrection article record.\n", 0)
        };
        let body = Passage {
            text: format!(
                "Correction for the original article, doi: 10.1234/original\n{ADDITION_PERSON} {ADDITION_VALUE}\n"
            ),
            start: header.end,
            ..header.clone()
        };
        let body = Passage {
            end: body.start + body.text.len(),
            ..body
        };
        let table = Passage {
            text: format!("g Another institution; {ADDITION_LINE} i Another institution.\n"),
            start: body.end,
            ..header.clone()
        };
        let table = Passage {
            end: table.start + table.text.len(),
            ..table
        };
        vec![header, original.clone(), body, table, original.clone(), original]
    }

    fn addition_answer(native: bool) -> serde_json::Value {
        let (subject, value, table) = if native { ("S5", "S5", "S6") } else { ("S3", "S3", "S4") };
        let (first, second) = if native {
            (
                serde_json::json!({"id":value,"quote":ADDITION_VALUE}),
                serde_json::json!({"id":table,"quote":ADDITION_LINE}),
            )
        } else {
            (
                serde_json::json!({"id":table,"quote":ADDITION_LINE}),
                serde_json::json!({"id":value,"quote":ADDITION_VALUE}),
            )
        };
        serde_json::json!({"facts":[
            {"id":5,"result":"cited","excerpt":{"id":subject,"quote":ADDITION_PERSON}},
            {"id":6,"result":"cited","excerpt":{"id":subject,"quote":ADDITION_PERSON}},
            {"id":7,"result":"cited","excerpt":{"id":subject,"quote":ADDITION_PERSON}},
            {"id":8,"result":"cited","excerpt":first},
            {"id":9,"result":"cited","excerpt":second},
            {"id":10,"result":"gap"},
            {"id":11,"result":"gap"},
            {"id":12,"result":"cited","excerpt":{"id":if native {"S2"} else {"S1"},"quote":"Correction article record."}},
            {"id":13,"result":"gap"}
        ]})
    }

    #[test]
    fn captured_additions_report_the_complete_notice_without_shifting_neighboring_ids() {
        for capture in 0..4 {
            let native = capture == 3;
            let mut shown = addition_sources();
            if native {
                shown = vec![
                    shown[1].clone(),
                    shown[0].clone(),
                    shown[4].clone(),
                    shown[5].clone(),
                    shown[2].clone(),
                    shown[3].clone(),
                ];
            }
            let plan = addition_plan(ADDITION_QUESTION);
            let mut input = addition_answer(native);
            if capture == 2 {
                input["facts"][0]["result"] = "actor_unstated".into();
                input["facts"][2]["excerpt"]["quote"] = format!("{ADDITION_PERSON} {ADDITION_VALUE}").into();
            }
            let prompt = plan.prompt();
            assert_eq!(prompt[7]["kind"], "affiliation_addition_subject");
            assert_eq!(prompt[8]["kind"], "affiliation_addition_value");
            assert_eq!(prompt[9]["id"], 10);
            let rendered = plan.render(&input.to_string(), &shown);
            let block = rendered
                .split("**8. new affiliation added**")
                .nth(1)
                .unwrap()
                .split("**9.")
                .next()
                .unwrap();
            assert!(block.contains(&format!(
                "> {ADDITION_PERSON} {ADDITION_VALUE}\n\nSource [S{}]",
                if native { 5 } else { 3 }
            )));
            assert!(!block.contains("Original article") && !block.contains("Unresolved"));
            assert!(rendered.contains(concat!(
                "**9. who first discovered the omission**\n\n",
                "I could not identify who first discovered the problem from the passages inspected across 2 source records."
            )));
            assert!(rendered.contains("**11. correction article citation**\n\n> Correction article record."));
            assert_eq!(
                rendered.contains("leaves the correcting actor unverified"),
                capture == 2
            );
        }
    }

    #[test]
    fn reported_addition_keeps_same_snapshot_continuations_and_rejects_wrong_people() {
        let plan = addition_plan(ADDITION_QUESTION);
        let mut shown = addition_sources();
        shown[0].text.push_str("doi: 10.1234/original\n");
        let combined = format!("{ADDITION_PERSON} {ADDITION_VALUE}\n");
        let split = ADDITION_PERSON.len() + 20;
        shown[2].text = combined[..split].into();
        shown[2].end = shown[2].start + split;
        shown[3].text = combined[split..].into();
        shown[3].start = shown[2].end;
        shown[3].end = shown[3].start + shown[3].text.len();
        let mut input = addition_answer(false);
        input["facts"][3]["excerpt"] = serde_json::json!({"id":"S3","quote":ADDITION_PERSON});
        input["facts"][4]["excerpt"] = serde_json::json!({"id":"S4","quote":ADDITION_VALUE});
        let answer = plan.render(&input.to_string(), &shown);
        assert!(answer.contains(&format!("> {ADDITION_PERSON} {ADDITION_VALUE}\n\nSource [S3+S4]")));
        shown[3].content_hash = "other snapshot".into();
        assert!(plan
            .render(&input.to_string(), &shown)
            .contains("**8. new affiliation added**\n\nUnresolved"));

        let mut shown = addition_sources();
        let other_person = ADDITION_PERSON.replace("Igor Drobyshev", "Jane Smith");
        shown[2].text.push_str(&format!("{other_person}\n"));
        shown[2].end = shown[2].start + shown[2].text.len();
        input["facts"][3]["excerpt"] = serde_json::json!({"id":"S3","quote":other_person});
        input["facts"][4]["excerpt"] = serde_json::json!({"id":"S3","quote":ADDITION_VALUE});
        assert!(plan
            .render(&input.to_string(), &shown)
            .contains("**8. new affiliation added**\n\nUnresolved"));
        input["facts"][3]["excerpt"]["quote"] = "Igor Drobyshev.".into();
        assert!(plan
            .render(&input.to_string(), &shown)
            .contains("**8. new affiliation added**\n\nUnresolved"));
    }

    #[test]
    fn reported_addition_requires_the_requested_article_and_preserves_comparisons() {
        let mut shown = addition_sources();
        let input = addition_answer(false).to_string();
        for question in [
            "For https://example.org/unrelated what affiliation was added?",
            "For the unrelated marine biology experiment, what affiliation was added?",
        ] {
            assert!(addition_plan(question)
                .render(&input, &shown)
                .contains("**8. new affiliation added**\n\nUnresolved"));
        }
        for question in [
            "What was the original affiliation versus the new affiliation in the correction?",
            "Compare the affiliations before and after this correction.",
        ] {
            let plan = addition_plan(question);
            assert_eq!(plan.prompt()[7]["kind"], "affiliation_original");
            assert!(plan
                .render(&input, &shown)
                .contains("Unresolved in the retrieved evidence."));
            assert!(!plan.render(&input, &shown).contains("Reported addition"));
        }
        for p in shown.iter_mut().filter(|p| p.url == "https://example.org/notice") {
            p.title = "Correction notice - PMC".into();
        }
        assert!(addition_plan(ADDITION_QUESTION)
            .render(&input, &shown)
            .contains("**8. new affiliation added**\n\nUnresolved"));
        let mut shown = addition_sources();
        shown[1].title = "An unrelated biological field study - PMC".into();
        shown[4].title = shown[1].title.clone();
        shown[5].title = shown[1].title.clone();
        assert!(addition_plan(ADDITION_QUESTION)
            .render(&input, &shown)
            .contains("**8. new affiliation added**\n\nUnresolved"));
    }

    #[test]
    fn reported_addition_accepts_one_complete_citation_and_an_explicit_gap() {
        let plan = addition_plan("What affiliation was added for Igor Drobyshev in https://example.org/notice?");
        let shown = addition_sources();
        let mut input = addition_answer(false);
        for keep in [3, 4] {
            input["facts"][3] = serde_json::json!({"id":8,"result":"gap"});
            input["facts"][4] = serde_json::json!({"id":9,"result":"gap"});
            input["facts"][keep] = serde_json::json!({"id":keep+5,"result":"cited","excerpt":{"id":"S3","quote":format!("{ADDITION_PERSON} {ADDITION_VALUE}")}});
            assert!(plan
                .render(&input.to_string(), &shown)
                .contains("Reported addition in the correction notice"));
        }
        input["facts"][4]["excerpt"]["quote"] = ADDITION_VALUE.into();
        assert!(plan
            .render(&input.to_string(), &shown)
            .contains("**8. new affiliation added**\n\nUnresolved"));
    }

    #[test]
    fn named_notice_additions_bind_people_and_support_other_affirmative_wording() {
        let question =
            "Give the original paper date. What affiliation was added for Ada Rowan in https://example.org/notice.";
        let plan = FactPlan::parse(
            r#"{"facts":[{"label":"new affiliation added","kind":"affiliation_change"}]}"#,
            question,
        )
        .unwrap();
        for sentence in [
            "Ada Rowan has an additional affiliation with North Coast University.",
            "Ada Rowan added an affiliation with North Coast University.",
        ] {
            let shown = [passage(sentence, 0)];
            let mut input = serde_json::json!({"facts":[
                {"id":1,"result":"cited","excerpt":{"id":"S1","quote":sentence}},
                {"id":2,"result":"gap"}
            ]});
            assert!(plan
                .render(&input.to_string(), &shown)
                .contains(&format!("> {sentence}\n\nSource [S1]")));
            let wrong = sentence.replace("Ada Rowan", "Anne Martin");
            input["facts"][0]["excerpt"]["quote"] = wrong.clone().into();
            assert!(!plan
                .render(&input.to_string(), &[passage(&wrong, 0)])
                .contains("Reported addition"));
            input["facts"][0]["excerpt"]["quote"] = "The".into();
            input["facts"][1] = serde_json::json!({"id":2,"result":"cited","excerpt":{"id":"S1","quote":""}});
            assert!(!plan.render(&input.to_string(), &shown).contains("Reported addition"));
        }
        let mut shown = addition_sources();
        let wrong = "Anne Martin has an additional affiliation with North Coast University.";
        shown[2].text.push_str(&format!("{wrong}\n"));
        shown[2].end = shown[2].start + shown[2].text.len();
        let mut input = addition_answer(false);
        input["facts"][3]["excerpt"] = serde_json::json!({"id":"S3","quote":wrong});
        input["facts"][4] = serde_json::json!({"id":9,"result":"gap"});
        assert!(!addition_plan(ADDITION_QUESTION)
            .render(&input.to_string(), &shown)
            .contains("Reported addition"));
    }

    #[test]
    fn captured_multi_person_addition_binds_each_planned_member() {
        const TITLE: &str = "Sugar starvation-regulated MYBS2 and 14-3-3 protein interactions enhance plant growth, stress tolerance, and grain weight in rice";
        const SUBJECT: &str =
            "The authors note that an additional affiliation should be listed for Tuan-Hua David Ho and Su-May Yu.";
        const VALUE: &str = "The new affiliation should appear as Biotechnology Center, National Chung Hsing University, Taichung, 402 Taiwan, Republic of China.";
        let question = "I am reconstructing a correction to a PNAS plant-biology paper about sugar starvation, MYBS2, 14-3-3 protein interactions, plant growth, stress tolerance, and rice grain weight. Using public records, report the original article's dates, who reported the correction, every person whose affiliation changed and the complete affiliation that was added, and who first discovered the omission.";
        let plan = FactPlan::parse(
            r#"{"facts":[{"label":"Tuan-Hua David Ho added affiliation","kind":"affiliation_change"},{"label":"Su-May Yu added affiliation","kind":"affiliation_change"}]}"#,
            question,
        )
        .unwrap();
        let original = Passage {
            url: "https://example.org/original".into(),
            title: TITLE.into(),
            ..passage("doi: 10.1234/original\nOriginal article record.\n", 0)
        };
        let notice_text = format!("This corrects doi: 10.1234/original.\n{SUBJECT} {VALUE}\n");
        let notice = Passage {
            title: format!("Correction for Chen et al., {TITLE}"),
            ..passage(&notice_text, 0)
        };
        let answer = serde_json::json!({"facts":[
            {"id":1,"result":"cited","excerpt":{"id":"S2","quote":SUBJECT}},
            {"id":2,"result":"cited","excerpt":{"id":"S2","quote":VALUE}},
            {"id":3,"result":"cited","excerpt":{"id":"S2","quote":SUBJECT}},
            {"id":4,"result":"cited","excerpt":{"id":"S2","quote":VALUE}}
        ]});
        let shown = [original.clone(), notice.clone()];
        assert!(requested_notice(&notice, question, &shown));
        assert_eq!(
            named_people("Tuan-Hua David Ho and Su-May Yu"),
            ["Tuan-Hua David Ho", "Su-May Yu"]
        );
        assert!(matches_requested_person(question, "Tuan-Hua David Ho and Su-May Yu"));
        assert!(planned_people_match(
            "Tuan-Hua David Ho added affiliation",
            &["Tuan-Hua David Ho", "Su-May Yu"]
        ));
        let selections = [
            Citation {
                id: "S2".into(),
                quote: SUBJECT.into(),
            },
            Citation {
                id: "S2".into(),
                quote: VALUE.into(),
            },
        ];
        assert!(reported_addition(
            &selections,
            &[],
            question,
            "Tuan-Hua David Ho added affiliation",
            &shown
        )
        .is_some());
        let rendered = plan.render(&answer.to_string(), &shown);
        for label in ["Tuan-Hua David Ho added affiliation", "Su-May Yu added affiliation"] {
            let block = rendered
                .split(&format!("{label}**"))
                .nth(1)
                .expect("planned member")
                .split("**")
                .next()
                .unwrap();
            assert!(block.contains(SUBJECT), "{rendered}");
            assert!(block.contains(VALUE), "{rendered}");
            assert!(!block.contains("Unresolved"), "{rendered}");
        }

        let wrong_plan = FactPlan::parse(
            r#"{"facts":[{"label":"Tuan-Hua David Ho added affiliation","kind":"affiliation_change"},{"label":"Anne Martin added affiliation","kind":"affiliation_change"}]}"#,
            question,
        )
        .unwrap();
        let wrong = wrong_plan.render(&answer.to_string(), &[original, notice]);
        assert!(wrong.contains("**1. Tuan-Hua David Ho added affiliation**\n\nReported addition"));
        assert!(wrong.contains("**2. Anne Martin added affiliation**\n\nUnresolved"));
    }

    #[test]
    fn person_specific_rows_reject_cross_assigned_additions() {
        let question = "What affiliations were added in https://example.org/notice?";
        let plan = FactPlan::parse(
            r#"{"facts":[{"label":"Ada Rowan added affiliation","kind":"affiliation_change"},{"label":"Anne Martin added affiliation","kind":"affiliation_change"}]}"#,
            question,
        )
        .unwrap();
        let ada = "Ada Rowan has an additional affiliation with North Coast University.";
        let anne = "Anne Martin has an additional affiliation with South Coast University.";
        let shown = [passage(&format!("{ada}\n{anne}"), 0)];
        let crossed = serde_json::json!({"facts":[
            {"id":1,"result":"cited","excerpt":{"id":"S1","quote":anne}},
            {"id":2,"result":"gap"},
            {"id":3,"result":"cited","excerpt":{"id":"S1","quote":ada}},
            {"id":4,"result":"gap"}
        ]});
        let rendered = plan.render(&crossed.to_string(), &shown);
        assert_eq!(rendered.matches("Unresolved in the retrieved evidence.").count(), 2);
        assert!(!rendered.contains("Reported addition"));
    }

    #[test]
    fn a_better_matching_competing_original_cannot_be_discarded_before_notice_pairing() {
        let paired_title = "Coastal ecology kelp forest resilience report";
        let original = Passage {
            url: "https://example.org/original".into(),
            title: paired_title.into(),
            ..passage("doi: 10.1234/coastal\nOriginal record.\n", 0)
        };
        let sentence = "Ada Rowan has an additional affiliation with North Coast University.";
        let notice = Passage {
            title: format!("Correction for Rowan et al., {paired_title}"),
            ..passage(&format!("This corrects doi: 10.1234/coastal.\n{sentence}\n"), 0)
        };
        let competing = Passage {
            url: "https://example.org/competing".into(),
            title: "Coastal ecology kelp forest resilience warming experiment".into(),
            ..passage("doi: 10.1234/competing\nCompeting record.\n", 0)
        };
        let plan = FactPlan::parse(
            r#"{"facts":[{"label":"new affiliation added","kind":"affiliation_change"}]}"#,
            "What affiliation was added in the coastal ecology kelp forest resilience warming experiment?",
        )
        .unwrap();
        let answer = serde_json::json!({"facts":[
            {"id":1,"result":"cited","excerpt":{"id":"S3","quote":sentence}},
            {"id":2,"result":"gap"}
        ]});
        let rendered = plan.render(&answer.to_string(), &[competing, original, notice]);
        assert!(rendered.contains("Unresolved in the retrieved evidence."));
        assert!(!rendered.contains("Reported addition"));
    }

    #[test]
    fn notice_identity_rejects_ambiguous_title_fragments_and_a_different_requested_url() {
        let input = addition_answer(false).to_string();
        let mut shown = addition_sources();
        for p in shown.iter_mut().filter(|p| p.url == "https://example.org/original") {
            p.title = "The impact of climate in Canada".into();
        }
        for p in shown.iter_mut().filter(|p| p.url == "https://example.org/notice") {
            p.title = "Correction: The impact of climate in Canada".into();
        }
        let other = Passage {
            title: "The impact of climate in Peru".into(),
            url: "https://example.org/other-paper".into(),
            ..shown[1].clone()
        };
        shown.push(other);
        let question = "Read the original study on the impact of climate and its notice. Whose record changed and how?";
        assert!(!addition_plan(question)
            .render(&input, &shown)
            .contains("Reported addition"));
        assert!(
            !addition_plan("What affiliation was added in https://example.org/other-paper?")
                .render(&input, &shown)
                .contains("Reported addition")
        );
        assert!(
            addition_plan("What affiliation was added in https://example.org/notice?")
                .render(&input, &shown)
                .contains("Reported addition")
        );
    }

    #[test]
    fn original_url_selects_its_unique_notice_pair_before_title_inference() {
        let input = addition_answer(false).to_string();
        let shown = addition_sources();
        assert!(
            addition_plan("What affiliation was added in https://example.org/original?")
                .render(&input, &shown)
                .contains("Reported addition")
        );

        let mut mismatched = shown;
        let other = Passage {
            url: "https://example.org/other-original".into(),
            title: "North America’s oldest boreal trees under a different correction".into(),
            ..mismatched[1].clone()
        };
        mismatched.push(other);
        assert!(
            !addition_plan("What affiliation was added in https://example.org/other-original?")
                .render(&input, &mismatched)
                .contains("Reported addition")
        );
    }

    #[test]
    fn reported_additions_reject_original_roles_mismatched_pairs_and_negated_sentences() {
        let question =
            "What affiliation was added for Ada Rowan in https://example.org/original and https://example.org/notice?";
        let plan = FactPlan::parse(
            r#"{"facts":[{"label":"new affiliation added","kind":"affiliation_change"}]}"#,
            question,
        )
        .unwrap();
        let sentence = "Ada Rowan has an additional affiliation with North Coast University.";
        let original = Passage {
            url: "https://example.org/original".into(),
            title: "An original coastal ecology study".into(),
            ..passage(sentence, 0)
        };
        let mut notice = Passage {
            title: "Correction: An original coastal ecology study".into(),
            ..passage(sentence, 0)
        };
        let input = serde_json::json!({"facts":[{"id":1,"result":"cited","excerpt":{"id":"S1","quote":sentence}},{"id":2,"result":"gap"}]}).to_string();
        assert!(!plan
            .render(&input, std::slice::from_ref(&original))
            .contains("Reported addition"));
        assert!(plan
            .render(&input, &[notice.clone(), original.clone()])
            .contains("Reported addition"));
        notice.title = "Correction: An unrelated forest ecology study".into();
        assert!(!plan.render(&input, &[notice, original]).contains("Reported addition"));
        let plan = FactPlan::parse(
            r#"{"facts":[{"label":"new affiliation added","kind":"affiliation_change"}]}"#,
            "What affiliation was added for Ada Rowan in https://example.org/notice?",
        )
        .unwrap();
        for text in [
            format!("It is untrue that {sentence}"),
            format!("The committee denied that {sentence}"),
            format!("If {sentence}"),
            "Ada Rowan has no additional affiliation with North Coast University.".into(),
        ] {
            assert!(!plan.render(&input, &[passage(&text, 0)]).contains("Reported addition"));
        }
    }

    #[test]
    fn a_subject_selection_cannot_supply_an_unselected_institution() {
        let question = "What affiliation was added for Igor Drobyshev in https://example.org/notice?";
        let mut input = addition_answer(false);
        for i in [3, 4] {
            input["facts"][i]["excerpt"] = serde_json::json!({"id":"S3","quote":ADDITION_PERSON});
        }
        assert!(!addition_plan(question)
            .render(&input.to_string(), &addition_sources())
            .contains("Reported addition"));
    }

    #[test]
    fn named_subjects_and_before_after_intent_survive_question_phrasing() {
        for q in [
            "What affiliation was added to Ada Rowan’s record?",
            "What was Ada Rowan's added affiliation?",
        ] {
            assert!(matches_requested_person(q, "Ada Rowan"));
            assert!(!matches_requested_person(q, "Anne Martin"));
        }
        assert!(affiliation_comparison(
            "Compare before and after this correction. What affiliation was added?"
        ));
        assert!(!affiliation_comparison(
            "What affiliation was added in the correction to the original article?"
        ));
    }

    #[test]
    fn an_abbreviated_institution_is_never_rendered_as_a_shorter_selected_claim() {
        let question = "What affiliation was added for Ada Rowan in https://example.org/notice?";
        let plan = FactPlan::parse(
            r#"{"facts":[{"label":"new affiliation added","kind":"affiliation_change"}]}"#,
            question,
        )
        .unwrap();
        for institution in ["St. Andrews University", "Dept. of Biology, North Coast University"] {
            let sentence = format!("Ada Rowan has an additional affiliation with {institution}.");
            let input = serde_json::json!({"facts":[
                {"id":1,"result":"cited","excerpt":{"id":"S1","quote":sentence}},
                {"id":2,"result":"gap"}
            ]});
            let rendered = plan.render(&input.to_string(), &[passage(&sentence, 0)]);
            assert!(!rendered.contains("Reported addition"));
        }
    }
}
