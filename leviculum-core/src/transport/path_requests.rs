//! Who gets an answer to a path request, and for whom this node asks (+ciris,
//! leviculum#48).
//!
//! An answer goes out some 400 ms after the question, so that a node nearer to
//! the destination can be first. Until then it is an entry in the announce table,
//! which holds one for a destination and one more behind it
//! ([`Transport::hold_displaced_announce`]). When five asked within that time, as
//! the viewers of a call do when it begins, three of them got nothing, and
//! whoever asked again and again kept the answer from all of them. Here those who
//! ask while an answer is under way get in line, and each has it at its own time.
//!
//! The other way round a relay asks its neighbours: when a packet names it as the
//! next hop to a destination that it does not know, as after a restart, when
//! nobody answers a link request that it passed on, and when a neighbour asks for
//! what only a peer behind another line can know. Each time that is a question on
//! every interface for one packet of a stranger, so there are only so many of
//! them.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::{Transport, TRUNCATED_HASHBYTES};
use crate::constants::PATHFINDER_RETRIES;
use crate::heap_census::{btree_map_bytes, vec_bytes};
use crate::traits::{Clock, Storage};

type Hash = [u8; TRUNCATED_HASHBYTES];

/// How often a relay asks for strangers in [`STRANGERS_WINDOW_MS`]. Packets that
/// come on one interface have half of them at the most.
const ASKS_FOR_STRANGERS: usize = 16;
const STRANGERS_WINDOW_MS: u64 = 16_000;

#[derive(Default)]
pub(super) struct PathRequests {
    /// When the answer about a destination to who asked on an interface is due.
    line: BTreeMap<(Hash, usize), u64>,
    /// Before that none of them is.
    line_due_ms: u64,
    /// When this node asked because of a stranger's packet, and on which
    /// interface that came.
    asked: Vec<(u64, usize)>,
}

impl PathRequests {
    fn wait(&mut self, destination: &Hash, asker: usize, due_ms: u64) {
        if self.line.is_empty() || due_ms < self.line_due_ms {
            self.line_due_ms = due_ms;
        }
        self.line.insert((*destination, asker), due_ms);
    }

    /// When the next in line is due.
    pub(super) fn next_due(&self) -> Option<u64> {
        (!self.line.is_empty()).then_some(self.line_due_ms)
    }

    /// Nobody gets an answer about this destination any more.
    pub(super) fn forget_destination(&mut self, destination: &Hash) {
        self.line.retain(|(about, _), _| about != destination);
    }

    /// The interface is gone, or whoever asked on it.
    pub(super) fn forget_asker(&mut self, asker: usize) {
        self.line.retain(|(_, waits), _| *waits != asker);
    }

    #[cfg(test)]
    pub(super) fn somebody_waits_for(&self, destination: &Hash) -> bool {
        self.line.keys().any(|(about, _)| about == destination)
    }

    pub(super) fn heap_bytes(&self) -> usize {
        btree_map_bytes(&self.line) + vec_bytes(&self.asked)
    }
}

/// An answer that is due.
pub(super) struct Answer {
    pub(super) destination: Hash,
    pub(super) asker: usize,
    pub(super) announce: Vec<u8>,
    pub(super) hops: u8,
}

impl<C: Clock, S: Storage> Transport<C, S> {
    /// Whether an answer about `destination` is under way that the asker, an
    /// interface, can wait for too. It is due at `due_ms` for this one. Who waits
    /// already is answered once and no later.
    pub(crate) fn joins_answer(&mut self, destination: &Hash, asker: usize, due_ms: u64) -> bool {
        let waits_until = self.path_requests.line.get(&(*destination, asker));
        if waits_until.is_some_and(|at_ms| *at_ms <= due_ms) {
            return true;
        }
        let Some(entry) = self.storage.get_announce(destination) else {
            return false;
        };
        let (Some(first), Some(at_ms)) = (entry.target_interface, entry.retransmit_at_ms) else {
            return false;
        };
        if entry.retries > PATHFINDER_RETRIES {
            // It has gone, and only the entry is still there.
            return false;
        }
        if at_ms <= due_ms {
            if first != asker {
                self.path_requests.wait(destination, asker, due_ms);
            }
            return true;
        }
        // This one is due before it: they change places.
        if first != asker {
            self.path_requests.wait(destination, first, at_ms);
            self.storage.remove_announce(destination);
        }
        false
    }

    /// The answers whose time has come: what this node would say now, and
    /// nothing if it has lost the path meanwhile.
    pub(super) fn answers_due(&mut self, now: u64) -> Vec<Answer> {
        let mut answers = Vec::new();
        if self.path_requests.next_due().is_none_or(|due| due > now) {
            return answers;
        }
        let mut line = core::mem::take(&mut self.path_requests.line);
        let mut next_ms = u64::MAX;
        line.retain(|(destination, asker), due_ms| {
            // An interface that can't send yet, as in the announce table.
            *due_ms = (*due_ms).max(self.next_slot_ms_for_interface(*asker, *due_ms));
            if *due_ms > now {
                next_ms = next_ms.min(*due_ms);
                return true;
            }
            answers.extend(self.answer(*destination, *asker));
            false
        });
        self.path_requests.line = line;
        self.path_requests.line_due_ms = next_ms;
        answers
    }

    fn answer(&self, destination: Hash, asker: usize) -> Option<Answer> {
        let hops = if self.local_destinations.contains(&destination) {
            0
        } else {
            self.storage.get_path(&destination)?.hops
        };
        Some(Answer {
            destination,
            asker,
            announce: self.storage.get_announce_cache(&destination)?.clone(),
            hops,
        })
    }

    /// Whether to ask the neighbours for a path because of what came on
    /// `interface`. Counts it as asked, or as withheld.
    pub(super) fn may_ask_for_strangers(&mut self, interface: usize) -> bool {
        let now = self.clock.now_ms();
        let asked = &mut self.path_requests.asked;
        asked.retain(|(at_ms, _)| now.saturating_sub(*at_ms) < STRANGERS_WINDOW_MS);
        let for_it = asked.iter().filter(|(_, by)| *by == interface).count();
        let may = asked.len() < ASKS_FOR_STRANGERS && for_it < ASKS_FOR_STRANGERS / 2;
        if may {
            asked.push((now, interface));
        } else {
            let withheld = &mut self.stats.path_request_stranger_withheld;
            *withheld = withheld.saturating_add(1);
        }
        may
    }
}
