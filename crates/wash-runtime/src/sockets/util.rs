use core::fmt;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use core::str::FromStr as _;
use core::time::Duration;

use rustix::fd::AsFd;
use rustix::io::Errno;
use rustix::net::{bind, connect, connect_unspec, getsockname, sockopt};
use tracing::debug;

use super::SocketAddressFamily;

#[derive(Debug)]
pub enum ErrorCode {
    Unknown,
    AccessDenied,
    NotSupported,
    InvalidArgument,
    OutOfMemory,
    Timeout,
    InvalidState,
    AddressNotBindable,
    AddressInUse,
    RemoteUnreachable,
    ConnectionRefused,
    ConnectionReset,
    ConnectionAborted,
    DatagramTooLarge,
    NotInProgress,
    ConcurrencyConflict,
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for ErrorCode {}

fn is_deprecated_ipv4_compatible(addr: Ipv6Addr) -> bool {
    matches!(addr.segments(), [0, 0, 0, 0, 0, 0, _, _])
        && addr != Ipv6Addr::UNSPECIFIED
        && addr != Ipv6Addr::LOCALHOST
}

pub fn is_valid_address_family(addr: IpAddr, socket_family: SocketAddressFamily) -> bool {
    match (socket_family, addr) {
        (SocketAddressFamily::Ipv4, IpAddr::V4(..)) => true,
        (SocketAddressFamily::Ipv6, IpAddr::V6(ipv6)) => {
            // Reject IPv4-*compatible* IPv6 addresses. They have been deprecated
            // since 2006, OS handling of them is inconsistent and our own
            // validations don't take them into account either.
            // Note that these are not the same as IPv4-*mapped* IPv6 addresses.
            !is_deprecated_ipv4_compatible(ipv6) && ipv6.to_ipv4_mapped().is_none()
        }
        _ => false,
    }
}

pub fn is_valid_remote_address(addr: SocketAddr) -> bool {
    !addr.ip().to_canonical().is_unspecified() && addr.port() != 0
}

/// Whether `a` and `b` name the same UDP peer. Only ip and port count: a v6
/// address can carry a flow label or scope id the other spelling lacks.
pub fn is_same_peer(a: SocketAddr, b: SocketAddr) -> bool {
    a.ip() == b.ip() && a.port() == b.port()
}

pub fn is_valid_unicast_address(addr: IpAddr) -> bool {
    match addr.to_canonical() {
        IpAddr::V4(ipv4) => !ipv4.is_multicast() && !ipv4.is_broadcast(),
        IpAddr::V6(ipv6) => !ipv6.is_multicast(),
    }
}

pub fn to_ipv4_addr(addr: (u8, u8, u8, u8)) -> Ipv4Addr {
    let (x0, x1, x2, x3) = addr;
    Ipv4Addr::new(x0, x1, x2, x3)
}

pub fn from_ipv4_addr(addr: Ipv4Addr) -> (u8, u8, u8, u8) {
    let [x0, x1, x2, x3] = addr.octets();
    (x0, x1, x2, x3)
}

pub fn to_ipv6_addr(addr: (u16, u16, u16, u16, u16, u16, u16, u16)) -> Ipv6Addr {
    let (x0, x1, x2, x3, x4, x5, x6, x7) = addr;
    Ipv6Addr::new(x0, x1, x2, x3, x4, x5, x6, x7)
}

pub fn from_ipv6_addr(addr: Ipv6Addr) -> (u16, u16, u16, u16, u16, u16, u16, u16) {
    let [x0, x1, x2, x3, x4, x5, x6, x7] = addr.segments();
    (x0, x1, x2, x3, x4, x5, x6, x7)
}

/*
 * Syscalls wrappers with (opinionated) portability fixes.
 */

pub fn normalize_get_buffer_size(value: usize) -> usize {
    if cfg!(target_os = "linux") {
        // Linux doubles the value passed to setsockopt to allow space for bookkeeping overhead.
        // getsockopt returns this internally doubled value.
        // We'll half the value to at least get it back into the same ballpark that the application requested it in.
        //
        // This normalized behavior is tested for in: test-programs/src/bin/preview2_tcp_sockopts.rs
        value / 2
    } else {
        value
    }
}

pub fn normalize_set_buffer_size(value: usize) -> usize {
    value.clamp(1, i32::MAX as usize)
}

impl From<std::io::Error> for ErrorCode {
    fn from(value: std::io::Error) -> Self {
        (&value).into()
    }
}

impl From<&std::io::Error> for ErrorCode {
    fn from(value: &std::io::Error) -> Self {
        // Attempt the more detailed native error code first:
        if let Some(errno) = Errno::from_io_error(value) {
            return errno.into();
        }

        match value.kind() {
            std::io::ErrorKind::AddrInUse => Self::AddressInUse,
            std::io::ErrorKind::AddrNotAvailable => Self::AddressNotBindable,
            std::io::ErrorKind::ConnectionAborted => Self::ConnectionAborted,
            std::io::ErrorKind::ConnectionRefused => Self::ConnectionRefused,
            std::io::ErrorKind::ConnectionReset => Self::ConnectionReset,
            std::io::ErrorKind::InvalidInput => Self::InvalidArgument,
            std::io::ErrorKind::NotConnected => Self::InvalidState,
            std::io::ErrorKind::OutOfMemory => Self::OutOfMemory,
            std::io::ErrorKind::PermissionDenied => Self::AccessDenied,
            std::io::ErrorKind::TimedOut => Self::Timeout,
            std::io::ErrorKind::Unsupported => Self::NotSupported,
            _ => {
                debug!("unknown I/O error: {value}");
                Self::Unknown
            }
        }
    }
}

impl From<Errno> for ErrorCode {
    fn from(value: Errno) -> Self {
        (&value).into()
    }
}

impl From<&Errno> for ErrorCode {
    fn from(value: &Errno) -> Self {
        match *value {
            #[cfg(not(windows))]
            Errno::PERM => Self::AccessDenied,
            Errno::ACCESS => Self::AccessDenied,
            Errno::ADDRINUSE => Self::AddressInUse,
            Errno::ADDRNOTAVAIL => Self::AddressNotBindable,
            Errno::TIMEDOUT => Self::Timeout,
            Errno::CONNREFUSED => Self::ConnectionRefused,
            Errno::CONNRESET => Self::ConnectionReset,
            Errno::CONNABORTED => Self::ConnectionAborted,
            Errno::INVAL => Self::InvalidArgument,
            Errno::HOSTUNREACH => Self::RemoteUnreachable,
            Errno::HOSTDOWN => Self::RemoteUnreachable,
            Errno::NETDOWN => Self::RemoteUnreachable,
            Errno::NETUNREACH => Self::RemoteUnreachable,
            #[cfg(target_os = "linux")]
            Errno::NONET => Self::RemoteUnreachable,
            Errno::ISCONN => Self::InvalidState,
            Errno::NOTCONN => Self::InvalidState,
            Errno::DESTADDRREQ => Self::InvalidState,
            Errno::MSGSIZE => Self::DatagramTooLarge,
            #[cfg(not(windows))]
            Errno::NOMEM => Self::OutOfMemory,
            Errno::NOBUFS => Self::OutOfMemory,
            Errno::OPNOTSUPP => Self::NotSupported,
            Errno::NOPROTOOPT => Self::NotSupported,
            Errno::PFNOSUPPORT => Self::NotSupported,
            Errno::PROTONOSUPPORT => Self::NotSupported,
            Errno::PROTOTYPE => Self::NotSupported,
            Errno::SOCKTNOSUPPORT => Self::NotSupported,
            Errno::AFNOSUPPORT => Self::NotSupported,

            // FYI, EINPROGRESS should have already been handled by connect.
            _ => {
                debug!("unknown I/O error: {value}");
                Self::Unknown
            }
        }
    }
}

pub fn get_ip_ttl(fd: impl AsFd) -> Result<u8, ErrorCode> {
    let v = sockopt::ip_ttl(fd)?;
    let Ok(v) = v.try_into() else {
        return Err(ErrorCode::NotSupported);
    };
    Ok(v)
}

pub fn get_ipv6_unicast_hops(fd: impl AsFd) -> Result<u8, ErrorCode> {
    let v = sockopt::ipv6_unicast_hops(fd)?;
    Ok(v)
}

pub fn get_unicast_hop_limit(fd: impl AsFd, family: SocketAddressFamily) -> Result<u8, ErrorCode> {
    match family {
        SocketAddressFamily::Ipv4 => get_ip_ttl(fd),
        SocketAddressFamily::Ipv6 => get_ipv6_unicast_hops(fd),
    }
}

pub fn set_unicast_hop_limit(
    fd: impl AsFd,
    family: SocketAddressFamily,
    value: u8,
) -> Result<(), ErrorCode> {
    if value == 0 {
        // WIT: "If the provided value is 0, an `invalid-argument` error is returned."
        //
        // A well-behaved IP application should never send out new packets with TTL 0.
        // We validate the value ourselves because OS'es are not consistent in this.
        // On Linux the validation is even inconsistent between their IPv4 and IPv6 implementation.
        return Err(ErrorCode::InvalidArgument);
    }
    match family {
        SocketAddressFamily::Ipv4 => {
            sockopt::set_ip_ttl(fd, value.into())?;
        }
        SocketAddressFamily::Ipv6 => {
            sockopt::set_ipv6_unicast_hops(fd, Some(value))?;
        }
    }
    Ok(())
}

pub fn receive_buffer_size(fd: impl AsFd) -> Result<u64, ErrorCode> {
    let v = sockopt::socket_recv_buffer_size(fd)?;
    Ok(normalize_get_buffer_size(v).try_into().unwrap_or(u64::MAX))
}

pub fn set_receive_buffer_size(fd: impl AsFd, value: u64) -> Result<usize, ErrorCode> {
    if value == 0 {
        // WIT: "If the provided value is 0, an `invalid-argument` error is returned."
        return Err(ErrorCode::InvalidArgument);
    }
    let value = value.try_into().unwrap_or(usize::MAX);
    let value = normalize_set_buffer_size(value);
    match sockopt::set_socket_recv_buffer_size(fd, value) {
        // Most platforms (Linux, Windows, Fuchsia, Solaris, Illumos, Haiku, ESP-IDF, ..and more?) treat the value
        // passed to SO_SNDBUF/SO_RCVBUF as a performance tuning hint and silently clamp the input if it exceeds
        // their capability.
        // As far as I can see, only the *BSD family views this option as a hard requirement and fails when the
        // value is out of range. We normalize this behavior in favor of the more commonly understood
        // "performance hint" semantics. In other words; even ENOBUFS is "Ok".
        // A future improvement could be to query the corresponding sysctl on *BSD platforms and clamp the input
        // `size` ourselves, to completely close the gap with other platforms.
        //
        // This normalized behavior is tested for in: test-programs/src/bin/preview2_tcp_sockopts.rs
        Err(Errno::NOBUFS) => {}
        Err(err) => return Err(err.into()),
        _ => {}
    };
    Ok(value)
}

pub fn send_buffer_size(fd: impl AsFd) -> Result<u64, ErrorCode> {
    let v = sockopt::socket_send_buffer_size(fd)?;
    Ok(normalize_get_buffer_size(v).try_into().unwrap_or(u64::MAX))
}

pub fn set_send_buffer_size(fd: impl AsFd, value: u64) -> Result<usize, ErrorCode> {
    if value == 0 {
        // WIT: "If the provided value is 0, an `invalid-argument` error is returned."
        return Err(ErrorCode::InvalidArgument);
    }
    let value = value.try_into().unwrap_or(usize::MAX);
    let value = normalize_set_buffer_size(value);
    match sockopt::set_socket_send_buffer_size(fd, value) {
        Err(Errno::NOBUFS) => {}
        Err(err) => return Err(err.into()),
        _ => {}
    };
    Ok(value)
}

pub fn set_keep_alive_idle_time(fd: impl AsFd, value: u64) -> Result<u64, ErrorCode> {
    const NANOS_PER_SEC: u64 = 1_000_000_000;

    // Ensure that the value passed to the actual syscall never gets rounded down to 0.
    const MIN: u64 = NANOS_PER_SEC;

    // Cap it at Linux' maximum, which appears to have the lowest limit across our supported platforms.
    const MAX: u64 = (i16::MAX as u64) * NANOS_PER_SEC;

    if value == 0 {
        // WIT: "If the provided value is 0, an `invalid-argument` error is returned."
        return Err(ErrorCode::InvalidArgument);
    }
    let value = value.clamp(MIN, MAX);
    sockopt::set_tcp_keepidle(fd, Duration::from_nanos(value))?;
    Ok(value)
}

pub fn set_keep_alive_interval(fd: impl AsFd, value: Duration) -> Result<(), ErrorCode> {
    // Ensure that any fractional value passed to the actual syscall never gets rounded down to 0.
    const MIN: Duration = Duration::from_secs(1);

    // Cap it at Linux' maximum, which appears to have the lowest limit across our supported platforms.
    const MAX: Duration = Duration::from_secs(i16::MAX as u64);

    if value <= Duration::ZERO {
        // WIT: "If the provided value is 0, an `invalid-argument` error is returned."
        return Err(ErrorCode::InvalidArgument);
    }
    sockopt::set_tcp_keepintvl(fd, value.clamp(MIN, MAX))?;
    Ok(())
}

pub fn set_keep_alive_count(fd: impl AsFd, value: u32) -> Result<(), ErrorCode> {
    const MIN_CNT: u32 = 1;
    // Cap it at Linux' maximum, which appears to have the lowest limit across our supported platforms.
    const MAX_CNT: u32 = i8::MAX as u32;

    if value == 0 {
        // WIT: "If the provided value is 0, an `invalid-argument` error is returned."
        return Err(ErrorCode::InvalidArgument);
    }
    sockopt::set_tcp_keepcnt(fd, value.clamp(MIN_CNT, MAX_CNT))?;
    Ok(())
}

pub fn tcp_bind(
    socket: &tokio::net::TcpSocket,
    local_address: SocketAddr,
) -> Result<(), ErrorCode> {
    // From the WASI spec:
    // > The bind operation shouldn't be affected by the TIME_WAIT state of a
    // > recently closed socket on the same local address. In practice this
    // > means that the SO_REUSEADDR socket option should be set implicitly on
    // > all platforms, except on Windows where this is the default behavior
    // > and SO_REUSEADDR performs something different.
    #[cfg(not(windows))]
    {
        _ = sockopt::set_socket_reuseaddr(socket, true);
    }

    // Perform the OS bind call.
    socket
        .bind(local_address)
        .map_err(|err| match Errno::from_io_error(&err) {
            // From https://pubs.opengroup.org/onlinepubs/9699919799/functions/bind.html:
            // > [EAFNOSUPPORT] The specified address is not a valid address for the address family of the specified socket
            //
            // The most common reasons for this error should have already
            // been handled by our own validation slightly higher up in this
            // function. This error mapping is here just in case there is
            // an edge case we didn't catch.
            Some(Errno::AFNOSUPPORT) => ErrorCode::InvalidArgument,
            // See: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-bind#:~:text=WSAENOBUFS
            // Windows returns WSAENOBUFS when the ephemeral ports have been exhausted.
            #[cfg(windows)]
            Some(Errno::NOBUFS) => ErrorCode::AddressInUse,
            _ => err.into(),
        })
}

pub fn udp_socket(family: SocketAddressFamily) -> std::io::Result<tokio::net::UdpSocket> {
    // Rust's TCP connect initializes Winsock before rustix creates a UDP socket.
    #[cfg(windows)]
    static INIT: std::sync::Once = std::sync::Once::new();
    #[cfg(windows)]
    INIT.call_once(|| {
        let _ = std::net::TcpStream::connect(std::net::SocketAddrV4::new(
            std::net::Ipv4Addr::UNSPECIFIED,
            0,
        ));
    });

    #[cfg(not(any(windows, target_vendor = "apple")))]
    let flags = rustix::net::SocketFlags::CLOEXEC | rustix::net::SocketFlags::NONBLOCK;
    #[cfg(any(windows, target_vendor = "apple"))]
    let flags = rustix::net::SocketFlags::empty();

    let socket = rustix::net::socket_with(
        match family {
            SocketAddressFamily::Ipv4 => rustix::net::AddressFamily::INET,
            SocketAddressFamily::Ipv6 => rustix::net::AddressFamily::INET6,
        },
        rustix::net::SocketType::DGRAM,
        flags,
        None,
    )?;
    #[cfg(target_vendor = "apple")]
    rustix::io::ioctl_fioclex(&socket)?;
    #[cfg(any(windows, target_vendor = "apple"))]
    rustix::io::ioctl_fionbio(&socket, true)?;

    if family == SocketAddressFamily::Ipv6 {
        rustix::net::sockopt::set_ipv6_v6only(&socket, true)?;
    }

    tokio::net::UdpSocket::try_from(std::net::UdpSocket::from(socket))
}

pub fn udp_bind(sockfd: impl AsFd, addr: SocketAddr) -> Result<(), ErrorCode> {
    bind(sockfd, &addr).map_err(|err| match err {
        // See: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-bind#:~:text=WSAENOBUFS
        // Windows returns WSAENOBUFS when the ephemeral ports have been exhausted.
        #[cfg(windows)]
        Errno::NOBUFS => ErrorCode::AddressInUse,
        // From https://pubs.opengroup.org/onlinepubs/9699919799/functions/bind.html:
        // > [EAFNOSUPPORT] The specified address is not a valid address for the address family of the specified socket
        //
        // The most common reasons for this error should have already
        // been handled by our own validation slightly higher up in this
        // function. This error mapping is here just in case there is
        // an edge case we didn't catch.
        Errno::AFNOSUPPORT => ErrorCode::InvalidArgument,
        _ => err.into(),
    })
}

pub fn udp_connect(sockfd: impl AsFd, addr: SocketAddr) -> Result<(), Errno> {
    match connect(sockfd.as_fd(), &addr) {
        // When connecting a UDP socket, the OS looks up the best route to the
        // remote address and selects an appropriate outgoing interface.
        // If the new destination routes through an interface different than the
        // previously selected interface, most operating systems will
        // automatically update the socket's local address to match that route.
        //
        // Linux however doesn't do that automatically and we manually
        // dissolve the existing association and then connect again to the
        // new destination.
        #[cfg(target_os = "linux")]
        Err(Errno::INVAL) => {
            _ = udp_disconnect(sockfd.as_fd());
            connect(sockfd.as_fd(), &addr)
        }
        r => r,
    }
}

/// Dissolves the socket's association, keeping its local port.
///
/// Linux releases the port of a socket bound with port 0 when it
/// disconnects, so the next send would pick a fresh one and a peer that
/// already has the address would lose the socket. Binding the port back
/// keeps the address stable, which an unspecified socket relies on: its
/// loopback half is registered under this same port.
///
/// macOS clears the local IP instead and refuses a second bind, so a socket
/// bound to one address accepts datagrams for any local address afterwards.
pub fn udp_disconnect(sockfd: impl AsFd) -> Result<(), Errno> {
    let sockfd = sockfd.as_fd();
    let before = local_address(sockfd)?;
    dissolve(sockfd)?;
    let after = local_address(sockfd)?;
    if after.port() == 0 && before.port() != 0 {
        bind(sockfd, &SocketAddr::new(after.ip(), before.port()))?;
    }
    Ok(())
}

fn local_address(sockfd: impl AsFd) -> Result<SocketAddr, Errno> {
    SocketAddr::try_from(getsockname(sockfd)?)
}

fn dissolve(sockfd: impl AsFd) -> Result<(), Errno> {
    match connect_unspec(sockfd) {
        // BSD platforms return an error even if the UDP socket was disconnected successfully.
        //
        // MacOS was kind enough to document this: https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/connect.2.html
        // > Datagram sockets may dissolve the association by connecting to an
        // > invalid address, such as a null address or an address with the address
        // > family set to AF_UNSPEC (the error EAFNOSUPPORT will be harmlessly
        // > returned).
        //
        // ... except that this appears to be incomplete, because experiments
        // have shown that MacOS actually returns EINVAL, depending on the
        // address family of the socket.
        #[cfg(target_os = "macos")]
        Err(Errno::INVAL | Errno::AFNOSUPPORT) => Ok(()),
        r => r,
    }
}

pub fn parse_host(name: &str) -> Result<url::Host, ErrorCode> {
    // `url::Host::parse` serves us two functions:
    // 1. validate the input is a valid domain name or IP,
    // 2. convert unicode domains to punycode.
    match url::Host::parse(name) {
        Ok(host) => Ok(host),

        // `url::Host::parse` doesn't understand bare IPv6 addresses without [brackets]
        Err(_) => {
            if let Ok(addr) = Ipv6Addr::from_str(name) {
                Ok(url::Host::Ipv6(addr))
            } else {
                Err(ErrorCode::InvalidArgument)
            }
        }
    }
}

/// Returns the implicit bind address for a given address family (port 0, unspecified IP).
/// Used by P3 for implicit bind before listen.
pub fn implicit_bind_addr(family: SocketAddressFamily) -> SocketAddr {
    let ip = match family {
        SocketAddressFamily::Ipv4 => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        SocketAddressFamily::Ipv6 => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    SocketAddr::new(ip, 0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn test_udp_socket_ipv4() {
        let sock = udp_socket(SocketAddressFamily::Ipv4);
        assert!(sock.is_ok());
    }

    #[tokio::test]
    async fn test_udp_socket_ipv6() {
        let sock = udp_socket(SocketAddressFamily::Ipv6);
        assert!(sock.is_ok());
    }

    #[tokio::test]
    async fn test_udp_bind_ipv4_ephemeral() {
        let sock = udp_socket(SocketAddressFamily::Ipv4).unwrap();
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let result = udp_bind(&sock, addr);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_udp_bind_ipv6_ephemeral() {
        let sock = udp_socket(SocketAddressFamily::Ipv6).unwrap();
        let addr: SocketAddr = "[::1]:0".parse().unwrap();
        let result = udp_bind(&sock, addr);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_udp_bind_address_in_use() {
        use io_lifetimes::AsSocketlike as _;

        let sock1 = udp_socket(SocketAddressFamily::Ipv4).unwrap();
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        udp_bind(&sock1, addr).unwrap();

        // Read the assigned port via std
        let port = sock1
            .as_socketlike_view::<std::net::UdpSocket>()
            .local_addr()
            .unwrap()
            .port();

        // Second bind to same port should fail
        let sock2 = udp_socket(SocketAddressFamily::Ipv4).unwrap();
        let addr2: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let result = udp_bind(&sock2, addr2);
        assert!(matches!(result, Err(ErrorCode::AddressInUse)));
    }

    #[tokio::test]
    async fn test_udp_connect_ipv4() {
        let sock = udp_socket(SocketAddressFamily::Ipv4).unwrap();
        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        udp_bind(&sock, bind_addr).unwrap();

        let remote: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let result = udp_connect(&sock, remote);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_udp_disconnect_ipv4() {
        let sock = udp_socket(SocketAddressFamily::Ipv4).unwrap();
        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        udp_bind(&sock, bind_addr).unwrap();

        let remote: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        udp_connect(&sock, remote).unwrap();

        let result = udp_disconnect(&sock);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn disconnect_keeps_an_ephemeral_port() {
        for (family, local, peer) in [
            (SocketAddressFamily::Ipv4, "127.0.0.1:0", "127.0.0.1:9999"),
            (SocketAddressFamily::Ipv4, "0.0.0.0:0", "127.0.0.1:9999"),
            (SocketAddressFamily::Ipv6, "[::1]:0", "[::1]:9999"),
            (SocketAddressFamily::Ipv6, "[::]:0", "[::1]:9999"),
        ] {
            let sock = udp_socket(family).unwrap();
            udp_bind(&sock, local.parse().unwrap()).unwrap();
            let bound = sock.local_addr().unwrap();
            for _ in 0..2 {
                udp_connect(&sock, peer.parse().unwrap()).unwrap();
                udp_disconnect(&sock).unwrap();
                assert_eq!(sock.local_addr().unwrap().port(), bound.port());
                #[cfg(target_os = "linux")]
                assert_eq!(sock.local_addr().unwrap().ip(), bound.ip());
                #[cfg(target_os = "macos")]
                assert!(sock.local_addr().unwrap().ip().is_unspecified());
            }
        }
    }

    /// Connecting to loopback pins the socket's source address there, and Linux
    /// refuses the next peer with `EINVAL` when that source cannot route to it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn reconnecting_off_loopback_picks_a_new_source_address() {
        if crate::host::ports::tests::own_interface_address().is_none() {
            eprintln!("no route off loopback; nothing to check");
            return;
        }
        let sock = udp_socket(SocketAddressFamily::Ipv4).unwrap();
        udp_bind(&sock, "0.0.0.0:0".parse().unwrap()).unwrap();
        let bound = sock.local_addr().unwrap();

        udp_connect(&sock, "127.0.0.1:9".parse().unwrap()).unwrap();
        assert!(sock.local_addr().unwrap().ip().is_loopback());

        let peer: SocketAddr = "192.0.2.1:9".parse().unwrap();
        udp_connect(&sock, peer).unwrap();
        assert_eq!(sock.peer_addr().unwrap(), peer);
        assert!(!sock.local_addr().unwrap().ip().is_loopback());
        assert_eq!(sock.local_addr().unwrap().port(), bound.port());
    }

    #[tokio::test]
    async fn test_udp_disconnect_then_reconnect() {
        let sock = udp_socket(SocketAddressFamily::Ipv4).unwrap();
        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        udp_bind(&sock, bind_addr).unwrap();

        let remote1: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        udp_connect(&sock, remote1).unwrap();
        udp_disconnect(&sock).unwrap();

        let remote2: SocketAddr = "127.0.0.1:8888".parse().unwrap();
        let result = udp_connect(&sock, remote2);
        assert!(result.is_ok());
    }

    #[test]
    fn test_is_valid_remote_address_rejects_unspecified() {
        let addr: SocketAddr = "0.0.0.0:1234".parse().unwrap();
        assert!(!is_valid_remote_address(addr));
    }

    #[test]
    fn test_is_valid_remote_address_rejects_port_zero() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        assert!(!is_valid_remote_address(addr));
    }

    #[test]
    fn test_is_valid_remote_address_accepts_valid() {
        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        assert!(is_valid_remote_address(addr));
    }

    #[test]
    fn test_is_valid_address_family_ipv4() {
        let v4: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(is_valid_address_family(v4, SocketAddressFamily::Ipv4));
        assert!(!is_valid_address_family(v4, SocketAddressFamily::Ipv6));
    }

    #[test]
    fn test_is_valid_address_family_ipv6() {
        let v6: IpAddr = "::1".parse().unwrap();
        assert!(is_valid_address_family(v6, SocketAddressFamily::Ipv6));
        assert!(!is_valid_address_family(v6, SocketAddressFamily::Ipv4));

        // IPv4-mapped IPv6 addresses should be rejected for IPv6 sockets
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert!(!is_valid_address_family(mapped, SocketAddressFamily::Ipv6));
    }

    #[tokio::test]
    async fn test_tcp_bind_ipv4_ephemeral() {
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let result = tcp_bind(&sock, addr);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_tcp_bind_ipv6_ephemeral() {
        let sock = tokio::net::TcpSocket::new_v6().unwrap();
        let addr: SocketAddr = "[::1]:0".parse().unwrap();
        let result = tcp_bind(&sock, addr);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_tcp_bind_assigns_port() {
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        tcp_bind(&sock, addr).unwrap();
        let bound = sock.local_addr().unwrap();
        assert_ne!(bound.port(), 0);
        assert!(bound.ip().is_loopback());
    }
}
