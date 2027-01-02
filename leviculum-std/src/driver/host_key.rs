//! A key of the hosts' for all that goes over a link (+ciris). What the nodes do
//! with it is in [`leviculum_core::link::host_key`].

use leviculum_core::link::host_key::{HostKeyState, HOST_KEY_LEN};
use leviculum_core::LinkId;

use super::{ReticulumNode, ReticulumNodeBuilder};
use crate::error::Error;
use crate::sync_ext::MutexRecover;

/// A secret that the hosts at both ends of a link have for it, and nobody else
/// ([`ReticulumNode::set_host_key`]).
#[derive(Clone)]
pub struct HostKey(pub(crate) [u8; HOST_KEY_LEN]);

impl HostKey {
    /// Of 32 bytes that nobody can guess: what a key exchange gave, or was
    /// derived from that, and no password.
    pub const fn new(secret: [u8; 32]) -> Self {
        HostKey(secret)
    }
}

impl std::fmt::Debug for HostKey {
    /// Names the type and nothing of the key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostKey")
    }
}

impl ReticulumNode {
    /// Seal all that goes over a link under `key` too, for a host that has agreed
    /// on it with the one at the other end in a way that it trusts more than the
    /// link's own key exchange (X25519), such as one that a quantum computer does
    /// not break. That is how a link becomes safe from somebody who records it
    /// today and undoes that exchange one day.
    ///
    /// Both hosts give their nodes the same key for the link, each when it has
    /// it: a handshake of their own over the link gives it to one of them half a
    /// round trip before the other. Nothing stops for that and nothing is lost,
    /// unless a node is built to do without the link's own key
    /// ([`links_need_host_key`]). The nodes tell each other that they have the
    /// key, and each goes over to it once the other has said so;
    /// [`NodeEvent::LinkKeyed`] tells the host, and [`Self::host_key_state`].
    ///
    /// This waits for nothing, so a host can call it in the very step of its
    /// handshake that makes the key. The node's word to the other goes out ahead of
    /// what the host sends after the call, but for streams, which have a way of their
    /// own. If that is what gives the other host the key, the link is under it there
    /// as soon as that host gives it to its node.
    ///
    /// A host can give another later in the same way. `number` says which is the
    /// newer one: both hosts give a key the same number, and a later key a higher
    /// one, from wherever they like. The link goes to the highest that both have,
    /// in whatever order each got them, and never back.
    ///
    /// The seal stays Reticulum's (AES-256 and HMAC-SHA256), under a key made of
    /// the link's and this one. Who knows only one of them opens nothing that goes
    /// out from [`HostKeyState::seals`] on, and forges nothing once the link
    /// [`holds`](HostKeyState::holds) and what was on its way is in. It covers
    /// Channel messages, datagrams, plain packets, requests, resources and streams
    /// with all their numbers and lengths, the proofs that a packet came in, who
    /// identifies itself, the end of the link, and what the nodes say to each other
    /// for a direct path, addresses and all. Not covered is what happens before
    /// there is a key, which is the link's own handshake and the hosts', and what
    /// every relay sees: a packet's header and its length. [The book] has the whole
    /// list, and what a host cannot tell by when it gets a message.
    ///
    /// A peer whose host gives it no such key, or whose version knows of none,
    /// notices nothing. The link goes on as before, and this host hears
    /// [`HostKeyState::Unanswered`] after some seconds. So it does if somebody on
    /// the way holds back what the nodes tell each other about the key. If the link
    /// is under an older one by then ([`Self::host_key_state`]), that goes on. If it
    /// is under none, a host that would rather have no link closes it. This node
    /// goes on asking, ever less often; given again, the key is asked for at once.
    ///
    /// Fails with [`Error::Link`] if the link is not up, has another key of that
    /// number ([`HostKeyNumberTaken`]: a handshake that is run again needs a new
    /// one), or has no room ([`TooManyHostKeys`]). There is room for three. An old
    /// one goes a second after the peer has gone past it, or up to ten on a slow
    /// link; one that the peer never shows keeps its place. A key older than the one
    /// that the link is under has no effect. Takes the core lock: never from a
    /// [`CoreProcessor`] hook.
    ///
    /// [`links_need_host_key`]: ReticulumNodeBuilder::links_need_host_key
    /// [`NodeEvent::LinkKeyed`]: crate::NodeEvent::LinkKeyed
    /// [`HostKeyNumberTaken`]: leviculum_core::link::LinkError::HostKeyNumberTaken
    /// [`TooManyHostKeys`]: leviculum_core::link::LinkError::TooManyHostKeys
    /// [`CoreProcessor`]: crate::driver::CoreProcessor
    /// [The book]: https://github.com/CIRISAI/leviculum/blob/main/docs/src/concepts/quantum-safe-links.md
    pub fn set_host_key(&self, link_id: &LinkId, number: u32, key: &HostKey) -> Result<(), Error> {
        let now_ms = {
            let mut core = self.inner.lock_recover();
            let given = core.give_host_key(link_id, number, &key.0);
            if given.map_err(Error::Link)? {
                // The streams have a cipher of their own. It finds the link there.
                let _ = self.bulk.renew(&core, link_id, key, Some(number));
            }
            core.now_ms()
        };
        // What the core has to say of it lies there until the loop asks.
        self.action_dispatch_tx().wake(Some(now_ms));
        Ok(())
    }

    /// Which key of its hosts' a link is under, by its number, and how far it has
    /// got with that. If it is under none yet, the newest that its host gave it.
    /// `None`: it gave none, or there is no such link. Takes the core lock.
    pub fn host_key_state(&self, link_id: &LinkId) -> Option<(u32, HostKeyState)> {
        self.inner.lock_recover().host_key_state(link_id)
    }
}

impl ReticulumNodeBuilder {
    /// What this node says over a link by itself waits until the hosts have given
    /// it a key ([`ReticulumNode::set_host_key`]): streams, as with
    /// [`bulk_needs_key`](Self::bulk_needs_key), and the addresses for a direct
    /// path. Asking for one fails with [`DirectLinkError::NoHostKey`] until then,
    /// and a peer that asks hears "not yet".
    ///
    /// And the link's own key is out of use as soon as the peer seals under the
    /// hosts'. Without this it is taken for a second more, because packets
    /// overtake each other. Here a datagram that does so just then is lost, and a
    /// file that was on its way cannot be put together: its sender hears that, and
    /// has to send it again. A Channel message that waits for one that is missing is
    /// dropped, for whoever has the link's own key can have made it, and the peer
    /// says it again. Those that nothing is missing for go to the host as ever, even
    /// if it reads them only after [`HostKeyState::Holds`].
    ///
    /// What the host itself sends before that is its own business, for its
    /// handshake has to go somewhere. It should wait with all else until
    /// [`HostKeyState::seals`].
    ///
    /// [`DirectLinkError::NoHostKey`]: leviculum_core::node::DirectLinkError::NoHostKey
    pub fn links_need_host_key(mut self) -> Self {
        self.core_builder = self.core_builder.links_need_host_key(true);
        self.bulk_needs_key()
    }
}
