//! Pure policy controls. No DNS, live interface enumeration or browser startup.
#[path = "common/state_dir.rs"]
mod state_dir;

// Exercise the production classifier without adding public library entry points.
#[path = "../src/net_identity/destination.rs"]
mod destination;

use destination::{answer_kind, reserved, Kind};
use state_dir::TempStateDir;
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::process::Command;

const POLICY: &str = include_str!("../data/destination-policy.txt");
const ROOT: &str = env!("CARGO_MANIFEST_DIR");

#[test]
fn destination_tables_are_exactly_reproducible() {
    let check = Command::new("python3")
        .current_dir(ROOT)
        .args(["scripts/generate-destination-policy.py", "--check"])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
}

fn boundary_cases() -> BTreeSet<IpAddr> {
    let mut cases = BTreeSet::new();
    for line in POLICY.lines() {
        let Some((ip, length)) = line
            .split_whitespace()
            .next()
            .and_then(|v| v.split_once('/'))
        else {
            continue;
        };
        let prefix = length.parse::<u32>().unwrap();
        let (start, width) = match ip.parse::<IpAddr>().unwrap() {
            IpAddr::V4(ip) => (u128::from(u32::from(ip)), 32),
            IpAddr::V6(ip) => (u128::from(ip), 128),
        };
        let maximum = u128::MAX >> (128 - width);
        let end = start | maximum.checked_shr(prefix).unwrap_or(0);
        for n in [
            start.saturating_sub(1),
            start,
            end,
            end.saturating_add(1).min(maximum),
        ] {
            if width == 32 {
                let ip = Ipv4Addr::from(n as u32);
                cases.insert(IpAddr::V4(ip));
                cases.insert(IpAddr::V6(ip.to_ipv6_mapped()));
                cases.insert(IpAddr::V6(Ipv6Addr::from((0x0064_ff9b_u128 << 96) | n)));
            } else {
                cases.insert(IpAddr::V6(Ipv6Addr::from(n)));
            }
        }
    }
    cases
}

const HARNESS: &str = r#"
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <stdio.h>
#include "ssrf.h"

static unsigned int checked;
static int detached(int family, const void* ip) {
    assert(ip && (family == AF_INET || family == AF_INET6));
    checked = family == AF_INET ? 4u : 6u;
    return 0;
}
static int attached(int family, const void* ip) {
    (void)detached(family, ip);
    return 1;
}
int main(int argc, char** argv) {
    printf("%u %u\n", PLEB_ATTACHED_V4, PLEB_ATTACHED_V6);
    for (int i = 1; i < argc; i++) {
        const char* token = argv[i];
        if (*token == '@') {
            printf("%d\n", pleb_reserved_name(token + 1));
            continue;
        }
        const int family = strchr(token, ':') ? AF_INET6 : AF_INET;
        struct in_addr v4;
        struct in6_addr v6;
        void* ip = family == AF_INET ? (void*)&v4 : (void*)&v6;
        assert(inet_pton(family, token, ip) == 1);
        int reserved = family == AF_INET ? pleb_is_private_ipv4(&v4) : pleb_is_private_ipv6(&v6);
        checked = 0;
        unsigned int first = pleb_address_kind_with(family, ip, detached);
        unsigned int before = checked;
        checked = 0;
        unsigned int second = pleb_address_kind_with(family, ip, attached);
        printf("%d %u %u %u %u\n", reserved, first, second, before, checked);
    }
    for (unsigned int from = 0; from < 16; from++)
        for (unsigned int to = 0; to < 16; to++)
            printf("%d\n", pleb_kinds_allow(from, to));
    return 0;
}
"#;

#[test]
fn both_callers_agree_at_every_boundary_and_recheck_public_answers() {
    let dir = TempStateDir::new();
    let source = dir.join("destinations.c");
    let binary = dir.join("destinations");
    std::fs::write(&source, HARNESS).unwrap();
    let cc = Command::new("cc")
        .args(["-std=c99", "-Wall", "-Wextra", "-Werror", "-pedantic", "-I"])
        .arg(Path::new(ROOT).join("cef"))
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap();
    assert!(
        cc.status.success(),
        "{}",
        String::from_utf8_lossy(&cc.stderr)
    );

    let addresses = boundary_cases();
    let hosts = [
        ("localhost", true),
        ("a.localhost", true),
        ("other.local", true),
        ("other.internal", true),
        ("local", false),
        ("internal", false),
        ("notlocalhost", false),
        ("localhost.example", false),
    ];
    let out = Command::new(binary)
        .args(addresses.iter().map(IpAddr::to_string))
        .args(hosts.map(|(name, _)| format!("@{name}")))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let mut lines = text.lines();
    let (v4, v6) = destination::ATTACHED_PREFIX;
    assert_eq!((v4, v6), (16, 48));
    assert_eq!(lines.next().unwrap(), format!("{v4} {v6}"));
    for ip in addresses {
        let mut observed = [0; 2];
        let [first, second] = [false, true].map(|attached| {
            answer_kind(ip, |normalized| {
                observed[usize::from(attached)] = if normalized.is_ipv4() { 4 } else { 6 };
                attached
            }) as u8
        });
        let direct = u8::from(reserved(ip));
        let expected = format!("{direct} {first} {second} {} {}", observed[0], observed[1]);
        assert_eq!(lines.next().unwrap(), expected, "{ip}");
    }
    for (name, blocked) in hosts {
        assert_eq!(destination::reserved_name(name), blocked, "{name}");
        assert_eq!(
            lines.next().unwrap(),
            u8::from(blocked).to_string(),
            "{name}"
        );
    }
    for from in 0..16 {
        for to in 0..16 {
            let allow = to & !(Kind::Public as u8) == 0 || destination::same_kind(from, to);
            assert_eq!(
                lines.next().unwrap(),
                u8::from(allow).to_string(),
                "{from} -> {to}"
            );
        }
    }
    assert_eq!(lines.next(), None);
}

#[test]
fn direct_egress_and_page_answers_keep_their_distinct_policies() {
    use Kind::{LinkLocal, Loopback, Private, Public};
    for (address, blocked, page, attached) in [
        ("198.18.0.1", true, Public, Public),
        ("198.20.0.1", false, Public, Private),
        ("::ffff:93.184.216.34", true, Public, Private),
        ("64:ff9b::7f00:1", true, Loopback, Loopback),
        ("64:ff9b::a9fe:a9fe", true, LinkLocal, LinkLocal),
        ("64:ff9b::a00:1", true, Private, Private),
        ("2001:1::1", false, Public, Private),
        ("2001:1::4", true, Private, Private),
        ("2001:4:112::1", false, Public, Private),
        ("2001:4:113::1", true, Private, Private),
        ("2001:3f::1", false, Public, Private),
        ("2001:40::1", true, Private, Private),
        ("3fff:fff::1", true, Private, Private),
        ("3fff:1000::1", false, Public, Private),
    ] {
        let ip = address.parse().unwrap();
        assert_eq!(reserved(ip), blocked, "{address}");
        assert_eq!(answer_kind(ip, |_| false), page, "{address}");
        assert_eq!(answer_kind(ip, |_| true), attached, "{address}");
    }
}
