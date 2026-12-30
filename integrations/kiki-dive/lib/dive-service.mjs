import { createHash, randomUUID } from 'node:crypto';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {
  assertCoordinateMode,
  resolveZoomCropBounds,
  targetPixelsToNormalized1000,
} from './coordinates.mjs';
import {
  DRIVER_BACKENDS,
  normalizeDiveSettings,
  validateDiveRunArgs,
  validateOperatorControlArgs,
} from './definitions.mjs';
import {
  buildBindingFromTargetRecord,
  canonicalizeTargetKey,
  compareProtocolU64,
  decodeProtocolU64,
  encodeActionStepsToRust,
  encodeDecimalIntString,
  encodeJsonSafeInt,
  encodeObserveOptionsToRust,
  encodeScreenOfferToRust,
  jsonSafeClone,
  projectSnapshotToLegacyInventory,
  toRustCoordinateMode,
  toWireU64,
} from './device-runtime-adapter.mjs';
import {
  attachManagedDiveDaemonLease,
  createOperatorMcpPool,
  ensureDiveDaemonStarted,
  queryActiveOperatorSessions,
  queryDiveCliTargets,
  queryDiveDaemonStatus,
  redactOperatorDiagnosticText,
  resolveOperatorCliBinary,
  resolveOperatorIpcEndpoint,
  runDiveCli,
  runOperatorContract,
  runOperatorControl,
  runOperatorControlV2,
  runOperatorV2,
  startManagedDiveDaemonWithLease,
} from './dive-cli.mjs';
import { applyGridOverlayToPng, parsePngDimensions } from './png-utils.mjs';
import {
  discoverCuaProviders,
  fetchProviderTargets,
  observeProviderTarget,
  resolveCuaProviderBusDir,
} from './provider-bus.mjs';
import { createRustBridge, probeRustBridgeBinary } from './rust-bridge.mjs';
import { createUnixDriver } from './unix-driver.mjs';
import { createWin32Bridge } from './win32-bridge.mjs';

export const STREAM_FRAME_MAGIC = 0x4b;
export const STREAM_PNG_KIND = 0x02;
export const STREAM_JPEG_KIND = 0x03;
export const STREAM_HEADER_BYTES = 16;
const DEFAULT_ACT_SETTLE_MS = 180;
const DEFAULT_FAST_TARGETS_CACHE_TTL_MS = 5_000;
const DEFAULT_STALE_TARGETS_CACHE_TTL_MS = 60_000;
const FAST_PROVIDER_TARGETS_TIMEOUT_MS = 1_200;
const DEFAULT_STREAM_META_HEARTBEAT_MS = 2_000;
const RUST_BRIDGE_DEFAULT_CAPABILITIES = Object.freeze([
  'screenshot', 'zoom', 'grid', 'windows_list',
]);
const LEGACY_DEFAULT_CAPABILITIES = Object.freeze([
  'screenshot', 'zoom', 'grid', 'som', 'windows',
]);
const WINDOW_COORDINATE_CAPABILITIES = new Set([
  'screenshot', 'zoom', 'grid', 'som',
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

function filterWindowCapabilities(driverCapabilities, { rustBridge = false, bounds = null } = {}) {
  const base = driverCapabilities.filter((cap) => cap !== 'windows');
  if (rustBridge || !hasValidBounds(bounds)) {
    return base.filter((cap) => !WINDOW_COORDINATE_CAPABILITIES.has(cap));
  }
  return base;
}

function stripDesktopErrorPrefix(message) {
  const raw = typeof message === 'string' ? message : String(message ?? '');
  const stripped = raw.replace(/^desktop error:\s*/i, '').trim();
  return stripped || raw.trim() || 'Operation failed.';
}

function formatErrorPayload({ code = 'tool_error', message = 'Operation failed.', ...extra } = {}) {
  const cleanMessage = stripDesktopErrorPrefix(message);
  return {
    ok: false,
    code,
    message: cleanMessage,
    error: cleanMessage,
    ...extra,
  };
}

function normalizeWindowRecord(win, fallbackHwnd = '') {
  if (!win || typeof win !== 'object') return null;
  const rawHwnd = win.hwnd ?? win.windowId ?? fallbackHwnd;
  const hwnd = rawHwnd !== undefined && rawHwnd !== null ? String(rawHwnd) : '';
  const hasDpi = win.dpi !== undefined && win.dpi !== null && Number.isFinite(Number(win.dpi)) && Number(win.dpi) > 0;
  const dpi = hasDpi ? Number(win.dpi) : null;
  const hasScale = win.scaleFactor !== undefined && win.scaleFactor !== null && Number.isFinite(Number(win.scaleFactor)) && Number(win.scaleFactor) > 0;
  const scaleFactor = hasScale
    ? Number(win.scaleFactor)
    : (dpi !== null ? Number((dpi / 96).toFixed(2)) : null);
  const hasProcessId = win.processId !== undefined && win.processId !== null && Number.isFinite(Number(win.processId));
  const hasPid = win.pid !== undefined && win.pid !== null && Number.isFinite(Number(win.pid));
  const processId = hasProcessId ? Number(win.processId) : (hasPid ? Number(win.pid) : null);
  const processName = typeof win.processName === 'string'
    ? win.processName
    : (typeof win.app === 'string' ? win.app : '');
  const bounds = hasValidBounds(win.bounds) || (win.bounds && typeof win.bounds === 'object'
    && Number.isFinite(win.bounds.x) && Number.isFinite(win.bounds.y)
    && Number.isFinite(win.bounds.width) && Number.isFinite(win.bounds.height))
    ? {
        x: Math.round(Number(win.bounds.x)),
        y: Math.round(Number(win.bounds.y)),
        width: Math.max(0, Math.round(Number(win.bounds.width))),
        height: Math.max(0, Math.round(Number(win.bounds.height))),
      }
    : null;
  const optBool = (a, b) => {
    if (a !== undefined && a !== null) return Boolean(a);
    if (b !== undefined && b !== null) return Boolean(b);
    return null;
  };
  const isMinimized = optBool(win.isMinimized, win.minimized);
  const isMaximized = optBool(win.isMaximized, win.maximized);
  const isForeground = optBool(win.isForeground, win.foreground);
  const isElevated = optBool(win.isElevated, win.elevated);
  const metadataComplete = Boolean(
    bounds !== null
    && processId !== null
    && dpi !== null
    && isMinimized !== null
    && isMaximized !== null
    && isForeground !== null
    && isElevated !== null,
  );
  return {
    ...win,
    hwnd,
    windowId: win.windowId !== undefined && win.windowId !== null ? String(win.windowId) : hwnd,
    title: typeof win.title === 'string' ? win.title : '',
    className: typeof win.className === 'string' ? win.className : '',
    processId,
    processName,
    bounds,
    dpi,
    scaleFactor,
    isMinimized,
    isMaximized,
    isForeground,
    isElevated,
    metadataComplete,
  };
}

function normalizeForegroundWindow(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const rawHwnd = raw.hwnd ?? raw.windowId ?? null;
  const hwnd = rawHwnd !== undefined && rawHwnd !== null ? String(rawHwnd) : null;
  const windowId = raw.windowId !== undefined && raw.windowId !== null ? String(raw.windowId) : hwnd;
  const processName = typeof raw.processName === 'string'
    ? raw.processName
    : (typeof raw.app === 'string' ? raw.app : null);
  const app = typeof raw.app === 'string' ? raw.app : processName;
  const dpi = Number.isFinite(Number(raw.dpi)) && Number(raw.dpi) > 0 ? Number(raw.dpi) : null;
  const scaleFactor = Number.isFinite(Number(raw.scaleFactor)) && Number(raw.scaleFactor) > 0
    ? Number(raw.scaleFactor)
    : (dpi ? Number((dpi / 96).toFixed(2)) : null);
  const processId = Number.isFinite(Number(raw.processId))
    ? Number(raw.processId)
    : (Number.isFinite(Number(raw.pid)) ? Number(raw.pid) : null);
  const bounds = raw.bounds && typeof raw.bounds === 'object'
    && Number.isFinite(raw.bounds.x) && Number.isFinite(raw.bounds.y)
    && Number.isFinite(raw.bounds.width) && Number.isFinite(raw.bounds.height)
    ? {
        x: Math.round(Number(raw.bounds.x)),
        y: Math.round(Number(raw.bounds.y)),
        width: Math.max(0, Math.round(Number(raw.bounds.width))),
        height: Math.max(0, Math.round(Number(raw.bounds.height))),
      }
    : null;
  return {
    ...raw,
    hwnd,
    windowId,
    title: typeof raw.title === 'string' ? raw.title : '',
    app,
    processName,
    processId,
    className: typeof raw.className === 'string' ? raw.className : null,
    bounds,
    dpi,
    scaleFactor,
    isMinimized: raw.isMinimized !== undefined ? Boolean(raw.isMinimized) : (raw.minimized !== undefined ? Boolean(raw.minimized) : null),
    isMaximized: raw.isMaximized !== undefined ? Boolean(raw.isMaximized) : (raw.maximized !== undefined ? Boolean(raw.maximized) : null),
    isForeground: raw.isForeground !== undefined ? Boolean(raw.isForeground) : true,
    isElevated: raw.isElevated !== undefined ? Boolean(raw.isElevated) : (raw.elevated !== undefined ? Boolean(raw.elevated) : null),
    editable: raw.editable !== undefined ? Boolean(raw.editable) : null,
  };
}

function normalizeAccessibilityNodes(rawNodes, {
  foregroundWindow = null,
  targetHwnd = null,
  somDrawn = false,
  targetOrigin = { x: 0, y: 0 },
  logicalSize = { width: 1920, height: 1080 },
  maxNodes = undefined,
  overlay = 'none',
} = {}) {
  const input = Array.isArray(rawNodes) ? rawNodes : [];
  const isSom = overlay === 'som';
  const pinnedTargetHwnd = typeof targetHwnd === 'string' && targetHwnd.trim() ? targetHwnd.trim().toLowerCase() : null;
  const scopeHwnd = pinnedTargetHwnd || (foregroundWindow?.hwnd ? String(foregroundWindow.hwnd).toLowerCase() : null);
  const fgBounds = !pinnedTargetHwnd && hasValidBounds(foregroundWindow?.bounds) ? foregroundWindow.bounds : null;
  const fgClass = typeof foregroundWindow?.className === 'string' ? foregroundWindow.className.toLowerCase() : '';
  const fgIsTaskbar = fgClass === 'shell_traywnd' || fgClass === 'shell_secondarytraywnd';
  const originX = Math.round(Number(targetOrigin?.x) || 0);
  const originY = Math.round(Number(targetOrigin?.y) || 0);

  const filtered = [];
  const seenCenters = [];

  for (const raw of input) {
    if (!raw || typeof raw !== 'object') continue;
    const rawBounds = raw.bounds && typeof raw.bounds === 'object' ? raw.bounds : null;
    const bounds = rawBounds && Number.isFinite(rawBounds.x) && Number.isFinite(rawBounds.y)
      && Number.isFinite(rawBounds.width) && Number.isFinite(rawBounds.height)
      ? {
          x: Math.round(Number(rawBounds.x)),
          y: Math.round(Number(rawBounds.y)),
          width: Math.max(0, Math.round(Number(rawBounds.width))),
          height: Math.max(0, Math.round(Number(rawBounds.height))),
        }
      : null;
    const role = typeof raw.role === 'string' && raw.role.trim() ? raw.role.trim() : 'Custom';

    // When native driver already drew SoM badges onto the PNG, keep exact 1:1 numbering and membership.
    if (!(isSom && somDrawn)) {
      if (isSom && raw.occluded === true) continue;
      if (isSom && scopeHwnd && typeof raw.ownerHwnd === 'string' && raw.ownerHwnd.trim()) {
        if (raw.ownerHwnd.trim().toLowerCase() !== scopeHwnd) continue;
      }
      if (isSom && !pinnedTargetHwnd && !fgIsTaskbar && typeof raw.ownerClassName === 'string') {
        const ownerCls = raw.ownerClassName.trim().toLowerCase();
        if (ownerCls === 'shell_traywnd' || ownerCls === 'shell_secondarytraywnd') continue;
      }
      if (isSom && fgBounds && bounds) {
        const screenCx = originX + bounds.x + bounds.width / 2;
        const screenCy = originY + bounds.y + bounds.height / 2;
        if (
          screenCx < fgBounds.x - 4
          || screenCx > fgBounds.x + fgBounds.width + 4
          || screenCy < fgBounds.y - 4
          || screenCy > fgBounds.y + fgBounds.height + 4
        ) {
          continue;
        }
      }
      if (isSom && bounds) {
        const cx = bounds.x + bounds.width / 2;
        const cy = bounds.y + bounds.height / 2;
        const isDup = seenCenters.some(
          (prev) => prev.role === role && Math.abs(prev.cx - cx) <= 6 && Math.abs(prev.cy - cy) <= 6,
        );
        if (isDup) continue;
        seenCenters.push({ cx, cy, role });
      }
    }

    filtered.push({ raw, bounds, role });
  }

  const effectiveCap = Number.isInteger(maxNodes) && maxNodes > 0 ? maxNodes : filtered.length;
  const bounded = filtered.slice(0, effectiveCap);

  return bounded.map(({ raw, bounds, role }, index) => {
    const drawnSomId = isSom && somDrawn && Number.isInteger(raw.somId) && raw.somId > 0
      ? raw.somId
      : (index + 1);
    let centerNorm1000 = raw.centerNorm1000 && typeof raw.centerNorm1000 === 'object'
      && Number.isFinite(raw.centerNorm1000.x) && Number.isFinite(raw.centerNorm1000.y)
      ? { x: Math.round(Number(raw.centerNorm1000.x)), y: Math.round(Number(raw.centerNorm1000.y)) }
      : null;
    if (!centerNorm1000 && bounds && logicalSize?.width > 0 && logicalSize?.height > 0) {
      const norm = targetPixelsToNormalized1000(
        bounds.x + bounds.width / 2,
        bounds.y + bounds.height / 2,
        logicalSize,
      );
      centerNorm1000 = { x: norm.normX, y: norm.normY };
    }
    const name = typeof raw.name === 'string' ? raw.name : (typeof raw.label === 'string' ? raw.label : '');
    const label = typeof raw.label === 'string' ? raw.label : name;
    const nodeRef = typeof raw.node_ref === 'string' && raw.node_ref
      ? raw.node_ref
      : (isSom ? `som:${drawnSomId}` : `ax:${index + 1}`);
    const somId = isSom ? drawnSomId : (raw.somId !== undefined ? raw.somId : undefined);
    return {
      ...(somId !== undefined ? { somId } : {}),
      node_ref: nodeRef,
      role,
      name,
      label,
      automationId: typeof raw.automationId === 'string' ? raw.automationId : '',
      bounds,
      centerNorm1000,
      is_password: Boolean(raw.is_password),
      states: Array.isArray(raw.states) ? raw.states : [],
    };
  });
}

function isStaleObservationError(err) {
  if (!err || typeof err !== 'object') return false;
  return err.code === 'stale_binding'
    || err.rpcCode === -32005
    || err.data?.code === 'stale_binding'
    || err.data?.ipc_code === 'stale_binding';
}

function normalizeStreamEpoch(raw) {
  const num = Number(raw);
  if (!Number.isInteger(num) || num < 0) return null;
  return num >>> 0;
}

function sanitizeAgentToolArgs(rawArgs, toolName = '') {
  if (!rawArgs || typeof rawArgs !== 'object' || Array.isArray(rawArgs)) return {};
  const {
    fromHumanPanel: _ignoredFromHumanPanel,
    overrideHumanTakeover,
    humanPanelToken: _ignoredHumanPanelToken,
    ...safeArgs
  } = rawArgs;
  if (toolName === 'dive_act' && typeof overrideHumanTakeover === 'boolean') {
    safeArgs.overrideHumanTakeover = overrideHumanTakeover;
  }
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

function stringifyResult(value, _replacer, space) {
  return JSON.stringify(value, (_, item) => typeof item === 'bigint' ? encodeJsonSafeInt(item) : item, space);
}

export function createDiveService({
  platform = process.platform,
  localDriver: injectedDriver = null,
  env = process.env,
  homeDir = undefined,
  bridgeRepoRoot = undefined,
  cliRepoRoot = undefined,
  bridgeIpcEndpoint = '',
  bridgeEmbedded = false,
  dataDir: initialDataDir = null,
  fastTargetsCacheTtlMs = DEFAULT_FAST_TARGETS_CACHE_TTL_MS,
  staleTargetsCacheTtlMs = DEFAULT_STALE_TARGETS_CACHE_TTL_MS,
  streamMetaHeartbeatMs = DEFAULT_STREAM_META_HEARTBEAT_MS,
  spawnProcess = null,
  cliSpawnProcess = null,
  operatorMcpMode = 'auto',
  operatorMcpIdleTimeoutMs = undefined,
  operatorMcpBootTimeoutMs = undefined,
  operatorMcpRpcTimeoutMs = undefined,
  operatorMcpShutdownGraceMs = undefined,
  operatorMcpPool: injectedOperatorMcpPool = null,
  legacyDriverFactory = null,
  rustBridgeFactory = null,
  deviceRuntimeAdapter = null,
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
  let driver = injectedDriver || null;
  let autoFallbackDriver = null;
  let activeDriverSelection = injectedDriver
    ? { kind: 'legacy', mode: 'auto', key: 'legacy', binaryPath: '' }
    : null;
  let activeDriverKind = injectedDriver ? 'legacy' : null;
  let switchInFlight = null;
  let activeDataDir = initialDataDir;
  let activeKikiHome = null;
  let activeBundledRuntimeDir = '';
  let rawActiveSettings = null;
  let activeSettings = normalizeDiveSettings({});
  let selectedTargetId = null;
  let selectionLoadedFromDisk = false;

  const pinnedWindows = new Map();
  const liveStreamSubscribers = new Set();
  const knownLocalMonitorIds = new Set();
  const remoteTargetProviderMap = new Map();
  let knownPrimaryMonitorId = null;
  let syntheticObservationSeq = 0;
  const activeOperatorTasks = new Map();
  const activeOperatorFollowChildren = new Map();
  const daemonStartInFlight = new Map();
  const activeManagedDaemonLeases = new Map();
  let daemonManagedBrowserOwnerState = 'unknown'; // 'unknown' | 'supported' | 'unsupported'
  let daemonNegotiatedRuntimeInstance = null;
  let daemonAuthoritativeDeviceInstance = null;
  const daemonStatusInFlight = new Map();
  let serviceDisposed = false;
  const rustSnapshotCacheByScope = new Map();
  const sharedScopeWatches = new Map();
  const ownsOperatorMcpPool = !injectedOperatorMcpPool;
  const parseOptNonNegMs = (val) => (
    val !== undefined && val !== null && val !== '' && Number.isFinite(Number(val)) && Number(val) >= 0
      ? Math.round(Number(val))
      : undefined
  );
  const parseOptPosMs = (val) => (
    val !== undefined && val !== null && val !== '' && Number.isFinite(Number(val)) && Number(val) > 0
      ? Math.round(Number(val))
      : undefined
  );
  const baseOperatorMcpConfig = {
    idleTimeoutMs: parseOptNonNegMs(operatorMcpIdleTimeoutMs),
    bootTimeoutMs: parseOptPosMs(operatorMcpBootTimeoutMs),
    rpcTimeoutMs: operatorMcpRpcTimeoutMs === null ? 0 : parseOptNonNegMs(operatorMcpRpcTimeoutMs),
    shutdownGraceMs: parseOptNonNegMs(operatorMcpShutdownGraceMs),
  };
  const operatorMcpPool = injectedOperatorMcpPool || createOperatorMcpPool({
    ...(baseOperatorMcpConfig.idleTimeoutMs !== undefined ? { idleTimeoutMs: baseOperatorMcpConfig.idleTimeoutMs } : {}),
    ...(baseOperatorMcpConfig.bootTimeoutMs !== undefined ? { bootTimeoutMs: baseOperatorMcpConfig.bootTimeoutMs } : {}),
    ...(baseOperatorMcpConfig.rpcTimeoutMs !== undefined ? { rpcTimeoutMs: baseOperatorMcpConfig.rpcTimeoutMs } : {}),
    ...(baseOperatorMcpConfig.shutdownGraceMs !== undefined ? { shutdownGraceMs: baseOperatorMcpConfig.shutdownGraceMs } : {}),
    redactDiagnostic: redactOperatorDiagnosticText,
  });
  const knownTaskProtocolByKey = new Map();
  const knownSessionTargetScopes = new Map();
  const selectedTargetByScope = new Map();
  const scopedLastObservations = new Map();
  const emergencyState = {
    latched: false,
    epoch: 0,
    reason: null,
  };
  function syncEmergencyFromSnapshot(snap) {
    if (!snap || typeof snap !== 'object') return;
    if (typeof snap.emergency_latched === 'boolean') {
      emergencyState.latched = snap.emergency_latched;
    }
    emergencyState.epoch = decodeProtocolU64(snap.emergency_epoch, emergencyState.epoch);
  }
  function resolveCallScope(context, fallback = 'default') {
    if (!context?.origin && typeof context?.scope === 'string' && context.scope.trim()) return context.scope.trim();
    const workspaceId = typeof context?.workspaceId === 'string' ? context.workspaceId.trim() : '';
    const sessionId = typeof context?.sessionId === 'string' ? context.sessionId.trim() : '';
    const panelInst = context?.panelInstanceId || (typeof context?.panelInstance === 'string' && context.panelInstance.trim())
      || (typeof context?.panelSessionId === 'string' && context.panelSessionId.trim())
      || '';
    if (workspaceId && sessionId) return JSON.stringify([context.homeId, workspaceId, sessionId]);
    if (sessionId) return sessionId;
    if (panelInst) return workspaceId ? `${workspaceId}::panel:${panelInst}` : `panel:${panelInst}`;
    if (workspaceId) return workspaceId;
    if (typeof context?.agentId === 'string' && context.agentId.trim()) return context.agentId.trim();
    return fallback;
  }
  function resolveObservationScope(context, fallback = 'default') {
    const baseScope = resolveCallScope(context, fallback);
    const agent = typeof context?.agentId === 'string' ? context.agentId.trim() : '';
    const panelInst = context?.panelInstanceId || (typeof context?.panelInstance === 'string' && context.panelInstance.trim())
      || (typeof context?.panelSessionId === 'string' && context.panelSessionId.trim())
      || '';
    if (agent) return `${baseScope}::agent:${agent}`;
    if (panelInst) return `${baseScope}::panel:${panelInst}`;
    return baseScope;
  }
  function resolvePanelInstanceId(context, fallback = 'panel') {
    for (const candidate of [context?.panelInstanceId, context?.panelInstance, context?.panelSessionId, context?.clientId]) {
      if (typeof candidate === 'string' && candidate.trim()) return candidate.trim();
    }
    return fallback;
  }
  function getSelectedTargetForScope(context) {
    const scope = resolveCallScope(context);
    if (selectedTargetByScope.has(scope)) {
      return selectedTargetByScope.get(scope);
    }
    if (scope === 'default') {
      return typeof selectedTargetId === 'string' && selectedTargetId.trim() ? selectedTargetId.trim() : null;
    }
    return null;
  }
  function setSelectedTargetForScope(targetId, context) {
    const scope = resolveCallScope(context);
    if (targetId) {
      selectedTargetByScope.set(scope, targetId);
    } else {
      selectedTargetByScope.delete(scope);
    }
    if (scope === 'default') {
      selectedTargetId = targetId || null;
    }
  }
  function getScopedLastObservation(targetKey, context) {
    const obsScope = resolveObservationScope(context);
    const cacheKey = `${obsScope}::${targetKey}`;
    return scopedLastObservations.get(cacheKey) || null;
  }
  function setScopedLastObservation(targetKey, context, observation) {
    const obsScope = resolveObservationScope(context);
    const cacheKey = `${obsScope}::${targetKey}`;
    if (observation) {
      scopedLastObservations.set(cacheKey, observation);
    } else {
      scopedLastObservations.delete(cacheKey);
    }
  }
  function resolveCallOwner(context, fallback = 'kiki-dive') {
    if (typeof context?.ownerId === 'string' && context.ownerId.trim()) return context.ownerId.trim();
    const agent = typeof context?.agentId === 'string' ? context.agentId.trim() : '';
    const session = typeof context?.sessionId === 'string' ? context.sessionId.trim() : '';
    const panelInst = context?.panelInstanceId || (typeof context?.panelInstance === 'string' && context.panelInstance.trim())
      || (typeof context?.panelSessionId === 'string' && context.panelSessionId.trim())
      || '';
    if (agent && session) return `${agent}:${session}`;
    if (agent) return agent;
    if (panelInst && session) return `panel:${panelInst}:${session}`;
    if (panelInst) return `panel:${panelInst}`;
    if (session) return session;
    return fallback;
  }
  const panelBindings = new Map();
  const scopeSelectionState = new Map();
  const activeScopeHandles = new Map();
  const activeCatalogStreams = new Set();
  const activeInputStreams = new Set();

  function getOrCreateScopeSelection(scope) {
    let entry = scopeSelectionState.get(scope);
    if (!entry) {
      entry = {
        rev: 0, controller: new AbortController(),
        confirmedRev: 0,
        targetKey: selectedTargetByScope.get(scope) || null,
        running: false,
        pending: null,
      };
      scopeSelectionState.set(scope, entry);
    }
    return entry;
  }

  function registerScopeHandle(scope, handle) {
    let set = activeScopeHandles.get(scope);
    if (!set) {
      set = new Set();
      activeScopeHandles.set(scope, set);
    }
    set.add(handle);
    return () => {
      set.delete(handle);
      if (set.size === 0) activeScopeHandles.delete(scope);
    };
  }

  function retirePanelBinding(bindingRef) {
    const binding = panelBindings.get(bindingRef);
    if (!binding) return;
    panelBindings.delete(bindingRef);
    binding.active = false;
    binding.controller.abort(new Error('Binding retired'));
    const { targetKey: target, sessionKey: sessionId } = binding;
    forgetPanelGesture(JSON.stringify([sessionId, target]));
    deviceRuntimeAdapter.closeGestureControl?.({ target, sessionId });
  }

  function forgetPanelGesture(key) {
    const gesture = panelActiveGestures.get(key);
    panelActiveGestures.delete(key);
    gesture?.pinnedScreen?.close();
  }

  function checkBinding(binding, snapshot, { release = false } = {}) {
    const current = deviceRuntimeAdapter.getHandshake?.()?.runtime_instance;
    const record = snapshot && findSnapshotTargetRecord(snapshot, binding.targetKey);
    if (!binding.active || serviceDisposed || panelBindings.get(binding.bindingRef) !== binding
        || (current && binding.runtimeInstance !== current)
        || (snapshot && (binding.runtimeInstance !== snapshot.runtime_instance || !record
          || compareProtocolU64(binding.connectionGeneration, record.connection?.generation) !== 0))) {
      throw Object.assign(new Error('Input binding is no longer current.'), { code: 'stale_binding_ref' });
    }
    if (!release && record?.geometry && compareProtocolU64(record.geometry.rev, binding.geometryRev) !== 0) {
      throw Object.assign(new Error('Screen geometry changed.'), { code: 'stale_geometry' });
    }
  }

  function reportEmergency(scope, snapshot) {
    const watch = sharedScopeWatches.get(scope);
    if (!watch) return;
    const epoch = encodeDecimalIntString(snapshot.emergency_epoch);
    const latched = snapshot.emergency_latched;
    const id = `${snapshot.runtime_instance}:${epoch}:${latched}`;
    if (watch.reported === id) return;
    watch.reported = id;
    const reporters = new Map();
    for (const context of watch.consumers) {
      if (!context.reportControl || context.signal?.aborted || !context.sessionId || !context.workspaceId) continue;
      if (context.origin === 'panel') {
        reporters.clear();
        reporters.set('panel', context);
        break;
      }
      if (context.origin === 'tool') reporters.set(context.agentId, context);
    }
    for (const context of reporters.values()) {
      void context.reportControl({ runtimeInstance: snapshot.runtime_instance, emergencyEpoch: epoch,
        latched, affectedDomains: ['all'] }).catch(error => {
        if (!context.signal?.aborted) console.error('Dive emergency notification failed', error);
      });
    }
  }

  function broadcastCatalogEvent(event, { scope = null } = {}) {
    const safeEv = jsonSafeClone(event);
    for (const sub of activeCatalogStreams) {
      if (scope && sub.scope !== scope) continue;
      try {
        sub.sendEvent(safeEv);
      } catch {}
    }
  }

  function closeSharedScopeWatch(scope) {
    const watch = sharedScopeWatches.get(scope);
    if (!watch) return;
    sharedScopeWatches.delete(scope);
    watch.controller.abort();
    watch.stream?.close();
  }

  function retainScopeWatch(context, snapshot) {
    if (!deviceRuntimeAdapter?.hasCapability?.('catalog.watch.v1') || !deviceRuntimeAdapter.watch) return () => {};
    const scope = resolveCallScope(context);
    let watch = sharedScopeWatches.get(scope);
    if (!watch) {
      watch = { consumers: new Set(), controller: new AbortController(), snapshot };
      sharedScopeWatches.set(scope, watch);
      void pumpCatalog(scope, watch);
    } else if (watch.snapshot?.runtime_instance !== snapshot.runtime_instance) {
      watch.stream?.close();
    }
    const consumer = { origin: context.origin, reportControl: context.reportControl, signal: context.signal,
      workspaceId: context.workspaceId, sessionId: context.sessionId, agentId: context.agentId };
    watch.consumers.add(consumer);
    return () => {
      watch.consumers.delete(consumer);
      if (!watch.consumers.size && sharedScopeWatches.get(scope) === watch) closeSharedScopeWatch(scope);
    };
  }

  async function pumpCatalog(scope, watch) {
    const { signal } = watch.controller;
    let retryMs = 100;
    const publish = event => {
      const prev = watch.snapshot;
      const snap = event.kind === 'reset' ? event.snapshot : { ...prev, rev: event.rev };
      if (event.kind === 'emergency') {
        snap.emergency_latched = event.latched;
        snap.emergency_epoch = event.epoch;
      } else if (event.kind === 'selection') {
        snap.selected = event.selected;
      } else if (event.kind === 'remove') {
        snap.records = prev.records.filter(rec => rec.key !== event.key);
      } else if (event.kind === 'upsert') {
        snap.records = prev.records.slice();
        const idx = snap.records.findIndex(rec => rec.key === event.record.key);
        snap.records[idx < 0 ? snap.records.length : idx] = event.record;
      }
      watch.snapshot = snap;
      recordRustSnapshot(snap, { scope });
      if (event.kind === 'reset' || event.kind === 'emergency') reportEmergency(scope, snap);
      broadcastCatalogEvent({ type: 'catalogEvent', scope, runtimeInstance: snap.runtime_instance,
        rev: encodeJsonSafeInt(snap.rev), revStr: encodeDecimalIntString(snap.rev), event }, { scope });
    };
    let recovering = false;
    while (!signal.aborted) {
      try {
        if (recovering) {
          const online = await ensureDeviceRuntimeOnline({ signal, forceProbe: true });
          if (!online.active) throw new Error(online.reason);
          const snapshot = await deviceRuntimeAdapter.snapshot({ scope, signal });
          if (signal.aborted) break;
          publish({ kind: 'reset', rev: snapshot.rev, snapshot });
        }
        watch.stream = deviceRuntimeAdapter.watch({ scope, signal, afterRev: watch.snapshot.rev });
        for await (const event of watch.stream) {
          if (signal.aborted) return;
          retryMs = 100;
          if (event.kind === 'selection' && event.scope !== scope) continue;
          publish(event);
        }
        if (!signal.aborted) throw new Error('watch_eof');
      } catch (error) {
        if (signal.aborted) break;
        recovering = true;
        for (const binding of panelBindings.values()) {
          if (binding.scope === scope) retirePanelBinding(binding.bindingRef);
        }
        broadcastCatalogEvent({ type: 'catalogDisconnected', scope, reason: redactRuntimeMessage(error.message) }, { scope });
      } finally {
        watch.stream?.close();
        watch.stream = null;
      }
      if (!signal.aborted) await sleepMs(retryMs, signal).catch(() => {});
      retryMs = Math.min(2000, retryMs * 2);
    }
  }

  function handleRuntimeInstanceChanged(ev = {}) {
    const previousRuntimeInstance = ev.previousRuntimeInstance ?? ev.previousInstance ?? null;
    const runtimeInstance = ev.runtimeInstance ?? ev.nextInstance ?? null;
    if (!previousRuntimeInstance || previousRuntimeInstance === runtimeInstance) return;
    daemonManagedBrowserOwnerState = 'unknown';
    daemonNegotiatedRuntimeInstance = null;
    daemonAuthoritativeDeviceInstance = null;
    rustSnapshotCacheByScope.clear();
    for (const watch of sharedScopeWatches.values()) watch.stream?.close();
    for (const [ref, rec] of panelBindings) {
      if (!runtimeInstance || (rec.runtimeInstance && rec.runtimeInstance !== runtimeInstance)) {
        retirePanelBinding(ref);
      }
    }
    for (const [k, gesture] of Array.from(panelActiveGestures.entries())) {
      if (!runtimeInstance || !gesture.runtimeInstance || gesture.runtimeInstance !== runtimeInstance) {
        forgetPanelGesture(k);
      }
    }
    for (const [k, refEntry] of Array.from(rustLastFrameRefs.entries())) {
      if (!runtimeInstance || (refEntry?.runtimeInstance && refEntry.runtimeInstance !== runtimeInstance)) {
        rustLastFrameRefs.delete(k);
      }
    }
    const restartMsg = {
      type: 'runtimeRestarted',
      previousRuntimeInstance,
      runtimeInstance,
      reason: ev.reason || 'runtime_instance_changed',
    };
    broadcastStreamEvent(restartMsg);
    broadcastCatalogEvent(restartMsg);
    for (const inputSub of activeInputStreams) {
      try { inputSub.onRuntimeRestarted?.(restartMsg); } catch {}
    }
  }

  let unsubscribeRuntimeInstanceChange = deviceRuntimeAdapter?.onRuntimeInstanceChange?.(handleRuntimeInstanceChanged);

  function revokeScope(scopeOrContext, { reason = 'scope_revoked' } = {}) {
    const scope = typeof scopeOrContext === 'string' && scopeOrContext.trim()
      ? scopeOrContext.trim()
      : resolveCallScope(scopeOrContext);
    for (const [ref, rec] of Array.from(panelBindings.entries())) {
      if (rec.scope === scope) {
        retirePanelBinding(ref);
      }
    }
    const handles = activeScopeHandles.get(scope);
    if (handles) {
      for (const h of Array.from(handles)) {
        try { h.revoke?.(reason); } catch {}
        try { h.close?.(); } catch {}
      }
      activeScopeHandles.delete(scope);
    }
    const sel = scopeSelectionState.get(scope);
    if (sel) {
      sel.controller.abort(Object.assign(new Error('Scope revoked'), { code: 'scope_revoked' }));
      sel.pending?.resolve({ ok: false, superseded: true, code: 'scope_revoked', selectionRev: sel.pending.rev });
      sel.pending = null;
      scopeSelectionState.delete(scope);
    }
    selectedTargetByScope.delete(scope);
    for (const [k, gesture] of Array.from(panelActiveGestures.entries())) {
      if (gesture.scope === scope) {
        forgetPanelGesture(k);
        if (gesture.usedNativePreempt) {
          deviceRuntimeAdapter?.closeGestureControl?.({ target: gesture.targetKey, sessionId: gesture.sessionKey });
        }
      }
    }
    rustSnapshotCacheByScope.delete(scope);
    closeSharedScopeWatch(scope);
    return { ok: true, scope, reason };
  }
  function resolveCallId(raw, prefix = 'dive') {
    const trimmed = typeof raw === 'string' ? raw.trim() : '';
    return trimmed || `${prefix}-${randomUUID()}`;
  }
  function isLifecycleReceiptFailure(receipt) {
    const st = typeof receipt?.status === 'string' ? receipt.status.trim().toLowerCase() : '';
    return st === 'cancelled' || st === 'failed' || st === 'unknown' || st === 'rejected' || st === 'error';
  }
  const rustLastFrameRefs = new Map();
  const rustSnapshotFlights = new Map();
  const panelActiveGestures = new Map();

  function isUnknownDeliveryError(err) {
    return err?.code === 'delivery_unknown_after_send' || err?.code === 'ipc_frame_truncated';
  }

  function parseExplicitControlPolicyPatch(raw) {
    if (!raw || typeof raw !== 'object') return null;
    const patch = {};
    let hasAny = false;
    const rawAutoYield = raw.autoYield !== undefined ? raw.autoYield : raw.auto_yield;
    if (typeof rawAutoYield === 'boolean') {
      patch.autoYield = rawAutoYield;
      hasAny = true;
    }
    const rawDeadband = raw.deadbandPx !== undefined
      ? raw.deadbandPx
      : (raw.deadband_px !== undefined ? raw.deadband_px : raw.takeoverThresholdPx);
    if (rawDeadband !== undefined && rawDeadband !== null && rawDeadband !== '') {
      const parsed = Number(rawDeadband);
      if (Number.isFinite(parsed)) {
        patch.deadbandPx = Math.max(0, Math.round(parsed));
        hasAny = true;
      }
    }
    const rawLaw = raw.lastActorWins !== undefined ? raw.lastActorWins : raw.last_actor_wins;
    if (typeof rawLaw === 'boolean') {
      patch.lastActorWins = rawLaw;
      hasAny = true;
    }
    return hasAny ? patch : null;
  }

  function deviceRuntimeUnavailablePayload(rtState, { targetId = null, operation = 'operation' } = {}) {
    const diag = getDeviceRuntimeDiagnostics();
    const code = rtState?.reason === 'protocol_version_mismatch'
      ? 'protocol_version_mismatch'
      : (rtState?.reason === 'explicit_cli_binary_invalid'
        ? 'explicit_cli_binary_invalid'
        : 'device_runtime_unavailable');
    const detailMsg = rtState?.error?.message
      || (diag?.runtimeFile
        ? `Cannot execute ${operation}: Rust cua-devices runtime is offline (discovery: ${diag.runtimeFile}).`
        : `Cannot execute ${operation}: Rust cua-devices runtime is unavailable.`);
    return {
      ok: false,
      code,
      ...(targetId ? { targetId } : {}),
      ...(diag ? { deviceRuntime: diag } : {}),
      executed: 0,
      results: [],
      message: redactRuntimeMessage(detailMsg),
    };
  }

  function recordRustSnapshot(snap, { scope = 'default' } = {}) {
    if (!snap || typeof snap !== 'object') return null;
    syncEmergencyFromSnapshot(snap);
    const projected = projectSnapshotToLegacyInventory(snap);
    const entry = {
      raw: snap,
      value: projected,
      at: Date.now(),
      runtimeInstance: snap.runtime_instance || null,
    };
    rustSnapshotCacheByScope.set(scope, entry);
    if (!scopeSelectionState.get(scope)?.running) setSelectedTargetForScope(snap.selected, { scope });
    return projected;
  }

  function redactRuntimeMessage(msg) {
    return typeof msg === 'string' ? msg : String(msg ?? '');
  }

  async function syncRustControlPolicy({ policyPatch, targetKey, signal }) {
    if (!policyPatch) return { synced: false };
    const key = canonicalizeTargetKey(targetKey);
    let currentSnap;
    try {
      currentSnap = await deviceRuntimeAdapter.snapshot({ signal });
    } catch (error) {
      return { synced: false, error, readFailed: true };
    }
    const rec = findSnapshotTargetRecord(currentSnap, key);
    const existingPolicy = rec?.control?.policy;
    if (!existingPolicy) {
      return { synced: false, error: Object.assign(new Error(`No control policy for ${key}.`), { code: 'control_policy_unavailable' }) };
    }
    const desiredAutoYield = policyPatch.autoYield ?? existingPolicy.auto_yield;
    const desiredDeadband = policyPatch.deadbandPx ?? existingPolicy.deadband_px;
    const desiredLaw = policyPatch.lastActorWins ?? existingPolicy.last_actor_wins;
    const matchesCurrentRec = Boolean(
      existingPolicy
      && Boolean(existingPolicy.auto_yield) === desiredAutoYield
      && Number(existingPolicy.deadband_px) === desiredDeadband
      && Boolean(existingPolicy.last_actor_wins) === desiredLaw,
    );
    if (matchesCurrentRec) {
      return { synced: false, control: rec?.control || null };
    }
    try {
      const control = await deviceRuntimeAdapter.setControlPolicy({
        target: key,
        policy: {
          auto_yield: desiredAutoYield,
          deadband_px: desiredDeadband,
          last_actor_wins: desiredLaw,
        },
        signal,
      });
      return { synced: true, control };
    } catch (err) {
      return { synced: false, error: err };
    }
  }

  function triggerBackgroundRustSnapshotRefresh(scope, signal) {
    if (!rustSnapshotFlights.has(scope)) {
      const flight = resolveActiveDeviceRuntime({ signal }).then(async rt => {
        if (!rt.active) return null;
        const snap = await deviceRuntimeAdapter.snapshot({ scope, signal });
        return recordRustSnapshot(snap, { scope });
      }).finally(() => rustSnapshotFlights.delete(scope));
      rustSnapshotFlights.set(scope, flight);
    }
    return rustSnapshotFlights.get(scope);
  }

  async function ensureAdapterHandshaked(signal = null) {
    if (!deviceRuntimeAdapter?.isMounted?.()) return null;
    if (typeof deviceRuntimeAdapter.ensureHandshake === 'function') {
      return deviceRuntimeAdapter.ensureHandshake({ signal }).catch(() => null);
    }
    if (!deviceRuntimeAdapter.getHandshake?.() && typeof deviceRuntimeAdapter.handshake === 'function') {
      return deviceRuntimeAdapter.handshake({ signal }).catch(() => null);
    }
    return deviceRuntimeAdapter.getHandshake?.() || null;
  }

  async function resolveActiveDeviceRuntime({ signal = null, forceProbe = false } = {}) {
    if (!deviceRuntimeAdapter?.isMounted?.()) {
      return { active: false, reason: 'not_mounted', handshake: null, discovery: null };
    }
    if (typeof deviceRuntimeAdapter.ensureOnline === 'function') {
      const res = await deviceRuntimeAdapter.ensureOnline({ signal, forceProbe });
      return {
        active: Boolean(res?.online),
        reason: res?.reason || (res?.online ? 'online' : 'unavailable'),
        handshake: res?.handshake || null,
        discovery: res?.discovery || null,
        error: res?.error || null,
      };
    }
    const handshake = await ensureAdapterHandshaked(signal);
    return { active: true, reason: 'mounted', handshake, discovery: null };
  }

  function daemonOptions(context, settings, signal) {
    const runtimeFile = settings.deviceRuntimeFile || getDeviceRuntimeDiagnostics()?.runtimeFile;
    return {
      ipcEndpoint: resolveEffectiveIpcEndpoint(), binaryPath: settings.cliBinaryPath,
      managedBinaryPath: settings.managedCliBinaryPath, bridgeBinaryPath: settings.bridgeBinaryPath,
      bundledRuntimeDir: context?.bundledRuntimeDir || activeBundledRuntimeDir,
      kikiHome: context?.kikiHome || activeKikiHome || '', dataDir: context?.dataDir || activeDataDir || '',
      env: runtimeFile ? { ...env, KIKI_DIVE_DEVICE_RUNTIME_FILE: runtimeFile } : env,
      hostPlatform: platform, homeDir, repoRoot: cliRepoRoot, spawnProcess: resolveCliSpawnProcess(),
      inFlightMap: daemonStartInFlight, signal,
    };
  }

  function keepLease(receipt) {
    const { leaseHandle, runtimeInstance } = receipt;
    if (!leaseHandle) return;
    const existing = activeManagedDaemonLeases.get(runtimeInstance);
    if (existing === leaseHandle) return;
    if (serviceDisposed || !runtimeInstance || existing?.isAlive()) return leaseHandle.detach();
    activeManagedDaemonLeases.set(runtimeInstance, leaseHandle);
    leaseHandle.child.once('close', () => {
      if (activeManagedDaemonLeases.get(runtimeInstance) !== leaseHandle) return;
      activeManagedDaemonLeases.delete(runtimeInstance);
      if (runtimeInstance === daemonNegotiatedRuntimeInstance) daemonManagedBrowserOwnerState = 'unknown';
    });
  }

  async function negotiateDaemonStatusAndLease(options) {
    const key = options.ipcEndpoint;
    if (!daemonStatusInFlight.has(key)) {
      const flight = (async () => {
        const status = await queryDiveDaemonStatus({ ...options, signal: activationSignal });
        if (serviceDisposed) return null;
        if (status.ok && status.lifecycleMode === 'managed' && !activeManagedDaemonLeases.get(status.runtimeInstance)?.isAlive()) {
          const attached = await attachManagedDiveDaemonLease({ ...options, signal: activationSignal,
            runtimeInstance: status.runtimeInstance, binaryPath: status.binaryPath });
          if (!attached.ok || attached.runtimeInstance !== status.runtimeInstance) {
            attached.leaseHandle?.detach();
            throw Object.assign(new Error(attached.message || 'Daemon lease identity changed'), { code: 'attach_failed' });
          }
          keepLease(attached);
        }
        daemonManagedBrowserOwnerState = status.ok && status.managedBrowserOwnerSupported
          && status.deviceOwnerMode !== 'attached' ? 'supported' : 'unsupported';
        daemonNegotiatedRuntimeInstance = status.runtimeInstance;
        daemonAuthoritativeDeviceInstance = status.authoritativeDeviceRuntimeInstance;
        return status;
      })().finally(() => daemonStatusInFlight.delete(key));
      daemonStatusInFlight.set(key, flight);
    }
    return daemonStatusInFlight.get(key);
  }

  async function ensureDeviceRuntimeOnline({ signal, context, forceProbe = false, allowAutoStart = true, operatorCli = null } = {}) {
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    let device = await resolveActiveDeviceRuntime({ signal, forceProbe });
    if (signal?.aborted || serviceDisposed) return { active: false, reason: 'aborted' };
    if (!deviceRuntimeAdapter?.isNativeTransport?.() || !allowAutoStart || settings.driverBackend === 'legacy'
        || ['protocol_version_mismatch', 'not_mounted'].includes(device.reason)) return device;
    const options = operatorCli || daemonOptions(context, settings, signal);
    let start;
    if (!device.active) {
      start = await startManagedDiveDaemonWithLease(options);
      if (start.code === 'explicit_cli_binary_invalid') throw Object.assign(new Error(start.message), { code: start.code });
      if (!start.ok) return device;
      keepLease(start);
      options.binaryPath = start.binaryPath;
    }
    if (operatorCli || start || forceProbe || daemonManagedBrowserOwnerState === 'unknown'
        || (daemonAuthoritativeDeviceInstance && device.handshake?.runtime_instance !== daemonAuthoritativeDeviceInstance)) {
      const status = await negotiateDaemonStatusAndLease(options);
      if (operatorCli && status?.code === 'explicit_cli_binary_invalid') {
        throw Object.assign(new Error('Configured cliBinaryPath is not executable.'), { code: status.code });
      }
      if (start && (!status?.ok || start.runtimeInstance !== status.runtimeInstance || !status.authoritativeDeviceRuntimeInstance
          || (start.authoritativeDeviceRuntimeInstance && start.authoritativeDeviceRuntimeInstance !== status.authoritativeDeviceRuntimeInstance))) {
        throw Object.assign(new Error('Daemon status did not confirm the started instance.'), { code: 'daemon_identity_mismatch' });
      }
      if (start) device = await resolveActiveDeviceRuntime({ signal, forceProbe: true });
    }
    if (device.active && daemonAuthoritativeDeviceInstance && (device.handshake?.runtime_instance !== daemonAuthoritativeDeviceInstance
        || (device.discovery?.runtimeInstance && device.discovery.runtimeInstance !== daemonAuthoritativeDeviceInstance))) {
      daemonManagedBrowserOwnerState = 'unknown';
      throw Object.assign(new Error('Device handshake disagrees with daemon authority.'), { code: 'runtime_instance_mismatch' });
    }
    return device;
  }

  function getDeviceRuntimeDiagnostics() {
    if (!deviceRuntimeAdapter?.isMounted?.()) return null;
    if (typeof deviceRuntimeAdapter.getStatus === 'function') {
      return deviceRuntimeAdapter.getStatus();
    }
    return {
      mounted: true,
      native: Boolean(deviceRuntimeAdapter.isNativeTransport?.()),
      online: Boolean(deviceRuntimeAdapter.isOnline?.()),
      endpoint: deviceRuntimeAdapter.endpoint ?? null,
    };
  }

  function findSnapshotTargetRecord(snapshot, requestedTargetId = null) {
    const records = Array.isArray(snapshot?.records) ? snapshot.records : [];
    const req = typeof requestedTargetId === 'string' && requestedTargetId.trim()
      ? canonicalizeTargetKey(requestedTargetId)
      : '';
    if (req) {
      const exact = records.find((r) => r.key === req || (Array.isArray(r.aliases) && r.aliases.includes(req)));
      if (exact) return exact;
      const lowerReq = req.toLowerCase();
      const ci = records.find((r) => r.key.toLowerCase() === lowerReq
        || (Array.isArray(r.aliases) && r.aliases.some((a) => String(a).toLowerCase() === lowerReq)));
      if (ci) return ci;
      return null;
    }
    const sel = snapshot?.selected ? canonicalizeTargetKey(snapshot.selected) : '';
    if (sel) {
      // D2: If a target was explicitly bound/selected and is now missing/disconnected,
      // NEVER silently fall back to records[0] and misroute writes to another device.
      const found = records.find((r) => r.key === sel);
      return found || null;
    }
    return records[0] || null;
  }

  async function observeViaDeviceRuntime({
    targetId = null,
    maxWidth = undefined,
    maxHeight = undefined,
    zoom = null,
    coordinateMode = 'normalized_1000',
    overlay = 'none',
    includeAccessibility = false,
    format = 'png',
    quality = 80,
    context = null,
    signal = null,
    recordObservation = true,
  } = {}) {
    if (overlay === 'som') {
      const err = new Error('Overlay "som" is not supported by the active Rust cua-devices observe endpoint.');
      err.code = 'unsupported_capability';
      err.capability = 'som';
      throw err;
    }
    const scope = resolveCallScope(context);
    const snap = await deviceRuntimeAdapter.snapshot({ scope, signal });
    recordRustSnapshot(snap, { scope: resolveCallScope(context) });
    const effectiveTargetId = targetId || getSelectedTargetForScope(context) || null;
    const record = findSnapshotTargetRecord(snap, effectiveTargetId);
    if (!record) {
      const missingTargetId = effectiveTargetId || (snap?.selected ? canonicalizeTargetKey(snap.selected) : null);
      const err = new Error(missingTargetId
        ? `Target "${missingTargetId}" was not found in the active Rust cua-devices catalog.`
        : 'No targets are available in the active Rust cua-devices catalog.');
      err.code = 'target_not_found';
      if (missingTargetId) err.targetId = missingTargetId;
      throw err;
    }

    const srcW = Number(record.geometry?.source_px?.[0] || record.geometry?.logical_px?.[0] || 0);
    const srcH = Number(record.geometry?.source_px?.[1] || record.geometry?.logical_px?.[1] || 0);
    const logicalW = Number(record.geometry?.logical_px?.[0] || srcW || 0);
    const logicalH = Number(record.geometry?.logical_px?.[1] || srcH || 0);
    const originX = Number(record.geometry?.origin_px?.[0] || 0);
    const originY = Number(record.geometry?.origin_px?.[1] || 0);
    const obsScope = resolveObservationScope(context);
    const frameRefKey = `${obsScope}::${record.key}`;
    const prevRefEntry = rustLastFrameRefs.get(frameRefKey) || null;

    let roi = null;
    let resolvedZoom = null;
    if (zoom) {
      const previous = prevRefEntry?.frameRef?.binding;
      if (!(srcW > 0 && srcH > 0) || (coordinateMode === 'image_pixels' && (
        !previous || previous.runtime_instance !== snap.runtime_instance || previous.key !== record.key
        || previous.connection_generation !== record.connection.generation || previous.geometry_rev !== record.geometry.rev
      ))) {
        const err = new Error('Zoom requires current target geometry and image_pixels requires a matching prior frame.');
        err.code = 'stale_observation';
        throw err;
      }
      resolvedZoom = resolveZoomCropBounds(zoom, {
        coordinateMode,
        logicalSize: { width: srcW, height: srcH },
        lastObservation: prevRefEntry
          ? { cropBounds: prevRefEntry.cropBounds, imageSize: prevRefEntry.imageSize }
          : null,
      });
      if (resolvedZoom && Number.isFinite(resolvedZoom.width) && Number.isFinite(resolvedZoom.height)) {
        roi = {
          x: resolvedZoom.x,
          y: resolvedZoom.y,
          width: resolvedZoom.width,
          height: resolvedZoom.height,
        };
      }
    }

    const rustGridOverlaySupported = overlay === 'grid'
      && typeof deviceRuntimeAdapter?.hasCapability === 'function'
      && Boolean(deviceRuntimeAdapter.hasCapability('observe.overlay.grid.v1'));
    const rustOptions = encodeObserveOptionsToRust({
      passive: !recordObservation,
      // Server-side grid painting encodes the final raster in the requested format;
      // legacy JS fallback only supports PNG and keeps forcing PNG.
      format: overlay === 'grid' && !rustGridOverlaySupported ? 'png' : format,
      quality,
      maxWidth,
      maxHeight,
      roi,
      includeAccessibility,
    });
    const frame = await deviceRuntimeAdapter.observe({
      target: record.key,
      options: rustOptions,
      ...(rustGridOverlaySupported ? { overlay: 'grid' } : {}),
      signal,
    });

    let bytesBuf = Buffer.from(frame.bytes.buffer, frame.bytes.byteOffset, frame.bytes.byteLength);
    let mimeType = frame.encoding === 'jpeg' ? 'image/jpeg' : (frame.encoding === 'rgba_raw' ? 'application/octet-stream' : 'image/png');
    let imgW = frame.width || srcW;
    let imgH = frame.height || srcH;

    if (overlay === 'grid' && frame.applied_overlay === 'grid') {
      // Server already painted the grid onto the final raster before encoding:
      // never run JS applyGridOverlayToPng again (prevents double-painting).
      if (bytesBuf.length === 0) {
        const gridErr = new Error(`Grid overlay frame is empty (received ${mimeType}, 0 bytes).`);
        gridErr.code = 'grid_overlay_failed';
        throw gridErr;
      }
      if (mimeType === 'image/png') {
        try {
          const dim = parsePngDimensions(bytesBuf);
          if (dim?.width && dim?.height) {
            imgW = dim.width;
            imgH = dim.height;
          }
        } catch (err) {
          const gridErr = new Error(`Failed to validate Rust-rendered grid overlay PNG frame: ${err?.message || String(err)}`);
          gridErr.code = 'grid_overlay_failed';
          gridErr.cause = err;
          throw gridErr;
        }
      }
    } else if (overlay === 'grid') {
      // Legacy daemon or server that did not mark applied_overlay: fall back to JS PNG grid painting once.
      if (mimeType !== 'image/png' || bytesBuf.length === 0) {
        const gridErr = new Error(`Grid overlay requires a non-empty PNG frame (received ${mimeType}, ${bytesBuf.length} bytes).`);
        gridErr.code = 'grid_overlay_failed';
        throw gridErr;
      }
      try {
        bytesBuf = applyGridOverlayToPng(bytesBuf);
        const dim = parsePngDimensions(bytesBuf);
        if (dim?.width && dim?.height) {
          imgW = dim.width;
          imgH = dim.height;
        }
      } catch (err) {
        const gridErr = new Error(`Failed to render grid overlay onto PNG frame: ${err?.message || String(err)}`);
        gridErr.code = 'grid_overlay_failed';
        gridErr.cause = err;
        throw gridErr;
      }
    }

    const capturedAtMs = Number(frame.frame_ref?.captured_at_ms) || Date.now();
    const rustObservationId = decodeProtocolU64(frame.frame_ref?.observation_id);
    const observationId = allocateObservationId();
    const screenshotId = `${snap.runtime_instance || 'local'}:${record.key}:${rustObservationId || observationId}`;
    const effectiveCropBounds = frame.frame_ref?.transform?.crop_bounds ?? null;

    if (recordObservation && frame.frame_ref) {
      rustLastFrameRefs.set(frameRefKey, {
        frameRef: frame.frame_ref,
        screenshotId,
        observationId,
        rustObservationId,
        runtimeInstance: snap.runtime_instance,
        cropBounds: effectiveCropBounds,
        imageSize: { width: imgW, height: imgH },
        logicalSize: { width: logicalW || imgW, height: logicalH || imgH },
        sourceSize: { width: srcW || imgW, height: srcH || imgH },
        targetOrigin: { x: originX, y: originY },
      });
    }

    const takeoverActive = Boolean(
      record.control?.holder === 'human'
      || record.control?.kind === 'agent_pause'
      || snap.emergency_latched,
    );
    const controlledBy = record.control?.holder === 'human' ? 'human' : 'agent';
    const cursor = Array.isArray(frame.pointer) ? { x: frame.pointer[0], y: frame.pointer[1] } : null;
    const foregroundWindow = frame.active_window_title
      ? { title: frame.active_window_title }
      : null;

    return {
      ok: true,
      targetId: record.key,
      providerId: 'cua-devices',
      capturedAtMs,
      mimeType,
      imageBase64: bytesBuf.toString('base64'),
      imageSize: { width: imgW, height: imgH },
      logicalSize: { width: logicalW || imgW, height: logicalH || imgH },
      targetOrigin: { x: originX, y: originY },
      cropBounds: effectiveCropBounds,
      ...(resolvedZoom?.clamped
        ? { clamped: true, zoomClamped: true, requestedBounds: resolvedZoom.requestedBounds }
        : {}),
      cursor,
      foregroundWindow,
      takeoverActive,
      controlledBy,
      control: record.control,
      coordinateMode,
      overlay,
      applied_overlay: frame.applied_overlay ?? null,
      observationId,
      screenshotId,
      frameRef: frame.frame_ref,
      accessibility: frame.accessibility ?? { status: includeAccessibility ? 'unavailable' : 'not_requested', nodes: [] },
    };
  }

  async function actViaDeviceRuntime({
    targetId = null,
    actions = [],
    coordinateMode = 'normalized_1000',
    zoomRelative = false,
    observeAfter = true,
    observeOverlay = 'none',
    observeMaxWidth = undefined,
    observeMaxHeight = undefined,
    settleMs = undefined,
    rawOverrideHumanTakeover = undefined,
    requestId = '',
    screenshotId = null,
    observationId = null,
    panelEnvelope = null,
    preemptedEpoch = null,
    preemptedControl = null,
    boundBinding = null,
    isRelease = false,
    fromHumanPanel = false,
    timeoutMs = undefined,
    settings = activeSettings,
    context = {},
    signal = null,
  } = {}) {
    const nativeTransport = Boolean(deviceRuntimeAdapter?.isNativeTransport?.());
    // For non-native injected mock transports, honor local latched state first;
    // for native live daemons, always refresh snapshot so external unlatch takes effect immediately.
    if (!nativeTransport && emergencyState.latched) {
      return {
        ok: false,
        code: 'emergency_stop_latched',
        emergencyLatched: true,
        emergencyEpoch: encodeJsonSafeInt(emergencyState.epoch),
        executed: 0,
        results: [],
        message: 'Action blocked: Emergency Stop is latched. Clear Emergency Stop explicitly before resuming automation.',
      };
    }
    const scope = resolveCallScope(context);
    if (boundBinding) checkBinding(boundBinding);
    const snap = await deviceRuntimeAdapter.snapshot({ scope, signal });
    if (boundBinding) checkBinding(boundBinding, snap, { release: isRelease });
    recordRustSnapshot(snap, { scope });
    if (emergencyState.latched) {
      return {
        ok: false,
        code: 'emergency_stop_latched',
        emergencyLatched: true,
        emergencyEpoch: emergencyState.epoch,
        executed: 0,
        results: [],
        message: 'Action blocked: Emergency Stop is latched. Clear Emergency Stop explicitly before resuming automation.',
      };
    }

    const effectiveTargetId = targetId || getSelectedTargetForScope(context) || null;
    const record = findSnapshotTargetRecord(snap, effectiveTargetId);
    if (!record) {
      const missingTargetId = effectiveTargetId || (snap?.selected ? canonicalizeTargetKey(snap.selected) : null);
      return {
        ok: false,
        code: 'target_not_found',
        ...(missingTargetId ? { targetId: missingTargetId } : {}),
        executed: 0,
        results: [],
        message: missingTargetId
          ? `Target "${missingTargetId}" was not found in the active Rust cua-devices catalog.`
          : 'No targets are available in the active Rust cua-devices catalog.',
      };
    }

    const obsScope = resolveObservationScope(context);
    const frameRefKey = `${obsScope}::${record.key}`;
    const cachedRefEntry = rustLastFrameRefs.get(frameRefKey) || null;
    const cropBounds = cachedRefEntry?.cropBounds || cachedRefEntry?.frameRef?.transform?.crop_bounds || null;
    const srcW = Number(record.geometry?.source_px?.[0] || cachedRefEntry?.sourceSize?.width || 1);
    const srcH = Number(record.geometry?.source_px?.[1] || cachedRefEntry?.sourceSize?.height || 1);
    if (zoomRelative && (fromHumanPanel || !cachedRefEntry?.frameRef?.transform?.crop_bounds
      || cachedRefEntry.runtimeInstance !== snap.runtime_instance)) {
      return {
        ok: false, code: 'invalid_actions', targetId: record.key, executed: 0, results: [],
        message: 'zoomRelative=true requires a prior zoomed dive_observe on this target.',
      };
    }
    const translated = encodeActionStepsToRust(actions, {
      coordinateMode,
      zoomRelative: Boolean(zoomRelative),
      cropped: Boolean(cachedRefEntry?.frameRef?.transform?.crop_bounds),
      logicalSize: zoomRelative ? cropBounds : { width: srcW, height: srcH },
      imageSize: cachedRefEntry?.imageSize || null,
    });
    if (translated.error) {
      return {
        ok: false,
        code: 'invalid_actions',
        executed: 0,
        results: [],
        message: translated.error,
      };
    }
    if (translated.steps.length === 0 || translated.steps.length > 128) {
      return {
        ok: false,
        code: 'invalid_actions',
        executed: 0,
        results: [],
        message: 'dive_act requires 1..128 actions.',
      };
    }

    // Enforce background_strict on local targets for agent tool calls.
    const isLocalRec = record.kind === 'local_display' || record.kind === 'local_window' || record.key.startsWith('local:');
    if (!fromHumanPanel && isLocalRec && settings?.operationMode === 'background_strict' && translated.steps.some((s) => s.kind !== 'wait')) {
      return {
        ok: false,
        code: 'background_strict_denied',
        targetId: record.key,
        executed: 0,
        results: [],
        message: `Action denied: operationMode is background_strict on local target "${record.key}", so shared mouse/keyboard writes are disabled. Only wait actions are allowed.`,
      };
    }

    const binding = buildBindingFromTargetRecord(record, snap.runtime_instance);
    if (boundBinding) binding.connection_generation = toWireU64(boundBinding.connectionGeneration);
    let leaseEpoch = decodeProtocolU64(record.control?.epoch, 0);

    // Preserve panel-stamped geometryRev & leaseEpoch verbatim unless a fresh human preempt
    // (or the active gesture's confirmed post-begin epoch) advanced the epoch.
    if (fromHumanPanel && panelEnvelope && typeof panelEnvelope === 'object' && !isRelease) {
      if (panelEnvelope.geometryRev !== undefined && panelEnvelope.geometryRev !== null) {
        binding.geometry_rev = toWireU64(panelEnvelope.geometryRev, binding.geometry_rev);
      }
      if (panelEnvelope.leaseEpoch !== undefined && panelEnvelope.leaseEpoch !== null) {
        leaseEpoch = decodeProtocolU64(panelEnvelope.leaseEpoch, leaseEpoch);
      }
    }
    if (fromHumanPanel && preemptedEpoch !== null && preemptedEpoch !== undefined) {
      leaseEpoch = decodeProtocolU64(preemptedEpoch, leaseEpoch);
    }

    // Enforce explicit screenshotId / observationId geometry guard (fail closed with stale_observation on mismatch).
    let frameRef = undefined;
    const requestedShot = screenshotId !== null && screenshotId !== undefined && String(screenshotId).trim() !== ''
      ? String(screenshotId).trim()
      : (observationId !== null && observationId !== undefined && String(observationId).trim() !== ''
          ? String(observationId).trim()
          : null);
    if (!fromHumanPanel) {
      if (requestedShot !== null) {
        const matchesCached = Boolean(
          cachedRefEntry
          && cachedRefEntry.runtimeInstance === snap.runtime_instance
          && (requestedShot === cachedRefEntry.screenshotId || requestedShot === String(cachedRefEntry.observationId)),
        );
        if (!matchesCached) {
          return {
            ok: false,
            code: 'stale_observation',
            targetId: record.key,
            requestedScreenshotId: requestedShot,
            latestScreenshotId: cachedRefEntry?.screenshotId ?? null,
            executed: 0,
            results: [],
            message: `Stale observation guard rejected action: requested screenshotId "${requestedShot}" does not match current observation "${cachedRefEntry?.screenshotId ?? 'none'}" for "${record.key}".`,
          };
        }
        frameRef = cachedRefEntry.frameRef;
      } else if (cachedRefEntry && cachedRefEntry.runtimeInstance === snap.runtime_instance) {
        frameRef = cachedRefEntry.frameRef;
      }
    }

    // H2 + D3: Preserve exact tri-state override_human_takeover (true / false / omitted)
    // and explicit top-level DeviceIpcRequest::Act.actor_origin ("human" only for trusted Preview panel, "agent" for all tools).
    const explicitOverride = typeof rawOverrideHumanTakeover === 'boolean'
      ? rawOverrideHumanTakeover
      : undefined;
    const actorOrigin = fromHumanPanel ? 'human' : 'agent';
    const ownerId = resolveCallOwner(context, fromHumanPanel ? 'dive-preview' : 'kiki-dive');
    const callId = resolveCallId(context.callId || requestId, fromHumanPanel ? 'panel-act' : 'act');
    const envelope = {
      binding,
      lease_epoch: leaseEpoch,
      owner_id: ownerId,
      ...(frameRef ? { frame_ref: frameRef } : {}),
      call_id: callId,
      coordinate_mode: toRustCoordinateMode(coordinateMode, { zoomRelative, cropped: Boolean(frameRef?.transform?.crop_bounds) }),
      steps: translated.steps,
      // When JS follows up with observeViaDeviceRuntime (after settleMs), keep observe_after: false
      // so Rust does not perform an unrequested duplicate capture before settleMs elapses.
      observe_after: false,
      ...(!fromHumanPanel && explicitOverride !== undefined
        ? { override_human_takeover: explicitOverride }
        : {}),
    };

    const releaseWatch = !fromHumanPanel ? retainScopeWatch(context, snap) : null;
    let receipt;
    try {
      if (releaseWatch && context.origin === 'tool' && context.bindControl && context.sessionId && context.workspaceId) {
        await context.bindControl({ runtimeInstance: snap.runtime_instance,
          emergencyEpoch: encodeDecimalIntString(snap.emergency_epoch), domains: ['all', ...record.input_domains.map(String)] });
      }
      if (boundBinding) checkBinding(boundBinding, snap, { release: isRelease });
      receipt = await deviceRuntimeAdapter.act(envelope, {
        signal,
        actorOrigin,
        includeHostToken: Boolean(fromHumanPanel),
        ...(timeoutMs !== undefined ? { timeoutMs } : {}),
      });
    } catch (err) {
      const isUnknownDelivery = isUnknownDeliveryError(err);
      return {
        ok: false,
        code: isUnknownDelivery ? 'delivery_unknown_after_send' : (err?.code || 'act_failed'),
        targetId: record.key,
        executed: 0,
        results: [],
        ...(isUnknownDelivery ? { remoteRequestSent: true, deliveryStatus: 'unknown' } : {}),
        ...(err?.capability ? { capability: err.capability } : {}),
        ...(err?.domain ? { domain: err.domain } : {}),
        ...(err?.epoch !== undefined ? { epoch: err.epoch } : {}),
        message: redactRuntimeMessage(err?.message || String(err)),
      };
    } finally {
      releaseWatch?.();
    }

    const receiptCleanupFields = receipt.cleanup_unconfirmed
      ? {
          cleanupConfirmed: false,
          cleanupUnconfirmed: receipt.cleanup_unconfirmed,
          cleanup_unconfirmed: receipt.cleanup_unconfirmed,
        }
      : {};
    const receiptObserveErrorFields = receipt.observe_after_error
      ? {
          observeAfterFailed: true,
          observeAfterError: receipt.observe_after_error,
          observe_after_error: receipt.observe_after_error,
        }
      : {};

    if (
      receipt.delivery_status === 'not_dispatched'
      || receipt.delivery_status === 'unknown'
      || Boolean(receipt.error_code)
    ) {
      return {
        ok: false,
        code: receipt.error_code || (receipt.delivery_status === 'unknown' ? 'delivery_unknown' : 'act_rejected'),
        targetId: record.key,
        executed: receipt.completed_steps,
        deliveryStatus: receipt.delivery_status,
        outcome: receipt.outcome,
        deduplicated: receipt.deduplicated,
        ...(receipt.delivery_status === 'unknown' ? { remoteRequestSent: true } : {}),
        ...receiptCleanupFields,
        ...receiptObserveErrorFields,
        receipt,
        message: redactRuntimeMessage(
          receipt.error_message || `Action ended with delivery_status="${receipt.delivery_status}" (${receipt.outcome}).`,
        ),
      };
    }

    if (receipt.evidence_ref) {
      const evRustObsId = decodeProtocolU64(receipt.evidence_ref.observation_id);
      const evObsId = allocateObservationId();
      rustLastFrameRefs.set(frameRefKey, {
        frameRef: receipt.evidence_ref,
        screenshotId: `${snap.runtime_instance || 'local'}:${record.key}:${evRustObsId || evObsId}`,
        observationId: evObsId,
        rustObservationId: evRustObsId,
        runtimeInstance: snap.runtime_instance,
        cropBounds: receipt.evidence_ref.transform?.crop_bounds || null,
        imageSize: cachedRefEntry?.imageSize || null,
        logicalSize: cachedRefEntry?.logicalSize || null,
        sourceSize: cachedRefEntry?.sourceSize || null,
        targetOrigin: cachedRefEntry?.targetOrigin || null,
      });
    }

    const actionSummary = {
      ok: true,
      targetId: record.key,
      driverBackend: 'cua-devices',
      executed: receipt.completed_steps,
      deliveryStatus: receipt.delivery_status,
      outcome: receipt.outcome,
      deduplicated: receipt.deduplicated,
      ...receiptCleanupFields,
      ...receiptObserveErrorFields,
      ...(preemptedControl ? { control: preemptedControl } : (record.control ? { control: record.control } : {})),
      receipt,
    };

    if (!fromHumanPanel && receipt.delivery_status !== 'not_dispatched' && receipt.delivery_status !== 'unknown') {
      const coordModeStr = String(envelope.coordinate_mode || 'normalized1000');
      const isNorm01 = coordModeStr === 'normalized01' || coordModeStr === 'target_normalized01';
      const scaleCoord = (v) => {
        const n = Number(v);
        if (!Number.isFinite(n)) return null;
        return isNorm01 ? Math.round(n * 1000 * 100) / 100 : n;
      };
      const traceSteps = [];
      for (const step of translated.steps) {
        if (step.kind === 'type') {
          traceSteps.push({ kind: 'type', redacted: true });
        } else if (step.kind === 'click' || step.kind === 'double_click' || step.kind === 'mouse_down' || step.kind === 'mouse_up' || step.kind === 'move') {
          traceSteps.push({
            kind: step.kind,
            x: scaleCoord(step.x),
            y: scaleCoord(step.y),
            ...(step.button ? { button: step.button } : {}),
          });
        } else if (step.kind === 'drag' || step.kind === 'swipe') {
          const sx = scaleCoord(step.start_x ?? step.x);
          const sy = scaleCoord(step.start_y ?? step.y);
          const ex = scaleCoord(step.end_x ?? step.x2);
          const ey = scaleCoord(step.end_y ?? step.y2);
          traceSteps.push({
            kind: step.kind,
            x: sx,
            y: sy,
            x2: ex,
            y2: ey,
            ...(step.button ? { button: step.button } : {}),
          });
        } else if (step.kind === 'scroll') {
          traceSteps.push({
            kind: 'scroll',
            x: scaleCoord(step.x),
            y: scaleCoord(step.y),
            deltaX: Number(step.delta_x || 0),
            deltaY: Number(step.delta_y || 0),
          });
        } else {
          traceSteps.push({ kind: step.kind });
        }
      }
      const traceEvent = jsonSafeClone({
        type: 'aiActionTrace',
        scope,
        targetId: record.key,
        targetKey: record.key,
        runtimeInstance: snap.runtime_instance || null,
        connectionGeneration: encodeJsonSafeInt(record.connection?.generation ?? 0),
        connectionGenerationStr: encodeDecimalIntString(record.connection?.generation ?? 0),
        geometryRev: encodeJsonSafeInt(record.geometry?.rev ?? 0),
        coordinateMode: coordModeStr,
        normalizedCoordinateSpace: isNorm01 ? 'normalized1000' : coordModeStr,
        callId,
        deliveryStatus: receipt.delivery_status,
        executed: receipt.completed_steps,
        timestampMs: Date.now(),
        steps: traceSteps,
      });
      broadcastCatalogEvent(traceEvent, { scope });
      broadcastStreamEvent(traceEvent, { scope });
    }

    if (!fromHumanPanel && observeAfter) {
      const isPassiveLocal = isLocalRec && translated.steps.every((s) => s.kind === 'wait');
      const hasExplicitSettle = settleMs !== undefined && settleMs !== null && settleMs !== '';
      const waitSettle = hasExplicitSettle
        ? Math.max(0, Math.round(Number(settleMs) || 0))
        : (isPassiveLocal ? 0 : DEFAULT_ACT_SETTLE_MS);
      if (waitSettle > 0) {
        try {
          await sleepMs(waitSettle, signal);
        } catch (settleErr) {
          return {
            ...actionSummary,
            observeAfterFailed: true,
            observeAfterError: settleErr?.message || String(settleErr),
            observeAfterErrorCode: settleErr?.code || 'cancelled',
          };
        }
      }
      try {
        const obs = await observeViaDeviceRuntime({
          targetId: record.key,
          maxWidth: observeMaxWidth,
          maxHeight: observeMaxHeight,
          coordinateMode,
          overlay: observeOverlay || 'none',
          context,
          signal,
          recordObservation: true,
        });
        return {
          ok: true,
          withObservation: true,
          observation: obs,
          actionSummary,
        };
      } catch (obsErr) {
        return {
          ...actionSummary,
          observeAfterFailed: true,
          observeAfterError: obsErr?.message || String(obsErr),
          observeAfterErrorCode: obsErr?.code || 'observe_failed',
        };
      }
    }

    return actionSummary;
  }
  function getAdapterNegotiatedCapabilities() {
    if (!deviceRuntimeAdapter?.isMounted?.()) {
      return {
        handshaked: false,
        snapshot: false,
        emergencyStop: false,
        lifecycle: false,
        takeover: false,
        screenV2: false,
        windowRescue: false,
        transientCredentials: false,
        observeGridOverlay: false,
      };
    }
    if (typeof deviceRuntimeAdapter.getNegotiatedCapabilities === 'function') {
      return deviceRuntimeAdapter.getNegotiatedCapabilities();
    }
    return {
      handshaked: false,
      snapshot: false,
      emergencyStop: false,
      lifecycle: false,
      takeover: false,
      screenV2: false,
      windowRescue: false,
      transientCredentials: false,
      observeGridOverlay: false,
    };
  }
  const operatorSessionsCache = {
    at: 0,
    sessions: [],
    endpoint: '',
    syncedOnce: false,
    activeStatusUnsupported: false,
  };
  let operatorSessionsRefreshFlight = null;
  const MAX_ARTIFACT_INLINE_IMAGE_BYTES = 4 * 1024 * 1024;
  const OPERATOR_SESSIONS_CACHE_TTL_MS = 15_000;
  const MAX_KNOWN_TASK_PROTOCOL_ENTRIES = 512;
  const MAX_KNOWN_SESSION_SCOPE_ENTRIES = 256;

  function resolveEffectiveIpcEndpoint() {
    return resolveOperatorIpcEndpoint({ ipcEndpoint: bridgeIpcEndpoint, env });
  }

  function resolveCliSpawnProcess() {
    return cliSpawnProcess || spawnProcess || undefined;
  }

  function syncOperatorMcpPoolConfig(settings = activeSettings) {
    if (!ownsOperatorMcpPool || typeof operatorMcpPool.configure !== 'function') return;
    const patch = {};
    if (settings?.operatorMcpIdleTimeoutMs !== undefined) patch.idleTimeoutMs = settings.operatorMcpIdleTimeoutMs;
    if (settings?.operatorMcpBootTimeoutMs !== undefined) patch.bootTimeoutMs = settings.operatorMcpBootTimeoutMs;
    if (settings?.operatorMcpRpcTimeoutMs !== undefined) patch.rpcTimeoutMs = settings.operatorMcpRpcTimeoutMs;
    if (settings?.operatorMcpShutdownGraceMs !== undefined) patch.shutdownGraceMs = settings.operatorMcpShutdownGraceMs;
    if (Object.keys(patch).length > 0) {
      operatorMcpPool.configure(patch);
    }
  }

  function resolveOperatorRpcTimeoutMs(settings = activeSettings) {
    if (settings?.operatorMcpRpcTimeoutMs !== undefined) return settings.operatorMcpRpcTimeoutMs;
    return baseOperatorMcpConfig.rpcTimeoutMs;
  }

  function resolveOperatorMcpPool(settings = activeSettings) {
    if (operatorMcpMode === 'cli') return null;
    syncOperatorMcpPoolConfig(settings);
    if (operatorMcpMode === 'mcp') return operatorMcpPool;
    // Default 'auto': use persistent kikidive mcp for real binaries; keep CLI-only custom spawnProcess test stubs intact.
    return resolveCliSpawnProcess() ? null : operatorMcpPool;
  }

  function operatorTaskMapKey(endpoint, taskId) {
    return `${endpoint || 'default'}::${taskId}`;
  }

  function rememberTaskProtocol(endpoint, taskId, version) {
    if (!taskId || (version !== 1 && version !== 2)) return;
    const key = operatorTaskMapKey(endpoint, taskId);
    if (knownTaskProtocolByKey.has(key)) {
      knownTaskProtocolByKey.delete(key);
    }
    knownTaskProtocolByKey.set(key, version);
    if (knownTaskProtocolByKey.size > MAX_KNOWN_TASK_PROTOCOL_ENTRIES) {
      const oldestKey = knownTaskProtocolByKey.keys().next().value;
      if (oldestKey !== undefined) knownTaskProtocolByKey.delete(oldestKey);
    }
  }

  function getKnownTaskProtocol(endpoint, taskId) {
    if (!taskId) return null;
    const exact = knownTaskProtocolByKey.get(operatorTaskMapKey(endpoint, taskId));
    if (exact === 1 || exact === 2) return exact;
    const defaultExact = knownTaskProtocolByKey.get(operatorTaskMapKey(resolveEffectiveIpcEndpoint(), taskId));
    if (defaultExact === 1 || defaultExact === 2) return defaultExact;
    const suffix = `::${taskId}`;
    for (const [key, version] of knownTaskProtocolByKey.entries()) {
      if (key.endsWith(suffix)) return version;
    }
    return null;
  }

  function cloneOperatorScope(scope, { forceInteractiveWrites = false } = {}) {
    if (!scope || typeof scope !== 'object') return null;
    const touchesLocal = Boolean(scope.touchesLocal);
    const writesLocal = forceInteractiveWrites ? touchesLocal : Boolean(scope.writesLocal);
    const remoteTargets = Array.isArray(scope.remoteTargets)
      ? scope.remoteTargets.map((r) => ({
          targetId: r.targetId,
          writes: forceInteractiveWrites ? true : Boolean(r.writes),
        }))
      : [];
    const takeoverTouchKeys = new Set(scope.takeoverTouchKeys || []);
    const writeResourceKeys = new Set(scope.writeResourceKeys || []);
    if (forceInteractiveWrites) {
      for (const k of takeoverTouchKeys) {
        writeResourceKeys.add(k);
      }
    }
    return {
      ok: true,
      touchesLocal,
      writesLocal,
      localTargetIds: new Set(scope.localTargetIds || (touchesLocal ? ['local:desktop'] : [])),
      remoteTargets,
      phoneTargets: new Set(scope.phoneTargets || []),
      takeoverTouchKeys,
      writeResourceKeys,
    };
  }

  function rememberSessionTargetScope(sessionId, scope, targetSummary = '') {
    if (!sessionId || !scope) return;
    const cloned = cloneOperatorScope(scope, { forceInteractiveWrites: false });
    if (knownSessionTargetScopes.has(sessionId)) {
      knownSessionTargetScopes.delete(sessionId);
    }
    knownSessionTargetScopes.set(sessionId, {
      targetSummary: targetSummary || '',
      scope: cloned,
      updatedAtMs: Date.now(),
    });
    if (knownSessionTargetScopes.size > MAX_KNOWN_SESSION_SCOPE_ENTRIES) {
      const oldest = knownSessionTargetScopes.keys().next().value;
      if (oldest !== undefined) knownSessionTargetScopes.delete(oldest);
    }
  }

  function buildScopeFromTargetSummary(summary, { writeDefault = true } = {}) {
    const parsed = parseTargetSummaryToResourceKeys(summary, { writeDefault });
    return {
      ok: true,
      touchesLocal: parsed.touchesLocal,
      writesLocal: parsed.writesLocal,
      localTargetIds: new Set(parsed.touchesLocal ? ['local:desktop'] : []),
      remoteTargets: [...parsed.remoteIds].map((id) => ({ targetId: id, writes: writeDefault })),
      phoneTargets: new Set(parsed.phoneIds),
      takeoverTouchKeys: parsed.touchKeys,
      writeResourceKeys: parsed.writeKeys,
    };
  }

  function buildScopeFromResources(resources, { forceInteractiveWrites = false } = {}) {
    const touchKeys = new Set();
    const writeKeys = new Set();
    const remoteTargets = [];
    const phoneTargets = new Set();
    let touchesLocal = false;
    let writesLocal = false;
    for (const res of (Array.isArray(resources) ? resources : [])) {
      const canonical = canonicalResourceKeyFromDaemonKey(res?.key);
      if (!canonical) continue;
      const isWrite = forceInteractiveWrites || res?.access === 'write';
      touchKeys.add(canonical);
      if (isWrite) writeKeys.add(canonical);
      if (canonical === 'local') {
        touchesLocal = true;
        if (isWrite) writesLocal = true;
      } else if (canonical.startsWith('remote:')) {
        remoteTargets.push({ targetId: canonical.slice('remote:'.length), writes: isWrite });
      } else if (canonical.startsWith('phone:')) {
        phoneTargets.add(canonical);
      }
    }
    return {
      ok: true,
      touchesLocal,
      writesLocal,
      localTargetIds: new Set(touchesLocal ? ['local:desktop'] : []),
      remoteTargets,
      phoneTargets,
      takeoverTouchKeys: touchKeys,
      writeResourceKeys: writeKeys,
    };
  }

  function buildScopeFromTrackedEntry(entry, { forceInteractiveWrites = true } = {}) {
    if (!entry) return null;
    const remoteIds = entry.remoteTargetIds instanceof Set ? [...entry.remoteTargetIds] : [];
    const remoteTargets = remoteIds.map((id) => ({ targetId: id, writes: forceInteractiveWrites || true }));
    return cloneOperatorScope({
      touchesLocal: Boolean(entry.touchesLocal),
      writesLocal: Boolean(entry.writesLocal),
      localTargetIds: entry.localTargetIds,
      remoteTargets,
      phoneTargets: entry.phoneTargetIds,
      takeoverTouchKeys: entry.takeoverTouchKeys,
      writeResourceKeys: entry.writeResourceKeys,
    }, { forceInteractiveWrites });
  }

  function deleteTrackedOperatorEntry(entry) {
    if (!entry || !entry.mapKey) return;
    if (activeOperatorTasks.get(entry.mapKey) === entry) {
      activeOperatorTasks.delete(entry.mapKey);
    }
  }

  function findTrackedOperatorEntryByTaskId(taskId, preferredEndpoint = '') {
    if (!taskId) return null;
    if (preferredEndpoint) {
      const exact = activeOperatorTasks.get(operatorTaskMapKey(preferredEndpoint, taskId));
      if (exact) return exact;
    }
    const defaultExact = activeOperatorTasks.get(operatorTaskMapKey(resolveEffectiveIpcEndpoint(), taskId));
    if (defaultExact) return defaultExact;
    for (const entry of activeOperatorTasks.values()) {
      if (entry.taskId === taskId) return entry;
    }
    return null;
  }

  function canonicalResourceKeyFromDaemonKey(keyObj) {
    if (!keyObj || typeof keyObj !== 'object') return null;
    if (keyObj.kind === 'local') return 'local';
    if (keyObj.kind === 'phone' && typeof keyObj.id === 'string' && keyObj.id.trim()) {
      return `phone:${keyObj.id.trim()}`;
    }
    if (keyObj.kind === 'remote' && typeof keyObj.id === 'string' && keyObj.id.trim()) {
      return `remote:${keyObj.id.trim()}`;
    }
    if (keyObj.kind === 'ego_space' && typeof keyObj.id === 'string' && keyObj.id.trim()) {
      return `ego:${keyObj.id.trim()}`;
    }
    if (keyObj.kind === 'ego_shared') return 'ego:shared';
    if (keyObj.kind === 'custom' && typeof keyObj.id === 'string' && keyObj.id.trim()) {
      return keyObj.id.trim();
    }
    return null;
  }

  function syncTrackedEntryResourcesFromDaemon(entry, resources) {
    if (!entry || !Array.isArray(resources) || resources.length === 0) return;
    const touchKeys = new Set();
    const writeKeys = new Set();
    const remoteIds = new Set();
    const phoneIds = new Set();
    let touchesLocal = false;
    let writesLocal = false;
    for (const res of resources) {
      const canonical = canonicalResourceKeyFromDaemonKey(res?.key);
      if (!canonical) continue;
      const isWrite = res?.access === 'write';
      touchKeys.add(canonical);
      if (isWrite) writeKeys.add(canonical);
      if (canonical === 'local') {
        touchesLocal = true;
        if (isWrite) writesLocal = true;
      } else if (canonical.startsWith('remote:')) {
        remoteIds.add(canonical.slice('remote:'.length));
      } else if (canonical.startsWith('phone:')) {
        phoneIds.add(canonical);
      }
    }
    if (touchKeys.size > 0) {
      entry.takeoverTouchKeys = touchKeys;
      entry.writeResourceKeys = writeKeys;
      entry.touchesLocal = touchesLocal;
      entry.writesLocal = writesLocal;
      entry.remoteTargetIds = remoteIds;
      entry.phoneTargetIds = phoneIds;
    }
  }

  function parseTargetSummaryToResourceKeys(summary, { writeDefault = true } = {}) {
    const touchKeys = new Set();
    const writeKeys = new Set();
    const remoteIds = new Set();
    const phoneIds = new Set();
    let touchesLocal = false;
    let writesLocal = false;
    if (typeof summary !== 'string' || !summary.trim()) {
      return { touchKeys, writeKeys, remoteIds, phoneIds, touchesLocal, writesLocal };
    }
    const raw = summary.trim();
    if (raw.toLowerCase() === 'none' || raw.toLowerCase() === 'pure_tools' || raw.toLowerCase() === 'tools_only') {
      return { touchKeys, writeKeys, remoteIds, phoneIds, touchesLocal, writesLocal };
    }
    // Extract tokens from formats like "local:primary", "phone:A", "remote:uu:demo", "split(display:primary, phone:A)"
    const inner = raw.includes('(') && raw.endsWith(')')
      ? raw.slice(raw.indexOf('(') + 1, -1)
      : raw;
    const tokens = inner.split(/[,;+\s]+/).map((t) => t.trim()).filter(Boolean);
    for (const tok of tokens) {
      const lower = tok.toLowerCase();
      if (lower.startsWith('local:') || lower.startsWith('display:') || lower === 'local') {
        touchesLocal = true;
        touchKeys.add('local');
        if (writeDefault) {
          writesLocal = true;
          writeKeys.add('local');
        }
        continue;
      }
      const phoneRest = stripPrefixIgnoreCase(tok, 'phone:');
      if (phoneRest !== null) {
        if (phoneRest && phoneRest.toLowerCase() !== 'auto') {
          const key = `phone:${phoneRest}`;
          touchKeys.add(key);
          phoneIds.add(key);
          if (writeDefault) writeKeys.add(key);
        }
        continue;
      }
      const remoteRest = stripPrefixIgnoreCase(tok, 'remote:');
      if (remoteRest !== null) {
        if (remoteRest && remoteRest.toLowerCase() !== 'auto') {
          const key = `remote:${remoteRest}`;
          touchKeys.add(key);
          remoteIds.add(remoteRest);
          if (writeDefault) writeKeys.add(key);
        }
        continue;
      }
      if (/^(?:uu|pve|v42|vnc):/i.test(tok)) {
        const key = `remote:${tok}`;
        touchKeys.add(key);
        remoteIds.add(tok);
        if (writeDefault) writeKeys.add(key);
      }
    }
    return { touchKeys, writeKeys, remoteIds, phoneIds, touchesLocal, writesLocal };
  }

  function updateTrackedOperatorTaskFromView(entryOrTaskId, view) {
    if (!view || typeof view !== 'object') return;
    const entry = typeof entryOrTaskId === 'string'
      ? findTrackedOperatorEntryByTaskId(entryOrTaskId)
      : entryOrTaskId;
    if (!entry) return;
    entry.state = view.state || entry.state;
    entry.updatedAtMs = Date.now();
    if (Array.isArray(view.resources) && view.resources.length > 0) {
      syncTrackedEntryResourcesFromDaemon(entry, view.resources);
    }
    if (view.binding) {
      entry.binding = view.binding;
    }
    if (view.state === 'finished') {
      entry.lastReceipt = view.receipt || null;
      deleteTrackedOperatorEntry(entry);
    }
  }

  function stripPrefixIgnoreCase(value, prefix) {
    if (typeof value !== 'string' || value.length < prefix.length) return null;
    if (value.slice(0, prefix.length).toLowerCase() !== prefix) return null;
    return value.slice(prefix.length).trim();
  }

  function analyzeOperatorContractTargets(contract, { schemaVersion = contract?.schema_version || 1 } = {}) {
    const isObserveOnly = contract?.mode === 'observe';
    const localTargetIds = new Set();
    const remoteTargets = [];
    const phoneTargets = new Set();
    const takeoverTouchKeys = new Set();
    const writeResourceKeys = new Set();
    let touchesLocal = false;
    let writesLocal = false;

    if (contract.surfaces && Array.isArray(contract.surfaces.tiles)) {
      for (const tile of contract.surfaces.tiles) {
        const ref = String(tile.ref || '').trim();
        const isDirectWrite = contract.mode !== 'observe' && tile.mode === 'direct';
        const displayPart = stripPrefixIgnoreCase(ref, 'display:');
        if (displayPart !== null) {
          const mappedId = displayPart.toLowerCase() === 'primary'
            ? 'local:primary'
            : (displayPart || 'local:desktop');
          touchesLocal = true;
          takeoverTouchKeys.add('local');
          if (isDirectWrite) {
            writesLocal = true;
            writeResourceKeys.add('local');
          }
          localTargetIds.add(mappedId);
          continue;
        }
        const remotePart = stripPrefixIgnoreCase(ref, 'remote:');
        if (remotePart !== null) {
          if (remotePart) {
            const normalizedRemoteId = remotePart.toLowerCase() === 'auto' ? 'auto' : remotePart;
            remoteTargets.push({ targetId: normalizedRemoteId, writes: isDirectWrite });
            if (normalizedRemoteId !== 'auto') {
              takeoverTouchKeys.add(`remote:${normalizedRemoteId}`);
              if (isDirectWrite) writeResourceKeys.add(`remote:${normalizedRemoteId}`);
            }
          }
          continue;
        }
        const phonePart = stripPrefixIgnoreCase(ref, 'phone:');
        if (phonePart !== null) {
          phoneTargets.add(ref);
          if (phonePart && phonePart.toLowerCase() !== 'auto') {
            takeoverTouchKeys.add(`phone:${phonePart}`);
            if (isDirectWrite) writeResourceKeys.add(`phone:${phonePart}`);
          }
          continue;
        }
        if (stripPrefixIgnoreCase(ref, 'camera:') !== null) {
          continue;
        }
      }
      return {
        ok: true,
        isObserveOnly,
        touchesLocal,
        writesLocal,
        localTargetIds,
        remoteTargets,
        phoneTargets,
        takeoverTouchKeys,
        writeResourceKeys,
      };
    }

    // Explicit `"target": null` in schema_version 2 => pure software tools (zero physical device target).
    if (contract.target === null && schemaVersion === 2) {
      return {
        ok: true,
        isObserveOnly,
        pureTools: true,
        touchesLocal: false,
        writesLocal: false,
        localTargetIds,
        remoteTargets,
        phoneTargets,
        takeoverTouchKeys,
        writeResourceKeys,
      };
    }

    if (typeof contract.target === 'string' && contract.target.trim()) {
      const target = contract.target.trim();
      const isWrite = contract.mode !== 'observe';
      if (stripPrefixIgnoreCase(target, 'local:window:') !== null) {
        return {
          ok: false,
          error: 'unsupported_target',
          detail: `Operator contract does not support window-scoped target "${target}"; use atomic dive_windows / dive_observe / dive_act tools instead.`,
        };
      }
      if (target.toLowerCase() === 'local:desktop' || isLocalTargetId(target)) {
        touchesLocal = true;
        writesLocal = isWrite;
        localTargetIds.add(target);
        takeoverTouchKeys.add('local');
        if (writesLocal) writeResourceKeys.add('local');
        return {
          ok: true,
          isObserveOnly,
          touchesLocal,
          writesLocal,
          localTargetIds,
          remoteTargets,
          phoneTargets,
          takeoverTouchKeys,
          writeResourceKeys,
        };
      }
      const phonePart = stripPrefixIgnoreCase(target, 'phone:');
      if (phonePart !== null) {
        phoneTargets.add(target);
        if (phonePart && phonePart.toLowerCase() !== 'auto') {
          takeoverTouchKeys.add(`phone:${phonePart}`);
          if (isWrite) writeResourceKeys.add(`phone:${phonePart}`);
        }
        return {
          ok: true,
          isObserveOnly,
          touchesLocal: false,
          writesLocal: false,
          localTargetIds,
          remoteTargets,
          phoneTargets,
          takeoverTouchKeys,
          writeResourceKeys,
        };
      }
      if (stripPrefixIgnoreCase(target, 'camera:') !== null) {
        return {
          ok: true,
          isObserveOnly,
          touchesLocal: false,
          writesLocal: false,
          localTargetIds,
          remoteTargets,
          phoneTargets,
          takeoverTouchKeys,
          writeResourceKeys,
        };
      }
      const strippedRemote = stripPrefixIgnoreCase(target, 'remote:');
      const rawRemoteId = strippedRemote !== null ? strippedRemote : target;
      if (rawRemoteId) {
        const normalizedRemoteId = rawRemoteId.toLowerCase() === 'auto' ? 'auto' : rawRemoteId;
        remoteTargets.push({ targetId: normalizedRemoteId, writes: isWrite });
        if (normalizedRemoteId !== 'auto') {
          takeoverTouchKeys.add(`remote:${normalizedRemoteId}`);
          if (isWrite) writeResourceKeys.add(`remote:${normalizedRemoteId}`);
        }
      }
      return {
        ok: true,
        isObserveOnly,
        touchesLocal: false,
        writesLocal: false,
        localTargetIds,
        remoteTargets,
        phoneTargets,
        takeoverTouchKeys,
        writeResourceKeys,
      };
    }

    // Both target and surfaces omitted -> default local:desktop.
    touchesLocal = true;
    writesLocal = contract.mode !== 'observe';
    localTargetIds.add('local:desktop');
    takeoverTouchKeys.add('local');
    if (writesLocal) writeResourceKeys.add('local');
    return {
      ok: true,
      isObserveOnly,
      touchesLocal,
      writesLocal,
      localTargetIds,
      remoteTargets,
      phoneTargets,
      takeoverTouchKeys,
      writeResourceKeys,
    };
  }

  function canonicalKeyForTargetCheck({ isLocal, targetId = '' }) {
    if (isLocal) return 'local';
    const cleanId = typeof targetId === 'string' ? targetId.trim() : '';
    if (!cleanId) return '';
    const phoneRest = stripPrefixIgnoreCase(cleanId, 'phone:');
    if (phoneRest !== null) return phoneRest ? `phone:${phoneRest}` : '';
    const remoteRest = stripPrefixIgnoreCase(cleanId, 'remote:');
    return `remote:${remoteRest !== null ? remoteRest : cleanId}`;
  }

  function operatorTaskBlocksAtomicWrite(entry, { isLocal, targetId = '' }) {
    if (!entry || entry.state === 'finished' || entry.state === 'queued') return false;
    const key = canonicalKeyForTargetCheck({ isLocal, targetId });
    if (!key) return false;
    if (entry.writeResourceKeys instanceof Set) {
      return entry.writeResourceKeys.has(key);
    }
    if (isLocal) return entry.writesLocal === true;
    const cleanId = typeof targetId === 'string' ? targetId.trim() : '';
    const stripped = stripPrefixIgnoreCase(cleanId, 'remote:');
    const rawId = stripped !== null ? stripped : cleanId;
    return entry.remoteTargetIds?.has(rawId) === true;
  }

  function reconcileHydratedSessions(activeSessions, { endpoint, binaryPath }) {
    const activeDaemonKeys = new Set();
    const list = Array.isArray(activeSessions) ? activeSessions : [];
    for (const sess of list) {
      if (!sess || typeof sess !== 'object') continue;
      if (sess.session_id) {
        rememberSessionTargetScope(
          sess.session_id,
          buildScopeFromTargetSummary(sess.target_summary, { writeDefault: true }),
          sess.target_summary,
        );
      }
      const queuedList = Array.isArray(sess.queued) ? sess.queued : [];
      for (const q of queuedList) {
        if (q?.task_id) {
          rememberTaskProtocol(endpoint, q.task_id, 2);
          const qKey = operatorTaskMapKey(endpoint, q.task_id);
          activeDaemonKeys.add(qKey);
          if (!activeOperatorTasks.has(qKey)) {
            const qKeys = parseTargetSummaryToResourceKeys(sess.target_summary, { writeDefault: false });
            activeOperatorTasks.set(qKey, {
              mapKey: qKey,
              taskId: q.task_id,
              sessionId: sess.session_id || '',
              protocolVersion: 2,
              hydratedFromDaemon: true,
              state: 'queued',
              sessionState: sess.state || 'running',
              detached: true,
              mode: q.mode || 'read_only',
              engine: sess.engine || '',
              provider: sess.provider || null,
              model: sess.model || '',
              targetSummary: sess.target_summary || '',
              queuedCount: 0,
              pendingInput: null,
              touchesLocal: qKeys.touchesLocal,
              writesLocal: false,
              takeoverTouchKeys: qKeys.touchKeys,
              writeResourceKeys: new Set(),
              localTargetIds: new Set(qKeys.touchesLocal ? ['local:desktop'] : []),
              remoteTargetIds: qKeys.remoteIds,
              phoneTargetIds: qKeys.phoneIds,
              ipcEndpoint: endpoint,
              binaryPath: binaryPath || '',
              admissionSettledPromise: Promise.resolve(),
              preAdmissionFailed: false,
              followChild: null,
              lastReceipt: null,
              createdAtMs: q.created_at_ms || Date.now(),
              updatedAtMs: Date.now(),
            });
          }
        }
      }
      if (sess.state === 'idle') continue;
      const taskId = sess.active_task_id || sess.head_task_id || '';
      if (!taskId) continue;
      rememberTaskProtocol(endpoint, taskId, 2);
      const mapKey = operatorTaskMapKey(endpoint, taskId);
      activeDaemonKeys.add(mapKey);
      const parsedKeys = parseTargetSummaryToResourceKeys(sess.target_summary, { writeDefault: sess.state === 'running' });
      const existing = activeOperatorTasks.get(mapKey);
      if (existing) {
        existing.sessionId = sess.session_id || existing.sessionId;
        existing.sessionState = sess.state;
        existing.engine = sess.engine || existing.engine;
        existing.provider = sess.provider ?? existing.provider;
        existing.model = sess.model || existing.model;
        existing.targetSummary = sess.target_summary || existing.targetSummary;
        existing.queuedCount = typeof sess.queued_count === 'number' ? sess.queued_count : existing.queuedCount;
        existing.pendingInput = sess.pending_input || null;
        existing.updatedAtMs = Date.now();
        if (existing.hydratedFromDaemon && parsedKeys.touchKeys.size > 0) {
          existing.takeoverTouchKeys = parsedKeys.touchKeys;
          existing.writeResourceKeys = parsedKeys.writeKeys;
          existing.touchesLocal = parsedKeys.touchesLocal;
          existing.writesLocal = parsedKeys.writesLocal;
          existing.remoteTargetIds = parsedKeys.remoteIds;
          existing.phoneTargetIds = parsedKeys.phoneIds;
        }
      } else {
        activeOperatorTasks.set(mapKey, {
          mapKey,
          taskId,
          sessionId: sess.session_id || '',
          protocolVersion: 2,
          hydratedFromDaemon: true,
          state: sess.state === 'running' ? 'running' : sess.state,
          sessionState: sess.state,
          detached: true,
          mode: 'read_only',
          engine: sess.engine || '',
          provider: sess.provider || null,
          model: sess.model || '',
          targetSummary: sess.target_summary || '',
          queuedCount: typeof sess.queued_count === 'number' ? sess.queued_count : 0,
          pendingInput: sess.pending_input || null,
          touchesLocal: parsedKeys.touchesLocal,
          writesLocal: parsedKeys.writesLocal,
          takeoverTouchKeys: parsedKeys.touchKeys,
          writeResourceKeys: parsedKeys.writeKeys,
          localTargetIds: new Set(parsedKeys.touchesLocal ? ['local:desktop'] : []),
          remoteTargetIds: parsedKeys.remoteIds,
          phoneTargetIds: parsedKeys.phoneIds,
          ipcEndpoint: endpoint,
          binaryPath: binaryPath || '',
          admissionSettledPromise: Promise.resolve(),
          preAdmissionFailed: false,
          followChild: null,
          lastReceipt: sess.last_receipt || null,
          createdAtMs: sess.last_activity_ms || Date.now(),
          updatedAtMs: Date.now(),
        });
      }
    }
    // Evict previously daemon-hydrated entries on this endpoint that are no longer active.
    for (const [key, entry] of activeOperatorTasks.entries()) {
      if (entry.hydratedFromDaemon && entry.ipcEndpoint === endpoint && !activeDaemonKeys.has(key)) {
        deleteTrackedOperatorEntry(entry);
      }
    }
  }

  async function syncActiveOperatorSessions({
    settings = activeSettings,
    timeoutMs = 1_500,
    signal = null,
  } = {}) {
    const effectiveSettings = normalizeDiveSettings(settings ?? activeSettings);
    const effectiveEndpoint = resolveEffectiveIpcEndpoint();
    const bridgeBin = activeDriverSelection?.binaryPath || effectiveSettings.bridgeBinaryPath || '';
    const res = await queryActiveOperatorSessions({
      ipcEndpoint: effectiveEndpoint,
      binaryPath: effectiveSettings.cliBinaryPath || '',
      bridgeBinaryPath: bridgeBin,
      env,
      hostPlatform: platform,
      ...(homeDir !== undefined ? { homeDir } : {}),
      ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
      rpcTimeoutMs: timeoutMs,
      signal,
      mcpPool: resolveOperatorMcpPool(effectiveSettings),
      ...(resolveCliSpawnProcess() ? { spawnProcess: resolveCliSpawnProcess() } : {}),
    });
    if (res.ok) {
      operatorSessionsCache.at = Date.now();
      operatorSessionsCache.sessions = res.activeSessions;
      operatorSessionsCache.endpoint = res.ipcEndpoint || effectiveEndpoint;
      operatorSessionsCache.syncedOnce = true;
      operatorSessionsCache.activeStatusUnsupported = false;
      reconcileHydratedSessions(res.activeSessions, {
        endpoint: res.ipcEndpoint || effectiveEndpoint,
        binaryPath: res.binaryPath || effectiveSettings.cliBinaryPath || '',
      });
    } else if (!res.binaryFound) {
      operatorSessionsCache.syncedOnce = true;
    } else if (
      res.requestError?.error === 'operator_v2_unsupported'
      || res.requestError?.error === 'unknown_task'
    ) {
      operatorSessionsCache.syncedOnce = true;
      operatorSessionsCache.activeStatusUnsupported = true;
    } else if (res.requestError?.error === 'service_unavailable') {
      operatorSessionsCache.at = Date.now();
      operatorSessionsCache.sessions = [];
      operatorSessionsCache.syncedOnce = true;
    } else if (res.requestError?.error === 'operator_status_timeout') {
      operatorSessionsCache.syncedOnce = true;
    }
    return res;
  }

  async function ensureOperatorSessionsSynced({
    settings = activeSettings,
    timeoutMs = 600,
    signal = null,
  } = {}) {
    if (operatorSessionsCache.syncedOnce || operatorSessionsCache.activeStatusUnsupported) {
      return;
    }
    const effectiveSettings = normalizeDiveSettings(settings ?? activeSettings);
    const bridgeBin = activeDriverSelection?.binaryPath || effectiveSettings.bridgeBinaryPath || '';
    const probe = resolveOperatorCliBinary({
      binaryPath: effectiveSettings.cliBinaryPath || '',
      bridgeBinaryPath: bridgeBin,
      env,
      hostPlatform: platform,
      ...(homeDir !== undefined ? { homeDir } : {}),
      ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
    });
    if (!probe.found) {
      operatorSessionsCache.syncedOnce = true;
      return;
    }
    if (!operatorSessionsRefreshFlight) {
      operatorSessionsRefreshFlight = syncActiveOperatorSessions({
        settings: effectiveSettings,
        timeoutMs,
        signal,
      })
        .catch(() => ({ ok: false, activeSessions: [] }))
        .finally(() => {
          operatorSessionsRefreshFlight = null;
        });
    }
    try {
      await raceTimeout(operatorSessionsRefreshFlight, timeoutMs + 100, 'operator initial sync budget elapsed');
    } catch {}
  }

  function buildMergedOperatorContextSnapshot() {
    const bySessionId = new Map();
    for (const sess of operatorSessionsCache.sessions) {
      if (!sess || typeof sess !== 'object') continue;
      if (sess.session_id) {
        bySessionId.set(sess.session_id, sess);
      }
    }
    for (const entry of activeOperatorTasks.values()) {
      if (!entry || entry.state === 'finished') continue;
      const sid = entry.sessionId || entry.taskId;
      if (!sid || bySessionId.has(sid)) continue;
      bySessionId.set(sid, {
        session_id: sid,
        state: entry.sessionState || (entry.state === 'admitting' ? 'running' : entry.state) || 'running',
        engine: entry.engine || entry.binding?.resolved?.engine || 'auto',
        provider: entry.provider ?? entry.binding?.resolved?.provider ?? null,
        model: entry.model || entry.binding?.resolved?.model || '',
        target_summary: entry.targetSummary || [...(entry.takeoverTouchKeys || [])].join(',') || 'local:desktop',
        active_task_id: entry.taskId,
        head_task_id: entry.taskId,
        pending_input: entry.pendingInput || null,
        queued_count: entry.queuedCount || 0,
        last_activity_ms: entry.updatedAtMs || entry.createdAtMs || Date.now(),
      });
    }
    return {
      sessions: [...bySessionId.values()],
      cachedAt: operatorSessionsCache.at,
    };
  }

  async function peekOperatorContext({
    context = null,
    maxAgeMs = OPERATOR_SESSIONS_CACHE_TTL_MS,
    waitBudgetMs = 200,
    noSpawn = false,
  } = {}) {
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    const hasFreshCache = operatorSessionsCache.syncedOnce && (Date.now() - operatorSessionsCache.at) < maxAgeMs;
    if (hasFreshCache || noSpawn) {
      return buildMergedOperatorContextSnapshot();
    }
    const bridgeBin = activeDriverSelection?.binaryPath || settings.bridgeBinaryPath || '';
    const probe = resolveOperatorCliBinary({
      binaryPath: settings.cliBinaryPath || '',
      bridgeBinaryPath: bridgeBin,
      env,
      hostPlatform: platform,
      ...(homeDir !== undefined ? { homeDir } : {}),
      ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
    });
    if (!probe.found) {
      return buildMergedOperatorContextSnapshot();
    }
    if (!operatorSessionsRefreshFlight) {
      operatorSessionsRefreshFlight = syncActiveOperatorSessions({
        settings,
        timeoutMs: Math.max(500, waitBudgetMs + 600),
      })
        .catch(() => ({ ok: false, activeSessions: [] }))
        .finally(() => {
          operatorSessionsRefreshFlight = null;
        });
    }
    if (waitBudgetMs > 0) {
      try {
        await raceTimeout(operatorSessionsRefreshFlight, waitBudgetMs, 'operator context peek budget elapsed');
      } catch {}
    }
    return buildMergedOperatorContextSnapshot();
  }

  async function checkActiveOperatorCollisionForTarget({ isLocal, targetId, settings, signal = null, skipColdSync = false }) {
    if (!skipColdSync && activeOperatorTasks.size === 0 && !operatorSessionsCache.syncedOnce) {
      await ensureOperatorSessionsSynced({ settings, timeoutMs: 600, signal });
    }
    const visited = new Set();
    while (true) {
      let conflict = null;
      for (const entry of activeOperatorTasks.values()) {
        if (visited.has(entry.mapKey)) continue;
        if (operatorTaskBlocksAtomicWrite(entry, { isLocal, targetId })) {
          conflict = entry;
          break;
        }
      }
      if (!conflict) return null;
      visited.add(conflict.mapKey);

      // If detached and past admission, refresh live status once so completed tasks do not block forever.
      if (conflict.detached && conflict.state !== 'admitting') {
        try {
          const isV2 = conflict.protocolVersion === 2;
          const statusRes = isV2
            ? await runOperatorControlV2({
                control: { op: 'status', task_id: conflict.taskId },
                ipcEndpoint: conflict.ipcEndpoint || resolveEffectiveIpcEndpoint(),
                configPath: conflict.configPath || '',
                binaryPath: conflict.binaryPath || settings?.cliBinaryPath || '',
                bridgeBinaryPath: activeDriverSelection?.binaryPath || settings?.bridgeBinaryPath || '',
                env,
                hostPlatform: platform,
                ...(homeDir !== undefined ? { homeDir } : {}),
                ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
                rpcTimeoutMs: 4_000,
                signal,
                mcpPool: resolveOperatorMcpPool(settings),
                noAutoLaunch: true,
                ...(resolveCliSpawnProcess() ? { spawnProcess: resolveCliSpawnProcess() } : {}),
              })
            : await runOperatorControl({
                control: { op: 'status', task_id: conflict.taskId, after_seq: 0 },
                ipcEndpoint: conflict.ipcEndpoint || resolveEffectiveIpcEndpoint(),
                binaryPath: conflict.binaryPath || settings?.cliBinaryPath || '',
                bridgeBinaryPath: activeDriverSelection?.binaryPath || settings?.bridgeBinaryPath || '',
                env,
                hostPlatform: platform,
                ...(homeDir !== undefined ? { homeDir } : {}),
                ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
                rpcTimeoutMs: 4_000,
                signal,
                ...(resolveCliSpawnProcess() ? { spawnProcess: resolveCliSpawnProcess() } : {}),
              });
          if (statusRes.ok && statusRes.kind === 'task_view') {
            updateTrackedOperatorTaskFromView(conflict, statusRes.payload);
            if (statusRes.payload.state === 'finished') {
              continue;
            }
          } else if (statusRes.ok && statusRes.kind === 'status') {
            const view = statusRes.payload?.task;
            if (view) {
              updateTrackedOperatorTaskFromView(conflict, view);
              if (view.state === 'finished') continue;
            } else if (statusRes.payload?.session?.state === 'idle') {
              deleteTrackedOperatorEntry(conflict);
              continue;
            }
          } else if (
            statusRes.requestError?.error === 'unknown_task'
            || statusRes.requestError?.error === 'task_finished'
          ) {
            deleteTrackedOperatorEntry(conflict);
            continue;
          }
        } catch {
          // Fail closed when live status cannot prove the detached task has finished.
        }
      }

      const code = isLocal ? 'desktop_busy' : 'target_busy';
      const detail = isLocal
        ? `Action blocked: Operator task "${conflict.taskId}" is currently active on the local desktop. Use dive_control to inspect or cancel it before issuing direct desktop writes.`
        : `Action blocked: Operator task "${conflict.taskId}" is currently active on target "${targetId}". Use dive_control to inspect or cancel it before issuing direct writes.`;
      return {
        isError: true,
        output: stringifyResult(formatErrorPayload({
          code,
          targetId,
          activeTaskId: conflict.taskId,
          executed: 0,
          results: [],
          message: detail,
        }), null, 2),
      };
    }
  }

  function allocateObservationId() {
    syntheticObservationSeq += 1;
    return syntheticObservationSeq;
  }

  function normalizeDisplayDeviceId(id) {
    if (typeof id !== 'string') return '';
    const trimmed = id.trim();
    if (trimmed.startsWith('//./')) {
      return `\\\\.\\${trimmed.slice(4)}`;
    }
    return trimmed;
  }

  function isLocalTargetId(id) {
    if (typeof id !== 'string') return false;
    const trimmed = id.trim();
    if (!trimmed) return false;
    const lower = trimmed.toLowerCase();
    if (lower.startsWith('local:')) return true;
    if (trimmed.startsWith('\\\\.\\') || trimmed.startsWith('//./')) return true;
    if (knownPrimaryMonitorId && normalizeDisplayDeviceId(trimmed).toLowerCase() === normalizeDisplayDeviceId(knownPrimaryMonitorId).toLowerCase()) {
      return true;
    }
    if (knownLocalMonitorIds.has(trimmed)) return true;
    return false;
  }

  function findLocalTarget(targets, wantedId) {
    if (!Array.isArray(targets) || typeof wantedId !== 'string') return null;
    const trimmed = wantedId.trim();
    if (!trimmed) return null;
    const exact = targets.find((t) => t.id === trimmed);
    if (exact) return exact;
    const byAlias = targets.find((t) => Array.isArray(t.aliases) && t.aliases.includes(trimmed));
    if (byAlias) return byAlias;
    const normalized = normalizeDisplayDeviceId(trimmed).toLowerCase();
    return targets.find((t) => {
      if (normalizeDisplayDeviceId(t.id).toLowerCase() === normalized) return true;
      if (Array.isArray(t.aliases) && t.aliases.some((a) => normalizeDisplayDeviceId(a).toLowerCase() === normalized)) return true;
      return false;
    }) || null;
  }

  let fastSummaryCache = { at: 0, gen: 0, value: null };
  let targetRefreshFlight = null;

  function emptyTargetsSnapshot(context = null) {
    const selId = (typeof selectedTargetId === 'string' && selectedTargetId.trim()) ? selectedTargetId.trim() : null;
    const primaryId = knownPrimaryMonitorId || null;
    return {
      freshness: 'cold',
      selectedTargetId: selId,
      primaryMonitorId: primaryId,
      emergencyLatched: emergencyState.latched,
      emergencyEpoch: emergencyState.epoch,
      virtualScreen: { x: 0, y: 0, width: 0, height: 0 },
      cursor: { x: 0, y: 0 },
      targets: [],
      providers: [],
      rejectedLeases: [],
      busDir: resolveCuaProviderBusDir({ env, context, dataDir: activeDataDir }),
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

  async function peekTargets({ context = null, maxAgeMs = 15_000, waitBudgetMs = 200, noSpawn = false } = {}) {
    await ensureSelectionLoaded(context);
    const scope = resolveCallScope(context);
    const cached = rustSnapshotCacheByScope.get(scope);
    if (deviceRuntimeAdapter?.isMounted?.()) {
      if (!deviceRuntimeAdapter.isNativeTransport?.()) {
        const snap = await deviceRuntimeAdapter.snapshot({ scope, signal: context?.signal });
        return recordRustSnapshot(snap, { scope: resolveCallScope(context) });
      }
      const status = deviceRuntimeAdapter.getStatus?.();
      if (status?.endpoint) {
        const hasFreshCache = cached && (Date.now() - cached.at) < maxAgeMs;
        if (hasFreshCache) {
          return cached?.value;
        }
        const flight = triggerBackgroundRustSnapshotRefresh(scope, context?.signal);
        if (waitBudgetMs <= 0) {
          return cached?.value || emptyTargetsSnapshot(context);
        }
        try {
          const fresh = await raceTimeout(flight, waitBudgetMs, 'cua-devices peekTargets wait budget elapsed');
          if (fresh) return fresh;
        } catch {
          // Wait budget elapsed: fall back immediately to cached snapshot without blocking slot.
        }
        return cached?.value || emptyTargetsSnapshot(context);
      }
    }
    const hasCached = fastSummaryCache.value !== null;
    if (hasCached && Date.now() - fastSummaryCache.at < maxAgeMs) {
      return fastSummaryCache.value;
    }
    if (noSpawn) {
      return hasCached ? fastSummaryCache.value : emptyTargetsSnapshot(context);
    }
    const flight = triggerBackgroundTargetRefresh(context);
    if (hasCached || waitBudgetMs <= 0) {
      return hasCached ? fastSummaryCache.value : emptyTargetsSnapshot(context);
    }
    try {
      const fresh = await raceTimeout(flight, waitBudgetMs, 'cua peekTargets wait budget elapsed');
      return fresh;
    } catch {
      return fastSummaryCache.value ? fastSummaryCache.value : emptyTargetsSnapshot(context);
    }
  }

  function probeBridge(settings = activeSettings) {
    return probeRustBridgeBinary({
      binaryPath: settings?.bridgeBinaryPath || '',
      env,
      hostPlatform: platform,
      ...(homeDir !== undefined ? { homeDir } : {}),
      ...(bridgeRepoRoot !== undefined ? { repoRoot: bridgeRepoRoot } : {}),
    });
  }

  function resolveDriverSelection(settings = activeSettings, modeOverride = null) {
    const backend = modeOverride || settings?.driverBackend || 'auto';
    if (backend === 'legacy') {
      return { kind: 'legacy', mode: backend, key: 'legacy', binaryPath: '', probe: null };
    }
    if (backend === 'auto' && injectedDriver && !rustBridgeFactory && !settings?.bridgeBinaryPath) {
      return { kind: 'legacy', mode: 'auto', key: 'legacy', binaryPath: '', probe: null };
    }
    const probe = probeBridge(settings);
    if (backend === 'rust-bridge') {
      return {
        kind: 'rust-bridge',
        mode: backend,
        key: `rust-bridge:${probe.path}`,
        binaryPath: probe.path,
        probe,
      };
    }
    if (probe.found) {
      return {
        kind: 'rust-bridge',
        mode: 'auto',
        key: `rust-bridge:${probe.path}`,
        binaryPath: probe.path,
        probe,
      };
    }
    return { kind: 'legacy', mode: 'auto', key: 'legacy', binaryPath: '', probe };
  }

  function buildMissingBridgeError(probe = null) {
    const err = new Error('divekit-bridge (or legacy cua-kiki-bridge) binary not found. The kiki-dive plugin ships built-in with Kiki, while the optional Rust divekit-bridge binary must be downloaded separately. Install divekit-bridge into PATH or ~/.kikidive/bin, set bridgeBinaryPath / DIVEKIT_BRIDGE_BIN / KIKI_DIVE_BRIDGE_BIN / RUSTCUA_KIKI_BRIDGE_BIN, or switch driverBackend to "auto" or "legacy".');
    err.code = 'bridge_binary_not_found';
    if (Array.isArray(probe?.searched) && probe.searched.length > 0) {
      err.searchedCandidates = [...probe.searched];
    }
    return err;
  }

  function instantiateLocalDriver(selection) {
    if (selection.kind === 'rust-bridge') {
      if (!selection.binaryPath) {
        throw buildMissingBridgeError(selection.probe);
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
        ipcEndpoint: bridgeIpcEndpoint,
        embedded: Boolean(bridgeEmbedded),
        env,
        hostPlatform: platform,
        ...(homeDir !== undefined ? { homeDir } : {}),
        ...(bridgeRepoRoot !== undefined ? { repoRoot: bridgeRepoRoot } : {}),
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

  function instantiateAutoFallbackDriver() {
    if (typeof legacyDriverFactory === 'function') {
      const created = legacyDriverFactory({ platform, mode: 'auto', fallback: true });
      if (!created || typeof created !== 'object') {
        throw new Error('legacyDriverFactory did not return a fallback local driver instance');
      }
      return created;
    }
    if (injectedDriver) return injectedDriver;
    return platform === 'win32'
      ? createWin32Bridge()
      : createUnixDriver({ platform });
  }

  function getAutoFallbackDriver() {
    if (!autoFallbackDriver) {
      autoFallbackDriver = instantiateAutoFallbackDriver();
    }
    return autoFallbackDriver;
  }

  async function disposeAutoFallbackDriver() {
    if (!autoFallbackDriver) return;
    const fallback = autoFallbackDriver;
    autoFallbackDriver = null;
    if (typeof fallback.dispose === 'function' && fallback !== injectedDriver) {
      await fallback.dispose();
    }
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
      if (previousSelection.mode !== selection.mode) {
        activeDriverSelection = { ...previousSelection, mode: selection.mode };
        fastSummaryCache.at = 0;
      }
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
      throw buildMissingBridgeError(selection.probe);
    }

    scopedLastObservations.clear();
    if (previousDriver) {
      await previousDriver.dispose?.();
      await disposeAutoFallbackDriver();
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
        if (typeof nextDriver.dispose === 'function') {
          try { await nextDriver.dispose(); }
          catch (cleanupErr) {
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

  function isAutoFallbackEnabled(drv = driver, selection = activeDriverSelection) {
    return selection?.mode === 'auto' && isRustBridgeDriver(drv);
  }

  async function ensureDriverCapabilitiesLoaded(drv = getDriver(), { signal = null } = {}) {
    if (!drv || !isRustBridgeDriver(drv)) return;
    let readyInfo = null;
    if (typeof drv.getReadyInfo === 'function') {
      try {
        readyInfo = drv.getReadyInfo();
      } catch {
        readyInfo = null;
      }
    }
    const hasCaps = Array.isArray(readyInfo?.capabilities);
    const hasMode = Boolean(
      (typeof drv.getBackendMode === 'function' && drv.getBackendMode())
      || (typeof readyInfo?.mode === 'string' && readyInfo.mode),
    );
    if (hasCaps && hasMode) return;
    if (typeof drv.status === 'function') {
      try {
        await drv.status({ signal });
        return;
      } catch {
        // Fall through to warmup if status is not supported on a custom double.
      }
    }
    if (!hasCaps && typeof drv.warmup === 'function') {
      try {
        await drv.warmup({ signal });
      } catch {
        // Callers will surface concrete errors on the actual RPC.
      }
    }
  }

  function getRawDriverCapabilities(drv = getDriver()) {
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
      return readyInfo.capabilities.filter((c) => LEGACY_DEFAULT_CAPABILITIES.includes(c) || c === 'windows_list');
    }
    if (isRustBridgeDriver(drv)) {
      return [...RUST_BRIDGE_DEFAULT_CAPABILITIES];
    }
    return [...LEGACY_DEFAULT_CAPABILITIES];
  }

  function getDriverCapabilities(drv = getDriver()) {
    const raw = getRawDriverCapabilities(drv);
    if (!isAutoFallbackEnabled(drv)) return raw;
    return Array.from(new Set([...raw, ...LEGACY_DEFAULT_CAPABILITIES]));
  }

  async function ensureLocalDriverForSettings(rawSettings) {
    const settings = normalizeDiveSettings(rawSettings);
    const selection = resolveDriverSelection(settings);
    if (!driver) {
      driver = instantiateLocalDriver(selection);
      activeDriverSelection = selection;
      activeDriverKind = selection.kind;
      return driver;
    }
    if (activeDriverSelection
      && activeDriverSelection.key === selection.key
      && activeDriverSelection.kind === selection.kind) {
      if (activeDriverSelection.mode !== selection.mode) {
        activeDriverSelection = { ...activeDriverSelection, mode: selection.mode };
        fastSummaryCache.at = 0;
      }
      return driver;
    }
    await switchLocalDriverInternal(selection, { reason: selection.mode === 'auto' ? 'auto_bind' : 'settings_changed' });
    return driver;
  }

  async function switchLocalDriver(mode, options = {}) {
    if (!DRIVER_BACKENDS.includes(mode)) {
      throw new Error(`Unsupported driverBackend "${String(mode)}". Expected one of: ${DRIVER_BACKENDS.join(', ')}`);
    }
    const baseSettings = normalizeDiveSettings(options?.settings ?? activeSettings);
    const nextSettings = { ...baseSettings, driverBackend: mode };
    const selection = resolveDriverSelection(nextSettings);
    const result = await switchLocalDriverInternal(selection, {
      reason: options?.reason || `manual_switch:${mode}`,
    });
    activeSettings = nextSettings;
    return result;
  }

  function getDriverBackend() {
    if (activeDriverKind) return activeDriverKind;
    return resolveDriverSelection(activeSettings).kind;
  }

  function resolveStateDir(context = null) {
    if (activeDataDir) return path.resolve(activeDataDir);
    const home = context?.kikiHome || env?.KIKI_HOME || env?.KIMI_CODE_HOME;
    if (home) return path.join(path.resolve(home), 'plugins', 'data', 'kiki-dive');
    return path.join(os.homedir(), '.kiki', 'plugins', 'data', 'kiki-dive');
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

  function canonicalObservationKey(targetId, primaryMonitorId = 'local:monitor-0') {
    if (!targetId || targetId === 'local:primary') return primaryMonitorId;
    return targetId;
  }

  function broadcastStreamEvent(eventPayload, { scope } = {}) {
    for (const sub of liveStreamSubscribers) {
      if (scope && sub.scope !== scope) continue;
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
    const boundsValid = hasValidBounds(winMeta?.bounds);
    return {
      id: winTargetId,
      providerId: 'local',
      kind: 'local-window',
      hwnd: winMeta?.hwnd,
      label: `Window: ${winMeta?.title || winMeta?.hwnd}`,
      platform,
      online: true,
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

  function matchProvidersForTargetId(providers, wantedId) {
    const list = Array.isArray(providers) ? providers : [];
    const mappedProviderId = remoteTargetProviderMap.get(wantedId) || null;
    if (mappedProviderId) {
      const matched = list.filter((p) => p.providerId === mappedProviderId);
      const rest = list.filter((p) => p.providerId !== mappedProviderId);
      return {
        primaryProviders: matched,
        fallbackProviders: rest,
        hasDedicatedOwner: true,
        mappedProviderId,
      };
    }

    const lower = String(wantedId || '').toLowerCase();
    let prefixMatcher = null;
    if (lower.startsWith('uu:')) {
      prefixMatcher = (p) => String(p.providerId || '').toLowerCase().includes('uu');
    } else if (lower.startsWith('pve:') || lower.startsWith('vnc:')) {
      prefixMatcher = (p) => {
        const pid = String(p.providerId || '').toLowerCase();
        return pid.includes('uu') || pid.includes('pve') || pid.includes('vnc');
      };
    } else if (lower.startsWith('v42:')) {
      prefixMatcher = (p) => String(p.providerId || '').toLowerCase().includes('v42');
    }
    if (prefixMatcher) {
      const matched = list.filter(prefixMatcher);
      if (matched.length > 0) {
        const matchedSet = new Set(matched);
        return {
          primaryProviders: matched,
          fallbackProviders: list.filter((p) => !matchedSet.has(p)),
          hasDedicatedOwner: true,
          mappedProviderId: null,
        };
      }
    }

    return {
      primaryProviders: list,
      fallbackProviders: [],
      hasDedicatedOwner: false,
      mappedProviderId: null,
    };
  }

  function hydrateRemoteProviderTarget(provider, rawTarget) {
    remoteTargetProviderMap.set(rawTarget.id, provider.providerId);
    return {
      ...rawTarget,
      _provider: provider,
    };
  }

  async function collectLocalTargets({ context = null, signal = null, wantedWindowId = null } = {}) {
    await ensureSelectionLoaded(context);
    const drv = await ensureLocalDriverForSettings(normalizeDiveSettings(context?.settings ?? activeSettings));
    await ensureDriverCapabilitiesLoaded(drv, { signal });
    const pendingWindowSelection = Boolean(
      wantedWindowId
      || (typeof selectedTargetId === 'string' && selectedTargetId.startsWith('local:window:')),
    );
    let liveWindowsByHwnd = null;
    let liveWindowEnumerationFailed = false;
    if (pinnedWindows.size > 0 || pendingWindowSelection) {
      const windowListDrv = isAutoFallbackEnabled(drv)
        ? getAutoFallbackDriver()
        : drv;
      if (typeof windowListDrv.listWindows !== 'function') {
        liveWindowEnumerationFailed = true;
        fastSummaryCache.at = 0;
      } else {
        liveWindowsByHwnd = new Map();
        try {
          const liveWindowRes = await windowListDrv.listWindows('', { signal });
          for (const win of (Array.isArray(liveWindowRes?.windows) ? liveWindowRes.windows : [])) {
            const hwnd = win?.hwnd ?? win?.windowId;
            if (hwnd === undefined || hwnd === null) continue;
            liveWindowsByHwnd.set(String(hwnd).toLowerCase(), win);
          }
        } catch {
          liveWindowEnumerationFailed = true;
          liveWindowsByHwnd = null;
          fastSummaryCache.at = 0;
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
              setScopedLastObservation(winTargetId, context, null);
              pinnedChanged = true;
            }
          }
          if (pinnedChanged) fastSummaryCache.at = 0;
        }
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
    knownLocalMonitorIds.add(primaryId);
    knownLocalMonitorIds.add('local:primary');
    const driverCapabilities = getDriverCapabilities(drv);
    const strictRustBridgeWindow = isRustBridgeDriver(drv) && !isAutoFallbackEnabled(drv);

    const localTargets = [];
    const primaryIdx = Number.isInteger(primaryMon.index) ? primaryMon.index : 0;
    const primaryAliases = Array.from(new Set([
      primaryId,
      `local:monitor-${primaryIdx}`,
      ...(typeof primaryMon.deviceName === 'string' && primaryMon.deviceName.trim() ? [primaryMon.deviceName.trim()] : []),
    ].filter((a) => a && a !== 'local:primary')));
    for (const alias of primaryAliases) knownLocalMonitorIds.add(alias);

    localTargets.push({
      id: 'local:primary',
      aliasFor: primaryId,
      aliases: primaryAliases,
      monitorId: primaryId,
      providerId: 'local',
      kind: 'local-display',
      label: `Primary Display (${primaryMon.bounds.width}×${primaryMon.bounds.height} @ ${Math.round((primaryMon.scaleFactor || 1) * 100)}%)`,
      platform,
      online: true,
      primary: true,
      bounds: primaryMon.bounds,
      dimensions: {
        width: primaryMon.bounds.width,
        height: primaryMon.bounds.height,
        scaleFactor: primaryMon.scaleFactor || 1,
        dpi: primaryMon.dpiX || 96,
      },
      capabilities: [...driverCapabilities],
    });

    for (let i = 0; i < monitors.length; i += 1) {
      const mon = monitors[i];
      const monIdx = Number.isInteger(mon.index) ? mon.index : i;
      const monId = mon.id || `local:monitor-${monIdx}`;
      const aliasSet = new Set();
      const idxAlias = `local:monitor-${monIdx}`;
      if (idxAlias !== monId) aliasSet.add(idxAlias);
      if (typeof mon.deviceName === 'string' && mon.deviceName.trim() && mon.deviceName.trim() !== monId) {
        aliasSet.add(mon.deviceName.trim());
      }
      if (mon.primary && monId !== 'local:primary') aliasSet.add('local:primary');
      const aliases = [...aliasSet];
      knownLocalMonitorIds.add(monId);
      for (const alias of aliases) knownLocalMonitorIds.add(alias);

      localTargets.push({
        id: monId,
        monitorId: monId,
        ...(aliases.length > 0 ? { aliases } : {}),
        providerId: 'local',
        kind: 'local-display',
        label: `Display ${monIdx}${mon.primary ? ' · Primary' : ''} (${mon.bounds.width}×${mon.bounds.height} @ ${Math.round((mon.scaleFactor || 1) * 100)}%)`,
        platform,
        online: true,
        primary: Boolean(mon.primary),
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
      localTargets.push(buildLocalWindowTarget(winTargetId, winMeta, driverCapabilities, strictRustBridgeWindow));
    }

    return {
      primaryMonitorId: primaryId,
      virtualScreen: monitorData?.virtualScreen || { x: 0, y: 0, width: primaryMon.bounds.width, height: primaryMon.bounds.height },
      cursor: monitorData?.cursor || { x: 0, y: 0 },
      targets: localTargets,
      liveWindowsByHwnd,
      liveWindowEnumerationFailed,
      driverCapabilities,
      strictRustBridgeWindow,
    };
  }

  async function resolveRemoteTarget(wantedId, { context = null, signal = null, fast = false, providerTimeoutMs = null } = {}) {
    const primaryMonitorId = knownPrimaryMonitorId || 'local:monitor-0';
    if (fast && fastSummaryCache.value && (Date.now() - fastSummaryCache.at < fastCacheTtlMs)) {
      const cached = fastSummaryCache.value.targets.find((t) => t.id === wantedId && t._provider);
      if (cached) {
        const hydrated = hydrateRemoteProviderTarget(cached._provider, cached);
        return { target: hydrated, primaryMonitorId: fastSummaryCache.value.primaryMonitorId || primaryMonitorId, providerError: null };
      }
    }

    const busDir = resolveCuaProviderBusDir({ env, context, dataDir: activeDataDir });
    const discovery = await discoverCuaProviders({ busDir });
    const effectiveProviderTimeoutMs = Number.isFinite(providerTimeoutMs) && providerTimeoutMs > 0
      ? providerTimeoutMs
      : (fast ? FAST_PROVIDER_TARGETS_TIMEOUT_MS : undefined);

    const { primaryProviders, fallbackProviders, hasDedicatedOwner } = matchProvidersForTargetId(discovery.providers, wantedId);
    let lastProviderError = null;

    const queryBatch = async (providersToQuery) => {
      if (!providersToQuery.length) return null;
      const batches = await Promise.all(
        providersToQuery.map(async (provider) => {
          try {
            const items = await fetchProviderTargets(provider, {
              signal,
              ...(effectiveProviderTimeoutMs ? { timeoutMs: effectiveProviderTimeoutMs } : {}),
            });
            return items.map((item) => hydrateRemoteProviderTarget(provider, item));
          } catch (err) {
            lastProviderError = err;
            return [];
          }
        }),
      );
      for (const batch of batches) {
        const matched = batch.find((t) => t.id === wantedId);
        if (matched) return matched;
      }
      return null;
    };

    let matchedTarget = await queryBatch(primaryProviders);
    if (!matchedTarget && !hasDedicatedOwner && fallbackProviders.length > 0) {
      matchedTarget = await queryBatch(fallbackProviders);
    }

    return {
      target: matchedTarget,
      primaryMonitorId,
      providerError: lastProviderError,
    };
  }

  function makeDiscoveryAbortError(err, signal) {
    if (err && (err.name === 'AbortError' || err.code === 'ABORT_ERR')) return err;
    if (signal?.reason instanceof Error) return signal.reason;
    const reasonMsg = (typeof signal?.reason === 'string' && signal.reason.trim())
      ? signal.reason.trim()
      : (err?.message || 'Target discovery aborted');
    return Object.assign(new Error(reasonMsg), { name: 'AbortError', code: 'ABORT_ERR' });
  }

  async function collectAllTargets({ context = null, signal = null, fast = false, providerTimeoutMs = null } = {}) {
    await ensureSelectionLoaded(context);
    const pendingWindowSelection = typeof selectedTargetId === 'string' && selectedTargetId.startsWith('local:window:');
    if (pendingWindowSelection && !pinnedWindows.has(selectedTargetId)) {
      fastSummaryCache.at = 0;
    }
    if (fast && fastSummaryCache.value && pinnedWindows.size === 0 && !pendingWindowSelection) {
      const ageMs = Date.now() - fastSummaryCache.at;
      if (ageMs < fastCacheTtlMs) {
        return fastSummaryCache.value;
      }
      if (ageMs < staleCacheTtlMs) {
        triggerBackgroundTargetRefresh(context);
        return fastSummaryCache.value;
      }
    }

    let localInv;
    let localDiscoveryWarning = null;
    try {
      localInv = await collectLocalTargets({ context, signal });
    } catch (err) {
      if (signal?.aborted || err?.name === 'AbortError' || err?.code === 'ABORT_ERR') {
        throw makeDiscoveryAbortError(err, signal);
      }
      localDiscoveryWarning = {
        stage: 'local_desktop_targets',
        code: (typeof err?.code === 'string' && err.code.trim()) ? err.code.trim() : 'local_bridge_unavailable',
        message: redactRuntimeMessage(err?.message || String(err)),
      };
      localInv = {
        primaryMonitorId: knownPrimaryMonitorId || 'local:monitor-0',
        virtualScreen: { x: 0, y: 0, width: 0, height: 0 },
        cursor: { x: 0, y: 0 },
        targets: [],
        liveWindowsByHwnd: null,
        localEnumerationFailed: true,
        liveWindowEnumerationFailed: true,
        driverCapabilities: [],
        strictRustBridgeWindow: false,
      };
    }
    const localTargets = [...localInv.targets];
    const primaryId = localInv.primaryMonitorId;

    if (fast && fastSummaryCache.value) {
      const ageMs = Date.now() - fastSummaryCache.at;
      if (ageMs < fastCacheTtlMs) {
        return fastSummaryCache.value;
      }
      if (ageMs < staleCacheTtlMs) {
        triggerBackgroundTargetRefresh(context);
        return fastSummaryCache.value;
      }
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
          return items.map((t) => hydrateRemoteProviderTarget(provider, t));
        } catch (providerErr) {
          if (signal?.aborted || providerErr?.name === 'AbortError' || providerErr?.code === 'ABORT_ERR') {
            throw makeDiscoveryAbortError(providerErr, signal);
          }
          return [];
        }
      }),
    );

    const remoteTargets = remoteTargetBatches.flat();
    const cliPhoneDiscovery = await discoverCliAndroidPhoneTargets({ context, signal });
    if (signal?.aborted) {
      throw makeDiscoveryAbortError(null, signal);
    }
    const allTargets = mergeUniqueTargets([...localTargets, ...remoteTargets], cliPhoneDiscovery.targets);
    const discoveryWarnings = [
      ...(localDiscoveryWarning ? [localDiscoveryWarning] : []),
      ...(Array.isArray(cliPhoneDiscovery.discoveryWarnings) ? cliPhoneDiscovery.discoveryWarnings : []),
      ...(!cliPhoneDiscovery.ok && cliPhoneDiscovery.error && cliPhoneDiscovery.error.code !== 'cli_binary_not_found'
        ? [{
            stage: cliPhoneDiscovery.error.stage || 'cli_targets_list',
            code: cliPhoneDiscovery.error.code || 'cli_targets_unavailable',
            message: cliPhoneDiscovery.error.message || 'CLI target discovery failed',
          }]
        : []),
    ];

    if (!selectedTargetId) {
      selectedTargetId = 'local:primary';
    } else if (!allTargets.some((t) => t.id === selectedTargetId) && !findLocalTarget(localTargets, selectedTargetId)) {
      let retainedSelection = false;
      if (localInv.localEnumerationFailed && isLocalTargetId(selectedTargetId)) {
        // Local desktop bridge enumeration failed (e.g. ECONNREFUSED); preserve the user's selected
        // local display/window instead of treating an unreachable bridge as monitor removal.
        retainedSelection = true;
      } else if (selectedTargetId.startsWith('local:window:')) {
        if (localInv.liveWindowEnumerationFailed) {
          retainedSelection = true;
        } else {
          const hwnd = selectedTargetId.slice('local:window:'.length);
          const matched = localInv.liveWindowsByHwnd ? localInv.liveWindowsByHwnd.get(hwnd.toLowerCase()) : null;
          if (matched) {
            const meta = liveWindowMetaFromWindow(matched, hwnd);
            pinnedWindows.set(selectedTargetId, meta);
            const windowTarget = buildLocalWindowTarget(
              selectedTargetId,
              meta,
              localInv.driverCapabilities,
              localInv.strictRustBridgeWindow,
            );
            localTargets.push(windowTarget);
            allTargets.push(windowTarget);
            retainedSelection = true;
          } else {
            pinnedWindows.delete(selectedTargetId);
            fastSummaryCache.at = 0;
          }
        }
      } else if (!isLocalTargetId(selectedTargetId)) {
        // Freeze remote target selection when a remote provider goes offline or times out;
        // never silently snap back to local:primary where subsequent actions could hit the local desktop.
        retainedSelection = true;
      }
      if (!retainedSelection) {
        selectedTargetId = 'local:primary';
      }
    }

    const result = {
      selectedTargetId: selectedTargetId || 'local:primary',
      primaryMonitorId: primaryId,
      virtualScreen: localInv.virtualScreen,
      cursor: localInv.cursor,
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
      ...(discoveryWarnings.length > 0 ? { discoveryWarnings } : {}),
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
    const scopedSelected = getSelectedTargetForScope(context);
    const priorSelectedId = (typeof scopedSelected === 'string' && scopedSelected.trim())
      ? scopedSelected.trim()
      : ((resolveCallScope(context) === 'default' && typeof selectedTargetId === 'string' && selectedTargetId.trim())
          ? selectedTargetId.trim()
          : null);
    const wantedId = explicitRequestedId || priorSelectedId || 'local:primary';
    const wantedWindowId = wantedId.startsWith('local:window:') ? wantedId : null;

    if (wantedWindowId) {
      const hwnd = wantedWindowId.slice('local:window:'.length);
      const drv = await ensureLocalDriverForSettings(normalizeDiveSettings(context?.settings ?? activeSettings));
      await ensureDriverCapabilitiesLoaded(drv, { signal });
      const rawCapsForResolve = getRawDriverCapabilities(drv);
      const windowListDrv = (!rawCapsForResolve.includes('windows') && isAutoFallbackEnabled(drv))
        ? getAutoFallbackDriver()
        : drv;
      let matched = null;
      if (typeof windowListDrv?.listWindows !== 'function') {
        const windowError = new Error('Local driver does not support live window enumeration.');
        const enumerationError = new Error(`Failed to enumerate live windows while verifying target "${wantedWindowId}": listWindows is unavailable.`);
        enumerationError.code = 'window_enumeration_failed';
        enumerationError.targetId = wantedWindowId;
        enumerationError.cause = windowError;
        throw enumerationError;
      }
      try {
        const winRes = await windowListDrv.listWindows('', { signal });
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
        const notFoundError = new Error(`Unknown or offline Dive target "${wantedWindowId}". Run dive_targets({ action: "list" }) to inspect available local displays and active remote providers.`);
        notFoundError.code = 'target_not_found';
        notFoundError.targetId = wantedWindowId;
        throw notFoundError;
      }
      const meta = liveWindowMetaFromWindow(matched, hwnd);
      const previousPin = pinnedWindows.get(wantedWindowId);
      const previousBounds = hasValidBounds(previousPin?.bounds) ? previousPin.bounds : null;
      const nextBounds = hasValidBounds(meta.bounds) ? meta.bounds : null;
      if (JSON.stringify(previousBounds) !== JSON.stringify(nextBounds)) {
        setScopedLastObservation(wantedWindowId, context, null);
      }
      pinnedWindows.set(wantedWindowId, meta);
      fastSummaryCache.at = 0;
    }

    if (isLocalTargetId(wantedId)) {
      // Pure local fast path: zero remote provider HTTP requests.
      const localInv = await collectLocalTargets({ context, signal, wantedWindowId });
      const target = findLocalTarget(localInv.targets, wantedId);
      if (!target) {
        const notFoundError = new Error(`Unknown or offline Dive target "${wantedId}". Run dive_targets({ action: "list" }) to inspect available local displays and active remote providers.`);
        notFoundError.code = 'target_not_found';
        notFoundError.targetId = wantedId;
        throw notFoundError;
      }
      return { target, inventory: localInv };
    }

    // Remote target path: query only the owning provider (or prefix-matched provider).
    let remoteLookup = await resolveRemoteTarget(wantedId, { context, signal, fast });
    if (!remoteLookup.target && fast) {
      remoteLookup = await resolveRemoteTarget(wantedId, { context, signal, fast: false });
    }
    if (remoteLookup.target) {
      const target = remoteLookup.target;
      return {
        target,
        inventory: {
          selectedTargetId: selectedTargetId || target.id,
          primaryMonitorId: remoteLookup.primaryMonitorId,
          targets: [target],
        },
      };
    }

    // Fallback check on local displays in case a custom monitor id did not start with local: or \\.\
    if (knownLocalMonitorIds.size === 0) {
      const localInv = await collectLocalTargets({ context, signal });
      const localTarget = findLocalTarget(localInv.targets, wantedId);
      if (localTarget) {
        return { target: localTarget, inventory: localInv };
      }
    }

    const wasSelectedRemote = Boolean(!explicitRequestedId && priorSelectedId === wantedId);
    const wasKnownRemote = remoteTargetProviderMap.has(wantedId);
    if (wasSelectedRemote || wasKnownRemote || remoteLookup.providerError) {
      const unavailableErr = new Error(
        `Remote Dive target "${wantedId}" is offline or unavailable. Selection remains frozen on "${selectedTargetId || wantedId}" and will not fall back to the local desktop. Reconnect the remote provider or explicitly call dive_targets({ action: "select", targetId: "local:primary" }).`,
      );
      unavailableErr.code = 'target_unavailable';
      unavailableErr.targetId = wantedId;
      unavailableErr.frozenSelectedTargetId = selectedTargetId || wantedId;
      if (remoteLookup.providerError) unavailableErr.cause = remoteLookup.providerError;
      throw unavailableErr;
    }

    const notFoundError = new Error(`Unknown or offline Dive target "${wantedId}". Run dive_targets({ action: "list" }) to inspect available local displays and active remote providers.`);
    notFoundError.code = 'target_not_found';
    notFoundError.targetId = wantedId;
    throw notFoundError;
  }

  function stripInternalTargetFields(t) {
    const { _provider, ...publicTarget } = t;
    return publicTarget;
  }

  async function applyTakeoverAction(args = {}, context = {}, { fromHumanPanel = false } = {}) {
    const signal = context?.signal;
    const active = args?.takeoverActive !== undefined ? Boolean(args.takeoverActive) : true;
    const reason = typeof args?.reason === 'string' && args.reason.trim() ? args.reason.trim() : null;
    const requestedTargetId = typeof args?.targetId === 'string' && args.targetId.trim() ? args.targetId.trim() : null;
    const rtState = await ensureDeviceRuntimeOnline({ signal, context });
    if (rtState.active) {
      const scope = resolveCallScope(context);
      let resolvedTargetKey = requestedTargetId ? canonicalizeTargetKey(requestedTargetId) : '';
      if (!resolvedTargetKey) {
        const snap = await deviceRuntimeAdapter.snapshot({ scope, signal }).catch(() => null);
        if (snap) recordRustSnapshot(snap, { scope: resolveCallScope(context) });
        resolvedTargetKey = snap?.selected || getSelectedTargetForScope(context) || snap?.records?.[0]?.key || selectedTargetId || 'local:primary';
      }
      const actor = fromHumanPanel ? 'human' : 'agent';
      const kind = fromHumanPanel ? (args?.kind === 'soft' ? 'soft' : 'manual_lock') : 'agent_pause';
      const ownerId = resolveCallOwner(context, fromHumanPanel ? 'dive-preview' : 'kiki-dive');
      try {
        const transition = active
          ? await deviceRuntimeAdapter.takeover({
              target: resolvedTargetKey,
              actor,
              kind,
              ownerId,
              cause: reason,
              signal,
            })
          : await deviceRuntimeAdapter.releaseTakeover({
              target: resolvedTargetKey,
              actor,
              ownerId: fromHumanPanel ? null : ownerId,
              cause: reason,
              signal,
            });
        emergencyState.latched = Boolean(transition.emergency_latched);
        emergencyState.epoch = decodeProtocolU64(transition.emergency_epoch, emergencyState.epoch);
        const ctrl = transition.control || null;
        const effectiveActive = ctrl ? (ctrl.holder === 'human' || ctrl.kind === 'agent_pause') : active;
        const controlledBy = ctrl?.holder === 'human' ? 'human' : (effectiveActive ? 'human' : 'agent');
        broadcastStreamEvent({
          type: 'takeover',
          targetId: resolvedTargetKey,
          takeoverActive: effectiveActive,
          controlledBy,
          acquiredBy: effectiveActive ? actor : null,
          reason: ctrl?.cause ?? (effectiveActive ? reason : null),
          control: ctrl,
        });
        return {
          output: stringifyResult({
            ok: true,
            driverBackend: 'cua-devices',
            targetId: resolvedTargetKey,
            takeoverActive: effectiveActive,
            controlledBy,
            acquiredBy: effectiveActive ? actor : null,
            reason: ctrl?.cause ?? (effectiveActive ? reason : null),
            epoch: encodeJsonSafeInt(ctrl?.epoch ?? transition.revoked_epoch),
            ...(ctrl ? { control: ctrl } : {}),
            transition,
          }, null, 2),
        };
      } catch (err) {
        const isUnknownDelivery = isUnknownDeliveryError(err);
        return {
          isError: true,
          output: stringifyResult(formatErrorPayload({
            code: isUnknownDelivery ? 'delivery_unknown_after_send' : (err?.code || 'takeover_failed'),
            targetId: resolvedTargetKey,
            ...(isUnknownDelivery ? { remoteRequestSent: true, deliveryStatus: 'unknown' } : {}),
            message: redactRuntimeMessage(err?.message || String(err)),
          }), null, 2),
        };
      }
    }
    return {
      isError: true,
      output: stringifyResult(formatErrorPayload(deviceRuntimeUnavailablePayload(rtState, {
        targetId: requestedTargetId,
        operation: 'takeover',
      })), null, 2),
    };
  }

  async function selectTargetForScopeSerialized({ targetId, requestId = '', context = {}, signal = null } = {}) {
    const scope = resolveCallScope(context);
    const canonical = canonicalizeTargetKey(targetId);
    const state = getOrCreateScopeSelection(scope);
    const myRev = ++state.rev;

    return new Promise((resolve) => {
      const item = { targetKey: canonical, rev: myRev, requestId, context,
        signal: signal ? AbortSignal.any([state.controller.signal, signal]) : state.controller.signal, resolve };
      if (state.running) {
        state.pending?.resolve({ ok: false, code: 'superseded', superseded: true, selectionRev: state.pending.rev });
        state.pending = item;
        return;
      }

      const runNext = async (current) => {
        state.running = true;
        try {
          let activeItem = current;
          while (activeItem) {
            let outcome;
            try {
              state.controller.signal.throwIfAborted();
              const receipt = await deviceRuntimeAdapter.lifecycle({
                target: activeItem.targetKey,
                op: 'select',
                owner: resolveCallOwner(activeItem.context, 'kiki-dive'),
                callId: resolveCallId(activeItem.context.callId || activeItem.requestId, 'select'),
                scope,
                signal: activeItem.signal,
              });
              state.controller.signal.throwIfAborted();
              if (isLifecycleReceiptFailure(receipt)) {
                if (typeof receipt.error_message === 'string') {
                  receipt.error_message = redactRuntimeMessage(receipt.error_message);
                }
                outcome = {
                  ok: false,
                  code: receipt.error_code || `lifecycle_${receipt.status}`,
                  status: receipt.status,
                  targetId: activeItem.targetKey,
                  selectionRev: activeItem.rev,
                  message: redactRuntimeMessage(receipt.error_message || `Select "${activeItem.targetKey}" ended with status "${receipt.status}".`),
                  receipt,
                };
              } else {
                const snap = await deviceRuntimeAdapter.snapshot({ scope, signal: activeItem.signal });
                state.controller.signal.throwIfAborted();
                const isLatest = activeItem.rev === state.rev && !state.pending;
                if (isLatest && snap.selected && canonicalizeTargetKey(snap.selected) !== activeItem.targetKey) {
                  throw Object.assign(new Error('Selection was not committed.'), { code: 'stale_target_selection' });
                }
                recordRustSnapshot(snap, { scope });
                if (isLatest) {
                  state.confirmedRev = activeItem.rev;
                  state.targetKey = activeItem.targetKey;
                  setSelectedTargetForScope(activeItem.targetKey, activeItem.context);
                  const selEvent = {
                    type: 'selected',
                    scope,
                    selectedTargetId: activeItem.targetKey,
                    selectionRev: activeItem.rev,
                    runtimeInstance: snap?.runtime_instance || null,
                  };
                  broadcastCatalogEvent(selEvent, { scope });
                  broadcastStreamEvent(selEvent, { scope });
                  for (const binding of panelBindings.values()) {
                    if (binding.scope === scope && binding.targetKey !== activeItem.targetKey) retirePanelBinding(binding.bindingRef);
                  }
                }
                outcome = {
                  ok: isLatest,
                  selectedTargetId: activeItem.targetKey,
                  selectionRev: activeItem.rev,
                  superseded: !isLatest,
                  ...(snap?.runtime_instance ? { runtimeInstance: snap.runtime_instance } : {}),
                  ...(snap ? { snapshot: snap } : {}),
                  receipt,
                };
              }
            } catch (err) {
              const isUnknownDelivery = isUnknownDeliveryError(err);
              outcome = {
                ok: false,
                code: isUnknownDelivery ? 'delivery_unknown_after_send' : (err?.code || 'select_failed'),
                action: 'select',
                targetId: activeItem.targetKey,
                selectionRev: activeItem.rev,
                ...(isUnknownDelivery ? { remoteRequestSent: true, deliveryStatus: 'unknown' } : {}),
                message: redactRuntimeMessage(err?.message || String(err)),
              };
            }
            activeItem.resolve(outcome);
            activeItem = state.pending;
            state.pending = null;
          }
        } finally {
          state.running = false;
        }
      };

      void runNext(item);
    });
  }

  async function executeTargetsTool(args = {}, context = {}) {
    const action = args?.action || 'list';
    const signal = context?.signal;
    const scope = resolveCallScope(context);

    if (action === 'list' || action === 'refresh') {
      const rtState = await ensureDeviceRuntimeOnline({
        signal,
        context,
        forceProbe: action === 'refresh',
        allowAutoStart: action === 'refresh',
      });
      if (rtState.active) {
        try {
          if (action === 'refresh') {
            await deviceRuntimeAdapter.lifecycle({
              op: 'refresh',
              target: args?.targetId || '',
              owner: resolveCallOwner(context, 'kiki-dive'),
              callId: resolveCallId(args?.requestId, 'refresh'),
              scope,
              signal,
            });
          }
          const snap = await deviceRuntimeAdapter.snapshot({ scope, signal });
          const inv = recordRustSnapshot(snap, { scope: resolveCallScope(context) });
          const effectiveSelected = (scope !== 'default' ? getSelectedTargetForScope(context) : null) || inv.selectedTargetId;
          return {
            output: stringifyResult({
              ok: true,
              driverBackend: 'cua-devices',
              rustBridgeAvailable: true,
              ...(getDeviceRuntimeDiagnostics() ? { deviceRuntime: getDeviceRuntimeDiagnostics() } : {}),
              runtimeInstance: inv.runtimeInstance,
              rev: inv.rev,
              freshness: inv.freshness,
              emergencyLatched: inv.emergencyLatched,
              emergencyEpoch: inv.emergencyEpoch,
              selectedTargetId: effectiveSelected,
              targets: inv.targets,
              providers: [],
            }, null, 2),
          };
        } catch (err) {
          const isUnknownDelivery = isUnknownDeliveryError(err);
          return {
            isError: true,
            output: stringifyResult(formatErrorPayload({
              code: isUnknownDelivery ? 'delivery_unknown_after_send' : (err?.code || `${action}_failed`),
              action,
              ...(args?.targetId ? { targetId: args.targetId } : {}),
              ...(isUnknownDelivery ? { remoteRequestSent: true, deliveryStatus: 'unknown' } : {}),
              message: redactRuntimeMessage(err?.message || String(err)),
            }), null, 2),
          };
        }
      }
      const effectiveSettings = normalizeDiveSettings(context?.settings ?? activeSettings);
      const runtimeDiag = getDeviceRuntimeDiagnostics();
      if (action === 'list') {
        // Strictly L0 instant read: 0 child_process spawns, 0 provider HTTP waits.
        await ensureSelectionLoaded(context);
        const selection = activeDriverSelection || resolveDriverSelection(effectiveSettings);
        const activeBackend = activeDriverKind || selection.kind;
        const rustBridgeAvailable = activeBackend === 'rust-bridge' || Boolean(selection?.probe?.found);
        const hasCached = fastSummaryCache.value !== null;
        const inv = hasCached ? fastSummaryCache.value : emptyTargetsSnapshot(context);
        const listedTargets = inv.targets.map(stripInternalTargetFields);
        const freshness = hasCached
          ? ((Date.now() - fastSummaryCache.at < fastCacheTtlMs) ? 'fresh' : 'stale')
          : 'cold';
        return {
          output: stringifyResult({
            ok: true,
            driverBackend: activeBackend,
            rustBridgeAvailable,
            ...(runtimeDiag ? { deviceRuntime: runtimeDiag } : {}),
            freshness,
            emergencyLatched: emergencyState.latched,
            emergencyEpoch: emergencyState.epoch,
            selectedTargetId: inv.selectedTargetId,
            virtualScreen: inv.virtualScreen,
            targets: listedTargets,
            providers: inv.providers,
            ...(Array.isArray(inv.discoveryWarnings) && inv.discoveryWarnings.length > 0
              ? { discoveryWarnings: inv.discoveryWarnings }
              : {}),
          }, null, 2),
        };
      }
      // Explicit refresh: actively probes local displays and live remote providers.
      const inv = await collectAllTargets({
        context,
        signal,
        fast: false,
      });
      const activeBackend = getDriverBackend();
      const rustBridgeAvailable = activeBackend === 'rust-bridge' || Boolean(activeDriverSelection?.probe?.found);
      return {
        output: stringifyResult({
          ok: true,
          driverBackend: activeBackend,
          rustBridgeAvailable,
          ...(runtimeDiag ? { deviceRuntime: runtimeDiag } : {}),
          freshness: 'fresh',
          emergencyLatched: emergencyState.latched,
          emergencyEpoch: emergencyState.epoch,
          selectedTargetId: inv.selectedTargetId,
          virtualScreen: inv.virtualScreen,
          targets: inv.targets.map(stripInternalTargetFields),
          providers: inv.providers,
          ...(Array.isArray(inv.discoveryWarnings) && inv.discoveryWarnings.length > 0
            ? { discoveryWarnings: inv.discoveryWarnings }
            : {}),
        }, null, 2),
      };
    }

    if (['pair', 'connect', 'disconnect', 'reconnect', 'forget', 'bind', 'open_client'].includes(action)) {
      const rtState = await ensureDeviceRuntimeOnline({ signal, context, forceProbe: true });
      if (rtState.active) {
        const rawSecret = args?.password ?? args?.vncPassword ?? args?.pairingCode ?? args?.ticket ?? null;
        const extraSecrets = typeof rawSecret === 'string' && rawSecret.length > 0 ? [rawSecret] : [];
        try {
          let credRef = typeof args?.credentialRef === 'string' && args.credentialRef.trim()
            ? args.credentialRef.trim()
            : null;
          if (!credRef && typeof rawSecret === 'string' && rawSecret.length > 0) {
            credRef = await deviceRuntimeAdapter.issueCredentialRef({
              target: args?.targetId ? canonicalizeTargetKey(args.targetId) : '',
              op: action,
              sessionId: args?.sessionId || '',
              secret: rawSecret,
              signal,
            });
          }
          const receipt = await deviceRuntimeAdapter.lifecycle({
            target: args?.targetId ? canonicalizeTargetKey(args.targetId) : '',
            op: action,
            owner: resolveCallOwner(context, 'kiki-dive'),
            callId: resolveCallId(args?.requestId, action),
            address: args?.address || null,
            sshHost: args?.sshHost || null,
            credentialRef: credRef,
            sessionId: args?.sessionId || null,
            secrets: extraSecrets,
            signal,
          });
          if (receipt && typeof receipt.error_message === 'string') {
            receipt.error_message = redactRuntimeMessage(receipt.error_message, extraSecrets);
          }
          if (isLifecycleReceiptFailure(receipt)) {
            return {
              isError: true,
              output: stringifyResult(formatErrorPayload({
                code: receipt.error_code || `lifecycle_${receipt.status}`,
                status: receipt.status,
                action,
                targetId: receipt.target_key || args?.targetId || null,
                message: redactRuntimeMessage(
                  receipt.error_message || `Lifecycle "${action}" ended with status "${receipt.status}".`,
                  extraSecrets,
                ),
                receipt,
              }), null, 2),
            };
          }
          return {
            output: stringifyResult({ ok: true, status: receipt.status, receipt }, null, 2),
          };
        } catch (err) {
          const isUnknownDelivery = isUnknownDeliveryError(err);
          return {
            isError: true,
            output: stringifyResult(formatErrorPayload({
              code: isUnknownDelivery ? 'delivery_unknown_after_send' : (err?.code || 'lifecycle_failed'),
              action,
              ...(args?.targetId ? { targetId: args.targetId } : {}),
              ...(isUnknownDelivery ? { remoteRequestSent: true, deliveryStatus: 'unknown' } : {}),
              message: redactRuntimeMessage(err?.message || String(err), extraSecrets),
            }), null, 2),
          };
        } finally {
          if (args && typeof args === 'object') {
            for (const k of ['password', 'vncPassword', 'pairingCode', 'ticket', 'secret']) {
              if (k in args) {
                args[k] = '';
                delete args[k];
              }
            }
          }
        }
      }
      const diag = getDeviceRuntimeDiagnostics();
      const unavailableCode = deviceRuntimeAdapter?.isMounted?.() ? 'device_runtime_unavailable' : 'device_runtime_not_mounted';
      return {
        isError: true,
        output: stringifyResult(formatErrorPayload({
          code: unavailableCode,
          action,
          ...(args?.targetId ? { targetId: args.targetId } : {}),
          ...(diag ? { deviceRuntime: diag } : {}),
          message: diag?.runtimeFile
            ? `Lifecycle action "${action}" requires a running Rust cua-devices daemon (runtime discovery: ${diag.runtimeFile}).`
            : `Lifecycle action "${action}" requires the mounted Wave 0 Rust cua-devices runtime sub-endpoint.`,
        }), null, 2),
      };
    }

    if (action === 'select') {
      const targetId = typeof args?.targetId === 'string' ? args.targetId.trim() : '';
      if (!targetId) {
        return {
          isError: true,
          output: stringifyResult(formatErrorPayload({
            code: 'missing_target_id',
            message: 'select requires targetId',
          }), null, 2),
        };
      }
      const state = getOrCreateScopeSelection(scope);
      const rtState = await ensureDeviceRuntimeOnline({ signal, context });
      if (state.controller.signal.aborted) return { isError: true, output: stringifyResult({ ok: false, code: 'scope_revoked' }) };
      if (rtState.active) {
        const selOut = await selectTargetForScopeSerialized({
          targetId,
          requestId: args?.requestId || '',
          context,
          signal,
        });
        if (!selOut.ok) {
          return {
            isError: true,
            output: stringifyResult(formatErrorPayload(selOut), null, 2),
          };
        }
        return {
          output: stringifyResult(selOut, null, 2),
        };
      }
      const fastSelect = Boolean(args?.fast);
      let target;
      try {
        ({ target } = await resolveActiveTarget(targetId, { context, signal, fast: fastSelect }));
      } catch (resolveError) {
        return {
          isError: true,
          output: stringifyResult(formatErrorPayload({
            code: resolveError?.code || 'target_not_found',
            message: resolveError?.message || String(resolveError),
            targetId: resolveError?.targetId || targetId,
            ...(resolveError?.frozenSelectedTargetId ? { frozenSelectedTargetId: resolveError.frozenSelectedTargetId } : {}),
          }), null, 2),
        };
      }
      setSelectedTargetForScope(target.id, context);
      if (scope === 'default') {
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
      }
      return {
        output: stringifyResult({
          ok: true,
          selectedTargetId: target.id,
          target: stripInternalTargetFields(target),
        }, null, 2),
      };
    }

    if (action === 'takeover') {
      return applyTakeoverAction(args, context, { fromHumanPanel: false });
    }

    return {
      isError: true,
      output: stringifyResult(formatErrorPayload({
        code: 'unsupported_action',
        message: `Unsupported dive_targets action: ${String(action)}`,
      }), null, 2),
    };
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
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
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
      return rounded <= 0 ? 0 : rounded;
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

    const mw = explicitMaxWidth !== undefined
      ? explicitMaxWidth
      : (hasExplicitMaxHeight ? undefined : settings.defaultMaxWidth);
    const mh = explicitMaxHeight !== undefined ? explicitMaxHeight : undefined;
    const normalizedFormat = explicitFormat || 'png';
    const clampedQuality = explicitQuality ?? 80;

    const rtState = await ensureDeviceRuntimeOnline({ signal, context });
    if (rtState.active) {
      return observeViaDeviceRuntime({
        targetId,
        maxWidth: mw,
        maxHeight: mh,
        zoom,
        coordinateMode: mode,
        overlay,
        includeAccessibility,
        format: normalizedFormat,
        quality: clampedQuality,
        context,
        signal,
        recordObservation,
      });
    }

    const { target, inventory } = await resolveActiveTarget(targetId, {
      context,
      signal,
      fast: Boolean(fastTargetLookup),
    });
    const observationKey = canonicalObservationKey(target.id, inventory.primaryMonitorId);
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
      const targetLogicalSize = {
        width: target.dimensions?.width || 1920,
        height: target.dimensions?.height || 1080,
      };
      const scopedPrevObs = getScopedLastObservation(observationKey, context);
      const validatedRemoteZoom = zoom
        ? resolveZoomCropBounds(zoom, {
            coordinateMode: mode,
            logicalSize: targetLogicalSize,
            lastObservation: scopedPrevObs,
          })
        : null;
      const obs = await observeProviderTarget(target._provider, {
        targetId: target.id,
        ...(mw !== undefined ? { maxWidth: mw } : {}),
        ...(mh !== undefined ? { maxHeight: mh } : {}),
        zoom: zoom || undefined,
        coordinateMode: mode,
        includeAccessibility: Boolean(includeAccessibility),
        ...(overlay !== 'grid' && normalizedFormat === 'jpeg'
          ? { format: 'jpeg', quality: clampedQuality }
          : {}),
      }, { signal });
      if (!obs || obs.ok === false) {
        const remoteObsErr = new Error(stripDesktopErrorPrefix(obs?.message || obs?.error || 'Remote provider observation failed.'));
        remoteObsErr.code = obs?.code || 'provider_observe_failed';
        throw remoteObsErr;
      }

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

      const logicalSize = obs.logicalSize || targetLogicalSize;
      const cropBounds = obs.cropBounds || (validatedRemoteZoom
        ? {
            x: validatedRemoteZoom.x,
            y: validatedRemoteZoom.y,
            width: validatedRemoteZoom.width,
            height: validatedRemoteZoom.height,
          }
        : null);
      const capturedAtMs = obs.capturedAtMs || Date.now();
      const observationId = allocateObservationId();
      const providerScreenshotId = typeof obs.screenshotId === 'string' && obs.screenshotId.trim()
        ? obs.screenshotId.trim()
        : null;
      const screenshotId = providerScreenshotId || String(observationId);
      const normalizedFg = normalizeForegroundWindow(obs.foregroundWindow || null);
      const normalizedAx = includeAccessibility
        ? normalizeAccessibilityNodes(obs.accessibility, {
            foregroundWindow: normalizedFg,
            targetOrigin: { x: 0, y: 0 },
            logicalSize,
            maxNodes: hasExplicitMaxAxNodes ? Math.max(1, Math.round(Number(maxAccessibilityNodes))) : undefined,
            overlay,
          })
        : [];
      if (recordObservation) {
        setScopedLastObservation(observationKey, context, {
          capturedAtMs,
          imageBase64: imageBase64 || null,
          imageSize,
          logicalSize,
          targetOrigin: { x: 0, y: 0 },
          cropBounds,
          coordinateMode: mode,
          observationId,
          bridgeObservationId: null,
          screenshotId,
          providerScreenshotId,
          cursor: obs.cursor || null,
          foregroundWindow: normalizedFg,
        });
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
        ...(validatedRemoteZoom?.clamped
          ? { clamped: true, zoomClamped: true, requestedBounds: validatedRemoteZoom.requestedBounds }
          : {}),
        cursor: obs.cursor || null,
        foregroundWindow: normalizedFg,
        takeoverActive: obs.takeoverActive ?? target.takeoverActive ?? null,
        controlledBy: obs.controlledBy ?? target.controlledBy ?? null,
        coordinateMode: mode,
        overlay,
        accessibility: normalizedAx,
        observationId,
        screenshotId,
      };
    }

    const logicalSize = {
      width: target.dimensions.width,
      height: target.dimensions.height,
    };
    const scopedLocalPrevObs = getScopedLastObservation(observationKey, context);
    const resolvedZoom = zoom
      ? resolveZoomCropBounds(zoom, {
          coordinateMode: mode,
          logicalSize,
          lastObservation: scopedLocalPrevObs,
        })
      : null;
    const cropBounds = resolvedZoom
      ? {
          x: resolvedZoom.x,
          y: resolvedZoom.y,
          width: resolvedZoom.width,
          height: resolvedZoom.height,
        }
      : null;

    const captureMonitorId = target.kind === 'local-display'
      ? (typeof target.monitorId === 'string' && target.monitorId.trim()
          ? target.monitorId.trim()
          : (typeof target.aliasFor === 'string' ? target.aliasFor.trim() : ''))
      : '';
    const primaryLocalDriver = getDriver();
    await ensureDriverCapabilitiesLoaded(primaryLocalDriver, { signal });
    const rawLocalCaps = getRawDriverCapabilities(primaryLocalDriver);
    const useAutoFallbackCapture = isAutoFallbackEnabled(primaryLocalDriver) && (
      (overlay === 'som' && !rawLocalCaps.includes('som'))
      || (target.kind === 'local-window' && !rawLocalCaps.includes('window_screenshot'))
    );
    const localDriver = useAutoFallbackCapture ? getAutoFallbackDriver() : primaryLocalDriver;
    const lastObservation = scopedLocalPrevObs || null;
    const effectiveMaxAxNodes = hasExplicitMaxAxNodes
      ? Math.max(1, Math.round(Number(maxAccessibilityNodes)))
      : (overlay === 'som' ? 64 : undefined);
    const deriveFromSource = !useAutoFallbackCapture
      && Boolean(cropBounds)
      && Boolean(recordObservation)
      && lastObservation !== null
      && Number.isInteger(lastObservation.bridgeObservationId)
      && lastObservation.bridgeObservationId > 0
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
      ...(effectiveMaxAxNodes !== undefined ? { maxAccessibilityNodes: effectiveMaxAxNodes } : {}),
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
          sourceObservationId: lastObservation.bridgeObservationId,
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
    const derivedFromSource = Boolean(rawShot.derivedFromSource);
    let resolvedCursor = rawShot.cursor ?? null;
    if (derivedFromSource && !resolvedCursor) {
      if (lastObservation?.cursor) {
        resolvedCursor = { ...lastObservation.cursor };
      } else if (typeof localDriver.getCursorPos === 'function') {
        try {
          const liveCursor = await localDriver.getCursorPos(captureOpts);
          if (liveCursor && Number.isFinite(liveCursor.x) && Number.isFinite(liveCursor.y)) {
            resolvedCursor = { x: Math.round(liveCursor.x), y: Math.round(liveCursor.y) };
          }
        } catch {
          // Leave cursor null if fallback cursor query fails.
        }
      }
    }

    const resolvedLogicalSize = rawShot.logicalSize || logicalSize;
    const resolvedTargetOrigin = rawShot.targetOrigin || { x: target.bounds.x, y: target.bounds.y };
    const normalizedForeground = normalizeForegroundWindow(
      rawShot.foregroundWindow ?? (derivedFromSource ? lastObservation?.foregroundWindow : null),
    );
    const wantsAccessibility = Boolean(includeAccessibility || overlay === 'som');
    const rawAccessibility = wantsAccessibility && Array.isArray(rawShot.accessibility)
      ? rawShot.accessibility
      : [];
    const somDrawn = Boolean(rawShot.somDrawn);
    const normalizedAccessibility = wantsAccessibility
      ? normalizeAccessibilityNodes(rawAccessibility, {
          foregroundWindow: normalizedForeground,
          targetHwnd: target.kind === 'local-window' ? target.hwnd : null,
          somDrawn,
          targetOrigin: resolvedTargetOrigin,
          logicalSize: resolvedLogicalSize,
          maxNodes: effectiveMaxAxNodes,
          overlay,
        })
      : [];
    const axStatus = typeof rawShot.accessibilityStatus === 'string' && rawShot.accessibilityStatus.trim()
      ? rawShot.accessibilityStatus.trim()
      : 'ok';
    const axTruncated = Boolean(rawShot.accessibilityTruncated) || rawAccessibility.length > normalizedAccessibility.length;
    const axError = typeof rawShot.accessibilityError === 'string' && rawShot.accessibilityError.trim()
      ? rawShot.accessibilityError.trim()
      : null;
    const axScopedHwnd = typeof rawShot.accessibilityScopedHwnd === 'string' && rawShot.accessibilityScopedHwnd.trim()
      ? rawShot.accessibilityScopedHwnd.trim()
      : (target.kind === 'local-window' ? target.hwnd : (normalizedForeground?.windowId ?? null));
    let accessibilitySummary;
    if (rawShot.accessibilitySummary !== undefined && rawShot.accessibilitySummary !== null && typeof rawShot.accessibilitySummary === 'object') {
      accessibilitySummary = {
        ...rawShot.accessibilitySummary,
        status: rawShot.accessibilitySummary.status || axStatus,
        ...(Array.isArray(rawShot.accessibilitySummary.nodes)
          ? { nodes: normalizedAccessibility }
          : {}),
        nodeCount: normalizedAccessibility.length,
        truncated: Boolean(rawShot.accessibilitySummary.truncated) || axTruncated,
        ...(axError ? { error: axError } : {}),
        ...(axScopedHwnd ? { scopedHwnd: axScopedHwnd } : {}),
      };
    } else if (wantsAccessibility) {
      accessibilitySummary = {
        status: axStatus,
        sampled_at_ms: capturedAtMs,
        window_id: axScopedHwnd,
        window_title: target.kind === 'local-window' ? (target.label || normalizedForeground?.title || '') : (normalizedForeground?.title ?? ''),
        nodeCount: normalizedAccessibility.length,
        truncated: axTruncated,
        ...(axError ? { error: axError } : {}),
        nodes: normalizedAccessibility,
      };
    }

    const bridgeObservationId = (!useAutoFallbackCapture && Number.isInteger(rawShot.observationId) && rawShot.observationId > 0)
      ? rawShot.observationId
      : null;
    const observationId = allocateObservationId();
    const screenshotId = String(observationId);
    const sameFrameZoomAvailable = Boolean(
      !useAutoFallbackCapture
      && rawShot.sameFrameZoomAvailable === true
      && bridgeObservationId !== null,
    );
    if (recordObservation) {
      const observedGenerationId = (typeof primaryLocalDriver?.getReadyInfo === 'function')
        ? (primaryLocalDriver.getReadyInfo()?.session?.generation_id ?? null)
        : null;
      setScopedLastObservation(observationKey, context, {
        capturedAtMs,
        imageBase64: rawShot.imageBase64 || null,
        imageSize: rawShot.imageSize,
        logicalSize: resolvedLogicalSize,
        targetOrigin: resolvedTargetOrigin,
        cropBounds: rawShot.cropBounds || cropBounds || null,
        coordinateMode: mode,
        observationId,
        bridgeObservationId,
        screenshotId,
        generationId: typeof observedGenerationId === 'number' ? observedGenerationId : null,
        viewGeometry: rawShot.geometry ?? null,
        monitorId: captureMonitorId || null,
        sameFrameZoomAvailable,
        cursor: resolvedCursor,
        foregroundWindow: normalizedForeground,
      });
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
      logicalSize: resolvedLogicalSize,
      targetOrigin: resolvedTargetOrigin,
      cropBounds: rawShot.cropBounds || cropBounds || null,
      ...(resolvedZoom?.clamped
        ? { clamped: true, zoomClamped: true, requestedBounds: resolvedZoom.requestedBounds }
        : {}),
      cursor: resolvedCursor,
      foregroundWindow: normalizedForeground,
      takeoverActive: null,
      controlledBy: null,
      coordinateMode: mode,
      overlay,
      accessibility: normalizedAccessibility,
      ...(accessibilitySummary !== undefined ? { accessibilitySummary } : {}),
      observationId,
      screenshotId,
      derivedFromSource,
      sameFrameZoomAvailable,
    };
  }

  function formatObservationToolOutput(obs, extraFields = {}, imageIn = true) {
    const { imageBase64, ...summary } = obs;
    const textPayload = stringifyResult({ ...extraFields, ...summary }, null, 2);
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
        output: stringifyResult(formatErrorPayload({
          code: err?.code || 'observe_failed',
          message: redactRuntimeMessage(err?.message || String(err)),
          ...(err?.targetId || args?.targetId ? { targetId: err?.targetId || args?.targetId } : {}),
          ...(err?.frozenSelectedTargetId ? { frozenSelectedTargetId: err.frozenSelectedTargetId } : {}),
          ...(err?.takeoverActive ? { takeoverActive: true, controlledBy: err.controlledBy || 'human', ...(err.reason ? { reason: err.reason } : {}) } : {}),
          ...(err?.requestedBounds ? { requestedBounds: err.requestedBounds } : {}),
          ...(err?.validBounds ? { validBounds: err.validBounds } : {}),
          ...(err?.capability ? { capability: err.capability } : {}),
          ...(Array.isArray(err?.searchedCandidates) ? { searchedCandidates: err.searchedCandidates } : {}),
        }), null, 2),
      };
    }
  }

  async function executeActTool(args = {}, context = {}) {
    const signal = context?.signal;
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    const rtState = await ensureDeviceRuntimeOnline({ signal, context });
    if (rtState.active) {
      const res = await actViaDeviceRuntime({
        targetId: args?.targetId ?? null,
        actions: Array.isArray(args?.actions) ? args.actions : [],
        coordinateMode: args?.coordinateMode || 'normalized_1000',
        zoomRelative: Boolean(args?.zoomRelative),
        observeAfter: args?.observeAfter !== false,
        observeOverlay: args?.observeOverlay || 'none',
        observeMaxWidth: args?.observeMaxWidth,
        observeMaxHeight: args?.observeMaxHeight,
        settleMs: args?.settleMs,
        rawOverrideHumanTakeover: args?.overrideHumanTakeover,
        requestId: args?.requestId || '',
        screenshotId: args?.screenshotId ?? null,
        observationId: args?.observationId ?? null,
        fromHumanPanel: false,
        ...(args?.timeoutMs !== undefined ? { timeoutMs: args.timeoutMs } : {}),
        settings,
        context,
        signal,
      });
      if (!res.ok) {
        return {
          isError: true,
          output: stringifyResult(formatErrorPayload(res), null, 2),
        };
      }
      if (res.withObservation && res.observation) {
        return formatObservationToolOutput(res.observation, { actionResult: res.actionSummary }, context?.imageIn !== false);
      }
      return {
        output: stringifyResult(res, null, 2),
      };
    }
    return {
      isError: true,
      output: stringifyResult(formatErrorPayload(deviceRuntimeUnavailablePayload(rtState, {
        targetId: args?.targetId,
        operation: 'dive_act',
      })), null, 2),
    };
  }

  async function executeWindowsTool(args = {}, context = {}) {
    const action = args?.action || 'list';
    const signal = context?.signal;
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);

    const rtState = await ensureDeviceRuntimeOnline({ signal, context });
    if (rtState.active) {
      if (action === 'list') {
        try {
          const entries = await deviceRuntimeAdapter.listWindows({
            target: args?.targetId || null,
            query: args?.query || null,
            signal,
          });
          const windows = entries.map((w) => ({
            hwnd: w.hwnd,
            windowId: w.hwnd,
            title: w.title,
            processName: w.process_name,
            bounds: w.bounds,
            dpi: w.dpi,
            elevatedUipi: w.elevated_uipi,
            visible: w.visible,
            metadataComplete: Boolean(w.bounds && w.title !== undefined),
          }));
          return {
            output: stringifyResult({
              ok: true,
              driverBackend: 'cua-devices',
              count: windows.length,
              metadataComplete: windows.every((w) => w.metadataComplete),
              windows,
            }, null, 2),
          };
        } catch (err) {
          return {
            isError: true,
            output: stringifyResult(formatErrorPayload({
              code: err?.code || 'list_windows_failed',
              action: 'list',
              ...(args?.targetId ? { targetId: args.targetId } : {}),
              message: redactRuntimeMessage(err?.message || String(err)),
            }), null, 2),
          };
        }
      }

      const nativeWinTransport = Boolean(deviceRuntimeAdapter?.isNativeTransport?.());
      if (nativeWinTransport || !emergencyState.latched) {
        const freshSnap = await deviceRuntimeAdapter.snapshot({ signal }).catch(() => null);
        if (freshSnap) recordRustSnapshot(freshSnap);
      }
      if (emergencyState.latched) {
        return {
          isError: true,
          output: stringifyResult(formatErrorPayload({
            code: 'emergency_stop_latched',
            action,
            emergencyLatched: true,
            emergencyEpoch: emergencyState.epoch,
            ...(args?.targetId ? { targetId: args.targetId } : {}),
            message: `Window ${action} blocked: Emergency Stop is latched.`,
          }), null, 2),
        };
      }
      const winTargetIsLocal = !args?.targetId || isLocalTargetId(args.targetId);
      if ((action === 'focus' || action === 'restore') && winTargetIsLocal && settings.operationMode === 'background_strict') {
        return {
          isError: true,
          output: stringifyResult(formatErrorPayload({
            code: 'background_strict_denied',
            action,
            ...(args?.targetId ? { targetId: args.targetId } : {}),
            message: `Window ${action} denied: operationMode is background_strict on local desktop.`,
          }), null, 2),
        };
      }
      const rawHandle = args?.hwnd || args?.windowId || '';
      if ((action === 'focus' || action === 'restore') && (!rawHandle || typeof rawHandle !== 'string' || !rawHandle.trim())) {
        return {
          isError: true,
          output: stringifyResult(formatErrorPayload({
            code: 'missing_hwnd',
            action,
            message: `${action} requires hwnd or windowId.`,
          }), null, 2),
        };
      }
      if (['focus', 'restore', 'rescue'].includes(action) && typeof deviceRuntimeAdapter.windowAction === 'function') {
        try {
          const hwndTrimmed = typeof rawHandle === 'string' ? rawHandle.trim() : '';
          const res = await deviceRuntimeAdapter.windowAction({
            target: args?.targetId || selectedTargetId || null,
            action,
            windowId: hwndTrimmed,
            signal,
          });
          if (res?.ok === false) {
            return {
              isError: true,
              output: stringifyResult(formatErrorPayload({
                code: 'window_action_failed',
                action,
                windowId: hwndTrimmed,
                result: res,
                message: `Window "${action}" was rejected by the device runtime.`,
              }), null, 2),
            };
          }
          let pinnedTargetId = null;
          let pinReceipt = null;
          if (args?.pinTarget && hwndTrimmed) {
            const candidatePinKey = `local:window:${hwndTrimmed}`;
            try {
              pinReceipt = await deviceRuntimeAdapter.lifecycle({
                target: candidatePinKey,
                op: 'bind',
                owner: resolveCallOwner(context, 'kiki-dive'),
                callId: resolveCallId(args?.requestId, 'pin-window'),
                signal,
              });
              if (isLifecycleReceiptFailure(pinReceipt)) {
                return {
                  isError: true,
                  output: stringifyResult(formatErrorPayload({
                    code: pinReceipt.error_code || `pin_target_${pinReceipt.status}`,
                    action,
                    windowId: hwndTrimmed,
                    pinnedTargetId: candidatePinKey,
                    pinReceipt,
                    message: redactRuntimeMessage(
                      pinReceipt.error_message || `Failed to bind window target "${candidatePinKey}" in Rust device catalog.`,
                    ),
                  }), null, 2),
                };
              }
              pinnedTargetId = pinReceipt.target_key || candidatePinKey;
            } catch (pinErr) {
              const isUnknownDelivery = isUnknownDeliveryError(pinErr);
              return {
                isError: true,
                output: stringifyResult(formatErrorPayload({
                  code: isUnknownDelivery ? 'delivery_unknown_after_send' : (pinErr?.code || 'pin_target_failed'),
                  action,
                  windowId: hwndTrimmed,
                  pinnedTargetId: candidatePinKey,
                  ...(isUnknownDelivery ? { remoteRequestSent: true, deliveryStatus: 'unknown' } : {}),
                  message: redactRuntimeMessage(pinErr?.message || String(pinErr)),
                }), null, 2),
              };
            }
          }
          return {
            output: stringifyResult({
              ok: true,
              driverBackend: 'cua-devices',
              action,
              ...(hwndTrimmed ? { windowId: hwndTrimmed, hwnd: hwndTrimmed } : {}),
              ...(pinnedTargetId ? { pinnedTargetId } : {}),
              ...(pinReceipt ? { pinReceipt } : {}),
              result: res,
            }, null, 2),
          };
        } catch (err) {
          const isUnknownDelivery = isUnknownDeliveryError(err);
          return {
            isError: true,
            output: stringifyResult(formatErrorPayload({
              code: isUnknownDelivery ? 'delivery_unknown_after_send' : (err?.code || 'window_action_failed'),
              action,
              ...(isUnknownDelivery ? { remoteRequestSent: true, deliveryStatus: 'unknown' } : {}),
              ...(err?.capability ? { capability: err.capability } : {}),
              ...(args?.targetId ? { targetId: args.targetId } : {}),
              message: redactRuntimeMessage(err?.message || String(err)),
            }), null, 2),
          };
        }
      }
      return {
        isError: true,
        output: stringifyResult(formatErrorPayload({
          code: 'unsupported_capability',
          action,
          capability: `window.${action}`,
          ...(args?.targetId ? { targetId: args.targetId } : {}),
          message: `Mounted cua-devices runtime does not support window action "${action}".`,
        }), null, 2),
      };
    }

    if (action !== 'list') {
      return {
        isError: true,
        output: stringifyResult(formatErrorPayload(deviceRuntimeUnavailablePayload(rtState, {
          targetId: args.targetId,
          operation: `window ${action}`,
        })), null, 2),
      };
    }

    await ensureLocalDriverForSettings(settings);
    const drv = getDriver();
    await ensureDriverCapabilitiesLoaded(drv, { signal });
    const rawCaps = getRawDriverCapabilities(drv);
    const autoFallbackAllowed = isAutoFallbackEnabled(drv);

      const supportsFullWindowList = rawCaps.includes('windows');
      const listDrv = (!supportsFullWindowList && autoFallbackAllowed) ? getAutoFallbackDriver() : drv;
      const res = await listDrv.listWindows(args?.query || '', { signal });
      const windows = (Array.isArray(res?.windows) ? res.windows : [])
        .map((w) => normalizeWindowRecord(w))
        .filter(Boolean);
      const partialMetadata = windows.some((w) => w.metadataComplete === false);
      return {
        output: stringifyResult({
          ok: true,
          count: windows.length,
          metadataComplete: !partialMetadata,
          ...(partialMetadata ? { partialMetadata: true } : {}),
          windows,
        }, null, 2),
      };
  }

  function parsePanelActionBody(body) {
    if (!body || typeof body !== 'object') {
      return { error: 'Panel action payload must be an object.' };
    }
    if (body.inputEnvelope && typeof body.inputEnvelope === 'object') {
      const env = body.inputEnvelope;
      const rawKind = typeof env.kind === 'string' ? env.kind.trim() : '';
      if (!rawKind) return { error: 'Missing kind in inputEnvelope.' };
      const x = Number(env.norm1000X ?? env.normX ?? env.x);
      const y = Number(env.norm1000Y ?? env.normY ?? env.y);
      const hasXY = Number.isFinite(x) && Number.isFinite(y);
      const softPreempt = Boolean(env.softPreempt);
      const gestureId = typeof env.gestureId === 'string' && env.gestureId.trim() ? env.gestureId.trim() : null;
      const gesturePhase = typeof env.gesturePhase === 'string' && env.gesturePhase.trim() ? env.gesturePhase.trim() : null;
      if (rawKind === 'pointer_down') {
        if (!hasXY) return { error: 'pointer_down requires finite coordinates.' };
        return {
          kind: 'mouse_down',
          softPreempt,
          gestureId,
          gesturePhase: gesturePhase || 'begin',
          isRelease: false,
          envelope: env,
          actions: [{ kind: 'mouse_down', x, y, button: env.button || 'left' }],
        };
      }
      if (rawKind === 'pointer_move') {
        if (!hasXY) return { error: 'pointer_move requires finite coordinates.' };
        return {
          kind: 'move',
          softPreempt: false,
          gestureId,
          gesturePhase: gesturePhase || 'active',
          isRelease: false,
          envelope: env,
          actions: [{ kind: 'move', x, y }],
        };
      }
      if (rawKind === 'pointer_up' || rawKind === 'pointer_cancel') {
        const reason = env.reason || rawKind;
        const resolvedPhase = gesturePhase || 'end';
        return {
          kind: 'mouse_up',
          softPreempt: false,
          gestureId,
          gesturePhase: resolvedPhase,
          endsGesture: resolvedPhase === 'end',
          isRelease: rawKind === 'pointer_cancel' || reason === 'target_switch_release' || reason === 'window_blur' || reason === 'blur' || reason === 'stream_closed' || reason === 'stream_paused' || reason === 'target_lost',
          reason,
          envelope: env,
          actions: [{ kind: 'mouse_up', ...(env.moveOnRelease && hasXY ? { x, y } : {}), button: env.button || 'left' }],
        };
      }
      if (rawKind === 'wheel') {
        return {
          kind: 'scroll',
          softPreempt,
          gestureId,
          gesturePhase: gesturePhase || 'pulse',
          isRelease: false,
          envelope: env,
          actions: [{
            kind: 'scroll',
            x: hasXY ? x : 500,
            y: hasXY ? y : 500,
            deltaX: Number(env.deltaX) || 0,
            deltaY: Number(env.deltaY) || 0,
          }],
        };
      }
      if (rawKind === 'key_down') {
        const keyVal = typeof env.key === 'string' && env.key ? env.key : String(env.code || '');
        if (!keyVal) return { error: 'key_down requires key or code.' };
        return {
          kind: 'key_down',
          softPreempt,
          gestureId,
          gesturePhase: gesturePhase || 'begin',
          isRelease: false,
          envelope: env,
          actions: [{
            kind: 'key_down',
            key: keyVal,
            code: env.code || keyVal,
            ...(Array.isArray(env.modifiers) && env.modifiers.length > 0 ? { modifiers: env.modifiers } : {}),
          }],
        };
      }
      if (rawKind === 'key_up') {
        const keyVal = typeof env.key === 'string' && env.key ? env.key : String(env.code || '');
        if (!keyVal) return { error: 'key_up requires key or code.' };
        const resolvedPhase = gesturePhase || 'end';
        return {
          kind: 'key_up',
          softPreempt: false,
          gestureId,
          gesturePhase: resolvedPhase,
          endsGesture: resolvedPhase === 'end',
          isRelease: true,
          reason: env.reason || 'key_up',
          envelope: env,
          actions: [{ kind: 'key_up', key: keyVal, code: env.code || keyVal }],
        };
      }
      if (rawKind === 'type') {
        const textVal = String(env.text ?? '');
        if (!textVal) return { error: 'type requires non-empty text.' };
        return {
          kind: 'type',
          softPreempt: Boolean(env.softPreempt),
          gestureId,
          gesturePhase: gesturePhase || 'pulse',
          endsGesture: false,
          isRelease: false,
          reason: env.reason || 'ime_commit',
          envelope: env,
          actions: [{
            kind: 'type',
            text: textVal,
            mode: env.mode || 'auto',
            submit: Boolean(env.submit),
          }],
        };
      }
      if (rawKind === 'wake' || rawKind === 'sleep') {
        return { kind: rawKind, gesturePhase: 'pulse', envelope: env, actions: [{ kind: rawKind }] };
      }
      if (rawKind === 'key' && env.key) {
        return { kind: 'key', gesturePhase: 'pulse', envelope: env, actions: [{ kind: 'key', key: env.key }] };
      }
      if (rawKind === 'click' && hasXY) {
        return { kind: 'click', gesturePhase: 'pulse', envelope: env, actions: [{ kind: 'click', x, y, button: env.button || 'left' }] };
      }
      return { error: `Unsupported inputEnvelope kind: ${rawKind}` };
    }
    return { error: 'Input envelope required.' };
  }

  async function performPanelHumanAction(body = {}, context = {}, { fromHumanPanel = false, boundBinding = null } = {}) {
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    const parsedAction = parsePanelActionBody(body);
    if (parsedAction.error) {
      return {
        ok: false,
        code: 'invalid_action',
        message: parsedAction.error,
        targetId: boundBinding?.targetKey || body?.inputEnvelope?.targetId || body?.inputEnvelope?.targetKey || body?.targetId || selectedTargetId || null,
        executed: 0,
      };
    }
    const { targetKey: targetModKey, sessionKey: panelSessionKey, scope, ownerId } = boundBinding;
    const requestedTargetRaw = targetModKey;
    checkBinding(boundBinding);
    const rtState = await resolveActiveDeviceRuntime({ signal: context.signal });
    checkBinding(boundBinding);
    if (rtState.active) {
      const panelTargetKey = JSON.stringify([panelSessionKey, targetModKey]);
      const reason = parsedAction.reason || parsedAction.kind;
      let existingGesture = panelActiveGestures.get(panelTargetKey);
      if (existingGesture?.usedNativePreempt && deviceRuntimeAdapter.isNativeTransport?.()
        && !deviceRuntimeAdapter.hasGestureControl({ target: targetModKey, sessionId: panelSessionKey })) {
        forgetPanelGesture(panelTargetKey);
        if (parsedAction.gesturePhase !== 'begin') {
          return { ok: false, code: 'gesture_closed', message: 'Input connection closed.', executed: 0 };
        }
        existingGesture = null;
      }
      const isContinuousBegin = parsedAction.kind === 'mouse_down' || parsedAction.kind === 'key_down';
      const shouldPreempt = fromHumanPanel && !parsedAction.isRelease && !parsedAction.endsGesture
        && parsedAction.kind !== 'move' && !existingGesture;

      let preemptedEpoch = null;
      let preemptedControl = null;
      let usedNativePreempt = false;
      let startedPulsePreempt = false;
      const preRuntimeInstance = boundBinding.runtimeInstance;
      const collectedCleanupUnconfirmed = [];
      const appendCleanupUnconfirmed = (val) => {
        if (!val) return;
        if (Array.isArray(val)) {
          for (const item of val) {
            if (typeof item === 'string' && item.trim()) collectedCleanupUnconfirmed.push(item);
          }
        } else if (typeof val === 'string' && val.trim()) {
          collectedCleanupUnconfirmed.push(val);
        }
      };

      if (shouldPreempt) {
        const preSnap = await deviceRuntimeAdapter.snapshot({ scope, signal: context?.signal });
        checkBinding(boundBinding, preSnap);
        recordRustSnapshot(preSnap, { scope });
        const preRec = findSnapshotTargetRecord(preSnap, targetModKey);
        if (compareProtocolU64(parsedAction.envelope.geometryRev, boundBinding.geometryRev) !== 0) {
          return { ok: false, code: 'stale_geometry', executed: 0, message: 'Screen geometry changed.' };
        }
        {
          const supportsNativePreempt = typeof deviceRuntimeAdapter.humanPreemptBegin === 'function'
            && Boolean(deviceRuntimeAdapter.hasCapability?.('control.human_preempt.v1'));
          if (supportsNativePreempt) {
            try {
              const pRes = await deviceRuntimeAdapter.humanPreemptBegin({
                target: targetModKey,
                sessionId: panelSessionKey,
                ownerId,
                cause: 'preview_human_preempt',
                expectedRuntimeInstance: boundBinding.runtimeInstance,
                signal: context?.signal ?? null,
              });
              usedNativePreempt = true;
              preemptedControl = pRes?.control || null;
              appendCleanupUnconfirmed(pRes?.cleanup_unconfirmed);
              preemptedEpoch = decodeProtocolU64(pRes?.control?.epoch ?? pRes?.epoch, null);
              if (!boundBinding.active) deviceRuntimeAdapter.closeGestureControl?.({ target: targetModKey, sessionId: panelSessionKey });
              checkBinding(boundBinding, preSnap);
            } catch (preemptErr) {
              // R5-06 / R6-02: Never misclassify post-send unknown errors as unsupported capability.
              if (isUnknownDeliveryError(preemptErr) || preemptErr?.sent === true) {
                throw preemptErr;
              }
              const code = String(preemptErr?.code || '').trim().toLowerCase();
              const isExplicitPreDispatchUnsupported = code === 'unsupported'
                || code === 'unsupported_capability'
                || code === 'unsupported_request'
                || code === 'unknown_request'
                || code === 'not_implemented'
                || code === 'method_not_found';
              if (!isExplicitPreDispatchUnsupported) {
                throw preemptErr;
              }
            }
          }
          if (!usedNativePreempt && (parsedAction.softPreempt || !parsedAction.envelope)
            && typeof deviceRuntimeAdapter.takeover === 'function') {
            // Preserve existing human holder (e.g. L2 manual_lock); only soft-preempt Free/Agent holders.
            if (preRec && preRec.control?.holder !== 'human') {
              checkBinding(boundBinding, preSnap);
              const tkRes = await deviceRuntimeAdapter.takeover({
                target: targetModKey,
                actor: 'human',
                kind: 'soft',
                ownerId,
                cause: 'preview_human_preempt',
                signal: context?.signal ?? null,
              });
              preemptedControl = tkRes?.control || null;
              appendCleanupUnconfirmed(tkRes?.cleanup_unconfirmed);
              preemptedEpoch = decodeProtocolU64(tkRes?.control?.epoch ?? tkRes?.revoked_epoch, null);
            } else if (preRec?.control) {
              preemptedControl = preRec.control;
              preemptedEpoch = decodeProtocolU64(preRec.control.epoch, null);
            }
          }
          checkBinding(boundBinding, preSnap);
          const preBeginLeaseEpoch = decodeProtocolU64(parsedAction.envelope?.leaseEpoch, null);
          if (isContinuousBegin) {
            panelActiveGestures.set(panelTargetKey, {
              targetKey: targetModKey,
              sessionKey: panelSessionKey,
              ownerId,
              scope,
              runtimeInstance: preRuntimeInstance,
              usedNativePreempt,
              preBeginLeaseEpoch,
              confirmedLeaseEpoch: preemptedEpoch,
            });
          } else if (usedNativePreempt) {
            startedPulsePreempt = true;
          }
        }
      } else if (existingGesture && existingGesture.confirmedLeaseEpoch !== null) {
        // H1: If MOVE/UP/key_up belongs to this active gesture and was stamped with the pre-begin
        // leaseEpoch before the begin ACK updated the router, advance it to the confirmed begin epoch
        // (without disabling epoch_revoked for truly stale or externally revoked epochs).
        const envLease = parsedAction.envelope?.leaseEpoch;
        const envLeaseNum = decodeProtocolU64(envLease, null);
        if (
          envLeaseNum === null
          || (existingGesture.preBeginLeaseEpoch !== null && envLeaseNum === existingGesture.preBeginLeaseEpoch)
        ) {
          preemptedEpoch = existingGesture.confirmedLeaseEpoch;
        }
      }

      const res = await actViaDeviceRuntime({
        targetId: requestedTargetRaw || targetModKey,
        actions: parsedAction.actions,
        coordinateMode: body.inputEnvelope?.coordinateMode || body.coordinateMode || 'normalized_1000',
        observeAfter: false,
        requestId: body.requestId || body.callId || '',
        panelEnvelope: parsedAction.envelope,
        preemptedEpoch,
        preemptedControl,
        isRelease: parsedAction.isRelease,
        fromHumanPanel, boundBinding,
        settings,
        context: { ...context, ownerId },
        signal: context.signal,
      });
      appendCleanupUnconfirmed(res.cleanup_unconfirmed);
      const finish = parsedAction.endsGesture && existingGesture && res.ok;
      if (startedPulsePreempt || (finish && existingGesture.usedNativePreempt)) {
        try {
          const end = await deviceRuntimeAdapter.humanGestureEnd({
            target: targetModKey, sessionId: panelSessionKey, cause: reason, signal: context.signal,
          });
          if (end.control) res.control = end.control;
          appendCleanupUnconfirmed(end.cleanup_unconfirmed);
        } catch (error) {
          res.gestureEndError = redactRuntimeMessage(error.message);
          appendCleanupUnconfirmed(res.gestureEndError);
          deviceRuntimeAdapter.closeGestureControl?.({ target: targetModKey, sessionId: panelSessionKey });
        }
      }
      if (finish) forgetPanelGesture(panelTargetKey);

      if (collectedCleanupUnconfirmed.length > 0) {
        res.cleanupConfirmed = false;
        res.cleanupUnconfirmed = collectedCleanupUnconfirmed;
        res.cleanup_unconfirmed = collectedCleanupUnconfirmed;
      }

      return res;
    }
    return deviceRuntimeUnavailablePayload(rtState, {
      targetId: requestedTargetRaw,
      operation: 'panel_action',
    });
  }

  async function executeEmergencyStop(body = {}, context = {}) {
    const scope = resolveCallScope(context);
    const rtState = await resolveActiveDeviceRuntime({ signal: context.signal });
    context.signal?.throwIfAborted();
    const caps = getAdapterNegotiatedCapabilities();
    if (!rtState.active || !caps.emergencyStop) {
      return {
        ok: false,
        confirmed: false,
        unconfirmed: true,
        code: rtState.reason === 'explicit_cli_binary_invalid' ? 'explicit_cli_binary_invalid' : 'unsupported_capability',
        emergencyStopSupported: false,
        ...(getDeviceRuntimeDiagnostics() ? { deviceRuntime: getDeviceRuntimeDiagnostics() } : {}),
        emergencyLatched: emergencyState.latched,
        emergencyEpoch: emergencyState.epoch,
        message: 'Emergency Stop requires a handshaked Wave 0 Rust cua-devices runtime with host token and emergency_stop capability.',
      };
    }
    try {
      const wantLatched = body.latched !== false;
      const transition = wantLatched
        ? await deviceRuntimeAdapter.emergencyStop({ reason: body.reason || 'panel_estop', signal: context?.signal })
        : await deviceRuntimeAdapter.clearEmergencyStop({ actor: 'human', signal: context?.signal });
      emergencyState.latched = Boolean(transition.emergency_latched);
      emergencyState.epoch = decodeProtocolU64(transition.emergency_epoch);
      emergencyState.reason = wantLatched ? (body.reason || 'panel_estop') : null;
      const runtimeInstance = deviceRuntimeAdapter.getHandshake?.()?.runtime_instance
        || rustSnapshotCacheByScope.get(scope)?.runtimeInstance
        || null;
      const affectedDomains = Array.isArray(transition.affected_domains)
        ? transition.affected_domains
        : (Array.isArray(transition.domains) ? transition.domains : ['all']);
      const controlEvent = {
        type: 'emergency',
        runtimeInstance,
        emergencyEpoch: encodeJsonSafeInt(emergencyState.epoch),
        emergencyEpochStr: encodeDecimalIntString(emergencyState.epoch),
        latched: emergencyState.latched,
        emergencyLatched: emergencyState.latched,
        affectedDomains,
        confirmed: true,
        reason: emergencyState.reason,
      };
      reportEmergency(scope, { runtime_instance: runtimeInstance, emergency_epoch: emergencyState.epoch, emergency_latched: emergencyState.latched });
      broadcastCatalogEvent(controlEvent);
      broadcastStreamEvent({
        type: 'stateChanged',
        emergencyLatched: emergencyState.latched,
        emergencyEpoch: emergencyState.epoch,
        runtimeInstance,
        affectedDomains,
      });
      const snap = await deviceRuntimeAdapter.snapshot({ scope, signal: context?.signal }).catch(() => null);
      if (snap && compareProtocolU64(snap.emergency_epoch, emergencyState.epoch) >= 0) {
        recordRustSnapshot(snap);
      } else if (snap) {
        recordRustSnapshot({
          ...snap,
          emergency_latched: emergencyState.latched,
          emergency_epoch: emergencyState.epoch,
        }, { scope });
      }
      return {
        ok: true,
        confirmed: true,
        unconfirmed: false,
        runtimeInstance,
        affectedDomains,
        emergencyLatched: emergencyState.latched,
        emergencyEpoch: emergencyState.epoch,
        transition,
        ...(snap ? { snapshot: snap } : {}),
      };
    } catch (err) {
      const isUnknownDelivery = isUnknownDeliveryError(err);
      return {
        ok: false,
        confirmed: false,
        unconfirmed: true,
        code: isUnknownDelivery ? 'delivery_unknown_after_send' : (err?.code || 'emergency_stop_failed'),
        ...(isUnknownDelivery
          ? { remoteRequestSent: true, deliveryStatus: 'unknown' }
          : { emergencyLatched: emergencyState.latched, emergencyEpoch: emergencyState.epoch }),
        message: redactRuntimeMessage(err?.message || 'Emergency Stop transition failed.'),
      };
    }
  }

  async function handlePanelRequest(action, args = {}, context = {}) {
    const rawBody = args && typeof args === 'object' ? args : {};
    const {
      fromHumanPanel: _ignoredFromHumanPanelClaim,
      overrideHumanTakeover: _ignoredOverrideHumanTakeoverClaim,
      humanPanelToken: _ignoredHumanPanelTokenClaim,
      ...body
    } = rawBody;
    const fromHumanPanel = context.origin === 'panel' && Boolean(context.panelInstanceId);
    if (action === 'action') return { ok: false, code: 'input_stream_required', message: 'Use the bound input stream.' };
    if (['emergency_stop', 'takeover'].includes(action) && !fromHumanPanel) {
      return { ok: false, code: 'panel_required', message: 'A mounted panel is required.' };
    }
    if (context?.settings) {
      rawActiveSettings = context.settings;
      activeSettings = normalizeDiveSettings(context.settings);
    }

    if (action === 'state') {
      const rtState = await ensureDeviceRuntimeOnline({
        signal: context?.signal,
        context,
        allowAutoStart: body.noSpawn !== true,
      });
      if (rtState.active) {
        const scope = resolveCallScope(context);
        const snap = await deviceRuntimeAdapter.snapshot({ scope, signal: context?.signal });
        const inv = recordRustSnapshot(snap, { scope: resolveCallScope(context) });
        const effectiveSelected = (scope !== 'default' ? getSelectedTargetForScope(context) : null) || inv.selectedTargetId;
        const activeTarget = inv.targets.find((t) => t.id === effectiveSelected) || null;
        const caps = getAdapterNegotiatedCapabilities();
        return {
          ok: true,
          snapshot: snap,
          capabilities: {
            emergencyStop: caps.emergencyStop,
            lifecycle: caps.lifecycle,
            windowRescue: caps.windowRescue,
            transientCredentials: caps.transientCredentials,
            screenV2: caps.screenV2,
            watch: caps.watch,
            humanPreempt: Boolean(caps.humanPreempt),
            observeGridOverlay: Boolean(caps.observeGridOverlay),
            managedBrowserOwner: daemonManagedBrowserOwnerState === 'supported',
          },
          ...(getDeviceRuntimeDiagnostics() ? { deviceRuntime: getDeviceRuntimeDiagnostics() } : {}),
          emergencyLatched: emergencyState.latched,
          emergencyEpoch: emergencyState.epoch,
          selectedTargetId: effectiveSelected,
          targets: inv.targets,
          providers: [],
          takeoverActive: Boolean(activeTarget?.takeoverActive),
          controlledBy: activeTarget?.controlledBy || 'agent',
          driverBackend: 'cua-devices',
          rustBridgeAvailable: true,
        };
      }
      return { ...deviceRuntimeUnavailablePayload(rtState, { operation: 'state' }), capabilities: getAdapterNegotiatedCapabilities() };
    }

    if (action === 'setControlPolicy' || action === 'set_control_policy') {
      const rtState = await ensureDeviceRuntimeOnline({ signal: context?.signal, context });
      if (!rtState.active) {
        return {
          ok: false,
          code: 'device_runtime_unavailable',
          message: 'Control policy updates require an active Rust cua-devices runtime.',
        };
      }
      const rawPolicyInput = body.policy && typeof body.policy === 'object' ? body.policy : body;
      const explicitPatch = parseExplicitControlPolicyPatch(rawPolicyInput);
      const targetKey = body.targetId || body.target || getSelectedTargetForScope(context) || selectedTargetId || 'local:primary';
      const syncRes = await syncRustControlPolicy({
        policyPatch: explicitPatch,
        targetKey,
        signal: context?.signal,
      });
      if (syncRes?.error) {
        const isUnknownDelivery = !syncRes.readFailed && isUnknownDeliveryError(syncRes.error);
        return {
          ok: false,
          code: isUnknownDelivery ? 'delivery_unknown_after_send' : (syncRes.error?.code || 'control_policy_sync_failed'),
          ...(isUnknownDelivery ? { deliveryStatus: 'unknown', remoteRequestSent: true } : {}),
          message: redactRuntimeMessage(syncRes.error?.message || String(syncRes.error)),
        };
      }
      let snap = null;
      if (syncRes?.synced) {
        try {
          snap = await deviceRuntimeAdapter.snapshot({ scope: resolveCallScope(context), signal: context?.signal });
          recordRustSnapshot(snap, { scope: resolveCallScope(context) });
        } catch (refreshErr) {
          const isUnknownDelivery = isUnknownDeliveryError(refreshErr);
          return {
            ok: false,
            code: isUnknownDelivery ? 'delivery_unknown_after_send' : (refreshErr?.code || 'snapshot_refresh_failed'),
            ...(isUnknownDelivery ? { deliveryStatus: 'unknown', remoteRequestSent: true } : {}),
            message: redactRuntimeMessage(refreshErr?.message || String(refreshErr)),
          };
        }
      }
      return {
        ok: true,
        synced: Boolean(syncRes?.synced),
        ...(syncRes?.control ? { control: syncRes.control } : {}),
        ...(snap ? { snapshot: snap } : {}),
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
        reason: body.reason || (nextActive ? 'Locked from Dive Preview' : null),
        ...(body.retryCleanup === true ? { retryCleanup: true } : {}),
      }, context, { fromHumanPanel });
      return JSON.parse(res.output);
    }

    if (action === 'lifecycle') {
      const transientCred = body.transientCredential && typeof body.transientCredential === 'object'
        ? body.transientCredential
        : null;
      const rawSecret = transientCred?.password
        ?? transientCred?.vncPassword
        ?? transientCred?.pairingCode
        ?? transientCred?.ticket
        ?? body.password
        ?? body.vncPassword
        ?? body.pairingCode
        ?? body.ticket
        ?? null;
      const extraSecrets = typeof rawSecret === 'string' && rawSecret.length > 0 ? [rawSecret] : [];
      try {
        const rtState = await ensureDeviceRuntimeOnline({ signal: context?.signal, context, forceProbe: true });
        if (!rtState.active) {
          const diag = getDeviceRuntimeDiagnostics();
          const unavailableCode = deviceRuntimeAdapter?.isMounted?.() ? 'device_runtime_unavailable' : 'device_runtime_not_mounted';
          return {
            ok: false,
            code: unavailableCode,
            op: body.op || null,
            target: body.target || null,
            ...(diag ? { deviceRuntime: diag } : {}),
            message: diag?.runtimeFile
              ? `Lifecycle operation "${String(body.op || '')}" requires a running Rust cua-devices daemon (runtime discovery: ${diag.runtimeFile}).`
              : `Lifecycle operation "${String(body.op || '')}" requires the mounted Wave 0 Rust cua-devices runtime.`,
          };
        }
        let credRef = typeof body.credentialRef === 'string' && body.credentialRef.trim()
          ? body.credentialRef.trim()
          : (typeof transientCred?.credentialRef === 'string' && transientCred.credentialRef.trim()
            ? transientCred.credentialRef.trim()
            : undefined);
        if (!credRef && typeof rawSecret === 'string' && rawSecret.length > 0) {
          credRef = await deviceRuntimeAdapter.issueCredentialRef({
            target: body.target || '',
            op: body.op || 'connect',
            sessionId: body.sessionId || transientCred?.sessionId || '',
            secret: rawSecret,
            signal: context?.signal,
          });
        }
        const receipt = await deviceRuntimeAdapter.lifecycle({
          scope: resolveCallScope(context),
          target: body.target || '',
          op: body.op,
          owner: resolveCallOwner(context, 'dive-preview'),
          callId: resolveCallId(context.callId, 'panel'),
          address: body.address || undefined,
          sshHost: body.sshHost || undefined,
          credentialRef: credRef,
          sessionId: body.sessionId || undefined,
          waitMs: body.waitMs,
          secrets: extraSecrets,
          signal: context?.signal,
        });
        if (receipt && typeof receipt.error_message === 'string') {
          receipt.error_message = redactRuntimeMessage(receipt.error_message, extraSecrets);
        }
        const snap = await deviceRuntimeAdapter.snapshot({ scope: resolveCallScope(context), signal: context?.signal }).catch(() => null);
        if (snap) recordRustSnapshot(snap, { scope: resolveCallScope(context) });
        if (isLifecycleReceiptFailure(receipt)) {
          return {
            ok: false,
            status: receipt.status,
            code: receipt.error_code || `lifecycle_${receipt.status}`,
            message: redactRuntimeMessage(
              receipt.error_message || `Lifecycle "${String(body.op || '')}" ended with status "${receipt.status}".`,
              extraSecrets,
            ),
            receipt,
            ...(snap ? { snapshot: snap } : {}),
          };
        }
        return { ok: true, status: receipt.status, receipt, ...(snap ? { snapshot: snap } : {}) };
      } catch (err) {
        const isUnknownDelivery = isUnknownDeliveryError(err);
        return {
          ok: false,
          code: isUnknownDelivery ? 'delivery_unknown_after_send' : (err?.code || 'lifecycle_failed'),
          ...(isUnknownDelivery ? { remoteRequestSent: true, deliveryStatus: 'unknown' } : {}),
          message: redactRuntimeMessage(err?.message || 'Lifecycle operation failed.', extraSecrets),
        };
      } finally {
        for (const holder of [rawBody, body, transientCred]) {
          if (!holder || typeof holder !== 'object') continue;
          for (const k of ['password', 'vncPassword', 'pairingCode', 'ticket', 'secret']) {
            if (k in holder) {
              holder[k] = '';
              delete holder[k];
            }
          }
        }
      }
    }

    if (action === 'emergency_stop') {
      return executeEmergencyStop(body, context);
    }

    if (action === 'frame') {
      let obs;
      try {
        obs = await captureTargetObservation({
          targetId: body.targetId,
          ...(body.maxWidth !== undefined ? { maxWidth: body.maxWidth } : {}),
          ...(body.maxHeight !== undefined ? { maxHeight: body.maxHeight } : {}),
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
        return {
          ok: true,
          targetId: obs.targetId,
          dataUrl: `data:${obs.mimeType || 'image/png'};base64,${obs.imageBase64}`,
          imageSize: obs.imageSize,
          logicalSize: obs.logicalSize,
          cursorNorm,
          foregroundWindow: obs.foregroundWindow,
          takeoverActive: obs.takeoverActive,
          controlledBy: obs.controlledBy,
          lastAction: null,
          capturedAtMs: obs.capturedAtMs,
        };
    }

    if (action === 'windows') {
      const res = await executeWindowsTool(body, context);
      return JSON.parse(res.output);
    }

    return { ok: false, error: `Unsupported Dive panel action: ${String(action)}` };
  }

  async function openCatalogPanelStream(body, session, context) {
    const rtState = await ensureDeviceRuntimeOnline({
      signal: session.signal,
      context,
      allowAutoStart: body.noSpawn !== true,
    });
    if (!rtState.active) {
      const payload = deviceRuntimeUnavailablePayload(rtState, { operation: 'catalog_stream' });
      const err = new Error(payload.message);
      err.code = payload.code;
      throw err;
    }
    const scope = resolveCallScope(context);
    const snap = await deviceRuntimeAdapter.snapshot({ scope, signal: session.signal });
    session.signal.throwIfAborted();
    const inv = recordRustSnapshot(snap, { scope: resolveCallScope(context) });
    const runtimeInstance = snap.runtime_instance || deviceRuntimeAdapter.getHandshake?.()?.runtime_instance || null;
    const watchSupported = typeof deviceRuntimeAdapter.watch === 'function'
      && Boolean(deviceRuntimeAdapter.hasCapability?.('catalog.watch.v1'));
    const effectiveSelected = (scope !== 'default' ? getSelectedTargetForScope(context) : null) || inv.selectedTargetId;

    let closed = false;
    const controller = new AbortController();
    const releaseWatch = retainScopeWatch(context, snap);

    const subscriber = {
      scope,
      sendEvent(ev) {
        if (closed || session.signal?.aborted) return;
        try { session.sendText(ev); } catch {}
      },
      revoke(reason) {
        if (closed) return;
        try {
          session.sendText({ type: 'scopeRevoked', scope, reason });
        } catch {}
        cleanup();
      },
      close() {
        cleanup();
      },
    };

    const unregisterScope = registerScopeHandle(scope, subscriber);
    activeCatalogStreams.add(subscriber);

    const cleanup = () => {
      if (closed) return;
      closed = true;
      session.signal?.removeEventListener?.('abort', cleanup);
      controller.abort();
      releaseWatch();
      activeCatalogStreams.delete(subscriber);
      unregisterScope();
    };

    session.signal?.addEventListener?.('abort', cleanup, { once: true });

    const caps = getAdapterNegotiatedCapabilities();
    return {
      result: {
        protocol: 'dive.catalog.v1',
        mode: watchSupported ? 'watch' : 'snapshot',
        scope,
        runtimeInstance,
        rev: encodeJsonSafeInt(snap.rev ?? 0),
        revStr: encodeDecimalIntString(snap.rev ?? 0),
        selectedTargetId: effectiveSelected,
        selectionRev: getOrCreateScopeSelection(scope).rev,
        emergencyLatched: emergencyState.latched,
        emergencyEpoch: encodeJsonSafeInt(emergencyState.epoch),
        emergencyEpochStr: encodeDecimalIntString(emergencyState.epoch),
        snapshot: snap,
        targets: inv.targets,
        capabilities: {
          emergencyStop: caps.emergencyStop,
          lifecycle: caps.lifecycle,
          windowRescue: caps.windowRescue,
          transientCredentials: caps.transientCredentials,
          screenV2: caps.screenV2,
          watch: caps.watch,
          humanPreempt: Boolean(caps.humanPreempt),
          observeGridOverlay: Boolean(caps.observeGridOverlay),
        },
      },
      onText(rawText) {
        if (closed || session.signal.aborted) return;
        try {
          const msg = typeof rawText === 'string' ? JSON.parse(rawText) : rawText;
          if (!msg || typeof msg !== 'object') return;
          if (msg.type === 'emergency_stop' || msg.type === 'clear_emergency_stop') {
            if (context.origin !== 'panel' || !context.panelInstanceId) return;
            const wantLatched = msg.type === 'clear_emergency_stop' ? false : (msg.latched !== false);
            void executeEmergencyStop({ latched: wantLatched, reason: msg.reason || 'catalog_estop' }, { ...context, signal: controller.signal })
              .then((res) => {
                if (closed) return;
                session.sendText({
                  type: 'emergencyStopResult',
                  requestId: msg.requestId ?? null,
                  ...res,
                });
              })
              .catch((err) => {
                if (closed) return;
                session.sendText({
                  type: 'emergencyStopResult',
                  requestId: msg.requestId ?? null,
                  ok: false,
                  confirmed: false,
                  unconfirmed: true,
                  code: err?.code || 'emergency_stop_failed',
                  message: redactRuntimeMessage(err?.message || 'Emergency Stop failed.'),
                });
              });
            return;
          }
          if (msg.type === 'refresh') {
            void deviceRuntimeAdapter.snapshot({ scope, signal: session.signal })
              .then((nextSnap) => {
                if (closed) return;
                const nextInv = recordRustSnapshot(nextSnap, { scope });
                session.sendText({
                  type: 'catalogSnapshot',
                  scope,
                  runtimeInstance: nextSnap.runtime_instance || runtimeInstance,
                  rev: encodeJsonSafeInt(nextSnap.rev ?? 0),
                  revStr: encodeDecimalIntString(nextSnap.rev ?? 0),
                  selectedTargetId: (scope !== 'default' ? getSelectedTargetForScope(context) : null) || nextInv.selectedTargetId,
                  emergencyLatched: emergencyState.latched,
                  emergencyEpoch: encodeJsonSafeInt(emergencyState.epoch),
                  snapshot: nextSnap,
                  targets: nextInv.targets,
                });
              })
              .catch((err) => {
                if (closed) return;
                session.sendText({
                  type: 'catalogError',
                  code: err?.code || 'refresh_failed',
                  message: redactRuntimeMessage(err?.message || String(err)),
                });
              });
            return;
          }
          if (msg.type === 'close') {
            cleanup();
          }
        } catch {}
      },
      onClose() {
        cleanup();
      },
    };
  }

  async function openInputPanelStream(body, session, context) {
    const rtState = await ensureDeviceRuntimeOnline({
      signal: session.signal,
      context,
      allowAutoStart: body.noSpawn !== true,
    });
    if (!rtState.active) {
      const payload = deviceRuntimeUnavailablePayload(rtState, { operation: 'input_stream' });
      const err = new Error(payload.message);
      err.code = payload.code;
      throw err;
    }
    const scope = resolveCallScope(context);
    session.signal.throwIfAborted();
    const panelInstance = resolvePanelInstanceId(context);
    const initialRuntimeInstance = deviceRuntimeAdapter.getHandshake?.()?.runtime_instance
      || rustSnapshotCacheByScope.get(scope)?.runtimeInstance
      || null;
    let closed = false;
    let lastSeq = 0;
    const owned = new Set();

    const inputHandle = {
      scope,
      panelInstance,
      onRuntimeRestarted(msg) {
        if (closed) return;
        try { session.sendText(msg); } catch {}
        cleanup();
      },
      revoke(reason) {
        if (closed) return;
        try { session.sendText({ type: 'scopeRevoked', scope, reason }); } catch {}
        cleanup();
      },
      close() {
        cleanup();
      },
    };
    if (body.bindingRef) {
      const binding = panelBindings.get(body.bindingRef);
      if (!binding || binding.input || binding.scope !== scope || binding.panelInstance !== panelInstance
          || binding.generation !== context.generation || binding.runtimeInstance !== initialRuntimeInstance
          || (body.targetId && canonicalizeTargetKey(body.targetId) !== binding.targetKey)) {
        throw Object.assign(new Error('Input binding is stale or belongs to another panel.'), { code: 'stale_binding_ref' });
      }
      binding.input = inputHandle;
      owned.add(binding.bindingRef);
    }
    const unregisterScope = registerScopeHandle(scope, inputHandle);
    activeInputStreams.add(inputHandle);

    const cleanup = () => {
      if (closed) return;
      closed = true;
      session.signal?.removeEventListener?.('abort', cleanup);
      activeInputStreams.delete(inputHandle);
      unregisterScope();
      for (const ref of owned) retirePanelBinding(ref);
      owned.clear();
    };
    session.signal?.addEventListener?.('abort', cleanup, { once: true });

    function ack(msg, result) {
      if (closed || session.signal?.aborted) return;
      session.sendText({ type: 'inputAck', seq: msg.seq, bindingRef: msg.bindingRef, gestureId: msg.gestureId ?? null,
        ok: result.ok, control: result.control ?? null, executed: result.executed ?? 0,
        delivery: result.deliveryStatus || (result.ok ? 'accepted' : 'not_dispatched'),
        cleanupConfirmed: result.cleanupConfirmed !== false, cleanup_unconfirmed: result.cleanup_unconfirmed ?? null,
        ...(result.staleCleanup ? { staleCleanup: true } : {}),
        ...(!result.ok ? { error: { code: result.code, message: result.message } } : {}) });
    }

    const processInputMessage = async (msg, activeBinding) => {
      if (closed || session.signal?.aborted) return;
      const payloadObj = msg.payload || {};
      const actionKind = msg.kind;
      const phase = msg.phase;
      checkBinding(activeBinding);
      const cleanPayload = payloadObj;
      const mergedAction = {
        kind: actionKind,
        targetId: activeBinding.targetKey,
        subscriptionId: activeBinding.subscriptionId,
        inputEnvelope: {
          ...(cleanPayload.inputEnvelope && typeof cleanPayload.inputEnvelope === 'object' ? cleanPayload.inputEnvelope : {}),
          kind: actionKind, gestureId: msg.gestureId,
          targetId: activeBinding.targetKey,
          targetKey: activeBinding.targetKey,
          subscriptionId: activeBinding.subscriptionId,
          geometryRev: cleanPayload.inputEnvelope?.geometryRev ?? activeBinding.geometryRev,
          gesturePhase: phase || cleanPayload.inputEnvelope?.gesturePhase,
        },
      };

      const res = await performPanelHumanAction(mergedAction, { ...context,
        callId: `${context.callId || activeBinding.bindingRef}:${msg.seq}`, signal: activeBinding.controller.signal }, {
        fromHumanPanel: true, boundBinding: activeBinding,
      });
      ack(msg, res);
    };

    return {
      result: {
        protocol: 'dive.input.v1',
        scope,
        panelInstance,
        runtimeInstance: initialRuntimeInstance,
      },
      onText(rawText) {
        if (closed || session.signal?.aborted) return;
        let msg;
        try { msg = typeof rawText === 'string' ? JSON.parse(rawText) : rawText; } catch { return; }
        if (msg?.type === 'close') return cleanup();
        if (msg?.type !== 'humanAction') return;
        if (!Number.isSafeInteger(msg.seq) || msg.seq <= lastSeq) {
          return ack(msg, { ok: false, code: 'out_of_order_seq', message: 'Expected an increasing input sequence.' });
        }
        lastSeq = msg.seq;
        const binding = panelBindings.get(msg.bindingRef);
        if (!binding || (body.bindingRef && msg.bindingRef !== body.bindingRef)
            || binding.scope !== scope || binding.panelInstance !== panelInstance
            || binding.generation !== context.generation || (binding.input && binding.input !== inputHandle)
            || binding.runtimeInstance !== initialRuntimeInstance) {
          return ack(msg, { ok: false, code: 'stale_binding_ref', message: 'Binding retired or unavailable.',
            staleCleanup: msg.phase === 'end' || msg.phase === 'cancel' });
        }
        binding.input = inputHandle;
        owned.add(msg.bindingRef);
        binding.queue = binding.queue.then(() => processInputMessage(msg, binding)).catch(error => {
          ack(msg, { ok: false, code: error.code || 'action_failed', message: redactRuntimeMessage(error.message),
            deliveryStatus: isUnknownDeliveryError(error) ? 'unknown' : 'not_dispatched', cleanupConfirmed: false });
        });
      },
      onClose() {
        cleanup();
      },
    };
  }

  async function openPanelStream(stream, args = {}, session, context = {}) {
    const scope = resolveCallScope(context);
    const controller = new AbortController();
    const signal = session.signal ? AbortSignal.any([controller.signal, session.signal]) : controller.signal;
    const off = registerScopeHandle(scope, { revoke: () => controller.abort() });
    try {
      signal.throwIfAborted();
      const opened = await openStream(stream, args, {
        signal, sendBinary: bytes => session.sendBinary(bytes),
        sendText: message => session.sendText(jsonSafeClone(message)),
        bufferedAmount: typeof session.bufferedAmount === 'function' ? session.bufferedAmount.bind(session) : () => session.bufferedAmount ?? 0, waitDrain: session.waitDrain?.bind(session),
      }, context);
      signal.throwIfAborted();
      opened.result = jsonSafeClone(opened.result);
      return opened;
    } finally { off(); }
  }

  async function openStream(stream, args, session, context) {
    const body = args && typeof args === 'object' ? args : {};
    if (stream === 'catalog') {
      return openCatalogPanelStream(body, session, context);
    }
    if (stream === 'input') {
      if (context.origin !== 'panel' || !context.panelInstanceId) throw new Error('Mounted panel required for input');
      return openInputPanelStream(body, session, context);
    }
    if (stream !== 'screen') {
      throw new Error(`Unsupported Dive panel stream: ${String(stream)}`);
    }
    const rtState = await ensureDeviceRuntimeOnline({
      signal: session.signal,
      context,
      allowAutoStart: body.noSpawn !== true,
    });
    if (rtState.active && typeof deviceRuntimeAdapter.subscribeScreen === 'function' && deviceRuntimeAdapter.supportsScreenStream?.()) {
      const scope = resolveCallScope(context);
      const panelInstance = resolvePanelInstanceId(context);
      const snap = await deviceRuntimeAdapter.snapshot({ scope, signal: session.signal });
      recordRustSnapshot(snap, { scope: resolveCallScope(context) });
    session.signal.throwIfAborted();

      if (typeof body.targetId === 'string' && body.targetId.trim()) {
        const requestedCanonical = canonicalizeTargetKey(body.targetId);
        const confirmedCanonical = canonicalizeTargetKey(snap.selected || getSelectedTargetForScope(context) || '');
        if (confirmedCanonical && requestedCanonical !== confirmedCanonical) {
          const err = new Error(`Target "${requestedCanonical}" does not match confirmed scope selection "${confirmedCanonical}".`);
          err.code = 'stale_target_selection';
          err.requestedTargetId = requestedCanonical;
          err.confirmedTargetId = confirmedCanonical;
          throw err;
        }
      }

      session.signal.throwIfAborted();
      const currentRecord = findSnapshotTargetRecord(snap, body.targetId || snap.selected || getSelectedTargetForScope(context) || null);
      if (!currentRecord) {
        const err = new Error(body.targetId
          ? `Target "${body.targetId}" was not found in the active Rust cua-devices catalog.`
          : 'No targets are available in the active Rust cua-devices catalog.');
        err.code = 'target_not_found';
        throw err;
      }

      const baseOffer = encodeScreenOfferToRust({
        offers: body.offers,
        maxEdge: body.maxEdge ?? body.maxWidth ?? null,
        fps: body.fps ?? null,
        bitrate: body.bitrate,
        maxBufferedFrames: body.maxBufferedFrames,
        maxBufferedBytes: body.maxBufferedBytes,
      });
      const maxBufferedBytes = body.maxBufferedBytes !== undefined && Number.isFinite(Number(body.maxBufferedBytes))
        ? Math.max(0, Math.round(Number(body.maxBufferedBytes)))
        : Math.round(1.5 * 1024 * 1024);

      let closed = false;
      let paused = false;
      let subGeneration = 0;
      let activeSubAbort = null;
      let activeRustStream = null;
      const currentTargetKey = currentRecord.key;
      let currentEpoch = 0;
      let currentBindingRef = null;
      const currentRuntimeInstance = snap.runtime_instance;
      let offer = baseOffer;

      // clientReady gate: only delays binary media frames when caller sets awaitClientReady=true,
      // NEVER delays the Ready open response itself (§5.3).
      let clientReady = body.awaitClientReady !== true;
      let resolveClientReady = null;
      const clientReadyPromise = clientReady
        ? Promise.resolve()
        : new Promise((resolve) => { resolveClientReady = resolve; });
      const markClientReady = () => {
        if (clientReady) return;
        clientReady = true;
        if (resolveClientReady) {
          const fn = resolveClientReady;
          resolveClientReady = null;
          fn();
        }
      };


      const teardownActiveSub = (retainedBinding = null) => {
        subGeneration += 1;
        if (!retainedBinding) {
          retirePanelBinding(currentBindingRef);
          currentBindingRef = null;
        }
        const gesture = retainedBinding && panelActiveGestures.get(JSON.stringify([retainedBinding.sessionKey, currentTargetKey]));
        // Rust ties a DOWN to its original SubscribeScreen socket. Its EOF releases the
        // gesture, so drain no further frames from it but defer that one close until UP.
        if (gesture?.usedNativePreempt && !gesture.pinnedScreen) {
          gesture.pinnedScreen = activeRustStream;
        } else {
          activeSubAbort?.abort();
          activeRustStream?.close();
        }
        activeSubAbort = null;
        activeRustStream = null;
      };

      const waitForDownstreamReady = async (expectedGen) => {
        if (closed || session.signal?.aborted || (expectedGen !== undefined && expectedGen !== subGeneration)) return;
        if (maxBufferedBytes <= 0 || typeof session.bufferedAmount !== 'function') return;
        while (!closed && !session.signal?.aborted && (expectedGen === undefined || expectedGen === subGeneration)
          && session.bufferedAmount() > maxBufferedBytes) {
          if (typeof session.waitDrain === 'function') {
            await session.waitDrain(session.signal);
          } else {
            await sleepMs(8, session.signal).catch(() => {});
          }
        }
      };

      const dispatchTranslatedFrame = async (translated, expectedGen) => {
        if (closed || !translated || (expectedGen !== undefined && expectedGen !== subGeneration)) return;
        if (translated.kind === 'binary') {
          if (!clientReady) {
            await clientReadyPromise;
            if (closed || session.signal?.aborted || (expectedGen !== undefined && expectedGen !== subGeneration)) return;
          }
          await waitForDownstreamReady(expectedGen);
          if (closed || session.signal?.aborted || (expectedGen !== undefined && expectedGen !== subGeneration)) return;
          const sendRes = session.sendBinary(translated.bytes);
          if (sendRes && typeof sendRes.then === 'function') {
            await sendRes;
          }
          if (closed || session.signal?.aborted || (expectedGen !== undefined && expectedGen !== subGeneration)) return;
          await waitForDownstreamReady(expectedGen);
          return;
        }
        if (translated.kind === 'control' && translated.message) {
          if (translated.message.type === 'ready' && translated.message.epoch !== undefined) {
            currentEpoch = Number(translated.message.epoch) >>> 0;
          } else if (translated.message.type === 'meta' && currentBindingRef && translated.message.geometryRev !== undefined) {
            const b = panelBindings.get(currentBindingRef);
            if (b) b.geometryRev = Number(translated.message.geometryRev) >>> 0;
          }
          const sendRes = session.sendText(translated.message);
          if (sendRes && typeof sendRes.then === 'function') {
            await sendRes;
          }
        }
      };

      const pumpStreamLoop = async (rustStream, myGen, { readySeen = false } = {}) => {
        let sawReady = Boolean(readySeen);
        let sawTerminal = false;
        try {
          while (!closed && myGen === subGeneration && !session.signal?.aborted) {
            await waitForDownstreamReady(myGen);
            if (closed || myGen !== subGeneration || session.signal?.aborted) break;
            const next = await rustStream.next();
            if (next.done) {
              if (!closed && !paused && myGen === subGeneration && !session.signal?.aborted && !sawTerminal) {
                if (sawReady) {
                  session.sendText({
                    type: 'lost',
                    targetId: currentTargetKey,
                    targetKey: currentTargetKey,
                    bindingRef: currentBindingRef,
                    runtimeInstance: currentRuntimeInstance,
                    epoch: currentEpoch,
                    reason: 'stream_eof',
                    lastSeq: 0,
                  });
                } else {
                  session.sendText({
                    type: 'streamError',
                    ok: false,
                    targetId: currentTargetKey,
                    epoch: currentEpoch,
                    code: 'stream_closed_before_ready',
                    message: 'Screen stream closed before emitting Ready frame.',
                  });
                }
              }
              break;
            }
            if (closed || myGen !== subGeneration) break;
            if (next.value?.kind === 'control') {
              const msgType = next.value.message?.type;
              if (msgType === 'ready') sawReady = true;
              if (msgType === 'lost' || msgType === 'closed') {
                sawTerminal = true;
                if (currentBindingRef) {
                  retirePanelBinding(currentBindingRef);
                  currentBindingRef = null;
                }
              }
            }
            await dispatchTranslatedFrame(next.value, myGen);
          }
        } catch (err) {
          if (!closed && myGen === subGeneration && !session.signal?.aborted && !err?.aborted) {
            session.sendText({
              type: 'streamError',
              ok: false,
              targetId: currentTargetKey,
              epoch: currentEpoch,
              code: err?.code || 'screen_stream_error',
              message: redactRuntimeMessage(err?.message || String(err)),
            });
          }
        } finally {
          if (myGen === subGeneration && activeRustStream === rustStream) teardownActiveSub();
        }
      };

      const registerBindingForReady = (readyMsg, targetRecord, sessionKey, retained) => {
        session.signal.throwIfAborted();
        if (readyMsg.targetKey && readyMsg.targetKey !== currentTargetKey) throw new Error('Ready target changed');
        if (readyMsg.runtimeInstance && readyMsg.runtimeInstance !== currentRuntimeInstance) throw new Error('Ready instance changed');
        const selection = getSelectedTargetForScope(context);
        if (selection && canonicalizeTargetKey(selection) !== currentTargetKey) throw new Error('Selection changed during open');
        const connGen = readyMsg.generation ?? readyMsg.connectionGeneration ?? targetRecord.connection?.generation ?? 0;
        if (retained) {
          checkBinding(retained);
          if (compareProtocolU64(retained.connectionGeneration, connGen) !== 0) throw new Error('Ready connection changed');
        }
        const binding = retained || {
          controller: new AbortController(), queue: Promise.resolve(), generation: context.generation,
          bindingRef: `bind_${randomUUID()}`, scope, panelInstance, sessionKey,
          ownerId: `dive-preview:${sessionKey}`, runtimeInstance: currentRuntimeInstance,
          targetKey: currentTargetKey, connectionGeneration: encodeJsonSafeInt(connGen),
          createdAtMs: Date.now(), active: true,
        };
        binding.subscriptionId = readyMsg.subscriptionId;
        binding.geometryRev = Number(readyMsg.geometryRev ?? readyMsg.geometry?.rev ?? targetRecord.geometry?.rev ?? 0) >>> 0;
        binding.streamEpoch = currentEpoch;
        currentBindingRef = binding.bindingRef;
        if (!retained) panelBindings.set(currentBindingRef, binding);
        return {
          bindingRef: currentBindingRef,
          runtimeInstance: currentRuntimeInstance,
          connectionGeneration: binding.connectionGeneration,
          connectionGenerationStr: encodeDecimalIntString(connGen),
        };
      };

      const openRustSubscription = async (targetRecord, retained = null) => {
        teardownActiveSub(retained);
        const streamSessionId = retained?.sessionKey ?? `${panelInstance}:${randomUUID()}`;
        if (closed || session.signal.aborted) return null;
        const myGen = subGeneration;
        const subAbort = new AbortController();
        activeSubAbort = subAbort;
        const binding = buildBindingFromTargetRecord(targetRecord, currentRuntimeInstance);
        const rustStream = deviceRuntimeAdapter.subscribeScreen({
          binding,
          offer,
          sessionId: streamSessionId,
          includeHostToken: true,
          signal: subAbort.signal,
        });
        activeRustStream = rustStream;

        let readyMsg = null;
        while (!readyMsg) {
          const next = await rustStream.next().catch(error => {
            if (myGen === subGeneration) throw error;
          });
          if (closed || myGen !== subGeneration) {
            try { rustStream.close?.(); } catch {}
            return null;
          }
          if (next.done) {
            const err = new Error('Screen stream closed before emitting a Ready control frame.');
            err.code = 'stream_closed_before_ready';
            throw err;
          }
          if (next.value?.kind === 'control') {
            const msgType = next.value.message?.type;
            if (msgType === 'ready') {
              readyMsg = next.value.message;
              currentEpoch = Number(readyMsg.epoch || 0) >>> 0;
              break;
            }
            if (msgType === 'lost' || msgType === 'closed') {
              const err = new Error(`Screen stream terminated before Ready (${next.value.message?.reason || msgType}).`);
              err.code = msgType === 'lost' ? 'stream_lost_before_ready' : 'stream_closed_before_ready';
              throw err;
            }
          }
          throw Object.assign(new Error('Expected Ready as the first screen frame.'), { code: 'stream_missing_ready' });
        }
        const boundMeta = registerBindingForReady(readyMsg, targetRecord, streamSessionId, retained);
        readyMsg = { ...readyMsg, ...boundMeta };
        void pumpStreamLoop(rustStream, myGen, { readySeen: true });
        return readyMsg;
      };

      const cleanup = () => {
        if (closed) return;
        closed = true;
        markClientReady();
        session.signal?.removeEventListener?.('abort', cleanup);
        teardownActiveSub();
        liveStreamSubscribers.delete(subscriber);
        unregisterScope();
      };

      const subscriber = {
        scope,
        sendMeta(meta) {
          if (closed) return;
          session.sendText(meta);
        },
        nudgeFrame() {},
        revoke(reason) {
          if (closed) return;
          try { session.sendText({ type: 'scopeRevoked', scope, reason }); } catch {}
          cleanup();
        },
        close: cleanup,
      };
      const unregisterScope = registerScopeHandle(scope, subscriber);
      liveStreamSubscribers.add(subscriber);
      session.signal?.addEventListener?.('abort', cleanup, { once: true });

      let initialReadyMsg;
      try {
        initialReadyMsg = await openRustSubscription(currentRecord);
      } catch (err) {
        cleanup();
        throw err;
      }

      session.signal.throwIfAborted();
      if (!initialReadyMsg) throw new Error('Stream retired during open');
      const geom = initialReadyMsg.geometry || (currentRecord.geometry
        ? {
            rev: Number(currentRecord.geometry.rev || 0) >>> 0,
            source_px: currentRecord.geometry.source_px,
            sourceWidth: currentRecord.geometry.source_px?.[0] ?? 0,
            sourceHeight: currentRecord.geometry.source_px?.[1] ?? 0,
            contentRect: currentRecord.geometry.content_rect || {
              x: 0,
              y: 0,
              width: currentRecord.geometry.source_px?.[0] ?? 0,
              height: currentRecord.geometry.source_px?.[1] ?? 0,
            },
            rotation: Number(currentRecord.geometry.rotation || 0),
            dpi: Number(currentRecord.geometry.dpi || 1),
          }
        : null);
      const ctrl = initialReadyMsg.control || currentRecord.control;

      async function resubscribe() {
        if (closed || paused) return;
        const gen = subGeneration;
        try {
          const fresh = await deviceRuntimeAdapter.snapshot({ scope, signal: session.signal }).catch(error => {
            if (gen === subGeneration) throw error;
          });
          if (closed || paused || gen !== subGeneration) return;
          if (fresh.runtime_instance !== currentRuntimeInstance || (fresh.selected && fresh.selected !== currentTargetKey)) {
            throw new Error('Screen binding changed.');
          }
          const record = findSnapshotTargetRecord(fresh, currentTargetKey);
          if (!record) throw new Error('Screen target disappeared.');
          const previous = panelBindings.get(currentBindingRef);
          if (currentBindingRef && !previous) throw new Error('Screen binding retired.');
          const retained = previous && compareProtocolU64(previous.connectionGeneration, record.connection?.generation) === 0
            ? previous : null;
          const refresh = async () => {
            if (closed || paused || gen !== subGeneration) return;
            if (retained) checkBinding(retained);
            const ready = await openRustSubscription(record, retained);
            if (ready && !closed && !paused) session.sendText(ready);
          };
          // Serialize the socket handoff with DOWN/UP so Rust never releases an in-flight gesture.
          if (retained) retained.queue = retained.queue.then(refresh).catch(loseScreen);
          else await refresh();
        } catch (error) {
          if (!closed && !paused) loseScreen(error);
        }
      }

      function loseScreen(error) {
        if (!closed) session.sendText({ type: 'lost', reason: redactRuntimeMessage(error.message) });
        cleanup();
      }

      return {
        result: {
          protocol: 'dive.screen.v2',
          headerFormat: 'dive.screen.v2',
          supportsInPlaceBind: false,
          bindingRef: initialReadyMsg.bindingRef,
          runtimeInstance: initialReadyMsg.runtimeInstance || snap.runtime_instance || null,
          runtime_instance: initialReadyMsg.runtimeInstance || snap.runtime_instance || null,
          connectionGeneration: initialReadyMsg.connectionGeneration ?? encodeJsonSafeInt(currentRecord.connection?.generation ?? 0),
          connectionGenerationStr: initialReadyMsg.connectionGenerationStr ?? encodeDecimalIntString(currentRecord.connection?.generation ?? 0),
          connection_generation: initialReadyMsg.connectionGeneration ?? encodeJsonSafeInt(currentRecord.connection?.generation ?? 0),
          subscriptionId: initialReadyMsg.subscriptionId,
          targetId: initialReadyMsg.targetKey || currentTargetKey,
          targetKey: initialReadyMsg.targetKey || currentTargetKey,
          epoch: initialReadyMsg.epoch,
          geometryRev: initialReadyMsg.geometryRev ?? (geom?.rev ?? 0),
          actualCodec: initialReadyMsg.actualCodec,
          geometry: geom,
          control: ctrl,
          width: geom?.sourceWidth || 0,
          height: geom?.sourceHeight || 0,
          scaleFactor: geom?.dpi || 1,
          takeoverActive: Boolean(ctrl?.holder === 'human' || ctrl?.kind === 'agent_pause'),
          controlledBy: ctrl?.holder === 'human' ? 'human' : 'agent',
        },
        onText(rawText) {
          try {
            const msg = typeof rawText === 'string' ? JSON.parse(rawText) : rawText;
            if (msg?.type === 'clientReady') {
              markClientReady();
            } else if (msg?.type === 'bind' || msg?.type === 'selectTarget') {
              if (!closed) {
                session.sendText({
                  type: 'streamError',
                  ok: false,
                  targetId: msg.target || msg.targetId || currentTargetKey,
                  code: 'in_place_bind_disabled',
                  message: 'In-place bind is disabled; commit target selection via select RPC and open a fresh screen stream.',
                });
              }
            } else if (msg?.type === 'pause' || msg?.type === 'setPaused') {
              paused = Boolean(msg.paused);
              if (paused) teardownActiveSub();
              else void resubscribe();
            } else if (msg?.type === 'requestKeyframe' || msg?.type === 'nudgeFrame') {
              void resubscribe();
            } else if (msg?.type === 'clientStats' && currentBindingRef && msg.bindingRef === currentBindingRef) {
              const fps = offer.fps || msg.fps;
              if (!(fps > 0)) return;
              const slow = msg.dropped > 0 || msg.queueDepth > 1 || msg.presentMs > 1000 / fps;
              const next = { ...offer };
              if (slow && offer.fps === baseOffer.fps) next.fps = Math.max(1, Math.floor(fps / 2));
              else if (slow && msg.visibleEdge > 0) {
                const edge = offer.max_edge || Math.max(...currentRecord.geometry.source_px);
                next.max_edge = Math.min(edge, Math.ceil(msg.visibleEdge));
              } else if (!slow && offer.max_edge !== baseOffer.max_edge) next.max_edge = baseOffer.max_edge;
              else if (!slow) next.fps = baseOffer.fps;
              if (next.fps !== offer.fps || next.max_edge !== offer.max_edge) {
                offer = next;
                void resubscribe();
              }
            } else if (msg?.type === 'close') cleanup();
          } catch {}
        },
        onClose() {
          cleanup();
        },
      };
    }

    let currentTargetId = body.targetId || getSelectedTargetForScope(context) || selectedTargetId || 'local:primary';
    const maxWidth = body.maxWidth !== undefined && body.maxWidth !== null && Number.isFinite(Number(body.maxWidth))
      ? Math.max(0, Math.round(Number(body.maxWidth)))
      : undefined;
    const maxHeight = body.maxHeight !== undefined && body.maxHeight !== null && Number.isFinite(Number(body.maxHeight))
      ? Math.max(0, Math.round(Number(body.maxHeight)))
      : undefined;
    const reqFps = body.fps !== undefined && body.fps !== null && Number.isFinite(Number(body.fps))
      ? Number(body.fps)
      : 30;
    const intervalMs = reqFps > 0 ? Math.max(1, Math.round(1000 / reqFps)) : 0;
    const maxBufferedBytes = body.maxBufferedBytes !== undefined && Number.isFinite(Number(body.maxBufferedBytes))
      ? Math.max(0, Math.round(Number(body.maxBufferedBytes)))
      : Math.round(1.5 * 1024 * 1024);

    const { target } = await resolveActiveTarget(currentTargetId, {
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
      if (maxBufferedBytes > 0 && typeof session.bufferedAmount === 'function' && session.bufferedAmount() > maxBufferedBytes) {
        scheduleNextFrame(intervalMs * 2);
        return;
      }
      inFlight = true;
      const captureStartedAtMs = Date.now();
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
          ...(maxWidth !== undefined ? { maxWidth } : {}),
          ...(maxHeight !== undefined ? { maxHeight } : {}),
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
      } catch (captureErr) {
        if (!captureAbort.signal.aborted && !session.signal?.aborted) {
          fastSummaryCache.at = 0;
          if (!closed && frameTargetId === currentTargetId && targetEpoch === epochAtStart) {
            session.sendText({
              type: 'streamError',
              ok: false,
              targetId: frameTargetId,
              epoch: epochAtStart,
              code: captureErr?.code || 'capture_failed',
              message: captureErr?.message || String(captureErr),
            });
          }
        }
      } finally {
        if (activeCaptureAbort === captureAbort) {
          activeCaptureAbort = null;
        }
        if (targetEpoch === epochAtStart && selectionRevision === selectionRevisionAtStart) {
          inFlight = false;
          if (!closed && !paused && !session.signal?.aborted) {
            const hasPendingNudge = pendingNudgeSeq > satisfiedNudgeSeq;
            const elapsedMs = Date.now() - captureStartedAtMs;
            const remainingIntervalMs = Math.max(0, intervalMs - elapsedMs);
            const nextDelay = captureSucceeded && hasPendingNudge ? Math.min(16, remainingIntervalMs) : remainingIntervalMs;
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

    function commitStreamTarget(nextId, requestedEpoch, resolvedTarget = null) {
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
      if (!closed) {
        const dims = resolvedTarget?.dimensions;
        session.sendText({
          type: 'bound',
          targetId: nextId,
          targetKey: nextId,
          epoch: nextEpoch,
          ...(dims?.width && dims?.height
            ? {
                geometry: {
                  rev: 1,
                  source_px: [dims.width, dims.height],
                  sourceWidth: dims.width,
                  sourceHeight: dims.height,
                  contentRect: { x: 0, y: 0, width: dims.width, height: dims.height },
                  rotation: 0,
                },
              }
            : {}),
          control: resolvedTarget.control ?? null,
        });
      }
      if (!closed && !paused) {
        scheduleNextFrame(0);
      }
    }

    session.signal?.addEventListener?.('abort', cleanup, { once: true });

    scheduleNextFrame(0);

    return {
      result: {
        protocol: 'kiki-dive-png-stream-v1',
        ...(useEpochHeader ? { headerFormat: 'epoch-u32-v2' } : {}),
        targetId: currentTargetId,
        epoch: targetEpoch,
        width: target.dimensions.width,
        height: target.dimensions.height,
        scaleFactor: target.dimensions.scaleFactor || 1,
        control: target.control ?? null,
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
              commitStreamTarget(nextId, requestedEpoch, cachedTarget);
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
                commitStreamTarget(nextTarget.id, requestedEpoch, nextTarget);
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
          } else if (msg?.type === 'nudgeFrame' || msg?.type === 'requestKeyframe') {
            forceFrame = true;
            subscriber.nudgeFrame(currentTargetId);
          }
        } catch {}
      },
      onClose() {
        cleanup();
      },
    };
  }

  let serviceDisposePromise = null;
  let activationSignal = null;
  let activeGeneration = null;
  function onActivationAbort() {
    void dispose().catch((error) => console.error('Dive service cleanup failed', error));
  }

  async function activate(appContext = {}) {
    if (serviceDisposePromise) await serviceDisposePromise;
    serviceDisposePromise = null;
    activationSignal?.removeEventListener('abort', onActivationAbort);
    if (activeGeneration !== deviceRuntimeAdapter?.bindingGeneration) {
      for (const key of panelActiveGestures.keys()) forgetPanelGesture(key);
      rustLastFrameRefs.clear();
      rustSnapshotCacheByScope.clear();
      activeGeneration = deviceRuntimeAdapter?.bindingGeneration;
    }
    if (appContext.dataDir) activeDataDir = appContext.dataDir;
    if (appContext.kikiHome) {
      activeKikiHome = appContext.kikiHome;
    } else if (appContext.userHome) {
      activeKikiHome = path.join(appContext.userHome, '.kiki');
    }
    if (typeof appContext.bundledRuntimeDir === 'string') {
      activeBundledRuntimeDir = appContext.bundledRuntimeDir;
    }
    serviceDisposed = false;
    unsubscribeRuntimeInstanceChange ??= deviceRuntimeAdapter?.onRuntimeInstanceChange?.(handleRuntimeInstanceChanged);
    if (appContext.settings) {
      rawActiveSettings = appContext.settings;
      activeSettings = normalizeDiveSettings(appContext.settings);
      syncOperatorMcpPoolConfig(activeSettings);
    }
    // Cold activate (§6.3.1): read only tiny local selection metadata; defer native driver/daemon
    // initialization until the first device tool call or preview panel open.
    await ensureSelectionLoaded({ kikiHome: activeKikiHome || undefined });
    activationSignal = appContext.signal;
    activationSignal?.addEventListener('abort', onActivationAbort, { once: true });
    if (activationSignal?.aborted) return dispose();
    return { ok: true };
  }

  function dispose() {
    if (serviceDisposePromise) {
      return serviceDisposePromise;
    }
    serviceDisposed = true;
    for (const scope of activeScopeHandles.keys()) revokeScope(scope);
    for (const scope of sharedScopeWatches.keys()) closeSharedScopeWatch(scope);
    serviceDisposePromise = (async () => {
      activationSignal?.removeEventListener('abort', onActivationAbort);
      activationSignal = null;
      if (typeof unsubscribeRuntimeInstanceChange === 'function') {
        try { unsubscribeRuntimeInstanceChange(); } catch {}
        unsubscribeRuntimeInstanceChange = null;
      }
      const cleanupErrors = [];
      await Promise.all(Array.from(activeManagedDaemonLeases.values(), lease => lease.detachAndWait()));
      activeManagedDaemonLeases.clear();
      daemonManagedBrowserOwnerState = 'unknown';
      daemonAuthoritativeDeviceInstance = null;
      daemonNegotiatedRuntimeInstance = null;
      for (const child of activeOperatorFollowChildren.keys()) {
        // Gently close follow observer CLI processes only; never tree-kill a shared daemon.
        try { child.kill(); } catch {}
      }
      activeOperatorFollowChildren.clear();
      if (ownsOperatorMcpPool) {
        try {
          await operatorMcpPool.dispose();
        } catch (err) {
          cleanupErrors.push(err);
        }
      }
      for (const sub of Array.from(activeCatalogStreams)) {
        try { sub.close?.(); } catch {}
      }
      activeCatalogStreams.clear();
      for (const sub of Array.from(activeInputStreams)) {
        try { sub.close?.(); } catch {}
      }
      activeInputStreams.clear();
      for (const sub of Array.from(liveStreamSubscribers)) {
        try { sub.sendMeta?.({ type: 'closing' }); } catch {}
        try { sub.close?.(); } catch {}
      }
      liveStreamSubscribers.clear();
      panelBindings.clear();
      scopeSelectionState.clear();
      activeScopeHandles.clear();
      rustLastFrameRefs.clear();
      selectedTargetByScope.clear();
      scopedLastObservations.clear();
      rustSnapshotCacheByScope.clear();
      for (const key of panelActiveGestures.keys()) forgetPanelGesture(key);
      if (typeof deviceRuntimeAdapter?.dispose === 'function') {
        try {
          await deviceRuntimeAdapter.dispose();
        } catch (err) {
          cleanupErrors.push(err);
        }
      }
      try {
        await disposeAutoFallbackDriver();
      } catch (err) {
        cleanupErrors.push(err);
      }
      if (driver) {
        const d = driver;
        driver = null;
        activeDriverSelection = null;
        activeDriverKind = null;
        try {
          await d.dispose();
        } catch (err) {
          cleanupErrors.push(err);
        }
      }
      if (cleanupErrors.length > 0) {
        throw cleanupErrors[0];
      }
    })();
    return serviceDisposePromise;
  }

  function formatOperatorRequestErrorResult(requestError) {
    const payload = {
      ok: false,
      error: (typeof requestError?.error === 'string' && requestError.error.trim()) ? requestError.error.trim() : 'operator_error',
      detail: (typeof requestError?.detail === 'string' && requestError.detail.trim())
        ? requestError.detail.trim()
        : 'Operator request failed.',
      ...(typeof requestError?.admitted === 'boolean' ? { admitted: requestError.admitted } : {}),
      ...(requestError?.task_id ? { task_id: requestError.task_id } : {}),
      ...(requestError?.submission_id ? { submission_id: requestError.submission_id } : {}),
    };
    return {
      isError: true,
      output: stringifyResult(payload, null, 2),
    };
  }

  async function runOperatorTargetPreChecks(scope, { settings, context, signal }) {
    const isReadOnlyObserve = scope?.isObserveOnly === true
      && !scope.writesLocal
      && !(Array.isArray(scope.remoteTargets) && scope.remoteTargets.some((r) => r?.writes))
      && !(scope.writeResourceKeys instanceof Set && scope.writeResourceKeys.size > 0);
    const rtState = await resolveActiveDeviceRuntime({ signal });
    if (rtState.active) {
      const callScope = resolveCallScope(context);
      const snap = await deviceRuntimeAdapter.snapshot({ scope: callScope, signal });
      recordRustSnapshot(snap, { scope: callScope });
      // D-05: Emergency Stop blocks write contracts, NEVER read-only mode="observe".
      if (isReadOnlyObserve) {
        return null;
      }
      if (snap?.emergency_latched) {
        return formatOperatorRequestErrorResult({
          error: 'emergency_stop_latched',
          detail: 'Operator task blocked: Emergency Stop is latched in the active Rust cua-devices runtime.',
        });
      }
      if (scope.touchesLocal && scope.writesLocal) {
        if (settings.operationMode === 'background_strict') {
          return formatOperatorRequestErrorResult({
            error: 'background_strict_denied',
            detail: 'Operator task denied: operationMode is background_strict, so local desktop writes are disabled.',
          });
        }
        const lockedLocal = (Array.isArray(snap?.records) ? snap.records : []).find(
          (r) => (r.kind === 'local_display' || r.kind === 'local_window' || String(r.key || '').startsWith('local:'))
            && ((r.control?.holder === 'human' && (r.control?.kind !== 'soft' || r.control?.policy?.last_actor_wins === false))
              || r.control?.kind === 'agent_pause'),
        );
        if (lockedLocal) {
          return formatOperatorRequestErrorResult({
            error: 'human_takeover_active',
            detail: lockedLocal.control?.cause
              ? `Operator task blocked: local target "${lockedLocal.key}" is locked under Human Takeover (${lockedLocal.control.cause}).`
              : `Operator task blocked: local target "${lockedLocal.key}" is locked under Human Takeover.`,
          });
        }
      }
      for (const remoteRef of scope.remoteTargets) {
        if (!remoteRef.targetId || remoteRef.targetId.toLowerCase() === 'auto' || !remoteRef.writes) continue;
        const rec = findSnapshotTargetRecord(snap, remoteRef.targetId);
        if (rec && ((rec.control?.holder === 'human' && (rec.control?.kind !== 'soft' || rec.control?.policy?.last_actor_wins === false))
          || rec.control?.kind === 'agent_pause')) {
          return formatOperatorRequestErrorResult({
            error: 'human_takeover_active',
            detail: rec.control?.cause
              ? `Operator task blocked: remote target "${rec.key}" is locked under Human Takeover (${rec.control.cause}).`
              : `Operator task blocked: remote target "${rec.key}" is locked under Human Takeover.`,
          });
        }
      }
      return null;
    }

    // The Operator CLI can cold-start the daemon; only its runtime can arbitrate the write.
    if (!isReadOnlyObserve && emergencyState.latched) {
      return formatOperatorRequestErrorResult({
        error: 'emergency_stop_latched',
        detail: 'Operator task blocked: Emergency Stop is latched.',
      });
    }
    if (scope.writesLocal && settings.operationMode === 'background_strict') {
      return formatOperatorRequestErrorResult({
        error: 'background_strict_denied',
        detail: 'Operator task denied: operationMode is background_strict, so local desktop writes are disabled.',
      });
    }
    return null;
  }

  function normalizeCliAndroidPhoneTarget(raw) {
    if (!raw || typeof raw !== 'object') return null;
    const rawId = typeof raw.id === 'string' ? raw.id.trim() : '';
    if (!rawId) return null;
    const isPhone = raw.kind === 'android_phone' || rawId.toLowerCase().startsWith('phone:');
    if (!isPhone || raw.online === false) return null;
    const id = canonicalizeTargetKey(rawId);
    const serial = typeof raw.serial === 'string' && raw.serial.trim()
      ? raw.serial.trim()
      : (id.toLowerCase().startsWith('phone:') ? id.slice('phone:'.length) : id);
    const rawControlledBy = typeof raw.controlled_by === 'string'
      ? raw.controlled_by
      : (typeof raw.controlledBy === 'string' ? raw.controlledBy : null);
    const controlledBy = rawControlledBy || (raw.takeover_active === true ? 'human' : null);
    const capabilities = Array.isArray(raw.capabilities) ? raw.capabilities : [];
    return {
      id,
      kind: 'android_phone',
      platform: 'android',
      providerId: typeof raw.provider === 'string' && raw.provider.trim() ? raw.provider.trim() : 'android-adb',
      label: typeof raw.label === 'string' && raw.label.trim() ? raw.label.trim() : id,
      serial,
      ...(typeof raw.model === 'string' && raw.model.trim() ? { model: raw.model.trim() } : {}),
      online: true,
      presence: 'online',
      ...(typeof raw.takeover_active === 'boolean' ? { takeoverActive: raw.takeover_active } : {}),
      ...(controlledBy ? { controlledBy } : {}),
      ...(raw.control && typeof raw.control === 'object' ? { control: raw.control } : {}),
      capabilities,
    };
  }

  function mergeUniqueTargets(baseTargets, extraTargets) {
    const out = [...baseTargets];
    const seen = new Set(out.map((t) => String(t?.id || '').toLowerCase()));
    for (const item of extraTargets) {
      const key = String(item?.id || '').toLowerCase();
      if (!key || seen.has(key)) continue;
      seen.add(key);
      out.push(item);
    }
    return out;
  }

  async function discoverCliAndroidPhoneTargets({ context = null, signal = null } = {}) {
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    const bridgeBin = activeDriverSelection?.binaryPath || settings.bridgeBinaryPath || '';
    let cliRes;
    try {
      cliRes = await queryDiveCliTargets({
        ipcEndpoint: resolveEffectiveIpcEndpoint(),
        binaryPath: settings.cliBinaryPath || '',
        bridgeBinaryPath: bridgeBin,
        env,
        hostPlatform: platform,
        ...(homeDir !== undefined ? { homeDir } : {}),
        ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
        timeoutMs: settings.cliTargetsTimeoutMs ?? 3_500,
        signal,
        ...(resolveCliSpawnProcess() ? { spawnProcess: resolveCliSpawnProcess() } : {}),
      });
    } catch (err) {
      if (signal?.aborted || err?.name === 'AbortError' || err?.code === 'ABORT_ERR') {
        throw makeDiscoveryAbortError(err, signal);
      }
      return {
        ok: false,
        targets: [],
        error: {
          stage: 'cli_targets_list',
          code: err?.code || 'cli_targets_failed',
          message: err?.message || String(err),
        },
      };
    }
    if (signal?.aborted || cliRes?.aborted || cliRes?.code === 'aborted') {
      throw makeDiscoveryAbortError(null, signal);
    }
    if (!cliRes?.ok || !Array.isArray(cliRes.targets)) {
      return {
        ok: false,
        targets: [],
        error: {
          stage: cliRes?.stage || 'cli_targets_list',
          code: cliRes?.code || 'cli_targets_unavailable',
          message: cliRes?.message || 'kikidive targets list returned unavailable',
          ...(cliRes?.exitCode !== undefined ? { exitCode: cliRes.exitCode } : {}),
          ...(cliRes?.stderr ? { stderr: cliRes.stderr } : {}),
        },
      };
    }
    const phones = [];
    for (const raw of cliRes.targets) {
      const norm = normalizeCliAndroidPhoneTarget(raw);
      if (norm) phones.push(norm);
    }
    return {
      ok: true,
      targets: phones,
      ...(Array.isArray(cliRes.discoveryWarnings) ? { discoveryWarnings: cliRes.discoveryWarnings } : {}),
    };
  }

  function isColdDaemonOfflineResult(res) {
    if (!res || res.ok) return false;
    if (res.aborted || res.timedOut) return false;
    if (res.preAdmissionFailure === false) return false;
    const code = res.requestError?.error;
    // Only auto-launch when the resident daemon is actually offline (`service_unavailable`).
    // `operator_unavailable` means a resident host is already online on the pipe without
    // Operator support and must surface the R1/R4 upgrade diagnostic rather than spawning
    // a competing daemon.
    return code === 'service_unavailable';
  }

  function operatorLaunch(context, settings, tracked) {
    const cli = daemonOptions(context, settings, context?.signal);
    cli.ipcEndpoint = tracked?.ipcEndpoint || cli.ipcEndpoint;
    cli.bridgeBinaryPath = activeDriverSelection?.binaryPath || cli.bridgeBinaryPath;
    cli.binaryPath ||= tracked?.binaryPath || resolveOperatorCliBinary(cli).path;
    return cli;
  }

  async function maybeAutoStartOperatorDaemon(operatorCli, configPath) {
    if (!deviceRuntimeAdapter?.isNativeTransport?.()) {
      return ensureDiveDaemonStarted({ ...operatorCli, configPath, singleFlightMap: daemonStartInFlight });
    }
    const device = await ensureDeviceRuntimeOnline({ signal: operatorCli.signal, forceProbe: true, operatorCli });
    return { ok: device.active && daemonManagedBrowserOwnerState === 'supported', message: device.reason };
  }

  async function executeOperatorContractRun({ contract, detach, taskId, configPath }, context = {}) {
    const signal = context?.signal || null;
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    const scope = analyzeOperatorContractTargets(contract, { schemaVersion: 1 });
    if (!scope.ok) {
      return formatOperatorRequestErrorResult({ error: scope.error, detail: scope.detail });
    }

    // Per-contract target pre-checks (never substituting global selectedTargetId).
    const preCheckErr = await runOperatorTargetPreChecks(scope, { settings, context, signal });
    if (preCheckErr) return preCheckErr;

    const cli = operatorLaunch(context, settings);
    let resolveAdmissionSettled = () => {};
    const admissionSettledPromise = new Promise((resolve) => {
      resolveAdmissionSettled = resolve;
    });
    let trackedEntry = null;
    let currentFollowChild = null;

    const dispatchV1Contract = () => runOperatorContract({
      contract,
      detach,
      taskId,
      configPath,
      ...cli,
      onTaskAdmitting: ({ taskId: admittedId, ipcEndpoint: usedEndpoint, binaryPath: usedBinaryPath }) => {
        rememberTaskProtocol(usedEndpoint, admittedId, 1);
        const mapKey = operatorTaskMapKey(usedEndpoint, admittedId);
        trackedEntry = {
          mapKey,
          taskId: admittedId,
          sessionId: '',
          protocolVersion: 1,
          hydratedFromDaemon: false,
          state: 'admitting',
          detached: Boolean(detach),
          mode: contract.mode,
          touchesLocal: scope.touchesLocal,
          writesLocal: scope.writesLocal,
          takeoverTouchKeys: new Set(scope.takeoverTouchKeys),
          writeResourceKeys: new Set(scope.writeResourceKeys),
          localTargetIds: new Set(scope.localTargetIds),
          remoteTargetIds: new Set(scope.remoteTargets.map((r) => r.targetId)),
          phoneTargetIds: new Set(scope.phoneTargets),
          ipcEndpoint: usedEndpoint,
          binaryPath: usedBinaryPath,
          admissionSettledPromise,
          preAdmissionFailed: false,
          followChild: null,
          lastReceipt: null,
          createdAtMs: Date.now(),
          updatedAtMs: Date.now(),
        };
        activeOperatorTasks.set(mapKey, trackedEntry);
      },
      onTaskView: (view) => {
        if (trackedEntry) {
          updateTrackedOperatorTaskFromView(trackedEntry, view);
        }
        resolveAdmissionSettled();
      },
      onFollowChild: (child) => {
        if (currentFollowChild) {
          activeOperatorFollowChildren.delete(currentFollowChild);
        }
        currentFollowChild = child || null;
        if (trackedEntry) {
          trackedEntry.followChild = currentFollowChild;
        }
        if (currentFollowChild) {
          activeOperatorFollowChildren.set(currentFollowChild, trackedEntry);
        }
      },
    });

    let runRes = await runManagedOperator(context, cli, dispatchV1Contract);
    if (runRes.isError) return runRes;
    if (isColdDaemonOfflineResult(runRes)) {
      if (trackedEntry) {
        deleteTrackedOperatorEntry(trackedEntry);
        trackedEntry = null;
      }
      const startRes = await maybeAutoStartOperatorDaemon(cli, configPath);
      if (startRes.ok) {
        runRes = await dispatchV1Contract();
      } else if (startRes.message) {
        runRes = {
          ...runRes,
          requestError: {
            ...runRes.requestError,
            detail: startRes.message,
          },
        };
      }
    }

    if (currentFollowChild) {
      activeOperatorFollowChildren.delete(currentFollowChild);
      if (trackedEntry && trackedEntry.followChild === currentFollowChild) {
        trackedEntry.followChild = null;
      }
      currentFollowChild = null;
    }

    if (trackedEntry) {
      if (runRes.preAdmissionFailure || runRes.requestError?.admitted === false) {
        trackedEntry.preAdmissionFailed = true;
        deleteTrackedOperatorEntry(trackedEntry);
      } else if (runRes.ok && runRes.kind === 'receipt') {
        trackedEntry.state = 'finished';
        trackedEntry.lastReceipt = runRes.payload;
        deleteTrackedOperatorEntry(trackedEntry);
      } else if (runRes.ok && runRes.kind === 'task_view') {
        updateTrackedOperatorTaskFromView(trackedEntry, runRes.payload);
      } else if (
        runRes.requestError?.error === 'unknown_task'
        || runRes.requestError?.error === 'task_finished'
      ) {
        deleteTrackedOperatorEntry(trackedEntry);
      } else {
        // No longer actively admitting or following; mark detached so subsequent collision checks can probe live status.
        trackedEntry.detached = true;
        if (trackedEntry.state === 'admitting') {
          trackedEntry.state = 'unknown';
        }
      }
      resolveAdmissionSettled();
    }

    if (!runRes.ok) {
      return formatOperatorRequestErrorResult(runRes.requestError);
    }

    return {
      output: stringifyResult(runRes.payload, null, 2),
    };
  }

  async function resolveSessionTargetScopeForV2Run(sessionId, { settings, cli, configPath = '' }) {
    if (!sessionId) return { scope: null };
    for (const entry of activeOperatorTasks.values()) {
      if (entry.sessionId === sessionId) {
        return { scope: buildScopeFromTrackedEntry(entry, { forceInteractiveWrites: true }) };
      }
    }
    const cached = knownSessionTargetScopes.get(sessionId);
    if (cached?.scope) {
      return { scope: cloneOperatorScope(cached.scope, { forceInteractiveWrites: true }) };
    }
    const cachedSess = operatorSessionsCache.sessions.find((s) => s?.session_id === sessionId);
    if (cachedSess) {
      const built = buildScopeFromTargetSummary(cachedSess.target_summary, { writeDefault: true });
      rememberSessionTargetScope(sessionId, built, cachedSess.target_summary);
      return { scope: built };
    }
    // Cold cache miss (e.g. plugin reloaded before sync): look up session target from daemon before dispatching.
    const probeRes = await runOperatorControlV2({
      control: { op: 'status', session_id: sessionId },
      ...cli,
      configPath,
      rpcTimeoutMs: 2_000,
      mcpPool: resolveOperatorMcpPool(settings),
      noAutoLaunch: true,
    });
    if (!probeRes.ok) {
      if (probeRes.requestError?.error === 'operator_v2_unsupported') {
        return { unsupportedError: probeRes.requestError };
      }
      return { scope: null };
    }
    if (probeRes.payload?.session) {
      const sess = probeRes.payload.session;
      const built = buildScopeFromTargetSummary(sess.target_summary, { writeDefault: true });
      rememberSessionTargetScope(sessionId, built, sess.target_summary);
      if (sess.active_task_id) rememberTaskProtocol(cli.ipcEndpoint, sess.active_task_id, 2);
      if (sess.head_task_id) rememberTaskProtocol(cli.ipcEndpoint, sess.head_task_id, 2);
      return { scope: built, targetSummary: sess.target_summary || '' };
    }
    return { scope: null };
  }

  async function executeOperatorV2Run({ request, detach, taskId, configPath }, context = {}) {
    const signal = context?.signal || null;
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    const cli = operatorLaunch(context, settings);

    let scope = {
      ok: true,
      touchesLocal: false,
      writesLocal: false,
      localTargetIds: new Set(),
      remoteTargets: [],
      phoneTargets: new Set(),
      takeoverTouchKeys: new Set(),
      writeResourceKeys: new Set(),
    };
    let resolvedTargetSummary = '';

    if (request.contract) {
      scope = analyzeOperatorContractTargets(request.contract, { schemaVersion: request.contract.schema_version });
      if (!scope.ok) {
        return formatOperatorRequestErrorResult({ error: scope.error, detail: scope.detail });
      }
      const preCheckErr = await runOperatorTargetPreChecks(scope, { settings, context, signal });
      if (preCheckErr) return preCheckErr;
      resolvedTargetSummary = request.contract.target === null
        ? 'pure_tools'
        : (typeof request.contract.target === 'string' ? request.contract.target : '');
    } else if (request.session_id) {
      const resolved = await resolveSessionTargetScopeForV2Run(request.session_id, { settings, cli, configPath });
      if (resolved.unsupportedError) {
        return formatOperatorRequestErrorResult(resolved.unsupportedError);
      }
      if (resolved.scope) {
        scope = resolved.scope;
        resolvedTargetSummary = resolved.targetSummary || '';
        const preCheckErr = await runOperatorTargetPreChecks(scope, { settings, context, signal });
        if (preCheckErr) return preCheckErr;
      }
    }

    let resolveAdmissionSettled = () => {};
    const admissionSettledPromise = new Promise((resolve) => {
      resolveAdmissionSettled = resolve;
    });
    let trackedEntry = null;
    let currentFollowChild = null;
    const isSteerOnly = Boolean(request.message) && request.delivery_mode === 'steer';

    const configuredRpcTimeoutMs = resolveOperatorRpcTimeoutMs(settings);
    const normalizedConfigPath = typeof configPath === 'string' ? configPath.trim() : '';
    const stableSubmissionId = typeof request.submission_id === 'string' && request.submission_id.trim()
      ? request.submission_id.trim()
      : randomUUID();
    const effectiveRequest = request.submission_id === stableSubmissionId
      ? request
      : { ...request, submission_id: stableSubmissionId };

    const dispatchV2Run = () => runOperatorV2({
      request: effectiveRequest,
      detach,
      taskId,
      configPath: normalizedConfigPath,
      ...cli,
      ...(configuredRpcTimeoutMs !== undefined ? { rpcTimeoutMs: configuredRpcTimeoutMs } : {}),
      onTaskAdmitting: ({ taskId: admittedId, sessionId, submissionId, ipcEndpoint: usedEndpoint, binaryPath: usedBinaryPath }) => {
        if (admittedId) rememberTaskProtocol(usedEndpoint, admittedId, 2);
        if (isSteerOnly || !admittedId) return;
        const mapKey = operatorTaskMapKey(usedEndpoint, admittedId);
        trackedEntry = {
          mapKey,
          taskId: admittedId,
          sessionId: sessionId || '',
          submissionId: submissionId || '',
          protocolVersion: 2,
          hydratedFromDaemon: false,
          state: 'admitting',
          sessionState: 'running',
          detached: Boolean(detach),
          mode: request.contract?.mode || 'read_only',
          engine: request.contract?.engine || '',
          provider: request.contract?.provider || null,
          model: request.contract?.model || '',
          targetSummary: resolvedTargetSummary,
          touchesLocal: scope.touchesLocal,
          writesLocal: scope.writesLocal,
          takeoverTouchKeys: new Set(scope.takeoverTouchKeys),
          writeResourceKeys: new Set(scope.writeResourceKeys),
          localTargetIds: new Set(scope.localTargetIds),
          remoteTargetIds: new Set(scope.remoteTargets.map((r) => r.targetId)),
          phoneTargetIds: new Set(scope.phoneTargets),
          ipcEndpoint: usedEndpoint,
          configPath: normalizedConfigPath,
          binaryPath: usedBinaryPath,
          admissionSettledPromise,
          preAdmissionFailed: false,
          followChild: null,
          lastReceipt: null,
          createdAtMs: Date.now(),
          updatedAtMs: Date.now(),
        };
        activeOperatorTasks.set(mapKey, trackedEntry);
      },
      onRunAck: (ack) => {
        if (ack.task_id) rememberTaskProtocol(cli.ipcEndpoint, ack.task_id, 2);
        if (ack.session_id) {
          const ackScope = Array.isArray(ack.resources) && ack.resources.length > 0
            ? buildScopeFromResources(ack.resources, { forceInteractiveWrites: false })
            : scope;
          rememberSessionTargetScope(ack.session_id, ackScope, resolvedTargetSummary);
        }
        if (trackedEntry) {
          // If daemon assigned a different task_id, re-key cleanly.
          if (ack.task_id && ack.task_id !== trackedEntry.taskId) {
            deleteTrackedOperatorEntry(trackedEntry);
            trackedEntry.taskId = ack.task_id;
            trackedEntry.mapKey = operatorTaskMapKey(trackedEntry.ipcEndpoint, ack.task_id);
            activeOperatorTasks.set(trackedEntry.mapKey, trackedEntry);
          }
          trackedEntry.sessionId = ack.session_id || trackedEntry.sessionId;
          trackedEntry.submissionId = ack.submission_id || trackedEntry.submissionId;
          trackedEntry.sessionState = ack.state || trackedEntry.sessionState;
          if (ack.binding) {
            trackedEntry.binding = ack.binding;
            trackedEntry.engine = ack.binding.resolved?.engine || trackedEntry.engine;
            trackedEntry.provider = ack.binding.resolved?.provider ?? trackedEntry.provider;
            trackedEntry.model = ack.binding.resolved?.model || trackedEntry.model;
          }
          if (Array.isArray(ack.resources) && ack.resources.length > 0) {
            syncTrackedEntryResourcesFromDaemon(trackedEntry, ack.resources);
          }
          if (ack.disposition === 'rejected') {
            trackedEntry.preAdmissionFailed = true;
            deleteTrackedOperatorEntry(trackedEntry);
          } else if (ack.disposition === 'queued') {
            trackedEntry.state = 'queued';
            trackedEntry.detached = true;
          } else if (ack.disposition === 'steered') {
            deleteTrackedOperatorEntry(trackedEntry);
          } else {
            trackedEntry.state = ack.task_view?.state || 'running';
          }
          trackedEntry.updatedAtMs = Date.now();
        }
        resolveAdmissionSettled();
      },
      onTaskView: (view) => {
        if (trackedEntry) {
          updateTrackedOperatorTaskFromView(trackedEntry, view);
        }
        resolveAdmissionSettled();
      },
      onFollowChild: (child) => {
        if (currentFollowChild) {
          activeOperatorFollowChildren.delete(currentFollowChild);
        }
        currentFollowChild = child || null;
        if (trackedEntry) {
          trackedEntry.followChild = currentFollowChild;
        }
        if (currentFollowChild) {
          activeOperatorFollowChildren.set(currentFollowChild, trackedEntry);
        }
      },
      mcpPool: resolveOperatorMcpPool(settings),
    });

    let runRes = await runManagedOperator(context, cli, dispatchV2Run);
    if (runRes.isError) return runRes;
    if (isColdDaemonOfflineResult(runRes)) {
      if (trackedEntry) {
        deleteTrackedOperatorEntry(trackedEntry);
        trackedEntry = null;
      }
      const startRes = await maybeAutoStartOperatorDaemon(cli, normalizedConfigPath);
      if (startRes.ok) {
        runRes = await dispatchV2Run();
      } else if (startRes.message) {
        runRes = {
          ...runRes,
          requestError: {
            ...runRes.requestError,
            detail: startRes.message,
          },
        };
      }
    }

    if (currentFollowChild) {
      activeOperatorFollowChildren.delete(currentFollowChild);
      if (trackedEntry && trackedEntry.followChild === currentFollowChild) {
        trackedEntry.followChild = null;
      }
      currentFollowChild = null;
    }

    if (trackedEntry) {
      if (runRes.preAdmissionFailure || runRes.requestError?.admitted === false) {
        trackedEntry.preAdmissionFailed = true;
        deleteTrackedOperatorEntry(trackedEntry);
      } else if (runRes.ok && runRes.kind === 'receipt') {
        trackedEntry.state = 'finished';
        trackedEntry.lastReceipt = runRes.payload;
        deleteTrackedOperatorEntry(trackedEntry);
      } else if (runRes.ok && runRes.kind === 'run_ack') {
        if (runRes.payload?.task_view?.state === 'finished') {
          deleteTrackedOperatorEntry(trackedEntry);
        }
      } else if (
        runRes.requestError?.error === 'unknown_task'
        || runRes.requestError?.error === 'task_finished'
      ) {
        deleteTrackedOperatorEntry(trackedEntry);
      } else {
        trackedEntry.detached = true;
        if (trackedEntry.state === 'admitting') {
          trackedEntry.state = 'unknown';
        }
      }
      resolveAdmissionSettled();
    }

    if (!runRes.ok) {
      return formatOperatorRequestErrorResult(runRes.requestError);
    }

    return {
      output: stringifyResult(runRes.payload, null, 2),
    };
  }

  function formatOperatorArtifactOutput(chunk, imageIn = true) {
    const isSmallCompleteImage = imageIn !== false
      && typeof chunk.mime === 'string'
      && chunk.mime.toLowerCase().startsWith('image/')
      && chunk.eof === true
      && chunk.offset === 0
      && typeof chunk.size === 'number'
      && chunk.size <= MAX_ARTIFACT_INLINE_IMAGE_BYTES
      && typeof chunk.data_base64 === 'string'
      && chunk.data_base64.length > 0;

    if (!isSmallCompleteImage) {
      return {
        output: stringifyResult(chunk, null, 2),
      };
    }

    const { data_base64: dataBase64, ...meta } = chunk;
    return {
      output: [
        { type: 'text', text: JSON.stringify({ ...meta, image_attached: true }, null, 2) },
        { type: 'image_url', imageUrl: { url: `data:${chunk.mime};base64,${dataBase64}` } },
      ],
    };
  }

  async function executeControlTool(args = {}, context = {}) {
    const checked = validateOperatorControlArgs(args);
    if (!checked.ok) {
      return formatOperatorRequestErrorResult({ error: checked.error, detail: checked.detail });
    }
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    const taskIdForLookup = checked.control.task_id || '';
    const tracked = taskIdForLookup ? findTrackedOperatorEntryByTaskId(taskIdForLookup) : null;
    const cli = operatorLaunch(context, settings, tracked);
    const { ipcEndpoint: effectiveEndpoint, binaryPath } = cli;
    const knownProto = taskIdForLookup ? getKnownTaskProtocol(effectiveEndpoint, taskIdForLookup) : null;

    // OP2-PLUGIN-2: never assume unknown/finished/queued tasks are v1.
    // Explicit v1 (after_seq/limit/steer) or explicitly tracked/known v1 -> v1.
    // Otherwise (explicit v2, tracked/known v2, queued, finished, or post-reload unknown task) -> v2 first,
    // falling back to v1 ONLY if protocolVersion === 'auto' AND task wasn't known v2 AND daemon/CLI reports operator_v2_unsupported.
    const isExplicitOrKnownV1 = checked.protocolVersion === 1
      || (checked.protocolVersion === 'auto' && (tracked?.protocolVersion === 1 || knownProto === 1));
    const isKnownV2 = checked.protocolVersion === 2
      || tracked?.protocolVersion === 2
      || knownProto === 2;

    const dispatchControl = async () => {
      if (isExplicitOrKnownV1) {
        return runOperatorControl({
          control: checked.control,
          ...cli,
        });
      }
      const configuredRpcTimeoutMs = resolveOperatorRpcTimeoutMs(settings);
      let res = await runOperatorControlV2({
        control: checked.control,
        ...cli,
        configPath: tracked?.configPath || '',
        ...(configuredRpcTimeoutMs !== undefined ? { rpcTimeoutMs: configuredRpcTimeoutMs } : {}),
        mcpPool: resolveOperatorMcpPool(settings),
        noAutoLaunch: true,
      });
      if (
        !res.ok
        && checked.protocolVersion === 'auto'
        && !isKnownV2
        && res.requestError?.error === 'operator_v2_unsupported'
      ) {
        res = await runOperatorControl({
          control: checked.control,
          ...cli,
        });
      }
      return res;
    };

    const requiresOwner = checked.control.op === 'steer';
    let controlRes = requiresOwner ? await runManagedOperator(context, cli, dispatchControl) : await dispatchControl();
    if (controlRes.isError) return controlRes;
    if (isColdDaemonOfflineResult(controlRes)) {
      const startRes = await maybeAutoStartOperatorDaemon(cli, tracked?.configPath || '');
      if (startRes.ok) {
        controlRes = await dispatchControl();
      } else if (startRes.message) {
        controlRes = {
          ...controlRes,
          requestError: {
            ...controlRes.requestError,
            detail: startRes.message,
          },
        };
      }
    }

    if (!controlRes.ok) {
      if (
        tracked
        && (
          controlRes.requestError?.error === 'unknown_task'
          || controlRes.requestError?.error === 'task_finished'
          || controlRes.requestError?.admitted === false
        )
      ) {
        deleteTrackedOperatorEntry(tracked);
      }
      return formatOperatorRequestErrorResult(controlRes.requestError);
    }

    if (controlRes.kind === 'task_view' && tracked) {
      updateTrackedOperatorTaskFromView(tracked, controlRes.payload);
    } else if (controlRes.kind === 'status') {
      if (controlRes.payload?.task && tracked) {
        updateTrackedOperatorTaskFromView(tracked, controlRes.payload.task);
      }
      if (controlRes.payload?.session?.session_id) {
        const s = controlRes.payload.session;
        rememberSessionTargetScope(s.session_id, buildScopeFromTargetSummary(s.target_summary, { writeDefault: true }), s.target_summary);
        if (s.active_task_id) rememberTaskProtocol(effectiveEndpoint, s.active_task_id, 2);
        if (s.head_task_id) rememberTaskProtocol(effectiveEndpoint, s.head_task_id, 2);
        for (const q of (Array.isArray(s.queued) ? s.queued : [])) {
          if (q?.task_id) rememberTaskProtocol(effectiveEndpoint, q.task_id, 2);
        }
      }
      if (Array.isArray(controlRes.payload?.active_sessions)) {
        operatorSessionsCache.at = Date.now();
        operatorSessionsCache.sessions = controlRes.payload.active_sessions;
        operatorSessionsCache.endpoint = controlRes.ipcEndpoint || effectiveEndpoint;
        operatorSessionsCache.syncedOnce = true;
        reconcileHydratedSessions(controlRes.payload.active_sessions, {
          endpoint: controlRes.ipcEndpoint || effectiveEndpoint,
          binaryPath: controlRes.binaryPath || binaryPath,
        });
      }
    } else if (controlRes.kind === 'list' && Array.isArray(controlRes.payload?.sessions)) {
      for (const s of controlRes.payload.sessions) {
        if (s?.session_id) {
          rememberSessionTargetScope(s.session_id, buildScopeFromTargetSummary(s.target_summary, { writeDefault: true }), s.target_summary);
          if (s.active_task_id) rememberTaskProtocol(effectiveEndpoint, s.active_task_id, 2);
          if (s.head_task_id) rememberTaskProtocol(effectiveEndpoint, s.head_task_id, 2);
          for (const q of (Array.isArray(s.queued) ? s.queued : [])) {
            if (q?.task_id) rememberTaskProtocol(effectiveEndpoint, q.task_id, 2);
          }
        }
      }
    } else if (controlRes.kind === 'cancel') {
      if (tracked) {
        if (controlRes.payload?.state === 'finished') {
          tracked.state = 'finished';
          tracked.lastReceipt = controlRes.payload.receipt || null;
          deleteTrackedOperatorEntry(tracked);
        } else if (controlRes.payload?.state) {
          tracked.state = controlRes.payload.state;
        }
      }
      if (Array.isArray(controlRes.payload?.frozen_queued_tasks)) {
        for (const frozenId of controlRes.payload.frozen_queued_tasks) {
          const frozenEntry = findTrackedOperatorEntryByTaskId(frozenId, effectiveEndpoint);
          if (frozenEntry) deleteTrackedOperatorEntry(frozenEntry);
        }
      }
    } else if (controlRes.kind === 'wait' && Array.isArray(controlRes.payload?.ready)) {
      for (const item of controlRes.payload.ready) {
        if (item?.task_id && item.state === 'finished') {
          const entry = findTrackedOperatorEntryByTaskId(item.task_id, effectiveEndpoint);
          if (entry) {
            entry.state = 'finished';
            entry.lastReceipt = item.receipt || null;
            deleteTrackedOperatorEntry(entry);
          }
        }
      }
    } else if (controlRes.kind === 'artifact') {
      return formatOperatorArtifactOutput(controlRes.payload, context?.imageIn !== false);
    }

    return {
      output: stringifyResult(controlRes.payload, null, 2),
    };
  }

  async function runManagedOperator(context, operatorCli, run) {
    if (deviceRuntimeAdapter?.isNativeTransport?.()) {
      let device;
      try {
        device = await ensureDeviceRuntimeOnline({ context, signal: context.signal, operatorCli });
      } catch (error) {
        if (error.code !== 'explicit_cli_binary_invalid') throw error;
        return formatOperatorRequestErrorResult({ error: 'cli_binary_not_found', detail: error.message });
      }
      if (!device.active || daemonManagedBrowserOwnerState !== 'supported') {
        return formatOperatorRequestErrorResult({ error: 'managed_browser_owner_unavailable',
          detail: 'Operator requires managed_browser_owner.v1 on the authoritative device daemon.' });
      }
      const scope = resolveCallScope(context);
      const snapshot = await deviceRuntimeAdapter.snapshot({ scope, signal: context.signal });
      const release = retainScopeWatch(context, snapshot);
      try {
        if (context.origin === 'tool' && context.bindControl && context.sessionId && context.workspaceId) await context.bindControl({
          runtimeInstance: snapshot.runtime_instance, emergencyEpoch: encodeDecimalIntString(snapshot.emergency_epoch), domains: ['all'],
        });
        return await run();
      } finally { release(); }
    }
    return run();
  }

  async function executeRunTool(args = {}, context = {}) {
    const parsedRun = validateDiveRunArgs(args);
    if (!parsedRun.ok) {
      return formatOperatorRequestErrorResult({ error: parsedRun.error, detail: parsedRun.detail });
    }
    if (parsedRun.branch === 'contract') {
      return executeOperatorContractRun(parsedRun, context);
    }
    if (parsedRun.branch === 'operator_v2') {
      return executeOperatorV2Run(parsedRun, context);
    }

    const signal = context?.signal;
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    const executionTargetId = 'local:primary';
    const executionScope = 'local_desktop';
    const explicitObserveTargetId = typeof args?.targetId === 'string' && args.targetId.trim()
      ? args.targetId.trim()
      : null;
    const observedTargetId = explicitObserveTargetId || executionTargetId;

    const localOpBusy = await checkActiveOperatorCollisionForTarget({
      isLocal: true,
      targetId: executionTargetId,
      settings,
      signal,
      skipColdSync: true,
    });
    if (localOpBusy) return localOpBusy;
    const blocked = await runOperatorTargetPreChecks({
      touchesLocal: true, writesLocal: true, remoteTargets: [],
    }, { settings, context, signal });
    if (blocked) return blocked;

    const cli = operatorLaunch(context, settings);
    const cliRes = await runManagedOperator(context, cli, () => runDiveCli({
      prompt: args?.prompt,
      configPath: args?.configPath,
      headless: args?.headless !== undefined ? Boolean(args.headless) : true,
      reasoningEffort: args?.reasoningEffort,
      timeoutMs: args?.timeoutMs,
      ...cli,
      ipcEndpoint: deviceRuntimeAdapter?.isNativeTransport?.() ? cli.ipcEndpoint : '',
    }));
    if (cliRes.isError) return cliRes;

    if (!cliRes.ok) {
      return {
        isError: true,
        output: stringifyResult({
          ...cliRes,
          executionTargetId,
          verified: false,
        }, null, 2),
      };
    }

    const observeAfter = args?.observeAfter !== undefined ? Boolean(args.observeAfter) : true;
    const rawActionsExecuted = cliRes.result?.actions_executed;
    const actionsExecutedCount = rawActionsExecuted !== undefined && rawActionsExecuted !== null && Number.isFinite(Number(rawActionsExecuted))
      ? Number(rawActionsExecuted)
      : null;
    const hasExecutedActions = !cliRes.plannedOnly && actionsExecutedCount !== null && actionsExecutedCount > 0;

    if (!observeAfter) {
      return {
        output: stringifyResult({
          ...cliRes,
          executionTargetId,
          executionScope,
          observedTargetId: null,
          observationMatchesExecutionTarget: false,
          verified: false,
          verificationWarning: 'observeAfter was disabled; command completion is reported without a post-run verification screenshot.',
        }, null, 2),
      };
    }

    try {
      const postObs = await captureTargetObservation({
        targetId: observedTargetId,
        context,
        signal,
        recordObservation: true,
      });
      const primaryAliases = new Set(['local:primary']);
      try {
        const localInfo = await collectLocalTargets({ context, signal });
        const primaryDisplay = (localInfo?.targets || []).find((t) => t.kind === 'local-display' && t.primary);
        if (primaryDisplay) {
          if (primaryDisplay.id) primaryAliases.add(primaryDisplay.id);
          if (primaryDisplay.monitorId) primaryAliases.add(primaryDisplay.monitorId);
          if (Array.isArray(primaryDisplay.aliases)) {
            for (const alias of primaryDisplay.aliases) primaryAliases.add(alias);
          }
        }
        if (localInfo?.primaryMonitorId) primaryAliases.add(localInfo.primaryMonitorId);
      } catch {
        // Without live topology confirmation, rely strictly on the canonical primary alias.
      }
      const targetIsPrimaryAlias = primaryAliases.has(observedTargetId);
      const observationMatchesExecutionTarget = Boolean(
        targetIsPrimaryAlias
        && hasExecutedActions
        && cliRes.verified === true,
      );
      const verified = Boolean(
        cliRes.verified === true
        && cliRes.completed === true
        && hasExecutedActions
        && observationMatchesExecutionTarget,
      );
      let verificationWarning;
      if (!targetIsPrimaryAlias) {
        const targetKindHint = observedTargetId.startsWith('local:window:')
          ? `local window "${observedTargetId}"`
          : (isLocalTargetId(observedTargetId)
              ? `secondary local display "${observedTargetId}"`
              : `remote target "${observedTargetId}"`);
        verificationWarning = `dive_run executed via the local desktop engine ("${executionTargetId}"), while observeAfter captured ${targetKindHint}. The returned screenshot does not verify the primary execution target.`;
      } else if (cliRes.plannedOnly || actionsExecutedCount === 0) {
        verificationWarning = 'dive_run did not execute any actions (actions_executed=0); observation cannot confirm execution on the target.';
      } else if (cliRes.verified !== true || !hasExecutedActions) {
        verificationWarning = 'dive_run exited normally, but the CLI receipt did not provide verified execution evidence for the target; inspect the returned screenshot to confirm completion.';
      }
      const runResultPayload = {
        ...cliRes,
        executionTargetId,
        executionScope,
        observedTargetId,
        observationMatchesExecutionTarget,
        verified,
        ...(verificationWarning ? { verificationWarning } : {}),
      };
      return formatObservationToolOutput(postObs, {
        runResult: runResultPayload,
        executionTargetId,
        executionScope,
        observedTargetId,
        observationMatchesExecutionTarget,
        verified,
        ...(verificationWarning ? { verificationWarning } : {}),
      }, context?.imageIn !== false);
    } catch (obsErr) {
      if (signal?.aborted) throw obsErr;
      return {
        output: stringifyResult({
          ...cliRes,
          executionTargetId,
          executionScope,
          observedTargetId: null,
          observationMatchesExecutionTarget: false,
          verified: false,
          observeAfterFailed: true,
          observeAfterError: stripDesktopErrorPrefix(obsErr?.message || String(obsErr)),
          observeAfterErrorCode: obsErr?.code || 'observe_failed',
        }, null, 2),
      };
    }
  }

  return {
    activate,
    dispose,
    close: dispose,
    peekTargets,
    peekOperatorContext,
    syncActiveOperatorSessions,
    collectAllTargets,
    captureTargetObservation,
    switchLocalDriver,
    getLocalDriverBackend: getDriverBackend,
    executeTool(name, rawArgs, context) {
      const args = sanitizeAgentToolArgs(rawArgs, name);
      if (name === 'dive_targets') return executeTargetsTool(args, context);
      if (name === 'dive_observe') return executeObserveTool(args, context);
      if (name === 'dive_act') return executeActTool(args, context);
      if (name === 'dive_windows') return executeWindowsTool(args, context);
      if (name === 'dive_run') return executeRunTool(args, context);
      if (name === 'dive_control') return executeControlTool(args, context);
      return Promise.resolve({ isError: true, output: `Unknown Dive tool: ${String(name)}` });
    },
    handlePanelRequest: async (...args) => jsonSafeClone(await handlePanelRequest(...args)),
    openPanelStream,
    revokeScope,
  };
}
