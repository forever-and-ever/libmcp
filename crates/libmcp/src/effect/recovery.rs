//! Public method, declared authority and invocation-specific evidence.
//! Neither a retry budget nor an annotation can replace a missing operation key.
use crate::replay::ReplayContract;
#[cfg(not(verus_keep_ghost))]
use serde::{Deserialize, Serialize};
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// Recovery authority granted after a worker dies with an unknown outcome.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(not(verus_keep_ghost), derive(Deserialize, Serialize))]
#[cfg_attr(not(verus_keep_ghost), serde(rename_all = "snake_case"))]
pub enum EffectRecovery {
    /// An arbitrary failed prefix followed by another attempt is effect-equivalent to one attempt.
    ReplaySafe,
    /// A stable key is enforced by a durable deduplication authority.
    Deduplicated,
    /// Domain evidence must resolve the unknown outcome before another attempt.
    ProbeRequired,
    /// The host may dispatch at most one attempt.
    AtMostOnce,
}

#[cfg(verus_keep_ghost)]
verus! {
pub open spec fn builtin(method:Seq<char>) -> bool {
    method == "initialize"@ || method == "ping"@ || method == "tools/list"@
        || method == "resources/list"@ || method == "resources/templates/list"@
        || method == "resources/read"@ || method == "prompts/list"@
        || method == "prompts/get"@ || method == "completion/complete"@
}

pub open spec fn automatic(policy: Option<EffectRecovery>, keyed: bool) -> bool {
    policy == Some(EffectRecovery::ReplaySafe)
        || (policy == Some(EffectRecovery::Deduplicated) && keyed)
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl EffectRecovery {
    /// Project a fulfilled contract onto the continuity kernel's retry law.
    /// For deduplication the caller must establish the durable key first.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("A fulfilled replay or deduplication contract converges; probes require evidence")]
            (out is Convergent) == automatic(Some(self), true),
            (out is ProbeRequired) == (self is ProbeRequired),
            (out is NeverReplay) == (self is AtMostOnce),
    ))]
    pub const fn replay_contract(self) -> ReplayContract {
        match self {
            Self::ReplaySafe | Self::Deduplicated => ReplayContract::Convergent,
            Self::ProbeRequired => ReplayContract::ProbeRequired,
            Self::AtMostOnce => ReplayContract::NeverReplay,
        }
    }

    /// Classify a request for a host without a domain probe. Supply the
    /// selected tool's contract and whether this call carries its durable key.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Only builtins, replay-safe tools and durably keyed calls receive automatic repetition")]
            !(out is ProbeRequired),
            crate::replay::repeatable(out, None) == (builtin(method@)
                || (method@ == "tools/call"@ && automatic(tool, keyed))),
    ))]
    pub fn supervised(method: &str, tool: Option<Self>, keyed: bool) -> ReplayContract {
        if method == "initialize"
            || method == "ping"
            || method == "tools/list"
            || method == "resources/list"
            || method == "resources/templates/list"
            || method == "resources/read"
            || method == "prompts/list"
            || method == "prompts/get"
            || method == "completion/complete"
        {
            return ReplayContract::Convergent;
        }
        if method == "tools/call" {
            match tool {
                Some(Self::ReplaySafe) => return ReplayContract::Convergent,
                Some(Self::Deduplicated) if keyed => return ReplayContract::Convergent,
                _ => {}
            }
        }
        ReplayContract::NeverReplay
    }

    /// Revalidate the original authority against the receiving catalog.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("An accepted call can move only under the same contract and unchanged replay evidence")]
            out == (same_contract && automatic(Some(self), stable_key)),
    ))]
    pub(crate) const fn migrates(self, same_contract: bool, stable_key: bool) -> bool {
        same_contract
            && match self {
                Self::ReplaySafe => true,
                Self::Deduplicated => stable_key,
                Self::ProbeRequired | Self::AtMostOnce => false,
            }
    }
}
