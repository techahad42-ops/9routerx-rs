#!/usr/bin/env node
// Benchmarks the compiled router against a local mock upstream:
// startup time, idle/loaded RSS, non-stream and stream latency/throughput,
// and the extra overhead the router adds compared to calling the mock directly.
//
// Usage: node scripts/bench.mjs [--bin path] [--requests 300] [--concurrency 16]

import http from "node:http";
import { spawn, execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const args = process.argv.slice(2);
const arg = (name, def) => {
  const i = args.indexOf(`--${name}`);
  return i !== -1 && args[i + 1] ? args[i + 1] : def;
};
const isWin = process.platform === "win32";
const bin = arg("bin", path.join("target", "release", isWin ? "9routerx-rs.exe" : "9routerx-rs"));
const requests = Number(arg("requests", "300"));
const concurrency = Number(arg("concurrency", "16"));
const routerPort = Number(arg("port", "20199"));
const mockPort = Number(arg("mock-port", "20198"));

function rssKb(pid) {
  try {
    if (isWin) {
      const out = execFileSync(
        "powershell",
        ["-NoProfile", "-Command", `(Get-Process -Id ${pid}).WorkingSet64`],
        { encoding: "utf8" }
      ).trim();
      return Math.round(Number(out) / 1024);
    }
    if (process.platform === "linux") {
      const status = fs.readFileSync(`/proc/${pid}/status`, "utf8");
      const m = status.match(/VmRSS:\s+(\d+)/);
      return m ? Number(m[1]) : 0;
    }
    const out = execFileSync("ps", ["-o", "rss=", "-p", String(pid)], { encoding: "utf8" }).trim();
    return Number(out) || 0;
  } catch {
    return 0;
  }
}

const completion = JSON.stringify({
  id: "chatcmpl-bench",
  object: "chat.completion",
  created: 1798700000,
  model: "bench-model",
  choices: [
    { index: 0, message: { role: "assistant", content: "hello from bench upstream" }, finish_reason: "stop" },
  ],
  usage: { prompt_tokens: 12, completion_tokens: 8, total_tokens: 20 },
});
const sseChunks = [
  'data: {"id":"b1","choices":[{"index":0,"delta":{"role":"assistant"}}]}\n\n',
  'data: {"id":"b1","choices":[{"index":0,"delta":{"content":"Hello"}}]}\n\n',
  'data: {"id":"b1","choices":[{"index":0,"delta":{"content":" world"}}]}\n\n',
  'data: {"id":"b1","choices":[{"index":0,"delta":{"content":"!"}}]}\n\n',
  'data: {"id":"b1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n',
  "data: [DONE]\n\n",
];

const mock = http.createServer((req, res) => {
  let body = "";
  req.on("data", (c) => (body += c));
  req.on("end", () => {
    let parsed = {};
    try {
      parsed = JSON.parse(body);
    } catch {}
    if (parsed.stream) {
      res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
      let i = 0;
      const tick = () => {
        if (i >= sseChunks.length) {
          res.end();
          return;
        }
        res.write(sseChunks[i++]);
        setImmediate(tick);
      };
      tick();
    } else {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(completion);
    }
  });
});
await new Promise((resolve) => mock.listen(mockPort, "127.0.0.1", resolve));

const extraProviders = [
  {
    id: "bench",
    baseUrl: `http://127.0.0.1:${mockPort}/v1/chat/completions`,
    models: ["bench-model"],
    noAuth: true,
  },
];
const started = Date.now();
const child = spawn(bin, [], {
  env: {
    ...process.env,
    ROUTERX_HOST: "127.0.0.1",
    ROUTERX_PORT: String(routerPort),
    ROUTERX_EXTRA_PROVIDERS: JSON.stringify(extraProviders),
    ROUTERX_API_KEYS: "",
  },
  stdio: ["ignore", "pipe", "pipe"],
});
let routerLog = "";
child.stdout.on("data", (d) => (routerLog += d.toString()));
child.stderr.on("data", (d) => (routerLog += d.toString()));

const base = `http://127.0.0.1:${routerPort}`;
let readyMs = -1;
for (let i = 0; i < 400; i++) {
  try {
    const r = await fetch(`${base}/health`);
    if (r.ok) {
      readyMs = Date.now() - started;
      break;
    }
  } catch {}
  await new Promise((r) => setTimeout(r, 10));
}
if (readyMs < 0) {
  console.error("router failed to start\n", routerLog);
  child.kill();
  mock.close();
  process.exit(1);
}
const idleRss = rssKb(child.pid);
const binBytes = fs.statSync(bin).size;

async function timedRequest(url, payload) {
  const t0 = performance.now();
  const res = await fetch(url, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(payload),
  });
  if (payload.stream) {
    const reader = res.body.getReader();
    let first = 0;
    let bytes = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!first) first = performance.now() - t0;
      bytes += value.byteLength;
    }
    return { total: performance.now() - t0, first, bytes };
  }
  await res.arrayBuffer();
  return { total: performance.now() - t0, first: 0 };
}

function percentile(sorted, p) {
  const idx = Math.min(sorted.length - 1, Math.floor((sorted.length - 1) * p));
  return sorted[idx];
}

async function load(url, payload, n, c) {
  const lat = [];
  let next = 0;
  const t0 = performance.now();
  const workers = Array.from({ length: c }, async () => {
    while (next < n) {
      const i = next++;
      lat.push(await timedRequest(url, payload));
    }
  });
  await Promise.all(workers);
  const elapsed = (performance.now() - t0) / 1000;
  const totals = lat.map((x) => x.total).sort((a, b) => a - b);
  const firsts = lat.map((x) => x.first).filter((x) => x > 0).sort((a, b) => a - b);
  const out = {
    requests: n,
    concurrency: c,
    seconds: Number(elapsed.toFixed(3)),
    rps: Number((n / elapsed).toFixed(1)),
    p50ms: Number(percentile(totals, 0.5).toFixed(2)),
    p95ms: Number(percentile(totals, 0.95).toFixed(2)),
    p99ms: Number(percentile(totals, 0.99).toFixed(2)),
    meanMs: Number((totals.reduce((a, b) => a + b, 0) / totals.length).toFixed(2)),
  };
  if (firsts.length) {
    out.ttftP50ms = Number(percentile(firsts, 0.5).toFixed(2));
    out.ttftP95ms = Number(percentile(firsts, 0.95).toFixed(2));
  }
  return out;
}

// Warm up the router's upstream connection pool.
for (let i = 0; i < 5; i++) {
  await timedRequest(`${base}/v1/chat/completions`, {
    model: "bench/bench-model",
    messages: [{ role: "user", content: "warmup" }],
  });
}

const payload = {
  model: "bench/bench-model",
  messages: [
    { role: "system", content: "You are a helpful assistant." },
    { role: "user", content: "Hello there, benchmark request." },
  ],
};
const direct = await load(`http://127.0.0.1:${mockPort}/v1/chat/completions`, payload, requests, concurrency);
const routed = await load(`${base}/v1/chat/completions`, payload, requests, concurrency);
const loadedRss = rssKb(child.pid);
const streamPayload = { ...payload, stream: true };
const routedStream = await load(`${base}/v1/chat/completions`, streamPayload, Math.min(requests, 100), concurrency);

const result = {
  binary: { path: bin, bytes: binBytes, mb: Number((binBytes / 1048576).toFixed(2)) },
  startupMs: readyMs,
  rssKb: { idle: idleRss, loaded: loadedRss, idleMb: Number((idleRss / 1024).toFixed(1)), loadedMb: Number((loadedRss / 1024).toFixed(1)) },
  nonStreamDirect: direct,
  nonStreamRouted: routed,
  overheadMeanMs: Number((routed.meanMs - direct.meanMs).toFixed(2)),
  streamRouted: routedStream,
};

console.log(JSON.stringify(result, null, 2));

child.kill();
mock.close();
