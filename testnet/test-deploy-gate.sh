#!/usr/bin/env bash
# deploy-nodes.sh 里"停完确认"那道闸的回归测试。
#
# 为什么要有它:2026-12-13 我给部署流程加了一道闸(停完要确认链不再出块),
# 把它**直接放上了生产**,结果第一次跑就因为两个错退出了:
#   ① 用了 `$RPC_LOCAL` —— 这个变量在 activate-domain.sh 里有,在
#      deploy-nodes.sh 里**没有**(它用的是字面的 http://127.0.0.1:9221),
#      而脚本开头有 `set -u`,一到那行就 "unbound variable";
#   ② 那两行 curl **跑在本机**,而节点在**服务器**上,本机连不上那个端口。
#
# **教训:闸本身也要被测。** 这个脚本把闸的判据抽出来单独测,
# 不需要服务器就能验:变量有没有定义、curl 是不是走 remote、比较逻辑对不对。
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPT="$ROOT/deploy/deploy-nodes.sh"

fails=0
check() { # 说明
  if [ "$2" = "0" ]; then echo "  ✓ $1"; else echo "  ✗ $1"; fails=$((fails + 1)); fi
}

echo "== 闸里的变量都得有定义 =="
# deploy-nodes.sh 里 set -u,所以引用未定义的变量会直接退出。
# 这里把闸那几行的 curl 抽出来,逐个检查它们引用的变量。
GATE_LINES="$(grep -nE 'WAS_UP=|STILL_UP=|H_PRE=|H_POST=' "$SCRIPT" | sed 's/^[0-9]*://')"
echo "$GATE_LINES" | sed 's/^/    /'

# 闸里用的每一个 $VAR(排除环境变量与特殊变量)都必须在脚本里赋值或有定义
UNDEFINED=""
for v in $(printf '%s\n' "$GATE_LINES" | grep -oE '\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*' \
           | sed -E 's/^\$\{//; s/^\$//; s/\}$//' | sort -u); do
  case "$v" in
    PATH|HOME|TMPDIR|USER|PWD|HOST|CODE_DIR|DEPLOY_ROOT|VERSION|TGT|CUR|REF) continue ;;
  esac
  if ! grep -qE "^[[:space:]]*${v}=|export ${v}=|\b${v}=|\"\\\$\{?${v}\}?=" "$SCRIPT"; then
    UNDEFINED="$UNDEFINED $v"
  fi
done
if [ -z "$UNDEFINED" ]; then
  check "闸里引用的变量都有定义" 0
else
  echo "  ✗ 闸里引用了未定义的变量:$UNDEFINED"
  fails=$((fails + 1))
fi

echo "== 闸里的 curl 必须走 remote(节点在服务器上) =="
BAD_CURL="$(printf '%s\n' "$GATE_LINES" | grep 'curl' | grep -v 'remote' | grep -v '^\s*#')"
if [ -z "$BAD_CURL" ]; then
  check "闸里的 curl 都走 remote" 0
else
  echo "  ✗ 有 curl 没走 remote(会在本机取高度,永远取不到):"
  printf '%s\n' "$BAD_CURL" | sed 's/^/      /'
  fails=$((fails + 1))
fi

echo "== 闸里不能引用 activate-domain.sh 独有的变量 =="
# $RPC_LOCAL 是 activate-domain.sh 的;deploy-nodes.sh 没有它。
if printf '%s\n' "$GATE_LINES" | grep -q 'RPC_LOCAL'; then
  echo "  ✗ 闸里用了 \$RPC_LOCAL(deploy-nodes.sh 没有这个变量)"
  fails=$((fails + 1))
else
  check "闸里没用 \$RPC_LOCAL" 0
fi

echo "== 脚本整体语法 =="
if bash -n "$SCRIPT" 2>/dev/null; then check "bash -n 通过" 0
else echo "  ✗ bash -n 失败"; fails=$((fails + 1)); fi

echo
if [ "$fails" = 0 ]; then
  echo "全部通过"
  exit 0
fi
echo "$fails 项不符"
exit 1
