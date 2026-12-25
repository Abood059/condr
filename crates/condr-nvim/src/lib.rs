//! Headless Neovim bridge for Condr.
//!
//! Runs `nvim --headless --embed` on the Condr Server side and exposes a clean,
//! async Rust API for modal editing, LSP diagnostics/completion/hover, `acwrite`
//! save interception, and conflict coordination with background coding agents.

mod bridge;
mod conflict;
mod lua;
mod rpc;

pub use bridge::{
    BufferId, BufferSnapshot, CompletionItem, CursorPosition, Diagnostic, DiagnosticSeverity,
    EditorEvent, EditorMode, MIN_NVIM_MINOR, NvimBridge, NvimCapabilities, NvimConfig, NvimError,
    SaveOutcome, detect_nvim,
};
pub use conflict::{
    BufferSyncState, BufferSyncTracker, ConflictResolution, DiskConflict, ExternalChangeAction,
};
pub use rpc::RpcError;
