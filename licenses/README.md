# Third-party material in this repository

| What | Where | License |
|---|---|---|
| Attack patterns and their tests, from [OWASP CRS](https://github.com/coreruleset/coreruleset) | `src/firewall/waf/crs.rs`, `tests/fixtures/firewall/crs-tests.json`; both are written, with changes, by `scripts/firewall/update_crs.py` | Apache 2.0, [`OWASP-CRS.txt`](OWASP-CRS.txt) |
| `russh`, with a fix | `crates/russh` | Apache 2.0 |

The Docker image (in `/usr/share/bore`) and `bore-firewall-data.tar.gz`, which every
release has, also carry the data of the firewall. It is not in this repository:
`bore firewall update --to-share` downloads it while they are built.

| What | File | License |
|---|---|---|
| Countries: [IP Geolocation by DB-IP](https://db-ip.com), DB-IP Lite | `country.mmdb` | CC BY 4.0 |
| Addresses of attackers: [IPsum](https://github.com/stamparm/ipsum) | `reputation/attackers.txt` | The Unlicense |
| Addresses of mass scanners: [Maltrail](https://github.com/stamparm/maltrail) | `reputation/scanners.txt` | MIT, [`MALTRAIL.txt`](MALTRAIL.txt) |

[Spamhaus DROP](https://www.spamhaus.org/drop/) may be used by everyone and
redistributed by nobody: it is in neither. A server gets it for itself with
`bore firewall update`.
