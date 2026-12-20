#!/bin/bash
# 新机重启后跑这个(在本地执行)。
#
# ⚠ 关键:PR #60(给构建加 --jobs 8)可能还没合并 ⇒ 服务器上拉到的脚本
#   还是"不限并行度"的那版,72 核上会再把机器压垮。
#   ⇒ 这里**不依赖那个 PR**:自己设 CARGO_BUILD_JOBS 环境变量,
#     deploy-nodes.sh 会用它(前提是它支持这个变量名)。
#   ⇒ 如果服务器上的脚本还不认这个变量,退回到手动编 + 限并行度。
set -uo pipefail
REMOTE='cd /root/code/blockchain && git pull origin main'

ssh -p 10022 root@221.130.30.75 "set -e
$REMOTE
echo '=== 链数据核对 ==='
echo -n '  genesis: '; curl -s --max-time 5 http://127.0.0.1:9221/genesis || echo '(节点没在跑)'
echo -n '  高度:   '; curl -s --max-time 5 http://127.0.0.1:9221/height || echo '(节点没在跑)'
echo '=== 部署(限并行度:8) ==='
if grep -q 'CARGO_BUILD_JOBS' deploy/deploy-nodes.sh; then
  echo '  脚本已支持 CARGO_BUILD_JOBS ⇒ 用它'
  CARGO_BUILD_JOBS=8 bash deploy/deploy-nodes.sh
else
  echo '  ⚠ 脚本还不认 CARGO_BUILD_JOBS(PR #60 没合并)'
  echo '  ⇒ 手动限并行度编,然后走部署脚本的安装步骤(用 --skip-build)'
  (cd node && cargo build --release --locked --jobs 8)
  SKIP_BUILD=1 bash deploy/deploy-nodes.sh
fi
"
