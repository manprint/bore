//! A small country database in the MaxMind DB format, built by the tests that
//! need one: loopback addresses can then be given a country.
#![allow(dead_code)]

use std::net::IpAddr;

#[derive(Clone, Copy)]
enum Record {
    Empty,
    Node(usize),
    Data(usize),
}

/// The database that places each network of `places` (address, prefix) in a
/// country and a continent. Later networks win over earlier ones.
pub fn country_db(places: &[(&str, u8, &str, &str)]) -> Vec<u8> {
    build("Test-Country", 1_796_000_000, places)
}

/// The same, with a name and a date (seconds since 1970) of its own.
pub fn build(kind: &str, built: u64, places: &[(&str, u8, &str, &str)]) -> Vec<u8> {
    let mut nodes = vec![[Record::Empty; 2]];
    let mut data = Vec::new();
    for (address, prefix, country, continent) in places {
        let at = data.len();
        map(&mut data, 2);
        string(&mut data, "continent");
        map(&mut data, 1);
        string(&mut data, "code");
        string(&mut data, continent);
        string(&mut data, "country");
        map(&mut data, 1);
        string(&mut data, "iso_code");
        string(&mut data, country);
        // IPv4 lives in the first 2^32 addresses of the tree.
        let (bits, prefix) = match address.parse().expect("an address") {
            IpAddr::V4(ip) => (u128::from(ip.to_bits()), 96 + usize::from(*prefix)),
            IpAddr::V6(ip) => (ip.to_bits(), usize::from(*prefix)),
        };
        insert(&mut nodes, bits, prefix, Record::Data(at));
    }

    let count = nodes.len();
    let mut out = Vec::new();
    for record in nodes.iter().flatten() {
        let value = match *record {
            Record::Empty => count,
            Record::Node(node) => node,
            Record::Data(at) => count + 16 + at,
        };
        out.extend_from_slice(&(value as u32).to_be_bytes());
    }
    out.extend_from_slice(&[0; 16]);
    out.extend_from_slice(&data);

    out.extend_from_slice(b"\xab\xcd\xefMaxMind.com");
    map(&mut out, 9);
    string(&mut out, "node_count");
    out.push(6 << 5 | 4);
    out.extend_from_slice(&(count as u32).to_be_bytes());
    for (name, value) in [
        ("record_size", 32u16),
        ("ip_version", 6),
        ("binary_format_major_version", 2),
        ("binary_format_minor_version", 0),
    ] {
        string(&mut out, name);
        out.push(5 << 5 | 2);
        out.extend_from_slice(&value.to_be_bytes());
    }
    string(&mut out, "database_type");
    string(&mut out, kind);
    string(&mut out, "languages");
    out.extend_from_slice(&[0, 11 - 7]);
    string(&mut out, "build_epoch");
    out.extend_from_slice(&[8, 9 - 7]);
    out.extend_from_slice(&built.to_be_bytes());
    string(&mut out, "description");
    map(&mut out, 1);
    string(&mut out, "en");
    string(&mut out, "made by a test");
    out
}

fn insert(nodes: &mut Vec<[Record; 2]>, bits: u128, prefix: usize, leaf: Record) {
    let mut node = 0;
    for depth in 0..prefix {
        let side = (bits >> (127 - depth) & 1) as usize;
        if depth + 1 == prefix {
            nodes[node][side] = leaf;
        } else if let Record::Node(next) = nodes[node][side] {
            node = next;
        } else {
            let above = nodes[node][side];
            nodes.push([above; 2]);
            let next = nodes.len() - 1;
            nodes[node][side] = Record::Node(next);
            node = next;
        }
    }
}

fn map(out: &mut Vec<u8>, pairs: u8) {
    out.push(7 << 5 | pairs);
}

fn string(out: &mut Vec<u8>, text: &str) {
    assert!(text.len() < 29, "short strings only");
    out.push(2 << 5 | text.len() as u8);
    out.extend_from_slice(text.as_bytes());
}
