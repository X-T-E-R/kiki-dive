import { readdir, readFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

export const CUA_PROVIDER_PROTOCOL = 'kiki.cua.provider.v1';
export const DEFAULT_LEASE_TTL_MS = 35_000;
const LOOPBACK_ENDPOINT_RE = /^http:\/\/127\.0\.0\.1:(\d{2,5})$/;
const DEFAULT_PLUGIN_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

/**
 * Resolve the shared kiki.cua.provider.v1 lease directory in strict 5-step precedence order.
 */
export function resolveCuaProviderBusDir({
  env = process.env,
  context = null,
  dataDir = null,
  pluginRoot = env?.KIKI_PLUGIN_ROOT || DEFAULT_PLUGIN_ROOT,
} = {}) {
  if (typeof env?.KIKI_CUA_BUS_DIR === 'string' && env.KIKI_CUA_BUS_DIR.trim()) {
    return path.resolve(env.KIKI_CUA_BUS_DIR.trim());
  }

  const kikiHome = context?.kikiHome || env?.KIKI_HOME || env?.KIMI_CODE_HOME;
  if (typeof kikiHome === 'string' && kikiHome.trim()) {
    return path.join(path.resolve(kikiHome.trim()), 'plugins', 'data', 'kiki-cua', 'providers');
  }

  if (typeof dataDir === 'string' && dataDir.trim()) {
    return path.join(path.dirname(path.resolve(dataDir.trim())), 'kiki-cua', 'providers');
  }

  if (typeof pluginRoot === 'string' && pluginRoot.trim()) {
    const resolvedRoot = path.resolve(pluginRoot.trim());
    const normalized = resolvedRoot.replace(/\\/g, '/').replace(/\/+$/, '');
    if (/\/plugins\/managed\/[^/]+$/.test(normalized)) {
      const inferredHome = path.resolve(resolvedRoot, '..', '..', '..');
      return path.join(inferredHome, 'plugins', 'data', 'kiki-cua', 'providers');
    }
  }

  return path.join(os.homedir(), '.kiki', 'plugins', 'data', 'kiki-cua', 'providers');
}

export function isValidLoopbackEndpoint(endpoint) {
  if (typeof endpoint !== 'string') return false;
  const match = LOOPBACK_ENDPOINT_RE.exec(endpoint);
  if (!match) return false;
  const port = Number(match[1]);
  return Number.isInteger(port) && port >= 10 && port <= 65535;
}

export function isProcessAlive(pid) {
  const num = Number(pid);
  if (!Number.isInteger(num) || num <= 0) return false;
  try {
    process.kill(num, 0);
    return true;
  } catch (err) {
    return err?.code === 'EPERM';
  }
}

/**
 * Scan `<busDir>/*.json`, ignore expired or dead-PID leases, reject non-loopback SSRF endpoints,
 * and return active validated provider descriptors.
 */
export async function discoverCuaProviders({
  busDir,
  nowMs = Date.now(),
  checkPid = isProcessAlive,
} = {}) {
  let entries;
  try {
    entries = await readdir(busDir, { withFileTypes: true });
  } catch (err) {
    if (err?.code === 'ENOENT') return { providers: [], rejected: [] };
    throw err;
  }

  const providers = [];
  const rejected = [];

  for (const entry of entries) {
    if (!entry.isFile()) continue;
    if (!entry.name.endsWith('.json')) continue;
    const filePath = path.join(busDir, entry.name);
    let raw;
    try {
      raw = JSON.parse(await readFile(filePath, 'utf8'));
    } catch {
      rejected.push({ file: entry.name, reason: 'invalid_json' });
      continue;
    }

    if (!raw || raw.protocol !== CUA_PROVIDER_PROTOCOL || typeof raw.providerId !== 'string') {
      rejected.push({ file: entry.name, reason: 'unsupported_protocol' });
      continue;
    }

    if (!isValidLoopbackEndpoint(raw.endpoint)) {
      rejected.push({
        file: entry.name,
        providerId: raw.providerId,
        endpoint: raw.endpoint,
        reason: 'invalid_non_loopback_endpoint',
      });
      continue;
    }

    if (typeof raw.authToken !== 'string' || raw.authToken.length < 16) {
      rejected.push({ file: entry.name, providerId: raw.providerId, reason: 'invalid_auth_token' });
      continue;
    }

    const ttlMs = Number.isFinite(Number(raw.ttlMs)) && Number(raw.ttlMs) > 0
      ? Number(raw.ttlMs)
      : DEFAULT_LEASE_TTL_MS;
    const updatedAtMs = Number(raw.updatedAtMs) || 0;
    const expired = nowMs - updatedAtMs > ttlMs;
    const pidDead = Number.isInteger(raw.pid) && raw.pid > 0 ? !checkPid(raw.pid) : false;

    if (expired || pidDead) {
      rejected.push({
        file: entry.name,
        providerId: raw.providerId,
        reason: expired ? 'lease_expired' : 'pid_dead',
      });
      continue;
    }

    providers.push({
      protocol: CUA_PROVIDER_PROTOCOL,
      providerId: raw.providerId,
      displayName: String(raw.displayName || raw.providerId),
      pid: raw.pid,
      endpoint: raw.endpoint,
      authToken: raw.authToken,
      startedAtMs: Number(raw.startedAtMs) || updatedAtMs,
      updatedAtMs,
      ttlMs,
      capabilities: Array.isArray(raw.capabilities) ? raw.capabilities : [],
    });
  }

  return { providers, rejected };
}

async function requestProviderJson(
  provider,
  method,
  routePath,
  body = undefined,
  { signal, timeoutMs = 15_000 } = {},
) {
  if (!isValidLoopbackEndpoint(provider?.endpoint)) {
    throw new Error(`Refusing non-loopback CUA provider endpoint: ${String(provider?.endpoint)}`);
  }
  const url = `${provider.endpoint}${routePath}`;
  const timeoutSignal = AbortSignal.timeout(timeoutMs);
  const combinedSignal = signal ? AbortSignal.any([signal, timeoutSignal]) : timeoutSignal;

  const headers = {
    Authorization: `Bearer ${provider.authToken}`,
    Accept: 'application/json',
  };
  let payload;
  if (body !== undefined) {
    headers['Content-Type'] = 'application/json';
    payload = JSON.stringify(body);
  }

  const response = await fetch(url, {
    method,
    headers,
    body: payload,
    signal: combinedSignal,
  });

  const text = await response.text();
  let data = null;
  try {
    data = text ? JSON.parse(text) : {};
  } catch {
    throw new Error(`Provider ${provider.providerId} returned non-JSON HTTP ${response.status}`);
  }

  if (response.status === 409 || data?.code === 'human_takeover_active') {
    const resolvedCode = data?.code || 'human_takeover_active';
    const isTakeoverConflict = resolvedCode === 'human_takeover_active';
    return {
      ...data,
      httpStatus: response.status,
      ok: false,
      code: resolvedCode,
      ...(data?.takeoverActive !== undefined
        ? { takeoverActive: Boolean(data.takeoverActive) }
        : (isTakeoverConflict ? { takeoverActive: true } : {})),
      message: data?.message || (isTakeoverConflict
        ? 'Target is currently locked under Human Takeover.'
        : `Provider ${provider.providerId} conflict (HTTP ${response.status}).`),
    };
  }

  if (!response.ok) {
    const err = new Error(data?.message || data?.error || `Provider ${provider.providerId} HTTP ${response.status}`);
    err.status = response.status;
    err.code = data?.code || (response.status === 401 ? 'unauthorized' : 'provider_http_error');
    if (data && typeof data === 'object') {
      err.responseBody = data;
    }
    throw err;
  }

  return data;
}

export async function fetchProviderTargets(provider, options = {}) {
  const res = await requestProviderJson(provider, 'GET', '/v1/targets', undefined, { timeoutMs: 4_000, ...options });
  if (!res?.ok || !Array.isArray(res.targets)) return [];
  return res.targets.map((target) => ({
    ...target,
    providerId: target.providerId || provider.providerId,
    providerDisplayName: provider.displayName,
  }));
}

export async function observeProviderTarget(provider, requestBody, options = {}) {
  return requestProviderJson(provider, 'POST', '/v1/observe', requestBody, { timeoutMs: 15_000, ...options });
}
