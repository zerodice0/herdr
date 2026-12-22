//! One pass over PTY output that decides which passive trackers need to see it.
//!
//! Each tracker is its own state machine over the raw stream. Most output is text, SGR,
//! and cursor movement that no tracker reacts to, so running all of them repeats the same
//! bytewise walk several times. A tracker resting in its ground state only needs the
//! chunks that contain something it reacts to, or the sequence a chunk ends inside.

/// Which tracker groups a chunk concerns. Conservative: a set flag may be a false alarm,
/// a clear flag guarantees that a resting tracker would ignore everything before
/// [`Self::tail`] and still be at rest there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct OutputInterest {
    /// An OSC, DCS, APC, PM, or SOS introducer.
    pub(super) strings: bool,
    /// A Kitty keyboard or modifyOtherKeys request, or a full reset.
    pub(super) keyboard: bool,
    /// A cursor-shape request (DECSCUSR).
    pub(super) cursor_shape: bool,
    /// A raw C1 string introducer. UTF-8 continuation bytes can also set this.
    pub(super) raw_c1: bool,
    /// Start of the escape or CSI sequence that continues in the next chunk, or the
    /// chunk length.
    tail: usize,
}

impl OutputInterest {
    pub(super) fn scan(bytes: &[u8]) -> Self {
        let mut interest = Self {
            raw_c1: contains_raw_c1_string_intro(bytes),
            tail: bytes.len(),
            ..Self::default()
        };
        let mut index = 0;
        while let Some(offset) = memchr::memchr(0x1b, &bytes[index..]) {
            index += offset + 1;
            match bytes.get(index) {
                None => interest.tail = index - 1,
                Some(b'[') => {
                    let params = &bytes[index + 1..];
                    let Some(end) = params.iter().position(|byte| !(0x20..=0x3f).contains(byte))
                    else {
                        interest.tail = index - 1;
                        break;
                    };
                    match params[end] {
                        b'q' => interest.cursor_shape = true,
                        b'u' | b'm' | b'n' if matches!(params[0], b'<' | b'=' | b'>') => {
                            interest.keyboard = true;
                        }
                        0x40..=0x7e => {}
                        // The trackers disagree on controls inside a CSI sequence.
                        _ => {
                            interest.keyboard = true;
                            interest.cursor_shape = true;
                            index += 1;
                            continue;
                        }
                    }
                    index += end + 2;
                }
                Some(b']' | b'P' | b'_' | b'^' | b'X') => interest.strings = true,
                Some(b'c') => interest.keyboard = true,
                Some(_) => {}
            }
        }
        interest
    }

    /// The part of the scanned chunk that a resting tracker needs when `concerned` tells
    /// whether its group is flagged.
    pub(super) fn relevant(self, concerned: bool, bytes: &[u8]) -> &[u8] {
        if concerned {
            bytes
        } else {
            &bytes[self.tail..]
        }
    }

    /// What an unconcerned tracker still needs after it came to rest at `position`.
    pub(super) fn relevant_after(self, position: usize, bytes: &[u8]) -> &[u8] {
        &bytes[self.tail.max(position)..]
    }
}

/// Checks a block at a time without early exits, which the compiler vectorizes.
fn contains_raw_c1_string_intro(bytes: &[u8]) -> bool {
    bytes.chunks(128).any(|block| {
        block.iter().fold(false, |found, &byte| {
            found | matches!(byte, 0x90 | 0x98 | 0x9d | 0x9e | 0x9f)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::super::cursor::DecscusrTracker;
    use super::super::kitty_keyboard::KittyKeyboardTracker;
    use super::super::osc::{
        AgentOscStateTracker, DefaultColorEventTracker, DefaultColorOscTracker,
    };
    use super::super::xtgettcap::C1XtgettcapQueryTracker;
    use super::*;

    const ALL: OutputInterest = OutputInterest {
        strings: true,
        keyboard: true,
        cursor_shape: true,
        raw_c1: true,
        tail: 0,
    };

    #[derive(Debug, Default)]
    struct Trackers {
        color: DefaultColorOscTracker,
        color_events: DefaultColorEventTracker,
        agent: AgentOscStateTracker,
        keyboard: KittyKeyboardTracker,
        cursor: DecscusrTracker,
        c1: C1XtgettcapQueryTracker,
    }

    impl Trackers {
        /// Returns what the observers reported, plus the complete tracker state.
        fn feed(&mut self, bytes: &[u8], interest: OutputInterest) -> String {
            let color = self.color.observe_if(interest, bytes);
            let title = self.agent.observe_if(interest, bytes);
            self.color_events.observe_if(interest, bytes);
            self.keyboard.observe_if(interest, bytes);
            self.cursor.observe_if(interest, bytes);
            self.c1.observe_if(interest, bytes);
            format!("{color} {title} {self:?}")
        }
    }

    fn assert_skipping_changes_nothing(chunks: &[&[u8]]) {
        let mut skipping = Trackers::default();
        let mut complete = Trackers::default();
        for chunk in chunks {
            assert_eq!(
                skipping.feed(chunk, OutputInterest::scan(chunk)),
                complete.feed(chunk, ALL),
                "chunks: {chunks:?}"
            );
        }
    }

    #[test]
    fn plain_text_styles_and_cursor_movement_concern_no_tracker() {
        let bytes =
            b"text\r\n\x1b[38;5;12mcolor\x1b[0m\x1b[4;7H\x1b[K\x1b[?25l\x1b(B\x1b[5n\xed\x95\x9c";
        assert_eq!(
            OutputInterest::scan(bytes),
            OutputInterest {
                tail: bytes.len(),
                ..Default::default()
            }
        );
    }

    #[test]
    fn skipping_matches_complete_observation_for_every_split() {
        let cases: &[&[u8]] = &[
            b"\x1b[31mred\x1b[0m\x1b]0;title\x07after\x1b[2 qshape",
            b"\x1b]11;rgb:11/22/33\x1b\\\x1b]10;?\x07\x1b[>1u\x1b[>4;2m\x1b[<u\x1bc",
            b"\x1bP+q544e\x1b\\\x1bP+q544e\x9ctext\x1b[m\x90+q544e\x9c",
            b"\x1b_Gpayload \x1b[31m ]0;no\x1b\\\x1b[=5u\x1b\x1b]2;t\x07",
            b"\x1b[3\x1b[>1u\x1b[1\x07 q\x1b[>4n\x1b[\x1b]2;inside\x07",
            "┌═┐\x1b[1m한글\x1b[0m\x1b]9;4;3;\x07 ❯ \x1b[>7u".as_bytes(),
        ];
        for &bytes in cases {
            for first in 0..=bytes.len() {
                for second in first..=bytes.len() {
                    assert_skipping_changes_nothing(&[
                        &bytes[..first],
                        &bytes[first..second],
                        &bytes[second..],
                        b"\x1b[0mtail\x1b]2;end\x07\x1b[1 q\x1b[>3u",
                    ]);
                }
            }
        }
    }

    #[test]
    fn skipping_matches_complete_observation_for_generated_streams() {
        const TOKENS: &[&[u8]] = &[
            b"\x1b",
            b"[",
            b"]",
            b"P",
            b"_",
            b"\\",
            b"\x07",
            b"\x9c",
            b"\x90",
            b"\x9d",
            b"\x98",
            b"+q",
            b"544e",
            b">",
            b"<",
            b"=",
            b"?",
            b";",
            b"1",
            b"4",
            b" ",
            b"q",
            b"u",
            b"m",
            b"n",
            b"c",
            b"H",
            b"0;t",
            b"11;?",
            b"text",
            b"\r\n",
            b"\x18",
            b"\xe2\x94\x90",
            b"\x1b[0m",
            b"\x1b]",
            b"\x1b[",
            b"\x1b[>",
            b"38;5;",
            b"\x1b[4",
        ];
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        for _ in 0..20_000 {
            let chunks: Vec<Vec<u8>> = (0..4)
                .map(|_| {
                    (0..next(9))
                        .flat_map(|_| TOKENS[next(TOKENS.len())].to_vec())
                        .collect()
                })
                .collect();
            let chunks: Vec<&[u8]> = chunks.iter().map(Vec::as_slice).collect();
            assert_skipping_changes_nothing(&chunks);
        }
    }
}
