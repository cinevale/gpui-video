//! Recording what's playing to a file (mpv's `stream-record`): the source's packets remuxed, not re-encoded,
//! from the position recording starts at. Written to `<file>.part` and renamed when finished, so a recording cut
//! short (a crash, a kill) never looks like a complete file.
//!
//! Thread: one writer thread per recording, owned by [`Recorder`] and joined in [`Recorder::stop`] or its `Drop`.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use ffmpeg_next as ffmpeg;

use crate::ff;

/// How many packets of other tracks are kept while waiting for the first keyframe (seconds of sound and subtitles).
const HELD: usize = 4_096;

/// What a finished recording holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// The file, and how long it plays (from its first keyframe to its last packet).
    Saved {
        /// Where it is.
        path: PathBuf,
        /// How long it plays.
        length: Duration,
    },
    /// Nothing was caught (it stopped before a video keyframe came): no file is left.
    Nothing,
}

/// Why a recording couldn't start or finish.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum RecordError {
    /// The file name's extension doesn't name a container we write: `.mkv`, `.mka`, `.webm`, `.mp4`, `.m4v`,
    /// `.mov`, `.ts`.
    #[error("record to a .mkv, .webm, .mp4, .mov or .ts file")]
    Format,
    /// Recording or finishing the file failed; the partial `.part` file was removed.
    #[error("the recording failed: {0}")]
    Write(String),
}

/// The muxer for `path`'s extension.
fn format_for(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "mkv" | "mka" => "matroska",
        "webm" => "webm",
        "mp4" | "m4v" => "mp4",
        "mov" => "mov",
        "ts" => "mpegts",
        _ => return None,
    })
}

/// `<path>.part`, beside it.
fn part_path(path: &Path) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(".part");
    PathBuf::from(name)
}

/// A recording in progress.
pub(crate) struct Recorder {
    stop: Arc<AtomicBool>,
    playhead: Arc<AtomicU64>,
    thread: Option<JoinHandle<Result<Option<Duration>, String>>>,
    path: PathBuf,
}

impl Recorder {
    /// Starts recording `location` (what lumina plays) from `from` into `path`. A `<path>.part` left by a
    /// recording that never finished is replaced.
    pub(crate) fn start(
        location: String,
        from: Duration,
        path: &Path,
        network: crate::network::NetworkOptions,
    ) -> Result<Self, RecordError> {
        let format = format_for(path).ok_or(RecordError::Format)?;
        if path.to_str().is_none_or(|p| p.contains('\0')) {
            return Err(RecordError::Write("the path isn't valid UTF-8".into()));
        }
        let part = part_path(path);
        let stop = Arc::new(AtomicBool::new(false));
        let playhead = Arc::new(AtomicU64::new(micros(from)));
        let thread = {
            let (stop, playhead) = (Arc::clone(&stop), Arc::clone(&playhead));
            std::thread::Builder::new()
                .name("gpui-video record".into())
                .spawn(move || {
                    let written = remux(&location, from, &part, format, &network, &stop, &playhead);
                    if written.is_err() {
                        // Nothing half-written stays behind; a missing file is fine.
                        let _ = std::fs::remove_file(&part);
                    }
                    written
                })
                .map_err(|e| RecordError::Write(e.to_string()))?
        };
        Ok(Self {
            stop,
            playhead,
            thread: Some(thread),
            path: path.to_path_buf(),
        })
    }

    /// Where playback is: the recording writes up to it.
    pub(crate) fn playhead(&self, position: Duration) {
        self.playhead.store(micros(position), Ordering::Relaxed);
    }

    /// Tells the writer to stop at its next packet, without waiting for it.
    pub(crate) fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// Stops, finishes the file and renames it into place (or removes it when nothing was caught).
    pub(crate) fn stop(mut self) -> Result<Recorded, RecordError> {
        self.finish()
    }

    fn finish(&mut self) -> Result<Recorded, RecordError> {
        self.stop.store(true, Ordering::Release);
        let Some(thread) = self.thread.take() else {
            return Ok(Recorded::Nothing);
        };
        let length = thread
            .join()
            .map_err(|_| RecordError::Write("the recording thread panicked".into()))?
            .map_err(RecordError::Write)?;
        let part = part_path(&self.path);
        let Some(length) = length else {
            // Ours, header only; a missing file is fine.
            let _ = std::fs::remove_file(&part);
            return Ok(Recorded::Nothing);
        };
        std::fs::rename(&part, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&part);
            RecordError::Write(format!("rename: {e}"))
        })?;
        Ok(Recorded::Saved {
            path: self.path.clone(),
            length,
        })
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Dropped without stop(): the recording is finished all the same; a failure has nobody to tell.
        let _ = self.finish();
    }
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// The writer thread: copies the audio, video and subtitle packets into `part` from the first video keyframe at or
/// after `from` (every track shifted to start at zero), each once the playhead has passed it, until stopped or at
/// the end; then writes the trailer and syncs the file. Returns the length written, or `None` when no keyframe came
/// (nothing caught). A live stream or a source that can't seek (a second connection: no common clock with what
/// plays) is recorded as it arrives, from its first keyframe. An HLS master playlist is recorded from its best
/// quality's own playlist.
fn remux(
    location: &str,
    from: Duration,
    part: &Path,
    format: &str,
    network: &crate::network::NetworkOptions,
    stop: &Arc<AtomicBool>,
    playhead: &AtomicU64,
) -> Result<Option<Duration>, String> {
    ffmpeg::init().map_err(|e| e.to_string())?;
    // shortcut: a second open of the source, as for subtitles: lumina's demuxer doesn't hand out its packets, so
    // a network source is fetched again. Tee lumina's packets when it can.
    let interrupt = Arc::clone(stop);
    let location = &quality_to_record(location);
    let options = lumina_video_core::ffmpeg_media::open_dictionary(location, network);
    let mut input = match ffmpeg::format::input_with_interrupt_and_dictionary(
        location,
        move || interrupt.load(Ordering::Acquire),
        options,
    ) {
        Ok(input) => input,
        // Stopped while the source was opening: nothing was caught.
        Err(_) if stop.load(Ordering::Acquire) => return Ok(None),
        Err(e) => return Err(format!("open: {e}")),
    };
    let mut output = ffmpeg::format::output_as(part, format).map_err(|e| format!("create: {e}"))?;
    let map = map_streams(&input, &mut output)?;
    output.set_metadata(input.metadata().to_owned());
    output
        .write_header()
        .map_err(|e| format!("header (a stream this container can't hold?): {e}"))?;
    let origin = crate::subtitles::origin_ms(&input).max(0) * 1000;
    let has_video = input
        .streams()
        .any(|s| s.parameters().medium() == ffmpeg::media::Type::Video);
    // Seek to the keyframe before `from`, then skip to the one at or after it. A source that can't seek is
    // recorded as it arrives.
    let live = input.duration() <= 0;
    let paced = starts_at_the_position(live, from.is_zero(), || {
        let target = i64::try_from(from.as_micros()).unwrap_or(i64::MAX) + origin;
        input.seek(target, ..target).is_ok()
    });
    let from_us = if paced {
        i64::try_from(from.as_micros()).unwrap_or(i64::MAX)
    } else {
        0
    };
    // Where the written file starts (µs on the source's clock, after `origin`), once its first keyframe came; and
    // where its last packet ends.
    let mut start: Option<i64> = None;
    let mut end = 0_i64;
    // Other tracks' packets read before the keyframe (a muxer stores sound up to a second ahead of the picture):
    // kept until it comes, then the ones from it on are written. At most HELD, the oldest dropped.
    let mut held: std::collections::VecDeque<(i64, ffmpeg::Packet)> =
        std::collections::VecDeque::new();
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let mut packet = ffmpeg::Packet::empty();
        match packet.read(&mut input) {
            Ok(()) => {}
            Err(ffmpeg::Error::Eof) => break,
            Err(_) if stop.load(Ordering::Acquire) => break,
            Err(e) => return Err(format!("read: {e}")),
        }
        let Some(&Some((_, base))) = map.get(packet.stream()) else {
            continue;
        };
        let Some(at) = packet
            .dts()
            .or(packet.pts())
            .map(|t| ticks_to_micros(t, base).saturating_sub(origin))
        else {
            continue;
        };
        // Nothing past the playhead is written, so the file ends where recording stopped.
        if paced && !wait_for_playhead(at, playhead, stop) {
            break;
        }
        if let Some(start_at) = start {
            // Other tracks' packets from before the file's start are left out.
            if at >= start_at {
                write_packet(&mut output, &map, packet, at, start_at, origin, &mut end)?;
            }
            continue;
        }
        let video = input
            .stream(packet.stream())
            .is_some_and(|s| s.parameters().medium() == ffmpeg::media::Type::Video);
        // The first video keyframe at or after the press (any packet there for a file without video).
        if at < from_us || (has_video && !(video && packet.is_key())) {
            if !video && at >= from_us {
                if held.len() == HELD {
                    held.pop_front();
                }
                held.push_back((at, packet));
            }
            continue;
        }
        start = Some(at);
        write_packet(&mut output, &map, packet, at, at, origin, &mut end)?;
        for (held_at, held_packet) in held.drain(..) {
            if held_at >= at {
                write_packet(
                    &mut output,
                    &map,
                    held_packet,
                    held_at,
                    at,
                    origin,
                    &mut end,
                )?;
            }
        }
    }
    finish_file(output, part)?;
    Ok(start.map(|start_at| {
        Duration::from_micros(u64::try_from(end.saturating_sub(start_at)).unwrap_or(0))
    }))
}

/// How long the recorder waits for a master playlist's list of qualities.
const QUALITIES_DEADLINE: Duration = Duration::from_secs(5);

/// What to open to record `location`: an HLS master playlist's best quality's own playlist (one picture and sound,
/// opened in a second: `FFmpeg`'s HLS opened every quality in turn, over 20 s on a live channel, and wrote them all),
/// else `location` itself (also when the qualities can't be read).
fn quality_to_record(location: &str) -> String {
    lumina_video_core::network::fetch_variants_within(location, QUALITIES_DEADLINE)
        .into_iter()
        .filter(|v| {
            v.uri
                .as_deref()
                .is_some_and(|u| u.starts_with("http://") || u.starts_with("https://"))
        })
        .max_by_key(|v| v.bitrate)
        .and_then(|v| v.uri)
        .unwrap_or_else(|| location.to_owned())
}

/// Whether the file starts where the press was, paced by the playhead: not on a live stream (this second
/// connection's clock isn't the player's: it waited until its own clock reached the player's position, so the later
/// the press, the longer nothing was caught), else from the start, or where a seek there lands.
fn starts_at_the_position(live: bool, from_start: bool, seek: impl FnOnce() -> bool) -> bool {
    !live && (from_start || seek())
}

/// Writes `packet` (at `at` µs) shifted so the file starts at `start_at`; moves `end` to where it ends.
fn write_packet(
    output: &mut ffmpeg::format::context::Output,
    map: &StreamMap,
    mut packet: ffmpeg::Packet,
    at: i64,
    start_at: i64,
    origin: i64,
    end: &mut i64,
) -> Result<(), String> {
    let Some(&Some((index, base))) = map.get(packet.stream()) else {
        return Ok(());
    };
    let duration_us = ticks_to_micros(packet.duration(), base).max(0);
    *end = (*end).max(at.saturating_add(duration_us));
    // Every track shifted so the file starts at zero.
    let shift = micros_to_ticks(start_at.saturating_add(origin), base);
    packet.set_pts(packet.pts().map(|t| t.saturating_sub(shift)));
    packet.set_dts(packet.dts().map(|t| t.saturating_sub(shift)));
    packet.rescale_ts(
        base,
        output
            .stream(index)
            .map_or(base, |stream| stream.time_base()),
    );
    packet.set_stream(index);
    packet.set_position(-1);
    packet
        .write_interleaved(output)
        .map_err(|e| format!("write: {e}"))
}

/// Ends the file: the trailer, then synced, so a crash after the rename leaves a whole file.
fn finish_file(mut output: ffmpeg::format::context::Output, part: &Path) -> Result<(), String> {
    output
        .write_trailer()
        .map_err(|e| format!("trailer: {e}"))?;
    drop(output);
    std::fs::File::open(part)
        .and_then(|file| file.sync_all())
        .map_err(|e| format!("sync: {e}"))
}

fn micros_to_ticks(us: i64, base: ffmpeg::Rational) -> i64 {
    let (num, den) = (i128::from(base.numerator()), i128::from(base.denominator()));
    if num == 0 {
        return 0;
    }
    i64::try_from(i128::from(us) * den / (num * 1_000_000)).unwrap_or(i64::MAX)
}

/// Adds an output stream for each audio, video and subtitle stream of `input`: input stream index -> (output index,
/// input time base). Streams of other kinds (data, attachments) are left out, as muxers refuse many of them.
type StreamMap = Vec<Option<(usize, ffmpeg::Rational)>>;

fn map_streams(
    input: &ffmpeg::format::context::Input,
    output: &mut ffmpeg::format::context::Output,
) -> Result<StreamMap, String> {
    let mut map: StreamMap = Vec::new();
    for stream in input.streams() {
        let medium = stream.parameters().medium();
        if !matches!(
            medium,
            ffmpeg::media::Type::Video | ffmpeg::media::Type::Audio | ffmpeg::media::Type::Subtitle
        ) {
            map.push(None);
            continue;
        }
        let mut out = output
            .add_stream(ffmpeg::encoder::find(ffmpeg::codec::Id::None))
            .map_err(|e| e.to_string())?;
        out.set_parameters(stream.parameters());
        ff::clear_codec_tag(&mut out);
        map.push(Some((out.index(), stream.time_base())));
    }
    Ok(map)
}

/// Waits until the playhead passes `at` (µs), or recording stops (seen within 50 ms); false when it stopped.
fn wait_for_playhead(at: i64, playhead: &AtomicU64, stop: &AtomicBool) -> bool {
    while at > i64::try_from(playhead.load(Ordering::Relaxed)).unwrap_or(i64::MAX) {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        std::thread::park_timeout(Duration::from_millis(50));
    }
    !stop.load(Ordering::Acquire)
}

fn ticks_to_micros(ticks: i64, base: ffmpeg::Rational) -> i64 {
    let (num, den) = (i128::from(base.numerator()), i128::from(base.denominator()));
    if den == 0 {
        return 0;
    }
    i64::try_from(i128::from(ticks) * num * 1_000_000 / den).unwrap_or(i64::MAX)
}

/// A recording told to stop, still finishing (its last packets, the trailer, the sync and the rename): from
/// [`crate::Player::take_recording`]. [`Send`], so the owner can wait for it off the UI thread. Dropped without
/// [`RecordingFinish::wait`], it's finished all the same.
pub struct RecordingFinish(pub(crate) Recorder);

impl RecordingFinish {
    /// Waits for the file to be finished and in place; returns where it is and how long it plays, or that nothing
    /// was caught (no file then).
    ///
    /// # Errors
    /// [`RecordError::Write`] if writing failed; nothing is left behind then.
    pub fn wait(self) -> Result<Recorded, RecordError> {
        self.0.stop()
    }
}

impl std::fmt::Debug for RecordingFinish {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RecordingFinish")
            .field(&self.0.path)
            .finish()
    }
}

#[cfg(test)]
mod tests {

    /// Regression: a live stream was recorded from where the player was, on the recorder's own clock: pressed a minute
    /// in, it caught nothing for a minute ("Nothing could be recorded").
    #[test]
    fn a_live_stream_records_from_its_first_keyframe_not_the_players_position() {
        assert!(
            !starts_at_the_position(true, false, || true),
            "live: as it arrives"
        );
        assert!(
            !starts_at_the_position(true, true, || true),
            "live from the start too"
        );
        assert!(
            starts_at_the_position(false, false, || true),
            "a file: from the press"
        );
        assert!(
            !starts_at_the_position(false, false, || false),
            "a file that can't seek: as it arrives"
        );
        assert!(
            starts_at_the_position(false, true, || false),
            "a file from the start"
        );
    }

    use super::*;

    #[test]
    fn the_extension_picks_the_container() {
        assert_eq!(format_for(Path::new("a/b.MKV")), Some("matroska"));
        assert_eq!(format_for(Path::new("b.mp4")), Some("mp4"));
        assert_eq!(format_for(Path::new("b.txt")), None);
        assert_eq!(format_for(Path::new("b")), None);
        assert_eq!(
            part_path(Path::new("/x/rec.mkv")),
            Path::new("/x/rec.mkv.part")
        );
    }
}
