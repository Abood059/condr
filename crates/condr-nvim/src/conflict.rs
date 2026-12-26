//! External-edit and conflict state machine for buffers shared between manual editing
//! (via Neovim) and background coding agents writing directly to disk.
//!
//! Design invariant: Neovim buffers are configured with `buftype=acwrite`, so Neovim
//! never writes directly to disk. Every save goes through Condr's optimistic versioned
//! write (`base_version`), and every disk change observed by the workspace watcher is
//! reconciled through [`BufferSyncTracker`].

use relative_path::RelativePathBuf;

/// Details of a concurrent modification conflict between unsaved manual edits and a
/// coding agent's write on disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiskConflict {
    /// Content hash version the buffer originally loaded or last saved from.
    pub base_version: u64,
    /// Latest content hash observed on disk.
    pub disk_version: u64,
}

/// High-level synchronization status of an open editor buffer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BufferSyncState {
    /// Buffer matches disk (`base_version`) with no unsaved edits.
    Clean,
    /// User has unsaved edits; disk still matches `base_version`.
    Dirty,
    /// User has unsaved edits AND disk moved to a newer version.
    Conflict(DiskConflict),
}

/// Action the bridge must take when an external disk change is observed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExternalChangeAction {
    /// The disk event was caused by our own recent save; ignore it.
    IgnoreSelfWrite,
    /// Disk content hash still matches our `base_version`; nothing changed.
    NoChange,
    /// Buffer has no unsaved edits; silently reload the new disk content into Neovim.
    SilentReload { new_version: u64 },
    /// Buffer has unsaved edits and disk diverged; surface a conflict to the user.
    FlagConflict(DiskConflict),
}

/// User's explicit choice when resolving a [`DiskConflict`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConflictResolution {
    /// Discard unsaved manual edits and reload the coding agent's version from disk.
    ReloadFromDisk,
    /// Keep manual edits and overwrite disk unconditionally (explicit user override).
    KeepMineOverwrite,
}

/// Returns `true` when `text` uses `\r\n` exclusively as its line terminator.
pub fn crlf_only(text: &str) -> bool {
    let crlf = text.matches("\r\n").count();
    crlf > 0 && text.matches('\n').count() == crlf && text.matches('\r').count() == crlf
}

/// Joins Neovim buffer lines using `\r\n` when `crlf` is true, or `\n` otherwise.
pub fn join_lines(lines: &[String], crlf: bool) -> String {
    if crlf {
        lines.join("\r\n")
    } else {
        lines.join("\n")
    }
}

/// Tracks version, dirty state, self-writes, and conflict state for one open buffer.
#[derive(Clone, Debug)]
pub struct BufferSyncTracker {
    pub path: RelativePathBuf,
    pub base_version: u64,
    pub dirty: bool,
    pub crlf: bool,
    last_written_version: Option<u64>,
    conflict: Option<DiskConflict>,
}

impl BufferSyncTracker {
    pub fn new(path: RelativePathBuf, base_version: u64) -> Self {
        Self::new_with_crlf(path, base_version, false)
    }

    pub fn new_with_crlf(path: RelativePathBuf, base_version: u64, crlf: bool) -> Self {
        Self {
            path,
            base_version,
            dirty: false,
            crlf,
            last_written_version: None,
            conflict: None,
        }
    }

    pub fn sync_state(&self) -> BufferSyncState {
        if let Some(conflict) = &self.conflict {
            BufferSyncState::Conflict(conflict.clone())
        } else if self.dirty {
            BufferSyncState::Dirty
        } else {
            BufferSyncState::Clean
        }
    }

    pub fn conflict(&self) -> Option<&DiskConflict> {
        self.conflict.as_ref()
    }

    /// Marks the buffer dirty or clean based on Neovim's buffer-change state.
    pub fn set_dirty(&mut self, dirty: bool) {
        self.dirty = dirty;
        if !dirty {
            self.conflict = None;
        }
    }

    /// Reconciles an external disk change event observed by the server's file watcher.
    pub fn on_disk_changed(&mut self, disk_version: u64) -> ExternalChangeAction {
        if self.last_written_version == Some(disk_version) {
            self.last_written_version = None;
            return ExternalChangeAction::IgnoreSelfWrite;
        }
        if disk_version == self.base_version {
            return ExternalChangeAction::NoChange;
        }
        if !self.dirty {
            self.base_version = disk_version;
            self.conflict = None;
            ExternalChangeAction::SilentReload {
                new_version: disk_version,
            }
        } else {
            let conflict = DiskConflict {
                base_version: self.base_version,
                disk_version,
            };
            self.conflict = Some(conflict.clone());
            ExternalChangeAction::FlagConflict(conflict)
        }
    }

    /// Returns the `base` version to pass to `condr_core::FileMutation::Write`.
    ///
    /// Normal saves pass `Some(base_version)` so optimistic concurrency rejects blind
    /// overwrites; only an explicit `force_overwrite` returns `None`.
    pub fn expected_base_for_save(&self, force_overwrite: bool) -> Option<u64> {
        if force_overwrite {
            None
        } else {
            Some(self.base_version)
        }
    }

    /// Records a successful write to disk.
    pub fn on_save_succeeded(&mut self, new_version: u64) {
        self.base_version = new_version;
        self.last_written_version = Some(new_version);
        self.dirty = false;
        self.conflict = None;
    }

    /// Records that an optimistic save hit a race condition against an external edit.
    pub fn on_save_conflict(&mut self, disk_version: u64) -> DiskConflict {
        let conflict = DiskConflict {
            base_version: self.base_version,
            disk_version,
        };
        self.dirty = true;
        self.conflict = Some(conflict.clone());
        conflict
    }

    /// Records that the buffer was reloaded from disk, clearing dirty and conflict state.
    pub fn on_reloaded(&mut self, new_version: u64) {
        self.base_version = new_version;
        self.dirty = false;
        self.conflict = None;
        self.last_written_version = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_buffer_silently_reloads_on_agent_edit() {
        let mut tracker = BufferSyncTracker::new(RelativePathBuf::from("src/main.rs"), 100);
        assert_eq!(tracker.sync_state(), BufferSyncState::Clean);

        let action = tracker.on_disk_changed(200);
        assert_eq!(action, ExternalChangeAction::SilentReload { new_version: 200 });
        assert_eq!(tracker.base_version, 200);
        assert_eq!(tracker.sync_state(), BufferSyncState::Clean);
    }

    #[test]
    fn dirty_buffer_flags_conflict_on_agent_edit() {
        let mut tracker = BufferSyncTracker::new(RelativePathBuf::from("src/main.rs"), 100);
        tracker.set_dirty(true);
        assert_eq!(tracker.sync_state(), BufferSyncState::Dirty);

        let action = tracker.on_disk_changed(200);
        let expected = DiskConflict {
            base_version: 100,
            disk_version: 200,
        };
        assert_eq!(action, ExternalChangeAction::FlagConflict(expected.clone()));
        assert_eq!(tracker.sync_state(), BufferSyncState::Conflict(expected));
        // Normal save still guards with base_version=100; force_overwrite clears it.
        assert_eq!(tracker.expected_base_for_save(false), Some(100));
        assert_eq!(tracker.expected_base_for_save(true), None);
    }

    #[test]
    fn self_write_is_ignored_once() {
        let mut tracker = BufferSyncTracker::new(RelativePathBuf::from("src/lib.rs"), 100);
        tracker.set_dirty(true);
        tracker.on_save_succeeded(300);
        assert_eq!(tracker.sync_state(), BufferSyncState::Clean);

        assert_eq!(tracker.on_disk_changed(300), ExternalChangeAction::IgnoreSelfWrite);
        assert_eq!(tracker.on_disk_changed(300), ExternalChangeAction::NoChange);
    }

    #[test]
    fn crlf_detection_and_join_preserve_line_endings() {
        assert!(crlf_only("a\r\nb\r\n"));
        assert!(!crlf_only("a\nb\n"));
        assert!(!crlf_only("a\r\nb\n"));
        assert!(!crlf_only("single line"));
        let lines = vec!["one".to_owned(), "two".to_owned()];
        assert_eq!(join_lines(&lines, true), "one\r\ntwo");
        assert_eq!(join_lines(&lines, false), "one\ntwo");
    }
}
