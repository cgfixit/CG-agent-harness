//! Read-only post-turn identity for the loopback Ollama backend.
use cgagentharness::common::sha256_bytes_hex;
use cgagentharness::llm::ollama::{cloud_tag, model_name_ok, native_base_url, show_names_remote};
use reqwest::RequestBuilder;
use serde_json::{json, Value};
use std::time::Duration;

async fn bounded_json(request: RequestBuilder) -> anyhow::Result<Value> {
    let mut response = request.send().await?.error_for_status()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(
            body.len() + chunk.len() <= 1_048_576,
            "Ollama identity response too large"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&body)?)
}

fn model_row<'a>(data: &'a Value, tag: &str) -> anyhow::Result<&'a Value> {
    let mut matches = data["models"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing model list"))?
        .iter()
        .filter(|row| row["name"].as_str() == Some(tag));
    let row = matches.next().ok_or_else(|| anyhow::anyhow!("selected model absent"))?;
    anyhow::ensure!(matches.next().is_none(), "ambiguous model identity");
    Ok(row)
}

pub async fn sample(endpoint: &str, tag: &str) -> anyhow::Result<Value> {
    let base =
        native_base_url(endpoint).ok_or_else(|| anyhow::anyhow!("local Ollama identity requires a loopback origin"))?;
    anyhow::ensure!(model_name_ok(tag) && !cloud_tag(tag), "expected a local model tag");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()?;
    let tags = bounded_json(client.get(format!("{base}/api/tags"))).await?;
    let ps = bounded_json(client.get(format!("{base}/api/ps"))).await?;
    let show = bounded_json(client.post(format!("{base}/api/show")).json(&json!({"model":tag}))).await?;
    let version = bounded_json(client.get(format!("{base}/api/version"))).await?;
    metadata(tag, &tags, &ps, &show, &version)
}

fn metadata(tag: &str, tags: &Value, ps: &Value, show: &Value, version: &Value) -> anyhow::Result<Value> {
    let installed = model_row(tags, tag)?;
    let loaded = model_row(ps, tag)?;
    let digest = installed["digest"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing installed digest"))?;
    anyhow::ensure!(
        digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()) && loaded["digest"] == digest,
        "loaded and installed model digests must match"
    );
    let context = loaded["context_length"]
        .as_u64()
        .filter(|&n| n > 0)
        .ok_or_else(|| anyhow::anyhow!("loaded context unknown"))?;
    anyhow::ensure!(!show_names_remote(show), "expected a local model");
    let modelfile = show["modelfile"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("Modelfile unknown"))?;
    let version = version["version"]
        .as_str()
        .filter(|s| {
            !s.is_empty() && s.len() <= 100 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b))
        })
        .ok_or_else(|| anyhow::anyhow!("Ollama version unknown"))?;
    Ok(
        json!({"model_tag":tag,"model_digest":digest,"modelfile_sha256":sha256_bytes_hex(format!("{modelfile}\n").as_bytes()),"loaded_context":context,"ollama_version":version}),
    )
}

/// Values that change between trials make the affected trial unsuitable for a comparison.
pub fn status(sample: Option<&Value>, first: Option<&Value>, model: &Value) -> &'static str {
    match sample {
        None => "metadata_unavailable",
        Some(s)
            if model["context"].as_u64() != s["loaded_context"].as_u64()
                || model["tag"].as_str() != s["model_tag"].as_str() =>
        {
            "corpus_model_mismatch"
        }
        Some(s) if first.is_some_and(|reference| reference != s) => "changed_during_cohort",
        Some(_) => "verified_post_turn",
    }
}

pub fn fill(target: &mut Value, sample: &Value) {
    for field in ["model_digest", "modelfile_sha256", "loaded_context", "ollama_version"] {
        target["identity"][field] = sample[field].clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_turn_identity_requires_a_unique_loaded_local_model_and_stable_context() {
        let tag = "example:local";
        let digest = "a".repeat(64);
        let tags = json!({"models":[{"name":tag,"digest":digest}]});
        let ps = json!({"models":[{"name":tag,"digest":digest,"context_length":32768}]});
        let show = json!({"modelfile":"FROM example\n"});
        let version = json!({"version":"0.40.19"});
        let model = json!({"tag":tag,"context":32768});
        let identity = metadata(tag, &tags, &ps, &show, &version).unwrap();
        assert_eq!(identity["modelfile_sha256"], sha256_bytes_hex(b"FROM example\n\n"));
        assert_eq!(status(Some(&identity), None, &model), "verified_post_turn");
        assert_eq!(status(None, Some(&identity), &model), "metadata_unavailable");
        let mut changed = identity.clone();
        changed["model_digest"] = json!("b".repeat(64));
        assert_eq!(status(Some(&changed), Some(&identity), &model), "changed_during_cohort");
        changed["loaded_context"] = json!(8192);
        assert_eq!(status(Some(&changed), Some(&identity), &model), "corpus_model_mismatch");
        for bad in [
            json!({"models":[]}),
            json!({"models":[ps["models"][0],ps["models"][0]]}),
            json!({"models":[{"name":"other","digest":digest,"context_length":32768}]}),
            json!({"models":[{"name":tag,"digest":"b".repeat(64),"context_length":32768}]}),
            json!({"models":[{"name":tag,"digest":digest}]}),
        ] {
            assert!(metadata(tag, &tags, &bad, &show, &version).is_err());
        }
        assert!(metadata(tag, &tags, &ps, &json!({}), &version).is_err());
    }
}
