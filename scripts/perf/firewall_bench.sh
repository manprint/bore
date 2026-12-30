#!/usr/bin/env bash
# What the firewall costs (plan 006): to a hostile request, and to honest traffic.
#
#   1. the longest time that one request can take the WAF, over some 15,000 texts
#      made to be slow (`no_request_costs_much` in src/firewall/waf/tests.rs);
#   2. requests per second, latency, server CPU per request and bulk throughput
#      of a vhost or, with KIND=port, of a public port, one variable apart:
#        base    another bore, when BASE says where it is (for example 1.7.1)
#        off     this one, without --firewall-dir
#        rules   addresses, and on a vhost paths; no WAF
#        paths   (port) paths too, which makes it judge every request
#        count   (vhost) the whole WAF, that lets everything through
#        block   (vhost) the whole WAF
#      The loads: one visitor, 32, 32 with a new connection for every request.
#
# The arms run INTERLEAVED, so a machine that changes under the run changes all
# of them. Every sample is printed beside the medians. Everything is on loopback
# with one CPU-bound machine at both ends: the RATIOS are the result, not the
# numbers.
#
# Usage: [KIND=port] [BASE=/path/to/bore] [ARMS=off,block] [REPS=3] [SECS=4] [GB=2] $0 [cost|load]
set -euo pipefail
export LC_ALL=C

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$root"
REPS="${REPS:-3}" SECS="${SECS:-4}" GB="${GB:-2}"
KIND="${KIND:-vhost}"
case "$KIND" in
  vhost) all=off,rules,count,block ;;
  port) all=off,rules,paths ;;
  *) echo "FAIL: KIND is vhost or port" >&2; exit 2 ;;
esac
ARMS="${ARMS:-${BASE:+base,}$all}"
CONTROL=17935 HTTP=17980 ORIGIN=17990

if [[ "${1:-cost}" == cost ]]; then
  cargo test --release --lib firewall::waf::tests::no_request_costs_much -- --ignored --nocapture
  [[ $# -eq 0 ]] || exit 0
fi

command -v oha > /dev/null || { echo "FAIL: oha is missing (cargo install oha)" >&2; exit 2; }
if [[ ! -x target/release/bore || -n "$(find src Cargo.toml -newer target/release/bore -print -quit)" ]]; then
  echo "FAIL: target/release/bore is missing or older than the source: cargo build --release" >&2
  exit 2
fi

work="$(mktemp -d)"
pids=()
stop() { for pid in "${pids[@]}"; do kill -9 "$pid" 2> /dev/null || true; done; pids=(); }
trap 'stop; rm -rf "$work"' EXIT

# An origin that is never the bottleneck: a thread for each connection.
cat > "$work/origin.rs" <<'RUST'
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

fn serve(mut stream: TcpStream) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let block = vec![b'x'; 256 * 1024];
    let mut buf = vec![0; 256 * 1024];
    loop {
        let mut len = 0;
        let end = loop {
            let read = stream.read(&mut buf[len..])?;
            if read == 0 {
                return Ok(());
            }
            len += read;
            if let Some(at) = buf[..len].windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
        let length = head.lines().find_map(|line| line.strip_prefix("content-length: ")?.parse::<usize>().ok());
        let mut left = length.unwrap_or(0).saturating_sub(len - end);
        while left > 0 {
            let read = stream.read(&mut buf)?;
            if read == 0 {
                return Ok(());
            }
            left -= read.min(left);
        }
        let size = head.strip_prefix("get /bulk/").and_then(|rest| rest.split(' ').next()?.parse::<usize>().ok());
        match size {
            Some(mut size) => {
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n")?;
                while size > 0 {
                    let some = size.min(block.len());
                    stream.write_all(&block[..some])?;
                    size -= some;
                }
            }
            None => stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")?,
        }
    }
}

fn main() {
    let listener = TcpListener::bind(std::env::args().nth(1).unwrap()).unwrap();
    for stream in listener.incoming().flatten() {
        std::thread::spawn(move || serve(stream));
    }
}
RUST
rustc -O -o "$work/origin" "$work/origin.rs"
"$work/origin" "127.0.0.1:$ORIGIN" &
origin=$!
trap 'stop; kill "$origin" 2> /dev/null; rm -rf "$work"' EXIT

printf 'base_domain: lo.test\nmode: http\n' > "$work/vhost.yml"
addresses='allow: [any]
deny: [203.0.113.0/24, 198.51.100.7]'
paths='paths:
  - { path: /admin, allow: [private] }
  - { path: /.git, deny: [any], status: 404 }'
for arm in rules count block; do
  mkdir -p "$work/$arm/vhosts" "$work/$arm/reputation"
  # 100,000 addresses, as many as the longest lists have.
  awk 'BEGIN { for (n = 0; n < 100000; n++) printf "%d.%d.%d.%d\n", 11 + n % 80, n / 256 % 256, n % 256, 7 }' \
    > "$work/$arm/reputation/attackers.txt"
  printf '%s\n' "$addresses" "$paths" > "$work/$arm/vhosts/bench.yml"
done
echo 'waf: count' >> "$work/count/vhosts/bench.yml"
echo 'waf: {core: {action: block, rules: {SizeRestrictions_BODY: count}}, known-bad-inputs: block, ip-reputation: block}' \
  >> "$work/block/vhosts/bench.yml"
mkdir -p "$work/rules/ports" "$work/paths/ports"
echo "$addresses" > "$work/rules/ports/$HTTP.yml"
printf '%s\n' "$addresses" "$paths" > "$work/paths/ports/$HTTP.yml"

cpu() { awk '{ print ($14 + $15) * 10 }' "/proc/$1/stat"; } # in ms

agent='Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36'
headers=(-H "User-Agent: $agent" -H 'Accept: text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8'
  -H 'Accept-Language: it-IT,it;q=0.9,en;q=0.8' -H 'Referer: http://bench.lo.test/list?page=2'
  -H 'Cookie: session=8f14e45fceea167a5a36dedd4bea2543; theme=dark; lang=it')
url="http://bench.lo.test:$HTTP"

run() {
  local arm=$1 bore=target/release/bore flags=()
  case "$arm" in
    base) bore="$BASE" ;;
    off) ;;
    *) flags=(--firewall-dir "$work/$arm") ;;
  esac
  local serve=(--vhost-config "$work/vhost.yml" --vhost-http-port "$HTTP")
  local offer=(vhost "127.0.0.1:$ORIGIN" --subdomain bench --id bench)
  if [[ "$KIND" == port ]]; then
    serve=(--min-port "$HTTP" --max-port "$HTTP")
    offer=(local "127.0.0.1:$ORIGIN" --port "$HTTP")
  fi
  "$bore" server --control-port "$CONTROL" "${serve[@]}" --max-conns 1024 "${flags[@]}" > "$work/server.log" 2>&1 &
  local server=$!
  pids+=("$server")
  for _ in $(seq 100); do sleep 0.05; (exec 3<> "/dev/tcp/127.0.0.1/$CONTROL") 2> /dev/null && break; done
  "$bore" "${offer[@]}" --to "127.0.0.1:$CONTROL" > "$work/client.log" 2>&1 &
  pids+=("$!")
  local resolve=(--connect-to "bench.lo.test:$HTTP:127.0.0.1:$HTTP")
  for _ in $(seq 100); do
    curl -fsS -o /dev/null "${resolve[@]}" -A x "$url/" 2> /dev/null && break
    sleep 0.05
  done
  curl -fsS -o /dev/null "${resolve[@]}" -A x "$url/" || { echo "FAILED: $arm" >&2; cat "$work"/*.log >&2; exit 1; }

  local load c before after more
  for load in 1 32 32-new; do
    c="${load%-new}" more=()
    [[ "$load" == "$c" ]] || more=(--disable-keepalive)
    before="$(cpu "$server")"
    oha --no-tui --output-format json -z "${SECS}s" -c "$c" "${more[@]}" "${headers[@]}" "${resolve[@]}" \
      "$url/products/list?category=garden&page=2&sort=price" > "$work/oha.json"
    after="$(cpu "$server")"
    python3 - "$work/oha.json" "$arm" "$load" "$((after - before))" <<'PY' | tee -a "$work/samples"
import json, sys
path, arm, c, cpu = sys.argv[1:]
found = json.load(open(path))
codes = found["statusCodeDistribution"]
assert set(codes) == {"200"}, (arm, codes)
count, times = codes["200"], found["latencyPercentiles"]
print(f"{arm} c={c} req/s {count / found['summary']['total']:.0f}")
print(f"{arm} c={c} p50_us {times['p50'] * 1e6:.1f}")
print(f"{arm} c={c} p99_us {times['p99'] * 1e6:.1f}")
print(f"{arm} c={c} server_cpu_us/req {int(cpu) * 1000 / count:.2f}")
PY
  done
  local bytes=$((GB << 30)) speed
  speed="$(curl -fsS -o /dev/null -w '%{speed_download}' "${resolve[@]}" -A x "$url/bulk/$bytes")"
  awk -v arm="$arm" -v speed="$speed" 'BEGIN { printf "%s bulk download_MB/s %.0f\n", arm, speed / 1e6 }' | tee -a "$work/samples"
  speed="$(head -c "$bytes" /dev/zero | curl -fsS -o /dev/null -w '%{speed_upload}' "${resolve[@]}" -A x \
    -H "Content-Length: $bytes" -H 'Transfer-Encoding:' -H 'Expect:' -T - "$url/upload")"
  awk -v arm="$arm" -v speed="$speed" 'BEGIN { printf "%s bulk upload_MB/s %.0f\n", arm, speed / 1e6 }' | tee -a "$work/samples"
  stop
  sleep 0.3
}

echo "$KIND on $(uname -sr), $(nproc) threads, $(date -Is); reps=$REPS secs=$SECS gb=$GB"
for rep in $(seq "$REPS"); do
  echo "── round $rep"
  for arm in ${ARMS//,/ }; do run "$arm"; done
done
python3 - "$work/samples" <<'PY'
import statistics, sys
samples, arms = {}, []
for line in open(sys.argv[1]):
    arm, load, what, value = line.split()
    samples.setdefault((load, what), {}).setdefault(arm, []).append(float(value))
    if arm not in arms:
        arms.append(arm)
print("\nmedians, and the difference from the first arm")
for (load, what), found in samples.items():
    first = statistics.median(found[arms[0]])
    cells = []
    for arm in arms:
        middle = statistics.median(found[arm])
        cells.append(f"{arm} {middle:.1f} ({(middle / first - 1) * 100:+.1f}%)" if arm != arms[0] else f"{arm} {middle:.1f}")
    print(f"{load} {what}: " + ", ".join(cells))
PY
