//! A public port whose rules tell one path from another.
//!
//! Such a port takes HTTP requests only, and each of them is asked about, as on
//! a vhost. A port without `paths` is asked about once for each connection, which
//! can then carry anything.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use tokio::io::{copy_bidirectional_with_sizes, AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::time::timeout;

use super::config::{Kind, Mode};
use super::events::Target;
use super::guard::during;
use super::http::{admit, Visit};
use super::{Firewall, Pass};
use crate::prefixed::Prefixed;
use crate::shared::{proxy_buffer_size, NETWORK_TIMEOUT};
use crate::vhost::{head_len, relay_port, send_refusal, VhostConfig};

/// A visitor that was let in, and how it is carried.
pub(crate) enum PortVisit {
    /// Request by request. `refuses`: also what cannot be followed is stopped.
    Http { visit: Arc<Visit>, refuses: bool },
    /// It does not speak HTTP, which `mode: monitor` only takes note of.
    Other(Pass),
}

/// Longest head that is waited for before the first question; the rest of a
/// longer one is read later.
const MAX_FIRST: usize = 16 * 1024;

impl Firewall {
    /// Whether the rules of this port tell its paths apart.
    pub(crate) fn has_paths(&self, port: &str) -> bool {
        let rules = self.rules();
        let policy = rules.of(Kind::Port, port);
        policy.is_some_and(|policy| policy.has_paths())
    }

    /// Ask about who has just come to such a port, once TLS is undone. `None`:
    /// it was refused, and has been told.
    pub(crate) async fn enter_port<S: AsyncRead + AsyncWrite + Unpin>(
        self: &Arc<Self>,
        port: &str,
        peer: SocketAddr,
        proxies: Option<&Arc<VhostConfig>>,
        mut stream: S,
    ) -> Option<(Prefixed<S>, PortVisit)> {
        let target = Target::new(Kind::Port, port);
        let (said, is_request) = first_words(&mut stream).await;
        if !is_request {
            let what = if said.is_empty() { "" } else { "not HTTP" };
            let pass = self.enter(target, peer.ip()).settle(what)?;
            return Some((Prefixed::new(said, stream), PortVisit::Other(pass)));
        }
        let rules = self.rules();
        let policy = rules.of(target.kind, &target.name);
        let refuses = policy.is_none_or(|policy| policy.mode == Mode::Enforce);
        match admit(Some(self), target, peer, proxies, &said) {
            Ok(visit) => {
                let visit = PortVisit::Http {
                    visit: visit?,
                    refuses,
                };
                Some((Prefixed::new(said, stream), visit))
            }
            Err(status) => {
                let _ = send_refusal(stream, status).await;
                None
            }
        }
    }
}

/// Carry a visitor of a public port to its provider. `visit`: the rules of the
/// port tell its paths apart.
pub(crate) async fn carry(
    visitor: &mut (impl AsyncRead + AsyncWrite + Unpin),
    provider: &mut (impl AsyncRead + AsyncWrite + Unpin),
    visit: Option<PortVisit>,
) -> Result<()> {
    match visit {
        // On the heap: connections that do not need it should not be larger.
        Some(visit) => Box::pin(visit.carry(visitor, provider)).await,
        None => {
            let buf = proxy_buffer_size();
            copy_bidirectional_with_sizes(visitor, provider, buf, buf).await?;
            Ok(())
        }
    }
}

impl PortVisit {
    /// Carry the visitor to the provider, for as long as the rules let it.
    async fn carry(
        self,
        mut visitor: impl AsyncRead + AsyncWrite + Unpin,
        mut provider: impl AsyncRead + AsyncWrite + Unpin,
    ) -> Result<()> {
        match self {
            PortVisit::Http { visit, refuses } => {
                let revoked = Some(visit.clone().revoked());
                let relay = relay_port(visitor, provider, visit, refuses);
                during(revoked, relay).await.unwrap_or(Ok(()))
            }
            PortVisit::Other(pass) => {
                let buf = proxy_buffer_size();
                let splice = copy_bidirectional_with_sizes(&mut visitor, &mut provider, buf, buf);
                let ended = during(Some(pass.revoked()), splice).await;
                Ok(ended.transpose().map(drop)?)
            }
        }
    }
}

/// What a visitor says first, to the end of a request head if it is one, and
/// whether it is.
async fn first_words(stream: &mut (impl AsyncRead + Unpin)) -> (Vec<u8>, bool) {
    let mut said = Vec::new();
    let mut is_request = false;
    let read = async {
        let mut chunk = [0; 2048];
        while let Ok(read @ 1..) = stream.read(&mut chunk).await {
            let from = said.len().saturating_sub(3);
            said.extend_from_slice(&chunk[..read]);
            if !may_be_request(&said) {
                break;
            }
            if head_len(&said[from..]).is_some() || said.len() >= MAX_FIRST {
                is_request = true;
                break;
            }
        }
    };
    let _ = timeout(NETWORK_TIMEOUT, read).await;
    (said, is_request)
}

/// Whether this can be the start of a request: a method, then a space.
fn may_be_request(said: &[u8]) -> bool {
    let start = said.iter().position(|b| !matches!(b, b'\r' | b'\n'));
    let line = &said[start.unwrap_or(said.len())..];
    let end = line.iter().position(|b| *b == b' ');
    let method = &line[..end.unwrap_or(line.len())];
    let of_token = |b: &u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b);
    method.len() <= 32 && method.iter().all(of_token) && !(end.is_some() && method.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn what_starts_like_a_request_may_be_one() {
        for text in [
            "",
            "G",
            "GET",
            "GET ",
            "GET /x HTTP/1.1\r\n",
            "\r\nGET / HTTP/1.1",
            "PROPFIND /dav",
            "M-SEARCH * HTTP/1.1",
        ] {
            assert!(may_be_request(text.as_bytes()), "{text:?}");
        }
        for bytes in [
            &b"\x16\x03\x01"[..],
            b" GET /",
            b"\0",
            b"{\"a\":1}",
            b"GET\t/",
            b"\xff\xfe",
            b"ThisMethodIsLongerThanAnyMethodThereIs /",
        ] {
            assert!(!may_be_request(bytes), "{bytes:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_visitor_is_listened_to_until_it_is_clear_what_it_speaks() {
        let head = "GET / HTTP/1.1\r\nHost: a\r\n\r\n";
        let long = format!("GET / HTTP/1.1\r\nX: {}", "a".repeat(MAX_FIRST));
        for (said, is_request, waits) in [
            (head.as_bytes(), true, false),
            (long.as_bytes(), true, false),
            (b"\x16\x03\x01", false, false),
            (b"SSH-2.0-OpenSSH_10.2\r\n", false, false),
            // It may be a method, and nothing follows; or the server is to
            // speak first.
            (b"HELLO", false, true),
            (b"", false, true),
        ] {
            for step in [1, 7, 4096] {
                let (mut visitor, mut port) = tokio::io::duplex(64 * 1024);
                for piece in said.chunks(step) {
                    visitor.write_all(piece).await.unwrap();
                }
                let start = tokio::time::Instant::now();
                let (words, found) = first_words(&mut port).await;
                assert_eq!(found, is_request, "{said:?}");
                assert!(said.starts_with(&words));
                assert_eq!(start.elapsed() >= NETWORK_TIMEOUT, waits, "{said:?}");
                if waits {
                    assert_eq!(words, said, "nothing is lost");
                }
            }
        }
    }
}
