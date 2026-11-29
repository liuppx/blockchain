// 见习期判定的检验:与链上一致(node/src/knowledge.rs 的 is_established),
// 并且"什么时候满"要说得出具体的块数与天数。
//
// 这条判定在两个页面用(成员页、单元页),所以放在共用��� util.js 里,
// ���里守住它,两边就不会算出不同的答案。
import { test } from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const require = createRequire(import.meta.url);
const util = require(join(here, "../public/util.js"));

const PROB = 604800; // 测试网创世里的 probation_blocks

// 创始成员:inviter == 0,无见习期
const FOUNDER = { id: "1", joined_height: "0", inviter: "0", established: true };
// 新成员:还差 (joined + PROB - now) 块
const NEWBIE = { id: "3", joined_height: "939106", inviter: "1", established: false };

test("创始成员没有见习期", () => {
  assert.equal(util.probationLeft(FOUNDER, 1400000, PROB), 0);
});

test("新成员的见习期还差多少块", () => {
  const now = 1400000;
  const left = util.probationLeft(NEWBIE, now, PROB);
  assert.equal(left, 939106 + PROB - now);
  assert.ok(left > 0);
});

test("满了见习期就是 0", () => {
  const now = 939106 + PROB;
  assert.equal(util.probationLeft({ ...NEWBIE, established: true }, now, PROB), 0);
  // 还没到但标记已过时(不该发生,按高度算为准)
  assert.equal(util.probationLeft(NEWBIE, now, PROB), 0);
});

test("拿不到参数就不下结论", () => {
  assert.equal(util.probationLeft(null, 1400000, PROB), null);
  // 不知道见习期长度时,不给"还差多少"的结论
  assert.equal(util.probationLeft(NEWBIE, 1400000, 0), null);
});

test("算成文字:块 + 天", () => {
  const left = 54056; // 约 0.8 天
  const t = util.probationText(left);
  assert.match(t, /54,056/, "应给出块数");
  assert.match(t, /天|小时/, "应给出时间");
});

test("不到一天时说小时", () => {
  const t = util.probationText(3600);
  assert.match(t, /小时/);
});

test("不到一小时时说分钟", () => {
  // 本地开发链的见习期只有 5 块,说"约 1 小时"是错的
  const t = util.probationText(4);
  assert.match(t, /分钟/);
  assert.doesNotMatch(t, /小时/);
});

test("已满时不啰嗦", () => {
  assert.equal(util.probationText(0), "");
  assert.equal(util.probationText(null), "");
});
