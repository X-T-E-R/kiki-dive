import { spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { existsSync, statSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  OPERATOR_MAX_SAFE_INT,
  REASONING_EFFORTS,
  isUuidString,
  validateOperatorControlArgs,
  validateOperatorTaskContract,
} from './definitions.mjs';
import { createOperatorMcpPool, createStderrCollector, createUtf8StreamCollector } from './operator-mcp-client.mjs';
import { PREREQUISITE_VERSION, resolveNeutralTargetSpec } from './prerequisite-installer.mjs';

export { createOperatorMcpPool };

const LIB_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(LIB_DIR, '..', '..', '..');
const DEFAULT_CLI_TIMEOUT_MS = 180_000;
const DEFAULT_OPERATOR_RPC_TIMEOUT_MS = 30_000;
const DEFAULT_OPERATOR_CANCEL_WAIT_MS = 10_000;
const MAX_OPERATOR_STDOUT_BYTES = 16 * 1024 * 1024;
const OPERATOR_RECEIPT_STATUSES = new Set(['completed', 'needs_human', 'blocked', 'cancelled', 'failed']);
const OPERATOR_TASK_STATES = new Set(['running', 'cancelling', 'finished']);
const OPERATOR_SESSION_STATES = new Set(['idle', 'running', 'paused_human', 'awaiting_input']);
const OPERATOR_DISPOSITIONS = new Set(['started', 'queued', 'steered', 'rejected']);
const OPERATOR_SUBMISSION_DELIVERIES = new Set(['stored', 'forwarded', 'applied', 'unknown', 'rejected']);
const OPERATOR_DISCOVER_SCOPE_SET = new Set(['summary', 'models', 'targets', 'tools', 'schema']);
const OPERATOR_STEER_DELIVERIES = new Set(['queued', 'forwarded']);
const OLD_CLI_V2_UNSUPPORTED_RE = /\b(unrecognized subcommand|unexpected argument|unknown (?:option|flag|subcommand)|invalid subcommand|wasn't expected)\b/i;
const DAEMON_V2_UNSUPPORTED_DETAIL_RE = /\b(unknown variant\s+`?(?:operator_run_v2|operator_control_v2|OperatorRunV2|OperatorControlV2)|unsupported_protocol_version|does not support operator(?: protocol)? v2|operator_v2_unsupported)\b/i;
const OPERATOR_PRE_ADMISSION_ERRORS = new Set([
  'invalid_input',
  'invalid_request',
  'invalid_usage',
  'invalid_contract',
  'invalid_surface_plan',
  'incompatible_selection',
  'unsupported_check',
  'unsupported_target',
  'unsupported_version',
  'unsupported_protocol_version',
  'operator_v2_unsupported',
  'cli_binary_not_found',
  'cli_spawn_failed',
  'service_unavailable',
  'operator_unavailable',
  'config_mismatch',
  'model_route_unconfigured',
  'engine_unavailable',
  'browser_owned_by_kiki_host',
  'attached_owner_write_requires_device_ipc',
  'budget_unsupported',
  'busy',
  'desktop_busy',
  'target_busy',
  'human_takeover_active',
  'background_strict_denied',
  'task_exists',
  'task_running',
  'id_conflict',
  'session_not_found',
  'handoff_required',
  'reply_to_required',
  'stale_reply_to',
  'turn_changed',
  'model_switch_failed',
  'artifact_not_found',
  'artifact_task_mismatch',
  'artifact_expired',
  'artifact_integrity_mismatch',
  'steer_rejected',
  'unknown_task',
  'task_finished',
  'task_cancelling',
  'resume_not_found',
  'resume_unavailable',
  'resume_incomplete',
  'resume_target_mismatch',
  'config',
  'usage',
]);

export const DIVE_CLI_BINARY_NAMES = Object.freeze(['kikidive', 'rust-cua']);
export const VALID_REASONING_EFFORTS = Object.freeze([...REASONING_EFFORTS]);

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

function platformBinaryNames(hostPlatform) {
  if (hostPlatform === 'win32') {
    return DIVE_CLI_BINARY_NAMES.flatMap((name) => [`${name}.exe`, name]);
  }
  return [...DIVE_CLI_BINARY_NAMES];
}

/**
 * Probe for the kikidive standalone CLI binary in unified §6.3 priority order:
 * 1) explicit cliBinaryPath setting (if non-empty and broken, fails loudly — NEVER silently falls back to PATH)
 * 2) explicit env override (KIKI_DIVE_CLI_BIN / RUSTCUA_CLI_BIN)
 * 3) Kiki Desktop/SEA bundled `native/<target>/runtime/kikidive[.exe]`
 * 4) Kiki managed prerequisite path (`managedCliBinaryPath` or `<dataDir>/runtime/<version>/<target>/kikidive[.exe]`)
 * 5) independent user install (`~/.kikidive/bin`, Unix `$XDG_BIN_HOME` / `~/.local/bin`, `~/.cargo/bin`)
 * 6) PATH directories
 * 7) repo-relative target/{release,debug}
 */
export function probeDiveCliBinary({
  binaryPath = '',
  managedBinaryPath = '',
  bundledRuntimeDir = '',
  kikiHome = '',
  dataDir = '',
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
    // §6.3 hard rule: an explicit broken cliBinaryPath MUST report an explicit error
    // rather than silently falling back to PATH or another binary.
    return {
      found: false,
      path: '',
      source: null,
      explicitInvalid: true,
      explicitPath: trimmedExplicit,
      errorCode: 'explicit_cli_binary_invalid',
      errorMessage: `Explicit cliBinaryPath "${trimmedExplicit}" does not exist or is not a regular file.`,
      searched,
    };
  }

  for (const envKey of ['KIKI_DIVE_CLI_BIN', 'RUSTCUA_CLI_BIN']) {
    const hit = checkCandidate(env?.[envKey], 'env');
    if (hit) return hit;
  }

  const names = platformBinaryNames(hostPlatform);
  const targetSpec = resolveNeutralTargetSpec(hostPlatform, hostArch);
  const targetTriple = targetSpec?.target || '';

  // 3) Kiki Desktop/SEA bundled native/<target>/runtime/kikidive[.exe]
  const bundledDirs = [];
  if (typeof bundledRuntimeDir === 'string' && bundledRuntimeDir.trim()) {
    bundledDirs.push(bundledRuntimeDir.trim());
  }
  if (typeof env?.KIKI_DIVE_BUNDLED_RUNTIME_DIR === 'string' && env.KIKI_DIVE_BUNDLED_RUNTIME_DIR.trim()) {
    bundledDirs.push(env.KIKI_DIVE_BUNDLED_RUNTIME_DIR.trim());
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
  for (const dir of bundledDirs) {
    for (const name of names) {
      const hit = checkCandidate(path.join(dir, name), 'bundled');
      if (hit) return hit;
    }
  }

  // 4) Kiki managed prerequisite path (`managedCliBinaryPath` + `<dataDir>/runtime/<version>/<target>/`)
  const trimmedManaged = typeof managedBinaryPath === 'string' ? managedBinaryPath.trim() : '';
  if (trimmedManaged) {
    // Prefer complete sibling `<dirname>/runtime/<version>/<target>/kikidive[.exe]` bundle when present
    if (targetTriple) {
      const managedBundleDir = path.join(path.dirname(trimmedManaged), 'runtime', PREREQUISITE_VERSION, targetTriple);
      for (const name of names) {
        const hit = checkCandidate(path.join(managedBundleDir, name), 'managed');
        if (hit) return hit;
      }
    }
    const managedHit = checkCandidate(trimmedManaged, 'managed');
    if (managedHit) return managedHit;
  }
  if (targetTriple) {
    const managedRoots = [];
    if (typeof dataDir === 'string' && dataDir.trim()) {
      managedRoots.push(path.join(dataDir.trim(), 'runtime', PREREQUISITE_VERSION, targetTriple));
    }
    const effectiveKikiHome = (typeof kikiHome === 'string' && kikiHome.trim())
      ? kikiHome.trim()
      : (typeof env?.KIKI_HOME === 'string' && env.KIKI_HOME.trim() ? env.KIKI_HOME.trim() : '');
    if (effectiveKikiHome) {
      managedRoots.push(path.join(effectiveKikiHome, 'plugins', 'data', 'kiki-dive', 'runtime', PREREQUISITE_VERSION, targetTriple));
    }
    for (const dir of managedRoots) {
      for (const name of names) {
        const hit = checkCandidate(path.join(dir, name), 'managed');
        if (hit) return hit;
      }
    }
  }

  // 5) Independent user install (~/.kikidive/bin, Unix $XDG_BIN_HOME / ~/.local/bin, ~/.cargo/bin)
  const xdgBinHome = hostPlatform !== 'win32' && typeof env?.XDG_BIN_HOME === 'string' && env.XDG_BIN_HOME.trim()
    ? env.XDG_BIN_HOME.trim()
    : '';
  const userBinDirs = [];
  if (typeof homeDir === 'string' && homeDir.trim()) {
    userBinDirs.push(path.join(homeDir, '.kikidive', 'bin'));
    if (xdgBinHome) userBinDirs.push(xdgBinHome);
    if (hostPlatform !== 'win32') {
      userBinDirs.push(path.join(homeDir, '.local', 'bin'));
    }
    userBinDirs.push(path.join(homeDir, '.cargo', 'bin'));
  } else if (xdgBinHome) {
    userBinDirs.push(xdgBinHome);
  }
  for (const dir of userBinDirs) {
    for (const name of names) {
      const hit = checkCandidate(path.join(dir, name), 'home');
      if (hit) return hit;
    }
  }

  // 6) PATH directories
  for (const dir of splitPathEnv(env, hostPlatform)) {
    for (const name of names) {
      const hit = checkCandidate(path.join(dir, name), 'path');
      if (hit) return hit;
    }
  }

  // 7) Repo-relative target/{release,debug}
  if (typeof repoRoot === 'string' && repoRoot.trim()) {
    for (const profile of ['release', 'debug']) {
      for (const name of names) {
        const hit = checkCandidate(path.join(repoRoot, 'target', profile, name), 'repo');
        if (hit) return hit;
      }
    }
  }

  return { found: false, path: '', source: null, searched };
}

export function resolveDiveCliBinaryPath(options = {}) {
  return probeDiveCliBinary(options).path;
}

export const KIKI_DIVE_FORBID_STANDALONE_EGO_ENV = 'KIKI_DIVE_FORBID_STANDALONE_EGO';
export const MANAGED_BROWSER_OWNER_CAPABILITY = 'managed_browser_owner.v1';

export function withForbidStandaloneEgoEnv(env = process.env) {
  return {
    ...(env && typeof env === 'object' ? env : {}),
    [KIKI_DIVE_FORBID_STANDALONE_EGO_ENV]: '1',
  };
}

export function hasManagedBrowserOwnerCapability(statusPayload) {
  if (!statusPayload || typeof statusPayload !== 'object') return false;
  const list = Array.isArray(statusPayload.operator_capabilities)
    ? statusPayload.operator_capabilities
    : (Array.isArray(statusPayload.status?.operator_capabilities) ? statusPayload.status.operator_capabilities : null);
  return Array.isArray(list) && list.includes(MANAGED_BROWSER_OWNER_CAPABILITY);
}

export function buildDiveDaemonStatusArgs({ ipcEndpoint = '' } = {}) {
  const args = ['--json'];
  const trimmedEndpoint = typeof ipcEndpoint === 'string' ? ipcEndpoint.trim() : '';
  if (trimmedEndpoint) {
    args.push('--ipc-endpoint', trimmedEndpoint);
  }
  args.push('daemon', 'status');
  return args;
}

export function buildDiveDaemonStartArgs({ ipcEndpoint = '', configPath = '', managed = false, lease = false } = {}) {
  const args = ['--json'];
  const trimmedConfig = typeof configPath === 'string' ? configPath.trim() : '';
  if (trimmedConfig) {
    args.push('--config', trimmedConfig);
  }
  const trimmedEndpoint = typeof ipcEndpoint === 'string' ? ipcEndpoint.trim() : '';
  if (trimmedEndpoint) {
    args.push('--ipc-endpoint', trimmedEndpoint);
  }
  args.push('daemon', 'start');
  if (managed) args.push('--managed');
  if (lease) args.push('--lease');
  return args;
}

export function buildDiveDaemonAttachArgs({ runtimeInstance = '', ipcEndpoint = '', configPath = '', json = true } = {}) {
  const args = [];
  if (json) args.push('--json');
  const trimmedConfig = typeof configPath === 'string' ? configPath.trim() : '';
  if (trimmedConfig) {
    args.push('--config', trimmedConfig);
  }
  const trimmedEndpoint = typeof ipcEndpoint === 'string' ? ipcEndpoint.trim() : '';
  if (trimmedEndpoint) {
    args.push('--ipc-endpoint', trimmedEndpoint);
  }
  args.push('daemon', 'attach');
  const trimmedInst = typeof runtimeInstance === 'string' ? runtimeInstance.trim() : '';
  if (trimmedInst) {
    args.push('--runtime-instance', trimmedInst);
  }
  return args;
}

export function buildDiveTargetsListArgs({ ipcEndpoint = '' } = {}) {
  const args = ['--json'];
  const trimmedEndpoint = typeof ipcEndpoint === 'string' ? ipcEndpoint.trim() : '';
  if (trimmedEndpoint) {
    args.push('--ipc-endpoint', trimmedEndpoint);
  }
  args.push('targets', 'list');
  return args;
}

const defaultDaemonStartInFlight = new Map();

function resolveDiveCliBinaryWithBridgeFallback({
  binaryPath = '',
  managedBinaryPath = '',
  bundledRuntimeDir = '',
  kikiHome = '',
  dataDir = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  hostArch = process.arch,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  exists = existsSync,
  stat = statSync,
} = {}) {
  let probe = probeDiveCliBinary({
    binaryPath,
    managedBinaryPath,
    bundledRuntimeDir,
    kikiHome,
    dataDir,
    env,
    hostPlatform,
    hostArch,
    homeDir,
    repoRoot,
    exists,
    stat,
  });

  if (!probe.found && !probe.explicitInvalid && typeof bridgeBinaryPath === 'string' && bridgeBinaryPath.trim()) {
    const bridgeDir = path.dirname(bridgeBinaryPath.trim());
    for (const name of platformBinaryNames(hostPlatform)) {
      const sibling = path.join(bridgeDir, name);
      if (isRegularFile(sibling, { exists, stat })) {
        probe = { found: true, path: sibling, source: 'bridge-sibling', searched: [...probe.searched, sibling] };
        break;
      }
    }
  }
  return probe;
}

function awaitWithOptionalSignal(promise, signal) {
  if (!signal) return promise;
  if (signal.aborted) {
    return Promise.resolve({ ok: false, code: 'aborted', aborted: true, message: 'Aborted while waiting for resident daemon startup.' });
  }
  return new Promise((resolve) => {
    let settled = false;
    const onAbort = () => {
      if (settled) return;
      settled = true;
      resolve({ ok: false, code: 'aborted', aborted: true, message: 'Aborted while waiting for resident daemon startup.' });
    };
    signal.addEventListener('abort', onAbort, { once: true });
    promise.then(
      (res) => {
        if (settled) return;
        settled = true;
        signal.removeEventListener('abort', onAbort);
        resolve(res);
      },
      (err) => {
        if (settled) return;
        settled = true;
        signal.removeEventListener('abort', onAbort);
        resolve({
          ok: false,
          code: 'service_unavailable',
          message: err?.message || String(err),
        });
      },
    );
  });
}

/**
 * Single-flight auto-launcher for the trayless headless resident Kiki Dive daemon.
 * Runs `kikidive --json daemon start` (with `windowsHide: true` on Windows) and shares
 * one in-flight promise across concurrent callers targeting the same binary/endpoint/config.
 */
export async function ensureDiveDaemonStarted({
  ipcEndpoint = '',
  configPath = '',
  binaryPath = '',
  managedBinaryPath = '',
  bundledRuntimeDir = '',
  kikiHome = '',
  dataDir = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  hostArch = process.arch,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  timeoutMs = 20_000,
  signal = null,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
  singleFlightMap = defaultDaemonStartInFlight,
} = {}) {
  if (signal?.aborted) {
    return { ok: false, code: 'aborted', aborted: true, message: 'Aborted before starting resident daemon.' };
  }

  const probe = resolveDiveCliBinaryWithBridgeFallback({
    binaryPath,
    managedBinaryPath,
    bundledRuntimeDir,
    kikiHome,
    dataDir,
    bridgeBinaryPath,
    env,
    hostPlatform,
    hostArch,
    homeDir,
    repoRoot,
    exists,
    stat,
  });

  if (!probe.found) {
    if (probe.explicitInvalid) {
      return {
        ok: false,
        code: probe.errorCode || 'explicit_cli_binary_invalid',
        binaryPath: probe.explicitPath,
        message: probe.errorMessage,
        searchedCandidates: probe.searched,
      };
    }
    return {
      ok: false,
      code: 'cli_binary_not_found',
      message: 'Kiki Dive CLI binary (kikidive) is not installed; cannot auto-start resident daemon. Install kikidive via Kiki prerequisite installer or place it in ~/.kikidive/bin.',
      searchedCandidates: probe.searched,
    };
  }

  const effectiveEndpoint = (typeof ipcEndpoint === 'string' && ipcEndpoint.trim())
    ? ipcEndpoint.trim()
    : ((typeof env?.RUSTCUA_IPC_ENDPOINT === 'string' && env.RUSTCUA_IPC_ENDPOINT.trim())
        ? env.RUSTCUA_IPC_ENDPOINT.trim()
        : '');
  const effectiveConfigPath = typeof configPath === 'string' ? configPath.trim() : '';
  const flightKey = `${hostPlatform === 'win32' ? probe.path.toLowerCase() : probe.path}\0${effectiveEndpoint}\0${effectiveConfigPath}`;

  let shared = singleFlightMap.get(flightKey);
  if (!shared) {
    const argv = buildDiveDaemonStartArgs({
      ipcEndpoint: effectiveEndpoint,
      configPath: effectiveConfigPath,
    });
    const parsedTimeout = timeoutMs === null ? 0 : Number(timeoutMs);
    const effectiveTimeoutMs = (timeoutMs === null || parsedTimeout === 0)
      ? 0
      : (Number.isFinite(parsedTimeout) && parsedTimeout > 0 ? Math.round(parsedTimeout) : 20_000);

    shared = new Promise((resolve) => {
      let child;
      try {
        child = spawnProcess(probe.path, argv, {
          stdio: ['ignore', 'pipe', 'pipe'],
          windowsHide: true,
          shell: false,
          env: withForbidStandaloneEgoEnv(env),
        });
      } catch (spawnErr) {
        resolve({
          ok: false,
          code: 'service_unavailable',
          binaryPath: probe.path,
          ipcEndpoint: effectiveEndpoint,
          message: `Failed to auto-start resident Kiki Dive daemon (${spawnErr?.message || String(spawnErr)}). Run \`kikidive daemon start --json\` to inspect startup diagnostics.`,
        });
        return;
      }
      if (!child) {
        resolve({
          ok: false,
          code: 'service_unavailable',
          binaryPath: probe.path,
          ipcEndpoint: effectiveEndpoint,
          message: 'Failed to auto-start resident Kiki Dive daemon (process handle unavailable). Run `kikidive daemon start --json` to inspect startup diagnostics.',
        });
        return;
      }

      let settled = false;
      const stdoutStream = createUtf8StreamCollector();
      const stderrStream = createStderrCollector();

      const finish = (payload) => {
        if (settled) return;
        settled = true;
        if (timer) clearTimeout(timer);
        resolve(payload);
      };

      const timer = effectiveTimeoutMs > 0
        ? setTimeout(() => {
            killProcessTree(child, hostPlatform, spawnProcess);
            finish({
              ok: false,
              code: 'service_unavailable',
              binaryPath: probe.path,
              ipcEndpoint: effectiveEndpoint,
              message: `Timed out auto-starting resident Kiki Dive daemon after ${effectiveTimeoutMs}ms. Run \`kikidive daemon start --json\` to inspect startup diagnostics.`,
            });
          }, effectiveTimeoutMs)
        : null;
      timer?.unref?.();

      child.stdout?.on('data', (chunk) => {
        stdoutStream.append(chunk);
      });
      child.stderr?.on('data', (chunk) => {
        stderrStream.append(chunk);
      });

      child.once('error', (err) => {
        finish({
          ok: false,
          code: 'service_unavailable',
          binaryPath: probe.path,
          ipcEndpoint: effectiveEndpoint,
          message: `Failed to auto-start resident Kiki Dive daemon (${err?.message || String(err)}). Run \`kikidive daemon start --json\` to inspect startup diagnostics.`,
        });
      });

      child.once('close', (exitCode) => {
        const stdoutText = stdoutStream.toString();
        const stderrText = stderrStream.toString();
        const parsed = parseDiveCliJsonOutput(stdoutText);
        if (exitCode === 0 && parsed && typeof parsed === 'object' && parsed.ok !== false) {
          const pid = Number.isInteger(parsed.pid) ? parsed.pid : null;
          finish({
            ok: true,
            pid,
            binaryPath: probe.path,
            ipcEndpoint: effectiveEndpoint,
          });
          return;
        }
        const extracted = extractCliStructuredError(parsed);
        const rawReason = extracted.message
          || stderrText
          || `exit code ${exitCode ?? 'unknown'}`;
        finish({
          ok: false,
          code: 'service_unavailable',
          exitCode,
          binaryPath: probe.path,
          ipcEndpoint: effectiveEndpoint,
          ...(stderrText ? { stderr: stderrText } : {}),
          message: `Failed to auto-start resident Kiki Dive daemon (${rawReason}). Run \`kikidive daemon start --json\` to start or diagnose the service.`,
        });
      });
    }).finally(() => {
      if (singleFlightMap.get(flightKey) === shared) {
        singleFlightMap.delete(flightKey);
      }
    });

    singleFlightMap.set(flightKey, shared);
  }

  return awaitWithOptionalSignal(shared, signal);
}

function managedLeaseHandle(child) {
  let detached = false;
  const running = () => child.exitCode == null && child.signalCode == null;
  function detach() {
    if (detached) return;
    detached = true;
    child.stdin?.end();
  }
  async function detachAndWait(timeoutMs = 1500) {
    detach();
    if (!running()) return;
    await new Promise(resolve => {
      const done = () => {
        clearTimeout(timer);
        child.off('exit', done);
        resolve();
      };
      const timer = setTimeout(done, timeoutMs);
      child.once('exit', done);
    });
  }
  return { child, detach, detachAndWait, isAlive: () => !detached && running() };
}

/**
 * Managed lazy starter with `attach lease` (§6.3 / W-2 contract):
 * Spawns `kikidive --json daemon start --managed --lease`, reads the first JSON receipt line,
 * and keeps `stdin` open until `leaseHandle.detach()` is invoked on plugin deactivate/dispose.
 */
export async function startManagedDiveDaemonWithLease({
  ipcEndpoint = '',
  configPath = '',
  binaryPath = '',
  managedBinaryPath = '',
  bundledRuntimeDir = '',
  kikiHome = '',
  dataDir = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  hostArch = process.arch,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  timeoutMs = 20_000,
  signal = null,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
  inFlightMap = null,
} = {}) {
  if (signal?.aborted) {
    return { ok: false, code: 'aborted', aborted: true, message: 'Aborted before starting managed daemon.' };
  }
  const probe = resolveDiveCliBinaryWithBridgeFallback({
    binaryPath,
    managedBinaryPath,
    bundledRuntimeDir,
    kikiHome,
    dataDir,
    bridgeBinaryPath,
    env,
    hostPlatform,
    hostArch,
    homeDir,
    repoRoot,
    exists,
    stat,
  });
  if (!probe.found) {
    return {
      ok: false,
      code: probe.explicitInvalid ? 'explicit_cli_binary_invalid' : 'cli_not_found',
      binaryPath: '',
      searched: probe.searched,
      message: probe.explicitInvalid
        ? (probe.errorMessage || `Configured cliBinaryPath "${binaryPath}" does not exist or is not an executable file.`)
        : 'kikidive binary was not found. Install the prerequisite binary or configure cliBinaryPath.',
    };
  }
  const effectiveEndpoint = typeof ipcEndpoint === 'string' && ipcEndpoint.trim()
    ? ipcEndpoint.trim()
    : (typeof env?.RUSTCUA_IPC_ENDPOINT === 'string' && env.RUSTCUA_IPC_ENDPOINT.trim()
      ? env.RUSTCUA_IPC_ENDPOINT.trim()
      : '');
  const effectiveConfigPath = typeof configPath === 'string' ? configPath.trim() : '';
  const singleFlightMap = inFlightMap instanceof Map ? inFlightMap : defaultDaemonStartInFlight;
  const flightKey = `managed-lease\0${hostPlatform === 'win32' ? probe.path.toLowerCase() : probe.path}\0${effectiveEndpoint}\0${effectiveConfigPath}`;

  let flight = singleFlightMap.get(flightKey);
  if (!flight) {
    const argv = buildDiveDaemonStartArgs({
      ipcEndpoint: effectiveEndpoint,
      configPath: effectiveConfigPath,
      managed: true,
      lease: true,
    });
    const parsedTimeout = timeoutMs === null ? 0 : Number(timeoutMs);
    const effectiveTimeoutMs = (timeoutMs === null || parsedTimeout === 0)
      ? 0
      : (Number.isFinite(parsedTimeout) && parsedTimeout > 0 ? Math.round(parsedTimeout) : 20_000);

    const flightState = {
      activeWaiters: 0,
      allCancelled: false,
      leaseHandle: null,
      settled: false,
      onLeaseOrphaned: null,
      promise: null,
    };

    flightState.promise = new Promise((resolve) => {
      let child;
      try {
        child = spawnProcess(probe.path, argv, {
          stdio: ['pipe', 'pipe', 'pipe'],
          windowsHide: true,
          shell: false,
          env: withForbidStandaloneEgoEnv(env),
        });
      } catch (spawnErr) {
        flightState.settled = true;
        resolve({
          ok: false,
          code: 'service_unavailable',
          binaryPath: probe.path,
          ipcEndpoint: effectiveEndpoint,
          message: `Failed to start managed Kiki Dive daemon (${spawnErr?.message || String(spawnErr)}).`,
        });
        return;
      }
      if (!child) {
        flightState.settled = true;
        resolve({
          ok: false,
          code: 'service_unavailable',
          binaryPath: probe.path,
          ipcEndpoint: effectiveEndpoint,
          message: 'Failed to start managed Kiki Dive daemon (process handle unavailable).',
        });
        return;
      }

      let settled = false;
      let stdoutBuf = '';
      const stderrStream = createStderrCollector();
      const leaseHandle = managedLeaseHandle(child);
      const { detach } = leaseHandle;
      flightState.leaseHandle = leaseHandle;

      const finish = (payload) => {
        if (settled) return;
        settled = true;
        flightState.settled = true;
        if (timer) clearTimeout(timer);
        if (payload?.ok && payload.leaseHandle && (flightState.activeWaiters <= 0 || flightState.allCancelled)) {
          // Every waiter cancelled before receipt arrived: release lease immediately to avoid leaking stdin!
          payload.leaseHandle.detach();
        }
        resolve(payload);
      };

      const timer = effectiveTimeoutMs > 0
        ? setTimeout(() => {
            detach();
            finish({
              ok: false,
              code: 'service_unavailable',
              binaryPath: probe.path,
              ipcEndpoint: effectiveEndpoint,
              message: `Timed out starting managed Kiki Dive daemon after ${effectiveTimeoutMs}ms.`,
            });
          }, effectiveTimeoutMs)
        : null;
      timer?.unref?.();

      const tryParseReceiptLine = (text, isClose = false) => {
        const nlIdx = text.indexOf('\n');
        const candidate = nlIdx >= 0 ? text.slice(0, nlIdx).trim() : (isClose ? text.trim() : '');
        if (!candidate) return null;
        return parseDiveCliJsonOutput(candidate);
      };

      const buildOkPayload = (parsed) => ({
        ok: true,
        binaryPath: probe.path,
        ipcEndpoint: parsed.ipc_endpoint || effectiveEndpoint,
        pid: Number.isInteger(parsed.pid) ? parsed.pid : null,
        runtimeInstance: parsed.runtime_instance || null,
        authoritativeDeviceRuntimeInstance: parsed.authoritative_device_runtime_instance || null,
        lifecycleMode: parsed.lifecycle_mode || 'managed',
        deviceEndpoint: parsed.device_endpoint || parsed.device_ipc_endpoint || null,
        deviceOwnerMode: parsed.device_owner_mode || null,
        startedByCaller: Boolean(parsed.started_by_caller),
        managed: true,
        receipt: parsed,
        leaseHandle,
      });

      child.stdout?.on('data', (chunk) => {
        if (settled) return;
        stdoutBuf += Buffer.isBuffer(chunk) ? chunk.toString('utf8') : String(chunk);
        const parsed = tryParseReceiptLine(stdoutBuf, false);
        if (parsed && typeof parsed === 'object') {
          if (parsed.ok === false) {
            detach();
            finish({
              ok: false,
              code: parsed.code || 'service_unavailable',
              binaryPath: probe.path,
              ipcEndpoint: effectiveEndpoint,
              receipt: parsed,
              message: parsed.message || parsed.detail || 'Managed daemon start returned error receipt.',
            });
            return;
          }
          child.unref?.();
          finish(buildOkPayload(parsed));
        }
      });

      child.stderr?.on('data', (chunk) => {
        stderrStream.append(chunk);
      });

      child.once('error', (err) => {
        detach();
        finish({
          ok: false,
          code: 'service_unavailable',
          binaryPath: probe.path,
          ipcEndpoint: effectiveEndpoint,
          message: err?.message || String(err),
        });
      });

      child.once('close', (exitCode) => {
        if (settled) return;
        const parsed = tryParseReceiptLine(stdoutBuf, true);
        const stderrText = stderrStream.toString();
        if (exitCode === 0 && parsed && typeof parsed === 'object' && parsed.ok !== false) {
          finish(buildOkPayload(parsed));
          return;
        }
        const unsupportedFlags = /unexpected argument.*--(managed|lease)|unknown (option|flag).*--(managed|lease)/i.test(stderrText);
        finish({
          ok: false,
          code: unsupportedFlags ? 'managed_lease_unsupported' : (parsed?.code || 'service_unavailable'),
          unsupportedFlags,
          exitCode,
          binaryPath: probe.path,
          ipcEndpoint: effectiveEndpoint,
          ...(stderrText ? { stderr: stderrText } : {}),
          message: parsed?.message || stderrText || `Managed daemon start exited with code ${String(exitCode)}.`,
        });
      });
    });

    flight = flightState;
    singleFlightMap.set(flightKey, flight);
    flight.promise.finally(() => {
      if (singleFlightMap.get(flightKey) === flight) {
        singleFlightMap.delete(flightKey);
      }
    });
  }

  flight.activeWaiters += 1;
  flight.allCancelled = false;

  if (!signal) {
    return flight.promise;
  }
  if (signal.aborted) {
    flight.activeWaiters = Math.max(0, flight.activeWaiters - 1);
    if (flight.activeWaiters === 0) {
      flight.allCancelled = true;
      if (flight.settled && flight.leaseHandle) {
        flight.leaseHandle.detach();
      }
    }
    return { ok: false, code: 'aborted', aborted: true, message: 'Aborted while waiting for resident daemon startup.' };
  }

  return new Promise((resolve) => {
    let waiterSettled = false;
    const onAbort = () => {
      if (waiterSettled) return;
      waiterSettled = true;
      flight.activeWaiters = Math.max(0, flight.activeWaiters - 1);
      if (flight.activeWaiters === 0) {
        flight.allCancelled = true;
        if (flight.settled && flight.leaseHandle) {
          flight.leaseHandle.detach();
        }
      }
      resolve({ ok: false, code: 'aborted', aborted: true, message: 'Aborted while waiting for resident daemon startup.' });
    };
    signal.addEventListener('abort', onAbort, { once: true });
    flight.promise.then(
      (res) => {
        if (waiterSettled) return;
        waiterSettled = true;
        signal.removeEventListener('abort', onAbort);
        resolve(res);
      },
      (err) => {
        if (waiterSettled) return;
        waiterSettled = true;
        signal.removeEventListener('abort', onAbort);
        resolve({
          ok: false,
          code: 'service_unavailable',
          message: err?.message || String(err),
        });
      },
    );
  });
}

/**
 * Attach a long-lived managed lease (`kikidive --json daemon attach --runtime-instance <id>`)
 * to an already-online managed daemon, keeping stdin open until `leaseHandle.detach()`.
 */
export async function attachManagedDiveDaemonLease({
  runtimeInstance = '',
  ipcEndpoint = '',
  configPath = '',
  binaryPath = '',
  managedBinaryPath = '',
  bundledRuntimeDir = '',
  kikiHome = '',
  dataDir = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  hostArch = process.arch,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  timeoutMs = 10_000,
  signal = null,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
} = {}) {
  const trimmedInst = typeof runtimeInstance === 'string' ? runtimeInstance.trim() : '';
  if (!trimmedInst) {
    return { ok: false, code: 'invalid_runtime_instance', message: 'attachManagedDiveDaemonLease requires runtimeInstance.' };
  }
  if (signal?.aborted) {
    return { ok: false, code: 'aborted', aborted: true, message: 'Aborted before attaching daemon lease.' };
  }
  const probe = resolveDiveCliBinaryWithBridgeFallback({
    binaryPath,
    managedBinaryPath,
    bundledRuntimeDir,
    kikiHome,
    dataDir,
    bridgeBinaryPath,
    env,
    hostPlatform,
    hostArch,
    homeDir,
    repoRoot,
    exists,
    stat,
  });
  if (!probe.found) {
    return {
      ok: false,
      code: probe.explicitInvalid ? 'explicit_cli_binary_invalid' : 'cli_binary_not_found',
      message: probe.errorMessage || 'kikidive binary was not found for daemon attach.',
    };
  }
  const effectiveEndpoint = typeof ipcEndpoint === 'string' && ipcEndpoint.trim()
    ? ipcEndpoint.trim()
    : (typeof env?.RUSTCUA_IPC_ENDPOINT === 'string' && env.RUSTCUA_IPC_ENDPOINT.trim()
      ? env.RUSTCUA_IPC_ENDPOINT.trim()
      : '');
  const argv = buildDiveDaemonAttachArgs({
    runtimeInstance: trimmedInst,
    ipcEndpoint: effectiveEndpoint,
    configPath,
    json: true,
  });
  const parsedTimeout = timeoutMs === null ? 0 : Number(timeoutMs);
  const effectiveTimeoutMs = (timeoutMs === null || parsedTimeout === 0)
    ? 0
    : (Number.isFinite(parsedTimeout) && parsedTimeout > 0 ? Math.round(parsedTimeout) : 10_000);

  return new Promise((resolve) => {
    let child;
    try {
      child = spawnProcess(probe.path, argv, {
        stdio: ['pipe', 'pipe', 'pipe'],
        windowsHide: true,
        shell: false,
        env: withForbidStandaloneEgoEnv(env),
      });
    } catch (spawnErr) {
      resolve({ ok: false, code: 'service_unavailable', message: spawnErr?.message || String(spawnErr) });
      return;
    }
    if (!child) {
      resolve({ ok: false, code: 'service_unavailable', message: 'Process handle unavailable for daemon attach.' });
      return;
    }

    let settled = false;
    let stdoutBuf = '';
    const stderrStream = createStderrCollector();
    const leaseHandle = { ...managedLeaseHandle(child), runtimeInstance: trimmedInst };
    const { detach } = leaseHandle;

    const finish = (payload) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      signal?.removeEventListener?.('abort', onAbort);
      resolve(payload);
    };

    const onAbort = () => {
      detach();
      finish({ ok: false, code: 'aborted', aborted: true, message: 'Aborted during daemon attach.' });
    };
    if (signal) {
      if (signal.aborted) {
        onAbort();
        return;
      }
      signal.addEventListener('abort', onAbort, { once: true });
    }

    const timer = effectiveTimeoutMs > 0
      ? setTimeout(() => {
          detach();
          finish({ ok: false, code: 'timeout', message: `Timed out attaching daemon lease after ${effectiveTimeoutMs}ms.` });
        }, effectiveTimeoutMs)
      : null;
    timer?.unref?.();

    const tryParseLine = (text, isClose = false) => {
      const nlIdx = text.indexOf('\n');
      const cand = nlIdx >= 0 ? text.slice(0, nlIdx).trim() : (isClose ? text.trim() : '');
      return cand ? parseDiveCliJsonOutput(cand) : null;
    };

    child.stdout?.on('data', (chunk) => {
      if (settled) return;
      stdoutBuf += Buffer.isBuffer(chunk) ? chunk.toString('utf8') : String(chunk);
      const parsed = tryParseLine(stdoutBuf, false);
      if (parsed && typeof parsed === 'object') {
        if (parsed.ok === false || parsed.attached === false) {
          detach();
          finish({ ok: false, code: parsed.code || 'attach_failed', message: parsed.message || 'Daemon attach rejected.' });
          return;
        }
        child.unref?.();
        finish({
          ok: true,
          attached: true,
          runtimeInstance: parsed.runtime_instance || trimmedInst,
          binaryPath: probe.path,
          ipcEndpoint: effectiveEndpoint,
          leaseHandle,
        });
      }
    });

    child.stderr?.on('data', (chunk) => stderrStream.append(chunk));
    child.once('error', (err) => {
      detach();
      finish({ ok: false, code: 'service_unavailable', message: err?.message || String(err) });
    });
    child.once('close', (exitCode) => {
      if (settled) return;
      const parsed = tryParseLine(stdoutBuf, true);
      const stderrText = stderrStream.toString();
      if (exitCode === 0 && parsed && parsed.attached !== false && parsed.ok !== false) {
        finish({
          ok: true,
          attached: true,
          runtimeInstance: parsed.runtime_instance || trimmedInst,
          binaryPath: probe.path,
          ipcEndpoint: effectiveEndpoint,
          leaseHandle,
        });
        return;
      }
      finish({
        ok: false,
        code: parsed?.code || 'attach_failed',
        exitCode,
        ...(stderrText ? { stderr: stderrText } : {}),
        message: parsed?.message || stderrText || `Daemon attach exited with code ${String(exitCode)}.`,
      });
    });
  });
}

/**
 * Query live targets (including online Android `phone:<serial>` devices discovered via
 * `cua-devices-android`) using `kikidive --json targets list` with a short bounded timeout.
 */
export async function queryDiveCliTargets({
  ipcEndpoint = '',
  binaryPath = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  timeoutMs = 3_500,
  signal = null,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
} = {}) {
  if (signal?.aborted) {
    return { ok: false, code: 'aborted', aborted: true, stage: 'cli_targets_list', message: 'aborted', targets: [] };
  }
  const probe = resolveDiveCliBinaryWithBridgeFallback({
    binaryPath,
    bridgeBinaryPath,
    env,
    hostPlatform,
    homeDir,
    repoRoot,
    exists,
    stat,
  });
  if (!probe.found) {
    return { ok: false, code: 'cli_binary_not_found', targets: [] };
  }
  const effectiveEndpoint = (typeof ipcEndpoint === 'string' && ipcEndpoint.trim())
    ? ipcEndpoint.trim()
    : ((typeof env?.RUSTCUA_IPC_ENDPOINT === 'string' && env.RUSTCUA_IPC_ENDPOINT.trim())
        ? env.RUSTCUA_IPC_ENDPOINT.trim()
        : '');
  const argv = buildDiveTargetsListArgs({ ipcEndpoint: effectiveEndpoint });
  const parsedTimeout = timeoutMs === null ? 0 : Number(timeoutMs);
  const effectiveTimeoutMs = (timeoutMs === null || parsedTimeout === 0)
    ? 0
    : (Number.isFinite(parsedTimeout) && parsedTimeout > 0 ? Math.round(parsedTimeout) : 3_500);

  return new Promise((resolve) => {
    let child;
    try {
      child = spawnProcess(probe.path, argv, {
        stdio: ['ignore', 'pipe', 'pipe'],
        windowsHide: true,
        shell: false,
        env: withForbidStandaloneEgoEnv(env),
      });
    } catch (spawnErr) {
      resolve({
        ok: false,
        code: 'cli_spawn_failed',
        stage: 'cli_targets_list_spawn',
        message: spawnErr?.message || String(spawnErr),
        targets: [],
      });
      return;
    }
    if (!child) {
      resolve({
        ok: false,
        code: 'cli_spawn_failed',
        stage: 'cli_targets_list_spawn',
        message: 'process handle unavailable',
        targets: [],
      });
      return;
    }

    let settled = false;
    const stdoutStream = createUtf8StreamCollector();
    const stderrStream = createStderrCollector();
    const finish = (payload) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      signal?.removeEventListener?.('abort', onAbort);
      resolve(payload);
    };
    const onAbort = () => {
      killProcessTree(child, hostPlatform, spawnProcess);
      finish({ ok: false, code: 'aborted', aborted: true, stage: 'cli_targets_list', message: 'aborted', targets: [] });
    };
    const timer = effectiveTimeoutMs > 0
      ? setTimeout(() => {
          killProcessTree(child, hostPlatform, spawnProcess);
          finish({
            ok: false,
            code: 'timeout',
            stage: 'cli_targets_list',
            message: `kikidive targets list timed out after ${effectiveTimeoutMs}ms`,
            targets: [],
          });
        }, effectiveTimeoutMs)
      : null;
    timer?.unref?.();

    if (signal) {
      if (signal.aborted) {
        onAbort();
        return;
      }
      signal.addEventListener('abort', onAbort, { once: true });
    }

    child.stdout?.on('data', (chunk) => {
      stdoutStream.append(chunk);
    });
    child.stderr?.on('data', (chunk) => {
      stderrStream.append(chunk);
    });
    child.once('error', (err) => finish({
      ok: false,
      code: 'cli_spawn_failed',
      stage: 'cli_targets_list_spawn',
      message: err?.message || String(err),
      targets: [],
    }));
    child.once('close', (exitCode) => {
      const stdoutText = stdoutStream.toString();
      const stderrText = stderrStream.toString();
      const parsed = parseDiveCliJsonOutput(stdoutText);
      if (exitCode !== 0 || !parsed || parsed.ok !== true || !Array.isArray(parsed.targets)) {
        const extracted = extractCliStructuredError(parsed);
        const detail = extracted.message
          || stderrText
          || (parsed === null && stdoutText.trim() ? `invalid JSON from targets list: ${stdoutText.trim()}` : `targets list failed (exit code ${exitCode ?? 'unknown'})`);
        finish({
          ok: false,
          code: extracted.code || 'cli_targets_unavailable',
          stage: 'cli_targets_list',
          exitCode,
          ...(stderrText ? { stderr: stderrText } : {}),
          message: detail,
          targets: [],
        });
        return;
      }
      finish({
        ok: true,
        targets: parsed.targets,
        ...(Array.isArray(parsed.discovery_warnings) && parsed.discovery_warnings.length > 0
          ? { discoveryWarnings: parsed.discovery_warnings }
          : {}),
        binaryPath: probe.path,
      });
    });
  });
}

export async function queryDiveDaemonStatus({
  ipcEndpoint = '',
  binaryPath = '',
  managedBinaryPath = '',
  bundledRuntimeDir = '',
  kikiHome = '',
  dataDir = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  hostArch = process.arch,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  timeoutMs = 4_000,
  signal = null,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
} = {}) {
  signal?.throwIfAborted?.();

  const probe = resolveDiveCliBinaryWithBridgeFallback({
    binaryPath,
    managedBinaryPath,
    bundledRuntimeDir,
    kikiHome,
    dataDir,
    bridgeBinaryPath,
    env,
    hostPlatform,
    hostArch,
    homeDir,
    repoRoot,
    exists,
    stat,
  });

  if (!probe.found) {
    return {
      ok: false,
      code: probe.explicitInvalid ? 'explicit_cli_binary_invalid' : 'cli_binary_not_found',
      executionMode: null,
      pid: null,
      status: null,
    };
  }

  const effectiveEndpoint = (typeof ipcEndpoint === 'string' && ipcEndpoint.trim())
    ? ipcEndpoint.trim()
    : ((typeof env?.RUSTCUA_IPC_ENDPOINT === 'string' && env.RUSTCUA_IPC_ENDPOINT.trim())
        ? env.RUSTCUA_IPC_ENDPOINT.trim()
        : '');
  const argv = buildDiveDaemonStatusArgs({ ipcEndpoint: effectiveEndpoint });
  const parsedTimeout = timeoutMs === null ? 0 : Number(timeoutMs);
  const effectiveTimeoutMs = (timeoutMs === null || parsedTimeout === 0)
    ? 0
    : (Number.isFinite(parsedTimeout) && parsedTimeout > 0 ? Math.round(parsedTimeout) : 4_000);

  return new Promise((resolve) => {
    let child;
    try {
      child = spawnProcess(probe.path, argv, {
        stdio: ['ignore', 'pipe', 'pipe'],
        windowsHide: true,
        shell: false,
        env: withForbidStandaloneEgoEnv(env),
      });
    } catch (spawnErr) {
      resolve({
        ok: false,
        code: 'cli_spawn_failed',
        executionMode: null,
        pid: null,
        status: null,
        message: spawnErr?.message || String(spawnErr),
      });
      return;
    }
    if (!child) {
      resolve({ ok: false, code: 'cli_spawn_failed', executionMode: null, pid: null, status: null });
      return;
    }

    let settled = false;
    const stdoutStream = createUtf8StreamCollector();
    const stderrStream = createStderrCollector();

    const finish = (payload) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      signal?.removeEventListener?.('abort', onAbort);
      resolve(payload);
    };

    const onAbort = () => {
      killProcessTree(child, hostPlatform, spawnProcess);
      finish({ ok: false, code: 'aborted', executionMode: null, pid: null, status: null });
    };

    const timer = effectiveTimeoutMs > 0
      ? setTimeout(() => {
          killProcessTree(child, hostPlatform, spawnProcess);
          finish({ ok: false, code: 'timeout', executionMode: null, pid: null, status: null });
        }, effectiveTimeoutMs)
      : null;
    timer?.unref?.();

    if (signal) {
      if (signal.aborted) {
        onAbort();
        return;
      }
      signal.addEventListener('abort', onAbort, { once: true });
    }

    child.stdout?.on('data', (chunk) => {
      stdoutStream.append(chunk);
    });
    child.stderr?.on('data', (chunk) => {
      stderrStream.append(chunk);
    });

    child.once('error', (err) => {
      finish({
        ok: false,
        code: 'cli_spawn_failed',
        executionMode: null,
        pid: null,
        status: null,
        message: err?.message || String(err),
      });
    });

    child.once('close', (exitCode) => {
      const stdoutText = stdoutStream.toString();
      const stderrText = stderrStream.toString();
      const parsed = parseDiveCliJsonOutput(stdoutText);
      if (exitCode !== 0 || !parsed || typeof parsed !== 'object') {
        finish({
          ok: false,
          code: 'daemon_status_unavailable',
          exitCode,
          executionMode: null,
          pid: null,
          status: parsed || null,
          ...(stderrText ? { stderr: stderrText } : {}),
        });
        return;
      }
      const statusBody = (parsed?.status && typeof parsed.status === 'object') ? parsed.status : parsed;
      const rawMode = statusBody?.settings?.mode;
      const executionMode = typeof rawMode === 'string' && rawMode.trim()
        ? rawMode.trim().toLowerCase().replace(/-/g, '_')
        : null;
      const pid = Number.isInteger(statusBody?.instance?.pid) ? statusBody.instance.pid : null;
      const operatorCapabilities = Array.isArray(statusBody?.operator_capabilities)
        ? statusBody.operator_capabilities
        : [];
      const managedBrowserOwnerSupported = hasManagedBrowserOwnerCapability(statusBody);
      finish({
        ok: true,
        exitCode: 0,
        executionMode,
        pid,
        runtimeInstance: statusBody?.instance?.nonce || null,
        lifecycleMode: typeof statusBody?.lifecycle_mode === 'string' ? statusBody.lifecycle_mode.toLowerCase() : null,
        deviceOwnerMode: statusBody?.device_owner_mode || null,
        deviceEndpoint: statusBody?.device_ipc_endpoint || null,
        authoritativeDeviceRuntimeInstance: statusBody?.authoritative_device_runtime_instance || null,
        operatorCapabilities,
        managedBrowserOwnerSupported,
        status: statusBody,
        binaryPath: probe.path,
      });
    });
  });
}

export function normalizeReasoningEffort(raw) {
  if (raw === undefined || raw === null || raw === '') return '';
  const normalized = String(raw).trim().toLowerCase();
  if (!normalized) return '';
  if (!VALID_REASONING_EFFORTS.includes(normalized)) {
    const err = new Error(
      `Unsupported reasoningEffort "${String(raw)}". Expected one of: ${VALID_REASONING_EFFORTS.join(', ')}.`,
    );
    err.code = 'invalid_input';
    throw err;
  }
  return normalized;
}

export function buildDiveCliArgs({
  prompt,
  ipcEndpoint = '',
  configPath = '',
  headless = true,
  reasoningEffort = '',
  provider = '',
  model = '',
} = {}) {
  const args = ['--json'];
  if (typeof configPath === 'string' && configPath.trim()) {
    args.push('--config', configPath.trim());
  }
  if (ipcEndpoint) args.push('--ipc-endpoint', ipcEndpoint);
  args.push('run', '--prompt', String(prompt));
  const effort = normalizeReasoningEffort(reasoningEffort);
  if (effort) {
    args.push('--reasoning-effort', effort);
  }
  if (typeof provider === 'string' && provider.trim()) {
    args.push('--provider', provider.trim());
  }
  if (typeof model === 'string' && model.trim()) {
    args.push('--model', model.trim());
  }
  if (headless) {
    args.push('--headless');
  }
  return args;
}

export function parseDiveCliJsonOutput(rawText) {
  const trimmed = typeof rawText === 'string' ? rawText.trim() : '';
  if (!trimmed) return null;
  try {
    return JSON.parse(trimmed);
  } catch {
    const lines = trimmed.split(/\r?\n/).map((line) => line.trim()).filter(Boolean);
    for (let i = lines.length - 1; i >= 0; i -= 1) {
      const line = lines[i];
      if (!line.startsWith('{') && !line.startsWith('[')) continue;
      try {
        return JSON.parse(line);
      } catch {
        // continue scanning backwards for the trailing JSON payload
      }
    }
    return null;
  }
}

function extractCliStructuredError(parsed) {
  if (!parsed || typeof parsed !== 'object') {
    return { code: null, message: null };
  }
  const codeFromErrorField = typeof parsed.error === 'string' && parsed.error.trim()
    ? parsed.error.trim()
    : (parsed.error && typeof parsed.error === 'object' && typeof parsed.error.code === 'string' && parsed.error.code.trim()
        ? parsed.error.code.trim()
        : null);
  const code = (typeof parsed.code === 'string' && parsed.code.trim() ? parsed.code.trim() : null)
    || codeFromErrorField
    || (parsed.hit_round_limit ? 'round_limit_reached' : null);
  const message = (typeof parsed.detail === 'string' && parsed.detail.trim() ? parsed.detail.trim() : null)
    || (typeof parsed.message === 'string' && parsed.message.trim() ? parsed.message.trim() : null)
    || (parsed.error && typeof parsed.error === 'object' && typeof parsed.error.message === 'string' && parsed.error.message.trim()
        ? parsed.error.message.trim()
        : null)
    || (typeof parsed.error === 'string' && parsed.error.trim() ? parsed.error.trim() : null)
    || (typeof parsed.summary === 'string' && parsed.summary.trim() ? parsed.summary.trim() : null);
  return { code, message };
}

function killProcessTree(child, hostPlatform, spawnProcess) {
  if (!child) return;
  if (hostPlatform === 'win32' && child.pid) {
    try {
      const killer = spawnProcess('taskkill', ['/PID', String(child.pid), '/T', '/F'], {
        stdio: 'ignore',
        windowsHide: true,
      });
      killer?.on?.('error', () => {});
      killer?.unref?.();
    } catch {}
  }
  try { child.kill(); } catch {}
}

export async function runDiveCli({
  prompt,
  ipcEndpoint = '',
  configPath = '',
  headless = true,
  reasoningEffort = '',
  provider = '',
  model = '',
  timeoutMs = DEFAULT_CLI_TIMEOUT_MS,
  binaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  signal = null,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
} = {}) {
  const trimmedPrompt = typeof prompt === 'string' ? prompt.trim() : '';
  if (!trimmedPrompt) {
    const msg = 'dive_run requires a non-empty natural-language prompt.';
    return {
      ok: false,
      code: 'invalid_prompt',
      message: msg,
      error: msg,
    };
  }

  let validatedEffort = '';
  try {
    validatedEffort = normalizeReasoningEffort(reasoningEffort);
  } catch (effortErr) {
    const msg = effortErr?.message || String(effortErr);
    return {
      ok: false,
      code: effortErr?.code || 'invalid_input',
      message: msg,
      error: msg,
    };
  }

  signal?.throwIfAborted?.();

  const probe = probeDiveCliBinary({
    binaryPath,
    env,
    hostPlatform,
    homeDir,
    repoRoot,
    exists,
    stat,
  });

  if (!probe.found) {
    const msg = 'Kiki Dive CLI binary (kikidive) is not installed on this machine. The kiki-dive plugin ships with Kiki, while the standalone autonomous engine binary must be downloaded separately. Set cliBinaryPath in plugin settings, set KIKI_DIVE_CLI_BIN, or place kikidive in PATH or ~/.kikidive/bin. You can still use dive_observe and dive_act directly right now.';
    return {
      ok: false,
      code: 'cli_binary_not_found',
      message: msg,
      error: msg,
      searchedCandidates: [...probe.searched],
      expectedBinaries: [...DIVE_CLI_BINARY_NAMES],
    };
  }

  const parsedTimeout = timeoutMs === null ? 0 : Number(timeoutMs);
  const effectiveTimeoutMs = (timeoutMs === null || parsedTimeout === 0)
    ? 0
    : (Number.isFinite(parsedTimeout) && parsedTimeout > 0 ? Math.round(parsedTimeout) : DEFAULT_CLI_TIMEOUT_MS);
  const argv = buildDiveCliArgs({
    prompt: trimmedPrompt,
    ipcEndpoint,
    configPath,
    headless,
    reasoningEffort: validatedEffort,
    provider,
    model,
  });

  const startedAtMs = Date.now();
  return new Promise((resolve) => {
    let child;
    try {
      child = spawnProcess(probe.path, argv, {
        stdio: ['ignore', 'pipe', 'pipe'],
        windowsHide: true,
        shell: false,
        env: withForbidStandaloneEgoEnv(env),
      });
    } catch (spawnErr) {
      const msg = `Failed to spawn ${probe.path}: ${spawnErr?.message || String(spawnErr)}`;
      resolve({
        ok: false,
        code: 'cli_spawn_failed',
        binaryPath: probe.path,
        binarySource: probe.source,
        message: msg,
        error: msg,
      });
      return;
    }

    if (!child) {
      const msg = `Failed to spawn ${probe.path}: process handle unavailable.`;
      resolve({
        ok: false,
        code: 'cli_spawn_failed',
        binaryPath: probe.path,
        binarySource: probe.source,
        message: msg,
        error: msg,
      });
      return;
    }

    let settled = false;
    let timedOut = false;
    let aborted = false;
    const stdoutStream = createUtf8StreamCollector();
    const stderrStream = createStderrCollector();

    const cleanupListeners = () => {
      clearTimeout(timer);
      signal?.removeEventListener?.('abort', onAbort);
    };

    const finish = (payload) => {
      if (settled) return;
      settled = true;
      cleanupListeners();
      resolve({
        ...payload,
        ...(payload?.ok === false && payload?.message && !payload?.error ? { error: payload.message } : {}),
        binaryPath: probe.path,
        binarySource: probe.source,
        elapsedMs: Date.now() - startedAtMs,
      });
    };

    const onAbort = () => {
      aborted = true;
      killProcessTree(child, hostPlatform, spawnProcess);
    };

    const timer = effectiveTimeoutMs > 0
      ? setTimeout(() => {
          timedOut = true;
          killProcessTree(child, hostPlatform, spawnProcess);
        }, effectiveTimeoutMs)
      : null;
    timer?.unref?.();

    if (signal) {
      if (signal.aborted) {
        aborted = true;
        killProcessTree(child, hostPlatform, spawnProcess);
      } else {
        signal.addEventListener('abort', onAbort, { once: true });
      }
    }

    child.stdout?.on('data', (chunk) => {
      stdoutStream.append(chunk);
    });

    child.stderr?.on('data', (chunk) => {
      stderrStream.append(chunk);
    });

    child.once('error', (err) => {
      const stderrText = stderrStream.toString();
      finish({
        ok: false,
        code: 'cli_spawn_failed',
        message: `Failed to run ${probe.path}: ${err?.message || String(err)}`,
        ...(stderrText ? { stderr: stderrText } : {}),
      });
    });

    child.once('close', (exitCode, exitSignal) => {
      const stdoutText = stdoutStream.toString();
      const stderrTrimmed = stderrStream.toString();
      const parsedOut = parseDiveCliJsonOutput(stdoutText);
      const parsedErr = !parsedOut ? parseDiveCliJsonOutput(stderrTrimmed) : null;
      const parsed = parsedOut || parsedErr;

      if (aborted) {
        finish({
          ok: false,
          code: 'dive_run_aborted',
          exitCode,
          signal: exitSignal,
          message: 'dive_run was cancelled by caller signal.',
          ...(parsed ? { result: parsed } : {}),
          ...(stderrTrimmed ? { stderr: stderrTrimmed } : {}),
        });
        return;
      }

      if (timedOut) {
        finish({
          ok: false,
          code: 'dive_run_timeout',
          exitCode,
          signal: exitSignal,
          timeoutMs: effectiveTimeoutMs,
          message: `dive_run timed out after ${effectiveTimeoutMs}ms.`,
          ...(parsed ? { result: parsed } : {}),
          ...(stderrTrimmed ? { stderr: stderrTrimmed } : {}),
        });
        return;
      }

      if (exitCode !== 0) {
        const structured = extractCliStructuredError(parsed);
        finish({
          ok: false,
          code: structured.code || 'dive_run_failed',
          exitCode,
          signal: exitSignal,
          message: structured.message || stderrTrimmed || `Kiki Dive CLI exited with code ${String(exitCode)}.`,
          ...(parsed ? { result: parsed } : {}),
          ...(stderrTrimmed ? { stderr: stderrTrimmed } : {}),
        });
        return;
      }

      if (!parsed || typeof parsed !== 'object') {
        finish({
          ok: false,
          code: 'invalid_cli_output',
          exitCode: 0,
          message: 'Kiki Dive CLI exited 0 without structured JSON output.',
          ...(stdoutText.trim() ? { stdout: stdoutText.trim() } : {}),
          ...(stderrTrimmed ? { stderr: stderrTrimmed } : {}),
        });
        return;
      }

      if (parsed.ok === false) {
        const structured = extractCliStructuredError(parsed);
        finish({
          ok: false,
          code: structured.code || 'dive_run_failed',
          exitCode: 0,
          message: structured.message || 'Kiki Dive CLI reported failure.',
          result: parsed,
        });
        return;
      }

      if (parsed.hit_round_limit === true) {
        finish({
          ok: false,
          code: 'round_limit_reached',
          exitCode: 0,
          message: parsed.summary || 'Autonomous desktop run reached its round limit.',
          result: parsed,
        });
        return;
      }

      if (parsed.completed === false) {
        const msg = parsed.summary || 'Autonomous desktop run did not complete.';
        finish({
          ok: false,
          code: 'task_incomplete',
          exitCode: 0,
          completed: false,
          verified: false,
          message: msg,
          error: msg,
          result: parsed,
        });
        return;
      }

      if (parsed.completed !== true) {
        const msg = parsed.summary
          ? `Kiki Dive CLI exited 0 without explicit completed=true confirmation (${parsed.summary}).`
          : 'Kiki Dive CLI exited 0 without explicit completed=true confirmation; task completion is unverified.';
        finish({
          ok: false,
          code: 'unverified_completion',
          exitCode: 0,
          completed: false,
          verified: false,
          summary: parsed.summary ?? null,
          message: msg,
          error: msg,
          result: parsed,
        });
        return;
      }

      const actionsPlanned = Number.isFinite(Number(parsed.actions_planned)) ? Number(parsed.actions_planned) : null;
      const actionsExecuted = Number.isFinite(Number(parsed.actions_executed)) ? Number(parsed.actions_executed) : null;
      const plannedOnly = actionsPlanned !== null && actionsPlanned > 0 && actionsExecuted === 0;
      const explicitlyVerified = parsed.verified === true && !plannedOnly;

      finish({
        ok: true,
        exitCode: 0,
        completed: true,
        verified: explicitlyVerified,
        ...(plannedOnly ? { plannedOnly: true } : {}),
        summary: parsed.summary ?? null,
        result: parsed,
      });
    });
  });
}

function isPlainObject(value) {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

function isNonNegativeSafeInt(value) {
  return typeof value === 'number' && Number.isInteger(value) && value >= 0 && value <= OPERATOR_MAX_SAFE_INT;
}

export function resolveOperatorIpcEndpoint({ ipcEndpoint = '', env = process.env } = {}) {
  if (typeof ipcEndpoint === 'string' && ipcEndpoint.trim()) {
    return ipcEndpoint.trim();
  }
  if (typeof env?.RUSTCUA_IPC_ENDPOINT === 'string' && env.RUSTCUA_IPC_ENDPOINT.trim()) {
    return env.RUSTCUA_IPC_ENDPOINT.trim();
  }
  return '';
}

export const resolveOperatorCliBinary = resolveDiveCliBinaryWithBridgeFallback;

export function buildOperatorRunArgs({
  taskId,
  configPath = '',
  ipcEndpoint = '',
} = {}) {
  if (!isUuidString(taskId)) {
    const err = new Error('Operator run requires a valid UUID taskId.');
    err.code = 'invalid_input';
    throw err;
  }
  const args = ['--json'];
  if (typeof configPath === 'string' && configPath.trim()) {
    args.push('--config', configPath.trim());
  }
  if (typeof ipcEndpoint === 'string' && ipcEndpoint.trim()) {
    args.push('--ipc-endpoint', ipcEndpoint.trim());
  }
  args.push('operator', 'run', '--task', '-', '--task-id', taskId.trim(), '--detach');
  return args;
}

export function buildOperatorFollowArgs({
  taskId,
  afterSeq = 0,
  ipcEndpoint = '',
} = {}) {
  if (!isUuidString(taskId)) {
    const err = new Error('Operator follow requires a valid UUID taskId.');
    err.code = 'invalid_input';
    throw err;
  }
  const seq = isNonNegativeSafeInt(afterSeq) ? afterSeq : 0;
  const args = [];
  if (typeof ipcEndpoint === 'string' && ipcEndpoint.trim()) {
    args.push('--ipc-endpoint', ipcEndpoint.trim());
  }
  args.push('operator', 'status', taskId.trim(), '--after-seq', String(seq), '--follow');
  return args;
}

export function buildOperatorControlArgs({
  control,
  ipcEndpoint = '',
} = {}) {
  const checked = validateOperatorControlArgs(control);
  if (!checked.ok) {
    const err = new Error(checked.detail);
    err.code = checked.error;
    throw err;
  }
  const valid = checked.control;
  const args = ['--json'];
  if (typeof ipcEndpoint === 'string' && ipcEndpoint.trim()) {
    args.push('--ipc-endpoint', ipcEndpoint.trim());
  }
  if (valid.op === 'status') {
    args.push('operator', 'status', valid.task_id, '--after-seq', String(valid.after_seq ?? 0));
    if (valid.limit !== undefined) {
      args.push('--limit', String(valid.limit));
    }
    return args;
  }
  if (valid.op === 'steer') {
    args.push('operator', 'steer', valid.task_id, `--text=${valid.text}`);
    if (valid.submission_id) {
      args.push('--submission-id', valid.submission_id);
    }
    return args;
  }
  args.push('operator', 'cancel', valid.task_id);
  return args;
}

export function buildOperatorRunV2Args({
  taskId = '',
  configPath = '',
  ipcEndpoint = '',
  detach = true,
} = {}) {
  const args = ['--json'];
  if (typeof configPath === 'string' && configPath.trim()) {
    args.push('--config', configPath.trim());
  }
  if (typeof ipcEndpoint === 'string' && ipcEndpoint.trim()) {
    args.push('--ipc-endpoint', ipcEndpoint.trim());
  }
  args.push('operator', 'run', '--stdin');
  if (isUuidString(taskId)) {
    args.push('--task-id', taskId.trim());
  }
  if (detach) {
    args.push('--detach');
  }
  return args;
}

export function buildOperatorControlV2Args({
  ipcEndpoint = '',
  configPath = '',
  noAutoLaunch = false,
} = {}) {
  const args = ['--json'];
  if (typeof ipcEndpoint === 'string' && ipcEndpoint.trim()) {
    args.push('--ipc-endpoint', ipcEndpoint.trim());
  }
  if (typeof configPath === 'string' && configPath.trim()) {
    args.push('--config', configPath.trim());
  }
  args.push('operator', 'control', '--stdin');
  if (noAutoLaunch) {
    args.push('--no-auto-launch');
  }
  return args;
}

export function buildOperatorActiveStatusArgs({
  ipcEndpoint = '',
  configPath = '',
  noAutoLaunch = true,
} = {}) {
  const args = ['--json'];
  if (typeof ipcEndpoint === 'string' && ipcEndpoint.trim()) {
    args.push('--ipc-endpoint', ipcEndpoint.trim());
  }
  if (typeof configPath === 'string' && configPath.trim()) {
    args.push('--config', configPath.trim());
  }
  args.push('operator', 'status', '--active');
  if (noAutoLaunch !== false) {
    args.push('--no-auto-launch');
  }
  return args;
}

export function parseStrictOperatorJson(rawText) {
  const trimmed = typeof rawText === 'string' ? rawText.trim() : '';
  if (!trimmed) return null;
  try {
    const parsed = JSON.parse(trimmed);
    return isPlainObject(parsed) ? parsed : null;
  } catch {
    return null;
  }
}

export function isValidOperatorRequestError(obj) {
  return isPlainObject(obj)
    && obj.ok === false
    && typeof obj.error === 'string'
    && obj.error.trim().length > 0;
}

export function redactOperatorDiagnosticText(rawText) {
  if (typeof rawText !== 'string' || !rawText) return '';
  return rawText.trim();
}

export function normalizeOperatorRequestError(obj, { fallbackTaskId = '', fallbackSubmissionId = '' } = {}) {
  const errorCode = isValidOperatorRequestError(obj) ? obj.error.trim() : 'operator_cli_failed';
  const detail = (typeof obj?.detail === 'string' && obj.detail.trim())
    ? obj.detail.trim()
    : ((typeof obj?.message === 'string' && obj.message.trim())
        ? obj.message.trim()
        : errorCode);
  const taskId = isUuidString(obj?.task_id)
    ? obj.task_id.trim()
    : (isUuidString(fallbackTaskId) ? fallbackTaskId.trim() : '');
  const submissionId = isUuidString(obj?.submission_id)
    ? obj.submission_id.trim()
    : (isUuidString(fallbackSubmissionId) ? fallbackSubmissionId.trim() : '');
  return {
    ok: false,
    error: errorCode,
    detail,
    ...(typeof obj?.admitted === 'boolean' ? { admitted: obj.admitted } : {}),
    ...(taskId ? { task_id: taskId } : {}),
    ...(submissionId ? { submission_id: submissionId } : {}),
  };
}

function isPreAdmissionRequestError(parsedObj, normalizedErr) {
  if (parsedObj?.admitted === false || normalizedErr?.admitted === false) return true;
  if (parsedObj?.admitted === true || normalizedErr?.admitted === true) return false;
  return OPERATOR_PRE_ADMISSION_ERRORS.has(normalizedErr?.error);
}

export function isValidOperatorReceipt(obj) {
  if (!isPlainObject(obj)) return false;
  if (obj.schema_version !== 1 && obj.schema_version !== 2) return false;
  if (!isUuidString(obj.task_id)) return false;
  if (obj.session_id !== null && typeof obj.session_id !== 'string') return false;
  if (obj.engine !== 'byok' && obj.engine !== 'skydive') return false;
  if (!Array.isArray(obj.targets)) return false;
  if (!isNonNegativeSafeInt(obj.rev)) return false;
  if (!OPERATOR_RECEIPT_STATUSES.has(obj.status)) return false;
  if (typeof obj.completed !== 'boolean' || typeof obj.verified !== 'boolean') return false;
  if (typeof obj.summary !== 'string' || !/\S/.test(obj.summary)) return false;
  if (!Array.isArray(obj.verification_evidence)) return false;
  if (obj.blocker !== null) {
    if (!isPlainObject(obj.blocker) || typeof obj.blocker.code !== 'string' || !obj.blocker.code.trim()) {
      return false;
    }
  }
  if (!Array.isArray(obj.artifacts) || !Array.isArray(obj.side_finds) || !Array.isArray(obj.warnings)) {
    return false;
  }
  if (!isNonNegativeSafeInt(obj.actions_planned) || !isNonNegativeSafeInt(obj.actions_executed)) {
    return false;
  }
  if (obj.cost_micro_usd !== null && !isNonNegativeSafeInt(obj.cost_micro_usd)) {
    return false;
  }
  if (!isNonNegativeSafeInt(obj.elapsed_ms)) return false;
  return true;
}

export function isValidOperatorTaskView(obj) {
  if (!isPlainObject(obj)) return false;
  if (!isUuidString(obj.task_id)) return false;
  if (!OPERATOR_TASK_STATES.has(obj.state)) return false;
  if (!isNonNegativeSafeInt(obj.rev)) return false;
  if (!Array.isArray(obj.events)) return false;
  if (!isNonNegativeSafeInt(obj.next_cursor) || !isNonNegativeSafeInt(obj.last_seq)) return false;
  if (typeof obj.gap !== 'boolean') return false;
  if (obj.state === 'finished') {
    return isValidOperatorReceipt(obj.receipt);
  }
  return obj.receipt === null;
}

export function isValidOperatorSteerAck(obj) {
  if (!isPlainObject(obj)) return false;
  if (!isUuidString(obj.task_id) || !isUuidString(obj.submission_id)) return false;
  if (!isNonNegativeSafeInt(obj.rev)) return false;
  if (!OPERATOR_STEER_DELIVERIES.has(obj.delivery)) return false;
  return true;
}

export function isValidOperatorRunAck(obj) {
  if (!isPlainObject(obj)) return false;
  if (!isUuidString(obj.session_id) || !isUuidString(obj.task_id) || !isUuidString(obj.submission_id)) return false;
  if (!OPERATOR_DISPOSITIONS.has(obj.disposition)) return false;
  if (!OPERATOR_SUBMISSION_DELIVERIES.has(obj.delivery)) return false;
  if (!OPERATOR_SESSION_STATES.has(obj.state)) return false;
  if (obj.rev !== undefined && obj.rev !== null && !isNonNegativeSafeInt(obj.rev)) return false;
  if (obj.resources !== undefined && !Array.isArray(obj.resources)) return false;
  if (obj.task_view !== undefined && obj.task_view !== null && !isValidOperatorTaskView(obj.task_view)) return false;
  return true;
}

export function isValidDiscoverResponse(obj) {
  if (!isPlainObject(obj)) return false;
  if (!isNonNegativeSafeInt(obj.protocol_version)) return false;
  if (!Array.isArray(obj.supported_versions)) return false;
  if (!OPERATOR_DISCOVER_SCOPE_SET.has(obj.scope)) return false;
  return true;
}

export function isValidOperatorSessionListPage(obj) {
  if (!isPlainObject(obj)) return false;
  if (!Array.isArray(obj.sessions)) return false;
  if (typeof obj.has_more !== 'boolean') return false;
  if (!isNonNegativeSafeInt(obj.total)) return false;
  return true;
}

export function isValidOperatorStatusResponse(obj) {
  if (!isPlainObject(obj)) return false;
  if (obj.ok === false && typeof obj.error === 'string') return false;
  // Note: Rust OperatorStatusResponse uses skip_serializing_if on all fields, so empty active_sessions serializes as {}.
  const allowedKeys = new Set(['session', 'task', 'submission', 'active_sessions']);
  for (const key of Object.keys(obj)) {
    if (!allowedKeys.has(key)) return false;
  }
  if (obj.active_sessions !== undefined && !Array.isArray(obj.active_sessions)) return false;
  if (obj.task !== undefined && obj.task !== null && !isValidOperatorTaskView(obj.task)) return false;
  if (obj.session !== undefined && obj.session !== null && !isPlainObject(obj.session)) return false;
  if (obj.submission !== undefined && obj.submission !== null && !isPlainObject(obj.submission)) return false;
  return true;
}

export function isValidOperatorInspectPage(obj) {
  if (!isPlainObject(obj)) return false;
  if (!isUuidString(obj.session_id)) return false;
  if (!Array.isArray(obj.events)) return false;
  if (typeof obj.has_more !== 'boolean') return false;
  if (!isPlainObject(obj.coverage)) return false;
  if (!isNonNegativeSafeInt(obj.coverage.earliest_seq) || !isNonNegativeSafeInt(obj.coverage.latest_seq)) return false;
  if (typeof obj.coverage.gap !== 'boolean') return false;
  return true;
}

export function isValidOperatorArtifactChunk(obj) {
  if (!isPlainObject(obj)) return false;
  if (!isUuidString(obj.task_id)) return false;
  if (typeof obj.artifact_id !== 'string' || !obj.artifact_id.trim()) return false;
  if (typeof obj.mime !== 'string' || !obj.mime.trim()) return false;
  if (!isNonNegativeSafeInt(obj.size) || !isNonNegativeSafeInt(obj.offset) || !isNonNegativeSafeInt(obj.next_offset)) return false;
  if (typeof obj.eof !== 'boolean') return false;
  if (typeof obj.sha256 !== 'string' || !obj.sha256.trim()) return false;
  if (typeof obj.data_base64 !== 'string') return false;
  return true;
}

export function isValidOperatorWaitResponse(obj) {
  if (!isPlainObject(obj)) return false;
  if (!Array.isArray(obj.ready) || !Array.isArray(obj.pending)) return false;
  if (typeof obj.timed_out !== 'boolean') return false;
  return true;
}

export function isValidOperatorCancelResponse(obj) {
  if (!isPlainObject(obj)) return false;
  if (!isUuidString(obj.task_id)) return false;
  if (!OPERATOR_TASK_STATES.has(obj.state)) return false;
  if (obj.frozen_queued_tasks !== undefined && !Array.isArray(obj.frozen_queued_tasks)) return false;
  if (obj.receipt !== undefined && obj.receipt !== null && !isValidOperatorReceipt(obj.receipt)) return false;
  return true;
}

function matchOperatorControlV2Payload(op, parsed) {
  if (op === 'discover' && isValidDiscoverResponse(parsed)) return { kind: 'discover', payload: parsed };
  if (op === 'list' && isValidOperatorSessionListPage(parsed)) return { kind: 'list', payload: parsed };
  if (op === 'status' && isValidOperatorStatusResponse(parsed)) return { kind: 'status', payload: parsed };
  if (op === 'inspect' && isValidOperatorInspectPage(parsed)) return { kind: 'inspect', payload: parsed };
  if (op === 'artifact' && isValidOperatorArtifactChunk(parsed)) return { kind: 'artifact', payload: parsed };
  if (op === 'wait' && isValidOperatorWaitResponse(parsed)) return { kind: 'wait', payload: parsed };
  if (op === 'cancel' && isValidOperatorCancelResponse(parsed)) return { kind: 'cancel', payload: parsed };
  return null;
}

function makeOperatorV2UnsupportedError({ detail = '', fallbackTaskId = '', fallbackSubmissionId = '' } = {}) {
  return {
    ok: false,
    error: 'operator_v2_unsupported',
    detail: detail || 'Connected kikidive binary or resident daemon does not support Operator protocol v2. Upgrade kikidive; legacy prompt fallback is disabled.',
    admitted: false,
    ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
    ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
  };
}

function makeOperatorMissingBinaryError(fallbackTaskId = '') {
  return {
    ok: false,
    error: 'cli_binary_not_found',
    detail: 'Kiki Dive CLI binary (kikidive) is not installed on this machine. Set cliBinaryPath in plugin settings, set KIKI_DIVE_CLI_BIN, or place kikidive in PATH or ~/.kikidive/bin.',
    ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
  };
}

const OPERATOR_MCP_READ_RETRYABLE_OPS = new Set(['discover', 'list', 'status', 'inspect', 'artifact']);
const OPERATOR_TOOL_NAMES = new Set(['operator_control', 'operator_run']);
const MCP_TOOL_NOT_FOUND_RE = /\b(?:unknown\s+tool|tool\s+not\s+found)\b/i;
const OPERATOR_V2_UNSUPPORTED_ERROR_CODES = new Set([
  'operator_v2_unsupported',
  'unsupported_version',
  'unsupported_protocol_version',
  'protocol_mismatch',
  'unknown_request',
  'unsupported_request',
]);
const OPERATOR_MCP_JSONRPC_CODE_RE = /^([a-z][a-z0-9_]+):\s*(.+)$/i;

function formatResidentStatusHostHint(status) {
  if (!isPlainObject(status)) return '';
  const parts = [];
  if (typeof status.host_kind === 'string' && status.host_kind.trim()) {
    parts.push(`host_kind=${status.host_kind.trim()}`);
  }
  const pid = status.instance?.pid;
  if (Number.isInteger(pid) && pid > 0) {
    parts.push(`pid=${pid}`);
  }
  if (typeof status.build_version === 'string' && status.build_version.trim()) {
    parts.push(`version=${status.build_version.trim()}`);
  }
  if (typeof status.host_exe === 'string' && status.host_exe.trim()) {
    parts.push(`exe=${status.host_exe.trim()}`);
  }
  return parts.length > 0 ? ` (${parts.join(', ')})` : '';
}

async function probeResidentOperatorStatus({
  binaryPath = '',
  ipcEndpoint = '',
  env = process.env,
  hostPlatform = process.platform,
  spawnProcess = spawn,
} = {}) {
  if (!binaryPath) return null;
  try {
    const res = await queryDiveDaemonStatus({
      binaryPath,
      ipcEndpoint,
      timeoutMs: 2_500,
      env,
      hostPlatform,
      spawnProcess,
    });
    const status = isPlainObject(res?.status) ? res.status : null;
    if (!res?.ok || !status) return null;
    const opVersions = Array.isArray(status.operator_versions) ? status.operator_versions : [];
    const hasV1 = status.operator_version === 1 || opVersions.includes(1);
    const hasV2 = opVersions.includes(2);
    const hostHint = formatResidentStatusHostHint(status);
    if (!hasV1 && opVersions.length === 0) {
      return { kind: 'operator_unavailable', hostHint };
    }
    if (!hasV2) {
      return { kind: 'operator_v2_unsupported', hostHint };
    }
    return { kind: 'ok', hostHint };
  } catch {
    return null;
  }
}

function resolveOperatorBinaryFast({
  mcpPool = null,
  binaryPath = '',
  bridgeBinaryPath = '',
  ipcEndpoint = '',
  configPath = '',
  env = process.env,
  hostPlatform = process.platform,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  exists = existsSync,
  stat = statSync,
} = {}) {
  const cachedPath = mcpPool?.resolveCachedLiveBinary?.({
    binaryPath,
    bridgeBinaryPath,
    ipcEndpoint,
    configPath,
    hostPlatform,
  });
  if (cachedPath) {
    return { found: true, path: cachedPath, source: 'mcp-live-cache', searched: [cachedPath] };
  }
  const probe = resolveOperatorCliBinary({
    binaryPath,
    bridgeBinaryPath,
    env,
    hostPlatform,
    homeDir,
    repoRoot,
    exists,
    stat,
  });
  if (probe.found && mcpPool?.rememberResolvedBinary) {
    mcpPool.rememberResolvedBinary({
      binaryPath,
      bridgeBinaryPath,
      ipcEndpoint,
      configPath,
      resolvedPath: probe.path,
    });
  }
  return probe;
}

const STRUCTURED_V2_DETAIL_FALLBACK_CODES = new Set(['', 'operator_error', 'invalid_request']);

function isStructuredV2UnsupportedError(parsedObj, reqErr) {
  if (parsedObj?.admitted === true || reqErr?.admitted === true) return false;
  const code = String(reqErr?.error || '').trim();
  if (OPERATOR_V2_UNSUPPORTED_ERROR_CODES.has(code)) {
    return true;
  }
  // Never let a diagnostic detail regex overwrite an explicit structured error code
  // such as `admission_unknown` (post-dispatch unknown) into `operator_v2_unsupported` / `admitted: false`.
  if (STRUCTURED_V2_DETAIL_FALLBACK_CODES.has(code)) {
    return DAEMON_V2_UNSUPPORTED_DETAIL_RE.test(String(reqErr?.detail || ''));
  }
  return false;
}

function extractMcpToolPayload(result, { toolName, op = '' } = {}) {
  let payload = isPlainObject(result?.structuredContent) ? result.structuredContent : null;
  const content = Array.isArray(result?.content) ? result.content : [];
  if (!payload) {
    for (const item of content) {
      if (item?.type === 'text' && typeof item.text === 'string') {
        const parsed = parseStrictOperatorJson(item.text);
        if (parsed) {
          payload = parsed;
          break;
        }
      }
    }
  }
  if (
    toolName === 'operator_control'
    && op === 'artifact'
    && isPlainObject(payload)
    && (typeof payload.data_base64 !== 'string' || payload.data_base64.length === 0)
  ) {
    const imgBlock = content.find((item) => item?.type === 'image' && typeof item.data === 'string' && item.data.length > 0);
    if (imgBlock) {
      payload = {
        ...payload,
        data_base64: imgBlock.data,
        ...(typeof payload.mime !== 'string' || !payload.mime.trim()
          ? { mime: typeof imgBlock.mimeType === 'string' && imgBlock.mimeType.trim() ? imgBlock.mimeType.trim() : 'image/png' }
          : {}),
      };
    }
  }
  return payload;
}

function isLocalOperatorTargetRef(target) {
  const trimmed = typeof target === 'string' ? target.trim() : '';
  if (!trimmed) return true;
  const lower = trimmed.toLowerCase();
  if (lower === 'local:desktop' || lower === 'local:primary') return true;
  if (lower.startsWith('local:monitor-')) {
    const idx = lower.slice('local:monitor-'.length);
    return idx.length > 0 && /^\d+$/.test(idx);
  }
  return false;
}

function isLocalOperatorSurfaceRef(tileRef) {
  const trimmed = typeof tileRef === 'string' ? tileRef.trim() : '';
  if (trimmed.length <= 'display:'.length) return false;
  if (!trimmed.toLowerCase().startsWith('display:')) return false;
  return trimmed.slice('display:'.length).trim().length > 0;
}

export function operatorRunRequiresAutoLaunch(request) {
  const contract = request?.contract;
  if (!isPlainObject(contract)) {
    // Continuing a persisted session { session_id, message } mirrors cli_entry.rs:2631-2634.
    return true;
  }
  if (isPlainObject(contract.surfaces) && Array.isArray(contract.surfaces.tiles)) {
    return contract.surfaces.tiles.some((tile) => isLocalOperatorSurfaceRef(tile?.ref ?? tile?.tile_ref));
  }
  if (contract.target === null) {
    return false;
  }
  if (typeof contract.target === 'string') {
    return isLocalOperatorTargetRef(contract.target);
  }
  return true;
}

async function execOperatorV2ViaMcp({
  mcpPool,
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
  timeoutMs = DEFAULT_OPERATOR_RPC_TIMEOUT_MS,
  timeoutErrorCode = 'operator_rpc_timeout',
  fallbackTaskId = '',
  fallbackSubmissionId = '',
  acceptRunAck = false,
  acceptCustom = null,
  signal = null,
  abortable = true,
  abortErrorCode = 'caller_cancelled',
  abortDetail = 'Operator MCP request was cancelled by caller signal.',
  isWriteOp = false,
  retryOnDisconnect = false,
}) {
  if (!mcpPool || typeof mcpPool.callTool !== 'function') {
    return { fallbackToCli: true };
  }

  const callRes = await mcpPool.callTool({
    binaryPath,
    ipcEndpoint,
    configPath,
    headless,
    autoLaunch,
    env,
    hostPlatform,
    spawnProcess,
    toolName,
    args,
    timeoutMs,
    signal,
    abortable,
    abortErrorCode,
    abortDetail,
    timeoutErrorCode,
    retryOnDisconnect: !isWriteOp && retryOnDisconnect,
  });

  if (callRes.fallbackToCli) {
    return { fallbackToCli: true };
  }

  if (!callRes.ok) {
    const err = callRes.error;
    if (err?.abortedBeforeSend) {
      return {
        ok: false,
        abortedBeforeSpawn: true,
        preAdmissionFailure: true,
        requestError: {
          ok: false,
          error: abortErrorCode,
          detail: abortDetail,
          admitted: false,
          ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
          ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
        },
      };
    }
    if (err?.aborted) {
      return {
        ok: false,
        aborted: true,
        requestError: {
          ok: false,
          error: abortErrorCode,
          detail: abortDetail,
          ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
          ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
        },
      };
    }
    if (err?.timedOut) {
      if (err?.preStartFailure && !err?.written) {
        return {
          ok: false,
          timedOut: true,
          transportError: true,
          preAdmissionFailure: true,
          requestError: {
            ok: false,
            error: 'service_unavailable',
            detail: redactOperatorDiagnosticText(err.message || `Persistent kikidive MCP boot timed out before dispatching ${toolName}.`),
            admitted: false,
            ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
            ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
          },
        };
      }
      return {
        ok: false,
        timedOut: true,
        transportError: true,
        requestError: {
          ok: false,
          error: timeoutErrorCode,
          detail: redactOperatorDiagnosticText(err.message || `Operator MCP request timed out after ${timeoutMs}ms.`),
          ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
          ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
        },
      };
    }
    if (err?.isJsonRpcError) {
      const msg = redactOperatorDiagnosticText(err.message || 'MCP JSON-RPC error');
      const prefixMatch = msg.match(OPERATOR_MCP_JSONRPC_CODE_RE);
      const knownPrefix = prefixMatch && OPERATOR_PRE_ADMISSION_ERRORS.has(prefixMatch[1]);
      if (
        !knownPrefix && err.rpcCode === -32602
        && OPERATOR_TOOL_NAMES.has(toolName)
        && MCP_TOOL_NOT_FOUND_RE.test(msg)
      ) {
        let errCode = 'operator_v2_unsupported';
        let hostHint = '';
        if (/\btool\s+not\s+found\b/i.test(msg) && binaryPath) {
          const probe = await probeResidentOperatorStatus({
            binaryPath,
            ipcEndpoint,
            configPath,
            env,
            hostPlatform,
            spawnProcess,
          });
          if (probe?.kind === 'operator_unavailable') {
            errCode = 'operator_unavailable';
            hostHint = probe.hostHint || '';
          } else if (probe?.hostHint) {
            hostHint = probe.hostHint;
          }
        }
        const detail = errCode === 'operator_unavailable'
          ? `Connected resident host${hostHint} does not advertise Operator protocol (${toolName}: ${msg}). Upgrade and restart the running host (desktop GUI / CLI daemon) so both use the same version.`
          : `Connected kikidive MCP server${hostHint} does not expose ${toolName} (${msg}). Upgrade and restart kikidive; legacy prompt fallback is disabled.`;
        return {
          ok: false,
          preAdmissionFailure: true,
          requestError: errCode === 'operator_unavailable'
            ? {
                ok: false,
                error: 'operator_unavailable',
                detail,
                admitted: false,
                ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
                ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
              }
            : makeOperatorV2UnsupportedError({
                detail,
                fallbackTaskId,
                fallbackSubmissionId,
              }),
        };
      }
      const mappedCode = knownPrefix ? prefixMatch[1]
        : err.rpcCode === -32002 ? 'busy'
        : err.rpcCode === -32602 ? 'invalid_request' : 'operator_rpc_error';
      const mappedDetail = knownPrefix ? prefixMatch[2].trim() : msg;
      if (isStructuredV2UnsupportedError(null, { error: mappedCode, detail: mappedDetail })) {
        return {
          ok: false,
          preAdmissionFailure: true,
          requestError: makeOperatorV2UnsupportedError({
            detail: mappedDetail,
            fallbackTaskId,
            fallbackSubmissionId,
          }),
        };
      }
      return {
        ok: false,
        preAdmissionFailure: true,
        requestError: {
          ok: false,
          error: mappedCode,
          detail: mappedDetail,
          admitted: false,
          ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
          ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
        },
      };
    }

    const detail = redactOperatorDiagnosticText(err?.message || 'Persistent kikidive MCP connection disconnected.');
    if (isWriteOp && err?.written) {
      // Never blindly re-send an uncertain mutating request; surface uncertain admission status so caller checks status.
      return {
        ok: false,
        transportError: true,
        preAdmissionFailure: false,
        requestError: {
          ok: false,
          error: toolName === 'operator_run' ? 'admission_unknown' : 'operator_rpc_disconnected',
          detail: `${detail} Request was already dispatched and was NOT automatically re-sent; inspect status before retrying.`,
          ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
          ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
        },
      };
    }

    return {
      ok: false,
      transportError: true,
      preAdmissionFailure: !err?.written,
      requestError: {
        ok: false,
        error: err?.code === 'cli_spawn_failed' ? 'cli_spawn_failed' : 'service_unavailable',
        detail,
        admitted: false,
        ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
        ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
      },
    };
  }

  const payload = extractMcpToolPayload(callRes.result, { toolName, op: args?.op || '' });
  if (callRes.result?.isError === true || isValidOperatorRequestError(payload)) {
    const reqErr = normalizeOperatorRequestError(payload, { fallbackTaskId, fallbackSubmissionId });
    if (isStructuredV2UnsupportedError(payload, reqErr)) {
      return {
        ok: false,
        preAdmissionFailure: true,
        requestError: makeOperatorV2UnsupportedError({
          detail: reqErr.detail,
          fallbackTaskId,
          fallbackSubmissionId,
        }),
      };
    }
    const preAdmission = isPreAdmissionRequestError(payload, reqErr);
    if (reqErr.admitted === undefined && preAdmission) {
      reqErr.admitted = false;
    }
    return {
      ok: false,
      preAdmissionFailure: preAdmission,
      requestError: reqErr,
    };
  }

  if (typeof acceptCustom === 'function' && payload !== null) {
    const matched = acceptCustom(payload);
    if (matched) {
      return { ok: true, kind: matched.kind, payload: matched.payload, viaMcp: true };
    }
  }
  if (acceptRunAck && isValidOperatorRunAck(payload)) {
    return { ok: true, kind: 'run_ack', payload, viaMcp: true };
  }

  return {
    ok: false,
    requestError: {
      ok: false,
      error: 'invalid_cli_output',
      detail: 'Persistent kikidive MCP server returned an invalid Operator v2 JSON payload.',
      ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
      ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
    },
  };
}

function gentleStopSingleCliChild(child) {
  if (!child) return;
  // Never tree-kill (taskkill /T) Operator CLI children so a shared resident daemon is never killed.
  try { child.kill(); } catch {}
}

function execOperatorSingleJson({
  binaryPath,
  argv,
  stdinBytes = null,
  env = process.env,
  timeoutMs = DEFAULT_OPERATOR_RPC_TIMEOUT_MS,
  timeoutErrorCode = 'operator_rpc_timeout',
  fallbackTaskId = '',
  fallbackSubmissionId = '',
  acceptTaskView = false,
  acceptReceipt = false,
  acceptSteerAck = false,
  acceptRunAck = false,
  acceptCustom = null,
  isV2 = false,
  signal = null,
  abortKillsChild = false,
  abortErrorCode = 'caller_cancelled',
  abortDetail = 'Operator CLI request was cancelled by caller signal.',
  spawnProcess = spawn,
}) {
  return new Promise((resolve) => {
    if (signal?.aborted) {
      resolve({
        ok: false,
        abortedBeforeSpawn: true,
        requestError: {
          ok: false,
          error: abortErrorCode,
          detail: abortDetail,
          ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
          ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
        },
      });
      return;
    }

    let child;
    try {
      child = spawnProcess(binaryPath, argv, {
        stdio: [stdinBytes ? 'pipe' : 'ignore', 'pipe', 'pipe'],
        windowsHide: true,
        shell: false,
        env: withForbidStandaloneEgoEnv(env),
      });
    } catch (spawnErr) {
      resolve({
        ok: false,
        preAdmissionFailure: true,
        requestError: {
          ok: false,
          error: 'cli_spawn_failed',
          detail: `Failed to spawn ${binaryPath}: ${spawnErr?.message || String(spawnErr)}`,
          ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
          ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
        },
      });
      return;
    }

    if (!child) {
      resolve({
        ok: false,
        preAdmissionFailure: true,
        requestError: {
          ok: false,
          error: 'cli_spawn_failed',
          detail: `Failed to spawn ${binaryPath}: process handle unavailable.`,
          ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
          ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
        },
      });
      return;
    }

    let settled = false;
    let timedOut = false;
    let aborted = false;
    let stdoutOverflow = false;
    let stdoutTotalBytes = 0;
    const stdoutChunks = [];
    const stderrTail = createStderrCollector();

    const finish = (res) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      signal?.removeEventListener?.('abort', onAbort);
      resolve(res);
    };

    const onAbort = () => {
      aborted = true;
      if (abortKillsChild) {
        gentleStopSingleCliChild(child);
      }
    };

    const isExplicitUnlimited = timeoutMs === 0 || timeoutMs === null || timeoutMs === '0';
    const effectiveTimeoutMs = isExplicitUnlimited
      ? 0
      : (timeoutMs !== undefined && timeoutMs !== '' && Number.isFinite(Number(timeoutMs)) && Number(timeoutMs) > 0
          ? Math.round(Number(timeoutMs))
          : DEFAULT_OPERATOR_RPC_TIMEOUT_MS);
    const timer = effectiveTimeoutMs > 0
      ? setTimeout(() => {
          timedOut = true;
          gentleStopSingleCliChild(child);
        }, effectiveTimeoutMs)
      : null;
    timer?.unref?.();

    if (signal && abortKillsChild) {
      if (signal.aborted) {
        onAbort();
      } else {
        signal.addEventListener('abort', onAbort, { once: true });
      }
    }

    if (stdinBytes && child.stdin) {
      child.stdin.on('error', () => {});
      try {
        child.stdin.end(stdinBytes);
      } catch {}
    }

    child.stdout?.on('data', (chunk) => {
      const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
      if (stdoutTotalBytes + buf.length <= MAX_OPERATOR_STDOUT_BYTES) {
        stdoutChunks.push(buf);
        stdoutTotalBytes += buf.length;
      } else {
        stdoutOverflow = true;
      }
    });

    // Keep bounded stderr tail for non-JSON crash diagnostics only; never parse JSON from stderr.
    child.stderr?.on('data', (chunk) => {
      stderrTail.append(chunk);
    });

    child.once('error', (err) => {
      finish({
        ok: false,
        preAdmissionFailure: true,
        requestError: {
          ok: false,
          error: 'cli_spawn_failed',
          detail: `Failed to execute ${binaryPath}: ${err?.message || String(err)}`,
          ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
          ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
        },
      });
    });

    child.once('close', (exitCode) => {
      if (timedOut) {
        finish({
          ok: false,
          timedOut: true,
          transportError: true,
          exitCode,
          requestError: {
            ok: false,
            error: timeoutErrorCode,
            detail: `Operator CLI RPC timed out after ${effectiveTimeoutMs}ms.`,
            ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
            ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
          },
        });
        return;
      }
      if (aborted && abortKillsChild) {
        finish({
          ok: false,
          aborted: true,
          exitCode,
          requestError: {
            ok: false,
            error: abortErrorCode,
            detail: abortDetail,
            ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
            ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
          },
        });
        return;
      }
      if (stdoutOverflow) {
        finish({
          ok: false,
          exitCode,
          requestError: {
            ok: false,
            error: 'response_too_large',
            detail: 'Operator CLI output exceeded the maximum allowed buffer size.',
            ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
            ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
          },
        });
        return;
      }

      const stdoutText = Buffer.concat(stdoutChunks, stdoutTotalBytes).toString('utf8');
      const parsed = parseStrictOperatorJson(stdoutText);

      // Always inspect valid structured protocol responses first, even on non-zero business exits (e.g. exit 5).
      if (isValidOperatorRequestError(parsed)) {
        const reqErr = normalizeOperatorRequestError(parsed, { fallbackTaskId, fallbackSubmissionId });
        if (isV2 && isStructuredV2UnsupportedError(parsed, reqErr)) {
          finish({
            ok: false,
            exitCode,
            preAdmissionFailure: true,
            requestError: makeOperatorV2UnsupportedError({
              detail: reqErr.detail,
              fallbackTaskId,
              fallbackSubmissionId,
            }),
          });
          return;
        }
        finish({
          ok: false,
          exitCode,
          preAdmissionFailure: isPreAdmissionRequestError(parsed, reqErr),
          requestError: reqErr,
        });
        return;
      }
      if (typeof acceptCustom === 'function' && parsed !== null) {
        const matched = acceptCustom(parsed);
        if (matched) {
          finish({ ok: true, kind: matched.kind, payload: matched.payload, exitCode });
          return;
        }
      }
      if (acceptRunAck && isValidOperatorRunAck(parsed)) {
        finish({ ok: true, kind: 'run_ack', payload: parsed, exitCode });
        return;
      }
      if (acceptReceipt && isValidOperatorReceipt(parsed)) {
        finish({ ok: true, kind: 'receipt', payload: parsed, exitCode });
        return;
      }
      if (acceptTaskView && isValidOperatorTaskView(parsed)) {
        finish({ ok: true, kind: 'task_view', payload: parsed, exitCode });
        return;
      }
      if (acceptSteerAck && isValidOperatorSteerAck(parsed)) {
        finish({ ok: true, kind: 'steer_ack', payload: parsed, exitCode });
        return;
      }

      if (exitCode !== 0) {
        const redactedStderr = redactOperatorDiagnosticText(stderrTail.toString());
        if (
          isV2
          && (OLD_CLI_V2_UNSUPPORTED_RE.test(redactedStderr) || DAEMON_V2_UNSUPPORTED_DETAIL_RE.test(redactedStderr))
        ) {
          finish({
            ok: false,
            exitCode,
            preAdmissionFailure: true,
            requestError: makeOperatorV2UnsupportedError({
              detail: `Connected kikidive binary does not support Operator protocol v2 (${redactedStderr}). Upgrade kikidive; legacy prompt fallback is disabled.`,
              fallbackTaskId,
              fallbackSubmissionId,
            }),
          });
          return;
        }
        finish({
          ok: false,
          exitCode,
          transportError: true,
          requestError: {
            ok: false,
            error: 'operator_cli_failed',
            detail: redactedStderr
              ? `Kiki Dive CLI exited with code ${String(exitCode)} without a valid Operator protocol response. stderr: ${redactedStderr}`
              : `Kiki Dive CLI exited with code ${String(exitCode)} without a valid Operator protocol response.`,
            ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
            ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
          },
        });
        return;
      }

      finish({
        ok: false,
        exitCode: 0,
        requestError: {
          ok: false,
          error: 'invalid_cli_output',
          detail: 'Kiki Dive CLI exited 0 without a valid Operator protocol JSON payload.',
          ...(isUuidString(fallbackTaskId) ? { task_id: fallbackTaskId.trim() } : {}),
          ...(isUuidString(fallbackSubmissionId) ? { submission_id: fallbackSubmissionId.trim() } : {}),
        },
      });
    });
  });
}

function followOperatorTask({
  binaryPath,
  taskId,
  afterSeq = 0,
  ipcEndpoint = '',
  env = process.env,
  signal = null,
  cancelWaitMs = DEFAULT_OPERATOR_CANCEL_WAIT_MS,
  maxWaitMs = 0,
  onTaskView = null,
  sendDirectionalCancel = null,
  onFollowChild = null,
  spawnProcess = spawn,
}) {
  return new Promise((resolve) => {
    const argv = buildOperatorFollowArgs({ taskId, afterSeq, ipcEndpoint });
    let child;
    try {
      child = spawnProcess(binaryPath, argv, {
        stdio: ['ignore', 'pipe', 'pipe'],
        windowsHide: true,
        shell: false,
        env: withForbidStandaloneEgoEnv(env),
      });
    } catch (spawnErr) {
      resolve({
        ok: false,
        requestError: {
          ok: false,
          error: 'cli_spawn_failed',
          detail: `Failed to spawn ${binaryPath} for operator status --follow: ${spawnErr?.message || String(spawnErr)}`,
          task_id: taskId,
        },
      });
      return;
    }
    if (!child) {
      resolve({
        ok: false,
        requestError: {
          ok: false,
          error: 'cli_spawn_failed',
          detail: `Failed to spawn ${binaryPath} for operator status --follow: process handle unavailable.`,
          task_id: taskId,
        },
      });
      return;
    }

    onFollowChild?.(child);

    let settled = false;
    let pendingBuf = Buffer.alloc(0);
    const stderrTail = createStderrCollector();
    let parseFailed = false;
    let lineOverflow = false;
    let timedOut = false;
    let lastTaskView = null;
    let terminalReceipt = null;
    let protocolError = null;
    let abortCancelTriggered = false;
    let abortCancelReceipt = null;
    let abortCancelError = null;
    let cancelDrainTimer = null;
    let maxWaitTimer = null;

    const cleanupTimers = () => {
      if (cancelDrainTimer) {
        clearTimeout(cancelDrainTimer);
        cancelDrainTimer = null;
      }
      if (maxWaitTimer) {
        clearTimeout(maxWaitTimer);
        maxWaitTimer = null;
      }
      signal?.removeEventListener?.('abort', onAbort);
    };

    const finish = (res) => {
      if (settled) return;
      settled = true;
      cleanupTimers();
      onFollowChild?.(null);
      resolve(res);
    };

    const handleParsedLine = (lineText) => {
      if (!lineText || parseFailed || lineOverflow) return;
      const parsed = parseStrictOperatorJson(lineText);
      if (!parsed) {
        parseFailed = true;
        gentleStopSingleCliChild(child);
        return;
      }
      if (isValidOperatorRequestError(parsed)) {
        protocolError = normalizeOperatorRequestError(parsed, { fallbackTaskId: taskId });
        return;
      }
      if (isValidOperatorTaskView(parsed)) {
        lastTaskView = parsed;
        try { onTaskView?.(parsed); } catch {}
        if (parsed.state === 'finished' && isValidOperatorReceipt(parsed.receipt)) {
          terminalReceipt = parsed.receipt;
        }
        return;
      }
      if (isValidOperatorReceipt(parsed)) {
        terminalReceipt = parsed;
        return;
      }
      parseFailed = true;
      gentleStopSingleCliChild(child);
    };

    const onAbort = () => {
      if (abortCancelTriggered || settled) return;
      abortCancelTriggered = true;
      const waitBudget = Number.isFinite(Number(cancelWaitMs)) && Number(cancelWaitMs) > 0
        ? Math.round(Number(cancelWaitMs))
        : DEFAULT_OPERATOR_CANCEL_WAIT_MS;
      cancelDrainTimer = setTimeout(() => {
        gentleStopSingleCliChild(child);
      }, waitBudget);
      cancelDrainTimer.unref?.();

      if (typeof sendDirectionalCancel === 'function') {
        void Promise.resolve(sendDirectionalCancel())
          .then((cancelRes) => {
            if (settled) return;
            if (cancelRes?.ok && cancelRes.kind === 'task_view' && cancelRes.payload) {
              try { onTaskView?.(cancelRes.payload); } catch {}
              if (cancelRes.payload.state === 'finished' && isValidOperatorReceipt(cancelRes.payload.receipt)) {
                abortCancelReceipt = cancelRes.payload.receipt;
                gentleStopSingleCliChild(child);
              }
            } else if (cancelRes?.ok && cancelRes.kind === 'cancel' && cancelRes.payload) {
              if (cancelRes.payload.state === 'finished' && isValidOperatorReceipt(cancelRes.payload.receipt)) {
                abortCancelReceipt = cancelRes.payload.receipt;
                gentleStopSingleCliChild(child);
              }
            } else if (cancelRes && !cancelRes.ok && cancelRes.requestError) {
              abortCancelError = cancelRes.requestError;
            }
          })
          .catch((err) => {
            if (!settled) {
              abortCancelError = {
                ok: false,
                error: 'cancel_failed',
                detail: err?.message || String(err),
                task_id: taskId,
              };
            }
          });
      } else {
        gentleStopSingleCliChild(child);
      }
    };

    if (Number.isFinite(Number(maxWaitMs)) && Number(maxWaitMs) > 0) {
      maxWaitTimer = setTimeout(() => {
        timedOut = true;
        gentleStopSingleCliChild(child);
      }, Math.round(Number(maxWaitMs)));
      maxWaitTimer.unref?.();
    }

    if (signal) {
      if (signal.aborted) {
        onAbort();
      } else {
        signal.addEventListener('abort', onAbort, { once: true });
      }
    }

    child.stdout?.on('data', (chunk) => {
      if (parseFailed || lineOverflow) return;
      const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
      pendingBuf = pendingBuf.length > 0 ? Buffer.concat([pendingBuf, buf]) : buf;
      if (pendingBuf.length > MAX_OPERATOR_STDOUT_BYTES) {
        lineOverflow = true;
        pendingBuf = Buffer.alloc(0);
        gentleStopSingleCliChild(child);
        return;
      }
      let nlIdx;
      while ((nlIdx = pendingBuf.indexOf(0x0a)) !== -1) {
        let lineBuf = pendingBuf.subarray(0, nlIdx);
        if (lineBuf.length > 0 && lineBuf[lineBuf.length - 1] === 0x0d) {
          lineBuf = lineBuf.subarray(0, lineBuf.length - 1);
        }
        pendingBuf = pendingBuf.subarray(nlIdx + 1);
        const lineText = lineBuf.toString('utf8').trim();
        if (lineText) {
          handleParsedLine(lineText);
          if (parseFailed) break;
        }
      }
    });

    // Keep bounded stderr tail for non-JSON crash diagnostics only; never parse JSON from stderr.
    child.stderr?.on('data', (chunk) => {
      stderrTail.append(chunk);
    });

    child.once('error', (err) => {
      finish({
        ok: false,
        requestError: {
          ok: false,
          error: 'cli_spawn_failed',
          detail: `Operator follow process error: ${err?.message || String(err)}`,
          task_id: taskId,
        },
      });
    });

    child.once('close', (exitCode) => {
      if (!parseFailed && !lineOverflow && pendingBuf.length > 0) {
        const trailing = pendingBuf.toString('utf8').trim();
        pendingBuf = Buffer.alloc(0);
        if (trailing) {
          handleParsedLine(trailing);
        }
      }

      if (lineOverflow) {
        finish({
          ok: false,
          exitCode,
          requestError: {
            ok: false,
            error: 'response_too_large',
            detail: 'Operator follow NDJSON line exceeded the maximum allowed buffer size.',
            task_id: taskId,
          },
        });
        return;
      }

      if (parseFailed) {
        finish({
          ok: false,
          exitCode,
          requestError: {
            ok: false,
            error: 'invalid_cli_output',
            detail: 'Operator follow stream emitted invalid protocol JSON.',
            task_id: taskId,
          },
        });
        return;
      }

      if (terminalReceipt) {
        finish({
          ok: true,
          kind: 'receipt',
          payload: terminalReceipt,
          taskView: lastTaskView,
          exitCode,
        });
        return;
      }

      if (abortCancelReceipt) {
        finish({
          ok: true,
          kind: 'receipt',
          payload: abortCancelReceipt,
          taskView: lastTaskView,
          exitCode,
        });
        return;
      }

      if (protocolError) {
        finish({
          ok: false,
          exitCode,
          preAdmissionFailure: protocolError.admitted === false,
          requestError: protocolError,
        });
        return;
      }

      if (timedOut) {
        finish({
          ok: false,
          timedOut: true,
          exitCode,
          requestError: {
            ok: false,
            error: 'cancel_cleanup_unconfirmed',
            detail: 'Timed out waiting for Operator task to reach finished state.',
            task_id: taskId,
          },
        });
        return;
      }

      if (abortCancelTriggered) {
        finish({
          ok: false,
          aborted: true,
          exitCode,
          requestError: abortCancelError || {
            ok: false,
            error: 'caller_cancelled',
            detail: 'Operator task cancellation was requested; check status with task_id to confirm terminal state.',
            task_id: taskId,
          },
        });
        return;
      }

      const redactedStderr = exitCode !== 0 ? redactOperatorDiagnosticText(stderrTail.toString()) : '';
      finish({
        ok: false,
        exitCode,
        requestError: {
          ok: false,
          error: exitCode === 0 ? 'invalid_cli_output' : 'operator_cli_failed',
          detail: redactedStderr
            ? `Operator follow stream exited with code ${String(exitCode)} before a terminal OperatorReceipt was received. stderr: ${redactedStderr}`
            : 'Operator follow stream closed before a terminal OperatorReceipt was received.',
          task_id: taskId,
        },
      });
    });
  });
}

export async function runOperatorControl({
  control,
  ipcEndpoint = '',
  binaryPath = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  rpcTimeoutMs = DEFAULT_OPERATOR_RPC_TIMEOUT_MS,
  signal = null,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
} = {}) {
  const checked = validateOperatorControlArgs(control);
  if (!checked.ok) {
    return {
      ok: false,
      requestError: { ok: false, error: checked.error, detail: checked.detail },
    };
  }
  const validControl = checked.control;
  const probe = resolveOperatorCliBinary({
    binaryPath,
    bridgeBinaryPath,
    env,
    hostPlatform,
    homeDir,
    repoRoot,
    exists,
    stat,
  });
  if (!probe.found) {
    return {
      ok: false,
      requestError: makeOperatorMissingBinaryError(validControl.task_id),
    };
  }

  const effectiveEndpoint = resolveOperatorIpcEndpoint({ ipcEndpoint, env });
  const argv = buildOperatorControlArgs({ control: validControl, ipcEndpoint: effectiveEndpoint });
  const isSteer = validControl.op === 'steer';
  const res = await execOperatorSingleJson({
    binaryPath: probe.path,
    argv,
    env,
    timeoutMs: rpcTimeoutMs,
    timeoutErrorCode: isSteer ? 'steer_timeout' : 'operator_rpc_timeout',
    fallbackTaskId: validControl.task_id,
    fallbackSubmissionId: validControl.submission_id || '',
    acceptTaskView: !isSteer,
    acceptSteerAck: isSteer,
    signal,
    abortKillsChild: validControl.op === 'status',
    spawnProcess,
  });

  return {
    ...res,
    binaryPath: probe.path,
    ipcEndpoint: effectiveEndpoint,
  };
}

export async function cancelOperatorTaskUntilSettled({
  taskId,
  protocolVersion = 1,
  ipcEndpoint = '',
  configPath = '',
  binaryPath = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  rpcTimeoutMs = DEFAULT_OPERATOR_RPC_TIMEOUT_MS,
  cancelWaitMs = DEFAULT_OPERATOR_CANCEL_WAIT_MS,
  onTaskView = null,
  mcpPool = null,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
} = {}) {
  const cancelRes = protocolVersion === 2
    ? await runOperatorControlV2({
        control: { op: 'cancel', task_id: taskId },
        ipcEndpoint,
        configPath,
        binaryPath,
        bridgeBinaryPath,
        env,
        hostPlatform,
        homeDir,
        repoRoot,
        rpcTimeoutMs,
        mcpPool,
        spawnProcess,
        exists,
        stat,
      })
    : await runOperatorControl({
        control: { op: 'cancel', task_id: taskId },
        ipcEndpoint,
        binaryPath,
        bridgeBinaryPath,
        env,
        hostPlatform,
        homeDir,
        repoRoot,
        rpcTimeoutMs,
        spawnProcess,
        exists,
        stat,
      });

  if (!cancelRes.ok) {
    const errCode = cancelRes.requestError?.error;
    if (errCode === 'unknown_task' || errCode === 'task_finished') {
      return {
        ok: true,
        alreadyGone: true,
        confirmedCleanup: true,
        requestError: cancelRes.requestError,
      };
    }
    return {
      ok: false,
      confirmedCleanup: false,
      requestError: cancelRes.requestError,
    };
  }

  const payload = cancelRes.payload;
  if (cancelRes.kind === 'task_view') {
    try { onTaskView?.(payload); } catch {}
  }

  if (payload.state === 'finished' && isValidOperatorReceipt(payload.receipt)) {
    const cleanupUnconfirmed = payload.receipt.blocker?.code === 'cleanup_unconfirmed';
    return {
      ok: !cleanupUnconfirmed,
      confirmedCleanup: !cleanupUnconfirmed,
      ...(cancelRes.kind === 'task_view' ? { taskView: payload } : { cancelResponse: payload }),
      receipt: payload.receipt,
      ...(cleanupUnconfirmed
        ? {
            requestError: {
              ok: false,
              error: 'cleanup_unconfirmed',
              detail: payload.receipt.blocker?.detail || 'Operator task ended with unconfirmed input cleanup.',
              task_id: taskId,
            },
          }
        : {}),
    };
  }

  // v2 cancel on a queued (unstarted) task finishes cleanly without a receipt.
  if (cancelRes.kind === 'cancel' && payload.state === 'finished') {
    return {
      ok: true,
      confirmedCleanup: true,
      cancelResponse: payload,
      receipt: payload.receipt || null,
    };
  }

  if (protocolVersion === 2 && cancelRes.viaMcp && mcpPool) {
    const waitRes = await runOperatorControlV2({
      control: { op: 'wait', tasks: [taskId], wait_ms: Math.max(0, Math.round(Number(cancelWaitMs) || DEFAULT_OPERATOR_CANCEL_WAIT_MS)) },
      ipcEndpoint: cancelRes.ipcEndpoint,
      configPath,
      binaryPath: cancelRes.binaryPath,
      bridgeBinaryPath,
      env,
      hostPlatform,
      homeDir,
      repoRoot,
      rpcTimeoutMs,
      mcpPool,
      spawnProcess,
      exists,
      stat,
    });
    if (waitRes.ok && waitRes.kind === 'wait') {
      const readyItem = (waitRes.payload.ready || []).find((item) => item?.task_id === taskId);
      if (readyItem && isValidOperatorReceipt(readyItem.receipt)) {
        const cleanupUnconfirmed = readyItem.receipt.blocker?.code === 'cleanup_unconfirmed';
        return {
          ok: !cleanupUnconfirmed,
          confirmedCleanup: !cleanupUnconfirmed,
          cancelResponse: payload,
          receipt: readyItem.receipt,
          ...(cleanupUnconfirmed
            ? {
                requestError: {
                  ok: false,
                  error: 'cleanup_unconfirmed',
                  detail: readyItem.receipt.blocker?.detail || 'Operator task ended with unconfirmed input cleanup.',
                  task_id: taskId,
                },
              }
            : {}),
        };
      }
      if (readyItem && readyItem.state === 'finished') {
        return {
          ok: true,
          confirmedCleanup: true,
          cancelResponse: payload,
          receipt: null,
        };
      }
    }
    return {
      ok: false,
      confirmedCleanup: false,
      requestError: waitRes.requestError || {
        ok: false,
        error: 'cancel_cleanup_unconfirmed',
        detail: 'Operator task cancellation did not reach a confirmed finished state.',
        task_id: taskId,
      },
    };
  }

  const followRes = await followOperatorTask({
    binaryPath: cancelRes.binaryPath,
    taskId,
    afterSeq: typeof payload.next_cursor === 'number' ? payload.next_cursor : 0,
    ipcEndpoint: cancelRes.ipcEndpoint,
    env,
    maxWaitMs: cancelWaitMs,
    onTaskView,
    spawnProcess,
  });

  if (followRes.ok && followRes.kind === 'receipt' && isValidOperatorReceipt(followRes.payload)) {
    const cleanupUnconfirmed = followRes.payload.blocker?.code === 'cleanup_unconfirmed';
    return {
      ok: !cleanupUnconfirmed,
      confirmedCleanup: !cleanupUnconfirmed,
      taskView: followRes.taskView || (cancelRes.kind === 'task_view'
        ? {
            ...payload,
            state: 'finished',
            receipt: followRes.payload,
          }
        : null),
      receipt: followRes.payload,
      ...(cleanupUnconfirmed
        ? {
            requestError: {
              ok: false,
              error: 'cleanup_unconfirmed',
              detail: followRes.payload.blocker?.detail || 'Operator task ended with unconfirmed input cleanup.',
              task_id: taskId,
            },
          }
        : {}),
    };
  }

  return {
    ok: false,
    confirmedCleanup: false,
    requestError: followRes.requestError || {
      ok: false,
      error: 'cancel_cleanup_unconfirmed',
      detail: 'Operator task cancellation did not reach a confirmed finished state.',
      task_id: taskId,
    },
  };
}

export async function runOperatorContract({
  contract,
  detach = false,
  taskId = '',
  configPath = '',
  ipcEndpoint = '',
  binaryPath = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  rpcTimeoutMs = DEFAULT_OPERATOR_RPC_TIMEOUT_MS,
  cancelWaitMs = DEFAULT_OPERATOR_CANCEL_WAIT_MS,
  signal = null,
  onTaskAdmitting = null,
  onTaskView = null,
  onFollowChild = null,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
} = {}) {
  const checked = validateOperatorTaskContract(contract);
  if (!checked.ok) {
    return {
      ok: false,
      preAdmissionFailure: true,
      requestError: { ok: false, error: checked.error, detail: checked.detail },
    };
  }

  const effectiveTaskId = (typeof taskId === 'string' && taskId.trim())
    ? taskId.trim()
    : randomUUID();
  if (!isUuidString(effectiveTaskId)) {
    return {
      ok: false,
      preAdmissionFailure: true,
      requestError: { ok: false, error: 'invalid_input', detail: 'taskId must be a valid UUID string.' },
    };
  }

  // If caller signal is already aborted before dispatch, do not spawn the CLI at all.
  if (signal?.aborted) {
    return {
      ok: false,
      abortedBeforeSpawn: true,
      preAdmissionFailure: true,
      requestError: {
        ok: false,
        error: 'caller_cancelled',
        detail: 'Operator task was cancelled before dispatch.',
      },
    };
  }

  const probe = resolveOperatorCliBinary({
    binaryPath,
    bridgeBinaryPath,
    env,
    hostPlatform,
    homeDir,
    repoRoot,
    exists,
    stat,
  });
  if (!probe.found) {
    return {
      ok: false,
      preAdmissionFailure: true,
      requestError: makeOperatorMissingBinaryError(),
    };
  }

  const effectiveEndpoint = resolveOperatorIpcEndpoint({ ipcEndpoint, env });
  const runArgv = buildOperatorRunArgs({
    taskId: effectiveTaskId,
    configPath,
    ipcEndpoint: effectiveEndpoint,
  });
  const wireContract = {
    ...checked.value,
    forbid_standalone_ego: true,
  };
  const stdinBytes = Buffer.from(JSON.stringify(wireContract), 'utf8');

  let abortRequestedDuringAdmission = false;
  const onAdmissionAbort = () => {
    abortRequestedDuringAdmission = true;
  };
  if (signal) {
    signal.addEventListener('abort', onAdmissionAbort, { once: true });
  }

  onTaskAdmitting?.({
    taskId: effectiveTaskId,
    ipcEndpoint: effectiveEndpoint,
    binaryPath: probe.path,
  });

  let admissionRes;
  try {
    admissionRes = await execOperatorSingleJson({
      binaryPath: probe.path,
      argv: runArgv,
      stdinBytes,
      env,
      timeoutMs: rpcTimeoutMs,
      timeoutErrorCode: 'admission_unknown',
      fallbackTaskId: effectiveTaskId,
      acceptTaskView: true,
      acceptReceipt: !detach,
      signal: null, // Never kill the admission CLI mid-RPC; let ACK arrive or time out cleanly.
      abortKillsChild: false,
      spawnProcess,
    });
  } finally {
    signal?.removeEventListener?.('abort', onAdmissionAbort);
  }

  if (!admissionRes.ok) {
    if ((abortRequestedDuringAdmission || signal?.aborted) && !admissionRes.preAdmissionFailure) {
      // Admission state is uncertain while caller cancelled: attempt directional cancel on the pre-allocated task_id.
      const settledCancel = await cancelOperatorTaskUntilSettled({
        taskId: effectiveTaskId,
        ipcEndpoint: effectiveEndpoint,
        binaryPath: probe.path,
        env,
        hostPlatform,
        homeDir,
        repoRoot,
        rpcTimeoutMs,
        cancelWaitMs,
        onTaskView,
        spawnProcess,
        exists,
        stat,
      });
      if (settledCancel.receipt) {
        return detach && settledCancel.taskView
          ? { ok: true, kind: 'task_view', payload: settledCancel.taskView, taskId: effectiveTaskId, ipcEndpoint: effectiveEndpoint, binaryPath: probe.path }
          : { ok: true, kind: 'receipt', payload: settledCancel.receipt, taskId: effectiveTaskId, ipcEndpoint: effectiveEndpoint, binaryPath: probe.path };
      }
    }
    return {
      ok: false,
      preAdmissionFailure: Boolean(admissionRes.preAdmissionFailure),
      taskId: effectiveTaskId,
      ipcEndpoint: effectiveEndpoint,
      binaryPath: probe.path,
      requestError: admissionRes.requestError,
    };
  }

  if (admissionRes.kind === 'receipt') {
    return {
      ok: true,
      kind: 'receipt',
      payload: admissionRes.payload,
      taskId: effectiveTaskId,
      ipcEndpoint: effectiveEndpoint,
      binaryPath: probe.path,
    };
  }

  const admittedView = admissionRes.payload;
  try { onTaskView?.(admittedView); } catch {}

  if (admittedView.state === 'finished' && isValidOperatorReceipt(admittedView.receipt)) {
    return detach
      ? { ok: true, kind: 'task_view', payload: admittedView, taskId: effectiveTaskId, ipcEndpoint: effectiveEndpoint, binaryPath: probe.path }
      : { ok: true, kind: 'receipt', payload: admittedView.receipt, taskId: effectiveTaskId, ipcEndpoint: effectiveEndpoint, binaryPath: probe.path };
  }

  // If caller aborted while waiting for admission ACK, now send directional cancel to the admitted task_id.
  if (abortRequestedDuringAdmission || signal?.aborted) {
    const settledCancel = await cancelOperatorTaskUntilSettled({
      taskId: effectiveTaskId,
      ipcEndpoint: effectiveEndpoint,
      binaryPath: probe.path,
      env,
      hostPlatform,
      homeDir,
      repoRoot,
      rpcTimeoutMs,
      cancelWaitMs,
      onTaskView,
      spawnProcess,
      exists,
      stat,
    });
    if (settledCancel.receipt) {
      return detach && settledCancel.taskView
        ? { ok: true, kind: 'task_view', payload: settledCancel.taskView, taskId: effectiveTaskId, ipcEndpoint: effectiveEndpoint, binaryPath: probe.path }
        : { ok: true, kind: 'receipt', payload: settledCancel.receipt, taskId: effectiveTaskId, ipcEndpoint: effectiveEndpoint, binaryPath: probe.path };
    }
    return {
      ok: false,
      taskId: effectiveTaskId,
      ipcEndpoint: effectiveEndpoint,
      binaryPath: probe.path,
      requestError: settledCancel.requestError || {
        ok: false,
        error: 'caller_cancelled',
        detail: 'Operator task cancellation was requested after admission; inspect task_id for terminal state.',
        task_id: effectiveTaskId,
      },
    };
  }

  if (detach) {
    return {
      ok: true,
      kind: 'task_view',
      payload: admittedView,
      taskId: effectiveTaskId,
      ipcEndpoint: effectiveEndpoint,
      binaryPath: probe.path,
    };
  }

  const followRes = await followOperatorTask({
    binaryPath: probe.path,
    taskId: effectiveTaskId,
    afterSeq: admittedView.next_cursor,
    ipcEndpoint: effectiveEndpoint,
    env,
    signal,
    cancelWaitMs,
    onTaskView,
    onFollowChild,
    sendDirectionalCancel: () => runOperatorControl({
      control: { op: 'cancel', task_id: effectiveTaskId },
      ipcEndpoint: effectiveEndpoint,
      binaryPath: probe.path,
      env,
      hostPlatform,
      homeDir,
      repoRoot,
      rpcTimeoutMs,
      spawnProcess,
      exists,
      stat,
    }),
    spawnProcess,
  });

  return {
    ...followRes,
    taskId: effectiveTaskId,
    ipcEndpoint: effectiveEndpoint,
    binaryPath: probe.path,
  };
}

export function deriveStableTaskIdForSubmission(submissionId) {
  const bytes = createHash('sha256')
    .update(`kiki-dive:operator-v2:submission-task:${String(submissionId || '').trim().toLowerCase()}`)
    .digest()
    .subarray(0, 16);
  // RFC 4122 version 5 + variant 10xx so isUuidString() and Rust Uuid::parse_str() always accept it.
  bytes[6] = (bytes[6] & 0x0f) | 0x50;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = bytes.toString('hex');
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20, 32)}`;
}

export async function runOperatorV2({
  request,
  detach = false,
  taskId = '',
  configPath = '',
  ipcEndpoint = '',
  binaryPath = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  rpcTimeoutMs = DEFAULT_OPERATOR_RPC_TIMEOUT_MS,
  cancelWaitMs = DEFAULT_OPERATOR_CANCEL_WAIT_MS,
  signal = null,
  onTaskAdmitting = null,
  onRunAck = null,
  onTaskView = null,
  onFollowChild = null,
  mcpPool = null,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
} = {}) {
  if (!isPlainObject(request)) {
    return {
      ok: false,
      preAdmissionFailure: true,
      requestError: { ok: false, error: 'invalid_input', detail: 'Operator v2 request must be a JSON object.', admitted: false },
    };
  }

  const effectiveSubmissionId = isUuidString(request.submission_id)
    ? request.submission_id.trim()
    : randomUUID();
  const isSteerMessage = Boolean(request.message) && request.delivery_mode === 'steer';
  const explicitTaskId = isUuidString(taskId)
    ? taskId.trim()
    : (isUuidString(request.task_id) ? request.task_id.trim() : '');
  const effectiveTaskId = explicitTaskId || (isSteerMessage ? '' : deriveStableTaskIdForSubmission(effectiveSubmissionId));

  if (signal?.aborted) {
    return {
      ok: false,
      abortedBeforeSpawn: true,
      preAdmissionFailure: true,
      requestError: {
        ok: false,
        error: 'caller_cancelled',
        detail: 'Operator v2 request was cancelled before dispatch.',
        admitted: false,
        submission_id: effectiveSubmissionId,
        ...(effectiveTaskId ? { task_id: effectiveTaskId } : {}),
      },
    };
  }

  const effectiveEndpoint = resolveOperatorIpcEndpoint({ ipcEndpoint, env });
  const probe = resolveOperatorBinaryFast({
    mcpPool,
    binaryPath,
    bridgeBinaryPath,
    ipcEndpoint: effectiveEndpoint,
    configPath,
    env,
    hostPlatform,
    homeDir,
    repoRoot,
    exists,
    stat,
  });
  if (!probe.found) {
    return {
      ok: false,
      preAdmissionFailure: true,
      requestError: {
        ...makeOperatorMissingBinaryError(effectiveTaskId),
        admitted: false,
        submission_id: effectiveSubmissionId,
      },
    };
  }

  const wireRequest = {
    ...request,
    forbid_standalone_ego: true,
    ...(request?.contract && typeof request.contract === 'object'
      ? { contract: { ...request.contract, forbid_standalone_ego: true } }
      : {}),
    submission_id: effectiveSubmissionId,
    ...(effectiveTaskId ? { task_id: effectiveTaskId } : {}),
  };
  const runArgv = buildOperatorRunV2Args({
    taskId: effectiveTaskId,
    configPath,
    ipcEndpoint: effectiveEndpoint,
    detach: true,
  });
  const stdinBytes = Buffer.from(JSON.stringify(wireRequest), 'utf8');

  let abortRequestedDuringAdmission = false;
  const onAdmissionAbort = () => {
    abortRequestedDuringAdmission = true;
  };
  if (signal) {
    signal.addEventListener('abort', onAdmissionAbort, { once: true });
  }

  onTaskAdmitting?.({
    taskId: effectiveTaskId,
    sessionId: request.session_id || '',
    submissionId: effectiveSubmissionId,
    ipcEndpoint: effectiveEndpoint,
    binaryPath: probe.path,
  });

  let admissionRes;
  try {
    const mcpRes = mcpPool
      ? await execOperatorV2ViaMcp({
          mcpPool,
          binaryPath: probe.path,
          ipcEndpoint: effectiveEndpoint,
          configPath,
          headless: true,
          autoLaunch: operatorRunRequiresAutoLaunch(wireRequest),
          env,
          hostPlatform,
          spawnProcess,
          toolName: 'operator_run',
          args: wireRequest,
          timeoutMs: rpcTimeoutMs,
          timeoutErrorCode: 'admission_unknown',
          fallbackTaskId: effectiveTaskId,
          fallbackSubmissionId: effectiveSubmissionId,
          acceptRunAck: true,
          signal: null, // Let admission ACK complete or time out so we never lose track of a submitted turn.
          abortable: false,
          isWriteOp: true,
          retryOnDisconnect: false,
        })
      : { fallbackToCli: true };

    if (!mcpRes.fallbackToCli) {
      admissionRes = mcpRes;
    } else {
      admissionRes = await execOperatorSingleJson({
        binaryPath: probe.path,
        argv: runArgv,
        stdinBytes,
        env,
        timeoutMs: rpcTimeoutMs,
        timeoutErrorCode: 'admission_unknown',
        fallbackTaskId: effectiveTaskId,
        fallbackSubmissionId: effectiveSubmissionId,
        acceptRunAck: true,
        acceptReceipt: !detach,
        isV2: true,
        signal: null, // Let admission ACK complete or time out so we never lose track of a submitted turn.
        abortKillsChild: false,
        spawnProcess,
      });
    }
  } finally {
    signal?.removeEventListener?.('abort', onAdmissionAbort);
  }

  if (!admissionRes.ok) {
    if ((abortRequestedDuringAdmission || signal?.aborted) && !admissionRes.preAdmissionFailure && effectiveTaskId) {
      const settledCancel = await cancelOperatorTaskUntilSettled({
        taskId: effectiveTaskId,
        protocolVersion: 2,
        ipcEndpoint: effectiveEndpoint,
        configPath,
        binaryPath: probe.path,
        env,
        hostPlatform,
        homeDir,
        repoRoot,
        rpcTimeoutMs,
        cancelWaitMs,
        onTaskView,
        mcpPool,
        spawnProcess,
        exists,
        stat,
      });
      if (settledCancel.receipt) {
        return {
          ok: true,
          kind: 'receipt',
          payload: settledCancel.receipt,
          taskId: effectiveTaskId,
          submissionId: effectiveSubmissionId,
          ipcEndpoint: effectiveEndpoint,
          binaryPath: probe.path,
        };
      }
    }
    return {
      ok: false,
      preAdmissionFailure: Boolean(admissionRes.preAdmissionFailure),
      taskId: effectiveTaskId,
      submissionId: effectiveSubmissionId,
      ipcEndpoint: effectiveEndpoint,
      binaryPath: probe.path,
      requestError: admissionRes.requestError,
    };
  }

  if (admissionRes.kind === 'receipt') {
    return {
      ok: true,
      kind: 'receipt',
      payload: admissionRes.payload,
      taskId: admissionRes.payload.task_id || effectiveTaskId,
      sessionId: admissionRes.payload.session_id || request.session_id || '',
      submissionId: effectiveSubmissionId,
      ipcEndpoint: effectiveEndpoint,
      binaryPath: probe.path,
    };
  }

  const ack = admissionRes.payload;
  const admittedTaskId = ack.task_id || effectiveTaskId;
  try { onRunAck?.(ack); } catch {}
  if (ack.task_view) {
    try { onTaskView?.(ack.task_view); } catch {}
  }

  // Non-started dispositions (queued / steered / rejected) or detach=true return OperatorRunAck immediately.
  if (detach || ack.disposition !== 'started') {
    return {
      ok: true,
      kind: 'run_ack',
      payload: ack,
      sessionId: ack.session_id,
      taskId: admittedTaskId,
      submissionId: ack.submission_id,
      ipcEndpoint: effectiveEndpoint,
      binaryPath: probe.path,
    };
  }

  if (ack.task_view?.state === 'finished' && isValidOperatorReceipt(ack.task_view.receipt)) {
    return {
      ok: true,
      kind: 'receipt',
      payload: ack.task_view.receipt,
      ack,
      sessionId: ack.session_id,
      taskId: admittedTaskId,
      submissionId: ack.submission_id,
      ipcEndpoint: effectiveEndpoint,
      binaryPath: probe.path,
    };
  }

  if (abortRequestedDuringAdmission || signal?.aborted) {
    const settledCancel = await cancelOperatorTaskUntilSettled({
      taskId: admittedTaskId,
      protocolVersion: 2,
      ipcEndpoint: effectiveEndpoint,
      configPath,
      binaryPath: probe.path,
      env,
      hostPlatform,
      homeDir,
      repoRoot,
      rpcTimeoutMs,
      cancelWaitMs,
      onTaskView,
      mcpPool,
      spawnProcess,
      exists,
      stat,
    });
    if (settledCancel.receipt) {
      return {
        ok: true,
        kind: 'receipt',
        payload: settledCancel.receipt,
        ack,
        sessionId: ack.session_id,
        taskId: admittedTaskId,
        submissionId: ack.submission_id,
        ipcEndpoint: effectiveEndpoint,
        binaryPath: probe.path,
      };
    }
    return {
      ok: false,
      sessionId: ack.session_id,
      taskId: admittedTaskId,
      submissionId: ack.submission_id,
      ipcEndpoint: effectiveEndpoint,
      binaryPath: probe.path,
      requestError: settledCancel.requestError || {
        ok: false,
        error: 'caller_cancelled',
        detail: 'Operator v2 task cancellation was requested after admission; inspect task_id for terminal state.',
        task_id: admittedTaskId,
        submission_id: ack.submission_id,
      },
    };
  }

  if (admissionRes.viaMcp && mcpPool) {
    while (true) {
      if (signal?.aborted) {
        const settledCancel = await cancelOperatorTaskUntilSettled({
          taskId: admittedTaskId,
          protocolVersion: 2,
          ipcEndpoint: effectiveEndpoint,
          configPath,
          binaryPath: probe.path,
          bridgeBinaryPath,
          env,
          hostPlatform,
          homeDir,
          repoRoot,
          rpcTimeoutMs,
          cancelWaitMs,
          onTaskView,
          mcpPool,
          spawnProcess,
          exists,
          stat,
        });
        if (settledCancel.receipt) {
          return {
            ok: true,
            kind: 'receipt',
            payload: settledCancel.receipt,
            ack,
            sessionId: ack.session_id,
            taskId: admittedTaskId,
            submissionId: ack.submission_id,
            ipcEndpoint: effectiveEndpoint,
            binaryPath: probe.path,
          };
        }
        return {
          ok: false,
          aborted: true,
          ack,
          sessionId: ack.session_id,
          taskId: admittedTaskId,
          submissionId: ack.submission_id,
          ipcEndpoint: effectiveEndpoint,
          binaryPath: probe.path,
          requestError: settledCancel.requestError || {
            ok: false,
            error: 'caller_cancelled',
            detail: 'Operator v2 task cancellation was requested; inspect task_id for terminal state.',
            task_id: admittedTaskId,
            submission_id: ack.submission_id,
          },
        };
      }

      const waitRes = await runOperatorControlV2({
        control: { op: 'wait', tasks: [admittedTaskId], wait_ms: 30_000 },
        ipcEndpoint: effectiveEndpoint,
        configPath,
        binaryPath: probe.path,
        bridgeBinaryPath,
        env,
        hostPlatform,
        homeDir,
        repoRoot,
        rpcTimeoutMs,
        signal,
        mcpPool,
        spawnProcess,
        exists,
        stat,
      });

      if (waitRes.aborted || signal?.aborted) {
        continue;
      }
      if (!waitRes.ok) {
        return {
          ok: false,
          ack,
          sessionId: ack.session_id,
          taskId: admittedTaskId,
          submissionId: ack.submission_id,
          ipcEndpoint: effectiveEndpoint,
          binaryPath: probe.path,
          requestError: waitRes.requestError,
        };
      }

      const readyItem = (waitRes.payload.ready || []).find((item) => item?.task_id === admittedTaskId);
      if (readyItem) {
        if (isValidOperatorReceipt(readyItem.receipt)) {
          return {
            ok: true,
            kind: 'receipt',
            payload: readyItem.receipt,
            ack,
            sessionId: ack.session_id,
            taskId: admittedTaskId,
            submissionId: ack.submission_id,
            ipcEndpoint: effectiveEndpoint,
            binaryPath: probe.path,
          };
        }
        return {
          ok: false,
          ack,
          sessionId: ack.session_id,
          taskId: admittedTaskId,
          submissionId: ack.submission_id,
          ipcEndpoint: effectiveEndpoint,
          binaryPath: probe.path,
          requestError: {
            ok: false,
            error: 'invalid_cli_output',
            detail: 'Operator v2 task finished without a valid OperatorReceipt.',
            task_id: admittedTaskId,
            submission_id: ack.submission_id,
          },
        };
      }

      const stillPending = (waitRes.payload.pending || []).some((item) => item?.task_id === admittedTaskId);
      if (!stillPending) {
        const statusRes = await runOperatorControlV2({
          control: { op: 'status', task_id: admittedTaskId },
          ipcEndpoint: effectiveEndpoint,
          configPath,
          binaryPath: probe.path,
          bridgeBinaryPath,
          env,
          hostPlatform,
          homeDir,
          repoRoot,
          rpcTimeoutMs,
          signal,
          mcpPool,
          spawnProcess,
          exists,
          stat,
        });
        if (statusRes.ok && statusRes.payload?.task?.state === 'finished' && isValidOperatorReceipt(statusRes.payload.task.receipt)) {
          return {
            ok: true,
            kind: 'receipt',
            payload: statusRes.payload.task.receipt,
            ack,
            sessionId: ack.session_id,
            taskId: admittedTaskId,
            submissionId: ack.submission_id,
            ipcEndpoint: effectiveEndpoint,
            binaryPath: probe.path,
          };
        }
        return {
          ok: false,
          ack,
          sessionId: ack.session_id,
          taskId: admittedTaskId,
          submissionId: ack.submission_id,
          ipcEndpoint: effectiveEndpoint,
          binaryPath: probe.path,
          requestError: statusRes.requestError || {
            ok: false,
            error: 'unknown_task',
            detail: 'Operator v2 task disappeared before a terminal receipt arrived.',
            task_id: admittedTaskId,
            submission_id: ack.submission_id,
          },
        };
      }
    }
  }

  const followRes = await followOperatorTask({
    binaryPath: probe.path,
    taskId: admittedTaskId,
    afterSeq: typeof ack.task_view?.next_cursor === 'number' ? ack.task_view.next_cursor : 0,
    ipcEndpoint: effectiveEndpoint,
    env,
    signal,
    cancelWaitMs,
    onTaskView,
    onFollowChild,
    sendDirectionalCancel: () => runOperatorControlV2({
      control: { op: 'cancel', task_id: admittedTaskId },
      ipcEndpoint: effectiveEndpoint,
      configPath,
      binaryPath: probe.path,
      env,
      hostPlatform,
      homeDir,
      repoRoot,
      rpcTimeoutMs,
      mcpPool,
      spawnProcess,
      exists,
      stat,
    }),
    spawnProcess,
  });

  return {
    ...followRes,
    ack,
    sessionId: ack.session_id,
    taskId: admittedTaskId,
    submissionId: ack.submission_id,
    ipcEndpoint: effectiveEndpoint,
    binaryPath: probe.path,
  };
}

export async function runOperatorControlV2({
  control,
  ipcEndpoint = '',
  configPath = '',
  binaryPath = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  rpcTimeoutMs = DEFAULT_OPERATOR_RPC_TIMEOUT_MS,
  signal = null,
  mcpPool = null,
  noAutoLaunch = false,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
} = {}) {
  const checked = validateOperatorControlArgs(control);
  if (!checked.ok) {
    return {
      ok: false,
      preAdmissionFailure: true,
      requestError: { ok: false, error: checked.error, detail: checked.detail, admitted: false },
    };
  }
  const validControl = { ...checked.control };
  if (validControl.op === 'steer') {
    return {
      ok: false,
      preAdmissionFailure: true,
      requestError: { ok: false, error: 'invalid_input', detail: 'op="steer" is v1-only; use dive_run({session_id, message, delivery_mode:"steer"}) in v2.', admitted: false },
    };
  }
  // For v2 status by task_id without explicit after_seq, omit after_seq unless caller asked for one.
  if (validControl.op === 'status' && control.after_seq === undefined) {
    delete validControl.after_seq;
  }

  const effectiveEndpoint = resolveOperatorIpcEndpoint({ ipcEndpoint, env });
  const effectiveConfigPath = typeof configPath === 'string' ? configPath.trim() : '';
  const probe = resolveOperatorBinaryFast({
    mcpPool,
    binaryPath,
    bridgeBinaryPath,
    ipcEndpoint: effectiveEndpoint,
    configPath: effectiveConfigPath,
    env,
    hostPlatform,
    homeDir,
    repoRoot,
    exists,
    stat,
  });
  if (!probe.found) {
    return {
      ok: false,
      preAdmissionFailure: true,
      requestError: {
        ...makeOperatorMissingBinaryError(validControl.task_id || ''),
        admitted: false,
      },
    };
  }

  const isWait = validControl.op === 'wait';
  const isCancel = validControl.op === 'cancel';
  const isExplicitUnlimitedRpc = rpcTimeoutMs === 0 || rpcTimeoutMs === null || rpcTimeoutMs === '0';
  const effectiveTimeoutMs = isExplicitUnlimitedRpc
    ? 0
    : (isWait
        ? Math.max(Number(rpcTimeoutMs) || DEFAULT_OPERATOR_RPC_TIMEOUT_MS, (Number(validControl.wait_ms) || 0) + 15_000)
        : rpcTimeoutMs);

  if (mcpPool) {
    const mcpRes = await execOperatorV2ViaMcp({
      mcpPool,
      binaryPath: probe.path,
      ipcEndpoint: effectiveEndpoint,
      configPath: effectiveConfigPath,
      headless: true,
      autoLaunch: false,
      env,
      hostPlatform,
      spawnProcess,
      toolName: 'operator_control',
      args: validControl,
      timeoutMs: effectiveTimeoutMs,
      timeoutErrorCode: isWait ? 'wait_timeout' : 'operator_rpc_timeout',
      fallbackTaskId: validControl.task_id || '',
      fallbackSubmissionId: validControl.submission_id || '',
      acceptCustom: (parsed) => matchOperatorControlV2Payload(validControl.op, parsed),
      signal,
      abortable: !isCancel,
      abortErrorCode: isWait ? 'wait_cancelled' : 'caller_cancelled',
      abortDetail: isWait
        ? 'Wait cancelled by caller; background Operator tasks continue running.'
        : 'Operator control request was cancelled by caller signal.',
      isWriteOp: isCancel,
      retryOnDisconnect: OPERATOR_MCP_READ_RETRYABLE_OPS.has(validControl.op),
    });
    if (!mcpRes.fallbackToCli) {
      return {
        ...mcpRes,
        binaryPath: probe.path,
        ipcEndpoint: effectiveEndpoint,
      };
    }
  }

  const stdinBytes = Buffer.from(JSON.stringify(validControl), 'utf8');
  const useNoAutoLaunch = Boolean(noAutoLaunch || mcpPool);
  const runCliControl = (passNoAutoLaunch) => execOperatorSingleJson({
    binaryPath: probe.path,
    argv: buildOperatorControlV2Args({
      ipcEndpoint: effectiveEndpoint,
      configPath: effectiveConfigPath,
      noAutoLaunch: passNoAutoLaunch,
    }),
    stdinBytes,
    env,
    timeoutMs: effectiveTimeoutMs,
    timeoutErrorCode: isWait ? 'wait_timeout' : 'operator_rpc_timeout',
    fallbackTaskId: validControl.task_id || '',
    fallbackSubmissionId: validControl.submission_id || '',
    acceptCustom: (parsed) => matchOperatorControlV2Payload(validControl.op, parsed),
    isV2: true,
    signal,
    // Read-only ops and wait can stop only the local CLI client without touching any background task; cancel must not be aborted mid-flight.
    abortKillsChild: validControl.op !== 'cancel',
    abortErrorCode: isWait ? 'wait_cancelled' : 'caller_cancelled',
    abortDetail: isWait
      ? 'Wait cancelled by caller; background Operator tasks continue running.'
      : 'Operator control request was cancelled by caller signal.',
    spawnProcess,
  });

  let res = await runCliControl(useNoAutoLaunch);
  if (
    useNoAutoLaunch
    && !res.ok
    && res.requestError?.error === 'usage'
    && /unexpected argument '--no-auto-launch'/i.test(res.requestError?.detail || '')
  ) {
    // Older pre-merge CLI binaries lack `--no-auto-launch` on `operator control --stdin`; fall back cleanly once.
    res = await runCliControl(false);
  }

  return {
    ...res,
    binaryPath: probe.path,
    ipcEndpoint: effectiveEndpoint,
  };
}

export async function queryActiveOperatorSessions({
  ipcEndpoint = '',
  configPath = '',
  binaryPath = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  rpcTimeoutMs = 2_000,
  signal = null,
  mcpPool = null,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
} = {}) {
  const effectiveEndpoint = resolveOperatorIpcEndpoint({ ipcEndpoint, env });
  const effectiveConfigPath = typeof configPath === 'string' ? configPath.trim() : '';
  const probe = resolveOperatorBinaryFast({
    mcpPool,
    binaryPath,
    bridgeBinaryPath,
    ipcEndpoint: effectiveEndpoint,
    configPath: effectiveConfigPath,
    env,
    hostPlatform,
    homeDir,
    repoRoot,
    exists,
    stat,
  });
  if (!probe.found) {
    return {
      ok: false,
      binaryFound: false,
      activeSessions: [],
      requestError: makeOperatorMissingBinaryError(),
    };
  }

  let res = null;
  if (
    mcpPool
    && typeof mcpPool.hasLiveConnection === 'function'
    && mcpPool.hasLiveConnection({
      binaryPath: probe.path,
      ipcEndpoint: effectiveEndpoint,
      configPath: effectiveConfigPath,
      hostPlatform,
    })
  ) {
    const mcpRes = await execOperatorV2ViaMcp({
      mcpPool,
      binaryPath: probe.path,
      ipcEndpoint: effectiveEndpoint,
      configPath: effectiveConfigPath,
      headless: true,
      autoLaunch: false,
      env,
      hostPlatform,
      spawnProcess,
      toolName: 'operator_control',
      args: { op: 'status', active: true },
      timeoutMs: rpcTimeoutMs,
      timeoutErrorCode: 'operator_status_timeout',
      acceptCustom: (parsed) => (
        isValidOperatorStatusResponse(parsed)
          ? { kind: 'status', payload: parsed }
          : null
      ),
      signal,
      abortable: true,
      isWriteOp: false,
      retryOnDisconnect: false,
    });
    if (!mcpRes.fallbackToCli) {
      res = mcpRes;
    }
  }

  if (!res) {
    const argv = buildOperatorActiveStatusArgs({
      ipcEndpoint: effectiveEndpoint,
      configPath: effectiveConfigPath,
      noAutoLaunch: true,
    });
    res = await execOperatorSingleJson({
      binaryPath: probe.path,
      argv,
      env,
      timeoutMs: rpcTimeoutMs,
      timeoutErrorCode: 'operator_status_timeout',
      acceptCustom: (parsed) => (
        isValidOperatorStatusResponse(parsed)
          ? { kind: 'status', payload: parsed }
          : null
      ),
      isV2: true,
      signal,
      abortKillsChild: true,
      spawnProcess,
    });
  }

  if (!res.ok) {
    return {
      ok: false,
      binaryFound: true,
      binaryPath: probe.path,
      ipcEndpoint: effectiveEndpoint,
      activeSessions: [],
      requestError: res.requestError,
    };
  }

  const activeSessions = Array.isArray(res.payload?.active_sessions) ? res.payload.active_sessions : [];
  return {
    ok: true,
    binaryFound: true,
    binaryPath: probe.path,
    ipcEndpoint: effectiveEndpoint,
    activeSessions,
    payload: res.payload,
  };
}
