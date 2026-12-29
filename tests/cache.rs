//! Buffering over the network (mpv's `paused-for-cache`), against a local HTTP server that stalls mid-file:
//! playback pauses while data is missing and resumes when it comes. Skipped without the media.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::{H264, MKV, media};
use gpui_video::{Player, Source, State};

const OPEN: Duration = Duration::from_secs(20);

/// Serves one file over HTTP to every request: its first `fast` bytes at once, the rest only after `gate` opens
/// (a network that stalls). Owned: dropping it opens the gate and joins the thread.
struct StallingServer {
    url: String,
    gate: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl StallingServer {
    fn start(body: Vec<u8>, fast: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a local port");
        listener.set_nonblocking(true).expect("nonblocking accept");
        let url = format!("http://{}/clip", listener.local_addr().expect("address"));
        let gate = Arc::new(AtomicBool::new(false));
        let open = Arc::clone(&gate);
        let thread = std::thread::spawn(move || {
            let body = Arc::new(body);
            let mut connections = Vec::new();
            // Accepts until the gate opens and a last connection is done; each connection on its own thread.
            let deadline = Instant::now() + Duration::from_secs(120);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (body, open) = (Arc::clone(&body), Arc::clone(&open));
                        connections.push(std::thread::spawn(move || {
                            serve(stream, &body, fast, &open);
                        }));
                    }
                    Err(_)
                        if open.load(Ordering::Acquire)
                            && connections.iter().all(JoinHandle::is_finished) =>
                    {
                        break;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            for connection in connections {
                let _ = connection.join();
            }
        });
        Self {
            url,
            gate,
            thread: Some(thread),
        }
    }

    fn open_gate(&self) {
        self.gate.store(true, Ordering::Release);
    }
}

impl Drop for StallingServer {
    fn drop(&mut self) {
        self.open_gate();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One request: answers 200 with the whole body (no ranges), stalling after `fast` bytes until `gate` opens.
fn serve(stream: std::net::TcpStream, body: &[u8], fast: usize, gate: &AtomicBool) {
    stream.set_nonblocking(false).expect("blocking");
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
        line.clear();
    }
    let mut stream = stream;
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: video/x-matroska\r\nConnection: close\r\n\r\n",
        body.len()
    );
    // The player may close the connection at any time (a reconnect, the end of a test).
    if stream.write_all(header.as_bytes()).is_err()
        || stream.write_all(&body[..fast.min(body.len())]).is_err()
    {
        return;
    }
    while !gate.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = stream.write_all(&body[fast.min(body.len())..]);
}

/// Polls `player` until `until` holds, failing after `limit`.
fn wait(player: &mut Player, limit: Duration, what: &str, until: impl Fn(&Player) -> bool) {
    let deadline = Instant::now() + limit;
    while !until(player) {
        let _ = player.poll().expect("frames convert");
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {:?} at {:?}",
            player.state(),
            player.position()
        );
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn pauses_for_cache_and_resumes(path: &std::path::Path) {
    let name = path.display();
    let body = std::fs::read(path).expect("the clip");
    // About a quarter of the clip arrives at once, then the network stalls.
    let server = StallingServer::start(body.clone(), body.len() / 4);
    let mut player =
        Player::open(&Source::Url(server.url.clone()), None, None).expect("an http URL");
    player.set_muted(true);
    player.play();
    wait(&mut player, OPEN, "playing", |p| {
        p.state() == State::Playing && p.position() > Duration::from_millis(500)
    });
    wait(&mut player, OPEN, "the stall", |p| {
        p.state() == State::Buffering
    });
    let stalled_at = player.position();
    eprintln!("{name}: buffering at {stalled_at:?}");
    // While buffering the position holds: sampled over at least 300 ms of polling, not a fixed sleep for a state.
    let start = Instant::now();
    wait(
        &mut player,
        Duration::from_secs(2),
        "300 ms of buffering",
        |_| start.elapsed() > Duration::from_millis(300),
    );
    assert_eq!(player.state(), State::Buffering);
    assert!(
        player.position() <= stalled_at + Duration::from_millis(100),
        "position moved on while buffering: {stalled_at:?} -> {:?}",
        player.position()
    );
    server.open_gate();
    wait(&mut player, OPEN, "playback to resume", |p| {
        p.state() == State::Playing && p.position() > stalled_at
    });
    // And at the normal pace: not rushing through the time spent waiting.
    let (wall, media) = (Instant::now(), player.position());
    wait(&mut player, OPEN, "a second of playback", |p| {
        p.position() > media + Duration::from_secs(1)
    });
    let advanced = player.position().saturating_sub(media);
    assert!(
        advanced <= wall.elapsed() + Duration::from_millis(150),
        "{advanced:?} of media in {:?} after resuming",
        wall.elapsed()
    );
    drop(player);
}

#[test]
fn a_stalled_stream_with_sound_pauses_for_cache_and_resumes() {
    if let Some(path) = media(MKV) {
        pauses_for_cache_and_resumes(&path);
    }
}

#[test]
fn a_stalled_stream_without_sound_pauses_for_cache_and_resumes() {
    // The H.264 clip's video alone: no audio clock, so our own clock must stop while data is missing.
    let Some(source) = media(H264) else { return };
    let dir = std::env::temp_dir().join(format!("gpui-video-cache-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let silent = dir.join("silent.mkv");
    if common::run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-y",
            "-i",
            source.to_str().expect("UTF-8"),
            "-map",
            "0:v",
            "-c",
            "copy",
            silent.to_str().expect("UTF-8"),
        ],
    )
    .is_some()
    {
        pauses_for_cache_and_resumes(&silent);
    }
    std::fs::remove_dir_all(&dir).expect("clean up");
}
