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
#      The loads: one visitor, 32, 32 with a new connection for every request,
#      and one large file each way. LOADS picks among them.
#
# A machine slows down as it gets hot: whoever ran first would look faster. So a
# whole round is thrown away to warm it up, and then each round goes through the
# arms the other way round. Differences are between an arm and the first one IN
# THE SAME ROUND, averaged over the rounds (an even number of them), with the
# smallest and the largest beside. Everything is on loopback with one CPU-bound
# machine at both ends: the DIFFERENCES are the result, not the numbers.
#
# Bulk numbers jump by a half when the scheduler moves things around, more so
# with cores of two kinds. PIN gives each part cores of its own: a list for the
# server, one for the client, the origin and the visitor, as in
#   PIN="0-3 4-5 6-7 8-11" LOADS=bulk REPS=10 GB=8 $0 load
#
# The programs that are released have another allocator (musl and mimalloc), and
# with that of glibc a large transfer is fast or slow by chance: it depends on
# whether its buffers are given back to the system every time. Measure the ones of
# the Docker image, with BORE and BASE:
#   docker build --target binary --output type=local,dest=/tmp/new .
#
# Usage: [KIND=port] [BASE=/path/to/bore] [ARMS=off,block] [REPS=4] [SECS=4] [GB=2] $0 [cost|load]
set -euo pipefail
export LC_ALL=C

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$root"
REPS="${REPS:-4}" SECS="${SECS:-4}" GB="${GB:-2}"
KIND="${KIND:-vhost}" LOADS="${LOADS:-1 32 32-new bulk}"
for_server=() for_client=() for_origin=() for_visitor=()
if [[ -n "${PIN:-}" ]]; then
  read -r one two three four <<< "$PIN"
  for_server=(taskset -c "$one") for_client=(taskset -c "$two") for_origin=(taskset -c "$three") for_visitor=(taskset -c "$four")
fi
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
BORE="${BORE:-target/release/bore}"
if [[ ! -x "$BORE" || -n "$(find src Cargo.toml -newer "$BORE" -print -quit)" ]]; then
  echo "FAIL: $BORE is missing or older than the source: cargo build --release" >&2
  exit 2
fi

work="$(mktemp -d)"
pids=()
stop() { for pid in "${pids[@]}"; do { kill -9 "$pid" && wait "$pid"; } 2> /dev/null || true; done; pids=(); }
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
"${for_origin[@]}" "$work/origin" "127.0.0.1:$ORIGIN" &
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
  local arm=$1 bore="$BORE" flags=()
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
  "${for_server[@]}" "$bore" server --control-port "$CONTROL" "${serve[@]}" --max-conns 1024 "${flags[@]}" > "$work/server.log" 2>&1 &
  local server=$!
  pids+=("$server")
  for _ in $(seq 100); do sleep 0.05; (exec 3<> "/dev/tcp/127.0.0.1/$CONTROL") 2> /dev/null && break; done
  "${for_client[@]}" "$bore" "${offer[@]}" --to "127.0.0.1:$CONTROL" > "$work/client.log" 2>&1 &
  pids+=("$!")
  local resolve=(--connect-to "bench.lo.test:$HTTP:127.0.0.1:$HTTP")
  for _ in $(seq 100); do
    curl -fsS -o /dev/null "${resolve[@]}" -A x "$url/" 2> /dev/null && break
    sleep 0.05
  done
  curl -fsS -o /dev/null "${resolve[@]}" -A x "$url/" || { echo "FAILED: $arm" >&2; cat "$work"/*.log >&2; exit 1; }

  local load c before after more
  for load in $LOADS; do
    [[ "$load" != bulk ]] || continue
    c="${load%-new}" more=()
    [[ "$load" == "$c" ]] || more=(--disable-keepalive)
    before="$(cpu "$server")"
    "${for_visitor[@]}" oha --no-tui --output-format json -z "${SECS}s" -c "$c" "${more[@]}" "${headers[@]}" "${resolve[@]}" \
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
  if [[ " $LOADS " == *" bulk "* ]]; then bulk "$arm" "$server" "${resolve[@]}"; fi
  stop
  sleep 0.3
}

# One large file from the origin, and one to it.
bulk() {
  local arm=$1 server=$2 resolve=("${@:3}") bytes=$((GB << 30)) speed before
  before="$(cpu "$server")"
  speed="$("${for_visitor[@]}" curl -fsS -o /dev/null -w '%{speed_download}' "${resolve[@]}" -A x "$url/bulk/$bytes")"
  moved download
  before="$(cpu "$server")"
  speed="$(head -c "$bytes" /dev/zero | "${for_visitor[@]}" curl -fsS -o /dev/null -w '%{speed_upload}' "${resolve[@]}" -A x \
    -H "Content-Length: $bytes" -H 'Transfer-Encoding:' -H 'Expect:' -T - "$url/upload")"
  moved upload
}

# The speed of a large file, and what each GB of it cost the server.
moved() {
  awk -v at="$arm bulk $1" -v speed="$speed" -v cpu="$(($(cpu "$server") - before))" -v gb="$GB" 'BEGIN {
    printf "%s_MB/s %.0f\n%s_server_cpu_ms/GB %.1f\n", at, speed / 1e6, at, cpu / gb }' | tee -a "$work/samples"
}

echo "$KIND on $(uname -sr), $(nproc) threads, $(date -Is); reps=$REPS secs=$SECS gb=$GB"
IFS=, read -ra order <<< "$ARMS"
for rep in $(seq 0 "$REPS"); do
  if [[ "$rep" == 1 ]]; then rm "$work/samples"; fi
  if [[ "$rep" == 0 ]]; then echo "── to warm up, not counted"; else echo "── round $rep"; fi
  for arm in "${order[@]}"; do run "$arm"; done
  mapfile -t order < <(printf '%s\n' "${order[@]}" | tac)
done
python3 - "$work/samples" "$ARMS" <<'PY'
import statistics, sys
samples, arms = {}, sys.argv[2].split(",")
for line in open(sys.argv[1]):
    arm, load, what, value = line.split()
    samples.setdefault((load, what), {}).setdefault(arm, []).append(float(value))
print(f"\nmedians, and the difference from '{arms[0]}' in the same round: average, smallest and largest")
for (load, what), found in samples.items():
    print(f"{load} {what}")
    for arm in arms:
        ratios = [one / first for one, first in zip(found[arm], found[arms[0]])]
        mean, low, high = ((r - 1) * 100 for r in (statistics.geometric_mean(ratios), min(ratios), max(ratios)))
        spread = "" if arm == arms[0] else f"{mean:+7.1f}%   ({low:+.1f} .. {high:+.1f})"
        print(f"    {arm:6} {statistics.median(found[arm]):10.1f} {spread}")
PY
