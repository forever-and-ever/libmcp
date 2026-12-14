# Production proofs

Run `python3 proofs/verify.py` from the workspace root. The ordinary
`python3 check.py` gate includes it. Install [verus-1337](https://github.com/forever-and-ever/verus-1337/blob/de8ca4c3668950dff442bdaf203f70030135b74a/FORK.md#build-and-run)
at [the pinned revision](verus-rev) with its vstd and Z3. Name the launcher
`verus-1337` on PATH. The active Rust compiler must match the fork.
[Foundry](../scripts/check-source) builds that distribution in its Linux source job.
Cargo builds and standalone servers do not require a verifier.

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
  blocks new dispatch while draining or recovering, grants catalog refresh
  its cut and admits restoration only at quiescence.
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

The proof does not cover every caller, asynchronous scheduling, I/O, allocator
failure, process death, or liveness. Keep protocol, reexec and crash tests.
Trust includes the selected compiler, Verus, vstd models, Z3 and the adapters
between their representations.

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
The generated roots supply only module paths and verifier configuration.
