import { spawn } from 'node:child_process';
import { existsSync, statSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { REASONING_EFFORTS } from './definitions.mjs';

const LIB_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(LIB_DIR, '..', '..', '..');
const DEFAULT_CLI_TIMEOUT_MS = 180_000;
const MIN_CLI_TIMEOUT_MS = 1_000;
const MAX_CLI_TIMEOUT_MS = 600_000;
const MAX_STDOUT_BYTES = 2 * 1024 * 1024;
const MAX_STDERR_BYTES = 64 * 1024;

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
 * Probe for the kikidive / rust-cua standalone CLI binary in strict priority order:
 * 1) explicit cliBinaryPath setting
 * 2) env.KIKI_DIVE_CLI_BIN / env.RUSTCUA_CLI_BIN
 * 3) PATH directories
 * 4) ~/.kikidive/bin and ~/.cargo/bin
 * 5) repo-relative target/{release,debug}
 */
export function probeDiveCliBinary({
  binaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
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

  const explicitHit = checkCandidate(binaryPath, 'setting');
  if (explicitHit) return explicitHit;

  for (const envKey of ['KIKI_DIVE_CLI_BIN', 'RUSTCUA_CLI_BIN']) {
    const hit = checkCandidate(env?.[envKey], 'env');
    if (hit) return hit;
  }

  const names = platformBinaryNames(hostPlatform);

  for (const dir of splitPathEnv(env, hostPlatform)) {
    for (const name of names) {
      const hit = checkCandidate(path.join(dir, name), 'path');
      if (hit) return hit;
    }
  }

  if (typeof homeDir === 'string' && homeDir.trim()) {
    const userBinDirs = [
      path.join(homeDir, '.kikidive', 'bin'),
      path.join(homeDir, '.cargo', 'bin'),
    ];
    for (const dir of userBinDirs) {
      for (const name of names) {
        const hit = checkCandidate(path.join(dir, name), 'home');
        if (hit) return hit;
      }
    }
  }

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

export function buildDiveDaemonStatusArgs({ ipcEndpoint = '' } = {}) {
  const args = ['--json'];
  const trimmedEndpoint = typeof ipcEndpoint === 'string' ? ipcEndpoint.trim() : '';
  if (trimmedEndpoint) {
    args.push('--ipc-endpoint', trimmedEndpoint);
  }
  args.push('daemon', 'status');
  return args;
}

export async function queryDiveDaemonStatus({
  ipcEndpoint = '',
  binaryPath = '',
  bridgeBinaryPath = '',
  env = process.env,
  hostPlatform = process.platform,
  homeDir = os.homedir(),
  repoRoot = REPO_ROOT,
  timeoutMs = 4_000,
  signal = null,
  spawnProcess = spawn,
  exists = existsSync,
  stat = statSync,
} = {}) {
  signal?.throwIfAborted?.();

  let probe = probeDiveCliBinary({
    binaryPath,
    env,
    hostPlatform,
    homeDir,
    repoRoot,
    exists,
    stat,
  });

  if (!probe.found && typeof bridgeBinaryPath === 'string' && bridgeBinaryPath.trim()) {
    const bridgeDir = path.dirname(bridgeBinaryPath.trim());
    for (const name of platformBinaryNames(hostPlatform)) {
      const sibling = path.join(bridgeDir, name);
      if (isRegularFile(sibling, { exists, stat })) {
        probe = { found: true, path: sibling, source: 'bridge-sibling', searched: [...probe.searched, sibling] };
        break;
      }
    }
  }

  if (!probe.found) {
    return {
      ok: false,
      code: 'cli_binary_not_found',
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
  const effectiveTimeoutMs = Number.isFinite(Number(timeoutMs))
    ? Math.min(15_000, Math.max(500, Math.round(Number(timeoutMs))))
    : 4_000;

  return new Promise((resolve) => {
    let child;
    try {
      child = spawnProcess(probe.path, argv, {
        stdio: ['ignore', 'pipe', 'pipe'],
        windowsHide: true,
        shell: false,
        env,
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
    let stdoutText = '';
    let stderrText = '';

    const finish = (payload) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      signal?.removeEventListener?.('abort', onAbort);
      resolve(payload);
    };

    const onAbort = () => {
      killProcessTree(child, hostPlatform, spawnProcess);
      finish({ ok: false, code: 'aborted', executionMode: null, pid: null, status: null });
    };

    const timer = setTimeout(() => {
      killProcessTree(child, hostPlatform, spawnProcess);
      finish({ ok: false, code: 'timeout', executionMode: null, pid: null, status: null });
    }, effectiveTimeoutMs);
    timer.unref?.();

    if (signal) {
      if (signal.aborted) {
        onAbort();
        return;
      }
      signal.addEventListener('abort', onAbort, { once: true });
    }

    child.stdout?.on('data', (chunk) => {
      if (stdoutText.length < 256 * 1024) stdoutText += chunk.toString('utf8');
    });
    child.stderr?.on('data', (chunk) => {
      if (stderrText.length < MAX_STDERR_BYTES) stderrText += chunk.toString('utf8');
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
      const parsed = parseDiveCliJsonOutput(stdoutText);
      if (exitCode !== 0 || !parsed || typeof parsed !== 'object') {
        finish({
          ok: false,
          code: 'daemon_status_unavailable',
          exitCode,
          executionMode: null,
          pid: null,
          status: parsed || null,
          ...(stderrText.trim() ? { stderr: stderrText.trim() } : {}),
        });
        return;
      }
      const statusBody = (parsed?.status && typeof parsed.status === 'object') ? parsed.status : parsed;
      const rawMode = statusBody?.settings?.mode;
      const executionMode = typeof rawMode === 'string' && rawMode.trim()
        ? rawMode.trim().toLowerCase().replace(/-/g, '_')
        : null;
      const pid = Number.isInteger(statusBody?.instance?.pid) ? statusBody.instance.pid : null;
      finish({
        ok: true,
        exitCode: 0,
        executionMode,
        pid,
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
    const msg = 'Kiki Dive CLI binary (kikidive / rust-cua) is not installed on this machine. The kiki-dive plugin ships with Kiki, while the standalone autonomous engine binary must be downloaded separately. Set cliBinaryPath in plugin settings, set KIKI_DIVE_CLI_BIN, or place kikidive / rust-cua in PATH or ~/.kikidive/bin. You can still use dive_observe and dive_act directly right now.';
    return {
      ok: false,
      code: 'cli_binary_not_found',
      message: msg,
      error: msg,
      searchedCandidates: probe.searched.slice(0, 12),
      expectedBinaries: [...DIVE_CLI_BINARY_NAMES],
    };
  }

  const effectiveTimeoutMs = Number.isFinite(Number(timeoutMs))
    ? Math.min(MAX_CLI_TIMEOUT_MS, Math.max(MIN_CLI_TIMEOUT_MS, Math.round(Number(timeoutMs))))
    : DEFAULT_CLI_TIMEOUT_MS;
  const argv = buildDiveCliArgs({
    prompt: trimmedPrompt,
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
        env,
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
    let stdoutText = '';
    let stderrText = '';
    let stdoutTruncated = false;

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

    const timer = setTimeout(() => {
      timedOut = true;
      killProcessTree(child, hostPlatform, spawnProcess);
    }, effectiveTimeoutMs);
    timer.unref?.();

    if (signal) {
      if (signal.aborted) {
        aborted = true;
        killProcessTree(child, hostPlatform, spawnProcess);
      } else {
        signal.addEventListener('abort', onAbort, { once: true });
      }
    }

    child.stdout?.on('data', (chunk) => {
      const piece = chunk.toString('utf8');
      if (stdoutText.length + piece.length <= MAX_STDOUT_BYTES) {
        stdoutText += piece;
      } else {
        stdoutTruncated = true;
        stdoutText = (stdoutText + piece).slice(-MAX_STDOUT_BYTES);
      }
    });

    child.stderr?.on('data', (chunk) => {
      stderrText = (stderrText + chunk.toString('utf8')).slice(-MAX_STDERR_BYTES);
    });

    child.once('error', (err) => {
      finish({
        ok: false,
        code: 'cli_spawn_failed',
        message: `Failed to run ${probe.path}: ${err?.message || String(err)}`,
        ...(stderrText.trim() ? { stderr: stderrText.trim() } : {}),
      });
    });

    child.once('close', (exitCode, exitSignal) => {
      const stderrTrimmed = stderrText.trim();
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
          ...(stdoutText.trim() ? { stdout: stdoutText.trim().slice(0, 2000) } : {}),
          ...(stderrTrimmed ? { stderr: stderrTrimmed } : {}),
          ...(stdoutTruncated ? { stdoutTruncated: true } : {}),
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
          ...(stdoutTruncated ? { stdoutTruncated: true } : {}),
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
        ...(stdoutTruncated ? { stdoutTruncated: true } : {}),
      });
    });
  });
}
