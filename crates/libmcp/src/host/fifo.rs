//! The head frame and its unique pending record move at one boundary.
use crate::replay::{Attempt, RequestDisposition};
use std::collections::VecDeque;
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) enum Shift<T> {
    Empty,
    Client(T),
    Replay(T),
    Held,
    Invalid,
}

#[cfg(verus_keep_ghost)]
verus! {
pub(super) open spec fn front(pending: Option<&mut Attempt>) -> Option<Attempt> {
    match pending { Some(a) => Some(*a), None => None }
}

// No knowledge of later requests or of the worker is needed. The prefix
// through any chosen invocation behaves as if it were the whole deque.
pub(super) open spec fn release<T>(
    before: Seq<T>, pending: Option<Attempt>, after: Seq<T>, out: Shift<T>,
) -> bool {
    if before.len() == 0 { out is Empty && after == before }
    else {
        match pending {
            None => out == Shift::Client(before[0]) && after == before.drop_first(),
            Some(a) => match a.queue() {
                Some(RequestDisposition::Replay) =>
                    out == Shift::Replay(before[0]) && after == before.drop_first(),
                Some(RequestDisposition::HoldForProbe) => out is Held && after == before,
                _ => out is Invalid && after == before,
            },
        }
    }
}
spec fn project<T,U>(items: Seq<T>, n: int, classify: spec_fn(T) -> U) -> Seq<U> {
    Seq::new(n as nat,|i:int| classify(items[i]))
}

spec fn label<T,U>(out: Shift<T>, classify: spec_fn(T) -> U) -> Shift<U> {
    match out {
        Shift::Empty => Shift::Empty,
        Shift::Client(t) => Shift::Client(classify(t)),
        Shift::Replay(t) => Shift::Replay(classify(t)),
        Shift::Held => Shift::Held,
        Shift::Invalid => Shift::Invalid,
    }
}

/// Ignore the suffix behind the observed request, including all younger
/// arrivals. Classify frames against the pending map at this cut.
proof fn prefix<T,U>(before: Seq<T>, pending: Option<Attempt>, after: Seq<T>,
    out: Shift<T>, n: int, classify: spec_fn(T) -> U,
)
    requires 0 < n <= before.len(), release(before,pending,after,out),
    ensures
        #![verifier::proof_note("Taking the real head commutes with observing any nonempty classified prefix")]
        ({
            let k = if out is Replay || out is Client { n-1 } else { n };
            k <= after.len() && release(project(before,n,classify),pending,
                project(after,k,classify),label(out,classify))
        }),
{
    if out is Client || out is Replay {
        assert(project(before,n,classify).drop_first() =~= project(after,n-1,classify));
    }
}

}

#[cfg_attr(verus_keep_ghost, verus_spec(out =>
    requires front(pending) matches Some(a) ==> a.sound(),
    ensures
        #![verifier::proof_note("A held head blocks the whole queue; only actual replay removes it and spends one grant")]
        release(old(frames)@,front(pending),final(frames)@,out),
        match pending {
            Some(a) => if out is Replay {
                final(a).sound() && final(a).policy() == a.policy()
                    && final(a).state() is InFlight && final(a).queue() is None
                    && final(a).count() == a.count() + 1
            } else { *final(a) == *a },
            None => !(out is Replay),
        },
))]
pub(super) fn take<T>(frames: &mut VecDeque<T>, pending: Option<&mut Attempt>) -> Shift<T> {
    #[expect(
        clippy::len_zero,
        reason = "vstd models VecDeque::len but not is_empty"
    )]
    if frames.len() == 0 {
        return Shift::Empty;
    }
    let replay = if let Some(attempt) = pending {
        if matches!(attempt.scheduled(), Some(RequestDisposition::HoldForProbe)) {
            return Shift::Held;
        }
        if !attempt.redispatch() {
            return Shift::Invalid;
        }
        true
    } else {
        false
    };
    match frames.pop_front() {
        Some(frame) if replay => Shift::Replay(frame),
        Some(frame) => Shift::Client(frame),
        None => Shift::Invalid,
    }
}

/// A failed recovery cannot promise "not run" for an earlier dispatch.
/// Consuming its record leaves no grant behind for a later worker.
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(crate) enum Refusal<T> {
    Unavailable,
    Ambiguous(T),
}

#[cfg_attr(verus_keep_ghost, verus_spec(out =>
    ensures
        #![verifier::proof_note("Only an invocation with no previous dispatch is refused as unavailable")]
        (out is Unavailable) == (prior is None),
        prior is Some ==> out == Refusal::Ambiguous(prior->Some_0),
))]
pub(super) fn abandon<T>(prior: Option<T>) -> Refusal<T> {
    match prior {
        Some(request) => Refusal::Ambiguous(request),
        None => Refusal::Unavailable,
    }
}
