# bore 2.1.0

The **Firewall** section of the dashboard, made again after its first hours in production, and
numbers that outlive a restart.

Nothing changes for who does not use `--firewall-dir`, nor in the protocol: clients and servers of
1.7.1, 2.0.0 and 2.1.0 work together, and only the server has to be updated. Rule files are the same.

## The dashboard

- **Vhosts**, new: every site in depth. How many requests came and how many were refused or, in
  `mode: monitor`, **would have been refused with `mode: enforce`**; who came, with a mark on
  addresses that were stopped only for some requests and may be honest visitors; every WAF rule with
  its action there and how often it was met; what applies path by path; the file as it is written.
- **History**, new: a year of days, of everything or of one component, with a table by month.
- **Requests can be read.** `/(X(A))/IVcs:%E2%80%9D,1)%E2%80%A8%23If...` is shown decoded, with a guess
  at what it was after: ASP.NET code injection, passwords and keys, routers and cameras...
- **Charts** have a legend, an axis with numbers and hours. Point at a bar to read it, click it for
  its events.
- **Events** come 40 to a page, and a `_default.yml` tells which names it protects now.
- Fixed: `'self'` shown as `&#39;self&#39;` in several sections; the last hour with different numbers
  in Summary and Events.

## After a restart

With `--firewall-log DIR` the server now finds again not only the events, but also who came in the
last 7 days, the daily totals of a year and who is banned. Beside `firewall.log` there are
`traffic.json` and `history.json`.

- `traffic.json`, like `firewall.log`, has the IP addresses of visitors; `history.json` has none.
- **A ban now goes on after a restart**, unless its file or `lists.yml` was edited meanwhile. To let
  someone back in, edit the file. Rate limits still start again.
- A damaged file never stops the server: it is put aside and the numbers start again.

## API

`GET /admin/api/v1/firewall/vhosts`, `/detail?kind=vhost&name=shop` and `/history?days=30` are new;
`/events` takes `limit`, `offset`, `since` and `until`. Periods are now whole hours.

## Cost

Counting who comes takes about 0.3 µs of CPU for each request to a component that has rules; nothing
without a firewall.

The manual, in Italian: [docs/firewall/MANUALE.md](https://github.com/manprint/bore/blob/v2.1.0/docs/firewall/MANUALE.md).
