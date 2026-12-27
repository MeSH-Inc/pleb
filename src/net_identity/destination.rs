//! The static destination table is generated together with its C counterpart.
//! Numeric eligibility and page destinations have different meanings. In
//! particular, an address supplied by a proxy resolver need not be a public
//! numeric destination. Interface state is supplied by the caller at use time.

use std::net::IpAddr;

#[path = "destination_rules.rs"]
mod rules;

pub(super) const ATTACHED_PREFIX: (u32, u32) = rules::ATTACHED_PREFIX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    Public,
    Private,
    Loopback,
    LinkLocal,
    Proxy,
    Embedded,
}

/// Bit values match the C renderer's DNS answer sets.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Public = 1,
    Loopback = 2,
    LinkLocal = 4,
    Private = 8,
}

fn rule(ip: IpAddr) -> Rule {
    // Longest prefixes come first, including exceptions to broader rules.
    match ip {
        IpAddr::V4(v4) => rules::V4.iter().find_map(|&(net, prefix, action)| {
            ((u32::from(v4) ^ net).leading_zeros() >= prefix).then_some(action)
        }),
        IpAddr::V6(v6) => rules::V6.iter().find_map(|&(net, prefix, action)| {
            ((u128::from(v6) ^ net).leading_zeros() >= prefix).then_some(action)
        }),
    }
    .unwrap_or(Rule::Private)
}

pub(super) fn reserved(ip: IpAddr) -> bool {
    rule(ip) != Rule::Public
}

/// Called after the caller has normalized case and trailing dots.
pub(super) fn reserved_name(name: &str) -> bool {
    rules::NAMES.contains(&name) || rules::SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

pub(super) fn answer_kind(ip: IpAddr, attached: impl FnOnce(IpAddr) -> bool) -> Kind {
    let (ip, action) = match (ip, rule(ip)) {
        (IpAddr::V6(v6), Rule::Embedded) => {
            let v4 = IpAddr::V4((u128::from(v6) as u32).into());
            (v4, rule(v4))
        }
        pair => pair,
    };
    match action {
        Rule::Loopback => Kind::Loopback,
        Rule::LinkLocal => Kind::LinkLocal,
        Rule::Proxy => Kind::Public,
        Rule::Public if !attached(ip) => Kind::Public,
        _ => Kind::Private,
    }
}

/// A host with even one public answer cannot authorize a local destination.
pub(super) fn same_kind(from: u8, to: u8) -> bool {
    let public = Kind::Public as u8;
    from != 0 && from & public == 0 && (to & !public) & !from == 0
}
