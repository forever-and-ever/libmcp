//! Stable public MCP host with disposable full-MCP business workers.

mod fence;
mod handoff;
mod observation;
mod port;
mod pressure;
mod program;
mod restore;

use self::fence::{RolloverPhase, Route};
use self::handoff::{Cut, Input, Stage, Turn};
use self::observation::{Completion, Observations};
pub use self::observation::{SESSION_GENERATION_ENV, SessionReport, state_directory};
use self::port::{Callback, Port, Reply};
use self::program::{ResidentRelease, Selection};
pub use self::restore::{Restore, Serial, Serial as WorkerClock};
use crate::host::Refusal;
use crate::{
    DispatchQueueOutcome, EffectRecovery, FrameLimit, FrameReadOutcome, FramedMessage,
    HostRejection, HostSessionKernel, LIBMCP_HANDOFF_SOCKET_ENV, LIBMCP_RELEASE_CHANNEL_ENV,
    LIBMCP_RELEASE_GENERATION_ENV, PendingRequest, ReleaseId, ReleaseManifest, ReplayBudget,
    RequestId, RpcEnvelopeKind, SessionPhase, SessionStateContract, ToolCatalog, journal,
    parse_tool_call_meta, verify_release, write_frame,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap, ffi::OsString, io, path::PathBuf, process::Stdio, sync::Arc,
    time::Duration,
};
use thiserror::Error;
use tokio::{
    io::{AsyncWrite, BufReader},
    process::{Child, ChildStdin},
    sync::{mpsc, watch},
    time::{Instant, interval},
};

const EVENT_CAPACITY: usize = 64;
const QUEUE_CAPACITY: usize = 128;
const CALLBACK_CAPACITY: usize = 128;
const PENDING_CAPACITY: usize = 128;
// The public intake window, not the pending-ID count, bounds command traffic.
// Notifications also use space. An entire recovery queue must fit at startup.
const WORKER_COMMAND_CAPACITY: usize = PENDING_CAPACITY + CALLBACK_CAPACITY;
const _: () = assert!(WORKER_COMMAND_CAPACITY >= QUEUE_CAPACITY + 2);
const MAX_REPLAY_ATTEMPTS: u8 = 1;
const CHANNEL_POLL: Duration = Duration::from_millis(500);
const CANDIDATE_TIMEOUT: Duration = Duration::from_secs(15);
const CATALOG_REFRESH_GRACE: Duration = Duration::from_secs(1);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
const RECOVERY_BACKOFF: Duration = Duration::from_secs(1);

/// Set this key to true in tools/list request metadata to receive a
/// [`WorkerIdentity`] at the same key and updates on a change of release.
pub const WORKER_IDENTITY: &str = "io.libmcp/worker";

/// JSON-RPC code for work refused before dispatch because recovery failed.
pub const SESSION_UNAVAILABLE_CODE: i64 = -32093;

/// The worker serving a catalog, independent of the public initialization response.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkerIdentity {
    /// Immutable release generation.
    pub generation: ReleaseId,
    /// Version from this worker's successful initialize response, if supplied.
    pub version: Option<String>,
    /// A successor this supervisor refused; the named incumbent still serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected: Option<RejectedGeneration>,
}

/// A bounded failure witness. Worker error strings and request data are never forwarded.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RejectedGeneration {
    /// Immutable generation that failed to take over.
    pub generation: ReleaseId,
    /// Phase that failed, not an inference from process versions.
    pub stage: RejectionStage,
}

/// How far a successor got before the supervisor kept the incumbent.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionStage {
    /// Incompatible release state format.
    Compatibility,
    /// Verification, leasing or process creation.
    Launch,
    /// MCP initialization.
    Initialize,
    /// Tool catalog discovery or refresh.
    Catalog,
    /// Pre-fence calls or callbacks still belong to the incumbent.
    Drain,
    /// Incumbent state is not migratable.
    Pinned,
    /// Replay of a retained session transition.
    Restore,
}

/// Complete launch contract for one stable supervised MCP session.
#[derive(Clone, Debug)]
pub struct SupervisorConfig {
    server: String,
    selection: Selection,
    argument_overrides: Vec<OsString>,
    frame_limit: FrameLimit,
}

impl SupervisorConfig {
    /// Constructs a supervisor over one verified initial release and mutable channel.
    pub fn try_new(
        server: impl Into<String>,
        channel: PathBuf,
        initial: ReleaseManifest,
        argument_overrides: Vec<OsString>,
    ) -> Result<Self, SupervisorError> {
        let server = server.into();
        if server.is_empty() || initial.server() != server {
            return Err(SupervisorError::Contract(
                "supervisor server and initial release disagree".to_owned(),
            ));
        }
        if !channel.is_absolute() {
            return Err(SupervisorError::Contract(
                "supervisor release channel must be absolute".to_owned(),
            ));
        }
        verify_release(&initial)?;
        Ok(Self {
            server,
            selection: Selection::Managed {
                channel,
                manifest: Box::new(initial),
            },
            argument_overrides,
            frame_limit: FrameLimit::DEFAULT,
        })
    }

    /// Supervise this installed executable with the given worker arguments.
    /// Atomic reinstalls run the same private handshake and drain as managed
    /// releases. The installer is responsible for state-format compatibility.
    pub fn standalone(
        server: impl Into<String>,
        arguments: Vec<OsString>,
    ) -> Result<Self, SupervisorError> {
        let server = server.into();
        crate::rollout::validate_server_name(&server)?;
        if std::env::var_os(LIBMCP_HANDOFF_SOCKET_ENV).is_some() {
            return Err(SupervisorError::Contract(
                "cannot adopt an application-specific host snapshot".to_owned(),
            ));
        }
        Ok(Self {
            server,
            selection: Selection::installed(std::env::current_exe()?)?,
            argument_overrides: arguments,
            frame_limit: FrameLimit::DEFAULT,
        })
    }

    /// Replaces the default eight-mebibyte frame bound.
    pub const fn with_frame_limit(mut self, frame_limit: FrameLimit) -> Self {
        self.frame_limit = frame_limit;
        self
    }
}

/// Terminal failure of the stable host itself.
#[derive(Debug, Error)]
pub enum SupervisorError {
    /// Operating-system or transport failure in the host nucleus.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Static or release contract was inconsistent.
    #[error("supervisor contract violation: {0}")]
    Contract(String),
    /// Public JSON-RPC state contradicted the continuity kernel.
    #[error("public session invariant failed: {0}")]
    Session(#[from] HostRejection),
    /// Rejected public accounting transition.
    #[error(transparent)]
    Metrics(#[from] crate::OperationalMetricError),
    /// JSON serialization failed inside a host-owned protocol message.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Runs the supervisor to public end-of-stream.
pub fn run_supervised(config: SupervisorConfig) -> Result<(), SupervisorError> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(Supervisor::start(config))
}

#[derive(Debug)]
enum Event {
    CallbackFlushed { token: u64, id: RequestId },
    WorkerFrame { token: u64, payload: Vec<u8> },
    WorkerGone { token: u64, detail: String },
}

#[derive(Debug)]
struct WorkerInput {
    payload: Vec<u8>,
    callback: Option<RequestId>,
}

#[derive(Debug)]
struct WorkerHandle {
    port: Port<InternalAction>,
    release: Arc<ResidentRelease>,
    sender: mpsc::Sender<WorkerInput>,
    callbacks: HashMap<RequestId, Callback<RequestId>>,
    retire: watch::Sender<()>,
    catalog: Option<ToolCatalog>,
    version: Option<String>,
}

impl WorkerHandle {
    fn enqueue(
        &self,
        payload: Vec<u8>,
        callback: Option<RequestId>,
        queued: usize,
    ) -> Result<(), SupervisorError> {
        if !pressure::permits(self.sender.capacity(), queued) {
            return Err(SupervisorError::Contract(
                "worker command budget exhausted".to_owned(),
            ));
        }
        self.sender
            .try_send(WorkerInput { payload, callback })
            .map_err(|error| SupervisorError::Contract(format!("worker command channel: {error}")))
    }

    fn kill(&self) {
        self.retire.send_replace(());
    }
}

#[derive(Debug)]
struct Candidate {
    worker: WorkerHandle,
    stage: Stage,
    deadline: Instant,
}

#[derive(Debug)]
struct ProcessTreeOwner {
    #[cfg(unix)]
    leader: rustix::process::Pid,
    _release: Arc<ResidentRelease>,
    armed: bool,
}

impl ProcessTreeOwner {
    fn new(child: &Child, release: Arc<ResidentRelease>) -> Result<Self, SupervisorError> {
        #[cfg(unix)]
        let leader = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw)
            .ok_or_else(|| {
                SupervisorError::Contract("spawned worker has no valid process ID".to_owned())
            })?;
        Ok(Self {
            #[cfg(unix)]
            leader,
            _release: release,
            armed: true,
        })
    }

    fn kill(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        #[cfg(unix)]
        if let Err(error) =
            rustix::process::kill_process_group(self.leader, rustix::process::Signal::KILL)
            && error != rustix::io::Errno::SRCH
        {
            eprintln!(
                "libmcp: failed to kill worker process group {}: {error}",
                self.leader.as_raw_pid()
            );
        }
    }
}

impl Drop for ProcessTreeOwner {
    fn drop(&mut self) {
        self.kill();
    }
}

#[derive(Debug)]
enum InternalAction {
    ActiveCatalog,
    Candidate,
}

#[derive(Debug, Default)]
struct SessionJournal {
    entries: Vec<FramedMessage>,
    pinned: bool,
}

#[derive(Debug)]
struct Supervisor {
    config: SupervisorConfig,
    kernel: HostSessionKernel,
    observations: Observations,
    active: Option<WorkerHandle>,
    candidate: Option<Candidate>,
    published_catalog: Option<ToolCatalog>,
    observe_worker: bool,
    journal: SessionJournal,
    workers: WorkerClock,
    next_internal: Serial,
    next_callback: Serial,
    // Set by a failed recovery and kept through retries until activation.
    // A first attempt after worker loss can still serve queued requests.
    retry_at: Option<Instant>,
    recovery_release: Arc<ResidentRelease>,
    rejected_generation: Option<RejectedGeneration>,
    events: mpsc::Sender<Event>,
}

impl Supervisor {
    async fn start(config: SupervisorConfig) -> Result<(), SupervisorError> {
        let (events, mut receiver) = mpsc::channel(EVENT_CAPACITY);
        let mut stdin = BufReader::new(tokio::io::stdin());
        let mut supervisor = Self {
            config: config.clone(),
            kernel: HostSessionKernel::cold(),
            observations: Observations::new(),
            active: None,
            candidate: None,
            published_catalog: None,
            observe_worker: false,
            journal: SessionJournal::default(),
            workers: WorkerClock::default(),
            next_internal: Serial::default(),
            next_callback: Serial::default(),
            retry_at: None,
            recovery_release: ResidentRelease::acquire(config.selection)?,
            rejected_generation: None,
            events,
        };
        let initial = supervisor.spawn_worker(Arc::clone(&supervisor.recovery_release))?;
        supervisor.active = Some(initial);

        let mut stdout = tokio::io::stdout();
        let mut ticker = interval(CHANNEL_POLL);
        loop {
            // Keep the same read alive across worker events and timer ticks.
            // Waiting for a slot inside an event handler would prevent this
            // loop draining the very output blocking the worker's stdin.
            let read = crate::read_frame(&mut stdin, supervisor.config.frame_limit);
            tokio::pin!(read);
            let frame = loop {
                tokio::select! {
                    input = async {
                        supervisor.intake().await?;
                        read.as_mut().await.map_err(SupervisorError::from)
                    } => break input?,
                    event = receiver.recv() => {
                        let event = event.ok_or_else(|| SupervisorError::Contract(
                            "supervisor event channel closed".to_owned()
                        ))?;
                        supervisor.worker_event(event, &mut stdout).await?;
                    }
                    _ = ticker.tick() => supervisor.on_tick(&mut stdout).await?,
                }
            };
            match frame {
                FrameReadOutcome::Frame(payload) => {
                    supervisor
                        .handle_client_payload(payload, &mut stdout)
                        .await?;
                }
                FrameReadOutcome::EndOfStream => {
                    supervisor.shutdown();
                    return Ok(());
                }
            }
        }
    }

    async fn intake(&self) -> Result<(), SupervisorError> {
        let Some(active) = &self.active else {
            return Ok(());
        };
        let needed = pressure::window(self.kernel.queued_len(), active.sender.max_capacity())
            .ok_or_else(|| {
                SupervisorError::Contract("public queue exceeds worker mailbox".to_owned())
            })?;
        // Cancellation releases partial reservations. On closure this branch
        // waits for the worker's buffered replies and WorkerGone, in that order.
        if active.sender.is_closed()
            || (active.sender.capacity() < needed
                && active.sender.reserve_many(needed).await.is_err())
        {
            return std::future::pending().await;
        }
        Ok(())
    }

    async fn worker_event<W: AsyncWrite + Unpin>(
        &mut self,
        event: Event,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        match event {
            Event::WorkerFrame { token, payload } => {
                self.handle_worker_payload(token, payload, stdout).await?;
            }
            Event::CallbackFlushed { token, id } => {
                if let Some(active) = &mut self.active
                    && active
                        .callbacks
                        .get(&id)
                        .is_some_and(|route| route.flushed(active.port.token(), token))
                {
                    active.callbacks.remove(&id);
                    self.try_begin_restore(stdout).await?;
                }
            }
            Event::WorkerGone { token, detail } => {
                self.handle_worker_loss(token, &detail, stdout).await?;
            }
        }
        Ok(())
    }

    fn spawn_worker(
        &mut self,
        release: Arc<ResidentRelease>,
    ) -> Result<WorkerHandle, SupervisorError> {
        let mut command = release.command()?;
        let token = self
            .workers
            .issue()
            .ok_or_else(|| SupervisorError::Contract("worker identity exhausted".to_owned()))?;
        let (sender, receiver) = mpsc::channel(WORKER_COMMAND_CAPACITY);
        let (retire, retired) = watch::channel(());

        #[cfg(unix)]
        let _process_group = command.process_group(0);
        let child = command
            .args(&self.config.argument_overrides)
            .env_remove(LIBMCP_RELEASE_CHANNEL_ENV)
            .env_remove(LIBMCP_RELEASE_GENERATION_ENV)
            .env_remove(LIBMCP_HANDOFF_SOCKET_ENV)
            .env(journal::SELECTION_ENV, "1")
            .env(SESSION_GENERATION_ENV, token.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let process_tree = ProcessTreeOwner::new(&child, Arc::clone(&release))?;
        spawn_worker_io(
            token,
            child,
            process_tree,
            receiver,
            retired,
            self.events.clone(),
            self.config.frame_limit,
        )?;
        Ok(WorkerHandle {
            port: Port::new(token),
            release,
            sender,
            callbacks: HashMap::new(),
            retire,
            catalog: None,
            version: None,
        })
    }

    async fn handle_client_payload<W>(
        &mut self,
        payload: Vec<u8>,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let frame = match FramedMessage::parse(payload) {
            Ok(frame) => frame,
            Err(error) => {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {"code": -32700, "message": error.to_string()}
                });
                return write_value(stdout, &response, self.config.frame_limit).await;
            }
        };
        if self.retry_at.is_some() {
            match frame.envelope() {
                RpcEnvelopeKind::Request { id, .. } => {
                    return write_value(stdout, &session_unavailable(id), self.config.frame_limit)
                        .await;
                }
                RpcEnvelopeKind::Notification { method }
                    if !method.is_initialized_notification() =>
                {
                    return Ok(());
                }
                RpcEnvelopeKind::Notification { .. } | RpcEnvelopeKind::Response { .. } => {}
            }
        }
        if let Err(rejection) = self.kernel.observe_client_frame(&frame) {
            return self.reject_client_frame(&frame, rejection, stdout).await;
        }

        let method = match frame.classify() {
            RpcEnvelopeKind::Response { id, .. } => {
                return self.route_callback_response(&id, frame, stdout).await;
            }
            RpcEnvelopeKind::Notification { ref method }
                if method.is_initialized_notification() =>
            {
                self.observations.local(method.clone())?;
                let token = self.active_token();
                if let Err(error) = self.send_active(frame.payload().to_vec()) {
                    return self
                        .handle_worker_loss_by_id(token, &error.to_string(), stdout)
                        .await;
                }
                if let Err(error) = self.request_active_catalog() {
                    self.handle_worker_loss_by_id(token, &error.to_string(), stdout)
                        .await?;
                }
                return Ok(());
            }
            RpcEnvelopeKind::Notification { ref method }
                if method.as_str() == "notifications/cancelled" =>
            {
                return self.route_cancellation(frame, stdout).await;
            }
            RpcEnvelopeKind::Request { method, .. } => Some(method),
            RpcEnvelopeKind::Notification { .. } => None,
        };
        let route = self.phase().route(
            self.kernel.session_phase() == SessionPhase::Live,
            self.active.is_some(),
            self.published_catalog.is_some(),
            method.as_ref().map(crate::RpcMethod::as_str),
        );
        match route {
            Route::NotInitialized | Route::Pong => {
                let RpcEnvelopeKind::Request { id, .. } = frame.envelope() else {
                    return Err(SupervisorError::Contract(
                        "rejected a non-request before initialization".to_owned(),
                    ));
                };
                if self.kernel.owns_request(id) {
                    return self
                        .reject_client_id(Some(id), HostRejection::DuplicateRequestId, stdout)
                        .await;
                }
                let response = if matches!(route, Route::Pong) {
                    json!({"jsonrpc": "2.0", "id": id.to_json_value(), "result": {}})
                } else {
                    json!({
                        "jsonrpc": "2.0", "id": id.to_json_value(),
                        "error": {"code": -32002, "message": "Complete initialize and notifications/initialized before sending requests."},
                    })
                };
                return write_value(stdout, &response, self.config.frame_limit).await;
            }
            Route::Queue => return self.queue_or_reject(frame, stdout).await,
            Route::Refresh | Route::Catalog => {
                if let RpcEnvelopeKind::Request { id, .. } = frame.envelope()
                    && self.kernel.owns_request(id)
                {
                    return self
                        .reject_client_id(Some(id), HostRejection::DuplicateRequestId, stdout)
                        .await;
                }
                if matches!(route, Route::Refresh) {
                    self.queue_or_reject(frame, stdout).await?;
                    return self.advance_candidate(Input::Refresh, stdout).await;
                }
                return self.reply_catalog(&frame, stdout).await;
            }
            Route::Worker => {}
        }
        self.dispatch_fresh(&frame, stdout).await?;
        Ok(())
    }

    async fn dispatch_fresh<W: AsyncWrite + Unpin>(
        &mut self,
        frame: &FramedMessage,
        stdout: &mut W,
    ) -> Result<bool, SupervisorError> {
        match frame.envelope() {
            RpcEnvelopeKind::Request { method, .. } => {
                let replay = self.classify_request(frame, method);
                if let Err(rejection) =
                    self.kernel
                        .begin_request_dispatch(frame, replay, PENDING_CAPACITY)
                {
                    self.reject_client_frame(frame, rejection, stdout).await?;
                    return Ok(true);
                }
            }
            RpcEnvelopeKind::Notification { .. } => {}
            RpcEnvelopeKind::Response { .. } => {
                return Err(SupervisorError::Contract(
                    "callback response entered the worker queue".to_owned(),
                ));
            }
        }
        self.send_invocation(frame, stdout).await
    }

    async fn send_invocation<W: AsyncWrite + Unpin>(
        &mut self,
        frame: &FramedMessage,
        stdout: &mut W,
    ) -> Result<bool, SupervisorError> {
        let payload = self.dispatch_payload(frame)?;
        if payload.len() <= self.config.frame_limit.get() {
            return self.send_active_or_recover(payload, stdout).await;
        }
        // A report may grow a legal public request past the private bound.
        // Refuse it locally, without losing a healthy worker or other calls.
        let RpcEnvelopeKind::Request { id, .. } = frame.envelope() else {
            return Err(SupervisorError::Contract(
                "oversized private notification".to_owned(),
            ));
        };
        let reply = FramedMessage::parse(serialize(&json!({
            "jsonrpc":"2.0", "id":id.to_json_value(),
            "error":{"code":-32602, "message":"Leave space for the session report in the frame."}
        }))?)
        .map_err(|e| SupervisorError::Contract(e.to_string()))?;
        let completed = self.kernel.complete_response(&reply)?;
        self.observations.complete(
            self.published_catalog.as_ref(),
            completed.request(),
            Completion::Refused,
        )?;
        write_frame(stdout, reply.payload(), self.config.frame_limit).await?;
        Ok(true)
    }

    async fn handle_worker_payload<W>(
        &mut self,
        token: u64,
        payload: Vec<u8>,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let frame = match FramedMessage::parse(payload) {
            Ok(frame) => frame,
            Err(error) => {
                let detail = format!("worker {token} emitted invalid JSON-RPC: {error}");
                if self
                    .candidate
                    .as_ref()
                    .is_some_and(|candidate| candidate.worker.port.token() == token)
                {
                    return self.reject_candidate(&detail, stdout).await;
                }
                return self
                    .handle_worker_loss_by_id(Some(token), &detail, stdout)
                    .await;
            }
        };
        match frame.classify() {
            RpcEnvelopeKind::Response { ref id, has_error } => {
                let active = self.active_token();
                let Some(worker) = self.worker_mut(token) else {
                    return Ok(());
                };
                let key = match id {
                    RequestId::Text(value) => Some(value.as_str()),
                    RequestId::Number(_) => None,
                };
                match worker.port.receive(token, active, key) {
                    Reply::Ignore => return Ok(()),
                    Reply::Invalid => {
                        return self
                            .handle_worker_loss(
                                token,
                                "unexpected reply during catalog discovery",
                                stdout,
                            )
                            .await;
                    }
                    Reply::Private(action) => {
                        return self
                            .handle_internal_response(token, action, frame, has_error, stdout)
                            .await;
                    }
                    Reply::Public => {}
                }
                let completed = match self.kernel.complete_response(&frame) {
                    Ok(completed) => completed,
                    Err(error) => {
                        return self
                            .handle_worker_loss_by_id(Some(token), &error.to_string(), stdout)
                            .await;
                    }
                };
                let success = journal::successful(&frame);
                self.observations.complete(
                    self.published_catalog.as_ref(),
                    completed.request(),
                    if success {
                        Completion::Success
                    } else {
                        Completion::Error
                    },
                )?;
                if success
                    && let Err(error) = self.record_session_transition(completed.request(), &frame)
                {
                    self.journal.pinned = true;
                    eprintln!(
                        "libmcp: {}: session journal sealed after failure: {error}",
                        self.config.server
                    );
                }
                if completed.request().method().is_initialize() {
                    if let Some(active) = self.active.as_mut() {
                        active.version = worker_version(&frame);
                    }
                    let outgoing = patch_initialize_response(frame.value().clone());
                    write_value(stdout, &outgoing, self.config.frame_limit).await?;
                } else {
                    let public = journal::public_payload(&frame)?;
                    write_frame(
                        stdout,
                        public.as_deref().unwrap_or_else(|| frame.payload()),
                        self.config.frame_limit,
                    )
                    .await?;
                }
                self.try_begin_restore(stdout).await
            }
            RpcEnvelopeKind::Request { id, .. } => {
                let public_id = self.next_callback_id()?;
                let Some(active) = self
                    .active
                    .as_mut()
                    .filter(|worker| worker.port.token() == token)
                else {
                    if self
                        .candidate
                        .as_ref()
                        .is_some_and(|candidate| candidate.worker.port.token() == token)
                    {
                        return self
                            .reject_candidate("candidate issued a client request", stdout)
                            .await;
                    }
                    return Ok(());
                };
                if active.callbacks.len() >= CALLBACK_CAPACITY {
                    let error = rpc_error(&id, HostRejection::PendingCapacityExhausted);
                    self.send_active_or_recover(serialize(&error)?, stdout)
                        .await?;
                    return Ok(());
                }
                let rewritten = rewrite_id(frame.value(), &public_id)?;
                let _previous = active.callbacks.insert(public_id, Callback::Waiting(id));
                write_value(stdout, &rewritten, self.config.frame_limit).await
            }
            RpcEnvelopeKind::Notification { .. } => {
                if self.active_token() == Some(token) {
                    write_frame(stdout, frame.payload(), self.config.frame_limit).await?;
                }
                Ok(())
            }
        }
    }

    async fn handle_internal_response<W>(
        &mut self,
        token: u64,
        action: InternalAction,
        frame: FramedMessage,
        has_error: bool,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        match action {
            InternalAction::ActiveCatalog => {
                if has_error {
                    return self
                        .handle_worker_loss_by_id(
                            Some(token),
                            "active worker rejected tools/list",
                            stdout,
                        )
                        .await;
                }
                let catalog = match parse_catalog_response(&frame) {
                    Ok(catalog) => catalog,
                    Err(error) => {
                        return self
                            .handle_worker_loss_by_id(Some(token), &error.to_string(), stdout)
                            .await;
                    }
                };
                if let Some(active) = self.active.as_mut() {
                    active.catalog = Some(catalog.clone());
                }
                self.observations.publish(&self.config.server, &catalog);
                self.published_catalog = Some(catalog);
                self.flush_queue(stdout).await
            }
            InternalAction::Candidate => {
                self.candidate_reply(token, frame, has_error, stdout).await
            }
        }
    }

    async fn candidate_reply<W: AsyncWrite + Unpin>(
        &mut self,
        token: u64,
        frame: FramedMessage,
        has_error: bool,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        let Some(candidate) = self.candidate.as_mut() else {
            return Ok(());
        };
        let input = match candidate.stage {
            Stage::Initialize if !has_error => {
                candidate.worker.version = worker_version(&frame);
                Input::Initialized {
                    live: self.kernel.session_phase() != SessionPhase::AwaitingInitialized,
                }
            }
            Stage::Catalog if !has_error => {
                let catalog = match parse_catalog_response(&frame) {
                    Ok(catalog) => catalog,
                    Err(error) => return self.reject_candidate(&error.to_string(), stdout).await,
                };
                let same = match self.published_catalog.as_ref() {
                    Some(active) => active.canonical_bytes()? == catalog.canonical_bytes()?,
                    // The initial worker can die before publishing its first catalog.
                    None => true,
                };
                candidate.worker.catalog = Some(catalog);
                if !same {
                    self.notify_catalog_change(stdout).await?;
                }
                Input::Listed {
                    same,
                    refresh: self.kernel.has_queued_method("tools/list", |_| true),
                }
            }
            Stage::Journal(_) => Input::Reply {
                from: token,
                accepted: journal::successful(&frame),
            },
            _ => Input::Fault,
        };
        self.advance_candidate(input, stdout).await
    }

    fn phase(&self) -> RolloverPhase {
        match &self.candidate {
            Some(candidate) => candidate.stage.phase(self.active.is_some()),
            None if self.active.is_none() => RolloverPhase::Recovering,
            None => RolloverPhase::None,
        }
    }

    fn incumbent_busy(&self) -> bool {
        self.kernel.has_in_flight_dispatches() || self.active_callbacks() != 0
    }

    async fn try_begin_restore<W: AsyncWrite + Unpin>(
        &mut self,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        if let Some(input) = self.preflight() {
            self.advance_candidate(input, stdout).await?;
        }
        Ok(())
    }

    fn preflight(&self) -> Option<Input> {
        let candidate = self.candidate.as_ref()?;
        if !self.phase().freezes(
            matches!(candidate.stage, Stage::Drain),
            self.kernel.has_in_flight_dispatches(),
            self.active_callbacks(),
        ) {
            return None;
        }
        if self.journal.pinned {
            return Some(Input::Fault);
        }
        // Check both streams before sending even the first journal entry.
        // An incarnation of the same release can publish a different contract.
        let preserves = |name: &crate::ToolName, frame: &FramedMessage, private| {
            self.published_catalog
                .as_ref()
                .zip(candidate.worker.catalog.as_ref())
                .is_some_and(|(old, new)| new.preserves(old, name, frame.value(), private))
        };
        let compatible = self.kernel.pending().all(|request| {
            request
                .tool_call_meta()
                .is_none_or(|meta| preserves(&meta.tool_name, request.frame(), false))
        });
        if !compatible {
            return Some(Input::Fault);
        }
        let cursor = Restore::prepare(
            candidate.worker.port.token(),
            &self.journal.entries,
            |entry| {
                let RpcEnvelopeKind::Request { method, .. } = entry.envelope() else {
                    return false;
                };
                parse_tool_call_meta(entry, method)
                    .is_some_and(|meta| preserves(&meta.tool_name, entry, true))
            },
        );
        Some(cursor.map_or(Input::Fault, Input::Prepared))
    }

    // The cursor lives with the candidate, never in a second pending machine.
    // Each delivered result consumes one stage. Drain can freeze immediately;
    // otherwise only a new event or the deadline can advance this candidate.
    async fn advance_candidate<W: AsyncWrite + Unpin>(
        &mut self,
        mut input: Input,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        while let Some(mut candidate) = self.candidate.take() {
            let token = candidate.worker.port.token();
            let cut = Cut {
                worker: token,
                length: self.journal.entries.len(),
                pinned: self.journal.pinned,
                in_flight: self.kernel.has_in_flight_dispatches(),
                callbacks: self.active_callbacks(),
            };
            let failure = match candidate.stage {
                Stage::Initialize => RejectionStage::Initialize,
                Stage::Catalog | Stage::Grace => RejectionStage::Catalog,
                Stage::Drain | Stage::Journal(_) if cut.in_flight || cut.callbacks != 0 => {
                    RejectionStage::Drain
                }
                Stage::Drain if cut.pinned => RejectionStage::Pinned,
                Stage::Drain => RejectionStage::Catalog,
                Stage::Journal(_) => RejectionStage::Restore,
            };
            candidate.stage = match candidate.stage.advance(cut, input) {
                Turn::Reject => {
                    candidate.worker.kill();
                    eprintln!(
                        "libmcp: {}: candidate rejected at {failure:?}",
                        self.config.server
                    );
                    if self.active.is_none() {
                        return self.fail_recovery(stdout).await;
                    }
                    self.report_rejection(
                        candidate.worker.release.image.generation().clone(),
                        failure,
                        stdout,
                    )
                    .await?;
                    return self.resume_active(stdout).await;
                }
                Turn::Activate => return self.activate_candidate(candidate.worker, stdout).await,
                Turn::Await(stage) => stage,
            };
            candidate.deadline = match candidate.stage {
                Stage::Initialize | Stage::Catalog => candidate.deadline,
                Stage::Grace => Instant::now() + CATALOG_REFRESH_GRACE,
                Stage::Drain => Instant::now() + DRAIN_TIMEOUT,
                Stage::Journal(_) => Instant::now() + CANDIDATE_TIMEOUT,
            };
            let current = self.candidate.insert(candidate);
            let sent = match &current.stage {
                Stage::Grace => return Ok(()),
                Stage::Drain => {
                    let Some(ready) = self.preflight() else {
                        return Ok(());
                    };
                    input = ready;
                    continue;
                }
                Stage::Catalog => self.seed_candidate_catalog(),
                Stage::Journal(cursor) => {
                    let index = cursor.next().ok_or_else(|| {
                        SupervisorError::Contract("empty journal write".to_owned())
                    })?;
                    let id = self.internal_id(token, "journal", InternalAction::Candidate)?;
                    let frame = rewrite_id(self.journal.entries[index].value(), &id)?;
                    self.send_worker(token, serialize(&frame)?)
                }
                Stage::Initialize => {
                    return Err(SupervisorError::Contract(
                        "duplicate private initialize".to_owned(),
                    ));
                }
            };
            match sent {
                Ok(()) => return Ok(()),
                Err(error) => {
                    eprintln!("libmcp: {}: {error}", self.config.server);
                    input = Input::Fault;
                }
            }
        }
        Ok(())
    }

    async fn activate_candidate<W: AsyncWrite + Unpin>(
        &mut self,
        worker: WorkerHandle,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        self.observations
            .replace(worker.port.token(), self.active.is_some())?;
        if let Some(catalog) = &worker.catalog {
            self.observations.publish(&self.config.server, catalog);
        }
        self.published_catalog.clone_from(&worker.catalog);
        self.recovery_release = worker.release.clone();
        let incumbent = self.active.replace(worker);
        if let Some(incumbent) = incumbent {
            incumbent.kill();
            if self.needs_identity_refresh() {
                self.notify_catalog_change(stdout).await?;
            }
            self.rejected_generation = None;
        }
        if let Some(active) = self.active.as_ref() {
            eprintln!(
                "libmcp: {}: activated generation {}",
                self.config.server,
                active.release.image.generation()
            );
        }
        self.resume_active(stdout).await
    }

    // A catalog refresh fences dispatch. Both promotion and rollback owe it a reply.
    async fn resume_active<W: AsyncWrite + Unpin>(
        &mut self,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        self.retry_at = None;
        self.flush_queue(stdout).await
    }

    async fn handle_worker_loss<W>(
        &mut self,
        token: u64,
        detail: &str,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        if self
            .candidate
            .as_ref()
            .is_some_and(|value| value.worker.port.token() == token)
        {
            return self.reject_candidate(detail, stdout).await;
        }
        self.handle_worker_loss_by_id(Some(token), detail, stdout)
            .await
    }

    async fn handle_worker_loss_by_id<W>(
        &mut self,
        token: Option<u64>,
        detail: &str,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let Some(token) = token.filter(|t| self.active_token() == Some(*t)) else {
            return Ok(());
        };
        self.observations.loss(token)?;
        self.active = None;
        if let Some(candidate) = self.candidate.take() {
            candidate.worker.kill();
        }
        let outcome = self.kernel.requeue_pending_for_replay(ReplayBudget {
            max_attempts: MAX_REPLAY_ATTEMPTS,
            queue_capacity: QUEUE_CAPACITY,
        });
        for rejected in outcome.rejected {
            self.observations.complete(
                self.published_catalog.as_ref(),
                &rejected.request,
                Completion::Lost,
            )?;
            let response = rpc_error(&rejected.request_id, rejected.reason);
            write_value(stdout, &response, self.config.frame_limit).await?;
        }
        eprintln!("libmcp: {}: worker lost: {detail}", self.config.server);
        Ok(())
    }

    async fn start_recovery<W>(&mut self, stdout: &mut W) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let release = self.recovery_release.clone();
        let worker = self.spawn_worker(release)?;
        if matches!(
            self.kernel.session_phase(),
            SessionPhase::Cold | SessionPhase::Initializing
        ) {
            self.observations.replace(worker.port.token(), false)?;
            self.active = Some(worker);
            self.retry_at = None;
            return self.flush_queue(stdout).await;
        }
        let token = worker.port.token();
        self.candidate = Some(Candidate {
            worker,
            stage: Stage::Initialize,
            deadline: Instant::now() + CANDIDATE_TIMEOUT,
        });
        if let Err(error) = self.seed_candidate_initialize(token) {
            if let Some(candidate) = self.candidate.take() {
                candidate.worker.kill();
            }
            return Err(error);
        }
        Ok(())
    }

    async fn on_tick<W>(&mut self, stdout: &mut W) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        if let Some(candidate) = self.candidate.as_ref()
            && Instant::now() >= candidate.deadline
        {
            self.advance_candidate(Input::Expire, stdout).await?;
        }
        if self.active.is_none()
            && self.candidate.is_none()
            && self
                .retry_at
                .is_none_or(|deadline| Instant::now() >= deadline)
        {
            if let Err(error) = self.start_recovery(stdout).await {
                if self.active.is_some() {
                    return Err(error);
                }
                eprintln!(
                    "libmcp: {}: recovery start failed: {error}",
                    self.config.server
                );
                self.fail_recovery(stdout).await?;
            }
            return Ok(());
        }
        if self.active.is_none()
            || self.candidate.is_some()
            || self.kernel.session_phase() != SessionPhase::Live
            || self.published_catalog.is_none()
        {
            return Ok(());
        }
        let release = match self.config.selection.observe() {
            Ok(release) => release.clone(),
            Err(error) => {
                eprintln!(
                    "libmcp: {}: channel observation rejected: {error}",
                    self.config.server
                );
                return Ok(());
            }
        };
        let Some(active) = self.active.as_ref() else {
            return Ok(());
        };
        if release.generation() == active.release.image.generation() {
            if self.rejected_generation.take().is_some() && self.needs_identity_refresh() {
                self.notify_catalog_change(stdout).await?;
            }
            return Ok(());
        }
        if let Some(rejected) = &self.rejected_generation
            && &rejected.generation == release.generation()
            && (rejected.stage != RejectionStage::Drain || self.incumbent_busy())
        {
            return Ok(());
        }
        if !release.accepts(&active.release.image) {
            eprintln!(
                "libmcp: {}: generation {} cannot read incumbent state",
                self.config.server,
                release.generation()
            );
            self.report_rejection(
                release.generation().clone(),
                RejectionStage::Compatibility,
                stdout,
            )
            .await?;
            return Ok(());
        }
        let generation = release.generation().clone();
        let launch = ResidentRelease::acquire(release)
            .map_err(SupervisorError::from)
            .and_then(|release| self.spawn_worker(release));
        let worker = match launch {
            Ok(worker) => worker,
            Err(error) => {
                self.report_rejection(generation, RejectionStage::Launch, stdout)
                    .await?;
                eprintln!(
                    "libmcp: {}: candidate launch failed: {error}",
                    self.config.server
                );
                return Ok(());
            }
        };
        let token = worker.port.token();
        eprintln!(
            "libmcp: {}: preparing generation {}",
            self.config.server,
            worker.release.image.generation()
        );
        self.candidate = Some(Candidate {
            worker,
            stage: Stage::Initialize,
            deadline: Instant::now() + CANDIDATE_TIMEOUT,
        });
        if let Err(error) = self.seed_candidate_initialize(token) {
            self.reject_candidate(&error.to_string(), stdout).await?;
        }
        Ok(())
    }

    fn seed_candidate_initialize(&mut self, token: u64) -> Result<(), SupervisorError> {
        let seed = self.kernel.replay_seed()?.ok_or_else(|| {
            SupervisorError::Contract("candidate has no initialization seed".to_owned())
        })?;
        let id = self.internal_id(token, "initialize", InternalAction::Candidate)?;
        let initialize = FramedMessage::parse(seed.initialize_request().payload().to_vec())
            .map_err(|error| SupervisorError::Contract(error.to_string()))?;
        let rewritten = rewrite_id(initialize.value(), &id)?;
        self.send_worker(token, serialize(&rewritten)?)
    }

    fn seed_candidate_catalog(&mut self) -> Result<(), SupervisorError> {
        let Some(candidate) = self.candidate.as_mut() else {
            return Ok(());
        };
        let seed = self.kernel.replay_seed()?.ok_or_else(|| {
            SupervisorError::Contract("candidate has no initialization seed".to_owned())
        })?;
        let initialized = seed.initialized_notification().ok_or_else(|| {
            SupervisorError::Contract("candidate has no initialized notification".to_owned())
        })?;
        candidate.worker.enqueue(initialized.to_vec(), None, 0)?;
        let token = candidate.worker.port.token();
        let id = self.internal_id(token, "tools", InternalAction::Candidate)?;
        let request = json!({"jsonrpc": "2.0", "id": id.to_json_value(), "method": "tools/list"});
        self.send_worker(token, serialize(&request)?)
    }

    fn request_active_catalog(&mut self) -> Result<(), SupervisorError> {
        let token = self
            .active_token()
            .ok_or_else(|| SupervisorError::Contract("active worker is absent".to_owned()))?;
        let id = self.internal_id(token, "tools", InternalAction::ActiveCatalog)?;
        let request = json!({"jsonrpc": "2.0", "id": id.to_json_value(), "method": "tools/list"});
        self.send_active(serialize(&request)?)
    }

    async fn report_rejection<W: AsyncWrite + Unpin>(
        &mut self,
        generation: ReleaseId,
        stage: RejectionStage,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        self.rejected_generation = Some(RejectedGeneration { generation, stage });
        if self.needs_identity_refresh() {
            self.notify_catalog_change(stdout).await?;
        }
        Ok(())
    }

    async fn reject_candidate<W: AsyncWrite + Unpin>(
        &mut self,
        reason: &str,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        eprintln!("libmcp: {}: {reason}", self.config.server);
        self.advance_candidate(Input::Fault, stdout).await
    }

    async fn fail_recovery<W: AsyncWrite + Unpin>(
        &mut self,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        self.retry_at = Some(Instant::now() + RECOVERY_BACKOFF);
        for (id, reason) in self.kernel.abandon_recovery() {
            let response = match reason {
                Refusal::Unavailable => session_unavailable(&id),
                Refusal::Ambiguous(request) => {
                    self.observations.complete(
                        self.published_catalog.as_ref(),
                        &request,
                        Completion::Lost,
                    )?;
                    rpc_error(&id, HostRejection::AmbiguousOutcome)
                }
            };
            write_value(stdout, &response, self.config.frame_limit).await?;
        }
        Ok(())
    }

    fn classify_request(
        &self,
        frame: &FramedMessage,
        method: &crate::RpcMethod,
    ) -> crate::ReplayContract {
        let contract = parse_tool_call_meta(frame, method)
            .and_then(|meta| self.published_catalog.as_ref()?.contract(&meta.tool_name));
        EffectRecovery::supervised(
            method.as_str(),
            contract.map(crate::ToolEffectContract::recovery),
            contract.is_some_and(|c| c.operation_key(frame.value()).is_some()),
        )
    }

    fn record_session_transition(
        &mut self,
        request: &PendingRequest,
        response: &FramedMessage,
    ) -> Result<(), SupervisorError> {
        let Some(meta) = request.tool_call_meta() else {
            return Ok(());
        };
        let Some(contract) = self
            .published_catalog
            .as_ref()
            .and_then(|catalog| catalog.contract(&meta.tool_name))
        else {
            return Ok(());
        };
        match contract.state() {
            SessionStateContract::Stateless => {}
            SessionStateContract::Journaled { key } => {
                journal::record_guarded(
                    &mut self.journal.entries,
                    key,
                    request.frame(),
                    response,
                    |before, after| {
                        contract
                            .recovery()
                            .migrates(true, contract.retains_key(before, after))
                    },
                )?;
                // Only a state-restore refusal can be repaired by a corrected transition.
                if self
                    .rejected_generation
                    .as_ref()
                    .is_some_and(|r| r.stage == RejectionStage::Restore)
                {
                    self.rejected_generation = None;
                }
            }
            SessionStateContract::Checkpointed { .. } | SessionStateContract::GenerationPinned => {
                self.journal.pinned = true;
            }
        }
        Ok(())
    }

    async fn flush_queue<W>(&mut self, stdout: &mut W) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        while self.phase() == RolloverPhase::None && self.active.is_some() {
            let serving = match self.kernel.pop_next_dispatch()? {
                DispatchQueueOutcome::Replay(frame) => self.send_invocation(&frame, stdout).await?,
                DispatchQueueOutcome::ClientFrame(frame) => {
                    if matches!(
                        frame.envelope(),
                        RpcEnvelopeKind::Request { method, .. } if method.as_str() == "tools/list"
                    ) {
                        self.reply_catalog(&frame, stdout).await?;
                        continue;
                    }
                    self.dispatch_fresh(&frame, stdout).await?
                }
                DispatchQueueOutcome::HeldForProbe { .. } | DispatchQueueOutcome::Empty => break,
            };
            if !serving {
                break;
            }
        }
        Ok(())
    }

    fn needs_identity_refresh(&self) -> bool {
        // An observer already waiting at the fence gets the identity in its reply.
        self.observe_worker
            && !self
                .kernel
                .has_queued_method("tools/list", requests_identity)
    }

    async fn notify_catalog_change<W: AsyncWrite + Unpin>(
        &self,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        let notification = json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
        write_value(stdout, &notification, self.config.frame_limit).await
    }

    async fn reply_catalog<W>(
        &mut self,
        request: &FramedMessage,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let RpcEnvelopeKind::Request { id, method } = request.classify() else {
            return Err(SupervisorError::Contract(
                "catalog reply target is not a request".to_owned(),
            ));
        };
        let catalog = self
            .published_catalog
            .as_ref()
            .ok_or_else(|| SupervisorError::Contract("public catalog is absent".to_owned()))?;
        if catalog.observed() {
            self.observations.local(method)?;
        }
        let mut response = json!({
            "jsonrpc": "2.0",
            "id": id.to_json_value(),
            "result": {"tools": catalog.public_tools()}
        });
        if requests_identity(request)
            && let Some(active) = &self.active
        {
            self.observe_worker = true;
            response["result"]["_meta"][WORKER_IDENTITY] = serde_json::to_value(WorkerIdentity {
                generation: active.release.image.generation().clone(),
                version: active.version.clone(),
                rejected: self.rejected_generation.clone(),
            })?;
        }
        write_value(stdout, &response, self.config.frame_limit).await
    }

    async fn route_callback_response<W>(
        &mut self,
        id: &RequestId,
        frame: FramedMessage,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let Some(active) = &mut self.active else {
            return Ok(());
        };
        let Some(route) = active.callbacks.get_mut(id) else {
            return Ok(());
        };
        let Some(original) = route.begin() else {
            return Ok(());
        };
        let payload = serialize(&rewrite_id(frame.value(), &original)?)?;
        let token = active.port.token();
        if let Err(error) = active.enqueue(payload, Some(id.clone()), self.kernel.queued_len()) {
            self.handle_worker_loss_by_id(Some(token), &error.to_string(), stdout)
                .await?;
        }
        Ok(())
    }

    async fn route_cancellation<W>(
        &mut self,
        frame: FramedMessage,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let Some(id) = frame
            .value()
            .pointer("/params/requestId")
            .and_then(RequestId::from_json_value)
        else {
            return Ok(());
        };
        if self.kernel.pending_request(&id).is_none() {
            self.kernel.cancel_undispatched(&id);
        } else if let Some(token) = self.active_token()
            && let Err(error) = self.send_worker(token, frame.payload().to_vec())
        {
            self.handle_worker_loss_by_id(Some(token), &error.to_string(), stdout)
                .await?;
        }
        Ok(())
    }

    fn queue(&mut self, frame: FramedMessage) -> Result<(), SupervisorError> {
        self.kernel
            .queue_client_frame(frame, QUEUE_CAPACITY)
            .map_err(Into::into)
    }

    async fn queue_or_reject<W>(
        &mut self,
        frame: FramedMessage,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let rejection_id = match frame.classify() {
            RpcEnvelopeKind::Request { id, .. } => Some(id),
            RpcEnvelopeKind::Response { .. } | RpcEnvelopeKind::Notification { .. } => None,
        };
        match self.queue(frame) {
            Ok(()) => Ok(()),
            Err(SupervisorError::Session(rejection)) => {
                self.reject_client_id(rejection_id.as_ref(), rejection, stdout)
                    .await
            }
            Err(error) => Err(error),
        }
    }

    async fn reject_client_frame<W>(
        &self,
        frame: &FramedMessage,
        rejection: HostRejection,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let id = match frame.classify() {
            RpcEnvelopeKind::Request { id, .. } => Some(id),
            RpcEnvelopeKind::Response { .. } | RpcEnvelopeKind::Notification { .. } => None,
        };
        self.reject_client_id(id.as_ref(), rejection, stdout).await
    }

    async fn reject_client_id<W>(
        &self,
        id: Option<&RequestId>,
        rejection: HostRejection,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let Some(id) = id else {
            eprintln!("libmcp: {}: {rejection}", self.config.server);
            return Ok(());
        };
        let response = rpc_error(id, rejection);
        write_value(stdout, &response, self.config.frame_limit).await
    }

    fn active_token(&self) -> Option<u64> {
        self.active.as_ref().map(|worker| worker.port.token())
    }

    fn active_callbacks(&self) -> usize {
        self.active
            .as_ref()
            .map_or(0, |worker| worker.callbacks.len())
    }

    fn send_active(&self, frame: Vec<u8>) -> Result<(), SupervisorError> {
        let active = self
            .active
            .as_ref()
            .ok_or_else(|| SupervisorError::Contract("active worker is absent".to_owned()))?;
        active.enqueue(frame, None, self.kernel.queued_len())
    }

    async fn send_active_or_recover<W>(
        &mut self,
        frame: Vec<u8>,
        stdout: &mut W,
    ) -> Result<bool, SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let token = self.active_token();
        match self.send_active(frame) {
            Ok(()) => Ok(true),
            Err(error) => {
                self.handle_worker_loss_by_id(token, &error.to_string(), stdout)
                    .await?;
                Ok(false)
            }
        }
    }

    fn send_worker(&self, token: u64, frame: Vec<u8>) -> Result<(), SupervisorError> {
        if let Some(active) = self.active.as_ref()
            && active.port.token() == token
        {
            return active.enqueue(frame, None, self.kernel.queued_len());
        }
        if let Some(candidate) = self.candidate.as_ref()
            && candidate.worker.port.token() == token
        {
            return candidate.worker.enqueue(frame, None, 0);
        }
        Err(SupervisorError::Contract(format!(
            "worker {token} is no longer owned"
        )))
    }

    fn worker_mut(&mut self, token: u64) -> Option<&mut WorkerHandle> {
        if self.active_token() == Some(token) {
            return self.active.as_mut();
        }
        self.candidate
            .as_mut()
            .map(|c| &mut c.worker)
            .filter(|worker| worker.port.token() == token)
    }

    fn internal_id(
        &mut self,
        token: u64,
        kind: &str,
        action: InternalAction,
    ) -> Result<RequestId, SupervisorError> {
        let serial = self
            .next_internal
            .issue()
            .ok_or_else(|| SupervisorError::Contract("internal request ID exhausted".to_owned()))?;
        let key = format!("io.libmcp/{token}/{kind}/{serial}");
        let worker = self
            .worker_mut(token)
            .ok_or_else(|| SupervisorError::Contract("unknown private worker".to_owned()))?;
        if !worker.port.reserve(key.clone(), action) {
            return Err(SupervisorError::Contract(
                "private request already in flight".to_owned(),
            ));
        }
        Ok(RequestId::text(key))
    }

    fn next_callback_id(&mut self) -> Result<RequestId, SupervisorError> {
        let serial = self
            .next_callback
            .issue()
            .ok_or_else(|| SupervisorError::Contract("callback request ID exhausted".to_owned()))?;
        Ok(RequestId::text(format!("io.libmcp/callback/{serial}")))
    }

    fn shutdown(&mut self) {
        if let Some(active) = self.active.take() {
            active.kill();
        }
        if let Some(candidate) = self.candidate.take() {
            candidate.worker.kill();
        }
    }
}

fn spawn_worker_io(
    token: u64,
    mut child: Child,
    mut process_tree: ProcessTreeOwner,
    mut commands: mpsc::Receiver<WorkerInput>,
    retired: watch::Receiver<()>,
    events: mpsc::Sender<Event>,
    limit: FrameLimit,
) -> Result<(), SupervisorError> {
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| SupervisorError::Contract("worker stdin was not piped".to_owned()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| SupervisorError::Contract("worker stdout was not piped".to_owned()))?;
    let _worker = tokio::spawn(async move {
        let detail = worker_io_loop(
            &mut child,
            &mut process_tree,
            stdin,
            stdout,
            &mut commands,
            retired,
            &events,
            token,
            limit,
        )
        .await;
        let _sent = events.send(Event::WorkerGone { token, detail }).await;
    });
    Ok(())
}

async fn worker_io_loop(
    child: &mut Child,
    process_tree: &mut ProcessTreeOwner,
    mut stdin: ChildStdin,
    stdout: tokio::process::ChildStdout,
    commands: &mut mpsc::Receiver<WorkerInput>,
    mut retired: watch::Receiver<()>,
    events: &mpsc::Sender<Event>,
    token: u64,
    limit: FrameLimit,
) -> String {
    // A frame read owns consumed bytes until its delimiter arrives. Selecting
    // it anew for each command discards partial responses. Likewise, a blocked
    // input write must not prevent output draining from a synchronous worker.
    // Observe termination at output EOF, not child.wait(): a worker can exit
    // with complete replies still buffered in its pipe.
    let reader = async {
        let mut stdout = BufReader::new(stdout);
        loop {
            match crate::read_frame(&mut stdout, limit).await {
                Ok(FrameReadOutcome::Frame(payload)) => {
                    if events
                        .send(Event::WorkerFrame { token, payload })
                        .await
                        .is_err()
                    {
                        return "host event receiver closed".to_owned();
                    }
                }
                Ok(FrameReadOutcome::EndOfStream) => return "worker stdout closed".to_owned(),
                Err(error) => return format!("worker output failed: {error}"),
            }
        }
    };
    let writer = async {
        while let Some(input) = commands.recv().await {
            if let Err(error) = write_frame(&mut stdin, &input.payload, limit).await {
                return format!("worker input failed: {error}");
            }
            if let Some(id) = input.callback
                && events
                    .send(Event::CallbackFlushed { token, id })
                    .await
                    .is_err()
            {
                return "host event receiver closed".to_owned();
            }
        }
        "host command channel closed".to_owned()
    };
    let detail = tokio::select! {
        biased;
        // Retirement has its own signal: a full command mailbox or blocked
        // pipe cannot delay it. Dropping the handle also closes this signal.
        _ = retired.changed() => "worker reaped by host".to_owned(),
        detail = reader => detail,
        detail = writer => detail,
    };
    kill_worker_tree(child, process_tree).await;
    detail
}

async fn kill_worker_tree(child: &mut Child, process_tree: &mut ProcessTreeOwner) {
    process_tree.kill();
    let _killed = child.kill().await;
    let _status = child.wait().await;
}

fn parse_catalog_response(frame: &FramedMessage) -> Result<ToolCatalog, SupervisorError> {
    let result = frame
        .value()
        .get("result")
        .ok_or_else(|| SupervisorError::Contract("tools/list response has no result".to_owned()))?;
    ToolCatalog::parse(result).map_err(|error| SupervisorError::Contract(error.to_string()))
}

fn worker_version(frame: &FramedMessage) -> Option<String> {
    frame
        .value()
        .pointer("/result/serverInfo/version")?
        .as_str()
        .map(str::to_owned)
}

fn patch_initialize_response(mut response: Value) -> Value {
    let Some(result) = response.get_mut("result").and_then(Value::as_object_mut) else {
        return response;
    };
    let capabilities = result
        .entry("capabilities".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if !capabilities.is_object() {
        *capabilities = Value::Object(Map::new());
    }
    let Some(capabilities) = capabilities.as_object_mut() else {
        return response;
    };
    let tools = capabilities
        .entry("tools".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if !tools.is_object() {
        *tools = Value::Object(Map::new());
    }
    let Some(tools) = tools.as_object_mut() else {
        return response;
    };
    let _previous = tools.insert("listChanged".to_owned(), Value::Bool(true));
    response
}

fn rewrite_id(value: &Value, id: &RequestId) -> Result<Value, SupervisorError> {
    let mut value = value.clone();
    let object = value
        .as_object_mut()
        .ok_or_else(|| SupervisorError::Contract("JSON-RPC frame is not an object".to_owned()))?;
    let _previous = object.insert("id".to_owned(), id.to_json_value());
    Ok(value)
}

fn requests_identity(request: &FramedMessage) -> bool {
    request
        .value()
        .pointer("/params/_meta")
        .and_then(|meta| meta.get(WORKER_IDENTITY))
        == Some(&Value::Bool(true))
}

fn rpc_error(id: &RequestId, rejection: HostRejection) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.to_json_value(),
        "error": {"code": rejection.code(), "message": rejection.message()}
    })
}

fn session_unavailable(id: &RequestId) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.to_json_value(),
        "error": {
            "code": SESSION_UNAVAILABLE_CODE,
            "message": "The worker could not restore this session. This request was not sent. Reconnect for a fresh session or wait for recovery."
        }
    })
}

fn serialize(value: &Value) -> Result<Vec<u8>, SupervisorError> {
    Ok(serde_json::to_vec(value)?)
}

async fn write_value<W>(
    writer: &mut W,
    value: &Value,
    limit: FrameLimit,
) -> Result<(), SupervisorError>
where
    W: AsyncWrite + Unpin,
{
    write_frame(writer, &serialize(value)?, limit).await?;
    Ok(())
}
