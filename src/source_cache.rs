//! Network sources (`http`, `https`) read once for every reader. lumina's video and audio demuxers, the colour
//! probe, subtitles and recording each open the source themselves; over a slow link each downloaded the
//! interleaved file on its own, doubling the time to the first frame and stalling playback. Here they open one
//! [`crate::loopback`] URL instead, served from fetched blocks: each block crosses the link once while it stays in
//! the budget.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use http_body_util::{BodyExt, Empty};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, StatusCode, Uri, header};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{Notify, OnceCell};

use crate::loopback::{Body, Refusal};

/// Blocks are fetched and kept whole, at multiples of this offset.
const BLOCK: u64 = 64 * 1024;
/// Bytes kept per player. Readers spread over about 30 s of the file (subtitles read ahead, recording trails the
/// playhead), which this holds up to ~30 Mbit/s; past it a reader re-fetches what was evicted.
const BUDGET: usize = 128 << 20;
/// Upstream responses kept open where a reader stopped, for the next reader of the following block.
const CURSORS: usize = 4;
/// Redirects followed from the URL given.
const REDIRECTS: usize = 5;

/// One network source, served to every reader of one player from one cache. Dropping it closes every reader's
/// connection and upstream fetch and joins its thread (see [`crate::loopback::Server`]).
// Public only for tests/source_cache.rs.
#[doc(hidden)]
pub struct SourceCache {
    server: crate::loopback::Server,
    cache: Arc<Cache>,
}

impl SourceCache {
    /// A cache for `source` if it's one: an `http` or `https` URL that isn't a playlist (HLS readers resolve the
    /// segments against the URL they opened). `None` otherwise, and if the cache can't start (the readers then
    /// open the source themselves, as before).
    pub(crate) fn for_source(source: &crate::Source) -> Option<Self> {
        let crate::Source::Url(url) = source else {
            return None;
        };
        let (scheme, rest) = url.split_once("://")?;
        let path = rest.split(['?', '#']).next()?.to_ascii_lowercase();
        let network = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
        // shortcut: playlists are told apart by name here and by type once fetched (`Cache::find`); cache their
        // segments too if HLS turns out common.
        (network && !matches!(path.rsplit_once('.'), Some((_, "m3u8" | "m3u"))))
            .then(|| Self::start(url, BUDGET).ok())
            .flatten()
    }

    /// Serves `url`, keeping at most `budget` bytes (at least one block).
    ///
    /// # Errors
    /// A message if `url` isn't a URL, no TLS roots load, or the listener or its thread can't start.
    #[allow(
        deprecated,
        reason = "ring has no post-quantum key exchange; lumina's client uses it too, and aws-lc-rs isn't built"
    )]
    pub fn start(url: &str, budget: usize) -> Result<Self, String> {
        let upstream = url.parse::<Uri>().map_err(|e| e.to_string())?;
        // ring by name, as lumina does (network.rs): with aws-lc-rs also built, rustls can't pick a default.
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(rustls::crypto::ring::default_provider())
            .map_err(|e| e.to_string())?
            .https_or_http()
            .enable_http1()
            .build();
        let cache = Arc::new(Cache {
            client: Client::builder(TokioExecutor::new()).build(https),
            upstream,
            found: OnceCell::new(),
            blocks: Mutex::default(),
            changed: Notify::new(),
            budget: budget.max(usize::try_from(BLOCK).unwrap_or(usize::MAX)),
        });
        let server = crate::loopback::Server::start("gpui-video source cache", Arc::clone(&cache))?;
        Ok(Self { server, cache })
    }

    /// The URL readers open.
    #[must_use]
    pub fn url(&self) -> &str {
        self.server.url()
    }

    /// Bytes held now.
    #[must_use]
    pub fn cached_bytes(&self) -> usize {
        self.cache.blocks().size
    }
}

type Https = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

/// What the server's connections share. Lock order: only `blocks`, never held across an `.await`.
struct Cache {
    client: Https,
    upstream: Uri,
    /// Where the source ends up after redirects, and its length; or what every request gets instead.
    found: OnceCell<Result<(Uri, u64), Refusal>>,
    blocks: Mutex<Blocks>,
    /// Woken when a block lands or a fetch gives up.
    changed: Notify,
    budget: usize,
}

#[derive(Default)]
struct Blocks {
    /// Each block, and when it was last read: the least recently read goes first when over budget.
    kept: HashMap<u64, (Bytes, u64)>,
    size: usize,
    clock: u64,
    /// Blocks a reader is fetching now; readers wanting one wait for it.
    fetching: HashSet<u64>,
    cursors: Vec<Cursor>,
}

/// An upstream response, read up to block `next`.
struct Cursor {
    next: u64,
    body: Incoming,
    left: Bytes,
}

impl Cache {
    fn blocks(&self) -> MutexGuard<'_, Blocks> {
        // Nothing panics while holding it; a poisoned map is still consistent.
        self.blocks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn found(&self) -> Result<(Uri, u64), Refusal> {
        self.found.get_or_init(|| self.find()).await.clone()
    }

    /// Asks for the first byte, following redirects, to learn the length. Sources that won't serve ranges or a
    /// length (live streams), and playlists, are handed back to the readers with a redirect to the source.
    async fn find(&self) -> Result<(Uri, u64), Refusal> {
        let mut uri = self.upstream.clone();
        for _ in 0..=REDIRECTS {
            let response = self
                .client
                .request(get(&uri, 0, Some(0)))
                .await
                .map_err(|_| refusal(502))?;
            let status = response.status();
            if status.is_redirection() {
                uri = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|l| next_location(&uri, l.to_str().ok()?))
                    .ok_or_else(|| refusal(502))?;
                continue;
            }
            if status.is_client_error() || status.is_server_error() {
                return Err(refusal(status.as_u16()));
            }
            let playlist = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|t| t.to_str().ok())
                .is_some_and(|t| t.to_ascii_lowercase().contains("mpegurl"));
            let len = content_range(response.headers())
                .and_then(|(start, len)| (start == 0).then_some(len));
            return match len {
                Some(len) if status.as_u16() == 206 && !playlist => {
                    // One byte: read it, so the connection can carry the first block's fetch.
                    let _ = response.into_body().collect().await;
                    Ok((uri, len))
                }
                _ => Err(Refusal {
                    code: 302,
                    reason: "Found",
                    extra: format!("Location: {}\r\n", self.upstream),
                }),
            };
        }
        Err(refusal(508))
    }

    /// Block `index` of a source of `len` bytes at `uri`: kept, fetched by another reader, or fetched here.
    async fn block(&self, index: u64, uri: &Uri, len: u64) -> std::io::Result<Bytes> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let claimed = {
                let mut blocks = self.blocks();
                blocks.clock += 1;
                let now = blocks.clock;
                if let Some((bytes, read)) = blocks.kept.get_mut(&index) {
                    *read = now;
                    return Ok(bytes.clone());
                }
                blocks.fetching.insert(index)
            };
            if claimed {
                let _fetching = Fetching { cache: self, index };
                let bytes = self.fetch(index, uri, len).await?;
                self.keep(index, bytes.clone());
                return Ok(bytes);
            }
            changed.await;
        }
    }

    /// Reads block `index` upstream, from a response already there if one stopped right before it.
    async fn fetch(&self, index: u64, uri: &Uri, len: u64) -> std::io::Result<Bytes> {
        let start = index * BLOCK;
        let want = usize::try_from(BLOCK.min(len - start)).map_err(std::io::Error::other)?;
        let parked = {
            let mut blocks = self.blocks();
            let at = blocks.cursors.iter().position(|c| c.next == index);
            at.map(|at| blocks.cursors.swap_remove(at))
        };
        let mut cursor = match parked {
            Some(cursor) => cursor,
            None => self.open(uri, start, len).await?,
        };
        let mut block = Vec::with_capacity(want);
        while block.len() < want {
            if cursor.left.is_empty() {
                cursor.left = match cursor.body.frame().await {
                    Some(frame) => frame
                        .map_err(std::io::Error::other)?
                        .into_data()
                        .unwrap_or_default(),
                    None => {
                        return Err(std::io::Error::other("the source ended before its length"));
                    }
                };
            }
            let n = cursor.left.len().min(want - block.len());
            block.extend_from_slice(&cursor.left.split_to(n));
        }
        cursor.next = index + 1;
        if cursor.next * BLOCK < len {
            let mut blocks = self.blocks();
            blocks.cursors.push(cursor);
            if blocks.cursors.len() > CURSORS {
                // The oldest parked response: its reader moved on longest ago.
                blocks.cursors.remove(0);
            }
        }
        Ok(block.into())
    }

    /// An upstream response from byte `start` to the end, checked to be that range of this source.
    async fn open(&self, uri: &Uri, start: u64, len: u64) -> std::io::Result<Cursor> {
        let response = self
            .client
            .request(get(uri, start, None))
            .await
            .map_err(std::io::Error::other)?;
        if response.status().as_u16() != 206
            || content_range(response.headers()) != Some((start, len))
        {
            return Err(std::io::Error::other(format!(
                "the source answered {} for bytes {start}- of {len}",
                response.status()
            )));
        }
        Ok(Cursor {
            next: start / BLOCK,
            body: response.into_body(),
            left: Bytes::new(),
        })
    }

    fn keep(&self, index: u64, bytes: Bytes) {
        let mut blocks = self.blocks();
        blocks.clock += 1;
        let now = blocks.clock;
        blocks.size += bytes.len();
        if let Some((old, _)) = blocks.kept.insert(index, (bytes, now)) {
            blocks.size -= old.len();
        }
        while blocks.size > self.budget {
            let Some(oldest) = blocks
                .kept
                .iter()
                .min_by_key(|(_, (_, read))| *read)
                .map(|(&i, _)| i)
            else {
                break;
            };
            if let Some((evicted, _)) = blocks.kept.remove(&oldest) {
                blocks.size -= evicted.len();
            }
        }
    }
}

/// A block being fetched; its waiters are woken when the fetch ends, done, failed or cancelled.
struct Fetching<'a> {
    cache: &'a Cache,
    index: u64,
}

impl Drop for Fetching<'_> {
    fn drop(&mut self) {
        self.cache.blocks().fetching.remove(&self.index);
        self.cache.changed.notify_waiters();
    }
}

impl Body for Cache {
    async fn len(&self) -> Result<u64, Refusal> {
        self.found().await.map(|(_, len)| len)
    }

    async fn send(&self, start: u64, end: u64, writer: &mut OwnedWriteHalf) -> std::io::Result<()> {
        let (uri, len) = self
            .found()
            .await
            .map_err(|r| std::io::Error::other(format!("the source answered {}", r.code)))?;
        let mut at = start;
        while at < end {
            let index = at / BLOCK;
            let block = self.block(index, &uri, len).await?;
            let from = usize::try_from(at - index * BLOCK).map_err(std::io::Error::other)?;
            let to =
                usize::try_from(end - index * BLOCK).map_or(block.len(), |to| to.min(block.len()));
            writer
                .write_all(block.get(from..to).unwrap_or_default())
                .await?;
            at = index * BLOCK + to as u64;
        }
        Ok(())
    }
}

fn get(uri: &Uri, start: u64, end: Option<u64>) -> Request<Empty<Bytes>> {
    let end = end.map_or(String::new(), |end| end.to_string());
    let mut request = Request::new(Empty::new());
    *request.uri_mut() = uri.clone();
    if let Ok(range) = format!("bytes={start}-{end}").parse() {
        request.headers_mut().insert(header::RANGE, range);
    }
    request
}

/// A `Content-Range: bytes START-END/LEN` header's start and length.
fn content_range(headers: &header::HeaderMap) -> Option<(u64, u64)> {
    let value = headers.get(header::CONTENT_RANGE)?.to_str().ok()?;
    let (range, len) = value.strip_prefix("bytes ")?.split_once('/')?;
    let start = range.split_once('-')?.0.trim().parse().ok()?;
    Some((start, len.trim().parse().ok()?))
}

/// Where a redirect from `from` to `location` goes: an absolute `http(s)` URL, or a path on the same host.
fn next_location(from: &Uri, location: &str) -> Option<Uri> {
    let next: Uri = location.parse().ok()?;
    if next.scheme().is_some() {
        return matches!(next.scheme_str(), Some("http" | "https")).then_some(next);
    }
    // shortcut: relative paths without a leading '/' aren't resolved; FFmpeg's own redirect handling covered them.
    location.starts_with('/').then_some(())?;
    Uri::builder()
        .scheme(from.scheme()?.clone())
        .authority(from.authority()?.clone())
        .path_and_query(location)
        .build()
        .ok()
}

fn refusal(code: u16) -> Refusal {
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY);
    Refusal {
        code: status.as_u16(),
        reason: status.canonical_reason().unwrap_or("Bad Gateway"),
        extra: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_headers_and_redirects_are_read_strictly() {
        let mut headers = header::HeaderMap::new();
        for (value, expected) in [
            ("bytes 0-0/12611651", Some((0, 12_611_651))),
            ("bytes 65536-12611650/12611651", Some((65_536, 12_611_651))),
            ("bytes */12611651", None),
            ("bytes 0-0/*", None),
            ("items 0-0/5", None),
            ("bytes 0-0", None),
        ] {
            headers.insert(header::CONTENT_RANGE, value.parse().expect("header"));
            assert_eq!(content_range(&headers), expected, "{value}");
        }
        let from: Uri = "https://a.example/v/x.mp4?t=1".parse().expect("uri");
        let next = |l| next_location(&from, l).map(|u| u.to_string());
        assert_eq!(
            next("https://b.example/y.mp4").as_deref(),
            Some("https://b.example/y.mp4")
        );
        assert_eq!(
            next("/z.mp4?s=2").as_deref(),
            Some("https://a.example/z.mp4?s=2")
        );
        assert_eq!(next("file:///etc/passwd"), None);
        assert_eq!(next("ftp://b.example/y.mp4"), None);
        assert_eq!(next("concat:a|b"), None);
        assert_eq!(next("z.mp4"), None);
    }

    #[test]
    fn only_network_files_are_cached() {
        let cached = |url: &str| SourceCache::for_source(&crate::Source::Url(url.into())).is_some();
        assert!(cached("http://127.0.0.1:9/a.mp4"));
        assert!(cached("HTTPS://example.org/a.mkv?x=.m3u8"));
        assert!(!cached("https://example.org/live.m3u8"));
        assert!(!cached("http://example.org/list.M3U?a=1"));
        assert!(!cached("file:///tmp/a.mp4"));
        assert!(SourceCache::for_source(&crate::Source::Path("/tmp/a.mp4".into())).is_none());
    }
}
