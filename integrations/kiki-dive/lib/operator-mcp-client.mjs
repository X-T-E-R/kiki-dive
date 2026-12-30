import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';

const DEFAULT_IDLE_TIMEOUT_MS = 180_000;
const DEFAULT_BOOT_TIMEOUT_MS = 15_000;
const DEFAULT_SHUTDOWN_GRACE_MS = 500;
const DEFAULT_RPC_TIMEOUT_MS = 30_000;
const MCP_PROTOCOL_VERSION = '2025-11-25';
const OLD_MCP_SUBCOMMAND_RE = /\b(unrecognized subcommand|unexpected argument|unknown (?:option|flag|subcommand)|invalid subcommand|wasn't expected)\b/i;

function isPlainObject(value) {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

function normalizeIdentityPart(value, hostPlatform) {
  const trimmed = typeof value === 'string' ? value.trim() : '';
  if (!trimmed) return '';
  return hostPlatform === 'win32' ? trimmed.toLowerCase() : trimmed;
}

export function buildOperatorMcpIdentityKey({
  binaryPath = '',
  ipcEndpoint = '',
  configPath = '',
  hostPlatform = process.platform,
} = {}) {
  const bin = normalizeIdentityPart(binaryPath, hostPlatform);
  const ep = (hostPlatform === 'win32' && typeof ipcEndpoint === 'string' && ipcEndpoint.trim().startsWith('\\\\.\\pipe\\'))
    ? ipcEndpoint.trim().toLowerCase()
    : (typeof ipcEndpoint === 'string' ? ipcEndpoint.trim() : '');
  const cfg = normalizeIdentityPart(configPath, hostPlatform);
  return `${bin}\0${ep}\0${cfg}`;
}

export function buildOperatorMcpArgs({
  ipcEndpoint = '',
  configPath = '',
  headless = true,
  autoLaunch = false,
} = {}) {
  const args = [];
  const trimmedEndpoint = typeof ipcEndpoint === 'string' ? ipcEndpoint.trim() : '';
  const trimmedConfig = typeof configPath === 'string' ? configPath.trim() : '';
  if (trimmedEndpoint) {
    args.push('--ipc-endpoint', trimmedEndpoint);
  }
  if (trimmedConfig) {
    args.push('--config', trimmedConfig);
  }
  args.push('mcp');
  if (headless) {
    args.push('--headless');
  }
  if (!autoLaunch) {
    args.push('--no-auto-launch');
  }
  return args;
}

export function createUtf8StreamCollector() {
  const chunks = [];
  return {
    append(chunk) {
      const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
      if (buf.length === 0) return;
      chunks.push(buf);
    },
    toString() {
      if (chunks.length === 0) return '';
      return Buffer.concat(chunks).toString('utf8');
    },
  };
}

export function createStderrCollector() {
  const stream = createUtf8StreamCollector();
  return {
    append(chunk) {
      stream.append(chunk);
    },
    toString() {
      return stream.toString().trim();
    },
  };
}

function normalizeNonNegativeMs(value, fallback) {
  if (value === undefined || value === null || value === '') return fallback;
  const num = Number(value);
  return Number.isFinite(num) && num >= 0 ? Math.round(num) : fallback;
}

function normalizeOptionalRpcTimeoutMs(value, fallback) {
  if (value === undefined || value === '') return fallback;
  if (value === null) return 0;
  const num = Number(value);
  return Number.isFinite(num) && num >= 0 ? Math.round(num) : fallback;
}

function normalizePositiveMs(value, fallback) {
  if (value === undefined || value === null || value === '') return fallback;
  const num = Number(value);
  return Number.isFinite(num) && num > 0 ? Math.round(num) : fallback;
}

function createOperatorMcpConnection({
  binaryPath,
  ipcEndpoint = '',
  configPath = '',
  headless = true,
  autoLaunch = false,
  env = process.env,
  getConfig = null,
  idleTimeoutMs = DEFAULT_IDLE_TIMEOUT_MS,
  bootTimeoutMs = DEFAULT_BOOT_TIMEOUT_MS,
  shutdownGraceMs = DEFAULT_SHUTDOWN_GRACE_MS,
  rpcTimeoutMs = DEFAULT_RPC_TIMEOUT_MS,
  spawnProcess = spawn,
  redactDiagnostic = null,
  onDead = null,
}) {
  let child = null;
  let rl = null;
  let readyPromise = null;
  let disposed = false;
  let alive = false;
  let daemonAttached = false;
  let nextId = 0;
  let idleTimer = null;
  let stderrTail = createStderrCollector();
  const pending = new Map();

  function effectiveIdleTimeoutMs() {
    return getConfig ? getConfig().idleTimeoutMs : idleTimeoutMs;
  }

  function effectiveBootTimeoutMs() {
    return getConfig ? getConfig().bootTimeoutMs : bootTimeoutMs;
  }

  function effectiveShutdownGraceMs() {
    return getConfig ? getConfig().shutdownGraceMs : shutdownGraceMs;
  }

  function effectiveRpcTimeoutMs() {
    return getConfig ? getConfig().rpcTimeoutMs : rpcTimeoutMs;
  }

  function clearIdleTimer() {
    if (idleTimer) {
      clearTimeout(idleTimer);
      idleTimer = null;
    }
  }

  function syncChildRef() {
    if (!child) return;
    if (pending.size > 0) {
      child.ref?.();
    } else {
      child.unref?.();
    }
  }

  function touchIdle() {
    clearIdleTimer();
    const idleMs = effectiveIdleTimeoutMs();
    if (disposed || !alive || idleMs <= 0 || pending.size > 0) return;
    idleTimer = setTimeout(() => {
      if (pending.size === 0 && alive && !disposed) {
        void close('idle_timeout');
      }
    }, idleMs);
    idleTimer.unref?.();
  }

  function writeLine(payload) {
    if (!child || !child.stdin || child.stdin.destroyed || child.exitCode !== null || child.killed) {
      const err = new Error('Persistent kikidive MCP stdin is not writable.');
      err.code = 'mcp_disconnected';
      throw err;
    }
    child.stdin.write(JSON.stringify(payload) + '\n', 'utf8');
  }

  function sendNotification(method, params = {}) {
    try {
      writeLine({ jsonrpc: '2.0', method, params });
    } catch {
      // Best-effort notification (e.g. notifications/cancelled on an already closing stream).
    }
  }

  function failAllPending(errorFactory) {
    for (const [id, entry] of pending.entries()) {
      pending.delete(id);
      if (entry.timer) clearTimeout(entry.timer);
      entry.cleanupAbort?.();
      entry.reject(errorFactory(entry));
    }
    syncChildRef();
  }

  function destroyStreams(proc, lineReader) {
    try { lineReader?.close?.(); } catch {}
    try { proc?.stdin?.destroy?.(); } catch {}
    try { proc?.stdout?.destroy?.(); } catch {}
    try { proc?.stderr?.destroy?.(); } catch {}
  }

  function sendRawRequest(proc, method, params, {
    timeoutMs = undefined,
    signal = null,
    abortable = true,
    abortErrorCode = 'caller_cancelled',
    abortDetail = 'Operator MCP request was cancelled by caller signal.',
    timeoutErrorCode = 'operator_rpc_timeout',
  } = {}) {
    if (signal?.aborted) {
      const err = new Error(abortDetail);
      err.code = abortErrorCode;
      err.abortedBeforeSend = true;
      return Promise.reject(err);
    }

    const id = ++nextId;
    const isToolCall = method === 'tools/call';
    const effectiveTimeoutMs = normalizeOptionalRpcTimeoutMs(timeoutMs, effectiveRpcTimeoutMs());

    return new Promise((resolve, reject) => {
      let settled = false;

      const entry = {
        id,
        method,
        isToolCall,
        written: false,
        timer: null,
        cleanupAbort: null,
        resolve: (val) => {
          if (settled) return;
          settled = true;
          if (entry.timer) clearTimeout(entry.timer);
          entry.cleanupAbort?.();
          touchIdle();
          resolve(val);
        },
        reject: (err) => {
          if (settled) return;
          settled = true;
          if (entry.timer) clearTimeout(entry.timer);
          entry.cleanupAbort?.();
          touchIdle();
          reject(err);
        },
      };

      const onAbort = () => {
        if (settled || !pending.has(id)) return;
        pending.delete(id);
        syncChildRef();
        sendNotification('notifications/cancelled', { requestId: id, reason: abortErrorCode });
        const err = new Error(abortDetail);
        err.code = abortErrorCode;
        err.aborted = true;
        err.written = Boolean(entry.isToolCall && entry.written);
        entry.reject(err);
      };

      if (signal && abortable) {
        if (signal.aborted) {
          const err = new Error(abortDetail);
          err.code = abortErrorCode;
          err.abortedBeforeSend = true;
          reject(err);
          return;
        }
        signal.addEventListener('abort', onAbort, { once: true });
        entry.cleanupAbort = () => signal.removeEventListener('abort', onAbort);
      }

      if (effectiveTimeoutMs > 0) {
        entry.timer = setTimeout(() => {
          if (settled || !pending.has(id)) return;
          pending.delete(id);
          syncChildRef();
          sendNotification('notifications/cancelled', { requestId: id, reason: timeoutErrorCode });
          const err = new Error(`Operator MCP request "${method}" timed out after ${effectiveTimeoutMs}ms.`);
          err.code = timeoutErrorCode;
          err.timedOut = true;
          err.written = Boolean(entry.isToolCall && entry.written);
          entry.reject(err);
        }, effectiveTimeoutMs);
        entry.timer.unref?.();
      }

      clearIdleTimer();
      pending.set(id, entry);
      syncChildRef();

      try {
        const line = JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n';
        if (!proc || !proc.stdin || proc.stdin.destroyed || proc.exitCode !== null || proc.killed) {
          throw Object.assign(new Error('Persistent kikidive MCP stdin is closed.'), { code: 'mcp_disconnected' });
        }
        proc.stdin.write(line, 'utf8');
        entry.written = true;
      } catch (writeErr) {
        pending.delete(id);
        syncChildRef();
        const err = writeErr instanceof Error ? writeErr : new Error(String(writeErr));
        if (!err.code) err.code = 'mcp_disconnected';
        err.disconnected = true;
        err.written = Boolean(entry.isToolCall && entry.written);
        entry.reject(err);
      }
    });
  }

  async function ensureReady() {
    if (disposed) {
      throw Object.assign(new Error('Persistent kikidive MCP client has been disposed.'), {
        code: 'mcp_disposed',
        preStartFailure: true,
      });
    }
    if (alive && child && child.exitCode === null && !child.killed) {
      touchIdle();
      return child;
    }
    if (readyPromise) {
      return readyPromise;
    }

    readyPromise = (async () => {
      stderrTail = createStderrCollector();
      const argv = buildOperatorMcpArgs({ ipcEndpoint, configPath, headless, autoLaunch });
      let proc;
      try {
        const childEnv = {
          ...(env && typeof env === 'object' ? env : process.env),
          KIKI_DIVE_FORBID_STANDALONE_EGO: '1',
        };
        proc = spawnProcess(binaryPath, argv, {
          stdio: ['pipe', 'pipe', 'pipe'],
          windowsHide: true,
          shell: false,
          env: childEnv,
        });
      } catch (spawnErr) {
        const err = new Error(`Failed to spawn ${binaryPath} mcp: ${spawnErr?.message || String(spawnErr)}`);
        err.code = 'cli_spawn_failed';
        err.preStartFailure = true;
        err.written = false;
        throw err;
      }

      if (!proc || !proc.stdin || !proc.stdout) {
        const err = new Error(`Failed to spawn ${binaryPath} mcp: stdio pipes unavailable.`);
        err.code = 'cli_spawn_failed';
        err.preStartFailure = true;
        err.written = false;
        throw err;
      }

      child = proc;
      proc.stdin.on('error', () => {});
      proc.stderr?.on('data', (chunk) => {
        stderrTail.append(chunk);
      });

      const lineReader = createInterface({ input: proc.stdout, crlfDelay: Infinity });
      rl = lineReader;

      let bootComplete = false;

      const handleDisconnect = (reason, { exitCode = null, exitSignal = null, spawnError = null } = {}) => {
        clearIdleTimer();
        const wasAlive = alive;
        alive = false;
        if (child === proc) {
          child = null;
          rl = null;
        }
        destroyStreams(proc, lineReader);
        const rawStderr = stderrTail.toString();
        const stderrText = typeof redactDiagnostic === 'function' ? redactDiagnostic(rawStderr) : rawStderr;
        const isUnsupportedSubcommand = !bootComplete && OLD_MCP_SUBCOMMAND_RE.test(stderrText);
        failAllPending((entry) => {
          const detail = stderrText
            ? `${reason} (stderr: ${stderrText})`
            : reason;
          const err = new Error(detail);
          err.code = spawnError ? 'cli_spawn_failed' : 'mcp_disconnected';
          err.disconnected = true;
          err.exitCode = exitCode;
          err.exitSignal = exitSignal;
          err.stderr = stderrText;
          err.written = bootComplete ? Boolean(entry.isToolCall && entry.written) : false;
          err.preStartFailure = !bootComplete;
          err.mcpUnsupportedSubcommand = isUnsupportedSubcommand;
          return err;
        });
        if (wasAlive || !bootComplete) {
          try { onDead?.({ isUnsupportedSubcommand, stderrText }); } catch {}
        }
      };

      lineReader.on('line', (line) => {
        const trimmed = line.trim();
        if (!trimmed) return;
        let msg;
        try {
          msg = JSON.parse(trimmed);
        } catch {
          return;
        }
        if (msg.id === undefined || msg.id === null) return;
        const entry = pending.get(msg.id);
        if (!entry) return;
        pending.delete(msg.id);
        syncChildRef();
        if (msg.error && typeof msg.error === 'object') {
          const rpcErr = new Error(msg.error.message || 'MCP JSON-RPC error');
          rpcErr.isJsonRpcError = true;
          rpcErr.rpcCode = msg.error.code;
          rpcErr.rpcData = msg.error.data;
          entry.reject(rpcErr);
        } else {
          entry.resolve(msg.result);
        }
      });

      proc.once('error', (err) => {
        handleDisconnect(`Persistent kikidive MCP process error: ${err?.message || String(err)}`, {
          spawnError: err,
        });
      });

      proc.once('exit', (exitCode, exitSignal) => {
        handleDisconnect(
          `Persistent kikidive MCP process exited (code=${String(exitCode)}, signal=${String(exitSignal)})`,
          { exitCode, exitSignal },
        );
      });

      try {
        await sendRawRequest(
          proc,
          'initialize',
          {
            protocolVersion: MCP_PROTOCOL_VERSION,
            capabilities: {},
            clientInfo: { name: 'kiki-dive-operator', version: '2.0.0' },
          },
          {
            timeoutMs: effectiveBootTimeoutMs(),
            abortable: false,
            timeoutErrorCode: 'mcp_boot_timeout',
          },
        );
        // Complete lightweight MCP handshake without paying a redundant tools/list roundtrip.
        sendNotification('notifications/initialized', {});
        bootComplete = true;
        alive = true;
        touchIdle();
        return proc;
      } catch (initErr) {
        alive = false;
        if (child === proc) {
          child = null;
          rl = null;
        }
        try { proc.stdin?.end?.(); } catch {}
        // Only gently stop the wedged kikidive mcp child itself; never tree-kill a shared daemon.
        try { proc.kill(); } catch {}
        destroyStreams(proc, lineReader);
        if (initErr && typeof initErr === 'object') {
          initErr.preStartFailure = true;
          initErr.written = false;
          if (!initErr.stderr) {
            const rawStderr = stderrTail.toString();
            const stderrText = typeof redactDiagnostic === 'function' ? redactDiagnostic(rawStderr) : rawStderr;
            initErr.stderr = stderrText;
            if (OLD_MCP_SUBCOMMAND_RE.test(stderrText)) {
              initErr.mcpUnsupportedSubcommand = true;
            }
          }
        }
        throw initErr;
      }
    })().finally(() => {
      readyPromise = null;
    });

    return readyPromise;
  }

  async function callTool(toolName, args, opts = {}) {
    if (opts.signal?.aborted) {
      const err = new Error(opts.abortDetail || 'Operator MCP request was cancelled by caller signal.');
      err.code = opts.abortErrorCode || 'caller_cancelled';
      err.abortedBeforeSend = true;
      throw err;
    }
    const proc = await ensureReady();
    return sendRawRequest(
      proc,
      'tools/call',
      { name: toolName, arguments: isPlainObject(args) ? args : {} },
      opts,
    );
  }

  async function close(reason = 'disposed') {
    clearIdleTimer();
    alive = false;
    const proc = child;
    const lineReader = rl;
    child = null;
    rl = null;

    failAllPending((entry) => {
      const err = new Error(`Persistent kikidive MCP client closed (${reason}).`);
      err.code = 'mcp_disconnected';
      err.disconnected = true;
      err.written = Boolean(entry.isToolCall && entry.written);
      return err;
    });

    if (!proc) {
      destroyStreams(null, lineReader);
      return;
    }

    // Close stdin first so rmcp AsyncRwTransport exits cleanly in ~1-5ms without force-killing.
    try { proc.stdin?.end?.(); } catch {}

    await new Promise((resolve) => {
      if (proc.exitCode !== null || proc.signalCode !== null) {
        resolve();
        return;
      }
      // Keep child and bounded teardown timers referenced until exit settles so top-level
      // `await dispose()` never starves the Node event loop with exit code 13.
      proc.ref?.();
      let finished = false;
      let forceTimer = null;
      const done = () => {
        if (finished) return;
        finished = true;
        clearTimeout(killTimer);
        if (forceTimer) clearTimeout(forceTimer);
        proc.removeListener?.('exit', done);
        proc.unref?.();
        resolve();
      };
      const killTimer = setTimeout(() => {
        // Never taskkill /T so a shared resident daemon is never affected.
        try { proc.kill(); } catch {}
        forceTimer = setTimeout(done, 250);
      }, effectiveShutdownGraceMs());
      proc.once('exit', done);
    });

    destroyStreams(proc, lineReader);
  }

  async function dispose() {
    disposed = true;
    await close('disposed');
  }

  return {
    isAlive: () => Boolean(alive && child && child.exitCode === null && !child.killed),
    pendingCount: () => pending.size,
    autoLaunch: Boolean(autoLaunch),
    isDaemonAttached: () => daemonAttached,
    markDaemonAttached: () => { daemonAttached = true; },
    rescheduleIdle: () => { touchIdle(); },
    callTool,
    close,
    dispose,
  };
}

export function createOperatorMcpPool({
  idleTimeoutMs = DEFAULT_IDLE_TIMEOUT_MS,
  bootTimeoutMs = DEFAULT_BOOT_TIMEOUT_MS,
  shutdownGraceMs = DEFAULT_SHUTDOWN_GRACE_MS,
  rpcTimeoutMs = DEFAULT_RPC_TIMEOUT_MS,
  redactDiagnostic = null,
} = {}) {
  const poolConfig = {
    idleTimeoutMs: normalizeNonNegativeMs(idleTimeoutMs, DEFAULT_IDLE_TIMEOUT_MS),
    bootTimeoutMs: normalizePositiveMs(bootTimeoutMs, DEFAULT_BOOT_TIMEOUT_MS),
    shutdownGraceMs: normalizeNonNegativeMs(shutdownGraceMs, DEFAULT_SHUTDOWN_GRACE_MS),
    rpcTimeoutMs: normalizeOptionalRpcTimeoutMs(rpcTimeoutMs, DEFAULT_RPC_TIMEOUT_MS),
  };
  const connections = new Map();
  const unsupportedKeys = new Set();
  const resolvedBinaryByHint = new Map();
  let disposed = false;

  function configure(next = {}) {
    if (!next || typeof next !== 'object') return;
    let idleChanged = false;
    if (next.idleTimeoutMs !== undefined) {
      const parsed = normalizeNonNegativeMs(next.idleTimeoutMs, poolConfig.idleTimeoutMs);
      if (parsed !== poolConfig.idleTimeoutMs) {
        poolConfig.idleTimeoutMs = parsed;
        idleChanged = true;
      }
    }
    if (next.bootTimeoutMs !== undefined) {
      poolConfig.bootTimeoutMs = normalizePositiveMs(next.bootTimeoutMs, poolConfig.bootTimeoutMs);
    }
    if (next.shutdownGraceMs !== undefined) {
      poolConfig.shutdownGraceMs = normalizeNonNegativeMs(next.shutdownGraceMs, poolConfig.shutdownGraceMs);
    }
    if (next.rpcTimeoutMs !== undefined) {
      poolConfig.rpcTimeoutMs = normalizeOptionalRpcTimeoutMs(next.rpcTimeoutMs, poolConfig.rpcTimeoutMs);
    }
    if (idleChanged) {
      for (const conn of connections.values()) {
        conn.rescheduleIdle?.();
      }
    }
  }

  function resolveCachedLiveBinary({
    binaryPath = '',
    bridgeBinaryPath = '',
    ipcEndpoint = '',
    configPath = '',
    hostPlatform = process.platform,
  } = {}) {
    if (disposed) return '';
    const trimmedBin = typeof binaryPath === 'string' ? binaryPath.trim() : '';
    if (trimmedBin) {
      return hasLiveConnection({ binaryPath: trimmedBin, ipcEndpoint, configPath, hostPlatform }) ? trimmedBin : '';
    }
    const hintKey = `${typeof bridgeBinaryPath === 'string' ? bridgeBinaryPath.trim() : ''}\0${typeof ipcEndpoint === 'string' ? ipcEndpoint.trim() : ''}\0${typeof configPath === 'string' ? configPath.trim() : ''}`;
    const candidate = resolvedBinaryByHint.get(hintKey);
    if (!candidate) return '';
    if (hasLiveConnection({ binaryPath: candidate, ipcEndpoint, configPath, hostPlatform })) {
      return candidate;
    }
    resolvedBinaryByHint.delete(hintKey);
    return '';
  }

  function rememberResolvedBinary({
    binaryPath = '',
    bridgeBinaryPath = '',
    ipcEndpoint = '',
    configPath = '',
    resolvedPath = '',
  } = {}) {
    if (disposed || !resolvedPath) return;
    if (typeof binaryPath === 'string' && binaryPath.trim()) return;
    const hintKey = `${typeof bridgeBinaryPath === 'string' ? bridgeBinaryPath.trim() : ''}\0${typeof ipcEndpoint === 'string' ? ipcEndpoint.trim() : ''}\0${typeof configPath === 'string' ? configPath.trim() : ''}`;
    resolvedBinaryByHint.set(hintKey, resolvedPath);
  }

  function getOrCreateConnection({
    binaryPath,
    ipcEndpoint = '',
    configPath = '',
    headless = true,
    autoLaunch = false,
    env = process.env,
    hostPlatform = process.platform,
    spawnProcess = spawn,
  }) {
    const key = buildOperatorMcpIdentityKey({ binaryPath, ipcEndpoint, configPath, hostPlatform });
    let conn = connections.get(key);
    let evictedConn = null;
    // Reuse a live connection across read/write calls on the same (binary, endpoint, config) key;
    // only replace an unattached --no-auto-launch connection if a caller now requires autoLaunch.
    if (conn && autoLaunch && !conn.autoLaunch && !conn.isDaemonAttached()) {
      evictedConn = conn;
      connections.delete(key);
      conn = null;
    }
    if (!conn) {
      conn = createOperatorMcpConnection({
        binaryPath,
        ipcEndpoint,
        configPath,
        headless,
        autoLaunch,
        env,
        getConfig: () => poolConfig,
        spawnProcess,
        redactDiagnostic,
        onDead: ({ isUnsupportedSubcommand }) => {
          if (connections.get(key) === conn) {
            connections.delete(key);
          }
          if (isUnsupportedSubcommand) {
            unsupportedKeys.add(key);
          }
        },
      });
      connections.set(key, conn);
    }
    return { key, conn, evictedConn };
  }

  function hasLiveConnection({
    binaryPath = '',
    ipcEndpoint = '',
    configPath = '',
    hostPlatform = process.platform,
  } = {}) {
    const key = buildOperatorMcpIdentityKey({ binaryPath, ipcEndpoint, configPath, hostPlatform });
    const conn = connections.get(key);
    return Boolean(conn && conn.isAlive());
  }

  function isMarkedUnsupported({
    binaryPath = '',
    ipcEndpoint = '',
    configPath = '',
    hostPlatform = process.platform,
  } = {}) {
    const key = buildOperatorMcpIdentityKey({ binaryPath, ipcEndpoint, configPath, hostPlatform });
    return unsupportedKeys.has(key);
  }

  async function callTool({
    binaryPath,
    ipcEndpoint = '',
    configPath = '',
    headless = true,
    autoLaunch = false,
    env = process.env,
    hostPlatform = process.platform,
    spawnProcess = spawn,
    toolName,
    args,
    timeoutMs = undefined,
    signal = null,
    abortable = true,
    abortErrorCode = 'caller_cancelled',
    abortDetail = 'Operator MCP request was cancelled by caller signal.',
    timeoutErrorCode = 'operator_rpc_timeout',
    retryOnDisconnect = false,
  }) {
    if (disposed) {
      return { ok: false, fallbackToCli: true };
    }
    const key = buildOperatorMcpIdentityKey({ binaryPath, ipcEndpoint, configPath, hostPlatform });
    if (unsupportedKeys.has(key)) {
      return { ok: false, fallbackToCli: true, mcpUnsupported: true };
    }

    const maxAttempts = retryOnDisconnect ? 2 : 1;
    let lastError = null;

    for (let attempt = 0; attempt < maxAttempts; attempt += 1) {
      const { conn, evictedConn } = getOrCreateConnection({
        binaryPath,
        ipcEndpoint,
        configPath,
        headless,
        autoLaunch,
        env,
        hostPlatform,
        spawnProcess,
      });
      if (evictedConn) {
        await evictedConn.close('upgrade_auto_launch').catch(() => {});
      }

      try {
        const result = await conn.callTool(toolName, args, {
          timeoutMs: normalizePositiveMs(timeoutMs, poolConfig.rpcTimeoutMs),
          signal,
          abortable,
          abortErrorCode,
          abortDetail,
          timeoutErrorCode,
        });
        if (result?.isError !== true) {
          conn.markDaemonAttached();
        }
        return { ok: true, result };
      } catch (err) {
        lastError = err;
        if (err?.abortedBeforeSend || err?.aborted || err?.isJsonRpcError) {
          return { ok: false, error: err };
        }
        if (err?.timedOut) {
          if (err?.preStartFailure) {
            if (connections.get(key) === conn) {
              connections.delete(key);
            }
            await conn.close('boot_timeout').catch(() => {});
          }
          return { ok: false, error: err };
        }
        if (err?.mcpUnsupportedSubcommand) {
          unsupportedKeys.add(key);
          if (connections.get(key) === conn) {
            connections.delete(key);
          }
          return { ok: false, fallbackToCli: true, mcpUnsupported: true, error: err };
        }
        // Evict broken connection before optional read-only retry.
        if (connections.get(key) === conn) {
          connections.delete(key);
        }
        await conn.close('transport_error').catch(() => {});

        if (err?.preStartFailure && !err?.written) {
          // Boot failed before tools/call was ever written (e.g. bad --config, --no-auto-launch offline, or non-MCP binary).
          return { ok: false, fallbackToCli: true, error: err };
        }

        const canRetry = retryOnDisconnect
          && attempt + 1 < maxAttempts
          && !disposed
          && !signal?.aborted
          && Boolean(err?.disconnected);
        if (!canRetry) {
          return { ok: false, error: err };
        }
      }
    }

    return { ok: false, error: lastError };
  }

  async function dispose() {
    disposed = true;
    const active = [...connections.values()];
    connections.clear();
    resolvedBinaryByHint.clear();
    await Promise.allSettled(active.map((conn) => conn.dispose()));
  }

  return {
    callTool,
    configure,
    hasLiveConnection,
    isMarkedUnsupported,
    resolveCachedLiveBinary,
    rememberResolvedBinary,
    activeCount: () => connections.size,
    dispose,
  };
}
