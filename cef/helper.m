// pleb-renderer Helper (macOS): sandboxed CEF subprocess entry point.

#include <stdio.h>
#import <Cocoa/Cocoa.h>

#include "include/cef_sandbox_mac.h"
#include "include/wrapper/cef_library_loader.h"
#include "helper_core.h"

int main(int argc, char* argv[]) {
    // Initialize the macOS Seatbelt sandbox BEFORE loading the CEF framework.
    void* sandbox_ctx = cef_scoped_sandbox_initialize(argc, argv);
    if (!sandbox_ctx) {
        fprintf(stderr, "pleb-renderer Helper: failed to initialize macOS Seatbelt sandbox\n");
        return 1;
    }
    g_helper_sandbox_initialized = 1;

    // Dynamically load Chromium Embedded Framework after sandbox initialization.
    void* lib_loader = cef_scoped_library_loader_create(1);
    if (!lib_loader) {
        fprintf(stderr, "pleb-renderer Helper: failed to load CEF framework dynamically\n");
        cef_scoped_sandbox_destroy(sandbox_ctx);
        return 1;
    }

    int exit_code = 1;
    @autoreleasepool {
        exit_code = pleb_run_helper_process(argc, argv);
    }

    cef_scoped_library_loader_free(lib_loader);
    cef_scoped_sandbox_destroy(sandbox_ctx);
    return exit_code;
}
