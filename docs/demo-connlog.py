#!/usr/bin/env python3
"""Synthetic connection log for the README screenshots: 40 days of made-up devices and sites.

  docs/demo-connlog.py DIR
  rpi4pro-cockpit --demo --resolve --conn-log DIR ...     # see demo-history.py
"""
import json, math, os, random, sys, time

out = sys.argv[1]
os.makedirs(out, exist_ok=True)
rnd, now = random.Random(7), time.time()
# id, name, address, share of the traffic
DEVICES = [(f"02:00:00:00:00:{i:02x}", n, f"192.168.1.{20 + i}", w) for i, (n, w) in enumerate(
    [("living-room-tv", 30), ("laptop-anna", 18), ("nas", 14), ("pixel-9", 9), ("console", 16), ("tablet", 5), ("work-laptop", 8), ("printer", .02), ("thermostat", .05), ("doorbell", 2)])]
SITES = [("video.example.com", 40, "203.0.113.10"), ("cdn.example.net", 18, "203.0.113.24"), ("updates.example.org", 9, "198.51.100.7"), ("www.example.com", 4, "203.0.113.80"), ("mail.example.org", 1, "198.51.100.25"),
         ("cloud.example.net", 12, "203.0.113.140"), ("music.example.com", 5, "198.51.100.61"), ("games.example.net", 16, "203.0.113.200"), ("a198-51-100-90.deploy.static.example.net", 2, "198.51.100.90"), ("", 1, "198.51.100.133")]
add = lambda a, b: [x + y for x, y in zip(a[:3], b)] + [[x + y for x, y in zip(a[3], b[3])]]
ZERO = [0, 0, 0, [0] * 4]
for back in range(39, -1, -1):
    lt = time.localtime(now - back * 86400)
    day, midnight = time.strftime("%Y-%m-%d", lt), time.mktime((lt.tm_year, lt.tm_mon, lt.tm_mday, 0, 0, 0, 0, 0, -1))
    if back in (17, 18):                               # the monitor was not running
        continue
    hours, dests, log = {}, {}, []
    for dev, _, ip, share in DEVICES:
        for h in range(24):
            load = .1 + 1.2 * math.exp(-((h - 20.5) / 2.8) ** 2) + .4 * math.exp(-((h - 10) / 3) ** 2)
            for _ in range(rnd.randint(1, 4)):
                start = midnight + h * 3600 + rnd.random() * 3000
                if start > now - 60:
                    continue
                name, weight, addr = rnd.choices(SITES, [s[1] for s in SITES])[0]
                down = int(share * weight * load * rnd.lognormvariate(0, .9) * 4e5)
                up, end = int(down * rnd.uniform(.01, .12)), min(now - 30, start + rnd.lognormvariate(5, 1.2))
                big = down > 2e6
                path = (0 if rnd.random() < .6 else 1 if rnd.random() < .8 else 2) if big else 3
                split = [0, 0, 0, down + up]
                if big:                                # the first packets are never offloaded
                    split[3] = int((down + up) * rnd.uniform(.001, .06))
                    split[path] = down + up - split[3]
                log.append([int(start), int(end), "udp" if rnd.random() < .4 else "tcp", dev, f"{ip}:{rnd.randint(32768, 60999)}", f"{addr}:443", name, ("hw", "part", "sw", "slow")[path], down, up, "", 2 if name.startswith("a198") else 0, split])
                hours.setdefault(dev, {})[h] = add(hours.get(dev, {}).get(h, ZERO), [down, up, 1, split])
                d = dests.setdefault(dev, {})
                d[name or addr] = add(d.get(name or addr, ZERO), [down, up, 1, split])
    with open(f"{out}/conn-{day}.log", "w") as f:
        f.writelines(json.dumps(e, separators=(",", ":")) + "\n" for e in sorted(log, key=lambda e: e[1]))
    with open(f"{out}/totals-{day}.json", "w") as f:
        json.dump({"hours": hours, "dests": dests}, f)
with open(f"{out}/open.json", "w") as f:
    json.dump({"day": time.strftime("%Y-%m-%d", time.localtime(now)), "open": [], "labels": {d: {"name": n, "ip": ip} for d, n, ip, _ in DEVICES}}, f)
