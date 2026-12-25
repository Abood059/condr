//! Client-side state and protocol helpers for driving the Preview Pane from Condr's
//! server-side headless Neovim engine (`EditorService`).
//!
//! Keeps `condr-gui` as a pure native GPUI rendering/input layer: keystrokes are encoded
//! into Neovim notation and forwarded to `condr-server`, while incremental line deltas,
//! modal cursor state, LSP diagnostics, completion items, hover text, and coding-agent
//! conflict alerts arrive via `EditorService` answers and watches.

use condr_core::protocol::{
    EditorBufferRef, EditorBufferSnapshot, EditorCompletionItem, EditorConflictAction,
    EditorDiagnostic, EditorDiagnosticSeverity, EditorKeysRequest, EditorLinesDelta,
    EditorModeKind, EditorOpenRequest, EditorRequest, EditorResolveConflictRequest,
    EditorSaveReply, EditorSaveRequest, EditorUpdate, EditorWatchRequest, Failure, kind,
};
use condr_core::WorkspaceId;
use relative_path::RelativePathBuf;

use super::*;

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
}

impl NvimEditorState {
    pub(in crate::app) fn apply_snapshot(&mut self, snap: EditorBufferSnapshot) {
        self.available = true;
        self.buffer_id = Some(snap.buffer_id);
        self.revision = snap.revision;
        self.lines = snap.lines;
        self.mode = snap.mode;
        self.cursor_line = snap.cursor_line;
        self.cursor_col = snap.cursor_col;
        self.dirty = snap.sync.dirty;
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
                apply_lines_delta(&mut self.lines, &delta);
                self.revision = delta.revision;
                self.dirty = delta.sync.dirty;
                if delta.sync.conflicted {
                    self.conflict = Some((
                        delta.sync.base_version,
                        delta.sync.disk_version.unwrap_or(0),
                    ));
                }
                true
            }
            EditorUpdate::Cursor(cursor) if self.buffer_id == Some(cursor.buffer_id) => {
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

    #[allow(dead_code)]
    pub(in crate::app) fn conflict_banner_labels(&self) -> Option<(String, String, String)> {
        self.conflict.map(|_| {
            (
                rust_i18n::t!("preview.nvim_conflict_banner").into_owned(),
                rust_i18n::t!("preview.nvim_conflict_reload").into_owned(),
                rust_i18n::t!("preview.nvim_conflict_keep_mine").into_owned(),
            )
        })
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

    /// Forwards encoded Neovim key notation for an open buffer.
    #[allow(dead_code)]
    pub(in crate::app) fn nvim_send_keys(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        buffer_id: i64,
        keys: String,
    ) {
        if let Some(connection) = self.connection_mut(key) {
            connection
                .outbox
                .call(EditorRequest::SendEditorKeys(EditorKeysRequest {
                    workspace_id,
                    buffer_id,
                    keys,
                }));
        }
    }

    /// Saves an open Neovim buffer through Condr's optimistic versioned writer.
    #[allow(dead_code)]
    pub(in crate::app) fn nvim_save_buffer(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        buffer_id: i64,
        force_overwrite: bool,
    ) {
        if let Some(connection) = self.connection_mut(key) {
            connection
                .outbox
                .call(EditorRequest::SaveEditorBuffer(EditorSaveRequest {
                    workspace_id,
                    buffer_id,
                    force_overwrite,
                }));
        }
    }

    /// Resolves a coding-agent disk conflict by reloading or keeping manual edits.
    #[allow(dead_code)]
    pub(in crate::app) fn nvim_resolve_conflict(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        buffer_id: i64,
        action: EditorConflictAction,
    ) {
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

    /// Requests LSP completion or hover for an open Neovim buffer.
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
                for ((conn, _), editor) in &mut self.preview_pane.editors {
                    if *conn == key && editor.workspace_id == workspace_id {
                        editor.nvim.apply_snapshot(snap.clone());
                        editor.dirty = editor.nvim.dirty;
                        editor.disk_changed = editor.nvim.conflict.is_some();
                        updated = true;
                    }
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
                        editor.nvim.dirty = false;
                        editor.nvim.conflict = None;
                        editor.dirty = false;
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

    /// Applies a streaming `EditorUpdate` from `WatchEditor`.
    pub(in crate::app) fn nvim_watch_updated(
        &mut self,
        key: ConnectionKey,
        workspace_id: WorkspaceId,
        outcome: Result<EditorUpdate, Failure>,
    ) -> bool {
        let Ok(update) = outcome else {
            self.preview_pane.nvim_watches.remove(&(key, workspace_id));
            return false;
        };
        let mut changed = false;
        for ((conn, _), editor) in &mut self.preview_pane.editors {
            if *conn == key
                && editor.workspace_id == workspace_id
                && editor.nvim.apply_update(update.clone())
            {
                editor.dirty = editor.nvim.dirty;
                editor.disk_changed = editor.nvim.conflict.is_some();
                changed = true;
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
