#ifndef PLEB_CEF_UTIL_H
#define PLEB_CEF_UTIL_H

#include <stdlib.h>
#include <string.h>

#include "include/capi/cef_app_capi.h"

// Borrowed UTF-16 -> UTF-8 converter (does NOT free `s`).
static char* pleb_cef_string_ref_to_cstr(const cef_string_t* s) {
    if (!s || !s->str || s->length == 0) return NULL;
    char* out = NULL;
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
    return out;
}

// Consuming UTF-16 -> UTF-8 converter (frees userfree `s`).
static char* pleb_cef_string_to_cstr(cef_string_userfree_t s) {
    if (!s) return NULL;
    char* out = pleb_cef_string_ref_to_cstr(s);
    cef_string_userfree_free(s);
    return out;
}

#endif
