//! Background task management and the application-level UI event bus.
//!
//! Worker tasks (filesystem operations, SSH connections, archive loads, ...)
//! report back to the single-threaded UI over one event channel. Events are
//! grouped per subsystem; the sole dispatcher is
//! [`crate::handlers::event_dispatch::dispatch_ui_event`], which routes each event
//! to its subsystem handler.
//!
//! Workers publish through [`EventBus`] rather than the raw channel. The bus
//! coalesces the idempotent progress fields keep-latest, so a producer that
//! outruns the UI cannot grow the queue without bound.
//!
//! Destructive filesystem work is queued by what it touches:
//! [`TaskManager::spawn_queued_task_with_scope`] admits copy, move, delete and
//! extract immediately unless their directory scopes overlap another running
//! operation. Unrelated operations run in parallel, while overlapping ones wait
//! in FIFO order. Read-only work keeps using [`TaskManager::spawn_task`] and
//! runs immediately.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[derive(Clone, Debug, PartialEq)]
pub enum TaskStatus {
    /// Waiting behind another destructive operation in the admission queue.
    Queued,
    Running,
    Completed,
    Failed(String),
    Cancelled,
}

/// Starts a queued task's worker and returns its join handle.
type StartTask = Box<dyn FnOnce() -> JoinHandle<()> + Send>;

/// A destructive task that has not been admitted yet.
struct QueuedTask {
    id: usize,
    scope: OperationScope,
    start: StartTask,
}

/// A shared resource that file operations must not use at the same time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OperationResource {
    /// The platform trash, shared by trashing files and emptying the trash.
    Trash,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ScopedPath {
    context: crate::fs::provider::ContextKey,
    path: PathBuf,
}

/// Describes the filesystem directories a queued operation touches.
///
/// Two operations conflict — and are therefore queued behind each other — only
/// when they touch the same filesystem context and either overlap in a directory
/// tree, modify the same directory entries, or share a resource such as the
/// trash. Operations on disjoint directories run in parallel, even on the same
/// drive or mount point.
#[derive(Clone, Debug, Default)]
pub struct OperationScope {
    /// Conflicts with every other operation when set, for unscoped work.
    exclusive: bool,
    /// Paths whose full subtree (the path itself and everything below it) is
    /// read or modified.
    trees: Vec<ScopedPath>,
    /// Parent directories whose entries are read or modified.
    dirs: Vec<ScopedPath>,
    /// Filesystem contexts that are a single mutable container (archives), so
    /// any two operations touching the same archive conflict regardless of path.
    whole_contexts: Vec<crate::fs::provider::ContextKey>,
    resources: Vec<OperationResource>,
}

impl OperationScope {
    /// Creates a scope that conflicts with every other operation.
    #[must_use]
    #[allow(dead_code)]
    pub fn exclusive() -> Self {
        Self {
            exclusive: true,
            ..Self::default()
        }
    }

    /// Creates an empty scope that conflicts with nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a shared resource that cannot be used by another operation at the
    /// same time.
    #[must_use]
    pub fn with_resource(mut self, resource: OperationResource) -> Self {
        if !self.resources.contains(&resource) {
            self.resources.push(resource);
        }
        self
    }

    /// Adds a path touched by the operation.
    ///
    /// Both the path's subtree and its parent directory are recorded: another
    /// operation inside the subtree, operating on the path itself, or
    /// modifying a sibling entry in the same parent directory conflicts.
    #[must_use]
    pub fn touch_path(mut self, context: &crate::fs::provider::ContextKey, path: &Path) -> Self {
        if matches!(context, crate::fs::provider::ContextKey::Archive(_)) {
            if !self.whole_contexts.contains(context) {
                self.whole_contexts.push(context.clone());
            }
            if let crate::fs::provider::ContextKey::Archive(archive_path) = context {
                self.push_path(&crate::fs::provider::ContextKey::Local, archive_path);
            }
        }
        if path.as_os_str().is_empty() {
            if !self.whole_contexts.contains(context) {
                self.whole_contexts.push(context.clone());
            }
            return self;
        }
        self.push_path(context, path);
        self
    }

    fn push_path(&mut self, context: &crate::fs::provider::ContextKey, path: &Path) {
        let normalized = normalize_scope_path(path, context);
        self.trees.push(ScopedPath {
            context: context.clone(),
            path: normalized.clone(),
        });
        if let Some(parent) = normalized.parent()
            && !parent.as_os_str().is_empty()
        {
            self.dirs.push(ScopedPath {
                context: context.clone(),
                path: parent.to_path_buf(),
            });
        }
    }

    fn uses_context(&self, context: &crate::fs::provider::ContextKey) -> bool {
        self.whole_contexts.contains(context)
            || self.trees.iter().any(|entry| &entry.context == context)
            || self.dirs.iter().any(|entry| &entry.context == context)
    }

    /// Returns true when the two operations could interfere and must not run
    /// concurrently.
    #[must_use]
    pub fn conflicts_with(&self, other: &Self) -> bool {
        if self.exclusive || other.exclusive {
            return true;
        }
        if self
            .resources
            .iter()
            .any(|resource| other.resources.contains(resource))
        {
            return true;
        }
        if self
            .whole_contexts
            .iter()
            .any(|context| other.uses_context(context))
            || other
                .whole_contexts
                .iter()
                .any(|context| self.uses_context(context))
        {
            return true;
        }
        if self.trees.iter().any(|a| {
            other
                .trees
                .iter()
                .any(|b| a.context == b.context && paths_overlap(&a.path, &b.path))
        }) {
            return true;
        }
        if self.dirs.iter().any(|a| {
            other
                .dirs
                .iter()
                .any(|b| a.context == b.context && a.path == b.path)
        }) {
            return true;
        }
        // A recursive tree operation also touches every directory below it.
        self.trees.iter().any(|tree| {
            other
                .dirs
                .iter()
                .any(|dir| tree.context == dir.context && dir.path.starts_with(&tree.path))
        }) || other.trees.iter().any(|tree| {
            self.dirs
                .iter()
                .any(|dir| tree.context == dir.context && dir.path.starts_with(&tree.path))
        })
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn normalize_scope_path(path: &Path, context: &crate::fs::provider::ContextKey) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => normalized.push(component.as_os_str()),
            },
            other => normalized.push(other.as_os_str()),
        }
    }

    #[cfg(windows)]
    if matches!(context, crate::fs::provider::ContextKey::Local) {
        return PathBuf::from(normalized.to_string_lossy().to_lowercase());
    }
    #[cfg(not(windows))]
    let _ = context;

    normalized
}

pub struct Task {
    pub name: String,
    pub status: TaskStatus,
    pub progress: Option<(usize, usize)>,  // (processed, total)
    pub byte_progress: Option<(u64, u64)>, // (processed_bytes, total_bytes)
    pub rsync: bool,
    pub current_file: Option<String>,
    pub cancel_flag: Arc<AtomicBool>,
    pub handle: Option<JoinHandle<()>>,
    pub completed_at: Option<std::time::Instant>,
    /// The failure text is already on screen (e.g. a panel status line), so
    /// the task result line must not repeat it. The message stays on the task
    /// itself for the task manager list.
    pub error_reported: bool,
}

#[derive(Clone, Debug)]
pub struct TaskInfo {
    pub id: usize,
    pub name: String,
    pub status: TaskStatus,
    pub progress: Option<(usize, usize)>,
    pub byte_progress: Option<(u64, u64)>,
    pub rsync: bool,
    pub current_file: Option<String>,
    pub completed_at: Option<std::time::Instant>,
    pub error_reported: bool,
}

/// Task lifecycle and progress updates.
#[derive(Debug)]
pub enum TaskEvent {
    UpdateStatus {
        task_id: usize,
        status: TaskStatus,
    },
    UpdateProgress {
        task_id: usize,
        processed: usize,
        total: usize,
    },
    UpdateByteProgress {
        task_id: usize,
        processed: u64,
        total: u64,
    },
    UpdateCurrentFile {
        task_id: usize,
        filename: String,
    },
    #[cfg_attr(not(unix), allow(dead_code))]
    SetRsyncMode {
        task_id: usize,
        rsync: bool,
    },
}

impl TaskEvent {
    /// The `(task, field)` slot this event updates, if it is a coalescible
    /// progress snapshot.
    ///
    /// `UpdateStatus` has no slot: the UI has to observe every status change
    /// exactly as sent, so it is never coalesced.
    #[must_use]
    pub fn snapshot_slot(&self) -> Option<(usize, TaskField)> {
        match self {
            Self::UpdateProgress { task_id, .. } => Some((*task_id, TaskField::Progress)),
            Self::UpdateByteProgress { task_id, .. } => Some((*task_id, TaskField::ByteProgress)),
            Self::UpdateCurrentFile { task_id, .. } => Some((*task_id, TaskField::CurrentFile)),
            Self::SetRsyncMode { task_id, .. } => Some((*task_id, TaskField::Rsync)),
            Self::UpdateStatus { .. } => None,
        }
    }
}

/// A task field that is reported as an idempotent snapshot.
///
/// An event for one of these fields means "set field `F` of task `T` to `V`",
/// so an intermediate value is worthless the moment a newer one is sent.
/// [`EventBus`] therefore keeps only the newest value per field per task
/// instead of queueing every step of a burst.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TaskField {
    /// Item counts (`TaskEvent::UpdateProgress`).
    Progress,
    /// Byte counts (`TaskEvent::UpdateByteProgress`).
    ByteProgress,
    /// The file currently being processed (`TaskEvent::UpdateCurrentFile`).
    CurrentFile,
    /// Whether rsync's own progress line is shown (`TaskEvent::SetRsyncMode`).
    Rsync,
}

/// SSH connection lifecycle: connect, reconnect, errors, host-key prompts.
#[derive(Debug)]
pub enum SshEvent {
    Connected(SshContext),
    Reconnected(SshContext),
    ReconnectFailed {
        session_id: String,
        error: String,
    },
    Error {
        host: String,
        user: String,
        error: crate::ssh::manager::SshError,
    },
    HostKey {
        host: String,
        port: u16,
        user: String,
        presented_fp: String,
        stored_fp: Option<String>,
        key_line: String,
        password: Option<secrecy::SecretString>,
        target_path: Option<String>,
        key_auth: bool,
        connection_name: Option<String>,
    },
}

/// Filesystem results: directory sizes, remote reloads, archive loads.
#[derive(Debug)]
pub enum FsEvent {
    /// Directory size calculation completed.
    DirSizeCalculated { path: std::path::PathBuf, size: u64 },
    RemoteReloadCompleted {
        side: crate::app_state::tabs::PanelSide,
        tab_index: usize,
        current_dir: std::path::PathBuf,
        result: Result<Vec<crate::fs::utils::FileEntry>, String>,
    },
    ArchiveLoaded {
        side_index: usize,
        provider: ProviderWrapper,
        filename: String,
        path: std::path::PathBuf,
    },
    ArchiveOpenFailed {
        task_id: usize,
        side_index: usize,
        path: std::path::PathBuf,
        message: String,
    },
    /// One batch of matches from a recursive file search.
    FileSearchResults {
        search_id: usize,
        entries: Vec<crate::fs::utils::FileEntry>,
    },
    /// A recursive file search reached the end of its walk (or failed).
    FileSearchFinished {
        search_id: usize,
        error: Option<String>,
    },
    /// Paths that no longer exist after a delete or move; search tabs prune
    /// matching rows (and descendants).
    SearchPathsRemoved { paths: Vec<std::path::PathBuf> },
}

/// User-facing alerts raised by background tasks (conflict and error popups).
#[derive(Debug)]
pub enum AlertEvent {
    Conflict {
        task_id: usize,
        path: std::path::PathBuf,
        conflict_type: ConflictType,
    },
    TaskError {
        task_id: usize,
        path: String,
        message: String,
    },
}

/// App-level event bus: worker-to-UI messages from all subsystems.
///
/// Events flow from background tasks to the UI thread over a single channel;
/// the sole dispatcher is [`crate::handlers::event_dispatch::dispatch_ui_event`].
#[derive(Debug)]
pub enum UiEvent {
    Task(TaskEvent),
    Ssh(SshEvent),
    Fs(FsEvent),
    Alert(AlertEvent),
    /// A coalesced progress notification. The value it stands for lives in the
    /// [`EventBus`] slot named here and must be fetched with
    /// [`EventBus::take_coalesced`] before it can be applied. At most one of
    /// these is ever queued per `(task_id, field)`.
    TaskSnapshot {
        task_id: usize,
        field: TaskField,
    },
}

/// Publisher handle for the app-level UI event bus.
///
/// Background tasks report through this instead of the raw channel so that
/// progress reporting cannot grow the queue without bound. The four
/// idempotent task fields ([`TaskField`]) are coalesced keep-latest, so a
/// producer that outruns the UI — a recursive copy emitting one
/// `UpdateCurrentFile` per file, an rsync or SFTP byte stream — costs at most
/// one queued event per field per task instead of one per update. Everything
/// else (status changes, SSH prompts, filesystem results, conflict/error
/// alerts) is queued verbatim, because the UI must act on each of them.
///
/// `send` never blocks and never fails: once the consumer is gone, events are
/// dropped exactly as an unbounded channel drops them.
#[derive(Clone, Debug)]
pub struct EventBus {
    tx: mpsc::UnboundedSender<UiEvent>,
    /// Newest not-yet-taken value per coalescible `(task, field)`. A key is
    /// present exactly while its [`UiEvent::TaskSnapshot`] notification is
    /// queued, so this map needs no cleanup of its own: taking the value (or
    /// dropping the bus) is the only way an entry goes away.
    pending: Arc<Mutex<HashMap<(usize, TaskField), TaskEvent>>>,
}

impl EventBus {
    /// Wraps the channel shared with the UI event loop.
    #[must_use]
    pub fn new(tx: mpsc::UnboundedSender<UiEvent>) -> Self {
        Self {
            tx,
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Queues `event` for the UI thread.
    ///
    /// A coalescible progress event stores its value in the `(task, field)`
    /// slot and only queues a [`UiEvent::TaskSnapshot`] when no notification
    /// for that slot is outstanding yet. The queued notification therefore
    /// always picks up the newest value, and the queue stays bounded by the
    /// number of live tasks no matter how many updates arrive.
    pub fn send(&self, event: UiEvent) {
        let UiEvent::Task(task_event) = event else {
            let _ = self.tx.send(event);
            return;
        };
        let Some(slot) = task_event.snapshot_slot() else {
            let _ = self.tx.send(UiEvent::Task(task_event));
            return;
        };

        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if pending.insert(slot, task_event).is_some() {
            // A notification for this slot is already queued and will pick up
            // the value stored above.
            return;
        }
        drop(pending);
        let _ = self.tx.send(UiEvent::TaskSnapshot {
            task_id: slot.0,
            field: slot.1,
        });
    }

    /// Returns true once the consumer is gone and events are being discarded.
    #[cfg(test)]
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Takes the value behind a [`UiEvent::TaskSnapshot`], if still pending.
    ///
    /// Removing the value is what lets the next update for the same field
    /// queue a fresh notification, so the dispatcher calls this *before*
    /// applying the value.
    #[must_use]
    pub fn take_coalesced(&self, task_id: usize, field: TaskField) -> Option<TaskEvent> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(task_id, field))
    }
}

#[derive(Clone)]
pub struct ProviderWrapper(pub Arc<dyn crate::fs::provider::FileSystemProvider>);

impl std::fmt::Debug for ProviderWrapper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FileSystemProvider")
    }
}

#[derive(Clone)]
pub struct SshContext {
    pub provider: Arc<dyn crate::fs::provider::FileSystemProvider>,
    pub path: Option<std::path::PathBuf>,
    pub name: Option<String>,
    pub session_id: Option<String>,
}

impl std::fmt::Debug for SshContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshContext")
            .field("path", &self.path)
            .field("name", &self.name)
            .field("session_id", &self.session_id)
            .field("provider", &"FileSystemProvider")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConflictType {
    FileExists,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TaskDecision {
    Merge,

    Overwrite,
    OverwriteAll,
    Skip,
    SkipAll,
    Retry,

    Cancel,
}

/// Tracks background tasks and their progress.
///
/// All access happens on the UI thread — workers only send events over the
/// bus — so no interior mutability is needed.
pub struct TaskManager {
    tasks: BTreeMap<usize, Task>,
    next_id: usize,
    event_tx: EventBus,
    selected_index: usize,
    /// Decision senders for copy/move tasks, keyed by task ID.
    pub task_decision_txs: HashMap<usize, mpsc::Sender<TaskDecision>>,
    /// Destructive tasks (copy, move, delete, extract) waiting in FIFO order
    /// for a conflicting running operation to finish. Read-only work never
    /// enters this queue.
    queued: VecDeque<QueuedTask>,
    /// Destructive tasks currently admitted, paired with their scopes. Several
    /// run concurrently as long as their scopes do not conflict.
    running_operations: Vec<(usize, OperationScope)>,
}

impl TaskManager {
    #[must_use]
    pub fn new(event_tx: mpsc::UnboundedSender<UiEvent>) -> Self {
        Self {
            tasks: BTreeMap::new(),
            next_id: 1,
            event_tx: EventBus::new(event_tx),
            selected_index: 0,
            task_decision_txs: HashMap::new(),
            queued: VecDeque::new(),
            running_operations: Vec::new(),
        }
    }

    #[must_use]
    pub fn get_tx(&self) -> EventBus {
        self.event_tx.clone()
    }

    /// Takes the value behind a pending [`UiEvent::TaskSnapshot`] notification,
    /// as the dispatcher does before applying it.
    #[must_use]
    pub fn take_coalesced(&self, task_id: usize, field: TaskField) -> Option<TaskEvent> {
        self.event_tx.take_coalesced(task_id, field)
    }

    /// Selected index in display order (newest first).
    #[must_use]
    pub fn selected_index(&self) -> usize {
        self.selected_index
    }

    /// Task IDs in display order (newest first).
    fn ordered_ids(&self) -> Vec<usize> {
        self.tasks.keys().rev().copied().collect()
    }

    /// Spawns a new task and returns its ID. The worker reports back over the
    /// event bus.
    ///
    /// This runs immediately and is meant for read-only work (size walks,
    /// listings, connections). Destructive work must use
    /// [`Self::spawn_queued_task_with_scope`] so it cannot race a conflicting
    /// destructive task.
    pub fn spawn_task<F, Fut>(&mut self, name: &str, f: F) -> usize
    where
        F: FnOnce(Arc<AtomicBool>, EventBus, usize) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let id = self.next_id;
        self.next_id += 1;
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let worker_flag = Arc::clone(&cancel_flag);
        let tx = self.event_tx.clone();
        let handle = tokio::spawn(async move {
            f(worker_flag, tx, id).await;
        });

        self.tasks.insert(
            id,
            Task {
                name: name.to_string(),
                status: TaskStatus::Running,
                progress: None,
                byte_progress: None,
                rsync: false,
                current_file: None,
                cancel_flag,
                handle: Some(handle),
                completed_at: None,
                error_reported: false,
            },
        );
        id
    }

    /// Spawns a destructive task (copy, move, delete, extract) behind the
    /// exclusive queue and returns its ID.
    ///
    /// This is shorthand for an unscoped operation that conflicts with every
    /// other queued operation. Callers that know which directories are touched
    /// should use [`Self::spawn_queued_task_with_scope`] so unrelated work can
    /// run in parallel.
    #[allow(dead_code)]
    pub fn spawn_queued_task<F, Fut>(&mut self, name: &str, f: F) -> usize
    where
        F: FnOnce(Arc<AtomicBool>, EventBus, usize) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        self.spawn_queued_task_with_scope(name, OperationScope::exclusive(), f)
    }

    /// Spawns a destructive task (copy, move, delete, extract) scoped to the
    /// directories it touches and returns its ID.
    ///
    /// The task starts immediately unless another running operation has a
    /// conflicting scope. Conflicting tasks wait in FIFO order, but a later
    /// non-conflicting task may be admitted ahead of them and run in parallel.
    /// Read-only work keeps using [`Self::spawn_task`] and is never delayed.
    pub fn spawn_queued_task_with_scope<F, Fut>(
        &mut self,
        name: &str,
        scope: OperationScope,
        f: F,
    ) -> usize
    where
        F: FnOnce(Arc<AtomicBool>, EventBus, usize) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let id = self.next_id;
        self.next_id += 1;
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let worker_flag = Arc::clone(&cancel_flag);
        let tx = self.event_tx.clone();
        let start: StartTask = Box::new(move || {
            tokio::spawn(async move {
                f(worker_flag, tx, id).await;
            })
        });

        self.tasks.insert(
            id,
            Task {
                name: name.to_string(),
                status: TaskStatus::Queued,
                progress: None,
                byte_progress: None,
                rsync: false,
                current_file: None,
                cancel_flag,
                handle: None,
                completed_at: None,
                error_reported: false,
            },
        );
        self.queued.push_back(QueuedTask { id, scope, start });
        self.admit_queued();
        id
    }

    /// Admits every queued task whose scope does not conflict with a running
    /// operation, preserving FIFO order among conflicting tasks.
    ///
    /// Tasks cancelled while waiting are skipped: their status is already
    /// `Cancelled` and their worker must never start.
    fn admit_queued(&mut self) {
        let mut waiting = VecDeque::with_capacity(self.queued.len());
        while let Some(queued) = self.queued.pop_front() {
            if !matches!(
                self.tasks.get(&queued.id).map(|task| &task.status),
                Some(TaskStatus::Queued)
            ) {
                continue;
            }
            if self
                .running_operations
                .iter()
                .any(|(_, running)| running.conflicts_with(&queued.scope))
            {
                waiting.push_back(queued);
                continue;
            }
            let QueuedTask { id, scope, start } = queued;
            let handle = start();
            if let Some(task) = self.tasks.get_mut(&id) {
                task.status = TaskStatus::Running;
                task.handle = Some(handle);
            }
            self.running_operations.push((id, scope));
        }
        self.queued = waiting;
    }

    /// Releases the scope owned by a finished task and admits queued work that
    /// is no longer blocked.
    fn finish_operation(&mut self, id: usize) {
        let before = self.running_operations.len();
        self.running_operations
            .retain(|(task_id, _)| *task_id != id);
        if self.running_operations.len() != before {
            self.admit_queued();
        }
    }

    /// Cancels a task by ID: sets the cooperative flag and aborts the worker
    /// so a stuck task is always terminated. A queued task is removed from the
    /// queue before its worker ever starts.
    pub fn cancel_task(&mut self, id: usize) {
        match self.tasks.get(&id).map(|task| task.status.clone()) {
            Some(TaskStatus::Running) => self.abort_task(id),
            Some(TaskStatus::Queued) => {
                self.queued.retain(|queued| queued.id != id);
                self.task_decision_txs.remove(&id);
                if let Some(task) = self.tasks.get_mut(&id) {
                    task.status = TaskStatus::Cancelled;
                    task.completed_at = Some(std::time::Instant::now());
                }
            }
            _ => {}
        }
    }

    /// Cancels all running and queued tasks.
    pub fn cancel_all_tasks(&mut self) {
        // Drop waiting work first: aborting the admitted task releases the
        // slot, and nothing should be admitted on the way out.
        self.queued.clear();
        let active: Vec<usize> = self
            .tasks
            .iter()
            .filter(|(_, task)| matches!(task.status, TaskStatus::Running | TaskStatus::Queued))
            .map(|(id, _)| *id)
            .collect();
        for id in active {
            self.abort_task(id);
        }
    }

    fn abort_task(&mut self, id: usize) {
        let Some(task) = self.tasks.get_mut(&id) else {
            return;
        };
        task.cancel_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = task.handle.take() {
            handle.abort();
        }
        task.status = TaskStatus::Cancelled;
        task.completed_at = Some(std::time::Instant::now());
        self.finish_operation(id);
        self.task_decision_txs.remove(&id);
    }

    /// Removes all finished tasks, keeping the selection on the same task
    /// (or the nearest surviving one). Queued tasks survive because they have
    /// not finished yet.
    pub fn remove_finished_tasks(&mut self) {
        let selected_id = self.ordered_ids().get(self.selected_index).copied();
        self.tasks
            .retain(|_, task| matches!(task.status, TaskStatus::Running | TaskStatus::Queued));
        let len = self.tasks.len();
        self.selected_index = if len == 0 {
            0
        } else {
            let pos = selected_id
                .and_then(|id| self.ordered_ids().iter().position(|i| *i == id))
                .unwrap_or(self.selected_index);
            pos.min(len - 1)
        };
    }

    /// Moves the selection up.
    pub fn move_selection_up(&mut self) {
        self.selected_index = self.selected_index.saturating_sub(1);
    }

    /// Moves the selection down.
    pub fn move_selection_down(&mut self) {
        if self.selected_index + 1 < self.tasks.len() {
            self.selected_index += 1;
        }
    }

    /// Gets the selected task ID.
    #[must_use]
    pub fn get_selected_task_id(&self) -> Option<usize> {
        self.ordered_ids().get(self.selected_index).copied()
    }

    /// Gets all tasks in display order (newest first).
    #[must_use]
    pub fn get_tasks(&self) -> Vec<TaskInfo> {
        self.tasks
            .iter()
            .rev()
            .map(|(id, t)| TaskInfo {
                id: *id,
                name: t.name.clone(),
                status: t.status.clone(),
                progress: t.progress,
                byte_progress: t.byte_progress,
                rsync: t.rsync,
                current_file: t.current_file.clone(),
                completed_at: t.completed_at,
                error_reported: t.error_reported,
            })
            .collect()
    }

    /// Checks if there are running or queued tasks.
    #[must_use]
    pub fn has_running_tasks(&self) -> bool {
        self.tasks
            .values()
            .any(|t| matches!(t.status, TaskStatus::Running | TaskStatus::Queued))
    }

    /// Updates a task's status.
    ///
    /// A terminal status on the admitted destructive task releases the slot
    /// and starts the next queued one immediately.
    pub fn update_task_status(&mut self, id: usize, status: &TaskStatus) {
        if let Some(task) = self.tasks.get_mut(&id) {
            task.status = status.clone();
            match status {
                TaskStatus::Completed | TaskStatus::Failed(_) | TaskStatus::Cancelled => {
                    task.completed_at = Some(std::time::Instant::now());
                    self.task_decision_txs.remove(&id);
                }
                TaskStatus::Queued | TaskStatus::Running => {
                    task.completed_at = None;
                }
            }
        }
        if matches!(
            status,
            TaskStatus::Completed | TaskStatus::Failed(_) | TaskStatus::Cancelled
        ) {
            self.finish_operation(id);
        }
    }

    pub fn mark_error_reported(&mut self, id: usize) {
        if let Some(task) = self.tasks.get_mut(&id) {
            task.error_reported = true;
        }
    }

    /// Cleans up completed tasks older than 10 seconds.
    pub fn cleanup_tasks(&mut self) {
        let now = std::time::Instant::now();
        self.tasks.retain(|_, task| {
            task.completed_at.is_none_or(|completed_at| {
                now.duration_since(completed_at) < std::time::Duration::from_secs(10)
            })
        });
        self.task_decision_txs
            .retain(|id, _| self.tasks.contains_key(id));

        let len = self.tasks.len();
        if len == 0 {
            self.selected_index = 0;
        } else if self.selected_index >= len {
            self.selected_index = len - 1;
        }
    }

    /// Updates a task's progress.
    pub fn update_task_progress(&mut self, id: usize, processed: usize, total: usize) {
        if let Some(task) = self.tasks.get_mut(&id) {
            task.progress = Some((processed, total));
        }
    }

    /// Updates a task's byte progress.
    pub fn update_task_byte_progress(&mut self, id: usize, processed: u64, total: u64) {
        if let Some(task) = self.tasks.get_mut(&id) {
            task.byte_progress = Some((processed, total));
        }
    }

    /// Updates the current file being processed by a task.
    pub fn update_task_current_file(&mut self, id: usize, filename: String) {
        if let Some(task) = self.tasks.get_mut(&id) {
            task.current_file = Some(filename);
        }
    }

    /// Sets whether a task is in rsync mode.
    pub fn update_task_rsync_mode(&mut self, id: usize, rsync: bool) {
        if let Some(task) = self.tasks.get_mut(&id) {
            task.rsync = rsync;
        }
    }
}

#[cfg(test)]
mod tests;
