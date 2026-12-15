//! Track a particular worker event already accepted by the host FIFO.
//! Arrivals behind it do not add predecessors. A worker writing a long
//! response need not read another command until the host takes that event.
use crate::defs::*;
use crate::pressure;
use crate::temporal::{lasso, progress::descend};
use vstd::prelude::*;

verus! {

enum Input {
    Idle,
    Public { writes: usize },
    Worker,
    Maintenance,
}

struct Inbox {
    remaining: nat, // includes the selected event
    free: usize,    // command slots before the next handler
    queued: usize,  // potential writes from the existing backlog
    stalled: bool,
    input: Input,
}

spec fn waiting() -> StatePred<Inbox> {
    |s:Inbox| s.remaining > 0 && !s.stalled && s.queued <= s.free
}

spec fn taken() -> StatePred<Inbox> {
    |s:Inbox| s.remaining == 0
}

spec fn poll() -> ActionPred<Inbox> {
    |s:Inbox,t:Inbox| s.remaining > 0 && !s.stalled && t.input is Worker
}

// A handler may flush any amount of retained work and spend at most two
// additional commands. Consider even a blocking sender: could it ever wait?
// Only public admission is gated. Timers and worker IO are independent inputs.
#[verifier::prophetic]
spec fn edge(gated: bool) -> ActionPred<Inbox> {
    |s:Inbox,t:Inbox| match t.input {
        Input::Idle => t.free == s.free && t.queued == s.queued &&
            t.stalled == s.stalled && t.remaining == s.remaining,
        Input::Public { writes } => {
            &&& !s.stalled
            &&& t.remaining == s.remaining
            &&& t.queued + writes <= s.queued + 2
            &&& gated ==> exists|cap:usize,n:usize|
                #[trigger] call_ensures(pressure::window,(s.queued,cap),Some(n)) && n <= s.free
            &&& t.stalled == (writes > s.free)
            &&& writes <= s.free ==> t.free >= s.free - writes
        },
        // Dequeues, retirement and replenishment outside public intake never
        // wait on the command channel. They keep existing obligations funded.
        Input::Worker | Input::Maintenance => {
            &&& !s.stalled && !t.stalled && t.free >= t.queued
            &&& if t.input is Worker { s.remaining == t.remaining+1 }
                else { s.remaining == t.remaining }
        },
    }
}

proof fn funded(s: Inbox,t: Inbox)
    requires waiting()(s), edge(true)(s,t), t.input is Public,
    ensures
        #![verifier::proof_note("Every command in an admitted client burst fits, even with a simultaneous queue flush")]
        t.free >= t.queued, !t.stalled,
        forall|i:int| 0 <= i < t.input->Public_writes ==>
            #[trigger] call_ensures(pressure::permits,((s.free-i) as usize,t.queued),true),
{
    let (cap,n) = choose|cap:usize,n:usize|
        #[trigger] call_ensures(pressure::window,(s.queued,cap),Some(n)) && n <= s.free;
    assert(call_requires(pressure::window,(s.queued,cap)));
    assert(n == s.queued + 2);
    assert forall|i:int| 0 <= i < t.input->Public_writes implies
        #[trigger] call_ensures(pressure::permits,((s.free-i) as usize,t.queued),true) by {
        assert(call_requires(pressure::permits,((s.free-i) as usize,t.queued)));
    }
}

proof fn delivery()
    ensures
        #![verifier::proof_note("Under fair polling every enqueued worker event is consumed despite arbitrary public traffic")]
        always(lift_action(edge(true))).and(weak_fairness(poll())).entails(
            lift_state(waiting()).leads_to(lift_state(taken()))),
{
    let next = edge(true);
    let spec = always(lift_action(next)).and(weak_fairness(poll()));
    assert forall|s:Inbox| #[trigger] waiting()(s) implies enabled(poll())(s) by {
        assert(poll()(s,Inbox{input:Input::Worker,..s}));
    }
    assert forall|s:Inbox,t:Inbox| waiting()(s) && #[trigger] next(s,t)
        implies taken()(t) || (waiting()(t) && t.remaining <= s.remaining
            && (poll()(s,t) ==> t.remaining < s.remaining)) by {
        if t.input is Public { funded(s,t); }
    }
    descend(spec,next,poll(),waiting(),taken(),|s:Inbox| s.remaining);
}

// A single uncharged notification suffices at a full mailbox. The worker
// cannot release space while blocked on output; the actor cannot poll it.
proof fn cycle()
    ensures
        #![verifier::proof_note("A blocking unguarded send can disable the worker branch forever without violating weak fairness")]
        exists|ex:Execution<Inbox>| #[trigger] lasso::violates(
            waiting(),edge(false),waiting(),taken(),seq![poll()],ex)
            && forall|j:nat| !taken()(#[trigger] ex.suffix(j).head()),
{
    let full = Inbox { remaining:1,free:0,queued:0,stalled:false,input:Input::Idle };
    let stuck = Inbox { stalled:true,input:Input::Public{writes:1},..full };
    let idle = Inbox { input:Input::Idle,..stuck };
    let frames = seq![full,stuck,idle,idle];
    let next = edge(false);
    assert forall|i:int| 0 <= i < frames.len()-1 implies
        #[trigger] next(frames[i],frames[i+1]) by { assert(i==0 || i==1 || i==2); }
    assert(!enabled(poll())(frames[2]));
    assert(lasso::fair_on_loop(poll(),frames,2));
    lasso::certify(waiting(),next,waiting(),taken(),seq![poll()],frames,2,0);
}

}
