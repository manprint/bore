# bore 2.0.0

The server can now decide who reaches what: a **firewall** for every kind of tunnel, and a **web
application firewall** for the sites. Both live on the server only.

**All of it is optional.** Without `--firewall-dir` a 2.0.0 server does what 1.7.1 did, at the same
speed. The protocol has not changed: clients and servers of 1.7.1 and 2.0.0 work together, and only
the server has to be updated.

## Firewall

One directory, with one YAML file for each thing to protect: `vhosts/shop.yml`, `ports/3500.yml`,
`secret/<id>.yml`, `vpn/<id>.yml`, `jump/<alias>.yml`, `control.yml` (who may use the server at all),
`admin.yml`, `fastlink.yml`, `webtransfer.yml`. A `_default.yml` is for all the others of its folder.

```yaml
# vhosts/shop.yml
mode: monitor                       # refuse nobody yet, only tell what would be refused
allow: [country:IT, country:ES, 203.0.113.10]
paths:
  - { path: /admin, allow: [203.0.113.10], status: 404 }
  - { path: /login, rate-limit: { requests: 10, per: 1m } }
ban: { after: 5, within: 1m, for: 1h }
```

- By address, network, country, continent or a list with a name.
- By path, on sites and on public ports that carry HTTP. `/%61dmin`, `/x/../admin` and the like are
  recognised: a request passes only if it passes in every way a server might read its path.
- Limits, and bans for who is refused too often or guesses passwords.
- Edits are taken in about two seconds, without a restart, and connections that are no longer allowed
  are closed. A file with a mistake changes nothing: the rules it had before stay in force.
- Behind a proxy or a CDN the visitor is the one named by the proxies in `trusted_proxies`.

## Web application firewall

The three default groups of AWS WAF (IP reputation, core rules, known bad inputs): 46 rules with the
same names, each of them `count`, `block` or `disabled`, for a whole site or for a path. The patterns
are those of the OWASP Core Rule Set 4.32.0, with the published signatures of the latest
vulnerabilities, such as React2Shell.

## Seeing and trying it

- A **Firewall** section in the dashboard: the rules in force, who was refused and why, who is banned,
  and "Who gets in?", which answers for any address and path.
- `bore firewall check` finds mistakes before the server does, and answers the same question from a
  terminal.
- `bore firewall update` downloads the country database and the lists of known attackers. The Docker
  image comes with both, as of the day of the release; so does `bore-firewall-data.tar.gz`, for whoever
  uses the binaries.

## Upgrading

Nothing to do, and nothing to migrate. To use the firewall, mount a directory and set
`BORE_FIREWALL_DIR` (or `--firewall-dir`). **Start with `mode: monitor`**: for a few days it only
writes down what it would have refused.

The manual, in Italian, has every rule and ready-made files for production:
[docs/firewall/MANUALE.md](https://github.com/manprint/bore/blob/main/docs/firewall/MANUALE.md).

## Also

- Dashboard: the count of connections over UDP of a vhost was read as the connections now open. It is
  now in the details of the vhost, as "Total Connections Over UDP".
- The Docker image takes 5 MB more to download (15 instead of 10) and 12 MB more on disk: the country
  database, the lists and the firewall itself.
