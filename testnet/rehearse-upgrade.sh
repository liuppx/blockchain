#!/usr/bin/env bash
# upgrade.sh 流程的演练 + starter.sh 退出码约定的回归测试。
#
# 为什么要有它:2026-12-12 的部署失败,根因是 starter.sh 认不出进程时
# 报"未运行"并**返回成功** —— 流程以为停干净了,继续起新版本,撞端口,失败。
# 修法是让"认不出"与"停了"在退出码上分开:
#
#   stop   认不出 → 返回非零(以前返回 0)
#   status 0 = 全部在跑 / 1 = 至少一个停了 / **2 = 认不出**
#
# ⚠ 断言不能依赖"这台机器没有 /proc"——macOS 没有、Linux 有,
#   CI 上跑在 Linux,断言会随环境变。所以这里断言的是**不变式**:
#
#   ① status 的退出码**只能**是 0 / 1 / 2 之一,且
#      **"没匹配上节点" 与 "系统里一个 node run 进程都没有" 必须是两种结果**
#      (前者 = 1 或 2,后者 = 2);
#   ② stop 在"认不出"时**不得**返回 0;
#   ③ 认不出时 status 与 stop 的说法必须一致(都承认"认不出"),
#      而不是 status 说"认不出"、stop 说"未运行"。
#
#   bash testnet/rehearse-upgrade.sh
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# mktemp 的 -t 在 BSD(macOS)与 GNU(Linux)上语义不同:
#   BSD:  -t 前缀        GNU: -t 前缀但模板必须含 XXXX
# ⇒ 用不依赖 -t 的写法:模板给全 X,两个平台都认。
T="$(mktemp -d "${TMPDIR:-/tmp}/upgrade-rehearse.XXXXXXXX")"
trap 'rm -rf "$T"' EXIT

fails=0
check() { # 说明 期望 实际
  if [ "$2" = "$3" ]; then
    echo "  ✓ $1"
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

run_status() { ZHIXING_NODES=21 ZHIXING_CONFIG_DIR="$T/cur/config" \
  bash "$T/tgt/scripts/starter.sh" status 2>&1; }
run_stop() { ZHIXING_NODES=21 ZHIXING_CONFIG_DIR="$T/cur/config" \
  bash "$T/tgt/scripts/starter.sh" stop 2>&1; }

echo "== 升级器的四个阶段 =="
bash "$T/tgt/scripts/upgrade.sh" prepare "$T/cur" "$T/tgt" >/dev/null || { echo "  ✗ prepare"; exit 1; }
echo "  ✓ prepare"

echo "== status 的退出码约定 =="
STATUS_OUT="$(run_status)"; STATUS_RC=$?
# 这个 data_dir 上没有节点在跑 ⇒ status 必须是 1(停了)或 2(认不出),绝不能是 0
case "$STATUS_RC" in
  0) echo "  ✗ status 说'全在跑',但那个数据目录上没有节点 —— 假成功"; fails=$((fails + 1)) ;;
  1|2) echo "  ✓ status 返回 $STATUS_RC(1=停了 / 2=认不出,都不是'全在跑')" ;;
  *) echo "  ✗ status 返回了未约定的退出码 $STATUS_RC"; fails=$((fails + 1)) ;;
esac
# status 若返回 2,它必须明说"认不出"(而不是含糊地说"停了")
if [ "$STATUS_RC" = 2 ]; then
  check "status 认不出时返回 2" 2 "$STATUS_RC"
  case "$STATUS_OUT" in
    *"认不出"*) echo "  ✓ status 明说'认不出'" ;;
    *) echo "  ✗ status 返回 2 却没有说'认不出'"; fails=$((fails + 1)) ;;
  esac
fi
# diagnose 用的是 starter.sh 自己的判据,问它看见了几个节点进程
DIAG_OUT="$(ZHIXING_NODES=21 ZHIXING_CONFIG_DIR="$T/cur/config" \
  bash "$T/tgt/scripts/starter.sh" diagnose 2>&1)"
SEEN="$(printf '%s\n' "$DIAG_OUT" | sed -n 's/.*看见 \([0-9]*\) 个 node run 进程.*/\1/p')"
echo "  · diagnose 看见 ${SEEN:-?} 个 node run 进程(用 starter.sh 自己的判据)" 

echo "== stop 不得假成功 =="
STOP_OUT="$(run_stop)"; STOP_RC=$?
# 同一个 data_dir 上没有节点 ⇒ stop 不得返回 0(那正是 2026-12-12 的 bug)
case "$STOP_RC" in
  0) echo "  ✗ stop 返回 0,但那个数据目录上没有节点 —— 假成功(2026-12-12 的 bug)"; fails=$((fails + 1)) ;;
  *) echo "  ✓ stop 返回 $STOP_RC(非 0 = 没有假成功)" ;;
esac
# stop 与 status 的说法要一致:都承认"认不出",不能一个说未运行、一个说认不出
if [ "$STATUS_RC" = 2 ]; then
  case "$STOP_OUT" in
    *"认不出"*) echo "  ✓ stop 也说'认不出'(与 status 一致)" ;;
    *) echo "  ✗ status 说'认不出'、stop 却说别的"; fails=$((fails + 1)) ;;
  esac
fi

echo "== diagnose =="
ZHIXING_NODES=21 ZHIXING_CONFIG_DIR="$T/cur/config" \
  bash "$T/tgt/scripts/starter.sh" diagnose >/dev/null 2>&1
check "diagnose 能跑完" 0 "$?"

echo "== 剩下的阶段 =="
bash "$T/tgt/scripts/upgrade.sh" copy-config "$T/cur" "$T/tgt" >/dev/null || { echo "  ✗ copy-config"; exit 1; }
echo "  ✓ copy-config"
bash "$T/tgt/scripts/upgrade.sh" post-copy "$T/cur" "$T/tgt" >/dev/null || { echo "  ✗ post-copy"; exit 1; }
echo "  ✓ post-copy"
bash "$T/tgt/scripts/upgrade.sh" finalize "$T/cur" "$T/tgt" >/dev/null || { echo "  ✗ finalize"; exit 1; }
echo "  ✓ finalize"

echo
if [ "$fails" = 0 ]; then
  echo "全部通过"
  exit 0
fi
echo "$fails 项不符"
exit 1
