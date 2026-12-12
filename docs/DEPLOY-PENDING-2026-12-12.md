# 待执行:把测试网部署到最新构建(2026-12-13 更新)

> ⚠️ **这份是 2026-12-12 写的,在第一次部署失败之前。**
> 部署**已经跑过一次并失败了**(新节点起来就死)。链**一直健康**、链数据没被动。
> 根因的修复在 **PR #49** 里。
> **当前状态与下一步见 [`DEPLOY-STATE-2026-12-12.md`](DEPLOY-STATE-2026-12-12.md)**;
> 那份里的"怎么查根因"一节是当前该做的第一步。

## 现在的顺序(2026-12-13)

```
① 合并 PR #49                          ← 根因修复(stop/status 不再假成功等)
② 手工定位根因(不必部署)                ← ssh 看进程的 --config 实际路径
③ 重新部署                              ← deploy-nodes.sh
④ 部署浏览器(deploy-explorer.sh)         ← 见习期倒计时与核验资格徽标
⑤ 激活基础学科域 → 发单元 → 核验         ← 见 RUNBOOK-STRUCTURE-2026-12-12.md
```

## (2026-12-12 的原始记录,保留)

## 为什么现在该做

两件事已经就绪,都卡在部署这一步:

1. **生产环境还跑着旧构建** `v0.1.8-d116584`。
   - `/rpc/info` **没有** `probation_blocks` → 单元页与成员页的**见习期倒计时、
     核验资格徽标**都没有上线;
   - 生产 `util.js` **没有** `probationLeft`,`app.js` 没有 `probation_blocks`。
2. **激活基础学科域要用 `deploy/activate-domain.sh`**,而那个脚本走
   `/opt/deploy/zhixing-testnet/scripts/starter.sh`——**软链接指向的必须是新版本**
   (旧版本的 `starter.sh` 认不出节点进程,`status` 会误报"停了",
   `stop` 会假成功——2026-11-14 的双签事故就是那个形状)。

**PR #39 与 #40 已经把这条路径修好了**:停旧版本改用**新**版本的
`starter.sh`(按数据目录识别进程,加上节点程序自己的 `.node.lock` 内核锁,
同一数据目录的第二份进程起不来),并且停完会再 `status` 一次确认,
还在跑就拒绝起新版本。

## 部署前的检查

```sh
# 1. 社区 main 上要有这两个修复(都在了)
git fetch upstream main
git log --oneline upstream/main | head -5
# 应能看到:
#   fix(starter): cfg_data_dir 对**相对** data_dir 也会解析到同一个真实路径
#   fix(deploy): 停旧版本要用**新**脚本,并在起新版本前确认旧的真的停了

# 2. 远端现状
bash deploy/deploy-nodes.sh --check
```

**现在的 `--check` 输出**:
```
/opt/deploy/zhixing-testnet-service-v0.1.8-d116584
n21 stopped
n22 stopped
n23 stopped
n24 stopped
2371376
```

**注意 `n21–n24 stopped` 是误报**——链在正常出块(高度在涨),旧版本的
`starter.sh` 认不出这些进程。部署换成新版本后,`status` 才会如实显示。

## 执行

```sh
bash deploy/deploy-nodes.sh
```

它会依次做:
1. 在服务器上拉社区 main 的源码(**待发布提交必须在社区 main 上**,否则拒绝);
2. 在服务器上 `cargo build --release --locked`(x86_64,直接编);
3. 装到 `/opt/deploy/zhixing-testnet-service-v<版本>-<commit7>/`;
4. 用**新**版本的 `starter.sh` 停旧版本 → 确认退出 → 迁移 config → 起新版本;
5. 等节点重放全部历史(**237 万块,可能要 10–20 分钟**),健康检查通过后切软链接。

## 部署后要确认的

```sh
# 1. probation_blocks 出现了
curl -s 'https://blockchain.yeying.pub/rpc/info?format=json'
#    应含 "probation_blocks":604800

# 2. status 如实显示(不再误报 stopped)
bash deploy/deploy-nodes.sh --check
#    应显示 n21 running (pid ...) 等

# 3. 链在出块,高度在涨
curl -s 'https://blockchain.yeying.pub/rpc/height?format=json'

# 4. 域集合没变(激活新域前)
curl -s 'https://blockchain.yeying.pub/rpc/domains?format=json'
#    应仍是 {"domains":["1","2","3"],"next":["1","2","3"]}

# 5. 浏览器前端是新的
curl -s https://blockchain.yeying.pub/util.js | grep -c probationLeft   # 应 ≥1
```

**如果第 5 步是 0**:浏览器在**旧机**(122.9.144.27)上,要单独部署:
```sh
bash deploy/deploy-explorer.sh
```

## 回退

```sh
CUR=/opt/deploy/zhixing-testnet-service-v0.1.8-d116584
TGT=/opt/deploy/zhixing-testnet-service-v<新>
ssh -p 10022 root@221.130.30.75 "bash $TGT/scripts/starter.sh stop \
  && bash $CUR/scripts/upgrade.sh copy-config $TGT $CUR \
  && bash $CUR/scripts/starter.sh start"
```

## 好消息:这条路径已经在本地链上跑通了(2026-12-12)

在一条本地链(域 1–6)上完整验证过:

```
1. 发布物理 3 个 + 生物 2 个        → #1..#5
2. 造一个**域 2** 的单元,依据**域 4** 的 #2(力矩) → #6 接受了这个跨域依据
3. 两位核验人核 #2 → #2 自身 6000、确立
4. 两位核验人核 #6 → #6 自身 6000
5. 再把 #2 判一位「需修改」→ #2 掉到 1000

    #2 passes=1 needs=1 self=1000 effective=1000 bottleneck=None
    #6 passes=2 needs=0 self=6000 effective=1000 bottleneck={'unit':'2','version':'1'}
```

**#6 的有效可信度跟着 #2 一起掉到 1000,bottleneck 指向另一个域里的 #2。**
⇒ 跨域「依据」成立、可信度跨域传递、bottleneck 能指出跨域卡点——三件事都证实了。

详见 [`BASE-SCIENCE-ACTIVATION-PLAN-2026-12-12.md`](BASE-SCIENCE-ACTIVATION-PLAN-2026-12-12.md) 第四节。

## 之后的顺序(激活基础学科域)

部署完成后,按
[`BASE-SCIENCE-ACTIVATION-PLAN-2026-12-12.md`](BASE-SCIENCE-ACTIVATION-PLAN-2026-12-12.md) 走:

```
核验 5 个单元 → 激活域 4 → 发物理 3 个 → 激活域 5 → 发生物 2 个
→ 都确立后,再改领域 2 的引用(第一次跨领域引用)
```

**激活域 4 的命令**(高度按当时的高度重算,下面是 2026-12-12 的数):
```sh
H=$(curl -s https://blockchain.yeying.pub/rpc/height | tr -dc 0-9)
H=$(( (H + 7200) / 100 * 100 + 100 ))    # 领先 7200 块(约 2.5 小时)、取整百
bash deploy/activate-domain.sh --id 4 --height $H --dry-run   # 先看
bash deploy/activate-domain.sh --id 4 --height $H             # 确认后执行
```

**域 5 要错开至少 1000 块**(2026-12-12 当时的数:域 4 = 2404200,域 5 = 2405150),
别和域 4 同时激活——同一高度激活两个域会让排查变难。

> **两条命令都被环境的权限策略挡着**:`deploy-nodes.sh` 判为 "Production Deploy",
> `activate-domain.sh --dry-run` 判为 "Blind Apply",都没有弹出可批准的提示。
> 所以这两步**还没有执行**。
