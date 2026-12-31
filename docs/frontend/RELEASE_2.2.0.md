# bore 2.2.0

The dashboard, gone through section by section with every kind of tunnel open, over TCP and over
UDP, on a test network and on a real server. Numbers that were wrong are right, and every field says
in words what it is.

**Only the server has to be updated.** Clients of 1.7.1, 2.0.0 and 2.1.0 work with it, and clients of
2.2.0 with older servers. No option has changed.

## Numbers that were wrong

- **Active connections** left out the sites under a vhost: `0` while people were using them.
- **Secret tunnels** were counted twice, once at each end. The provider's row stayed at zero, and of a
  consumer with `--carriers` only the first connection was counted.
- **Direct fallbacks** left out vhosts and jump hosts; **Conn rejections** left out secret tunnels, SSH
  and VPNs.
- **VPN hub**: each client now has its own address, version, traffic, networks and options. Before, the
  list had little more than the address, and the networks of the hub in place of the client's.
- **Firewall**: the rules of jump hosts and VPNs were said to protect nothing.

## What is new

- **Metrics** has two charts of the last 24 hours, traffic and connections, a bar every 15 minutes.
  With `--firewall-log DIR` they outlive a restart (`last-day.json`, without addresses). Next to every
  number there is what it counts, and whether it is of now or since the server started.
- **Configuration** has every option of the server, with the name to set it and what it is for. *Fast
  link*, once a line of JSON, is among them.
- **Click a tunnel** for all its details, by topic: client, where it leads, path, traffic. A vhost has
  its headers there, with who sets them and when.
- **VPN**: cards for the two sides, a table for the clients of a hub, and all the options each side was
  started with (from clients of 2.2.0; of an older one the page says that it does not tell).
- **Why a tunnel is on TCP** when it asked for UDP: no provider with UDP, UDP blocked, or no place left
  in `--udp-memory-budget`.
- **Places taken** of `--max-conns`, and **Tunnels on UDP** out of those that asked for it.

## Fixed

- After the login the page stayed empty until it was reloaded, and a wrong token gave no message.
- The missing DDoS list was shown as if something were not working. There is no reliable public one, it
  is optional, and it is not what protects from a DDoS.
- With `--udp`, a request in flight when the UDP path goes dark gets `502` in place of a closed
  connection. Those that follow go over TCP, as before.
- `bore test-udp --tcp-secret-id`: one of the two sides could wait 30 s and end with *Peer metrics:
  unavailable (timed out)*, because the other had already gone. This one is in the client.

## Cost

None that can be measured against 2.1.0 on the same machine: large downloads +1% and uploads -2% on
average over 36 rounds, when single rounds of the same program differ by up to 25%; new connections per
second +0.3%.

## API

New fields, all additive: in `/metrics` `last_day`, `conn_slots_used`, `conn_slots_total`,
`udp_tunnels` and `udp_tunnels_direct`; in `/vpn` `max_clients` and `options`; in `/tunnels`,
`/vhost` and `/ssh-jump` `path_reason`. **`secret_tunnels` and `active_connections` now count as said
above:** adjust any alarm that is based on them.

Guide to the dashboard, in Italian:
[docs/frontend/CONSOLE.md](https://github.com/manprint/bore/blob/v2.2.0/docs/frontend/CONSOLE.md).
