import { spawn } from 'node:child_process';
import { existsSync, statSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { resolveNeutralTargetSpec } from './prerequisite-installer.mjs';


const LIB_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(LIB_DIR, '..', '..', '..');
const DEFAULT_IDLE_TIMEOUT_MS = 180_000;
const DEFAULT_BOOT_TIMEOUT_MS = 20_000;
const SHUTDOWN_GRACE_MS = 600;

export const RUST_BRIDGE_BINARY_NAME = 'divekit-bridge';
export const LEGACY_RUST_BRIDGE_BINARY_NAME = 'cua-kiki-bridge';
export const RUST_BRIDGE_BINARY_NAMES = Object.freeze([
  RUST_BRIDGE_BINARY_NAME,
  LEGACY_RUST_BRIDGE_BINARY_NAME,
]);
const BRIDGE_ENV_KEYS = Object.freeze([
  'DIVEKIT_BRIDGE_BIN',
  'KIKI_DIVE_BRIDGE_BIN',
  'RUSTCUA_KIKI_BRIDGE_BIN',
]);

function isRegularFile(candidate, { exists = existsSync, stat = statSync } = {}) {
  if (typeof candidate !== 'string' || !candidate.trim()) return false;
  try {
    if (!exists(candidate)) return false;
    return stat(candidate).isFile();
  } catch (statError) {
    void statError;
    return false;
  }
}

function splitPathEnv(env, hostPlatform) {
  const raw = (typeof env?.PATH === 'string' && env.PATH)
    || (typeof env?.Path === 'string' && env.Path)
    || '';
  if (!raw) return [];
  const delimiter = hostPlatform === 'win32' ? ';' : ':';
  return raw
    .split(delimiter)
    .map((entry) => entry.trim().replace(/^"|"$/g, ''))
    .filter(Boolean);
}

function binaryNamesForPlatform(baseName, hostPlatform) {
  return hostPlatform === 'win32'
    ? [`${baseName}.exe`, baseName]
    : [baseName];
}

/**
 * Probe for the divekit-bridge (with legacy cua-kiki-bridge fallback) executable in priority order:
 * 1) explicit binaryPath setting
 * 2) env.DIVEKIT_BRIDGE_BIN / env.KIKI_DIVE_BRIDGE_BIN / env.RUSTCUA_KIKI_BRIDGE_BIN
 * 3) PATH directories (divekit-bridge before legacy cua-kiki-bridge)
 * 4) ~/.kikidive/bin and ~/.cargo/bin (divekit-bridge before legacy cua-kiki-bridge)
 * 5) repo-relative target/{release,debug} artifacts
 */
export function probeRustBridgeBinary({
  binaryPath = '',
  bundledRuntimeDir = '',
  env = process.env,
  hostPlatform = process.platform,
  hostArch = process.arch,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  exists = existsSync,
  stat = statSync,
} = {}) {
  const searched = [];
  const seen = new Set();
  const checkCandidate = (candidate, source) => {
    const trimmed = typeof candidate === 'string' ? candidate.trim() : '';
    if (!trimmed) return null;
    const key = hostPlatform === 'win32' ? trimmed.toLowerCase() : trimmed;
    if (seen.has(key)) return null;
    seen.add(key);
    searched.push(trimmed);
    if (isRegularFile(trimmed, { exists, stat })) {
      return { found: true, path: trimmed, source, searched };
    }
    return null;
  };

  const trimmedExplicit = typeof binaryPath === 'string' ? binaryPath.trim() : '';
  if (trimmedExplicit) {
    const explicitHit = checkCandidate(trimmedExplicit, 'setting');
    if (explicitHit) return explicitHit;
    return {
      found: false,
      path: '',
      source: null,
      explicitInvalid: true,
      explicitPath: trimmedExplicit,
      errorCode: 'explicit_bridge_binary_invalid',
      errorMessage: `Explicit bridgeBinaryPath "${trimmedExplicit}" does not exist or is not a regular file.`,
      searched,
    };
  }

  for (const envKey of BRIDGE_ENV_KEYS) {
    const hit = checkCandidate(env?.[envKey], 'env');
    if (hit) return hit;
  }

  const nameGroups = RUST_BRIDGE_BINARY_NAMES.map((base) => binaryNamesForPlatform(base, hostPlatform));

  const targetTriple = resolveNeutralTargetSpec(hostPlatform, hostArch)?.target || '';
  const bundledDirs = [];
  if (typeof bundledRuntimeDir === 'string' && bundledRuntimeDir.trim()) {
    bundledDirs.push(bundledRuntimeDir.trim());
  }
  if (targetTriple) {
    for (const rootVar of [env?.KIKI_BUNDLED_NATIVE_DIR, env?.KIKI_NATIVE_DIR]) {
      if (typeof rootVar === 'string' && rootVar.trim()) {
        bundledDirs.push(path.join(rootVar.trim(), targetTriple, 'runtime'));
      }
    }
    for (const hostRoot of [env?.KIKI_RESOURCES_DIR, env?.KIKI_APP_ROOT]) {
      if (typeof hostRoot === 'string' && hostRoot.trim()) {
        bundledDirs.push(path.join(hostRoot.trim(), 'native', targetTriple, 'runtime'));
      }
    }
  }
  for (const names of nameGroups) {
    for (const dir of bundledDirs) {
      for (const name of names) {
        const hit = checkCandidate(path.join(dir, name), 'bundled');
        if (hit) return hit;
      }
    }
  }

  const pathDirs = splitPathEnv(env, hostPlatform);
  for (const names of nameGroups) {
    for (const dir of pathDirs) {
      for (const name of names) {
        const hit = checkCandidate(path.join(dir, name), 'path');
        if (hit) return hit;
      }
    }
  }

  if (typeof homeDir === 'string' && homeDir.trim()) {
    const userBinDirs = [
      path.join(homeDir, '.kikidive', 'bin'),
      path.join(homeDir, '.cargo', 'bin'),
    ];
    for (const names of nameGroups) {
      for (const dir of userBinDirs) {
        for (const name of names) {
          const hit = checkCandidate(path.join(dir, name), 'home');
          if (hit) return hit;
        }
      }
    }
  }

  if (typeof repoRoot === 'string' && repoRoot.trim()) {
    const targetRoots = [
      path.join(repoRoot, 'target'),
      path.join(repoRoot, 'crates', RUST_BRIDGE_BINARY_NAME, 'target'),
      path.join(repoRoot, 'crates', LEGACY_RUST_BRIDGE_BINARY_NAME, 'target'),
    ];
    for (const names of nameGroups) {
      for (const root of targetRoots) {
        for (const profile of ['release', 'debug']) {
          for (const name of names) {
            const hit = checkCandidate(path.join(root, profile, name), 'repo');
            if (hit) return hit;
          }
        }
      }
    }
  }

  return { found: false, path: '', source: null, searched };
}

/**
 * Resolve the divekit-bridge (or legacy cua-kiki-bridge) executable path (returns empty string if not found).
 */
export function resolveRustBridgeBinaryPath(options = {}) {
  return probeRustBridgeBinary(options).path;
}

/**
 * Alias kept for callers that probe for an installed divekit-bridge binary in auto mode.
 */
export function resolveConfiguredRustBridgeBinary(options = {}) {
  return probeRustBridgeBinary(options).path;
}

export function createRustBridge({
  binaryPath = '',
  ipcEndpoint = '',
  embedded = false,
  idleTimeoutMs = DEFAULT_IDLE_TIMEOUT_MS,
  spawnProcess = spawn,
  env = process.env,
  hostPlatform = process.platform,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  bootTimeoutMs = DEFAULT_BOOT_TIMEOUT_MS,
  exists = existsSync,
  stat = statSync,
} = {}) {
  let proc = null;
  let startupPromise = null;
  let disposed = false;
  let nextReqId = 0;
  let idleTimer = null;
  const pending = new Map();
  let stderrTail = '';
  let readyInfo = null;
  let readyCapabilities = null;
  let backendMode = null;
  let backendInstance = null;
  let backendSession = null;

  function buildSpawnArgs() {
    const args = [];
    const endpoint = typeof ipcEndpoint === 'string' ? ipcEndpoint.trim() : '';
    if (endpoint) args.push('--ipc-endpoint', endpoint);
    if (embedded) args.push('--embedded');
    return args;
  }

  function recordCleanupError(stage, err, sink = null) {
    stderrTail = (stderrTail + `\n[${stage}] ${err?.message || String(err)}`).slice(-4096);
    if (Array.isArray(sink)) sink.push({ stage, message: err?.message || String(err) });
  }

  function killProcessTree(child, sink = null) {
    if (!child) return;
    if (hostPlatform === 'win32' && child.pid) {
      try {
        const killer = spawnProcess('taskkill', ['/PID', String(child.pid), '/T', '/F'], {
          stdio: 'ignore',
          windowsHide: true,
        });
        killer?.on?.('error', (killError) => recordCleanupError('taskkill', killError, sink));
        killer?.unref?.();
      } catch (killError) {
        recordCleanupError('taskkill', killError, sink);
      }
    }
    try { child.kill(); } catch (killError) { recordCleanupError('child.kill', killError, sink); }
  }

  function clearIdleTimer() {
    if (idleTimer) {
      clearTimeout(idleTimer);
      idleTimer = null;
    }
  }

  function touchIdle() {
    clearIdleTimer();
    if (disposed || idleTimeoutMs <= 0) return;
    idleTimer = setTimeout(() => {
      if (pending.size === 0) {
        stopWorker().catch((err) => recordCleanupError('idle.stop', err));
      }
    }, idleTimeoutMs);
    idleTimer.unref?.();
  }

  function syncChildRef() {
    if (!proc) return;
    if (pending.size > 0) proc.ref?.();
    else proc.unref?.();
  }

  function rejectAllPending(reason) {
    const err = reason instanceof Error ? reason : new Error(String(reason));
    for (const [, entry] of pending) {
      clearTimeout(entry.timer);
      entry.reject(err);
    }
    pending.clear();
    syncChildRef();
  }

  function killAndDetachWorker(child, reason) {
    clearIdleTimer();
    if (proc === child) {
      proc = null;
    }
    rejectAllPending(reason);
    if (!child) return;
    try { child.stdin?.end?.(); } catch (endError) { recordCleanupError('stdin.end', endError); }
    killProcessTree(child);
  }

  async function ensureStarted() {
    if (disposed) throw new Error('divekit-bridge has been disposed');
    if (proc && proc.exitCode === null && !proc.killed) {
      touchIdle();
      return proc;
    }
    if (startupPromise) return startupPromise;

    startupPromise = new Promise((resolve, reject) => {
      stderrTail = '';
      const probe = probeRustBridgeBinary({
        binaryPath,
        env,
        hostPlatform,
        homeDir,
        repoRoot,
        exists,
        stat,
      });
      if (!probe.found) {
        const err = new Error('divekit-bridge (or legacy cua-kiki-bridge) binary not found. Download/install divekit-bridge into PATH or ~/.kikidive/bin, or set bridgeBinaryPath / DIVEKIT_BRIDGE_BIN / KIKI_DIVE_BRIDGE_BIN / RUSTCUA_KIKI_BRIDGE_BIN.');
        err.code = 'bridge_binary_not_found';
        err.searchedCandidates = [...probe.searched];
        reject(err);
        return;
      }

      let child;
      try {
        child = spawnProcess(probe.path, buildSpawnArgs(), {
          stdio: ['pipe', 'pipe', 'pipe'],
          windowsHide: true,
          env,
        });
      } catch (err) {
        reject(err);
        return;
      }
      if (!child || !child.stdin || !child.stdout) {
        reject(new Error('cua-kiki-bridge failed to spawn with stdio pipes.'));
        return;
      }
      child.stdin.setDefaultEncoding?.('utf8');

      let readyResolved = false;
      const bootTimer = setTimeout(() => {
        if (!readyResolved) {
          readyResolved = true;
          killProcessTree(child);
          reject(new Error(`cua-kiki-bridge startup timed out. Stderr: ${stderrTail.trim()}`));
        }
      }, bootTimeoutMs);
      bootTimer.unref?.();

      child.stderr?.on('data', (chunk) => {
        stderrTail = (stderrTail + chunk.toString('utf8')).slice(-4096);
      });

      const rl = createInterface({ input: child.stdout });
      rl.on('line', (line) => {
        if (!line) return;
        let msg;
        try {
          msg = JSON.parse(line);
        } catch {
          return;
        }
        if (msg.method === 'ready') {
          const rawParams = msg.params && typeof msg.params === 'object' ? msg.params : {};
          const {
            humanPanelToken: tokenFromReady,
            capabilities: capabilitiesFromReady,
            ...publicReadyParams
          } = rawParams;
          if (Array.isArray(capabilitiesFromReady)) {
            readyCapabilities = capabilitiesFromReady.slice();
          }
          if (typeof rawParams.mode === 'string' && rawParams.mode.trim()) {
            backendMode = rawParams.mode.trim().toLowerCase();
          }
          if (readyCapabilities) publicReadyParams.capabilities = readyCapabilities.slice();
          if (backendMode) publicReadyParams.mode = backendMode;
          readyInfo = publicReadyParams;
          if (!readyResolved) {
            proc = child;
            syncChildRef();
            touchIdle();
            readyResolved = true;
            clearTimeout(bootTimer);
            resolve(child);
          }
          return;
        }
        if (msg.id !== undefined && msg.id !== null) {
          const entry = pending.get(msg.id);
          if (!entry) return;
          pending.delete(msg.id);
          syncChildRef();
          clearTimeout(entry.timer);
          if (msg.error) {
            const err = new Error(msg.error.message || 'cua-kiki-bridge RPC failed');
            err.code = msg.error.data?.code ?? msg.error.code;
            err.rpcCode = msg.error.code;
            if (msg.error.data !== undefined) err.data = msg.error.data;
            entry.reject(err);
          } else {
            entry.resolve(msg.result);
          }
        }
      });

      const handleExit = (code, signal) => {
        clearTimeout(bootTimer);
        if (proc === child) proc = null;
        readyInfo = null;
        readyCapabilities = null;
        backendMode = null;
        backendInstance = null;
        backendSession = null;
        if (!readyResolved) {
          readyResolved = true;
          reject(new Error(`cua-kiki-bridge exited during startup (code=${code}, signal=${signal}): ${stderrTail.trim()}`));
          return;
        }
        rejectAllPending(new Error(`cua-kiki-bridge process exited unexpectedly (code=${code}, signal=${signal}): ${stderrTail.trim()}`));
      };

      child.once('error', (err) => {
        clearTimeout(bootTimer);
        if (proc === child) proc = null;
        readyInfo = null;
        readyCapabilities = null;
        backendMode = null;
        backendInstance = null;
        backendSession = null;
        if (!readyResolved) {
          readyResolved = true;
          reject(err);
        } else {
          rejectAllPending(err);
        }
      });

      child.once('exit', handleExit);
    }).finally(() => {
      startupPromise = null;
    });

    return startupPromise;
  }

  function rawRpcOnChild(child, method, params = {}, { timeoutMs = 15_000, signal = null } = {}) {
    signal?.throwIfAborted?.();
    const id = ++nextReqId;
    touchIdle();

    return new Promise((resolve, reject) => {
      const onAbort = () => {
        const abortErr = signal.reason instanceof Error
          ? signal.reason
          : Object.assign(new Error(`cua-kiki-bridge RPC "${method}" aborted`), { name: 'AbortError' });
        killAndDetachWorker(child, abortErr);
      };
      const timer = setTimeout(() => {
        const timeoutErr = new Error(`cua-kiki-bridge method "${method}" timed out after ${timeoutMs}ms`);
        killAndDetachWorker(child, timeoutErr);
      }, timeoutMs);
      timer.unref?.();

      if (signal) {
        signal.addEventListener('abort', onAbort, { once: true });
      }

      pending.set(id, {
        resolve: (val) => {
          signal?.removeEventListener?.('abort', onAbort);
          touchIdle();
          resolve(val);
        },
        reject: (err) => {
          signal?.removeEventListener?.('abort', onAbort);
          reject(err);
        },
        timer,
      });
      syncChildRef();

      try {
        child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n', 'utf8');
      } catch (writeErr) {
        clearTimeout(timer);
        signal?.removeEventListener?.('abort', onAbort);
        killAndDetachWorker(child, writeErr);
        reject(writeErr);
      }
    });
  }

  async function rpc(method, params = {}, { timeoutMs = 15_000, signal = null } = {}) {
    signal?.throwIfAborted?.();
    const child = await ensureStarted();
    return rawRpcOnChild(child, method, params, { timeoutMs, signal });
  }

  async function stopWorker() {
    clearIdleTimer();
    const child = proc;
    proc = null;
    readyInfo = null;
    readyCapabilities = null;
    backendMode = null;
    backendInstance = null;
    backendSession = null;
    const cleanupErrors = [];
    if (!child) {
      rejectAllPending(new Error('cua-kiki-bridge stopped'));
      return;
    }
    try {
      if (child.exitCode === null && !child.killed) {
        child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: 0, method: 'shutdown', params: {} }) + '\n');
        child.stdin.end();
      }
    } catch (shutdownError) {
      recordCleanupError('shutdown', shutdownError, cleanupErrors);
    }
    await new Promise((resolve) => {
      if (child.exitCode !== null || child.killed) {
        resolve();
        return;
      }
      child.ref?.();
      const killTimer = setTimeout(() => {
        killProcessTree(child, cleanupErrors);
        resolve();
      }, SHUTDOWN_GRACE_MS);
      child.once('exit', () => {
        clearTimeout(killTimer);
        resolve();
      });
    });
    rejectAllPending(new Error('cua-kiki-bridge stopped'));
    if (cleanupErrors.length > 0) {
      const cleanupErr = new Error(`cua-kiki-bridge shutdown cleanup failed: ${cleanupErrors.map((e) => `${e.stage}: ${e.message}`).join('; ')}`);
      cleanupErr.code = 'bridge_cleanup_failed';
      cleanupErr.errors = cleanupErrors;
      throw cleanupErr;
    }
  }

  async function dispose() {
    disposed = true;
    await stopWorker();
  }

  async function status(opts = {}) {
    const res = await rpc('status', {}, opts);
    if (res && typeof res === 'object') {
      if (Array.isArray(res.capabilities)) {
        readyCapabilities = res.capabilities.slice();
      }
      if (typeof res.mode === 'string' && res.mode.trim()) {
        backendMode = res.mode.trim().toLowerCase();
      }
      if (res.instance && typeof res.instance === 'object') {
        backendInstance = { ...res.instance };
      }
      if (res.session && typeof res.session === 'object') {
        backendSession = { ...res.session };
      }
      if (readyInfo) {
        readyInfo = {
          ...readyInfo,
          ...(readyCapabilities ? { capabilities: readyCapabilities.slice() } : {}),
          ...(backendMode ? { mode: backendMode } : {}),
          ...(backendInstance ? { instance: { ...backendInstance } } : {}),
          ...(backendSession ? { session: { ...backendSession } } : {}),
        };
      }
    }
    return res;
  }

  return {
    platform: hostPlatform,
    backend: 'rust-bridge',
    isReady: () => Boolean(proc && proc.exitCode === null && !proc.killed),
    getBackendMode: () => backendMode,
    getBackendInstance: () => (backendInstance ? { ...backendInstance } : null),
    getReadyInfo: () => {
      if (!readyInfo) return null;
      const { humanPanelToken: _hiddenToken, ...safeInfo } = readyInfo;
      if (readyCapabilities) safeInfo.capabilities = readyCapabilities.slice();
      if (backendMode) safeInfo.mode = backendMode;
      if (backendInstance) safeInfo.instance = { ...backendInstance };
      if (backendSession) safeInfo.session = { ...backendSession };
      return safeInfo;
    },
    warmup: (opts) => rpc('ping', {}, opts),
    status,
    listMonitors: (opts) => rpc('listMonitors', {}, opts),
    getCursorPos: (opts) => rpc('getCursorPos', {}, { timeoutMs: 3_000, ...opts }),
    listWindows: (query = '', opts = {}) => rpc('listWindows', { query }, opts),
    capture: (params, opts = {}) => {
      const out = params && typeof params === 'object' ? { ...params } : {};
      if (out.sourceObservationId === undefined && out.source_observation_id !== undefined) {
        out.sourceObservationId = out.source_observation_id;
      }
      delete out.source_observation_id;
      return rpc('capture', out, { timeoutMs: 12_000, ...opts });
    },
    dispose,
  };
}
