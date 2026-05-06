//! Singleton module state plus persistence and event-emission helpers.
//!
//! The state lives behind a global `Mutex<Option<ModuleState>>` (so the C
//! ABI can be `extern "C"` and stateless from the caller's perspective).
//! All mutators must hold the mutex briefly; the inbound worker thread is
//! the same way around — see `inbound.rs`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use client::ChatClient;
use logos_rust_sdk::PluginProxy;
use serde::{Deserialize, Serialize};

use crate::delivery::SdkDelivery;
use crate::events::{Event, EventQueue};

// ── Persistence types (mirror chat-cli's AppState schema) ────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DisplayMessage {
    pub from_self: bool,
    pub content: String,
    pub timestamp: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChatSession {
    pub chat_id: String,
    pub nickname: Option<String>,
    pub messages: Vec<DisplayMessage>,
}

impl ChatSession {
    #[allow(dead_code)]
    pub fn display_name(&self) -> &str {
        self.nickname
            .as_deref()
            .unwrap_or_else(|| &self.chat_id[..8.min(self.chat_id.len())])
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct AppState {
    pub chats: HashMap<String, ChatSession>,
    /// User-overridden installation name. When `None`, the module returns
    /// `ChatClient::installation_name()`. libchat does not currently expose a
    /// rename API, so the override is purely local to this module's UI.
    #[serde(default)]
    pub installation_name: Option<String>,
}

// ── Delivery state ──────────────────────────────────────────────────────────

/// Mirrors the `state` payload of the `deliveryStateChanged` plugin event.
/// Free-form strings keep the wire contract loose; the QML side switches on
/// the value but does not enumerate it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveryState {
    pub state: String,  // "starting" | "online" | "error" | "stopped" | …
    pub detail: String,
}

impl DeliveryState {
    pub fn stopped() -> Self {
        Self { state: "stopped".into(), detail: String::new() }
    }
}

// ── ModuleState ───────────────────────────────────────────────────────────────

pub(crate) struct ModuleState {
    pub client: ChatClient<SdkDelivery>,
    pub state: AppState,
    pub state_path: PathBuf,
    pub event_queue: EventQueue,
    pub delivery_state: DeliveryState,
    /// Signal flag for the inbound worker. The worker observes this between
    /// poll iterations so shutdown() bounds wait time at one poll period.
    pub inbound_stop: Arc<AtomicBool>,
    /// Inbound worker handle. `Option` so `shutdown()` can `take()` it before
    /// `join`-ing while still under the module mutex.
    pub inbound_thread: Option<JoinHandle<()>>,
    /// Owns the delivery_module event subscription callbacks. Qt Remote
    /// Objects requires `acquireDynamic` + `waitForSource` to run on a Qt
    /// thread, so subscriptions are registered from chat_module_init
    /// (main thread). The C side stores raw pointers into PluginProxy's
    /// internal `Box<EventCallbackData>` allocations; dropping the proxy
    /// frees those allocations and would dangle the C pointers. Keep it
    /// alive for the module's lifetime.
    pub _delivery_subscriptions: PluginProxy,
}

// `ChatClient`'s internals (`libchat::Context`) hold `Rc<Identity>` and
// `Rc<RefCell<ChatStorage>>`, so neither `ChatClient` nor `ModuleState` are
// `Send` by auto-derive. We need them in a global `Mutex<Option<…>>` so the
// C ABI surface (which is callable from any thread Qt happens to dispatch
// from) plus the inbound worker thread can share access.
//
// Safety argument: every access to `ModuleState` is gated by `module_lock()`,
// so ChatClient's `Rc` is never touched concurrently. The Mutex provides the
// happens-before barrier needed to make the non-atomic refcount safe. We
// only assert `Send` (not `Sync`) — `Mutex<T>: Sync` follows automatically
// once `T: Send`. Mirrors `libchat/bin/chat-cli/src/transport/logos_delivery/
// wrapper.rs` (which does the same for `LogosNodeCtx`).
unsafe impl Send for ModuleState {}

pub(crate) static MODULE: OnceLock<Mutex<Option<ModuleState>>> = OnceLock::new();

pub(crate) fn module_lock() -> &'static Mutex<Option<ModuleState>> {
    MODULE.get_or_init(|| Mutex::new(None))
}

// ── Helpers ───────────────────────────────────────────────────────────────────

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn load_state(path: &Path) -> AppState {
    if path.exists() {
        if let Ok(contents) = fs::read_to_string(path) {
            if let Ok(s) = serde_json::from_str(&contents) {
                return s;
            }
        }
    }
    AppState::default()
}

pub(crate) fn save_state(state: &AppState, path: &Path) {
    if let Ok(json) = serde_json::to_string_pretty(state) {
        let _ = fs::write(path, json);
    }
}

/// Display name for the local installation: user override if set, otherwise
/// libchat's intrinsic `installation_name()`.
pub(crate) fn effective_installation_name(ms: &ModuleState) -> String {
    ms.state
        .installation_name
        .clone()
        .unwrap_or_else(|| ms.client.installation_name().to_owned())
}

/// Update delivery state and emit a plugin event. No-op if `state` matches
/// the current value.
pub(crate) fn set_delivery_state(ms: &mut ModuleState, state: &str, detail: &str) {
    if ms.delivery_state.state == state && ms.delivery_state.detail == detail {
        return;
    }
    ms.delivery_state = DeliveryState {
        state: state.to_owned(),
        detail: detail.to_owned(),
    };
    ms.event_queue.push_back(Event::DeliveryStateChanged {
        state: state.to_owned(),
        detail: detail.to_owned(),
    });
}

/// Decrypt a single inbound payload and reflect it in local state.
///
/// Called from the inbound worker thread under the module mutex. Pulled out
/// of `lib.rs` so the inbound thread can call it without re-entering the C
/// ABI surface.
pub(crate) fn process_payload(ms: &mut ModuleState, payload: &[u8]) {
    match ms.client.receive(payload) {
        Ok(Some(content)) => {
            let chat_id = content.conversation_id.clone();
            let is_new = content.is_new_convo && !ms.state.chats.contains_key(&chat_id);

            if is_new {
                let session = ChatSession {
                    chat_id: chat_id.clone(),
                    nickname: None,
                    messages: Vec::new(),
                };
                ms.state.chats.insert(chat_id.clone(), session);

                let peer_label = chat_id[..8.min(chat_id.len())].to_string();
                ms.event_queue.push_back(Event::ConversationCreated {
                    convo_id: chat_id.clone(),
                    is_outgoing: false,
                    peer_label,
                });
            }

            if !content.data.is_empty() {
                let text = String::from_utf8_lossy(&content.data).to_string();
                let ts = now_ms();

                if let Some(session) = ms.state.chats.get_mut(&chat_id) {
                    session.messages.push(DisplayMessage {
                        from_self: false,
                        content: text.clone(),
                        timestamp: ts,
                    });
                }

                ms.event_queue.push_back(Event::MessageReceived {
                    convo_id: chat_id,
                    from_self: false,
                    content: text,
                    timestamp_ms: ts,
                    is_new_convo: is_new,
                });
            }

            save_state(&ms.state, &ms.state_path);
        }
        Ok(None) => {}
        Err(e) => eprintln!("chat_module: receive error: {e:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_tmp(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "rust-chat-module-test-{}-{}-{}",
            name,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn load_state_returns_default_when_missing() {
        let dir = fresh_tmp("missing");
        let p = dir.join("history.json");
        let s = load_state(&p);
        assert!(s.chats.is_empty());
        assert_eq!(s.installation_name, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_state_round_trips() {
        let dir = fresh_tmp("rt");
        let p = dir.join("history.json");
        let mut s = AppState::default();
        s.installation_name = Some("alice".into());
        s.chats.insert(
            "convo".into(),
            ChatSession {
                chat_id: "convo".into(),
                nickname: Some("bob".into()),
                messages: vec![DisplayMessage {
                    from_self: true,
                    content: "hi".into(),
                    timestamp: 42,
                }],
            },
        );
        save_state(&s, &p);

        let loaded = load_state(&p);
        assert_eq!(loaded.installation_name.as_deref(), Some("alice"));
        assert_eq!(loaded.chats.len(), 1);
        let convo = &loaded.chats["convo"];
        assert_eq!(convo.nickname.as_deref(), Some("bob"));
        assert_eq!(convo.messages.len(), 1);
        assert_eq!(convo.messages[0].content, "hi");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_state_tolerates_old_schema_without_installation_name() {
        let dir = fresh_tmp("oldschema");
        let p = dir.join("history.json");
        // Older schema with only `chats` — `installation_name` was added
        // later. Verify we deserialise it without error.
        fs::write(&p, r#"{"chats":{}}"#).unwrap();
        let s = load_state(&p);
        assert_eq!(s.installation_name, None);
        assert!(s.chats.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn chat_session_display_name_falls_back_to_chat_id_prefix() {
        let s = ChatSession {
            chat_id: "abcdef0123456789".into(),
            nickname: None,
            messages: Vec::new(),
        };
        assert_eq!(s.display_name(), "abcdef01");

        let with_nick = ChatSession { nickname: Some("alice".into()), ..s };
        assert_eq!(with_nick.display_name(), "alice");
    }
}
