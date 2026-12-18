//! Optional, lossy observation of chat web inputs. Only the consumer waits
//! for the local scanner. Neither its reply nor its availability gates a read.
use super::state::AppState;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::mpsc;

pub(super) type Sender = mpsc::Sender<Sample>;

pub(super) struct Sample {
    turn: Arc<Context>,
    revision: Option<String>,
    channel: &'static str,
    source: Option<String>,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(super) struct Turn {
    sender: Sender,
    context: Arc<Context>,
}

#[derive(Debug)]
struct Context {
    id: String,
    owner: String,
    sign_in: Option<(crate::common::auth_store::UserSummary, u64)>,
}

impl Turn {
    pub fn new(sender: &Sender, id: &str, owner: &str, sign_in: super::chat_web::SignIn<'_>) -> Self {
        let context = Arc::new(Context {
            id: id.to_owned(),
            owner: owner.to_owned(),
            sign_in: sign_in.map(|(account, epoch)| (account.clone(), epoch)),
        });
        Self {
            sender: sender.clone(),
            context,
        }
    }

    pub fn offer(&self, channel: &'static str, source: Option<&str>, revision: Option<&str>, bytes: &[u8]) {
        // Reserve before copying. One worker plus eight waiting samples, each
        // bounded by the maximum HTML response, even on a very large context.
        if bytes.len() <= 1_048_576 {
            if let Ok(slot) = self.sender.try_reserve() {
                slot.send(Sample {
                    turn: self.context.clone(),
                    revision: revision.map(str::to_owned),
                    channel,
                    source: source.map(str::to_owned),
                    bytes: bytes.to_owned(),
                });
                return;
            }
        }
        tracing::warn!(channel, "web observation dropped (capacity or size)");
    }
}

pub(super) fn queue() -> (Sender, mpsc::Receiver<Sample>) {
    mpsc::channel(8)
}

pub(super) fn start(state: &Arc<AppState>, mut rx: mpsc::Receiver<Sample>) {
    let path = state.home.data_dir().join("web-observer.sock");
    let weak = Arc::downgrade(state);
    tokio::spawn(async move {
        while let Some(sample) = rx.recv().await {
            let Ok((sample, digest)) = tokio::task::spawn_blocking(move || {
                let digest = crate::common::sha256_bytes_hex(&sample.bytes);
                (sample, digest)
            })
            .await
            else {
                continue;
            };
            let Some(state) = weak.upgrade() else { break };
            let started = std::time::Instant::now();
            let status =
                match tokio::time::timeout(std::time::Duration::from_secs(10), scan(&state, &path, &sample)).await {
                    Ok(Ok(status)) => status,
                    Ok(Err(_)) => "unavailable",
                    Err(_) => "timeout",
                };
            state.audit.log(json!({
                "event":"web_observation","turn_id":sample.turn.id,"channel":sample.channel,
                "sha256":digest,"original_sha256":sample.source,"status":status,
                "elapsed_ms":started.elapsed().as_millis(),
            }));
        }
    });
}

#[cfg(unix)]
async fn scan(state: &AppState, path: &std::path::Path, sample: &Sample) -> std::io::Result<&'static str> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut peer = tokio::net::UnixStream::connect(path).await?;
    // SAFETY: geteuid has no preconditions. Check the connected peer before
    // disclosing any bytes, including if the socket path was substituted.
    if peer.peer_cred()?.uid() != unsafe { libc::geteuid() } {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    // The page or tool call may have been authorized seconds ago. A changed
    // revision invalidates the sample, even if the new policy also permits it.
    if let Some(revision) = &sample.revision {
        if !state
            .web
            .policy_off_worker()
            .await
            .is_ok_and(|policy| policy.revision == *revision)
        {
            return Ok("revoked");
        }
    }
    let sign_in = sample.turn.sign_in.as_ref().map(|(account, epoch)| (account, *epoch));
    if state.web.check_enabled().is_err()
        || super::chat_web::authorize_turn(state, &sample.turn.owner, sign_in).is_err()
    {
        return Ok("revoked");
    }
    // One connection per sample. Length framing also rejects truncated input.
    let header = json!({"channel":sample.channel,"bytes":sample.bytes.len()});
    peer.write_all(format!("{header}\n").as_bytes()).await?;
    peer.write_all(&sample.bytes).await?;
    peer.shutdown().await?;
    Ok(match peer.read_u8().await? {
        b'C' => "clean",
        b'A' => "advisory",
        b'B' => "block",
        _ => "incomplete",
    })
}

#[cfg(not(unix))]
async fn scan(_: &AppState, _: &std::path::Path, _: &Sample) -> std::io::Result<&'static str> {
    Err(std::io::ErrorKind::Unsupported.into())
}
