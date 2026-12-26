//! Request-local RAM BM25 over already-authorized text.
//!
//! Ranking never confers permission. Callers read bytes through
//! `AttachmentStore` or the notes jail, then pass the classified text here.
//! This index is not `web_index` and is not session-search.

use tantivy::collector::TopDocs;
use tantivy::query::QueryParser;
use tantivy::schema::{IndexRecordOption, Schema, TantivyDocument, TextFieldIndexing, TextOptions, Value as _, STORED};
use tantivy::{doc, Index};

use crate::common::errors::{HarnessError, Result};
use crate::server::retrieval_ranking::{PreparedQuery, RankedCandidate, CANDIDATE_LIMIT};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Attachment,
    NotesCorpus,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Attachment => "attachment",
            SourceKind::NotesCorpus => "notes_corpus",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PassageDoc {
    pub source: SourceKind,
    pub source_id: String,
    pub heading: String,
    pub text: String,
    pub sha256: String,
    pub start: usize,
    pub end: usize,
    pub score: f32,
}

impl PassageDoc {
    fn passage_id(&self) -> String {
        format!("{}:{}:{}", self.source_id, self.start, self.end)
    }
}

/// Split `text` into ~1200-scalar windows. Offsets are UTF-8 bytes.
/// Snap back to the last newline or space after `len/2`. No overlap.
/// Heading is the first `# ` line in the chunk; later chunks inherit the last
/// heading from the preceding chunk.
pub fn chunk_text(text: &str) -> Vec<(usize, usize, String, String)> {
    crate::server::retrieval_ranking::chunk_text(text)
}

pub fn retrieve_passages(docs: &[PassageDoc], query: &str, limit: usize) -> Result<Vec<PassageDoc>> {
    if docs.is_empty() || query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let failed = |_| HarnessError::new("ATTACHMENT_INDEX_FAILED", "derived passage index failed");
    let mut schema = Schema::builder();
    let text_options = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("en_stem")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    );
    let heading = schema.add_text_field("heading", text_options.clone());
    let body = schema.add_text_field("text", text_options);
    let row = schema.add_u64_field("row", STORED);
    let index = Index::create_in_ram(schema.build());
    let mut writer = index
        .writer_with_num_threads::<TantivyDocument>(1, 32_000_000)
        .map_err(failed)?;
    for (i, p) in docs.iter().enumerate() {
        writer
            .add_document(doc!(
                heading => p.heading.clone(),
                body => p.text.clone(),
                row => i as u64
            ))
            .map_err(failed)?;
    }
    writer.commit().map_err(failed)?;
    let reader = index.reader().map_err(failed)?;
    let searcher = reader.searcher();
    let mut parser = QueryParser::for_index(&index, vec![heading, body]);
    parser.set_field_boost(heading, 1.3);

    let Some(prepared) = PreparedQuery::content(query)
        .map_err(|_| HarnessError::new("ATTACHMENT_INDEX_FAILED", "invalid identifier"))?
    else {
        return Ok(Vec::new());
    };
    let query_expr = parser
        .parse_query(&prepared.expression)
        .map_err(|_| HarnessError::new("ATTACHMENT_INDEX_FAILED", "query cannot be indexed"))?;
    let mut candidates = Vec::new();
    for (score, address) in searcher
        .search(&query_expr, &TopDocs::with_limit(CANDIDATE_LIMIT).order_by_score())
        .map_err(failed)?
    {
        let found: TantivyDocument = searcher.doc(address).map_err(failed)?;
        let i = found
            .get_first(row)
            .and_then(|v| v.as_u64())
            .ok_or_else(|| HarnessError::new("ATTACHMENT_INDEX_FAILED", "invalid passage index row"))?
            as usize;
        let mut p = docs
            .get(i)
            .cloned()
            .ok_or_else(|| HarnessError::new("ATTACHMENT_INDEX_FAILED", "invalid passage index row"))?;
        let matched = prepared.identifier_matches([p.text.as_str(), p.heading.as_str()]);
        p.score = score + prepared.exact_bonus(&p.text);
        let tie_key = p.passage_id();
        let diversity_key = p.source_id.clone();
        let score = p.score;
        candidates.push((matched, RankedCandidate::new(p, score, tie_key, diversity_key)));
    }
    // Two passages per file spread hits across files. With one file there is
    // nothing to spread across: it may fill the limit, as one web page does.
    let one_file = docs.iter().all(|p| p.source_id == docs[0].source_id);
    Ok(crate::server::retrieval_ranking::select_diverse(
        crate::server::retrieval_ranking::prefer_identifier_matches(candidates),
        limit,
        if one_file { limit } else { 2 },
        |p| &p.text,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_text_snaps_and_keeps_heading() {
        let mut body = "# Title\n".to_string();
        body.push_str(&"alpha ".repeat(400));
        body.push_str("\n# Later\nUNIQUE_TOKEN ");
        body.push_str(&"beta ".repeat(50));
        let chunks = chunk_text(&body);
        assert!(chunks.len() >= 2, "{}", chunks.len());
        assert!(chunks.iter().any(|c| c.2 == "Title" || c.3.contains("# Title")));
        assert!(chunks.iter().any(|c| c.3.contains("UNIQUE_TOKEN")));
        for (start, end, _, text) in &chunks {
            assert_eq!(&body[*start..*end], text);
        }
    }

    #[test]
    fn retrieve_finds_identifier_and_ignores_syntax() {
        let text = "fn foo::bar_baz() { 1 }\n".to_string() + &"padding ".repeat(80);
        let docs: Vec<PassageDoc> = chunk_text(&text)
            .into_iter()
            .map(|(start, end, heading, chunk)| PassageDoc {
                source: SourceKind::Attachment,
                source_id: "blob-a".into(),
                heading,
                text: chunk,
                sha256: "abc".into(),
                start,
                end,
                score: 0.0,
            })
            .collect();
        let hits = retrieve_passages(&docs, "foo::bar_baz", 8).unwrap();
        assert!(hits.iter().any(|h| h.text.contains("foo::bar_baz")), "{hits:?}");
        let empty = retrieve_passages(&docs, "\".*\"", 8).unwrap();
        assert!(empty.is_empty(), "{empty:?}");
    }

    #[test]
    fn identifier_absent_from_every_passage_falls_back_to_term_ranking() {
        // PDF text renders the subscript in `d_model` as `d model`.
        let pages = [
            "# Page 1\nAuthors and affiliations of the transformer paper.",
            "# Page 5\nWe employ h = 8 parallel attention heads with d model = 512.",
        ];
        let docs: Vec<PassageDoc> = pages
            .iter()
            .enumerate()
            .map(|(i, text)| PassageDoc {
                source: SourceKind::Attachment,
                source_id: format!("blob-{i}"),
                heading: String::new(),
                text: (*text).into(),
                sha256: "abc".into(),
                start: 0,
                end: text.len(),
                score: 0.0,
            })
            .collect();
        let hits = retrieve_passages(&docs, "attention heads and d_model", 8).unwrap();
        assert_eq!(hits.first().map(|h| h.source_id.as_str()), Some("blob-1"), "{hits:?}");
        // Once one passage holds the identifier, the others are still filtered.
        let mut exact = docs.clone();
        exact[0].text.push_str(" d_model appears here.");
        let hits = retrieve_passages(&exact, "attention heads and d_model", 8).unwrap();
        assert_eq!(
            hits.iter().map(|h| h.source_id.as_str()).collect::<Vec<_>>(),
            vec!["blob-0"],
            "{hits:?}"
        );
    }

    #[test]
    fn notes_corpus_variant_exists_for_later_c() {
        assert_eq!(SourceKind::NotesCorpus.as_str(), "notes_corpus");
        assert_eq!(SourceKind::Attachment.as_str(), "attachment");
    }
}
