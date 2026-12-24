//! The DEVICE networking backend for the interpreter's [`NetBackend`] seam: `smoltcp` (a
//! pure-Rust, `no_std` TCP/IP stack) over any [`smoltcp::phy::Device`] -- a board's Ethernet
//! MAC driver on hardware, `smoltcp`'s loopback device in tests. The device twin of the HOST
//! backend: the same non-blocking socket vocabulary, with `smoltcp`'s poll-driven interface as
//! the readiness reactor instead of the OS poller.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub use smoltcp;

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use lamella_net_core::local_ports::LocalPorts;
use lamella_net_core::wifi::{WifiControl, WifiLink};
use lamella_net_core::{
    IfaceKind, Interest, InterfaceInfo, Interests, NetBackend, NetResult, OperStatus, SocketHandle,
};
use smoltcp::iface::{
    Config, Interface, PollIngressSingleResult, PollResult, SocketHandle as SmolHandle, SocketSet,
};
use smoltcp::phy::{Device, DeviceCapabilities, PacketMeta, RxToken};
use smoltcp::socket::{Socket, dhcpv4, dns, tcp, udp};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{
    DHCP_CLIENT_PORT, DhcpMessageType, DhcpPacket, DhcpRepr, DnsQueryType, EthernetAddress, EthernetFrame,
    EthernetProtocol, HardwareAddress, IPV4_HEADER_LEN, Icmpv4Message, Icmpv4Packet, IpAddress, IpCidr, IpEndpoint,
    IpListenEndpoint, IpProtocol, Ipv4Address, Ipv4Packet, UDP_HEADER_LEN, UdpPacket,
};

/// How long [`NetBackend::resolve`] drives the DNS query before giving up, in milliseconds.
const DNS_TIMEOUT_MS: u64 = 5_000;

/// Extra pool slots a listener may hold beyond its listening target: connections that
/// completed but have not been `accept`ed yet. At the cap, top-up pauses (a further
/// connection attempt is refused with RST until an accept drains the pool).
const LISTENER_PENDING_CAP: usize = 8;

/// How many closed connections may stay in the stack when all they do is wait for their peers' end.
///
/// The peer of such a connection has everything that the program sent. The connection waits until the
/// peer has closed its side too (FIN-WAIT-2), or until a late copy of the peer's last segment is out of
/// the question (TIME-WAIT). It keeps the two buffers of its socket meanwhile, and a board may have
/// 64 KB for all of its network. So only the latest ones wait. Whatever the peer of an older one still
/// sends, the stack answers with a reset, as for every connection that it does not know (RFC 9293,
/// section 3.5.2).
const CLOSED_KEPT: usize = 2;

/// How long a closed connection may stay in the stack, whatever its peer does.
///
/// The peer may have vanished, may never take what the program sent last, or may never close its side.
/// RFC 9293 asks a stack to try for at least 100 seconds before it gives a connection up (section 3.8.3).
const CLOSING_LIMIT: Duration = Duration::from_secs(100);

/// How long a call that opens a socket waits for the memory of a connection that is closing, in
/// milliseconds. The peer's answer to the close takes one round trip, which is less on any usual link.
const MEMORY_WAIT_MS: u64 = 1_000;

/// How the interface obtains its IPv4 address.
#[derive(Clone, Debug)]
pub enum IpSetup {
    /// DHCP: a `smoltcp` DHCPv4 socket is driven inside the poll passes; the discovered
    /// address, default route, and DNS servers are applied to the interface as they arrive.
    Dhcp,
    /// A fixed address (plus optional default gateway and DNS servers).
    Static {
        /// The interface IPv4 address, network order.
        addr: [u8; 4],
        /// The subnet prefix length (e.g. 24 for a /24).
        prefix_len: u8,
        /// The default gateway, if any.
        gateway: Option<[u8; 4]>,
        /// DNS servers for [`NetBackend::resolve`] (up to 3 are used).
        dns: Vec<[u8; 4]>,
    },
}

/// Construction-time configuration: identity, addressing, and the buffer/pool sizing knobs.
#[derive(Clone, Debug)]
pub struct NetConfig {
    /// The interface MAC address. Over a Wi-Fi radio ([`SmoltcpNet::with_wifi`]) whose address is
    /// not known yet -- a radio that is off -- any unicast address will do: the interface takes the
    /// radio's own once the radio has read it, before the link can carry a frame.
    pub mac: [u8; 6],
    /// The IPv4 addressing mode.
    pub ip: IpSetup,
    /// Per-TCP-socket receive buffer bytes.
    pub tcp_rx_buffer: usize,
    /// Per-TCP-socket transmit buffer bytes.
    pub tcp_tx_buffer: usize,
    /// Per-UDP-socket payload buffer bytes, each direction.
    pub udp_buffer: usize,
    /// Per-UDP-socket datagram slots, each direction.
    pub udp_slots: usize,
    /// Sockets a listener keeps in the LISTEN state (concurrent handshakes it can absorb).
    pub listen_backlog: usize,
    /// The cap applied to [`NetBackend::poll`] with no timeout. A device serve loop must
    /// regain control to answer its wire (a reclaim HELLO), so "block indefinitely" becomes
    /// "block this long, then report nothing ready" -- the scheduler simply polls again.
    pub max_block_ms: u64,
    /// How long a would-block operation (accept/recv/connect-check/send) keeps DRIVING the
    /// stack in-op before reporting [`NetResult::WouldBlock`], in milliseconds. Default 0 =
    /// report immediately (the reactor/scheduler shape a host embedder wants). A SCHEDULER-LESS
    /// embedder (a device boot-run stepping one session) sets a small grace instead: its
    /// managed code can only busy-retry the operation, and each retry costs interpreter work
    /// (and, on a bump arena, permanent allocations) -- the grace collapses that retry rate
    /// by orders of magnitude while the stack still makes progress inside the wait.
    pub would_block_grace_ms: u64,
}

impl NetConfig {
    /// A configuration with the given identity/addressing and default sizing: 4 KiB TCP
    /// buffers, 2 KiB / 8-slot UDP buffers, a 2-deep listen pool, a 100 ms poll cap.
    #[must_use]
    pub fn new(mac: [u8; 6], ip: IpSetup) -> Self {
        NetConfig {
            mac,
            ip,
            tcp_rx_buffer: 4096,
            tcp_tx_buffer: 4096,
            udp_buffer: 2048,
            udp_slots: 8,
            listen_backlog: 2,
            max_block_ms: 100,
            would_block_grace_ms: 0,
        }
    }
}

/// One seam socket, keyed by its [`SocketHandle`].
enum Entry {
    /// A connected (or connecting) TCP socket.
    Tcp(SmolHandle),
    /// A TCP listener: the pool of `smoltcp` sockets serving its endpoint (see the module
    /// docs for the pool adapter).
    Listener {
        /// The bound endpoint (specific address if one was given, else any-address).
        endpoint: IpListenEndpoint,
        /// Pool sockets: LISTEN, mid-handshake, or connected-awaiting-accept.
        pool: Vec<SmolHandle>,
    },
    /// A bound UDP socket.
    Udp(SmolHandle),
}

/// A TCP socket that the program has closed and that the stack still needs.
struct Closing {
    socket: SmolHandle,
    /// When the stack takes it out, whatever its peer has done by then.
    until: Instant,
}

/// The `smoltcp`-backed [`NetBackend`]: an interface + socket set over the MAC driver `D`,
/// a handle table, and the poll-set of sockets a parked green thread is waiting on.
pub struct SmoltcpNet<D: Device> {
    device: D,
    iface: Interface,
    sockets: SocketSet<'static>,
    /// The monotonic millisecond clock (the embedder supplies it; tests tick a counter).
    now_ms: fn() -> u64,
    config: NetConfig,
    table: BTreeMap<SocketHandle, Entry>,
    /// Handles with a currently-parked waiter and what is awaited on each -- only these are
    /// reported ready by [`NetBackend::poll`]. A handle that is closed meanwhile stays until its
    /// waiter is woken.
    armed: BTreeMap<SocketHandle, Interests>,
    /// The connections that the program has closed and that have not ended yet, the longest closed first
    /// ([`SmoltcpNet::reap_closed`]).
    closing: Vec<Closing>,
    dhcp: Option<SmolHandle>,
    /// When the lease of the board's address runs out, by the last DHCP message that granted one.
    lease_ends: Option<Instant>,
    dns: SmolHandle,
    dns_servers: Vec<IpAddress>,
    /// The current IPv4 default gateway (the static config's, or the last DHCP lease's router), kept
    /// so the `NetworkInterface` poll surface can report it -- `smoltcp`'s routes are not readable
    /// back out. `None` = none configured.
    gateway: Option<[u8; 4]>,
    next_handle: SocketHandle,
    /// The local ports of connections and of sockets bound to port 0.
    local_ports: LocalPorts,
    /// How to reach the radio inside the device, for a device that is a Wi-Fi radio.
    wifi: Option<fn(&mut D) -> &mut dyn WifiControl>,
    /// Whether the radio's link was up at the last pass; `None` before the first, and without a radio.
    link_up: Option<bool>,
    /// The availability and the interface's state as the last pass found them, and how often each
    /// has changed: what [`NetBackend::change_counts`] reports.
    seen: Seen,
}

/// What the passes have seen of the network's state, counted as it changes.
#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    available: bool,
    oper_status: Option<OperStatus>,
    ipv4: Option<[u8; 4]>,
    availability_changes: u32,
    addressing_changes: u32,
}

/// The link as the interface reads it: a ping for an address other than the board's own arrives as an
/// empty frame, which the interface drops. So the board answers the pings for itself, and leaves
/// unanswered one for a broadcast address, which every board of the network would answer at once.
struct OwnPings<'a, D> {
    link: &'a mut D,
    /// The board's address, once it has one and for as long as its lease runs.
    own: Option<Ipv4Address>,
    /// The hardware address for which the stack asks a DHCP server for a lease, when it does.
    client: Option<EthernetAddress>,
    /// How long the lease runs that the frame just read grants to `client`.
    granted: Option<Duration>,
}

impl<D: Device> Device for OwnPings<'_, D> {
    type RxToken<'t>
        = OwnPing<'t, D::RxToken<'t>>
    where
        Self: 't;
    type TxToken<'t>
        = D::TxToken<'t>
    where
        Self: 't;

    fn receive(&mut self, timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let (frame, answer) = self.link.receive(timestamp)?;
        Some((OwnPing { frame, own: self.own, client: self.client, granted: &mut self.granted }, answer))
    }

    fn transmit(&mut self, timestamp: Instant) -> Option<Self::TxToken<'_>> {
        self.link.transmit(timestamp)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        self.link.capabilities()
    }
}

/// A received frame that [`OwnPings`] hands on, or an empty one in its place.
struct OwnPing<'a, T> {
    frame: T,
    own: Option<Ipv4Address>,
    client: Option<EthernetAddress>,
    granted: &'a mut Option<Duration>,
}

impl<T: RxToken> RxToken for OwnPing<'_, T> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, read: F) -> R {
        let OwnPing { frame, own, client, granted } = self;
        frame.consume(|frame| {
            *granted = client.and_then(|client| lease_granted(frame, client));
            read(if is_ping_for_others(frame, own) { &[] } else { frame })
        })
    }

    fn meta(&self) -> PacketMeta {
        self.frame.meta()
    }
}

/// Whether `frame` carries an ICMP echo request for an address other than `own`.
fn is_ping_for_others(frame: &[u8], own: Option<Ipv4Address>) -> bool {
    let Ok(frame) = EthernetFrame::new_checked(frame) else { return false };
    if frame.ethertype() != EthernetProtocol::Ipv4 {
        return false;
    }
    let Ok(packet) = Ipv4Packet::new_checked(frame.payload()) else { return false };
    if packet.next_header() != IpProtocol::Icmp || Some(packet.dst_addr()) == own {
        return false;
    }
    Icmpv4Packet::new_checked(packet.payload())
        .is_ok_and(|message| message.msg_type() == Icmpv4Message::EchoRequest)
}

/// How long the stack keeps an address that a DHCP server leases without saying for how long, in seconds.
const UNSTATED_LEASE_SECONDS: u32 = 120;

/// How long the lease runs that `frame` grants to `client`: `None` for a frame that is not a DHCP server's
/// acknowledgement for it.
fn lease_granted(frame: &[u8], client: EthernetAddress) -> Option<Duration> {
    let frame = EthernetFrame::new_checked(frame).ok()?;
    if frame.ethertype() != EthernetProtocol::Ipv4 {
        return None;
    }
    let packet = Ipv4Packet::new_checked(frame.payload()).ok()?;
    if packet.next_header() != IpProtocol::Udp {
        return None;
    }
    let datagram = UdpPacket::new_checked(packet.payload()).ok()?;
    if datagram.dst_port() != DHCP_CLIENT_PORT {
        return None;
    }
    let message = DhcpPacket::new_checked(datagram.payload()).ok()?;
    let message = DhcpRepr::parse(&message).ok()?;
    if message.message_type != DhcpMessageType::Ack || message.client_hardware_address != client {
        return None;
    }
    Some(Duration::from_secs(message.lease_duration.unwrap_or(UNSTATED_LEASE_SECONDS).into()))
}

/// The `IpAddress` for 4 address bytes in network order; `None` for any other length
/// (IPv6 is outside this backend's IPv4 build).
fn ip_from_bytes(addr: &[u8]) -> Option<IpAddress> {
    let octets: [u8; 4] = addr.try_into().ok()?;
    Some(IpAddress::Ipv4(Ipv4Address::from(octets)))
}

/// A buffer of `length` times `value`, or `None` without the memory for it.
fn buffer<T: Clone>(value: T, length: usize) -> Option<Vec<T>> {
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(length).ok()?;
    buffer.resize(length, value);
    Some(buffer)
}

/// A TCP socket with the configured buffers, or `None` without the memory for them.
fn tcp_socket(config: &NetConfig) -> Option<tcp::Socket<'static>> {
    let received = buffer(0u8, config.tcp_rx_buffer)?;
    let to_send = buffer(0u8, config.tcp_tx_buffer)?;
    Some(tcp::Socket::new(tcp::SocketBuffer::new(received), tcp::SocketBuffer::new(to_send)))
}

/// A UDP socket with the configured buffers, or `None` without the memory for them.
fn udp_socket(config: &NetConfig) -> Option<udp::Socket<'static>> {
    let datagrams = || {
        let slots = buffer(udp::PacketMetadata::EMPTY, config.udp_slots)?;
        Some(udp::PacketBuffer::new(slots, buffer(0u8, config.udp_buffer)?))
    };
    Some(udp::Socket::new(datagrams()?, datagrams()?))
}

/// Whether a closed connection does nothing but wait for its peer's end: the peer has everything that
/// was sent.
fn only_waits(sockets: &SocketSet<'static>, socket: SmolHandle) -> bool {
    let state = sockets.get::<tcp::Socket>(socket).state();
    matches!(state, tcp::State::FinWait2 | tcp::State::TimeWait)
}

/// Takes the closed connections out of the stack that only wait for their peers' end, the longest closed
/// first, until `kept` of them are left.
fn forget_waiting(sockets: &mut SocketSet<'static>, closing: &mut Vec<Closing>, kept: usize) {
    let mut waiting = closing.iter().filter(|closed| only_waits(sockets, closed.socket)).count();
    closing.retain(|closed| {
        let stays = waiting <= kept || !only_waits(sockets, closed.socket);
        if !stays {
            sockets.remove(closed.socket);
            waiting -= 1;
        }
        stays
    });
}

/// What `make` makes, which is `None` without the memory for it. In that case the closed connections that
/// only wait give up theirs, and `make` is asked once more.
fn with_memory<T>(
    sockets: &mut SocketSet<'static>,
    closing: &mut Vec<Closing>,
    make: impl Fn() -> Option<T>,
) -> Option<T> {
    make().or_else(|| {
        forget_waiting(sockets, closing, 0);
        make()
    })
}

/// The network-order address bytes of an `IpAddress`.
fn addr_bytes(ip: &IpAddress) -> Vec<u8> {
    match ip {
        IpAddress::Ipv4(v4) => v4.octets().to_vec(),
    }
}

/// The dotted IPv4 subnet mask for a CIDR prefix length (24 -> 255.255.255.0; 0 -> 0.0.0.0). Backs
/// the `UnicastIPAddressInformation.IPv4Mask` that `NetworkInterface.GetIPProperties()` reports, since
/// `smoltcp` stores the prefix, not a mask.
fn prefix_to_mask(prefix: u8) -> [u8; 4] {
    if prefix == 0 {
        return [0, 0, 0, 0];
    }
    (u32::MAX << (32 - u32::from(prefix.min(32)))).to_be_bytes()
}

impl<D: Device> SmoltcpNet<D> {
    /// Creates the backend over the MAC driver: builds the interface, applies the
    /// addressing mode, and readies the DNS/DHCP sockets. `now_ms` is the monotonic
    /// millisecond clock.
    ///
    /// `random_seed` chooses the first local port, every TCP connection's first sequence number, and
    /// every DNS query's identifier and source port. Give every stack a different seed, also after a
    /// reset of the board, and take it from the chip's random number generator where the chip has
    /// one. Two things go wrong when a seed comes again:
    ///
    /// - A connection can have the same two addresses and the same two ports as one that the server's
    ///   computer still remembers. That computer may then not answer it for some minutes (see
    ///   [`LocalPorts`]).
    /// - Somebody who knows the seed can work out the identifiers and the ports of the DNS queries,
    ///   and can send the board a forged answer.
    pub fn new(mut device: D, config: NetConfig, now_ms: fn() -> u64, random_seed: u64) -> Self {
        let mut iface_config = Config::new(HardwareAddress::Ethernet(EthernetAddress(config.mac)));
        iface_config.random_seed = random_seed;
        let mut iface =
            Interface::new(iface_config, &mut device, Instant::from_millis(now_ms() as i64));
        let mut sockets = SocketSet::new(Vec::new());
        let mut dhcp = None;
        let mut dns_servers: Vec<IpAddress> = Vec::new();
        let mut gateway_addr: Option<[u8; 4]> = None;
        match &config.ip {
            IpSetup::Dhcp => {
                let mut socket = dhcpv4::Socket::new();
                let mut retry = dhcpv4::RetryConfig::default();
                retry.discover_timeout = Duration::from_secs(4);
                socket.set_retry_config(retry);
                socket.set_receive_packet_buffer(&mut []);
                dhcp = Some(sockets.add(socket));
            }
            IpSetup::Static { addr, prefix_len, gateway, dns } => {
                let ip = IpAddress::Ipv4(Ipv4Address::from(*addr));
                iface.update_ip_addrs(|addrs| {
                    let _ = addrs.push(IpCidr::new(ip, *prefix_len));
                });
                if let Some(gw) = gateway {
                    let _ = iface.routes_mut().add_default_ipv4_route(Ipv4Address::from(*gw));
                    gateway_addr = Some(*gw);
                }
                dns_servers =
                    dns.iter().map(|s| IpAddress::Ipv4(Ipv4Address::from(*s))).collect();
            }
        }
        dns_servers.truncate(3);
        let dns = sockets.add(dns::Socket::new(&dns_servers, Vec::new()));
        SmoltcpNet {
            device,
            iface,
            sockets,
            now_ms,
            config,
            table: BTreeMap::new(),
            armed: BTreeMap::new(),
            closing: Vec::new(),
            dhcp,
            lease_ends: None,
            dns,
            dns_servers,
            gateway: gateway_addr,
            next_handle: 1,
            local_ports: LocalPorts::new(random_seed),
            wifi: None,
            link_up: None,
            seen: Seen::default(),
        }
    }

    /// The backend over a device that is a Wi-Fi radio, which `view` reaches. The interface is then
    /// Wi-Fi's: it reports the radio's link, a lease is dropped when the link is lost and sought again
    /// when it returns, the radio is lent through [`NetBackend::wifi`], and a program's sleep is spent
    /// servicing the radio ([`NetBackend::idle`]).
    #[must_use]
    pub fn with_wifi(mut self, view: fn(&mut D) -> &mut dyn WifiControl) -> Self {
        self.wifi = Some(view);
        self
    }

    /// The interface's current IPv4 address, once configured (static immediately; DHCP
    /// after a lease arrives). A firmware uses this to report the board's address.
    pub fn ipv4_addr(&self) -> Option<[u8; 4]> {
        self.iface.ipv4_addr().map(|a| a.octets())
    }

    /// The interface's hardware address: the configured one, or a radio's own once it took it.
    pub fn mac(&self) -> [u8; 6] {
        self.config.mac
    }

    fn now(&self) -> Instant {
        Instant::from_millis((self.now_ms)() as i64)
    }

    /// Reserves the next seam handle.
    fn fresh(&mut self) -> SocketHandle {
        let handle = self.next_handle;
        self.next_handle += 1;
        handle
    }

    /// The next local port for a connection or for a socket bound to port 0; `None` when every port
    /// of the dynamic range is in use. A connection that is still closing uses its port too.
    fn free_port(&mut self) -> Option<u16> {
        let sockets = &self.sockets;
        self.local_ports.take(|port| {
            sockets.iter().any(|(_, socket)| match socket {
                Socket::Tcp(tcp) => {
                    tcp.listen_endpoint().port == port
                        || tcp.local_endpoint().is_some_and(|local| local.port == port)
                }
                Socket::Udp(udp) => udp.endpoint().port == port,
                _ => false,
            })
        })
    }

    /// The port that a socket is bound to: the one the program names, or a free one when it names 0.
    fn bound_port(&mut self, port: u16) -> Option<u16> {
        if port == 0 { self.free_port() } else { Some(port) }
    }

    /// One full progress pass: move frames through the interface, apply any DHCP event,
    /// take out closed connections, keep listener pools stocked. Every seam operation runs
    /// this so the stack advances even when the caller never parks (see the module docs).
    fn drive(&mut self) {
        let timestamp = self.now();
        self.read_frames(timestamp);
        while self.iface.poll_egress(timestamp, &mut self.device, &mut self.sockets) != PollResult::None {}
        self.follow_link();
        self.service_dhcp();
        self.reap_closed(timestamp);
        self.top_up_listeners();
        self.count_changes();
    }

    /// Reads every waiting frame, each with the address that the board has by then: one behind a DHCP message that
    /// leases an address to the board or takes it back is read with what that message left.
    fn read_frames(&mut self, now: Instant) {
        loop {
            let leased = self.lease_ends.is_none_or(|end| now < end);
            let client = self.dhcp.map(|_| EthernetAddress(self.config.mac));
            let own = self.iface.ipv4_addr().filter(|_| leased);
            let mut link = OwnPings { link: &mut self.device, own, client, granted: None };
            let read = self.iface.poll_ingress_single(now, &mut link, &mut self.sockets);
            let granted = link.granted;
            if read == PollIngressSingleResult::None {
                return;
            }
            if self.service_dhcp()
                && let Some(length) = granted
            {
                self.lease_ends = Some(now + length);
            }
        }
    }

    /// Counts a change of availability, and of the interface's state or address, since the last
    /// pass. Every seam operation passes here, and a radio's sleeps are spent passing here, so a
    /// state that lasts a moment is counted though no poller read it.
    fn count_changes(&mut self) {
        let ipv4 = self.iface.ipv4_addr().map(|addr| addr.octets());
        let available = self.available();
        let oper_status = Some(self.oper_status(ipv4.is_some()));
        if available != self.seen.available {
            self.seen.available = available;
            self.seen.availability_changes = self.seen.availability_changes.wrapping_add(1);
        }
        if oper_status != self.seen.oper_status || ipv4 != self.seen.ipv4 {
            if self.seen.oper_status.is_some() {
                self.seen.addressing_changes = self.seen.addressing_changes.wrapping_add(1);
            }
            self.seen.oper_status = oper_status;
            self.seen.ipv4 = ipv4;
        }
    }

    /// Whether the network is available: over a radio, whether its link is up, as .NET's availability
    /// speaks of the link and not the address -- a lease follows the link a few seconds later, and the
    /// interface reports it; over any other device, whether the interface holds an address.
    fn available(&self) -> bool {
        if self.wifi.is_some() { self.link_up == Some(true) } else { self.iface.ipv4_addr().is_some() }
    }

    /// The interface's operational state, with or without an IPv4 address.
    fn oper_status(&self, has_ipv4: bool) -> OperStatus {
        if self.wifi.is_some() {
            if self.link_up == Some(true) { OperStatus::Up } else { OperStatus::Down }
        } else if has_ipv4 {
            OperStatus::Up
        } else if self.dhcp.is_some() {
            OperStatus::Dormant
        } else {
            OperStatus::Down
        }
    }

    /// Follows the radio's link, when the device is one: a lease belongs to the link it was taken on,
    /// so a lost link takes the address, the route and the gateway with it, and the next link -- the
    /// same network or another -- starts a fresh DHCP exchange at once. A static address is kept.
    ///
    /// The interface takes the radio's own hardware address as soon as the radio knows it, so a
    /// stack made while the radio was off sends its first frame -- the lease's first request, once
    /// the link is up -- from the radio's address.
    fn follow_link(&mut self) {
        let Some(view) = self.wifi else { return };
        let radio = view(&mut self.device);
        let (address, up) = (radio.hardware_address(), radio.link() == WifiLink::Connected);
        if let Some(address) = address.map(EthernetAddress).filter(EthernetAddress::is_unicast)
            && self.iface.hardware_addr() != HardwareAddress::Ethernet(address)
        {
            self.iface.set_hardware_addr(HardwareAddress::Ethernet(address));
            self.config.mac = address.0;
        }
        if self.link_up == Some(up) {
            return;
        }
        self.link_up = Some(up);
        if !up {
            self.end_connections();
        }
        let Some(dhcp) = self.dhcp else { return };
        self.iface.update_ip_addrs(|addrs| addrs.clear());
        self.iface.routes_mut().remove_default_ipv4_route();
        self.gateway = None;
        self.sockets.get_mut::<dhcpv4::Socket>(dhcp).reset();
    }

    /// Ends every open TCP connection: connected or connecting, completed in a listener's pool and
    /// not yet accepted, or closing. A link that goes down takes them with it, so a program's read,
    /// write or connect check fails at once rather than waiting out a peer it can no longer reach. A
    /// listener's listening sockets stay, and so does every datagram socket.
    fn end_connections(&mut self) {
        let SmoltcpNet { table, sockets, closing, .. } = self;
        for entry in table.values() {
            match entry {
                Entry::Tcp(smol) => sockets.get_mut::<tcp::Socket>(*smol).abort(),
                Entry::Listener { pool, .. } => {
                    for &smol in pool {
                        let socket = sockets.get_mut::<tcp::Socket>(smol);
                        if socket.state() != tcp::State::Listen {
                            socket.abort();
                        }
                    }
                }
                Entry::Udp(_) => {}
            }
        }
        for closed in closing.iter() {
            sockets.get_mut::<tcp::Socket>(closed.socket).abort();
        }
    }

    /// Applies a DHCP configure/deconfigure event to the interface, routes, and DNS list. Returns whether the
    /// DHCP server granted a lease, a new one or more time for the one that runs.
    fn service_dhcp(&mut self) -> bool {
        let Some(handle) = self.dhcp else { return false };
        match self.sockets.get_mut::<dhcpv4::Socket>(handle).poll() {
            None => false,
            Some(dhcpv4::Event::Configured(lease)) => {
                let address = IpCidr::Ipv4(lease.address);
                if self.iface.ip_addrs() != [address] {
                    self.iface.update_ip_addrs(|addrs| {
                        addrs.clear();
                        let _ = addrs.push(address);
                    });
                }
                match lease.router {
                    Some(router) => {
                        let _ = self.iface.routes_mut().add_default_ipv4_route(router);
                    }
                    None => {
                        self.iface.routes_mut().remove_default_ipv4_route();
                    }
                }
                self.gateway = lease.router.map(|router| router.octets());
                self.dns_servers =
                    lease.dns_servers.iter().map(|s| IpAddress::Ipv4(*s)).collect();
                self.dns_servers.truncate(3);
                self.sockets.get_mut::<dns::Socket>(self.dns).update_servers(&self.dns_servers);
                true
            }
            Some(dhcpv4::Event::Deconfigured) => {
                self.iface.update_ip_addrs(|addrs| addrs.clear());
                self.iface.routes_mut().remove_default_ipv4_route();
                self.gateway = None;
                false
            }
        }
    }

    /// Keeps each listener pool holding `listen_backlog` sockets in LISTEN (up to the
    /// pending cap) and drops pool sockets that died before an accept (e.g. reset). Without the memory
    /// for a new one the pool stays short, and a later pass fills it.
    fn top_up_listeners(&mut self) {
        let target = self.config.listen_backlog.max(1);
        for entry in self.table.values_mut() {
            let Entry::Listener { endpoint, pool } = entry else { continue };
            let mut index = 0;
            while index < pool.len() {
                if self.sockets.get::<tcp::Socket>(pool[index]).state() == tcp::State::Closed {
                    self.sockets.remove(pool[index]);
                    pool.swap_remove(index);
                } else {
                    index += 1;
                }
            }
            let listening = pool
                .iter()
                .filter(|&&h| self.sockets.get::<tcp::Socket>(h).state() == tcp::State::Listen)
                .count();
            let cap = target + LISTENER_PENDING_CAP;
            for _ in listening..target {
                if pool.len() >= cap {
                    break;
                }
                let socket = with_memory(&mut self.sockets, &mut self.closing, || tcp_socket(&self.config));
                let Some(mut socket) = socket else { break };
                if socket.listen(*endpoint).is_ok() {
                    pool.push(self.sockets.add(socket));
                }
            }
        }
    }

    /// Takes the closed connections out of the stack that it need not keep, with their buffers: those that
    /// have ended, those whose [`CLOSING_LIMIT`] is over, and of those that only wait for their peers' end
    /// all but the latest [`CLOSED_KEPT`]. A connection that still has something to send stays.
    fn reap_closed(&mut self, now: Instant) {
        let SmoltcpNet { sockets, closing, .. } = self;
        closing.retain(|closed| {
            let ended = sockets.get::<tcp::Socket>(closed.socket).state() == tcp::State::Closed;
            let stays = !ended && now < closed.until;
            if !stays {
                sockets.remove(closed.socket);
            }
            stays
        });
        forget_waiting(sockets, closing, CLOSED_KEPT);
    }

    /// [`with_memory`] for a call that opens a socket. A program often closes one connection and opens the
    /// next right behind it, and the closed one keeps its memory until its peer has answered. So without
    /// enough memory the stack works on while a connection is closing, for [`MEMORY_WAIT_MS`] at most.
    fn open_with_memory<T>(&mut self, make: fn(&NetConfig) -> Option<T>) -> Option<T> {
        let start = (self.now_ms)();
        loop {
            let made = with_memory(&mut self.sockets, &mut self.closing, || make(&self.config));
            let over = (self.now_ms)().saturating_sub(start) >= MEMORY_WAIT_MS;
            if made.is_some() || self.closing.is_empty() || over {
                return made;
            }
            self.drive();
        }
    }

    /// Closes a TCP socket as a computer does in the background: what the program sent goes out, then the
    /// end of the stream. The socket stays in the stack until then ([`SmoltcpNet::reap_closed`]).
    fn close_tcp(&mut self, socket: SmolHandle) {
        self.sockets.get_mut::<tcp::Socket>(socket).close();
        self.closing.push(Closing { socket, until: self.now() + CLOSING_LIMIT });
    }

    /// Whether a pool socket has completed a handshake and is ready to be `accept`ed
    /// (connected -- or connected and the peer already closed its half).
    fn acceptable(state: tcp::State) -> bool {
        matches!(state, tcp::State::Established | tcp::State::CloseWait)
    }

    /// Whether `handle` is ready for `interest` -- the reactor's readiness predicate,
    /// matching what the corresponding seam call would do:
    /// a `Read`-parked TCP socket wakes for data or a closed receive half (EOF/reset), a
    /// `Write`-parked one for send room or a dead connection (a failed connect must wake
    /// its `connect_check`), a listener for an acceptable pool socket, UDP for a queued
    /// datagram / send room.
    fn is_ready(&self, entry: &Entry, interest: Interest) -> bool {
        match entry {
            Entry::Tcp(smol) => {
                let socket = self.sockets.get::<tcp::Socket>(*smol);
                match interest {
                    Interest::Read => socket.can_recv() || !socket.may_recv(),
                    Interest::Write => socket.can_send() || socket.state() == tcp::State::Closed,
                }
            }
            Entry::Listener { pool, .. } => {
                interest == Interest::Read
                    && pool
                        .iter()
                        .any(|&h| Self::acceptable(self.sockets.get::<tcp::Socket>(h).state()))
            }
            Entry::Udp(smol) => {
                let socket = self.sockets.get::<udp::Socket>(*smol);
                match interest {
                    Interest::Read => socket.can_recv(),
                    Interest::Write => socket.can_send(),
                }
            }
        }
    }

    /// The armed handles currently ready for something that is awaited on them, and those that
    /// were closed under their waiter.
    fn ready_armed(&self) -> Vec<SocketHandle> {
        let mut ready = Vec::new();
        for (&handle, waits) in &self.armed {
            let over = match self.table.get(&handle) {
                Some(entry) => waits.any(|interest| self.is_ready(entry, interest)),
                None => true,
            };
            if over {
                ready.push(handle);
            }
        }
        ready
    }

    /// The largest datagram that a socket can send: what its send buffer holds, and no more than one
    /// frame of the link carries.
    fn largest_datagram(&self) -> usize {
        let packet = self.device.capabilities().ip_mtu();
        self.config.udp_buffer.min(packet.saturating_sub(IPV4_HEADER_LEN + UDP_HEADER_LEN))
    }

    /// Runs `operation` until it stops reporting `None` ("would block") or the configured
    /// grace passes, driving the stack between checks -- the scheduler-less embedder's
    /// in-op wait (see [`NetConfig::would_block_grace_ms`]). With no grace configured the
    /// single upfront check is all that runs.
    fn with_grace<T>(&mut self, mut operation: impl FnMut(&mut Self) -> Option<T>) -> Option<T> {
        if let Some(result) = operation(self) {
            return Some(result);
        }
        if self.config.would_block_grace_ms == 0 {
            return None;
        }
        let deadline = (self.now_ms)().saturating_add(self.config.would_block_grace_ms);
        while (self.now_ms)() < deadline {
            self.drive();
            if let Some(result) = operation(self) {
                return Some(result);
            }
        }
        None
    }

    /// A dotted-quad IPv4 literal (or "localhost"), resolved without a DNS query.
    fn literal(host: &str) -> Option<Vec<Vec<u8>>> {
        if host == "localhost" {
            return Some(vec![vec![127, 0, 0, 1]]);
        }
        host.parse::<core::net::Ipv4Addr>().ok().map(|ip| vec![ip.octets().to_vec()])
    }
}

impl<D: Device> core::fmt::Debug for SmoltcpNet<D> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SmoltcpNet")
            .field("sockets", &self.table.len())
            .field("armed", &self.armed.len())
            .field("dhcp", &self.dhcp.is_some())
            .finish()
    }
}

impl<D: Device> NetBackend for SmoltcpNet<D> {
    fn resolve(&mut self, host: &str) -> Vec<Vec<u8>> {
        if let Some(literal) = Self::literal(host) {
            return literal;
        }
        if self.dns_servers.is_empty() {
            return Vec::new();
        }
        let query = match self
            .sockets
            .get_mut::<dns::Socket>(self.dns)
            .start_query(self.iface.context(), host, DnsQueryType::A)
        {
            Ok(query) => query,
            Err(_) => return Vec::new(),
        };
        let deadline = (self.now_ms)().saturating_add(DNS_TIMEOUT_MS);
        loop {
            self.drive();
            match self.sockets.get_mut::<dns::Socket>(self.dns).get_query_result(query) {
                Ok(addrs) => return addrs.iter().map(addr_bytes).collect(),
                Err(dns::GetQueryResultError::Pending) => {}
                Err(dns::GetQueryResultError::Failed) => return Vec::new(),
            }
            if (self.now_ms)() >= deadline {
                self.sockets.get_mut::<dns::Socket>(self.dns).cancel_query(query);
                return Vec::new();
            }
        }
    }

    fn tcp_connect(&mut self, addr: &[u8], port: u16) -> NetResult<SocketHandle> {
        let Some(remote) = ip_from_bytes(addr) else {
            return NetResult::Error;
        };
        let Some(mut socket) = self.open_with_memory(tcp_socket) else {
            return NetResult::Error;
        };
        let Some(local_port) = self.free_port() else {
            return NetResult::Error;
        };
        if socket
            .connect(self.iface.context(), IpEndpoint::new(remote, port), local_port)
            .is_err()
        {
            return NetResult::Error;
        }
        let smol = self.sockets.add(socket);
        let handle = self.fresh();
        self.table.insert(handle, Entry::Tcp(smol));
        self.drive();
        NetResult::Ready(handle)
    }

    fn connect_check(&mut self, socket: SocketHandle) -> NetResult<()> {
        self.drive();
        let outcome = self.with_grace(|net| {
            let Some(Entry::Tcp(smol)) = net.table.get(&socket) else {
                return Some(NetResult::Error);
            };
            match net.sockets.get::<tcp::Socket>(*smol).state() {
                tcp::State::Established | tcp::State::CloseWait => Some(NetResult::Ready(())),
                tcp::State::SynSent | tcp::State::SynReceived => None,
                _ => Some(NetResult::Error),
            }
        });
        outcome.unwrap_or(NetResult::WouldBlock)
    }

    fn tcp_listen(&mut self, addr: &[u8], port: u16, _backlog: i32) -> NetResult<SocketHandle> {
        let Some(bind_addr) = ip_from_bytes(addr) else {
            return NetResult::Error;
        };
        let Some(port) = self.bound_port(port) else {
            return NetResult::Error;
        };
        let endpoint = IpListenEndpoint {
            addr: Some(bind_addr).filter(|ip| !ip.is_unspecified()),
            port,
        };
        let Some(mut first) = self.open_with_memory(tcp_socket) else {
            return NetResult::Error;
        };
        if first.listen(endpoint).is_err() {
            return NetResult::Error;
        }
        let pool = vec![self.sockets.add(first)];
        let handle = self.fresh();
        self.table.insert(handle, Entry::Listener { endpoint, pool });
        self.drive();
        NetResult::Ready(handle)
    }

    fn accept(&mut self, listener: SocketHandle) -> NetResult<SocketHandle> {
        self.drive();
        let taken = self.with_grace(|net| {
            let Some(Entry::Listener { pool, .. }) = net.table.get_mut(&listener) else {
                return Some(Err(()));
            };
            let mut found = None;
            for (index, &smol) in pool.iter().enumerate() {
                if Self::acceptable(net.sockets.get::<tcp::Socket>(smol).state()) {
                    found = Some(index);
                    break;
                }
            }
            found.map(|index| Ok(pool.swap_remove(index)))
        });
        match taken {
            Some(Ok(smol)) => {
                let handle = self.fresh();
                self.table.insert(handle, Entry::Tcp(smol));
                self.drive();
                NetResult::Ready(handle)
            }
            Some(Err(())) => NetResult::Error,
            None => NetResult::WouldBlock,
        }
    }

    fn recv(&mut self, socket: SocketHandle, buf: &mut [u8]) -> NetResult<usize> {
        self.drive();
        let outcome = self.with_grace(|net| {
            let Some(Entry::Tcp(smol)) = net.table.get(&socket) else {
                return Some(NetResult::Error);
            };
            match net.sockets.get_mut::<tcp::Socket>(*smol).recv_slice(buf) {
                Ok(0) if !buf.is_empty() => None,
                Ok(n) => Some(NetResult::Ready(n)),
                Err(tcp::RecvError::Finished) => Some(NetResult::Ready(0)),
                Err(tcp::RecvError::InvalidState) => Some(NetResult::Error),
            }
        });
        outcome.unwrap_or(NetResult::WouldBlock)
    }

    fn send(&mut self, socket: SocketHandle, buf: &[u8]) -> NetResult<usize> {
        let outcome = self.with_grace(|net| {
            let Some(Entry::Tcp(smol)) = net.table.get(&socket) else {
                return Some(NetResult::Error);
            };
            match net.sockets.get_mut::<tcp::Socket>(*smol).send_slice(buf) {
                Ok(0) if !buf.is_empty() => None,
                Ok(n) => Some(NetResult::Ready(n)),
                Err(tcp::SendError::InvalidState) => Some(NetResult::Error),
            }
        });
        self.drive();
        outcome.unwrap_or(NetResult::WouldBlock)
    }

    fn udp_bind(&mut self, addr: &[u8], port: u16) -> NetResult<SocketHandle> {
        let Some(bind_addr) = ip_from_bytes(addr) else {
            return NetResult::Error;
        };
        let Some(port) = self.bound_port(port) else {
            return NetResult::Error;
        };
        let Some(mut socket) = self.open_with_memory(udp_socket) else {
            return NetResult::Error;
        };
        let endpoint = IpListenEndpoint {
            addr: Some(bind_addr).filter(|ip| !ip.is_unspecified()),
            port,
        };
        if socket.bind(endpoint).is_err() {
            return NetResult::Error;
        }
        let smol = self.sockets.add(socket);
        let handle = self.fresh();
        self.table.insert(handle, Entry::Udp(smol));
        NetResult::Ready(handle)
    }

    fn udp_send_to(
        &mut self,
        socket: SocketHandle,
        buf: &[u8],
        addr: &[u8],
        port: u16,
    ) -> NetResult<usize> {
        let Some(remote) = ip_from_bytes(addr) else {
            return NetResult::Error;
        };
        if buf.len() > self.largest_datagram() {
            return NetResult::Error;
        }
        let Some(Entry::Udp(smol)) = self.table.get(&socket) else {
            return NetResult::Error;
        };
        let result = match self
            .sockets
            .get_mut::<udp::Socket>(*smol)
            .send_slice(buf, IpEndpoint::new(remote, port))
        {
            Ok(()) => NetResult::Ready(buf.len()),
            Err(udp::SendError::BufferFull) => NetResult::WouldBlock,
            Err(udp::SendError::Unaddressable) => NetResult::Error,
        };
        self.drive();
        result
    }

    fn udp_recv_from(
        &mut self,
        socket: SocketHandle,
        buf: &mut [u8],
        sender_addr: &mut [u8],
    ) -> NetResult<(usize, usize, u16)> {
        self.drive();
        let outcome = self.with_grace(|net| {
            let Some(Entry::Udp(smol)) = net.table.get(&socket) else {
                return Some(NetResult::Error);
            };
            match net.sockets.get_mut::<udp::Socket>(*smol).recv() {
                Ok((payload, meta)) => {
                    let n = payload.len().min(buf.len());
                    buf[..n].copy_from_slice(&payload[..n]);
                    let bytes = addr_bytes(&meta.endpoint.addr);
                    let len = bytes.len().min(sender_addr.len());
                    sender_addr[..len].copy_from_slice(&bytes[..len]);
                    Some(NetResult::Ready((n, len, meta.endpoint.port)))
                }
                Err(udp::RecvError::Exhausted) => None,
                Err(udp::RecvError::Truncated) => Some(NetResult::Error),
            }
        });
        outcome.unwrap_or(NetResult::WouldBlock)
    }

    /// The UDP receive buffer's size: a datagram larger than the socket's payload buffer is
    /// dropped on arrival rather than stored, so none larger is ever delivered.
    fn udp_max_datagram(&mut self, _socket: SocketHandle) -> usize {
        self.config.udp_buffer
    }

    fn local_port(&mut self, socket: SocketHandle) -> Option<u16> {
        match self.table.get(&socket)? {
            Entry::Tcp(smol) => {
                self.sockets.get::<tcp::Socket>(*smol).local_endpoint().map(|e| e.port)
            }
            Entry::Listener { endpoint, .. } => Some(endpoint.port),
            Entry::Udp(smol) => {
                let port = self.sockets.get::<udp::Socket>(*smol).endpoint().port;
                (port != 0).then_some(port)
            }
        }
    }

    fn close(&mut self, socket: SocketHandle) {
        let Some(entry) = self.table.remove(&socket) else { return };
        match entry {
            Entry::Tcp(smol) => self.close_tcp(smol),
            Entry::Listener { pool, .. } => {
                for smol in pool {
                    self.close_tcp(smol);
                }
            }
            Entry::Udp(smol) => {
                self.sockets.get_mut::<udp::Socket>(smol).close();
                self.sockets.remove(smol);
            }
        }
        self.drive();
    }

    fn register(&mut self, socket: SocketHandle, interest: Interest) {
        self.armed.entry(socket).or_default().add(interest);
    }

    fn deregister(&mut self, socket: SocketHandle) {
        self.armed.remove(&socket);
    }

    fn poll(&mut self, timeout_ms: Option<u64>) -> Vec<SocketHandle> {
        let limit = timeout_ms.unwrap_or(self.config.max_block_ms);
        let start = (self.now_ms)();
        loop {
            self.drive();
            let ready = self.ready_armed();
            if !ready.is_empty() {
                return ready;
            }
            if (self.now_ms)().saturating_sub(start) >= limit {
                return Vec::new();
            }
        }
    }

    fn network_available(&mut self) -> bool {
        self.drive();
        self.available()
    }

    fn interface_count(&mut self) -> u32 {
        1
    }

    fn interface_info(&mut self, index: u32) -> Option<InterfaceInfo> {
        if index != 0 {
            return None;
        }
        let ipv4 = self.iface.ipv4_addr().map(|addr| addr.octets());
        let subnet = self
            .iface
            .ip_addrs()
            .first()
            .map_or([0, 0, 0, 0], |cidr| prefix_to_mask(cidr.prefix_len()));
        Some(InterfaceInfo {
            oper_status: self.oper_status(ipv4.is_some()),
            kind: if self.wifi.is_some() { IfaceKind::Wireless80211 } else { IfaceKind::Ethernet },
            ipv4: ipv4.unwrap_or([0, 0, 0, 0]),
            subnet,
            gateway: self.gateway.unwrap_or([0, 0, 0, 0]),
            dhcp_enabled: self.dhcp.is_some(),
        })
    }

    fn change_counts(&mut self) -> Option<(u32, u32)> {
        self.drive();
        Some((self.seen.availability_changes, self.seen.addressing_changes))
    }

    fn wifi(&mut self) -> Option<&mut dyn WifiControl> {
        let view = self.wifi?;
        self.drive();
        Some(view(&mut self.device))
    }

    fn idle(&mut self, millis: u64) -> bool {
        if self.wifi.is_none() {
            return false;
        }
        let end = (self.now_ms)().saturating_add(millis);
        loop {
            self.drive();
            if (self.now_ms)() >= end {
                return true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicU64, Ordering};

    /// The AOT loopback tier's clock stand-in: every read advances one "millisecond"
    /// (`lamella-runtime-support-net`'s `counting_now_ms`), so the in-op grace window
    /// always makes progress in a bounded number of calls.
    static TICKS: AtomicU64 = AtomicU64::new(0);
    fn counting_now_ms() -> u64 {
        TICKS.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The scheduler-less single-thread loopback the AOT QEMU e2e runs
    /// (`lamella_net_support_init_loopback`): smoltcp's in-memory device at 127.0.0.1/8,
    /// the counting clock, and the 50 ms in-op grace.
    fn loopback_net() -> SmoltcpNet<smoltcp::phy::Loopback> {
        let device = smoltcp::phy::Loopback::new(smoltcp::phy::Medium::Ethernet);
        let mut config = NetConfig::new(
            [0x02, 0, 0, 0, 0, 0x01],
            IpSetup::Static {
                addr: [127, 0, 0, 1],
                prefix_len: 8,
                gateway: None,
                dns: Vec::new(),
            },
        );
        config.would_block_grace_ms = 50;
        SmoltcpNet::new(device, config, counting_now_ms, 0x6c61_6d65_6c6c_6100)
    }

    #[test]
    fn interface_info_reports_the_static_loopback_config() {
        let mut net = loopback_net();
        assert!(net.network_available());
        assert_eq!(net.interface_count(), 1);
        let info = net.interface_info(0).expect("interface 0");
        assert_eq!(info.ipv4, [127, 0, 0, 1]);
        assert_eq!(info.subnet, [255, 0, 0, 0]);
        assert_eq!(info.oper_status, OperStatus::Up);
        assert_eq!(info.kind, IfaceKind::Ethernet);
        assert_eq!(info.gateway, [0, 0, 0, 0]);
        assert!(!info.dhcp_enabled);
        assert!(net.interface_info(1).is_none());
    }

    /// Busy-retries `operation` like the managed poll loops (`Socket.cs` spins on the
    /// WouldBlock sentinel), bounded so a stack that stops progressing fails the test
    /// instead of hanging it.
    fn busy_poll<T>(what: &str, mut operation: impl FnMut() -> NetResult<T>) -> T {
        for _ in 0..10_000 {
            match operation() {
                NetResult::Ready(value) => return value,
                NetResult::WouldBlock => {}
                NetResult::Error => panic!("{what}: error"),
            }
        }
        panic!("{what}: still would-block after 10000 retries");
    }

    /// The whole-managed-Socket QEMU e2e's exact shape, on the host: bind+listen,
    /// connect, accept, `client.Send({40, 2})` -> `accepted.Receive(buf)` == 42's worth
    /// of payload. One single-threaded stack; every wait is the seam's own in-op grace.
    #[test]
    fn loopback_moves_bytes_from_client_to_accepted_socket() {
        let mut net = loopback_net();
        let listener = busy_poll("listen", || net.tcp_listen(&[0, 0, 0, 0], 4242, 2));
        let client = busy_poll("connect-start", || net.tcp_connect(&[127, 0, 0, 1], 4242));
        busy_poll("connect", || net.connect_check(client));
        let accepted = busy_poll("accept", || net.accept(listener));

        let sent = busy_poll("send", || net.send(client, &[40, 2]));
        assert_eq!(sent, 2, "the client queues the whole payload");
        let mut buf = [0u8; 8];
        let received = busy_poll("receive", || net.recv(accepted, &mut buf));
        assert_eq!(received, 2, "the payload crosses the loopback");
        assert_eq!(&buf[..2], &[40, 2]);
    }
}
