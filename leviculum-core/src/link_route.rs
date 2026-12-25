//! The way a host chose for a link (+ciris, leviculum#91, #72).
//!
//! `NodeCore::connect` leaves the way to the path table, and sends the request
//! on every interface when the table has none. A host that knows better says so
//! when it dials. The link keeps what it was told: each of its requests, the
//! first and every repeat, goes by this and by nothing that has changed in the
//! meantime.

use core::num::NonZeroU32;

use crate::constants::TRUNCATED_HASHBYTES;
use crate::relay_routes::LinkVia;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkRoute {
    /// To a relay, which passes it on (`NodeCore::connect_via`).
    Relay(LinkVia),
    /// To a neighbour, and to nobody beside or behind it
    /// (`NodeCore::connect_toward`).
    Toward(Toward),
}

/// The one place a confined link request may go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Toward {
    pub interface_index: usize,
    /// The peer behind the interface, if it has several and the way to the
    /// neighbour says which.
    pub peer: Option<[u8; TRUNCATED_HASHBYTES]>,
    /// The host's establishment budget: one attempt, this long, no retry.
    pub establish_timeout_ms: Option<NonZeroU32>,
}

impl LinkRoute {
    /// The interface every request for the link goes out on.
    pub(crate) fn interface_index(&self) -> usize {
        match self {
            LinkRoute::Relay(via) => via.interface_index,
            LinkRoute::Toward(toward) => toward.interface_index,
        }
    }

    pub(crate) fn relay(&self) -> Option<&LinkVia> {
        match self {
            LinkRoute::Relay(via) => Some(via),
            LinkRoute::Toward(_) => None,
        }
    }

    pub(crate) fn toward(&self) -> Option<&Toward> {
        match self {
            LinkRoute::Relay(_) => None,
            LinkRoute::Toward(toward) => Some(toward),
        }
    }

    pub(crate) fn establish_timeout_ms(&self) -> Option<NonZeroU32> {
        match self {
            LinkRoute::Relay(via) => via.establish_timeout_ms,
            LinkRoute::Toward(toward) => toward.establish_timeout_ms,
        }
    }
}
