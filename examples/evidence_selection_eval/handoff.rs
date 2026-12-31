//! #875 phase 5. Prepare a fixed read for a paired handoff comparison, offline.
//!
//! Run --handoff CASE for one of the checked-in case IDs. Use only the question
//! and full passages for digest generation. Compare the current digest with
//! passages, compact active and small-model digests with the same excerpts,
//! and those excerpts alone. Repeat with --reply FILE for each non-streaming
//! OpenAI-compatible digest response. On `rejected` or `truncated`, keep the
//! full read. Other response errors stop the command. Ranges are half-open
//! UTF-8 byte offsets. Check the final prompt and grade support separately.
//! The validator can establish quote provenance, never entailment.
//!
//! Passage order matches the lexical report. IDs refer to the original URL
//! and full passage. Each excerpt keeps up to 600 characters, preferring
//! sentence or line boundaries, distinct question terms of at least four
//! characters, then longer text and earlier offsets. No model is invoked.
use super::{check, page, passages, policy, retrieve, within_budget, Corpus, Page, Passage, CHARS, PASSAGES};
use anyhow::{bail, ensure, Context};
use cgagentharness::{
    common::sha256_bytes_hex,
    llm::{openai_chat::parse_chat_response, MAX_RESPONSE_BYTES},
    server::web_research::Answer,
};
use serde_json::{json, Value};
use std::{collections::BTreeSet, io::Read};

const CORPUS: &[u8] = include_bytes!("../../tests/fixtures/evidence-selection/corpus.json");
const SOURCES: &[u8] = include_bytes!("../../tests/fixtures/evidence-selection/sources.json");
const EXCERPT_CHARS: usize = CHARS / PASSAGES / 2;

fn terms(s: &str) -> BTreeSet<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 4)
        .map(str::to_lowercase)
        .collect()
}

fn excerpt(question: &BTreeSet<String>, passage: &Passage) -> Value {
    let text = &passage.text;
    let mut boundaries = vec![0];
    for (i, c) in text.char_indices() {
        let next = i + c.len_utf8();
        if c == '\n' || (matches!(c, '.' | '?' | '!') && text[next..].starts_with(char::is_whitespace)) {
            boundaries.push(next);
        }
    }
    boundaries.push(text.len());
    let mut best = (0, 0);
    let mut start_byte = 0;
    let mut quote = "";
    for &from in &boundaries {
        let tail = &text[from..];
        let cap = tail
            .char_indices()
            .nth(EXCERPT_CHARS)
            .map_or(text.len(), |(i, _)| from + i);
        let end = boundaries[boundaries.partition_point(|&i| i <= cap) - 1];
        let span = &text[from..if end > from { end } else { cap }];
        let candidate = span.trim();
        let score = (
            terms(candidate).intersection(question).count(),
            candidate.chars().count(),
        );
        if score > best {
            best = score;
            start_byte = from + span.len() - span.trim_start().len();
            quote = candidate;
        }
    }
    let start = passage.start + start_byte;
    json!({"passage_id":passage.id, "start":start, "end":start + quote.len(), "text":quote})
}

fn validate(reply: &Value, selected: &[Passage]) -> anyhow::Result<Value> {
    let model = reply["model"]
        .as_str()
        .filter(|m| !m.trim().is_empty())
        .context("reply.model is missing")?;
    let response = match parse_chat_response(reply, model) {
        Ok(response) => response,
        Err(failure) if failure.details["finish_reason"] == "length" => {
            return Ok(json!({"status":"truncated", "fallback":"passages"}));
        }
        Err(_) => bail!("digest response failed before citation validation"),
    };
    let (answer, reasons) = Answer::parse_with_reasons(&response.body_text, selected);
    Ok(match answer {
        Ok((findings, dropped)) => json!({"status":"accepted", "findings":findings,
            "dropped":dropped, "drop_reasons":reasons}),
        Err(failure) => json!({"status":"rejected", "code":failure.code,
            "drop_reasons":reasons, "fallback":"passages"}),
    })
}

pub(super) fn run(args: &[String]) -> anyhow::Result<Value> {
    let (id, reply) = match args {
        [id] => (id, None),
        [id, flag, file] if flag == "--reply" => (id, Some(file)),
        _ => bail!("expected --handoff CASE [--reply FILE]"),
    };
    let corpus: Corpus = serde_json::from_slice(CORPUS)?;
    check(&corpus)?;
    let case = corpus
        .cases
        .iter()
        .find(|c| c.id == *id)
        .context("unknown --handoff case")?;
    let sources: Value = serde_json::from_slice(SOURCES)?;
    let source = sources["sources"]
        .as_array()
        .context("sources missing")?
        .iter()
        .find(|s| s["id"] == case.id)
        .context("missing handoff source")?;
    let policy = policy()?;
    let ranking_page = page(case, &policy);
    ensure!(
        source["extracted_sha256"] == ranking_page.content_hash,
        "extracted_sha256 mismatch"
    );

    let ranked = within_budget(retrieve(
        std::slice::from_ref(&ranking_page),
        &policy,
        &case.question,
        None,
        PASSAGES,
    )?);
    ensure!(!ranked.is_empty(), "no lexical passages");
    let cited_page = Page {
        url: source["url"].as_str().context("source.url missing")?.to_owned(),
        ..ranking_page
    };
    let original = passages(&cited_page, &policy);
    let selected = ranked
        .iter()
        .map(|p| {
            original
                .iter()
                .find(|s| s.start == p.start && s.end == p.end && s.text == p.text)
                .cloned()
                .context("lexical passage differs from source")
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let question = terms(&case.question);
    let digest = match reply {
        None => Value::Null,
        Some(file) => {
            let mut bytes = Vec::new();
            std::fs::File::open(file)
                .context("--reply is unreadable")?
                .take(MAX_RESPONSE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() <= MAX_RESPONSE_BYTES,
                "--reply exceeds the model response limit"
            );
            let response: Value = serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("--reply is not JSON"))?;
            validate(&response, &selected)?
        }
    };
    Ok(json!({
        "case":case.id, "question":case.question, "url":cited_page.url, "content_hash":cited_page.content_hash,
        "corpus_sha256":sha256_bytes_hex(CORPUS), "sources_sha256":sha256_bytes_hex(SOURCES),
        "passages":selected.iter().map(|p| json!({"id":p.id, "start":p.start, "end":p.end,
            "heading":p.heading, "text":p.text})).collect::<Vec<_>>(),
        "excerpts":selected.iter().map(|p| excerpt(&question,p)).collect::<Vec<_>>(),
        "digest":digest
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_recover_original_bytes_and_never_expose_grading_fields() {
        let corpus: Corpus = serde_json::from_slice(CORPUS).unwrap();
        let selection = super::super::evaluate(&corpus, None).unwrap();
        for (index, case) in corpus.cases.iter().enumerate() {
            let report = run(std::slice::from_ref(&case.id)).unwrap();
            assert!(report.get("gold").is_none() && report.get("follow_up").is_none());
            let passages = report["passages"].as_array().unwrap();
            let excerpts = report["excerpts"].as_array().unwrap();
            let ranges: Vec<_> = passages
                .iter()
                .map(|p| json!({"start":p["start"],"end":p["end"]}))
                .collect();
            assert_eq!(
                json!(ranges),
                selection["cases"][index]["candidates"]["lexical"]["passages"]
            );
            assert_eq!(excerpts.len(), passages.len());
            for (p, q) in passages.iter().zip(excerpts) {
                assert_eq!(q["passage_id"], p["id"]);
                assert!(q["start"].as_u64().unwrap() >= p["start"].as_u64().unwrap());
                assert!(q["end"].as_u64().unwrap() <= p["end"].as_u64().unwrap());
                for item in [p, q] {
                    let start = item["start"].as_u64().unwrap() as usize;
                    let end = item["end"].as_u64().unwrap() as usize;
                    assert_eq!(item["text"], case.text[start..end]);
                }
                let text = q["text"].as_str().unwrap();
                assert!(!text.is_empty() && text.chars().count() <= 600);
                assert!(p["text"].as_str().unwrap().contains(text));
            }
        }
    }

    #[test]
    fn only_verified_citations_reach_the_handoff_and_length_discards_even_valid_json() {
        let policy = policy().unwrap();
        let corpus: Corpus = serde_json::from_slice(CORPUS).unwrap();
        let evidence = passages(&page(&corpus.cases[0], &policy), &policy);
        let quote = evidence[0].text.chars().take(40).collect::<String>();
        let claim = |id: &str| json!({"text":"A claim", "citations":[{"id":id, "quote":quote}]});
        let reply = |claims: Vec<Value>, finish: &str| {
            json!({"model":"fixture","choices":[{"finish_reason":finish,
            "message":{"content":json!({"supported":claims}).to_string()}}]})
        };
        let kept = validate(&reply(vec![claim("S1"), claim("S99")], "stop"), &evidence).unwrap();
        assert_eq!(kept["drop_reasons"], json!(["unknown_id"]));
        assert_eq!(kept["findings"]["supported"][0]["citations"][0]["id"], evidence[0].id);
        for (claims, finish, status) in [
            (vec![claim("S99")], "stop", "rejected"),
            (vec![claim("S1")], "length", "truncated"),
        ] {
            let result = validate(&reply(claims, finish), &evidence).unwrap();
            assert_eq!(result["status"], status);
            assert_eq!(result["fallback"], "passages");
            assert!(result.get("findings").is_none());
        }
        assert!(validate(&reply(vec![claim("S1")], "error"), &evidence).is_err());
    }
}
