# Third-party material in this repository

| What | Where | License |
|---|---|---|
| Attack patterns and their tests, from [OWASP CRS](https://github.com/coreruleset/coreruleset) | `src/firewall/waf/crs.rs`, `tests/fixtures/firewall/crs-tests.json`; both are written, with changes, by `scripts/firewall/update_crs.py` | Apache 2.0, [`OWASP-CRS.txt`](OWASP-CRS.txt) |
| `russh`, with a fix | `crates/russh` | Apache 2.0 |

The Docker image and the archives of a release also carry the data of the
firewall, which is not in this repository:

| What | File | License |
|---|---|---|
| Countries: [IP Geolocation by DB-IP](https://db-ip.com), DB-IP Lite | `country.mmdb` | CC BY 4.0 |
| Addresses of attackers: [IPsum](https://github.com/stamparm/ipsum) | `reputation/attackers.txt` | The Unlicense |
