//! What a node received and sent over each medium for as long as it lives
//! (+ciris, leviculum#111). `interface_stats` lists the interfaces there are, so
//! what one moved between the last look at it and its end shows nowhere.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use leviculum_core::traits::InterfaceKind;

use super::ReticulumNode;
use crate::interfaces::InterfaceCounters;
use crate::sync_ext::MutexRecover;

/// Bytes on one medium, see [`ReticulumNode::wire_totals`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct WireTotal {
    pub kind: InterfaceKind,
    /// Over a direct path to the other end of a link, not an interface that was
    /// configured or accepted.
    pub direct: bool,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

impl WireTotal {
    fn of(kind: InterfaceKind, direct: bool, counters: &InterfaceCounters) -> Self {
        Self {
            kind,
            direct,
            rx_bytes: counters.rx_bytes.load(Ordering::Relaxed),
            tx_bytes: counters.tx_bytes.load(Ordering::Relaxed),
        }
    }
}

/// Every interface the node ever had.
#[derive(Default)]
pub(crate) struct WireTotals(Mutex<Interfaces>);

#[derive(Default)]
struct Interfaces {
    held: Vec<(InterfaceKind, bool, Arc<InterfaceCounters>)>,
    /// How many were held after the last look for those that are gone.
    looked: usize,
    /// What those moved that are gone.
    gone: Vec<WireTotal>,
}

impl WireTotals {
    pub(crate) fn add(&self, kind: InterfaceKind, direct: bool, counters: &Arc<InterfaceCounters>) {
        let mut interfaces = self.0.lock_recover();
        if interfaces.held.len() >= 2 * interfaces.looked.max(32) {
            interfaces.let_go();
        }
        let counters = Arc::clone(counters);
        interfaces.held.push((kind, direct, counters));
    }

    fn read(&self) -> Vec<WireTotal> {
        let mut interfaces = self.0.lock_recover();
        interfaces.let_go();
        let mut totals = interfaces.gone.clone();
        for (kind, direct, counters) in &interfaces.held {
            add_to(&mut totals, WireTotal::of(*kind, *direct, counters));
        }
        totals
    }
}

impl Interfaces {
    /// An interface is gone when nobody else holds its counters. Until then its
    /// task may still count, even after the node has forgotten it.
    fn let_go(&mut self) {
        let gone = &mut self.gone;
        self.held.retain_mut(|(kind, direct, counters)| {
            let last = Arc::get_mut(counters);
            if let Some(counters) = &last {
                add_to(gone, WireTotal::of(*kind, *direct, counters));
            }
            last.is_none()
        });
        self.looked = self.held.len();
    }
}

fn add_to(totals: &mut Vec<WireTotal>, new: WireTotal) {
    let same = |total: &&mut WireTotal| (total.kind, total.direct) == (new.kind, new.direct);
    match totals.iter_mut().find(same) {
        Some(total) => {
            total.rx_bytes += new.rx_bytes;
            total.tx_bytes += new.tx_bytes;
        }
        None => totals.push(new),
    }
}

impl ReticulumNode {
    /// What this node received and sent since it was built, by medium: one entry
    /// for each it ever had an interface of. No number ever falls, because
    /// interfaces that are gone stay counted, those of an earlier
    /// [`start`](Self::start) too. Takes no core lock.
    pub fn wire_totals(&self) -> Vec<WireTotal> {
        self.wire_totals.read()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use InterfaceKind::{Tcp, Udp};

    fn counted(rx: u64, tx: u64) -> Arc<InterfaceCounters> {
        let counters = InterfaceCounters::new();
        counters.rx_bytes.store(rx, Ordering::Relaxed);
        counters.tx_bytes.store(tx, Ordering::Relaxed);
        Arc::new(counters)
    }

    fn total(kind: InterfaceKind, direct: bool, rx_bytes: u64, tx_bytes: u64) -> WireTotal {
        WireTotal {
            kind,
            direct,
            rx_bytes,
            tx_bytes,
        }
    }

    #[test]
    fn an_interface_counts_to_its_last_byte_and_after_it() {
        let totals = WireTotals::default();
        let (first, second) = (counted(10, 1), counted(20, 2));
        totals.add(Tcp, false, &first);
        totals.add(Tcp, false, &second);
        totals.add(Udp, true, &counted(5, 5));
        let direct = total(Udp, true, 5, 5);
        let of = |rx, tx| total(Tcp, false, rx, tx);
        let read = || {
            let mut all = totals.read();
            all.sort_by_key(|total| total.direct);
            all
        };
        assert_eq!(read(), [of(30, 3), direct]);
        // The node has let go of it, its task has not.
        let task = Arc::clone(&first);
        drop(first);
        assert_eq!(read(), [of(30, 3), direct]);
        task.rx_bytes.fetch_add(4, Ordering::Relaxed);
        drop(task);
        assert_eq!(read(), [of(34, 3), direct]);
        assert_eq!(read(), [of(34, 3), direct]);
        drop(second);
        assert_eq!(read(), [of(34, 3), direct]);
    }

    /// Whether anybody asks or not.
    #[test]
    fn interfaces_that_are_gone_are_not_kept() {
        let totals = WireTotals::default();
        let stays = counted(1, 0);
        totals.add(Tcp, false, &stays);
        for _ in 0..10_000 {
            totals.add(Tcp, false, &counted(1, 1));
            assert!(totals.0.lock_recover().held.len() <= 64);
        }
        assert_eq!(totals.read(), [total(Tcp, false, 10_001, 10_000)]);
        assert_eq!(totals.0.lock_recover().held.len(), 1);
    }
}
