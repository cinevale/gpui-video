//! Subtitles: the source's own tracks, files added by the user (mpv's `sub-add`), and files beside the video with
//! the same name (`sub-auto`). Text formats (ASS/SSA with their full styling; SRT, `WebVTT` and others through
//! `FFmpeg`'s conversion to ASS, for one look) are drawn by libass; bitmap formats (PGS, DVD, DVB) are decoded by
//! `FFmpeg` into images. Either way the result is a BGRA [`SubtitleImage`] for the current video position, which
//! [`VideoView`](crate::VideoView) draws over the picture.
//!
//! Threads: a track's packets are read and decoded on a reader thread owned by the [`Player`](crate::Player)
//! (stopped and joined when the track changes or the player is dropped), a little ahead of the position;
//! rendering happens on the player's own thread.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;

use ffmpeg_next as ffmpeg;
use lumina_video_core::media_backend::{ContainerInfo, StreamKind};

use crate::ass::{Ass, TextBox};
use crate::ff;
use crate::subtitle_timing::{SubtitleDuration, TimedCue, retime, text_rank_ms};

/// A subtitle track the player can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTrack {
    /// Stable for the player's life: give it to [`Player::select_subtitle_track`](crate::Player).
    pub id: u32,
    /// Language tag, as the file says it (e.g. `eng`, or `en` from a file name like `film.en.srt`).
    pub language: Option<String>,
    /// The track's title, if the file names it.
    pub title: Option<String>,
    /// `FFmpeg`'s codec name (`subrip`, `ass`, `hdmv_pgs_subtitle`...), when known before the track is opened.
    pub codec: Option<String>,
    /// A picture-based format (PGS, DVD, DVB).
    pub bitmap: bool,
    /// Marked as the default track.
    pub default: bool,
    /// Marked as forced (only the parts in another language).
    pub forced: bool,
    /// The file it comes from, for an added or auto-loaded file; `None` for the source's own tracks.
    pub file: Option<PathBuf>,
}

/// A rendered subtitle: `width * height` straight-alpha BGRA pixels placed at `(x, y)` in a `canvas`-sized
/// picture, which maps onto the area where the video is shown. A new `bgra` allocation means a new picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Left edge in the canvas.
    pub x: u32,
    /// Top edge in the canvas.
    pub y: u32,
    /// The picture's coordinate space: the display size for text, the subtitle's own canvas for bitmaps.
    pub canvas: (u32, u32),
    /// The pixels.
    pub bgra: Arc<[u8]>,
}

/// The subtitles showing at one moment: the primary track's, and the secondary track's placed beside it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubtitleImages {
    /// The primary track's, as [`Player::subtitle`](crate::Player::subtitle) gives it.
    pub primary: Option<SubtitleImage>,
    /// The secondary track's: text moved where [`SecondaryPlace`] says; a bitmap where its stream puts it.
    pub secondary: Option<SubtitleImage>,
}

/// Where a secondary text track shows (VLC's secondary subtitle placement).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SecondaryPlace {
    /// Stacked just above the primary's text, or where the primary would be when none shows.
    #[default]
    AbovePrimary,
    /// At the top of the picture, as far from the top as it would sit from the bottom.
    Top,
}

/// How far ahead of the position the reader decodes: what a slow read can absorb before a cue shows late.
const READ_AHEAD: Duration = Duration::from_secs(30);
/// Where the reader starts after a seek, before its target, to pick up cues already showing there.
// shortcut: a cue that started more than this before the seek target isn't shown (mpv refreshes from its cache);
// read further back if long cues turn up.
const LOOKBACK: Duration = Duration::from_secs(10);
/// Decoded cues waiting for the player. Full: the reader waits (backpressure), at most `READ_AHEAD`'s worth.
const CUE_QUEUE: usize = 256;
/// Bitmap cues kept in memory; the oldest go first.
const MAX_PICTURES: usize = 128;
/// The largest subtitle file we open (a full SRT or ASS file is far smaller; the cap bounds a hostile one).
pub const MAX_FILE_BYTES: u64 = 64 << 20;
/// File names that load by themselves beside a video, at most this many.
const MAX_BESIDE: usize = 32;
const EXTENSIONS: [&str; 5] = ["srt", "ass", "ssa", "vtt", "sup"];

/// Where a track's packets come from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Origin {
    /// The stream with this index in the source.
    Embedded(usize),
    /// A file of its own.
    File(PathBuf),
    /// Closed captions in the video, which lumina reads from the video packets: its subtitle track with this index.
    Captions(u32),
}

/// The captions' script: `FFmpeg`'s plain-text one (its `Default` style is replaced by the [`SubtitleStyle`]).
const CAPTION_HEADER: &str = "[Script Info]\nScriptType: v4.00+\nPlayResX: 384\nPlayResY: 288\n\
ScaledBorderAndShadow: yes\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, \
OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, \
Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,16,&Hffffff,&Hffffff,&H0,&H0,0,0,0,0,\
100,100,0,0,1,1,0,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, \
Effect, Text\n";

/// How plain text subtitles look (VLC's subtitle options): SRT, `WebVTT` and closed captions, not ASS/SSA tracks,
/// which carry their own styling (as mpv leaves them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleStyle {
    /// A font family the system has (`sans-serif`, `serif`, `monospace`, or a name).
    pub font: String,
    /// The text's colour, red, green and blue.
    pub colour: (u8, u8, u8),
    /// A dark box behind the text instead of an outline around it.
    pub boxed: bool,
    /// How far above the bottom the text sits, in percent of the picture's height (at most 50).
    pub raise: u8,
}

impl Default for SubtitleStyle {
    /// White sans-serif text with a black outline at the bottom: `FFmpeg`'s style for plain text.
    fn default() -> Self {
        Self {
            font: "sans-serif".into(),
            colour: (255, 255, 255),
            boxed: false,
            raise: 0,
        }
    }
}

impl SubtitleStyle {
    /// `header` (a plain-text track's ASS script header) with its `Default` style made this one.
    fn apply(&self, header: &[u8]) -> Vec<u8> {
        let text = String::from_utf8_lossy(header);
        let play_res_y: u32 = text
            .lines()
            .find_map(|l| l.strip_prefix("PlayResY:"))
            .and_then(|v| v.trim().parse().ok())
            .filter(|&h| h > 0)
            .unwrap_or(288);
        // No comma, line break or control character from the name can reach the script.
        let font: String = self
            .font
            .chars()
            .filter(|c| *c != ',' && !c.is_control())
            .take(64)
            .collect();
        let font = if font.trim().is_empty() {
            "sans-serif".into()
        } else {
            font
        };
        let (r, g, b) = self.colour;
        let colour = format!("&H00{b:02X}{g:02X}{r:02X}");
        // A box: BorderStyle 3, drawn in the outline colour (62 % opaque black); else a 1 px black outline.
        let (border, outline_colour, outline) = if self.boxed {
            (3, "&H60000000", 2)
        } else {
            (1, "&H00000000", 1)
        };
        let margin = 10 + u32::from(self.raise.min(50)) * play_res_y / 100;
        let style = format!(
            "Style: Default,{font},16,{colour},{colour},{outline_colour},&H80000000,0,0,0,0,100,100,0,0,{border},\
             {outline},0,2,10,10,{margin},1"
        );
        let mut out = String::with_capacity(text.len() + style.len());
        let mut replaced = false;
        for line in text.lines() {
            if line.starts_with("Style: Default,") {
                out.push_str(&style);
                replaced = true;
            } else {
                out.push_str(line);
            }
            out.push('\n');
        }
        if !replaced {
            // No Default style (unusual for plain text): the header as it was.
            return header.to_vec();
        }
        out.into_bytes()
    }
}
/// A caption shows at most this long without a change.
const CAPTION_MS: i64 = 15_000;

/// A caption's text as an ASS event's text: line breaks as `\N`, no override blocks or escapes from the stream.
fn caption_event_text(text: &str) -> String {
    text.replace(['{', '}'], "")
        .replace('\\', "/")
        .replace('\n', "\\N")
}

/// The source's subtitle tracks as lumina's demuxer lists them, with their stream indexes.
pub(crate) fn embedded_tracks(info: &ContainerInfo) -> Vec<(SubtitleTrack, usize)> {
    info.streams_of(StreamKind::Subtitle)
        .map(|s| {
            let track = SubtitleTrack {
                id: 0,
                language: s.language.clone(),
                title: s.title.clone(),
                codec: Some(s.codec.clone()),
                bitmap: s.bitmap_subtitle,
                default: s.default,
                forced: s.forced,
                file: None,
            };
            (track, s.index)
        })
        .collect()
}

/// Subtitle files beside `video` that belong to it (mpv's `sub-auto`): `<name>.srt`, `.ass`, `.ssa`, `.vtt` or
/// `.sup`, with language and flags allowed between (`film.en.srt`, `film.fr.forced.ass`). Sorted by name. Runs on
/// the probe thread: it lists a folder, which may be slow on a network drive.
pub(crate) fn beside(video: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (video.parent(), video.file_stem().and_then(|s| s.to_str()))
    else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|path| {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            let Some(rest) = name.strip_prefix(stem).and_then(|r| r.strip_prefix('.')) else {
                return false;
            };
            let extension = rest.rsplit('.').next().unwrap_or(rest).to_ascii_lowercase();
            EXTENSIONS.contains(&extension.as_str()) && path.is_file()
        })
        .take(MAX_BESIDE * 4)
        .collect();
    found.sort();
    found.truncate(MAX_BESIDE);
    found
}

/// A track for a subtitle file: its language from the name (`film.en.srt`), forced if the name says so.
fn file_track(path: &Path) -> SubtitleTrack {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let parts: Vec<&str> = name.split('.').collect();
    // Between the video's name and the extension: language and flags.
    let middle = parts.get(1..parts.len().saturating_sub(1)).unwrap_or(&[]);
    let language = middle
        .iter()
        .find(|p| (2..=3).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphabetic()))
        .map(|p| p.to_ascii_lowercase());
    SubtitleTrack {
        id: 0,
        language,
        title: None,
        codec: None,
        bitmap: name.to_ascii_lowercase().ends_with(".sup"),
        default: false,
        forced: middle.iter().any(|p| p.eq_ignore_ascii_case("forced")),
        file: Some(path.to_path_buf()),
    }
}

/// Why a subtitle file or track wasn't used.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum SubtitleError {
    /// No track with that id.
    #[error("no subtitle track {0}")]
    NoSuchTrack(u32),
    /// The file isn't there, isn't a file, or is larger than [`MAX_FILE_BYTES`].
    #[error("can't use this subtitle file: {0}")]
    BadFile(String),
    /// The track couldn't be read or decoded; the message says why.
    #[error("the subtitles couldn't be read: {0}")]
    Read(String),
    /// The track is already shown as the other one (primary or secondary): one track can't be both.
    #[error("subtitle track {0} is already shown")]
    SameTrack(u32),
}

/// The player's subtitle tracks and the one being shown.
pub(crate) struct Subtitles {
    tracks: Vec<(SubtitleTrack, Origin)>,
    selected: Option<u32>,
    active: Option<Active>,
    error: Option<SubtitleError>,
    /// A second track shown at the same time (never the same as `selected`), with its own reader.
    secondary: Option<u32>,
    secondary_active: Option<Active>,
    secondary_error: Option<SubtitleError>,
    pub(crate) secondary_place: SecondaryPlace,
    /// How long text cues stay, on both tracks.
    duration: SubtitleDuration,
    /// The secondary's last placed image and what it was made from (its drawn pixels, its top), so an unchanged one
    /// is handed out again with the same pixels.
    secondary_placed: Option<(Arc<[u8]>, u32, SubtitleImage)>,
    /// How the source is opened again for an embedded track (its headers, checked TLS).
    pub(crate) network: crate::network::NetworkOptions,
    /// Text subtitles' size, times their styled size.
    pub(crate) text_scale: f64,
    /// How plain text subtitles look.
    pub(crate) style: SubtitleStyle,
    /// Repaints counted to look for closed captions every 30th, until found.
    caption_look: u32,
}

impl Subtitles {
    pub(crate) fn new() -> Self {
        Self {
            tracks: Vec::new(),
            selected: None,
            active: None,
            error: None,
            secondary: None,
            secondary_active: None,
            secondary_error: None,
            secondary_place: SecondaryPlace::default(),
            duration: SubtitleDuration::Normal,
            secondary_placed: None,
            network: crate::network::NetworkOptions::default(),
            text_scale: 1.0,
            style: SubtitleStyle::default(),
            caption_look: 0,
        }
    }

    /// Whether to ask lumina for closed captions on this repaint: every 30th, until they're found.
    pub(crate) fn look_for_captions(&mut self) -> bool {
        self.caption_look = self.caption_look.wrapping_add(1);
        self.caption_look % 30 == 1 && !self.has_captions()
    }

    /// Adds the source's tracks and the files beside it, once probed, and picks one as mpv would without a
    /// language preference: a file beside the video first, else a track marked default (or forced).
    pub(crate) fn found(
        &mut self,
        embedded: Vec<(SubtitleTrack, usize)>,
        beside: Vec<PathBuf>,
    ) -> Option<u32> {
        for (track, stream) in embedded {
            self.push(track, Origin::Embedded(stream));
        }
        let mut first_file = None;
        for path in beside {
            let id = self.push(file_track(&path), Origin::File(path));
            first_file.get_or_insert(id);
        }
        if self.selected.is_some() {
            // Chosen before the source finished opening (a file added at once): that choice stands.
            return None;
        }
        first_file.or_else(|| {
            self.tracks
                .iter()
                .find(|(t, _)| t.default || t.forced)
                .map(|(t, _)| t.id)
        })
    }

    /// Lists the video's closed captions (lumina found some, as its subtitle track `lumina`), once.
    pub(crate) fn found_captions(&mut self, lumina: u32) {
        if !self.has_captions() {
            let track = SubtitleTrack {
                id: 0,
                language: None,
                title: Some("Closed captions".into()),
                codec: Some("eia_608".into()),
                bitmap: false,
                default: false,
                forced: false,
                file: None,
            };
            self.push(track, Origin::Captions(lumina));
        }
    }

    pub(crate) fn has_captions(&self) -> bool {
        self.tracks
            .iter()
            .any(|(_, o)| matches!(o, Origin::Captions(_)))
    }

    /// lumina's subtitle track to decode: the captions while they're shown, as the primary or the secondary (there's
    /// one captions track, and a track is never both).
    pub(crate) fn lumina_track(&self) -> Option<u32> {
        self.tracks.iter().find_map(|(t, o)| match o {
            Origin::Captions(lumina) if [self.selected, self.secondary].contains(&Some(t.id)) => {
                Some(*lumina)
            }
            _ => None,
        })
    }

    fn push(&mut self, mut track: SubtitleTrack, origin: Origin) -> u32 {
        // Ids from 1, as mpv numbers tracks; a player won't see 2^32 tracks.
        let id = u32::try_from(self.tracks.len() + 1).unwrap_or(u32::MAX);
        track.id = id;
        self.tracks.push((track, origin));
        id
    }

    pub(crate) fn tracks(&self) -> Vec<SubtitleTrack> {
        self.tracks.iter().map(|(t, _)| t.clone()).collect()
    }

    pub(crate) fn selected(&self) -> Option<u32> {
        self.selected
    }

    pub(crate) fn error(&self) -> Option<SubtitleError> {
        self.error.clone()
    }

    pub(crate) fn secondary(&self) -> Option<u32> {
        self.secondary
    }

    pub(crate) fn secondary_error(&self) -> Option<SubtitleError> {
        self.secondary_error.clone()
    }

    fn origin(&self, id: Option<u32>) -> Result<Option<Origin>, SubtitleError> {
        id.map(|id| {
            self.tracks
                .iter()
                .find(|(t, _)| t.id == id)
                .map(|(_, o)| o.clone())
                .ok_or(SubtitleError::NoSuchTrack(id))
        })
        .transpose()
    }

    /// Adds a subtitle file as a track (mpv's `sub-add`), returning its id.
    pub(crate) fn add(&mut self, path: &Path) -> Result<u32, SubtitleError> {
        let meta = std::fs::metadata(path).map_err(|e| SubtitleError::BadFile(e.to_string()))?;
        if !meta.is_file() {
            return Err(SubtitleError::BadFile("not a file".into()));
        }
        if meta.len() > MAX_FILE_BYTES {
            return Err(SubtitleError::BadFile(format!(
                "larger than {} MiB",
                MAX_FILE_BYTES >> 20
            )));
        }
        if path.to_str().is_none_or(|p| p.contains('\0')) {
            return Err(SubtitleError::BadFile("the path isn't valid UTF-8".into()));
        }
        Ok(self.push(file_track(path), Origin::File(path.to_path_buf())))
    }

    /// Shows track `id` from `position` (`None` turns subtitles off). `source` is the URL lumina plays.
    pub(crate) fn select(
        &mut self,
        id: Option<u32>,
        source: &str,
        position: Duration,
    ) -> Result<(), SubtitleError> {
        let origin = self.origin(id)?;
        // Dropping the old reader stops and joins its thread.
        self.active = None;
        self.error = None;
        self.selected = id;
        if id.is_some() && id == self.secondary {
            // The newest choice wins: the track moves from secondary to primary.
            self.secondary = None;
            self.secondary_active = None;
            self.secondary_error = None;
        }
        if let Some(origin) = origin {
            let mut active = Active::start(origin, source, position, &self.network, &self.style)?;
            active.set_duration(self.duration);
            self.active = Some(active);
        }
        Ok(())
    }

    /// Shows track `id` as the secondary from `position` (`None` turns it off); never the primary's track.
    pub(crate) fn select_secondary(
        &mut self,
        id: Option<u32>,
        source: &str,
        position: Duration,
    ) -> Result<(), SubtitleError> {
        if let Some(id) = id.filter(|id| Some(*id) == self.selected) {
            return Err(SubtitleError::SameTrack(id));
        }
        let origin = self.origin(id)?;
        // Dropping the old reader stops and joins its thread.
        self.secondary_active = None;
        self.secondary_error = None;
        self.secondary_placed = None;
        self.secondary = id;
        if let Some(origin) = origin {
            let mut active = Active::start(origin, source, position, &self.network, &self.style)?;
            active.set_duration(self.duration);
            self.secondary_active = Some(active);
        }
        Ok(())
    }

    /// Plain text subtitles look as `style` says from now on; the track showing starts again from `position` to be
    /// drawn that way.
    pub(crate) fn set_style(
        &mut self,
        style: SubtitleStyle,
        source: &str,
        position: Duration,
    ) -> Result<(), SubtitleError> {
        if style == self.style {
            return Ok(());
        }
        self.style = style;
        let secondary = self.secondary_active.is_some().then_some(self.secondary);
        if self.active.is_some() {
            self.select(self.selected, source, position)?;
        }
        if let Some(secondary) = secondary {
            self.select_secondary(secondary, source, position)?;
        }
        Ok(())
    }

    pub(crate) fn duration(&self) -> SubtitleDuration {
        self.duration
    }

    /// Text cues on both tracks stay as `duration` says from now on (bitmap cues keep their own times).
    pub(crate) fn set_duration(&mut self, duration: SubtitleDuration) {
        self.duration = duration;
        for active in [&mut self.active, &mut self.secondary_active]
            .into_iter()
            .flatten()
        {
            active.set_duration(duration);
        }
    }

    /// The position jumped: the reader starts again from there.
    pub(crate) fn seek(&mut self, position: Duration) {
        for active in [&mut self.active, &mut self.secondary_active]
            .into_iter()
            .flatten()
        {
            active.seek(position);
        }
    }

    /// The subtitles showing: the primary's at `position`, the secondary's at `secondary_at` (its own delay), for
    /// a video shown at `display` pixels and stored at `video` pixels; `caption` gives the closed caption showing
    /// at a position, for the captions track.
    pub(crate) fn images(
        &mut self,
        position: Duration,
        secondary_at: Duration,
        display: (u32, u32),
        video: (u32, u32),
        caption: impl Fn(Duration) -> Option<String>,
    ) -> SubtitleImages {
        let scale = self.text_scale;
        let primary = draw(
            self.active.as_mut(),
            &mut self.error,
            position,
            (display, video),
            scale,
            &caption,
        );
        let Some(secondary) = draw(
            self.secondary_active.as_mut(),
            &mut self.secondary_error,
            secondary_at,
            (display, video),
            scale,
            &caption,
        ) else {
            return SubtitleImages {
                primary,
                secondary: None,
            };
        };
        let text_box = self.secondary_active.as_ref().and_then(Active::text_box);
        let Some(text_box) = text_box else {
            // A bitmap keeps the place its stream gives it.
            return SubtitleImages {
                primary,
                secondary: Some(secondary),
            };
        };
        // The primary's top edge in display pixels: its text, or its picture scaled as it's shown.
        let primary_top = primary.as_ref().and_then(|image| {
            match self.active.as_ref().and_then(Active::text_box) {
                Some(b) => Some(b.y),
                None => u32::try_from(
                    u64::from(image.y) * u64::from(display.1) / u64::from(image.canvas.1.max(1)),
                )
                .ok(),
            }
        });
        let top = secondary_top(text_box, primary_top, self.secondary_place, display.1);
        if let Some((from, at, placed)) = &self.secondary_placed
            && Arc::ptr_eq(from, &secondary.bgra)
            && *at == top
        {
            return SubtitleImages {
                primary,
                secondary: Some(placed.clone()),
            };
        }
        let placed = crop(&secondary, text_box, top);
        self.secondary_placed = Some((Arc::clone(&secondary.bgra), top, placed.clone()));
        SubtitleImages {
            primary,
            secondary: Some(placed),
        }
    }
}

/// One track's image at `position` (`sizes`: the display's and the video's), with its reader's failure kept in
/// `error`.
fn draw(
    active: Option<&mut Active>,
    error: &mut Option<SubtitleError>,
    position: Duration,
    (display, video): ((u32, u32), (u32, u32)),
    text_scale: f64,
    caption: &impl Fn(Duration) -> Option<String>,
) -> Option<SubtitleImage> {
    let active = active?;
    if active.reader.is_none() {
        active.show_caption(caption(position), position);
    }
    if let Err(e) = active.take_cues(position) {
        *error = Some(e);
    }
    // A text track's renderer (new, or the size changed) draws at the size asked for; what it drew before is
    // stale.
    if let Some(ass) = active.ass.as_mut()
        && (ass.font_scale() - text_scale).abs() > f64::EPSILON
    {
        ass.set_font_scale(text_scale);
        active.drawn = None;
    }
    active.image(position, display, video)
}

/// The space between a secondary text and the primary's, for a display `height` pixels high: 8 at 720.
fn gap(height: u32) -> u32 {
    height / 90
}

/// Where a secondary text drawn in `text_box` goes, as its top edge in a display `height` high: moved up just above
/// the primary (whose top is `primary_top`) when they'd overlap, as VLC pushes a secondary away, or mirrored to the
/// top.
fn secondary_top(
    text_box: TextBox,
    primary_top: Option<u32>,
    place: SecondaryPlace,
    height: u32,
) -> u32 {
    let bottom = text_box.y.saturating_add(text_box.height);
    match place {
        SecondaryPlace::Top => height.saturating_sub(bottom),
        SecondaryPlace::AbovePrimary => match primary_top {
            Some(top) if bottom.saturating_add(gap(height)) > top => top
                .saturating_sub(gap(height))
                .saturating_sub(text_box.height),
            _ => text_box.y,
        },
    }
}

/// `image` (a whole-display text picture) cut to `text_box` and placed with its top at `top`.
fn crop(image: &SubtitleImage, text_box: TextBox, top: u32) -> SubtitleImage {
    let stride = image.width as usize * 4;
    let (x, w) = (text_box.x as usize * 4, text_box.width as usize * 4);
    let mut bgra = Vec::with_capacity(w * text_box.height as usize);
    for row in text_box.y..text_box.y.saturating_add(text_box.height) {
        let at = row as usize * stride + x;
        // The box lies inside the picture libass drew (`Ass::render`); a short row would only mean a smaller picture.
        if let Some(line) = image.bgra.get(at..at + w) {
            bgra.extend_from_slice(line);
        }
    }
    let height = u32::try_from(bgra.len() / w.max(1)).unwrap_or(0);
    SubtitleImage {
        width: text_box.width,
        height,
        x: text_box.x,
        y: top,
        canvas: image.canvas,
        bgra: bgra.into(),
    }
}

/// What the reader thread sends.
enum Cue {
    /// The ASS script header, first, for a text track.
    /// `plain`: not ASS/SSA, so drawn in the [`SubtitleStyle`].
    Header { header: Vec<u8>, plain: bool },
    /// A text event: a Matroska-style ASS line, from `start_ms` for `duration_ms`.
    Text {
        start_ms: i64,
        duration_ms: i64,
        line: String,
    },
    /// A bitmap subtitle from `start` (until `end`, or the next one); no image clears the screen.
    Picture(Picture),
    /// Reading stopped for good: the track can't be read.
    Failed(String),
}

#[derive(Clone)]
struct Picture {
    start: Duration,
    end: Option<Duration>,
    image: Option<SubtitleImage>,
}

/// The track being shown: its reader, and what has been decoded so far.
struct Active {
    /// `None` for the captions, which lumina decodes.
    reader: Option<Reader>,
    /// The caption drawn now, and how many have been (libass's event numbers).
    caption: (Option<String>, usize),
    /// How a plain text track looks.
    style: SubtitleStyle,
    ass: Option<Ass>,
    // Text events by start and text, so cues read again after a seek aren't drawn twice.
    seen: HashSet<(i64, String)>,
    // Bitmap cues by start time.
    pictures: Vec<Picture>,
    // The last image libass drew and what for (time, size), and the box its text covers, so an unchanged one is
    // handed out again.
    drawn: Option<(i64, (u32, u32), Option<Drawn>)>,
    /// The text cues read so far, by start: their times, text and rank, for retiming.
    cues: Vec<TextCue>,
    /// How long text cues stay.
    duration: SubtitleDuration,
    /// The cue times `[from, to)` whose retimed events libass holds; `None` when they must be added again (a cue
    /// arrived, the mode changed). Unused in `Normal`, where libass holds every cue at its own time.
    window: Option<(i64, i64)>,
}

/// One text cue as read: its file times, the event line after its `ReadOrder`, and its text's rank.
struct TextCue {
    start_ms: i64,
    duration_ms: i64,
    line: String,
    rank_ms: u32,
}

/// The `Text` field of an event line after its `ReadOrder` (`Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`).
fn event_text(line: &str) -> &str {
    line.splitn(8, ',').nth(7).unwrap_or("")
}

/// Cues this far around the position are in libass while retimed (the reader's own lookback and read-ahead).
const WINDOW_BACK_MS: i64 = 10_000;
const WINDOW_AHEAD_MS: i64 = 30_000;

/// A text track's picture and the box its text covers in it.
type Drawn = (SubtitleImage, TextBox);

impl Active {
    fn start(
        origin: Origin,
        source: &str,
        position: Duration,
        network: &crate::network::NetworkOptions,
        style: &SubtitleStyle,
    ) -> Result<Self, SubtitleError> {
        let (location, stream) = match origin {
            Origin::Embedded(stream) => (
                lumina_video_core::ffmpeg_media::input_location(source).into_owned(),
                Some(stream),
            ),
            Origin::File(path) => (path.to_string_lossy().into_owned(), None),
            Origin::Captions(_) => {
                let ass = Ass::new(&style.apply(CAPTION_HEADER.as_bytes()))
                    .ok_or_else(|| SubtitleError::Read("libass couldn't start".into()))?;
                return Ok(Self {
                    reader: None,
                    caption: (None, 0),
                    style: style.clone(),
                    ass: Some(ass),
                    seen: HashSet::new(),
                    pictures: Vec::new(),
                    drawn: None,
                    cues: Vec::new(),
                    duration: SubtitleDuration::Normal,
                    window: None,
                });
            }
        };
        Ok(Self {
            reader: Some(Reader::spawn(location, stream, position, network.clone())?),
            caption: (None, 0),
            style: style.clone(),
            ass: None,
            seen: HashSet::new(),
            pictures: Vec::new(),
            drawn: None,
            cues: Vec::new(),
            duration: SubtitleDuration::Normal,
            window: None,
        })
    }

    /// The box the text drawn last covers, for a text track showing something.
    fn text_box(&self) -> Option<TextBox> {
        self.drawn
            .as_ref()
            .and_then(|(_, _, image)| image.as_ref().map(|(_, b)| *b))
    }

    fn seek(&mut self, position: Duration) {
        if let Some(reader) = &mut self.reader {
            reader.seek(position);
        }
        // Bitmap cues are read again from the new place; text events stay in libass (deduplicated).
        self.pictures.clear();
    }

    /// Takes what the reader decoded so far, and tells it where playback is.
    fn take_cues(&mut self, position: Duration) -> Result<(), SubtitleError> {
        let Some(reader) = &self.reader else {
            return Ok(());
        };
        reader.playhead.store(
            u64::try_from(position.as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        loop {
            let cue = match self.reader.as_ref().map(|r| r.cues.try_recv()) {
                Some(Ok(cue)) => cue,
                None | Some(Err(TryRecvError::Empty | TryRecvError::Disconnected)) => return Ok(()),
            };
            match cue {
                Cue::Header { header, plain } => {
                    let header = if plain {
                        self.style.apply(&header)
                    } else {
                        header
                    };
                    self.ass = Some(
                        Ass::new(&header)
                            .ok_or_else(|| SubtitleError::Read("libass couldn't start".into()))?,
                    );
                }
                Cue::Text {
                    start_ms,
                    duration_ms,
                    line,
                } => self.add_text(start_ms, duration_ms, &line),
                Cue::Picture(picture) => self.add_picture(picture, position),
                Cue::Failed(why) => return Err(SubtitleError::Read(why)),
            }
        }
    }

    /// The closed caption showing now: a change replaces the one drawn.
    fn show_caption(&mut self, text: Option<String>, position: Duration) {
        if text == self.caption.0 {
            return;
        }
        let Some(ass) = self.ass.as_mut() else {
            return;
        };
        ass.clear_events();
        if let Some(text) = &text {
            self.caption.1 += 1;
            let now = i64::try_from(position.as_millis()).unwrap_or(i64::MAX);
            let line = format!(
                "{},0,Default,,0,0,0,,{}",
                self.caption.1,
                caption_event_text(text)
            );
            ass.add_event(line.as_bytes(), now, CAPTION_MS);
        }
        self.caption.0 = text;
        self.drawn = None;
    }

    fn add_text(&mut self, start_ms: i64, duration_ms: i64, line: &str) {
        let Some(ass) = self.ass.as_mut() else {
            return;
        };
        // FFmpeg numbers events per decoder run (ReadOrder, the first field), so the same cue decoded again after
        // a seek gets a new number: dedupe on the rest, and number them ourselves.
        let text = line.split_once(',').map_or(line, |(_, rest)| rest);
        if !self.seen.insert((start_ms, text.to_owned())) {
            return;
        }
        let at = self.cues.partition_point(|c| c.start_ms <= start_ms);
        self.cues.insert(
            at,
            TextCue {
                start_ms,
                duration_ms,
                line: text.to_owned(),
                rank_ms: text_rank_ms(event_text(text)),
            },
        );
        if self.duration == SubtitleDuration::Normal {
            let line = format!("{},{text}", self.seen.len());
            ass.add_event(line.as_bytes(), start_ms, duration_ms);
        } else {
            // Its neighbours' ends may change: all are added again at the next picture.
            self.window = None;
        }
        self.drawn = None;
    }

    /// Text cues stay as `duration` says from now on.
    fn set_duration(&mut self, duration: SubtitleDuration) {
        if duration == self.duration {
            return;
        }
        self.duration = duration;
        self.window = None;
        self.drawn = None;
        if duration == SubtitleDuration::Normal
            && let Some(ass) = self.ass.as_mut()
            && self.reader.is_some()
        {
            // Back to every cue at its own time, as `add_text` keeps them in Normal.
            ass.clear_events();
            for (n, c) in self.cues.iter().enumerate() {
                let line = format!("{},{}", n + 1, c.line);
                ass.add_event(line.as_bytes(), c.start_ms, c.duration_ms);
            }
        }
    }

    /// Retimed modes: libass holds the cues around `now_ms` with their new ends, added again when a cue arrived, the
    /// mode changed, or playback left the window (a seek, or 20 s of playing).
    fn retime_around(&mut self, now_ms: i64) {
        if self.duration == SubtitleDuration::Normal || self.reader.is_none() {
            return;
        }
        let inside = self.window.is_some_and(|(from, to)| {
            now_ms >= from && now_ms.saturating_add(WINDOW_AHEAD_MS / 3) <= to
        });
        let Some(ass) = self.ass.as_mut().filter(|_| !inside) else {
            return;
        };
        let timed: Vec<TimedCue> = self
            .cues
            .iter()
            .map(|c| TimedCue {
                start_ms: c.start_ms,
                stop_ms: c.start_ms.saturating_add(c.duration_ms.max(0)),
                rank_ms: c.rank_ms,
            })
            .collect();
        let stops = retime(&timed, self.duration);
        let (from, to) = (
            now_ms.saturating_sub(WINDOW_BACK_MS),
            now_ms.saturating_add(WINDOW_AHEAD_MS),
        );
        ass.clear_events();
        for (n, (c, stop)) in self.cues.iter().zip(stops).enumerate() {
            if c.start_ms < to && stop > from {
                let line = format!("{},{}", n + 1, c.line);
                ass.add_event(line.as_bytes(), c.start_ms, stop - c.start_ms);
            }
        }
        self.window = Some((from, to));
        self.drawn = None;
    }

    fn add_picture(&mut self, picture: Picture, position: Duration) {
        let at = self.pictures.partition_point(|p| p.start < picture.start);
        if self
            .pictures
            .get(at)
            .is_some_and(|p| p.start == picture.start)
        {
            return;
        }
        self.pictures.insert(at, picture);
        // Keep the ones around the position; drop the oldest past the cap.
        let keep_from = position.saturating_sub(LOOKBACK);
        let old = self
            .pictures
            .iter()
            .take_while(|p| p.end.is_some_and(|end| end < keep_from))
            .count();
        self.pictures
            .drain(..old.max(self.pictures.len().saturating_sub(MAX_PICTURES)));
    }

    fn image(
        &mut self,
        position: Duration,
        display: (u32, u32),
        video: (u32, u32),
    ) -> Option<SubtitleImage> {
        let now = i64::try_from(position.as_millis()).unwrap_or(i64::MAX);
        self.retime_around(now);
        if let Some(ass) = self.ass.as_mut() {
            if let Some((at, size, image)) = &self.drawn
                && *at == now
                && *size == display
            {
                return image.as_ref().map(|(image, _)| image.clone());
            }
            let (rendered, changed) = ass.render(now, display, video);
            let keep = !changed
                && self
                    .drawn
                    .as_ref()
                    .is_some_and(|(_, size, _)| *size == display);
            let image = if keep {
                self.drawn.as_ref().and_then(|(_, _, image)| image.clone())
            } else {
                rendered.map(|(bgra, text_box)| {
                    let image = SubtitleImage {
                        width: display.0,
                        height: display.1,
                        x: 0,
                        y: 0,
                        canvas: display,
                        bgra: bgra.into(),
                    };
                    (image, text_box)
                })
            };
            let shown = image.as_ref().map(|(image, _)| image.clone());
            self.drawn = Some((now, display, image));
            return shown;
        }
        // The last bitmap cue that started by now, while it lasts (until its end, or the next cue).
        let at = self.pictures.partition_point(|p| p.start <= position);
        let current = self.pictures.get(at.checked_sub(1)?)?;
        let ends = current
            .end
            .or_else(|| self.pictures.get(at).map(|next| next.start));
        if ends.is_some_and(|end| position >= end) {
            return None;
        }
        current.image.clone()
    }
}

/// The reader thread and its channels. Dropping it stops and joins the thread.
// Field order is drop order: the cue receiver goes before the thread is joined (Drop), so a reader blocked on a
// full queue wakes up with an error and exits.
struct Reader {
    cues: Receiver<Cue>,
    seeks: SyncSender<Duration>,
    playhead: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Reader {
    fn spawn(
        location: String,
        stream: Option<usize>,
        position: Duration,
        network: crate::network::NetworkOptions,
    ) -> Result<Self, SubtitleError> {
        let (cue_tx, cues) = sync_channel(CUE_QUEUE);
        // One pending seek is enough: a newer one replaces it (Reader::seek drops the send when full).
        let (seeks, seek_rx) = sync_channel(4);
        let playhead = Arc::new(AtomicU64::new(
            u64::try_from(position.as_micros()).unwrap_or(u64::MAX),
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (playhead, stop) = (Arc::clone(&playhead), Arc::clone(&stop));
            std::thread::Builder::new()
                .name("gpui-video subtitles".into())
                .spawn(move || {
                    let failed = read(
                        &location, stream, position, &network, &stop, &playhead, &seek_rx, &cue_tx,
                    );
                    if let Err(why) = failed {
                        // The player may be gone already; then nobody needs to know.
                        let _ = cue_tx.send(Cue::Failed(why));
                    }
                })
                .map_err(|e| SubtitleError::Read(e.to_string()))?
        };
        Ok(Self {
            cues,
            seeks,
            playhead,
            stop,
            thread: Some(thread),
        })
    }

    fn seek(&self, position: Duration) {
        // A full queue means seeks are already waiting; the reader takes the newest, and the player sends the
        // position again with every frame.
        let _ = self.seeks.try_send(position);
        self.playhead.store(
            u64::try_from(position.as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Unblock a reader waiting to send: replace the receiver so the old one drops now.
        let (_, closed) = sync_channel(0);
        drop(std::mem::replace(&mut self.cues, closed));
        if let Some(thread) = self.thread.take() {
            // A reader that panicked has nothing left to clean up.
            let _ = thread.join();
        }
    }
}

fn us(d: Duration) -> i64 {
    i64::try_from(d.as_micros()).unwrap_or(i64::MAX)
}

/// Where lumina's position 0 is in the source, in ms: the earliest audio or video start (`ContainerInfo::origin`).
pub(crate) fn origin_ms(input: &ffmpeg::format::context::Input) -> i64 {
    input
        .streams()
        .filter(|s| {
            matches!(
                s.parameters().medium(),
                ffmpeg::media::Type::Video | ffmpeg::media::Type::Audio
            )
        })
        .filter_map(|s| {
            ms(
                Some(s.start_time()).filter(|&t| t != ffmpeg::ffi::AV_NOPTS_VALUE),
                s.time_base(),
            )
        })
        .min()
        .unwrap_or(0)
}

/// Milliseconds of `ticks` in `base`, or `None` if unset.
fn ms(ticks: Option<i64>, base: ffmpeg::Rational) -> Option<i64> {
    let ticks = i128::from(ticks?);
    let (num, den) = (i128::from(base.numerator()), i128::from(base.denominator()));
    if den == 0 {
        return None;
    }
    i64::try_from(ticks * num * 1000 / den).ok()
}

/// The reader thread: opens `location`, decodes the subtitle stream (`stream`, or the first one) and sends cues
/// until stopped, keeping `READ_AHEAD` ahead of the playhead and starting again after each seek.
#[allow(
    clippy::too_many_arguments,
    reason = "the reader thread's whole world, owned by Reader::spawn"
)]
fn read(
    location: &str,
    stream: Option<usize>,
    position: Duration,
    network: &crate::network::NetworkOptions,
    stop: &Arc<AtomicBool>,
    playhead: &AtomicU64,
    seeks: &Receiver<Duration>,
    cues: &SyncSender<Cue>,
) -> Result<(), String> {
    ffmpeg::init().map_err(|e| e.to_string())?;
    // shortcut: a second, demux-only open of the source (as the colour probe does), because lumina gives no access
    // to its demuxer's subtitle packets: a network source is fetched twice. Read lumina's packets when it can.
    let interrupt = Arc::clone(stop);
    let mut input = ffmpeg::format::input_with_interrupt_and_dictionary(
        location,
        move || interrupt.load(Ordering::Acquire),
        lumina_video_core::ffmpeg_media::open_dictionary(location, network),
    )
    .map_err(|e| format!("can't open: {e}"))?;
    let chosen = match stream {
        Some(index) => input.stream(index),
        None => input.streams().best(ffmpeg::media::Type::Subtitle),
    }
    .ok_or("no subtitle stream")?;
    let (index, base) = (chosen.index(), chosen.time_base());
    let context =
        ffmpeg::codec::Context::from_parameters(chosen.parameters()).map_err(|e| e.to_string())?;
    let mut decoder = context
        .decoder()
        .subtitle()
        .map_err(|e| format!("no decoder: {e}"))?;
    // lumina puts the earliest audio or video start at 0 (ContainerInfo::origin): so do we, for embedded tracks.
    let origin_ms = if stream.is_some() {
        origin_ms(&input)
    } else {
        0
    };
    if let Some(header) = ff::subtitle_header(&decoder) {
        let plain = !matches!(
            decoder.id(),
            ffmpeg::codec::Id::ASS | ffmpeg::codec::Id::SSA
        );
        cues.send(Cue::Header { header, plain })
            .map_err(|_| "player gone")?;
    }
    // From the start there's nothing to seek to (and a seek there can skip a .sup file's first segment).
    let mut pending = Some(position).filter(|p| !p.is_zero());
    let mut last_ms: Option<i64> = None;
    let mut ended = false;
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        while let Ok(newer) = seeks.try_recv() {
            pending = Some(newer);
        }
        if let Some(target) = pending.take() {
            let from = us(target.saturating_sub(LOOKBACK)) + origin_ms * 1000;
            // A source that can't seek is read on from where it is; cues before that are missed.
            let _ = input.seek(from, ..from);
            decoder.flush();
            last_ms = None;
            ended = false;
        }
        let limit = i64::try_from(playhead.load(Ordering::Relaxed) / 1000)
            .unwrap_or(i64::MAX)
            .saturating_add(i64::try_from(READ_AHEAD.as_millis()).unwrap_or(i64::MAX));
        if ended || last_ms.is_some_and(|at| at > limit) {
            // Far enough ahead (or at the end): wait for a seek, or for the playhead to move on.
            match seeks.recv_timeout(Duration::from_millis(100)) {
                Ok(target) => pending = Some(target),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            continue;
        }
        let mut packet = ffmpeg::Packet::empty();
        match packet.read(&mut input) {
            Ok(()) => {}
            Err(ffmpeg::Error::Eof) => {
                ended = true;
                continue;
            }
            Err(_) if stop.load(Ordering::Acquire) => return Ok(()),
            Err(e) => return Err(format!("read: {e}")),
        }
        if packet.stream() != index {
            continue;
        }
        let Some(start_ms) = ms(packet.pts().or(packet.dts()), base).map(|t| t - origin_ms) else {
            continue;
        };
        last_ms = Some(start_ms);
        let mut subtitle = ffmpeg::Subtitle::new();
        // A packet the decoder rejects is skipped, as players do with damaged subtitles.
        if !decoder.decode(&packet, &mut subtitle).unwrap_or(false) {
            continue;
        }
        for cue in cues_of(
            &subtitle,
            &decoder,
            start_ms,
            ms(Some(packet.duration()), base),
        ) {
            cues.send(cue).map_err(|_| "player gone")?;
        }
    }
}

/// The cues in one decoded subtitle that started at `start_ms` (its packet's time) and lasts `packet_ms`.
fn cues_of(
    subtitle: &ffmpeg::Subtitle,
    decoder: &ffmpeg::decoder::Subtitle,
    start_ms: i64,
    packet_ms: Option<i64>,
) -> Vec<Cue> {
    let start_ms = start_ms + i64::from(subtitle.start());
    let shown_ms = i64::from(subtitle.end()).saturating_sub(i64::from(subtitle.start()));
    let mut out = Vec::new();
    let mut bitmaps = Vec::new();
    for rect in subtitle.rects() {
        match rect {
            ffmpeg::subtitle::Rect::Ass(ass) => out.push(Cue::Text {
                start_ms,
                duration_ms: packet_ms.filter(|&d| d > 0).unwrap_or(shown_ms),
                line: ass.get().to_owned(),
            }),
            ffmpeg::subtitle::Rect::Text(text) => out.push(Cue::Text {
                start_ms,
                duration_ms: packet_ms.filter(|&d| d > 0).unwrap_or(shown_ms),
                line: format!("0,0,Default,,0,0,0,,{}", text.get().replace('\n', "\\N")),
            }),
            ffmpeg::subtitle::Rect::Bitmap(bitmap) => bitmaps.extend(ff::bitmap(&bitmap)),
            ffmpeg::subtitle::Rect::None(_) => {}
        }
    }
    if out.is_empty() {
        // A bitmap cue, or an empty one (PGS's "clear the screen").
        let start = Duration::from_millis(u64::try_from(start_ms).unwrap_or(0));
        let end = (shown_ms > 0 && subtitle.end() != u32::MAX)
            .then(|| start + Duration::from_millis(shown_ms.unsigned_abs()));
        let canvas = ff::canvas_size(decoder);
        out.push(Cue::Picture(Picture {
            start,
            end,
            image: compose(&bitmaps, canvas),
        }));
    }
    out
}

/// One image holding every rectangle of a bitmap cue (their bounding box), in `canvas` (or their own extent).
fn compose(rects: &[ff::Bitmap], canvas: Option<(u32, u32)>) -> Option<SubtitleImage> {
    let left = rects.iter().map(|r| r.x).min()?;
    let top = rects.iter().map(|r| r.y).min()?;
    let right = rects.iter().map(|r| r.x.saturating_add(r.width)).max()?;
    let bottom = rects.iter().map(|r| r.y.saturating_add(r.height)).max()?;
    let (width, height) = (right - left, bottom - top);
    let canvas = canvas.unwrap_or((right, bottom));
    let mut bgra = vec![0u8; width as usize * height as usize * 4];
    for rect in rects {
        let row_bytes = rect.width as usize * 4;
        for (row, pixels) in rect.bgra.chunks(row_bytes).enumerate() {
            let at = ((rect.y - top) as usize + row) * width as usize + (rect.x - left) as usize;
            if let Some(target) = bgra.get_mut(at * 4..at * 4 + pixels.len()) {
                target.copy_from_slice(pixels);
            }
        }
    }
    Some(SubtitleImage {
        width,
        height,
        x: left,
        y: top,
        canvas,
        bgra: bgra.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_beside_a_video_are_found_by_name() {
        let dir = std::env::temp_dir().join(format!("gpui-video-beside-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        for name in [
            "film.mkv",
            "film.srt",
            "film.en.srt",
            "film.fr.forced.ASS",
            "film.vtt",
            "film.txt",
            "films.srt",
            "other.srt",
        ] {
            std::fs::write(dir.join(name), b"x").expect("write");
        }
        std::fs::create_dir_all(dir.join("film.dir.srt")).expect("a folder named like a subtitle");
        let found: Vec<String> = beside(&dir.join("film.mkv"))
            .iter()
            .map(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_owned()
            })
            .collect();
        assert_eq!(
            found,
            ["film.en.srt", "film.fr.forced.ASS", "film.srt", "film.vtt"]
        );
        let track = file_track(&dir.join("film.fr.forced.ASS"));
        assert_eq!(
            (track.language.as_deref(), track.forced),
            (Some("fr"), true)
        );
        assert_eq!(file_track(&dir.join("film.srt")).language, None);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn bitmap_rects_compose_into_their_bounding_box() {
        let rect = |x, y, colour: u8| ff::Bitmap {
            x,
            y,
            width: 2,
            height: 1,
            bgra: vec![colour; 8],
        };
        let image =
            compose(&[rect(10, 20, 1), rect(13, 21, 2)], Some((720, 480))).expect("an image");
        assert_eq!(
            (image.x, image.y, image.width, image.height),
            (10, 20, 5, 2)
        );
        assert_eq!(image.canvas, (720, 480));
        assert_eq!(&image.bgra[..8], &[1; 8]);
        assert_eq!(&image.bgra[20 + 12..20 + 20], &[2; 8]);
        assert!(compose(&[], None).is_none());
    }

    fn text_box(y: u32, height: u32) -> TextBox {
        TextBox {
            x: 100,
            y,
            width: 200,
            height,
        }
    }

    #[test]
    fn a_secondary_moves_above_the_primary_only_when_they_would_meet() {
        let (place, h) = (SecondaryPlace::AbovePrimary, 720);
        // Both at the bottom: stacked just above, 8 px (at 720) apart.
        assert_eq!(
            secondary_top(text_box(650, 40), Some(640), place, h),
            640 - 8 - 40
        );
        // Already clear of the primary (a sign higher up): left where it is.
        assert_eq!(secondary_top(text_box(100, 40), Some(640), place, h), 100);
        // No primary showing: where it was drawn.
        assert_eq!(secondary_top(text_box(650, 40), None, place, h), 650);
        // A primary reaching the top: pushed to the edge, not off it.
        assert_eq!(secondary_top(text_box(650, 40), Some(20), place, h), 0);
        // Top: as far from the top as it was from the bottom.
        assert_eq!(
            secondary_top(text_box(650, 40), Some(640), SecondaryPlace::Top, h),
            30
        );
    }

    #[test]
    fn a_secondary_text_is_cut_to_its_box() {
        // A 4x3 picture with one drawn pixel per row at column 1 or 2.
        let mut bgra = vec![0u8; 4 * 3 * 4];
        for (row, col) in [(1usize, 1usize), (2, 2)] {
            bgra[(row * 4 + col) * 4 + 3] = 255;
        }
        let image = SubtitleImage {
            width: 4,
            height: 3,
            x: 0,
            y: 0,
            canvas: (4, 3),
            bgra: bgra.into(),
        };
        let cut = crop(
            &image,
            TextBox {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            },
            0,
        );
        assert_eq!(
            (cut.width, cut.height, cut.x, cut.y, cut.canvas),
            (2, 2, 1, 0, (4, 3))
        );
        let alpha: Vec<u8> = cut.bgra.chunks(4).map(|p| p[3]).collect();
        assert_eq!(alpha, [255, 0, 0, 255]);
    }

    /// A long film retimed: libass is given the cues around the position again as it moves on (and after jumps),
    /// so a cue minutes in still shows with its new end.
    #[test]
    fn retimed_cues_follow_the_position_through_a_long_film() {
        let (cue_tx, cues) = sync_channel(1);
        drop(cue_tx);
        let (seeks, _) = sync_channel(1);
        let mut active = Active {
            reader: Some(Reader {
                cues,
                seeks,
                playhead: Arc::new(AtomicU64::new(0)),
                stop: Arc::new(AtomicBool::new(false)),
                thread: None,
            }),
            caption: (None, 0),
            style: SubtitleStyle::default(),
            ass: Ass::new(CAPTION_HEADER.as_bytes()),
            seen: HashSet::new(),
            pictures: Vec::new(),
            drawn: None,
            cues: Vec::new(),
            duration: SubtitleDuration::Normal,
            window: None,
        };
        // A 200 ms cue every 5 s for five minutes.
        for i in 0..60i64 {
            active.add_text(i * 5000, 200, &format!("{i},0,Default,,0,0,0,,Cue {i}"));
        }
        active.set_duration(SubtitleDuration::LongerTimes { factor: 3.0 });
        let size = (640, 360);
        // 350 ms in: shown only retimed (×3 is 600 ms, less the trim). Forward through it all, then jumps back.
        let times = (0..60).chain([3, 40, 7, 59]).map(|i: i64| i * 5000 + 350);
        for t in times {
            let at = Duration::from_millis(u64::try_from(t).unwrap());
            assert!(active.image(at, size, size).is_some(), "at {t} ms");
            // And not between cues.
            let gap = Duration::from_millis(u64::try_from(t + 2000).unwrap());
            assert!(
                active.image(gap, size, size).is_none(),
                "at {} ms",
                t + 2000
            );
        }
        // Back to the file's times: 350 ms in is past a 200 ms cue.
        active.set_duration(SubtitleDuration::Normal);
        assert!(
            active
                .image(Duration::from_millis(250_350), size, size)
                .is_none()
        );
        assert!(
            active
                .image(Duration::from_millis(250_100), size, size)
                .is_some()
        );
    }

    #[test]
    fn a_bitmap_secondary_keeps_its_own_place() {
        let bitmap = |x: u32, y: u32| Picture {
            start: Duration::ZERO,
            end: Some(Duration::from_secs(10)),
            image: Some(SubtitleImage {
                width: 10,
                height: 10,
                x,
                y,
                canvas: (1920, 1080),
                bgra: vec![255; 400].into(),
            }),
        };
        let active = |picture: Picture| Active {
            reader: None,
            caption: (None, 0),
            style: SubtitleStyle::default(),
            ass: None,
            seen: HashSet::new(),
            pictures: vec![picture],
            drawn: None,
            cues: Vec::new(),
            duration: SubtitleDuration::Normal,
            window: None,
        };
        let mut subtitles = Subtitles::new();
        subtitles.active = Some(active(bitmap(640, 1000)));
        subtitles.secondary_active = Some(active(bitmap(640, 990)));
        let at = Duration::from_secs(1);
        let shown = subtitles.images(at, at, (1280, 720), (1920, 1080), |_| None);
        // Where the stream put it, though it meets the primary.
        assert_eq!(
            shown.secondary.map(|s| (s.x, s.y, s.canvas)),
            Some((640, 990, (1920, 1080)))
        );
        assert!(shown.primary.is_some());
    }

    #[test]
    fn a_bitmap_cue_lasts_until_its_end_or_the_next() {
        let picture = |start: u64, end: Option<u64>, shown: bool| Picture {
            start: Duration::from_secs(start),
            end: end.map(Duration::from_secs),
            image: shown.then(|| SubtitleImage {
                width: 1,
                height: 1,
                x: 0,
                y: 0,
                canvas: (1, 1),
                bgra: vec![255; 4].into(),
            }),
        };
        let (cue_tx, cues) = sync_channel(1);
        drop(cue_tx);
        let (seeks, _) = sync_channel(1);
        let mut active = Active {
            reader: Some(Reader {
                cues,
                seeks,
                playhead: Arc::new(AtomicU64::new(0)),
                stop: Arc::new(AtomicBool::new(false)),
                thread: None,
            }),
            caption: (None, 0),
            style: SubtitleStyle::default(),
            ass: None,
            seen: HashSet::new(),
            pictures: Vec::new(),
            drawn: None,
            cues: Vec::new(),
            duration: SubtitleDuration::Normal,
            window: None,
        };
        let at = |secs: f64| Duration::from_secs_f64(secs);
        active.add_picture(picture(1, Some(3), true), at(0.0));
        active.add_picture(picture(5, None, true), at(0.0));
        active.add_picture(picture(8, None, false), at(0.0));
        let shows = |active: &mut Active, secs| active.image(at(secs), (1, 1), (1, 1)).is_some();
        assert!(!shows(&mut active, 0.5));
        assert!(shows(&mut active, 1.0) && shows(&mut active, 2.9));
        assert!(!shows(&mut active, 3.0) && !shows(&mut active, 4.9));
        assert!(shows(&mut active, 5.0) && shows(&mut active, 7.9));
        assert!(!shows(&mut active, 8.0) && !shows(&mut active, 100.0));
    }
}
