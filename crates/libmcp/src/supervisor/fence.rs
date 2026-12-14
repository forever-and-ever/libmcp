//! A catalog refresh fixes the cut between two serving intervals.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RolloverPhase {
    None,
    AwaitingCatalogRefresh,
    Draining,
    Recovering,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) enum Route {
    Worker,
    Catalog,
    Queue,
    Refresh,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl RolloverPhase {
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("An equal catalog or outstanding refresh fences immediately; only a changed catalog can wait")]
            (out is Draining) == (same || refresh),
            (out is AwaitingCatalogRefresh) == (!same && !refresh),
    ))]
    pub(super) const fn fence(same: bool, refresh: bool) -> Self {
        if same || refresh {
            Self::Draining
        } else {
            Self::AwaitingCatalogRefresh
        }
    }

    // None denotes an ordinary notification. Callback responses, cancellation
    // and the initialized handshake belong to an existing exchange.
    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("Only a serving incumbent admits work; discovery precedes tool dispatch and list refresh establishes a fence")]
            {
                let list = catalog && method is Some && method->Some_0@ == "tools/list"@;
                let refresh = list && self is AwaitingCatalogRefresh;
                let open = active && (self is None || self is AwaitingCatalogRefresh);
                let eligible = catalog || method is None || method->Some_0@ == "initialize"@;
                &&& (out is Refresh) == refresh
                &&& (out is Queue) == (!refresh && (!open || !eligible))
                &&& (out is Catalog) == (!refresh && open && list)
                &&& (out is Worker) == (open && eligible && !list)
            },
    ))]
    pub(super) fn route(self, active: bool, catalog: bool, method: Option<&str>) -> Route {
        let list = catalog && method == Some("tools/list");
        if list && matches!(self, Self::AwaitingCatalogRefresh) {
            return Route::Refresh;
        }
        if !active || matches!(self, Self::Draining | Self::Recovering) {
            return Route::Queue;
        }
        if list {
            return Route::Catalog;
        }
        if !catalog && method.is_some() && method != Some("initialize") {
            return Route::Queue;
        }
        Route::Worker
    }

    #[cfg_attr(verus_keep_ghost, verus_spec(out =>
        ensures
            #![verifier::proof_note("The journal freezes only at a quiescent fence before the first restore write")]
            out == (self is Draining && ready && !in_flight && callbacks == 0),
    ))]
    pub(super) const fn freezes(self, ready: bool, in_flight: bool, callbacks: usize) -> bool {
        matches!(self, Self::Draining) && ready && !in_flight && callbacks == 0
    }
}
