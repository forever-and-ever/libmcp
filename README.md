# libmcp

Industrial MCP hardening spine for Rust.

`libmcp` provides the reusable control-plane pieces used by hardened MCP
servers:

- typed replay contracts and operational faults
- JSON-RPC request identity, frame IO, and tool-call metadata helpers
- a bounded host-session kernel for worker churn
- a generic stable-stdio supervisor over disposable full-MCP workers
- verified release channels and readiness-gated blue/green rollover
- shared health snapshots, telemetry snapshots, and append-only JSONL events
- porcelain-by-default rendering, projection traits, and derive macros
- model-facing normalization helpers
- testkit assertions for projection doctrine and telemetry fixtures

The source repository also owns the `$mcp-bootstrap` Codex skill under
`assets/codex-skills`. That skill is library collateral: it tracks the same
operational doctrine, but it is not part of the runtime crate API.

## Status

`libmcp` has its normative contract in [docs/spec.md](docs/spec.md); the abstract
machine and [progress laws](formal_semantics.md#liveness) distinguish
safety from conditional service. The workspace contains
`libmcp`, `libmcp-derive`, and `libmcp-testkit`.

The [presentation contract](docs/spec.md#presentation-guarantees) separates
rendering from content selection: changing render must not reveal new information.
Tools choose their own detail modes or content axes; compact porcelain is the default.

Version 3 removes render-time preview bounds. `render_json_porcelain` takes only
the selected value. Tools own content limits and cursor identity. `PageSpan`
selects an ordered interval; `paging::fitting_prefix` adds a charge limit.
Consumers must make default selections appropriately small before upgrading.
`ToolProjection` is now explicitly implemented (or derived), permitting custom
encoders through `#[libmcp(porcelain = path)]`. See the
[model output contract](docs/spec.md#model-ux-doctrine) for rendering and schema helpers.

The continuity spine distinguishes public sessions, host epochs, worker
generations, execution knowledge, and per-invocation replay contracts. Process
recovery never confers replay authority; exact downstream conformance tests
exercise churn, probe barriers, bounds, snapshots, and initialization.

`run_supervised` owns public stdio and proxies an ordinary full MCP executable
over private stdio. A standalone command can call
`run_supervised(SupervisorConfig::standalone(server, worker_args)?)` to
supervise its own worker entry point. A managed launcher uses that worker
entry point directly, so only one supervisor owns the session. Workers
can [read the host's counters](docs/spec.md#observed-workers) without
owning recovery. Custom transports may compose the lower-level kernel.
Private input and output progress independently; pending frame reads survive
concurrent writes. Worker retirement bypasses the bounded command mailbox and
interrupts blocked I/O before reaping the process tree.

Managed rollout does not alter the standalone contract. With no
`LIBMCP_RELEASE_CHANNEL` and `LIBMCP_RELEASE_GENERATION` environment, a consumer
runs directly and observes only atomic replacement of its own executable path.
An external builder may publish immutable releases and set those variables, but
no daemon, registry, or release store is required to build or run a consumer.

## Layout

- `docs/spec.md`: normative design and versioning contract
- `formal_semantics.md`: abstract machine, laws and environmental premises
- `proofs`: Verus checks, temporal proofs and bounded schedule exploration
- `crates/libmcp`: public library crate
- `crates/libmcp-derive`: derive macros for projection traits
- `crates/libmcp-testkit`: shared hardening fixtures and assertions
- `assets/codex-skills/mcp-bootstrap`: canonical skill source
- `scripts/link-codex-skills`: installs the repo-owned skill into `~/.codex`

## Development

Install the [pinned verifier](proofs/README.md) and fetch the proof library
once per lock change. The deep check runs the proofs, explorer, formatting,
Clippy, tests and documentation checks:

```bash
cargo fetch --locked --manifest-path proofs/time/Cargo.toml
python3 check.py deep
```
