// C API of the Feather Scan Rust core (crates/feather-core/src/ffi.rs).
#pragma once
#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/// Receives one JSON event. Called on a background thread.
typedef void (*feather_event_cb)(const char *json, void *ctx);

/// Call first in main: runs as a text recognition helper (and exits) if started as one.
void feather_init(void);
void *feather_start(const char *config_json, feather_event_cb callback, void *ctx);
bool feather_set_config(void *handle, const char *config_json);
void feather_scan_now(void *handle);
/// Pairs with the scanner without ScanSnap Home; results arrive as `identity`/`paired`/`error` events.
void feather_pair(void *handle);
/// Runs text recognition and naming again for a PDF (absolute path) or an `attention`
/// item (its id); ends with a `saved` or `save_failed` event.
void feather_reprocess(void *handle, const char *target);
/// Takes an item off the `attention` list.
void feather_dismiss(void *handle, const char *id);
void feather_stop(void *handle);
char *feather_discover(const char *ip, uint32_t timeout_ms);
/// Models an AI service offers; `llm_json` is the config's `llm` part. Blocks for up to 20 s.
/// Returns `{"models": [...]}` or `{"error": "..."}`.
char *feather_models(const char *llm_json);
char *feather_default_config(void);
void feather_free_string(char *s);

#ifdef __cplusplus
}
#endif
