//! Wire round-trip tests for `EditorService` protobuf messages and `Call`/`Reply` framing.

use condr_core::protocol::{
    Answer, Call, ClientMessage, EditorBufferRef, EditorBufferSnapshot, EditorCompletionItem,
    EditorCompletionList, EditorConflictAction, EditorConflictUpdate, EditorCursorUpdate,
    EditorDiagnostic, EditorDiagnosticSeverity, EditorDiagnosticsUpdate, EditorHoverInfo,
    EditorKeysRequest, EditorLinesDelta, EditorModeKind, EditorOpenRequest, EditorReloadedUpdate,
    EditorRequest, EditorResolveConflictRequest, EditorCall, EditorResponse, EditorSaveReply,
    EditorSaveRequest, EditorSyncStatus, EditorUpdate, EditorWatchRequest, Request,
    ReplySink, ServerId, ServerMessage, SessionId, read_message,
    write_message,
};
use condr_core::WorkspaceId;
use relative_path::RelativePathBuf;

#[derive(Default)]
struct Sent(std::sync::Mutex<Vec<ServerMessage>>);

impl ReplySink for Sent {
    fn send(&self, message: ServerMessage) -> bool {
        self.0.lock().unwrap().push(message);
        false
    }
}

fn roundtrip_call(request: EditorRequest, response: EditorResponse) -> Answer {
    let call = Call {
        id: 42,
        server_id: ServerId(1),
        session_id: SessionId(2),
        request: Request::Editor(request),
    };
    let mut buf = Vec::new();
    write_message(&mut buf, &ClientMessage::Call(call.clone())).expect("encode call");
    let decoded: ClientMessage = read_message(&mut buf.as_slice()).expect("decode call");
    let ClientMessage::Call(decoded_call) = decoded else {
        panic!("expected ClientMessage::Call");
    };
    assert_eq!(decoded_call, call);

    let sent = std::sync::Arc::new(Sent::default());
    let sink: std::sync::Arc<dyn ReplySink> = sent.clone();
    let inbound = decoded_call.clone().inbound(sink);
    let Request::Editor(req) = decoded_call.request.clone() else {
        unreachable!();
    };
    match (req.into_call(inbound.responder), response) {
        (EditorCall::OpenEditorBuffer(_, r), EditorResponse::OpenEditorBuffer(v)) => { r.ok(v); }
        (EditorCall::CloseEditorBuffer(_, r), EditorResponse::CloseEditorBuffer(v)) => { r.ok(v); }
        (EditorCall::SendEditorKeys(_, r), EditorResponse::SendEditorKeys(v)) => { r.ok(v); }
        (EditorCall::SaveEditorBuffer(_, r), EditorResponse::SaveEditorBuffer(v)) => { r.ok(v); }
        (EditorCall::ResolveEditorConflict(_, r), EditorResponse::ResolveEditorConflict(v)) => { r.ok(v); }
        (EditorCall::RequestEditorCompletion(_, r), EditorResponse::RequestEditorCompletion(v)) => { r.ok(v); }
        (EditorCall::RequestEditorHover(_, r), EditorResponse::RequestEditorHover(v)) => { r.ok(v); }
        (EditorCall::WatchEditor(_, mut w), EditorResponse::WatchEditor(v)) => { w.send(v); w.end(); }
        _ => panic!("mismatched request/response in test"),
    }
    let raw_reply = sent.0.lock().unwrap().remove(0);

    let mut reply_buf = Vec::new();
    write_message(&mut reply_buf, &raw_reply).expect("encode reply");
    let decoded_reply: ServerMessage =
        read_message(&mut reply_buf.as_slice()).expect("decode reply");
    let ServerMessage::Reply(decoded_reply) = decoded_reply else {
        panic!("expected ServerMessage::Reply");
    };
    decoded_call.request.answer(42, decoded_reply.outcome)
}


#[test]
fn open_and_send_keys_roundtrip_with_diagnostics() {
    let snap = EditorBufferSnapshot {
        buffer_id: 7,
        path: RelativePathBuf::from("src/main.rs"),
        revision: 3,
        lines: vec!["fn main() {".into(), "}".into()],
        mode: EditorModeKind::Normal,
        cursor_line: 0,
        cursor_col: 3,
        sync: EditorSyncStatus {
            dirty: false,
            conflicted: false,
            base_version: 99,
            disk_version: None,
        },
        diagnostics: vec![EditorDiagnostic {
            start_line: 0,
            start_col: 0,
            end_line: 0,
            end_col: 2,
            severity: EditorDiagnosticSeverity::Warning,
            message: "unused item".into(),
            source: "rust-analyzer".into(),
        }],
    };

    let answer = roundtrip_call(
        EditorRequest::OpenEditorBuffer(EditorOpenRequest {
            workspace_id: WorkspaceId::from_u64(5),
            path: RelativePathBuf::from("src/main.rs"),
        }),
        EditorResponse::OpenEditorBuffer(snap.clone()),
    );
    match answer {
        Answer::OpenEditorBuffer { outcome: Ok(got), .. } => assert_eq!(got, snap),
        other => panic!("unexpected answer: {other:?}"),
    }

    let keys_answer = roundtrip_call(
        EditorRequest::SendEditorKeys(EditorKeysRequest {
            workspace_id: WorkspaceId::from_u64(5),
            buffer_id: 7,
            keys: "dd".into(),
        }),
        EditorResponse::SendEditorKeys(snap.clone()),
    );
    match keys_answer {
        Answer::SendEditorKeys { outcome: Ok(got), .. } => assert_eq!(got, snap),
        other => panic!("unexpected answer: {other:?}"),
    }
}

#[test]
fn save_and_conflict_resolution_roundtrip() {
    let conflict_answer = roundtrip_call(
        EditorRequest::SaveEditorBuffer(EditorSaveRequest {
            workspace_id: WorkspaceId::from_u64(5),
            buffer_id: 7,
            force_overwrite: false,
        }),
        EditorResponse::SaveEditorBuffer(EditorSaveReply::Conflict { disk_version: 202 }),
    );
    match conflict_answer {
        Answer::SaveEditorBuffer {
            outcome: Ok(EditorSaveReply::Conflict { disk_version }),
            ..
        } => assert_eq!(disk_version, 202),
        other => panic!("unexpected answer: {other:?}"),
    }

    let resolve_snap = EditorBufferSnapshot {
        buffer_id: 7,
        path: RelativePathBuf::from("src/lib.rs"),
        revision: 4,
        lines: vec!["// agent version".into()],
        mode: EditorModeKind::Normal,
        cursor_line: 0,
        cursor_col: 0,
        sync: EditorSyncStatus {
            dirty: false,
            conflicted: false,
            base_version: 202,
            disk_version: None,
        },
        diagnostics: vec![],
    };
    let resolved = roundtrip_call(
        EditorRequest::ResolveEditorConflict(EditorResolveConflictRequest {
            workspace_id: WorkspaceId::from_u64(5),
            buffer_id: 7,
            action: EditorConflictAction::ReloadFromDisk,
        }),
        EditorResponse::ResolveEditorConflict(resolve_snap.clone()),
    );
    match resolved {
        Answer::ResolveEditorConflict { outcome: Ok(got), .. } => assert_eq!(got, resolve_snap),
        other => panic!("unexpected answer: {other:?}"),
    }
}

#[test]
fn completion_hover_and_watch_updates_roundtrip() {
    let comp = EditorCompletionList {
        items: vec![EditorCompletionItem {
            label: "println!".into(),
            detail: "macro".into(),
            insert_text: "println!($0)".into(),
            kind: 15,
        }],
    };
    let comp_answer = roundtrip_call(
        EditorRequest::RequestEditorCompletion(EditorBufferRef {
            workspace_id: WorkspaceId::from_u64(5),
            buffer_id: 7,
        }),
        EditorResponse::RequestEditorCompletion(comp.clone()),
    );
    match comp_answer {
        Answer::RequestEditorCompletion { outcome: Ok(got), .. } => assert_eq!(got, comp),
        other => panic!("unexpected answer: {other:?}"),
    }

    let hover = EditorHoverInfo {
        contents: "```rust\nfn main()\n```".into(),
    };
    let hover_answer = roundtrip_call(
        EditorRequest::RequestEditorHover(EditorBufferRef {
            workspace_id: WorkspaceId::from_u64(5),
            buffer_id: 7,
        }),
        EditorResponse::RequestEditorHover(hover.clone()),
    );
    match hover_answer {
        Answer::RequestEditorHover { outcome: Ok(got), .. } => assert_eq!(got, hover),
        other => panic!("unexpected answer: {other:?}"),
    }

    let updates = vec![
        EditorUpdate::Lines(EditorLinesDelta {
            buffer_id: 7,
            revision: 5,
            first_line: 0,
            last_line: 1,
            lines: vec!["updated".into()],
            sync: EditorSyncStatus {
                dirty: true,
                conflicted: false,
                base_version: 10,
                disk_version: None,
            },
        }),
        EditorUpdate::Cursor(EditorCursorUpdate {
            buffer_id: 7,
            mode: EditorModeKind::Insert,
            cursor_line: 0,
            cursor_col: 7,
            sync: EditorSyncStatus {
                dirty: true,
                conflicted: false,
                base_version: 10,
                disk_version: None,
            },
        }),
        EditorUpdate::Diagnostics(EditorDiagnosticsUpdate {
            buffer_id: 7,
            diagnostics: vec![],
        }),
        EditorUpdate::Reloaded(EditorReloadedUpdate {
            buffer_id: 7,
            path: RelativePathBuf::from("src/lib.rs"),
            new_version: 20,
            lines: vec!["reloaded".into()],
        }),
        EditorUpdate::Conflict(EditorConflictUpdate {
            buffer_id: 7,
            path: RelativePathBuf::from("src/lib.rs"),
            base_version: 10,
            disk_version: 20,
        }),
    ];

    for update in updates {
        let ans = roundtrip_call(
            EditorRequest::WatchEditor(EditorWatchRequest {
                workspace_id: WorkspaceId::from_u64(5),
            }),
            EditorResponse::WatchEditor(update.clone()),
        );
        match ans {
            Answer::WatchEditor { outcome: Ok(got), .. } => assert_eq!(got, update),
            other => panic!("unexpected watch answer: {other:?}"),
        }
    }
}
