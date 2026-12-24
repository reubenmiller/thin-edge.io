//! The address of a network interface, for `mqtt.external.bind.interface`
//!
//! As mosquitto's `bind_interface`, the listener is bound to an address the interface
//! has when the broker starts, or later if it has none then: it serves only clients that reach the device on that
//! interface, and is not moved if the address changes later.

use std::net::IpAddr;
use std::net::SocketAddr;
use std::net::SocketAddrV6;

/// An address of a network interface, with the scope of an IPv6 link-local address
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InterfaceAddress {
    pub ip: IpAddr,
    pub scope_id: u32,
}

/// Why a listener cannot be bound to an interface
#[derive(Debug)]
pub(crate) enum InterfaceError {
    NoAddress,
    /// The listener's address is not one of the interface's, which mosquitto refuses too
    AddressMismatch(IpAddr),
    Io(std::io::Error),
}

impl std::fmt::Display for InterfaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InterfaceError::NoAddress => {
                write!(f, "the interface does not exist or has no address")
            }
            InterfaceError::AddressMismatch(ip) => {
                write!(
                    f,
                    "the listener address {ip} is not an address of the interface"
                )
            }
            InterfaceError::Io(err) => write!(f, "failed to get the interface addresses: {err}"),
        }
    }
}

/// The socket address to listen on `port` on the interface `name`.
///
/// As mosquitto's `bind_interface`: with a listener address, that address has to be one
/// of the interface's; without, an IPv4 address of the interface is preferred,
/// then a global IPv6 address, then a link-local one.
pub(crate) fn listen_address(
    name: &str,
    address: Option<IpAddr>,
    port: u16,
) -> Result<SocketAddr, InterfaceError> {
    let addresses = interface_addresses(name).map_err(InterfaceError::Io)?;
    let address = choose(&addresses, address)?;
    Ok(match address.ip {
        IpAddr::V4(ip) => SocketAddr::new(ip.into(), port),
        IpAddr::V6(ip) => SocketAddr::V6(SocketAddrV6::new(ip, port, 0, address.scope_id)),
    })
}

fn choose(
    addresses: &[InterfaceAddress],
    wanted: Option<IpAddr>,
) -> Result<InterfaceAddress, InterfaceError> {
    if addresses.is_empty() {
        return Err(InterfaceError::NoAddress);
    }
    if let Some(wanted) = wanted {
        return addresses
            .iter()
            .copied()
            .find(|address| address.ip == wanted)
            .ok_or(InterfaceError::AddressMismatch(wanted));
    }
    let rank = |address: &InterfaceAddress| match address.ip {
        IpAddr::V4(_) => 0,
        IpAddr::V6(ip) if !ip.is_unicast_link_local() => 1,
        IpAddr::V6(_) => 2,
    };
    addresses
        .iter()
        .copied()
        .min_by_key(rank)
        .ok_or(InterfaceError::NoAddress)
}

#[cfg(unix)]
fn interface_addresses(name: &str) -> std::io::Result<Vec<InterfaceAddress>> {
    let mut addresses = Vec::new();
    for interface in nix::ifaddrs::getifaddrs()? {
        if interface.interface_name != name {
            continue;
        }
        let Some(address) = interface.address else {
            continue;
        };
        if let Some(v4) = address.as_sockaddr_in() {
            addresses.push(InterfaceAddress {
                ip: v4.ip().into(),
                scope_id: 0,
            });
        } else if let Some(v6) = address.as_sockaddr_in6() {
            addresses.push(InterfaceAddress {
                ip: v6.ip().into(),
                scope_id: v6.scope_id(),
            });
        }
    }
    Ok(addresses)
}

#[cfg(not(unix))]
fn interface_addresses(_name: &str) -> std::io::Result<Vec<InterfaceAddress>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "network interfaces can only be looked up on Unix",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(ip: &str, scope_id: u32) -> InterfaceAddress {
        InterfaceAddress {
            ip: ip.parse().unwrap(),
            scope_id,
        }
    }

    #[test]
    fn ipv4_is_preferred_then_global_ipv6() {
        let link_local = address("fe80::1", 2);
        let global = address("2001:db8::1", 0);
        let v4 = address("192.168.1.2", 0);

        assert_eq!(choose(&[link_local, global, v4], None).unwrap(), v4);
        assert_eq!(choose(&[link_local, global], None).unwrap(), global);
        assert_eq!(choose(&[link_local], None).unwrap(), link_local);
        assert!(matches!(choose(&[], None), Err(InterfaceError::NoAddress)));
    }

    #[test]
    fn a_listener_address_has_to_be_one_of_the_interface() {
        let link_local = address("fe80::1", 2);
        let v4 = address("192.168.1.2", 0);

        assert_eq!(
            choose(&[v4, link_local], Some("fe80::1".parse().unwrap())).unwrap(),
            link_local
        );
        assert!(matches!(
            choose(&[v4, link_local], Some("0.0.0.0".parse().unwrap())),
            Err(InterfaceError::AddressMismatch(_))
        ));
        assert!(matches!(
            choose(&[], Some("192.168.1.2".parse().unwrap())),
            Err(InterfaceError::NoAddress)
        ));
    }

    fn loopback() -> String {
        nix::ifaddrs::getifaddrs()
            .unwrap()
            .find(|i| {
                i.address
                    .and_then(|a| a.as_sockaddr_in().map(|v4| v4.ip().is_loopback()))
                    .unwrap_or(false)
            })
            .expect("a loopback interface")
            .interface_name
    }

    #[test]
    fn the_loopback_interface_has_the_loopback_address() {
        let listen = listen_address(&loopback(), None, 8883).unwrap();
        assert!(listen.ip().is_loopback(), "{listen}");
        assert_eq!(listen.port(), 8883);

        let listen = listen_address(&loopback(), Some("127.0.0.1".parse().unwrap()), 8883);
        assert_eq!(listen.unwrap(), "127.0.0.1:8883".parse().unwrap());
    }

    #[test]
    fn an_unknown_interface_has_no_address() {
        assert!(matches!(
            listen_address("no-such-interface0", None, 8883),
            Err(InterfaceError::NoAddress)
        ));
    }
}
