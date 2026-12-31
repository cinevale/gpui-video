//! The network source cache (`source_cache`) against a local upstream server that serves the reference clip with
//! ranges, well or badly. Tests take turns (`together`): one of them counts the process's threads and descriptors.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use common::{H264, MKV, media};
use gpui_video::source_cache::SourceCache;
use gpui_video::{Player, Source};

/// How the upstream misbehaves.
#[derive(Clone, Copy, Debug)]
enum Mode {
    Normal,
    /// Bodies written a few bytes at a time (the reader sees short reads).
    Trickle,
    /// Every body stops at this file offset and the connection closes, though its headers promised more.
    CutAt(usize),
    /// Headers claim 1000 bytes more than the file has (`Content-Range` length and `Content-Length`).
    LongLength,
    /// Requests after this many answer 404.
    NotFoundAfter(usize),
    /// Bodies stop at this offset and the connection stays open until the reader closes it.
    StallAt(usize),
    /// Every request gets the whole file with a 200, as a server without ranges (or a live stream) answers.
    NoRanges,
    /// Ranges served, but typed as an HLS playlist.
    Playlist,
}

/// An HTTP/1.1 server for one file on 127.0.0.1, counting what it sends. One thread per connection; each ends when
/// its body is sent or its reader goes.
struct Upstream {
    url: String,
    sent: Arc<AtomicU64>,
    done: Arc<AtomicBool>,
    port: u16,
    accept: Option<std::thread::JoinHandle<()>>,
}

impl Upstream {
    fn start(file: Arc<Vec<u8>>, mode: Mode) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("a port");
        let port = listener.local_addr().expect("an address").port();
        let (sent, done) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let (s, d) = (Arc::clone(&sent), Arc::clone(&done));
        let mut requests = 0;
        let accept = std::thread::spawn(move || {
            for socket in listener.incoming() {
                if d.load(Ordering::Acquire) {
                    return;
                }
                let Ok(socket) = socket else { continue };
                requests += 1;
                let n = requests;
                let (file, sent) = (Arc::clone(&file), Arc::clone(&s));
                std::thread::spawn(move || serve(socket, &file, mode, n, &sent));
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/clip.mp4"),
            sent,
            done,
            port,
            accept: Some(accept),
        }
    }

    fn sent(&self) -> u64 {
        self.sent.load(Ordering::Acquire)
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        // Wakes the accept loop so it sees `done`.
        drop(TcpStream::connect(("127.0.0.1", self.port)));
        if let Some(accept) = self.accept.take() {
            accept.join().expect("the accept loop ends");
        }
    }
}

fn serve(mut socket: TcpStream, file: &[u8], mode: Mode, n: usize, sent: &AtomicU64) {
    let mut range = None;
    let mut reader = BufReader::new(socket.try_clone().expect("a socket"));
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if line == "\r\n" {
            break;
        }
        if let Some(r) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
            let (from, to) = r.trim().split_once('-').expect("a byte range");
            range = Some((
                from.parse::<usize>().expect("a start"),
                to.parse::<usize>().ok(),
            ));
        }
    }
    let len = file.len();
    if matches!(mode, Mode::NotFoundAfter(after) if n > after) {
        let _ = socket
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    }
    let (start, end) = match (mode, range) {
        (Mode::NoRanges, _) | (_, None) => (0, len - 1),
        (_, Some((s, e))) => (s, e.unwrap_or(len - 1).min(len - 1)),
    };
    let head = match mode {
        Mode::NoRanges => {
            format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nContent-Type: video/mp4\r\n")
        }
        Mode::Playlist => format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{len}\r\nContent-Length: {}\r\n\
             Content-Type: application/vnd.apple.mpegurl\r\n",
            end - start + 1
        ),
        _ => {
            let claimed = if matches!(mode, Mode::LongLength) {
                len + 1000
            } else {
                len
            };
            let claimed_end = if range.is_some_and(|(_, e)| e.is_some()) {
                end
            } else {
                claimed - 1
            };
            format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{claimed_end}/{claimed}\r\n\
                 Content-Length: {}\r\nContent-Type: video/mp4\r\n",
                claimed_end - start + 1
            )
        }
    };
    if socket
        .write_all(format!("{head}Connection: close\r\n\r\n").as_bytes())
        .is_err()
    {
        return;
    }
    let until = match mode {
        Mode::CutAt(at) => (end + 1).min(at.max(start)),
        Mode::StallAt(at) if start < at => (end + 1).min(at),
        _ => end + 1,
    };
    let chunk = if matches!(mode, Mode::Trickle) {
        7
    } else {
        16 * 1024
    };
    let mut at = start;
    while at < until {
        let next = (at + chunk).min(until);
        if socket.write_all(&file[at..next]).is_err() {
            return;
        }
        sent.fetch_add((next - at) as u64, Ordering::AcqRel);
        at = next;
    }
    if matches!(mode, Mode::StallAt(_)) {
        // Until the reader closes its end.
        let mut scrap = [0u8; 64];
        while matches!(socket.read(&mut scrap), Ok(n) if n > 0) {}
    }
}

/// A GET of `url` with `range` (a `Range` header value): the status and the body as received, up to the server
/// closing (or an error, which ends the body there).
fn fetch(url: &str, range: Option<&str>) -> (u16, Vec<u8>) {
    let (status, _, body) = fetch_with_head(url, range);
    (status, body)
}

/// [`fetch`], with the reply's head too.
fn fetch_with_head(url: &str, range: Option<&str>) -> (u16, String, Vec<u8>) {
    let rest = url.strip_prefix("http://").expect("an http URL");
    let (host, path) = rest.split_at(rest.find('/').expect("a path"));
    let mut socket = TcpStream::connect(host).expect("connects");
    socket
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("a timeout");
    let range = range.map_or(String::new(), |r| format!("Range: {r}\r\n"));
    write!(socket, "GET {path} HTTP/1.1\r\nHost: {host}\r\n{range}\r\n").expect("sends");
    let mut reply = Vec::new();
    let read = socket.read_to_end(&mut reply);
    assert!(
        !matches!(&read, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "no end to the reply within 20 s"
    );
    let split = reply
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a reply head");
    let status = std::str::from_utf8(&reply[9..12])
        .expect("a status")
        .parse()
        .expect("a status code");
    let head = String::from_utf8_lossy(&reply[..split]).into_owned();
    (status, head, reply[split + 4..].to_vec())
}

fn clip() -> Arc<Vec<u8>> {
    Arc::new(std::fs::read(media(H264)).expect("the clip"))
}

fn together() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

const MIB: usize = 1 << 20;

/// Every range comes back as the file has it: across block edges, from the end, the whole file, and from two
/// readers at once, which share one download.
#[test]
fn ranges_come_back_as_the_source_has_them() {
    let _turn = together();
    let file = clip();
    let len = file.len();
    let upstream = Upstream::start(Arc::clone(&file), Mode::Normal);
    let cache = SourceCache::start(&upstream.url, 64 * MIB).expect("a cache");
    for (range, expected) in [
        ("bytes=0-0", &file[..1]),
        ("bytes=65535-65537", &file[65_535..65_538]),
        ("bytes=100000-300000", &file[100_000..300_001]),
        ("bytes=-10", &file[len - 10..]),
        (&format!("bytes={}-", len - 70_000), &file[len - 70_000..]),
    ] {
        let (status, body) = fetch(cache.url(), Some(range));
        assert_eq!(status, 206, "{range}");
        assert!(
            body == expected,
            "{range}: {} bytes differ from the file's {}",
            body.len(),
            expected.len()
        );
    }
    let before = upstream.sent();
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let url = cache.url().to_owned();
            std::thread::spawn(move || fetch(&url, None))
        })
        .collect();
    for reader in readers {
        let (status, body) = reader.join().expect("a reader");
        assert_eq!(status, 200);
        assert!(body == *file, "{} bytes, not the file's {len}", body.len());
    }
    let link = upstream.sent() - before;
    assert!(
        link <= len as u64 * 105 / 100,
        "two readers of the whole file took {link} bytes over the link; the file has {len}"
    );
}

/// The cache keeps within its budget while a reader goes through the whole file, and a range read again after
/// eviction comes back right (fetched again).
#[test]
fn the_budget_holds() {
    let _turn = together();
    let file = clip();
    let upstream = Upstream::start(Arc::clone(&file), Mode::Normal);
    let cache = SourceCache::start(&upstream.url, MIB).expect("a cache");
    let rest = cache.url().strip_prefix("http://").expect("an http URL");
    let (host, path) = rest.split_at(rest.find('/').expect("a path"));
    let mut socket = TcpStream::connect(host).expect("connects");
    write!(socket, "GET {path} HTTP/1.1\r\n\r\n").expect("sends");
    let (mut read, mut most) = (0, 0);
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = socket.read(&mut buf).expect("reads");
        if n == 0 {
            break;
        }
        read += n;
        most = most.max(cache.cached_bytes());
    }
    assert!(read > file.len(), "only {read} bytes came");
    assert!(most <= MIB, "held {most} bytes, over the {MIB}-byte budget");
    let before = upstream.sent();
    let (status, body) = fetch(cache.url(), Some("bytes=0-99999"));
    assert_eq!(status, 206);
    assert!(
        body == file[..100_000],
        "the first 100000 bytes differ after eviction"
    );
    assert!(
        upstream.sent() > before,
        "the evicted start wasn't fetched again"
    );
}

/// A misbehaving upstream never gets wrong bytes to a reader: what comes is the file's, and a body cut short is
/// cut short (an error to `FFmpeg`), not padded or hung.
#[test]
fn a_hostile_upstream_gives_readers_the_true_bytes_or_an_end() {
    let _turn = together();
    let file = clip();
    let len = file.len();
    for mode in [
        Mode::Trickle,
        Mode::CutAt(500_000),
        Mode::LongLength,
        Mode::NotFoundAfter(2),
    ] {
        let upstream = Upstream::start(Arc::clone(&file), mode);
        let cache = SourceCache::start(&upstream.url, 64 * MIB).expect("a cache");
        let started = Instant::now();
        // NotFoundAfter: the length probe and a short first read get through; the second range opens a new request.
        let first = if matches!(mode, Mode::NotFoundAfter(_)) {
            "bytes=0-99"
        } else {
            "bytes=0-"
        };
        let (status, body) = fetch(cache.url(), Some(first));
        let (status2, body2) = fetch(cache.url(), Some("bytes=3000000-3100000"));
        eprintln!(
            "{mode:?}: {status} {} bytes, then {status2} {} bytes, in {:?}",
            body.len(),
            body2.len(),
            started.elapsed()
        );
        assert!(
            body == file[..body.len()] && body2 == file[3_000_000..3_000_000 + body2.len()],
            "{mode:?}: wrong bytes"
        );
        match mode {
            Mode::Trickle => assert!(status == 206 && body.len() == len && body2.len() == 100_001),
            Mode::CutAt(at) => {
                assert!(
                    status == 206 && body.len() < len && body.len() <= at,
                    "{mode:?}: {}",
                    body.len()
                );
                assert!(body2.is_empty(), "{mode:?}: bytes past the cut");
            }
            // The first request learns the length: a claimed length past the real end is a short body there.
            Mode::LongLength => assert!(body.len() <= len, "{mode:?}: {}", body.len()),
            Mode::NotFoundAfter(_) => assert!(body.len() == 100 && body2.is_empty(), "{mode:?}"),
            _ => {}
        }
    }
}

/// Sources the cache can't serve by ranges (no ranges: a server without them, or a live stream; an HLS playlist,
/// whose readers resolve segments against the URL they opened) are sent back to the source with a 302, and still
/// play.
#[test]
fn sources_without_ranges_and_playlists_go_to_the_source() {
    let _turn = together();
    let file = clip();
    for mode in [Mode::NoRanges, Mode::Playlist] {
        let upstream = Upstream::start(Arc::clone(&file), mode);
        let cache = SourceCache::start(&upstream.url, 64 * MIB).expect("a cache");
        let (status, head, body) = fetch_with_head(cache.url(), Some("bytes=0-"));
        assert_eq!(status, 302, "{mode:?}: {head}");
        assert!(
            body.is_empty(),
            "{mode:?}: {} bytes with the redirect",
            body.len()
        );
        let location = format!("location: {}", upstream.url);
        assert!(
            head.to_ascii_lowercase().contains(&location),
            "{mode:?}: {head}"
        );
        assert_eq!(cache.cached_bytes(), 0, "{mode:?}: kept bytes");
    }
    // Matroska: an MP4 with its index at the end can't play without ranges, cached or not.
    let mkv = Arc::new(std::fs::read(media(MKV)).expect("the clip"));
    let upstream = Upstream::start(mkv, Mode::NoRanges);
    let mut player = Player::open(&Source::Url(upstream.url.clone()), None, None).expect("a URL");
    player.set_muted(true);
    player.play();
    let frames = common::poll_until(&mut player, Duration::from_secs(30), "a frame", |_, f| {
        !f.is_empty()
    });
    assert!(!frames.is_empty());
}

#[cfg(target_os = "linux")]
fn counts() -> (usize, usize) {
    let n = |dir| std::fs::read_dir(dir).expect("procfs").count();
    (n("/proc/self/task"), n("/proc/self/fd"))
}

/// Dropping a player while its cache waits on the upstream returns at once and leaves no thread or descriptor.
#[cfg(target_os = "linux")]
#[test]
fn dropping_a_player_mid_download_leaves_nothing() {
    let _turn = together();
    let file = clip();
    let upstream = Upstream::start(Arc::clone(&file), Mode::StallAt(1_500_000));
    let before = counts();
    let mut player = Player::open(&Source::Url(upstream.url.clone()), None, None).expect("a URL");
    player.play();
    let deadline = Instant::now() + Duration::from_secs(15);
    while upstream.sent() < 1_500_000 {
        let _ = player.poll();
        assert!(
            Instant::now() < deadline,
            "the upstream never got to the stall; state {:?}",
            player.state()
        );
        std::thread::sleep(Duration::from_millis(4));
    }
    let during = counts();
    let started = Instant::now();
    drop(player);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(2), "drop took {took:?}");
    let settled = common::after_reaping(|| counts() == before);
    assert!(
        settled,
        "threads and descriptors: {before:?} before, {during:?} during, {:?} after",
        counts()
    );
}
