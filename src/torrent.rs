//! Torrents played while they download (feature `torrents`): one file of a librqbit torrent, served to lumina over
//! a loopback HTTP endpoint from librqbit's seekable stream, which fetches the pieces at the read position first.
//!
//! Why HTTP and not an `FFmpeg` custom I/O context: lumina opens every source by URL with its own providers
//! (`CorePlayer::init_decoder` calls `default_providers()`, `player.rs:369`, and its audio thread opens the URL
//! again the same way, `audio_decoder.rs:83`), so a demuxer of ours never reaches it; `CorePlayer::with_decoder`
//! (`player.rs:230`) takes our decoder but leaves `audio_thread` `None` (`player.rs:263`): no sound. An
//! `http://127.0.0.1` URL goes through lumina's own path, sound included, and the subtitle and recording readers
//! open it too.

#![forbid(unsafe_code)]

use std::fmt;
use std::io::SeekFrom;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use librqbit::ManagedTorrent;
use tokio::io::{
    AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, oneshot};

/// Connections served at once for one player: its video and audio readers, the probe, subtitles, a recording, and
/// a reconnect after a seek. librqbit lends a stream one of its 8 blocking permits for as long as it's open
/// (`SessionOptions::runtime_worker_threads`), so this stays below that. More are refused (closed at once).
const MAX_CONNECTIONS: usize = 6;
/// A request's head: anything longer is refused.
const MAX_HEAD: u64 = 8 * 1024;
/// How long a connection may take to send its request.
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Bytes read from librqbit's stream per write to the socket.
const CHUNK: usize = 256 * 1024;

/// One file of a librqbit torrent, to play with [`crate::Source::Torrent`] while it downloads.
#[derive(Clone)]
pub struct TorrentFile {
    torrent: Arc<ManagedTorrent>,
    file: usize,
}

impl TorrentFile {
    /// File number `file` (in the torrent's file list) of `torrent`, which must stay in its session while it plays.
    #[must_use]
    pub fn new(torrent: Arc<ManagedTorrent>, file: usize) -> Self {
        Self { torrent, file }
    }
}

impl PartialEq for TorrentFile {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.torrent, &other.torrent) && self.file == other.file
    }
}

impl Eq for TorrentFile {}

impl fmt::Debug for TorrentFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TorrentFile")
            .field("info_hash", &self.torrent.info_hash().as_string())
            .field("file", &self.file)
            .finish()
    }
}

/// Serves one torrent file at `url` on 127.0.0.1 until dropped.
///
/// Threads: one thread of ours runs a one-worker tokio runtime with the listener and its connections; `Drop` stops
/// it, which closes every connection (a reader waiting for a piece gets an error at once), and joins it.
pub(crate) struct Server {
    url: String,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// Starts serving `source`.
    ///
    /// # Errors
    /// A message if the torrent has no metadata yet, no such file, or the listener or its thread can't start.
    pub(crate) fn start(source: &TorrentFile) -> Result<Self, String> {
        let len = source
            .torrent
            .with_metadata(|m| m.file_infos.get(source.file).map(|f| f.len))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("the torrent has no file {}", source.file))?;
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let mut token = [0u8; 16];
        getrandom::fill(&mut token).map_err(|e| e.to_string())?;
        // Unguessable, so another program or user on this computer can't read what's playing.
        let path = format!("/{:032x}", u128::from_le_bytes(token));
        let url = format!("http://127.0.0.1:{port}{path}");
        let (stop, stopped) = oneshot::channel();
        let served = Served {
            torrent: Arc::clone(&source.torrent),
            file: source.file,
            len,
            path,
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("gpui-video torrent")
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        // Multi-thread: librqbit's stream reads through `block_in_place`, which panics on a current-thread runtime.
        let thread = std::thread::Builder::new()
            .name("gpui-video torrent server".into())
            .spawn(move || {
                runtime.block_on(serve(listener, Arc::new(served), stopped));
                // `runtime` drops here, off any async context: its tasks are cancelled and its worker joined.
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            url,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    /// The URL lumina opens.
    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // A server that already ended has dropped its receiver: nothing left to stop.
        let _ = self.stop.take().map(|stop| stop.send(()));
        if let Some(thread) = self.thread.take() {
            // A thread that panicked has nothing left to clean up.
            let _ = thread.join();
        }
    }
}

/// What a server hands out.
struct Served {
    torrent: Arc<ManagedTorrent>,
    file: usize,
    len: u64,
    path: String,
}

async fn serve(
    listener: std::net::TcpListener,
    served: Arc<Served>,
    mut stopped: oneshot::Receiver<()>,
) {
    let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
        return;
    };
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    // Dropped (and so aborted) when the server stops.
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stopped => return,
            accepted = listener.accept() => {
                let Ok((socket, _)) = accepted else {
                    // Out of file descriptors and the like: try again a little later rather than spin.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                // Full: the connection is closed unanswered.
                let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else { continue };
                let served = Arc::clone(&served);
                connections.spawn(async move {
                    // An error here only ends this connection; the reader sees it closed.
                    let _ = connection(socket, &served).await;
                    drop(slot);
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

/// Answers one request, then closes.
async fn connection(socket: TcpStream, served: &Served) -> std::io::Result<()> {
    let (reader, mut writer) = socket.into_split();
    let mut reader = BufReader::new(reader);
    let mut head = String::new();
    let read = tokio::time::timeout(HEAD_TIMEOUT, async {
        let mut limited = (&mut reader).take(MAX_HEAD);
        loop {
            let before = head.len();
            if limited.read_line(&mut head).await? == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
            }
            if matches!(&head[before..], "\r\n" | "\n") {
                return Ok(());
            }
        }
    })
    .await;
    if !matches!(read, Ok(Ok(()))) {
        return respond(&mut writer, 400, "Bad Request", "").await;
    }
    let reply = answer(&head, &served.path, served.len);
    let (start, end) = match reply {
        Reply::Refused(code, reason) => return respond(&mut writer, code, reason, "").await,
        Reply::Unsatisfiable => {
            let range = format!("Content-Range: bytes */{}\r\n", served.len);
            return respond(&mut writer, 416, "Range Not Satisfiable", &range).await;
        }
        Reply::Whole { head_only } | Reply::Part { head_only, .. } if head_only => {
            return headers(&mut writer, &reply, served.len).await;
        }
        Reply::Whole { .. } => (0, served.len),
        Reply::Part { start, end, .. } => (start, end + 1),
    };
    headers(&mut writer, &reply, served.len).await?;
    let body = async {
        let stream = Arc::clone(&served.torrent)
            .stream(served.file)
            .await
            .map_err(std::io::Error::other)?;
        let mut stream = BufReader::with_capacity(CHUNK, stream);
        stream.seek(SeekFrom::Start(start)).await?;
        tokio::io::copy_buf(&mut stream.take(end - start), &mut writer).await?;
        writer.shutdown().await
    };
    // The reader closing its end (FFmpeg does on every seek) ends the wait for a piece it no longer wants, and
    // gives back librqbit's permit.
    let gone = async {
        let mut scrap = [0u8; 256];
        while matches!(reader.read(&mut scrap).await, Ok(n) if n > 0) {}
    };
    tokio::select! {
        done = body => done,
        () = gone => Ok(()),
    }
}

/// What a request gets.
#[derive(Debug, PartialEq, Eq)]
enum Reply {
    /// The whole file (no range asked, or one we ignore).
    Whole { head_only: bool },
    /// Bytes `start..=end`.
    Part {
        start: u64,
        end: u64,
        head_only: bool,
    },
    /// A range starting past the end.
    Unsatisfiable,
    /// Refused with this status.
    Refused(u16, &'static str),
}

/// Reads a request head (untrusted: any local program can connect) for a file of `len` bytes served at `path`.
fn answer(head: &str, path: &str, len: u64) -> Reply {
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (method, target) = (first.next().unwrap_or_default(), first.next());
    let head_only = match method {
        "GET" => false,
        "HEAD" => true,
        _ => return Reply::Refused(405, "Method Not Allowed"),
    };
    if target != Some(path) {
        return Reply::Refused(404, "Not Found");
    }
    let range = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("range")
            .then(|| value.trim())
    });
    // One range of bytes; anything else is ignored, as RFC 9110 allows, and the whole file sent.
    let Some((from, to)) = range
        .and_then(|r| r.strip_prefix("bytes="))
        .and_then(|r| r.split_once('-'))
    else {
        return Reply::Whole { head_only };
    };
    let (start, end) = match (from.trim().parse::<u64>(), to.trim()) {
        (Ok(start), "") => (start, len.saturating_sub(1)),
        (Ok(start), to) => match to.parse::<u64>() {
            Ok(end) if end >= start => (start, end.min(len.saturating_sub(1))),
            _ => return Reply::Whole { head_only },
        },
        // The last `to` bytes.
        (Err(_), to) if from.trim().is_empty() => match to.parse::<u64>() {
            Ok(0) => return Reply::Unsatisfiable,
            Ok(n) => (len.saturating_sub(n), len.saturating_sub(1)),
            Err(_) => return Reply::Whole { head_only },
        },
        _ => return Reply::Whole { head_only },
    };
    if start >= len {
        return Reply::Unsatisfiable;
    }
    Reply::Part {
        start,
        end,
        head_only,
    }
}

async fn headers(
    writer: &mut (impl AsyncWrite + Unpin),
    reply: &Reply,
    len: u64,
) -> std::io::Result<()> {
    let head = match *reply {
        Reply::Part { start, end, .. } => format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{len}\r\nContent-Length: {}\r\n",
            end - start + 1
        ),
        _ => format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n"),
    };
    let head = format!(
        "{head}Accept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n"
    );
    writer.write_all(head.as_bytes()).await
}

async fn respond(
    writer: &mut (impl AsyncWrite + Unpin),
    code: u16,
    reason: &str,
    extra: &str,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    writer.write_all(head.as_bytes()).await?;
    writer.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(path: &str, range: Option<&str>) -> String {
        let range = range.map_or(String::new(), |r| format!("Range: {r}\r\n"));
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{range}\r\n")
    }

    #[test]
    fn requests_get_the_right_bytes_or_nothing() {
        let (path, len) = ("/abc", 1000);
        let part = |start, end| Reply::Part {
            start,
            end,
            head_only: false,
        };
        assert_eq!(
            answer(&get(path, None), path, len),
            Reply::Whole { head_only: false }
        );
        assert_eq!(
            answer(&get(path, Some("bytes=0-")), path, len),
            part(0, 999)
        );
        assert_eq!(
            answer(&get(path, Some("bytes=100-199")), path, len),
            part(100, 199)
        );
        assert_eq!(
            answer(&get(path, Some("bytes=900-5000")), path, len),
            part(900, 999)
        );
        assert_eq!(
            answer(&get(path, Some("bytes=-10")), path, len),
            part(990, 999)
        );
        assert_eq!(
            answer("GET /abc HTTP/1.1\r\nrAnGe:  bytes=5-6 \r\n\r\n", path, len),
            part(5, 6)
        );
        assert_eq!(
            answer(&get(path, Some("bytes=1000-")), path, len),
            Reply::Unsatisfiable
        );
        assert_eq!(
            answer(&get(path, Some("bytes=-0")), path, len),
            Reply::Unsatisfiable
        );
        // Ranges we don't serve, and malformed ones, get the whole file.
        for odd in [
            "bytes=5-1",
            "bytes=0-1,5-6",
            "items=0-1",
            "bytes=x-",
            "bytes=-x",
            "bytes=",
        ] {
            assert_eq!(
                answer(&get(path, Some(odd)), path, len),
                Reply::Whole { head_only: false },
                "{odd}"
            );
        }
        // Only the token's path, only GET and HEAD.
        for (head, code) in [
            (get("/abd", None), 404),
            (get("/abc/../abc", None), 404),
            (get("/", None), 404),
            ("GET\r\n\r\n".to_owned(), 404),
            ("POST /abc HTTP/1.1\r\n\r\n".to_owned(), 405),
            (String::new(), 405),
        ] {
            assert!(
                matches!(answer(&head, path, len), Reply::Refused(c, _) if c == code),
                "{head:?}"
            );
        }
        assert_eq!(
            answer("HEAD /abc HTTP/1.1\r\n\r\n", path, len),
            Reply::Whole { head_only: true }
        );
        // An empty file: nothing to give from any position.
        assert_eq!(
            answer(&get(path, Some("bytes=0-")), path, 0),
            Reply::Unsatisfiable
        );
    }
}
