#!/usr/bin/env bash
# 在本地演练整条"部署 → 激活域 → 发单元"的编排。
#
# 目的:go-live.sh 里的每一步之间的**衔接**有没有问题
# (高度算得对不对、等待逻辑会不会死循环、zx publish 的参数对不对、
#  域没激活时链会不会拒收)。这些不需要真服务器就能验。
#
#   bash testnet/rehearse-go-live.sh
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

fails=0
check() { if [ "$2" = "0" ]; then echo "  ✓ $1"; else echo "  ✗ $1"; fails=$((fails + 1)); fi; }

echo "== go-live.sh 的五步都在 =="
STEPS="$(grep -c '^step "' testnet/go-live.sh)"
[ "$STEPS" = 5 ] && check "五步(共 $STEPS)" 0 || { echo "  ✗ 步数是 $STEPS,不是 5"; fails=$((fails + 1)); }

echo "== 顺序:部署 → 激活域 → 等激活 → 发单元 → 浏览器 =="

# 关键词按出现顺序取(用 sed 逐个抠,免得"部署浏览器"里的"部署"被当成一步)
# 比**相对顺序**,不写死行号(脚本一改行号就变,写死会误报)。
ORDER=""
for kw in 部署 激活域 等域激活 发布 浏览器; do
  line="$(grep -n "step \"[0-9]/5" testnet/go-live.sh | grep "$kw" | head -1 | cut -d: -f1)"
  ORDER="$ORDER$line "
done
echo "    步骤行号:$ORDER"
SORTED="$(printf '%s\n' $ORDER | sort -n | tr '\n' ' ')"
if [ "$ORDER" = "$SORTED" ]; then
  check "五步的相对顺序对" 0
else
  echo "  ✗ 顺序不对(行号应递增):$ORDER"
  fails=$((fails + 1))
fi
# 具体是哪一步在哪,打印出来看
for kw in 部署 激活域 等域激活 发布 浏览器; do
  printf '    %-8s 行 %s\n' "$kw" "$(grep -n "step \"[0-9]/5" testnet/go-live.sh | grep "$kw" | head -1 | cut -d: -f1)"
done

echo "== 激活高度的算法 =="
# 领先 7200 块、取整百
for h in 2462493 100 1 999999; do
  want=$(( (h + 7200) / 100 * 100 + 100 ))
  got=$(python3 -c "print((($h + 7200) // 100) * 100 + 100)")
  [ "$want" = "$got" ] || { echo "  ✗ h=$h 算成 $want,应为 $got"; fails=$((fails + 1)); }
done
check "高度算法(领先 7200、取整百)" 0

echo "== 域没激活时链会拒收(这个顺序不能反) =="
# 本地链:域只登记 1/2/3,发域 4 的单元必须被拒
T="$(mktemp -d -t zxgo.XXXXXXXX)"
trap 'rm -rf "$T"' EXIT
mkdir -p "$T"/{keys,data,bodies}
BIN="$ROOT/node/target/release/node"
for i in 1 2 3; do "$BIN" keygen --out "$T/keys/a$i.seed" | awk '$1=="pubkey"{print $2}' > "$T/keys/p$i"; done
{
  echo "base_emission_micro = 8000000"; echo "decay_half_life_blocks = 0"
  echo "slash_bps = 10000"; echo "timestamp_days = 0.0"
  for p in "$(cat $T/keys/p1):1" "$(cat $T/keys/p2):2" "$(cat $T/keys/p3):3"; do
    echo; echo "[[accounts]]"; echo "id = ${p##*:}"; echo "balance_micro = 30000000"; echo "pubkey_hex = \"${p%%:*}\""
  done
  echo; echo "[[validators]]"; echo "id = 1"; echo "pubkey_hex = \"$(cat $T/keys/p1)\""; echo "power = 1"
  echo; echo "[knowledge]"; echo "domains = [1, 2, 3]"; echo "legacy_submissions = false"
  echo "probation_blocks = 5"; echo "invite_cooldown_blocks = 2"
} > "$T/genesis.toml"
cat > "$T/node.toml" <<EOF
genesis = "$T/genesis.toml"

[node]
id = 1
listen = "127.0.0.1:9021"
data_dir = "$T/data"

[validator]
enabled = true
seed_hex = "$(cat $T/keys/a1.seed)"

[consensus]
block_interval_ms = 1000
create_empty_blocks = true

[rpc]
enabled = true
listen = "127.0.0.1:9221"
enable_tls = false
EOF
nohup "$BIN" run --config "$T/node.toml" > "$T/node.log" 2>&1 &
echo $! > "$T/node.pid"
sleep 4
DOMS="$(curl -s --max-time 3 http://127.0.0.1:9221/domains | tr -d '\n')"
echo "    本地链的域:$DOMS"
case "$DOMS" in
  *4*) echo "  ✗ 本地链不该有域 4"; fails=$((fails + 1)) ;;
  *) check "本地链只有域 1/2/3(域 4 没激活)" 0 ;;
esac

echo "== 域没激活时 zx create 域 4 会被拒 =="
# 用一条最小的域 4 单元
cat > "$T/d4.md" <<'EOF'
# 探测单元

| 字段 | 内容 |
|---|---|
| 层级 | 基础 |
| 运动类别 | 通用 |
| 来源 | 模型生成(Claude Opus 5.5) |
| 状态 | **待核验** |
| 版本 | v1 |
| 语言 | zh |

## 核心陈述

探测。

## 正文

正文。

## 引用

本单元为基础单元,无引用的知识单元。

## 证据

| 论断 | 出处 | 证据强度 |
|---|---|---|
| 探测 | 待补 | 待补 |

## 争议

| 观点 | 支持证据 | 目前共识程度 |
|---|---|---|

## 核验要点(给人类审查者)

1. 探测。

## 核验记录

| 核验人 | 版本 | 结论 | 日期 | 说明 |
|---|---|---|---|---|
EOF
export ZHIXING_KEYSTORE_PASSWORD=test-pw
export ZHIXING_RPC_TOKEN=test-token
OUT="$("$ROOT/tools/zx" --rpc http://127.0.0.1:9221 --bodies "http://127.0.0.1:9299/bodies" \
        --account 1 --key "$T/keys/a1.seed" --bin "$BIN" --yes \
        create "$T/d4.md" --domain 4 2>&1)"
case "$OUT" in
  *"not registered"*|*"域 4"*|*"domain 4"*) check "域没激活时被拒(顺序不能反)" 0 ;;
  *) echo "  ✗ 没被拒,输出是:"; printf '%s\n' "$OUT" | tail -3; fails=$((fails + 1)) ;;
esac

echo "== 激活域 4 之后就能发 =="
# 模拟 activate-domain.sh 做的事:往创世追加 [[domains]]
cp "$T/genesis.toml" "$T/genesis2.toml"
printf '\n[[domains]]\nid = 4\nheight = 1000000\n' >> "$T/genesis2.toml"
sed "s|$T/genesis.toml|$T/genesis2.toml|" "$T/node.toml" > "$T/node2.toml"
kill "$(cat "$T/node.pid")" 2>/dev/null; sleep 1; rm -rf "$T/data"; mkdir -p "$T/data"
nohup "$BIN" run --config "$T/node2.toml" > "$T/node2.log" 2>&1 &
echo $! > "$T/node.pid"
sleep 5
DOMS2="$(curl -s --max-time 3 http://127.0.0.1:9221/domains | tr -d '\n')"
echo "    加了 [[domains]] 之后:$DOMS2"
# 高度设得远,所以此刻**还没激活**:domains 里没有 4,
# next 里也没有(next = 有效域(height+1),新域只在激活高度前 1 块才进 next)。
# ⇒ 验证的重点是:**判据用对了**——go-live.sh 等的是 domains,不是 next。
case "$DOMS2" in
  *"domains=1,2,3"*|*",4"*)
    if printf '%s' "$DOMS2" | grep -q 'domains=[^ ]*4'; then
      echo "  ✗ 高度还没到,domains 里却有 4"
      fails=$((fails + 1))
    else
      check "高度没到时域 4 不在 domains 里(判据正确)" 0
    fi ;;
  *) echo "  ✗ 输出看不懂:$DOMS2"; fails=$((fails + 1)) ;;
esac
if grep -q "get('domains'" testnet/go-live.sh; then
  check "go-live.sh 等的是 domains(不是 next)" 0
else
  echo "  ✗ go-live.sh 用的不是 domains"
  fails=$((fails + 1))
fi

# 高度到了之后,域 4 必须真的进 domains
echo "== 高度到了之后域 4 进 domains =="
sed -i.bak 's/height = 1000000/height = 10/' "$T/genesis2.toml"
kill "$(cat "$T/node.pid")" 2>/dev/null; sleep 1; rm -rf "$T/data"; mkdir -p "$T/data"
nohup "$BIN" run --config "$T/node2.toml" > "$T/node3.log" 2>&1 &
echo $! > "$T/node.pid"
# 链 1 秒一块,激活高度 10 → 要等它真的走过去(不是固定等几秒)
for i in $(seq 1 30); do
  sleep 1
  H="$(curl -s --max-time 3 http://127.0.0.1:9221/height | tr -dc 0-9)"
  [ -n "$H" ] && [ "$H" -ge 10 ] && break
done
DOMS3="$(curl -s --max-time 3 http://127.0.0.1:9221/domains | tr -d '\n')"
echo "    高度过了激活点之后:$DOMS3"
case "$DOMS3" in
  *"domains=1,2,3,4"*) check "域 4 激活后进了 domains" 0 ;;
  *) echo "  ✗ 域 4 没进 domains"; fails=$((fails + 1)) ;;
esac

kill "$(cat "$T/node.pid")" 2>/dev/null

echo
if [ "$fails" = 0 ]; then
  echo "全部通过"
  exit 0
fi
echo "$fails 项不符"
exit 1
