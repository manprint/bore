//! What a request path may mean to the server behind.
//!
//! `/%61dmin`, `//admin`, `/x/..;/admin` and `/admin%2f` are the same page for
//! some servers and not for others, and the firewall cannot know which one is
//! behind. So a path is read in every way a server might read it, and a request
//! passes only if it passes in all of them.

use std::borrow::Cow;

/// Longest path that is judged.
const MAX_PATH: usize = 8 * 1024;
/// Most readings of one path, and most bytes in all of them together: no honest
/// path comes close, and following a hostile one further only costs time.
const MAX_READINGS: usize = 64;
const MAX_WORK: usize = 64 * 1024;

/// Why a path cannot be judged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unreadable {
    TooLong,
    /// It means too many things, or has an encoding that nobody uses honestly.
    Ambiguous,
}

/// A path as rules are compared with: no letter case, and no difference between
/// `+` and a space, which some servers do not tell apart.
pub(crate) fn folded(path: &str) -> String {
    path.to_lowercase().replace('+', " ")
}

/// Whether `rule` (folded, without the final slash) is `reading` or a folder
/// above it: `/admin` covers `/admin/x`, not `/administrator`.
pub(crate) fn covers(rule: &str, reading: &str) -> bool {
    reading
        .strip_prefix(rule)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Every reading of a request target, folded. Never empty.
pub(crate) fn readings(target: &[u8]) -> Result<Vec<String>, Unreadable> {
    let path = path_of(target)?;
    if path.len() > MAX_PATH {
        return Err(Unreadable::TooLong);
    }
    if path.iter().any(|b| *b <= b' ' || *b == 0x7f) {
        return Err(Unreadable::Ambiguous);
    }
    let mut found = vec![decoded(path, |b| !is_delimiter(b))];
    // Bytes that a server reading latin-1 may end the target at.
    if let Some(at) = path.iter().position(|b| matches!(b, 0x85 | 0xa0)) {
        found.push(decoded(&path[..at], |b| !is_delimiter(b)));
    }
    if found.len() > 1 || !is_plain(&found[0]) {
        close(&mut found)?;
    }
    if found.iter().any(|path| is_disguised(path)) {
        return Err(Unreadable::Ambiguous);
    }
    let mut names: Vec<String> = Vec::with_capacity(found.len());
    for path in &found {
        // An escaped dot that is left is an ordinary one, as in `a%2ehtml`.
        for name in as_text(&decoded(path, |b| b == b'.')).into_iter().flatten() {
            let name = folded(&without_params(&name));
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    Ok(names)
}

/// The path of a request target, in any of the forms of RFC 9112 §3.2.
pub(super) fn path_of(target: &[u8]) -> Result<&[u8], Unreadable> {
    let path = if target.starts_with(b"/") {
        target
    } else if target == b"*" {
        b"/"
    } else {
        let at = memchr::memmem::find(target, b"://").ok_or(Unreadable::Ambiguous)?;
        let rest = &target[at + 3..];
        let end = rest
            .iter()
            .position(|b| b"/?#".contains(b))
            .unwrap_or(rest.len());
        let is_host = |b: &u8| b.is_ascii_alphanumeric() || b"-._:[]".contains(b);
        if !rest[..end].iter().all(is_host) {
            return Err(Unreadable::Ambiguous);
        }
        match &rest[end..] {
            [] | [b'?' | b'#', ..] => b"/",
            path => path,
        }
    };
    let end = memchr::memchr(b'?', path).unwrap_or(path.len());
    Ok(&path[..end])
}

/// Bytes that shape a path: written as `%XX`, some servers still see them as
/// doing so and some do not. Any other escape means the byte itself.
fn is_delimiter(b: u8) -> bool {
    matches!(b, b'/' | b'\\' | b';' | b'?' | b'#' | b'%' | b'.')
}

fn is_separator(b: u8) -> bool {
    matches!(b, b'/' | b'\\')
}

/// Nothing in it can be read in a second way.
fn is_plain(path: &[u8]) -> bool {
    !path.iter().any(|b| b"\\;?#%".contains(b))
        && path
            .split(|&b| b == b'/')
            .skip(1)
            .enumerate()
            .all(|(at, segment)| match segment {
                // The slash a path may end with.
                [] => path.len() == 1 || at > 0 && path.ends_with(b"/") && !path.ends_with(b"//"),
                [b'.' | b' ', ..] | [.., b'.' | b' '] => false,
                _ => true,
            })
        && memchr::memmem::find(path, b"//").is_none()
}

/// One thing a server may do to a path. `None` when it changes nothing.
type Step = fn(&[u8]) -> Option<Vec<u8>>;

const STEPS: [Step; 9] = [
    |path| changed(path, decoded(path, is_separator)),
    |path| changed(path, decoded(path, |b| !is_separator(b))),
    |path| {
        path.contains(&b'\\').then(|| {
            path.iter()
                .map(|&b| if b == b'\\' { b'/' } else { b })
                .collect()
        })
    },
    |path| changed(path, by_segment(path, before_params)),
    merged,
    |path| changed(path, resolved(path)),
    |path| {
        let end = memchr::memchr2(b'?', b'#', path)?;
        Some(path[..end].to_vec())
    },
    |path| changed(path, by_segment(path, trimmed)),
    without_authority,
];

/// Add what every step makes of every reading, until nothing new comes out.
fn close(found: &mut Vec<Vec<u8>>) -> Result<(), Unreadable> {
    let mut work: usize = found.iter().map(Vec::len).sum();
    let mut at = 0;
    while at < found.len() {
        for step in STEPS {
            let Some(next) = step(&found[at]) else {
                continue;
            };
            if !found.contains(&next) {
                work += next.len();
                if found.len() == MAX_READINGS || work > MAX_WORK {
                    return Err(Unreadable::Ambiguous);
                }
                found.push(next);
            }
        }
        at += 1;
    }
    Ok(())
}

fn changed(before: &[u8], after: Vec<u8>) -> Option<Vec<u8>> {
    (before != after).then_some(after)
}

/// Undo, once, the `%XX` of the bytes in `which`.
pub(crate) fn decoded(path: &[u8], which: impl Fn(u8) -> bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len());
    let mut rest = path;
    while let [first, tail @ ..] = rest {
        let escaped = match rest {
            [b'%', high, low, ..] => hex(*high).zip(hex(*low)).map(|(h, l)| h << 4 | l),
            _ => None,
        };
        match escaped.filter(|b| which(*b)) {
            Some(byte) => {
                out.push(byte);
                rest = &rest[3..];
            }
            None => {
                out.push(*first);
                rest = tail;
            }
        }
    }
    out
}

fn hex(digit: u8) -> Option<u8> {
    char::from(digit).to_digit(16).map(|value| value as u8)
}

fn by_segment(path: &[u8], change: fn(&[u8]) -> &[u8]) -> Vec<u8> {
    path.split(|&b| b == b'/')
        .map(change)
        .collect::<Vec<_>>()
        .join(&b'/')
}

/// `admin;a=b` is `admin` with parameters to the Java servers.
fn before_params(segment: &[u8]) -> &[u8] {
    let end = memchr::memchr(b';', segment).unwrap_or(segment.len());
    &segment[..end]
}

/// `admin.` and `admin ` are `admin` to Windows.
fn trimmed(segment: &[u8]) -> &[u8] {
    let is_space = |b: &u8| *b == b' ';
    let start = segment.iter().take_while(|b| is_space(b)).count();
    let segment = &segment[start..];
    let spaces = segment.iter().rev().take_while(|b| is_space(b)).count();
    let segment = &segment[..segment.len() - spaces];
    if matches!(segment, b"." | b"..") {
        return segment;
    }
    let end = segment
        .iter()
        .rposition(|b| !matches!(b, b'.' | b' '))
        .map_or(0, |at| at + 1);
    &segment[..end]
}

fn merged(path: &[u8]) -> Option<Vec<u8>> {
    memchr::memmem::find(path, b"//")?;
    let mut out = path.to_vec();
    out.dedup_by(|b, a| *a == b'/' && *b == b'/');
    Some(out)
}

/// Follow `.` and `..`; the parent of the root is the root.
fn resolved(path: &[u8]) -> Vec<u8> {
    let mut kept: Vec<&[u8]> = Vec::new();
    let mut segments = path.split(|&b| b == b'/').skip(1).peekable();
    while let Some(segment) = segments.next() {
        let is_last = segments.peek().is_none();
        match segment {
            b"." | b".." => {
                if segment == b".." {
                    kept.pop();
                }
                if is_last {
                    kept.push(b"");
                }
            }
            _ => kept.push(segment),
        }
    }
    let mut out = Vec::with_capacity(path.len());
    for segment in kept {
        out.push(b'/');
        out.extend_from_slice(segment);
    }
    if out.is_empty() {
        out.push(b'/');
    }
    out
}

/// `//name/admin` is `/admin` on another host to whoever reads the target as a
/// URL reference: `new URL(req.url, base)`, `parse_url`, `urlparse`.
fn without_authority(path: &[u8]) -> Option<Vec<u8>> {
    let rest = path.strip_prefix(b"//")?;
    let name = rest.iter().position(|b| *b != b'/').unwrap_or(rest.len());
    match memchr::memchr(b'/', &rest[name..]) {
        Some(end) => Some(rest[name + end..].to_vec()),
        None => Some(b"/".to_vec()),
    }
}

/// Encodings that exist only to get past a check: control characters, UTF-8
/// longer than it needs to be (`%c0%af` is a slash to some), `%u002f`.
fn is_disguised(path: &[u8]) -> bool {
    path.iter().any(|b| *b < b' ' || *b == 0x7f)
        || path.windows(2).any(|pair| {
            matches!(
                pair,
                [0xc0 | 0xc1, 0x80..=0xbf] | [0xe0, 0x80..=0x9f] | [0xf0, 0x80..=0x8f]
            )
        })
        || path.windows(6).any(|w| {
            w[0] == b'%'
                && w[1].eq_ignore_ascii_case(&b'u')
                && w[2..].iter().all(u8::is_ascii_hexdigit)
        })
}

/// The characters of a path. Bytes that are not UTF-8 are latin-1 to some
/// servers and nothing at all to others.
fn as_text(path: &[u8]) -> [Option<Cow<'_, str>>; 2] {
    match std::str::from_utf8(path) {
        Ok(text) => [Some(text.into()), None],
        Err(_) => {
            let latin: String = path.iter().map(|&b| char::from(b)).collect();
            let valid = String::from_utf8_lossy(path).replace('\u{fffd}', "");
            [Some(latin.into()), Some(valid.into())]
        }
    }
}

/// A `;` that is left is one a server may keep: the segment is still the one a
/// rule names.
fn without_params(path: &str) -> Cow<'_, str> {
    if !path.contains(';') {
        return path.into();
    }
    let segments = path.split('/').map(|s| s.split(';').next().unwrap_or(s));
    segments.collect::<Vec<_>>().join("/").into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(target: &str) -> Vec<String> {
        readings(target.as_bytes()).unwrap_or_else(|err| panic!("{target}: {err:?}"))
    }

    /// Whether a rule on `rule` is applied to this target.
    fn meets(rule: &str, target: &[u8]) -> bool {
        match readings(target) {
            Ok(readings) => readings.iter().any(|reading| covers(rule, reading)),
            // Refused outright.
            Err(_) => true,
        }
    }

    #[test]
    fn a_rule_covers_its_path_and_what_is_under_it() {
        for (rule, path, expected) in [
            ("/admin", "/admin", true),
            ("/admin", "/admin/", true),
            ("/admin", "/admin/users", true),
            ("/admin", "/administrator", false),
            ("/admin", "/admin.php", false),
            ("/admin", "/adm", false),
            ("/admin", "/", false),
            ("/admin", "/x/admin", false),
            ("/a/b", "/a/b/c", true),
            ("/a/b", "/a/bc", false),
            ("/a/b", "/a", false),
            ("", "/", true),
            ("", "/anything", true),
        ] {
            assert_eq!(covers(rule, path), expected, "{rule} {path}");
        }
    }

    #[test]
    fn an_ordinary_path_has_one_reading() {
        for (target, reading) in [
            ("/", "/"),
            ("/index.html", "/index.html"),
            ("/a/b/c/", "/a/b/c/"),
            ("/A/B.PHP?x=/../y;%00#z", "/a/b.php"),
            ("/api/v1/items/42?q=a//b", "/api/v1/items/42"),
            ("/a%20b/%C3%A0%7E", "/a b/à~"),
            ("/citt%c3%a0", "/città"),
            ("/c++/x", "/c  /x"),
            ("/c%2B%2B/x", "/c  /x"),
            (
                "/@scope/pkg@1.0.0:latest,a=b&c",
                "/@scope/pkg@1.0.0:latest,a=b&c",
            ),
            ("/a..b/c.d", "/a..b/c.d"),
            ("/a%2Eb", "/a.b"),
            ("/100%", "/100%"),
            ("*", "/"),
            ("http://app.b.test", "/"),
            ("http://app.b.test?x", "/"),
            ("https://app.b.test:443/Admin?x", "/admin"),
            ("http://[::1]:80/a", "/a"),
        ] {
            let found = all(target);
            // A bare `%` cannot be told from a plain path without looking.
            assert_eq!(found, [reading], "{target}");
        }
    }

    /// Every way to write `/admin` that some server accepts.
    #[test]
    fn a_disguised_path_meets_the_rule() {
        for target in [
            "/admin",
            "/ADMIN",
            "/AdMiN/x",
            // Escapes, once and more.
            "/%61dmin",
            "/%61%64%6d%69%6e",
            "/%61%64%6D%69%6E/",
            "/%2561dmin",
            "/%252561dmin",
            "/%25%36%31dmin",
            "/%%36%31dmin",
            // Slashes.
            "//admin",
            "///admin//x",
            "/.//admin",
            "/%2Fadmin",
            "/admin%2Fusers",
            "/admin%252fusers",
            "/\\admin",
            "/x\\..\\admin",
            "/%5cadmin",
            "/admin%5cusers",
            "/admin\\",
            // Folders.
            "/./admin",
            "/x/../admin",
            "/x/y/../../admin",
            "/x/%2e%2e/admin",
            "/x/%2E./admin",
            "/x%2f..%2fadmin",
            "/x/%252e%252e/admin",
            "/x%252f..%252fadmin",
            "/../../admin",
            "/x//../admin",
            "/x/..//admin",
            "/admin/.",
            "/admin/x/..",
            "/admin/./x",
            // Parameters.
            "/admin;x=1",
            "/admin;jsessionid=1/x",
            "/;/admin",
            "/;x/admin",
            "/x/..;/admin",
            "/x/..;a=b/admin",
            "/x/%2e%2e;/admin",
            "/x/..%3b/admin",
            "/x/..%253b/admin",
            "/admin%3bx",
            // A second end of the path.
            "/admin%3fx",
            "/admin%23x",
            "/admin#x",
            "/admin%253fx",
            "/admin?x",
            // What Windows and others trim.
            "/admin.",
            "/admin...",
            "/admin%20",
            "/admin%20.",
            "/%20admin",
            "/admin./x",
            "/x/..%20/admin",
            // The name of another host.
            "//x/admin",
            "///x/admin",
            "//x:80/admin/y",
            "/\\x/admin",
            "/%2Fx/admin",
            "http://app.b.test/admin",
            "http://app.b.test//x/admin",
            // Bytes that are not text.
            "/adm%FFin",
            "/admin%A0/../../admin",
            // Encodings nobody uses honestly.
            "/admin%00",
            "/admin%0a",
            "/admin%09",
            "/admin%2500",
            "/x%c0%af..%c0%afadmin",
            "/%c1%a1dmin",
            "/%e0%81%a1dmin",
            "/%u0061dmin",
            "/x/%uff0e%uff0e/admin",
            "/%25u0061dmin",
        ] {
            assert!(meets("/admin", target.as_bytes()), "{target}");
        }
        for raw in [
            &b"/admin\xa0x"[..],
            b"/admin\x85x",
            b"/admin x",
            b"/admin\tx",
            b"/admin\x00",
            b"/admin\x7f",
        ] {
            assert!(meets("/admin", raw), "{raw:?}");
        }
    }

    #[test]
    fn a_path_that_only_looks_similar_does_not_meet_the_rule() {
        for target in [
            "/administrator",
            "/admin.html",
            "/admin-panel",
            "/x/admin",
            "/x%2Fadmin",
            "/x/..a/admin",
            "/x/.../admin",
            "/xadmin",
            "/a/d/m/i/n",
            "/?/admin",
            "/x?y=/../admin",
            "/x/%2e%2e%2e/admin",
            "/x;/admin",
            "/x/admin/../admin",
        ] {
            assert!(!meets("/admin", target.as_bytes()), "{target}");
        }
    }

    /// An exception of the form "/webhook is open to all" holds only when every
    /// reading is inside it.
    #[test]
    fn an_exception_is_not_a_way_around_the_rest() {
        let inside = |target: &str| {
            readings(target.as_bytes())
                .is_ok_and(|found| found.iter().all(|reading| covers("/webhook", reading)))
        };
        for honest in [
            "/webhook",
            "/webhook/",
            "/Webhook/stripe?id=1",
            "/webhook/a%2Fb",
            "/webhook/a%252Fb",
            "/webhook/100%25",
            "/webhook/caff%C3%A8",
            "/webhook/caff%E8",
            "/webhook/a;b=c/d",
            "/webhook;jsessionid=9F/x",
            "/webhook/a//b",
            "/webhook/a/../b",
            "/webhook/file.",
            "/webhook/a#b",
        ] {
            assert!(
                inside(honest),
                "{honest}: {:?}",
                readings(honest.as_bytes())
            );
        }
        for hostile in [
            "/webhook/../admin",
            "/webhook/%2e%2e/admin",
            "/webhook/..%2fadmin",
            "/webhook/..%252fadmin",
            "/webhook/..;/admin",
            "/webhook/..\\admin",
            "/webhook\\..\\admin",
            "/webhook/..%5cadmin",
            "/webhook/.%2e/admin",
            "/webhook/..%20/admin",
            "/webhook/..%00/admin",
            "/webhook/%c0%ae%c0%ae/admin",
            "//webhook/admin",
            "/webhooks",
            "/webhook/%25%32%65%25%32%65/admin",
        ] {
            assert!(!inside(hostile), "{hostile}");
        }
    }

    #[test]
    fn what_cannot_be_judged_is_refused() {
        let long = format!("/{}", "a".repeat(MAX_PATH));
        assert_eq!(readings(long.as_bytes()), Err(Unreadable::TooLong));
        assert!(readings(&long.as_bytes()[..MAX_PATH]).is_ok());
        // The query is not part of it.
        let query = format!("/a?{}", "a".repeat(3 * MAX_PATH));
        assert_eq!(all(&query), ["/a"]);
        for target in [
            "",
            "admin",
            "?x",
            "app.b.test:443",
            "http:/admin",
            "http://x\\@y/admin",
            "http://user@app.b.test/admin",
            "/a%00",
            "/a%0d%0ab",
            "/%C0%AF",
            "/%u0041",
        ] {
            assert_eq!(
                readings(target.as_bytes()),
                Err(Unreadable::Ambiguous),
                "{target}"
            );
        }
        // Encoded over and over.
        let mut nested = "/%61".to_string();
        for _ in 0..MAX_READINGS {
            nested = nested.replace('%', "%25");
        }
        assert_eq!(readings(nested.as_bytes()), Err(Unreadable::Ambiguous));
    }

    /// A long path that means many things is given up before it costs time.
    #[test]
    fn a_hostile_path_has_a_bounded_cost() {
        for unit in ["/..;", "%252f..", "/%5c.%3b", "//.", "%25%32%35", "/a;\\"] {
            let target = format!("/{}", unit.repeat(MAX_PATH / unit.len() - 1));
            let start = std::time::Instant::now();
            let _ = readings(target.as_bytes());
            let took = start.elapsed();
            assert!(took.as_millis() < 500, "{unit}: {took:?}");
        }
    }

    // ─── How real servers read a path ────────────────────────────────────────

    fn percent(path: &str) -> String {
        String::from_utf8_lossy(&decoded(path.as_bytes(), |_| true)).into_owned()
    }

    /// RFC 3986 §5.2.4, written from its text and not from [`resolved`].
    fn remove_dot_segments(path: &str) -> String {
        let (mut input, mut output) = (path.to_string(), String::new());
        while !input.is_empty() {
            if input.starts_with("/./") {
                input.replace_range(..2, "");
            } else if input == "/." {
                input = "/".into();
            } else if input.starts_with("/../") || input == "/.." {
                input = format!("/{}", input.get(4..).unwrap_or(""));
                output.truncate(output.rfind('/').unwrap_or(0));
            } else {
                let end = input[1..].find('/').map_or(input.len(), |at| at + 1);
                output.push_str(&input[..end]);
                input.replace_range(..end, "");
            }
        }
        output
    }

    fn merge_slashes(path: &str) -> String {
        let mut path = path.to_string();
        while path.contains("//") {
            path = path.replace("//", "/");
        }
        path
    }

    /// Each server as a function from the target it receives to the path it
    /// serves.
    #[allow(clippy::type_complexity)]
    fn servers() -> Vec<(&'static str, fn(&str) -> String)> {
        vec![
            ("nothing done", |path| path.into()),
            ("nginx", |path| {
                remove_dot_segments(&merge_slashes(&percent(path)))
            }),
            ("nginx without merge_slashes", |path| {
                remove_dot_segments(&percent(path))
            }),
            ("Go ServeMux", |path| {
                remove_dot_segments(&merge_slashes(&percent(path)))
            }),
            ("Tomcat", |path| {
                let bare: Vec<_> = path
                    .split('/')
                    .map(|s| s.split(';').next().unwrap())
                    .collect();
                remove_dot_segments(&merge_slashes(&percent(&bare.join("/"))))
            }),
            ("Jetty", |path| {
                let bare: Vec<_> = path
                    .split('/')
                    .map(|s| s.split(';').next().unwrap())
                    .collect();
                percent(&remove_dot_segments(&bare.join("/")))
            }),
            ("IIS", |path| {
                let path = percent(path).replace('\\', "/");
                let path = remove_dot_segments(&merge_slashes(&path));
                let trimmed: Vec<_> = path
                    .split('/')
                    .map(|s| s.trim_end_matches(['.', ' ']))
                    .collect();
                merge_slashes(&trimmed.join("/"))
            }),
            ("Node, new URL()", |path| {
                let path = path.replace('\\', "/");
                let path = path.split('#').next().unwrap();
                let path = match path.strip_prefix("//") {
                    Some(rest) => {
                        let rest = rest.trim_start_matches('/');
                        rest.find('/').map_or("/", |at| &rest[at..]).to_string()
                    }
                    None => path.to_string(),
                };
                percent(&remove_dot_segments(
                    &path.replace("%2e", ".").replace("%2E", "."),
                ))
            }),
            ("PHP, urldecode(parse_url())", |path| {
                let path = match path.strip_prefix("//") {
                    Some(rest) => rest.find('/').map_or("/", |at| &rest[at..]),
                    None => path,
                };
                percent(path).replace('+', " ")
            }),
            ("a proxy that decodes, then nginx", |path| {
                remove_dot_segments(&merge_slashes(&percent(&percent(path))))
            }),
            ("a proxy that resolves, then Tomcat", |path| {
                let path = remove_dot_segments(&percent(path));
                let bare: Vec<_> = path
                    .split('/')
                    .map(|s| s.split(';').next().unwrap())
                    .collect();
                remove_dot_segments(&percent(&bare.join("/")))
            }),
            ("decoded, then split again at ? and #", |path| {
                let path = percent(path);
                path.split(['?', '#']).next().unwrap().to_string()
            }),
        ]
    }

    /// Whatever the server behind makes of a path, the firewall has judged that
    /// path too.
    #[test]
    fn no_server_reads_a_path_the_firewall_did_not() {
        const PIECES: &[&str] = &[
            "/",
            "/",
            "//",
            "\\",
            "admin",
            "ADMIN",
            "%61dmin",
            "%2561dmin",
            "x",
            "webhook",
            ".",
            "..",
            "%2e",
            "%2E%2e",
            "%252e",
            ";",
            ";a=b",
            "%3b",
            "%253B",
            "%2f",
            "%2F",
            "%252f",
            "%5c",
            "%255c",
            " ",
            "%20",
            "+",
            "%23",
            "%3f",
            "#",
            "%25",
            "%",
            "%zz",
            "%C3%A0",
            "à",
            "..;",
            "/../",
            "/./",
            "/..;/",
            "...",
            "%2e.",
        ];
        let mut random = fastrand::Rng::with_seed(0xadd);
        let servers = servers();
        let (mut judged, mut refused) = (0, 0);
        for _ in 0..20_000 {
            let mut target = String::from("/");
            for _ in 0..random.usize(1..9) {
                target.push_str(PIECES[random.usize(..PIECES.len())]);
            }
            let Ok(found) = readings(target.as_bytes()) else {
                refused += 1;
                continue;
            };
            judged += 1;
            for (name, server) in &servers {
                let served = server(&target).to_lowercase().replace('+', " ");
                for rule in ["/admin", "/webhook", "/x", "/x/admin", "/à"] {
                    // A rule on what is served must have been applied...
                    if covers(rule, &served) {
                        assert!(
                            found.iter().any(|reading| covers(rule, reading)),
                            "{name} serves {served:?} for {target:?}, read as {found:?}"
                        );
                    }
                    // ...and an exception that does not cover it, not granted.
                    if !covers(rule, &without_params(&served)) && !served.contains('%') {
                        assert!(
                            found.iter().any(|reading| !covers(rule, reading)),
                            "{name} serves {served:?} for {target:?}, read as {found:?}"
                        );
                    }
                }
            }
        }
        assert!(judged > 5 * refused, "{judged} judged, {refused} refused");
    }

    /// The set of readings is closed: a chain of servers, each doing any of the
    /// known steps in any order, arrives at none that is missing.
    #[test]
    fn any_order_of_the_steps_ends_in_a_known_reading() {
        const BYTES: &[u8] = b"//..;;%%25fF5cC3eEbBaA\\ #?+x";
        let mut random = fastrand::Rng::with_seed(0x57e9);
        for _ in 0..40_000 {
            let mut target = b"/".to_vec();
            for _ in 0..random.usize(..14) {
                target.push(BYTES[random.usize(..BYTES.len())]);
            }
            target.retain(|b| !matches!(b, b' ' | b'?'));
            let Ok(found) = readings(&target) else {
                continue;
            };
            let mut path = decoded(&target, |b| !is_delimiter(b));
            for _ in 0..12 {
                if let Some(next) = STEPS[random.usize(..STEPS.len())](&path) {
                    path = next;
                }
            }
            for text in as_text(&decoded(&path, |b| b == b'.'))
                .into_iter()
                .flatten()
            {
                let name = folded(&without_params(&text));
                assert!(
                    found.contains(&name),
                    "{:?}: {name:?} is not in {found:?}",
                    String::from_utf8_lossy(&target)
                );
            }
        }
    }

    /// The shortcut for ordinary paths gives what the long way gives.
    #[test]
    fn a_plain_path_is_one_that_no_step_changes() {
        const BYTES: &[u8] = b"//..  ;%5\\#ab+";
        let mut random = fastrand::Rng::with_seed(0x91a1);
        let mut plain = 0;
        for _ in 0..200_000 {
            let mut path = b"/".to_vec();
            for _ in 0..random.usize(..7) {
                path.push(BYTES[random.usize(..BYTES.len())]);
            }
            if is_plain(&path) {
                plain += 1;
                for step in STEPS {
                    assert_eq!(step(&path), None, "{:?}", String::from_utf8_lossy(&path));
                }
            }
        }
        assert!(plain > 1000, "{plain}");
    }
}
