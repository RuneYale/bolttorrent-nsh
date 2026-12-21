//! NAT-PMP (RFC 6886): asks the router (the default gateway) to forward a port, next to UPnP.
//!
//! A request is a small UDP packet to the gateway's port 5351; the gateway answers from that
//! port. Requests are sent again after 250 ms, 500 ms, 1 s and 2 s (the RFC goes on to 64 s,
//! a router that is silent for 4 s is taken to have no NAT-PMP). A mapping lives for
//! `lifetime` seconds and is renewed at half of it; on stop it is removed (lifetime 0).

use std::{
    future::Future,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use anyhow::{Context, bail};
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

/// The port routers listen on.
pub const NATPMP_PORT: u16 = 5351;
/// The lifetime asked for, as the RFC recommends (2 hours).
pub const DEFAULT_LIFETIME: u32 = 7200;
const RETRIES: [u64; 4] = [250, 500, 1000, 2000];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Protocol {
    Udp,
    Tcp,
}

impl Protocol {
    fn opcode(self) -> u8 {
        match self {
            Protocol::Udp => 1,
            Protocol::Tcp => 2,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Protocol::Udp => "UDP",
            Protocol::Tcp => "TCP",
        }
    }
}

/// The result codes of RFC 6886 §3.5.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NatPmpError {
    UnsupportedVersion,
    NotAuthorized,
    NetworkFailure,
    OutOfResources,
    UnsupportedOpcode,
    Other(u16),
}

impl std::fmt::Display for NatPmpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedVersion => {
                f.write_str("the router does not speak this NAT-PMP version")
            }
            Self::NotAuthorized => {
                f.write_str("the router refused (port forwarding is turned off there)")
            }
            Self::NetworkFailure => f.write_str("the router has no external address yet"),
            Self::OutOfResources => f.write_str("the router has no room for another forwarding"),
            Self::UnsupportedOpcode => f.write_str("the router does not support this request"),
            Self::Other(code) => write!(f, "the router answered with code {code}"),
        }
    }
}

impl std::error::Error for NatPmpError {}

fn result_code(code: u16) -> Result<(), NatPmpError> {
    match code {
        0 => Ok(()),
        1 => Err(NatPmpError::UnsupportedVersion),
        2 => Err(NatPmpError::NotAuthorized),
        3 => Err(NatPmpError::NetworkFailure),
        4 => Err(NatPmpError::OutOfResources),
        5 => Err(NatPmpError::UnsupportedOpcode),
        other => Err(NatPmpError::Other(other)),
    }
}

/// "What is my external address?" (§3.2).
pub fn encode_external_address_request() -> [u8; 2] {
    [0, 0]
}

/// A mapping request (§3.3). `lifetime` 0 with `external` 0 removes the mapping.
pub fn encode_map_request(
    proto: Protocol,
    internal: u16,
    external: u16,
    lifetime: u32,
) -> [u8; 12] {
    let mut b = [0u8; 12];
    b[1] = proto.opcode();
    b[4..6].copy_from_slice(&internal.to_be_bytes());
    b[6..8].copy_from_slice(&external.to_be_bytes());
    b[8..12].copy_from_slice(&lifetime.to_be_bytes());
    b
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExternalAddress {
    /// Seconds since the router's mapping table was (re)started.
    pub epoch: u32,
    pub ip: Ipv4Addr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub proto: Protocol,
    pub epoch: u32,
    pub internal_port: u16,
    pub external_port: u16,
    /// Seconds the router keeps it; 0 when it was removed.
    pub lifetime: u32,
}

/// Reads an answer to `encode_external_address_request`.
pub fn parse_external_address(b: &[u8]) -> anyhow::Result<ExternalAddress> {
    if b.len() < 12 || b[0] != 0 || b[1] != 128 {
        bail!("not a NAT-PMP external address answer");
    }
    result_code(u16::from_be_bytes([b[2], b[3]]))?;
    Ok(ExternalAddress {
        epoch: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
        ip: Ipv4Addr::new(b[8], b[9], b[10], b[11]),
    })
}

/// Reads an answer to `encode_map_request` for `proto`.
pub fn parse_map_response(b: &[u8], proto: Protocol) -> anyhow::Result<Mapping> {
    if b.len() < 16 || b[0] != 0 || b[1] != 128 + proto.opcode() {
        bail!("not a NAT-PMP {} mapping answer", proto.name());
    }
    result_code(u16::from_be_bytes([b[2], b[3]]))?;
    Ok(Mapping {
        proto,
        epoch: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
        internal_port: u16::from_be_bytes([b[8], b[9]]),
        external_port: u16::from_be_bytes([b[10], b[11]]),
        lifetime: u32::from_be_bytes([b[12], b[13], b[14], b[15]]),
    })
}

/// Talks to one gateway from one local address.
pub struct NatPmpClient {
    socket: UdpSocket,
    gateway: SocketAddr,
}

impl NatPmpClient {
    /// `local`: the address of the adapter the gateway is on (0.0.0.0: Windows chooses);
    /// `gateway`: the router, usually port `NATPMP_PORT`.
    pub async fn new(local: Ipv4Addr, gateway: SocketAddrV4) -> anyhow::Result<Self> {
        let socket = UdpSocket::bind(SocketAddrV4::new(local, 0))
            .await
            .context("could not open a UDP socket for NAT-PMP")?;
        Ok(Self {
            socket,
            gateway: gateway.into(),
        })
    }

    /// Sends `request` until an answer `parse` accepts comes from the gateway.
    async fn ask<T>(
        &self,
        request: &[u8],
        parse: impl Fn(&[u8]) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut buf = [0u8; 64];
        for wait in RETRIES {
            self.socket
                .send_to(request, self.gateway)
                .await
                .context("could not send to the router")?;
            let deadline = tokio::time::Instant::now() + Duration::from_millis(wait);
            loop {
                let got = tokio::time::timeout_at(deadline, self.socket.recv_from(&mut buf)).await;
                let Ok(got) = got else { break };
                // Windows reports an ICMP "port unreachable" as an error on the next read.
                let (n, from) = match got {
                    Ok(got) => got,
                    Err(e) => {
                        debug!("NAT-PMP read: {e}");
                        tokio::time::sleep_until(deadline).await;
                        break;
                    }
                };
                // Only the gateway's own answers count (RFC 6886 §3.1).
                if from.ip() != self.gateway.ip() {
                    continue;
                }
                match parse(&buf[..n]) {
                    Ok(v) => return Ok(v),
                    Err(e) if e.downcast_ref::<NatPmpError>().is_some() => return Err(e),
                    Err(e) => debug!("ignoring a NAT-PMP packet: {e:#}"),
                }
            }
        }
        bail!("the router did not answer NAT-PMP")
    }

    pub async fn external_address(&self) -> anyhow::Result<ExternalAddress> {
        self.ask(&encode_external_address_request(), parse_external_address)
            .await
    }

    /// Asks for `internal` to be forwarded, preferably from the same external port.
    pub async fn map(
        &self,
        proto: Protocol,
        internal: u16,
        lifetime: u32,
    ) -> anyhow::Result<Mapping> {
        let request = encode_map_request(proto, internal, internal, lifetime);
        self.ask(&request, |b| {
            let m = parse_map_response(b, proto)?;
            if m.internal_port != internal {
                bail!("an answer for another port");
            }
            Ok(m)
        })
        .await
    }

    /// Removes the forwarding of `internal`.
    pub async fn unmap(&self, proto: Protocol, internal: u16) -> anyhow::Result<()> {
        let request = encode_map_request(proto, internal, 0, 0);
        self.ask(&request, |b| {
            let m = parse_map_response(b, proto)?;
            if m.internal_port != internal {
                bail!("an answer for another port");
            }
            Ok(())
        })
        .await
    }
}

/// What the forwarder has now, for the window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NatPmpState {
    pub external_ip: Option<Ipv4Addr>,
    /// (protocol, internal port, external port) of each forwarding that holds.
    pub mapped: Vec<(Protocol, u16, u16)>,
    /// Why the last round failed, in plain words.
    pub error: Option<String>,
}

/// The router's mapping table was lost since we last heard from it (RFC 6886 §3.6): its
/// seconds-since-start epoch is behind what the time that passed says it should be (7/8 of it,
/// for clocks that run slow, less 2 seconds).
pub fn router_restarted(last_epoch: u32, elapsed: Duration, epoch: u32) -> bool {
    let secs = u32::try_from(elapsed.as_secs()).unwrap_or(u32::MAX);
    let expected = last_epoch.saturating_add(secs / 8 * 7 + secs % 8 * 7 / 8);
    epoch < expected.saturating_sub(2)
}

/// Keeps `ports` forwarded on the gateway until `stop` ends, then removes them.
///
/// The mappings are renewed at half the lifetime the router granted (it may grant less than
/// asked for). Between renewals the router's epoch is checked every `check_every`: a router
/// that restarted (or whose external address changed) lost the mappings, and they are made
/// again at once.
///
/// When the router forwards from another external port than the internal one, the mapping
/// is shown as such ("TCP 51413 → 51414") and logged; the port told to trackers stays the
/// listening one, as the session's announce port does not change while it runs.
pub struct NatPmpForwarder {
    pub local: Ipv4Addr,
    pub gateway: SocketAddrV4,
    pub ports: Vec<(Protocol, u16)>,
    pub lifetime: u32,
    /// The shortest wait before a renewal.
    pub min_renew: Duration,
    /// How often the router's epoch is checked between renewals.
    pub check_every: Duration,
}

/// What a round learned beyond the state shown.
#[derive(Clone, Copy, Debug, Default)]
struct RoundInfo {
    /// The router's epoch in its last answer.
    epoch: Option<u32>,
    /// The shortest lifetime it granted.
    lifetime: Option<u32>,
}

impl NatPmpForwarder {
    pub fn new(local: Ipv4Addr, gateway: Ipv4Addr, ports: Vec<(Protocol, u16)>) -> Self {
        Self {
            local,
            gateway: SocketAddrV4::new(gateway, NATPMP_PORT),
            ports,
            lifetime: DEFAULT_LIFETIME,
            min_renew: Duration::from_secs(30),
            check_every: Duration::from_secs(120),
        }
    }

    /// One round: the external address and every mapping.
    async fn round(&self, client: &NatPmpClient) -> (NatPmpState, RoundInfo) {
        let mut state = NatPmpState::default();
        let mut info = RoundInfo::default();
        match client.external_address().await {
            Ok(a) => {
                state.external_ip = Some(a.ip);
                info.epoch = Some(a.epoch);
            }
            Err(e) => {
                state.error = Some(format!("{e:#}"));
                return (state, info);
            }
        }
        for &(proto, port) in &self.ports {
            match client.map(proto, port, self.lifetime).await {
                Ok(m) => {
                    state.mapped.push((proto, port, m.external_port));
                    info.epoch = Some(m.epoch);
                    info.lifetime = Some(info.lifetime.map_or(m.lifetime, |l| l.min(m.lifetime)));
                }
                Err(e) => state.error = Some(format!("{} {port}: {e:#}", proto.name())),
            }
        }
        (state, info)
    }

    pub async fn run_until(
        self,
        stop: impl Future<Output = ()>,
        report: impl Fn(&NatPmpState) + Send,
    ) -> anyhow::Result<()> {
        use tokio::time::Instant;

        let client = NatPmpClient::new(self.local, self.gateway).await?;
        tokio::pin!(stop);
        let mut last: Option<NatPmpState> = None;
        // The router's epoch in its last answer, and when it came.
        let mut seen: Option<(u32, Instant)> = None;
        'rounds: loop {
            let (state, info) = tokio::select! {
                s = self.round(&client) => s,
                _ = &mut stop => break,
            };
            if let Some(epoch) = info.epoch {
                seen = Some((epoch, Instant::now()));
            }
            if last.as_ref() != Some(&state) {
                match &state.error {
                    None => info!(
                        external = ?state.external_ip,
                        mapped = ?state.mapped,
                        "NAT-PMP: ports forwarded by the router"
                    ),
                    Some(e) => warn!("NAT-PMP: {e}"),
                }
                for (proto, internal, external) in &state.mapped {
                    if internal != external {
                        warn!(
                            "NAT-PMP: the router forwards {} from port {external}, not {internal}; \
                             trackers are still told {internal}",
                            proto.name()
                        );
                    }
                }
                report(&state);
            }
            // Renewed at half the lifetime the router granted; a router that failed is asked
            // again in a minute.
            let renew = if state.error.is_none() {
                let granted = info.lifetime.unwrap_or(self.lifetime).min(self.lifetime);
                Duration::from_secs(u64::from(granted / 2)).max(self.min_renew)
            } else {
                Duration::from_secs(60)
            };
            let renew_at = Instant::now() + renew;
            let holds = state.error.is_none();
            let external_ip = state.external_ip;
            last = Some(state);
            loop {
                let next = (Instant::now() + self.check_every).min(renew_at);
                tokio::select! {
                    _ = tokio::time::sleep_until(next) => {}
                    _ = &mut stop => break 'rounds,
                }
                if next >= renew_at {
                    break;
                }
                if !holds {
                    continue;
                }
                let answer = tokio::select! {
                    a = client.external_address() => a,
                    _ = &mut stop => break 'rounds,
                };
                match answer {
                    Ok(a) => {
                        let now = Instant::now();
                        let restarted =
                            seen.is_some_and(|(e, at)| router_restarted(e, now - at, a.epoch));
                        seen = Some((a.epoch, now));
                        if restarted || external_ip != Some(a.ip) {
                            info!(
                                restarted,
                                external = %a.ip,
                                "NAT-PMP: the router restarted or its address changed, forwarding again"
                            );
                            break;
                        }
                    }
                    Err(e) => debug!("NAT-PMP: checking the router: {e:#}"),
                }
            }
        }
        if let Some(state) = last {
            for (proto, port, _) in state.mapped {
                match client.unmap(proto, port).await {
                    Ok(()) => debug!(port, "NAT-PMP forwarding removed"),
                    Err(e) => debug!(port, "NAT-PMP forwarding not removed: {e:#}"),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::{Ipv4Addr, SocketAddrV4},
        sync::{
            Arc, Mutex,
            atomic::{AtomicU32, Ordering},
        },
        time::Duration,
    };

    use super::*;

    #[test]
    fn packets_per_rfc_6886() {
        assert_eq!(encode_external_address_request(), [0, 0]);
        assert_eq!(
            encode_map_request(Protocol::Tcp, 51413, 51413, 7200),
            [0, 2, 0, 0, 0xc8, 0xd5, 0xc8, 0xd5, 0, 0, 0x1c, 0x20]
        );
        // Removal: lifetime 0, external port 0.
        assert_eq!(
            encode_map_request(Protocol::Udp, 6881, 0, 0),
            [0, 1, 0, 0, 0x1a, 0xe1, 0, 0, 0, 0, 0, 0]
        );

        let ext = [0, 128, 0, 0, 0, 0, 0x10, 0, 203, 0, 113, 9];
        assert_eq!(
            parse_external_address(&ext).unwrap(),
            ExternalAddress {
                epoch: 4096,
                ip: Ipv4Addr::new(203, 0, 113, 9)
            }
        );
        let map = [
            0, 130, 0, 0, 0, 0, 0, 5, 0xc8, 0xd5, 0xc8, 0xd6, 0, 0, 0x1c, 0x20,
        ];
        assert_eq!(
            parse_map_response(&map, Protocol::Tcp).unwrap(),
            Mapping {
                proto: Protocol::Tcp,
                epoch: 5,
                internal_port: 51413,
                external_port: 51414,
                lifetime: 7200
            }
        );
        // The UDP answer is not taken for TCP, and errors carry their code.
        assert!(parse_map_response(&map, Protocol::Udp).is_err());
        let refused = [0, 130, 0, 2, 0, 0, 0, 5, 0xc8, 0xd5, 0, 0, 0, 0, 0, 0];
        let err = parse_map_response(&refused, Protocol::Tcp).unwrap_err();
        assert_eq!(
            err.downcast_ref::<NatPmpError>(),
            Some(&NatPmpError::NotAuthorized)
        );
        assert!(parse_external_address(&[0, 128, 0]).is_err());
    }

    /// A router on 127.0.0.1 that answers like a NAT-PMP gateway and remembers the requests.
    async fn fake_router() -> (SocketAddrV4, Arc<Mutex<Vec<Vec<u8>>>>) {
        fake_router_with(Arc::new(AtomicU32::new(1)), None).await
    }

    /// The router answers with the epoch in `epoch` and grants `granted` seconds (else what
    /// was asked for).
    async fn fake_router_with(
        epoch: Arc<AtomicU32>,
        granted: Option<u32>,
    ) -> (SocketAddrV4, Arc<Mutex<Vec<Vec<u8>>>>) {
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let SocketAddr::V4(addr) = sock.local_addr().unwrap() else {
            unreachable!()
        };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 64];
            loop {
                let (n, from) = sock.recv_from(&mut buf).await.unwrap();
                let req = buf[..n].to_vec();
                log.lock().unwrap().push(req.clone());
                let e = epoch.load(Ordering::SeqCst).to_be_bytes();
                let answer: Vec<u8> = match req[1] {
                    0 => vec![0, 128, 0, 0, e[0], e[1], e[2], e[3], 198, 51, 100, 7],
                    op => {
                        let mut a = vec![0, 128 + op, 0, 0, e[0], e[1], e[2], e[3]];
                        a.extend_from_slice(&req[4..6]);
                        // Gives the next port when asked for one, 0 when removed.
                        let ext = u16::from_be_bytes([req[6], req[7]]);
                        let ext = if ext == 0 { 0 } else { ext + 1 };
                        a.extend_from_slice(&ext.to_be_bytes());
                        let asked = u32::from_be_bytes([req[8], req[9], req[10], req[11]]);
                        let lifetime = match granted {
                            Some(g) if asked > 0 => g,
                            _ => asked,
                        };
                        a.extend_from_slice(&lifetime.to_be_bytes());
                        a
                    }
                };
                sock.send_to(&answer, from).await.unwrap();
            }
        });
        (addr, seen)
    }

    #[tokio::test]
    async fn forwards_renews_and_removes_on_stop() {
        let (router, seen) = fake_router().await;
        let fwd = NatPmpForwarder {
            local: Ipv4Addr::LOCALHOST,
            gateway: router,
            ports: vec![(Protocol::Tcp, 40000), (Protocol::Udp, 40000)],
            lifetime: DEFAULT_LIFETIME,
            min_renew: Duration::from_secs(30),
            check_every: Duration::from_secs(120),
        };
        let states = Arc::new(Mutex::new(Vec::new()));
        let got = states.clone();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(fwd.run_until(
            async move {
                let _ = stop_rx.await;
            },
            move |s| got.lock().unwrap().push(s.clone()),
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        {
            let states = states.lock().unwrap();
            let s = states.last().unwrap();
            assert_eq!(s.external_ip, Some(Ipv4Addr::new(198, 51, 100, 7)));
            assert_eq!(
                s.mapped,
                vec![(Protocol::Tcp, 40000, 40001), (Protocol::Udp, 40000, 40001)]
            );
            assert_eq!(s.error, None);
        }
        stop_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let seen = seen.lock().unwrap();
        // address, TCP, UDP, then both removed with lifetime 0.
        assert_eq!(seen.len(), 5, "{seen:?}");
        assert_eq!(seen[3], encode_map_request(Protocol::Tcp, 40000, 0, 0));
        assert_eq!(seen[4], encode_map_request(Protocol::Udp, 40000, 0, 0));
    }

    fn map_requests(seen: &Mutex<Vec<Vec<u8>>>) -> usize {
        seen.lock().unwrap().iter().filter(|r| r[1] == 2).count()
    }

    #[test]
    fn a_restart_shows_in_the_epoch() {
        let min = Duration::from_secs(60);
        // A minute later the epoch should be about a minute further.
        assert!(!router_restarted(1000, min, 1060));
        assert!(
            !router_restarted(1000, min, 1051),
            "a slow clock is allowed for"
        );
        assert!(router_restarted(1000, min, 30), "started again");
        assert!(router_restarted(1000, Duration::ZERO, 900), "went back");
        assert!(
            !router_restarted(1000, Duration::ZERO, 999),
            "two seconds of slack"
        );
    }

    /// A router that grants less than asked for is renewed at half of what it granted.
    #[tokio::test]
    async fn renews_at_half_the_granted_lifetime() {
        let (router, seen) = fake_router_with(Arc::new(AtomicU32::new(1)), Some(2)).await;
        let fwd = NatPmpForwarder {
            local: Ipv4Addr::LOCALHOST,
            gateway: router,
            ports: vec![(Protocol::Tcp, 40100)],
            lifetime: DEFAULT_LIFETIME,
            min_renew: Duration::from_millis(100),
            check_every: Duration::from_secs(120),
        };
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(fwd.run_until(
            async move {
                let _ = stop_rx.await;
            },
            |_| {},
        ));
        tokio::time::sleep(Duration::from_millis(2500)).await;
        stop_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // Mapped at 0 s, renewed at 1 s and 2 s, then removed.
        assert!(map_requests(&seen) >= 4, "{:?}", seen.lock().unwrap());
    }

    /// A router whose epoch went back lost its mappings: they are made again at once.
    #[tokio::test]
    async fn maps_again_when_the_router_restarted() {
        let epoch = Arc::new(AtomicU32::new(5000));
        let (router, seen) = fake_router_with(epoch.clone(), None).await;
        let fwd = NatPmpForwarder {
            local: Ipv4Addr::LOCALHOST,
            gateway: router,
            ports: vec![(Protocol::Tcp, 40200)],
            lifetime: DEFAULT_LIFETIME,
            min_renew: Duration::from_secs(30),
            check_every: Duration::from_millis(100),
        };
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(fwd.run_until(
            async move {
                let _ = stop_rx.await;
            },
            |_| {},
        ));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            map_requests(&seen),
            1,
            "no renewal before half the lifetime"
        );
        epoch.store(3, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(map_requests(&seen), 2, "mapped again after the restart");
        stop_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_silent_router_is_an_error() {
        // Nothing listens there: the request goes unanswered.
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(addr) = sock.local_addr().unwrap() else {
            unreachable!()
        };
        let client = NatPmpClient::new(Ipv4Addr::LOCALHOST, addr).await.unwrap();
        let err = client.external_address().await.unwrap_err();
        assert!(format!("{err:#}").contains("did not answer"), "{err:#}");
    }
}
