#!/usr/bin/env python3
"""Synthetic history for the README screenshots: 45 days for every series a running --demo has.
All data is made up. To retake the pictures:

  rpi4pro-cockpit --demo &                               # let it run for a few seconds
  docs/demo-history.py http://127.0.0.1:8996 > history.json
  docs/demo-connlog.py connlog
  rpi4pro-cockpit --demo --resolve --conn-log connlog --history-file history.json &   # instead of the first; wait 10 min to fill the live charts
  node docs/screenshots.mjs http://127.0.0.1:8996 docs/screenshots
"""
import json, math, random, sys, time, urllib.request, zlib

base = sys.argv[1]
get = lambda p: json.load(urllib.request.urlopen(base + p))
live = {k: sum(v for _, v in pts) / len(pts) for k, pts in get("/api/history").items() if pts}
# series that are only in the long tiers: from the state
board, wifi = get("/api/board"), get("/api/state")
for p in board["ports"]:
    live |= {f"port:{p['name']}:{k}": float(v or 0) for k, v in (("up", p["up"]), ("err", p["err_pm"]), ("drop", p["drop_pm"]))}
for d in board["disks"]:
    live |= {f"disk:{d['name']}:read": d["mb_s_read"], f"disk:{d['name']}:write": d["mb_s_write"]}
for c in board["offload"]["nft"]["counters"]:
    if c["series"]:
        live[c["series"]] = c["ppm"] if c["chain"] else c["mbps"] * 1e3
        if c["chain"]:
            live[c["series"].replace("nft:", "nftb:", 1)] = c["mbps"] * 1e3
for q in board["tc"]["qdiscs"]:
    if q["root"]:
        live |= {f"tc:{q['dev']}:drop": q["drop_pm"] or 0, f"tc:{q['dev']}:backlog": q["backlog"] / 1000}
live["flows:fill"] = 100 * board["offload"]["conntrack_count"] / board["offload"]["conntrack_max"]
for b in ("2.4G", "5G", "6G"):
    live[f"clients:{b}"] = sum(any(l["band"] == b for l in s["links"]) or any(r["iface"] == s["iface"] and r["band"] == b for r in wifi["radios"]) and not s["links"] for s in wifi["stations"])
live["clients:all"] = len(wifi["stations"])
LAN4_DOWN = time.time() - 5 * 3600
long_tier = lambda k: not (k.startswith("sta:") and (":l" in k or k.endswith(":sig")))
now = time.time()
OFF = (now - 3.2 * 86400, now - 3.0 * 86400)          # the monitor was not running


def factor(key, t):
    """Load over the day: quiet at night, a peak in the evening, more at the weekend; varies per series group."""
    group = ":".join(key.split(":")[:2])
    ph = zlib.crc32(group.encode()) % 100 / 100
    lt = time.localtime(t)
    h = lt.tm_hour + lt.tm_min / 60
    day = 0.15 + 0.35 * math.exp(-((h - 10 - 2 * ph) / 3) ** 2) + 0.9 * math.exp(-((h - 20.5 + ph) / 2.6) ** 2)
    if lt.tm_wday >= 5:
        day *= 1.3
    return day * (0.8 + 0.4 * math.sin(t / 5000 + 40 * ph) ** 2)


def value(key, mean, t, rnd):
    if key.startswith("port:") and key.endswith(":up"):
        return float(t < LAN4_DOWN) if key == "port:lan4:up" else mean
    if key == "port:lan3:err":                        # a bad cable that shows under load
        return max(0, factor(key, t) - .9) * 8
    if key.startswith("port:") and key.endswith(":err"):
        return 0
    if key.startswith("clients:"):
        away = not 8 <= time.localtime(t).tm_hour < 23
        return max(0, mean - 1) if away else mean
    if key.startswith(("agg:", "port:", "path:", "disk:", "nft:", "nftb:", "tc:")) or key.endswith((":tx", ":rx")) and key.startswith("sta:"):
        return mean * factor(key, t) * rnd.uniform(.75, 1.25)
    if key.startswith("chan:"):
        return min(95, mean * (0.6 + 0.7 * factor(key.rsplit(":", 1)[0], t)))
    if key.startswith("flows:") or key.startswith("board:cpu:") and not key.endswith("mhz"):
        return mean * (0.4 + 0.7 * factor("x:y", t)) * rnd.uniform(.9, 1.1)
    if key.startswith("board:temp"):
        return mean - 5 + 7 * factor("x:y", t) + rnd.uniform(-.6, .6)
    if key == "board:watts":
        return mean * (0.8 + 0.2 * factor("x:y", t)) + rnd.uniform(-.2, .2)
    if key.endswith(":snr"):
        return mean + rnd.uniform(-3, 2)
    return mean


tiers = []
for name, secs, span in (("1m", 60, 86400), ("10m", 600, 30 * 86400), ("1h", 3600, 45 * 86400)):
    series = {}
    end = int(now // secs)
    for key, mean in live.items():
        if not long_tier(key):
            continue
        rnd, runs = random.Random(key + name), []
        away = key.startswith("sta:") and zlib.crc32(key.split(":l")[0].rsplit(":", 1)[0].encode()) % 3 == 0
        for i in range(end - int(span / secs), end):
            t = (i + .5) * secs
            hour = time.localtime(t).tm_hour
            if OFF[0] < t < OFF[1] or away and not 8 <= hour < 23:
                continue
            v = round(value(key, mean, t, rnd), 3)
            peak = round(v * rnd.uniform(1.05, 1.5), 3) if key.startswith(("agg:", "sta:", "chan:", "disk:", "nft:", "nftb:", "tc:")) and not key.endswith(":snr") else round(v - 3, 3) if key.endswith(":snr") else v
            if key.startswith("chan:"):
                peak = min(98, peak)
            if not runs or runs[-1][0] + len(runs[-1][1]) != i:
                runs.append([i, [], []])
            runs[-1][1].append(v)
            runs[-1][2].append(peak)
        if runs:
            series[key] = runs
    tiers.append({"name": name, "secs": secs, "series": series, "open": {}})
events = [[OFF[1], "info", "system", "monitoring started: 3 radio(s), 4 station(s)"], [LAN4_DOWN, "warn", "port", "LAN 4 (lan4): link down"]]
stations = get("/api/history/meta")["stations"]
json.dump({"version": 2, "saved": now, "tiers": tiers, "events": events, "stations": stations}, sys.stdout)
