//! `EditorService` on `condr-server`: owns one lazy headless Neovim session per Workspace,
//! bridges `EditorCall` RPCs to `condr-nvim`, routes all saves through `condr_core::mutate_file`,
//! and reconciles external coding-agent file modifications from the workspace watcher.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use condr_core::protocol::{
    EditorBufferRef, EditorBufferSnapshot, EditorCall, EditorCompletionItem, EditorCompletionList,
    EditorConflictAction, EditorConflictUpdate, EditorCursorUpdate, EditorDiagnostic,
    EditorDiagnosticSeverity, EditorDiagnosticsUpdate, EditorHoverInfo, EditorKeysRequest,
    EditorLinesDelta, EditorModeKind, EditorOpenRequest, EditorReloadedUpdate,
    EditorResolveConflictRequest, EditorSaveReply, EditorSaveRequest, EditorSyncStatus,
    EditorUpdate, EditorWatchRequest, Failure, Respond, Watch, kind,
};
use condr_core::{FileContent, FileMutation, FileMutationResult, WorkspaceId};
use condr_nvim::{
    BufferId, BufferSnapshot, BufferSyncState, ConflictResolution, Diagnostic, DiagnosticSeverity,
    EditorEvent, EditorMode, NvimBridge, NvimConfig, NvimError, SaveOutcome,
};
use relative_path::RelativePath;

use super::files::files_mutated;
use super::*;

/// Per-Workspace Neovim bridges and active client watches owned by [`RuntimeState`].
pub(super) struct EditorSessions {
    runtime: Option<tokio::runtime::Runtime>,
    bridges: HashMap<WorkspaceId, Arc<NvimBridge>>,
    watches: HashMap<u64, Vec<(WorkspaceId, Watch<EditorUpdate>)>>,
}

impl Default for EditorSessions {
    fn default() -> Self {
        Self {
            runtime: None,
            bridges: HashMap::new(),
            watches: HashMap::new(),
        }
    }
}

impl EditorSessions {
    fn runtime_handle(&mut self) -> Result<tokio::runtime::Handle, Failure> {
        if self.runtime.is_none() {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("condr-nvim-rt")
                .enable_all()
                .build()
                .map_err(|err| Failure::new(kind::IO, format!("editor runtime failed: {err}")))?;
            self.runtime = Some(rt);
        }
        Ok(self.runtime.as_ref().expect("initialized").handle().clone())
    }

    pub(super) fn take_watch(&mut self, client_id: u64, id: u64) -> Option<Watch<EditorUpdate>> {
        let list = self.watches.get_mut(&client_id)?;
        let pos = list.iter().position(|(_, watch)| watch.id() == Some(id))?;
        let (_, watch) = list.remove(pos);
        if list.is_empty() {
            self.watches.remove(&client_id);
        }
        Some(watch)
    }

    pub(super) fn remove_client(&mut self, client_id: u64) {
        self.watches.remove(&client_id);
    }

    fn publish_update(&mut self, workspace_id: WorkspaceId, update: EditorUpdate) {
        self.watches.retain(|_, list| {
            list.retain_mut(|(ws, watch)| *ws != workspace_id || (!watch.send(update.clone()) && watch.is_open()));
            !list.is_empty()
        });
    }
}

/// Dispatches an `EditorService` Call.
pub(super) fn serve(requester: &Requester, call: EditorCall) -> bool {
    match call {
        EditorCall::OpenEditorBuffer(req, respond) => open_buffer(requester, req, respond),
        EditorCall::CloseEditorBuffer(req, respond) => close_buffer(requester, req, respond),
        EditorCall::SendEditorKeys(req, respond) => send_keys(requester, req, respond),
        EditorCall::SaveEditorBuffer(req, respond) => save_buffer(requester, req, respond),
        EditorCall::ResolveEditorConflict(req, respond) => {
            resolve_conflict(requester, req, respond)
        }
        EditorCall::RequestEditorCompletion(req, respond) => {
            request_completion(requester, req, respond)
        }
        EditorCall::RequestEditorHover(req, respond) => request_hover(requester, req, respond),
        EditorCall::WatchEditor(req, watch) => watch_editor(requester, req, watch),
    }
}

/// Called by the Workspace file watcher (`workspace_git.rs`) whenever files on disk change.
/// Checks every open Neovim buffer in `workspace_id` and silently reloads clean buffers or
/// flags conflicts on dirty buffers.
pub(super) fn notify_workspace_files_changed(
    state: &Arc<Mutex<RuntimeState>>,
    workspace_id: WorkspaceId,
) {
    let (handle, bridge, root) = {
        let mut st = state.lock().or_abort();
        let Some(bridge) = st.editors.bridges.get(&workspace_id).cloned() else {
            return;
        };
        let Ok(root) = checked_root(&st, workspace_id) else {
            return;
        };
        let Ok(handle) = st.editors.runtime_handle() else {
            return;
        };
        (handle, bridge, root)
    };

    handle.spawn(async move {
        let paths = bridge.open_paths().await;
        for path in paths {
            match condr_core::read_file(&root, &path) {
                Ok(FileContent::Text {
                    text,
                    version: Some(disk_version),
                    ..
                }) => {
                    if let Err(err) = bridge
                        .on_external_disk_change(&path, disk_version, &text)
                        .await
                    {
                        tracing::debug!("editor external change sync failed for {path}: {err}");
                    }
                }
                _ => {}
            }
        }
    });
}

fn ensure_bridge(
    state: &Arc<Mutex<RuntimeState>>,
    workspace_id: WorkspaceId,
) -> Result<(tokio::runtime::Handle, Arc<NvimBridge>, PathBuf), Failure> {
    let (handle, existing, root) = {
        let mut st = state.lock().or_abort();
        let root = checked_root(&st, workspace_id).map_err(unknown_workspace)?;
        let handle = st.editors.runtime_handle()?;
        let existing = st.editors.bridges.get(&workspace_id).cloned();
        (handle, existing, root)
    };
    if let Some(bridge) = existing {
        return Ok((handle, bridge, root));
    }

    let config = NvimConfig::new(root.clone());
    let spawned = handle
        .block_on(NvimBridge::spawn(config))
        .map_err(nvim_failure)?;
    let bridge = Arc::new(spawned);

    // Subscribe to bridge events and forward them to connected WatchEditor clients.
    let mut rx = bridge.subscribe();
    let shared_state = Arc::clone(state);
    let forward_bridge = Arc::clone(&bridge);
    let forward_root = root.clone();
    handle.spawn(async move {
        while let Ok(event) = rx.recv().await {
            match event {
                EditorEvent::WriteRequested { buffer_id, .. } => {
                    // User ran `:w` in Neovim: route through optimistic Condr save.
                    let st_for_save = Arc::clone(&shared_state);
                    let root_for_save = forward_root.clone();
                    let _ = forward_bridge
                        .save_buffer(buffer_id, false, |path, text, base| {
                            perform_condr_write(&st_for_save, workspace_id, &root_for_save, path, text, base)
                        })
                        .await;
                }
                other => {
                    if let Some(update) = convert_event(other) {
                        shared_state
                            .lock()
                            .or_abort()
                            .editors
                            .publish_update(workspace_id, update);
                    }
                }
            }
        }
    });

    let mut st = state.lock().or_abort();
    let inserted = st
        .editors
        .bridges
        .entry(workspace_id)
        .or_insert_with(|| Arc::clone(&bridge))
        .clone();
    Ok((handle, inserted, root))
}

fn open_buffer(
    requester: &Requester,
    request: EditorOpenRequest,
    respond: Respond<EditorBufferSnapshot>,
) -> bool {
    let state = Arc::clone(&requester.state);
    requester.off_loop_call(Shutdown::Abandons, respond, move || {
        let (handle, bridge, root) = ensure_bridge(&state, request.workspace_id)?;
        let content = condr_core::read_file(&root, &request.path)
            .map_err(|err| Failure::new(kind::IO, err))?;
        let (text, version) = match content {
            FileContent::Text { text, version, .. } => (text, version.unwrap_or(0)),
            _ => {
                return Err(Failure::new(
                    kind::INVALID_NAME,
                    "only UTF-8 text files can be opened in the Neovim editor",
                ));
            }
        };
        let snap = handle
            .block_on(bridge.open_buffer(request.path, &text, version))
            .map_err(nvim_failure)?;
        Ok(convert_snapshot(snap))
    })
}

fn close_buffer(
    requester: &Requester,
    request: EditorBufferRef,
    respond: Respond<()>,
) -> bool {
    let state = Arc::clone(&requester.state);
    requester.off_loop_call(Shutdown::Abandons, respond, move || {
        let (handle, bridge) = {
            let mut st = state.lock().or_abort();
            let Some(bridge) = st.editors.bridges.get(&request.workspace_id).cloned() else {
                return Ok(());
            };
            let handle = st.editors.runtime_handle()?;
            (handle, bridge)
        };
        handle
            .block_on(bridge.close_buffer(BufferId(request.buffer_id)))
            .map_err(nvim_failure)
    })
}

fn send_keys(
    requester: &Requester,
    request: EditorKeysRequest,
    respond: Respond<EditorBufferSnapshot>,
) -> bool {
    let state = Arc::clone(&requester.state);
    requester.off_loop_call(Shutdown::Abandons, respond, move || {
        let (handle, bridge, _) = ensure_bridge(&state, request.workspace_id)?;
        let buf = BufferId(request.buffer_id);
        let snap = handle
            .block_on(async {
                bridge.send_keys(&request.keys).await?;
                bridge.buffer_snapshot(buf).await
            })
            .map_err(nvim_failure)?;
        Ok(convert_snapshot(snap))
    })
}

fn save_buffer(
    requester: &Requester,
    request: EditorSaveRequest,
    respond: Respond<EditorSaveReply>,
) -> bool {
    let state = Arc::clone(&requester.state);
    requester.off_loop_call(Shutdown::Waits, respond, move || {
        let (handle, bridge, root) = ensure_bridge(&state, request.workspace_id)?;
        let st_clone = Arc::clone(&state);
        let outcome = handle
            .block_on(bridge.save_buffer(
                BufferId(request.buffer_id),
                request.force_overwrite,
                |path, text, base| {
                    perform_condr_write(&st_clone, request.workspace_id, &root, path, text, base)
                },
            ))
            .map_err(nvim_failure)?;
        match outcome {
            SaveOutcome::Saved { new_version } => Ok(EditorSaveReply::Saved {
                version: new_version,
            }),
            SaveOutcome::Conflict { disk_version } => {
                Ok(EditorSaveReply::Conflict { disk_version })
            }
            SaveOutcome::Failed(msg) => Err(Failure::new(kind::IO, msg)),
        }
    })
}

fn resolve_conflict(
    requester: &Requester,
    request: EditorResolveConflictRequest,
    respond: Respond<EditorBufferSnapshot>,
) -> bool {
    let state = Arc::clone(&requester.state);
    requester.off_loop_call(Shutdown::Waits, respond, move || {
        let (handle, bridge, root) = ensure_bridge(&state, request.workspace_id)?;
        let resolution = match request.action {
            EditorConflictAction::ReloadFromDisk => ConflictResolution::ReloadFromDisk,
            EditorConflictAction::KeepMineOverwrite => ConflictResolution::KeepMineOverwrite,
        };
        let st_clone = Arc::clone(&state);
        let read_root = root.clone();
        let snap = handle
            .block_on(bridge.resolve_conflict(
                BufferId(request.buffer_id),
                resolution,
                |path| match condr_core::read_file(&read_root, path)? {
                    FileContent::Text { text, version, .. } => Ok((version.unwrap_or(0), text)),
                    _ => Err("file is no longer UTF-8 text".into()),
                },
                |path, text, base| {
                    perform_condr_write(&st_clone, request.workspace_id, &root, path, text, base)
                },
            ))
            .map_err(nvim_failure)?;
        Ok(convert_snapshot(snap))
    })
}

fn request_completion(
    requester: &Requester,
    request: EditorBufferRef,
    respond: Respond<EditorCompletionList>,
) -> bool {
    let state = Arc::clone(&requester.state);
    requester.off_loop_call(Shutdown::Abandons, respond, move || {
        let (handle, bridge, _) = ensure_bridge(&state, request.workspace_id)?;
        let items = handle
            .block_on(async {
                let mut rx = bridge.subscribe();
                let req_id = bridge.request_completion(BufferId(request.buffer_id)).await?;
                let res = tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        if let Ok(EditorEvent::CompletionReady {
                            request_id, items, ..
                        }) = rx.recv().await
                            && request_id == req_id
                        {
                            return items;
                        }
                    }
                })
                .await
                .unwrap_or_default();
                Ok::<_, NvimError>(res)
            })
            .map_err(nvim_failure)?;
        Ok(EditorCompletionList {
            items: items
                .into_iter()
                .map(|i| EditorCompletionItem {
                    label: i.label,
                    detail: i.detail,
                    insert_text: i.insert_text,
                    kind: i.kind,
                })
                .collect(),
        })
    })
}

fn request_hover(
    requester: &Requester,
    request: EditorBufferRef,
    respond: Respond<EditorHoverInfo>,
) -> bool {
    let state = Arc::clone(&requester.state);
    requester.off_loop_call(Shutdown::Abandons, respond, move || {
        let (handle, bridge, _) = ensure_bridge(&state, request.workspace_id)?;
        let contents = handle
            .block_on(async {
                let mut rx = bridge.subscribe();
                let req_id = bridge.request_hover(BufferId(request.buffer_id)).await?;
                let res = tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        if let Ok(EditorEvent::HoverReady {
                            request_id,
                            contents,
                            ..
                        }) = rx.recv().await
                            && request_id == req_id
                        {
                            return contents;
                        }
                    }
                })
                .await
                .unwrap_or_default();
                Ok::<_, NvimError>(res)
            })
            .map_err(nvim_failure)?;
        Ok(EditorHoverInfo { contents })
    })
}

fn watch_editor(
    requester: &Requester,
    request: EditorWatchRequest,
    watch: Watch<EditorUpdate>,
) -> bool {
    let mut state = requester.state.lock().or_abort();
    if let Err(err) = checked_workspace(&state, request.workspace_id) {
        return watch.fail(unknown_workspace(err));
    }
    state
        .editors
        .watches
        .entry(requester.client_id)
        .or_default()
        .push((request.workspace_id, watch));
    false
}

fn perform_condr_write(
    state: &Arc<Mutex<RuntimeState>>,
    workspace_id: WorkspaceId,
    root: &Path,
    path: &RelativePath,
    text: &str,
    base: Option<u64>,
) -> SaveOutcome {
    let mutation = FileMutation::Write {
        path: path.to_owned(),
        text: text.to_owned(),
        base,
    };
    let result = condr_core::mutate_file(root, &mutation);
    files_mutated(state, workspace_id, &mutation, &result);
    match result {
        FileMutationResult::Done { version } => SaveOutcome::Saved {
            new_version: version.unwrap_or(0),
        },
        FileMutationResult::Conflict => {
            let disk_version = match condr_core::read_file(root, path) {
                Ok(FileContent::Text { version, .. }) => version.unwrap_or(0),
                _ => 0,
            };
            SaveOutcome::Conflict { disk_version }
        }
        FileMutationResult::Invalid(msg) | FileMutationResult::Failed(msg) => {
            SaveOutcome::Failed(msg)
        }
    }
}

fn nvim_failure(err: NvimError) -> Failure {
    match err {
        NvimError::Spawn(_) | NvimError::UnsupportedVersion { .. } => {
            Failure::new(kind::UNAVAILABLE, err.to_string())
        }
        _ => Failure::new(kind::IO, err.to_string()),
    }
}

fn convert_mode(mode: EditorMode) -> EditorModeKind {
    match mode {
        EditorMode::Normal => EditorModeKind::Normal,
        EditorMode::Insert => EditorModeKind::Insert,
        EditorMode::Visual => EditorModeKind::Visual,
        EditorMode::Replace => EditorModeKind::Replace,
        EditorMode::Command => EditorModeKind::Command,
        EditorMode::Other => EditorModeKind::Other,
    }
}

fn convert_sync(state: &BufferSyncState) -> EditorSyncStatus {
    match state {
        BufferSyncState::Clean => EditorSyncStatus {
            dirty: false,
            conflicted: false,
            base_version: 0,
            disk_version: None,
        },
        BufferSyncState::Dirty => EditorSyncStatus {
            dirty: true,
            conflicted: false,
            base_version: 0,
            disk_version: None,
        },
        BufferSyncState::Conflict(c) => EditorSyncStatus {
            dirty: true,
            conflicted: true,
            base_version: c.base_version,
            disk_version: Some(c.disk_version),
        },
    }
}

fn convert_diagnostics(diags: Vec<Diagnostic>) -> Vec<EditorDiagnostic> {
    diags
        .into_iter()
        .map(|d| EditorDiagnostic {
            start_line: d.start_line,
            start_col: d.start_col,
            end_line: d.end_line,
            end_col: d.end_col,
            severity: match d.severity {
                DiagnosticSeverity::Error => EditorDiagnosticSeverity::Error,
                DiagnosticSeverity::Warning => EditorDiagnosticSeverity::Warning,
                DiagnosticSeverity::Info => EditorDiagnosticSeverity::Info,
                DiagnosticSeverity::Hint => EditorDiagnosticSeverity::Hint,
            },
            message: d.message,
            source: d.source,
        })
        .collect()
}

fn convert_snapshot(snap: BufferSnapshot) -> EditorBufferSnapshot {
    EditorBufferSnapshot {
        buffer_id: snap.buffer_id.0,
        path: snap.path,
        revision: snap.revision,
        lines: snap.lines,
        mode: convert_mode(snap.mode),
        cursor_line: snap.cursor.line,
        cursor_col: snap.cursor.col,
        sync: convert_sync(&snap.sync_state),
        diagnostics: convert_diagnostics(snap.diagnostics),
    }
}

fn convert_event(event: EditorEvent) -> Option<EditorUpdate> {
    match event {
        EditorEvent::LinesChanged {
            buffer_id,
            revision,
            first_line,
            last_line,
            lines,
            sync_state,
        } => Some(EditorUpdate::Lines(EditorLinesDelta {
            buffer_id: buffer_id.0,
            revision,
            first_line,
            last_line,
            lines,
            sync: convert_sync(&sync_state),
        })),
        EditorEvent::CursorMoved {
            buffer_id,
            mode,
            cursor,
            sync_state,
        } => Some(EditorUpdate::Cursor(EditorCursorUpdate {
            buffer_id: buffer_id.0,
            mode: convert_mode(mode),
            cursor_line: cursor.line,
            cursor_col: cursor.col,
            sync: convert_sync(&sync_state),
        })),
        EditorEvent::DiagnosticsUpdated {
            buffer_id,
            diagnostics,
        } => Some(EditorUpdate::Diagnostics(EditorDiagnosticsUpdate {
            buffer_id: buffer_id.0,
            diagnostics: convert_diagnostics(diagnostics),
        })),
        EditorEvent::SilentReloaded {
            buffer_id,
            path,
            new_version,
            lines,
        } => Some(EditorUpdate::Reloaded(EditorReloadedUpdate {
            buffer_id: buffer_id.0,
            path,
            new_version,
            lines,
        })),
        EditorEvent::ConflictDetected {
            buffer_id,
            path,
            conflict,
        } => Some(EditorUpdate::Conflict(EditorConflictUpdate {
            buffer_id: buffer_id.0,
            path,
            base_version: conflict.base_version,
            disk_version: conflict.disk_version,
        })),
        EditorEvent::CompletionReady { .. }
        | EditorEvent::HoverReady { .. }
        | EditorEvent::WriteRequested { .. } => None,
    }
}
