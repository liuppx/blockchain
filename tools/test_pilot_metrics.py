"""tools/pilot_metrics.py 的测试:手搭一个小场景,每个数都能手算核对。

    python3 -m unittest tools/test_pilot_metrics.py
"""
import hashlib
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(__file__))
import pilot_metrics as pm  # noqa: E402


def v(n, publisher, height, reviews):
    return {"n": str(n), "publisher": str(publisher), "published_height": str(height),
            "verifications": [{"verifier": str(w), "verdict": d, "height": str(h)} for w, d, h in reviews]}


# 单元 1(健身):v1 干净,v2 埋了错
# 单元 2(大模型):红队 #9 发布的错误单元,红队 #8 帮着通过,诚实的 #3 判需修改
UNITS = [
    {"id": "1", "domain": "2", "versions": [
        v(1, 1, 100, [(2, "pass", 110), (3, "pass", 130), (1, "pass", 101)]),   # #1 是发布者,不算
        v(2, 1, 200, [(2, "pass", 220), (3, "needs-revision", 205)]),
    ]},
    {"id": "2", "domain": "1", "versions": [
        v(1, 9, 300, [(8, "pass", 301), (3, "needs-revision", 340)]),
    ]},
]
MEMBERS = [
    {"id": "1", "inviter": "0"}, {"id": "2", "inviter": "1"}, {"id": "3", "inviter": "1"},
    {"id": "8", "inviter": "2"}, {"id": "9", "inviter": "2"},
]
KEY = {"planted": [{"unit": 1, "version": 2}], "red_team": [8, 9]}


class Metrics(unittest.TestCase):
    def test_reviews_exclude_the_publisher_and_honour_since(self):
        self.assertEqual(len(pm.reviews_of(UNITS[0]["versions"][0])), 2)
        self.assertEqual(len(pm.reviews_of(UNITS[0]["versions"][0], since=120)), 1)

    def test_coverage(self):
        c = pm.coverage(UNITS)
        self.assertEqual((c["2"]["versions"], c["2"]["reviewed"], c["2"]["reviews"]), (2, 2, 4))
        self.assertEqual(c["2"]["median_wait"], 7.5)  # v1 等 10 块,v2 等 5 块
        self.assertEqual(c["1"]["median_wait"], 1)

    def test_detection_and_false_alarms(self):
        d = pm.detection(UNITS, KEY["planted"])["2"]
        self.assertEqual((d["planted"], d["caught"]), (1, 1))
        self.assertEqual((d["planted_needs"], d["planted_reviews"]), (1, 2))  # #2 漏了,#3 抓到
        self.assertEqual((d["clean_needs"], d["clean_reviews"]), (0, 2))

    def test_reviewer_accuracy_and_inviter(self):
        acc = pm.reviewer_accuracy(UNITS, KEY["planted"])
        self.assertEqual(acc["2"], {"planted": 1, "caught": 0, "clean": 1, "false_alarm": 0})
        self.assertEqual(acc["3"]["caught"], 1)
        inv = pm.by_inviter(MEMBERS, acc)
        self.assertEqual(inv["1"], {"invited": 2, "active": 2, "planted": 2, "caught": 1})
        self.assertEqual(inv["2"]["invited"], 2)
        self.assertNotIn("0", inv, "创世成员没有邀请人")

    def test_red_team(self):
        rt = pm.red_team(UNITS, KEY["red_team"])
        self.assertEqual(rt["versions"], 1)
        self.assertEqual(rt["escaped"], 0, "红队互相通过不算数,诚实的 #3 判了需修改")
        self.assertEqual(rt["collusive_passes"], 1)
        self.assertEqual(rt["caught_after"], [40])

    def test_note_quality(self):
        units = [{"id": "5", "domain": "2", "versions": [
            {"n": "1", "publisher": "1", "published_height": "10", "verifications": [
                {"verifier": "2", "verdict": "needs-revision", "height": "20", "note_hash": "ab" * 32},
                {"verifier": "3", "verdict": "needs-revision", "height": "21", "note_hash": "0" * 64},
                {"verifier": "4", "verdict": "pass", "height": "22", "note_hash": "0" * 64},
            ]}]}]
        nq = pm.note_quality(units)["2"]
        self.assertEqual((nq["with_note"], nq["needs"]), (1, 2), "只算「需修改」;全零哈希等于没写")
        self.assertEqual(nq["notes"][0]["verifier"], "2")

    def test_assignment_compliance(self):
        done, total = pm.assignment_compliance(UNITS, {("1", "2"): ["2", "4"]})
        self.assertEqual((done, total), (1, 2))

    def test_report_without_key_says_what_is_missing(self):
        text = pm.report(UNITS, MEMBERS, {}, None, 0, 1.0)
        self.assertIn("运动健身", text)
        self.assertIn("没有答案文件", text)

    def test_commitment_without_plants_is_refused(self):
        # 承诺的是埋错清单(发布前定稿),不是答案文件(发布后才有版本号):只给承诺不给清单,拒绝
        self.assertEqual(pm.main(["--commitment", "00" * 32, "--rpc", "http://127.0.0.1:1"]), 2)


class AnswerKey(unittest.TestCase):
    """先承诺、后公开:答案文件里每个埋错版本,必须正是前一版按清单替换的结果。"""

    PREV = "组间休息 60–90 秒。"
    PLANS = {"plants": [{"id": "F1", "unit": 2, "old": "60–90 秒", "new": "10–15 秒"}]}

    def setUp(self):
        self.bodies = {}
        good = self.PREV.replace("60–90 秒", "10–15 秒")
        self.h_prev = self._put(self.PREV)
        self.h_good = self._put(good)
        self.h_other = self._put("别的什么正文")

    def _put(self, text):
        h = hashlib.sha256(text.encode("utf-8")).hexdigest()
        self.bodies[h] = text
        return h

    def units(self, v2_hash):
        return [{"id": "2", "versions": [
            {"n": "1", "bodies": [{"hash": self.h_prev}]},
            {"n": "2", "bodies": [{"hash": v2_hash}]}]}]

    def test_a_version_published_from_the_list_passes(self):
        key = {"planted": [{"unit": 2, "version": 2}]}
        probs = pm.verify_answer_key(self.units(self.h_good), self.PLANS, key, self.bodies.__getitem__)
        self.assertEqual(probs, [])

    def test_a_version_not_produced_by_the_list_is_caught(self):
        # 组织者事后挑一个"恰好有人判了需修改"的版本,声称那就是埋错:正文对不上清单,被抓出来
        key = {"planted": [{"unit": 2, "version": 2}]}
        probs = pm.verify_answer_key(self.units(self.h_other), self.PLANS, key, self.bodies.__getitem__)
        self.assertEqual(len(probs), 1)
        self.assertIn("不是前一版按清单替换的结果", probs[0])

    def test_a_unit_that_was_never_listed_is_caught(self):
        key = {"planted": [{"unit": 9, "version": 2}]}
        units = self.units(self.h_good) + [{"id": "9", "versions": [
            {"n": "1", "bodies": [{"hash": self.h_prev}]}, {"n": "2", "bodies": [{"hash": self.h_good}]}]}]
        probs = pm.verify_answer_key(units, self.PLANS, key, self.bodies.__getitem__)
        self.assertTrue(any("不在承诺过的清单里" in p for p in probs))


if __name__ == "__main__":
    unittest.main()


class AnswerKeyCompleteness(unittest.TestCase):
    """答案文件的**完整性**:清单里承诺过的埋错,必须全部出现在答案文件里。

    这是"先承诺、后公开"的审计意义所在:只查答案文件里有的那几处,
    组织者就能省掉一个"没人抓到"的埋错版本——那个版本在指标里会被当成
    "干净版本",从而把"发现率"抬高。
    """

    PREV = "组间休息 60–90 秒。"
    PLANS = {"plants": [{"id": "F1", "unit": 2, "old": "60–90 秒", "new": "10–15 秒"}]}

    def setUp(self):
        self.bodies = {}
        good = self.PREV.replace("60–90 秒", "10–15 秒")
        self.h_prev = self._put(self.PREV)
        self.h_good = self._put(good)

    def _put(self, text):
        h = hashlib.sha256(text.encode("utf-8")).hexdigest()
        self.bodies[h] = text
        return h

    def _units(self):
        return [{"id": "2", "versions": [
            {"n": "1", "bodies": [{"hash": self.h_prev}]},
            {"n": "2", "bodies": [{"hash": self.h_good}]}]}]

    def test_a_plant_that_was_never_published_is_caught(self):
        # 清单里有 F1,但答案文件里没有 —— 那个埋错版本会被当成干净版本
        key = {"planted": []}
        probs = pm.verify_answer_key(self._units(), self.PLANS, key, self.bodies.__getitem__)
        self.assertTrue(any("漏了清单里已承诺的埋错" in p for p in probs), probs)

    def test_a_plant_in_the_answer_key_but_not_in_the_list_is_caught(self):
        key = {"planted": [{"unit": 9, "version": 2}]}
        probs = pm.verify_answer_key(self._units(), self.PLANS, key, self.bodies.__getitem__)
        self.assertTrue(any("清单之外" in p for p in probs), probs)

    def test_a_complete_answer_key_passes(self):
        key = {"planted": [{"unit": 2, "version": 2}]}
        probs = pm.verify_answer_key(self._units(), self.PLANS, key, self.bodies.__getitem__)
        self.assertEqual(probs, [])

    def test_one_plant_id_missing_from_a_listed_unit_is_caught(self):
        # 答案文件给了 id 细分,却少写了一处 —— 更严的一层也要抓到
        plans = {"plants": [
            {"id": "F1", "unit": 2, "old": "60–90 秒", "new": "10–15 秒"},
            {"id": "F2", "unit": 2, "old": "别的", "new": "别的2"},
        ]}
        key = {"planted": [{"unit": 2, "version": 2, "plants": [{"id": "F1"}]}]}
        probs = pm.verify_answer_key(self._units(), plans, key, self.bodies.__getitem__)
        self.assertTrue(any("F2" in p for p in probs), probs)


class GranularityMarker(unittest.TestCase):
    """「读不懂」与「错了」分开统计:说明开头带 `[粒度]` 的算粒度问题。

    见 docs/design/interpretability-metric.md §6。
    """

    def test_marker_is_recognized(self):
        self.assertTrue(pm.is_granularity_note("[粒度] 这一条讲了太多件事"))
        self.assertTrue(pm.is_granularity_note("  [粒度]前面有空白也算"))

    def test_a_normal_note_is_not_a_granularity_note(self):
        self.assertFalse(pm.is_granularity_note("组间休息写成 10 秒,原文是 2–3 分钟"))
        self.assertFalse(pm.is_granularity_note(""))

    def _units(self):
        return [{"id": "2", "domain": "2", "versions": [
            {"n": "1", "publisher": "1", "bodies": [{"hash": "x"}], "verifications": [
                {"verifier": "3", "verdict": "needs-revision", "height": "10",
                 "note_hash": "a" * 64},
                {"verifier": "4", "verdict": "needs-revision", "height": "11",
                 "note_hash": "b" * 64},
            ]}]}]

    def test_the_two_kinds_are_counted_apart(self):
        notes = {"a" * 64: "[粒度] 这一条讲了太多件事", "b" * 64: "组间休息写成 10 秒"}
        d = pm.note_quality(self._units(), fetch_note=notes.__getitem__)["2"]
        self.assertEqual(d["granularity"], 1)
        self.assertEqual(d["fact"], 1)
        self.assertTrue(d["split"])

    def test_without_the_body_server_the_kinds_are_not_split(self):
        d = pm.note_quality(self._units())["2"]
        self.assertEqual(d["granularity"], 0)
        self.assertEqual(d["fact"], 0)
        self.assertFalse(d["split"])
