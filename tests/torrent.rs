//! Torrents played while they download, all on this computer: a `.torrent` is made from a reference clip, a
//! librqbit session seeds it on 127.0.0.1 (throttled where a test needs a slow peer) and a second session
//! downloads it while the player plays it. No DHT, trackers, local discovery or `UPnP`. Fails without the media.

#![cfg(feature = "torrents")]

mod common;

use std::net::Ipv4Addr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::{H264, MKV, media};
use gpui_video::torrent::{ByteSource, Server};
use gpui_video::{Player, Source, State, TorrentFile};
use librqbit::limits::LimitsConfig;
use librqbit::spawn_utils::BlockingSpawner;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, ManagedTorrent, Session,
    SessionOptions, create_torrent,
};
use lumina_video_core::player::CorePlayer;
use lumina_video_core::video::VideoState;

const WAIT: Duration = Duration::from_secs(60);
const KIB: u32 = 1024;

/// A seeder and a downloader of one clip, in a scratch folder removed on drop.
struct Swarm {
    runtime: tokio::runtime::Runtime,
    seeder: Arc<Session>,
    seeding: Arc<ManagedTorrent>,
    downloader: Arc<Session>,
    torrent: Arc<ManagedTorrent>,
    dir: PathBuf,
}

/// Seeds `clip` at `upload` bytes per second (unlimited if `None`), with the bytes in `corrupt` overwritten in the
/// seeder's copy first (its own check then finds those pieces bad and never sends them), and starts downloading
/// it in a second session.
fn swarm(clip: &Path, upload: Option<u32>, corrupt: Option<std::ops::Range<usize>>) -> Swarm {
    static RUN: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "gpui-video-torrent-{}-{}",
        std::process::id(),
        RUN.fetch_add(1, Ordering::Relaxed)
    ));
    let (seed, get) = (dir.join("seed"), dir.join("get"));
    std::fs::create_dir_all(&seed).expect("scratch dir");
    std::fs::create_dir_all(&get).expect("scratch dir");
    let name = clip.file_name().expect("a file name");
    std::fs::copy(clip, seed.join(name)).expect("copy the clip");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime");
    let (seeder, seeding, downloader, torrent) = runtime.block_on(async {
        let made = create_torrent(
            &seed.join(name),
            CreateTorrentOptions {
                piece_length: Some(256 * KIB),
                ..Default::default()
            },
            &BlockingSpawner::new(1),
        )
        .await
        .expect("make the .torrent");
        let bytes = made.as_bytes().expect("the .torrent's bytes");
        if let Some(range) = corrupt {
            let mut data = std::fs::read(seed.join(name)).expect("the copy");
            data[range].fill(0x5a);
            std::fs::write(seed.join(name), data).expect("corrupt the copy");
        }
        let offline = |listen| SessionOptions {
            dht: None,
            persistence: None,
            disable_local_service_discovery: true,
            listen,
            ..Default::default()
        };
        let seeder = Session::new_with_opts(
            seed.clone(),
            SessionOptions {
                ratelimits: LimitsConfig {
                    upload_bps: upload.and_then(NonZeroU32::new),
                    download_bps: None,
                },
                ..offline(Some(ListenerOptions {
                    listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                    ..Default::default()
                }))
            },
        )
        .await
        .expect("the seeder");
        let seeding = seeder
            .add_torrent(
                AddTorrent::from_bytes(bytes.clone()),
                Some(AddTorrentOptions {
                    paused: false,
                    overwrite: true,
                    output_folder: Some(seed.to_str().expect("UTF-8").to_owned()),
                    ..Default::default()
                }),
            )
            .await
            .expect("seed")
            .into_handle()
            .expect("a handle");
        seeding
            .wait_until_initialized()
            .await
            .expect("the seeder checks its copy");
        let peer = seeder.listen_addr().expect("the seeder listens");
        let downloader = Session::new_with_opts(get.clone(), offline(None))
            .await
            .expect("the downloader");
        let torrent = downloader
            .add_torrent(
                AddTorrent::from_bytes(bytes),
                Some(AddTorrentOptions {
                    paused: false,
                    initial_peers: Some(vec![peer]),
                    ..Default::default()
                }),
            )
            .await
            .expect("download")
            .into_handle()
            .expect("a handle");
        (seeder, seeding, downloader, torrent)
    });
    Swarm {
        runtime,
        seeder,
        seeding,
        downloader,
        torrent,
        dir,
    }
}

impl Swarm {
    fn source(&self) -> Source {
        Source::Torrent(TorrentFile::new(Arc::clone(&self.torrent), 0))
    }

    fn downloaded(&self) -> u64 {
        self.torrent.stats().progress_bytes
    }

    /// The seeder stops seeding (its connections closed), or starts again.
    fn seeder_pauses(&self, paused: bool) {
        self.runtime.block_on(async {
            if paused {
                self.seeder.pause(&self.seeding).await
            } else {
                self.seeder.unpause(&self.seeding).await
            }
            .expect("pause or resume the seeder");
        });
    }
}

impl Drop for Swarm {
    fn drop(&mut self) {
        self.runtime.block_on(async {
            self.downloader.stop().await;
            self.seeder.stop().await;
        });
        // Best effort: a leftover scratch folder is only disk space.
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Tests share the process; the one that counts the server's threads runs alone (a write lock), the others
/// together (read locks). A test that failed holding it doesn't stop the rest.
static TURN: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn together() -> std::sync::RwLockReadGuard<'static, ()> {
    TURN.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn alone() -> std::sync::RwLockWriteGuard<'static, ()> {
    TURN.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Polls `player` until `until` holds, failing after `limit`; returns how long it took.
fn wait(
    player: &mut Player,
    limit: Duration,
    what: &str,
    until: impl Fn(&Player) -> bool,
) -> Duration {
    let start = Instant::now();
    while !until(player) {
        let _ = player.poll().expect("frames convert");
        assert!(
            start.elapsed() < limit,
            "timed out waiting for {what}: {:?} at {:?}",
            player.state(),
            player.position()
        );
        std::thread::sleep(Duration::from_millis(4));
    }
    start.elapsed()
}

/// Threads of ours serving a torrent (named "gpui-video torrent...", which Linux cuts to 15 bytes).
#[cfg(target_os = "linux")]
fn server_threads() -> usize {
    std::fs::read_dir("/proc/self/task").map_or(0, |tasks| {
        tasks
            .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
            .filter(|name| name.starts_with("gpui-video torr"))
            .count()
    })
}

fn open(swarm: &Swarm) -> Player {
    let mut player = Player::open(&swarm.source(), None, None).expect("a torrent source");
    player.set_muted(true);
    player
}

#[test]
fn plays_while_downloading_from_a_slow_seeder_buffering_when_it_catches_up() {
    let clip = media(H264);
    let _turn = together();
    // 192 KiB/s, below the clip's 3.4 Mbit/s: playback keeps running into the download's edge. (Before the player
    // counted frames held back by a stopped audio clock as waiting, this played slowly and said `Playing`.)
    let swarm = swarm(&clip, Some(192 * KIB), None);
    let mut player = open(&swarm);
    player.play();
    let first = wait(&mut player, WAIT, "the first frame", |p| {
        p.position() > Duration::ZERO
    });
    eprintln!("first frame after {first:?} at 192 KiB/s");
    wait(&mut player, WAIT, "playback", |p| {
        p.state() == State::Playing && p.position() > Duration::from_millis(500)
    });
    wait(&mut player, WAIT, "buffering at the download's edge", |p| {
        p.state() == State::Buffering
    });
    let edge = player.position();
    let total = swarm.torrent.stats().total_bytes;
    assert!(swarm.downloaded() < total, "still downloading");
    wait(&mut player, WAIT, "playback to resume", |p| {
        p.state() == State::Playing && p.position() > edge + Duration::from_millis(200)
    });
    eprintln!("buffered at {edge:?}, resumed to {:?}", player.position());
}

#[test]
fn seeking_past_the_download_edge_waits_then_lands_there() {
    let clip = media(H264);
    let _turn = together();
    let swarm = swarm(&clip, Some(2048 * KIB), None);
    let mut player = open(&swarm);
    player.play();
    let first = wait(&mut player, WAIT, "the first frame", |p| {
        p.position() > Duration::ZERO
    });
    let total = swarm.torrent.stats().total_bytes;
    let target = Duration::from_secs(25);
    let downloaded = swarm.downloaded();
    // 25 s is about 83 % into the file: well past what's here.
    assert!(
        downloaded < total * 6 / 10,
        "{downloaded} of {total} bytes already here: not a seek past the edge"
    );
    player.seek(target);
    let start = Instant::now();
    // A frame from the target, not `position()`, which says the target as soon as the seek is asked.
    let frames = common::poll_until(
        &mut player,
        WAIT,
        "a frame from the seek target",
        |_, frames| {
            frames
                .last()
                .is_some_and(|f| f.pts + Duration::from_millis(100) >= target)
        },
    );
    let landed = start.elapsed();
    let pts = frames.last().map_or_default(|f| f.pts);
    assert!(pts < target + Duration::from_secs(1), "landed at {pts:?}");
    assert!(
        frames
            .iter()
            .all(|f| f.pts + Duration::from_millis(100) >= target),
        "a frame from before the seek"
    );
    wait(&mut player, WAIT, "playback on from there", |p| {
        p.state() == State::Playing && p.position() > pts + Duration::from_millis(500)
    });
    eprintln!(
        "first frame after {first:?}; seek to {target:?} past the edge ({downloaded} of {total} bytes here): \
         frame at {pts:?} after {landed:?}"
    );
}

#[test]
fn dropping_the_player_while_it_waits_for_pieces_returns_at_once() {
    let clip = media(H264);
    let _turn = alone();
    // 16 KiB/s: the end of the file, where the index is, takes seconds to come; the player is still opening.
    let swarm = swarm(&clip, Some(16 * KIB), None);
    let mut player = open(&swarm);
    player.play();
    let start = Instant::now();
    wait(&mut player, WAIT, "a second of waiting", |_| {
        start.elapsed() > Duration::from_secs(1)
    });
    assert!(
        matches!(player.state(), State::Opening | State::Buffering),
        "{:?}",
        player.state()
    );
    // The thread checks read `/proc`; elsewhere only the drop's time is checked.
    #[cfg(target_os = "linux")]
    assert!(
        server_threads() > 0,
        "the server runs while the player waits"
    );
    let start = Instant::now();
    drop(player);
    let took = start.elapsed();
    assert!(took < Duration::from_secs(2), "drop took {took:?}");
    #[cfg(target_os = "linux")]
    assert!(
        common::after_reaping(|| server_threads() == 0),
        "the server's threads are joined: {} left",
        server_threads()
    );
    eprintln!("dropped mid-wait in {took:?}");
}

/// Plays past `after` until the download stops giving data, then for `hold` checks the player says so: buffering,
/// the position held, never ended before the end. Returns where it stalled.
fn stalls_without_ending(player: &mut Player, after: Duration, hold: Duration) -> Duration {
    wait(player, WAIT, "playback", |p| p.position() > after);
    wait(player, WAIT, "the stall to show", |p| {
        matches!(
            p.state(),
            State::Buffering | State::Ended | State::Failed(_)
        )
    });
    let stalled = player.position();
    let start = Instant::now();
    while start.elapsed() < hold {
        let _ = player.poll().expect("frames convert");
        // A frame decoded from the bytes FFmpeg had when its read gave up may still show: not more.
        assert!(
            player.state() != State::Ended && player.position() < stalled + Duration::from_secs(1),
            "{:?} at {:?} after stalling at {stalled:?}",
            player.state(),
            player.position()
        );
        std::thread::sleep(Duration::from_millis(4));
    }
    eprintln!(
        "stalled at {stalled:?}, {:?} after {hold:?}",
        player.state()
    );
    stalled
}

#[test]
fn the_seeder_leaving_buffers_and_its_return_resumes_playback() {
    let clip = media(H264);
    let _turn = together();
    let swarm = swarm(&clip, Some(256 * KIB), None);
    let mut player = open(&swarm);
    player.play();
    wait(&mut player, WAIT, "playback", |p| {
        p.position() > Duration::from_millis(300)
    });
    swarm.seeder_pauses(true);
    // Longer than FFmpeg waits on a silent read (lumina's 15 s `rw_timeout`): it then reconnects to our server.
    let stalled = stalls_without_ending(
        &mut player,
        Duration::from_millis(300),
        Duration::from_secs(20),
    );
    swarm.seeder_pauses(false);
    // The downloader dials its known peers again, as finding the seeder again through DHT or a tracker would do
    // (librqbit doesn't redial a peer that left by itself, nor take new peers from outside).
    swarm.runtime.block_on(async {
        swarm.downloader.pause(&swarm.torrent).await.expect("pause");
        swarm
            .downloader
            .unpause(&swarm.torrent)
            .await
            .expect("resume");
    });
    let back = wait(&mut player, WAIT, "playback to resume", |p| {
        p.state() == State::Playing && p.position() > stalled + Duration::from_secs(1)
    });
    eprintln!("resumed {back:?} after the seeder came back");
    let start = Instant::now();
    drop(player);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "drop took {:?}",
        start.elapsed()
    );
}

#[test]
fn a_corrupt_piece_shows_as_buffering_not_an_end() {
    let clip = media(H264);
    let _turn = together();
    let size = usize::try_from(std::fs::metadata(&clip).expect("the clip").len()).expect("small");
    // A megabyte at 40 %: the seeder's own hash check rejects those pieces, so they never come.
    let swarm = swarm(&clip, None, Some(size * 4 / 10..size * 4 / 10 + (1 << 20)));
    let mut player = open(&swarm);
    player.play();
    let stalled =
        stalls_without_ending(&mut player, Duration::from_secs(1), Duration::from_secs(3));
    assert!(
        stalled < Duration::from_secs(14),
        "played past the bad pieces: {stalled:?}"
    );
    let start = Instant::now();
    drop(player);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "drop took {:?}",
        start.elapsed()
    );
}

#[test]
fn subtitles_and_recording_read_the_torrent_too() {
    let clip = media(MKV);
    let _turn = together();
    let swarm = swarm(&clip, None, None);
    // A file the torrent doesn't have is refused at once.
    let missing = Player::open(
        &Source::Torrent(TorrentFile::new(Arc::clone(&swarm.torrent), 7)),
        None,
        None,
    );
    assert!(matches!(missing, Err(gpui_video::PlayerError::Torrent(_))));
    let mut player = open(&swarm);
    player.play();
    // The first cue (4.333 s to 7.333 s), read by the subtitle reader through the same loopback URL.
    wait(&mut player, WAIT, "the embedded subtitle tracks", |p| {
        !p.subtitle_tracks().is_empty()
    });
    let english = player.subtitle_tracks()[0].id;
    player
        .select_subtitle_track(Some(english))
        .expect("the reader starts");
    wait(&mut player, WAIT, "the first cue's time", |p| {
        p.position() > Duration::from_millis(4500)
    });
    assert!(player.subtitle((1280, 720)).is_some(), "the cue shows");
    assert_eq!(player.subtitle_error(), None);
    let out = swarm.dir.join("recorded.mkv");
    player.start_recording(&out).expect("recording starts");
    let from = player.position();
    wait(&mut player, WAIT, "two seconds recorded", |p| {
        p.position() > from + Duration::from_secs(2)
    });
    let saved = player.stop_recording().expect("recording finishes");
    assert!(
        matches!(&saved, Some(gpui_video::Recorded::Saved { path, .. }) if *path == out),
        "{saved:?}"
    );
    let length = common::ffprobe_duration(&out);
    assert!(
        length.is_none_or(|l| l > Duration::from_secs(1)),
        "recorded {length:?}"
    );
}

/// Measurement, not a check: time to the first frame from a fresh torrent (unlimited and at 2 MiB/s) and the time
/// from a seek past the download's edge to a frame from there, three runs each.
#[test]
#[ignore = "measurement: cargo test --features torrents --test torrent -- --ignored --nocapture"]
fn measure_first_frame_and_seek_past_the_edge() {
    let clip = media(H264);
    let _turn = together();
    for (label, upload) in [("unlimited", None), ("2 MiB/s", Some(2048 * KIB))] {
        for run in 1..=3 {
            let swarm = swarm(&clip, upload, None);
            let opened = Instant::now();
            let mut player = open(&swarm);
            player.play();
            wait(&mut player, WAIT, "the first frame", |p| {
                p.position() > Duration::ZERO
            });
            let first = opened.elapsed();
            let (here, target) = (swarm.downloaded(), Duration::from_secs(25));
            player.seek(target);
            let start = Instant::now();
            common::poll_until(&mut player, WAIT, "a frame from the target", |_, frames| {
                frames
                    .last()
                    .is_some_and(|f| f.pts + Duration::from_millis(100) >= target)
            });
            eprintln!(
                "MEASURED {label} run {run}: first frame {first:?}; seek to 25 s with {here} bytes here: frame \
                 after {:?}",
                start.elapsed()
            );
        }
    }
}

/// lumina's player on a torrent, reading through the loopback server (today's way) or a [`ByteSource`]. The
/// server or source is dropped first, ending reads that wait for pieces, as `Player` does with its server.
struct Core {
    guard: Option<Box<dyn std::any::Any + Send>>,
    core: CorePlayer,
}

impl Drop for Core {
    fn drop(&mut self) {
        self.guard.take();
    }
}

fn core(swarm: &Swarm, byte_source: bool) -> Core {
    let file = TorrentFile::new(Arc::clone(&swarm.torrent), 0);
    let mut providers = lumina_video_core::ffmpeg_media::providers();
    let (guard, url): (Box<dyn std::any::Any + Send>, String) = if byte_source {
        let source = ByteSource::start(&file).expect("a byte source");
        providers.demuxer = source.demuxer();
        (Box::new(source), "torrent:0".into())
    } else {
        let server = Server::start(&file).expect("a server");
        let url = server.url().to_owned();
        (Box::new(server), url)
    };
    let mut core = CorePlayer::with_providers(url, Arc::new(providers));
    core.set_muted(true);
    core.init_decoder();
    Core {
        guard: Some(guard),
        core,
    }
}

/// Polls `core` (playing it once open) until it hands out a frame whose pts passes `until`; returns how long it
/// took and the pts.
fn core_frame(
    core: &mut CorePlayer,
    what: &str,
    until: impl Fn(Duration) -> bool,
) -> (Duration, Duration) {
    let start = Instant::now();
    loop {
        if !core.is_initialized() {
            if core.check_init_complete() {
                core.play();
            }
        } else if let Some(frame) = core.poll_frame()
            && until(frame.pts)
        {
            return (start.elapsed(), frame.pts);
        }
        assert!(
            !matches!(core.state(), VideoState::Error(_)),
            "{what}: {:?}",
            core.state()
        );
        assert!(
            start.elapsed() < WAIT,
            "timed out waiting for {what}: {:?}",
            core.state()
        );
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[test]
fn a_byte_source_plays_a_torrent_and_seeks_past_the_download_edge() {
    let clip = media(H264);
    let _turn = together();
    let swarm = swarm(&clip, Some(2048 * KIB), None);
    // A file the torrent doesn't have is refused at once.
    assert!(ByteSource::start(&TorrentFile::new(Arc::clone(&swarm.torrent), 7)).is_err());
    let mut player = core(&swarm, true);
    let (first, _) = core_frame(&mut player.core, "the first frame", |_| true);
    let (total, here) = (swarm.torrent.stats().total_bytes, swarm.downloaded());
    assert!(
        here < total * 6 / 10,
        "{here} of {total} bytes already here: not a seek past the edge"
    );
    let target = Duration::from_secs(25);
    player.core.seek(target);
    let (landed, pts) = core_frame(&mut player.core, "a frame from the seek target", |pts| {
        pts + Duration::from_millis(100) >= target
    });
    assert!(pts < target + Duration::from_secs(1), "landed at {pts:?}");
    let (_, later) = core_frame(&mut player.core, "playback on from there", |p| {
        p > pts + Duration::from_millis(500)
    });
    eprintln!(
        "first frame after {first:?}; seek past the edge ({here} of {total} bytes): {pts:?} after {landed:?}, then {later:?}"
    );
}

/// Drops `player` (its byte source first) and checks it returned at once and every thread of ours is gone.
fn drops_at_once(player: Core) {
    let start = Instant::now();
    // On another thread, so a drop that never returns fails the test instead of hanging it.
    let (dropped, done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(player);
        let _ = dropped.send(());
    });
    done.recv_timeout(Duration::from_secs(2))
        .unwrap_or_else(|_| panic!("the player's drop didn't return within 2 s"));
    let took = start.elapsed();
    #[cfg(target_os = "linux")]
    assert!(
        common::after_reaping(|| server_threads() == 0),
        "the byte source's runtime is joined: {} threads left",
        server_threads()
    );
    eprintln!("dropped in {took:?}");
}

#[test]
fn dropping_a_byte_source_player_while_it_opens_on_missing_pieces_returns_at_once() {
    let clip = media(H264);
    let _turn = alone();
    // 16 KiB/s: the player is still opening after a second.
    let swarm = swarm(&clip, Some(16 * KIB), None);
    let mut player = core(&swarm, true);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        assert!(
            !player.core.check_init_complete(),
            "opened at 16 KiB/s within a second"
        );
        std::thread::sleep(Duration::from_millis(4));
    }
    #[cfg(target_os = "linux")]
    assert!(
        server_threads() > 0,
        "the byte source's runtime runs while the player waits"
    );
    drops_at_once(player);
}

#[test]
fn dropping_a_byte_source_player_mid_seek_past_the_edge_returns_at_once() {
    let clip = media(H264);
    let _turn = alone();
    let size = usize::try_from(std::fs::metadata(&clip).expect("the clip").len()).expect("small");
    // The seeder's copy is bad from 75 % to 95 %: the pieces at the seek target (25 s, about 83 %) never come.
    let swarm = swarm(&clip, None, Some(size * 3 / 4..size * 19 / 20));
    let mut player = core(&swarm, true);
    core_frame(&mut player.core, "the first frame", |_| true);
    let target = Duration::from_secs(25);
    player.core.seek(target);
    // For a second, polling: no frame from the target, the decode thread waits on the missing pieces.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        let landed = player
            .core
            .poll_frame()
            .is_some_and(|f| f.pts + Duration::from_millis(100) >= target);
        assert!(!landed, "a frame from pieces that never came");
        std::thread::sleep(Duration::from_millis(4));
    }
    drops_at_once(player);
}

#[test]
fn an_open_waiting_for_a_piece_that_never_comes_ends_when_the_byte_source_is_dropped() {
    let clip = media(H264);
    let _turn = together();
    let size = usize::try_from(std::fs::metadata(&clip).expect("the clip").len()).expect("small");
    // The seeder's copy is bad in its first megabyte: those pieces never come, and the open waits for them.
    let swarm = swarm(&clip, None, Some(0..(1 << 20).min(size)));
    let source =
        ByteSource::start(&TorrentFile::new(Arc::clone(&swarm.torrent), 0)).expect("a byte source");
    let demuxer = source.demuxer();
    let (done, opened) = std::sync::mpsc::channel();
    let opening = std::thread::spawn(move || {
        let result = demuxer.open("torrent:0").map(|_| ());
        let _ = done.send(());
        result
    });
    // A bounded check that nothing happens: the open is still waiting half a second later.
    assert!(
        opened.recv_timeout(Duration::from_millis(500)).is_err(),
        "the open didn't wait for the missing piece"
    );
    let dropped = Instant::now();
    let demuxer = source.demuxer();
    drop(source);
    opened
        .recv_timeout(Duration::from_secs(2))
        .expect("the open ends once the source is dropped");
    let result = opening.join().expect("the opening thread");
    eprintln!(
        "open ended {:?} after the drop: {result:?}",
        dropped.elapsed()
    );
    assert!(
        matches!(&result, Err(lumina_video_core::media_backend::MediaError::Open(e)) if e.contains("torrent:0")),
        "{result:?}"
    );
    // A provider outliving its source opens nothing.
    assert!(demuxer.open("torrent:0").is_err());
}

/// Measurement, not a check: the loopback server against the byte source, both under lumina's player (gpui-video's
/// `Player` only adds its own probe, which reads the same way for both), alternating, five runs each.
#[test]
#[ignore = "measurement: cargo test --release --features torrents --test torrent measure_loopback -- --ignored --nocapture"]
fn measure_loopback_against_byte_source() {
    let clip = media(H264);
    let _turn = alone();
    let target = Duration::from_secs(25);
    for (label, upload) in [("unlimited", None), ("2 MiB/s", Some(2048 * KIB))] {
        for run in 1..=5 {
            // Each way goes first in turn.
            for byte_source in [run % 2 == 0, run % 2 == 1] {
                let swarm = swarm(&clip, upload, None);
                let opened = Instant::now();
                let mut player = core(&swarm, byte_source);
                core_frame(&mut player.core, "the first frame", |_| true);
                let first = opened.elapsed();
                let here = swarm.downloaded();
                player.core.seek(target);
                let (landed, _) = core_frame(&mut player.core, "a frame from the target", |pts| {
                    pts + Duration::from_millis(100) >= target
                });
                let way = if byte_source { "bytes" } else { "loopback" };
                eprintln!(
                    "MEASURED {way} {label} run {run}: first frame {first:?}; seek to 25 s with {here} bytes \
                     here: frame after {landed:?}"
                );
            }
        }
    }
}
