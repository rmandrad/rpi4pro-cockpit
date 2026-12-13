// Takes every screenshot of the README with headless Chrome. usage: node screenshots.mjs http://127.0.0.1:PORT OUTDIR [name ...]
import {spawn} from "node:child_process";
import fs from "node:fs"; import os from "node:os"; import path from "node:path";
const [,, base, out, ...only] = process.argv, port = 9333, prof = fs.mkdtempSync(path.join(os.tmpdir(), "shots-"));
const chrome = spawn(process.env.CHROME || "google-chrome-stable", ["--headless=new", "--remote-debugging-port=" + port, "--user-data-dir=" + prof, "--no-first-run", "--hide-scrollbars", "about:blank"], {stdio: "ignore"});
const sleep = ms => new Promise(r => setTimeout(r, ms));
let pages;
for (let i = 0; i < 50 && !pages; i++) { await sleep(200); pages = await fetch(`http://127.0.0.1:${port}/json`).then(r => r.json()).catch(() => null); }
const ws = new WebSocket(pages.find(t => t.type === "page").webSocketDebuggerUrl);
await new Promise(r => ws.onopen = r);
let id = 0, bad = 0; const wait = new Map();
ws.onmessage = m => {
  const d = JSON.parse(m.data);
  if (d.id) wait.get(d.id)(d.result ?? d);
  else if (d.method === "Runtime.exceptionThrown" || d.method === "Log.entryAdded") { bad++; console.log("browser:", JSON.stringify(d.params).slice(0, 400)); }
};
const cdp = (method, params = {}) => new Promise(r => { wait.set(++id, r); ws.send(JSON.stringify({id, method, params})); });
const js = async e => (await cdp("Runtime.evaluate", {expression: e, returnByValue: true})).result?.value;
await cdp("Runtime.enable"); await cdp("Log.enable"); await cdp("Page.enable");
// [file, tab, {from, to: selectors that bound the picture, act: script, dark, width, range (of the Now side), board / hist (choices of the board / Wi-Fi history), hover}]
const card = t => `[...document.querySelectorAll("section,.card")].find(e => e.offsetParent && e.querySelector(":scope > h2")?.textContent.startsWith("${t}"))`;
const shots = [
  ["overview", "overview", {range: 1}],
  ["overview-dark", "overview", {range: 1, dark: 1}],
  ["overview-phone", "overview", {range: 1, width: 400, max: 1500}],
  ["overview-history", "overview/history", {board: {range: 2, peaks: true}}],
  ["ports", "ports", {range: 1}],
  ["ports-history", "ports/history", {board: {range: 1, peaks: true}}],
  ["wifi", "live", {to: card("Stations")}],
  ["wifi-station", "live", {act: `document.querySelector("tr.sta").click()`, from: card("Stations"), to: card("Stations")}],
  ["wifi-planner", "live", {from: card("Channel planner"), to: card("Channel planner")}],
  ["wifi-airtime-hardware", "live", {from: card("Airtime fairness")}],
  ["wifi-history", "live/history", {hist: {range: 2, group: "sta", peaks: true}, max: 1500}],
  ["wifi-history-band", "live/history", {hist: {range: 2, group: "band", peaks: true}, hover: 1, max: 700}],
  ["wifi-history-patterns", "live/history", {hist: {range: 2, group: "band", peaks: true}, from: card("Channel load")}],
  ["system-offload", "system", {range: 1, to: `document.getElementById("offl")`}],
  ["system-connections", "system", {act: `document.querySelector("#connPath [data-path=hw]").click()`, from: card("Connections"), to: card("Connections"), max: 900}],
  ["system-hardware", "system", {range: 1, from: card("Expansion slots")}],
  ["system-history", "system/history", {board: {range: 2, peaks: true}, to: `document.querySelector("#system-history [data-r=charts]")`}],
  ["system-connection-log", "system/history", {act: `document.querySelectorAll("#connHist [data-c=range] button")[2].click()`, from: `document.getElementById("connHist")`, to: `document.getElementById("connHist")`, max: 1250}],
];
for (const [file, tab, o] of shots) {
  if (only.length && !only.includes(file)) continue;
  const width = o.width || 1280;
  await cdp("Emulation.setDeviceMetricsOverride", {width, height: 900, deviceScaleFactor: 1, mobile: width < 500});
  await cdp("Emulation.setEmulatedMedia", {features: [{name: "prefers-color-scheme", value: o.dark ? "dark" : "light"}]});
  await cdp("Page.navigate", {url: base + "/?a"}); await sleep(500);
  await js(`localStorage.setItem("cockpit:range", ${o.range || 0}); localStorage.setItem("cockpit:ui:board", ${JSON.stringify(JSON.stringify(o.board || {}))}); localStorage.setItem("cockpit:ui:history", ${JSON.stringify(JSON.stringify(o.hist || {}))})`);
  await cdp("Page.navigate", {url: `${base}/?${file}#${tab}`}); await sleep(4500);
  if (o.act) { await js(o.act); await sleep(2500); }
  const box = JSON.parse(await js(`(() => { const a = ${o.from || "null"}, b = ${o.to || "null"}, y = scrollY;
    return JSON.stringify({top: a ? a.getBoundingClientRect().top + y - 10 : 0, bottom: b ? b.getBoundingClientRect().bottom + y + 10 : document.documentElement.scrollHeight, wide: document.documentElement.scrollWidth > innerWidth, err: document.getElementById("errors").innerText}); })()`));
  if (box.wide || box.err) { bad++; console.log(file, "overflow or error:", box); }
  if (o.hover) {
    const r = JSON.parse(await js(`(() => { const r = [...document.querySelectorAll("canvas.chart")].find(c => c.offsetParent).getBoundingClientRect(); return JSON.stringify([r.left + r.width * .62, r.top + r.height / 2]); })()`));
    await cdp("Input.dispatchMouseEvent", {type: "mouseMoved", x: r[0], y: r[1]}); await sleep(400);
  }
  const height = Math.min(box.bottom - box.top, o.max || 2600);
  const s = await cdp("Page.captureScreenshot", {captureBeyondViewport: !o.hover, clip: {x: 0, y: box.top, width, height, scale: 1}});
  fs.writeFileSync(path.join(out, file + ".png"), Buffer.from(s.data, "base64"));
  console.log(file, Math.round(height));
}
ws.close(); chrome.kill(); await sleep(500); fs.rmSync(prof, {recursive: true, force: true});
process.exit(bad ? 1 : 0);
