//! `EditorService`'s requests, responses, and streaming updates for the headless Neovim
//! backend.

use crate::WorkspaceId;
use relative_path::RelativePathBuf;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditorOpenRequest {
    pub workspace_id: WorkspaceId,
    pub path: RelativePathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditorBufferRef {
    pub workspace_id: WorkspaceId,
    pub buffer_id: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditorKeysRequest {
    pub workspace_id: WorkspaceId,
    pub buffer_id: i64,
    pub keys: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditorSaveRequest {
    pub workspace_id: WorkspaceId,
    pub buffer_id: i64,
    pub force_overwrite: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditorSaveReply {
    Saved { version: u64 },
    Conflict { disk_version: u64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditorConflictAction {
    ReloadFromDisk,
    KeepMineOverwrite,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditorResolveConflictRequest {
    pub workspace_id: WorkspaceId,
    pub buffer_id: i64,
    pub action: EditorConflictAction,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditorWatchRequest {
    pub workspace_id: WorkspaceId,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EditorModeKind {
    #[default]
    Normal,
    Insert,
    Visual,
    Replace,
    Command,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditorDiagnosticSeverity {
    Error,
    Warning,
    Info,
    Hint,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditorDiagnostic {
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub severity: EditorDiagnosticSeverity,
    pub message: String,
    pub source: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EditorSyncStatus {
    pub dirty: bool,
    pub conflicted: bool,
    pub base_version: u64,
    pub disk_version: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditorBufferSnapshot {
    pub buffer_id: i64,
    pub path: RelativePathBuf,
    pub revision: u64,
    pub lines: Vec<String>,
    pub mode: EditorModeKind,
    pub cursor_line: u32,
    pub cursor_col: u32,
    pub sync: EditorSyncStatus,
    pub diagnostics: Vec<EditorDiagnostic>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditorCompletionItem {
    pub label: String,
    pub detail: String,
    pub insert_text: String,
    pub kind: u32,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EditorCompletionList {
    pub items: Vec<EditorCompletionItem>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EditorHoverInfo {
    pub contents: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditorLinesDelta {
    pub buffer_id: i64,
    pub revision: u64,
    pub first_line: u32,
    pub last_line: u32,
    pub lines: Vec<String>,
    pub sync: EditorSyncStatus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EditorCursorUpdate {
    pub buffer_id: i64,
    pub mode: EditorModeKind,
    pub cursor_line: u32,
    pub cursor_col: u32,
    pub sync: EditorSyncStatus,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditorDiagnosticsUpdate {
    pub buffer_id: i64,
    pub diagnostics: Vec<EditorDiagnostic>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditorReloadedUpdate {
    pub buffer_id: i64,
    pub path: RelativePathBuf,
    pub new_version: u64,
    pub lines: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditorConflictUpdate {
    pub buffer_id: i64,
    pub path: RelativePathBuf,
    pub base_version: u64,
    pub disk_version: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EditorUpdate {
    Lines(EditorLinesDelta),
    Cursor(EditorCursorUpdate),
    Diagnostics(EditorDiagnosticsUpdate),
    Reloaded(EditorReloadedUpdate),
    Conflict(EditorConflictUpdate),
}
