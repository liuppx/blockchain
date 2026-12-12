# 物理域(域 4)· 第一批三个单元

> 物理是基础学科层的一部分。**这里是终极地基**:依据为空,不向下引用。
> 域 1(大模型)、域 2(健身)、域 3(教育)的应用层单元都建立在这一层之上。

## 这个域里的三个单元

| 单元 | 讲什么 |
|---|---|
| [力矩:力怎么让身体转动](physics/base-torque.md) | 力矩 = 力 × 力臂;力臂是转轴到力**作用线**的垂直距离 |
| [平衡:什么时候身体会转动](physics/base-balance.md) | 合力矩为零即平衡;平衡 ≠ 稳定 |
| [功与能量:做一件力气活要花多少能量](physics/base-work-energy.md) | 功 = 力 × 位移;代谢消耗远大于对外机械功 |

## 核验这批要注意的

**这一批核的不是"公式对不对",是"这个讲法会不会误导一个没学过的人"。**

- "力矩 = 力 × 力臂"这个简式**只在力与力臂垂直时成立**。单元用了
  "转轴到力**作用线**的垂直距离"这个说法绕开特例——**请核验这个处理是否清楚**,
  或者要不要显式写出"平行时力矩为零"。
- "平衡 = 合力矩为零"严格说只讲转动,没讲平动(要完全静止还需合力为零)。
  单元在核验要点里问了这个。
- **两处例子查不到一手出处,单元已明写"我查不到"并改掉了论述**:
  - "深蹲比硬拉更伤膝"(需要"硬拉时膝关节力矩显著小于深蹲"这个前提)
  - 平衡里的深蹲例子(需要具体的髋/脊柱关节模型)
  ⇒ **请核验人判断**:补出处,还是就这样略过?单元宁可留白也不硬撑。

## 出处

主要来自 Özkaya N, Leger D, Goldsheyder D, Nordin M. *Fundamentals of Biomechanics*.
Springer International Publishing, 2016.——**按 ISBN 核过全部 17 个章节**,
引的都是具体章节:

| 章节 | 页码 | doi |
|---|---|---|
| Force Vector | 21–36 | 10.1007/978-3-319-44738-4_2 |
| Moment and Torque Vectors | 37–59 | 10.1007/978-3-319-44738-4_3 |
| Statics: Systems in Equilibrium | 61–99 | 10.1007/978-3-319-44738-4_4 |
| Applications of Statics to Biomechanics | 101–139 | 10.1007/978-3-319-44738-4_5 |
| Mechanical Properties of Biological Tissues | 361–387 | 10.1007/978-3-319-44738-4_15 |

另加:
- Nagano A, Komura T. *Longer moment arm results in smaller joint moment development, power
  and work outputs in fast motions*. J Biomech, 2003, 36(11):1675–1681.
  doi:10.1016/s0021-9290(03)00171-4(已核著录)
- Akbaş A, Marszałek W, Bacik B, Juras G. *Influence of base of support on early postural
  adjustments and fencing lunge performance*. Sports Biomech, 2021, 23(10):1783–1795.
  doi:10.1080/14763141.2021.1987510(已核著录)
- Hasson CJ, Van Emmerik REA, Caldwell GE. *Predicting dynamic postural instability using center
  of mass time-to-contact information*. J Biomech, 2008, 41(10):2121–2129.
  doi:10.1016/j.jbiomech.2008.04.031(已核著录)

**全部 DOI 已逐个用 doi.org 内容协商拉回完整著录核对过。**

## 与其它域的关系

| 这个单元 | 支撑谁 |
|---|---|
| 力矩 | 健身域「核心稳定」「关节的稳定与灵活」 |
| 平衡 | 健身域「关节的稳定与灵活」 |
| 功与能量 | 健身域「渐进超负荷」「超量恢复」(间接) |
| 肌肉怎么产生力(生物域) | 健身域「核心稳定」 |

**⇒ 健身域那 11 个依据为空的单元,补上这里的依据才能把有效可信度抬起来。**
现在它们的 effective 是 0.1(依据为空),与核验做得多好无关。

## 发布到链上

域 4 还没激活。顺序见
[`docs/RUNBOOK-STRUCTURE-2026-12-12.md`](../../../docs/RUNBOOK-STRUCTURE-2026-12-12.md)。
