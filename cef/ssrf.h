#ifndef PLEB_SSRF_H
#define PLEB_SSRF_H

#include <arpa/inet.h>
#include <ifaddrs.h>
#include <netdb.h>
#include <netinet/in.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/socket.h>

// URL/IP/SSRF helpers shared by the CEF renderer and standalone C/Rust
// differential tests. Intentionally carries zero CEF SDK includes.

static inline int pleb_ascii_lower(unsigned char c) {
    return (c >= 'A' && c <= 'Z') ? (int)(c + ('a' - 'A')) : (int)c;
}

static inline int pleb_streq_ascii_ci(const char* a, const char* b) {
    if (!a || !b) return a == b;
    while (*a && *b) {
        if (pleb_ascii_lower((unsigned char)*a) != pleb_ascii_lower((unsigned char)*b)) return 0;
        a++;
        b++;
    }
    return *a == *b;
}

static inline int pleb_starts_with_ascii_ci(const char* s, const char* prefix) {
    if (!s || !prefix) return 0;
    while (*prefix) {
        if (!*s || pleb_ascii_lower((unsigned char)*s) != pleb_ascii_lower((unsigned char)*prefix)) {
            return 0;
        }
        s++;
        prefix++;
    }
    return 1;
}

static inline int pleb_ends_with_ascii_ci(const char* s, const char* suffix) {
    if (!s || !suffix) return 0;
    size_t slen = strlen(s);
    size_t suflen = strlen(suffix);
    if (slen < suflen) return 0;
    return pleb_streq_ascii_ci(s + (slen - suflen), suffix);
}

static inline int pleb_contains_ascii_ci(const char* haystack, const char* needle) {
    if (!haystack || !needle) return 0;
    if (!needle[0]) return 1;
    size_t nlen = strlen(needle);
    for (const char* p = haystack; *p; p++) {
        size_t i = 0;
        while (i < nlen && p[i] &&
               pleb_ascii_lower((unsigned char)p[i]) == pleb_ascii_lower((unsigned char)needle[i])) {
            i++;
        }
        if (i == nlen) return 1;
        if (!p[i]) break;
    }
    return 0;
}

static inline int pleb_is_private_ipv4(const struct in_addr* addr) {
    if (!addr) return 1;
    uint32_t ip = ntohl(addr->s_addr);
    unsigned int a = (ip >> 24) & 0xffu;
    unsigned int b = (ip >> 16) & 0xffu;
    unsigned int c = (ip >> 8) & 0xffu;
    if (a == 0 || a == 10 || a == 127) return 1;
    if (a == 100 && (b & 0xc0u) == 64) return 1;   // 100.64.0.0/10 (CGNAT)
    if (a == 169 && b == 254) return 1;            // 169.254.0.0/16 (IMDS/link-local)
    if (a == 172 && b >= 16 && b <= 31) return 1;  // 172.16.0.0/12
    if (a == 192 && b == 0 && (c == 0 || c == 2)) return 1;
    if (a == 192 && b == 88 && c == 99) return 1;  // 192.88.99.0/24 (6to4 relay anycast)
    if (a == 192 && b == 168) return 1;            // 192.168.0.0/16
    if (a == 198 && (b == 18 || b == 19)) return 1;
    if (a == 198 && b == 51 && c == 100) return 1;
    if (a == 203 && b == 0 && c == 113) return 1;
    if (a >= 224) return 1;  // multicast + reserved + broadcast
    return 0;
}

static inline int pleb_is_private_ipv6(const struct in6_addr* addr) {
    if (!addr) return 1;
    uint16_t s[8];
    for (int i = 0; i < 8; i++) {
        s[i] = (uint16_t)(((uint16_t)addr->s6_addr[i * 2] << 8) |
                          (uint16_t)addr->s6_addr[i * 2 + 1]);
    }
    if ((s[0] & 0xe000u) != 0x2000u) {
        return 1;
    }
    if (s[0] == 0x2001u && s[1] == 0x0001u && s[2] == 0 && s[3] == 0 &&
        s[4] == 0 && s[5] == 0 && s[6] == 0 && (s[7] >= 1 && s[7] <= 3)) {
        return 0;
    }
    if (s[0] == 0x2001u && s[1] == 0x0003u) return 0;
    if (s[0] == 0x2001u && s[1] == 0x0004u && s[2] == 0x0112u) return 0;
    if (s[0] == 0x2001u && s[1] >= 0x0030u && s[1] <= 0x003fu) return 0;
    if (s[0] == 0x2001u && (s[1] <= 0x01ffu || s[1] == 0x0db8u)) return 1;
    if (s[0] == 0x2002u) return 1;
    if (s[0] == 0x3fffu && s[1] <= 0x0fffu) return 1;
    return 0;
}

// An address that is public by its number can still lead back to this computer
// or a network it is directly attached to. The interfaces are read on every
// call, because temporary IPv6 addresses change. If they cannot be read, the
// answer is yes. Must match Rust `src/policy/attached.rs`.
static inline int pleb_is_attached(int family, const void* ip) {
    const unsigned int point_to_point = 0x10;  // IFF_POINTOPOINT, hidden by _POSIX_C_SOURCE
    const size_t start = family == AF_INET ? offsetof(struct sockaddr_in, sin_addr)
                                           : offsetof(struct sockaddr_in6, sin6_addr);
    const size_t width = family == AF_INET ? 4 : 16;
    const unsigned int widest = family == AF_INET ? 16 : 48;
    const unsigned char* want = (const unsigned char*)ip;
    struct ifaddrs* first = NULL;
    if (getifaddrs(&first) != 0) return 1;

    int attached = 0;
    for (const struct ifaddrs* i = first; i && !attached; i = i->ifa_next) {
        if (!i->ifa_addr || i->ifa_addr->sa_family != family) continue;
        const unsigned char* own = (const unsigned char*)i->ifa_addr + start;
        if (memcmp(own, want, width) == 0) {
            attached = 1;
            break;
        }
        if ((i->ifa_flags & point_to_point) || !i->ifa_netmask) continue;

        const unsigned char* mask = (const unsigned char*)i->ifa_netmask;
        size_t end = start + width;
#ifdef __APPLE__
        // macOS leaves out the zero bytes at the end of an IPv4 netmask.
        if (i->ifa_netmask->sa_len < end) end = i->ifa_netmask->sa_len;
#endif
        unsigned int prefix = 0;
        int same = 1;
        for (size_t at = start; at < end; at++) {
            unsigned int ones = 0;
            while (ones < 8 && (mask[at] & (0x80u >> ones))) ones++;
            unsigned int keep = (0xff00u >> ones) & 0xffu;
            if ((own[at - start] ^ want[at - start]) & keep) same = 0;
            prefix += ones;
            if (ones < 8) break;
        }
        attached = same && prefix >= widest;
    }
    freeifaddrs(first);
    return attached;
}

// What the addresses of a host lead to, as a set.
enum {
    PLEB_KIND_PUBLIC = 1,
    PLEB_KIND_LOOPBACK = 2,
    PLEB_KIND_LINK_LOCAL = 4,
    PLEB_KIND_PRIVATE = 8,
};

// Must match `local_kind` in Rust `src/policy/source.rs`, which explains why
// 198.18.0.0/15 and 64:ff9b::/96 stand for public sites here.
static inline unsigned int pleb_address_kind(int family, const void* ip) {
    struct in_addr v4;
    if (family == AF_INET6) {
        static const unsigned char mapped[12] = {0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff};
        static const unsigned char nat64[12] = {0, 0x64, 0xff, 0x9b};
        static const unsigned char zero[15] = {0};
        const unsigned char* b = (const unsigned char*)ip;
        if (memcmp(b, mapped, 12) != 0 && memcmp(b, nat64, 12) != 0) {
            if (memcmp(b, zero, 15) == 0 && b[15] <= 1) return PLEB_KIND_LOOPBACK;
            if (b[0] == 0xfe && (b[1] & 0xc0u) == 0x80u) return PLEB_KIND_LINK_LOCAL;
            struct in6_addr v6;
            memcpy(&v6, ip, sizeof(v6));
            return pleb_is_private_ipv6(&v6) || pleb_is_attached(AF_INET6, &v6)
                       ? PLEB_KIND_PRIVATE
                       : PLEB_KIND_PUBLIC;
        }
        memcpy(&v4, b + 12, sizeof(v4));
    } else {
        memcpy(&v4, ip, sizeof(v4));
    }
    unsigned char o[4];
    memcpy(o, &v4, sizeof(o));
    if (o[0] == 198 && (o[1] == 18 || o[1] == 19)) return PLEB_KIND_PUBLIC;
    if (o[0] == 0 || o[0] == 127) return PLEB_KIND_LOOPBACK;
    if (o[0] == 169 && o[1] == 254) return PLEB_KIND_LINK_LOCAL;
    return pleb_is_private_ipv4(&v4) || pleb_is_attached(AF_INET, &v4) ? PLEB_KIND_PRIVATE
                                                                       : PLEB_KIND_PUBLIC;
}

// Looks `host` up and may block. 0 means that it has no known address.
static inline unsigned int pleb_host_kinds(const char* host) {
    struct addrinfo hints;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    struct addrinfo* found = NULL;
    if (getaddrinfo(host, NULL, &hints, &found) != 0) return 0;
    unsigned int kinds = 0;
    for (const struct addrinfo* i = found; i; i = i->ai_next) {
        if (i->ai_family == AF_INET) {
            const struct sockaddr_in* a = (const struct sockaddr_in*)(const void*)i->ai_addr;
            kinds |= pleb_address_kind(AF_INET, &a->sin_addr);
        } else if (i->ai_family == AF_INET6) {
            const struct sockaddr_in6* a = (const struct sockaddr_in6*)(const void*)i->ai_addr;
            kinds |= pleb_address_kind(AF_INET6, &a->sin6_addr);
        }
    }
    freeaddrinfo(found);
    return kinds;
}

// Whether a page on a host with kinds `from` may use a host with kinds `to`.
// Must match `leads_to_local` and `reaches_same_kind` in Rust.
static inline int pleb_kinds_allow(unsigned int from, unsigned int to) {
    unsigned int local = to & ~(unsigned int)PLEB_KIND_PUBLIC;
    if (!local) return 1;
    return from != 0 && !(from & PLEB_KIND_PUBLIC) && !(local & ~from);
}

// Strict RFC 3986 / Rust-identical canonical dotted-quad IPv4 parser.
// Rejects leading zeros (e.g. "0177.0.0.1", which macOS inet_pton parses as
// decimal 177.0.0.1 while Chromium/WHATWG parses as octal 127.0.0.1).
static inline int pleb_parse_strict_ipv4(const char* s, struct in_addr* out) {
    if (!s || !out) return 0;
    uint32_t octets[4];
    const char* p = s;
    for (int i = 0; i < 4; i++) {
        if (*p < '0' || *p > '9') return 0;
        if (*p == '0' && (p[1] >= '0' && p[1] <= '9')) return 0;
        unsigned int val = 0;
        int digits = 0;
        while (*p >= '0' && *p <= '9') {
            val = val * 10u + (unsigned int)(*p - '0');
            if (val > 255u) return 0;
            p++;
            digits++;
            if (digits > 3) return 0;
        }
        octets[i] = val;
        if (i < 3) {
            if (*p != '.') return 0;
            p++;
        }
    }
    if (*p != '\0') return 0;
    uint32_t host_order =
        (octets[0] << 24) | (octets[1] << 16) | (octets[2] << 8) | octets[3];
    out->s_addr = htonl(host_order);
    return 1;
}

static inline int pleb_parse_strict_ipv6(const char* s, struct in6_addr* out) {
    if (!s || !out) return 0;
    if (strchr(s, '.') != NULL) {
        const char* last_colon = strrchr(s, ':');
        struct in_addr embedded_v4;
        if (!last_colon || !pleb_parse_strict_ipv4(last_colon + 1, &embedded_v4)) {
            return 0;
        }
    }
    return inet_pton(AF_INET6, s, out) == 1;
}

// Reject ambiguous numeric/hex/octal/shorthand IPv4 encodings (e.g. 2130706433,
// 0x7f000001, 0177.0.0.1, 127.1). Must match Rust `src/policy/source.rs`.
static inline int pleb_is_ambiguous_numeric_ipv4(const char* norm, size_t len) {
    if (!norm || len == 0) return 0;
    for (size_t i = 0; i < len; i++) {
        unsigned char ch = (unsigned char)norm[i];
        if (!((ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'f') || ch == 'x' || ch == '.')) {
            return 0;
        }
    }
    const char* last_dot = strrchr(norm, '.');
    const char* tld = last_dot ? (last_dot + 1) : norm;
    return (tld[0] >= '0' && tld[0] <= '9') ? 1 : 0;
}

// Returns 1 if `raw_host` is local, private, reserved, empty, malformed, or
// an ambiguous numeric IPv4 encoding; returns 0 only for public hosts.
// Must remain behaviorally identical to `pleb::policy::is_local_or_private_host`.
static inline int pleb_is_local_or_private_host(const char* raw_host) {
    if (!raw_host || !raw_host[0]) return 1;
    const char* start = raw_host;
    size_t len = strlen(raw_host);

    int bracketed = 0;
    if (len >= 2 && start[0] == '[' && start[len - 1] == ']') {
        bracketed = 1;
        start++;
        len -= 2;
    }
    // Fail closed on repeated, nested, or unmatched brackets (e.g. "[[::1]]", "[::1").
    for (size_t i = 0; i < len; i++) {
        if (start[i] == '[' || start[i] == ']') return 1;
    }

    if (!bracketed) {
        while (len > 0 && start[len - 1] == '.') {
            len--;
        }
    }
    if (len == 0 || len >= 256) return 1;

    char norm[256];
    int has_colon = 0;
    for (size_t i = 0; i < len; i++) {
        unsigned char ch = (unsigned char)start[i];
        if (ch <= 0x20 || ch == 0x7f) return 1;
        if (ch == ':') has_colon = 1;
        norm[i] = (char)pleb_ascii_lower(ch);
    }
    norm[len] = '\0';

    if (bracketed) {
        struct in6_addr v6;
        if (pleb_parse_strict_ipv6(norm, &v6)) {
            return pleb_is_private_ipv6(&v6) || pleb_is_attached(AF_INET6, &v6);
        }
        return 1;
    }

    if (strcmp(norm, "localhost") == 0 ||
        pleb_ends_with_ascii_ci(norm, ".localhost") ||
        pleb_ends_with_ascii_ci(norm, ".local") ||
        pleb_ends_with_ascii_ci(norm, ".internal")) {
        return 1;
    }

    struct in_addr v4;
    if (pleb_parse_strict_ipv4(norm, &v4)) {
        return pleb_is_private_ipv4(&v4) || pleb_is_attached(AF_INET, &v4);
    }
    struct in6_addr v6;
    if (pleb_parse_strict_ipv6(norm, &v6)) {
        return pleb_is_private_ipv6(&v6) || pleb_is_attached(AF_INET6, &v6);
    }
    if (has_colon) {
        // Unparsed colon (e.g. IPv6 zone ID or unstripped host:port) fails closed.
        return 1;
    }
    if (pleb_is_ambiguous_numeric_ipv4(norm, len)) {
        return 1;
    }
    return 0;
}

static inline int pleb_parse_http_host(
    const char* url,
    int* out_has_userinfo,
    char* host_out,
    size_t host_cap) {
    if (out_has_userinfo) *out_has_userinfo = 0;
    if (host_out && host_cap > 0) host_out[0] = '\0';
    if (!url || !host_out || host_cap < 2) return 0;

    const char* rest = NULL;
    if (pleb_starts_with_ascii_ci(url, "http://")) {
        rest = url + 7;
    } else if (pleb_starts_with_ascii_ci(url, "https://")) {
        rest = url + 8;
    } else {
        return 0;
    }

    const char* auth_end = rest;
    while (*auth_end && *auth_end != '/' && *auth_end != '?' && *auth_end != '#') {
        auth_end++;
    }
    if (auth_end == rest) return 0;

    const char* at = NULL;
    for (const char* p = rest; p < auth_end; p++) {
        if (*p == '@') at = p;
    }
    if (at != NULL) {
        if (out_has_userinfo) *out_has_userinfo = 1;
        return 0;
    }

    const char* host_start = rest;
    const char* host_end = auth_end;
    int bracketed = 0;
    if (*host_start == '[') {
        bracketed = 1;
        const char* close = (const char*)memchr(host_start, ']', (size_t)(auth_end - host_start));
        if (!close) return 0;
        if (close + 1 != auth_end && close[1] != ':') return 0;
        host_start++;
        host_end = close;
    } else {
        for (const char* p = host_start; p < auth_end; p++) {
            if (*p == ':') {
                host_end = p;
                break;
            }
        }
    }

    if (!bracketed) {
        while (host_end > host_start && host_end[-1] == '.') {
            host_end--;
        }
    }
    size_t hlen = (size_t)(host_end - host_start);
    if (hlen == 0 || hlen >= host_cap) return 0;
    for (size_t i = 0; i < hlen; i++) {
        unsigned char ch = (unsigned char)host_start[i];
        if (ch <= 0x20 || ch == 0x7f || ch == '[' || ch == ']') {
            host_out[0] = '\0';
            return 0;
        }
        host_out[i] = (char)pleb_ascii_lower(ch);
    }
    host_out[hlen] = '\0';

    if (bracketed) {
        struct in6_addr v6;
        if (!pleb_parse_strict_ipv6(host_out, &v6)) {
            host_out[0] = '\0';
            return 0;
        }
    }
    return 1;
}

#endif
