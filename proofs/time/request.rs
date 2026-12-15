//! Follow one invocation, not a reusable JSON-RPC ID. Each local step
//! instantiates the checked contract of the method that mutates the attempt.
use crate::compose::after;
use crate::defs::*;
use crate::recovery::EffectRecovery;
use crate::replay::{Attempt, ExecutionKnowledge, ProbeResolution, ReplayContract, RequestDisposition};
use crate::rules::{entails_implies_leads_to, leads_to_trans};
use crate::temporal::{lasso, progress::descend};
use vstd::prelude::*;

verus! {

pub(super) enum Event {
    Idle,
    Response,
    Loss,
    Evidence(ProbeResolution),
    Dispatch,
    Refuse,
}

pub(super) struct Ticket {
    pub record: Option<Attempt>,
    pub input: Event,
}

pub(super) open spec fn held(a: Attempt) -> bool {
    a.queue() == Some(RequestDisposition::HoldForProbe)
}

pub(super) open spec fn armed(a: Attempt) -> bool {
    a.queue() == Some(RequestDisposition::Replay)
}

pub(super) open spec fn finished() -> StatePred<Ticket> {
    |s: Ticket| match s.record {
        None => true,
        Some(a) => a.state() is Completed || (a.state() is OutcomeUnknown && a.queue() is None),
    }
}

pub(super) open spec fn live() -> StatePred<Ticket> {
    |s: Ticket| s.record matches Some(a) && {
        &&& a.sound()
        &&& 0 <= a.count() <= u8::MAX
        &&& (a.state() is InFlight && a.queue() is None)
            || (a.state() is OutcomeUnknown && (held(a) || armed(a)))
        &&& armed(a) ==> a.count() < u8::MAX
        &&& held(a) ==> a.policy() is ProbeRequired
    }
}

#[verifier::prophetic]
pub(super) open spec fn started(policy: ReplayContract) -> StatePred<Ticket> {
    |s: Ticket| s.record matches Some(a) && call_ensures(Attempt::first,(policy,),a)
}

#[verifier::prophetic]
pub(super) open spec fn recover(a: Attempt, b: Attempt, evidence: Option<ProbeResolution>, maximum: u8) -> bool {
    exists|x: &mut Attempt, d: RequestDisposition| {
        &&& *x == a && *final(x) == b
        &&& #[trigger] call_ensures(Attempt::recover,(x,evidence,maximum),d)
    }
}

// Refusal covers both failure to retain the recovery entry and abandonment
// of the recovery queue. Neither is evidence about a possible external effect.
#[verifier::prophetic]
pub(super) open spec fn edge(maximum: u8) -> ActionPred<Ticket> {
    |s: Ticket, t: Ticket| if t.input is Idle {
        s.record == t.record
    } else {
        s.record matches Some(a) && !finished()(s) && match (t.input,t.record) {
            (Event::Loss,Some(b)) => recover(a,b,None,maximum),
            (Event::Evidence(e),Some(b)) => held(a) && recover(a,b,Some(e),maximum),
            (Event::Dispatch,Some(b)) => armed(a) && exists|x:&mut Attempt,ok:bool| {
                &&& *x == a && *final(x) == b
                &&& #[trigger] call_ensures(Attempt::redispatch,(x,),ok)
            },
            (Event::Response,Some(b)) => exists|x:&mut Attempt,ok:bool| {
                &&& *x == a && *final(x) == b
                &&& #[trigger] call_ensures(Attempt::finish,(x,),ok)
            },
            (Event::Refuse,None) => a.queue() is Some,
            _ => false,
        }
    }
}

// A fresh loss while waiting for recovery is not a service opportunity.
// In particular it can invalidate an unspent domain probe.
pub(super) open spec fn service() -> ActionPred<Ticket> {
    |s: Ticket,t: Ticket| !finished()(s) && !(t.input is Idle) &&
        (!(t.input is Loss) || (s.record matches Some(a) && a.state() is InFlight))
}

spec fn rank(s: Ticket) -> nat {
    match s.record {
        None => 0,
        Some(a) => (3 * (u8::MAX - a.count())
            + (if armed(a) { 0int } else if held(a) { 1int } else { 2int })) as nat,
    }
}

pub(super) open spec fn revocation() -> ActionPred<Ticket> {
    |s: Ticket,t: Ticket| t.input is Loss && (s.record matches Some(a)
        && armed(a) && a.policy() is ProbeRequired)
}

pub(super) proof fn recover_effect(a: Attempt, b: Attempt, e: Option<ProbeResolution>, m: u8)
    requires a.sound(), recover(a,b,e,m), e is Some ==> held(a),
        a.state() is InFlight || a.state() is OutcomeUnknown,
    ensures
        b.sound(), b.policy() == a.policy(), b.count() == a.count(),
        b.state() is Completed || b.state() is OutcomeUnknown,
        b.queue() is Some ==> armed(b) || held(b),
        armed(b) ==> b.count() < m,
        held(b) == (e is None && b.policy() is ProbeRequired),
        armed(b) == (crate::replay::repeatable(a.policy(),e) && a.count() < m),
        b.queue() is Some ==> b.state() is OutcomeUnknown,
{
    let (x,d) = choose|x:&mut Attempt,d:RequestDisposition| {
        &&& *x == a && *final(x) == b
        &&& #[trigger] call_ensures(Attempt::recover,(x,e,m),d)
    };
    assert(call_requires(Attempt::recover,(x,e,m)));
}

proof fn effect(s: Ticket, t: Ticket, maximum: u8)
    requires live()(s), edge(maximum)(s,t),
    ensures finished()(t) || {
        &&& live()(t)
        &&& t.record->Some_0.policy() == s.record->Some_0.policy()
        &&& !revocation()(s,t) ==> rank(t) <= rank(s)
        &&& service()(s,t) ==> rank(t) < rank(s)
    },
    t.record matches Some(b) ==> {
        &&& b.policy() == s.record->Some_0.policy()
        &&& b.count() == s.record->Some_0.count() + (if t.input is Dispatch { 1int } else { 0int })
        &&& armed(b) && !(t.input is Idle) ==> b.count() < maximum && !(b.policy() is NeverReplay)
    },
{
    let a = s.record->Some_0;
    if let Some(b) = t.record {
        match t.input {
            Event::Loss => { recover_effect(a,b,None,maximum); },
            Event::Evidence(e) => { recover_effect(a,b,Some(e),maximum); },
            Event::Dispatch => {
                let (x,ok) = choose|x:&mut Attempt,ok:bool| {
                    &&& *x == a && *final(x) == b
                    &&& #[trigger] call_ensures(Attempt::redispatch,(x,),ok)
                };
                assert(call_requires(Attempt::redispatch,(x,)));
                assert(ok);
            },
            Event::Response => {
                let (x,ok) = choose|x:&mut Attempt,ok:bool| {
                    &&& *x == a && *final(x) == b
                    &&& #[trigger] call_ensures(Attempt::finish,(x,),ok)
                };
                assert(call_requires(Attempt::finish,(x,)));
                assert(ok);
            },
            _ => {},
        }
    }
}

pub(super) open spec fn pending(policy: ReplayContract) -> StatePred<Ticket> {
    |s: Ticket| live()(s) && s.record->Some_0.policy() == policy
}

#[verifier::prophetic]
pub(super) open spec fn rule(policy: ReplayContract, maximum: u8) -> ActionPred<Ticket> {
    |s: Ticket,t: Ticket| edge(maximum)(s,t)
        && (policy is ProbeRequired ==> !revocation()(s,t))
}

#[verifier::prophetic]
pub(super) open spec fn steady(policy: ReplayContract, maximum: u8) -> TempPred<Ticket> {
    always(lift_action(rule(policy,maximum))).and(weak_fairness(service()))
}

#[verifier::prophetic]
pub(super) open spec fn behavior(policy: ReplayContract, maximum: u8) -> TempPred<Ticket> {
    if policy is ProbeRequired {
        always(lift_action(edge(maximum))).and(eventually(steady(policy,maximum)))
    } else {
        always(lift_action(edge(maximum))).and(weak_fairness(service()))
    }
}

proof fn drain(policy: ReplayContract, maximum: u8)
    ensures steady(policy,maximum).entails(
        lift_state(pending(policy)).leads_to(lift_state(finished()))),
{
    let next = rule(policy,maximum);
    let spec = steady(policy,maximum);
    let p = pending(policy);
    let input = service();
    assert forall|s: Ticket| #[trigger] p(s) && !finished()(s) implies enabled(input)(s) by {
        assert(input(s,Ticket { record:s.record, input:Event::Response }));
    }
    assert forall|s: Ticket,t: Ticket| p(s) && !finished()(s) && #[trigger] next(s,t)
        implies finished()(t) || (p(t) && rank(t) <= rank(s)
            && (input(s,t) ==> rank(t) < rank(s))) by {
        effect(s,t,maximum);
    }
    descend(spec,next,input,p,finished(),|s: Ticket| rank(s));
}

pub(super) proof fn termination(policy: ReplayContract, maximum: u8)
    ensures
        #![verifier::proof_note("Every first dispatch and every coherent recovery position eventually has a terminal decision")]
        behavior(policy,maximum).entails(lift_state(started(policy)).leads_to(lift_state(finished()))),
        behavior(policy,maximum).entails(lift_state(pending(policy)).leads_to(lift_state(finished()))),
{
    let p = pending(policy);
    let spec = behavior(policy,maximum);
    let progress = lift_state(p).leads_to(lift_state(finished()));
    drain(policy,maximum);
    if policy is ProbeRequired {
        assert forall|s: Ticket,t: Ticket| p(s) && #[trigger] edge(maximum)(s,t)
            implies p(t) || finished()(t) by { effect(s,t,maximum); }
        after(edge(maximum),steady(policy,maximum),p,finished());
    } else {
        assert forall|ex: Execution<Ticket>| #[trigger] spec.satisfied_by(ex)
            implies progress.satisfied_by(ex) by {
            let rule = rule(policy,maximum);
            assert(rule =~= edge(maximum));
            assert(steady(policy,maximum).satisfied_by(ex));
            assert(steady(policy,maximum).implies(progress).satisfied_by(ex));
        }
    }
    assert forall|s:Ticket| #[trigger] started(policy)(s) implies p(s) by {
        assert(call_requires(Attempt::first,(policy,)));
    }
    entails_implies_leads_to(spec,lift_state(started(policy)),lift_state(p));
    leads_to_trans(spec,lift_state(started(policy)),lift_state(p),lift_state(finished()));
}

proof fn supervised(method: &str, tool: Option<EffectRecovery>, keyed: bool,
    policy: ReplayContract, maximum: u8,
)
    requires call_ensures(EffectRecovery::supervised,(method,tool,keyed),policy),
    ensures
        #![verifier::proof_note("The stock host never needs a domain probe or a limit on grant revocation")]
        always(lift_action(edge(maximum))).and(weak_fairness(service())).entails(
            lift_state(started(policy)).leads_to(lift_state(finished()))),
{
    assert(call_requires(EffectRecovery::supervised,(method,tool,keyed)));
    assert(!(policy is ProbeRequired));
    termination(policy,maximum);
}

// Build witnesses through real mutable calls: the input and output share
// one borrow. No axiom that an arbitrary before/after pair is realizable.
pub(super) open spec fn sample(a: Attempt, input: Event) -> Ticket {
    Ticket { record:Some(a),input }
}

pub(super) fn drive(mut a: Attempt, input: Event, maximum: u8) -> (b: Attempt)
    requires
        live()(sample(a,Event::Idle)),
        match input {
            Event::Response | Event::Loss => true,
            Event::Dispatch => armed(a),
            Event::Evidence(_) => held(a),
            _ => false,
        },
    ensures
        forall|previous: Event| #[trigger] edge(maximum)(sample(a,previous),sample(b,input)),
        b.sound(), b.policy() == a.policy(),
        input is Response ==> b.state() is Completed && b.count() == a.count(),
        input is Dispatch ==> b.state() is InFlight && b.queue() is None && b.count() == a.count()+1,
        input is Loss ==> b.count() == a.count() && b.state() is OutcomeUnknown
            && held(b) == (a.policy() is ProbeRequired)
            && armed(b) == (a.policy() is Convergent && a.count() < maximum),
        input == Event::Evidence(ProbeResolution::SafeToReplay) ==>
            b.count() == a.count() && b.state() is OutcomeUnknown && armed(b) == (a.count() < maximum),
{
    let ghost before = a;
    let r = &mut a;
    let ghost witness = r;
    match input {
        Event::Response => {
            let ok = r.finish();
            assert(call_ensures(Attempt::finish,(witness,),ok));
        },
        Event::Dispatch => {
            let ok = r.redispatch();
            assert(call_ensures(Attempt::redispatch,(witness,),ok));
        },
        _ => {
            let evidence = match input {
                Event::Evidence(e) => Some(e),
                _ => None,
            };
            let d = r.recover(evidence,maximum);
            assert(call_ensures(Attempt::recover,(witness,evidence,maximum),d));
            proof { recover_effect(before,a,evidence,maximum); }
        },
    }
    a
}

fn revoked_forever()
    ensures
        #![verifier::proof_note("Decisive probes can repeat forever if every grant is revoked before dispatch")]
        exists|ex:Execution<Ticket>| #[trigger] lasso::violates(
            started(ReplayContract::ProbeRequired),edge(1),started(ReplayContract::ProbeRequired),
            finished(),seq![service()],ex),
{
    let policy = ReplayContract::ProbeRequired;
    let first = Attempt::first(policy);
    let ghost a = sample(first,Event::Idle);
    let lost = drive(first,Event::Loss,1);
    let ghost b = sample(lost,Event::Loss);
    let evidence = ProbeResolution::SafeToReplay;
    let grant = drive(lost,Event::Evidence(evidence),1);
    let ghost c = sample(grant,Event::Evidence(evidence));
    let again = drive(grant,Event::Loss,1);
    proof {
        let d = sample(again,Event::Loss);
        Attempt::extensionality(lost,again);
        let frames = seq![a,b,c,d];
        let next = edge(1);
        assert(next(a,b));
        assert(next(b,c));
        assert(next(c,d));
        assert forall|i:int| 0 <= i < frames.len()-1 implies
            #[trigger] next(frames[i],frames[i+1]) by { assert(i==0 || i==1 || i==2); }
        assert forall|i:int| 0 <= i < frames.len()-1 implies
            !finished()(#[trigger] frames[i]) by { assert(i==0 || i==1 || i==2); }
        assert(service()(frames[1],frames[2]));
        assert(lasso::fair_on_loop(service(),frames,1));
        lasso::certify(started(policy),next,started(policy),finished(),seq![service()],frames,1,0);
    }
}

// Exercise every unit of retry credit before answering. No bounded search
// is used to establish that the temporal premises have inhabitants.
#[verifier::prophetic]
spec fn prefix(frames: Seq<Ticket>, policy: ReplayContract, maximum: u8) -> bool {
    &&& frames.len() > 0
    &&& started(policy)(frames[0])
    &&& forall|i:int| 0 <= i < frames.len()-1 ==>
        #[trigger] rule(policy,maximum)(frames[i],frames[i+1])
}

proof fn extend(frames: Seq<Ticket>, policy: ReplayContract, m: u8, t: Ticket)
    requires prefix(frames,policy,m), rule(policy,m)(frames.last(),t),
    ensures prefix(frames.push(t),policy,m),
{
    let next = rule(policy,m);
    let path = frames.push(t);
    assert forall|i:int| 0 <= i < path.len()-1 implies
        #[trigger] next(path[i],path[i+1]) by {
        if i < frames.len()-1 { assert(next(frames[i],frames[i+1])); }
    }
}

fn realizable(policy: ReplayContract, maximum: u8)
    ensures
        #![verifier::proof_note("Every policy and budget admits a fair answer after all permitted attempts, including 255 retries")]
        exists|ex: Execution<Ticket>| #[trigger] behavior(policy,maximum).satisfied_by(ex)
            && started(policy)(ex.head())
            && exists|j:nat| #[trigger] ex.suffix(j).head().record matches Some(a)
                && a.state() is Completed
                && a.count() == (if policy is NeverReplay { 0int } else { maximum as int }),
{
    let mut a = Attempt::first(policy);
    let ghost mut frames = seq![sample(a,Event::Idle)];
    let limit = if matches!(policy, ReplayContract::NeverReplay) { 0u8 } else { maximum };
    while a.used() < limit
        invariant
            prefix(frames,policy,maximum),
            frames.last().record == Some(a),
            a.sound(), a.policy() == policy, a.state() is InFlight,
            a.queue() is None, 0 <= a.count() <= limit,
            limit == (if policy is NeverReplay { 0int } else { maximum as int }),
        decreases limit as int - a.count(),
    {
        let ghost used = a.count();
        a = drive(a,Event::Loss,maximum);
        proof {
            let loss = sample(a,Event::Loss);
            assert(edge(maximum)(sample(frames.last().record->Some_0,frames.last().input),loss));
            extend(frames,policy,maximum,loss);
            frames = frames.push(loss);
        }
        if matches!(policy,ReplayContract::ProbeRequired) {
            let safe = ProbeResolution::SafeToReplay;
            a = drive(a,Event::Evidence(safe),maximum);
            proof {
                let grant = sample(a,Event::Evidence(safe));
                assert(edge(maximum)(sample(frames.last().record->Some_0,frames.last().input),grant));
                extend(frames,policy,maximum,grant);
                frames = frames.push(grant);
            }
        }
        a = drive(a,Event::Dispatch,maximum);
        proof {
            let sent = sample(a,Event::Dispatch);
            assert(edge(maximum)(sample(frames.last().record->Some_0,frames.last().input),sent));
            extend(frames,policy,maximum,sent);
            frames = frames.push(sent);
            assert(a.count() == used+1);
        }
    }
    a = drive(a,Event::Response,maximum);
    proof {
        let done = sample(a,Event::Response);
        assert(edge(maximum)(sample(frames.last().record->Some_0,frames.last().input),done));
        extend(frames,policy,maximum,done);
        let idle = sample(a,Event::Idle);
        extend(frames.push(done),policy,maximum,idle);
        extend(frames.push(done).push(idle),policy,maximum,idle);
        let path = frames.push(done).push(idle).push(idle);
        let entry = frames.len()+1;
        let next = rule(policy,maximum);
        let fair = seq![service()];
        assert(!enabled(service())(path[entry as int]));
        assert(lasso::fair_on_loop(service(),path,entry));
        lasso::realize(started(policy),next,fair,path,entry);
        let ex = lasso::unroll(path,entry);
        assert(weak_fairness(fair[0]).satisfied_by(ex));
        assert(steady(policy,maximum).satisfied_by(ex));
        assert forall|i:nat| #[trigger] lift_action(edge(maximum)).satisfied_by(ex.suffix(i)) by {
            assert(lift_action(next).satisfied_by(ex.suffix(i)));
        }
        assert(ex.suffix(0) == ex) by { assert(ex.suffix(0).nat_to_state =~= ex.nat_to_state); }
        assert(steady(policy,maximum).satisfied_by(ex.suffix(0)));
        assert(behavior(policy,maximum).satisfied_by(ex));
        assert(ex.suffix(entry).head().record == Some(a));
    }
}


pub(super) proof fn preserve(policy: ReplayContract, m: u8, s: Ticket, t: Ticket)
    requires pending(policy)(s), edge(m)(s,t),
    ensures pending(policy)(t) || finished()(t),
{
    effect(s,t,m);
}

// No requirement that the worker ever succeeds. The stock policy needs
// service fairness alone. A probe policy also needs an end to revocations.
pub(super) open spec fn rely(policy: ReplayContract) -> TempPred<Ticket> {
    let fair = weak_fairness(service());
    if policy is ProbeRequired { eventually(always(not(lift_action(revocation()))).and(fair)) }
    else { fair }
}

pub(super) proof fn scheduled(policy: ReplayContract, m: u8, ex: Execution<Ticket>)
    requires always(lift_action(edge(m))).satisfied_by(ex), rely(policy).satisfied_by(ex),
    ensures behavior(policy,m).satisfied_by(ex),
{
    if policy is ProbeRequired {
        let tail = always(not(lift_action(revocation()))).and(weak_fairness(service()));
        let k = choose|k:nat| #[trigger] tail.satisfied_by(ex.suffix(k));
        assert forall|i:nat| #[trigger] lift_action(rule(policy,m)).satisfied_by(ex.suffix(k).suffix(i)) by {
            assert(lift_action(edge(m)).satisfied_by(ex.suffix(k+i)));
            assert(not(lift_action(revocation())).satisfied_by(ex.suffix(k).suffix(i)));
        }
        assert(steady(policy,m).satisfied_by(ex.suffix(k)));
    }
}

// Count the observable writes independently of the implementation's
// allowance. The first attempt is not a replay.
spec fn retries(ex: Execution<Ticket>, n: nat) -> nat
    decreases n,
{
    if n == 0 { 0 }
    else { retries(ex,(n-1) as nat) + if ex.suffix(n).head().input is Dispatch { 1nat } else { 0nat } }
}

proof fn budget(ex: Execution<Ticket>, policy: ReplayContract, m: u8, i: nat)
    requires started(policy)(ex.head()), always(lift_action(edge(m))).satisfied_by(ex),
    ensures
        #![verifier::proof_note("Every prefix counts exactly the redispatches and never spends beyond the original budget")]
        retries(ex,i) <= m,
        policy is NeverReplay ==> retries(ex,i) == 0,
        ({
            let t = ex.suffix(i).head();
            &&& pending(policy)(t) || finished()(t)
            &&& t.record matches Some(a) ==> a.count() == retries(ex,i) && a.policy() == policy
                && (armed(a) ==> a.count() < m && !(policy is NeverReplay))
        }),
    decreases i,
{
    if i == 0 {
        assert(call_requires(Attempt::first,(policy,)));
    } else {
        let j = (i-1) as nat;
        budget(ex,policy,m,j);
        let s = ex.suffix(j).head();
        let t = ex.suffix(i).head();
        assert(lift_action(edge(m)).satisfied_by(ex.suffix(j)));
        if pending(policy)(s) { effect(s,t,m); }
    }
}

}
