#!/usr/bin/env node
// Chạy một Postman collection (v2.1) và in raw request/response của từng
// request ra màn hình, đồng thời ghi ra file log. Không kiểm tra, không so
// sánh: chỉ gửi và in đúng những gì đi và về. Chỉ cần Node, không cài gì thêm.
//
//   node run-collection.mjs                               # cả collection
//   node run-collection.mjs --folder "03 Issues"          # một hoặc nhiều folder
//   node run-collection.mjs --request "Create issue A"    # một request
//   node run-collection.mjs --list                        # liệt kê request
//
// Mặc định đọc remote-server.postman_collection.json và environment
// remote-server-token.postman_environment.json (nếu có, không thì
// remote-server-local...). Log ghi vào logs/<thời điểm>/.
//
// Script Postman (pre-request, test) vẫn được chạy, nhưng chỉ để lưu biến
// (id, token...) cho request sau. pm.test / pm.expect không làm gì, lỗi trong
// script chỉ được ghi chú lại, request vẫn được gửi.

import { createHash, randomUUID } from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import https from 'node:https';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));

// ------------------------------------------------------------------ args
function parseArgs(argv) {
  const args = { folders: [], requests: [], skip: [], vars: {}, list: false, quiet: false, saveEnv: undefined, raw: false };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const next = () => {
      if (i + 1 >= argv.length) fail(`${a} cần một giá trị`);
      return argv[++i];
    };
    switch (a) {
      case '-c': case '--collection': args.collection = next(); break;
      case '-e': case '--env': args.env = next(); break;
      case '-f': case '--folder': args.folders.push(next()); break;
      case '-r': case '--request': args.requests.push(next()); break;
      case '-x': case '--skip': args.skip.push(next()); break;
      case '-o': case '--out': args.out = next(); break;
      case '--var': {
        const [k, ...v] = next().split('=');
        args.vars[k] = v.join('=');
        break;
      }
      case '--timeout': args.timeout = Number(next()); break;
      case '-q': case '--quiet': args.quiet = true; break;
      case '--save-env': args.saveEnv = true; break;
      case '--no-save-env': args.saveEnv = false; break;
      case '--list': args.list = true; break;
      case '--raw': args.raw = true; break;
      case '-h': case '--help': usage(0); break;
      default: fail(`Không hiểu tham số: ${a}`);
    }
  }
  return args;
}

function usage(code) {
  console.log(`Cách dùng: node run-collection.mjs [tuỳ chọn]

  -c, --collection <file>  file collection (mặc định remote-server.postman_collection.json)
  -e, --env <file>         file environment (mặc định file token nếu có)
  -f, --folder <tên>       chỉ chạy folder này (lặp lại được)
  -r, --request <tên>      chỉ chạy request này (lặp lại được)
  -x, --skip <tên>         bỏ qua request này, vd "Logout" (lặp lại được)
      --var key=value      đặt biến, ưu tiên hơn environment
  -o, --out <thư mục>      nơi ghi log (mặc định logs/<thời điểm>)
      --timeout <ms>       timeout mỗi request (mặc định 30000)
  -q, --quiet              không in raw ra màn hình, chỉ ghi file log
      --save-env           ghi biến environment đã đổi (vd token mới) lại vào file env;
                           mặc định bật khi dùng file token, vì refresh_token đổi sau mỗi lần làm mới
      --no-save-env        không ghi lại file env
      --raw                in body đúng byte gốc, không định dạng lại JSON
      --list               chỉ liệt kê request, không gửi`);
  process.exit(code);
}

function fail(msg) {
  console.error(msg);
  process.exit(2);
}

// ------------------------------------------------------------------ variables
class VarScope {
  constructor(entries = []) {
    this.map = new Map();
    for (const e of entries) if (e.enabled !== false) this.map.set(e.key, e.value ?? '');
  }
  get(k) { return this.map.get(k); }
  set(k, v) { this.map.set(k, v); }
  unset(k) { this.map.delete(k); }
  has(k) { return this.map.has(k); }
  clear() { this.map.clear(); }
  toObject() { return Object.fromEntries(this.map); }
}

// Thứ tự ưu tiên như Postman: local > data(--var) > environment > collection > globals.
// Giá trị rỗng ở scope cao không che giá trị có thật ở scope thấp hơn.
class Vars {
  constructor(collection, environment, data) {
    this.globals = new VarScope();
    this.collection = collection;
    this.environment = environment;
    this.data = data;
    this.local = new VarScope();
  }
  scopes() {
    return [this.local, this.data, this.environment, this.collection, this.globals];
  }
  get(k) {
    for (const s of this.scopes()) {
      const v = s.get(k);
      if (v !== undefined && v !== '') return v;
    }
    return this.scopes().find((s) => s.has(k))?.get(k);
  }
  replaceIn(text) {
    if (typeof text !== 'string') return text;
    // Lặp vài lần để biến lồng nhau ("{{base_url}}/x") cũng được thay.
    for (let i = 0; i < 5; i++) {
      const out = text.replace(/\{\{([^{}]+)\}\}/g, (m, name) => {
        const dyn = dynamicVar(name.trim());
        if (dyn !== undefined) return dyn;
        const v = this.get(name.trim());
        return v === undefined || v === null ? m : String(v);
      });
      if (out === text) return out;
      text = out;
    }
    return text;
  }
}

function dynamicVar(name) {
  switch (name) {
    case '$guid': case '$randomUUID': return randomUUID();
    case '$timestamp': return String(Math.floor(Date.now() / 1000));
    case '$isoTimestamp': return new Date().toISOString();
    case '$randomInt': return String(Math.floor(Math.random() * 1001));
    default: return undefined;
  }
}

// ------------------------------------------------------------------ collection walking
function* walk(items, parents = []) {
  for (const it of items) {
    if (Array.isArray(it.item)) yield* walk(it.item, [...parents, it]);
    else yield { item: it, parents };
  }
}

function scriptsOf(node, listen) {
  return (node?.event ?? [])
    .filter((e) => e.listen === listen && e.disabled !== true)
    .map((e) => {
      const exec = e.script?.exec ?? [];
      return Array.isArray(exec) ? exec.join('\n') : String(exec);
    })
    .filter((s) => s.trim());
}

function effectiveAuth(collection, parents, item) {
  for (const node of [item.request, ...[...parents].reverse(), collection]) {
    if (node?.auth?.type && node.auth.type !== 'inherit') return node.auth;
  }
  return null;
}

function authParam(auth, key) {
  const list = auth?.[auth.type];
  if (Array.isArray(list)) return list.find((p) => p.key === key)?.value;
  return list?.[key];
}

function rawUrl(url) {
  if (typeof url === 'string') return url;
  if (url?.raw) return url.raw;
  const host = Array.isArray(url?.host) ? url.host.join('.') : url?.host ?? '';
  const p = Array.isArray(url?.path) ? url.path.join('/') : url?.path ?? '';
  const q = (url?.query ?? []).filter((x) => !x.disabled).map((x) => `${x.key}=${x.value ?? ''}`);
  return `${url?.protocol ? url.protocol + '://' : ''}${host}${p ? '/' + p : ''}${q.length ? '?' + q.join('&') : ''}`;
}

// ------------------------------------------------------------------ scripts
const CryptoJS = {
  SHA256: (msg) => ({ toString: () => createHash('sha256').update(String(msg)).digest('hex') }),
  MD5: (msg) => ({ toString: () => createHash('md5').update(String(msg)).digest('hex') }),
  enc: { Hex: 'hex', Base64: 'base64', Utf8: 'utf8' },
};

// pm.expect(...) và pm.response.to... không kiểm tra gì: mọi thuộc tính và
// lời gọi đều trả lại chính nó, nên chuỗi kiểu chai nào cũng chạy qua được.
const noCheck = new Proxy(function () {}, {
  get: (_, prop) => (prop === Symbol.toPrimitive ? () => '' : noCheck),
  apply: () => noCheck,
});

function makeContext(vars, request, response, notes, side) {
  const scope = (s) => ({
    get: (k) => s.get(k),
    set: (k, v) => s.set(k, v),
    unset: (k) => s.unset(k),
    has: (k) => s.has(k),
    clear: () => s.clear(),
    toObject: () => s.toObject(),
    replaceIn: (t) => vars.replaceIn(t),
  });
  const pm = {
    info: { requestName: request.name, eventName: response ? 'test' : 'prerequest' },
    variables: {
      get: (k) => vars.get(k),
      set: (k, v) => vars.local.set(k, v),
      has: (k) => vars.get(k) !== undefined,
      replaceIn: (t) => vars.replaceIn(t),
    },
    collectionVariables: scope(vars.collection),
    environment: scope(vars.environment),
    globals: scope(vars.globals),
    request: {
      name: request.name,
      method: request.method,
      url: { toString: () => request.url },
      headers: request.headers,
      body: request.body,
      auth: request.auth,
    },
    // Chạy thân pm.test để những lệnh lưu biến bên trong vẫn có tác dụng,
    // nhưng bỏ qua kết quả.
    test: (_name, fn) => {
      try {
        fn();
      } catch {
        /* không kiểm tra */
      }
    },
    expect: () => noCheck,
    // Request phụ do script gửi (vd làm mới token). Raw của nó cũng được ghi log.
    sendRequest: (req, cb) => {
      const p = sendFromScript(req, vars, side).then(
        (res) => cb?.(null, res),
        (err) => cb?.(err, null)
      );
      side.pending.push(p);
      return p;
    },
  };
  pm.test.skip = () => {};
  if (response) {
    const text = () => response.body.toString('utf8');
    pm.response = {
      code: response.status,
      status: response.statusMessage,
      responseTime: response.ms,
      headers: { get: (k) => response.headers[k.toLowerCase()], toObject: () => ({ ...response.headers }) },
      text,
      json: () => JSON.parse(text()),
      to: noCheck,
    };
  }
  const con = {};
  for (const level of ['log', 'info', 'warn', 'error', 'debug']) {
    con[level] = (...a) =>
      notes.push(`console.${level}: ` + a.map((x) => (typeof x === 'string' ? x : JSON.stringify(x))).join(' '));
  }
  return { pm, console: con, CryptoJS, setTimeout, Buffer, URL, URLSearchParams, atob, btoa };
}

async function runScripts(sources, ctx, label, notes, side) {
  for (const src of sources) {
    try {
      vm.runInNewContext(src, { ...ctx }, { timeout: 5000, filename: label });
    } catch (err) {
      notes.push(`script ${label}: ${err.message}`);
    }
    // Đợi pm.sendRequest xong (callback có thể gửi thêm request) như Postman.
    while (side.pending.length) {
      const batch = side.pending.splice(0);
      await Promise.allSettled(batch);
    }
  }
}

// pm.sendRequest nhận chuỗi URL hoặc object kiểu Postman.
async function sendFromScript(req, vars, side) {
  const spec = typeof req === 'string' ? { url: req } : req;
  const method = (spec.method ?? 'GET').toUpperCase();
  const url = vars.replaceIn(typeof spec.url === 'string' ? spec.url : rawUrl(spec.url));
  const headers = {};
  const hs = spec.header ?? spec.headers ?? {};
  if (Array.isArray(hs)) for (const h of hs) headers[h.key] = vars.replaceIn(h.value ?? '');
  else for (const [k, v] of Object.entries(hs)) headers[k] = vars.replaceIn(String(v));
  let body;
  if (spec.body?.mode === 'raw') body = Buffer.from(vars.replaceIn(spec.body.raw ?? ''), 'utf8');
  if (body) headers['Content-Length'] = String(body.length);
  const parts = [Buffer.from(`\n>>> request phụ (pm.sendRequest)\n`)];
  let res;
  try {
    res = await send({ method, url, headers, body }, side.timeout);
  } catch (err) {
    parts.push(Buffer.from(buildRawRequestHead(method, url, headers)));
    if (body) parts.push(beautifyBody(body, headers), Buffer.from('\n'));
    parts.push(Buffer.from(`\n<<< không có response: ${err.message}\n`));
    side.parts.push(...parts);
    throw err;
  }
  parts.push(Buffer.from(res.rawRequestHead ?? buildRawRequestHead(method, url, headers)));
  if (body) parts.push(beautifyBody(body, headers), Buffer.from('\n'));
  parts.push(
    Buffer.from(`\n<<< response phụ (${res.ms} ms)\n`),
    Buffer.from(rawResponseHead(res)),
    beautifyBody(res.body, res.headers),
    Buffer.from('\n')
  );
  side.parts.push(...parts);
  const text = () => res.body.toString('utf8');
  return {
    code: res.status,
    status: res.statusMessage,
    responseTime: res.ms,
    headers: { get: (k) => res.headers[k.toLowerCase()], toObject: () => ({ ...res.headers }) },
    text,
    json: () => JSON.parse(text()),
  };
}

// ------------------------------------------------------------------ HTTP (raw)
function send({ method, url, headers, body }, timeout) {
  return new Promise((resolve, reject) => {
    const u = new URL(url);
    const mod = u.protocol === 'https:' ? https : http;
    const started = Date.now();
    const req = mod.request(u, { method, headers, timeout }, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () =>
        resolve({
          rawRequestHead: req._header ?? null, // đúng phần đầu Node đã gửi lên socket
          status: res.statusCode,
          statusMessage: res.statusMessage,
          httpVersion: res.httpVersion,
          rawHeaders: res.rawHeaders,
          headers: res.headers,
          body: Buffer.concat(chunks),
          ms: Date.now() - started,
        })
      );
      res.on('error', reject);
    });
    req.on('timeout', () => req.destroy(new Error(`timeout sau ${timeout} ms`)));
    req.on('error', reject);
    if (body !== undefined && method !== 'GET' && method !== 'HEAD') req.write(body);
    req.end();
  });
}

// ------------------------------------------------------------------ beautify JSON
let BEAUTIFY = true;

function headerValue(headers, name) {
  if (!headers) return undefined;
  const key = Object.keys(headers).find((k) => k.toLowerCase() === name);
  const v = key === undefined ? undefined : headers[key];
  return Array.isArray(v) ? v.join(', ') : v;
}

// Body là JSON (theo Content-Type, hoặc đọc được như JSON) thì in thụt lề 2
// dấu cách; còn lại (text, zip, rỗng...) giữ nguyên từng byte. Header như
// Content-Length vẫn là của body gốc, không phải body đã định dạng.
function beautifyBody(buf, headers) {
  if (!BEAUTIFY || !buf || buf.length === 0) return buf;
  const type = String(headerValue(headers, 'content-type') ?? '').toLowerCase();
  const text = buf.toString('utf8');
  const looksJson = /^\s*[[{]/.test(text);
  if (!type.includes('json') && !looksJson) return buf;
  try {
    return Buffer.from(JSON.stringify(JSON.parse(text), null, 2), 'utf8');
  } catch {
    return buf;
  }
}

function buildRawRequestHead(method, url, headers) {
  const u = new URL(url);
  const lines = [`${method} ${u.pathname}${u.search} HTTP/1.1`, `Host: ${u.host}`];
  for (const [k, v] of Object.entries(headers)) lines.push(`${k}: ${v}`);
  return lines.join('\r\n') + '\r\n\r\n';
}

function rawResponseHead(res) {
  const lines = [`HTTP/${res.httpVersion} ${res.status} ${res.statusMessage}`];
  for (let i = 0; i < res.rawHeaders.length; i += 2) lines.push(`${res.rawHeaders[i]}: ${res.rawHeaders[i + 1]}`);
  return lines.join('\r\n') + '\r\n\r\n';
}

// ------------------------------------------------------------------ main
function loadJson(file) {
  try {
    return JSON.parse(fs.readFileSync(file, 'utf8'));
  } catch (err) {
    fail(`Không đọc được ${file}: ${err.message}`);
  }
}

function safeName(s) {
  return s.replace(/[^\p{L}\p{N}._-]+/gu, '-').replace(/^-+|-+$/g, '').slice(0, 80);
}

function stamp() {
  const d = new Date();
  const p = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}`;
}

function buildBody(r) {
  if (r.body?.mode === 'raw') return r.body.raw ?? '';
  if (r.body?.mode === 'urlencoded') {
    return (r.body.urlencoded ?? [])
      .filter((x) => !x.disabled)
      .map((x) => `${encodeURIComponent(x.key)}=${encodeURIComponent(x.value ?? '')}`)
      .join('&');
  }
  return undefined;
}

// Ghi biến environment (token mới, refresh_token đã xoay vòng) lại vào file.
function writeEnv(envFile, envJson, vars) {
  const known = new Set((envJson.values ?? []).map((v) => v.key));
  const values = (envJson.values ?? []).map((v) =>
    vars.environment.has(v.key) ? { ...v, value: vars.environment.get(v.key) } : v
  );
  for (const [key, value] of Object.entries(vars.environment.toObject())) {
    if (!known.has(key)) values.push({ key, value, type: 'default', enabled: true });
  }
  fs.writeFileSync(envFile, JSON.stringify({ ...envJson, values }, null, 2) + '\n');
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  BEAUTIFY = !args.raw;
  const collectionFile = path.resolve(args.collection ?? path.join(HERE, 'remote-server.postman_collection.json'));
  const tokenEnv = path.join(HERE, 'remote-server-token.postman_environment.json');
  const envFile = args.env
    ? path.resolve(args.env)
    : fs.existsSync(tokenEnv)
      ? tokenEnv
      : path.join(HERE, 'remote-server-local.postman_environment.json');

  const collection = loadJson(collectionFile);
  const envJson = fs.existsSync(envFile) ? loadJson(envFile) : { values: [] };
  const vars = new Vars(
    new VarScope(collection.variable ?? []),
    new VarScope(envJson.values ?? []),
    new VarScope(Object.entries(args.vars).map(([key, value]) => ({ key, value })))
  );

  const all = [...walk(collection.item ?? [])];
  for (const f of args.folders) {
    if (!all.some(({ parents }) => parents.some((p) => p.name === f))) fail(`Không có folder "${f}"`);
  }
  for (const r of [...args.requests, ...args.skip]) {
    if (!all.some(({ item }) => item.name === r)) fail(`Không có request "${r}"`);
  }
  const selected = all.filter(
    ({ item, parents }) =>
      (args.folders.length === 0 || parents.some((p) => args.folders.includes(p.name))) &&
      (args.requests.length === 0 || args.requests.includes(item.name)) &&
      !args.skip.includes(item.name)
  );

  if (args.list) {
    for (const { item, parents } of selected) {
      console.log(`${[...parents.map((p) => p.name), item.name].join(' / ')}  [${item.request?.method ?? 'GET'}]`);
    }
    return;
  }

  const outDir = path.resolve(args.out ?? path.join(HERE, 'logs', stamp()));
  fs.mkdirSync(outDir, { recursive: true });
  const combined = fs.createWriteStream(path.join(outDir, 'run.log'));
  const timeout = args.timeout ?? 30000;
  // Ghi ngay sau mỗi request: refresh_token cũ dùng lại là server huỷ phiên.
  const saveEnv = (args.saveEnv ?? envFile === tokenEnv) && fs.existsSync(envFile);
  const out = (buf) => {
    combined.write(buf);
    if (!args.quiet) process.stdout.write(buf);
  };

  console.log(`# collection:  ${collectionFile}`);
  console.log(`# environment: ${envFile}`);
  console.log(`# log:         ${outDir}\n`);

  const summary = [];
  let index = 0;
  for (const { item, parents } of selected) {
    index++;
    const label = [...parents.map((p) => p.name), item.name].join(' / ');
    const r = item.request ?? {};
    const method = (r.method ?? 'GET').toUpperCase();
    const auth = effectiveAuth(collection, parents, item);
    const rawBody = buildBody(r);
    const pmRequest = {
      name: item.name,
      method,
      url: rawUrl(r.url),
      headers: (r.header ?? []).filter((h) => !h.disabled),
      body: rawBody === undefined ? undefined : { mode: r.body.mode, raw: rawBody },
      auth: auth ?? undefined,
    };
    const notes = [];
    const side = { pending: [], parts: [], timeout };
    if (r.body?.mode && rawBody === undefined) notes.push(`body mode "${r.body.mode}" chưa hỗ trợ, gửi không có body`);
    vars.local.clear();

    // Pre-request: collection → folder → request, như Postman.
    await runScripts(
      [collection, ...parents, item].flatMap((n) => scriptsOf(n, 'prerequest')),
      makeContext(vars, pmRequest, null, notes, side),
      `${label} (pre-request)`,
      notes,
      side
    );
    const preSide = side.parts.splice(0);

    const url = vars.replaceIn(pmRequest.url);
    const headers = {};
    for (const h of pmRequest.headers) headers[vars.replaceIn(h.key)] = vars.replaceIn(h.value ?? '');
    if (auth?.type === 'bearer') {
      headers.Authorization = `Bearer ${vars.replaceIn(authParam(auth, 'token') ?? '')}`;
    } else if (auth?.type === 'basic') {
      const user = vars.replaceIn(authParam(auth, 'username') ?? '');
      const pass = vars.replaceIn(authParam(auth, 'password') ?? '');
      headers.Authorization = `Basic ${Buffer.from(`${user}:${pass}`).toString('base64')}`;
    } else if (auth?.type === 'apikey' && (authParam(auth, 'in') ?? 'header') === 'header') {
      headers[vars.replaceIn(authParam(auth, 'key') ?? 'X-API-Key')] = vars.replaceIn(authParam(auth, 'value') ?? '');
    }
    const hasBody = rawBody !== undefined && method !== 'GET' && method !== 'HEAD';
    const body = hasBody ? Buffer.from(vars.replaceIn(rawBody), 'utf8') : undefined;
    if (hasBody) {
      if (r.body.mode === 'urlencoded' && !Object.keys(headers).some((k) => k.toLowerCase() === 'content-type')) {
        headers['Content-Type'] = 'application/x-www-form-urlencoded';
      }
      headers['Content-Length'] = String(body.length);
    }

    const head = `\n######## ${String(index).padStart(3, '0')} ${label}\n# ${new Date().toISOString()}\n`;
    const parts = [Buffer.from(head), ...preSide];
    let res;
    let error;
    try {
      res = await send({ method, url, headers, body }, timeout);
    } catch (err) {
      error = err;
    }

    parts.push(Buffer.from('\n>>> request\n'));
    parts.push(Buffer.from(res?.rawRequestHead ?? buildRawRequestHead(method, url, headers)));
    if (body) parts.push(beautifyBody(body, headers), Buffer.from('\n'));

    if (res) {
      parts.push(Buffer.from(`\n<<< response (${res.ms} ms)\n`));
      parts.push(Buffer.from(rawResponseHead(res)));
      parts.push(beautifyBody(res.body, res.headers), Buffer.from('\n'));
      // Test script: chỉ để lưu id/token cho request sau.
      await runScripts(
        [collection, ...parents, item].flatMap((n) => scriptsOf(n, 'test')),
        makeContext(vars, pmRequest, res, notes, side),
        `${label} (test)`,
        notes,
        side
      );
      parts.push(...side.parts.splice(0));
    } else {
      parts.push(Buffer.from(`\n<<< không có response: ${error.message}\n`));
    }
    if (notes.length) parts.push(Buffer.from(notes.map((n) => `# ${n}`).join('\n') + '\n'));

    const buf = Buffer.concat(parts);
    fs.writeFileSync(path.join(outDir, `${String(index).padStart(3, '0')}-${safeName(label)}.http`), buf);
    out(buf);
    if (saveEnv) writeEnv(envFile, envJson, vars);
    summary.push({ request: label, method, url, status: res?.status ?? null, ms: res?.ms ?? null, error: error?.message });
  }

  combined.end();
  fs.writeFileSync(
    path.join(outDir, 'variables.json'),
    JSON.stringify({ environment: vars.environment.toObject(), collection: vars.collection.toObject() }, null, 2) + '\n'
  );
  fs.writeFileSync(path.join(outDir, 'summary.json'), JSON.stringify(summary, null, 2) + '\n');

  if (saveEnv) console.log(`\n# environment đã được ghi lại vào ${envFile}`);

  console.log(`\n# đã gửi ${summary.length} request, log ở ${outDir}`);
}

main().catch((err) => {
  console.error(err);
  process.exit(2);
});
