//! Exit walk: shuffled permutation of network requesters, one per stream, reshuffled when spent
//!
//! - fresh exit per stream = fresh reply tag at that exit (nym-client-core keys tags per recipient)
//! - after a reshuffle exits repeat, so their tags repeat (known limit until a per-message tag upstream)

use nym_sdk::mixnet::Recipient;
use rand::rngs::StdRng;
use rand::seq::SliceRandom as _;

#[derive(Debug)]
pub(in crate::nym) struct Exits {
    order: Vec<Recipient>,
    next: usize,
    rng: StdRng,
}

impl Exits {
    /// `None` for an empty list
    pub(in crate::nym) fn new(mut order: Vec<Recipient>, mut rng: StdRng) -> Option<Self> {
        if order.is_empty() {
            return None;
        }
        order.shuffle(&mut rng);
        Some(Self {
            order,
            next: 0,
            rng,
        })
    }

    pub(super) fn next(&mut self) -> Recipient {
        if self.next == self.order.len() {
            self.order.shuffle(&mut self.rng);
            self.next = 0;
        }
        self.next += 1;
        self.order[self.next - 1]
    }
}
