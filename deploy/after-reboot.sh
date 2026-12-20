#!/bin/bash
# 新机重启后跑这个(在本地执行)。
#
# 背景:2026-12-20 我在服务器上直接跑冷编译(cargo 默认 72 核全开、每个 rustc
# 1–2 GB),把 32 GB 的机器压到 swap 风暴,sshd 起不来、链的 RPC 也不答。
# 需要硬重启。详见 docs/NODE-OUTAGE-RECOVERY-2026-12-20.md。
#
# 这个脚本:**不依赖 PR #60**(给构建加 --jobs 8)也能安全恢复。
#
#   bash deploy/after-reboot.sh
#
# 它做三件事:
#   1. 核对链数据(genesis 与高度)—— 重启不该丢任何东西,核一下;
#   2. 拉社区 main;
#   3. **限并行度**编译 + 装到新版本目录 + 切软链接 + 起节点。
set -uo pipefail

JOB="${CARGO_BUILD_JOBS:-8}"        # 8 × 1.5 GB ≈ 12 GB,留得下内存给节点自己
HOST="${HOST:-root@221.130.30.75}"

ssh -p 10022 "$HOST" "set -e
  cd /root/code/blockchain
  git pull origin main

  echo '=== 1. 链数据核对(重启不该丢东西) ==='
  echo -n '  genesis: '; curl -s --max-time 5 http://127.0.0.1:9221/genesis || echo '(节点没在跑)'
  echo -n '  高度:   '; curl -s --max-time 5 http://127.0.0.1:9221/height || echo '(节点没在跑)'

  echo '=== 2. 限并行度编译($JOB 个并行) ==='
  . \"\$HOME/.cargo/env\" 2>/dev/null || true
  (cd node && cargo build --release --locked --jobs $JOB)

  echo '=== 3. 装到新版本目录 ==='
  # 复刻 deploy-nodes.sh 的安装步骤(它把编译与安装放在同一个 if 里,
  # 所以 --skip-build 会连安装一起跳过 —— 不能用它)。
  COMMIT=\$(git rev-parse --short HEAD)
  VERSION=\$(git describe --tags --abbrev=0 2>/dev/null || echo 0.1.0)
  TGT=/opt/deploy/zhixing-testnet-service-v\$VERSION-\$COMMIT
  mkdir -p \"\$TGT/bin\" \"\$TGT/scripts\" \"\$TGT/tools/explorer\" \"\$TGT/testnet\" \"\$TGT/docs\"
  install -m 0755 node/target/release/node \"\$TGT/bin/node\"
  cp scripts/starter.sh scripts/health-check.sh scripts/test.sh scripts/upgrade.sh \"\$TGT/scripts/\"
  rm -rf \"\$TGT/tools/explorer\"
  cp -R tools/explorer \"\$TGT/tools/explorer\"
  rm -rf \"\$TGT/tools/explorer/node_modules\" \"\$TGT/tools/explorer/reference\" \"\$TGT/tools/explorer/test\"
  cp testnet/gen.sh \"\$TGT/testnet/\"
  echo \"  装好了:\$TGT\"

  echo '=== 4. 切软链接 + 起节点 ==='
  # 停旧的(用**当前版本**的 starter.sh),再切软链接,再起新的。
  CUR=\$(readlink -f /opt/deploy/zhixing-testnet)
  echo \"  当前:\$CUR\"
  \"\$CUR/scripts/starter.sh\" stop 2>/dev/null || true
  ln -sfn \"\$TGT\" /opt/deploy/zhixing-testnet
  \"\$TGT/scripts/starter.sh\" start

  echo '=== 5. 健康检查 ==='
  sleep 10
  \"\$TGT/scripts/health-check.sh\" --level all --retries 30 --interval 6 || echo '  ⚠ 健康检查没过,看日志'
  echo -n '  高度: '; curl -s --max-time 5 http://127.0.0.1:9221/height
  echo
"
