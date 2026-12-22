#!/usr/bin/env bash
# 在服务器上从**社区 main** 拉源码、编译、部署知行图测试网节点。
#
#   deploy/deploy-nodes.sh                 # 拉社区 main → 编译 → 部署 → 自检
#   deploy/deploy-nodes.sh --check         # 只看远端状态,不改动
#   deploy/deploy-nodes.sh --ref <commit>  # 指定社区 main 上的某个提交(默认最新 main)
#
# 当前阶段(开发期)的流程:代码先合并到社区 main,在节点服务器上直接编译部署,提升开发效率。
# 稳定后迁移到打包机器:由 scripts/package.sh 在打包机器上出包,再用 scripts/upgrade.sh 升级——
# 两者的产物目录与升级器接口相同,到时只换下面第 1–3 步("包从哪来")。
#
# 流程:
#   1. /root/code/blockchain 拉取社区仓库(yeying-community/blockchain)的 main;
#   2. 在服务器上 cargo build --release(服务器是 x86_64,直接编,不需要交叉编译);
#   3. 把二进制与脚本装进 /opt/deploy/<包名>/;
#   4. 迁移配置与密钥(不动链数据)、停旧版、启新版;
#   5. 健康检查 → finalize → 切软链接 → 冒烟 → 自检。
#
# 不从本地(开发机)编译、拷贝二进制:发布物由社区 main 决定,而不是某台开发机的工作区。
# 前置:服务器上要装好 Rust 工具链(deploy/install-rust.sh)。
#
# 环境变量:
#   HOST        节点机器(默认 root@221.130.30.75,端口 10022)
#   REPO        社区仓库(默认 https://github.com/yeying-community/blockchain.git)
#   CODE_DIR    服务器上的源码目录(默认 /root/code/blockchain)
#   VERSION     版本号(默认取社区 main 最近一次 tag,没有则 0.1.0)
#   REF         要发布的提交(默认社区 main 的最新提交)
#   SKIP_BUILD  只部署不编译(用于服务器上已经编好、只想重装的情况)
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
HOST="${HOST:-root@221.130.30.75}"
REPO="${REPO:-https://github.com/yeying-community/blockchain.git}"
CODE_DIR="${CODE_DIR:-/root/code/blockchain}"
VERSION="${VERSION:-}"
REF="${REF:-}"
CHECK_ONLY=0
SKIP_BUILD=0
[ "${1:-}" = "--check" ] && CHECK_ONLY=1
[ "${1:-}" = "--skip-build" ] && SKIP_BUILD=1

SSH=(ssh -p 10022 "$HOST")
DEPLOY_ROOT=/opt/deploy
UNIT=zhixing-testnet-service

info() { printf '\n== %s\n' "$*"; }
fail() { echo "ERROR: $*" >&2; exit 1; }

if [ "$CHECK_ONLY" = 1 ]; then
  info "远端状态($HOST)"
  "${SSH[@]}" "readlink -f $DEPLOY_ROOT/zhixing-testnet; $DEPLOY_ROOT/zhixing-testnet/scripts/starter.sh status; curl -s http://127.0.0.1:9221/height"
  exit 0
fi

# ---------------------------------------------------------------- 拉社区 main
info "拉取社区 main: $REPO"
"${SSH[@]}" "set -e
  if [ ! -d '$CODE_DIR/.git' ]; then
    mkdir -p \$(dirname '$CODE_DIR')
    git clone '$REPO' '$CODE_DIR'
  fi
  cd '$CODE_DIR'
  git remote set-url origin '$REPO'
  git fetch --prune origin main
  # 工作区不干净就拒绝:不覆盖服务器上的改动(那是人改的,要先看清楚)
  if [ -n \"\$(git status --porcelain)\" ]; then
    echo '工作区有未提交改动,拒绝拉取;先在服务器上处理:' >&2
    git status --short >&2
    exit 1
  fi
  git checkout -q main 2>/dev/null || git checkout -q -B main origin/main
  git reset --hard origin/main
  git clean -fdq
  echo \"  HEAD = \$(git rev-parse --short HEAD)\"
  echo \"  提交标题:\$(git log -1 --pretty=%s)\""

# 待发布的提交
TARGET="${REF:-origin/main}"
COMMIT="$("${SSH[@]}" "cd '$CODE_DIR' && git rev-parse --verify '${TARGET}^{commit}'" | tr -dc 0-9a-f | head -40)"
[ -n "$COMMIT" ] || fail "拿不到目标提交 $TARGET"
SHORT="${COMMIT:0:7}"
info "待发布提交 $COMMIT($SHORT)"

# 必须是**社区 main 上**的提交(约定:代码先合并到社区 main 才发布)
ON_MAIN="$("${SSH[@]}" "cd '$CODE_DIR' && git merge-base --is-ancestor '$COMMIT' origin/main && echo yes || echo no" | tr -dc 'a-z' | head -3)"
[ "$ON_MAIN" = "yes" ] || fail "提交 $COMMIT 不在社区 main 上——先把代码合并到社区 main 再发布"
echo "  ✓ 已在社区 main 上"

if [ -z "$VERSION" ]; then
  VERSION="$("${SSH[@]}" "cd '$CODE_DIR' && (git describe --tags --abbrev=0 2>/dev/null || echo 0.1.0)" | tr -dc '0-9.' | head -20)"
fi
PKG_ROOT="${UNIT}-v${VERSION}-${SHORT}"
TGT="$DEPLOY_ROOT/$PKG_ROOT"

# ---------------------------------------------------------------- 服务器上编译
if [ "$SKIP_BUILD" = 0 ]; then
  info "在服务器上编译($CODE_DIR,cargo build --release)"
  "${SSH[@]}" "set -e
    cd '$CODE_DIR'
    # 非交互 ssh 不读 ~/.profile,rustup 装的 cargo 不在 PATH 上:显式加载
    [ -f \"\$HOME/.cargo/env\" ] && . \"\$HOME/.cargo/env\"
    command -v cargo >/dev/null || { echo '服务器上没有 cargo:先跑 deploy/install-rust.sh' >&2; exit 1; }
    # ⚠ **限制并行度**:这台机器 72 核 / 32 GB(cargo 默认每个核一个 rustc,
    #   每个吃 1–2 GB ⇒ 需要 70–140 GB,会把机器压到 swap 风暴、
    #   sshd 拒绝新连接、链的 RPC 也不答)。
    #   2026-12-20 就是这么把生产节点机搞挂的(ping 通但端口全不通,持续 1.5 小时)。
    #   ⇒ 最多 8 个并行:8 × 1.5 GB ≈ 12 GB,留得下内存给节点自己。
    #   CARGO_BUILD_JOBS 可以按机器调;调大之前先看 free -m。
    (cd node && cargo build --release --locked --jobs \"\${CARGO_BUILD_JOBS:-8}\")
    test -x node/target/release/node
    echo \"  编好的二进制:\$(ls -l node/target/release/node | awk '{print \$5}') 字节\"
    mkdir -p '$TGT/bin' '$TGT/scripts' '$TGT/tools/explorer'
    install -m 0755 node/target/release/node '$TGT/bin/node'
    cp scripts/starter.sh scripts/health-check.sh scripts/test.sh scripts/upgrade.sh '$TGT/scripts/'
    rm -rf '$TGT/tools/explorer'
    cp -R tools/explorer '$TGT/tools/explorer'
    rm -rf '$TGT/tools/explorer/node_modules' '$TGT/tools/explorer/reference' '$TGT/tools/explorer/test'
    mkdir -p '$TGT/testnet' '$TGT/docs'
    cp testnet/gen.sh '$TGT/testnet/'
    cp docs/pilot/README.md '$TGT/docs/' 2>/dev/null || true
    echo '  装好了'"
fi

info "升级:现有版本 → $PKG_ROOT"
CUR="$("${SSH[@]}" "readlink -f $DEPLOY_ROOT/zhixing-testnet")"
echo "  当前:$CUR"

"${SSH[@]}" "set -e
  bash '$TGT/scripts/upgrade.sh' prepare '$CUR' '$TGT'
  # **用新版本的 starter.sh 停**,不是当前版本的。
  # 2026-11-14 那次事故(设计文档 §「差点双签的事故」第 3 条):旧版本的 stop 按**命令行
  # 路径字符串**认自己的进程,而节点是经软链接 /opt/deploy/zhixing-testnet/... 启动的,
  # 从真实路径执行时认不出 → 报「未运行」并**返回成功** → 新版本随即启动,同一数据目录
  # 出现两份进程(约 20 秒的双签窗口)。
  # 修复后的 starter.sh 按**数据目录**识别进程(扫描 /proc 里所有 node run --config X,
  # 读它的 data_dir 解析成真实路径),不依赖路径字符串;再加上节点程序自己持有的
  # <data_dir>/.node.lock 内核级独占锁,同一数据目录的第二份进程根本起不来。
  # 所以这里**必须用新版本的 stop**:当前版本的 stop 仍有那个缺陷。
  #
  # ZHIXING_CONFIG_DIR 指向**当前版本**的 config:此时 \$TGT/config 还不存在
  # (要等 copy-config 才创建),而两个版本的节点配置里 data_dir 是同一个
  # (/data/zhixing-testnet,链数据不随版本目录移动),所以按当前版本的配置找进程是对的。
  # 停之前先看链在不在出块:
  #   在出块 → stop 必须成功;**认不出**(返回非零)就是危险,必须停手。
  #   不在出块 → 节点本来就没在跑(早就崩了),部署是想把它拉起来,
  #            这时 stop 返回非零是正常的,不该拦住流程。
  # 高度在**服务器上**取(节点在那儿)——这一段就在服务器上跑,直接 curl。
  # ⚠ 这一段在**远端块里**(代码跑在服务器上),所以直接 curl;
  #   remote 是**本地**脚本里的 helper,远端没有 —— 2026-12-13 的部署
  #   就是因为写成 remote 'curl ...' 而报 'remote: command not found'。
  #
  # ⚠⚠ **这一段整体是双引号字符串**,ssh 之前 bash 会先展开它。
  #   所以**注释里也不能有反引号** —— 反引号里的内容会被当成命令执行。
  #   2026-12-20 的部署就是这么挂的:注释里写了一句带反引号的 remote 'curl ...',
  #   于是那句被当成命令跑,报 'remote: command not found'。
  #   同理,下面的 \$(curl ...) 必须**转义**:不转义的话本地会先执行那个 curl
  #   (本机没有节点,取不到高度)⇒ 变量变成空 ⇒ set -u 报 'unbound variable'。
  #   2026-12-21 的部署就挂在这一行。
  #   ⇒ 块里的双引号也要转义,变量引用也要转义(否则本地先展开)。
  WAS_UP=\"\$(curl -s --max-time 5 http://127.0.0.1:9221/height | tr -dc 0-9)\"
  sleep 8
  STILL_UP=\"\$(curl -s --max-time 5 http://127.0.0.1:9221/height | tr -dc 0-9)\"
  if [ -n \"\$WAS_UP\" ] && [ -n \"\$STILL_UP\" ] && [ \"\$STILL_UP\" -gt \"\$WAS_UP\" ]; then
    echo '  部署前链在出块 → 停掉它'
    ZHIXING_CONFIG_DIR='$CUR/config' bash '$TGT/scripts/starter.sh' stop
  else
    echo '  部署前链就没在出块(节点本来就停了)→ 跳过 stop,直接起新版本'
  fi
  # 停完再确认一次:**确认不了就不往下走**。
  #
  # ⚠ status 的退出码**不能**直接当作\"停掉了\":
  #   0 = 全部在跑;1 = 至少有一个停了;**2 = 认不出任何 node run 进程**
  #       (2 不等于\"停了\",只等于\"脚本没认出它们\")
  # 2026-12-12 那次部署,status 认不出旧节点、报\"全停了\"并返回成功(退出码 1),
  # 于是闸放行 → 起新版本 → 旧节点占着端口 → 新节点起来就死。
  #
  # 所以加一道**独立于进程识别**的判据:**链还在不在出块**。
  # 高度在涨 = 还有节点活着 = 停不掉 = 绝不能起新版本。
  H_PRE=\"\$(curl -s --max-time 5 http://127.0.0.1:9221/height | tr -dc 0-9)\"
  sleep 12
  H_POST=\"\$(curl -s --max-time 5 http://127.0.0.1:9221/height | tr -dc 0-9)\"
  echo \"  停后高度: \${H_PRE:-?} → \${H_POST:-?}\"
  if [ -n \"\${H_PRE:-}\" ] && [ -n \"\${H_POST:-}\" ] && [ \"\$H_POST\" -gt \"\$H_PRE\" ]; then
    echo '!! 停掉之后链还在出块 —— 旧节点**没停掉**(stop 认不出它们)。' >&2
    echo '!! 拒绝启动新版本:那会有两份进程争同一个数据目录。' >&2
    echo '!! 先查清楚为什么 stop 认不出进程(多半是配置路径与实际运行的不一致),' >&2
    echo '!! 确认后再执行本脚本。链数据没被动,H* 之前可以慢慢处理。' >&2
    exit 1
  fi
  echo '  旧节点已确认退出(链不再出块)'
  bash '$TGT/scripts/upgrade.sh' copy-config '$CUR' '$TGT'
  bash '$TGT/scripts/upgrade.sh' post-copy '$CUR' '$TGT'
  bash '$TGT/scripts/starter.sh' start"
  # 上面这条如果失败(新节点起来就死),当前状态是:
  #   - 旧节点**可能还在跑**(stop 认不出它们时它会报 not running 并返回成功);
  #   - 软链接仍指向旧版本(finalize 没做);
  #   - copy-config 已经把旧版本的节点配置改写成指向新版本目录了。
  # ⇒ 先看链还在不在出块:
  #   curl -s http://127.0.0.1:9221/height   # 连看两次,间隔 10 秒
  #   高度在涨 → 旧节点还活着,**先别再动**。查清为什么 stop 认不出进程
  #   (多半是节点实际用的 --config 路径与脚本读的不是同一份),或直接
  #   ssh -p 10022 $HOST 'ps -eo pid,args | grep "[n]ode run"'   # 看进程实际的 --config
  #   高度没涨 → 旧节点确实停了,新节点起不来,看新版本的日志:
  #   tail -30 $TGT/logs/n21.log

# 重放时间随链长增长:2026-11-25 在 118 万块上实测超过 6 分钟(原来按 1–2 分钟估,只等了 4 分钟,
# 健康检查超时退出,留下"进程已是新版、软链接还指着旧版"的半截状态——节点一重启就会跑回旧版本)。
# 现在等 20 分钟;真的等不到时,明确告诉运维当前处于哪一步、怎么补完或回退。
info "等节点追上历史(重放全部历史,链越长越久;最多等 20 分钟)"
if ! "${SSH[@]}" "bash '$TGT/scripts/health-check.sh' --level all --retries 200 --interval 6"; then
  echo >&2
  echo "!! 健康检查在 20 分钟内没通过。当前状态:" >&2
  echo "!!   节点进程已经是新版本($TGT),但软链接仍指向旧版本($CUR),finalize 还没做。" >&2
  echo "!!   这时节点一重启就会跑回旧版本——不要停在这一步。" >&2
  echo "!! 若节点其实还在重放:等它追上后补完(健康检查通过才做):" >&2
  echo "!!   ssh -p 10022 $HOST 'bash $TGT/scripts/health-check.sh --level all && bash $TGT/scripts/upgrade.sh finalize $CUR $TGT && ln -sfn $(basename "$TGT") $DEPLOY_ROOT/zhixing-testnet'" >&2
  echo "!! 若新版本有问题:回退到旧版本:" >&2
  echo "!!   ssh -p 10022 $HOST 'bash $TGT/scripts/starter.sh stop && bash $CUR/scripts/upgrade.sh copy-config $TGT $CUR && bash $CUR/scripts/starter.sh start'" >&2
  echo "!!   (停用 \$TGT 的 starter.sh:它按数据目录认进程,能真正停掉;copy-config \$TGT \$CUR" >&2
  echo "!!    把配置搬回 \$CUR 并改写路径,最后由 \$CUR 的 starter.sh 起旧版本。)" >&2
  exit 1
fi

"${SSH[@]}" "set -e
  bash '$TGT/scripts/upgrade.sh' finalize '$CUR' '$TGT'
  ln -sfn '$PKG_ROOT' $DEPLOY_ROOT/zhixing-testnet
  bash $DEPLOY_ROOT/zhixing-testnet/scripts/test.sh --suite smoke"

info "自检"
"${SSH[@]}" "set -e
  echo \"版本: \$(readlink -f $DEPLOY_ROOT/zhixing-testnet)\"
  $DEPLOY_ROOT/zhixing-testnet/scripts/starter.sh status
  echo -n '高度: '; curl -s http://127.0.0.1:9221/height; echo
  CODE=\$(curl -s -o /dev/null -w '%{http_code}' -X POST --data-binary '' http://127.0.0.1:9221/key-rotation)
  echo \"key-rotation 端点: HTTP \$CODE\"
  test \"\$CODE\" != '404' || { echo '换密钥端点不存在' >&2; exit 1; }
  echo -n '高度(再读一次): '; curl -s http://127.0.0.1:9221/height; echo"

echo
echo "== 完成:节点已升级到 $PKG_ROOT(社区 main $SHORT,服务器上编译)"
