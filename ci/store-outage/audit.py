#!/usr/bin/env python3
"""What became of every write. Exits 1 if one was lost, doubled or stuck.

audit.py ROUND CUT_AT HEALED_AT WRITER.json...
"""
import collections
import http.client
import json
import sys

ROUND, CUT, HEALED = sys.argv[1], float(sys.argv[2]), float(sys.argv[3])
DONE = (200, 201, 202)
# From here on another member answers, and a refusal is one too many.
SETTLED_AFTER_S = 15
# For a write that is under way when the member goes, or begins soon after.
LONGEST_AT_THE_CUT_S = 15
# For every other one. The writers here change one cell without a pause, and the
# API judges a change again for 15 seconds while others come first (turns.rs).
# After that comes one attempt, whose call to the store ends after ten.
LONGEST_S = 25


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


there = everything_there()
log, uncertain = [], []
for name in sys.argv[4:]:
    with open(name) as file:
        written = json.load(file)
    log += written["log"]
    uncertain += written["uncertain"]

creates = [w for w in log if w["kind"] == "create"]
patches = [w for w in log if w["kind"] == "patch"]
during = [w for w in log if CUT <= w["at"] <= HEALED]
refused = [w for w in log if w["status"] not in (*DONE, 409)]
settled = [w for w in during if w["at"] > CUT + SETTLED_AFTER_S]
at_the_cut = [w for w in log if w["at"] + w["took"] >= CUT and w["at"] <= CUT + SETTLED_AFTER_S]
longest = max(log, key=lambda w: w["took"])
answers = dict(collections.Counter(w["status"] for w in log))
print(f"{ROUND}: cut for {HEALED - CUT:.0f} s, {len(log)} writes, {len(during)} while cut")
print(f"  answers {answers}, longest {longest['took']:.2f} s ({longest['at'] - CUT:+.1f} s)")
print(f"  longest at the cut {max((w['took'] for w in at_the_cut), default=0):.2f} s")
for write in refused[:10]:
    print(f"  {write['at'] - CUT:+.1f} s: {write['kind']} {write['status']} {write['said'][:140]}")

wrong = []
if not settled:
    wrong.append("nothing was written while the member was cut off")
for write in settled:
    if write["status"] not in (*DONE, 409):
        wrong.append(f"{write['who']} was refused {write['at'] - CUT:.0f} s after the cut")
for writes, limit in ((at_the_cut, LONGEST_AT_THE_CUT_S), (log, LONGEST_S)):
    for write in writes:
        if write["took"] > limit:
            wrong.append(f"{write['who']} took {write['took']:.1f} s ({write['at'] - CUT:+.1f} s)")
for write in creates:
    if write["status"] in DONE and write["who"] not in there:
        wrong.append(f"{write['who']} was acknowledged and is not there")
    if write["status"] == 409 and write["who"] in there:
        wrong.append(f"{write['who']} was refused as a conflict and is there")
for who in sorted({w["who"] for w in patches}):
    acknowledged = sum(w["who"] == who and w["status"] in DONE for w in patches)
    found_made = sum(u["who"] == who and u["made"] for u in uncertain)
    changed = int(there[who]["meta"]["generation"]) - 1
    if changed != acknowledged + found_made:
        wrong.append(f"{who} changed {changed} times for {acknowledged} + {found_made} writes")
for what in wrong[:20]:
    print(f"  WRONG: {what}")
sys.exit(1 if wrong else 0)
