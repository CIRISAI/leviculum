//! The address at the other end of an interface that is a connection to a
//! single one (+ciris, leviculum#79): what a host can tell a peer by before the
//! peer has said who it is.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use crate::sync_ext::MutexRecover;

/// Said by whoever has the socket, before the first frame is read from it. An
/// interface without such an address says nothing, and neither does one that
/// only knows somebody else's, the one of a SOCKS proxy.
#[derive(Default)]
pub(crate) struct RemoteAddr {
    addr: Mutex<Option<SocketAddr>>,
    /// Whether it is in the network this node is in, so that what goes there
    /// does not go through its uplink.
    near: AtomicBool,
    /// Whether this node opens the connection, wherever it leads.
    dialled: AtomicBool,
}

/// Nobody whose answer takes this long is near, whatever the address, and who
/// answers sooner than that is.
const NEAR: Duration = Duration::from_millis(1);
const FAR: Duration = Duration::from_millis(5);

/// Whether nobody but this network knows the address.
fn is_local(addr: SocketAddr) -> bool {
    match addr.ip() {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unicast_link_local() || ip.is_unique_local(),
    }
}

impl RemoteAddr {
    /// A dual-stack socket has an IPv4 peer under an IPv6 name. It is kept under
    /// the IPv4 one: a host that counts by address sees one peer, not two.
    pub(crate) fn set(&self, addr: SocketAddr) {
        let addr = crate::direct_link::canonical(addr);
        *self.addr.lock_recover() = Some(addr);
        self.near.store(is_local(addr), Ordering::Relaxed);
    }

    pub(crate) fn get(&self) -> Option<SocketAddr> {
        *self.addr.lock_recover()
    }

    /// This node opens the connection, now and whenever it is cut.
    pub(crate) fn set_dialled(&self) {
        self.dialled.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_dialled(&self) -> bool {
        self.dialled.load(Ordering::Relaxed)
    }

    pub(crate) fn is_near(&self) -> bool {
        self.near.load(Ordering::Relaxed)
    }

    /// A packet there and its answer took `trip`, and none less.
    pub(crate) fn answers_in(&self, trip: Duration) {
        let near = trip < NEAR || trip < FAR && self.get().is_some_and(is_local);
        if near != self.is_near() {
            self.near.store(near, Ordering::Relaxed);
        }
    }

    /// Whose way there it is, as a number: the same for all who are behind one
    /// address, or in one IPv6 network.
    pub(crate) fn way(&self) -> Option<u64> {
        Some(match self.get()?.ip() {
            IpAddr::V4(ip) => u64::from(ip.to_bits()),
            IpAddr::V6(ip) => (ip.to_bits() >> 64) as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::RemoteAddr;
    use std::time::Duration;

    #[test]
    fn an_ipv4_peer_has_one_name() {
        let remote = RemoteAddr::default();
        assert_eq!(remote.get(), None);
        remote.set("[::ffff:192.0.2.7]:4242".parse().unwrap());
        assert_eq!(remote.get(), Some("192.0.2.7:4242".parse().unwrap()));
        let v6 = "[2001:db8::7]:4242".parse().unwrap();
        remote.set(v6);
        assert_eq!(remote.get(), Some(v6));
    }

    /// Who has an address of this network is near until answers take longer than
    /// they do there, as over a tunnel, and who has another one is not, but for
    /// one that answers at once.
    #[test]
    fn who_is_near_shows_in_the_address_and_in_the_answers() {
        let us = Duration::from_micros;
        for (addr, near) in [
            ("192.168.7.3:1", true),
            ("[fe80::1]:1", true),
            ("[fd00::1]:1", true),
            ("127.0.0.1:1", true),
            ("[::ffff:10.0.0.1]:1", true),
            ("198.51.100.1:1", false),
            ("[2001:db8::7]:1", false),
        ] {
            let remote = RemoteAddr::default();
            assert!(!remote.is_near());
            remote.set(addr.parse().unwrap());
            assert_eq!(remote.is_near(), near, "{addr}");
            remote.answers_in(us(2_000));
            assert_eq!(remote.is_near(), near, "{addr}");
            remote.answers_in(us(8_000));
            assert!(!remote.is_near(), "{addr}");
            remote.answers_in(us(300));
            assert!(remote.is_near(), "{addr}");
        }
    }

    /// Two at one address, or in one IPv6 network, are behind the same line.
    #[test]
    fn a_way_is_an_address_or_a_network() {
        let way = |addr: &str| {
            let remote = RemoteAddr::default();
            remote.set(addr.parse().unwrap());
            remote.way().unwrap()
        };
        assert_eq!(RemoteAddr::default().way(), None);
        assert_eq!(way("198.51.100.1:1"), way("[::ffff:198.51.100.1]:2"));
        assert_ne!(way("198.51.100.1:1"), way("198.51.100.2:1"));
        assert_eq!(way("[2001:db8:0:1::7]:1"), way("[2001:db8:0:1:9::8]:2"));
        assert_ne!(way("[2001:db8:0:1::7]:1"), way("[2001:db8:0:2::7]:1"));
    }
}
