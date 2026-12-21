//! The network adapters of macOS: `getifaddrs` for what they are now, the system's configuration
//! store (what `scutil` reads) for the names, routers and DNS servers of their services.

use std::{
    collections::{BTreeMap, HashMap},
    ffi::CStr,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    num::NonZeroU32,
};

use core_foundation::{
    array::CFArray,
    base::{CFType, TCFType},
    dictionary::CFDictionary,
    propertylist::CFPropertyList,
    string::CFString,
};
use system_configuration::dynamic_store::{SCDynamicStore, SCDynamicStoreBuilder};

use super::adapter::AdapterSummary;
use crate::Error;

/// What System Settings knows about an interface.
#[derive(Default)]
struct Service {
    name: Option<String>,
    router: Option<Ipv4Addr>,
    dns: Vec<SocketAddr>,
}

fn dictionary(store: &SCDynamicStore, key: &str) -> Option<CFDictionary> {
    store
        .get(key)
        .and_then(CFPropertyList::downcast_into::<CFDictionary>)
}

fn value(dict: &CFDictionary, key: &'static str) -> Option<CFType> {
    let key = CFString::from_static_string(key);
    let found = dict.find(key.as_concrete_TypeRef().cast())?;
    // SAFETY: the dictionary holds a live CF object under this key; the wrapper retains it.
    Some(unsafe { CFType::wrap_under_get_rule((*found).cast_mut().cast_const().cast()) })
}

fn text(dict: &CFDictionary, key: &'static str) -> Option<String> {
    Some(value(dict, key)?.downcast::<CFString>()?.to_string())
}

fn texts(dict: &CFDictionary, key: &'static str) -> Vec<String> {
    let Some(list) = value(dict, key).and_then(|v| v.downcast::<CFArray>()) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|item| {
            // SAFETY: a property list's array holds live CF objects; the wrapper retains it.
            let item = unsafe { CFType::wrap_under_get_rule((*item).cast()) };
            Some(item.downcast::<CFString>()?.to_string())
        })
        .collect()
}

/// The services with an address now, by the interface (`en0`) each uses. Empty when the store
/// cannot be read: adapters are then known by their system names only.
fn services() -> HashMap<String, Service> {
    const STATE: &str = "State:/Network/Service/";
    let mut out: HashMap<String, Service> = HashMap::new();
    let store = SCDynamicStoreBuilder::new("BoltTorrent").build();
    let Some(keys) = store.get_keys("State:/Network/Service/[^/]+/IPv4") else {
        return out;
    };
    for key in keys.iter() {
        let key = key.to_string();
        let Some(id) = key.strip_prefix(STATE).and_then(|k| k.strip_suffix("/IPv4")) else {
            continue;
        };
        let Some(ipv4) = dictionary(&store, &key) else {
            continue;
        };
        let Some(interface) = text(&ipv4, "InterfaceName") else {
            continue;
        };
        let service = out.entry(interface).or_default();
        if service.name.is_none() {
            service.name = dictionary(&store, &format!("Setup:/Network/Service/{id}"))
                .and_then(|d| text(&d, "UserDefinedName"))
                .filter(|n| !n.trim().is_empty());
        }
        if service.router.is_none() {
            service.router = text(&ipv4, "Router").and_then(|r| r.parse().ok());
        }
        if let Some(dns) = dictionary(&store, &format!("{STATE}{id}/DNS")) {
            for server in texts(&dns, "ServerAddresses") {
                // A link-local server is written with its interface: "fe80::1%en0".
                if let Ok(ip) = server.parse::<IpAddr>() {
                    service.dns.push(SocketAddr::new(ip, 53));
                }
            }
        }
    }
    out
}

/// What `getifaddrs` says about one interface.
#[derive(Default)]
struct Interface {
    index: u32,
    flags: u32,
    ipv4: Vec<Ipv4Addr>,
    ipv6: Vec<Ipv6Addr>,
}

fn interfaces() -> io::Result<BTreeMap<String, Interface>> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `list` is writable; it is freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut out: BTreeMap<String, Interface> = BTreeMap::new();
    let mut cur = list;
    while !cur.is_null() {
        // SAFETY: an entry of the list getifaddrs made, alive until freeifaddrs.
        let entry = unsafe { &*cur };
        cur = entry.ifa_next;
        // SAFETY: the name is a NUL-terminated string of that entry.
        let name = unsafe { CStr::from_ptr(entry.ifa_name) };
        let one = out.entry(name.to_string_lossy().into_owned()).or_default();
        one.flags |= entry.ifa_flags;
        let address = entry.ifa_addr;
        if address.is_null() {
            continue;
        }
        // SAFETY: the address is as its family says.
        unsafe {
            match i32::from((*address).sa_family) {
                libc::AF_LINK => {
                    one.index = u32::from((*address.cast::<libc::sockaddr_dl>()).sdl_index);
                }
                libc::AF_INET => {
                    let sin = &*address.cast::<libc::sockaddr_in>();
                    one.ipv4
                        .push(Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes()));
                }
                libc::AF_INET6 => {
                    let sin6 = &*address.cast::<libc::sockaddr_in6>();
                    let mut bytes = sin6.sin6_addr.s6_addr;
                    if bytes[0] == 0xfe && bytes[1] & 0xc0 == 0x80 {
                        // The kernel keeps the interface's number inside a link-local address.
                        bytes[2] = 0;
                        bytes[3] = 0;
                    }
                    one.ipv6.push(Ipv6Addr::from(bytes));
                }
                _ => {}
            }
        }
    }
    // SAFETY: the list came from getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(list) };
    Ok(out)
}

/// Whether a new connection may start from this IPv6 address: not one that is still checked, was
/// refused, or is on its way out (a temporary address of yesterday).
fn usable(sock: &socket2::Socket, interface: &str, ip: Ipv6Addr) -> bool {
    use std::os::fd::AsRawFd as _;
    /// netinet6/in6_var.h: `_IOWR('i', 73, struct in6_ifreq)`.
    const SIOCGIFAFLAG_IN6: libc::c_ulong = 0xc120_6949;
    /// TENTATIVE, DUPLICATED, DETACHED, DEPRECATED.
    const NOT_USABLE: i32 = 0x02 | 0x04 | 0x08 | 0x10;
    /// `struct in6_ifreq`: the name, then a union with the address going in and the flags out.
    #[repr(C, align(8))]
    struct Request {
        name: [u8; 16],
        value: [u8; 272],
    }
    let mut request = Request {
        name: [0; 16],
        value: [0; 272],
    };
    if interface.len() >= request.name.len() {
        return false;
    }
    request.name[..interface.len()].copy_from_slice(interface.as_bytes());
    // SAFETY: all zeros is a valid sockaddr_in6; it is written into the larger union.
    unsafe {
        let mut sin6: libc::sockaddr_in6 = std::mem::zeroed();
        sin6.sin6_len = size_of::<libc::sockaddr_in6>() as u8;
        sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        sin6.sin6_addr.s6_addr = ip.octets();
        request.value.as_mut_ptr().cast::<libc::sockaddr_in6>().write_unaligned(sin6);
        if libc::ioctl(sock.as_raw_fd(), SIOCGIFAFLAG_IN6, &raw mut request) != 0 {
            // Unknown is not unusable: binding to it says the rest.
            return true;
        }
        request.value.as_ptr().cast::<i32>().read_unaligned() & NOT_USABLE == 0
    }
}

/// Lists all network adapters with their unicast addresses.
pub fn list_adapters() -> crate::Result<Vec<AdapterSummary>> {
    let found = interfaces().map_err(|e| Error::ListAdapters(e.raw_os_error().unwrap_or(0) as u32))?;
    let mut services = services();
    let sock = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, None).ok();
    let mut out = Vec::with_capacity(found.len());
    for (system_name, i) in found {
        let service = services.remove(&system_name).unwrap_or_default();
        let running = (libc::IFF_UP | libc::IFF_RUNNING) as u32;
        let mut ipv4 = i.ipv4.clone();
        ipv4.retain(|ip| !ip.is_unspecified());
        // Prefer a configured address to a self-assigned link-local address.
        ipv4.sort_by_key(Ipv4Addr::is_link_local);
        let ipv6 = i
            .ipv6
            .iter()
            .copied()
            .filter(|ip| !ip.is_unspecified() && ip.segments()[0] & 0xffc0 != 0xfe80)
            .filter(|ip| sock.as_ref().is_none_or(|s| usable(s, &system_name, *ip)))
            .collect();
        let tunnel = i.flags & libc::IFF_POINTOPOINT as u32 != 0;
        let name = match (service.name, ipv4.first()) {
            (Some(name), _) => name,
            (None, Some(ip)) if tunnel => format!("TUN {ip}"),
            _ => system_name.clone(),
        };
        out.push(AdapterSummary {
            name,
            description: system_name.clone(),
            guid: system_name,
            ipv4_metric: 0,
            dns_servers: service.dns,
            index: i.index,
            up: i.flags & running == running,
            ipv4,
            ipv6,
            all_addresses: i
                .ipv4
                .into_iter()
                .map(IpAddr::V4)
                .chain(i.ipv6.into_iter().map(IpAddr::V6))
                .collect(),
            ipv6_index: i.index,
        });
    }
    Ok(out)
}

/// The interface that traffic to the Internet takes now. Asked of the kernel, not read from the
/// table: VPN programs often leave the default route alone and put narrower ones over it.
/// Connecting a UDP socket sends nothing.
pub fn ipv4_default_route(adapters: &[AdapterSummary]) -> crate::Result<Option<u32>> {
    let local = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|s| s.connect((Ipv4Addr::new(1, 1, 1, 1), 53)).and_then(|()| s.local_addr()));
    let Ok(SocketAddr::V4(local)) = local else {
        return Ok(None); // no route: the computer is offline
    };
    Ok(adapters
        .iter()
        .find(|a| a.up && a.ipv4.contains(local.ip()))
        .map(|a| a.index))
}

/// The IPv4 router of adapter `index`, or (None) of the one `ipv4_default_route` picks.
/// Returns (adapter index, gateway).
pub fn ipv4_default_gateway(
    adapters: &[AdapterSummary],
    index: Option<u32>,
) -> crate::Result<Option<(u32, Ipv4Addr)>> {
    let index = match index {
        Some(i) => Some(i),
        None => ipv4_default_route(adapters)?,
    };
    let adapter = adapters.iter().find(|a| Some(a.index) == index);
    Ok(adapter.and_then(|a| {
        let router = services().remove(&a.guid)?.router?;
        Some((a.index, router))
    }))
}

/// Pins the socket to the interface: it neither sends nor receives through another one.
pub fn pin(sref: &socket2::Socket, index: NonZeroU32, is_v6: bool) -> io::Result<()> {
    if is_v6 {
        sref.bind_device_by_index_v6(Some(index))
    } else {
        sref.bind_device_by_index_v4(Some(index))
    }
}

pub fn pinned_index(sref: &socket2::Socket, is_v6: bool) -> io::Result<u32> {
    let index = if is_v6 {
        sref.device_index_v6()?
    } else {
        sref.device_index_v4()?
    };
    Ok(index.map_or(0, NonZeroU32::get))
}
