# bore 2.2.1

Five defects, found while measuring every mode on real servers and from a home line. No option has
changed, and every 2.x version works with this one.

## What to update

| You use | Update |
|---|---|
| Public tunnels, vhosts | the server |
| Secret tunnels | the server and who connects (`bore proxy`) |
| VPN with `--max-clients` | the hub |
| VPN with `--forward-accept` | the gateway of the LAN |
| VPN over the direct path | both ends |

## Fixed

- **An aborted download kept its memory, for as long as the tunnel lived.** When a visitor left in the
  middle of a download over TCP, the program behind the tunnel was never told and its connection stayed
  open, with up to 16 MiB each. After 16 of them uploads fell from about 3000 to 255 Mbit/s. Public,
  vhost and secret tunnels, not over UDP.
- **One connection was slow on very fast links.** Below 1 ms of distance the window never grew. One
  download: 1853 → 2969 Mbit/s. Nothing changes on the links of a home.
- **VPN hub: with `--carriers 2` or more the direct path did not work.** The hub took one connection of
  each client; the client waited for the others, went back to TCP after 8 seconds and tried again
  every 30. In the meantime what the hub sent was lost.
- **VPN: pauses of 3–5 seconds on the direct path, under load.** QUIC takes a burst of losses for a
  limit of the network and sends smaller packets; the interface did not follow, and large packets were
  dropped. It now follows at once, looks at every carrier, and does so on a hub too.
- **VPN: `--forward-accept` did nothing on a gateway that is the `.1` of its LAN**, the usual address of
  a router. The rules were written for the loopback interface.

## Measures

In Italian, with all the numbers:
[PERFORMANCE_ANALISYS_01_GENNAIO_2027.MD](https://github.com/manprint/bore/blob/v2.2.1/PERFORMANCE_ANALISYS_01_GENNAIO_2027.MD).
