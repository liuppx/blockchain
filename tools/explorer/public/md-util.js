// 知识单元正文的纯函数:行内 markdown 渲染 + 按节切分。
//
// 为什么单独一个文件:这两件事在**浏览器端**(app.js 的单元页、地基视图)
// 与**测试**(node --test)里都要用。放在 app.js 里的话,测试只能复制一份
// —— 复制的那份迟早与实现不一致(这正是"断言本身写错"的来源)。
//
// 用法(浏览器):
//   <script src="md-util.js"></script>   →  window.ZXMd = { esc, mdInline, splitSections, section }
// 用法(测试):
//   const { mdInline, splitSections } = require("./md-util.js");
//
// 这两个函数**不依赖浏览器**(没有 document/window),所以同一个文件两边都能用。
//
// ⚠ 整个文件包在 IIFE 里:否则 `function esc` 会变成**全局**的,
//   而 app.js 顶层的 `const esc = window.ZXMd.esc` 就会与它撞名
//   ("Identifier 'esc' has already been declared"),整个 app.js 挂掉。
(function (root) {
  function esc(s) {
    return String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
  }

  // 行内 markdown:代码、粗体、链接,外加 **DOI / ISBN 自动链接化**。
  // 单元正文里的 DOI 是**纯文本**(doi:10.1007/978-3-319-44738-4_3),不是 Markdown 链接
  // ⇒ 不做这一步的话,出处渲染出来是死的,读者点不开。
  function mdInline(s) {
    return esc(s)
      .replace(/`([^`]+)`/g, "<code>$1</code>")
      .replace(/\*\*([^*]+)\*\*/g, "<b>$1</b>")
      .replace(/\[([^\]]+)\]\((https?:\/\/[^)\s]+)\)/g, "<a href='$2' rel='noopener noreferrer' target='_blank'>$1</a>")
      // ⚠ 末尾的标点(尤其中文全角「。」)不能进链接 —— 抓出来后剥掉,留在外面。
      .replace(/\bdoi:\s*(10\.\d{4,9}\/[^\s<>()\[\]"']+)/gi, (m, doi) => {
        const trimmed = doi.replace(/[.,;:!?)\]}]+$/, "").replace(/[。，、；：！？）】》」』]+$/, "");
        const tail = doi.slice(trimmed.length);
        return `<a href='https://doi.org/${trimmed}' rel='noopener noreferrer' target='_blank'>doi:${trimmed}</a>${tail}`;
      })
      .replace(/\bISBN\s*([0-9Xx][0-9Xx-]{8,16})\b/gi,
        (m, isbn) => `<a href='https://search.worldcat.org/search?q=bn%3A${isbn}' rel='noopener noreferrer' target='_blank'>ISBN ${isbn}</a>`);
  }

  // 把单元正文按 `## ` 切成节。前导的「# 标题」与元信息表不算一节;
  // 没有 `## ` 的正文 ⇒ 返回空数组(展示层要能退到"整段当正文")。
  function splitSections(text) {
    const lines = String(text).replace(/\r\n/g, "\n").split("\n");
    const out = [];
    let cur = null;
    for (const l of lines) {
      const m = /^##\s+(.*)$/.exec(l);
      if (m) { if (cur) out.push(cur); cur = { title: m[1].trim(), body: [] }; }
      else if (cur) cur.body.push(l);
    }
    if (cur) out.push(cur);
    return out;
  }

  // 取某一节;没有这一节 ⇒ null。
  function section(text, title) {
    const s = splitSections(text).find((x) => x.title === title);
    return s ? s.body.join("\n") : null;
  }

  const api = { esc, mdInline, splitSections, section };
  if (typeof module !== "undefined" && module.exports) module.exports = api;
  else if (root) root.ZXMd = api;
})(typeof window !== "undefined" ? window : globalThis);
