import { spawn } from 'node:child_process';
import { existsSync, statSync } from 'node:fs';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';

import { parseKeyChordTokens } from './win32-bridge.mjs';

const LIB_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(LIB_DIR, '..', '..', '..');
const DEFAULT_IDLE_TIMEOUT_MS = 180_000;
const DEFAULT_BOOT_TIMEOUT_MS = 20_000;
const SHUTDOWN_GRACE_MS = 600;

export const RUST_BRIDGE_BINARY_NAME = 'cua-kiki-bridge';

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

/**
 * Resolve the cua-kiki-bridge executable in strict priority order:
 * explicit binaryPath -> env.RUSTCUA_KIKI_BRIDGE_BIN -> repo-relative build artifacts.
 */
export function resolveRustBridgeBinaryPath({
  binaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  repoRoot = REPO_ROOT,
  exists = existsSync,
} = {}) {
  const explicit = typeof binaryPath === 'string' ? binaryPath.trim() : '';
  if (explicit) return explicit;

  const envPath = typeof env?.RUSTCUA_KIKI_BRIDGE_BIN === 'string'
    ? env.RUSTCUA_KIKI_BRIDGE_BIN.trim()
    : '';
  if (envPath) return envPath;

  const names = hostPlatform === 'win32'
    ? [`${RUST_BRIDGE_BINARY_NAME}.exe`, RUST_BRIDGE_BINARY_NAME]
    : [RUST_BRIDGE_BINARY_NAME];
  const targetRoots = [
    path.join(repoRoot, 'target'),
    path.join(repoRoot, 'crates', RUST_BRIDGE_BINARY_NAME, 'target'),
  ];
  for (const root of targetRoots) {
    for (const profile of ['release', 'debug']) {
      for (const name of names) {
        const candidate = path.join(root, profile, name);
        if (exists(candidate)) return candidate;
      }
    }
  }
  return '';
}

/**
 * Return the configured bridge executable only when binaryPath or env points at an existing file.
 * Used by auto-selection so missing configurations safely fall back to the legacy driver.
 */
export function resolveConfiguredRustBridgeBinary({
  binaryPath = '',
  env = process.env,
  exists = existsSync,
  stat = statSync,
} = {}) {
  const explicit = typeof binaryPath === 'string' ? binaryPath.trim() : '';
  if (explicit && isRegularFile(explicit, { exists, stat })) return explicit;

  const envPath = typeof env?.RUSTCUA_KIKI_BRIDGE_BIN === 'string'
    ? env.RUSTCUA_KIKI_BRIDGE_BIN.trim()
    : '';
  if (envPath && isRegularFile(envPath, { exists, stat })) return envPath;
  return '';
}

export function buildExecuteBatchParams(steps, opts = {}) {
  const params = { steps: Array.isArray(steps) ? steps : [] };
  if (opts?.sourceObservationId !== undefined && opts?.sourceObservationId !== null) {
    params.sourceObservationId = opts.sourceObservationId;
  }
  if (opts?.coordinateMode !== undefined && opts?.coordinateMode !== null) {
    params.coordinateMode = opts.coordinateMode;
  }
  if (opts?.zoomRelative !== undefined) {
    params.zoomRelative = Boolean(opts.zoomRelative);
  }
  if (opts?.viewGeometry !== undefined && opts?.viewGeometry !== null) {
    params.viewGeometry = opts.viewGeometry;
  }
  return params;
}

export function createRustBridge({
  binaryPath = '',
  ipcEndpoint = '',
  embedded = false,
  idleTimeoutMs = DEFAULT_IDLE_TIMEOUT_MS,
  spawnProcess = spawn,
  env = process.env,
  hostPlatform = process.platform,
  repoRoot = REPO_ROOT,
  bootTimeoutMs = DEFAULT_BOOT_TIMEOUT_MS,
  exists = existsSync,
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
  let humanPanelToken = null;
  let lastCoexistencePolicy = null;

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
    if (disposed) throw new Error('cua-kiki-bridge has been disposed');
    if (proc && proc.exitCode === null && !proc.killed) {
      touchIdle();
      return proc;
    }
    if (startupPromise) return startupPromise;

    startupPromise = new Promise((resolve, reject) => {
      stderrTail = '';
      const exe = resolveRustBridgeBinaryPath({
        binaryPath,
        env,
        hostPlatform,
        repoRoot,
        exists,
      });
      if (!exe) {
        reject(new Error('cua-kiki-bridge binary not found. Set bridgeBinaryPath or RUSTCUA_KIKI_BRIDGE_BIN, or build the cua-kiki-bridge crate.'));
        return;
      }

      let child;
      try {
        child = spawnProcess(exe, buildSpawnArgs(), {
          stdio: ['pipe', 'pipe', 'pipe'],
          windowsHide: true,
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
          humanPanelToken = typeof tokenFromReady === 'string' && tokenFromReady ? tokenFromReady : null;
          if (Array.isArray(capabilitiesFromReady)) {
            readyCapabilities = capabilitiesFromReady.slice();
          }
          if (readyCapabilities) publicReadyParams.capabilities = readyCapabilities.slice();
          readyInfo = publicReadyParams;
          if (!readyResolved) {
            proc = child;
            syncChildRef();
            touchIdle();
            const finishReady = () => {
              if (readyResolved) return;
              readyResolved = true;
              clearTimeout(bootTimer);
              resolve(child);
            };
            if (lastCoexistencePolicy) {
              rawRpcOnChild(child, 'setCoexistence', { ...lastCoexistencePolicy }, { timeoutMs: 5_000 })
                .then(() => finishReady())
                .catch((replayError) => {
                  if (readyResolved) return;
                  readyResolved = true;
                  clearTimeout(bootTimer);
                  killAndDetachWorker(child, replayError);
                  reject(replayError);
                });
            } else {
              finishReady();
            }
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
        humanPanelToken = null;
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
        humanPanelToken = null;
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
    humanPanelToken = null;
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

  function normalizeCoexistencePolicy(policy = {}) {
    const src = policy && typeof policy === 'object' ? policy : {};
    const modeInput = src.operationMode ?? src.operation_mode;
    const mode = ['preferred', 'background_strict', 'foreground', 'isolated'].includes(modeInput)
      ? modeInput
      : 'preferred';
    const autoYieldInput = src.autoYield ?? src.auto_yield;
    const rawThreshold = Number(src.takeoverThresholdPx ?? src.takeover_threshold_px ?? src.deadband_px ?? src.deadbandPx);
    const configuredThreshold = Number.isFinite(rawThreshold) ? Math.max(0, Math.round(rawThreshold)) : 0;
    const explicitAutoYield = typeof autoYieldInput === 'boolean' ? autoYieldInput : undefined;
    const autoYield = explicitAutoYield === undefined
      ? (configuredThreshold > 0 && configuredThreshold !== 48)
      : explicitAutoYield;
    const deadbandPx = autoYield ? (configuredThreshold > 0 ? configuredThreshold : 48) : 0;
    return {
      operation_mode: mode,
      auto_yield: autoYield,
      deadband_px: deadbandPx,
    };
  }

  function setCoexistence(policy = {}, opts = {}) {
    const params = normalizeCoexistencePolicy(policy);
    return rpc('setCoexistence', params, opts).then((res) => {
      lastCoexistencePolicy = { ...params };
      return res;
    });
  }

  function panelAuthParams(params, opts) {
    const out = params && typeof params === 'object' ? { ...params } : {};
    if (opts?.fromHumanPanel === true && humanPanelToken) {
      out.humanPanelToken = humanPanelToken;
    }
    if (typeof opts?.expectedGenerationId === 'number' && Number.isFinite(opts.expectedGenerationId)) {
      out.expectedGenerationId = opts.expectedGenerationId;
    }
    if (typeof opts?.expectedExecutionEpoch === 'number' && Number.isFinite(opts.expectedExecutionEpoch)) {
      out.expectedExecutionEpoch = opts.expectedExecutionEpoch;
    }
    return out;
  }

  function stop(reasonOrParams = null, opts = {}) {
    const params = {};
    if (typeof reasonOrParams === 'string') {
      params.reason = reasonOrParams;
    } else if (reasonOrParams && typeof reasonOrParams === 'object') {
      Object.assign(params, reasonOrParams);
    }
    return rpc('stop', params, { timeoutMs: 3_000, ...opts });
  }

  function releaseRemoteLease(lease = {}, opts = {}) {
    const params = typeof lease === 'string' ? { leaseId: lease } : (lease && typeof lease === 'object' ? lease : {});
    return rpc('releaseRemoteLease', params, { timeoutMs: 5_000, ...opts });
  }

  async function status(opts = {}) {
    const res = await rpc('status', {}, opts);
    if (res && typeof res === 'object' && Array.isArray(res.capabilities)) {
      readyCapabilities = res.capabilities.slice();
      if (readyInfo) readyInfo = { ...readyInfo, capabilities: readyCapabilities.slice() };
    }
    return res;
  }

  return {
    platform: hostPlatform,
    backend: 'rust-bridge',
    isReady: () => Boolean(proc && proc.exitCode === null && !proc.killed),
    getReadyInfo: () => {
      if (!readyInfo) return null;
      const { humanPanelToken: _hiddenToken, ...safeInfo } = readyInfo;
      if (readyCapabilities) safeInfo.capabilities = readyCapabilities.slice();
      return safeInfo;
    },
    warmup: (opts) => rpc('ping', {}, opts),
    status,
    setCoexistence,
    listMonitors: (opts) => rpc('listMonitors', {}, opts),
    getCursorPos: (opts) => rpc('getCursorPos', {}, { timeoutMs: 3_000, ...opts }),
    listWindows: (query = '', opts = {}) => rpc('listWindows', { query }, opts),
    focusWindow: (hwnd, opts = {}) => rpc('focusWindow', panelAuthParams({ hwnd: String(hwnd) }, opts), opts),
    restoreWindow: (hwnd, opts = {}) => rpc('restoreWindow', panelAuthParams({ hwnd: String(hwnd) }, opts), opts),
    capture: (params, opts = {}) => {
      const out = params && typeof params === 'object' ? { ...params } : {};
      if (out.sourceObservationId === undefined && out.source_observation_id !== undefined) {
        out.sourceObservationId = out.source_observation_id;
      }
      delete out.source_observation_id;
      return rpc('capture', out, { timeoutMs: 12_000, ...opts });
    },
    executeBatch: (steps, opts = {}) =>
      rpc('executeBatch', panelAuthParams(buildExecuteBatchParams(steps, opts), opts), opts),
    mouseMove: (screenX, screenY, opts = {}) => rpc('mouseMove', panelAuthParams({ screenX, screenY }, opts), opts),
    mouseClick: ({ screenX, screenY, button = 'left', count = 1, modifiers = [] }, opts = {}) =>
      rpc('mouseClick', panelAuthParams({ screenX, screenY, button, count, modifiers }, opts), opts),
    mouseDown: ({ hasCoords = false, screenX = 0, screenY = 0, button = 'left' }, opts = {}) =>
      rpc('mouseDown', panelAuthParams({ hasCoords, screenX, screenY, button }, opts), opts),
    mouseUp: ({ hasCoords = false, screenX = 0, screenY = 0, button = 'left' }, opts = {}) =>
      rpc('mouseUp', panelAuthParams({ hasCoords, screenX, screenY, button }, opts), opts),
    mouseDrag: ({ startX, startY, endX, endY, button = 'left', durationMs = 220 }, opts = {}) =>
      rpc('mouseDrag', panelAuthParams({ startX, startY, endX, endY, button, durationMs }, opts), opts),
    mouseScroll: ({ screenX, screenY, deltaX = 0, deltaY = 0 }, opts = {}) =>
      rpc('mouseScroll', panelAuthParams({ screenX, screenY, deltaX, deltaY }, opts), opts),
    keyChord: (keys, opts = {}) => rpc('keyChord', panelAuthParams({ keys: parseKeyChordTokens(keys) }, opts), opts),
    holdKey: (key, durationMs = 250, opts = {}) =>
      rpc('holdKey', panelAuthParams({ key: String(key), durationMs }, opts), opts),
    typeText: ({ text, mode = 'auto', submit = false }, opts = {}) =>
      rpc('typeText', panelAuthParams({ text: String(text ?? ''), mode, submit }, opts), opts),
    clipboardGet: (opts = {}) => rpc('clipboardGet', {}, opts),
    clipboardSet: (text, opts = {}) =>
      rpc('clipboardSet', panelAuthParams({ text: String(text ?? ''), excludeFromHistory: false }, opts), opts),
    releaseAllInputs: (opts = {}) => rpc('releaseAll', {}, { timeoutMs: 3_000, ...opts }),
    acquireRemoteLease: (request = {}, opts = {}) =>
      rpc('acquireRemoteLease', request && typeof request === 'object' ? request : {}, { timeoutMs: 5_000, ...opts }),
    releaseRemoteLease,
    stop,
    resume: (opts = {}) => rpc('resume', panelAuthParams({}, opts), { timeoutMs: 3_000, ...opts }),
    dispose,
  };
}
