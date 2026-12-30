//! One HTTP connection, asked about request by request: a proxy in front of
//! bore carries many visitors on the same one, and rules may change meanwhile.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::config::{Kind, Mode};
use super::events::{printable, Outcome, Target};
use super::guard::Guarded;
use super::policy::{Policy, Refusal};
use super::store::Ruleset;
use super::Firewall;
use crate::http_framing::request_line;
use crate::http_requests::header_lines;
use crate::mux::Transport;
use crate::vhost::{head_len, VhostConfig};

/// An HTTP connection to one component.
pub(crate) struct Visit {
    firewall: Arc<Firewall>,
    target: Target,
    peer: IpAddr,
    /// Says which peers are proxies, to be believed about who the visitor is.
    proxies: Option<Arc<VhostConfig>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The last request that was let in: asked about again when rules change.
    last: Option<Asked>,
    /// It has been judged before its time, and is about to come by again.
    ahead: bool,
}

struct Asked {
    ip: IpAddr,
    method: Box<[u8]>,
    target: Box<[u8]>,
}

impl Asked {
    /// As shown to the operator: without the query, which may hold secrets.
    fn shown(&self) -> String {
        let end = memchr::memchr(b'?', &self.target).unwrap_or(self.target.len());
        let mut text = printable(&self.method);
        text.push(' ');
        text.push_str(&printable(&self.target[..end]));
        text
    }
}

/// Ask about an HTTP connection whose `head` has just been read, when there is a
/// firewall. The error is the status line of the answer.
pub(crate) fn admit(
    firewall: Option<&Arc<Firewall>>,
    target: Target,
    peer: SocketAddr,
    proxies: Option<&Arc<VhostConfig>>,
    head: &[u8],
) -> Result<Option<Arc<Visit>>, &'static str> {
    let Some(firewall) = firewall else {
        return Ok(None);
    };
    let is_vhost = target.kind == Kind::Vhost;
    let visit = Visit {
        firewall: firewall.clone(),
        target,
        peer: peer.ip(),
        proxies: proxies.cloned(),
        state: Mutex::default(),
    };
    if head_len(head).is_some() {
        visit.request(head)?;
        // The gate of a vhost sees this request again.
        visit.state().ahead = is_vhost;
    } else if !is_vhost && visit.has_rules() {
        // The part that is missing may say who the visitor is.
        return Err(status_line(431));
    }
    Ok(Some(Arc::new(visit)))
}

impl Visit {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn has_rules(&self) -> bool {
        let rules = self.firewall.rules();
        rules.of(self.target.kind, &self.target.name).is_some()
    }

    /// Judge a complete request head. The error is the status line of the
    /// answer.
    pub(crate) fn request(&self, head: &[u8]) -> Result<(), &'static str> {
        if std::mem::take(&mut self.state().ahead) {
            return Ok(());
        }
        let (method, target) = request_line(head)
            .map(|line| (line.method, line.target))
            .unwrap_or_default();
        let asked = Asked {
            ip: self.visitor(head),
            method: method.into(),
            target: target.into(),
        };
        let rules = self.firewall.rules();
        if let Some(policy) = rules.of(self.target.kind, &self.target.name) {
            self.judge(policy, &rules, &asked)?;
        }
        self.state().last = Some(asked);
        Ok(())
    }

    fn judge(&self, policy: &Policy, rules: &Ruleset, asked: &Asked) -> Result<(), &'static str> {
        let source = rules.source(asked.ip);
        let Some(refusal) = policy.judge(&source, &asked.target) else {
            return Ok(());
        };
        let rule = refusal.rule;
        let (outcome, verdict) = match policy.mode {
            Mode::Enforce => (Outcome::Blocked, Err(status_line(refusal.status))),
            Mode::Monitor => (Outcome::WouldBlock, Ok(())),
        };
        tracing::debug!(ip = %source.ip, target = ?self.target, %rule, ?outcome, "firewall");
        self.firewall
            .record(&self.target, &source, &asked.shown(), rule, outcome);
        verdict
    }

    /// The stream of this visitor, for whoever takes it over.
    pub(crate) fn guard(self: Arc<Self>, stream: impl Transport) -> Box<dyn Transport> {
        Box::new(Guarded::new(stream, self.revoked()))
    }

    /// Resolves when the rules no longer allow the last request, which may still
    /// be going on: a download, a WebSocket.
    pub(crate) async fn revoked(self: Arc<Self>) {
        let mut rules = self.firewall.rules.subscribe();
        loop {
            let now = rules.borrow_and_update().clone();
            if self.is_revoked(&now) {
                return;
            }
            if rules.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    fn is_revoked(&self, rules: &Ruleset) -> bool {
        let state = self.state();
        let (Some(asked), Some(policy)) =
            (&state.last, rules.of(self.target.kind, &self.target.name))
        else {
            return false;
        };
        let source = rules.source(asked.ip);
        if policy.mode == Mode::Monitor {
            return false;
        }
        let Some(Refusal { rule, .. }) = policy.judge(&source, &asked.target) else {
            return false;
        };
        self.firewall
            .record(&self.target, &source, &asked.shown(), rule, Outcome::Closed);
        true
    }

    /// The address of who sent this request: the peer, or whom a trusted proxy
    /// names.
    fn visitor(&self, head: &[u8]) -> IpAddr {
        match &self.proxies {
            Some(config) if config.trusts(self.peer) => {
                named_by_proxies(self.peer, head, |ip| config.trusts(ip))
            }
            _ => self.peer,
        }
    }
}

/// The status line of an answer.
fn status_line(code: u16) -> &'static str {
    match code {
        400 => "400 Bad Request",
        404 => "404 Not Found",
        414 => "414 URI Too Long",
        431 => "431 Request Header Fields Too Large",
        _ => "403 Forbidden",
    }
}

/// Read `X-Forwarded-For` from its end, where the nearest proxy wrote, back to
/// the first address that is not a trusted proxy. What is before that was said
/// by whoever it is about.
fn named_by_proxies(peer: IpAddr, head: &[u8], is_proxy: impl Fn(IpAddr) -> bool) -> IpAddr {
    let values: Vec<&[u8]> = header_lines(head)
        // Not `X_Forwarded_For`, which a visitor can get past some proxies.
        .filter(|(name, _)| name.eq_ignore_ascii_case(b"X-Forwarded-For"))
        .filter_map(|(_, value)| value)
        .collect();
    let mut nearest = peer;
    for entry in values
        .iter()
        .flat_map(|value| value.split(|b| *b == b','))
        .rev()
    {
        let Some(ip) = forwarded_ip(entry.trim_ascii()) else {
            break;
        };
        nearest = ip;
        if !is_proxy(ip) {
            break;
        }
    }
    nearest
}

/// An address, with the port that some proxies add.
fn forwarded_ip(entry: &[u8]) -> Option<IpAddr> {
    let text = std::str::from_utf8(entry).ok()?;
    let bare = text.strip_prefix('[').and_then(|t| t.strip_suffix(']'));
    let ip: IpAddr = bare
        .unwrap_or(text)
        .parse()
        .or_else(|_| text.parse::<SocketAddr>().map(|address| address.ip()))
        .ok()?;
    Some(ip.to_canonical())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn the_visitor_is_the_last_one_no_trusted_proxy_vouches_for() {
        let is_proxy = |ip: IpAddr| matches!(ip, IpAddr::V4(v4) if v4.octets()[0] == 10);
        let named = |headers: &str| {
            let head = format!("GET / HTTP/1.1\r\nHost: a\r\n{headers}\r\n");
            named_by_proxies(ip("10.0.0.1"), head.as_bytes(), is_proxy).to_string()
        };
        for (headers, visitor) in [
            ("", "10.0.0.1"),
            ("X-Forwarded-For: 1.2.3.4\r\n", "1.2.3.4"),
            ("x-forwarded-for:1.2.3.4\r\n", "1.2.3.4"),
            // What the visitor wrote itself comes before, and does not count.
            ("X-Forwarded-For: 9.9.9.9, 1.2.3.4\r\n", "1.2.3.4"),
            ("X-Forwarded-For: 10.0.0.9, 1.2.3.4\r\n", "1.2.3.4"),
            ("X-Forwarded-For: junk, 1.2.3.4\r\n", "1.2.3.4"),
            // Two proxies in a row.
            ("X-Forwarded-For: 9.9.9.9, 1.2.3.4, 10.0.0.2\r\n", "1.2.3.4"),
            (
                "X-Forwarded-For: 9.9.9.9, 1.2.3.4\r\nX-Forwarded-For: 10.0.0.2\r\n",
                "1.2.3.4",
            ),
            // Not the header of a proxy, wherever it is.
            ("X_Forwarded_For: 1.2.3.4\r\n", "10.0.0.1"),
            (
                "X-Forwarded-For: 1.2.3.4\r\nX_Forwarded_For: 9.9.9.9\r\n",
                "1.2.3.4",
            ),
            ("X-Forwarded-For : 1.2.3.4\r\n", "10.0.0.1"),
            // Ports and IPv6.
            ("X-Forwarded-For: 1.2.3.4:5678\r\n", "1.2.3.4"),
            ("X-Forwarded-For: 2001:db8::1\r\n", "2001:db8::1"),
            ("X-Forwarded-For: [2001:db8::1]\r\n", "2001:db8::1"),
            ("X-Forwarded-For: [2001:db8::1]:443\r\n", "2001:db8::1"),
            ("X-Forwarded-For: ::ffff:1.2.3.4\r\n", "1.2.3.4"),
            // Someone inside, behind the proxies alone.
            ("X-Forwarded-For: 10.0.0.7\r\n", "10.0.0.7"),
            // A proxy that does not say: as far as is known.
            ("X-Forwarded-For: unknown\r\n", "10.0.0.1"),
            ("X-Forwarded-For: 1.2.3.4, unknown\r\n", "10.0.0.1"),
            (
                "X-Forwarded-For: 1.2.3.4, unknown, 10.0.0.3\r\n",
                "10.0.0.3",
            ),
            ("X-Forwarded-For: \r\n", "10.0.0.1"),
            ("X-Forwarded-For: 1.2.3.4,\r\n", "10.0.0.1"),
            // Other headers are not looked at.
            (
                "X-Real-IP: 1.2.3.4\r\nForwarded: for=1.2.3.4\r\n",
                "10.0.0.1",
            ),
        ] {
            assert_eq!(named(headers), visitor, "{headers:?}");
        }
    }
}
