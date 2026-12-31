//! Torrents played while they download (feature `torrents`): one file of a librqbit torrent, read from librqbit's
//! seekable stream, which fetches the pieces at the read position first.
//!
//! lumina's video and audio demuxers read it through [`ByteSource`]: `FFmpeg` custom I/O (lumina's
//! `ByteSourceDemuxerProvider`, given to `CorePlayer::with_providers`), no socket. The player's probe, subtitle and
//! recording readers open the source by URL, so a loopback HTTP `Server` serves them the same file.

#![forbid(unsafe_code)]

use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use librqbit::ManagedTorrent;
use lumina_video_core::ffmpeg_media::ByteSourceDemuxerProvider;
use lumina_video_core::media_backend::DemuxerProvider;
use tokio::io::{AsyncReadExt, AsyncSeekExt, BufReader};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::runtime::Runtime;
use tokio::sync::watch;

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

/// The length of `source`'s file.
fn file_len(source: &TorrentFile) -> Result<u64, String> {
    source
        .torrent
        .with_metadata(|m| m.file_infos.get(source.file).map(|f| f.len))
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("the torrent has no file {}", source.file))
}

/// One torrent file as bytes for `FFmpeg`'s custom I/O: [`ByteSource::demuxer`] goes into the `MediaProviders`
/// given to lumina's `CorePlayer::with_providers` (with any URL; it isn't opened).
///
/// Each open gets its own librqbit stream (one of its 8 blocking permits while it lives), read on the opening
/// thread. Dropping this ends every read and open still waiting for a piece with an error, so drop it before the
/// player: lumina joins its threads on drop.
pub struct ByteSource {
    torrent: Arc<ManagedTorrent>,
    file: usize,
    runtime: Arc<Runtime>,
    stop: watch::Sender<bool>,
}

impl ByteSource {
    /// Reads `source`.
    ///
    /// # Errors
    /// A message if the torrent has no metadata yet, no such file, or the runtime can't start.
    pub fn start(source: &TorrentFile) -> Result<Self, String> {
        file_len(source)?;
        Ok(Self {
            torrent: Arc::clone(&source.torrent),
            file: source.file,
            runtime: Arc::new(crate::loopback::runtime("gpui-video torrent")?),
            stop: watch::channel(false).0,
        })
    }

    /// The demuxer provider reading this file.
    #[must_use]
    pub fn demuxer(&self) -> Arc<dyn DemuxerProvider> {
        let (torrent, file) = (Arc::clone(&self.torrent), self.file);
        let (runtime, stop) = (Arc::clone(&self.runtime), self.stop.subscribe());
        Arc::new(ByteSourceDemuxerProvider::new(move |_url| {
            let mut stop = stop.clone();
            let stream = runtime.block_on(until_stopped(&mut stop, async {
                Arc::clone(&torrent)
                    .stream(file)
                    .await
                    .map_err(std::io::Error::other)
            }))?;
            Ok(Box::new(Reader {
                runtime: Arc::clone(&runtime),
                stream,
                stop,
            }))
        }))
    }
}

impl Drop for ByteSource {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

/// `work`, or an error once the [`ByteSource`] is dropped.
async fn until_stopped<T>(
    stop: &mut watch::Receiver<bool>,
    work: impl Future<Output = std::io::Result<T>>,
) -> std::io::Result<T> {
    tokio::select! {
        biased;
        // A dropped sender means stopped too.
        _ = stop.wait_for(|stopped| *stopped) => Err(std::io::ErrorKind::ConnectionAborted.into()),
        done = work => done,
    }
}

/// One open of a [`ByteSource`].
struct Reader<S> {
    // Shared by the readers: the last one may outlive the `ByteSource`.
    runtime: Arc<Runtime>,
    stream: S,
    stop: watch::Receiver<bool>,
}

impl<S: tokio::io::AsyncRead + Unpin> Read for Reader<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Self {
            runtime,
            stream,
            stop,
        } = self;
        runtime.block_on(until_stopped(stop, stream.read(buf)))
    }
}

impl<S: tokio::io::AsyncSeek + Unpin> Seek for Reader<S> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let Self {
            runtime,
            stream,
            stop,
        } = self;
        runtime.block_on(until_stopped(stop, stream.seek(pos)))
    }
}

/// Serves one torrent file at `url` on 127.0.0.1 until dropped (see [`crate::loopback::Server`]).
// Public only for tests/torrent.rs, which compares it with `ByteSource`.
#[doc(hidden)]
pub struct Server(crate::loopback::Server);

impl Server {
    /// Starts serving `source`.
    ///
    /// # Errors
    /// A message if the torrent has no metadata yet, no such file, or the listener or its thread can't start.
    pub fn start(source: &TorrentFile) -> Result<Self, String> {
        let served = Served {
            torrent: Arc::clone(&source.torrent),
            file: source.file,
            len: file_len(source)?,
        };
        crate::loopback::Server::start("gpui-video torrent server", Arc::new(served)).map(Self)
    }

    /// The URL lumina opens.
    #[must_use]
    pub fn url(&self) -> &str {
        self.0.url()
    }
}

/// What a server hands out.
struct Served {
    torrent: Arc<ManagedTorrent>,
    file: usize,
    len: u64,
}

impl crate::loopback::Body for Served {
    fn len(&self) -> impl Future<Output = Result<u64, crate::loopback::Refusal>> + Send {
        std::future::ready(Ok(self.len))
    }

    async fn send(&self, start: u64, end: u64, writer: &mut OwnedWriteHalf) -> std::io::Result<()> {
        let stream = Arc::clone(&self.torrent)
            .stream(self.file)
            .await
            .map_err(std::io::Error::other)?;
        let mut stream = BufReader::with_capacity(CHUNK, stream);
        stream.seek(SeekFrom::Start(start)).await?;
        tokio::io::copy_buf(&mut stream.take(end - start), writer).await?;
        Ok(())
    }
}
