// Linux CEF process-ownership experiment. Only the generated data pages below
// are loaded. Run via slots.py in a private PID and network namespace.
#define _GNU_SOURCE
#include <limits.h>
#include <poll.h>
#include "renderer_core.h"
#include "include/capi/cef_request_context_handler_capi.h"

enum { MAX_SLOTS = 4, PAYLOAD = 8192, FAULT = 6 };
typedef struct {
    cef_browser_t *browser;
    cef_request_context_t *context;
    int id, slot, round;
    enum { IDLE, LOADING, ACTIVE, CLOSED } phase;
} Slot;

static Slot slots[MAX_SLOTS];
static int width, closed;

static void check(int ok, const char *step) {
    if (!ok) {
        fprintf(stderr, "slots failed during %s\n", step);
        exit(2);
    }
}

static void put(cef_string_t *out, const char *s) {
    check(cef_string_utf8_to_utf16(s, strlen(s), out), "string conversion");
}

static Slot *lookup(cef_browser_t *browser) {
    int id = browser->get_identifier(browser);
    for (int i = 0; i < width; i++)
        if (slots[i].id == id) return &slots[i];
    check(0, "unexpected browser");
    return NULL;
}

static int CEF_CALLBACK receipt(cef_display_handler_t *self, cef_browser_t *browser,
        cef_log_severity_t level, const cef_string_t *message, const cef_string_t *source, int line) {
    (void)self; (void)level; (void)source; (void)line;
    Slot *s = lookup(browser);
    char *text = pleb_cef_string_ref_to_cstr(message);
    char prefix[64];
    int len = snprintf(prefix, sizeof(prefix), "slot-%d-%d-", s->slot, s->round);
    check(text && !strncmp(prefix, text, len), "browser and generation identity");
    char *payload = text + len;
    if (!strcmp(payload, "begin")) {
        check(s->phase == LOADING, "one begin");
        s->phase = ACTIVE;
        printf("begin %d %d\n", s->slot, s->round);
    } else {
        check(s->phase == ACTIVE && strlen(payload) == PAYLOAD, "complete reply");
        for (int j = 0; j < PAYLOAD; j++)
            check(payload[j] == 'A' + s->slot, "DOM content");
        s->phase = IDLE;
        printf("done %d %d\n", s->slot, s->round);
    }
    free(text);
    fflush(stdout);
    browser->base.release(&browser->base);
    return 1;
}

static void CEF_CALLBACK closing(cef_life_span_handler_t *self, cef_browser_t *browser) {
    (void)self;
    Slot *s = lookup(browser);
    check(s->phase == IDLE, "shutdown");
    s->phase = CLOSED;
    closed++;
    browser->base.release(&browser->base);
}

static int ready;
static cef_request_context_handler_t context_handler;
static void CEF_CALLBACK initialized(cef_request_context_handler_t *self, cef_request_context_t *ctx) {
    (void)self;
    ready = 1;
    ctx->base.base.release(&ctx->base.base);
}

// CEF consumes a reference to each non-self ref-counted argument.
static cef_request_context_t *pass_context(cef_request_context_t *ctx) {
    ctx->base.base.add_ref(&ctx->base.base);
    return ctx;
}

static void open_slot(Slot *s, int index) {
    cef_request_context_settings_t settings = {.size = sizeof(settings)};
    ready = 0;
    s->context = cef_request_context_create_context(&settings, &context_handler);
    check(s->context != NULL, "private context");
    while (!ready) {
        cef_do_message_loop_work();
        usleep(1000);
    }
    for (int i = 0; i < index; i++)
        check(!s->context->is_sharing_with(s->context, pass_context(slots[i].context)), "distinct contexts");
    cef_window_info_t window = {.size = sizeof(window), .windowless_rendering_enabled = 1};
    cef_browser_settings_t options = {.size = sizeof(options), .windowless_frame_rate = 1};
    cef_string_t url = {0};
    put(&url, "about:blank");
    s->browser = cef_browser_host_create_browser_sync(&window, &g_client, &url, &options,
                                                      NULL, pass_context(s->context));
    cef_string_clear(&url);
    check(s->browser != NULL, "create");
    s->id = s->browser->get_identifier(s->browser);
    check(s->id > 0, "identifier");
    cef_browser_host_t *host = s->browser->get_host(s->browser);
    check(host != NULL, "host");
    cef_request_context_t *actual = host->get_request_context(host);
    check(actual != NULL, "context");
    check(actual->is_same(actual, pass_context(s->context)), "browser context");
    actual->base.base.release(&actual->base.base);
    host->base.release(&host->base);
}

static void run(Slot *s, char command) {
    cef_frame_t *frame = s->browser->get_main_frame(s->browser);
    check(frame != NULL, "main frame");
    cef_string_t value = {0};
    if (command == 'g') {
        check(s->phase == ACTIVE && s->round == FAULT, "release held page");
        put(&value, "window.finish()");
        frame->execute_java_script(frame, &value, NULL, 0);
    } else {
        check(s->phase == IDLE && command >= '1' && command <= '7', "round order");
        s->phase = LOADING;
        s->round = command - '0';
        char page[1024];
        int len = snprintf(page, sizeof(page),
            "data:text/html,<main></main><script>"
            "const tag='slot-%d-%d-',node=document.querySelector('main');"
            "node.textContent='%c'.repeat(%d);"
            "window.finish=()=>console.log(tag+node.innerText);"
            "console.log(tag+'begin');%s</script>",
            s->slot, s->round, 'A' + s->slot, PAYLOAD,
            s->round == FAULT ? "" : "setTimeout(window.finish,4);");
        check(len > 0 && len < (int)sizeof(page), "fixture");
        put(&value, page);
        frame->load_url(frame, &value);
    }
    cef_string_clear(&value);
    frame->base.release(&frame->base);
}

int main(int argc, char **argv) {
    check(argc == 5 && getppid() == 1 && getuid() != 0, "namespace driver");
    int first = atoi(argv[3]);
    width = atoi(argv[4]);
    check(first >= 0 && width > 0 && first + width <= MAX_SLOTS, "slot bounds");
    char *args[] = {argv[0], "--disable-gpu", "--disable-gpu-compositing",
                    "--ozone-platform=headless", "--mute-audio", "--password-store=basic", NULL};
    cef_main_args_t main_args = {.argc = 6, .argv = args};
    cef_api_hash(CEF_API_VERSION, 0);
    pleb_init_cef_app();
    check(cef_execute_process(&main_args, &g_app, NULL) < 0, "browser process");
    // Reuse the app, helper and offscreen view. No navigation through the
    // shipping single-browser driver and no caller-supplied URLs or scripts.
    pleb_init_cef_handlers();
    init_base(&context_handler.base, sizeof(context_handler));
    context_handler.on_request_context_initialized = initialized;
    g_client.get_load_handler = NULL;
    g_client.get_request_handler = NULL;
    g_life_span_handler.on_after_created = NULL;
    g_life_span_handler.on_before_close = closing;
    g_display_handler.on_console_message = receipt;
    cef_settings_t settings = {.size = sizeof(settings), .windowless_rendering_enabled = 1,
                               .log_severity = LOGSEVERITY_ERROR, .no_sandbox = 0};
    char path[PATH_MAX];
    check(snprintf(path, sizeof(path), "%s/pleb-helper", argv[1]) < PATH_MAX, "helper");
    put(&settings.browser_subprocess_path, path);
    put(&settings.resources_dir_path, argv[1]);
    check(snprintf(path, sizeof(path), "%s/locales", argv[1]) < PATH_MAX, "locales");
    put(&settings.locales_dir_path, path);
    put(&settings.root_cache_path, argv[2]);
    check(cef_initialize(&main_args, &settings, &g_app, NULL), "initialize");
    cef_string_clear(&settings.browser_subprocess_path);
    cef_string_clear(&settings.resources_dir_path);
    cef_string_clear(&settings.locales_dir_path);
    cef_string_clear(&settings.root_cache_path);
    for (int i = 0; i < width; i++) {
        slots[i].slot = first + i;
        open_slot(&slots[i], i);
    }
    struct pollfd input = {.fd = STDIN_FILENO, .events = POLLIN};
    for (;;) {
        cef_do_message_loop_work();
        if (poll(&input, 1, 1) < 1) continue;
        char command;
        if (read(STDIN_FILENO, &command, 1) != 1 || command == 'q') break;
        for (int i = 0; i < width; i++) run(&slots[i], command);
    }
    for (int i = 0; i < width; i++) {
        cef_browser_t *browser = slots[i].browser;
        cef_browser_host_t *host = browser->get_host(browser);
        host->close_browser(host, 1);
        host->base.release(&host->base);
    }
    while (closed < width) {
        cef_do_message_loop_work();
        usleep(1000);
    }
    for (int i = 0; i < width; i++) {
        Slot *s = &slots[i];
        s->browser->base.release(&s->browser->base);
        s->context->base.base.release(&s->context->base.base);
    }
    cef_shutdown();
    return 0;
}
