#!/usr/bin/env bash
# M210: generate a local multi-validator testnet — encrypted keystores, one shared
# genesis.toml (M200 calibration values), and a hardened per-node config — then
# run `check-config` + `genesis-hash` on every node and require the identity to
# match. This scripts exactly the manual steps of docs/DEPLOYMENT.md §2–§4 so the
# §11 checklist item "genesis 参数经测试网实测反校" has a reproducible starting point.
#
#   testnet/gen.sh [-n VALIDATORS] [-a ACCOUNTS] [--members FILE] [--drill] [--force]
#
#   --members FILE  build the genesis accounts from a member list (testnet/members.example.toml):
#                   each member generated their OWN key and sent only the public key, so no
#                   account keystores are created here. Ids 1..N in file order. See testnet/MEMBERS.md.
#   --drill         short probation / invite cooldown (60 / 30 blocks) for quick rehearsals;
#                   the default is the real testnet timing (7 days / 1 day at 1 block/s).
#   --upgrade NAME=HEIGHT
#                   schedule a height-activated protocol upgrade (genesis `[[upgrades]]`; repeatable).
#                   It does not change the genesis hash — `genesis-hash` prints it on its own line.
#   --domain ID=HEIGHT
#                   schedule a domain addition (genesis `[[domains]] id = N height = H`; repeatable).
#                   Adding a domain is DATA, not code: no new build is needed. It does not
#                   change the genesis hash — `genesis-hash` prints it on its own line.
#   --economy-cadence PERIOD,LOCK,TOPUP
#                   blocks per settlement / lock / verifier top-up for knowledge-economy-v1
#                   (default 86400,15552000,259200 = 1 day / 180 days / 3 days). Drills use short ones.
#
# TESTNET_OUT=DIR redirects all output (default testnet/out). Use it for drills so the
# existing testnet/out (keystores!) is never touched.
#
# Everything lands in testnet/out/ (gitignored: it holds keystores + the password).
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
BIN="$ROOT/node/target/release/node"
OUT="${TESTNET_OUT:-$HERE/out}"   # 演练可指到别处,不碰 testnet/out

N=4          # validators (ids 21..)  — ≥4 tolerates 1 Byzantine (3f+1, f=1)
ACCOUNTS=3   # funded accounts (ids 1..) — tx authors for load / calibration
FORCE=0
SIGNER_IDS=""   # M219: comma-separated validator ids to run behind a remote `node signer`
PERMISSIONED=0  # M236: --permissioned ⇒ genesis-pinned mTLS + RFC5705 channel binding
MEMBERS=""      # K7: --members FILE ⇒ genesis accounts from a member list (members hold their own keys)
PROBATION_BLOCKS=604800      # 7 days at 1 block/s (VISION §4d; sim round 3: newcomer weight starts near zero)
INVITE_COOLDOWN_BLOCKS=86400 # 1 day: each member invites at most one person per day
UPGRADES=()                  # --upgrade NAME=HEIGHT (repeatable)
DOMAINS=()                   # --domain ID=HEIGHT (repeatable)
CADENCE=""                   # --economy-cadence PERIOD,LOCK,TOPUP
while [ $# -gt 0 ]; do
  case "$1" in
    -n) N="$2"; shift 2 ;;
    -a) ACCOUNTS="$2"; shift 2 ;;
    --signer) SIGNER_IDS="$2"; shift 2 ;;
    --permissioned) PERMISSIONED=1; shift ;;
    --members) MEMBERS="$2"; shift 2 ;;
    --drill) PROBATION_BLOCKS=60; INVITE_COOLDOWN_BLOCKS=30; shift ;;
    --upgrade) UPGRADES+=("$2"); shift 2 ;;
    --domain) DOMAINS+=("$2"); shift 2 ;;
    --economy-cadence) CADENCE="$2"; shift 2 ;;
    --force) FORCE=1; shift ;;
    *) echo "usage: $0 [-n VALIDATORS] [-a ACCOUNTS] [--signer id1,id2,...] [--permissioned] [--members FILE] [--drill] [--upgrade NAME=H] [--domain ID=H] [--economy-cadence P,L,T] [--force]" >&2; exit 2 ;;
  esac
done
if [ "$N" -lt 4 ]; then echo "need at least 4 validators (BFT 3f+1)" >&2; exit 2; fi

# M219: is validator `$1` configured to sign via a remote `node signer`?
is_signer_id() {
  case ",$SIGNER_IDS," in *",$1,"*) return 0 ;; *) return 1 ;; esac
}

if [ -e "$OUT" ]; then
  if [ "$FORCE" = 1 ]; then rm -rf "$OUT"; else
    echo "$OUT exists — pass --force to regenerate (this DESTROYS the keystores)" >&2; exit 1
  fi
fi
mkdir -p "$OUT/keys"
chmod 700 "$OUT" "$OUT/keys"

if [ ! -x "$BIN" ]; then
  echo "building release binary…"
  (cd "$ROOT/node" && cargo build --release)
fi

rand_hex() { # 32 hex chars, portable (openssl → /dev/urandom fallback)
  if command -v openssl >/dev/null 2>&1; then openssl rand -hex 16
  else head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n'; fi
}

# One keystore password for the whole testnet (production: one per validator,
# injected via systemd EnvironmentFile). Honoured by keygen --encrypt and node run.
PW="${ZHIXING_KEYSTORE_PASSWORD:-$(rand_hex)}"
printf '%s' "$PW" > "$OUT/password"; chmod 600 "$OUT/password"
export ZHIXING_KEYSTORE_PASSWORD="$PW"

METRICS_TOKEN="$(rand_hex)"
RPC_TOKEN="$(rand_hex)"
{ echo "METRICS_TOKEN=$METRICS_TOKEN"; echo "RPC_TOKEN=$RPC_TOKEN"; } > "$OUT/tokens.env"
chmod 600 "$OUT/tokens.env"

# keygen --encrypt prints "pubkey <hex>" — harvest it, never touch the keystore.
mint_key() { # $1 = keystore path  → echoes pubkey hex
  "$BIN" keygen --encrypt --out "$1" | awk '$1=="pubkey"{print $2}'
}

# K7: parse + validate the member list up front (fail before any key is minted). Emits
# "id<TAB>focus<TAB>pubkey<TAB>name" lines; ids are 1..N in file order.
MEMBER_ROWS=""
if [ -n "$MEMBERS" ]; then
  [ -f "$MEMBERS" ] || { echo "member list not found: $MEMBERS" >&2; exit 1; }
  MEMBER_ROWS="$(python3 -I - "$MEMBERS" "$ROOT/tools/explorer/public/ns/v1/domains.jsonld" <<'PYEOF'
import json, re, sys, tomllib
data = tomllib.load(open(sys.argv[1], "rb"))
# focus 的取值 = 词表里各领域的草稿目录名。加领域不用改这里:词表加一个概念就行。
with open(sys.argv[2], encoding="utf-8") as f:
    scheme = json.load(f)
FOCUS = {c["drafts"] for c in scheme.get("concepts", []) if c.get("drafts")}
if not FOCUS:
    FOCUS = {"llm", "fitness", "education"}
ms = data.get("members", [])
if not ms:
    sys.exit("member list has no [[members]] entries")
seen = set()
for i, m in enumerate(ms, 1):
    name, pk = m.get("name", "").strip(), m.get("pubkey", "").strip().lower()
    if not name:
        sys.exit(f"member #{i}: name is required")
    # focus 可以是单个方向,也可以是列表(一个人可以负责多个领域)。
    # focus 的取值来自词表(各领域的 drafts 目录名),加领域不用改这里。
    focus = m.get("focus", "")
    if isinstance(focus, str):
        focus = [f.strip() for f in focus.split(",") if f.strip()]
    elif isinstance(focus, list):
        focus = [str(f).strip() for f in focus if str(f).strip()]
    else:
        sys.exit(f"member #{i} ({name}): focus must be a string or a list")
    if not focus:
        sys.exit(f"member #{i} ({name}): focus is required")
    for f in focus:
        if f not in FOCUS:
            sys.exit(f"member #{i} ({name}): focus must be one of {sorted(FOCUS)}, got {f!r}")
    focus = ",".join(focus)
    if not re.fullmatch(r"[0-9a-f]{64}", pk):
        sys.exit(f"member #{i} ({name}): pubkey must be 64 hex chars (the line `pubkey ...` printed by keygen)")
    if pk in seen:
        sys.exit(f"member #{i} ({name}): duplicate pubkey")
    seen.add(pk)
    print(f"{i}\t{focus}\t{pk}\t{name}")
PYEOF
)" || exit 1
fi

GEN="$OUT/genesis.toml"
{
  echo "# zhixing testnet genesis — shared by every node, byte-identical."
  echo "# Params: M200 calibration (sim/CALIBRATION.md). Tune via on-chain governance later."
  echo "base_emission_micro    = 8000000"
  echo "decay_half_life_blocks = 0"
  echo "slash_bps              = 10000"
  echo "max_validator_power_bps = 3333   # M235 §10.11: no new validator may exceed 1/3 of power"
  echo "timestamp_days         = 0.0"
  echo
  if [ -n "$MEMBER_ROWS" ]; then
    # Founding community (C6): members' own public keys. No balance is needed — knowledge ops
    # carry no fee and mint nothing. No legacy reviewers (the ΔK path is off on the testnet).
    while IFS=$'\t' read -r mid focus pk name; do
      echo "# member $mid · $focus"
      echo "[[accounts]]"; echo "id = $mid"; echo "balance_micro = 0"; echo "pubkey_hex = \"$pk\""; echo
    done <<< "$MEMBER_ROWS"
  else
    for ((i = 1; i <= ACCOUNTS; i++)); do
      pk="$(mint_key "$OUT/keys/acct$i.json")"
      echo "[[accounts]]"; echo "id = $i"; echo "balance_micro = 30000000"; echo "pubkey_hex = \"$pk\""; echo
    done
    for ((i = 1; i <= ACCOUNTS; i++)); do
      echo "[[reviewers]]"; echo "id = $((9 + i))"; echo "weight = 1.0"; echo
    done
  fi
  for ((i = 1; i <= N; i++)); do
    id=$((20 + i))
    pk="$(mint_key "$OUT/keys/val$id.json")"
    echo "[[validators]]"; echo "id = $id"; echo "pubkey_hex = \"$pk\""; echo "power = 1"; echo
  done
  # K7 (testnet stage 1): knowledge units. Domains 1 = LLM app dev, 2 = fitness. The legacy ΔK
  # submission path is OFF on the testnet (self-reported embeddings are gameable, VISION Q7).
  # Genesis members are established at once (the founding community); members invited later
  # serve the probation. Default timing is the real one; --drill shortens it for rehearsals.
  echo "[knowledge]"; echo "domains = [1, 2]"; echo "legacy_submissions = false"
  echo "probation_blocks = $PROBATION_BLOCKS"; echo "invite_cooldown_blocks = $INVITE_COOLDOWN_BLOCKS"
  # Height-activated upgrades (node/src/upgrade.rs). Not part of the genesis hash.
  for u in ${UPGRADES[@]+"${UPGRADES[@]}"}; do
    case "$u" in *=*) ;; *) echo "--upgrade expects NAME=HEIGHT, got: $u" >&2; exit 2 ;; esac
    echo; echo "[[upgrades]]"; echo "name = \"${u%%=*}\""; echo "height = ${u#*=}"
    if [ "${u%%=*}" = "knowledge-economy-v1" ] && [ -n "$CADENCE" ]; then
      IFS=, read -r cp cl ct <<< "$CADENCE"
      echo "period_blocks = $cp"; echo "lock_blocks = $cl"; echo "topup_blocks = $ct"
    fi
  done
  # Height-activated domain additions (genesis `[[domains]]`). Not part of the genesis hash.
  for d in ${DOMAINS[@]+"${DOMAINS[@]}"}; do
    case "$d" in *=*) ;; *) echo "--domain expects ID=HEIGHT, got: $d" >&2; exit 2 ;; esac
    echo; echo "[[domains]]"; echo "id = ${d%%=*}"; echo "height = ${d#*=}"
  done
} > "$GEN"
# Off-chain member registry (names never go on chain): id ↔ name ↔ focus.
if [ -n "$MEMBER_ROWS" ]; then
  { echo "# 成员名单(链下记录,不上链)"; echo; echo "| id | 称呼 | 方向 | 公钥 |"; echo "|---|---|---|---|"
    while IFS=$'\t' read -r mid focus pk name; do echo "| $mid | $name | $focus | \`$pk\` |"; done <<< "$MEMBER_ROWS"
  } > "$OUT/members.md"
fi
chmod 600 "$OUT"/keys/*.json 2>/dev/null || true

# Per-node config (DEPLOYMENT.md §4/§5). Ports: p2p 90<id>, metrics 91<id>, rpc 92<id>.
for ((i = 1; i <= N; i++)); do
  id=$((20 + i)); d="$OUT/n$id"; mkdir -p "$d/data"
  {
    echo "genesis = \"$GEN\""
    echo
    echo "[node]"; echo "id = $id"; echo "listen = \"127.0.0.1:90$id\""; echo "data_dir = \"$d/data\""
    for ((j = 1; j <= N; j++)); do
      pid=$((20 + j)); [ "$pid" = "$id" ] && continue
      echo; echo "[[peers]]"; echo "id = $pid"; echo "addr = \"127.0.0.1:90$pid\""
    done
    echo
    echo "[validator]"; echo "enabled = true"
    if is_signer_id "$id"; then
      # M219: key lives in an out-of-process `node signer`; this node holds none on disk.
      # up.sh starts the signer (keys/val<id>.json) on this socket before the node.
      sock="/tmp/zxsig-$id-$RANDOM.sock"
      echo "$sock" > "$d/signer.socket"
      echo "$id" >> "$OUT/signers.txt"
      echo "[validator.signer]"; echo "socket = \"$sock\""; echo "timeout_ms = 1000"
    else
      echo "encrypted_keystore_path = \"$OUT/keys/val$id.json\""
    fi
    echo
    echo "[consensus]"; echo "block_interval_ms = 1000"
    echo "# Heartbeat blocks so convergence is observable with no load; production: false."
    echo "create_empty_blocks = true"
    echo
    echo "[network]  # DEPLOYMENT.md §5 hardening on, as in production"
    echo "enable_tls = true"; echo "require_peer_auth = true"; echo "max_inbound_connections = 64"
    if [ "$PERMISSIONED" = 1 ]; then
      # M236: fully-hardened permissioned posture — genesis-pinned mutual TLS (RFC7250
      # raw-pubkey, keyed by each node's genesis ed25519 seed; no cert files) + RFC5705
      # channel binding (anti-relay; needs TLS + peer-auth).
      echo "require_peer_certs = true"; echo "bind_channel = true"
    else
      echo "# require_peer_certs = true   # permissioned nets: genesis-pinned mTLS (--permissioned)"
      echo "# bind_channel = true         # RFC5705 channel binding (needs TLS + auth)"
    fi
    echo
    echo "[metrics]"; echo "enabled = true"; echo "listen = \"127.0.0.1:91$id\""
    echo "auth_token = \"$METRICS_TOKEN\""; echo "enable_tls = false  # loopback only"
    echo
    echo "[rpc]"; echo "enabled = true"; echo "listen = \"127.0.0.1:92$id\""
    echo "auth_token = \"$RPC_TOKEN\""; echo "enable_tls = false  # loopback only; non-loopback MUST set true"
  } > "$d/node.toml"
done

# Validate every config + genesis (fail-fast) and require one chain identity.
echo "== check-config"
first=""
for ((i = 1; i <= N; i++)); do
  id=$((20 + i)); cfg="$OUT/n$id/node.toml"
  "$BIN" check-config --config "$cfg" >/dev/null
  idn="$("$BIN" genesis-hash --config "$cfg")"
  if [ -z "$first" ]; then first="$idn"; elif [ "$idn" != "$first" ]; then
    echo "genesis identity differs on node $id" >&2; exit 1
  fi
  echo "  n$id ok"
done
echo "== chain identity (compare out-of-band across operators)"
echo "$first" | sed 's/^/  /'
echo "$first" > "$OUT/genesis-identity.txt"
echo
echo "generated: $OUT  (keystores + password inside — NOT for git)"
echo "next: testnet/up.sh && testnet/smoke.sh"
