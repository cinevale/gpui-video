//! Network sources (G1), offline: local HTTP and HTTPS servers. A source whose certificate doesn't check out fails as
//! a certificate failure and plays when opened unchecked; headers arrive clean; a remote playlist can't reach local
//! files; a missing file is a network failure. Skipped without ffmpeg (to make the clip) or openssl (the
//! certificate).

mod common;

use std::io::{BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{poll_until, run_tool};
use gpui_video::{FailureKind, NetworkOptions, Player, Source, State};

const OPEN: Duration = Duration::from_secs(20);

/// An empty scratch folder for this test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gpui-video-net-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A 2 s test clip (MPEG-TS, so it plays from any byte), or `None` without ffmpeg.
fn clip(dir: &Path) -> Option<PathBuf> {
    let path = dir.join("clip.ts");
    run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=2",
            "-c:v",
            "libx264",
            "-g",
            "25",
            "-f",
            "mpegts",
            "-y",
            path.to_str()?,
        ],
    )?;
    Some(path)
}

/// Reads one HTTP request's head; returns its lines.
fn request_head(reader: &mut impl std::io::BufRead) -> Vec<String> {
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            return lines;
        }
        lines.push(line.trim_end().to_owned());
    }
}

/// Answers one request on `out`: `files` by path (`/name`), 404 otherwise; `Range: bytes=N-` honoured.
fn answer(
    out: &mut impl std::io::Write,
    head: &[String],
    files: &[(String, Vec<u8>)],
) -> std::io::Result<()> {
    let path = head
        .first()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/");
    let from = head
        .iter()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("range: bytes=")
                .map(str::to_owned)
        })
        .and_then(|r| {
            r.split('-')
                .next()
                .and_then(|n| n.trim().parse::<usize>().ok())
        });
    let Some((_, body)) = files.iter().find(|(name, _)| format!("/{name}") == path) else {
        return out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
    };
    let start = from.unwrap_or(0).min(body.len());
    let status = if from.is_some() {
        "206 Partial Content"
    } else {
        "200 OK"
    };
    write!(
        out,
        "HTTP/1.1 {status}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\n\r\n",
        body.len().saturating_sub(1),
        body.len(),
        body.len() - start
    )?;
    out.write_all(&body[start..])
}

/// A plain HTTP server for `files`, keeping every request's head. Runs until the test process ends.
fn http_server(files: Vec<(String, Vec<u8>)>) -> (u16, Arc<Mutex<Vec<Vec<String>>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&seen);
    let files = Arc::new(files);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (files, kept) = (Arc::clone(&files), Arc::clone(&kept));
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut out = stream;
                loop {
                    let head = request_head(&mut reader);
                    if head.is_empty() {
                        return;
                    }
                    kept.lock().expect("lock").push(head.clone());
                    if answer(&mut out, &head, &files).is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, seen)
}

/// An HTTPS server for `files` with a self-signed certificate for 127.0.0.1, or `None` without openssl.
fn https_server(dir: &Path, files: Vec<(String, Vec<u8>)>) -> Option<u16> {
    use rustls::pki_types::pem::PemObject as _;
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    run_tool(
        "openssl",
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=127.0.0.1",
            // An extension makes it X.509 version 3 (LibreSSL writes version 1 otherwise, which rustls refuses).
            "-addext",
            "subjectAltName=IP:127.0.0.1",
            "-keyout",
            key.to_str()?,
            "-out",
            cert.to_str()?,
        ],
    )?;
    let certs = rustls::pki_types::CertificateDer::pem_file_iter(&cert)
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let key = rustls::pki_types::PrivateKeyDer::from_pem_file(&key).ok()?;
    #[allow(deprecated, reason = "a local test server")]
    let provider = rustls::crypto::ring::default_provider();
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .ok()?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .ok()?,
    );
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    let port = listener.local_addr().ok()?.port();
    let files = Arc::new(files);
    std::thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            let (config, files) = (Arc::clone(&config), Arc::clone(&files));
            std::thread::spawn(move || {
                let Ok(connection) = rustls::ServerConnection::new(config) else {
                    return;
                };
                let mut tls = rustls::StreamOwned::new(connection, socket);
                loop {
                    let mut head_bytes = Vec::new();
                    let mut byte = [0u8; 1];
                    // A handshake refused by the client ends here.
                    while !head_bytes.ends_with(b"\r\n\r\n") {
                        if tls.read(&mut byte).unwrap_or(0) == 0 {
                            return;
                        }
                        head_bytes.push(byte[0]);
                    }
                    let head: Vec<String> = String::from_utf8_lossy(&head_bytes)
                        .lines()
                        .filter(|l| !l.is_empty())
                        .map(str::to_owned)
                        .collect();
                    if answer(&mut tls, &head, &files).is_err() || tls.flush().is_err() {
                        return;
                    }
                }
            });
        }
    });
    Some(port)
}

fn open(url: String, network: NetworkOptions) -> Player {
    let mut player = Player::open_network(&Source::Url(url), None, None, network, Duration::ZERO)
        .expect("valid source");
    player.set_muted(true);
    player
}

#[test]
fn an_untrusted_certificate_fails_as_one_and_plays_when_opened_anyway() {
    let dir = scratch("tls");
    let Some(clip) = clip(&dir) else {
        eprintln!("SKIPPED: no test clip");
        return;
    };
    let bytes = std::fs::read(&clip).expect("clip");
    let Some(port) = https_server(&dir, vec![("clip.ts".into(), bytes)]) else {
        eprintln!("SKIPPED: no HTTPS server (openssl?)");
        return;
    };
    let url = format!("https://127.0.0.1:{port}/clip.ts");
    assert!(
        gpui_video::network::certificate_problem(&url).is_some_and(|why| why.contains("trusted")),
        "the check names the problem"
    );
    let mut checked = open(url.clone(), NetworkOptions::default());
    poll_until(&mut checked, OPEN, "the failure", |p, _| {
        matches!(p.state(), State::Failed(_))
    });
    let failure = checked.failure().expect("a failure");
    assert_eq!(failure.kind, FailureKind::Certificate, "{failure:?}");
    // Open anyway: this open only, unchecked.
    let mut anyway = open(
        url,
        NetworkOptions {
            verify_tls: false,
            ..NetworkOptions::default()
        },
    );
    anyway.play();
    let frames = poll_until(&mut anyway, OPEN, "frames, unchecked", |_, frames| {
        frames.len() > 5
    });
    assert!(!frames.is_empty());
    assert!(anyway.failure().is_none());
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn headers_arrive_without_line_breaks() {
    let dir = scratch("headers");
    let Some(clip) = clip(&dir) else {
        eprintln!("SKIPPED: no test clip");
        return;
    };
    let (port, seen) = http_server(vec![(
        "clip.ts".into(),
        std::fs::read(&clip).expect("clip"),
    )]);
    let mut player = open(
        format!("http://127.0.0.1:{port}/clip.ts"),
        NetworkOptions {
            referer: Some("http://tv.example/\r\nX-Evil: 1".into()),
            user_agent: Some("Cinevale-test".into()),
            verify_tls: true,
        },
    );
    poll_until(&mut player, OPEN, "opened", |p, _| {
        p.state() == State::Paused
    });
    let seen = seen.lock().expect("lock").clone();
    let first = seen.first().expect("a request");
    eprintln!("request: {first:?}");
    assert!(
        first
            .iter()
            .any(|l| l == "Referer: http://tv.example/X-Evil: 1"),
        "{first:?}"
    );
    assert!(
        first.iter().any(|l| l == "User-Agent: Cinevale-test"),
        "{first:?}"
    );
    assert!(
        seen.iter().flatten().all(|l| !l.starts_with("X-Evil")),
        "no header made from a line break"
    );
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn a_remote_playlist_cant_reach_local_files_and_a_missing_file_is_a_network_failure() {
    let dir = scratch("whitelist");
    let Some(clip) = clip(&dir) else {
        eprintln!("SKIPPED: no test clip");
        return;
    };
    let playlist = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nfile://{}\n#EXT-X-ENDLIST\n",
        clip.display()
    );
    let (port, _) = http_server(vec![("list.m3u8".into(), playlist.into_bytes())]);
    let mut remote = open(
        format!("http://127.0.0.1:{port}/list.m3u8"),
        NetworkOptions::default(),
    );
    remote.play();
    let frames = poll_until(&mut remote, OPEN, "the refusal", |p, _| {
        matches!(p.state(), State::Failed(_))
    });
    assert!(frames.is_empty(), "nothing from the local file played");

    let mut missing = open(
        format!("http://127.0.0.1:{port}/missing.ts"),
        NetworkOptions::default(),
    );
    poll_until(&mut missing, OPEN, "the failure", |p, _| {
        matches!(p.state(), State::Failed(_))
    });
    assert_eq!(
        missing.failure().map(|f| f.kind),
        Some(FailureKind::Network),
        "{:?}",
        missing.failure()
    );
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn a_network_source_is_fetched_once_for_picture_sound_and_probe_and_cached() {
    let dir = scratch("cache");
    let Some(clip) = clip(&dir) else {
        eprintln!("SKIPPED: no test clip");
        return;
    };
    let (port, seen) = http_server(vec![(
        "clip.ts".into(),
        std::fs::read(&clip).expect("clip"),
    )]);
    let mut player = open(
        format!("http://127.0.0.1:{port}/clip.ts"),
        NetworkOptions::default(),
    );
    player.play();
    poll_until(&mut player, OPEN, "the end", |p, _| {
        p.state() == State::Ended
    });
    let state = player.cache_state().expect("a network source is cached");
    assert!(state.ended, "{state:?}");
    assert!(
        state.back > Duration::from_secs(1),
        "what played is kept behind: {state:?}"
    );
    let gets = |seen: &Mutex<Vec<Vec<String>>>| {
        seen.lock()
            .expect("lock")
            .iter()
            .filter(|head| head.first().is_some_and(|l| l.starts_with("GET /clip.ts")))
            .count()
    };
    let cached = gets(&seen);
    // What one open of the source costs (FFmpeg reconnects to read the start again after probing it), from a
    // second server so the counts don't mix.
    let (once_port, once_seen) = http_server(vec![(
        "clip.ts".into(),
        std::fs::read(&clip).expect("clip"),
    )]);
    let provider = lumina_video_core::ffmpeg_media::FfmpegDemuxerProvider::default();
    let mut once = lumina_video_core::media_backend::DemuxerProvider::open(
        &provider,
        &format!("http://127.0.0.1:{once_port}/clip.ts"),
    )
    .expect("one open");
    while once.read().expect("reads").is_some() {}
    let one_open = gets(&once_seen);
    assert_eq!(
        cached, one_open,
        "picture, sound and probe fetch the source as one open does"
    );
    std::fs::remove_dir_all(&dir).expect("clean up");
}

/// An adaptive stream's two qualities (360p and 180p) as a master playlist, its variants and their segments, or
/// `None` without ffmpeg.
fn two_quality_stream(dir: &Path) -> Option<Vec<(String, Vec<u8>)>> {
    let video = dir.join("v_%v.m3u8");
    let segments = dir.join("s_%v_%d.ts");
    run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25:duration=4",
            "-filter_complex",
            "[0:v]split=2[a][b];[b]scale=320:180[small]",
            "-map",
            "[a]",
            "-map",
            "[small]",
            "-c:v",
            "libx264",
            "-g",
            "25",
            "-b:v:0",
            "800k",
            "-b:v:1",
            "200k",
            "-f",
            "hls",
            "-hls_time",
            "2",
            "-hls_playlist_type",
            "vod",
            "-master_pl_name",
            "master.m3u8",
            "-var_stream_map",
            "v:0 v:1",
            "-hls_segment_filename",
            segments.to_str()?,
            video.to_str()?,
        ],
    )?;
    let files = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_owned();
            Some((name, std::fs::read(e.path()).ok()?))
        })
        .collect();
    Some(files)
}

/// An adaptive stream's qualities are listed best first; one can be chosen, then automatic again, and a quality the
/// stream hasn't is refused.
#[test]
fn an_adaptive_streams_qualities_are_listed_and_one_can_be_chosen() {
    let dir = scratch("variants");
    let Some(files) = two_quality_stream(&dir) else {
        eprintln!("SKIPPED: no ffmpeg to make the stream");
        return;
    };
    let (port, _) = http_server(files);
    let mut player = open(
        format!("http://127.0.0.1:{port}/master.m3u8"),
        NetworkOptions::default(),
    );
    player.play();
    poll_until(&mut player, OPEN, "the qualities", |p, _| {
        p.variants().len() == 2 && p.active_variant().is_some()
    });
    let variants = player.variants();
    let heights: Vec<_> = variants.iter().map(|v| v.height).collect();
    assert_eq!(heights, [Some(360), Some(180)], "best first");
    assert_eq!(player.selected_variant(), None, "automatic to start");
    let small = variants[1].index;
    player
        .select_variant(Some(small))
        .expect("a quality it has");
    poll_until(&mut player, OPEN, "the chosen quality", |p, _| {
        p.selected_variant() == Some(small) && p.active_variant() == Some(small)
    });
    player.select_variant(None).expect("automatic");
    poll_until(&mut player, OPEN, "automatic again", |p, _| {
        p.selected_variant().is_none()
    });
    assert!(matches!(
        player.select_variant(Some(99)),
        Err(gpui_video::PlayerError::NoSuchTrack(99))
    ));
    std::fs::remove_dir_all(&dir).expect("clean up");
}

/// Recording reads the player's own stream: no second connection (the recorder opened the source again: a live
/// channel's master playlist with `FFmpeg`'s HLS, over 20 s and every quality written into the file), one picture
/// stream, the quality playing.
#[test]
fn recording_an_adaptive_stream_reads_the_players_stream() {
    let dir = scratch("record-variants");
    let Some(files) = two_quality_stream(&dir) else {
        eprintln!("SKIPPED: no ffmpeg to make the stream");
        return;
    };
    let (port, seen) = http_server(files);
    let mut player = open(
        format!("http://127.0.0.1:{port}/master.m3u8"),
        NetworkOptions::default(),
    );
    player.play();
    poll_until(&mut player, OPEN, "a frame", |_, frames| !frames.is_empty());
    let file = dir.join("recording.mkv");
    player.start_recording(&file).expect("records");
    poll_until(&mut player, OPEN, "the end", |p, _| {
        p.state() == State::Ended
    });
    let saved = player.stop_recording().expect("finished");
    assert!(
        matches!(saved, Some(gpui_video::Recorded::Saved { .. })),
        "{saved:?}"
    );
    let masters = seen
        .lock()
        .expect("lock")
        .iter()
        .filter(|head| {
            head.first()
                .is_some_and(|line| line.contains("master.m3u8"))
        })
        .count();
    assert_eq!(
        masters, 1,
        "the master playlist fetched once, by the player: the recording added no connection"
    );
    let Some(out) = run_tool(
        "ffprobe",
        &[
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "csv=p=0",
            file.to_str().expect("UTF-8"),
        ],
    ) else {
        return;
    };
    assert_eq!(
        String::from_utf8_lossy(&out).trim(),
        "video",
        "one picture stream"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Four seconds in two qualities with the sound in two renditions of its own (English and French), as files to serve.
fn sound_renditions_stream(dir: &Path) -> Option<Vec<(String, Vec<u8>)>> {
    let video = dir.join("v_%v.m3u8");
    let segments = dir.join("s_%v_%d.ts");
    let (video, segments) = (video.to_str()?, segments.to_str()?);
    let made = run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000:duration=4",
            "-filter_complex",
            "[0:v]split=2[a][b];[b]scale=160:90[small]",
            "-map",
            "[a]",
            "-map",
            "[small]",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-c:v",
            "libx264",
            "-g",
            "25",
            "-b:v:0",
            "600k",
            "-b:v:1",
            "200k",
            "-c:a",
            "aac",
            "-f",
            "hls",
            "-hls_time",
            "2",
            "-hls_playlist_type",
            "vod",
            "-master_pl_name",
            "master.m3u8",
            "-var_stream_map",
            "a:0,agroup:aud,language:en,name:English,default:yes a:1,agroup:aud,language:fr,name:French \
             v:0,agroup:aud v:1,agroup:aud",
            "-hls_segment_filename",
            segments,
            video,
        ],
    );
    made?;
    let files = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            Some((
                e.file_name().to_str()?.to_owned(),
                std::fs::read(e.path()).ok()?,
            ))
        })
        .collect();
    Some(files)
}

/// A stream whose sound is in renditions of its own (English and French): the recording, read from the player's
/// stream, holds the picture and both sound tracks, each with sound in it.
#[test]
fn recording_a_stream_with_sound_renditions_keeps_every_language() {
    let dir = scratch("record-renditions");
    let Some(files) = sound_renditions_stream(&dir) else {
        eprintln!("SKIPPED: no ffmpeg to make the stream");
        return;
    };
    let (port, _) = http_server(files);
    let mut player = open(
        format!("http://127.0.0.1:{port}/master.m3u8"),
        NetworkOptions::default(),
    );
    player.play();
    poll_until(&mut player, OPEN, "a frame", |_, frames| !frames.is_empty());
    let file = dir.join("recording.mkv");
    player.start_recording(&file).expect("records");
    poll_until(&mut player, OPEN, "the end", |p, _| {
        p.state() == State::Ended
    });
    let saved = player.stop_recording().expect("finished");
    assert!(
        matches!(saved, Some(gpui_video::Recorded::Saved { .. })),
        "{saved:?}"
    );
    let Some(out) = run_tool(
        "ffprobe",
        &[
            "-v",
            "error",
            "-count_packets",
            "-show_entries",
            "stream=codec_type,nb_read_packets",
            "-of",
            "csv=p=0",
            file.to_str().expect("UTF-8"),
        ],
    ) else {
        return;
    };
    let text = String::from_utf8_lossy(&out);
    let streams: Vec<&str> = text.lines().collect();
    assert_eq!(streams.len(), 3, "a picture and two sound tracks: {text}");
    assert!(streams[0].starts_with("video,"), "{text}");
    for line in &streams[1..] {
        let packets: u32 = line
            .strip_prefix("audio,")
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        assert!(packets > 20, "each sound track holds sound: {text}");
    }
    std::fs::remove_dir_all(&dir).ok();
}
