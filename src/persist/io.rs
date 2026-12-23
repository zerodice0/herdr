use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::SystemTime;

use tracing::warn;

use super::snapshot::{
    layout_fingerprint, parse_history_snapshot, parse_snapshot, snapshot_file_version, HistoryPane,
    PaneHistorySnapshot, SessionHistorySnapshot, SessionHistorySources, SessionSnapshot,
    SNAPSHOT_VERSION,
};
use crate::pane::PaneHistoryRevision;
use crate::terminal::TerminalId;

pub(super) fn session_path() -> PathBuf {
    crate::session::data_dir().join("session.json")
}

fn session_history_path() -> PathBuf {
    crate::session::data_dir().join("session-history.json")
}

// Follow symlinks manually so a write through a (possibly dangling) symlink
// lands on the target. `fs::canonicalize` requires the target to exist, which
// excludes the dangling-symlink case stow users hit on the very first save.
fn resolve_write_target(path: &Path) -> std::io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..16 {
        let meta = match std::fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(_) => return Ok(current),
        };
        if !meta.file_type().is_symlink() {
            return Ok(current);
        }
        let link = std::fs::read_link(&current)?;
        current = if link.is_absolute() {
            link
        } else {
            current
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(link)
        };
    }
    Ok(current)
}

pub(super) fn save_to_path(path: &Path, snapshot: &SessionSnapshot) -> io::Result<()> {
    let json = serde_json::to_string_pretty(snapshot)?;
    write_to_path(path, |_, mut temporary| {
        temporary.write_all(json.as_bytes())?;
        temporary.sync_all()
    })
}

// The callback must sync and close the temporary file before it is published.
fn write_to_path<T>(
    path: &Path,
    write: impl FnOnce(&Path, File) -> io::Result<T>,
) -> io::Result<T> {
    let target = resolve_write_target(path)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = target.with_extension("json.tmp");
    let temporary = File::create(&tmp_path)?;
    let result = write(&tmp_path, temporary).and_then(|written| {
        crate::platform::replace_file(&tmp_path, &target)?;
        Ok(written)
    });
    match result {
        Ok(written) => {
            crate::platform::sync_parent_directory(
                target.parent().unwrap_or_else(|| Path::new(".")),
            )?;
            Ok(written)
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

pub(super) struct HistoryIndex {
    stamp: HistoryFileStamp,
    panes: HashMap<TerminalId, HistoryEntry>,
}

#[derive(PartialEq, Eq)]
struct HistoryFileStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    device_inode: (u64, u64),
}

impl HistoryFileStamp {
    fn from_metadata(metadata: &Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            device_inode: (metadata.dev(), metadata.ino()),
        })
    }
}

impl HistoryIndex {
    fn reusable_entry(&self, pane: &HistoryPane) -> Option<&HistoryEntry> {
        self.panes
            .get(&pane.terminal_id)
            .filter(|entry| pane.source.matches_revision(&entry.revision))
    }
}

#[derive(Clone)]
struct HistoryEntry {
    revision: PaneHistoryRevision,
    // Stable empty history has no serialized value, but is still a cache hit.
    range: Option<Range<u64>>,
}

struct PreviousHistory<'a> {
    index: &'a HistoryIndex,
    file: File,
}

impl<'a> PreviousHistory<'a> {
    fn open(path: &Path, index: &'a HistoryIndex) -> Option<Self> {
        let file = File::open(path).ok()?;
        let stamp = HistoryFileStamp::from_metadata(&file.metadata().ok()?).ok()?;
        (stamp == index.stamp).then_some(Self { index, file })
    }
}

struct HistoryStream {
    output: BufWriter<File>,
    offset: u64,
    panes: HashMap<TerminalId, HistoryEntry>,
}

impl Write for HistoryStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.output.write(bytes)?;
        self.offset += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static HISTORY_FORMATS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static HISTORY_WORKER_FORMATS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn format_history_pane(
    pane: &HistoryPane,
) -> (Option<PaneHistorySnapshot>, Option<PaneHistoryRevision>) {
    let (ansi, revision) = pane.source.snapshot();
    let history = ansi.map(|ansi| PaneHistorySnapshot {
        lines: ansi.lines().count(),
        ansi,
    });
    (history, revision)
}

impl HistoryStream {
    fn write_snapshot(
        &mut self,
        snapshot: &SessionSnapshot,
        sources: &SessionHistorySources,
        mut previous: Option<&mut PreviousHistory<'_>>,
        parallelism: usize,
    ) -> io::Result<()> {
        if parallelism > 1 {
            if let Some(result) = self.write_parallel_snapshot(
                snapshot,
                sources,
                previous.as_deref_mut(),
                parallelism,
            ) {
                return result;
            }
        }
        self.write_layout(snapshot, sources, |stream, pane, first| {
            if let Some(previous) = previous.as_deref_mut() {
                if let Some(entry) = previous.index.reusable_entry(pane) {
                    return stream.copy_pane(pane, first, entry, &mut previous.file);
                }
            }
            stream.format_pane(pane, first)
        })
    }

    fn write_parallel_snapshot(
        &mut self,
        snapshot: &SessionSnapshot,
        sources: &SessionHistorySources,
        mut previous: Option<&mut PreviousHistory<'_>>,
        parallelism: usize,
    ) -> Option<io::Result<()>> {
        // Plan reuse before dispatch; revisions saved in this file are checked again
        // on the next save, including for panes that change while workers run.
        let index = previous.as_ref().map(|previous| previous.index);
        let plan: Vec<_> = sources
            .0
            .iter()
            .flatten()
            .flatten()
            .map(|pane| (pane, index.and_then(|index| index.reusable_entry(pane))))
            .collect();
        let misses = || {
            plan.iter()
                .filter_map(|&(pane, entry)| entry.is_none().then_some(pane))
        };
        let workers = parallelism.min(misses().count());
        if workers < 2 {
            return None;
        }

        Some(thread::scope(|scope| {
            let mut results = Vec::with_capacity(workers);
            for slot in 0..workers {
                // One pane per lane can await the writer; additional work in that
                // lane cannot start until its current result is received in order.
                let (send, receive) = mpsc::sync_channel(0);
                let work = misses().skip(slot).step_by(workers);
                let worker = thread::Builder::new().spawn_scoped(scope, move || {
                    for pane in work {
                        let (history, revision) = format_history_pane(pane);
                        let encoded = history
                            .map(|history| serde_json::to_vec(&history))
                            .transpose();
                        if send
                            .send(encoded.map(|encoded| (encoded, revision)))
                            .is_err()
                        {
                            break;
                        }
                    }
                });
                match worker {
                    Ok(_) => results.push(receive),
                    Err(err) => {
                        warn!(
                            err = %err,
                            "failed to spawn pane history worker; formatting remaining lanes inline"
                        );
                        break;
                    }
                }
            }
            let mut planned = 0;
            let mut formatted = 0;
            // Receivers live inside the scope, so a write error releases blocked senders.
            self.write_layout(snapshot, sources, |stream, pane, first| {
                let (_, cached) = plan[planned];
                planned += 1;
                if let (Some(entry), Some(previous)) = (cached, previous.as_deref_mut()) {
                    return stream.copy_pane(pane, first, entry, &mut previous.file);
                }
                let slot = formatted % workers;
                formatted += 1;
                let Some(result) = results.get(slot) else {
                    return stream.format_pane(pane, first);
                };
                let (encoded, revision) = result.recv().map_err(io::Error::other)??;
                #[cfg(test)]
                HISTORY_WORKER_FORMATS.set(HISTORY_WORKER_FORMATS.get() + 1);
                stream.write_new_pane(pane, first, encoded, revision, |stream, encoded| {
                    stream.write_all(&encoded)
                })
            })
        }))
    }

    fn write_layout(
        &mut self,
        snapshot: &SessionSnapshot,
        sources: &SessionHistorySources,
        mut write_pane: impl FnMut(&mut Self, &HistoryPane, &mut bool) -> io::Result<()>,
    ) -> io::Result<()> {
        write!(self, "{{\"version\":{SNAPSHOT_VERSION}")?;
        if let Some(fingerprint) = layout_fingerprint(snapshot) {
            self.write_all(b",\"layout_fingerprint\":")?;
            serde_json::to_writer(&mut *self, &fingerprint)?;
        }
        self.write_all(b",\"workspaces\":[")?;
        for (workspace_idx, tabs) in sources.0.iter().enumerate() {
            if workspace_idx > 0 {
                self.write_all(b",")?;
            }
            self.write_all(b"{\"tabs\":[")?;
            for (tab_idx, panes) in tabs.iter().enumerate() {
                if tab_idx > 0 {
                    self.write_all(b",")?;
                }
                self.write_all(b"{\"panes\":{")?;
                let mut first = true;
                for pane in panes {
                    write_pane(self, pane, &mut first)?;
                }
                self.write_all(b"}}")?;
            }
            self.write_all(b"]}")?;
        }
        self.write_all(b"]}")
    }

    fn copy_pane(
        &mut self,
        pane: &HistoryPane,
        first: &mut bool,
        entry: &HistoryEntry,
        previous: &mut File,
    ) -> io::Result<()> {
        let mut entry = entry.clone();
        if let Some(range) = &mut entry.range {
            let offset = self.start_value(pane.pane_id, first)?;
            let len = range.end - range.start;
            previous.seek(SeekFrom::Start(range.start))?;
            let copied = io::copy(&mut previous.take(len), self)?;
            if copied != len {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "session history changed while copying pane",
                ));
            }
            *range = offset..self.offset;
        }
        self.panes.insert(pane.terminal_id.clone(), entry);
        Ok(())
    }

    fn format_pane(&mut self, pane: &HistoryPane, first: &mut bool) -> io::Result<()> {
        let (history, revision) = format_history_pane(pane);
        self.write_new_pane(pane, first, history, revision, |stream, history| {
            serde_json::to_writer(stream, &history)?;
            Ok(())
        })
    }

    fn write_new_pane<T>(
        &mut self,
        pane: &HistoryPane,
        first: &mut bool,
        value: Option<T>,
        revision: Option<PaneHistoryRevision>,
        write_value: impl FnOnce(&mut Self, T) -> io::Result<()>,
    ) -> io::Result<()> {
        #[cfg(test)]
        HISTORY_FORMATS.set(HISTORY_FORMATS.get() + 1);
        let range = if let Some(value) = value {
            let offset = self.start_value(pane.pane_id, first)?;
            write_value(self, value)?;
            Some(offset..self.offset)
        } else {
            None
        };
        if let Some(revision) = revision {
            self.panes
                .insert(pane.terminal_id.clone(), HistoryEntry { revision, range });
        }
        Ok(())
    }

    fn start_value(&mut self, pane_id: u32, first: &mut bool) -> io::Result<u64> {
        if !*first {
            self.write_all(b",")?;
        }
        *first = false;
        write!(self, "\"{pane_id}\":")?;
        Ok(self.offset)
    }
}

pub(super) fn save_history_to_path(
    path: &Path,
    snapshot: &SessionSnapshot,
    sources: Option<&SessionHistorySources>,
    previous: Option<&HistoryIndex>,
    parallelism: usize,
) -> io::Result<Option<HistoryIndex>> {
    let Some(sources) = sources else {
        clear_path(path)?;
        return Ok(None);
    };

    write_to_path(path, |tmp_path, temporary| {
        let mut previous = previous.and_then(|index| PreviousHistory::open(path, index));
        let mut stream = HistoryStream {
            output: BufWriter::new(temporary),
            offset: 0,
            panes: HashMap::new(),
        };
        stream.write_snapshot(snapshot, sources, previous.as_mut(), parallelism)?;
        if let Some(previous) = previous {
            let stamp = HistoryFileStamp::from_metadata(&previous.file.metadata()?)?;
            if stamp != previous.index.stamp {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "session history changed while writing snapshot",
                ));
            }
        }
        stream.flush()?;
        stream.output.get_ref().sync_all()?;
        drop(stream.output);
        // Stamp our file, not whatever another writer may have put at the destination.
        Ok(std::fs::metadata(tmp_path)
            .ok()
            .and_then(|metadata| HistoryFileStamp::from_metadata(&metadata).ok())
            .map(|stamp| HistoryIndex {
                stamp,
                panes: stream.panes,
            }))
    })
}

pub(super) fn clear_path(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub fn clear_history() {
    let path = session_history_path();
    if let Err(err) = clear_path(&path) {
        crate::logging::session_clear_failed(&path, &err.to_string());
    }
}

pub fn load() -> Option<SessionSnapshot> {
    let path = session_path();
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            tracing::info!(
                event = "persist.restore", subsystem = "persist", outcome = "missing",
                path = %path.display(), "session file is missing"
            );
            return None;
        }
        Err(err) => {
            warn!(
                event = "persist.restore", subsystem = "persist", outcome = "read_error",
                path = %path.display(), err = %err, "failed to read session file"
            );
            return None;
        }
    };
    match parse_snapshot(&content) {
        Ok(snapshot) => Some(snapshot),
        Err(err) => {
            if let Some(version) = snapshot_file_version(&content) {
                if version > SNAPSHOT_VERSION {
                    warn!(
                        event = "persist.restore", subsystem = "persist", outcome = "unsupported_version",
                        path = %path.display(), file_version = version, supported = SNAPSHOT_VERSION,
                        "session file is from a newer herdr version, ignoring"
                    );
                    return None;
                }
            }
            warn!(
                event = "persist.restore", subsystem = "persist", outcome = "parse_error",
                path = %path.display(), err = %err, "failed to parse session file, ignoring"
            );
            None
        }
    }
}

pub fn load_history() -> Option<SessionHistorySnapshot> {
    load_history_from_path(&session_history_path())
}

pub(super) fn load_history_from_path(path: &Path) -> Option<SessionHistorySnapshot> {
    if !path.exists() {
        return None;
    }
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) => {
            warn!(err = %err, "failed to read session history file");
            return None;
        }
    };
    match parse_history_snapshot(&content) {
        Ok(snapshot) => Some(snapshot),
        Err(err) => {
            if let Some(version) = snapshot_file_version(&content) {
                if version > SNAPSHOT_VERSION {
                    warn!(
                        file_version = version,
                        supported = SNAPSHOT_VERSION,
                        "session history file is from a newer herdr version, ignoring"
                    );
                    return None;
                }
            }
            warn!(err = %err, "failed to parse session history file, ignoring");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persist::capture_history_sources;
    use crate::terminal::{TerminalRuntime, TerminalRuntimeRegistry};
    use crate::workspace::Workspace;

    fn temp_session_path(name: &str) -> PathBuf {
        let unique = format!(
            "herdr-session-tests-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        std::env::temp_dir().join(unique).join("session.json")
    }

    fn temp_session_paths(name: &str) -> (PathBuf, PathBuf) {
        let session = temp_session_path(name);
        let history = session.with_file_name("session-history.json");
        (session, history)
    }

    fn empty_snapshot() -> SessionSnapshot {
        SessionSnapshot {
            version: SNAPSHOT_VERSION,
            workspaces: vec![],
            active: None,
            selected: 0,
            sidebar_width: Some(26),
            sidebar_section_split: Some(0.5),
            collapsed_space_keys: std::collections::HashSet::new(),
        }
    }

    fn write_test_history(path: &Path, text: Option<&str>) -> io::Result<()> {
        let sources = text.map(|text| {
            let workspace = Workspace::test_new("history");
            let tab = &workspace.tabs[0];
            let terminal_id = tab.panes[&tab.root_pane].attached_terminal_id.clone();
            let mut runtimes = TerminalRuntimeRegistry::new();
            runtimes.insert(
                terminal_id,
                TerminalRuntime::test_with_scrollback_bytes(40, 3, 4096, text.as_bytes()),
            );
            capture_history_sources(&[workspace], &runtimes)
        });
        // The runtime used to capture the source has already been dropped.
        save_history_to_path(path, &empty_snapshot(), sources.as_ref(), None, 1).map(|_| ())
    }

    #[tokio::test]
    async fn save_to_paths_writes_pane_history_only_to_history_file() {
        let (session_path, history_path) = temp_session_paths("split-history");

        save_to_path(&session_path, &empty_snapshot()).unwrap();
        write_test_history(&history_path, Some("split-secret")).unwrap();

        let session = std::fs::read_to_string(&session_path).unwrap();
        let history = std::fs::read_to_string(&history_path).unwrap();
        assert!(!session.contains("split-secret"));
        assert!(!session.contains("history"));
        assert!(history.contains("split-secret"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn failed_replacement_preserves_saved_files_and_retries() {
        use std::os::windows::fs::OpenOptionsExt;

        let (session_path, history_path) = temp_session_paths("failed-replacement");
        save_to_path(&session_path, &empty_snapshot()).unwrap();
        write_test_history(&history_path, Some("old history")).unwrap();

        for path in [&session_path, &history_path] {
            let original = std::fs::read(path).unwrap();
            let locked = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
                .open(path)
                .unwrap();
            let mut changed = empty_snapshot();
            changed.selected = 7;
            let save = || {
                if path == &session_path {
                    save_to_path(path, &changed)
                } else {
                    write_test_history(path, Some("new history"))
                }
            };
            assert!(save().is_err());
            assert_eq!(std::fs::read(path).unwrap(), original);
            assert!(!path.with_extension("json.tmp").exists());

            drop(locked);
            save().unwrap();
            assert!(!path.with_extension("json.tmp").exists());
        }

        assert_eq!(
            parse_snapshot(&std::fs::read_to_string(&session_path).unwrap())
                .unwrap()
                .selected,
            7
        );
        let history = std::fs::read_to_string(&history_path).unwrap();
        assert!(history.contains("new history"));
        assert!(!history.contains("old history"));
        std::fs::remove_dir_all(session_path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn save_to_paths_removes_stale_history_when_history_is_disabled() {
        let (session_path, history_path) = temp_session_paths("clear-history");
        save_to_path(&session_path, &empty_snapshot()).unwrap();
        write_test_history(&history_path, Some("stale-secret")).unwrap();

        write_test_history(&history_path, None).unwrap();

        assert!(session_path.exists());
        assert!(!history_path.exists());
    }

    #[test]
    fn clear_path_removes_existing_session_file() {
        let path = temp_session_path("clear-existing");
        save_to_path(&path, &empty_snapshot()).unwrap();

        clear_path(&path).unwrap();

        assert!(!path.exists());
    }

    #[test]
    fn clear_path_ignores_missing_session_file() {
        let path = temp_session_path("clear-missing");

        clear_path(&path).unwrap();

        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn save_to_path_preserves_existing_symlink() {
        let target = temp_session_path("symlink-target");
        let link = target.with_file_name("link.json");
        save_to_path(&target, &empty_snapshot()).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut snap = empty_snapshot();
        snap.selected = 7;
        save_to_path(&link, &snap).unwrap();

        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let parsed = parse_snapshot(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(parsed.selected, 7);
    }

    #[cfg(unix)]
    #[test]
    fn save_to_path_writes_through_dangling_symlink() {
        let target = temp_session_path("dangling-target");
        let link = target.with_file_name("link.json");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        save_to_path(&link, &empty_snapshot()).unwrap();

        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn save_to_path_resolves_relative_symlink() {
        let session = temp_session_path("relative-symlink");
        let dir = session.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        let target = dir.join("real.json");
        let link = dir.join("link.json");
        std::os::unix::fs::symlink("real.json", &link).unwrap();

        save_to_path(&link, &empty_snapshot()).unwrap();

        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(target.exists());
    }
}
