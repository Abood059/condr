//! Client-side state, local-edit-then-sync queue, and protocol helpers for driving the
//! Preview Pane's `gpui-component` Editor from Condr's server-side headless Neovim engine
//! (`EditorService`).
//!
//! Architecture:
//! - **Separation of presentation and brain**: `gpui-kit::component::input` (backed by
//!   `gpui-component`) renders text, syntax highlighting, line numbers, gutter marks, and
//!   diagnostics; headless Neovim on `condr-server` owns modal semantics, LSP, and macros.
//! - **Local-edit-then-sync**: Edits apply immediately to the local GPUI `EditorState`
//!   (zero latency on remote Workspaces and full resilience across disconnects), are queued
//!   locally in FIFO order, and synchronize asynchronously to `condr-server` when online.
//! - **Echo-loop & stale-delta protection**: Applying remote snapshots/deltas raises
//!   `suppress_echo` so `InputEvent::Change` never re-queues server output as a local edit,
//!   and stale server deltas behind `local_revision` are ignored while local edits are queued.

use std::collections::VecDeque;

use condr_core::WorkspaceId;
use condr_core::protocol::{
    EditorBufferRef, EditorBufferSnapshot, EditorCompletionItem, EditorConflictAction,
    EditorDiagnostic, EditorDiagnosticSeverity, EditorKeysRequest, EditorLinesDelta,
    EditorModeKind, EditorOpenRequest, EditorRequest, EditorResolveConflictRequest,
    EditorSaveReply, EditorSaveRequest, EditorUpdate, EditorWatchRequest, Failure, kind,
};
use relative_path::RelativePathBuf;

use super::*;

/// Synchronization state shown in the Preview Pane header when Neovim mode is active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::app) enum LocalSyncState {
    /// Local editor and server Neovim buffer agree.
    #[default]
    Synced,
    /// Local edits are queued and waiting to be sent.
    Pending { count: usize },
    /// A queued batch is currently in flight to `condr-server`.
    Syncing,
    /// Server is unreachable; local edits remain safely queued for reconnect.
    Offline { queued: usize },
    /// Unsaved local edits collided with a coding agent's disk write.
    Conflict,
}

/// A queued local edit/keystroke batch awaiting server acknowledgment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct PendingKeyBatch {
    /// Client-side monotonic revision assigned when queued.
    pub(in crate::app) local_revision: u64,
    /// Encoded Neovim key notation (`nvim_input`).
    pub(in crate::app) keys: String,
}

/// FIFO queue implementing local-edit-then-sync for remote and flaky connections.
#[derive(Clone, Debug, Default)]
pub(in crate::app) struct LocalSyncQueue {
    /// Queued keystroke batches not yet sent to the server.
    pending: VecDeque<PendingKeyBatch>,
    /// Batch currently in flight awaiting a server snapshot/ack.
    in_flight: Option<PendingKeyBatch>,
    /// Highest local revision assigned so far.
    local_revision: u64,
    /// Highest revision acknowledged by `condr-server`.
    acked_revision: u64,
    /// Whether the connection to `condr-server` is currently offline/unreachable.
    offline: bool,
}

impl LocalSyncQueue {
    /// Records a local edit/keystroke immediately and returns its assigned local revision.
    pub(in crate::app) fn enqueue(&mut self, keys: String) -> u64 {
        self.local_revision += 1;
        let rev = self.local_revision;
        // Coalesce consecutive un-dispatched plain character batches while offline or busy
        // to keep remote sync payloads compact and ordered.
        if let Some(last) = self.pending.back_mut()
            && !keys.starts_with('<')
            && !last.keys.starts_with('<')
            && last.keys.len() + keys.len() <= 256
        {
            last.keys.push_str(&keys);
            last.local_revision = rev;
        } else {
            self.pending.push_back(PendingKeyBatch {
                local_revision: rev,
                keys,
            });
        }
        rev
    }

    /// Pops the next batch to send if online and no batch is already in flight.
    pub(in crate::app) fn next_to_send(&mut self) -> Option<PendingKeyBatch> {
        if self.offline || self.in_flight.is_some() {
            return None;
        }
        let batch = self.pending.pop_front()?;
        self.in_flight = Some(batch.clone());
        Some(batch)
    }

    /// Marks the in-flight batch as acknowledged by `condr-server`.
    pub(in crate::app) fn ack_in_flight(&mut self, server_revision: u64) {
        if let Some(batch) = self.in_flight.take() {
            self.acked_revision = self.acked_revision.max(batch.local_revision);
        }
        if server_revision > self.acked_revision && !self.has_unsynced() {
            self.acked_revision = server_revision;
            self.local_revision = self.local_revision.max(server_revision);
        }
    }

    /// Marks the connection offline; any in-flight batch is re-queued at the front so no
    /// local edit is ever lost on disconnect.
    pub(in crate::app) fn mark_offline(&mut self) {
        self.offline = true;
        if let Some(batch) = self.in_flight.take() {
            self.pending.push_front(batch);
        }
    }

    /// Marks the connection online so queued edits can flush immediately.
    pub(in crate::app) fn mark_online(&mut self) {
        self.offline = false;
    }

    /// Clears all queued/in-flight edits (used after user chooses Reload on a conflict).
    pub(in crate::app) fn clear(&mut self, server_revision: u64) {
        self.pending.clear();
        self.in_flight = None;
        self.local_revision = server_revision;
        self.acked_revision = server_revision;
    }

    pub(in crate::app) fn has_unsynced(&self) -> bool {
        self.in_flight.is_some() || !self.pending.is_empty()
    }

    pub(in crate::app) fn pending_count(&self) -> usize {
        self.pending.len() + usize::from(self.in_flight.is_some())
    }

    pub(in crate::app) fn is_offline(&self) -> bool {
        self.offline
    }

    pub(in crate::app) fn state(&self, conflicted: bool) -> LocalSyncState {
        if conflicted {
            LocalSyncState::Conflict
        } else if self.offline {
            LocalSyncState::Offline {
                queued: self.pending_count(),
            }
        } else if self.in_flight.is_some() {
            LocalSyncState::Syncing
        } else if !self.pending.is_empty() {
            LocalSyncState::Pending {
                count: self.pending.len(),
            }
        } else {
            LocalSyncState::Synced
        }
    }

    /// Whether a remote delta with `remote_revision` should be applied right now.
    /// While local edits are queued or in flight, older server revisions are skipped so
    /// the local view never jumps backward during high-latency typing.
    pub(in crate::app) fn should_apply_remote_delta(&self, remote_revision: u64) -> bool {
        if !self.has_unsynced() {
            return true;
        }
        remote_revision > self.local_revision
    }
}

/// Per-pane Neovim editor state maintained in `condr-gui`.
#[derive(Clone, Debug, Default)]
pub(in crate::app) struct NvimEditorState {
    /// Active Neovim buffer handle on the server (`None` if falling back to plain editor).
    pub(in crate::app) buffer_id: Option<i64>,
    /// Whether the server reported a compatible `nvim` backend (`false` triggers graceful fallback).
    pub(in crate::app) available: bool,
    pub(in crate::app) revision: u64,
    pub(in crate::app) mode: EditorModeKind,
    pub(in crate::app) cursor_line: u32,
    pub(in crate::app) cursor_col: u32,
    pub(in crate::app) dirty: bool,
    /// Present when unsaved manual edits collided with a coding agent's disk write.
    pub(in crate::app) conflict: Option<(u64, u64)>,
    /// Current buffer lines mirrored for incremental delta application.
    pub(in crate::app) lines: Vec<String>,
    /// Active LSP diagnostics for underlines and status counts.
    pub(in crate::app) diagnostics: Vec<EditorDiagnostic>,
    /// Active LSP completion popup items.
    pub(in crate::app) completions: Vec<EditorCompletionItem>,
    pub(in crate::app) completion_selected: usize,
    /// Active LSP hover markdown/plaintext tooltip.
    pub(in crate::app) hover: Option<String>,
    /// Local-edit-then-sync queue protecting responsiveness and offline edits.
    pub(in crate::app) sync_queue: LocalSyncQueue,
    /// Guard raised while applying server updates into `gpui-kit`'s `EditorState`.
    suppress_echo: bool,
}

impl NvimEditorState {
    pub(in crate::app) fn is_suppressing_echo(&self) -> bool {
        self.suppress_echo
    }

    pub(in crate::app) fn begin_remote_apply(&mut self) {
        self.suppress_echo = true;
    }

    pub(in crate::app) fn end_remote_apply(&mut self) {
        self.suppress_echo = false;
    }

    pub(in crate::app) fn sync_state(&self) -> LocalSyncState {
        self.sync_queue.state(self.conflict.is_some())
    }

    /// Applies an authoritative buffer snapshot from the server and acknowledges any
    /// in-flight local batch. If more local edits remain queued, preserves `dirty`.
    pub(in crate::app) fn apply_snapshot(&mut self, snap: EditorBufferSnapshot) {
        self.available = true;
        self.buffer_id = Some(snap.buffer_id);
        self.sync_queue.ack_in_flight(snap.revision);
        if self.sync_queue.should_apply_remote_delta(snap.revision) {
            self.revision = snap.revision;
            self.lines = snap.lines;
            self.mode = snap.mode;
            self.cursor_line = snap.cursor_line;
            self.cursor_col = snap.cursor_col;
        }
        self.dirty = snap.sync.dirty || self.sync_queue.has_unsynced();
        self.conflict = if snap.sync.conflicted {
            Some((snap.sync.base_version, snap.sync.disk_version.unwrap_or(0)))
        } else {
            None
        };
        self.diagnostics = snap.diagnostics;
    }

    pub(in crate::app) fn apply_update(&mut self, update: EditorUpdate) -> bool {
        match update {
            EditorUpdate::Lines(delta) if self.buffer_id == Some(delta.buffer_id) => {
                if !self.sync_queue.should_apply_remote_delta(delta.revision) {
                    return false;
                }
                apply_lines_delta(&mut self.lines, &delta);
                self.revision = delta.revision;
                self.dirty = delta.sync.dirty || self.sync_queue.has_unsynced();
                if delta.sync.conflicted {
                    self.conflict = Some((
                        delta.sync.base_version,
                        delta.sync.disk_version.unwrap_or(0),
                    ));
                }
                true
            }
            EditorUpdate::Cursor(cursor) if self.buffer_id == Some(cursor.buffer_id) => {
                if self.sync_queue.has_unsynced() {
                    return false;
                }
                self.mode = cursor.mode;
                self.cursor_line = cursor.cursor_line;
                self.cursor_col = cursor.cursor_col;
                self.dirty = cursor.sync.dirty;
                true
            }
            EditorUpdate::Diagnostics(diags) if self.buffer_id == Some(diags.buffer_id) => {
                self.diagnostics = diags.diagnostics;
                true
            }
            EditorUpdate::Reloaded(reloaded) if self.buffer_id == Some(reloaded.buffer_id) => {
                self.lines = reloaded.lines;
                self.dirty = false;
                self.conflict = None;
                self.sync_queue.clear(self.revision);
                true
            }
            EditorUpdate::Conflict(conflict) if self.buffer_id == Some(conflict.buffer_id) => {
                self.dirty = true;
                self.conflict = Some((conflict.base_version, conflict.disk_version));
                true
            }
            _ => false,
        }
    }

    pub(in crate::app) fn diagnostic_counts(&self) -> (usize, usize) {
        let mut errors = 0;
        let mut warnings = 0;
        for d in &self.diagnostics {
            match d.severity {
                EditorDiagnosticSeverity::Error => errors += 1,
                EditorDiagnosticSeverity::Warning => warnings += 1,
                _ => {}
            }
        }
        (errors, warnings)
    }

    /// Returns localized banner copy and button labels when a coding-agent conflict is active.
    pub(in crate::app) fn conflict_banner_labels(&self) -> Option<(String, String, String)> {
        self.conflict.map(|_| {
            (
                rust_i18n::t!("preview.nvim_conflict_banner").into_owned(),
                rust_i18n::t!("preview.nvim_conflict_reload").into_owned(),
                rust_i18n::t!("preview.nvim_conflict_keep_mine").into_owned(),
            )
        })
    }

    /// Localized status label for the current local-edit-then-sync state.
    pub(in crate::app) fn sync_status_label(&self) -> Option<String> {
        match self.sync_state() {
            LocalSyncState::Synced => {
                Some(rust_i18n::t!("preview.nvim_sync_synced").into_owned())
            }
            LocalSyncState::Syncing => {
                Some(rust_i18n::t!("preview.nvim_sync_syncing").into_owned())
            }
            LocalSyncState::Pending { count } => Some(format!(
                "{} ({count})",
                rust_i18n::t!("preview.nvim_sync_pending")
            )),
            LocalSyncState::Offline { queued } => {
                if queued > 0 {
                    Some(format!(
                        "{} ({queued})",
                        rust_i18n::t!("preview.nvim_sync_offline")
                    ))
                } else {
                    Some(rust_i18n::t!("preview.nvim_sync_offline").into_owned())
                }
            }
            LocalSyncState::Conflict => None,
        }
    }

    pub(in crate::app) fn mode_label(&self) -> &'static str {
        match self.mode {
            EditorModeKind::Normal => "NORMAL",
            EditorModeKind::Insert => "INSERT",
            EditorModeKind::Visual => "VISUAL",
            EditorModeKind::Replace => "REPLACE",
            EditorModeKind::Command => "COMMAND",
            EditorModeKind::Other => "NVIM",
        }
    }

    #[allow(dead_code)]
    pub(in crate::app) fn text(&self) -> String {
        self.lines.join("\n")
    }
}

/// Applies an incremental Neovim `on_lines` delta to the client's mirrored line buffer.
pub(in crate::app) fn apply_lines_delta(lines: &mut Vec<String>, delta: &EditorLinesDelta) {
    let start = (delta.first_line as usize).min(lines.len());
    let end = (delta.last_line as usize).clamp(start, lines.len());
    lines.splice(start..end, delta.lines.iter().cloned());
}

/// Translates a GPUI keystroke into Neovim key notation (`nvim_input`).
#[allow(dead_code)]
pub(in crate::app) fn encode_keystroke_for_nvim(
    key: &str,
    ctrl: bool,
    alt: bool,
    shift: bool,
) -> Option<String> {
    let special = match key {
        "escape" => Some("Esc"),
        "enter" => Some("CR"),
        "backspace" => Some("BS"),
        "delete" => Some("Del"),
        "tab" => Some("Tab"),
        "space" => Some("Space"),
        "up" => Some("Up"),
        "down" => Some("Down"),
        "left" => Some("Left"),
        "right" => Some("Right"),
        "home" => Some("Home"),
        "end" => Some("End"),
        "pageup" => Some("PageUp"),
        "pagedown" => Some("PageDown"),
        _ => None,
    };

    if let Some(name) = special {
        let mut prefix = String::new();
        if ctrl {
            prefix.push_str("C-");
        }
        if alt {
            prefix.push_str("M-");
        }
        if shift {
            prefix.push_str("S-");
        }
        return Some(format!("<{prefix}{name}>"));
    }

    if key.chars().count() == 1 {
        let ch = key.chars().next()?;
        if ctrl || alt {
            let mut prefix = String::new();
            if ctrl {
                prefix.push_str("C-");
            }
            if alt {
                prefix.push_str("M-");
            }
            return Some(format!("<{prefix}{ch}>"));
        }
        if ch == '<' {
            return Some("<lt>".into());
        }
        return Some(ch.to_string());
    }

    None
}

impl Condr {
    /// Requests the server to open `path` in its headless Neovim engine and starts a watch
    /// for the Workspace if one is not already active.
    #[allow(dead_code)]
    pub(in crate::app) fn nvim_open_buffer(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        path: RelativePathBuf,
    ) {
        let needs_watch = !self
            .preview_pane
            .nvim_watches
            .contains_key(&(key, workspace_id));
        let watch_id = {
            let Some(connection) = self.connection_mut(key) else {
                return;
            };
            connection
                .outbox
                .call(EditorRequest::OpenEditorBuffer(EditorOpenRequest {
                    workspace_id,
                    path,
                }));
            if needs_watch {
                connection
                    .outbox
                    .call(EditorRequest::WatchEditor(EditorWatchRequest {
                        workspace_id,
                    }))
            } else {
                None
            }
        };
        if let Some(watch_id) = watch_id {
            self.preview_pane
                .nvim_watches
                .insert((key, workspace_id), watch_id);
        }
    }

    /// Queues a local edit/keystroke batch immediately and flushes it to `condr-server`
    /// if the connection is online and idle. Keeps editing responsive even on high-latency
    /// or disconnected remote Workspaces.
    #[allow(dead_code)]
    pub(in crate::app) fn nvim_queue_local_keys(
        &mut self,
        key: ConnectionKey,
        pane_id: PaneId,
        keys: String,
    ) {
        let Some(editor) = self.preview_pane.editors.get_mut(&(key, pane_id)) else {
            return;
        };
        let Some(buffer_id) = editor.nvim.buffer_id else {
            return;
        };
        let workspace_id = editor.workspace_id;
        editor.nvim.sync_queue.enqueue(keys);
        editor.nvim.dirty = true;
        editor.dirty = true;
        self.nvim_flush_pending_sync(key, pane_id, workspace_id, buffer_id);
    }

    /// Dispatches the next queued local batch for `(key, pane_id)` when online and idle.
    #[allow(dead_code)]
    pub(in crate::app) fn nvim_flush_pending_sync(
        &mut self,
        key: ConnectionKey,
        pane_id: PaneId,
        workspace_id: WorkspaceId,
        buffer_id: i64,
    ) {
        let batch = self
            .preview_pane
            .editors
            .get_mut(&(key, pane_id))
            .and_then(|editor| editor.nvim.sync_queue.next_to_send());
        let Some(batch) = batch else {
            return;
        };
        let Some(connection) = self.connection_mut(key) else {
            // Connection dropped before send: re-queue locally without losing edits.
            if let Some(editor) = self.preview_pane.editors.get_mut(&(key, pane_id)) {
                editor.nvim.sync_queue.mark_offline();
            }
            return;
        };
        connection
            .outbox
            .call(EditorRequest::SendEditorKeys(EditorKeysRequest {
                workspace_id,
                buffer_id,
                keys: batch.keys,
            }));
    }

    /// Marks all Neovim buffers on `key` offline so edits continue queuing locally.
    #[allow(dead_code)]
    pub(in crate::app) fn nvim_connection_offline(&mut self, key: ConnectionKey) {
        for ((conn, _), editor) in &mut self.preview_pane.editors {
            if *conn == key && editor.nvim.available {
                editor.nvim.sync_queue.mark_offline();
            }
        }
    }

    /// Marks all Neovim buffers on `key` online and flushes queued local edits in FIFO order.
    #[allow(dead_code)]
    pub(in crate::app) fn nvim_connection_online(&mut self, key: ConnectionKey) {
        let to_flush: Vec<(PaneId, WorkspaceId, i64)> = self
            .preview_pane
            .editors
            .iter_mut()
            .filter_map(|((conn, pane_id), editor)| {
                if *conn == key && editor.nvim.available {
                    editor.nvim.sync_queue.mark_online();
                    let buffer_id = editor.nvim.buffer_id?;
                    Some((*pane_id, editor.workspace_id, buffer_id))
                } else {
                    None
                }
            })
            .collect();
        for (pane_id, workspace_id, buffer_id) in to_flush {
            self.nvim_flush_pending_sync(key, pane_id, workspace_id, buffer_id);
        }
    }

    /// Requests saving the server-side Neovim buffer via Condr's optimistic versioned write.
    #[allow(dead_code)]
    pub(in crate::app) fn nvim_save_buffer(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        buffer_id: i64,
    ) {
        if let Some(connection) = self.connection_mut(key) {
            connection
                .outbox
                .call(EditorRequest::SaveEditorBuffer(EditorSaveRequest {
                    workspace_id,
                    buffer_id,
                    force_overwrite: false,
                }));
        }
    }

    /// Resolves a coding-agent conflict banner (`Reload` or `KeepMine`).
    pub(in crate::app) fn nvim_resolve_conflict(
        &mut self,
        key: ConnectionKey,
        pane_id: PaneId,
        workspace_id: WorkspaceId,
        buffer_id: i64,
        action: EditorConflictAction,
    ) {
        if action == EditorConflictAction::ReloadFromDisk
            && let Some(editor) = self.preview_pane.editors.get_mut(&(key, pane_id))
        {
            editor.nvim.sync_queue.clear(editor.nvim.revision);
        }
        if let Some(connection) = self.connection_mut(key) {
            connection.outbox.call(EditorRequest::ResolveEditorConflict(
                EditorResolveConflictRequest {
                    workspace_id,
                    buffer_id,
                    action,
                },
            ));
        }
    }

    /// Triggers LSP completion or hover for the active Neovim cursor position.
    #[allow(dead_code)]
    pub(in crate::app) fn nvim_request_lsp(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        buffer_id: i64,
        hover: bool,
    ) {
        if let Some(connection) = self.connection_mut(key) {
            let reference = EditorBufferRef {
                workspace_id,
                buffer_id,
            };
            let req = if hover {
                EditorRequest::RequestEditorHover(reference)
            } else {
                EditorRequest::RequestEditorCompletion(reference)
            };
            connection.outbox.call(req);
        }
    }

    /// Handles an `EditorBufferSnapshot` answer (from Open, SendKeys, or ResolveConflict).
    /// Automatically drains the next queued local batch once the prior batch is acked.
    pub(in crate::app) fn nvim_snapshot_answered(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        outcome: Result<EditorBufferSnapshot, Failure>,
        cx: &mut App,
    ) -> bool {
        match outcome {
            Ok(snap) => {
                let mut updated = false;
                let mut to_flush = Vec::new();
                for ((conn, pane_id), editor) in &mut self.preview_pane.editors {
                    if *conn == key && editor.workspace_id == workspace_id {
                        editor.nvim.begin_remote_apply();
                        editor.nvim.apply_snapshot(snap.clone());
                        editor.dirty = editor.nvim.dirty;
                        editor.disk_changed = editor.nvim.conflict.is_some();
                        editor.nvim.end_remote_apply();
                        if editor.nvim.sync_queue.has_unsynced()
                            && let Some(buffer_id) = editor.nvim.buffer_id
                        {
                            to_flush.push((*pane_id, buffer_id));
                        }
                        updated = true;
                    }
                }
                for (pane_id, buffer_id) in to_flush {
                    self.nvim_flush_pending_sync(key, pane_id, workspace_id, buffer_id);
                }
                updated
            }
            Err(failure) if failure.is(kind::UNAVAILABLE) => {
                // Graceful fallback: server has no compatible `nvim`; keep plain EditorState.
                for ((conn, _), editor) in &mut self.preview_pane.editors {
                    if *conn == key && editor.workspace_id == workspace_id {
                        editor.nvim.available = false;
                        editor.nvim.buffer_id = None;
                    }
                }
                false
            }
            Err(failure) => {
                self.report_error(failure.message, cx);
                false
            }
        }
    }

    /// Handles a `SaveEditorBuffer` answer, flagging a conflict banner if the agent won the race.
    pub(in crate::app) fn nvim_save_answered(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        buffer_id: i64,
        outcome: Result<EditorSaveReply, Failure>,
        cx: &mut App,
    ) -> bool {
        match outcome {
            Ok(EditorSaveReply::Saved { .. }) => {
                for ((conn, _), editor) in &mut self.preview_pane.editors {
                    if *conn == key
                        && editor.workspace_id == workspace_id
                        && editor.nvim.buffer_id == Some(buffer_id)
                    {
                        editor.nvim.dirty = editor.nvim.sync_queue.has_unsynced();
                        editor.nvim.conflict = None;
                        editor.dirty = editor.nvim.dirty;
                        editor.disk_changed = false;
                    }
                }
                true
            }
            Ok(EditorSaveReply::Conflict { disk_version }) => {
                for ((conn, _), editor) in &mut self.preview_pane.editors {
                    if *conn == key
                        && editor.workspace_id == workspace_id
                        && editor.nvim.buffer_id == Some(buffer_id)
                    {
                        let base = editor.version.unwrap_or(0);
                        editor.nvim.conflict = Some((base, disk_version));
                        editor.disk_changed = true;
                    }
                }
                true
            }
            Err(failure) => {
                self.report_error(failure.message, cx);
                false
            }
        }
    }

    /// Applies a streaming `EditorUpdate` from `WatchEditor` with echo-loop suppression.
    pub(in crate::app) fn nvim_watch_updated(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        outcome: Result<EditorUpdate, Failure>,
    ) -> bool {
        let Ok(update) = outcome else {
            self.preview_pane.nvim_watches.remove(&(key, workspace_id));
            self.nvim_connection_offline(key);
            return false;
        };
        let mut changed = false;
        for ((conn, _), editor) in &mut self.preview_pane.editors {
            if *conn == key && editor.workspace_id == workspace_id {
                editor.nvim.begin_remote_apply();
                if editor.nvim.apply_update(update.clone()) {
                    editor.dirty = editor.nvim.dirty;
                    editor.disk_changed = editor.nvim.conflict.is_some();
                    changed = true;
                }
                editor.nvim.end_remote_apply();
            }
        }
        changed
    }

    /// Stores LSP completion items for the matching buffer's popover.
    pub(in crate::app) fn nvim_completion_answered(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        buffer_id: i64,
        items: Vec<EditorCompletionItem>,
    ) -> bool {
        let mut changed = false;
        for ((conn, _), editor) in &mut self.preview_pane.editors {
            if *conn == key
                && editor.workspace_id == workspace_id
                && editor.nvim.buffer_id == Some(buffer_id)
            {
                editor.nvim.completions = items.clone();
                editor.nvim.completion_selected = 0;
                changed = true;
            }
        }
        changed
    }

    /// Stores LSP hover contents for the matching buffer's tooltip.
    pub(in crate::app) fn nvim_hover_answered(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        buffer_id: i64,
        contents: String,
    ) -> bool {
        let mut changed = false;
        for ((conn, _), editor) in &mut self.preview_pane.editors {
            if *conn == key
                && editor.workspace_id == workspace_id
                && editor.nvim.buffer_id == Some(buffer_id)
            {
                editor.nvim.hover = (!contents.is_empty()).then(|| contents.clone());
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LocalSyncQueue, LocalSyncState, NvimEditorState, apply_lines_delta,
        encode_keystroke_for_nvim,
    };
    use condr_core::protocol::{EditorLinesDelta, EditorSyncStatus};

    #[test]
    fn local_sync_queue_coalesces_plain_edits_and_flushes_fifo() {
        let mut q = LocalSyncQueue::default();
        assert_eq!(q.state(false), LocalSyncState::Synced);

        q.enqueue("a".into());
        q.enqueue("b".into());
        q.enqueue("<CR>".into());
        assert_eq!(q.pending_count(), 2);
        assert_eq!(q.state(false), LocalSyncState::Pending { count: 2 });

        let first = q.next_to_send().expect("first batch");
        assert_eq!(first.keys, "ab");
        assert_eq!(q.state(false), LocalSyncState::Syncing);
        assert!(q.next_to_send().is_none(), "only one batch in flight");

        q.ack_in_flight(first.local_revision);
        let second = q.next_to_send().expect("second batch");
        assert_eq!(second.keys, "<CR>");
        q.ack_in_flight(second.local_revision);
        assert_eq!(q.state(false), LocalSyncState::Synced);
    }

    #[test]
    fn offline_requeues_in_flight_batch_and_preserves_edits_until_reconnect() {
        let mut q = LocalSyncQueue::default();
        q.enqueue("hello".into());
        let sent = q.next_to_send().unwrap();
        assert_eq!(sent.keys, "hello");

        q.mark_offline();
        assert_eq!(q.state(false), LocalSyncState::Offline { queued: 1 });
        assert!(q.next_to_send().is_none());

        q.enqueue("<Esc>".into());
        assert_eq!(q.state(false), LocalSyncState::Offline { queued: 2 });

        q.mark_online();
        let replayed = q.next_to_send().unwrap();
        assert_eq!(replayed.keys, "hello");
    }

    #[test]
    fn stale_remote_delta_is_ignored_while_local_edits_are_queued() {
        let mut state = NvimEditorState {
            available: true,
            buffer_id: Some(1),
            lines: vec!["local".into()],
            ..Default::default()
        };
        state.sync_queue.enqueue("x".into());
        state.sync_queue.enqueue("y".into());

        let stale = EditorLinesDelta {
            buffer_id: 1,
            revision: 1,
            first_line: 0,
            last_line: 1,
            lines: vec!["old server".into()],
            sync: EditorSyncStatus { dirty: false, conflicted: false, base_version: 1, disk_version: None },
        };
        assert!(!state.apply_update(condr_core::protocol::EditorUpdate::Lines(stale)));
        assert_eq!(state.lines, vec!["local"]);

        let fresh = EditorLinesDelta {
            buffer_id: 1,
            revision: 5,
            first_line: 0,
            last_line: 1,
            lines: vec!["localxy".into()],
            sync: EditorSyncStatus { dirty: false, conflicted: false, base_version: 1, disk_version: None },
        };
        assert!(state.apply_update(condr_core::protocol::EditorUpdate::Lines(fresh)));
        assert_eq!(state.lines, vec!["localxy"]);
    }

    #[test]
    fn echo_suppression_toggles_cleanly() {
        let mut state = NvimEditorState::default();
        assert!(!state.is_suppressing_echo());
        state.begin_remote_apply();
        assert!(state.is_suppressing_echo());
        state.end_remote_apply();
        assert!(!state.is_suppressing_echo());
    }

    #[test]
    fn lines_delta_and_key_encoding_work_correctly() {
        let mut lines = vec!["one".into(), "two".into()];
        apply_lines_delta(
            &mut lines,
            &EditorLinesDelta {
                buffer_id: 1,
                revision: 2,
                first_line: 1,
                last_line: 2,
                lines: vec!["TWO".into(), "three".into()],
                sync: EditorSyncStatus { dirty: false, conflicted: false, base_version: 1, disk_version: None },
            },
        );
        assert_eq!(lines, vec!["one", "TWO", "three"]);
        assert_eq!(
            encode_keystroke_for_nvim("escape", false, false, false).as_deref(),
            Some("<Esc>")
        );
        assert_eq!(
            encode_keystroke_for_nvim("s", true, false, false).as_deref(),
            Some("<C-s>")
        );
        assert_eq!(
            encode_keystroke_for_nvim("<", false, false, false).as_deref(),
            Some("<lt>")
        );
    }
}
