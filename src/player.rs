//! `Player`: the playback API the app uses, over lumina-video's `CorePlayer`.
//!
//! Pull model: the owner calls [`Player::poll`] every repaint; it finishes opening, applies the start/end range,
//! and hands out a frame when a new one is due (lumina's scheduler keeps audio as the master clock).

#![forbid(unsafe_code)]

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lumina_video_core::colour::ColourInfo;
use lumina_video_core::ffmpeg_media;

use crate::network::{Failure, FailureKind, NetworkOptions};

/// The highest volume: twice the source's own level (lumina's, as VLC allows).
pub const MAX_VOLUME: u32 = lumina_video_core::audio::MAX_VOLUME;
pub use lumina_video_core::demux_cache::CacheState;
use lumina_video_core::demux_cache::{CacheHandle, CacheSettings};
#[cfg(feature = "hwdec")]
use lumina_video_core::media_backend::default_providers;
use lumina_video_core::media_backend::{DemuxerProvider, MediaProviders, StreamKind};
pub use lumina_video_core::media_info::Chapter;
use lumina_video_core::player::CorePlayer;
use lumina_video_core::video::{VideoFrame as LuminaFrame, VideoState};

pub use lumina_video_core::decode_path::{DecodePath, DecodePathInfo, DecodePathReason};
pub use lumina_video_core::media_info::AudioTrack;
/// One quality of an adaptive (HLS) stream: its index, bitrate and picture size.
pub use lumina_video_core::media_info::Variant;

use crate::convert::{Colour, ConvertError, VideoFrame};
use crate::record::{RecordError, Recorder};
use crate::subtitle_timing::SubtitleDuration;
use crate::subtitles::{
    SecondaryPlace, SubtitleError, SubtitleImage, SubtitleImages, SubtitleStyle, SubtitleTrack,
    Subtitles,
};

/// Lowest and highest playback speed lumina accepts.
pub const SPEED_RANGE: std::ops::RangeInclusive<f32> = 0.25..=4.0;

/// How long playback goes without a frame to show (decoder not at the end) before it counts as paused for cache.
/// Longer than a local decoder's worst refill after a seek under load, so local files don't flicker into it.
pub const STALL: Duration = Duration::from_millis(500);

/// How a player decodes (feature `hwdec`).
#[cfg(feature = "hwdec")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Decoding {
    /// `FFmpeg` in software.
    #[default]
    Software,
    /// The GPU's decoder (NVDEC, VA-API or V4L2, through lumina's hwmedia provider), with frames copied to CPU
    /// memory. Works with any renderer.
    Hardware,
    /// The GPU's VA-API decoder, with frames handed to GPUI as dmabufs, no copy (Linux; elsewhere as `Hardware`).
    /// Only for a renderer that imports them: [`crate::element::decoding_for`] chooses.
    HardwareZeroCopy,
}

/// What to play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A file on this computer.
    Path(PathBuf),
    /// An `http`, `https` or `file` URL (HLS playlists and IPTV streams included).
    Url(String),
    /// A file of a torrent, played while it downloads (pieces at the play position are fetched first).
    #[cfg(feature = "torrents")]
    Torrent(crate::torrent::TorrentFile),
}

impl From<&Path> for Source {
    fn from(path: &Path) -> Self {
        Self::Path(path.to_path_buf())
    }
}

/// Why the player refused a request.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum PlayerError {
    /// The path isn't valid UTF-8, contains a NUL, or the URL's scheme isn't one we play.
    #[error("can't play this source: {0}")]
    InvalidSource(String),
    /// The range's end isn't after its start.
    #[error("the end of the range must be after its start")]
    InvalidRange,
    /// Speed outside [`SPEED_RANGE`] or not a number.
    #[error("speed {0} is outside 0.25 to 4")]
    InvalidSpeed(f32),
    /// No audio track with that index.
    #[error("no audio track {0}")]
    NoSuchTrack(u32),
    /// A subtitle track or file couldn't be used.
    #[error(transparent)]
    Subtitle(#[from] SubtitleError),
    /// A recording couldn't start or finish.
    #[error(transparent)]
    Record(#[from] RecordError),
    /// A frame couldn't be handed to the renderer.
    #[error(transparent)]
    Frame(#[from] ConvertError),
    /// A torrent file couldn't be served to the decoder (no metadata yet, no such file, no socket).
    #[cfg(feature = "torrents")]
    #[error("can't play the torrent: {0}")]
    Torrent(String),
}

/// Where playback stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Opening the source (probing, starting the decoder).
    Opening,
    /// Open and paused (a freshly opened source starts here, like the C++ player's `load`).
    Paused,
    /// Playing.
    Playing,
    /// Waiting for data. lumina declares this state but nothing sets it yet (see [`Player::state`]).
    Buffering,
    /// Reached the end of the media, or of the range given to [`Player::open`].
    Ended,
    /// The source couldn't be opened or decoded; the message says why.
    Failed(String),
}

/// What's fixed when a player opens: which video stream (VLC's Video Track), whether it's deinterlaced, and how the
/// sound's channels reach the device (VLC's Mix Mode). Changing one means opening again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoOptions {
    /// The video stream, by its index in the container ([`VideoTrack::index`]); `None`, or one that isn't a video
    /// stream there, plays the best.
    pub stream: Option<usize>,
    /// VLC's Deinterlace: off, auto (frames flagged interlaced) or on. Deinterlacing decodes in software.
    pub deinterlace: lumina_video_core::media_backend::Deinterlace,
    /// VLC's Mix Mode: stereo (the default), the source's own channels, binaural for headphones, or 5.1 / 7.1 when
    /// the device takes them ([`Player::available_mix_modes`]).
    pub mix: crate::MixMode,
}

/// One of the source's programs (VLC's Playback ▸ Program): a channel of an MPEG-TS recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    /// From 1, in the container's order.
    pub number: usize,
    /// Its video stream ([`VideoTrack::index`]), if it has one.
    pub video: Option<usize>,
    /// Its sound streams, by container index (an [`AudioTrack::id`](lumina_video_core::media_info::AudioTrack)).
    pub audio: Vec<usize>,
}

/// One of the source's video streams (most files have one; some have angles or a preview).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoTrack {
    /// Its index in the container: give it to [`VideoOptions::stream`] to open with it.
    pub index: usize,
    /// Its size in pixels.
    pub width: u32,
    pub height: u32,
    /// `FFmpeg`'s codec name (`h264`, `hevc`...).
    pub codec: String,
    /// Language tag and title, as the file says them.
    pub language: Option<String>,
    pub title: Option<String>,
}

/// How far before its target a keyframe seek's first frame may be (a long keyframe interval).
const KEYFRAME_SLACK: Duration = Duration::from_secs(10);

/// A media player: open a source, control playback, pull frames.
///
/// Threads: lumina's init, decode and audio threads belong to `core`, whose `Drop` stops and joins them; the
/// probe thread belongs to `probe` and is cancelled and joined in our `Drop`; the subtitle reader belongs to
/// `subtitles` (stopped and joined when it's dropped), a recording's writer to `recording` (finished and joined
/// when it stops or is dropped), a torrent's loopback server to `server` (stopped first in our `Drop`, so every
/// reader waiting on it returns).
pub struct Player {
    core: CorePlayer,
    // The URL lumina plays, for our own second opens (subtitles).
    url: String,
    #[cfg(feature = "torrents")]
    server: Option<crate::torrent::Server>,
    // What lumina's demuxers read a torrent from; dropped first in our `Drop`, ending reads waiting for pieces.
    #[cfg(feature = "torrents")]
    bytes: Option<crate::torrent::ByteSource>,
    // Reads the stream's colour tags and subtitle tracks off the UI thread; cancelled by `probe_cancel`, joined in
    // Drop.
    probe: Option<JoinHandle<Probe>>,
    probe_cancel: Arc<AtomicBool>,
    colour: Option<Colour>,
    subtitles: Subtitles,
    recording: Option<Recorder>,
    start: Option<Duration>,
    end: Option<Duration>,
    // Asked before lumina had a decoder to act on; applied once it has one.
    pending_play: bool,
    // A speed asked for before lumina had its decode and audio threads, which would drop it: applied once they run.
    pending_speed: Option<f32>,
    pending_seek: Option<Duration>,
    // How frames are decoded and handed out, so a zero-copy player can switch to CPU frames.
    #[cfg(feature = "hwdec")]
    decoding: Decoding,
    // The last frame handed out (or the seek target until its frame arrives): lumina's own clock reads wrong
    // for files without sound (0.8 s after 6 s of a silent HEVC clip).
    shown: Option<Duration>,
    // Stepping a frame: playing muted until the next frame is handed out, then paused; holds whether the sound was
    // muted before, put back when the step ends (or play, pause or mute cut it short).
    stepping: Option<bool>,
    // How much later (positive) or earlier subtitles show than their times, in milliseconds.
    subtitle_delay: i64,
    // The secondary subtitle track's own delay, the same way.
    secondary_subtitle_delay: i64,
    ended: bool,
    // Our presentation clock for sources without sound (when, at which pts and at which speed it started), and a
    // frame lumina handed out before it was due on it. Restarted by play, pause, seek and speed changes.
    clock: Option<(Instant, Duration, f32)>,
    // Whether the source has an audio stream, from the probe; `None` until it's known (or if it can't be read).
    has_sound: Option<bool>,
    held: Option<Arc<LuminaFrame>>,
    // Since when playback has had no frame to show and the decoder isn't at the end: past `STALL`, the player is
    // paused for cache (lumina's Linux decoder never says so, see `state`).
    starved: Option<Instant>,
    // Since when lumina has reported a short read-ahead or a stalled audio clock without a break: it reports blips of
    // a few milliseconds during normal playback, which only count as buffering once they last `STALL`.
    lagging: Cell<Option<Instant>>,
    // Where the last seek goes, until a frame from there arrives: earlier frames are from before it.
    seek_target: Option<Duration>,
    /// How far before `seek_target` its first frame may be: none for an exact seek, a keyframe interval for a
    /// keyframe seek.
    seek_slack: Duration,
    last_frame: Option<VideoFrame>,
    // The pts of the last frame handed out and the gap to the one before it (two frames in a row, 1 ms to 1 s apart):
    // a frame's length for stepping back, measured rather than taken from the container.
    last_pts: Option<Duration>,
    frame_gap: Option<Duration>,
    // A step back under way (the frame it started from, the frame length used, the retries so far), and how the
    // last one ended, for the app to read once.
    step_back: Option<StepBackTry>,
    step_back_result: Option<StepBack>,
    // How the source is opened (headers, checked TLS), for every open of it.
    network: NetworkOptions,
    // Why the source failed, once known; while an https failure's certificate is checked (`failure_check`, joined
    // in Drop, a few seconds at most), the player still says it's opening.
    failure: Option<Failure>,
    failure_check: Option<JoinHandle<Option<String>>>,
    // The demuxer provider lumina reads the source through (the cache for a network source), kept to reopen on
    // the same cache, and the cache's state.
    #[cfg_attr(
        not(feature = "hwdec"),
        allow(dead_code, reason = "reopened on only when switching to CPU frames")
    )]
    demuxer: Arc<dyn DemuxerProvider>,
    /// The provider lumina plays through (the cache, or a torrent's bytes): a recording reads the source through it.
    plays_through: Arc<dyn DemuxerProvider>,
    cache: CacheHandle,
    // How the video was opened, kept for a reopen, and the video streams with the one playing, from the probe.
    video: VideoOptions,
    video_tracks: Vec<VideoTrack>,
    /// The source's programs, when it has several.
    programs: Vec<Program>,
    video_track: Option<usize>,
}

impl Player {
    /// Starts opening `source`, paused at `start` (or the beginning); playback stops at `end` if given. Decodes in
    /// software (with `hwdec`, [`Player::open_with`] chooses).
    /// Returns at once: opening continues on lumina's thread and [`Player::poll`] picks up the result.
    ///
    /// # Errors
    /// [`PlayerError::InvalidSource`] or [`PlayerError::InvalidRange`]; a source that exists but can't be
    /// played shows up later as [`State::Failed`].
    pub fn open(
        source: &Source,
        start: Option<Duration>,
        end: Option<Duration>,
    ) -> Result<Self, PlayerError> {
        Self::open_network(
            source,
            start,
            end,
            NetworkOptions::default(),
            Duration::ZERO,
        )
    }

    /// As [`Player::open`], opening a network source with `network`: its headers, and whether its TLS certificate is
    /// checked (on unless the user asked to open it anyway). Its failure says why ([`Player::failure`]).
    ///
    /// # Errors
    /// As [`Player::open`].
    ///
    /// A network source is cached (read ahead, a minute kept behind to go back into, fetched once for every demuxer:
    /// [`Player::cache_state`]); with a `cushion`, playback waits until that much is cached ahead, at the start and
    /// whenever it ran dry (a live stream played some seconds behind its edge).
    pub fn open_network(
        source: &Source,
        start: Option<Duration>,
        end: Option<Duration>,
        network: NetworkOptions,
        cushion: Duration,
    ) -> Result<Self, PlayerError> {
        Self::open_providers(
            source,
            start,
            end,
            ffmpeg_media::providers(),
            #[cfg(feature = "hwdec")]
            Decoding::Software,
            network,
            cushion,
            crate::MixMode::default(),
        )
    }

    /// As [`Player::open`], decoding as `decoding` says. Hardware decoding falls back to software for streams the
    /// GPU can't take (other codecs, 10-bit at the pinned hwmedia, no device) and after repeated decoder errors;
    /// [`Player::decode_path`] says which runs.
    ///
    /// # Errors
    /// As [`Player::open`].
    #[cfg(feature = "hwdec")]
    pub fn open_with(
        source: &Source,
        start: Option<Duration>,
        end: Option<Duration>,
        decoding: Decoding,
    ) -> Result<Self, PlayerError> {
        Self::open_with_network(
            source,
            start,
            end,
            decoding,
            NetworkOptions::default(),
            Duration::ZERO,
        )
    }

    /// As [`Player::open_with`], opening a network source with `network` (see [`Player::open_network`]).
    ///
    /// # Errors
    /// As [`Player::open`].
    #[cfg(feature = "hwdec")]
    pub fn open_with_network(
        source: &Source,
        start: Option<Duration>,
        end: Option<Duration>,
        decoding: Decoding,
        network: NetworkOptions,
        cushion: Duration,
    ) -> Result<Self, PlayerError> {
        Self::open_with_video(
            source,
            start,
            end,
            decoding,
            network,
            cushion,
            VideoOptions::default(),
        )
    }

    /// As [`Player::open_with_network`], with the video stream, deinterlacing and mix mode `video` asks for.
    ///
    /// # Errors
    /// As [`Player::open`].
    #[cfg(feature = "hwdec")]
    pub fn open_with_video(
        source: &Source,
        start: Option<Duration>,
        end: Option<Duration>,
        decoding: Decoding,
        network: NetworkOptions,
        cushion: Duration,
        video: VideoOptions,
    ) -> Result<Self, PlayerError> {
        let mut providers = match decoding {
            Decoding::Software => ffmpeg_media::providers(),
            Decoding::Hardware => default_providers().unwrap_or_else(ffmpeg_media::providers),
            Decoding::HardwareZeroCopy => zero_copy_providers(),
        };
        providers.video_stream = video.stream;
        providers.deinterlace = video.deinterlace;
        Self::open_providers(
            source, start, end, providers, decoding, network, cushion, video.mix,
        )
    }

    /// The source's video streams, once read (empty until then).
    #[must_use]
    pub fn video_tracks(&self) -> &[VideoTrack] {
        &self.video_tracks
    }

    /// The source's programs (an MPEG-TS recording of several channels), once read; empty with one or none. To play
    /// one, open again with its video ([`VideoOptions::stream`]): its sound comes with it.
    #[must_use]
    pub fn programs(&self) -> &[Program] {
        &self.programs
    }

    /// The video stream playing ([`VideoTrack::index`]), once read.
    #[must_use]
    pub fn video_track(&self) -> Option<usize> {
        self.video_track
    }

    /// How the video was opened.
    #[must_use]
    pub fn video_options(&self) -> VideoOptions {
        self.video
    }

    /// How this player decodes, as opened or after [`Player::use_cpu_frames`].
    #[cfg(feature = "hwdec")]
    #[must_use]
    pub fn decoding(&self) -> Decoding {
        self.decoding
    }

    /// Switches a [`Decoding::HardwareZeroCopy`] player to [`Decoding::Hardware`], keeping position, play state,
    /// speed, volume and mute. For when the renderer stops importing dmabufs: hardware decoders attach no CPU copy,
    /// so their frames would draw nothing. Reopens lumina's player on the same source; the old one's threads are
    /// joined here (about 10 ms).
    #[cfg(feature = "hwdec")]
    pub fn use_cpu_frames(&mut self) {
        if self.decoding != Decoding::HardwareZeroCopy {
            return;
        }
        let position = self.position();
        let playing = self.pending_play || self.state() == State::Playing;
        let (speed, volume, muted) = (self.speed(), self.volume(), self.muted());
        // The rest the listener set, on the old player's handle: the new one starts without them.
        let (equalizer, effects, stereo, delay) = (
            self.equalizer(),
            self.audio_effects(),
            self.stereo_mode(),
            self.audio_delay(),
        );
        let mut providers = default_providers().unwrap_or_else(ffmpeg_media::providers);
        // The same cache: nothing is fetched again.
        providers.demuxer = Arc::clone(&self.demuxer);
        providers.video_stream = self.video.stream;
        providers.deinterlace = self.video.deinterlace;
        #[cfg(feature = "torrents")]
        let providers = {
            let mut providers = providers;
            if let Some(bytes) = &self.bytes {
                providers.demuxer = bytes.demuxer();
            }
            providers
        };
        self.core = CorePlayer::with_providers(self.url.clone(), Arc::new(providers));
        self.core.set_audio_output(audio_output(self.video.mix));
        self.core.init_decoder();
        // shortcut: the chosen audio track goes back to the default; carry it over if users switch mid-film often.
        self.pending_speed = Some(speed);
        self.core.set_volume(volume);
        self.core.set_muted(muted);
        self.set_equalizer(equalizer);
        self.set_audio_effects(effects);
        self.set_stereo_mode(stereo);
        self.set_audio_delay(delay);
        // Applied once the new player has opened (see `poll_at`), as for a seek or play before opening.
        self.pending_seek = Some(position);
        self.pending_play = playing;
        self.clock = None;
        self.starved = None;
        self.held = None;
        self.decoding = Decoding::Hardware;
    }

    #[allow(
        clippy::too_many_lines,
        reason = "mostly the struct literal naming every field of the player"
    )]
    #[allow(
        clippy::too_many_arguments,
        reason = "the public opens' arguments, passed through once"
    )]
    fn open_providers(
        source: &Source,
        start: Option<Duration>,
        end: Option<Duration>,
        providers: MediaProviders,
        #[cfg(feature = "hwdec")] decoding: Decoding,
        network: NetworkOptions,
        cushion: Duration,
        mix: crate::MixMode,
    ) -> Result<Self, PlayerError> {
        if let (Some(s), Some(e)) = (start, end)
            && e <= s
        {
            return Err(PlayerError::InvalidRange);
        }
        let url = source_url(source)?;
        let mut providers = providers;
        // The video stream and deinterlacing ride on the providers lumina opens with; the mix on its audio output.
        let video = VideoOptions {
            stream: providers.video_stream,
            deinterlace: providers.deinterlace,
            mix,
        };
        // A network source is cached for every demuxer (lumina's G2 cache), opened with the network options; a
        // file is opened directly; a torrent's byte source replaces it below.
        let caching = ffmpeg_media::caching_provider(
            network.clone(),
            CacheSettings {
                cushion,
                ..CacheSettings::default()
            },
        );
        let cache = caching.handle();
        let demuxer: Arc<dyn DemuxerProvider> = Arc::new(caching);
        providers.demuxer = Arc::clone(&demuxer);
        #[cfg(feature = "torrents")]
        let (server, bytes, url) = match source {
            Source::Torrent(file) => {
                let server = crate::torrent::Server::start(file).map_err(PlayerError::Torrent)?;
                // lumina's demuxers read the torrent through FFmpeg custom I/O; the server's URL stays for our
                // own opens (probe, subtitles, recording).
                let bytes =
                    crate::torrent::ByteSource::start(file).map_err(PlayerError::Torrent)?;
                providers.demuxer = bytes.demuxer();
                let url = server.url().to_owned();
                (Some(server), Some(bytes), url)
            }
            _ => (None, None, url),
        };
        let plays_through = Arc::clone(&providers.demuxer);
        let mut core = CorePlayer::with_providers(url.clone(), Arc::new(providers));
        core.set_audio_output(audio_output(mix));
        core.init_decoder();
        let probe_cancel = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&probe_cancel);
        let probe_demuxer = Arc::clone(&demuxer);
        let (probe_url, file) = (
            url.clone(),
            if let Source::Path(path) = source {
                Some(path.clone())
            } else {
                None
            },
        );
        // shortcut: the colour tags come from a second, demux-only open, until lumina hands colour out with frames.
        // The decoder that knows them (MediaVideoDecoder::colour, media_decoder.rs:539) is opened and owned inside
        // CorePlayer's init thread (player.rs:369-376); opening it ourselves and passing it to with_decoder
        // (player.rs:230) leaves audio_thread None (:263), which play/pause/seek/tracks/speed drive (:593-1017).
        let probe = std::thread::Builder::new()
            .name("gpui-video probe".into())
            .spawn(move || {
                probe(
                    &probe_url,
                    file.as_deref(),
                    &*probe_demuxer,
                    cancel,
                    video.stream,
                )
            })
            .ok();
        Ok(Self {
            core,
            url,
            #[cfg(feature = "torrents")]
            server,
            #[cfg(feature = "torrents")]
            bytes,
            probe,
            probe_cancel,
            colour: None,
            subtitles: {
                let mut subtitles = Subtitles::new();
                subtitles.network = network.clone();
                subtitles
            },
            recording: None,
            start: start.filter(|s| !s.is_zero()),
            end,
            pending_play: false,
            pending_speed: None,
            pending_seek: None,
            #[cfg(feature = "hwdec")]
            decoding,
            shown: None,
            stepping: None,
            subtitle_delay: 0,
            secondary_subtitle_delay: 0,
            ended: false,
            clock: None,
            has_sound: None,
            starved: None,
            lagging: Cell::new(None),
            held: None,
            seek_target: None,
            seek_slack: Duration::ZERO,
            last_frame: None,
            last_pts: None,
            frame_gap: None,
            step_back: None,
            step_back_result: None,
            network,
            failure: None,
            failure_check: None,
            demuxer,
            plays_through,
            cache,
            video,
            video_tracks: Vec::new(),
            programs: Vec::new(),
            video_track: None,
        })
    }

    /// Advances the player and returns the frame to show now, if it changed since the last call.
    /// Call on every repaint while the player is shown; [`Player::poll_at`] when the repaint reaches the screen
    /// later.
    ///
    /// # Errors
    /// [`PlayerError::Frame`] when the decoder hands out a frame this crate can't describe.
    pub fn poll(&mut self) -> Result<Option<VideoFrame>, PlayerError> {
        self.poll_at(Instant::now())
    }

    /// Like [`Player::poll`], for a repaint that reaches the screen at `shown_at` (GPUI's
    /// `Window::next_frame_target`): picks the frame due then rather than now.
    ///
    /// # Errors
    /// [`PlayerError::Frame`] when the decoder hands out a frame this crate can't describe.
    pub fn poll_at(&mut self, shown_at: Instant) -> Result<Option<VideoFrame>, PlayerError> {
        if let Some(recording) = &self.recording {
            recording.playhead(self.position());
        }
        if !self.core.is_initialized() {
            if !self.core.check_init_complete() {
                return Ok(None);
            }
            self.on_opened();
        }
        if let VideoState::Error(message) = self.core.state() {
            self.learn_failure(&message.to_string());
            return Ok(None);
        }
        // Frames wait for the colour probe (a demux-only open, normally done before lumina's decoder), so none is
        // drawn with the guessed colour. A probe that fails ends at once and leaves the guess.
        if self
            .probe
            .as_ref()
            .is_some_and(|probe| !probe.is_finished())
        {
            return Ok(None);
        }
        self.finish_probe();
        self.core.sync_metadata_from_decode_thread();
        // Paused, the frame shown stays (until a seek's frame arrives). lumina's scheduler keeps handing out frames
        // while paused (FrameScheduler::get_next_frame never checks playback_requested, frame_queue.rs:2488), on
        // the audio clock, or before that clock starts on a 2 s lookahead (frame_queue.rs:2684-2687).
        if matches!(self.core.state(), VideoState::Paused { .. })
            && self.shown.is_some()
            && self.seek_target.is_none()
        {
            return Ok(None);
        }
        let frame = loop {
            let Some(frame) = self
                .held
                .take()
                .or_else(|| self.core.poll_new_frame_at(shown_at))
            else {
                if self.core.is_eos() && self.core.is_queue_empty() {
                    self.ended = true;
                } else {
                    // Queued frames can wait too: with sound, lumina holds them until the audio clock (stopped
                    // while its data is missing) reaches them. A frame every <= STALL resets this.
                    self.starved.get_or_insert_with(Instant::now);
                }
                return Ok(None);
            };
            // Back from a stall: our clock for silent sources starts again from this frame instead of rushing
            // through the frames it "missed" (lumina's audio clock stops by itself while data is missing).
            if self
                .starved
                .take()
                .is_some_and(|since| since.elapsed() >= STALL)
            {
                self.clock = None;
            }
            // lumina's seeks are exact (media_decoder.rs:864-868), so an earlier frame was decoded before the seek
            // reached its decode thread, and left the queue before the thread flushed it. Its scheduler started
            // its clock on that frame (frame_queue.rs:2490-2512): restart it for the next one.
            if let Some(target) = self
                .seek_target
                .filter(|&target| frame.pts + Duration::from_millis(1) + self.seek_slack < target)
            {
                self.core.scheduler_mut().seek(target);
                continue;
            }
            self.seek_target = None;
            break frame;
        };
        if !self.due(&frame, shown_at) {
            self.held = Some(frame);
            return Ok(None);
        }
        if self.end.is_some_and(|end| frame.pts >= end) {
            self.core.pause();
            self.ended = true;
            return Ok(None);
        }
        if let Some(back) = self.step_back {
            // Not earlier than where the step started (variable frame rate, or the gap guessed short): go further back.
            if frame.pts + Duration::from_millis(1) > back.from {
                if let Some(next) = back.retry(self.start_or_zero()) {
                    self.step_back = Some(next);
                    self.seek_exact(next.target(self.start_or_zero()));
                    return Ok(None);
                }
                self.step_back_result = Some(StepBack::AtStart);
            } else {
                self.step_back_result = Some(StepBack::Moved);
            }
            self.step_back = None;
        }
        if let Some(last) = self.last_pts
            && let Some(gap) = frame.pts.checked_sub(last)
            && (Duration::from_millis(1)..=Duration::from_secs(1)).contains(&gap)
        {
            self.frame_gap = Some(gap);
        }
        self.last_pts = Some(frame.pts);
        self.shown = Some(frame.pts);
        if self.stepping.is_some() {
            self.pause();
        }
        let colour = self.colour();
        let frame = VideoFrame::from_lumina(frame, colour)?;
        self.last_frame = Some(frame.clone());
        Ok(Some(frame))
    }

    /// How much of a network source is cached behind and ahead of playback (`None` for a file or a torrent, or
    /// before it's open): how far back a live stream can go, and its cushion.
    #[must_use]
    pub fn cache_state(&self) -> Option<CacheState> {
        self.cache.state()
    }

    /// Why the source failed, once it has ([`State::Failed`]).
    #[must_use]
    pub fn failure(&self) -> Option<&Failure> {
        self.failure.as_ref()
    }

    /// Works out why the source failed: at once from `FFmpeg`'s words, or, for an https source opened checked,
    /// after a certificate check on its own thread (a TLS handshake, no request: see
    /// [`crate::network::certificate_problem`]).
    fn learn_failure(&mut self, message: &str) {
        if self.failure.is_some() {
            return;
        }
        let checks_certificate =
            self.network.verify_tls && self.url.to_ascii_lowercase().starts_with("https://");
        if !checks_certificate {
            self.failure = Some(Failure {
                kind: crate::network::classify(message),
                message: message.to_owned(),
            });
            return;
        }
        match &self.failure_check {
            None => {
                let url = self.url.clone();
                self.failure_check = std::thread::Builder::new()
                    .name("gpui-video certificate check".into())
                    .spawn(move || crate::network::certificate_problem(&url))
                    .ok();
                if self.failure_check.is_none() {
                    self.failure = Some(Failure {
                        kind: crate::network::classify(message),
                        message: message.to_owned(),
                    });
                }
            }
            Some(check) if check.is_finished() => {
                let problem = self
                    .failure_check
                    .take()
                    .and_then(|check| check.join().ok())
                    .flatten();
                self.failure = Some(match problem {
                    Some(why) => Failure {
                        kind: FailureKind::Certificate,
                        message: why,
                    },
                    None => Failure {
                        kind: crate::network::classify(message),
                        message: message.to_owned(),
                    },
                });
            }
            Some(_) => {}
        }
    }

    /// The frame shown last (or `None` before the first): for a screenshot with [`VideoFrame::save_png`], run off
    /// the UI thread. Shares the pixels; holding it keeps that one frame's memory alive.
    #[must_use]
    pub fn current_frame(&self) -> Option<VideoFrame> {
        self.last_frame.clone()
    }

    /// Whether `frame` is due at `now` (when the repaint reaches the screen). With sound, lumina's audio clock decides. Without it, lumina's scheduler runs
    /// on the wall clock but takes frames up to 2.09 s ahead of it (`LIVE_BASE_AHEAD_TOLERANCE` +
    /// `LIVE_ACCEPT_JITTER_TOLERANCE`, `frame_queue.rs:1492,1500,2686`), and its paced decoder releases each frame
    /// 300 ms early (`PACING_LEAD`, `media_decoder.rs:333,349`), re-anchored on every play and seek
    /// (`media_decoder.rs:933-947`): a silent clip jumped ~330 ms ahead each time. So we time those frames.
    fn due(&mut self, frame: &LuminaFrame, now: Instant) -> bool {
        let speed = self.core.speed();
        let Some((started, from, _)) = self
            .clock
            .filter(|&(_, _, s)| (s - speed).abs() < f32::EPSILON)
        else {
            // lumina applies a speed change a little later (CorePlayer::sync_speed): restart from this frame.
            self.clock = Some((now, frame.pts, speed));
            return true;
        };
        if follows_audio_clock(self.has_sound, self.core.audio_handle().is_available())
            || self.state() != State::Playing
        {
            return true;
        }
        now >= started + frame.pts.saturating_sub(from).div_f32(speed)
    }

    fn on_opened(&mut self) {
        if let Some(speed) = self.pending_speed.take() {
            self.core.set_speed(speed);
        }
        if let Some(start) = self.start.take() {
            self.pending_seek.get_or_insert(start);
        }
        if let Some(position) = self.pending_seek.take() {
            self.core.seek(position);
            self.seek_target = Some(position);
            self.seek_slack = Duration::ZERO;
            self.subtitles.seek(position);
            self.shown = Some(position);
        }
        if std::mem::take(&mut self.pending_play) {
            self.core.play();
        } else {
            // lumina leaves `Ready` for `Playing` on its first preview frame; say paused explicitly.
            self.core.pause();
        }
    }

    /// Takes the probe's results once it's done: the stream's colour, and the subtitle tracks (one of which may be
    /// shown at once, as mpv would pick it).
    fn finish_probe(&mut self) {
        if !self.probe.as_ref().is_some_and(JoinHandle::is_finished) {
            return;
        }
        let height = self.core.dimensions().map_or(0, |(_, h)| h);
        // A probe that panicked found nothing: the colour is guessed and no track is listed.
        let probe = self
            .probe
            .take()
            .and_then(|probe| probe.join().ok())
            .unwrap_or_default();
        self.has_sound = probe.has_sound;
        self.video_tracks = probe.video_tracks;
        self.programs = probe.programs;
        self.video_track = probe.video_track;
        self.colour = Some(probe.colour.map_or(Colour::guess(height), |info| {
            Colour::from_lumina(&info, height)
        }));
        if let Some(id) = self.subtitles.found(probe.subtitles, probe.beside) {
            // A track that can't be read leaves subtitles off, with the reason in subtitle_error().
            let _ = self.select_subtitle_track(Some(id));
        }
    }

    /// The stream's colour once probed; until then (or if untagged), the usual guess for its height.
    fn colour(&mut self) -> Colour {
        self.colour
            .unwrap_or_else(|| Colour::guess(self.core.dimensions().map_or(0, |(_, h)| h)))
    }

    /// Plays (or asks to, while still opening). From the end, starts again from the beginning.
    pub fn play(&mut self) {
        self.end_step();
        self.step_back = None;
        if !self.core.is_initialized() {
            self.pending_play = true;
            return;
        }
        if std::mem::take(&mut self.ended) {
            self.seek(self.start_or_zero());
        }
        self.clock = None;
        self.starved = None;
        self.core.play();
    }

    fn start_or_zero(&self) -> Duration {
        self.start.unwrap_or_default()
    }

    /// Pauses; the current frame stays.
    pub fn pause(&mut self) {
        self.end_step();
        self.pending_play = false;
        self.clock = None;
        self.starved = None;
        self.core.pause();
    }

    /// Plays if paused, pauses if playing.
    pub fn toggle(&mut self) {
        if self.state() == State::Playing {
            self.pause();
        } else {
            self.play();
        }
    }

    /// Seeks to `position` (to the nearest frame lumina lands on), keeping play/pause as it was.
    pub fn seek(&mut self, position: Duration) {
        self.step_back = None;
        self.seek_exact(position);
    }

    /// An exact seek, without cancelling a step back (its own retries go through here).
    fn seek_exact(&mut self, position: Duration) {
        if !self.core.is_initialized() {
            self.pending_seek = Some(position);
            return;
        }
        self.ended = false;
        self.held = None;
        self.clock = None;
        self.starved = None;
        self.core.seek(position);
        self.seek_target = Some(position);
        self.seek_slack = Duration::ZERO;
        self.shown = Some(position);
        self.subtitles.seek(position);
    }

    /// Seeks to the keyframe at or before `position` and shows it: fast, for scrubbing (the seek bar dragged), not
    /// exact. [`Player::seek`] on release goes to the exact place.
    pub fn seek_keyframe(&mut self, position: Duration) {
        self.step_back = None;
        if !self.core.is_initialized() {
            self.pending_seek = Some(position);
            return;
        }
        self.ended = false;
        self.held = None;
        self.clock = None;
        self.starved = None;
        self.core.seek_keyframe(position);
        self.seek_target = Some(position);
        self.seek_slack = KEYFRAME_SLACK;
        self.shown = Some(position);
        self.subtitles.seek(position);
    }

    /// Sets the playback speed.
    ///
    /// # Errors
    /// [`PlayerError::InvalidSpeed`] outside [`SPEED_RANGE`] (lumina would ignore it silently).
    pub fn set_speed(&mut self, speed: f32) -> Result<(), PlayerError> {
        if !SPEED_RANGE.contains(&speed) {
            return Err(PlayerError::InvalidSpeed(speed));
        }
        self.clock = None;
        self.starved = None;
        if self.core.is_initialized() {
            self.core.set_speed(speed);
        } else {
            // lumina has no threads to give it to yet (CorePlayer::set_speed would drop it): see `on_opened`.
            self.pending_speed = Some(speed);
        }
        Ok(())
    }

    /// The current playback speed (the one asked for, while opening).
    #[must_use]
    pub fn speed(&self) -> f32 {
        self.pending_speed.unwrap_or_else(|| self.core.speed())
    }

    /// Sets the volume, 0 to [`MAX_VOLUME`] (higher values are taken as the most): 100 is the source's own level,
    /// above it the sound is amplified (as VLC's volume goes to 200 %), limited to full scale.
    pub fn set_volume(&mut self, volume: u32) {
        self.core.set_volume(volume.min(MAX_VOLUME));
    }

    /// The volume, 0 to [`MAX_VOLUME`].
    #[must_use]
    pub fn volume(&self) -> u32 {
        self.core.audio_handle().volume()
    }

    /// Mutes or unmutes, keeping the volume.
    pub fn set_muted(&mut self, muted: bool) {
        match &mut self.stepping {
            // Applied when the step ends.
            Some(after) => *after = muted,
            None => self.core.set_muted(muted),
        }
    }

    /// Ends a step: the sound as it was.
    fn end_step(&mut self) {
        if let Some(muted) = self.stepping.take() {
            self.core.set_muted(muted);
        }
    }

    /// Whether the sound is muted.
    #[must_use]
    pub fn muted(&self) -> bool {
        self.stepping
            .unwrap_or_else(|| self.core.audio_handle().is_muted())
    }

    /// The playback position on the media's timeline: the frame [`Player::poll`] last handed out (or where a
    /// seek is going), so it moves only while the player is polled.
    #[must_use]
    pub fn position(&self) -> Duration {
        self.shown
            .or(self.pending_seek)
            .or(self.start)
            .unwrap_or_default()
    }

    /// The media's length, once known (live streams may never say).
    #[must_use]
    pub fn duration(&self) -> Option<Duration> {
        self.core.duration()
    }

    /// Which decoder decodes the video (hardware, naming the backend, or software, and why), once opened. With
    /// the `hwdec` feature, a stream the hardware can't take, or a hardware decoder that fails, decodes in software.
    #[must_use]
    pub fn decode_path(&self) -> Option<DecodePathInfo> {
        self.core.decode_path()
    }

    /// The video's size in pixels, once known.
    #[must_use]
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        self.core.dimensions().filter(|&(w, h)| w > 0 && h > 0)
    }

    /// Where playback stands.
    ///
    /// [`State::Buffering`] is mpv's `paused-for-cache`: playing, but with no frame to show for [`STALL`] (the
    /// decoder is waiting for data), or with lumina reporting a short read-ahead or a stalled audio clock for
    /// [`STALL`] without a break. lumina's
    /// Linux decoder never enters `Buffering` and always reports 100 % (`MediaVideoDecoder` keeps the default
    /// `buffering_percent`, video.rs:1210), so the frame queue running dry is what we watch.
    #[must_use]
    pub fn state(&self) -> State {
        if self.ended {
            return State::Ended;
        }
        match self.core.state() {
            // Failed once it's known why (`poll_at` finds out; an https certificate takes a moment to check).
            VideoState::Loading | VideoState::Error(_) if self.failure.is_none() => State::Opening,
            VideoState::Loading => State::Opening,
            VideoState::Ready | VideoState::Paused { .. } => {
                if self.pending_play {
                    State::Playing
                } else {
                    State::Paused
                }
            }
            VideoState::Playing { .. } | VideoState::Buffering { .. } => {
                let lagging = self.core.buffering_percent() < 100 || self.core.is_audio_stall();
                if lasted(lagging, &self.lagging, Instant::now())
                    || self.starved.is_some_and(|since| since.elapsed() >= STALL)
                {
                    State::Buffering
                } else {
                    State::Playing
                }
            }
            VideoState::Ended => State::Ended,
            VideoState::Error(e) => State::Failed(e.to_string()),
        }
    }

    /// The video's frame rate, once known.
    #[must_use]
    pub fn frame_rate(&self) -> Option<f32> {
        self.core
            .frame_rate()
            .filter(|fps| fps.is_finite() && *fps > 0.0)
    }

    /// The source's chapters, in order (empty when it has none).
    #[must_use]
    pub fn chapters(&self) -> Vec<Chapter> {
        self.core.media_info().chapters
    }

    /// Shows the next frame and stays paused (VLC's Next Frame): plays, muted, until the decoder hands out the
    /// next frame (cheaper than an exact seek, which decodes from the keyframe before). Returns `false`, doing
    /// nothing, while opening or at the end.
    pub fn step_frame(&mut self) -> bool {
        if !self.core.is_initialized() || self.ended {
            return false;
        }
        let muted = self.muted();
        self.play();
        self.core.set_muted(true);
        self.stepping = Some(muted);
        true
    }

    /// Shows the frame before the one on screen and stays paused (VLC 4's Previous Frame): an exact seek to one and
    /// a half frames back, so the first frame at or after it is the previous one; if what arrives isn't earlier
    /// (variable frame rate), it goes further back, at most [`STEP_BACK_RETRIES`] times. No frame history is kept:
    /// each step decodes from the keyframe before it. [`Player::take_step_back_result`] says how it ended.
    pub fn step_back(&mut self) -> StepBack {
        let Some(now) = self.shown.filter(|_| self.core.is_initialized()) else {
            return StepBack::Unavailable;
        };
        let first = self.start_or_zero();
        // The first frame, or so close to it that no earlier frame can exist.
        if now <= first + Duration::from_millis(1) {
            return StepBack::AtStart;
        }
        self.pause();
        let back = StepBackTry {
            from: now,
            back: self.first_step_back(),
            tries: 0,
        };
        self.step_back = Some(back);
        self.step_back_result = None;
        self.seek_exact(back.target(first));
        StepBack::Moved
    }

    /// How the last step back ended (once: reading it clears it); `None` while one is under way or none was asked.
    pub fn take_step_back_result(&mut self) -> Option<StepBack> {
        self.step_back_result.take()
    }

    /// How far back the first try goes. A frame length measured while playing is reliable: one and a half of it
    /// lands on the frame before. Without one (just after a seek) the container's frame rate can be an average (a
    /// variable frame rate), and a step that long could skip frames unseen, so start at three quarters of it (or of
    /// 1/30 s, VLC's default, `input.c:2068-2071`): landing on the same frame again only costs a retry, twice as far.
    fn first_step_back(&self) -> Duration {
        let back = self.frame_gap.map_or_else(
            || {
                let frame = self
                    .frame_rate()
                    .and_then(|fps| Duration::try_from_secs_f64(1.0 / f64::from(fps)).ok())
                    .unwrap_or(Duration::from_micros(33_333));
                frame * 3 / 4
            },
            |gap| gap * 3 / 2,
        );
        back.clamp(Duration::from_millis(1), Duration::from_secs(1))
    }

    /// The source's audio tracks.
    #[must_use]
    pub fn audio_tracks(&self) -> Vec<AudioTrack> {
        self.core.media_info().audio_tracks
    }

    /// The audio track playing, by [`AudioTrack::index`].
    #[must_use]
    pub fn selected_audio_track(&self) -> Option<u32> {
        self.core.media_info().selected_audio
    }

    /// Switches to another audio track, by [`AudioTrack::index`].
    ///
    /// # Errors
    /// [`PlayerError::NoSuchTrack`] if the source has no such track.
    pub fn select_audio_track(&mut self, index: u32) -> Result<(), PlayerError> {
        if !self.audio_tracks().iter().any(|t| t.index == index) {
            return Err(PlayerError::NoSuchTrack(index));
        }
        self.core.select_audio_track(index);
        Ok(())
    }

    /// An adaptive stream's qualities, best first (empty for anything else).
    #[must_use]
    pub fn variants(&self) -> Vec<Variant> {
        self.core.media_info().variants
    }

    /// The quality chosen by hand, by [`Variant::index`]; `None` while it's chosen from the connection.
    #[must_use]
    pub fn selected_variant(&self) -> Option<u32> {
        self.core.media_info().selected_variant
    }

    /// The quality playing now, by [`Variant::index`].
    #[must_use]
    pub fn active_variant(&self) -> Option<u32> {
        self.core.media_info().active_variant
    }

    /// Plays the quality `index` ([`Variant::index`]) from now on, or chooses it from the connection again (`None`).
    ///
    /// # Errors
    /// [`PlayerError::NoSuchTrack`] if the stream has no such quality.
    pub fn select_variant(&mut self, index: Option<u32>) -> Result<(), PlayerError> {
        if let Some(index) = index
            && !self.variants().iter().any(|v| v.index == index)
        {
            return Err(PlayerError::NoSuchTrack(index));
        }
        self.core.select_variant(index);
        Ok(())
    }

    /// The subtitle tracks: the source's own, then files beside it with its name (found once it's open), then
    /// files added with [`Player::add_subtitle`].
    #[must_use]
    pub fn subtitle_tracks(&self) -> Vec<SubtitleTrack> {
        self.subtitles.tracks()
    }

    /// The subtitle track shown, by [`SubtitleTrack::id`]; `None` when subtitles are off.
    #[must_use]
    pub fn selected_subtitle_track(&self) -> Option<u32> {
        self.subtitles.selected()
    }

    /// Shows subtitle track `id`, or none (mpv's `sid`, `no` for off). Opening first starts a thread that reads
    /// the track from the current position. The secondary's own track moves here (the secondary turns off).
    ///
    /// # Errors
    /// [`PlayerError::Subtitle`] if there's no such track or its reader can't start.
    pub fn select_subtitle_track(&mut self, id: Option<u32>) -> Result<(), PlayerError> {
        self.subtitles.select(id, &self.url, self.position())?;
        // lumina decodes the captions only while they're shown.
        self.core
            .select_subtitle_track(self.subtitles.lumina_track());
        Ok(())
    }

    /// Adds a subtitle file (SRT, ASS/SSA, `WebVTT`, PGS `.sup`...) as a track and shows it (mpv's `sub-add` with
    /// `select`), returning its id.
    ///
    /// # Errors
    /// [`PlayerError::Subtitle`] if the file isn't there, isn't a file, or is larger than 64 MiB. A file that
    /// turns out not to be subtitles shows up in [`Player::subtitle_error`].
    pub fn add_subtitle(&mut self, path: &Path) -> Result<u32, PlayerError> {
        let id = self.subtitles.add(path)?;
        self.select_subtitle_track(Some(id))?;
        Ok(id)
    }

    /// Why the subtitle track shown couldn't be read, if it couldn't.
    #[must_use]
    pub fn subtitle_error(&self) -> Option<SubtitleError> {
        self.subtitles.error()
    }

    /// The subtitle showing at the current position, drawn for a video area of `display` pixels (the size it's
    /// shown at on screen, so text is sharp); `None` when nothing shows. Call on every repaint, after
    /// [`Player::poll`]; an unchanged subtitle comes back with the same pixels.
    pub fn subtitle(&mut self, display: (u32, u32)) -> Option<SubtitleImage> {
        self.subtitles(display).primary
    }

    /// Both subtitle tracks' images showing now, drawn for a video area of `display` pixels: the primary as
    /// [`Player::subtitle`] gives it, and the secondary's (each at its own delay), its text placed as
    /// [`Player::set_secondary_subtitle_place`] says. Call on every repaint, after [`Player::poll`]; unchanged
    /// images come back with the same pixels.
    pub fn subtitles(&mut self, display: (u32, u32)) -> SubtitleImages {
        if display.0 == 0 || display.1 == 0 {
            return SubtitleImages::default();
        }
        let video = self.dimensions().unwrap_or(display);
        let position = self.position();
        let at = shifted(position, self.subtitle_delay);
        let secondary_at = shifted(position, self.secondary_subtitle_delay);
        // Closed captions show up in the video once playing; lumina lists them.
        if self.subtitles.look_for_captions()
            && let Some(track) = self
                .core
                .media_info()
                .subtitle_tracks
                .iter()
                .find(|t| t.codec.as_deref() == Some("eia_608"))
        {
            self.subtitles.found_captions(track.index);
        }
        let core = &self.core;
        self.subtitles
            .images(at, secondary_at, display, video, |p| {
                core.embedded_subtitle_at(p)
            })
    }

    /// The secondary subtitle track shown with the primary (VLC's secondary subtitles), by [`SubtitleTrack::id`];
    /// `None` when off.
    #[must_use]
    pub fn selected_secondary_subtitle_track(&self) -> Option<u32> {
        self.subtitles.secondary()
    }

    /// Shows subtitle track `id` as a second track at the same time as the primary, or none. It has its own reader
    /// thread (reading a network source once more) and its own delay. Choosing the secondary's track as the primary
    /// later turns the secondary off.
    ///
    /// # Errors
    /// [`PlayerError::Subtitle`]: [`SubtitleError::SameTrack`] for the primary's own track, else as
    /// [`Player::select_subtitle_track`].
    pub fn select_secondary_subtitle_track(&mut self, id: Option<u32>) -> Result<(), PlayerError> {
        self.subtitles
            .select_secondary(id, &self.url, self.position())?;
        self.core
            .select_subtitle_track(self.subtitles.lumina_track());
        Ok(())
    }

    /// Why the secondary subtitle track couldn't be read, if it couldn't.
    #[must_use]
    pub fn secondary_subtitle_error(&self) -> Option<SubtitleError> {
        self.subtitles.secondary_error()
    }

    /// Shows the secondary subtitles `delay_ms` later than their times (earlier when negative), on their own,
    /// within ±[`MAX_SUBTITLE_DELAY_MS`].
    pub fn set_secondary_subtitle_delay(&mut self, delay_ms: i64) {
        self.secondary_subtitle_delay =
            delay_ms.clamp(-MAX_SUBTITLE_DELAY_MS, MAX_SUBTITLE_DELAY_MS);
    }

    /// The secondary subtitle delay, in milliseconds.
    #[must_use]
    pub fn secondary_subtitle_delay(&self) -> i64 {
        self.secondary_subtitle_delay
    }

    /// Where secondary text subtitles show: just above the primary (the default) or at the top. Bitmap tracks keep
    /// their own place.
    pub fn set_secondary_subtitle_place(&mut self, place: SecondaryPlace) {
        self.subtitles.secondary_place = place;
    }

    /// Where secondary text subtitles show.
    #[must_use]
    pub fn secondary_subtitle_place(&self) -> SecondaryPlace {
        self.subtitles.secondary_place
    }

    /// How long text subtitles stay (VLC's subtitle duration: normal, longer by a time, longer by a factor, or by
    /// the length of their text), on both tracks, at most three at once; from the next picture. Bitmap subtitles and
    /// closed captions keep their own times.
    pub fn set_subtitle_duration(&mut self, duration: SubtitleDuration) {
        self.subtitles.set_duration(duration);
    }

    /// How long text subtitles stay.
    #[must_use]
    pub fn subtitle_duration(&self) -> SubtitleDuration {
        self.subtitles.duration()
    }

    /// Shows subtitles `delay_ms` later than their times (earlier when negative; VLC's subtitle delay), within
    /// ±[`MAX_SUBTITLE_DELAY_MS`].
    pub fn set_subtitle_delay(&mut self, delay_ms: i64) {
        self.subtitle_delay = delay_ms.clamp(-MAX_SUBTITLE_DELAY_MS, MAX_SUBTITLE_DELAY_MS);
    }

    /// Draws text subtitles `scale` times their styled size (VLC's text size), from a quarter to four times; bitmap
    /// subtitles keep theirs.
    pub fn set_subtitle_scale(&mut self, scale: f64) {
        if scale.is_finite() {
            self.subtitles.text_scale = scale.clamp(0.25, 4.0);
        }
    }

    /// How plain text subtitles look (SRT, `WebVTT`, closed captions; ASS/SSA keep their own styling). The track
    /// showing is read again from the current position to be drawn that way.
    ///
    /// # Errors
    /// [`PlayerError::Subtitle`] if the track showing can't be read again (it's then off).
    pub fn set_subtitle_style(&mut self, style: SubtitleStyle) -> Result<(), PlayerError> {
        let position = self.position();
        Ok(self.subtitles.set_style(style, &self.url, position)?)
    }

    /// How plain text subtitles look.
    #[must_use]
    pub fn subtitle_style(&self) -> &SubtitleStyle {
        &self.subtitles.style
    }

    /// The text subtitles' size, times their styled size.
    #[must_use]
    pub fn subtitle_scale(&self) -> f64 {
        self.subtitles.text_scale
    }

    /// VLC's equalizer on this player's sound (`None`: off, the sound untouched), values clamped to ±20 dB. A new
    /// player starts with it off.
    pub fn set_equalizer(&mut self, equalizer: Option<crate::Equalizer>) {
        self.core.audio_handle().set_equalizer(equalizer);
    }

    /// The equalizer's settings, `None` when off.
    #[must_use]
    pub fn equalizer(&self) -> Option<crate::Equalizer> {
        self.core.audio_handle().equalizer()
    }

    /// VLC's audio effects on this player's sound: the compressor, stereo widening, volume normalisation (all off:
    /// the sound untouched). Kept across seeks and track changes.
    pub fn set_audio_effects(&mut self, effects: crate::AudioEffects) {
        self.core.audio_handle().set_audio_effects(effects);
    }

    /// The audio effects on.
    #[must_use]
    pub fn audio_effects(&self) -> crate::AudioEffects {
        self.core.audio_handle().audio_effects()
    }

    /// The mix modes this device can use: Original, Stereo and Binaural always; 5.1 and 7.1 when it takes that many
    /// channels (known once the sound has started; before that, the first three).
    #[must_use]
    pub fn available_mix_modes(&self) -> Vec<crate::MixMode> {
        lumina_video_core::audio_mix::available_mix_modes(
            self.core.audio_handle().device_channels().unwrap_or(2),
        )
    }

    /// How many channels the sound reaches the device with (2 for binaural), once it has started.
    #[must_use]
    pub fn audio_channels_out(&self) -> Option<u32> {
        let handle = self.core.audio_handle();
        (handle.is_available() && handle.channels() > 0).then(|| handle.channels())
    }

    /// How many channels the sound is decoded to before the device: the same as [`Player::audio_channels_out`], or 6
    /// or 8 folded to 2 with binaural; once it has started.
    #[must_use]
    pub fn audio_channels_decoded(&self) -> Option<u16> {
        self.core.audio_handle().decoded_channels()
    }

    /// Which channel each speaker plays for stereo sound (VLC's stereo mode: stereo, mono, left, right, reversed),
    /// from the next audio buffer; a bitstream passed to a receiver is left alone. Kept across seeks and track changes.
    pub fn set_stereo_mode(&mut self, mode: crate::StereoMode) {
        self.core.audio_handle().set_stereo_mode(mode);
    }

    /// The stereo mode.
    #[must_use]
    pub fn stereo_mode(&self) -> crate::StereoMode {
        self.core.audio_handle().stereo_mode()
    }

    /// Plays the sound `delay_ms` later than the picture (earlier when negative; VLC's audio delay), within ±10 s:
    /// later holds the sound back (the picture keeps time), earlier holds the picture back. Kept across seeks.
    pub fn set_audio_delay(&mut self, delay_ms: i64) {
        self.core
            .audio_handle()
            .set_user_delay_us(delay_ms.saturating_mul(1000));
    }

    /// The audio delay, in milliseconds.
    #[must_use]
    pub fn audio_delay(&self) -> i64 {
        self.core.audio_handle().user_delay_us() / 1000
    }

    /// The subtitle delay, in milliseconds.
    #[must_use]
    pub fn subtitle_delay(&self) -> i64 {
        self.subtitle_delay
    }

    /// Starts recording what's playing, from the current position, into `path` (mpv's `stream-record`): the
    /// source's audio, video and subtitle packets copied as they are, into the container `path`'s extension names
    /// (`.mkv`, `.webm`, `.mp4`, `.mov`, `.ts`). The file is written as `<path>.part` and only takes its name once
    /// finished. A recording already running is finished first.
    ///
    /// # Errors
    /// [`PlayerError::Record`] for an extension we don't write, or if the previous recording failed.
    pub fn start_recording(&mut self, path: &Path) -> Result<(), PlayerError> {
        self.stop_recording()?;
        self.recording = Some(Recorder::start(
            self.url.clone(),
            Arc::clone(&self.plays_through),
            self.position(),
            path,
        )?);
        Ok(())
    }

    /// Stops recording without waiting for the file to be finished: the writer stops at once, and the returned
    /// handle finishes the file wherever it's waited on (off the UI thread: finishing writes and syncs the file).
    /// `None` when nothing is recording.
    pub fn take_recording(&mut self) -> Option<crate::record::RecordingFinish> {
        self.recording.take().map(|recorder| {
            recorder.signal_stop();
            crate::record::RecordingFinish(recorder)
        })
    }

    /// Stops recording and finishes the file; returns what was recorded, or `None` if nothing was recording.
    /// Blocks while the file is finished (trailer, sync, rename): use [`Player::take_recording`] on a UI thread.
    ///
    /// # Errors
    /// [`PlayerError::Record`] if the recording failed; the partial file was removed.
    pub fn stop_recording(&mut self) -> Result<Option<crate::record::Recorded>, PlayerError> {
        Ok(self.recording.take().map(Recorder::stop).transpose()?)
    }

    /// Recording now.
    #[must_use]
    pub fn recording(&self) -> bool {
        self.recording.is_some()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // First: readers blocked on a piece that isn't there (lumina's, the probe's) get an error now, so the
        // joins below don't wait out FFmpeg's 15 s read timeout.
        #[cfg(feature = "torrents")]
        drop((self.bytes.take(), self.server.take()));
        self.probe_cancel.store(true, Ordering::Release);
        if let Some(probe) = self.probe.take() {
            // A probe that panicked has nothing to clean up; its colour is simply not used.
            let _ = probe.join();
        }
        // Bounded by its timeouts (a few seconds); its answer isn't needed any more.
        if let Some(check) = self.failure_check.take() {
            let _ = check.join();
        }
        // `core` drops after this, stopping and joining lumina's threads (CorePlayer::drop).
    }
}

/// Software providers with hwmedia's VA-API decoder first, asked for dmabufs. VA-API, not hwmedia's default
/// (NVDEC first): NVDEC's native frames are CUDA memory, which lumina refuses, handing playback to software.
#[cfg(feature = "hwdec")]
fn zero_copy_providers() -> MediaProviders {
    #[cfg(target_os = "linux")]
    {
        use lumina_video_core::hwmedia_video::{HwmediaVideoProvider, OutputPreference};
        let mut providers = ffmpeg_media::providers();
        providers.hardware_video.push(Arc::new(
            HwmediaVideoProvider::with_backend(vaapi()).with_output(OutputPreference::Native),
        ));
        providers
    }
    #[cfg(not(target_os = "linux"))]
    default_providers().unwrap_or_else(ffmpeg_media::providers)
}

/// hwmedia's VA-API backend, probed once per process (it loads libva and opens the GPU's render node) and shared
/// by every zero-copy player.
// The probe runs on the first caller's thread: decoding_for asks on GPUI's background executor, never the UI thread
// (3.0-3.4 ms once on Intel, release). The render node stays open for the process.
#[cfg(all(feature = "hwdec", target_os = "linux"))]
fn vaapi() -> Arc<hwmedia::VaapiBackend> {
    static VAAPI: std::sync::OnceLock<Arc<hwmedia::VaapiBackend>> = std::sync::OnceLock::new();
    Arc::clone(VAAPI.get_or_init(|| Arc::new(hwmedia::VaapiBackend::probe())))
}

/// The PCI vendor id of the GPU VA-API decodes on (0x8086 Intel, 0x1002 AMD, 0x10de NVIDIA), from sysfs; `None`
/// without a VA-API decoder.
#[cfg(all(feature = "hwdec", target_os = "linux"))]
pub(crate) fn vaapi_vendor() -> Option<u16> {
    use hwmedia::Backend;
    let bus = vaapi()
        .capabilities()
        .entries
        .iter()
        .find_map(|entry| entry.device.as_ref()?.pci_bus_id.clone())?;
    let vendor = std::fs::read_to_string(format!("/sys/bus/pci/devices/{bus}/vendor")).ok()?;
    u16::from_str_radix(vendor.trim().trim_start_matches("0x"), 16).ok()
}

/// The URL lumina opens for `source`, refusing what it shouldn't open.
fn source_url(source: &Source) -> Result<String, PlayerError> {
    match source {
        Source::Path(path) => {
            let text = path
                .to_str()
                .ok_or_else(|| PlayerError::InvalidSource("the path isn't valid UTF-8".into()))?;
            if text.contains('\0') || text.is_empty() {
                return Err(PlayerError::InvalidSource(
                    "empty path or NUL in the path".into(),
                ));
            }
            let absolute = std::path::absolute(path)
                .map_err(|e| PlayerError::InvalidSource(e.to_string()))?
                .to_string_lossy()
                .into_owned();
            // lumina percent-decodes file:// URLs, so a literal '%' in a file name must be escaped.
            Ok(format!("file://{}", absolute.replace('%', "%25")))
        }
        Source::Url(url) => {
            // Only schemes we mean to play: FFmpeg would otherwise open its other protocols (concat:, pipe:...).
            let scheme = url.split_once("://").map(|(s, _)| s.to_ascii_lowercase());
            match scheme.as_deref() {
                Some("http" | "https" | "file") if !url.contains('\0') => Ok(url.clone()),
                _ => Err(PlayerError::InvalidSource(
                    "only http, https and file URLs play".into(),
                )),
            }
        }
        // Served by our loopback server instead (Player::open); this placeholder is never opened.
        #[cfg(feature = "torrents")]
        Source::Torrent(_) => Ok(String::new()),
    }
}

/// What the probe thread finds.
#[derive(Default)]
struct Probe {
    colour: Option<ColourInfo>,
    video_tracks: Vec<VideoTrack>,
    video_track: Option<usize>,
    programs: Vec<Program>,
    /// Whether the container has an audio stream; `None` when it couldn't be read.
    has_sound: Option<bool>,
    subtitles: Vec<(SubtitleTrack, usize)>,
    beside: Vec<PathBuf>,
}

/// The video stream's colour tags and the subtitle tracks, read from the container without starting a decoder,
/// and the subtitle files beside a local `file`.
/// Whether lumina's audio clock times frames rather than ours. lumina marks its audio handle available as soon as it
/// starts the audio thread (`frame_queue.rs:855`), before it knows whether there's any sound, and clears it only once
/// opening finds none: under load that took hundreds of ms, and a silent source's frames all came out untimed. A
/// source the probe found silent is timed by our clock; an unknown one trusts the handle as before.
fn follows_audio_clock(has_sound: Option<bool>, audio_available: bool) -> bool {
    has_sound != Some(false) && audio_available
}

fn probe(
    url: &str,
    file: Option<&Path>,
    provider: &dyn DemuxerProvider,
    cancel: Arc<AtomicBool>,
    video_stream: Option<usize>,
) -> Probe {
    let beside = file.map_or_else(Vec::new, crate::subtitles::beside);
    // Through the player's cache: a network source isn't fetched again for it.
    let Ok(demuxer) = provider.open_cancellable(url, cancel) else {
        return Probe {
            beside,
            ..Probe::default()
        };
    };
    let info = demuxer.info();
    // The stream lumina plays: the one asked for, as it chooses.
    let video = lumina_video_core::media_decoder::chosen_video_stream(info, video_stream);
    Probe {
        colour: video.and_then(lumina_video_core::ffmpeg_media::stream_colour),
        video_tracks: info
            .streams_of(StreamKind::Video)
            .map(|s| VideoTrack {
                index: s.index,
                width: s.width,
                height: s.height,
                codec: s.codec.clone(),
                language: s.language.clone(),
                title: s.title.clone(),
            })
            .collect(),
        video_track: video.map(|s| s.index),
        programs: programs_of(info),
        has_sound: Some(info.best(StreamKind::Audio).is_some()),
        subtitles: crate::subtitles::embedded_tracks(info),
        beside,
    }
}

/// A source's programs (VLC's Playback ▸ Program), when it has more than one: an MPEG-TS recording carrying several
/// channels. An adaptive stream's variants aren't programs here (they have bitrates; see [`Player::variants`]).
fn programs_of(info: &lumina_video_core::media_backend::ContainerInfo) -> Vec<Program> {
    if info.programs.len() < 2 || info.programs.iter().any(|p| p.bit_rate > 0) {
        return Vec::new();
    }
    let kind_of = |i: &usize| info.streams.get(*i).map(|s| s.kind);
    info.programs
        .iter()
        .enumerate()
        .map(|(n, p)| Program {
            number: n + 1,
            video: p
                .streams
                .iter()
                .copied()
                .find(|i| kind_of(i) == Some(StreamKind::Video)),
            audio: p
                .streams
                .iter()
                .copied()
                .filter(|i| kind_of(i) == Some(StreamKind::Audio))
                .collect(),
        })
        .filter(|p| p.video.is_some() || !p.audio.is_empty())
        .collect()
}

/// lumina's audio output for a player opened with `mix`: as its default (stereo layouts, no passthrough) otherwise.
fn audio_output(mix: crate::MixMode) -> lumina_video_core::audio_passthrough::AudioOutputCaps {
    lumina_video_core::audio_passthrough::AudioOutputCaps {
        mix,
        ..Default::default()
    }
}

/// The furthest subtitles can be moved: ten minutes either way.
pub const MAX_SUBTITLE_DELAY_MS: i64 = 600_000;

/// The subtitle time to show at `position` with subtitles `delay_ms` late: `position - delay`, not before 0.
fn shifted(position: Duration, delay_ms: i64) -> Duration {
    let by = Duration::from_millis(delay_ms.unsigned_abs());
    if delay_ms >= 0 {
        position.saturating_sub(by)
    } else {
        position.saturating_add(by)
    }
}

/// Whether `on` has held for [`STALL`] without a break by `now`; `since` keeps when it started.
fn lasted(on: bool, since: &Cell<Option<Instant>>, now: Instant) -> bool {
    if !on {
        since.set(None);
        return false;
    }
    let start = since.get().unwrap_or(now);
    since.set(Some(start));
    now.saturating_duration_since(start) >= STALL
}

/// How many times a step back goes further back (twice as far each time) when what arrives isn't earlier than where
/// it started: from three quarters of a 30 fps frame, six doublings reach 1.6 s.
pub const STEP_BACK_RETRIES: u8 = 6;

/// What [`Player::step_back`] did, or how it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepBack {
    /// A seek to the previous frame is under way (the frame arrives through `poll`), or it arrived.
    Moved,
    /// This is the first frame: nothing earlier to show.
    AtStart,
    /// Nothing to step back from (opening, or no frame shown yet).
    Unavailable,
}

/// One step back under way: where it started, how far back the first try went, the retries so far.
#[derive(Debug, Clone, Copy)]
struct StepBackTry {
    from: Duration,
    back: Duration,
    tries: u8,
}

impl StepBackTry {
    /// `back` before `from`, doubled per retry: an exact seek shows the first frame at or after it.
    fn target(self, first: Duration) -> Duration {
        let back = self.back.saturating_mul(1 << self.tries);
        self.from.saturating_sub(back).max(first)
    }

    /// The next try, if any left and there's earlier room to go.
    fn retry(self, first: Duration) -> Option<Self> {
        (self.tries < STEP_BACK_RETRIES && self.target(first) > first).then_some(Self {
            tries: self.tries + 1,
            ..self
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// lumina's read-ahead and audio-clock blips of a few milliseconds aren't buffering; one that lasts is, and ends
    /// at once.
    #[test]
    fn only_a_lag_that_lasts_is_buffering() {
        let since = Cell::new(None);
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        assert!(!lasted(true, &since, at(0)));
        assert!(!lasted(true, &since, at(499)));
        assert!(!lasted(false, &since, at(510)), "a blip ends");
        assert!(!lasted(true, &since, at(520)), "a new one waits again");
        assert!(lasted(true, &since, at(1_020)));
        assert!(!lasted(false, &since, at(1_030)), "playing again at once");
    }

    #[test]
    fn a_source_probed_silent_is_timed_by_our_clock() {
        // The handle claiming sound early, before lumina finds there's none, mustn't untime a silent source.
        assert!(!follows_audio_clock(Some(false), true));
        assert!(follows_audio_clock(Some(true), true));
        // Unknown (probe not done or failed): trust the handle, as before.
        assert!(follows_audio_clock(None, true));
        assert!(!follows_audio_clock(None, false));
        assert!(!follows_audio_clock(Some(true), false));
    }

    #[test]
    fn sources_become_urls() {
        let path = Source::Path(PathBuf::from("/tmp/100% bunny.mp4"));
        assert_eq!(
            source_url(&path).as_deref(),
            Ok("file:///tmp/100%25 bunny.mp4")
        );
        let url = Source::Url("https://example.org/a.m3u8".into());
        assert_eq!(
            source_url(&url).as_deref(),
            Ok("https://example.org/a.m3u8")
        );
        for bad in ["concat:/a|/b", "pipe:0", "ftp://x/y", "/no/scheme"] {
            assert!(source_url(&Source::Url(bad.into())).is_err(), "{bad}");
        }
        assert!(source_url(&Source::Path(PathBuf::new())).is_err());
    }

    #[test]
    fn bad_ranges_and_speeds_are_refused() {
        let s = |secs| Some(Duration::from_secs(secs));
        let open = Player::open(&Source::Path("/nonexistent.mp4".into()), s(5), s(5));
        assert!(matches!(open, Err(PlayerError::InvalidRange)));
        let mut player = Player::open(&Source::Path("/nonexistent.mp4".into()), None, None)
            .expect("opens lazily");
        assert_eq!(player.set_speed(8.0), Err(PlayerError::InvalidSpeed(8.0)));
        assert!(player.set_speed(f32::NAN).is_err());
        assert_eq!(
            player.select_audio_track(3),
            Err(PlayerError::NoSuchTrack(3))
        );
    }
}
