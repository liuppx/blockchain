#!/usr/bin/env bash
# zhixing — one-command local single-node network + block explorer.
#
#   ./cmd            # start (build if needed) → node + explorer, print URLs
#   ./cmd up         # same as ./cmd
#   ./cmd status     # chain height / supply via RPC
#   ./cmd logs       # tail the node log
#   ./cmd down       # stop node + explorer
#   ./cmd reset      # stop + wipe .localnet (fresh chain + new keys)
#
# Single validator (id 21, quorum 1 ⇒ self-commits), heartbeat blocks so height ticks with
# no load. State in .localnet/ (gitignored). RPC :9221, metrics :9121, explorer :8080.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
BIN="$ROOT/node/target/release/node"
D="$ROOT/.localnet"
PW="localdev"                 # local-only keystore password (never for production)
RPC_PORT=9221; METRICS_PORT=9121; P2P_PORT=9021; EXPLORER_PORT=8080
export ZHIXING_KEYSTORE_PASSWORD="$PW"

build() {
  if [ ! -x "$BIN" ]; then echo "building release binary (first run)…"; (cd "$ROOT/node" && cargo build --release); fi
}

mint_seed() { "$BIN" keygen --out "$1" | awk '$1=="pubkey"{print $2}'; }  # plaintext seed (for encode-*)

# 领域编号列表:读词表(tools/explorer/public/ns/v1/domains.jsonld)。
# 领域名称只在词表里定义,链上只有编号——加领域不用改这里。
domain_ids() {
  python3 - "$ROOT/tools/explorer/public/ns/v1/domains.jsonld" <<'PYEOF' 2>/dev/null || echo "1, 2"
import json, sys
try:
    with open(sys.argv[1], encoding="utf-8") as f:
        scheme = json.load(f)
    ids = sorted(int(c["notation"]) for c in scheme.get("concepts", []) if c.get("notation") is not None)
    print(", ".join(str(i) for i in ids) if ids else "1, 2")
except Exception:
    print("1, 2")
PYEOF
}

# 草稿目录 → 领域编号,同样读词表(每个领域的 drafts 字段)。
# 与 domain_ids 分开:这个是"哪个领域的草稿在哪个目录",那是本地约定。
domain_drafts() {
  python3 - "$ROOT/tools/explorer/public/ns/v1/domains.jsonld" <<'PYEOF' 2>/dev/null || echo "llm:1 fitness:2"
import json, sys
try:
    with open(sys.argv[1], encoding="utf-8") as f:
        scheme = json.load(f)
    out = []
    for c in scheme.get("concepts", []):
        d, n = c.get("drafts"), c.get("notation")
        if d and n is not None:
            out.append(f"{d}:{n}")
    print(" ".join(out) if out else "llm:1 fitness:2")
except Exception:
    print("llm:1 fitness:2")
PYEOF
}

gen() {
  mkdir -p "$D/keys" "$D/data"; chmod 700 "$D"
  echo "generating single-node genesis + config in .localnet/ …"
  # Accounts as plaintext seed files so ./cmd can author+sign ops (encode-* need a seed).
  # Account 1 is ALSO the sole validator (produces blocks) and the sole reviewer — a single
  # local party controls everything, so its vote carries 100% stake + reputation weight
  # (after `./cmd bond`), letting a governance proposal actually PASS. Accounts 2/3 are
  # ordinary contributors (submit knowledge).
  local a1 a2 a3; a1="$(mint_seed "$D/keys/acct1.seed")"; a2="$(mint_seed "$D/keys/acct2.seed")"; a3="$(mint_seed "$D/keys/acct3.seed")"
  {
    echo "# local single-node dev genesis (M200 calibration values)"
    echo "base_emission_micro    = 8000000"
    echo "decay_half_life_blocks = 0"
    echo "slash_bps              = 10000"
    echo "timestamp_days         = 0.0"
    for pk in "$a1:1" "$a2:2" "$a3:3"; do
      echo; echo "[[accounts]]"; echo "id = ${pk##*:}"; echo "balance_micro = 30000000"; echo "pubkey_hex = \"${pk%%:*}\""
    done
    echo; echo "[[reviewers]]"; echo "id = 1"; echo "weight = 1.0"   # account 1 = sole reviewer (reputation weight)
    echo; echo "[[validators]]"; echo "id = 1"; echo "pubkey_hex = \"$a1\""; echo "power = 1"  # account 1 = sole validator
    # K6: knowledge units (testnet stage 1). The domain list comes from the vocabulary
    # (tools/explorer/public/ns/v1/domains.jsonld — the one place domain names are defined),
    # so a new domain needs no change here. The legacy ΔK path stays ON locally because
    # `./cmd submit` and the governance demo still use it; the testnet genesis turns it off.
    # Short probation / invite cooldown so the demo is quick.
    local doms; doms="$(domain_ids)"
    echo; echo "[knowledge]"; echo "domains = [$doms]"; echo "legacy_submissions = true"
    echo "probation_blocks = ${LOCAL_PROBATION_BLOCKS:-5}"; echo "invite_cooldown_blocks = 2"
  } > "$D/genesis.toml"
  {
    echo "genesis = \"$D/genesis.toml\""
    echo; echo "[node]"; echo "id = 1"; echo "listen = \"127.0.0.1:$P2P_PORT\""; echo "data_dir = \"$D/data\""
    echo; echo "[validator]"; echo "enabled = true"; echo "seed_hex = \"$(cat "$D/keys/acct1.seed")\""  # node runs account 1's key
    echo; echo "[consensus]"; echo "block_interval_ms = 1000"; echo "create_empty_blocks = true"
    echo; echo "[metrics]"; echo "enabled = true"; echo "listen = \"127.0.0.1:$METRICS_PORT\""; echo "enable_tls = false"
    echo; echo "[rpc]"; echo "enabled = true"; echo "listen = \"127.0.0.1:$RPC_PORT\""; echo "enable_tls = false"
  } > "$D/node.toml"
  "$BIN" check-config --config "$D/node.toml" >/dev/null && echo "  check-config ok"
  "$BIN" genesis-hash --config "$D/node.toml" | sed 's/^/  /'
}

running() { [ -f "$1" ] && kill -0 "$(cat "$1")" 2>/dev/null; }

up() {
  build
  [ -f "$D/node.toml" ] || gen
  if running "$D/node.pid"; then echo "node already running (pid $(cat "$D/node.pid"))";
  else
    nohup "$BIN" run --config "$D/node.toml" >> "$D/node.log" 2>&1 &
    echo $! > "$D/node.pid"; echo "node started (pid $!)  log: .localnet/node.log"
  fi
  if command -v node >/dev/null 2>&1; then
    if running "$D/explorer.pid"; then echo "explorer already running (pid $(cat "$D/explorer.pid"))";
    else
      mkdir -p "$D/bodies"   # 正文仓库:./cmd knowledge 用 --store 写入这里,浏览器从 /bodies/<哈希> 读取
      # 本地开发链的正文上传令牌(浏览器"写新单元"要用;本地浏览器服务只监听 127.0.0.1)
      PORT="$EXPLORER_PORT" NODE_RPC="http://127.0.0.1:$RPC_PORT" BODY_DIR="$D/bodies" BODY_TOKEN="local-dev-token" \
        nohup node "$ROOT/tools/explorer/server.js" >> "$D/explorer.log" 2>&1 &
      echo $! > "$D/explorer.pid"; echo "explorer started (pid $!)"
    fi
    echo
    echo "  explorer : http://localhost:$EXPLORER_PORT"
    echo "  写入令牌 : local-dev-token   (仅本地开发链;浏览器「我的身份」里填写)"
  else
    echo "  (node.js not found — open tools/explorer/public/index.html and set RPC to http://127.0.0.1:$RPC_PORT)"
  fi
  echo "  node RPC : http://127.0.0.1:$RPC_PORT   (try: ./cmd status)"
  echo "  metrics  : http://127.0.0.1:$METRICS_PORT/metrics"
}

down() {
  for role in explorer node; do
    local pf="$D/$role.pid"
    if running "$pf"; then kill -TERM "$(cat "$pf")" 2>/dev/null || true
      for _ in $(seq 1 50); do running "$pf" || break; sleep 0.1; done
      echo "$role stopped"
    fi
    rm -f "$pf"
  done
}

status() {
  if ! running "$D/node.pid"; then echo "node not running (./cmd up)"; exit 1; fi
  local h; h="$(curl -s --max-time 2 "http://127.0.0.1:$RPC_PORT/height" || true)"
  local s; s="$(curl -s --max-time 2 "http://127.0.0.1:$RPC_PORT/supply" || true)"
  echo "height : $h"
  echo "supply : $s"
}

# Author + submit an ACCEPTED knowledge submission from a contributor account (default 2),
# reviewed by reviewer 1 (account 1). The explorer then shows real content: a non-empty block
# → a minted cNFT + a cognitive-graph node + the author's earnings. Embedding is a unit vector
# that rotates by nonce to stay novel (novelty drives ΔK > 0 ⇒ accept).
submit() {
  running "$D/node.pid" || { echo "node not running (./cmd up)"; exit 1; }
  local acct="${1:-2}"; local seed="$D/keys/acct${acct}.seed"
  [ -f "$seed" ] || { echo "no seed for account $acct (./cmd reset to regenerate)"; exit 1; }
  local nf="$D/nonce.$acct"; local n; n="$(cat "$nf" 2>/dev/null || echo 0)"
  local dim=$(( n % 8 )); local emb=""
  for i in 0 1 2 3 4 5 6 7; do [ "$i" = "$dim" ] && emb="$emb${emb:+,}1" || emb="$emb${emb:+,}0"; done
  "$BIN" encode-tx --key-file "$seed" --out "$D/tx.bin" --author "$acct" --domain 1 \
    --embedding "$emb" --review 1:0.9 \
    --repl-success 3 --repl-total 3 --timestamp-days 1.0 --stake 2000000 --fee 0 --nonce "$n" >/dev/null
  if "$BIN" submit-tx --config "$D/node.toml" --tx "$D/tx.bin"; then
    echo $((n + 1)) > "$nf"
    echo "→ submitted from account $acct (nonce $n). Watch http://localhost:$EXPLORER_PORT —"
    echo "  within a block or two: a new tx, a minted cNFT, and a cognitive-graph node."
  else
    echo "submit failed (is the RPC up? ./cmd status)"; exit 1
  fi
}

# M229: bond stake from an account (default 1) via POST /stake, so its governance vote carries
# stake weight. Account 1 is the sole validator+reviewer, so after bonding its single yes vote
# meets both thresholds (>2/3 stake AND >1/2 reputation) → a proposal can actually PASS.
bond() {
  running "$D/node.pid" || { echo "node not running (./cmd up)"; exit 1; }
  local acct="${1:-1}"; local amount="${2:-5000000}"; local seed="$D/keys/acct${acct}.seed"
  [ -f "$seed" ] || { echo "no seed for account $acct"; exit 1; }
  "$BIN" encode-stakeop --key-file "$seed" --out "$D/stake.bin" --account "$acct" --kind bond --amount "$amount" >/dev/null
  "$BIN" rpc --config "$D/node.toml" --path /stake --post "$D/stake.bin"
  echo "→ account $acct bonded $amount µ\$COG. (See the explorer Validators/Supply pages.)"
}

# M230: unbond stake from an account (default 1) via POST /stake. The amount leaves active
# bonds and enters the unbonding queue, released after the cooldown (UNBONDING_PERIOD blocks).
# Watch the explorer Staking page: the entry shows mature_height and counts down to "matured".
unbond() {
  running "$D/node.pid" || { echo "node not running (./cmd up)"; exit 1; }
  local acct="${1:-1}"; local amount="${2:-2000000}"; local seed="$D/keys/acct${acct}.seed"
  [ -f "$seed" ] || { echo "no seed for account $acct"; exit 1; }
  "$BIN" encode-stakeop --key-file "$seed" --out "$D/stake.bin" --account "$acct" --kind unbond --amount "$amount" >/dev/null
  "$BIN" rpc --config "$D/node.toml" --path /stake --post "$D/stake.bin"
  echo "→ account $acct unbonding $amount µ\$COG. (See the explorer Staking page — it enters the"
  echo "  unbonding queue and matures after the cooldown.)"
}

# M228/M229: governance demo. propose/vote author+sign a gov op (encode-gov-*) and POST it to
# the node's /gov/* endpoint; gov shows the live proposal list. A proposal PASSES when its
# yes votes clear >2/3 stake AND >1/2 reputation: run `./cmd bond` once (account 1 — the sole
# validator+reviewer — bonds stake), then vote yes before it matures. Without bonding, total
# bonded stake is 0 and no proposal can pass (correct, safe governance behavior).
gov_submit() {  # $1=endpoint-path  $2=opfile  $3=nonce-file
  local out; out="$("$BIN" rpc --config "$D/node.toml" --path "$1" --post "$2" 2>&1)"; echo "$out"
  # success returns the op hash (bare 64-hex in text, or {"hash":…} in json); bump nonce then.
  if echo "$out" | grep -qiE '[0-9a-f]{64}|"hash"'; then
    echo $(( $(cat "$3" 2>/dev/null || echo 0) + 1 )) > "$3"
  fi
}
propose() {
  running "$D/node.pid" || { echo "node not running (./cmd up)"; exit 1; }
  local acct="${1:-1}"; local param="${2:-base_emission=9000000}"; local period="${3:-5}"
  local seed="$D/keys/acct${acct}.seed"; [ -f "$seed" ] || { echo "no seed for account $acct"; exit 1; }
  local nf="$D/nonce.$acct"; local n; n="$(cat "$nf" 2>/dev/null || echo 0)"
  "$BIN" encode-gov-proposal --key-file "$seed" --out "$D/gov.bin" --proposer "$acct" \
    --param "$param" --voting-period "$period" --nonce "$n" >/dev/null
  gov_submit /gov/proposal "$D/gov.bin" "$nf"
  echo "→ proposal from account $acct ($param, voting_period=$period). It registers on the next"
  echo "  block; see the explorer Governance page or ./cmd gov. To pass: ./cmd bond (once), then"
  echo "  ./cmd vote 1 <id> true before it matures (account 1 carries 100% stake+reputation)."
}
vote() {
  running "$D/node.pid" || { echo "node not running (./cmd up)"; exit 1; }
  local acct="${1:-1}"; local pid="${2:-}"; local approve="${3:-true}"
  [ -n "$pid" ] || { echo "usage: ./cmd vote [acct] <proposal-id> [true|false]"; exit 1; }
  local seed="$D/keys/acct${acct}.seed"; local nf="$D/nonce.$acct"; local n; n="$(cat "$nf" 2>/dev/null || echo 0)"
  "$BIN" encode-gov-vote --key-file "$seed" --out "$D/gov.bin" --proposal-id "$pid" \
    --voter "$acct" --approve "$approve" --nonce "$n" >/dev/null
  gov_submit /gov/vote "$D/gov.bin" "$nf"
  echo "→ vote ($approve) on proposal $pid from account $acct."
}
gov() { curl -s --max-time 2 "http://127.0.0.1:$RPC_PORT/proposals" || true; echo; }

# K6: knowledge units. `knowledge` imports one pilot domain's drafts, authored by account 1,
# storing bodies content-addressed in .localnet/bodies; `kverify` records a verification;
# `units` lists units with their effective credibility (bps, 10000 = 1.0) and bottleneck.
#
#   ./cmd knowledge          # 导入全部领域
#   ./cmd knowledge fitness  # 只导入运动健身(领域 2)
#   ./cmd knowledge physics  # 只导入物理(域 4;基础学科层的草稿在 base-science/physics/)
#
# 领域编号与草稿目录名都读词表(tools/explorer/public/ns/v1/domains.jsonld):
# 加领域不用改这里,词表里加一个概念就行。
knowledge() {
  running "$D/node.pid" || { echo "node not running (./cmd up)"; exit 1; }
  local only="${1:-}"
  local one
  for one in $(domain_drafts); do
    local dir="${one%%:*}" dom="${one##*:}"
    # drafts 是路径(如 base-science/physics),而 ./cmd knowledge <参数> 给的是
    # **目录名**(physics)。两边都要能对上,所以两个名字都认。
    local base="${dir##*/}"
    if [ -n "$only" ] && [ "$only" != "$dir" ] && [ "$only" != "$base" ]; then continue; fi
    [ -d "$ROOT/docs/pilot/$dir" ] || continue
    echo "== 导入领域 $dom($dir)"
    python3 "$ROOT/tools/kimport.py" --dir "$ROOT/docs/pilot/$dir" --domain "$dom" \
      --config "$D/node.toml" --rpc "http://127.0.0.1:$RPC_PORT" --key "1=$D/keys/acct1.seed" \
      --store "$D/bodies" --map "$D/kimport-$dir.json" --bin "$BIN"
  done
}
kverify() {  # $1=account $2=unit $3=version $4=pass|needs-revision
  running "$D/node.pid" || { echo "node not running (./cmd up)"; exit 1; }
  local acct="${1:-2}" unit="${2:-}" ver="${3:-1}" verdict="${4:-pass}"
  [ -n "$unit" ] || { echo "usage: ./cmd kverify [acct] <unit> [version] [pass|needs-revision]"; exit 1; }
  local n; n="$(curl -s -H 'Accept: application/json' "http://127.0.0.1:$RPC_PORT/account/$acct" | sed -E 's/.*"nonce":"([0-9]+)".*/\1/')"
  "$BIN" encode-knowledge-op --key-file "$D/keys/acct${acct}.seed" --out "$D/kop.bin" --actor "$acct" --nonce "$n" \
    --action verify --unit "$unit" --version "$ver" --verdict "$verdict" >/dev/null
  "$BIN" rpc --config "$D/node.toml" --path /knowledge --post "$D/kop.bin"
  echo "→ account $acct verified unit $unit v$ver: $verdict (see ./cmd units after the next block)"
}
units() { curl -s --max-time 2 "http://127.0.0.1:$RPC_PORT/units" || true; echo; }

case "${1:-up}" in
  up|"") up ;;
  down) down ;;
  reset) down; rm -rf "$D"; echo "wiped .localnet" ;;
  status) status ;;
  submit) submit "${2:-2}" ;;
  bond) bond "${2:-1}" "${3:-5000000}" ;;
  unbond) unbond "${2:-1}" "${3:-2000000}" ;;
  propose) propose "${2:-1}" "${3:-base_emission=9000000}" "${4:-5}" ;;
  vote) vote "${2:-1}" "${3:-}" "${4:-true}" ;;
  gov) gov ;;
  knowledge) knowledge "${2:-}" ;;
  kverify) kverify "${2:-2}" "${3:-}" "${4:-1}" "${5:-pass}" ;;
  units) units ;;
  logs) tail -f "$D/node.log" ;;
  *) echo "usage: ./cmd [up|down|reset|status|submit [acct]|bond [acct amount]|unbond [acct amount]|propose [acct param period]|vote [acct id approve]|gov|knowledge [domain]|kverify [acct unit ver verdict]|units|logs]" >&2; exit 2 ;;
esac
