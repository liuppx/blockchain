#!/usr/bin/env bash
# 一条命令走完"部署 → 激活域 → 发单元"。
#
# 前提:
#   - 社区 main 上已有根因修复(PR #49、#50)
#   - 域 4/5/6 的单元已核验(见 docs/RUNBOOK-STRUCTURE-2026-12-12.md)
#
# 顺序不能换:
#   部署 → 激活域 → 发单元
#   域没激活时链会拒收(knowledge domain N is not registered);
#   部署没做时生产二进制不认 [[domains]],加域会静默失效。
#
#   bash testnet/go-live.sh              # 域 4(物理)
#   bash testnet/go-live.sh 5            # 域 5(生物)
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

DOMAIN="${1:-4}"
case "$DOMAIN" in
  4) DIR=docs/pilot/base-science/physics ;;
  5) DIR=docs/pilot/base-science/biology ;;
  6) DIR=docs/pilot/base-science/math ;;
  *) echo "用法:$0 [4|5|6]" >&2; exit 2 ;;
esac

# 密钥路径从环境变量来,不写死本地路径(仓库不该出现任何人的本机目录)
: "${ZHIXING_KEY:?要设 ZHIXING_KEY(该账户的 keystore 文件路径)}"
KEY="$ZHIXING_KEY"
ACCT="${ZHIXING_ACCOUNT:-2}"
export ZHIXING_KEYSTORE_PASSWORD="${ZHIXING_KEYSTORE_PASSWORD:-$BOB_PW}"
export ZHIXING_RPC_TOKEN="${ZHIXING_RPC_TOKEN:?要设 ZHIXING_RPC_TOKEN}"

step() { printf '\n== %s\n' "$*"; }

step "1/5 部署最新构建(节点)"
if ! bash deploy/deploy-nodes.sh; then
  echo "!! 部署失败。**先别继续**——看它的输出;链数据没被动,链还在出块。" >&2
  echo "!! 若提示'认不出'节点,跑:bash /opt/deploy/zhixing-testnet/scripts/starter.sh diagnose" >&2
  exit 1
fi
echo "  部署完成。核对一下:"
curl -s --max-time 10 https://blockchain.yeying.pub/rpc/info?format=json | head -c 300; echo
echo "  (应当能看到 probation_blocks —— 有就说明新二进制在跑)"

step "2/5 激活域 $DOMAIN"
# 高度一次算好:领先 7200 块(约 2.5 小时)、取整百。
# 排多个域时每个错开 1200 块(≈25 分钟),域 4 先到、域 5 次之。
CUR_H="$(curl -s --max-time 10 https://blockchain.yeying.pub/rpc/height | tr -dc 0-9)"
H=$(( (CUR_H + 7200) / 100 * 100 + 100 ))     # 领先 7200 块、取整百
echo "  当前高度:$CUR_H → 激活高度:$H"
bash deploy/activate-domain.sh --id "$DOMAIN" --height "$H" --dry-run || exit 1
read -r -p "  dry-run 输出对吗?回车继续 / n 取消: " ans
case "$ans" in "" ) ;; * ) echo "已取消"; exit 1 ;; esac
bash deploy/activate-domain.sh --id "$DOMAIN" --height "$H" || exit 1
echo "  已排期。域 $DOMAIN 在高度 $H 起可用。"

step "3/5 等域激活(高度到了 $DOMAIN 就会出现在 domains 里)"
# 注意判据:**domains**(现在有效的)而不是 next。
# next = 有效域(height+1),新域只在**激活高度前 1 块**才出现在 next 里;
# 等 next 会一直等到它已经激活——那时就该看 domains 了。
# (activate-domain.sh 的注释里也是这么说的。)
for i in $(seq 1 150); do
  NOW="$(curl -s --max-time 10 https://blockchain.yeying.pub/rpc/domains?format=json \
    | python3 -c "import json,sys;print(' '.join(json.load(sys.stdin).get('domains',[])))")"
  case " $NOW " in
    *" $DOMAIN "*) echo "  域 $DOMAIN 已激活(高度 $H)"; break ;;
  esac
  sleep 60
done
case " $NOW " in
  *" $DOMAIN "*) ;;
  *) echo "!! 等了 150 分钟还没激活。先查:高度到 $H 了没有?节点是不是都在跑?" >&2
     echo "!! 链数据没被动,域没激活前发单元会被拒(域 $DOMAIN not registered)。" >&2
     exit 1 ;;
esac

step "4/5 发布 $DIR 的单元"
./tools/zx --account "$ACCT" --key "$KEY" --yes publish "$DIR" --domain "$DOMAIN" || exit 1

step "5/5 部署浏览器(词表里有新领域才能选)"
# 浏览器在**旧机**上,节点在**新机**上 —— 两台机器,两个部署脚本。
# 词表(tools/explorer/public/ns/v1/domains.jsonld)由这个脚本带上去;
# 不部署的话,网页上还是只有域 1/2/3,成员选不了新领域。
if ! bash deploy/deploy-explorer.sh; then
  echo "!! 浏览器部署失败。单元已经在链上了,只是网页上看不到新领域。" >&2
  echo "!! 之后单独跑 bash deploy/deploy-explorer.sh 即可。" >&2
  exit 1
fi

echo
echo "完成。核验见 docs/RUNBOOK-STRUCTURE-2026-12-12.md。"
