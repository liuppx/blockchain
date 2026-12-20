"use strict";
// 成员功能:用夜莺钱包核验知识单元、邀请新成员、写作与修订。
//
// 密钥在钱包里,网页不持有私钥:网页只把"意图"(谁、第几条、做什么)交给钱包,
// 钱包自己编码、在弹窗里显示可读摘要、确认后签名。接口见
// yeying-community/wallet 的 docs/protocols/知行图协议.md。
//
// 浏览器本地存密钥的那种做法已经下线。此前在浏览器里生成过身份的成员,
// 页面会提示把密钥移进钱包(钱包「账户管理 → 导入钱包」里网络选「知行图」,用助记词或
// 密钥文件导入,导入后就是同一个链上账户)。
(function () {
  const U = window.ZXUtil;   // 十六进制、写入令牌、旧密钥清理;网页里没有私钥代码
  let session = null; // { pubkey, account, wallet }
  let lastUnit = null;   // 当前打开的单元:恢复登录后用它重画核验面板
  let restoring = null;  // 正在进行的恢复登录(避免初始化与钱包宣告两处同时请求)

  // ---- 身份 -----------------------------------------------------------------
  // 成员目录里有 joined_height / inviter / established;算"什么时候满见习期"要用。
  let memberById = new Map();
  async function loadMembers() {
    const ms = (await j("/members?limit=500")).items || [];
    memberById = new Map(ms.map((m) => [String(m.id), m]));
    return memberById;
  }

  async function findAccount(pubkey) {
    const ms = await loadMembers();
    for (const m of ms.values()) {
      try {
        const a = await j("/account/" + m.id);
        if (a.pubkey === pubkey) return { id: m.id, established: m.established, nonce: a.nonce };
      } catch (_) { /* 跳过 */ }
    }
    return null;
  }

  // 我的见习期还差多少(块 + 天)。链上判定是
  // joined_height + probation_blocks <= 高度(node/src/knowledge.rs 的 is_established)。
  async function myProbationLeft(id) {
    try {
      const m = memberById.get(String(id));
      if (!m) return null;
      const h = await j("/height");
      const info = await j("/info?format=json").catch(() => null);
      const prob = Number((info && info.probation_blocks) || 0);
      return ZXUtil.probationLeft(m, Number(h && h.height), prob);
    } catch (_) {
      return null;
    }
  }

  function status() {
    refreshWalletUi();
    const s = el("idStatus");
    if (!s) return;
    if (session) s.textContent = session.account ? `账户 ${session.account.id} · 已连接钱包` : "已连接钱包 · 尚未成为成员";
    else s.textContent = "未连接钱包";
  }

  // ---- 夜莺钱包 -----------------------------------------------------------------
  let walletProvider = null;
  window.addEventListener("eip6963:announceProvider", (e) => {
    const d = e.detail || {};
    if (d.info && d.info.rdns === "io.github.yeying" && d.provider) {
      const first = !walletProvider;
      walletProvider = d.provider;
      if (first) {
        // 钱包插件通常比本脚本晚注入(实测晚约 20ms):检测到时补上顶栏按钮,并尝试恢复登录
        refreshWalletUi();
        if (!session) restoreSession().catch(() => {});
      }
    }
  });
  window.dispatchEvent(new Event("eip6963:requestProvider"));

  function findWallet() {
    // 钱包插件可能比页面脚本晚注入:每次需要时再请求一次(EIP-6963 的回应是同步派发的)
    if (!walletProvider) window.dispatchEvent(new Event("eip6963:requestProvider"));
    if (walletProvider) return walletProvider;
    const eth = window.ethereum;
    if (eth && eth.isYeYing) return eth;
    if (eth && Array.isArray(eth.providers)) return eth.providers.find((p) => p.isYeYing) || null;
    return null;
  }

  // 钱包报错 → 给成员看的说明。旧版钱包不认识 zhixing_* 方法,会把它当成 EVM 请求转发出去而失败。
  function walletError(e) {
    const code = e && e.code;
    const m = String((e && e.message) || e || "");
    if (code === 4001 || /rejected/i.test(m)) return new Error("你在钱包里取消了");
    if (code === 4900 || /知行图(密钥|账户)/.test(m)) {
      return new Error("钱包里还没有知行图账户:打开夜莺钱包「账户管理 → 导入钱包」,网络选「知行图」,用助记词或密钥文件导入,再回来登录");
    }
    if (code === 4100) return new Error("这个网站还没有连接你的知行图密钥,请重新用钱包登录");
    if (/ZHIXING_/.test(m)) return new Error("钱包拒绝了这条操作:" + m.replace(/^.*ZHIXING_[A-Z_]+:?\\s*/, ""));
    return new Error("你的夜莺钱包还不支持知行图(或出错了:" + m.slice(0, 80) + ")。请把钱包升级到最新版本");
  }

  async function loginWithWallet(onProgress = () => {}) {
    const provider = findWallet();
    if (!provider) throw new Error("没有检测到夜莺钱包。请先安装钱包插件并刷新页面");
    onProgress("请在钱包里确认连接知行图…");
    let accounts;
    try {
      accounts = await provider.request({ method: "zhixing_requestAccounts" });
    } catch (e) {
      throw walletError(e);
    }
    const pubkey = String((accounts || [])[0] || "").toLowerCase();
    if (!/^[0-9a-f]{64}$/.test(pubkey)) throw walletError(new Error("钱包返回的不是知行图公钥"));
    onProgress("查找成员账户…");
    session = { wallet: provider, pubkey, account: await findAccount(pubkey) };
    status();
    return session;
  }

  /**
   * 恢复登录:页面重新加载后,钱包里这个站点还授权着(而且知行图账户还在),就不该要求重新登录。
   * 用 zhixing_accounts:它不弹窗、不需要解锁,已授权就返回公钥,没授权就返回空数组。
   */
  function restoreSession() {
    if (session) return Promise.resolve(true);
    if (!restoring) restoring = doRestoreSession().finally(() => { restoring = null; });
    return restoring;
  }
  async function doRestoreSession() {
    const provider = findWallet();
    if (!provider) return false;
    let accounts;
    try {
      accounts = await provider.request({ method: "zhixing_accounts" });
    } catch (_) {
      return false; // 旧版钱包不认识这个方法:让人点登录按钮即可
    }
    const pubkey = String((accounts || [])[0] || "").toLowerCase();
    if (!/^[0-9a-f]{64}$/.test(pubkey)) return false;
    session = { wallet: provider, pubkey, account: await findAccount(pubkey) };
    status();
    // 正开着单元页时,把核验面板重画成"已登录"的样子(不抢走用户正在看的页面)
    if (lastUnit) { try { await attachReview(lastUnit); } catch (_) { /* 面板重画失败不影响登录 */ } }
    return true;
  }

  /** 用当前身份签一条操作,返回可提交给节点的字节。 */
  async function signAction(actor, action, nonce) {    let out;
    try {
      out = await session.wallet.request({
        method: "zhixing_signKnowledgeOp",
        params: [{ actor: String(actor), nonce: String(nonce), action }],
      });
    } catch (e) {
      throw walletError(e);
    }
    if (!out || out.address !== session.pubkey) throw new Error("钱包里的知行图密钥已更换,请重新用钱包登录");
    return U.hexToBytes(out.signed);
  }

  function walletButton(id) {
    return findWallet()
      ? `<p><button id='${id}'>用夜莺钱包登录</button> <span class='ok'>✓ 已检测到夜莺钱包</span>
         <span class='mut'>知行图密钥由钱包保管,每次签名都在钱包里确认</span></p>`
      : `<p class='mut'>✗ 没有检测到夜莺钱包。安装<a class='link' href='https://wallet.yeying.pub/' target='_blank' rel='noopener'>钱包插件</a>
         并确认它在本站已启用,然后刷新页面,这里会出现「用夜莺钱包登录」。</p>`;
  }

  // 顶栏的「钱包登录」:检测到钱包、且还没登录时显示
  function refreshWalletUi() {
    const b = el("idWalletTop");
    if (!b) return;
    b.style.display = findWallet() && !session ? "" : "none";
  }

  // ---- 提交 -----------------------------------------------------------------
  const REJECT = {
    401: "写入令牌不对或没有填写(在「我的身份」里设置)",
    409: "这条操作已经提交过,或序号已过期;请刷新后重试",
    429: "提交太频繁,请稍后再试",
  };

  // 节点拒绝原因(lib.rs ChainError 的英文消息)→ 给成员看的说明
  const REASONS = [
    [/invited too recently/, "你最近已经邀请过一人;每位成员每天最多邀请一人,请明天再试"],
    [/still in probation/, "你还在见习期,暂时不能邀请新成员"],
    [/already used by an account/, "这个公钥已经是测试网的账户了,不需要再邀请"],
    [/cannot verify it/, "这一版由你发布,不能由你自己核验"],
    [/is not a member/, "你的账户还不是测试网成员"],
    [/does not exist|has no version/, "这个单元或版本不存在(可能刚被修订,请刷新页面)"],
    [/invalid signature/, "签名无效:钱包里的公钥与账户不一致"],
    [/nonce/i, "序号已过期(可能在别处刚提交过一条),请刷新后重试"],
  ];
  function reason(text) {
    let m = text;
    try { m = JSON.parse(text).error || text; } catch (_) { /* 非 JSON */ }
    for (const [re, zh] of REASONS) if (re.test(m)) return zh;
    return m.trim();
  }

  /** 把正文 / 说明按哈希存进正文仓库(内容寻址:文件名就是 sha256)。 */
  async function uploadBody(bytes, hash) {
    const token = U.token();
    if (!token) throw new Error("还没有填写写入令牌(在「我的身份」里设置)");
    const r = await fetch("/bodies/" + hash, {
      method: "PUT", body: bytes,
      headers: { "Authorization": "Bearer " + token, "Content-Type": "text/markdown; charset=utf-8" },
    });
    if (r.status === 401) throw new Error("写入令牌不对");
    if (r.status === 413) throw new Error("说明太长(上限 64 KiB)");
    if (!r.ok) throw new Error(`上传失败(HTTP ${r.status}):${(await r.text()).trim()}`);
  }

  async function submit(action) {
    if (!session || !session.account) throw new Error("请先用夜莺钱包登录;且该身份必须已是测试网成员");
    const token = U.token();
    if (!token) throw new Error("还没有填写写入令牌(在「我的身份」里设置,由组织者私下提供)");
    const nonce = (await j("/account/" + session.account.id)).nonce;
    const op = await signAction(Number(session.account.id), action, Number(nonce));
    const r = await fetch(RPC + "/knowledge", {
      method: "POST",
      headers: { "Authorization": "Bearer " + token, "Content-Type": "application/octet-stream", "Accept": "application/json" },
      body: op,
    });
    const text = await r.text();
    if (!r.ok) throw new Error(REJECT[r.status] || `节点拒绝:${reason(text)}`);
    return Number(nonce);
  }

  async function waitNonce(after, timeoutMs = 20000) {
    const t0 = Date.now();
    while (Date.now() - t0 < timeoutMs) {
      const a = await j("/account/" + session.account.id);
      if (Number(a.nonce) > after) return true;
      await new Promise((ok) => setTimeout(ok, 1000));
    }
    return false;
  }

  // ---- 「我的身份」页 ----------------------------------------------------------
  function msg(id, text, cls = "mut") { const m = el(id); if (m) { m.className = cls; m.textContent = text; } }

  // 页面重画的次序:showIdentity 里有 await(要算见习期还差多久),两次调用可能交错,
  // 后一次 setView 会把前一次的 DOM 换掉 ⇒ 之后取的 el("idLock") 可能是 null。
  // 用一个递增的序号:只有最后一次调用的结果才允许渲染与挂监听。
  let identitySeq = 0;

  async function showIdentity() {
    const mine = ++identitySeq;
    const useWallet = (id, msgId) => {
      if (!el(id)) return;
      el(id).addEventListener("click", async () => {
        try { await loginWithWallet((t) => msg(msgId, t)); showIdentity(); }
        catch (e) { msg(msgId, (e && e.code === 4001) ? "你在钱包里取消了" : e.message, "err"); }
      });
    };

    if (!session) {
      setView(`<h2 style='border:0;padding:0 0 8px'>我的身份</h2>
        <p>你的身份是一把密钥,由<b>夜莺钱包</b>保管。组织者和其他任何人都拿不到它。</p>
        ${walletButton("idWallet")}<p><span id='idWMsg'></span></p>
        <h3 class='md'>写入令牌</h3>
        <p class='mut'>提交核验需要一个写入令牌,由组织者私下提供。它只用于防止刷写入,不代表你的身份(身份由钱包的签名证明)。</p>
        <p><input id='idTok' type='password' size='40' placeholder='${U.token() ? "已保存(输入新值可替换)" : "粘贴写入令牌"}'> <button id='idTokSave'>保存</button> <span id='idTokMsg'></span></p>`);
      useWallet("idWallet", "idWMsg");
      el("idTokSave").addEventListener("click", () => { U.setToken(el("idTok").value); el("idTok").value = ""; msg("idTokMsg", "已保存", "ok"); });
      return;
    }

    const acct = session.account;
    // 见习期还差多久:算得到就说出来,别让人猜("我的核验为什么不算数")
    const left = acct ? await myProbationLeft(acct.id) : null;
    // 上面这一 await 期间可能又来了一次 showIdentity:那时这一次的渲染就作废了
    // (否则两次 setView 交错,后一次会把前一次的 DOM 换掉,监听器挂到已脱离文档的节点上)。
    if (mine !== identitySeq) return;
    const leftText = left === null ? "" : ZXUtil.probationText(left);
    setView(`<h2 style='border:0;padding:0 0 8px'>我的身份</h2>
      <kv><b>公钥</b><span class='mono'>${esc(session.pubkey)}</span></kv>
      <kv><b>密钥</b><span>由夜莺钱包保管 <span class='mut'>(每次签名都在钱包里确认;本机不保存任何密钥)</span></span></kv>
      <kv><b>状态</b><span id='idState'>${acct ? `账户 ${esc(acct.id)} · ${acct.established ? "已过见习期" : "见习期中(核验照常记录,但暂不计入可信度)"}${leftText ? " · " + esc(leftText) : ""}` : "这个公钥还不是测试网成员:把它发给邀请你的成员"}</span></kv>
      ${acct ? "" : `<p><button id='idCopyPk'>复制公钥</button> <span id='idCopyMsg' class='mut'>发给邀请你的成员;对方邀请后,刷新本页就能看到你的账户号</span></p>`}
      ${acct ? "<div id='idEcon'><p class='mut'>正在读取你的核验任务与积分…</p></div>" : ""}
      <p><button id='idLock'>退出</button></p>
      <h3 class='md'>写入令牌</h3>
      <p class='mut'>提交核验需要一个写入令牌,由组织者私下提供。它只用于防止刷写入,不代表你的身份。</p>
      <p><input id='idTok' type='password' size='40' placeholder='${U.token() ? "已保存(输入新值可替换)" : "粘贴写入令牌"}'> <button id='idTokSave'>保存</button> <span id='idTokMsg'></span></p>
      ${acct && acct.established ? `<h3 class='md'>邀请新成员</h3>
        <p class='mut'>新成员在夜莺钱包「账户管理 → 创建钱包 → 知行图钱包」里创建账户,用钱包登录本站后点「复制公钥」发给你。新成员有见习期;每位成员每天最多邀请一人。</p>
        <p><input id='invPk' size='70' placeholder='新成员的公钥(64 位十六进制)'> <button id='invGo'>邀请</button> <span id='invMsg'></span></p>` : ""}`);
    // 这些监听器挂在刚渲染出来的节点上:元素可能已被另一次渲染换掉,
    // 所以都要判空(否则页面会抛 "Cannot set properties of null")。
    const on = (id, ev, fn) => { const n = el(id); if (n) n.addEventListener(ev, fn); };
    on("idLock", "click", () => { session = null; status(); showIdentity(); });
    if (acct) renderEconomy(acct.id).catch(() => { if (el("idEcon")) el("idEcon").innerHTML = ""; });
    if (el("idCopyPk")) el("idCopyPk").addEventListener("click", async () => {
      try { await navigator.clipboard.writeText(session.pubkey); msg("idCopyMsg", "已复制。发给邀请你的成员;对方邀请后,刷新本页", "ok"); }
      catch (_) { msg("idCopyMsg", "复制失败,请手动选中上面的公钥复制", "err"); }
    });
    on("idTokSave", "click", () => { const n = el("idTok"); if (!n) return; U.setToken(n.value); n.value = ""; msg("idTokMsg", "已保存", "ok"); });
    if (el("invGo")) el("invGo").addEventListener("click", async () => {
      const pk = el("invPk").value.trim().toLowerCase();
      if (!/^[0-9a-f]{64}$/.test(pk)) return msg("invMsg", "公钥应为 64 位十六进制", "err");
      if (!confirm(`邀请这个公钥加入测试网?\n${pk}\n你将成为他的邀请人。`)) return;
      try {
        msg("invMsg", "签名并提交中…");
        const n = await submit({ type: "invite", pubkey: pk });
        msg("invMsg", (await waitNonce(n)) ? "已入块。请告诉新成员刷新页面,就能看到自己的账户号" : "已提交,等待入块(稍后在成员列表查看)", "ok");
      } catch (e) { msg("invMsg", e.message, "err"); }
    });
  }

  /**
   * 知识经济面板:待我核验(协议指派)、我的积分与锁定。
   * 积分只记在链上状态里——测试网阶段不发币。µ 单位按 10^6 折算成"分"显示。
   */
  async function renderEconomy(me) {
    const box = el("idEcon");
    if (!box) return;
    // 区分"未激活"与"读不到":旧版本节点对未知路径回 200 "ok"(不是 JSON)或 404,那是未激活;
    // 网络不通、节点 5xx 是读不到——这时不能说"尚未激活",也不能把提示当任务列出来。
    const readEcon = async () => {
      let r;
      try { r = await fetch("/rpc/economy", { headers: { Accept: "application/json" } }); }
      catch (_) { return { unreachable: true }; }
      if (r.status === 404) return { active: false };
      if (!r.ok) return { unreachable: true };
      try { return await r.json(); } catch (_) { return { active: false }; }
    };
    const [econ, pend] = await Promise.all([
      readEcon(),
      fetch("/assign?member=" + encodeURIComponent(me)).then((r) => r.ok ? r.json() : null).catch(() => null),
    ]);
    if (econ.unreachable || !pend) {
      box.innerHTML = "<h3 class='md'>核验任务与积分</h3><p class='err'>暂时读不到链上的经济状态(节点可能在重启或不可达),稍后刷新。</p>";
      return;
    }
    const active = !!(econ && econ.active);
    const pts = (v) => (Number(v || 0) / 1e6).toLocaleString("zh-CN", { maximumFractionDigits: 2 });
    const mine = active && econ.locks ? econ.locks.find((x) => String(x.account) === String(me)) : null;
    const score = active && econ.review_scores ? econ.review_scores.find((x) => String(x.account) === String(me)) : null;
    const items = (pend && pend.items) || [];
    const todo = items.length
      ? `<ul>${items.map((a) => `<li><a class='link' data-unit='${esc(a.unit)}'>单元 #${esc(a.unit)} v${esc(a.version)}</a>` +
          `${a.source === "chain" ? "" : " <span class='mut'>(提示)</span>"}</li>`).join("")}</ul>`
      : "<p class='mut'>目前没有指派给你、且还没核验的版本。</p>";
    const head = active
      ? `<p class='mut'>知识经济已于高度 ${esc(econ.activation_height)} 激活:版本由协议指派核验人,只有被指派者的结论计入确立;` +
        "促成确立的核验人各得 1 分,每天结算一次,积分锁定 180 天后释放。<b>测试网只记积分,不发币。</b></p>"
      : "<p class='mut'>知识经济尚未激活。下面的「待我核验」由浏览器按区块哈希算出,只是提示。</p>";
    box.innerHTML = `<h3 class='md'>核验任务与积分</h3>${head}
      <h4>待我核验(${items.length})</h4>${todo}
      ${active ? `<kv><b>本期得分</b><span>${score ? esc(score.points) : 0} 分 <span class='mut'>(结算后清零,转成积分)</span></span></kv>
        <kv><b>累计积分</b><span>${mine ? pts(mine.earned) : 0}</span></kv>
        <kv><b>锁定中</b><span>${mine ? pts(mine.locked) : 0}${mine && Number(mine.locked) > 0 ? ` <span class='mut'>(高度 ${esc(mine.release_height)} 释放)</span>` : ""}</span></kv>
        <kv><b>已释放</b><span>${mine ? pts(mine.released) : 0}</span></kv>
        <p class='mut'>全网:已结算 ${esc(econ.period.settled)} 期,累计增发 ${pts(econ.period.issued)},国库 ${pts(econ.period.treasury)}。</p>` : ""}`;
    box.querySelectorAll("a[data-unit]").forEach((a) => a.addEventListener("click", () => showUnit(a.dataset.unit)));
  }

  function checklistFrom(text) {
    const m = /^##\s*核验要点[^\n]*\n([\s\S]*?)(?=^##\s|$(?![\s\S]))/m.exec(text || "");
    if (!m) return [];
    // **只取顶层条目**(缩进的子项不算)。
    // ⚠ 基础学科的单元里有"第 3 条下面挂着三条缩进的出处清单"这种写法
    //   (base-energy-stores 的第 3 条),之前 `^\s*` 把子项也数进来
    //   ⇒ 核验人看到 10 个勾选框,其中三个是文献标题,不是要点。
    //   判据:行首**没有空白**才是顶层条目。
    return m[1].split("\n")
      .map((l) => /^(\d+\.|[-*])\s+(.*)$/.exec(l))
      .filter(Boolean)
      .map((x) => x[2]);
  }

  async function attachReview(u) {
    const slot = el("reviewSlot");
    if (!slot) return;
    lastUnit = u;
    const v = u.versions[u.versions.length - 1];
    const vn = Number(v.n);
    const head = `<h2 style='border:0;padding:12px 0 6px'>核验 v${esc(vn)}</h2>`;
    if (!session) {
      slot.innerHTML = head + (findWallet()
        ? `<p><button id='rvWallet'>用夜莺钱包登录后核验</button> <span id='rvMsg'></span></p>`
        : "<p class='mut'>要核验这个单元,先<a class='link' id='goId'>「我的身份」</a>里用夜莺钱包登录。</p>");
      if (el("goId")) el("goId").addEventListener("click", showIdentity);
      if (el("rvWallet")) el("rvWallet").addEventListener("click", async () => {
        try { await loginWithWallet((t) => msg("rvMsg", t)); attachReview(u); }
        catch (e) { msg("rvMsg", (e && e.code === 4001) ? "你在钱包里取消了" : e.message, "err"); }
      });
      return;
    }
    const me = session.account;
    if (!me) { slot.innerHTML = head + "<p class='mut'>你的公钥还不是测试网成员,暂时不能核验。</p>"; return; }
    if (String(v.publisher) === String(me.id)) {
      slot.innerHTML = head + "<p class='mut'>这一版由你发布,不能由你自己核验。</p>";
      return;
    }
    const mine = v.verifications.find((r) => String(r.verifier) === String(me.id));
    // 核验人指派。知识经济激活后由**协议**指派、写在链上,只有被指派者的结论计入确立与报酬;
    // 激活之前只是浏览器算出的提示,链仍接受所有成员的核验。
    let assignNote = "";
    try {
      const a = await (await fetch("/assign?unit=" + encodeURIComponent(u.id) + "&version=" + vn)).json();
      if (a && a.assigned && a.assigned.length) {
        const isMine = a.assigned.includes(String(me.id));
        const who = a.assigned.map((x) => "#" + esc(x)).join("、");
        if (a.source === "chain") {
          if (a.established_height != null) {
            assignNote = `<p class='mut'>本版已于高度 ${esc(a.established_height)} 确立` +
              `(促成确立:${(a.approvers || []).map((x) => "#" + esc(x)).join("、")})。确立不可撤销,再核验不会计入报酬。</p>`;
          } else {
            assignNote = `<p>本版由协议指派给 ${who}${isMine ? " <b>(包括你)</b>" : ""}。` +
              (isMine
                ? "你的结论会计入确立;促成确立的核验人各得 1 分,结算时按分数分核验报酬。"
                : "<span class='mut'>你不在指派名单里:可以核验并记录说明,但结论不计入确立,也不得分。</span>") +
              "</p>";
          }
        } else {
          assignNote = `<p class='mut'>本版建议由 ${who} 核验${isMine ? "<b>(包括你)</b>" : ""}。` +
            `指派由区块哈希确定性算出,任何人都能复核;知识经济尚未激活,现阶段只是提示,链仍接受所有成员的核验。</p>`;
        }
        const others = a.verifications.filter((x) => x.assigned);
        if (others.length) {
          assignNote += `<p class='mut'>已有指派者的结论:${others.map((x) =>
            `#${esc(x.verifier)} ${x.verdict === "pass" ? "通过" : "需修改"}`).join("、")}</p>`;
        }
      }
    } catch (_) { /* 指派不可用不影响核验 */ }
    let items = [];
    const b = v.bodies[0] ? await fetchBody(v.bodies[0].hash) : null;
    if (b && b.ok) items = checklistFrom(b.text);
    const checks = items.length
      ? `<p>请逐条确认单元末尾的"核验要点"(勾选全部后才能给"通过"):</p><ol class='checklist'>${items.map((t, i) =>
          `<li><label><input type='checkbox' class='rvChk' id='rvc${i}'> ${mdInline(t)}</label></li>`).join("")}</ol>`
      : "<p class='mut'>这个单元没有列出核验要点;请按领域的审查清单逐项检查。</p>";
    // 已有核验的说明(链上只记哈希,原文在正文仓库里)
    const notes = (v.verifications || []).filter((x) => x.note_hash && !/^0+$/.test(x.note_hash));
    const noteLines = notes.length
      ? `<p class='mut'>已有核验说明:${notes.map((x) => `#${esc(x.verifier)} <a class='link' data-note='${esc(x.note_hash)}'>看原文</a>`).join("、")}</p>`
      : "";
    // 见习期的核验**不计入**可信度,而且计入与否按**核验当时**的高度判定
    // (node/src/knowledge.rs 的 is_established)——所以旧版本的核验即使后来满了也不算数,
    // 要算数得核验一个"满见习期之后发布的版本"。这句话不说,人只会觉得白干。
    const myLeft = me && me.established ? 0 : await myProbationLeft(me && me.id);
    const probationNote = me && !me.established
      ? `<p class='err'>你还在见习期:核验照常记录,但<b>暂不计入可信度</b>。` +
        (myLeft === null ? "" : `还差 ${esc(ZXUtil.probationText(myLeft))}。`) +
        `满见习期之后核验的版本才计入。</p>`
      : "";
    slot.innerHTML = head + assignNote + noteLines + (mine ? `<p>你之前的结论:<b>${mine.verdict === "pass" ? "通过" : "需修改"}</b>(高度 ${esc(mine.height)})。再次提交会以最新的结论为准。</p>` : "")
      + probationNote
      + checks
      + `<p class='mut'>你只对<b>核验当时能知道的事</b>负责;后来出现的新证据推翻它,是"诚实的错",不会受罚。
         有真正的学术争议时,不要强行判对错,可以写一个观点不同的新单元。</p>
         <p class='mut'>判「需修改」时写一句具体是什么不对(会记在链上,修订者按它改);判「通过」可以留空。</p>
         <p><input id='rvNote' size='70' placeholder='说明(可选):例如「组间休息写成 10 秒,原文是 2–3 分钟」'></p>
         <p><button id='rvPass'>通过</button> <button id='rvNeeds'>需修改</button> <span id='rvMsg'></span></p>`;
    const passBtn = el("rvPass");
    const sync = () => { passBtn.disabled = items.length > 0 && ![...document.querySelectorAll(".rvChk")].every((c) => c.checked); };
    document.querySelectorAll(".rvChk").forEach((c) => c.addEventListener("change", sync));
    sync();
    const go = async (verdict) => {
      const label = verdict === "pass" ? "通过" : "需修改";
      const note = (el("rvNote")?.value || "").trim();
      if (verdict === "needs-revision" && !note) {
        msg("rvMsg", "判「需修改」请先写一句具体是什么不对", "err");
        return;
      }
      if (!confirm(`以账户 ${me.id} 的身份,对单元 #${u.id} 的 v${vn} 给出"${label}"?\n这条记录会永久保存在链上。`)) return;
      try {
        msg("rvMsg", "在钱包里签名…");
        // 说明的哈希记在链上(正文在正文仓库里);不写说明就是全零哈希
        let noteHash = "00".repeat(32);
        if (note) {
          const bytes = new TextEncoder().encode(note);
          const d = await crypto.subtle.digest("SHA-256", bytes);
          const hash = [...new Uint8Array(d)].map((b) => b.toString(16).padStart(2, "0")).join("");
          await uploadBody(bytes, hash);
          noteHash = hash;
        }
        const n = await submit({ type: "verify", unit: Number(u.id), version: vn, verdict, noteHash });
        msg("rvMsg", "已提交,等待入块…");
        if (await waitNonce(n)) showUnit(u.id); else msg("rvMsg", "已提交,稍后刷新查看", "ok");
      } catch (e) { msg("rvMsg", e.message, "err"); }
    };
    passBtn.addEventListener("click", () => go("pass"));
    el("rvNeeds").addEventListener("click", () => go("needs-revision"));
    slot.querySelectorAll("a[data-note]").forEach((a) => a.addEventListener("click", async (e) => {
      e.preventDefault(); e.stopPropagation();
      const b = await fetchBody(a.dataset.note);
      if (!b) { a.textContent = "说明没有上传到正文仓库"; return; }
      if (!b.ok) { a.textContent = "说明与链上哈希不一致,已拒绝显示"; return; }
      a.replaceWith(Object.assign(document.createElement("span"), { className: "mdbody", innerHTML: renderMd(b.text) }));
    }));
  }

  // ---- 挂到页面上 -------------------------------------------------------------
  function init() {
    const btn = document.createElement("button");
    btn.id = "idBtn";
    btn.textContent = "我的身份";
    const st = document.createElement("span");
    st.id = "idStatus";
    st.className = "mut";
    const h = document.querySelector("header");
    h.appendChild(btn);
    // 顶栏直接放「钱包登录」:不用先找到「我的身份」页
    const wb = document.createElement("button");
    wb.id = "idWalletTop";
    wb.textContent = "用夜莺钱包登录";
    wb.style.display = "none";
    wb.addEventListener("click", async () => {
      const s = el("idStatus");
      try {
        await loginWithWallet((t) => { if (s) s.textContent = t; });
        showIdentity();
      } catch (e) {
        if (s) s.textContent = (e && e.code === 4001) ? "你在钱包里取消了" : e.message;
      }
    });
    h.appendChild(wb);
    h.appendChild(st);
    btn.addEventListener("click", showIdentity);
    if (!crypto.subtle) st.textContent = "此浏览器不支持签名(需要 HTTPS 与较新的浏览器)";
    else status();
    refreshWalletUi();
    // 页面重新加载后自动恢复登录(站点已授权且钱包里还有知行图账户时)
    restoreSession().then((ok) => { if (!ok) refreshWalletUi(); }).catch(() => {});
  }

  window.ZXMember = {
    attachReview, showIdentity, submit, waitNonce,
    account: () => (session && session.account ? session.account.id : null),
    unlocked: () => !!session,
    connected: () => !!session,
    hasVault: () => !!session,          // 旧的本机身份已下线:只有钱包连接才算有身份
    loginWithWallet,
  };
  init();
})();
