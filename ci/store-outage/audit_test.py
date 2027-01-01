#!/usr/bin/env python3
"""That the audit goes red for what it is there to find.

python3 -B ci/store-outage/audit_test.py
"""
import pathlib
import unittest

import audit

BEGAN, CUT, HEALED, END = 980.0, 1000.0, 1160.0, 1190.0
NOT_DONE = "UNAVAILABLE: ... Your request was not carried out; retry shortly."


def write(kind, who, at, status=201, said="", took=0.1):
    return {"kind": kind, "who": who, "at": at, "took": took, "status": status, "said": said}


def a_good_round():
    looks = [
        {"from": api, "member": member, "at": at, "reached": member != "1"}
        for api in ("a1", "a2")
        for member in ("1", "2", "3")
        for at in (CUT + 1, CUT + 80, HEALED - 3)
    ]
    looks.append({"from": "a1", "member": "1", "at": END, "reached": True})
    told = {"round": "drop, leader", "who": "leader", "cut": CUT, "healed": HEALED,
            "began": BEGAN, "ended": END,
            "victim": "1", "leader_was": "1", "leader_is": "2", "apis": ["a1", "a2"],
            "looks": looks}
    writers, there = {}, {}
    for api in told["apis"]:
        log = []
        for n, at in enumerate(range(980, 1190, 2)):
            who = f"{api}-c0-{n}"
            log.append(write("create", who, float(at)))
            log.append(write("patch", f"{api}-p0", float(at), 200))
            there[who] = {"meta": {"generation": "1"}}
        there[f"{api}-p0"] = {"meta": {"generation": str(len(log) // 2 + 1)}}
        writers[api] = {"api": api, "log": log, "uncertain": [], "died": []}
    return told, writers, there


class Audit(unittest.TestCase):
    def setUp(self):
        self.told, self.writers, self.there = a_good_round()

    def wrong(self):
        return audit.judge(self.told, self.writers, self.there)

    def says(self, *parts):
        wrong = self.wrong()
        for part in parts:
            self.assertTrue([w for w in wrong if part in w], f"{part!r} not in {wrong}")

    def answer(self, kind, begin, end, status, api="a1", said=NOT_DONE):
        """As if the writes of that time had been refused, truly."""
        for w in self.writers[api]["log"]:
            if w["kind"] == kind and begin < w["at"] < end:
                w.update(status=status, said=said)
                if kind == "create":
                    del self.there[w["who"]]
                else:
                    meta = self.there[w["who"]]["meta"]
                    meta["generation"] = str(int(meta["generation"]) - 1)

    def test_the_api_still_says_what_the_audit_looks_for(self):
        api = pathlib.Path(__file__).parents[2] / "velstra-cloud-api/src"
        source = "".join((api / f).read_text() for f in ("error.rs", "core/half_done.rs"))
        code = "\n".join(l for l in source.splitlines() if not l.strip().startswith("//"))
        for phrase in (audit.NOT_MADE, *audit.MADE):
            self.assertIn(phrase, code)

    def test_a_good_round_passes(self):
        self.assertEqual(self.wrong(), [])

    def test_a_refusal_at_the_cut_is_no_fault(self):
        self.answer("create", CUT, CUT + 10, 503)
        self.assertEqual(self.wrong(), [])

    def test_a_create_that_was_not_carried_out_and_is_there(self):
        w = next(w for w in self.writers["a1"]["log"] if w["at"] == CUT + 2)
        w.update(status=503, said=NOT_DONE)
        self.says('was "not carried out" and is there')

    def test_a_patch_that_was_not_carried_out_and_is_made(self):
        for status in (503, 409):
            self.setUp()
            u = {"who": "a1-p0", "made": True, "status": status, "said": NOT_DONE}
            self.writers["a1"]["uncertain"].append(u)
            self.says('was "not carried out" and is there')

    def test_a_create_that_exists_now_and_does_not(self):
        self.answer("create", CUT + 1, CUT + 3, 503, said="x exists now, but ...")
        self.says("was said to be made and is not there")

    def test_a_lost_and_a_doubled_write(self):
        del self.there["a1-c0-3"]
        self.there["a2-p0"]["meta"]["generation"] = "999"
        self.says("a1-c0-3 was acknowledged and is not there", "a2-p0 changed 998 times")

    def test_a_member_that_was_never_out_of_reach(self):
        for look in self.told["looks"]:
            look["reached"] = True
        self.says("answered during the cut")

    def test_a_member_that_nobody_looked_at(self):
        everything = self.told["looks"]
        self.told["looks"] = [x for x in everything if x["from"] != "a2" or x["at"] > CUT + 90]
        self.says("nobody looked from a2")
        self.told["looks"] = []
        self.says("nobody looked from a1", "silence shows nothing", "did not come back")

    def test_a_look_that_never_sees_anybody(self):
        for look in self.told["looks"]:
            look["reached"] = False
        self.says("silence shows nothing", "did not come back")

    def test_a_leader_that_stays_one(self):
        for leader in ("1", ""):
            self.told["leader_is"] = leader
            self.says("no other took over")
        self.told.update(who="follower", leader_was="3", leader_is="3")
        self.assertEqual(self.wrong(), [])

    def test_a_cut_during_which_everything_is_a_conflict(self):
        for kind in audit.KINDS:
            self.setUp()
            self.answer(kind, CUT, HEALED, 409, said="ABORTED")
            self.says(f"a1 made 0 {kind} writes while the member was cut off")

    def test_an_api_that_wrote_nothing_before_or_after(self):
        for part, begin, end in (("before the cut", 0, CUT), ("after it came", HEALED, END)):
            self.setUp()
            self.answer("patch", begin, end, 409, "a2", "ABORTED")
            self.says(f"a2 made 0 patch writes {part}")

    def test_an_api_that_hardly_writes_during_the_cut(self):
        self.answer("create", CUT, HEALED - 20, 409, said="ABORTED")
        self.says("a1 made 10 create writes while the member was cut off, and 29 are")

    def test_a_refusal_after_the_member_is_back(self):
        self.answer("create", HEALED + 1, HEALED + 3, 503)
        self.says("was refused with 503 (+162.0 s)")

    def test_a_refusal_before_the_cut(self):
        self.answer("create", 981, 983, 500)
        self.says("was refused with 500 (-18.0 s)")

    def test_a_write_that_takes_too_long(self):
        last = self.writers["a1"]["log"][-1]
        last["took"] = audit.LONGEST_S - 1.0
        self.assertEqual(self.wrong(), [])
        last["took"] = audit.LONGEST_S + 1.0
        self.says("took 36.0 s")

    def test_a_write_at_the_cut_has_less_time(self):
        w = next(w for w in self.writers["a1"]["log"] if w["at"] == CUT + 2)
        w["took"] = audit.LONGEST_AT_THE_CUT_S + 1.0
        self.says("took 16.0 s")

    def test_a_thread_that_ended_and_an_api_nobody_wrote_to(self):
        self.writers["a1"]["died"].append("patches 1 ended early")
        self.says("a1: patches 1 ended early")
        del self.writers["a2"]
        self.says("wrote through ['a1']")


if __name__ == "__main__":
    unittest.main()
