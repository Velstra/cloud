#!/usr/bin/env python3
"""Write through every API of a cell until a file appears, then look for each write.

  writer.py CA TOKEN_FILE STOP_FILE HOST...

A refused or failed request is allowed: an API restarts when its store changes.
A write that was accepted and is not there afterwards is not.
"""
import http.client
import json
import os
import ssl
import sys
import time

ca, token_file, stop, *hosts = sys.argv[1:]
context = ssl.create_default_context(cafile=ca)
token = open(token_file).read().strip()
GROUPS = '/projects/p/security-groups'


def call(host, method, path, body=None):
    connection = http.client.HTTPSConnection(host, 8443, context=context, timeout=30)
    try:
        connection.request(method, '/api/v1' + path, body and json.dumps(body),
                           {'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json'})
        answer = connection.getresponse()
        answer.read()
        return answer.status
    finally:
        connection.close()


call(hosts[0], 'POST', '/projects', {'id': 'p', 'spec': {}})
accepted, refused, silent_since, longest = [], 0, time.time(), 0.0
count = 0
while not os.path.exists(stop):
    count += 1
    name = f'sg-{count}'
    try:
        status = call(hosts[count % len(hosts)], 'POST', GROUPS, {'id': name, 'spec': {'rules': []}})
    except OSError:
        status = 0
    if status in (200, 201, 202):
        accepted.append(name)
        longest = max(longest, time.time() - silent_since)
        silent_since = time.time()
    else:
        refused += 1
    time.sleep(0.1)
longest = max(longest, time.time() - silent_since)
missing = [name for name in accepted if call(hosts[0], 'GET', f'{GROUPS}/{name}') != 200]
print(f'{len(accepted)} writes accepted, {refused} refused, {len(missing)} lost, '
      f'longest time without an accepted write {longest:.1f} s')
sys.exit(1 if missing or len(accepted) < 50 or longest > 35 else 0)
