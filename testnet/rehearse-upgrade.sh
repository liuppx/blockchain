#!/usr/bin/env bash
# upgrade.sh 流程的演练 + starter.sh 退出码约定的回归测试。
#
# 为什么要有它:2026-12-12 的部署失败,根因是 starter.sh 认不出进程时
# 报"未运行"并**返回成功** —— 流程以为停干净了,继续起新版本,撞端口,失败。
# 修法是让"认不出"与"停了"在退出码上分开:
#
#   stop   认不出 → 返回非零(以前返回 0)
#   status 0 = 全在跑 / 1 = 至少一个停了 / **2 = 认不出**
#
# 这个脚本把上面三条都验一遍。macOS 没有 /proc,starter.sh 必然认不出进程
# —— 正好落进"认不出"那个分支,不需要造 /proc 就能测。
#
#   bash testnet/rehearse-upgrade.sh
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
T="$(mktemp -d -t upgrade-rehearse)"
trap 'rm -rf "$T"' EXIT

fails=0
check() { # name expected actual
  if [ "$2" = "$3" ]; then
    echo "  ✓ $1(退出码 $3)"
  else
    echo "  ✗ $1:期望 $2,实际 $3"
    fails=$((fails + 1))
  fi
}

mkdir -p "$T"/{cur/{config,bin,scripts,run,logs},tgt/{config,bin,scripts,run,logs},data/n21}
for v in cur tgt; do
  cp /bin/sleep "$T/$v/bin/node"
  cp "$ROOT/scripts/starter.sh" "$ROOT/scripts/upgrade.sh" "$T/$v/scripts/"
done
cat > "$T/cur/config/genesis.toml" <<'EOF'
base_emission_micro = 8000000
decay_half_life_blocks = 0
slash_bps = 10000
timestamp_days = 0.0
EOF
printf '[node]\nid = 21\ndata_dir = "%s/data/n21"\n' "$T" > "$T/cur/config/node21.toml"
printf 'pw\n' > "$T/cur/config/password"
mkdir -p "$T/cur/config/keys" && printf 'k\n' > "$T/cur/config/keys/k.json"

echo "== 升级器的四个阶段 =="
bash "$T/tgt/scripts/upgrade.sh" prepare "$T/cur" "$T/tgt" >/dev/null || { echo "prepare 失败"; exit 1; }
echo "  ✓ prepare"

echo "== 退出码约定(本机没有 /proc,必然认不出) =="
ZHIXING_NODES=21 ZHIXING_CONFIG_DIR="$T/cur/config" bash "$T/tgt/scripts/starter.sh" stop >/dev/null 2>&1
check "stop 认不出时返回非零" 1 "$?"
ZHIXING_NODES=21 ZHIXING_CONFIG_DIR="$T/cur/config" bash "$T/tgt/scripts/starter.sh" status >/dev/null 2>&1
check "status 认不出时返回 2(与'停了'的 1 分开)" 2 "$?"
ZHIXING_NODES=21 ZHIXING_CONFIG_DIR="$T/cur/config" bash "$T/tgt/scripts/starter.sh" diagnose >/dev/null 2>&1
check "diagnose 能跑完" 0 "$?"

echo "== 剩下的阶段 =="
bash "$T/tgt/scripts/upgrade.sh" copy-config "$T/cur" "$T/tgt" >/dev/null || { echo "copy-config 失败"; exit 1; }
echo "  ✓ copy-config"
bash "$T/tgt/scripts/upgrade.sh" post-copy "$T/cur" "$T/tgt" >/dev/null || { echo "post-copy 失败"; exit 1; }
echo "  ✓ post-copy"
bash "$T/tgt/scripts/upgrade.sh" finalize "$T/cur" "$T/tgt" >/dev/null || { echo "finalize 失败"; exit 1; }
echo "  ✓ finalize"

echo
if [ "$fails" = 0 ]; then
  echo "全部通过"
  exit 0
fi
echo "$fails 项不符"
exit 1
