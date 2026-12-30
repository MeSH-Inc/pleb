#ifndef PLEB_RENDERER_CORE_H
#define PLEB_RENDERER_CORE_H

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#ifdef __linux__
#include <ctype.h>
#include <dirent.h>
#endif
#include <time.h>
#include <unistd.h>

#define PLEB_WITH_LIFECYCLE 1
#include "cef_util.h"
#include "protocol.h"
#include "ssrf.h"
#include "include/capi/cef_app_capi.h"
#include "include/capi/cef_browser_capi.h"
#include "include/capi/cef_browser_process_handler_capi.h"
#include "include/capi/cef_client_capi.h"
#include "include/capi/cef_command_line_capi.h"
#include "include/capi/cef_display_handler_capi.h"
#include "include/capi/cef_frame_capi.h"
#include "include/capi/cef_life_span_handler_capi.h"
#include "include/capi/cef_load_handler_capi.h"
#include "include/capi/cef_parser_capi.h"
#include "include/capi/cef_preference_capi.h"
#include "include/capi/cef_process_message_capi.h"
#include "include/capi/cef_render_handler_capi.h"
#include "include/capi/cef_request_context_capi.h"
#include "include/capi/cef_request_handler_capi.h"
#include "include/capi/cef_resource_request_handler_capi.h"
#include "include/capi/cef_values_capi.h"
#include "include/cef_api_hash.h"

// ── Process-global configuration & per-session render state ───

static uint64_t g_disk_cache_size_bytes = PLEB_DEFAULT_DISK_CACHE_SIZE_BYTES;
static int g_uses_proxy = 0;
static void pleb_stop_lookups(void);

#define PLEB_MAX_CAPTURED_DATASETS 32
typedef struct {
    char* url;
    char* mime_type;
    size_t byte_count;
    int has_byte_count;
} PlebCapturedDataset;

typedef struct PlebTrackedReq {
    uint64_t request_id;
    unsigned long generation;
    cef_resource_type_t resource_type;
    int is_third_party;
    int64_t started_ms;
    struct PlebTrackedReq* next;
} PlebTrackedReq;

#define PLEB_SCRIPT_INFLIGHT_MAX_AGE_MS 2500
#define PLEB_SAME_SITE_XHR_MAX_AGE_MS 3000
#define PLEB_SAME_SITE_XHR_WAIT_WINDOW_MS 3500
#define PLEB_THIRD_PARTY_XHR_MAX_AGE_MS 1500
#define PLEB_THIRD_PARTY_WAIT_WINDOW_MS 2500
#define PLEB_SUBRESOURCE_MAX_AGE_MS 1000
#define PLEB_SUBRESOURCE_WAIT_WINDOW_MS 2000

#define PLEB_MAX_TRACKED_REQUESTS 4096
#define PLEB_TRACKED_REQ_BUCKETS 256u
#define PLEB_RETIRED_REQ_IDS_CAP 64u
#define PLEB_MAX_ACTIVE_MAIN_URLS 8u

// This state belongs to the live CEF browser. The UI thread owns its
// handle, process status and sandbox verification. Generation and retired
// IDs survive render boundaries and are protected by nav_policy_mutex.
typedef struct PlebBrowserState {
    cef_browser_t* handle;
    int closed;
    int sandbox_report_received;
    int render_process_terminated;
    int render_termination_status;
    int render_termination_error;
    char sandbox_probe_nonce[32];
    PlebSandboxStatus sandbox_status;

    unsigned long req_generation;
    uint64_t retired_main_req_ids[PLEB_RETIRED_REQ_IDS_CAP];
    size_t retired_main_req_idx;
    size_t retired_main_req_count;
} PlebBrowserState;

// Only the current navigation owns captures, active request IDs and URLs.
// A reset releases these in place. CEF callbacks can still hold references
// to this storage, so the atomic fields must never be copied or memset.
typedef struct PlebNavigationState {
    // Cross-thread render synchronization flags (normalized C11 _Atomic).
    _Atomic int load_done;
    _Atomic int source_done;
    _Atomic int html_too_large;
    // HTTP status of the active request's main response; set on the browser IO thread.
    _Atomic int main_response_status;
    _Atomic int inflight_subresources;
    _Atomic int committed_main_frame;

    // Render phase flags and captured output buffers (browser UI/main thread).
    int status_code;
    int load_error;
    int nav_count;
    char* html;
    size_t html_len;
    char* selector_error;
    char* reveal_meta;
    size_t reveal_meta_len;
    char* pre_reveal_html;
    size_t pre_reveal_html_len;
    char* pre_reveal_url;
    int reveal_started;

    // Per-render console IPC markers.
    char marker[32];
    char sel_err_prefix[48];
    char meta_marker[48];
    char pre_reveal_marker[48];
    char too_large_marker[48];

    // Subresource tracking & captured JSON datasets (protected by dataset_mutex).
    PlebCapturedDataset datasets[PLEB_MAX_CAPTURED_DATASETS];
    size_t dataset_count;
    PlebTrackedReq* tracked_request_buckets[PLEB_TRACKED_REQ_BUCKETS];
    size_t tracked_request_count;
    unsigned long active_subresource_gen;

    // Navigation policy & active-render origin/headers (protected by nav_policy_mutex).
    int req_has_active;
    int req_load_armed;
    int req_is_local;
    char req_host[256];
    int blocked_redirect;
    char blocked_redirect_reason[256];
    int allow_blank_reset;
    uint64_t main_frame_req_id;
    char* active_main_urls[PLEB_MAX_ACTIVE_MAIN_URLS];
    size_t active_main_url_count;
    PlebDiagnosticHeaders main_diag_headers;
    PlebCacheCustody cache_custody;
} PlebNavigationState;

// Both mutexes have stable addresses for the entire session. A transition
// requiring both takes nav_policy_mutex before dataset_mutex.
typedef struct PlebRenderSession {
    pthread_mutex_t nav_policy_mutex;
    pthread_mutex_t dataset_mutex;
    PlebBrowserState browser;
    PlebNavigationState nav;
} PlebRenderSession;

static PlebRenderSession g_session = {
    .dataset_mutex = PTHREAD_MUTEX_INITIALIZER,
    .nav_policy_mutex = PTHREAD_MUTEX_INITIALIZER,
};

static size_t pleb_tracked_req_bucket(uint64_t request_id) {
    // SplitMix64 finalizer fold spreads sequential and strided request IDs evenly.
    uint64_t h = request_id;
    h ^= h >> 30;
    h *= 0xbf58476d1ce4e5b9ULL;
    h ^= h >> 27;
    h *= 0x94d049bb133111ebULL;
    h ^= h >> 31;
    return (size_t)(h & (PLEB_TRACKED_REQ_BUCKETS - 1u));
}

#define PLEB_MAX_FINAL_URL_BYTES (16u * 1024u)

static void pleb_clear_datasets_locked(PlebNavigationState* s) {
    for (size_t i = 0; i < s->dataset_count; i++) {
        free(s->datasets[i].url);
        free(s->datasets[i].mime_type);
        s->datasets[i].url = NULL;
        s->datasets[i].mime_type = NULL;
        s->datasets[i].byte_count = 0;
        s->datasets[i].has_byte_count = 0;
    }
    s->dataset_count = 0;
}

static void pleb_clear_tracked_requests_locked(PlebNavigationState* s) {
    for (size_t i = 0; i < PLEB_TRACKED_REQ_BUCKETS; i++) {
        PlebTrackedReq* cur = s->tracked_request_buckets[i];
        while (cur) {
            PlebTrackedReq* next = cur->next;
            free(cur);
            cur = next;
        }
        s->tracked_request_buckets[i] = NULL;
    }
    s->tracked_request_count = 0;
}

static void pleb_clear_datasets(PlebRenderSession* s) {
    pthread_mutex_lock(&s->dataset_mutex);
    pleb_clear_datasets_locked(&s->nav);
    pthread_mutex_unlock(&s->dataset_mutex);
}

typedef struct {
    int is_https;
    const char* host;
    size_t host_len;
    unsigned int port;
    const char* path;
    size_t path_len;
    const char* query;
    size_t query_len;
} PlebNavUrlParts;

static int pleb_parse_nav_url_parts(const char* url, PlebNavUrlParts* out) {
    if (!url || !out) return 0;
    memset(out, 0, sizeof(*out));
    const char* p = NULL;
    if (pleb_starts_with_ascii_ci(url, "https://")) {
        out->is_https = 1;
        out->port = 443u;
        p = url + 8;
    } else if (pleb_starts_with_ascii_ci(url, "http://")) {
        out->is_https = 0;
        out->port = 80u;
        p = url + 7;
    } else {
        return 0;
    }

    const char* auth_end = p;
    while (*auth_end && *auth_end != '/' && *auth_end != '?' && *auth_end != '#') {
        if (*auth_end == '@') return 0; // reject embedded userinfo
        auth_end++;
    }
    if (auth_end == p) return 0;

    if (*p == '[') {
        const char* close = memchr(p, ']', (size_t)(auth_end - p));
        if (!close || close == p + 1) return 0;
        out->host = p;
        out->host_len = (size_t)(close - p + 1);
        const char* rest = close + 1;
        if (rest < auth_end) {
            if (*rest != ':' || rest + 1 >= auth_end) return 0;
            unsigned long port = 0;
            for (const char* d = rest + 1; d < auth_end; d++) {
                if (*d < '0' || *d > '9') return 0;
                port = port * 10ul + (unsigned long)(*d - '0');
                if (port > 65535ul) return 0;
            }
            if (port == 0ul) return 0;
            out->port = (unsigned int)port;
        }
    } else {
        const char* colon = memchr(p, ':', (size_t)(auth_end - p));
        if (colon) {
            if (colon == p || colon + 1 >= auth_end) return 0;
            out->host = p;
            out->host_len = (size_t)(colon - p);
            unsigned long port = 0;
            for (const char* d = colon + 1; d < auth_end; d++) {
                if (*d < '0' || *d > '9') return 0;
                port = port * 10ul + (unsigned long)(*d - '0');
                if (port > 65535ul) return 0;
            }
            if (port == 0ul) return 0;
            out->port = (unsigned int)port;
        } else {
            out->host = p;
            out->host_len = (size_t)(auth_end - p);
        }
    }

    const char* path_start = auth_end;
    const char* path_end = path_start;
    while (*path_end && *path_end != '?' && *path_end != '#') path_end++;
    if (path_end == path_start) {
        out->path = "/";
        out->path_len = 1u;
    } else {
        out->path = path_start;
        out->path_len = (size_t)(path_end - path_start);
    }

    if (*path_end == '?') {
        const char* q_start = path_end + 1;
        const char* q_end = q_start;
        while (*q_end && *q_end != '#') q_end++;
        out->query = q_start;
        out->query_len = (size_t)(q_end - q_start);
    } else {
        out->query = "";
        out->query_len = 0u;
    }
    return 1;
}

static int pleb_nav_authority_matches(
    const PlebNavUrlParts* exp, const PlebNavUrlParts* obs, int allow_hsts) {
    int hsts_upgrade = allow_hsts && !exp->is_https && obs->is_https &&
                       exp->port == 80u && obs->port == 443u;
    if (!hsts_upgrade && (exp->is_https != obs->is_https || exp->port != obs->port)) {
        return 0;
    }
    if (exp->host_len != obs->host_len) return 0;
    for (size_t i = 0; i < exp->host_len; i++) {
        if (pleb_ascii_lower((unsigned char)exp->host[i]) !=
            pleb_ascii_lower((unsigned char)obs->host[i])) {
            return 0;
        }
    }
    return 1;
}

static int pleb_urls_match_nav(const char* expected, const char* observed) {
    PlebNavUrlParts exp, obs;
    if (!pleb_parse_nav_url_parts(expected, &exp) || !pleb_parse_nav_url_parts(observed, &obs) ||
        !pleb_nav_authority_matches(&exp, &obs, 1)) {
        return 0;
    }
    if (exp.path_len != obs.path_len || memcmp(exp.path, obs.path, exp.path_len) != 0) {
        return 0;
    }
    if (exp.query_len != obs.query_len ||
        (exp.query_len > 0 && memcmp(exp.query, obs.query, exp.query_len) != 0)) {
        return 0;
    }
    return 1;
}

static void pleb_retire_main_req_id_locked(PlebBrowserState* s, uint64_t req_id) {
    if (req_id == 0) return;
    for (size_t i = 0; i < s->retired_main_req_count; i++) {
        if (s->retired_main_req_ids[i] == req_id) return;
    }
    s->retired_main_req_ids[s->retired_main_req_idx] = req_id;
    s->retired_main_req_idx = (s->retired_main_req_idx + 1u) % PLEB_RETIRED_REQ_IDS_CAP;
    if (s->retired_main_req_count < PLEB_RETIRED_REQ_IDS_CAP) {
        s->retired_main_req_count++;
    }
}

static int pleb_is_retired_main_req_id_locked(const PlebBrowserState* s, uint64_t req_id) {
    if (req_id == 0) return 0;
    for (size_t i = 0; i < s->retired_main_req_count; i++) {
        if (s->retired_main_req_ids[i] == req_id) return 1;
    }
    return 0;
}

static void pleb_clear_active_main_urls_locked(PlebNavigationState* s) {
    for (size_t i = 0; i < s->active_main_url_count; i++) {
        free(s->active_main_urls[i]);
        s->active_main_urls[i] = NULL;
    }
    s->active_main_url_count = 0;
}

static void pleb_record_active_main_url_locked(PlebNavigationState* s, const char* url) {
    if (!url || !url[0]) return;
    size_t len = strlen(url);
    if (len > PLEB_MAX_FINAL_URL_BYTES) return;
    for (size_t i = 0; i < s->active_main_url_count; i++) {
        if (s->active_main_urls[i] && strcmp(s->active_main_urls[i], url) == 0) {
            return;
        }
    }
    char* copy = (char*)malloc(len + 1);
    if (!copy) return;
    memcpy(copy, url, len + 1);
    if (s->active_main_url_count == PLEB_MAX_ACTIVE_MAIN_URLS) {
        free(s->active_main_urls[0]);
        for (size_t i = 1; i < PLEB_MAX_ACTIVE_MAIN_URLS; i++) {
            s->active_main_urls[i - 1] = s->active_main_urls[i];
        }
        s->active_main_urls[PLEB_MAX_ACTIVE_MAIN_URLS - 1] = copy;
    } else {
        s->active_main_urls[s->active_main_url_count++] = copy;
    }
}

static int pleb_url_matches_active_main_locked(const PlebNavigationState* s, const char* url) {
    if (!url || !url[0]) return 0;
    for (size_t i = 0; i < s->active_main_url_count; i++) {
        if (s->active_main_urls[i] && pleb_urls_match_nav(s->active_main_urls[i], url)) {
            return 1;
        }
    }
    return 0;
}

static int pleb_generation_is_current(unsigned long generation) {
    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->nav_policy_mutex);
    int ok = s->nav.req_has_active && s->nav.req_load_armed && !s->nav.allow_blank_reset &&
             s->browser.req_generation == generation;
    pthread_mutex_unlock(&s->nav_policy_mutex);
    return ok;
}

static char* pleb_copy_frame_url(cef_frame_t* frame) {
    if (!frame || !frame->get_url) return NULL;
    return pleb_cef_string_to_cstr(frame->get_url(frame));
}

typedef enum {
    PLEB_NAV_RESET,
    PLEB_NAV_SET_ORIGIN,
    PLEB_NAV_ARM_LOAD,
} PlebNavigationTransition;

// Called with nav_policy_mutex held. All three boundaries invalidate pending
// DNS replies and resource callbacks, including a retry of the very same URL.
// Selecting an origin precedes the optional blank load. Its completion flags
// are cleared when the real navigation is armed.
static void pleb_advance_navigation_locked(
    PlebRenderSession* s, PlebNavigationTransition transition, const char* url) {
    PlebNavigationState* nav = &s->nav;
    unsigned long generation = ++s->browser.req_generation;
    nav->req_load_armed = transition == PLEB_NAV_ARM_LOAD;
    nav->allow_blank_reset = 0;
    pleb_retire_main_req_id_locked(&s->browser, nav->main_frame_req_id);
    nav->main_frame_req_id = 0;
    pleb_clear_active_main_urls_locked(nav);
    if (url) pleb_record_active_main_url_locked(nav, url);
    memset(&nav->main_diag_headers, 0, sizeof(nav->main_diag_headers));
    if (transition == PLEB_NAV_RESET || transition == PLEB_NAV_ARM_LOAD) {
        pleb_cache_custody_reset(&nav->cache_custody);
    }
    atomic_store_explicit(&nav->main_response_status, 0, memory_order_release);
    if (transition != PLEB_NAV_SET_ORIGIN) {
        atomic_store_explicit(&nav->load_done, 0, memory_order_release);
        atomic_store_explicit(&nav->source_done, 0, memory_order_release);
        if (transition == PLEB_NAV_RESET) {
            atomic_store_explicit(&nav->html_too_large, 0, memory_order_release);
        }
        atomic_store_explicit(&nav->committed_main_frame, 0, memory_order_release);
    }

    pthread_mutex_lock(&s->dataset_mutex);
    pleb_clear_datasets_locked(nav);
    pleb_clear_tracked_requests_locked(nav);
    nav->active_subresource_gen = generation;
    atomic_store_explicit(&nav->inflight_subresources, 0, memory_order_release);
    if (transition == PLEB_NAV_RESET) {
        free(nav->reveal_meta);
        nav->reveal_meta = NULL;
        nav->reveal_meta_len = 0;
    }
    pthread_mutex_unlock(&s->dataset_mutex);
}

// The browser UI thread owns these buffers and console markers. This helper
// has no access to browser handles, generation history or session mutexes.
static void pleb_release_navigation_output(PlebNavigationState* nav) {
    nav->status_code = 0;
    nav->load_error = 0;
    nav->nav_count = 0;
    nav->reveal_started = 0;
    free(nav->html);
    nav->html = NULL;
    nav->html_len = 0;
    free(nav->selector_error);
    nav->selector_error = NULL;
    free(nav->pre_reveal_html);
    nav->pre_reveal_html = NULL;
    nav->pre_reveal_html_len = 0;
    free(nav->pre_reveal_url);
    nav->pre_reveal_url = NULL;

    memset(nav->marker, 0, sizeof(nav->marker));
    memset(nav->sel_err_prefix, 0, sizeof(nav->sel_err_prefix));
    memset(nav->meta_marker, 0, sizeof(nav->meta_marker));
    memset(nav->pre_reveal_marker, 0, sizeof(nav->pre_reveal_marker));
    memset(nav->too_large_marker, 0, sizeof(nav->too_large_marker));
}

static void pleb_render_session_reset(PlebRenderSession* s) {
    if (!s) return;
    pthread_mutex_lock(&s->nav_policy_mutex);
    s->nav.req_has_active = 0;
    s->nav.req_is_local = 0;
    memset(s->nav.req_host, 0, sizeof(s->nav.req_host));
    s->nav.blocked_redirect = 0;
    memset(s->nav.blocked_redirect_reason, 0, sizeof(s->nav.blocked_redirect_reason));
    pleb_advance_navigation_locked(s, PLEB_NAV_RESET, NULL);
    pthread_mutex_unlock(&s->nav_policy_mutex);
    pleb_release_navigation_output(&s->nav);
}

static int pleb_utf16_has_ascii_prefix(
    const cef_string_t* s, const char* prefix, size_t prefix_len) {
    if (!s || !s->str || !prefix || s->length < prefix_len) return 0;
    for (size_t i = 0; i < prefix_len; i++) {
        if ((unsigned int)s->str[i] != (unsigned int)(unsigned char)prefix[i]) {
            return 0;
        }
    }
    return 1;
}

static int pleb_is_tracked_subresource(cef_resource_type_t rt) {
    return rt == RT_XHR || rt == RT_SCRIPT || rt == RT_SUB_RESOURCE;
}

static void pleb_inflight_dec_clamped(PlebNavigationState* s) {
    int cur = atomic_load_explicit(&s->inflight_subresources, memory_order_acquire);
    while (cur > 0) {
        if (atomic_compare_exchange_strong_explicit(
                &s->inflight_subresources,
                &cur,
                cur - 1,
                memory_order_acq_rel,
                memory_order_acquire)) {
            return;
        }
    }
}

static int64_t pleb_monotonic_ms(void);

static int pleb_is_ipv4_literal(const char* s, size_t len) {
    if (!s || len == 0) return 0;
    int has_digit = 0;
    for (size_t i = 0; i < len; i++) {
        unsigned char c = (unsigned char)s[i];
        if (c >= '0' && c <= '9') {
            has_digit = 1;
        } else if (c != '.') {
            return 0;
        }
    }
    return has_digit;
}

static int pleb_is_common_cc_sld(const char* s, size_t len) {
    static const char* const k_slds[] = {
        "co", "com", "org", "net", "gov", "edu", "ac", "sch", "asn", "id",
    };
    for (size_t i = 0; i < sizeof(k_slds) / sizeof(k_slds[0]); i++) {
        const char* k = k_slds[i];
        size_t klen = strlen(k);
        if (len != klen) continue;
        int match = 1;
        for (size_t j = 0; j < len; j++) {
            if (pleb_ascii_lower((unsigned char)s[j]) != (unsigned char)k[j]) {
                match = 0;
                break;
            }
        }
        if (match) return 1;
    }
    return 0;
}

static const char* pleb_site_suffix(const char* host, size_t* out_len) {
    if (!host || !out_len) return NULL;
    size_t len = strlen(host);
    if (len > 0 && host[len - 1] == '.') len--;
    if (len == 0 || host[0] == '[' || memchr(host, ':', len) != NULL ||
        pleb_is_ipv4_literal(host, len)) {
        return NULL;
    }
    size_t dots[3] = {0, 0, 0};
    int dot_count = 0;
    for (size_t i = len; i > 0; i--) {
        if (host[i - 1] == '.') {
            if (dot_count < 3) dots[dot_count] = i - 1;
            dot_count++;
            if (dot_count == 3) break;
        }
    }
    if (dot_count == 0) {
        *out_len = len;
        return host;
    }
    size_t tld_start = dots[0] + 1;
    size_t tld_len = len - tld_start;
    if (dot_count >= 2 && tld_len == 2) {
        size_t sld_start = dots[1] + 1;
        size_t sld_len = dots[0] - sld_start;
        if (pleb_is_common_cc_sld(host + sld_start, sld_len)) {
            size_t start = (dot_count >= 3) ? (dots[2] + 1) : 0;
            *out_len = len - start;
            return host + start;
        }
    }
    size_t start = (dot_count >= 2) ? (dots[1] + 1) : 0;
    *out_len = len - start;
    return host + start;
}

static int pleb_is_same_site_host(const char* a, const char* b) {
    if (!a || !b || !a[0] || !b[0]) return 0;
    if (pleb_streq_ascii_ci(a, b)) return 1;
    size_t a_len = 0, b_len = 0;
    const char* a_suf = pleb_site_suffix(a, &a_len);
    const char* b_suf = pleb_site_suffix(b, &b_len);
    if (!a_suf || !b_suf || a_len == 0 || a_len != b_len) return 0;
    for (size_t i = 0; i < a_len; i++) {
        if (pleb_ascii_lower((unsigned char)a_suf[i]) !=
            pleb_ascii_lower((unsigned char)b_suf[i])) {
            return 0;
        }
    }
    return 1;
}

static int pleb_is_third_party_for_active_render(const char* url) {
    if (!url || !url[0]) return 0;
    char target_host[256];
    int has_userinfo = 0;
    if (!pleb_parse_http_host(url, &has_userinfo, target_host, sizeof(target_host))) {
        return 0;
    }
    char main_host[256];
    main_host[0] = '\0';
    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->nav_policy_mutex);
    if (s->nav.active_main_url_count > 0) {
        const char* latest = s->nav.active_main_urls[s->nav.active_main_url_count - 1];
        int mu = 0;
        if (!latest || !pleb_parse_http_host(latest, &mu, main_host, sizeof(main_host))) {
            snprintf(main_host, sizeof(main_host), "%s", s->nav.req_host);
        }
    } else {
        snprintf(main_host, sizeof(main_host), "%s", s->nav.req_host);
    }
    pthread_mutex_unlock(&s->nav_policy_mutex);
    if (!main_host[0]) return 0;
    return !pleb_is_same_site_host(main_host, target_host);
}

static int pleb_req_blocks_settle(
    const PlebTrackedReq* req,
    int64_t now_ms,
    int64_t post_load_ms,
    int enforce_post_load_window) {
    int64_t age_ms = (now_ms > req->started_ms) ? (now_ms - req->started_ms) : 0;
    if (req->resource_type == RT_SCRIPT) {
        return age_ms < PLEB_SCRIPT_INFLIGHT_MAX_AGE_MS;
    }
    if (req->resource_type == RT_SUB_RESOURCE) {
        if (enforce_post_load_window && post_load_ms >= PLEB_SUBRESOURCE_WAIT_WINDOW_MS) {
            return 0;
        }
        return age_ms < PLEB_SUBRESOURCE_MAX_AGE_MS;
    }
    if (req->is_third_party) {
        if (enforce_post_load_window && post_load_ms >= PLEB_THIRD_PARTY_WAIT_WINDOW_MS) {
            return 0;
        }
        return age_ms < PLEB_THIRD_PARTY_XHR_MAX_AGE_MS;
    }
    if (enforce_post_load_window && post_load_ms >= PLEB_SAME_SITE_XHR_WAIT_WINDOW_MS) {
        return 0;
    }
    return age_ms < PLEB_SAME_SITE_XHR_MAX_AGE_MS;
}

static int pleb_count_effective_inflight(
    PlebRenderSession* s,
    int64_t now_ms,
    int64_t post_load_ms,
    int enforce_post_load_window) {
    if (atomic_load_explicit(&s->nav.inflight_subresources, memory_order_acquire) == 0) {
        return 0;
    }
    int count = 0;
    pthread_mutex_lock(&s->dataset_mutex);
    unsigned long gen = s->nav.active_subresource_gen;
    if (s->nav.tracked_request_count > 0) {
        for (size_t i = 0; i < PLEB_TRACKED_REQ_BUCKETS; i++) {
            for (PlebTrackedReq* cur = s->nav.tracked_request_buckets[i]; cur; cur = cur->next) {
                if (cur->generation == gen &&
                    pleb_req_blocks_settle(cur, now_ms, post_load_ms, enforce_post_load_window)) {
                    count++;
                }
            }
        }
    }
    pthread_mutex_unlock(&s->dataset_mutex);
    return count;
}

static int pleb_track_subresource_start_ex(
    uint64_t request_id,
    unsigned long gen,
    cef_resource_type_t rt,
    int is_third_party,
    int64_t started_ms) {
    if (request_id == 0) return 0;
    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->dataset_mutex);
    if (gen != s->nav.active_subresource_gen) {
        pthread_mutex_unlock(&s->dataset_mutex);
        return 0;
    }
    size_t bucket = pleb_tracked_req_bucket(request_id);
    for (PlebTrackedReq* cur = s->nav.tracked_request_buckets[bucket]; cur; cur = cur->next) {
        if (cur->request_id == request_id) {
            cur->generation = gen;
            cur->resource_type = rt;
            cur->is_third_party = is_third_party;
            cur->started_ms = started_ms;
            pthread_mutex_unlock(&s->dataset_mutex);
            return 1;
        }
    }
    if (s->nav.tracked_request_count >= PLEB_MAX_TRACKED_REQUESTS) {
        pthread_mutex_unlock(&s->dataset_mutex);
        return 0;
    }
    PlebTrackedReq* entry = (PlebTrackedReq*)malloc(sizeof(*entry));
    if (!entry) {
        pthread_mutex_unlock(&s->dataset_mutex);
        return 0;
    }
    entry->request_id = request_id;
    entry->generation = gen;
    entry->resource_type = rt;
    entry->is_third_party = is_third_party;
    entry->started_ms = started_ms;
    entry->next = s->nav.tracked_request_buckets[bucket];
    s->nav.tracked_request_buckets[bucket] = entry;
    s->nav.tracked_request_count++;
    atomic_fetch_add_explicit(&s->nav.inflight_subresources, 1, memory_order_acq_rel);
    pthread_mutex_unlock(&s->dataset_mutex);
    return 1;
}

static int pleb_track_subresource_start(uint64_t request_id, unsigned long gen) {
    return pleb_track_subresource_start_ex(request_id, gen, RT_XHR, 0, pleb_monotonic_ms());
}

static void pleb_track_subresource_cancel(uint64_t request_id, unsigned long gen) {
    if (request_id == 0) return;
    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->dataset_mutex);
    if (gen != s->nav.active_subresource_gen) {
        pthread_mutex_unlock(&s->dataset_mutex);
        return;
    }
    PlebTrackedReq** link = &s->nav.tracked_request_buckets[pleb_tracked_req_bucket(request_id)];
    while (*link) {
        PlebTrackedReq* cur = *link;
        if (cur->request_id == request_id && cur->generation == gen) {
            *link = cur->next;
            free(cur);
            s->nav.tracked_request_count--;
            pleb_inflight_dec_clamped(&s->nav);
            break;
        }
        link = &cur->next;
    }
    pthread_mutex_unlock(&s->dataset_mutex);
}

static int pleb_complete_tracked_subresource(
    uint64_t request_id,
    int is_tracked,
    int record_dataset,
    char* url,
    char* mime,
    int64_t received_content_length
) {
    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->dataset_mutex);
    PlebTrackedReq* found = NULL;
    if (request_id != 0) {
        PlebTrackedReq** link = &s->nav.tracked_request_buckets[pleb_tracked_req_bucket(request_id)];
        while (*link) {
            PlebTrackedReq* cur = *link;
            if (cur->request_id == request_id) {
                *link = cur->next;
                s->nav.tracked_request_count--;
                found = cur;
                break;
            }
            link = &cur->next;
        }
    }
    if (!found || found->generation != s->nav.active_subresource_gen) {
        free(found);
        pthread_mutex_unlock(&s->dataset_mutex);
        free(url);
        free(mime);
        return 0;
    }
    free(found);

    if (record_dataset && url && url[0] && mime && s->nav.dataset_count < PLEB_MAX_CAPTURED_DATASETS) {
        s->nav.datasets[s->nav.dataset_count].url = url;
        s->nav.datasets[s->nav.dataset_count].mime_type = mime;
        if (received_content_length > 0) {
            s->nav.datasets[s->nav.dataset_count].byte_count = (size_t)received_content_length;
            s->nav.datasets[s->nav.dataset_count].has_byte_count = 1;
        } else {
            s->nav.datasets[s->nav.dataset_count].byte_count = 0;
            s->nav.datasets[s->nav.dataset_count].has_byte_count = 0;
        }
        s->nav.dataset_count++;
    } else {
        free(url);
        free(mime);
    }

    // Decrement inflight strictly after dataset mutation so UI idle checks never
    // observe inflight == 0 before the dataset entry is visible.
    if (is_tracked) {
        pleb_inflight_dec_clamped(&s->nav);
    }
    pthread_mutex_unlock(&s->dataset_mutex);
    return 1;
}

static void pleb_init_markers(PlebNavigationState* s) {
    static unsigned long fallback_seq = 0;
    FILE* f = fopen("/dev/urandom", "r");
    unsigned char buf[60];
    if (f && fread(buf, 1, sizeof(buf), f) == sizeof(buf)) {
        for (int i = 0; i < 12; i++) {
            snprintf(s->marker + i * 2, 3, "%02x", buf[i]);
            snprintf(s->sel_err_prefix + i * 2, 3, "%02x", buf[12 + i]);
            snprintf(s->meta_marker + i * 2, 3, "%02x", buf[24 + i]);
            snprintf(s->pre_reveal_marker + i * 2, 3, "%02x", buf[36 + i]);
            snprintf(s->too_large_marker + i * 2, 3, "%02x", buf[48 + i]);
        }
        fclose(f);
    } else {
        if (f) fclose(f);
        fallback_seq++;
        snprintf(s->marker, sizeof(s->marker), "_m%d_%ld_%lu_",
                 getpid(), (long)time(NULL), fallback_seq);
        snprintf(s->sel_err_prefix, sizeof(s->sel_err_prefix), "_e%d_%ld_%lu_",
                 getpid(), (long)time(NULL), fallback_seq);
        snprintf(s->meta_marker, sizeof(s->meta_marker), "_j%d_%ld_%lu_",
                 getpid(), (long)time(NULL), fallback_seq);
        snprintf(s->pre_reveal_marker, sizeof(s->pre_reveal_marker), "_p%d_%ld_%lu_",
                 getpid(), (long)time(NULL), fallback_seq);
        snprintf(s->too_large_marker, sizeof(s->too_large_marker), "_o%d_%ld_%lu_",
                 getpid(), (long)time(NULL), fallback_seq);
    }
}

// ── Ref counting (static structs are never heap-freed) ────────

static void CEF_CALLBACK add_ref(cef_base_ref_counted_t* self) { (void)self; }
static int CEF_CALLBACK release_fn(cef_base_ref_counted_t* self) { (void)self; return 0; }
static int CEF_CALLBACK has_one(cef_base_ref_counted_t* self) { (void)self; return 1; }
static int CEF_CALLBACK has_any(cef_base_ref_counted_t* self) { (void)self; return 1; }

static void init_base(cef_base_ref_counted_t* base, size_t size) {
    base->size = size;
    base->add_ref = add_ref;
    base->release = release_fn;
    base->has_one_ref = has_one;
    base->has_at_least_one_ref = has_any;
}

static void execute_js_on_main_frame(const char* js) {
    cef_browser_t* browser = g_session.browser.handle;
    if (!browser || !js) return;
    cef_frame_t* frame = browser->get_main_frame(browser);
    if (!frame) return;
    cef_string_t cef_js = {};
    cef_string_utf8_to_utf16(js, strlen(js), &cef_js);
    frame->execute_java_script(frame, &cef_js, NULL, 0);
    cef_string_clear(&cef_js);
    frame->base.release(&frame->base);
}

static char* copy_main_frame_url(void);

// ── Display handler — captures DOM dump and selector errors ───

static int CEF_CALLBACK on_console_message(
    cef_display_handler_t* self, cef_browser_t* browser,
    cef_log_severity_t level, const cef_string_t* message,
    const cef_string_t* source, int line) {
    (void)self; (void)browser; (void)level; (void)source; (void)line;
    PlebNavigationState* s = &g_session.nav;
    if (!message || !message->str || atomic_load_explicit(&s->source_done, memory_order_acquire)) {
        return 0;
    }

    size_t tllen = strlen(s->too_large_marker);
    size_t selen = strlen(s->sel_err_prefix);
    size_t prlen = strlen(s->pre_reveal_marker);
    size_t jlen = strlen(s->meta_marker);
    size_t mlen = strlen(s->marker);
    int is_too_large =
        tllen > 0 && pleb_utf16_has_ascii_prefix(message, s->too_large_marker, tllen);
    int is_sel_err =
        !is_too_large && selen > 0 &&
        pleb_utf16_has_ascii_prefix(message, s->sel_err_prefix, selen);
    int is_pre_reveal = !is_too_large && !is_sel_err && prlen > 0 &&
                        pleb_utf16_has_ascii_prefix(message, s->pre_reveal_marker, prlen);
    int is_meta = !is_too_large && !is_sel_err && !is_pre_reveal && jlen > 0 &&
                  pleb_utf16_has_ascii_prefix(message, s->meta_marker, jlen);
    int is_marker = !is_too_large && !is_sel_err && !is_pre_reveal && !is_meta && mlen > 0 &&
                    pleb_utf16_has_ascii_prefix(message, s->marker, mlen);
    if (!is_too_large && !is_sel_err && !is_pre_reveal && !is_meta && !is_marker) {
        return 0;
    }

    if (is_too_large ||
        (is_pre_reveal && message->length > prlen + PLEB_MAX_HTML_BYTES) ||
        (is_marker && message->length > mlen + PLEB_MAX_HTML_BYTES)) {
        free(s->pre_reveal_html);
        s->pre_reveal_html = NULL;
        s->pre_reveal_html_len = 0;
        free(s->html);
        s->html = NULL;
        s->html_len = 0;
        atomic_store_explicit(&s->html_too_large, 1, memory_order_release);
        atomic_store_explicit(&s->source_done, 1, memory_order_release);
        return 1;
    }

    if (is_meta && message->length > jlen + PLEB_MAX_REVEAL_META_BYTES) {
        return 1;
    }

    cef_string_utf8_t utf8 = {};
    cef_string_utf16_to_utf8(message->str, message->length, &utf8);

    if (is_sel_err && utf8.length >= selen) {
        const char* msg = utf8.str + selen;
        size_t msg_len = utf8.length - selen;
        free(s->selector_error);
        s->selector_error = (char*)malloc(msg_len + 1);
        if (s->selector_error) {
            memcpy(s->selector_error, msg, msg_len);
            s->selector_error[msg_len] = '\0';
        }
        atomic_store_explicit(&s->source_done, 1, memory_order_release);
        cef_string_utf8_clear(&utf8);
        return 1;
    }

    if (is_pre_reveal && utf8.length >= prlen) {
        const char* html = utf8.str + prlen;
        size_t html_len = utf8.length - prlen;
        free(s->pre_reveal_html);
        s->pre_reveal_html = NULL;
        s->pre_reveal_html_len = 0;
        if (html_len > PLEB_MAX_HTML_BYTES) {
            free(s->html);
            s->html = NULL;
            s->html_len = 0;
            atomic_store_explicit(&s->html_too_large, 1, memory_order_release);
            atomic_store_explicit(&s->source_done, 1, memory_order_release);
            cef_string_utf8_clear(&utf8);
            return 1;
        }
        if (html_len > 0) {
            s->pre_reveal_html = (char*)malloc(html_len);
            if (s->pre_reveal_html) {
                memcpy(s->pre_reveal_html, html, html_len);
                s->pre_reveal_html_len = html_len;
            }
        }
        free(s->pre_reveal_url);
        s->pre_reveal_url = copy_main_frame_url();
        s->reveal_started = 1;
        cef_string_utf8_clear(&utf8);
        return 1;
    }

    if (is_meta && utf8.length >= jlen) {
        const char* meta = utf8.str + jlen;
        size_t meta_len = utf8.length - jlen;
        if (meta_len <= PLEB_MAX_REVEAL_META_BYTES) {
            free(s->reveal_meta);
            s->reveal_meta = (char*)malloc(meta_len + 1);
            if (s->reveal_meta) {
                memcpy(s->reveal_meta, meta, meta_len);
                s->reveal_meta[meta_len] = '\0';
                s->reveal_meta_len = meta_len;
            } else {
                s->reveal_meta_len = 0;
            }
        }
        cef_string_utf8_clear(&utf8);
        return 1;
    }

    if (is_marker && utf8.length >= mlen) {
        const char* html = utf8.str + mlen;
        size_t html_len = utf8.length - mlen;
        free(s->html);
        s->html = NULL;
        s->html_len = 0;
        if (html_len > PLEB_MAX_HTML_BYTES) {
            atomic_store_explicit(&s->html_too_large, 1, memory_order_release);
            atomic_store_explicit(&s->source_done, 1, memory_order_release);
            cef_string_utf8_clear(&utf8);
            return 1;
        }
        if (html_len > 0) {
            s->html = (char*)malloc(html_len);
            if (s->html) {
                memcpy(s->html, html, html_len);
                s->html_len = html_len;
            }
        }
        atomic_store_explicit(&s->source_done, 1, memory_order_release);
        cef_string_utf8_clear(&utf8);
        return 1;
    }

    cef_string_utf8_clear(&utf8);
    return 0;
}

static cef_display_handler_t g_display_handler;

// ── Load handler ──────────────────────────────────────────────

static void CEF_CALLBACK on_loading_state_change(
    cef_load_handler_t* self, cef_browser_t* browser,
    int isLoading, int canGoBack, int canGoForward) {
    (void)self; (void)canGoBack; (void)canGoForward;
    PlebRenderSession* s = &g_session;
    if (!browser) return;

    pthread_mutex_lock(&s->nav_policy_mutex);
    unsigned long gen = s->browser.req_generation;
    int has_active = s->nav.req_has_active;
    int armed = s->nav.req_load_armed;
    int allow_blank = s->nav.allow_blank_reset;
    uint64_t main_req_id = s->nav.main_frame_req_id;
    pthread_mutex_unlock(&s->nav_policy_mutex);

    if (gen == 0 && !has_active) {
        if (isLoading) {
            s->nav.nav_count++;
            atomic_store_explicit(&s->nav.load_done, 0, memory_order_release);
            atomic_store_explicit(&s->nav.source_done, 0, memory_order_release);
        } else {
            atomic_store_explicit(&s->nav.load_done, 1, memory_order_release);
        }
        return;
    }

    if (allow_blank) {
        if (isLoading) {
            atomic_store_explicit(&s->nav.load_done, 0, memory_order_release);
        } else {
            char* cur_url = copy_main_frame_url();
            int is_blank = (cur_url && pleb_streq_ascii_ci(cur_url, "about:blank"));
            free(cur_url);
            if (is_blank) {
                atomic_store_explicit(&s->nav.load_done, 1, memory_order_release);
            }
        }
        return;
    }

    if (!has_active || !armed) {
        return;
    }

    if (isLoading) {
        s->nav.nav_count++;
        atomic_store_explicit(&s->nav.load_done, 0, memory_order_release);
        atomic_store_explicit(&s->nav.source_done, 0, memory_order_release);
    } else {
        int committed = atomic_load_explicit(&s->nav.committed_main_frame, memory_order_acquire);
        int main_status = atomic_load_explicit(&s->nav.main_response_status, memory_order_acquire);
        int empty_resp_done =
            (main_req_id != 0 && (main_status == 204 || main_status == 205 || main_status == 304));
        if (s->nav.nav_count > 0 || committed || s->nav.load_error != 0 || empty_resp_done) {
            atomic_store_explicit(&s->nav.load_done, 1, memory_order_release);
        }
    }
}

static void CEF_CALLBACK on_load_start(
    cef_load_handler_t* self, cef_browser_t* browser,
    cef_frame_t* frame, cef_transition_type_t tt) {
    (void)self; (void)browser; (void)tt;
    PlebRenderSession* s = &g_session;
    if (!frame || !frame->is_main(frame)) return;
    char* frame_url = pleb_copy_frame_url(frame);
    pthread_mutex_lock(&s->nav_policy_mutex);
    int accept = s->nav.req_has_active && s->nav.req_load_armed && !s->nav.allow_blank_reset &&
                 s->nav.main_frame_req_id != 0 &&
                 (!frame_url || !frame_url[0] || pleb_url_matches_active_main_locked(&s->nav, frame_url));
    int main_status = atomic_load_explicit(&s->nav.main_response_status, memory_order_acquire);
    pthread_mutex_unlock(&s->nav_policy_mutex);
    free(frame_url);
    if (!accept) return;
    // The document is committed here. Its load may still wait on an image or script, and the
    // time limit must then return the page instead of failing.
    s->nav.status_code = main_status;
    s->nav.load_error = 0;
    atomic_store_explicit(&s->nav.committed_main_frame, main_status != 0, memory_order_release);
}

static void CEF_CALLBACK on_load_end(
    cef_load_handler_t* self, cef_browser_t* browser,
    cef_frame_t* frame, int httpStatusCode) {
    (void)self; (void)browser;
    PlebRenderSession* s = &g_session;
    if (!frame || !frame->is_main(frame)) return;
    char* frame_url = pleb_copy_frame_url(frame);
    pthread_mutex_lock(&s->nav_policy_mutex);
    unsigned long gen = s->browser.req_generation;
    int has_active = s->nav.req_has_active;
    int startup_blank = (gen == 0 && !has_active && frame_url &&
                         pleb_streq_ascii_ci(frame_url, "about:blank"));
    int main_status = atomic_load_explicit(&s->nav.main_response_status, memory_order_acquire);
    int accept = startup_blank ||
                 (has_active && s->nav.req_load_armed && !s->nav.allow_blank_reset &&
                  s->nav.main_frame_req_id != 0 && main_status != 0 &&
                  (!frame_url || !frame_url[0] ||
                   pleb_url_matches_active_main_locked(&s->nav, frame_url)));
    pthread_mutex_unlock(&s->nav_policy_mutex);
    free(frame_url);
    if (!accept) return;
    // A load the page stopped itself ends with a negative code; prefer the fenced response status.
    if (!startup_blank) {
        if (main_status > 0) {
            s->nav.status_code = main_status;
        } else if (httpStatusCode > 0) {
            s->nav.status_code = httpStatusCode;
        }
    }
    atomic_store_explicit(&s->nav.committed_main_frame, 1, memory_order_release);
}

static void CEF_CALLBACK on_load_error(
    cef_load_handler_t* self, cef_browser_t* browser,
    cef_frame_t* frame, cef_errorcode_t errorCode,
    const cef_string_t* errorText, const cef_string_t* failedUrl) {
    (void)self; (void)browser; (void)errorText;
    PlebRenderSession* s = &g_session;
    if (!frame || !frame->is_main(frame)) return;
    if (errorCode == -3) { // ERR_ABORTED: expected during redirects / challenge reloads
        return;
    }
    char* failed_cstr = pleb_cef_string_ref_to_cstr(failedUrl);
    pthread_mutex_lock(&s->nav_policy_mutex);
    unsigned long gen = s->browser.req_generation;
    int has_active = s->nav.req_has_active;
    int startup = (gen == 0 && !has_active);
    int accept = startup;
    if (!startup && has_active && s->nav.req_load_armed && !s->nav.allow_blank_reset) {
        if (failed_cstr && failed_cstr[0]) {
            accept = pleb_url_matches_active_main_locked(&s->nav, failed_cstr);
        } else {
            accept = (s->nav.main_frame_req_id != 0);
        }
    }
    pthread_mutex_unlock(&s->nav_policy_mutex);
    free(failed_cstr);
    if (!accept) return;
    fprintf(stderr, "pleb-renderer: main frame load error %d\n", errorCode);
    s->nav.load_error = (int)errorCode;
    atomic_store_explicit(&s->nav.load_done, 1, memory_order_release);
    atomic_store_explicit(&s->nav.source_done, 1, memory_order_release);
}

static cef_load_handler_t g_load_handler;

// ── Render handler (OSR 1920x1080) ────────────────────────────

static int pleb_is_cert_load_error(int code) {
    return code == -219 || code == -217 || (code >= -215 && code <= -210) ||
           (code >= -208 && code <= -200);
}

static void CEF_CALLBACK get_view_rect(
    cef_render_handler_t* self, cef_browser_t* browser, cef_rect_t* rect) {
    (void)self; (void)browser;
    rect->x = 0; rect->y = 0; rect->width = 1920; rect->height = 1080;
}

static void CEF_CALLBACK on_paint(
    cef_render_handler_t* self, cef_browser_t* browser,
    cef_paint_element_type_t type, size_t n, const cef_rect_t* d,
    const void* buf, int w, int h) {
    (void)self; (void)browser; (void)type; (void)n; (void)d; (void)buf; (void)w; (void)h;
}

static int CEF_CALLBACK get_screen_info(
    cef_render_handler_t* self, cef_browser_t* browser, cef_screen_info_t* info) {
    (void)self; (void)browser; (void)info;
    return 0;
}

static cef_render_handler_t g_render_handler;

// ── Life span handler ─────────────────────────────────────────

static void pleb_set_disk_cache_size_bytes(uint64_t bytes) {
    if (bytes < PLEB_MIN_DISK_CACHE_SIZE_BYTES) bytes = PLEB_MIN_DISK_CACHE_SIZE_BYTES;
    if (bytes > PLEB_MAX_DISK_CACHE_SIZE_BYTES) bytes = PLEB_MAX_DISK_CACHE_SIZE_BYTES;
    g_disk_cache_size_bytes = bytes;
}

static void CEF_CALLBACK on_after_created(
    cef_life_span_handler_t* self, cef_browser_t* browser) {
    (void)self;
    g_session.browser.closed = 0;
    g_session.browser.handle = browser;
}

static int CEF_CALLBACK do_close(
    cef_life_span_handler_t* self, cef_browser_t* browser) {
    (void)self;
    if (browser) {
        browser->base.release(&browser->base);
    }
    return 0;
}

static void CEF_CALLBACK on_before_close(
    cef_life_span_handler_t* self, cef_browser_t* browser) {
    (void)self;
    PlebRenderSession* s = &g_session;
    if (s->browser.handle) {
        s->browser.handle->base.release(&s->browser.handle->base);
        s->browser.handle = NULL;
    }
    if (browser) {
        browser->base.release(&browser->base);
    }
    s->browser.closed = 1;
    atomic_store_explicit(&s->nav.source_done, 1, memory_order_release);
}

static void pleb_close_browser_and_shutdown(void) {
    PlebBrowserState* s = &g_session.browser;
    if (s->handle && !s->closed) {
        if (s->handle->stop_load) {
            s->handle->stop_load(s->handle);
        }
        cef_browser_host_t* host = s->handle->get_host ? s->handle->get_host(s->handle) : NULL;
        if (host) {
            if (host->close_browser) {
                host->close_browser(host, 1);
            }
            host->base.release(&host->base);
        }
        for (int i = 0; i < 150 && !s->closed; i++) {
            cef_do_message_loop_work();
            usleep(10000);
        }
    }
    if (s->handle) {
        s->handle->base.release(&s->handle->base);
        s->handle = NULL;
    }
    pleb_stop_lookups();
    cef_shutdown();
}

static cef_life_span_handler_t g_life_span_handler;

// ── Request / Resource handler — SSRF & scheme parity + in-flight tracking ─
// URL/IP/SSRF predicates live in cef/ssrf.h (zero CEF SDK includes).

static int pleb_set_active_request_origin(const char* url, char* err_out, size_t err_cap) {
    int has_userinfo = 0;
    char host[256];
    if (!pleb_parse_http_host(url, &has_userinfo, host, sizeof(host))) {
        if (err_out && err_cap > 0) {
            snprintf(
                err_out,
                err_cap,
                "%s",
                has_userinfo
                    ? "blocked CEF navigation with embedded userinfo credentials"
                    : "blocked CEF navigation to unsupported or malformed URL scheme"
            );
        }
        return 0;
    }
    int is_local = pleb_is_local_or_private_host(host);
    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->nav_policy_mutex);
    s->nav.req_has_active = 1;
    s->nav.req_is_local = is_local;
    snprintf(s->nav.req_host, sizeof(s->nav.req_host), "%s", host);
    s->nav.blocked_redirect = 0;
    s->nav.blocked_redirect_reason[0] = '\0';
    pleb_advance_navigation_locked(s, PLEB_NAV_SET_ORIGIN, url);
    pthread_mutex_unlock(&s->nav_policy_mutex);
    return 1;
}

static int pleb_arm_active_navigation(const char* url) {
    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->nav_policy_mutex);
    pleb_advance_navigation_locked(s, PLEB_NAV_ARM_LOAD, url);
    int armed = s->nav.active_main_url_count != 0;
    if (!armed) s->nav.req_load_armed = 0;
    pthread_mutex_unlock(&s->nav_policy_mutex);

    s->nav.status_code = 0;
    s->nav.load_error = 0;
    s->nav.nav_count = 0;
    return armed;
}

// Chromium escapes path characters such as '|' before the first callback.
// Arm the exact spec passed to load_url, preserving encoded delimiters and
// query bytes. The caller-selected origin must survive URL creation unchanged.
// The caller owns the initialized target string, including on failure.
static int pleb_prepare_main_frame_load(const char* requested, cef_string_t* target) {
    PlebNavUrlParts input, output;
    if (!requested || strlen(requested) > PLEB_MAX_FINAL_URL_BYTES ||
        !pleb_parse_nav_url_parts(requested, &input)) {
        return 0;
    }
    cef_urlparts_t parts = {};
    parts.size = sizeof(parts);
    int created = cef_string_utf8_to_utf16(requested, strlen(requested), &parts.spec) &&
                  cef_create_url(&parts, target);
    cef_string_clear(&parts.spec);
    if (!created || !target->length || target->length > PLEB_MAX_FINAL_URL_BYTES) return 0;

    char* canonical = pleb_cef_string_ref_to_cstr(target);
    int armed = canonical && pleb_parse_nav_url_parts(canonical, &output) &&
                pleb_nav_authority_matches(&input, &output, 0) &&
                pleb_arm_active_navigation(canonical);
    free(canonical);
    return armed;
}

static void pleb_record_blocked_redirect(unsigned long generation, const char* reason) {
    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->nav_policy_mutex);
    if (generation != s->browser.req_generation) {
        pthread_mutex_unlock(&s->nav_policy_mutex);
        return;
    }
    s->nav.blocked_redirect = 1;
    if (!s->nav.blocked_redirect_reason[0]) {
        snprintf(
            s->nav.blocked_redirect_reason,
            sizeof(s->nav.blocked_redirect_reason),
            "%s",
            (reason && reason[0]) ? reason : "blocked unsafe CEF navigation target"
        );
    }
    atomic_store_explicit(&s->nav.load_done, 1, memory_order_release);
    atomic_store_explicit(&s->nav.source_done, 1, memory_order_release);
    pthread_mutex_unlock(&s->nav_policy_mutex);
}

static int pleb_check_blocked_redirect(char* out, size_t cap) {
    PlebRenderSession* s = &g_session;
    int blocked = 0;
    pthread_mutex_lock(&s->nav_policy_mutex);
    blocked = s->nav.blocked_redirect;
    if (blocked && out && cap > 0) {
        snprintf(out, cap, "%s", s->nav.blocked_redirect_reason);
    }
    pthread_mutex_unlock(&s->nav_policy_mutex);
    return blocked;
}

static int pleb_url_allowed_for_active_render(
    const char* url,
    int is_main_frame,
    unsigned long* out_generation,
    char* reason_out,
    size_t reason_cap) {
    PlebRenderSession* s = &g_session;
    if (!url || !url[0]) {
        if (out_generation) {
            pthread_mutex_lock(&s->nav_policy_mutex);
            *out_generation = s->browser.req_generation;
            pthread_mutex_unlock(&s->nav_policy_mutex);
        }
        if (reason_out && reason_cap > 0) snprintf(reason_out, reason_cap, "empty CEF request URL");
        return 0;
    }

    int has_active = 0;
    int req_is_local = 0;
    int allow_blank_reset = 0;
    unsigned long generation = 0;
    char req_host[256];
    req_host[0] = '\0';
    pthread_mutex_lock(&s->nav_policy_mutex);
    has_active = s->nav.req_has_active;
    req_is_local = s->nav.req_is_local;
    allow_blank_reset = s->nav.allow_blank_reset;
    generation = s->browser.req_generation;
    snprintf(req_host, sizeof(req_host), "%s", s->nav.req_host);
    pthread_mutex_unlock(&s->nav_policy_mutex);
    if (out_generation) *out_generation = generation;

    if (!has_active || allow_blank_reset) {
        if (pleb_streq_ascii_ci(url, "about:blank")) return 1;
        if (reason_out && reason_cap > 0) {
            snprintf(reason_out, reason_cap, "blocked CEF navigation outside active request");
        }
        return 0;
    }

    if (!is_main_frame &&
        (pleb_starts_with_ascii_ci(url, "data:") ||
         pleb_starts_with_ascii_ci(url, "blob:") ||
         pleb_starts_with_ascii_ci(url, "about:"))) {
        return 1;
    }

    int has_userinfo = 0;
    char target_host[256];
    if (!pleb_parse_http_host(url, &has_userinfo, target_host, sizeof(target_host))) {
        if (reason_out && reason_cap > 0) {
            snprintf(
                reason_out,
                reason_cap,
                "%s",
                has_userinfo
                    ? "blocked CEF redirect/request with embedded userinfo credentials"
                    : "blocked CEF redirect/request to non-HTTP(S) scheme"
            );
        }
        return 0;
    }

    if (req_is_local) {
        if (!pleb_streq_ascii_ci(req_host, target_host)) {
            if (reason_out && reason_cap > 0) {
                snprintf(
                    reason_out,
                    reason_cap,
                    "blocked cross-host pivot from local origin to %s",
                    target_host
                );
            }
            return 0;
        }
        return 1;
    }

    if (pleb_is_local_or_private_host(target_host)) {
        if (reason_out && reason_cap > 0) {
            snprintf(
                reason_out,
                reason_cap,
                "blocked SSRF redirect/request from public origin to local/private host %s",
                target_host
            );
        }
        return 0;
    }
    return 1;
}

// ── Where a host name chosen by a page leads ──────────────────────────────
// The checks above judge a host by its spelling. A name can still have an
// address of this computer or its network, so a host other than the requested
// one is looked up first. Lookups block, so workers do them and then continue
// or cancel the request. An answer is kept as long as a page needs to load.

#define PLEB_LOOKUP_WORKERS 8
#define PLEB_LOOKUP_KEEP_MS 10000
#define PLEB_LOOKUP_MAX_WAITING 4096

typedef struct PlebLookupWaiter {
    cef_callback_t* callback;
    int is_main_frame;
    struct PlebLookupWaiter* next;
} PlebLookupWaiter;

typedef struct PlebLookup {
    char host[256];
    char named_host[256];
    unsigned long generation;
    enum { PLEB_LOOKUP_QUEUED, PLEB_LOOKUP_RUNNING, PLEB_LOOKUP_DONE } state;
    int allowed;
    int64_t done_at;
    PlebLookupWaiter* waiters;
    struct PlebLookup* next;
} PlebLookup;

static pthread_mutex_t g_lookup_mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t g_lookup_ready = PTHREAD_COND_INITIALIZER;
static pthread_cond_t g_lookup_idle = PTHREAD_COND_INITIALIZER;
static PlebLookup* g_lookups = NULL;
static int g_lookup_workers = 0;
static int g_lookup_waiting = 0;
static int g_lookup_answering = 0;
static int g_lookup_stopped = 0;

static int64_t pleb_monotonic_ms(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

static void pleb_lookup_refused(const char* host, unsigned long generation) {
    char reason[256];
    snprintf(reason, sizeof(reason),
             "blocked SSRF redirect/request to host %.150s, which leads to a local or private address",
             host);
    pleb_record_blocked_redirect(generation, reason);
}

static void* pleb_lookup_main(void* unused) {
    (void)unused;
    pthread_mutex_lock(&g_lookup_mutex);
    for (;;) {
        PlebLookup* work = g_lookups;
        while (work && work->state != PLEB_LOOKUP_QUEUED) work = work->next;
        if (!work) {
            pthread_cond_wait(&g_lookup_ready, &g_lookup_mutex);
            continue;
        }
        work->state = PLEB_LOOKUP_RUNNING;
        pthread_mutex_unlock(&g_lookup_mutex);

        // Only a finished lookup is ever freed, so `work` stays valid here.
        unsigned int to = pleb_host_kinds(work->host);
        int allowed = pleb_kinds_allow(0, to);
        // On a private network, one of its hosts may use another.
        if (!allowed) allowed = pleb_kinds_allow(pleb_host_kinds(work->named_host), to);

        pthread_mutex_lock(&g_lookup_mutex);
        work->allowed = allowed;
        work->done_at = pleb_monotonic_ms();
        work->state = PLEB_LOOKUP_DONE;
        PlebLookupWaiter* waiters = work->waiters;
        work->waiters = NULL;
        char host[256];
        snprintf(host, sizeof(host), "%s", work->host);
        unsigned long generation = work->generation;
        for (PlebLookupWaiter* w = waiters; w; w = w->next) g_lookup_waiting--;
        if (g_lookup_stopped) break;
        g_lookup_answering++;
        pthread_mutex_unlock(&g_lookup_mutex);

        while (waiters) {
            PlebLookupWaiter* w = waiters;
            waiters = w->next;
            if (!pleb_generation_is_current(generation)) {
                w->callback->cancel(w->callback);
            } else if (allowed) {
                w->callback->cont(w->callback);
            } else {
                if (w->is_main_frame) pleb_lookup_refused(host, generation);
                w->callback->cancel(w->callback);
            }
            w->callback->base.release(&w->callback->base);
            free(w);
        }
        pthread_mutex_lock(&g_lookup_mutex);
        g_lookup_answering--;
        pthread_cond_broadcast(&g_lookup_idle);
    }
    pthread_mutex_unlock(&g_lookup_mutex);
    return NULL;
}

// CEF must not be called once it shuts down, and a lookup can outlast it.
static void pleb_stop_lookups(void) {
    pthread_mutex_lock(&g_lookup_mutex);
    g_lookup_stopped = 1;
    while (g_lookup_answering > 0) pthread_cond_wait(&g_lookup_idle, &g_lookup_mutex);
    pthread_mutex_unlock(&g_lookup_mutex);
}

// Answers at once if the host is known, and otherwise keeps `callback` until it is.
static cef_return_value_t pleb_check_destination(
    const char* url,
    int is_main_frame,
    cef_callback_t* callback,
    unsigned long expected_gen) {
    int has_userinfo = 0;
    char host[256];
    // Only inline schemes get here without a host.
    if (g_uses_proxy || !url || !pleb_parse_http_host(url, &has_userinfo, host, sizeof(host))) {
        return RV_CONTINUE;
    }
    char named_host[256];
    pthread_mutex_lock(&g_session.nav_policy_mutex);
    int current = g_session.nav.req_has_active && g_session.nav.req_load_armed &&
                  !g_session.nav.allow_blank_reset && g_session.browser.req_generation == expected_gen;
    snprintf(named_host, sizeof(named_host), "%s", g_session.nav.req_host);
    unsigned long generation = g_session.browser.req_generation;
    pthread_mutex_unlock(&g_session.nav_policy_mutex);
    if (!current) return RV_CANCEL;
    if (pleb_streq_ascii_ci(host, named_host)) return RV_CONTINUE;

    cef_return_value_t result = RV_CANCEL;
    int refused = 0;
    int64_t now = pleb_monotonic_ms();
    pthread_mutex_lock(&g_lookup_mutex);
    PlebLookup* found = NULL;
    PlebLookup** link = &g_lookups;
    while (*link) {
        PlebLookup* entry = *link;
        if (entry->state == PLEB_LOOKUP_DONE &&
            (entry->generation != generation ||
             now - entry->done_at > PLEB_LOOKUP_KEEP_MS)) {
            *link = entry->next;
            free(entry);
            continue;
        }
        if (entry->generation == generation && pleb_streq_ascii_ci(entry->host, host)) {
            found = entry;
        }
        link = &entry->next;
    }
    if (found && found->state == PLEB_LOOKUP_DONE) {
        result = found->allowed ? RV_CONTINUE : RV_CANCEL;
        refused = !found->allowed;
        goto unlock;
    }
    while (g_lookup_workers < PLEB_LOOKUP_WORKERS) {
        pthread_t worker;
        if (pthread_create(&worker, NULL, pleb_lookup_main, NULL) != 0) break;
        pthread_detach(worker);
        g_lookup_workers++;
    }
    if (g_lookup_stopped || !callback || !g_lookup_workers || g_lookup_waiting >= PLEB_LOOKUP_MAX_WAITING) goto unlock;
    PlebLookupWaiter* waiter = (PlebLookupWaiter*)calloc(1, sizeof(*waiter));
    if (!waiter) goto unlock;
    if (!found) {
        found = (PlebLookup*)calloc(1, sizeof(*found));
        if (!found) {
            free(waiter);
            goto unlock;
        }
        snprintf(found->host, sizeof(found->host), "%s", host);
        snprintf(found->named_host, sizeof(found->named_host), "%s", named_host);
        found->generation = generation;
        *link = found;
        pthread_cond_signal(&g_lookup_ready);
    }
    waiter->callback = callback;
    waiter->is_main_frame = is_main_frame;
    waiter->next = found->waiters;
    found->waiters = waiter;
    g_lookup_waiting++;
    result = RV_CONTINUE_ASYNC;
unlock:
    pthread_mutex_unlock(&g_lookup_mutex);
    if (refused && is_main_frame) pleb_lookup_refused(host, generation);
    return result;
}

// Per-request ref-counted handler wrapper binding IO callbacks to the request generation
// active when CEF initiated the request via get_resource_request_handler.
typedef struct {
    cef_resource_request_handler_t handler;
    _Atomic int ref_count;
    unsigned long req_generation;
} PlebRequestHandler;

static cef_resource_request_handler_t g_resource_request_handler;

static void CEF_CALLBACK pleb_req_handler_add_ref(cef_base_ref_counted_t* self) {
    PlebRequestHandler* h = (PlebRequestHandler*)self;
    atomic_fetch_add_explicit(&h->ref_count, 1, memory_order_relaxed);
}

static int CEF_CALLBACK pleb_req_handler_release(cef_base_ref_counted_t* self) {
    PlebRequestHandler* h = (PlebRequestHandler*)self;
    if (atomic_fetch_sub_explicit(&h->ref_count, 1, memory_order_acq_rel) == 1) {
        free(h);
        return 1;
    }
    return 0;
}

static int CEF_CALLBACK pleb_req_handler_has_one(cef_base_ref_counted_t* self) {
    PlebRequestHandler* h = (PlebRequestHandler*)self;
    return atomic_load_explicit(&h->ref_count, memory_order_acquire) == 1;
}

static int CEF_CALLBACK pleb_req_handler_has_any(cef_base_ref_counted_t* self) {
    PlebRequestHandler* h = (PlebRequestHandler*)self;
    return atomic_load_explicit(&h->ref_count, memory_order_acquire) > 0;
}

static int pleb_handler_is_bound(
    const cef_resource_request_handler_t* self,
    unsigned long* out_bound_gen) {
    if (self && self != &g_resource_request_handler) {
        if (out_bound_gen) *out_bound_gen = ((const PlebRequestHandler*)self)->req_generation;
        return 1;
    }
    if (out_bound_gen) *out_bound_gen = 0;
    return 0;
}

static cef_return_value_t CEF_CALLBACK on_before_resource_load(
    cef_resource_request_handler_t* self,
    cef_browser_t* browser,
    cef_frame_t* frame,
    cef_request_t* request,
    cef_callback_t* callback) {
    (void)browser; (void)frame;
    if (!request) return RV_CONTINUE;
    cef_resource_type_t rt = request->get_resource_type(request);
    int is_main_frame = (rt == RT_MAIN_FRAME);
    uint64_t req_id = request->get_identifier ? request->get_identifier(request) : 0;
    char* url = pleb_cef_string_to_cstr(request->get_url(request));

    unsigned long bound_gen = 0;
    int has_bound = pleb_handler_is_bound(self, &bound_gen);
    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->nav_policy_mutex);
    int has_active = s->nav.req_has_active;
    int armed = s->nav.req_load_armed;
    int allow_blank = s->nav.allow_blank_reset;
    unsigned long cur_gen = s->browser.req_generation;
    uint64_t active_main_req_id = s->nav.main_frame_req_id;
    int retired = (is_main_frame && req_id != 0 && pleb_is_retired_main_req_id_locked(&s->browser, req_id));
    int matches_active = (is_main_frame && pleb_url_matches_active_main_locked(&s->nav, url));
    pthread_mutex_unlock(&s->nav_policy_mutex);

    if (has_bound && bound_gen != cur_gen) {
        free(url);
        return RV_CANCEL;
    }
    if (!has_active || allow_blank || !armed) {
        int allow_this = (!has_bound && is_main_frame && (!has_active || allow_blank) &&
                          pleb_streq_ascii_ci(url, "about:blank"));
        free(url);
        return allow_this ? RV_CONTINUE : RV_CANCEL;
    }
    if (retired) {
        free(url);
        return RV_CANCEL;
    }
    if (is_main_frame) {
        int committed = atomic_load_explicit(&s->nav.committed_main_frame, memory_order_acquire);
        if (active_main_req_id == 0) {
            if (!matches_active) {
                free(url);
                return RV_CANCEL;
            }
        } else if (req_id != 0 && req_id != active_main_req_id && !committed && !matches_active) {
            free(url);
            return RV_CANCEL;
        }
    } else if (active_main_req_id == 0) {
        free(url);
        return RV_CANCEL;
    }

    char reason[256];
    reason[0] = '\0';
    unsigned long req_gen = 0;
    int allowed =
        pleb_url_allowed_for_active_render(url, is_main_frame, &req_gen, reason, sizeof(reason));
    if (req_gen != cur_gen) {
        free(url);
        return RV_CANCEL;
    }
    if (!allowed) {
        free(url);
        if (is_main_frame) {
            pleb_record_blocked_redirect(req_gen, reason);
        }
        return RV_CANCEL;
    }
    if (is_main_frame && req_id != 0) {
        pthread_mutex_lock(&s->nav_policy_mutex);
        int still_valid = s->nav.req_has_active && s->nav.req_load_armed && !s->nav.allow_blank_reset &&
                          req_gen == s->browser.req_generation &&
                          !pleb_is_retired_main_req_id_locked(&s->browser, req_id);
        if (still_valid) {
            if (s->nav.main_frame_req_id == 0) {
                s->nav.main_frame_req_id = req_id;
                pleb_record_active_main_url_locked(&s->nav, url);
            } else if (req_id == s->nav.main_frame_req_id) {
                pleb_record_active_main_url_locked(&s->nav, url);
            } else {
                pleb_retire_main_req_id_locked(&s->browser, s->nav.main_frame_req_id);
                s->nav.main_frame_req_id = req_id;
                memset(&s->nav.main_diag_headers, 0, sizeof(s->nav.main_diag_headers));
                s->nav.cache_custody.seen_final = 0;
                pleb_cache_custody_push_redirect(&s->nav.cache_custody, url);
                atomic_store_explicit(&s->nav.main_response_status, 0, memory_order_release);
                pleb_record_active_main_url_locked(&s->nav, url);
            }
        }
        pthread_mutex_unlock(&s->nav_policy_mutex);
        if (!still_valid) {
            free(url);
            return RV_CANCEL;
        }
    }
    // A waiting request counts as in flight. Its completion is reported even if it is refused.
    int tracked = pleb_is_tracked_subresource(rt) &&
                  pleb_track_subresource_start_ex(
                      req_id,
                      req_gen,
                      rt,
                      pleb_is_third_party_for_active_render(url),
                      pleb_monotonic_ms());
    cef_return_value_t result = pleb_check_destination(url, is_main_frame, callback, req_gen);
    free(url);
    if (tracked && result == RV_CANCEL) {
        pleb_track_subresource_cancel(req_id, req_gen);
    }
    return result;
}

static void pleb_capture_response_cache_custody(
    cef_response_t* response,
    PlebCacheCustody* out
) {
    if (!out) return;
    out->complete = 1;
    out->has_no_store = 0;
    out->has_set_cookie = 0;
    if (!response || !response->get_header_map) {
        out->complete = 0;
        return;
    }
    cef_string_multimap_t map = cef_string_multimap_alloc();
    if (!map) {
        out->complete = 0;
        return;
    }
    response->get_header_map(response, map);
    size_t count = cef_string_multimap_size(map);
    if (count == 0) {
        out->complete = 0;
    }
    for (size_t i = 0; i < count; i++) {
        cef_string_t k = {};
        cef_string_t v = {};
        int ok_k = cef_string_multimap_key(map, i, &k);
        int ok_v = cef_string_multimap_value(map, i, &v);
        if (!ok_k || !ok_v) {
            out->complete = 0;
            cef_string_clear(&k);
            cef_string_clear(&v);
            continue;
        }
        char* kstr = pleb_cef_string_ref_to_cstr(&k);
        char* vstr = pleb_cef_string_ref_to_cstr(&v);
        if ((k.length > 0 && !kstr) || (v.length > 0 && !vstr)) {
            out->complete = 0;
        } else if (kstr && pleb_streq_ascii_ci(kstr, "set-cookie")) {
            out->has_set_cookie = 1;
        } else if (kstr && pleb_streq_ascii_ci(kstr, "cache-control")) {
            pleb_cache_custody_observe_cache_control(out, vstr ? vstr : "");
        }
        free(kstr);
        free(vstr);
        cef_string_clear(&k);
        cef_string_clear(&v);
    }
    cef_string_multimap_free(map);
}

static void pleb_merge_cache_custody_locked(PlebCacheCustody* dst, const PlebCacheCustody* hop) {
    if (!hop->complete) dst->complete = 0;
    if (hop->has_no_store) dst->has_no_store = 1;
    if (hop->has_set_cookie) dst->has_set_cookie = 1;
}

static void pleb_snapshot_cache_custody_locked(const PlebCacheCustody* src, PlebCacheCustody* dst) {
    memset(dst, 0, sizeof(*dst));
    dst->complete = src->complete;
    dst->has_no_store = src->has_no_store;
    dst->has_set_cookie = src->has_set_cookie;
    dst->seen_final = src->seen_final;
    dst->overflowed = src->overflowed;
    for (size_t i = 0; i < src->redirect_url_count; i++) {
        pleb_cache_custody_push_redirect(dst, src->redirect_urls[i]);
    }
}

static void CEF_CALLBACK on_resource_redirect(
    cef_resource_request_handler_t* self,
    cef_browser_t* browser,
    cef_frame_t* frame,
    cef_request_t* request,
    cef_response_t* response,
    cef_string_t* new_url) {
    (void)browser; (void)frame;
    if (!request || !new_url) return;
    cef_resource_type_t rt = request->get_resource_type(request);
    int is_main_frame = (rt == RT_MAIN_FRAME);
    uint64_t req_id = request->get_identifier ? request->get_identifier(request) : 0;

    unsigned long bound_gen = 0;
    int has_bound = pleb_handler_is_bound(self, &bound_gen);
    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->nav_policy_mutex);
    int has_active = s->nav.req_has_active;
    int armed = s->nav.req_load_armed;
    int allow_blank = s->nav.allow_blank_reset;
    unsigned long cur_gen = s->browser.req_generation;
    uint64_t active_main_req_id = s->nav.main_frame_req_id;
    int retired = (is_main_frame && req_id != 0 && pleb_is_retired_main_req_id_locked(&s->browser, req_id));
    int ok = has_active && armed && !allow_blank && (!has_bound || bound_gen == cur_gen) && !retired;
    if (ok && is_main_frame) {
        ok = (active_main_req_id != 0 && req_id != 0 && req_id == active_main_req_id);
    } else if (ok) {
        ok = (active_main_req_id != 0);
    }
    pthread_mutex_unlock(&s->nav_policy_mutex);
    if (!ok) {
        cef_string_from_utf8("", 0, new_url);
        return;
    }

    PlebCacheCustody hop = {};
    if (is_main_frame) {
        pleb_capture_response_cache_custody(response, &hop);
    }
    char* next_url = pleb_cef_string_ref_to_cstr(new_url);
    char reason[256];
    reason[0] = '\0';
    unsigned long req_gen = 0;
    int allowed = pleb_url_allowed_for_active_render(
        next_url, is_main_frame, &req_gen, reason, sizeof(reason));
    if (req_gen != cur_gen) {
        free(next_url);
        cef_string_from_utf8("", 0, new_url);
        return;
    }
    if (!allowed) {
        free(next_url);
        cef_string_from_utf8("", 0, new_url);
        if (is_main_frame) {
            pleb_record_blocked_redirect(req_gen, reason);
        }
        return;
    }
    if (is_main_frame && next_url && next_url[0]) {
        pthread_mutex_lock(&s->nav_policy_mutex);
        if (s->nav.req_has_active && s->nav.req_load_armed && !s->nav.allow_blank_reset &&
            req_gen == s->browser.req_generation && req_id == s->nav.main_frame_req_id) {
            pleb_merge_cache_custody_locked(&s->nav.cache_custody, &hop);
            pleb_cache_custody_push_redirect(&s->nav.cache_custody, next_url);
            pleb_record_active_main_url_locked(&s->nav, next_url);
        }
        pthread_mutex_unlock(&s->nav_policy_mutex);
    }
    free(next_url);
}

static void pleb_capture_response_diag_header(
    cef_response_t* response,
    const char* name,
    PlebDiagnosticHeaders* out) {
    if (!response || !response->get_header_by_name || !name || !out) return;
    cef_string_t key = {};
    cef_string_utf8_to_utf16(name, strlen(name), &key);
    cef_string_userfree_t raw = response->get_header_by_name(response, &key);
    cef_string_clear(&key);
    char* val = pleb_cef_string_to_cstr(raw);
    if (val) {
        pleb_diag_headers_capture(out, name, val);
        free(val);
    }
}

static int CEF_CALLBACK on_resource_response(
    cef_resource_request_handler_t* self,
    cef_browser_t* browser,
    cef_frame_t* frame,
    cef_request_t* request,
    cef_response_t* response) {
    (void)browser; (void)frame;
    if (request && response && request->get_resource_type(request) == RT_MAIN_FRAME) {
        uint64_t req_id = request->get_identifier ? request->get_identifier(request) : 0;
        if (req_id == 0) return 0;

        unsigned long bound_gen = 0;
        int has_bound = pleb_handler_is_bound(self, &bound_gen);
        PlebRenderSession* s = &g_session;
        pthread_mutex_lock(&s->nav_policy_mutex);
        unsigned long cur_gen = s->browser.req_generation;
        int accept = s->nav.req_has_active && s->nav.req_load_armed && !s->nav.allow_blank_reset &&
                     (!has_bound || bound_gen == cur_gen) &&
                     s->nav.main_frame_req_id != 0 && req_id == s->nav.main_frame_req_id &&
                     !pleb_is_retired_main_req_id_locked(&s->browser, req_id);
        pthread_mutex_unlock(&s->nav_policy_mutex);
        if (!accept) return 0;

        int status = response->get_status(response);
        PlebCacheCustody hop = {};
        pleb_capture_response_cache_custody(response, &hop);
        if (status < 100 || status > 599) {
            hop.complete = 0;
        }
        PlebDiagnosticHeaders captured = {};
        pleb_capture_response_diag_header(response, "server", &captured);
        pleb_capture_response_diag_header(response, "cf-mitigated", &captured);
        pleb_capture_response_diag_header(response, "cf-ray", &captured);
        pleb_capture_response_diag_header(response, "retry-after", &captured);
        pleb_capture_response_diag_header(response, "www-authenticate", &captured);
        pleb_capture_response_diag_header(response, "x-amzn-waf-action", &captured);
        pleb_capture_response_diag_header(response, "x-datadome", &captured);
        pleb_capture_response_diag_header(response, "x-sucuri-id", &captured);
        pleb_capture_response_diag_header(response, "x-iinfo", &captured);
        pthread_mutex_lock(&s->nav_policy_mutex);
        if (s->nav.req_has_active && s->nav.req_load_armed && !s->nav.allow_blank_reset &&
            s->browser.req_generation == cur_gen && (!has_bound || bound_gen == s->browser.req_generation) &&
            s->nav.main_frame_req_id != 0 && req_id == s->nav.main_frame_req_id &&
            !pleb_is_retired_main_req_id_locked(&s->browser, req_id)) {
            s->nav.main_diag_headers = captured;
            pleb_merge_cache_custody_locked(&s->nav.cache_custody, &hop);
            s->nav.cache_custody.seen_final = 1;
            atomic_store_explicit(&s->nav.main_response_status, status, memory_order_release);
        }
        pthread_mutex_unlock(&s->nav_policy_mutex);
    }
    return 0;
}

static int CEF_CALLBACK on_before_browse(
    cef_request_handler_t* self,
    cef_browser_t* browser,
    cef_frame_t* frame,
    cef_request_t* request,
    int user_gesture,
    int is_redirect) {
    (void)self; (void)browser; (void)user_gesture;
    if (!request) return 0;
    int is_main_frame = (frame && frame->is_main && frame->is_main(frame)) ? 1 : 0;
    uint64_t req_id = request->get_identifier ? request->get_identifier(request) : 0;
    char* url = pleb_cef_string_to_cstr(request->get_url(request));

    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->nav_policy_mutex);
    int has_active = s->nav.req_has_active;
    int armed = s->nav.req_load_armed;
    int allow_blank = s->nav.allow_blank_reset;
    unsigned long cur_gen = s->browser.req_generation;
    uint64_t active_main_req_id = s->nav.main_frame_req_id;
    int retired = (is_main_frame && req_id != 0 && pleb_is_retired_main_req_id_locked(&s->browser, req_id));
    int matches_active = (is_main_frame && pleb_url_matches_active_main_locked(&s->nav, url));
    pthread_mutex_unlock(&s->nav_policy_mutex);

    if (cur_gen == 0 && !has_active) {
        int allow_this = (is_main_frame && pleb_streq_ascii_ci(url, "about:blank"));
        free(url);
        return allow_this ? 0 : 1;
    }
    if (allow_blank) {
        int allow_this = (is_main_frame && pleb_streq_ascii_ci(url, "about:blank"));
        free(url);
        return allow_this ? 0 : 1;
    }
    if (!has_active || !armed || retired) {
        free(url);
        return 1;
    }
    if (!is_main_frame && active_main_req_id == 0) {
        free(url);
        return 1;
    }
    if (is_main_frame && !atomic_load_explicit(&s->nav.committed_main_frame, memory_order_acquire) &&
        !matches_active && (!is_redirect || active_main_req_id == 0)) {
        free(url);
        return 1;
    }

    char reason[256];
    reason[0] = '\0';
    unsigned long req_gen = 0;
    int allowed =
        pleb_url_allowed_for_active_render(url, is_main_frame, &req_gen, reason, sizeof(reason));
    if (req_gen != cur_gen) {
        free(url);
        return 1;
    }
    if (!allowed) {
        free(url);
        if (is_main_frame) {
            pleb_record_blocked_redirect(req_gen, reason);
        }
        return 1; // cancel navigation
    }
    if (is_main_frame && is_redirect && url && url[0]) {
        pthread_mutex_lock(&s->nav_policy_mutex);
        if (s->nav.req_has_active && s->nav.req_load_armed && !s->nav.allow_blank_reset &&
            req_gen == s->browser.req_generation && s->nav.main_frame_req_id != 0) {
            pleb_cache_custody_push_redirect(&s->nav.cache_custody, url);
        }
        pthread_mutex_unlock(&s->nav_policy_mutex);
    }
    free(url);
    return 0;
}

static void CEF_CALLBACK on_resource_load_complete(
    cef_resource_request_handler_t* self,
    cef_browser_t* browser,
    cef_frame_t* frame,
    cef_request_t* request,
    cef_response_t* response,
    cef_urlrequest_status_t status,
    int64_t received_content_length) {
    (void)browser; (void)frame;
    if (!request) return;
    unsigned long bound_gen = 0;
    if (pleb_handler_is_bound(self, &bound_gen)) {
        if (!pleb_generation_is_current(bound_gen)) {
            return;
        }
    }
    cef_resource_type_t rt = request->get_resource_type(request);
    int is_tracked = pleb_is_tracked_subresource(rt);
    uint64_t req_id = request->get_identifier ? request->get_identifier(request) : 0;

    int record_dataset = 0;
    char* url = NULL;
    char* mime = NULL;
    if (rt == RT_XHR && status == UR_SUCCESS && response) {
        int http_status = response->get_status(response);
        if (http_status >= 200 && http_status < 300) {
            char* method = pleb_cef_string_to_cstr(request->get_method(request));
            int is_get = (!method || pleb_streq_ascii_ci(method, "GET"));
            free(method);
            if (is_get) {
                mime = pleb_cef_string_to_cstr(response->get_mime_type(response));
                if (pleb_contains_ascii_ci(mime, "json")) {
                    url = response->get_url ? pleb_cef_string_to_cstr(response->get_url(response)) : NULL;
                    if (!url || !url[0]) {
                        free(url);
                        url = pleb_cef_string_to_cstr(request->get_url(request));
                    }
                    if (url && url[0]) {
                        record_dataset = 1;
                    }
                }
            }
        }
    }

    if (is_tracked || record_dataset) {
        (void)pleb_complete_tracked_subresource(
            req_id, is_tracked, record_dataset, url, mime, received_content_length);
    } else {
        free(url);
        free(mime);
    }
}

static cef_resource_request_handler_t* CEF_CALLBACK get_resource_request_handler(
    cef_request_handler_t* self,
    cef_browser_t* browser,
    cef_frame_t* frame,
    cef_request_t* request,
    int is_navigation,
    int is_download,
    const cef_string_t* request_initiator,
    int* disable_default_handling) {
    (void)self; (void)browser; (void)frame;
    (void)is_download; (void)request_initiator;
    (void)disable_default_handling;
    char* req_url = (request && request->get_url) ? pleb_cef_string_to_cstr(request->get_url(request)) : NULL;
    uint64_t req_id = (request && request->get_identifier) ? request->get_identifier(request) : 0;
    int is_blank = (req_url && pleb_streq_ascii_ci(req_url, "about:blank"));
    free(req_url);

    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->nav_policy_mutex);
    int has_active = s->nav.req_has_active;
    int armed = s->nav.req_load_armed;
    int allow_blank = s->nav.allow_blank_reset;
    unsigned long cur_gen = s->browser.req_generation;
    int retired = (is_navigation && req_id != 0 && pleb_is_retired_main_req_id_locked(&s->browser, req_id));
    pthread_mutex_unlock(&s->nav_policy_mutex);

    if (is_blank && ((cur_gen == 0 && !has_active) || allow_blank)) {
        return NULL;
    }

    unsigned long bound_gen = (has_active && armed && !allow_blank && !retired) ? cur_gen : 0ul;
    PlebRequestHandler* h = (PlebRequestHandler*)calloc(1, sizeof(*h));
    if (!h) {
        return &g_resource_request_handler;
    }
    h->handler = g_resource_request_handler;
    h->handler.base.size = sizeof(cef_resource_request_handler_t);
    h->handler.base.add_ref = pleb_req_handler_add_ref;
    h->handler.base.release = pleb_req_handler_release;
    h->handler.base.has_one_ref = pleb_req_handler_has_one;
    h->handler.base.has_at_least_one_ref = pleb_req_handler_has_any;
    atomic_store_explicit(&h->ref_count, 1, memory_order_relaxed);
    h->req_generation = bound_gen;
    return &h->handler;
}

static void CEF_CALLBACK on_render_process_terminated(
    cef_request_handler_t* self,
    cef_browser_t* browser,
    cef_termination_status_t status,
    int error_code,
    const cef_string_t* error_string) {
    (void)self;
    (void)browser;
    (void)error_string;
    fprintf(stderr,
            "pleb-renderer: render process terminated (status=%d, error_code=%d)\n",
            (int)status, error_code);
    PlebRenderSession* s = &g_session;
    s->browser.render_process_terminated = 1;
    s->browser.render_termination_status = (int)status;
    s->browser.render_termination_error = error_code;
    atomic_store_explicit(&s->nav.load_done, 1, memory_order_release);
    atomic_store_explicit(&s->nav.source_done, 1, memory_order_release);
}

static cef_request_handler_t g_request_handler;

// ── Client & native sandbox IPC ───────────────────────────────

#ifdef __linux__
static int pleb_read_pid_status_int(int pid, const char* key, int* out_val) {
    *out_val = -1;
    char path[128];
    if (pid <= 0) {
        snprintf(path, sizeof(path), "/proc/self/status");
    } else {
        snprintf(path, sizeof(path), "/proc/%d/status", pid);
    }
    FILE* f = fopen(path, "r");
    if (!f) return 0;
    size_t klen = strlen(key);
    char line[256];
    int found = 0;
    while (fgets(line, sizeof(line), f)) {
        if (strncmp(line, key, klen) == 0 && line[klen] == ':') {
            char* p = line + klen + 1;
            while (*p == ' ' || *p == '\t') p++;
            *out_val = atoi(p);
            found = 1;
            break;
        }
    }
    fclose(f);
    return found;
}

static int pleb_read_pid_last_nspid(int pid, int* out_inner_pid) {
    *out_inner_pid = -1;
    char path[128];
    snprintf(path, sizeof(path), "/proc/%d/status", pid);
    FILE* f = fopen(path, "r");
    if (!f) return 0;
    char line[256];
    int found = 0;
    while (fgets(line, sizeof(line), f)) {
        if (strncmp(line, "NSpid:", 6) == 0) {
            char* p = line + 6;
            int last = -1;
            while (*p) {
                while (*p == ' ' || *p == '\t') p++;
                if (!isdigit((unsigned char)*p)) break;
                last = (int)strtol(p, &p, 10);
                found = 1;
            }
            if (found) *out_inner_pid = last;
            break;
        }
    }
    fclose(f);
    return found;
}

static void pleb_read_pid_ns_id(int pid, const char* ns_name, char* buf, size_t cap) {
    char path[128];
    if (pid <= 0) {
        snprintf(path, sizeof(path), "/proc/self/ns/%s", ns_name);
    } else {
        snprintf(path, sizeof(path), "/proc/%d/ns/%s", pid, ns_name);
    }
    ssize_t n = readlink(path, buf, cap - 1);
    if (n <= 0) {
        snprintf(buf, cap, "unreadable");
    } else {
        buf[n] = '\0';
    }
}

static int pleb_is_descendant_of(int candidate_pid, int ancestor_pid) {
    int cur = candidate_pid;
    for (int depth = 0; depth < 8 && cur > 1; depth++) {
        int ppid = -1;
        if (!pleb_read_pid_status_int(cur, "PPid", &ppid) || ppid <= 1) {
            return 0;
        }
        if (ppid == ancestor_pid) {
            return 1;
        }
        cur = ppid;
    }
    return 0;
}

static int pleb_cmdline_is_renderer(int pid) {
    char path[128];
    snprintf(path, sizeof(path), "/proc/%d/cmdline", pid);
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    char buf[4096];
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) return 0;
    // Chromium's Linux zygote rewrites /proc/<pid>/cmdline with spaces between
    // switches rather than NUL separators; split on both NUL and ASCII space.
    buf[n] = '\0';
    ssize_t pos = 0;
    while (pos < n) {
        while (pos < n && (buf[pos] == '\0' || buf[pos] == ' ')) pos++;
        ssize_t start = pos;
        while (pos < n && buf[pos] != '\0' && buf[pos] != ' ') pos++;
        ssize_t len = pos - start;
        if (len == 15 && memcmp(buf + start, "--type=renderer", 15) == 0) {
            return 1;
        }
    }
    return 0;
}

static int pleb_verify_linux_descendant_renderers(
    int expected_inner_pid,
    char* out_summary,
    size_t out_summary_cap,
    char* out_err,
    size_t out_err_cap
) {
    int browser_pid = (int)getpid();
    int browser_seccomp = -1;
    int browser_filters = -1;
    pleb_read_pid_status_int(0, "Seccomp", &browser_seccomp);
    pleb_read_pid_status_int(0, "Seccomp_filters", &browser_filters);
    char browser_userns[64], browser_pidns[64], browser_netns[64];
    pleb_read_pid_ns_id(0, "user", browser_userns, sizeof(browser_userns));
    pleb_read_pid_ns_id(0, "pid", browser_pidns, sizeof(browser_pidns));
    pleb_read_pid_ns_id(0, "net", browser_netns, sizeof(browser_netns));

    DIR* proc_dir = opendir("/proc");
    if (!proc_dir) {
        snprintf(out_err, out_err_cap, "failed to open /proc from browser process: errno %d", errno);
        return 0;
    }

    int checked = 0;
    int matched_inner = 0;
    int last_host_pid = -1;
    int last_nnp = -1;
    int last_seccomp = -1;
    int last_filters = -1;
    int any_failed = 0;

    struct dirent* ent;
    while ((ent = readdir(proc_dir)) != NULL) {
        if (!isdigit((unsigned char)ent->d_name[0])) continue;
        char* endp = NULL;
        long parsed = strtol(ent->d_name, &endp, 10);
        if (!endp || *endp != '\0' || parsed <= 1 || parsed == browser_pid) continue;
        int pid = (int)parsed;
        if (!pleb_is_descendant_of(pid, browser_pid)) continue;
        if (!pleb_cmdline_is_renderer(pid)) continue;

        int inner_pid = -1;
        pleb_read_pid_last_nspid(pid, &inner_pid);
        int r_nnp = -1, r_seccomp = -1, r_filters = -1;
        pleb_read_pid_status_int(pid, "NoNewPrivs", &r_nnp);
        pleb_read_pid_status_int(pid, "Seccomp", &r_seccomp);
        pleb_read_pid_status_int(pid, "Seccomp_filters", &r_filters);
        char r_userns[64], r_pidns[64], r_netns[64];
        pleb_read_pid_ns_id(pid, "user", r_userns, sizeof(r_userns));
        pleb_read_pid_ns_id(pid, "pid", r_pidns, sizeof(r_pidns));
        pleb_read_pid_ns_id(pid, "net", r_netns, sizeof(r_netns));

        int seccomp_added =
            (r_seccomp == 2) &&
            ((browser_seccomp == 0) ||
             (r_filters > 0 && browser_filters >= 0 && r_filters > browser_filters));
        int ns_isolated =
            (strcmp(r_userns, "unreadable") != 0 && strcmp(r_userns, browser_userns) != 0) ||
            (strcmp(r_pidns, "unreadable") != 0 && strcmp(r_pidns, browser_pidns) != 0) ||
            (strcmp(r_netns, "unreadable") != 0 && strcmp(r_netns, browser_netns) != 0);

        checked++;
        if (inner_pid == expected_inner_pid) {
            matched_inner++;
        }
        last_host_pid = pid;
        last_nnp = r_nnp;
        last_seccomp = r_seccomp;
        last_filters = r_filters;

        if (!(r_nnp == 1 && seccomp_added && ns_isolated)) {
            any_failed = 1;
            snprintf(
                out_err,
                out_err_cap,
                "Linux renderer pid %d failed sandbox check (nnp=%d, seccomp=%d, filters=%d/%d, ns_isolated=%d)",
                pid, r_nnp, r_seccomp, r_filters, browser_filters, ns_isolated
            );
            break;
        }
    }
    closedir(proc_dir);

    if (any_failed) {
        return 0;
    }
    if (checked == 0 || matched_inner == 0) {
        snprintf(
            out_err,
            out_err_cap,
            "Linux browser process could not observe live descendant renderer matching inner pid %d (checked=%d)",
            expected_inner_pid, checked
        );
        return 0;
    }
    snprintf(
        out_summary,
        out_summary_cap,
        "host_pid=%d;renderers=%d;nnp=%d;seccomp=%d;filters=%d/%d;ns_isolated=1",
        last_host_pid, checked, last_nnp, last_seccomp, last_filters, browser_filters
    );
    return 1;
}
#endif

static int CEF_CALLBACK on_process_message_received(
    cef_client_t* self,
    cef_browser_t* browser,
    cef_frame_t* frame,
    cef_process_id_t source_process,
    cef_process_message_t* message) {
    (void)self;
    (void)browser;
    (void)frame;
    if (source_process != PID_RENDERER || !message || !message->get_name) {
        return 0;
    }

    char* msg_name = pleb_cef_string_to_cstr(message->get_name(message));
    if (!msg_name || strcmp(msg_name, "pleb.sandbox_report") != 0) {
        free(msg_name);
        return 0;
    }
    free(msg_name);

    cef_list_value_t* args = message->get_argument_list(message);
    if (!args || args->get_size(args) < 7) {
        if (args) args->base.release(&args->base);
        return 1;
    }

    char* nonce = pleb_cef_string_to_cstr(args->get_string(args, 0));
    int local_ok = args->get_int(args, 1);
    char* platform = pleb_cef_string_to_cstr(args->get_string(args, 2));
    int file_probe_blocked = args->get_int(args, 3);
    int file_probe_errno = args->get_int(args, 4);
    int renderer_pid = args->get_int(args, 5);
    char* detail = pleb_cef_string_to_cstr(args->get_string(args, 6));
    args->base.release(&args->base);

    PlebBrowserState* s = &g_session.browser;
    if (!nonce || !s->sandbox_probe_nonce[0] || strcmp(nonce, s->sandbox_probe_nonce) != 0) {
        free(nonce);
        free(platform);
        free(detail);
        return 1;
    }

    memset(&s->sandbox_status, 0, sizeof(s->sandbox_status));
    snprintf(s->sandbox_status.platform, sizeof(s->sandbox_status.platform), "%s",
             platform ? platform : "unknown");
    snprintf(s->sandbox_status.detail, sizeof(s->sandbox_status.detail),
             "pid=%d;%s", renderer_pid, detail ? detail : "");

    int verified = 0;
#ifdef __APPLE__
    if (local_ok == 1 && file_probe_blocked == 1 &&
        platform && strcmp(platform, "macos_seatbelt") == 0) {
        verified = 1;
    } else {
        snprintf(s->sandbox_status.error_kind, sizeof(s->sandbox_status.error_kind),
                 "sandbox_init_failed");
        snprintf(s->sandbox_status.error, sizeof(s->sandbox_status.error),
                 "macOS Seatbelt sandbox probe failed (local_ok=%d, file_probe_blocked=%d, errno=%d)",
                 local_ok, file_probe_blocked, file_probe_errno);
    }
#elif defined(__linux__)
    char linux_summary[256] = {};
    char linux_err[256] = {};
    int proc_ok = 0;
    if (local_ok == 1 && file_probe_blocked == 1 &&
        platform && strcmp(platform, "linux_namespace_seccomp") == 0) {
        proc_ok = pleb_verify_linux_descendant_renderers(
            renderer_pid, linux_summary, sizeof(linux_summary), linux_err, sizeof(linux_err));
    }
    if (proc_ok) {
        verified = 1;
        snprintf(s->sandbox_status.detail, sizeof(s->sandbox_status.detail),
                 "%s;%s", linux_summary, detail ? detail : "");
    } else {
        snprintf(s->sandbox_status.error_kind, sizeof(s->sandbox_status.error_kind),
                 "sandbox_init_failed");
        if (linux_err[0]) {
            snprintf(s->sandbox_status.error, sizeof(s->sandbox_status.error), "%s", linux_err);
        } else {
            snprintf(s->sandbox_status.error, sizeof(s->sandbox_status.error),
                     "Linux sandbox file probe failed (local_ok=%d, file_probe_blocked=%d, errno=%d)",
                     local_ok, file_probe_blocked, file_probe_errno);
        }
    }
#else
    (void)local_ok;
    (void)file_probe_blocked;
    (void)file_probe_errno;
    snprintf(s->sandbox_status.error_kind, sizeof(s->sandbox_status.error_kind),
             "sandbox_init_failed");
    snprintf(s->sandbox_status.error, sizeof(s->sandbox_status.error),
             "unsupported platform for CEF sandbox verification");
#endif

    s->sandbox_status.verified = verified;
    s->sandbox_report_received = 1;

    free(nonce);
    free(platform);
    free(detail);
    return 1;
}

static cef_life_span_handler_t* CEF_CALLBACK get_life_span_handler(cef_client_t* s) {
    (void)s; return &g_life_span_handler;
}
static cef_load_handler_t* CEF_CALLBACK get_load_handler(cef_client_t* s) {
    (void)s; return &g_load_handler;
}
static cef_render_handler_t* CEF_CALLBACK get_render_handler(cef_client_t* s) {
    (void)s; return &g_render_handler;
}
static cef_display_handler_t* CEF_CALLBACK get_display_handler(cef_client_t* s) {
    (void)s; return &g_display_handler;
}
static cef_request_handler_t* CEF_CALLBACK get_request_handler(cef_client_t* s) {
    (void)s; return &g_request_handler;
}

static cef_client_t g_client;

static void pleb_init_cef_handlers(void) {
    pleb_init_markers(&g_session.nav);

    init_base(&g_display_handler.base, sizeof(cef_display_handler_t));
    g_display_handler.on_console_message = on_console_message;

    init_base(&g_load_handler.base, sizeof(cef_load_handler_t));
    g_load_handler.on_loading_state_change = on_loading_state_change;
    g_load_handler.on_load_start = on_load_start;
    g_load_handler.on_load_end = on_load_end;
    g_load_handler.on_load_error = on_load_error;

    init_base(&g_render_handler.base, sizeof(cef_render_handler_t));
    g_render_handler.get_view_rect = get_view_rect;
    g_render_handler.on_paint = on_paint;
    g_render_handler.get_screen_info = get_screen_info;

    init_base(&g_life_span_handler.base, sizeof(cef_life_span_handler_t));
    g_life_span_handler.on_after_created = on_after_created;
    g_life_span_handler.do_close = do_close;
    g_life_span_handler.on_before_close = on_before_close;

    init_base(&g_resource_request_handler.base, sizeof(cef_resource_request_handler_t));
    g_resource_request_handler.on_before_resource_load = on_before_resource_load;
    g_resource_request_handler.on_resource_redirect = on_resource_redirect;
    g_resource_request_handler.on_resource_response = on_resource_response;
    g_resource_request_handler.on_resource_load_complete = on_resource_load_complete;

    init_base(&g_request_handler.base, sizeof(cef_request_handler_t));
    g_request_handler.on_before_browse = on_before_browse;
    g_request_handler.get_resource_request_handler = get_resource_request_handler;
    g_request_handler.on_render_process_terminated = on_render_process_terminated;

    init_base(&g_client.base, sizeof(cef_client_t));
    g_client.get_life_span_handler = get_life_span_handler;
    g_client.get_load_handler = get_load_handler;
    g_client.get_render_handler = get_render_handler;
    g_client.get_display_handler = get_display_handler;
    g_client.get_request_handler = get_request_handler;
    g_client.on_process_message_received = on_process_message_received;
}

// ── App & browser process handler — subprocess keyring isolation

static void pleb_append_switch_if_missing(cef_command_line_t* cmd, const char* name) {
    if (!cmd || !name || !name[0]) return;
    cef_string_t sw = {};
    cef_string_utf8_to_utf16(name, strlen(name), &sw);
    if (cmd->has_switch && cmd->append_switch && !cmd->has_switch(cmd, &sw)) {
        cmd->append_switch(cmd, &sw);
    }
    cef_string_clear(&sw);
}

static void pleb_append_switch_value_if_missing(
    cef_command_line_t* cmd, const char* name, const char* value) {
    if (!cmd || !name || !name[0] || !value) return;
    cef_string_t sw = {};
    cef_string_utf8_to_utf16(name, strlen(name), &sw);
    if (cmd->has_switch && cmd->append_switch_with_value && !cmd->has_switch(cmd, &sw)) {
        cef_string_t val = {};
        cef_string_utf8_to_utf16(value, strlen(value), &val);
        cmd->append_switch_with_value(cmd, &sw, &val);
        cef_string_clear(&val);
    }
    cef_string_clear(&sw);
}

static void pleb_append_keyring_isolation_switches(cef_command_line_t* cmd) {
    if (!cmd || !cmd->is_valid || !cmd->is_valid(cmd)) return;
#ifdef __APPLE__
    pleb_append_switch_if_missing(cmd, "use-mock-keychain");
#endif
    pleb_append_switch_value_if_missing(cmd, "password-store", "basic");
}

static int pleb_csv_contains_token(const char* csv, const char* token, size_t token_len) {
    if (!csv || !token || token_len == 0) return 0;
    const char* p = csv;
    while (*p) {
        while (*p == ',' || *p == ' ' || *p == '\t') p++;
        const char* start = p;
        while (*p && *p != ',') p++;
        const char* end = p;
        while (end > start && (end[-1] == ' ' || end[-1] == '\t')) end--;
        if ((size_t)(end - start) == token_len && memcmp(start, token, token_len) == 0) {
            return 1;
        }
        if (*p == ',') p++;
    }
    return 0;
}

// Merge comma-separated feature tokens into an existing Chromium switch without
// clobbering features CEF itself injected before on_before_command_line_processing.
static void pleb_merge_csv_switch(
    cef_command_line_t* cmd, const char* name, const char* additions) {
    if (!cmd || !cmd->is_valid || !cmd->is_valid(cmd) || !name || !name[0] || !additions || !additions[0]) {
        return;
    }
    if (!cmd->append_switch_with_value) return;

    cef_string_t sw = {};
    cef_string_utf8_to_utf16(name, strlen(name), &sw);

    char* existing_utf8 = NULL;
    if (cmd->get_switch_value) {
        cef_string_userfree_t existing = cmd->get_switch_value(cmd, &sw);
        if (existing) {
            if (existing->str && existing->length > 0) {
                cef_string_utf8_t u8 = {};
                if (cef_string_utf16_to_utf8(existing->str, existing->length, &u8) && u8.str) {
                    existing_utf8 = strdup(u8.str);
                }
                cef_string_utf8_clear(&u8);
            }
            cef_string_userfree_free(existing);
        }
    }

    size_t cap = (existing_utf8 ? strlen(existing_utf8) : 0) + strlen(additions) + 16;
    char* merged = (char*)malloc(cap);
    if (!merged) {
        free(existing_utf8);
        cef_string_clear(&sw);
        return;
    }
    if (existing_utf8 && existing_utf8[0]) {
        strcpy(merged, existing_utf8);
    } else {
        merged[0] = '\0';
    }

    const char* p = additions;
    while (*p) {
        while (*p == ',' || *p == ' ' || *p == '\t') p++;
        const char* start = p;
        while (*p && *p != ',') p++;
        const char* end = p;
        while (end > start && (end[-1] == ' ' || end[-1] == '\t')) end--;
        size_t tok_len = (size_t)(end - start);
        if (tok_len > 0 && !pleb_csv_contains_token(merged, start, tok_len)) {
            size_t cur_len = strlen(merged);
            if (cur_len > 0 && merged[cur_len - 1] != ',') {
                merged[cur_len++] = ',';
            }
            memcpy(merged + cur_len, start, tok_len);
            merged[cur_len + tok_len] = '\0';
        }
        if (*p == ',') p++;
    }

    if (cmd->remove_switch) {
        cmd->remove_switch(cmd, &sw);
    }
    cef_string_t val = {};
    cef_string_utf8_to_utf16(merged, strlen(merged), &val);
    cmd->append_switch_with_value(cmd, &sw, &val);
    cef_string_clear(&val);
    free(merged);
    free(existing_utf8);
    cef_string_clear(&sw);
}

static void pleb_append_egress_and_cache_switches(cef_command_line_t* cmd) {
    if (!cmd || !cmd->is_valid || !cmd->is_valid(cmd)) return;
    // Suppress Chromium browser-process background networking, component updater
    // downloads, network-time pings, and desktop discovery services so optional CEF
    // aligns with pleb's zero-phone-home egress contract.
    pleb_append_switch_if_missing(cmd, "disable-component-update");
    pleb_append_switch_if_missing(cmd, "disable-background-networking");
    pleb_append_switch_if_missing(cmd, "disable-sync");
    pleb_append_switch_if_missing(cmd, "disable-signin-promo");
    pleb_append_switch_if_missing(cmd, "disable-domain-reliability");
    pleb_append_switch_if_missing(cmd, "disable-default-apps");
    pleb_append_switch_if_missing(cmd, "metrics-recording-only");
    pleb_append_switch_if_missing(cmd, "no-first-run");
    pleb_append_switch_if_missing(cmd, "no-default-browser-check");
    // Point internal Chromium Component Updater and GAIA endpoints at blocked port 0
    // (rejected locally via net::ERR_UNSAFE_PORT before any DNS or socket syscall)
    // so unconditionally registered Chromium 154 services (OptimizationGuideModelsManifest
    // and GaiaCookieManagerService::ListAccounts) cannot phone home without affecting
    // user-requested page navigations to google.com or googleapis.com.
    pleb_append_switch_value_if_missing(
        cmd,
        "component-updater",
        "disable-background-downloads,disable-pings,url-source=http://127.0.0.1:0");
    pleb_append_switch_value_if_missing(cmd, "gaia-url", "http://127.0.0.1:0");
    // Bound Chromium's HTTP/code disk cache sizing (positive clamped ceiling; 0 selects default).
    char disk_cache_buf[32];
    snprintf(disk_cache_buf, sizeof(disk_cache_buf), "%llu",
             (unsigned long long)g_disk_cache_size_bytes);
    if (cmd->remove_switch) {
        cef_string_t dc_sw = {};
        cef_string_utf8_to_utf16("disk-cache-size", 15, &dc_sw);
        cmd->remove_switch(cmd, &dc_sw);
        cef_string_clear(&dc_sw);
    }
    pleb_append_switch_value_if_missing(cmd, "disk-cache-size", disk_cache_buf);

    const char* disabled_features =
#ifdef __APPLE__
        "MacAppCodeSignClone,"
#endif
        "NetworkTimeServiceQuerying,"
        "NetworkQualityEstimator,"
        "OptimizationGuideModelExecution,"
        "OptimizationHints,"
        "OptimizationHintsFetching,"
        "OptimizationTargetPrediction,"
        "PreconnectToSearch,"
        "LoadingPredictorUseOptimizationGuide,"
        "NavigationPredictor,"
        "AccountConsistency,"
        "AutofillServerCommunication,"
        "MediaRouter,"
        "Translate,"
        "AimEnabled";
    pleb_merge_csv_switch(cmd, "disable-features", disabled_features);
}

static void pleb_set_pref_value(
    cef_preference_manager_t* mgr, const char* name, cef_value_t* value, const char* kind) {
    if (!mgr || !name || !name[0] || !mgr->can_set_preference || !mgr->set_preference) {
        if (value) value->base.release(&value->base);
        return;
    }
    cef_string_t pref_name = {};
    cef_string_utf8_to_utf16(name, strlen(name), &pref_name);
    if (!mgr->can_set_preference(mgr, &pref_name)) {
        fprintf(stderr, "pleb-renderer: warning: Chromium preference '%s' is unavailable or read-only\n", name);
        if (value) value->base.release(&value->base);
        cef_string_clear(&pref_name);
        return;
    }
    if (!value) {
        fprintf(stderr, "pleb-renderer: warning: failed to encode %s preference '%s'\n", kind, name);
        cef_string_clear(&pref_name);
        return;
    }
    cef_string_t err = {};
    // set_preference takes ownership of `value` per CEF C API refcounting rules.
    if (!mgr->set_preference(mgr, &pref_name, value, &err)) {
        char* err_cstr = pleb_cef_string_ref_to_cstr(&err);
        fprintf(stderr, "pleb-renderer: warning: failed to set preference '%s': %s\n",
                name, err_cstr ? err_cstr : "unknown error");
        free(err_cstr);
    }
    cef_string_clear(&err);
    cef_string_clear(&pref_name);
}

static void pleb_set_bool_pref(cef_preference_manager_t* mgr, const char* name, int val) {
    cef_value_t* value = cef_value_create();
    if (value && !value->set_bool(value, val)) {
        value->base.release(&value->base);
        value = NULL;
    }
    pleb_set_pref_value(mgr, name, value, "bool");
}

static void pleb_set_int_pref(cef_preference_manager_t* mgr, const char* name, int val) {
    cef_value_t* value = cef_value_create();
    if (value && !value->set_int(value, val)) {
        value->base.release(&value->base);
        value = NULL;
    }
    pleb_set_pref_value(mgr, name, value, "int");
}

static void CEF_CALLBACK on_context_initialized(cef_browser_process_handler_t* self) {
    (void)self;
    cef_preference_manager_t* global_prefs = cef_preference_manager_get_global();
    if (global_prefs) {
        pleb_set_bool_pref(global_prefs, "component_updates.component_updates_enabled", 0);
        global_prefs->base.release(&global_prefs->base);
    }
    cef_request_context_t* req_ctx = cef_request_context_get_global_context();
    if (req_ctx) {
        cef_preference_manager_t* ctx_prefs = &req_ctx->base;
        // 2 == NETWORK_PREDICTION_NEVER (disables background search/DNS preconnects).
        pleb_set_int_pref(ctx_prefs, "net.network_prediction_options", 2);
        pleb_set_bool_pref(ctx_prefs, "signin.allowed", 0);
        pleb_set_bool_pref(ctx_prefs, "signin.allowed_on_next_startup", 0);
        req_ctx->base.base.release(&req_ctx->base.base);
    }
}

static void CEF_CALLBACK on_before_child_process_launch(
    cef_browser_process_handler_t* self,
    cef_command_line_t* command_line) {
    (void)self;
    pleb_append_keyring_isolation_switches(command_line);
}

static cef_browser_process_handler_t g_browser_process_handler;

static void CEF_CALLBACK on_before_command_line_processing(
    cef_app_t* self,
    const cef_string_t* process_type,
    cef_command_line_t* command_line) {
    (void)self;
    if (!process_type || process_type->length == 0) {
        pleb_append_keyring_isolation_switches(command_line);
        pleb_append_egress_and_cache_switches(command_line);
    }
}

static cef_browser_process_handler_t* CEF_CALLBACK get_browser_process_handler(
    cef_app_t* self) {
    (void)self;
    return &g_browser_process_handler;
}

static cef_app_t g_app;

static void pleb_init_cef_app(void) {
    init_base(&g_browser_process_handler.base, sizeof(cef_browser_process_handler_t));
    g_browser_process_handler.on_context_initialized = on_context_initialized;
    g_browser_process_handler.on_before_child_process_launch = on_before_child_process_launch;

    init_base(&g_app.base, sizeof(cef_app_t));
    g_app.on_before_command_line_processing = on_before_command_line_processing;
    g_app.get_browser_process_handler = get_browser_process_handler;
}

// ── Render a URL with v6-meta response ────────────────────────

// With `parsed_only`, a document whose parser is still blocked dumps as empty.
static void force_dump_dom(int parsed_only) {
    PlebNavigationState* s = &g_session.nav;
    char* dump_js = pleb_asprintf(
        "(function(){"
        "var h=(document.documentElement&&!(%d&&document.readyState==='loading')"
        "?document.documentElement.outerHTML:'');"
        "if(h.length>%u){console.log('%s');return;}"
        "console.log('%s'+h);"
        "})();",
        parsed_only,
        PLEB_MAX_HTML_BYTES,
        s->too_large_marker,
        s->marker
    );
    if (!dump_js) return;
    execute_js_on_main_frame(dump_js);
    free(dump_js);

    for (int i = 0; i < 100 && !atomic_load_explicit(&s->source_done, memory_order_acquire) &&
                    !pleb_parent_is_dead();
         i++) {
        cef_do_message_loop_work();
        usleep(10000);
    }
}

static char* copy_main_frame_url(void) {
    cef_browser_t* browser = g_session.browser.handle;
    if (!browser) return NULL;
    cef_frame_t* frame = browser->get_main_frame(browser);
    if (!frame) return NULL;

    char* result = pleb_cef_string_to_cstr(frame->get_url(frame));
    frame->base.release(&frame->base);
    return result;
}

typedef struct {
    char* data;
    size_t len;
    size_t cap;
} PlebStrBuf;

static int pleb_buf_append(PlebStrBuf* b, const char* s, size_t n) {
    if (n == 0) return 0;
    if (b->len + n + 1 > b->cap) {
        size_t next_cap = b->cap ? b->cap * 2 : 512;
        while (next_cap < b->len + n + 1) next_cap *= 2;
        char* grown = (char*)realloc(b->data, next_cap);
        if (!grown) return -1;
        b->data = grown;
        b->cap = next_cap;
    }
    memcpy(b->data + b->len, s, n);
    b->len += n;
    b->data[b->len] = '\0';
    return 0;
}

static int pleb_buf_append_cstr(PlebStrBuf* b, const char* s) {
    return s ? pleb_buf_append(b, s, strlen(s)) : 0;
}

static int pleb_buf_append_json_str(PlebStrBuf* b, const char* s) {
    if (!s) return pleb_buf_append_cstr(b, "null");
    if (pleb_buf_append(b, "\"", 1) != 0) return -1;
    for (const unsigned char* p = (const unsigned char*)s; *p; p++) {
        unsigned char c = *p;
        char esc[8];
        const char* rep = NULL;
        size_t rlen = 0;
        switch (c) {
            case '"': rep = "\\\""; rlen = 2; break;
            case '\\': rep = "\\\\"; rlen = 2; break;
            case '\b': rep = "\\b"; rlen = 2; break;
            case '\f': rep = "\\f"; rlen = 2; break;
            case '\n': rep = "\\n"; rlen = 2; break;
            case '\r': rep = "\\r"; rlen = 2; break;
            case '\t': rep = "\\t"; rlen = 2; break;
            default:
                if (c < 0x20) {
                    snprintf(esc, sizeof(esc), "\\u%04x", c);
                    rep = esc;
                    rlen = 6;
                } else {
                    char ch = (char)c;
                    if (pleb_buf_append(b, &ch, 1) != 0) return -1;
                    continue;
                }
        }
        if (pleb_buf_append(b, rep, rlen) != 0) return -1;
    }
    return pleb_buf_append(b, "\"", 1);
}

static char* pleb_build_combined_meta_json(size_t* out_len) {
    PlebRenderSession* s = &g_session;
    *out_len = 0;
    pthread_mutex_lock(&s->dataset_mutex);
    size_t ds_count = s->nav.dataset_count;
    int has_reveal_meta = (s->nav.reveal_meta && s->nav.reveal_meta_len >= 2
        && s->nav.reveal_meta[0] == '{' && s->nav.reveal_meta[s->nav.reveal_meta_len - 1] == '}');
    if (!has_reveal_meta && ds_count == 0) {
        pthread_mutex_unlock(&s->dataset_mutex);
        return NULL;
    }

    PlebStrBuf sb = {NULL, 0, 0};
    if (has_reveal_meta) {
        if (pleb_buf_append(&sb, s->nav.reveal_meta, s->nav.reveal_meta_len - 1) != 0) {
            pthread_mutex_unlock(&s->dataset_mutex);
            free(sb.data);
            return NULL;
        }
    } else {
        if (pleb_buf_append_cstr(&sb, "{") != 0) {
            pthread_mutex_unlock(&s->dataset_mutex);
            free(sb.data);
            return NULL;
        }
    }

    if (ds_count > 0) {
        if (has_reveal_meta) {
            if (pleb_buf_append_cstr(&sb, ",") != 0) {
                pthread_mutex_unlock(&s->dataset_mutex);
                free(sb.data);
                return NULL;
            }
        }
        if (pleb_buf_append_cstr(&sb, "\"datasets\":[") != 0) {
            pthread_mutex_unlock(&s->dataset_mutex);
            free(sb.data);
            return NULL;
        }
        for (size_t i = 0; i < ds_count; i++) {
            if (i > 0 && pleb_buf_append_cstr(&sb, ",") != 0) {
                pthread_mutex_unlock(&s->dataset_mutex);
                free(sb.data);
                return NULL;
            }
            if (pleb_buf_append_cstr(&sb, "{\"url\":") != 0
                || pleb_buf_append_json_str(&sb, s->nav.datasets[i].url) != 0
                || pleb_buf_append_cstr(&sb, ",\"mime_type\":") != 0
                || pleb_buf_append_json_str(&sb, s->nav.datasets[i].mime_type) != 0) {
                pthread_mutex_unlock(&s->dataset_mutex);
                free(sb.data);
                return NULL;
            }
            if (s->nav.datasets[i].has_byte_count) {
                char num_buf[48];
                snprintf(num_buf, sizeof(num_buf), ",\"byte_count\":%zu", s->nav.datasets[i].byte_count);
                if (pleb_buf_append_cstr(&sb, num_buf) != 0) {
                    pthread_mutex_unlock(&s->dataset_mutex);
                    free(sb.data);
                    return NULL;
                }
            }
            if (pleb_buf_append_cstr(&sb, "}") != 0) {
                pthread_mutex_unlock(&s->dataset_mutex);
                free(sb.data);
                return NULL;
            }
        }
        if (pleb_buf_append_cstr(&sb, "]") != 0) {
            pthread_mutex_unlock(&s->dataset_mutex);
            free(sb.data);
            return NULL;
        }
    }
    pthread_mutex_unlock(&s->dataset_mutex);

    if (pleb_buf_append_cstr(&sb, "}") != 0 || sb.len > PLEB_MAX_REVEAL_META_BYTES) {
        free(sb.data);
        return NULL;
    }
    *out_len = sb.len;
    return sb.data;
}

// Going from one #fragment of a page to another loads nothing. Whether two spellings name the same
// page is Chromium's call, so any fragment counts.
static int pleb_may_stay_in_document(const char* current_url, const char* next_url) {
    if (!current_url || !current_url[0] || strcmp(current_url, "about:blank") == 0) return 0;
    return strchr(current_url, '#') || strchr(next_url, '#');
}

// Ends a load that the previous request gave up on, disarming callbacks before pumping
// so late events from the aborted load are not accepted as the next page's.
static void pleb_stop_previous_load(void) {
    PlebRenderSession* s = &g_session;
    pthread_mutex_lock(&s->nav_policy_mutex);
    s->nav.req_load_armed = 0;
    pthread_mutex_unlock(&s->nav_policy_mutex);
    if (!s->browser.handle || !s->browser.handle->is_loading(s->browser.handle)) return;
    s->browser.handle->stop_load(s->browser.handle);
    for (int i = 0; i < 50 && s->browser.handle && s->browser.handle->is_loading(s->browser.handle) && !pleb_parent_is_dead(); i++) {
        cef_do_message_loop_work();
        usleep(10000);
    }
}

static void render_url_v6(const PlebRenderRequest* req) {
    PlebRenderSession* s = &g_session;
    const int64_t started_ms = pleb_monotonic_ms();
    pleb_stop_previous_load();
    if (!s->browser.handle) {
        pleb_render_session_reset(s);
        pleb_write_response(stdout, 0, req->url, NULL, 0, NULL, 0, "browser unavailable", "network");
        return;
    }

    pleb_render_session_reset(s);
    pleb_init_markers(&s->nav);
    char* saved_final_url = NULL;

    char origin_err[256];
    origin_err[0] = '\0';
    if (!pleb_set_active_request_origin(req->url, origin_err, sizeof(origin_err))) {
        pleb_write_response(stdout, 0, req->url, NULL, 0, NULL, 0, origin_err, "redirect_blocked");
        goto cleanup;
    }

    cef_frame_t* frame = s->browser.handle->get_main_frame(s->browser.handle);
    if (!frame) {
        pleb_write_response(stdout, 0, req->url, NULL, 0, NULL, 0, "main frame unavailable", "network");
        goto cleanup;
    }

    int has_selector = (req->wait_for_selector && req->wait_for_selector[0]) ? 1 : 0;
    int has_reveal = ((req->reveal && strcmp(req->reveal, "none") != 0) || req->scroll > 0) ? 1 : 0;
    int total_cap = 0, post_load_cap = 0, js_cap = 0;
    pleb_clamp_timeouts(req->timeout_ms, has_selector, has_reveal, &total_cap, &post_load_cap, &js_cap);

    char* current_url = copy_main_frame_url();
    const int needs_blank_reset = pleb_may_stay_in_document(current_url, req->url);
    free(current_url);
    if (needs_blank_reset) {
        pthread_mutex_lock(&s->nav_policy_mutex);
        s->nav.allow_blank_reset = 1;
        pthread_mutex_unlock(&s->nav_policy_mutex);
        cef_string_t blank_url = {};
        cef_string_utf8_to_utf16("about:blank", 11, &blank_url);
        frame->load_url(frame, &blank_url);
        cef_string_clear(&blank_url);
        // The old page may take its time to unload. Loading on top of an unfinished reset would
        // take the blank page for the result.
        int is_blank = 0;
        while (!is_blank && pleb_monotonic_ms() - started_ms < total_cap / 2 && !pleb_parent_is_dead()) {
            cef_do_message_loop_work();
            usleep(10000);
            if (atomic_load_explicit(&s->nav.load_done, memory_order_acquire)) {
                char* url = copy_main_frame_url();
                is_blank = url && strcmp(url, "about:blank") == 0;
                free(url);
            }
        }
        pthread_mutex_lock(&s->nav_policy_mutex);
        s->nav.allow_blank_reset = 0;
        pthread_mutex_unlock(&s->nav_policy_mutex);
        frame->base.release(&frame->base);
        if (pleb_parent_is_dead()) {
            goto cleanup;
        }
        if (!is_blank) {
            pleb_write_response_ext(stdout, 0, req->url, NULL, 0, NULL, 0,
                                    "timed out leaving the previous page", "timeout", 1);
            s->browser.render_process_terminated = 1;
            goto cleanup;
        }
        // The reset replaced the main frame: loading through the old handle does nothing.
        frame = s->browser.handle ? s->browser.handle->get_main_frame(s->browser.handle) : NULL;
        if (!frame) {
            pleb_write_response(stdout, 0, req->url, NULL, 0, NULL, 0, "main frame unavailable", "network");
            goto cleanup;
        }
    }

    if (pleb_parent_is_dead()) {
        frame->base.release(&frame->base);
        goto cleanup;
    }

    cef_string_t cef_url = {};
    if (!pleb_prepare_main_frame_load(req->url, &cef_url)) {
        cef_string_clear(&cef_url);
        frame->base.release(&frame->base);
        pleb_write_response(stdout, 0, req->url, NULL, 0, NULL, 0,
                            "cannot bind CEF navigation to the requested URL", "redirect_blocked");
        goto cleanup;
    }
    frame->load_url(frame, &cef_url);
    cef_string_clear(&cef_url);
    frame->base.release(&frame->base);

    // Limits follow the clock: counting sleeps drifts past the parent's deadline, and the parent
    // then kills the browser.
    int64_t last_tick_ms = pleb_monotonic_ms();
    int64_t post_load_ms = 0;
    const int tick_ms = 25;
    int poll_injected = 0;
    int last_nav = s->nav.nav_count;
    int last_pushed_inflight = -1;
    int timed_out_uncommitted = 0;
    int timed_out_parsing = 0;

    while (!atomic_load_explicit(&s->nav.source_done, memory_order_acquire) && !pleb_parent_is_dead()) {
        if (pleb_check_blocked_redirect(NULL, 0)) {
            break;
        }
        cef_do_message_loop_work();
        if (pleb_parent_is_dead()) {
            break;
        }
        usleep(tick_ms * 1000);
        if (pleb_parent_is_dead()) {
            break;
        }
        const int64_t now_ms = pleb_monotonic_ms();
        const int64_t elapsed_ms = now_ms - last_tick_ms;
        last_tick_ms = now_ms;

        if (s->nav.nav_count != last_nav) {
            if (s->nav.reveal_started) {
                saved_final_url = s->nav.pre_reveal_url ? s->nav.pre_reveal_url : copy_main_frame_url();
                s->nav.pre_reveal_url = NULL;
                if (s->browser.handle && s->browser.handle->stop_load) {
                    s->browser.handle->stop_load(s->browser.handle);
                }
                free(s->nav.html);
                s->nav.html = s->nav.pre_reveal_html;
                s->nav.html_len = s->nav.pre_reveal_html_len;
                s->nav.pre_reveal_html = NULL;
                s->nav.pre_reveal_html_len = 0;
                free(s->nav.reveal_meta);
                s->nav.reveal_meta = pleb_strdup("{\"revealed_panels\":[],\"reveal_warning\":\"aborted --reveal because a control triggered page navigation\"}");
                s->nav.reveal_meta_len = s->nav.reveal_meta ? strlen(s->nav.reveal_meta) : 0;
                atomic_store_explicit(&s->nav.source_done, 1, memory_order_release);
                s->nav.load_error = 0;
                break;
            }
            last_nav = s->nav.nav_count;
            post_load_ms = 0;
            poll_injected = 0;
            last_pushed_inflight = -1;
        }

        if (now_ms - started_ms >= total_cap) {
            int committed_now =
                atomic_load_explicit(&s->nav.committed_main_frame, memory_order_acquire);
            if (committed_now && !atomic_load_explicit(&s->nav.source_done, memory_order_acquire)) {
                const int still_loading = !atomic_load_explicit(&s->nav.load_done, memory_order_acquire);
                force_dump_dom(still_loading);
                if (still_loading && atomic_load_explicit(&s->nav.source_done, memory_order_acquire) && s->nav.html_len == 0 &&
                    !atomic_load_explicit(&s->nav.html_too_large, memory_order_acquire)) {
                    timed_out_parsing = 1;
                } else if (still_loading && atomic_load_explicit(&s->nav.source_done, memory_order_acquire) && !s->nav.reveal_meta) {
                    const int wants_reveal = req->reveal && strcmp(req->reveal, "none") != 0;
                    s->nav.reveal_meta = pleb_asprintf(
                        "{\"revealed_panels\":[],\"still_loading\":true,\"reveal_capped\":true,\"reveal_warning\":\"page was still "
                        "loading at the time limit; some content may be missing%s%s%s\"}",
                        has_selector ? "; --wait-for-selector was not checked" : "",
                        wants_reveal ? "; --reveal did not run" : "",
                        req->scroll > 0 ? "; --scroll did not run" : ""
                    );
                    s->nav.reveal_meta_len = s->nav.reveal_meta ? strlen(s->nav.reveal_meta) : 0;
                }
            } else if (!committed_now) {
                timed_out_uncommitted = 1;
            }
            break;
        }

        if (atomic_load_explicit(&s->nav.load_done, memory_order_acquire) && s->nav.load_error == 0) {
            int committed_now =
                atomic_load_explicit(&s->nav.committed_main_frame, memory_order_acquire);
            post_load_ms += elapsed_ms;

            if (committed_now) {
                int cur_inflight =
                    pleb_count_effective_inflight(s, now_ms, post_load_ms, !has_reveal);
                if (cur_inflight != last_pushed_inflight && s->browser.handle) {
                    char sync_js[64];
                    snprintf(sync_js, sizeof(sync_js), "window.__plebInflight=%d;", cur_inflight);
                    execute_js_on_main_frame(sync_js);
                    last_pushed_inflight = cur_inflight;
                }

                if (!poll_injected && s->browser.handle) {
                    int reveal_budget = (post_load_cap > js_cap) ? (post_load_cap - js_cap) : (post_load_cap / 2);
                    char* poller_js = pleb_build_poller_js_ext(
                        req->wait_for_selector,
                        s->nav.marker,
                        s->nav.sel_err_prefix,
                        s->nav.meta_marker,
                        s->nav.pre_reveal_marker,
                        s->nav.too_large_marker,
                        req->reveal,
                        req->scroll,
                        js_cap,
                        reveal_budget
                    );
                    if (poller_js) {
                        execute_js_on_main_frame(poller_js);
                        free(poller_js);
                    }
                    poll_injected = 1;
                }
            }

            if (post_load_ms >= post_load_cap &&
                !atomic_load_explicit(&s->nav.source_done, memory_order_acquire)) {
                if (committed_now) {
                    force_dump_dom(0);
                } else {
                    timed_out_uncommitted = 1;
                }
                break;
            }
        }
    }

    if (pleb_parent_is_dead()) {
        if (s->browser.handle && s->browser.handle->stop_load) {
            s->browser.handle->stop_load(s->browser.handle);
        }
        goto cleanup;
    }

    if (s->browser.render_process_terminated) {
        char err_msg[128];
        snprintf(err_msg, sizeof(err_msg),
                 "render process terminated (status=%d, error_code=%d)",
                 s->browser.render_termination_status, s->browser.render_termination_error);
        pleb_write_response_ext(stdout, 0, req->url, NULL, 0, NULL, 0, err_msg, "load_error", 1);
        goto cleanup;
    }

    char blocked_reason[256];
    blocked_reason[0] = '\0';
    if (pleb_check_blocked_redirect(blocked_reason, sizeof(blocked_reason))) {
        if (s->browser.handle && s->browser.handle->stop_load) {
            s->browser.handle->stop_load(s->browser.handle);
        }
        pleb_write_response(stdout, 0, req->url, NULL, 0, NULL, 0, blocked_reason, "redirect_blocked");
        goto cleanup;
    }

    if (s->nav.load_error != 0) {
        char err_msg[96];
        snprintf(err_msg, sizeof(err_msg), "load error %d", s->nav.load_error);
        pleb_write_response(stdout, 0, req->url, NULL, 0, NULL, 0, err_msg,
                            pleb_is_cert_load_error(s->nav.load_error) ? "tls_certificate"
                                                                       : "load_error");
        goto cleanup;
    }

    if (s->nav.selector_error && s->nav.selector_error[0]) {
        char* err_msg = pleb_asprintf("invalid selector: %s", s->nav.selector_error);
        pleb_write_response(stdout, s->nav.status_code, req->url, NULL, 0, NULL, 0,
                            err_msg ? err_msg : "invalid selector", "invalid_selector");
        free(err_msg);
        goto cleanup;
    }

    if (timed_out_uncommitted || timed_out_parsing ||
        !atomic_load_explicit(&s->nav.source_done, memory_order_acquire)) {
        const char* msg = timed_out_uncommitted ? "timed out before main frame commit"
            : timed_out_parsing ? "timed out before the page was parsed (slow response or blocking script)"
            : "timed out capturing rendered DOM";
        // A page process stuck in a script runs no dump, and shows no later page whose response
        // has arrived: report it, then exit so that the next render starts afresh. Chromium also
        // holds back a response whose type it cannot tell yet, so ask the current page first.
        if (timed_out_uncommitted &&
            atomic_load_explicit(&s->nav.main_response_status, memory_order_acquire) != 0) {
            force_dump_dom(0);
        } else if (timed_out_uncommitted) {
            atomic_store_explicit(&s->nav.source_done, 1, memory_order_release);
        }
        const int unresponsive = !atomic_load_explicit(&s->nav.source_done, memory_order_acquire);
        pleb_write_response_ext(
            stdout, s->nav.status_code, req->url, NULL, 0, NULL, 0, msg, "timeout", unresponsive);
        if (unresponsive) s->browser.render_process_terminated = 1;
        goto cleanup;
    }

    {
        PlebDiagnosticHeaders diag_snapshot = {};
        PlebCacheCustody custody_snapshot = {};
        pthread_mutex_lock(&s->nav_policy_mutex);
        diag_snapshot = s->nav.main_diag_headers;
        pleb_snapshot_cache_custody_locked(&s->nav.cache_custody, &custody_snapshot);
        pthread_mutex_unlock(&s->nav_policy_mutex);
        char* final_url = saved_final_url ? saved_final_url : copy_main_frame_url();
        saved_final_url = NULL;
        const char* out_url = (final_url && final_url[0]) ? final_url : req->url;
        if (strlen(out_url) > PLEB_MAX_FINAL_URL_BYTES) {
            out_url = req->url;
        }
        if (atomic_load_explicit(&s->nav.html_too_large, memory_order_acquire) ||
            s->nav.html_len > PLEB_MAX_HTML_BYTES) {
            free(final_url);
            pleb_cache_custody_clear(&custody_snapshot);
            pleb_write_response_full(
                stdout,
                s->nav.status_code,
                req->url,
                NULL,
                0,
                NULL,
                0,
                "rendered HTML exceeded 64 MiB limit",
                "response_too_large",
                0,
                &diag_snapshot
            );
            goto cleanup;
        }
        size_t meta_len = 0;
        char* meta_json = pleb_build_combined_meta_json(&meta_len);
        pleb_write_response_with_custody(
            stdout,
            s->nav.status_code,
            out_url,
            s->nav.html,
            s->nav.html_len,
            meta_json,
            meta_len,
            NULL,
            NULL,
            0,
            &diag_snapshot,
            &custody_snapshot
        );
        pleb_cache_custody_clear(&custody_snapshot);
        free(meta_json);
        free(final_url);
    }

cleanup:
    free(saved_final_url);
    pleb_render_session_reset(s);
}

static void pleb_generate_probe_nonce(char* out, size_t out_cap) {
    unsigned char buf[12];
    FILE* f = fopen("/dev/urandom", "r");
    if (f && fread(buf, 1, sizeof(buf), f) == sizeof(buf) && out_cap >= 25) {
        for (int i = 0; i < 12; i++) {
            snprintf(out + i * 2, 3, "%02x", buf[i]);
        }
        out[24] = '\0';
        fclose(f);
        return;
    }
    if (f) fclose(f);
    snprintf(out, out_cap, "p%d_%ld", (int)getpid(), (long)time(NULL));
}

static int pleb_ensure_dir_recursive(const char* dir_path) {
    if (!dir_path || !dir_path[0]) return -1;
    char tmp[4096];
    snprintf(tmp, sizeof(tmp), "%s", dir_path);
    size_t len = strlen(tmp);
    while (len > 1 && tmp[len - 1] == '/') {
        tmp[--len] = '\0';
    }
    for (char* p = tmp + 1; *p; p++) {
        if (*p == '/') {
            *p = '\0';
            if (mkdir(tmp, 0700) != 0 && errno != EEXIST) {
                return -1;
            }
            *p = '/';
        }
    }
    if (mkdir(tmp, 0700) != 0 && errno != EEXIST) {
        return -1;
    }
    return 0;
}

__attribute__((unused)) static int pleb_verify_initial_sandbox(
    const char* cache_dir,
    int timeout_ms,
    PlebSandboxStatus* out
) {
    if (!out) return 0;
    memset(out, 0, sizeof(*out));
#ifdef __APPLE__
    snprintf(out->platform, sizeof(out->platform), "macos_seatbelt");
#elif defined(__linux__)
    snprintf(out->platform, sizeof(out->platform), "linux_namespace_seccomp");
#else
    snprintf(out->platform, sizeof(out->platform), "unknown");
#endif

    PlebRenderSession* s = &g_session;
    s->browser.sandbox_report_received = 0;
    s->browser.render_process_terminated = 0;
    s->browser.render_termination_status = 0;
    s->browser.render_termination_error = 0;
    memset(&s->browser.sandbox_status, 0, sizeof(s->browser.sandbox_status));
    pleb_generate_probe_nonce(s->browser.sandbox_probe_nonce, sizeof(s->browser.sandbox_probe_nonce));

    const char* probe_dir = (cache_dir && cache_dir[0]) ? cache_dir : "/tmp";
    if (pleb_ensure_dir_recursive(probe_dir) != 0) {
        snprintf(out->error_kind, sizeof(out->error_kind), "renderer_startup_failed");
        snprintf(out->error, sizeof(out->error),
                 "failed to create sandbox probe directory '%s': errno %d",
                 probe_dir, errno);
        return 0;
    }

    char probe_path[4096];
    snprintf(probe_path, sizeof(probe_path), "%s/pleb-sandbox-probe-%d-%s",
             probe_dir, (int)getpid(), s->browser.sandbox_probe_nonce);

    int fd = open(probe_path, O_CREAT | O_EXCL | O_RDWR, 0600);
    if (fd < 0) {
        snprintf(out->error_kind, sizeof(out->error_kind), "renderer_startup_failed");
        snprintf(out->error, sizeof(out->error),
                 "failed to create private sandbox probe file: errno %d", errno);
        return 0;
    }
    const char* token = "pleb-sandbox-probe\n";
    ssize_t written = write(fd, token, strlen(token));
    close(fd);
    if (written <= 0) {
        unlink(probe_path);
        snprintf(out->error_kind, sizeof(out->error_kind), "renderer_startup_failed");
        snprintf(out->error, sizeof(out->error),
                 "failed to write private sandbox probe file");
        return 0;
    }

    int verify_fd = open(probe_path, O_RDONLY);
    if (verify_fd < 0) {
        int err = errno;
        unlink(probe_path);
        snprintf(out->error_kind, sizeof(out->error_kind), "renderer_startup_failed");
        snprintf(out->error, sizeof(out->error),
                 "browser could not read its own sandbox probe file: errno %d", err);
        return 0;
    }
    close(verify_fd);

    int elapsed_ms = 0;
    const int tick_ms = 10;
    int probe_sent = 0;
    int wait_limit = timeout_ms > 0 ? timeout_ms : 10000;

    while (elapsed_ms < wait_limit && !s->browser.sandbox_report_received && !s->browser.render_process_terminated &&
           !pleb_parent_is_dead()) {
        cef_do_message_loop_work();
        if (pleb_parent_is_dead()) {
            break;
        }
        if (!probe_sent && s->browser.handle &&
            atomic_load_explicit(&s->nav.committed_main_frame, memory_order_acquire) &&
            s->nav.load_error == 0) {
            cef_frame_t* frame = s->browser.handle->get_main_frame(s->browser.handle);
            if (frame) {
                cef_string_t msg_name = {};
                cef_string_utf8_to_utf16("pleb.sandbox_probe", 18, &msg_name);
                cef_process_message_t* msg = cef_process_message_create(&msg_name);
                cef_string_clear(&msg_name);
                if (msg) {
                    cef_list_value_t* args = msg->get_argument_list(msg);
                    if (args) {
                        cef_string_t s_nonce = {};
                        cef_string_utf8_to_utf16(
                            s->browser.sandbox_probe_nonce, strlen(s->browser.sandbox_probe_nonce), &s_nonce);
                        args->set_string(args, 0, &s_nonce);
                        cef_string_clear(&s_nonce);

                        cef_string_t s_path = {};
                        cef_string_utf8_to_utf16(probe_path, strlen(probe_path), &s_path);
                        args->set_string(args, 1, &s_path);
                        cef_string_clear(&s_path);

                        args->base.release(&args->base);
                    }
                    frame->send_process_message(frame, PID_RENDERER, msg);
                    probe_sent = 1;
                }
                frame->base.release(&frame->base);
            }
        }
        if (s->nav.load_error != 0) {
            break;
        }
        if (!s->browser.sandbox_report_received && !s->browser.render_process_terminated && !pleb_parent_is_dead()) {
            usleep((useconds_t)(tick_ms * 1000));
            elapsed_ms += tick_ms;
        }
    }

    unlink(probe_path);

    if (pleb_parent_is_dead()) {
        snprintf(out->error_kind, sizeof(out->error_kind), "renderer_startup_failed");
        snprintf(out->error, sizeof(out->error),
                 "parent process exited during sandbox verification");
        return 0;
    }

    if (s->browser.sandbox_report_received) {
        *out = s->browser.sandbox_status;
        return out->verified ? 1 : 0;
    }
    if (s->browser.render_process_terminated) {
        snprintf(out->error_kind, sizeof(out->error_kind), "sandbox_init_failed");
        snprintf(out->error, sizeof(out->error),
                 "CEF renderer subprocess terminated before sandbox verification (status=%d, error_code=%d)",
                 s->browser.render_termination_status, s->browser.render_termination_error);
        return 0;
    }
    if (!s->browser.handle) {
        snprintf(out->error_kind, sizeof(out->error_kind), "renderer_startup_failed");
        snprintf(out->error, sizeof(out->error), "failed to create CEF browser");
        return 0;
    }
    if (s->nav.load_error != 0) {
        snprintf(out->error_kind, sizeof(out->error_kind), "renderer_startup_failed");
        snprintf(out->error, sizeof(out->error),
                 "initial about:blank failed with load error %d", s->nav.load_error);
        return 0;
    }
    snprintf(out->error_kind, sizeof(out->error_kind), "timeout");
    snprintf(out->error, sizeof(out->error),
             "timed out waiting for native renderer sandbox verification");
    return 0;
}

static void pleb_resolve_cache_path(const char* cache_dir_arg, char* out, size_t out_cap) {
    char raw[4096];
    if (cache_dir_arg && cache_dir_arg[0]) {
        snprintf(raw, sizeof(raw), "%s", cache_dir_arg);
    } else {
        const char* state_home = getenv("PLEB_HOME");
        const char* home = getenv("HOME");
        if (state_home && state_home[0]) {
            snprintf(raw, sizeof(raw), "%s/cef-cache", state_home);
        } else if (home && home[0]) {
            snprintf(raw, sizeof(raw), "%s/.pleb/cef-cache", home);
        } else {
            snprintf(raw, sizeof(raw), "/tmp/pleb-%lu/cef-cache", (unsigned long)getuid());
        }
    }
    char resolved[4096];
    if (realpath(raw, resolved)) {
        snprintf(out, out_cap, "%s", resolved);
    } else {
        snprintf(out, out_cap, "%s", raw);
    }
}

static void pleb_run_request_loop(void) {
    PlebFdLineReader reader;
    pleb_fd_line_reader_init(&reader, STDIN_FILENO);
    char* line = NULL;
    int too_long = 0;
    while (!pleb_parent_is_dead() &&
           pleb_read_line_interruptible(
               &reader,
               pleb_parent_dead_notify_fd(),
               &line,
               PLEB_MAX_REQUEST_LINE_BYTES,
               &too_long)) {
        if (too_long) {
            pleb_write_response(stdout, 0, "", NULL, 0, NULL, 0,
                                "request line exceeds 64 KiB limit",
                                "protocol_mismatch");
            continue;
        }
        if (line[0] == '\0') {
            free(line);
            line = NULL;
            break;
        }

        PlebRenderRequest req = {};
        char err_buf[256] = {};
        if (pleb_parse_request_line(line, &req, err_buf, sizeof(err_buf)) != 0) {
            pleb_write_response(stdout, 0, "", NULL, 0, NULL, 0, err_buf, "protocol_mismatch");
            free(line);
            line = NULL;
            continue;
        }
        free(line);
        line = NULL;

        render_url_v6(&req);
        pleb_render_request_free(&req);
        if (g_session.browser.render_process_terminated || pleb_parent_is_dead()) {
            // Exit immediately after reporting a render-process crash or observing parent death
            // so the main thread runs graceful browser close + cef_shutdown().
            break;
        }
    }

    pleb_render_session_reset(&g_session);
}

#endif
