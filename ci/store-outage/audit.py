#!/usr/bin/env python3
"""What became of every write. Exits 1 if one was lost, doubled or stuck, if an
answer was not true, or if the round does not show what it is there to show.

audit.py ROUND.json WRITER.json...
"""
import collections
import http.client
import json
import sys

DONE = (200, 201, 202)
KINDS = ("create", "patch")
# From here on another member answers, and a refusal is one too many.
SETTLED_AFTER_S = 15
# For a write that is under way when the member goes, or begins soon after.
LONGEST_AT_THE_CUT_S = 15
# For every other one. The writers here change one cell without a pause, and the
# API judges a change again for 15 seconds while others come first (turns.rs).
# One more attempt may begin at the end of that: 3 seconds for its turn and 10
# until the call to the store ends, which makes 28. The rest is for a machine
# with other work: a write over the limit is to mean a fault, not a neighbour.
LONGEST_S = 35
# Each API has to show an accepted write of each kind for every so many seconds
# before the cut, once the store has settled, and after the member is back. One
# that is refused, or loses every write to the others, shows none. In our runs it
# is several in a second.
ONE_EVERY_S = 5
# How long after the cut the first look at the member may be, and how long before
# the healing the last.
UNWATCHED_S = 30


def page(token):
    connection = http.client.HTTPConnection("127.0.0.1", 8443, timeout=60)
    path = "/api/v1/projects/p/security-groups?pageSize=1000"
    path += f"&pageToken={token}" if token else ""
    connection.request("GET", path, None, {"Authorization": "Bearer outage-check"})
    answer = connection.getresponse()
    body = answer.read()
    if answer.status != 200:
        sys.exit(f"the list could not be read: {answer.status} {body[:300]!r}")
    return json.loads(body)


def everything_there():
    found, token = {}, ""
    while True:
        answer = page(token)
        for item in answer["items"]:
            found[item["meta"]["name"].rsplit("/", 1)[-1]] = item
        token = answer.get("nextPageToken", "")
        if not token:
            return found


def is_at_the_cut(write, cut):
    return write["at"] + write["took"] >= cut and write["at"] <= cut + SETTLED_AFTER_S


def the_cut(told):
    """Whether the member was out of reach, all the time, and is back."""
    cut, healed, looks = told["cut"], told["healed"], told["looks"]
    victim = [look for look in looks if look["member"] == told["victim"]]
    others = [look for look in looks if look["member"] != told["victim"]]
    for api in told["apis"]:
        at = [look["at"] for look in victim if look["from"] == api and cut < look["at"] < healed]
        if not at or min(at) > cut + UNWATCHED_S or max(at) < healed - UNWATCHED_S:
            yield f"nobody looked from {api} whether the member was out of reach all the time"
    if any(look["reached"] for look in victim if look["at"] < healed):
        yield "the member that was cut off answered during the cut"
    if not others or not all(look["reached"] for look in others):
        yield "the members that were not cut off did not answer, so silence shows nothing"
    if not any(look["reached"] for look in victim if look["at"] > healed):
        yield "the member did not come back"
    if told["who"] == "leader" and told["leader_is"] in ("", told["leader_was"]):
        yield f"the leader was cut off and no other took over (now {told['leader_is'] or 'none'})"


def accepted(told, writers):
    """Whether each API went on with each kind of write in each part of the round."""
    cut, healed, began, ended = told["cut"], told["healed"], told["began"], told["ended"]
    parts = {
        "before the cut": (began, cut),
        "while the member was cut off": (cut + SETTLED_AFTER_S, healed),
        "after it came back": (healed, ended),
    }
    for api, written in writers.items():
        done = [w for w in written["log"] if w["status"] in DONE]
        for part, (begin, end) in parts.items():
            fewest = max(1, int((end - begin) / ONE_EVERY_S))
            for kind in KINDS:
                n = sum(w["kind"] == kind and begin < w["at"] < end for w in done)
                if n < fewest:
                    yield f"{api} made {n} {kind} writes {part}, and {fewest} are the fewest"


def refused(log, cut):
    for write in log:
        if write["status"] not in (*DONE, 409) and not is_at_the_cut(write, cut):
            yield f"{write['who']} was refused with {write['status']} ({write['at'] - cut:+.1f} s)"


def stuck(log, cut):
    for write in log:
        limit = LONGEST_AT_THE_CUT_S if is_at_the_cut(write, cut) else LONGEST_S
        if write["took"] > limit:
            yield f"{write['who']} took {write['took']:.1f} s ({write['at'] - cut:+.1f} s)"


# What the API's answers are recognised by. audit_test.py looks for them in its source.
NOT_MADE = "not carried out"
MADE = ("exists now", "is changed")


def untrue(who, status, said, made):
    """What an answer says about a write, against what became of it."""
    if status in DONE and not made:
        yield f"{who} was acknowledged and is not there"
    if status == 409 and made:
        yield f"{who} was refused as a conflict and is there"
    if NOT_MADE in said and made:
        yield f'{who} was "not carried out" and is there'
    if any(phrase in said for phrase in MADE) and not made:
        yield f"{who} was said to be made and is not there"


def lost_or_doubled(log, uncertain, there):
    for write in log:
        if write["kind"] == "create":
            yield from untrue(write["who"], write["status"], write["said"], write["who"] in there)
    for write in uncertain:
        yield from untrue(write["who"], write["status"], write["said"], write["made"])
    for who in sorted({w["who"] for w in log if w["kind"] == "patch"}):
        if who not in there:
            yield f"{who} is gone"
            continue
        acknowledged = sum(w["who"] == who and w["status"] in DONE for w in log)
        found_made = sum(u["who"] == who and u["made"] for u in uncertain)
        changed = int(there[who]["meta"]["generation"]) - 1
        if changed != acknowledged + found_made:
            yield f"{who} changed {changed} times for {acknowledged} + {found_made} writes"


def judge(told, writers, there):
    log = [w for written in writers.values() for w in written["log"]]
    uncertain = [u for written in writers.values() for u in written["uncertain"]]
    wrong = [f"{api}: {died}" for api, w in writers.items() for died in w["died"]]
    if sorted(writers) != sorted(told["apis"]):
        wrong.append(f"wrote through {sorted(writers)}, and the APIs are {sorted(told['apis'])}")
    wrong += the_cut(told)
    wrong += accepted(told, writers)
    wrong += refused(log, told["cut"])
    wrong += stuck(log, told["cut"])
    wrong += lost_or_doubled(log, uncertain, there)
    return wrong


def report(told, writers):
    cut, healed = told["cut"], told["healed"]
    log = [w for written in writers.values() for w in written["log"]]
    during = sum(cut <= w["at"] <= healed for w in log)
    print(f"{told['round']}: cut for {healed - cut:.0f} s, {len(log)} writes, {during} while cut")
    after = f"e{told['leader_is']}" if told["leader_is"] else "nobody else"
    print(f"  e{told['victim']} was cut off; e{told['leader_was']} led, then {after}")
    if not log:
        return
    longest = max(log, key=lambda w: w["took"])
    answers = dict(collections.Counter(w["status"] for w in log))
    print(f"  answers {answers}, longest {longest['took']:.2f} s ({longest['at'] - cut:+.1f} s)")
    slow = max((w["took"] for w in log if is_at_the_cut(w, cut)), default=0)
    print(f"  longest at the cut {slow:.2f} s")
    for write in [w for w in log if w["status"] not in (*DONE, 409)][:10]:
        print(f"  {write['at'] - cut:+.1f} s: {write['kind']} {write['status']} {write['said']}")


def main():
    documents = []
    for name in sys.argv[1:]:
        with open(name) as file:
            documents.append(json.load(file))
    told, *written = documents
    writers = {w["api"]: w for w in written}
    report(told, writers)
    wrong = judge(told, writers, everything_there())
    for what in wrong[:20]:
        print(f"  WRONG: {what}")
    if len(wrong) > 20:
        print(f"  and {len(wrong) - 20} more")
    sys.exit(1 if wrong else 0)


if __name__ == "__main__":
    main()
