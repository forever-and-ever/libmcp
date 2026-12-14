//! One non-cloneable cursor moves from each private request to its response.
//! Only the candidate that received the entire frozen journal can take over.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[derive(Debug)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) struct Restore {
    worker: u64,
    length: usize,
    acknowledged: usize,
}

#[cfg(verus_keep_ghost)]
verus! {
impl Restore {
    pub(super) closed spec fn owner(&self) -> u64 { self.worker }
    pub(super) closed spec fn bound(&self) -> int { self.length as int }
    pub(super) closed spec fn prefix(&self) -> int { self.acknowledged as int }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Restore {
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Restore starts with no acknowledgements for this worker and extent")]
            out.owner() == worker, out.bound() == length, out.prefix() == 0,
    ))]
    pub(super) const fn begin(worker: u64, length: usize) -> Self {
        Self {
            worker,
            length,
            acknowledged: 0,
        }
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("The only eligible write is the first unacknowledged entry")]
            (out is Some) == (self.prefix() < self.bound()),
            out is Some ==> (out->Some_0) as int == self.prefix(),
    ))]
    pub(super) const fn next(&self) -> Option<usize> {
        if self.acknowledged < self.length {
            Some(self.acknowledged)
        } else {
            None
        }
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Only a successful response from the owner advances exactly one entry")]
            (out is Some) == (accepted && self.owner() == worker && self.prefix() < self.bound()),
            out is Some ==> {
                let r = out->Some_0;
                r.owner() == self.owner() && r.bound() == self.bound()
                    && r.prefix() == self.prefix() + 1 && r.prefix() <= r.bound()
            },
    ))]
    pub(super) const fn acknowledge(mut self, worker: u64, accepted: bool) -> Option<Self> {
        if !accepted || worker != self.worker || self.acknowledged >= self.length {
            return None;
        }
        self.acknowledged += 1;
        Some(self)
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Activation requires a complete restore for this worker and a quiescent migratable incumbent")]
            out == (worker == self.owner() && length as int == self.bound()
                && self.prefix() == self.bound() && !pinned && !in_flight && callbacks == 0),
    ))]
    pub(super) const fn authorizes(
        self,
        worker: u64,
        length: usize,
        pinned: bool,
        in_flight: bool,
        callbacks: usize,
    ) -> bool {
        self.worker == worker
            && self.length == length
            && self.acknowledged == length
            && !pinned
            && !in_flight
            && callbacks == 0
    }
}
