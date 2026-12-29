import { createHash, randomBytes, timingSafeEqual } from 'node:crypto';
import { mkdir, rename, rm, writeFile } from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import { CUA_PROVIDER_PROTOCOL, DEFAULT_LEASE_TTL_MS, isValidLoopbackEndpoint, resolveCuaProviderBusDir } from '../lib/provider-bus.mjs';

export const DEFAULT_HEARTBEAT_MS = 10_000;
export function verifyBearerToken(authorizationHeader, expectedToken) {
  if (typeof authorizationHeader !== 'string' || typeof expectedToken !== 'string' || !expectedToken) {
    return false;
  }
  const match = /^Bearer\s+(\S+)$/.exec(authorizationHeader.trim());
  if (!match) return false;
  const actual = match[1];
  const digestActual = createHash('sha256').update(actual, 'utf8').digest();
  const digestExpected = createHash('sha256').update(expectedToken, 'utf8').digest();
  const digestsMatch = timingSafeEqual(digestActual, digestExpected);
  return digestsMatch && actual.length === expectedToken.length;
}

export async function writeProviderLeaseAtomically(busDir, lease) {
  if (!lease || typeof lease.providerId !== 'string' || !/^[a-z0-9][a-z0-9_-]{0,63}$/i.test(lease.providerId)) {
    throw new Error('Invalid providerId in CUA lease');
  }
  if (!isValidLoopbackEndpoint(lease.endpoint)) {
    throw new Error(`Provider endpoint must match ^http://127\\.0\\.0\\.1:\\d{2,5}$: ${String(lease.endpoint)}`);
  }
  await mkdir(busDir, { recursive: true });
  const finalPath = path.join(busDir, `${lease.providerId}.json`);
  const tmpPath = path.join(busDir, `${lease.providerId}.json.${process.pid}.${randomBytes(4).toString('hex')}.tmp`);
  const payload = JSON.stringify(lease, null, 2) + '\n';
  await writeFile(tmpPath, payload, { encoding: 'utf8', mode: 0o600 });
  await rename(tmpPath, finalPath);
  return finalPath;
}

async function readJsonRequestBody(req, maxBytes = 4 * 1024 * 1024) {
  const chunks = [];
  let total = 0;
  for await (const chunk of req) {
    total += chunk.length;
    if (total > maxBytes) {
      const err = new Error('Request payload exceeds limit');
      err.statusCode = 413;
      throw err;
    }
    chunks.push(chunk);
  }
  if (chunks.length === 0) return {};
  return JSON.parse(Buffer.concat(chunks).toString('utf8'));
}

function sendJson(res, statusCode, payload) {
  const body = Buffer.from(JSON.stringify(payload), 'utf8');
  res.writeHead(statusCode, {
    'Content-Type': 'application/json; charset=utf-8',
    'Content-Length': String(body.length),
    'Cache-Control': 'no-store',
  });
  res.end(body);
}

/**
 * Create an in-process kiki.cua.provider.v1 loopback server + atomic lease heartbeat publisher.
 * Suitable for companion remote target provider plugins and integration tests.
 */
export async function createCuaProviderServer({
  providerId,
  displayName = providerId,
  busDir,
  authToken = randomBytes(32).toString('hex'),
  humanPanelToken = null,
  ttlMs = DEFAULT_LEASE_TTL_MS,
  heartbeatMs = DEFAULT_HEARTBEAT_MS,
  capabilities = ['targets', 'observe', 'act', 'clipboard', 'takeover'],
  pid = process.pid,
  handlers = {},
} = {}) {
  if (!providerId || typeof providerId !== 'string') {
    throw new Error('createCuaProviderServer requires providerId');
  }
  const resolvedBusDir = busDir ? path.resolve(busDir) : resolveCuaProviderBusDir();
  const startedAtMs = Date.now();
  let updatedAtMs = startedAtMs;
  let closed = false;

  function hasValidHumanPanelHeader(req) {
    if (typeof humanPanelToken !== 'string' || humanPanelToken.length < 16) return false;
    const raw = req.headers['x-kiki-human-panel-token'];
    if (typeof raw !== 'string' || raw.length !== humanPanelToken.length) return false;
    const a = createHash('sha256').update(raw, 'utf8').digest();
    const b = createHash('sha256').update(humanPanelToken, 'utf8').digest();
    return timingSafeEqual(a, b);
  }

  const server = http.createServer(async (req, res) => {
    try {
      if (!verifyBearerToken(req.headers.authorization, authToken)) {
        sendJson(res, 401, { ok: false, code: 'unauthorized', message: 'Invalid or missing Bearer token' });
        return;
      }

      const reqContext = {
        headers: req.headers,
        fromHumanPanel: hasValidHumanPanelHeader(req),
      };

      const reqUrl = new URL(req.url || '/', 'http://127.0.0.1');
      if (req.method === 'GET' && reqUrl.pathname === '/v1/health') {
        sendJson(res, 200, { ok: true, providerId, pid, updatedAtMs });
        return;
      }

      if (req.method === 'GET' && reqUrl.pathname === '/v1/targets') {
        const targets = typeof handlers.listTargets === 'function' ? await handlers.listTargets() : [];
        sendJson(res, 200, { ok: true, targets });
        return;
      }

      if (req.method === 'POST' && reqUrl.pathname === '/v1/observe') {
        if (typeof handlers.observe !== 'function') {
          sendJson(res, 501, { ok: false, code: 'unsupported', message: 'observe not implemented' });
          return;
        }
        const body = await readJsonRequestBody(req);
        const out = await handlers.observe(body, reqContext);
        sendJson(res, out?.httpStatus || 200, out);
        return;
      }

      if (req.method === 'POST' && reqUrl.pathname === '/v1/act') {
        if (typeof handlers.act !== 'function') {
          sendJson(res, 501, { ok: false, code: 'unsupported', message: 'act not implemented' });
          return;
        }
        const body = await readJsonRequestBody(req);
        const out = await handlers.act(body, reqContext);
        if (out?.ok === false && out?.code === 'human_takeover_active') {
          sendJson(res, 409, out);
          return;
        }
        sendJson(res, out?.httpStatus || 200, out);
        return;
      }

      if (req.method === 'POST' && reqUrl.pathname === '/v1/takeover') {
        if (typeof handlers.takeover !== 'function') {
          sendJson(res, 501, { ok: false, code: 'unsupported', message: 'takeover not implemented' });
          return;
        }
        const body = await readJsonRequestBody(req);
        const out = await handlers.takeover(body, reqContext);
        sendJson(res, out?.httpStatus || 200, out);
        return;
      }

      sendJson(res, 404, { ok: false, code: 'not_found', message: `Unknown route: ${req.method} ${reqUrl.pathname}` });
    } catch (err) {
      sendJson(res, err?.statusCode || 500, {
        ok: false,
        code: err?.code || 'internal_error',
        message: err?.message || String(err),
      });
    }
  });

  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      server.removeListener('error', reject);
      resolve();
    });
  });

  const addr = server.address();
  const endpoint = `http://127.0.0.1:${addr.port}`;

  async function publishLease() {
    if (closed) return null;
    updatedAtMs = Date.now();
    return writeProviderLeaseAtomically(resolvedBusDir, {
      protocol: CUA_PROVIDER_PROTOCOL,
      providerId,
      displayName,
      pid,
      endpoint,
      authToken,
      ...(typeof humanPanelToken === 'string' && humanPanelToken.length >= 16 ? { humanPanelToken } : {}),
      startedAtMs,
      updatedAtMs,
      ttlMs,
      capabilities,
    });
  }

  const leasePath = await publishLease();
  const heartbeatTimer = heartbeatMs > 0
    ? setInterval(() => { void publishLease().catch(() => {}); }, heartbeatMs)
    : null;
  heartbeatTimer?.unref?.();

  async function close() {
    if (closed) return;
    closed = true;
    if (heartbeatTimer) clearInterval(heartbeatTimer);
    await rm(leasePath, { force: true }).catch(() => {});
    await new Promise((resolve) => server.close(() => resolve()));
  }

  return {
    providerId,
    displayName,
    endpoint,
    authToken,
    leasePath,
    busDir: resolvedBusDir,
    publishLease,
    close,
  };
}
