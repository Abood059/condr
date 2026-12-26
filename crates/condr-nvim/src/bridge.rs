//! High-level headless Neovim bridge managing buffers, modal input, diagnostics, LSP
//! requests, optimistic saves, and external coding-agent change reconciliation.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use relative_path::{RelativePath, RelativePathBuf};
use rmpv::Value;
use tokio::process::Command;
use tokio::sync::{Mutex, broadcast, mpsc};

use crate::conflict::{
    BufferSyncState, BufferSyncTracker, ConflictResolution, DiskConflict, ExternalChangeAction,
    crlf_only, join_lines,
};
use crate::lua::CONDR_LUA_BOOTSTRAP;
use crate::rpc::{RpcClient, RpcError, RpcNotification};

/// Minimum Neovim minor version supported (`0.10.0`).
pub const MIN_NVIM_MINOR: u64 = 10;

/// Opaque Neovim buffer handle.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct BufferId(pub i64);

/// Normalized Neovim editing mode for Condr's native UI cursor & status bar.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EditorMode {
    #[default]
    Normal,
    Insert,
    Visual,
    Replace,
    Command,
    Other,
}

impl EditorMode {
    pub fn from_lua_str(s: &str) -> Self {
        match s {
            "normal" => Self::Normal,
            "insert" => Self::Insert,
            "visual" => Self::Visual,
            "replace" => Self::Replace,
            "command" => Self::Command,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "NORMAL",
            Self::Insert => "INSERT",
            Self::Visual => "VISUAL",
            Self::Replace => "REPLACE",
            Self::Command => "COMMAND",
            Self::Other => "OTHER",
        }
    }
}

/// 0-based cursor position.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CursorPosition {
    pub line: u32,
    pub col: u32,
}

/// LSP diagnostic severity (matches `vim.diagnostic.severity`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiagnosticSeverity {
    Error = 1,
    Warning = 2,
    Info = 3,
    Hint = 4,
}

impl DiagnosticSeverity {
    fn from_u64(n: u64) -> Self {
        match n {
            1 => Self::Error,
            2 => Self::Warning,
            3 => Self::Info,
            _ => Self::Hint,
        }
    }
}

/// One diagnostic range for Condr's UI to underline and display in tooltips.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Diagnostic {
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub source: String,
}

/// One LSP completion candidate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletionItem {
    pub label: String,
    pub detail: String,
    pub insert_text: String,
    pub kind: u32,
}

/// Snapshot of an open buffer returned by [`NvimBridge::open_buffer`] or [`NvimBridge::buffer_snapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BufferSnapshot {
    pub buffer_id: BufferId,
    pub path: RelativePathBuf,
    pub revision: u64,
    pub lines: Vec<String>,
    pub mode: EditorMode,
    pub cursor: CursorPosition,
    pub sync_state: BufferSyncState,
    pub diagnostics: Vec<Diagnostic>,
}

/// Outcome of an optimistic save performed by the caller (e.g., `condr_core::mutate_file`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SaveOutcome {
    Saved { new_version: u64 },
    Conflict { disk_version: u64 },
    Failed(String),
}

/// Asynchronous events emitted by [`NvimBridge`] to `condr-server` / `condr-gui`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EditorEvent {
    LinesChanged {
        buffer_id: BufferId,
        revision: u64,
        first_line: u32,
        last_line: u32,
        lines: Vec<String>,
        sync_state: BufferSyncState,
    },
    CursorMoved {
        buffer_id: BufferId,
        mode: EditorMode,
        cursor: CursorPosition,
        sync_state: BufferSyncState,
    },
    DiagnosticsUpdated {
        buffer_id: BufferId,
        diagnostics: Vec<Diagnostic>,
    },
    CompletionReady {
        buffer_id: BufferId,
        request_id: u64,
        items: Vec<CompletionItem>,
    },
    HoverReady {
        buffer_id: BufferId,
        request_id: u64,
        contents: String,
    },
    /// User executed `:w` inside Neovim; the server should run optimistic save.
    WriteRequested {
        buffer_id: BufferId,
        path: RelativePathBuf,
        text: String,
    },
    /// Clean buffer was silently reloaded after a coding agent edited it on disk.
    SilentReloaded {
        buffer_id: BufferId,
        path: RelativePathBuf,
        new_version: u64,
        lines: Vec<String>,
    },
    /// Dirty buffer collided with a coding agent's external write on disk.
    ConflictDetected {
        buffer_id: BufferId,
        path: RelativePathBuf,
        conflict: DiskConflict,
    },
}

/// Configuration for spawning a workspace's headless Neovim process.
#[derive(Clone, Debug)]
pub struct NvimConfig {
    /// Path to `nvim` binary (defaults to `"nvim"` on `PATH`).
    pub binary: PathBuf,
    /// Workspace root directory (`cwd` for Neovim and LSP servers).
    pub workspace_root: PathBuf,
    /// Whether to load the user's Neovim config (`false` passes `-u NONE` for isolation).
    pub load_user_config: bool,
    /// Timeout for individual RPC requests.
    pub request_timeout: Duration,
}

impl NvimConfig {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            binary: PathBuf::from("nvim"),
            workspace_root,
            load_user_config: false,
            request_timeout: Duration::from_secs(5),
        }
    }
}

/// Errors returned by [`NvimBridge`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NvimError {
    Spawn(String),
    UnsupportedVersion { major: u64, minor: u64 },
    Rpc(RpcError),
    UnknownBuffer(BufferId),
    Protocol(String),
    SaveFailed(String),
}

impl std::fmt::Display for NvimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(msg) => write!(f, "failed to launch headless Neovim: {msg}"),
            Self::UnsupportedVersion { major, minor } => write!(
                f,
                "Neovim {major}.{minor} is too old; Condr requires Neovim >= 0.{MIN_NVIM_MINOR}"
            ),
            Self::Rpc(err) => write!(f, "{err}"),
            Self::UnknownBuffer(id) => write!(f, "unknown Neovim buffer {}", id.0),
            Self::Protocol(msg) => write!(f, "unexpected Neovim payload: {msg}"),
            Self::SaveFailed(msg) => write!(f, "save failed: {msg}"),
        }
    }
}

impl std::error::Error for NvimError {}

impl From<RpcError> for NvimError {
    fn from(value: RpcError) -> Self {
        Self::Rpc(value)
    }
}

/// Result of checking whether a compatible `nvim` binary is available on the server.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NvimCapabilities {
    pub binary: PathBuf,
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

/// Probes `binary` (`nvim --version`) without starting an RPC session.
pub async fn detect_nvim(binary: &Path) -> Result<NvimCapabilities, NvimError> {
    let output = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .map_err(|err| NvimError::Spawn(err.to_string()))?;
    if !output.status.success() {
        return Err(NvimError::Spawn(format!(
            "nvim --version exited with {}",
            output.status
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.lines().next().unwrap_or_default();
    let version_str = first
        .strip_prefix("NVIM v")
        .unwrap_or(first)
        .split(['-', '+', ' '])
        .next()
        .unwrap_or_default();
    let mut parts = version_str.split('.').filter_map(|p| p.parse::<u64>().ok());
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    if major == 0 && minor < MIN_NVIM_MINOR {
        return Err(NvimError::UnsupportedVersion { major, minor });
    }
    Ok(NvimCapabilities {
        binary: binary.to_path_buf(),
        major,
        minor,
        patch,
    })
}

#[derive(Default)]
struct BridgeState {
    buffers: HashMap<BufferId, BufferSyncTracker>,
    by_path: HashMap<RelativePathBuf, BufferId>,
    revisions: HashMap<BufferId, u64>,
}

/// Headless Neovim bridge for one Condr Workspace.
pub struct NvimBridge {
    workspace_root: PathBuf,
    rpc: RpcClient,
    input_lock: Mutex<()>,
    state: Arc<Mutex<BridgeState>>,
    events: broadcast::Sender<EditorEvent>,
    next_lsp_request: AtomicU64,
}

impl NvimBridge {
    /// Spawns `nvim --headless --embed`, checks version, and installs the Lua bootstrap.
    pub async fn spawn(config: NvimConfig) -> Result<Self, NvimError> {
        let mut cmd = Command::new(&config.binary);
        cmd.arg("--headless").arg("--embed");
        if !config.load_user_config {
            cmd.arg("-u").arg("NONE");
        }
        cmd.current_dir(&config.workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let child = cmd.spawn().map_err(|err| NvimError::Spawn(err.to_string()))?;
        let (rpc, notify_rx) = RpcClient::start(child, config.request_timeout)?;

        // Verify Neovim API version via `nvim_get_api_info`.
        let version = rpc
            .request(
                "nvim_exec_lua",
                vec![
                    Value::from("local v = vim.version(); return { v.major, v.minor, v.patch }"),
                    Value::Array(vec![]),
                ],
            )
            .await?;
        let arr = version
            .as_array()
            .ok_or_else(|| NvimError::Protocol("version array expected".into()))?;
        let major = arr.first().and_then(Value::as_u64).unwrap_or(0);
        let minor = arr.get(1).and_then(Value::as_u64).unwrap_or(0);
        if major == 0 && minor < MIN_NVIM_MINOR {
            rpc.shutdown().await;
            return Err(NvimError::UnsupportedVersion { major, minor });
        }

        // Inject the Condr Lua bridge module.
        if let Err(err) = rpc
            .request(
                "nvim_exec_lua",
                vec![Value::from(CONDR_LUA_BOOTSTRAP), Value::Array(vec![])],
            )
            .await
        {
            rpc.shutdown().await;
            return Err(err.into());
        }

        let state = Arc::new(Mutex::new(BridgeState::default()));
        let (events, _) = broadcast::channel(256);

        let notify_state = Arc::clone(&state);
        let notify_events = events.clone();
        tokio::spawn(async move {
            forward_notifications(notify_rx, notify_state, notify_events).await;
        });

        Ok(Self {
            workspace_root: config.workspace_root,
            rpc,
            input_lock: Mutex::new(()),
            state,
            events,
            next_lsp_request: AtomicU64::new(1),
        })
    }

    /// Subscribes to asynchronous [`EditorEvent`] updates from this Neovim instance.
    pub fn subscribe(&self) -> broadcast::Receiver<EditorEvent> {
        self.events.subscribe()
    }

    /// Opens `path` inside Neovim with `buftype=acwrite` and tracks `base_version`.
    pub async fn open_buffer(
        &self,
        path: RelativePathBuf,
        content: &str,
        base_version: u64,
    ) -> Result<BufferSnapshot, NvimError> {
        // Reuse existing buffer if already open.
        if let Some(existing) = self.state.lock().await.by_path.get(&path).copied() {
            return self.buffer_snapshot(existing).await;
        }

        let abs_path = path.to_path(&self.workspace_root);
        let crlf = crlf_only(content);
        let lines = split_lines(content);
        let lua_lines = Value::Array(lines.iter().cloned().map(Value::from).collect());

        let reply = self
            .rpc
            .request(
                "nvim_exec_lua",
                vec![
                    Value::from("return _G.condr.open_buffer(...)"),
                    Value::Array(vec![
                        Value::from(abs_path.to_string_lossy().into_owned()),
                        lua_lines,
                        Value::from(self.workspace_root.to_string_lossy().into_owned()),
                    ]),
                ],
            )
            .await?;

        let bufnr = map_i64(&reply, "bufnr")
            .ok_or_else(|| NvimError::Protocol("missing bufnr in open_buffer reply".into()))?;
        let buffer_id = BufferId(bufnr);
        let mode = EditorMode::from_lua_str(map_str(&reply, "mode").unwrap_or("normal"));
        let cursor = CursorPosition {
            line: map_u64(&reply, "row").unwrap_or(0) as u32,
            col: map_u64(&reply, "col").unwrap_or(0) as u32,
        };
        let diagnostics = parse_diagnostics(map_get(&reply, "diagnostics"));

        {
            let mut state = self.state.lock().await;
            state.buffers.insert(
                buffer_id,
                BufferSyncTracker::new_with_crlf(path.clone(), base_version, crlf),
            );
            state.by_path.insert(path.clone(), buffer_id);
            state.revisions.insert(buffer_id, 1);
        }

        Ok(BufferSnapshot {
            buffer_id,
            path,
            revision: 1,
            lines,
            mode,
            cursor,
            sync_state: BufferSyncState::Clean,
            diagnostics,
        })
    }

    /// Sends raw Neovim key notation (e.g. `"iHello<Esc>"`, `"dd"`, `":w<CR>"`) to `buffer_id`.
    pub async fn send_keys(&self, buffer_id: BufferId, keys: &str) -> Result<(), NvimError> {
        let _guard = self.input_lock.lock().await;
        self.rpc
            .request("nvim_set_current_buf", vec![Value::from(buffer_id.0)])
            .await?;
        self.rpc
            .request("nvim_input", vec![Value::from(keys)])
            .await?;
        Ok(())
    }

    /// Returns a full authoritative snapshot of an open buffer.
    pub async fn buffer_snapshot(&self, buffer_id: BufferId) -> Result<BufferSnapshot, NvimError> {
        let reply = self
            .rpc
            .request(
                "nvim_exec_lua",
                vec![
                    Value::from("return _G.condr.get_state(...)"),
                    Value::Array(vec![Value::from(buffer_id.0)]),
                ],
            )
            .await?;
        if reply.is_nil() {
            return Err(NvimError::UnknownBuffer(buffer_id));
        }

        let lines = map_get(&reply, "lines")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let mode = EditorMode::from_lua_str(map_str(&reply, "mode").unwrap_or("normal"));
        let cursor = CursorPosition {
            line: map_u64(&reply, "row").unwrap_or(0) as u32,
            col: map_u64(&reply, "col").unwrap_or(0) as u32,
        };
        let modified = map_bool(&reply, "modified").unwrap_or(false);
        let diagnostics = parse_diagnostics(map_get(&reply, "diagnostics"));

        let mut state = self.state.lock().await;
        let revision = *state.revisions.get(&buffer_id).unwrap_or(&1);
        let tracker = state
            .buffers
            .get_mut(&buffer_id)
            .ok_or(NvimError::UnknownBuffer(buffer_id))?;
        tracker.set_dirty(modified);
        let path = tracker.path.clone();
        let sync_state = tracker.sync_state();

        Ok(BufferSnapshot {
            buffer_id,
            path,
            revision,
            lines,
            mode,
            cursor,
            sync_state,
            diagnostics,
        })
    }

    /// Saves `buffer_id` through `writer` using optimistic `base_version` concurrency.
    pub async fn save_buffer<F>(
        &self,
        buffer_id: BufferId,
        force_overwrite: bool,
        writer: F,
    ) -> Result<SaveOutcome, NvimError>
    where
        F: FnOnce(&RelativePath, &str, Option<u64>) -> SaveOutcome,
    {
        let snapshot = self.buffer_snapshot(buffer_id).await?;

        let (path, expected_base, crlf) = {
            let state = self.state.lock().await;
            let tracker = state
                .buffers
                .get(&buffer_id)
                .ok_or(NvimError::UnknownBuffer(buffer_id))?;
            (
                tracker.path.clone(),
                tracker.expected_base_for_save(force_overwrite),
                tracker.crlf,
            )
        };
        let text = join_lines(&snapshot.lines, crlf);

        let outcome = writer(&path, &text, expected_base);
        match &outcome {
            SaveOutcome::Saved { new_version } => {
                {
                    let mut state = self.state.lock().await;
                    if let Some(tracker) = state.buffers.get_mut(&buffer_id) {
                        tracker.on_save_succeeded(*new_version);
                    }
                }
                let _ = self
                    .rpc
                    .request(
                        "nvim_exec_lua",
                        vec![
                            Value::from("return _G.condr.mark_saved(...)"),
                            Value::Array(vec![Value::from(buffer_id.0)]),
                        ],
                    )
                    .await;
            }
            SaveOutcome::Conflict { disk_version } => {
                let conflict = {
                    let mut state = self.state.lock().await;
                    state
                        .buffers
                        .get_mut(&buffer_id)
                        .map(|t| t.on_save_conflict(*disk_version))
                };
                if let Some(conflict) = conflict {
                    let _ = self.events.send(EditorEvent::ConflictDetected {
                        buffer_id,
                        path,
                        conflict,
                    });
                }
            }
            SaveOutcome::Failed(_) => {}
        }
        Ok(outcome)
    }

    /// Reconciles an external disk change (e.g. from a coding agent) for `path`.
    pub async fn on_external_disk_change(
        &self,
        path: &RelativePath,
        disk_version: u64,
        disk_content: &str,
    ) -> Result<ExternalChangeAction, NvimError> {
        let (buffer_id, action) = {
            let mut state = self.state.lock().await;
            let Some(&buffer_id) = state.by_path.get(path) else {
                return Ok(ExternalChangeAction::NoChange);
            };
            let tracker = state
                .buffers
                .get_mut(&buffer_id)
                .ok_or(NvimError::UnknownBuffer(buffer_id))?;
            (buffer_id, tracker.on_disk_changed(disk_version))
        };

        match &action {
            ExternalChangeAction::SilentReload { new_version } => {
                let lines = split_lines(disk_content);
                self.reload_nvim_buffer(buffer_id, &lines).await?;
                let _ = self.events.send(EditorEvent::SilentReloaded {
                    buffer_id,
                    path: path.to_owned(),
                    new_version: *new_version,
                    lines,
                });
            }
            ExternalChangeAction::FlagConflict(conflict) => {
                let _ = self.events.send(EditorEvent::ConflictDetected {
                    buffer_id,
                    path: path.to_owned(),
                    conflict: conflict.clone(),
                });
            }
            ExternalChangeAction::IgnoreSelfWrite | ExternalChangeAction::NoChange => {}
        }

        Ok(action)
    }

    /// Resolves a flagged conflict according to the user's explicit choice.
    pub async fn resolve_conflict<R, W>(
        &self,
        buffer_id: BufferId,
        resolution: ConflictResolution,
        disk_reader: R,
        writer: W,
    ) -> Result<BufferSnapshot, NvimError>
    where
        R: FnOnce(&RelativePath) -> Result<(u64, String), String>,
        W: FnOnce(&RelativePath, &str, Option<u64>) -> SaveOutcome,
    {
        match resolution {
            ConflictResolution::ReloadFromDisk => {
                let path = {
                    let state = self.state.lock().await;
                    state
                        .buffers
                        .get(&buffer_id)
                        .ok_or(NvimError::UnknownBuffer(buffer_id))?
                        .path
                        .clone()
                };
                let (disk_version, disk_content) =
                    disk_reader(&path).map_err(NvimError::SaveFailed)?;
                let lines = split_lines(&disk_content);
                self.reload_nvim_buffer(buffer_id, &lines).await?;
                {
                    let mut state = self.state.lock().await;
                    if let Some(tracker) = state.buffers.get_mut(&buffer_id) {
                        tracker.on_reloaded(disk_version);
                    }
                }
                self.buffer_snapshot(buffer_id).await
            }
            ConflictResolution::KeepMineOverwrite => {
                match self.save_buffer(buffer_id, true, writer).await? {
                    SaveOutcome::Saved { .. } => self.buffer_snapshot(buffer_id).await,
                    SaveOutcome::Conflict { .. } => {
                        Err(NvimError::SaveFailed("unexpected conflict on forced write".into()))
                    }
                    SaveOutcome::Failed(err) => Err(NvimError::SaveFailed(err)),
                }
            }
        }
    }

    /// Triggers an asynchronous LSP completion request; results arrive via [`EditorEvent::CompletionReady`].
    pub async fn request_completion(&self, buffer_id: BufferId) -> Result<u64, NvimError> {
        let req_id = self.next_lsp_request.fetch_add(1, Ordering::Relaxed);
        self.rpc
            .request(
                "nvim_exec_lua",
                vec![
                    Value::from("_G.condr.request_completion(...)"),
                    Value::Array(vec![Value::from(buffer_id.0), Value::from(req_id)]),
                ],
            )
            .await?;
        Ok(req_id)
    }

    /// Triggers an asynchronous LSP hover request; results arrive via [`EditorEvent::HoverReady`].
    pub async fn request_hover(&self, buffer_id: BufferId) -> Result<u64, NvimError> {
        let req_id = self.next_lsp_request.fetch_add(1, Ordering::Relaxed);
        self.rpc
            .request(
                "nvim_exec_lua",
                vec![
                    Value::from("_G.condr.request_hover(...)"),
                    Value::Array(vec![Value::from(buffer_id.0), Value::from(req_id)]),
                ],
            )
            .await?;
        Ok(req_id)
    }

    /// Executes an arbitrary Lua snippet (primarily for tests or future LSP configuration).
    pub async fn exec_lua(&self, code: &str, args: Vec<Value>) -> Result<Value, NvimError> {
        Ok(self
            .rpc
            .request("nvim_exec_lua", vec![Value::from(code), Value::Array(args)])
            .await?)
    }

    /// Closes a buffer inside Neovim and drops its sync tracker.
    pub async fn close_buffer(&self, buffer_id: BufferId) -> Result<(), NvimError> {
        {
            let mut state = self.state.lock().await;
            if let Some(tracker) = state.buffers.remove(&buffer_id) {
                state.by_path.remove(&tracker.path);
            }
            state.revisions.remove(&buffer_id);
        }
        let _ = self
            .rpc
            .request(
                "nvim_exec_lua",
                vec![
                    Value::from("_G.condr.close_buffer(...)"),
                    Value::Array(vec![Value::from(buffer_id.0)]),
                ],
            )
            .await;
        Ok(())
    }

    /// Returns all currently open buffer paths (used by `condr-server` on `WorkspaceFilesChanged`).
    pub async fn open_paths(&self) -> Vec<RelativePathBuf> {
        self.state.lock().await.by_path.keys().cloned().collect()
    }

    /// Gracefully shuts down the headless Neovim subprocess.
    pub async fn shutdown(&self) {
        self.rpc.shutdown().await;
    }

    async fn reload_nvim_buffer(
        &self,
        buffer_id: BufferId,
        lines: &[String],
    ) -> Result<(), NvimError> {
        let lua_lines = Value::Array(lines.iter().cloned().map(Value::from).collect());
        self.rpc
            .request(
                "nvim_exec_lua",
                vec![
                    Value::from("return _G.condr.reload_buffer(...)"),
                    Value::Array(vec![Value::from(buffer_id.0), lua_lines]),
                ],
            )
            .await?;
        Ok(())
    }
}

async fn forward_notifications(
    mut rx: mpsc::UnboundedReceiver<RpcNotification>,
    state: Arc<Mutex<BridgeState>>,
    events: broadcast::Sender<EditorEvent>,
) {
    while let Some(notif) = rx.recv().await {
        let Some(payload) = notif.params.first() else {
            continue;
        };
        match notif.method.as_str() {
            "condr_lines" => {
                let Some(bufnr) = map_i64(payload, "bufnr") else {
                    continue;
                };
                let buffer_id = BufferId(bufnr);
                let first_line = map_u64(payload, "firstline").unwrap_or(0) as u32;
                let last_line = map_u64(payload, "lastline").unwrap_or(0) as u32;
                let modified = map_bool(payload, "modified").unwrap_or(true);
                let lines = map_get(payload, "lines")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();

                let (revision, sync_state) = {
                    let mut st = state.lock().await;
                    let rev = st.revisions.entry(buffer_id).or_insert(1);
                    *rev += 1;
                    let revision = *rev;
                    let sync_state = if let Some(tracker) = st.buffers.get_mut(&buffer_id) {
                        tracker.set_dirty(modified);
                        tracker.sync_state()
                    } else {
                        BufferSyncState::Dirty
                    };
                    (revision, sync_state)
                };

                let _ = events.send(EditorEvent::LinesChanged {
                    buffer_id,
                    revision,
                    first_line,
                    last_line,
                    lines,
                    sync_state,
                });
            }
            "condr_cursor" => {
                let Some(bufnr) = map_i64(payload, "bufnr") else {
                    continue;
                };
                let buffer_id = BufferId(bufnr);
                let mode = EditorMode::from_lua_str(map_str(payload, "mode").unwrap_or("normal"));
                let cursor = CursorPosition {
                    line: map_u64(payload, "row").unwrap_or(0) as u32,
                    col: map_u64(payload, "col").unwrap_or(0) as u32,
                };
                let modified = map_bool(payload, "modified").unwrap_or(false);
                let sync_state = {
                    let mut st = state.lock().await;
                    if let Some(tracker) = st.buffers.get_mut(&buffer_id) {
                        tracker.set_dirty(modified);
                        tracker.sync_state()
                    } else {
                        BufferSyncState::Clean
                    }
                };
                let _ = events.send(EditorEvent::CursorMoved {
                    buffer_id,
                    mode,
                    cursor,
                    sync_state,
                });
            }
            "condr_diagnostics" => {
                let Some(bufnr) = map_i64(payload, "bufnr") else {
                    continue;
                };
                let diagnostics = parse_diagnostics(map_get(payload, "diagnostics"));
                let _ = events.send(EditorEvent::DiagnosticsUpdated {
                    buffer_id: BufferId(bufnr),
                    diagnostics,
                });
            }
            "condr_completion" => {
                let Some(bufnr) = map_i64(payload, "bufnr") else {
                    continue;
                };
                let request_id = map_u64(payload, "request_id").unwrap_or(0);
                let items = map_get(payload, "items")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| {
                                Some(CompletionItem {
                                    label: map_str(item, "label")?.to_owned(),
                                    detail: map_str(item, "detail").unwrap_or("").to_owned(),
                                    insert_text: map_str(item, "insert_text")
                                        .unwrap_or("")
                                        .to_owned(),
                                    kind: map_u64(item, "kind").unwrap_or(0) as u32,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let _ = events.send(EditorEvent::CompletionReady {
                    buffer_id: BufferId(bufnr),
                    request_id,
                    items,
                });
            }
            "condr_hover" => {
                let Some(bufnr) = map_i64(payload, "bufnr") else {
                    continue;
                };
                let request_id = map_u64(payload, "request_id").unwrap_or(0);
                let contents = map_str(payload, "contents").unwrap_or("").to_owned();
                let _ = events.send(EditorEvent::HoverReady {
                    buffer_id: BufferId(bufnr),
                    request_id,
                    contents,
                });
            }
            "condr_write_request" => {
                let Some(bufnr) = map_i64(payload, "bufnr") else {
                    continue;
                };
                let buffer_id = BufferId(bufnr);
                let lines: Vec<String> = map_get(payload, "lines")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let meta = {
                    let st = state.lock().await;
                    st.buffers.get(&buffer_id).map(|t| (t.path.clone(), t.crlf))
                };
                if let Some((path, crlf)) = meta {
                    let _ = events.send(EditorEvent::WriteRequested {
                        buffer_id,
                        path,
                        text: join_lines(&lines, crlf),
                    });
                }
            }
            _ => {}
        }
    }
}

fn split_lines(content: &str) -> Vec<String> {
    if content.is_empty() {
        vec![String::new()]
    } else {
        content
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l).to_owned())
            .collect()
    }
}

fn parse_diagnostics(value: Option<&Value>) -> Vec<Diagnostic> {
    let Some(arr) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .map(|d| Diagnostic {
            start_line: map_u64(d, "lnum").unwrap_or(0) as u32,
            start_col: map_u64(d, "col").unwrap_or(0) as u32,
            end_line: map_u64(d, "end_lnum").unwrap_or(0) as u32,
            end_col: map_u64(d, "end_col").unwrap_or(0) as u32,
            severity: DiagnosticSeverity::from_u64(map_u64(d, "severity").unwrap_or(1)),
            message: map_str(d, "message").unwrap_or("").to_owned(),
            source: map_str(d, "source").unwrap_or("").to_owned(),
        })
        .collect()
}

fn map_get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value
        .as_map()?
        .iter()
        .find(|(k, _)| k.as_str() == Some(key))
        .map(|(_, v)| v)
}

fn map_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    map_get(value, key)?.as_str()
}

fn map_i64(value: &Value, key: &str) -> Option<i64> {
    map_get(value, key)?.as_i64()
}

fn map_u64(value: &Value, key: &str) -> Option<u64> {
    map_get(value, key)?.as_u64()
}

fn map_bool(value: &Value, key: &str) -> Option<bool> {
    map_get(value, key)?.as_bool()
}
