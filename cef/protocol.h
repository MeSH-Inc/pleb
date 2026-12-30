#ifndef PLEB_PROTOCOL_H
#define PLEB_PROTOCOL_H

#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef PLEB_WITH_LIFECYCLE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <sys/resource.h>
#include <sys/types.h>
#include <unistd.h>
#ifdef __APPLE__
#include <sys/event.h>
#include <sys/time.h>
#elif defined(__linux__)
#include <sys/syscall.h>
#endif
#endif

#include "browser_environment.h"
#include "reveal_script.h"

#define PLEB_RENDERER_PROTOCOL_VERSION "v6-meta"
#define PLEB_RENDERER_SANDBOX_CAPABILITY "sandbox-v1"
#define PLEB_RENDERER_POLICY_REVISION "egress-v2"
#define PLEB_RENDERER_LIFECYCLE_CAPABILITY "lifecycle-v2"
#define PLEB_MAX_CUSTODY_REDIRECT_URLS 32u
#define PLEB_MAX_CUSTODY_URL_BYTES 4096u
#define PLEB_MAX_REQUEST_LINE_BYTES (64 * 1024)
#define PLEB_MAX_SCROLL_STEPS 20
#define PLEB_MAX_REVEAL_META_BYTES (4 * 1024 * 1024)
#define PLEB_MAX_HTML_BYTES (64u * 1024u * 1024u)
#define PLEB_MAX_DIAG_HEADER_BYTES 128
#define PLEB_DEFAULT_DISK_CACHE_SIZE_BYTES (128ULL * 1024ULL * 1024ULL)
#define PLEB_MIN_DISK_CACHE_SIZE_BYTES (1ULL * 1024ULL * 1024ULL)
#define PLEB_MAX_DISK_CACHE_SIZE_BYTES (512ULL * 1024ULL * 1024ULL)
#define PLEB_PARENT_DEATH_GRACE_MS 3000

__attribute__((used)) static const char PLEB_RENDERER_PROTOCOL[] =
    "PLEB_RENDERER_PROTOCOL=" PLEB_RENDERER_PROTOCOL_VERSION;

__attribute__((used)) static const char PLEB_RENDERER_SANDBOX_MARKER[] =
    "PLEB_RENDERER_SANDBOX=" PLEB_RENDERER_SANDBOX_CAPABILITY;

__attribute__((used)) static const char PLEB_RENDERER_POLICY_MARKER[] =
    "PLEB_RENDERER_POLICY=" PLEB_RENDERER_POLICY_REVISION;

__attribute__((used)) static const char PLEB_RENDERER_LIFECYCLE_MARKER[] =
    "PLEB_RENDERER_LIFECYCLE=" PLEB_RENDERER_LIFECYCLE_CAPABILITY;

static inline int pleb_parse_disk_cache_size(const char* raw, uint64_t* out_bytes) {
    if (!raw || !raw[0] || !out_bytes) return 0;
    uint64_t val = 0;
    for (const char* p = raw; *p; p++) {
        if (*p < '0' || *p > '9') return 0;
        uint64_t d = (uint64_t)(*p - '0');
        if (val > (UINT64_MAX - d) / 10ULL) {
            val = PLEB_MAX_DISK_CACHE_SIZE_BYTES;
            for (p++; *p; p++) {
                if (*p < '0' || *p > '9') return 0;
            }
            break;
        }
        val = val * 10ULL + d;
    }
    if (val < PLEB_MIN_DISK_CACHE_SIZE_BYTES) val = PLEB_MIN_DISK_CACHE_SIZE_BYTES;
    if (val > PLEB_MAX_DISK_CACHE_SIZE_BYTES) val = PLEB_MAX_DISK_CACHE_SIZE_BYTES;
    *out_bytes = val;
    return 1;
}

typedef struct {
    char server[PLEB_MAX_DIAG_HEADER_BYTES + 1];
    char cf_mitigated[PLEB_MAX_DIAG_HEADER_BYTES + 1];
    char cf_ray[PLEB_MAX_DIAG_HEADER_BYTES + 1];
    char retry_after[PLEB_MAX_DIAG_HEADER_BYTES + 1];
    char www_authenticate[PLEB_MAX_DIAG_HEADER_BYTES + 1];
    char waf_action[PLEB_MAX_DIAG_HEADER_BYTES + 1];
} PlebDiagnosticHeaders;

typedef struct {
    int complete;
    int has_no_store;
    int has_set_cookie;
    int seen_final;
    int overflowed;
    char* redirect_urls[PLEB_MAX_CUSTODY_REDIRECT_URLS];
    size_t redirect_url_count;
} PlebCacheCustody;

__attribute__((unused)) static inline void pleb_cache_custody_clear(PlebCacheCustody* c) {
    if (!c) return;
    for (size_t i = 0; i < c->redirect_url_count; i++) {
        free(c->redirect_urls[i]);
        c->redirect_urls[i] = NULL;
    }
    memset(c, 0, sizeof(*c));
}

__attribute__((unused)) static inline void pleb_cache_custody_reset(PlebCacheCustody* c) {
    if (!c) return;
    pleb_cache_custody_clear(c);
    c->complete = 1;
}

__attribute__((unused)) static inline void pleb_cache_custody_push_redirect(
    PlebCacheCustody* c,
    const char* url
) {
    if (!c || !url || !url[0]) return;
    if (c->redirect_url_count > 0 &&
        strcmp(c->redirect_urls[c->redirect_url_count - 1], url) == 0) {
        return;
    }
    size_t len = strlen(url);
    if (len > PLEB_MAX_CUSTODY_URL_BYTES ||
        c->redirect_url_count >= PLEB_MAX_CUSTODY_REDIRECT_URLS) {
        c->overflowed = 1;
        c->complete = 0;
        return;
    }
    char* copy = (char*)malloc(len + 1u);
    if (!copy) {
        c->overflowed = 1;
        c->complete = 0;
        return;
    }
    memcpy(copy, url, len + 1u);
    c->redirect_urls[c->redirect_url_count++] = copy;
}

static inline int pleb_ascii_lower_byte(unsigned char c) {
    return (c >= 'A' && c <= 'Z') ? (int)(c - 'A' + 'a') : (int)c;
}

static inline int pleb_cc_is_tchar(unsigned char c) {
    if ((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9')) {
        return 1;
    }
    switch (c) {
        case '!': case '#': case '$': case '%': case '&': case '\'': case '*':
        case '+': case '-': case '.': case '^': case '_': case '`': case '|': case '~':
            return 1;
        default:
            return 0;
    }
}

__attribute__((unused)) static inline void pleb_cache_custody_observe_cache_control(
    PlebCacheCustody* c,
    const char* value
) {
    if (!c || !value) return;
    for (const unsigned char* q = (const unsigned char*)value; *q; q++) {
        if ((*q < 0x20u && *q != '\t') || *q == 0x7fu) {
            c->complete = 0;
            return;
        }
    }
    const char* p = value;
    while (*p) {
        while (*p == ' ' || *p == '\t' || *p == ',') p++;
        if (!*p) break;
        const char* name_start = p;
        while (pleb_cc_is_tchar((unsigned char)*p)) p++;
        size_t name_len = (size_t)(p - name_start);
        if (name_len == 0) {
            c->complete = 0;
            return;
        }
        if (name_len == 8) {
            static const char k_no_store[] = "no-store";
            int match = 1;
            for (size_t i = 0; i < 8; i++) {
                if (pleb_ascii_lower_byte((unsigned char)name_start[i]) != (int)k_no_store[i]) {
                    match = 0;
                    break;
                }
            }
            if (match) c->has_no_store = 1;
        }
        while (*p == ' ' || *p == '\t') p++;
        if (*p == '=') {
            p++;
            while (*p == ' ' || *p == '\t') p++;
            if (*p == '"') {
                p++;
                int closed = 0;
                while (*p) {
                    if (*p == '\\') {
                        p++;
                        if (!*p) break;
                        p++;
                        continue;
                    }
                    if (*p == '"') {
                        p++;
                        closed = 1;
                        break;
                    }
                    p++;
                }
                if (!closed) {
                    c->complete = 0;
                    return;
                }
            } else {
                const char* val_start = p;
                while (pleb_cc_is_tchar((unsigned char)*p)) p++;
                if (p == val_start) {
                    c->complete = 0;
                    return;
                }
            }
            while (*p == ' ' || *p == '\t') p++;
        }
        if (*p == ',') {
            p++;
        } else if (*p != '\0') {
            c->complete = 0;
            return;
        }
    }
}

static inline int pleb_ascii_streq_ci(const char* a, const char* b) {
    if (!a || !b) return 0;
    while (*a && *b) {
        if (pleb_ascii_lower_byte((unsigned char)*a) != pleb_ascii_lower_byte((unsigned char)*b)) {
            return 0;
        }
        a++;
        b++;
    }
    return *a == '\0' && *b == '\0';
}

static inline int pleb_diag_headers_is_empty(const PlebDiagnosticHeaders* d) {
    if (!d) return 1;
    return !d->server[0] && !d->cf_mitigated[0] && !d->cf_ray[0] &&
           !d->retry_after[0] && !d->www_authenticate[0] && !d->waf_action[0];
}

static inline int pleb_sanitize_diag_header(const char* raw, char* dst, size_t dst_cap) {
    if (!dst || dst_cap == 0) return 0;
    dst[0] = '\0';
    if (!raw) return 0;
    size_t max_len = dst_cap - 1;
    size_t len = 0;
    int started = 0;
    int truncated = 0;
    const unsigned char* p = (const unsigned char*)raw;
    for (; *p; p++) {
        unsigned char c = *p;
        if (c < 0x20 || c == 0x7f) continue;
        if (!started && (c == ' ' || c == '\t')) continue;
        started = 1;
        if (len >= max_len) {
            truncated = 1;
            break;
        }
        dst[len++] = (char)c;
    }
    if (truncated && (*p & 0xC0) == 0x80) {
        while (len > 0 && ((unsigned char)dst[len - 1] & 0xC0) == 0x80) {
            len--;
        }
        if (len > 0 && ((unsigned char)dst[len - 1] & 0xC0) == 0xC0) {
            len--;
        }
    }
    while (len > 0 && (dst[len - 1] == ' ' || dst[len - 1] == '\t')) {
        len--;
    }
    dst[len] = '\0';
    return len > 0;
}

__attribute__((unused)) static void pleb_diag_headers_capture(
    PlebDiagnosticHeaders* d,
    const char* name,
    const char* value
) {
    if (!d || !name || !value) return;
    if (pleb_ascii_streq_ci(name, "server")) {
        if (!d->server[0]) pleb_sanitize_diag_header(value, d->server, sizeof(d->server));
    } else if (pleb_ascii_streq_ci(name, "cf-mitigated")) {
        if (!d->cf_mitigated[0]) {
            pleb_sanitize_diag_header(value, d->cf_mitigated, sizeof(d->cf_mitigated));
        }
    } else if (pleb_ascii_streq_ci(name, "cf-ray")) {
        if (!d->cf_ray[0]) pleb_sanitize_diag_header(value, d->cf_ray, sizeof(d->cf_ray));
    } else if (pleb_ascii_streq_ci(name, "retry-after")) {
        if (!d->retry_after[0]) {
            pleb_sanitize_diag_header(value, d->retry_after, sizeof(d->retry_after));
        }
    } else if (pleb_ascii_streq_ci(name, "www-authenticate")) {
        if (!d->www_authenticate[0]) {
            pleb_sanitize_diag_header(value, d->www_authenticate, sizeof(d->www_authenticate));
        }
    } else if (pleb_ascii_streq_ci(name, "x-amzn-waf-action")) {
        if (strncmp(d->waf_action, "aws-waf:", 8) != 0) {
            char cleaned[PLEB_MAX_DIAG_HEADER_BYTES + 1];
            if (pleb_sanitize_diag_header(value, cleaned, sizeof(cleaned))) {
                char prefixed[PLEB_MAX_DIAG_HEADER_BYTES + 16];
                snprintf(prefixed, sizeof(prefixed), "aws-waf:%s", cleaned);
                pleb_sanitize_diag_header(prefixed, d->waf_action, sizeof(d->waf_action));
            }
        }
    } else if (pleb_ascii_streq_ci(name, "x-datadome")) {
        char cleaned[PLEB_MAX_DIAG_HEADER_BYTES + 1];
        if (!d->waf_action[0] && pleb_sanitize_diag_header(value, cleaned, sizeof(cleaned))) {
            snprintf(d->waf_action, sizeof(d->waf_action), "datadome");
        }
    } else if (pleb_ascii_streq_ci(name, "x-sucuri-id")) {
        char cleaned[PLEB_MAX_DIAG_HEADER_BYTES + 1];
        if (!d->waf_action[0] && pleb_sanitize_diag_header(value, cleaned, sizeof(cleaned))) {
            snprintf(d->waf_action, sizeof(d->waf_action), "sucuri");
        }
    } else if (pleb_ascii_streq_ci(name, "x-iinfo")) {
        char cleaned[PLEB_MAX_DIAG_HEADER_BYTES + 1];
        if (!d->waf_action[0] && pleb_sanitize_diag_header(value, cleaned, sizeof(cleaned))) {
            snprintf(d->waf_action, sizeof(d->waf_action), "imperva");
        }
    }
}

typedef struct {
    int verified;
    char platform[64];
    char error_kind[64];
    char error[512];
    char detail[512];
} PlebSandboxStatus;

typedef struct {
    char* url;
    char* wait_for_selector;
    int timeout_ms;
    char* reveal;
    int scroll;
} PlebRenderRequest;

static void pleb_render_request_free(PlebRenderRequest* req) {
    if (!req) return;
    free(req->url);
    free(req->wait_for_selector);
    free(req->reveal);
    req->url = NULL;
    req->wait_for_selector = NULL;
    req->reveal = NULL;
    req->timeout_ms = 0;
    req->scroll = 0;
}

static char* pleb_asprintf(const char* fmt, ...) {
    va_list ap1;
    va_start(ap1, fmt);
    int needed = vsnprintf(NULL, 0, fmt, ap1);
    va_end(ap1);
    if (needed < 0) return NULL;

    char* buf = (char*)malloc((size_t)needed + 1);
    if (!buf) return NULL;

    va_list ap2;
    va_start(ap2, fmt);
    vsnprintf(buf, (size_t)needed + 1, fmt, ap2);
    va_end(ap2);
    return buf;
}

static char* pleb_strdup(const char* s) {
    if (!s) return NULL;
    size_t len = strlen(s);
    char* copy = (char*)malloc(len + 1);
    if (copy) memcpy(copy, s, len + 1);
    return copy;
}

static const char* pleb_skip_ws(const char* p) {
    while (*p == ' ' || *p == '\t' || *p == '\r' || *p == '\n') {
        p++;
    }
    return p;
}

static int pleb_hex_digit(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return 10 + (c - 'a');
    if (c >= 'A' && c <= 'F') return 10 + (c - 'A');
    return -1;
}

static int pleb_parse_hex4(const char* p, unsigned int* out) {
    unsigned int val = 0;
    for (int i = 0; i < 4; i++) {
        int d = pleb_hex_digit(p[i]);
        if (d < 0) return -1;
        val = (val << 4) | (unsigned int)d;
    }
    *out = val;
    return 0;
}

static int pleb_append_utf8(char* dst, size_t* len, size_t cap, unsigned int cp) {
    if (cp == 0) return -1; // Reject embedded NUL for C strings.
    if (cp <= 0x7F) {
        if (*len + 1 >= cap) return -1;
        dst[(*len)++] = (char)cp;
    } else if (cp <= 0x7FF) {
        if (*len + 2 >= cap) return -1;
        dst[(*len)++] = (char)(0xC0 | (cp >> 6));
        dst[(*len)++] = (char)(0x80 | (cp & 0x3F));
    } else if (cp <= 0xFFFF) {
        if (*len + 3 >= cap) return -1;
        dst[(*len)++] = (char)(0xE0 | (cp >> 12));
        dst[(*len)++] = (char)(0x80 | ((cp >> 6) & 0x3F));
        dst[(*len)++] = (char)(0x80 | (cp & 0x3F));
    } else if (cp <= 0x10FFFF) {
        if (*len + 4 >= cap) return -1;
        dst[(*len)++] = (char)(0xF0 | (cp >> 18));
        dst[(*len)++] = (char)(0x80 | ((cp >> 12) & 0x3F));
        dst[(*len)++] = (char)(0x80 | ((cp >> 6) & 0x3F));
        dst[(*len)++] = (char)(0x80 | (cp & 0x3F));
    } else {
        return -1;
    }
    return 0;
}

static int pleb_parse_json_string(const char** cursor, char** out_str, char* err_buf, size_t err_cap) {
    const char* p = *cursor;
    if (*p != '"') {
        snprintf(err_buf, err_cap, "expected JSON string");
        return -1;
    }
    p++;

    // Decoded UTF-8 is always <= raw JSON string length (+4 margin for safety).
    size_t raw_cap = strlen(p) + 4;
    char* buf = (char*)malloc(raw_cap);
    if (!buf) {
        snprintf(err_buf, err_cap, "out of memory parsing JSON string");
        return -1;
    }
    size_t out_len = 0;

    while (*p) {
        unsigned char c = (unsigned char)*p;
        if (c == '"') {
            p++;
            buf[out_len] = '\0';
            *cursor = p;
            *out_str = buf;
            return 0;
        }
        if (c < 0x20) {
            free(buf);
            snprintf(err_buf, err_cap, "unescaped control character in JSON string");
            return -1;
        }
        if (c != '\\') {
            if (out_len + 1 >= raw_cap) {
                free(buf);
                snprintf(err_buf, err_cap, "JSON string buffer overflow");
                return -1;
            }
            buf[out_len++] = (char)c;
            p++;
            continue;
        }

        p++;
        if (*p == '\0') {
            free(buf);
            snprintf(err_buf, err_cap, "unterminated JSON escape");
            return -1;
        }
        char esc = *p++;
        switch (esc) {
            case '"': buf[out_len++] = '"'; break;
            case '\\': buf[out_len++] = '\\'; break;
            case '/': buf[out_len++] = '/'; break;
            case 'b': buf[out_len++] = '\b'; break;
            case 'f': buf[out_len++] = '\f'; break;
            case 'n': buf[out_len++] = '\n'; break;
            case 'r': buf[out_len++] = '\r'; break;
            case 't': buf[out_len++] = '\t'; break;
            case 'u': {
                unsigned int cp = 0;
                if (pleb_parse_hex4(p, &cp) != 0) {
                    free(buf);
                    snprintf(err_buf, err_cap, "invalid \\uXXXX escape");
                    return -1;
                }
                p += 4;
                if (cp >= 0xD800 && cp <= 0xDBFF) {
                    if (p[0] != '\\' || p[1] != 'u') {
                        free(buf);
                        snprintf(err_buf, err_cap, "unpaired UTF-16 high surrogate");
                        return -1;
                    }
                    p += 2;
                    unsigned int low = 0;
                    if (pleb_parse_hex4(p, &low) != 0 || low < 0xDC00 || low > 0xDFFF) {
                        free(buf);
                        snprintf(err_buf, err_cap, "invalid UTF-16 low surrogate");
                        return -1;
                    }
                    p += 4;
                    cp = 0x10000u + (((cp - 0xD800u) << 10) | (low - 0xDC00u));
                } else if (cp >= 0xDC00 && cp <= 0xDFFF) {
                    free(buf);
                    snprintf(err_buf, err_cap, "unexpected UTF-16 low surrogate");
                    return -1;
                }
                if (pleb_append_utf8(buf, &out_len, raw_cap, cp) != 0) {
                    free(buf);
                    snprintf(err_buf, err_cap, "invalid Unicode codepoint in JSON string");
                    return -1;
                }
                break;
            }
            default:
                free(buf);
                snprintf(err_buf, err_cap, "unsupported JSON escape \\%c", esc ? esc : '?');
                return -1;
        }
    }

    free(buf);
    snprintf(err_buf, err_cap, "unterminated JSON string");
    return -1;
}

__attribute__((unused)) static int pleb_parse_request_line(
    const char* line,
    PlebRenderRequest* out,
    char* err_buf,
    size_t err_cap
) {
    memset(out, 0, sizeof(*out));
    out->timeout_ms = 60000;

    const char* p = pleb_skip_ws(line);
    if (*p != '{') {
        snprintf(err_buf, err_cap, "request must be a JSON object");
        return -1;
    }
    p = pleb_skip_ws(p + 1);
    if (*p == '}') {
        snprintf(err_buf, err_cap, "request object missing required field 'url'");
        return -1;
    }

    for (;;) {
        char* key = NULL;
        if (pleb_parse_json_string(&p, &key, err_buf, err_cap) != 0) {
            pleb_render_request_free(out);
            return -1;
        }
        p = pleb_skip_ws(p);
        if (*p != ':') {
            free(key);
            pleb_render_request_free(out);
            snprintf(err_buf, err_cap, "expected ':' after JSON key");
            return -1;
        }
        p = pleb_skip_ws(p + 1);

        if (strcmp(key, "url") == 0) {
            char* val = NULL;
            if (pleb_parse_json_string(&p, &val, err_buf, err_cap) != 0) {
                free(key);
                pleb_render_request_free(out);
                return -1;
            }
            free(out->url);
            out->url = val;
        } else if (strcmp(key, "wait_for_selector") == 0) {
            if (strncmp(p, "null", 4) == 0) {
                p += 4;
                free(out->wait_for_selector);
                out->wait_for_selector = NULL;
            } else {
                char* val = NULL;
                if (pleb_parse_json_string(&p, &val, err_buf, err_cap) != 0) {
                    free(key);
                    pleb_render_request_free(out);
                    return -1;
                }
                free(out->wait_for_selector);
                out->wait_for_selector = (val[0] != '\0') ? val : NULL;
                if (!out->wait_for_selector) free(val);
            }
        } else if (strcmp(key, "timeout_ms") == 0) {
            char* endptr = NULL;
            long val = strtol(p, &endptr, 10);
            if (endptr == p || val <= 0) {
                free(key);
                pleb_render_request_free(out);
                snprintf(err_buf, err_cap, "timeout_ms must be a positive integer");
                return -1;
            }
            if (val > 600000) val = 600000;
            out->timeout_ms = (int)val;
            p = endptr;
        } else if (strcmp(key, "reveal") == 0) {
            if (strncmp(p, "null", 4) == 0) {
                p += 4;
                free(out->reveal);
                out->reveal = NULL;
            } else {
                char* val = NULL;
                if (pleb_parse_json_string(&p, &val, err_buf, err_cap) != 0) {
                    free(key);
                    pleb_render_request_free(out);
                    return -1;
                }
                if (strcmp(val, "none") != 0 && strcmp(val, "tabs") != 0
                    && strcmp(val, "disclosures") != 0 && strcmp(val, "all") != 0) {
                    free(val);
                    free(key);
                    pleb_render_request_free(out);
                    snprintf(err_buf, err_cap, "reveal must be one of none, tabs, disclosures, all");
                    return -1;
                }
                free(out->reveal);
                out->reveal = val;
            }
        } else if (strcmp(key, "scroll") == 0) {
            char* endptr = NULL;
            long val = strtol(p, &endptr, 10);
            if (endptr == p || val < 0 || val > PLEB_MAX_SCROLL_STEPS) {
                free(key);
                pleb_render_request_free(out);
                snprintf(err_buf, err_cap, "scroll must be an integer between 0 and %d", PLEB_MAX_SCROLL_STEPS);
                return -1;
            }
            out->scroll = (int)val;
            p = endptr;
        } else {
            snprintf(err_buf, err_cap, "unknown request field '%s'", key);
            free(key);
            pleb_render_request_free(out);
            return -1;
        }

        free(key);
        p = pleb_skip_ws(p);
        if (*p == ',') {
            p = pleb_skip_ws(p + 1);
            continue;
        }
        if (*p == '}') {
            p = pleb_skip_ws(p + 1);
            break;
        }
        pleb_render_request_free(out);
        snprintf(err_buf, err_cap, "expected ',' or '}' in request object");
        return -1;
    }

    if (*p != '\0') {
        pleb_render_request_free(out);
        snprintf(err_buf, err_cap, "trailing characters after JSON request object");
        return -1;
    }

    if (!out->url || out->url[0] == '\0') {
        pleb_render_request_free(out);
        snprintf(err_buf, err_cap, "request field 'url' must be a non-empty string");
        return -1;
    }

    if (!out->reveal) {
        out->reveal = pleb_strdup("none");
        if (!out->reveal) {
            pleb_render_request_free(out);
            snprintf(err_buf, err_cap, "out of memory");
            return -1;
        }
    }

    return 0;
}

static void pleb_write_json_escaped(FILE* out, const char* s) {
    if (!s) {
        fputs("null", out);
        return;
    }
    fputc('"', out);
    for (const unsigned char* p = (const unsigned char*)s; *p; p++) {
        unsigned char c = *p;
        switch (c) {
            case '"': fputs("\\\"", out); break;
            case '\\': fputs("\\\\", out); break;
            case '\b': fputs("\\b", out); break;
            case '\f': fputs("\\f", out); break;
            case '\n': fputs("\\n", out); break;
            case '\r': fputs("\\r", out); break;
            case '\t': fputs("\\t", out); break;
            default:
                if (c < 0x20) {
                    fprintf(out, "\\u%04x", c);
                } else {
                    fputc((int)c, out);
                }
        }
    }
    fputc('"', out);
}

__attribute__((unused)) static void pleb_write_ready_detailed(
    FILE* out,
    int ok,
    const PlebSandboxStatus* sandbox,
    const char* error,
    const char* error_kind
) {
    fprintf(out,
            "{\"ready\":%s,\"protocol\":\"%s\",\"sandbox_capability\":\"%s\",\"policy_revision\":\"%s\",\"lifecycle_capability\":\"%s\"",
            ok ? "true" : "false",
            PLEB_RENDERER_PROTOCOL_VERSION,
            PLEB_RENDERER_SANDBOX_CAPABILITY,
            PLEB_RENDERER_POLICY_REVISION,
            PLEB_RENDERER_LIFECYCLE_CAPABILITY);
    if (sandbox && sandbox->platform[0]) {
        fprintf(out, ",\"renderer_sandbox\":{\"verified\":%s,\"platform\":",
                sandbox->verified ? "true" : "false");
        pleb_write_json_escaped(out, sandbox->platform);
        fputs(",\"detail\":", out);
        pleb_write_json_escaped(out, sandbox->detail[0] ? sandbox->detail : NULL);
        fputc('}', out);
    } else {
        fputs(",\"renderer_sandbox\":null", out);
    }
    if (error && error[0]) {
        fputs(",\"error\":", out);
        pleb_write_json_escaped(out, error);
    } else {
        fputs(",\"error\":null", out);
    }
    if (error_kind && error_kind[0]) {
        fputs(",\"error_kind\":", out);
        pleb_write_json_escaped(out, error_kind);
    } else {
        fputs(",\"error_kind\":null", out);
    }
    fputs("}\n", out);
    fflush(out);
}

static void pleb_write_diag_headers_json(FILE* out, const PlebDiagnosticHeaders* d) {
    int first = 1;
    fputc('{', out);
    if (d->server[0]) {
        fputs("\"server\":", out);
        pleb_write_json_escaped(out, d->server);
        first = 0;
    }
    if (d->cf_mitigated[0]) {
        if (!first) fputc(',', out);
        fputs("\"cf_mitigated\":", out);
        pleb_write_json_escaped(out, d->cf_mitigated);
        first = 0;
    }
    if (d->cf_ray[0]) {
        if (!first) fputc(',', out);
        fputs("\"cf_ray\":", out);
        pleb_write_json_escaped(out, d->cf_ray);
        first = 0;
    }
    if (d->retry_after[0]) {
        if (!first) fputc(',', out);
        fputs("\"retry_after\":", out);
        pleb_write_json_escaped(out, d->retry_after);
        first = 0;
    }
    if (d->www_authenticate[0]) {
        if (!first) fputc(',', out);
        fputs("\"www_authenticate\":", out);
        pleb_write_json_escaped(out, d->www_authenticate);
        first = 0;
    }
    if (d->waf_action[0]) {
        if (!first) fputc(',', out);
        fputs("\"waf_action\":", out);
        pleb_write_json_escaped(out, d->waf_action);
    }
    fputc('}', out);
}

static void pleb_write_cache_custody_json(FILE* out, const PlebCacheCustody* c) {
    int complete = (c && c->complete && c->seen_final && !c->overflowed) ? 1 : 0;
    fprintf(out, "{\"complete\":%s,\"has_no_store\":%s,\"has_set_cookie\":%s,\"redirect_urls\":[",
            complete ? "true" : "false",
            (c && c->has_no_store) ? "true" : "false",
            (c && c->has_set_cookie) ? "true" : "false");
    if (c) {
        for (size_t i = 0; i < c->redirect_url_count; i++) {
            if (i > 0) fputc(',', out);
            pleb_write_json_escaped(out, c->redirect_urls[i]);
        }
    }
    fputs("]}", out);
}

static void pleb_write_response_with_custody(
    FILE* out,
    int status_code,
    const char* final_url,
    const char* html,
    size_t html_len,
    const char* meta_json,
    size_t meta_len,
    const char* error,
    const char* error_kind,
    int renderer_terminated,
    const PlebDiagnosticHeaders* diag,
    const PlebCacheCustody* custody
) {
    int has_err = (error && error[0]) ? 1 : 0;
    fprintf(out, "{\"status_code\":%d,\"final_url\":", status_code);
    pleb_write_json_escaped(out, final_url ? final_url : "");
    fprintf(out, ",\"html_bytes\":%zu,\"meta_bytes\":%zu,\"error\":",
            has_err ? (size_t)0 : html_len,
            (has_err || !meta_json) ? (size_t)0 : meta_len);
    pleb_write_json_escaped(out, has_err ? error : NULL);
    fputs(",\"error_kind\":", out);
    pleb_write_json_escaped(out, (error_kind && error_kind[0]) ? error_kind : NULL);
    if (renderer_terminated) {
        fputs(",\"renderer_terminated\":true", out);
    }
    if (diag && !pleb_diag_headers_is_empty(diag)) {
        fputs(",\"diagnostic_headers\":", out);
        pleb_write_diag_headers_json(out, diag);
    }
    if (!has_err && custody) {
        fputs(",\"cache_custody\":", out);
        pleb_write_cache_custody_json(out, custody);
    }
    fputs("}\n", out);
    if (!has_err && html && html_len > 0) {
        fwrite(html, 1, html_len, out);
    }
    if (!has_err && meta_json && meta_len > 0) {
        fwrite(meta_json, 1, meta_len, out);
    }
    fflush(out);
}

static void pleb_write_response_full(
    FILE* out,
    int status_code,
    const char* final_url,
    const char* html,
    size_t html_len,
    const char* meta_json,
    size_t meta_len,
    const char* error,
    const char* error_kind,
    int renderer_terminated,
    const PlebDiagnosticHeaders* diag
) {
    pleb_write_response_with_custody(
        out,
        status_code,
        final_url,
        html,
        html_len,
        meta_json,
        meta_len,
        error,
        error_kind,
        renderer_terminated,
        diag,
        NULL
    );
}

static void pleb_write_response_ext(
    FILE* out,
    int status_code,
    const char* final_url,
    const char* html,
    size_t html_len,
    const char* meta_json,
    size_t meta_len,
    const char* error,
    const char* error_kind,
    int renderer_terminated
) {
    pleb_write_response_full(
        out,
        status_code,
        final_url,
        html,
        html_len,
        meta_json,
        meta_len,
        error,
        error_kind,
        renderer_terminated,
        NULL
    );
}

__attribute__((unused)) static void pleb_write_response(
    FILE* out,
    int status_code,
    const char* final_url,
    const char* html,
    size_t html_len,
    const char* meta_json,
    size_t meta_len,
    const char* error,
    const char* error_kind
) {
    pleb_write_response_ext(
        out,
        status_code,
        final_url,
        html,
        html_len,
        meta_json,
        meta_len,
        error,
        error_kind,
        0
    );
}

__attribute__((unused)) static void pleb_clamp_timeouts(
    int timeout_ms,
    int has_selector,
    int has_reveal,
    int* total_cap,
    int* post_load_cap,
    int* js_cap
) {
    int needs_extended = has_selector || has_reveal;
    int default_total = needs_extended ? 60000 : 45000;
    int default_post = needs_extended ? 30000 : 8000;
    int default_js = has_selector ? 20000 : (has_reveal ? 8000 : 4500);

    int budget = (timeout_ms > 2000) ? (timeout_ms - 1500) : ((timeout_ms * 3) / 4);
    if (budget < 200) budget = 200;

    int eff_total = (budget < default_total) ? budget : default_total;
    int eff_post = (eff_total < default_post) ? eff_total : default_post;
    int eff_js = (eff_post < default_js) ? eff_post : default_js;

    *total_cap = eff_total;
    *post_load_cap = eff_post;
    *js_cap = eff_js;
}

__attribute__((unused)) static char* pleb_build_poller_js_ext(
    const char* selector_or_null,
    const char* marker,
    const char* sel_err_prefix,
    const char* meta_marker,
    const char* pre_reveal_marker,
    const char* too_large_marker,
    const char* reveal_mode_or_null,
    int scroll_steps,
    int js_cap_ms,
    int reveal_budget_ms
) {
    char* escaped_sel = NULL;
    const char* sel_expr = "null";
    char* quoted_sel = NULL;
    if (selector_or_null && selector_or_null[0]) {
        escaped_sel = pleb_escape_js_string(selector_or_null);
        if (!escaped_sel) return NULL;
        quoted_sel = pleb_asprintf("'%s'", escaped_sel);
        free(escaped_sel);
        if (!quoted_sel) return NULL;
        sel_expr = quoted_sel;
    }

    const char* eff_reveal = (reveal_mode_or_null && reveal_mode_or_null[0])
        ? reveal_mode_or_null : "none";
    int clamped_scroll = (scroll_steps < 0) ? 0
        : (scroll_steps > PLEB_MAX_SCROLL_STEPS ? PLEB_MAX_SCROLL_STEPS : scroll_steps);
    int has_reveal = (strcmp(eff_reveal, "none") != 0 || clamped_scroll > 0) ? 1 : 0;
    const char* reveal_lib = has_reveal ? PLEB_REVEAL_SCRIPT_JS : "";
    int r_budget = (reveal_budget_ms < 200) ? 200
        : (reveal_budget_ms > 15000 ? 15000 : reveal_budget_ms);

    char* js = pleb_asprintf(
        "(function(){"
        "if(window.__plebPollerActive)return;"
        "window.__plebPollerActive=true;"
        "%s\n"
        "var sel=%s;"
        "var revealMode='%s',scrollSteps=%d,hasReveal=%d,revealBudgetMs=%d;"
        "var metaMarker='%s',preRevealMarker='%s',tooLargeMarker='%s',maxHtmlBytes=%u;"
        "var exceedsMaxBytes=function(s){"
        "  if(!s)return false;"
        "  if(s.length>maxHtmlBytes)return true;"
        "  if(s.length*3<=maxHtmlBytes)return false;"
        "  var b=0;"
        "  for(var i=0;i<s.length;i++){"
        "    var c=s.charCodeAt(i);"
        "    if(c<0x80)b+=1;"
        "    else if(c<0x800)b+=2;"
        "    else if(c>=0xD800&&c<=0xDBFF&&i+1<s.length&&s.charCodeAt(i+1)>=0xDC00&&s.charCodeAt(i+1)<=0xDFFF){b+=4;i++;}"
        "    else b+=3;"
        "    if(b>maxHtmlBytes)return true;"
        "  }"
        "  return false;"
        "};"
        "var start=Date.now(),lastMut=start,selMatchedAt=0,firstPopulatedAt=0,lastContentLen=-1,lastContentChange=start,done=false,scheduled=false,revealStarted=false;"
        "var QUIET_MS=180,STABLE_TEXT_QUIET_MS=1000,DEBOUNCE_CAP_MS=1600;"
        "var obs=null,iv=null,rafTimer=null;"
        "var isNonVisualTarget=function(node){"
        "  if(!node)return false;"
        "  var el=(node.nodeType===1)?node:node.parentElement;"
        "  if(!el)return false;"
        "  if(typeof el.closest==='function'){"
        "    try{if(el.closest('head,script,style,noscript,template'))return true;}catch(_){}"
        "  }"
        "  var t=(el.tagName||'').toUpperCase();"
        "  return t==='HEAD'||t==='SCRIPT'||t==='STYLE'||t==='NOSCRIPT'||t==='TEMPLATE'||t==='META'||t==='LINK';"
        "};"
        "var cleanup=function(){"
        "  if(rafTimer){if(typeof clearTimeout==='function'){clearTimeout(rafTimer);}rafTimer=null;}"
        "  if(iv){clearInterval(iv);iv=null;}"
        "  if(obs){try{obs.disconnect();}catch(_){}obs=null;}"
        "  window.__plebPollerActive=false;"
        "};"
        "var checkChallenge=function(blt){"
        "  if(blt.length<4000&&(blt.indexOf('performing security verification')>=0||blt.indexOf('checking your browser')>=0||blt.indexOf('verify you are human')>=0||blt.indexOf('just a moment')>=0))return true;"
        "  if(document.querySelector&&document.querySelector('#cf-wrapper, iframe[src*=\"challenges.cloudflare.com\"], iframe[src*=\"turnstile\"], iframe[src*=\"hcaptcha\"], iframe[src*=\"recaptcha\"]'))return true;"
        "  return false;"
        "};"
        "var hasOpenShadow=function(root){"
        "  if(!root||typeof document.createTreeWalker!=='function'||typeof NodeFilter==='undefined')return false;"
        "  try{"
        "    var tw=document.createTreeWalker(root,NodeFilter.SHOW_ELEMENT);"
        "    var n=tw.currentNode;"
        "    while(n){if(n.shadowRoot)return true;n=tw.nextNode();}"
        "  }catch(_){}"
        "  return false;"
        "};"
        "var shadowTextLen=function(){"
        "  var root=document.body||document.documentElement;"
        "  if(!root||typeof document.createTreeWalker!=='function'||typeof NodeFilter==='undefined')return 0;"
        "  var total=0,roots=0;"
        "  var walk=function(sub,depth){"
        "    if(!sub||depth>12||roots>=512)return;"
        "    try{"
        "      var tw=document.createTreeWalker(sub,NodeFilter.SHOW_ELEMENT);"
        "      var n=tw.currentNode;"
        "      while(n&&roots<512){"
        "        var sr=n.shadowRoot;"
        "        if(sr){"
        "          roots++;"
        "          var ch=sr.children;"
        "          if(ch){"
        "            for(var i=0;i<ch.length;i++){"
        "              var c=ch[i];"
        "              var t=(c.tagName||'').toUpperCase();"
        "              if(t!=='STYLE'&&t!=='SCRIPT'&&t!=='TEMPLATE'){"
        "                var txt=(typeof c.innerText==='string'?c.innerText:(c.textContent||'')).trim();"
        "                total+=txt.length;"
        "              }"
        "            }"
        "          }"
        "          walk(sr,depth+1);"
        "        }"
        "        n=tw.nextNode();"
        "      }"
        "    }catch(_){}"
        "  };"
        "  walk(root,0);"
        "  return total;"
        "};"
        "var serializeHtml=function(){"
        "  var docEl=document.documentElement;"
        "  if(!docEl)return '';"
        "  if(!hasOpenShadow(docEl)){"
        "    var plain=docEl.outerHTML||'';"
        "    return exceedsMaxBytes(plain)?null:plain;"
        "  }"
        "  var VOID={AREA:1,BASE:1,BR:1,COL:1,EMBED:1,HR:1,IMG:1,INPUT:1,LINK:1,META:1,PARAM:1,SOURCE:1,TRACK:1,WBR:1};"
        "  var RAW={SCRIPT:1,STYLE:1,XMP:1,IFRAME:1,NOEMBED:1,NOFRAMES:1,PLAINTEXT:1,TEXTAREA:1,TITLE:1};"
        "  var escText=function(s){return String(s).replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;');};"
        "  var escAttr=function(s){return escText(s).replace(/\"/g,'&quot;');};"
        "  var chunks=[],estBytes=0,roots=0,tooLarge=false;"
        "  var push=function(s){"
        "    if(tooLarge||!s)return;"
        "    estBytes+=s.length;"
        "    if(estBytes>maxHtmlBytes){tooLarge=true;return;}"
        "    chunks.push(s);"
        "  };"
        "  var ser=function(node,depth){"
        "    if(tooLarge||!node)return;"
        "    var nt=node.nodeType;"
        "    if(nt===3){"
        "      var p=node.parentElement&&node.parentElement.tagName;"
        "      var v=node.nodeValue||'';"
        "      push((p&&RAW[p.toUpperCase()])?v:escText(v));"
        "      return;"
        "    }"
        "    if(nt!==1)return;"
        "    var up=(node.tagName||'').toUpperCase();"
        "    if(!up)return;"
        "    if(up==='STYLE'&&depth>0)return;"
        "    var tag=up.toLowerCase();"
        "    var open='<'+tag;"
        "    var attrs=node.attributes;"
        "    if(attrs){"
        "      for(var i=0;i<attrs.length;i++){"
        "        var a=attrs[i];"
        "        open+=' '+a.name+'=\"'+escAttr(a.value)+'\"';"
        "      }"
        "    }"
        "    open+='>';"
        "    push(open);"
        "    if(VOID[up])return;"
        "    if(up==='TEMPLATE'&&node.content){"
        "      for(var tc=node.content.firstChild;tc&&!tooLarge;tc=tc.nextSibling){ser(tc,depth);}"
        "      push('</template>');"
        "      return;"
        "    }"
        "    if(node.shadowRoot&&roots<512&&depth<12){"
        "      roots++;"
        "      push('<template shadowrootmode=\"open\">');"
        "      for(var sc=node.shadowRoot.firstChild;sc&&!tooLarge;sc=sc.nextSibling){ser(sc,depth+1);}"
        "      push('</template>');"
        "    }"
        "    for(var c=node.firstChild;c&&!tooLarge;c=c.nextSibling){ser(c,depth);}"
        "    push('</'+tag+'>');"
        "  };"
        "  ser(docEl,0);"
        "  if(tooLarge)return null;"
        "  var joined=chunks.join('');"
        "  return exceedsMaxBytes(joined)?null:joined;"
        "};"
        "var dump=function(){"
        "  if(done)return;"
        "  done=true;"
        "  cleanup();"
        "  var curHtml=serializeHtml();"
        "  if(curHtml===null){"
        "    if(tooLargeMarker){console.log(tooLargeMarker);}"
        "    return;"
        "  }"
        "  if(exceedsMaxBytes(curHtml)){"
        "    if(tooLargeMarker){console.log(tooLargeMarker);}"
        "    return;"
        "  }"
        "  var body=document.body;"
        "  var bt=body&&body.innerText?body.innerText:'';"
        "  if(!hasReveal||checkChallenge(bt.toLowerCase())){"
        "    console.log('%s'+curHtml);"
        "    return;"
        "  }"
        "  if(revealStarted)return;"
        "  revealStarted=true;"
        "  if(preRevealMarker){console.log(preRevealMarker+curHtml);}"
        "  __plebRevealAndScroll({"
        "    mode:revealMode,"
        "    scrollSteps:scrollSteps,"
        "    maxActions:16,"
        "    maxPerGroup:8,"
        "    maxPanelBytes:262144,"
        "    maxTotalBytes:2097152,"
        "    budgetMs:revealBudgetMs"
        "  }).then(function(res){"
        "    res=res||{};"
        "    var outHtml=(res.navigated)?curHtml:serializeHtml();"
        "    if(outHtml===null){"
        "      if(tooLargeMarker){console.log(tooLargeMarker);}"
        "      return;"
        "    }"
        "    if(exceedsMaxBytes(outHtml)){"
        "      if(tooLargeMarker){console.log(tooLargeMarker);}"
        "      return;"
        "    }"
        "    var panels=(res.navigated||res.challenge_detected)?[]:(res.revealed_panels||[]);"
        "    var warn=res.warning||(res.navigated?'aborted --reveal because a control triggered page navigation':null);"
        "    if(metaMarker){"
        "      console.log(metaMarker+JSON.stringify({"
        "        revealed_panels:panels,"
        "        reveal_capped:!!res.reveal_capped,"
        "        scroll_steps_performed:res.scroll_steps_performed||0,"
        "        reveal_warning:warn"
        "      }));"
        "    }"
        "    console.log('%s'+outHtml);"
        "  }).catch(function(e){"
        "    if(metaMarker){"
        "      console.log(metaMarker+JSON.stringify({"
        "        revealed_panels:[],"
        "        reveal_capped:false,"
        "        scroll_steps_performed:0,"
        "        reveal_warning:'reveal script exception: '+(e&&e.message?e.message:String(e))"
        "      }));"
        "    }"
        "    console.log('%s'+curHtml);"
        "  });"
        "};"
        "var finishAfterRaf=function(){"
        "  if(done||scheduled)return;"
        "  scheduled=true;"
        "  if(typeof requestAnimationFrame==='function'){"
        "    if(typeof setTimeout==='function'){rafTimer=setTimeout(dump,50);}"
        "    requestAnimationFrame(dump);"
        "  }else{"
        "    dump();"
        "  }"
        "};"
        "if(typeof MutationObserver==='function'){"
        "  try{"
        "    var root=document.documentElement||document.body;"
        "    if(root){"
        "      obs=new MutationObserver(function(records){"
        "        if(!records||!records.length){lastMut=Date.now();return;}"
        "        for(var i=0;i<records.length;i++){"
        "          if(!isNonVisualTarget(records[i]&&records[i].target)){"
        "            lastMut=Date.now();"
        "            return;"
        "          }"
        "        }"
        "      });"
        "      obs.observe(root,{childList:true,subtree:true,characterData:true});"
        "    }"
        "  }catch(_){}"
        "}"
        "var check=function(){"
        "  if(done)return;"
        "  var now=Date.now();"
        "  var body=document.body;"
        "  var bt=body&&body.innerText?body.innerText:'';"
        "  var blt=bt.toLowerCase();"
        "  if(checkChallenge(blt)){dump();return;}"
        "  if(now-start>=%d){dump();return;}"
        "  if(sel){"
        "    var el=null;"
        "    try{el=document.querySelector(sel);}"
        "    catch(e){"
        "      done=true;cleanup();"
        "      console.log('%s'+(e&&e.message?e.message:String(e)));"
        "      return;"
        "    }"
        "    if(el){"
        "      if(!selMatchedAt)selMatchedAt=now;"
        "      var hasContent=((el.innerText||'').trim().length>0)||"
        "                     (el.children&&el.children.length>0)||"
        "                     (now-selMatchedAt>=350);"
        "      if(hasContent){finishAfterRaf();return;}"
        "    }"
        "    return;"
        "  }"
        "  var spa=document.querySelector('#root,#app,#__next,#__nuxt,app-root,[data-reactroot]');"
        "  var mainEl=document.querySelector('main,[role=\"main\"]');"
        "  var hasEmptyMain=!!mainEl&&!mainEl.hidden&&((mainEl.innerText||'').trim().length<20)&&!!(document.scripts&&document.scripts.length>0);"
        "  var hasBusyMain=!!document.querySelector('main[aria-busy=\"true\"],[role=\"main\"][aria-busy=\"true\"]');"
        "  var btLen=bt.trim().length;"
        "  var shadowLen=shadowTextLen();"
        "  var contentLen=btLen+shadowLen;"
        "  var hasEmptySpaRoot=(!!spa&&((spa.innerText||'').trim().length<50)&&shadowLen<50)||"
        "                      (hasEmptyMain&&shadowLen<50)||"
        "                      (contentLen===0&&document.scripts&&document.scripts.length>0);"
        "  var inflight=(typeof window.__plebInflight==='number')?window.__plebInflight:0;"
        "  if(hasEmptySpaRoot||hasBusyMain){lastMut=now;return;}"
        "  if(contentLen>=50&&!firstPopulatedAt)firstPopulatedAt=now;"
        "  if(lastContentLen<0||Math.abs(contentLen-lastContentLen)>Math.max(8,lastContentLen*0.01)){"
        "    if(lastContentLen>=0&&shadowLen>0)lastMut=now;"
        "    lastContentLen=contentLen;"
        "    lastContentChange=now;"
        "  }"
        "  if(inflight>0){lastMut=now;return;}"
        "  if(now-lastMut>=QUIET_MS){finishAfterRaf();return;}"
        "  if(firstPopulatedAt&&now-firstPopulatedAt>=DEBOUNCE_CAP_MS&&now-lastContentChange>=STABLE_TEXT_QUIET_MS){finishAfterRaf();}"
        "};"
        "iv=setInterval(check,40);"
        "})();",
        reveal_lib,
        sel_expr,
        eff_reveal,
        clamped_scroll,
        has_reveal,
        r_budget,
        meta_marker ? meta_marker : "",
        pre_reveal_marker ? pre_reveal_marker : "",
        too_large_marker ? too_large_marker : "",
        PLEB_MAX_HTML_BYTES,
        marker ? marker : "",
        marker ? marker : "",
        marker ? marker : "",
        js_cap_ms,
        sel_err_prefix ? sel_err_prefix : ""
    );

    free(quoted_sel);
    return js;
}

__attribute__((unused)) static char* pleb_build_poller_js(
    const char* selector_or_null,
    const char* marker,
    const char* sel_err_prefix,
    const char* meta_marker,
    const char* pre_reveal_marker,
    const char* reveal_mode_or_null,
    int scroll_steps,
    int js_cap_ms,
    int reveal_budget_ms
) {
    return pleb_build_poller_js_ext(
        selector_or_null,
        marker,
        sel_err_prefix,
        meta_marker,
        pre_reveal_marker,
        NULL,
        reveal_mode_or_null,
        scroll_steps,
        js_cap_ms,
        reveal_budget_ms
    );
}

#ifdef PLEB_WITH_LIFECYCLE

static inline int pleb_has_subprocess_type_arg(int argc, char* const argv[]) {
    for (int i = 1; i < argc; i++) {
        if (argv[i] && strncmp(argv[i], "--type=", 7) == 0) {
            return 1;
        }
    }
    return 0;
}

__attribute__((unused)) static void pleb_close_inherited_fds(void) {
#ifdef __linux__
#ifdef SYS_close_range
    if (syscall(SYS_close_range, 3u, ~0u, 0u) == 0) {
        return;
    }
#endif
    const char* fd_dir = "/proc/self/fd";
#elif defined(__APPLE__)
    const char* fd_dir = "/dev/fd";
#else
    const char* fd_dir = NULL;
#endif

    if (fd_dir) {
        int closed_any = 1;
        for (int pass = 0; pass < 64 && closed_any; pass++) {
            DIR* dir = opendir(fd_dir);
            if (!dir) break;
            int dfd = dirfd(dir);
            int batch[256];
            size_t count = 0;
            struct dirent* ent;
            while ((ent = readdir(dir)) != NULL && count < 256) {
                if (ent->d_name[0] < '0' || ent->d_name[0] > '9') continue;
                char* endp = NULL;
                long fd_val = strtol(ent->d_name, &endp, 10);
                if (!endp || *endp != '\0' || fd_val <= 2 || fd_val == (long)dfd ||
                    fd_val > 2147483647L) {
                    continue;
                }
                batch[count++] = (int)fd_val;
            }
            closedir(dir);
            closed_any = (count > 0) ? 1 : 0;
            for (size_t i = 0; i < count; i++) {
                close(batch[i]);
            }
            if (count < 256) {
                return;
            }
        }
    }

    struct rlimit rl;
    int max_fd = 1024;
    if (getrlimit(RLIMIT_NOFILE, &rl) == 0 && rl.rlim_cur != RLIM_INFINITY) {
        if (rl.rlim_cur > 65536) {
            max_fd = 65536;
        } else if (rl.rlim_cur > 3) {
            max_fd = (int)rl.rlim_cur;
        }
    }
    for (int fd = 3; fd < max_fd; fd++) {
        close(fd);
    }
}

static volatile int g_pleb_parent_dead = 0;
static int g_pleb_watcher_started = 0;
static pthread_t g_pleb_watcher_thread;
static int g_pleb_watcher_stop_pipe[2] = {-1, -1};
static int g_pleb_parent_dead_pipe[2] = {-1, -1};
static pid_t g_pleb_watched_ppid = 0;
static int g_pleb_watch_fd = -1;
static int g_pleb_grace_ms = PLEB_PARENT_DEATH_GRACE_MS;

static int pleb_set_fd_cloexec(int fd) {
    if (fd < 0) return -1;
    int flags = fcntl(fd, F_GETFD);
    if (flags < 0) return -1;
    return fcntl(fd, F_SETFD, flags | FD_CLOEXEC);
}

static int pleb_set_fd_nonblock(int fd) {
    if (fd < 0) return -1;
    int flags = fcntl(fd, F_GETFL);
    if (flags < 0) return -1;
    return fcntl(fd, F_SETFL, flags | O_NONBLOCK);
}

static int pleb_make_cloexec_pipe(int fds[2]) {
    if (pipe(fds) != 0) {
        fds[0] = -1;
        fds[1] = -1;
        return -1;
    }
    if (pleb_set_fd_cloexec(fds[0]) != 0 || pleb_set_fd_cloexec(fds[1]) != 0 ||
        pleb_set_fd_nonblock(fds[1]) != 0) {
        close(fds[0]);
        close(fds[1]);
        fds[0] = -1;
        fds[1] = -1;
        return -1;
    }
    return 0;
}

static inline int pleb_parent_is_dead(void) {
    return __atomic_load_n(&g_pleb_parent_dead, __ATOMIC_ACQUIRE);
}

static inline int pleb_parent_dead_notify_fd(void) {
    return g_pleb_parent_dead_pipe[0];
}

static void pleb_signal_parent_dead(void) {
    __atomic_store_n(&g_pleb_parent_dead, 1, __ATOMIC_RELEASE);
    int wfd = __atomic_load_n(&g_pleb_parent_dead_pipe[1], __ATOMIC_ACQUIRE);
    if (wfd >= 0) {
        char b = 1;
        ssize_t ignored = write(wfd, &b, 1);
        (void)ignored;
    }
}

static void pleb_wait_grace_or_escalate(int stop_read_fd, int grace_ms) {
    if (grace_ms <= 0) {
        return;
    }
    struct pollfd pfd;
    pfd.fd = stop_read_fd;
    pfd.events = POLLIN;
    pfd.revents = 0;

    int remaining = grace_ms;
    while (remaining > 0) {
        int rc = poll(&pfd, 1, remaining);
        if (rc > 0) {
            return;
        }
        if (rc == 0) {
            break;
        }
        if (errno == EINTR) {
            remaining = (remaining > 50) ? (remaining - 50) : 0;
            continue;
        }
        break;
    }

    // Graceful main-thread teardown stalled past grace budget: hard-exit and
    // terminate our own process group if we are its leader.
    pid_t self_pid = getpid();
    if (self_pid > 1 && getpgrp() == self_pid) {
        kill(-self_pid, SIGKILL);
    }
    _exit(1);
}

#if defined(__APPLE__) || defined(__linux__)
static int pleb_poll_parent_fallback(int stop_fd, pid_t watched_ppid) {
    struct pollfd spfd;
    spfd.fd = stop_fd;
    spfd.events = POLLIN;
    for (;;) {
        if (getppid() != watched_ppid || (kill(watched_ppid, 0) != 0 && errno == ESRCH)) {
            return 1;
        }
        spfd.revents = 0;
        int rc = poll(&spfd, 1, 100);
        if (rc > 0) {
            return 0;
        }
        if (rc < 0 && errno != EINTR) {
            return 0;
        }
    }
}
#endif

static void* pleb_parent_watcher_main(void* arg) {
    (void)arg;
    int stop_fd = g_pleb_watcher_stop_pipe[0];
    int watch_fd = g_pleb_watch_fd;
    pid_t watched_ppid = g_pleb_watched_ppid;
    int grace_ms = g_pleb_grace_ms;
    int parent_died = 0;

#ifdef __APPLE__
    if (watch_fd >= 0) {
        struct kevent events[2];
        for (;;) {
            int n = kevent(watch_fd, NULL, 0, events, 2, NULL);
            if (n < 0) {
                if (errno == EINTR) continue;
                if (getppid() != watched_ppid) {
                    parent_died = 1;
                }
                break;
            }
            int stop_requested = 0;
            for (int i = 0; i < n; i++) {
                if (events[i].filter == EVFILT_PROC) {
                    parent_died = 1;
                } else if (events[i].filter == EVFILT_READ &&
                           (int)events[i].ident == stop_fd) {
                    stop_requested = 1;
                }
            }
            if (parent_died || stop_requested) break;
        }
    } else if (pleb_parent_is_dead()) {
        parent_died = 1;
    } else {
        parent_died = pleb_poll_parent_fallback(stop_fd, watched_ppid);
    }
#elif defined(__linux__)
    if (watch_fd >= 0) {
        struct pollfd pfds[2];
        pfds[0].fd = watch_fd;
        pfds[0].events = POLLIN;
        pfds[1].fd = stop_fd;
        pfds[1].events = POLLIN;
        for (;;) {
            pfds[0].revents = 0;
            pfds[1].revents = 0;
            int rc = poll(pfds, 2, -1);
            if (rc < 0) {
                if (errno == EINTR) continue;
                if (getppid() != watched_ppid) {
                    parent_died = 1;
                }
                break;
            }
            if (pfds[0].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) {
                parent_died = 1;
                break;
            }
            if (pfds[1].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) {
                break;
            }
        }
    } else if (pleb_parent_is_dead()) {
        parent_died = 1;
    } else {
        parent_died = pleb_poll_parent_fallback(stop_fd, watched_ppid);
    }
#else
    (void)watch_fd;
    (void)watched_ppid;
#endif

    if (parent_died) {
        pleb_signal_parent_dead();
        pleb_wait_grace_or_escalate(stop_fd, grace_ms);
    }
    return NULL;
}

__attribute__((unused)) static void pleb_stop_parent_watcher(void) {
    if (g_pleb_watcher_started) {
        if (g_pleb_watcher_stop_pipe[1] >= 0) {
            char b = 1;
            ssize_t ignored = write(g_pleb_watcher_stop_pipe[1], &b, 1);
            (void)ignored;
        }
        pthread_join(g_pleb_watcher_thread, NULL);
        g_pleb_watcher_started = 0;
    }
    if (g_pleb_watch_fd >= 0) {
        close(g_pleb_watch_fd);
        g_pleb_watch_fd = -1;
    }
    for (int i = 0; i < 2; i++) {
        if (g_pleb_watcher_stop_pipe[i] >= 0) {
            close(g_pleb_watcher_stop_pipe[i]);
            g_pleb_watcher_stop_pipe[i] = -1;
        }
        if (g_pleb_parent_dead_pipe[i] >= 0) {
            close(g_pleb_parent_dead_pipe[i]);
            g_pleb_parent_dead_pipe[i] = -1;
        }
    }
}

__attribute__((unused)) static void pleb_start_parent_watcher(int grace_ms) {
    __atomic_store_n(&g_pleb_parent_dead, 0, __ATOMIC_RELEASE);
    g_pleb_grace_ms = grace_ms;
    g_pleb_watched_ppid = getppid();
    g_pleb_watch_fd = -1;

    if (pleb_make_cloexec_pipe(g_pleb_watcher_stop_pipe) != 0 ||
        pleb_make_cloexec_pipe(g_pleb_parent_dead_pipe) != 0) {
        pleb_stop_parent_watcher();
        return;
    }

    int already_dead = 0;
    pid_t ppid = g_pleb_watched_ppid;
    if (ppid <= 1) {
        already_dead = 1;
    } else {
#ifdef __APPLE__
        int kq = kqueue();
        if (kq >= 0) {
            pleb_set_fd_cloexec(kq);
            struct kevent kev_stop;
            struct kevent kev_proc;
            EV_SET(&kev_stop, (uintptr_t)g_pleb_watcher_stop_pipe[0], EVFILT_READ,
                   EV_ADD | EV_ENABLE, 0, 0, NULL);
            EV_SET(&kev_proc, (uintptr_t)ppid, EVFILT_PROC,
                   EV_ADD | EV_ENABLE | EV_ONESHOT, NOTE_EXIT, 0, NULL);
            if (kevent(kq, &kev_stop, 1, NULL, 0, NULL) != 0) {
                close(kq);
                kq = -1;
            } else if (kevent(kq, &kev_proc, 1, NULL, 0, NULL) != 0) {
                int err = errno;
                close(kq);
                kq = -1;
                if (err == ESRCH) {
                    already_dead = 1;
                }
            } else if (getppid() != ppid) {
                close(kq);
                kq = -1;
                already_dead = 1;
            }
        }
        g_pleb_watch_fd = kq;
#elif defined(__linux__)
#ifndef SYS_pidfd_open
#define SYS_pidfd_open 434
#endif
        int pfd = (int)syscall(SYS_pidfd_open, ppid, 0u);
        if (pfd >= 0) {
            pleb_set_fd_cloexec(pfd);
            if (getppid() != ppid) {
                close(pfd);
                pfd = -1;
                already_dead = 1;
            }
        } else if (errno == ESRCH) {
            already_dead = 1;
        }
        g_pleb_watch_fd = pfd;
#endif
    }

    if (already_dead) {
        pleb_signal_parent_dead();
        return;
    }

    if (pthread_create(&g_pleb_watcher_thread, NULL, pleb_parent_watcher_main, NULL) == 0) {
        g_pleb_watcher_started = 1;
    } else {
        pleb_stop_parent_watcher();
    }
}

typedef struct {
    int fd;
    char buf[4096];
    size_t pos;
    size_t len;
    int eof;
} PlebFdLineReader;

__attribute__((unused)) static void pleb_fd_line_reader_init(PlebFdLineReader* r, int fd) {
    r->fd = fd;
    r->pos = 0;
    r->len = 0;
    r->eof = 0;
}

static int pleb_fd_wait_readable(int fd, int parent_dead_fd) {
    for (;;) {
        if (pleb_parent_is_dead()) return 0;
        struct pollfd pfds[2];
        nfds_t nfds = 1;
        pfds[0].fd = fd;
        pfds[0].events = POLLIN;
        pfds[0].revents = 0;
        if (parent_dead_fd >= 0) {
            pfds[1].fd = parent_dead_fd;
            pfds[1].events = POLLIN;
            pfds[1].revents = 0;
            nfds = 2;
        }
        int rc = poll(pfds, nfds, 250);
        if (rc < 0) {
            if (errno == EINTR) continue;
            return 0;
        }
        if (pleb_parent_is_dead()) return 0;
        if (nfds == 2 && (pfds[1].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL))) {
            return 0;
        }
        if (rc > 0 && (pfds[0].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL))) {
            return 1;
        }
    }
}

__attribute__((unused)) static int pleb_read_line_interruptible(
    PlebFdLineReader* r,
    int parent_dead_fd,
    char** out_buf,
    size_t max_bytes,
    int* out_too_long
) {
    *out_buf = NULL;
    *out_too_long = 0;
    if (!r || r->eof || pleb_parent_is_dead()) return 0;

    size_t cap = 512;
    size_t len = 0;
    char* line = (char*)malloc(cap);
    if (!line) return 0;
    int draining_long = 0;

    for (;;) {
        if (r->pos == r->len) {
            if (!pleb_fd_wait_readable(r->fd, parent_dead_fd)) {
                free(line);
                return 0;
            }
            ssize_t n = read(r->fd, r->buf, sizeof(r->buf));
            if (n < 0) {
                if (errno == EINTR) continue;
                free(line);
                return 0;
            }
            if (n == 0) {
                r->eof = 1;
                break;
            }
            r->pos = 0;
            r->len = (size_t)n;
        }

        while (r->pos < r->len) {
            char ch = r->buf[r->pos++];
            if (ch == '\n') {
                if (draining_long) {
                    free(line);
                    return 1;
                }
                while (len > 0 && line[len - 1] == '\r') {
                    len--;
                }
                line[len] = '\0';
                *out_buf = line;
                return 1;
            }
            if (draining_long) {
                continue;
            }
            if (len >= max_bytes) {
                *out_too_long = 1;
                draining_long = 1;
                continue;
            }
            if (len + 2 > cap) {
                size_t next_cap = cap * 2;
                if (next_cap > max_bytes + 1) next_cap = max_bytes + 1;
                char* grown = (char*)realloc(line, next_cap);
                if (!grown) {
                    free(line);
                    return 0;
                }
                line = grown;
                cap = next_cap;
            }
            line[len++] = ch;
        }
    }

    if (draining_long) {
        free(line);
        return 1;
    }
    if (len == 0) {
        free(line);
        return 0;
    }
    while (len > 0 && line[len - 1] == '\r') {
        len--;
    }
    line[len] = '\0';
    *out_buf = line;
    return 1;
}

#endif

#endif
