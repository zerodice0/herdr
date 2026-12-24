use std::collections::VecDeque;
use std::sync::{Mutex, Weak};

use crate::ghostty::{ActiveScreen, CellWide, Terminal, KITTY_UNICODE_PLACEHOLDER};

use super::{
    GhosttyPaneCore, TerminalSearchDirection, TerminalSearchWindow, TerminalTextMatch,
    TerminalTextPoint,
};

pub(crate) struct RetainedTextSearch {
    owner: Weak<Mutex<GhosttyPaneCore>>,
    geometry: Option<(ActiveScreen, u16, u16)>,
    buffer: SearchBuffer,
    base: u32,
    anchor: Option<u32>,
    active_start: u32,
    mutable_start: u32,
    activity: u64,
    last_query: Option<SearchQuery>,
}

struct SearchQuery {
    text: String,
    case_sensitive: bool,
    matches: VecDeque<TerminalTextMatch>,
}

fn compile_query(query: &str, case_sensitive: bool) -> Option<regex::Regex> {
    if query.is_empty() {
        return None;
    }
    regex::RegexBuilder::new(&regex::escape(query))
        .case_insensitive(!case_sensitive)
        .build()
        .ok()
}

impl RetainedTextSearch {
    pub(super) fn new(owner: Weak<Mutex<GhosttyPaneCore>>) -> Self {
        Self {
            owner,
            geometry: None,
            buffer: SearchBuffer::default(),
            base: 0,
            anchor: None,
            active_start: 0,
            mutable_start: 0,
            activity: 0,
            last_query: None,
        }
    }

    // Returns true only when the old immutable prefix was retained.
    pub(super) fn refresh(&mut self, terminal: &mut Terminal, changed: bool) -> Option<bool> {
        let screen = terminal.active_screen().ok()?;
        let cols = terminal.cols().ok()?;
        let rows = terminal.rows().ok()?;
        let geometry = (screen, cols, rows);
        let same_geometry = self.geometry == Some(geometry);
        if same_geometry && !changed {
            return Some(false);
        }
        let active_start = u32::try_from(terminal.scrollback_rows().ok()?).ok()?;
        let end = active_start.checked_add(u32::from(rows))?;
        let activity = terminal.compression_activity().ok()?;
        let shift = (same_geometry && screen == ActiveScreen::Primary)
            .then(|| {
                let (anchor, keep_anchor) = terminal.search_anchor_row(active_start, cols - 1)?;
                // An erased pin can be remapped to row zero (including at width one).
                if anchor == 0 || anchor >= active_start {
                    return None;
                }
                let dropped = self.anchor?.checked_sub(self.base)?.checked_sub(anchor)?;
                let grown = active_start
                    .checked_add(dropped)?
                    .checked_sub(self.active_start)?;
                let activity_delta = activity.checked_sub(self.activity)?;
                // Growth bumps the primary PageList activity once per added row.
                // Other layout work can also bump it; do not treat that as growth.
                // DECCOLM can reflow without calling Rust resize, and only these
                // two widths can be restored by a VT width change. A round trip
                // independently bumps activity at least twice, even during reflow.
                if activity_delta != u64::from(grown)
                    || (matches!(cols, 80 | 132) && activity_delta > 1)
                {
                    return None;
                }
                Some((dropped, self.base.checked_add(dropped)?, keep_anchor))
            })
            .flatten()
            .filter(|&(dropped, base, _)| {
                dropped < self.mutable_start && base.checked_add(end).is_some()
            });

        if let Some((dropped, base, _)) = shift {
            // If pruning cut a wrapped line in half, regenerate the surviving
            // portion: even match parity can change for overlapping needles.
            let front_end = self
                .buffer
                .lines
                .iter()
                .find(|line| line.last_row >= base)
                .filter(|line| line.first_row < base)
                .map_or(base, |line| line.last_row + 1);
            let tail_start = self.mutable_start - dropped;
            let old_tail = self.base + self.mutable_start;
            while self
                .buffer
                .lines
                .front()
                .is_some_and(|line| line.first_row < front_end)
            {
                self.buffer.lines.pop_front();
            }
            while self
                .buffer
                .lines
                .back()
                .is_some_and(|line| line.first_row >= old_tail)
            {
                self.buffer.lines.pop_back();
            }
            let tail_index = self.buffer.lines.len();
            self.mutable_start = self
                .buffer
                .read(terminal, tail_start, end, base, active_start)?;
            let mut front = SearchBuffer::default();
            front.read(terminal, 0, front_end - base, base, active_start)?;
            if let Some(query) = &mut self.last_query {
                query
                    .matches
                    .truncate(query.matches.partition_point(|m| m.start.row < old_tail));
                while query
                    .matches
                    .front()
                    .is_some_and(|m| m.start.row < front_end)
                {
                    query.matches.pop_front();
                }
                if let Some(regex) = compile_query(&query.text, query.case_sensitive) {
                    let mut front_matches = VecDeque::new();
                    front.find_matches(&regex, &mut front_matches);
                    for found in front_matches.into_iter().rev() {
                        query.matches.push_front(found);
                    }
                    for line in self.buffer.lines.range(tail_index..) {
                        line.find_matches(&regex, &mut query.matches);
                    }
                }
            }
            for line in front.lines.into_iter().rev() {
                self.buffer.lines.push_front(line);
            }
            self.base = base;
        } else {
            // Release the old buffer before a complete re-extraction, not after.
            self.buffer = SearchBuffer::default();
            self.last_query = None;
            self.mutable_start = self.buffer.read(terminal, 0, end, 0, active_start)?;
            self.base = 0;
        }
        self.geometry = Some(geometry);
        self.active_start = active_start;
        self.activity = activity;
        // Retarget only when leaving the active page, where the C API would
        // otherwise walk the page list to resolve this pin on each update.
        if !shift.is_some_and(|(_, _, keep_anchor)| keep_anchor) {
            self.anchor = match (screen, active_start.checked_sub(1)) {
                (ActiveScreen::Primary, Some(last)) => {
                    terminal.set_search_anchor(last, cols - 1);
                    Some(last + self.base)
                }
                _ => {
                    terminal.clear_search_anchor();
                    None
                }
            };
        }
        Some(shift.is_some())
    }

    pub(crate) fn retain_query(&mut self, query: &str, case_sensitive: bool) {
        if self
            .last_query
            .as_ref()
            .is_some_and(|cached| cached.text != query || cached.case_sensitive != case_sensitive)
        {
            self.last_query = None;
        }
    }

    pub(crate) fn search_window(
        &mut self,
        query: String,
        case_sensitive: bool,
        direction: TerminalSearchDirection,
        cursor: TerminalTextPoint,
        previous: Option<(TerminalTextPoint, TerminalTextPoint)>,
        limit: usize,
    ) -> TerminalSearchWindow {
        if limit == 0 {
            return TerminalSearchWindow::default();
        }
        self.retain_query(&query, case_sensitive);
        let cached = self.last_query.get_or_insert_with(|| {
            let mut matches = VecDeque::new();
            if let Some(regex) = compile_query(&query, case_sensitive) {
                self.buffer.find_matches(&regex, &mut matches);
            }
            SearchQuery {
                text: query,
                case_sensitive,
                matches,
            }
        });
        search_window(
            &cached.matches,
            self.base,
            direction,
            cursor,
            previous,
            limit,
        )
    }
}

impl Drop for RetainedTextSearch {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            let mut core = owner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            core.terminal.clear_search_anchor();
        }
    }
}

#[derive(Default)]
struct SearchBuffer {
    lines: VecDeque<SearchLine>,
}

impl SearchBuffer {
    fn read(
        &mut self,
        terminal: &Terminal,
        start: u32,
        end: u32,
        base: u32,
        active_start: u32,
    ) -> Option<u32> {
        let mut line = LineBuilder::new(start.checked_add(base)?);
        let mut mutable_start = start;
        terminal
            .visit_screen_text_rows(start as usize, end as usize, |row, wrapped, _, cells| {
                if row == active_start {
                    mutable_start = line.first_row - base;
                }
                let row = row + base;
                cells.visit(|col, wide, graphemes| line.push(row, col, wide, graphemes))?;
                if !wrapped {
                    let complete = std::mem::replace(&mut line, LineBuilder::new(row + 1));
                    if let Some(complete) = complete.finish(row, true) {
                        self.lines.push_back(complete);
                    }
                }
                Ok(())
            })
            .ok()?;
        if start < end && line.first_row < base + end {
            if let Some(line) = line.finish(base + end - 1, false) {
                self.lines.push_back(line);
            }
        }
        Some(mutable_start)
    }

    fn find_matches(&self, regex: &regex::Regex, matches: &mut VecDeque<TerminalTextMatch>) {
        for line in &self.lines {
            line.find_matches(regex, matches);
        }
    }
}

struct CellRun {
    byte_start: usize,
    row: u32,
    col: u16,
    // Zero is an ASCII run; otherwise this is the width of one grapheme.
    width: u8,
    clipped_end: bool,
}

struct SearchLine {
    text: String,
    runs: Box<[CellRun]>,
    first_row: u32,
    last_row: u32,
}

struct LineBuilder {
    text: String,
    runs: Vec<CellRun>,
    first_row: u32,
}

impl LineBuilder {
    fn new(first_row: u32) -> Self {
        Self {
            text: String::new(),
            runs: Vec::new(),
            first_row,
        }
    }

    fn push(&mut self, row: u32, col: u16, wide: CellWide, graphemes: &[u32]) {
        let width = match wide {
            CellWide::Narrow => 1,
            CellWide::Wide => 2,
            CellWide::SpacerHead | CellWide::SpacerTail => return,
        };
        let byte_start = self.text.len();
        let char_for = |cp| char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER);
        match graphemes {
            [] | [KITTY_UNICODE_PLACEHOLDER, ..] => self.text.push(' '),
            [cp] => self.text.push(char_for(*cp)),
            _ => self.text.extend(graphemes.iter().copied().map(char_for)),
        }
        let linear = width == 1 && self.text.len() == byte_start + 1;
        if self.runs.is_empty() && linear && row == self.first_row && byte_start == usize::from(col)
        {
            return;
        }
        if self.runs.is_empty() && byte_start != 0 {
            self.runs.push(CellRun {
                byte_start: 0,
                row: self.first_row,
                col: 0,
                width: 0,
                clipped_end: false,
            });
        }
        if linear
            && self.runs.last().is_some_and(|prev| {
                prev.width == 0
                    && prev.row == row
                    && usize::from(prev.col) + byte_start - prev.byte_start == usize::from(col)
            })
        {
            return;
        }
        self.runs.push(CellRun {
            byte_start,
            row,
            col,
            width: if linear { 0 } else { width },
            clipped_end: false,
        });
    }

    fn finish(mut self, last_row: u32, trim: bool) -> Option<SearchLine> {
        let len = if trim {
            self.text.trim_end().len()
        } else {
            self.text.len()
        };
        if len == 0 {
            return None;
        }
        let last = self.runs.partition_point(|run| run.byte_start < len);
        let old_end = self
            .runs
            .get(last)
            .map_or(self.text.len(), |run| run.byte_start);
        self.runs.truncate(last);
        if let Some(run) = self.runs.last_mut() {
            run.clipped_end = run.width != 0 && old_end != len;
        }
        self.text.truncate(len);
        Some(SearchLine {
            text: self.text,
            runs: self.runs.into_boxed_slice(),
            first_row: self.first_row,
            last_row,
        })
    }
}

impl SearchLine {
    fn find_matches(&self, regex: &regex::Regex, matches: &mut VecDeque<TerminalTextMatch>) {
        for found in regex.find_iter(&self.text) {
            if let Some(start) = self.point(found.start(), false) {
                if let Some(end) = self.point(found.end() - 1, true) {
                    matches.push_back(TerminalTextMatch { start, end });
                }
            }
        }
    }

    fn point(&self, byte: usize, end: bool) -> Option<TerminalTextPoint> {
        if self.runs.is_empty() {
            return Some(TerminalTextPoint {
                row: self.first_row,
                col: byte as u16,
            });
        }
        let next = self.runs.partition_point(|run| run.byte_start <= byte);
        let run = &self.runs[next - 1];
        let col = if run.width == 0 {
            run.col + (byte - run.byte_start) as u16
        } else if end {
            let end_byte = self
                .runs
                .get(next)
                .map_or(self.text.len(), |run| run.byte_start);
            if run.clipped_end || byte + 1 != end_byte {
                return None;
            }
            run.col.saturating_add(u16::from(run.width - 1))
        } else {
            if byte != run.byte_start {
                return None;
            }
            run.col
        };
        Some(TerminalTextPoint { row: run.row, col })
    }
}

fn search_window(
    matches: &VecDeque<TerminalTextMatch>,
    base: u32,
    direction: TerminalSearchDirection,
    cursor: TerminalTextPoint,
    previous: Option<(TerminalTextPoint, TerminalTextPoint)>,
    limit: usize,
) -> TerminalSearchWindow {
    let total = matches.len();
    if total == 0 || limit == 0 {
        return TerminalSearchWindow::default();
    }
    let rebase = |point: TerminalTextPoint| TerminalTextPoint {
        row: point.row - base,
        col: point.col,
    };
    let target = match direction {
        TerminalSearchDirection::Forward => {
            let origin = previous.map_or(cursor, |(_, end)| end);
            let next = matches.partition_point(|m| rebase(m.start) <= origin);
            if next < total {
                next
            } else {
                0
            }
        }
        TerminalSearchDirection::Backward => {
            let origin = previous.map_or(cursor, |(start, _)| start);
            let next = matches.partition_point(|m| rebase(m.end) < origin);
            next.checked_sub(1).unwrap_or(total - 1)
        }
    };
    let retained = limit.min(total);
    let start = target.saturating_sub(retained / 2).min(total - retained);
    let matches = matches
        .range(start..start + retained)
        .map(|m| TerminalTextMatch {
            start: rebase(m.start),
            end: rebase(m.end),
        })
        .collect();
    TerminalSearchWindow {
        matches,
        current: Some(target - start),
        current_global: Some(target),
        total,
    }
}

#[cfg(test)]
mod tests {
    use super::super::RetainedTextBuffer;
    use super::*;

    fn compare_with_full(
        search: &mut RetainedTextSearch,
        terminal: &Terminal,
        queries: &[(&str, bool)],
    ) {
        let rows = terminal.screen_text_rows().unwrap();
        let cursor = TerminalTextPoint {
            row: (rows.len() / 2) as u32,
            col: 2,
        };
        let previous = Some((cursor, TerminalTextPoint { col: 4, ..cursor }));
        let full = RetainedTextBuffer::new_search(terminal.cols().unwrap(), rows);
        for &(needle, case_sensitive) in queries {
            let expected = full.find_matches(needle, case_sensitive);
            for (direction, previous, limit) in [
                (TerminalSearchDirection::Forward, None, usize::MAX),
                (TerminalSearchDirection::Backward, None, 3),
                (TerminalSearchDirection::Forward, previous, 1),
                (TerminalSearchDirection::Backward, previous, 2),
            ] {
                assert_eq!(
                    search.search_window(
                        needle.into(),
                        case_sensitive,
                        direction,
                        cursor,
                        previous,
                        limit
                    ),
                    full.search_window(&expected, direction, cursor, previous, limit),
                    "{needle:?} {direction:?} {previous:?} {limit}",
                );
            }
        }
    }

    #[test]
    fn retained_text_search_reuses_history_through_active_edits() {
        let mut terminal = Terminal::new(8, 3, 1_000_000).unwrap();
        terminal.write("alpha\r\nALPHA\r\nALpha\r\nÉ界e\u{301}\r\n1234567界x\r\nrow".as_bytes());
        let mut search = RetainedTextSearch::new(Weak::new());
        let queries = [
            ("alpha", false),
            ("é界", false),
            ("界e\u{301}", true),
            ("\u{301}", true),
            ("7界", true),
            ("界x", true),
            ("row ", true),
            ("alpha", false),
        ];
        assert_eq!(search.refresh(&mut terminal, true), Some(false));
        compare_with_full(&mut search, &terminal, &queries);
        for (bytes, incremental) in [
            ("\r\nÉ界".as_bytes(), Some(true)),
            (b"\x1b[1;1H\x1b[2Kalpha", None),
            (b"\x1b[1;1H\x1b[T", None),
            (b"\x1b[1;1H\x1b[L", None),
            (b"\x1b[2;3r\x1b[3;1H\r\nALPHA\x1b[r", None),
            (b"\x1b[?1049halpha", Some(false)),
            (b"\x1b[?1049l", Some(false)),
        ] {
            let refresh = search.refresh_after_test_write(&mut terminal, bytes);
            if incremental.is_some() {
                assert_eq!(refresh, incremental);
            }
            compare_with_full(&mut search, &terminal, &queries);
        }

        let old_history = terminal.scrollback_rows().unwrap();
        terminal.write(b"\x1b[3J\x1b[3;1H");
        for _ in 0..old_history {
            terminal.write(b"fresh\r\n");
        }
        assert_eq!(terminal.scrollback_rows().unwrap(), old_history);
        assert_eq!(search.refresh(&mut terminal, true), Some(false));
        compare_with_full(&mut search, &terminal, &queries);

        terminal.resize(8, 5, 0, 0).unwrap();
        terminal.write(b"\x1b[1;1Hoverwrite");
        terminal.resize(8, 3, 0, 0).unwrap();
        assert_eq!(search.refresh(&mut terminal, true), Some(false));
        compare_with_full(&mut search, &terminal, &queries);

        terminal.resize(10, 3, 0, 0).unwrap();
        assert_eq!(search.refresh(&mut terminal, true), Some(false));
        compare_with_full(&mut search, &terminal, &queries);

        assert_eq!(
            search.refresh_after_test_write(&mut terminal, b"\x1bcalpha\r\n"),
            Some(false)
        );
        compare_with_full(&mut search, &terminal, &queries);
    }

    #[test]
    fn retained_text_search_prunes_wrapped_prefix_without_losing_match_alignment() {
        const COLS: u16 = 79;
        const LIMIT: usize = 1_000_000;
        let record = format!("{}\r\n", "a".repeat(usize::from(COLS) * 3 - 1));
        let mut probe = Terminal::new(COLS, 3, LIMIT).unwrap();
        let (before_trim, dropped) = (0..1250)
            .find_map(|_| {
                let before = probe.total_rows().unwrap();
                probe.write(record.as_bytes());
                // Skip startup, when the write uses empty active rows before scrolling.
                let after = probe.total_rows().unwrap();
                (before > 9 && after < before + 3).then(|| (before, before + 3 - after))
            })
            .unwrap();
        drop(probe);

        let mut terminal = Terminal::new(COLS, 3, LIMIT).unwrap();
        // The initial line ends after the first page boundary, and the cut
        // lands in the middle of an "aa" match, reversing its alignment.
        let marker = if dropped.is_multiple_of(2) { 'b' } else { 'a' };
        let first = format!(
            "{marker}{}\r\n",
            "a".repeat(usize::from(COLS) * (dropped + 1) - 2)
        );
        terminal.write(first.as_bytes());
        for _ in terminal.total_rows().unwrap()..before_trim {
            terminal.write(b"aa\r\n");
        }
        let mut search = RetainedTextSearch::new(Weak::new());
        assert_eq!(search.refresh(&mut terminal, true), Some(false));
        compare_with_full(&mut search, &terminal, &[("aa", true)]);
        assert_eq!(
            search.refresh_after_test_write(&mut terminal, record.as_bytes()),
            Some(true)
        );
        assert_eq!(search.base as usize, dropped);
        compare_with_full(&mut search, &terminal, &[("aa", true)]);
    }

    #[test]
    fn retained_text_search_rejects_same_width_vt_reflow_round_trip() {
        let mut terminal = Terminal::new(80, 3, 1_000_000).unwrap();
        for _ in 0..12 {
            terminal.write("alpha界".repeat(27).as_bytes());
            terminal.write(b"\r\n");
        }
        let mut search = RetainedTextSearch::new(Weak::new());
        assert_eq!(search.refresh(&mut terminal, true), Some(false));
        compare_with_full(&mut search, &terminal, &[("alpha", false)]);
        assert_eq!(
            search.refresh_after_test_write(&mut terminal, b"\r\n"),
            Some(true)
        );
        compare_with_full(&mut search, &terminal, &[("alpha", false)]);
        assert_eq!(
            search.refresh_after_test_write(&mut terminal, b"\x1b[?40h\x1b[?3h\x1b[?3l"),
            Some(false),
        );
        assert_eq!(terminal.cols().unwrap(), 80);
        compare_with_full(&mut search, &terminal, &[("alpha", false)]);
    }

    #[test]
    fn retained_text_search_page_walk_preserves_cell_text() {
        let mut terminal = Terminal::new(79, 3, 10_000_000).unwrap();
        for row in 0..650 {
            terminal.write(format!("{row:04}e\u{301}界\x1b[31mASCII\x1b[0m\r\n").as_bytes());
        }
        let start = 37;
        let rows = terminal.screen_text_rows_range(start, 647).unwrap();
        assert_eq!(rows.len(), 647 - start);
        for (index, row) in rows.iter().enumerate() {
            let row_index = (index + start) as u32;
            for col in [0, 2, 3, 4, 5, 6, 7, 12, 78] {
                let (wide, graphemes) = terminal.screen_cell(col, row_index).unwrap();
                assert_eq!(row.cells[usize::from(col)].wide, wide);
                assert_eq!(row.cells[usize::from(col)].graphemes, graphemes);
            }
        }
    }

    impl RetainedTextSearch {
        fn refresh_after_test_write(
            &mut self,
            terminal: &mut Terminal,
            bytes: &[u8],
        ) -> Option<bool> {
            terminal.write(bytes);
            self.refresh(terminal, true)
        }
    }
}
