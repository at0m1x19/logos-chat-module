//! Plugin-event queue.
//!
//! Until logos-rust-sdk grows a way to emit native plugin events from a
//! c-ffi module, the QML consumer drains this queue via
//! `chat_module_drain_events_json()`.

use std::collections::VecDeque;

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub(crate) enum Event {
    #[serde(rename = "messageReceived")]
    MessageReceived {
        convo_id: String,
        from_self: bool,
        content: String,
        timestamp_ms: u64,
        is_new_convo: bool,
    },
    #[serde(rename = "conversationCreated")]
    ConversationCreated {
        convo_id: String,
        is_outgoing: bool,
        peer_label: String,
    },
    #[serde(rename = "conversationUpdated")]
    ConversationUpdated { convo_id: String },
    #[serde(rename = "deliveryStateChanged")]
    DeliveryStateChanged { state: String, detail: String },
}

pub(crate) type EventQueue = VecDeque<Event>;

/// Serialise the queued events to JSON and clear the queue.
pub(crate) fn drain_to_json(queue: &mut EventQueue) -> String {
    let json =
        serde_json::to_string(&queue.iter().collect::<Vec<_>>()).unwrap_or_else(|_| "[]".into());
    queue.clear();
    json
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_to_json_clears_queue() {
        let mut q: EventQueue = VecDeque::new();
        q.push_back(Event::ConversationUpdated {
            convo_id: "c1".into(),
        });
        q.push_back(Event::DeliveryStateChanged {
            state: "online".into(),
            detail: String::new(),
        });

        let json = drain_to_json(&mut q);
        assert!(q.is_empty());
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["type"], "conversationUpdated");
        assert_eq!(arr[0]["convo_id"], "c1");
        assert_eq!(arr[1]["type"], "deliveryStateChanged");
        assert_eq!(arr[1]["state"], "online");
    }

    #[test]
    fn drain_empty_returns_empty_array() {
        let mut q: EventQueue = VecDeque::new();
        assert_eq!(drain_to_json(&mut q), "[]");
    }

    #[test]
    fn message_received_serialises_all_fields() {
        let mut q: EventQueue = VecDeque::new();
        q.push_back(Event::MessageReceived {
            convo_id: "abc".into(),
            from_self: false,
            content: "hi".into(),
            timestamp_ms: 1234,
            is_new_convo: true,
        });
        let json = drain_to_json(&mut q);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let evt = &parsed[0];
        assert_eq!(evt["type"], "messageReceived");
        assert_eq!(evt["convo_id"], "abc");
        assert_eq!(evt["from_self"], false);
        assert_eq!(evt["content"], "hi");
        assert_eq!(evt["timestamp_ms"], 1234);
        assert_eq!(evt["is_new_convo"], true);
    }
}
