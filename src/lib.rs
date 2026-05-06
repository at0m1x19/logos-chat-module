//! chat_module — C ABI boundary.
//!
//! Each `extern "C"` function below is a thin marshaller: parse C arguments,
//! acquire the global module mutex, delegate to internal helpers, and turn
//! results back into C-friendly values. No business logic lives here.
//!
//! Inbound IPC (events from `delivery_module`) is processed entirely on the
//! background `rust-chat-inbound` thread (see `inbound.rs`); readers below
//! never trigger IPC themselves and so don't block the QML poll behind a
//! Waku round-trip.

mod delivery;
mod events;
mod inbound;
mod module;

use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::fs;
use std::os::raw::c_char;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use client::{ChatClient, ConversationIdOwned, StorageConfig};

use events::{Event, drain_to_json};
use module::{
    ChatSession, DeliveryState, DisplayMessage, ModuleState, effective_installation_name,
    load_state, module_lock, now_ms, save_state, set_delivery_state,
};

// ── Error codes (mirror chat_module.h) ───────────────────────────────────────

const OK: i32 = 0;
const ERR_NOT_INIT: i32 = -1;
#[allow(dead_code)]
const ERR_ALREADY: i32 = -2;
const ERR_BAD_ARG: i32 = -3;
const ERR_DELIVERY: i32 = -4;
const ERR_INTERNAL: i32 = -5;
const ERR_NOT_FOUND: i32 = -6;

// ── Lifecycle ────────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn chat_module_init(
    instance_path: *const c_char,
    delivery_preset: *const c_char,
    tcp_port: i32,
) -> i32 {
    let instance_path = match unsafe_str(instance_path) {
        Some(s) => s,
        None => return ERR_BAD_ARG,
    };
    let preset = unsafe_str(delivery_preset).unwrap_or("logos.dev");

    let mut guard = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return ERR_INTERNAL,
    };
    if guard.is_some() {
        return OK; // idempotent
    }

    if let Err(e) = fs::create_dir_all(instance_path) {
        eprintln!("chat_module_init: cannot create instance_path: {e}");
        return ERR_INTERNAL;
    }

    let db_path = format!("{instance_path}/identity.db");
    // Static key derived from the instance path. Not secret; satisfies
    // SQLCipher's keying requirement. A user-provided passphrase is a
    // future enhancement.
    let key = format!("rust-chat-{}", instance_path.replace('/', "_"));
    let storage = StorageConfig::Encrypted { path: db_path, key };

    // Bootstrap delivery_module. The contract (`delivery_module_plugin.h`)
    // says all calls are synchronous; no readiness wait needed once `start`
    // returns OK.
    let config_json = serde_json::json!({
        "mode": "Core",
        "preset": preset,
        "tcpPort": tcp_port,
        "logLevel": "ERROR",
    })
    .to_string();

    let sdk = logos_rust_sdk::LogosModuleSDK::new();
    let dm = sdk.plugin("delivery_module");

    let no_args: &[&str] = &[];
    for (method, args) in [
        ("createNode", &[config_json.as_str()] as &[&str]),
        ("start", no_args),
    ] {
        match dm.call_sync(method, args) {
            Ok(r) if r.success => {}
            Ok(r) => {
                eprintln!("chat_module_init: delivery_module.{method} failed: {}", r.message);
                return ERR_DELIVERY;
            }
            Err(e) => {
                eprintln!("chat_module_init: delivery_module.{method} IPC error: {e}");
                return ERR_DELIVERY;
            }
        }
    }

    // Subscribe to inbound — failure here means we won't receive anything,
    // so fail-fast rather than silently running deaf.
    let inbound_topic = "/logos-chat/1/delivery_address/proto";
    match dm.call_sync("subscribe", &[inbound_topic]) {
        Ok(r) if r.success => {}
        Ok(r) => {
            eprintln!("chat_module_init: subscribe failed: {}", r.message);
            return ERR_DELIVERY;
        }
        Err(e) => {
            eprintln!("chat_module_init: subscribe IPC error: {e}");
            return ERR_DELIVERY;
        }
    }

    let client = match ChatClient::open("logos-chat", storage, delivery::SdkDelivery) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("chat_module_init: ChatClient::open failed: {e:?}");
            return ERR_INTERNAL;
        }
    };

    let state_path = std::path::PathBuf::from(format!("{instance_path}/history.json"));
    let state = load_state(&state_path);

    // Subscribe to delivery_module events on this (main / Qt) thread.
    //
    // logos-rust-sdk's `PluginProxy::on()` ultimately calls Qt RemoteObjects'
    // `acquireDynamic` + `waitForSource`, which require the calling thread to
    // be a Qt event-loop thread. Calling them from the inbound worker thread
    // deadlocks (the source description signal fires on the main thread; the
    // worker's nested QEventLoop never sees it). We're inside a Q_INVOKABLE
    // dispatched from the QML caller, so the main thread's event loop is
    // available (re-entered via waitForSource's nested loop). The receivers
    // are mpsc channels — `Send` — so we hand them to the worker.
    let mut delivery_subscriptions = sdk.plugin("delivery_module");
    let messages_rx = match delivery_subscriptions.on("messageReceived") {
        Ok(rx) => rx,
        Err(e) => {
            eprintln!("chat_module_init: subscribe(messageReceived) failed: {e}");
            return ERR_DELIVERY;
        }
    };
    let conn_rx = match delivery_subscriptions.on("connectionStateChanged") {
        Ok(rx) => Some(rx),
        Err(e) => {
            // Non-fatal: messaging still works; we just won't surface
            // delivery_state changes pushed by the node.
            eprintln!("chat_module_init: subscribe(connectionStateChanged) failed: {e}");
            None
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let thread = inbound::spawn(stop.clone(), messages_rx, conn_rx);

    *guard = Some(ModuleState {
        client,
        state,
        state_path,
        event_queue: VecDeque::new(),
        delivery_state: DeliveryState::stopped(),
        inbound_stop: stop,
        inbound_thread: Some(thread),
        _delivery_subscriptions: delivery_subscriptions,
    });

    // Transition to "online" via set_delivery_state so the
    // `deliveryStateChanged` event is queued for the QML poll.
    if let Some(ms) = guard.as_mut() {
        set_delivery_state(ms, "online", "");
    }

    OK
}

#[no_mangle]
pub extern "C" fn chat_module_shutdown() -> i32 {
    let taken = {
        let mut guard = match module_lock().lock() {
            Ok(g) => g,
            Err(_) => return ERR_INTERNAL,
        };
        guard.take()
    };

    if let Some(mut ms) = taken {
        ms.inbound_stop.store(true, Ordering::Relaxed);
        if let Some(handle) = ms.inbound_thread.take() {
            // Bounded by inbound::POLL_INTERVAL; ~50 ms worst case.
            let _ = handle.join();
        }
        // Persist any pending state mutations one last time.
        save_state(&ms.state, &ms.state_path);
    }

    // Note: we do NOT call delivery_module.stop(). Module lifecycle for
    // shared dependencies belongs to liblogos, not to dependents. Stopping
    // it here would break any other module that also depends on
    // delivery_module.

    OK
}

// ── Identity ─────────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn chat_module_get_installation_name() -> *mut c_char {
    let guard = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return std::ptr::null_mut(),
    };
    match guard.as_ref() {
        None => std::ptr::null_mut(),
        Some(ms) => to_c_string(&effective_installation_name(ms)),
    }
}

#[no_mangle]
pub extern "C" fn chat_module_set_installation_name(name: *const c_char) -> i32 {
    let name = match unsafe_str(name) {
        Some(s) => s,
        None => return ERR_BAD_ARG,
    };
    let mut guard = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return ERR_INTERNAL,
    };
    match guard.as_mut() {
        None => ERR_NOT_INIT,
        Some(ms) => {
            ms.state.installation_name = if name.is_empty() {
                None
            } else {
                Some(name.to_owned())
            };
            save_state(&ms.state, &ms.state_path);
            OK
        }
    }
}

#[no_mangle]
pub extern "C" fn chat_module_create_intro_bundle_b64() -> *mut c_char {
    // libchat's create_intro_bundle already returns the bundle as a UTF-8
    // string of the form "logos_chatintro_1_<URL_SAFE_NO_PAD-base64>"
    // (see libchat/.../inbox/introduction.rs). chat-cli exchanges this form
    // verbatim — wrapping it in another base64 layer here would diverge from
    // the canonical wire format and break interop.
    let mut guard = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return std::ptr::null_mut(),
    };
    match guard.as_mut() {
        None => std::ptr::null_mut(),
        Some(ms) => match ms.client.create_intro_bundle() {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(s) => to_c_string(&s),
                Err(_) => {
                    eprintln!("create_intro_bundle: bundle bytes are not UTF-8");
                    std::ptr::null_mut()
                }
            },
            Err(e) => {
                eprintln!("create_intro_bundle failed: {e:?}");
                std::ptr::null_mut()
            }
        },
    }
}

// ── Conversations ─────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn chat_module_create_conversation(
    peer_intro_b64: *const c_char,
    initial_content: *const c_char,
) -> *mut c_char {
    // The bundle is libchat's native "logos_chatintro_1_<base64>" string;
    // libchat's Introduction::try_from parses it directly. See the
    // companion comment in chat_module_create_intro_bundle_b64.
    let bundle = match unsafe_str(peer_intro_b64) {
        Some(s) => s,
        None => return std::ptr::null_mut(),
    };
    let content = unsafe_str(initial_content).unwrap_or("");

    let mut guard = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return std::ptr::null_mut(),
    };
    let ms = match guard.as_mut() {
        None => return std::ptr::null_mut(),
        Some(ms) => ms,
    };

    match ms.client.create_conversation(bundle.as_bytes(), content.as_bytes()) {
        Ok(convo_id) => {
            let chat_id = convo_id.to_string();
            let ts = now_ms();

            let mut session = ChatSession {
                chat_id: chat_id.clone(),
                nickname: None,
                messages: Vec::new(),
            };
            if !content.is_empty() {
                session.messages.push(DisplayMessage {
                    from_self: true,
                    content: content.to_string(),
                    timestamp: ts,
                });
            }
            let peer_label = chat_id[..8.min(chat_id.len())].to_string();
            ms.state.chats.insert(chat_id.clone(), session);
            ms.event_queue.push_back(Event::ConversationCreated {
                convo_id: chat_id.clone(),
                is_outgoing: true,
                peer_label,
            });
            save_state(&ms.state, &ms.state_path);

            to_c_string(&chat_id)
        }
        Err(e) => {
            eprintln!("create_conversation failed: {e:?}");
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "C" fn chat_module_list_conversations_json() -> *mut c_char {
    let guard = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return to_c_string("[]"),
    };
    let ms = match guard.as_ref() {
        None => return to_c_string("[]"),
        Some(ms) => ms,
    };

    let items: Vec<serde_json::Value> = ms
        .state
        .chats
        .values()
        .map(|s| {
            let last_ts = s.messages.last().map(|m| m.timestamp).unwrap_or(0);
            serde_json::json!({
                "convo_id": s.chat_id,
                "nickname": s.nickname,
                "message_count": s.messages.len(),
                "last_ts": last_ts,
            })
        })
        .collect();

    to_c_string(&serde_json::to_string(&items).unwrap_or_else(|_| "[]".into()))
}

#[no_mangle]
pub extern "C" fn chat_module_get_messages_json(convo_id: *const c_char) -> *mut c_char {
    let convo_id = match unsafe_str(convo_id) {
        Some(s) => s,
        None => return to_c_string("[]"),
    };

    let guard = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return to_c_string("[]"),
    };
    let ms = match guard.as_ref() {
        None => return to_c_string("[]"),
        Some(ms) => ms,
    };

    let msgs = ms
        .state
        .chats
        .get(convo_id)
        .map(|s| s.messages.as_slice())
        .unwrap_or(&[]);

    to_c_string(&serde_json::to_string(msgs).unwrap_or_else(|_| "[]".into()))
}

#[no_mangle]
pub extern "C" fn chat_module_send_message(
    convo_id: *const c_char,
    content: *const c_char,
) -> i32 {
    let convo_id_str = match unsafe_str(convo_id) {
        Some(s) => s,
        None => return ERR_BAD_ARG,
    };
    let content = match unsafe_str(content) {
        Some(s) => s,
        None => return ERR_BAD_ARG,
    };

    let mut guard = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return ERR_INTERNAL,
    };
    let ms = match guard.as_mut() {
        None => return ERR_NOT_INIT,
        Some(ms) => ms,
    };

    if !ms.state.chats.contains_key(convo_id_str) {
        return ERR_NOT_FOUND;
    }

    let cid: ConversationIdOwned = convo_id_str.into();
    match ms.client.send_message(&cid, content.as_bytes()) {
        Ok(()) => {
            let ts = now_ms();
            if let Some(session) = ms.state.chats.get_mut(convo_id_str) {
                session.messages.push(DisplayMessage {
                    from_self: true,
                    content: content.to_string(),
                    timestamp: ts,
                });
            }
            save_state(&ms.state, &ms.state_path);
            OK
        }
        Err(e) => {
            eprintln!("send_message failed: {e:?}");
            ERR_DELIVERY
        }
    }
}

#[no_mangle]
pub extern "C" fn chat_module_set_conversation_nickname(
    convo_id: *const c_char,
    nickname: *const c_char,
) -> i32 {
    let convo_id = match unsafe_str(convo_id) {
        Some(s) => s,
        None => return ERR_BAD_ARG,
    };
    let nickname = match unsafe_str(nickname) {
        Some(s) => s,
        None => return ERR_BAD_ARG,
    };

    let mut guard = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return ERR_INTERNAL,
    };
    let ms = match guard.as_mut() {
        None => return ERR_NOT_INIT,
        Some(ms) => ms,
    };

    match ms.state.chats.get_mut(convo_id) {
        None => ERR_NOT_FOUND,
        Some(session) => {
            session.nickname = if nickname.is_empty() {
                None
            } else {
                Some(nickname.to_string())
            };
            save_state(&ms.state, &ms.state_path);
            ms.event_queue
                .push_back(Event::ConversationUpdated { convo_id: convo_id.to_string() });
            OK
        }
    }
}

#[no_mangle]
pub extern "C" fn chat_module_delete_conversation(convo_id: *const c_char) -> i32 {
    let convo_id = match unsafe_str(convo_id) {
        Some(s) => s,
        None => return ERR_BAD_ARG,
    };

    let mut guard = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return ERR_INTERNAL,
    };
    let ms = match guard.as_mut() {
        None => return ERR_NOT_INIT,
        Some(ms) => ms,
    };

    if ms.state.chats.remove(convo_id).is_none() {
        return ERR_NOT_FOUND;
    }
    save_state(&ms.state, &ms.state_path);
    ms.event_queue
        .push_back(Event::ConversationUpdated { convo_id: convo_id.to_string() });
    OK
}

// ── Event polling ─────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn chat_module_drain_events_json() -> *mut c_char {
    let mut guard = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return to_c_string("[]"),
    };
    match guard.as_mut() {
        None => to_c_string("[]"),
        Some(ms) => to_c_string(&drain_to_json(&mut ms.event_queue)),
    }
}

// ── Status ────────────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn chat_module_status_json() -> *mut c_char {
    let guard = match module_lock().lock() {
        Ok(g) => g,
        Err(_) => return to_c_string(r#"{"identity":null,"convo_count":0,"delivery_state":"error","detail":"poisoned"}"#),
    };
    match guard.as_ref() {
        None => to_c_string(r#"{"identity":null,"convo_count":0,"delivery_state":"stopped","detail":""}"#),
        Some(ms) => {
            let json = serde_json::json!({
                "identity": effective_installation_name(ms),
                "convo_count": ms.state.chats.len(),
                "delivery_state": ms.delivery_state.state,
                "detail": ms.delivery_state.detail,
            });
            to_c_string(&json.to_string())
        }
    }
}

// ── Memory ────────────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn chat_module_free_string(ptr: *const c_char) {
    // The Logos codegen passes `QString::constData()` (const char*); we keep
    // ownership of the underlying heap allocation regardless. Cast away
    // const to recover the original `*mut c_char` we minted in to_c_string.
    if ptr.is_null() {
        return;
    }
    unsafe {
        drop(CString::from_raw(ptr as *mut c_char));
    }
}

// ── Internal helpers ──────────────────────────────────────────────────────────

fn unsafe_str<'a>(ptr: *const c_char) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }.to_str().ok()
}

fn to_c_string(s: &str) -> *mut c_char {
    CString::new(s)
        .unwrap_or_else(|_| CString::new("").unwrap())
        .into_raw()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_str_handles_null() {
        assert_eq!(unsafe_str(std::ptr::null()), None);
    }

    #[test]
    fn to_c_string_round_trips() {
        let p = to_c_string("hello");
        assert!(!p.is_null());
        let recovered = unsafe { CStr::from_ptr(p) }.to_str().unwrap().to_owned();
        assert_eq!(recovered, "hello");
        chat_module_free_string(p);
    }

    #[test]
    fn free_null_is_safe() {
        // Must not panic / segv.
        chat_module_free_string(std::ptr::null());
    }

    #[test]
    fn error_codes_match_header() {
        // Sanity check that the constants in this file match the C header.
        // The header is reproduced via INCLUDE_DIRS at build time; this is
        // a manual cross-reference.
        assert_eq!(OK, 0);
        assert_eq!(ERR_NOT_INIT, -1);
        assert_eq!(ERR_ALREADY, -2);
        assert_eq!(ERR_BAD_ARG, -3);
        assert_eq!(ERR_DELIVERY, -4);
        assert_eq!(ERR_INTERNAL, -5);
        assert_eq!(ERR_NOT_FOUND, -6);
    }
}
