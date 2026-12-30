//! The addresses that URLs point at.
//!
//! `http://169.254.169.254/`, `http://2852039166/` and `http://0xa9.0376.43518/`
//! are the same place to whatever fetches them.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::Range;

use memchr::memmem;

/// A URL with an address for a host.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct AddressUrl {
    pub(super) ip: IpAddr,
    /// It can be fetched as a file: `http`, `https`, `ftp`, `ftps`, `file`, `ssh`.
    pub(super) is_file: bool,
    pub(super) at: Range<usize>,
}

/// Longest host that is read: any more is not an address.
const MAX_HOST: usize = 128;

/// The URLs in `text` that name an address, in any notation.
pub(super) fn with_address(text: &[u8]) -> impl Iterator<Item = AddressUrl> + '_ {
    memmem::find_iter(text, b"://").filter_map(|at| {
        let scheme = text[..at]
            .iter()
            .rev()
            .take(10)
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        let scheme = at - scheme..at;
        let start = at + 3;
        let rest = &text[start..text.len().min(start + MAX_HOST)];
        // As browsers do, a backslash is a slash.
        let ends = |b: &u8| b"/\\?#\"'<>(),;".contains(b) || *b <= b' ';
        let end = rest.iter().position(ends).unwrap_or(rest.len());
        let authority = &rest[..end];
        let user = memchr::memrchr(b'@', authority).map_or(0, |at| at + 1);
        let ip = host(&authority[user..])?;
        let is_file = [&b"http"[..], b"https", b"ftp", b"ftps", b"file", b"ssh"]
            .iter()
            .any(|known| text[scheme.clone()].eq_ignore_ascii_case(known));
        Some(AddressUrl {
            ip,
            is_file,
            at: scheme.start..start + end,
        })
    })
}

/// The address a host, perhaps with a port, stands for.
fn host(host: &[u8]) -> Option<IpAddr> {
    let text = std::str::from_utf8(host).ok()?;
    if let Some(inside) = text.strip_prefix('[') {
        let (address, _) = inside.split_once(']')?;
        let address = address
            .split_once('%')
            .map_or(address, |(before, _)| before);
        let ip: Ipv6Addr = address.parse().ok()?;
        return Some(ip.to_canonical());
    }
    let name = text.split_once(':').map_or(text, |(name, _)| name);
    v4(name.strip_suffix('.').unwrap_or(name)).map(IpAddr::V4)
}

/// One to four numbers, decimal, octal or hexadecimal; the last one fills the
/// bytes that are left.
fn v4(name: &str) -> Option<Ipv4Addr> {
    let mut parts = [0u32; 4];
    let mut count = 0;
    for part in name.split('.') {
        *parts.get_mut(count)? = number(part)?;
        count += 1;
    }
    let (last, first) = parts[..count].split_last()?;
    let mut ip = 0u32;
    for (at, part) in first.iter().enumerate() {
        ip |= u32::from(u8::try_from(*part).ok()?) << (24 - 8 * at);
    }
    let room = u32::MAX.checked_shr(8 * first.len() as u32)?;
    (*last <= room).then(|| Ipv4Addr::from(ip | last))
}

fn number(text: &str) -> Option<u32> {
    let (digits, radix) = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(digits) => (digits, 16),
        None if text.len() > 1 && text.starts_with('0') => (&text[1..], 8),
        None => (text, 10),
    };
    // `from_str_radix` takes a sign.
    if !digits.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    if digits.is_empty() && radix == 16 {
        return Some(0);
    }
    u32::from_str_radix(digits, radix).ok()
}

/// Whether a cloud answers its machines there, with their credentials.
pub(super) fn is_metadata(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => matches!(
            ip.octets(),
            // Nearly all of them; AWS containers and pods; Alibaba; Oracle.
            [169, 254, 169, 254]
                | [169, 254, 170, 2 | 23]
                | [100, 100, 100, 200]
                | [192, 0, 0, 192]
        ),
        IpAddr::V6(ip) => matches!(ip.segments(), [0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254 | 0x23]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Vec<String> {
        with_address(text.as_bytes())
            .map(|url| {
                let mark = if url.is_file { "" } else { "!" };
                format!("{mark}{}", url.ip)
            })
            .collect()
    }

    #[test]
    fn an_address_is_found_in_any_notation() {
        for (text, ip) in [
            ("http://1.2.3.4", "1.2.3.4"),
            ("HTTPS://1.2.3.4:8443/x", "1.2.3.4"),
            ("ftp://user:pass@1.2.3.4/x", "1.2.3.4"),
            ("http://example.com@1.2.3.4/", "1.2.3.4"),
            ("http://1.2.3.4./", "1.2.3.4"),
            ("http://1.2.3.4\\@example.com", "1.2.3.4"),
            ("http://2852039166/latest", "169.254.169.254"),
            ("http://0xA9FEA9FE/", "169.254.169.254"),
            ("http://025177524776/", "169.254.169.254"),
            ("http://0251.0376.0251.0376/", "169.254.169.254"),
            ("http://0xa9.0xfe.0xa9.0xfe/", "169.254.169.254"),
            ("http://0251.254.169.254/", "169.254.169.254"),
            ("http://0xa9.0376.43518/", "169.254.169.254"),
            ("http://169.16689662/", "169.254.169.254"),
            ("http://127.1", "127.0.0.1"),
            ("http://0/", "0.0.0.0"),
            ("http://[::1]:80/", "::1"),
            ("http://[::ffff:a9fe:a9fe]/", "169.254.169.254"),
            (
                "http://[0:0:0:0:0:ffff:169.254.169.254]/",
                "169.254.169.254",
            ),
            ("http://[fe80::1%25eth0]/", "fe80::1"),
            ("x=\"http://1.2.3.4\"", "1.2.3.4"),
            ("<a href=http://1.2.3.4>", "1.2.3.4"),
            ("rtsp://10.0.0.7:554/stream", "!10.0.0.7"),
            ("://1.2.3.4", "!1.2.3.4"),
        ] {
            assert_eq!(found(text), [ip], "{text}");
        }
        assert_eq!(
            found("http://1.1.1.1 ftp://2.2.2.2"),
            ["1.1.1.1", "2.2.2.2"]
        );
    }

    #[test]
    fn a_name_is_not_an_address() {
        for text in [
            "",
            "://",
            "http://",
            "http:///etc/passwd",
            "http://example.com/1.2.3.4",
            "http://1.2.3.4.nip.io/",
            "http://1.2.3.4.5/",
            "http://1.2.3.256/",
            "http://256.1.1.1/",
            "http://4294967296/",
            "http://0x1ffffffff/",
            "http://089/",
            "http://+1/",
            "http://-1/",
            "http://1..2/",
            "http://[::1/",
            "http://[nope]/",
            "1.2.3.4",
            "http:/1.2.3.4",
        ] {
            assert_eq!(found(text), [""; 0], "{text}");
        }
    }

    #[test]
    fn the_metadata_of_a_cloud_is_known() {
        for (ip, expected) in [
            ("169.254.169.254", true),
            ("169.254.170.2", true),
            ("fd00:ec2::254", true),
            ("100.100.100.200", true),
            ("169.254.1.1", false),
            ("127.0.0.1", false),
            ("fd00:ec2::1", false),
        ] {
            assert_eq!(is_metadata(ip.parse().unwrap()), expected, "{ip}");
        }
    }
}
