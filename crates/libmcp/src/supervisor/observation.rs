//! Public accounting has no second pending map. Terminal requests live in the
//! ledger; a report adds the kernel's outstanding obligations exactly once.
use super::{Supervisor, SupervisorError, serialize};
use crate::{
    Fault, FaultClass, FaultCode, FramedMessage, Generation, HealthSnapshot, LifecycleState,
    OperationalLedger, OperationalMetricError, PendingRequest, RecoveryHint, RequestId,
    RolloutState, RpcEnvelopeKind, RpcMethod, TelemetryFlushPolicy, TelemetryLog,
    TelemetrySnapshot, ToolCallMeta, ToolCatalog, ToolEffectContract, ToolErrorDetail, ToolOutcome,
    WorkerHandshakePhase,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{env, io, path::PathBuf, time::Instant};

/// Private worker incarnation, including the observation protocol version.
/// A launch probe may supply generation one without opening a public session.
pub const SESSION_GENERATION_ENV: &str = "LIBMCP_SESSION_V1_GENERATION";
const REPORT: &str = "io.libmcp/session";

/// Worker-side view at dispatch, never a source of replay authority.
#[derive(Debug, Deserialize, Serialize)]
pub struct SessionReport {
    /// Host and worker state as of this invocation.
    pub health: HealthSnapshot,
    /// Public calls, including this one, across all worker incarnations.
    pub telemetry: TelemetrySnapshot,
    /// Successful release changes, excluding recovery of the same release.
    pub promotions: u64,
    /// True for a managed artifact or a durable install path.
    pub launch_path_stable: bool,
}

impl SessionReport {
    /// Read the host-assigned incarnation. A worker requiring observations
    /// must refuse older supervisors before acknowledging initialization.
    pub fn worker_generation() -> io::Result<Generation> {
        env::var(SESSION_GENERATION_ENV)
            .ok()
            .and_then(|v| v.parse().ok())
            .and_then(|n| Generation::try_new(n).ok())
            .ok_or_else(|| {
                io::Error::other("expected a supervisor with session observation support")
            })
    }

    /// Whether this is a redispatch of a stateless, non-keyed tool in an
    /// observed catalog. This is evidence for presentation, not permission.
    pub fn retried(params: &Value) -> bool {
        params["_meta"][REPORT]["retries"]
            .as_u64()
            .is_some_and(|n| n > 0)
    }

    /// Decode the private projection of a tool declared with
    /// [`ToolEffectContract::observation`]. Only read this on the worker pipe.
    pub fn from_params(params: &Value, generation: Generation) -> io::Result<Self> {
        let raw = params
            .get("_meta")
            .and_then(|meta| meta.get(REPORT))
            .and_then(|stamp| stamp.get("report"))
            .ok_or_else(|| io::Error::other("missing session observations"))?;
        let report = Self::deserialize(raw)?;
        if report.health.generation != generation || report.telemetry.generation != generation {
            return Err(io::Error::other(
                "observations belong to a different worker",
            ));
        }
        Ok(report)
    }
}

/// Resolve the shared state root for an observed server. No path comes
/// from an RPC or a worker. The server name belongs to the launch contract.
pub fn state_directory(server: &str) -> io::Result<PathBuf> {
    crate::rollout::validate_server_name(server)?;
    if matches!(server, "." | "..") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid state directory name",
        ));
    }
    let key = format!(
        "{}_STATE_DIR",
        server.replace(['.', '-'], "_").to_ascii_uppercase()
    );
    if let Some(value) = env::var_os(&key) {
        let path = PathBuf::from(value);
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{key} must be an absolute path"),
            ));
        }
        return Ok(path);
    }
    env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            env::home_dir()
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".local/state"))
        })
        .map(|root| root.join(server))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "XDG state directory unavailable"))
}

#[derive(Debug)]
pub(super) struct Observations {
    started: Instant,
    settled: OperationalLedger,
    promotions: u64,
    log: Option<TelemetryLog>,
}

impl Observations {
    pub(super) fn new() -> Self {
        Self {
            started: Instant::now(),
            settled: OperationalLedger::new(Generation::genesis()),
            promotions: 0,
            log: None,
        }
    }

    pub(super) fn publish(&mut self, server: &str, catalog: &ToolCatalog) {
        if !catalog.observed() {
            self.log = None;
        } else if self.log.is_none() {
            let sink = state_directory(server).and_then(|root| {
                TelemetryLog::new(
                    &root.join("telemetry.jsonl"),
                    &root,
                    1,
                    TelemetryFlushPolicy::PageCache,
                )
            });
            match sink {
                Ok(log) => self.log = Some(log),
                Err(error) => eprintln!("libmcp: {server}: telemetry unavailable: {error}"),
            }
        }
    }

    pub(super) fn replace(&mut self, token: u64, promotion: bool) -> Result<(), SupervisorError> {
        self.settled.replace_worker(generation(token)?)?;
        if promotion {
            self.promotions = self
                .promotions
                .checked_add(1)
                .ok_or(OperationalMetricError::CounterExhausted("promotions"))?;
        }
        Ok(())
    }

    pub(super) fn loss(&mut self, token: u64) -> Result<(), SupervisorError> {
        let code = FaultCode::try_new("worker_lost")
            .map_err(|e| SupervisorError::Contract(e.to_string()))?;
        self.settled.record_recovery_fault(
            None,
            Fault::new(
                generation(token)?,
                FaultClass::Process,
                code,
                Some(RecoveryHint::ReplaceWorker),
                "active worker lost",
            ),
        )?;
        Ok(())
    }

    pub(super) fn local(&mut self, method: RpcMethod) -> Result<(), SupervisorError> {
        self.settled.record_request(method.clone())?;
        self.settled.record_success(&method, 0)?;
        Ok(())
    }

    pub(super) fn complete(
        &mut self,
        catalog: Option<&ToolCatalog>,
        request: &PendingRequest,
        result: Completion,
    ) -> Result<(), SupervisorError> {
        if !request.method().is_initialize() && !catalog.is_some_and(ToolCatalog::observed) {
            return Ok(());
        }
        let method = count(&mut self.settled, catalog, request)?;
        let elapsed = millis(request.started_at());
        match result {
            Completion::Success => self.settled.record_success(&method, elapsed)?,
            Completion::Error => {
                self.settled
                    .record_response_error(&method, elapsed, "worker error")?;
            }
            Completion::Refused => {
                self.settled
                    .record_error(&method, elapsed, "session report too large")?;
            }
            Completion::Lost => self
                .settled
                .record_recovery_error(&method, "worker response lost")?,
        }
        if let Some(log) = &mut self.log
            && let Some(meta) = request.tool_call_meta()
            && catalog.is_some_and(|c| c.contract(&meta.tool_name).is_some())
            && let RpcEnvelopeKind::Request { id, .. } = request.frame().envelope()
            && let Err(error) =
                write_event(log, id, meta, elapsed, request.replay_attempts(), result)
        {
            eprintln!("libmcp: telemetry write failed: {error}");
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Completion {
    Success,
    Error,
    Refused,
    Lost,
}

fn generation(token: u64) -> Result<Generation, SupervisorError> {
    Generation::try_new(token).map_err(|e| SupervisorError::Contract(e.to_string()))
}

fn millis(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn count(
    ledger: &mut OperationalLedger,
    catalog: Option<&ToolCatalog>,
    request: &PendingRequest,
) -> Result<RpcMethod, SupervisorError> {
    // Unknown names and arbitrary RPC strings cannot grow this table.
    let name = match request.tool_call_meta() {
        Some(meta)
            if meta.tool_name.as_str().len() <= 128
                && catalog.is_some_and(|c| c.contract(&meta.tool_name).is_some()) =>
        {
            format!("tools/call:{}", meta.tool_name.as_str())
        }
        _ => match request.method().as_str() {
            "tools/call" | "ping" | "initialize" => request.method().as_str().to_owned(),
            _ => "other".to_owned(),
        },
    };
    let key = RpcMethod::try_new(name).map_err(|e| SupervisorError::Contract(e.to_string()))?;
    let key = ledger.bounded_method(key);
    ledger.record_request(key.clone())?;
    for _ in 0..request.replay_attempts() {
        ledger.record_replay(&key)?;
    }
    Ok(key)
}

fn write_event(
    log: &mut TelemetryLog,
    id: &RequestId,
    meta: &ToolCallMeta,
    latency: u64,
    attempts: u8,
    result: Completion,
) -> io::Result<()> {
    let (outcome, kind) = match result {
        Completion::Success => (ToolOutcome::Ok, None),
        Completion::Error => (ToolOutcome::Error, Some("worker_error")),
        Completion::Lost => (ToolOutcome::Error, Some("response_lost")),
        Completion::Refused => (ToolOutcome::Error, Some("report_too_large")),
    };
    // Argument-derived paths, nested methods and error text are not session metadata.
    let tool = ToolCallMeta {
        tool_name: meta.tool_name.clone(),
        path_hint: None,
        lsp_method: None,
    };
    log.record_tool_completion(
        id,
        &tool,
        latency,
        attempts,
        outcome,
        ToolErrorDetail {
            kind: kind.map(str::to_owned),
            ..ToolErrorDetail::default()
        },
    )
}

impl Supervisor {
    pub(super) fn dispatch_payload(
        &self,
        frame: &FramedMessage,
    ) -> Result<Vec<u8>, SupervisorError> {
        let Some(catalog) = self.published_catalog.as_ref().filter(|c| c.observed()) else {
            return Ok(frame.payload().to_vec());
        };
        let RpcEnvelopeKind::Request { id, method } = frame.envelope() else {
            return Ok(frame.payload().to_vec());
        };
        if !method.is_tools_call() || !frame.value()["params"].is_object() {
            return Ok(frame.payload().to_vec());
        }
        let request = self
            .kernel
            .pending_request(id)
            .ok_or_else(|| SupervisorError::Contract("unowned observer dispatch".to_owned()))?;
        let contract = request
            .tool_call_meta()
            .and_then(|meta| catalog.contract(&meta.tool_name));
        // Never rewrite a durable operation key or a journal entry.
        if contract.is_some_and(|c| {
            c.recovery() == crate::EffectRecovery::Deduplicated
                || *c.state() != crate::SessionStateContract::Stateless
        }) {
            return Ok(frame.payload().to_vec());
        }
        let attempts = request.replay_attempts();
        let observes = contract.is_some_and(ToolEffectContract::observes_session);
        if attempts == 0 && !observes && frame.value()["params"]["_meta"].get(REPORT).is_none() {
            return Ok(frame.payload().to_vec());
        }
        let mut call = frame.value().clone();
        let meta = &mut call["params"]["_meta"];
        if !meta.is_object() {
            *meta = json!({});
        }
        meta[REPORT] = json!({"retries": attempts});
        if observes {
            meta[REPORT]["report"] = serde_json::to_value(self.session_report(catalog)?)?;
        }
        serialize(&call)
    }

    fn session_report(&self, catalog: &ToolCatalog) -> Result<SessionReport, SupervisorError> {
        let mut ledger = self.observations.settled.clone();
        for request in self.kernel.pending() {
            count(&mut ledger, Some(catalog), request)?;
        }
        let uptime = millis(self.observations.started);
        let rollout = if self.candidate.is_some() {
            RolloutState::Pending
        } else {
            RolloutState::Stable
        };
        Ok(SessionReport {
            health: ledger.health_snapshot(
                uptime,
                LifecycleState::Ready,
                WorkerHandshakePhase::Ready,
                Some(rollout),
            ),
            telemetry: ledger.telemetry_snapshot(
                uptime,
                LifecycleState::Ready,
                WorkerHandshakePhase::Ready,
            ),
            promotions: self.observations.promotions,
            launch_path_stable: self.recovery_release.image.stable(),
        })
    }
}
