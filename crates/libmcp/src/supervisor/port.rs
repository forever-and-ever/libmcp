//! The scope of a private request is one worker pipe, not the host's
//! public ID space. A worker has at most one private exchange at a time.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[derive(Debug)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) struct Port<T> {
    token: u64,
    pending: Option<(String, T)>,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) enum Reply<T> {
    Public,
    Private(T),
    Ignore,
    Invalid,
}

// An enqueue does not retire the obligation: the pipe must acknowledge
// the flush before its owner can be replaced.
#[derive(Debug)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) enum Callback<I> {
    Waiting(I),
    Flushing,
}

#[cfg(verus_keep_ghost)]
verus! {
impl<T> Port<T> {
    pub(super) closed spec fn owner(&self) -> u64 { self.token }

    pub(super) closed spec fn private(&self) -> Option<(String, T)> {
        self.pending
    }

    pub(super) closed spec fn delivery(
        &self, after: &Self, sender: u64, active: Option<u64>, id: Option<&str>, reply: Reply<T>,
    ) -> bool {
        let own = sender == self.token;
        let serving = active == Some(sender);
        let matches = match (self.pending, id) {
            (Some((key, _)), Some(s)) => key@ == s@,
            _ => false,
        };
        &&& after.token == self.token
        &&& (reply is Public) == (own && serving && self.pending is None)
        &&& (reply is Private) == (own && matches)
        &&& (reply is Invalid) == (own && serving && self.pending is Some && !matches)
        &&& reply matches Reply::Private(value) ==> after.pending is None &&
            (self.pending matches Some((_, t)) && t == value)
        &&& !(reply is Private) ==> *after == *self
    }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl<T> Port<T> {
    #[cfg_attr(verus_keep_ghost, verus_spec(out => ensures out == self.owner(),))]
    pub(super) const fn token(&self) -> u64 {
        self.token
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures out.owner() == token, out.private() is None,
    ))]
    pub(super) const fn new(token: u64) -> Self {
        Self {
            token,
            pending: None,
        }
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("A private request reserves an idle pipe; a second reservation cannot displace it")]
            out == (old(self).private() is None),
            final(self).owner() == old(self).owner(),
            out ==> final(self).private() == Some((key, action)),
            !out ==> *final(self) == *old(self),
    ))]
    pub(super) fn reserve(&mut self, key: String, action: T) -> bool {
        if self.pending.is_some() {
            return false;
        }
        self.pending = Some((key, action));
        true
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Only a reply on the owning pipe with the exact key consumes a reservation; only an idle active pipe answers the client")]
            old(self).delivery(final(self), sender, active, id, out),
    ))]
    pub(super) fn receive(
        &mut self,
        sender: u64,
        active: Option<u64>,
        id: Option<&str>,
    ) -> Reply<T> {
        if sender != self.token {
            return Reply::Ignore;
        }
        let reserved = match (&self.pending, id) {
            (Some((key, _)), Some(s)) => key.as_str() == s,
            _ => false,
        };
        if reserved {
            return match self.pending.take() {
                Some((_, action)) => Reply::Private(action),
                None => Reply::Invalid,
            };
        }
        if active != Some(sender) {
            return Reply::Ignore;
        }
        if self.pending.is_some() {
            return Reply::Invalid;
        }
        Reply::Public
    }
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl<I> Callback<I> {
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("A callback can be forwarded once; enqueue retains its outstanding flush obligation")]
            *final(self) is Flushing,
            match *old(self) { Callback::Waiting(id) => out == Some(id), Callback::Flushing => out is None },
    ))]
    pub(super) fn begin(&mut self) -> Option<I> {
        let mut previous = Self::Flushing;
        std::mem::swap(self, &mut previous);
        match previous {
            Self::Waiting(id) => Some(id),
            Self::Flushing => None,
        }
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Only an outstanding flush acknowledged by its owner can discharge a callback")]
            out == (*self is Flushing && owner == sender),
    ))]
    pub(super) const fn flushed(&self, owner: u64, sender: u64) -> bool {
        owner == sender && matches!(self, Self::Flushing)
    }
}
