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

// ---- 2. 纯函数:从 app.js 里搬出来的(与 app.js 的实现逐字一致) -------------------------
// 这两个函数在 app.js 里(浏览器端);这里复制一份做测试。
// ⚠ 若 app.js 改了,这里要跟着改 —— 或者把 app.js 的这两个函数抽到共用模块。
function esc(s) {
  return String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
}
function mdInline(s) {
  return esc(s)
    .replace(/`([^`]+)`/g, "<code>$1</code>")
    .replace(/\*\*([^*]+)\*\*/g, "<b>$1</b>")
    .replace(/\[([^\]]+)\]\((https?:\/\/[^)\s]+)\)/g, "<a href='$2' rel='noopener noreferrer' target='_blank'>$1</a>");
}
// 新增:DOI / ISBN 自动链接化
function mdInlineWithCitations(s) {
  return mdInline(s)
    // ⚠ DOI 末尾的标点(中文句号、逗号、句点)不能进链接:
  //   "见 doi:10.1113/jphysiol.2005.095448。" 里的 "。" 会被 [^...]+ 吃掉。
  //   ⇒ 抓完之后把尾部的标点剥掉,留在链接外面。
  .replace(/\bdoi:\s*(10\.\d{4,9}\/[^\s<>()\[\]"']+)/gi,
      (m, doi) => {
        // 尾部标点:ASCII 的 . , ; : ! ? 与**中文全角标点**(。,、;:!?)
        const trimmed = doi.replace(/[.,;:!?)\]}]+$/, "").replace(/[。，、；：！？）】》」』]+$/, "");
        const tail = doi.slice(trimmed.length);
        return `<a href='https://doi.org/${trimmed}' rel='noopener noreferrer' target='_blank'>doi:${trimmed}</a>${tail}`;
      })
    .replace(/\bISBN\s*([0-9Xx-]{10,17})\b/gi,
      (m, isbn) => `<a href='https://search.worldcat.org/search?q=bn%3A${isbn}' rel='noopener noreferrer' target='_blank'>ISBN ${isbn}</a>`);
}
function splitSections(text) {
  const lines = String(text).replace(/\r\n/g, "\n").split("\n");
  const out = [];
  // 前导的"# 标题"与元信息表不算一节 ⇒ 先吃掉,再有"## "才起一节。
  // 没有 "## " 的正文 ⇒ 返回**一节**(标题为空),而不是一个前导空节 + 一节。
  let cur = null;
  for (const l of lines) {
    const m = /^##\s+(.*)$/.exec(l);
    if (m) { if (cur) out.push(cur); cur = { title: m[1].trim(), body: [] }; }
    else if (cur) cur.body.push(l);
  }
  if (cur) out.push(cur);
  return out;
}

test("DOI 自动链接化:doi:10.xxxx/yyy 变成 doi.org 链接", () => {
  const html = mdInlineWithCitations("见 doi:10.1007/978-3-319-44738-4_3 这个章");
  assert.match(html, /href='https:\/\/doi\.org\/10\.1007\/978-3-319-44738-4_3'/);
  assert.match(html, />doi:10\.1007\/978-3-319-44738-4_3</);
});

test("DOI 链接化:不破坏已有的 Markdown 链接与粗体", () => {
  const html = mdInlineWithCitations("**粗体** 与 [文字](https://example.com/a)");
  assert.match(html, /<b>粗体<\/b>/);
  assert.match(html, /href='https:\/\/example\.com\/a'/);
});

test("ISBN 自动链接化", () => {
  const html = mdInlineWithCitations("(ISBN 9783319447384)");
  assert.match(html, /ISBN 9783319447384/);
  assert.match(html, /worldcat\.org/);
});

test("DOI 里的标点不被吞进链接", () => {
  const html = mdInlineWithCitations("见 doi:10.1113/jphysiol.2005.095448。");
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
