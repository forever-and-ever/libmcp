//! One candidate, one private exchange at a time. The driver interprets the
//! next stage; activation and refusal consume the candidate's authority.
use super::{fence::RolloverPhase, restore::Restore};
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// The next outstanding obligation, not a record of the last response.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Stage {
    Initialize,
    Catalog,
    Grace,
    Drain,
    Journal(Restore),
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Turn {
    Await(Stage),
    Activate,
    Reject,
}

/// The worker and incumbent facts observed together in the supervisor loop.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Cut {
    pub worker: u64,
    pub length: usize,
    pub pinned: bool,
    pub in_flight: bool,
    pub callbacks: usize,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Input {
    Initialized { live: bool },
    Listed { same: bool, refresh: bool },
    Refresh,
    Expire,
    Prepared(Restore),
    Reply { from: u64, accepted: bool },
    Fault,
}

#[cfg(verus_keep_ghost)]
verus! {
impl Cut {
    pub(super) open spec fn quiet(self) -> bool {
        !self.pinned && !self.in_flight && self.callbacks == 0
    }

    pub(super) open spec fn admits(self, cursor: Restore) -> bool {
        cursor.owner() == self.worker && cursor.bound() == self.length && self.quiet()
    }

    pub(super) open spec fn issue(self, c: Restore, out: Turn) -> bool {
        if c.prefix() < c.bound() { out == Turn::Await(Stage::Journal(c)) }
        else if c.prefix() == c.bound() && self.admits(c) { out is Activate }
        else { out is Reject }
    }
}

impl Stage {
    /// A private response can change the acknowledged prefix, never the
    /// frozen extent or the incarnation for which it was approved.
    pub(super) open spec fn transition(self, cut: Cut, input: Input, out: Turn) -> bool {
        match (self, input) {
            (Stage::Initialize, Input::Initialized { live }) =>
                if live { out == Turn::Await(Stage::Catalog) }
                else if cut.length == 0 && cut.quiet() { out is Activate }
                else { out is Reject },
            (Stage::Catalog, Input::Listed { same, refresh }) =>
                out == Turn::Await(if same || refresh { Stage::Drain } else { Stage::Grace }),
            (Stage::Grace, Input::Refresh) | (Stage::Grace, Input::Expire) =>
                out == Turn::Await(Stage::Drain),
            (Stage::Drain, Input::Prepared(c)) =>
                if cut.admits(c) && c.prefix() == 0 { cut.issue(c, out) }
                else { out is Reject },
            (Stage::Journal(c), Input::Reply { from, accepted }) =>
                if accepted && from == c.owner() && c.prefix() < c.bound() {
                    exists|d: Restore| #[trigger] cut.issue(d, out)
                        && d.owner() == c.owner() && d.bound() == c.bound()
                        && d.prefix() == c.prefix() + 1
                } else { out is Reject },
            _ => out is Reject,
        }
    }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Cut {
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures self.issue(cursor, out),
    ))]
    fn resume(self, cursor: Restore) -> Turn {
        if cursor.next().is_some() {
            Turn::Await(Stage::Journal(cursor))
        } else if cursor.authorizes(
            self.worker,
            self.length,
            self.pinned,
            self.in_flight,
            self.callbacks,
        ) {
            Turn::Activate
        } else {
            Turn::Reject
        }
    }
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Stage {
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("The incumbent stops accepting work at the fence and cannot reopen during restoration")]
            match self {
                Stage::Initialize | Stage::Catalog => if incumbent { out is None } else { out is Recovering },
                Stage::Grace => out is AwaitingCatalogRefresh,
                Stage::Drain | Stage::Journal(_) => out is Draining,
            },
    ))]
    pub(super) const fn phase(&self, incumbent: bool) -> RolloverPhase {
        match self {
            Self::Initialize | Self::Catalog => {
                if incumbent {
                    RolloverPhase::None
                } else {
                    RolloverPhase::Recovering
                }
            }
            Self::Grace => RolloverPhase::AwaitingCatalogRefresh,
            Self::Drain | Self::Journal(_) => RolloverPhase::Draining,
        }
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Only a complete owner restore or an empty pre-live handshake can activate at a quiet cut")]
            self.transition(cut, input, out),
    ))]
    pub(super) fn advance(self, cut: Cut, input: Input) -> Turn {
        match (self, input) {
            (Self::Initialize, Input::Initialized { live: true }) => Turn::Await(Self::Catalog),
            (Self::Initialize, Input::Initialized { live: false }) => {
                cut.resume(Restore::begin(cut.worker, 0))
            }
            (Self::Catalog, Input::Listed { same, refresh }) => {
                if matches!(RolloverPhase::fence(same, refresh), RolloverPhase::Draining) {
                    Turn::Await(Self::Drain)
                } else {
                    Turn::Await(Self::Grace)
                }
            }
            (Self::Grace, Input::Refresh | Input::Expire) => Turn::Await(Self::Drain),
            (Self::Drain, Input::Prepared(cursor)) => {
                if cut.pinned
                    || cut.in_flight
                    || cut.callbacks != 0
                    || !cursor.starts(cut.worker, cut.length)
                {
                    return Turn::Reject;
                }
                cut.resume(cursor)
            }
            (Self::Journal(cursor), Input::Reply { from, accepted }) => {
                let Some(next) = cursor.acknowledge(from, accepted) else {
                    return Turn::Reject;
                };
                #[cfg(verus_keep_ghost)]
                proof! { assert(next.prefix() == cursor.prefix() + 1); }
                let out = cut.resume(next);
                #[cfg(verus_keep_ghost)]
                proof! { assert(cut.issue(next, out)); }
                out
            }
            _ => Turn::Reject,
        }
    }
}
