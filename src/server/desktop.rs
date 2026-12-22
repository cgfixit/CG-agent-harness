//! Private parent/sidecar protocol. It carries ownership, never API authority.
//! No route here can approve, edit, push, publish, or spawn a worker.
use std::io::{BufRead, Write};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{json, Value};
use subtle::ConstantTimeEq;

use crate::common::home::Home;
use crate::common::home_lock::HomeLock;
use crate::llm::inventory::{local_endpoint, model_readiness_for, InventoryLimits};

pub const PROTOCOL: u32 = 2;
const MAX_FRAME: u64 = 8192;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    protocol: u32,
    challenge: String,
    #[serde(default)]
    initialize_key: Option<String>,
}

fn read_frame(reader: &mut impl BufRead) -> anyhow::Result<Option<Value>> {
    let mut line = String::new();
    let n = std::io::Read::take(reader, MAX_FRAME + 1).read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if n as u64 > MAX_FRAME || !line.ends_with('\n') {
        anyhow::bail!("invalid control frame");
    }
    Ok(Some(serde_json::from_str(&line)?))
}

fn send(value: Value) -> anyhow::Result<()> {
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &value)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

pub fn run() -> anyhow::Result<()> {
    // No tracing subscriber: arbitrary config/error fields cannot reach stdout.
    let result = start();
    if let Err(error) = &result {
        // Only trusted field names cross the control pipe, never error text,
        // values, paths or the error chain.
        let field = error
            .downcast_ref::<crate::common::errors::HarnessError>()
            .filter(|error| error.is("HARNESS_CONFIG_ERROR"))
            .and_then(|error| error.details.get("field")?.as_str())
            .filter(|field| {
                matches!(
                    *field,
                    "soul_enabled" | "memory_enabled" | "port" | "selected_model" | "selected_model_config"
                )
            });
        let message = match field {
            Some(field) => format!(
                "Backend startup failed. Fix or delete the {field} field in harness.json (a missing field uses its default), then retry."
            ),
            None => "Backend startup failed. Check config.yaml, home permissions and recovery records, then retry.".to_owned(),
        };
        let _ = send(json!({"error":"startup_failed", "message":message}));
    }
    result
}

fn start() -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let hello: Hello =
        serde_json::from_value(read_frame(&mut reader)?.ok_or_else(|| anyhow::anyhow!("missing hello"))?)?;
    if hello.protocol != PROTOCOL
        || hello.challenge.len() != 64
        || !hello.challenge.bytes().all(|c| c.is_ascii_hexdigit())
    {
        anyhow::bail!("incompatible protocol");
    }
    let home = Home::resolve(None);
    let _ownership = match HomeLock::acquire(&home.root) {
        Ok(lock) => lock,
        Err(_) => {
            send(
                json!({"error":"home_unavailable", "message":"Home is unavailable or another server owns it. Quit that server and retry; do not delete its data or lock file."}),
            )?;
            return Ok(());
        }
    };
    home.ensure_layout()?;
    let config = home.load_config()?;
    let primary = config.str_or("models.local_llm.base_url", "http://127.0.0.1:11434/v1");
    if !local_endpoint(&primary) {
        send(
            json!({"error":"local_endpoint_required","message":"Desktop chat requires a loopback endpoint without URL credentials or query parameters. Correct models.local_llm.base_url in config.yaml."}),
        )?;
        return Ok(());
    }
    let plaintext = config.flag_is_true(crate::common::credential_store::PLAINTEXT_KEY_FILE);
    let store = crate::common::credential_store::OsCredentialStore::for_home(&home.root);
    let mut loaded = match super::env_keys::load_startup(&home.env_path(), plaintext, &store) {
        Ok(loaded) => loaded,
        Err(error) => {
            send(json!({"error":"credentials_unreadable", "message":error.to_string()}))?;
            return Ok(());
        }
    };
    let key_name = crate::common::apikey::API_KEY_ENV;
    if let Some(key) = hello.initialize_key {
        // Setup must not overwrite an existing key whose import failed.
        let pending = !plaintext
            && super::env_keys::legacy_managed_names(&home.env_path())
                .map_or(true, |names| names.iter().any(|name| name == key_name));
        if pending || loaded.values.contains_key(key_name) || std::env::var_os(key_name).is_some() {
            send(
                json!({"error":"key_exists", "message":"An API key already exists; enter it in the console. Setup will not overwrite it."}),
            )?;
            return Ok(());
        }
        if let Err(error) = super::env_keys::validate_value(key_name, &key) {
            send(json!({"error":"credential_rejected", "message": error.message}))?;
            return Ok(());
        }
        let update = [(key_name.to_string(), key.clone())].into_iter().collect();
        let saved = if plaintext {
            super::env_keys::write_keys(&home.env_path(), &update)
        } else {
            super::env_keys::update_os_keys(&store, &update, &[])
        };
        if let Err(error) = saved {
            send(json!({"error":"credential_store_unavailable", "message": error.message}))?;
            return Ok(());
        }
        loaded.values.insert(key_name.to_string(), key);
    }
    let mut options = super::AppOptions::new(home);
    let inherited: std::collections::BTreeSet<String> = loaded
        .values
        .keys()
        .filter(|name| std::env::var_os(name).is_some())
        .cloned()
        .collect();
    for (name, value) in super::env_keys::without_inherited(loaded.values, &inherited) {
        // This entrypoint is still single-threaded; preserve explicit env precedence.
        options.key_file_sources.insert(name.clone());
        std::env::set_var(name, value);
    }
    options.credential_warnings = loaded.warnings;
    let rt = tokio::runtime::Runtime::new()?;
    let outcome = rt.block_on(async {
        options.config = Some(config);
        let (app, state) = super::build_app(options).await?;
        let _reload = super::config_reload::install_sighup(&state)?;
        let transport = super::transport::Transport::load(&state.home, &state.cfg, "127.0.0.1")?;
        let scheme = transport.scheme();
        use base64::Engine;
        let certificate = base64::engine::general_purpose::STANDARD.encode(&transport.certificate_der);
        let fingerprint = crate::common::sha256_bytes_hex(&transport.certificate_der);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let proof = hello.challenge.clone();
        let readiness = get(move |headers: HeaderMap| {
            let proof = proof.clone();
            async move {
                let given = headers
                    .get("x-cgah-readiness")
                    .map(|h| h.as_bytes())
                    .unwrap_or_default();
                if given.len() == proof.len() && bool::from(given.ct_eq(proof.as_bytes())) {
                    (
                        StatusCode::OK,
                        axum::Json(json!({"protocol":PROTOCOL,"pid":std::process::id()})),
                    )
                } else {
                    (StatusCode::UNAUTHORIZED, axum::Json(json!({"error":"unauthorized"})))
                }
            }
        });
        let app = app.route("/_desktop/ready", readiness);
        let _mcp_listener = super::mcp_server::start(state.clone()).await?;
        let server = tokio::spawn(transport.serve(listener, app));
        send(
            json!({"protocol":PROTOCOL,"challenge":hello.challenge,"pid":std::process::id(),"port":port,
            "scheme":scheme,"certificate_der":certificate,"certificate_sha256":fingerprint,
            "key_configured":state.api_key.as_deref().is_some_and(|s| !s.is_empty()),
            "api_key_optional":true,
            "home":state.home.root,"chat_model":state.current_model(),
            "planner_model":state.cfg.str_or("agentic.deepagent_github.model", ""),
            "auth_enabled":state.auth.is_some(),
            "credential_warnings":state.credential_warnings}),
        )?;
        // Blocking stdin reader lives on this caller thread while the multithread
        // runtime serves requests. EOF after parent death enters the same shutdown.
        loop {
            let frame = match read_frame(&mut reader) {
                Ok(Some(v)) => v,
                _ => break,
            };
            match frame.get("command").and_then(Value::as_str) {
                Some("status") => send(json!({"active":state.jobs.running_count(),
                    "chat_active":state.generation_gate.is_held(),"run_active":state.agent_run_gate.is_held() || crate::shim::active_operations() > 0}))?,
                Some("models") => {
                    let limits = match InventoryLimits::from_config(&state.cfg) {
                        Ok(limits) => limits,
                        Err(_) => {
                            send(json!({"error":"inventory_configuration", "message":"Check models.local_llm.inventory limits in config.yaml."}))?;
                            continue;
                        }
                    };
                    let chat = model_readiness_for(&state.backend.provider, &state.backend.base_url, &state.current_model(), &state.backend.api_key, limits).await;
                    let planner_provider = state.cfg.str_or("agentic.deepagent_github.provider", "ollama");
                    let planner = if matches!(planner_provider.as_str(), "ollama" | "local") {
                        model_readiness_for(&planner_provider, &state.cfg.str_or("agentic.deepagent_github.base_url", "http://127.0.0.1:11434/v1"),
                            &state.cfg.str_or("agentic.deepagent_github.model", ""),
                            &std::env::var("DEEPAGENT_API_KEY").unwrap_or_default(), limits).await
                    } else { json!({"state":"not_probed","detail":"Configured cloud planner is never probed by desktop readiness."}) };
                    send(json!({"chat":chat,"planner":planner}))?;
                }
                Some("shutdown") => break,
                _ => {
                    send(json!({"error":"unknown_control_command"}))?;
                }
            }
        }
        // Memory must record the known shutdown cause before the shared model
        // client reports its otherwise indistinguishable cancellation error.
        state.shutdown.cancel();
        state.abort_chat();
        state.jobs.cancel_all_for_shutdown();
        server.abort();
        let _ = server.await;
        // Permit cancellation guards and their bounded native cleanup to run.
        tokio::time::sleep(Duration::from_millis(250)).await;
        state.audit.flush_async().await;
        Ok::<(), anyhow::Error>(())
    });
    rt.shutdown_timeout(Duration::from_secs(10));
    outcome
}
