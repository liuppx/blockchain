# 证据强度:一个说法的分量取决于怎么来的

| 字段 | 内容 |
|---|---|
| 层级 | 基础 |
| 主题 | 推理 |
| 来源 | 模型生成(Claude Opus 5.5) |
| 状态 | **待核验** |
| 版本 | v1 |
| 语言 | zh |

## 核心陈述

**不是所有"研究显示"都同样有分量。** 分量的差别来自:
研究的**设计**能不能支持你要说的那句话(随机对照试验能支持因果,观察性研究通常不能),
以及证据**有多少、有多一致、够不够精确**。
**研究设计是第一道分水岭**,不是"有没有被引用很多次"。

## 正文

### 分量的第一道分水岭:研究设计

有一个被广泛采用的框架(GRADE)给出的规则很直白:

- **随机对照试验**:起点是"高确定性";
- **观察性研究**:起点是"**低确定性**"——因为**残余混杂**(residual confounding)
  无法排除;
- 然后再按五个因素**降级**:偏倚风险、不一致性、间接性、不精确性、发表偏倚;
- 某些情况也可以**升级**(比如观察到的效应比预期大得多)。

> Guyatt GH, Oxman AD, Vist GE, Kunz R, Falck-Ytter Y, Alonso-Coello P, Schünemann HJ;
> GRADE Working Group. *GRADE: an emerging consensus on rating quality of evidence and strength
> of recommendations*. BMJ, 2008, 336(7650):924–926. doi:10.1136/bmj.39489.470347.AD,
> PMID 18436948(**已核著录**)
>
> 具体怎么判见 Balshem H, Helfand M, Schünemann HJ, Oxman A, Kunz R, Brozek J, et al.
> *GRADE guidelines: 3. Rating the quality of evidence*. Journal of Clinical Epidemiology, 2011,
> 64(4):401–406. doi:10.1016/j.jclinepi.2010.07.015, PMID 21208779(**已核著录**)

**这条规则的直觉是**:观察性研究里,**没测量的因素**仍可能造成你看到的关联。
随机对照试验靠**随机分配**让这类因素在两组间大致平衡,所以因果解释强得多。

### 观察性研究为什么不能直接写成因果

这是最常被违反的一条规矩,所以有专门的声明来解释:

观察性研究里,**混杂**(confounding)、**选择偏倚**、**信息偏倚**都可能造成
你以为的关联。声明的作者详细解释了这几类问题,以及为什么必须**透明报告设计细节**,
好让读者自己判断。

> Vandenbroucke JP, von Elm E, Altman DG, Gøtzsche PC, Mulrow C, Pocock S, et al.
> *Strengthening the Reporting of Observational Studies in Epidemiology (STROBE): Explanation
> and Elaboration*. PLoS Medicine, 2007, 4(10):e297. doi:10.1371/journal.pmed.0040297,
> PMID 17941715(**已核著录**)

**「相关不等于因果」这句话要讲得具体**:不只是"别乱说因果",
而是**说清楚是什么让它们不相等**——混杂变量怎么制造出虚假的相关。

有一篇专门写给心理学读者的入门,讲清楚了**相关≠因果**、**混杂如何制造虚假相关**,
以及怎么用**因果图**去识别。

> Rohrer JM. *Thinking Clearly About Correlations and Causation: Graphical Causal Models for
> Observational Data*. Advances in Methods and Practices in Psychological Science, 2018, 1(1):27–42.
> doi:10.1177/2515245917745629(**已核著录**)

**⇒ 这条对做知识图谱的人特别有用**:我们的读者多半不是流行病学专业出身,
而"某某研究发现 A 与 B 相关"这句话在科普里被翻译成"做 A 会导致 B"是常事。
**这条知识给的就是那个翻译的边界。**

### 单一研究不够:要三角验证

即使一项研究设计得好,**单一来源**也不足以支撑一个强结论。
有一种做法叫**三角验证**(triangulation):用**多种互相独立**的证据去逼近同一个结论,
因为每种方法各有各的偏倚。

> Hammerton G, Munafò M. *Causal inference with observational data: the need for
> triangulation of evidence*. Psychological Medicine, 2021, 51(4):563–578.
> doi:10.1017/s0033291720005127, PMID 33682654(**已核著录**)

**这正是"系统综述 vs 单项研究"的差别所在**:系统综述不是"把很多研究加起来",
而是**在一堆有偏倚的研究里,挑出那些最靠得住的,看它们是否指向同一个方向**。

### 教育与社会科学不能照搬医学的 meta-analysis

还有一条对教育领域特别重要的:**meta-analysis 的做法在教育学里需要调整**。
一位教育学出身的作者专门论证过:教育研究**不能照搬**医学的 meta-analysis,
而应做"**最佳证据综述**"——把所有相关研究都纳入,用**效应量**而不是 p 值来比较。

> Slavin RE. *Best evidence synthesis: An intelligent alternative to meta-analysis*.
> Journal of Clinical Epidemiology, 1995, 48(1):9–18. doi:10.1016/0895-4356(94)00097-a,
> PMID 7853053(**已核著录**)

**⇒ 对我们的知识图谱:教育域的"证据强度"分级,不能直接套医学的那套。**

### 证据分级不是绝对阶梯

还有一条必要的限定:证据分级**不是客观的阶梯**。
因果推断不该迷信单一方法,尤其不该把"随机对照试验的等级最高"当成无条件的真理。

> Vandenbroucke JP, Broadbent A, Pearce NE. *Causality and causal inference in epidemiology:
> the need for a pluralistic approach*. International Journal of Epidemiology, 2016, 45(6):1776–1786.
> doi:10.1093/ije/dyv341, PMID 26800751(**已核著录**)

**⇒ 所以本单元说"证据强度",不是"证据等级"。** 前者是"这个说法有多可靠",
后者容易被读成"所有说法排成一条梯子"。**而 GRADE 这套体系本身在近十余年
也受到实质批评**(目标试验模拟、ROBINS-I 的绝对化评估等),
上面那篇就是批评性文献。

### 这条知识能解释什么、不能解释什么

**能解释的:**
- 为什么"有研究显示"不足以支撑一个结论;
- 为什么"研究显示 A 与 B 相关"不能直接说成"A 导致 B";
- 为什么系统综述的结论比单项研究更靠得住(以及它也有边界);
- 为什么本图谱的"证据强度"一列要区分**系统综述 / 随机对照 / 观察性 / 专家共识**。

**不能解释的:**
- 具体某个研究的质量怎么评(那是各自的领域);
- 统计方法(回归、显著性检验——那是别的单元);
- 科学争论该怎么解决(链上不裁决,见"取代"关系)。

## 适用人群与禁忌

- 适用:本单元是推理方法的基础,不针对特定人群。
- 需要先咨询医生的情况:不适用(本单元不含医疗建议)。
- 不适合:不适用。
- 强度等级:不适用。

## 引用

本单元为基础学科知识,位于终极地基,不依据任何其他单元。

## 证据

| 论断 | 出处 | 证据强度 |
|---|---|---|
| 研究设计是第一道分水岭:RCT 起点"高确定性",观察性研究起点"低确定性"(残余混杂);再按偏倚风险、不一致性、间接性、不精确性、发表偏倚降级 | Guyatt GH, et al. *GRADE: an emerging consensus…*. BMJ, 2008, 336(7650):924–926. doi:10.1136/bmj.39489.470347.AD, PMID 18436948(**已核著录**);具体规则见 Balshem H, et al. *GRADE guidelines: 3*. J Clin Epidemiol, 2011, 64(4):401–406. doi:10.1016/j.jclinepi.2010.07.015, PMID 21208779(**已核著录**) | 共识框架(方法学) |
| 观察性研究为什么不能直接给出因果结论(混杂、选择偏倚、信息偏倚),以及为什么必须透明报告设计细节 | Vandenbroucke JP, von Elm E, Altman DG, et al. *STROBE: Explanation and Elaboration*. PLoS Med, 2007, 4(10):e297. doi:10.1371/journal.pmed.0040297, PMID 17941715(**已核著录**) | 共识声明(详解) |
| 相关≠因果;混杂如何制造虚假相关;用因果图识别 | Rohrer JM. *Thinking Clearly About Correlations and Causation*. Adv Methods Pract Psychol Sci, 2018, 1(1):27–42. doi:10.1177/2515245917745629(**已核著录**) | 方法学教程 |
| 单一观察性研究不足以支撑因果结论,需要多种独立证据**三角验证** | Hammerton G, Munafò M. *Causal inference with observational data: the need for triangulation of evidence*. Psychol Med, 2021, 51(4):563–578. doi:10.1017/s0033291720005127, PMID 33682654(**已核著录**) | 方法学论述 |
| 教育研究不能照搬医学的 meta-analysis,需要"最佳证据综述"(纳入所有相关研究、用效应量比较) | Slavin RE. *Best evidence synthesis: An intelligent alternative to meta-analysis*. J Clin Epidemiol, 1995, 48(1):9–18. doi:10.1016/0895-4356(94)00097-a, PMID 7853053(**已核著录**) | 方法学论述 |
| 因果推断不应迷信单一方法;证据分级不是客观阶梯 | Vandenbroucke JP, Broadbent A, Pearce NE. *Causality and causal inference in epidemiology: the need for a pluralistic approach*. Int J Epidemiol, 2016, 45(6):1776–1786. doi:10.1093/ije/dyv341, PMID 26800751(**已核著录**) | 方法学论述(批评性) |

## 争议

| 观点 | 支持证据 | 目前共识程度 |
|---|---|---|
| GRADE 体系本身是否可靠 | Guyatt 2008 / Balshem 2011 给出了规则;但 Vandenbroucke 2016 指出单一方法论的局限,近十余年还有目标试验模拟、ROBINS-I 绝对化评估等批评 | **有实质争议**。本单元在正文里明说"GRADE 本身也受到批评",并列了批评文献。见核验要点第 3 条 |
| "证据强度"是不是一个可以排成阶梯的东西 | GRADE 系列说可以(分高/中/低/极低);批评者说不该把方法当成唯一标准 | **本单元用的是"强度"不是"等级"**,并明说不选边 |

## 核验要点(给人类审查者)

1. **"残余混杂"这个说法要不要解释得更细。**
   我写的是"没测量的因素仍可能造成你看到的关联"。**请判断**:这个说法对普通读者
   够不够,还是需要给一个具体例子(比如"吃药的人本来就更病重")?

2. **GRADE 的五个降级因素要不要都列出来。**
   我在证据表里列了(偏倚风险、不一致性、间接性、不精确性、发表偏倚),
   正文里只提了一句。**请判断**:正文该不该展开,还是留给证据表?

3. **GRADE 的争议我处理得够不够。**
   正文里我写了"GRADE 这套体系本身在近十余年也受到实质批评(目标试验模拟、
   ROBINS-I 的绝对化评估等),上面那篇就是批评性文献"。
   **请核验**:这个表述准确吗?有没有更该引的批评文献?

4. **"系统综述 = 把很多研究加起来"这个反面说法。**
   我写的是"系统综述不是把很多研究加起来,而是在一堆有偏倚的研究里挑出最靠得住的,
   看它们是否指向同一个方向"。**请核验**:这个概括准确吗?
   (注:Slavin 1995 讲的是"最佳证据综述"与 meta-analysis 的区别,不是 meta-analysis
   本身;我引它来支撑"教育领域要另做一套"。)

5. **"单次研究 vs 系统综述"这个说法放在本单元里合不合适。**
   本单元讲的是**证据强度**,而"系统综述 vs 单项研究"更像一条独立的单元。
   **请判断**:这两件事该合成一条,还是拆开?

6. **"证据强度"与"证据等级"用词的差别我写清楚了吗。**
   我在正文里明说"本单元说证据强度,不是证据等级"——因为后者容易被读成
   "所有说法排成一条梯子"。**请判断**:这个区分讲清楚了吗?

7. **这条与本图谱「证据强度」那一列的关系。**
   我们每个知识单元都有一列"证据强度"(系统综述 / 随机对照试验 / 观察性研究 /
   专家共识 / 待补)。**本单元就是那一列的判据。**
   **请判断**:那一列现在的分类与 GRADE 的"高/中/低/极低"应该对齐吗?
   还是保持现在的粗分类、但在本单元里说明它不是 GRADE 分级?

8. **本单元与「分类与范畴」那条的关系。**
   两条都讲推理(那条讲归纳假设,这条讲证据评价)。**请判断**:并列合适吗?

## 核验记录

由人类审查者填写。只记录对**具体版本**的核验;内容改动后需要重新核验。模型不得填写此节。

| 核验人 | 版本 | 结论 | 日期 | 说明 |
|---|---|---|---|---|
