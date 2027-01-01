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
use lumina_video_core::media_backend::{
    ContainerInfo, DemuxerProvider, Packet, StreamInfo, StreamKind,
};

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
    /// Starts recording `url` as lumina plays it, through `provider` (the player's own), from `from` into `path`.
    /// A `<path>.part` left by a recording that never finished is replaced.
    pub(crate) fn start(
        url: String,
        provider: Arc<dyn DemuxerProvider>,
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
                    let written = remux(
                        &url,
                        provider.as_ref(),
                        from,
                        &part,
                        format,
                        &stop,
                        &playhead,
                    );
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
/// (nothing caught).
///
/// It reads the player's own source: one more demuxer from the provider lumina plays through (the network cache,
/// the HLS engine's segments, a torrent's bytes), so a stream is never fetched twice and the recording keeps the
/// player's clock (a live stream starts where the press was). An adaptive stream's qualities go to one picture
/// stream: it follows the quality fetched, set up for the one at the first keyframe.
fn remux(
    url: &str,
    provider: &dyn DemuxerProvider,
    from: Duration,
    part: &Path,
    format: &str,
    stop: &Arc<AtomicBool>,
    playhead: &AtomicU64,
) -> Result<Option<Duration>, String> {
    ffmpeg::init().map_err(|e| e.to_string())?;
    // The stop flag is this reader's cancel: a read waiting on a live stream ends when recording stops.
    let mut input = match provider.open_cancellable(url, Arc::clone(stop)) {
        Ok(input) => input,
        Err(_) if stop.load(Ordering::Acquire) => return Ok(None),
        Err(e) => return Err(format!("open: {e}")),
    };
    let info = input.info().clone();
    let origin = i64::try_from(info.origin().as_micros()).unwrap_or(0);
    let variants = variant_videos(&info);
    let has_video = info.streams.iter().any(|s| s.kind == StreamKind::Video);
    let from_us = i64::try_from(from.as_micros()).unwrap_or(i64::MAX);
    if !from.is_zero() {
        // A seek that fails (a source that can't) reads on from where it is: packets before `from` are skipped.
        let _ = input.seek(from.saturating_add(info.origin()));
    }
    // Set up now, so a container that can't hold a stream is refused at once; an adaptive stream's at the first
    // keyframe (which quality plays is known then).
    let mut file = if variants.is_empty() {
        Some(File::open(&info, &variants, 0, part, format)?)
    } else {
        None
    };
    // Other tracks' packets read before the keyframe (a muxer stores sound up to a second ahead of the picture):
    // kept until it comes, then the ones from it on are written. At most HELD, the oldest dropped.
    let mut held: std::collections::VecDeque<(i64, usize, ffmpeg::Packet)> =
        std::collections::VecDeque::new();
    while !stop.load(Ordering::Acquire) {
        let packet = match input.read() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(_) if stop.load(Ordering::Acquire) => break,
            Err(e) => return Err(format!("read: {e}")),
        };
        let Some((stream, ff_packet)) = recordable(&info, &packet) else {
            continue;
        };
        let Some(at) = packet
            .dts
            .or(packet.pts)
            .map(|t| ticks_to_micros(t, rational(stream.time_base)).saturating_sub(origin))
        else {
            continue;
        };
        // Nothing past the playhead is written, so the file ends where recording stopped.
        if !wait_for_playhead(at, playhead, stop) {
            break;
        }
        if let Some(File {
            start_at: Some(start_at),
            ..
        }) = file
        {
            // Other tracks' packets from before the file's start are left out.
            if at >= start_at
                && let Some(file) = file.as_mut()
            {
                file.write(&info, ff_packet.clone(), packet.stream, at, origin)?;
            }
            continue;
        }
        let video = stream.kind == StreamKind::Video;
        // The first video keyframe at or after the press (any packet there for a file without video).
        if at < from_us || (has_video && !(video && packet.keyframe)) {
            if !video && at >= from_us {
                if held.len() == HELD {
                    held.pop_front();
                }
                held.push_back((at, packet.stream, ff_packet.clone()));
            }
            continue;
        }
        let mut opened = match file.take() {
            Some(file) => file,
            None => File::open(&info, &variants, packet.stream, part, format)?,
        };
        opened.start_at = Some(at);
        opened.end = at;
        opened.write(&info, ff_packet.clone(), packet.stream, at, origin)?;
        for (held_at, index, held_packet) in held.drain(..) {
            if held_at >= at {
                opened.write(&info, held_packet, index, held_at, origin)?;
            }
        }
        file = Some(opened);
    }
    // No keyframe came: nothing caught (the file, header only, is removed).
    let Some((file, start_at)) = file.and_then(|f| f.start_at.map(|at| (f, at))) else {
        return Ok(None);
    };
    let length = file.end.saturating_sub(start_at);
    finish_file(file.output, part)?;
    Ok(Some(Duration::from_micros(
        u64::try_from(length).unwrap_or(0),
    )))
}

/// A packet's stream and `FFmpeg` packet, when it's a picture, sound or subtitles from an `FFmpeg` demuxer.
fn recordable<'a>(
    info: &'a ContainerInfo,
    packet: &'a Packet,
) -> Option<(&'a StreamInfo, &'a ffmpeg::Packet)> {
    let stream = info.streams.get(packet.stream)?;
    if !matches!(
        stream.kind,
        StreamKind::Video | StreamKind::Audio | StreamKind::Subtitle
    ) {
        return None;
    }
    Some((
        stream,
        lumina_video_core::ffmpeg_media::ffmpeg_packet(packet)?,
    ))
}

/// The file being written: from its first keyframe (at `start_at` µs, once it came) to where its last packet ends.
struct File {
    output: ffmpeg::format::context::Output,
    map: StreamMap,
    start_at: Option<i64>,
    end: i64,
}

impl File {
    /// Creates `part` with an output stream for each recorded stream (see [`map_streams`]) and writes its header.
    fn open(
        info: &ContainerInfo,
        variants: &[usize],
        first: usize,
        part: &Path,
        format: &str,
    ) -> Result<Self, String> {
        let mut output =
            ffmpeg::format::output_as(part, format).map_err(|e| format!("create: {e}"))?;
        let map = map_streams(info, variants, first, &mut output)?;
        output
            .write_header()
            .map_err(|e| format!("header (a stream this container can't hold?): {e}"))?;
        Ok(Self {
            output,
            map,
            start_at: None,
            end: 0,
        })
    }

    /// Writes `packet` (of source stream `index`, at `at` µs) shifted so the file starts at zero.
    fn write(
        &mut self,
        info: &ContainerInfo,
        mut packet: ffmpeg::Packet,
        index: usize,
        at: i64,
        origin: i64,
    ) -> Result<(), String> {
        let (Some(&Some(out)), Some(stream)) = (self.map.get(index), info.streams.get(index))
        else {
            return Ok(());
        };
        let base = rational(stream.time_base);
        let duration_us = ticks_to_micros(packet.duration(), base).max(0);
        self.end = self.end.max(at.saturating_add(duration_us));
        let shift = micros_to_ticks(self.start_at.unwrap_or(at).saturating_add(origin), base);
        packet.set_pts(packet.pts().map(|t| t.saturating_sub(shift)));
        packet.set_dts(packet.dts().map(|t| t.saturating_sub(shift)));
        let out_base = self.output.stream(out).map_or(base, |s| s.time_base());
        packet.rescale_ts(base, out_base);
        packet.set_stream(out);
        packet.set_position(-1);
        packet
            .write_interleaved(&mut self.output)
            .map_err(|e| format!("write: {e}"))
    }
}

/// An adaptive stream's variant pictures (each quality's video, one picture stream in the file); empty otherwise.
fn variant_videos(info: &ContainerInfo) -> Vec<usize> {
    if info.programs.len() < 2 || info.programs.iter().all(|p| p.bit_rate == 0) {
        return Vec::new();
    }
    info.programs
        .iter()
        .flat_map(|p| p.streams.iter().copied())
        .filter(|&i| {
            info.streams
                .get(i)
                .is_some_and(|s| s.kind == StreamKind::Video)
        })
        .collect()
}

fn rational((num, den): (i32, i32)) -> ffmpeg::Rational {
    ffmpeg::Rational::new(num, den)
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

/// Source stream index -> output stream index: an output stream for each audio, video and subtitle stream, except
/// that an adaptive stream's variant pictures (`variants`) share one, set up from `first` (the quality playing at
/// the first keyframe). Streams of other kinds (data, attachments) are left out, as muxers refuse many of them.
type StreamMap = Vec<Option<usize>>;

fn map_streams(
    info: &ContainerInfo,
    variants: &[usize],
    first: usize,
    output: &mut ffmpeg::format::context::Output,
) -> Result<StreamMap, String> {
    let mut map: StreamMap = vec![None; info.streams.len()];
    let mut picture: Option<usize> = None;
    let add = |output: &mut ffmpeg::format::context::Output,
               index: usize|
     -> Result<Option<usize>, String> {
        let Some(params) = info
            .streams
            .get(index)
            .and_then(lumina_video_core::ffmpeg_media::ffmpeg_parameters)
        else {
            return Ok(None);
        };
        let mut out = output
            .add_stream(ffmpeg::encoder::find(ffmpeg::codec::Id::None))
            .map_err(|e| e.to_string())?;
        out.set_parameters(params);
        ff::clear_codec_tag(&mut out);
        Ok(Some(out.index()))
    };
    for stream in &info.streams {
        if !matches!(
            stream.kind,
            StreamKind::Video | StreamKind::Audio | StreamKind::Subtitle
        ) {
            continue;
        }
        let slot = if variants.contains(&stream.index) {
            if picture.is_none() {
                let source = if variants.contains(&first) {
                    first
                } else {
                    stream.index
                };
                picture = add(output, source)?;
            }
            picture
        } else {
            add(output, stream.index)?
        };
        if let Some(entry) = map.get_mut(stream.index) {
            *entry = slot;
        }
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
