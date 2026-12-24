use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::{connect_async, tungstenite::protocol::Message};

const WS_POST_CHANNEL_CAPACITY: usize = 256;
const WS_POST_REQUEST_TIMEOUT_SECS: u64 = 15;
const WS_POST_RECONNECT_BASE_MS: u64 = 500;
const WS_POST_RECONNECT_MAX_MS: u64 = 10_000;
const WS_POST_HEARTBEAT_SECS: u64 = 30;

static WS_POST_CLIENTS: OnceLock<Mutex<HashMap<String, WsPostChannels>>> = OnceLock::new();

#[derive(Debug, Clone)]
struct WsPostChannels {
    urgent: mpsc::Sender<WsPostRequest>,
    high: mpsc::Sender<WsPostRequest>,
    low: mpsc::Sender<WsPostRequest>,
}

#[derive(Debug, Clone)]
pub struct WsPostClient {
    sender: mpsc::Sender<WsPostRequest>,
}

#[derive(Debug)]
struct WsPostRequest {
    request_type: &'static str,
    payload: Value,
    response: oneshot::Sender<Result<Value, String>>,
    dispatched: Arc<AtomicBool>,
    // Local admission only. Never add transport metadata to the signed frame.
    send_before_ms: Option<u64>,
}

#[derive(Debug)]
pub struct WsPostNotDispatched(pub String);

impl std::fmt::Display for WsPostNotDispatched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "websocket post not dispatched: {}", self.0)
    }
}

impl std::error::Error for WsPostNotDispatched {}

#[derive(Debug, Deserialize)]
struct WsEnvelope {
    channel: String,
    #[serde(default)]
    data: Value,
}

#[derive(Debug, Deserialize)]
struct WsPostData {
    id: u64,
    response: WsPostResponse,
}

#[derive(Debug, Deserialize)]
struct WsPostResponse {
    #[serde(rename = "type")]
    response_type: String,
    #[serde(default)]
    payload: Value,
}

impl WsPostClient {
    pub fn for_environment(environment: &str) -> Self {
        Self::for_priority(environment, 1)
    }

    /// Risk exits use the highest-priority queue on the process-wide physical
    /// post socket. This avoids exhausting the venue connection quota while
    /// ensuring ordinary orders and monitoring reads cannot sit in front of an
    /// emergency request.
    pub fn for_emergency_environment(environment: &str) -> Self {
        Self::for_priority(environment, 0)
    }

    /// Monitoring reads share the process-wide physical socket at low priority.
    pub fn for_monitor_environment(environment: &str) -> Self {
        Self::for_priority(environment, 2)
    }

    fn for_priority(environment: &str, priority: u8) -> Self {
        let environment = environment.trim().to_ascii_lowercase();
        let registry_key = environment.clone();
        let clients = WS_POST_CLIENTS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = clients.lock().expect("ws post client registry poisoned");
        if let Some(channels) = guard.get(&registry_key) {
            return Self {
                sender: match priority {
                    0 => channels.urgent.clone(),
                    1 => channels.high.clone(),
                    _ => channels.low.clone(),
                },
            };
        }

        let (urgent, urgent_rx) = mpsc::channel(WS_POST_CHANNEL_CAPACITY);
        let (high, high_rx) = mpsc::channel(WS_POST_CHANNEL_CAPACITY);
        let (low, low_rx) = mpsc::channel(WS_POST_CHANNEL_CAPACITY);
        let channels = WsPostChannels { urgent, high, low };
        tokio::spawn(run_ws_post_worker(
            environment,
            registry_key.clone(),
            urgent_rx,
            high_rx,
            low_rx,
        ));
        let client = Self {
            sender: match priority {
                0 => channels.urgent.clone(),
                1 => channels.high.clone(),
                _ => channels.low.clone(),
            },
        };
        guard.insert(registry_key, channels);
        client
    }

    pub async fn post_action(&self, payload: Value) -> Result<Value> {
        self.post("action", payload, None).await
    }

    pub(crate) async fn post_action_before(&self, payload: Value, send_before_ms: u64) -> Result<Value> {
        if crate::domain::now_ms() >= send_before_ms {
            return Err(WsPostNotDispatched("expired before enqueue".into()).into());
        }
        self.post("action", payload, Some(send_before_ms)).await
    }

    pub async fn post_info(&self, payload: Value) -> Result<Value> {
        self.post("info", payload, None).await
    }

    async fn post(&self, request_type: &'static str, payload: Value, send_before_ms: Option<u64>) -> Result<Value> {
        let (response_tx, response_rx) = oneshot::channel();
        let dispatched = Arc::new(AtomicBool::new(false));
        let enqueued = self.sender
            .send(WsPostRequest {
                request_type,
                payload,
                response: response_tx,
                dispatched: dispatched.clone(),
                send_before_ms,
            })
            .await;
        if enqueued.is_err() && send_before_ms.is_some() {
            return Err(WsPostNotDispatched("worker closed before enqueue".into()).into());
        }
        enqueued.context("websocket post worker is not running")?;

        let response = match tokio::time::timeout(
            Duration::from_secs(WS_POST_REQUEST_TIMEOUT_SECS),
            response_rx,
        )
        .await
        {
            // Only a dropped sender can prove it will never race the caller
            // and dispatch later. A local timeout alone cannot prove this.
            Ok(Err(_)) if send_before_ms.is_some() && !dispatched.load(Ordering::Acquire) => {
                return Err(WsPostNotDispatched("dropped before websocket send".into()).into());
            }
            Ok(response) => response.context("websocket post response channel closed")?,
            Err(_) if send_before_ms.is_none() && !dispatched.load(Ordering::Acquire) => {
                return Err(WsPostNotDispatched(
                    "connection unavailable until request deadline".into(),
                )
                .into());
            }
            Err(_) => return Err(anyhow!("websocket post response timed out after dispatch")),
        };

        response.map_err(anyhow::Error::msg)
    }
}

async fn run_ws_post_worker(
    environment: String,
    lane: String,
    mut urgent: mpsc::Receiver<WsPostRequest>,
    mut high: mpsc::Receiver<WsPostRequest>,
    mut low: mpsc::Receiver<WsPostRequest>,
) {
    let mut reconnect_ms = WS_POST_RECONNECT_BASE_MS;
    loop {
        match run_connected_ws_post_worker(&environment, &mut urgent, &mut high, &mut low).await {
            Ok(()) => return,
            Err(error) => {
                tracing::warn!(
                    environment = %environment,
                    lane = %lane,
                    error = %format!("{error:#}"),
                    reconnect_ms,
                    "websocket post worker disconnected; reconnecting"
                );
                tokio::time::sleep(Duration::from_millis(reconnect_ms)).await;
                reconnect_ms = (reconnect_ms * 2).min(WS_POST_RECONNECT_MAX_MS);
            }
        }
    }
}

async fn run_connected_ws_post_worker(
    environment: &str,
    urgent: &mut mpsc::Receiver<WsPostRequest>,
    high: &mut mpsc::Receiver<WsPostRequest>,
    low: &mut mpsc::Receiver<WsPostRequest>,
) -> Result<()> {
    let (stream, _) = connect_async(ws_url(environment))
        .await
        .with_context(|| format!("failed to connect websocket post channel for {environment}"))?;
    tracing::info!(environment = %environment, "websocket post channel connected");
    let (mut writer, mut reader) = stream.split();
    let mut pending = HashMap::<u64, oneshot::Sender<Result<Value, String>>>::new();
    let mut next_id = 1_u64;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(WS_POST_HEARTBEAT_SECS));

    loop {
        tokio::select! {
            request = receive_request(urgent, high, low) => {
                let Some(request) = request else { return Ok(()); };
                // The caller may have timed out while this worker was reconnecting.
                // Never dispatch an orphaned signed request after its waiter is gone.
                if !request_is_live(&request) {
                    continue;
                }
                let id = next_id;
                next_id = next_id.saturating_add(1).max(1);
                let frame = json!({
                    "method": "post",
                    "id": id,
                    "request": {
                        "type": request.request_type,
                        "payload": request.payload,
                    },
                });
                let frame = Message::Text(frame.to_string());
                let timed = request.send_before_ms.is_some();
                if let Some(deadline) = request.send_before_ms {
                    // Wait for writer capacity *before* the final clock check.
                    // No await is allowed between that check and start_send.
                    let left = deadline.saturating_sub(crate::domain::now_ms());
                    if left == 0 { continue; }
                    let ready = std::future::poll_fn(|cx| writer.poll_ready_unpin(cx));
                    match tokio::time::timeout(Duration::from_millis(left), ready).await {
                        Err(_) => continue,
                        Ok(Err(error)) => {
                            fail_pending(&mut pending, format!("websocket post writer unavailable: {error}"));
                            return Err(error).context("websocket post writer unavailable");
                        }
                        Ok(Ok(())) => {}
                    }
                }
                if !begin_dispatch(&request, crate::domain::now_ms) { continue; }
                pending.insert(id, request.response);
                let result = if timed {
                    match writer.start_send_unpin(frame) {
                        Ok(()) => writer.flush().await,
                        Err(error) => Err(error),
                    }
                } else {
                    writer.send(frame).await
                };
                if let Err(error) = result {
                    fail_pending(&mut pending, format!("failed to send websocket post request: {error}"));
                    return Err(error).context("failed to send websocket post request");
                }
            }
            message = reader.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if let Err(error) = handle_ws_post_message(&text, &mut pending) {
                            tracing::warn!(error = %format!("{error:#}"), "failed to handle websocket post message");
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        writer.send(Message::Pong(payload)).await.context("failed to send websocket pong")?;
                    }
                    Some(Ok(Message::Close(frame))) => {
                        fail_pending(&mut pending, "websocket post channel closed".to_string());
                        return Err(anyhow!("websocket post channel closed: {frame:?}"));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        fail_pending(&mut pending, format!("websocket post read error: {error}"));
                        return Err(error).context("websocket post read error");
                    }
                    None => {
                        fail_pending(&mut pending, "websocket post stream ended".to_string());
                        return Err(anyhow!("websocket post stream ended"));
                    }
                }
            }
            _ = heartbeat.tick() => {
                writer
                    .send(Message::Text(json!({"method":"ping"}).to_string()))
                    .await
                    .context("failed to send websocket post heartbeat")?;
            }
        }
    }
}

async fn receive_request(
    urgent: &mut mpsc::Receiver<WsPostRequest>,
    high: &mut mpsc::Receiver<WsPostRequest>,
    low: &mut mpsc::Receiver<WsPostRequest>,
) -> Option<WsPostRequest> {
    tokio::select! {
        biased;
        request = urgent.recv() => request,
        request = high.recv() => request,
        request = low.recv() => request,
    }
}

fn request_is_live(request: &WsPostRequest) -> bool {
    !request.response.is_closed()
}

fn begin_dispatch(request: &WsPostRequest, now: impl FnOnce() -> u64) -> bool {
    if request.send_before_ms.is_some_and(|deadline| !request_is_live(request) || now() >= deadline) {
        return false;
    }
    request.dispatched.store(true, Ordering::Release);
    true
}

fn handle_ws_post_message(
    text: &str,
    pending: &mut HashMap<u64, oneshot::Sender<Result<Value, String>>>,
) -> Result<()> {
    let envelope: WsEnvelope = serde_json::from_str(text).context("invalid websocket envelope")?;
    if envelope.channel != "post" {
        return Ok(());
    }
    let data: WsPostData =
        serde_json::from_value(envelope.data).context("invalid websocket post payload")?;
    let Some(response) = pending.remove(&data.id) else {
        return Ok(());
    };

    let payload = data.response.payload;
    let result = match data.response.response_type.as_str() {
        "action" | "info" => Ok(payload),
        "error" => Err(error_payload_to_string(payload)),
        other => Err(format!("unexpected websocket post response type {other}")),
    };
    let _ = response.send(result);
    Ok(())
}

fn fail_pending(
    pending: &mut HashMap<u64, oneshot::Sender<Result<Value, String>>>,
    message: String,
) {
    for (_, sender) in pending.drain() {
        let _ = sender.send(Err(message.clone()));
    }
}

fn error_payload_to_string(payload: Value) -> String {
    match payload {
        Value::String(message) => message,
        other => other.to_string(),
    }
}

fn ws_url(environment: &str) -> &'static str {
    if environment.eq_ignore_ascii_case("testnet") {
        "wss://api.hyperliquid-testnet.xyz/ws"
    } else {
        "wss://api.hyperliquid.xyz/ws"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(label: &str) -> (WsPostRequest, oneshot::Receiver<Result<Value, String>>) {
        let (tx, rx) = oneshot::channel();
        (
            WsPostRequest {
                request_type: "info",
                payload: json!({"label":label}),
                response: tx,
                dispatched: Arc::new(AtomicBool::new(false)),
                send_before_ms: None,
            },
            rx,
        )
    }

    #[tokio::test]
    async fn high_priority_requests_precede_monitoring_reads() {
        let (_urgent_tx, mut urgent_rx) = mpsc::channel(2);
        let (high_tx, mut high_rx) = mpsc::channel(2);
        let (low_tx, mut low_rx) = mpsc::channel(2);
        let (low, _low_reply) = request("low");
        let (high, _high_reply) = request("high");
        low_tx.send(low).await.unwrap();
        high_tx.send(high).await.unwrap();
        let selected = receive_request(&mut urgent_rx, &mut high_rx, &mut low_rx)
            .await
            .unwrap();
        assert_eq!(selected.payload["label"], "high");
    }

    #[tokio::test]
    async fn emergency_requests_precede_orders_and_monitoring_reads() {
        let (urgent_tx, mut urgent_rx) = mpsc::channel(2);
        let (high_tx, mut high_rx) = mpsc::channel(2);
        let (low_tx, mut low_rx) = mpsc::channel(2);
        let (low, _low_reply) = request("low");
        let (high, _high_reply) = request("high");
        let (urgent, _urgent_reply) = request("urgent");
        low_tx.send(low).await.unwrap();
        high_tx.send(high).await.unwrap();
        urgent_tx.send(urgent).await.unwrap();
        let selected = receive_request(&mut urgent_rx, &mut high_rx, &mut low_rx)
            .await
            .unwrap();
        assert_eq!(selected.payload["label"], "urgent");
    }

    #[test]
    fn abandoned_request_is_never_dispatchable_after_reconnect() {
        let (request, reply) = request("abandoned");
        assert!(request_is_live(&request));
        drop(reply);
        assert!(!request_is_live(&request));
    }

    #[test]
    fn local_dispatch_deadline_is_strict_and_only_applies_to_opted_in_actions() {
        let (ordinary, _waiter) = request("ordinary");
        assert!(begin_dispatch(&ordinary, || panic!("ordinary request read the entry clock")));
        for at in [999, 1_000, 1_001] {
            let (mut entry, _waiter) = request("open");
            entry.send_before_ms = Some(1_000);
            assert_eq!(begin_dispatch(&entry, || at), at < 1_000);
            assert_eq!(entry.dispatched.load(Ordering::Acquire), at < 1_000);
        }
        let (mut orphan, waiter) = request("orphan");
        orphan.send_before_ms = Some(1_000);
        drop(waiter);
        assert!(!begin_dispatch(&orphan, || 999));
        assert!(!orphan.dispatched.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn expired_entry_never_enqueues_and_a_lost_response_after_dispatch_is_uncertain() {
        let (tx, mut rx) = mpsc::channel(1);
        let client = WsPostClient { sender: tx };
        let signed = json!({"action":{"type":"order"},"expiresAfter":123});
        let error = client.post_action_before(signed.clone(),0).await.unwrap_err();
        assert!(error.is::<WsPostNotDispatched>());
        assert!(rx.try_recv().is_err());
        for send in [false,true] {
            let deadline = crate::domain::now_ms()+5_000;
            let receive = async {
                let entry = rx.recv().await.unwrap();
                assert_eq!(entry.payload, signed);
                assert_eq!(entry.request_type,"action");
                assert_eq!(entry.send_before_ms, Some(deadline));
                assert_eq!(begin_dispatch(&entry, || if send {deadline-1} else {deadline}),send);
                drop(entry);
            };
            let (reply,()) = tokio::join!(client.post_action_before(signed.clone(),deadline),receive);
            assert_eq!(reply.unwrap_err().is::<WsPostNotDispatched>(),!send);
        }
    }
}
