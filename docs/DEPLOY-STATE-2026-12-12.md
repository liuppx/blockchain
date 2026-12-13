# 测试网部署:当前状态与下一步(2026-12-12 23:40)

> **链是健康的,链数据没被动。** 但部署**没有完成**,需要接着做。
> 这份写清楚"现在是什么状态""为什么停在这""怎么接着做"。

## 一、现在的状态(实测)

| 项 | 值 |
|---|---|
| 链高度 | 2415100(在涨,10 秒 +8) |
| genesis_hash | `114326ee015a4817d9369b94d8bcad84060bad0a222b7a95412d61b5a2b5fd6d`(与部署前一致) |
| 软链接 | `/opt/deploy/zhixing-testnet` → `zhixing-testnet-service-v0.1.8-d116584`(**仍是旧版**) |
| 跑着的二进制 | **仍是旧版**(`/info` 里没有 `probation_blocks`) |
| 新版本目录 | `/opt/deploy/zhixing-testnet-service-v0.1.0-f8cb22b`(**已编好、已装**) |

**⇒ 链上什么都没变。** 新二进制编好了装好了,但没跑起来;软链接没切;
`finalize` 没做。**部署是"半途"状态,但不是"损坏"状态。**

## 二、发生了什么

```
① 在服务器上编译新版本(4 分 03 秒)          ✓ 成功
② 装到 zhixing-testnet-service-v0.1.0-f8cb22b  ✓ 成功
③ upgrade.sh prepare                          ✓ ok
④ starter.sh stop                            ✗ 报 "n21..n24 not running" 并**返回成功**
⑤ copy-config(旧版 config → 新版目录,改写路径)  ✓ 成功
⑥ starter.sh start                           ✗ 四个新节点起来就死
```

**④ 是关键**:`stop` 报"未运行"却**返回成功**,于是流程继续往下走。
但**旧节点其实还在跑**(链一直在出块)——`stop` 认不出它们。

**⑥ 因此必然失败**:旧节点占着 9021–9024 与 RPC 端口,新节点起来就撞端口。

**⇒ 危险没有发生**:节点程序自己持有 `<data_dir>/.node.lock` 的**内核级独占锁**,
同一数据目录的第二份进程**根本起不来**。所以没有双签,链没有分叉。

## 三、为什么 `stop` 认不出(已缩小到一步)

`starter.sh` 认进程靠扫 `/proc/*/cmdline`,找 `node run --config X`,
读 X 里的 `data_dir`,解析成真实路径再比较。

**已排除的可能**:
- `data_dir` 的值:两个版本都是 `/data/zhixing-testnet/n2{1..4}`,`copy-config` 只改
  `$TARGET/config` 里的文件、不动 `data_dir`;
- 配置文件的路径:节点进程的 `--config` 参数是启动时定死的,指向旧版本目录,
  那份文件还在(`copy-config` 只写 `$TARGET/config`);
- 旧版脚本有没有这个修复:`d116584` 的 `starter.sh` **有** `pids_using_data_dir`(6 处)与 `.node.lock`(2 处);
- **"进程是用软链接路径起的"这个假设** —— 本地用 Python 逐字复现了识别逻辑验证过:
  进程用真实路径起、**或用软链接路径起,都能匹配上**。所以它不是原因。

**还剩两种可能,一次就能分辨**:
1. 进程命令行里 `--config` 的**实际值**与脚本读的那份不是同一个文件;
2. 进程 `--config` 指向的那个文件**已经不存在**(readlink -f 失败 → 读不出 data_dir
   → 认不出)。

### 怎么查:手工一条命令就能定位(不必等部署)

`diagnose` 子命令只在**新版** `starter.sh` 里(还没部署到服务器),
但它自动化的那部分,手工看一眼就够:

```sh
ssh -p 10022 root@221.130.30.75 'ps -eo pid,args | grep "[n]ode run"'
```

**看输出里 `--config` 后面那个路径**——它就是判据:

| 看到的 | 含义 | 下一步 |
|---|---|---|
| 指向**已删除**的目录 | `readlink -f` 失败 → `proc_config` 退回字面路径 → 读不出 `data_dir` → **认不出** | 恢复那份配置(或让节点用新路径重启) |
| 指向**与脚本读的不是同一份** | 两边算出的 `data_dir` 不同 → 认不出 | 查为什么配置有两份 |
| 指向的路径**看起来正常** | 那问题在 `data_dir` 的解析上 | 跑 `diagnose`(需先部署)看两边算出的字符串 |

顺带核一下那份配置还在不在:
```sh
ssh -p 10022 root@221.130.30.75 'ls -l /opt/deploy/zhixing-testnet-service-v0.1.8-d116584/config/node2*.toml'
```

### 部署之后:`diagnose` 子命令自动做这件事

```sh
bash /opt/deploy/zhixing-testnet/scripts/starter.sh diagnose
```

它把每个 `node run --config X` 进程的 PID、`--config` 的**原始值**与解析后的值、
从该配置算出的 `data_dir`、与脚本自己算出的 `data_dir` 的对比都打出来,
并在末尾给出"看见 N 个进程、其中 M 个 data_dir 不一致"。

## 四、接着怎么做

> **2026-12-13 更新**:根因修复已合并(PR #49、#50),CI 在 Ubuntu 与 macOS 上都绿。
> 所以下面的"第二步:按 diagnose 的输出修 starter.sh"**已经做完了**——
> 修的是三处:`stop`/`status` 不再假成功、路径归一收敛到同一个函数、
> 部署闸改成"链还在不在出块";另加了 `diagnose` 子命令。
> **现在只剩"重新部署"这一步。**

### 原本的第一步:跑 diagnose(只读)

```sh
bash /opt/deploy/zhixing-testnet/scripts/starter.sh diagnose
```

### 第二步:按 diagnose 的输出修 `starter.sh`

大概率是 `proc_config` 里那个 `readlink -f` 失败时**退化成了字面路径**
(`readlink -f "${args[$((i+1))]}" 2>/dev/null || printf '%s' "${args[$((i+1))]}"`),
于是 `cfg_data_dir` 拿到的是字面路径,与脚本读到的真实路径对不上。

**修法**:`pids_using_data_dir` 里**两边都做同样的归一**
(`want` 也用 `cfg_data_dir` 的两步解析算一遍),而不是假定它已经是真实路径。

### 第三步:重新部署

**修复已在社区 main(PR #49、#50),CI 全绿。** 现在直接跑:

```sh
bash deploy/deploy-nodes.sh
```

**这次那道新闸会挡住**:停完如果链还在出块,就拒绝起新版本并说明怎么办。
不会再出现"stop 假成功 → 起新版本 → 撞端口 → 失败"的半途状态。

**如果还失败**:跑 `starter.sh diagnose`,它会打出每个进程的 `--config` 原始值、
解析后的值、算出的 `data_dir`,以及与脚本自己算的是不是同一个字符串。

**如果 stop 报"认不出"并返回非零**:那说明脚本还是认不出那些进程
(配置路径与实际运行的不一致)。此时**不要**绕过它去起新版本——
先看 diagnose 的输出。

### 第四步(可选):清理旧版本目录

`zhixing-testnet-service-v0.1.8-d116584` 与 `zhixing-testnet-service-v0.1.0-f8cb22b`
两个目录都在。部署成功、软链接切换、新版本跑起来之后,旧目录可以删
(保留上一版用于回退是惯例,所以**先别删**)。

## 五、这次失败暴露的脚本问题(已修,PR #49)

**① 那道"停完确认"的闸形同虚设。**
它只看 `starter.sh status` 的退出码,而退出码是"是否**全部**还在跑";
status 自己认不出进程时报"全停了"(退出码 1)——闸就放行了。

**⇒ 换成独立于进程识别的判据:链还在不在出块。**
停完记一次高度、等 12 秒再记一次:高度在涨 = 还有节点活着 = 停不掉 =
**绝不能起新版本**。

**② `start` 失败时脚本什么都不说就退出了。**
而当时的状态很让人困惑(说停了说没停、说跑着又报没运行)。
补上了说明与处置办法。

## 五之二、"加域不改链的身份"——本地实测过

这是"不需要重置测试网"的**机制层证据**。往创世里追加一行
`[[domains]] id = 4 height = H` 前后,`node genesis-hash` 的输出:

```
genesis_hash 84a64d62…   ← 两边完全相同
state_root   d05cce9d…   ← 两边完全相同
validators   1            ← 两边完全相同
upgrades     none      →  domain-4@2404200     ← 只有这行变了
```

**领域集合不进创世哈希**(与 `[[upgrades]]` 同理),所以:

- 链的身份(genesis_hash)不变 ⇒ **已有的区块全部照旧有效**;
- state_root 在 H* 之前不变 ⇒ H* 之前每个字节都与加域前相同;
- 从 H* 起,"这一刻能用哪些领域"多一个编号,折进 state_root。

**⇒ 域 4/5/6 可以按高度激活,不需要重置链、不需要迁移数据。**

`deploy/activate-domain.sh` 在真正动手前会自己核这一条
(它临时追加一行,比对新旧哈希,不一致就中止)。

## 六、链上不受影响的证据

- genesis_hash 未变(链的身份没变);
- 高度持续增长(有节点在正常出块);
- `/info` 无 `probation_blocks` ⇒ 跑着的仍是旧二进制,新版本从未接管;
- 软链接仍指向旧版本 ⇒ `finalize` 没做,重启不会跑回"半新半旧"的版本。
