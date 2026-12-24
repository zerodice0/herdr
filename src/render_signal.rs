use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::layout::PaneId;

#[derive(Debug, Default)]
pub(crate) struct RenderRequest {
    pub(crate) generic: bool,
    pub(crate) pty_sources: HashSet<PaneId>,
    pub(crate) terminal_title_sources: HashSet<PaneId>,
    pub(crate) pane_metadata_sources: HashSet<PaneId>,
}

/// Coalesces presentation work without sharing a lock with hidden PTY writers.
#[derive(Debug, Default)]
pub(crate) struct RenderSignal {
    pending: AtomicBool,
    terminal_modes_pending: AtomicBool,
    state: Mutex<RenderSignalState>,
}

#[derive(Debug, Default)]
struct RenderSignalState {
    request: RenderRequest,
    targets: Option<HashMap<PaneId, bool>>,
    readers: HashMap<PaneId, Weak<AtomicBool>>,
}

#[derive(Clone)]
pub(crate) struct PtyRenderSource {
    pane_id: PaneId,
    visible: Arc<AtomicBool>,
    signal: Arc<RenderSignal>,
}

impl PtyRenderSource {
    pub(crate) fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }

    pub(crate) fn request(&self) -> bool {
        self.is_visible() && self.signal.request_pty(self.pane_id)
    }

    pub(crate) fn note_non_rendering_output(&self) {
        // Synchronized output can change host mouse or keyboard demand even
        // when its screen is not yet eligible for presentation.
        if self.is_visible() {
            self.signal
                .terminal_modes_pending
                .store(true, Ordering::Release);
        }
    }
}

impl RenderSignal {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    pub(crate) fn take_terminal_modes_pending(&self) -> bool {
        self.terminal_modes_pending.load(Ordering::Relaxed)
            && self.terminal_modes_pending.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn request_generic(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.request.generic = true;
        self.pending.store(true, Ordering::Release);
    }

    pub(crate) fn register_pty_source(self: &Arc<Self>, pane_id: PaneId) -> PtyRenderSource {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let visible = state
            .readers
            .get(&pane_id)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                if state.readers.len() == state.readers.capacity() {
                    state.readers.retain(|_, reader| reader.strong_count() != 0);
                }
                let visible = Arc::new(AtomicBool::new(
                    state
                        .targets
                        .as_ref()
                        .is_some_and(|targets| targets.contains_key(&pane_id)),
                ));
                state.readers.insert(pane_id, Arc::downgrade(&visible));
                visible
            });
        PtyRenderSource {
            pane_id,
            visible,
            signal: Arc::clone(self),
        }
    }

    /// Returns true when a source joins the pending presentation work.
    pub(crate) fn request_pty(&self, pane_id: PaneId) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(targets) = &state.targets {
            let Some(&requires_full) = targets.get(&pane_id) else {
                return false;
            };
            state.request.generic |= requires_full;
        }
        if !state.request.pty_sources.insert(pane_id) {
            return false;
        }
        self.pending.store(true, Ordering::Release);
        true
    }

    /// Each target's value is true when a layout alias means that a retained
    /// patch addressed by source pane ID cannot update all viewers.
    pub(crate) fn set_pty_render_targets(&self, targets: HashMap<PaneId, bool>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(previous) = &state.targets {
            for pane_id in previous.keys().filter(|id| !targets.contains_key(*id)) {
                if let Some(reader) = state.readers.get(pane_id).and_then(Weak::upgrade) {
                    reader.store(false, Ordering::Release);
                }
            }
        }
        let mut reveal = false;
        for pane_id in targets.keys() {
            if state
                .targets
                .as_ref()
                .is_none_or(|old| !old.contains_key(pane_id))
            {
                if let Some(reader) = state.readers.get(pane_id).and_then(Weak::upgrade) {
                    reader.store(true, Ordering::Release);
                }
                reveal = true;
            }
        }
        state
            .request
            .pty_sources
            .retain(|pane_id| targets.contains_key(pane_id));
        // The PTY publishes terminal damage and its content revision before consulting
        // visibility. Publish visibility before forcing a full read of the new surface:
        // a concurrent write is either included by that read under the terminal lock,
        // or sees the published visibility after that lock and requests the next frame.
        state.request.generic |= reveal;
        state.targets = Some(targets);
        self.pending.store(
            state.request.generic
                || !state.request.pty_sources.is_empty()
                || !state.request.terminal_title_sources.is_empty()
                || !state.request.pane_metadata_sources.is_empty(),
            Ordering::Release,
        );
    }

    #[cfg(test)]
    pub(crate) fn set_immediate_pty_sources(&self, sources: HashSet<PaneId>) {
        self.set_pty_render_targets(
            sources
                .into_iter()
                .map(|pane_id| (pane_id, false))
                .collect(),
        );
    }

    pub(crate) fn has_pending_visible_pty_source(&self, eligible: impl Fn(PaneId) -> bool) -> bool {
        if !self.is_pending() {
            return false;
        }
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.request.pty_sources.iter().copied().any(eligible)
    }

    pub(crate) fn has_pending_surface_work(&self) -> bool {
        if !self.is_pending() {
            return false;
        }
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.request.generic
            || !state.request.pty_sources.is_empty()
            || !state.request.terminal_title_sources.is_empty()
    }

    pub(crate) fn request_pane_metadata(&self, pane_id: PaneId) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.request.pane_metadata_sources.insert(pane_id);
        self.pending.store(true, Ordering::Release);
    }

    /// Coalesces terminal-title changes separately from ordinary PTY damage so
    /// consumers can update metadata without inspecting every pane.
    pub(crate) fn request_terminal_title(&self, pane_id: PaneId) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let source_added = state.request.terminal_title_sources.insert(pane_id);
        self.pending.store(true, Ordering::Release);
        source_added
    }

    pub(crate) fn pending_terminal_title_sources(&self) -> HashSet<PaneId> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .request
            .terminal_title_sources
            .clone()
    }

    pub(crate) fn take(&self) -> RenderRequest {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.pending.store(false, Ordering::Release);
        std::mem::take(&mut state.request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_pty_sources_until_taken() {
        let signal = RenderSignal::new();
        let first = PaneId::from_raw(10);
        let second = PaneId::from_raw(20);
        signal.set_immediate_pty_sources(HashSet::from([first, second]));
        signal.take();

        assert!(signal.request_pty(first));
        assert!(!signal.request_pty(first));
        assert!(signal.request_pty(second));

        let request = signal.take();
        assert!(!request.generic);
        assert_eq!(request.pty_sources, HashSet::from([first, second]));
        assert!(request.terminal_title_sources.is_empty());
        assert!(!signal.is_pending());
    }

    #[test]
    fn hidden_pty_readers_do_not_request_a_wake_or_presentation() {
        let signal = Arc::new(RenderSignal::new());
        let readers: Vec<_> = (1..=49)
            .map(|pane_id| signal.register_pty_source(PaneId::from_raw(pane_id)))
            .collect();
        signal.set_immediate_pty_sources(HashSet::from([PaneId::from_raw(100)]));
        signal.take();

        let wakes = (0..60)
            .flat_map(|_| &readers)
            .filter(|reader| reader.request())
            .count();

        assert_eq!(wakes, 0);
        assert!(!signal.is_pending());
        assert!(signal.take().pty_sources.is_empty());
    }

    #[test]
    fn visibility_change_does_not_lose_concurrent_pty_damage() {
        let signal = Arc::new(RenderSignal::new());
        let pane_id = PaneId::from_raw(10);
        let reader = signal.register_pty_source(pane_id);
        let content = Mutex::new(0);
        let writing = std::sync::Barrier::new(2);
        let revealed = std::sync::Barrier::new(2);

        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut content = content.lock().unwrap();
                writing.wait();
                revealed.wait();
                *content = 1;
                drop(content);
                reader.request()
            });
            writing.wait();
            signal.set_immediate_pty_sources(HashSet::from([pane_id]));
            let full_render = signal.take().generic;
            // Visibility changes while the reader still holds the terminal lock.
            revealed.wait();
            let revealed_content = *content.lock().unwrap();

            assert!(worker.join().unwrap());
            assert!(full_render);
            assert_eq!(revealed_content, 1);
        });
        assert_eq!(signal.take().pty_sources, HashSet::from([pane_id]));
        assert_eq!(*content.lock().unwrap(), 1);
    }

    #[test]
    fn synchronized_output_preserves_visible_terminal_modes_without_requesting_a_frame() {
        let signal = Arc::new(RenderSignal::new());
        let pane_id = PaneId::from_raw(10);
        let reader = signal.register_pty_source(pane_id);
        reader.note_non_rendering_output();
        assert!(!signal.take_terminal_modes_pending());

        signal.set_immediate_pty_sources(HashSet::from([pane_id]));
        signal.take();
        reader.note_non_rendering_output();
        assert!(!signal.is_pending());
        assert!(signal.take_terminal_modes_pending());
        assert!(!signal.take_terminal_modes_pending());
    }

    #[test]
    fn terminal_title_wakes_even_when_pty_is_hidden() {
        let signal = RenderSignal::new();
        let pane_id = PaneId::from_raw(10);
        signal.set_immediate_pty_sources(HashSet::new());

        assert!(!signal.request_pty(pane_id));
        assert!(signal.request_terminal_title(pane_id));
        assert!(!signal.request_terminal_title(pane_id));
        assert!(signal.is_pending());
        assert_eq!(
            signal.pending_terminal_title_sources(),
            HashSet::from([pane_id])
        );

        let request = signal.take();
        assert!(request.pty_sources.is_empty());
        assert_eq!(request.terminal_title_sources, HashSet::from([pane_id]));
    }

    #[test]
    fn keeps_generic_and_pty_requests_distinct() {
        let signal = RenderSignal::new();
        let pane_id = PaneId::from_raw(10);

        signal.request_generic();
        signal.request_pty(pane_id);

        let request = signal.take();
        assert!(request.generic);
        assert_eq!(request.pty_sources, HashSet::from([pane_id]));
    }
}
