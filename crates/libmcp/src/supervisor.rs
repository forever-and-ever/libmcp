//! Stable public MCP host with disposable full-MCP business workers.

mod restore;

use self::restore::Restore;
use crate::{
    DispatchQueueOutcome, EffectRecovery, FrameLimit, FrameReadOutcome, FramedMessage,
    HostRejection, HostSessionKernel, LIBMCP_HANDOFF_SOCKET_ENV, LIBMCP_RELEASE_CHANNEL_ENV,
    LIBMCP_RELEASE_GENERATION_ENV, PendingRequest, ReleaseId, ReleaseManifest, ReplayBudget,
    RequestId, RpcEnvelopeKind, SessionPhase, SessionStateContract, ToolCatalog, journal,
    load_release, parse_tool_call_meta, verify_release, write_frame,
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
    process::{Child, ChildStdin, Command},
    sync::{mpsc, watch},
    time::{Instant, interval},
};

const EVENT_CAPACITY: usize = 64;
const QUEUE_CAPACITY: usize = 128;
const CALLBACK_CAPACITY: usize = 128;
const PENDING_CAPACITY: usize = 128;
// Every admitted request must fit without waiting for responses to drain.
// Otherwise a full output event queue can block the worker reader while the
// host waits on its input mailbox, forming a circular backpressure dependency.
const WORKER_COMMAND_CAPACITY: usize = PENDING_CAPACITY + CALLBACK_CAPACITY;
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
    channel: PathBuf,
    initial: ReleaseManifest,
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
            channel,
            initial,
            argument_overrides,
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
    ClientFrame(Vec<u8>),
    ClientEnd,
    CallbackFlushed(RequestId),
    ClientFault(io::Error),
    WorkerFrame { token: u64, payload: Vec<u8> },
    WorkerGone { token: u64, detail: String },
}

// The worker and its recovery target share one lease. Neither retirement
// nor a gap between loss and respawn makes the executable collectible.
#[derive(Debug)]
struct ResidentRelease {
    manifest: ReleaseManifest,
    #[cfg(unix)]
    _lease: std::fs::File,
}

impl ResidentRelease {
    fn acquire(manifest: ReleaseManifest) -> io::Result<Arc<Self>> {
        #[cfg(unix)]
        let lease = {
            let file = crate::rollout::open_owned_regular(manifest.executable())?;
            file.try_lock_shared()?;
            file
        };
        Ok(Arc::new(Self {
            manifest,
            #[cfg(unix)]
            _lease: lease,
        }))
    }
}

#[derive(Debug)]
struct WorkerInput {
    payload: Vec<u8>,
    callback: Option<RequestId>,
}

#[derive(Debug)]
struct WorkerHandle {
    token: u64,
    release: Arc<ResidentRelease>,
    sender: mpsc::Sender<WorkerInput>,
    callbacks: HashMap<RequestId, CallbackRoute>,
    retire: watch::Sender<()>,
    catalog: Option<ToolCatalog>,
    version: Option<String>,
}

impl WorkerHandle {
    async fn send(&self, frame: Vec<u8>) -> Result<(), SupervisorError> {
        self.enqueue(frame, None).await
    }

    async fn enqueue(
        &self,
        payload: Vec<u8>,
        callback: Option<RequestId>,
    ) -> Result<(), SupervisorError> {
        self.sender
            .send(WorkerInput { payload, callback })
            .await
            .map_err(|_| SupervisorError::Contract("worker command channel closed".to_owned()))
    }

    fn kill(&self) {
        self.retire.send_replace(());
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CandidatePurpose {
    Rollover,
    Recovery,
}

#[derive(Debug)]
enum CandidateStage {
    Initializing,
    Catalog,
    Ready,
    Restoring,
}

#[derive(Debug)]
struct Candidate {
    worker: WorkerHandle,
    purpose: CandidatePurpose,
    stage: CandidateStage,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RolloverPhase {
    None,
    AwaitingCatalogRefresh,
    Draining,
    Recovering,
}

#[derive(Debug)]
enum InternalAction {
    ActiveCatalog,
    CandidateInitialize,
    CandidateCatalog,
    RestoreJournal(Restore),
}

#[derive(Debug)]
struct InternalRequest {
    worker: u64,
    action: InternalAction,
}

#[derive(Debug)]
enum CallbackRoute {
    Waiting(RequestId),
    // A mailbox send alone can race retirement. Keep the route until
    // the response has been flushed to its worker's pipe.
    Flushing,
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
    active: Option<WorkerHandle>,
    candidate: Option<Candidate>,
    published_catalog: Option<ToolCatalog>,
    observe_worker: bool,
    internal: HashMap<RequestId, InternalRequest>,
    journal: SessionJournal,
    phase: RolloverPhase,
    next_worker: u64,
    next_internal: u64,
    next_callback: u64,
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
        spawn_client_reader(events.clone(), config.frame_limit);
        let mut supervisor = Self {
            config: config.clone(),
            kernel: HostSessionKernel::cold(),
            active: None,
            candidate: None,
            published_catalog: None,
            observe_worker: false,
            internal: HashMap::new(),
            journal: SessionJournal::default(),
            phase: RolloverPhase::None,
            next_worker: 0,
            next_internal: 0,
            next_callback: 0,
            retry_at: None,
            recovery_release: ResidentRelease::acquire(config.initial)?,
            rejected_generation: None,
            events,
        };
        let initial = supervisor.spawn_worker(Arc::clone(&supervisor.recovery_release))?;
        supervisor.active = Some(initial);

        let mut stdout = tokio::io::stdout();
        let mut ticker = interval(CHANNEL_POLL);
        loop {
            tokio::select! {
                event = receiver.recv() => {
                    let Some(event) = event else {
                        return Err(SupervisorError::Contract("supervisor event channel closed".to_owned()));
                    };
                    match event {
                        Event::ClientFrame(payload) => {
                            supervisor.handle_client_payload(payload, &mut stdout).await?;
                        }
                        Event::ClientEnd => {
                            supervisor.shutdown();
                            return Ok(());
                        }
                        Event::ClientFault(error) => {
                            supervisor.shutdown();
                            return Err(error.into());
                        }
                        Event::WorkerFrame { token, payload } => {
                            supervisor.handle_worker_payload(token, payload, &mut stdout).await?;
                        }
                        Event::CallbackFlushed(id) => {
                            if let Some(active) = &mut supervisor.active
                                && active.callbacks.remove(&id).is_some()
                            {
                                supervisor.try_begin_restore(&mut stdout).await?;
                            }
                        }
                        Event::WorkerGone { token, detail } => {
                            supervisor.handle_worker_loss(token, &detail, &mut stdout).await?;
                        }
                    }
                }
                _ = ticker.tick() => {
                    supervisor.on_tick(&mut stdout).await?;
                }
            }
        }
    }

    fn spawn_worker(
        &mut self,
        release: Arc<ResidentRelease>,
    ) -> Result<WorkerHandle, SupervisorError> {
        verify_release(&release.manifest)?;
        self.next_worker = self
            .next_worker
            .checked_add(1)
            .ok_or_else(|| SupervisorError::Contract("worker identity exhausted".to_owned()))?;
        let token = self.next_worker;
        let (sender, receiver) = mpsc::channel(WORKER_COMMAND_CAPACITY);
        let (retire, retired) = watch::channel(());
        let mut command = Command::new(release.manifest.executable());
        #[cfg(unix)]
        let _process_group = command.process_group(0);
        let child = command
            .args(release.manifest.arguments())
            .args(&self.config.argument_overrides)
            .env_remove(LIBMCP_RELEASE_CHANNEL_ENV)
            .env_remove(LIBMCP_RELEASE_GENERATION_ENV)
            .env_remove(LIBMCP_HANDOFF_SOCKET_ENV)
            .env(journal::SELECTION_ENV, "1")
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
            token,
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

        match frame.classify() {
            RpcEnvelopeKind::Response { id, .. } => {
                self.route_callback_response(&id, frame, stdout).await
            }
            RpcEnvelopeKind::Notification { ref method }
                if method.is_initialized_notification() =>
            {
                let token = self.active_token();
                if let Err(error) = self.send_active(frame.payload().to_vec()).await {
                    return self
                        .handle_worker_loss_by_id(token, &error.to_string(), stdout)
                        .await;
                }
                if let Err(error) = self.request_active_catalog().await {
                    self.handle_worker_loss_by_id(token, &error.to_string(), stdout)
                        .await?;
                }
                Ok(())
            }
            RpcEnvelopeKind::Notification { ref method }
                if method.as_str() == "notifications/cancelled" =>
            {
                self.route_cancellation(frame, stdout).await
            }
            RpcEnvelopeKind::Request { ref method, ref id }
                if method.as_str() == "tools/list" && self.published_catalog.is_some() =>
            {
                if self.kernel.owns_request(id) {
                    return self
                        .reject_client_id(Some(id), HostRejection::DuplicateRequestId, stdout)
                        .await;
                }
                if self.phase == RolloverPhase::AwaitingCatalogRefresh {
                    self.queue_or_reject(frame, stdout).await?;
                    self.begin_drain(stdout).await
                } else if self.gating_new_work() {
                    self.queue_or_reject(frame, stdout).await
                } else {
                    self.reply_catalog(&frame, stdout).await
                }
            }
            RpcEnvelopeKind::Request { ref method, .. }
                if !method.is_initialize() && self.published_catalog.is_none() =>
            {
                self.queue_or_reject(frame, stdout).await
            }
            RpcEnvelopeKind::Request { .. } | RpcEnvelopeKind::Notification { .. }
                if self.gating_new_work() || self.active.is_none() =>
            {
                self.queue_or_reject(frame, stdout).await
            }
            RpcEnvelopeKind::Request { ref method, .. } => {
                let replay = self.classify_request(&frame, method);
                if let Err(rejection) =
                    self.kernel
                        .begin_request_dispatch(&frame, replay, PENDING_CAPACITY)
                {
                    return self.reject_client_frame(&frame, rejection, stdout).await;
                }
                if let Err(error) = self.send_active(frame.payload().to_vec()).await {
                    self.handle_worker_loss_by_id(self.active_token(), &error.to_string(), stdout)
                        .await?;
                }
                Ok(())
            }
            RpcEnvelopeKind::Notification { .. } => {
                let token = self.active_token();
                if let Err(error) = self.send_active(frame.payload().to_vec()).await {
                    self.handle_worker_loss_by_id(token, &error.to_string(), stdout)
                        .await?;
                }
                Ok(())
            }
        }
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
                    .is_some_and(|candidate| candidate.worker.token == token)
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
                if let Some(internal) = self.internal.remove(id) {
                    if internal.worker != token {
                        return Err(SupervisorError::Contract(
                            "internal response crossed worker generations".to_owned(),
                        ));
                    }
                    return self
                        .handle_internal_response(internal, frame, has_error, stdout)
                        .await;
                }
                if self.active_token() != Some(token) {
                    return Ok(());
                }
                let completed = match self.kernel.complete_response(&frame) {
                    Ok(completed) => completed,
                    Err(error) => {
                        return self
                            .handle_worker_loss_by_id(Some(token), &error.to_string(), stdout)
                            .await;
                    }
                };
                if journal::successful(&frame)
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
                let Some(active) = self.active.as_mut().filter(|worker| worker.token == token)
                else {
                    if self
                        .candidate
                        .as_ref()
                        .is_some_and(|candidate| candidate.worker.token == token)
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
                let _previous = active
                    .callbacks
                    .insert(public_id, CallbackRoute::Waiting(id));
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
        internal: InternalRequest,
        frame: FramedMessage,
        has_error: bool,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        match internal.action {
            InternalAction::ActiveCatalog => {
                if has_error {
                    return self
                        .handle_worker_loss_by_id(
                            Some(internal.worker),
                            "active worker rejected tools/list",
                            stdout,
                        )
                        .await;
                }
                let catalog = match parse_catalog_response(&frame) {
                    Ok(catalog) => catalog,
                    Err(error) => {
                        return self
                            .handle_worker_loss_by_id(
                                Some(internal.worker),
                                &error.to_string(),
                                stdout,
                            )
                            .await;
                    }
                };
                if let Some(active) = self.active.as_mut() {
                    active.catalog = Some(catalog.clone());
                }
                self.published_catalog = Some(catalog);
                self.flush_queue(stdout).await
            }
            InternalAction::CandidateInitialize => {
                eprintln!("libmcp: {}: candidate initialized", self.config.server);
                if has_error {
                    return self
                        .reject_candidate("candidate rejected initialize", stdout)
                        .await;
                }
                if let Some(candidate) = self.candidate.as_mut() {
                    candidate.worker.version = worker_version(&frame);
                }
                if self.kernel.session_phase() == SessionPhase::AwaitingInitialized {
                    return self
                        .activate_candidate(Restore::begin(internal.worker, 0), stdout)
                        .await;
                }
                if let Err(error) = self.seed_candidate_catalog().await {
                    return self.reject_candidate(&error.to_string(), stdout).await;
                }
                Ok(())
            }
            InternalAction::CandidateCatalog => {
                eprintln!("libmcp: {}: candidate catalog received", self.config.server);
                if has_error {
                    return self
                        .reject_candidate("candidate rejected tools/list", stdout)
                        .await;
                }
                let catalog = match parse_catalog_response(&frame) {
                    Ok(catalog) => catalog,
                    Err(error) => return self.reject_candidate(&error.to_string(), stdout).await,
                };
                let Some(candidate) = self.candidate.as_mut() else {
                    return Ok(());
                };
                candidate.worker.catalog = Some(catalog.clone());
                candidate.stage = CandidateStage::Ready;
                candidate.deadline = Instant::now() + CATALOG_REFRESH_GRACE;
                self.on_candidate_ready(catalog, stdout).await
            }
            InternalAction::RestoreJournal(cursor) => {
                let Some(cursor) = cursor.acknowledge(internal.worker, journal::successful(&frame))
                else {
                    return self
                        .reject_candidate("candidate rejected session journal", stdout)
                        .await;
                };
                self.continue_restore(cursor, stdout).await
            }
        }
    }

    async fn on_candidate_ready<W>(
        &mut self,
        catalog: ToolCatalog,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let same = match self.published_catalog.as_ref() {
            Some(active) => active.canonical_bytes()? == catalog.canonical_bytes()?,
            // The initial worker can die before publishing its first catalog.
            None => true,
        };
        if same {
            eprintln!(
                "libmcp: {}: candidate {} ready; draining incumbent",
                self.config.server,
                self.candidate
                    .as_ref()
                    .map(|candidate| candidate.worker.release.manifest.generation().as_str())
                    .unwrap_or("unknown")
            );
            return self.begin_drain(stdout).await;
        }

        eprintln!(
            "libmcp: {}: candidate catalog changed; awaiting client refresh",
            self.config.server
        );
        self.notify_catalog_change(stdout).await?;
        if self.kernel.has_queued_method("tools/list", |_| true) {
            return self.begin_drain(stdout).await;
        }
        self.phase = RolloverPhase::AwaitingCatalogRefresh;
        Ok(())
    }

    async fn begin_drain<W: AsyncWrite + Unpin>(
        &mut self,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        let candidate = self.candidate.as_mut().ok_or_else(|| {
            SupervisorError::Contract("cannot drain without a candidate".to_owned())
        })?;
        // Only the attempted handoff expires. The incumbent still owns every
        // outstanding invocation, even one whose client asked to cancel.
        candidate.deadline = Instant::now() + DRAIN_TIMEOUT;
        self.phase = RolloverPhase::Draining;
        self.try_begin_restore(stdout).await
    }

    fn incumbent_busy(&self) -> bool {
        self.kernel.has_in_flight_dispatches() || self.active_callbacks() != 0
    }

    async fn try_begin_restore<W>(&mut self, stdout: &mut W) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let Some(candidate) = self.candidate.as_ref() else {
            return Ok(());
        };
        if self.phase != RolloverPhase::Draining
            || self.incumbent_busy()
            || !matches!(candidate.stage, CandidateStage::Ready)
        {
            return Ok(());
        }
        if self.journal.pinned {
            return self
                .reject_candidate(
                    "incumbent session state is not generically migratable",
                    stdout,
                )
                .await;
        }
        let cursor = Restore::begin(candidate.worker.token, self.journal.entries.len());
        self.continue_restore(cursor, stdout).await
    }

    async fn continue_restore<W>(
        &mut self,
        cursor: Restore,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        let Some(index) = cursor.next() else {
            return self.activate_candidate(cursor, stdout).await;
        };
        let Some(candidate) = self.candidate.as_mut() else {
            return Ok(());
        };
        candidate.stage = CandidateStage::Restoring;
        candidate.deadline = Instant::now() + CANDIDATE_TIMEOUT;
        let token = candidate.worker.token;
        let id = self.internal_id(token, "journal")?;
        let frame = rewrite_id(self.journal.entries[index].value(), &id)?;
        let _previous = self.internal.insert(
            id,
            InternalRequest {
                worker: token,
                action: InternalAction::RestoreJournal(cursor),
            },
        );
        if let Err(error) = self.send_worker(token, serialize(&frame)?).await {
            return self.reject_candidate(&error.to_string(), stdout).await;
        }
        Ok(())
    }

    async fn activate_candidate<W>(
        &mut self,
        cursor: Restore,
        stdout: &mut W,
    ) -> Result<(), SupervisorError>
    where
        W: AsyncWrite + Unpin,
    {
        // An unsolicited callback can arrive while the successor restores its journal.
        let Some(candidate) = self.candidate.as_ref() else {
            return Ok(());
        };
        if !cursor.authorizes(
            candidate.worker.token,
            self.journal.entries.len(),
            self.journal.pinned,
            self.kernel.has_in_flight_dispatches(),
            self.active_callbacks(),
        ) {
            return self
                .reject_candidate("candidate lacks exclusive restored state", stdout)
                .await;
        }
        let Some(candidate) = self.candidate.take() else {
            return Ok(());
        };
        self.published_catalog.clone_from(&candidate.worker.catalog);
        self.recovery_release = candidate.worker.release.clone();
        let incumbent = self.active.replace(candidate.worker);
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
                active.release.manifest.generation()
            );
        }
        self.resume_active(stdout).await
    }

    // A catalog refresh fences dispatch. Both promotion and rollback owe it a reply.
    async fn resume_active<W: AsyncWrite + Unpin>(
        &mut self,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        self.phase = RolloverPhase::None;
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
            .is_some_and(|value| value.worker.token == token)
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
        if token.is_none() || self.active_token() != token {
            return Ok(());
        }
        self.active = None;
        if let Some(candidate) = self.candidate.take() {
            candidate.worker.kill();
        }
        self.internal.clear();
        self.phase = RolloverPhase::Recovering;
        let outcome = self.kernel.requeue_pending_for_replay(ReplayBudget {
            max_attempts: MAX_REPLAY_ATTEMPTS,
            queue_capacity: QUEUE_CAPACITY,
        });
        for rejected in outcome.rejected {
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
            self.active = Some(worker);
            self.phase = RolloverPhase::None;
            self.retry_at = None;
            return self.flush_queue(stdout).await;
        }
        let token = worker.token;
        self.candidate = Some(Candidate {
            worker,
            purpose: CandidatePurpose::Recovery,
            stage: CandidateStage::Initializing,
            deadline: Instant::now() + CANDIDATE_TIMEOUT,
        });
        if let Err(error) = self.seed_candidate_initialize(token).await {
            if let Some(candidate) = self.candidate.take() {
                candidate.worker.kill();
            }
            self.internal.retain(|_, value| value.worker != token);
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
            if matches!(candidate.stage, CandidateStage::Ready)
                && self.phase == RolloverPhase::AwaitingCatalogRefresh
            {
                eprintln!(
                    "libmcp: {}: client did not refresh catalog; draining with authoritative successor catalog",
                    self.config.server
                );
                return self.begin_drain(stdout).await;
            }
            self.reject_candidate("candidate deadline expired", stdout)
                .await?;
        }
        if self.phase == RolloverPhase::Recovering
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
        if self.phase != RolloverPhase::None
            || self.candidate.is_some()
            || self.kernel.session_phase() != SessionPhase::Live
            || self.published_catalog.is_none()
        {
            return Ok(());
        }
        let release = match load_release(&self.config.channel, &self.config.server) {
            Ok(release) => release,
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
        if release.generation() == active.release.manifest.generation() {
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
        if !release.state().accepts(active.release.manifest.state()) {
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
        let token = worker.token;
        eprintln!(
            "libmcp: {}: preparing generation {}",
            self.config.server,
            worker.release.manifest.generation()
        );
        self.candidate = Some(Candidate {
            worker,
            purpose: CandidatePurpose::Rollover,
            stage: CandidateStage::Initializing,
            deadline: Instant::now() + CANDIDATE_TIMEOUT,
        });
        if let Err(error) = self.seed_candidate_initialize(token).await {
            self.reject_candidate(&error.to_string(), stdout).await?;
        }
        Ok(())
    }

    async fn seed_candidate_initialize(&mut self, token: u64) -> Result<(), SupervisorError> {
        let seed = self.kernel.replay_seed()?.ok_or_else(|| {
            SupervisorError::Contract("candidate has no initialization seed".to_owned())
        })?;
        let id = self.internal_id(token, "initialize")?;
        let initialize = FramedMessage::parse(seed.initialize_request().payload().to_vec())
            .map_err(|error| SupervisorError::Contract(error.to_string()))?;
        let rewritten = rewrite_id(initialize.value(), &id)?;
        let _previous = self.internal.insert(
            id,
            InternalRequest {
                worker: token,
                action: InternalAction::CandidateInitialize,
            },
        );
        self.send_worker(token, serialize(&rewritten)?).await
    }

    async fn seed_candidate_catalog(&mut self) -> Result<(), SupervisorError> {
        let Some(candidate) = self.candidate.as_mut() else {
            return Ok(());
        };
        let seed = self.kernel.replay_seed()?.ok_or_else(|| {
            SupervisorError::Contract("candidate has no initialization seed".to_owned())
        })?;
        let initialized = seed.initialized_notification().ok_or_else(|| {
            SupervisorError::Contract("candidate has no initialized notification".to_owned())
        })?;
        candidate.worker.send(initialized.to_vec()).await?;
        candidate.stage = CandidateStage::Catalog;
        let token = candidate.worker.token;
        let id = self.internal_id(token, "tools")?;
        let request = json!({"jsonrpc": "2.0", "id": id.to_json_value(), "method": "tools/list"});
        let _previous = self.internal.insert(
            id,
            InternalRequest {
                worker: token,
                action: InternalAction::CandidateCatalog,
            },
        );
        self.send_worker(token, serialize(&request)?).await
    }

    async fn request_active_catalog(&mut self) -> Result<(), SupervisorError> {
        let token = self
            .active_token()
            .ok_or_else(|| SupervisorError::Contract("active worker is absent".to_owned()))?;
        let id = self.internal_id(token, "tools")?;
        let request = json!({"jsonrpc": "2.0", "id": id.to_json_value(), "method": "tools/list"});
        let _previous = self.internal.insert(
            id,
            InternalRequest {
                worker: token,
                action: InternalAction::ActiveCatalog,
            },
        );
        self.send_active(serialize(&request)?).await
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
        let Some(candidate) = self.candidate.take() else {
            return Ok(());
        };
        candidate.worker.kill();
        self.internal
            .retain(|_, request| request.worker != candidate.worker.token);
        eprintln!("libmcp: {}: {reason}", self.config.server);
        match candidate.purpose {
            CandidatePurpose::Rollover => {
                let stage = match candidate.stage {
                    CandidateStage::Initializing => RejectionStage::Initialize,
                    CandidateStage::Catalog => RejectionStage::Catalog,
                    CandidateStage::Ready | CandidateStage::Restoring
                        if self.phase == RolloverPhase::Draining && self.incumbent_busy() =>
                    {
                        RejectionStage::Drain
                    }
                    CandidateStage::Ready if self.journal.pinned => RejectionStage::Pinned,
                    CandidateStage::Ready => RejectionStage::Catalog,
                    CandidateStage::Restoring => RejectionStage::Restore,
                };
                self.report_rejection(
                    candidate.worker.release.manifest.generation().clone(),
                    stage,
                    stdout,
                )
                .await?;
                self.resume_active(stdout).await
            }
            CandidatePurpose::Recovery => self.fail_recovery(stdout).await,
        }
    }

    async fn fail_recovery<W: AsyncWrite + Unpin>(
        &mut self,
        stdout: &mut W,
    ) -> Result<(), SupervisorError> {
        self.phase = RolloverPhase::Recovering;
        self.retry_at = Some(Instant::now() + RECOVERY_BACKOFF);
        for (id, knowledge) in self.kernel.abandon_recovery() {
            let response = if knowledge == crate::ExecutionKnowledge::NotDispatched {
                session_unavailable(&id)
            } else {
                rpc_error(&id, HostRejection::AmbiguousOutcome)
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
        if method.is_initialize()
            || matches!(
                method.as_str(),
                "ping"
                    | "tools/list"
                    | "resources/list"
                    | "resources/templates/list"
                    | "resources/read"
                    | "prompts/list"
                    | "prompts/get"
                    | "completion/complete"
            )
        {
            return EffectRecovery::ReplaySafe.replay_contract();
        }
        if !method.is_tools_call() {
            return EffectRecovery::AtMostOnce.replay_contract();
        }
        let Some(meta) = parse_tool_call_meta(frame, method) else {
            return EffectRecovery::AtMostOnce.replay_contract();
        };
        let Some(contract) = self
            .published_catalog
            .as_ref()
            .and_then(|catalog| catalog.contract(&meta.tool_name))
        else {
            return EffectRecovery::AtMostOnce.replay_contract();
        };
        if contract.recovery() == EffectRecovery::Deduplicated {
            let key_present = contract
                .deduplication_key_pointer()
                .and_then(|pointer| frame.value().pointer(pointer))
                .is_some_and(|key| key.is_string() || key.is_number());
            if !key_present {
                return EffectRecovery::AtMostOnce.replay_contract();
            }
        }
        match contract.recovery() {
            EffectRecovery::ProbeRequired => EffectRecovery::AtMostOnce.replay_contract(),
            recovery => recovery.replay_contract(),
        }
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
                journal::record(&mut self.journal.entries, key, request.frame(), response)?;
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
        while self.phase == RolloverPhase::None && self.active.is_some() {
            match self.kernel.pop_next_dispatch()? {
                DispatchQueueOutcome::Replay(frame) => {
                    if !self
                        .send_active_or_recover(frame.payload().to_vec(), stdout)
                        .await?
                    {
                        break;
                    }
                }
                DispatchQueueOutcome::ClientFrame(frame) => {
                    if matches!(
                        frame.classify(),
                        RpcEnvelopeKind::Request { ref method, .. } if method.as_str() == "tools/list"
                    ) {
                        self.reply_catalog(&frame, stdout).await?;
                        continue;
                    }
                    match frame.classify() {
                        RpcEnvelopeKind::Request { ref method, .. } => {
                            let replay = self.classify_request(&frame, method);
                            if let Err(rejection) =
                                self.kernel
                                    .begin_request_dispatch(&frame, replay, PENDING_CAPACITY)
                            {
                                self.reject_client_frame(&frame, rejection, stdout).await?;
                                continue;
                            }
                        }
                        RpcEnvelopeKind::Notification { .. } => {}
                        RpcEnvelopeKind::Response { .. } => {
                            return Err(SupervisorError::Contract(
                                "callback response entered the worker queue".to_owned(),
                            ));
                        }
                    }
                    if !self
                        .send_active_or_recover(frame.payload().to_vec(), stdout)
                        .await?
                    {
                        break;
                    }
                }
                DispatchQueueOutcome::HeldForProbe { .. } | DispatchQueueOutcome::Empty => break,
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
        let RpcEnvelopeKind::Request { id, .. } = request.classify() else {
            return Err(SupervisorError::Contract(
                "catalog reply target is not a request".to_owned(),
            ));
        };
        let catalog = self
            .published_catalog
            .as_ref()
            .ok_or_else(|| SupervisorError::Contract("public catalog is absent".to_owned()))?;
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
                generation: active.release.manifest.generation().clone(),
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
        let CallbackRoute::Waiting(original) = route else {
            return Ok(());
        };
        let payload = serialize(&rewrite_id(frame.value(), original)?)?;
        *route = CallbackRoute::Flushing;
        let token = active.token;
        if let Err(error) = active.enqueue(payload, Some(id.clone())).await {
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
            && let Err(error) = self.send_worker(token, frame.payload().to_vec()).await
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

    fn gating_new_work(&self) -> bool {
        matches!(
            self.phase,
            RolloverPhase::Draining | RolloverPhase::Recovering
        )
    }

    fn active_token(&self) -> Option<u64> {
        self.active.as_ref().map(|worker| worker.token)
    }

    fn active_callbacks(&self) -> usize {
        self.active
            .as_ref()
            .map_or(0, |worker| worker.callbacks.len())
    }

    async fn send_active(&self, frame: Vec<u8>) -> Result<(), SupervisorError> {
        let active = self
            .active
            .as_ref()
            .ok_or_else(|| SupervisorError::Contract("active worker is absent".to_owned()))?;
        active.send(frame).await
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
        match self.send_active(frame).await {
            Ok(()) => Ok(true),
            Err(error) => {
                self.handle_worker_loss_by_id(token, &error.to_string(), stdout)
                    .await?;
                Ok(false)
            }
        }
    }

    async fn send_worker(&self, token: u64, frame: Vec<u8>) -> Result<(), SupervisorError> {
        if let Some(active) = self.active.as_ref()
            && active.token == token
        {
            return active.send(frame).await;
        }
        if let Some(candidate) = self.candidate.as_ref()
            && candidate.worker.token == token
        {
            return candidate.worker.send(frame).await;
        }
        Err(SupervisorError::Contract(format!(
            "worker {token} is no longer owned"
        )))
    }

    fn internal_id(&mut self, token: u64, kind: &str) -> Result<RequestId, SupervisorError> {
        self.next_internal = self
            .next_internal
            .checked_add(1)
            .ok_or_else(|| SupervisorError::Contract("internal request ID exhausted".to_owned()))?;
        Ok(RequestId::text(format!(
            "io.libmcp/{token}/{kind}/{}",
            self.next_internal
        )))
    }

    fn next_callback_id(&mut self) -> Result<RequestId, SupervisorError> {
        self.next_callback = self
            .next_callback
            .checked_add(1)
            .ok_or_else(|| SupervisorError::Contract("callback request ID exhausted".to_owned()))?;
        Ok(RequestId::text(format!(
            "io.libmcp/callback/{}",
            self.next_callback
        )))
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

fn spawn_client_reader(events: mpsc::Sender<Event>, limit: FrameLimit) {
    let _reader = tokio::spawn(async move {
        let mut stdin = BufReader::new(tokio::io::stdin());
        loop {
            match crate::read_frame(&mut stdin, limit).await {
                Ok(FrameReadOutcome::Frame(payload)) => {
                    if events.send(Event::ClientFrame(payload)).await.is_err() {
                        return;
                    }
                }
                Ok(FrameReadOutcome::EndOfStream) => {
                    let _sent = events.send(Event::ClientEnd).await;
                    return;
                }
                Err(error) => {
                    let _sent = events.send(Event::ClientFault(error)).await;
                    return;
                }
            }
        }
    });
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
                && events.send(Event::CallbackFlushed(id)).await.is_err()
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
