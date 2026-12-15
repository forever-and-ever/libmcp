//! Replay contracts for request surfaces.

#[cfg(not(verus_keep_ghost))]
use schemars::JsonSchema;
#[cfg(not(verus_keep_ghost))]
use serde::{Deserialize, Serialize};
#[cfg(not(verus_keep_ghost))]
use thiserror::Error;
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// What the host knows about one invocation's execution.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Serialize, Deserialize, JsonSchema))]
#[cfg_attr(not(verus_keep_ghost), serde(rename_all = "snake_case"))]
pub enum ExecutionKnowledge {
    /// The invocation definitely has not reached a worker.
    NotDispatched,
    /// The invocation reached a worker and no terminal outcome has arrived.
    InFlight,
    /// One terminal outcome has arrived.
    Completed,
    /// The worker was lost after dispatch, so effects may have happened.
    OutcomeUnknown,
}

impl ExecutionKnowledge {
    /// Applies loss of the active worker without inventing execution evidence.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Loss preserves dispatch and completion knowledge but destroys in-flight certainty")]
            (out is OutcomeUnknown) == (self is InFlight || self is OutcomeUnknown),
            !(self is InFlight) ==> out == self,
    ))]
    pub const fn after_worker_loss(self) -> Self {
        match self {
            Self::InFlight => Self::OutcomeUnknown,
            Self::NotDispatched | Self::Completed | Self::OutcomeUnknown => self,
        }
    }

    /// Applies a dispatch authorized by the recovery decision table.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Only first dispatch or authorized repetition can enter flight")]
            (out is Ok) == ((self is NotDispatched && disposition is FirstDispatch)
                || (self is OutcomeUnknown && disposition is Replay)),
            out is Ok ==> out->Ok_0 is InFlight,
    ))]
    pub fn after_dispatch(
        self,
        disposition: RequestDisposition,
    ) -> Result<Self, ExecutionTransitionError> {
        match (self, disposition) {
            (Self::NotDispatched, RequestDisposition::FirstDispatch)
            | (Self::OutcomeUnknown, RequestDisposition::Replay) => Ok(Self::InFlight),
            _ => Err(ExecutionTransitionError {
                knowledge: self,
                disposition,
            }),
        }
    }

    /// Records one observed terminal worker outcome.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Complete a dispatched invocation once")]
            (out is Ok) == (self is InFlight || self is OutcomeUnknown),
            out is Ok ==> out->Ok_0 is Completed,
    ))]
    pub fn after_terminal_outcome(self) -> Result<Self, ExecutionTransitionError> {
        if matches!(self, Self::InFlight | Self::OutcomeUnknown) {
            Ok(Self::Completed)
        } else {
            Err(ExecutionTransitionError {
                knowledge: self,
                disposition: RequestDisposition::Completed,
            })
        }
    }

    /// Applies a consumer probe that proves the prior attempt completed.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("A probe settles only an uncertain outcome")]
            (out is Ok) == (self is OutcomeUnknown),
            out is Ok ==> out->Ok_0 is Completed,
    ))]
    pub fn after_completed_probe(self) -> Result<Self, ExecutionTransitionError> {
        if matches!(self, Self::OutcomeUnknown) {
            Ok(Self::Completed)
        } else {
            Err(ExecutionTransitionError {
                knowledge: self,
                disposition: RequestDisposition::CompleteFromProbe,
            })
        }
    }
}

/// Replay legality for a request surface.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Serialize, Deserialize, JsonSchema))]
#[cfg_attr(not(verus_keep_ghost), serde(rename_all = "snake_case"))]
pub enum ReplayContract {
    /// Repeated execution converges on the same observable outcome.
    Convergent,
    /// Replay is only legal after a probe or equivalent proof of safety.
    ProbeRequired,
    /// Replay is never allowed automatically.
    NeverReplay,
}

/// Consumer evidence resolving a `ProbeRequired` ambiguous outcome.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Serialize, Deserialize, JsonSchema))]
#[cfg_attr(not(verus_keep_ghost), serde(rename_all = "snake_case"))]
pub enum ProbeResolution {
    /// The prior attempt is known to have completed and must not run again.
    AlreadyCompleted,
    /// Domain evidence proves another dispatch is safe.
    SafeToReplay,
}

/// Replay attempt accounting for one invocation.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Serialize, Deserialize, JsonSchema))]
pub struct ReplayAllowance {
    attempts_used: u8,
    max_attempts: u8,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl ReplayAllowance {
    /// Constructs replay accounting from attempts actually dispatched.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Credit measures the remaining attempts, including excessive usage")]
            out.spent() == attempts_used as int,
            out.credit() == max_attempts as int - attempts_used as int,
    ))]
    pub const fn new(attempts_used: u8, max_attempts: u8) -> Self {
        Self {
            attempts_used,
            max_attempts,
        }
    }

    /// Returns attempts actually dispatched so far.
    pub const fn attempts_used(self) -> u8 {
        self.attempts_used
    }

    /// Returns the configured attempt ceiling.
    pub const fn max_attempts(self) -> u8 {
        self.max_attempts
    }

    /// Returns the next attempt number without consuming it.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("An attempt exists exactly under budget and never wraps")]
            (out is Some) == (self.credit() > 0),
            out is Some ==> (out->Some_0) as int == self.spent() + 1,
    ))]
    pub const fn next_attempt(self) -> Option<u8> {
        match self.attempts_used.checked_add(1) {
            Some(next) if next <= self.max_attempts => Some(next),
            Some(_) | None => None,
        }
    }
}

/// Total request disposition produced by the recovery law.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Serialize, Deserialize, JsonSchema))]
#[cfg_attr(not(verus_keep_ghost), serde(rename_all = "snake_case"))]
pub enum RequestDisposition {
    /// Dispatch a request that definitely never reached a worker.
    FirstDispatch,
    /// Await the terminal result of the active attempt.
    AwaitTerminal,
    /// Preserve an already observed terminal result.
    Completed,
    /// Redispatch an invocation whose prior outcome is unknown.
    Replay,
    /// Keep the invocation held until the consumer supplies probe evidence.
    HoldForProbe,
    /// Complete without redispatch because a probe proved prior completion.
    CompleteFromProbe,
    /// Reject because execution may have happened and replay is forbidden.
    RejectAmbiguousOutcome,
    /// Reject because no replay attempt remains.
    RejectReplayExhausted,
    /// Reject contradictory or irrelevant probe evidence.
    RejectUnexpectedProbeResolution,
}

/// Invalid application of a request disposition to execution knowledge.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Error))]
#[cfg_attr(
    not(verus_keep_ghost),
    error("cannot apply {disposition:?} to invocation in {knowledge:?}")
)]
pub struct ExecutionTransitionError {
    knowledge: ExecutionKnowledge,
    disposition: RequestDisposition,
}

#[cfg(verus_keep_ghost)]
verus! {
impl ReplayAllowance {
    pub closed spec fn spent(self) -> int { self.attempts_used as int }
    pub closed spec fn credit(self) -> int { self.max_attempts as int - self.spent() }
}

/// The authority to repeat is independent of remaining capacity.
pub open spec fn repeatable(contract: ReplayContract, evidence: Option<ProbeResolution>) -> bool {
    (contract is Convergent && evidence is None)
    || (contract is ProbeRequired && evidence == Some(ProbeResolution::SafeToReplay))
}

pub open spec fn disposition(
    k: ExecutionKnowledge, c: ReplayContract, evidence: Option<ProbeResolution>,
    credit: int, decision: RequestDisposition,
) -> bool {
    let unknown = k is OutcomeUnknown;
    let ordinary = evidence is None;
    let probing = unknown && c is ProbeRequired;
    match decision {
        RequestDisposition::FirstDispatch => ordinary && k is NotDispatched,
        RequestDisposition::AwaitTerminal => ordinary && k is InFlight,
        RequestDisposition::Completed => ordinary && k is Completed,
        RequestDisposition::Replay => unknown && repeatable(c, evidence) && credit > 0,
        RequestDisposition::HoldForProbe => probing && ordinary,
        RequestDisposition::CompleteFromProbe =>
            probing && evidence == Some(ProbeResolution::AlreadyCompleted),
        RequestDisposition::RejectAmbiguousOutcome => ordinary && unknown && c is NeverReplay,
        RequestDisposition::RejectReplayExhausted =>
            unknown && repeatable(c, evidence) && credit <= 0,
        RequestDisposition::RejectUnexpectedProbeResolution => !ordinary && !probing,
    }
}
}

/// Computes the request disposition independently of process recovery policy.
#[cfg_attr(verus_keep_ghost, verus_spec(out =>
    ensures
        #![verifier::proof_note("Return exactly the disposition admitted by execution knowledge, evidence and credit")]
        disposition(knowledge, contract, probe_resolution, allowance.credit(), out),
        forall|d: RequestDisposition| #[trigger] disposition(knowledge, contract,
            probe_resolution, allowance.credit(), d) ==> d == out,
))]
pub const fn request_disposition(
    knowledge: ExecutionKnowledge,
    contract: ReplayContract,
    probe_resolution: Option<ProbeResolution>,
    allowance: ReplayAllowance,
) -> RequestDisposition {
    if probe_resolution.is_some()
        && !(matches!(knowledge, ExecutionKnowledge::OutcomeUnknown)
            && matches!(contract, ReplayContract::ProbeRequired))
    {
        return RequestDisposition::RejectUnexpectedProbeResolution;
    }

    match knowledge {
        ExecutionKnowledge::NotDispatched => RequestDisposition::FirstDispatch,
        ExecutionKnowledge::InFlight => RequestDisposition::AwaitTerminal,
        ExecutionKnowledge::Completed => RequestDisposition::Completed,
        ExecutionKnowledge::OutcomeUnknown => match contract {
            ReplayContract::Convergent => replay_or_exhausted(allowance),
            ReplayContract::ProbeRequired => match probe_resolution {
                None => RequestDisposition::HoldForProbe,
                Some(ProbeResolution::AlreadyCompleted) => RequestDisposition::CompleteFromProbe,
                Some(ProbeResolution::SafeToReplay) => replay_or_exhausted(allowance),
            },
            ReplayContract::NeverReplay => RequestDisposition::RejectAmbiguousOutcome,
        },
    }
}

#[cfg_attr(verus_keep_ghost, verus_spec(out =>
    ensures
        #![verifier::proof_note("Capacity can veto an authorized attempt, not grant one")]
        (out is Replay) == (allowance.credit() > 0),
        (out is RejectReplayExhausted) == (allowance.credit() <= 0),
))]
const fn replay_or_exhausted(allowance: ReplayAllowance) -> RequestDisposition {
    if allowance.next_attempt().is_some() {
        RequestDisposition::Replay
    } else {
        RequestDisposition::RejectReplayExhausted
    }
}

/// Every live dispatch belongs to exactly one of these phases. A queued
/// retry retains its credit until the host takes it across the write boundary.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug)]
enum Phase {
    Flying,
    Uncertain,
    Held,
    Armed,
    Settled,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Debug)]
pub(crate) struct Attempt {
    contract: ReplayContract,
    used: u8,
    phase: Phase,
}

#[cfg(verus_keep_ghost)]
verus! {
impl Attempt {
    pub(crate) closed spec fn sound(&self) -> bool {
        &&& self.contract is NeverReplay ==> self.used == 0
        &&& self.phase is Armed ==> !(self.contract is NeverReplay) && self.used < 255
        &&& self.phase is Held ==> self.contract is ProbeRequired
    }

    pub(crate) closed spec fn policy(&self) -> ReplayContract { self.contract }
    pub(crate) closed spec fn count(&self) -> int { self.used as int }
    pub(crate) closed spec fn state(&self) -> ExecutionKnowledge {
        match self.phase {
            Phase::Flying => ExecutionKnowledge::InFlight,
            Phase::Settled => ExecutionKnowledge::Completed,
            _ => ExecutionKnowledge::OutcomeUnknown,
        }
    }
    // These observations discriminate all five phases. In particular a
    // repeated grant/loss cycle returns to the exact same held attempt.
    pub(crate) proof fn extensionality(a: Self, b: Self)
        requires a.count() == b.count(), a.policy() == b.policy(),
            a.state() == b.state(), a.queue() == b.queue(),
        ensures a == b,
    {
    }

    pub(crate) closed spec fn queue(&self) -> Option<RequestDisposition> {
        match self.phase {
            Phase::Armed => Some(RequestDisposition::Replay),
            Phase::Held => Some(RequestDisposition::HoldForProbe),
            _ => None,
        }
    }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Attempt {
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("First dispatch binds the policy without spending replay credit")]
            out.sound(), out.policy() == contract, out.count() == 0,
            out.state() is InFlight, out.queue() is None,
    ))]
    pub(crate) const fn first(contract: ReplayContract) -> Self {
        Self {
            contract,
            used: 0,
            phase: Phase::Flying,
        }
    }

    /// The capsule must come from the host. This checks state, not provenance.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Restore exactly coherent pending states with credit for a reserved replay")]
            (out is Some) == (allowance.credit() >= 0
                && (contract is NeverReplay ==> allowance.spent() == 0)
                && (knowledge is InFlight || knowledge is OutcomeUnknown)
                && (scheduled is Some ==> knowledge is OutcomeUnknown
                    && (scheduled == Some(RequestDisposition::HoldForProbe) && contract is ProbeRequired
                        || scheduled == Some(RequestDisposition::Replay)
                            && !(contract is NeverReplay) && allowance.credit() > 0))),
            out is Some ==> {
                let a = out->Some_0;
                a.sound() && a.state() == knowledge && a.policy() == contract
                    && a.queue() == scheduled && a.count() == allowance.spent()
            },
    ))]
    pub(crate) const fn restore(
        knowledge: ExecutionKnowledge,
        contract: ReplayContract,
        scheduled: Option<RequestDisposition>,
        allowance: ReplayAllowance,
    ) -> Option<Self> {
        let used = allowance.attempts_used;
        if used > allowance.max_attempts
            || (matches!(contract, ReplayContract::NeverReplay) && used != 0)
        {
            return None;
        }
        let phase = match (knowledge, scheduled) {
            (ExecutionKnowledge::InFlight, None) => Phase::Flying,
            (ExecutionKnowledge::OutcomeUnknown, None) => Phase::Uncertain,
            (ExecutionKnowledge::OutcomeUnknown, Some(RequestDisposition::Replay))
                if !matches!(contract, ReplayContract::NeverReplay)
                    && used < allowance.max_attempts =>
            {
                Phase::Armed
            }
            (ExecutionKnowledge::OutcomeUnknown, Some(RequestDisposition::HoldForProbe))
                if matches!(contract, ReplayContract::ProbeRequired) =>
            {
                Phase::Held
            }
            _ => return None,
        };
        Some(Self {
            contract,
            used,
            phase,
        })
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out => ensures out == self.policy()))]
    pub(crate) const fn contract(&self) -> ReplayContract {
        self.contract
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out => ensures out as int == self.count()))]
    pub(crate) const fn used(&self) -> u8 {
        self.used
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out => ensures out == self.state()))]
    pub(crate) const fn knowledge(&self) -> ExecutionKnowledge {
        match self.phase {
            Phase::Flying => ExecutionKnowledge::InFlight,
            Phase::Settled => ExecutionKnowledge::Completed,
            Phase::Held | Phase::Uncertain | Phase::Armed => ExecutionKnowledge::OutcomeUnknown,
        }
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out => ensures out == self.queue()))]
    pub(crate) const fn scheduled(&self) -> Option<RequestDisposition> {
        match self.phase {
            Phase::Armed => Some(RequestDisposition::Replay),
            Phase::Held => Some(RequestDisposition::HoldForProbe),
            Phase::Flying | Phase::Uncertain | Phase::Settled => None,
        }
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        requires old(self).sound(),
        ensures
            #![verifier::proof_note("Only loss or evidence for a held probe may schedule work; neither spends credit")]
            final(self).sound(), final(self).count() == old(self).count(),
            final(self).policy() == old(self).policy(),
            old(self).state() is Completed ==> final(self).state() is Completed,
            if evidence is Some && old(self).queue() != Some(RequestDisposition::HoldForProbe) {
                out is RejectUnexpectedProbeResolution && *final(self) == *old(self)
            } else {
                let k = if old(self).state() is InFlight { ExecutionKnowledge::OutcomeUnknown }
                        else { old(self).state() };
                &&& disposition(k, old(self).policy(), evidence, maximum as int - old(self).count(), out)
                &&& final(self).queue() == if out is Replay || out is HoldForProbe { Some(out) } else { None }
                &&& final(self).state() == if out is CompleteFromProbe { ExecutionKnowledge::Completed } else { k }
                &&& out is Replay ==> old(self).count() < maximum
                    && repeatable(old(self).policy(), evidence)
            },
    ))]
    pub(crate) fn recover(
        &mut self,
        evidence: Option<ProbeResolution>,
        maximum: u8,
    ) -> RequestDisposition {
        if evidence.is_some() && !matches!(self.phase, Phase::Held) {
            return RequestDisposition::RejectUnexpectedProbeResolution;
        }
        let disposition = request_disposition(
            self.knowledge().after_worker_loss(),
            self.contract,
            evidence,
            ReplayAllowance::new(self.used, maximum),
        );
        self.phase = match disposition {
            RequestDisposition::Replay => Phase::Armed,
            RequestDisposition::HoldForProbe => Phase::Held,
            RequestDisposition::CompleteFromProbe | RequestDisposition::Completed => Phase::Settled,
            _ => Phase::Uncertain,
        };
        disposition
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        requires old(self).sound(),
        ensures
            #![verifier::proof_note("Dispatch spends one grant exactly once and cannot repeat single-attempt work")]
            final(self).sound(), final(self).policy() == old(self).policy(),
            out == (old(self).queue() == Some(RequestDisposition::Replay)),
            out ==> !(old(self).policy() is NeverReplay) && final(self).queue() is None
                && final(self).state() is InFlight && final(self).count() == old(self).count() + 1,
            !out ==> *final(self) == *old(self),
    ))]
    pub(crate) fn redispatch(&mut self) -> bool {
        if !matches!(self.phase, Phase::Armed) {
            return false;
        }
        let Some(used) = self.used.checked_add(1) else {
            return false;
        };
        self.used = used;
        self.phase = Phase::Flying;
        true
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        requires old(self).sound(),
        ensures
            #![verifier::proof_note("The first terminal response consumes every outstanding grant")]
            final(self).sound(), final(self).count() == old(self).count(),
            final(self).policy() == old(self).policy(), final(self).queue() is None,
            out == !(old(self).state() is Completed), final(self).state() is Completed,
    ))]
    pub(crate) fn finish(&mut self) -> bool {
        if matches!(self.phase, Phase::Settled) {
            return false;
        }
        self.phase = Phase::Settled;
        true
    }
}
