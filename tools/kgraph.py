#!/usr/bin/env python3
"""知行图知识单元的图谱检查与可信度计算(试运行规则 v0)。

读取一个目录下的知识单元 Markdown 文件,构建引用图,做三件事:
  1. 完整性检查:引用目标是否存在、"依据"关系是否成环、引用的版本是否落后于当前版本;
  2. 计算可信度:
       自身可信度  模型生成且未经人核验 0.1;人工撰写未核验 0.2;
                   每多一位独立的人对**当前版本**核验通过,+0.2,上限 0.9;
                   每一位"需修改"抵消一位"通过"(按净通过人数计算)。
       有效可信度  = min(自身可信度, 它所"依据"的每个单元的有效可信度)。
                   一条知识不可能比它的地基更可信;"参见"不传递可信度。
  3. 给出优先核验顺序:哪个单元卡住了最多下游单元,先核验它收益最大。

纯 Python 标准库:
    python3 tools/kgraph.py docs/pilot/fitness        # 打印报告并写出 <目录>/GRAPH.md

与链上实现(node/src/knowledge.rs,K3)的关系:规则相同,链上用万分比整数计算。两点差别:
  - 链上"依据"锁定被引用的版本,用该版本的可信度;本工具读的是文件,只有当前版本,
    所以在引用都指向最新版本时两者一致(引用落后时本工具会给出提示);
  - 链上按核验发生时核验人是否已过见习期决定是否计入;本工具没有成员数据,所有核验都计入。
同一场景的一致性由 node 的 `knowledge::tests::matches_the_kgraph_pilot_scenario` 守护。

参数是试运行第 0 版,待试运行数据校准。规则依据见 docs/VISION.md §4a(知识单元)与 §4b(质量收敛)。
"""
from __future__ import annotations

import os
import re
import sys
from dataclasses import dataclass, field

LINK = re.compile(r"\[([^\]]+)\]\(([^)#\s]+\.md)\)")

C_MODEL = 0.1
C_HUMAN = 0.2
C_STEP = 0.2
C_MAX = 0.9

# 未标注模型时的默认模型标识(旧单元没有写明是哪个模型生成的)。
DEFAULT_MODEL_ID = "claude-opus-5-5"


def model_id(name: str) -> str:
    """把模型名转成链上的模型标识。

    链上原样存这个字符串、不做归一化,所以**同一个模型必须总是得到同一个标识**——
    否则「按模型统计来源」会把一个模型拆成两个。约定:小写,非字母数字折成连字符。

        "Claude Opus 5.5" → "claude-opus-5-5"
        "GPT-6"           → "gpt-6"
        "OpenAI GPT-6"    → "openai-gpt-6"
    """
    return re.sub(r"[^a-z0-9]+", "-", str(name or "").strip().lower()).strip("-")


def source_arg(src: str, default_model: str = DEFAULT_MODEL_ID) -> str:
    """把单元头部的「来源」映射为链上的 source 字段。

    形如 `human` / `model:<标识>` / `model-verified:<标识>`。
    单元里写明模型名的("模型生成(GPT-6)")就用那个名字,没写就用默认的。
    """
    text = str(src or "")
    m = re.search(r"模型生成\s*\(([^)]+)\)", text)
    mid = model_id(m.group(1)) or default_model if m else default_model
    if "人工核验过的模型生成" in text:
        return f"model-verified:{mid}"
    if "模型生成" in text:
        return f"model:{mid}"
    return "human"


@dataclass
class Cite:
    target: str  # 目标文件名(不含路径)
    kind: str  # 依据 | 参见 | 取代
    version: str


#: Markdown 里的引用类型 → 链上的 cite kind。
#: 链上有三种(`CiteKind`:Basis / SeeAlso / Supersedes),映射只在这里定义一次,
#: 免得 zx 与 kimport 各写一份、各漏一种——漏掉「取代」的后果是它被静默降级成
#: 「参见」,取代关系与生命周期就全错了(而且链上不报错,事后也看不出来)。
CITE_KINDS = {
    "依据": "basis",
    "参见": "see-also",
    "取代": "supersedes",
}


def cite_kind(kind: str) -> str:
    """Markdown 的引用类型 → 链上的 cite kind。未知类型直接报错,不许悄悄降级。"""
    try:
        return CITE_KINDS[kind]
    except KeyError:
        raise ValueError(
            f"未知的引用类型 {kind!r};只有 {CITE_KINDS.keys()} 三种"
        ) from None


@dataclass
class Verification:
    who: str
    version: str
    verdict: str


@dataclass
class Unit:
    file: str
    title: str = ""
    meta: dict = field(default_factory=dict)
    cites: list = field(default_factory=list)
    verifs: list = field(default_factory=list)
    c_self: float = 0.0
    c_eff: float = 0.0
    bottleneck: str = ""  # 决定有效可信度的那个依据单元(为空表示取决于自身)

    @property
    def layer(self) -> str:
        return self.meta.get("层级", "?")

    @property
    def version(self) -> str:
        return self.meta.get("版本", "v1")

    @property
    def source(self) -> str:
        return self.meta.get("来源", "")


def table_rows(lines: list[str]) -> list[list[str]]:
    """解析 Markdown 表格的数据行(跳过表头与分隔行)。"""
    rows = []
    seen_header = False
    for ln in lines:
        ln = ln.strip()
        if not ln.startswith("|"):
            if seen_header:
                break
            continue
        cells = [c.strip() for c in ln.strip("|").split("|")]
        if all(re.fullmatch(r":?-+:?", c) for c in cells if c):
            continue
        if not seen_header:
            seen_header = True
            continue
        rows.append(cells)
    return rows


def section(text: str, title: str) -> list[str]:
    m = re.search(rf"^## {re.escape(title)}\s*$", text, re.M)
    if not m:
        return []
    rest = text[m.end():]
    nxt = re.search(r"^## ", rest, re.M)
    return (rest[: nxt.start()] if nxt else rest).splitlines()


def parse(path: str) -> Unit:
    with open(path, encoding="utf-8") as f:
        text = f.read()
    u = Unit(file=os.path.basename(path))
    m = re.search(r"^# (.+)$", text, re.M)
    u.title = m.group(1).strip() if m else u.file
    # 头部元数据表:第一张两列表
    head = text[: text.find("\n## ")] if "\n## " in text else text
    for row in table_rows(head.splitlines()):
        if len(row) >= 2:
            u.meta[row[0]] = re.sub(r"\*", "", row[1]).strip()
    for row in table_rows(section(text, "引用")):
        m = LINK.search(row[0]) if row else None
        if not m:
            continue
        kind = row[1] if len(row) >= 4 else "依据"
        version = row[2] if len(row) >= 4 else (row[1] if len(row) >= 2 else "v1")
        u.cites.append(Cite(os.path.basename(m.group(2)), kind, version))
    for row in table_rows(section(text, "核验记录")):
        if len(row) >= 3 and row[0]:
            u.verifs.append(Verification(row[0], row[1], row[2]))
    return u


def verdicts(u: Unit) -> tuple[set, set]:
    """对当前版本的(通过者, 需修改者);同一核验人以表中最后一条结论为准。"""
    last = {}
    for v in u.verifs:
        if v.version == u.version:
            last[v.who] = v.verdict
    passed = {w for w, d in last.items() if "通过" in d}
    needs = {w for w, d in last.items() if "需修改" in d}
    return passed, needs


def self_credibility(u: Unit) -> float:
    passed, needs = verdicts(u)
    net = max(0, len(passed) - len(needs))  # 每一位"需修改"抵消一位"通过"
    base = C_MODEL if "模型生成" in u.source and net == 0 else C_HUMAN
    return min(C_MAX, base + C_STEP * net)


def analyze(units: dict[str, Unit]) -> dict:
    issues = {"missing": [], "cycles": [], "stale": [], "stale_see_also": []}
    deps = {f: [c.target for c in u.cites if c.kind == "依据"] for f, u in units.items()}
    for f, u in units.items():
        for c in u.cites:
            if c.target not in units:
                issues["missing"].append((f, c.target))
            elif c.version != units[c.target].version:
                # 只有「依据」过时才是要处理的事:依据传递可信度,指向旧版本会卡住
                # 上层单元的有效可信度。链上的 stale_cites 也只算依据
                # (node/src/knowledge.rs 的 credibility_memo 只遍历 CiteKind::Basis)。
                # 「参见」不传递可信度,版本落后不影响任何指标——单独记一笔,
                # 不混进要跟进的清单里,免得让人去追一个追不平的循环。
                if c.kind == "依据":
                    issues["stale"].append((f, c.target, c.version, units[c.target].version))
                else:
                    issues["stale_see_also"].append((f, c.target, c.version, units[c.target].version))
        u.c_self = self_credibility(u)

    # 有效可信度:沿"依据"做记忆化 DFS,同时检测环
    state: dict[str, int] = {}  # 0 未访问 1 访问中 2 完成

    def visit(f: str, stack: list[str]) -> float:
        u = units[f]
        if state.get(f) == 2:
            return u.c_eff
        if state.get(f) == 1:
            cyc = stack[stack.index(f):] + [f]
            issues["cycles"].append(cyc)
            return 0.0  # 成环的依据不可信
        state[f] = 1
        eff, neck = u.c_self, ""
        for d in deps[f]:
            if d not in units:
                eff, neck = 0.0, d  # 依据的单元不存在
                continue
            de = visit(d, stack + [f])
            if de < eff:
                eff, neck = de, d
        u.c_eff, u.bottleneck = eff, neck
        state[f] = 2
        return eff

    for f in units:
        visit(f, [])

    # 优先核验:一个单元若被核验通过(+0.2),能抬高多少个下游单元的有效可信度
    leverage = {}
    for f in units:
        down = [g for g in units if reaches(g, f, deps)]
        leverage[f] = len(down)
    issues["leverage"] = leverage
    return issues


def reaches(src: str, dst: str, deps: dict) -> bool:
    """src 是否(直接或间接)依据 dst。"""
    seen, todo = set(), list(deps.get(src, []))
    while todo:
        x = todo.pop()
        if x == dst:
            return True
        if x in seen:
            continue
        seen.add(x)
        todo.extend(deps.get(x, []))
    return False


def report(units: dict[str, Unit], issues: dict) -> str:
    order = {"基础": 0, "解释": 1, "场景": 2, "应用": 3}
    us = sorted(units.values(), key=lambda u: (order.get(u.layer, 9), u.file))
    out = ["<!-- 由 tools/kgraph.py 自动生成,勿手改 -->", "# 知识图谱与可信度(试运行规则 v0)", ""]
    out += [
        "自身可信度:模型生成未核验 0.1,人工撰写未核验 0.2,每多一位独立的人对当前版本核验通过 +0.2,上限 0.9。",
        "有效可信度:自身可信度与所依据单元的有效可信度取最小。**一条知识不可能比它的地基更可信。**",
        "",
        "## 图",
        "",
        "实线为\"依据\"(传递可信度),虚线为\"参见\",粗线为\"取代\"(新旧并存、挑战关系)。节点内为有效可信度。",
        "",
        "```mermaid",
        "graph BT",
    ]
    ids = {u.file: f"u{i}" for i, u in enumerate(us)}
    for u in us:
        # mermaid 的节点标签用双引号包起来,标题里的双引号必须转义,否则图渲染不出来
        # (标题里出现引号是常事,例如"为什么模型会'忘记'")。
        label = u.title.replace('"', "&quot;")
        out.append(f'    {ids[u.file]}["{label}<br/>{u.layer} · {u.c_eff:.1f}"]')
    for u in us:
        for c in u.cites:
            if c.target in ids:
                # 三种引用三种线:依据(实线,传递可信度)、参见(虚线,不传递)、
                # 取代(粗线,新旧并存、挑战关系)。以前「取代」与「参见」画成同一种线,
                # 看图的人分不出谁挑战谁。
                arrow = {"依据": "-->", "参见": "-.->", "取代": "==>"}[c.kind]
                out.append(f"    {ids[u.file]} {arrow} {ids[c.target]}")
    out += ["```", "", "## 单元一览", ""]
    out += ["| 单元 | 层级 | 来源 | 当前版本 | 核验通过人数 | 自身可信度 | 有效可信度 | 被谁卡住 |",
            "|---|---|---|---|---|---|---|---|"]
    for u in us:
        passed = len(verdicts(u)[0])
        neck = units[u.bottleneck].title if u.bottleneck in units else (u.bottleneck or "—(取决于自身)")
        out.append(f"| [{u.title}]({u.file}) | {u.layer} | {u.source} | {u.version} | {passed} "
                   f"| {u.c_self:.1f} | **{u.c_eff:.1f}** | {neck} |")
    out += ["", "## 优先核验顺序", "",
            "按\"有多少单元直接或间接依据它\"排序。越靠前,核验它能抬高的下游单元越多。", "",
            "| 顺序 | 单元 | 层级 | 依据它的下游单元数 | 当前自身可信度 |", "|---|---|---|---|---|"]
    rank = sorted(us, key=lambda u: (-issues["leverage"][u.file], order.get(u.layer, 9), u.file))
    for i, u in enumerate(rank, 1):
        out.append(f"| {i} | {u.title} | {u.layer} | {issues['leverage'][u.file]} | {u.c_self:.1f} |")
    out += ["", "## 完整性检查", ""]
    if not any(issues[k] for k in ("missing", "cycles", "stale")):
        out.append("- 无问题:引用目标齐全,\"依据\"无环,依据的引用版本均为最新。")
    for f, t in issues["missing"]:
        out.append(f"- ❌ 引用目标不存在:`{f}` → `{t}`")
    for cyc in issues["cycles"]:
        out.append("- ❌ \"依据\"成环:" + " → ".join(f"`{x}`" for x in cyc))
    for f, t, cv, tv in issues["stale"]:
        out.append(f"- ⚠️ 依据的引用版本落后:`{f}` 依据 `{t}` 的 {cv},当前为 {tv},请确认是否跟进")
    if issues["stale_see_also"]:
        # 「参见」的版本落后不处理,但要说清楚为什么——不然下一个人会以为漏了。
        out.append(
            f"- ℹ️ 有 {len(issues['stale_see_also'])} 处「参见」指向了旧版本。"
            "「参见」不传递可信度,不卡任何指标,所以不必跟进;"
            "而且引用图里存在互相引用的单元对,跟进一个就轮到另一个,追不平"
            "(链上的 stale_cites 同样只统计「依据」)。"
        )
    return "\n".join(out) + "\n"


def main():
    if len(sys.argv) != 2:
        print(__doc__)
        sys.exit(2)
    d = sys.argv[1]
    files = [f for f in sorted(os.listdir(d)) if f.endswith(".md") and f not in ("README.md", "GRAPH.md")]
    units = {}
    for f in files:
        u = parse(os.path.join(d, f))
        if "层级" in u.meta:
            units[u.file] = u
    issues = analyze(units)
    text = report(units, issues)
    path = os.path.join(d, "GRAPH.md")
    open(path, "w", encoding="utf-8").write(text)
    print(text)
    print(f"wrote {path}")
    bad = issues["missing"] or issues["cycles"]
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
