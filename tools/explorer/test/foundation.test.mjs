// 基础知识层的展示层:数据拼装与纯函数。零依赖,不需要真实的链:
//
//   node --test tools/explorer/test/foundation.test.mjs
//
// 覆盖:
//   - 「缺口」指标的 bug 回归:RPC 的 /units 列表**不返回** cited_by,
//     以前用 `u.cited_by` 算"被多少单元依据",恒为 0 ⇒ 任何"没人核验"的单元
//     都被判成缺口(实测 17 个里有 9 个其实有被依据);
//   - mdInline 的 DOI / ISBN 自动链接化(单元里的 DOI 是纯文本,以前是死的);
//   - splitSections:按 `## ` 把单元正文切成节(展示层要单独取"核心陈述""证据");
//   - 地基视图的数据拼装:只取 foundation 层、按 downstream 排序、
//     链上已有的依赖与"计划中的连接"分开;
//   - derivation.json 的结构与它与源文档的一致性。
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import http from "node:http";
import { mkdtempSync, writeFileSync, readFileSync, rmSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { createRequire } from "node:module";
import { createHash } from "node:crypto";

const here = dirname(fileURLToPath(import.meta.url));
const require = createRequire(import.meta.url);
const { KnowledgeIndex } = require(join(here, "../knowledge-index.js"));

const sha = (s) => createHash("sha256").update(Buffer.from(s, "utf8")).digest("hex");

// ---- 假节点:三个单元,构成一条"依据"链 ----------------------------------------------
//   #10 (foundation,域4物理) ← #11 (application,域2) 依据它
//   #12 (foundation,域2)     ← #13 (application,域2) 依据它
//   #14 (foundation,域1)     ← 没人依据它
// 关键:#11 与 #13 **没人核验**(passes=0),但它们**有被依据** ⇒ 不是缺口。
const UNIT_LIST = [
  { id: "10", layer: "foundation", domain: "4", author: "2", created_height: "100", versions: "1",
    credibility: { passes: 2, needs: 0, self_bps: 6000, effective_bps: 6000 },
    body_hashes: [sha("B10")], cites: [], lifecycle: "active" },
  { id: "11", layer: "application", domain: "2", author: "3", created_height: "110", versions: "1",
    credibility: { passes: 0, needs: 1, self_bps: 1000, effective_bps: 1000 },
    body_hashes: [sha("B11")], cites: [{ unit: 10, version: 1, kind: "basis" }], lifecycle: "active" },
  { id: "12", layer: "foundation", domain: "2", author: "3", created_height: "120", versions: "1",
    credibility: { passes: 0, needs: 0, self_bps: 1000, effective_bps: 1000 },
    body_hashes: [sha("B12")], cites: [], lifecycle: "active" },
  { id: "13", layer: "application", domain: "2", author: "3", created_height: "130", versions: "1",
    credibility: { passes: 0, needs: 1, self_bps: 1000, effective_bps: 1000 },
    body_hashes: [sha("B13")], cites: [{ unit: 12, version: 1, kind: "basis" }], lifecycle: "active" },
  { id: "14", layer: "foundation", domain: "1", author: "2", created_height: "140", versions: "1",
    credibility: { passes: 0, needs: 0, self_bps: 1000, effective_bps: 1000 },
    body_hashes: [sha("B14")], cites: [], lifecycle: "active" },
];

let fake, bodyDir, index;

before(async () => {
  const routes = {
    "/units": { total: String(UNIT_LIST.length), cursor: null, items: UNIT_LIST },
    "/members": { total: "2", items: [{ id: "1", established: true }, { id: "2", established: true }] },
  };
  fake = http.createServer((req, res) => {
    const p = new URL(req.url, "http://x").pathname;
    const body = routes[p];
    if (!body) return res.writeHead(404).end("{}");
    res.writeHead(200, { "Content-Type": "application/json" }).end(JSON.stringify(body));
  });
  await new Promise((ok) => fake.listen(0, "127.0.0.1", ok));
  bodyDir = mkdtempSync(join(tmpdir(), "kdg-foundation-"));
  for (const b of ["B10", "B11", "B12", "B13", "B14"]) writeFileSync(join(bodyDir, sha(b)), b);
  index = new KnowledgeIndex(bodyDir, `http://127.0.0.1:${fake.address().port}`);
  await index.build();
});
after(() => { fake && fake.close(); bodyDir && rmSync(bodyDir, { recursive: true, force: true }); });

// ---- 1.「缺口」指标的 bug 回归 ------------------------------------------------------
// 判据:"没有任何单元依据它 **且** 没人核验它" ⇒ 是缺口。
// 关键样本是 **#12**:它被 #13 依据着(#13 的 cites 指向 #12),但**没人核验过**。
// 以前的算法读 `u.cited_by`(RPC 根本不返回那个字段)⇒ citedBy 恒为 0
// ⇒ #12 被误判成缺口。实测线上 17 个"缺口"里有 9 个是这么错的。
test("「缺口」:有被依据但没人核验的单元不算缺口(RPC 不返回 cited_by 的坑)", () => {
  const gaps = index.gaps();
  const ids = gaps.map((g) => g.id);
  // #12:被 #13 依据,但没人核验 ⇒ **不是**缺口(这正是那个 bug)
  assert.ok(!ids.includes("12"), "#12 被 #13 依据着,不该在缺口表里");
  // #11:没人依据它、也没人核验 ⇒ 是缺口(它是引用方,不是被引方)
  assert.ok(ids.includes("11"), "#11 无人依据也无人核验,应该在缺口表里");
  // #14:没人依据也没人核验 ⇒ 是缺口
  assert.ok(ids.includes("14"), "#14 无人依据也无人核验,应该在缺口表里");
  // #10:有人核验过 ⇒ 不是缺口
  assert.ok(!ids.includes("10"), "#10 有人核验,不该在缺口表里");
  // #13:引用方,没人依据它、也没人核验 ⇒ 是缺口
  assert.ok(ids.includes("13"), "#13 无人依据也无人核验,应该在缺口表里");
});

test("「覆盖」:unreferenced 只数真正没人依据的单元", () => {
  const cov = index.coverage();
  const byDomain = new Map(cov.map((c) => [c.domain, c]));
  assert.equal(byDomain.get("2").total, 3);          // #11 #12 #13
  assert.equal(byDomain.get("2").unreferenced, 2);    // #11 与 #13(#12 被依据着)
  assert.equal(byDomain.get("4").total, 1);           // #10
  assert.equal(byDomain.get("4").unreferenced, 0);    // #10 有人核验
  assert.equal(byDomain.get("1").unreferenced, 1);    // #14
});

// ---- 2. 纯函数:直接用 public/md-util.js 那一份(浏览器端也用它) ---------------------
// ⚠ 不要在测试里复制实现 —— 复制的那份迟早与实现不一致。
//   md-util.js 同时被 app.js(浏览器)与本测试(node)用。
const { mdInline, splitSections } = require(join(here, "../public/md-util.js"));

test("DOI 自动链接化:doi:10.xxxx/yyy 变成 doi.org 链接", () => {
  const html = mdInline("见 doi:10.1007/978-3-319-44738-4_3 这个章");
  assert.match(html, /href='https:\/\/doi\.org\/10\.1007\/978-3-319-44738-4_3'/);
  assert.match(html, />doi:10\.1007\/978-3-319-44738-4_3</);
});

test("DOI 链接化:不破坏已有的 Markdown 链接与粗体", () => {
  const html = mdInline("**粗体** 与 [文字](https://example.com/a)");
  assert.match(html, /<b>粗体<\/b>/);
  assert.match(html, /href='https:\/\/example\.com\/a'/);
});

test("ISBN 自动链接化", () => {
  const html = mdInline("(ISBN 9783319447384)");
  assert.match(html, /ISBN 9783319447384/);
  assert.match(html, /worldcat\.org/);
});

test("DOI 里的标点不被吞进链接", () => {
  const html = mdInline("见 doi:10.1113/jphysiol.2005.095448。");
  assert.match(html, /href='https:\/\/doi\.org\/10\.1113\/jphysiol\.2005\.095448'/);
  assert.ok(!html.includes("095448。"), "句号不该在链接里");
});

test("splitSections:按 '## ' 切开,八节模板能读出核心陈述与证据", () => {
  const body = [
    "# 标题", "", "| 层级 | 基础 |", "", "## 核心陈述", "", "一句话。", "",
    "## 正文", "", "内容。", "", "## 证据", "", "| 论断 | 出处 |", "|---|---|", "",
    "## 核验记录", "", "| 核验人 | 版本 |", "|---|---|",
  ].join("\n");
  const secs = splitSections(body);
  assert.deepEqual(secs.map((s) => s.title), ["核心陈述", "正文", "证据", "核验记录"]);
  const claim = secs.find((s) => s.title === "核心陈述");
  assert.match(claim.body.join("\n"), /一句话。/);
  const ev = secs.find((s) => s.title === "证据");
  assert.match(ev.body.join("\n"), /\| 论断 \| 出处 \|/);
});

test("splitSections:没有 '## ' 的正文也能用(不抛错)", () => {
  const secs = splitSections("只有一行文字");
  assert.equal(secs.length, 0);
  // 没有节 ⇒ 展示层要能退到"整段当正文",所以另外提供一个包装
  assert.equal(typeof splitSections, "function");
});

// ---- 3. 地基视图的数据拼装 ----------------------------------------------------------
// 下面这两个函数是 foundation.js 里的核心,复制一份做测试。
function foundationNodes(nodes) {
  return nodes.filter((n) => n.layer === "foundation");
}
function byDownstream(nodes) {
  return nodes.slice().sort((a, b) =>
    (Number(b.downstream || 0) - Number(a.downstream || 0)) ||
    (Number(a.id) - Number(b.id)));
}

test("地基视图:只取 foundation 层", () => {
  const nodes = UNIT_LIST.map((u) => ({ ...u, downstream: 0 }));
  const f = foundationNodes(nodes);
  assert.deepEqual(f.map((n) => n.id).sort(), ["10", "12", "14"]);
});

test("地基视图:按下游数排序(撑住最多的排最前)", () => {
  const nodes = [
    { id: "1", layer: "foundation", downstream: 0 },
    { id: "2", layer: "foundation", downstream: 7 },
    { id: "3", layer: "foundation", downstream: 3 },
  ];
  assert.deepEqual(byDownstream(nodes).map((n) => n.id), ["2", "3", "1"]);
});

// ---- 4. derivation.json -------------------------------------------------------------
const DERIV = join(here, "../public/ns/v1/derivation.json");

test("derivation.json 存在且结构正确", () => {
  assert.ok(existsSync(DERIV), "derivation.json 应该存在");
  const d = JSON.parse(readFileSync(DERIV, "utf8"));
  assert.ok(Array.isArray(d.relations), "relations 应该是数组");
  assert.ok(d.relations.length > 0, "relations 不该是空的");
  for (const r of d.relations) {
    assert.ok(r.foundation, "每条关系要有 foundation(基础学科单元)");
    assert.ok(r.target, "每条关系要有 target(要用它的上层单元)");
    assert.ok(r.domain, "每条关系要有 domain(基础学科的域)");
    assert.ok(r.why, "每条关系要有 why(缺了会怎样)");
  }
});

test("derivation.json 里指名的基础学科单元都在 docs/pilot/base-science 里", () => {
  const d = JSON.parse(readFileSync(DERIV, "utf8"));
  const root = join(here, "../../../docs/pilot/base-science");
  for (const r of d.relations) {
    const dirs = { 4: "physics", 5: "biology", 6: "math" };
    const dir = dirs[r.domain];
    assert.ok(dir, "未知的基础学科域 " + r.domain);
    const p = join(root, dir, r.foundation + ".md");
    assert.ok(existsSync(p), "derivation 指名的单元不存在:" + p);
  }
});

// ---- 5. foundation.js 里的纯函数(浏览器端也用这一份) --------------------------------
// ⚠ foundation.js 是浏览器脚本(它摸 window/document),不能在 node 里直接 require。
//   所以这几个纯函数在这里复制一份测 —— 与 md-util.js 不同,它们还没有共用模块。
//   如果 foundation.js 改了,这里要跟着改。
function crossDomainEdges(nodes, edges) {
  const dom = new Map((nodes || []).map((n) => [String(n.id), String(n.domain)]));
  return (edges || []).filter((e) => {
    const a = dom.get(String(e.from)), b = dom.get(String(e.to));
    return a && b && a !== b;
  });
}
function titleMatches(want, got) {
  if (!want || !got) return false;
  const w = String(want).trim(), g = String(got).trim();
  return w === g || g.startsWith(w) || w.startsWith(g);
}
function relationSettled(rel, edges, nodes) {
  const wantId = String(rel.target);
  const wantTitle = String(rel.target_title || "");
  const byId = new Map((nodes || []).map((n) => [String(n.id), n]));
  const baseIds = new Set();
  for (const n of nodes || []) {
    if (String(n.id) === String(rel.foundation)) baseIds.add(String(n.id));
    else if (titleMatches(rel.title, n.title)) baseIds.add(String(n.id));
  }
  if (!baseIds.size) return false;
  return (edges || []).some((e) => {
    if (e.kind !== "basis") return false;
    if (!baseIds.has(String(e.to))) return false;
    const from = byId.get(String(e.from));
    if (!from) return false;
    if (String(from.id) === wantId) return true;
    return titleMatches(wantTitle, from.title);
  });
}
function parseEvidence(bodyText) {
  const rows = [];
  for (const l of String(bodyText || "").split("\n")) {
    if (!/^\s*\|/.test(l)) continue;
    const cells = l.trim().replace(/^\||\|$/g, "").split("|").map((c) => c.trim());
    if (cells.length < 3) continue;
    if (/^论断$/.test(cells[0])) continue;
    if (/^[:\- ]+$/.test(cells[0])) continue;
    if (!cells[1]) continue;
    rows.push({ claim: cells[0], source: cells[1], strength: cells[2] });
  }
  return rows;
}
const STRENGTH_ORDER = [
  { key: "教科书", label: "教科书 / 同行评审教材", re: /教科书|教材|书籍/ },
  { key: "综述", label: "综述 / 元分析", re: /综述|元分析|系统/ },
  { key: "实验", label: "实验研究 / 力学测量", re: /实验|测量|随机对照|教学实验|实证/ },
  { key: "共识", label: "共识框架 / 方法学", re: /共识|方法学|建模|形式化/ },
  { key: "其它", label: "其它", re: /.*/ },
];
function strengthBucket(s) {
  const t = String(s || "");
  for (const b of STRENGTH_ORDER) if (b.re.test(t)) return b;
  return STRENGTH_ORDER[STRENGTH_ORDER.length - 1];
}

test("跨域的边:基础学科 → 领域的那种", () => {
  const nodes = [
    { id: "10", domain: "4" }, { id: "11", domain: "2" }, { id: "12", domain: "2" },
  ];
  const edges = [
    { from: "11", to: "10", kind: "basis" },   // 跨域(2 → 4)
    { from: "11", to: "12", kind: "basis" },   // 同域(2 → 2)
    { from: "10", to: "12", kind: "see-also" }, // 跨域但不是依据
  ];
  const cross = crossDomainEdges(nodes, edges);
  assert.deepEqual(cross.map((e) => e.from + "->" + e.to), ["11->10", "10->12"]);
});

test("推导关系:链上已有依据就是'已建立'", () => {
  const nodes = [{ id: "13", title: "采样与温度" }, { id: "43", title: "概率:频率不是概率" }];
  const edges = [{ from: "13", to: "43", kind: "basis" }];
  const rel = { foundation: "base-probability", target: 13, target_title: "采样与温度", title: "概率:频率不是概率" };
  assert.equal(relationSettled(rel, edges, nodes), true);
  // 目标对不上 ⇒ 没建立
  assert.equal(relationSettled({ ...rel, target: 12, target_title: "别的" }, edges, nodes), false);
  // 参见不算 —— 参见不传递可信度,不构成"建立"
  assert.equal(relationSettled(rel, [{ from: "13", to: "43", kind: "see-also" }], nodes), false);
});

test("推导关系:编号对不上时按标题认(测试网与生产链编号不同)", () => {
  // 推导表里的编号是生产链的(13);本地链上同一个单元是 #16
  const nodes = [{ id: "16", title: "采样与温度" }, { id: "43", title: "概率:频率不是概率" }];
  const edges = [{ from: "16", to: "43", kind: "basis" }];
  const rel = { foundation: "base-probability", target: 13, target_title: "采样与温度", title: "概率:频率不是概率" };
  assert.equal(relationSettled(rel, edges, nodes), true, "标题对得上就该算已建立");
});

test("证据表:从正文里抽出论断/出处/证据强度", () => {
  const body = [
    "| 论断 | 出处 | 证据强度 |",
    "|---|---|---|",
    "| 力矩 = 力 × 力臂 | Özkaya 等 2016,doi:10.1007/978-3-319-44738-4_3 | 教科书(同行评审教材) |",
    "| 更长的力臂产生更小的关节力矩 | Nagano & Komura 2003 | 力学模型/实验研究 |",
    "",
  ].join("\n");
  const rows = parseEvidence(body);
  assert.equal(rows.length, 2);
  assert.match(rows[0].source, /doi:10\.1007/);
  assert.equal(rows[0].strength, "教科书(同行评审教材)");
  assert.match(rows[1].claim, /更长的力臂/);
});

test("证据强度:归到可比较的桶里", () => {
  assert.equal(strengthBucket("教科书(同行评审教材)").key, "教科书");
  assert.equal(strengthBucket("系统性综述").key, "综述");
  assert.equal(strengthBucket("随机对照试验 + 纵向发展研究").key, "实验");
  assert.equal(strengthBucket("共识框架(方法学)").key, "共识");
  assert.equal(strengthBucket("说不清").key, "其它");
});

test("推导关系:短名是全名的前缀也算对(「采样与温度」vs「采样与温度:…」)", () => {
  const nodes = [
    { id: "16", title: "采样与温度:从概率分布里选出下一个词元" },
    { id: "43", title: "概率:频率不是概率" },
  ];
  const edges = [{ from: "16", to: "43", kind: "basis" }];
  const rel = { foundation: "base-probability", target: 13, target_title: "采样与温度", title: "概率:频率不是概率" };
  assert.equal(relationSettled(rel, edges, nodes), true);
});

// ---- 6. 核验要点解析(member.js 的 checklistFrom) -------------------------------------
// ⚠ member.js 是浏览器脚本,这里复制一份测(与 md-util.js 不同,它还没抽成共用模块)。
function checklistFrom(text) {
  const m = /^##\s*核验要点[^\n]*\n([\s\S]*?)(?=^##\s|$(?![\s\S]))/m.exec(text || "");
  if (!m) return [];
  return m[1].split("\n")
    .map((l) => /^(\d+\.|[-*])\s+(.*)$/.exec(l))
    .filter(Boolean)
    .map((x) => x[2]);
}

test("核验要点:只取顶层条目,缩进的子项不算", () => {
  const body = [
    "## 核验要点(给人类审查者)", "",
    "1. **第一条要点。**", "",
    "2. **第二条要点。**", "",
    "3. **第三条要点,下面挂着三条出处:**", "",
    "   - 出处一:Brooks GA. *Title*", "",
    "   - 出处二:Haseler LJ, et al. *Title*", "",
    "4. **第四条要点。**",
  ].join("\n");
  const items = checklistFrom(body);
  assert.equal(items.length, 4, "应是 4 条顶层要点,不是 6 条");
  assert.match(items[0], /第一条要点/);
  assert.ok(!items.some((x) => /Brooks GA/.test(x)), "缩进的出处不该成为一条要点");
});

test("核验要点:真实的单元条数与核验人指南一致", () => {
  const fs = require("node:fs");
  const root = join(here, "../../../docs/pilot/base-science");
  const expect = {                       // 来自 testnet/REVIEWER-GUIDE-BASE-SCIENCE.md 的索引表
    "physics/base-torque": 6,
    "physics/base-balance": 6,
    "physics/base-work-energy": 7,
    "biology/base-muscle-force": 7,
    "biology/base-energy-stores": 7,    // 之前被数成 10(子项被算进来了)
  };
  for (const [rel, n] of Object.entries(expect)) {
    const text = readFileSync(join(root, rel + ".md"), "utf8");
    assert.equal(checklistFrom(text).length, n, rel + " 的要点条数不对");
  }
});
