//! Wire conversions for `EditorService`'s messages.

use crate::protocol::calls::CallPayload;
use super::{WireResult, member, relative_path, workspace};
use crate::protocol as domain;

fn encode_mode(mode: domain::EditorModeKind) -> i32 {
    match mode {
        domain::EditorModeKind::Normal => super::EditorModeKind::Normal as i32,
        domain::EditorModeKind::Insert => super::EditorModeKind::Insert as i32,
        domain::EditorModeKind::Visual => super::EditorModeKind::Visual as i32,
        domain::EditorModeKind::Replace => super::EditorModeKind::Replace as i32,
        domain::EditorModeKind::Command => super::EditorModeKind::Command as i32,
        domain::EditorModeKind::Other => super::EditorModeKind::Other as i32,
    }
}

fn decode_mode(raw: i32) -> domain::EditorModeKind {
    match super::EditorModeKind::try_from(raw) {
        Ok(super::EditorModeKind::Normal) => domain::EditorModeKind::Normal,
        Ok(super::EditorModeKind::Insert) => domain::EditorModeKind::Insert,
        Ok(super::EditorModeKind::Visual) => domain::EditorModeKind::Visual,
        Ok(super::EditorModeKind::Replace) => domain::EditorModeKind::Replace,
        Ok(super::EditorModeKind::Command) => domain::EditorModeKind::Command,
        _ => domain::EditorModeKind::Other,
    }
}

fn encode_severity(sev: domain::EditorDiagnosticSeverity) -> i32 {
    match sev {
        domain::EditorDiagnosticSeverity::Error => super::EditorDiagnosticSeverity::Error as i32,
        domain::EditorDiagnosticSeverity::Warning => {
            super::EditorDiagnosticSeverity::Warning as i32
        }
        domain::EditorDiagnosticSeverity::Info => super::EditorDiagnosticSeverity::Info as i32,
        domain::EditorDiagnosticSeverity::Hint => super::EditorDiagnosticSeverity::Hint as i32,
    }
}

fn decode_severity(raw: i32) -> domain::EditorDiagnosticSeverity {
    match super::EditorDiagnosticSeverity::try_from(raw) {
        Ok(super::EditorDiagnosticSeverity::Error) => domain::EditorDiagnosticSeverity::Error,
        Ok(super::EditorDiagnosticSeverity::Warning) => domain::EditorDiagnosticSeverity::Warning,
        Ok(super::EditorDiagnosticSeverity::Info) => domain::EditorDiagnosticSeverity::Info,
        _ => domain::EditorDiagnosticSeverity::Hint,
    }
}

fn encode_sync(sync: domain::EditorSyncStatus) -> super::EditorSyncStatus {
    super::EditorSyncStatus {
        dirty: sync.dirty,
        conflicted: sync.conflicted,
        base_version: sync.base_version,
        disk_version: sync.disk_version,
    }
}

fn decode_sync(sync: Option<super::EditorSyncStatus>) -> domain::EditorSyncStatus {
    sync.map_or_else(domain::EditorSyncStatus::default, |s| {
        domain::EditorSyncStatus {
            dirty: s.dirty,
            conflicted: s.conflicted,
            base_version: s.base_version,
            disk_version: s.disk_version,
        }
    })
}

fn encode_diagnostic(d: &domain::EditorDiagnostic) -> super::EditorDiagnostic {
    super::EditorDiagnostic {
        start_line: d.start_line,
        start_col: d.start_col,
        end_line: d.end_line,
        end_col: d.end_col,
        severity: encode_severity(d.severity),
        message: d.message.clone(),
        source: d.source.clone(),
    }
}

fn decode_diagnostic(d: super::EditorDiagnostic) -> domain::EditorDiagnostic {
    domain::EditorDiagnostic {
        start_line: d.start_line,
        start_col: d.start_col,
        end_line: d.end_line,
        end_col: d.end_col,
        severity: decode_severity(d.severity),
        message: d.message,
        source: d.source,
    }
}

impl CallPayload for domain::EditorOpenRequest {
    type Wire = super::EditorOpenRequest;

    fn to_wire(&self) -> Result<Self::Wire, String> {
        Ok(super::EditorOpenRequest {
            workspace_id: self.workspace_id.as_u64(),
            path: self.path.to_string(),
        })
    }

    fn from_wire(m: Self::Wire) -> WireResult<Self> {
        Ok(Self {
            workspace_id: workspace(m.workspace_id),
            path: relative_path(m.path)?,
        })
    }
}

impl CallPayload for domain::EditorBufferRef {
    type Wire = super::EditorBufferRef;

    fn to_wire(&self) -> Result<Self::Wire, String> {
        Ok(super::EditorBufferRef {
            workspace_id: self.workspace_id.as_u64(),
            buffer_id: self.buffer_id,
        })
    }

    fn from_wire(m: Self::Wire) -> WireResult<Self> {
        Ok(Self {
            workspace_id: workspace(m.workspace_id),
            buffer_id: m.buffer_id,
        })
    }
}

impl CallPayload for domain::EditorKeysRequest {
    type Wire = super::EditorKeysRequest;

    fn to_wire(&self) -> Result<Self::Wire, String> {
        Ok(super::EditorKeysRequest {
            workspace_id: self.workspace_id.as_u64(),
            buffer_id: self.buffer_id,
            keys: self.keys.clone(),
        })
    }

    fn from_wire(m: Self::Wire) -> WireResult<Self> {
        Ok(Self {
            workspace_id: workspace(m.workspace_id),
            buffer_id: m.buffer_id,
            keys: m.keys,
        })
    }
}

impl CallPayload for domain::EditorSaveRequest {
    type Wire = super::EditorSaveRequest;

    fn to_wire(&self) -> Result<Self::Wire, String> {
        Ok(super::EditorSaveRequest {
            workspace_id: self.workspace_id.as_u64(),
            buffer_id: self.buffer_id,
            force_overwrite: self.force_overwrite,
        })
    }

    fn from_wire(m: Self::Wire) -> WireResult<Self> {
        Ok(Self {
            workspace_id: workspace(m.workspace_id),
            buffer_id: m.buffer_id,
            force_overwrite: m.force_overwrite,
        })
    }
}

impl CallPayload for domain::EditorSaveReply {
    type Wire = super::EditorSaveReply;

    fn to_wire(&self) -> Result<Self::Wire, String> {
        let outcome = match *self {
            Self::Saved { version } => super::editor_save_reply::Outcome::SavedVersion(version),
            Self::Conflict { disk_version } => {
                super::editor_save_reply::Outcome::ConflictDiskVersion(disk_version)
            }
        };
        Ok(super::EditorSaveReply {
            outcome: Some(outcome),
        })
    }

    fn from_wire(m: Self::Wire) -> WireResult<Self> {
        match member(m.outcome)? {
            super::editor_save_reply::Outcome::SavedVersion(version) => {
                Ok(Self::Saved { version })
            }
            super::editor_save_reply::Outcome::ConflictDiskVersion(disk_version) => {
                Ok(Self::Conflict { disk_version })
            }
        }
    }
}

impl CallPayload for domain::EditorResolveConflictRequest {
    type Wire = super::EditorResolveConflictRequest;

    fn to_wire(&self) -> Result<Self::Wire, String> {
        let action = match self.action {
            domain::EditorConflictAction::ReloadFromDisk => {
                super::EditorConflictAction::ReloadFromDisk as i32
            }
            domain::EditorConflictAction::KeepMineOverwrite => {
                super::EditorConflictAction::KeepMineOverwrite as i32
            }
        };
        Ok(super::EditorResolveConflictRequest {
            workspace_id: self.workspace_id.as_u64(),
            buffer_id: self.buffer_id,
            action,
        })
    }

    fn from_wire(m: Self::Wire) -> WireResult<Self> {
        let action = match super::EditorConflictAction::try_from(m.action) {
            Ok(super::EditorConflictAction::ReloadFromDisk) => {
                domain::EditorConflictAction::ReloadFromDisk
            }
            Ok(super::EditorConflictAction::KeepMineOverwrite) => {
                domain::EditorConflictAction::KeepMineOverwrite
            }
            _ => return Err(super::WireError::Unknown),
        };
        Ok(Self {
            workspace_id: workspace(m.workspace_id),
            buffer_id: m.buffer_id,
            action,
        })
    }
}

impl CallPayload for domain::EditorWatchRequest {
    type Wire = super::EditorWatchRequest;

    fn to_wire(&self) -> Result<Self::Wire, String> {
        Ok(super::EditorWatchRequest {
            workspace_id: self.workspace_id.as_u64(),
        })
    }

    fn from_wire(m: Self::Wire) -> WireResult<Self> {
        Ok(Self {
            workspace_id: workspace(m.workspace_id),
        })
    }
}

impl CallPayload for domain::EditorBufferSnapshot {
    type Wire = super::EditorBufferSnapshot;

    fn to_wire(&self) -> Result<Self::Wire, String> {
        Ok(super::EditorBufferSnapshot {
            buffer_id: self.buffer_id,
            path: self.path.to_string(),
            revision: self.revision,
            lines: self.lines.clone(),
            mode: encode_mode(self.mode),
            cursor_line: self.cursor_line,
            cursor_col: self.cursor_col,
            sync: Some(encode_sync(self.sync)),
            diagnostics: self.diagnostics.iter().map(encode_diagnostic).collect(),
        })
    }

    fn from_wire(m: Self::Wire) -> WireResult<Self> {
        Ok(Self {
            buffer_id: m.buffer_id,
            path: relative_path(m.path)?,
            revision: m.revision,
            lines: m.lines,
            mode: decode_mode(m.mode),
            cursor_line: m.cursor_line,
            cursor_col: m.cursor_col,
            sync: decode_sync(m.sync),
            diagnostics: m.diagnostics.into_iter().map(decode_diagnostic).collect(),
        })
    }
}

impl CallPayload for domain::EditorCompletionList {
    type Wire = super::EditorCompletionList;

    fn to_wire(&self) -> Result<Self::Wire, String> {
        Ok(super::EditorCompletionList {
            items: self
                .items
                .iter()
                .map(|i| super::EditorCompletionItem {
                    label: i.label.clone(),
                    detail: i.detail.clone(),
                    insert_text: i.insert_text.clone(),
                    kind: i.kind,
                })
                .collect(),
        })
    }

    fn from_wire(m: Self::Wire) -> WireResult<Self> {
        Ok(Self {
            items: m
                .items
                .into_iter()
                .map(|i| domain::EditorCompletionItem {
                    label: i.label,
                    detail: i.detail,
                    insert_text: i.insert_text,
                    kind: i.kind,
                })
                .collect(),
        })
    }
}

impl CallPayload for domain::EditorHoverInfo {
    type Wire = super::EditorHoverInfo;

    fn to_wire(&self) -> Result<Self::Wire, String> {
        Ok(super::EditorHoverInfo {
            contents: self.contents.clone(),
        })
    }

    fn from_wire(m: Self::Wire) -> WireResult<Self> {
        Ok(Self {
            contents: m.contents,
        })
    }
}

impl CallPayload for domain::EditorUpdate {
    type Wire = super::EditorUpdate;

    fn to_wire(&self) -> Result<Self::Wire, String> {
        let update = match self {
            Self::Lines(d) => super::editor_update::Update::Lines(super::EditorLinesDelta {
                buffer_id: d.buffer_id,
                revision: d.revision,
                first_line: d.first_line,
                last_line: d.last_line,
                lines: d.lines.clone(),
                sync: Some(encode_sync(d.sync)),
            }),
            Self::Cursor(c) => super::editor_update::Update::Cursor(super::EditorCursorUpdate {
                buffer_id: c.buffer_id,
                mode: encode_mode(c.mode),
                cursor_line: c.cursor_line,
                cursor_col: c.cursor_col,
                sync: Some(encode_sync(c.sync)),
            }),
            Self::Diagnostics(d) => {
                super::editor_update::Update::Diagnostics(super::EditorDiagnosticsUpdate {
                    buffer_id: d.buffer_id,
                    diagnostics: d.diagnostics.iter().map(encode_diagnostic).collect(),
                })
            }
            Self::Reloaded(r) => {
                super::editor_update::Update::Reloaded(super::EditorReloadedUpdate {
                    buffer_id: r.buffer_id,
                    path: r.path.to_string(),
                    new_version: r.new_version,
                    lines: r.lines.clone(),
                })
            }
            Self::Conflict(c) => {
                super::editor_update::Update::Conflict(super::EditorConflictUpdate {
                    buffer_id: c.buffer_id,
                    path: c.path.to_string(),
                    base_version: c.base_version,
                    disk_version: c.disk_version,
                })
            }
        };
        Ok(super::EditorUpdate {
            update: Some(update),
        })
    }

    fn from_wire(m: Self::Wire) -> WireResult<Self> {
        match member(m.update)? {
            super::editor_update::Update::Lines(d) => Ok(Self::Lines(domain::EditorLinesDelta {
                buffer_id: d.buffer_id,
                revision: d.revision,
                first_line: d.first_line,
                last_line: d.last_line,
                lines: d.lines,
                sync: decode_sync(d.sync),
            })),
            super::editor_update::Update::Cursor(c) => {
                Ok(Self::Cursor(domain::EditorCursorUpdate {
                    buffer_id: c.buffer_id,
                    mode: decode_mode(c.mode),
                    cursor_line: c.cursor_line,
                    cursor_col: c.cursor_col,
                    sync: decode_sync(c.sync),
                }))
            }
            super::editor_update::Update::Diagnostics(d) => {
                Ok(Self::Diagnostics(domain::EditorDiagnosticsUpdate {
                    buffer_id: d.buffer_id,
                    diagnostics: d.diagnostics.into_iter().map(decode_diagnostic).collect(),
                }))
            }
            super::editor_update::Update::Reloaded(r) => {
                Ok(Self::Reloaded(domain::EditorReloadedUpdate {
                    buffer_id: r.buffer_id,
                    path: relative_path(r.path)?,
                    new_version: r.new_version,
                    lines: r.lines,
                }))
            }
            super::editor_update::Update::Conflict(c) => {
                Ok(Self::Conflict(domain::EditorConflictUpdate {
                    buffer_id: c.buffer_id,
                    path: relative_path(c.path)?,
                    base_version: c.base_version,
                    disk_version: c.disk_version,
                }))
            }
        }
    }
}
