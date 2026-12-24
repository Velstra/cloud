#!/usr/bin/env python3
"""Write to one API without a pause, and note what became of every request.

writer.py NAME SECONDS OUT

Creates and patches, each from several threads, against the API on this
machine's loopback. A patch that was not acknowledged is looked up afterwards:
it may have been made, and the audit has to know, also when the answer says that
it was not. Exits 1 if one of its threads ended before its time, or if a patch
could not be looked up after the last write either.
"""
import http.client
import json
import sys
import threading
import time
import traceback

NAME, SECONDS, OUT = sys.argv[1], float(sys.argv[2]), sys.argv[3]
HEADERS = {"Authorization": "Bearer outage-check", "Content-Type": "application/json"}
GROUPS = "projects/p/security-groups"
DONE = (200, 201, 202)
END = time.time() + SECONDS
# An API that does not find its store again must not keep the round from its end.
LOOK_UNTIL = END + 30
log, uncertain, died, lock = [], [], [], threading.Lock()


def call(method, path, body=None):
    connection = http.client.HTTPConnection("127.0.0.1", 8443, timeout=60)
    try:
        document = None if body is None else json.dumps(body)
        connection.request(method, "/api/v1/" + path, document, HEADERS)
        answer = connection.getresponse()
        return answer.status, answer.read()
    except (OSError, http.client.HTTPException) as error:
        return 0, repr(error).encode()
    finally:
        connection.close()


def write(kind, who, method, path, body):
    at = time.time()
    status, answer = call(method, path, body)
    said = "" if status in DONE else answer.decode(errors="replace")[:300]
    entry = {"kind": kind, "who": who, "at": at, "took": time.time() - at}
    with lock:
        log.append({**entry, "status": status, "said": said})
    time.sleep(0.02)
    return status, said


def creates(thread):
    n = 0
    while time.time() < END:
        n += 1
        who = f"{NAME}-c{thread}-{n}"
        write("create", who, "POST", GROUPS, {"id": who, "spec": {"rules": []}})


def the_object(who):
    # Creates that run side by side in one cell are refused with 409.
    for _ in range(200):
        call("POST", GROUPS, {"id": who, "spec": {"rules": []}})
        if call("GET", f"{GROUPS}/{who}")[0] == 200:
            return
        time.sleep(0.05)
    raise RuntimeError(f"setup of {who} failed")


def patches(thread):
    who = f"{NAME}-p{thread}"
    the_object(who)
    n = 0
    while time.time() < END:
        n += 1
        rule = {
            "direction": "ingress",
            "protocol": "tcp",
            "ports": {"from": n, "to": n},
            "remote": {"cidr": "0.0.0.0/0"},
        }
        path = f"{GROUPS}/{who}"
        status, said = write("patch", who, "PATCH", path, {"spec": {"rules": [rule]}})
        if status in DONE:
            continue
        while (answer := call("GET", path))[0] != 200:
            if answer[0] == 404:
                raise RuntimeError(f"{who} is gone")
            if time.time() > LOOK_UNTIL:
                raise RuntimeError(f"{who} cannot be read: {answer[0]} {answer[1][:200]}")
            time.sleep(0.2)
        rules = json.loads(answer[1])["spec"]["rules"]
        made = bool(rules) and rules[0]["ports"]["from"] == n
        with lock:
            uncertain.append({"who": who, "made": made, "status": status, "said": said})


def watched(work, thread):
    """A thread that ends on an error takes its writes with it, and what is left
    looks like a quiet round."""
    try:
        work(thread)
    except BaseException as error:
        traceback.print_exc()
        with lock:
            died.append(f"{work.__name__} {thread} ended early: {error!r}")


threads = [threading.Thread(target=watched, args=(creates, t)) for t in range(4)]
threads += [threading.Thread(target=watched, args=(patches, t)) for t in range(3)]
for thread in threads:
    thread.start()
for thread in threads:
    thread.join()
with open(OUT, "w") as out:
    json.dump({"api": NAME, "log": log, "uncertain": uncertain, "died": died}, out)
sys.exit(1 if died else 0)
