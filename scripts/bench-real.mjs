#!/usr/bin/env node
// Real-upstream benchmark: measures direct vs through-router latency and
// time-to-first-byte against a keyless public OpenAI-compatible endpoint
// (pollinations/openai-fast by default). Also exercises Anthropic /v1/messages.
//
// Usage: node scripts/bench-real.mjs [--requests 8] [--model pollinations/openai-fast]

import { spawn } from "node:child_process";
import path from "node:path";

const args = process.argv.slice(2);
const arg = (name, def) => {
  const i = args.indexOf(`--${name}`);
  return i !== -1 && args[i + 1] ? args[i + 1] : def;
};
const isWin = process.platform === "win32";
const bin = arg("bin", path.join("target", "release", isWin ? "9routerx-rs.exe" : "9routerx-rs"));
const requests = Number(arg("requests", "8"));
const model = arg("model", "pollinations/openai-fast");
const routerPort = Number(arg("port", "20212"));
const directUrl = "https://text.pollinations.ai/openai";
const prompt = "Reply with exactly the two words: hello world";

const child = spawn(bin, [], {
  env: { ...process.env, ROUTERX_HOST: "127.0.0.1", ROUTERX_PORT: String(routerPort), ROUTERX_API_KEYS: "" },
  stdio: ["ignore", "pipe", "pipe"],
});
let log = "";
child.stdout.on("data", (d) => (log += d));
child.stderr.on("data", (d) => (log += d));
const base = `http://127.0.0.1:${routerPort}`;
let ready = false;
for (let i = 0; i < 300; i++) {
  try {
    const r = await fetch(`${base}/health`);
    if (r.ok) {
      ready = true;
      break;
    }
  } catch {}
  await new Promise((r) => setTimeout(r, 20));
}
if (!ready) {
  console.error("router did not start", log);
  process.exit(1);
}

const post = async (url, payload, extraHeaders = {}) => {
  const t0 = performance.now();
  const res = await fetch(url, {
    method: "POST",
    headers: { "content-type": "application/json", ...extraHeaders },
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(`${res.status}: ${text.slice(0, 200)}`);
  }
  if (payload.stream) {
    const reader = res.body.getReader();
    let first = 0;
    let total = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!first) first = performance.now() - t0;
      total += value.byteLength;
    }
    return { total: performance.now() - t0, first: first || performance.now() - t0, bytes: total };
  }
  const json = await res.json();
  return { total: performance.now() - t0, first: performance.now() - t0, content: json.choices?.[0]?.message?.content?.slice(0, 60) ?? json.content?.[0]?.text?.slice(0, 60) };
};

const summarize = (rows) => {
  if (!rows.length) return { n: 0, error: "no successful requests" };
  const totals = rows.map((r) => r.total).sort((a, b) => a - b);
  const firsts = rows.map((r) => r.first).sort((a, b) => a - b);
  const median = (a) => a[Math.floor((a.length - 1) / 2)];
  return {
    n: rows.length,
    medianTotalMs: Number(median(totals).toFixed(1)),
    medianTtfbMs: Number(median(firsts).toFixed(1)),
    minTotalMs: Number(totals[0].toFixed(1)),
    maxTotalMs: Number(totals[totals.length - 1].toFixed(1)),
  };
};

const directPayload = {
  model: "openai-fast",
  messages: [{ role: "user", content: prompt }],
  max_tokens: 30,
};
const routedPayload = { ...directPayload, model: model };

const directNonStream = [];
const routedNonStream = [];
const directStream = [];
const routedStream = [];
let sample = "";
for (let i = 0; i < requests; i++) {
  try {
    const r = await post(directUrl, directPayload);
    directNonStream.push(r);
    sample = r.content || sample;
  } catch (e) {
    console.error("direct non-stream error", e.message);
  }
  try {
    const r = await post(`${base}/v1/chat/completions`, routedPayload);
    routedNonStream.push(r);
    if (r.content) sample = r.content;
  } catch (e) {
    console.error("routed non-stream error", e.message);
  }
  try {
    directStream.push(await post(directUrl, { ...directPayload, stream: true }));
  } catch (e) {
    console.error("direct stream error", e.message);
  }
  try {
    routedStream.push(await post(`${base}/v1/chat/completions`, { ...routedPayload, stream: true }));
  } catch (e) {
    console.error("routed stream error", e.message);
  }
}

let anthropicSample = null;
try {
  const r = await post(
    `${base}/v1/messages`,
    {
      model,
      max_tokens: 30,
      messages: [{ role: "user", content: prompt }],
    }
  );
  anthropicSample = { ok: true, text: r.content };
} catch (e) {
  anthropicSample = { ok: false, error: e.message };
}

console.log(
  JSON.stringify(
    {
      model,
      requests,
      nonStream: { direct: summarize(directNonStream), routed: summarize(routedNonStream) },
      stream: { direct: summarize(directStream), routed: summarize(routedStream) },
      anthropicMessagesPreview: anthropicSample,
      sampleContent: sample,
    },
    null,
    2
  )
);
child.kill();
