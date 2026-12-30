#!/usr/bin/env node
// Extracts the 9routerx provider registry, aliases, free-model catalog and
// per-provider model lists from the Go reference checkout into JSON files
// that are embedded in the Rust binary.
//
// Usage: node scripts/extract-catalog.mjs <path-to-9routerx-checkout> [out-dir]

import fs from "node:fs";
import path from "node:path";

const refDir = process.argv[2] || "9routerx-ref";
const outDir = process.argv[3] || "catalog";

const src = (rel) => fs.readFileSync(path.join(refDir, rel), "utf8");

function extractMapEntries(text, startMarker) {
  const start = text.indexOf(startMarker);
  if (start === -1) throw new Error(`marker not found: ${startMarker}`);
  const open = text.indexOf("{", start);
  let depth = 0;
  let i = open;
  const entries = new Map();
  let entryStart = -1;
  let entryKey = null;
  let inString = false;
  let inLineComment = false;
  let inBlockComment = false;
  for (; i < text.length; i++) {
    const c = text[i];
    const n = text[i + 1];
    if (inLineComment) {
      if (c === "\n") inLineComment = false;
      continue;
    }
    if (inBlockComment) {
      if (c === "*" && n === "/") {
        inBlockComment = false;
        i++;
      }
      continue;
    }
    if (inString) {
      if (c === "\\") i++;
      else if (c === '"') inString = false;
      continue;
    }
    if (c === "/" && n === "/") {
      inLineComment = true;
      i++;
      continue;
    }
    if (c === "/" && n === "*") {
      inBlockComment = true;
      i++;
      continue;
    }
    if (c === '"') {
      inString = true;
      continue;
    }
    if (c === "{") {
      depth++;
      if (depth === 2 && entryKey !== null) {
        entryStart = i;
      }
    } else if (c === "}") {
      if (depth === 2 && entryKey !== null && entryStart !== -1) {
        entries.set(entryKey, text.slice(entryStart + 1, i));
        entryKey = null;
        entryStart = -1;
      }
      depth--;
      if (depth === 0) break;
    } else if (depth === 1 && entryKey === null) {
      const rest = text.slice(i);
      const m = rest.match(/^\s*"((?:[^"\\]|\\.)*)"\s*:\s*\{/);
      if (m) {
        entryKey = m[1];
        // Move i to the '{' so the depth handler sees it.
        i += m[0].lastIndexOf("{") - 1;
      }
    }
  }
  return entries;
}

function strField(body, name) {
  const m = body.match(new RegExp(`\\b${name}:\\s*"((?:[^"\\\\]|\\\\.)*)"`));
  return m ? JSON.parse(`"${m[1]}"`) : undefined;
}
function boolField(body, name) {
  return new RegExp(`\\b${name}:\\s*true\\b`).test(body);
}
function staticHeaders(body) {
  const m = body.match(/StaticHeaders:\s*map\[string\]string\{([\s\S]*?)\}/);
  if (!m) return undefined;
  const out = {};
  const re = /"((?:[^"\\]|\\.)*)":\s*"((?:[^"\\]|\\.)*)"/g;
  let x;
  while ((x = re.exec(m[1]))) out[JSON.parse(`"${x[1]}"`)] = JSON.parse(`"${x[2]}"`);
  return Object.keys(out).length ? out : undefined;
}

// ---- KnownProviders (providers.go) ----
const providersSrc = src("internal/providers/providers.go");
const known = extractMapEntries(providersSrc, "var KnownProviders = map[string]ProviderConfig{");
const providers = {};
for (const [id, body] of known) {
  const p = {};
  const baseUrl = strField(body, "BaseURL");
  if (baseUrl) p.baseUrl = baseUrl;
  const authHeader = strField(body, "AuthHeader");
  if (authHeader) p.authHeader = authHeader;
  const authScheme = strField(body, "AuthScheme");
  if (authScheme) p.authScheme = authScheme;
  const defaultKey = strField(body, "DefaultAPIKey");
  if (defaultKey) p.defaultApiKey = defaultKey;
  if (boolField(body, "NoAuth")) p.noAuth = true;
  if (boolField(body, "AuthOptional")) p.authOptional = true;
  const format = strField(body, "Format");
  if (format) p.format = format;
  const headers = staticHeaders(body);
  if (headers) p.staticHeaders = headers;
  if (boolField(body, "UpstreamIsAnthropic")) p.upstreamIsAnthropic = true;
  if (boolField(body, "LocalByDesign")) p.localByDesign = true;
  if (boolField(body, "Hidden")) p.hidden = true;
  if (boolField(body, "PreserveCacheControl")) p.preserveCacheControl = true;
  const thinkingFormat = strField(body, "ThinkingFormat");
  if (thinkingFormat) p.thinkingFormat = thinkingFormat;
  providers[id] = p;
}

// ---- ProviderRegistry metadata (provider_registry.go) ----
const registrySrc = src("internal/providers/provider_registry.go");
const metaMap = extractMapEntries(registrySrc, "var ProviderRegistry = map[string]ProviderMeta{");
for (const [id, body] of metaMap) {
  const p = providers[id] || (providers[id] = {});
  const name = strField(body, "Name");
  if (name) p.name = name;
  const alias = strField(body, "Alias");
  if (alias) p.alias = alias;
  const cat = body.match(/Category:\s*Category(\w+)/);
  if (cat) p.category = cat[1].toLowerCase();
  const authType = strField(body, "AuthType");
  if (authType) p.authType = authType;
  const website = strField(body, "Website");
  if (website) p.website = website;
  const desc = strField(body, "Description");
  if (desc) p.description = desc;
  const hint = strField(body, "AuthHint");
  if (hint) p.authHint = hint;
  if (boolField(body, "NoAuth")) p.noAuth = true;
  if (boolField(body, "Hidden")) p.hidden = true;
  if (boolField(body, "PassthroughModels")) p.passthroughModels = true;
}

// ---- Aliases ----
const aliasSrc = src("internal/providers/aliases.go");
const aliases = {};
{
  const start = aliasSrc.indexOf("var ProviderAliasMap = map[string]string{");
  const end = aliasSrc.indexOf("\n}", start);
  const block = aliasSrc.slice(start, end);
  const re = /"((?:[^"\\]|\\.)*)":\s*"((?:[^"\\]|\\.)*)"/g;
  let m;
  while ((m = re.exec(block))) aliases[m[1]] = m[2];
}

// ---- Free catalog ----
const freeSrc = src("internal/providers/freemodels.go");
const regimeNames = {
  regimeRecurringDaily: "recurring-daily",
  regimeRecurringMonthly: "recurring-monthly",
  regimeRecurringCredit: "recurring-credit",
  regimeRecurringUncapped: "recurring-uncapped",
  regimeOneTimeInitial: "one-time-initial",
  regimeKeyless: "keyless",
  regimeDiscontinued: "discontinued",
};
const freeModels = [];
{
  const start = freeSrc.indexOf("var freeModelCatalog = []freeBudget{");
  const end = freeSrc.indexOf("\n}", start);
  const block = freeSrc.slice(start, end);
  const re = /\{"((?:[^"\\]|\\.)*)",\s*"((?:[^"\\]|\\.)*)",\s*(regime\w+),\s*"((?:[^"\\]|\\.)*)"\}/g;
  let m;
  while ((m = re.exec(block))) {
    const regime = regimeNames[m[3]] || m[3];
    if (regime === "discontinued") continue;
    freeModels.push({
      provider: m[1],
      model: m[2],
      regime,
      ...(m[4] ? { display: m[4] } : {}),
    });
  }
}

// ---- Per-provider model lists ----
const modelsSrc = src("internal/providers/registry_models.go");
const providerModels = {};
{
  const start = modelsSrc.indexOf("var ProviderModels = map[string][]string{");
  const end = modelsSrc.indexOf("\n}", start);
  const block = modelsSrc.slice(start, end);
  const re = /^\t"((?:[^"\\]|\\.)*)":\s*\{([^}]*)\},/gm;
  let m;
  while ((m = re.exec(block))) {
    const ids = [];
    const sre = /"((?:[^"\\]|\\.)*)"/g;
    let s;
    while ((s = sre.exec(m[2]))) ids.push(s[1]);
    if (ids.length) providerModels[m[1]] = ids;
  }
}

fs.mkdirSync(outDir, { recursive: true });
const write = (name, data) => {
  const file = path.join(outDir, name);
  fs.writeFileSync(file, JSON.stringify(data, null, 1) + "\n");
  return file;
};
write("providers.json", providers);
write("aliases.json", aliases);
write("free_models.json", freeModels);
write("provider_models.json", providerModels);

const keyless = freeModels.filter((f) => f.regime === "keyless").length;
const freeProviders = new Set(freeModels.map((f) => f.provider)).size;
console.log(
  `providers=${Object.keys(providers).length} aliases=${Object.keys(aliases).length} freeModels=${freeModels.length} freeProviders=${freeProviders} keyless=${keyless} providerModels=${Object.keys(providerModels).length}`
);
