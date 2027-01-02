//! How long text subtitles stay: VLC's subtitle duration filter (`modules/spu/subsdelay.c`), its three modes and
//! its four rules, on cue times in milliseconds. Pure: no I/O, no `FFmpeg`; it gets cue times and text from subtitle
//! files and streams, so it takes any input without panicking (fuzzed by `fuzz/fuzz_targets/subtitle_timing.rs`).
//!
//! Where it differs from VLC on purpose: the text rank skips `<tags>`, ASS `{overrides}` and `\` escapes as VLC means
//! to (its loop looks one character ahead for `<`, dropping the letter before a tag), counts letters rather than
//! bytes, and breaks words at `\N`, `\n`, `\h` and line breaks; and "by length of text" is in milliseconds, as
//! VLC 3 computes it (VLC 4's `vlc_tick_from_sec(factor * rank)` makes a two-letter word stay five minutes).

#![forbid(unsafe_code)]

/// How long text subtitles stay.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum SubtitleDuration {
    /// As long as the file says.
    #[default]
    Normal,
    /// That many milliseconds longer each (VLC's "absolute delay"), at most [`MAX_LONGER_MS`].
    LongerBy {
        /// Milliseconds added.
        ms: u32,
    },
    /// That many times their own length (VLC's "relative to source delay"), at most [`MAX_FACTOR`].
    LongerTimes {
        /// The factor.
        factor: f32,
    },
    /// As long as their words take to read, times `factor` (VLC's "relative to source content"); a cue without
    /// text is `factor` times its own length.
    ByText {
        /// The factor.
        factor: f32,
    },
}

/// The most text subtitles shown at once (VLC's `subsdelay-overlap` default).
pub const MAX_SHOWN: usize = 3;
/// VLC's three intervals (`min-stops`, `min-start-stop`, `min-stop-start`), in ms.
pub const MIN_GAP_MS: i64 = 1000;
/// A retimed cue hides this long before its computed end (VLC: "0.1 sec less").
pub const TRIM_MS: i64 = 100;
/// The largest factor (VLC's slider: 0 to 20).
pub const MAX_FACTOR: f32 = 20.0;
/// The most a cue is made longer by: 20 s (VLC's slider in seconds).
pub const MAX_LONGER_MS: u32 = 20_000;

/// One text cue: its times in the file and its text's rank ([`text_rank_ms`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimedCue {
    /// When it starts, in ms.
    pub start_ms: i64,
    /// When it ends, in ms (before its start: treated as zero length).
    pub stop_ms: i64,
    /// How long its words take to read, in ms.
    pub rank_ms: u32,
}

/// When each cue ends under `mode`, for `cues` sorted by start: VLC's estimate, then its four rules in its order
/// (`SubsdelayEnforceDelayRules`), then the 0.1 s trim. `Normal` gives the cues' own ends. Never before a cue's start.
#[must_use]
pub fn retime(cues: &[TimedCue], mode: SubtitleDuration) -> Vec<i64> {
    if mode == SubtitleDuration::Normal {
        return cues.iter().map(|c| c.stop_ms.max(c.start_ms)).collect();
    }
    // The starts of the (up to) MAX_SHOWN cues after cue `i`.
    let next = |i: usize| {
        cues.get(i + 1..)
            .unwrap_or_default()
            .iter()
            .take(MAX_SHOWN)
            .map(|c| c.start_ms)
    };
    let mut stop: Vec<i64> = cues
        .iter()
        .map(|c| c.start_ms.saturating_add(estimate(c, mode)))
        .collect();
    // 1. Min stops interval (extend): each ends at least 1 s after the one before.
    let mut before: Option<i64> = None;
    for s in &mut stop {
        if let Some(b) = before {
            *s = (*s).max(b.saturating_add(MIN_GAP_MS));
        }
        before = Some(*s);
    }
    // 2. Min stop→start interval (fill): the first of the next MAX_SHOWN starting after this one ends; a gap under
    //    1 s to it is filled.
    for (i, s) in stop.iter_mut().enumerate() {
        if let Some(later) = next(i).find(|&start| start > *s)
            && later.saturating_sub(*s) < MIN_GAP_MS
        {
            *s = later;
        }
    }
    // 3. Min start→stop interval (cut): going through the next MAX_SHOWN while they start before this one ends, an
    //    overlap under 1 s is cut at that start.
    for (i, s) in stop.iter_mut().enumerate() {
        if let Some(cut) = next(i)
            .take_while(|&start| *s > start)
            .find(|&start| s.saturating_sub(start) < MIN_GAP_MS)
        {
            *s = cut;
        }
    }
    // 4. Max overlap (cut): a cue ends when the MAX_SHOWN-th after it starts.
    for (i, s) in stop.iter_mut().enumerate() {
        if let Some(third) = cues.get(i + MAX_SHOWN) {
            *s = (*s).min(third.start_ms);
        }
    }
    stop.iter()
        .zip(cues)
        .map(|(&s, c)| s.saturating_sub(TRIM_MS).max(c.start_ms))
        .collect()
}

/// VLC's `SubsdelayEstimateDelay`: how long `cue` shows under `mode`, in ms (never negative).
fn estimate(cue: &TimedCue, mode: SubtitleDuration) -> i64 {
    let length = cue.stop_ms.saturating_sub(cue.start_ms).max(0);
    let times = |factor: f32, ms: i64| {
        let factor = if factor.is_finite() {
            factor.clamp(0.0, MAX_FACTOR)
        } else {
            1.0
        };
        // At most 20 × i64::MAX ms, saturated by the cast.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "saturating, in range"
        )]
        let out = (f64::from(factor) * ms as f64) as i64;
        out
    };
    match mode {
        SubtitleDuration::Normal => length,
        SubtitleDuration::LongerBy { ms } => {
            length.saturating_add(i64::from(ms.min(MAX_LONGER_MS)))
        }

        SubtitleDuration::ByText { factor } if cue.rank_ms > 0 => {
            times(factor, i64::from(cue.rank_ms))
        }
        // No text to rank: its own length times the factor (VLC's fallback to "relative to source").
        SubtitleDuration::LongerTimes { factor } | SubtitleDuration::ByText { factor } => {
            times(factor, length)
        }
    }
}

/// VLC's word ranks by length (1 to 20 letters, longer counts as 20): 300 ms, then ×1.1 from the fourth letter.
const WORD_RANK: [u32; 20] = [
    300, 300, 300, 330, 363, 399, 438, 481, 529, 581, 639, 702, 772, 849, 933, 1026, 1128, 1240,
    1364, 1500,
];

fn word_rank(letters: usize) -> u32 {
    letters.checked_sub(1).map_or(0, |i| {
        WORD_RANK
            .get(i.min(WORD_RANK.len() - 1))
            .copied()
            .unwrap_or(0)
    })
}

/// How long `text` takes to read, in ms (VLC's `SubsdelayGetTextRank`): the sum of its words' ranks, words split at
/// `space , . - ? !`, line breaks and `\N \n \h`; `<tags>`, `{overrides}` and other `\` escapes skipped.
#[must_use]
pub fn text_rank_ms(text: &str) -> u32 {
    let mut rank: u32 = 0;
    let mut letters = 0usize;
    let mut chars = text.chars();
    let end_word = |letters: &mut usize, rank: &mut u32| {
        *rank = rank.saturating_add(word_rank(*letters));
        *letters = 0;
    };
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                // A line break or hard space splits words; any other escaped character is left out, as VLC leaves it.
                if let Some('N' | 'n' | 'h') = chars.next() {
                    end_word(&mut letters, &mut rank);
                }
            }
            '<' => {
                // A tag to its end (or the text's).
                for c in chars.by_ref() {
                    if c == '>' {
                        break;
                    }
                }
            }
            '{' => {
                for c in chars.by_ref() {
                    if c == '}' {
                        break;
                    }
                }
            }
            ' ' | ',' | '.' | '-' | '?' | '!' | '\n' | '\r' | '\t' => {
                end_word(&mut letters, &mut rank);
            }
            _ => letters += 1,
        }
    }
    end_word(&mut letters, &mut rank);
    rank
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(start_ms: i64, stop_ms: i64) -> TimedCue {
        TimedCue {
            start_ms,
            stop_ms,
            rank_ms: 0,
        }
    }

    /// The rules alone: cues whose estimate is their own length (×1), without the trim.
    fn rules(cues: &[(i64, i64)]) -> Vec<i64> {
        let cues: Vec<TimedCue> = cues.iter().map(|&(a, b)| cue(a, b)).collect();
        retime(&cues, SubtitleDuration::LongerTimes { factor: 1.0 })
            .iter()
            .map(|s| s + TRIM_MS)
            .collect()
    }

    #[test]
    fn words_rank_by_their_length_as_vlc() {
        assert_eq!(text_rank_ms("Hi"), 300);
        // Two five-letter words, the full stop ending the second.
        assert_eq!(text_rank_ms("Hello there."), 363 + 363);
        assert_eq!(text_rank_ms("Wonderful"), 529);
        assert_eq!(text_rank_ms(&"a".repeat(30)), 1500, "capped at 20 letters");
        assert_eq!(text_rank_ms("<i>Hi</i>"), 300, "tags skipped");
        assert_eq!(text_rank_ms("{\\an8}Hi"), 300, "ASS overrides skipped");
        assert_eq!(
            text_rank_ms("one\\Ntwo"),
            300 + 300,
            "a line break splits words"
        );
        assert_eq!(
            text_rank_ms("\\{Hi"),
            300,
            "an escaped character is left out"
        );
        assert_eq!(text_rank_ms("héllo"), 363, "letters, not bytes");
        assert_eq!(text_rank_ms(""), 0);
        assert_eq!(text_rank_ms("  , . !"), 0);
        assert_eq!(text_rank_ms("<unclosed"), 0);
    }

    #[test]
    fn each_mode_estimates_as_vlc() {
        let one = [cue(0, 1000)];
        // The trim: each ends 100 ms before its computed stop.
        assert_eq!(
            retime(&one, SubtitleDuration::LongerBy { ms: 1000 }),
            [1900]
        );
        assert_eq!(
            retime(&one, SubtitleDuration::LongerTimes { factor: 2.0 }),
            [1900]
        );
        let hi = [TimedCue {
            start_ms: 0,
            stop_ms: 200,
            rank_ms: text_rank_ms("Hi"),
        }];
        assert_eq!(retime(&hi, SubtitleDuration::ByText { factor: 1.0 }), [200]);
        // No text: the factor times its own length.
        assert_eq!(
            retime(&one, SubtitleDuration::ByText { factor: 1.5 }),
            [1400]
        );
        assert_eq!(
            retime(&one, SubtitleDuration::Normal),
            [1000],
            "as the file says"
        );
    }

    #[test]
    fn rule_1_a_later_cue_ends_at_least_a_second_after_the_one_before() {
        // [0 ........ 3000]
        //     [500 .. 2000]        → extended to 4000
        assert_eq!(rules(&[(0, 3000), (500, 2000)]), [3000, 4000]);
    }

    #[test]
    fn rule_2_a_gap_under_a_second_is_filled() {
        // [0 .. 1000]   [1500 .. 3000]   → the first runs on to 1500
        assert_eq!(rules(&[(0, 1000), (1500, 3000)]), [1500, 3000]);
        // A gap of a second or more stays.
        assert_eq!(rules(&[(0, 1000), (2000, 3500)]), [1000, 3500]);
    }

    #[test]
    fn rule_3_an_overlap_under_a_second_is_cut() {
        // [0 ...... 2500]
        //        [2000 ...... 4000]  → the first ends at 2000
        assert_eq!(rules(&[(0, 2500), (2000, 4000)]), [2000, 4000]);
        // An overlap of a second or more stays (rule 1 then keeps the later one 1 s after).
        assert_eq!(rules(&[(0, 3500), (2000, 5000)]), [3500, 5000]);
    }

    #[test]
    fn rule_4_a_cue_ends_when_the_third_after_it_starts() {
        // Four long cues a second apart: at most three at once.
        let out = rules(&[(0, 20_000), (1000, 21_000), (2000, 22_000), (3000, 23_000)]);
        assert_eq!(out[0], 3000, "{out:?}");
    }

    #[test]
    fn hostile_numbers_do_not_panic() {
        let cues = [
            cue(i64::MAX - 5, i64::MIN),
            cue(i64::MAX, i64::MAX),
            cue(i64::MIN, i64::MAX),
        ];
        for mode in [
            SubtitleDuration::LongerBy { ms: u32::MAX },
            SubtitleDuration::LongerTimes { factor: f32::NAN },
            SubtitleDuration::LongerTimes {
                factor: f32::INFINITY,
            },
            SubtitleDuration::ByText { factor: -3.0 },
        ] {
            let _ = retime(&cues, mode);
        }
    }

    mod properties {
        use super::super::*;
        use proptest::prelude::*;

        fn cues() -> impl Strategy<Value = Vec<TimedCue>> {
            prop::collection::vec((0i64..600_000, 0i64..20_000, 0u32..10_000), 0..40).prop_map(
                |mut v| {
                    v.sort_by_key(|c| c.0);
                    v.into_iter()
                        .map(|(start_ms, len, rank_ms)| TimedCue {
                            start_ms,
                            stop_ms: start_ms + len,
                            rank_ms,
                        })
                        .collect()
                },
            )
        }

        fn mode() -> impl Strategy<Value = SubtitleDuration> {
            prop_oneof![
                Just(SubtitleDuration::Normal),
                (0u32..30_000).prop_map(|ms| SubtitleDuration::LongerBy { ms }),
                (0.0f32..25.0).prop_map(|factor| SubtitleDuration::LongerTimes { factor }),
                (0.0f32..25.0).prop_map(|factor| SubtitleDuration::ByText { factor }),
            ]
        }

        proptest! {
            #[test]
            fn every_end_is_after_its_start_and_nothing_is_lost(cues in cues(), mode in mode()) {
                let stops = retime(&cues, mode);
                prop_assert_eq!(stops.len(), cues.len());
                for (c, s) in cues.iter().zip(&stops) {
                    prop_assert!(*s >= c.start_ms);
                }
            }

            #[test]
            fn normal_keeps_the_files_times(cues in cues()) {
                let stops = retime(&cues, SubtitleDuration::Normal);
                let own: Vec<i64> = cues.iter().map(|c| c.stop_ms).collect();
                prop_assert_eq!(stops, own);
            }

            #[test]
            fn at_most_three_show_at_once(cues in cues(), mode in mode()) {
                prop_assume!(mode != SubtitleDuration::Normal);
                let stops = retime(&cues, mode);
                for c in &cues {
                    let t = c.start_ms;
                    let shown = cues.iter().zip(&stops).filter(|(c, s)| c.start_ms <= t && t < **s).count();
                    prop_assert!(shown <= MAX_SHOWN, "{} at {}", shown, t);
                }
            }

            #[test]
            fn any_text_ranks_without_panicking(text in ".{0,300}") {
                let _ = text_rank_ms(&text);
            }
        }
    }
}
