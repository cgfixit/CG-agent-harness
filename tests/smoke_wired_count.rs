//! `scripts/smoke-ollama.sh` greps the compact `GET /api/tools` body for a
//! wired count. That count is `HARNESS_SURFACES.len()` when every catalog
//! path is registered. `list_wired_tools` is the test-only default-config
//! wrapper over `list_wired_tools_with`, which the route calls with any
//! config-gated rows. The grep keeps a `[,}]` terminator so `"wired":690`
//! cannot satisfy a catalog of 69. The smoke's seeded-config patch is pinned
//! to `assets/config.default.yaml` here too.

use std::path::Path;

/// Basic-regex character class that must follow the count in the smoke grep.
/// Compact JSON emits `"wired":N,` or `"wired":N}`.
const WIRED_GREP_TERMINATOR: &str = "[,}]";

fn smoke_wired_count(script: &str) -> (usize, String) {
    let marker = "\"wired\":";
    assert_eq!(
        script.matches(marker).count(),
        1,
        "smoke-ollama.sh must contain exactly one \"wired\": grep"
    );
    let start = script.find(marker).expect("marker present");
    let rest = &script[start + marker.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let parsed = digits
        .parse()
        .unwrap_or_else(|_| panic!("characters after {marker} must be a decimal wired count, got {digits:?}"));
    let suffix: String = rest[digits.len()..]
        .chars()
        .take(WIRED_GREP_TERMINATOR.chars().count())
        .collect();
    (parsed, suffix)
}

#[test]
fn smoke_ollama_wired_grep_matches_catalog() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/smoke-ollama.sh");
    let script = std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    let (parsed, suffix) = smoke_wired_count(&script);
    assert_eq!(
        suffix, WIRED_GREP_TERMINATOR,
        "the character class after the wired digits must stay {WIRED_GREP_TERMINATOR} so a longer count cannot match"
    );

    let catalog = cgagentharness::server::views::HARNESS_SURFACES.len();
    let registered = cgagentharness::server::routes::registered_paths();
    let report = cgagentharness::server::views::list_wired_tools(&registered);
    let wired = usize::try_from(report["wired"].as_u64().expect("wired is a JSON number")).expect("wired fits usize");
    assert_eq!(
        wired, catalog,
        "GET /api/tools wired count diverged from HARNESS_SURFACES"
    );
    assert_eq!(report["total"], catalog);

    let body = serde_json::to_string(&report).expect("compact tools JSON");
    let needle = format!("\"wired\":{wired}");
    let after_value = body
        .find(&needle)
        .map(|idx| body[idx + needle.len()..].chars().next())
        .expect("compact /api/tools JSON must contain the wired field");
    assert!(
        matches!(after_value, Some(',' | '}')),
        "compact JSON after {needle} must be ',' or '}}' so the smoke class {WIRED_GREP_TERMINATOR} matches; got {after_value:?}"
    );
    assert_eq!(
        parsed, wired,
        "scripts/smoke-ollama.sh greps \"wired\":{parsed}; GET /api/tools reports \"wired\":{wired}"
    );
}

/// `scripts/smoke-ollama.sh` patches the seeded config before `serve` with a
/// Python block that takes the first four-space `base_url:` and
/// `temperature:` keys to be `models.local_llm`. `live-ollama.yml` does not
/// run on a change to `assets/config.default.yaml`, so a config-only edit that
/// broke the block was found only by the scheduled run on main, red for five
/// days (2026-10-25..29). Run the block on the shipped config in every PR.
#[test]
fn smoke_ollama_config_patch_changes_only_local_llm() {
    use std::io::Write;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = std::fs::read_to_string(root.join("scripts/smoke-ollama.sh")).expect("read smoke-ollama.sh");
    let open = "<<'PYMODEL'\n";
    assert_eq!(
        script.matches(open).count(),
        1,
        "smoke-ollama.sh must hold one PYMODEL block"
    );
    let start = script.find(open).expect("PYMODEL block") + open.len();
    let len = script[start..].find("\nPYMODEL\n").expect("PYMODEL terminator") + 1;
    let block = &script[start..start + len];

    let shipped = std::fs::read_to_string(root.join("assets/config.default.yaml")).expect("read shipped config");
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config.yaml");
    std::fs::write(&config, &shipped).unwrap();
    // A port other than the shipped 11434, so an unpatched base_url cannot pass.
    let url = "http://127.0.0.1:18765"; // DevSkim: ignore DS162092 because the smoke patch accepts only a loopback model URL.
    let mut child = std::process::Command::new("python3")
        .args(["-I", "-"])
        .arg(&config)
        .arg(url)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("python3 runs the smoke's config patch");
    child.stdin.take().unwrap().write_all(block.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "smoke-ollama.sh's config patch fails on assets/config.default.yaml: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let parse = |text: &str| -> serde_yaml_ng::Value { serde_yaml_ng::from_str(text).expect("config parses") };
    let mut expected = parse(&shipped);
    let local = &mut expected["models"]["local_llm"];
    local["base_url"] = serde_yaml_ng::Value::String(format!("{url}/v1"));
    local["temperature"] = parse("0");
    assert_eq!(
        parse(&std::fs::read_to_string(&config).unwrap()),
        expected,
        "the smoke patch must set models.local_llm.base_url and .temperature and change nothing else"
    );
}
