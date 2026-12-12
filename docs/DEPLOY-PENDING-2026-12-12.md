# 待执行:把测试网部署到最新构建(2026-12-12)

> **这一步还没做**——`bash deploy/deploy-nodes.sh` 被环境的权限策略挡着
> (判为 "Production Deploy",且没有弹出可批准的提示)。
> 这份是给能执行的人(你)准备的,照着跑就行。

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

## 之后的顺序(激活基础学科域)

部署完成后,按
[`BASE-SCIENCE-ACTIVATION-PLAN-2026-12-12.md`](BASE-SCIENCE-ACTIVATION-PLAN-2026-12-12.md) 走:

```
核验 5 个单元 → 激活域 4 → 发物理 3 个 → 激活域 5 → 发生物 2 个
→ 都确立后,再改领域 2 的引用(第一次跨领域引用)
```

**激活域 4 的命令**:
```sh
H=$(( $(curl -s https://blockchain.yeying.pub/rpc/height | tr -dc 0-9) + 3600 ))
H=$(( (H / 100 + 1) * 100 ))     # 取整百
bash deploy/activate-domain.sh --id 4 --height $H --dry-run   # 先看
bash deploy/activate-domain.sh --id 4 --height $H             # 确认后执行
```

**域 5 要错开至少 1000 块**,别和域 4 同时激活。
