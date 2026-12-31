//! Network sources (G1): how they're opened ([`NetworkOptions`], lumina's: headers, checked TLS, the protocol
//! whitelist) and why one failed ([`Failure`]), so an app can tell a certificate problem (and offer to open anyway)
//! from a network one or a file that isn't media.

use std::io::{Read as _, Write as _};
use std::net::{TcpStream, ToSocketAddrs as _};
use std::sync::Arc;
use std::time::Duration;

pub use lumina_video_core::ffmpeg_media::NetworkOptions;

/// Why a source couldn't be played.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The server's TLS certificate didn't check out (expired, for another name, signed by no one trusted). The
    /// source can be opened again unchecked, if the user says so.
    Certificate,
    /// The server couldn't be reached or refused the request (no connection, a timeout, a 404 or 403).
    Network,
    /// What came isn't media this player reads.
    Format,
    /// Anything else.
    Other,
}

/// Why a source couldn't be played: the kind, and `FFmpeg`'s (or the certificate check's) words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// What kind of failure.
    pub kind: FailureKind,
    /// The details, for the log; for a certificate, what was wrong with it.
    pub message: String,
}

/// The kind of failure an `FFmpeg` open error describes. A certificate failure only shows as an I/O error there:
/// [`certificate_problem`] tells it apart.
#[must_use]
pub fn classify(message: &str) -> FailureKind {
    let m = message.to_ascii_lowercase();
    let network = [
        "server returned",
        "connection refused",
        "connection reset",
        "timed out",
        "timeout",
        "network is unreachable",
        "no route to host",
        "name or service not known",
        "nodename nor servname",
        "failed to resolve",
        "host is down",
        "input/output error",
        "broken pipe",
        "end of file",
    ];
    let format = [
        "invalid data",
        "could not find codec",
        "unsupported",
        "no video",
        "not a video",
        "moov atom not found",
        "decoder not found",
    ];
    if network.iter().any(|n| m.contains(n)) {
        FailureKind::Network
    } else if format.iter().any(|f| m.contains(f)) {
        FailureKind::Format
    } else {
        FailureKind::Other
    }
}

/// How long the certificate check may take, connecting and shaking hands.
const CHECK_TIME: Duration = Duration::from_secs(5);

/// When `url` is `https`, whether its server's certificate fails a check against the web's root certificates (as
/// browsers' would): a TLS handshake only, no request sent (so nothing in the URL, a token in its query say, goes
/// to a server that didn't prove who it is). `Some(why)` for a certificate problem; `None` when the certificate is
/// fine, the URL isn't `https`, or the server can't be reached (that's a network failure). Blocks up to a few
/// seconds: run it off the UI thread.
#[must_use]
pub fn certificate_problem(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = parsed.port_or_known_default()?;
    let address = (host.as_str(), port).to_socket_addrs().ok()?.next()?;
    let mut socket = TcpStream::connect_timeout(&address, CHECK_TIME).ok()?;
    socket.set_read_timeout(Some(CHECK_TIME)).ok()?;
    socket.set_write_timeout(Some(CHECK_TIME)).ok()?;
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    // ring, as lumina's network code: rustls deprecates it for having no post-quantum key exchange, which a
    // handshake that only checks a certificate (and sends nothing) doesn't need.
    #[allow(
        deprecated,
        reason = "a certificate check exchanges no data: post-quantum key exchange isn't needed"
    )]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .ok()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host).ok()?;
    let mut tls = rustls::ClientConnection::new(Arc::new(config), name).ok()?;
    while tls.is_handshaking() {
        match tls.complete_io(&mut socket) {
            Ok(_) => {}
            Err(e) => {
                return match e
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<rustls::Error>())
                {
                    Some(rustls::Error::InvalidCertificate(why)) => Some(certificate_words(why)),
                    _ => None,
                };
            }
        }
    }
    // Shook hands: the certificate is fine. Close politely; nothing else is sent.
    tls.send_close_notify();
    let _ = tls.complete_io(&mut socket);
    let _ = socket.flush();
    let _ = socket.read(&mut [0; 1]);
    None
}

/// A certificate problem in words.
fn certificate_words(why: &rustls::CertificateError) -> String {
    use rustls::CertificateError as E;
    match why {
        E::Expired | E::ExpiredContext { .. } => "the certificate has expired".into(),
        E::NotValidYet | E::NotValidYetContext { .. } => "the certificate isn't valid yet".into(),
        E::NotValidForName | E::NotValidForNameContext { .. } => {
            "the certificate is for another site".into()
        }
        E::UnknownIssuer => "the certificate isn't signed by anyone trusted".into(),
        E::Revoked => "the certificate was revoked".into(),
        other => format!("the certificate didn't check out ({other:?})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_errors_are_told_apart() {
        assert_eq!(
            classify("Failed to open https://h/a.m3u8: Server returned 404 Not Found"),
            FailureKind::Network
        );
        assert_eq!(
            classify("Failed to open http://h/: Connection refused"),
            FailureKind::Network
        );
        assert_eq!(
            classify("Failed to open https://h/: Input/output error"),
            FailureKind::Network
        );
        assert_eq!(
            classify("Failed to open /a.mp4: Invalid data found when processing input"),
            FailureKind::Format
        );
        assert_eq!(classify("something odd"), FailureKind::Other);
    }

    #[test]
    fn only_https_is_checked_and_an_unreachable_server_is_no_certificate_problem() {
        assert_eq!(certificate_problem("http://127.0.0.1:9/a.mp4"), None);
        assert_eq!(certificate_problem("not a url"), None);
        // Nothing listens on the discard port here: a network failure, not a certificate one.
        assert_eq!(certificate_problem("https://127.0.0.1:9/a.mp4"), None);
    }
}
