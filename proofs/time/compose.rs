//! A request may predate the environment that can service it.
use crate::defs::*;
use vstd::prelude::*;

verus! {

proof fn carry<T>(ex: Execution<T>, next: ActionPred<T>, p: StatePred<T>, q: StatePred<T>,
    i: nat, j: nat,
)
    requires
        i <= j, p(ex.suffix(i).head()),
        always(lift_action(next)).satisfied_by(ex),
        forall|s:T,t:T| p(s) && #[trigger] next(s,t) ==> p(t) || q(t),
        !eventually(lift_state(q)).satisfied_by(ex.suffix(i)),
    ensures p(ex.suffix(j).head()),
    decreases j - i,
{
    if i < j {
        carry(ex,next,p,q,i,(j-1) as nat);
        assert(lift_action(next).satisfied_by(ex.suffix((j-1) as nat)));
        assert(!lift_state(q).satisfied_by(ex.suffix(i).suffix((j-i) as nat)));
    }
}

/// Preserve the obligation until the last interference, however late.
/// The suffix need not begin at the request or even at a state change.
pub(super) proof fn after<T>(next: ActionPred<T>, tail: TempPred<T>, p: StatePred<T>, q: StatePred<T>)
    requires
        forall|s:T,t:T| p(s) && #[trigger] next(s,t) ==> p(t) || q(t),
        tail.entails(lift_state(p).leads_to(lift_state(q))),
    ensures
        #![verifier::proof_note("A pending obligation survives any finite prefix before its service assumptions take hold")]
        always(lift_action(next)).and(eventually(tail)).entails(lift_state(p).leads_to(lift_state(q))),
{
    let spec = always(lift_action(next)).and(eventually(tail));
    let response = lift_state(p).implies(eventually(lift_state(q)));
    assert forall|ex:Execution<T>| #[trigger] spec.satisfied_by(ex)
        implies always(response).satisfied_by(ex) by {
        let start = choose|j:nat| #[trigger] tail.satisfied_by(ex.suffix(j));
        assert(tail.implies(always(response)).satisfied_by(ex.suffix(start)));
        assert(always(response).satisfied_by(ex.suffix(start)));
        assert forall|i:nat| #[trigger] response.satisfied_by(ex.suffix(i)) by {
            if p(ex.suffix(i).head()) && !eventually(lift_state(q)).satisfied_by(ex.suffix(i)) {
                let j = if i < start { start } else { i };
                carry(ex,next,p,q,i,j);
                let at = ex.suffix(start).suffix((j-start) as nat);
                assert(response.satisfied_by(at));
                let k = choose|k:nat| #[trigger] lift_state(q).satisfied_by(at.suffix(k));
                assert(lift_state(q).satisfied_by(ex.suffix(i).suffix((j-i+k) as nat)));
            }
        }
    }
}

/// Keep the same clock when projecting an interleaved execution. The
/// component's own relation must account for the resulting idle steps.
pub(super) open spec fn project<S,T>(ex: Execution<S>, view: spec_fn(S) -> T) -> Execution<T> {
    Execution { nat_to_state: |i:nat| view(ex.suffix(i).head()) }
}

/// While the parent owes service, the component's progress must apply. A
/// component result either discharges the stage or arrives after another
/// event (e.g. withdrawal) has already discharged it.
pub(super) proof fn through<S,T>(
    spec: TempPred<S>, next: ActionPred<S>, owed: StatePred<S>, done: StatePred<S>,
    view: spec_fn(S) -> T, contract: TempPred<T>, p: StatePred<T>, q: StatePred<T>,
)
    requires
        spec.entails(always(lift_action(next))),
        forall|s:S,t:S| owed(s) && #[trigger] next(s,t) ==> owed(t) || done(t),
        forall|s:S| #[trigger] owed(s) ==> p(view(s)) && (q(view(s)) ==> done(s)),
        forall|ex:Execution<S>,i:nat| spec.satisfied_by(ex) && owed(#[trigger] ex.suffix(i).head())
            ==> contract.satisfied_by(project(ex.suffix(i),view)),
        contract.entails(lift_state(p).leads_to(lift_state(q))),
    ensures
        #![verifier::proof_note("Progress on a component projection discharges the outstanding stage of a larger execution")]
        spec.entails(lift_state(owed).leads_to(lift_state(done))),
{
    let result = lift_state(owed).implies(eventually(lift_state(done)));
    let response = lift_state(p).implies(eventually(lift_state(q)));
    assert forall|ex:Execution<S>| #[trigger] spec.satisfied_by(ex)
        implies always(result).satisfied_by(ex) by {
        assert(spec.implies(always(lift_action(next))).satisfied_by(ex));
        assert forall|i:nat| #[trigger] result.satisfied_by(ex.suffix(i)) by {
            if owed(ex.suffix(i).head()) && !eventually(lift_state(done)).satisfied_by(ex.suffix(i)) {
                let part = project(ex.suffix(i),view);
                assert(contract.satisfied_by(part));
                assert(contract.implies(always(response)).satisfied_by(part));
                assert(response.satisfied_by(part.suffix(0)));
                let k = choose|k:nat| #[trigger] lift_state(q).satisfied_by(part.suffix(0).suffix(k));
                carry(ex,next,owed,done,i,i+k);
                assert(lift_state(done).satisfied_by(ex.suffix(i).suffix(k)));
            }
        }
    }
}


/// Project only while the parent has entered the component. Once entered,
/// every later parent edge must simulate a child edge (possibly an idle one).
pub(super) proof fn subtrace<S,T>(
    ex: Execution<S>, next: ActionPred<S>, in_scope: StatePred<S>,
    view: spec_fn(S) -> T, child: ActionPred<T>, i: nat,
)
    requires
        always(lift_action(next)).satisfied_by(ex), in_scope(ex.suffix(i).head()),
        forall|s:S,t:S| in_scope(s) && #[trigger] next(s,t)
            ==> in_scope(t) && child(view(s),view(t)),
    ensures always(lift_action(child)).satisfied_by(project(ex.suffix(i),view)),
{
    let part = project(ex.suffix(i),view);
    let never = |_:S| false;
    assert forall|k:nat| #[trigger] lift_action(child).satisfied_by(part.suffix(k)) by {
        carry(ex,next,in_scope,never,i,i+k);
        assert(lift_action(next).satisfied_by(ex.suffix(i+k)));
        assert(child(view(ex.suffix(i+k).head()),view(ex.suffix(i+k).head_next())));
    }
}

}
