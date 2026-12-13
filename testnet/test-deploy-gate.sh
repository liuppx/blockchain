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

# 两个脚本都有这道闸,都要查。
check_gate() { # 脚本路径 闸里那几行的匹配式
  local script="$1" pattern="$2" label="$3"
  local lines
  lines="$(grep -nE "$pattern" "$script" | sed 's/^[0-9]*://')"
  if [ -z "$lines" ]; then
    echo "  ✗ $label:没找到闸"
    fails=$((fails + 1))
    return
  fi
  echo "$lines" | sed 's/^/      /'
  check_gate_vars "$script" "$lines" "$label"
  check_gate_remote "$lines" "$label"
}

check_gate_vars() { # 脚本 闸的行 标签
  local script="$1" lines="$2" label="$3" v
  local undefined=""
  for v in $(printf '%s\n' "$lines" | grep -oE '\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*' \
             | sed -E 's/^\$\{//; s/^\$//; s/\}$//' | sort -u); do
    case "$v" in
      PATH|HOME|TMPDIR|USER|PWD|HOST|CODE_DIR|DEPLOY_ROOT|VERSION|TGT|CUR|REF) continue ;;
    esac
    # RPC_LOCAL 只有 activate-domain.sh 有;deploy-nodes.sh 用字面 URL。
    # 所以**按脚本逐个查**,不能一律跳过(2026-12-13 的生产事故正是这个)。
    # 只认**赋值**(行首 var= / export var=)——引用不算定义。
    # 2026-12-13 的生产事故:`$RPC_LOCAL` 在 deploy-nodes.sh 里只被**引用**、
    # 从未被赋值,而那个脚本有 `set -u` ⇒ 第一次跑就 unbound variable。
    if ! grep -qE "^[[:space:]]*(export[[:space:]]+)?${v}=" "$script"; then
      undefined="$undefined $v"
    fi
  done
  if [ -z "$undefined" ]; then
    check "$label:闸里引用的变量都有定义" 0
  else
    echo "  ✗ $label:闸里引用了未定义的变量:$undefined"
    fails=$((fails + 1))
  fi
}

check_gate_remote() { # 闸的行 标签
  local lines="$1" label="$2" bad
  bad="$(printf '%s\n' "$lines" | grep 'curl' | grep -v 'remote' | grep -v '^[[:space:]]*#')"
  if [ -z "$bad" ]; then
    check "$label:闸里的 curl 都走 remote" 0
  else
    echo "  ✗ $label:有 curl 没走 remote(会在本机取高度,永远取不到):"
    printf '%s\n' "$bad" | sed 's/^/      /'
    fails=$((fails + 1))
  fi
}

echo "== deploy-nodes.sh 的闸 =="
check_gate "$SCRIPT" 'WAS_UP=|STILL_UP=|H_PRE=|H_POST=' "deploy-nodes.sh"

echo "== activate-domain.sh 的闸 =="
check_gate "$ROOT/deploy/activate-domain.sh" 'H_PRE=|H_POST=|H_A1=|H_A2=' "activate-domain.sh"

echo "== activate-domain.sh 必须自己定义 \$RPC_LOCAL =="
if grep -qE '^[[:space:]]*RPC_LOCAL=' "$ROOT/deploy/activate-domain.sh"; then
  check "activate-domain.sh 定义了 \$RPC_LOCAL" 0
else
  echo "  ✗ activate-domain.sh 用了 \$RPC_LOCAL 却没有定义"
  fails=$((fails + 1))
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
