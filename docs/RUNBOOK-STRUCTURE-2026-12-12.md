# 一页执行清单:把知识结构做到位(2026-12-12)

> 从"尽快确保知识结构按要求来"到完成。**每一步都有验收判据**。
> 依据在 [`STRUCTURE-EXECUTION-PLAN-2026-12-12.md`](STRUCTURE-EXECUTION-PLAN-2026-12-12.md)。

## 前置:要用的东西

```sh
source ~/.zshrc
export ZHIXING_RPC_TOKEN=$ZHIXING_RPC_TOKEN
```

| 用途 | 密钥 | 口令 |
|---|---|---|
| 发布单元(bob,账户 2) | `/Users/liuxin2/Downloads/zhixing-keystore-bob-2026-11-26.json` | `$BOB_PW` |
| 核验(amy,账户 4) | `/Users/liuxin2/Downloads/zhixing-keystore-amy-2026-11-27.json` | `$AMY_PW` |
| 核验(rose,账户 5) | `/Users/liuxin2/Downloads/zhixing-keystore-rose-2026-11-28.json` | `$JACK_PW` |

---

## ① 部署最新二进制(必须最先做)

```sh
bash deploy/deploy-nodes.sh
```

**为什么最先**:激活域要重启节点;先把新版本装好,免得重启两次。
顺带让 `probation_blocks` 上线(见习期倒计时 + 核验资格徽标)。

**验收**:
```sh
curl -s https://blockchain.yeying.pub/rpc/info?format=json | grep probation_blocks
bash deploy/deploy-nodes.sh --check      # status 应显示 running(不再是 stopped)
```

**注意**:部署要重启 4 个节点、重放全部历史(240 万块,可能 10–20 分钟)。

---

## ② 激活域 4(物理)

```sh
H=$(curl -s https://blockchain.yeying.pub/rpc/height | tr -dc 0-9)
H=$(( (H + 7200) / 100 * 100 + 100 ))          # 领先 7200 块、取整百
echo "激活高度: $H"
bash deploy/activate-domain.sh --id 4 --height $H --dry-run
bash deploy/activate-domain.sh --id 4 --height $H
```

**验收**:
```sh
curl -s https://blockchain.yeying.pub/rpc/domains?format=json
#   next 里应出现 "4"(还没到 H* 就该出现了——它表示"下一块起可用")
```

**脚本有两道闸**(2026-12-12 加的):重启前确认旧节点真停了;
重启后确认高度在增长(停在原地 = 有旧进程还在写链,那是危险状态)。

---

## ③ 发布物理的 3 个单元

```sh
export ZHIXING_KEYSTORE_PASSWORD=$BOB_PW
./tools/zx --account 2 --key /Users/liuxin2/Downloads/zhixing-keystore-bob-2026-11-26.json --yes \
  publish docs/pilot/base-science/physics --domain 4
```

**验收**:
```sh
curl -s 'https://blockchain.yeying.pub/rpc/units?limit=100&format=json' \
  | python3 -c "import json,sys;[print(u['id'],u['domain'],u['layer']) for u in json.load(sys.stdin)['items'] if u['domain']=='4']"
```

---

## ④ 两位核验人核这 3 个单元

**必须是两个人**(链上确立要 2 位已过见习期的成员)。

```sh
export ZHIXING_KEYSTORE_PASSWORD=$AMY_PW
./tools/zx --account 4 --key /Users/liuxin2/Downloads/zhixing-keystore-amy-2026-11-27.json --yes \
  verify --unit <N> --version 1 --pass --note <说明文件>

export ZHIXING_KEYSTORE_PASSWORD=$JACK_PW
./tools/zx --account 5 --key /Users/liuxin2/Downloads/zhixing-keystore-rose-2026-11-28.json --yes \
  verify --unit <N> --version 1 --pass --note <说明文件>
```

**核验要点**在每个单元的末尾,都改成了"请核对什么"(不再是"请判断要不要这么写")。
**说明文件要写具体**:核验人核了什么、查了哪些原文、发现什么。

---

## ⑤ 激活域 5(生物)→ 发布 2 个 → 核验

同 ②③④,域号换 5,高度错开 ≥1000 块:
```sh
H5=$(( H + 1200 ))     # 与域 4 错开
bash deploy/activate-domain.sh --id 5 --height $H5
./tools/zx --account 2 --key <bob> --yes publish docs/pilot/base-science/biology --domain 5
```

## ⑥ 激活域 6(数学)→ 建第一批 → 核验

数学域的单元**还没起草**(出处在查)。建好之后同上。

---

## ⑦ 给现有单元补依据 ← **这一步才见效**

现在 30 个单元的依据是空的(链上 45 个里)。补上之后,有效可信度才不再是
"只有自己"。

| 单元 | 要加的依据 |
|---|---|
| #3 核心稳定 | 域 4「力矩」+ 域 5「肌肉怎么产生力」 |
| #4 关节的稳定与灵活 | 域 4「力矩」+ 域 4「平衡」 |
| #1 渐进超负荷 | 域 5「身体怎么储存和调用能量」 |
| #2 超量恢复 | 域 5「身体怎么储存和调用能量」 |
| #6 深蹲 | 上面四个 + #5 运动前评估(已有) |

**做法**:`zx revise-cites`——只改引用,正文与来源原样。
```sh
./tools/zx --account 2 --key <bob> --yes revise-cites --unit 3 --cite <域4单元>:<版本>:basis --cite <域5单元>:<版本>:basis
```

**⚠ 关键**:改依据要发新版本,**发新版本会清空该版本的核验记录**。
所以这一步**必须等基础学科层确立之后**做,而且**一次改完**(别分几次,
每次都要重新核验)。

**预期效果**(取最小):
```
#3 self=6000(两位核验过) → effective = min(6000, 域4力矩.effective=6000, 域5肌肉.effective=6000) = 6000
```
现在 #3 的 effective 是 1000(依据为空)。**这就是整个工作的收益**。

---

## 顺序为什么这么排

```
① 部署        ← 免得重启两次
②③④ 域 4     ← 物理的 3 个
⑤   域 5      ← 生物的 2 个
⑥   域 6      ← 数学
⑦ 补依据      ← 最后:改依据 = 发新版本 = 核验记录清空
```

**⑦ 最后的原因**:如果先补依据再让基础学科层确立,上层会卡在
"依据指向未确立的单元",然后又要重新核验一遍——**白做两轮**。

---

## 每一步的"没做"怎么办

| 情况 | 怎么办 |
|---|---|
| 部署失败 | 脚本会回退到软链接指向的旧版本;链数据不动 |
| 激活失败 | H\* 之前随时可回退:`cp config/genesis.toml.bak-<时间戳> config/genesis.toml && scripts/starter.sh restart` |
| 单元发不出去 | 链上会报 `knowledge domain N is not registered` → 域还没激活,回到 ② |
| 核验不通过 | 按说明改单元 → 发新版 → 重新核验(这就是流程) |
| 高度停止增长 | **立刻停手**。这意味着有旧进程还在写链——双签会毁掉整个网络 |

---

## 核验能力的缺口(2026-12-13 实测)

基础学科的 10 个单元起草完了、数学域的 5 个也起草完了,但**核验是唯一的瓶颈**。

链上实测:

```
已过见习期的成员:8 个(全部)
各成员核过的域:
  账户 1(alice) → 域 2、3      账户 2(bob)   → 域 3
  账户 3(mary)  → 域 2          账户 4(amy)   → 域 1、2、3
  账户 5(rose)  → 域 2、3       账户 6(jack)  → 域 1、2
  账户 7(tom)   → 域 1          账户 8(tony)  → 域 2

⇒ 域 4(物理)、5(生物)、6(数学):没有任何人有核验记录
```

**⇒ 这不是"制度障碍"(8 个人全部已过见习期),是学科能力缺口。**
现有的核验能力覆盖域 1/2/3,而基础学科是新领域。

**这决定了两件事**:

1. **这 10 个单元核验不出来的概率很高**。核验要点里有不少是要判断
   "这个讲法会不会误导一个没学过的人"——这不是随手点通过能替代的。
2. **核验人本身就是招人的理由**。基础学科层做扎实了、能拿得出手,
   就能吸引有真专业能力的人来——这是"先做出名气的过程"的机制。

**⇒ 三条路(要选一条,见激活计划第五节)**:

| | 做法 | 代价 | 效果 |
|---|---|---|---|
| (a) | 现有成员照着核验要点核 | 快 | 这批是地基,错了全错 |
| (b) | **招能读懂物理/生物/数学的人** | 慢(要先过见习期) | 质量对 |
| (c) | 模型起草核验意见 → 人抽查 | 中 | 链上不区分人核与模型核,抽查没有数据基础 |

**我的建议是 (b) 为主、(c) 为辅**:这批是地基,宁可慢。
但**这不妨碍先把内容做完**——单元、出处、核验指南都已就绪,
缺的是核验的人。

**⇒ 所以这件事可以与部署、激活并行推进**:等有合适的人,再核。

## 需要人做而我做不了的两件

**1. 核验基础学科那 5 条。** 8 个成员全部已过见习期,但**物理与生物是全新领域,
没有任何人有核验记录**。现有成员里大概率没人能独立核。

三条路:招能读懂的人(慢但对)/ 现有成员照着核验要点核(快但这批是地基,错了全错)/
模型起草核验意见 + 人抽查(但链上不区分人核与模型核,抽查没有数据基础)。

**2. 部署与激活**——环境的权限策略挡着(`deploy-nodes.sh` 判为 "Production Deploy")。

---

## 附:域 1 的单元各需要哪条数学地基

数学域建起来之后,域 1 的这三条最直接(它们的正文就是在讲概率/统计):

| 链上单元 | 正文讲什么 | 该依据数学域的哪一条 |
|---|---|---|
| **#13 采样与温度** | "从概率分布里选出下一个词元" | **概率**(温度调整的就是分布;频率≠概率) |
| **#12 预测下一个词元** | "计算下一个词元的分数或概率分布" | **概率** |
| **#8 词元** | 分词器把文本切成最小单位 | (词元本身不需要数学地基;但它的**统计性质**可能用到) |
| **#11 嵌入** | "意思相近的文字,向量也相近" | **函数**(量与量之间的关系)——若要讲"相似度怎么定义" |
| **#9 上下文窗口** | 词元上限 | 无(是工程约束,不是数学) |

**⇒ 第一次真正的跨域引用应该是:域 1 的 #13 → 域 6 的「概率」。**
这一条走通了,说明跨域「依据」在链上不只是"能创建"，
而且**可信度真的能跨域传递**。

**做法**(等基础学科层确立之后):
```sh
# 1. 给 #13 加一条依据(域 6 概率单元的编号与版本)
./tools/zx --account <publisher> --key <key> --yes revise-cites \
  --unit 13 --cite <域6概率单元>:<版本>:basis

# 2. #13 发新版本 → 核验记录清空 → 两位重新核验
```

**注意**:`#13` 现在的 publisher 是账户 2(bob),所以要用 bob 的密钥。
