//! Finite observations. A label records the outcome as well as the input.
//! Hidden steps may stutter. Progress needs a separate argument.
use vstd::prelude::*;

verus! {

/// Include the initial state, even for a history with no observations.
pub open spec fn trace<C, E>(
    states: Seq<C>, events: Seq<E>, edge: spec_fn(C, E, C) -> bool,
) -> bool {
    states.len() == events.len() + 1
    && forall|i: int| 0 <= i < events.len() ==>
        edge(states[i], #[trigger] events[i], states[i + 1])
}

/// One commuting square per enabled edge suffices for every prefix.
/// The edge relation may be nondeterministic. Only its projection must agree.
pub proof fn refine<C, E, A>(
    states: Seq<C>, events: Seq<E>, edge: spec_fn(C, E, C) -> bool,
    view: spec_fn(C) -> A, step: spec_fn(A, E) -> A, n: int,
)
    requires
        trace(states, events, edge),
        forall|c: C, e: E, d: C| #[trigger] edge(c, e, d) ==> view(d) == step(view(c), e),
        0 <= n <= events.len(),
    ensures
        #![verifier::proof_note("Every observed prefix denotes its abstract fold")]
        view(states[n]) == events.take(n).fold_left(view(states[0]), step),
    decreases n,
{
    if n > 0 {
        refine(states, events, edge, view, step, n - 1);
        assert(edge(states[n - 1], events[n - 1], states[n]));
        assert(events.take(n).drop_last() =~= events.take(n - 1));
        assert(events.take(n).last() == events[n - 1]);
    }
}

/// A producer guarantees the consumer's precondition on every shared event.
/// No premise about an unrelated component or a global world is needed.
pub proof fn handoff<C, E, D>(
    left: Seq<C>, events: Seq<E>, right: Seq<D>,
    produce: spec_fn(C, E, C) -> bool, accept: spec_fn(D, E, D) -> bool,
    needs: spec_fn(E) -> bool,
)
    requires
        trace(left, events, produce),
        forall|c: C, e: E, d: C| #[trigger] produce(c, e, d) ==> needs(e),
        trace(right, events, |a: D, e: E, b: D| needs(e) ==> accept(a, e, b)),
    ensures
        #![verifier::proof_note("Producer evidence discharges the consumer premise at each handoff")]
        trace(right, events, accept),
{
    assert forall|i: int| 0 <= i < events.len() implies
        #[trigger] accept(right[i], events[i], right[i + 1]) by {
        assert(produce(left[i], events[i], left[i + 1]));
    }
}

/// A restored representation may forget the prefix, not its future consequences.
pub proof fn resume<A, E>(
    initial: A, prefix: Seq<E>, restored: A, future: Seq<E>, step: spec_fn(A, E) -> A,
)
    requires restored == prefix.fold_left(initial, step),
    ensures
        #![verifier::proof_note("Restoration agrees with uninterrupted execution for any continuation")]
        future.fold_left(restored, step) == (prefix + future).fold_left(initial, step),
{
    let n = prefix.len() as int;
    (prefix + future).lemma_fold_left_split(initial, step, n);
    assert((prefix + future).take(n) =~= prefix);
    assert((prefix + future).skip(n) =~= future);
}

}
