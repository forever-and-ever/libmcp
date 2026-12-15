# libmcp Spec

## Status

This chapter of the [semantics](../semantics.md) states the product contract
for `libmcp` `3.0.0`. Every
library-owned `MUST` is a release gate backed by executable conformance
evidence; consumer-owned `MUST` statements define the boundary the library
cannot cross without domain or transport knowledge.

`libmcp` is the reusable operational spine for hardened MCP servers. It is not
an application framework, a domain schema repository, or a mandate that every
MCP use one transport topology.

The key words `MUST`, `MUST NOT`, `SHOULD`, `SHOULD NOT`, and `MAY` distinguish
four kinds of statement:

- a library safety guarantee is a `MUST` in a library-owned contract section,
  enforced by implementation and conformance tests
- a provided mechanism is library machinery whose correct composition may
  still be a consumer obligation
- a consumer obligation is a `MUST` in the Consumer Obligations section for
  work the library cannot perform without domain or transport knowledge
- doctrine is a `SHOULD`: the preferred model-facing posture, not a safety
  claim unless a specific helper enforces it

## Purpose

Several MCPs share the same operational posture:

- stable public host
- disposable worker
- explicit replay contracts
- blue/green rollout and coordinated hot reinstall
- health and telemetry as first-class operational surfaces
- recovery tests for process churn and replay safety
- model-facing porcelain output instead of backend dumps

This library exists to make that posture reusable, exact, and versioned.

## Scope

`libmcp` contains two related planes.

The continuity plane owns shared vocabulary and mechanisms for:

- request identity and JSON-RPC frame handling
- a generic stable-stdio supervisor over disposable full-MCP workers
- public-session continuity across worker churn
- execution knowledge and replay contracts
- private effect contracts extracted from `tools/list`
- typed operational faults and recovery decisions
- readiness-gated business-generation rollover
- health and telemetry base schemas
- append-only event telemetry
- recovery conformance tests

The presentation plane owns shared vocabulary and mechanisms for:

- render and detail selection
- explicit model-facing projections
- deterministic complete porcelain rendering of bounded, tool-selected content
- safe input normalization
- projection doctrine tests

The repository also owns the canonical `$mcp-bootstrap` skill.

`libmcp` does not own:

- domain tools or domain schemas
- backend-specific request routing
- domain-specific probes for uncertain side effects
- eager building and release publication
- long-term telemetry retention policy
- crash-consistent session persistence
- an obligation that every tool batch or support preview modes

## Continuity Boundary

The stable host owns the public MCP transport and public session. A disposable
worker owns fragile runtime dependencies and tool execution.

The generic supervisor owns public stdio and talks to an ordinary full MCP
server over private stdio. The business executable remains directly runnable;
managed execution is an adapter around the same binary. If standalone
execution needs crash isolation, the public command can call
`SupervisorConfig::standalone` with a distinct worker argument vector.
That supervisor follows atomic replacements of its own executable. On Linux
it starts recovery from the leased descriptor even if the path now names an
unusable successor. Other platforms require the accepted image to remain
available at launch. The installer owns state compatibility without a manifest.

Before the public initialization handshake completes, business requests
receive `-32002`. They cannot acquire execution authority by waiting in the
recovery queue. The host answers `ping` locally before catalog discovery.

Continuity means survival of business-worker replacement and release rollover.
It does not mean survival of host crashes, machine loss, or public transport
loss. Kernel snapshots and host-handoff primitives are reusable mechanisms,
not an automatic crash-persistence claim.

## Optional Release Plane

Release management is an adapter around a standalone MCP executable, never a
prerequisite of that executable. A consumer with no managed-release environment
MUST retain its direct invocation contract and MUST NOT require a registry,
daemon, channel, or release manifest.

A managed release is immutable and carries one release identity, executable
digest, source and toolchain provenance, default argument vector, and explicit
state compatibility contract. A mutable channel selects exactly one immutable
manifest through atomic file replacement. Selection MUST NOT expose a partially
written manifest or executable.

The supervisor initializes a candidate privately and refines its tool catalog
before changing authority. A same-catalog candidate establishes a dispatch
fence immediately. A changed catalog first emits
`notifications/tools/list_changed`; the client's next `tools/list` request or
expiry of a finite grace establishes the fence. Work accepted after the fence
remains queued for the candidate. Work dispatched before it remains owned by
the incumbent until a terminal response or worker loss. Activation occurs only
after incumbent work drains and migratable session state is restored. Candidate
failure before activation leaves the incumbent authoritative. Client failure
to refresh cannot retain an obsolete generation indefinitely.

The drain itself is bounded. If incumbent invocations or callback replies
remain outstanding at its deadline, the host rejects the **successor** at
stage `drain` and reopens dispatch to the incumbent. It retries that release
when the incumbent is idle. Expiry is not cancellation or replay authority.
A client may withdraw an undispatched queued request. Once dispatched, the
worker owns its outcome, even after a cancellation notification.

Resolution of a handoff is not a guarantee of promotion. A selected
candidate needs a timely handshake, a quiet drain and successful restore.
The host may suppress a rejected generation; eventual replies alone do
not imply a later selection. See the [progress laws](../semantics.md#liveness).

If the incumbent is lost, the first recovery attempt may retain work in the
bounded queue. If recovery fails, the supervisor terminates that work rather
than keeping clients behind a broken session journal. A dispatched request
whose outcome is unknown gets `-32094`. A request never dispatched, including
a catalog refresh, gets `-32093`. Until activation, new requests also get
`-32093`: reconnect for a fresh session or wait for the supervisor to restore
the original state. No refused request runs after recovery.

Stateful releases declare the epochs they can read and the single epoch they
write. Promotion is lawful only when the successor reads the incumbent's write
epoch; rollback applies the same rule in reverse. A process switch does not
make an irreversible state migration rollback-safe.

The following concepts are distinct:

- the **public session** spans one public transport association and its
  initialization state, surviving worker replacement and coordinated host
  reexec
- a **host process epoch** is one operating-system host process lifetime
- a **worker generation** identifies one worker incarnation within the public
  session
- the **worker handshake phase** records whether that generation has been
  initialized independently of public-session initialization
- an **invocation** is one routed public request together with its immutable
  identity, payload, and replay contract

## Execution Knowledge

Replay safety depends on what the host knows about execution as well as on the
invocation's replay contract.

For recovery purposes, an invocation occupies exactly one execution state:

- `NotDispatched`: it has definitely not reached a worker
- `InFlight`: it was dispatched and no terminal outcome has been observed
- `Completed`: one terminal outcome has been observed
- `OutcomeUnknown`: worker loss or an equivalent fault occurred after dispatch,
  so effects may have happened although no terminal outcome was observed

The first dispatch from `NotDispatched` is not a replay. A replay is a dispatch
after `OutcomeUnknown`. Scheduling or queueing a replay does not consume a
replay attempt; actual redispatch does.

## Replay Contracts

Every routed public request invocation MUST receive an explicit replay contract
before first worker dispatch. The contract belongs to the invocation after
routing, not merely to the coarse JSON-RPC method: tool arguments or recovered
domain state may affect replay legality.

The business vocabulary is deliberately small:

- `ReplaySafe`: another attempt is effect-equivalent to one complete attempt
- `Deduplicated(k)`: a durable effect authority admits one commit for stable key
  `k`
- `ProbeRequired(q)`: domain evidence must report complete, safe to retry, or
  still unknown
- `AtMostOnce`: the host may dispatch one attempt; unknown outcome returns an
  explicit ambiguity error

The kernel projects `ReplaySafe` and `Deduplicated` to `Convergent`,
`ProbeRequired` to `ProbeRequired`, and `AtMostOnce` to `NeverReplay`.
The generic supervisor conservatively treats `ProbeRequired` as `AtMostOnce`
until supplied with a domain probe adapter; it never wedges the public queue on
an uncallable proof obligation.

Effect recovery is orthogonal to rollover state:

- `Stateless`
- `Journaled(key)`, for successful replay-safe session transitions compacted by
  a constant key or scalar request JSON Pointer and restored before activation
- `Checkpointed(version)`, conservatively generation-pinned by the generic
  supervisor until a checkpoint adapter exists
- `GenerationPinned`

Reserved `_meta["io.libmcp/effect"]` carries these contracts. The supervisor
removes it from the public catalog. Legacy annotations remain a conservative
compatibility source; absent evidence, a tool is `AtMostOnce`. A malformed
reserved contract invalidates the catalog rather than granting a fallback.

The supervisor checks pending retries and the complete journal against the
receiving worker's private contracts before any restoration write. Matching
public tool lists do not establish this. A deduplicated call needs a string or
numeric operation key. A session transition whose key is missing, changes
under normalization, or depends on the rewritten RPC ID pins the session.

For a journaled selector with one shared scope, a parent sets
`LIBMCP_SELECTION_RECEIPTS=1` on its private worker. A successful result may
carry `_meta["io.libmcp/selection"]`: the canonical `slot`, shared argument
`field`, resolved `scope` and alternate selector argument names (`aliases`).
The journal key names the slot argument at `/params/arguments/<name>`. A
receipt contains no command, credentials or environment. The public host strips
it before returning the result.

Each successful selection updates the shared scope of that tool's retained
slots and moves the selected slot to the end. Failed calls change nothing.
The journal admits at most 32 frames and 1 MiB in total, atomically. Recovery
replays ordinary requests in order, before admitting new work. A host with its own
startup protocol can use a separate `Serial` to identify each incarnation
and `supervisor::Restore` to consume successful acknowledgements. It must freeze
the journal for the cursor's lifetime and correlate every private request ID.

Catalog clients that request `_meta["io.libmcp/worker"] = true` receive the
serving generation, its version, and any rejected successor's generation and
failure stage. Subscribers receive a list-change notification even when the
public tools are identical. A successful journal transition permits a retry
after a restore refusal, not after incompatible state or a launch failure.

A worker restart never authorizes request replay. A retry or recovery directive
never overrides the replay contract. The library need not know how a
domain-specific probe obtains evidence, but the kernel MUST require an explicit
consumer decision before a `ProbeRequired` invocation leaves its held state.

For a held `initialize`, `AlreadyCompleted` alone cannot establish whether the
handshake succeeded. `resolve_probe` MUST reject that marker without consuming
the request. Supply the actual success or error to `complete_response`.
Refused admission and terminal failure release the initialization seed.

Notifications and initialization traffic require explicit protocol-specific
handling; absence of a public request ID is not evidence that replay is safe.

## Recovery Decisions

Process recovery and request disposition are orthogonal decisions.

Process policy decides whether to continue, restart a worker, roll forward, or
abort the host. Request policy independently decides whether to first-dispatch,
replay, hold for a probe, fail with ambiguous outcome, or complete.

An implementation MAY encode these decisions together for convenience, but it
MUST preserve their independence and MUST NOT let a process action confer
request replay authority.

Faults describe operational evidence. Recovery policy combines that evidence
with execution knowledge, replay contract, current phase, and remaining budget.
The baseline fault taxonomy distinguishes at least:

- transport failure
- process failure
- protocol failure
- timeout
- downstream response failure
- resource exhaustion
- replay exhaustion
- rollout disruption
- ambiguous execution outcome
- invariant breach

Every fault MUST carry its worker generation, broad class, stable machine code,
and human diagnostic detail. A recovery hint MAY be present, but it is advisory
and remains subordinate to replay safety. Consumers own model-facing shaping.

## Kernel Laws

The continuity kernel MUST satisfy these laws:

### No Unauthorized Replay

The kernel MUST NOT redispatch an `OutcomeUnknown` invocation unless its replay
contract and any required consumer evidence authorize redispatch.

### Single Terminal Outcome

One invocation MUST produce at most one terminal public response. Reuse of an
outstanding public request ID MUST be rejected as a protocol or invariant fault
rather than overwrite existing state; an ID MAY identify a new invocation only
after its prior invocation is terminal.

### Identity Preservation

The public request ID, method, payload, replay contract, ordering sequence, and
telemetry identity of an invocation MUST describe the same immutable request.
Representations that can diverge MUST be rejected before dispatch or restore.

### Ordered Recovery

Replay-authorized invocations MUST retain their original dispatch order.
Frames accepted while recovery is in progress MUST follow the recovered work
unless a consumer declares and tests a stricter protocol-specific ordering
rule.

### Bounded Recovery

Queued frames, pending invocations, and replay attempts MUST have explicit
limits. Capacity exhaustion MUST deterministically reject work without silently
dropping or overwriting another invocation.

### Atomic Restoration

Snapshot restoration MUST either produce one fully validated kernel state or
fail without partially hydrating live state.

### Public-Session Isolation

Worker churn MUST NOT mutate public initialization state except through defined
public-session transitions. Each worker generation performs its own handshake
without pretending that the public client sent notifications it has not sent.

### Duplex Progress

The host must be able to consume worker output and process deadlines while
public input is backpressured. Counting pending requests does not bound
notifications. The stdio supervisor waits for command capacity only on
the public intake branch, reserving room to flush older queued work.

## Kernel Mechanisms

The reusable kernel provides mechanisms for:

- initialize and initialized seed capture
- pending invocation journaling
- execution-state and replay-attempt accounting
- bounded recovery queue surgery
- deterministic recovery decisions
- serialized snapshot and restore for coordinated host reexec
- supervised full-MCP worker launch, handshake, catalog refinement, drain,
  activation, recovery, and replay

The kernel remains transport-adjacent. `run_supervised` is its canonical stdio
refinement; custom transports may compose the kernel directly.

## Reexec Snapshots

A snapshot is a confidential, version-tagged, one-shot reexec capsule. It is
not a public persistence format.

The initial compatibility promise is exact-version handoff: producer and
consumer MUST use the same snapshot format version. A successor MUST reject an
unknown version rather than guess at compatibility.

Snapshot creation and restoration MUST satisfy these requirements:

- the snapshot is fully written before its path is published to a successor
- file creation does not overwrite or follow an attacker-selected existing path
- access is restricted to the current user where the platform supports it
- restore validates frame identity, duplicate IDs, replay counters, ordering
  sequences, bounds, and phase consistency
- decode or validation failure does not produce a partially restored kernel
- cleanup removes only the capsule owned by this handoff

## Health Semantics

The common health snapshot is the stable host's view of one public session.
Consumers MAY add domain-specific fields, but the shared fields have fixed
scope:

- `uptime_ms` is host-process uptime and resets after reexec
- `generation` is the active worker generation within the public session and
  MUST NOT decrease across coordinated reexec
- `restart_count` counts worker replacements within the public session and
  survives coordinated reexec
- `consecutive_failures` counts consecutive recovery-triggering faults since
  the last successful terminal public request
- `rollout` is host rollout state
- `last_fault` is the most recent operational fault observed in the public
  session

Lifecycle state and worker handshake phase are related but not synonymous. A
host MAY remain responsive and accept bounded queued traffic while a replacement
worker is still starting. The consumer supplies those observed runtime facts and
MUST NOT collapse them into a false `Ready`.

## Telemetry Semantics

The common telemetry snapshot describes the current public session:

- request, success, error, and retry totals survive worker replacement and
  coordinated host reexec
- per-method aggregates use canonical method identity and deterministic order
- a retry is counted only when an invocation is actually redispatched
- transport/process faults remain distinct from downstream response errors
- the most recent restart-triggering fault is retained explicitly

Append-only JSONL telemetry is a support surface, not the source of truth for
live recovery state. Each event MUST be emitted as one intact JSONL record;
concurrent writers MUST NOT interleave record bytes. The library does not
promise that an event has reached stable storage unless a consumer selects an
explicit flush policy. Rotation and retention remain consumer obligations.

### Observed Workers

An operational tool can declare `ToolEffectContract::observation()` and
publish its `metadata()` as the tool's `_meta`. This declares a stateless,
replay-safe read. A worker that needs observations checks
`SessionReport::worker_generation()` before accepting initialization.
An incompatible supervisor therefore retains its incumbent during rollover.

The host owns `params._meta["io.libmcp/session"]` on stateless, non-keyed
tool calls in an observed catalog. It replaces caller-supplied values.
`SessionReport::retried` reports actual redispatch; only observation tools
receive the full `SessionReport::from_params`. The worker renders the requested
view and adds any domain facts. The stamp grants no authority. The original
frame stays in the kernel. An observation that exceeds the private frame
limit receives a local error without retiring the worker.

Reports count public dispatches, not private handshakes or restores.
A worker loss is a session fault, not one fault per interrupted request.
The host counts promotions separately from same-release recovery. A new
worker can render a report of its own recovery; during failed recovery the
ordinary unavailable-session rule applies. An observed server also gets
bounded completion events in `telemetry.jsonl` under `state_directory(server)`.
The root comes from the absolute `SERVER_STATE_DIR` override (uppercase,
with dots and hyphens replaced by underscores), or the server's XDG state
directory. Neither the client nor the worker supplies a log path.

## Presentation Guarantees

Rendering and content selection MUST be orthogonal:

- `render=porcelain|json` selects how a projection is represented.
- Detail, view, and other content controls select what the projection contains.

For fixed content controls, both renderings MUST preserve the same semantic
information. Formatting, grouping, and scalar spelling MAY differ without changing
values or meaning. Switching to JSON MUST NOT reveal facts unavailable in
porcelain, including diagnostics, uncertainty, or recovery information.
Bounds and pagination MUST NOT make JSON the only route to omitted information.

`detail=concise|full` is a shared library convention, not a required vocabulary or
shape for every tool. Tools MAY use specialized modes or multiple content axes,
and a fixed-content tool need not invent a detail selector.

The selected render is exclusive at the model boundary. A porcelain result
MUST NOT also carry the same projection in `structuredContent`; a JSON result
MUST NOT repeat its structured projection as serialized JSON text. Compatibility
fallbacks belong at a client-specific transport adapter, never in the default
model-facing result. Otherwise every projection consumes context twice and
`render` ceases to select anything.

Rendering MUST NOT truncate selected strings, collections, fields or nesting.
Tools MUST apply content bounds before rendering, identify omissions and offer
explicit selection or continuation to the remaining information. Full detail
does not disable pagination. Encoders MUST delimit scalar values unambiguously
and preserve significant whitespace.

Projection policy declared as enforced MUST be checked before model-facing
output is returned. A policy flag that only documents an aspiration MUST NOT be
represented as an enforced guarantee.

The selected model-facing projection is authoritative before rendering. Even a
complete projection need not serialize the entire backing domain or storage
object; internal or private data does not become public merely for render parity.

Normalization MUST preserve the unambiguous value represented by valid input
or return an error. It MUST NOT silently round, saturate, or reinterpret a value
as a different identifier, number, path, or method.

## Consumer Obligations

Consumers MUST:

- declare an honest effect and session-state contract for each tool whose
  standard annotations are insufficient
- supply domain evidence before enabling automatic replay of `ProbeRequired`
  invocations
- keep initialization and `tools/list` free of externally visible effects
- report host lifecycle and worker handshake phase as separate observed facts
- shape domain faults without exposing raw backend spew by default
- define content projections independently of rendering, using content controls
  appropriate to the tool rather than requiring a universal detail taxonomy
- emit exactly one model-facing representation of each successful projection
- protect sensitive request and telemetry content according to local policy

Consumers MUST NOT infer replay safety merely from successful worker restart,
request shape, HTTP or JSON-RPC method name, or absence of an observed response.

## Model UX Doctrine

Nontrivial tools SHOULD default to compact porcelain. Structured JSON SHOULD
remain available for consumers that actually require structured input, not as a
full-information reading mode for the model. Missing information in porcelain is
a contract defect, not a reason to recommend JSON for model understanding.

Porcelain SHOULD be:

- line-oriented
- deterministic
- complete for the selected content
- compact through grouping and layout
- suitable for long-running agent loops

The intended happy path is:

1. define a model-facing projection
2. declare and enforce its surface policy
3. render porcelain or structured JSON from that projection

Generic JSON projection is an explicit escape hatch. Tabular results SHOULD use
a compact header row, `|` separators, and unquoted ordinary scalar cells rather
than JSON-shaped text.

Compact defaults are tool-owned content decisions. A consumer MUST establish
appropriate row, field, body, history and metadata selection before adopting a
lossless fallback; removing renderer clipping is not permission for default
unbounded responses. `with_render_property` adds no detail axis;
`with_presentation_properties` adds concise/full only when the tool has not
declared its own detail control.

`render_json_porcelain` accepts already-selected content and has no truncation
configuration. It uses complete indented records, literal multiline text and
compact tables for short homogeneous scalar records. `ToolProjection` derives
the default encoder; `#[libmcp(porcelain = path)]` substitutes an encoder receiving
only the selected value. Handwritten implementations can override that method.
The encoder contract forbids selecting different content.

Operational failures SHOULD expose a concise message, typed category, and retry
hint when retry is plausible. Raw backend diagnostics SHOULD remain out of the
default model-facing projection.

Optional local conveniences remain outside the minimum contract:

- `dry_run` or preview modes
- batching for tools that do not naturally batch
- backend-specific uncertainty notes
- richer detail taxonomies beyond `concise|full`

## Conformance

The executable conformance basis MUST collectively reject violations of every
library-owned `MUST`. A stronger witness MAY own several laws; a requirement
does not demand a bespoke test when cheaper or stronger evidence already owns
its credible violations. The minimum risk matrix covers:

- every execution-knowledge and replay-contract transition
- worker failure before dispatch, during execution, and after response
- duplicate request IDs and divergent frame identity
- replay ordering, capacity exhaustion, and attempt accounting
- worker initialization and public initialization interleavings
- planned rollover with in-flight at-most-once work
- candidate rejection and last-known-good crash recovery
- public transport continuity across business-worker faults
- snapshot corruption, incompatibility, and all-or-nothing restore
- coordinated host reexec
- concurrent telemetry emission
- bounded, unambiguous, information-preserving rendering at fixed content controls
- downstream derive-macro use, including generics and malformed attributes

The testkit SHOULD expose reusable assertions and fake runtimes for consumers.
Passing unit tests internal to `libmcp` is not sufficient evidence of transport
or recovery conformance. Any unit-test witnesses follow the house Unit Test
Doctrine; one-to-one requirement mapping does not confer permanence on them.

## Canonical Skill Ownership

This repository is the canonical owner of `$mcp-bootstrap`. The skill is
versioned library collateral, not an external convenience file.

The source of truth lives in this repository, local Codex installation SHOULD
point at it by symlink, and the skill MUST stay aligned with the released public
contract.

## Versioning

One release version identifies one source, contract, changelog entry, and
published artifact set. Post-tag public additions require a new version; a
release description MUST NOT be rewritten to describe code absent from its tag.

Rust API compatibility is only part of the versioning contract:

- safety guarantees MAY become stricter in a patch release but MUST NOT weaken
- public serialized schemas MAY add optional fields within a major version;
  removing or changing fields, adding required fields, or extending closed
  enums requires the compatibility treatment of a breaking change
- snapshot compatibility follows its separately declared exact-version policy
- derive-macro expansion and accepted attributes are public API
- replay meanings and kernel laws MUST NOT weaken within a major version

`libmcp` `1.0.0` established the shared replay, fault, health, telemetry,
rendering, normalization, and skill vocabulary.

The `v1.1.0` tag added host-session kernel primitives, snapshot handoff, and
generic JSON-to-porcelain rendering. Projection traits, derive macros, and later
hardening work landed after that tag and therefore belong to a subsequent
release.

`2.2.0` adds the generic supervised full-MCP runtime, private effect contracts,
session-journal restoration, readiness-gated worker rollover, and the formal
semantics in `semantics.md`.

`3.0.0` makes porcelain encoding complete: tools select and bound content,
and the renderer never truncates it.
