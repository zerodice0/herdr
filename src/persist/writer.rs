use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::io::HistoryIndex;
use super::{SessionHistorySources, SessionSnapshot};

/// Shared by autosave, pane-exit checkpoints, and shutdown.
pub(crate) struct SessionWriter {
    path: PathBuf,
    protect_unloaded: bool,
    history_index: Option<HistoryIndex>,
}

impl SessionWriter {
    pub(crate) fn new(protect_unloaded: bool) -> Self {
        Self {
            path: super::io::session_path(),
            protect_unloaded,
            history_index: None,
        }
    }

    fn preserve_unloaded(&mut self) -> io::Result<()> {
        if self.protect_unloaded && preserve_existing(&self.path)? {
            self.protect_unloaded = false;
        }
        Ok(())
    }

    fn preserve_snapshot_history(&self) {
        if let Err(err) = preserve_snapshot_history(&self.path) {
            tracing::warn!(
                event = "persist.snapshot", outcome = "error", path = %self.path.display(),
                err = %err, "failed to preserve session snapshot"
            );
        }
    }

    pub(crate) fn save(
        &mut self,
        snapshot: &SessionSnapshot,
        history: Option<&SessionHistorySources>,
        history_parallelism: usize,
    ) {
        if history.is_none() {
            self.history_index = None;
        }
        let result = self.preserve_unloaded().and_then(|()| {
            self.preserve_snapshot_history();
            super::io::save_to_path(&self.path, snapshot)
        });
        if let Err(err) = result {
            crate::logging::session_save_failed(&self.path, &err.to_string());
            return;
        }
        // Optional history failure must not reclassify our committed layout as unloaded.
        self.protect_unloaded = false;
        self.preserve_snapshot_history();
        let history_path = self.path.with_file_name("session-history.json");
        match super::io::save_history_to_path(
            &history_path,
            snapshot,
            history,
            self.history_index.as_ref(),
            history_parallelism,
        ) {
            Ok(index) => self.history_index = index,
            Err(err) => crate::logging::session_save_failed(&history_path, &err.to_string()),
        }
        crate::logging::session_saved(&self.path, snapshot.workspaces.len());
    }

    pub(crate) fn clear(&mut self) {
        self.history_index = None;
        let result = self.preserve_unloaded().and_then(|()| {
            self.preserve_snapshot_history();
            super::io::clear_path(&self.path)
        });
        if let Err(err) = result {
            crate::logging::session_clear_failed(&self.path, &err.to_string());
            return;
        }
        let history_path = self.path.with_file_name("session-history.json");
        if let Err(err) = super::io::clear_path(&history_path) {
            crate::logging::session_clear_failed(&history_path, &err.to_string());
        }
        crate::logging::session_cleared(&self.path);
    }
}

const SNAPSHOT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15 * 60);
const SNAPSHOT_LIMIT: usize = 48;

fn preserve_snapshot_history(path: &Path) -> io::Result<()> {
    let directory = path.with_file_name("session-snapshots");
    let existing = match recovery_files(&directory) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(err),
    };
    if let Some((_, latest)) = existing.last() {
        let modified = std::fs::metadata(latest)?.modified()?;
        if SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|age| age < SNAPSHOT_INTERVAL)
        {
            return Ok(());
        }
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let Ok(snapshot) = serde_json::from_slice::<SessionSnapshot>(&bytes) else {
        return Ok(());
    };
    if snapshot.version > super::snapshot::SNAPSHOT_VERSION || snapshot.workspaces.is_empty() {
        return Ok(());
    }
    if let Some((_, latest)) = existing.last() {
        let previous_bytes = std::fs::read(latest)?;
        if let Ok(previous) = serde_json::from_slice::<SessionSnapshot>(&previous_bytes) {
            if super::snapshot::layout_fingerprint(&snapshot).is_some_and(|fingerprint| {
                super::snapshot::layout_fingerprint(&previous).as_ref() == Some(&fingerprint)
            }) {
                return Ok(());
            }
        }
    }
    preserve_existing_in(path, "session-snapshots", SNAPSHOT_LIMIT)?;
    Ok(())
}

fn preserve_existing(path: &Path) -> io::Result<bool> {
    preserve_existing_in(path, "session-backups", 3)
}

fn preserve_existing_in(path: &Path, directory_name: &str, keep: usize) -> io::Result<bool> {
    let mut source = match File::open(path) {
        Ok(file) => file,
        // Recheck on the next mutation until a fresh session is actually saved.
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if !source.metadata()?.is_file() {
        return Err(io::Error::other("session path is not a regular file"));
    }
    let directory = path.with_file_name(directory_name);
    std::fs::create_dir_all(&directory)?;
    let older = recovery_files(&directory)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    // Keep creation order even when the wall clock moves backwards.
    let timestamp = match older.last() {
        Some((previous, _)) => now.max(
            previous
                .checked_add(1)
                .ok_or_else(|| io::Error::other("session recovery sequence exhausted"))?,
        ),
        None => now,
    };
    for sequence in 0..128 {
        let backup = directory.join(format!(
            "session-{timestamp:039}-{}-{sequence}.json",
            std::process::id()
        ));
        match copy_recovery(&mut source, &backup) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
        tracing::info!(
            event = "persist.backup",
            subsystem = "persist",
            outcome = "ok",
            path = %path.display(),
            backup_path = %backup.display(),
            "preserved session recovery copy"
        );
        if let Err(err) = prune_backups(&older, keep) {
            if directory_name == "session-snapshots" {
                std::fs::remove_file(&backup)?;
                return Err(err);
            }
            tracing::warn!(
                event = "persist.backup", subsystem = "persist", outcome = "prune_error",
                path = %directory.display(), err = %err, "failed to prune session recovery copies"
            );
        }
        return Ok(true);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate session recovery copy",
    ))
}

fn copy_recovery(source: &mut impl io::Read, backup: &Path) -> io::Result<()> {
    let directory = backup.parent().unwrap_or_else(|| Path::new("."));
    let pending = backup.with_extension("pending");
    let mut output = crate::platform::create_config_temporary(&pending, true)?;
    let mut published = false;
    let result = (|| {
        match std::fs::symlink_metadata(backup) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "recovery copy already exists",
                ))
            }
        }
        io::copy(source, &mut output)?;
        output.sync_all()?;
        drop(output);
        std::fs::rename(&pending, backup)?;
        published = true;
        crate::platform::sync_parent_directory(directory)?;
        crate::platform::sync_parent_directory(directory.parent().unwrap_or_else(|| Path::new(".")))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(pending);
        if published {
            let _ = std::fs::remove_file(backup);
        }
    }
    result
}

fn recovery_files(directory: &Path) -> io::Result<Vec<(u128, PathBuf)>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            if let Some(timestamp) = entry.file_name().to_str().and_then(recovery_timestamp) {
                files.push((timestamp, entry.path()));
            }
        }
    }
    files.sort();
    Ok(files)
}

fn prune_backups(older: &[(u128, PathBuf)], keep: usize) -> io::Result<()> {
    // The new copy is durable before any of the previous copies are removed.
    let mut remaining = older.len().saturating_sub(keep.saturating_sub(1));
    let mut failure = None;
    for (_, path) in older {
        if remaining == 0 {
            return Ok(());
        }
        match std::fs::remove_file(path) {
            Ok(()) => remaining -= 1,
            Err(err) => failure = Some(err),
        }
    }
    if remaining > 0 {
        if let Some(err) = failure {
            return Err(err);
        }
    }
    Ok(())
}

fn recovery_timestamp(name: &str) -> Option<u128> {
    let fields = name.strip_prefix("session-")?.strip_suffix(".json")?;
    let fields: Vec<_> = fields.split('-').collect();
    if fields.len() == 3
        && fields[0].len() == 39
        && fields
            .iter()
            .all(|field| !field.is_empty() && field.bytes().all(|byte| byte.is_ascii_digit()))
    {
        fields[0].parse().ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::io::{load_history_from_path, HISTORY_FORMATS, HISTORY_WORKER_FORMATS};
    use super::super::snapshot::capture_history;
    use super::super::{capture, capture_history_sources};
    use super::*;
    use crate::terminal::{TerminalRuntime, TerminalRuntimeRegistry};
    use crate::workspace::Workspace;

    fn writer(protect_unloaded: bool) -> SessionWriter {
        let directory = std::env::temp_dir().join(format!(
            "herdr-session-recovery-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        SessionWriter {
            path: directory.join("session.json"),
            protect_unloaded,
            history_index: None,
        }
    }

    fn snapshot() -> SessionSnapshot {
        serde_json::from_str(include_str!(
            "../../tests/fixtures/session/current-herdr-session.json"
        ))
        .unwrap()
    }

    fn save_and_compare_history(
        writer: &mut SessionWriter,
        workspaces: &[Workspace],
        runtimes: &TerminalRuntimeRegistry,
    ) -> usize {
        let snapshot = capture(workspaces, &Default::default(), runtimes, Some(0), 0);
        let sources = capture_history_sources(workspaces, runtimes);
        let before = HISTORY_FORMATS.get();
        writer.save(&snapshot, Some(&sources), 1);
        let formats = HISTORY_FORMATS.get() - before;
        let saved =
            load_history_from_path(&writer.path.with_file_name("session-history.json"), None)
                .unwrap();
        let expected = capture_history(&snapshot, workspaces, runtimes);
        assert_eq!(
            serde_json::to_value(saved).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        formats
    }

    #[tokio::test]
    async fn history_reuses_only_unchanged_terminals_across_layout_saves() {
        let mut writer = writer(false);
        let mut workspace = Workspace::test_new("original name");
        let second_tab = workspace.test_add_tab(None);
        let first = workspace.tabs[0].root_pane;
        let second = workspace.tabs[second_tab].root_pane;
        let first_id = workspace.tabs[0].panes[&first].attached_terminal_id.clone();
        let second_id = workspace.tabs[second_tab].panes[&second]
            .attached_terminal_id
            .clone();
        let other_workspace = Workspace::test_new("another workspace");
        let other_tab = &other_workspace.tabs[0];
        let other_id = other_tab.panes[&other_tab.root_pane]
            .attached_terminal_id
            .clone();
        let other_text: &[u8] = if cfg!(windows) {
            // Windows may populate fallback history after initially seeing blank content.
            b"third\r\n"
        } else {
            b""
        };
        let mut runtimes = TerminalRuntimeRegistry::new();
        for (terminal_id, bytes) in [
            (first_id.clone(), b"identical\r\n".as_slice()),
            (second_id.clone(), b"identical\r\n".as_slice()),
            (other_id, other_text),
        ] {
            runtimes.insert(
                terminal_id,
                TerminalRuntime::test_with_scrollback_bytes(20, 3, 4096, bytes),
            );
        }
        let mut workspaces = [workspace, other_workspace];

        assert_eq!(
            save_and_compare_history(&mut writer, &workspaces, &runtimes),
            3
        );
        workspaces[0].custom_name = Some("changed name".into());
        assert_eq!(
            save_and_compare_history(&mut writer, &workspaces, &runtimes),
            0
        );

        runtimes
            .get(&first_id)
            .unwrap()
            .test_process_pty_bytes(b"new output\r\n");
        assert_eq!(
            save_and_compare_history(&mut writer, &workspaces, &runtimes),
            1
        );

        workspaces[0].tabs[0]
            .panes
            .get_mut(&first)
            .unwrap()
            .attached_terminal_id = second_id.clone();
        workspaces[0].tabs[second_tab]
            .panes
            .get_mut(&second)
            .unwrap()
            .attached_terminal_id = first_id;
        assert_eq!(
            save_and_compare_history(&mut writer, &workspaces, &runtimes),
            0
        );

        // A replacement runtime can start at the same sequence under the same ID.
        runtimes.insert(
            second_id,
            TerminalRuntime::test_with_scrollback_bytes(20, 3, 4096, b"respawned\r\n"),
        );
        assert_eq!(
            save_and_compare_history(&mut writer, &workspaces, &runtimes),
            1
        );
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn parallel_history_matches_serial_and_reuses_written_ranges() {
        let mut parallel = writer(false);
        let mut serial = writer(false);
        let mut workspace = Workspace::test_new("parallel history");
        for _ in 0..4 {
            workspace.test_add_tab(None);
        }
        let ids: Vec<_> = workspace
            .tabs
            .iter()
            .map(|tab| tab.panes[&tab.root_pane].attached_terminal_id.clone())
            .collect();
        let workspaces = [workspace];
        let mut runtimes = TerminalRuntimeRegistry::new();
        for (idx, id) in ids.iter().enumerate() {
            if idx == 2 {
                continue;
            }
            runtimes.insert(
                id.clone(),
                TerminalRuntime::test_with_scrollback_bytes(32, 5, 4096, b"before\r\n"),
            );
        }
        let snapshot = capture(&workspaces, &Default::default(), &runtimes, Some(0), 0);
        let sources = capture_history_sources(&workspaces, &runtimes);
        parallel.save(&snapshot, Some(&sources), 1);

        runtimes.insert(
            ids[2].clone(),
            TerminalRuntime::test_with_scrollback_bytes(32, 5, 4096, b""),
        );
        for (idx, output) in [
            (0, b"short\r\n".as_slice()),
            (3, b"\x1b[31mquoted \"\\text\"\x1b[0m\r\n".as_slice()),
            (4, b"a longer last history\r\n".as_slice()),
        ] {
            runtimes
                .get(&ids[idx])
                .unwrap()
                .test_process_pty_bytes(output);
        }

        let snapshot = capture(&workspaces, &Default::default(), &runtimes, Some(0), 0);
        let sources = capture_history_sources(&workspaces, &runtimes);
        let history = |writer: &SessionWriter| {
            let path = writer.path.with_file_name("session-history.json");
            serde_json::to_value(load_history_from_path(&path, None).unwrap()).unwrap()
        };
        serial.save(&snapshot, Some(&sources), 1);
        let expected = history(&serial);
        assert_eq!(
            expected["workspaces"][0]["tabs"][2]["panes"],
            serde_json::json!({})
        );

        let formats = HISTORY_FORMATS.get();
        let worker_formats = HISTORY_WORKER_FORMATS.get();
        parallel.save(&snapshot, Some(&sources), 2);
        assert_eq!(HISTORY_FORMATS.get() - formats, 4);
        assert_eq!(HISTORY_WORKER_FORMATS.get() - worker_formats, 4);
        assert_eq!(history(&parallel), expected);

        let formats = HISTORY_FORMATS.get();
        let worker_formats = HISTORY_WORKER_FORMATS.get();
        parallel.save(&snapshot, Some(&sources), 2);
        // Windows blank native history can later acquire fallback text.
        let expected_formats = if cfg!(windows) { 1 } else { 0 };
        assert_eq!(HISTORY_FORMATS.get() - formats, expected_formats);
        assert_eq!(HISTORY_WORKER_FORMATS.get() - worker_formats, 0);
        assert_eq!(history(&parallel), expected);

        for writer in [parallel, serial] {
            std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
        }
    }

    #[tokio::test]
    async fn history_rechecks_the_file_after_replacement_clear_and_failed_save() {
        let mut writer = writer(false);
        let workspace = Workspace::test_new("history");
        let tab = &workspace.tabs[0];
        let terminal_id = tab.panes[&tab.root_pane].attached_terminal_id.clone();
        let mut runtimes = TerminalRuntimeRegistry::new();
        runtimes.insert(
            terminal_id.clone(),
            TerminalRuntime::test_with_scrollback_bytes(20, 3, 4096, b"stable\r\n"),
        );
        let mut workspaces = [workspace];
        let path = writer.path.with_file_name("session-history.json");

        assert_eq!(
            save_and_compare_history(&mut writer, &workspaces, &runtimes),
            1
        );
        let original = std::fs::read_to_string(&path).unwrap();
        let replacement = path.with_extension("external");
        std::fs::write(&replacement, original.replace("stable", "poison")).unwrap();
        File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(UNIX_EPOCH))
            .unwrap();
        crate::platform::replace_file(&replacement, &path).unwrap();
        assert_eq!(
            save_and_compare_history(&mut writer, &workspaces, &runtimes),
            1
        );

        let tmp_path = path.with_extension("json.tmp");
        std::fs::create_dir(&tmp_path).unwrap();
        workspaces[0].custom_name = Some("layout survives history failure".into());
        runtimes
            .get(&terminal_id)
            .unwrap()
            .test_process_pty_bytes(b"next\r\n");
        let snapshot = capture(&workspaces, &Default::default(), &runtimes, Some(0), 0);
        let sources = capture_history_sources(&workspaces, &runtimes);
        writer.save(&snapshot, Some(&sources), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let saved: SessionSnapshot =
            serde_json::from_slice(&std::fs::read(&writer.path).unwrap()).unwrap();
        assert_eq!(
            saved.workspaces[0].custom_name,
            snapshot.workspaces[0].custom_name
        );
        std::fs::remove_dir(&tmp_path).unwrap();
        assert_eq!(
            save_and_compare_history(&mut writer, &workspaces, &runtimes),
            1
        );

        writer.save(&snapshot, None, 1);
        assert!(!path.exists());
        assert_eq!(
            save_and_compare_history(&mut writer, &workspaces, &runtimes),
            1
        );
        writer.clear();
        assert!(!path.exists());
        assert_eq!(
            save_and_compare_history(&mut writer, &workspaces, &runtimes),
            1
        );

        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            save_and_compare_history(&mut writer, &workspaces, &runtimes),
            1
        );
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    fn backups(writer: &SessionWriter) -> Vec<Vec<u8>> {
        let directory = writer.path.with_file_name("session-backups");
        if !directory.exists() {
            return Vec::new();
        }
        let mut entries: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        entries.sort();
        entries
            .into_iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect()
    }

    fn snapshots(writer: &SessionWriter) -> Vec<(u128, PathBuf)> {
        recovery_files(&writer.path.with_file_name("session-snapshots")).unwrap()
    }

    #[test]
    fn snapshot_survives_exit_bursts_clears_and_writer_restarts() {
        let mut writer = writer(false);
        let original = snapshot();
        writer.save(&original, None, 1);
        let files = snapshots(&writer);
        assert_eq!(files.len(), 1);
        let saved = std::fs::read(&files[0].1).unwrap();
        for i in 0..100 {
            let mut shrinking = snapshot();
            shrinking.workspaces[0].custom_name = Some(format!("remaining pane {i}"));
            writer.save(&shrinking, None, 1);
            writer = SessionWriter {
                path: writer.path.clone(),
                protect_unloaded: false,
                history_index: None,
            };
        }
        writer.clear();
        assert!(
            !writer.path.exists(),
            "intentional clear must still persist"
        );
        assert_eq!(snapshots(&writer), files);
        assert_eq!(std::fs::read(&files[0].1).unwrap(), saved);
        assert!(backups(&writer).is_empty());
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn snapshot_history_is_bounded_and_does_not_rotate_identical_layouts() {
        let mut writer = writer(false);
        let directory = writer.path.with_file_name("session-snapshots");
        std::fs::create_dir(&directory).unwrap();
        let manual = directory.join("my-layout.json");
        std::fs::write(&manual, b"manual").unwrap();
        for i in 0..SNAPSHOT_LIMIT {
            std::fs::write(
                directory.join(format!("session-{i:039}-1-0.json")),
                b"old snapshot",
            )
            .unwrap();
        }
        for (_, path) in snapshots(&writer) {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(UNIX_EPOCH))
                .unwrap();
        }
        writer.save(&snapshot(), None, 1);
        assert_eq!(snapshots(&writer).len(), SNAPSHOT_LIMIT);
        assert!(!directory
            .join(format!("session-{:039}-1-0.json", 0))
            .exists());
        assert!(manual.exists());

        for (_, path) in snapshots(&writer) {
            std::fs::remove_file(path).unwrap();
        }
        let old = directory.join(format!("session-{:039}-1-0.json", 1));
        let saved = std::fs::read(&writer.path).unwrap();
        let reordered: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        let equivalent = serde_json::to_vec(&reordered).unwrap();
        assert_ne!(saved, equivalent);
        std::fs::write(&old, equivalent).unwrap();
        File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(UNIX_EPOCH))
            .unwrap();
        writer.save(&snapshot(), None, 1);
        assert_eq!(snapshots(&writer), vec![(1, old)]);
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn snapshot_cadence_recovers_after_clock_rollback_and_restart() {
        let mut writer = writer(false);
        writer.save(&snapshot(), None, 1);
        let file = snapshots(&writer).pop().unwrap().1;
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(SystemTime::now() + std::time::Duration::from_secs(86400)),
            )
            .unwrap();
        let mut changed = snapshot();
        changed.workspaces[0].custom_name = Some("after clock rollback".into());
        writer.save(&changed, None, 1);
        assert_eq!(snapshots(&writer).len(), 2);
        writer = SessionWriter {
            path: writer.path.clone(),
            protect_unloaded: false,
            history_index: None,
        };
        changed.workspaces[0].custom_name = Some("after restart".into());
        writer.save(&changed, None, 1);
        assert_eq!(
            snapshots(&writer).len(),
            2,
            "new mtime restores cadence across restart"
        );
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn pruning_continues_past_an_undeletable_entry() {
        let writer = writer(false);
        let locked = writer.path.with_file_name("undeletable");
        std::fs::create_dir(&locked).unwrap();
        let removable = writer.path.with_file_name("removable");
        std::fs::write(&removable, b"old").unwrap();
        assert!(prune_backups(&[(1, locked.clone()), (2, removable.clone())], 2).is_ok());
        assert!(locked.exists());
        assert!(!removable.exists());
        assert!(prune_backups(&[(1, locked)], 1).is_err());
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn snapshot_failure_does_not_block_primary_save_and_clear() {
        let mut writer = writer(false);
        std::fs::write(writer.path.with_file_name("session-snapshots"), b"blocked").unwrap();
        writer.save(&snapshot(), None, 1);
        assert!(writer.path.exists());
        writer.clear();
        assert!(!writer.path.exists());
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn healthy_and_fresh_sessions_save_and_clear_without_backups() {
        for protect_unloaded in [false, true] {
            let mut writer = writer(protect_unloaded);
            if !protect_unloaded {
                super::super::io::save_to_path(&writer.path, &snapshot()).unwrap();
            }
            writer.save(&snapshot(), None, 1);
            assert!(!writer.protect_unloaded);
            assert!(writer.path.exists());
            writer.save(&snapshot(), None, 1);
            writer.clear();
            assert!(!writer.path.exists());
            assert!(backups(&writer).is_empty());
            std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn failed_recovery_blocks_mutations_then_retries_preserving_exact_bytes_once() {
        let original = b"invalid utf8 \xff";
        let mut writer = writer(true);
        std::fs::write(&writer.path, original).unwrap();
        let history_path = writer.path.with_file_name("session-history.json");
        std::fs::write(&history_path, b"history").unwrap();
        let directory = writer.path.with_file_name("session-backups");
        std::fs::write(&directory, b"blocks recovery").unwrap();
        writer.save(&snapshot(), None, 1);
        writer.clear();
        assert!(writer.protect_unloaded);
        assert_eq!(std::fs::read(&writer.path).unwrap(), original);
        assert_eq!(std::fs::read(&history_path).unwrap(), b"history");

        std::fs::remove_file(&directory).unwrap();
        writer.save(&snapshot(), None, 1);
        assert!(!writer.protect_unloaded);
        writer.save(&snapshot(), None, 1);
        writer.clear();
        assert!(!writer.path.exists());
        assert_eq!(backups(&writer), vec![original.to_vec()]);
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn optional_history_failure_does_not_block_later_layout_saves() {
        let mut writer = writer(true);
        let history = writer.path.with_file_name("session-history.json");
        std::fs::create_dir(&history).unwrap();
        std::fs::write(
            writer.path.with_file_name("session-backups"),
            b"unavailable",
        )
        .unwrap();
        writer.save(&snapshot(), None, 1);
        assert!(
            !writer.protect_unloaded,
            "structural session was saved successfully"
        );
        let mut changed = snapshot();
        changed.workspaces[0].custom_name = Some("latest layout".into());
        writer.save(&changed, None, 1);
        let saved: SessionSnapshot =
            serde_json::from_slice(&std::fs::read(&writer.path).unwrap()).unwrap();
        assert_eq!(
            saved.workspaces[0].custom_name.as_deref(),
            Some("latest layout")
        );
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn pruning_leaves_user_named_recovery_files_alone() {
        let mut writer = writer(true);
        let directory = writer.path.with_file_name("session-backups");
        std::fs::create_dir(&directory).unwrap();
        let manual = directory.join("session-000-manual.json");
        std::fs::write(&manual, b"manual recovery copy").unwrap();
        for i in 0..5u8 {
            writer.protect_unloaded = true;
            std::fs::write(&writer.path, [i]).unwrap();
            writer.save(&snapshot(), None, 1);
        }
        assert_eq!(std::fs::read(manual).unwrap(), b"manual recovery copy");
        assert_eq!(std::fs::read_dir(directory).unwrap().count(), 4);
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn first_clear_preserves_an_unloaded_file_even_after_an_earlier_missing_clear() {
        let mut writer = writer(true);
        writer.clear();
        assert!(writer.protect_unloaded);
        std::fs::write(&writer.path, b"late layout").unwrap();
        writer.clear();
        assert!(!writer.path.exists());
        assert_eq!(backups(&writer), vec![b"late layout".to_vec()]);
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn repeated_failed_saves_do_not_replace_a_completed_recovery_copy() {
        let mut writer = writer(true);
        std::fs::write(&writer.path, b"original").unwrap();
        let temporary = writer.path.with_extension("json.tmp");
        std::fs::create_dir(&temporary).unwrap();
        writer.save(&snapshot(), None, 1);
        writer.save(&snapshot(), None, 1);
        assert_eq!(std::fs::read(&writer.path).unwrap(), b"original");
        std::fs::remove_dir(&temporary).unwrap();
        writer.save(&snapshot(), None, 1);
        assert_eq!(backups(&writer), vec![b"original".to_vec()]);
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn interrupted_copy_is_not_published_as_a_recovery_file() {
        use std::io::Read;
        struct Interrupted;
        impl Read for Interrupted {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("interrupt the copy after writing its prefix");
            }
        }
        let writer = writer(true);
        let backup = writer
            .path
            .with_file_name("session-000000000000000000000000000000000000001-1-0.json");
        let mut source = io::Cursor::new(b"partial").chain(Interrupted);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            copy_recovery(&mut source, &backup)
        }))
        .is_err());
        assert!(
            !backup.exists(),
            "an interrupted copy must not look complete"
        );
        assert_eq!(
            std::fs::read(backup.with_extension("pending")).unwrap(),
            b"partial"
        );
        assert!(recovery_files(writer.path.parent().unwrap())
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn recovery_order_survives_clock_rollback() {
        let mut writer = writer(true);
        let directory = writer.path.with_file_name("session-backups");
        std::fs::create_dir(&directory).unwrap();
        let future = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            + 1_000_000_000_000_000;
        for i in 0..2u8 {
            std::fs::write(
                directory.join(format!("session-{:039}-1-0.json", future + u128::from(i))),
                [i],
            )
            .unwrap();
        }
        for i in 2..4u8 {
            writer.protect_unloaded = true;
            std::fs::write(&writer.path, [i]).unwrap();
            writer.save(&snapshot(), None, 1);
        }
        assert_eq!(backups(&writer), vec![vec![1], vec![2], vec![3]]);
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn recovery_keeps_three_copies_and_healthy_saves_do_not_rotate_them() {
        let mut writer = writer(true);
        for i in 0..5u8 {
            writer.protect_unloaded = true;
            std::fs::write(&writer.path, [i]).unwrap();
            writer.save(&snapshot(), None, 1);
        }
        assert_eq!(backups(&writer), vec![vec![2], vec![3], vec![4]]);
        writer.save(&snapshot(), None, 1);
        writer.clear();
        assert_eq!(backups(&writer), vec![vec![2], vec![3], vec![4]]);
        std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_allows_first_save_and_late_target_is_preserved() {
        use std::os::unix::{fs::symlink, fs::PermissionsExt};
        for late_target in [false, true] {
            let mut writer = writer(true);
            let target = writer.path.with_file_name("target.json");
            symlink("target.json", &writer.path).unwrap();
            if late_target {
                std::fs::write(&target, b"late layout").unwrap();
            }
            writer.save(&snapshot(), None, 1);
            assert!(std::fs::symlink_metadata(&writer.path)
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(target.exists());
            if late_target {
                assert_eq!(backups(&writer), vec![b"late layout".to_vec()]);
                let backup = std::fs::read_dir(writer.path.with_file_name("session-backups"))
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .path();
                assert_eq!(
                    std::fs::metadata(backup).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            } else {
                assert!(backups(&writer).is_empty());
            }
            writer.clear();
            assert!(target.exists());
            std::fs::remove_dir_all(writer.path.parent().unwrap()).unwrap();
        }
    }
}
