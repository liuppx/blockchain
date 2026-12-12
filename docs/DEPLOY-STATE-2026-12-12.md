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

## 三、为什么 `stop` 认不出(还没定位)

`starter.sh` 认进程靠扫 `/proc/*/cmdline`,找 `node run --config X`,
读 X 里的 `data_dir`,解析成真实路径再比较。

**已排除的可能**:
- `data_dir` 的值:两个版本都是 `/data/zhixing-testnet/n2{1..4}`,`copy-config` 不改它;
- 配置文件的路径:节点进程的 `--config` 参数是启动时定死的,指向旧版本目录,
  那份文件还在(只是内容被 `copy-config` 改写过);
- 旧版脚本有没有这个修复:`d116584` 的 `starter.sh` **有** `pids_using_data_dir`(6 处)与 `.node.lock`(2 处)。

**还没查的**:节点进程命令行里 `--config` 的**实际值**。
这是唯一能确定答案的东西,需要服务器上看:

```sh
ssh -p 10022 root@221.130.30.75 'ps -eo pid,args | grep "[n]ode run"'
```

把输出的 `--config` 路径,与
`/opt/deploy/zhixing-testnet-service-v0.1.8-d116584/config/node21.toml` 对一下,
就知道差在哪。

## 四、接着怎么做

### 第一步:查清 `--config` 的实际路径(只读)

```sh
ssh -p 10022 root@221.130.30.75 'ps -eo pid,args | grep "[n]ode run"'
```

### 第二步:按查到的原因修 `starter.sh`

**最可能的情况**:节点是用**软链接路径** `/opt/deploy/zhixing-testnet/scripts/starter.sh`
起的,所以进程的 `--config` 是 `/opt/deploy/zhixing-testnet/config/node21.toml`。
而 `proc_config` 会 `readlink -f` 把它解析成真实路径 → 应该没问题……
但如果 `readlink -f` 因为某种原因失败,`cfg_data_dir` 拿到的就是**字面路径**,
与脚本读到的**真实路径**对不上 → 认不出。

**修法**:`cfg_data_dir` 已经是"两步解析"(先解析父目录再接末段);
若仍不行,就让 `pids_using_data_dir` **两边都做同样的归一**
(把 `want` 也用同一个函数算一遍),而不是假定它已经是真实路径。

### 第三步:重新部署

**修好 `starter.sh` 之后**,先把修复发到社区 main、部署到服务器,再跑
`deploy-nodes.sh`。**这次那道新闸会挡住**:停完如果链还在出块,就拒绝起新版本
并说明怎么办。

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

## 六、链上不受影响的证据

- genesis_hash 未变(链的身份没变);
- 高度持续增长(有节点在正常出块);
- `/info` 无 `probation_blocks` ⇒ 跑着的仍是旧二进制,新版本从未接管;
- 软链接仍指向旧版本 ⇒ `finalize` 没做,重启不会跑回"半新半旧"的版本。
