//! Client-side state, local-edit-then-sync queue, LSP diagnostic decorations, and protocol
//! helpers for driving the Preview Pane's `gpui-component` Editor from Condr's server-side
//! headless Neovim engine (`EditorService`).
//!
//! Architecture:
//! - **Separation of presentation and brain**: `gpui-kit::component::input` (backed by
//!   `gpui-component`) renders text, syntax highlighting, line numbers, gutter marks, and
//!   LSP diagnostic markers; headless Neovim on `condr-server` owns modal semantics, LSP,
//!   and macros.
//! - **Local-edit-then-sync**: Edits apply immediately to the local GPUI `EditorState`
//!   (zero latency on remote Workspaces and full resilience across disconnects), are queued
//!   locally in FIFO order, and synchronize asynchronously to `condr-server` when online.
//! - **Echo-loop & stale-delta protection**: Applying remote snapshots/deltas raises
//!   `suppress_echo` so `InputEvent::Change` never re-queues server output as a local edit,
//!   and stale server deltas behind `local_revision` are ignored while local edits are queued.

use std::collections::VecDeque;
use std::ops::Range;

use condr_core::WorkspaceId;
use condr_core::protocol::{
    EditorBufferRef, EditorBufferSnapshot, EditorCompletionItem, EditorConflictAction,
    EditorDiagnostic, EditorDiagnosticSeverity, EditorKeysRequest, EditorLinesDelta,
    EditorModeKind, EditorOpenRequest, EditorRequest, EditorResolveConflictRequest,
    EditorSaveReply, EditorSaveRequest, EditorUpdate, EditorWatchRequest, Failure, kind,
};
use gpui_kit::component::input::{
    GutterDecoration, GutterDecorationCollection, OverviewRulerDecoration,
    OverviewRulerDecorationCollection, OverviewRulerLane,
};
use relative_path::RelativePathBuf;

use super::*;

/// Overview ruler opacity matching `change_marks.rs`.
const DIAG_RULER_OPACITY: f32 = 0.85;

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
    /// Client `local_revision` and Neovim `on_lines` revision live in separate spaces, so
    /// remote deltas are held back whenever local key batches are still unsynced.
    pub(in crate::app) fn should_apply_remote_delta(&self, _remote_revision: u64) -> bool {
        !self.has_unsynced()
    }
}

/// Gutter and right-lane scrollbar decorations for LSP errors & warnings inside
/// `gpui-kit::component::input::EditorState`.
#[derive(Default)]
struct DiagnosticMarks {
    collections: Option<(
        GutterDecorationCollection,
        OverviewRulerDecorationCollection,
    )>,
}

impl DiagnosticMarks {
    fn ensure_collections(&mut self, state: &Entity<EditorState>, cx: &mut App) {
        if self.collections.is_none() {
            self.collections = Some(state.update(cx, |state, cx| {
                (
                    state.create_gutter_decorations_collection(Vec::new(), cx),
                    state.create_overview_ruler_decorations_collection(Vec::new(), cx),
                )
            }));
        }
    }

    fn apply(
        &mut self,
        state: &Entity<EditorState>,
        diagnostics: &[EditorDiagnostic],
        cx: &mut App,
    ) {
        if diagnostics.is_empty() {
            if let Some((gutter, ruler)) = &self.collections {
                gutter.set(Vec::new(), cx);
                ruler.set(Vec::new(), cx);
            }
            return;
        }
        self.ensure_collections(state, cx);
        let text = state.read(cx).value();
        let ranges = diagnostic_byte_ranges(text.as_ref(), diagnostics);
        let theme = cx.theme();
        let mut gutter_bars = Vec::with_capacity(ranges.len());
        let mut ruler_marks = Vec::with_capacity(ranges.len());
        for (range, severity) in ranges {
            let color = match severity {
                EditorDiagnosticSeverity::Error => theme.danger,
                EditorDiagnosticSeverity::Warning => theme.warning,
                _ => theme.muted_foreground,
            };
            gutter_bars.push(GutterDecoration::new(range.clone()).with_color(color));
            ruler_marks.push(
                OverviewRulerDecoration::new(range)
                    .with_lane(OverviewRulerLane::Right)
                    .with_color(color.opacity(DIAG_RULER_OPACITY)),
            );
        }
        if let Some((gutter, ruler)) = &self.collections {
            gutter.set(gutter_bars, cx);
            ruler.set(ruler_marks, cx);
        }
    }
}

/// Converts 0-based line/column LSP diagnostics into clamped UTF-8 byte ranges within `text`.
pub(in crate::app) fn diagnostic_byte_ranges(
    text: &str,
    diagnostics: &[EditorDiagnostic],
) -> Vec<(Range<usize>, EditorDiagnosticSeverity)> {
    if text.is_empty() || diagnostics.is_empty() {
        return Vec::new();
    }
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(at, _)| at + 1))
        .collect();
    let line_count = line_starts.len();

    let mut out = Vec::with_capacity(diagnostics.len());
    for diag in diagnostics {
        let start_line = (diag.start_line as usize).min(line_count.saturating_sub(1));
        let end_line = (diag.end_line as usize).clamp(start_line, line_count.saturating_sub(1));

        let start_line_byte = line_starts[start_line];
        let start_line_end = line_starts
            .get(start_line + 1)
            .copied()
            .unwrap_or(text.len());
        let end_line_byte = line_starts[end_line];
        let end_line_end = line_starts
            .get(end_line + 1)
            .copied()
            .unwrap_or(text.len());

        let start = clamp_utf8_offset(
            text,
            (start_line_byte + diag.start_col as usize).min(start_line_end),
        );
        let mut end = clamp_utf8_offset(
            text,
            (end_line_byte + diag.end_col as usize).min(end_line_end),
        );
        if end <= start {
            end = start_line_end;
        }
        out.push((start..end.max(start), diag.severity));
    }
    out
}

fn clamp_utf8_offset(text: &str, mut byte_offset: usize) -> usize {
    byte_offset = byte_offset.min(text.len());
    while byte_offset > 0 && !text.is_char_boundary(byte_offset) {
        byte_offset -= 1;
    }
    byte_offset
}

/// Maps an LSP `CompletionItemKind` numeric code to a compact display tag.
pub(in crate::app) fn completion_kind_label(kind: u32) -> &'static str {
    match kind {
        1 => "Text",
        2 => "Method",
        3 => "Fn",
        4 => "Ctor",
        5 => "Field",
        6 => "Var",
        7 => "Class",
        8 => "Interface",
        9 => "Mod",
        10 => "Prop",
        11 => "Unit",
        12 => "Value",
        13 => "Enum",
        14 => "Keyword",
        15 => "Snippet",
        16 => "Color",
        17 => "File",
        18 => "Ref",
        19 => "Folder",
        20 => "EnumMember",
        21 => "Const",
        22 => "Struct",
        23 => "Event",
        24 => "Op",
        25 => "TypeParam",
        _ => "",
    }
}

/// Per-pane Neovim editor state maintained in `condr-gui`.
#[derive(Default)]
pub(in crate::app) struct NvimEditorState {
    pub(in crate::app) buffer_id: Option<i64>,
    pub(in crate::app) available: bool,
    pub(in crate::app) revision: u64,
    pub(in crate::app) mode: EditorModeKind,
    pub(in crate::app) cursor_line: u32,
    pub(in crate::app) cursor_col: u32,
    pub(in crate::app) dirty: bool,
    pub(in crate::app) conflict: Option<(u64, u64)>,
    pub(in crate::app) lines: Vec<String>,
    pub(in crate::app) diagnostics: Vec<EditorDiagnostic>,
    pub(in crate::app) completions: Vec<EditorCompletionItem>,
    pub(in crate::app) completion_selected: usize,
    pub(in crate::app) hover: Option<String>,
    pub(in crate::app) sync_queue: LocalSyncQueue,
    suppress_echo: bool,
    diagnostic_marks: DiagnosticMarks,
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

    /// Resets per-file Neovim state when the Preview Pane switches to a different file.
    pub(in crate::app) fn reset(&mut self, state: &Entity<EditorState>, cx: &mut App) {
        self.buffer_id = None;
        self.available = false;
        self.revision = 0;
        self.mode = EditorModeKind::default();
        self.cursor_line = 0;
        self.cursor_col = 0;
        self.dirty = false;
        self.conflict = None;
        self.lines.clear();
        self.diagnostics.clear();
        self.completions.clear();
        self.completion_selected = 0;
        self.hover = None;
        self.sync_queue.clear(0);
        self.suppress_echo = false;
        self.diagnostic_marks.apply(state, &[], cx);
    }

    /// Paints current LSP diagnostics into `EditorState`'s gutter and right overview ruler.
    pub(in crate::app) fn sync_diagnostic_marks(&mut self, state: &Entity<EditorState>, cx: &mut App) {
        self.diagnostic_marks.apply(state, &self.diagnostics, cx);
    }

    pub(in crate::app) fn apply_snapshot(&mut self, snap: EditorBufferSnapshot, is_key_ack: bool) {
        self.available = true;
        self.buffer_id = Some(snap.buffer_id);
        if is_key_ack {
            self.sync_queue.ack_in_flight(snap.revision);
        }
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

    pub(in crate::app) fn conflict_banner_labels(&self) -> Option<(String, String, String)> {
        self.conflict.map(|_| {
            (
                rust_i18n::t!("preview.nvim_conflict_banner").into_owned(),
                rust_i18n::t!("preview.nvim_conflict_reload").into_owned(),
                rust_i18n::t!("preview.nvim_conflict_keep_mine").into_owned(),
            )
        })
    }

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

    pub(in crate::app) fn nvim_close_buffer(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        buffer_id: i64,
    ) {
        if let Some(connection) = self.connection_mut(key) {
            connection
                .outbox
                .call(EditorRequest::CloseEditorBuffer(EditorBufferRef {
                    workspace_id,
                    buffer_id,
                }));
        }
    }

    pub(in crate::app) fn nvim_connection_offline(&mut self, key: ConnectionKey) {
        self.preview_pane
            .nvim_watches
            .retain(|(conn, _), _| *conn != key);
        for ((conn, _), editor) in &mut self.preview_pane.editors {
            if *conn == key && editor.nvim.available {
                editor.nvim.sync_queue.mark_offline();
            }
        }
    }

    pub(in crate::app) fn nvim_connection_online(&mut self, key: ConnectionKey) {
        let mut to_reopen: Vec<(WorkspaceId, RelativePathBuf)> = Vec::new();
        let mut to_flush: Vec<(PaneId, WorkspaceId, i64)> = Vec::new();
        for ((conn, pane_id), editor) in &mut self.preview_pane.editors {
            if *conn != key {
                continue;
            }
            if editor.nvim.available {
                editor.nvim.sync_queue.mark_online();
                if let Some((path, _)) = &editor.shown
                    && editor.content == FileViewContent::Text
                    && editor.version.is_some()
                    && (rendering_for(path).is_none() || editor.source)
                {
                    to_reopen.push((editor.workspace_id, path.clone()));
                } else if let Some(buffer_id) = editor.nvim.buffer_id {
                    to_flush.push((*pane_id, editor.workspace_id, buffer_id));
                }
            }
        }
        for (workspace_id, path) in to_reopen {
            self.nvim_open_buffer(key, workspace_id, path);
        }
        for (pane_id, workspace_id, buffer_id) in to_flush {
            self.nvim_flush_pending_sync(key, pane_id, workspace_id, buffer_id);
        }
    }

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

    pub(in crate::app) fn nvim_trigger_completion(&mut self, key: ConnectionKey, pane_id: PaneId) {
        let Some(editor) = self.preview_pane.editors.get(&(key, pane_id)) else {
            return;
        };
        let Some(buffer_id) = editor.nvim.buffer_id else {
            return;
        };
        self.nvim_request_lsp(key, editor.workspace_id, buffer_id, false);
    }

    pub(in crate::app) fn nvim_trigger_hover(&mut self, key: ConnectionKey, pane_id: PaneId) {
        let Some(editor) = self.preview_pane.editors.get(&(key, pane_id)) else {
            return;
        };
        let Some(buffer_id) = editor.nvim.buffer_id else {
            return;
        };
        self.nvim_request_lsp(key, editor.workspace_id, buffer_id, true);
    }

    pub(in crate::app) fn nvim_dismiss_overlays(
        &mut self,
        key: ConnectionKey,
        pane_id: PaneId,
    ) -> bool {
        let Some(editor) = self.preview_pane.editors.get_mut(&(key, pane_id)) else {
            return false;
        };
        let had = !editor.nvim.completions.is_empty() || editor.nvim.hover.is_some();
        editor.nvim.completions.clear();
        editor.nvim.completion_selected = 0;
        editor.nvim.hover = None;
        had
    }

    pub(in crate::app) fn nvim_accept_completion(
        &mut self,
        key: ConnectionKey,
        pane_id: PaneId,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.preview_pane.editors.get_mut(&(key, pane_id)) else {
            return;
        };
        let Some(item) = editor.nvim.completions.get(index) else {
            return;
        };
        let text = if item.insert_text.is_empty() {
            item.label.clone()
        } else {
            item.insert_text.clone()
        };
        editor.nvim.completions.clear();
        editor.nvim.completion_selected = 0;
        editor.nvim.begin_remote_apply();
        editor.state.update(cx, |state, cx| {
            state.insert(&text, window, cx);
        });
        editor.nvim.end_remote_apply();
        let dirty =
            editor.version.is_some() && editor.state.read(cx).value().as_ref() != editor.base_text;
        editor.dirty = dirty;
        editor.nvim.dirty |= dirty;
        self.schedule_change_marks(key, pane_id, cx);
        cx.notify();
    }

    pub(in crate::app) fn nvim_jump_to_diagnostic(
        &mut self,
        key: ConnectionKey,
        pane_id: PaneId,
        line: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = self.preview_pane.editors.get(&(key, pane_id)) {
            editor.state.update(cx, |state, cx| {
                land_on_line(state, line, window, cx);
            });
        }
    }

    pub(in crate::app) fn nvim_snapshot_answered(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        outcome: Result<EditorBufferSnapshot, Failure>,
        is_key_ack: bool,
        reloaded_from_disk: bool,
        cx: &mut App,
    ) -> bool {
        match outcome {
            Ok(snap) => {
                let mut updated = false;
                let mut to_flush = Vec::new();
                let mut to_reload_files = Vec::new();
                for ((conn, pane_id), editor) in &mut self.preview_pane.editors {
                    let matches_pane = editor.nvim.buffer_id == Some(snap.buffer_id)
                        || editor.shown.as_ref().is_some_and(|(p, _)| *p == snap.path);
                    if *conn == key && editor.workspace_id == workspace_id && matches_pane {
                        editor.nvim.begin_remote_apply();
                        editor.nvim.apply_snapshot(snap.clone(), is_key_ack);
                        if reloaded_from_disk {
                            editor.dirty = false;
                            editor.disk_changed = false;
                            editor.version = None;
                            editor.shown = Some((snap.path.clone(), 0));
                            to_reload_files.push(snap.path.clone());
                        } else {
                            let local_dirty = editor.version.is_some()
                                && editor.state.read(cx).value().as_ref() != editor.base_text;
                            editor.dirty = editor.nvim.dirty || local_dirty;
                            editor.disk_changed |= editor.nvim.conflict.is_some();
                        }
                        editor.nvim.sync_diagnostic_marks(&editor.state, cx);
                        editor.nvim.end_remote_apply();
                        if editor.nvim.sync_queue.has_unsynced()
                            && let Some(buffer_id) = editor.nvim.buffer_id
                        {
                            to_flush.push((*pane_id, buffer_id));
                        }
                        updated = true;
                    }
                }
                for path in to_reload_files {
                    self.request_file(key, workspace_id, path);
                }
                for (pane_id, buffer_id) in to_flush {
                    self.nvim_flush_pending_sync(key, pane_id, workspace_id, buffer_id);
                }
                updated
            }
            Err(failure) if failure.is(kind::UNAVAILABLE) => {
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

    pub(in crate::app) fn nvim_watch_updated(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        outcome: Result<EditorUpdate, Failure>,
        cx: &mut App,
    ) -> bool {
        let Ok(update) = outcome else {
            self.preview_pane.nvim_watches.remove(&(key, workspace_id));
            self.nvim_connection_offline(key);
            return false;
        };
        let is_diag = matches!(update, EditorUpdate::Diagnostics(_));
        let reloaded_info = match &update {
            EditorUpdate::Reloaded(reloaded) => {
                Some((reloaded.path.clone(), reloaded.new_version))
            }
            _ => None,
        };
        let mut changed = false;
        let mut to_reload_files = Vec::new();
        for ((conn, _), editor) in &mut self.preview_pane.editors {
            if *conn == key && editor.workspace_id == workspace_id {
                let local_dirty = editor.version.is_some()
                    && editor.state.read(cx).value().as_ref() != editor.base_text;
                editor.nvim.begin_remote_apply();
                if editor.nvim.apply_update(update.clone()) {
                    if let Some((path, new_version)) = &reloaded_info {
                        if local_dirty {
                            // Preserve unsaved local GPUI edits and surface the disk change.
                            editor.dirty = true;
                            editor.disk_changed = true;
                            editor.nvim.dirty = true;
                            editor.nvim.conflict =
                                Some((editor.version.unwrap_or(0), *new_version));
                        } else {
                            editor.dirty = false;
                            editor.disk_changed = false;
                            editor.version = None;
                            editor.shown = Some((path.clone(), 0));
                            to_reload_files.push(path.clone());
                        }
                    } else {
                        editor.dirty = editor.nvim.dirty || local_dirty;
                        editor.disk_changed |= editor.nvim.conflict.is_some();
                    }
                    if is_diag {
                        editor.nvim.sync_diagnostic_marks(&editor.state, cx);
                    }
                    changed = true;
                }
                editor.nvim.end_remote_apply();
            }
        }
        for path in to_reload_files {
            self.request_file(key, workspace_id, path);
        }
        changed
    }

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
        diagnostic_byte_ranges, encode_keystroke_for_nvim,
    };
    use condr_core::protocol::{
        EditorDiagnostic, EditorDiagnosticSeverity, EditorLinesDelta, EditorSyncStatus,
    };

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
            sync: EditorSyncStatus {
                dirty: false,
                conflicted: false,
                base_version: 1,
                disk_version: None,
            },
        };
        assert!(!state.apply_update(condr_core::protocol::EditorUpdate::Lines(stale)));
        assert_eq!(state.lines, vec!["local"]);

        // Even a higher server revision is held back while local edits remain unsynced.
        let while_unsynced = EditorLinesDelta {
            buffer_id: 1,
            revision: 5,
            first_line: 0,
            last_line: 1,
            lines: vec!["server-ahead".into()],
            sync: EditorSyncStatus {
                dirty: false,
                conflicted: false,
                base_version: 1,
                disk_version: None,
            },
        };
        assert!(!state.apply_update(condr_core::protocol::EditorUpdate::Lines(
            while_unsynced.clone()
        )));
        assert_eq!(state.lines, vec!["local"]);

        // Once the queued batch is sent and acknowledged, remote deltas apply cleanly.
        let batch = state.sync_queue.next_to_send().expect("queued batch");
        assert_eq!(batch.keys, "xy");
        state.sync_queue.ack_in_flight(5);
        assert!(state.apply_update(condr_core::protocol::EditorUpdate::Lines(while_unsynced)));
        assert_eq!(state.lines, vec!["server-ahead"]);
    }

    #[test]
    fn non_key_snapshot_does_not_ack_in_flight_key_batch() {
        let mut state = NvimEditorState {
            available: true,
            buffer_id: Some(1),
            lines: vec!["local".into()],
            ..Default::default()
        };
        state.sync_queue.enqueue("a".into());
        let _in_flight = state.sync_queue.next_to_send().expect("in-flight batch");

        let snap = condr_core::protocol::EditorBufferSnapshot {
            buffer_id: 1,
            path: "src/main.rs".into(),
            revision: 2,
            lines: vec!["server".into()],
            mode: condr_core::protocol::EditorModeKind::Normal,
            cursor_line: 0,
            cursor_col: 0,
            sync: EditorSyncStatus {
                dirty: false,
                conflicted: false,
                base_version: 1,
                disk_version: None,
            },
            diagnostics: Vec::new(),
        };
        state.apply_snapshot(snap.clone(), false);
        assert!(
            state.sync_queue.has_unsynced(),
            "non-key snapshot must not drop in-flight key batch"
        );
        assert_eq!(state.lines, vec!["local"]);

        state.apply_snapshot(snap, true);
        assert!(!state.sync_queue.has_unsynced());
        assert_eq!(state.lines, vec!["server"]);
    }

    #[test]
    fn diagnostic_byte_ranges_map_lines_and_clamp_utf8_boundaries() {
        let text = "fn main() {\n    let x = foo();\n}\n";
        let diags = vec![
            EditorDiagnostic {
                start_line: 1,
                end_line: 1,
                start_col: 12,
                end_col: 17,
                severity: EditorDiagnosticSeverity::Error,
                message: "cannot find function `foo`".into(),
                source: "rustc".into(),
            },
            EditorDiagnostic {
                start_line: 99,
                end_line: 99,
                start_col: 0,
                end_col: 5,
                severity: EditorDiagnosticSeverity::Warning,
                message: "clamped".into(),
                source: "clippy".into(),
            },
        ];
        let ranges = diagnostic_byte_ranges(text, &diags);
        assert_eq!(ranges.len(), 2);
        assert_eq!(&text[ranges[0].0.clone()], "foo()");
        assert_eq!(ranges[0].1, EditorDiagnosticSeverity::Error);
        assert_eq!(ranges[1].1, EditorDiagnosticSeverity::Warning);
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
                sync: EditorSyncStatus {
                    dirty: false,
                    conflicted: false,
                    base_version: 1,
                    disk_version: None,
                },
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
