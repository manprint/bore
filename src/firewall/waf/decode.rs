//! What a text may say by the time an application uses it.
//!
//! `%3Cscript%3E`, `&lt;script&gt;` and `\u003cscript>` are the same markup to
//! some backend. The patterns are looked for in a text as it came, and again in
//! what is left once each layer is undone.
//!
//! Every function here is linear, never fails, and gives `None` when there was
//! nothing to undo.

use memchr::{memchr, memchr2, memchr3, memmem};

/// How many times `%25` may hide another `%`: a proxy, a server and an
/// application may each undo one.
const ROUNDS: usize = 3;

/// Undo `%XX` and `%uXXXX`, and write in ASCII what some servers read as such:
/// `%c0%ae` is a dot to them, `＜` a `<`. In a `form`, `+` is a space.
pub(super) fn url(text: &[u8], form: bool) -> Option<Vec<u8>> {
    let mut out = None;
    for round in 0..ROUNDS {
        // Only for whoever reads the original.
        let plus = form && round == 0;
        let next = percent(out.as_deref().unwrap_or(text), plus);
        if next.is_none() {
            break;
        }
        out = next;
    }
    plain(out.as_deref().unwrap_or(text)).or(out)
}

fn percent(text: &[u8], plus: bool) -> Option<Vec<u8>> {
    let next = |text: &[u8]| {
        if plus {
            memchr2(b'%', b'+', text)
        } else {
            memchr(b'%', text)
        }
    };
    let mut at = next(text)?;
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    loop {
        out.extend_from_slice(&rest[..at]);
        rest = &rest[at..];
        let used = match rest {
            [b'+', ..] => {
                out.push(b' ');
                1
            }
            [b'%', b'u' | b'U', digits @ ..] if hex(digits, 4).is_some() => {
                push(hex(digits, 4).unwrap_or(0), &mut out);
                6
            }
            [b'%', digits @ ..] if hex(digits, 2).is_some() => {
                out.push(hex(digits, 2).unwrap_or(0) as u8);
                3
            }
            _ => 0,
        };
        changed |= used > 0;
        if used == 0 {
            out.push(rest[0]);
        }
        rest = &rest[used.max(1)..];
        match next(rest) {
            Some(found) => at = found,
            None => break,
        }
    }
    out.extend_from_slice(rest);
    changed.then_some(out)
}

/// The number that the first `count` characters write in hexadecimal.
fn hex(digits: &[u8], count: usize) -> Option<u32> {
    digits.get(..count)?.iter().try_fold(0, |value, digit| {
        Some(value << 4 | char::from(*digit).to_digit(16)?)
    })
}

/// Add a character by its number.
fn push(code: u32, out: &mut Vec<u8>) {
    // Half of a surrogate pair, or no character at all: nothing to look for.
    let character = char::from_u32(code).unwrap_or('?');
    out.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
}

/// Overlong UTF-8 and fullwidth forms.
fn plain(text: &[u8]) -> Option<Vec<u8>> {
    let next = |text: &[u8]| {
        let lead = |b: &u8| matches!(b, 0xc0 | 0xc1 | 0xe0 | 0xef | 0xf0);
        text.iter().position(lead)
    };
    let mut at = next(text)?;
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    loop {
        out.extend_from_slice(&rest[..at]);
        rest = &rest[at..];
        let (byte, used) = match *rest {
            [high @ (0xc0 | 0xc1), low @ 0x80..=0xbf, ..]
            | [0xe0, high @ (0x80 | 0x81), low @ 0x80..=0xbf, ..]
            | [0xf0, 0x80, high @ (0x80 | 0x81), low @ 0x80..=0xbf, ..] => {
                let used = match rest[0] {
                    0xe0 => 3,
                    0xf0 => 4,
                    _ => 2,
                };
                ((high & 1) << 6 | low & 0x3f, used)
            }
            // U+FF01 to U+FF5E are `!` to `~`, in the same order.
            [0xef, 0xbc, low @ 0x81..=0xbf, ..] => (low - 0x60, 3),
            [0xef, 0xbd, low @ 0x80..=0x9e, ..] => (low - 0x20, 3),
            _ => (rest[0], 1),
        };
        changed |= used > 1;
        out.push(byte);
        rest = &rest[used..];
        match next(rest) {
            Some(found) => at = found,
            None => break,
        }
    }
    out.extend_from_slice(rest);
    changed.then_some(out)
}

/// Undo HTML entities, then the escapes of JavaScript strings, and leave out
/// NUL bytes, which browsers skip.
pub(super) fn markup(text: &[u8]) -> Option<Vec<u8>> {
    let first = entities(text);
    let second = escapes(first.as_deref().unwrap_or(text));
    let mut out = second.or(first);
    if memchr(0, out.as_deref().unwrap_or(text)).is_some() {
        let out = out.get_or_insert_with(|| text.to_vec());
        out.retain(|byte| *byte != 0);
    }
    out
}

/// The named entities that stand for something a pattern has. The first ones
/// are read without the semicolon too.
const ENTITIES: [(&str, u8); 33] = [
    ("lt", b'<'),
    ("gt", b'>'),
    ("quot", b'"'),
    ("amp", b'&'),
    ("nbsp", b' '),
    ("apos", b'\''),
    ("tab", b'\t'),
    ("newline", b'\n'),
    ("colon", b':'),
    ("semi", b';'),
    ("lpar", b'('),
    ("rpar", b')'),
    ("lsqb", b'['),
    ("lbrack", b'['),
    ("rsqb", b']'),
    ("rbrack", b']'),
    ("lcub", b'{'),
    ("lbrace", b'{'),
    ("rcub", b'}'),
    ("rbrace", b'}'),
    ("sol", b'/'),
    ("bsol", b'\\'),
    ("equals", b'='),
    ("grave", b'`'),
    ("dollar", b'$'),
    ("period", b'.'),
    ("comma", b','),
    ("excl", b'!'),
    ("quest", b'?'),
    ("num", b'#'),
    ("percnt", b'%'),
    ("commat", b'@'),
    ("lowbar", b'_'),
];
const WITHOUT_SEMICOLON: usize = 5;

/// The letters that these names start with, one bit each: a text full of `&`
/// must not cost a comparison with all of them.
const INITIALS: u32 = {
    let (mut bits, mut at) = (0, 0);
    while at < ENTITIES.len() {
        bits |= 1 << (ENTITIES[at].0.as_bytes()[0] - b'a');
        at += 1;
    }
    bits
};

/// The byte or character that an entity at the start of `text` stands for, and
/// its length.
fn entity(text: &[u8]) -> Option<(u32, usize)> {
    let semicolon = |at: usize| usize::from(text.get(at) == Some(&b';'));
    if let [b'&', b'#', rest @ ..] = text {
        let (start, digits, radix) = match rest {
            [b'x' | b'X', digits @ ..] => (3, digits, 16),
            digits => (2, digits, 10),
        };
        let is_digit = |b: &&u8| char::from(**b).is_digit(radix);
        let count = digits.iter().take_while(is_digit).count();
        if count == 0 {
            return None;
        }
        // Past the last character there is, only that it is past it matters.
        let code = digits[..count].iter().fold(0u32, |code, digit| {
            let digit = char::from(*digit).to_digit(radix).unwrap_or(0);
            code.saturating_mul(radix).saturating_add(digit)
        });
        let end = start + count;
        return Some((code, end + semicolon(end)));
    }
    let name = text.get(1..)?;
    let first = name.first()?.to_ascii_lowercase().wrapping_sub(b'a');
    if first >= 26 || INITIALS & 1 << first == 0 {
        return None;
    }
    ENTITIES
        .iter()
        .enumerate()
        .find_map(|(at, (entity, byte))| {
            let len = entity.len();
            let is_it = name
                .get(..len)
                .is_some_and(|start| start.eq_ignore_ascii_case(entity.as_bytes()));
            let end = 1 + len;
            (is_it && (at < WITHOUT_SEMICOLON || semicolon(end) == 1))
                .then(|| (u32::from(*byte), end + semicolon(end)))
        })
}

fn entities(text: &[u8]) -> Option<Vec<u8>> {
    undo(text, b'&', |rest, out| {
        let (code, used) = entity(rest)?;
        push(code, out);
        Some(used)
    })
}

/// The number in `\u{...}` and its length, brace included.
fn braced(digits: &[u8]) -> Option<(u32, usize)> {
    let end = memchr(b'}', &digits[..digits.len().min(7)]).filter(|end| *end > 0)?;
    Some((hex(digits, end)?, end + 1))
}

fn escapes(text: &[u8]) -> Option<Vec<u8>> {
    undo(text, b'\\', |rest, out| {
        Some(match rest {
            [_, b'u', b'{', digits @ ..] if braced(digits).is_some() => {
                let (code, used) = braced(digits)?;
                push(code, out);
                3 + used
            }
            [_, b'u', digits @ ..] if hex(digits, 4).is_some() => {
                push(hex(digits, 4)?, out);
                6
            }
            [_, b'x', digits @ ..] if hex(digits, 2).is_some() => {
                push(hex(digits, 2)?, out);
                4
            }
            [_, digits @ ..] if digits.first().is_some_and(|b| matches!(b, b'0'..=b'7')) => {
                let octal = |b: &&u8| matches!(b, b'0'..=b'7');
                let count = digits.iter().take(3).take_while(octal).count();
                let code = digits[..count]
                    .iter()
                    .fold(0, |code, digit| code << 3 | u32::from(digit - b'0'));
                push(code, out);
                1 + count
            }
            // A line that goes on.
            [_, b'\r', b'\n', ..] => 3,
            [_, b'\n' | b'\r', ..] => 2,
            [_, letter, ..] => {
                out.push(match letter {
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'v' => 0x0b,
                    other => *other,
                });
                2
            }
            _ => return None,
        })
    })
}

/// Copy `text`, giving what starts at each `mark` to `replace`: it writes what
/// that stands for and says how long it was, or `None` when it is nothing.
fn undo(
    text: &[u8],
    mark: u8,
    mut replace: impl FnMut(&[u8], &mut Vec<u8>) -> Option<usize>,
) -> Option<Vec<u8>> {
    let mut at = memchr(mark, text)?;
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    loop {
        out.extend_from_slice(&rest[..at]);
        rest = &rest[at..];
        match replace(rest, &mut out) {
            Some(used) => {
                changed = true;
                rest = &rest[used..];
            }
            None => {
                out.push(mark);
                rest = &rest[1..];
            }
        }
        match memchr(mark, rest) {
            Some(found) => at = found,
            None => break,
        }
    }
    out.extend_from_slice(rest);
    changed.then_some(out)
}

/// One way to write a path: `\etc\\passwd` and `/etc/./passwd` are
/// `/etc/passwd`. Only for looking for names in it: `..` stays.
pub(super) fn slashes(text: &[u8]) -> Option<Vec<u8>> {
    let disguised = memchr(b'\\', text).is_some()
        || memmem::find(text, b"//").is_some()
        || memmem::find(text, b"/./").is_some();
    if !disguised {
        return None;
    }
    let mut out: Vec<u8> = Vec::with_capacity(text.len());
    for byte in text {
        let byte = if *byte == b'\\' { b'/' } else { *byte };
        if byte == b'/' {
            if out.ends_with(b"/.") {
                out.pop();
            }
            if out.ends_with(b"/") {
                continue;
            }
        }
        out.push(byte);
    }
    Some(out)
}

// ─── The shapes of a request ─────────────────────────────────────────────────
//
// Each value goes on a line of its own, without what the format puts around it:
// patterns must not match the format, nor across two values. Nothing else is
// left out, so a body that is not what it claims to be is still looked at.

/// The names and values of a query string or of a form (`between` them is `&`)
/// or of cookies (`;`), not decoded yet.
pub(super) fn fields(text: &[u8], between: u8) -> Vec<u8> {
    let mut out = text.to_vec();
    let mut in_name = true;
    for byte in &mut out {
        if *byte == between {
            *byte = b'\n';
            in_name = true;
        } else if *byte == b'=' && in_name {
            *byte = b'\n';
            in_name = false;
        }
    }
    out
}

/// A form made of parts, as it is but for the names in the headers of the
/// parts: `filename="../x"` starts with `../`.
pub(super) fn parts(text: &[u8]) -> Vec<u8> {
    let mut out = text.to_vec();
    for line in out.split_mut(|b| *b == b'\n') {
        let start = line.get(..8).unwrap_or(&[]);
        if start.eq_ignore_ascii_case(b"content-") {
            for quote in line.iter_mut().filter(|b| **b == b'"') {
                *quote = b'\n';
            }
        }
    }
    out
}

/// The strings of a JSON text, read, and what is between them.
pub(super) fn json(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    let mut inside = false;
    while let Some(at) = memchr2(b'"', b'\\', rest) {
        out.extend_from_slice(&rest[..at]);
        let used = match &rest[at..] {
            [b'"', ..] => {
                out.push(b'\n');
                inside = !inside;
                1
            }
            [_, b'u', digits @ ..] if inside && hex(digits, 4).is_some() => {
                push(hex(digits, 4).unwrap_or(0), &mut out);
                6
            }
            [_, letter, ..] if inside => {
                out.push(match letter {
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    other => *other,
                });
                2
            }
            _ => {
                out.push(b'\\');
                1
            }
        };
        rest = &rest[at + used..];
    }
    out.extend_from_slice(rest);
    out
}

/// What an XML text says: the content of its elements and the values of their
/// attributes, not the names. Every XML has the `xmlns` and many have the
/// `<link>` or the `<style>` that would be an attack in a page.
pub(super) fn xml(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    let mut until = |rest: &mut &[u8], skip: usize, end: &[u8]| {
        let content = &rest[skip..];
        let len = memmem::find(content, end).unwrap_or(content.len());
        out.extend_from_slice(&content[..len]);
        out.push(b'\n');
        *rest = &content[(len + end.len()).min(content.len())..];
    };
    while !rest.is_empty() {
        if rest.starts_with(b"<!--") {
            until(&mut rest, 4, b"-->");
        } else if rest.starts_with(b"<![CDATA[") {
            until(&mut rest, 9, b"]]>");
        } else if rest.starts_with(b"<!") {
            // Declarations as they are: they may name a file.
            until(&mut rest, 0, b">");
        } else if rest[0] == b'<' {
            // A tag: only what is quoted.
            loop {
                match memchr3(b'"', b'\'', b'>', rest) {
                    Some(at) if rest[at] != b'>' => {
                        let quote = [rest[at]];
                        until(&mut rest, at + 1, &quote);
                    }
                    Some(at) => {
                        rest = &rest[at + 1..];
                        break;
                    }
                    None => {
                        rest = &[];
                        break;
                    }
                }
            }
        } else {
            let end = memchr(b'<', rest).unwrap_or(rest.len());
            let (content, next) = rest.split_at(end);
            rest = content;
            until(&mut rest, 0, b"<");
            rest = next;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    type Decoder = fn(&[u8]) -> Option<Vec<u8>>;

    /// `None` in the table: nothing to undo.
    fn check(decode: Decoder, table: &[(&[u8], Option<&[u8]>)]) {
        for (text, expected) in table {
            let found = decode(text);
            assert_eq!(
                found.as_deref().map(String::from_utf8_lossy),
                expected.map(String::from_utf8_lossy),
                "{:?}",
                String::from_utf8_lossy(text)
            );
        }
    }

    fn form(text: &[u8]) -> Option<Vec<u8>> {
        url(text, true)
    }

    #[test]
    fn percent_escapes_are_undone_as_often_as_a_backend_might() {
        assert_eq!(url(b"a+b", false), None);
        assert_eq!(url(b"a+b%20c", false).unwrap(), b"a+b c");
        check(
            form,
            &[
                (b"", None),
                (b"plain text", None),
                (b"100%", None),
                (b"50% off", None),
                (b"%zz%4", None),
                (b"a+b", Some(b"a b")),
                (b"%3Cscript%3e", Some(b"<script>")),
                (b"%253Cscript%253E", Some(b"<script>")),
                (b"%25253C", Some(b"<")),
                // Four layers are not something that anybody undoes.
                (b"%2525253C", Some(b"%3C")),
                (b"%2B", Some(b"+")),
                (b"%252B", Some(b"+")),
                (b"%%33C", Some(b"<")),
                (b"%u003cscript%U003E", Some(b"<script>")),
                (b"%u00e0", Some("à".as_bytes())),
                (b"%u12", None),
                (b"%ud83d", Some(b"?")),
                (b"%00", Some(b"\0")),
                (b"%", None),
                (b"%2", None),
                (b"a%20", Some(b"a ")),
            ],
        );
    }

    #[test]
    fn characters_that_some_servers_take_for_ascii_become_it() {
        check(
            form,
            &[
                (b"%c0%ae%c0%ae%c0%af", Some(b"../")),
                (b"%c1%9c", Some(b"\\")),
                (b"%e0%80%af", Some(b"/")),
                (b"%f0%80%80%af", Some(b"/")),
                (b"\xc0\xafetc", Some(b"/etc")),
                ("＜script＞".as_bytes(), Some(b"<script>")),
                ("！～｀＿".as_bytes(), Some(b"!~`_")),
                (b"%uff1cscript%uff1e", Some(b"<script>")),
                // Ordinary text stays: accents, other scripts, punctuation.
                ("così è, perché".as_bytes(), None),
                ("日本語、テスト。".as_bytes(), None),
                ("हिन्दी".as_bytes(), None),
                ("😀".as_bytes(), None),
                (b"\xc0", None),
                (b"\xe0\x80", None),
                (b"\xef\xbc", None),
                (b"\xff\xfe\xc0A", None),
            ],
        );
        // All of them, against the definition.
        for byte in b'!'..=b'~' {
            let wide = char::from_u32(u32::from(byte) + 0xfee0).unwrap();
            assert_eq!(form(wide.to_string().as_bytes()).unwrap(), [byte]);
        }
        for byte in 0..0x80u8 {
            let long = [0xc0 | byte >> 6, 0x80 | byte & 0x3f];
            assert_eq!(form(&long).unwrap(), [byte]);
        }
    }

    #[test]
    fn entities_are_undone() {
        check(
            markup,
            &[
                (b"a & b && c", None),
                (b"&", None),
                (b"&#", None),
                (b"&#x", None),
                (b"&#xg;", None),
                (b"&unknown;", None),
                (b"&lt;script&gt;", Some(b"<script>")),
                (b"&LT;script&Gt", Some(b"<script>")),
                (b"&#60;script&#62;", Some(b"<script>")),
                (b"&#x3c;script&#X3E;", Some(b"<script>")),
                (b"&#0000060script", Some(b"<script")),
                (b"&#x000003Cscript", Some(b"<script")),
                (b"java&Tab;script&colon;", Some(b"java\tscript:")),
                (b"java&Tab script", None),
                (b"&#x110000;", Some(b"?")),
                (b"&#99999999999999999999;", Some(b"?")),
                (b"&amp;lt;", Some(b"&lt;")),
                (b"&#0;a", Some(b"a")),
                (b"&#224;", Some("à".as_bytes())),
            ],
        );
    }

    #[test]
    fn string_escapes_are_undone() {
        check(
            markup,
            &[
                (b"\\", None),
                (br"\u003cscript\u003E", Some(b"<script>")),
                (br"\x3cscript\x3E", Some(b"<script>")),
                (br"\u{3c}script\u{00003e}", Some(b"<script>")),
                (br"\74script\76", Some(b"<script>")),
                (br"\074", Some(b"<")),
                (br"\1011", Some(b"A1")),
                (br"<\/script>", Some(b"</script>")),
                (br"\a\l\e\r\t", Some(b"ale\r\t")),
                (b"ja\\\nva\\\r\nscript", Some(b"javascript")),
                (br"\u{}", Some(b"u{}")),
                (br"\u{12", Some(b"u{12")),
                (br"\u12", Some(b"u12")),
                (br"\x1", Some(b"x1")),
                (br"\\", Some(b"\\")),
                (br"C:\Windows", Some(b"C:Windows")),
                (b"a\\", None),
                (b"<scr\0ipt>", Some(b"<script>")),
                (br"&#92;u003c", Some(b"<")),
                (br"\ud83d\ude00", Some(b"??")),
            ],
        );
    }

    #[test]
    fn a_path_is_written_in_one_way() {
        check(
            slashes,
            &[
                (b"/etc/passwd", None),
                (b"a/b.c/..d", None),
                (b"/etc//passwd", Some(b"/etc/passwd")),
                (b"/etc/./passwd", Some(b"/etc/passwd")),
                (b"/etc/.//././/passwd", Some(b"/etc/passwd")),
                (br"\etc\passwd", Some(b"/etc/passwd")),
                (br"C:\Windows\\win.ini", Some(b"C:/Windows/win.ini")),
                (b"..//..//etc", Some(b"../../etc")),
                (b"a.//b", Some(b"a./b")),
                (b"https://a/b", Some(b"https:/a/b")),
            ],
        );
    }

    #[test]
    fn a_form_is_taken_apart() {
        for (form, expected) in [
            ("", ""),
            ("a=1&b=2", "a\n1\nb\n2"),
            ("a&b=&=c", "a\nb\n\n\nc"),
            ("a=b=c&d", "a\nb=c\nd"),
            ("q=x%26y%3Dz", "q\nx%26y%3Dz"),
        ] {
            let found = fields(form.as_bytes(), b'&');
            assert_eq!(String::from_utf8(found).unwrap(), expected, "{form}");
        }
        assert_eq!(fields(b"a=1; b=2&c", b';'), b"a\n1\n b\n2&c");
    }

    #[test]
    fn the_names_in_a_part_stand_alone() {
        let form = b"--b\r\ncontent-Disposition: form-data; name=\"a\"; filename=\"../b\"\r\n\r\n\
            \"content\"\r\n--b--";
        let expected =
            b"--b\r\ncontent-Disposition: form-data; name=\na\n; filename=\n../b\n\r\n\r\n\
            \"content\"\r\n--b--";
        assert_eq!(parts(form), expected);
        assert_eq!(parts(b""), b"");
    }

    #[test]
    fn the_strings_of_a_json_are_read() {
        for (json_text, expected) in [
            (r#"{"a":"b"}"#, "{\na\n:\nb\n}"),
            (r#"["x \"y\" \\ \/ \u003c\n"]"#, "[\nx \"y\" \\ / <\n\n]"),
            // Cut in the middle, as the body is.
            (r#"{"a":"b"#, "{\na\n:\nb"),
            (r#"{"a":"b\"#, "{\na\n:\nb\\"),
            (r#"{"a":"\u00"#, "{\na\n:\nu00"),
            // Not JSON at all: nothing is lost.
            (r"a=\x3c&b=1", r"a=\x3c&b=1"),
            ("no quotes", "no quotes"),
        ] {
            let found = json(json_text.as_bytes());
            assert_eq!(String::from_utf8(found).unwrap(), expected, "{json_text}");
        }
    }

    #[test]
    fn an_xml_is_what_it_says_and_not_its_tags() {
        for (text, expected) in [
            ("<a>b</a>", "b\n"),
            ("<a x='1' y=\"2>3\">b</a>", "1\n2>3\nb\n"),
            ("<?xml version=\"1.0\"?><r/>", "1.0\n"),
            ("<a><![CDATA[<script>]]></a>", "<script>\n"),
            ("<a><!-- note --></a>", " note \n"),
            (
                "<!DOCTYPE r [<!ENTITY x SYSTEM \"file:///etc/passwd\">]><r>&x;</r>",
                "<!DOCTYPE r [<!ENTITY x SYSTEM \"file:///etc/passwd\"\n]>\n&x;\n",
            ),
            // Cut anywhere.
            ("<a x=\"1", "1\n"),
            ("<a", ""),
            ("<!--", "\n"),
            ("<![CDATA[x", "x\n"),
            ("text", "text\n"),
        ] {
            let found = xml(text.as_bytes());
            assert_eq!(String::from_utf8(found).unwrap(), expected, "{text}");
        }
    }

    /// No input makes them fail, and what comes out is never much larger than
    /// what went in.
    #[test]
    fn hostile_texts_are_decoded_in_bounds() {
        fastrand::seed(20_270_101);
        let pieces: [&[u8]; 24] = [
            b"%",
            b"%2",
            b"%25",
            b"%u",
            b"%u00",
            b"3c",
            b"&",
            b"&#",
            b"&#x",
            b"&lt",
            b";",
            b"\\",
            b"\\u",
            b"\\u{",
            b"}",
            b"\"",
            b"<",
            b"<!",
            b"<!--",
            b"<![CDATA[",
            b"'",
            b">",
            b"\xc0",
            b"\xef\xbc",
        ];
        for _ in 0..20_000 {
            let mut text = Vec::new();
            for _ in 0..fastrand::usize(..12) {
                if fastrand::bool() {
                    text.extend_from_slice(pieces[fastrand::usize(..pieces.len())]);
                } else {
                    text.push(fastrand::u8(..));
                }
            }
            for decode in [form, markup, slashes] {
                if let Some(out) = decode(&text) {
                    assert!(out.len() <= text.len(), "{text:?}");
                }
            }
            assert_eq!(fields(&text, b'&').len(), text.len());
            for shape in [json, xml] {
                assert!(shape(&text).len() <= text.len() * 2, "{text:?}");
            }
        }
    }
}
