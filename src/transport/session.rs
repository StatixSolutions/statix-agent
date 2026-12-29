//! Protocol v2 session: connect, then `hello` -> await `challenge` -> `auth`
//! -> await `welcome` (plans/controlplane-agent-communicationsystem.md §3.3),
//! then the steady-state loop — reply to `ping`, honor `goaway`, hand
//! `desired` to `dispatch`, and fire a resync tick every `resyncSec` that
//! re-reports status even with nothing new. That resync tick is the
//! "verify current against target" cycle.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use sha2::{Digest, Sha256};
use tokio::{
    select,
    sync::{mpsc, watch},
    time::{MissedTickBehavior, interval},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

use super::dispatch::{self, HandleOutcome};
use super::protocol::{self, AuthBody, HelloBody, IncomingMessage, NodeDesiredState};
use super::reconcile;
use crate::config::{AgentConfig, WireGuardConfig};
use crate::{metrics, system_info, update};

pub enum SessionOutcome {
    Stopped,
    /// The connection ended normally (error, close, or server `goaway`); the
    /// outer loop should reconnect, optionally after a server-requested
    /// delay instead of the usual jittered `reconnect_delay_ms`.
    Reconnect {
        after: Option<Duration>,
    },
}

#[derive(Debug)]
pub enum OutboundMessage {
    Pong,
    Status(protocol::ObjectStatus),
    Event(protocol::NodeEvent),
    Flows(serde_json::Value),
    Metrics(Box<metrics::MetricsPayload>),
    SystemInfo(Box<system_info::SystemInfoPayload>),
    LogResult(protocol::LogResultBody),
    LogCapabilities,
    OpResult(protocol::OpResultBody),
    ConsoleOpened(protocol::ConsoleOpenedBody),
    ConsoleData(protocol::ConsoleDataOutBody),
    ConsoleError(protocol::ConsoleErrorBody),
    ConsoleClose(protocol::ConsoleCloseBody),
}

/// Runs the reconnect loop until `stop_rx` signals shutdown.
pub async fn run(config: &AgentConfig, mut stop_rx: watch::Receiver<bool>) -> Result<()> {
    let boot_id = protocol::new_id();

    while !*stop_rx.borrow() {
        let mut retry_after = None;
        match run_once(config, stop_rx.clone(), &boot_id).await {
            Ok(SessionOutcome::Stopped) => break,
            Ok(SessionOutcome::Reconnect { after }) => {
                info!("v2 session ended; reconnecting");
                retry_after = after;
            }
            Err(error) => {
                warn!(error = %error, "v2 session failed; reconnecting");
            }
        }

        if *stop_rx.borrow() {
            break;
        }

        let delay = retry_after.unwrap_or(Duration::from_millis(config.reconnect_delay_ms));
        select! {
            _ = tokio::time::sleep(delay) => {}
            changed = stop_rx.changed() => {
                if changed.is_ok() && *stop_rx.borrow() {
                    break;
                }
            }
        }
    }

    Ok(())
}

async fn run_once(
    config: &AgentConfig,
    mut stop_rx: watch::Receiver<bool>,
    boot_id: &str,
) -> Result<SessionOutcome> {
    let connect = tokio::time::timeout(
        Duration::from_millis(config.connect_timeout_ms),
        connect_async(config.agent_ws_url.as_str()),
    )
    .await
    .map_err(|_| {
        anyhow!(
            "ws connect timed out after {} ms",
            config.connect_timeout_ms
        )
    })?
    .context("failed to connect websocket")?;
    let (mut ws, _) = connect;
    // Reporting flow samples generates traffic of its own. Exclude only
    // this session's TCP connection, including after a reconnect.
    let socket = ws.get_ref().get_ref();
    let control = socket.local_addr().ok().zip(socket.peer_addr().ok());

    info!(websocket_url = %crate::redact_url(&config.agent_ws_url), "connected to server (protocol v2)");

    let pending_results = update::pending_results().unwrap_or_default();
    let pending_ids = pending_results
        .iter()
        .map(|result| result.op_id.clone())
        .collect();
    send(
        &mut ws,
        "hello",
        HelloBody {
            protocol: vec![2],
            agent_version: crate::system_info::agent_version(),
            boot_id: boot_id.to_string(),
            capabilities: vec!["console.pty.v1".to_string()],
            observed: Default::default(), // no local desired-state store yet
            pending_op_results: pending_ids,
        },
    )
    .await
    .context("failed to send hello")?;

    let challenge = await_message(
        &mut ws,
        config.connect_timeout_ms,
        |message| match message {
            IncomingMessage::Challenge(body) => Some(body),
            _ => None,
        },
    )
    .await
    .context("failed to receive challenge")?;
    debug!(nonce_len = challenge.nonce.len(), "received challenge");

    let signature = hex::encode(Sha256::digest(config.node_token.as_bytes()));
    send(
        &mut ws,
        "auth",
        AuthBody {
            node_id: config.node_id.clone(),
            signature,
        },
    )
    .await
    .context("failed to send auth")?;

    let welcome = await_message(
        &mut ws,
        config.connect_timeout_ms,
        |message| match message {
            IncomingMessage::Welcome(body) => Some(body),
            _ => None,
        },
    )
    .await
    .context("failed to receive welcome")?;

    if welcome.upgrade_required.unwrap_or(false) {
        return Err(anyhow!(
            "server requires an agent upgrade before v2 can proceed"
        ));
    }
    info!(
        session_id = %welcome.session_id,
        heartbeat_sec = welcome.heartbeat_sec,
        resync_sec = welcome.resync_sec,
        "v2 session established"
    );
    if let Err(error) = update::mark_ready() {
        warn!(%error, "failed to write agent readiness marker");
    }

    let (mut ws_write, mut ws_read) = ws.split();
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<OutboundMessage>();
    tokio::spawn(async move {
        while let Some(message) = outbound_rx.recv().await {
            let payload = match message {
                OutboundMessage::Pong => protocol::encode("pong", serde_json::json!({})),
                OutboundMessage::Status(status) => protocol::encode("status", status),
                OutboundMessage::Event(event) => protocol::encode("event", event),
                OutboundMessage::Flows(body) => protocol::encode("network_flows", body),
                OutboundMessage::Metrics(payload) => protocol::encode("metrics", payload),
                OutboundMessage::SystemInfo(payload) => protocol::encode("system_info", payload),
                OutboundMessage::LogResult(body) => protocol::encode("logs.result", body),
                OutboundMessage::LogCapabilities => {
                    protocol::encode("logs.capabilities", serde_json::json!({}))
                }
                OutboundMessage::OpResult(result) => protocol::encode("op_result", result),
                OutboundMessage::ConsoleOpened(body) => protocol::encode("console.opened", body),
                OutboundMessage::ConsoleData(body) => protocol::encode("console.data", body),
                OutboundMessage::ConsoleError(body) => protocol::encode("console.error", body),
                OutboundMessage::ConsoleClose(body) => protocol::encode("console.close", body),
            };
            if ws_write.send(Message::Text(payload.into())).await.is_err() {
                warn!("outbound v2 message send failed");
                break;
            }
        }
    });

    for result in pending_results {
        let _ = outbound_tx.send(OutboundMessage::OpResult(result));
    }

    let mut last_desired: Option<NodeDesiredState> = reconcile::load_desired_state().await;
    let console_manager = dispatch::ConsoleManager::default();
    struct ConsoleCleanup(dispatch::ConsoleManager);
    impl Drop for ConsoleCleanup {
        fn drop(&mut self) {
            self.0.close_all();
        }
    }
    let _console_cleanup = ConsoleCleanup(console_manager.clone());
    let mut resync_tick = interval(Duration::from_secs(u64::from(welcome.resync_sec)));
    resync_tick.tick().await; // first tick fires immediately; consume it

    let _ = outbound_tx.send(OutboundMessage::LogCapabilities);

    let mut last_system_info_hash: Option<String> = None;
    let mut last_system_info_published_at: Option<Instant> = None;
    publish_metrics_once(&outbound_tx);
    if let Err(error) = publish_system_info_if_needed(
        &outbound_tx,
        true,
        config.wireguard.as_ref(),
        config.system_info_republish_interval_ms,
        &mut last_system_info_hash,
        &mut last_system_info_published_at,
    )
    .await
    {
        warn!(error = %error, "initial system info publish failed");
    }

    let mut flow_tick = interval(Duration::from_secs(5));
    let mut last_flow = 0;
    let mut publish_tick = interval(Duration::from_millis(config.publish_interval_ms));
    let mut system_tick = interval(Duration::from_millis(config.system_info_check_interval_ms));
    publish_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    system_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    publish_tick.tick().await;
    system_tick.tick().await;

    loop {
        select! {
            incoming = ws_read.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    match protocol::decode(&text) {
                        Ok(message) => match dispatch::handle(message, &outbound_tx, &mut last_desired, &console_manager) {
                            HandleOutcome::Continue => {}
                            HandleOutcome::Reconnect { after } => {
                                return Ok(SessionOutcome::Reconnect { after });
                            }
                        },
                        Err(error) => {
                            debug!(?error, "ignored malformed v2 frame");
                        }
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    if *stop_rx.borrow() {
                        return Ok(SessionOutcome::Stopped);
                    }
                    let reason = frame
                        .map(|value| value.reason.to_string())
                        .unwrap_or_else(|| "websocket closed".to_owned());
                    return Err(anyhow!(reason));
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    if *stop_rx.borrow() {
                        return Ok(SessionOutcome::Stopped);
                    }
                    return Err(error).context("websocket session failed");
                }
                None => {
                    if *stop_rx.borrow() {
                        return Ok(SessionOutcome::Stopped);
                    }
                    return Err(anyhow!("websocket connection ended"));
                }
            },
            _ = flow_tick.tick() => {
                if let Ok(bytes) = tokio::fs::read("/run/statix-flows/latest.json").await {
                    if let Ok(mut body) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                        let ts = body["ts"].as_u64().unwrap_or_default();
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
                        if ts > last_flow && now.abs_diff(ts) < 10000 {
                            last_flow = ts;
                            if let (Some((local, remote)), Some(rows)) =
                                (control, body["flows"].as_array_mut())
                            {
                                let src = local.ip().to_string();
                                let dst = remote.ip().to_string();
                                rows.retain(|row| !(row["protocol"] == "TCP"
                                    && row["src"] == src.as_str()
                                    && row["dst"] == dst.as_str()
                                    && row["sport"] == local.port()
                                    && row["dport"] == remote.port()));
                            }
                            body["runtimes"] = reconcile::flow_addresses();
                            let _ = outbound_tx.send(OutboundMessage::Flows(body));
                        }
                    }
                }
            },
            _ = publish_tick.tick() => publish_metrics_once(&outbound_tx),
            _ = system_tick.tick() => {
                if let Err(error) = publish_system_info_if_needed(
                    &outbound_tx,
                    false,
                    config.wireguard.as_ref(),
                    config.system_info_republish_interval_ms,
                    &mut last_system_info_hash,
                    &mut last_system_info_published_at,
                ).await {
                    warn!(error = %error, "system info publish failed");
                }
            }
            _ = resync_tick.tick() => {
                if let Some(desired) = &last_desired {
                    let _ = desired;
                    dispatch::resync_observed(&console_manager, &outbound_tx);
                }
            }
            changed = stop_rx.changed() => {
                if changed.is_ok() && *stop_rx.borrow() {
                    return Ok(SessionOutcome::Stopped);
                }
            }
        }
    }
}

fn publish_metrics_once(outbound_tx: &mpsc::UnboundedSender<OutboundMessage>) {
    match metrics::collect_metrics() {
        Ok(payload) => {
            let _ = outbound_tx.send(OutboundMessage::Metrics(Box::new(payload)));
            debug!("metrics payload queued");
        }
        Err(error) => warn!(error = %error, "metrics collection failed"),
    }
}

/// Queues a `system_info` frame when forced, when the payload hash changed,
/// or when `republish_interval_ms` has elapsed since the last one.
async fn publish_system_info_if_needed(
    outbound_tx: &mpsc::UnboundedSender<OutboundMessage>,
    force: bool,
    wireguard: Option<&WireGuardConfig>,
    republish_interval_ms: u64,
    last_hash: &mut Option<String>,
    last_published_at: &mut Option<Instant>,
) -> Result<()> {
    let payload = system_info::collect_system_info(wireguard).await?;
    let freshness_due = last_published_at
        .map(|instant| instant.elapsed() >= Duration::from_millis(republish_interval_ms))
        .unwrap_or(true);
    let changed = last_hash.as_ref() != Some(&payload.hash);

    if force || changed || freshness_due {
        let hash = payload.hash.clone();
        outbound_tx
            .send(OutboundMessage::SystemInfo(Box::new(payload)))
            .map_err(|_| anyhow!("system info channel closed"))?;
        *last_hash = Some(hash);
        *last_published_at = Some(Instant::now());
        debug!(changed, freshness_due, "system info payload queued");
    }

    Ok(())
}

async fn send<T, S>(ws: &mut S, kind: &'static str, body: T) -> Result<()>
where
    T: serde::Serialize,
    S: Sink<Message> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    let payload = protocol::encode(kind, body);
    ws.send(Message::Text(payload.into())).await?;
    Ok(())
}

/// Waits for the next incoming frame that `extract` recognizes, ignoring
/// (and logging) anything else — the handshake-phase counterpart of the main loop's
/// `await_ready`, tolerant of stray frames while waiting for one specific
/// handshake step.
async fn await_message<S, T>(
    ws: &mut S,
    timeout_ms: u64,
    mut extract: impl FnMut(IncomingMessage) -> Option<T>,
) -> Result<T>
where
    S: Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => match protocol::decode(&text) {
                    Ok(message) => {
                        if let Some(value) = extract(message) {
                            return Ok(value);
                        }
                    }
                    Err(error) => {
                        debug!(?error, "ignored malformed v2 frame during handshake");
                    }
                },
                Some(Ok(Message::Close(frame))) => {
                    let reason = frame
                        .map(|value| value.reason.to_string())
                        .unwrap_or_else(|| "websocket closed during handshake".to_owned());
                    return Err(anyhow!(reason));
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    return Err(anyhow!(error)).context("websocket handshake failed");
                }
                None => return Err(anyhow!("websocket closed before handshake completed")),
            }
        }
    })
    .await
    .map_err(|_| anyhow!("v2 handshake timed out after {} ms", timeout_ms))?
}
