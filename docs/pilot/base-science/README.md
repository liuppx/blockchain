# 基础学科领域(物理 · 生物 · 数学)

> 知行图知识体系的**最底一层**。这里的单元是"终极地基"——**依据为空**,
> 不向下引用。它们是应用领域(大模型 / 健身 / 教育)的地基。
>
> 分层的定义见 [`docs/KNOWLEDGE-LAYERS-2026-12-11.md`](../../../docs/KNOWLEDGE-LAYERS-2026-12-11.md);
> 为什么先建这几个、怎么倒推出来的,见
> [`docs/BASE-SCIENCE-DERIVATION-2026-12-12.md`](../../../docs/BASE-SCIENCE-DERIVATION-2026-12-12.md)。

## 这个域里的规矩和别处不一样

| | 应用领域(1–3) | 基础学科(4–6) |
|---|---|---|
| **依据** | 指向本域更底的东西 | **空**(终极地基) |
| **出处** | 可以有"教材通行说法(无一手文献)" | **每条论断都要有一手出处** |
| **层** | foundation/explanation/scenario/application | 全部 `foundation` |

第三条是硬要求。健身那批单元里有 3 处"教材通行说法(无一手文献)"
(核心的组成、灵活的定义、超量恢复的历史归属)——那是领域知识的常态,
因为领域知识可以靠经验与共识支撑。**基础学科层不行:它是所有上层的地基,
地基不能是"据说"。**

## 三个域,按激活顺序

| 域 | 名称 | 编号 | 单元 |
|---|---|---|---|
| 4 | 物理 | 4 | 力矩、平衡、功与能量 |
| 5 | 生物 | 5 | 肌肉怎么产生力、身体怎么储存和调用能量 |
| 6 | 数学 | 6 | (下一批)比与比例、函数、集合 |

**编号即激活顺序**,不是学科习惯顺序——数学习惯是 4 号,但数学这一批排在最后
(当前这条链上没有一句话是"读者不懂比与比例所以不懂这条")。
域编号一旦定下不能改(`u8` 编号,`[[domains]]` 按编号排),所以现在没单元时定好。

## 目录结构:一个域一个目录

```
docs/pilot/base-science/
  physics/     域 4:base-torque · base-balance · base-work-energy
  biology/     域 5:base-muscle-force · base-energy-stores
```

词表里每个领域的 `drafts` 字段写的是**相对 `docs/pilot/` 的路径**
(域 4 是 `base-science/physics`),所以 `./cmd knowledge` 与 `zx publish` 都能找到。

`zx publish` 是**整个目录一起发**的,而一个目录里的单元属于同一个域,
所以按域分目录:

```sh
./tools/zx --account 你的编号 --key 你的密钥.json publish docs/pilot/base-science/physics --domain 4
./tools/zx --account 你的编号 --key 你的密钥.json publish docs/pilot/base-science/biology --domain 5
```

> **以后域多了怎么办**:现在按目录分,是因为改 `zx publish` 让它读
> 单元自己声明的「领域」要动工具。域还会继续增加(数学、化学…),
> 到那时候把「领域」加进单元的元信息表(它已经声明「层级」了),
> 一个目录装下所有域更省事。**这一轮先不动工具。**

## 当前草稿(5 个,全部待核验)

| 单元 | 层 | 域 | 依据 |
|---|---|---|---|
| [力矩:力怎么让身体转动](physics/base-torque.md) | 基础 | 4 物理 | 空 |
| [平衡:什么时候身体会转动](physics/base-balance.md) | 基础 | 4 物理 | 空 |
| [功与能量:做一件力气活要花多少能量](physics/base-work-energy.md) | 基础 | 4 物理 | 空 |
| [肌肉怎么产生力](biology/base-muscle-force.md) | 基础 | 5 生物 | 空 |
| [身体怎么储存和调用能量](biology/base-energy-stores.md) | 基础 | 5 生物 | 空 |

## 为什么是这五个

从 #6 深蹲倒推(详见派生文档第二节)。#6 依据 #1 渐进超负荷、#2 超量恢复、
#3 核心稳定、#4 关节稳定与灵活、#5 运动前评估,而**那五个的依据全部为空**,
所以 #6 的有效可信度卡在 0.1。

把这五个单元的正文拆开,找出实际用到而链上没有的概念,被反复用到的只有五块:
**力矩、平衡、功与能量、肌肉产生力、能量储存与调用**。

数学(比与比例、函数)**下一批**——先做物理与生物,让一条链先通。

## 出处(已核到原文或摘要,2026-12-12)

| 单元 | 主要出处 |
|---|---|
| 力矩 / 平衡 | Özkaya N, Leger D, Goldsheyder D, Nordin M. *Moment and Torque Vectors*. In: *Fundamentals of Biomechanics*. Springer, 2016:37–59. doi:10.1007/978-3-319-44738-4_3;Nagano A, Komura T. J Biomech, 2003, 36(11):1675–1681. doi:10.1016/s0021-9290(03)00171-4 |
| 功与能量 | Peyré-Tartaruga LA, et al. *Mechanical work as a (key) determinant of energy cost in human locomotion*. Exp Physiol, 2021, 106(9):1897–1908. doi:10.1113/EP089313, PMID 34197674 |
| 肌肉产生力 | Pinniger GJ, Ranatunga KW, Offer GW. J Physiol, 2006, 573(3):627–643. doi:10.1113/jphysiol.2005.095448;Zimmermann HB, et al. Sports Med, 2025, 55(1):37–47. doi:10.1007/s40279-024-02140-y, PMID 39543073 |
| 能量储存与调用 | Solem K, Clauss M, Jensen J. *Glycogen supercompensation in skeletal muscle...: a systematic review and meta-analysis*. Front Physiol, 2025, 16:1620943. doi:10.3389/fphys.2025.1620943, PMID 40901614 |

**两处刻意没写的:**
- 肌肉效率的"20%–25%"——查不到能直接支撑的一手出处,所以只写"远大于"；
- 糖原超冲的机制——2025 年那篇系统综述自己说"幅度与机制仍不清楚",
  所以单元如实写"机制尚有不确定"。

## 核验这些单元

完整的核验方法见 **[`testnet/REVIEWER-GUIDE-BASE-SCIENCE.md`](../../../testnet/REVIEWER-GUIDE-BASE-SCIENCE.md)**。

要点:
- **每条论断都要有一手出处**——"教材里都这么写"不算;
- 核验要点是**具体的技术问题**(定义/公式的适用范围),不是措辞;
- **至少 2 位不同的人**核同一条,优先让能读懂该学科的人核;
- 有一条**规则本身的缺口**要一起回答:基础学科层内部的依赖要不要进「依据」。

## 核验这些单元要注意的

这批单元的核验与健身那批**不同**:健身那批核的是"这个说法对不对",
这批要核的是"**这个定义/公式的适用范围是什么**"。每条单元的核验要点里都有
具体的技术问题,比如:

- "力矩 = 力 × 力臂"只在力与力臂垂直时成立,平行时力矩为零——
  这个特例要不要显式写出来?
- "平衡"要不要限定为"只讲转动、不讲平动"?
- 肌肉只能拉不能推——那"推"的动作到底靠什么完成?

## 发布到链上

**域还没激活,链上会拒收。** 顺序是:

1. 核验这 5 个单元(至少 2 位不同的人,优先能读懂物理/生物的);
2. 用 `[[domains]] id=N height=H` 激活域,挑一个安全的高度——
   见 `deploy/activate-domain.sh` 的流程;
3. `./tools/zx --account 你的编号 --key 你的密钥.json publish docs/pilot/base-science --domain 4`
   (生物那几条用 `--domain 5`);
4. 让领域 2 的单元依据它们——**第一次跨领域引用**,是整个计划的验证点。

> **注意**:第 4 步要改现有单元(#3 核心稳定等)的引用表并发新版本。
> 发新版本会**清空该版本的核验记录**,所以这一步要等基础学科层自己确立之后
> 再做,否则会把上游重新拉回 0。
