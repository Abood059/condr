//! Real headless Neovim integration tests for `condr-nvim`.
//!
//! Spawns `nvim --headless --embed` and verifies:
//! 1. Modal editing (`Normal` -> `Insert` -> `Normal`), line edits, and cursor movement.
//! 2. `acwrite` interception (`:w` never writes directly to disk; goes through Condr).
//! 3. Coding-agent external edit on a clean buffer -> silent reload in Neovim.
//! 4. Coding-agent external edit on a dirty buffer -> conflict flagged, optimistic save
//!    blocked, and explicit conflict resolution (`ReloadFromDisk` & `KeepMineOverwrite`).
//! 5. Diagnostics streaming from `vim.diagnostic.set` -> `EditorEvent::DiagnosticsUpdated`.

use std::path::PathBuf;
use std::time::Duration;

use condr_nvim::{
    BufferSyncState, ConflictResolution, DiagnosticSeverity, EditorEvent, EditorMode,
    ExternalChangeAction, NvimBridge, NvimConfig, SaveOutcome, detect_nvim,
};
use relative_path::RelativePathBuf;
use rmpv::Value;

fn nvim_binary() -> PathBuf {
    std::env::var_os("CONDR_TEST_NVIM")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"))
}

fn temp_workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "condr-nvim-test-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp workspace");
    dir
}

#[tokio::test]
async fn detect_nvim_finds_compatible_version() {
    let caps = detect_nvim(&nvim_binary())
        .await
        .expect("compatible nvim binary available");
    assert!(caps.major > 0 || caps.minor >= 10);
}

#[tokio::test]
async fn modal_editing_and_acwrite_save_interception() {
    let root = temp_workspace("modal");
    let file_path = root.join("main.rs");
    std::fs::write(&file_path, "fn main() {}\n").unwrap();

    let mut cfg = NvimConfig::new(root.clone());
    cfg.binary = nvim_binary();
    let bridge = NvimBridge::spawn(cfg).await.expect("spawn nvim");
    let mut events = bridge.subscribe();

    let snap = bridge
        .open_buffer(RelativePathBuf::from("main.rs"), "fn main() {}", 1)
        .await
        .expect("open buffer");
    assert_eq!(snap.mode, EditorMode::Normal);
    assert_eq!(snap.lines, vec!["fn main() {}"]);

    // Insert a second line using modal Vim keys.
    bridge
        .send_keys(snap.buffer_id, "o// edited in nvim<Esc>")
        .await
        .expect("send modal keys");

    // Wait briefly for Neovim to process queued input.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let updated = bridge.buffer_snapshot(snap.buffer_id).await.unwrap();
    assert_eq!(updated.mode, EditorMode::Normal);
    assert_eq!(updated.lines, vec!["fn main() {}", "// edited in nvim"]);
    assert_eq!(updated.sync_state, BufferSyncState::Dirty);

    // Trigger :w inside Neovim -> must emit WriteRequested and NOT touch disk directly.
    bridge.send_keys(snap.buffer_id, ":w<CR>").await.unwrap();
    let write_event = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(EditorEvent::WriteRequested { path, text, .. }) = events.recv().await {
                return (path, text);
            }
        }
    })
    .await
    .expect("received WriteRequested from acwrite BufWriteCmd");

    assert_eq!(write_event.0, RelativePathBuf::from("main.rs"));
    assert_eq!(write_event.1, "fn main() {}\n// edited in nvim");
    // Disk still holds original bytes because Neovim did NOT write directly!
    assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "fn main() {}\n");

    // Now perform optimistic save through the bridge.
    let outcome = bridge
        .save_buffer(snap.buffer_id, false, |path, text, expected_base| {
            assert_eq!(path, RelativePathBuf::from("main.rs"));
            assert_eq!(expected_base, Some(1));
            std::fs::write(root.join(path.as_str()), text).unwrap();
            SaveOutcome::Saved { new_version: 2 }
        })
        .await
        .unwrap();
    assert_eq!(outcome, SaveOutcome::Saved { new_version: 2 });

    let clean = bridge.buffer_snapshot(snap.buffer_id).await.unwrap();
    assert_eq!(clean.sync_state, BufferSyncState::Clean);

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn external_agent_edit_silently_reloads_clean_buffer_and_conflicts_on_dirty() {
    let root = temp_workspace("conflict");
    let mut cfg = NvimConfig::new(root.clone());
    cfg.binary = nvim_binary();
    let bridge = NvimBridge::spawn(cfg).await.expect("spawn nvim");

    let rel = RelativePathBuf::from("lib.rs");
    let snap = bridge
        .open_buffer(rel.clone(), "let x = 1;", 10)
        .await
        .unwrap();

    // 1. Clean buffer + coding agent edits disk -> silent reload!
    let action = bridge
        .on_external_disk_change(&rel, 20, "let x = 2;\nlet y = 3;")
        .await
        .unwrap();
    assert_eq!(action, ExternalChangeAction::SilentReload { new_version: 20 });

    let after_reload = bridge.buffer_snapshot(snap.buffer_id).await.unwrap();
    assert_eq!(after_reload.lines, vec!["let x = 2;", "let y = 3;"]);
    assert_eq!(after_reload.sync_state, BufferSyncState::Clean);

    // 2. User edits buffer (now dirty), then coding agent edits disk -> Conflict!
    bridge.send_keys(snap.buffer_id, "A // user edit<Esc>").await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let dirty_snap = bridge.buffer_snapshot(snap.buffer_id).await.unwrap();
    assert_eq!(dirty_snap.sync_state, BufferSyncState::Dirty);

    let conflict_action = bridge
        .on_external_disk_change(&rel, 30, "let x = 999;")
        .await
        .unwrap();
    assert!(matches!(
        conflict_action,
        ExternalChangeAction::FlagConflict(c) if c.base_version == 20 && c.disk_version == 30
    ));

    // Normal save must pass base_version=20 and get rejected as Conflict!
    let blocked = bridge
        .save_buffer(snap.buffer_id, false, |_, _, expected_base| {
            assert_eq!(expected_base, Some(20));
            SaveOutcome::Conflict { disk_version: 30 }
        })
        .await
        .unwrap();
    assert_eq!(blocked, SaveOutcome::Conflict { disk_version: 30 });

    // Resolve by reloading coding agent's version from disk.
    let reloaded = bridge
        .resolve_conflict(
            snap.buffer_id,
            ConflictResolution::ReloadFromDisk,
            |_| Ok((30, "let x = 999;".to_owned())),
            |_, _, _| unreachable!(),
        )
        .await
        .unwrap();
    assert_eq!(reloaded.lines, vec!["let x = 999;"]);
    assert_eq!(reloaded.sync_state, BufferSyncState::Clean);

    // Trigger another conflict and resolve via KeepMineOverwrite.
    bridge.send_keys(snap.buffer_id, "cclet mine = true;<Esc>").await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _ = bridge
        .on_external_disk_change(&rel, 40, "let agent = true;")
        .await
        .unwrap();

    let kept = bridge
        .resolve_conflict(
            snap.buffer_id,
            ConflictResolution::KeepMineOverwrite,
            |_| unreachable!(),
            |_, text, expected_base| {
                assert_eq!(expected_base, None, "forced overwrite clears optimistic base");
                assert_eq!(text, "let mine = true;");
                SaveOutcome::Saved { new_version: 50 }
            },
        )
        .await
        .unwrap();
    assert_eq!(kept.lines, vec!["let mine = true;"]);
    assert_eq!(kept.sync_state, BufferSyncState::Clean);

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn diagnostics_from_neovim_stream_to_bridge_events() {
    let root = temp_workspace("diag");
    let mut cfg = NvimConfig::new(root.clone());
    cfg.binary = nvim_binary();
    let bridge = NvimBridge::spawn(cfg).await.expect("spawn nvim");
    let mut events = bridge.subscribe();

    let snap = bridge
        .open_buffer(RelativePathBuf::from("broken.rs"), "let a: u32 = \"oops\";", 1)
        .await
        .unwrap();

    // Simulate an LSP server publishing a diagnostic via vim.diagnostic.set.
    bridge
        .exec_lua(
            r#"
            local bufnr = ...
            local ns = vim.api.nvim_create_namespace("test_lsp")
            vim.diagnostic.set(ns, bufnr, {
              {
                lnum = 0,
                end_lnum = 0,
                col = 13,
                end_col = 19,
                severity = vim.diagnostic.severity.ERROR,
                message = "mismatched types: expected u32, found &str",
                source = "rust-analyzer",
              }
            })
            "#,
            vec![Value::from(snap.buffer_id.0)],
        )
        .await
        .unwrap();

    let diags = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(EditorEvent::DiagnosticsUpdated { diagnostics, .. }) = events.recv().await {
                if !diagnostics.is_empty() {
                    return diagnostics;
                }
            }
        }
    })
    .await
    .expect("received DiagnosticsUpdated event");

    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].severity, DiagnosticSeverity::Error);
    assert_eq!(diags[0].start_line, 0);
    assert_eq!(diags[0].start_col, 13);
    assert_eq!(diags[0].source, "rust-analyzer");
    assert!(diags[0].message.contains("mismatched types"));

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn send_keys_targets_requested_buffer_when_multiple_buffers_are_open() {
    let root = temp_workspace("multi-buf");
    let mut cfg = NvimConfig::new(root.clone());
    cfg.binary = nvim_binary();
    let bridge = NvimBridge::spawn(cfg).await.expect("spawn nvim");

    let snap_a = bridge
        .open_buffer(RelativePathBuf::from("a.rs"), "let a = 1;", 1)
        .await
        .unwrap();
    let snap_b = bridge
        .open_buffer(RelativePathBuf::from("b.rs"), "let b = 2;", 1)
        .await
        .unwrap();

    // `b.rs` is currently active in Neovim; sending keys to `snap_a` must edit `a.rs` only.
    bridge
        .send_keys(snap_a.buffer_id, "A // edited a<Esc>")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let after_a = bridge.buffer_snapshot(snap_a.buffer_id).await.unwrap();
    let after_b = bridge.buffer_snapshot(snap_b.buffer_id).await.unwrap();
    assert_eq!(after_a.lines, vec!["let a = 1; // edited a"]);
    assert_eq!(after_a.sync_state, BufferSyncState::Dirty);
    assert_eq!(after_b.lines, vec!["let b = 2;"]);
    assert_eq!(after_b.sync_state, BufferSyncState::Clean);

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn save_preserves_crlf_line_endings() {
    let root = temp_workspace("crlf");
    let mut cfg = NvimConfig::new(root.clone());
    cfg.binary = nvim_binary();
    let bridge = NvimBridge::spawn(cfg).await.expect("spawn nvim");

    let snap = bridge
        .open_buffer(RelativePathBuf::from("win.txt"), "line1\r\nline2\r\n", 1)
        .await
        .unwrap();
    bridge
        .send_keys(snap.buffer_id, "Goline3<Esc>")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut saved_text = String::new();
    let outcome = bridge
        .save_buffer(snap.buffer_id, false, |_, text, _| {
            saved_text = text.to_owned();
            SaveOutcome::Saved { new_version: 2 }
        })
        .await
        .unwrap();
    assert_eq!(outcome, SaveOutcome::Saved { new_version: 2 });
    assert!(
        saved_text.contains("\r\n") && !saved_text.replace("\r\n", "").contains('\n'),
        "expected CRLF-only output, got {saved_text:?}"
    );

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}
