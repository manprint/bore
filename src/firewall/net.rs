//! Addresses, networks and sets of networks.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// An address or a network in CIDR notation. The two families never mix: `::/0`
/// is every IPv6 address and no IPv4 one, also when a visitor of a dual-stack
/// socket shows up as `::ffff:1.2.3.4`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Network {
    V4 { first: u32, prefix: u8 },
    V6 { first: u128, prefix: u8 },
}

impl Network {
    /// Bits after the prefix are ignored: `192.168.1.95/24` is how people write
    /// the network an address belongs to.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let ip: IpAddr = address
            .parse()
            .map_err(|_| format!("'{text}' is not an address or a network"))?;
        let width = if ip.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => width,
            Some(digits) => Some(digits)
                .filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|d| d.parse::<u8>().ok())
                .filter(|p| *p <= width)
                .ok_or_else(|| {
                    format!("'{text}': the part after '/' must be a number from 0 to {width}")
                })?,
        };
        Ok(match ip {
            IpAddr::V4(ip) => Self::v4(ip, prefix),
            IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
                Some(mapped) if prefix >= 96 => Self::v4(mapped, prefix - 96),
                _ => Network::V6 {
                    first: ip.to_bits() & mask128(prefix),
                    prefix,
                },
            },
        })
    }

    fn v4(ip: Ipv4Addr, prefix: u8) -> Self {
        Network::V4 {
            first: ip.to_bits() & mask32(prefix),
            prefix,
        }
    }

    /// Whether one of the two is inside the other: they are never half over each
    /// other.
    pub(crate) fn overlaps(&self, other: &Network) -> bool {
        match (*self, *other) {
            (
                Network::V4 { first, prefix },
                Network::V4 {
                    first: other,
                    prefix: width,
                },
            ) => (first ^ other) & mask32(prefix.min(width)) == 0,
            (
                Network::V6 { first, prefix },
                Network::V6 {
                    first: other,
                    prefix: width,
                },
            ) => (first ^ other) & mask128(prefix.min(width)) == 0,
            _ => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, ip: IpAddr) -> bool {
        match (*self, ip.to_canonical()) {
            (Network::V4 { first, prefix }, IpAddr::V4(ip)) => {
                ip.to_bits() & mask32(prefix) == first
            }
            (Network::V6 { first, prefix }, IpAddr::V6(ip)) => {
                ip.to_bits() & mask128(prefix) == first
            }
            _ => false,
        }
    }
}

fn mask32(prefix: u8) -> u32 {
    u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0)
}

fn mask128(prefix: u8) -> u128 {
    u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0)
}

/// As written in a file, without the prefix of a single address.
impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (ip, prefix, width) = match *self {
            Network::V4 { first, prefix } => (IpAddr::V4(Ipv4Addr::from_bits(first)), prefix, 32),
            Network::V6 { first, prefix } => (IpAddr::V6(Ipv6Addr::from_bits(first)), prefix, 128),
        };
        write!(f, "{ip}")?;
        if prefix < width {
            write!(f, "/{prefix}")?;
        }
        Ok(())
    }
}

/// What `private` stands for: addresses that no visitor from the Internet has.
/// `100.64.0.0/10` is what Tailscale and carrier-grade NAT hand out.
pub(crate) const PRIVATE: [&str; 9] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "100.64.0.0/10",
    "::1",
    "fc00::/7",
    "fe80::/10",
];

/// Networks to look an address up in, each with the number its owner gave it.
#[derive(Clone, Debug, Default)]
pub(crate) struct NetworkSet {
    v4: Vec<Range<u32>>,
    v6: Vec<Range<u128>>,
}

#[derive(Clone, Copy, Debug)]
struct Range<T> {
    first: T,
    last: T,
    tag: u32,
}

impl NetworkSet {
    pub(crate) fn new(networks: impl IntoIterator<Item = (Network, u32)>) -> Self {
        let mut set = NetworkSet::default();
        for (network, tag) in networks {
            match network {
                Network::V4 { first, prefix } => set.v4.push(Range {
                    first,
                    last: first | !mask32(prefix),
                    tag,
                }),
                Network::V6 { first, prefix } => set.v6.push(Range {
                    first,
                    last: first | !mask128(prefix),
                    tag,
                }),
            }
        }
        keep_outermost(&mut set.v4);
        keep_outermost(&mut set.v6);
        set
    }

    /// The number of the network `ip` is in.
    pub(crate) fn find(&self, ip: IpAddr) -> Option<u32> {
        match ip.to_canonical() {
            IpAddr::V4(ip) => find(&self.v4, ip.to_bits()),
            IpAddr::V6(ip) => find(&self.v6, ip.to_bits()),
        }
    }

    /// How many separate networks there are, nested ones not counted.
    pub(crate) fn len(&self) -> usize {
        self.v4.len() + self.v6.len()
    }
}

/// Networks are nested or apart, never half over each other: without the nested
/// ones they are in order and can be searched by halves.
fn keep_outermost<T: Copy + Ord>(ranges: &mut Vec<Range<T>>) {
    ranges.sort_by(|a, b| a.first.cmp(&b.first).then(b.last.cmp(&a.last)));
    ranges.dedup_by(|inner, outer| inner.last <= outer.last);
    ranges.shrink_to_fit();
}

fn find<T: Copy + Ord>(ranges: &[Range<T>], ip: T) -> Option<u32> {
    let after = ranges.partition_point(|range| range.first <= ip);
    let range = ranges.get(after.checked_sub(1)?)?;
    (ip <= range.last).then_some(range.tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(text: &str) -> Network {
        Network::parse(text).unwrap_or_else(|err| panic!("{err}"))
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn what_people_write_is_read_and_shown_back_in_one_form() {
        for (written, shown) in [
            ("1.2.3.4", "1.2.3.4"),
            ("1.2.3.4/32", "1.2.3.4"),
            ("192.168.1.95/24", "192.168.1.0/24"),
            ("0.0.0.0/0", "0.0.0.0/0"),
            ("255.255.255.255", "255.255.255.255"),
            ("2001:DB8::1", "2001:db8::1"),
            ("2001:db8:ffff::/32", "2001:db8::/32"),
            ("::/0", "::/0"),
            ("::1/128", "::1"),
            ("::ffff:10.1.2.3", "10.1.2.3"),
            ("::ffff:10.1.2.3/104", "10.0.0.0/8"),
            ("::ffff:0:0/96", "0.0.0.0/0"),
        ] {
            assert_eq!(net(written).to_string(), shown, "{written}");
        }
    }

    #[test]
    fn networks_overlap_when_one_is_inside_the_other() {
        for (one, other, expected) in [
            ("10.0.0.0/8", "10.1.2.0/24", true),
            ("10.0.0.0/8", "10.0.0.0/8", true),
            ("0.0.0.0/0", "8.8.8.8", true),
            ("1.2.3.4", "1.2.3.4", true),
            ("1.2.3.4", "1.2.3.5", false),
            ("10.0.0.0/8", "11.0.0.0/8", false),
            ("192.168.0.0/17", "192.168.128.0/17", false),
            ("fc00::/7", "fd00:ec2::254", true),
            ("::/0", "::1", true),
            ("fe80::/10", "fec0::/10", false),
            // The two families are apart, also at their widest.
            ("0.0.0.0/0", "::/0", false),
        ] {
            let (one, other) = (net(one), net(other));
            assert_eq!(one.overlaps(&other), expected, "{one} {other}");
            assert_eq!(other.overlaps(&one), expected, "{other} {one}");
        }
    }

    #[test]
    fn what_is_not_a_network_is_refused() {
        for bad in [
            "",
            " 1.2.3.4",
            "1.2.3.4 ",
            "1.2.3",
            "1.2.3.4.5",
            "1.2.3.256",
            "01.2.3.4",
            "1.2.3.4/",
            "1.2.3.4/33",
            "1.2.3.4/-1",
            "1.2.3.4/+8",
            "1.2.3.4/8/8",
            "1.2.3.4/255.255.255.0",
            "1.2.3.4-1.2.3.9",
            "1.2.3.*",
            "10.0.0.0/8, 1.1.1.1",
            "::/129",
            "::1%eth0",
            "[::1]",
            "example.com",
            "1.2.3.4:80",
            "/24",
            "10",
        ] {
            let err = Network::parse(bad).expect_err(bad);
            assert!(err.contains(&format!("'{bad}'")), "{err}");
        }
    }

    #[test]
    fn the_first_and_last_address_of_a_network_are_in_and_the_next_ones_are_out() {
        for (network, inside, outside) in [
            (
                "203.0.113.0/24",
                ["203.0.113.0", "203.0.113.255"],
                ["203.0.112.255", "203.0.114.0"],
            ),
            (
                "10.0.0.0/8",
                ["10.0.0.0", "10.255.255.255"],
                ["9.255.255.255", "11.0.0.0"],
            ),
            (
                "198.51.100.7",
                ["198.51.100.7", "::ffff:198.51.100.7"],
                ["198.51.100.6", "198.51.100.8"],
            ),
            (
                "2001:db8::/32",
                ["2001:db8::", "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff"],
                ["2001:db7:ffff:ffff:ffff:ffff:ffff:ffff", "2001:db9::"],
            ),
        ] {
            let set = NetworkSet::new([(net(network), 7)]);
            for ip in inside.map(ip) {
                assert_eq!(set.find(ip), Some(7), "{ip} in {network}");
                assert!(net(network).contains(ip));
            }
            for ip in outside.map(ip) {
                assert_eq!(set.find(ip), None, "{ip} not in {network}");
                assert!(!net(network).contains(ip));
            }
        }
    }

    #[test]
    fn a_network_of_one_family_says_nothing_about_the_other() {
        let v6 = NetworkSet::new([(net("::/0"), 0)]);
        assert_eq!(v6.find(ip("1.2.3.4")), None);
        assert_eq!(v6.find(ip("::ffff:1.2.3.4")), None);
        assert_eq!(v6.find(ip("2001:db8::1")), Some(0));
        let v4 = NetworkSet::new([(net("0.0.0.0/0"), 0)]);
        assert_eq!(v4.find(ip("::1")), None);
        assert_eq!(v4.find(ip("::ffff:1.2.3.4")), Some(0));
        assert_eq!(NetworkSet::default().find(ip("1.2.3.4")), None);
    }

    /// The binary search against looking at every network, on networks that nest
    /// and repeat a lot and on the addresses around their edges.
    #[test]
    fn a_set_answers_as_its_networks_one_by_one() {
        let mut random = fastrand::Rng::with_seed(0x5e7);
        for _ in 0..300 {
            let networks: Vec<Network> = (0..random.usize(0..60))
                .map(|_| {
                    if random.bool() {
                        let ip = Ipv4Addr::from_bits(0x0a00_0000 | random.u32(..1 << 12));
                        net(&format!("{ip}/{}", random.u8(18..=32)))
                    } else {
                        let ip = Ipv6Addr::from_bits(0x2001 << 112 | random.u128(..1 << 12));
                        net(&format!("{ip}/{}", random.u8(112..=128)))
                    }
                })
                .collect();
            let set = NetworkSet::new(networks.iter().copied().zip(0..));
            for _ in 0..400 {
                let ip = if random.bool() {
                    IpAddr::V4(Ipv4Addr::from_bits(0x0a00_0000 | random.u32(..1 << 13)))
                } else {
                    IpAddr::V6(Ipv6Addr::from_bits(0x2001 << 112 | random.u128(..1 << 13)))
                };
                let found = set.find(ip);
                match found {
                    Some(tag) => assert!(networks[tag as usize].contains(ip), "{ip}"),
                    None => assert!(!networks.iter().any(|n| n.contains(ip)), "{ip}"),
                }
            }
        }
    }

    #[test]
    fn private_is_every_address_that_is_not_on_the_internet() {
        let set = NetworkSet::new(PRIVATE.map(|text| (net(text), 0)));
        for private in [
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "172.19.0.2",
            "192.168.1.95",
            "127.0.0.1",
            "169.254.1.1",
            "100.100.0.2",
            "::1",
            "fd12:3456::1",
            "fe80::1",
        ] {
            assert!(set.find(ip(private)).is_some(), "{private}");
        }
        for public in [
            "172.15.255.255",
            "172.32.0.0",
            "192.169.0.0",
            "100.63.255.255",
            "100.128.0.0",
            "20.63.209.173",
            "2a00::1",
            "::2",
        ] {
            assert!(set.find(ip(public)).is_none(), "{public}");
        }
        assert_eq!(set.len(), PRIVATE.len());
    }
}
