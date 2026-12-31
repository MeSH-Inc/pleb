#[path = "common/state_dir.rs"]
mod state_dir;

use state_dir::TempStateDir;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn generate_script_headers(out_dir: &Path) {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for name in ["reveal_script", "shadow_dom"] {
        let status = Command::new("python3")
            .arg(manifest_dir.join("scripts/generate-reveal-header.py"))
            .arg(manifest_dir.join(format!("cef/{name}.js")))
            .arg(out_dir.join(format!("{name}.h")))
            .status()
            .expect("python3 must run");
        assert!(status.success(), "no header for {name}.js");
    }
}

fn find_working_node() -> Option<PathBuf> {
    if Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return Some(PathBuf::from("node"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let nvm_dir = PathBuf::from(&home).join(".nvm/versions/node");
        if let Ok(entries) = fs::read_dir(nvm_dir) {
            let mut candidates: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path().join("bin/node"))
                .filter(|p| p.is_file())
                .collect();
            candidates.sort();
            candidates.reverse();
            for cand in candidates {
                if Command::new(&cand)
                    .arg("--version")
                    .output()
                    .is_ok_and(|o| o.status.success())
                {
                    return Some(cand);
                }
            }
        }
        let bun = PathBuf::from(&home).join(".bun/bin/bun");
        if bun.is_file()
            && Command::new(&bun)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        {
            return Some(bun);
        }
    }
    if Command::new("bun")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return Some(PathBuf::from("bun"));
    }
    None
}

fn write_cef_stub_headers(dir: &Path) {
    let inc_dir = dir.join("include/capi");
    fs::create_dir_all(&inc_dir).unwrap();
    let stub_defs = r#"
#ifndef PLEB_CEF_STUB_DEFS_H
#define PLEB_CEF_STUB_DEFS_H
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define CEF_CALLBACK

typedef struct {
    unsigned short* str;
    size_t length;
    void (*dtor)(unsigned short*);
} cef_string_t;
typedef cef_string_t* cef_string_userfree_t;
typedef struct {
    char* str;
    size_t length;
    void (*dtor)(char*);
} cef_string_utf8_t;

typedef struct _cef_base_ref_counted_t {
    size_t size;
    void (CEF_CALLBACK* add_ref)(struct _cef_base_ref_counted_t* self);
    int (CEF_CALLBACK* release)(struct _cef_base_ref_counted_t* self);
    int (CEF_CALLBACK* has_one_ref)(struct _cef_base_ref_counted_t* self);
    int (CEF_CALLBACK* has_at_least_one_ref)(struct _cef_base_ref_counted_t* self);
} cef_base_ref_counted_t;

typedef int cef_log_severity_t;
typedef int cef_transition_type_t;
typedef int cef_errorcode_t;
typedef int cef_paint_element_type_t;
typedef enum { RT_MAIN_FRAME = 0, RT_SCRIPT = 2, RT_SUB_RESOURCE = 6, RT_XHR = 13 } cef_resource_type_t;
typedef enum { RV_CANCEL = 0, RV_CONTINUE = 1, RV_CONTINUE_ASYNC = 2 } cef_return_value_t;
typedef enum { UR_SUCCESS = 1 } cef_urlrequest_status_t;
typedef int cef_termination_status_t;
typedef enum { PID_RENDERER = 1 } cef_process_id_t;

typedef struct { int x, y, width, height; } cef_rect_t;
typedef struct { int dummy; } cef_screen_info_t;

static inline int cef_string_utf8_to_utf16(const char* src, size_t len, cef_string_t* out) {
    if (!out) return 0;
    unsigned short* buf = (unsigned short*)malloc((len + 1) * sizeof(unsigned short));
    if (!buf) return 0;
    for (size_t i = 0; i < len; i++) buf[i] = (unsigned char)src[i];
    buf[len] = 0;
    out->str = buf;
    out->length = len;
    out->dtor = NULL;
    return 1;
}
static inline int cef_string_utf16_to_utf8(const unsigned short* src, size_t len, cef_string_utf8_t* out) {
    if (!out) return 0;
    char* buf = (char*)malloc(len + 1);
    if (!buf) return 0;
    for (size_t i = 0; i < len; i++) buf[i] = (char)(src[i] & 0x7f);
    buf[len] = '\0';
    out->str = buf;
    out->length = len;
    out->dtor = NULL;
    return 1;
}
static inline void cef_string_clear(cef_string_t* s) {
    if (s && s->str) free(s->str);
    if (s) { s->str = NULL; s->length = 0; }
}
static inline void cef_string_utf8_clear(cef_string_utf8_t* s) {
    if (s && s->str) free(s->str);
    if (s) { s->str = NULL; s->length = 0; }
}
static inline int cef_string_from_utf8(const char* src, size_t len, cef_string_t* out) {
    cef_string_clear(out);
    return cef_string_utf8_to_utf16(src, len, out);
}
typedef struct { size_t size; cef_string_t spec; } cef_urlparts_t;
static inline int cef_create_url(const cef_urlparts_t* parts, cef_string_t* out) {
    (void)parts;
    (void)out;
    return 0;
}
static inline void cef_string_userfree_free(cef_string_userfree_t s) {
    if (!s) return;
    cef_string_clear(s);
    free(s);
}

typedef struct _cef_callback_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* cont)(struct _cef_callback_t* self);
    void (CEF_CALLBACK* cancel)(struct _cef_callback_t* self);
} cef_callback_t;
typedef struct _cef_request_t {
    cef_base_ref_counted_t base;
    uint64_t (CEF_CALLBACK* get_identifier)(struct _cef_request_t* self);
    cef_resource_type_t (CEF_CALLBACK* get_resource_type)(struct _cef_request_t* self);
    cef_string_userfree_t (CEF_CALLBACK* get_url)(struct _cef_request_t* self);
    cef_string_userfree_t (CEF_CALLBACK* get_method)(struct _cef_request_t* self);
} cef_request_t;
typedef struct _cef_string_multimap_t* cef_string_multimap_t;
static inline cef_string_multimap_t cef_string_multimap_alloc(void) { return NULL; }
static inline size_t cef_string_multimap_size(cef_string_multimap_t map) { (void)map; return 0; }
static inline int cef_string_multimap_key(cef_string_multimap_t map, size_t idx, cef_string_t* out) { (void)map; (void)idx; (void)out; return 0; }
static inline int cef_string_multimap_value(cef_string_multimap_t map, size_t idx, cef_string_t* out) { (void)map; (void)idx; (void)out; return 0; }
static inline void cef_string_multimap_free(cef_string_multimap_t map) { (void)map; }

typedef struct _cef_response_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* get_status)(struct _cef_response_t* self);
    cef_string_userfree_t (CEF_CALLBACK* get_mime_type)(struct _cef_response_t* self);
    cef_string_userfree_t (CEF_CALLBACK* get_url)(struct _cef_response_t* self);
    cef_string_userfree_t (CEF_CALLBACK* get_header_by_name)(struct _cef_response_t* self, const cef_string_t* name);
    void (CEF_CALLBACK* get_header_map)(struct _cef_response_t* self, cef_string_multimap_t headerMap);
} cef_response_t;
typedef struct _cef_frame_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* is_main)(struct _cef_frame_t* self);
    void (CEF_CALLBACK* execute_java_script)(struct _cef_frame_t* self, const cef_string_t* code, const cef_string_t* url, int line);
    cef_string_userfree_t (CEF_CALLBACK* get_url)(struct _cef_frame_t* self);
    void (CEF_CALLBACK* load_url)(struct _cef_frame_t* self, const cef_string_t* url);
    void (CEF_CALLBACK* send_process_message)(struct _cef_frame_t* self, cef_process_id_t target, void* msg);
} cef_frame_t;
typedef struct _cef_browser_host_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* close_browser)(struct _cef_browser_host_t* self, int force);
} cef_browser_host_t;
typedef struct _cef_browser_t {
    cef_base_ref_counted_t base;
    cef_frame_t* (CEF_CALLBACK* get_main_frame)(struct _cef_browser_t* self);
    void (CEF_CALLBACK* stop_load)(struct _cef_browser_t* self);
    int (CEF_CALLBACK* is_loading)(struct _cef_browser_t* self);
    cef_browser_host_t* (CEF_CALLBACK* get_host)(struct _cef_browser_t* self);
} cef_browser_t;
typedef struct _cef_value_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* set_bool)(struct _cef_value_t* self, int v);
    int (CEF_CALLBACK* set_int)(struct _cef_value_t* self, int v);
} cef_value_t;
typedef struct _cef_preference_manager_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* can_set_preference)(struct _cef_preference_manager_t* self, const cef_string_t* name);
    int (CEF_CALLBACK* set_preference)(struct _cef_preference_manager_t* self, const cef_string_t* name, cef_value_t* value, cef_string_t* err);
} cef_preference_manager_t;
typedef struct _cef_request_context_t { cef_preference_manager_t base; } cef_request_context_t;
typedef struct _cef_list_value_t {
    cef_base_ref_counted_t base;
    size_t (CEF_CALLBACK* get_size)(struct _cef_list_value_t* self);
    cef_string_userfree_t (CEF_CALLBACK* get_string)(struct _cef_list_value_t* self, size_t idx);
    int (CEF_CALLBACK* get_int)(struct _cef_list_value_t* self, size_t idx);
    int (CEF_CALLBACK* set_string)(struct _cef_list_value_t* self, size_t idx, const cef_string_t* val);
} cef_list_value_t;
typedef struct _cef_process_message_t {
    cef_base_ref_counted_t base;
    cef_string_userfree_t (CEF_CALLBACK* get_name)(struct _cef_process_message_t* self);
    cef_list_value_t* (CEF_CALLBACK* get_argument_list)(struct _cef_process_message_t* self);
} cef_process_message_t;
typedef struct _cef_command_line_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* is_valid)(struct _cef_command_line_t* self);
    int (CEF_CALLBACK* has_switch)(struct _cef_command_line_t* self, const cef_string_t* name);
    void (CEF_CALLBACK* append_switch)(struct _cef_command_line_t* self, const cef_string_t* name);
    void (CEF_CALLBACK* append_switch_with_value)(struct _cef_command_line_t* self, const cef_string_t* name, const cef_string_t* val);
    cef_string_userfree_t (CEF_CALLBACK* get_switch_value)(struct _cef_command_line_t* self, const cef_string_t* name);
    void (CEF_CALLBACK* remove_switch)(struct _cef_command_line_t* self, const cef_string_t* name);
} cef_command_line_t;
typedef struct _cef_display_handler_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* on_console_message)(struct _cef_display_handler_t*, cef_browser_t*, cef_log_severity_t, const cef_string_t*, const cef_string_t*, int);
} cef_display_handler_t;
typedef struct _cef_load_handler_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* on_loading_state_change)(struct _cef_load_handler_t*, cef_browser_t*, int, int, int);
    void (CEF_CALLBACK* on_load_start)(struct _cef_load_handler_t*, cef_browser_t*, cef_frame_t*, cef_transition_type_t);
    void (CEF_CALLBACK* on_load_end)(struct _cef_load_handler_t*, cef_browser_t*, cef_frame_t*, int);
    void (CEF_CALLBACK* on_load_error)(struct _cef_load_handler_t*, cef_browser_t*, cef_frame_t*, cef_errorcode_t, const cef_string_t*, const cef_string_t*);
} cef_load_handler_t;
typedef struct _cef_render_handler_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* get_view_rect)(struct _cef_render_handler_t*, cef_browser_t*, cef_rect_t*);
    void (CEF_CALLBACK* on_paint)(struct _cef_render_handler_t*, cef_browser_t*, cef_paint_element_type_t, size_t, const cef_rect_t*, const void*, int, int);
    int (CEF_CALLBACK* get_screen_info)(struct _cef_render_handler_t*, cef_browser_t*, cef_screen_info_t*);
} cef_render_handler_t;
typedef struct _cef_life_span_handler_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* on_after_created)(struct _cef_life_span_handler_t*, cef_browser_t*);
    int (CEF_CALLBACK* do_close)(struct _cef_life_span_handler_t*, cef_browser_t*);
    void (CEF_CALLBACK* on_before_close)(struct _cef_life_span_handler_t*, cef_browser_t*);
} cef_life_span_handler_t;
typedef struct _cef_resource_request_handler_t {
    cef_base_ref_counted_t base;
    cef_return_value_t (CEF_CALLBACK* on_before_resource_load)(struct _cef_resource_request_handler_t*, cef_browser_t*, cef_frame_t*, cef_request_t*, cef_callback_t*);
    void (CEF_CALLBACK* on_resource_redirect)(struct _cef_resource_request_handler_t*, cef_browser_t*, cef_frame_t*, cef_request_t*, cef_response_t*, cef_string_t*);
    int (CEF_CALLBACK* on_resource_response)(struct _cef_resource_request_handler_t*, cef_browser_t*, cef_frame_t*, cef_request_t*, cef_response_t*);
    void (CEF_CALLBACK* on_resource_load_complete)(struct _cef_resource_request_handler_t*, cef_browser_t*, cef_frame_t*, cef_request_t*, cef_response_t*, cef_urlrequest_status_t, int64_t);
} cef_resource_request_handler_t;
typedef struct _cef_request_handler_t {
    cef_base_ref_counted_t base;
    int (CEF_CALLBACK* on_before_browse)(struct _cef_request_handler_t*, cef_browser_t*, cef_frame_t*, cef_request_t*, int, int);
    cef_resource_request_handler_t* (CEF_CALLBACK* get_resource_request_handler)(struct _cef_request_handler_t*, cef_browser_t*, cef_frame_t*, cef_request_t*, int, int, const cef_string_t*, int*);
    void (CEF_CALLBACK* on_render_process_terminated)(struct _cef_request_handler_t*, cef_browser_t*, cef_termination_status_t, int, const cef_string_t*);
} cef_request_handler_t;
typedef struct _cef_client_t {
    cef_base_ref_counted_t base;
    cef_life_span_handler_t* (CEF_CALLBACK* get_life_span_handler)(struct _cef_client_t*);
    cef_load_handler_t* (CEF_CALLBACK* get_load_handler)(struct _cef_client_t*);
    cef_render_handler_t* (CEF_CALLBACK* get_render_handler)(struct _cef_client_t*);
    cef_display_handler_t* (CEF_CALLBACK* get_display_handler)(struct _cef_client_t*);
    cef_request_handler_t* (CEF_CALLBACK* get_request_handler)(struct _cef_client_t*);
    int (CEF_CALLBACK* on_process_message_received)(struct _cef_client_t*, cef_browser_t*, cef_frame_t*, cef_process_id_t, cef_process_message_t*);
} cef_client_t;
typedef struct _cef_browser_process_handler_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* on_context_initialized)(struct _cef_browser_process_handler_t*);
    void (CEF_CALLBACK* on_before_child_process_launch)(struct _cef_browser_process_handler_t*, cef_command_line_t*);
} cef_browser_process_handler_t;
typedef struct _cef_app_t {
    cef_base_ref_counted_t base;
    void (CEF_CALLBACK* on_before_command_line_processing)(struct _cef_app_t*, const cef_string_t*, cef_command_line_t*);
    cef_browser_process_handler_t* (CEF_CALLBACK* get_browser_process_handler)(struct _cef_app_t*);
} cef_app_t;

static inline void cef_do_message_loop_work(void) {}
static inline void cef_shutdown(void) {}
static inline cef_value_t* cef_value_create(void) { return NULL; }
static inline cef_preference_manager_t* cef_preference_manager_get_global(void) { return NULL; }
static inline cef_request_context_t* cef_request_context_get_global_context(void) { return NULL; }
static inline cef_process_message_t* cef_process_message_create(const cef_string_t* n) { (void)n; return NULL; }
#endif
"#;
    fs::write(dir.join("include/cef_stub_defs.h"), stub_defs).unwrap();
    for hdr in [
        "cef_app_capi.h",
        "cef_browser_capi.h",
        "cef_browser_process_handler_capi.h",
        "cef_client_capi.h",
        "cef_command_line_capi.h",
        "cef_display_handler_capi.h",
        "cef_frame_capi.h",
        "cef_life_span_handler_capi.h",
        "cef_load_handler_capi.h",
        "cef_parser_capi.h",
        "cef_preference_capi.h",
        "cef_process_message_capi.h",
        "cef_render_handler_capi.h",
        "cef_request_context_capi.h",
        "cef_request_handler_capi.h",
        "cef_resource_request_handler_capi.h",
        "cef_values_capi.h",
    ] {
        fs::write(inc_dir.join(hdr), "#include \"../cef_stub_defs.h\"\n").unwrap();
    }
    fs::write(dir.join("include/cef_api_hash.h"), "\n").unwrap();
}

#[test]
fn c2b_timeout_clamp_tightens_passive_without_shrinking_selector_or_reveal() {
    let c_harness = r#"
#include <assert.h>
#include "protocol.h"

int main(void) {
    int total = 0, post = 0, js = 0;

    // Passive renders drop from 12s/8s to 8s/4.5s while keeping 45s total TTFB headroom.
    pleb_clamp_timeouts(60000, 0, 0, &total, &post, &js);
    assert(total == 45000);
    assert(post == 8000);
    assert(js == 4500);

    // Reveal/scroll without selector keeps full 30s/8s budget.
    pleb_clamp_timeouts(60000, 0, 1, &total, &post, &js);
    assert(total == 58500);
    assert(post == 30000);
    assert(js == 8000);

    // Explicit wait_for_selector keeps full 30s/20s budget.
    pleb_clamp_timeouts(60000, 1, 0, &total, &post, &js);
    assert(total == 58500);
    assert(post == 30000);
    assert(js == 20000);

    // Caller deadline shorter than caps still wins with 1.5s headroom.
    pleb_clamp_timeouts(5000, 1, 0, &total, &post, &js);
    assert(total == 3500);
    assert(post == 3500);
    assert(js == 3500);

    return 0;
}
"#;
    let dir = TempStateDir::new();
    generate_script_headers(dir.path());
    let src = dir.path().join("clamp_test.c");
    let bin = dir.path().join("clamp_test");
    fs::write(&src, c_harness).unwrap();
    let cef_inc = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cef");
    let status = Command::new("cc")
        .args(["-std=c99", "-Wall", "-Wextra", "-Werror", "-pthread", "-I"])
        .arg(dir.path())
        .arg("-I")
        .arg(&cef_inc)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("compile clamp_test");
    assert!(status.success());
    assert!(Command::new(&bin).status().unwrap().success());
}

#[test]
fn c2b_subresource_aging_and_same_site_classification() {
    let c_harness = r#"
#if defined(__linux__) && !defined(_GNU_SOURCE)
#define _GNU_SOURCE
#endif
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <netdb.h>
static int test_numeric_addrinfo(
    const char* node, const char* service, const struct addrinfo* hints, struct addrinfo** out) {
    struct addrinfo numeric = *hints;
    numeric.ai_flags |= AI_NUMERICHOST;
    return getaddrinfo(node, service, &numeric, out);
}
#define getaddrinfo test_numeric_addrinfo
#include "renderer_core.h"
#undef getaddrinfo

int main(void) {
    // 1. Same-site classification (subdomain APIs vs cross-site analytics vs ccTLD SLDs vs IPs).
    assert(pleb_is_same_site_host("www.t-mobile.com", "api.t-mobile.com") == 1);
    assert(pleb_is_same_site_host("sub.EXAMPLE.COM.", "example.com") == 1);
    assert(pleb_is_same_site_host("www.bbc.co.uk", "cdn.bbc.co.uk") == 1);
    assert(pleb_is_same_site_host("a.co.uk", "b.co.uk") == 0);
    assert(pleb_is_same_site_host("www.t-mobile.com", "analytics.google.com") == 0);
    assert(pleb_is_same_site_host("127.0.0.1", "127.0.0.1") == 1);
    assert(pleb_is_same_site_host("127.0.0.1", "127.0.0.2") == 0);
    assert(pleb_is_same_site_host("localhost", "localhost") == 1);

    // 2. Effective inflight aging preserves exact inflight_subresources accounting.
    pleb_render_session_reset(&g_session);
    char err[256] = {0};
    assert(pleb_set_active_request_origin("https://www.example.com/", err, sizeof(err)) == 1);
    assert(pleb_arm_active_navigation("https://www.example.com/") == 1);
    unsigned long gen = g_session.browser.req_generation;

    // Redirected active main URL overrides initial req_host for third-party check.
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    pleb_record_active_main_url_locked(&g_session.nav, "https://www.other.example/plans");
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    assert(pleb_is_third_party_for_active_render("https://api.other.example/v1/plans") == 0);
    assert(pleb_is_third_party_for_active_render("https://beacon.tracker.example/collect") == 1);

    const int64_t t0 = 10000;
    assert(pleb_track_subresource_start_ex(1, gen, RT_XHR, 0, t0) == 1);           // same-site XHR
    assert(pleb_track_subresource_start_ex(2, gen, RT_XHR, 1, t0) == 1);           // third-party XHR
    assert(pleb_track_subresource_start_ex(3, gen, RT_SCRIPT, 1, t0) == 1);        // CDN script
    assert(pleb_track_subresource_start_ex(4, gen, RT_SUB_RESOURCE, 0, t0) == 1);  // generic subres
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 4);

    // At +900ms: all 4 still block settle.
    assert(pleb_count_effective_inflight(&g_session, t0 + 900, 900, 1) == 4);
    // At +1200ms: generic subresource aged out (>=1000ms), 1.2s XHRs & script still protected.
    assert(pleb_count_effective_inflight(&g_session, t0 + 1200, 1200, 1) == 3);
    // At +1500ms: third-party XHR aged out (>=1500ms); same-site XHR & script still active.
    assert(pleb_count_effective_inflight(&g_session, t0 + 1500, 1500, 1) == 2);
    // At +2500ms: script aged out (>=2500ms); same-site XHR still active.
    assert(pleb_count_effective_inflight(&g_session, t0 + 2500, 2500, 1) == 1);
    // At +3000ms: same-site XHR aged out (>=3000ms) -> 0 effective inflight!
    assert(pleb_count_effective_inflight(&g_session, t0 + 3000, 3000, 1) == 0);
    // Exact inflight accounting stayed intact throughout.
    assert(atomic_load_explicit(&g_session.nav.inflight_subresources, memory_order_acquire) == 4);

    // Brand-new third-party XHR after post-load window (2500ms) is ignored for passive settle.
    assert(pleb_track_subresource_start_ex(5, gen, RT_XHR, 1, t0 + 3000) == 1);
    assert(pleb_count_effective_inflight(&g_session, t0 + 3050, 3050, 1) == 0);

    // Brand-new same-site XHR after passive window (3500ms): ignored passively, respected in reveal mode.
    assert(pleb_track_subresource_start_ex(6, gen, RT_XHR, 0, t0 + 3600) == 1);
    assert(pleb_count_effective_inflight(&g_session, t0 + 3650, 3650, 1) == 0);
    assert(pleb_count_effective_inflight(&g_session, t0 + 3650, 3650, 0) == 2);

    pleb_render_session_reset(&g_session);
    return 0;
}
"#;
    let dir = TempStateDir::new();
    generate_script_headers(dir.path());
    write_cef_stub_headers(dir.path());
    let src = dir.path().join("aging_test.c");
    let bin = dir.path().join("aging_test");
    fs::write(&src, c_harness).unwrap();
    let cef_inc = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cef");
    let status = Command::new("cc")
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Wno-unused-function",
            "-Werror",
            "-pthread",
            "-I",
        ])
        .arg(dir.path())
        .arg("-I")
        .arg(&cef_inc)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("compile aging_test");
    assert!(status.success());
    assert!(Command::new(&bin).status().unwrap().success());
}

#[test]
fn c2b_poller_js_caps_noisy_churn_and_preserves_delayed_hydration() {
    let Some(node_bin) = find_working_node() else {
        eprintln!("skipping JS poller test: no working node binary found");
        return;
    };

    let c_emitter = r#"
#include <stdio.h>
#include <stdlib.h>
#include "protocol.h"

int main(void) {
    char* js = pleb_build_poller_js_ext(
        NULL, "MARK:", "SERR:", "META:", "PRE:", "BIG:", "none", 0, 4500, 4500);
    if (!js) return 1;
    fputs(js, stdout);
    free(js);
    return 0;
}
"#;
    let dir = TempStateDir::new();
    generate_script_headers(dir.path());
    let src = dir.path().join("emit_poller.c");
    let bin = dir.path().join("emit_poller");
    fs::write(&src, c_emitter).unwrap();
    let cef_inc = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cef");
    let compile = Command::new("cc")
        .args([
            "-std=c99",
            "-Wall",
            "-Wextra",
            "-Wno-unused-function",
            "-Werror",
            "-I",
        ])
        .arg(dir.path())
        .arg("-I")
        .arg(&cef_inc)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("compile emit_poller");
    assert!(compile.success());
    let emitted = Command::new(&bin).output().expect("run emit_poller");
    assert!(emitted.status.success());
    let poller_js = String::from_utf8(emitted.stdout).unwrap();

    let node_harness = format!(
        r#"
const vm = require('vm');
const pollerCode = {poller_json};

function runScenario(setupFn) {{
    return new Promise((resolve, reject) => {{
        const logs = [];
        const timers = [];
        const started = Date.now();
        let obsCb = null;
        const trackedSetInterval = (fn, ms) => {{
            const id = setInterval(fn, ms);
            timers.push(id);
            return id;
        }};
        const sandbox = {{
            window: {{ __plebInflight: 0 }},
            document: {{
                body: {{ innerText: '' }},
                documentElement: {{ outerHTML: '<html></html>' }},
                scripts: [{{}}],
                querySelector: () => null,
            }},
            MutationObserver: class {{
                constructor(cb) {{ this.cb = cb; obsCb = cb; }}
                observe() {{}}
                disconnect() {{ obsCb = null; }}
            }},
            requestAnimationFrame: (fn) => setTimeout(fn, 10),
            setInterval: trackedSetInterval,
            clearInterval,
            setTimeout,
            clearTimeout,
            Date,
            console: {{
                log: (msg) => logs.push({{ msg: String(msg), elapsed: Date.now() - started }}),
            }},
        }};
        const cleanupExtra = setupFn(sandbox, () => obsCb, trackedSetInterval) || (() => {{}});
        vm.runInNewContext(pollerCode, sandbox);
        const wait = setInterval(() => {{
            if (logs.length > 0) {{
                clearInterval(wait);
                cleanupExtra();
                timers.forEach((id) => clearInterval(id));
                resolve({{ logs, elapsed: logs[0].elapsed }});
            }} else if (Date.now() - started > 5200) {{
                clearInterval(wait);
                cleanupExtra();
                timers.forEach((id) => clearInterval(id));
                reject(new Error('poller timed out'));
            }}
        }}, 20);
    }});
}}

(async () => {{
    const bodyText = 'Pricing plans overview with Starter, Growth, and Enterprise tiers clearly displayed.';

    // (a) Continuous visible carousel churn on populated page settles via debounce cap (~1.6s, << 4.5s).
    const carousel = await runScenario((sb, getCb, si) => {{
        sb.document.body.innerText = bodyText;
        sb.document.documentElement.outerHTML = '<html><body><main>' + bodyText + '</main></body></html>';
        const id = si(() => {{
            const cb = getCb();
            if (cb) cb([{{ target: {{ nodeType: 1, tagName: 'DIV' }} }}]);
        }}, 50);
        return () => clearInterval(id);
    }});
    if (carousel.elapsed < 1500 || carousel.elapsed > 2300) {{
        throw new Error('carousel debounce cap out of range: ' + carousel.elapsed + 'ms');
    }}

    // (b) Non-visual <head>/<script>/<style> churn only settles fast (< 350ms).
    const headChurn = await runScenario((sb, getCb, si) => {{
        sb.document.body.innerText = bodyText;
        sb.document.documentElement.outerHTML = '<html><body><main>' + bodyText + '</main></body></html>';
        const id = si(() => {{
            const cb = getCb();
            if (cb) cb([{{ target: {{ nodeType: 1, tagName: 'META' }} }}]);
        }}, 50);
        return () => clearInterval(id);
    }});
    if (headChurn.elapsed >= 350) {{
        throw new Error('non-visual head churn delayed settle: ' + headChurn.elapsed + 'ms');
    }}

    // (c) Delayed 1.2s SPA hydration into #root preserves 100% fact recall.
    const spa = await runScenario((sb) => {{
        const rootEl = {{ innerText: '' }};
        sb.document.querySelector = (s) => s.includes('#root') ? rootEl : null;
        setTimeout(() => {{
            rootEl.innerText = 'SPA_FACT_1200MS: Growth tier is $99/month with 25 seats and SLA support.';
            sb.document.body.innerText = rootEl.innerText;
            sb.document.documentElement.outerHTML = '<html><body><div id="root">' + rootEl.innerText + '</div></body></html>';
        }}, 1200);
    }});
    if (spa.elapsed < 1300 || !spa.logs[0].msg.includes('SPA_FACT_1200MS')) {{
        throw new Error('delayed SPA missed fact or settled early: ' + JSON.stringify(spa));
    }}

    // (d) SSR header/footer + empty <main> + delayed 1.2s async render preserves 100% fact recall.
    const emptyMain = await runScenario((sb) => {{
        const mainEl = {{ innerText: '', hidden: false }};
        sb.document.body.innerText = 'Header navigation links and footer copyright text over fifty characters total.';
        sb.document.querySelector = (s) => s === 'main,[role="main"]' ? mainEl : null;
        setTimeout(() => {{
            mainEl.innerText = 'MAIN_FACT_1200MS: Team tier is $79/month with 50 seats and audit logs.';
            sb.document.documentElement.outerHTML = '<html><body><main>' + mainEl.innerText + '</main></body></html>';
        }}, 1200);
    }});
    if (emptyMain.elapsed < 1300 || !emptyMain.logs[0].msg.includes('MAIN_FACT_1200MS')) {{
        throw new Error('delayed empty <main> missed fact or settled early: ' + JSON.stringify(emptyMain));
    }}

    // (e) <main aria-busy="true"> transition at 1.2s preserves 100% fact recall.
    const busyMain = await runScenario((sb) => {{
        let busy = true;
        sb.document.body.innerText = 'Loading regional pricing table for your selected plan configuration now.';
        sb.document.querySelector = (s) => s.includes('aria-busy') && busy ? {{}} : null;
        setTimeout(() => {{
            busy = false;
            sb.document.body.innerText = 'BUSY_FACT_1200MS: Enterprise tier is $199/month with dedicated SLA.';
            sb.document.documentElement.outerHTML = '<html><body><main>' + sb.document.body.innerText + '</main></body></html>';
        }}, 1200);
    }});
    if (busyMain.elapsed < 1300 || !busyMain.logs[0].msg.includes('BUSY_FACT_1200MS')) {{
        throw new Error('delayed aria-busy <main> missed fact or settled early: ' + JSON.stringify(busyMain));
    }}

    // (f) Combined noisy carousel + 1.2s API hydration waits for fetch and caps churn (~2.2s, << 4.5s).
    const combo = await runScenario((sb, getCb, si) => {{
        sb.document.body.innerText = 'Loading regional pricing plans for your account, please wait a moment.';
        sb.window.__plebInflight = 1;
        const id = si(() => {{
            const cb = getCb();
            if (cb) cb([{{ target: {{ nodeType: 1, tagName: 'DIV' }} }}]);
        }}, 50);
        setTimeout(() => {{
            sb.window.__plebInflight = 0;
            sb.document.body.innerText = sb.document.body.innerText + ' COMBO_FACT_1200MS: Pro plan $49/month with SSO.';
            sb.document.documentElement.outerHTML = '<html><body><main>' + sb.document.body.innerText + '</main></body></html>';
        }}, 1200);
        return () => clearInterval(id);
    }});
    if (combo.elapsed < 2100 || combo.elapsed > 2900 || !combo.logs[0].msg.includes('COMBO_FACT_1200MS')) {{
        throw new Error('carousel+hydration combo wrong: ' + JSON.stringify({{ elapsed: combo.elapsed, msg: combo.logs[0].msg }}));
    }}

    // (g) Stalled requestAnimationFrame (simulating 1 Hz OSR) dumps via 50ms fallback.
    const rafStall = await runScenario((sb) => {{
        sb.requestAnimationFrame = () => {{}};
        sb.document.body.innerText = bodyText;
        sb.document.documentElement.outerHTML = '<html><body><main>' + bodyText + '</main></body></html>';
    }});
    if (rafStall.elapsed >= 350) {{
        throw new Error('rAF fallback did not fire promptly: ' + rafStall.elapsed + 'ms');
    }}

    // (h) Active bot challenge dumps immediately without waiting.
    const challenge = await runScenario((sb) => {{
        sb.document.body.innerText = 'Just a moment... Checking your browser';
        sb.document.documentElement.outerHTML = '<html><body>Checking your browser</body></html>';
    }});
    if (challenge.elapsed >= 150) {{
        throw new Error('challenge page did not dump immediately: ' + challenge.elapsed + 'ms');
    }}

    // (i) Open Shadow DOM serialization emits <template shadowrootmode="open">, drops shadow <style>,
    // preserves light-DOM siblings, and waits when shadow DOM hydrates asynchronously.
    const shadow = await runScenario((sb) => {{
        const makeText = (v, parent) => ({{ nodeType: 3, nodeValue: v, parentElement: parent, nextSibling: null }});
        const makeEl = (tag, attrs, children, shadowChildren) => {{
            const el = {{
                nodeType: 1,
                tagName: tag.toUpperCase(),
                attributes: attrs.map(([name, value]) => ({{ name, value }})),
                children: [],
                firstChild: null,
                nextSibling: null,
                shadowRoot: null,
                innerText: '',
                textContent: '',
            }};
            let prev = null;
            for (const c of children) {{
                c.parentElement = el;
                if (!el.firstChild) el.firstChild = c;
                if (prev) prev.nextSibling = c;
                prev = c;
                if (c.nodeType === 1) el.children.push(c);
            }}
            if (shadowChildren) {{
                const sr = {{ children: [], firstChild: null }};
                let sp = null;
                for (const sc of shadowChildren) {{
                    sc.parentElement = el;
                    if (!sr.firstChild) sr.firstChild = sc;
                    if (sp) sp.nextSibling = sc;
                    sp = sc;
                    if (sc.nodeType === 1) sr.children.push(sc);
                }}
                el.shadowRoot = sr;
            }}
            return el;
        }};
        const shadowStyle = makeEl('style', [], [makeText('.hidden{{display:none}}', null)], null);
        const shadowP = makeEl('p', [], [makeText('SHADOW_FEE_45: 1st checked bag $45 USD', null)], null);
        shadowP.innerText = 'SHADOW_FEE_45: 1st checked bag $45 USD';
        const lightSpan = makeEl('span', [['slot', 'title']], [makeText('North America', null)], null);
        const host = makeEl('fee-table', [['data-region', 'na']], [lightSpan], null);
        const body = makeEl('body', [], [host], null);
        body.innerText = 'Header nav chrome text over fifty characters so page looks populated.';
        const docEl = makeEl('html', [], [body], null);
        docEl.outerHTML = '<html><body><fee-table data-region="na"><span slot="title">North America</span></fee-table></body></html>';
        const collectEls = (root, out) => {{
            if (!root) return;
            if (root.nodeType === 1) out.push(root);
            for (let c = root.firstChild; c; c = c.nextSibling) collectEls(c, out);
        }};
        sb.NodeFilter = {{ SHOW_ELEMENT: 1 }};
        sb.document.body = body;
        sb.document.documentElement = docEl;
        sb.document.createTreeWalker = (root) => {{
            const list = [];
            collectEls(root, list);
            let idx = 0;
            return {{
                get currentNode() {{ return list[idx] || null; }},
                nextNode() {{ idx++; return list[idx] || null; }},
            }};
        }};
        // Attach open shadowRoot after 120ms so poller must capture hydrated shadow content.
        setTimeout(() => {{
            const sr = {{ children: [shadowStyle, shadowP], firstChild: shadowStyle }};
            shadowStyle.nextSibling = shadowP;
            host.shadowRoot = sr;
        }}, 120);
    }});
    const shadowMsg = shadow.logs[0] ? shadow.logs[0].msg : '';
    if (!shadowMsg.includes('<template shadowrootmode="open">')
        || !shadowMsg.includes('SHADOW_FEE_45: 1st checked bag $45 USD')
        || !shadowMsg.includes('<span slot="title">North America</span>')
        || shadowMsg.includes('.hidden{{display:none}}')) {{
        throw new Error('open shadow DOM serialization failed: ' + shadowMsg);
    }}

    console.log(JSON.stringify({{
        carousel: carousel.elapsed,
        headChurn: headChurn.elapsed,
        spa: spa.elapsed,
        emptyMain: emptyMain.elapsed,
        busyMain: busyMain.elapsed,
        combo: combo.elapsed,
        rafStall: rafStall.elapsed,
        challenge: challenge.elapsed,
        shadow: shadow.elapsed,
    }}));
}})().catch((e) => {{ console.error(e); process.exit(1); }});
"#,
        poller_json = serde_json::to_string(&poller_js).unwrap(),
    );

    let out = Command::new(&node_bin)
        .args(["-e", &node_harness])
        .output()
        .expect("run node poller harness");
    assert!(
        out.status.success(),
        "node poller harness failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!(
        "c2b poller timings (ms): {}",
        String::from_utf8_lossy(&out.stdout).trim()
    );
}

/// The CEF renderer and the CDP transport both run this script.
#[test]
fn shadow_dom_script_writes_pages_with_their_shadow_roots() {
    let Some(node) = find_working_node() else {
        return;
    };
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("cef/shadow_dom.js");
    let dir = TempStateDir::new();
    let test = dir.path().join("shadow_dom_test.js");
    let source = fs::read_to_string(script).unwrap() + SHADOW_DOM_TEST;
    fs::write(&test, source).unwrap();
    let run = Command::new(node).arg(&test).output().unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

const SHADOW_DOM_TEST: &str = r##"
const assert = require("assert");
function link(parent, children) {
  children.forEach((child, i) => {
    child.parentElement = parent.nodeType === 1 ? parent : null;
    child.nextSibling = children[i + 1] || null;
  });
  parent.firstChild = children[0] || null;
  parent.children = children.filter((child) => child.nodeType === 1);
  return parent;
}
const text = (s) => ({ nodeType: 3, nodeValue: s });
const comment = (s) => ({ nodeType: 8, nodeValue: s });
const el = (tag, attrs, children, shadow) => link({
  nodeType: 1, tagName: tag.toUpperCase(),
  attributes: Object.entries(attrs).map(([name, value]) => ({ name, value })),
  shadowRoot: shadow ? link({ nodeType: 11 }, shadow) : null,
}, children);
globalThis.NodeFilter = { SHOW_ELEMENT: 1 };
globalThis.document = { createTreeWalker(root) {
  const all = [];
  (function walk(node) { all.push(node); node.children.forEach(walk); })(root);
  let at = 0;
  return { currentNode: all[0], nextNode: () => all[++at] || null };
} };
const write = (page, max = 1e6) => __plebSerializeWithShadow(page, max);

const page = el("html", {}, [
  el("style", {}, [text("a > b {}")]),
  el("fee-table", { title: 'a "b" & <c>' }, [text("light & <1>"), el("br", {}, []), comment("no")], [
    el("style", {}, [text("p {}")]),
    el("p", {}, [text("$45")]),
  ]),
]);
assert(__plebHasOpenShadow(page));
assert(!__plebHasOpenShadow(el("html", {}, [el("p", {}, [])])));
assert(!__plebHasOpenShadow(null));
const html = '<html><style>a > b {}</style><fee-table title="a &quot;b&quot; &amp; &lt;c&gt;">'
  + '<template shadowrootmode="open"><p>$45</p></template>light &amp; &lt;1&gt;<br></fee-table></html>';
assert.strictEqual(write(page), html);

// The content of a template is not among its children.
const template = el("template", {}, []);
template.content = link({ nodeType: 11 }, [el("i", {}, [text("x")])]);
assert.strictEqual(write(template), "<template><i>x</i></template>");

// The limit is in bytes.
assert.strictEqual(write(page, html.length), html);
assert.strictEqual(write(page, html.length - 1), null);
const wide = el("p", {}, [text("\u20ac\u{1f600}\u00e9")]);
assert.strictEqual(write(wide, 7 + 3 + 4 + 2), "<p>\u20ac\u{1f600}\u00e9</p>");
assert.strictEqual(write(wide, 7 + 3 + 4 + 1), null);

// What the browser says of a style is only written where the page's own styles do not reach.
const drawn = { display: "block", visibility: "visible", position: "static", clip: "auto", left: "auto", top: "auto",
  clipPath: "none", overflowX: "visible", overflowY: "visible", opacity: "1", transform: "none" };
globalThis.getComputedStyle = (node) => ({ ...drawn, ...node.look });
document.documentElement = { clientWidth: 1920 };
const looks = (node, look, sizes) => Object.assign(node, { look, offsetHeight: 0, getAnimations: () => [], checkVisibility: () => true }, sizes);
const none = { display: "none" };
const styled = (look, sizes, attrs = {}, around = {}) => {
  const p = looks(el("p", attrs, []), look, sizes);
  p.getRootNode = () => ({ host });
  const host = looks(el("x-y", {}, [], [p]), around);
  return write(host).replace(/^.*open">|<\/template>.*$/g, "");
};
assert.strictEqual(styled({}), "<p></p>");
assert.strictEqual(styled(none), '<p style="display:none"></p>');
assert.strictEqual(styled(none, {}, { style: "color:red", id: "a" }), '<p style="color:red;display:none" id="a"></p>');
assert.strictEqual(styled({ visibility: "hidden" }), '<p style="visibility:hidden;"></p>');
// This component is not ready.
assert.strictEqual(styled({ visibility: "hidden" }, {}, {}, { visibility: "hidden" }), "<p></p>");
assert.strictEqual(write(looks(el("x-y", {}, [], []), { visibility: "hidden", opacity: "0" })).slice(0, 5), "<x-y>");
// Without a slot, it is not in the page.
assert.strictEqual(styled({ display: "" }), "<p></p>");
const cut = { overflowX: "hidden", overflowY: "hidden" };
assert.strictEqual(styled(cut, { clientHeight: 0, scrollHeight: 90 }), '<p style="overflow:hidden;height:0;"></p>');
// Such as around an image that did not load.
assert.strictEqual(styled(cut, { clientHeight: 0, scrollHeight: 0 }), "<p></p>");
const closed = { clientHeight: 0, scrollHeight: 90, checkVisibility: () => false };
assert.strictEqual(styled(cut, closed), "<p></p>");
// Without a box, there is nothing to make transparent.
assert.strictEqual(styled({ display: "contents", opacity: "0" }), "<p></p>");
assert.strictEqual(styled({ opacity: "0" }), '<p style="opacity:0;transform:none;"></p>');
assert.strictEqual(styled({ opacity: "0" }, { getAnimations: () => [{}] }), "<p></p>");
assert.strictEqual(write(el("div", {}, [looks(el("p", {}, []), none)])), "<div><p></p></div>");
assert.strictEqual(write(looks(el("x-y", {}, [], []), none)).slice(0, 26), '<x-y style="display:none">');
const slotted = Object.assign(looks(el("p", {}, []), none), { assignedSlot: {} });
assert.strictEqual(write(slotted), '<p style="display:none"></p>');
// What is in a hidden element or an SVG needs no style of its own.
for (const [tag, look] of [["div", none], ["svg", {}]]) {
  const parent = looks(el(tag, {}, [looks(el("title", {}, []), none)]), look);
  assert(write(el("x-y", {}, [], [parent])).includes("<title></title>"));
}

// So many roots, and so many in each other.
const count = (s) => s.split("shadowrootmode").length - 1;
const host = () => el("x-y", {}, [], [text("in")]);
assert.strictEqual(count(write(el("html", {}, Array.from({ length: 600 }, host)))), 512);
let nested = host();
for (let i = 0; i < 20; i++) nested = el("x-y", {}, [], [nested]);
assert.strictEqual(count(write(nested)), 12);
"##;
