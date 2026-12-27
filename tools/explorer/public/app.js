"use strict";
// zhixing block explorer (L1) — dependency-free. Reads a node's JSON RPC. The RPC base
// defaults to "/rpc" (this project's server proxies it to the node, avoiding CORS/mixed
// content); you can also point it straight at a node (e.g. http://127.0.0.1:9221) when the
// node's CORS is on (M223). Field names track `daemon.rs`'s `json_*` renderers; list
// endpoints use the {total,cursor,items:[…]} page envelope; u64s are lossless quoted strings.
let RPC = "/rpc";
let timer = null;
// 单元页重画的序号(见 showUnit):只有最后一次调用才允许渲染
let unitSeq = 0;

async function j(path) {
  const r = await fetch(RPC + path, { headers: { "Accept": "application/json" } });
  if (!r.ok) throw new Error(path + " → HTTP " + r.status);
  return r.json();
}
const el = (id) => document.getElementById(id);
const short = (h) => h && h.length > 16 ? h.slice(0,10) + "…" + h.slice(-6) : (h||"");
function setView(html) { el("view").innerHTML = "<div class='body'>" + html + "</div>"; }
function card(k, v) { return `<div class='card'><div class='k'>${k}</div><div class='v'>${v}</div></div>`; }

async function connect() {
  RPC = el("rpc").value.replace(/\/+$/, "") || "/rpc";
  if (!Object.keys(DOMAIN_ZH).length) await loadDomains();
  try {
    await refreshOverview();
    el("conn").textContent = "connected"; el("conn").className = "mut";
    renderTabs();
    const deep = /^#unit\/(\d+)$/.exec(location.hash);   // shareable link: …/#unit/3
    // 当前视图从 ?view= 读(共享链接、刷新后还在同一个视图)
    const want = new URLSearchParams(location.search).get("view");
    const startTab = want && TABS.some(([t]) => t === want) ? want : "knowledge";
    if (deep) showUnit(deep[1]); else showTab(startTab);
    if (timer) clearInterval(timer);
    timer = setInterval(refreshOverview, 4000);  // poll chain tip
    refreshOpsBanner(); setInterval(refreshOpsBanner, 60000);
  } catch (e) {
    el("conn").textContent = "error: " + e.message; el("conn").className = "err";
  }
}

// 运维提醒:磁盘看守(deploy/diskwatch.sh)估算的剩余天数;只在需要关注时显示
async function refreshOpsBanner() {
  let b = el("opsBanner");
  if (!b) {
    b = document.createElement("div"); b.id = "opsBanner";
    document.querySelector("main").prepend(b);
  }
  try {
    const r = await fetch("/status/disk.json", { cache: "no-store" });
    if (!r.ok) { b.innerHTML = ""; return; }
    const d = await r.json();
    if (d.level === "stopped") {
      b.innerHTML = `<div class='banner bad'>服务器磁盘空间不足(剩余 ${Math.round(d.free_mb)} MB),测试网验证节点已暂停以保护主机上的其他服务。数据完整;腾出空间后重新启动即可恢复。</div>`;
    } else if (d.level === "warn") {
      b.innerHTML = `<div class='banner warn'>运维提醒:按当前速度(每天约 ${Math.round(d.growth_mb_per_day)} MB),约 ${esc(d.days_left)} 天后服务器磁盘将不足,测试网届时会自动暂停。需要组织者处理(扩容或重开链)。</div>`;
    } else b.innerHTML = "";
  } catch (_) { b.innerHTML = ""; }
}

async function refreshOverview() {
  const [h, sup, ver, info] = await Promise.all([ j("/height"), j("/supply"), j("/version"), j("/info") ]);
  el("overview").innerHTML =
    card("height", esc(h.height)) +
    card("head", `<span class='hash'>${esc(short(info.head))}</span>`) +
    card("protocol version", esc(ver.version)) +
    card("supply (µ$COG)", esc(sup.supply)) +
    card("bonded", esc(sup.bonded)) +
    card("supply conserved", sup.conserved ? "<span style='color:var(--ok)'>yes</span>" : "<span class='err'>NO</span>") +
    card("genesis", `<span class='hash'>${esc(short(info.genesis_hash))}</span>`);
}

const TABS = [
  ["knowledge", "Knowledge"], ["foundation", "地基"], ["terrain", "认知地图"], ["gaps", "缺口"], ["blocks", "Blocks"], ["tx", "Tx lookup"],
  ["account", "Account"], ["graph", "Graph"],
  ["cnfts", "cNFTs"], ["validators", "Validators"], ["staking", "Staking"],
  ["proposals", "Governance"], ["supply", "Supply"],
];
function renderTabs() {
  el("tabs").innerHTML = TABS.map(([k,l]) => `<button id='tab-${k}' data-tab='${k}'>${l}</button>`).join("");
  el("tabs").querySelectorAll("button").forEach(b => b.addEventListener("click", () => showTab(b.dataset.tab)));
}
function showTab(k) {
  TABS.forEach(([t]) => { const b = el("tab-"+t); if (b) b.className = (t===k ? "on" : ""); });
  // 当前视图记在 URL 的 ?view= 里 —— 刷新(或者改了 ?domain= 之后重载)还在同一个视图。
  // 不记的话,选了"只看域 2"再刷新就回到 Knowledge,图没了。
  try {
    const u = new URL(location.href);
    if (u.searchParams.get("view") !== k) {
      u.searchParams.set("view", k);
      history.replaceState(null, "", u.toString());
    }
  } catch (_) { /* URL 不可改就算了,不影响功能 */ }
  ({ knowledge:tabKnowledge,
     foundation:() => window.ZXFoundation ? ZXFoundation.show() : setView("<span class='mut'>地基视图未加载</span>"),
     terrain:() => window.ZXTerrain ? ZXTerrain.show() : setView("<span class='mut'>认知地图未加载</span>"),
     gaps:() => window.ZXExplore ? ZXExplore.showGaps() : setView("<span class='mut'>缺口视图未加载</span>"),
     blocks:tabBlocks, tx:tabTx, account:tabAccount, graph:tabGraph, validators:tabValidators,
     staking:tabStaking, proposals:tabProposals, cnfts:tabCnfts, supply:tabSupply })[k]();
}

async function tabBlocks() {
  setView("<span class='mut'>loading…</span>");
  const tip = Number((await j("/height")).height);
  const from = Math.max(1, tip - 14);
  const rows = [];
  for (let hgt = tip; hgt >= from; hgt--) {
    try {
      const b = await j("/block/" + hgt);
      rows.push(`<tr><td><a class='link' data-blk='${hgt}'>#${esc(b.height)}</a></td>
        <td class='hash'>${esc(short(b.hash))}</td><td>${esc(b.proposer)}</td><td>${esc(b.txs)}</td>
        <td class='mut'>${esc(b.timestamp_days)}</td></tr>`);
    } catch (e) { /* pruned/absent: skip */ }
  }
  setView(`<h2 style='border:0;padding:0 0 8px'>Latest blocks (tip #${tip})</h2>
    <table><tr><th>height</th><th>hash</th><th>proposer</th><th>txs</th><th>ts(days)</th></tr>${rows.join("")}</table>`);
  el("view").querySelectorAll("a[data-blk]").forEach(a => a.addEventListener("click", () => showBlock(Number(a.dataset.blk))));
}

async function showBlock(hgt) {
  setView("<span class='mut'>loading…</span>");
  try {
    const b = await j("/block/" + hgt);
    let txs = [];
    try { txs = (await j(`/block/${hgt}/txs`)).items || []; } catch (e) {}
    const txrows = txs.length ? txs.map(t =>
      `<tr><td><a class='link' data-tx='${esc(t.hash)}'>${esc(short(t.hash))}</a></td><td>${esc(t.author)}</td></tr>`
    ).join("") : "<tr><td class='mut' colspan=2>(empty block)</td></tr>";
    setView(`<p><a class='link' id='back'>← blocks</a></p>
      <h2 style='border:0;padding:0 0 8px'>Block #${esc(b.height)}</h2>
      <kv><b>hash</b><span class='mono'>${esc(b.hash)}</span></kv>
      <kv><b>prev_hash</b><span class='mono hash'>${esc(b.prev_hash)}</span></kv>
      <kv><b>proposer</b>${esc(b.proposer)}</kv>
      <kv><b>timestamp_days</b>${esc(b.timestamp_days)}</kv>
      <kv><b>state_root</b><span class='mono hash'>${esc(b.state_root)}</span></kv>
      <kv><b>accounts_root</b><span class='mono hash'>${esc(b.accounts_root)}</span></kv>
      <kv><b>txs / fees</b>${esc(b.txs)} / ${esc(b.fees)}</kv>
      <kv><b>stake_ops / evidence / val_updates</b>${esc(b.stake_ops)} / ${esc(b.evidence)} / ${esc(b.validator_updates)}</kv>
      <h2 style='border:0;padding:12px 0 8px'>Transactions</h2>
      <table><tr><th>hash</th><th>author</th></tr>${txrows}</table>`);
    el("back").addEventListener("click", () => showTab("blocks"));
    el("view").querySelectorAll("a[data-tx]").forEach(a => a.addEventListener("click", () => showTxHash(a.dataset.tx)));
  } catch (e) { setView("<span class='err'>" + esc(e.message) + "</span>"); }
}

function tabTx() {
  setView(`<kv><b>tx hash (64-hex)</b><input id='txq' size='70' placeholder='content hash'></kv>
    <p><button id='txgo'>Look up</button></p>
    <div id='txout' class='mut'>Enter a committed tx's content hash.</div>`);
  el("txgo").addEventListener("click", () => showTxHash(el("txq").value.trim()));
}
async function showTxHash(h) {
  try {
    const d = await j(`/tx/${h}/detail`);
    const html = `<kv><b>hash</b><span class='mono'>${esc(d.hash)}</span></kv>
      <kv><b>height</b>#${esc(d.height)}</kv>
      <kv><b>author</b>${esc(d.author)}</kv>
      <kv><b>domain</b>${esc(d.domain)}</kv>
      <kv><b>stake / fee</b>${esc(d.stake)} / ${esc(d.fee)}</kv>
      <kv><b>nonce</b>${esc(d.nonce)}</kv>
      <kv><b>reviews</b>${esc(d.reviews)}</kv>
      <kv><b>replication</b>${esc(d.repl_success)} / ${esc(d.repl_total)}</kv>
      <kv><b>timestamp_days</b>${esc(d.timestamp_days)}</kv>
      <kv><b>embedding_dims</b>${esc(d.embedding_dims)}</kv>`;
    if (el("txout")) el("txout").innerHTML = html; else setView(html);
  } catch (e) {
    const msg = `<span class='err'>not found / not committed (${esc(e.message)})</span>`;
    if (el("txout")) el("txout").innerHTML = msg; else setView(msg);
  }
}

function tabAccount() {
  setView(`<kv><b>account id (u64)</b><input id='acq' size='20' placeholder='e.g. 1'></kv>
    <p><button id='acgo'>Look up</button></p>
    <div id='acout' class='mut'>Enter an account id. Or see the accounts list below.</div>
    <h2 style='border:0;padding:12px 0 8px'>Accounts</h2><div id='aclist' class='mut'>loading…</div>`);
  el("acgo").addEventListener("click", () => showAccount(el("acq").value.trim()));
  j("/accounts").then(p => {
    const items = p.items || [];
    el("aclist").innerHTML = `<table><tr><th>id</th><th>balance</th><th>accepted</th><th>earned</th></tr>` +
      items.map(a => `<tr><td><a class='link' data-acc='${esc(a.id)}'>${esc(a.id)}</a></td>
        <td>${esc(a.balance)}</td><td>${esc(a.accepted)}</td><td>${esc(a.earned_total)}</td></tr>`).join("") + `</table>`;
    el("aclist").querySelectorAll("a[data-acc]").forEach(a => a.addEventListener("click", () => showAccount(a.dataset.acc)));
  }).catch(e => el("aclist").innerHTML = `<span class='err'>${esc(e.message)}</span>`);
}
async function showAccount(id) {
  try {
    const a = await j("/account/" + id);
    el("acout").innerHTML = `<kv><b>id</b>${esc(a.id)}</kv>
      <kv><b>balance</b>${esc(a.balance)}</kv>
      <kv><b>staked_total</b>${esc(a.staked_total)}</kv>
      <kv><b>earned_total</b>${esc(a.earned_total)}</kv>
      <kv><b>slashed_total</b>${esc(a.slashed_total)}</kv>
      <kv><b>submissions / accepted</b>${esc(a.submissions)} / ${esc(a.accepted)}</kv>
      <kv><b>pubkey</b><span class='mono hash'>${esc(a.pubkey)}</span></kv>`;
  } catch (e) { el("acout").innerHTML = `<span class='err'>${esc(e.message)}</span>`; }
}

async function listTab(path, title, cols, row) {
  setView("<span class='mut'>loading…</span>");
  try {
    const items = (await j(path)).items || [];
    const head = cols.map(c => `<th>${c}</th>`).join("");
    const body = items.length ? items.map(row).join("") : `<tr><td class='mut' colspan=${cols.length}>(none)</td></tr>`;
    setView(`<h2 style='border:0;padding:0 0 8px'>${title}</h2><table><tr>${head}</tr>${body}</table>`);
  } catch (e) { setView(`<span class='err'>${esc(e.message)}</span>`); }
}
const tabGraph = () => listTab("/graph", "Cognitive graph nodes (PoK)", ["node_id","domain","dim","embedding"],
  g => `<tr><td>${esc(g.node_id)}</td><td>${esc(g.domain)}</td><td>${esc(g.dim)}</td><td class='mono'>[${(g.embedding||[]).map(x => esc(x)).join(", ")}]</td></tr>`);
const tabValidators = () => listTab("/validators", "Validators", ["id","power","pubkey"],
  v => `<tr><td>${esc(v.validator_id)}</td><td>${esc(v.power)}</td><td class='mono hash'>${esc(short(v.pubkey))}</td></tr>`);
const tabProposals = () => listTab("/proposals", "Governance proposals", ["id","param","value","created","period","yes/votes"],
  p => `<tr><td>${esc(p.id)}</td><td>${esc(p.param)}</td><td>${esc(p.value)}</td><td>${esc(p.created_height)}</td><td>${esc(p.voting_period)}</td><td>${esc(p.yes)}/${esc(p.votes)}</td></tr>`);
const tabCnfts = () => listTab("/cnfts", "cNFT contribution certificates", ["node_id","contributor","domain","reward(µ)","height"],
  c => `<tr><td>${esc(c.node_id)}</td><td>${esc(c.contributor)}</td><td>${esc(c.domain)}</td><td>${esc(c.reward_micro)}</td><td>${esc(c.height)}</td></tr>`);

// Staking lifecycle: live bonds (voting-power stake) + the unbonding queue (bonds in
// their cooldown, released at mature_height). Fields track daemon.rs json_bonds/json_unbonding.
async function tabStaking() {
  setView("<span class='mut'>loading…</span>");
  try {
    const [bp, up, info] = await Promise.all([ j("/bonds"), j("/unbonding"), j("/info") ]);
    const bonds = bp.items || [], unb = up.items || [], tip = Number(info.height);
    const brows = bonds.length ? bonds.map(b =>
      `<tr><td>${esc(b.validator_id)}</td><td>${esc(b.bonded)}</td></tr>`).join("")
      : "<tr><td class='mut' colspan=2>(no active bonds — ./cmd bond)</td></tr>";
    const urows = unb.length ? unb.map(u => {
      const left = Number(u.mature_height) - tip;
      return `<tr><td>${esc(u.account)}</td><td>${esc(u.amount)}</td><td>${esc(u.mature_height)}</td>
        <td class='mut'>${left > 0 ? "in " + left + " blocks" : "matured"}</td></tr>`;
    }).join("") : "<tr><td class='mut' colspan=4>(unbonding queue empty — ./cmd unbond)</td></tr>";
    setView(`<h2 style='border:0;padding:0 0 8px'>Active bonds (total ${esc(bp.total_bonded)} µ$COG)</h2>
      <table><tr><th>validator_id</th><th>bonded(µ)</th></tr>${brows}</table>
      <h2 style='border:0;padding:16px 0 8px'>Unbonding queue (tip #${tip})</h2>
      <table><tr><th>account</th><th>amount(µ)</th><th>mature_height</th><th>status</th></tr>${urows}</table>`);
  } catch (e) { setView(`<span class='err'>${esc(e.message)}</span>`); }
}

async function tabSupply() {
  setView("<span class='mut'>loading…</span>");
  try {
    const s = await j("/supply");
    setView(`<h2 style='border:0;padding:0 0 8px'>Money supply (µ$COG)</h2>
      <kv><b>supply</b>${esc(s.supply)}</kv>
      <kv><b>accounts_balance</b>${esc(s.accounts_balance)}</kv>
      <kv><b>treasury</b>${esc(s.treasury)}</kv>
      <kv><b>bonded</b>${esc(s.bonded)}</kv>
      <kv><b>unbonding</b>${esc(s.unbonding)}</kv>
      <kv><b>bridge_locked</b>${esc(s.bridge_locked)}</kv>
      <kv><b>bridge_minted</b>${esc(s.bridge_minted)}</kv>
      <kv><b>conserved</b>${s.conserved ? "<span style='color:var(--ok)'>yes</span>" : "<span class='err'>NO</span>"}</kv>`);
  } catch (e) { setView(`<span class='err'>${esc(e.message)}</span>`); }
}

// K7: knowledge units (testnet stage 1). Credibility is in basis points (10000 = 1.0);
// effective credibility = min(own, every "basis" citation's effective credibility), so the
// bottleneck column names the weakest foundation a unit stands on.
const LAYER_ZH = { foundation: "基础", explanation: "解释", scenario: "场景", application: "应用" };
const LIFECYCLE_ZH = { active: "活跃", dormant: "休眠", superseded: "已取代", contested: "竞争" };
const CITE_KIND_ZH = { basis: "依据", "see-also": "参见", supersedes: "取代" };
function lifecycleLabel(s) {
  if (!s || s === "active") return "";
  return `<span class='lc ${esc(s)}'>${esc(LIFECYCLE_ZH[s] || s)}</span>`;
}
// 「基础」现在有一条可检查的判据:**依据为空**(见 docs/KNOWLEDGE-LAYERS-2026-12-11.md)。
// 链上的 layer 是发布者声明的、创建后不可改,所以声明值与判据可能对不上——
// 这种情况要**标出来**,让读者看得见,而不是自己去比。
// 对不上的只有一种:声明"基础"却有「依据」(那它其实是解释层)。
function layerHint(u) {
  if (u.layer !== "foundation") return "";
  const cites = u.cites || [];
  const hasBasis = cites.some((c) => c.kind === "basis");
  if (!hasBasis) return "";
  return `<span class='mut' title='按新的判据(基础=依据为空),它其实建立在别的单元之上——链上的 layer 是发布者声明的,创建后不可改'>⚠</span>`;
}
// 领域名称只在 /ns/v1/domains.jsonld 定义(知识互操作词表的领域概念方案);启动时载入。
// 词表里有名字 ≠ 链已接受:新增领域按高度激活,激活前链会拒绝。所以再问一次链
// (/rpc/domains,旧节点没有就退回词表),把还没激活的领域标出来,不让成员选。
const DOMAIN_ZH = {};
const DOMAIN_PENDING = new Set();   // 词表里有、但链还没接受的领域
// 基础学科域(词表里 drafts 以 base-science/ 开头:域 4 物理 · 5 生物 · 6 数学)。
// 它们不是"领域"的一部分,而是**整张图的地基** —— 地形图上单独占最底下一层。
const DOMAIN_BASE = new Set();
async function loadDomains() {
  try {
    const scheme = await (await fetch("/ns/v1/domains.jsonld")).json();
    for (const c of scheme.concepts || []) {
      DOMAIN_ZH[c.notation] = (c.prefLabel && c.prefLabel.zh) || c.notation;
      if (c.drafts && String(c.drafts).startsWith("base-science/")) DOMAIN_BASE.add(String(c.notation));
    }
  } catch (_) { /* 取不到就只显示编号 */ }
  try {
    const r = await fetch("/rpc/domains", { headers: { Accept: "application/json" } });
    if (r.ok) {
      const d = await r.json();
      if (d && Array.isArray(d.next)) {
        const ok = new Set(d.next.map(String));
        for (const k of Object.keys(DOMAIN_ZH)) if (!ok.has(String(k))) DOMAIN_PENDING.add(String(k));
      }
    }
  } catch (_) { /* 旧节点没有 /domains:当作全都可用 */ }
}
const domainName = d => DOMAIN_ZH[d] ? `${DOMAIN_ZH[d]} (${d})` : String(d);
function credBar(bps) {
  const v = Number(bps) / 10000;
  const pct = Math.round(v * 100);
  const color = v >= 0.6 ? "var(--ok)" : v >= 0.3 ? "#d9a400" : "#c0392b";
  return `<span style='display:inline-block;width:80px;height:8px;background:#ddd;vertical-align:middle'>` +
    `<span style='display:block;width:${pct}%;height:8px;background:${color}'></span></span> ${v.toFixed(1)}`;
}

// ---- knowledge bodies: fetched from the content-addressed store, re-hashed in the browser ----
const bodyCache = new Map();
async function sha256hex(buf) {
  const d = await crypto.subtle.digest("SHA-256", buf);
  return Array.from(new Uint8Array(d)).map(b => b.toString(16).padStart(2, "0")).join("");
}
// → {text, ok} | null. ok=false ⇒ bytes don't match the on-chain hash (never shown as content).
async function fetchBody(hash) {
  if (bodyCache.has(hash)) return bodyCache.get(hash);
  const p = (async () => {
    const r = await fetch("/bodies/" + hash);
    if (!r.ok) return null;
    const buf = await r.arrayBuffer();
    return { ok: (await sha256hex(buf)) === hash, text: new TextDecoder().decode(buf) };
  })().catch(() => null);
  bodyCache.set(hash, p);
  return p;
}
function bodyTitle(text) { const m = /^#\s+(.+)$/m.exec(text); return m ? m[1].trim() : ""; }
// 行内 markdown、按节切分与转义:**在 md-util.js 里**(浏览器端与 node 测试共用一份,
// 免得测试里复制的那份与实现不一致)。下面这三个名字直接用共用模块的。
//   esc(s)           HTML 转义
//   mdInline(s)      行内 markdown + DOI/ISBN 自动链接化
//   splitSections(t) 按 `## ` 把正文切成节
// ⚠ 用 window.ZXMd 的兜底副本:md-util.js 万一没加载上(CDN 缓存了旧 index.html
//   但 app.js 是新的,或 vice versa),这里不至于让**整个应用**崩掉。
//   正常路径下用的是 md-util.js 那份(浏览器端与 node 测试共用同一份实现)。
const ZXMd = window.ZXMd || (() => {
  const escFallback = (s) => String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
  return {
    esc: escFallback,
    mdInline: (s) => escFallback(s)
      .replace(/`([^`]+)`/g, "<code>$1</code>")
      .replace(/\*\*([^*]+)\*\*/g, "<b>$1</b>")
      .replace(/\[([^\]]+)\]\((https?:\/\/[^)\s]+)\)/g, "<a href='$2' rel='noopener noreferrer' target='_blank'>$1</a>"),
    splitSections: () => [],
  };
})();
const { esc, mdInline, splitSections } = ZXMd;
function renderMd(text) {
  const lines = text.replace(/\r\n/g, "\n").split("\n"), out = [];
  let i = 0;
  const cells = l => l.trim().replace(/^\||\|$/g, "").split("|").map(c => c.trim());
  while (i < lines.length) {
    const l = lines[i];
    if (/^```/.test(l)) {
      const buf = []; i++;
      while (i < lines.length && !/^```/.test(lines[i])) buf.push(lines[i++]);
      i++; out.push(`<pre>${esc(buf.join("\n"))}</pre>`); continue;
    }
    const h = /^(#{1,6})\s+(.*)$/.exec(l);
    if (h) { const n = Math.min(h[1].length + 2, 6); out.push(`<h${n} class='md'>${mdInline(h[2])}</h${n}>`); i++; continue; }
    if (/^\s*\|/.test(l)) {
      const rows = [];
      while (i < lines.length && /^\s*\|/.test(lines[i])) rows.push(lines[i++]);
      const body = rows.filter((r, k) => !(k === 1 && /^[\s|:-]+$/.test(r)));
      const [head, ...rest] = body;
      out.push(`<table class='md'><tr>${cells(head).map(c => `<th>${mdInline(c)}</th>`).join("")}</tr>` +
        rest.map(r => `<tr>${cells(r).map(c => `<td>${mdInline(c)}</td>`).join("")}</tr>`).join("") + "</table>");
      continue;
    }
    if (/^\s*([-*]|\d+\.)\s+/.test(l)) {
      const ordered = /^\s*\d+\./.test(l), items = [];
      while (i < lines.length && /^\s*([-*]|\d+\.)\s+/.test(lines[i])) items.push(lines[i++].replace(/^\s*([-*]|\d+\.)\s+/, ""));
      const t = ordered ? "ol" : "ul";
      out.push(`<${t} class='md'>${items.map(x => `<li>${mdInline(x)}</li>`).join("")}</${t}>`); continue;
    }
    if (/^>\s?/.test(l)) {
      const buf = [];
      while (i < lines.length && /^>\s?/.test(lines[i])) buf.push(lines[i++].replace(/^>\s?/, ""));
      out.push(`<blockquote class='md'>${mdInline(buf.join(" "))}</blockquote>`); continue;
    }
    if (!l.trim()) { i++; continue; }
    const buf = [];
    while (i < lines.length && lines[i].trim() && !/^(#{1,6}\s|```|\s*\||\s*([-*]|\d+\.)\s|>)/.test(lines[i])) buf.push(lines[i++]);
    out.push(`<p class='md'>${buf.map(mdInline).join("<br>")}</p>`);
  }
  return out.join("");
}
async function fillBody(slot, hash) {
  const b = await fetchBody(hash);
  if (!b) { slot.innerHTML = "<span class='mut'>正文未上传到正文仓库(链上只有哈希)</span>"; return; }
  if (!b.ok) { slot.innerHTML = "<span class='err'>正文与链上哈希不一致,已拒绝显示</span>"; return; }
  slot.innerHTML = "<div class='ok'>✓ 正文与链上哈希一致</div><div class='mdbody'>" + renderMd(b.text) + "</div>";
}

async function tabKnowledge() {
  setView("<span class='mut'>loading…</span>");
  try {
    const items = (await j("/units?limit=500")).items || [];
    const rows = items.length ? items.map(u => {
      const c = u.credibility, b = c.bottleneck;
      const neck = b ? `<a class='link' data-unit='${esc(b.unit)}'>#${esc(b.unit)} v${esc(b.version)}</a>` : "<span class='mut'>—</span>";
      return `<tr><td><a class='link' data-unit='${esc(u.id)}'>#${esc(u.id)}</a></td>
        <td><a class='link' data-unit='${esc(u.id)}' data-title='${esc(u.id)}'><span class='mut'>…</span></a></td>
        <td>${esc(LAYER_ZH[u.layer] || u.layer)}${layerHint(u)}</td><td>${esc(domainName(u.domain))}</td><td>${lifecycleLabel(u.lifecycle)}</td><td>${esc(u.versions)}</td>
        <td>${esc(c.passes)}${Number(c.needs) ? ` <span class='err'>−${esc(c.needs)}</span>` : ""}</td><td>${credBar(c.self_bps)}</td><td>${credBar(c.effective_bps)}</td><td>${neck}</td></tr>`;
    }).join("") : "<tr><td class='mut' colspan=9>(no knowledge units yet — ./cmd knowledge)</td></tr>";
    setView(`<h2 style='border:0;padding:0 0 8px'>Knowledge units</h2>
      <div class='searchbar'>
        <input id='kSearch' placeholder='搜索标题与正文(中英文均可)' size='40' autocomplete='off'>
        <select id='kDomain'><option value=''>全部领域</option>${Object.entries(DOMAIN_ZH).map(([k, v]) => `<option value='${esc(k)}'>${esc(v)}${DOMAIN_PENDING.has(String(k)) ? "(尚未激活)" : ""}</option>`).join("")}</select>
        <select id='kLayer'><option value=''>全部层级</option><option value='foundation'>基础</option><option value='explanation'>解释</option><option value='scenario'>场景</option><option value='application'>应用</option></select>
        <button id='kSearchGo'>搜索</button>
        <a id='kExport' class='link' href='/export/units' download>导出全部(JSONL)</a>
        <a id='kExportLd' class='link' href='/export/units?format=jsonld' download title='知识互操作词表 v1(JSON-LD),可被语义网工具直接读取'>导出(JSON-LD)</a>
      </div>
      <div id='kSearchOut'></div>
      <div id='authorSlot'></div>
      <div id='reviewQueue'></div>
      <p class='mut'>有效可信度 = 自身可信度与所依据单元有效可信度的最小值。"被谁卡住"指出它最薄弱的地基。</p>
      <table><tr><th>unit</th><th>标题</th><th>层级</th><th>领域</th><th>状态</th><th>版本数</th><th>核验通过 / 需修改</th><th>自身</th><th>有效</th><th>被谁卡住</th></tr>${rows}</table>`);
    el("view").querySelectorAll("a[data-unit]").forEach(a => a.addEventListener("click", () => showUnit(a.dataset.unit)));
    if (window.ZXAuthor) ZXAuthor.attachKnowledge();
    wireSearch();
    // 详情只取一次:标题与"先核验哪个"都要用
    const details = await Promise.all(items.map(u => j("/unit/" + u.id).catch(() => null)));
    const titles = {};
    await Promise.all(details.filter(Boolean).map(async u => {
      const v = u.versions[u.versions.length - 1];
      const b = v && v.bodies[0] ? await fetchBody(v.bodies[0].hash) : null;
      titles[u.id] = b && b.ok ? bodyTitle(b.text) : "";
    }));
    // titles live in the bodies: latest version's first body, verified against its hash
    el("view").querySelectorAll("a[data-title]").forEach(a => {
      const t = titles[a.dataset.title];
      a.innerHTML = t ? esc(t) : "<span class='mut'>(正文未上传)</span>";
    });
    renderQueue(details.filter(Boolean), titles);
  } catch (e) { setView(`<span class='err'>${esc(e.message)}</span>`); }
}

// "先核验哪个":按"有多少单元直接或间接依据它"排序(与 tools/kgraph.py 的优先核验顺序同一规则)。
// 核验地基,能抬高的下游单元最多;一个单元的有效可信度不会超过它所依据的单元。
function reviewQueue(details, me) {
  const latest = u => u.versions[u.versions.length - 1];
  const basisOf = {};
  details.forEach(u => { basisOf[u.id] = latest(u).cites.filter(c => c.kind === "basis").map(c => String(c.unit)); });
  const downstream = id => {
    let n = 0;
    details.forEach(u => {
      if (u.id === id) return;
      const seen = new Set(), todo = [...basisOf[u.id]];
      while (todo.length) {
        const x = todo.pop();
        if (x === id) { n++; return; }
        if (seen.has(x)) continue;
        seen.add(x); todo.push(...(basisOf[x] || []));
      }
    });
    return n;
  };
  return details.map(u => {
    const v = latest(u), c = v.credibility;
    return { id: u.id, layer: u.layer, domain: u.domain, version: v.n, publisher: String(v.publisher),
      passes: Number(c.passes), needs: Number(c.needs), down: downstream(u.id),
      mine: me && String(v.publisher) === String(me), done: me && v.verifications.some(r => String(r.verifier) === String(me)) };
  }).filter(q => !q.mine && !q.done && q.passes - q.needs < 4)  // 已有 4 位净通过(0.9 封顶附近)的不再优先
    .sort((a, b) => (b.down - a.down) || ((a.passes - a.needs) - (b.passes - b.needs)) || (Number(a.id) - Number(b.id)));
}

function renderQueue(details, titles) {
  const box = el("reviewQueue");
  if (!box) return;
  const me = window.ZXMember && ZXMember.account();
  const q = reviewQueue(details, me).slice(0, 6);
  const who = me ? `(已排除你发布的和你核验过的)` : `(在「我的身份」里解锁后,会排除你发布的和你核验过的)`;
  box.innerHTML = q.length
    ? `<h3 class='md'>先核验这些 <span class='mut' style='font-weight:normal'>${who}</span></h3><ol class='queue'>` + q.map(x =>
        `<li><a class='link' data-unit='${esc(x.id)}'>#${esc(x.id)} ${esc(titles[x.id] || "")}</a>
         <span class='mut'>· ${esc(LAYER_ZH[x.layer] || x.layer)} · ${esc(domainName(x.domain))} · v${esc(x.version)} ·
         ${x.down ? `<b>${x.down}</b> 个单元依据它` : "没有单元依据它"} · 已有 ${x.passes} 位通过${x.needs ? `、${x.needs} 位需修改` : ""}</span></li>`).join("") + "</ol>"
    : (me ? "<p class='mut'>暂时没有需要你核验的单元。</p>" : "");
  box.querySelectorAll("a[data-unit]").forEach(a => a.addEventListener("click", () => showUnit(a.dataset.unit)));
}
// 全文检索:走浏览器服务的 /search(正文在正文仓库,链上只有哈希)
function wireSearch() {
  const go = () => runSearch();
  el("kSearchGo").addEventListener("click", go);
  el("kSearch").addEventListener("keydown", (e) => { if (e.key === "Enter") go(); });
  el("kDomain").addEventListener("change", go);
  el("kLayer").addEventListener("change", go);
}

async function runSearch() {
  const q = el("kSearch").value.trim();
  const domain = el("kDomain").value, layer = el("kLayer").value;
  const out = el("kSearchOut");
  if (!q && !domain && !layer) { out.innerHTML = ""; return; }
  out.innerHTML = "<span class='mut'>搜索中…</span>";
  const p = new URLSearchParams();
  if (q) p.set("q", q);
  if (domain) p.set("domain", domain);
  if (layer) p.set("layer", layer);
  try {
    const r = await fetch("/search?" + p.toString());
    if (!r.ok) throw new Error("HTTP " + r.status);
    const d = await r.json();
    if (!d.items.length) { out.innerHTML = "<p class='mut'>没有匹配的单元。</p>"; return; }
    out.innerHTML = `<p class='mut'>${d.total} 条结果</p><table><tr><th>单元</th><th>标题</th><th>层级</th><th>领域</th><th>命中</th><th>有效可信度</th><th>卡在谁身上</th></tr>` +
      d.items.map((i) => {
        // 「卡在谁身上」= 决定有效可信度的那条依据。白皮书说可信度是算出来的,
        // 检索命中的单元如果没显示它被谁卡住,读者只看到一个数字,不知道能不能用。
        const c = i.credibility || {};
        const b = c.bottleneck;
        const neck = b ? `<a class='link' data-unit='${esc(b.unit)}'>#${esc(b.unit)} v${esc(b.version)}</a>` : "<span class='mut'>—</span>";
        return `<tr>
        <td><a class='link' data-unit='${esc(i.id)}'>#${esc(i.id)}</a></td>
        <td><a class='link' data-unit='${esc(i.id)}'>${esc(i.title || "(正文未上传)")}</a></td>
        <td>${esc(LAYER_ZH[i.layer] || i.layer)}</td><td>${esc(domainName(i.domain))}</td>
        <td class='mut'>${esc(i.excerpt.slice(0, 160))}</td>
        <td>${credBar(c.effective_bps || 0)}</td><td>${neck}</td></tr>`;
      }).join("") + "</table>";
    out.querySelectorAll("a[data-unit]").forEach((a) => a.addEventListener("click", () => showUnit(a.dataset.unit)));
  } catch (e) {
    out.innerHTML = `<span class='err'>搜索失败:${esc(e.message)}</span>`;
  }
}

async function showUnit(id) {
  history.replaceState(null, "", "#unit/" + id);
  setView("<span class='mut'>loading…</span>");
  // 下面有几次 await(要读成员目录与 /info)。两次调用可能交错,
  // 后一次 setView 会把前一次的 DOM 换掉 ⇒ 之后取的节点可能是 null。
  // 用递增序号:只有最后一次调用的结果才允许渲染。
  const seq = ++unitSeq;
  try {
    const u = await j("/unit/" + id);
    // 核验人有没有资格计入可信度:链上的核验记录只有 {verifier,verdict,height,note_hash},
    // 资格要另算(成员页已经会算:"你还在见习期,核验照常记录,但暂不计入可信度")。
    // 这里把同一套判定接到单元页上——否则读者会以为见习期成员的"通过"也计入了。
    const members = await j("/members?limit=500").catch(() => null);
    const memberById = new Map(((members && members.items) || []).map(m => [String(m.id), m]));
    const info = await j("/info?format=json").catch(() => null);
    const probationBlocks = Number((info && info.probation_blocks) || 0);
    // 见习期判断与链上一致(node/src/knowledge.rs 的 is_established),判定式在
    // ZXUtil.probationLeft 里,与成员页共用同一份:
    // 计入可信度 ⟺ 创始成员,或 joined_height + probation_blocks <= 核验高度。
    // 注意是**核验当时**的高度——见习期内做的核验,后来满了也不算数。
    const qualifiedAt = (verifier, height) => {
      const m = memberById.get(String(verifier));
      if (!m) return null;                       // 拿不到成员信息:不乱说
      if (Number(m.inviter) === 0) return true;    // 创始成员
      if (!probationBlocks) return null;          // 不知道见习期长度:不下结论
      return Number(m.joined_height) + probationBlocks <= Number(height);
    };
    // 那个核验人当时差多少才满见习期
    const leftAt = (verifier, height) => {
      const m = memberById.get(String(verifier));
      if (!m || Number(m.inviter) === 0) return null;
      const left = Number(m.joined_height) + probationBlocks - Number(height);
      return left > 0 ? left : null;
    };
    const vers = u.versions.slice().reverse().map((v, vi) => {
      const c = v.credibility;
      const cites = v.cites.length ? v.cites.map(x =>
        `<a class='link' data-unit='${esc(x.unit)}'>#${esc(x.unit)} v${esc(x.version)}</a> <span class='mut'>(${esc(CITE_KIND_ZH[x.kind] || x.kind)})</span>`).join("<br>") : "<span class='mut'>—</span>";
      const stale = c.stale_cites.map(s => `<div class='err'>引用已过时:#${esc(s.unit)} 引用 v${esc(s.cited)},当前 v${esc(s.current)}</div>`).join("");
      const ver = v.verifications.length ? v.verifications.map(r => {
        const q = qualifiedAt(r.verifier, r.height);
        const left = q === false ? leftAt(r.verifier, r.height) : null;
        const badge = q === null ? "" :
          q ? " <span class='ok'>计入可信度</span>" :
              " <span class='mut'>(核验时仍在见习期,不计入可信度" +
                (left ? ";当时还差 " + esc(ZXUtil.probationText(left)) : "") + ")</span>";
        return `account ${esc(r.verifier)} · ${r.verdict === "pass" ? "通过" : "需修改"} · height ${esc(r.height)}${badge}` +
        (r.note_hash && !/^0+$/.test(r.note_hash)
          ? `<br><span class='mut'>说明:${esc(short(r.note_hash))} <a class='link' data-note='${esc(r.note_hash)}'>看原文</a></span>`
          : "");
      }).join("<br>") : "<span class='mut'>尚无核验</span>";
      const bodies = v.bodies.map(b => `${esc(b.lang)}: <span class='mono hash'>${esc(short(b.hash))}</span>`).join("<br>");
      return `<h2 style='border:0;padding:12px 0 6px'>v${esc(v.n)}</h2>
        <kv><b>publisher / height</b>account ${esc(v.publisher)} · ${esc(v.published_height)}</kv>
        <kv><b>来源</b>${esc(v.source)}</kv>
        <kv><b>正文哈希</b>${bodies}</kv>
        ${v.bodies.map(b => `<div class='bodyslot' data-hash='${esc(b.hash)}'><span class='mut'>正文加载中…</span></div>`).join("")}
        <kv><b>可信度</b>自身 ${credBar(c.self_bps)} · 有效 ${credBar(c.effective_bps)} · 核验通过 ${esc(c.passes)}${Number(c.needs) ? ` · <span class='err'>需修改 ${esc(c.needs)}(每一位抵消一位通过)</span>` : ""}</kv>
        <kv><b>引用</b>${cites}</kv>${stale}
        <kv><b>核验记录</b>${ver}</kv>${vi === 0 ? "<div id='reviseSlot'></div><div id='reviewSlot'></div>" : ""}`;
    }).join("");
    // 上面几次 await 期间可能又来了一次 showUnit:那时这一次的渲染作废
    if (seq !== unitSeq) return;
    setView(`<p><a class='link' id='kback'>← knowledge</a></p>
      <h2 style='border:0;padding:0 0 8px'>Unit #${esc(u.id)} · ${esc(LAYER_ZH[u.layer] || u.layer)}${layerHint(u)}</h2>
      <kv><b>author / created</b>account ${esc(u.author)} · height ${esc(u.created_height)}</kv>
      <kv><b>domain</b>${esc(domainName(u.domain))}</kv><kv><b>license</b>${esc(u.license)}</kv>
      <kv><b>状态</b>${lifecycleLabel(u.lifecycle) || "活跃"}</kv>${vers}
      <div id='exploreSlot'></div>`);
    const back = el("kback");
    if (back) back.addEventListener("click", () => { history.replaceState(null, "", location.pathname); showTab("knowledge"); });
    // latest version expanded; older versions' bodies load too (they are usually the same text)
    el("view").querySelectorAll(".bodyslot").forEach(sl => fillBody(sl, sl.dataset.hash));
    el("view").querySelectorAll("a[data-note]").forEach(a => a.addEventListener("click", async (e) => {
      e.preventDefault(); e.stopPropagation();
      const b = await fetchBody(a.dataset.note);
      if (!b) { a.textContent = "说明没有上传到正文仓库"; return; }
      if (!b.ok) { a.textContent = "说明与链上哈希不一致,已拒绝显示"; return; }
      a.replaceWith(Object.assign(document.createElement("span"), { className: "mdbody", innerHTML: renderMd(b.text) }));
    }));
    if (window.ZXMember) ZXMember.attachReview(u);
    if (window.ZXAuthor) ZXAuthor.attachUnit(u);
    if (window.ZXExplore) ZXExplore.attachExplore(u);
    el("view").querySelectorAll("a[data-unit]").forEach(a => a.addEventListener("click", () => showUnit(a.dataset.unit)));
  } catch (e) { setView(`<span class='err'>${esc(e.message)}</span>`); }
}

// 同一标签页里粘贴或修改单元链接(#unit/N)时也要跳转
window.addEventListener("hashchange", () => {
  const m = /^#unit\/(\d+)$/.exec(location.hash);
  if (m) showUnit(m[1]);
});

// Wire up the Connect button and auto-connect on load (default "/rpc" proxy).
document.getElementById("connectBtn").addEventListener("click", connect);
connect();

// 给别的视图用(地基视图要打开单元、读正文、拿领域名)。
// ⚠ 这些是**同一个页面**里的模块,共用一份实现 —— 不要在 foundation.js 里复制。
window.ZXApp = { showUnit, fetchBody, esc, mdInline, splitSections, DOMAIN_ZH, DOMAIN_BASE, loadDomains };
