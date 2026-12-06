#ifndef PLEB_HELPER_CORE_H
#define PLEB_HELPER_CORE_H

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#ifdef __APPLE__
#include <dlfcn.h>
#endif

#include "browser_environment.h"
#include "include/capi/cef_app_capi.h"
#include "include/capi/cef_command_line_capi.h"
#include "include/capi/cef_process_message_capi.h"
#include "include/capi/cef_render_process_handler_capi.h"
#include "include/capi/cef_values_capi.h"
#include "include/cef_api_hash.h"

// Set to 1 by macOS helper.m once cef_scoped_sandbox_initialize succeeds.
static int g_helper_sandbox_initialized = 0;

// Static handler structs are never heap-freed; release returns 0 ("still alive").
static void CEF_CALLBACK helper_add_ref(cef_base_ref_counted_t* s) { (void)s; }
static int CEF_CALLBACK helper_release(cef_base_ref_counted_t* s) { (void)s; return 0; }
static int CEF_CALLBACK helper_has_one(cef_base_ref_counted_t* s) { (void)s; return 1; }
static int CEF_CALLBACK helper_has_any(cef_base_ref_counted_t* s) { (void)s; return 1; }

static void helper_init_base(cef_base_ref_counted_t* base, size_t size) {
    base->size = size;
    base->add_ref = helper_add_ref;
    base->release = helper_release;
    base->has_one_ref = helper_has_one;
    base->has_at_least_one_ref = helper_has_any;
}

static void helper_execute_js_utf8(cef_frame_t* frame, const char* js) {
    if (!frame || !js || !js[0]) return;
    cef_string_t code = {};
    cef_string_utf8_to_utf16(js, strlen(js), &code);
    cef_string_t url = {};
    cef_string_utf8_to_utf16("", 0, &url);
    frame->execute_java_script(frame, &code, &url, 0);
    cef_string_clear(&code);
    cef_string_clear(&url);
}

static void CEF_CALLBACK helper_on_context_created(
    cef_render_process_handler_t* self,
    cef_browser_t* browser,
    cef_frame_t* frame,
    struct _cef_v8_context_t* context) {
    (void)self; (void)browser; (void)context;

    if (frame) {
        helper_execute_js_utf8(frame, OSR_ENVIRONMENT_JS);
        char* tz_js = pleb_build_timezone_js(getenv("PLEB_TIMEZONE"));
        if (tz_js) {
            helper_execute_js_utf8(frame, tz_js);
            free(tz_js);
        }
    }
}

static char* helper_cef_string_to_cstr(cef_string_userfree_t s) {
    if (!s) return NULL;
    char* out = NULL;
    if (s->str && s->length > 0) {
        cef_string_utf8_t utf8 = {};
        cef_string_utf16_to_utf8(s->str, s->length, &utf8);
        if (utf8.str && utf8.length > 0) {
            out = (char*)malloc(utf8.length + 1);
            if (out) {
                memcpy(out, utf8.str, utf8.length);
                out[utf8.length] = '\0';
            }
        }
        cef_string_utf8_clear(&utf8);
    }
    cef_string_userfree_free(s);
    return out;
}

#ifdef __linux__
static int helper_read_proc_status_int(const char* key, int* out_val) {
    *out_val = -1;
    FILE* f = fopen("/proc/self/status", "r");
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

static void helper_read_ns_id(const char* ns_name, char* buf, size_t cap) {
    char path[128];
    snprintf(path, sizeof(path), "/proc/self/ns/%s", ns_name);
    ssize_t n = readlink(path, buf, cap - 1);
    if (n <= 0) {
        snprintf(buf, cap, "unreadable");
    } else {
        buf[n] = '\0';
    }
}
#endif

static int CEF_CALLBACK helper_on_process_message_received(
    cef_render_process_handler_t* self,
    cef_browser_t* browser,
    cef_frame_t* frame,
    cef_process_id_t source_process,
    cef_process_message_t* message) {
    (void)self;
    (void)browser;
    if (!frame || source_process != PID_BROWSER || !message || !message->get_name) {
        return 0;
    }

    char* msg_name = helper_cef_string_to_cstr(message->get_name(message));
    if (!msg_name || strcmp(msg_name, "pleb.sandbox_probe") != 0) {
        free(msg_name);
        return 0;
    }
    free(msg_name);

    cef_list_value_t* args = message->get_argument_list(message);
    if (!args || args->get_size(args) < 2) {
        if (args) args->base.release(&args->base);
        return 1;
    }

    char* nonce = helper_cef_string_to_cstr(args->get_string(args, 0));
    char* probe_path = helper_cef_string_to_cstr(args->get_string(args, 1));
    args->base.release(&args->base);

    int file_probe_blocked = 0;
    int file_probe_errno = 0;
    if (probe_path && probe_path[0]) {
        errno = 0;
        int fd = open(probe_path, O_RDONLY);
        if (fd >= 0) {
            close(fd);
            file_probe_blocked = 0;
            file_probe_errno = 0;
        } else {
            file_probe_errno = errno;
            file_probe_blocked = (errno == EACCES || errno == EPERM) ? 1 : 0;
        }
    }

    int local_ok = 0;
    const char* platform = "unknown";
    char detail[512];
    detail[0] = '\0';

#ifdef __APPLE__
    platform = "macos_seatbelt";
    const char* seatbelt_label = "unavailable";
    typedef int (*pleb_sandbox_check_fn)(pid_t, const char*, int, ...);
    pleb_sandbox_check_fn check_fn =
        (pleb_sandbox_check_fn)dlsym(RTLD_DEFAULT, "sandbox_check");
    if (check_fn && probe_path && probe_path[0]) {
        // SANDBOX_FILTER_PATH (1) | SANDBOX_CHECK_NO_REPORT (0x40000000)
        int sb_rc = check_fn(getpid(), "file-read-data", 1 | 0x40000000, probe_path);
        if (sb_rc == 1) {
            seatbelt_label = "denied";
        } else if (sb_rc == 0) {
            seatbelt_label = "allowed";
        } else {
            seatbelt_label = "error";
        }
    }
    local_ok = (g_helper_sandbox_initialized == 1 && file_probe_blocked == 1) ? 1 : 0;
    snprintf(
        detail,
        sizeof(detail),
        "helper_init=%d;file_probe=%s(%d);seatbelt=%s",
        g_helper_sandbox_initialized,
        file_probe_blocked ? "blocked" : "unblocked",
        file_probe_errno,
        seatbelt_label
    );
#elif defined(__linux__)
    platform = "linux_namespace_seccomp";
    int nnp = -1;
    int seccomp = -1;
    int filters = -1;
    helper_read_proc_status_int("NoNewPrivs", &nnp);
    helper_read_proc_status_int("Seccomp", &seccomp);
    helper_read_proc_status_int("Seccomp_filters", &filters);
    char userns[64];
    char pidns[64];
    char netns[64];
    helper_read_ns_id("user", userns, sizeof(userns));
    helper_read_ns_id("pid", pidns, sizeof(pidns));
    helper_read_ns_id("net", netns, sizeof(netns));
    local_ok = (file_probe_blocked == 1 && nnp == 1 && seccomp == 2) ? 1 : 0;
    snprintf(
        detail,
        sizeof(detail),
        "nnp=%d;seccomp=%d;filters=%d;userns=%s;pidns=%s;netns=%s;file_probe=%s(%d)",
        nnp,
        seccomp,
        filters,
        userns,
        pidns,
        netns,
        file_probe_blocked ? "blocked" : "unblocked",
        file_probe_errno
    );
#else
    snprintf(
        detail,
        sizeof(detail),
        "file_probe=%s(%d)",
        file_probe_blocked ? "blocked" : "unblocked",
        file_probe_errno
    );
#endif

    cef_string_t reply_name = {};
    cef_string_utf8_to_utf16("pleb.sandbox_report", 19, &reply_name);
    cef_process_message_t* reply = cef_process_message_create(&reply_name);
    cef_string_clear(&reply_name);
    if (reply) {
        cef_list_value_t* rargs = reply->get_argument_list(reply);
        if (rargs) {
            cef_string_t s_nonce = {};
            const char* n_str = nonce ? nonce : "";
            cef_string_utf8_to_utf16(n_str, strlen(n_str), &s_nonce);
            rargs->set_string(rargs, 0, &s_nonce);
            cef_string_clear(&s_nonce);

            rargs->set_int(rargs, 1, local_ok);

            cef_string_t s_platform = {};
            cef_string_utf8_to_utf16(platform, strlen(platform), &s_platform);
            rargs->set_string(rargs, 2, &s_platform);
            cef_string_clear(&s_platform);

            rargs->set_int(rargs, 3, file_probe_blocked);
            rargs->set_int(rargs, 4, file_probe_errno);
            rargs->set_int(rargs, 5, (int)getpid());

            cef_string_t s_detail = {};
            cef_string_utf8_to_utf16(detail, strlen(detail), &s_detail);
            rargs->set_string(rargs, 6, &s_detail);
            cef_string_clear(&s_detail);

            rargs->base.release(&rargs->base);
        }
        frame->send_process_message(frame, PID_BROWSER, reply);
    }

    free(nonce);
    free(probe_path);
    return 1;
}

static cef_render_process_handler_t g_helper_render_process_handler;

static cef_render_process_handler_t* CEF_CALLBACK helper_get_render_process_handler(
    cef_app_t* self) {
    (void)self;
    return &g_helper_render_process_handler;
}

static cef_app_t g_helper_app;

static void helper_append_switch_if_missing(cef_command_line_t* cmd, const char* name) {
    if (!cmd || !name || !name[0]) return;
    cef_string_t sw = {};
    cef_string_utf8_to_utf16(name, strlen(name), &sw);
    if (cmd->has_switch && cmd->append_switch && !cmd->has_switch(cmd, &sw)) {
        cmd->append_switch(cmd, &sw);
    }
    cef_string_clear(&sw);
}

static void helper_append_switch_value_if_missing(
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

static void CEF_CALLBACK helper_on_before_command_line_processing(
    cef_app_t* self,
    const cef_string_t* process_type,
    cef_command_line_t* command_line) {
    (void)self;
    (void)process_type;
    if (!command_line || !command_line->is_valid || !command_line->is_valid(command_line)) return;
#ifdef __APPLE__
    helper_append_switch_if_missing(command_line, "use-mock-keychain");
#endif
    helper_append_switch_value_if_missing(command_line, "password-store", "basic");
}

static int pleb_run_helper_process(int argc, char* argv[]) {
    cef_api_hash(CEF_API_VERSION, 0);

    helper_init_base(&g_helper_render_process_handler.base,
                     sizeof(cef_render_process_handler_t));
    g_helper_render_process_handler.on_context_created = helper_on_context_created;
    g_helper_render_process_handler.on_process_message_received =
        helper_on_process_message_received;

    helper_init_base(&g_helper_app.base, sizeof(cef_app_t));
    g_helper_app.on_before_command_line_processing = helper_on_before_command_line_processing;
    g_helper_app.get_render_process_handler = helper_get_render_process_handler;

    cef_main_args_t main_args = { .argc = argc, .argv = argv };
    return cef_execute_process(&main_args, &g_helper_app, NULL);
}

#endif
