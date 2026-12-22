//! Terminal lifetime and attachment registry.
//!
//! The registry is deliberately independent of a concrete PTY implementation.
//! The daemon's actor owns one instance and supplies output/exit observations;
//! this keeps all fencing, cursor and input-deduplication decisions in one
//! serial turn.
//!
//! The registry is also the terminal **grid authority**: every terminal owns one
//! [`VtScreen`], fed with the bytes the PTY produced and resized with the
//! terminal, so an attaching client is handed a complete semantic screen
//! checkpoint instead of a raw byte tail cut at an arbitrary boundary. The
//! bounded raw journal stays: it serves the incremental `Resume` suffix a
//! client feeds into the screen restored from the checkpoint.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{
    Mutex, MutexGuard, PoisonError,
    atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};
use usagi_core::domain::id::{ClientId, ConnectionId, OperationId, RequestId, TerminalRef};
use usagi_core::infrastructure::ipc::{TERMINAL_CHECKPOINT_REVISION, terminal_input_digest};
use usagi_core::usecase::vt_screen::{
    ActiveBuffer, CHECKPOINT_BYTES_MAX, COLS_MAX, ROWS_MAX, ScreenCellBudget, ScreenCheckpoint,
    VtScreen,
};

/// Maximum terminal bytes retained for attach/resync and incremental replay.
///
/// A JSON byte array can require four payload bytes per terminal byte. Keeping
/// this window at 64 KiB leaves ample room for the response envelope and
/// terminal identity inside the protocol's one MiB frame limit.
pub const MAX_RETAINED_OUTPUT_BYTES: usize = 64 * 1024;

/// Cells one terminal's screen may retain (both buffers' visible grid plus
/// their scrollback). This counts cell slots. Styles, row metadata and
/// serialized checkpoints are separate from the cell storage.
pub const SCREEN_CELLS_PER_TERMINAL_MAX: usize = 512 * 1024;

/// Process-local ceiling for the cells retained by every daemon-owned screen.
///
/// It is enforced on the terminal that just grew: that terminal is trimmed to
/// whatever the ceiling leaves after the other terminals' current retention, so
/// the process total stays at or below the ceiling. A newly registered terminal
/// adds only its visible grid. A second grid requires room at the mode switch.
pub const SCREEN_CELLS_AGGREGATE_MAX: usize = 2 * 1024 * 1024;

/// The part of [`SCREEN_CELLS_AGGREGATE_MAX`] scrollback may never occupy, so
/// it stays available to visible grids.
///
/// Without it a busy screen's history takes whatever the ceiling leaves, and
/// the grid a new terminal needs — or the larger grid a resize asks for — is
/// refused. A registry can reclaim history from its own screens, but the Agent
/// and generic terminal owners keep separate registries under this one
/// ceiling, so history held by one starved launches and resizes in the other.
/// Capping history at the ceiling minus this reserve makes admitting a grid
/// independent of who holds the history.
pub const SCREEN_CELLS_GRID_RESERVE: usize = 512 * 1024;

static RETENTION_DROPPED_BYTES: AtomicU64 = AtomicU64::new(0);
static RETENTION_COALESCED_BYTES: AtomicU64 = AtomicU64::new(0);
static SCREEN_TRIMMED_ROWS: AtomicU64 = AtomicU64::new(0);
static ALTERNATE_SCREEN_REFUSALS: AtomicU64 = AtomicU64::new(0);
static CHECKPOINT_TRIMMED_ROWS: AtomicU64 = AtomicU64::new(0);
static RETAINED_SCREEN_CELLS: AtomicU64 = AtomicU64::new(0);
/// The scrollback share of [`RETAINED_SCREEN_CELLS`].
static RETAINED_HISTORY_CELLS: AtomicU64 = AtomicU64::new(0);
/// Serializes process-shared screen growth from preflight through accounting.
/// Different terminal actors otherwise could both observe the same remaining
/// allowance and commit grids whose combined retention exceeds the ceiling.
static SCREEN_BUDGET_MUTATION: Mutex<()> = Mutex::new(());

/// Process-local terminal retention counters. Values are counts only and
/// never contain terminal output or identity data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputPipelineCounters {
    pub dropped_bytes: u64,
    pub coalesced_bytes: u64,
    /// Scrollback rows dropped from a screen to keep retention inside the
    /// per-terminal and process aggregate cell budgets.
    pub screen_trimmed_rows: u64,
    /// Alternate-screen requests refused because both grids could not fit.
    pub alternate_screen_refusals: u64,
    /// Scrollback rows dropped from a checkpoint payload to keep it inside the
    /// frame budget. The screen itself keeps those rows.
    pub checkpoint_trimmed_rows: u64,
    /// Cells currently retained by daemon-owned screens in this process.
    pub retained_screen_cells: u64,
}

#[must_use]
pub fn output_pipeline_counters() -> OutputPipelineCounters {
    OutputPipelineCounters {
        dropped_bytes: RETENTION_DROPPED_BYTES.load(Ordering::Relaxed),
        coalesced_bytes: RETENTION_COALESCED_BYTES.load(Ordering::Relaxed),
        screen_trimmed_rows: SCREEN_TRIMMED_ROWS.load(Ordering::Relaxed),
        alternate_screen_refusals: ALTERNATE_SCREEN_REFUSALS.load(Ordering::Relaxed),
        checkpoint_trimmed_rows: CHECKPOINT_TRIMMED_ROWS.load(Ordering::Relaxed),
        retained_screen_cells: RETAINED_SCREEN_CELLS.load(Ordering::Relaxed),
    }
}

/// The durable process state shared by every daemon-owned terminal.
///
/// Agent adapters (Antigravity/Claude/Codex) and the generic shell path differ only in
/// how they resolve a launch; once a `TerminalRef` is reserved, they use this
/// same lifecycle vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalRuntimeState {
    Reserved,
    Running,
    /// The previous owner and child are proved gone. History remains available
    /// for Agent resume, but this state holds no runtime capacity.
    Interrupted,
    /// The Agent was intentionally stopped to free concurrency while retaining
    /// an exact provider resume source.
    Sleeping,
    Exited,
    Reclaimed,
    ReconcileRequired(TerminalReconcileState),
    SpawnFailed,
}

impl TerminalRuntimeState {
    /// Whether a PTY may still belong to this runtime and requires termination
    /// before its workspace can be retired or its record removed.
    #[must_use]
    pub const fn requires_termination(self) -> bool {
        matches!(
            self,
            Self::Running
                | Self::ReconcileRequired(
                    TerminalReconcileState::SpawnAmbiguous
                        | TerminalReconcileState::PersistAfterSpawn
                        | TerminalReconcileState::OrphanRunning
                )
        )
    }
}

/// A fail-closed condition that must be reconciled, never replaced by spawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalReconcileState {
    SpawnAmbiguous,
    PersistAfterSpawn,
    IdentityUnknown,
    OrphanRunning,
    PersistAfterExit,
}

/// Result of spawning a terminal PTY.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnFailure {
    Definite,
    Ambiguous,
}

/// The effective terminal dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Geometry {
    pub cols: u16,
    pub rows: u16,
}

/// A point-in-time terminal view returned by attach and resync.
///
/// It holds both wire payloads: the legacy raw tail retained by the bounded
/// journal, and the semantic checkpoint of the authoritative screen. The
/// negotiated wire revision selects exactly one when the view is projected onto
/// the wire with [`into_frame`](Self::into_frame), so one frame never carries
/// both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub terminal: TerminalRef,
    pub revision: u64,
    /// Offset of the first byte in `replay`.
    pub base_offset: u64,
    pub output_offset: u64,
    pub geometry: Geometry,
    pub replay: Vec<u8>,
    /// The complete screen state at `output_offset`.
    pub screen: Box<ScreenCheckpoint>,
    pub exited: Option<i32>,
}

/// A terminal's retained output window and liveness, captured without building
/// a screen checkpoint.
///
/// It carries exactly the scalars a caller can learn from the bounded journal:
/// where the retained window starts, how many bytes the terminal has accepted,
/// and whether the child has exited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputWindow {
    /// Offset of the oldest byte the bounded journal still retains.
    pub base_offset: u64,
    /// Total bytes accepted for this terminal.
    pub output_offset: u64,
    /// The committed exit status once the child has exited.
    pub exited: Option<i32>,
}

/// Which snapshot payload a negotiated wire revision receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SnapshotWire {
    /// Generation 1 revision 1: the legacy raw byte tail. Kept for the
    /// migration window so an older client observes its existing contract.
    #[default]
    RawTail,
    /// Generation 1 revision 2: the semantic screen checkpoint.
    ScreenCheckpoint,
}

impl SnapshotWire {
    /// The payload a negotiated generation 1 revision receives.
    #[must_use]
    pub const fn for_revision(revision: u16) -> Self {
        if revision >= TERMINAL_CHECKPOINT_REVISION {
            Self::ScreenCheckpoint
        } else {
            Self::RawTail
        }
    }
}

/// One negotiated wire payload of a snapshot. Revision 1 carries the raw tail
/// `[base_offset, output_offset)`; revision 2 carries the checkpoint, which is
/// complete at `output_offset` and therefore has no tail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum SnapshotContent {
    RawTail { replay: Vec<u8> },
    Screen { screen: Box<ScreenCheckpoint> },
}

impl SnapshotContent {
    /// The raw tail, or `None` when this payload is a checkpoint.
    #[must_use]
    pub fn replay(&self) -> Option<&[u8]> {
        match self {
            Self::RawTail { replay } => Some(replay),
            Self::Screen { .. } => None,
        }
    }

    /// The semantic screen, or `None` when this payload is a raw tail.
    #[must_use]
    pub fn screen(&self) -> Option<&ScreenCheckpoint> {
        match self {
            Self::Screen { screen } => Some(screen),
            Self::RawTail { .. } => None,
        }
    }
}

/// A [`Snapshot`] narrowed to one negotiated wire revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotFrame {
    pub terminal: TerminalRef,
    pub revision: u64,
    pub base_offset: u64,
    pub output_offset: u64,
    pub geometry: Geometry,
    #[serde(flatten)]
    pub content: SnapshotContent,
    pub exited: Option<i32>,
}

impl Snapshot {
    /// Narrows this view to the payload the negotiated revision expects.
    ///
    /// A checkpoint represents the screen exactly at `output_offset`, so its
    /// frame reports `base_offset == output_offset`: the client resumes from
    /// there and never feeds a tail into a restored screen twice.
    #[must_use]
    pub fn into_frame(self, wire: SnapshotWire) -> SnapshotFrame {
        let (base_offset, content) = match wire {
            SnapshotWire::RawTail => (
                self.base_offset,
                SnapshotContent::RawTail {
                    replay: self.replay,
                },
            ),
            SnapshotWire::ScreenCheckpoint => (
                self.output_offset,
                SnapshotContent::Screen {
                    screen: self.screen,
                },
            ),
        };
        SnapshotFrame {
            terminal: self.terminal,
            revision: self.revision,
            base_offset,
            output_offset: self.output_offset,
            geometry: self.geometry,
            content,
            exited: self.exited,
        }
    }
}

/// A retained contiguous output segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Output {
    pub terminal: TerminalRef,
    pub start_offset: u64,
    pub end_offset: u64,
    pub data: Vec<u8>,
}

/// Events observed by an attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Output(Output),
    Exited {
        terminal: TerminalRef,
        revision: u64,
        final_output_offset: u64,
        status: i32,
    },
    ResyncRequired {
        terminal: TerminalRef,
    },
}

/// Result of atomically registering an attachment and taking its initial view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attached {
    pub subscription: u64,
    pub snapshot: Snapshot,
    /// The next input sequence expected for the attaching connection/client.
    ///
    /// `None` is used only by internal callers that do not carry a client
    /// identity. Wire-facing attach paths always populate this value.
    pub next_input_seq: Option<u64>,
}

impl Attached {
    /// Narrows the attached view to the negotiated wire revision.
    #[must_use]
    pub fn into_frame(self, wire: SnapshotWire) -> AttachedFrame {
        AttachedFrame {
            subscription: self.subscription,
            snapshot: self.snapshot.into_frame(wire),
            next_input_seq: self.next_input_seq,
        }
    }
}

/// An [`Attached`] narrowed to one negotiated wire revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttachedFrame {
    pub subscription: u64,
    pub snapshot: SnapshotFrame,
    /// Optional for backward-compatible generation-1 decoding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_input_seq: Option<u64>,
}

/// Result of an input write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum InputAck {
    Written,
    Failed,
    Ambiguous { applied_prefix: usize },
    Cached(Box<InputAck>),
}

/// A fakeable PTY writer.  The actual PTY adapter must return only after bytes
/// were accepted by the master endpoint.
pub trait PtyWriter {
    /// Selects the daemon-owned PTY that receives the following write.  Fake
    /// writers may ignore it; real multiplexing adapters use the full fenced
    /// terminal identity rather than a client-selected process handle.
    fn select_terminal(&mut self, _terminal: &TerminalRef) {}
    /// Resize the daemon-owned PTY. The default keeps existing injected writers
    /// focused on input semantics.
    ///
    /// # Errors
    ///
    /// Returns a safe PTY error when geometry cannot be applied.
    fn resize(
        &mut self,
        _terminal: &TerminalRef,
        _geometry: Geometry,
    ) -> Result<(), PtyWriteError> {
        Ok(())
    }
    /// Releases process-local transport ownership after the terminal exit has
    /// been committed. Implementations must fence the complete terminal
    /// identity and make repeated calls harmless.
    fn release(&mut self, _terminal: &TerminalRef) -> bool {
        false
    }
    /// # Errors
    ///
    /// Returns the number of bytes that may have reached the PTY on failure.
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), PtyWriteError>;
    /// Separates a programmatic prompt's text from its submitting carriage
    /// return, so the provider reads them as typed text followed by Enter
    /// rather than one pasted burst. Fake writers need no real-time gap.
    fn pause_before_submit(&mut self) {}
}

/// A write failure, including a prefix which may already have reached the PTY.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtyWriteError {
    pub applied_prefix: usize,
}

/// The authenticated input identity carried by one terminal-key command.
///
/// The three identities here are deliberately independent. `connection` and
/// `subscription` fence the *attachment* that may write; `input_seq` orders the
/// writes of one connection epoch's subscription; `operation` identifies the
/// logical input itself and therefore survives the connection that carried it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputRequest {
    pub subscription: u64,
    pub connection: ConnectionId,
    /// The producer's client incarnation. It is stable for one client process,
    /// so the durable operation ledger outlives any single connection.
    pub client: ClientId,
    pub request: RequestId,
    pub input_seq: u64,
    /// Producer-issued durable identity of this input. `None` is a peer that
    /// predates the ledger: it keeps the connection-local sequence contract and
    /// gets no cross-connection resolution.
    pub operation: Option<OperationId>,
}

/// Bounds for the durable input operation ledger.
///
/// Every dimension the ledger can grow along is bounded: how many operations one
/// client may keep, how many the process keeps in total, how many payload bytes
/// they hold, and how long a record survives. Exceeding a count or byte bound
/// releases the oldest records; exceeding the age bound releases records on the
/// next lookup or insert. A released record answers as unknown, never as success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputOperationBounds {
    pub max_operations: usize,
    pub max_operations_per_client: usize,
    pub max_bytes: usize,
    pub max_age_ms: u64,
}

impl Default for InputOperationBounds {
    fn default() -> Self {
        Self {
            max_operations: 4_096,
            max_operations_per_client: 256,
            max_bytes: 1024 * 1024,
            max_age_ms: 5 * 60 * 1000,
        }
    }
}

/// What the ledger knows about one presented operation identity.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OperationLookup {
    /// Never recorded (or already released): the caller may write it as new.
    Absent,
    /// Recorded for the same target and semantic content: replay this final.
    Recorded(InputAck),
    /// Recorded for a different target or different bytes: the identity is
    /// being reused for another meaning.
    Conflict,
}

/// One recorded terminal input operation and the bounds accounting it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InputOperationRecord {
    terminal: String,
    digest: String,
    ack: InputAck,
    bytes: usize,
    recorded_at_ms: u64,
}

/// A bounded, process-local ledger of terminal input operation finals, keyed by
/// client incarnation and producer operation identity.
///
/// It is deliberately *not* per attachment: a client that lost an acknowledgement
/// has also lost the subscription that carried it, so binding the outcome to the
/// attachment would make the outcome unreachable exactly when it is needed.
#[derive(Debug)]
struct InputOperationLedger {
    bounds: InputOperationBounds,
    records: HashMap<(ClientId, OperationId), (InputOperationRecord, u64)>,
    order: VecDeque<(ClientId, OperationId, u64)>,
    per_client_order: HashMap<ClientId, VecDeque<(OperationId, u64)>>,
    per_client_counts: HashMap<ClientId, usize>,
    next_seq: u64,
    bytes: usize,
}

impl InputOperationLedger {
    fn new(bounds: InputOperationBounds) -> Self {
        Self {
            bounds,
            records: HashMap::new(),
            order: VecDeque::new(),
            per_client_order: HashMap::new(),
            per_client_counts: HashMap::new(),
            next_seq: 0,
            bytes: 0,
        }
    }

    /// Releases every record older than the age bound. An aged-out record is
    /// indistinguishable from one never seen, which is why the client contract
    /// treats "unknown" as uncertainty rather than as permission to write again.
    fn expire(&mut self, now_ms: u64) {
        let max_age = self.bounds.max_age_ms;
        while let Some(&(client, op, seq)) = self.order.front() {
            let key = (client, op);
            let Some((record, _)) = self
                .records
                .get(&key)
                .filter(|(_, current_seq)| *current_seq == seq)
            else {
                self.order.pop_front();
                continue;
            };
            if now_ms.saturating_sub(record.recorded_at_ms) <= max_age {
                break;
            }
            self.order.pop_front();
            self.remove_record(&key);
            self.compact_client_order(client);
        }
    }

    fn remove_record(&mut self, key: &(ClientId, OperationId)) {
        if let Some((record, _)) = self.records.remove(key) {
            self.bytes = self.bytes.saturating_sub(record.bytes);
            let remaining = self
                .per_client_counts
                .remove(&key.0)
                .unwrap_or(0)
                .saturating_sub(1);
            if remaining > 0 {
                self.per_client_counts.insert(key.0, remaining);
            } else {
                self.per_client_order.remove(&key.0);
            }
        }
    }

    fn remove_record_if_seq(&mut self, key: &(ClientId, OperationId), seq: u64) {
        if self
            .records
            .get(key)
            .is_some_and(|(_, current_seq)| *current_seq == seq)
        {
            self.remove_record(key);
        }
    }

    fn compact_client_order(&mut self, client: ClientId) {
        let live = self.per_client(client);
        if let Some(queue) = self.per_client_order.get_mut(&client)
            && queue.len() > live.saturating_mul(2)
        {
            queue.retain(|&(op, seq)| {
                self.records
                    .get(&(client, op))
                    .is_some_and(|(_, current_seq)| *current_seq == seq)
            });
        }
    }

    fn compact_global_order(&mut self) {
        if self.order.len() > self.records.len().saturating_mul(2) {
            self.order.retain(|&(client, op, seq)| {
                self.records
                    .get(&(client, op))
                    .is_some_and(|(_, current_seq)| *current_seq == seq)
            });
        }
    }

    fn lookup(
        &mut self,
        client: ClientId,
        operation: OperationId,
        terminal: &str,
        digest: &str,
        now_ms: u64,
    ) -> OperationLookup {
        self.expire(now_ms);
        match self.records.get(&(client, operation)) {
            Some((record, _)) if record.terminal == terminal && record.digest == digest => {
                OperationLookup::Recorded(record.ack.clone())
            }
            Some(_) => OperationLookup::Conflict,
            None => OperationLookup::Absent,
        }
    }

    /// Reads a recorded final without asserting anything about the request that
    /// produced it. `None` means unknown: never seen, or already released.
    fn recorded(
        &mut self,
        client: ClientId,
        operation: OperationId,
        terminal: &str,
        now_ms: u64,
    ) -> Option<InputAck> {
        self.expire(now_ms);
        self.records
            .get(&(client, operation))
            .filter(|(record, _)| record.terminal == terminal)
            .map(|(record, _)| record.ack.clone())
    }

    fn record(
        &mut self,
        client: ClientId,
        operation: OperationId,
        record: InputOperationRecord,
        now_ms: u64,
    ) {
        self.expire(now_ms);
        if self.bounds.max_operations == 0 || self.bounds.max_operations_per_client == 0 {
            return;
        }
        let key = (client, operation);
        self.remove_record(&key);
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.bytes = self.bytes.saturating_add(record.bytes);
        self.records.insert(key, (record, seq));
        self.order.push_back((client, operation, seq));
        self.per_client_order
            .entry(client)
            .or_default()
            .push_back((operation, seq));
        *self.per_client_counts.entry(client).or_insert(0) += 1;
        self.enforce_bounds(client);
        self.compact_client_order(client);
        self.compact_global_order();
    }

    /// Releases oldest-first until every bound holds again.
    fn enforce_bounds(&mut self, client: ClientId) {
        while self.per_client(client) > self.bounds.max_operations_per_client
            && let Some((op, seq)) = self
                .per_client_order
                .get_mut(&client)
                .and_then(VecDeque::pop_front)
        {
            self.remove_record_if_seq(&(client, op), seq);
        }
        while (self.records.len() > self.bounds.max_operations
            || self.bytes > self.bounds.max_bytes)
            && let Some((owner, op, seq)) = self.order.pop_front()
        {
            self.remove_record_if_seq(&(owner, op), seq);
        }
    }

    fn per_client(&self, client: ClientId) -> usize {
        self.per_client_counts.get(&client).copied().unwrap_or(0)
    }
}

/// Registry failures are explicit so stale references never fall back to names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryError {
    /// The output cursor predates the bounded journal. The terminal identity
    /// remains valid, so the client must attach again and replace its screen.
    ResyncRequired,
    StaleTarget,
    UnknownSubscription,
    NotAttached,
    SequenceGap,
    IdempotencyExpired,
    /// One durable operation identity was presented for different bytes or a
    /// different terminal than the one it already records. The daemon writes
    /// nothing and never applies it to the other target.
    IdempotencyConflict,
    Exited,
    PtyResizeFailed,
    /// The requested visible grid cannot fit the per-terminal or process-wide
    /// screen budget. The registry rejects it before allocating cells or
    /// resizing the PTY.
    ScreenBudgetExceeded,
    /// The screen cannot be captured inside the frame budget even with all of
    /// its history dropped. The daemon emits no oversized frame and no partial
    /// screen; the client keeps its current state and retries.
    CheckpointUnavailable,
}

/// One connection-owned subscription to a terminal.
///
/// The client incarnation travels with it because the PTY viewport is shared
/// per *client*, not per connection: one TUI process opens several lanes
/// (per-request, terminal stream, poll pump) and every one of them declares the
/// same [`ClientId`], so the client is what identifies "one window" across them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Attachment {
    connection: ConnectionId,
    /// The client incarnation that took this attachment. Internal callers that
    /// attach without one contribute no viewport constraint.
    client: Option<ClientId>,
}

/// What one client asks of a shared terminal, and what it has already been told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClientViewport {
    /// The pane size this client asked the PTY to take. A client that attached
    /// without ever resizing states no requirement, so it never shrinks the
    /// terminal for the clients that did.
    requested: Option<Geometry>,
    /// The geometry of the last snapshot this client was handed (attach or
    /// resize). A client whose `seen` no longer matches the terminal's geometry
    /// is decoding output at the wrong width, so its next incremental poll is
    /// answered with [`RegistryError::ResyncRequired`] instead of bytes.
    seen: Geometry,
}

#[derive(Debug)]
struct Entry {
    reference: TerminalRef,
    revision: u64,
    geometry: Geometry,
    journal: VecDeque<Output>,
    retained_bytes: usize,
    next_offset: u64,
    exited: Option<i32>,
    attachments: BTreeMap<u64, Attachment>,
    /// Per-client viewports of the clients sharing this terminal. The PTY takes
    /// the per-dimension minimum of the requests, so no client is ever handed a
    /// screen larger than its own pane (#681).
    viewports: BTreeMap<ClientId, ClientViewport>,
    next_subscription: u64,
    /// Epoch-local input sequence ledgers.
    ///
    /// Keyed by the *connection* as well as the client, because `input_seq` is a
    /// per-connection-epoch ordering number: a client that reconnects restarts it
    /// at zero, so a ledger that outlived the connection would reject the first
    /// input after every reconnect as a stale sequence. Cross-connection identity
    /// lives in the separate operation ledger, keyed by client incarnation.
    inputs: BTreeMap<(ConnectionId, ClientId), InputLedger>,
    /// The authoritative decoded screen for this terminal. Every byte
    /// this registry accepts is fed to it, so a checkpoint never depends on
    /// where the bounded journal happens to start.
    screen: VtScreen,
    /// Cells this screen contributed to [`RETAINED_SCREEN_CELLS`] when it was
    /// last accounted for.
    screen_cells: usize,
    /// The scrollback share of `screen_cells`, as contributed to
    /// [`RETAINED_HISTORY_CELLS`].
    history_cells: usize,
}

impl Drop for Entry {
    fn drop(&mut self) {
        recount(&RETAINED_SCREEN_CELLS, self.screen_cells, 0);
        recount(&RETAINED_HISTORY_CELLS, self.history_cells, 0);
    }
}

#[derive(Debug, Default)]
struct InputLedger {
    next_seq: u64,
    // Keep a bounded, ordered result cache. A request ID fences retries from a
    // reused sequence on a different connection.
    entries: VecDeque<(u64, RequestId, InputAck)>,
}

/// A daemon-owned terminal registry.  Callers must serialize calls for a given
/// terminal (normally with a terminal actor).
#[derive(Debug)]
pub struct TerminalRegistry {
    entries: BTreeMap<String, Entry>,
    journal_limit: usize,
    input_cache_limit: usize,
    checkpoint_bytes_limit: usize,
    screen_cells_limit: usize,
    screen_cells_aggregate_limit: usize,
    screen_cells_grid_reserve: usize,
    /// Production registries share the process counter. Test-only budget
    /// overrides account this registry alone so parallel fixtures cannot spend
    /// one another's deliberately tiny ceilings.
    screen_cells_process_shared: bool,
    /// Cross-connection input operation finals. It lives beside `entries`
    /// instead of inside one, so reusing an operation identity for a second
    /// terminal is detected as a conflict rather than written twice.
    operations: InputOperationLedger,
}

impl TerminalRegistry {
    #[must_use]
    pub fn new(journal_limit: usize, input_cache_limit: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            journal_limit: journal_limit.min(MAX_RETAINED_OUTPUT_BYTES),
            input_cache_limit,
            checkpoint_bytes_limit: CHECKPOINT_BYTES_MAX,
            screen_cells_limit: SCREEN_CELLS_PER_TERMINAL_MAX,
            screen_cells_aggregate_limit: SCREEN_CELLS_AGGREGATE_MAX,
            screen_cells_grid_reserve: SCREEN_CELLS_GRID_RESERVE,
            screen_cells_process_shared: true,
            operations: InputOperationLedger::new(InputOperationBounds::default()),
        }
    }

    /// Overrides the durable input operation bounds.
    ///
    /// The defaults are [`InputOperationBounds::default`]; a smaller budget makes
    /// eviction and expiry observable without recording thousands of operations.
    #[must_use]
    pub fn with_input_operation_bounds(mut self, bounds: InputOperationBounds) -> Self {
        self.operations = InputOperationLedger::new(bounds);
        self
    }

    /// Overrides the serialized checkpoint budget.
    ///
    /// The default is [`CHECKPOINT_BYTES_MAX`], the largest payload a peer
    /// accepts and the value that keeps a snapshot inside the one MiB frame; a
    /// smaller budget only makes the trimming and fail-closed paths observable
    /// without building a multi-megabyte screen.
    #[must_use]
    pub const fn with_checkpoint_bytes_limit(mut self, bytes: usize) -> Self {
        self.checkpoint_bytes_limit = bytes;
        self
    }

    /// Overrides the screen retention budgets: what one terminal may retain and
    /// the ceiling its process shares.
    ///
    /// The defaults are [`SCREEN_CELLS_PER_TERMINAL_MAX`] and
    /// [`SCREEN_CELLS_AGGREGATE_MAX`]. A terminal keeps the smaller of its own
    /// budget and whatever the ceiling leaves after the other terminals'
    /// current retention, so a test can isolate either bound.
    #[must_use]
    #[cfg(test)]
    pub const fn with_screen_cell_budgets(
        mut self,
        per_terminal: usize,
        process_aggregate: usize,
    ) -> Self {
        self.screen_cells_limit = per_terminal;
        self.screen_cells_aggregate_limit = process_aggregate;
        self.screen_cells_grid_reserve = 0;
        self.screen_cells_process_shared = false;
        self
    }

    /// Overrides how much of the injected ceiling scrollback may not occupy.
    ///
    /// [`with_screen_cell_budgets`](Self::with_screen_cell_budgets) leaves no
    /// reserve so a test can fill its ceiling with history; this restores one
    /// at the test's scale.
    #[must_use]
    #[cfg(test)]
    pub const fn with_screen_grid_reserve(mut self, cells: usize) -> Self {
        self.screen_cells_grid_reserve = cells;
        self
    }

    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] when this terminal identity was
    /// already registered.
    pub fn register(
        &mut self,
        reference: TerminalRef,
        geometry: Geometry,
    ) -> Result<(), RegistryError> {
        let key = key(&reference);
        if self.entries.contains_key(&key) {
            return Err(RegistryError::StaleTarget);
        }
        let _screen_budget_guard = lock_screen_budget(self.screen_cells_process_shared);
        let (rows, cols) = screen_dimensions(geometry);
        self.make_room_for_grid(geometry, None);
        ensure_screen_geometry_fits(geometry, ActiveBuffer::Primary, self.screen_budgets(), 0)?;
        let screen = VtScreen::new(rows, cols);
        let screen_cells = screen.retained_cells();
        recount(&RETAINED_SCREEN_CELLS, 0, screen_cells);
        self.entries.insert(
            key,
            Entry {
                reference,
                revision: 0,
                geometry,
                journal: VecDeque::new(),
                retained_bytes: 0,
                next_offset: 0,
                exited: None,
                attachments: BTreeMap::new(),
                viewports: BTreeMap::new(),
                next_subscription: 1,
                inputs: BTreeMap::new(),
                screen,
                screen_cells,
                history_cells: 0,
            },
        );
        Ok(())
    }

    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] for a different generation or
    /// ownership scope.
    pub fn attach(
        &mut self,
        reference: &TerminalRef,
        connection: ConnectionId,
    ) -> Result<Attached, RegistryError> {
        self.attach_client(reference, connection, None, None)
    }

    /// Attaches on behalf of `client`, stating that client's viewport and
    /// recording what geometry it has now been shown.
    ///
    /// The viewport claim is stated here rather than by a separate request
    /// because it lives exactly as long as the attachment: a window that
    /// backgrounds a pane releases its claim, and the window that foregrounds
    /// one must state it again. Doing it in the same exclusive section as the
    /// capture also means the snapshot a client receives is already at the
    /// shared geometry its own claim produced (#681).
    fn attach_client(
        &mut self,
        reference: &TerminalRef,
        connection: ConnectionId,
        client: Option<(ClientId, &mut dyn PtyWriter)>,
        viewport: Option<Geometry>,
    ) -> Result<Attached, RegistryError> {
        let checkpoint_bytes_limit = self.checkpoint_bytes_limit;
        let _screen_budget_guard = lock_screen_budget(self.screen_cells_process_shared);
        let _ = self.entry(reference)?;
        let entry_key = key(reference);
        let client = if let Some((client, writer)) = client {
            {
                let entry = self
                    .entries
                    .get_mut(&entry_key)
                    .expect("attached entry belongs to this registry");
                let seen = entry.geometry;
                entry
                    .viewports
                    .entry(client)
                    .and_modify(|held| held.requested = viewport.or(held.requested))
                    .or_insert(ClientViewport {
                        requested: viewport,
                        seen,
                    });
            }
            self.reconcile_key(&entry_key, Some(&client), writer);
            Some(client)
        } else {
            None
        };
        let entry = self
            .entries
            .get_mut(&entry_key)
            .expect("attached entry belongs to this registry");
        let existing = entry
            .attachments
            .iter()
            .find_map(|(subscription, attachment)| {
                (attachment.connection == connection).then_some(*subscription)
            });
        let snapshot = snapshot(entry, checkpoint_bytes_limit)?;
        // The client leaves with a screen at this geometry, so it is no longer
        // out of date with the shared PTY even if a peer moved it earlier.
        if let Some(client) = client {
            let geometry = entry.geometry;
            entry
                .viewports
                .entry(client)
                .and_modify(|held| held.seen = geometry);
        }
        // Capture before the subscription is recorded: a snapshot the client
        // cannot be handed must not leave an attachment behind.
        let subscription = existing.unwrap_or_else(|| {
            let subscription = entry.next_subscription;
            entry.next_subscription += 1;
            entry
                .attachments
                .insert(subscription, Attachment { connection, client });
            subscription
        });
        Ok(Attached {
            subscription,
            snapshot,
            next_input_seq: None,
        })
    }

    /// Atomically attaches and reports the daemon ledger position for this
    /// connection/client pair. A missing ledger starts at zero.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] for a different generation or
    /// ownership scope.
    pub fn attach_for_client(
        &mut self,
        reference: &TerminalRef,
        connection: ConnectionId,
        client: ClientId,
        viewport: Option<Geometry>,
        writer: &mut dyn PtyWriter,
    ) -> Result<Attached, RegistryError> {
        let mut attached =
            self.attach_client(reference, connection, Some((client, writer)), viewport)?;
        let entry = self.entry(reference)?;
        attached.next_input_seq = Some(
            entry
                .inputs
                .get(&(connection, client))
                .map_or(0, |ledger| ledger.next_seq),
        );
        Ok(attached)
    }

    /// # Errors
    ///
    /// Returns [`RegistryError::UnknownSubscription`] unless this connection
    /// owns the exact subscription.
    pub fn detach(
        &mut self,
        reference: &TerminalRef,
        subscription: u64,
        connection: ConnectionId,
        writer: &mut dyn PtyWriter,
    ) -> Result<(), RegistryError> {
        let _screen_budget_guard = lock_screen_budget(self.screen_cells_process_shared);
        let entry_key = {
            let entry = self.entry_mut(reference)?;
            match entry.attachments.get(&subscription) {
                Some(attachment) if attachment.connection == connection => {
                    entry.attachments.remove(&subscription);
                    key(reference)
                }
                _ => return Err(RegistryError::UnknownSubscription),
            }
        };
        // The window that was holding the shared viewport down is gone.
        self.reconcile_key(&entry_key, None, writer);
        Ok(())
    }

    /// Releases only this connection's subscriptions.  It intentionally leaves
    /// the PTY, output journal and process ownership alive.
    pub fn disconnect(&mut self, connection: ConnectionId, writer: &mut dyn PtyWriter) {
        let _screen_budget_guard = lock_screen_budget(self.screen_cells_process_shared);
        let mut reconcile = Vec::new();
        for (entry_key, entry) in &mut self.entries {
            let before = entry.attachments.len();
            entry
                .attachments
                .retain(|_, attachment| attachment.connection != connection);
            // A window that went away stops constraining the terminals it shared.
            if entry.attachments.len() != before {
                reconcile.push(entry_key.clone());
            }
            // The epoch-local sequence ledger dies with its connection, exactly
            // as the client's `input_seq` restarts on a fresh transport. Durable
            // operation finals are unaffected: they are what a reconnecting
            // client still has to be able to resolve.
            entry.inputs.retain(|(owner, _), _| *owner != connection);
        }
        for entry_key in reconcile {
            self.reconcile_key(&entry_key, None, writer);
        }
    }

    /// Releases every connection-local attachment and input epoch which is no
    /// longer present in the daemon's bounded live-connection census.
    ///
    /// This is the bulk form of [`Self::disconnect`]. It lets the composition
    /// root coalesce an arbitrary number of historical disconnect notifications
    /// into one sweep without retaining one queue item per old connection.
    pub fn retain_live_connections(
        &mut self,
        live: &BTreeSet<ConnectionId>,
        writer: &mut dyn PtyWriter,
    ) {
        let _screen_budget_guard = lock_screen_budget(self.screen_cells_process_shared);
        let mut reconcile = Vec::new();
        for (entry_key, entry) in &mut self.entries {
            let before = entry.attachments.len();
            entry
                .attachments
                .retain(|_, attachment| live.contains(&attachment.connection));
            if entry.attachments.len() != before {
                reconcile.push(entry_key.clone());
            }
            entry.inputs.retain(|(owner, _), _| live.contains(owner));
        }
        for entry_key in reconcile {
            self.reconcile_key(&entry_key, None, writer);
        }
    }

    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] when the terminal is not owned by
    /// this registry.
    ///
    /// # Panics
    ///
    /// Panics only if an internal retained-byte accounting invariant is broken.
    pub fn append_output(
        &mut self,
        reference: &TerminalRef,
        data: Vec<u8>,
    ) -> Result<Output, RegistryError> {
        self.append_output_with_replies(reference, data)
            .map(|(output, _)| output)
    }

    /// Applies PTY output and also returns terminal-protocol replies for the
    /// daemon-owned PTY endpoint. Replies are not user input and therefore do
    /// not enter the client input ledger.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] when the terminal is not owned by
    /// this registry.
    ///
    /// # Panics
    ///
    /// Panics only if the internal retained-byte accounting invariant is
    /// broken.
    pub fn append_output_with_replies(
        &mut self,
        reference: &TerminalRef,
        data: Vec<u8>,
    ) -> Result<(Output, Vec<u8>), RegistryError> {
        let limit = self.journal_limit;
        let _screen_budget_guard = lock_screen_budget(self.screen_cells_process_shared);
        let budgets = self.screen_budgets();
        let entry = self.entry_mut(reference)?;
        // The screen is the authority: it sees every accepted byte, including
        // the bytes the bounded journal is about to drop.
        let (replies, events) = entry
            .screen
            .advance_with_budget(&data, budgets.for_entry(entry));
        SCREEN_TRIMMED_ROWS.fetch_add(counted(events.trimmed_rows), Ordering::Relaxed);
        account_screen(entry);
        // A client replaying this DECSET would enter a buffer the authority
        // could not allocate. Fence the chunk like a journal overflow so the
        // next poll resumes from a matching screen and decoder checkpoint.
        let limit = if events.alternate_refusals > 0 {
            ALTERNATE_SCREEN_REFUSALS
                .fetch_add(counted(events.alternate_refusals), Ordering::Relaxed);
            0
        } else {
            limit
        };
        let start_offset = entry.next_offset;
        entry.next_offset += data.len() as u64;
        let output = Output {
            terminal: entry.reference.clone(),
            start_offset,
            end_offset: entry.next_offset,
            data,
        };
        if output.data.len() >= limit {
            let dropped = entry
                .retained_bytes
                .saturating_add(output.data.len().saturating_sub(limit));
            RETENTION_DROPPED_BYTES.fetch_add(
                u64::try_from(dropped).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
            entry.journal.clear();
            entry.retained_bytes = limit;
            if limit != 0 {
                entry.journal.push_back(Output {
                    terminal: output.terminal.clone(),
                    start_offset: output.end_offset - limit as u64,
                    end_offset: output.end_offset,
                    data: output.data[output.data.len() - limit..].to_vec(),
                });
            }
        } else {
            entry.retained_bytes += output.data.len();
            if let Some(tail) = entry.journal.back_mut() {
                tail.end_offset = output.end_offset;
                tail.data.extend_from_slice(&output.data);
                RETENTION_COALESCED_BYTES.fetch_add(
                    u64::try_from(output.data.len()).unwrap_or(u64::MAX),
                    Ordering::Relaxed,
                );
            } else {
                entry.journal.push_back(output.clone());
            }
            if entry.retained_bytes > limit {
                let overflow = entry.retained_bytes - limit;
                let front = entry
                    .journal
                    .front_mut()
                    .expect("retained output has a journal segment");
                front.data.drain(..overflow);
                front.start_offset += overflow as u64;
                entry.retained_bytes -= overflow;
                RETENTION_DROPPED_BYTES.fetch_add(
                    u64::try_from(overflow).unwrap_or(u64::MAX),
                    Ordering::Relaxed,
                );
            }
        }
        Ok((output, replies))
    }

    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] when the reference is stale, or
    /// [`RegistryError::ResyncRequired`] when the cursor has fallen out of the
    /// bounded journal.
    pub fn replay_from(
        &self,
        reference: &TerminalRef,
        offset: u64,
        client: Option<&ClientId>,
    ) -> Result<Vec<Output>, RegistryError> {
        let entry = self.entry(reference)?;
        // A peer moved the shared viewport since this client was last handed a
        // screen, so the bytes after its cursor were produced for a different
        // grid. Feeding them into the client's stale screen is exactly what
        // corrupts a second window's display, so the incremental lane fails
        // closed to the atomic reattach the client already implements (#681).
        if client
            .and_then(|client| entry.viewports.get(client))
            .is_some_and(|viewport| viewport.seen != entry.geometry)
        {
            return Err(RegistryError::ResyncRequired);
        }
        let oldest = entry
            .journal
            .front()
            .map_or(entry.next_offset, |segment| segment.start_offset);
        if offset < oldest || offset > entry.next_offset {
            return Err(RegistryError::ResyncRequired);
        }
        Ok(entry
            .journal
            .iter()
            .filter(|segment| segment.end_offset > offset)
            .map(|segment| {
                if segment.start_offset >= offset {
                    return segment.clone();
                }
                let remaining = usize::try_from(segment.end_offset - offset).unwrap_or(0);
                let consumed = segment.data.len().saturating_sub(remaining);
                Output {
                    terminal: segment.terminal.clone(),
                    start_offset: offset,
                    end_offset: segment.end_offset,
                    data: segment.data[consumed..].to_vec(),
                }
            })
            .collect())
    }

    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] for a non-current terminal.
    pub fn resize(
        &mut self,
        reference: &TerminalRef,
        geometry: Geometry,
        client: Option<&ClientId>,
        writer: &mut dyn PtyWriter,
    ) -> Result<Snapshot, RegistryError> {
        // Hold the registry's exclusive borrow across preflight, effect, and
        // commit. The terminal actor mutex then keeps exit/replacement from
        // racing an already validated resize, so a client observes either the
        // old or the new geometry with its matching revision, never a mix.
        let checkpoint_bytes_limit = self.checkpoint_bytes_limit;
        let _screen_budget_guard = lock_screen_budget(self.screen_cells_process_shared);
        let entry_key = key(reference);
        let (previous, target) = {
            let entry = self.entry_mut(reference)?;
            if entry.exited.is_some() {
                return Err(RegistryError::Exited);
            }
            let previous = entry.geometry;
            // The request states what this window wants; the terminal takes the
            // smallest request among the windows sharing it, so this is a request
            // and not a command (#681).
            if let Some(client) = client {
                entry
                    .viewports
                    .entry(*client)
                    .and_modify(|viewport| viewport.requested = Some(geometry))
                    .or_insert(ClientViewport {
                        requested: Some(geometry),
                        seen: entry.geometry,
                    });
                prune_viewports(entry, Some(client));
            }
            // With windows attached, their shared minimum decides; with none — an
            // internal caller on a terminal nobody is watching — the request stands.
            let target = requested_geometry(entry).unwrap_or(geometry);
            (previous, target)
        };
        if target != previous {
            self.make_room_for_grid(target, Some(&entry_key));
            let budgets = self.screen_budgets();
            let entry = self.entry(reference)?;
            ensure_screen_geometry_fits(
                target,
                entry.screen.active_buffer(),
                budgets,
                entry.screen_cells,
            )?;
            writer
                .resize(reference, target)
                .map_err(|_| RegistryError::PtyResizeFailed)?;
            let entry = self.entry_mut(reference)?;
            commit_geometry(entry, target, budgets);
        }
        let entry = self.entry_mut(reference)?;
        let committed = entry.geometry;
        if let Some(client) = client
            && let Some(viewport) = entry.viewports.get_mut(client)
        {
            // A client that was already current stays current: it reshapes its
            // own screen exactly as this commit reshaped the authority. A client
            // whose screen predates a *peer's* commit is not made current by
            // asking a question — it never saw that reshape, so its resync
            // marker stays and its next poll still sends it for a fresh screen.
            if viewport.seen == previous {
                viewport.seen = committed;
            }
        }
        snapshot(entry, checkpoint_bytes_limit)
    }

    /// # Errors
    ///
    /// Returns a fencing, attachment, or input-sequencing error without
    /// writing any bytes.
    pub fn write_input(
        &mut self,
        reference: &TerminalRef,
        input: InputRequest,
        bytes: &[u8],
        now_ms: u64,
        writer: &mut dyn PtyWriter,
    ) -> Result<InputAck, RegistryError> {
        let input_cache_limit = self.input_cache_limit;
        let target = key(reference);
        // Resolve the durable identity first. A client whose acknowledgement was
        // lost reconnects with a *new* connection and a *new* subscription, so
        // requiring the attachment before consulting the ledger is exactly what
        // made an existing outcome unreachable.
        let digest = terminal_input_digest(&target, bytes);
        if let Some(operation) = input.operation {
            match self
                .operations
                .lookup(input.client, operation, &target, &digest, now_ms)
            {
                OperationLookup::Recorded(ack) => {
                    // The terminal identity must still fence, but neither the
                    // attachment nor the exit state may turn a recorded final
                    // into a different answer.
                    self.entry(reference)?;
                    return Ok(InputAck::Cached(Box::new(ack)));
                }
                OperationLookup::Conflict => return Err(RegistryError::IdempotencyConflict),
                OperationLookup::Absent => {}
            }
        }
        let entry = self.entry_mut(reference)?;
        if entry
            .attachments
            .get(&input.subscription)
            .map(|attachment| attachment.connection)
            != Some(input.connection)
        {
            return Err(RegistryError::NotAttached);
        }
        if entry.exited.is_some() {
            return Err(RegistryError::Exited);
        }
        let ledger = entry
            .inputs
            .entry((input.connection, input.client))
            .or_default();
        if input.input_seq < ledger.next_seq {
            return ledger
                .entries
                .iter()
                .find(|(seq, id, _)| *seq == input.input_seq && *id == input.request)
                .map(|(_, _, ack)| InputAck::Cached(Box::new(ack.clone())))
                .ok_or(RegistryError::IdempotencyExpired);
        }
        if input.input_seq > ledger.next_seq {
            return Err(RegistryError::SequenceGap);
        }
        let ack = match writer.write_all(bytes) {
            Ok(()) => InputAck::Written,
            Err(error) if error.applied_prefix == 0 => InputAck::Failed,
            Err(error) => InputAck::Ambiguous {
                applied_prefix: error.applied_prefix,
            },
        };
        ledger.next_seq += 1;
        ledger
            .entries
            .push_back((input.input_seq, input.request, ack.clone()));
        while ledger.entries.len() > input_cache_limit {
            ledger.entries.pop_front();
        }
        if let Some(operation) = input.operation {
            self.operations.record(
                input.client,
                operation,
                InputOperationRecord {
                    terminal: target,
                    digest,
                    ack: ack.clone(),
                    bytes: bytes.len(),
                    recorded_at_ms: now_ms,
                },
                now_ms,
            );
        }
        Ok(ack)
    }

    /// Applies an explicit user clear to the authoritative primary screen.
    /// The PTY still receives the original control byte; this mutation only
    /// makes future attach checkpoints agree with the client that initiated it.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] when `reference` is not owned by
    /// this registry.
    pub fn clear_primary_for_user(
        &mut self,
        reference: &TerminalRef,
    ) -> Result<bool, RegistryError> {
        let _screen_budget_guard = lock_screen_budget(self.screen_cells_process_shared);
        let entry = self.entry_mut(reference)?;
        let cleared = entry.screen.clear_primary_for_user();
        if cleared {
            RETENTION_DROPPED_BYTES.fetch_add(counted(entry.retained_bytes), Ordering::Relaxed);
            entry.journal.clear();
            entry.retained_bytes = 0;
            account_screen(entry);
        }
        Ok(cleared)
    }

    /// Reads the recorded final of one durable input operation without writing.
    ///
    /// `Ok(None)` is a typed unknown: the operation was never recorded here, or
    /// the bounded ledger already released it. It is deliberately not an error
    /// and deliberately not permission to write the bytes again.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] for a non-current terminal. An
    /// exited terminal still answers, because the input it recorded happened
    /// before the exit.
    pub fn input_outcome(
        &mut self,
        reference: &TerminalRef,
        client: ClientId,
        operation: OperationId,
        now_ms: u64,
    ) -> Result<Option<InputAck>, RegistryError> {
        self.entry(reference)?;
        Ok(self
            .operations
            .recorded(client, operation, &key(reference), now_ms))
    }

    /// Commits exit only after the caller has drained PTY output into the journal.
    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] for a non-current terminal.
    pub fn exited(&mut self, reference: &TerminalRef, status: i32) -> Result<Event, RegistryError> {
        let entry = self.entry_mut(reference)?;
        entry.exited = Some(status);
        entry.revision += 1;
        Ok(Event::Exited {
            terminal: entry.reference.clone(),
            revision: entry.revision,
            final_output_offset: entry.next_offset,
            status,
        })
    }

    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] for a non-current terminal, or
    /// [`RegistryError::CheckpointUnavailable`] when the screen does not fit the
    /// frame budget.
    pub fn snapshot(&self, reference: &TerminalRef) -> Result<Snapshot, RegistryError> {
        snapshot(self.entry(reference)?, self.checkpoint_bytes_limit)
    }

    /// The committed exit status of a terminal, without capturing a screen.
    ///
    /// The incremental `Resume` path only needs liveness, so it must not pay for
    /// a checkpoint on every poll.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] for a non-current terminal.
    pub fn exit_status(&self, reference: &TerminalRef) -> Result<Option<i32>, RegistryError> {
        Ok(self.entry(reference)?.exited)
    }

    /// The retained output window and liveness of a terminal, without capturing
    /// a screen.
    ///
    /// Every caller that needs only offsets must use this instead of
    /// [`snapshot`](Self::snapshot): a snapshot builds a complete semantic
    /// checkpoint and measures its serialized size, which is proportional to the
    /// retained screen. Paying that to read an integer offset would cost a full
    /// screen capture on **every** accepted PTY chunk and on every tombstone of
    /// every inventory query.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::StaleTarget`] for a non-current terminal.
    pub fn output_window(&self, reference: &TerminalRef) -> Result<OutputWindow, RegistryError> {
        let entry = self.entry(reference)?;
        Ok(OutputWindow {
            base_offset: base_offset(entry),
            output_offset: entry.next_offset,
            exited: entry.exited,
        })
    }

    /// Bytes this terminal's bounded output journal currently retains.
    ///
    /// Aggregate retention accounting (#526) charges a final for what its
    /// tombstone actually holds, so an unknown or stale terminal is charged
    /// nothing rather than an assumed worst case.
    #[must_use]
    pub fn retained_bytes(&self, reference: &TerminalRef) -> u64 {
        self.entry(reference).map_or(0, |entry| {
            u64::try_from(entry.retained_bytes).unwrap_or(u64::MAX)
        })
    }

    /// Whether any connection still holds a subscription to this terminal. A
    /// client draining the final replay of an exited terminal keeps it here, so
    /// retention can protect it from collection while it is being read.
    #[must_use]
    pub fn is_attached(&self, reference: &TerminalRef) -> bool {
        self.entry(reference)
            .is_ok_and(|entry| !entry.attachments.is_empty())
    }

    /// Drops a collected terminal's journal, screen, and attachments, releasing
    /// its retained bytes and screen cells. Forgetting an unknown or stale
    /// terminal is a no-op, so a retried collection cannot remove another
    /// incarnation.
    pub fn forget(&mut self, reference: &TerminalRef) -> bool {
        let _screen_budget_guard = lock_screen_budget(self.screen_cells_process_shared);
        if self.entry(reference).is_err() {
            return false;
        }
        let removed = self.entries.remove(&key(reference));
        let existed = removed.is_some();
        drop(removed);
        existed
    }

    /// Drops a terminal's scrollback, retained output journal, attachments,
    /// viewports, and connection-local input ledgers while keeping its visible
    /// grids and cross-connection durable operation ledger, returning the cells
    /// handed back to the screen budget.
    ///
    /// A slept Agent has no process left to extend its history and no client
    /// can attach to it, yet its screen and journal would otherwise keep that
    /// history charged against the process budgets until the record is
    /// collected. The grids stay so the last screen remains inspectable. An
    /// unknown or stale terminal releases nothing.
    pub fn release_history(&mut self, reference: &TerminalRef) -> usize {
        let _screen_budget_guard = lock_screen_budget(self.screen_cells_process_shared);
        let Ok(entry) = self.entry_mut(reference) else {
            return 0;
        };
        if entry.retained_bytes > 0 {
            RETENTION_DROPPED_BYTES.fetch_add(counted(entry.retained_bytes), Ordering::Relaxed);
            entry.retained_bytes = 0;
        }
        entry.journal.clear();
        entry.journal.shrink_to_fit();
        entry.attachments.clear();
        entry.viewports.clear();
        entry.inputs.clear();
        let before = entry.screen_cells;
        let dropped = entry.screen.trim_to_cells(0);
        SCREEN_TRIMMED_ROWS.fetch_add(counted(dropped), Ordering::Relaxed);
        before.saturating_sub(account_screen(entry))
    }

    /// Cells this registry is holding, independent of the process aggregate.
    ///
    /// A test that asserts "this operation allocated nothing" has to read the
    /// registry rather than the process counter: libtest runs every test in one
    /// process, so a neighbouring fixture registering a screen moves the process
    /// number under the assertion and fails a test that did nothing wrong.
    #[must_use]
    pub fn retained_screen_cells(&self) -> u64 {
        self.entries
            .values()
            .map(|entry| counted(entry.screen_cells))
            .sum()
    }

    /// Applies the shared viewport policy to one existing entry: resolves the
    /// per-dimension minimum of attached clients, reclaims scrollback only for
    /// a geometry change that actually happens, and reads fresh screen budgets
    /// so multi-terminal sweeps cannot breach the process ceiling.
    ///
    /// A geometry that did not move commits nothing: no PTY call, no revision,
    /// and therefore no resync for the clients already at that size. A PTY that
    /// refuses the new size leaves the committed geometry untouched, so the
    /// next reconcile tries again rather than letting clients decode at a size
    /// the PTY never took.
    fn reconcile_key(
        &mut self,
        entry_key: &str,
        requester: Option<&ClientId>,
        writer: &mut dyn PtyWriter,
    ) {
        let target = {
            let entry = self
                .entries
                .get_mut(entry_key)
                .expect("reconciled entry belongs to this registry");
            if entry.exited.is_some() {
                return;
            }
            // `requester` is the client being served right now. Its attachment is
            // recorded only after the snapshot it is about to receive is captured, so
            // without this it would prune the very claim this call is applying.
            prune_viewports(entry, requester);
            match requested_geometry(entry) {
                Some(geometry) if geometry != entry.geometry => geometry,
                _ => return,
            }
        };
        let reference = self.entries[entry_key].reference.clone();
        self.make_room_for_grid(target, Some(entry_key));
        let budgets = self.screen_budgets();
        let entry = self
            .entries
            .get_mut(entry_key)
            .expect("reconciled entry belongs to this registry");
        if ensure_screen_geometry_fits(
            target,
            entry.screen.active_buffer(),
            budgets,
            entry.screen_cells,
        )
        .is_err()
        {
            return;
        }
        if writer.resize(&reference, target).is_err() {
            return;
        }
        commit_geometry(entry, target, budgets);
    }

    /// Reclaims scrollback from this registry's other screens when `geometry`'s
    /// visible grid does not fit what the process ceiling leaves.
    ///
    /// `resized_key` is the live entry taking the grid, or `None` for a
    /// registration. Its own cells are replaced rather than added, and its own
    /// history never stands in the way of its grid, so it neither counts
    /// against the allowance nor pays.
    ///
    /// History is capped below the ceiling by the grid reserve, but past that
    /// reserve a grid still has to displace history. Exited screens are kept
    /// until retention evicts them, so without this, repeated Agent launches
    /// left history nobody is reading in the way of every later launch, and a
    /// freshly launched pane could not grow from its initial grid to its
    /// window. Exited screens give up their history first, then live screens no
    /// window is attached to, then the ones somebody is looking at; within each
    /// group the largest pays first. No visible grid is touched, so a screen
    /// stays drawable.
    fn make_room_for_grid(&mut self, geometry: Geometry, resized_key: Option<&str>) {
        let resized = resized_key.and_then(|entry_key| self.entries.get(entry_key));
        let own_cells = resized.map_or(0, |entry| entry.screen_cells);
        let buffer = resized.map_or(ActiveBuffer::Primary, |entry| entry.screen.active_buffer());
        let budgets = self.screen_budgets();
        let visible = counted(visible_grid_cells(geometry, buffer));
        let elsewhere = budgets.retained_cells.saturating_sub(counted(own_cells));
        let available = counted(budgets.process_aggregate).saturating_sub(elsewhere);
        if visible <= available || visible > counted(budgets.per_terminal) {
            return;
        }
        let mut order = self
            .entries
            .iter()
            .filter(|(key, _)| resized_key != Some(key.as_str()))
            .map(|(key, entry)| {
                (
                    entry.exited.is_none(),
                    !entry.attachments.is_empty(),
                    std::cmp::Reverse(entry.screen_cells),
                    key.clone(),
                )
            })
            .collect::<Vec<_>>();
        order.sort();
        let mut remaining = visible - available;
        for (_, _, _, key) in order {
            if remaining == 0 {
                break;
            }
            // The keys were read from this map under the same `&mut self`.
            let entry = self
                .entries
                .get_mut(&key)
                .expect("reclaim order lists this registry's own entries");
            let before = entry.screen_cells;
            let target = usize::try_from(counted(before).saturating_sub(remaining)).unwrap_or(0);
            let dropped = entry.screen.trim_to_cells(target);
            SCREEN_TRIMMED_ROWS.fetch_add(counted(dropped), Ordering::Relaxed);
            let after = account_screen(entry);
            remaining = remaining.saturating_sub(counted(before.saturating_sub(after)));
        }
    }

    fn screen_budgets(&self) -> ScreenBudgets {
        ScreenBudgets {
            per_terminal: self.screen_cells_limit,
            process_aggregate: self.screen_cells_aggregate_limit,
            history: self
                .screen_cells_aggregate_limit
                .saturating_sub(self.screen_cells_grid_reserve),
            retained_cells: if self.screen_cells_process_shared {
                RETAINED_SCREEN_CELLS.load(Ordering::Relaxed)
            } else {
                self.retained_screen_cells()
            },
            retained_history: if self.screen_cells_process_shared {
                RETAINED_HISTORY_CELLS.load(Ordering::Relaxed)
            } else {
                self.entries
                    .values()
                    .map(|entry| counted(entry.history_cells))
                    .sum()
            },
        }
    }

    fn entry(&self, reference: &TerminalRef) -> Result<&Entry, RegistryError> {
        self.entries
            .get(&key(reference))
            .filter(|entry| entry.reference.fences(reference))
            .ok_or(RegistryError::StaleTarget)
    }
    fn entry_mut(&mut self, reference: &TerminalRef) -> Result<&mut Entry, RegistryError> {
        self.entries
            .get_mut(&key(reference))
            .filter(|entry| entry.reference.fences(reference))
            .ok_or(RegistryError::StaleTarget)
    }
}

fn key(reference: &TerminalRef) -> String {
    reference.terminal_id.as_str()
}

/// Drops the viewports of clients that no longer hold an attachment, keeping
/// `requester` — the client being served right now, whose attachment may not be
/// recorded yet, or which is stating a viewport on a different lane than the one
/// its attachment lives on.
///
/// A claim lives exactly as long as the attachment that stated it, so this is
/// what makes a window that closed — or merely backgrounded the pane — stop
/// holding the terminal down. It also bounds the map by the number of windows
/// actually sharing the terminal, plus the one being served.
fn prune_viewports(entry: &mut Entry, requester: Option<&ClientId>) {
    let attached: std::collections::BTreeSet<ClientId> = entry
        .attachments
        .values()
        .filter_map(|attachment| attachment.client)
        .collect();
    entry
        .viewports
        .retain(|client, _| attached.contains(client) || requester == Some(client));
}

/// The per-dimension minimum of what the clients sharing this terminal asked
/// for, or `None` when nobody stated a viewport.
fn requested_geometry(entry: &Entry) -> Option<Geometry> {
    entry
        .viewports
        .values()
        .filter_map(|viewport| viewport.requested)
        .reduce(|left, right| Geometry {
            cols: left.cols.min(right.cols),
            rows: left.rows.min(right.rows),
        })
}

/// Commits a geometry the PTY has already accepted: it advances the revision
/// that fences client snapshots and reshapes the decoded cells rather than
/// replaying historical control bytes at the new width.
fn commit_geometry(entry: &mut Entry, geometry: Geometry, budgets: ScreenBudgets) {
    entry.geometry = geometry;
    entry.revision += 1;
    let (rows, cols) = screen_dimensions(geometry);
    let dropped = entry
        .screen
        .resize_with_budget(rows, cols, budgets.for_entry(entry));
    SCREEN_TRIMMED_ROWS.fetch_add(counted(dropped), Ordering::Relaxed);
    account_screen(entry);
}

/// The screen dimensions a wire geometry maps to, clamped to the checkpoint's
/// bounds so a forged or absurd geometry cannot drive a huge grid allocation.
/// The IPC boundary rejects such a geometry outright; this keeps the authority
/// bounded regardless of the caller.
fn screen_dimensions(geometry: Geometry) -> (usize, usize) {
    (
        usize::from(geometry.rows).clamp(1, ROWS_MAX as usize),
        usize::from(geometry.cols).clamp(1, COLS_MAX as usize),
    )
}

/// Cells required for the non-reclaimable visible grid(s) at `geometry`.
///
/// While the alternate screen is active, [`VtScreen::resize`] resizes both the
/// active alternate grid and the saved primary grid, and neither can be trimmed
/// by scrollback eviction.
fn visible_grid_cells(geometry: Geometry, buffer: ActiveBuffer) -> usize {
    let (rows, cols) = screen_dimensions(geometry);
    let grids = match buffer {
        ActiveBuffer::Primary => 1,
        ActiveBuffer::Alternate => 2,
    };
    rows.saturating_mul(cols).saturating_mul(grids)
}

fn counted(cells: usize) -> u64 {
    u64::try_from(cells).unwrap_or(u64::MAX)
}

/// Moves a process counter from what an entry last contributed to what it
/// holds now.
fn recount(counter: &AtomicU64, previous: usize, current: usize) {
    if current >= previous {
        counter.fetch_add(counted(current - previous), Ordering::Relaxed);
    } else {
        counter.fetch_sub(counted(previous - current), Ordering::Relaxed);
    }
}

fn lock_screen_budget(process_shared: bool) -> Option<MutexGuard<'static, ()>> {
    process_shared.then(|| {
        SCREEN_BUDGET_MUTATION
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    })
}

/// The screen retention budgets one registry enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScreenBudgets {
    per_terminal: usize,
    process_aggregate: usize,
    /// What scrollback may occupy of `process_aggregate`: the ceiling minus
    /// the grid reserve.
    history: usize,
    /// Accounted cells before the current mutation. This is process-global in
    /// production and registry-local for an injected test budget.
    retained_cells: u64,
    /// The scrollback share of `retained_cells`.
    retained_history: u64,
}

/// Refuses a visible grid that cannot fit before `VtScreen` allocates or a PTY
/// observes the new dimensions. `current_cells` is excluded from the process
/// total for resize because that screen is replaced rather than added.
fn ensure_screen_geometry_fits(
    geometry: Geometry,
    buffer: ActiveBuffer,
    budgets: ScreenBudgets,
    current_cells: usize,
) -> Result<(), RegistryError> {
    let visible = visible_grid_cells(geometry, buffer);
    let retained_elsewhere = budgets
        .retained_cells
        .saturating_sub(counted(current_cells));
    let aggregate_available = counted(budgets.process_aggregate).saturating_sub(retained_elsewhere);
    let fits = visible <= budgets.per_terminal && counted(visible) <= aggregate_available;
    fits.then_some(())
        .ok_or(RegistryError::ScreenBudgetExceeded)
}

impl ScreenBudgets {
    /// Subtract only peers' existing cells. The owner can spend its own
    /// allowance on either grid, while history stays outside the grid reserve.
    fn for_entry(self, entry: &Entry) -> ScreenCellBudget {
        let others = self
            .retained_cells
            .saturating_sub(counted(entry.screen_cells));
        let other_history = self
            .retained_history
            .saturating_sub(counted(entry.history_cells));
        let available = counted(self.process_aggregate).saturating_sub(others);
        let history = counted(self.history).saturating_sub(other_history);
        ScreenCellBudget {
            cells: self
                .per_terminal
                .min(usize::try_from(available).unwrap_or(0)),
            history: usize::try_from(history).unwrap_or(0),
        }
    }
}

/// Publishes this screen's current retention to the process-local aggregate and
/// returns it.
fn account_screen(entry: &mut Entry) -> usize {
    let cells = entry.screen.retained_cells();
    let history = entry.screen.history_cells();
    recount(&RETAINED_SCREEN_CELLS, entry.screen_cells, cells);
    recount(&RETAINED_HISTORY_CELLS, entry.history_cells, history);
    entry.screen_cells = cells;
    entry.history_cells = history;
    cells
}

/// The offset of the oldest byte the bounded journal still retains. An empty
/// journal has nothing older than what the terminal has already accepted.
fn base_offset(entry: &Entry) -> u64 {
    entry
        .journal
        .front()
        .map_or(entry.next_offset, |segment| segment.start_offset)
}

/// Captures the terminal view: the retained raw tail plus a screen checkpoint
/// that fits `checkpoint_bytes_limit`.
///
/// The checkpoint is trimmed, oldest history first, until its serialized form
/// fits the budget, so an attach frame stays inside the protocol's frame limit.
/// Only the payload is trimmed; the authoritative screen keeps those rows for
/// the terminal's own bounds. A screen whose visible grids alone exceed the
/// budget fails closed rather than emitting a partial screen.
fn snapshot(entry: &Entry, checkpoint_bytes_limit: usize) -> Result<Snapshot, RegistryError> {
    let base_offset = base_offset(entry);
    let mut replay = Vec::with_capacity(entry.retained_bytes);
    for segment in &entry.journal {
        replay.extend_from_slice(&segment.data);
    }
    let screen = checkpoint_within(&entry.screen, checkpoint_bytes_limit)?;
    Ok(Snapshot {
        terminal: entry.reference.clone(),
        revision: entry.revision,
        base_offset,
        output_offset: entry.next_offset,
        geometry: entry.geometry,
        replay,
        screen,
        exited: entry.exited,
    })
}

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serialized size of a checkpoint payload, the quantity the frame budget bounds.
fn checkpoint_bytes(checkpoint: &ScreenCheckpoint) -> usize {
    // Serializing a well-formed checkpoint cannot fail; an unmeasurable payload
    // is treated as over budget so the trimming loop stays fail-closed.
    let mut counter = CountingWriter(0);
    // `serde_json::to_writer` does not call `flush`; invoke the no-op flush
    // here so `CountingWriter::flush` stays exercised under strict function coverage.
    let _ = std::io::Write::flush(&mut counter);
    serde_json::to_writer(&mut counter, checkpoint).map_or(usize::MAX, |()| counter.0)
}

fn checkpoint_within(
    screen: &VtScreen,
    bytes_limit: usize,
) -> Result<Box<ScreenCheckpoint>, RegistryError> {
    let mut checkpoint = screen.checkpoint();
    while checkpoint_bytes(&checkpoint) > bytes_limit {
        let dropped = halve_history(&mut checkpoint);
        if dropped == 0 {
            return Err(RegistryError::CheckpointUnavailable);
        }
        CHECKPOINT_TRIMMED_ROWS.fetch_add(counted(dropped), Ordering::Relaxed);
    }
    Ok(Box::new(checkpoint))
}

/// Drops the oldest half of each buffer's checkpoint history, returning the rows
/// dropped. Halving converges in a bounded number of measurements; returning
/// zero means only the visible grids remain.
fn halve_history(checkpoint: &mut ScreenCheckpoint) -> usize {
    let mut dropped = drop_oldest_half(&mut checkpoint.primary.scrollback);
    checkpoint.primary.scrollback_origin = checkpoint
        .primary
        .scrollback_origin
        .saturating_add(u64::try_from(dropped).unwrap_or(u64::MAX));
    if let Some(alternate) = &mut checkpoint.alternate {
        let alternate_dropped = drop_oldest_half(&mut alternate.scrollback);
        alternate.scrollback_origin = alternate
            .scrollback_origin
            .saturating_add(u64::try_from(alternate_dropped).unwrap_or(u64::MAX));
        dropped += alternate_dropped;
    }
    if dropped > 0 {
        compact_checkpoint_styles(checkpoint);
    }
    dropped
}

fn remap_style_id(
    style_id: &mut u32,
    old_styles: &mut [String],
    remap: &mut [Option<u32>],
    compacted: &mut Vec<String>,
) {
    let old = *style_id as usize;
    let next = if let Some(existing) = remap[old] {
        existing
    } else {
        let index = u32::try_from(compacted.len()).unwrap_or(u32::MAX);
        compacted.push(std::mem::take(&mut old_styles[old]));
        remap[old] = Some(index);
        index
    };
    *style_id = next;
}

fn remap_buffer_styles(
    buffer: &mut usagi_core::usecase::vt_screen::BufferCheckpoint,
    old_styles: &mut [String],
    remap: &mut [Option<u32>],
    compacted: &mut Vec<String>,
) {
    remap_style_id(&mut buffer.style_id, old_styles, remap, compacted);
    for row in buffer.grid.iter_mut().chain(buffer.scrollback.iter_mut()) {
        for run in &mut row.runs {
            remap_style_id(&mut run.style_id, old_styles, remap, compacted);
        }
    }
}

/// Removes interned styles that are no longer referenced after scrollback rows
/// were trimmed, remapping remaining `style_id` indices densely.
fn compact_checkpoint_styles(checkpoint: &mut ScreenCheckpoint) {
    let mut old_styles = std::mem::take(&mut checkpoint.styles);
    let mut remap = vec![None; old_styles.len()];
    let mut compacted = Vec::new();
    remap_buffer_styles(
        &mut checkpoint.primary,
        &mut old_styles,
        &mut remap,
        &mut compacted,
    );
    if let Some(alternate) = &mut checkpoint.alternate {
        remap_buffer_styles(alternate, &mut old_styles, &mut remap, &mut compacted);
    }
    checkpoint.styles = compacted;
}

fn drop_oldest_half<T>(rows: &mut Vec<T>) -> usize {
    let dropped = rows.len().div_ceil(2);
    rows.drain(..dropped);
    dropped
}

#[cfg(test)]
mod tests;
