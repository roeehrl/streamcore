//! Socket options that Rust's standard library and socket2 do not set on Apple
//! platforms, and interface names in scoped addresses. This is the one place in the
//! crate that may use `unsafe`: it calls `setsockopt` and `if_nametoindex`.
//!
//! - `TCP_NOTSENT_LOWAT` on TLS/TCP sockets (docs/STREAMCORE-VIDEO.md 6.2).
//!   Windows has no such option. Its equivalent (6.2) is a Rust-tracked unsent
//!   queue with `SIO_TCP_INFO` and a small `SO_SNDBUF`; until that lands (P5) the
//!   option is ignored there. TODO(P5): Windows unsent-byte bound.
//! - `SO_RECV_ANYIF` on Apple platforms, for peer-to-peer Wi-Fi
//!   ([`crate::tuning::TransportTuning::peer_to_peer`]).
use std::net::SocketAddr;
use tokio::net::{TcpSocket, TcpStream};

#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
pub(crate) fn set_notsent_lowat(stream: &TcpStream, bytes: u32) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // <netinet/tcp.h>: 0x201 on Apple platforms; libc exports the Linux value.
    #[cfg(target_vendor = "apple")]
    const TCP_NOTSENT_LOWAT: libc::c_int = 0x201;
    #[cfg(not(target_vendor = "apple"))]
    const TCP_NOTSENT_LOWAT: libc::c_int = libc::TCP_NOTSENT_LOWAT;
    let value = libc::c_int::try_from(bytes)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    #[allow(unsafe_code)]
    // SAFETY: the descriptor belongs to `stream`, which is borrowed for the call
    // and so stays open; the option value is a live `c_int` whose exact size is
    // passed as its length, and the kernel only reads it.
    let result = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            TCP_NOTSENT_LOWAT,
            (&raw const value).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
pub(crate) fn set_notsent_lowat(_stream: &TcpStream, _bytes: u32) -> std::io::Result<()> {
    Ok(())
}

/// `SO_RECV_ANYIF` in Apple's `<sys/socket.h>` (not exported by libc): inbound
/// packets are accepted from every interface, including those the system keeps
/// for peer-to-peer Wi-Fi (AWDL), which a socket otherwise does not receive from.
/// It is what Network.framework sets for `includePeerToPeer`.
#[cfg(target_vendor = "apple")]
const SO_RECV_ANYIF: libc::c_int = 0x1104;

/// Lets `socket` receive from peer-to-peer interfaces (Apple platforms). Set it
/// before a dialing socket connects, so the peer's first reply is not dropped.
#[cfg(target_vendor = "apple")]
pub(crate) fn set_receive_any_interface<S: std::os::fd::AsRawFd>(
    socket: &S,
) -> std::io::Result<()> {
    let on: libc::c_int = 1;
    #[allow(unsafe_code)]
    // SAFETY: the descriptor belongs to `socket`, which is borrowed for the call
    // and so stays open; the option value is a live `c_int` whose exact size is
    // passed as its length, and the kernel only reads it.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_RECV_ANYIF,
            (&raw const on).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Other platforms have no restricted peer-to-peer interfaces: nothing to set.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn set_receive_any_interface<S>(_socket: &S) -> std::io::Result<()> {
    Ok(())
}

/// A UDP socket bound to `address` for a QUIC endpoint, receiving from
/// peer-to-peer interfaces when `peer_to_peer` is set.
pub(crate) fn bind_udp(
    address: SocketAddr,
    peer_to_peer: bool,
) -> std::io::Result<std::net::UdpSocket> {
    let socket = std::net::UdpSocket::bind(address)?;
    if peer_to_peer {
        set_receive_any_interface(&socket)?;
    }
    Ok(socket)
}

/// A TCP connection to `address`. With `peer_to_peer` on Apple platforms the
/// option is set before the SYN goes out, on a socket of `address`'s family.
pub(crate) async fn connect_tcp(
    address: SocketAddr,
    peer_to_peer: bool,
) -> std::io::Result<TcpStream> {
    if !peer_to_peer || !cfg!(target_vendor = "apple") {
        return TcpStream::connect(address).await;
    }
    let socket = if address.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    set_receive_any_interface(&socket)?;
    socket.connect(address).await
}

/// A socket address, also with an IPv6 zone given as an interface name
/// (`[fe80::1%en0]:7000`, as a resolver or `ifconfig` prints it) rather than
/// its index (`[fe80::1%4]:7000`, which `SocketAddr` parses itself).
pub(crate) fn parse_socket_addr(text: &str) -> Option<SocketAddr> {
    if let Ok(address) = text.parse() {
        return Some(address);
    }
    let (ip, rest) = text.strip_prefix('[')?.split_once('%')?;
    let (zone, port) = rest.split_once("]:")?;
    let mut address: std::net::SocketAddrV6 = format!("[{ip}]:{port}").parse().ok()?;
    if zone.is_empty()
        || zone
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || b == b'_'))
    {
        return None;
    }
    address.set_scope_id(interface_index(zone)?);
    Some(SocketAddr::V6(address))
}

#[cfg(unix)]
fn interface_index(name: &str) -> Option<u32> {
    let name = std::ffi::CString::new(name).ok()?;
    #[allow(unsafe_code)]
    // SAFETY: `name` is a live NUL-terminated string for the call, which only
    // reads it.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    (index != 0).then_some(index)
}

#[cfg(not(unix))]
fn interface_index(_name: &str) -> Option<u32> {
    None
}

#[cfg(all(
    test,
    any(target_vendor = "apple", target_os = "linux", target_os = "android")
))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_low_water_mark_is_accepted_by_the_kernel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        set_notsent_lowat(&stream, 64 * 1024).unwrap();
        assert!(set_notsent_lowat(&stream, u32::MAX).is_err());
    }
}

#[cfg(test)]
mod interface_tests {
    use super::*;

    #[test]
    fn scoped_addresses_parse_with_an_index_or_an_interface_name() {
        let numeric = parse_socket_addr("[fe80::1%4]:7000").unwrap();
        let SocketAddr::V6(numeric) = numeric else {
            panic!("not IPv6")
        };
        assert_eq!(numeric.scope_id(), 4);
        assert_eq!(
            parse_socket_addr("192.0.2.1:7000"),
            Some("192.0.2.1:7000".parse().unwrap())
        );
        assert_eq!(parse_socket_addr("[fe80::1%]:7000"), None);
        assert_eq!(parse_socket_addr("[fe80::1%no such if]:7000"), None);
        assert_eq!(parse_socket_addr("[fe80::1%nosuchif0]:7000"), None);
        #[cfg(unix)]
        {
            let loopback = if cfg!(target_vendor = "apple") {
                "lo0"
            } else {
                "lo"
            };
            let named = parse_socket_addr(&format!("[fe80::1%{loopback}]:7000")).unwrap();
            let SocketAddr::V6(named) = named else {
                panic!("not IPv6")
            };
            assert_eq!(Some(named.scope_id()), interface_index(loopback));
            assert_ne!(named.scope_id(), 0);
            assert_eq!(named.port(), 7000);
        }
    }
}

#[cfg(all(test, target_vendor = "apple"))]
mod peer_to_peer_tests {
    use super::*;
    use std::os::fd::AsRawFd;

    fn receives_any_interface<S: AsRawFd>(socket: &S) -> bool {
        let mut value: libc::c_int = 0;
        let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        #[allow(unsafe_code)]
        // SAFETY: the descriptor belongs to `socket`, borrowed for the call; the
        // kernel writes at most `length` bytes into the live `c_int` and updates
        // the live `length`.
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                SO_RECV_ANYIF,
                (&raw mut value).cast(),
                &raw mut length,
            )
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        value != 0
    }

    #[test]
    fn udp_sockets_receive_from_any_interface_only_when_asked() {
        assert!(!receives_any_interface(
            &bind_udp("127.0.0.1:0".parse().unwrap(), false).unwrap()
        ));
        assert!(receives_any_interface(
            &bind_udp("[::1]:0".parse().unwrap(), true).unwrap()
        ));
    }

    #[tokio::test]
    async fn tcp_sockets_receive_from_any_interface_only_when_asked() {
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        assert!(!receives_any_interface(&listener));
        set_receive_any_interface(&listener).unwrap();
        assert!(receives_any_interface(&listener));
        let address = listener.local_addr().unwrap();
        let dialed = connect_tcp(address, true).await.unwrap();
        assert!(receives_any_interface(&dialed));
        let plain = connect_tcp(address, false).await.unwrap();
        assert!(!receives_any_interface(&plain));
    }
}
