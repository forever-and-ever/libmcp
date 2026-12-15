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
    NotInitialized,
    Pong,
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
                let bootstrap = method is None || method->Some_0@ == "initialize"@ || method->Some_0@ == "ping"@;
                let admitted = live || bootstrap;
                let pong = !catalog && method is Some && method->Some_0@ == "ping"@;
                let eligible = catalog || bootstrap;
                &&& (out is NotInitialized) == !admitted
                &&& (out is Refresh) == (admitted && refresh)
                &&& (out is Pong) == pong
                &&& (out is Queue) == (admitted && !pong && !refresh && (!open || !eligible))
                &&& (out is Catalog) == (admitted && !refresh && open && list)
                &&& (out is Worker) == (admitted && !pong && open && eligible && !list)
                &&& !live && method is Some && method->Some_0@ == "tools/call"@ ==> out is NotInitialized
            },
    ))]
    pub(super) fn route(
        self,
        live: bool,
        active: bool,
        catalog: bool,
        method: Option<&str>,
    ) -> Route {
        let bootstrap = method.is_none() || method == Some("initialize") || method == Some("ping");
        if !live && !bootstrap {
            return Route::NotInitialized;
        }
        if !catalog && method == Some("ping") {
            return Route::Pong;
        }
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
        if !catalog && !bootstrap {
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
