//! The address at the other end of an interface that is a connection to a
//! single one (+ciris, leviculum#79): what a host can tell a peer by before the
//! peer has said who it is.

use std::net::SocketAddr;
use std::sync::Mutex;

use crate::sync_ext::MutexRecover;

/// Said by whoever has the socket, before the first frame is read from it. An
/// interface without such an address says nothing, and neither does one that
/// only knows somebody else's, the one of a SOCKS proxy.
#[derive(Default)]
pub(crate) struct RemoteAddr(Mutex<Option<SocketAddr>>);

impl RemoteAddr {
    /// A dual-stack socket has an IPv4 peer under an IPv6 name. It is kept under
    /// the IPv4 one: a host that counts by address sees one peer, not two.
    pub(crate) fn set(&self, addr: SocketAddr) {
        *self.0.lock_recover() = Some(crate::direct_link::canonical(addr));
    }

    pub(crate) fn get(&self) -> Option<SocketAddr> {
        *self.0.lock_recover()
    }
}

#[cfg(test)]
mod tests {
    use super::RemoteAddr;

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
}
