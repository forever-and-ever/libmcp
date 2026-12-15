# Production proofs

Run `python3 proofs/verify.py` from the workspace root. The ordinary
`python3 check.py` gate includes it. Install [verus-1337](https://github.com/forever-and-ever/verus-1337/blob/de8ca4c3668950dff442bdaf203f70030135b74a/FORK.md#build-and-run)
at [the pinned revision](verus-rev) with its vstd and Z3. Name the launcher
`verus-1337` on PATH. The active Rust compiler must match the fork.
[Foundry](../scripts/check-source) builds that distribution in its Linux source job.
Fetch the isolated proof dependency once per lock change:

```bash
cargo fetch --locked --manifest-path proofs/time/Cargo.toml
python3 proofs/verify.py
```

The gate then resolves the temporal package offline. Ordinary Cargo builds
and standalone servers need neither a verifier nor this package.

## What composes

[History](history.rs) lifts one-step simulation over a labelled relation to any
finite prefix. A producer can establish a consumer's premise on the shared
events. Equal abstract states stay equal under any common continuation. See
[the abstract machine](../formal_semantics.md) for the observers and progress
assumptions. The following proofs cover parts of that machine.

- [Authority](../crates/libmcp/src/effect/recovery.rs). The generic host
  permits automatic repetition only for built-in observations, replay-safe
  tools or deduplicated calls with a key. A call can cross a worker boundary
  only under an unchanged law with its evidence intact. Adapters decode
  contracts and check key identity; durable deduplication is a business law.
- [Attempts](../crates/libmcp/src/replay.rs). First dispatch and trusted snapshot
  restoration establish the representation invariant. Loss, probe resolution,
  redispatch and completion preserve it. Scheduling spends nothing; consuming a
  grant spends it once. Completion retires the grant. No single-attempt request
  can be armed. The caller supplies the immutable classification, replay ceiling
  and probe result for the right invocation and attempt. Capsule validation
  cannot authenticate a past probe.
- [Backlog](../crates/libmcp/src/host/backlog.rs). Admission agrees with adding
  both queues and one frame in unbounded integers. Translation checks compare
  both erasures with optimized MIR for this function only.
- [Journal](../crates/libmcp/src/journal/compaction.rs). Publication on original
  frame indices implements compaction. Admission counts normalized bytes and
  frames, skips precisely the retired slot and rejects duplicate replacements.
  A decoder or capacity failure leaves the input intact. Given successful
  rebases for every retained frame that needed one, all frames meet the loader
  premise. For each observable field, the adapter
  must identify its writes and show that a rebase or omission cannot change an
  unrelated field. Under those premises the compacted journal has the same
  last writes as the successful history, including under later updates. This
  does not prove JSON normalization, measured lengths, slot selection, or loader availability.
- [Routing](../crates/libmcp/src/supervisor/port.rs). Only the owning pipe and
  matching key can release a private reservation. A callback can be forwarded
  once; only an owner flush discharges it. The [fence](../crates/libmcp/src/supervisor/fence.rs)
  rejects pre-handshake business requests instead of queueing them,
  blocks new business dispatch while draining or recovering, grants catalog
  refresh its cut and admits restoration only at quiescence.
- [Activation](../crates/libmcp/src/supervisor/restore.rs). A cursor accepts
  one successful acknowledgement at a time for its worker. A host-local clock
  allocates fresh, nonzero identities and refuses exhaustion. Preparation
  requires approval receipts for the entire journal. Authorization
  requires the same worker, complete extent, migratable state and no incumbent
  dispatches or callbacks. The supervisor must keep the journal frozen, attach
  the actual worker identity, check the pending set and report outstanding work.
- [Paging](../crates/libmcp/src/paging.rs). Each continuation advances to the
  first omitted row, even when the page size changes. Concatenating any such
  chain reconstructs the corresponding prefix. Under a second, additive bound
  the first refused charge rules out every longer prefix. Snapshot identity,
  cursor encoding and actual charges are caller obligations.

## Temporal proofs

The temporal library imports Verus-TLA definitions and rules into the same
untrusted Verus root as the production modules. The [explorer](time/explore.rs)
uses ordinary Rust, not a translated model. Its isolated [Cargo lock](time/Cargo.lock)
selects the same [verus-1337 temporal package](https://github.com/forever-and-ever/verus-1337/tree/dbb1599a3c666d6193cb132b9bdd71aee904a67b/temporal)
for proof and search. This is a library pin, independent of the compiler pin.
No second hand-maintained TLA+ machine is involved.

Read [the obligations and environmental premises](../formal_semantics.md#liveness)
from the outside in:

- [Service](time/service.rs) follows one invocation through a worker decision,
  a finite FIFO prefix, the request kernel and one public write or lawful
  withdrawal. [Composition](time/compose.rs) transports progress along an
  observation map and across finite interference. A failed recovery without
  an incumbent discharges the queue even behind a held probe.
- [Rollover](time/rollover.rs) uses the actual
  [candidate transition](../crates/libmcp/src/supervisor/handoff.rs).
  Fair delivery forces a decision. A timely compatible handoff forces
  activation. Safety separately requires the history of acknowledgements.
- [Request](time/request.rs) uses the contracts of the mutable attempt,
  including both ends of the same borrow. [FIFO](../crates/libmcp/src/host/fifo.rs)
  relates the concrete deque to the classified prefix ahead of a request.
- [Duplex](time/duplex.rs) checks how [command credits](../crates/libmcp/src/supervisor/pressure.rs)
  interact with the event queue. The [pipe test](../crates/libmcp-testkit/tests/rollout.rs)
  exercises concurrent notification streams, where request counts do not
  bound traffic.

The Verus proofs quantify over executions, with witnesses for both outcomes,
every journal extent and every replay budget. Lasso certificates check a
finite prefix and a repeating cycle against the transition and fairness
laws. They show why missing deadlines, unserviced inputs, revoked grants
and circular backpressure matter. The separate Rust search checks a finite
alphabet at lengths 0 through 32. It compares concrete states at merges,
rejects cutoffs, requires a path to activation and replays adverse cycles.
A clean search is **not** an unbounded proof.

The trigger for a temporal claim is an observed transition, not arbitrary
Tokio code. The adapter still owes faithful event labels, worker and request
identity, a stable journal during restore, correct wakeups and ordering,
the stated message budgets and the actual output operation. The proofs do
not verify all callers, the scheduler, process lifecycle, framing, allocator
or transport. Keep protocol, reexec and crash tests. Trust includes the
compiler, Verus, vstd models, Z3 and these representation boundaries.

## Adding an obligation

Register each production module and its labelled obligations in
[proofs.toml](../proofs.toml). Use `translate` for modules that can also
compile in isolation without ghost configuration and fit the fork's MIR
fragment. The gate checks whole-root success, exact labelled targets, verifier
depfiles and inclusion in a locked all-feature Cargo check. File inclusion does
not establish reachability. Challenge the property with a bad edit that fails
its postcondition. Changing the formula while keeping its label needs review.

A consumer invokes this gate from its own root using the libmcp checkout
resolved by its Cargo lock. Its manifest names its own production targets. To import a
kernel, name its owner's target and the locked Git package:

```toml
[compaction]
dependency = "libmcp"
```

The gate takes the source and obligations together from the owner's
`proofs.toml`, never a caller's copy of the proof or a sibling checkout.
Other shared packages keep that manifest beside their package's `Cargo.toml`.
Imports are direct: list each required module explicitly.
Only libmcp's own gate imports the temporal workspace. The generated roots
supply module paths, the library's required reexports and verifier configuration.
