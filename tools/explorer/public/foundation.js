// 「地基」视图:基础知识层(基础学科 · 物理/生物/数学)。
//
// 它不是「认知地图」的翻版,而是**换一种读法**:
//   认知地图回答"整张图长什么样";地基视图回答
//   **"这层知识是什么、它撑着谁、它可信吗"**。
//
// 四块:
//   1. 三维地形  —— 只渲染 foundation 层,镜头拉近到这一带(复用 map3d.js)
//   2. 分层定义  —— 面向普通读者:什么是基础学科层,它凭什么算地基
//   3. 依赖全景  —— 链上**已成立**的依赖(实线)+ 文档里**已推导、链上还没连上**的(虚线)
//   4. 出处证据  —— 每条知识站在什么文献上,证据强度如何(DOI/ISBN 可点)
//
// 数据来源:全部来自链上已有的引用与核验记录 + 词表里的推导矩阵。
// **不新增任何链上状态**,也不需要额外权限。
(function () {
  const el = (id) => document.getElementById(id);
  const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));

  const LAYER_NAME = { foundation: "基础", explanation: "解释", scenario: "场景", application: "应用" };
  // 基础学科的域(词表里的 4/5/6)。其它域是"领域知识"。
  const BASE_DOMAINS = { 4: "物理", 5: "生物", 6: "数学" };
  // 领域中文名:**用 app.js 载入的那一份**(`/ns/v1/domains.jsonld`,由 loadDomains 填)。
  // 自己再存一份的话,两边会不同步(词表加了新域,这里就认不出来)。
  const domainZh = (d) => {
    const zh = (window.ZXApp && window.ZXApp.DOMAIN_ZH) || {};
    return zh[String(d)] || BASE_DOMAINS[String(d)] || ("域 " + d);
  };

  // ---- 数据拼装(纯函数,可在 node 里测) ----------------------------------------------
  /** 只取基础层(基础学科的单元与各域自己的地基都在这一层)。 */
  function foundationNodes(nodes) {
    return (nodes || []).filter((n) => n.layer === "foundation");
  }
  /** 按"被多少单元直接或间接依据"排序 —— 撑住越多的越靠前。 */
  function byDownstream(nodes) {
    return (nodes || []).slice().sort((a, b) =>
      (Number(b.downstream || 0) - Number(a.downstream || 0)) ||
      (Number(a.id) - Number(b.id)));
  }
  /** 跨域的边(基础学科 → 领域,或反过来)—— 三维图上就是"从远处飞过来的弧"。 */
  function crossDomainEdges(nodes, edges) {
    const dom = new Map((nodes || []).map((n) => [String(n.id), String(n.domain)]));
    return (edges || []).filter((e) => {
      const a = dom.get(String(e.from)), b = dom.get(String(e.to));
      return a && b && a !== b;
    });
  }
  /** 某条推导关系在链上是否已经成立(有实线依据)。 */
  /** 标题对得上吗。
   *  推导表里的 target_title 是**短名**(「采样与温度」),
   *  链上单元的标题是**全名**(「采样与温度:从概率分布里选出下一个词元」)
   *  ⇒ 一头一尾对上就算:短名是全名的前缀。
   */
  function titleMatches(want, got) {
    if (!want || !got) return false;
    const w = String(want).trim(), g = String(got).trim();
    return w === g || g.startsWith(w) || w.startsWith(g);
  }

  /** 某条推导关系在链上是否已经成立(有实线依据)。
   *  判据:链上有个单元,**编号**或**标题**与这条推导的目标对得上,
   *  而且它有一条「依据」指向那个基础学科单元。
   *  ⚠ 编号对得上是最强的证据;标题对得上是兜底 —— 测试网与生产链的编号不一样,
   *  但单元是同一个。(推导表里的编号是生产链的。)
   */
  function relationSettled(rel, edges, nodes) {
    const wantId = String(rel.target);
    const wantTitle = String(rel.target_title || "");
    const byId = new Map((nodes || []).map((n) => [String(n.id), n]));
    const baseIds = new Set();
    for (const n of nodes || []) {
      // 基础学科那一端:按编号或标题认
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

  // ---- 出处与证据:从单元正文里抽出来 --------------------------------------------------
  // 「证据」节的表格:论断 | 出处 | 证据强度。渲染成可点的卡片。
  function parseEvidence(bodyText) {
    const rows = [];
    const lines = String(bodyText || "").split("\n");
    for (const l of lines) {
      if (!/^\s*\|/.test(l)) continue;
      const cells = l.trim().replace(/^\||\|$/g, "").split("|").map((c) => c.trim());
      if (cells.length < 3) continue;
      if (/^论断$/.test(cells[0])) continue;                 // 表头
      if (/^[:\- ]+$/.test(cells[0])) continue;              // 分隔行
      if (!cells[1]) continue;                               // 空行
      rows.push({ claim: cells[0], source: cells[1], strength: cells[2] });
    }
    return rows;
  }
  // 证据强度分组:把自由文本归到几个可比较的桶里(展示时按桶排序)。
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

  // ---- 主视图 --------------------------------------------------------------------------
  async function show() {
    setViewHTML("<span class='mut'>读取知识图…</span>");
    let data = null, derivation = null;
    try {
      // 领域中文名由 app.js 的 loadDomains() 异步载入(读词表 + 问链上哪些已激活)。
      // 等它一下,否则页面可能只显示"域 4"而不是"物理"。
      try {
        if (window.ZXApp && window.ZXApp.loadDomains && window.ZXApp.DOMAIN_ZH
            && !Object.keys(window.ZXApp.DOMAIN_ZH).length) {
          await window.ZXApp.loadDomains();
        }
      } catch (_) { /* 取不到就只显示编号 */ }
      const [d, der] = await Promise.all([
        fetch("/map").then((r) => r.json()),
        fetch("/ns/v1/derivation.json").then((r) => (r.ok ? r.json() : null)).catch(() => null),
      ]);
      data = d; derivation = der;
    } catch (e) {
      setViewHTML(`<span class='err'>读取失败:${esc(e.message)}</span>`);
      return;
    }
    const nodes = data.nodes || [], edges = data.edges || [];
    const found = foundationNodes(nodes);
    const cross = crossDomainEdges(nodes, edges);

    // ① 顶部:这一层是什么
    const baseUnits = found.filter((n) => BASE_DOMAINS[String(n.domain)]);
    const fieldUnits = found.filter((n) => !BASE_DOMAINS[String(n.domain)]);
    const verified = found.filter((n) => Number(n.passes || 0) > 0);
    const withEvidence = found.filter((n) => Number(n.passes || 0) > 0 && n.effective >= 0.3);

    const header = `
      <h2 style='border:0;padding:0 0 8px'>地基 · 基础知识层</h2>
      <p class='mut'>这一层是整个体系的<b>终极地基</b>。
      链上的判据是可检查的:<b>「基础」= 依据为空</b>(不建立在别的单元之上)。
      它分两块:<b>基础学科</b>(物理 · 生物 · 数学,是所有领域的共同地基)
      与<b>各领域自己的地基</b>(大模型应用 · 健身 · 教育内部的原理)。</p>
      <div class='grid'>
        ${card("基础层单元", found.length)}
        ${card("其中基础学科", baseUnits.length + " 个(物理 " + baseUnits.filter((n) => n.domain === "4").length
             + " · 生物 " + baseUnits.filter((n) => n.domain === "5").length
             + " · 数学 " + baseUnits.filter((n) => n.domain === "6").length + ")")}
        ${card("有人核验过", verified.length + " / " + found.length)}
        ${card("跨域连接", cross.length + " 条")}
      </div>
      ${!verified.length ? `<p class='mut'>这一层<b>还没有人核验过</b> —— 三维图上它们就是一片矮丘。
      地基没立住,上面的一律抬不起来(有效可信度取所依据单元的最小值)。</p>` : ""}`;

    // ② 分层定义表
    const layers = `
      <h3 class='md'>三层是怎么搭的</h3>
      <table>
        <tr><th>层</th><th>写什么</th><th>依赖</th></tr>
        <tr><td><b>基础学科</b><br><span class='mut'>域 4 物理 · 5 生物 · 6 数学</span></td>
            <td>一门学科的通用原理:力矩怎么定义、肌肉怎么产生力、概率与频率差在哪</td>
            <td><b>依据为空</b> —— 终极地基,不向下引用</td></tr>
        <tr><td><b>领域知识</b><br><span class='mut'>域 1 大模型 · 2 健身 · 3 教育</span></td>
            <td>某个领域里的原理、机制、情境</td>
            <td>依据基础学科,或本域的基础单元</td></tr>
        <tr><td><b>应用</b></td>
            <td>某件事的具体做法:某个动作怎么练、某类问题怎么解</td>
            <td>依据上面两层</td></tr>
      </table>
      <p class='mut'>层不是发布者填的一个字段就能定的 —— 它由<b>引用方向</b>表达:
      一个单元的依据为空,它就是地基。这条判据在链上可查
      (<code>/unit/{id}</code> 的 <code>cites</code> 里有没有 <code>basis</code>)。</p>`;

    // ③ 依赖全景
    const rels = (derivation && derivation.relations) || [];
    const settled = rels.filter((r) => relationSettled(r, edges, nodes));
    const planned = rels.filter((r) => !relationSettled(r, edges, nodes));
    const relRows = (list, plannedFlag) => list.map((r) => {
      // 基础学科单元在链上的 id 与文档里的文件名不是一回事(链上还没有它们,
      // 激活后才会有)。⇒ 先按链上 id 找,找不到就按**文档文件名**找。
      const f = found.find((n) => String(n.id) === String(r.foundation)) ||
        found.find((n) => String(n.foundation || "") === String(r.foundation));
      const target = nodes.find((n) => Number(n.id) === Number(r.target));
      return `<tr>
        <td>${f
          ? `<a class='link' data-unit='${esc(f.id)}'>#${esc(f.id)}</a> <span class='mut'>${esc(f.title || "")}</span>`
          : esc(r.title || r.foundation)}</td>
        <td>${esc(domainZh(r.domain))}</td>
        <td>${target ? `<a class='link' data-unit='${esc(target.id)}'>#${esc(target.id)}</a>` : "#" + esc(r.target)} <span class='mut'>${esc(r.target_title)}</span></td>
        <td class='mut'>${esc(r.why)}</td>
        <td>${plannedFlag ? "<span class='mut'>待建</span>" : "<span class='ok'>已建立</span>"}</td>
      </tr>`;
    }).join("");

    const deps = `
      <h3 class='md'>它撑着谁</h3>
      <p class='mut'>链上的依赖按<b>「被多少单元直接或间接依据」</b>排序 ——
      撑住越多的越靠前。一条知识的有效可信度不会超过它所依据的单元
      (取最小值),所以<b>地基没立住,上面的一律抬不起来</b>。</p>
      <table>
        <tr><th>单元</th><th>领域</th><th>有效可信度</th><th>核验通过</th><th>下游单元</th><th>状态</th></tr>
        ${byDownstream(found).map((n) => {
          const eff = Number(n.effective || 0);
          const bar = credBarLocal(eff);
          const warn = Number(n.passes || 0) === 0 && Number(n.downstream || 0) > 0
            ? "<span class='err' title='没人核验过,但有单元依据它'>⚠ 没人核验</span>" : "";
          return `<tr>
            <td><a class='link' data-unit='${esc(n.id)}'>#${esc(n.id)}</a> <span class='mut'>${esc(n.title || "")}</span></td>
            <td>${esc(domainZh(n.domain))}</td>
            <td>${bar} <span class='mut'>${eff.toFixed(2)}</span></td>
            <td>${esc(n.passes || 0)}</td>
            <td>${n.downstream || 0}</td>
            <td>${warn || "<span class='ok'>已确立</span>"}</td>
          </tr>`;
        }).join("")}
      </table>`;

    const plannedBlock = `
      <h3 class='md'>文档里已经推导出、链上还没连上的连接</h3>
      <p class='mut'>基础学科与领域层之间的连接,在<b>文档层</b>已经倒推出来了
      (见各域 README 的「支撑谁」表与 RUNBOOK 的附录),
      但<b>链上的跨域依据还是 0 条</b> —— 下面这些是<b>计划中</b>的连接。
      等给对应单元补上「依据」,它们就会变成实线。</p>
      ${planned.length ? `<table>
        <tr><th>基础学科单元</th><th>学科</th><th>要用它的上层单元</th><th>缺了会怎样</th><th>状态</th></tr>
        ${relRows(planned, true)}</table>` : "<p class='mut'>(没有待建的连接)</p>"}
      ${settled.length ? `<p class='mut'>已建立 ${settled.length} 条。</p>
      <table><tr><th>基础学科单元</th><th>学科</th><th>上层单元</th><th>缺了会怎样</th><th>状态</th></tr>
      ${relRows(settled, false)}</table>` : ""}`;

    // ④ 三维地形(只渲染 foundation 层)
    const mapBlock = `
      <h3 class='md'>立体图 · 只看这一层</h3>
      <p class='mut'>山高 = 有效可信度 × 重要度;山体宽窄 = 有多少单元直接或间接依据它;
      弧线 = 引用。<b>又宽又矮的丘</b>就是"撑住很多却还没人核验"的地基 ——
      三维比表格直观。</p>
      <div class='mapBar'>
        <span class='mapSeg' role='group' aria-label='视图'>
          <button id='fd2d' aria-pressed='true'>平面</button><button id='fd3d' aria-pressed='false'>立体</button>
        </span>
        <span id='fd3dCtl' style='display:none'>
          <button id='fdReset'>重置视角</button> <button id='fdSpin'>暂停旋转</button>
          <span class='mut'>拖动旋转 · 滚轮缩放 · 点一个点看详情</span>
        </span>
      </div>
      <div id='fdMapHost' style='position:relative;margin-top:8px;border:1px solid var(--line);border-radius:6px;background:var(--bg);overflow:hidden'>
        <div id='fdMapTip' role='tooltip' style='display:none;position:absolute;z-index:2;max-width:320px;pointer-events:none;
          background:var(--panel);border:1px solid var(--line);border-radius:6px;padding:8px 10px;font-size:12px;line-height:1.6'></div>
      </div>
      <div id='fdMapPick' class='mut'></div>
      <details style='margin-top:12px'><summary class='mut'>表格视图</summary>${foundationTable(found)}</details>`;

    // ⑤ 出处与证据(基础学科的单元)
    const evidence = `
      <h3 class='md'>凭什么可信 · 出处与证据强度</h3>
      <p class='mut'>基础学科层的每条论断都要有一手出处 ——
      "教材里都这么写"不是可接受的出处。出处可点开(DOI 走 doi.org,ISBN 走 WorldCat)。</p>
      <div id='fdEvidence'>${baseUnits.map((n) => `
        <div style='margin:10px 0'>
          <b><a class='link' data-unit='${esc(n.id)}'>#${esc(n.id)}</a> ${esc(n.title || "")}</b>
          <span class='mut'> · ${esc(domainZh(n.domain))} · ${esc(n.passes || 0)} 位核验通过</span>
          <div data-ev='${esc(n.id)}'><span class='mut'>读取出处…</span></div>
        </div>`).join("")}</div>`;

    setViewHTML(`${header}${layers}${mapBlock}${deps}${plannedBlock}${evidence}`);

    // 交互
    el("view").querySelectorAll("a[data-unit]").forEach((a) =>
      a.addEventListener("click", () => window.ZXApp && window.ZXApp.showUnit(a.dataset.unit)));
    wireFoundationMap(data, found, domainZh);
    loadEvidence(baseUnits);
  }

  // ---- 三维地形:只渲染 foundation 层 ---------------------------------------------------
  function wireFoundationMap(data, found, domainZh) {
    const host = el("fdMapHost");
    if (!host || !window.ZXMap) return;
    // 过滤:只要 foundation 层,边也只留两端都在里面的。
    // map3d.js 只读 data.nodes / data.edges ⇒ 传一份副本即可,**它一行都不用改**。
    const ids = new Set(found.map((n) => String(n.id)));
    const sub = {
      ...data,
      nodes: found.map((n) => ({ ...n })),
      edges: (data.edges || []).filter((e) => ids.has(String(e.from)) && ids.has(String(e.to))),
    };
    let mode = "2d", ctl = null, gen = 0;
    const render = async () => {
      const my = ++gen;
      if (ctl) { ctl.stop(); ctl = null; }
      el("fd2d").setAttribute("aria-pressed", String(mode === "2d"));
      el("fd3d").setAttribute("aria-pressed", String(mode === "3d"));
      el("fd3dCtl").style.display = mode === "3d" ? "" : "none";
      const onPick = (n) => {
        const box = el("fdMapPick");
        const cites = n.cites.map((e) => `#${esc(e.to)}(${esc(e.kind)})`).join("、") || "—";
        const cited = n.cited_by.map((e) => `#${esc(e.from)}`).join("、") || "—";
        box.innerHTML = `<div style='margin-top:10px;border-top:1px solid var(--line);padding-top:8px'>
          <b>#${esc(n.id)} ${esc(n.title || "")}</b> · ${esc(domainZh(n.domain))}
          · 有效可信度 ${esc(n.effective)} · ${n.passes} 位核验通过
          <br>它引用:${cites}<br>引用它的:${cited}
          <br><a class='link' data-unit='${esc(n.id)}'>打开这个单元 →</a></div>`;
        const a = box.querySelector("a[data-unit]");
        if (a) a.addEventListener("click", () => window.ZXApp && window.ZXApp.showUnit(a.dataset.unit));
      };
      if (mode === "3d") {
        ctl = await window.ZXMap.mount3d(host, sub, onPick);
      } else {
        window.ZXMap.draw(host, sub, onPick);
      }
      if (my !== gen) return;      // 快速来回切时,旧的那次作废
    };
    el("fd2d").addEventListener("click", () => { mode = "2d"; render(); });
    el("fd3d").addEventListener("click", () => { mode = "3d"; render(); });
    el("fdReset").addEventListener("click", () => ctl && ctl.reset());
    el("fdSpin").addEventListener("click", () => {
      if (!ctl) return;
      const now = ctl.toggleAuto();
      el("fdSpin").textContent = now ? "暂停旋转" : "继续旋转";
    });
    render();
  }

  // ---- 出处卡片:按需取正文(链上只有哈希) -----------------------------------------------
  async function loadEvidence(units) {
    const slot = el("fdEvidence");
    if (!slot || !units.length) return;
    for (const n of units) {
      const holder = slot.querySelector(`[data-ev='${n.id}']`);
      if (!holder) continue;
      try {
        const b = await window.ZXApp.fetchBody(n.body_hash);
        if (!b || !b.ok) { holder.innerHTML = "<span class='mut'>正文未上传,看不到出处</span>"; continue; }
        const rows = parseEvidence(window.ZXMd.section(b.text, "证据"));
        holder.innerHTML = rows.length ? evidenceCards(rows) : "<span class='mut'>这个单元的正文里没有「证据」节</span>";
      } catch (_) {
        holder.innerHTML = "<span class='mut'>读正文失败</span>";
      }
    }
  }
  function evidenceCards(rows) {
    const buckets = new Map();
    for (const r of rows) {
      const b = strengthBucket(r.strength);
      if (!buckets.has(b.key)) buckets.set(b.key, { label: b.label, rows: [] });
      buckets.get(b.key).rows.push(r);
    }
    const order = STRENGTH_ORDER.map((b) => b.key).filter((k) => buckets.has(k));
    return order.map((k) => {
      const g = buckets.get(k);
      return `<div style='margin:8px 0'>
        <b class='mut'>${esc(g.label)}</b>
        <table>${g.rows.map((r) => `<tr>
          <td>${esc(r.claim)}</td>
          <td>${window.ZXMd.mdInline(r.source)}</td>
          <td class='mut'>${esc(r.strength)}</td>
        </tr>`).join("")}</table>
      </div>`;
    }).join("");
  }
  function foundationTable(found) {
    return `<table><tr><th>单元</th><th>领域</th><th>有效可信度</th><th>核验通过</th><th>下游</th></tr>
      ${byDownstream(found).map((n) => `<tr>
        <td>#${esc(n.id)} ${esc(n.title || "")}</td>
        <td>${esc(BASE_DOMAINS[String(n.domain)] || n.domain)}</td>
        <td>${esc(n.effective)}</td>
        <td>${esc(n.passes || 0)}</td>
        <td>${esc(n.downstream || 0)}</td></tr>`).join("")}</table>`;
  }

  // ---- 小的工具(不依赖 app.js 的私有函数) -----------------------------------------------
  function card(k, v) { return `<div class='card'><div class='k'>${esc(k)}</div><div class='v'>${esc(v)}</div></div>`; }
  function setViewHTML(html) { el("view").innerHTML = "<div class='body'>" + html + "</div>"; }
  function credBarLocal(bps) {
    const v = Math.max(0, Math.min(1, Number(bps) || 0));
    const stops = [[0.15, "#184f95"], [0.3, "#256abf"], [0.5, "#3987e5"], [0.7, "#6da7ec"], [Infinity, "#9ec5f4"]];
    const color = stops.find(([t]) => v < t)[1];
    return `<span style='display:inline-block;width:56px;height:8px;border-radius:4px;background:${color}'></span>`;
  }

  window.ZXFoundation = { show, foundationNodes, byDownstream, crossDomainEdges, relationSettled, parseEvidence, strengthBucket };
})();
