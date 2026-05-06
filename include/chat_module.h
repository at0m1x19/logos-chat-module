#ifndef CHAT_MODULE_H
#define CHAT_MODULE_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ── Error codes ────────────────────────────────────────────────────────── */
/* 0 = success; negative = error */
#define CHAT_MODULE_OK             0
#define CHAT_MODULE_ERR_NOT_INIT  -1
#define CHAT_MODULE_ERR_ALREADY   -2
#define CHAT_MODULE_ERR_BAD_ARG   -3
#define CHAT_MODULE_ERR_DELIVERY  -4
#define CHAT_MODULE_ERR_INTERNAL  -5
#define CHAT_MODULE_ERR_NOT_FOUND -6  /* convo_id (or other lookup) is unknown */

/* ── Lifecycle ──────────────────────────────────────────────────────────── */

/**
 * Initialise the module (idempotent; subsequent calls return 0 immediately).
 *
 * Opens or creates an encrypted SQLite identity store at
 * `instance_path/identity.db`.  Calls delivery_module.createNode / .start /
 * .subscribe.  Spawns the inbound worker thread.
 *
 * instance_path   – writable directory owned by this module instance
 * delivery_preset – e.g. "logos.dev"
 * tcp_port        – TCP port for the embedded Waku node (e.g. 60000)
 */
int32_t chat_module_init(const char* instance_path, const char* delivery_preset, int32_t tcp_port);

/** Stop the inbound thread and tell delivery_module to stop.  Idempotent. */
int32_t chat_module_shutdown(void);

/* ── Identity ───────────────────────────────────────────────────────────── */

/**
 * Return the installation name (identity label).
 * Caller must free the returned string with chat_module_free_string().
 * Returns NULL if the module is not initialised.
 */
char* chat_module_get_installation_name(void);

/**
 * Set a local override for the displayed installation name.
 *
 * libchat itself does not currently expose a rename API; this override is
 * persisted in `history.json` and returned by
 * chat_module_get_installation_name() instead of the libchat-internal
 * value.  Pass an empty string to clear the override and fall back to
 * libchat's intrinsic name.
 *
 * Returns 0 on success, CHAT_MODULE_ERR_NOT_INIT if not initialised,
 * CHAT_MODULE_ERR_BAD_ARG on a NULL pointer.
 */
int32_t chat_module_set_installation_name(const char* name);

/**
 * Produce this installation's intro bundle as a UTF-8 string of the form
 *   "logos_chatintro_1_<URL_SAFE_NO_PAD-base64-of-protobuf>"
 * (libchat's native exchange format; identical to what `chat-cli` shares).
 * The `_b64` suffix in the name reflects that the payload is already a
 * base64 string with a prefix — there is no second encoding layer.
 *
 * Caller must free with chat_module_free_string().
 * Returns NULL on failure.
 */
char* chat_module_create_intro_bundle_b64(void);

/* ── Conversations ──────────────────────────────────────────────────────── */

/**
 * Initiate a private conversation with a peer using their intro bundle, then
 * deliver all outbound protocol envelopes.
 *
 * peer_intro_b64  – the peer's bundle in libchat's native string form
 *                   ("logos_chatintro_1_..."); the same value
 *                   `chat_module_create_intro_bundle_b64` returns.
 * initial_content – UTF-8 text for the opening message (may be empty "").
 *
 * Returns the new conversation ID (heap-allocated string) or NULL on failure.
 * Caller must free with chat_module_free_string().
 */
char* chat_module_create_conversation(const char* peer_intro_b64, const char* initial_content);

/**
 * Return a JSON array of conversation objects:
 *   [{"convo_id":"...","nickname":"...","message_count":N,"last_ts":N}, ...]
 * Caller must free with chat_module_free_string().
 * Returns "[]" if no conversations, NULL on error.
 */
char* chat_module_list_conversations_json(void);

/**
 * Return a JSON array of messages for the given conversation:
 *   [{"from_self":bool,"content":"...","timestamp":N}, ...]
 * Caller must free with chat_module_free_string().
 * Returns "[]" for unknown convo_id, NULL on error.
 */
char* chat_module_get_messages_json(const char* convo_id);

/**
 * Encrypt `content` and dispatch to the peer.  Also records the message in
 * the local history.
 * Returns 0 on success, negative error code on failure.
 */
int32_t chat_module_send_message(const char* convo_id, const char* content);

/**
 * Set (or clear) a human-readable nickname for a conversation.
 * Persisted in history.json.  An empty `nickname` clears the override.
 *
 * Returns 0 on success, CHAT_MODULE_ERR_NOT_INIT, CHAT_MODULE_ERR_BAD_ARG, or
 * CHAT_MODULE_ERR_NOT_FOUND if `convo_id` is unknown.
 */
int32_t chat_module_set_conversation_nickname(const char* convo_id, const char* nickname);

/**
 * Remove a conversation from the local history (crypto state untouched).
 * Returns 0 on success, CHAT_MODULE_ERR_NOT_INIT, CHAT_MODULE_ERR_BAD_ARG, or
 * CHAT_MODULE_ERR_NOT_FOUND if `convo_id` is unknown.
 */
int32_t chat_module_delete_conversation(const char* convo_id);

/* ── Event polling ──────────────────────────────────────────────────────── */

/**
 * Return all pending module events as a JSON array and clear the queue.
 * Each element is an object with at least a "type" field:
 *
 *   {"type":"messageReceived","convo_id":"...","from_self":false,
 *    "content":"...","timestamp_ms":N,"is_new_convo":bool}
 *
 *   {"type":"conversationCreated","convo_id":"...","is_outgoing":bool,
 *    "peer_label":"..."}
 *
 *   {"type":"conversationUpdated","convo_id":"..."}
 *
 *   {"type":"deliveryStateChanged","state":"starting|online|error|stopped",
 *    "detail":"..."}
 *
 * Returns "[]" when the queue is empty.  Caller must free with
 * chat_module_free_string().
 */
char* chat_module_drain_events_json(void);

/* ── Status / debug ─────────────────────────────────────────────────────── */

/**
 * Return a JSON object with runtime status:
 *   {"identity":"...","convo_count":N,
 *    "delivery_state":"starting|online|error|stopped",
 *    "detail":"..."}
 * Caller must free with chat_module_free_string().
 */
char* chat_module_status_json(void);

/* ── Memory ─────────────────────────────────────────────────────────────── */

/**
 * Free a heap-allocated string returned by any function above.
 *
 * The parameter is declared `const char*` so the Logos c-ffi codegen can
 * pass `QString::constData()` without a const-cast warning. The function
 * still takes ownership of the underlying heap allocation; do not call it
 * with a non-heap pointer.
 */
void chat_module_free_string(const char* ptr);

#ifdef __cplusplus
}
#endif

#endif /* CHAT_MODULE_H */
