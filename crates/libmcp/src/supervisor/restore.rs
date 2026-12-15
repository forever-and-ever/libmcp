//! One non-cloneable cursor moves from each private request to its response.
//! Only the candidate that received the entire frozen journal can take over.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// Monotone identities within a single owner. Use a separate clock per namespace.
#[derive(Debug, Default)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub struct Serial {
    last: u64,
}

#[cfg(verus_keep_ghost)]
verus! {
impl Serial {
    pub closed spec fn issued(&self) -> nat { self.last as nat }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Serial {
    /// Allocate a nonzero token. Exhaustion is terminal, never saturation or reuse.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Each identity advances once or exhaustion leaves the clock unchanged")]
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
#[derive(Debug, Eq, PartialEq)]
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

    // Every prefix in the induction domain has a concrete representative.
    pub(super) proof fn representable(worker: u64, length: usize, i: usize)
        requires i <= length,
        ensures exists|r: Self| #[trigger] r.owner() == worker
            && r.bound() == length && r.prefix() == i,
    {
        let r = Self { worker, length, acknowledged: i };
        assert(r.owner() == worker);
    }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Restore {
    /// Reject an incompatible journal before any private session dispatch.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        requires forall|i:int| 0 <= i < entries@.len() ==>
            call_requires(approve, (&(#[trigger] entries@[i]),)),
        ensures
            #![verifier::proof_note("A prepared cursor covers only approved entries; refusal witnesses an incompatible call")]
            out is Some ==> {
                let r = out->Some_0;
                r.owner() == worker && r.bound() == entries@.len() && r.prefix() == 0
                && forall|i:int| 0 <= i < entries@.len() ==>
                    call_ensures(approve, (&(#[trigger] entries@[i]),), true)
            },
            out is None ==> exists|i:int| 0 <= i < entries@.len() &&
                call_ensures(approve, (&(#[trigger] entries@[i]),), false),
    ))]
    pub(super) fn prepare<T, F: Fn(&T) -> bool>(
        worker: u64,
        entries: &[T],
        approve: F,
    ) -> Option<Self> {
        let mut i = 0;
        #[cfg_attr(verus_keep_ghost, verus_spec(
            invariant
                i <= entries@.len(),
                forall|j:int| 0 <= j < entries@.len() ==>
                    call_requires(approve, (&(#[trigger] entries@[j]),)),
                forall|j:int| 0 <= j < i ==>
                    call_ensures(approve, (&(#[trigger] entries@[j]),), true),
            decreases entries@.len()-i,
        ))]
        while i < entries.len() {
            if !approve(&entries[i]) {
                #[cfg(verus_keep_ghost)]
                proof! { assert(call_ensures(approve, (&entries@[i as int],), false)); }
                return None;
            }
            i += 1;
        }
        Some(Self::begin(worker, entries.len()))
    }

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
        ensures out == (self.owner() == worker && self.bound() == length && self.prefix() == 0),
    ))]
    pub(super) const fn starts(&self, worker: u64, length: usize) -> bool {
        self.worker == worker && self.length == length && self.acknowledged == 0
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
