import { createHash } from 'node:crypto';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {
  assertCoordinateMode,
  resolveActionsGeometry,
  resolveZoomCropBounds,
  targetPixelsToNormalized1000,
} from './coordinates.mjs';
import { LOCAL_DRIVER_BACKENDS, normalizeCuaSettings } from './definitions.mjs';
import { applyGridOverlayToPng, parsePngDimensions } from './png-utils.mjs';
import {
  actProviderTarget,
  computeRemoteActTimeoutBudgetMs,
  discoverCuaProviders,
  fetchProviderTargets,
  observeProviderTarget,
  resolveCuaProviderBusDir,
  setProviderTakeover,
} from './provider-bus.mjs';
import { createRustBridge, resolveConfiguredRustBridgeBinary, resolveRustBridgeBinaryPath } from './rust-bridge.mjs';
import { createUnixDriver } from './unix-driver.mjs';
import { createWin32Bridge } from './win32-bridge.mjs';

export const STREAM_FRAME_MAGIC = 0x4b;
export const STREAM_PNG_KIND = 0x02;
export const STREAM_JPEG_KIND = 0x03;
export const STREAM_HEADER_BYTES = 16;
const DEFAULT_FAST_TARGETS_CACHE_TTL_MS = 5_000;
const DEFAULT_STALE_TARGETS_CACHE_TTL_MS = 60_000;
const FAST_PROVIDER_TARGETS_TIMEOUT_MS = 1_200;
const DEFAULT_STREAM_META_HEARTBEAT_MS = 2_000;
const RUST_BRIDGE_DEFAULT_CAPABILITIES = Object.freeze([
  'screenshot', 'zoom', 'grid', 'click', 'move', 'drag', 'scroll', 'type', 'key',
  'takeover', 'windows_list', 'windows_focus',
]);
const LEGACY_DEFAULT_CAPABILITIES = Object.freeze([
  'screenshot', 'zoom', 'grid', 'som', 'click', 'move', 'drag', 'scroll', 'type', 'key',
  'clipboard', 'takeover', 'windows',
]);
const FAILED_OUTCOME_STATUSES = new Set(['failed', 'nack', 'unknown']);
const CORE_STOPPED_STATES = new Set(['terminated', 'paused', 'editing']);
const WINDOW_COORDINATE_CAPABILITIES = new Set([
  'click', 'move', 'drag', 'scroll', 'type', 'key', 'screenshot', 'zoom', 'grid', 'som', 'clipboard',
]);

export function hasValidBounds(bounds) {
  return Boolean(bounds)
    && typeof bounds === 'object'
    && Number.isFinite(bounds.x)
    && Number.isFinite(bounds.y)
    && Number.isFinite(bounds.width)
    && Number.isFinite(bounds.height)
    && bounds.width > 0
    && bounds.height > 0;
}

function buildStreamTargetGateError(target) {
  const canScreenshot = Array.isArray(target?.capabilities) && target.capabilities.includes('screenshot');
  const dims = target?.dimensions;
  const hasDimensions = Boolean(dims
    && Number.isFinite(dims.width)
    && dims.width > 0
    && Number.isFinite(dims.height)
    && dims.height > 0);
  if (canScreenshot && hasDimensions) return null;
  const err = new Error(!canScreenshot
    ? `Target "${target?.id}" does not support screenshot capture for preview streaming.`
    : `Target "${target?.id}" has no valid dimensions for preview streaming.`);
  err.code = !canScreenshot ? 'unsupported_capability' : 'stream_target_unavailable';
  err.targetId = target?.id ?? null;
  if (!canScreenshot) err.capability = 'screenshot';
  return err;
}

function extractCoreSessionState(statusResult) {
  const raw = statusResult?.session?.state ?? statusResult?.state ?? null;
  return typeof raw === 'string' ? raw.toLowerCase() : null;
}

function filterWindowCapabilities(driverCapabilities, { rustBridge = false, bounds = null } = {}) {
  const base = driverCapabilities.filter((cap) => cap !== 'windows');
  if (rustBridge || !hasValidBounds(bounds)) {
    return base.filter((cap) => !WINDOW_COORDINATE_CAPABILITIES.has(cap));
  }
  return base;
}

function isFailedOutcomeStatus(status) {
  return typeof status === 'string' && FAILED_OUTCOME_STATUSES.has(status.toLowerCase());
}

function isDriverStepFailure(stepRes) {
  if (!stepRes || typeof stepRes !== 'object') return false;
  return stepRes.ok === false
    || stepRes.blocked === true
    || isFailedOutcomeStatus(stepRes.outcome?.status);
}

function describeDriverStepFailure(stepRes, fallbackCode = 'local_action_failed') {
  const outcome = stepRes?.outcome && typeof stepRes.outcome === 'object' ? stepRes.outcome : null;
  const code = stepRes?.code
    || outcome?.code
    || outcome?.error?.code
    || (outcome?.status ? `action_${String(outcome.status).toLowerCase()}` : fallbackCode);
  const message = stepRes?.message
    || stepRes?.error
    || outcome?.message
    || outcome?.error?.message
    || `Local driver action failed (${code}).`;
  return { code, message };
}

function normalizeMoveDriverResult(moveRes) {
  if (moveRes && typeof moveRes === 'object'
    && ('ok' in moveRes || 'blocked' in moveRes || 'outcome' in moveRes || 'error' in moveRes || 'code' in moveRes)) {
    return moveRes;
  }
  const moveCursor = moveRes && typeof moveRes === 'object'
    ? (moveRes.cursor && typeof moveRes.cursor === 'object'
        ? moveRes.cursor
        : (Number.isFinite(moveRes.x) && Number.isFinite(moveRes.y) ? moveRes : undefined))
    : undefined;
  return {
    ok: true,
    blocked: false,
    ...(moveCursor ? { cursor: moveCursor } : {}),
  };
}

const BATCH_SUCCESS_OUTCOMES = new Set(['executed', 'planned', 'applied_unverified']);

function isStaleObservationError(err) {
  if (!err || typeof err !== 'object') return false;
  return err.code === 'stale_binding'
    || err.rpcCode === -32005
    || err.data?.code === 'stale_binding'
    || err.data?.ipc_code === 'stale_binding';
}

function isFiniteCoordinate(value) {
  if (typeof value === 'number') return Number.isFinite(value);
  if (typeof value === 'string' && value.trim() !== '') return Number.isFinite(Number(value));
  return false;
}

function isBatchableLocalAction(act) {
  if (!act || typeof act !== 'object') return false;
  const button = String(act.button || 'left').toLowerCase();
  const validButton = button === 'left' || button === 'right' || button === 'middle';
  const hasCoords = act.x !== undefined && act.x !== null && act.y !== undefined && act.y !== null;
  const hasAnyCoord = (act.x !== undefined && act.x !== null) || (act.y !== undefined && act.y !== null);
  switch (act.kind) {
    case 'click': {
      const modifiers = act.modifiers;
      if (Array.isArray(modifiers)) {
        if (modifiers.length > 0) return false;
      } else if (modifiers !== undefined && modifiers !== null) {
        return false;
      }
      const count = act.count === undefined || act.count === null ? 1 : Number(act.count);
      return isFiniteCoordinate(act.x) && isFiniteCoordinate(act.y)
        && validButton && Number.isInteger(count) && count >= 1 && count <= 255;
    }
    case 'move':
      return isFiniteCoordinate(act.x) && isFiniteCoordinate(act.y);
    case 'mouse_down':
    case 'mouse_up':
      if (!hasAnyCoord) return validButton;
      return hasCoords && isFiniteCoordinate(act.x) && isFiniteCoordinate(act.y) && validButton;
    case 'drag':
      return String(act.button || 'left') === 'left'
        && isFiniteCoordinate(act.startX) && isFiniteCoordinate(act.startY)
        && isFiniteCoordinate(act.endX) && isFiniteCoordinate(act.endY);
    case 'scroll': {
      const deltaX = Number(act.deltaX) || 0;
      const deltaY = Number(act.deltaY) || 0;
      return isFiniteCoordinate(act.x) && isFiniteCoordinate(act.y)
        && Math.abs(deltaX) <= 0.001
        && Math.abs(deltaY) > 0.001
        && Math.abs(Math.round(deltaY)) <= 20;
    }
    case 'type': {
      const mode = String(act.mode || 'auto').toLowerCase();
      return mode === 'auto' || mode === 'unicode';
    }
    case 'key':
    case 'wait':
      return true;
    default:
      return false;
  }
}

function normalizeStreamEpoch(raw) {
  const num = Number(raw);
  if (!Number.isInteger(num) || num < 0) return null;
  return num >>> 0;
}

function sanitizeAgentToolArgs(rawArgs) {
  if (!rawArgs || typeof rawArgs !== 'object' || Array.isArray(rawArgs)) return {};
  const {
    fromHumanPanel: _ignoredFromHumanPanel,
    overrideHumanTakeover: _ignoredOverrideHumanTakeover,
    humanPanelToken: _ignoredHumanPanelToken,
    ...safeArgs
  } = rawArgs;
  return safeArgs;
}

export function packStreamFrame({
  kind = STREAM_PNG_KIND,
  width,
  height,
  seq = 0,
  epoch = undefined,
  headerFormat = undefined,
  timestampMs = Date.now(),
  bytes,
}) {
  const payload = Buffer.isBuffer(bytes) ? bytes : Buffer.from(bytes);
  const out = Buffer.allocUnsafe(STREAM_HEADER_BYTES + payload.length);
  out[0] = STREAM_FRAME_MAGIC;
  out[1] = kind & 0xff;
  out.writeUInt16BE(Math.min(65535, Math.max(0, Math.round(width) || 0)), 2);
  out.writeUInt16BE(Math.min(65535, Math.max(0, Math.round(height) || 0)), 4);
  out.writeUInt16BE(seq & 0xffff, 6);
  const useEpochHeader = headerFormat === 'epoch-u32-v2'
    || (headerFormat !== 'v1' && epoch !== undefined && epoch !== null);
  if (useEpochHeader) {
    out.writeUInt32BE(Math.max(0, Math.trunc(Number(epoch) || 0)) >>> 0, 8);
    out.writeUInt32BE(Math.trunc(Number(timestampMs) || 0) >>> 0, 12);
  } else {
    out.writeDoubleBE(Number(timestampMs) || 0, 8);
  }
  payload.copy(out, STREAM_HEADER_BYTES);
  return out;
}

export function unpackStreamFrameHeader(buf, { headerFormat = 'epoch-u32-v2' } = {}) {
  const b = Buffer.isBuffer(buf) ? buf : Buffer.from(buf);
  if (b.length < STREAM_HEADER_BYTES || b[0] !== STREAM_FRAME_MAGIC) return null;
  if (headerFormat === 'v1') {
    return {
      magic: b[0],
      kind: b[1],
      width: b.readUInt16BE(2),
      height: b.readUInt16BE(4),
      seq: b.readUInt16BE(6),
      timestampMs: b.readDoubleBE(8),
      headerBytes: STREAM_HEADER_BYTES,
    };
  }
  return {
    magic: b[0],
    kind: b[1],
    width: b.readUInt16BE(2),
    height: b.readUInt16BE(4),
    seq: b.readUInt16BE(6),
    epoch: b.readUInt32BE(8),
    timestampMsLow: b.readUInt32BE(12),
    headerBytes: STREAM_HEADER_BYTES,
  };
}

export function packPngStreamFrame({ width, height, seq = 0, epoch = undefined, headerFormat = undefined, timestampMs = Date.now(), pngBytes }) {
  return packStreamFrame({ kind: STREAM_PNG_KIND, width, height, seq, epoch, headerFormat, timestampMs, bytes: pngBytes });
}

function resolveWaitDurationMs(raw, fallback = 250) {
  if (raw === undefined || raw === null || raw === '') return fallback;
  const parsed = Number(raw);
  if (!Number.isFinite(parsed)) return fallback;
  return Math.min(10000, Math.max(0, parsed));
}

function sleepMs(ms, signal) {
  const delay = Math.max(0, Math.round(Number(ms) || 0));
  if (delay === 0) {
    if (signal?.aborted) {
      return Promise.reject(signal.reason || new Error('Aborted during wait'));
    }
    return Promise.resolve();
  }
  return new Promise((resolve, reject) => {
    const onAbort = () => {
      clearTimeout(timer);
      reject(signal.reason || new Error('Aborted during wait'));
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener?.('abort', onAbort);
      resolve();
    }, delay);
    if (signal) {
      if (signal.aborted) {
        clearTimeout(timer);
        reject(signal.reason || new Error('Aborted'));
        return;
      }
      signal.addEventListener('abort', onAbort, { once: true });
    }
  });
}

function normalizeRemoteProviderErrorCode(error, fallback = 'provider_action_failed') {
  if (typeof error?.code === 'string' && error.code.trim()) return error.code.trim();
  if (error?.name === 'TimeoutError'
    || error?.code === 'ABORT_ERR'
    || error?.code === 'UND_ERR_HEADERS_TIMEOUT'
    || error?.code === 'UND_ERR_BODY_TIMEOUT') {
    return 'remote_action_transport_timeout';
  }
  if (error?.name === 'AbortError') return 'remote_action_aborted';
  return fallback;
}

export function createCuaService({
  platform = process.platform,
  localDriver: injectedDriver = null,
  env = process.env,
  dataDir: initialDataDir = null,
  fastTargetsCacheTtlMs = DEFAULT_FAST_TARGETS_CACHE_TTL_MS,
  staleTargetsCacheTtlMs = DEFAULT_STALE_TARGETS_CACHE_TTL_MS,
  streamMetaHeartbeatMs = DEFAULT_STREAM_META_HEARTBEAT_MS,
  spawnProcess = null,
  legacyDriverFactory = null,
  rustBridgeFactory = null,
  remoteActTimeoutMs = null,
  remoteActLeaseTtlMs = null,
} = {}) {
  const fastCacheTtlMs = Number.isFinite(fastTargetsCacheTtlMs) && fastTargetsCacheTtlMs >= 0
    ? fastTargetsCacheTtlMs
    : DEFAULT_FAST_TARGETS_CACHE_TTL_MS;
  const staleCacheTtlMs = Number.isFinite(staleTargetsCacheTtlMs) && staleTargetsCacheTtlMs >= fastCacheTtlMs
    ? staleTargetsCacheTtlMs
    : Math.max(fastCacheTtlMs, DEFAULT_STALE_TARGETS_CACHE_TTL_MS);
  const streamHeartbeatMs = Number.isFinite(streamMetaHeartbeatMs) && streamMetaHeartbeatMs >= 0
    ? streamMetaHeartbeatMs
    : DEFAULT_STREAM_META_HEARTBEAT_MS;
  const injectedRemoteActTimeoutMs = Number.isFinite(remoteActTimeoutMs) && remoteActTimeoutMs > 0
    ? remoteActTimeoutMs
    : null;
  const injectedRemoteActLeaseTtlMs = Number.isFinite(remoteActLeaseTtlMs) && remoteActLeaseTtlMs > 0
    ? remoteActLeaseTtlMs
    : null;

  let driver = injectedDriver || null;
  let activeDriverSelection = injectedDriver
    ? { kind: 'legacy', mode: 'auto', key: 'legacy', binaryPath: '' }
    : null;
  let activeDriverKind = injectedDriver ? 'legacy' : null;
  let switchInFlight = null;
  let activeDataDir = initialDataDir;
  let rawActiveSettings = {};
  let activeSettings = normalizeCuaSettings({});
  let selectedTargetId = null;
  let selectionLoadedFromDisk = false;

  const pinnedWindows = new Map();
  const targetLedger = new Map();
  const liveStreamSubscribers = new Set();
  const localLedgerKeys = new Set();
  const driverCoexistState = new WeakMap();
  let knownPrimaryMonitorId = null;
  let remoteLeaseSeq = 0;
  const remoteLeaseReleaseTimers = new Set();
  let localTakeoverEpoch = 0;
  let localCleanupConfirmed = true;
  let localCleanupRunSeq = 0;
  let localCleanupInFlight = 0;
  let localTakeoverAbortController = new AbortController();

  let fastSummaryCache = { at: 0, gen: 0, value: null };
  let targetRefreshFlight = null;

  function emptyTargetsSnapshot(context = null) {
    return {
      selectedTargetId: selectedTargetId || 'local:primary',
      primaryMonitorId: 'local:monitor-0',
      virtualScreen: { x: 0, y: 0, width: 0, height: 0 },
      cursor: { x: 0, y: 0 },
      targets: [],
      providers: [],
      rejectedLeases: [],
      busDir: resolveCuaProviderBusDir({ env, context, dataDir: activeDataDir }),
    };
  }

  function overlayLiveLedger(snapshot) {
    if (!snapshot) return snapshot;
    const primaryId = snapshot.primaryMonitorId || 'local:monitor-0';
    const nextTargets = snapshot.targets.map((t) => {
      const ledger = targetLedger.get(canonicalLedgerKey(t.id, primaryId));
      if (!ledger) return t;
      return {
        ...t,
        takeoverActive: ledger.takeoverActive,
        controlledBy: ledger.controlledBy,
        takeoverReason: ledger.takeoverReason,
      };
    });
    const activeSel = selectedTargetId && nextTargets.some((t) => t.id === selectedTargetId)
      ? selectedTargetId
      : snapshot.selectedTargetId;
    return {
      ...snapshot,
      selectedTargetId: activeSel,
      targets: nextTargets,
    };
  }

  function raceTimeout(promise, ms, message) {
    let timer;
    const deadline = new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(message)), ms);
      timer.unref?.();
    });
    return Promise.race([promise, deadline]).finally(() => clearTimeout(timer));
  }

  function triggerBackgroundTargetRefresh(context = null) {
    if (!targetRefreshFlight) {
      targetRefreshFlight = collectAllTargets({
        context,
        fast: false,
        providerTimeoutMs: FAST_PROVIDER_TARGETS_TIMEOUT_MS,
      })
        .then((inv) => {
          broadcastStreamEvent({
            type: 'targetsUpdated',
            selectedTargetId: inv.selectedTargetId,
            targets: inv.targets.map(stripInternalTargetFields),
          });
          return inv;
        })
        .finally(() => {
          targetRefreshFlight = null;
        });
      targetRefreshFlight.catch(() => {});
    }
    return targetRefreshFlight;
  }

  async function peekTargets({ context = null, maxAgeMs = 15_000, waitBudgetMs = 200 } = {}) {
    await ensureSelectionLoaded(context);
    const hasCached = fastSummaryCache.value !== null;
    if (hasCached && Date.now() - fastSummaryCache.at < maxAgeMs) {
      return overlayLiveLedger(fastSummaryCache.value);
    }
    const flight = triggerBackgroundTargetRefresh(context);
    if (hasCached || waitBudgetMs <= 0) {
      return hasCached ? overlayLiveLedger(fastSummaryCache.value) : emptyTargetsSnapshot(context);
    }
    try {
      const fresh = await raceTimeout(flight, waitBudgetMs, 'cua peekTargets wait budget elapsed');
      return overlayLiveLedger(fresh);
    } catch {
      return fastSummaryCache.value ? overlayLiveLedger(fastSummaryCache.value) : emptyTargetsSnapshot(context);
    }
  }

  function resolveDriverSelection(settings = activeSettings, modeOverride = null) {
    const backend = modeOverride || settings?.localDriverBackend || 'auto';
    if (backend === 'rust-bridge') {
      const binaryPath = resolveRustBridgeBinaryPath({
        binaryPath: settings?.bridgeBinaryPath || '',
        env,
        hostPlatform: platform,
      });
      return {
        kind: 'rust-bridge',
        mode: backend,
        key: `rust-bridge:${binaryPath}`,
        binaryPath,
      };
    }
    if (backend === 'legacy') {
      return { kind: 'legacy', mode: backend, key: 'legacy', binaryPath: '' };
    }
    const configured = resolveConfiguredRustBridgeBinary({
      binaryPath: settings?.bridgeBinaryPath || '',
      env,
    });
    if (configured) {
      return { kind: 'rust-bridge', mode: 'auto', key: `rust-bridge:${configured}`, binaryPath: configured };
    }
    return { kind: 'legacy', mode: 'auto', key: 'legacy', binaryPath: '' };
  }

  function instantiateLocalDriver(selection) {
    if (selection.kind === 'rust-bridge') {
      if (!selection.binaryPath) {
        throw new Error('cua-kiki-bridge binary not found. Set bridgeBinaryPath or RUSTCUA_KIKI_BRIDGE_BIN, or build the cua-kiki-bridge crate.');
      }
      if (typeof rustBridgeFactory === 'function') {
        const created = rustBridgeFactory({
          binaryPath: selection.binaryPath,
          mode: selection.mode,
          env,
          platform,
        });
        if (!created || typeof created !== 'object') {
          throw new Error('rustBridgeFactory did not return a local driver instance');
        }
        return created;
      }
      return createRustBridge({
        binaryPath: selection.binaryPath,
        env,
        hostPlatform: platform,
        ...(spawnProcess ? { spawnProcess } : {}),
      });
    }
    if (typeof legacyDriverFactory === 'function') {
      const created = legacyDriverFactory({ platform, mode: selection.mode });
      if (!created || typeof created !== 'object') {
        throw new Error('legacyDriverFactory did not return a local driver instance');
      }
      return created;
    }
    if (injectedDriver) return injectedDriver;
    return platform === 'win32'
      ? createWin32Bridge()
      : createUnixDriver({ platform });
  }

  function getDriver() {
    if (!driver) {
      const selection = resolveDriverSelection(activeSettings);
      driver = instantiateLocalDriver(selection);
      activeDriverSelection = selection;
      activeDriverKind = selection.kind;
    }
    return driver;
  }

  async function doSwitchLocalDriver(selection, { reason = 'driver_switch' } = {}) {
    const previousSelection = activeDriverSelection;
    const previousDriver = driver;
    const previousKind = activeDriverKind;
    const warnings = [];

    if (previousDriver && previousSelection
      && previousSelection.key === selection.key
      && previousSelection.kind === selection.kind) {
      return {
        ok: true,
        switched: false,
        mode: selection.mode,
        driverBackend: selection.kind,
        previousBackend: previousKind,
        warnings,
      };
    }
    if (selection.kind === 'rust-bridge' && !selection.binaryPath) {
      const missingBinaryErr = new Error('cua-kiki-bridge binary not found. Set bridgeBinaryPath or RUSTCUA_KIKI_BRIDGE_BIN, or build the cua-kiki-bridge crate.');
      missingBinaryErr.code = 'local_driver_switch_failed';
      throw missingBinaryErr;
    }

    bumpLocalTakeoverEpoch(reason || 'driver_switch');
    if (previousDriver) {
      const stopStages = [
        ['stop', () => (typeof previousDriver.stop === 'function' ? previousDriver.stop({ reason }) : undefined)],
        ['releaseAllInputs', () => (typeof previousDriver.releaseAllInputs === 'function' ? previousDriver.releaseAllInputs() : undefined)],
        ['dispose', () => (typeof previousDriver.dispose === 'function' ? previousDriver.dispose() : undefined)],
      ];
      for (const [stage, invoke] of stopStages) {
        try {
          const outcome = await invoke();
          if (outcome === false || (outcome && typeof outcome === 'object' && outcome.ok === false)) {
            const outcomeErr = new Error((outcome && typeof outcome === 'object' && (outcome.error || outcome.message)) || `Old driver ${stage} returned ok:false`);
            if (outcome && typeof outcome === 'object' && outcome.code) outcomeErr.code = outcome.code;
            throw outcomeErr;
          }
        } catch (err) {
          localCleanupConfirmed = false;
          const stageError = {
            stage,
            message: err?.message || String(err),
            ...(err?.code ? { code: err.code } : {}),
          };
          const switchErr = new Error(`Failed to switch local CUA driver to "${selection.kind}": old driver ${stage} failed: ${stageError.message}`);
          switchErr.code = 'local_driver_switch_failed';
          switchErr.stage = stage;
          switchErr.errors = [stageError];
          switchErr.unsettledOldWriter = true;
          switchErr.cause = err;
          throw switchErr;
        }
      }
      localCleanupConfirmed = true;
    }
    driver = null;
    activeDriverSelection = null;
    activeDriverKind = null;

    let nextDriver = null;
    try {
      nextDriver = instantiateLocalDriver(selection);
      if (typeof nextDriver.warmup === 'function') {
        await nextDriver.warmup();
      }
      driver = nextDriver;
      activeDriverSelection = selection;
      activeDriverKind = selection.kind;
      fastSummaryCache.at = 0;
      return {
        ok: true,
        switched: true,
        mode: selection.mode,
        driverBackend: selection.kind,
        previousBackend: previousKind,
        warnings,
      };
    } catch (err) {
      if (nextDriver) {
        if (typeof nextDriver.releaseAllInputs === 'function') {
          try { await nextDriver.releaseAllInputs(); }
          catch (cleanupErr) {
            localCleanupConfirmed = false;
            warnings.push({ stage: 'new.releaseAllInputs', message: cleanupErr?.message || String(cleanupErr) });
          }
        }
        if (typeof nextDriver.dispose === 'function') {
          try { await nextDriver.dispose(); }
          catch (cleanupErr) {
            localCleanupConfirmed = false;
            warnings.push({ stage: 'new.dispose', message: cleanupErr?.message || String(cleanupErr) });
          }
        }
      }
      let restoreError = null;
      if (previousSelection) {
        try {
          const restored = instantiateLocalDriver(previousSelection);
          if (typeof restored.warmup === 'function') {
            await restored.warmup();
          }
          driver = restored;
          activeDriverSelection = previousSelection;
          activeDriverKind = previousSelection.kind;
        } catch (restoreErr) {
          restoreError = restoreErr;
          driver = null;
          activeDriverSelection = null;
          activeDriverKind = null;
        }
      }
      const switchErr = new Error(`Failed to switch local CUA driver to "${selection.kind}": ${err?.message || String(err)}${restoreError ? `; rollback failed: ${restoreError?.message || String(restoreError)}` : (previousSelection ? `; restored "${previousSelection.kind}"` : '')}`);
      switchErr.code = 'local_driver_switch_failed';
      switchErr.cause = err;
      if (restoreError) switchErr.restoreError = restoreError;
      switchErr.warnings = warnings;
      throw switchErr;
    }
  }

  async function switchLocalDriverInternal(selection, options = {}) {
    while (switchInFlight) {
      try {
        await switchInFlight;
      } catch {
        // The failing caller receives its own rejection; queued switches proceed afterwards.
      }
    }
    const flight = doSwitchLocalDriver(selection, options);
    switchInFlight = flight;
    try {
      return await flight;
    } finally {
      if (switchInFlight === flight) switchInFlight = null;
    }
  }

  function isRustBridgeDriver(drv = driver) {
    if (drv?.backend === 'rust-bridge' || activeDriverKind === 'rust-bridge') return true;
    if (typeof drv?.getReadyInfo === 'function') {
      try {
        const caps = drv.getReadyInfo()?.capabilities;
        if (Array.isArray(caps) && (caps.includes('windows_list') || caps.includes('windows_focus'))) return true;
      } catch (readyInfoError) {
        void readyInfoError;
      }
    }
    return false;
  }

  function driverSupportsExecuteBatch(drv = driver) {
    if (!drv || typeof drv.executeBatch !== 'function') return false;
    if (isRustBridgeDriver(drv) && typeof drv.getReadyInfo === 'function') {
      let readyInfo = null;
      try {
        readyInfo = drv.getReadyInfo();
      } catch (readyInfoError) {
        void readyInfoError;
        return false;
      }
      if (Array.isArray(readyInfo?.capabilities)) {
        return readyInfo.capabilities.includes('executeBatch');
      }
    }
    return true;
  }

  function getDriverCapabilities(drv = getDriver()) {
    let readyInfo = null;
    if (typeof drv?.getReadyInfo === 'function') {
      try {
        readyInfo = drv.getReadyInfo();
      } catch (err) {
        readyInfo = null;
        void err;
      }
    }
    if (Array.isArray(readyInfo?.capabilities)) {
      return readyInfo.capabilities.slice();
    }
    if (isRustBridgeDriver(drv)) {
      return [...RUST_BRIDGE_DEFAULT_CAPABILITIES];
    }
    return [...LEGACY_DEFAULT_CAPABILITIES];
  }

  function noteLocalLedgerKey(key) {
    if (typeof key === 'string' && key && (key.startsWith('local:') || key === knownPrimaryMonitorId)) {
      localLedgerKeys.add(key);
    }
  }

  function getActiveLocalTakeoverLedger() {
    const primaryKey = knownPrimaryMonitorId || 'local:monitor-0';
    for (const key of localLedgerKeys) {
      if (key.startsWith('local:') || key === primaryKey) {
        const entry = targetLedger.get(key);
        if (entry?.takeoverActive) return entry;
      }
    }
    for (const [key, entry] of targetLedger) {
      if (entry?.takeoverActive && (key.startsWith('local:') || key === primaryKey)) {
        return entry;
      }
    }
    return null;
  }

  function isAnyLocalTakeoverActive() {
    return Boolean(getActiveLocalTakeoverLedger());
  }

  function bumpLocalTakeoverEpoch(reason = 'local_takeover') {
    localTakeoverEpoch += 1;
    const previousController = localTakeoverAbortController;
    localTakeoverAbortController = new AbortController();
    try {
      previousController.abort(Object.assign(new Error(`Local takeover epoch advanced: ${reason}`), {
        name: 'AbortError',
        code: 'batch_superseded_by_takeover',
      }));
    } catch (abortError) {
      void abortError;
    }
    return localTakeoverEpoch;
  }

  function localLedgerEntriesForLock(targetId = null, preferredLedger = null) {
    const primaryKey = knownPrimaryMonitorId || 'local:monitor-0';
    const keys = new Set(['local:primary', primaryKey]);
    if (typeof targetId === 'string' && targetId.startsWith('local:')) {
      keys.add(canonicalLedgerKey(targetId, primaryKey));
    }
    for (const key of localLedgerKeys) {
      if (typeof key === 'string' && (key.startsWith('local:') || key === primaryKey)) keys.add(key);
    }
    for (const key of targetLedger.keys()) {
      if (typeof key === 'string' && (key.startsWith('local:') || key === primaryKey)) keys.add(key);
    }
    const entries = [];
    for (const key of keys) {
      noteLocalLedgerKey(key);
      entries.push(getLedgerEntry(key));
    }
    if (preferredLedger && !entries.includes(preferredLedger)) entries.push(preferredLedger);
    return entries;
  }

  function markLocalTakeoverLocked({ reason = 'Core session stopped', targetId = null, ledger = null } = {}) {
    const lockAtMs = Date.now();
    const entries = localLedgerEntriesForLock(targetId, ledger);
    const newlyLocked = !entries.some((entry) => entry.takeoverActive);
    for (const entry of entries) {
      entry.takeoverReason = entry.takeoverReason || reason;
      entry.takeoverActive = true;
      entry.controlledBy = 'human';
      entry.takeoverUpdatedAtMs = lockAtMs;
    }
    if (newlyLocked) {
      bumpLocalTakeoverEpoch(reason);
      fastSummaryCache.at = 0;
      broadcastStreamEvent({
        type: 'takeover',
        targetId: targetId || 'local:primary',
        takeoverActive: true,
        controlledBy: 'human',
        reason: entries.find((entry) => entry.takeoverReason)?.takeoverReason || reason,
      });
    }
    return entries;
  }

  function localTakeoverSupersededResult(targetId, executed, results) {
    return {
      isError: true,
      output: JSON.stringify({
        ok: false,
        code: 'batch_superseded_by_takeover',
        targetId,
        executed,
        results,
        message: 'Action batch was superseded by a takeover/stop and cannot resume after handback.',
      }, null, 2),
    };
  }

  function localCleanupUnconfirmedResult(targetId, ledger) {
    return {
      ok: false,
      code: 'takeover_cleanup_unconfirmed',
      message: 'Cannot dispatch human panel input while previous stop/cleanup is unconfirmed.',
      localLocked: true,
      cleanupConfirmed: false,
      targetId,
      takeoverActive: Boolean(ledger?.takeoverActive),
      controlledBy: ledger?.controlledBy || 'agent',
    };
  }

  function localCleanupUnconfirmedActResult(targetId) {
    return {
      isError: true,
      output: JSON.stringify({
        ok: false,
        code: 'takeover_cleanup_unconfirmed',
        targetId,
        localLocked: true,
        cleanupConfirmed: false,
        takeoverActive: true,
        controlledBy: 'human',
        executed: 0,
        results: [],
        message: `Action blocked on local target "${targetId}": previous stop/input-release cleanup is unconfirmed.`,
      }, null, 2),
    };
  }

  function coexistencePolicyFromSettings(settings) {
    return {
      operationMode: settings.operationMode,
      autoYield: settings.autoYield,
      takeoverThresholdPx: settings.effectiveTakeoverThresholdPx,
    };
  }

  function sameCoexistencePolicy(a, b) {
    return Boolean(a && b)
      && a.operationMode === b.operationMode
      && a.autoYield === b.autoYield
      && a.takeoverThresholdPx === b.takeoverThresholdPx;
  }

  async function syncCoexistenceToDriver(drv, rawSettings, { signal = null } = {}) {
    if (!drv || typeof drv !== 'object') return { applied: false };
    const settings = normalizeCuaSettings(rawSettings);
    const policy = coexistencePolicyFromSettings(settings);
    const hasSyncMethod = typeof drv.setCoexistence === 'function';
    const readyNow = typeof drv.isReady === 'function' ? Boolean(drv.isReady()) : true;
    let state = driverCoexistState.get(drv);
    if (!state) {
      state = {
        lastApplied: null,
        observedReady: readyNow,
        disconnected: false,
        chain: Promise.resolve(),
      };
      driverCoexistState.set(drv, state);
    } else {
      if (state.observedReady === true && readyNow === false) {
        state.disconnected = true;
      }
    }
    const firstSync = state.lastApplied === null;
    const policyChanged = !firstSync && !sameCoexistencePolicy(state.lastApplied, policy);
    const reconnected = state.disconnected === true && readyNow === true;
    state.observedReady = readyNow;
    if (!hasSyncMethod) {
      return { applied: false };
    }
    if (!firstSync && !policyChanged && !reconnected) {
      return state.chain.then(() => ({ applied: false }));
    }
    const task = state.chain.catch(() => undefined).then(async () => {
      const res = await drv.setCoexistence(policy, { signal: signal ?? undefined });
      if (res && typeof res === 'object' && res.ok === false) {
        const syncErr = new Error(res.message || res.error || 'Driver rejected coexistence policy.');
        syncErr.code = res.code || 'coexistence_sync_failed';
        syncErr.result = res;
        throw syncErr;
      }
      state.lastApplied = { ...policy };
      state.disconnected = false;
      return { applied: true, result: res };
    });
    state.chain = task;
    return task;
  }

  async function stopLocalWriterForTakeover(drv, { reason, targetId, signal = null } = {}) {
    const runId = ++localCleanupRunSeq;
    localCleanupInFlight += 1;
    localCleanupConfirmed = false;
    bumpLocalTakeoverEpoch(reason || 'human_takeover');
    let stopOk = true;
    let stopError = null;
    let cleanupOk = true;
    let cleanupError = null;
    try {
      if (typeof drv?.stop === 'function') {
        try {
          const stopRes = await drv.stop({ reason: reason || 'human_takeover', targetId: targetId || null });
          if (stopRes === false || (stopRes && typeof stopRes === 'object' && stopRes.ok === false)) {
            stopOk = false;
            stopError = (stopRes && typeof stopRes === 'object' && (stopRes.error || stopRes.message))
              || (stopRes && typeof stopRes === 'object' && stopRes.code ? `stop failed (${stopRes.code})` : 'stop returned ok:false');
          }
        } catch (err) {
          stopOk = false;
          stopError = err?.message || String(err);
        }
      }
      if (typeof drv?.releaseAllInputs !== 'function') {
        cleanupOk = false;
        cleanupError = 'releaseAllInputs is unavailable on the local driver';
      } else {
        try {
          const cleanupRes = signal
            ? await drv.releaseAllInputs({ signal })
            : await drv.releaseAllInputs();
          if (cleanupRes === false || (cleanupRes && typeof cleanupRes === 'object' && cleanupRes.ok === false)) {
            cleanupOk = false;
            cleanupError = (cleanupRes && typeof cleanupRes === 'object' && (cleanupRes.error || cleanupRes.message))
              || (cleanupRes && typeof cleanupRes === 'object' && cleanupRes.code ? `releaseAllInputs failed (${cleanupRes.code})` : 'releaseAllInputs returned ok:false');
          }
        } catch (err) {
          cleanupOk = false;
          cleanupError = err?.message || String(err);
        }
      }
      return { stopOk, stopError, cleanupOk, cleanupError };
    } finally {
      if (runId === localCleanupRunSeq && stopOk && cleanupOk) {
        localCleanupConfirmed = true;
      }
      localCleanupInFlight = Math.max(0, localCleanupInFlight - 1);
    }
  }

  async function ensureLocalDriverForSettings(rawSettings) {
    const settings = normalizeCuaSettings(rawSettings);
    const selection = resolveDriverSelection(settings);
    if (!driver) {
      driver = instantiateLocalDriver(selection);
      activeDriverSelection = selection;
      activeDriverKind = selection.kind;
      await syncCoexistenceToDriver(driver, settings);
      return driver;
    }
    if (activeDriverSelection
      && activeDriverSelection.key === selection.key
      && activeDriverSelection.kind === selection.kind) {
      await syncCoexistenceToDriver(driver, settings);
      return driver;
    }
    await switchLocalDriverInternal(selection, { reason: selection.mode === 'auto' ? 'auto_bind' : 'settings_changed' });
    await syncCoexistenceToDriver(driver, settings);
    return driver;
  }

  async function switchLocalDriver(mode, options = {}) {
    if (!LOCAL_DRIVER_BACKENDS.includes(mode)) {
      throw new Error(`Unsupported localDriverBackend "${String(mode)}". Expected one of: ${LOCAL_DRIVER_BACKENDS.join(', ')}`);
    }
    const baseSettings = normalizeCuaSettings(options?.settings ?? activeSettings);
    const nextSettings = { ...baseSettings, localDriverBackend: mode };
    const selection = resolveDriverSelection(nextSettings);
    const result = await switchLocalDriverInternal(selection, {
      reason: options?.reason || `manual_switch:${mode}`,
    });
    activeSettings = nextSettings;
    if (driver) {
      await syncCoexistenceToDriver(driver, nextSettings, { signal: options?.signal });
    }
    return result;
  }

  function getDriverBackend() {
    if (activeDriverKind) return activeDriverKind;
    return resolveDriverSelection(activeSettings).kind;
  }

  function buildRemoteActOptions({ target, requestBody, fromHumanPanel = false, signal = undefined, settings, ledger }) {
    const drv = getDriver();
    const budgetOptions = {};
    if (injectedRemoteActTimeoutMs !== null) budgetOptions.timeoutMs = injectedRemoteActTimeoutMs;
    if (injectedRemoteActLeaseTtlMs !== null) budgetOptions.leaseTtlMs = injectedRemoteActLeaseTtlMs;
    const remoteActBudget = computeRemoteActTimeoutBudgetMs(requestBody, budgetOptions);
    const effectiveLeaseTtlMs = remoteActBudget.leaseTtlMs;
    const baseOptions = { signal, fromHumanPanel: Boolean(fromHumanPanel) };
    if (injectedRemoteActTimeoutMs !== null) baseOptions.timeoutMs = injectedRemoteActTimeoutMs;
    if (injectedRemoteActLeaseTtlMs !== null) baseOptions.leaseTtlMs = injectedRemoteActLeaseTtlMs;
    const domainTargetId = requestBody?.targetId ?? target?.id ?? null;
    const clientId = `${fromHumanPanel ? 'kiki-panel' : 'kiki-agent'}:${++remoteLeaseSeq}`;
    const extractLeaseId = (token) => {
      if (!token || typeof token !== 'object') return null;
      const id = token.lease_id ?? token.leaseId ?? null;
      return id === null || id === undefined ? null : id;
    };
    const buildReleasePayload = (leaseId) => ({
      leaseId,
      lease_id: leaseId,
      clientId,
      client_id: clientId,
      targetId: domainTargetId,
      target_id: domainTargetId,
    });
    const releaseLease = async (leaseId, releasePayload = buildReleasePayload(leaseId)) => {
      try {
        await drv.releaseRemoteLease(releasePayload);
      } catch (err) {
        ledger.lastRemoteLeaseError = err?.message || String(err);
      }
    };
    let authorizedLeaseId = null;
    let leaseAcquiredAtMs = null;
    let leaseDeadlineMs = null;
    return {
      ...baseOptions,
      authorizeRemoteAction: async (authorityContext = {}) => {
        const provider = authorityContext.provider || {};
        if (typeof drv?.acquireRemoteLease !== 'function' || typeof drv?.releaseRemoteLease !== 'function') {
          return {
            ok: false,
            code: 'remote_lease_unsupported',
            message: 'Local driver does not support remote execution leases; remote action was denied before forwarding.',
          };
        }
        let authorization;
        try {
          authorization = await drv.acquireRemoteLease({
            action: authorityContext.action || 'act',
            method: authorityContext.method || 'POST',
            route: authorityContext.route || '/v1/act',
            providerId: provider.providerId || target?._provider?.providerId || null,
            targetId: domainTargetId,
            target_id: domainTargetId,
            clientId,
            client_id: clientId,
            fromHumanPanel: Boolean(fromHumanPanel),
            operationMode: settings.operationMode,
            autoYield: settings.autoYield,
            takeoverThresholdPx: settings.effectiveTakeoverThresholdPx,
            actionCount: Array.isArray(requestBody?.actions) ? requestBody.actions.length : 0,
            coordinateMode: requestBody?.coordinateMode || null,
            overrideHumanTakeover: Boolean(requestBody?.overrideHumanTakeover),
            ttlMs: effectiveLeaseTtlMs,
            ttl_ms: effectiveLeaseTtlMs,
          }, { signal });
        } catch (err) {
          return {
            ok: false,
            code: err?.code || 'remote_lease_denied',
            message: err?.message || 'Remote execution lease acquisition failed before forwarding.',
          };
        }
        leaseAcquiredAtMs = Date.now();
        leaseDeadlineMs = leaseAcquiredAtMs + effectiveLeaseTtlMs;
        const authToken = authorization && typeof authorization === 'object'
          ? (authorization.lease && typeof authorization.lease === 'object' ? authorization.lease : authorization)
          : null;
        const leaseId = extractLeaseId(authToken);
        if (authorization && typeof authorization === 'object'
          && (authorization.allowed === false || authorization.ok === false)) {
          if (leaseId !== null) {
            await releaseLease(leaseId);
          }
          return authorization;
        }
        authorizedLeaseId = leaseId;
        return authorization;
      },
      onRemoteActionSettled: async (settlement = {}) => {
        const settledLeaseId = authorizedLeaseId;
        authorizedLeaseId = null;
        if (settledLeaseId === null) return;
        if (settlement?.releaseSafe === false) {
          ledger.lastRemoteLeasePending = true;
          ledger.lastRemoteLeasePendingReason = settlement.reason || 'transport_timeout_pending';
          const remainingMs = leaseDeadlineMs !== null
            ? Math.max(0, leaseDeadlineMs - Date.now())
            : Math.max(0, effectiveLeaseTtlMs);
          const releasePayload = buildReleasePayload(settledLeaseId);
          const pendingEntry = {
            leaseId: settledLeaseId,
            timer: null,
            releasePromise: null,
            release: null,
          };
          pendingEntry.release = () => {
            if (pendingEntry.releasePromise) return pendingEntry.releasePromise;
            if (pendingEntry.timer) {
              clearTimeout(pendingEntry.timer);
              pendingEntry.timer = null;
            }
            remoteLeaseReleaseTimers.delete(pendingEntry);
            pendingEntry.releasePromise = (async () => {
              await releaseLease(settledLeaseId, releasePayload);
              ledger.lastRemoteLeasePending = false;
              ledger.lastRemoteLeasePendingReason = null;
            })();
            return pendingEntry.releasePromise;
          };
          pendingEntry.timer = setTimeout(() => {
            void pendingEntry.release();
          }, remainingMs);
          pendingEntry.timer.unref?.();
          remoteLeaseReleaseTimers.add(pendingEntry);
          return;
        }
        await releaseLease(settledLeaseId);
      },
    };
  }

  function resolveStateDir(context = null) {
    if (activeDataDir) return path.resolve(activeDataDir);
    const home = context?.kikiHome || env?.KIKI_HOME || env?.KIMI_CODE_HOME;
    if (home) return path.join(path.resolve(home), 'plugins', 'data', 'kiki-cua');
    return path.join(os.homedir(), '.kiki', 'plugins', 'data', 'kiki-cua');
  }

  async function ensureSelectionLoaded(context = null) {
    if (selectionLoadedFromDisk || selectedTargetId) return;
    selectionLoadedFromDisk = true;
    try {
      const stateFile = path.join(resolveStateDir(context), 'selected-target.json');
      const parsed = JSON.parse(await readFile(stateFile, 'utf8'));
      if (typeof parsed?.selectedTargetId === 'string' && parsed.selectedTargetId.trim()) {
        selectedTargetId = parsed.selectedTargetId.trim();
      }
    } catch {}
  }

  async function persistSelectedTarget(targetId, context = null) {
    selectedTargetId = targetId;
    selectionLoadedFromDisk = true;
    try {
      const dir = resolveStateDir(context);
      await mkdir(dir, { recursive: true });
      await writeFile(
        path.join(dir, 'selected-target.json'),
        JSON.stringify({ selectedTargetId: targetId, updatedAtMs: Date.now() }, null, 2) + '\n',
        'utf8',
      );
    } catch {}
  }

  function canonicalLedgerKey(targetId, primaryMonitorId = 'local:monitor-0') {
    if (!targetId || targetId === 'local:primary') return primaryMonitorId;
    return targetId;
  }

  function getLedgerEntry(key) {
    let entry = targetLedger.get(key);
    if (!entry) {
      entry = {
        key,
        takeoverActive: false,
        controlledBy: 'agent',
        takeoverReason: null,
        takeoverUpdatedAtMs: 0,
        lastObservation: null,
        lastSyntheticCursor: null,
        lastAction: null,
        lastTakeoverSignalError: null,
        lastRemoteLeaseError: null,
      };
      targetLedger.set(key, entry);
    }
    return entry;
  }

  function broadcastStreamEvent(eventPayload) {
    for (const sub of liveStreamSubscribers) {
      try {
        sub.sendMeta(eventPayload);
      } catch {}
    }
  }

  function liveWindowMetaFromWindow(win, fallbackHwnd = '') {
    const hwndValue = win?.hwnd ?? win?.windowId ?? fallbackHwnd;
    const hwnd = hwndValue === undefined || hwndValue === null ? '' : String(hwndValue);
    return {
      hwnd,
      title: win?.title || hwnd,
      bounds: hasValidBounds(win?.bounds) ? { ...win.bounds } : null,
      scaleFactor: win?.scaleFactor || 1,
      dpi: win?.dpi || 96,
    };
  }

  function buildLocalWindowTarget(winTargetId, winMeta, driverCapabilities, rustBridgeDriver) {
    const ledger = getLedgerEntry(winTargetId);
    noteLocalLedgerKey(winTargetId);
    const boundsValid = hasValidBounds(winMeta?.bounds);
    return {
      id: winTargetId,
      providerId: 'local',
      kind: 'local-window',
      hwnd: winMeta?.hwnd,
      label: `Window: ${winMeta?.title || winMeta?.hwnd}`,
      platform,
      online: true,
      takeoverActive: ledger.takeoverActive,
      controlledBy: ledger.controlledBy,
      takeoverReason: ledger.takeoverReason,
      bounds: boundsValid ? { ...winMeta.bounds } : null,
      dimensions: boundsValid
        ? {
            width: winMeta.bounds.width,
            height: winMeta.bounds.height,
            scaleFactor: winMeta.scaleFactor || 1,
            dpi: winMeta.dpi || 96,
          }
        : null,
      capabilities: filterWindowCapabilities(driverCapabilities, {
        rustBridge: rustBridgeDriver,
        bounds: boundsValid ? winMeta.bounds : null,
      }),
    };
  }

  async function collectAllTargets({ context = null, signal = null, fast = false, providerTimeoutMs = null } = {}) {
    await ensureSelectionLoaded(context);
    const drv = await ensureLocalDriverForSettings(normalizeCuaSettings(context?.settings ?? activeSettings));
    const pendingWindowSelection = typeof selectedTargetId === 'string' && selectedTargetId.startsWith('local:window:');
    let liveWindowsByHwnd = null;
    let liveWindowEnumerationFailed = false;
    if (pinnedWindows.size > 0 || pendingWindowSelection) {
      if (typeof drv.listWindows !== 'function') {
        liveWindowEnumerationFailed = true;
        fastSummaryCache.at = 0;
      } else {
        liveWindowsByHwnd = new Map();
        try {
          const liveWindowRes = await drv.listWindows('', { signal });
          for (const win of (Array.isArray(liveWindowRes?.windows) ? liveWindowRes.windows : [])) {
            const hwnd = win?.hwnd ?? win?.windowId;
            if (hwnd === undefined || hwnd === null) continue;
            liveWindowsByHwnd.set(String(hwnd).toLowerCase(), win);
          }
        } catch (liveWindowError) {
          liveWindowEnumerationFailed = true;
          liveWindowsByHwnd = null;
          fastSummaryCache.at = 0;
          void liveWindowError;
        }
        if (!liveWindowEnumerationFailed) {
          let pinnedChanged = false;
          for (const [winTargetId, winMeta] of [...pinnedWindows.entries()]) {
            const hwnd = winMeta?.hwnd ?? winTargetId.slice('local:window:'.length);
            const matched = liveWindowsByHwnd.get(String(hwnd).toLowerCase());
            if (!matched) {
              pinnedWindows.delete(winTargetId);
              pinnedChanged = true;
              continue;
            }
            const nextMeta = liveWindowMetaFromWindow(matched, hwnd);
            const previousBounds = hasValidBounds(winMeta?.bounds) ? winMeta.bounds : null;
            const nextBounds = hasValidBounds(nextMeta.bounds) ? nextMeta.bounds : null;
            const sameMeta = String(winMeta?.hwnd ?? '') === String(nextMeta.hwnd)
              && String(winMeta?.title || '') === String(nextMeta.title || '')
              && JSON.stringify(previousBounds) === JSON.stringify(nextBounds)
              && Number(winMeta?.scaleFactor || 1) === Number(nextMeta.scaleFactor || 1)
              && Number(winMeta?.dpi || 96) === Number(nextMeta.dpi || 96);
            if (!sameMeta) {
              pinnedWindows.set(winTargetId, nextMeta);
              const ledger = getLedgerEntry(winTargetId);
              ledger.lastObservation = null;
              ledger.lastSyntheticCursor = null;
              pinnedChanged = true;
            }
          }
          if (pinnedChanged) fastSummaryCache.at = 0;
        }
      }
    }
    if (pendingWindowSelection && !pinnedWindows.has(selectedTargetId)) {
      fastSummaryCache.at = 0;
    }
    if (fast && fastSummaryCache.value) {
      const ageMs = Date.now() - fastSummaryCache.at;
      if (ageMs < fastCacheTtlMs) {
        return overlayLiveLedger(fastSummaryCache.value);
      }
      if (ageMs < staleCacheTtlMs) {
        triggerBackgroundTargetRefresh(context);
        return overlayLiveLedger(fastSummaryCache.value);
      }
    }

    const monitorData = await drv.listMonitors({ signal });
    const monitors = Array.isArray(monitorData?.monitors) ? monitorData.monitors : [];
    const primaryMon = monitors.find((m) => m.primary) || monitors[0] || {
      id: 'local:monitor-0',
      index: 0,
      deviceName: 'Primary',
      primary: true,
      bounds: { x: 0, y: 0, width: 1920, height: 1080 },
      dpiX: 96,
      scaleFactor: 1,
    };
    const primaryId = primaryMon.id || 'local:monitor-0';
    knownPrimaryMonitorId = primaryId;
    noteLocalLedgerKey('local:primary');
    noteLocalLedgerKey(primaryId);
    const driverCapabilities = getDriverCapabilities(drv);
    const rustBridgeDriver = isRustBridgeDriver(drv);

    const localTargets = [];
    const primaryLedger = getLedgerEntry(primaryId);

    localTargets.push({
      id: 'local:primary',
      aliasFor: primaryId,
      monitorId: primaryId,
      providerId: 'local',
      kind: 'local-display',
      label: `Primary Display (${primaryMon.bounds.width}×${primaryMon.bounds.height} @ ${Math.round((primaryMon.scaleFactor || 1) * 100)}%)`,
      platform,
      online: true,
      primary: true,
      takeoverActive: primaryLedger.takeoverActive,
      controlledBy: primaryLedger.controlledBy,
      takeoverReason: primaryLedger.takeoverReason,
      bounds: primaryMon.bounds,
      dimensions: {
        width: primaryMon.bounds.width,
        height: primaryMon.bounds.height,
        scaleFactor: primaryMon.scaleFactor || 1,
        dpi: primaryMon.dpiX || 96,
      },
      capabilities: [...driverCapabilities],
    });

    for (const mon of monitors) {
      const ledger = getLedgerEntry(mon.id);
      noteLocalLedgerKey(mon.id);
      localTargets.push({
        id: mon.id,
        monitorId: mon.id,
        providerId: 'local',
        kind: 'local-display',
        label: `Display ${mon.index}${mon.primary ? ' · Primary' : ''} (${mon.bounds.width}×${mon.bounds.height} @ ${Math.round((mon.scaleFactor || 1) * 100)}%)`,
        platform,
        online: true,
        primary: Boolean(mon.primary),
        takeoverActive: ledger.takeoverActive,
        controlledBy: ledger.controlledBy,
        takeoverReason: ledger.takeoverReason,
        bounds: mon.bounds,
        dimensions: {
          width: mon.bounds.width,
          height: mon.bounds.height,
          scaleFactor: mon.scaleFactor || 1,
          dpi: mon.dpiX || 96,
        },
        capabilities: [...driverCapabilities],
      });
    }

    for (const [winTargetId, winMeta] of pinnedWindows) {
      localTargets.push(buildLocalWindowTarget(winTargetId, winMeta, driverCapabilities, rustBridgeDriver));
    }

    const busDir = resolveCuaProviderBusDir({ env, context, dataDir: activeDataDir });
    const discovery = await discoverCuaProviders({ busDir });
    const effectiveProviderTimeoutMs = Number.isFinite(providerTimeoutMs) && providerTimeoutMs > 0
      ? providerTimeoutMs
      : (fast ? FAST_PROVIDER_TARGETS_TIMEOUT_MS : undefined);
    const remoteTargetBatches = await Promise.all(
      discovery.providers.map(async (provider) => {
        try {
          const items = await fetchProviderTargets(provider, {
            signal,
            ...(effectiveProviderTimeoutMs ? { timeoutMs: effectiveProviderTimeoutMs } : {}),
          });
          return items.map((t) => {
            const ledger = getLedgerEntry(t.id);
            const takeoverActive = Boolean(t.takeoverActive || ledger.takeoverActive);
            if (t.takeoverActive !== undefined) {
              ledger.takeoverActive = Boolean(t.takeoverActive);
              ledger.controlledBy = t.takeoverActive ? 'human' : (t.controlledBy || 'agent');
            }
            return {
              ...t,
              takeoverActive,
              controlledBy: takeoverActive ? 'human' : (t.controlledBy || ledger.controlledBy || 'agent'),
              _provider: provider,
            };
          });
        } catch {
          return [];
        }
      }),
    );

    const remoteTargets = remoteTargetBatches.flat();
    const allTargets = [...localTargets, ...remoteTargets];

    if (!selectedTargetId || !allTargets.some((t) => t.id === selectedTargetId)) {
      let retainedWindowSelection = false;
      if (selectedTargetId && selectedTargetId.startsWith('local:window:')) {
        if (liveWindowEnumerationFailed) {
          retainedWindowSelection = true;
        } else {
          const hwnd = selectedTargetId.slice('local:window:'.length);
          const matched = liveWindowsByHwnd ? liveWindowsByHwnd.get(hwnd.toLowerCase()) : null;
          if (matched) {
            const meta = liveWindowMetaFromWindow(matched, hwnd);
            pinnedWindows.set(selectedTargetId, meta);
            noteLocalLedgerKey(selectedTargetId);
            const windowTarget = buildLocalWindowTarget(selectedTargetId, meta, driverCapabilities, rustBridgeDriver);
            localTargets.push(windowTarget);
            allTargets.push(windowTarget);
            retainedWindowSelection = true;
          } else {
            pinnedWindows.delete(selectedTargetId);
            fastSummaryCache.at = 0;
          }
        }
      }
      if (!retainedWindowSelection) {
        selectedTargetId = 'local:primary';
      }
    }

    const result = {
      selectedTargetId: selectedTargetId || 'local:primary',
      primaryMonitorId: primaryId,
      virtualScreen: monitorData?.virtualScreen || { x: 0, y: 0, width: primaryMon.bounds.width, height: primaryMon.bounds.height },
      cursor: monitorData?.cursor || { x: 0, y: 0 },
      targets: allTargets,
      providers: discovery.providers.map((p) => ({
        providerId: p.providerId,
        displayName: p.displayName,
        endpoint: p.endpoint,
        pid: p.pid,
        updatedAtMs: p.updatedAtMs,
        capabilities: p.capabilities,
      })),
      rejectedLeases: discovery.rejected,
      busDir,
    };

    fastSummaryCache = { at: Date.now(), gen: fastSummaryCache.gen + 1, value: result };
    return result;
  }

  async function resolveActiveTarget(requestedTargetId, { context = null, signal = null, fast = false } = {}) {
    await ensureSelectionLoaded(context);
    const explicitRequestedId = (typeof requestedTargetId === 'string' && requestedTargetId.trim())
      ? requestedTargetId.trim()
      : null;
    const priorSelectedId = (typeof selectedTargetId === 'string' && selectedTargetId.trim())
      ? selectedTargetId.trim()
      : null;
    const wantedWindowId = explicitRequestedId
      ? (explicitRequestedId.startsWith('local:window:') ? explicitRequestedId : null)
      : (priorSelectedId?.startsWith('local:window:') ? priorSelectedId : null);

    if (wantedWindowId) {
      const hwnd = wantedWindowId.slice('local:window:'.length);
      const drv = await ensureLocalDriverForSettings(normalizeCuaSettings(context?.settings ?? activeSettings));
      let matched = null;
      if (typeof drv?.listWindows !== 'function') {
        const windowError = new Error('Local driver does not support live window enumeration.');
        const enumerationError = new Error(`Failed to enumerate live windows while verifying target "${wantedWindowId}": listWindows is unavailable.`);
        enumerationError.code = 'window_enumeration_failed';
        enumerationError.targetId = wantedWindowId;
        enumerationError.cause = windowError;
        throw enumerationError;
      }
      try {
        const winRes = await drv.listWindows('', { signal });
        const windows = Array.isArray(winRes?.windows) ? winRes.windows : [];
        matched = windows.find((w) => String(w?.hwnd ?? w?.windowId ?? '').toLowerCase() === hwnd.toLowerCase()) || null;
      } catch (windowError) {
        const enumerationError = new Error(`Failed to enumerate live windows while verifying target "${wantedWindowId}": ${windowError?.message || String(windowError)}`);
        enumerationError.code = 'window_enumeration_failed';
        enumerationError.targetId = wantedWindowId;
        enumerationError.cause = windowError;
        throw enumerationError;
      }
      if (!matched) {
        pinnedWindows.delete(wantedWindowId);
        fastSummaryCache.at = 0;
        if (!explicitRequestedId && selectedTargetId === wantedWindowId) {
          selectedTargetId = 'local:primary';
        }
        const notFoundError = new Error(`Unknown or offline CUA target "${wantedWindowId}". Run cua_targets({ action: "list" }) to inspect available local displays and active remote providers.`);
        notFoundError.code = 'target_not_found';
        notFoundError.targetId = wantedWindowId;
        throw notFoundError;
      }
      const meta = liveWindowMetaFromWindow(matched, hwnd);
      const previousPin = pinnedWindows.get(wantedWindowId);
      const previousBounds = hasValidBounds(previousPin?.bounds) ? previousPin.bounds : null;
      const nextBounds = hasValidBounds(meta.bounds) ? meta.bounds : null;
      if (JSON.stringify(previousBounds) !== JSON.stringify(nextBounds)) {
        const ledger = getLedgerEntry(wantedWindowId);
        ledger.lastObservation = null;
        ledger.lastSyntheticCursor = null;
      }
      pinnedWindows.set(wantedWindowId, meta);
      noteLocalLedgerKey(wantedWindowId);
      fastSummaryCache.at = 0;
    }

    const cacheGenBefore = fastSummaryCache.gen;
    let inventory = await collectAllTargets({ context, signal, fast: wantedWindowId ? false : fast });
    let servedFromCache = Boolean(!wantedWindowId && fast && cacheGenBefore > 0 && fastSummaryCache.gen === cacheGenBefore);
    let wantedId = explicitRequestedId || wantedWindowId || (inventory.selectedTargetId || 'local:primary');

    let target = inventory.targets.find((t) => t.id === wantedId);
    if (!target && servedFromCache && !wantedId.startsWith('local:window:')) {
      fastSummaryCache.at = 0;
      inventory = await collectAllTargets({ context, signal, fast: false });
      wantedId = explicitRequestedId || wantedWindowId || (inventory.selectedTargetId || 'local:primary');
      target = inventory.targets.find((t) => t.id === wantedId);
    }

    if (!target) {
      const notFoundError = new Error(`Unknown or offline CUA target "${wantedId}". Run cua_targets({ action: "list" }) to inspect available local displays and active remote providers.`);
      notFoundError.code = 'target_not_found';
      notFoundError.targetId = wantedId;
      throw notFoundError;
    }

    const ledgerKey = canonicalLedgerKey(target.id, inventory.primaryMonitorId);
    const ledger = getLedgerEntry(ledgerKey);
    return { target, ledger, inventory };
  }

  function stripInternalTargetFields(t) {
    const { _provider, ...publicTarget } = t;
    return publicTarget;
  }

  function defaultLocalDriverForSettingsSync(settings) {
    if (driver) return driver;
    const selection = resolveDriverSelection(settings);
    driver = instantiateLocalDriver(selection);
    activeDriverSelection = selection;
    activeDriverKind = selection.kind;
    return driver;
  }

  async function applyTakeoverAction(args = {}, context = {}, { fromHumanPanel = false } = {}) {
    const signal = context?.signal;
    const active = args?.takeoverActive !== undefined ? Boolean(args.takeoverActive) : true;
    const reason = typeof args?.reason === 'string' && args.reason.trim() ? args.reason.trim() : null;
    const requestedTargetId = typeof args?.targetId === 'string' && args.targetId.trim() ? args.targetId.trim() : null;
    const selectedLocalId = typeof selectedTargetId === 'string' && selectedTargetId.trim() ? selectedTargetId.trim() : '';
    const isLocalFastPath = requestedTargetId
      ? (requestedTargetId.startsWith('local:') || (knownPrimaryMonitorId && requestedTargetId === knownPrimaryMonitorId))
      : (!selectedLocalId || selectedLocalId.startsWith('local:') || (knownPrimaryMonitorId && selectedLocalId === knownPrimaryMonitorId));

    const rejectLocalReleaseUntilCleanupConfirmed = async (drvForCleanup, targetIdForCleanup, ledgerForCleanup) => {
      if (localCleanupConfirmed) return null;
      const lockCleanupState = () => {
        markLocalTakeoverLocked({
          reason: 'Core session cleanup unconfirmed',
          targetId: targetIdForCleanup,
          ledger: ledgerForCleanup || null,
        });
      };
      lockCleanupState();
      const retryRequested = args?.retryCleanup === true;
      if (!retryRequested || localCleanupInFlight > 0) {
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: 'takeover_cleanup_unconfirmed',
            localLocked: true,
            cleanupConfirmed: false,
            targetId: targetIdForCleanup,
            takeoverActive: true,
            controlledBy: 'human',
            message: `Cannot release Human Takeover on "${targetIdForCleanup}" while previous stop/input-release cleanup is unconfirmed. Retry cleanup from the trusted panel.`,
          }, null, 2),
        };
      }
      const retry = await stopLocalWriterForTakeover(drvForCleanup, {
        reason: 'retry_cleanup',
        targetId: targetIdForCleanup,
        signal,
      });
      if (!retry.stopOk || !retry.cleanupOk || !localCleanupConfirmed) {
        lockCleanupState();
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: 'takeover_cleanup_unconfirmed',
            localLocked: true,
            cleanupConfirmed: false,
            stopOk: retry.stopOk,
            stopError: retry.stopError,
            cleanupOk: retry.cleanupOk,
            cleanupError: retry.cleanupError,
            targetId: targetIdForCleanup,
            takeoverActive: true,
            controlledBy: 'human',
            message: `Retrying stop/input-release cleanup on "${targetIdForCleanup}" failed; local inputs remain locked until cleanup succeeds.`,
          }, null, 2),
        };
      }
      return null;
    };

    if (isLocalFastPath) {
      const settings = normalizeCuaSettings(context?.settings ?? activeSettings);
      const primaryKey = knownPrimaryMonitorId || 'local:monitor-0';
      const reportedTargetId = requestedTargetId || selectedLocalId || 'local:primary';
      const targetKey = canonicalLedgerKey(reportedTargetId, primaryKey);
      const ledgerKeys = new Set([targetKey, primaryKey]);
      if (selectedLocalId && (selectedLocalId.startsWith('local:') || selectedLocalId === primaryKey)) {
        ledgerKeys.add(canonicalLedgerKey(selectedLocalId, primaryKey));
      }
      const ledgers = [...ledgerKeys].map((key) => {
        noteLocalLedgerKey(key);
        return getLedgerEntry(key);
      });
      if (active) {
        const lockAtMs = Date.now();
        for (const entry of ledgers) {
          entry.takeoverActive = true;
          entry.controlledBy = 'human';
          entry.takeoverReason = reason;
          entry.takeoverUpdatedAtMs = lockAtMs;
        }
        const drv = defaultLocalDriverForSettingsSync(settings);
        const cleanup = await stopLocalWriterForTakeover(drv, {
          reason: reason || 'human_takeover',
          targetId: reportedTargetId,
          signal,
        });
        if (!cleanup.stopOk || !cleanup.cleanupOk) {
          const code = !cleanup.stopOk ? 'takeover_stop_failed' : 'takeover_cleanup_failed';
          return {
            isError: true,
            output: JSON.stringify({
              ok: false,
              code,
              localLocked: true,
              stopOk: cleanup.stopOk,
              stopError: cleanup.stopError,
              cleanupOk: cleanup.cleanupOk,
              cleanupError: cleanup.cleanupError,
              targetId: reportedTargetId,
              takeoverActive: true,
              controlledBy: 'human',
              reason,
              message: !cleanup.stopOk
                ? `Human Takeover is locked locally on "${reportedTargetId}", but stopping the local driver failed: ${cleanup.stopError}`
                : `Human Takeover is locked locally on "${reportedTargetId}", but releasing held inputs failed: ${cleanup.cleanupError}`,
            }, null, 2),
          };
        }
        broadcastStreamEvent({
          type: 'takeover',
          targetId: reportedTargetId,
          takeoverActive: true,
          controlledBy: 'human',
          reason,
        });
        return {
          output: JSON.stringify({
            ok: true,
            targetId: reportedTargetId,
            takeoverActive: true,
            controlledBy: 'human',
            reason,
            localLocked: true,
          }, null, 2),
        };
      }

      const releaseCleanupFailure = await rejectLocalReleaseUntilCleanupConfirmed(
        defaultLocalDriverForSettingsSync(settings),
        reportedTargetId,
        ledgers[0] || getLedgerEntry(targetKey),
      );
      if (releaseCleanupFailure) return releaseCleanupFailure;

      const currentlyHumanLocked = ledgers.some((entry) => entry.takeoverActive && entry.controlledBy === 'human');
      const localLockedNow = currentlyHumanLocked || isAnyLocalTakeoverActive();
      if (!fromHumanPanel && localLockedNow) {
        const lockedEntry = ledgers.find((entry) => entry.takeoverActive && entry.controlledBy === 'human')
          || getActiveLocalTakeoverLedger();
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: 'human_takeover_active',
            targetId: reportedTargetId,
            takeoverActive: true,
            controlledBy: 'human',
            localLocked: true,
            reason: lockedEntry?.takeoverReason || 'Human Takeover is active on this target.',
            message: `Cannot release Human Takeover on "${reportedTargetId}" from an agent tool while held by the user. Ask the user to hand back control from the Preview Panel.`,
          }, null, 2),
        };
      }
      const drv = defaultLocalDriverForSettingsSync(settings);
      if (!fromHumanPanel) {
        if (typeof drv.status === 'function') {
          let statusResult;
          try {
            statusResult = signal ? await drv.status({ signal }) : await drv.status();
          } catch (statusError) {
            return {
              isError: true,
              output: JSON.stringify({
                ok: false,
                code: 'driver_status_failed',
                targetId: reportedTargetId,
                localLocked: isAnyLocalTakeoverActive(),
                message: `Cannot verify local core session status before releasing Human Takeover on "${reportedTargetId}": ${statusError?.message || String(statusError)}`,
              }, null, 2),
            };
          }
          if (!statusResult || typeof statusResult !== 'object' || statusResult.ok === false) {
            return {
              isError: true,
              output: JSON.stringify({
                ok: false,
                code: 'driver_status_failed',
                targetId: reportedTargetId,
                localLocked: isAnyLocalTakeoverActive(),
                message: `Cannot verify local core session status before releasing Human Takeover on "${reportedTargetId}": ${statusResult?.message || statusResult?.error || 'driver status unavailable'}`,
              }, null, 2),
            };
          }
          const coreState = extractCoreSessionState(statusResult);
          if (CORE_STOPPED_STATES.has(coreState)) {
            markLocalTakeoverLocked({ reason: 'Core session stopped', targetId: reportedTargetId });
            return {
              isError: true,
              output: JSON.stringify({
                ok: false,
                code: 'human_takeover_active',
                targetId: reportedTargetId,
                takeoverActive: true,
                controlledBy: 'human',
                localLocked: true,
                reason: 'Core session stopped',
                sessionState: coreState,
                message: `Cannot release Human Takeover on "${reportedTargetId}" from an agent tool while the core session is ${coreState}. Ask the user to hand back control from the Preview Panel.`,
              }, null, 2),
            };
          }
        }
        return {
          output: JSON.stringify({
            ok: true,
            targetId: reportedTargetId,
            takeoverActive: false,
            controlledBy: 'agent',
            reason: null,
            localLocked: isAnyLocalTakeoverActive(),
            resumed: false,
          }, null, 2),
        };
      }
      let resumeOk = true;
      let resumeError = null;
      if (typeof drv.resume === 'function') {
        try {
          const resumeOpts = { fromHumanPanel: true, ...(signal ? { signal } : {}) };
          const resumeRes = await drv.resume(resumeOpts);
          if (resumeRes === false || (resumeRes && typeof resumeRes === 'object' && resumeRes.ok === false)) {
            resumeOk = false;
            resumeError = (resumeRes && typeof resumeRes === 'object' && (resumeRes.error || resumeRes.message))
              || (resumeRes && typeof resumeRes === 'object' && resumeRes.code ? `resume failed (${resumeRes.code})` : 'resume returned ok:false');
          }
        } catch (err) {
          resumeOk = false;
          resumeError = err?.message || String(err);
        }
      }
      if (!resumeOk) {
        const lockReason = ledgers.find((entry) => entry.takeoverReason)?.takeoverReason || 'Core session stopped';
        markLocalTakeoverLocked({ reason: lockReason, targetId: reportedTargetId });
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: 'takeover_resume_failed',
            localLocked: true,
            resumeError,
            targetId: reportedTargetId,
            takeoverActive: true,
            controlledBy: 'human',
            message: `Failed to resume the local driver while releasing Human Takeover on "${reportedTargetId}": ${resumeError}`,
          }, null, 2),
        };
      }
      const releasedAtMs = Date.now();
      const releaseLedgers = new Set([...ledgers, ...localLedgerEntriesForLock(reportedTargetId)]);
      for (const entry of releaseLedgers) {
        entry.takeoverActive = false;
        entry.controlledBy = 'agent';
        entry.takeoverReason = null;
        entry.takeoverUpdatedAtMs = releasedAtMs;
        entry.lastSyntheticCursor = null;
      }
      bumpLocalTakeoverEpoch('human_takeover_released');
      broadcastStreamEvent({
        type: 'takeover',
        targetId: reportedTargetId,
        takeoverActive: false,
        controlledBy: 'agent',
        reason: null,
      });
      return {
        output: JSON.stringify({
          ok: true,
          targetId: reportedTargetId,
          takeoverActive: false,
          controlledBy: 'agent',
          reason: null,
          localLocked: isAnyLocalTakeoverActive(),
        }, null, 2),
      };
    }

    const { target, ledger } = await resolveActiveTarget(requestedTargetId, { context, signal });
    const currentlyHumanLocked = Boolean(
      (ledger.takeoverActive && ledger.controlledBy === 'human') ||
      (target.takeoverActive && (target.controlledBy || 'human') === 'human'),
    );

    if (!target._provider && !active) {
      const releaseCleanupFailure = await rejectLocalReleaseUntilCleanupConfirmed(getDriver(), target.id, ledger);
      if (releaseCleanupFailure) return releaseCleanupFailure;
    }

    if (!fromHumanPanel && !active && currentlyHumanLocked) {
      return {
        isError: true,
        output: JSON.stringify({
          ok: false,
          code: 'human_takeover_active',
          targetId: target.id,
          takeoverActive: true,
          controlledBy: 'human',
          reason: ledger.takeoverReason || 'Human Takeover is active on this target.',
          localLocked: isAnyLocalTakeoverActive(),
          message: `Cannot release Human Takeover on "${target.id}" from an agent tool while held by the user. Ask the user to hand back control from the Preview Panel.`,
        }, null, 2),
      };
    }

    if (target._provider) {
      let remoteRes;
      try {
        remoteRes = await setProviderTakeover(target._provider, {
          targetId: target.id,
          active,
          holder: active ? 'human' : 'agent',
          reason: reason || undefined,
        }, { signal, fromHumanPanel: Boolean(fromHumanPanel) });
      } catch (err) {
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: err?.code || 'provider_takeover_failed',
            message: err?.message || 'Remote provider takeover update failed.',
            targetId: target.id,
            takeoverActive: ledger.takeoverActive,
            controlledBy: ledger.controlledBy,
            localLocked: isAnyLocalTakeoverActive(),
          }, null, 2),
        };
      }
      if (remoteRes?.ok === false && remoteRes?.code === 'human_takeover_active') {
        ledger.takeoverActive = true;
        ledger.controlledBy = 'human';
        return {
          isError: true,
          output: JSON.stringify({
            ...remoteRes,
            localLocked: isAnyLocalTakeoverActive(),
          }, null, 2),
        };
      }
      if (!remoteRes || remoteRes.ok === false) {
        return {
          isError: true,
          output: JSON.stringify({
            ...(remoteRes && typeof remoteRes === 'object' ? remoteRes : {}),
            ok: false,
            code: remoteRes?.code || 'provider_takeover_failed',
            message: remoteRes?.message || remoteRes?.error || 'Remote provider takeover update failed.',
            targetId: target.id,
            takeoverActive: ledger.takeoverActive,
            controlledBy: ledger.controlledBy,
            localLocked: isAnyLocalTakeoverActive(),
          }, null, 2),
        };
      }
      ledger.takeoverActive = Boolean(remoteRes?.takeoverActive ?? active);
      ledger.controlledBy = remoteRes?.controlledBy || (ledger.takeoverActive ? 'human' : 'agent');
    } else if (active) {
      ledger.takeoverActive = true;
      ledger.controlledBy = 'human';
      ledger.takeoverReason = reason;
      ledger.takeoverUpdatedAtMs = Date.now();
      const cleanup = await stopLocalWriterForTakeover(getDriver(), {
        reason: reason || 'human_takeover',
        targetId: target.id,
        signal,
      });
      if (!cleanup.stopOk || !cleanup.cleanupOk) {
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: !cleanup.stopOk ? 'takeover_stop_failed' : 'takeover_cleanup_failed',
            localLocked: isAnyLocalTakeoverActive(),
            stopOk: cleanup.stopOk,
            stopError: cleanup.stopError,
            cleanupOk: cleanup.cleanupOk,
            cleanupError: cleanup.cleanupError,
            targetId: target.id,
            takeoverActive: true,
            controlledBy: 'human',
            reason,
          }, null, 2),
        };
      }
    } else if (!fromHumanPanel) {
      const drv = getDriver();
      if (typeof drv.status === 'function') {
        let statusResult;
        try {
          statusResult = signal ? await drv.status({ signal }) : await drv.status();
        } catch (statusError) {
          return {
            isError: true,
            output: JSON.stringify({
              ok: false,
              code: 'driver_status_failed',
              targetId: target.id,
              localLocked: isAnyLocalTakeoverActive(),
              message: `Cannot verify local core session status before releasing Human Takeover on "${target.id}": ${statusError?.message || String(statusError)}`,
            }, null, 2),
          };
        }
        if (!statusResult || typeof statusResult !== 'object' || statusResult.ok === false) {
          return {
            isError: true,
            output: JSON.stringify({
              ok: false,
              code: 'driver_status_failed',
              targetId: target.id,
              localLocked: isAnyLocalTakeoverActive(),
              message: `Cannot verify local core session status before releasing Human Takeover on "${target.id}": ${statusResult?.message || statusResult?.error || 'driver status unavailable'}`,
            }, null, 2),
          };
        }
        const coreState = extractCoreSessionState(statusResult);
        if (CORE_STOPPED_STATES.has(coreState)) {
          markLocalTakeoverLocked({ reason: 'Core session stopped', targetId: target.id, ledger });
          return {
            isError: true,
            output: JSON.stringify({
              ok: false,
              code: 'human_takeover_active',
              targetId: target.id,
              takeoverActive: true,
              controlledBy: 'human',
              localLocked: true,
              reason: 'Core session stopped',
              sessionState: coreState,
              message: `Cannot release Human Takeover on "${target.id}" from an agent tool while the core session is ${coreState}. Ask the user to hand back control from the Preview Panel.`,
            }, null, 2),
          };
        }
      }
      ledger.takeoverActive = false;
      ledger.controlledBy = 'agent';
      ledger.takeoverReason = null;
      ledger.takeoverUpdatedAtMs = Date.now();
      ledger.lastSyntheticCursor = null;
    } else {
      const drv = getDriver();
      let resumeOk = true;
      let resumeError = null;
      if (typeof drv.resume === 'function') {
        try {
          const resumeOpts = { fromHumanPanel: true, ...(signal ? { signal } : {}) };
          const resumeRes = await drv.resume(resumeOpts);
          if (resumeRes === false || (resumeRes && typeof resumeRes === 'object' && resumeRes.ok === false)) {
            resumeOk = false;
            resumeError = (resumeRes && typeof resumeRes === 'object' && (resumeRes.error || resumeRes.message))
              || (resumeRes && typeof resumeRes === 'object' && resumeRes.code ? `resume failed (${resumeRes.code})` : 'resume returned ok:false');
          }
        } catch (err) {
          resumeOk = false;
          resumeError = err?.message || String(err);
        }
      }
      if (!resumeOk) {
        const lockReason = ledger.takeoverReason || 'Core session stopped';
        markLocalTakeoverLocked({ reason: lockReason, targetId: target.id, ledger });
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: 'takeover_resume_failed',
            localLocked: true,
            resumeError,
            targetId: target.id,
            takeoverActive: true,
            controlledBy: 'human',
            reason: ledger.takeoverReason,
            message: `Failed to resume the local driver while releasing Human Takeover on "${target.id}": ${resumeError}`,
          }, null, 2),
        };
      }
      const releaseLedgers = new Set([ledger, ...localLedgerEntriesForLock(target.id, ledger)]);
      for (const entry of releaseLedgers) {
        entry.takeoverActive = false;
        entry.controlledBy = 'agent';
        entry.takeoverReason = null;
        entry.takeoverUpdatedAtMs = Date.now();
        entry.lastSyntheticCursor = null;
      }
      bumpLocalTakeoverEpoch('human_takeover_released');
    }
    ledger.takeoverReason = active ? reason : null;
    ledger.takeoverUpdatedAtMs = Date.now();

    broadcastStreamEvent({
      type: 'takeover',
      targetId: target.id,
      takeoverActive: ledger.takeoverActive,
      controlledBy: ledger.controlledBy,
      reason: ledger.takeoverReason,
    });

    return {
      output: JSON.stringify({
        ok: true,
        targetId: target.id,
        takeoverActive: ledger.takeoverActive,
        controlledBy: ledger.controlledBy,
        reason: ledger.takeoverReason,
        localLocked: isAnyLocalTakeoverActive(),
      }, null, 2),
    };
  }

  async function executeTargetsTool(args = {}, context = {}) {
    const action = args?.action || 'list';
    const signal = context?.signal;

    if (action === 'list') {
      fastSummaryCache.at = 0;
      const inv = await collectAllTargets({ context, signal });
      return {
        output: JSON.stringify({
          ok: true,
          selectedTargetId: inv.selectedTargetId,
          virtualScreen: inv.virtualScreen,
          targets: inv.targets.map(stripInternalTargetFields),
          providers: inv.providers,
        }, null, 2),
      };
    }

    if (action === 'select') {
      const targetId = typeof args?.targetId === 'string' ? args.targetId.trim() : '';
      if (!targetId) {
        return { isError: true, output: JSON.stringify({ ok: false, code: 'missing_target_id', message: 'select requires targetId' }) };
      }
      const fastSelect = Boolean(args?.fast);
      const { target } = await resolveActiveTarget(targetId, { context, signal, fast: fastSelect });
      selectedTargetId = target.id;
      selectionLoadedFromDisk = true;
      if (fastSummaryCache.value) {
        fastSummaryCache.value = { ...fastSummaryCache.value, selectedTargetId: target.id };
      }
      if (fastSelect) {
        void persistSelectedTarget(target.id, context);
      } else {
        await persistSelectedTarget(target.id, context);
      }
      broadcastStreamEvent({ type: 'selected', selectedTargetId: target.id });
      return {
        output: JSON.stringify({
          ok: true,
          selectedTargetId: target.id,
          target: stripInternalTargetFields(target),
        }, null, 2),
      };
    }

    if (action === 'takeover') {
      return applyTakeoverAction(args, context, { fromHumanPanel: false });
    }

    return { isError: true, output: JSON.stringify({ ok: false, message: `Unsupported cua_targets action: ${String(action)}` }) };
  }

  async function captureTargetObservation({
    targetId,
    maxWidth,
    maxHeight,
    zoom = null,
    coordinateMode = 'normalized_1000',
    overlay = 'none',
    includeAccessibility = false,
    maxAccessibilityNodes,
    maxAccessibilityDepth,
    format,
    quality,
    context = null,
    signal = null,
    localSignal = undefined,
    recordObservation = true,
    fastTargetLookup = false,
  } = {}) {
    const rawSettings = context?.settings && typeof context.settings === 'object'
      ? context.settings
      : rawActiveSettings;
    const settings = normalizeCuaSettings(context?.settings ?? activeSettings);
    const mode = assertCoordinateMode(coordinateMode);
    const hasExplicitMaxWidth = maxWidth !== undefined && maxWidth !== null && Number.isFinite(Number(maxWidth));
    const hasConfiguredDefaultMaxWidth = rawSettings?.defaultMaxWidth !== undefined
      && rawSettings.defaultMaxWidth !== null
      && Number.isFinite(Number(rawSettings.defaultMaxWidth));
    const hasExplicitMaxHeight = maxHeight !== undefined && maxHeight !== null && Number.isFinite(Number(maxHeight));
    const hasExplicitFormat = format !== undefined && format !== null && String(format).trim() !== '';
    const hasExplicitQuality = quality !== undefined && quality !== null && Number.isFinite(Number(quality));
    const hasExplicitMaxAxNodes = maxAccessibilityNodes !== undefined
      && maxAccessibilityNodes !== null
      && Number.isFinite(Number(maxAccessibilityNodes));
    const hasExplicitMaxAxDepth = maxAccessibilityDepth !== undefined
      && maxAccessibilityDepth !== null
      && Number.isFinite(Number(maxAccessibilityDepth));

    const clampOptionalDim = (raw) => {
      const rounded = Math.round(Number(raw));
      return rounded <= 0 ? 0 : Math.min(3840, Math.max(240, rounded));
    };
    const explicitMaxWidth = hasExplicitMaxWidth
      ? clampOptionalDim(maxWidth)
      : (hasConfiguredDefaultMaxWidth ? settings.defaultMaxWidth : undefined);
    const explicitMaxHeight = hasExplicitMaxHeight ? clampOptionalDim(maxHeight) : undefined;
    const explicitFormat = hasExplicitFormat
      ? (format === 'jpeg' || format === 'jpg' ? 'jpeg' : 'png')
      : undefined;
    const explicitQuality = hasExplicitQuality
      ? Math.min(100, Math.max(1, Math.round(Number(quality))))
      : undefined;

    const mw = explicitMaxWidth !== undefined && explicitMaxWidth > 0
      ? explicitMaxWidth
      : Math.min(3840, Math.max(240, Math.round(Number(settings.defaultMaxWidth) || 1280)));
    const mh = explicitMaxHeight !== undefined && explicitMaxHeight > 0 ? explicitMaxHeight : 900;
    const normalizedFormat = explicitFormat || 'png';
    const clampedQuality = explicitQuality ?? 80;

    const { target, ledger } = await resolveActiveTarget(targetId, {
      context,
      signal,
      fast: Boolean(fastTargetLookup),
    });

    const targetCapabilities = Array.isArray(target.capabilities) ? target.capabilities : null;
    if (overlay === 'som' && targetCapabilities && !targetCapabilities.includes('som')) {
      const unsupportedErr = new Error(`Overlay "som" is not supported on target "${target.id}" by the active driver.`);
      unsupportedErr.code = 'unsupported_capability';
      unsupportedErr.capability = 'som';
      throw unsupportedErr;
    }
    if (target.kind === 'local-window' && targetCapabilities && !targetCapabilities.includes('screenshot')) {
      const unsupportedErr = new Error(`Window-scoped screenshot capture is not supported on target "${target.id}" by the active driver.`);
      unsupportedErr.code = 'unsupported_capability';
      unsupportedErr.capability = 'screenshot';
      throw unsupportedErr;
    }

    if (target._provider) {
      const obs = await observeProviderTarget(target._provider, {
        targetId: target.id,
        maxWidth: mw,
        maxHeight: mh,
        zoom: zoom || undefined,
        coordinateMode: mode,
        includeAccessibility: Boolean(includeAccessibility),
        ...(overlay !== 'grid' && normalizedFormat === 'jpeg'
          ? { format: 'jpeg', quality: clampedQuality }
          : {}),
      }, { signal });

      let imageBase64 = obs.imageBase64;
      let imageSize = obs.imageSize;
      const mimeType = obs.mimeType || 'image/png';
      if (overlay === 'grid' && imageBase64 && mimeType === 'image/png') {
        const gridded = applyGridOverlayToPng(Buffer.from(imageBase64, 'base64'));
        imageBase64 = gridded.toString('base64');
        const dim = parsePngDimensions(gridded);
        imageSize = { width: dim.width, height: dim.height };
      } else if (!imageSize && imageBase64 && mimeType === 'image/png') {
        const dim = parsePngDimensions(Buffer.from(imageBase64, 'base64'));
        imageSize = { width: dim.width, height: dim.height };
      }

      const logicalSize = obs.logicalSize || { width: target.dimensions.width, height: target.dimensions.height };
      const cropBounds = obs.cropBounds || null;
      if (obs.takeoverActive !== undefined) {
        ledger.takeoverActive = Boolean(obs.takeoverActive);
        ledger.controlledBy = ledger.takeoverActive ? 'human' : (obs.controlledBy || 'agent');
      }

      const capturedAtMs = obs.capturedAtMs || Date.now();
      if (recordObservation) {
        ledger.lastObservation = {
          capturedAtMs,
          imageBase64: imageBase64 || null,
          imageSize,
          logicalSize,
          targetOrigin: { x: 0, y: 0 },
          cropBounds,
          coordinateMode: mode,
        };
      }

      return {
        ok: true,
        targetId: target.id,
        providerId: target.providerId,
        capturedAtMs,
        mimeType,
        pixelHash: obs.pixelHash || undefined,
        imageBase64,
        imageSize,
        logicalSize,
        targetOrigin: { x: 0, y: 0 },
        cropBounds,
        cursor: obs.cursor || null,
        foregroundWindow: obs.foregroundWindow || null,
        takeoverActive: ledger.takeoverActive,
        controlledBy: ledger.controlledBy,
        coordinateMode: mode,
        overlay,
        accessibility: Array.isArray(obs.accessibility) ? obs.accessibility : [],
      };
    }

    const logicalSize = {
      width: target.dimensions.width,
      height: target.dimensions.height,
    };
    const cropBounds = zoom
      ? resolveZoomCropBounds(zoom, {
          coordinateMode: mode,
          logicalSize,
          lastObservation: ledger.lastObservation,
        })
      : null;

    const captureMonitorId = target.kind === 'local-display'
      ? (typeof target.monitorId === 'string' && target.monitorId.trim()
          ? target.monitorId.trim()
          : (typeof target.aliasFor === 'string' ? target.aliasFor.trim() : ''))
      : '';
    const localDriver = getDriver();
    const lastObservation = ledger.lastObservation || null;
    const deriveFromSource = Boolean(cropBounds)
      && Boolean(recordObservation)
      && lastObservation !== null
      && Number.isInteger(lastObservation.observationId)
      && lastObservation.observationId > 0
      && lastObservation.sameFrameZoomAvailable === true;
    const captureParams = {
      hwnd: target.kind === 'local-window' ? target.hwnd : '',
      originX: target.bounds.x,
      originY: target.bounds.y,
      targetW: logicalSize.width,
      targetH: logicalSize.height,
      hasCrop: Boolean(cropBounds),
      cropX: cropBounds?.x || 0,
      cropY: cropBounds?.y || 0,
      cropW: cropBounds?.width || logicalSize.width,
      cropH: cropBounds?.height || logicalSize.height,
      ...(explicitMaxWidth !== undefined ? { maxWidth: explicitMaxWidth } : {}),
      ...(explicitMaxHeight !== undefined ? { maxHeight: explicitMaxHeight } : {}),
      overlay,
      includeAccessibility: Boolean(includeAccessibility),
      ...(hasExplicitMaxAxNodes ? { maxAccessibilityNodes: Math.max(1, Math.round(Number(maxAccessibilityNodes))) } : {}),
      ...(hasExplicitMaxAxDepth ? { maxAccessibilityDepth: Math.max(1, Math.round(Number(maxAccessibilityDepth))) } : {}),
      ...(explicitFormat !== undefined ? { format: explicitFormat } : {}),
      ...(explicitQuality !== undefined ? { quality: explicitQuality } : {}),
      preview: !recordObservation,
      ...(captureMonitorId ? { monitorId: captureMonitorId } : {}),
    };
    const captureOpts = { signal: localSignal !== undefined ? localSignal : signal };
    let rawShot;
    if (deriveFromSource) {
      try {
        rawShot = await localDriver.capture({
          ...captureParams,
          sourceObservationId: lastObservation.observationId,
        }, captureOpts);
      } catch (captureError) {
        if (!isStaleObservationError(captureError)) throw captureError;
        rawShot = await localDriver.capture({ ...captureParams }, captureOpts);
      }
    } else {
      rawShot = await localDriver.capture({ ...captureParams }, captureOpts);
    }

    const capturedAtMs = Date.now();
    const actualMimeType = rawShot.mimeType || 'image/png';
    if (recordObservation) {
      ledger.lastObservation = {
        capturedAtMs,
        imageBase64: rawShot.imageBase64 || null,
        imageSize: rawShot.imageSize,
        logicalSize: rawShot.logicalSize,
        targetOrigin: rawShot.targetOrigin,
        cropBounds: rawShot.cropBounds || null,
        coordinateMode: mode,
        observationId: rawShot.observationId ?? null,
        viewGeometry: rawShot.geometry ?? null,
        monitorId: captureMonitorId || null,
        sameFrameZoomAvailable: Boolean(rawShot.sameFrameZoomAvailable),
      };
    }

    return {
      ok: true,
      targetId: target.id,
      providerId: 'local',
      capturedAtMs,
      mimeType: actualMimeType,
      pixelHash: rawShot.pixelHash || null,
      imageBase64: rawShot.imageBase64,
      imageSize: rawShot.imageSize,
      logicalSize: rawShot.logicalSize,
      targetOrigin: rawShot.targetOrigin,
      cropBounds: rawShot.cropBounds || null,
      cursor: rawShot.cursor,
      foregroundWindow: rawShot.foregroundWindow || null,
      takeoverActive: ledger.takeoverActive,
      controlledBy: ledger.controlledBy,
      coordinateMode: mode,
      overlay,
      accessibility: includeAccessibility || overlay === 'som' ? (rawShot.accessibility || []) : [],
      ...(rawShot.accessibilitySummary !== undefined ? { accessibilitySummary: rawShot.accessibilitySummary ?? null } : {}),
      observationId: rawShot.observationId ?? null,
      derivedFromSource: Boolean(rawShot.derivedFromSource),
      sameFrameZoomAvailable: Boolean(rawShot.sameFrameZoomAvailable),
    };
  }

  function formatObservationToolOutput(obs, extraFields = {}, imageIn = true) {
    const { imageBase64, ...summary } = obs;
    const textPayload = JSON.stringify({ ...extraFields, ...summary }, null, 2);
    if (imageIn === false || !imageBase64) {
      return { output: [{ type: 'text', text: textPayload }] };
    }
    const dataMime = obs.mimeType || 'image/png';
    return {
      output: [
        { type: 'text', text: textPayload },
        { type: 'image_url', imageUrl: { url: `data:${dataMime};base64,${imageBase64}` } },
      ],
    };
  }

  async function executeObserveTool(args = {}, context = {}) {
    try {
      const obs = await captureTargetObservation({
        targetId: args?.targetId,
        maxWidth: args?.maxWidth,
        maxHeight: args?.maxHeight,
        zoom: args?.zoom || null,
        coordinateMode: args?.coordinateMode || 'normalized_1000',
        overlay: args?.overlay || 'none',
        includeAccessibility: Boolean(args?.includeAccessibility),
        maxAccessibilityNodes: args?.maxAccessibilityNodes,
        maxAccessibilityDepth: args?.maxAccessibilityDepth,
        format: args?.format,
        quality: args?.quality,
        context,
        signal: context?.signal,
        recordObservation: true,
      });
      return formatObservationToolOutput(obs, {}, context?.imageIn !== false);
    } catch (err) {
      return {
        isError: true,
        output: JSON.stringify({
          ok: false,
          code: err?.code || 'observe_failed',
          message: err?.message || String(err),
          ...(args?.targetId ? { targetId: args.targetId } : {}),
          ...(err?.capability ? { capability: err.capability } : {}),
        }, null, 2),
      };
    }
  }

  async function checkLocalTakeoverGuard({ target, ledger, settings, executedCount, signal }) {
    const drv = getDriver();
    if (ledger.takeoverActive) {
      let cleanupError = null;
      if (typeof drv.releaseAllInputs !== 'function') {
        cleanupError = 'releaseAllInputs is unavailable on the local driver';
        localCleanupConfirmed = false;
      } else {
        try {
          const cleanupRes = await drv.releaseAllInputs({ signal });
          if (cleanupRes === false || (cleanupRes && typeof cleanupRes === 'object' && cleanupRes.ok === false)) {
            cleanupError = cleanupRes?.error || cleanupRes?.message || 'releaseAllInputs returned ok:false';
            localCleanupConfirmed = false;
          }
        } catch (err) {
          cleanupError = err?.message || String(err);
          localCleanupConfirmed = false;
        }
      }
      return {
        tripped: true,
        payload: {
          ok: false,
          code: 'human_takeover_active',
          targetId: target.id,
          takeoverActive: true,
          controlledBy: 'human',
          reason: ledger.takeoverReason || 'Manual Human Takeover lock is active.',
          executed: executedCount,
          ...(cleanupError ? { cleanupError } : {}),
          message: `Action aborted: target "${target.id}" is currently under Human Takeover control. Wait for the user or ask before passing overrideHumanTakeover=true.`,
        },
      };
    }

    if (ledger.lastSyntheticCursor && settings.effectiveTakeoverThresholdPx > 0) {
      const thresholdPx = settings.effectiveTakeoverThresholdPx;
      const cur = await drv.getCursorPos({ signal });
      const dist = Math.hypot(cur.x - ledger.lastSyntheticCursor.screenX, cur.y - ledger.lastSyntheticCursor.screenY);
      if (dist > thresholdPx) {
        ledger.takeoverActive = true;
        ledger.controlledBy = 'human';
        ledger.takeoverReason = `Physical mouse moved ${Math.round(dist)}px (> ${thresholdPx}px threshold)`;
        ledger.takeoverUpdatedAtMs = Date.now();
        fastSummaryCache.at = 0;
        const cleanup = await stopLocalWriterForTakeover(drv, {
          reason: ledger.takeoverReason,
          targetId: target.id,
          signal,
        });
        if (!cleanup.stopOk || !cleanup.cleanupOk) {
          return {
            tripped: true,
            payload: {
              ok: false,
              code: !cleanup.stopOk ? 'takeover_stop_failed' : 'takeover_cleanup_failed',
              localLocked: true,
              stopOk: cleanup.stopOk,
              stopError: cleanup.stopError,
              cleanupOk: cleanup.cleanupOk,
              cleanupError: cleanup.cleanupError,
              targetId: target.id,
              takeoverActive: true,
              controlledBy: 'human',
              displacementPx: Math.round(dist),
              thresholdPx,
              cursor: cur,
              executed: executedCount,
              message: `Human Takeover automatically engaged, but stopping the local driver failed (stopOk=${cleanup.stopOk}, cleanupOk=${cleanup.cleanupOk}).`,
            },
          };
        }

        broadcastStreamEvent({
          type: 'takeover',
          targetId: target.id,
          takeoverActive: true,
          controlledBy: 'human',
          reason: ledger.takeoverReason,
        });

        return {
          tripped: true,
          payload: {
            ok: false,
            code: 'human_takeover_active',
            targetId: target.id,
            takeoverActive: true,
            controlledBy: 'human',
            displacementPx: Math.round(dist),
            thresholdPx,
            cursor: cur,
            lastSyntheticCursor: {
              x: ledger.lastSyntheticCursor.screenX,
              y: ledger.lastSyntheticCursor.screenY,
            },
            executed: executedCount,
            message: `Human Takeover automatically engaged: physical cursor moved ${Math.round(dist)}px away from the last agent cursor position (threshold ${thresholdPx}px). Remaining actions were aborted.`,
          },
        };
      }
    }

    return { tripped: false };
  }

  async function executeActTool(args = {}, context = {}) {
    const signal = context?.signal;
    const entryLocalTakeoverEpoch = localTakeoverEpoch;
    const entryLocalAbortSignal = localTakeoverAbortController.signal;
    const settings = normalizeCuaSettings(context?.settings ?? activeSettings);
    await ensureLocalDriverForSettings(settings);
    const rawActions = Array.isArray(args?.actions) ? args.actions : [];
    if (rawActions.length === 0 || rawActions.length > 16) {
      return {
        isError: true,
        output: JSON.stringify({ ok: false, code: 'invalid_actions', message: 'cua_act requires 1..16 actions.' }),
      };
    }

    const quickRequestedTargetId = typeof args?.targetId === 'string' && args.targetId.trim() ? args.targetId.trim() : null;
    const quickSelectedTargetId = typeof selectedTargetId === 'string' && selectedTargetId.trim() ? selectedTargetId.trim() : '';
    const quickTargetLooksLocal = quickRequestedTargetId
      ? (quickRequestedTargetId.startsWith('local:') || (knownPrimaryMonitorId && quickRequestedTargetId === knownPrimaryMonitorId))
      : (!quickSelectedTargetId || quickSelectedTargetId.startsWith('local:') || (knownPrimaryMonitorId && quickSelectedTargetId === knownPrimaryMonitorId));
    let entryExpectedGeneration;
    let entryExpectedEpoch;
    if (quickTargetLooksLocal) {
      const quickTargetId = quickRequestedTargetId || quickSelectedTargetId || 'local:primary';
      if (!localCleanupConfirmed) {
        return localCleanupUnconfirmedActResult(quickTargetId);
      }
      const activeLocalLedger = getActiveLocalTakeoverLedger();
      if (activeLocalLedger) {
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: 'human_takeover_active',
            targetId: quickTargetId,
            takeoverActive: true,
            controlledBy: 'human',
            reason: activeLocalLedger.takeoverReason || 'Human Takeover is active on this target.',
            executed: 0,
            results: [],
            message: `Action blocked: target "${quickTargetId}" is locked under Human Takeover. Wait for the user to release takeover in the Preview Panel.`,
          }, null, 2),
        };
      }
      if (settings.operationMode === 'background_strict' && rawActions.some((action) => action?.kind !== 'wait')) {
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: 'background_strict_denied',
            targetId: quickTargetId,
            executed: 0,
            results: [],
            message: `Action denied: operationMode is background_strict on local target "${quickTargetId}", so shared mouse/keyboard writes are disabled. Only wait actions are allowed.`,
          }, null, 2),
        };
      }
      const entryDrv = getDriver();
      if (typeof entryDrv?.status === 'function') {
        let entryStatus;
        try {
          entryStatus = await entryDrv.status({ signal });
        } catch (statusError) {
          return {
            isError: true,
            output: JSON.stringify({
              ok: false,
              code: 'driver_status_failed',
              targetId: quickTargetId,
              executed: 0,
              results: [],
              message: `Cannot verify local core session status before action: ${statusError?.message || String(statusError)}`,
            }, null, 2),
          };
        }
        if (!entryStatus || typeof entryStatus !== 'object' || entryStatus.ok === false) {
          return {
            isError: true,
            output: JSON.stringify({
              ok: false,
              code: 'driver_status_failed',
              targetId: quickTargetId,
              executed: 0,
              results: [],
              message: `Cannot verify local core session status before action: ${entryStatus?.message || entryStatus?.error || 'driver status unavailable'}`,
            }, null, 2),
          };
        }
        const entryCoreState = extractCoreSessionState(entryStatus);
        if (CORE_STOPPED_STATES.has(entryCoreState)) {
          markLocalTakeoverLocked({ reason: 'Core session stopped', targetId: quickTargetId });
          return {
            isError: true,
            output: JSON.stringify({
              ok: false,
              code: 'human_takeover_active',
              targetId: quickTargetId,
              takeoverActive: true,
              controlledBy: 'human',
              reason: 'Core session stopped',
              sessionState: entryCoreState,
              executed: 0,
              results: [],
              message: `Action blocked: local core session is ${entryCoreState}. Wait for the user to hand back control from the Preview Panel.`,
            }, null, 2),
          };
        }
        entryExpectedGeneration = entryStatus?.session?.generation_id;
        entryExpectedEpoch = entryStatus?.session?.execution_epoch;
      }
    }

    const coordinateMode = assertCoordinateMode(args?.coordinateMode || 'normalized_1000');
    const zoomRelative = Boolean(args?.zoomRelative);
    const observeAfter = args?.observeAfter !== undefined ? Boolean(args.observeAfter) : true;
    const settleMs = args?.settleMs !== undefined ? Math.min(5000, Math.max(0, Math.round(Number(args.settleMs)))) : 180;
    // Agent tool calls may never silently bypass or clear a human-held takeover lock.
    const overrideHumanTakeover = false;

    let target;
    let ledger;
    try {
      ({ target, ledger } = await resolveActiveTarget(args?.targetId, { context, signal }));
    } catch (resolveError) {
      if (resolveError?.code === 'target_not_found' || resolveError?.code === 'window_enumeration_failed') {
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: resolveError.code,
            targetId: resolveError.targetId || args?.targetId || null,
            error: resolveError.message,
            message: resolveError.message,
            executed: 0,
            results: [],
          }, null, 2),
        };
      }
      throw resolveError;
    }

    if (!target._provider && !localCleanupConfirmed) {
      return localCleanupUnconfirmedActResult(target.id);
    }

    if (ledger.takeoverActive || (!target._provider && isAnyLocalTakeoverActive())) {
      const activeLedger = ledger.takeoverActive ? ledger : getActiveLocalTakeoverLedger();
      return {
        isError: true,
        output: JSON.stringify({
          ok: false,
          code: 'human_takeover_active',
          targetId: target.id,
          takeoverActive: true,
          controlledBy: 'human',
          reason: activeLedger?.takeoverReason || 'Human Takeover is active on this target.',
          executed: 0,
          message: `Action blocked: target "${target.id}" is locked under Human Takeover. Wait for the user to release takeover in the Preview Panel.`,
        }, null, 2),
      };
    }

    if (target.kind === 'local-window'
      && (!hasValidBounds(target.bounds) || !Array.isArray(target.capabilities) || !target.capabilities.includes('click'))) {
      return {
        isError: true,
        output: JSON.stringify({
          ok: false,
          code: 'window_target_not_writable',
          targetId: target.id,
          executed: 0,
          results: [],
          message: `Window target "${target.id}" has no valid bounds or cannot accept coordinate input through the active driver.`,
        }, null, 2),
      };
    }

    const drv = getDriver();
    let batchTakeoverEpoch = null;
    let batchAbortSignal = null;
    let batchExpectedGeneration;
    let batchExpectedEpoch;
    if (!target._provider) {
      batchTakeoverEpoch = entryLocalTakeoverEpoch;
      batchAbortSignal = entryLocalAbortSignal;
      batchExpectedGeneration = entryExpectedGeneration;
      batchExpectedEpoch = entryExpectedEpoch;
      if (localTakeoverEpoch !== batchTakeoverEpoch) {
        return localTakeoverSupersededResult(target.id, 0, []);
      }
      if (typeof drv.status === 'function') {
        let currentStatus;
        try {
          currentStatus = await drv.status({ signal });
        } catch (statusError) {
          return {
            isError: true,
            output: JSON.stringify({
              ok: false,
              code: 'driver_status_failed',
              targetId: target.id,
              executed: 0,
              results: [],
              message: `Cannot verify local core session status before action: ${statusError?.message || String(statusError)}`,
            }, null, 2),
          };
        }
        if (!currentStatus || typeof currentStatus !== 'object' || currentStatus.ok === false) {
          return {
            isError: true,
            output: JSON.stringify({
              ok: false,
              code: 'driver_status_failed',
              targetId: target.id,
              executed: 0,
              results: [],
              message: `Cannot verify local core session status before action: ${currentStatus?.message || currentStatus?.error || 'driver status unavailable'}`,
            }, null, 2),
          };
        }
        const coreState = extractCoreSessionState(currentStatus);
        if (CORE_STOPPED_STATES.has(coreState)) {
          markLocalTakeoverLocked({ reason: 'Core session stopped', targetId: target.id, ledger });
          return {
            isError: true,
            output: JSON.stringify({
              ok: false,
              code: 'human_takeover_active',
              targetId: target.id,
              takeoverActive: true,
              controlledBy: 'human',
              reason: 'Core session stopped',
              sessionState: coreState,
              executed: 0,
              results: [],
              message: `Action blocked: local core session is ${coreState}. Wait for the user to hand back control from the Preview Panel.`,
            }, null, 2),
          };
        }
        const currentGeneration = currentStatus?.session?.generation_id;
        const currentEpoch = currentStatus?.session?.execution_epoch;
        if (currentGeneration !== batchExpectedGeneration || currentEpoch !== batchExpectedEpoch) {
          return localTakeoverSupersededResult(target.id, 0, []);
        }
      }
      if (localTakeoverEpoch !== batchTakeoverEpoch) {
        return localTakeoverSupersededResult(target.id, 0, []);
      }
      if (!localCleanupConfirmed) {
        return localCleanupUnconfirmedActResult(target.id);
      }
      if (ledger.takeoverActive || isAnyLocalTakeoverActive()) {
        const activeLedger = ledger.takeoverActive ? ledger : getActiveLocalTakeoverLedger();
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: 'human_takeover_active',
            targetId: target.id,
            takeoverActive: true,
            controlledBy: 'human',
            reason: activeLedger?.takeoverReason || 'Human Takeover is active on this target.',
            executed: 0,
            results: [],
            message: `Action blocked: target "${target.id}" is locked under Human Takeover. Wait for the user to release takeover in the Preview Panel.`,
          }, null, 2),
        };
      }
    }

    const logicalSize = ledger.lastObservation?.logicalSize || {
      width: target.dimensions.width,
      height: target.dimensions.height,
    };
    const targetOrigin = target._provider
      ? { x: 0, y: 0 }
      : (ledger.lastObservation?.targetOrigin || { x: target.bounds.x, y: target.bounds.y });

    const geometryContext = {
      coordinateMode,
      zoomRelative,
      logicalSize,
      targetOrigin,
      lastObservation: ledger.lastObservation,
    };
    let resolvedActions = rawActions;
    let lastPoint = null;
    if (target._provider) {
      ({ actions: resolvedActions, lastPoint } = resolveActionsGeometry(rawActions, geometryContext));
    }

    if (target._provider) {
      const remapToTargetPx = zoomRelative || coordinateMode === 'image_pixels';
      const wireActions = resolvedActions.map((act) => {
        const { resolvedPoint, resolvedStart, resolvedEnd, key, keys, ...rest } = act;
        const normalizedKeys = keys !== undefined ? keys : key;
        const out = { ...rest };
        if (act.kind === 'key') out.keys = normalizedKeys;
        if (act.kind === 'hold_key') out.key = typeof key === 'string' ? key : (Array.isArray(keys) ? keys[0] : '');
        if (remapToTargetPx) {
          if (resolvedPoint) {
            out.x = resolvedPoint.targetX;
            out.y = resolvedPoint.targetY;
          }
          if (resolvedStart && resolvedEnd) {
            out.startX = resolvedStart.targetX;
            out.startY = resolvedStart.targetY;
            out.endX = resolvedEnd.targetX;
            out.endY = resolvedEnd.targetY;
          }
        }
        return out;
      });

      const remoteActBody = {
        targetId: target.id,
        coordinateMode: remapToTargetPx ? 'target_pixels' : coordinateMode,
        actions: wireActions,
        overrideHumanTakeover,
      };
      let remoteActRes;
      try {
        remoteActRes = await actProviderTarget(
          target._provider,
          remoteActBody,
          buildRemoteActOptions({
            target,
            requestBody: remoteActBody,
            fromHumanPanel: false,
            signal,
            settings,
            ledger,
          }),
        );
      } catch (remoteError) {
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: normalizeRemoteProviderErrorCode(remoteError),
            message: remoteError?.message || 'Remote provider action failed.',
            ...(remoteError?.name ? { errorName: remoteError.name } : {}),
            ...(Number.isInteger(remoteError?.status) ? { httpStatus: remoteError.status } : {}),
            ...(remoteError?.remoteRequestSent !== undefined ? { remoteRequestSent: Boolean(remoteError.remoteRequestSent) } : {}),
            ...(remoteError?.remoteOutcomePending ? { remoteOutcomePending: true } : {}),
            ...(remoteError?.domainLockHeldUntilSettled ? { domainLockHeldUntilSettled: true } : {}),
            targetId: target.id,
          }, null, 2),
        };
      }

      if (!remoteActRes?.ok && remoteActRes?.code === 'human_takeover_active') {
        ledger.takeoverActive = true;
        ledger.controlledBy = 'human';
        fastSummaryCache.at = 0;
        broadcastStreamEvent({
          type: 'takeover',
          targetId: target.id,
          takeoverActive: true,
          controlledBy: 'human',
        });
        return { isError: true, output: JSON.stringify(remoteActRes, null, 2) };
      }

      const failedRemoteStep = Array.isArray(remoteActRes?.results)
        ? remoteActRes.results.find((r) => r?.ok === false)
        : null;
      if (!remoteActRes || remoteActRes.ok === false || failedRemoteStep) {
        return {
          isError: true,
          output: JSON.stringify({
            ...(remoteActRes && typeof remoteActRes === 'object' ? remoteActRes : {}),
            ok: false,
            code: remoteActRes?.code || failedRemoteStep?.code || 'provider_action_failed',
            message: remoteActRes?.message || remoteActRes?.error || failedRemoteStep?.message || failedRemoteStep?.error || 'Remote provider action failed.',
            targetId: target.id,
          }, null, 2),
        };
      }

      if (lastPoint) {
        ledger.lastAction = {
          kind: resolvedActions.at(-1)?.kind || 'act',
          normX: lastPoint.normX,
          normY: lastPoint.normY,
          startNormX: lastPoint.startNormX,
          startNormY: lastPoint.startNormY,
          atMs: Date.now(),
        };
        broadcastStreamEvent({ type: 'action', targetId: target.id, lastAction: ledger.lastAction });
      }

      if (!observeAfter) {
        return { output: JSON.stringify(remoteActRes, null, 2) };
      }

      await sleepMs(settleMs, signal);
      const postObs = await captureTargetObservation({
        targetId: target.id,
        context,
        signal,
        recordObservation: true,
      });
      return formatObservationToolOutput(postObs, {
        actionResult: {
          executed: remoteActRes.executed ?? wireActions.length,
          results: remoteActRes.results ?? [],
          lastPoint: remoteActRes.lastPoint ?? lastPoint,
        },
      }, context?.imageIn !== false);
    }

    if (settings.operationMode === 'background_strict' && rawActions.some((a) => a?.kind !== 'wait')) {
      return {
        isError: true,
        output: JSON.stringify({
          ok: false,
          code: 'background_strict_denied',
          targetId: target.id,
          executed: 0,
          results: [],
          message: `Action denied: operationMode is background_strict on local target "${target.id}", so shared mouse/keyboard writes are disabled. Only wait actions are allowed.`,
        }, null, 2),
      };
    }

    const results = [];
    let executed = 0;
    const localWriteOpts = {
      signal,
      expectedGenerationId: batchExpectedGeneration,
      expectedExecutionEpoch: batchExpectedEpoch,
    };
    // Displacement checks and background-strict wait semantics stay on the
    // per-action JS path; every other contiguous run of deterministic local
    // actions is submitted as one CoreAction::Batch through the driver.
    const canAggregateLocalBatch = driverSupportsExecuteBatch(drv)
      && settings.operationMode !== 'background_strict'
      && !(settings.effectiveTakeoverThresholdPx > 0);

    async function runLocalBatchSegment(segment, executedBefore, resultsBefore) {
      const wireSteps = [];
      const wireToAction = [];
      const lastWireOfAction = new Map();
      for (let i = 0; i < segment.length; i += 1) {
        const act = segment[i];
        const pushWire = (step) => {
          wireSteps.push(step);
          wireToAction.push(i);
          lastWireOfAction.set(i, wireSteps.length - 1);
        };
        const hasPoint = act.x !== undefined && act.x !== null && act.y !== undefined && act.y !== null;
        switch (act.kind) {
          case 'click':
            pushWire({
              kind: 'click',
              x: Number(act.x),
              y: Number(act.y),
              button: act.button || 'left',
              count: act.count === undefined || act.count === null ? 1 : Number(act.count),
            });
            break;
          case 'move':
            pushWire({
              kind: 'move',
              x: Number(act.x),
              y: Number(act.y),
            });
            break;
          case 'mouse_down':
          case 'mouse_up':
            pushWire({
              kind: act.kind,
              ...(hasPoint ? { x: Number(act.x), y: Number(act.y) } : {}),
              button: act.button || 'left',
            });
            break;
          case 'drag':
            pushWire({
              kind: 'drag',
              startX: Number(act.startX),
              startY: Number(act.startY),
              endX: Number(act.endX),
              endY: Number(act.endY),
              button: 'left',
            });
            break;
          case 'scroll':
            pushWire({
              kind: 'scroll',
              x: Number(act.x),
              y: Number(act.y),
              deltaX: Number(act.deltaX) || 0,
              deltaY: Number(act.deltaY) || 0,
            });
            break;
          case 'type':
            pushWire({
              kind: 'type',
              text: String(act.text ?? ''),
              mode: String(act.mode || 'auto'),
            });
            if (Boolean(act.submit)) {
              pushWire({ kind: 'key', keys: ['Enter'] });
            }
            break;
          case 'key': {
            const chordInput = act.keys !== undefined ? act.keys : act.key;
            pushWire({
              kind: 'key',
              keys: Array.isArray(chordInput)
                ? chordInput.map((token) => String(token))
                : (typeof chordInput === 'string' ? chordInput : ''),
            });
            break;
          }
          case 'wait':
            pushWire({
              kind: 'wait',
              durationMs: resolveWaitDurationMs(act.durationMs),
            });
            break;
          default:
            break;
        }
      }

      const totalWaitMs = wireSteps.reduce((sum, step) => sum + (step.kind === 'wait' ? Number(step.durationMs) || 0 : 0), 0);
      const batchTimeoutMs = Math.min(120_000, Math.max(15_000, wireSteps.length * 1_500 + totalWaitMs));
      const lastObs = ledger.lastObservation || null;
      const sourceObservationId = Number.isInteger(lastObs?.observationId) && lastObs.observationId > 0
        ? lastObs.observationId
        : null;
      const batchParams = {
        ...localWriteOpts,
        timeoutMs: batchTimeoutMs,
        sourceObservationId,
        coordinateMode,
        zoomRelative,
        viewGeometry: lastObs?.viewGeometry ?? null,
      };
      let receipt;
      try {
        receipt = await drv.executeBatch(wireSteps, batchParams);
      } catch (batchError) {
        if (localTakeoverEpoch !== batchTakeoverEpoch) {
          return { failure: localTakeoverSupersededResult(target.id, executedBefore, resultsBefore) };
        }
        return {
          failure: {
            isError: true,
            output: JSON.stringify({
              ok: false,
              code: batchError?.code || 'local_action_failed',
              message: batchError?.message || String(batchError),
              targetId: target.id,
              executed: executedBefore,
              results: resultsBefore,
              failedStepIndex: executedBefore,
              failedAction: segment[0]?.kind || 'batch',
            }, null, 2),
          },
        };
      }
      if (!receipt || typeof receipt !== 'object' || receipt.ok !== true || !Array.isArray(receipt.items)) {
        return {
          failure: {
            isError: true,
            output: JSON.stringify({
              ok: false,
              code: receipt?.code || 'local_action_failed',
              message: receipt?.message || receipt?.error || 'Local batch action failed.',
              targetId: target.id,
              executed: executedBefore,
              results: resultsBefore,
              failedStepIndex: executedBefore,
              failedAction: segment[0]?.kind || 'batch',
            }, null, 2),
          },
        };
      }

      const cleanupAttempted = receipt.cleanup?.attempted === true;
      const cleanupConfirmed = receipt.cleanup?.confirmed === true;
      if (cleanupAttempted && !cleanupConfirmed) {
        localCleanupConfirmed = false;
      }
      const itemsByIndex = new Map();
      for (const item of receipt.items) {
        if (item && Number.isInteger(item.index)) itemsByIndex.set(item.index, item);
      }

      const addedResults = [];
      let executedAfter = executedBefore;
      let failureWireIndex = -1;
      let failureItem = null;
      for (let wireIndex = 0; wireIndex < wireSteps.length; wireIndex += 1) {
        const item = itemsByIndex.get(wireIndex);
        const outcome = typeof item?.outcome === 'string' ? item.outcome.toLowerCase() : '';
        if (!item || !BATCH_SUCCESS_OUTCOMES.has(outcome)) {
          failureWireIndex = wireIndex;
          failureItem = item || {
            index: wireIndex,
            outcome: outcome || 'missing',
            code: 'missing_step_receipt',
            detail: `Local batch receipt omitted step ${wireIndex}`,
          };
          break;
        }
        const jsIndex = wireToAction[wireIndex];
        if (lastWireOfAction.get(jsIndex) === wireIndex) {
          const act = segment[jsIndex];
          executedAfter += 1;
          const entry = { kind: act.kind };
          const hasPoint = act.x !== undefined && act.x !== null && act.y !== undefined && act.y !== null;
          if (hasPoint && (act.kind === 'click' || act.kind === 'move' || act.kind === 'scroll'
            || act.kind === 'mouse_down' || act.kind === 'mouse_up')) {
            entry.point = { x: Number(act.x), y: Number(act.y), coordinateMode };
          } else if (act.kind === 'drag') {
            entry.start = { x: Number(act.startX), y: Number(act.startY), coordinateMode };
            entry.end = { x: Number(act.endX), y: Number(act.endY), coordinateMode };
          } else if (act.kind === 'type') {
            entry.mode = act.mode || 'auto';
            entry.length = String(act.text ?? '').length;
          }
          addedResults.push(entry);
        }
      }
      const mergedResults = [...resultsBefore, ...addedResults];
      if (failureWireIndex < 0) {
        if (localTakeoverEpoch !== batchTakeoverEpoch) {
          return { failure: localTakeoverSupersededResult(target.id, executedAfter, mergedResults) };
        }
        return { executed: executedAfter, results: mergedResults };
      }
      // Front-loaded validation failures may put Skipped items before the
      // actual Failed item; report the failed step itself when present.
      const explicitFailure = receipt.items.find((item) => {
        if (!item || !Number.isInteger(item.index) || wireToAction[item.index] === undefined) return false;
        const outcome = typeof item.outcome === 'string' ? item.outcome.toLowerCase() : '';
        return outcome === 'failed' || outcome === 'interrupted' || outcome === 'in_flight_unknown';
      });
      if (explicitFailure) {
        failureWireIndex = explicitFailure.index;
        failureItem = explicitFailure;
      }

      const failedJsIndex = wireToAction[failureWireIndex] ?? 0;
      const failedAct = segment[failedJsIndex] || segment[0] || { kind: 'batch' };
      const failedOutcome = typeof failureItem.outcome === 'string' ? failureItem.outcome.toLowerCase() : 'failed';
      let failureCode = failureItem.code || (failedOutcome === 'interrupted' ? 'cancelled' : 'local_action_failed');
      let failureMessage = failureItem.detail || failureItem.code || `Local driver action failed (${failureCode}).`;
      let cleanupError = cleanupAttempted && !cleanupConfirmed
        ? (receipt.cleanup?.error || 'Batch cleanup unconfirmed')
        : null;
      const failureText = `${failureItem.code || ''} ${failureItem.detail || ''}`;
      if (failureText.includes('uipi_elevated_window')) {
        failureCode = 'uipi_elevated_window';
        let uipiCleanupError = null;
        try {
          const cleanupRes = await drv.releaseAllInputs({ signal });
          if (cleanupRes === false || (cleanupRes && typeof cleanupRes === 'object' && cleanupRes.ok === false)) {
            uipiCleanupError = cleanupRes?.error || cleanupRes?.message || 'releaseAllInputs returned ok:false';
            localCleanupConfirmed = false;
          }
        } catch (cleanupErr) {
          uipiCleanupError = cleanupErr?.message || String(cleanupErr);
          localCleanupConfirmed = false;
        }
        if (uipiCleanupError) cleanupError = uipiCleanupError;
        failureMessage = `${failureMessage} Ask the user to complete this step in the elevated window, relaunch the target app without elevation, or switch focus via cua_windows.`;
      }
      if (localTakeoverEpoch !== batchTakeoverEpoch) {
        return { failure: localTakeoverSupersededResult(target.id, executedAfter, mergedResults) };
      }
      return {
        failure: {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: failureCode,
            message: failureMessage,
            targetId: target.id,
            executed: executedAfter,
            results: mergedResults,
            failedStepIndex: executedAfter,
            failedAction: failedAct.kind,
            ...(failedOutcome && failedOutcome !== 'failed'
              ? { outcome: { status: failedOutcome, ...(failureItem.code ? { code: failureItem.code } : {}), ...(failureItem.detail ? { message: failureItem.detail } : {}) } }
              : {}),
            ...(cleanupError ? { cleanupError } : {}),
          }, null, 2),
        },
      };
    }

    function resolveSerialAction(index) {
      const { actions: [resolved], lastPoint: stepPoint } = resolveActionsGeometry([rawActions[index]], geometryContext);
      if (stepPoint) lastPoint = stepPoint;
      return resolved;
    }

    for (let actionIndex = 0; actionIndex < rawActions.length; actionIndex += 1) {
      const rawAct = rawActions[actionIndex];
      if (localTakeoverEpoch !== batchTakeoverEpoch) {
        return localTakeoverSupersededResult(target.id, executed, results);
      }
      signal?.throwIfAborted?.();
      if (!overrideHumanTakeover) {
        const guard = await checkLocalTakeoverGuard({
          target,
          ledger,
          settings,
          executedCount: executed,
          signal,
        });
        if (guard.tripped) {
          return { isError: true, output: JSON.stringify(guard.payload, null, 2) };
        }
      }
      if (localTakeoverEpoch !== batchTakeoverEpoch) {
        return localTakeoverSupersededResult(target.id, executed, results);
      }

      if (canAggregateLocalBatch && isBatchableLocalAction(rawAct)) {
        let segmentEnd = actionIndex + 1;
        while (segmentEnd < rawActions.length && isBatchableLocalAction(rawActions[segmentEnd])) {
          segmentEnd += 1;
        }
        const batchRes = await runLocalBatchSegment(rawActions.slice(actionIndex, segmentEnd), executed, results);
        if (batchRes.failure) return batchRes.failure;
        executed = batchRes.executed;
        results.length = 0;
        results.push(...batchRes.results);
        actionIndex = segmentEnd - 1;
        continue;
      }

      const act = resolveSerialAction(actionIndex);
      let stepRes = null;
      try {
      switch (act.kind) {
        case 'click': {
          const pt = act.resolvedPoint;
          stepRes = await drv.mouseClick({
            screenX: pt.screenX,
            screenY: pt.screenY,
            button: act.button || 'left',
            count: act.count || 1,
            modifiers: act.modifiers || [],
          }, localWriteOpts);
          break;
        }
        case 'move': {
          const pt = act.resolvedPoint;
          stepRes = normalizeMoveDriverResult(await drv.mouseMove(pt.screenX, pt.screenY, localWriteOpts));
          break;
        }
        case 'mouse_down': {
          const pt = act.resolvedPoint;
          stepRes = await drv.mouseDown({
            hasCoords: Boolean(pt),
            screenX: pt?.screenX || 0,
            screenY: pt?.screenY || 0,
            button: act.button || 'left',
          }, localWriteOpts);
          break;
        }
        case 'mouse_up': {
          const pt = act.resolvedPoint;
          stepRes = await drv.mouseUp({
            hasCoords: Boolean(pt),
            screenX: pt?.screenX || 0,
            screenY: pt?.screenY || 0,
            button: act.button || 'left',
          }, localWriteOpts);
          break;
        }
        case 'drag': {
          stepRes = await drv.mouseDrag({
            startX: act.resolvedStart.screenX,
            startY: act.resolvedStart.screenY,
            endX: act.resolvedEnd.screenX,
            endY: act.resolvedEnd.screenY,
            button: act.button || 'left',
            durationMs: act.durationMs || 220,
          }, localWriteOpts);
          break;
        }
        case 'scroll': {
          const pt = act.resolvedPoint;
          stepRes = await drv.mouseScroll({
            screenX: pt.screenX,
            screenY: pt.screenY,
            deltaX: Number(act.deltaX) || 0,
            deltaY: Number(act.deltaY) || 0,
          }, localWriteOpts);
          break;
        }
        case 'type': {
          stepRes = await drv.typeText({
            text: act.text ?? '',
            mode: act.mode || 'auto',
            submit: Boolean(act.submit),
          }, localWriteOpts);
          break;
        }
        case 'key': {
          const chordInput = act.keys !== undefined ? act.keys : act.key;
          stepRes = await drv.keyChord(chordInput, localWriteOpts);
          break;
        }
        case 'hold_key': {
          const holdInput = act.key || (Array.isArray(act.keys) ? act.keys[0] : '');
          stepRes = await drv.holdKey(holdInput, act.durationMs || 250, localWriteOpts);
          break;
        }
        case 'wait': {
          const waitDur = resolveWaitDurationMs(act.durationMs);
          const waitSignal = signal ? AbortSignal.any([signal, batchAbortSignal]) : batchAbortSignal;
          await sleepMs(waitDur, waitSignal);
          stepRes = { blocked: false, waitedMs: waitDur };
          break;
        }
        case 'clipboard_get': {
          const clip = await drv.clipboardGet({ signal });
          if (clip && typeof clip === 'object'
            && ('ok' in clip || 'blocked' in clip || 'outcome' in clip || 'error' in clip || 'code' in clip)) {
            stepRes = clip;
          } else {
            stepRes = { ok: true, blocked: false, text: clip?.text ?? '' };
          }
          break;
        }
        case 'clipboard_set': {
          const clipSet = await drv.clipboardSet(act.text ?? '', localWriteOpts);
          if (clipSet && typeof clipSet === 'object'
            && ('ok' in clipSet || 'blocked' in clipSet || 'outcome' in clipSet || 'error' in clipSet || 'code' in clipSet)) {
            stepRes = clipSet;
          } else {
            stepRes = { ok: true, blocked: false, length: String(act.text ?? '').length };
          }
          break;
        }
        default: {
          const unsupportedErr = new Error(`Unsupported action kind: ${String(act.kind)}`);
          unsupportedErr.code = 'unsupported_action';
          throw unsupportedErr;
        }
      }
      } catch (stepError) {
        if (localTakeoverEpoch !== batchTakeoverEpoch) {
          return localTakeoverSupersededResult(target.id, executed, results);
        }
        const failure = {
          code: stepError?.code || 'local_action_failed',
          message: stepError?.message || String(stepError),
        };
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: failure.code,
            message: failure.message,
            targetId: target.id,
            executed,
            results,
            failedStepIndex: executed,
            failedAction: act.kind,
          }, null, 2),
        };
      }

      if (stepRes?.blocked && stepRes?.code === 'uipi_elevated_window') {
        let uipiCleanupError = null;
        try {
          const cleanupRes = await drv.releaseAllInputs({ signal });
          if (cleanupRes === false || (cleanupRes && typeof cleanupRes === 'object' && cleanupRes.ok === false)) {
            uipiCleanupError = cleanupRes?.error || cleanupRes?.message || 'releaseAllInputs returned ok:false';
            localCleanupConfirmed = false;
          }
        } catch (cleanupErr) {
          uipiCleanupError = cleanupErr?.message || String(cleanupErr);
          localCleanupConfirmed = false;
        }
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: 'uipi_elevated_window',
            targetId: target.id,
            executed,
            results,
            failedStepIndex: executed,
            failedAction: act.kind,
            ...(uipiCleanupError ? { cleanupError: uipiCleanupError } : {}),
            window: {
              hwnd: stepRes.hwnd,
              title: stepRes.title,
              processName: stepRes.processName,
              pid: stepRes.pid,
            },
            message: `${stepRes.message} Ask the user to complete this step in the elevated window, relaunch the target app without elevation, or switch focus via cua_windows.`,
          }, null, 2),
        };
      }

      if (isDriverStepFailure(stepRes)) {
        const failure = describeDriverStepFailure(stepRes);
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code: failure.code,
            message: failure.message,
            targetId: target.id,
            executed,
            results,
            failedStepIndex: executed,
            failedAction: act.kind,
            ...(stepRes?.blocked === true ? { blocked: true } : {}),
            ...(stepRes?.outcome !== undefined ? { outcome: stepRes.outcome } : {}),
          }, null, 2),
        };
      }

      if (stepRes?.cursor && Number.isFinite(stepRes.cursor.x) && Number.isFinite(stepRes.cursor.y)) {
        ledger.lastSyntheticCursor = {
          screenX: stepRes.cursor.x,
          screenY: stepRes.cursor.y,
          atMs: Date.now(),
        };
      }

      executed += 1;
      results.push({
        kind: act.kind,
        ...(act.resolvedPoint ? { point: { x: act.resolvedPoint.targetX, y: act.resolvedPoint.targetY, screenX: act.resolvedPoint.screenX, screenY: act.resolvedPoint.screenY } } : {}),
        ...(act.kind === 'clipboard_get' ? { text: stepRes?.text } : {}),
        ...(act.kind === 'type' ? { mode: stepRes?.mode, length: stepRes?.length } : {}),
      });
    }

    if (lastPoint) {
      ledger.lastAction = {
        kind: rawActions.at(-1)?.kind || 'act',
        normX: lastPoint.normX,
        normY: lastPoint.normY,
        startNormX: lastPoint.startNormX,
        startNormY: lastPoint.startNormY,
        atMs: Date.now(),
      };
      broadcastStreamEvent({ type: 'action', targetId: target.id, lastAction: ledger.lastAction });
    }

    const actSummary = {
      ok: true,
      targetId: target.id,
      executed,
      results,
      lastPoint,
      takeoverActive: ledger.takeoverActive,
    };

    if (!observeAfter) {
      return { output: JSON.stringify(actSummary, null, 2) };
    }

    await sleepMs(settleMs, signal);
    const postObs = await captureTargetObservation({
      targetId: target.id,
      context,
      signal,
      recordObservation: true,
    });
    return formatObservationToolOutput(postObs, { actionResult: actSummary }, context?.imageIn !== false);
  }

  async function executeWindowsTool(args = {}, context = {}) {
    const action = args?.action || 'list';
    const signal = context?.signal;
    const settings = normalizeCuaSettings(context?.settings ?? activeSettings);
    await ensureLocalDriverForSettings(settings);
    const drv = getDriver();

    if (action === 'list') {
      const res = await drv.listWindows(args?.query || '', { signal });
      return {
        output: JSON.stringify({
          ok: true,
          count: res.windows.length,
          windows: res.windows,
        }, null, 2),
      };
    }

    if (isAnyLocalTakeoverActive()) {
      return {
        isError: true,
        output: JSON.stringify({
          ok: false,
          code: 'human_takeover_active',
          action,
          targetId: selectedTargetId || 'local:primary',
          takeoverActive: true,
          controlledBy: 'human',
          localLocked: true,
          message: `Window ${action} denied: a local target is currently locked under Human Takeover.`,
        }, null, 2),
      };
    }
    if (settings.operationMode === 'background_strict') {
      return {
        isError: true,
        output: JSON.stringify({
          ok: false,
          code: 'background_strict_denied',
          action,
          targetId: selectedTargetId || 'local:primary',
          localLocked: isAnyLocalTakeoverActive(),
          message: `Window ${action} denied: operationMode is background_strict, so focusing or restoring windows is disabled.`,
        }, null, 2),
      };
    }

    const rawHandle = args?.hwnd || args?.windowId;
    if (!rawHandle || typeof rawHandle !== 'string' || !rawHandle.trim()) {
      return {
        isError: true,
        output: JSON.stringify({ ok: false, code: 'missing_hwnd', message: `${action} requires hwnd or windowId.` }),
      };
    }

    const win = action === 'focus'
      ? await drv.focusWindow(rawHandle.trim(), { signal })
      : await drv.restoreWindow(rawHandle.trim(), { signal });

    let pinnedTargetId = null;
    if (args?.pinTarget && win?.hwnd) {
      pinnedTargetId = `local:window:${win.hwnd}`;
      noteLocalLedgerKey(pinnedTargetId);
      pinnedWindows.set(pinnedTargetId, {
        hwnd: win.hwnd,
        title: win.title || win.hwnd,
        bounds: hasValidBounds(win?.bounds) ? { ...win.bounds } : null,
        scaleFactor: win.scaleFactor || 1,
        dpi: win.dpi || 96,
      });
      fastSummaryCache.at = 0;
    }

    return {
      output: JSON.stringify({
        ok: true,
        action,
        window: win,
        ...(pinnedTargetId ? { pinnedTargetId } : {}),
      }, null, 2),
    };
  }

  async function performPanelHumanAction(body = {}, context = {}, { fromHumanPanel = false } = {}) {
    const trustedHumanPanel = fromHumanPanel === true;
    const settings = normalizeCuaSettings(context?.settings ?? activeSettings);
    const earlyRequestedTargetId = typeof body.targetId === 'string' && body.targetId.trim() ? body.targetId.trim() : null;
    const earlySelectedTargetId = typeof selectedTargetId === 'string' && selectedTargetId.trim() ? selectedTargetId.trim() : '';
    const earlyTargetLooksLocal = earlyRequestedTargetId
      ? (earlyRequestedTargetId.startsWith('local:') || (knownPrimaryMonitorId && earlyRequestedTargetId === knownPrimaryMonitorId))
      : (!earlySelectedTargetId || earlySelectedTargetId.startsWith('local:') || (knownPrimaryMonitorId && earlySelectedTargetId === knownPrimaryMonitorId));
    if (earlyTargetLooksLocal && !localCleanupConfirmed) {
      const earlyTargetId = earlyRequestedTargetId || earlySelectedTargetId || 'local:primary';
      const earlyLedger = getLedgerEntry(canonicalLedgerKey(earlyTargetId, knownPrimaryMonitorId || 'local:monitor-0'));
      return localCleanupUnconfirmedResult(earlyTargetId, earlyLedger);
    }
    await ensureLocalDriverForSettings(settings);
    let target;
    let ledger;
    try {
      ({ target, ledger } = await resolveActiveTarget(body.targetId, { context, signal: context?.signal ?? null }));
    } catch (resolveError) {
      if (resolveError?.code === 'target_not_found' || resolveError?.code === 'window_enumeration_failed') {
        return {
          isError: true,
          ok: false,
          code: resolveError.code,
          message: resolveError.message,
          targetId: resolveError.targetId || body.targetId || null,
          executed: 0,
        };
      }
      throw resolveError;
    }

    if (target.kind === 'local-window'
      && (!hasValidBounds(target.bounds) || !Array.isArray(target.capabilities) || !target.capabilities.includes('click'))) {
      return {
        isError: true,
        ok: false,
        code: 'window_target_not_writable',
        executed: 0,
        targetId: target.id,
        message: `Window target "${target.id}" has no valid bounds or cannot accept coordinate input through the active driver.`,
      };
    }

    const kind = body.kind || 'click';
    let actions = [];
    if (kind === 'click') {
      actions = [{
        kind: 'click',
        x: Number(body.normX ?? body.x) || 0,
        y: Number(body.normY ?? body.y) || 0,
        button: body.button || 'left',
        count: body.count || 1,
        ...(Array.isArray(body.modifiers) && body.modifiers.length > 0 ? { modifiers: body.modifiers } : {}),
      }];
    } else if (kind === 'drag') {
      actions = [{
        kind: 'drag',
        startX: Number(body.startNormX ?? body.startX) || 0,
        startY: Number(body.startNormY ?? body.startY) || 0,
        endX: Number(body.endNormX ?? body.endX) || 0,
        endY: Number(body.endNormY ?? body.endY) || 0,
        button: body.button || 'left',
        durationMs: body.durationMs || 180,
      }];
    } else if (kind === 'scroll') {
      actions = [{
        kind: 'scroll',
        x: Number(body.normX ?? body.x ?? 500),
        y: Number(body.normY ?? body.y ?? 500),
        deltaX: Number(body.deltaX) || 0,
        deltaY: Number(body.deltaY) || 0,
      }];
    } else if (kind === 'key') {
      actions = [{
        kind: 'key',
        ...(body.keys !== undefined ? { keys: body.keys } : { key: String(body.key || '') }),
      }];
    } else if (kind === 'paste') {
      actions = [{
        kind: 'type',
        text: String(body.text || ''),
        mode: 'clipboard',
        submit: Boolean(body.submit),
      }];
    } else if (kind === 'type') {
      actions = [{
        kind: 'type',
        text: String(body.text || ''),
        mode: body.mode || 'auto',
        submit: Boolean(body.submit),
      }];
    } else if (kind === 'move') {
      actions = [{
        kind: 'move',
        x: Number(body.normX ?? body.x) || 0,
        y: Number(body.normY ?? body.y) || 0,
      }];
    } else {
      return {
        ok: false,
        code: 'invalid_action',
        message: `Unsupported panel action kind: ${String(kind)}`,
        targetId: target.id,
        takeoverActive: ledger.takeoverActive,
        controlledBy: ledger.controlledBy,
      };
    }

    if (!target._provider && !trustedHumanPanel && (ledger.takeoverActive || isAnyLocalTakeoverActive())) {
      return {
        ok: false,
        code: 'human_takeover_active',
        message: `Panel input on local target "${target.id}" was rejected because Human Takeover is active and the caller is not a trusted panel.`,
        targetId: target.id,
        takeoverActive: true,
        controlledBy: ledger.takeoverActive ? (ledger.controlledBy || 'human') : 'human',
        lastAction: ledger.lastAction || null,
      };
    }

    if (!target._provider && !localCleanupConfirmed) {
      return localCleanupUnconfirmedResult(target.id, ledger);
    }

    if (!ledger.takeoverActive) {
      const takeoverRes = await applyTakeoverAction({
        targetId: target.id,
        takeoverActive: true,
        reason: 'Interactive input from Computer Preview',
      }, context, { fromHumanPanel: trustedHumanPanel });
      if (takeoverRes.isError) {
        const parsed = JSON.parse(takeoverRes.output);
        if (!target._provider) {
          return localCleanupUnconfirmedResult(target.id, ledger);
        }
        return {
          ...parsed,
          ok: false,
          targetId: target.id,
          takeoverActive: ledger.takeoverActive,
          controlledBy: ledger.controlledBy,
        };
      }
      if (!target._provider && !localCleanupConfirmed) {
        return localCleanupUnconfirmedResult(target.id, ledger);
      }
    }

    const logicalSize = { width: target.dimensions.width, height: target.dimensions.height };
    const targetOrigin = target._provider ? { x: 0, y: 0 } : { x: target.bounds.x, y: target.bounds.y };
    const { actions: resolved, lastPoint } = resolveActionsGeometry(actions, {
      coordinateMode: 'normalized_1000',
      zoomRelative: false,
      logicalSize,
      targetOrigin,
    });

    if (target._provider) {
      let remoteRes;
      const remotePanelBody = {
        targetId: target.id,
        coordinateMode: 'normalized_1000',
        actions,
        overrideHumanTakeover: trustedHumanPanel,
      };
      try {
        remoteRes = await actProviderTarget(
          target._provider,
          remotePanelBody,
          buildRemoteActOptions({
            target,
            requestBody: remotePanelBody,
            fromHumanPanel: trustedHumanPanel,
            signal: context?.signal,
            settings,
            ledger,
          }),
        );
      } catch (err) {
        return {
          ok: false,
          code: normalizeRemoteProviderErrorCode(err),
          message: err?.message || 'Remote provider action failed.',
          ...(err?.name ? { errorName: err.name } : {}),
          ...(Number.isInteger(err?.status) ? { httpStatus: err.status } : {}),
          ...(err?.remoteRequestSent !== undefined ? { remoteRequestSent: Boolean(err.remoteRequestSent) } : {}),
          ...(err?.remoteOutcomePending ? { remoteOutcomePending: true } : {}),
          ...(err?.domainLockHeldUntilSettled ? { domainLockHeldUntilSettled: true } : {}),
          targetId: target.id,
          takeoverActive: ledger.takeoverActive,
          controlledBy: ledger.controlledBy,
        };
      }
      const failedStep = Array.isArray(remoteRes?.results)
        ? remoteRes.results.find((r) => r?.ok === false)
        : null;
      if (!remoteRes || remoteRes.ok === false || failedStep) {
        return {
          ok: false,
          code: remoteRes?.code || failedStep?.code || 'provider_action_failed',
          message: remoteRes?.message || remoteRes?.error || failedStep?.message || failedStep?.error || 'Remote provider action failed.',
          ...(Number.isInteger(remoteRes?.httpStatus) ? { httpStatus: remoteRes.httpStatus } : {}),
          targetId: target.id,
          takeoverActive: ledger.takeoverActive,
          controlledBy: ledger.controlledBy,
          ...(remoteRes?.executed !== undefined ? { executed: remoteRes.executed } : {}),
          ...(Array.isArray(remoteRes?.results) ? { results: remoteRes.results } : {}),
        };
      }
    } else {
      const drv = getDriver();
      const writeOpts = {
        signal: context?.signal,
        ...(trustedHumanPanel ? { fromHumanPanel: true } : {}),
      };
      for (const act of resolved) {
        let stepRes = null;
        try {
          if (act.kind === 'click') {
            stepRes = await drv.mouseClick({
              screenX: act.resolvedPoint.screenX,
              screenY: act.resolvedPoint.screenY,
              button: act.button,
              count: act.count,
              modifiers: act.modifiers || [],
            }, writeOpts);
          } else if (act.kind === 'drag') {
            stepRes = await drv.mouseDrag({
              startX: act.resolvedStart.screenX,
              startY: act.resolvedStart.screenY,
              endX: act.resolvedEnd.screenX,
              endY: act.resolvedEnd.screenY,
              button: act.button,
              durationMs: act.durationMs,
            }, writeOpts);
          } else if (act.kind === 'scroll') {
            stepRes = await drv.mouseScroll({
              screenX: act.resolvedPoint.screenX,
              screenY: act.resolvedPoint.screenY,
              deltaX: act.deltaX,
              deltaY: act.deltaY,
            }, writeOpts);
          } else if (act.kind === 'move') {
            stepRes = normalizeMoveDriverResult(await drv.mouseMove(act.resolvedPoint.screenX, act.resolvedPoint.screenY, writeOpts));
          } else if (act.kind === 'key') {
            stepRes = await drv.keyChord(act.keys !== undefined ? act.keys : act.key, writeOpts);
          } else if (act.kind === 'type') {
            stepRes = await drv.typeText({ text: act.text, mode: act.mode || 'auto', submit: act.submit }, writeOpts);
          }
        } catch (stepError) {
          return {
            ok: false,
            code: stepError?.code || 'local_action_failed',
            message: stepError?.message || String(stepError),
            targetId: target.id,
            takeoverActive: ledger.takeoverActive,
            controlledBy: ledger.controlledBy,
          };
        }
        if (isDriverStepFailure(stepRes)) {
          if (stepRes?.blocked === true && stepRes?.code === 'uipi_elevated_window') {
            try {
              const cleanupRes = await drv.releaseAllInputs();
              if (cleanupRes === false || (cleanupRes && typeof cleanupRes === 'object' && cleanupRes.ok === false)) {
                ledger.lastTakeoverSignalError = cleanupRes?.error || cleanupRes?.message || 'releaseAllInputs returned ok:false';
                localCleanupConfirmed = false;
              }
            } catch (cleanupErr) {
              ledger.lastTakeoverSignalError = cleanupErr?.message || String(cleanupErr);
              localCleanupConfirmed = false;
            }
          }
          const failure = describeDriverStepFailure(stepRes, 'action_blocked');
          return {
            ok: false,
            code: failure.code,
            message: failure.message,
            targetId: target.id,
            takeoverActive: ledger.takeoverActive,
            controlledBy: ledger.controlledBy,
            ...(stepRes?.outcome !== undefined ? { outcome: stepRes.outcome } : {}),
          };
        }
      }
    }

    if (lastPoint) {
      ledger.lastAction = {
        kind,
        normX: lastPoint.normX,
        normY: lastPoint.normY,
        startNormX: lastPoint.startNormX,
        startNormY: lastPoint.startNormY,
        atMs: Date.now(),
      };
      broadcastStreamEvent({ type: 'action', targetId: target.id, lastAction: ledger.lastAction });
    }
    for (const sub of liveStreamSubscribers) {
      try {
        sub.nudgeFrame?.(target.id);
      } catch {}
    }

    return {
      ok: true,
      targetId: target.id,
      takeoverActive: ledger.takeoverActive,
      controlledBy: ledger.controlledBy,
      lastAction: ledger.lastAction,
    };
  }

  async function handlePanelRequest(action, args = {}, context = {}, options = {}) {
    const rawBody = args && typeof args === 'object' ? args : {};
    const {
      fromHumanPanel: _ignoredFromHumanPanelClaim,
      overrideHumanTakeover: _ignoredOverrideHumanTakeoverClaim,
      humanPanelToken: _ignoredHumanPanelTokenClaim,
      ...body
    } = rawBody;
    const fromHumanPanel = options?.fromHumanPanel === true;
    if (context?.settings) {
      rawActiveSettings = context.settings;
      activeSettings = normalizeCuaSettings(context.settings);
    }

    if (action === 'state') {
      const stateSettings = normalizeCuaSettings(context?.settings ?? activeSettings);
      const stateDriver = await ensureLocalDriverForSettings(stateSettings);
      const inv = await collectAllTargets({
        context,
        fast: Boolean(body.fast),
        providerTimeoutMs: FAST_PROVIDER_TARGETS_TIMEOUT_MS,
      });
      const activeTarget = inv.targets.find((t) => t.id === inv.selectedTargetId) || inv.targets[0];
      const ledger = activeTarget ? getLedgerEntry(canonicalLedgerKey(activeTarget.id, inv.primaryMonitorId)) : null;
      const fallbackCoexistence = {
        operationMode: stateSettings.operationMode,
        autoYield: stateSettings.autoYield,
        takeoverThresholdPx: stateSettings.effectiveTakeoverThresholdPx,
      };
      const buildStatusFailure = (message) => ({
        ok: false,
        code: 'driver_status_failed',
        message,
        driverBackend: getDriverBackend(),
        coexistence: null,
        selectedTargetId: inv.selectedTargetId,
        targets: inv.targets.map(stripInternalTargetFields),
        providers: inv.providers,
        virtualScreen: inv.virtualScreen,
        takeoverActive: Boolean(ledger?.takeoverActive),
        controlledBy: ledger?.controlledBy || 'agent',
        takeoverReason: ledger?.takeoverReason || null,
        sessionState: null,
        lastAction: ledger?.lastAction || null,
      });
      let coexistence = { ...fallbackCoexistence };
      let coreSessionState = null;
      if (typeof stateDriver?.status === 'function') {
        let statusResult;
        try {
          statusResult = await stateDriver.status({ signal: context?.signal });
        } catch (statusError) {
          return buildStatusFailure(statusError?.message || String(statusError));
        }
        if (!statusResult || typeof statusResult !== 'object' || statusResult.ok === false) {
          return buildStatusFailure(statusResult?.message || statusResult?.error || 'driver status unavailable');
        }
        const co = statusResult?.coexistence && typeof statusResult.coexistence === 'object'
          ? statusResult.coexistence
          : statusResult;
        const rawMode = co?.operation_mode ?? co?.operationMode;
        if (['preferred', 'background_strict', 'foreground', 'isolated'].includes(rawMode)) {
          coexistence.operationMode = rawMode;
        }
        const rawAutoYield = co?.auto_yield ?? co?.autoYield;
        if (typeof rawAutoYield === 'boolean') {
          coexistence.autoYield = rawAutoYield;
        }
        const rawThreshold = Number(co?.deadband_px ?? co?.deadbandPx ?? co?.takeoverThresholdPx ?? co?.takeover_threshold_px);
        if (Number.isFinite(rawThreshold)) {
          coexistence.takeoverThresholdPx = Math.max(0, Math.round(rawThreshold));
        }
        coreSessionState = extractCoreSessionState(statusResult);
        if (CORE_STOPPED_STATES.has(coreSessionState)) {
          markLocalTakeoverLocked({
            reason: 'Core session stopped',
            targetId: activeTarget?.id || null,
            ledger: activeTarget && !activeTarget._provider ? ledger : null,
          });
        }
      }
      const coreStopped = CORE_STOPPED_STATES.has(coreSessionState);
      const takeoverActive = Boolean(ledger?.takeoverActive || coreStopped);
      return {
        ok: true,
        selectedTargetId: inv.selectedTargetId,
        targets: overlayLiveLedger(inv).targets.map(stripInternalTargetFields),
        providers: inv.providers,
        virtualScreen: inv.virtualScreen,
        takeoverActive,
        controlledBy: takeoverActive ? 'human' : (ledger?.controlledBy || 'agent'),
        takeoverReason: ledger?.takeoverReason || (coreStopped ? 'Core session stopped' : null),
        coexistence,
        driverBackend: getDriverBackend(),
        sessionState: coreSessionState,
        lastAction: ledger?.lastAction || null,
      };
    }

    if (action === 'select') {
      const res = await executeTargetsTool({
        action: 'select',
        targetId: body.targetId,
        fast: body.fast !== false,
      }, context);
      return JSON.parse(res.output);
    }

    if (action === 'takeover') {
      const nextActive = Boolean(body.active ?? body.takeoverActive);
      const res = await applyTakeoverAction({
        targetId: body.targetId,
        takeoverActive: nextActive,
        reason: body.reason || (nextActive ? 'Locked from Computer Preview' : null),
        ...(body.retryCleanup === true ? { retryCleanup: true } : {}),
      }, context, { fromHumanPanel });
      return JSON.parse(res.output);
    }

    if (action === 'frame') {
      let obs;
      try {
        obs = await captureTargetObservation({
          targetId: body.targetId,
          maxWidth: body.maxWidth || 1280,
          maxHeight: body.maxHeight || 900,
          overlay: 'none',
          context,
          recordObservation: false,
          fastTargetLookup: true,
        });
      } catch (frameError) {
        return {
          ok: false,
          code: frameError?.code || 'frame_failed',
          message: frameError?.message || String(frameError),
          ...(body.targetId ? { targetId: body.targetId } : {}),
          ...(frameError?.capability ? { capability: frameError.capability } : {}),
        };
      }
      const cursorNorm = obs.cursor && obs.logicalSize
        ? targetPixelsToNormalized1000(
            obs.cursor.x - (obs.targetOrigin?.x || 0),
            obs.cursor.y - (obs.targetOrigin?.y || 0),
            obs.logicalSize,
          )
        : null;
      const inv = fastSummaryCache.value || await collectAllTargets({ context, fast: true });
      const ledger = getLedgerEntry(canonicalLedgerKey(obs.targetId, inv.primaryMonitorId));
      return {
        ok: true,
        targetId: obs.targetId,
        dataUrl: `data:image/png;base64,${obs.imageBase64}`,
        imageSize: obs.imageSize,
        logicalSize: obs.logicalSize,
        cursorNorm,
        foregroundWindow: obs.foregroundWindow,
        takeoverActive: ledger.takeoverActive,
        controlledBy: ledger.controlledBy,
        lastAction: ledger.lastAction,
        capturedAtMs: obs.capturedAtMs,
      };
    }

    if (action === 'action') {
      try {
        return await performPanelHumanAction(body, context, { fromHumanPanel });
      } catch (actionError) {
        return {
          ok: false,
          code: actionError?.code || 'panel_action_failed',
          message: actionError?.message || String(actionError),
          ...(body.targetId ? { targetId: body.targetId } : {}),
        };
      }
    }

    if (action === 'windows') {
      const res = await executeWindowsTool(body, context);
      return JSON.parse(res.output);
    }

    return { ok: false, error: `Unsupported CUA panel action: ${String(action)}` };
  }

  async function openPanelStream(stream, args = {}, session, context = {}) {
    if (stream !== 'screen') {
      throw new Error(`Unsupported CUA panel stream: ${String(stream)}`);
    }
    const body = args && typeof args === 'object' ? args : {};
    let currentTargetId = body.targetId || selectedTargetId || 'local:primary';
    const maxWidth = Math.min(2560, Math.max(480, Math.round(Number(body.maxWidth) || 1280)));
    const intervalMs = Math.min(2000, Math.max(50, Math.round(1000 / (Number(body.fps) || 16))));

    const { target, ledger } = await resolveActiveTarget(currentTargetId, {
      context,
      signal: session.signal,
      fast: true,
    });
    const initialStreamGateError = buildStreamTargetGateError(target);
    if (initialStreamGateError) throw initialStreamGateError;
    currentTargetId = target.id;

    let closed = false;
    let paused = false;
    let seq = 0;
    let inFlight = false;
    let loopTimer = null;
    let loopScheduledAtMs = 0;
    let lastSentFrameHash = null;
    let lastSentTargetId = null;
    let lastSentImageSize = null;
    let lastSentLogicalSize = null;
    let lastSentTakeoverActive = null;
    let lastSentControlledBy = null;
    let lastMetaSentAtMs = 0;
    let forceFrame = true;
    const useEpochHeader = body.headerFormat === 'epoch-u32-v2'
      || body.epoch !== undefined
      || body.switchEpoch !== undefined;
    let targetEpoch = normalizeStreamEpoch(body.epoch ?? body.switchEpoch) ?? 0;
    let pendingNudgeSeq = 0;
    let satisfiedNudgeSeq = 0;
    let activeCaptureAbort = null;
    let selectTargetSeq = 0;
    let selectionRevision = 0;

    function scheduleNextFrame(delayMs) {
      if (closed || paused || session.signal?.aborted) return;
      if (loopTimer) {
        clearTimeout(loopTimer);
        loopTimer = null;
        loopScheduledAtMs = 0;
      }
      const clampedDelay = Math.max(0, Math.round(delayMs));
      loopScheduledAtMs = Date.now() + clampedDelay;
      loopTimer = setTimeout(() => {
        loopTimer = null;
        loopScheduledAtMs = 0;
        void pushFrameOnce();
      }, clampedDelay);
      loopTimer.unref?.();
    }

    const subscriber = {
      sendMeta(meta) {
        if (closed) return;
        session.sendText(meta);
      },
      nudgeFrame(targetId) {
        if (closed || (targetId && targetId !== currentTargetId)) return;
        pendingNudgeSeq += 1;
        if (!inFlight && !paused) {
          if (!loopTimer || loopScheduledAtMs > Date.now() + 16) {
            scheduleNextFrame(16);
          }
        }
      },
    };
    liveStreamSubscribers.add(subscriber);

    async function pushFrameOnce() {
      if (closed || paused || inFlight || session.signal?.aborted) return;
      if (typeof session.bufferedAmount === 'function' && session.bufferedAmount() > 1.5 * 1024 * 1024) {
        scheduleNextFrame(intervalMs * 2);
        return;
      }
      inFlight = true;
      const frameTargetId = currentTargetId;
      const epochAtStart = targetEpoch;
      const nudgeSeqAtStart = pendingNudgeSeq;
      const forceAtStart = forceFrame || nudgeSeqAtStart > satisfiedNudgeSeq;
      const selectionRevisionAtStart = selectionRevision;
      let captureSucceeded = false;
      const captureAbort = new AbortController();
      activeCaptureAbort = captureAbort;
      const captureSignal = session.signal
        ? AbortSignal.any([session.signal, captureAbort.signal])
        : captureAbort.signal;

      try {
        const obs = await captureTargetObservation({
          targetId: frameTargetId,
          maxWidth,
          maxHeight: 1080,
          overlay: 'none',
          format: 'jpeg',
          quality: 82,
          context,
          signal: captureSignal,
          localSignal: session.signal,
          recordObservation: false,
          fastTargetLookup: true,
        });
        if (closed || session.signal?.aborted || captureAbort.signal.aborted) return;
        if (frameTargetId !== currentTargetId || targetEpoch !== epochAtStart || selectionRevision !== selectionRevisionAtStart) return;
        captureSucceeded = true;

        const frameBytes = Buffer.from(obs.imageBase64, 'base64');
        const isJpeg = obs.mimeType === 'image/jpeg'
          || (frameBytes.length >= 2 && frameBytes[0] === 0xff && frameBytes[1] === 0xd8);
        const frameKind = isJpeg ? STREAM_JPEG_KIND : STREAM_PNG_KIND;
        const frameHash = createHash('sha256').update(frameBytes).digest('hex');
        const takeoverActive = Boolean(obs.takeoverActive);
        const controlledBy = obs.controlledBy || (takeoverActive ? 'human' : 'agent');

        const targetChanged = obs.targetId !== lastSentTargetId;
        const sizeChanged = !lastSentImageSize
          || lastSentImageSize.width !== obs.imageSize?.width
          || lastSentImageSize.height !== obs.imageSize?.height
          || !lastSentLogicalSize
          || lastSentLogicalSize.width !== obs.logicalSize?.width
          || lastSentLogicalSize.height !== obs.logicalSize?.height;
        const takeoverChanged = lastSentTakeoverActive !== takeoverActive
          || lastSentControlledBy !== controlledBy;
        const shouldSendBinary = forceAtStart || targetChanged || sizeChanged || takeoverChanged || frameHash !== lastSentFrameHash;

        const cursorNorm = obs.cursor && obs.logicalSize
          ? targetPixelsToNormalized1000(
              obs.cursor.x - (obs.targetOrigin?.x || 0),
              obs.cursor.y - (obs.targetOrigin?.y || 0),
              obs.logicalSize,
            )
          : null;

        const frameMeta = {
          type: 'frameMeta',
          targetId: obs.targetId,
          epoch: epochAtStart,
          mimeType: isJpeg ? 'image/jpeg' : 'image/png',
          logicalSize: obs.logicalSize,
          imageSize: obs.imageSize,
          cursorNorm,
          foregroundWindow: obs.foregroundWindow ? { title: obs.foregroundWindow.title, processName: obs.foregroundWindow.processName } : null,
          takeoverActive,
          controlledBy,
        };

        const nowMs = Date.now();
        if (shouldSendBinary) {
          const frameSeq = ++seq;
          const packet = packStreamFrame({
            kind: frameKind,
            width: obs.imageSize.width,
            height: obs.imageSize.height,
            seq: frameSeq,
            ...(useEpochHeader ? { headerFormat: 'epoch-u32-v2', epoch: epochAtStart } : { headerFormat: 'v1' }),
            timestampMs: obs.capturedAtMs,
            bytes: frameBytes,
          });
          session.sendBinary(packet);
          session.sendText({ ...frameMeta, seq: frameSeq });
          lastMetaSentAtMs = nowMs;
          lastSentFrameHash = frameHash;
          lastSentTargetId = obs.targetId;
          lastSentImageSize = obs.imageSize ? { width: obs.imageSize.width, height: obs.imageSize.height } : null;
          lastSentLogicalSize = obs.logicalSize ? { width: obs.logicalSize.width, height: obs.logicalSize.height } : null;
          lastSentTakeoverActive = takeoverActive;
          lastSentControlledBy = controlledBy;
          if (pendingNudgeSeq === nudgeSeqAtStart) {
            satisfiedNudgeSeq = nudgeSeqAtStart;
            forceFrame = false;
          } else {
            satisfiedNudgeSeq = Math.max(satisfiedNudgeSeq, nudgeSeqAtStart);
            forceFrame = true;
          }
        } else if (nowMs - lastMetaSentAtMs >= streamHeartbeatMs) {
          session.sendText({ ...frameMeta, unchanged: true });
          lastMetaSentAtMs = nowMs;
        }
      } catch {
        if (!captureAbort.signal.aborted && !session.signal?.aborted) {
          fastSummaryCache.at = 0;
        }
      } finally {
        if (activeCaptureAbort === captureAbort) {
          activeCaptureAbort = null;
        }
        if (targetEpoch === epochAtStart && selectionRevision === selectionRevisionAtStart) {
          inFlight = false;
          if (!closed && !paused && !session.signal?.aborted) {
            const hasPendingNudge = pendingNudgeSeq > satisfiedNudgeSeq;
            const nextDelay = captureSucceeded && hasPendingNudge ? 16 : intervalMs;
            scheduleNextFrame(nextDelay);
          }
        }
      }
    }

    const cleanup = () => {
      if (closed) return;
      closed = true;
      if (activeCaptureAbort) {
        try { activeCaptureAbort.abort(new Error('Stream closed')); } catch {}
        activeCaptureAbort = null;
      }
      if (loopTimer) {
        clearTimeout(loopTimer);
        loopTimer = null;
      }
      liveStreamSubscribers.delete(subscriber);
    };

    function commitStreamTarget(nextId, requestedEpoch) {
      const nextEpoch = requestedEpoch !== null && requestedEpoch > targetEpoch
        ? requestedEpoch
        : ((targetEpoch + 1) >>> 0);
      currentTargetId = nextId;
      selectedTargetId = nextId;
      selectionLoadedFromDisk = true;
      if (fastSummaryCache.value) {
        fastSummaryCache.value = { ...fastSummaryCache.value, selectedTargetId: nextId };
      }
      void persistSelectedTarget(nextId, context);
      targetEpoch = nextEpoch;
      satisfiedNudgeSeq = pendingNudgeSeq;
      lastSentFrameHash = null;
      forceFrame = true;
      if (activeCaptureAbort) {
        try { activeCaptureAbort.abort(new Error('Target switched')); } catch {}
        activeCaptureAbort = null;
      }
      inFlight = false;
      if (!closed && !paused) {
        scheduleNextFrame(0);
      }
    }

    session.signal?.addEventListener?.('abort', cleanup, { once: true });

    scheduleNextFrame(0);

    return {
      result: {
        protocol: 'kiki-cua-png-stream-v1',
        ...(useEpochHeader ? { headerFormat: 'epoch-u32-v2' } : {}),
        targetId: currentTargetId,
        epoch: targetEpoch,
        width: target.dimensions.width,
        height: target.dimensions.height,
        scaleFactor: target.dimensions.scaleFactor || 1,
        takeoverActive: ledger.takeoverActive,
        controlledBy: ledger.controlledBy,
      },
      onText(rawText) {
        try {
          const msg = typeof rawText === 'string' ? JSON.parse(rawText) : rawText;
          if (msg?.type === 'selectTarget' && typeof msg.targetId === 'string' && msg.targetId.trim()) {
            const nextId = msg.targetId.trim();
            const requestedEpoch = normalizeStreamEpoch(msg.epoch ?? msg.switchEpoch);
            const cachedTarget = (fastSummaryCache.value?.targets || []).find((t) => t.id === nextId) || null;
            if (cachedTarget && !nextId.startsWith('local:window:')) {
              const targetGateError = buildStreamTargetGateError(cachedTarget);
              if (targetGateError) {
                session.sendText({
                  type: 'streamError',
                  ok: false,
                  targetId: nextId,
                  code: targetGateError.code,
                  message: targetGateError.message,
                });
                return;
              }
              selectTargetSeq += 1;
              selectionRevision += 1;
              commitStreamTarget(nextId, requestedEpoch);
            } else {
              selectionRevision += 1;
              const selectionRevisionAtStart = selectionRevision;
              const selectionSeq = ++selectTargetSeq;
              if (activeCaptureAbort) {
                try { activeCaptureAbort.abort(new Error('Target switched')); } catch {}
                activeCaptureAbort = null;
              }
              if (loopTimer) {
                clearTimeout(loopTimer);
                loopTimer = null;
                loopScheduledAtMs = 0;
              }
              inFlight = false;
              void (async () => {
                let resolved;
                try {
                  resolved = await resolveActiveTarget(nextId, { context, signal: session.signal, fast: true });
                } catch (resolveError) {
                  if (!closed && selectionSeq === selectTargetSeq && selectionRevision === selectionRevisionAtStart) {
                    session.sendText({
                      type: 'streamError',
                      ok: false,
                      targetId: nextId,
                      code: resolveError?.code || 'stream_target_unavailable',
                      message: resolveError?.message || String(resolveError),
                    });
                  }
                  return;
                }
                if (closed || selectionSeq !== selectTargetSeq || selectionRevision !== selectionRevisionAtStart) return;
                const nextTarget = resolved.target;
                const targetGateError = buildStreamTargetGateError(nextTarget);
                if (targetGateError) {
                  session.sendText({
                    type: 'streamError',
                    ok: false,
                    targetId: nextTarget.id || nextId,
                    code: targetGateError.code,
                    message: targetGateError.message,
                  });
                  return;
                }
                commitStreamTarget(nextTarget.id, requestedEpoch);
              })();
            }
          } else if (msg?.type === 'setPaused') {
            const nextPaused = Boolean(msg.paused);
            if (paused !== nextPaused) {
              paused = nextPaused;
              if (paused) {
                if (loopTimer) {
                  clearTimeout(loopTimer);
                  loopTimer = null;
                }
              } else if (!closed) {
                forceFrame = true;
                scheduleNextFrame(0);
              }
            }
          } else if (msg?.type === 'nudgeFrame') {
            subscriber.nudgeFrame(currentTargetId);
          } else if (msg?.type === 'humanAction') {
            const { fromHumanPanel: _ignoredFlag, overrideHumanTakeover: _ignoredOverride, ...actionPayload } = msg;
            const actionEpoch = targetEpoch;
            const actionTargetId = currentTargetId;
            const actionKind = actionPayload.kind || 'click';
            void performPanelHumanAction({ ...actionPayload, targetId: actionTargetId }, context, { fromHumanPanel: true })
              .then((res) => {
                if (closed) return;
                if (res && res.ok === false) {
                  session.sendText({
                    type: 'actionError',
                    ok: false,
                    targetId: res.targetId || actionTargetId,
                    epoch: actionEpoch,
                    kind: actionKind,
                    code: res.code || 'action_failed',
                    message: res.message || res.error || 'Input failed',
                    ...(res.executed !== undefined ? { executed: res.executed } : {}),
                    ...(Array.isArray(res.results) ? { results: res.results } : {}),
                    ...(Number.isInteger(res.httpStatus) ? { httpStatus: res.httpStatus } : {}),
                  });
                } else if (res && res.ok === true) {
                  session.sendText({
                    type: 'actionResult',
                    ok: true,
                    targetId: res.targetId || actionTargetId,
                    epoch: actionEpoch,
                    kind: actionKind,
                    ...(actionKind === 'paste' ? { length: String(actionPayload.text || '').length } : {}),
                  });
                }
              })
              .catch((err) => {
                if (!closed) {
                  session.sendText({
                    type: 'actionError',
                    ok: false,
                    targetId: actionTargetId,
                    epoch: actionEpoch,
                    kind: actionKind,
                    code: err?.code || 'action_failed',
                    message: err?.message || 'Input failed',
                  });
                }
              });
          }
        } catch {}
      },
      onClose() {
        cleanup();
      },
    };
  }

  async function activate(appContext = {}) {
    if (appContext.dataDir) activeDataDir = appContext.dataDir;
    if (appContext.settings) {
      rawActiveSettings = appContext.settings;
      activeSettings = normalizeCuaSettings(appContext.settings);
    }
    await ensureLocalDriverForSettings(activeSettings);
    await ensureSelectionLoaded({ kikiHome: appContext.userHome ? path.join(appContext.userHome, '.kiki') : undefined });
    appContext.signal?.addEventListener?.('abort', () => {
      void dispose();
    }, { once: true });
    return { ok: true };
  }

  async function dispose() {
    for (const sub of liveStreamSubscribers) {
      try { sub.sendMeta({ type: 'closing' }); } catch {}
    }
    liveStreamSubscribers.clear();
    for (const entry of [...remoteLeaseReleaseTimers]) {
      try {
        await entry.release();
      } catch (err) {
        void err;
      }
    }
    for (const entry of [...remoteLeaseReleaseTimers]) {
      if (entry.timer) clearTimeout(entry.timer);
      remoteLeaseReleaseTimers.delete(entry);
    }
    if (driver) {
      const d = driver;
      driver = null;
      activeDriverSelection = null;
      activeDriverKind = null;
      await d.dispose();
    }
  }

  return {
    activate,
    dispose,
    peekTargets,
    collectAllTargets,
    captureTargetObservation,
    switchLocalDriver,
    getLocalDriverBackend: getDriverBackend,
    executeTool(name, rawArgs, context) {
      const args = sanitizeAgentToolArgs(rawArgs);
      if (name === 'cua_targets') return executeTargetsTool(args, context);
      if (name === 'cua_observe') return executeObserveTool(args, context);
      if (name === 'cua_act') return executeActTool(args, context);
      if (name === 'cua_windows') return executeWindowsTool(args, context);
      return Promise.resolve({ isError: true, output: `Unknown CUA tool: ${String(name)}` });
    },
    handlePanelRequest,
    openPanelStream,
  };
}
