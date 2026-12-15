//! Progress of one selected worker. A step is a delivered private result,
//! a frozen journal, a refresh, a fault, or the expiry of the current timer.
//! Other activity may interleave arbitrarily without consuming a step.
use crate::defs::*;
use crate::handoff::{Cut, Input, Stage, Turn};
use crate::restore::Restore;
use crate::rules::{entails_implies_leads_to, leads_to_trans};
use crate::temporal::{lasso, progress::descend};
use vstd::prelude::*;

verus! {

pub(super) struct Sample {
    pub turn: Turn,
    pub event: Option<(Cut, Input)>,
}

pub(super) open spec fn selected() -> StatePred<Sample> {
    |s: Sample| s.turn == Turn::Await(Stage::Initialize)
}

pub(super) open spec fn promoted() -> StatePred<Sample> {
    |s: Sample| s.turn is Activate
}

pub(super) open spec fn decided() -> StatePred<Sample> {
    |s: Sample| !(s.turn is Await)
}

// Fairness concerns the next input, not whether it accomplished anything.
pub(super) open spec fn opportunity() -> ActionPred<Sample> {
    |s: Sample, t: Sample| s.turn is Await && t.event is Some
}

pub(super) open spec fn intact(w: u64, p: Stage) -> bool {
    match p {
        Stage::Journal(c) => c.owner() == w && 0 <= c.prefix() < c.bound() <= usize::MAX,
        _ => true,
    }
}

pub(super) open spec fn pending(w: u64) -> StatePred<Sample> {
    |s: Sample| s.turn matches Turn::Await(p) && intact(w,p)
}

// The journal may grow until the drain finishes. Only then use its actual size.
pub(super) open spec fn rank(s: Sample) -> nat {
    match s.turn {
        Turn::Await(p) => match p {
            Stage::Initialize => usize::MAX as nat + 4,
            Stage::Catalog => usize::MAX as nat + 3,
            Stage::Grace => usize::MAX as nat + 2,
            Stage::Drain => usize::MAX as nat + 1,
            Stage::Journal(c) => (c.bound() - c.prefix()) as nat,
        },
        _ => 0,
    }
}

/// All premises describe the environment before the decision. In particular,
/// expiry of the grace period is a perfectly good alternative to client refresh.
pub(super) open spec fn timely(p: Stage, cut: Cut, input: Input) -> bool {
    match (p, input) {
        (Stage::Initialize, Input::Initialized { live }) =>
            live || (cut.length == 0 && cut.quiet()),
        (Stage::Catalog, Input::Listed { .. }) => true,
        (Stage::Grace, Input::Refresh) | (Stage::Grace, Input::Expire) => true,
        (Stage::Drain, Input::Prepared(c)) => cut.admits(c) && c.prefix() == 0,
        (Stage::Journal(c), Input::Reply { from, accepted }) =>
            accepted && from == cut.worker && cut.admits(c),
        _ => false,
    }
}

#[verifier::prophetic]
pub(super) open spec fn edge(w: u64, window: bool) -> ActionPred<Sample> {
    |s: Sample, t: Sample| match (s.turn, t.event) {
        (_, None) => s.turn == t.turn,
        (Turn::Await(p), Some((cut,input))) => {
            &&& cut.worker == w
            &&& window ==> timely(p,cut,input)
            &&& call_ensures(Stage::advance, (p,cut,input), t.turn)
        },
        _ => false,
    }
}

#[verifier::prophetic]
pub(super) open spec fn behavior(w: u64, window: bool) -> TempPred<Sample> {
    always(lift_action(edge(w,window))).and(weak_fairness(opportunity()))
}

pub(super) proof fn decrease(w: u64, window: bool, s: Sample, t: Sample)
    requires pending(w)(s), edge(w,window)(s,t),
    ensures
        window ==> !(t.turn is Reject),
        t.turn is Await ==> pending(w)(t) && rank(t) <= rank(s)
            && (opportunity()(s,t) ==> rank(t) < rank(s)),
{
    if let (Turn::Await(p), Some((cut,input))) = (s.turn,t.event) {
        assert(call_requires(Stage::advance, (p,cut,input)));
        assert(p.transition(cut,input,t.turn));
        match (p,input) {
            (Stage::Journal(c), Input::Reply { from, accepted }) => {
                if accepted && from == c.owner() {
                    let d = choose|d:Restore| #[trigger] cut.issue(d,t.turn)
                        && d.owner() == c.owner() && d.bound() == c.bound()
                        && d.prefix() == c.prefix()+1;
                }
            }
            _ => {}
        }
    }
}

pub(super) proof fn succession(w: u64, window: bool)
    ensures
        #![verifier::proof_note("Every fairly driven candidacy resolves; a timely compatible one takes over")]
        behavior(w,window).entails(lift_state(pending(w)).leads_to(
            lift_state(if window { promoted() } else { decided() }))),
        behavior(w,window).entails(lift_state(selected()).leads_to(
            lift_state(if window { promoted() } else { decided() }))),
{
    let spec = behavior(w,window);
    let goal = if window { promoted() } else { decided() };
    let next = edge(w,window);
    let input = opportunity();
    let live = pending(w);
    assert forall|s: Sample| #[trigger] live(s) implies enabled(input)(s) by {
        let cut = Cut { worker:w, length:0, pinned:false, in_flight:false, callbacks:0 };
        assert(input(s, Sample {turn: s.turn, event:Some((cut,Input::Expire))}));
    }
    assert forall|s:Sample,t:Sample| live(s) && !goal(s) && #[trigger] next(s,t)
        implies goal(t) || (live(t) && rank(t) <= rank(s)
            && (input(s,t) ==> rank(t) < rank(s))) by {
        decrease(w,window,s,t);
    }
    descend(spec,next,input,live,goal,|s:Sample| rank(s));
    entails_implies_leads_to(spec,lift_state(selected()),lift_state(live));
    leads_to_trans(spec,lift_state(selected()),lift_state(live),lift_state(goal));
}

proof fn missed_deadline(w: u64)
    ensures
        #![verifier::proof_note("Fair scheduling does not force promotion after a candidate deadline")]
        exists|ex:Execution<Sample>| #[trigger] lasso::violates(
            selected(),edge(w,false),selected(),promoted(),seq![opportunity()],ex),
{
    let cut = Cut { worker:w, length:0, pinned:false, in_flight:false, callbacks:0 };
    let initial = Sample { turn:Turn::Await(Stage::Initialize), event:None };
    let expiry = Sample { turn:Turn::Reject, event:Some((cut, Input::Expire)) };
    let done = Sample { turn:Turn::Reject, event:None };
    let frames = seq![initial,expiry,done,done];
    let next = edge(w,false);
    let actions = seq![opportunity()];
    assert(next(initial,expiry));
    assert forall|i:int| 0 <= i < frames.len()-1 implies
        #[trigger] next(frames[i],frames[i+1]) by { assert(i==0 || i==1 || i==2); }
    assert(!enabled(opportunity())(frames[2]));
    assert(lasso::fair_on_loop(opportunity(),frames,2));
    lasso::certify(selected(),next,selected(),promoted(),actions,frames,2,0);
}

proof fn idle_forever(w: u64)
    ensures
        #![verifier::proof_note("If the host need not deliver a result or expiry it can leave a candidacy open forever")]
        exists|ex:Execution<Sample>| #[trigger] lasso::violates(
            selected(),edge(w,true),selected(),decided(),seq![],ex),
{
    let initial = Sample { turn:Turn::Await(Stage::Initialize), event:None };
    lasso::certify(selected(),edge(w,true),selected(),decided(),seq![],seq![initial,initial],0,0);
}

pub(super) open spec fn cursor(cut: Cut, i: int) -> Restore {
    choose|r: Restore| #[trigger] r.owner() == cut.worker
        && r.bound() == cut.length && r.prefix() == i
}

proof fn available(cut: Cut, i: int)
    requires 0 <= i <= cut.length,
    ensures cut.admits(cursor(cut,i)) == cut.quiet(),
        cursor(cut,i).owner() == cut.worker, cursor(cut,i).bound() == cut.length,
        cursor(cut,i).prefix() == i,
{
    Restore::representable(cut.worker,cut.length,i as usize);
}

// Changed catalog, no client refresh, first available cut, one reply per
// entry. The last two frames stutter after the final decision.
pub(super) open spec fn path(cut: Cut, i: int) -> Sample {
    let turn = if i == 0 { Turn::Await(Stage::Initialize) }
        else if i == 1 { Turn::Await(Stage::Catalog) }
        else if i == 2 { Turn::Await(Stage::Grace) }
        else if i == 3 { Turn::Await(Stage::Drain) }
        else if i < cut.length + 4 { Turn::Await(Stage::Journal(cursor(cut,i-4))) }
        else { Turn::Activate };
    let event = if i == 0 || i > cut.length + 4 { None }
        else if i == 1 { Some((cut,Input::Initialized { live:true })) }
        else if i == 2 { Some((cut,Input::Listed { same:false,refresh:false })) }
        else if i == 3 { Some((cut,Input::Expire)) }
        else if i == 4 { Some((cut,Input::Prepared(cursor(cut,0)))) }
        else { Some((cut,Input::Reply { from:cut.worker,accepted:true })) };
    Sample { turn, event }
}

pub(super) proof fn path_edge(cut: Cut, i: int)
    requires cut.quiet(), 0 <= i,
    ensures
        edge(cut.worker,true)(path(cut,i),path(cut,i+1)),
        pending(cut.worker)(path(cut,i)) || decided()(path(cut,i)),
{
    if i == 3 { available(cut,0); }
    if 4 <= i < cut.length + 4 {
        available(cut,i-4);
        available(cut,i-3);
        assert(cut.issue(cursor(cut,i-3),path(cut,i+1).turn));
    }
}

proof fn realizable(w: u64, length: usize)
    ensures
        #![verifier::proof_note("For every extent the successful window admits a fair run with exactly that many restore replies")]
        exists|ex: Execution<Sample>| #[trigger] behavior(w,true).satisfied_by(ex)
            && forall|i:nat| i <= length + 4 ==> #[trigger] ex.suffix(i).head()
                == path(Cut { worker:w, length, pinned:false, in_flight:false, callbacks:0 },i as int),
{
    let cut = Cut { worker:w, length, pinned:false, in_flight:false, callbacks:0 };
    let frames = Seq::new(length as nat + 7, |i:int| path(cut,i));
    let entry = length as nat + 5;
    let next = edge(w,true);
    let fair = seq![opportunity()];
    assert forall|i:int| 0 <= i < frames.len()-1 implies
        #[trigger] next(frames[i],frames[i+1]) by { path_edge(cut,i); }
    assert(!enabled(opportunity())(frames[entry as int]));
    assert(lasso::fair_on_loop(opportunity(),frames,entry));
    lasso::realize(selected(),next,fair,frames,entry);
    let ex = lasso::unroll(frames,entry);
    assert(weak_fairness(fair[0]).satisfied_by(ex));
    assert(behavior(w,true).satisfied_by(ex));
}

// A history observer, independent of the cursor representation. The only
// base case is a prepared, empty prefix at a quiet cut. Idle observations
// add no receipt and a negative or foreign reply cannot count.
spec fn receipts(ex: Execution<Sample>, i: nat, w: u64, length: int, n: int) -> bool
    decreases i,
{
    if i == 0 { false } else {
        let j = (i-1) as nat;
        match ex.suffix(i).head().event {
            None => receipts(ex,j,w,length,n),
            Some((cut,Input::Prepared(c))) =>
                n == 0 && cut.worker == w && cut.length == length
                    && cut.quiet() && c.owner() == w && c.bound() == length && c.prefix() == 0
                    && ex.suffix(j).head().turn == Turn::Await(Stage::Drain),
            Some((_,Input::Reply {from,accepted})) =>
                n > 0 && accepted && from == w && receipts(ex,j,w,length,n-1),
            _ => false,
        }
    }
}

proof fn authority(ex: Execution<Sample>, w: u64, i: nat)
    requires selected()(ex.head()), always(lift_action(edge(w,false))).satisfied_by(ex),
    ensures
        #![verifier::proof_note("Activation requires a quiet cut and the exact owner response history, or an empty pre-live handshake")]
        ({
            let t = ex.suffix(i).head();
            &&& t.turn is Await ==> pending(w)(t)
            &&& t.turn matches Turn::Await(Stage::Journal(c)) ==> receipts(ex,i,w,c.bound(),c.prefix())
            &&& t.turn is Activate && t.event is Some ==> {
                let (cut,input) = t.event->Some_0;
                &&& cut.worker == w && cut.quiet()
                &&& (input == Input::Initialized { live:false } && cut.length == 0)
                    || receipts(ex,i,w,cut.length as int,cut.length as int)
            }
        }),
    decreases i,
{
    if i > 0 {
        let j = (i-1) as nat;
        authority(ex,w,j);
        let s = ex.suffix(j).head();
        let t = ex.suffix(i).head();
        assert(lift_action(edge(w,false)).satisfied_by(ex.suffix(j)));
        if pending(w)(s) { decrease(w,false,s,t); }
        if let (Turn::Await(p),Some((cut,input))) = (s.turn,t.event) {
            assert(p.transition(cut,input,t.turn));
            if let (Stage::Journal(c),Input::Reply {from,accepted}) = (p,input) {
                if accepted && from == c.owner() {
                    let d = choose|d:Restore| #[trigger] cut.issue(d,t.turn)
                        && d.owner() == c.owner() && d.bound() == c.bound()
                        && d.prefix() == c.prefix()+1;
                }
            }
        }
    }
}

}
