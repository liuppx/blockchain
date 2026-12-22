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
  # **留着行号**:check_gate_remote 要靠它判断某行在不在远端块里。
  lines="$(grep -nE "$pattern" "$script")"
  if [ -z "$lines" ]; then
    echo "  ✗ $label:没找到闸"
    fails=$((fails + 1))
    return
  fi
  echo "$lines" | sed 's/^[0-9]*://' | sed 's/^/      /'
  check_gate_vars "$script" "$(printf '%s\n' "$lines" | sed 's/^[0-9]*://')" "$label"
  check_gate_remote "$script" "$lines" "$label"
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

# 判断一行在不在**远端块**里。
# 远端块 = `"${SSH[@]}" "set -e` 起、到那行以 `  "` 结束的一段;
# 那一段里的代码**跑在服务器上**,所以里面的 curl 直接 curl(服务器就是本机)。
# 2026-12-13 的部署事故:闸在远端块里却写成 `remote "curl ..."` →
#   "remote: command not found" → 部署在停节点之前退出。
# 找出**包含指定行号**的那个远端块。
# deploy-nodes.sh 里有好几个 ssh 块(拉源码、编创世、升级…),
# 闸在其中一个里 —— 必须找**包含它**的那个,不能取第一个。
remote_block_containing() { # 脚本 目标行 → "起 止"
  local script="$1" want="$2" start end
  while IFS= read -r start; do
    # 块的结束:第一行**不以两个空格开头**的行(块里的命令都缩进两格),
    # 但块内的注释/空行也可能不以两格开头 —— 所以再要求那一行**非空**。
    # ⚠ 不能用"以双引号结尾"来判:块内的一行 `WAS_UP="$(curl ...)"` 也以双引号结尾。
    end="$(awk -v s="$start" 'NR>s && !/^  / && NF>0 {print NR; exit}' "$script")"
    [ -z "$end" ] && end="$(awk -v s="$start" 'NR>s && NF>0 {print NR; exit}' "$script")"
    if [ -n "$end" ] && [ "$want" -ge "$start" ] && [ "$want" -le "$end" ]; then
      echo "$start $end"
      return
    fi
  done <<< "$(grep -nF '"${SSH[@]}" "set -e' "$script" | cut -d: -f1)"
  echo " "
}

check_gate_remote() { # 脚本 闸的行(带行号) 标签
  local script="$1" lines="$2" label="$3" bad="" ln body
  local bounds start end first
  first="$(printf '%s\n' "$lines" | grep -E '^[0-9]+:' | head -1 | cut -d: -f1)"
  bounds="$(remote_block_containing "$script" "$first")"
  start="${bounds%% *}"; end="${bounds##* }"
  if [ -z "$start" ] || [ -z "$end" ]; then
    # 没有远端块(比如 activate-domain.sh 用的是 remote() helper,顶层调用)
    while IFS= read -r ln; do
      body="$(printf '%s\n' "$lines" | grep "^${ln}:" | sed "s/^${ln}://")"
      case "$body" in *curl*) ;; *) continue ;; esac
      case "$body" in
        *remote*) ;;
        *) bad="$bad\n      第 $ln 行(顶层调用,必须走 remote):$body" ;;
      esac
    done <<< "$(printf '%s\n' "$lines" | grep -E '^[0-9]+:' | cut -d: -f1)"
    if [ -z "$bad" ]; then
      check "$label:闸里的 curl 都走 remote" 0
    else
      echo "  ✗ $label:curl 用错了作用域:"; printf "$bad\n" | sed 's/^/  /'; fails=$((fails + 1))
    fi
    return
  fi
  echo "    远端块:第 ${start}-${end} 行(里面的 curl 直接 curl,外面的要走 remote)"
  while IFS= read -r ln; do
    body="$(printf '%s\n' "$lines" | grep "^${ln}:" | sed "s/^${ln}://")"
    case "$body" in *curl*) ;; *) continue ;; esac
    if [ "$ln" -ge "$start" ] && [ "$ln" -le "$end" ]; then
      case "$body" in
        *remote*) bad="$bad\n      第 $ln 行(远端块里不该用 remote):$body" ;;
      esac
    else
      case "$body" in
        *remote*) ;;
        *) bad="$bad\n      第 $ln 行(本地块里必须走 remote):$body" ;;
      esac
    fi
  done <<< "$(printf '%s\n' "$lines" | grep -E '^[0-9]+:' | cut -d: -f1)"
  if [ -z "$bad" ]; then
    check "$label:闸里的 curl 按所在块取高度(远端直接 curl / 本地走 remote)" 0
  else
    echo "  ✗ $label:curl 用错了作用域:"; printf "$bad\n" | sed 's/^/  /'; fails=$((fails + 1))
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

echo "== 远端块里不能有反引号 =="
# 远端块是**双引号字符串**,ssh 之前 bash 会先展开它。
# ⇒ 注释里的反引号会被**当命令执行**。
# 2026-12-20 的部署就因为这个挂的:注释里写了一句
#   `remote "curl ..."` ⇒ 那句被当成命令跑 ⇒ "remote: command not found"。
python3 - "$ROOT" <<'PYEOF'
import io, re, sys, glob
root = sys.argv[1]
bad = []
for f in sorted(glob.glob(root + '/deploy/*.sh') + glob.glob(root + '/scripts/*.sh')):
    lines = io.open(f, encoding='utf-8').read().split('\n')
    starts = [i for i, l in enumerate(lines) if l.startswith('"${SSH[@]}" "set -e')]
    for s in starts:
        end = None
        for i in range(s + 1, len(lines)):
            st = lines[i].strip()
            if st.endswith('"') and not st.startswith('#'):
                end = i
                break
        if end is None:
            continue
        for i in range(s, end + 1):
            if '`' in lines[i]:
                bad.append('%s:%d  %s' % (f.replace(root + '/', ''), i + 1, lines[i].strip()[:70]))
if bad:
    sys.stderr.write('\n'.join(bad) + '\n')
    sys.stderr.write('远端块(双引号字符串)里不能有反引号 —— 会被当成命令执行\n')
    sys.exit(1)
PYEOF
check "远端块里没有反引号" $?


echo "== 远端块的引号与变量展开必须自洽 =="
# 远端块是**双引号字符串**,ssh 之前 bash 会先展开它。所以:
#   ① 块里的**裸双引号**会提前闭合外层字符串 ⇒ 后面变成本地代码 ⇒ 各种怪错;
#   ② 块里的 $(cmd) 与 $VAR **不转义**的话,本地会先执行/展开
#      (本机没有节点 → 取不到高度 → 变量为空 → set -u 报 unbound variable)。
# 2026-12-13 / 2026-12-21 两次部署都栽在这上面。
python3 - "$ROOT" <<'PYEOF'
import io, re, sys
script = sys.argv[1] + '/deploy/deploy-nodes.sh'
lines = io.open(script, encoding='utf-8').read().split('\n')
starts = [i for i, l in enumerate(lines) if l.startswith('"${SSH[@]}" "set -e')]
problems = []
for start in starts:
    q = [j for j, c in enumerate(lines[start]) if c == '"']
    if len(q) < 3:
        problems.append('第 %d 行不是预期的远端块开头' % (start + 1))
        continue
    cnt = 0
    end = None
    for i in range(start, len(lines)):
        l = lines[i]
        j = 0
        while j < len(l):
            c = l[j]
            if c == '\\':
                j += 2
                continue
            if c == '"':
                if i == start and j < q[2]:
                    j += 1
                    continue
                if i == start and j == q[2]:
                    cnt = 1
                    j += 1
                    continue
                cnt += 1
                if cnt == 2:
                    end = i
                    break
            j += 1
        if end is not None:
            break
    if end is None:
        problems.append('第 %d 行开始的远端块没有闭合' % (start + 1))
        continue
    for i in range(start + 1, end):
        body = lines[i]
        if '"' in body.replace('\\"', ''):
            problems.append('第 %d 行有未转义的双引号(会提前闭合外层字符串): %s'
                            % (i + 1, body.strip()[:60]))
        if not body.strip().startswith('#') and re.search(r'(?<!\\)\$\(', body):
            problems.append('第 %d 行的 $( 未转义(本地会先执行): %s'
                            % (i + 1, body.strip()[:60]))
    # 结束行本身的裸引号必须是**全行最后一个非空白字符**。
    # 若它在行中间 ⇒ 那行把外层字符串提前闭合了(块被截短,后面变成本地代码)。
    tail = lines[end].rstrip()
    bare = tail.replace('\\"', '')
    if bare.count('"') > 1 or (bare.count('"') == 1 and not tail.endswith('"')):
        problems.append('第 %d 行的裸引号不在行尾(提前闭合了外层字符串): %s'
                        % (end + 1, lines[end].strip()[:60]))
if problems:
    sys.stderr.write('\n'.join(problems) + '\n')
    sys.exit(1)
PYEOF
check "远端块的引号与变量展开自洽" $?

echo
if [ "$fails" = 0 ]; then
  echo "全部通过"
  exit 0
fi
echo "$fails 项不符"
exit 1