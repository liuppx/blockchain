# 外部评审的核实结果(2026-12-11)

那份评审提了 12 条问题。逐条核实后:**8 条是真缺陷,4 条要么说重了、要么本来
就是提案而不是已承诺的规格**。已修的都在 PR #38 里。

## 真缺陷(已修)

### 1. `zx follow --unit` 会跟进「参见」——最要紧的一条

`tools/zx` 的 `cmd_follow` 遍历**所有** cites,不区分类型。而链上 `stale_cites`
只统计「依据」(`node/src/knowledge.rs` 的 `credibility_memo` 只遍历
`CiteKind::Basis`)。

**为什么这条最要紧**:跟进要**发新版本**,而链上的核验记录是**版本级**的
(v1 的核验不带到 v2,`node/src/knowledge.rs` 的测试 "v1 verifications do not
carry to v2")。所以跟进一条不传递可信度的「参见」,等于把一个已确立单元的
通过数清零。

**实测规模**:线上有 **18 个单元**正处在这种状态,其中包括 passes=2 的已确立单元
——#1、#30、#32、#37。#37 就是"不足十分钟的快走也能计入每周有氧活动量吗"
那条,两位核验人(rose、jack)刚签过。

**修完逐个跑过**:18 个单元全部正确报「无需跟进」;#6(依据真的过时)仍然正常提示
"依据 #1 v2→v3 …"。

### 2. 引用类型被静默降级

目录导入路径写的是 `kind = "basis" if c.kind == "依据" else "see-also"`。
链上本来就有 `CiteKind::Supersedes`(codec.rs 的 kind 2),`zx create` 也一直接受
`basis|see-also|supersedes`——**只有目录导入这条路漏了**。

后果:Markdown 里写「取代」会被发布成「参见」,取代关系与生命周期全错,
而且**链上不报错**,事后也看不出来。

修法:映射只在一处定义(`kgraph.cite_kind`),不认识的类型直接报错;
「取代」也参与拓扑排序(被取代的单元必须先存在)。

### 3. 自核验检查用错字段

`zx verify` 比的是 `unit["author"]`,而链上规则(`ChainError::SelfVerify`,
`node/src/lib.rs:2616`)比的是 **op.actor 与该版本的 publisher**。

两者可以不同:别人给你发过新版本后,原作者核验那个新版本是**允许**的。
线上单元 #30 就是这种(author 是 8,v4 的 publisher 是 2)。

`verify-many` 原来连预检查都没有——签完、提交,才被链拒绝。

### 4. 答案文件可以省条目

`verify_answer_key` 只遍历 `key["planted"]`,**从不检查 plants.json 里的条目
是不是都被覆盖了**。组织者省掉一个"没人抓到"的埋错版本,那个版本在指标里
就被当成"干净版本",把"发现率"抬高。

先承诺、后公开的审计意义就在这一步:承诺过的东西必须全部兑现。

### 5. 只给承诺、不给答案文件时,仍打印"答案文件已核对"

`tools/pilot_metrics.py` 的那句 print 在 `if key is not None` **外面**。
那时根本没核对过答案。现在分开说。

### 6. 两处失效的相对链接

`docs/pilot/education/README.md:94` 与 `docs/pilot/llm/README.md:65` 用的是
`../tools/zx.md`,从这两个目录解析指向**不存在的** `docs/pilot/tools/zx.md`。

### 7. `activate-domain.sh` 的重复检查会误报

`grep -qE '^id = $DOMAIN_ID$'` 扫的是**整个创世文件**。创世里还有
`[[accounts]]`、`[[validators]]`、`[[reviewers]]`,它们也有 `id = N` 这一行。
于是领域 3 的编号撞上一个 id = 3 的账户时,脚本会误报"已经有这个领域"。
(本地用一份真实形状的创世验过:旧的 grep 误报,新的 awk 正确。)

### 8. 教育领域的引用条数对不上

正文说 30 条,表格加起来是 31(13+9+7+2)。查清楚了:第一轮核了 30 条,
第二轮补查又找出 1 条编造的出处(Birnbaum 2006),**表格更新过而正文没跟上**。

## 说重了或本来就是提案的

### P1#4「新增领域的监控有激活前盲点」——说重了

评审说"一旦漏掉两个节点到 H*,4 验证人网络会停摆"。前半句对,后半句不准确。

`activate-domain.sh` **已经**逐节点比对了 4 个节点的 `genesis-hash` 输出
(第 120 行),断言它们**完全一致**且都含 `domain-N@H`;而且 4 个节点共用同一份
创世文件,所以那里不会分叉。评审没看到这一段。

但**残余风险是真的**:`monitor-testnet.sh` 只比 `/domains` 的 `next`,
而 `next` 在 H* 之前对"排上了"和"没排上"的节点是**同一个集合**。
所以给监控补了一项:逐节点直接读创世、比**时刻表本身**。

### P3#9「领域硬编码」——大部分不是问题

`cmd` 的领域编号本来就读词表(`domain_ids()`);`testnet/gen.sh` 的 focus
白名单是测试网fixture。但 `cmd knowledge` 的目录→编号映射确实写死了。
现在三个地方都读词表(词表里给每个领域加一个 `drafts` 字段)。

### 粒度标记「未实现」——那是提案,不是已承诺的规格

`docs/design/interpretability-metric.md` §8 写的是"先做 1 和 2",其中 1
(呈现层)已做。2 是**自由文本的约定**,文档自己写明"零链上成本、立刻可做"。

所以还是做了:「需修改」的说明以 `[粒度]` 开头就归入粒度问题,三份核验指南
都补了这个约定,指标里分开统计。拿线上数据验过:46 条「需修改」全部正确分类
(现在全是事实错误,因为还没有核验人用过这个标记)。

### 生产未部署——不是代码问题

确认了:生产 `/rpc/info` 没有 `probation_blocks`,生产 `util.js` 没有
`probationLeft`。这是**部署**任务,要等 PR 合并到社区 main 才能发布
(发布流程要求待发布的提交在社区 main 上)。

## 评审漏掉的两件事

1. **`zx revise` 曾会清空引用**——上一轮已修(`zx revise` 现在带上引用)。
2. **知识图里「取代」与「参见」画同一种线**——以前只有实线(依据)与虚线(参见),
   「取代」落到 else 分支画成虚线,看图的人分不出谁挑战谁。已修。

## 改了哪些文件

| 地方 | 改什么 |
|---|---|
| `tools/zx` | follow 只跟依据;verify 用版本的 publisher;引用类型走共享映射 |
| `tools/kgraph.py` | `cite_kind()` 唯一映射处;图里三种线 |
| `tools/kimport.py` | 同上 |
| `tools/pilot_metrics.py` | 答案文件完整性;「粒度」分类;承诺与答案分开说 |
| `deploy/activate-domain.sh` | 只在 `[[domains]]` 段里查重 |
| `deploy/monitor-testnet.sh` | 逐节点比时刻表 |
| `docs/API.md` | 补 `probation_blocks`、`/rpc/domains`、领域 3 |
| `tools/explorer/public/app.js` | 检索结果显示「卡在谁身上」 |

## 测试

新增 16 个用例(follow 的口径、自核验、引用类型映射、答案文件完整性、粒度标记),
tools 92 个用例全过;explorer 55 个全过;Rust 799 + 66 全过。
