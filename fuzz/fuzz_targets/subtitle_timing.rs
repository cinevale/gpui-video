//! Any cue times and text through the subtitle timing rules: no panic, every end at or after its start, at most
//! `MAX_SHOWN` at once, and `Normal` keeps the file's times.

#![no_main]

#[path = "../../src/subtitle_timing.rs"]
#[allow(dead_code, reason = "the library's module, used here in part")]
mod subtitle_timing;

use libfuzzer_sys::fuzz_target;
use subtitle_timing::{MAX_SHOWN, SubtitleDuration, TimedCue, retime, text_rank_ms};

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    // Cues from 20-byte chunks (start, stop, a text byte count); the rest is text.
    let (chunks, _) = rest.as_chunks::<20>();
    let mut cues: Vec<TimedCue> = chunks
        .iter()
        .map(|c| {
            let [
                a0,
                a1,
                a2,
                a3,
                a4,
                a5,
                a6,
                a7,
                b0,
                b1,
                b2,
                b3,
                b4,
                b5,
                b6,
                b7,
                t @ ..,
            ] = *c;
            TimedCue {
                start_ms: i64::from_le_bytes([a0, a1, a2, a3, a4, a5, a6, a7]),
                stop_ms: i64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7]),
                rank_ms: text_rank_ms(&String::from_utf8_lossy(&t)),
            }
        })
        .collect();
    let _ = text_rank_ms(&String::from_utf8_lossy(rest));
    cues.sort_by_key(|c| c.start_ms);
    let factor = f32::from(mode >> 2) / 4.0;
    let mode = match mode & 3 {
        0 => SubtitleDuration::Normal,
        1 => SubtitleDuration::LongerBy {
            ms: u32::from(mode) * 200,
        },
        2 => SubtitleDuration::LongerTimes { factor },
        _ => SubtitleDuration::ByText { factor },
    };
    let stops = retime(&cues, mode);
    assert_eq!(stops.len(), cues.len());
    for (c, s) in cues.iter().zip(&stops) {
        assert!(*s >= c.start_ms);
        if mode == SubtitleDuration::Normal {
            assert_eq!(*s, c.stop_ms.max(c.start_ms));
        }
    }
    if mode != SubtitleDuration::Normal {
        for c in &cues {
            let shown = cues
                .iter()
                .zip(&stops)
                .filter(|(o, s)| o.start_ms <= c.start_ms && c.start_ms < **s)
                .count();
            assert!(shown <= MAX_SHOWN, "{shown} at {}", c.start_ms);
        }
    }
});
