use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::num::NonZeroU64;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::SystemTime;

use tracing::warn;

use super::snapshot::{
    layout_fingerprint, parse_history_snapshot, parse_snapshot, snapshot_file_version, HistoryPane,
    PaneHistorySnapshot, SessionHistorySnapshot, SessionHistorySources, SessionSnapshot,
    LAYOUT_FINGERPRINT_LEN, SNAPSHOT_VERSION,
};
use crate::pane::PaneHistoryRevision;
use crate::platform::{self, CloneFileRange};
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
    write_to_target(&resolve_write_target(path)?, |tmp_path| {
        let mut temporary = File::create(tmp_path)?;
        temporary.write_all(json.as_bytes())?;
        temporary.sync_all()
    })
}

// The callback must sync and close the temporary file before it is published.
fn write_to_target<T>(target: &Path, write: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = target.with_extension("json.tmp");
    let result = write(&tmp_path).and_then(|written| {
        platform::replace_file(&tmp_path, target)?;
        Ok(written)
    });
    match result {
        Ok(written) => {
            platform::sync_parent_directory(target.parent().unwrap_or_else(|| Path::new(".")))?;
            Ok(written)
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

#[derive(Clone)]
pub(super) struct HistoryIndex {
    stamp: HistoryFileStamp,
    fingerprint: Option<(String, u64)>,
    layout: Arc<HistoryLayout>,
    clone_unsupported: bool,
}

struct HistoryLayout {
    // Workspace/tab boundaries cannot be inferred from the flattened pane order.
    pane_counts: Vec<Vec<usize>>,
    panes: HashMap<TerminalId, HistoryEntry>,
    // Compact separators written by this index's file, excluding alignment spaces.
    syntax: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq)]
struct HistoryFileStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(any(unix, windows))]
    identity: (u64, u64),
}

impl HistoryFileStamp {
    fn from_file(file: &File) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let metadata = file.metadata()?;
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            identity: (metadata.dev(), metadata.ino()),
            #[cfg(windows)]
            identity: platform::file_identity(file)?,
        })
    }
}

impl HistoryLayout {
    fn reusable_entry(&self, pane: &HistoryPane) -> Option<&HistoryEntry> {
        self.panes
            .get(&pane.terminal_id)
            .filter(|entry| pane.source.matches_revision(&entry.revision))
    }

    fn matches(&self, sources: &SessionHistorySources) -> bool {
        self.pane_counts.len() == sources.0.len()
            && self
                .pane_counts
                .iter()
                .zip(&sources.0)
                .all(|(counts, tabs)| {
                    counts.len() == tabs.len()
                        && counts
                            .iter()
                            .zip(tabs)
                            .all(|(&count, panes)| count == panes.len())
                })
            && sources
                .0
                .iter()
                .flatten()
                .flatten()
                .enumerate()
                .all(|(ordinal, pane)| {
                    self.reusable_entry(pane).is_some_and(|entry| {
                        entry.ordinal == ordinal && entry.pane_id == pane.pane_id
                    })
                })
    }
}

struct HistoryEntry {
    revision: PaneHistoryRevision,
    ordinal: usize,
    pane_id: u32,
    // Stable empty history has no serialized value, but is still a cache hit.
    value: Option<HistoryValue>,
}

struct HistoryValue {
    encoded: Range<u64>,
    prefix: Range<usize>,
    padding: u64,
}

struct CachedHistoryValue<'a> {
    pane: &'a HistoryPane,
    entry: &'a HistoryEntry,
    source: &'a HistoryValue,
    prefix: Range<usize>,
    ordinal: usize,
}

struct PreviousHistory<'a> {
    index: &'a HistoryIndex,
    file: File,
}

impl<'a> PreviousHistory<'a> {
    fn open(path: &Path, index: &'a HistoryIndex) -> Option<Self> {
        let file = File::open(path).ok()?;
        let stamp = HistoryFileStamp::from_file(&file).ok()?;
        // A new identity, length, or mtime invalidates both offsets and syntax.
        (stamp == index.stamp).then_some(Self { index, file })
    }

    fn verify(&self) -> io::Result<()> {
        if HistoryFileStamp::from_file(&self.file)? != self.index.stamp {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "session history changed while writing snapshot",
            ));
        }
        Ok(())
    }
}

struct HistoryClone {
    file: fn(&File, &Path) -> io::Result<Option<File>>,
    range: CloneFileRange,
    alignment: fn(&File) -> Option<u64>,
}

const NATIVE_HISTORY_CLONE: HistoryClone = HistoryClone {
    file: platform::try_clone_file,
    range: platform::try_clone_file_range,
    alignment: platform::file_clone_alignment,
};

struct ClonedHistory {
    len: u64,
    range: CloneFileRange,
    alignment: Option<u64>,
}

const HISTORY_PADDING_RATIO: u64 = 128;
const HISTORY_VERSION_PREFIX: &str = "{\"version\":";
const HISTORY_FINGERPRINT_PREFIX: &str = ",\"layout_fingerprint\":";
const HISTORY_WORKSPACES_PREFIX: &str = ",\"workspaces\":[";

struct HistoryStream<'a> {
    output: BufWriter<File>,
    offset: u64,
    fingerprint_offset: Option<u64>,
    ordinal: usize,
    panes: HashMap<TerminalId, HistoryEntry>,
    previous: Option<PreviousHistory<'a>>,
    cloned: Option<ClonedHistory>,
    syntax: Vec<u8>,
    syntax_start: usize,
    cached: Vec<CachedHistoryValue<'a>>,
    cached_padding: u64,
}

impl Write for HistoryStream<'_> {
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
    static HISTORY_SHARED_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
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

impl<'a> HistoryStream<'a> {
    fn write_snapshot(
        &mut self,
        fingerprint: Option<&str>,
        sources: &'a SessionHistorySources,
        parallelism: usize,
    ) -> io::Result<()> {
        if parallelism > 1 {
            if let Some(result) = self.write_parallel_snapshot(fingerprint, sources, parallelism) {
                return result;
            }
        }
        let index = self.previous.as_ref().map(|previous| previous.index);
        self.write_layout(fingerprint, sources, |stream, pane, first| {
            if let Some(entry) = index.and_then(|index| index.layout.reusable_entry(pane)) {
                return stream.queue_cached_pane(pane, first, entry);
            }
            stream.format_pane(pane, first)
        })
    }

    fn write_parallel_snapshot(
        &mut self,
        fingerprint: Option<&str>,
        sources: &'a SessionHistorySources,
        parallelism: usize,
    ) -> Option<io::Result<()>> {
        // Plan reuse before dispatch; revisions saved in this file are checked again
        // on the next save, including for panes that change while workers run.
        let index = self.previous.as_ref().map(|previous| previous.index);
        let plan: Vec<_> = sources
            .0
            .iter()
            .flatten()
            .flatten()
            .map(|pane| {
                (
                    pane,
                    index.and_then(|index| index.layout.reusable_entry(pane)),
                )
            })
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
            self.write_layout(fingerprint, sources, |stream, pane, first| {
                let (_, cached) = plan[planned];
                planned += 1;
                if let Some(entry) = cached {
                    return stream.queue_cached_pane(pane, first, entry);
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
        fingerprint: Option<&str>,
        sources: &'a SessionHistorySources,
        mut write_pane: impl FnMut(&mut Self, &'a HistoryPane, &mut bool) -> io::Result<()>,
    ) -> io::Result<()> {
        write!(self, "{HISTORY_VERSION_PREFIX}{SNAPSHOT_VERSION}")?;
        if let Some(fingerprint) = fingerprint {
            self.write_all(HISTORY_FINGERPRINT_PREFIX.as_bytes())?;
            self.fingerprint_offset = Some(self.offset + 1); // Skip the opening quote.
            serde_json::to_writer(&mut *self, fingerprint)?;
        }
        self.syntax
            .extend_from_slice(HISTORY_WORKSPACES_PREFIX.as_bytes());
        for (workspace_idx, tabs) in sources.0.iter().enumerate() {
            if workspace_idx > 0 {
                self.syntax.push(b',');
            }
            self.syntax.extend_from_slice(b"{\"tabs\":[");
            for (tab_idx, panes) in tabs.iter().enumerate() {
                if tab_idx > 0 {
                    self.syntax.push(b',');
                }
                self.syntax.extend_from_slice(b"{\"panes\":{");
                let mut first = true;
                for pane in panes {
                    write_pane(self, pane, &mut first)?;
                }
                self.syntax.extend_from_slice(b"}}");
            }
            self.syntax.extend_from_slice(b"]}");
        }
        self.syntax.extend_from_slice(b"]}");
        self.flush_cached()?;
        self.write_syntax(self.syntax_start..self.syntax.len())
    }

    fn queue_cached_pane(
        &mut self,
        pane: &'a HistoryPane,
        first: &mut bool,
        entry: &'a HistoryEntry,
    ) -> io::Result<()> {
        let Some(source) = &entry.value else {
            self.record_pane(pane, None, Some(entry.revision.clone()));
            return Ok(());
        };
        let prefix = self.start_value(pane.pane_id, first)?;
        if let Some(last) = self.cached.last() {
            let previous = self.previous_index();
            // Verify the whole gap, not just pane IDs: it can contain a different
            // tab/workspace structure, or refer to a pane moved from elsewhere.
            if last.source.encoded.end + source.prefix.len() as u64 + source.padding
                == source.encoded.start
                && self.syntax[prefix.clone()] == previous.layout.syntax[source.prefix.clone()]
            {
                self.cached_padding += source.padding;
            } else {
                self.flush_cached()?;
            }
        }
        self.cached.push(CachedHistoryValue {
            pane,
            entry,
            source,
            prefix,
            ordinal: self.ordinal,
        });
        self.ordinal += 1;
        Ok(())
    }

    fn previous_index(&self) -> &'a HistoryIndex {
        self.previous
            .as_ref()
            .expect("cached values require a source")
            .index
    }

    fn flush_cached(&mut self) -> io::Result<()> {
        if self.cached.is_empty() {
            return Ok(());
        }
        let mut cached = std::mem::take(&mut self.cached);
        let inherited = std::mem::take(&mut self.cached_padding);
        self.write_cached(&cached, inherited)?;
        cached.clear();
        self.cached = cached;
        Ok(())
    }

    fn write_cached(
        &mut self,
        cached: &[CachedHistoryValue<'_>],
        inherited: u64,
    ) -> io::Result<()> {
        let Some((first, rest)) = cached.split_first() else {
            return Ok(());
        };
        self.write_syntax(first.prefix.clone())?;
        let start = first.source.encoded.start;
        let end = rest.last().unwrap_or(first).source.encoded.end;
        let budget = (end - start - inherited) / HISTORY_PADDING_RATIO;
        // Count inherited spaces as well as those added this save. If reuse
        // would retain too much padding, rewrite the run without any spaces.
        // Across all runs the file grows by at most 1/128 of its compact size.
        if inherited > budget {
            for (index, value) in cached.iter().enumerate() {
                if index != 0 {
                    self.write_syntax(value.prefix.clone())?;
                }
                let offset = self.offset;
                self.copy_cached_range(value.source.encoded.clone(), 0)?;
                self.record_cached(value, offset..self.offset, 0);
            }
        } else {
            let offset = self.offset;
            let padding = self.copy_cached_range(start..end, budget - inherited)?;
            let destination = offset + padding;
            for (index, value) in cached.iter().enumerate() {
                let range = &value.source.encoded;
                self.record_cached(
                    value,
                    destination + (range.start - start)..destination + (range.end - start),
                    if index == 0 {
                        padding
                    } else {
                        value.source.padding
                    },
                );
            }
        }
        Ok(())
    }

    fn copy_cached_range(&mut self, range: Range<u64>, padding_budget: u64) -> io::Result<u64> {
        if let Some(cloned) = &self.cloned {
            if self.offset == range.start {
                // The sequential writer has not touched these bytes in the clone.
                self.skip_shared_bytes(range.end - range.start)?;
                return Ok(0);
            }
            if let Some(block) = cloned
                .alignment
                .filter(|&block| (range.end - range.start) / block >= 2)
            {
                let start = range.start.next_multiple_of(block);
                let end = range.end - range.end % block;
                let lead = start - range.start;
                let destination = (self.offset + lead).next_multiple_of(block);
                let padding = destination - (self.offset + lead);
                if let Some(extent) =
                    NonZeroU64::new(end - start).filter(|_| padding <= padding_budget)
                {
                    let clone_range = cloned.range;
                    // Padding lies before the first value, outside every JSON string.
                    const SPACES: &[u8] = &[b' '; 4096];
                    let mut remaining = padding;
                    while remaining > 0 {
                        let count = remaining.min(SPACES.len() as u64) as usize;
                        self.write_all(&SPACES[..count])?;
                        remaining -= count as u64;
                    }
                    self.flush()?;
                    let previous = self
                        .previous
                        .as_ref()
                        .expect("cached values require a source");
                    if clone_range(
                        &previous.file,
                        self.output.get_ref(),
                        start,
                        extent,
                        destination,
                    )? {
                        self.copy_bytes(range.start..start)?;
                        self.skip_shared_bytes(extent.get())?;
                        self.copy_bytes(end..range.end)?;
                    } else {
                        if let Some(cloned) = &mut self.cloned {
                            cloned.alignment = None;
                        }
                        // Keep padding so the copy covers the entire attempted destination.
                        self.copy_bytes(range)?;
                    }
                    return Ok(padding);
                }
            }
        }
        self.copy_bytes(range)?;
        Ok(0)
    }

    fn skip_shared_bytes(&mut self, len: u64) -> io::Result<()> {
        let end = self.offset + len;
        self.output.seek(SeekFrom::Start(end))?;
        self.offset = end;
        #[cfg(test)]
        HISTORY_SHARED_BYTES.set(HISTORY_SHARED_BYTES.get() + len);
        Ok(())
    }

    fn copy_bytes(&mut self, range: Range<u64>) -> io::Result<()> {
        let len = range.end - range.start;
        if len == 0 {
            return Ok(());
        }
        let previous = self
            .previous
            .as_mut()
            .expect("cached values require a source");
        previous.file.seek(SeekFrom::Start(range.start))?;
        let mut source = (&mut previous.file).take(len);
        let written = if len >= self.output.capacity() as u64 {
            // Keep the File endpoints visible to io::copy for kernel-assisted copies.
            self.output.flush()?;
            io::copy(&mut source, self.output.get_mut())?
        } else {
            io::copy(&mut source, &mut self.output)?
        };
        self.offset += written;
        if written != len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "session history changed while copying pane",
            ));
        }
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
        let value = if let Some(value) = value {
            self.flush_cached()?;
            let prefix = self.start_value(pane.pane_id, first)?;
            self.write_syntax(prefix.clone())?;
            let offset = self.offset;
            write_value(self, value)?;
            Some(HistoryValue {
                encoded: offset..self.offset,
                prefix,
                padding: 0,
            })
        } else {
            None
        };
        self.record_pane(pane, value, revision);
        Ok(())
    }

    fn record_pane(
        &mut self,
        pane: &HistoryPane,
        value: Option<HistoryValue>,
        revision: Option<PaneHistoryRevision>,
    ) {
        if let Some(revision) = revision {
            self.panes.insert(
                pane.terminal_id.clone(),
                HistoryEntry {
                    revision,
                    ordinal: self.ordinal,
                    pane_id: pane.pane_id,
                    value,
                },
            );
        }
        self.ordinal += 1;
    }

    fn record_cached(
        &mut self,
        cached: &CachedHistoryValue<'_>,
        encoded: Range<u64>,
        padding: u64,
    ) {
        self.panes.insert(
            cached.pane.terminal_id.clone(),
            HistoryEntry {
                revision: cached.entry.revision.clone(),
                ordinal: cached.ordinal,
                pane_id: cached.pane.pane_id,
                value: Some(HistoryValue {
                    encoded,
                    prefix: cached.prefix.clone(),
                    padding,
                }),
            },
        );
    }

    fn start_value(&mut self, pane_id: u32, first: &mut bool) -> io::Result<Range<usize>> {
        if !*first {
            self.syntax.push(b',');
        }
        *first = false;
        write!(self.syntax, "\"{pane_id}\":")?;
        let end = self.syntax.len();
        Ok(std::mem::replace(&mut self.syntax_start, end)..end)
    }

    fn write_syntax(&mut self, range: Range<usize>) -> io::Result<()> {
        let bytes = &self.syntax[range];
        self.output.write_all(bytes)?;
        self.offset += bytes.len() as u64;
        Ok(())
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

    save_history(
        path,
        snapshot,
        sources,
        previous,
        parallelism,
        &NATIVE_HISTORY_CLONE,
    )
}

fn save_history(
    path: &Path,
    snapshot: &SessionSnapshot,
    sources: &SessionHistorySources,
    previous: Option<&HistoryIndex>,
    parallelism: usize,
    cloner: &HistoryClone,
) -> io::Result<Option<HistoryIndex>> {
    let target = resolve_write_target(path)?;
    let fingerprint = layout_fingerprint(snapshot);
    let mut previous = previous.and_then(|index| PreviousHistory::open(&target, index));
    let mut patch_offset = None;
    if let Some(old) = previous
        .as_ref()
        .filter(|old| old.index.layout.matches(sources))
    {
        let saved = old.index.fingerprint.as_ref();
        if saved.map(|(value, _)| value.as_str()) == fingerprint.as_deref() {
            // A replacement after opening the source would otherwise turn an
            // intended no-op into a successful save of someone else's bytes.
            if history_stamp(&target).as_ref() == Some(&old.index.stamp) {
                return Ok(Some(old.index.clone()));
            }
            previous = None;
        } else if fingerprint
            .as_ref()
            .is_some_and(|value| value.len() == LAYOUT_FINGERPRINT_LEN)
        {
            patch_offset = saved
                .filter(|(value, _)| value.len() == LAYOUT_FINGERPRINT_LEN)
                .map(|(_, offset)| *offset);
        }
    }

    write_to_target(&target, |tmp_path| {
        // A crash may leave the old temp file behind; clonefile requires a vacant path.
        clear_path(tmp_path)?;
        let mut clone_unsupported = previous
            .as_ref()
            .is_some_and(|old| old.index.clone_unsupported);
        let mut cloned = None;
        let mut temporary = None;
        if let Some(old) = previous.as_ref().filter(|_| !clone_unsupported) {
            if patch_offset.is_some()
                || sources.0.iter().flatten().flatten().any(|pane| {
                    old.index
                        .layout
                        .reusable_entry(pane)
                        .is_some_and(|entry| entry.value.is_some())
                })
            {
                if let Some(mut file) = (cloner.file)(&old.file, tmp_path)? {
                    if let (Some(offset), Some(value)) = (patch_offset, fingerprint.as_ref()) {
                        file.seek(SeekFrom::Start(offset))?;
                        file.write_all(value.as_bytes())?;
                        old.verify()?;
                        file.sync_all()?;
                        drop(file);
                        return Ok(history_stamp(tmp_path).map(|stamp| HistoryIndex {
                            stamp,
                            fingerprint: fingerprint.map(|value| (value, offset)),
                            layout: Arc::clone(&old.index.layout),
                            clone_unsupported: false,
                        }));
                    }
                    cloned = Some(ClonedHistory {
                        len: old.index.stamp.len,
                        range: cloner.range,
                        alignment: (cloner.alignment)(&file),
                    });
                    temporary = Some(file);
                } else {
                    clone_unsupported = true;
                }
            }
        }

        let temporary = match temporary {
            Some(file) => file,
            None => platform::create_private_state_file(tmp_path)?,
        };
        let mut stream = HistoryStream {
            output: BufWriter::new(temporary),
            offset: 0,
            fingerprint_offset: None,
            ordinal: 0,
            panes: HashMap::new(),
            previous,
            cloned,
            syntax: Vec::new(),
            syntax_start: 0,
            cached: Vec::new(),
            cached_padding: 0,
        };
        stream.write_snapshot(fingerprint.as_deref(), sources, parallelism)?;
        if let Some(previous) = &stream.previous {
            previous.verify()?;
        }
        let file = stream
            .output
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        if stream
            .cloned
            .is_some_and(|cloned| cloned.len > stream.offset)
        {
            file.set_len(stream.offset)?;
        }
        file.sync_all()?;
        drop(file);
        // Stamp our closed temp file (Windows finalizes mtime on close), not the target.
        Ok(history_stamp(tmp_path).map(|stamp| HistoryIndex {
            stamp,
            fingerprint: fingerprint.zip(stream.fingerprint_offset),
            layout: Arc::new(HistoryLayout {
                pane_counts: sources
                    .0
                    .iter()
                    .map(|tabs| tabs.iter().map(Vec::len).collect())
                    .collect(),
                panes: stream.panes,
                syntax: stream.syntax,
            }),
            clone_unsupported,
        }))
    })
}

fn history_stamp(path: &Path) -> Option<HistoryFileStamp> {
    HistoryFileStamp::from_file(&File::open(path).ok()?).ok()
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

pub fn load_history(snapshot: &SessionSnapshot) -> Option<SessionHistorySnapshot> {
    let expected = layout_fingerprint(snapshot);
    load_history_from_path(&session_history_path(), expected.as_deref())
}

const HISTORY_HEADER_LIMIT: usize = 128;

fn history_header_fingerprint(prefix: &[u8]) -> Option<&[u8]> {
    let rest = prefix.strip_prefix(HISTORY_VERSION_PREFIX.as_bytes())?;
    let version_end = rest.iter().position(|&byte| byte == b',')?;
    let version = serde_json::from_slice::<u32>(&rest[..version_end]).ok()?;
    if version != SNAPSHOT_VERSION {
        return None;
    }
    let rest = rest[version_end..].strip_prefix(HISTORY_FINGERPRINT_PREFIX.as_bytes())?;
    let rest = rest.strip_prefix(b"\"")?;
    let fingerprint = rest.get(..LAYOUT_FINGERPRINT_LEN)?;
    if !fingerprint
        .iter()
        .all(|&byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    rest[LAYOUT_FINGERPRINT_LEN..]
        .strip_prefix(b"\"")?
        .strip_prefix(HISTORY_WORKSPACES_PREFIX.as_bytes())?;
    Some(fingerprint)
}

fn read_history_content(file: &mut File, expected: Option<&str>) -> io::Result<Option<String>> {
    let mut file = BufReader::with_capacity(HISTORY_HEADER_LIMIT, file);
    if let Some(expected) = expected {
        // Recognize only our writer's header. For any other order, encoding,
        // version, or incomplete prefix, leave interpretation to the full parser.
        if history_header_fingerprint(file.fill_buf()?)
            .is_some_and(|fingerprint| fingerprint != expected.as_bytes())
        {
            return Ok(None);
        }
    }
    let mut content = String::new();
    if let Ok(metadata) = file.get_ref().metadata() {
        if let Ok(len) = usize::try_from(metadata.len()) {
            content.try_reserve_exact(len).map_err(io::Error::other)?;
        }
    }
    file.read_to_string(&mut content)?;
    Ok(Some(content))
}

pub(super) fn load_history_from_path(
    path: &Path,
    expected: Option<&str>,
) -> Option<SessionHistorySnapshot> {
    let content =
        match File::open(path).and_then(|mut file| read_history_content(&mut file, expected)) {
            Ok(Some(content)) => content,
            Ok(None) => {
                warn!("Ignoring pane history without a matching session layout");
                return None;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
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

    thread_local! {
        static TEST_CLONE_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    const TEST_HISTORY_CLONE: HistoryClone = HistoryClone {
        file: copy_test_clone,
        range: copy_test_extent,
        alignment: |_| Some(64),
    };

    fn copy_test_clone(mut source: &File, destination: &Path) -> io::Result<Option<File>> {
        TEST_CLONE_ATTEMPTS.set(TEST_CLONE_ATTEMPTS.get() + 1);
        let mut file = platform::create_private_state_file(destination)?;
        let cursor = source.stream_position()?;
        source.rewind()?;
        io::copy(&mut source, &mut file)?;
        source.seek(SeekFrom::Start(cursor))?;
        file.rewind()?;
        Ok(Some(file))
    }

    fn copy_test_extent(
        mut source: &File,
        mut destination: &File,
        source_offset: u64,
        length: NonZeroU64,
        destination_offset: u64,
    ) -> io::Result<bool> {
        assert_eq!(source_offset % 64, 0);
        assert_eq!(destination_offset % 64, 0);
        assert_eq!(length.get() % 64, 0);
        let source_cursor = source.stream_position()?;
        let destination_cursor = destination.stream_position()?;
        source.seek(SeekFrom::Start(source_offset))?;
        destination.seek(SeekFrom::Start(destination_offset))?;
        assert_eq!(
            io::copy(&mut source.take(length.get()), &mut destination)?,
            length.get()
        );
        source.seek(SeekFrom::Start(source_cursor))?;
        destination.seek(SeekFrom::Start(destination_cursor))?;
        Ok(true)
    }

    fn history_runtime(text: &[u8]) -> TerminalRuntime {
        TerminalRuntime::test_with_scrollback_bytes(80, 4, 1024 * 1024, text)
    }

    fn history_pane(pane_id: u32, runtime: &TerminalRuntime) -> HistoryPane {
        HistoryPane {
            pane_id,
            terminal_id: TerminalId::alloc(),
            source: runtime.history_source(),
        }
    }

    fn full_history(
        path: &Path,
        snapshot: &SessionSnapshot,
        sources: &SessionHistorySources,
    ) -> Vec<u8> {
        let full = path.with_file_name("full-history.json");
        save_history_to_path(&full, snapshot, Some(sources), None, 1).unwrap();
        std::fs::read(full).unwrap()
    }

    fn parsed_history(bytes: &[u8]) -> serde_json::Value {
        serde_json::to_value(parse_history_snapshot(std::str::from_utf8(bytes).unwrap()).unwrap())
            .unwrap()
    }

    #[tokio::test]
    async fn history_rename_clones_the_fingerprint_and_next_save_skips_writing() {
        let target = temp_session_path("history-fingerprint");
        #[cfg(unix)]
        let path = {
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            let link = target.with_file_name("history-link.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let path = target.clone();
        let runtime = history_runtime(b"first pane\r\n");
        let sources = SessionHistorySources(vec![vec![vec![history_pane(1, &runtime)]]]);
        let mut snapshot = parse_snapshot(include_str!(
            "../../tests/fixtures/session/current-herdr-session.json"
        ))
        .unwrap();
        let index = save_history_to_path(&path, &snapshot, Some(&sources), None, 1)
            .unwrap()
            .unwrap();

        snapshot.workspaces[0].tabs[0].custom_name = Some("renamed tab".into());
        let before = TEST_CLONE_ATTEMPTS.get();
        let index = save_history(
            &path,
            &snapshot,
            &sources,
            Some(&index),
            1,
            &TEST_HISTORY_CLONE,
        )
        .unwrap()
        .unwrap();
        assert_eq!(TEST_CLONE_ATTEMPTS.get(), before + 1);
        let expected = full_history(&path, &snapshot, &sources);
        let cloned = std::fs::read(&path).unwrap();
        assert_eq!(parsed_history(&cloned), parsed_history(&expected));
        assert_eq!(cloned, expected);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());
            assert_eq!(
                std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // A writer cannot replace the file while the temp path is a directory.
        // Success here proves the no-op does not open a temporary file.
        std::fs::create_dir(target.with_extension("json.tmp")).unwrap();
        save_history(
            &path,
            &snapshot,
            &sources,
            Some(&index),
            1,
            &TEST_HISTORY_CLONE,
        )
        .unwrap();
        assert_eq!(TEST_CLONE_ATTEMPTS.get(), before + 1);
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        std::fs::remove_dir_all(target.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn history_compacts_inherited_padding_when_it_outgrows_the_run() {
        let path = temp_session_path("history-shift");
        let changed = history_runtime(b"a\r\n");
        let stable = history_runtime(b"b\r\n");
        let long = history_runtime(&b"0123456789012345678901234567890123456789\r\n".repeat(300));
        let mut sources = SessionHistorySources(vec![vec![vec![
            history_pane(1, &changed),
            history_pane(2, &stable),
            history_pane(3, &long),
        ]]]);
        let snapshot = empty_snapshot();
        let index = save_history_to_path(&path, &snapshot, Some(&sources), None, 1)
            .unwrap()
            .unwrap();

        let grown = history_runtime(b"ac\r\n");
        sources.0[0][0][0].source = grown.history_source();
        let before = HISTORY_SHARED_BYTES.get();
        let index = save_history(
            &path,
            &snapshot,
            &sources,
            Some(&index),
            1,
            &TEST_HISTORY_CLONE,
        )
        .unwrap()
        .unwrap();
        let actual = std::fs::read(&path).unwrap();
        let expected = full_history(&path, &snapshot, &sources);
        assert_eq!(parsed_history(&actual), parsed_history(&expected));
        assert!(actual.len() > expected.len());
        assert!((actual.len() - expected.len()) * 100 < expected.len());
        assert!(HISTORY_SHARED_BYTES.get() - before > 8192);

        // The former shifted suffix is now short enough that its inherited
        // space would break the size limit, even without adding new padding.
        sources.0[0][0].pop();
        save_history(
            &path,
            &snapshot,
            &sources,
            Some(&index),
            1,
            &TEST_HISTORY_CLONE,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            full_history(&path, &snapshot, &sources)
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn history_shares_runs_across_tabs_and_workspaces_with_bounded_padding() {
        let path = temp_session_path("history-runs");
        let bulk = history_runtime(&b"0123456789012345678901234567890123456789\r\n".repeat(64));
        let short = history_runtime(b"short\r\n");
        let grown = history_runtime(b"a different length with \"quotes\" and \\slashes\r\n");
        let mut sources = SessionHistorySources(
            (0..2)
                .map(|workspace| {
                    (0..8)
                        .map(|tab| {
                            let id = workspace * 8 + tab;
                            let runtime = if [0, 7, 11, 15].contains(&id) {
                                &short
                            } else {
                                &bulk
                            };
                            vec![history_pane(id + 1, runtime)]
                        })
                        .collect()
                })
                .collect(),
        );
        sources.0.insert(1, vec![vec![], vec![]]);
        let snapshot = empty_snapshot();
        let mut index = save_history_to_path(&path, &snapshot, Some(&sources), None, 1)
            .unwrap()
            .unwrap();

        for (position, replacement) in [
            (0, &grown),
            (7, &grown),
            (11, &grown),
            (15, &grown),
            (7, &short),
            (0, &short),
            (15, &short),
            (11, &short),
        ] {
            let pane = sources
                .0
                .iter_mut()
                .flatten()
                .flatten()
                .nth(position)
                .unwrap();
            pane.source = replacement.history_source();
            let before = HISTORY_SHARED_BYTES.get();
            index = save_history(
                &path,
                &snapshot,
                &sources,
                Some(&index),
                1,
                &TEST_HISTORY_CLONE,
            )
            .unwrap()
            .unwrap();
            let actual = std::fs::read(&path).unwrap();
            let expected = full_history(&path, &snapshot, &sources);
            assert_eq!(parsed_history(&actual), parsed_history(&expected));
            assert!(
                actual.len() - expected.len() <= expected.len() / HISTORY_PADDING_RATIO as usize
            );
            // No single unchanged pane is large enough to account for this much sharing.
            assert!(HISTORY_SHARED_BYTES.get() - before > expected.len() as u64 - 4096);
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn history_copies_shifted_runs_when_range_cloning_fails() {
        let path = temp_session_path("history-no-range-clone");
        let short = history_runtime(b"short\r\n");
        let bulk = history_runtime(&b"cached payload\r\n".repeat(300));
        let mut sources = SessionHistorySources(vec![vec![
            vec![history_pane(1, &short)],
            vec![history_pane(2, &bulk)],
            vec![history_pane(3, &bulk)],
        ]]);
        let snapshot = empty_snapshot();
        let index = save_history_to_path(&path, &snapshot, Some(&sources), None, 1)
            .unwrap()
            .unwrap();
        let grown = history_runtime(b"this changed pane is longer\r\n");
        sources.0[0][0][0].source = grown.history_source();
        let expected = full_history(&path, &snapshot, &sources);
        let unsupported = HistoryClone {
            range: |_, _, _, _, _| Ok(false),
            ..TEST_HISTORY_CLONE
        };
        let before = HISTORY_SHARED_BYTES.get();
        let index = save_history(&path, &snapshot, &sources, Some(&index), 1, &unsupported)
            .unwrap()
            .unwrap();
        assert_eq!(HISTORY_SHARED_BYTES.get(), before);
        assert_eq!(
            parsed_history(&std::fs::read(&path).unwrap()),
            parsed_history(&expected)
        );

        // Without a whole-file clone, copy the shifted range to a fresh
        // destination without retaining its obsolete leading padding.
        sources.0[0][0][0].source = short.history_source();
        let no_clone = HistoryClone {
            file: |_, _| Ok(None),
            ..TEST_HISTORY_CLONE
        };
        save_history(&path, &snapshot, &sources, Some(&index), 1, &no_clone).unwrap();
        let expected = full_history(&path, &snapshot, &sources);
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn history_header_rejects_a_mismatch_without_reading_the_body() {
        let path = temp_session_path("history-header");
        let snapshot = empty_snapshot();
        let sources = SessionHistorySources(vec![]);
        save_history_to_path(&path, &snapshot, Some(&sources), None, 1).unwrap();
        let compact = std::fs::read_to_string(&path).unwrap();
        let expected = layout_fingerprint(&snapshot).unwrap();
        let other = layout_fingerprint(&SessionSnapshot {
            selected: 1,
            ..snapshot
        })
        .unwrap();
        let content = compact.replace("[]", &format!("[{}]", " ".repeat(1024)));
        std::fs::write(&path, &content).unwrap();

        let mut file = File::open(&path).unwrap();
        assert!(read_history_content(&mut file, Some(&other))
            .unwrap()
            .is_none());
        assert!(file.stream_position().unwrap() <= HISTORY_HEADER_LIMIT as u64);
        drop(file);

        assert!(load_history_from_path(&path, Some(&expected)).is_some());
        // An unrecognized, but valid, header must reach the normal parser.
        std::fs::write(&path, format!(" {content}")).unwrap();
        assert!(load_history_from_path(&path, Some(&other)).is_some());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn history_reuses_values_but_does_not_skip_changed_pane_order_or_set() {
        let path = temp_session_path("history-reorder");
        let a = history_runtime(b"first\r\n");
        let b = history_runtime(b"second, with a different length\r\n");
        let c = history_runtime(b"third\r\n");
        let mut sources = SessionHistorySources(vec![vec![
            vec![
                history_pane(1, &a),
                history_pane(2, &b),
                history_pane(3, &c),
            ],
            vec![],
        ]]);
        let snapshot = empty_snapshot();
        let index = save_history_to_path(&path, &snapshot, Some(&sources), None, 1)
            .unwrap()
            .unwrap();

        sources.0[0][0].swap(0, 2);
        let index = save_history(
            &path,
            &snapshot,
            &sources,
            Some(&index),
            1,
            &TEST_HISTORY_CLONE,
        )
        .unwrap()
        .unwrap();
        let expected = full_history(&path, &snapshot, &sources);
        assert_eq!(std::fs::read(&path).unwrap(), expected);

        sources.0[0][0].pop();
        let index = save_history(
            &path,
            &snapshot,
            &sources,
            Some(&index),
            1,
            &TEST_HISTORY_CLONE,
        )
        .unwrap()
        .unwrap();
        let expected = full_history(&path, &snapshot, &sources);
        assert_eq!(std::fs::read(&path).unwrap(), expected); // No stale tail after truncation.

        let pane = sources.0[0][0].pop().unwrap();
        sources.0[0][1].push(pane); // Same flattened order, different tab.
        save_history(
            &path,
            &snapshot,
            &sources,
            Some(&index),
            1,
            &TEST_HISTORY_CLONE,
        )
        .unwrap();
        let expected = full_history(&path, &snapshot, &sources);
        assert_eq!(
            parsed_history(&std::fs::read(&path).unwrap()),
            parsed_history(&expected)
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn history_does_not_skip_or_clone_a_replaced_file() {
        let path = temp_session_path("history-clone-stamp");
        let runtime = history_runtime(b"stable\r\n");
        let sources = SessionHistorySources(vec![vec![vec![history_pane(1, &runtime)]]]);
        let snapshot = empty_snapshot();
        let index = save_history_to_path(&path, &snapshot, Some(&sources), None, 1)
            .unwrap()
            .unwrap();
        let expected = std::fs::read_to_string(&path).unwrap();
        assert!(expected.contains("stable"));
        let replacement = path.with_extension("external");
        let mut file = File::create(&replacement).unwrap();
        file.write_all(expected.replace("stable", "poison").as_bytes())
            .unwrap();
        #[cfg(any(unix, windows))]
        let modified = index.stamp.modified;
        #[cfg(not(any(unix, windows)))]
        let modified = std::time::UNIX_EPOCH;
        file.set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        drop(file);
        platform::replace_file(&replacement, &path).unwrap();

        let before = TEST_CLONE_ATTEMPTS.get();
        save_history(
            &path,
            &snapshot,
            &sources,
            Some(&index),
            1,
            &TEST_HISTORY_CLONE,
        )
        .unwrap();
        assert_eq!(TEST_CLONE_ATTEMPTS.get(), before);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn history_falls_back_once_when_clone_is_unsupported() {
        let path = temp_session_path("history-no-clone");
        let runtime = history_runtime(b"quoted \"text\"\r\n");
        let sources = SessionHistorySources(vec![vec![vec![history_pane(1, &runtime)]]]);
        let mut snapshot = empty_snapshot();
        let mut index = save_history_to_path(&path, &snapshot, Some(&sources), None, 1)
            .unwrap()
            .unwrap();
        let unsupported = HistoryClone {
            file: |_, _| {
                TEST_CLONE_ATTEMPTS.set(TEST_CLONE_ATTEMPTS.get() + 1);
                Ok(None)
            },
            ..TEST_HISTORY_CLONE
        };
        let before = TEST_CLONE_ATTEMPTS.get();
        for name in [27, 28] {
            snapshot.sidebar_width = Some(name);
            index = save_history(&path, &snapshot, &sources, Some(&index), 1, &unsupported)
                .unwrap()
                .unwrap();
            assert_eq!(
                std::fs::read(&path).unwrap(),
                full_history(&path, &snapshot, &sources)
            );
            assert_eq!(TEST_CLONE_ATTEMPTS.get(), before + 1);
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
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
