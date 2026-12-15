//! One response obligation through a worker change. Keep only the finite
//! queue prefix before it. Younger arrivals do not enter this projection.
use crate::compose::{after, project, subtrace, through};
use crate::defs::*;
use crate::fifo::{Refusal, Shift, abandon, release};
use crate::handoff::{Cut, Input, Turn};
use crate::replay::{Attempt, ExecutionKnowledge, ProbeResolution, ReplayContract};
use crate::request::{self, Ticket};
use crate::rollover::{self, Sample};
use crate::rules::{entails_implies_leads_to, leads_to_trans, or_leads_to};
use crate::temporal::progress::descend;
use vstd::prelude::*;

verus! {

struct Epoch {
    worker: u64,
    incumbent: bool,
    policy: ReplayContract,
    maximum: u8,
}

// None is an undispatched frame. Some is an order-preserving recovery entry.
type Prefix = Seq<Option<Attempt>>;

enum Receipt {
    Local,
    Kernel,
    Failure(Refusal<Attempt>),
}

enum Lane {
    Waiting(Prefix),
    Running,
    Outbox(Receipt),
    Delivered(Receipt),
    Withdrawn,
}

enum Work {
    Idle,
    Poll(Shift<Option<Attempt>>),
    Probe(ProbeResolution, Attempt),
    Withdraw,
    Route,
    Local,
    Abandon,
    Restart,
    Write,
}

struct State {
    worker: Sample,
    ticket: Ticket,
    lane: Lane,
    work: Work,
}

spec fn candidate() -> spec_fn(State) -> Sample { |s: State| s.worker }

spec fn invocation() -> spec_fn(State) -> Ticket { |s: State| s.ticket }

spec fn queued(a: Option<Attempt>) -> bool {
    match a {
        None => true,
        Some(x) => request::live()(Ticket { record:a, input:request::Event::Idle })
            && x.state() is OutcomeUnknown,
    }
}

spec fn ordered(q: Prefix) -> bool {
    forall|i:int| 0 <= i < q.len() ==> queued(#[trigger] q[i])
}

spec fn blocked(q: Prefix) -> bool {
    q.len() > 0 && (q[0] matches Some(a) && request::held(a))
}

spec fn waiting(e: Epoch) -> StatePred<State> {
    |s:State| s.lane matches Lane::Waiting(q) && ordered(q)
        && queued(s.ticket.record)
        && (s.ticket.record is Some ==> request::pending(e.policy)(s.ticket))
}

spec fn done() -> StatePred<State> {
    |s:State| s.lane is Delivered || s.lane is Withdrawn
}

spec fn writable() -> StatePred<State> {
    |s:State| s.lane is Outbox || (s.lane is Running && request::finished()(s.ticket))
}

spec fn unlocked(e: Epoch) -> StatePred<State> {
    |s:State| done()(s) || (waiting(e)(s) && rollover::decided()(s.worker))
}

spec fn running(e: Epoch) -> StatePred<State> {
    |s:State| s.lane is Running && request::pending(e.policy)(s.ticket)
}

spec fn routed(e: Epoch) -> StatePred<State> {
    |s:State| done()(s) || writable()(s) || running(e)(s)
}

spec fn refused(e: Epoch, s: State) -> bool {
    !e.incumbent && s.worker.turn is Reject
}

spec fn failure(s: State) -> Receipt {
    if s.ticket.record is None { Receipt::Failure(Refusal::Unavailable) } else { Receipt::Failure(Refusal::Ambiguous(s.ticket.record->Some_0)) }
}

#[verifier::prophetic]
spec fn older(maximum: u8, q: Prefix, input: Work, r: Prefix) -> bool {
    &&& q.len() > 0
    &&& match input {
        Work::Poll(out) => release(q,q[0],r,out),
        Work::Probe(e,b) => q[0] matches Some(a) && request::held(a)
            && request::recover(a,b,Some(e),maximum)
            && r == if b.queue() is None { q.drop_first() } else { q.update(0,Some(b)) },
        _ => false,
    }
}

// At the head the same pending record enters request service. Splitting
// immediately before a redispatch counts it exactly once. The other route is
// a first dispatch, a local answer or a refusal before the transport boundary.
#[verifier::prophetic]
spec fn queue_edge(e: Epoch, s: State, q: Prefix, t: State) -> bool {
    if t.work is Withdraw {
        s.ticket.record is None && t.lane is Withdrawn
    } else if t.work is Idle {
        t.lane == s.lane && t.ticket.record == s.ticket.record
    } else if !rollover::decided()(s.worker) {
        false
    } else if refused(e,s) {
        t.work is Abandon && (t.lane matches Lane::Outbox(Receipt::Failure(reason))
            && call_ensures(abandon::<Attempt>,(s.ticket.record,),reason))
    } else if q.len() > 0 {
        t.lane matches Lane::Waiting(r) && older(e.maximum,q,t.work,r)
            && t.ticket.record == s.ticket.record
    } else {
        match t.work {
            Work::Local => s.ticket.record is None && t.lane == Lane::Outbox(Receipt::Local),
            Work::Route => t.lane is Running && if s.ticket.record is None {
                request::started(e.policy)(t.ticket)
            } else { t.ticket.record == s.ticket.record },
            _ => false,
        }
    }
}

#[verifier::prophetic]
spec fn edge(e: Epoch) -> ActionPred<State> {
    |s:State,t:State| rollover::edge(e.worker,false)(s.worker,t.worker)
        && match s.lane {
            Lane::Waiting(q) => queue_edge(e,s,q,t),
            Lane::Running => request::edge(e.maximum)(s.ticket,t.ticket) && if t.work is Write {
                request::finished()(s.ticket) && t.lane == Lane::Delivered(Receipt::Kernel)
            } else { t.work is Idle && t.lane is Running },
            Lane::Outbox(r) => (t.work is Idle && s.lane == t.lane)
                || (t.work is Write && t.lane == Lane::Delivered(r)),
            Lane::Delivered(_) | Lane::Withdrawn => s.lane == t.lane && t.work is Idle
                && t.ticket.input is Idle && t.ticket.record == s.ticket.record,
        }
}

// Polling a held head is legal, but it cannot substitute for evidence.
// A failed replacement with no incumbent does not wait for any probes.
spec fn service(e: Epoch) -> ActionPred<State> {
    |s:State,t:State| match s.lane {
        Lane::Waiting(q) => rollover::decided()(s.worker) && if refused(e,s) {
            t.work is Abandon
        } else if q.len() == 0 {
            t.work is Route || t.work is Local
        } else if blocked(q) { t.work is Probe } else { t.work is Poll },
        _ => writable()(s) && t.work is Write,
    }
}

spec fn cost(s: State) -> nat {
    match s.lane {
        Lane::Waiting(q) => 2*q.len() + if blocked(q) { 1nat } else { 0nat },
        _ => 0,
    }
}

proof fn remove(q: Prefix)
    requires ordered(q), q.len() > 0,
    ensures ordered(q.drop_first()),
{
    assert forall|i:int| 0 <= i < q.drop_first().len()
        implies queued(#[trigger] q.drop_first()[i]) by { assert(queued(q[i+1])); }
}

proof fn step_older(m: u8, q: Prefix, input: Work, r: Prefix)
    requires ordered(q), older(m,q,input,r),
    ensures
        ordered(r),
        r.len() < q.len() || (blocked(q) && !blocked(r) && r.len() == q.len())
            || (blocked(q) && input is Poll && r == q),
{
    assert(queued(q[0]));
    remove(q);
    if let Work::Probe(e,b) = input {
        let a = q[0]->Some_0;
        request::recover_effect(a,b,Some(e),m);
        if b.queue() is Some {
            assert(request::armed(b));
            assert(queued(Some(b)));
            assert forall|i:int| 0 <= i < r.len() implies queued(#[trigger] r[i]) by {
                if i != 0 { assert(queued(q[i])); }
            }
        }
    }
}

proof fn step(e: Epoch,s: State,t: State)
    requires unlocked(e)(s), !routed(e)(s), edge(e)(s,t),
    ensures routed(e)(t) || (unlocked(e)(t) && cost(t) <= cost(s)
        && (service(e)(s,t) ==> cost(t) < cost(s))),
{
    if let Lane::Waiting(q) = s.lane {
        if let Lane::Waiting(r) = t.lane {
            if !(t.work is Idle) { step_older(e.maximum,q,t.work,r); }
        }
        if t.lane is Running && s.ticket.record is None {
            assert(call_requires(Attempt::first,(e.policy,)));
        }
    }
}

spec fn preparing(e: Epoch) -> StatePred<State> {
    |s:State| waiting(e)(s) && rollover::pending(e.worker)(s.worker)
}

spec fn payable() -> StatePred<State> {
    |s:State| writable()(s) || done()(s)
}

// The only temporal premises are about delivery of inputs. In particular
// neither worker selection nor transport success can be inferred from Rust
// scheduling, and no service is required behind a failed recovery.
spec fn on<T>(view: spec_fn(State) -> T, p: TempPred<T>) -> TempPred<State> {
    TempPred::new(|ex:Execution<State>| p.satisfied_by(project(ex,view)))
}

#[verifier::prophetic]
spec fn epoch(e: Epoch) -> TempPred<State> {
    always(lift_action(edge(e)))
        .and(always(lift_state(owner(e))))
        .and(weak_fairness(service(e)))
        .and(always(lift_state(preparing(e)).implies(
            on(candidate(),weak_fairness(rollover::opportunity())))))
        .and(always(lift_state(running(e)).implies(
            on(invocation(),request::rely(e.policy)))))
}

proof fn release_worker(e: Epoch)
    ensures epoch(e).entails(lift_state(preparing(e)).leads_to(lift_state(unlocked(e)))),
{
    let spec = epoch(e);
    let next = edge(e);
    let owes = preparing(e);
    let contract = rollover::behavior(e.worker,false);
    let view = candidate();
    rollover::succession(e.worker,false);
    assert forall|s: State,t: State| owes(s) && #[trigger] next(s,t)
        implies owes(t) || unlocked(e)(t) by {
        rollover::decrease(e.worker,false,s.worker,t.worker);
    }
    assert forall|ex: Execution<State>,i:nat| spec.satisfied_by(ex) && owes(#[trigger] ex.suffix(i).head())
        implies contract.satisfied_by(project(ex.suffix(i),view)) by {
        let fair = on(view,weak_fairness(rollover::opportunity()));
        assert(lift_state(owes).implies(fair).satisfied_by(ex.suffix(i)));
        subtrace(ex,next,|_:State| true,view,rollover::edge(e.worker,false),i);
    }
    through(spec,next,owes,unlocked(e),view,contract,
        rollover::pending(e.worker),rollover::decided());
}

proof fn enabled_host(e: Epoch, s: State)
    requires writable()(s) || (unlocked(e)(s) && !routed(e)(s)),
    ensures enabled(service(e))(s),
{
    let work = match s.lane {
        Lane::Waiting(q) => if refused(e,s) { Work::Abandon }
            else if q.len() == 0 { Work::Route }
            else if blocked(q) { Work::Probe(ProbeResolution::SafeToReplay,q[0]->Some_0) }
            else { Work::Poll(Shift::Empty) },
        _ => Work::Write,
    };
    assert(service(e)(s, State {work,..s}));
}

proof fn release_prefix(e: Epoch)
    ensures epoch(e).entails(lift_state(unlocked(e)).leads_to(lift_state(routed(e)))),
{
    let p = unlocked(e);
    let goal = routed(e);
    let next = edge(e);
    let input = service(e);
    assert forall|s:State| #[trigger] p(s) && !goal(s) implies enabled(input)(s) by {
        enabled_host(e,s);
    }
    assert forall|s:State,t:State| p(s) && !goal(s) && #[trigger] next(s,t)
        implies goal(t) || (p(t) && cost(t) <= cost(s)
            && (input(s,t) ==> cost(t) < cost(s))) by { step(e,s,t); }
    descend(epoch(e),next,input,p,goal,|s:State| cost(s));
}

proof fn decide(e: Epoch)
    ensures epoch(e).entails(lift_state(routed(e)).leads_to(lift_state(payable()))),
{
    let spec = epoch(e);
    let next = edge(e);
    let owes = running(e);
    let goal = payable();
    let contract = request::behavior(e.policy,e.maximum);
    let view = invocation();
    request::termination(e.policy,e.maximum);
    assert forall|s: State,t: State| owes(s) && #[trigger] next(s,t)
        implies owes(t) || goal(t) by {
        request::preserve(e.policy,e.maximum,s.ticket,t.ticket);
    }
    let scope = |s:State| s.lane is Running || s.lane == Lane::Delivered(Receipt::Kernel);
    assert forall|s: State,t: State| scope(s) && #[trigger] next(s,t)
        implies scope(t) && request::edge(e.maximum)(s.ticket,t.ticket) by {}
    assert forall|ex: Execution<State>,i:nat| spec.satisfied_by(ex) && owes(#[trigger] ex.suffix(i).head())
        implies contract.satisfied_by(project(ex.suffix(i),view)) by {
        let fair = on(view,request::rely(e.policy));
        assert(lift_state(owes).implies(fair).satisfied_by(ex.suffix(i)));
        subtrace(ex,next,scope,view,request::edge(e.maximum),i);
        request::scheduled(e.policy,e.maximum,project(ex.suffix(i),view));
    }
    through(spec,next,owes,goal,view,contract,request::pending(e.policy),request::finished());
    entails_implies_leads_to(spec,lift_state(goal),lift_state(goal));
    or_leads_to(spec,lift_state(owes),lift_state(goal),lift_state(goal));
    assert(lift_state(routed(e)).pred =~= lift_state(owes).or(lift_state(goal)).pred);
}

proof fn publish(e: Epoch)
    ensures epoch(e).entails(lift_state(payable()).leads_to(lift_state(done()))),
{
    let p = payable();
    let goal = done();
    let next = edge(e);
    let input = service(e);
    assert forall|s:State| #[trigger] p(s) && !goal(s) implies enabled(input)(s) by {
        enabled_host(e,s);
    }
    assert forall|s:State,t:State| p(s) && !goal(s) && #[trigger] next(s,t)
        implies goal(t) || (p(t) && !input(s,t)) by {}
    descend(epoch(e),next,input,p,goal,|_:State| 0nat);
}


// Discharge is an observable write or withdrawal, not removal from a map.
spec fn owed(e: Epoch) -> StatePred<State> {
    |s:State| waiting(e)(s) || running(e)(s) || writable()(s)
}

spec fn owner(e: Epoch) -> StatePred<State> {
    |s:State| waiting(e)(s) ==> rollover::pending(e.worker)(s.worker) || rollover::decided()(s.worker)
}

proof fn response(e: Epoch)
    ensures
        #![verifier::proof_note("A selected recovery releases the FIFO and every owed response reaches public delivery or lawful withdrawal")]
        epoch(e).entails(lift_state(owed(e)).leads_to(lift_state(done()))),
{
    let spec = epoch(e);
    let first = lift_state(preparing(e));
    let open = lift_state(unlocked(e));
    let active = lift_state(routed(e));
    let write = lift_state(payable());
    let goal = lift_state(done());
    release_worker(e);
    release_prefix(e);
    decide(e);
    publish(e);
    leads_to_trans(spec,active,write,goal);
    leads_to_trans(spec,open,active,goal);
    leads_to_trans(spec,first,open,goal);
    or_leads_to(spec,first,open,goal);
    or_leads_to(spec,first.or(open),active,goal);
    let stage = first.or(open).or(active);
    assert forall|ex:Execution<State>| #[trigger] spec.satisfied_by(ex) implies
        always(lift_state(owed(e)).implies(eventually(goal))).satisfied_by(ex) by {
        assert(spec.implies(stage.leads_to(goal)).satisfied_by(ex));
        assert forall|i:nat| #[trigger] lift_state(owed(e)).implies(eventually(goal)).satisfied_by(ex.suffix(i)) by {
            assert(lift_state(owner(e)).satisfied_by(ex.suffix(i)));
            assert(stage.implies(eventually(goal)).satisfied_by(ex.suffix(i)));
        }
    }
}

// Before a stable recovery window a fresh loss can replace both the worker
// and the entire prefix in front of this invocation. A retained record has
// to pass the very same loss transition as an in-flight attempt.
#[verifier::prophetic]
spec fn interrupt(e: Epoch, s: State, t: State) -> bool {
    &&& t.work is Restart
    &&& match s.lane {
        Lane::Waiting(_) | Lane::Running => if writable()(s) {
            t.lane == s.lane && t.ticket == s.ticket
        } else if t.lane is Outbox {
            t.lane == Lane::Outbox(failure(s))
        } else {
            t.lane matches Lane::Waiting(q) && ordered(q)
                && if s.ticket.record is None { t.ticket.record is None }
                else {
                    t.ticket.input is Loss && request::edge(e.maximum)(s.ticket,t.ticket)
                        && t.ticket.record is Some && t.ticket.record->Some_0.queue() is Some
                }
        },
        _ => s.lane == t.lane,
    }
}

#[verifier::prophetic]
spec fn change(e: Epoch) -> ActionPred<State> {
    |s:State,t:State| interrupt(e,s,t) || exists|other:Epoch| #[trigger] edge(other)(s,t)
        && other.policy == e.policy && other.maximum == e.maximum
}

proof fn retain(e: Epoch, s: State, t: State)
    requires owed(e)(s), change(e)(s,t),
    ensures owed(e)(t) || done()(t),
{
    if interrupt(e,s,t) {
        if t.lane is Waiting && s.ticket.record is Some {
            request::preserve(e.policy,e.maximum,s.ticket,t.ticket);
        }
    } else {
        let other = choose|x:Epoch| #[trigger] edge(x)(s,t)
            && x.policy == e.policy && x.maximum == e.maximum;
        if s.lane is Running {
            if running(e)(s) { request::preserve(e.policy,e.maximum,s.ticket,t.ticket); }
        } else if s.lane is Waiting {
            if rollover::decided()(s.worker) {
                step(other,s,t);
            } else {
                assert(t.work is Idle || t.work is Withdraw);
            }
        }
    }
}

proof fn recovery(e: Epoch)
    ensures
        #![verifier::proof_note("Arbitrarily many finite setbacks and FIFO rebuilds cannot strand a retained obligation")]
        always(lift_action(change(e))).and(eventually(epoch(e))).entails(
            lift_state(owed(e)).leads_to(lift_state(done()))),
{
    response(e);
    assert forall|s:State,t:State| owed(e)(s) && #[trigger] change(e)(s,t)
        implies owed(e)(t) || done()(t) by { retain(e,s,t); }
    after(change(e),epoch(e),owed(e),done());
}

proof fn once(e: Epoch, ex: Execution<State>, i: nat, j: nat)
    requires
        always(lift_action(change(e))).satisfied_by(ex),
        done()(ex.suffix(i).head()), i < j,
    ensures
        #![verifier::proof_note("After delivery or withdrawal no later edge can write a second response")]
        ex.suffix(i).head().lane == ex.suffix(j).head().lane,
        !(ex.suffix(j).head().work is Write),
    decreases j-i,
{
    let k = (j-1) as nat;
    if k > i { once(e,ex,i,k); }
    let s = ex.suffix(k).head();
    let t = ex.suffix(j).head();
    assert(lift_action(change(e)).satisfied_by(ex.suffix(k)));
    if !interrupt(e,s,t) {
        let other = choose|x:Epoch| #[trigger] edge(x)(s,t)
            && x.policy == e.policy && x.maximum == e.maximum;
    }
}


// A whole-system witness, not just separate witnesses for each component.
// The queue and journal extents are independent and unbounded by the search.
struct Run {
    epoch: Epoch,
    length: usize,
    ahead: nat,
    success: bool,
    first: Attempt,
    answer: Attempt,
}

impl Run {
    spec fn cut(self) -> Cut {
        Cut { worker:self.epoch.worker, length:self.length, pinned:false, in_flight:false, callbacks:0 }
    }

    #[verifier::prophetic]
    spec fn valid(self) -> bool {
        &&& !self.epoch.incumbent
        &&& request::started(self.epoch.policy)(request::sample(self.first,request::Event::Idle))
        &&& request::edge(self.epoch.maximum)(request::sample(self.first,request::Event::Idle),
            request::sample(self.answer,request::Event::Response))
        &&& self.answer.state() is Completed
    }

    spec fn head(self) -> nat {
        if self.success { self.length as nat + 4 + self.ahead } else { 1 }
    }

    spec fn end(self) -> nat { self.head() + if self.success { 3nat } else { 2nat } }

    spec fn at(self, i:nat) -> State {
        let worker = if self.success || i == 0 { rollover::path(self.cut(),i as int) }
            else { Sample {turn:Turn::Reject,
                event: if i == 1 { Some((self.cut(),Input::Expire)) } else { None }} };
        let ready = self.length as nat + 4;
        let n = if self.success && i > ready { (self.head()-i) as nat } else { self.ahead };
        let ticket = if !self.success || i <= self.head() {
            Ticket {record:None, input:request::Event::Idle}
        } else if i == self.head()+1 { request::sample(self.first,request::Event::Idle) }
        else if i == self.head()+2 { request::sample(self.answer,request::Event::Response) }
        else { request::sample(self.answer,request::Event::Idle) };
        let lane = if i <= self.head() { Lane::Waiting(Seq::new(n,|_:int| None)) }
            else if i >= self.end() { Lane::Delivered(if self.success { Receipt::Kernel } else { Receipt::Failure(Refusal::Unavailable) }) }
            else if self.success { Lane::Running }
            else { Lane::Outbox(Receipt::Failure(Refusal::Unavailable)) };
        let work = if i == self.end() { Work::Write }
            else if i == self.head()+1 { if self.success { Work::Route } else { Work::Abandon } }
            else if self.success && ready < i <= self.head() { Work::Poll(Shift::Client(None)) }
            else { Work::Idle };
        State {worker,ticket,lane,work}
    }

    spec fn trace(self) -> Execution<State> {
        Execution { nat_to_state:|i:nat| self.at(i) }
    }
}

proof fn adjacent(run:Run,i:nat)
    requires run.valid(),
    ensures edge(run.epoch)(run.at(i),run.at(i+1)), owner(run.epoch)(run.at(i)),
{
    if run.success {
        rollover::path_edge(run.cut(),i as int);
        if run.length + 4 <= i < run.head() {
            let q: Prefix = Seq::new((run.head()-i) as nat,|_:int| None);
            let r: Prefix = Seq::new((run.head()-i-1) as nat,|_:int| None);
            assert(q.drop_first() =~= r);
        }
    }
}

proof fn idle_tail<T>(ex: Execution<T>, action:ActionPred<T>, end:nat)
    requires forall|i:nat| i >= end ==> !enabled(action)(#[trigger] ex.suffix(i).head()),
    ensures weak_fairness(action).satisfied_by(ex),
{
    let possible = lift_state(enabled(action));
    assert forall|i:nat| !#[trigger] always(possible).satisfied_by(ex.suffix(i)) by {
        assert(!enabled(action)(ex.suffix(i+end).head()));
        assert(!possible.satisfied_by(ex.suffix(i).suffix(end)));
    }
}

proof fn scheduled(run:Run)
    requires run.valid(),
    ensures epoch(run.epoch).satisfied_by(run.trace()),
{
    let ex = run.trace();
    let e = run.epoch;
    let worker = on(candidate(),weak_fairness(rollover::opportunity()));
    let retry = on(invocation(),request::rely(e.policy));
    assert forall|i:nat| #[trigger] lift_action(edge(e)).satisfied_by(ex.suffix(i)) by { adjacent(run,i); }
    assert forall|i:nat| #[trigger] lift_state(owner(e)).satisfied_by(ex.suffix(i)) by { adjacent(run,i); }
    idle_tail(ex,service(e),run.end());
    assert forall|i:nat| #[trigger] lift_state(preparing(e)).implies(worker).satisfied_by(ex.suffix(i)) by {
        let part = project(ex.suffix(i),candidate());
        idle_tail(part,rollover::opportunity(),run.end());
    }
    assert forall|i:nat| #[trigger] lift_state(running(e)).implies(retry).satisfied_by(ex.suffix(i)) by {
        let part = project(ex.suffix(i),invocation());
        idle_tail(part,request::service(),run.end());
        if e.policy is ProbeRequired {
            let tail = part.suffix(run.end());
            idle_tail(tail,request::service(),0);
            assert forall|j:nat| #[trigger] not(lift_action(request::revocation())).satisfied_by(tail.suffix(j)) by {}
            assert(always(not(lift_action(request::revocation()))).and(
                weak_fairness(request::service())).satisfied_by(part.suffix(run.end())));
        }
    }
}

fn realizable(worker:u64, policy:ReplayContract, maximum:u8, length:usize, ahead:usize, success:bool)
    ensures
        #![verifier::proof_note("Both recovery outcomes admit joint runs with the chosen FIFO prefix, journal length and replay policy")]
        ({
            let e = Epoch {worker,incumbent:false,policy,maximum};
            exists|ex:Execution<State>| #[trigger] epoch(e).satisfied_by(ex)
                && preparing(e)(ex.head()) && rollover::selected()(ex.head().worker)
                && ex.head().lane == Lane::Waiting(Seq::new(ahead as nat,|_:int|None))
                && ex.suffix(if success { length as nat + ahead as nat + 7 } else { 3 }).head().lane
                    == Lane::Delivered(if success { Receipt::Kernel } else { Receipt::Failure(Refusal::Unavailable) })
        }),
{
    let first = Attempt::first(policy);
    let answer = request::drive(first,request::Event::Response,maximum);
    proof {
        let e = Epoch {worker,incumbent:false,policy,maximum};
        let run = Run {epoch:e,length,ahead:ahead as nat,success,first,answer};
        assert(request::edge(maximum)(request::sample(first,request::Event::Idle),
            request::sample(answer,request::Event::Response)));
        scheduled(run);
        assert(epoch(e).satisfied_by(run.trace()));
    }
}


spec fn bound() -> StatePred<State> {
    |s:State| s.lane is Running || s.lane is Outbox || s.lane is Delivered
        || (s.lane is Waiting && s.ticket.record is Some)
}

proof fn no_withdrawal(e: Epoch, ex: Execution<State>, i: nat, j: nat)
    requires
        always(lift_action(change(e))).satisfied_by(ex),
        bound()(ex.suffix(i).head()), i <= j,
    ensures
        #![verifier::proof_note("After dispatch even an interrupted invocation can leave service only through a public write")]
        bound()(ex.suffix(j).head()),
        done()(ex.suffix(j).head()) ==> ex.suffix(j).head().lane is Delivered,
    decreases j-i,
{
    if i < j {
        let k = (j-1) as nat;
        no_withdrawal(e,ex,i,k);
        let s = ex.suffix(k).head();
        let t = ex.suffix(j).head();
        assert(lift_action(change(e)).satisfied_by(ex.suffix(k)));
        if !interrupt(e,s,t) {
            let other = choose|x:Epoch| #[trigger] edge(x)(s,t)
                && x.policy == e.policy && x.maximum == e.maximum;
        }
    }
}

// A rejected recovery does not wait on an earlier domain probe. The
// incumbent case is deliberately excluded: rollback reopens its FIFO.
proof fn refusal(e: Epoch, why: Refusal<Attempt>)
    ensures
        #![verifier::proof_note("Refusal without an incumbent reports uncertainty exactly for previously dispatched work, even behind a held probe")]
        epoch(e).entails(lift_state(|s:State| waiting(e)(s) && refused(e,s)
            && failure(s) == Receipt::Failure(why)).leads_to(lift_state(|s:State|
                s.lane == Lane::Delivered(Receipt::Failure(why))
                    || (why is Unavailable && s.lane is Withdrawn)))),
{
    let spec = epoch(e);
    let next = edge(e);
    let input = service(e);
    let p = |s:State| waiting(e)(s) && refused(e,s) && failure(s) == Receipt::Failure(why);
    let pending = |s:State| p(s) || s.lane == Lane::Outbox(Receipt::Failure(why));
    let goal = |s:State| s.lane == Lane::Delivered(Receipt::Failure(why))
        || (why is Unavailable && s.lane is Withdrawn);
    let rank = |s:State| if s.lane is Waiting {1nat} else {0nat};
    assert forall|s:State| #[trigger] pending(s) && !goal(s) implies enabled(input)(s) by {
        enabled_host(e,s);
    }
    assert forall|s:State,t:State| pending(s) && !goal(s) && #[trigger] next(s,t)
        implies goal(t) || (pending(t) && rank(t) <= rank(s)
            && (input(s,t) ==> rank(t) < rank(s))) by {
        assert(call_requires(abandon::<Attempt>,(s.ticket.record,)));
    }
    descend(spec,next,input,pending,goal,rank);
    entails_implies_leads_to(spec,lift_state(p),lift_state(pending));
    leads_to_trans(spec,lift_state(p),lift_state(pending),lift_state(goal));
}

}
