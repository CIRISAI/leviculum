//! A key of the hosts' for all that goes over a link (+ciris). What the nodes do
//! with it is in [`leviculum_core::link::host_key`].

use leviculum_core::link::host_key::{HostKeyState, HOST_KEY_LEN};
use leviculum_core::LinkId;

use super::{dispatch_committed, ReticulumNode, ReticulumNodeBuilder};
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

/// What does without a key of the hosts' not go over a link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Needed {
    #[default]
    ForNothing,
    ForStreams,
    /// Nor the addresses for a direct path.
    ForLinks,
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
    /// round trip before the other. Nothing stops for that and nothing is lost.
    /// The nodes tell each other that they have the key, and each goes over to it
    /// once the other has said so; [`NodeEvent::LinkKeyed`] tells the host, and
    /// [`Self::host_key_state`]. A host can give another later in the same way.
    ///
    /// The seal stays Reticulum's (AES-256 and HMAC-SHA256), under a key made of
    /// the link's and this one: who knows only one of them opens nothing and
    /// forges nothing. It covers Channel messages, datagrams, plain packets,
    /// requests, resources and streams with all their numbers and lengths, the
    /// proofs that a packet came in, who identifies itself, the end of the link,
    /// and what the nodes say to each other for a direct path, addresses and all.
    /// Not covered is what happens before there is a key, which is the link's own
    /// handshake and the hosts', and what every relay sees: a packet's header
    /// and its length. [The book] has the whole list.
    ///
    /// A peer whose host gives it no such key, or whose version knows of none,
    /// notices nothing. The link goes on as before, and this host hears
    /// [`HostKeyState::Unanswered`] after some seconds. One that would rather have
    /// no link then closes it.
    ///
    /// Returns the key's number, by which the events name it: 1 for the first that
    /// this host gives the link. Fails with [`Error::Link`] if the link is not up.
    /// Takes the core lock: never from a [`CoreProcessor`] hook.
    ///
    /// [`NodeEvent::LinkKeyed`]: crate::NodeEvent::LinkKeyed
    /// [`CoreProcessor`]: crate::driver::CoreProcessor
    /// [The book]: https://github.com/CIRISAI/leviculum/blob/main/docs/src/concepts/quantum-safe-links.md
    pub async fn set_host_key(&self, link_id: &LinkId, key: &HostKey) -> Result<u32, Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut core = self.inner.lock_recover();
            let (number, output) = core.set_host_key(link_id, &key.0).map_err(Error::Link)?;
            // The streams have a cipher of their own. It finds the link there.
            let _ = self.bulk.renew(&core, link_id, key, Some(number));
            Ok((number, output))
        })
        .await
    }

    /// How far a link has got with the newest key that its host gave it. `None`:
    /// there is no such link. Takes the core lock.
    pub fn host_key_state(&self, link_id: &LinkId) -> Option<HostKeyState> {
        self.inner.lock_recover().host_key_state(link_id)
    }

    /// For the builder.
    pub(super) fn need_host_key(&self, needed: Needed) {
        if needed >= Needed::ForStreams {
            self.bulk.needs_keys();
        }
        let for_links = needed >= Needed::ForLinks;
        self.inner.lock_recover().set_links_need_host_key(for_links);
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
    /// overtake each other; a datagram that does so just then is lost here.
    ///
    /// What the host itself sends before that is its own business, for its
    /// handshake has to go somewhere. It should wait with all else until
    /// [`HostKeyState::seals`].
    ///
    /// [`DirectLinkError::NoHostKey`]: leviculum_core::node::DirectLinkError::NoHostKey
    pub fn links_need_host_key(mut self) -> Self {
        self.needs_host_key = Needed::ForLinks;
        self
    }
}
