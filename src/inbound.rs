//! Background worker that processes delivery_module's events.
//!
//! Two `delivery_module` events drive this worker:
//!
//! * `messageReceived` — inbound libchat envelopes; passed straight into
//!   `ChatClient::receive` after decoding.
//! * `connectionStateChanged` — drives the local `delivery_state` so the UI
//!   can show "online" / "error" without polling.
//!
//! Subscription happens on the **main thread** during `chat_module_init`
//! (Qt Remote Objects' `acquireDynamic` + `waitForSource` require a Qt
//! thread; calling them from this background thread deadlocks). The
//! subscription handle (`PluginProxy`) and event receivers are then handed
//! over to this thread, which only does channel I/O and decoding.
//!
//! Processing happens *on this thread*, holding the module mutex briefly
//! per event. Readers of the C ABI therefore never trigger IPC themselves.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use logos_rust_sdk::EventData;

use crate::module::{module_lock, process_payload, save_state, set_delivery_state};

// FIXME(libchat-topic): Mirror chat-cli's behaviour by accepting any topic
// under this prefix. Senders use `/logos-chat/1/<delivery_address>/proto`,
// chat-cli subscribes to the literal placeholder `delivery_address`. Both
// arrive here on the wire (libp2p delivers regardless of topic match for the
// shard), so we filter loosely and let `ChatClient::receive` discriminate.
pub(crate) const INBOUND_TOPIC_PREFIX: &str = "/logos-chat/1/";

const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Spawn the worker with already-subscribed event receivers. Subscriptions
/// must be created on the main thread (see module-level docs); the returned
/// handle is owned by `ModuleState`; on shutdown, signal `stop` and `join`.
pub(crate) fn spawn(
    stop: Arc<AtomicBool>,
    messages: Receiver<EventData>,
    conn: Option<Receiver<EventData>>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("rust-chat-inbound".into())
        .spawn(move || run(stop, messages, conn))
        .expect("failed to spawn inbound thread")
}

fn run(stop: Arc<AtomicBool>, messages: Receiver<EventData>, conn: Option<Receiver<EventData>>) {
    while !stop.load(Ordering::Relaxed) {
        let mut did_work = false;

        match messages.try_recv() {
            Ok(evt) => {
                let topic = evt.get_str(1).unwrap_or("");
                let payload_b64 = evt.get_str(2).unwrap_or("");
                handle_message_received(topic, payload_b64);
                did_work = true;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => return,
        }

        if let Some(events) = conn.as_ref() {
            match events.try_recv() {
                Ok(evt) => {
                    let status = evt.get_str(0).unwrap_or("").to_owned();
                    let detail = evt.get_str(1).unwrap_or("").to_owned();
                    handle_connection_state(&status, &detail);
                    did_work = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    // Lose only the connection-state stream; messageReceived
                    // may still be live.
                }
            }
        }

        if !did_work {
            thread::sleep(POLL_INTERVAL);
        }
    }
}

fn handle_message_received(topic: &str, payload_b64: &str) {
    if !topic.starts_with(INBOUND_TOPIC_PREFIX) {
        return;
    }
    let candidates = decode_payload_candidates(payload_b64);
    if candidates.is_empty() {
        eprintln!("chat_module inbound: payload is not valid base64");
        return;
    }

    let mut g = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return, // mutex poisoned
    };
    let ms = match g.as_mut() {
        Some(ms) => ms,
        None => return, // shut down between subscribe and now
    };

    for bytes in &candidates {
        let chats_before = ms.state.chats.len();
        let queue_before = ms.event_queue.len();
        process_payload(ms, bytes);
        let progressed =
            ms.state.chats.len() != chats_before || ms.event_queue.len() != queue_before;
        if progressed {
            break;
        }
    }
    save_state(&ms.state, &ms.state_path);
}

fn handle_connection_state(status: &str, detail: &str) {
    let mut g = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if let Some(ms) = g.as_mut() {
        let mapped = map_connection_status(status);
        set_delivery_state(ms, mapped, detail);
    }
}

/// Decode the base64 payload `delivery_module` emits in `messageReceived`.
///
/// `delivery_module` always emits the wire bytes as a base64 string
/// (`payloadBytes.toBase64()`), so a single decode round normally yields the
/// libchat envelope `chat-cli` and this module both publish (matching
/// `BASE64.encode(envelope.data)` on the way out). We additionally try a
/// second decode as a fallback for any peer still running the legacy
/// double-base64 path (older `delivery_module` builds re-encoded the
/// caller-supplied base64 string before handing it to liblogosdelivery).
/// Both candidates are returned; `ChatClient::receive` discriminates.
pub(crate) fn decode_payload_candidates(payload_b64: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::with_capacity(2);
    if let Ok(once) = BASE64.decode(payload_b64) {
        if let Ok(twice) = BASE64.decode(&once) {
            out.push(twice);
        }
        out.push(once);
    }
    out
}

/// Map `delivery_module`'s freeform `connectionStatus` strings onto the
/// vocabulary the QML side switches on.
pub(crate) fn map_connection_status(status: &str) -> &'static str {
    let s = status.to_ascii_lowercase();
    if s.contains("disc") || s.contains("error") || s.contains("fail") {
        "error"
    } else if s.contains("connect") || s.contains("online") || s.contains("ready") {
        "online"
    } else if s.contains("start") || s.contains("connect") {
        "starting"
    } else {
        "online" // unknown but non-error → assume up
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_decode_unwraps_two_layers() {
        // base64("hello") = "aGVsbG8="; base64("aGVsbG8=") = "YUdWc2JHOD0="
        let cands = decode_payload_candidates("YUdWc2JHOD0=");
        assert!(cands.iter().any(|c| c == b"hello"));
        assert!(cands.iter().any(|c| c == b"aGVsbG8="));
    }

    #[test]
    fn single_decode_when_inner_is_not_base64() {
        // "@@@@" base64-decodes to invalid bytes; only the single-decode
        // candidate should be present.
        let cands = decode_payload_candidates("aGVsbG8=");
        assert!(cands.iter().any(|c| c == b"hello"));
    }

    #[test]
    fn invalid_base64_returns_empty() {
        let cands = decode_payload_candidates("not base64!!!");
        assert!(cands.is_empty());
    }

    #[test]
    fn connection_status_mapping_buckets() {
        assert_eq!(map_connection_status("connected"), "online");
        assert_eq!(map_connection_status("Online"), "online");
        assert_eq!(map_connection_status("ready"), "online");
        assert_eq!(map_connection_status("disconnected"), "error");
        assert_eq!(map_connection_status("error: something"), "error");
        assert_eq!(map_connection_status("connect-failed"), "error");
    }
}
