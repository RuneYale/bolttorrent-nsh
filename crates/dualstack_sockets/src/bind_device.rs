//! Binding sockets to one network adapter.
//!
//! Upstream librqbit-dualstack-sockets supports this on Linux and macOS only.
//! This vendored copy adds Windows, and gives macOS the same two layers:
//!
//! 1. `IP_UNICAST_IF` / `IPV6_UNICAST_IF` (Windows), `IP_BOUND_IF` / `IPV6_BOUND_IF` (macOS)
//!    force every packet of the socket out of the adapter's interface index, whatever the
//!    routing table says.
//! 2. Wildcard bind addresses are rewritten to the adapter's own IP address, and
//!    outgoing connections are bound to it as well. Listeners therefore never accept
//!    anything that arrives on another adapter, and if the adapter (or its IP) is
//!    gone, binding fails instead of silently falling back to the default route.

#[cfg(test)]
pub(crate) mod tests;

use std::net::SocketAddr;
use std::str::FromStr;

use crate::Error;

#[cfg(not(any(windows, target_os = "macos")))]
mod unix_impl {
    use super::*;
    use std::{ffi::CString, num::NonZeroU32};

    #[derive(Debug, Clone)]
    pub struct BindDevice {
        #[allow(unused)]
        index: NonZeroU32,
        #[allow(unused)]
        name: CString,
    }

    impl BindDevice {
        pub fn new_from_name(name: &str) -> crate::Result<Self> {
            let name = CString::new(name).map_err(|_| Error::BindDeviceInvalid)?;

            let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
            let index = NonZeroU32::new(index)
                .ok_or_else(|| Error::BindDeviceInvalidError(std::io::Error::last_os_error()))?;
            Ok(Self { index, name })
        }

        pub fn index(&self) -> NonZeroU32 {
            self.index
        }

        pub fn name(&self) -> &str {
            // We constructed from a string so this can't fail
            unsafe { std::str::from_utf8_unchecked(self.name.to_bytes()) }
        }

        /// On Unix the device is applied through the socket option, addresses stay as they are.
        pub fn resolve_bind_addr(&self, addr: SocketAddr) -> crate::Result<SocketAddr> {
            Ok(addr)
        }

        pub fn bind_sref(&self, sref: &socket2::Socket, _is_v6: bool) -> crate::Result<()> {
            let name = self.name.as_bytes_with_nul();
            sref.bind_device(Some(name))
                .map_err(Error::BindDeviceSetDeviceError)
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub use unix_impl::BindDevice;

/// What is the same wherever an adapter is bound by its index and its address.
#[cfg(any(windows, target_os = "macos"))]
mod adapter {
    use super::{os::list_adapters, *};
    use std::{
        net::{IpAddr, Ipv4Addr, Ipv6Addr},
        num::NonZeroU32,
    };

    /// What the system reports about one network adapter.
    #[derive(Debug, Clone)]
    pub struct AdapterSummary {
        /// The name people know it by. Windows: the one in "Network Connections". macOS: the
        /// network service's in System Settings ("Wi-Fi"); a tunnel without a service is called
        /// by its address ("TUN 172.31.254.1"), because its `utun` number is another one after
        /// every reconnect.
        pub name: String,
        /// The system's own name: the `{GUID}` on Windows, `en0` or `utun4` on macOS.
        pub guid: String,
        pub description: String,
        pub ipv4_metric: u32,
        pub dns_servers: Vec<SocketAddr>,
        pub index: u32,
        pub up: bool,
        pub ipv4: Vec<Ipv4Addr>,
        pub ipv6: Vec<Ipv6Addr>,
        /// Every unicast address, in any state, link-local ones included (what a listener on
        /// "all addresses" may be reached on through this adapter).
        pub all_addresses: Vec<std::net::IpAddr>,
        /// The IPv6 interface index (the scope id of its link-local addresses).
        pub ipv6_index: u32,
    }

    impl AdapterSummary {
        /// Whether `wanted` names this adapter: its name (in any case), or the system's own name
        /// of it. On macOS also its IPv4 address, the one thing about a tunnel that stays.
        pub fn is_called(&self, wanted: &str) -> bool {
            let wanted = wanted.trim();
            self.name.eq_ignore_ascii_case(wanted)
                || self.guid.eq_ignore_ascii_case(wanted)
                || cfg!(target_os = "macos")
                    && wanted.parse().is_ok_and(|ip: Ipv4Addr| self.ipv4.contains(&ip))
        }
    }

    #[derive(Debug, Clone)]
    pub struct BindDevice {
        index: NonZeroU32,
        name: String,
        system_name: String,
        v4: Option<Ipv4Addr>,
        v6: Option<Ipv6Addr>,
    }

    impl BindDevice {
        /// Finds the adapter by its name or by the system's own one (`AdapterSummary::is_called`).
        ///
        /// Fails when the adapter is missing, down, or has no IP address: callers use
        /// that as "the VPN is gone".
        pub fn new_from_name(name: &str) -> crate::Result<Self> {
            let wanted = name.trim();
            let adapters = list_adapters()?;
            let a = adapters
                .iter()
                .find(|a| a.is_called(wanted))
                .ok_or_else(|| Error::AdapterNotFound(name.to_owned()))?;
            if !a.up {
                return Err(Error::AdapterDown(a.name.clone()));
            }
            let v4 = a.ipv4.first().copied();
            let v6 = a.ipv6.first().copied();
            if v4.is_none() && v6.is_none() {
                return Err(Error::AdapterNoAddress(a.name.clone(), "IP"));
            }
            let index = NonZeroU32::new(a.index).ok_or_else(|| Error::AdapterNotFound(name.to_owned()))?;
            Ok(Self {
                index,
                name: a.name.clone(),
                system_name: a.guid.clone(),
                v4,
                v6,
            })
        }

        pub fn index(&self) -> NonZeroU32 {
            self.index
        }

        pub fn name(&self) -> &str {
            &self.name
        }

        /// The `{GUID}` on Windows, `en0` or `utun4` on macOS.
        pub fn system_name(&self) -> &str {
            &self.system_name
        }

        pub fn ipv4(&self) -> Option<Ipv4Addr> {
            self.v4
        }

        pub fn ipv6(&self) -> Option<Ipv6Addr> {
            self.v6
        }

        /// Replaces a wildcard address with the adapter's address of the same family and
        /// rejects any other address that does not belong to the adapter.
        pub fn resolve_bind_addr(&self, addr: SocketAddr) -> crate::Result<SocketAddr> {
            let own: Option<IpAddr> = match addr {
                SocketAddr::V4(_) => self.v4.map(IpAddr::V4),
                SocketAddr::V6(_) => self.v6.map(IpAddr::V6),
            };
            let ip = addr.ip();
            if ip.is_unspecified() {
                let own = own.ok_or_else(|| {
                    Error::AdapterNoAddress(
                        self.name.clone(),
                        if addr.is_ipv4() { "IPv4" } else { "IPv6" },
                    )
                })?;
                return Ok(SocketAddr::new(own, addr.port()));
            }
            if own == Some(ip) || ip.is_multicast() {
                return Ok(addr);
            }
            Err(Error::AddrNotOnAdapter {
                addr: ip,
                adapter: self.name.clone(),
            })
        }

        /// Pins the socket to the adapter (must be called before bind/connect).
        pub fn bind_sref(&self, sref: &socket2::Socket, is_v6: bool) -> crate::Result<()> {
            os::pin(sref, self.index, is_v6).map_err(Error::BindDeviceSetDeviceError)
        }

        /// Reads the pinned interface index back from the socket (used by tests).
        pub fn pinned_index(sref: &socket2::Socket, is_v6: bool) -> std::io::Result<u32> {
            os::pinned_index(sref, is_v6)
        }
    }
}

#[cfg(target_os = "macos")]
#[path = "bind_device/macos.rs"]
mod os;

#[cfg(windows)]
mod os {
    use super::*;
    use std::{
        net::{Ipv4Addr, Ipv6Addr, SocketAddrV6},
        num::NonZeroU32,
        os::windows::io::AsRawSocket,
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS},
        NetworkManagement::IpHelper::{
            FreeMibTable, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
            GetIpForwardTable2, IP_ADAPTER_ADDRESSES_LH, MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2,
        },
        Networking::WinSock::{
            AF_INET, AF_INET6, IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, SOCKADDR,
            SOCKADDR_IN, SOCKADDR_IN6, SOCKET, getsockopt, setsockopt,
        },
    };

    const IF_OPER_STATUS_UP: i32 = 1;
    const DAD_PREFERRED: i32 = 4;

    fn wide_to_string(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        // SAFETY: Windows returns NUL-terminated strings here.
        unsafe {
            while *p.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
        }
    }

    fn ansi_to_string(p: *const u8) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        // SAFETY: Windows returns NUL-terminated strings here.
        unsafe {
            while *p.add(len) != 0 {
                len += 1;
            }
            String::from_utf8_lossy(std::slice::from_raw_parts(p, len)).into_owned()
        }
    }

    /// Lists all network adapters with their unicast addresses.
    pub fn list_adapters() -> crate::Result<Vec<AdapterSummary>> {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST;
        let mut size: u32 = 32 * 1024;
        // u64 elements keep the buffer 8-byte aligned, as the structures require.
        let mut buf: Vec<u64>;
        let mut tries = 0;
        loop {
            buf = vec![0u64; (size as usize).div_ceil(8)];
            let ret = unsafe {
                GetAdaptersAddresses(
                    0, // AF_UNSPEC
                    flags,
                    std::ptr::null(),
                    buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                    &mut size,
                )
            };
            if ret == ERROR_SUCCESS {
                break;
            }
            tries += 1;
            if ret != ERROR_BUFFER_OVERFLOW || tries > 5 {
                return Err(Error::ListAdapters(ret));
            }
        }

        let mut out = Vec::new();
        let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            // SAFETY: the list was filled in by GetAdaptersAddresses inside `buf`.
            let a = unsafe { &*cur };
            let mut index = unsafe { a.Anonymous1.Anonymous.IfIndex };
            if index == 0 {
                index = a.Ipv6IfIndex;
            }
            let mut ipv4 = Vec::new();
            let mut ipv6 = Vec::new();
            let mut all_addresses: Vec<std::net::IpAddr> = Vec::new();
            let mut ua = a.FirstUnicastAddress;
            while !ua.is_null() {
                let u = unsafe { &*ua };
                let sa = u.Address.lpSockaddr as *const SOCKADDR;
                if !sa.is_null() {
                    match unsafe { (*sa).sa_family } {
                        f if f == AF_INET => {
                            let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
                            let octets = unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes();
                            all_addresses.push(Ipv4Addr::from(octets).into());
                        }
                        f if f == AF_INET6 => {
                            let sin6 = unsafe { &*(sa as *const SOCKADDR_IN6) };
                            all_addresses
                                .push(Ipv6Addr::from(unsafe { sin6.sin6_addr.u.Byte }).into());
                        }
                        _ => {}
                    }
                }
                if !sa.is_null() && u.DadState == DAD_PREFERRED {
                    match unsafe { (*sa).sa_family } {
                        f if f == AF_INET => {
                            let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
                            let octets = unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes();
                            let ip = Ipv4Addr::from(octets);
                            if !ip.is_unspecified() {
                                ipv4.push(ip);
                            }
                        }
                        f if f == AF_INET6 => {
                            let sin6 = unsafe { &*(sa as *const SOCKADDR_IN6) };
                            let ip = Ipv6Addr::from(unsafe { sin6.sin6_addr.u.Byte });
                            if !ip.is_unspecified() && (ip.segments()[0] & 0xffc0) != 0xfe80 {
                                ipv6.push(ip);
                            }
                        }
                        _ => {}
                    }
                }
                ua = u.Next;
            }
            // Prefer a configured address to a self-assigned link-local address.
            ipv4.sort_by_key(Ipv4Addr::is_link_local);
            let mut dns_servers = Vec::new();
            let mut dns = a.FirstDnsServerAddress;
            while !dns.is_null() {
                let entry = unsafe { &*dns };
                let sa = entry.Address.lpSockaddr.cast_const();
                if !sa.is_null() {
                    match unsafe { (*sa).sa_family } {
                        AF_INET => {
                            let sin = unsafe { &*sa.cast::<SOCKADDR_IN>() };
                            let ip =
                                Ipv4Addr::from(unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes());
                            dns_servers.push(SocketAddr::from((ip, 53)));
                        }
                        AF_INET6 => {
                            let sin = unsafe { &*sa.cast::<SOCKADDR_IN6>() };
                            let ip = Ipv6Addr::from(unsafe { sin.sin6_addr.u.Byte });
                            let scope = unsafe { sin.Anonymous.sin6_scope_id };
                            dns_servers.push(SocketAddrV6::new(ip, 53, 0, scope).into());
                        }
                        _ => {}
                    }
                }
                dns = entry.Next;
            }
            out.push(AdapterSummary {
                name: wide_to_string(a.FriendlyName),
                guid: ansi_to_string(a.AdapterName),
                description: wide_to_string(a.Description),
                ipv4_metric: a.Ipv4Metric,
                dns_servers,
                index,
                up: a.OperStatus == IF_OPER_STATUS_UP,
                ipv4,
                ipv6,
                all_addresses,
                ipv6_index: a.Ipv6IfIndex,
            });
            cur = a.Next;
        }
        Ok(out)
    }

    /// The interface with the cheapest active 0.0.0.0/0 route.
    pub fn ipv4_default_route(adapters: &[AdapterSummary]) -> crate::Result<Option<u32>> {
        let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
        let ret = unsafe { GetIpForwardTable2(AF_INET, &mut table) };
        if ret != ERROR_SUCCESS {
            return Err(Error::ListRoutes(ret));
        }
        // SAFETY: Windows allocates the table with NumEntries rows. It is valid until freed.
        let result = unsafe {
            let count = (*table).NumEntries as usize;
            let rows: &[MIB_IPFORWARD_ROW2] =
                std::slice::from_raw_parts(std::ptr::addr_of!((*table).Table).cast(), count);
            let index = rows
                .iter()
                .filter(|row| {
                    row.DestinationPrefix.PrefixLength == 0
                        && !row.Loopback
                        && row.ValidLifetime != 0
                })
                .filter_map(|row| {
                    let adapter = adapters
                        .iter()
                        .find(|a| a.index == row.InterfaceIndex && a.up)?;
                    Some((
                        u64::from(row.Metric) + u64::from(adapter.ipv4_metric),
                        adapter.index,
                    ))
                })
                .min()
                .map(|(_, index)| index);
            FreeMibTable(table.cast());
            index
        };
        Ok(result)
    }

    /// The IPv4 router behind a default route: of adapter `index`, or (None) of the cheapest
    /// active one, as `ipv4_default_route` picks it. Returns (adapter index, gateway).
    pub fn ipv4_default_gateway(
        adapters: &[AdapterSummary],
        index: Option<u32>,
    ) -> crate::Result<Option<(u32, Ipv4Addr)>> {
        let index = match index {
            Some(i) => Some(i),
            None => ipv4_default_route(adapters)?,
        };
        let Some(index) = index else {
            return Ok(None);
        };
        let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
        let ret = unsafe { GetIpForwardTable2(AF_INET, &mut table) };
        if ret != ERROR_SUCCESS {
            return Err(Error::ListRoutes(ret));
        }
        // SAFETY: as in `ipv4_default_route`; in an AF_INET table NextHop is an IPv4 address.
        let result = unsafe {
            let count = (*table).NumEntries as usize;
            let rows: &[MIB_IPFORWARD_ROW2] =
                std::slice::from_raw_parts(std::ptr::addr_of!((*table).Table).cast(), count);
            let gateway = rows
                .iter()
                .filter(|row| {
                    row.DestinationPrefix.PrefixLength == 0
                        && !row.Loopback
                        && row.ValidLifetime != 0
                        && row.InterfaceIndex == index
                })
                .map(|row| {
                    let octets = row.NextHop.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes();
                    (row.Metric, Ipv4Addr::from(octets))
                })
                .filter(|(_, gw)| !gw.is_unspecified())
                .min_by_key(|(metric, _)| *metric)
                .map(|(_, gw)| (index, gw));
            FreeMibTable(table.cast());
            gateway
        };
        Ok(result)
    }

    fn set_opt(sock: SOCKET, level: i32, opt: i32, value: u32) -> std::io::Result<()> {
        let ret = unsafe {
            setsockopt(
                sock,
                level,
                opt,
                &value as *const u32 as *const u8,
                std::mem::size_of::<u32>() as i32,
            )
        };
        if ret != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Pins the socket's outgoing interface.
    pub fn pin(sref: &socket2::Socket, index: NonZeroU32, is_v6: bool) -> std::io::Result<()> {
        let sock = sref.as_raw_socket() as SOCKET;
        let idx = index.get();
        if is_v6 {
            // IPv6 expects the index in host byte order.
            set_opt(sock, IPPROTO_IPV6, IPV6_UNICAST_IF, idx)?;
            // A dual-stack socket also sends IPv4 (mapped) packets; pin those too when allowed.
            let _ = set_opt(sock, IPPROTO_IP, IP_UNICAST_IF, idx.to_be());
            Ok(())
        } else {
            // IPv4 expects the index in network byte order.
            set_opt(sock, IPPROTO_IP, IP_UNICAST_IF, idx.to_be())
        }
    }

    pub fn pinned_index(sref: &socket2::Socket, is_v6: bool) -> std::io::Result<u32> {
        let sock = sref.as_raw_socket() as SOCKET;
        let mut value: u32 = 0;
        let mut len = std::mem::size_of::<u32>() as i32;
        let (level, opt) = if is_v6 {
            (IPPROTO_IPV6, IPV6_UNICAST_IF)
        } else {
            (IPPROTO_IP, IP_UNICAST_IF)
        };
        let ret =
            unsafe { getsockopt(sock, level, opt, &mut value as *mut u32 as *mut u8, &mut len) };
        if ret != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Windows returns the IPv4 value in whichever order it was stored; real interface
        // indexes are small, so a huge number means a byte-swapped one.
        Ok(if value > 0xFFFF { value.swap_bytes() } else { value })
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub use {
    adapter::{AdapterSummary, BindDevice},
    os::{ipv4_default_gateway, ipv4_default_route, list_adapters},
};

impl FromStr for BindDevice {
    type Err = crate::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new_from_name(s)
    }
}
