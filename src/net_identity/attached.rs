//! Addresses that are public by their number but lead back to this computer or its own network.
//!
//! With IPv6, a computer and its neighbours usually have globally routable addresses. A site can
//! see the one it is visited from and send the client back to it.

use std::net::IpAddr;

/// A subnet wider than this is a routing setup, not a network whose members trust each other.
const WIDEST_V4: u32 = super::destination::ATTACHED_PREFIX.0;
const WIDEST_V6: u32 = super::destination::ATTACHED_PREFIX.1;

/// An address of one of this computer's interfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Interface {
    address: IpAddr,
    prefix: u32,
    /// One peer at the other end, as in most VPNs, instead of a network of neighbours.
    point_to_point: bool,
}

impl Interface {
    fn reaches(&self, ip: IpAddr) -> bool {
        if self.address == ip {
            return true;
        }
        if self.point_to_point {
            return false;
        }
        match (self.address, ip) {
            (IpAddr::V4(own), IpAddr::V4(ip)) => {
                (WIDEST_V4..=32).contains(&self.prefix)
                    && (u32::from(own) ^ u32::from(ip)).leading_zeros() >= self.prefix
            }
            (IpAddr::V6(own), IpAddr::V6(ip)) => {
                (WIDEST_V6..=128).contains(&self.prefix)
                    && (u128::from(own) ^ u128::from(ip)).leading_zeros() >= self.prefix
            }
            _ => false,
        }
    }
}

/// Strictly synchronous, call-local lazy snapshot of host interfaces.
/// Never cached across `.await` points or TTL windows; fails closed on error.
pub(super) struct InterfaceSnapshot(Option<Option<Vec<Interface>>>);

impl InterfaceSnapshot {
    pub(super) fn new() -> Self {
        Self(None)
    }

    pub(super) fn is_attached(&mut self, ip: IpAddr) -> bool {
        let ifaces = self.0.get_or_insert_with(|| interfaces().ok());
        ifaces
            .as_deref()
            .is_none_or(|all| all.iter().any(|i| i.reaches(ip)))
    }
}

/// Whether `ip` belongs to this computer or to a network it is directly attached to.
///
/// The interfaces are read on every call, because temporary IPv6 addresses change while a daemon
/// runs. If they cannot be read, the answer is yes.
#[cfg(test)]
pub(super) fn is_attached(ip: IpAddr) -> bool {
    InterfaceSnapshot::new().is_attached(ip)
}

fn interfaces() -> std::io::Result<Vec<Interface>> {
    let mut first: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `first` is a valid place for the list, which is freed once below.
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut found = Vec::new();
    let mut next = first;
    while !next.is_null() {
        // SAFETY: `next` is an entry of the list, which lives until `freeifaddrs`.
        let entry = unsafe { &*next };
        next = entry.ifa_next;
        // SAFETY: `getifaddrs` gives null or a whole socket address of the family it names.
        let address = unsafe { read_address(entry.ifa_addr) };
        let Some(address) = address else { continue };
        // SAFETY: the netmask is null or belongs to `address`.
        let prefix = unsafe { read_prefix(entry.ifa_netmask, address) };
        found.push(Interface {
            address,
            prefix,
            point_to_point: entry.ifa_flags & libc::IFF_POINTOPOINT as libc::c_uint != 0,
        });
    }
    // SAFETY: `first` came from `getifaddrs` and nothing refers to the list any more.
    unsafe { libc::freeifaddrs(first) };
    Ok(found)
}

/// # Safety
/// `address` is null or points to a socket address as long as its family needs.
unsafe fn read_address(address: *const libc::sockaddr) -> Option<IpAddr> {
    if address.is_null() {
        return None;
    }
    match i32::from(unsafe { (*address).sa_family }) {
        libc::AF_INET => {
            let v4 = unsafe { address.cast::<libc::sockaddr_in>().read_unaligned() };
            Some(IpAddr::V4(u32::from_be(v4.sin_addr.s_addr).into()))
        }
        libc::AF_INET6 => {
            let v6 = unsafe { address.cast::<libc::sockaddr_in6>().read_unaligned() };
            Some(IpAddr::V6(v6.sin6_addr.s6_addr.into()))
        }
        _ => None,
    }
}

/// How many bits of `mask` are set before the first clear one.
///
/// # Safety
/// `mask` is null or points to the netmask of `address`.
unsafe fn read_prefix(mask: *const libc::sockaddr, address: IpAddr) -> u32 {
    if mask.is_null() {
        return 0;
    }
    let (start, width) = match address {
        IpAddr::V4(_) => (std::mem::offset_of!(libc::sockaddr_in, sin_addr), 4),
        IpAddr::V6(_) => (std::mem::offset_of!(libc::sockaddr_in6, sin6_addr), 16),
    };
    // macOS leaves out the zero bytes at the end of an IPv4 netmask, and says so in its length.
    #[cfg(target_vendor = "apple")]
    let end = usize::from(unsafe { (*mask).sa_len }).min(start + width);
    #[cfg(not(target_vendor = "apple"))]
    let end = start + width;

    let mut prefix = 0;
    for at in start..end {
        let ones = unsafe { mask.cast::<u8>().add(at).read() }.leading_ones();
        prefix += ones;
        if ones < 8 {
            break;
        }
    }
    prefix
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(address: &str, prefix: u32, point_to_point: bool) -> Interface {
        Interface {
            address: address.parse().unwrap(),
            prefix,
            point_to_point,
        }
    }

    fn reaches(i: &Interface, ip: &str) -> bool {
        i.reaches(ip.parse().unwrap())
    }

    #[test]
    fn an_interface_reaches_itself_and_its_neighbours() {
        let v6 = on("2606:4700:1:2:aaaa::1", 64, false);
        assert!(reaches(&v6, "2606:4700:1:2:aaaa::1"));
        assert!(reaches(&v6, "2606:4700:1:2::9"));
        assert!(!reaches(&v6, "2606:4700:1:3::9"));
        assert!(!reaches(&v6, "93.184.216.34"));

        let v4 = on("93.184.216.34", 25, false);
        assert!(reaches(&v4, "93.184.216.126"));
        assert!(!reaches(&v4, "93.184.216.129"));
    }

    #[test]
    fn a_vpn_or_a_very_wide_subnet_reaches_only_itself() {
        for i in [
            on("2606:4700:1:2::1", 64, true),
            on("2606:4700:1:2::1", 32, false),
            on("2606:4700:1:2::1", 0, false),
        ] {
            assert!(reaches(&i, "2606:4700:1:2::1"));
            assert!(!reaches(&i, "2606:4700:1:2::2"));
        }
        assert!(!reaches(&on("93.184.216.34", 8, false), "93.184.216.35"));
        assert!(!reaches(&on("93.184.216.34", 0, false), "1.1.1.1"));
    }

    #[test]
    fn every_address_of_this_computer_is_attached_and_public_sites_are_not() {
        let all = interfaces().unwrap();
        let loopback = all
            .iter()
            .find(|i| i.address == IpAddr::from([127, 0, 0, 1]))
            .expect("a loopback interface");
        assert_eq!(loopback.prefix, 8);
        for i in &all {
            assert!(i.prefix <= if i.address.is_ipv4() { 32 } else { 128 });
            assert!(is_attached(i.address), "an own address was not recognised");
        }
        assert!(!is_attached("1.1.1.1".parse().unwrap()));
        assert!(!is_attached("2606:4700:4700::1111".parse().unwrap()));
    }

    /// Needs a computer with a globally routable address; others have nothing to check.
    #[test]
    fn own_public_addresses_are_refused_like_private_ones() {
        use crate::net_identity::{is_local_or_private_host, resolved_addresses_are_public};
        use crate::policy::is_safe_redirect_url;
        use crate::policy::source::is_safe_subresource_url;

        for i in interfaces().unwrap() {
            let socket = std::net::SocketAddr::new(i.address, 8080);
            assert!(is_local_or_private_host(&i.address.to_string()));
            assert!(!resolved_addresses_are_public(&[socket]));
            let Ok(own) = url::Url::parse(&format!("https://{socket}/")) else {
                continue;
            };
            let site = url::Url::parse("https://example.com/").unwrap();
            assert!(!is_safe_redirect_url(&site, &own));
            assert!(!is_safe_subresource_url(&site, &own));
            assert!(is_safe_redirect_url(&own, &own));
        }
    }
}
