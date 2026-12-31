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

/// How far past the playhead the recording reads, as mpv's demuxer cache would have read ahead: what's recorded
/// when recording stops.
const AHEAD: Duration = Duration::from_secs(10);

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
    thread: Option<JoinHandle<Result<(), String>>>,
    path: PathBuf,
}

impl Recorder {
    /// Starts recording `location` (what lumina plays) from `from` into `path`. A `<path>.part` left by a
    /// recording that never finished is replaced.
    pub(crate) fn start(
        location: String,
        from: Duration,
        path: &Path,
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
                    let written = remux(&location, from, &part, format, &stop, &playhead);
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

    /// Where playback is: the recording reads up to `AHEAD` past it.
    pub(crate) fn playhead(&self, position: Duration) {
        self.playhead.store(micros(position), Ordering::Relaxed);
    }

    /// Tells the writer to stop at its next packet, without waiting for it.
    pub(crate) fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// Stops, finishes the file and renames it into place.
    pub(crate) fn stop(mut self) -> Result<PathBuf, RecordError> {
        self.finish()?;
        Ok(self.path.clone())
    }

    fn finish(&mut self) -> Result<(), RecordError> {
        self.stop.store(true, Ordering::Release);
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        thread
            .join()
            .map_err(|_| RecordError::Write("the recording thread panicked".into()))?
            .map_err(RecordError::Write)?;
        let part = part_path(&self.path);
        std::fs::rename(&part, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&part);
            RecordError::Write(format!("rename: {e}"))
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

/// The writer thread: copies every audio, video and subtitle packet from `from` into `part` until stopped or at
/// the end, then writes the trailer and syncs the file.
fn remux(
    location: &str,
    from: Duration,
    part: &Path,
    format: &str,
    stop: &Arc<AtomicBool>,
    playhead: &AtomicU64,
) -> Result<(), String> {
    ffmpeg::init().map_err(|e| e.to_string())?;
    // shortcut: a second open of the source, as for subtitles: lumina's demuxer doesn't hand out its packets, so
    // a network source is fetched again. Tee lumina's packets when it can.
    let interrupt = Arc::clone(stop);
    let mut input =
        ffmpeg::format::input_with_interrupt(location, move || interrupt.load(Ordering::Acquire))
            .map_err(|e| format!("open: {e}"))?;
    let mut output = ffmpeg::format::output_as(part, format).map_err(|e| format!("create: {e}"))?;
    // Input stream index -> (output index, input time base); streams of other kinds (data, attachments) are left
    // out, as muxers refuse many of them.
    let mut map: Vec<Option<(usize, ffmpeg::Rational)>> = Vec::new();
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
    output.set_metadata(input.metadata().to_owned());
    output
        .write_header()
        .map_err(|e| format!("header (a stream this container can't hold?): {e}"))?;
    let origin = crate::subtitles::origin_ms(&input).max(0) * 1000;
    if !from.is_zero() {
        let target = i64::try_from(from.as_micros()).unwrap_or(i64::MAX) + origin;
        // A source that can't seek is recorded from where it is.
        let _ = input.seek(target, ..target);
    }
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
        let Some(&Some((index, base))) = map.get(packet.stream()) else {
            continue;
        };
        let at = packet
            .dts()
            .or(packet.pts())
            .map(|t| ticks_to_micros(t, base).saturating_sub(origin));
        packet.rescale_ts(
            base,
            output
                .stream(index)
                .map_or(base, |stream| stream.time_base()),
        );
        packet.set_stream(index);
        packet.set_position(-1);
        packet
            .write_interleaved(&mut output)
            .map_err(|e| format!("write: {e}"))?;
        // Up to AHEAD past the playhead; then wait for playback to move on (or for stop, seen within 50 ms).
        if let Some(at) = at.and_then(|at| u64::try_from(at).ok()) {
            while at
                > playhead
                    .load(Ordering::Relaxed)
                    .saturating_add(micros(AHEAD))
                && !stop.load(Ordering::Acquire)
            {
                std::thread::park_timeout(Duration::from_millis(50));
            }
        }
    }
    output
        .write_trailer()
        .map_err(|e| format!("trailer: {e}"))?;
    drop(output);
    // On disk before it's renamed into place: a crash after the rename leaves a whole file.
    std::fs::File::open(part)
        .and_then(|file| file.sync_all())
        .map_err(|e| format!("sync: {e}"))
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
    /// Waits for the file to be finished and in place; returns where it is.
    ///
    /// # Errors
    /// [`RecordError::Write`] if writing failed; nothing is left behind then.
    pub fn wait(self) -> Result<PathBuf, RecordError> {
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
