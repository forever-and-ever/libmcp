//! One non-cloneable cursor moves from each private request to its response.
//! Only the candidate that received the entire frozen journal can take over.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// Monotone tokens for process incarnations within one running host.
#[derive(Debug, Default)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub struct WorkerClock {
    last: u64,
}

#[cfg(verus_keep_ghost)]
verus! {
impl WorkerClock {
    pub closed spec fn issued(&self) -> nat { self.last as nat }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl WorkerClock {
    /// Allocate a nonzero token. Exhaustion is terminal, never saturation or reuse.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Each worker token advances once or exhaustion leaves the clock unchanged")]
            (out is None) == (old(self).issued() == u64::MAX),
            out is Some ==> out->Some_0 == final(self).issued() == old(self).issued()+1,
            out is None ==> final(self).issued() == old(self).issued(),
    ))]
    pub fn issue(&mut self) -> Option<u64> {
        self.last = self.last.checked_add(1)?;
        Some(self.last)
    }
}

/// Acknowledged prefix of a frozen journal for one worker incarnation.
/// Move this cursor with the outstanding private request. The owner must
/// correlate replies, preserve the journal and supply actual admission facts.
#[derive(Debug)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub struct Restore {
    worker: u64,
    length: usize,
    acknowledged: usize,
}

#[cfg(verus_keep_ghost)]
verus! {
impl Restore {
    pub closed spec fn owner(&self) -> u64 { self.worker }
    pub closed spec fn bound(&self) -> int { self.length as int }
    pub closed spec fn prefix(&self) -> int { self.acknowledged as int }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Restore {
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Restore starts with no acknowledgements for this worker and extent")]
            out.owner() == worker, out.bound() == length, out.prefix() == 0,
    ))]
    /// Start at the empty prefix after freezing the journal.
    pub const fn begin(worker: u64, length: usize) -> Self {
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
    /// Index of the next frame, or none once every frame has succeeded.
    pub const fn next(&self) -> Option<usize> {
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
    /// Advance exactly one frame or discard the cursor on a rejected or foreign reply.
    pub const fn acknowledge(mut self, worker: u64, accepted: bool) -> Option<Self> {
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
    /// Consume a fully restored cursor only against the same quiescent extent and owner.
    pub const fn authorizes(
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
