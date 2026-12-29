import { createHash, randomUUID } from 'node:crypto';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {
  assertCoordinateMode,
  resolveActionsGeometry,
  resolveTargetPoint,
  resolveZoomCropBounds,
  targetPixelsToNormalized1000,
} from './coordinates.mjs';
import {
  DRIVER_BACKENDS,
  normalizeDiveSettings,
  resolveOverrideHumanTakeoverPolicy,
  validateDiveRunArgs,
  validateOperatorControlArgs,
} from './definitions.mjs';
import {
  buildBindingFromTargetRecord,
  canonicalizeTargetKey,
  encodeActionStepsToRust,
  encodeObserveOptionsToRust,
  encodeScreenOfferToRust,
  projectLegacyInventoryToSnapshot,
  projectSnapshotToLegacyInventory,
  toRustCoordinateMode,
} from './device-runtime-adapter.mjs';
import {
  cancelOperatorTaskUntilSettled,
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
} from './dive-cli.mjs';
import { applyGridOverlayToPng, parsePngDimensions } from './png-utils.mjs';
import {
  actProviderTarget,
  discoverCuaProviders,
  fetchProviderTargets,
  observeProviderTarget,
  resolveCuaProviderBusDir,
  setProviderTakeover,
} from './provider-bus.mjs';
import { createRustBridge, probeRustBridgeBinary } from './rust-bridge.mjs';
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

function normalizeKeyActionFailure(actionKind, rawCode, rawMessage, act = null) {
  const cleanMsg = stripDesktopErrorPrefix(rawMessage);
  const isKeyRelated = actionKind === 'key'
    || actionKind === 'hold_key'
    || (actionKind === 'click' && Array.isArray(act?.modifiers) && act.modifiers.length > 0);
  if (!isKeyRelated) {
    return { code: rawCode || 'local_action_failed', message: cleanMsg };
  }
  const unsupportedMatch = /Unsupported (?:key(?: identifier|\/modifier)?|modifier):\s*(.+)$/i.exec(cleanMsg);
  if (unsupportedMatch) {
    const token = unsupportedMatch[1].trim();
    return {
      code: 'invalid_input',
      message: `Unsupported key/modifier: ${token}`,
    };
  }
  if (/Empty key name|Key chord has no valid keys/i.test(cleanMsg)) {
    return {
      code: 'invalid_input',
      message: 'Unsupported key/modifier: (empty)',
    };
  }
  if (actionKind === 'key' && (rawCode === 'invalid_input' || rawCode === 'invalid_params')) {
    const trimmed = cleanMsg.trim();
    if (trimmed && !/\s/.test(trimmed) && !/^unsupported/i.test(trimmed)) {
      return {
        code: 'invalid_input',
        message: `Unsupported key/modifier: ${trimmed}`,
      };
    }
  }
  return { code: rawCode || 'local_action_failed', message: cleanMsg };
}

function formatActionPoint(pt, coordinateMode = 'normalized_1000') {
  if (!pt || typeof pt !== 'object') return null;
  const x = Number.isFinite(pt.targetX) ? pt.targetX : (Number.isFinite(pt.x) ? pt.x : 0);
  const y = Number.isFinite(pt.targetY) ? pt.targetY : (Number.isFinite(pt.y) ? pt.y : 0);
  return {
    x,
    y,
    screenX: Number.isFinite(pt.screenX) ? pt.screenX : x,
    screenY: Number.isFinite(pt.screenY) ? pt.screenY : y,
    normX: Number.isFinite(pt.normX) ? pt.normX : 0,
    normY: Number.isFinite(pt.normY) ? pt.normY : 0,
    coordinateMode,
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

function isSessionBlockedCaptureError(err) {
  if (!err || typeof err !== 'object') return false;
  if (err.code === 'blocked' || err.rpcCode === -32001) return true;
  const msg = typeof err.message === 'string' ? err.message : '';
  return /action blocked by session state\s*\((terminated|paused|editing)\)/i.test(msg);
}

function normalizeWindowsError(err, action, hwnd = '') {
  const cleanMessage = stripDesktopErrorPrefix(err?.message || String(err));
  const rawCode = typeof err?.code === 'string' ? err.code.trim() : '';
  let code = rawCode && rawCode !== 'desktop' ? rawCode : 'window_operation_failed';
  if (/window handle not found|is no longer open|no longer exists|not found/i.test(cleanMessage)) {
    code = 'window_not_found';
  }
  return formatErrorPayload({
    code,
    message: cleanMessage,
    action,
    ...(hwnd ? { hwnd } : {}),
  });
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

const BATCH_EXECUTED_OUTCOMES = new Set(['executed', 'applied_unverified']);
const BATCH_NON_ERROR_OUTCOMES = new Set(['executed', 'planned', 'applied_unverified']);
const DEFAULT_ACT_SETTLE_MS = 180;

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
  remoteActTimeoutMs = null,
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
  const injectedRemoteActTimeoutMs = Number.isFinite(remoteActTimeoutMs) && remoteActTimeoutMs > 0
    ? remoteActTimeoutMs
    : null;

  let driver = injectedDriver || null;
  let autoFallbackDriver = null;
  let activeDriverSelection = injectedDriver
    ? { kind: 'legacy', mode: 'auto', key: 'legacy', binaryPath: '' }
    : null;
  let activeDriverKind = injectedDriver ? 'legacy' : null;
  let switchInFlight = null;
  let activeDataDir = initialDataDir;
  let rawActiveSettings = null;
  let activeSettings = normalizeDiveSettings({});
  let selectedTargetId = null;
  let selectionLoadedFromDisk = false;

  const pinnedWindows = new Map();
  const targetLedger = new Map();
  const liveStreamSubscribers = new Set();
  const localLedgerKeys = new Set();
  const knownLocalMonitorIds = new Set();
  const remoteTargetProviderMap = new Map();
  const driverCoexistState = new WeakMap();
  let knownPrimaryMonitorId = null;
  let syntheticObservationSeq = 0;
  let localTakeoverEpoch = 0;
  let localCleanupConfirmed = true;
  let localCleanupRunSeq = 0;
  let localCleanupInFlight = 0;
  let localTakeoverAbortController = new AbortController();
  const activeOperatorTasks = new Map();
  const activeOperatorFollowChildren = new Map();
  const daemonStartInFlight = new Map();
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
    rpcTimeoutMs: parseOptPosMs(operatorMcpRpcTimeoutMs),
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
  const requestIdLedger = new Map();
  const requestIdLedgerCap = 2048;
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
    if (Number.isFinite(Number(snap.emergency_epoch))) {
      emergencyState.epoch = Number(snap.emergency_epoch);
    }
  }
  function resolveCallOwner(context, fallback = 'kiki-dive') {
    if (typeof context?.ownerId === 'string' && context.ownerId.trim()) return context.ownerId.trim();
    if (typeof context?.agentId === 'string' && context.agentId.trim()) return context.agentId.trim();
    if (typeof context?.sessionId === 'string' && context.sessionId.trim()) return context.sessionId.trim();
    return fallback;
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
  const rustSnapshotCache = { value: null, raw: null, at: 0, runtimeInstance: null };
  let rustSnapshotFlight = null;
  const panelPendingModifiers = new Map();

  const MODIFIER_KEY_NAMES = new Set([
    'control', 'ctrl', 'shift', 'alt', 'meta', 'super', 'win', 'command', 'cmd',
    'controlleft', 'controlright', 'shiftleft', 'shiftright', 'altleft', 'altright', 'metaleft', 'metaright',
  ]);

  function canonicalModifierName(raw) {
    const k = String(raw || '').trim();
    const low = k.toLowerCase();
    if (low === 'control' || low === 'ctrl' || low === 'controlleft' || low === 'controlright') return 'Control';
    if (low === 'shift' || low === 'shiftleft' || low === 'shiftright') return 'Shift';
    if (low === 'alt' || low === 'altleft' || low === 'altright') return 'Alt';
    if (low === 'meta' || low === 'super' || low === 'win' || low === 'command' || low === 'cmd' || low === 'metaleft' || low === 'metaright') return 'Meta';
    return k;
  }

  function isUnknownDeliveryError(err) {
    return err?.code === 'delivery_unknown_after_send' || err?.code === 'ipc_frame_truncated';
  }

  function hasExplicitControlPolicyConfig(raw) {
    if (!raw || typeof raw !== 'object') return false;
    return raw.autoYield !== undefined
      || raw.takeoverThresholdPx !== undefined
      || raw.deadbandPx !== undefined;
  }

  function recordRustSnapshot(snap) {
    if (!snap || typeof snap !== 'object') return null;
    syncEmergencyFromSnapshot(snap);
    const projected = projectSnapshotToLegacyInventory(snap);
    rustSnapshotCache.raw = snap;
    rustSnapshotCache.value = projected;
    rustSnapshotCache.at = Date.now();
    rustSnapshotCache.runtimeInstance = snap.runtime_instance || null;
    return projected;
  }

  function redactRuntimeMessage(msg) {
    return typeof msg === 'string' ? msg : String(msg ?? '');
  }

  async function syncRustControlPolicyForSettings(settings, { rawSettings = null, snap = null, targetKey = 'local:primary', signal = null } = {}) {
    if (!deviceRuntimeAdapter?.isMounted?.() || typeof deviceRuntimeAdapter.setControlPolicy !== 'function') {
      return { synced: false };
    }
    if (!settings || typeof settings !== 'object' || !hasExplicitControlPolicyConfig(rawSettings)) {
      return { synced: false };
    }
    const key = canonicalizeTargetKey(targetKey || 'local:primary');
    const desiredAutoYield = Boolean(settings.autoYield);
    const desiredDeadband = Number.isFinite(Number(settings.effectiveTakeoverThresholdPx))
      ? Math.max(0, Math.round(Number(settings.effectiveTakeoverThresholdPx)))
      : (desiredAutoYield ? 48 : 0);
    const rec = snap ? findSnapshotTargetRecord(snap, key) : null;
    const existingLaw = Boolean(rec?.control?.policy?.last_actor_wins);
    const matchesCurrentRec = Boolean(
      rec?.control?.policy
      && Boolean(rec.control.policy.auto_yield) === desiredAutoYield
      && Number(rec.control.policy.deadband_px) === desiredDeadband,
    );
    if (matchesCurrentRec) {
      return { synced: false };
    }
    try {
      const control = await deviceRuntimeAdapter.setControlPolicy({
        target: key,
        policy: {
          auto_yield: desiredAutoYield,
          deadband_px: desiredDeadband,
          last_actor_wins: existingLaw,
        },
        signal,
      });
      return { synced: true, control };
    } catch (err) {
      return { synced: false, error: err };
    }
  }

  function triggerBackgroundRustSnapshotRefresh(signal = null) {
    if (!rustSnapshotFlight) {
      rustSnapshotFlight = (async () => {
        const rt = await resolveActiveDeviceRuntime({ signal });
        if (!rt.active) return null;
        const snap = await deviceRuntimeAdapter.snapshot({ signal });
        return recordRustSnapshot(snap);
      })()
        .catch(() => null)
        .finally(() => {
          rustSnapshotFlight = null;
        });
    }
    return rustSnapshotFlight;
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
      const found = records.find((r) => r.key === sel);
      if (found) return found;
    }
    return records[0] || null;
  }

  function mapRustActionsWithCoordinates(actions, {
    coordinateMode = 'normalized_1000',
    zoomRelative = false,
    sourceSize,
    cropBounds = null,
    imageSize = null,
  }) {
    const srcW = Math.max(1, Number(sourceSize?.width) || 1);
    const srcH = Math.max(1, Number(sourceSize?.height) || 1);
    const geomCtx = {
      coordinateMode,
      zoomRelative,
      logicalSize: { width: srcW, height: srcH },
      lastObservation: (cropBounds || imageSize) ? { cropBounds, imageSize } : null,
    };
    const toNorm1000 = (rawX, rawY) => {
      const pt = resolveTargetPoint(rawX, rawY, geomCtx);
      return {
        x: Math.min(1000, Math.max(0, (pt.targetX / srcW) * 1000)),
        y: Math.min(1000, Math.max(0, (pt.targetY / srcH) * 1000)),
      };
    };
    const defaultScrollPoint = () => {
      if (coordinateMode === 'normalized_1000') return [500, 500];
      if (coordinateMode === 'normalized_01') return [0.5, 0.5];
      if (coordinateMode === 'image_pixels') {
        const imgW = Number(imageSize?.width) || (zoomRelative && cropBounds ? Number(cropBounds.width) : srcW);
        const imgH = Number(imageSize?.height) || (zoomRelative && cropBounds ? Number(cropBounds.height) : srcH);
        return [Math.max(0, (imgW - 1) / 2), Math.max(0, (imgH - 1) / 2)];
      }
      const refW = zoomRelative && cropBounds ? Number(cropBounds.width) : srcW;
      const refH = zoomRelative && cropBounds ? Number(cropBounds.height) : srcH;
      return [Math.max(0, (refW - 1) / 2), Math.max(0, (refH - 1) / 2)];
    };

    return actions.map((a) => {
      if (!a || typeof a !== 'object') return a;
      const kind = String(a.kind || '').trim().toLowerCase();
      if (['click', 'double_click', 'triple_click', 'right_click', 'middle_click', 'move', 'long_press'].includes(kind)) {
        const pt = toNorm1000(a.x, a.y);
        return { ...a, x: pt.x, y: pt.y };
      }
      if (kind === 'mouse_down' || kind === 'mouse_up') {
        if (a.x !== undefined && a.x !== null && a.y !== undefined && a.y !== null) {
          const pt = toNorm1000(a.x, a.y);
          return { ...a, x: pt.x, y: pt.y };
        }
        return a;
      }
      if (kind === 'scroll') {
        const [defX, defY] = defaultScrollPoint();
        const rx = a.x !== undefined && a.x !== null ? a.x : defX;
        const ry = a.y !== undefined && a.y !== null ? a.y : defY;
        const pt = toNorm1000(rx, ry);
        return { ...a, x: pt.x, y: pt.y };
      }
      if (kind === 'drag' || kind === 'swipe') {
        const p1 = toNorm1000(a.start_x ?? a.startX ?? a.fromX ?? a.x, a.start_y ?? a.startY ?? a.fromY ?? a.y);
        const p2 = toNorm1000(a.end_x ?? a.endX ?? a.toX, a.end_y ?? a.endY ?? a.toY);
        return { ...a, start_x: p1.x, start_y: p1.y, end_x: p2.x, end_y: p2.y };
      }
      return a;
    });
  }

  async function observeViaDeviceRuntime({
    targetId = null,
    maxWidth = 1280,
    maxHeight = 900,
    zoom = null,
    coordinateMode = 'normalized_1000',
    overlay = 'none',
    includeAccessibility = false,
    format = 'png',
    quality = 80,
    signal = null,
    recordObservation = true,
  } = {}) {
    if (overlay === 'som') {
      const err = new Error('Overlay "som" is not supported by the active Rust cua-devices observe endpoint.');
      err.code = 'unsupported_capability';
      err.capability = 'som';
      throw err;
    }
    const snap = await deviceRuntimeAdapter.snapshot({ signal });
    recordRustSnapshot(snap);
    const record = findSnapshotTargetRecord(snap, targetId);
    if (!record) {
      const err = new Error(targetId
        ? `Target "${targetId}" was not found in the active Rust cua-devices catalog.`
        : 'No targets are available in the active Rust cua-devices catalog.');
      err.code = 'target_not_found';
      if (targetId) err.targetId = targetId;
      throw err;
    }

    const srcW = Number(record.geometry?.source_px?.[0] || record.geometry?.logical_px?.[0] || 0);
    const srcH = Number(record.geometry?.source_px?.[1] || record.geometry?.logical_px?.[1] || 0);
    const logicalW = Number(record.geometry?.logical_px?.[0] || srcW || 0);
    const logicalH = Number(record.geometry?.logical_px?.[1] || srcH || 0);
    const originX = Number(record.geometry?.origin_px?.[0] || 0);
    const originY = Number(record.geometry?.origin_px?.[1] || 0);
    const prevRefEntry = rustLastFrameRefs.get(record.key) || null;

    let roi = null;
    let resolvedZoom = null;
    if (zoom && srcW > 0 && srcH > 0) {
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
    const rustObservationId = Number(frame.frame_ref?.observation_id) || 0;
    const observationId = allocateObservationId();
    const screenshotId = `${snap.runtime_instance || 'local'}:${record.key}:${rustObservationId || observationId}`;
    const effectiveCropBounds = frame.frame_ref?.transform?.crop_bounds || roi || null;

    if (recordObservation && frame.frame_ref) {
      rustLastFrameRefs.set(record.key, {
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
    isRelease = false,
    fromHumanPanel = false,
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
        emergencyEpoch: emergencyState.epoch,
        executed: 0,
        results: [],
        message: 'Action blocked: Emergency Stop is latched. Clear Emergency Stop explicitly before resuming automation.',
      };
    }
    const snap = await deviceRuntimeAdapter.snapshot({ signal });
    recordRustSnapshot(snap);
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

    const record = findSnapshotTargetRecord(snap, targetId);
    if (!record) {
      return {
        ok: false,
        code: 'target_not_found',
        ...(targetId ? { targetId } : {}),
        executed: 0,
        results: [],
        message: targetId
          ? `Target "${targetId}" was not found in the active Rust cua-devices catalog.`
          : 'No targets are available in the active Rust cua-devices catalog.',
      };
    }

    // Sync user autoYield / deadbandPx settings into Rust control policy ONLY when explicitly configured.
    const rawSettingsForPolicy = context?.settings ?? rawActiveSettings;
    if (settings && hasExplicitControlPolicyConfig(rawSettingsForPolicy)) {
      const syncRes = await syncRustControlPolicyForSettings(settings, {
        rawSettings: rawSettingsForPolicy,
        snap,
        targetKey: record.key,
        signal,
      });
      if (syncRes?.error) {
        const isUnknownDelivery = isUnknownDeliveryError(syncRes.error);
        return {
          ok: false,
          code: isUnknownDelivery ? 'delivery_unknown_after_send' : (syncRes.error?.code || 'control_policy_sync_failed'),
          targetId: record.key,
          executed: 0,
          results: [],
          ...(isUnknownDelivery ? { deliveryStatus: 'unknown', remoteRequestSent: true } : {}),
          message: redactRuntimeMessage(syncRes.error?.message || String(syncRes.error)),
        };
      }
    }

    const cachedRefEntry = rustLastFrameRefs.get(record.key) || null;
    const cropBounds = cachedRefEntry?.cropBounds || cachedRefEntry?.frameRef?.transform?.crop_bounds || null;
    const srcW = Number(record.geometry?.source_px?.[0] || cachedRefEntry?.sourceSize?.width || 1);
    const srcH = Number(record.geometry?.source_px?.[1] || cachedRefEntry?.sourceSize?.height || 1);
    let effectiveActions = actions;
    let effectiveCoordinateMode = coordinateMode;
    if (zoomRelative) {
      if (!cropBounds) {
        return {
          ok: false,
          code: 'invalid_actions',
          targetId: record.key,
          executed: 0,
          results: [],
          message: 'zoomRelative=true requires a prior zoomed dive_observe on this target.',
        };
      }
      try {
        effectiveActions = mapRustActionsWithCoordinates(actions, {
          coordinateMode,
          zoomRelative: true,
          sourceSize: { width: srcW, height: srcH },
          cropBounds,
          imageSize: cachedRefEntry?.imageSize || null,
        });
        effectiveCoordinateMode = 'normalized_1000';
      } catch (coordErr) {
        return {
          ok: false,
          code: 'invalid_actions',
          targetId: record.key,
          executed: 0,
          results: [],
          message: coordErr?.message || String(coordErr),
        };
      }
    }

    const coordContext = {
      coordinateMode: effectiveCoordinateMode,
      logicalSize: {
        width: Number(record.geometry?.logical_px?.[0] || record.geometry?.source_px?.[0] || 0),
        height: Number(record.geometry?.logical_px?.[1] || record.geometry?.source_px?.[1] || 0),
      },
      imageSize: cachedRefEntry?.imageSize || null,
    };
    const translated = encodeActionStepsToRust(effectiveActions, coordContext);
    if (translated.error) {
      return {
        ok: false,
        code: 'invalid_actions',
        executed: 0,
        results: [],
        message: translated.error,
      };
    }
    if (translated.steps.length === 0 || translated.steps.length > 16) {
      return {
        ok: false,
        code: 'invalid_actions',
        executed: 0,
        results: [],
        message: 'dive_act requires 1..16 actions.',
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
    let leaseEpoch = Number(record.control?.epoch ?? 0);

    // Preserve panel-stamped geometryRev & leaseEpoch verbatim (never re-sign stale panel input with fresh snapshot).
    if (fromHumanPanel && panelEnvelope && typeof panelEnvelope === 'object' && !isRelease) {
      if (panelEnvelope.geometryRev !== undefined && panelEnvelope.geometryRev !== null && Number.isFinite(Number(panelEnvelope.geometryRev))) {
        binding.geometry_rev = Math.max(0, Math.trunc(Number(panelEnvelope.geometryRev)));
      }
      if (panelEnvelope.leaseEpoch !== undefined && panelEnvelope.leaseEpoch !== null && Number.isFinite(Number(panelEnvelope.leaseEpoch))) {
        leaseEpoch = Math.max(0, Math.trunc(Number(panelEnvelope.leaseEpoch)));
      }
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

    // Compute exact override_soft_takeover without coercing policy object via Boolean().
    const isPhoneTarget = record.kind === 'android_phone' || record.key.startsWith('phone:');
    const takeoverKind = record.control?.kind || 'manual_lock';
    const policyDecision = resolveOverrideHumanTakeoverPolicy(rawOverrideHumanTakeover, {
      isPhoneTarget,
      takeoverKind,
      emergencyLatched: Boolean(snap.emergency_latched),
    });
    const effectiveOverrideSoft = fromHumanPanel
      ? true
      : (snap.emergency_latched || takeoverKind !== 'soft'
          ? false
          : (policyDecision.explicit === false
              ? false
              : (policyDecision.explicit === true
                  ? true
                  : (isPhoneTarget ? policyDecision.effective : Boolean(record.control?.policy?.last_actor_wins)))));

    const ownerId = resolveCallOwner(context, fromHumanPanel ? 'dive-preview' : 'kiki-dive');
    const callId = resolveCallId(requestId, fromHumanPanel ? 'panel-act' : 'act');
    const envelope = {
      binding,
      lease_epoch: leaseEpoch,
      owner_id: ownerId,
      ...(frameRef ? { frame_ref: frameRef } : {}),
      call_id: callId,
      coordinate_mode: toRustCoordinateMode(effectiveCoordinateMode),
      steps: translated.steps,
      // When JS follows up with observeViaDeviceRuntime (after settleMs), keep observe_after: false
      // so Rust does not perform an unrequested duplicate capture before settleMs elapses.
      observe_after: false,
      override_soft_takeover: effectiveOverrideSoft,
    };

    let receipt;
    try {
      receipt = await deviceRuntimeAdapter.act(envelope, { signal, includeHostToken: Boolean(fromHumanPanel) });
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
    }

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
        receipt,
        message: redactRuntimeMessage(
          receipt.error_message || `Action ended with delivery_status="${receipt.delivery_status}" (${receipt.outcome}).`,
        ),
      };
    }

    if (receipt.evidence_ref) {
      const evRustObsId = Number(receipt.evidence_ref.observation_id || 0);
      const evObsId = allocateObservationId();
      rustLastFrameRefs.set(record.key, {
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
      receipt,
    };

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
          coordinateMode: effectiveCoordinateMode,
          overlay: observeOverlay || 'none',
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
  function buildStreamControlSnapshot(targetObj, ledgerObj) {
    const hasExplicitPolicy = Boolean(targetObj?.control?.policy && typeof targetObj.control.policy === 'object');
    const lastActorWins = hasExplicitPolicy
      ? Boolean(targetObj.control.policy.last_actor_wins)
      : Boolean(targetObj?.supportsSoftTakeover);
    const autoYield = hasExplicitPolicy ? Boolean(targetObj.control.policy.auto_yield) : false;
    const deadbandPx = hasExplicitPolicy && Number.isFinite(Number(targetObj.control.policy.deadband_px))
      ? Number(targetObj.control.policy.deadband_px)
      : 48;
    const active = Boolean(ledgerObj?.takeoverActive);
    return {
      holder: active ? 'human' : (ledgerObj?.controlledBy === 'human' ? 'human' : 'free'),
      kind: active
        ? (ledgerObj?.takeoverKind || (ledgerObj?.acquiredBy === 'agent' ? 'agent_pause' : 'manual_lock'))
        : 'soft',
      epoch: Number(ledgerObj?.takeoverEpoch || targetObj?.control?.epoch || 0),
      policy: {
        auto_yield: autoYield,
        deadband_px: deadbandPx,
        last_actor_wins: lastActorWins,
      },
    };
  }
  function adaptRemotePanelActions(actionsList, targetObj) {
    const caps = Array.isArray(targetObj?.capabilities) ? targetObj.capabilities : [];
    const supportsKeyPressRelease = caps.includes('key_down') || caps.includes('key_up');
    if (supportsKeyPressRelease) return actionsList;
    const adapted = [];
    for (const act of actionsList) {
      if (act?.kind === 'key_down') {
        adapted.push({
          kind: 'key',
          key: act.key,
          ...(Array.isArray(act.modifiers) && act.modifiers.length > 0 ? { modifiers: act.modifiers } : {}),
        });
      } else if (act?.kind === 'key_up') {
        continue;
      } else {
        adapted.push(act);
      }
    }
    return adapted;
  }
  function putRequestIdLedger(key, value) {
    if (requestIdLedger.has(key)) requestIdLedger.delete(key);
    requestIdLedger.set(key, value);
    if (requestIdLedgerCap > 0 && requestIdLedger.size > requestIdLedgerCap) {
      const oldest = requestIdLedger.keys().next().value;
      if (oldest !== undefined) requestIdLedger.delete(oldest);
    }
  }
  function parseToolOutputSafe(res) {
    try {
      if (typeof res?.output === 'string') return JSON.parse(res.output);
      if (Array.isArray(res?.output) && typeof res.output[0]?.text === 'string') return JSON.parse(res.output[0].text);
    } catch {}
    return null;
  }
  function markToolResultDeduplicated(res, requestId) {
    if (!res || typeof res !== 'object') return res;
    if (typeof res.output === 'string') {
      try {
        const parsed = JSON.parse(res.output);
        if (parsed && typeof parsed === 'object') {
          return { ...res, output: JSON.stringify({ ...parsed, deduplicated: true, requestId }, null, 2) };
        }
      } catch {}
    } else if (Array.isArray(res.output) && typeof res.output[0]?.text === 'string') {
      try {
        const parsed = JSON.parse(res.output[0].text);
        if (parsed && typeof parsed === 'object') {
          const next = [...res.output];
          next[0] = { ...next[0], text: JSON.stringify({ ...parsed, deduplicated: true, requestId }, null, 2) };
          return { ...res, output: next };
        }
      } catch {}
    }
    return res;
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
    // Default 'auto': use persistent rust-cua mcp for real binaries; keep CLI-only custom spawnProcess test stubs intact.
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

  function operatorTaskMatchesTakeover(entry, { isLocal, targetId = '' }) {
    if (!entry || entry.state === 'finished') return false;
    const key = canonicalKeyForTargetCheck({ isLocal, targetId });
    if (!key) return false;
    if (entry.takeoverTouchKeys instanceof Set && entry.takeoverTouchKeys.size > 0) {
      return entry.takeoverTouchKeys.has(key);
    }
    if (isLocal) return entry.touchesLocal === true;
    const cleanId = typeof targetId === 'string' ? targetId.trim() : '';
    const stripped = stripPrefixIgnoreCase(cleanId, 'remote:');
    const rawId = stripped !== null ? stripped : cleanId;
    return entry.remoteTargetIds?.has(rawId) === true;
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
              takeoverCancelRequested: false,
              cancelInFlight: null,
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
          takeoverCancelRequested: false,
          cancelInFlight: null,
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
        output: JSON.stringify(formatErrorPayload({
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

  async function cancelTrackedOperatorTask(entry, { reason = 'human_takeover', settings = activeSettings } = {}) {
    if (!entry) return { ok: true, confirmedCleanup: true, taskId: null };
    entry.takeoverCancelRequested = true;
    entry.takeoverCancelReason = reason;
    if (entry.cancelInFlight) {
      return entry.cancelInFlight;
    }

    const cancelPromise = (async () => {
      if (entry.state === 'admitting' && entry.admissionSettledPromise) {
        try {
          await entry.admissionSettledPromise;
        } catch {}
      }
      if (entry.preAdmissionFailed) {
        deleteTrackedOperatorEntry(entry);
        return { ok: true, confirmedCleanup: true, taskId: entry.taskId };
      }
      if (entry.state === 'finished' || activeOperatorTasks.get(entry.mapKey) !== entry) {
        const cleanupUnconfirmed = entry.lastReceipt?.blocker?.code === 'cleanup_unconfirmed';
        if (cleanupUnconfirmed) {
          return {
            ok: false,
            confirmedCleanup: false,
            taskId: entry.taskId,
            error: 'cleanup_unconfirmed',
            detail: entry.lastReceipt?.blocker?.detail || 'Operator task finished with unconfirmed cleanup.',
          };
        }
        return { ok: true, confirmedCleanup: true, taskId: entry.taskId, receipt: entry.lastReceipt || null };
      }

      const configuredRpcTimeoutMs = resolveOperatorRpcTimeoutMs(settings);
      const res = await cancelOperatorTaskUntilSettled({
        taskId: entry.taskId,
        protocolVersion: entry.protocolVersion === 2 ? 2 : 1,
        ipcEndpoint: entry.ipcEndpoint || resolveEffectiveIpcEndpoint(),
        configPath: entry.configPath || '',
        binaryPath: entry.binaryPath || settings?.cliBinaryPath || '',
        bridgeBinaryPath: activeDriverSelection?.binaryPath || settings?.bridgeBinaryPath || '',
        env,
        hostPlatform: platform,
        ...(homeDir !== undefined ? { homeDir } : {}),
        ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
        ...(configuredRpcTimeoutMs !== undefined ? { rpcTimeoutMs: configuredRpcTimeoutMs } : {}),
        onTaskView: (view) => updateTrackedOperatorTaskFromView(entry, view),
        mcpPool: resolveOperatorMcpPool(settings),
        ...(resolveCliSpawnProcess() ? { spawnProcess: resolveCliSpawnProcess() } : {}),
      });

      if (res.confirmedCleanup) {
        deleteTrackedOperatorEntry(entry);
        if (entry.followChild) {
          try { entry.followChild.kill(); } catch {}
          activeOperatorFollowChildren.delete(entry.followChild);
          entry.followChild = null;
        }
        return {
          ok: true,
          confirmedCleanup: true,
          taskId: entry.taskId,
          taskView: res.taskView || null,
          cancelResponse: res.cancelResponse || null,
          receipt: res.receipt || null,
        };
      }
      return {
        ok: false,
        confirmedCleanup: false,
        taskId: entry.taskId,
        error: res.requestError?.error || 'cancel_cleanup_unconfirmed',
        detail: res.requestError?.detail || `Failed to confirm cleanup for Operator task "${entry.taskId}".`,
      };
    })().finally(() => {
      entry.cancelInFlight = null;
    });

    entry.cancelInFlight = cancelPromise;
    return cancelPromise;
  }

  async function cancelTrackedOperatorTasksForTakeover({
    isLocal,
    targetId = '',
    reason = 'human_takeover',
    settings = activeSettings,
  } = {}) {
    if (!operatorSessionsCache.syncedOnce) {
      await ensureOperatorSessionsSynced({ settings, timeoutMs: 600 });
    }
    const matching = [];
    for (const entry of activeOperatorTasks.values()) {
      if (operatorTaskMatchesTakeover(entry, { isLocal, targetId })) {
        matching.push(entry);
      }
    }
    if (matching.length === 0) {
      return { ok: true, confirmedCleanup: true, cancelledTaskIds: [], errors: [] };
    }
    const outcomes = await Promise.all(
      matching.map((entry) => cancelTrackedOperatorTask(entry, { reason, settings })),
    );
    const cancelledTaskIds = [];
    const errors = [];
    for (const outcome of outcomes) {
      if (outcome.confirmedCleanup) {
        if (outcome.taskId) cancelledTaskIds.push(outcome.taskId);
      } else {
        errors.push({
          task_id: outcome.taskId,
          error: outcome.error || 'cancel_cleanup_unconfirmed',
          detail: outcome.detail || 'Operator task cleanup could not be confirmed.',
        });
      }
    }
    return {
      ok: errors.length === 0,
      confirmedCleanup: errors.length === 0,
      cancelledTaskIds,
      errors,
    };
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
  let ipcExecutionModeCache = { key: '', mode: null, at: 0 };
  const IPC_EXECUTION_MODE_CACHE_TTL_MS = 1_500;

  function emptyTargetsSnapshot(context = null) {
    const selId = (typeof selectedTargetId === 'string' && selectedTargetId.trim()) ? selectedTargetId.trim() : null;
    const primaryId = knownPrimaryMonitorId || null;
    const ledger = selId ? targetLedger.get(canonicalLedgerKey(selId, primaryId || 'local:monitor-0')) : null;
    const syntheticSelected = selId && ledger
      ? [{
          id: selId,
          providerId: isLocalTargetId(selId) ? 'local' : 'remote',
          kind: isLocalTargetId(selId) ? 'local_display' : 'remote_desktop',
          label: selId,
          online: false,
          verified: false,
          presence: 'unknown',
          connection: { phase: 'detached', generation: 0, transport: isLocalTargetId(selId) ? 'local' : 'remote', reason: 'unverified_cold' },
          takeoverActive: ledger.takeoverActive,
          controlledBy: ledger.controlledBy,
          acquiredBy: ledger.acquiredBy ?? null,
          takeoverReason: ledger.takeoverReason,
          dimensions: { width: 0, height: 0, scaleFactor: 1 },
        }]
      : [];
    return {
      freshness: 'cold',
      selectedTargetId: selId,
      primaryMonitorId: primaryId,
      emergencyLatched: emergencyState.latched,
      emergencyEpoch: emergencyState.epoch,
      virtualScreen: { x: 0, y: 0, width: 0, height: 0 },
      cursor: { x: 0, y: 0 },
      targets: syntheticSelected,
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
        acquiredBy: ledger.acquiredBy ?? null,
        takeoverReason: ledger.takeoverReason,
      };
    });
    const activeSel = (typeof selectedTargetId === 'string' && selectedTargetId.trim())
      ? selectedTargetId.trim()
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

  async function peekTargets({ context = null, maxAgeMs = 15_000, waitBudgetMs = 200, noSpawn = false } = {}) {
    await ensureSelectionLoaded(context);
    if (deviceRuntimeAdapter?.isMounted?.()) {
      if (!deviceRuntimeAdapter.isNativeTransport?.()) {
        const snap = await deviceRuntimeAdapter.snapshot({ signal: context?.signal });
        return recordRustSnapshot(snap);
      }
      const status = deviceRuntimeAdapter.getStatus?.();
      if (status?.endpoint) {
        const hasFreshCache = rustSnapshotCache.value !== null && (Date.now() - rustSnapshotCache.at) < maxAgeMs;
        if (hasFreshCache) {
          return rustSnapshotCache.value;
        }
        const flight = triggerBackgroundRustSnapshotRefresh(context?.signal);
        if (waitBudgetMs <= 0) {
          return rustSnapshotCache.value || emptyTargetsSnapshot(context);
        }
        try {
          const fresh = await raceTimeout(flight, waitBudgetMs, 'cua-devices peekTargets wait budget elapsed');
          if (fresh) return fresh;
        } catch {
          // Wait budget elapsed: fall back immediately to cached snapshot without blocking slot.
        }
        return rustSnapshotCache.value || emptyTargetsSnapshot(context);
      }
    }
    const hasCached = fastSummaryCache.value !== null;
    if (hasCached && Date.now() - fastSummaryCache.at < maxAgeMs) {
      return overlayLiveLedger(fastSummaryCache.value);
    }
    if (noSpawn) {
      return hasCached ? overlayLiveLedger(fastSummaryCache.value) : emptyTargetsSnapshot(context);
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
    const err = new Error('cua-kiki-bridge binary not found. The kiki-dive plugin ships built-in with Kiki, while the optional Rust cua-kiki-bridge binary must be downloaded separately. Install cua-kiki-bridge into PATH or ~/.kikidive/bin, set bridgeBinaryPath / KIKI_DIVE_BRIDGE_BIN / RUSTCUA_KIKI_BRIDGE_BIN, or switch driverBackend to "auto" or "legacy".');
    err.code = 'bridge_binary_not_found';
    if (Array.isArray(probe?.searched) && probe.searched.length > 0) {
      err.searchedCandidates = probe.searched.slice(0, 12);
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

    bumpLocalTakeoverEpoch(reason || 'driver_switch');
    if (previousDriver) {
      const ipcStopOnly = await driverUsesIpcStopOnly(previousDriver);
      const stopStages = [
        ['stop', () => (typeof previousDriver.stop === 'function' ? previousDriver.stop({ reason }) : undefined)],
        ...(!ipcStopOnly
          ? [['releaseAllInputs', () => (typeof previousDriver.releaseAllInputs === 'function' ? previousDriver.releaseAllInputs() : undefined)]]
          : []),
        ...(autoFallbackDriver && typeof autoFallbackDriver.releaseAllInputs === 'function'
          ? [['fallback.releaseAllInputs', () => autoFallbackDriver.releaseAllInputs()]]
          : []),
        ['dispose', () => (typeof previousDriver.dispose === 'function' ? previousDriver.dispose() : undefined)],
        ...(autoFallbackDriver
          ? [['fallback.dispose', () => disposeAutoFallbackDriver()]]
          : []),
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
        const nextIpcStopOnly = await driverUsesIpcStopOnly(nextDriver);
        if (!nextIpcStopOnly && typeof nextDriver.releaseAllInputs === 'function') {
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

  async function resolveDriverBackendMode(drv = driver, { signal = null } = {}) {
    if (!drv || typeof drv !== 'object') return null;
    if (typeof drv.getBackendMode === 'function') {
      const known = drv.getBackendMode();
      if (typeof known === 'string' && known.trim()) return known.trim().toLowerCase();
    }
    if (typeof drv.getReadyInfo === 'function') {
      try {
        const readyMode = drv.getReadyInfo()?.mode;
        if (typeof readyMode === 'string' && readyMode.trim()) return readyMode.trim().toLowerCase();
      } catch {
        // ignore
      }
    }
    if (isRustBridgeDriver(drv) && typeof drv.status === 'function') {
      try {
        const res = signal ? await drv.status({ signal }) : await drv.status();
        if (typeof res?.mode === 'string' && res.mode.trim()) {
          return res.mode.trim().toLowerCase();
        }
      } catch {
        // Never assume IPC mode when status fails.
      }
    }
    return null;
  }

  async function driverUsesIpcStopOnly(drv = driver, { signal = null } = {}) {
    if (!drv || typeof drv.stop !== 'function') return false;
    const mode = await resolveDriverBackendMode(drv, { signal });
    return mode === 'ipc';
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
      return readyInfo.capabilities.slice();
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

  function actionNeedsAutoFallback(act, rawCaps, target, { canUseBatch = false } = {}) {
    if (!act || typeof act !== 'object') return false;
    if (target?.kind === 'local-window') return true;
    const caps = Array.isArray(rawCaps) ? rawCaps : [];
    switch (act.kind) {
      case 'clipboard_get':
      case 'clipboard_set':
        return !caps.includes('clipboard');
      case 'hold_key':
        return !caps.includes('hold_key');
      case 'mouse_down':
      case 'mouse_up':
        // CoreAction v2 exposes mouseDown/mouseUp only inside executeBatch, never on single-step RPC.
        return !canUseBatch;
      case 'click': {
        const mods = act.modifiers;
        return Array.isArray(mods) ? mods.length > 0 : Boolean(mods);
      }
      case 'scroll':
        return Math.abs(Number(act.deltaX) || 0) > 0.001;
      case 'drag':
        return String(act.button || 'left').toLowerCase() !== 'left';
      case 'type':
        return String(act.mode || 'auto').toLowerCase() === 'clipboard' && !caps.includes('clipboard');
      default:
        return false;
    }
  }

  async function resolveIpcResidentExecutionMode(drv, settings, { signal = null } = {}) {
    const backendMode = await resolveDriverBackendMode(drv, { signal });
    if (backendMode !== 'ipc') return null;

    const readyInfo = typeof drv?.getReadyInfo === 'function'
      ? (() => { try { return drv.getReadyInfo(); } catch { return null; } })()
      : null;
    const inlineMode = readyInfo?.settings?.mode ?? readyInfo?.executionMode ?? null;
    if (typeof inlineMode === 'string' && inlineMode.trim()) {
      return inlineMode.trim().toLowerCase().replace(/-/g, '_');
    }

    const instanceInfo = (typeof drv?.getBackendInstance === 'function' ? drv.getBackendInstance() : null)
      || readyInfo?.instance
      || null;
    const effectiveEndpoint = (typeof bridgeIpcEndpoint === 'string' && bridgeIpcEndpoint.trim())
      ? bridgeIpcEndpoint.trim()
      : ((typeof env?.RUSTCUA_IPC_ENDPOINT === 'string' && env.RUSTCUA_IPC_ENDPOINT.trim())
          ? env.RUSTCUA_IPC_ENDPOINT.trim()
          : '');
    const instanceKey = instanceInfo
      ? `${instanceInfo.service_instance_id ?? instanceInfo.id ?? ''}:${instanceInfo.pid ?? ''}`
      : '';
    const cacheKey = `${effectiveEndpoint}|${instanceKey}`;
    const now = Date.now();
    if (ipcExecutionModeCache.key === cacheKey
      && ipcExecutionModeCache.mode !== null
      && now - ipcExecutionModeCache.at < IPC_EXECUTION_MODE_CACHE_TTL_MS) {
      return ipcExecutionModeCache.mode;
    }

    const res = await queryDiveDaemonStatus({
      ipcEndpoint: effectiveEndpoint,
      binaryPath: settings?.cliBinaryPath || '',
      bridgeBinaryPath: activeDriverSelection?.binaryPath || settings?.bridgeBinaryPath || '',
      env,
      hostPlatform: platform,
      ...(homeDir !== undefined ? { homeDir } : {}),
      ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
      signal,
      ...(cliSpawnProcess ? { spawnProcess: cliSpawnProcess } : (spawnProcess ? { spawnProcess } : {})),
    });
    if (res.ok && res.executionMode) {
      ipcExecutionModeCache = { key: cacheKey, mode: res.executionMode, at: Date.now() };
      return res.executionMode;
    }
    return null;
  }

  async function releaseInputsIfSupported(drv, { signal = null } = {}) {
    const ipcStopOnly = await driverUsesIpcStopOnly(drv, { signal });
    if (ipcStopOnly) {
      return { ok: true, skippedIpcUnsupported: true, error: null };
    }
    if (typeof drv?.releaseAllInputs !== 'function') {
      localCleanupConfirmed = false;
      return { ok: false, error: 'releaseAllInputs is unavailable on the local driver' };
    }
    try {
      const cleanupRes = signal
        ? await drv.releaseAllInputs({ signal })
        : await drv.releaseAllInputs();
      if (cleanupRes === false || (cleanupRes && typeof cleanupRes === 'object' && cleanupRes.ok === false)) {
        const msg = (cleanupRes && typeof cleanupRes === 'object' && (cleanupRes.error || cleanupRes.message))
          || (cleanupRes && typeof cleanupRes === 'object' && cleanupRes.code ? `releaseAllInputs failed (${cleanupRes.code})` : 'releaseAllInputs returned ok:false');
        localCleanupConfirmed = false;
        return { ok: false, error: msg };
      }
      return { ok: true, error: null };
    } catch (err) {
      localCleanupConfirmed = false;
      return { ok: false, error: err?.message || String(err) };
    }
  }

  function noteLocalLedgerKey(key) {
    if (typeof key === 'string' && key && isLocalTargetId(key)) {
      localLedgerKeys.add(key);
    }
  }

  function getActiveLocalTakeoverLedger() {
    for (const key of localLedgerKeys) {
      if (isLocalTargetId(key)) {
        const entry = targetLedger.get(key);
        if (entry?.takeoverActive) return entry;
      }
    }
    for (const [key, entry] of targetLedger) {
      if (entry?.takeoverActive && isLocalTargetId(key)) {
        return entry;
      }
    }
    return null;
  }

  function getActiveHumanLocalTakeoverLedger() {
    for (const key of localLedgerKeys) {
      if (isLocalTargetId(key)) {
        const entry = targetLedger.get(key);
        if (entry?.takeoverActive && entry.acquiredBy !== 'agent') return entry;
      }
    }
    for (const [key, entry] of targetLedger) {
      if (entry?.takeoverActive && entry.acquiredBy !== 'agent' && isLocalTargetId(key)) {
        return entry;
      }
    }
    return null;
  }

  function isAnyLocalTakeoverActive() {
    return Boolean(getActiveLocalTakeoverLedger());
  }

  function invalidateLocalObservationIds() {
    for (const [key, entry] of targetLedger) {
      if (!entry?.lastObservation) continue;
      if (isLocalTargetId(key)) {
        entry.lastObservation.observationId = null;
        entry.lastObservation.bridgeObservationId = null;
        entry.lastObservation.screenshotId = null;
        entry.lastObservation.sameFrameZoomAvailable = false;
        entry.lastObservation.generationId = null;
      }
    }
  }

  function bumpLocalTakeoverEpoch(reason = 'local_takeover') {
    localTakeoverEpoch += 1;
    invalidateLocalObservationIds();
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
    if (typeof targetId === 'string' && isLocalTargetId(targetId)) {
      keys.add(canonicalLedgerKey(targetId, primaryKey));
    }
    for (const key of localLedgerKeys) {
      if (typeof key === 'string' && isLocalTargetId(key)) keys.add(key);
    }
    for (const key of targetLedger.keys()) {
      if (typeof key === 'string' && isLocalTargetId(key)) keys.add(key);
    }
    const entries = [];
    for (const key of keys) {
      noteLocalLedgerKey(key);
      entries.push(getLedgerEntry(key));
    }
    if (preferredLedger && !entries.includes(preferredLedger)) entries.push(preferredLedger);
    return entries;
  }

  function markLocalTakeoverLocked({
    reason = 'Core session stopped',
    targetId = null,
    ledger = null,
    acquiredBy = 'human',
  } = {}) {
    const lockAtMs = Date.now();
    const entries = localLedgerEntriesForLock(targetId, ledger);
    const newlyLocked = !entries.some((entry) => entry.takeoverActive);
    const normalizedActor = acquiredBy === 'agent' ? 'agent' : 'human';
    for (const entry of entries) {
      entry.takeoverReason = entry.takeoverReason || reason;
      entry.takeoverActive = true;
      entry.controlledBy = 'human';
      if (!(entry.takeoverActive && entry.acquiredBy === 'human')) {
        entry.acquiredBy = normalizedActor;
      }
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
        acquiredBy: normalizedActor,
        reason: entries.find((entry) => entry.takeoverReason)?.takeoverReason || reason,
      });
    }
    return entries;
  }

  function localTakeoverSupersededResult(targetId, executed, results) {
    return {
      isError: true,
      output: JSON.stringify(formatErrorPayload({
        code: 'batch_superseded_by_takeover',
        targetId,
        executed,
        results,
        message: 'Action batch was superseded by a takeover/stop and cannot resume after handback.',
      }), null, 2),
    };
  }

  function localCleanupUnconfirmedResult(targetId, ledger) {
    return formatErrorPayload({
      code: 'takeover_cleanup_unconfirmed',
      message: 'Cannot dispatch human panel input while previous stop/cleanup is unconfirmed.',
      localLocked: true,
      cleanupConfirmed: false,
      targetId,
      takeoverActive: Boolean(ledger?.takeoverActive),
      controlledBy: ledger?.controlledBy || 'agent',
    });
  }

  function localCleanupUnconfirmedActResult(targetId) {
    return {
      isError: true,
      output: JSON.stringify(formatErrorPayload({
        code: 'takeover_cleanup_unconfirmed',
        targetId,
        localLocked: true,
        cleanupConfirmed: false,
        takeoverActive: true,
        controlledBy: 'human',
        executed: 0,
        results: [],
        message: `Action blocked on local target "${targetId}": previous stop/input-release cleanup is unconfirmed.`,
      }), null, 2),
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
    const settings = normalizeDiveSettings(rawSettings);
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

  async function stopLocalWriterForTakeover(drv, { reason, targetId, signal = null, settings = activeSettings } = {}) {
    const runId = ++localCleanupRunSeq;
    localCleanupInFlight += 1;
    localCleanupConfirmed = false;
    bumpLocalTakeoverEpoch(reason || 'human_takeover');
    let stopOk = true;
    let stopError = null;
    let cleanupOk = true;
    let cleanupError = null;
    let operatorCancelErrors = [];
    try {
      const ipcStopOnly = await driverUsesIpcStopOnly(drv, { signal });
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
      if (!ipcStopOnly) {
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
      }
      if (autoFallbackDriver && autoFallbackDriver !== drv && typeof autoFallbackDriver.releaseAllInputs === 'function') {
        try {
          const fallbackCleanup = signal
            ? await autoFallbackDriver.releaseAllInputs({ signal })
            : await autoFallbackDriver.releaseAllInputs();
          if (fallbackCleanup === false || (fallbackCleanup && typeof fallbackCleanup === 'object' && fallbackCleanup.ok === false)) {
            cleanupOk = false;
            cleanupError = cleanupError
              || (fallbackCleanup && typeof fallbackCleanup === 'object' && (fallbackCleanup.error || fallbackCleanup.message))
              || 'fallback releaseAllInputs returned ok:false';
          }
        } catch (err) {
          cleanupOk = false;
          cleanupError = cleanupError || err?.message || String(err);
        }
      }
      const opCancel = await cancelTrackedOperatorTasksForTakeover({
        isLocal: true,
        targetId: targetId || 'local:primary',
        reason: reason || 'human_takeover',
        settings,
      });
      if (!opCancel.confirmedCleanup) {
        cleanupOk = false;
        operatorCancelErrors = opCancel.errors;
        cleanupError = cleanupError || opCancel.errors[0]?.detail || 'Operator task cancellation cleanup unconfirmed.';
      }
      return { stopOk, stopError, cleanupOk, cleanupError, operatorCancelErrors };
    } finally {
      if (runId === localCleanupRunSeq && stopOk && cleanupOk) {
        localCleanupConfirmed = true;
      }
      localCleanupInFlight = Math.max(0, localCleanupInFlight - 1);
    }
  }

  async function ensureLocalDriverForSettings(rawSettings) {
    const settings = normalizeDiveSettings(rawSettings);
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
      if (activeDriverSelection.mode !== selection.mode) {
        activeDriverSelection = { ...activeDriverSelection, mode: selection.mode };
        fastSummaryCache.at = 0;
      }
      await syncCoexistenceToDriver(driver, settings);
      return driver;
    }
    await switchLocalDriverInternal(selection, { reason: selection.mode === 'auto' ? 'auto_bind' : 'settings_changed' });
    await syncCoexistenceToDriver(driver, settings);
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
    if (driver) {
      await syncCoexistenceToDriver(driver, nextSettings, { signal: options?.signal });
    }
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
        acquiredBy: null,
        takeoverReason: null,
        takeoverUpdatedAtMs: 0,
        lastObservation: null,
        lastSyntheticCursor: null,
        lastAction: null,
        lastTakeoverSignalError: null,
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
    const ledger = getLedgerEntry(rawTarget.id);
    const providerTakeover = Boolean(rawTarget.takeoverActive);
    const hasLocalAgentPause = Boolean(ledger.takeoverActive && ledger.acquiredBy === 'agent');
    if (providerTakeover) {
      // Any live takeover reported by the remote provider is authoritative human/external control
      // (agent pauses live only in Dive's ledger and never lock the remote provider as human).
      ledger.takeoverActive = true;
      ledger.controlledBy = 'human';
      ledger.acquiredBy = 'human';
    } else if (!hasLocalAgentPause && rawTarget.takeoverActive !== undefined) {
      ledger.takeoverActive = false;
      ledger.controlledBy = rawTarget.controlledBy || 'agent';
      ledger.acquiredBy = null;
    }
    const effectiveTakeover = Boolean(providerTakeover || ledger.takeoverActive);
    return {
      ...rawTarget,
      providerTakeoverActive: providerTakeover,
      takeoverActive: effectiveTakeover,
      controlledBy: effectiveTakeover ? 'human' : (rawTarget.controlledBy || ledger.controlledBy || 'agent'),
      acquiredBy: ledger.acquiredBy ?? null,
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
    noteLocalLedgerKey('local:primary');
    noteLocalLedgerKey(primaryId);
    const driverCapabilities = getDriverCapabilities(drv);
    const strictRustBridgeWindow = isRustBridgeDriver(drv) && !isAutoFallbackEnabled(drv);

    const localTargets = [];
    const primaryLedger = getLedgerEntry(primaryId);
    const activeColdStartLocalLock = getActiveLocalTakeoverLedger();
    if (activeColdStartLocalLock && !primaryLedger.takeoverActive) {
      primaryLedger.takeoverActive = true;
      primaryLedger.controlledBy = activeColdStartLocalLock.controlledBy || 'human';
      primaryLedger.acquiredBy = activeColdStartLocalLock.acquiredBy ?? null;
      primaryLedger.takeoverReason = activeColdStartLocalLock.takeoverReason ?? null;
      primaryLedger.takeoverUpdatedAtMs = activeColdStartLocalLock.takeoverUpdatedAtMs ?? Date.now();
    }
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
      takeoverActive: primaryLedger.takeoverActive,
      controlledBy: primaryLedger.controlledBy,
      acquiredBy: primaryLedger.acquiredBy ?? null,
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

      const ledger = getLedgerEntry(monId);
      if (activeColdStartLocalLock && !ledger.takeoverActive) {
        ledger.takeoverActive = true;
        ledger.controlledBy = activeColdStartLocalLock.controlledBy || 'human';
        ledger.acquiredBy = activeColdStartLocalLock.acquiredBy ?? null;
        ledger.takeoverReason = activeColdStartLocalLock.takeoverReason ?? null;
        ledger.takeoverUpdatedAtMs = activeColdStartLocalLock.takeoverUpdatedAtMs ?? Date.now();
      }
      noteLocalLedgerKey(monId);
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
        takeoverActive: ledger.takeoverActive,
        controlledBy: ledger.controlledBy,
        acquiredBy: ledger.acquiredBy ?? null,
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
        return overlayLiveLedger(fastSummaryCache.value);
      }
      if (ageMs < staleCacheTtlMs) {
        triggerBackgroundTargetRefresh(context);
        return overlayLiveLedger(fastSummaryCache.value);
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
        return overlayLiveLedger(fastSummaryCache.value);
      }
      if (ageMs < staleCacheTtlMs) {
        triggerBackgroundTargetRefresh(context);
        return overlayLiveLedger(fastSummaryCache.value);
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
            noteLocalLedgerKey(selectedTargetId);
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
    const priorSelectedId = (typeof selectedTargetId === 'string' && selectedTargetId.trim())
      ? selectedTargetId.trim()
      : null;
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
        const ledger = getLedgerEntry(wantedWindowId);
        ledger.lastObservation = null;
        ledger.lastSyntheticCursor = null;
      }
      pinnedWindows.set(wantedWindowId, meta);
      noteLocalLedgerKey(wantedWindowId);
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
      const ledgerKey = canonicalLedgerKey(target.id, localInv.primaryMonitorId);
      const ledger = getLedgerEntry(ledgerKey);
      return { target, ledger, inventory: localInv };
    }

    // Remote target path: query only the owning provider (or prefix-matched provider).
    let remoteLookup = await resolveRemoteTarget(wantedId, { context, signal, fast });
    if (!remoteLookup.target && fast) {
      remoteLookup = await resolveRemoteTarget(wantedId, { context, signal, fast: false });
    }
    if (remoteLookup.target) {
      const target = remoteLookup.target;
      const ledger = getLedgerEntry(target.id);
      return {
        target,
        ledger,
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
        const ledgerKey = canonicalLedgerKey(localTarget.id, localInv.primaryMonitorId);
        return { target: localTarget, ledger: getLedgerEntry(ledgerKey), inventory: localInv };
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
    const { _provider, providerTakeoverActive, ...publicTarget } = t;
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
    const rtState = await resolveActiveDeviceRuntime({ signal });
    if (rtState.active) {
      let resolvedTargetKey = requestedTargetId ? canonicalizeTargetKey(requestedTargetId) : '';
      if (!resolvedTargetKey) {
        const snap = await deviceRuntimeAdapter.snapshot({ signal }).catch(() => null);
        if (snap) recordRustSnapshot(snap);
        resolvedTargetKey = snap?.selected || snap?.records?.[0]?.key || selectedTargetId || 'local:primary';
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
        emergencyState.epoch = Number(transition.emergency_epoch || emergencyState.epoch);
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
          output: JSON.stringify({
            ok: true,
            driverBackend: 'cua-devices',
            targetId: resolvedTargetKey,
            takeoverActive: effectiveActive,
            controlledBy,
            acquiredBy: effectiveActive ? actor : null,
            reason: ctrl?.cause ?? (effectiveActive ? reason : null),
            epoch: Number(ctrl?.epoch ?? transition.revoked_epoch ?? 0),
            ...(ctrl ? { control: ctrl } : {}),
            transition,
          }, null, 2),
        };
      } catch (err) {
        const isUnknownDelivery = isUnknownDeliveryError(err);
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: isUnknownDelivery ? 'delivery_unknown_after_send' : (err?.code || 'takeover_failed'),
            targetId: resolvedTargetKey,
            ...(isUnknownDelivery ? { remoteRequestSent: true, deliveryStatus: 'unknown' } : {}),
            message: redactRuntimeMessage(err?.message || String(err)),
          }), null, 2),
        };
      }
    }
    const selectedLocalId = typeof selectedTargetId === 'string' && selectedTargetId.trim() ? selectedTargetId.trim() : '';
    const isLocalFastPath = requestedTargetId
      ? isLocalTargetId(requestedTargetId)
      : (!selectedLocalId || isLocalTargetId(selectedLocalId));

    const rejectLocalReleaseUntilCleanupConfirmed = async (drvForCleanup, targetIdForCleanup, ledgerForCleanup) => {
      if (localCleanupConfirmed) return null;
      const lockCleanupState = () => {
        markLocalTakeoverLocked({
          reason: 'Core session cleanup unconfirmed',
          targetId: targetIdForCleanup,
          ledger: ledgerForCleanup || null,
          acquiredBy: 'human',
        });
      };
      lockCleanupState();
      const retryRequested = args?.retryCleanup === true;
      if (!retryRequested || localCleanupInFlight > 0) {
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: 'takeover_cleanup_unconfirmed',
            localLocked: true,
            cleanupConfirmed: false,
            targetId: targetIdForCleanup,
            takeoverActive: true,
            controlledBy: 'human',
            message: `Cannot release Human Takeover on "${targetIdForCleanup}" while previous stop/input-release cleanup is unconfirmed. Retry cleanup from the trusted panel.`,
          }), null, 2),
        };
      }
      const retry = await stopLocalWriterForTakeover(drvForCleanup, {
        reason: 'retry_cleanup',
        targetId: targetIdForCleanup,
        signal,
        settings: normalizeDiveSettings(context?.settings ?? activeSettings),
      });
      if (!retry.stopOk || !retry.cleanupOk || !localCleanupConfirmed) {
        lockCleanupState();
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: 'takeover_cleanup_unconfirmed',
            localLocked: true,
            cleanupConfirmed: false,
            stopOk: retry.stopOk,
            stopError: retry.stopError,
            cleanupOk: retry.cleanupOk,
            cleanupError: retry.cleanupError,
            ...(retry.operatorCancelErrors?.length > 0 ? { operatorCancelErrors: retry.operatorCancelErrors } : {}),
            targetId: targetIdForCleanup,
            takeoverActive: true,
            controlledBy: 'human',
            message: `Retrying stop/input-release cleanup on "${targetIdForCleanup}" failed; local inputs remain locked until cleanup succeeds.`,
          }), null, 2),
        };
      }
      return null;
    };

    const clearLocalLedgers = (reportedTargetId, ledgers, releaseReason, { resumed = true } = {}) => {
      const releasedAtMs = Date.now();
      const releaseLedgers = new Set([...ledgers, ...localLedgerEntriesForLock(reportedTargetId)]);
      for (const entry of releaseLedgers) {
        entry.takeoverActive = false;
        entry.controlledBy = 'agent';
        entry.acquiredBy = null;
        entry.takeoverReason = null;
        entry.takeoverUpdatedAtMs = releasedAtMs;
        entry.lastSyntheticCursor = null;
      }
      bumpLocalTakeoverEpoch(releaseReason);
      fastSummaryCache.at = 0;
      broadcastStreamEvent({
        type: 'takeover',
        targetId: reportedTargetId,
        takeoverActive: false,
        controlledBy: 'agent',
        acquiredBy: null,
        reason: null,
      });
      return {
        output: JSON.stringify({
          ok: true,
          targetId: reportedTargetId,
          takeoverActive: false,
          controlledBy: 'agent',
          acquiredBy: null,
          reason: null,
          localLocked: isAnyLocalTakeoverActive(),
          resumed,
        }, null, 2),
      };
    };

    const resumeAndReleaseLocalLedgers = async (drv, reportedTargetId, ledgers, releaseReason) => {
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
        markLocalTakeoverLocked({ reason: lockReason, targetId: reportedTargetId, acquiredBy: 'human' });
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: 'takeover_resume_failed',
            localLocked: true,
            resumeError,
            targetId: reportedTargetId,
            takeoverActive: true,
            controlledBy: 'human',
            acquiredBy: 'human',
            message: `Failed to resume the local driver while releasing Human Takeover on "${reportedTargetId}": ${resumeError}`,
          }), null, 2),
        };
      }
      return clearLocalLedgers(reportedTargetId, ledgers, releaseReason, { resumed: true });
    };

    const checkLiveCoreStoppedForAgent = async (drv, reportedTargetId, actionVerb) => {
      if (typeof drv?.status !== 'function') return { stopped: false, errorResult: null, coreState: null };
      let statusResult;
      try {
        statusResult = signal ? await drv.status({ signal }) : await drv.status();
      } catch (statusError) {
        return {
          stopped: false,
          coreState: null,
          errorResult: {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              code: 'driver_status_failed',
              targetId: reportedTargetId,
              localLocked: isAnyLocalTakeoverActive(),
              message: `Cannot verify local core session status before ${actionVerb} on "${reportedTargetId}": ${statusError?.message || String(statusError)}`,
            }), null, 2),
          },
        };
      }
      if (!statusResult || typeof statusResult !== 'object' || statusResult.ok === false) {
        return {
          stopped: false,
          coreState: null,
          errorResult: {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              code: 'driver_status_failed',
              targetId: reportedTargetId,
              localLocked: isAnyLocalTakeoverActive(),
              message: `Cannot verify local core session status before ${actionVerb} on "${reportedTargetId}": ${statusResult?.message || statusResult?.error || 'driver status unavailable'}`,
            }), null, 2),
          },
        };
      }
      const coreState = extractCoreSessionState(statusResult);
      return { stopped: CORE_STOPPED_STATES.has(coreState), errorResult: null, coreState };
    };

    if (isLocalFastPath) {
      const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
      const primaryKey = knownPrimaryMonitorId || 'local:monitor-0';
      const reportedTargetId = requestedTargetId || selectedLocalId || 'local:primary';
      const targetKey = canonicalLedgerKey(reportedTargetId, primaryKey);
      const ledgerKeys = new Set([targetKey, primaryKey]);
      if (selectedLocalId && isLocalTargetId(selectedLocalId)) {
        ledgerKeys.add(canonicalLedgerKey(selectedLocalId, primaryKey));
      }
      const ledgers = [...new Set([...ledgerKeys].map((key) => {
        noteLocalLedgerKey(key);
        return getLedgerEntry(key);
      }).concat(localLedgerEntriesForLock(reportedTargetId)))];

      const drv = defaultLocalDriverForSettingsSync(settings);

      if (active) {
        if (!fromHumanPanel) {
          // Before recording an agent-initiated pause, inspect live core state so an
          // out-of-band human stop is never misclassified or downgraded as an agent pause.
          const liveCheck = await checkLiveCoreStoppedForAgent(drv, reportedTargetId, 'pausing control');
          if (liveCheck.errorResult) return liveCheck.errorResult;
          if (liveCheck.stopped) {
            markLocalTakeoverLocked({
              reason: reason || 'Core session stopped',
              targetId: reportedTargetId,
              acquiredBy: 'human',
            });
            return {
              output: JSON.stringify({
                ok: true,
                targetId: reportedTargetId,
                takeoverActive: true,
                controlledBy: 'human',
                acquiredBy: 'human',
                sessionState: liveCheck.coreState,
                reason: ledgers.find((entry) => entry.takeoverReason)?.takeoverReason || 'Core session stopped',
                localLocked: true,
              }, null, 2),
            };
          }

          const alreadyHumanLocked = ledgers.some((entry) => entry.takeoverActive && entry.acquiredBy !== 'agent')
            || Boolean(getActiveHumanLocalTakeoverLedger());
          const lockAtMs = Date.now();
          const effectiveAcquiredBy = alreadyHumanLocked ? 'human' : 'agent';
          for (const entry of ledgers) {
            entry.takeoverActive = true;
            entry.controlledBy = 'human';
            entry.acquiredBy = effectiveAcquiredBy;
            entry.takeoverReason = reason || entry.takeoverReason;
            entry.takeoverUpdatedAtMs = lockAtMs;
          }
          bumpLocalTakeoverEpoch(reason || 'agent_takeover');
          fastSummaryCache.at = 0;

          // Release any held inputs without calling drv.stop() so the core bridge stays
          // distinct from a human/out-of-band stop and never needs panel impersonation to resume.
          const releaseRes = await releaseInputsIfSupported(drv, { signal });
          let cleanupOk = releaseRes.ok;
          let cleanupError = releaseRes.error;
          if (autoFallbackDriver && autoFallbackDriver !== drv && typeof autoFallbackDriver.releaseAllInputs === 'function') {
            try {
              const fbRes = signal ? await autoFallbackDriver.releaseAllInputs({ signal }) : await autoFallbackDriver.releaseAllInputs();
              if (fbRes === false || (fbRes && typeof fbRes === 'object' && fbRes.ok === false)) {
                cleanupOk = false;
                cleanupError = cleanupError || fbRes?.error || fbRes?.message || 'fallback releaseAllInputs returned ok:false';
              }
            } catch (err) {
              cleanupOk = false;
              cleanupError = cleanupError || err?.message || String(err);
            }
          }
          const opCancel = await cancelTrackedOperatorTasksForTakeover({
            isLocal: true,
            targetId: reportedTargetId,
            reason: reason || 'agent_takeover',
            settings,
          });
          if (!opCancel.confirmedCleanup) {
            cleanupOk = false;
            cleanupError = cleanupError || opCancel.errors[0]?.detail || 'Operator task cancellation cleanup unconfirmed.';
            localCleanupConfirmed = false;
          }
          if (!cleanupOk) {
            return {
              isError: true,
              output: JSON.stringify(formatErrorPayload({
                code: 'takeover_cleanup_failed',
                localLocked: true,
                stopOk: true,
                cleanupOk: false,
                cleanupConfirmed: false,
                cleanupError,
                ...(opCancel.errors.length > 0 ? { operatorCancelErrors: opCancel.errors } : {}),
                targetId: reportedTargetId,
                takeoverActive: true,
                controlledBy: 'human',
                acquiredBy: effectiveAcquiredBy,
                reason,
                message: `Control is paused locally on "${reportedTargetId}", but releasing held inputs failed: ${cleanupError}`,
              }), null, 2),
            };
          }

          broadcastStreamEvent({
            type: 'takeover',
            targetId: reportedTargetId,
            takeoverActive: true,
            controlledBy: 'human',
            acquiredBy: effectiveAcquiredBy,
            reason,
          });
          return {
            output: JSON.stringify({
              ok: true,
              targetId: reportedTargetId,
              takeoverActive: true,
              controlledBy: 'human',
              acquiredBy: effectiveAcquiredBy,
              reason,
              localLocked: true,
            }, null, 2),
          };
        }

        // Trusted human panel takeover: authoritative human lock + stop local writer.
        const lockAtMs = Date.now();
        for (const entry of ledgers) {
          entry.takeoverActive = true;
          entry.controlledBy = 'human';
          entry.acquiredBy = 'human';
          entry.takeoverReason = reason || entry.takeoverReason;
          entry.takeoverUpdatedAtMs = lockAtMs;
        }
        fastSummaryCache.at = 0;
        const cleanup = await stopLocalWriterForTakeover(drv, {
          reason: reason || 'human_takeover',
          targetId: reportedTargetId,
          signal,
          settings,
        });
        if (!cleanup.stopOk || !cleanup.cleanupOk) {
          const code = !cleanup.stopOk ? 'takeover_stop_failed' : 'takeover_cleanup_failed';
          return {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              code,
              localLocked: true,
              stopOk: cleanup.stopOk,
              stopError: cleanup.stopError,
              cleanupOk: cleanup.cleanupOk,
              cleanupConfirmed: false,
              cleanupError: cleanup.cleanupError,
              ...(cleanup.operatorCancelErrors?.length > 0 ? { operatorCancelErrors: cleanup.operatorCancelErrors } : {}),
              targetId: reportedTargetId,
              takeoverActive: true,
              controlledBy: 'human',
              acquiredBy: 'human',
              reason,
              message: !cleanup.stopOk
                ? `Human Takeover is locked locally on "${reportedTargetId}", but stopping the local driver failed: ${cleanup.stopError}`
                : `Human Takeover is locked locally on "${reportedTargetId}", but releasing held inputs or cancelling active Operator tasks failed: ${cleanup.cleanupError}`,
            }), null, 2),
          };
        }
        broadcastStreamEvent({
          type: 'takeover',
          targetId: reportedTargetId,
          takeoverActive: true,
          controlledBy: 'human',
          acquiredBy: 'human',
          reason,
        });
        return {
          output: JSON.stringify({
            ok: true,
            targetId: reportedTargetId,
            takeoverActive: true,
            controlledBy: 'human',
            acquiredBy: 'human',
            reason,
            localLocked: true,
          }, null, 2),
        };
      }

      const releaseCleanupFailure = await rejectLocalReleaseUntilCleanupConfirmed(
        drv,
        reportedTargetId,
        ledgers[0] || getLedgerEntry(targetKey),
      );
      if (releaseCleanupFailure) return releaseCleanupFailure;

      const humanLockedEntry = ledgers.find((entry) => entry.takeoverActive && entry.acquiredBy !== 'agent')
        || getActiveHumanLocalTakeoverLedger();
      const agentLockedEntry = !humanLockedEntry
        ? (ledgers.find((entry) => entry.takeoverActive && entry.acquiredBy === 'agent')
          || (() => {
            const activeEntry = getActiveLocalTakeoverLedger();
            return activeEntry?.acquiredBy === 'agent' ? activeEntry : null;
          })())
        : null;

      if (!fromHumanPanel && humanLockedEntry) {
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: 'human_takeover_active',
            targetId: reportedTargetId,
            takeoverActive: true,
            controlledBy: 'human',
            acquiredBy: 'human',
            localLocked: true,
            reason: humanLockedEntry?.takeoverReason || 'Human Takeover is active on this target.',
            message: `Cannot release Human Takeover on "${reportedTargetId}" from an agent tool while held by the user. Ask the user to hand back control from the Preview Panel.`,
          }), null, 2),
        };
      }

      if (!fromHumanPanel) {
        // Always check live core state before releasing even an agent-owned pause so an
        // out-of-band core stop is never bypassed or unlocked via panel impersonation.
        const liveCheck = await checkLiveCoreStoppedForAgent(drv, reportedTargetId, 'releasing Human Takeover');
        if (liveCheck.errorResult) return liveCheck.errorResult;
        if (liveCheck.stopped) {
          markLocalTakeoverLocked({ reason: 'Core session stopped', targetId: reportedTargetId, acquiredBy: 'human' });
          return {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              code: 'human_takeover_active',
              targetId: reportedTargetId,
              takeoverActive: true,
              controlledBy: 'human',
              acquiredBy: 'human',
              localLocked: true,
              reason: 'Core session stopped',
              sessionState: liveCheck.coreState,
              message: `Cannot release Human Takeover on "${reportedTargetId}" from an agent tool while the core session is ${liveCheck.coreState}. Ask the user to hand back control from the Preview Panel.`,
            }), null, 2),
          };
        }
        if (agentLockedEntry) {
          // Symmetric release of Dive's own agent pause without calling drv.resume({ fromHumanPanel: true }).
          return clearLocalLedgers(reportedTargetId, ledgers, 'agent_takeover_released', { resumed: true });
        }
        return {
          output: JSON.stringify({
            ok: true,
            targetId: reportedTargetId,
            takeoverActive: false,
            controlledBy: 'agent',
            acquiredBy: null,
            reason: null,
            localLocked: isAnyLocalTakeoverActive(),
            resumed: false,
          }, null, 2),
        };
      }

      return resumeAndReleaseLocalLedgers(drv, reportedTargetId, ledgers, 'human_takeover_released');
    }

    let resolved;
    try {
      resolved = await resolveActiveTarget(requestedTargetId, { context, signal });
    } catch (resolveError) {
      return {
        isError: true,
        output: JSON.stringify(formatErrorPayload({
          code: resolveError?.code || 'target_not_found',
          message: resolveError?.message || String(resolveError),
          targetId: resolveError?.targetId || requestedTargetId || selectedTargetId || null,
          ...(resolveError?.frozenSelectedTargetId ? { frozenSelectedTargetId: resolveError.frozenSelectedTargetId } : {}),
        }), null, 2),
      };
    }
    const { target, ledger } = resolved;
    const providerLiveHumanLocked = Boolean(target.providerTakeoverActive);
    const isAgentOwnedLock = Boolean(ledger.takeoverActive && ledger.acquiredBy === 'agent' && !providerLiveHumanLocked);
    const currentlyHumanLocked = Boolean(
      providerLiveHumanLocked
      || (ledger.takeoverActive && ledger.acquiredBy !== 'agent'),
    );

    if (!target._provider && !active) {
      const releaseCleanupFailure = await rejectLocalReleaseUntilCleanupConfirmed(getDriver(), target.id, ledger);
      if (releaseCleanupFailure) return releaseCleanupFailure;
    }

    if (!fromHumanPanel && !active && currentlyHumanLocked) {
      ledger.takeoverActive = true;
      ledger.controlledBy = 'human';
      ledger.acquiredBy = 'human';
      return {
        isError: true,
        output: JSON.stringify(formatErrorPayload({
          code: 'human_takeover_active',
          targetId: target.id,
          takeoverActive: true,
          controlledBy: 'human',
          acquiredBy: 'human',
          reason: ledger.takeoverReason || 'Human Takeover is active on this target.',
          localLocked: isAnyLocalTakeoverActive(),
          message: `Cannot release Human Takeover on "${target.id}" from an agent tool while held by the user. Ask the user to hand back control from the Preview Panel.`,
        }), null, 2),
      };
    }

    if (target._provider) {
      if (!fromHumanPanel) {
        // Agent-initiated pause/resume on a remote target lives strictly in Dive's ledger
        // and NEVER sends fromHumanPanel:true or locks the remote provider as human.
        if (active) {
          const alreadyHuman = Boolean(providerLiveHumanLocked || (ledger.takeoverActive && ledger.acquiredBy !== 'agent'));
          ledger.takeoverActive = true;
          ledger.controlledBy = 'human';
          ledger.acquiredBy = alreadyHuman ? 'human' : 'agent';
          ledger.takeoverReason = reason || ledger.takeoverReason;
          ledger.takeoverUpdatedAtMs = Date.now();
          fastSummaryCache.at = 0;
          const remoteAgentOpCancel = await cancelTrackedOperatorTasksForTakeover({
            isLocal: false,
            targetId: target.id,
            reason: reason || 'agent_takeover',
            settings: normalizeDiveSettings(context?.settings ?? activeSettings),
          });
          if (!remoteAgentOpCancel.confirmedCleanup) {
            return {
              isError: true,
              output: JSON.stringify(formatErrorPayload({
                code: 'takeover_cleanup_failed',
                targetId: target.id,
                takeoverActive: true,
                controlledBy: 'human',
                acquiredBy: ledger.acquiredBy,
                cleanupOk: false,
                cleanupConfirmed: false,
                operatorCancelErrors: remoteAgentOpCancel.errors,
                localLocked: isAnyLocalTakeoverActive(),
                message: `Control is paused on "${target.id}", but cancelling active Operator tasks failed: ${remoteAgentOpCancel.errors[0]?.detail || 'cleanup unconfirmed'}`,
              }), null, 2),
            };
          }
        } else {
          // currentlyHumanLocked was already checked above against live providerTakeoverActive.
          const wasAgentPaused = isAgentOwnedLock;
          ledger.takeoverActive = false;
          ledger.controlledBy = 'agent';
          ledger.acquiredBy = null;
          ledger.takeoverReason = null;
          ledger.takeoverUpdatedAtMs = Date.now();
          fastSummaryCache.at = 0;
          broadcastStreamEvent({
            type: 'takeover',
            targetId: target.id,
            takeoverActive: false,
            controlledBy: 'agent',
            acquiredBy: null,
            reason: null,
          });
          return {
            output: JSON.stringify({
              ok: true,
              targetId: target.id,
              takeoverActive: false,
              controlledBy: 'agent',
              acquiredBy: null,
              reason: null,
              localLocked: isAnyLocalTakeoverActive(),
              resumed: wasAgentPaused,
            }, null, 2),
          };
        }
      } else {
        // Trusted human panel request: forward authentic panel identity to remote provider.
        let remoteRes;
        try {
          remoteRes = await setProviderTakeover(target._provider, {
            targetId: target.id,
            active,
            holder: active ? 'human' : 'agent',
            reason: reason || undefined,
          }, { signal, fromHumanPanel: true });
        } catch (err) {
          return {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              code: err?.code || 'provider_takeover_failed',
              message: err?.message || 'Remote provider takeover update failed.',
              targetId: target.id,
              takeoverActive: ledger.takeoverActive,
              controlledBy: ledger.controlledBy,
              localLocked: isAnyLocalTakeoverActive(),
            }), null, 2),
          };
        }
        if (remoteRes?.ok === false && remoteRes?.code === 'human_takeover_active') {
          ledger.takeoverActive = true;
          ledger.controlledBy = 'human';
          ledger.acquiredBy = 'human';
          return {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              ...remoteRes,
              code: 'human_takeover_active',
              message: remoteRes.message || remoteRes.error || 'Human Takeover is active on this target.',
              localLocked: isAnyLocalTakeoverActive(),
            }), null, 2),
          };
        }
        if (!remoteRes || remoteRes.ok === false) {
          return {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              ...(remoteRes && typeof remoteRes === 'object' ? remoteRes : {}),
              code: remoteRes?.code || 'provider_takeover_failed',
              message: remoteRes?.message || remoteRes?.error || 'Remote provider takeover update failed.',
              targetId: target.id,
              takeoverActive: ledger.takeoverActive,
              controlledBy: ledger.controlledBy,
              localLocked: isAnyLocalTakeoverActive(),
            }), null, 2),
          };
        }
        ledger.takeoverActive = Boolean(remoteRes?.takeoverActive ?? active);
        ledger.controlledBy = remoteRes?.controlledBy || (ledger.takeoverActive ? 'human' : 'agent');
        ledger.acquiredBy = ledger.takeoverActive ? 'human' : null;
        fastSummaryCache.at = 0;
        if (active) {
          const remotePanelOpCancel = await cancelTrackedOperatorTasksForTakeover({
            isLocal: false,
            targetId: target.id,
            reason: reason || 'human_takeover',
            settings: normalizeDiveSettings(context?.settings ?? activeSettings),
          });
          if (!remotePanelOpCancel.confirmedCleanup) {
            ledger.takeoverActive = true;
            ledger.controlledBy = 'human';
            ledger.acquiredBy = 'human';
            return {
              isError: true,
              output: JSON.stringify(formatErrorPayload({
                code: 'takeover_cleanup_failed',
                targetId: target.id,
                takeoverActive: true,
                controlledBy: 'human',
                acquiredBy: 'human',
                cleanupOk: false,
                cleanupConfirmed: false,
                operatorCancelErrors: remotePanelOpCancel.errors,
                localLocked: isAnyLocalTakeoverActive(),
                message: `Human Takeover is locked on "${target.id}", but cancelling active Operator tasks failed: ${remotePanelOpCancel.errors[0]?.detail || 'cleanup unconfirmed'}`,
              }), null, 2),
            };
          }
        }
      }
    } else if (active) {
      if (!fromHumanPanel) {
        const drv = getDriver();
        const liveCheck = await checkLiveCoreStoppedForAgent(drv, target.id, 'pausing control');
        if (liveCheck.errorResult) return liveCheck.errorResult;
        const alreadyHuman = liveCheck.stopped || (ledger.takeoverActive && ledger.acquiredBy !== 'agent');
        ledger.takeoverActive = true;
        ledger.controlledBy = 'human';
        ledger.acquiredBy = alreadyHuman ? 'human' : 'agent';
        ledger.takeoverReason = reason || ledger.takeoverReason;
        ledger.takeoverUpdatedAtMs = Date.now();
        bumpLocalTakeoverEpoch(reason || 'agent_takeover');
        fastSummaryCache.at = 0;
        if (!liveCheck.stopped) {
          const releaseRes = await releaseInputsIfSupported(drv, { signal });
          const opCancel = await cancelTrackedOperatorTasksForTakeover({
            isLocal: true,
            targetId: target.id,
            reason: reason || 'agent_takeover',
            settings: normalizeDiveSettings(context?.settings ?? activeSettings),
          });
          if (!opCancel.confirmedCleanup) {
            localCleanupConfirmed = false;
          }
          if (!releaseRes.ok || !opCancel.confirmedCleanup) {
            const errMsg = releaseRes.error || opCancel.errors[0]?.detail || 'cleanup unconfirmed';
            return {
              isError: true,
              output: JSON.stringify(formatErrorPayload({
                code: 'takeover_cleanup_failed',
                localLocked: isAnyLocalTakeoverActive(),
                stopOk: true,
                cleanupOk: false,
                cleanupConfirmed: false,
                cleanupError: errMsg,
                ...(opCancel.errors.length > 0 ? { operatorCancelErrors: opCancel.errors } : {}),
                targetId: target.id,
                takeoverActive: true,
                controlledBy: 'human',
                acquiredBy: ledger.acquiredBy,
                reason,
                message: `Control is paused on "${target.id}", but releasing held inputs failed: ${errMsg}`,
              }), null, 2),
            };
          }
        }
      } else {
        ledger.takeoverActive = true;
        ledger.controlledBy = 'human';
        ledger.acquiredBy = 'human';
        ledger.takeoverReason = reason;
        ledger.takeoverUpdatedAtMs = Date.now();
        fastSummaryCache.at = 0;
        const cleanup = await stopLocalWriterForTakeover(getDriver(), {
          reason: reason || 'human_takeover',
          targetId: target.id,
          signal,
          settings: normalizeDiveSettings(context?.settings ?? activeSettings),
        });
        if (!cleanup.stopOk || !cleanup.cleanupOk) {
          return {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              code: !cleanup.stopOk ? 'takeover_stop_failed' : 'takeover_cleanup_failed',
              localLocked: isAnyLocalTakeoverActive(),
              stopOk: cleanup.stopOk,
              stopError: cleanup.stopError,
              cleanupOk: cleanup.cleanupOk,
              cleanupConfirmed: false,
              cleanupError: cleanup.cleanupError,
              ...(cleanup.operatorCancelErrors?.length > 0 ? { operatorCancelErrors: cleanup.operatorCancelErrors } : {}),
              targetId: target.id,
              takeoverActive: true,
              controlledBy: 'human',
              acquiredBy: ledger.acquiredBy,
              reason,
              message: !cleanup.stopOk
                ? `Takeover locked on "${target.id}", but stopping the local driver failed: ${cleanup.stopError}`
                : `Takeover locked on "${target.id}", but releasing held inputs or cancelling active Operator tasks failed: ${cleanup.cleanupError}`,
            }), null, 2),
          };
        }
      }
    } else if (!fromHumanPanel) {
      const drv = getDriver();
      const liveCheck = await checkLiveCoreStoppedForAgent(drv, target.id, 'releasing Human Takeover');
      if (liveCheck.errorResult) return liveCheck.errorResult;
      if (liveCheck.stopped) {
        markLocalTakeoverLocked({ reason: 'Core session stopped', targetId: target.id, ledger, acquiredBy: 'human' });
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: 'human_takeover_active',
            targetId: target.id,
            takeoverActive: true,
            controlledBy: 'human',
            acquiredBy: 'human',
            localLocked: true,
            reason: 'Core session stopped',
            sessionState: liveCheck.coreState,
            message: `Cannot release Human Takeover on "${target.id}" from an agent tool while the core session is ${liveCheck.coreState}. Ask the user to hand back control from the Preview Panel.`,
          }), null, 2),
        };
      }
      return clearLocalLedgers(target.id, [ledger], 'agent_takeover_released', { resumed: isAgentOwnedLock });
    } else {
      return resumeAndReleaseLocalLedgers(getDriver(), target.id, [ledger], 'human_takeover_released');
    }
    ledger.takeoverReason = active ? reason : null;
    ledger.takeoverUpdatedAtMs = Date.now();

    broadcastStreamEvent({
      type: 'takeover',
      targetId: target.id,
      takeoverActive: ledger.takeoverActive,
      controlledBy: ledger.controlledBy,
      acquiredBy: ledger.acquiredBy ?? null,
      reason: ledger.takeoverReason,
    });

    return {
      output: JSON.stringify({
        ok: true,
        targetId: target.id,
        takeoverActive: ledger.takeoverActive,
        controlledBy: ledger.controlledBy,
        acquiredBy: ledger.acquiredBy ?? null,
        reason: ledger.takeoverReason,
        localLocked: isAnyLocalTakeoverActive(),
      }, null, 2),
    };
  }

  async function executeTargetsTool(args = {}, context = {}) {
    const action = args?.action || 'list';
    const requestId = typeof args?.requestId === 'string' ? args.requestId.trim() : '';
    const isMutatingTargetAction = ['pair', 'connect', 'disconnect', 'reconnect', 'forget', 'bind', 'open_client', 'select', 'takeover'].includes(action);
    const rtState = isMutatingTargetAction && requestId
      ? await resolveActiveDeviceRuntime({ signal: context?.signal })
      : null;
    if (requestId && isMutatingTargetAction && !rtState?.active) {
      const owner = typeof context?.ownerId === 'string' && context.ownerId.trim()
        ? context.ownerId.trim()
        : (typeof context?.sessionId === 'string' && context.sessionId.trim() ? context.sessionId.trim() : 'agent');
      const dedupKey = `${owner}:targets:${action}:${requestId}`;
      const digest = createHash('sha256').update(JSON.stringify({
        action,
        targetId: args?.targetId ?? null,
        takeoverActive: args?.takeoverActive ?? null,
        address: args?.address ?? null,
        sshHost: args?.sshHost ?? null,
        sessionId: args?.sessionId ?? null,
      })).digest('hex');
      const existing = requestIdLedger.get(dedupKey);
      if (existing) {
        if (existing.digest !== digest) {
          return {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              code: 'call_id_payload_mismatch',
              requestId,
              message: `Duplicate requestId "${requestId}" supplied with mismatched dive_targets payload.`,
            }), null, 2),
          };
        }
        const settled = existing.promise ? await existing.promise : existing.result;
        return markToolResultDeduplicated(settled, requestId);
      }
      const entry = { digest, promise: null, result: null };
      const runPromise = (async () => {
        try {
          const res = await executeTargetsToolInternal(args, context);
          if (!res?.isError) {
            entry.result = res;
          } else {
            requestIdLedger.delete(dedupKey);
          }
          return res;
        } catch (err) {
          requestIdLedger.delete(dedupKey);
          throw err;
        } finally {
          entry.promise = null;
        }
      })();
      entry.promise = runPromise;
      putRequestIdLedger(dedupKey, entry);
      return runPromise;
    }
    return executeTargetsToolInternal(args, context);
  }

  async function executeTargetsToolInternal(args = {}, context = {}) {
    const action = args?.action || 'list';
    const signal = context?.signal;

    if (action === 'list' || action === 'refresh') {
      const rtState = await resolveActiveDeviceRuntime({ signal, forceProbe: action === 'refresh' });
      if (rtState.active) {
        try {
          if (action === 'refresh') {
            await deviceRuntimeAdapter.lifecycle({
              op: 'refresh',
              target: args?.targetId || '',
              owner: resolveCallOwner(context, 'kiki-dive'),
              callId: resolveCallId(args?.requestId, 'refresh'),
              signal,
            });
          }
          const snap = await deviceRuntimeAdapter.snapshot({ signal });
          const inv = recordRustSnapshot(snap);
          return {
            output: JSON.stringify({
              ok: true,
              driverBackend: 'cua-devices',
              rustBridgeAvailable: true,
              ...(getDeviceRuntimeDiagnostics() ? { deviceRuntime: getDeviceRuntimeDiagnostics() } : {}),
              runtimeInstance: inv.runtimeInstance,
              rev: inv.rev,
              freshness: inv.freshness,
              emergencyLatched: inv.emergencyLatched,
              emergencyEpoch: inv.emergencyEpoch,
              selectedTargetId: inv.selectedTargetId,
              targets: inv.targets,
              providers: [],
            }, null, 2),
          };
        } catch (err) {
          const isUnknownDelivery = isUnknownDeliveryError(err);
          return {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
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
        const inv = hasCached ? overlayLiveLedger(fastSummaryCache.value) : emptyTargetsSnapshot(context);
        const listedTargets = inv.targets.map(stripInternalTargetFields);
        const freshness = hasCached
          ? ((Date.now() - fastSummaryCache.at < fastCacheTtlMs) ? 'fresh' : 'stale')
          : 'cold';
        return {
          output: JSON.stringify({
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
        output: JSON.stringify({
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
      const rtState = await resolveActiveDeviceRuntime({ signal, forceProbe: true });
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
              output: JSON.stringify(formatErrorPayload({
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
            output: JSON.stringify({ ok: true, status: receipt.status, receipt }, null, 2),
          };
        } catch (err) {
          const isUnknownDelivery = isUnknownDeliveryError(err);
          return {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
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
        output: JSON.stringify(formatErrorPayload({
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
          output: JSON.stringify(formatErrorPayload({
            code: 'missing_target_id',
            message: 'select requires targetId',
          }), null, 2),
        };
      }
      const rtState = await resolveActiveDeviceRuntime({ signal });
      if (rtState.active) {
        const canonical = canonicalizeTargetKey(targetId);
        let receipt;
        try {
          receipt = await deviceRuntimeAdapter.lifecycle({
            target: canonical,
            op: 'select',
            owner: resolveCallOwner(context, 'kiki-dive'),
            callId: resolveCallId(args?.requestId, 'select'),
            signal,
          });
        } catch (err) {
          const isUnknownDelivery = isUnknownDeliveryError(err);
          return {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              code: isUnknownDelivery ? 'delivery_unknown_after_send' : (err?.code || 'select_failed'),
              action: 'select',
              targetId: canonical,
              ...(isUnknownDelivery ? { remoteRequestSent: true, deliveryStatus: 'unknown' } : {}),
              message: redactRuntimeMessage(err?.message || String(err)),
            }), null, 2),
          };
        }
        if (isLifecycleReceiptFailure(receipt)) {
          if (typeof receipt.error_message === 'string') {
            receipt.error_message = redactRuntimeMessage(receipt.error_message);
          }
          return {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              code: receipt.error_code || `lifecycle_${receipt.status}`,
              status: receipt.status,
              targetId: canonical,
              message: redactRuntimeMessage(receipt.error_message || `Select "${canonical}" ended with status "${receipt.status}".`),
              receipt,
            }), null, 2),
          };
        }
        selectedTargetId = canonical;
        broadcastStreamEvent({ type: 'selected', selectedTargetId: canonical });
        return {
          output: JSON.stringify({ ok: true, selectedTargetId: canonical, receipt }, null, 2),
        };
      }
      const fastSelect = Boolean(args?.fast);
      let target;
      try {
        ({ target } = await resolveActiveTarget(targetId, { context, signal, fast: fastSelect }));
      } catch (resolveError) {
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: resolveError?.code || 'target_not_found',
            message: resolveError?.message || String(resolveError),
            targetId: resolveError?.targetId || targetId,
            ...(resolveError?.frozenSelectedTargetId ? { frozenSelectedTargetId: resolveError.frozenSelectedTargetId } : {}),
          }), null, 2),
        };
      }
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

    return {
      isError: true,
      output: JSON.stringify(formatErrorPayload({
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

    const rtState = await resolveActiveDeviceRuntime({ signal });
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
        signal,
        recordObservation,
      });
    }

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
      const targetLogicalSize = {
        width: target.dimensions?.width || 1920,
        height: target.dimensions?.height || 1080,
      };
      const validatedRemoteZoom = zoom
        ? resolveZoomCropBounds(zoom, {
            coordinateMode: mode,
            logicalSize: targetLogicalSize,
            lastObservation: ledger.lastObservation,
          })
        : null;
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
      if (obs.takeoverActive !== undefined) {
        const providerTakeover = Boolean(obs.takeoverActive);
        if (providerTakeover) {
          ledger.takeoverActive = true;
          ledger.controlledBy = 'human';
          ledger.acquiredBy = 'human';
        } else if (ledger.acquiredBy !== 'agent') {
          ledger.takeoverActive = false;
          ledger.controlledBy = obs.controlledBy || 'agent';
          ledger.acquiredBy = null;
        }
      }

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
        ledger.lastObservation = {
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
        ...(validatedRemoteZoom?.clamped
          ? { clamped: true, zoomClamped: true, requestedBounds: validatedRemoteZoom.requestedBounds }
          : {}),
        cursor: obs.cursor || null,
        foregroundWindow: normalizedFg,
        takeoverActive: ledger.takeoverActive,
        controlledBy: ledger.controlledBy,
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
    const resolvedZoom = zoom
      ? resolveZoomCropBounds(zoom, {
          coordinateMode: mode,
          logicalSize,
          lastObservation: ledger.lastObservation,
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
    const lastObservation = ledger.lastObservation || null;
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
    try {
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
    } catch (captureError) {
      if (isSessionBlockedCaptureError(captureError)) {
        const lockedEntry = ledger.takeoverActive ? ledger : getActiveLocalTakeoverLedger();
        const reason = lockedEntry?.takeoverReason
          || stripDesktopErrorPrefix(captureError?.message)
          || 'Local session is paused under Human Takeover.';
        const takeoverErr = new Error(
          `Observation blocked on "${target.id}": Human Takeover is active (${reason}). Release takeover via dive_targets({ action: "takeover", takeoverActive: false }) if acquired by the agent, or hand back control from Dive Preview.`,
        );
        takeoverErr.code = 'human_takeover_active';
        takeoverErr.takeoverActive = true;
        takeoverErr.controlledBy = 'human';
        takeoverErr.reason = reason;
        takeoverErr.cause = captureError;
        throw takeoverErr;
      }
      throw captureError;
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
    const effectiveTakeoverActive = Boolean(ledger.takeoverActive || isAnyLocalTakeoverActive());
    const effectiveControlledBy = effectiveTakeoverActive ? 'human' : (ledger.controlledBy || 'agent');

    if (recordObservation) {
      const observedGenerationId = (typeof primaryLocalDriver?.getReadyInfo === 'function')
        ? (primaryLocalDriver.getReadyInfo()?.session?.generation_id ?? null)
        : null;
      ledger.lastObservation = {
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
      logicalSize: resolvedLogicalSize,
      targetOrigin: resolvedTargetOrigin,
      cropBounds: rawShot.cropBounds || cropBounds || null,
      ...(resolvedZoom?.clamped
        ? { clamped: true, zoomClamped: true, requestedBounds: resolvedZoom.requestedBounds }
        : {}),
      cursor: resolvedCursor,
      foregroundWindow: normalizedForeground,
      takeoverActive: effectiveTakeoverActive,
      controlledBy: effectiveControlledBy,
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
        output: JSON.stringify(formatErrorPayload({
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

  async function checkLocalTakeoverGuard({ target, ledger, settings, executedCount, signal }) {
    const drv = getDriver();
    if (ledger.takeoverActive) {
      const cleanup = await releaseInputsIfSupported(drv, { signal });
      const cleanupError = cleanup.ok ? null : cleanup.error;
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

    if (ledger.lastSyntheticCursor && settings.autoYield) {
      const thresholdPx = Number.isFinite(Number(settings.effectiveTakeoverThresholdPx))
        ? Math.max(0, Number(settings.effectiveTakeoverThresholdPx))
        : 48;
      const cur = await drv.getCursorPos({ signal });
      const dist = Math.hypot(cur.x - ledger.lastSyntheticCursor.screenX, cur.y - ledger.lastSyntheticCursor.screenY);
      if (dist > thresholdPx) {
        ledger.takeoverActive = true;
        ledger.controlledBy = 'human';
        ledger.acquiredBy = 'human';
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
    const requestId = typeof args?.requestId === 'string' ? args.requestId.trim() : '';
    if (!requestId) {
      return executeActToolInternal(args, context);
    }
    const owner = typeof context?.ownerId === 'string' && context.ownerId.trim()
      ? context.ownerId.trim()
      : (typeof context?.sessionId === 'string' && context.sessionId.trim() ? context.sessionId.trim() : 'agent');
    const dedupKey = `${owner}:act:${requestId}`;
    const digest = createHash('sha256').update(JSON.stringify({
      targetId: args?.targetId ?? null,
      coordinateMode: args?.coordinateMode || 'normalized_1000',
      actions: Array.isArray(args?.actions) ? args.actions : [],
      observeAfter: args?.observeAfter !== undefined ? Boolean(args.observeAfter) : true,
    })).digest('hex');

    const existing = requestIdLedger.get(dedupKey);
    if (existing) {
      if (existing.digest !== digest) {
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: 'call_id_payload_mismatch',
            requestId,
            message: `Duplicate requestId "${requestId}" supplied with mismatched action payload.`,
          }), null, 2),
        };
      }
      const settled = existing.promise ? await existing.promise : existing.result;
      return markToolResultDeduplicated(settled, requestId);
    }

    const entry = { digest, promise: null, result: null };
    const runPromise = (async () => {
      try {
        const res = await executeActToolInternal(args, context);
        const parsed = parseToolOutputSafe(res);
        const preDispatchRefusal = Boolean(res?.isError)
          && parsed?.remoteRequestSent !== true
          && Number(parsed?.executed || 0) === 0
          && ['invalid_actions', 'target_not_found', 'target_unavailable', 'human_takeover_active', 'emergency_stop_latched', 'background_strict_denied'].includes(parsed?.code);
        if (preDispatchRefusal) {
          requestIdLedger.delete(dedupKey);
        } else {
          entry.result = res;
        }
        return res;
      } catch (err) {
        if (err?.remoteRequestSent !== true) {
          requestIdLedger.delete(dedupKey);
        }
        throw err;
      } finally {
        entry.promise = null;
      }
    })();
    entry.promise = runPromise;
    putRequestIdLedger(dedupKey, entry);
    return runPromise;
  }

  async function executeActToolInternal(args = {}, context = {}) {
    const signal = context?.signal;
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    const rtState = await resolveActiveDeviceRuntime({ signal });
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
        settings,
        context,
        signal,
      });
      if (!res.ok) {
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload(res), null, 2),
        };
      }
      if (res.withObservation && res.observation) {
        return formatObservationToolOutput(res.observation, { actionResult: res.actionSummary }, context?.imageIn !== false);
      }
      return {
        output: JSON.stringify(res, null, 2),
      };
    }
    if (emergencyState.latched) {
      return {
        isError: true,
        output: JSON.stringify(formatErrorPayload({
          code: 'emergency_stop_latched',
          emergencyLatched: true,
          emergencyEpoch: emergencyState.epoch,
          executed: 0,
          results: [],
          message: 'Action blocked: Emergency Stop is latched. Clear Emergency Stop explicitly before resuming automation.',
        }), null, 2),
      };
    }
    await ensureLocalDriverForSettings(settings);
    const entryLocalTakeoverEpoch = localTakeoverEpoch;
    const entryLocalAbortSignal = localTakeoverAbortController.signal;
    const rawActions = Array.isArray(args?.actions) ? args.actions : [];
    if (rawActions.length === 0 || rawActions.length > 16) {
      return {
        isError: true,
        output: JSON.stringify({ ok: false, code: 'invalid_actions', message: 'dive_act requires 1..16 actions.' }),
      };
    }

    const quickRequestedTargetId = typeof args?.targetId === 'string' && args.targetId.trim() ? args.targetId.trim() : null;
    const quickSelectedTargetId = typeof selectedTargetId === 'string' && selectedTargetId.trim() ? selectedTargetId.trim() : '';
    const quickTargetLooksLocal = quickRequestedTargetId
      ? isLocalTargetId(quickRequestedTargetId)
      : (!quickSelectedTargetId || isLocalTargetId(quickSelectedTargetId));
    const hasMutatingActions = rawActions.some((action) => action?.kind !== 'wait' && action?.kind !== 'clipboard_get');
    let entryExpectedGeneration;
    let entryExpectedEpoch;
    if (quickTargetLooksLocal) {
      const quickTargetId = quickRequestedTargetId || quickSelectedTargetId || 'local:primary';
      if (!localCleanupConfirmed) {
        return localCleanupUnconfirmedActResult(quickTargetId);
      }
      if (hasMutatingActions) {
        const opBusy = await checkActiveOperatorCollisionForTarget({
          isLocal: true,
          targetId: quickTargetId,
          settings,
          signal,
        });
        if (opBusy) return opBusy;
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
    const settleMs = args?.settleMs === undefined ? undefined : Math.min(5000, Math.max(0, Math.round(Number(args.settleMs))));
    const rawOverrideHumanTakeover = typeof args?.overrideHumanTakeover === 'boolean'
      ? args.overrideHumanTakeover
      : undefined;

    let target;
    let ledger;
    try {
      ({ target, ledger } = await resolveActiveTarget(args?.targetId, { context, signal }));
    } catch (resolveError) {
      if (resolveError?.code === 'target_not_found'
        || resolveError?.code === 'target_unavailable'
        || resolveError?.code === 'window_enumeration_failed') {
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: resolveError.code,
            targetId: resolveError.targetId || args?.targetId || selectedTargetId || null,
            ...(resolveError.frozenSelectedTargetId ? { frozenSelectedTargetId: resolveError.frozenSelectedTargetId } : {}),
            message: resolveError.message,
            executed: 0,
            results: [],
          }), null, 2),
        };
      }
      throw resolveError;
    }

    if (!target._provider && !localCleanupConfirmed) {
      return localCleanupUnconfirmedActResult(target.id);
    }

    if (hasMutatingActions) {
      const opBusy = await checkActiveOperatorCollisionForTarget({
        isLocal: !target._provider,
        targetId: target.id,
        settings,
        signal,
      });
      if (opBusy) return opBusy;
    }

    const isPhoneTarget = target.platform === 'android'
      || target.kind === 'android_phone'
      || target.kind === 'phone'
      || String(target.id || '').startsWith('phone:');
    const takeoverKind = ledger.takeoverKind
      || target.control?.kind
      || (ledger.acquiredBy === 'agent' ? 'agent_pause' : 'manual_lock');
    const overridePolicy = resolveOverrideHumanTakeoverPolicy(rawOverrideHumanTakeover, {
      isPhoneTarget,
      takeoverKind,
      emergencyLatched: emergencyState.latched,
    });
    const overrideHumanTakeover = overridePolicy.effective;

    if (emergencyState.latched) {
      return {
        isError: true,
        output: JSON.stringify(formatErrorPayload({
          code: 'emergency_stop_latched',
          targetId: target.id,
          emergencyLatched: true,
          emergencyEpoch: emergencyState.epoch,
          executed: 0,
          results: [],
          message: 'Action blocked: Emergency Stop is latched.',
        }), null, 2),
      };
    }

    if ((ledger.takeoverActive && !overrideHumanTakeover) || (!target._provider && isAnyLocalTakeoverActive())) {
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
        if (ledger.lastObservation) {
          const liveObsId = currentStatus?.session?.observation_id;
          const cachedGen = ledger.lastObservation.generationId;
          const hadBridgeObs = Number.isInteger(ledger.lastObservation.bridgeObservationId);
          const generationChanged = typeof currentGeneration === 'number'
            && typeof cachedGen === 'number'
            && cachedGen !== currentGeneration;
          const serverClearedObs = hadBridgeObs && liveObsId === null;
          if (generationChanged || serverClearedObs) {
            // Core changed generation (out-of-band stop/resume) or explicitly cleared a bound bridge frame:
            // invalidate the public guard too so stale screenshots fail closed, while cold-start non-bridge SoM stays valid.
            ledger.lastObservation.observationId = null;
            ledger.lastObservation.screenshotId = null;
            ledger.lastObservation.bridgeObservationId = null;
            ledger.lastObservation.sameFrameZoomAvailable = false;
            ledger.lastObservation.generationId = typeof currentGeneration === 'number' ? currentGeneration : null;
          }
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

    const requestedObservationGuard = args?.observationId !== undefined && args?.observationId !== null && String(args.observationId).trim() !== ''
      ? String(args.observationId).trim()
      : (args?.screenshotId !== undefined && args?.screenshotId !== null && String(args.screenshotId).trim() !== ''
          ? String(args.screenshotId).trim()
          : '');
    if (requestedObservationGuard) {
      const latestObs = ledger.lastObservation || null;
      const expectedObsId = latestObs?.observationId ?? null;
      const expectedScreenshotId = latestObs?.screenshotId ?? (expectedObsId !== null ? String(expectedObsId) : null);
      const idMatches = Boolean(
        latestObs
        && ((expectedObsId !== null && String(expectedObsId) === requestedObservationGuard)
          || (expectedScreenshotId !== null && String(expectedScreenshotId) === requestedObservationGuard)),
      );
      let geometryChanged = false;
      if (latestObs?.logicalSize && target?.dimensions) {
        if (Math.round(Number(latestObs.logicalSize.width)) !== Math.round(Number(target.dimensions.width))
          || Math.round(Number(latestObs.logicalSize.height)) !== Math.round(Number(target.dimensions.height))) {
          geometryChanged = true;
        }
      }
      if (!target._provider && latestObs?.targetOrigin && target?.bounds) {
        if (Math.round(Number(latestObs.targetOrigin.x)) !== Math.round(Number(target.bounds.x))
          || Math.round(Number(latestObs.targetOrigin.y)) !== Math.round(Number(target.bounds.y))) {
          geometryChanged = true;
        }
      }
      if (!idMatches || geometryChanged) {
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: 'stale_observation',
            targetId: target.id,
            providedObservationId: requestedObservationGuard,
            expectedObservationId: expectedObsId,
            expectedScreenshotId,
            geometryChanged,
            executed: 0,
            results: [],
            message: !latestObs || (expectedObsId === null && expectedScreenshotId === null)
              ? `Observation guard "${requestedObservationGuard}" failed on "${target.id}": no active observation is recorded. Call dive_observe first.`
              : (geometryChanged
                  ? `Observation "${requestedObservationGuard}" is stale on "${target.id}": target geometry changed since the screenshot was captured. Call dive_observe to refresh coordinates.`
                  : `Observation "${requestedObservationGuard}" is stale on "${target.id}" (latest is "${expectedScreenshotId || expectedObsId}"). Call dive_observe before acting.`),
          }), null, 2),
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

      const nativeRemoteScreenshotId = typeof ledger.lastObservation?.providerScreenshotId === 'string'
        && ledger.lastObservation.providerScreenshotId.trim()
        ? ledger.lastObservation.providerScreenshotId.trim()
        : null;
      const actRequestId = typeof args?.requestId === 'string' && args.requestId.trim() ? args.requestId.trim() : null;
      const remoteActBody = {
        targetId: target.id,
        coordinateMode: remapToTargetPx ? 'target_pixels' : coordinateMode,
        actions: wireActions,
        overrideHumanTakeover,
        ...(actRequestId ? { requestId: actRequestId, call_id: actRequestId } : {}),
        ...(requestedObservationGuard && nativeRemoteScreenshotId
          ? { screenshotId: nativeRemoteScreenshotId }
          : {}),
      };
      const finalizeRemoteExecutedPrefix = (remotePayload) => {
        if (!remotePayload || typeof remotePayload !== 'object') {
          return {
            executed: 0,
            results: [],
            lastPoint: null,
            hasPrefixFields: false,
            extraPrefixFields: {},
          };
        }
        const remoteResults = Array.isArray(remotePayload.results) ? remotePayload.results : [];
        const remoteIsDryRun = Boolean(remotePayload.dryRun);
        const hasExecutedNumber = Number.isFinite(remotePayload.executed);
        const remoteExecutedCount = hasExecutedNumber
          ? Number(remotePayload.executed)
          : remoteResults.filter((r) => {
              if (r?.ok === false) return false;
              const st = typeof r?.outcome === 'string'
                ? r.outcome.toLowerCase()
                : (typeof r?.outcome?.status === 'string' ? r.outcome.status.toLowerCase() : null);
              return st !== 'planned' && st !== 'accepted';
            }).length;

        let remoteExecutedLastPoint = null;
        let remoteExecutedLastKind = null;
        if (!remoteIsDryRun && remoteExecutedCount > 0) {
          const executedLimit = Math.min(resolvedActions.length, remoteExecutedCount);
          for (let i = 0; i < executedLimit; i += 1) {
            const rItem = remoteResults[i];
            if (rItem?.ok === false) break;
            const rStatus = typeof rItem?.outcome === 'string'
              ? rItem.outcome.toLowerCase()
              : (typeof rItem?.outcome?.status === 'string' ? rItem.outcome.status.toLowerCase() : null);
            if (rStatus === 'planned' || rStatus === 'accepted') continue;
            const act = resolvedActions[i];
            if (act?.resolvedPoint) {
              remoteExecutedLastPoint = formatActionPoint(act.resolvedPoint, coordinateMode);
              remoteExecutedLastKind = act.kind;
            } else if (act?.resolvedStart && act?.resolvedEnd) {
              remoteExecutedLastPoint = {
                ...formatActionPoint(act.resolvedEnd, coordinateMode),
                startNormX: act.resolvedStart.normX,
                startNormY: act.resolvedStart.normY,
              };
              remoteExecutedLastKind = act.kind;
            }
          }
        }

        const providerLastPoint = (!remoteIsDryRun && remoteExecutedCount > 0 && remotePayload.lastPoint && typeof remotePayload.lastPoint === 'object')
          ? remotePayload.lastPoint
          : null;
        const formattedLastPoint = (!remoteIsDryRun && remoteExecutedCount > 0)
          ? (providerLastPoint ?? remoteExecutedLastPoint)
          : null;

        const eventPoint = remoteExecutedLastPoint
          ?? (providerLastPoint && Number.isFinite(providerLastPoint.normX) && Number.isFinite(providerLastPoint.normY)
              ? providerLastPoint
              : null);
        if (eventPoint) {
          ledger.lastAction = {
            kind: remoteExecutedLastKind || eventPoint.kind || 'act',
            normX: eventPoint.normX,
            normY: eventPoint.normY,
            startNormX: eventPoint.startNormX,
            startNormY: eventPoint.startNormY,
            atMs: Date.now(),
          };
          broadcastStreamEvent({ type: 'action', targetId: target.id, lastAction: ledger.lastAction });
        }

        const extraPrefixFields = {
          ...(hasExecutedNumber || remoteResults.length > 0 ? { executed: remoteExecutedCount } : {}),
          ...(remoteResults.length > 0 ? { results: remoteResults } : {}),
          ...(formattedLastPoint ? { lastPoint: formattedLastPoint } : {}),
          ...(remotePayload.effect !== undefined ? { effect: remotePayload.effect } : {}),
          ...(remotePayload.replaySuppressed !== undefined ? { replaySuppressed: Boolean(remotePayload.replaySuppressed) } : {}),
        };
        return {
          executed: remoteExecutedCount,
          results: remoteResults,
          lastPoint: formattedLastPoint,
          hasPrefixFields: Object.keys(extraPrefixFields).length > 0,
          extraPrefixFields,
        };
      };

      let remoteActRes;
      try {
        remoteActRes = await actProviderTarget(
          target._provider,
          remoteActBody,
          {
            signal,
            fromHumanPanel: false,
            ...(injectedRemoteActTimeoutMs !== null ? { timeoutMs: injectedRemoteActTimeoutMs } : {}),
          },
        );
      } catch (remoteError) {
        const prefix = finalizeRemoteExecutedPrefix(remoteError?.responseBody);
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: normalizeRemoteProviderErrorCode(remoteError),
            message: remoteError?.message || 'Remote provider action failed.',
            ...(remoteError?.name ? { errorName: remoteError.name } : {}),
            ...(Number.isInteger(remoteError?.status) ? { httpStatus: remoteError.status } : {}),
            ...(remoteError?.remoteRequestSent !== undefined ? { remoteRequestSent: Boolean(remoteError.remoteRequestSent) } : {}),
            ...(remoteError?.remoteOutcomePending ? { remoteOutcomePending: true } : {}),
            ...(remoteError?.domainLockHeldUntilSettled ? { domainLockHeldUntilSettled: true } : {}),
            ...prefix.extraPrefixFields,
            targetId: target.id,
          }), null, 2),
        };
      }

      if (!remoteActRes?.ok && remoteActRes?.code === 'human_takeover_active') {
        const prefix = finalizeRemoteExecutedPrefix(remoteActRes);
        ledger.takeoverActive = true;
        ledger.controlledBy = 'human';
        ledger.acquiredBy = 'human';
        fastSummaryCache.at = 0;
        broadcastStreamEvent({
          type: 'takeover',
          targetId: target.id,
          takeoverActive: true,
          controlledBy: 'human',
        });
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            ...remoteActRes,
            ...prefix.extraPrefixFields,
            code: 'human_takeover_active',
            message: remoteActRes.message || remoteActRes.error || 'Human Takeover is active on this target.',
          }), null, 2),
        };
      }

      const failedRemoteStep = Array.isArray(remoteActRes?.results)
        ? remoteActRes.results.find((r) => r?.ok === false)
        : null;
      if (!remoteActRes || remoteActRes.ok === false || failedRemoteStep) {
        const prefix = finalizeRemoteExecutedPrefix(remoteActRes);
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            ...(remoteActRes && typeof remoteActRes === 'object' ? remoteActRes : {}),
            ...prefix.extraPrefixFields,
            code: remoteActRes?.code || failedRemoteStep?.code || 'provider_action_failed',
            message: remoteActRes?.message || remoteActRes?.error || failedRemoteStep?.message || failedRemoteStep?.error || 'Remote provider action failed.',
            targetId: target.id,
          }), null, 2),
        };
      }

      const settledRemote = finalizeRemoteExecutedPrefix(remoteActRes);
      const remoteActionSummary = {
        executed: settledRemote.executed,
        results: settledRemote.results,
        lastPoint: settledRemote.lastPoint,
      };

      if (!observeAfter) {
        return {
          output: JSON.stringify({
            ...remoteActRes,
            ok: true,
            targetId: target.id,
            ...remoteActionSummary,
          }, null, 2),
        };
      }

      try {
        await sleepMs(settleMs ?? DEFAULT_ACT_SETTLE_MS, signal);
        const postObs = await captureTargetObservation({
          targetId: target.id,
          context,
          signal,
          recordObservation: true,
        });
        return formatObservationToolOutput(postObs, {
          actionResult: remoteActionSummary,
        }, context?.imageIn !== false);
      } catch (obsErr) {
        if (signal?.aborted) throw obsErr;
        return {
          output: JSON.stringify({
            ok: true,
            targetId: target.id,
            actionResult: remoteActionSummary,
            observeAfterFailed: true,
            observeAfterError: stripDesktopErrorPrefix(obsErr?.message || String(obsErr)),
            observeAfterErrorCode: obsErr?.code || 'observe_failed',
          }, null, 2),
        };
      }
    }

    if (settings.operationMode === 'background_strict' && rawActions.some((a) => a?.kind !== 'wait')) {
      return {
        isError: true,
        output: JSON.stringify(formatErrorPayload({
          code: 'background_strict_denied',
          targetId: target.id,
          executed: 0,
          results: [],
          message: `Action denied: operationMode is background_strict on local target "${target.id}", so shared mouse/keyboard writes are disabled. Only wait actions are allowed.`,
        }), null, 2),
      };
    }

    await ensureDriverCapabilitiesLoaded(drv, { signal });
    const rawLocalCaps = getRawDriverCapabilities(drv);
    const autoFallbackAllowed = isAutoFallbackEnabled(drv);

    const results = [];
    let executed = 0;
    let planned = 0;
    let accepted = 0;
    let executedWireStepsTotal = 0;
    let wireStepsProcessedTotal = 0;
    let lastExecutedCoordKind = null;
    const recordExecutedCoordPoint = (pt, kind) => {
      if (!pt) return;
      lastPoint = pt;
      lastExecutedCoordKind = kind || 'act';
    };
    const publishExecutedLastAction = () => {
      if (!lastPoint) return null;
      ledger.lastAction = {
        kind: lastExecutedCoordKind || 'act',
        normX: lastPoint.normX,
        normY: lastPoint.normY,
        startNormX: lastPoint.startNormX,
        startNormY: lastPoint.startNormY,
        atMs: Date.now(),
      };
      broadcastStreamEvent({ type: 'action', targetId: target.id, lastAction: ledger.lastAction });
      return lastPoint;
    };
    const localWriteOpts = {
      signal,
      expectedGenerationId: batchExpectedGeneration,
      expectedExecutionEpoch: batchExpectedEpoch,
    };
    const hasBatchObservationId = Number.isInteger(ledger.lastObservation?.bridgeObservationId)
      && ledger.lastObservation.bridgeObservationId > 0;
    // Displacement checks and background-strict wait semantics stay on the
    // per-action JS path; every other contiguous run of deterministic local
    // actions is submitted as one CoreAction::Batch through the driver.
    const canAggregateLocalBatch = driverSupportsExecuteBatch(drv)
      && target.kind !== 'local-window'
      && (!isRustBridgeDriver(drv) || hasBatchObservationId)
      && settings.operationMode !== 'background_strict'
      && !settings.autoYield;

    function validateBatchCoordinatePair(rawX, rawY, xLabel, yLabel) {
      if (rawX === undefined || rawX === null || rawY === undefined || rawY === null) {
        return `Missing required coordinate(s) '${xLabel}' / '${yLabel}'.`;
      }
      const x = Number(rawX);
      const y = Number(rawY);
      if (!Number.isFinite(x) || !Number.isFinite(y)) {
        return `Coordinates (${String(rawX)}, ${String(rawY)}) must be finite numbers.`;
      }
      if (coordinateMode === 'normalized_1000' && (x < 0 || x > 1000 || y < 0 || y > 1000)) {
        return `norm1000 point (${x}, ${y}) outside [0, 1000]`;
      }
      if (coordinateMode === 'normalized_01' && (x < 0 || x > 1 || y < 0 || y > 1)) {
        return `normalized_01 point (${x}, ${y}) outside [0, 1]`;
      }
      return null;
    }

    function prevalidateBatchAction(act) {
      if (!act || typeof act !== 'object') {
        return 'Action must be an object.';
      }
      switch (act.kind) {
        case 'click': {
          const coordErr = validateBatchCoordinatePair(act.x, act.y, 'x', 'y');
          if (coordErr) return coordErr;
          if (act.count !== undefined && act.count !== null) {
            const countNum = Number(act.count);
            if (!Number.isFinite(countNum) || Math.round(countNum) < 1 || Math.round(countNum) > 255) {
              return 'click count must be between 1 and 255';
            }
          }
          return null;
        }
        case 'move':
          return validateBatchCoordinatePair(act.x, act.y, 'x', 'y');
        case 'mouse_down':
        case 'mouse_up': {
          const hasX = act.x !== undefined && act.x !== null;
          const hasY = act.y !== undefined && act.y !== null;
          if (hasX !== hasY) {
            return `${act.kind} requires both x and y or neither`;
          }
          if (hasX && hasY) {
            return validateBatchCoordinatePair(act.x, act.y, 'x', 'y');
          }
          return null;
        }
        case 'drag': {
          const startErr = validateBatchCoordinatePair(act.startX, act.startY, 'startX', 'startY');
          if (startErr) return startErr;
          return validateBatchCoordinatePair(act.endX, act.endY, 'endX', 'endY');
        }
        case 'scroll': {
          const coordErr = validateBatchCoordinatePair(act.x, act.y, 'x', 'y');
          if (coordErr) return coordErr;
          const dx = act.deltaX === undefined || act.deltaX === null ? 0 : Number(act.deltaX);
          const dy = act.deltaY === undefined || act.deltaY === null ? 0 : Number(act.deltaY);
          if (!Number.isFinite(dx) || !Number.isFinite(dy)) {
            return 'mouseScroll delta must be finite';
          }
          if (Math.abs(dy) <= 0.001 && Math.abs(dx) <= 0.001) {
            return 'mouseScroll requires a non-zero deltaY';
          }
          return null;
        }
        case 'key': {
          const chordInput = act.keys !== undefined ? act.keys : act.key;
          if (Array.isArray(chordInput)) {
            if (chordInput.length === 0 || chordInput.some((token) => !String(token ?? '').trim())) {
              return 'Key chord has no valid keys';
            }
          } else if (typeof chordInput !== 'string' || !chordInput.trim()) {
            return "missing key chord 'keys'";
          }
          return null;
        }
        default:
          return null;
      }
    }

    async function runLocalBatchSegment(
      segment,
      segmentStartIndex,
      wireStepOffset,
      executedBefore,
      plannedBefore,
      resultsBefore,
    ) {
      const wireSteps = [];
      const wireToAction = [];
      const lastWireOfAction = new Map();
      const totalWireOfAction = new Map();
      for (let i = 0; i < segment.length; i += 1) {
        const act = segment[i];
        const firstWireForThisAction = wireSteps.length;
        const preValidationError = prevalidateBatchAction(act);
        if (preValidationError) {
          const publishedPt = publishExecutedLastAction();
          return {
            failure: {
              isError: true,
              output: JSON.stringify(formatErrorPayload({
                code: 'invalid_params',
                message: preValidationError,
                targetId: target.id,
                executed: executedBefore,
                executedSteps: executedWireStepsTotal,
                ...(plannedBefore > 0 ? { planned: plannedBefore } : {}),
                results: resultsBefore,
                ...(publishedPt ? { lastPoint: publishedPt } : {}),
                failedActionIndex: segmentStartIndex + i,
                failedStepIndex: wireStepOffset + firstWireForThisAction,
                failedAction: act?.kind || 'unknown',
              }), null, 2),
            },
          };
        }
        const pushWire = (step) => {
          wireSteps.push(step);
          wireToAction.push(i);
          lastWireOfAction.set(i, wireSteps.length - 1);
          totalWireOfAction.set(i, (totalWireOfAction.get(i) || 0) + 1);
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
      const batchTimeoutMs = Math.max(15_000, wireSteps.length * 1_500 + totalWaitMs + 5_000);
      const lastObs = ledger.lastObservation || null;
      const sourceObservationId = Number.isInteger(lastObs?.bridgeObservationId) && lastObs.bridgeObservationId > 0
        ? lastObs.bridgeObservationId
        : null;
      const batchParams = {
        ...localWriteOpts,
        timeoutMs: batchTimeoutMs,
        sourceObservationId,
        coordinateMode,
        zoomRelative,
        viewGeometry: lastObs?.viewGeometry ?? null,
      };
      const resolveUnindexedBatchFailureMeta = (errObj) => {
        const explicitWireIdx = Number.isInteger(errObj?.stepIndex)
          ? errObj.stepIndex
          : (Number.isInteger(errObj?.index) ? errObj.index : null);
        if (explicitWireIdx !== null && wireToAction[explicitWireIdx] !== undefined) {
          const jsIdx = wireToAction[explicitWireIdx];
          return {
            failedActionIndex: segmentStartIndex + jsIdx,
            failedStepIndex: wireStepOffset + explicitWireIdx,
            failedAction: segment[jsIdx]?.kind || 'batch',
            targetAct: segment[jsIdx] || { kind: 'batch' },
          };
        }
        if (segment.length === 1) {
          return {
            failedActionIndex: segmentStartIndex,
            failedStepIndex: wireStepOffset,
            failedAction: segment[0]?.kind || 'batch',
            targetAct: segment[0] || { kind: 'batch' },
          };
        }
        return {
          failedActionIndex: null,
          failedStepIndex: null,
          failedAction: 'batch',
          targetAct: { kind: 'batch' },
        };
      };
      let receipt;
      try {
        receipt = await drv.executeBatch(wireSteps, batchParams);
      } catch (batchError) {
        if (localTakeoverEpoch !== batchTakeoverEpoch) {
          publishExecutedLastAction();
          return { failure: localTakeoverSupersededResult(target.id, executedBefore, resultsBefore) };
        }
        const meta = resolveUnindexedBatchFailureMeta(batchError);
        const normErr = normalizeKeyActionFailure(
          meta.targetAct.kind,
          batchError?.code || 'local_action_failed',
          batchError?.message || String(batchError),
          meta.targetAct,
        );
        const publishedPt = publishExecutedLastAction();
        return {
          failure: {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              code: normErr.code,
              message: normErr.message,
              targetId: target.id,
              executed: executedBefore,
              executedSteps: executedWireStepsTotal,
              ...(plannedBefore > 0 ? { planned: plannedBefore } : {}),
              results: resultsBefore,
              ...(publishedPt ? { lastPoint: publishedPt } : {}),
              failedActionIndex: meta.failedActionIndex,
              failedStepIndex: meta.failedStepIndex,
              failedAction: meta.failedAction,
            }), null, 2),
          },
        };
      }
      if (!receipt || typeof receipt !== 'object' || receipt.ok !== true || !Array.isArray(receipt.items)) {
        const meta = resolveUnindexedBatchFailureMeta(receipt);
        const normErr = normalizeKeyActionFailure(
          meta.targetAct.kind,
          receipt?.code || 'local_action_failed',
          receipt?.message || receipt?.error || 'Local batch action failed.',
          meta.targetAct,
        );
        const publishedPt = publishExecutedLastAction();
        return {
          failure: {
            isError: true,
            output: JSON.stringify(formatErrorPayload({
              code: normErr.code,
              message: normErr.message,
              targetId: target.id,
              executed: executedBefore,
              executedSteps: executedWireStepsTotal,
              ...(plannedBefore > 0 ? { planned: plannedBefore } : {}),
              results: resultsBefore,
              ...(publishedPt ? { lastPoint: publishedPt } : {}),
              failedActionIndex: meta.failedActionIndex,
              failedStepIndex: meta.failedStepIndex,
              failedAction: meta.failedAction,
            }), null, 2),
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
      let plannedAfter = plannedBefore;
      let segmentExecutedWireSteps = 0;
      let segmentLastPoint = null;
      let segmentLastCoordKind = null;
      let failureWireIndex = -1;
      let failureItem = null;
      const actionOutcomes = new Map();

      const resolveActionPointInfo = (act) => {
        try {
          const { actions: [resolved], lastPoint: stepPt } = resolveActionsGeometry([act], geometryContext);
          return { resolved, stepPt };
        } catch {
          return { resolved: null, stepPt: null };
        }
      };

      for (let wireIndex = 0; wireIndex < wireSteps.length; wireIndex += 1) {
        const item = itemsByIndex.get(wireIndex);
        const outcome = typeof item?.outcome === 'string' ? item.outcome.toLowerCase() : '';
        if (!item || !BATCH_NON_ERROR_OUTCOMES.has(outcome)) {
          failureWireIndex = wireIndex;
          failureItem = item || {
            index: wireIndex,
            outcome: outcome || 'missing',
            code: 'missing_step_receipt',
            detail: `Local batch receipt omitted step ${wireIndex}`,
          };
          break;
        }
        if (BATCH_EXECUTED_OUTCOMES.has(outcome)) {
          segmentExecutedWireSteps += 1;
        }
        const jsIndex = wireToAction[wireIndex];
        let outcomesForAction = actionOutcomes.get(jsIndex);
        if (!outcomesForAction) {
          outcomesForAction = [];
          actionOutcomes.set(jsIndex, outcomesForAction);
        }
        outcomesForAction.push(outcome);
        if (lastWireOfAction.get(jsIndex) === wireIndex) {
          const act = segment[jsIndex];
          const actionOutcome = outcomesForAction.every((stepOutcome) => stepOutcome === 'planned')
            ? 'planned'
            : (outcomesForAction.includes('applied_unverified')
                ? 'applied_unverified'
                : (outcomesForAction.some((stepOutcome) => BATCH_EXECUTED_OUTCOMES.has(stepOutcome))
                    ? 'executed'
                    : outcome));
          const actionActuallyExecuted = actionOutcome !== 'planned' && actionOutcome !== 'accepted';
          if (actionOutcome === 'planned') {
            plannedAfter += 1;
          } else {
            executedAfter += 1;
          }
          const { resolved, stepPt } = resolveActionPointInfo(act);
          if (actionActuallyExecuted && stepPt) {
            segmentLastPoint = {
              ...formatActionPoint(stepPt, coordinateMode),
              ...(stepPt.startNormX !== undefined ? { startNormX: stepPt.startNormX, startNormY: stepPt.startNormY } : {}),
            };
            segmentLastCoordKind = act.kind;
          }
          const entry = { kind: act.kind, outcome: actionOutcome };
          const hasPoint = act.x !== undefined && act.x !== null && act.y !== undefined && act.y !== null;
          if (hasPoint && (act.kind === 'click' || act.kind === 'move' || act.kind === 'scroll'
            || act.kind === 'mouse_down' || act.kind === 'mouse_up')) {
            entry.point = resolved?.resolvedPoint
              ? formatActionPoint(resolved.resolvedPoint, coordinateMode)
              : { x: Number(act.x), y: Number(act.y), screenX: Number(act.x), screenY: Number(act.y), normX: 0, normY: 0, coordinateMode };
          } else if (act.kind === 'drag') {
            entry.start = resolved?.resolvedStart
              ? formatActionPoint(resolved.resolvedStart, coordinateMode)
              : { x: Number(act.startX), y: Number(act.startY), screenX: Number(act.startX), screenY: Number(act.startY), normX: 0, normY: 0, coordinateMode };
            entry.end = resolved?.resolvedEnd
              ? formatActionPoint(resolved.resolvedEnd, coordinateMode)
              : { x: Number(act.endX), y: Number(act.endY), screenX: Number(act.endX), screenY: Number(act.endY), normX: 0, normY: 0, coordinateMode };
          } else if (act.kind === 'type') {
            entry.mode = act.mode || 'auto';
            entry.length = String(act.text ?? '').length;
          }
          addedResults.push(entry);
        }
      }
      if (failureWireIndex < 0) {
        const mergedResults = [...resultsBefore, ...addedResults];
        if (segmentLastPoint) {
          recordExecutedCoordPoint(segmentLastPoint, segmentLastCoordKind);
        }
        if (localTakeoverEpoch !== batchTakeoverEpoch) {
          publishExecutedLastAction();
          return { failure: localTakeoverSupersededResult(target.id, executedAfter, mergedResults) };
        }
        return {
          executed: executedAfter,
          planned: plannedAfter,
          results: mergedResults,
          executedWireSteps: segmentExecutedWireSteps,
          wireStepsCount: wireSteps.length,
          lastPoint: segmentLastPoint,
          lastKind: segmentLastCoordKind,
        };
      }

      if (segmentLastPoint) {
        recordExecutedCoordPoint(segmentLastPoint, segmentLastCoordKind);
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
      const failedActionIndex = segmentStartIndex + failedJsIndex;
      const failedStepIndex = wireStepOffset + failureWireIndex;

      // Detect partial multi-step action (e.g. type + submit where type ran but Enter failed).
      const partialCompletedOutcomes = actionOutcomes.get(failedJsIndex) || [];
      let partialActionProgress = null;
      if (partialCompletedOutcomes.length > 0 && lastWireOfAction.get(failedJsIndex) !== undefined) {
        const failedSubStep = wireSteps[failureWireIndex]?.kind || 'submit';
        const totalSubSteps = totalWireOfAction.get(failedJsIndex) || (partialCompletedOutcomes.length + 1);
        partialActionProgress = {
          actionIndex: failedActionIndex,
          kind: failedAct.kind,
          completedSubSteps: partialCompletedOutcomes.length,
          totalSubSteps,
          failedSubStep,
        };
        addedResults.push({
          kind: failedAct.kind,
          outcome: 'partial',
          ...(failedAct.kind === 'type'
            ? { mode: failedAct.mode || 'auto', length: String(failedAct.text ?? '').length }
            : {}),
          completedSubSteps: partialCompletedOutcomes.length,
          totalSubSteps,
          failedSubStep,
        });
      }

      const mergedResults = [...resultsBefore, ...addedResults];
      const failedOutcome = typeof failureItem.outcome === 'string' ? failureItem.outcome.toLowerCase() : 'failed';
      let failureCode = failureItem.code || (failedOutcome === 'interrupted' ? 'cancelled' : 'local_action_failed');
      let failureMessage = failureItem.detail || failureItem.code || `Local driver action failed (${failureCode}).`;
      let cleanupError = cleanupAttempted && !cleanupConfirmed
        ? (receipt.cleanup?.error || 'Batch cleanup unconfirmed')
        : null;
      const failureText = `${failureItem.code || ''} ${failureItem.detail || ''}`;
      if (failureText.includes('uipi_elevated_window')) {
        failureCode = 'uipi_elevated_window';
        const uipiCleanup = await releaseInputsIfSupported(drv, { signal });
        if (!uipiCleanup.ok && uipiCleanup.error) cleanupError = uipiCleanup.error;
        failureMessage = `${failureMessage} Ask the user to complete this step in the elevated window, relaunch the target app without elevation, or switch focus via dive_windows.`;
      } else {
        const normalizedKeyErr = normalizeKeyActionFailure(failedAct.kind, failureCode, failureMessage, failedAct);
        failureCode = normalizedKeyErr.code;
        failureMessage = normalizedKeyErr.message;
      }
      const publishedPt = publishExecutedLastAction();
      if (localTakeoverEpoch !== batchTakeoverEpoch) {
        return { failure: localTakeoverSupersededResult(target.id, executedAfter, mergedResults) };
      }
      return {
        failure: {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: failureCode,
            message: failureMessage,
            targetId: target.id,
            executed: executedAfter,
            executedSteps: executedWireStepsTotal + segmentExecutedWireSteps,
            ...(plannedAfter > 0 ? { planned: plannedAfter } : {}),
            results: mergedResults,
            ...(publishedPt ? { lastPoint: publishedPt } : {}),
            failedActionIndex,
            failedStepIndex,
            failedAction: failedAct.kind,
            ...(partialActionProgress ? { partialActionProgress } : {}),
            ...(failedOutcome && failedOutcome !== 'failed'
              ? { outcome: { status: failedOutcome, ...(failureItem.code ? { code: failureItem.code } : {}), ...(failureItem.detail ? { message: failureItem.detail } : {}) } }
              : {}),
            ...(cleanupError ? { cleanupError } : {}),
          }), null, 2),
        },
      };
    }

    function resolveSerialAction(index) {
      const { actions: [resolved], lastPoint: stepPoint } = resolveActionsGeometry([rawActions[index]], geometryContext);
      const formattedPoint = stepPoint
        ? {
            ...formatActionPoint(stepPoint, coordinateMode),
            ...(stepPoint.startNormX !== undefined ? { startNormX: stepPoint.startNormX, startNormY: stepPoint.startNormY } : {}),
          }
        : null;
      return { act: resolved, stepPoint: formattedPoint };
    }

    let resolvedIpcExecutionMode;
    let usedLocalSerialPath = false;
    const isIpcFallbackDryRun = async () => {
      if (resolvedIpcExecutionMode === undefined) {
        resolvedIpcExecutionMode = await resolveIpcResidentExecutionMode(drv, settings, { signal });
      }
      return resolvedIpcExecutionMode === 'dry_run';
    };

    for (let actionIndex = 0; actionIndex < rawActions.length; actionIndex += 1) {
      const rawAct = rawActions[actionIndex];
      if (localTakeoverEpoch !== batchTakeoverEpoch) {
        publishExecutedLastAction();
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
          const publishedPt = publishExecutedLastAction();
          return {
            isError: true,
            output: JSON.stringify({
              ...guard.payload,
              ...(results.length > 0 ? { results } : {}),
              ...(publishedPt ? { lastPoint: publishedPt } : {}),
            }, null, 2),
          };
        }
      }
      if (localTakeoverEpoch !== batchTakeoverEpoch) {
        publishExecutedLastAction();
        return localTakeoverSupersededResult(target.id, executed, results);
      }

      const canBatchThisAct = canAggregateLocalBatch
        && isBatchableLocalAction(rawAct)
        && !(autoFallbackAllowed && actionNeedsAutoFallback(rawAct, rawLocalCaps, target, { canUseBatch: true }));
      if (canBatchThisAct) {
        let segmentEnd = actionIndex + 1;
        while (segmentEnd < rawActions.length
          && isBatchableLocalAction(rawActions[segmentEnd])
          && !(autoFallbackAllowed && actionNeedsAutoFallback(rawActions[segmentEnd], rawLocalCaps, target, { canUseBatch: true }))) {
          segmentEnd += 1;
        }
        const batchRes = await runLocalBatchSegment(
          rawActions.slice(actionIndex, segmentEnd),
          actionIndex,
          wireStepsProcessedTotal,
          executed,
          planned,
          results,
        );
        if (batchRes.failure) return batchRes.failure;
        executed = batchRes.executed;
        planned = batchRes.planned ?? planned;
        executedWireStepsTotal += batchRes.executedWireSteps ?? 0;
        wireStepsProcessedTotal += batchRes.wireStepsCount ?? (segmentEnd - actionIndex);
        results.length = 0;
        results.push(...batchRes.results);
        actionIndex = segmentEnd - 1;
        continue;
      }

      let act = rawAct || { kind: 'unknown' };
      let stepPoint = null;
      let stepDrv = drv;
      let stepRes = null;
      try {
        ({ act, stepPoint } = resolveSerialAction(actionIndex));
        stepDrv = (autoFallbackAllowed && actionNeedsAutoFallback(act, rawLocalCaps, target, { canUseBatch: false }))
          ? getAutoFallbackDriver()
          : drv;
        const isFallbackWrite = stepDrv !== drv && act.kind !== 'clipboard_get' && act.kind !== 'wait';
      if (isFallbackWrite && await isIpcFallbackDryRun()) {
        stepRes = {
          ok: true,
          blocked: false,
          outcome: { status: 'planned' },
          ...(act.kind === 'type' ? { mode: act.mode || 'auto', length: String(act.text ?? '').length } : {}),
        };
      } else switch (act.kind) {
        case 'click': {
          const pt = act.resolvedPoint;
          stepRes = await stepDrv.mouseClick({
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
          stepRes = normalizeMoveDriverResult(await stepDrv.mouseMove(pt.screenX, pt.screenY, localWriteOpts));
          break;
        }
        case 'mouse_down': {
          const pt = act.resolvedPoint;
          stepRes = await stepDrv.mouseDown({
            hasCoords: Boolean(pt),
            screenX: pt?.screenX || 0,
            screenY: pt?.screenY || 0,
            button: act.button || 'left',
          }, localWriteOpts);
          break;
        }
        case 'mouse_up': {
          const pt = act.resolvedPoint;
          stepRes = await stepDrv.mouseUp({
            hasCoords: Boolean(pt),
            screenX: pt?.screenX || 0,
            screenY: pt?.screenY || 0,
            button: act.button || 'left',
          }, localWriteOpts);
          break;
        }
        case 'drag': {
          stepRes = await stepDrv.mouseDrag({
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
          stepRes = await stepDrv.mouseScroll({
            screenX: pt.screenX,
            screenY: pt.screenY,
            deltaX: Number(act.deltaX) || 0,
            deltaY: Number(act.deltaY) || 0,
          }, localWriteOpts);
          break;
        }
        case 'type': {
          stepRes = await stepDrv.typeText({
            text: act.text ?? '',
            mode: act.mode || 'auto',
            submit: Boolean(act.submit),
          }, localWriteOpts);
          break;
        }
        case 'key': {
          const chordInput = act.keys !== undefined ? act.keys : act.key;
          stepRes = await stepDrv.keyChord(chordInput, localWriteOpts);
          break;
        }
        case 'hold_key': {
          const holdInput = act.key || (Array.isArray(act.keys) ? act.keys[0] : '');
          stepRes = await stepDrv.holdKey(holdInput, act.durationMs || 250, localWriteOpts);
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
          const clip = await stepDrv.clipboardGet({ signal });
          if (clip && typeof clip === 'object'
            && ('ok' in clip || 'blocked' in clip || 'outcome' in clip || 'error' in clip || 'code' in clip)) {
            stepRes = clip;
          } else {
            const text = typeof clip?.text === 'string' ? clip.text : '';
            const formats = Array.isArray(clip?.formats) ? clip.formats : (text.length > 0 ? ['UnicodeText'] : []);
            const hasText = clip?.hasText !== undefined ? Boolean(clip.hasText) : text.length > 0;
            stepRes = { ok: true, blocked: false, text, hasText, formats };
          }
          break;
        }
        case 'clipboard_set': {
          const clipSet = await stepDrv.clipboardSet(act.text ?? '', localWriteOpts);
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
        const publishedPt = publishExecutedLastAction();
        if (localTakeoverEpoch !== batchTakeoverEpoch) {
          return localTakeoverSupersededResult(target.id, executed, results);
        }
        const defaultCode = /Invalid action coordinates|zoomRelative|Unsupported coordinateMode/i.test(String(stepError?.message || ''))
          ? 'invalid_params'
          : 'local_action_failed';
        const failure = normalizeKeyActionFailure(
          act.kind,
          stepError?.code || defaultCode,
          stepError?.message || String(stepError),
          act,
        );
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: failure.code,
            message: failure.message,
            targetId: target.id,
            executed,
            executedSteps: executedWireStepsTotal,
            ...(planned > 0 ? { planned } : {}),
            ...(accepted > 0 ? { accepted } : {}),
            results,
            ...(publishedPt ? { lastPoint: publishedPt } : {}),
            failedActionIndex: actionIndex,
            failedStepIndex: wireStepsProcessedTotal,
            failedAction: act.kind,
          }), null, 2),
        };
      }

      if (stepRes?.blocked && stepRes?.code === 'uipi_elevated_window') {
        const publishedPt = publishExecutedLastAction();
        const uipiCleanup = await releaseInputsIfSupported(stepDrv, { signal });
        const uipiCleanupError = uipiCleanup.ok ? null : uipiCleanup.error;
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: 'uipi_elevated_window',
            targetId: target.id,
            executed,
            executedSteps: executedWireStepsTotal,
            ...(planned > 0 ? { planned } : {}),
            ...(accepted > 0 ? { accepted } : {}),
            results,
            ...(publishedPt ? { lastPoint: publishedPt } : {}),
            failedActionIndex: actionIndex,
            failedStepIndex: wireStepsProcessedTotal,
            failedAction: act.kind,
            ...(uipiCleanupError ? { cleanupError: uipiCleanupError } : {}),
            window: {
              hwnd: stepRes.hwnd,
              title: stepRes.title,
              processName: stepRes.processName,
              pid: stepRes.pid,
            },
            message: `${stepRes.message} Ask the user to complete this step in the elevated window, relaunch the target app without elevation, or switch focus via dive_windows.`,
          }), null, 2),
        };
      }

      if (isDriverStepFailure(stepRes)) {
        const publishedPt = publishExecutedLastAction();
        const rawFailure = describeDriverStepFailure(stepRes);
        const failure = normalizeKeyActionFailure(act.kind, rawFailure.code, rawFailure.message, act);
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: failure.code,
            message: failure.message,
            targetId: target.id,
            executed,
            executedSteps: executedWireStepsTotal,
            ...(planned > 0 ? { planned } : {}),
            ...(accepted > 0 ? { accepted } : {}),
            results,
            ...(publishedPt ? { lastPoint: publishedPt } : {}),
            failedActionIndex: actionIndex,
            failedStepIndex: wireStepsProcessedTotal,
            failedAction: act.kind,
            ...(stepRes?.blocked === true ? { blocked: true } : {}),
            ...(stepRes?.outcome !== undefined ? { outcome: stepRes.outcome } : {}),
          }), null, 2),
        };
      }

      if (stepRes?.cursor && Number.isFinite(stepRes.cursor.x) && Number.isFinite(stepRes.cursor.y)) {
        ledger.lastSyntheticCursor = {
          screenX: stepRes.cursor.x,
          screenY: stepRes.cursor.y,
          atMs: Date.now(),
        };
      }

      const stepOutcomeStatus = typeof stepRes?.outcome?.status === 'string'
        ? stepRes.outcome.status.toLowerCase()
        : null;
      if (stepOutcomeStatus === 'planned') {
        planned += 1;
      } else if (stepOutcomeStatus === 'accepted') {
        accepted += 1;
      } else {
        executed += 1;
        executedWireStepsTotal += 1;
        if (stepPoint) {
          recordExecutedCoordPoint(stepPoint, act.kind);
        }
      }
      wireStepsProcessedTotal += 1;

      const clipText = typeof stepRes?.text === 'string' ? stepRes.text : '';
      const clipFormats = Array.isArray(stepRes?.formats)
        ? stepRes.formats
        : (clipText.length > 0 ? ['UnicodeText'] : []);
      const clipHasText = stepRes?.hasText !== undefined ? Boolean(stepRes.hasText) : clipText.length > 0;

      results.push({
        kind: act.kind,
        ...(stepOutcomeStatus ? { outcome: stepOutcomeStatus } : { outcome: 'executed' }),
        ...(act.resolvedPoint ? { point: formatActionPoint(act.resolvedPoint, coordinateMode) } : {}),
        ...(act.resolvedStart && act.resolvedEnd
          ? {
              start: formatActionPoint(act.resolvedStart, coordinateMode),
              end: formatActionPoint(act.resolvedEnd, coordinateMode),
            }
          : {}),
        ...(act.kind === 'clipboard_get' ? { text: clipText, hasText: clipHasText, formats: clipFormats } : {}),
        ...(act.kind === 'type' ? { mode: stepRes?.mode || act.mode || 'auto', length: stepRes?.length ?? String(act.text ?? '').length } : {}),
      });
      usedLocalSerialPath = true;
    }

    publishExecutedLastAction();

    const actSummary = {
      ok: true,
      targetId: target.id,
      executed,
      ...(planned > 0 ? { planned } : {}),
      ...(accepted > 0 ? { accepted } : {}),
      ...((planned > 0 || accepted > 0) && executed === 0 ? { dryRun: true } : {}),
      results,
      lastPoint,
      takeoverActive: ledger.takeoverActive,
    };

    if (!observeAfter) {
      return { output: JSON.stringify(actSummary, null, 2) };
    }

    const passiveBatch = !usedLocalSerialPath && rawActions.every(({ kind }) => kind === 'move' || kind === 'wait');
    try {
      await sleepMs(settleMs ?? (passiveBatch ? 0 : DEFAULT_ACT_SETTLE_MS), signal);
      const postObs = await captureTargetObservation({
        targetId: target.id,
        context,
        signal,
        recordObservation: true,
      });
      return formatObservationToolOutput(postObs, { actionResult: actSummary }, context?.imageIn !== false);
    } catch (obsErr) {
      if (signal?.aborted) throw obsErr;
      return {
        output: JSON.stringify({
          ok: true,
          targetId: target.id,
          actionResult: actSummary,
          observeAfterFailed: true,
          observeAfterError: stripDesktopErrorPrefix(obsErr?.message || String(obsErr)),
          observeAfterErrorCode: obsErr?.code || 'observe_failed',
        }, null, 2),
      };
    }
  }

  async function executeWindowsTool(args = {}, context = {}) {
    const action = args?.action || 'list';
    const signal = context?.signal;
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);

    const rtState = await resolveActiveDeviceRuntime({ signal });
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
            output: JSON.stringify({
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
            output: JSON.stringify(formatErrorPayload({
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
          output: JSON.stringify(formatErrorPayload({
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
          output: JSON.stringify(formatErrorPayload({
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
          output: JSON.stringify(formatErrorPayload({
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
              output: JSON.stringify(formatErrorPayload({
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
                  output: JSON.stringify(formatErrorPayload({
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
                output: JSON.stringify(formatErrorPayload({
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
            output: JSON.stringify({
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
            output: JSON.stringify(formatErrorPayload({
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
        output: JSON.stringify(formatErrorPayload({
          code: 'unsupported_capability',
          action,
          capability: `window.${action}`,
          ...(args?.targetId ? { targetId: args.targetId } : {}),
          message: `Mounted cua-devices runtime does not support window action "${action}".`,
        }), null, 2),
      };
    }

    if (action !== 'list') {
      if (emergencyState.latched) {
        return {
          isError: true,
          output: JSON.stringify(formatErrorPayload({
            code: 'emergency_stop_latched',
            action,
            emergencyLatched: true,
            emergencyEpoch: emergencyState.epoch,
            ...(args?.targetId ? { targetId: args.targetId } : {}),
            message: `Window ${action} blocked: Emergency Stop is latched.`,
          }), null, 2),
        };
      }
    }

    await ensureLocalDriverForSettings(settings);
    const drv = getDriver();
    await ensureDriverCapabilitiesLoaded(drv, { signal });
    const rawCaps = getRawDriverCapabilities(drv);
    const autoFallbackAllowed = isAutoFallbackEnabled(drv);

    if (action === 'list') {
      const supportsFullWindowList = rawCaps.includes('windows');
      const listDrv = (!supportsFullWindowList && autoFallbackAllowed) ? getAutoFallbackDriver() : drv;
      const res = await listDrv.listWindows(args?.query || '', { signal });
      const windows = (Array.isArray(res?.windows) ? res.windows : [])
        .map((w) => normalizeWindowRecord(w))
        .filter(Boolean);
      const partialMetadata = windows.some((w) => w.metadataComplete === false);
      return {
        output: JSON.stringify({
          ok: true,
          count: windows.length,
          metadataComplete: !partialMetadata,
          ...(partialMetadata ? { partialMetadata: true } : {}),
          windows,
        }, null, 2),
      };
    }

    if (action === 'rescue') {
      return {
        isError: true,
        output: JSON.stringify(formatErrorPayload({
          code: 'unsupported_capability',
          action: 'rescue',
          ...(args?.targetId ? { targetId: args.targetId } : {}),
          message: 'Window rescue requires the mounted Wave 0 Rust cua-devices runtime or UU window adapter.',
        }), null, 2),
      };
    }

    if (isAnyLocalTakeoverActive()) {
      return {
        isError: true,
        output: JSON.stringify(formatErrorPayload({
          code: 'human_takeover_active',
          action,
          targetId: selectedTargetId || 'local:primary',
          takeoverActive: true,
          controlledBy: 'human',
          localLocked: true,
          message: `Window ${action} denied: a local target is currently locked under Human Takeover.`,
        }), null, 2),
      };
    }
    if (settings.operationMode === 'background_strict') {
      return {
        isError: true,
        output: JSON.stringify(formatErrorPayload({
          code: 'background_strict_denied',
          action,
          targetId: selectedTargetId || 'local:primary',
          localLocked: isAnyLocalTakeoverActive(),
          message: `Window ${action} denied: operationMode is background_strict, so focusing or restoring windows is disabled.`,
        }), null, 2),
      };
    }
    const windowOpBusy = await checkActiveOperatorCollisionForTarget({
      isLocal: true,
      targetId: selectedTargetId || 'local:primary',
      settings,
      signal,
    });
    if (windowOpBusy) return windowOpBusy;

    const rawHandle = args?.hwnd || args?.windowId;
    if (!rawHandle || typeof rawHandle !== 'string' || !rawHandle.trim()) {
      return {
        isError: true,
        output: JSON.stringify(formatErrorPayload({
          code: 'missing_hwnd',
          action,
          message: `${action} requires hwnd or windowId.`,
        }), null, 2),
      };
    }

    const supportsFocus = rawCaps.includes('windows_focus') || rawCaps.includes('windows');
    const supportsRestore = rawCaps.includes('windows_restore') || rawCaps.includes('windows');
    const winDrv = action === 'focus'
      ? ((!supportsFocus && autoFallbackAllowed) ? getAutoFallbackDriver() : drv)
      : ((!supportsRestore && autoFallbackAllowed) ? getAutoFallbackDriver() : drv);

    const hwndText = rawHandle.trim();
    if (winDrv !== drv) {
      const residentMode = await resolveIpcResidentExecutionMode(drv, settings, { signal });
      if (residentMode === 'dry_run') {
        return {
          output: JSON.stringify({
            ok: true,
            action,
            dryRun: true,
            executed: 0,
            planned: 1,
            outcome: 'planned',
            window: { hwnd: hwndText, windowId: hwndText },
          }, null, 2),
        };
      }
    }

    let win;
    try {
      win = action === 'focus'
        ? await winDrv.focusWindow(hwndText, { signal })
        : await winDrv.restoreWindow(hwndText, { signal });
    } catch (winErr) {
      if (winErr?.code === 'unsupported') throw winErr;
      return {
        isError: true,
        output: JSON.stringify(normalizeWindowsError(winErr, action, hwndText), null, 2),
      };
    }

    if (win && typeof win === 'object' && win.ok === false) {
      return {
        isError: true,
        output: JSON.stringify(normalizeWindowsError(
          { code: win.code, message: win.message || win.error || `Window ${action} failed.` },
          action,
          hwndText,
        ), null, 2),
      };
    }

    const missingFullWindowFields = !win
      || !hasValidBounds(win?.bounds)
      || win?.isMinimized === undefined || win?.isMinimized === null
      || win?.isForeground === undefined || win?.isForeground === null
      || win?.isElevated === undefined || win?.isElevated === null
      || win?.dpi === undefined || win?.dpi === null || !Number.isFinite(Number(win?.dpi));
    let enrichmentWarning = null;
    if (missingFullWindowFields && (rawCaps.includes('windows') || autoFallbackAllowed)) {
      const enrichDrv = (!rawCaps.includes('windows') && autoFallbackAllowed)
        ? getAutoFallbackDriver()
        : drv;
      if (enrichDrv && typeof enrichDrv.listWindows === 'function') {
        try {
          const fallbackList = await enrichDrv.listWindows('', { signal });
          const targetHwndLower = String(win?.hwnd ?? win?.windowId ?? hwndText).toLowerCase();
          const matched = (Array.isArray(fallbackList?.windows) ? fallbackList.windows : [])
            .find((entry) => String(entry?.hwnd ?? entry?.windowId ?? '').toLowerCase() === targetHwndLower);
          if (matched) {
            const pickPositive = (a, b) => {
              if (a !== undefined && a !== null && Number.isFinite(Number(a)) && Number(a) > 0) return Number(a);
              if (b !== undefined && b !== null && Number.isFinite(Number(b)) && Number(b) > 0) return Number(b);
              return null;
            };
            const pickBool = (a, b) => {
              if (a !== undefined && a !== null) return Boolean(a);
              if (b !== undefined && b !== null) return Boolean(b);
              return null;
            };
            win = {
              ...matched,
              ...(win && typeof win === 'object' ? win : {}),
              bounds: hasValidBounds(win?.bounds) ? { ...win.bounds } : (hasValidBounds(matched.bounds) ? { ...matched.bounds } : null),
              dpi: pickPositive(win?.dpi, matched.dpi),
              scaleFactor: pickPositive(win?.scaleFactor, matched.scaleFactor),
              processId: pickPositive(win?.processId, matched.processId),
              isMinimized: pickBool(win?.isMinimized, matched.isMinimized),
              isMaximized: pickBool(win?.isMaximized, matched.isMaximized),
              isForeground: pickBool(win?.isForeground, matched.isForeground),
              isElevated: pickBool(win?.isElevated, matched.isElevated),
            };
          }
        } catch (enrichErr) {
          enrichmentWarning = stripDesktopErrorPrefix(enrichErr?.message || String(enrichErr));
        }
      }
    }

    win = normalizeWindowRecord(win || { hwnd: hwndText }, hwndText);

    let pinnedTargetId = null;
    if (args?.pinTarget && win?.hwnd) {
      pinnedTargetId = `local:window:${win.hwnd}`;
      noteLocalLedgerKey(pinnedTargetId);
      pinnedWindows.set(pinnedTargetId, {
        hwnd: win.hwnd,
        title: win.title || win.hwnd,
        bounds: hasValidBounds(win?.bounds) ? { ...win.bounds } : null,
        scaleFactor: win.scaleFactor ?? 1,
        dpi: win.dpi ?? 96,
      });
      fastSummaryCache.at = 0;
    }

    return {
      output: JSON.stringify({
        ok: true,
        action,
        window: win,
        metadataComplete: win?.metadataComplete !== false,
        ...(enrichmentWarning ? { enrichmentWarning } : {}),
        ...(pinnedTargetId ? { pinnedTargetId } : {}),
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
      if (rawKind === 'pointer_down') {
        if (!hasXY) return { error: 'pointer_down requires finite coordinates.' };
        return {
          kind: 'mouse_down',
          softPreempt,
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
          isRelease: false,
          envelope: env,
          actions: [{ kind: 'move', x, y }],
        };
      }
      if (rawKind === 'pointer_up' || rawKind === 'pointer_cancel') {
        return {
          kind: 'mouse_up',
          softPreempt: false,
          isRelease: rawKind === 'pointer_cancel' || env.reason === 'target_switch_release',
          reason: env.reason || rawKind,
          envelope: env,
          actions: [{ kind: 'mouse_up', ...(hasXY ? { x, y } : {}), button: env.button || 'left' }],
        };
      }
      if (rawKind === 'wheel') {
        return {
          kind: 'scroll',
          softPreempt: false,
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
          softPreempt: false,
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
        return {
          kind: 'key_up',
          softPreempt: false,
          isRelease: true,
          reason: env.reason || 'key_up',
          envelope: env,
          actions: [{ kind: 'key_up', key: keyVal, code: env.code || keyVal }],
        };
      }
      return { error: `Unsupported inputEnvelope kind: ${rawKind}` };
    }

    const src = (body.action && typeof body.action === 'object') ? body.action : body;
    const kind = typeof src.kind === 'string' ? src.kind.trim() : '';
    if (!kind) {
      return { error: 'Missing required panel action kind.' };
    }
    if (kind === 'click') {
      const x = Number(src.normX ?? src.norm1000X ?? src.x);
      const y = Number(src.normY ?? src.norm1000Y ?? src.y);
      if (!Number.isFinite(x) || !Number.isFinite(y)) {
        return { error: 'click requires finite coordinates.' };
      }
      return {
        kind: 'click',
        softPreempt: false,
        isRelease: false,
        actions: [{
          kind: 'click',
          x,
          y,
          button: src.button || 'left',
          count: src.count || 1,
          ...(Array.isArray(src.modifiers) && src.modifiers.length > 0 ? { modifiers: src.modifiers } : {}),
        }],
      };
    }
    if (kind === 'drag') {
      return {
        kind: 'drag',
        softPreempt: false,
        isRelease: false,
        actions: [{
          kind: 'drag',
          startX: Number(src.startNormX ?? src.startX) || 0,
          startY: Number(src.startNormY ?? src.startY) || 0,
          endX: Number(src.endNormX ?? src.endX) || 0,
          endY: Number(src.endNormY ?? src.endY) || 0,
          button: src.button || 'left',
          durationMs: src.durationMs || 180,
        }],
      };
    }
    if (kind === 'scroll') {
      return {
        kind: 'scroll',
        softPreempt: false,
        isRelease: false,
        actions: [{
          kind: 'scroll',
          x: Number(src.normX ?? src.norm1000X ?? src.x ?? 500),
          y: Number(src.normY ?? src.norm1000Y ?? src.y ?? 500),
          deltaX: Number(src.deltaX) || 0,
          deltaY: Number(src.deltaY) || 0,
        }],
      };
    }
    if (kind === 'key') {
      return {
        kind: 'key',
        softPreempt: false,
        isRelease: false,
        actions: [{
          kind: 'key',
          ...(src.keys !== undefined ? { keys: src.keys } : { key: String(src.key || '') }),
        }],
      };
    }
    if (kind === 'paste') {
      return {
        kind: 'paste',
        softPreempt: false,
        isRelease: false,
        actions: [{
          kind: 'type',
          text: String(src.text || ''),
          mode: 'clipboard',
          submit: Boolean(src.submit),
        }],
      };
    }
    if (kind === 'type') {
      return {
        kind: 'type',
        softPreempt: false,
        isRelease: false,
        actions: [{
          kind: 'type',
          text: String(src.text || ''),
          mode: src.mode || 'auto',
          submit: Boolean(src.submit),
        }],
      };
    }
    if (kind === 'move') {
      const x = Number(src.normX ?? src.norm1000X ?? src.x);
      const y = Number(src.normY ?? src.norm1000Y ?? src.y);
      if (!Number.isFinite(x) || !Number.isFinite(y)) {
        return { error: 'move requires finite coordinates.' };
      }
      return {
        kind: 'move',
        softPreempt: false,
        isRelease: false,
        actions: [{ kind: 'move', x, y }],
      };
    }
    if (kind === 'mouse_down' || kind === 'mouse_up') {
      const x = Number(src.normX ?? src.norm1000X ?? src.x);
      const y = Number(src.normY ?? src.norm1000Y ?? src.y);
      const hasXY = Number.isFinite(x) && Number.isFinite(y);
      return {
        kind,
        softPreempt: false,
        isRelease: kind === 'mouse_up',
        actions: [{ kind, ...(hasXY ? { x, y } : {}), button: src.button || 'left' }],
      };
    }
    if (kind === 'key_down' || kind === 'key_up') {
      const keyVal = typeof src.key === 'string' && src.key ? src.key : String(src.code || '');
      if (!keyVal) return { error: `${kind} requires key or code.` };
      return {
        kind,
        softPreempt: false,
        isRelease: kind === 'key_up',
        actions: [{
          kind,
          key: keyVal,
          code: src.code || keyVal,
          ...(Array.isArray(src.modifiers) && src.modifiers.length > 0 ? { modifiers: src.modifiers } : {}),
        }],
      };
    }
    if (kind === 'rotate' || kind === 'wake' || kind === 'sleep') {
      return {
        kind,
        softPreempt: false,
        isRelease: false,
        actions: [{ kind, ...(src.value !== undefined ? { value: src.value } : {}) }],
      };
    }
    return { error: `Unsupported panel action kind: ${String(kind)}` };
  }

  async function performPanelHumanAction(body = {}, context = {}, { fromHumanPanel = false } = {}) {
    const trustedHumanPanel = fromHumanPanel === true;
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    const parsedAction = parsePanelActionBody(body);
    if (parsedAction.error) {
      return {
        ok: false,
        code: 'invalid_action',
        message: parsedAction.error,
        targetId: body?.inputEnvelope?.targetId || body?.inputEnvelope?.targetKey || body?.targetId || selectedTargetId || null,
        executed: 0,
      };
    }
    const requestedTargetRaw = (typeof body.inputEnvelope?.targetId === 'string' && body.inputEnvelope.targetId.trim())
      || (typeof body.inputEnvelope?.targetKey === 'string' && body.inputEnvelope.targetKey.trim())
      || (typeof body.targetId === 'string' && body.targetId.trim())
      || null;
    const earlyRequestedTargetId = requestedTargetRaw;
    const earlySelectedTargetId = typeof selectedTargetId === 'string' && selectedTargetId.trim() ? selectedTargetId.trim() : '';
    const earlyTargetLooksLocal = earlyRequestedTargetId
      ? isLocalTargetId(earlyRequestedTargetId)
      : (!earlySelectedTargetId || isLocalTargetId(earlySelectedTargetId));
    const rtState = await resolveActiveDeviceRuntime({ signal: context?.signal });
    if (rtState.active) {
      const targetModKey = canonicalizeTargetKey(earlyRequestedTargetId || earlySelectedTargetId || 'local:primary');
      let rustActions = parsedAction.actions;
      let isReleaseAction = Boolean(parsedAction.isRelease);

      if (parsedAction.kind === 'key_down' && Array.isArray(parsedAction.actions) && parsedAction.actions.length === 1) {
        const ka = parsedAction.actions[0];
        const rawKeyVal = ka?.key;
        const keyName = rawKeyVal === ' ' ? 'Space' : String(rawKeyVal || ka?.code || '').trim();
        const lowKey = keyName.toLowerCase();
        if (MODIFIER_KEY_NAMES.has(lowKey)) {
          let state = panelPendingModifiers.get(targetModKey);
          if (!state) {
            state = { held: new Set(), used: false };
            panelPendingModifiers.set(targetModKey, state);
          }
          state.held.add(canonicalModifierName(keyName));
          return {
            ok: true,
            targetId: targetModKey,
            driverBackend: 'cua-devices',
            executed: 0,
            modifierDeferred: true,
          };
        }
        const state = panelPendingModifiers.get(targetModKey);
        const combinedMods = [];
        const seen = new Set();
        const pushMod = (m) => {
          const canon = canonicalModifierName(m);
          if (canon && !seen.has(canon.toLowerCase())) {
            seen.add(canon.toLowerCase());
            combinedMods.push(canon);
          }
        };
        if (state && state.held.size > 0) {
          for (const m of state.held) pushMod(m);
          state.used = true;
        }
        if (Array.isArray(ka?.modifiers)) {
          for (const m of ka.modifiers) pushMod(m);
        }
        rustActions = [{ kind: 'key', keys: [...combinedMods, keyName] }];
      } else if (parsedAction.kind === 'key_up' && Array.isArray(parsedAction.actions) && parsedAction.actions.length === 1) {
        const ka = parsedAction.actions[0];
        const rawKeyVal = ka?.key;
        const keyName = rawKeyVal === ' ' ? 'Space' : String(rawKeyVal || ka?.code || '').trim();
        const lowKey = keyName.toLowerCase();
        const reason = String(parsedAction.reason || parsedAction.envelope?.reason || '').trim();
        const isBulkRelease = reason === 'target_switch_release'
          || reason === 'blur'
          || reason === 'cancel'
          || reason === 'pointer_cancel';
        if (isBulkRelease) {
          panelPendingModifiers.delete(targetModKey);
          rustActions = [{ kind: 'release_all' }];
          isReleaseAction = true;
        } else if (MODIFIER_KEY_NAMES.has(lowKey)) {
          const canon = canonicalModifierName(keyName);
          const state = panelPendingModifiers.get(targetModKey);
          const wasUsed = Boolean(state?.used);
          if (state) {
            state.held.delete(canon);
            if (state.held.size === 0) panelPendingModifiers.delete(targetModKey);
          }
          if (wasUsed) {
            return {
              ok: true,
              targetId: targetModKey,
              driverBackend: 'cua-devices',
              executed: 0,
              released: true,
            };
          }
          rustActions = [{ kind: 'key', keys: [canon] }];
          isReleaseAction = false;
        } else {
          // Regular non-modifier key_up: the paired key_down already dispatched atomic ActionStep::Key.
          return {
            ok: true,
            targetId: targetModKey,
            driverBackend: 'cua-devices',
            executed: 0,
            released: true,
          };
        }
      }

      const res = await actViaDeviceRuntime({
        targetId: earlyRequestedTargetId,
        actions: rustActions,
        coordinateMode: body?.inputEnvelope?.coordinateMode || body?.coordinateMode || 'normalized_1000',
        observeAfter: false,
        requestId: body?.requestId || body?.callId || '',
        panelEnvelope: parsedAction.envelope || null,
        isRelease: isReleaseAction,
        fromHumanPanel: true,
        settings,
        context,
        signal: context?.signal ?? null,
      });
      return res;
    }
    if (earlyTargetLooksLocal && !localCleanupConfirmed) {
      const earlyTargetId = earlyRequestedTargetId || earlySelectedTargetId || 'local:primary';
      const earlyLedger = getLedgerEntry(canonicalLedgerKey(earlyTargetId, knownPrimaryMonitorId || 'local:monitor-0'));
      return localCleanupUnconfirmedResult(earlyTargetId, earlyLedger);
    }
    if (emergencyState.latched) {
      return {
        ok: false,
        code: 'emergency_stop_latched',
        message: 'Panel input blocked while Emergency Stop is latched.',
        targetId: earlyRequestedTargetId || earlySelectedTargetId || null,
        emergencyLatched: true,
        executed: 0,
      };
    }
    await ensureLocalDriverForSettings(settings);
    let target;
    let ledger;
    try {
      ({ target, ledger } = await resolveActiveTarget(requestedTargetRaw, { context, signal: context?.signal ?? null }));
    } catch (resolveError) {
      if (resolveError?.code === 'target_not_found'
        || resolveError?.code === 'target_unavailable'
        || resolveError?.code === 'window_enumeration_failed') {
        return {
          isError: true,
          ...formatErrorPayload({
            code: resolveError.code,
            message: resolveError.message,
            targetId: resolveError.targetId || requestedTargetRaw || selectedTargetId || null,
            ...(resolveError.frozenSelectedTargetId ? { frozenSelectedTargetId: resolveError.frozenSelectedTargetId } : {}),
            executed: 0,
          }),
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

    const kind = parsedAction.kind;
    const actions = parsedAction.actions;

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

    // For atomic soft takeover on remote/phone targets, submit takeover + first-DOWN in a single RPC
    // instead of firing a separate pre-flight takeover RPC; and never engage takeover on a release event.
    const atomicRemoteSoftPreempt = Boolean(target._provider && parsedAction.softPreempt);
    const needsHumanTakeoverUpgrade = !parsedAction.isRelease
      && !atomicRemoteSoftPreempt
      && (!ledger.takeoverActive
        || (trustedHumanPanel && (ledger.acquiredBy !== 'human' || (target._provider && !target.providerTakeoverActive))));
    if (needsHumanTakeoverUpgrade) {
      const takeoverRes = await applyTakeoverAction({
        targetId: target.id,
        takeoverActive: true,
        reason: parsedAction.softPreempt ? 'Soft touch takeover from Dive Preview' : 'Interactive input from Dive Preview',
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
      if (parsedAction.softPreempt) {
        ledger.takeoverKind = 'soft';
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

    let panelPlanned = 0;
    let panelExecuted = 0;
    if (target._provider) {
      const adaptedActions = adaptRemotePanelActions(actions, target);
      if (adaptedActions.length === 0) {
        return {
          ok: true,
          targetId: target.id,
          executed: 0,
          adaptedRelease: true,
          takeoverActive: ledger.takeoverActive,
          controlledBy: ledger.controlledBy,
        };
      }
      let remoteRes;
      const remotePanelBody = {
        targetId: target.id,
        coordinateMode: 'normalized_1000',
        actions: adaptedActions,
        overrideHumanTakeover: trustedHumanPanel,
        ...(parsedAction.softPreempt ? { softTakeover: true, takeoverKind: 'soft' } : {}),
        ...(parsedAction.envelope ? {
          subscriptionId: parsedAction.envelope.subscriptionId,
          epoch: parsedAction.envelope.epoch,
          geometryRev: parsedAction.envelope.geometryRev,
        } : {}),
      };
      try {
        remoteRes = await actProviderTarget(
          target._provider,
          remotePanelBody,
          {
            signal: context?.signal,
            fromHumanPanel: trustedHumanPanel,
            ...(injectedRemoteActTimeoutMs !== null ? { timeoutMs: injectedRemoteActTimeoutMs } : {}),
          },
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
      if (atomicRemoteSoftPreempt) {
        ledger.takeoverActive = true;
        ledger.controlledBy = 'human';
        ledger.acquiredBy = 'human';
        ledger.takeoverKind = 'soft';
        ledger.takeoverReason = 'Soft touch takeover from Dive Preview';
        ledger.takeoverUpdatedAtMs = Date.now();
        broadcastStreamEvent({
          type: 'takeover',
          targetId: target.id,
          takeoverActive: true,
          controlledBy: 'human',
          acquiredBy: 'human',
          takeoverKind: 'soft',
          reason: ledger.takeoverReason,
          control: { holder: 'human', kind: 'soft', epoch: Number(ledger.takeoverEpoch || 0) },
        });
      }
      const remotePanelResults = Array.isArray(remoteRes.results) ? remoteRes.results : [];
      const remotePanelDryRun = Boolean(remoteRes.dryRun);
      const remotePanelExecuted = remotePanelDryRun
        ? 0
        : (Number.isFinite(remoteRes.executed)
            ? Number(remoteRes.executed)
            : remotePanelResults.filter((r) => r?.ok !== false && r?.outcome !== 'planned' && r?.outcome?.status !== 'planned').length);
      const remotePanelPlanned = Number.isFinite(remoteRes.planned)
        ? Number(remoteRes.planned)
        : (remotePanelDryRun ? Math.max(1, remotePanelResults.length || resolved.length) : 0);
      panelExecuted += remotePanelExecuted;
      panelPlanned += remotePanelPlanned;
    } else {
      const drv = getDriver();
      await ensureDriverCapabilitiesLoaded(drv, { signal: context?.signal });
      const rawLocalCaps = getRawDriverCapabilities(drv);
      const autoFallbackAllowed = isAutoFallbackEnabled(drv);
      const writeOpts = {
        signal: context?.signal,
        ...(trustedHumanPanel ? { fromHumanPanel: true } : {}),
      };
      let panelIpcExecutionMode;
      const isPanelIpcFallbackDryRun = async () => {
        if (panelIpcExecutionMode === undefined) {
          panelIpcExecutionMode = await resolveIpcResidentExecutionMode(drv, settings, { signal: context?.signal });
        }
        return panelIpcExecutionMode === 'dry_run';
      };
      for (const act of resolved) {
        const stepDrv = (autoFallbackAllowed && actionNeedsAutoFallback(act, rawLocalCaps, target, { canUseBatch: false }))
          ? getAutoFallbackDriver()
          : drv;
        let stepRes = null;
        try {
          if (stepDrv !== drv && await isPanelIpcFallbackDryRun()) {
            panelPlanned += 1;
            continue;
          }
          if (act.kind === 'click') {
            stepRes = await stepDrv.mouseClick({
              screenX: act.resolvedPoint.screenX,
              screenY: act.resolvedPoint.screenY,
              button: act.button,
              count: act.count,
              modifiers: act.modifiers || [],
            }, writeOpts);
          } else if (act.kind === 'mouse_down') {
            if (typeof stepDrv.mouseDown === 'function') {
              const pt = act.resolvedPoint;
              stepRes = await stepDrv.mouseDown({
                hasCoords: Boolean(pt),
                screenX: pt?.screenX || 0,
                screenY: pt?.screenY || 0,
                button: act.button || 'left',
              }, writeOpts);
            } else {
              stepRes = { ok: false, code: 'unsupported_capability', message: 'Local driver does not support mouse_down.' };
            }
          } else if (act.kind === 'mouse_up') {
            if (typeof stepDrv.mouseUp === 'function') {
              const pt = act.resolvedPoint;
              stepRes = await stepDrv.mouseUp({
                hasCoords: Boolean(pt),
                screenX: pt?.screenX || 0,
                screenY: pt?.screenY || 0,
                button: act.button || 'left',
              }, writeOpts);
            } else if (parsedAction.isRelease && typeof stepDrv.releaseAllInputs === 'function') {
              stepRes = await stepDrv.releaseAllInputs(writeOpts);
            } else {
              stepRes = { ok: false, code: 'unsupported_capability', message: 'Local driver does not support mouse_up.' };
            }
          } else if (act.kind === 'drag') {
            stepRes = await stepDrv.mouseDrag({
              startX: act.resolvedStart.screenX,
              startY: act.resolvedStart.screenY,
              endX: act.resolvedEnd.screenX,
              endY: act.resolvedEnd.screenY,
              button: act.button,
              durationMs: act.durationMs,
            }, writeOpts);
          } else if (act.kind === 'scroll') {
            stepRes = await stepDrv.mouseScroll({
              screenX: act.resolvedPoint.screenX,
              screenY: act.resolvedPoint.screenY,
              deltaX: act.deltaX,
              deltaY: act.deltaY,
            }, writeOpts);
          } else if (act.kind === 'move') {
            stepRes = normalizeMoveDriverResult(await stepDrv.mouseMove(act.resolvedPoint.screenX, act.resolvedPoint.screenY, writeOpts));
          } else if (act.kind === 'key') {
            stepRes = await stepDrv.keyChord(act.keys !== undefined ? act.keys : act.key, writeOpts);
          } else if (act.kind === 'key_down') {
            if (typeof stepDrv.keyDown === 'function') {
              stepRes = await stepDrv.keyDown(act.key, writeOpts);
            } else {
              stepRes = await stepDrv.keyChord(act.key, writeOpts);
            }
          } else if (act.kind === 'key_up') {
            if (typeof stepDrv.keyUp === 'function') {
              stepRes = await stepDrv.keyUp(act.key, writeOpts);
            } else if (parsedAction.reason === 'target_switch_release' && typeof stepDrv.releaseAllInputs === 'function') {
              stepRes = await stepDrv.releaseAllInputs(writeOpts);
            } else {
              stepRes = { ok: true };
            }
          } else if (act.kind === 'type') {
            stepRes = await stepDrv.typeText({ text: act.text, mode: act.mode || 'auto', submit: act.submit }, writeOpts);
          } else {
            stepRes = { ok: false, code: 'unsupported_capability', message: `Local driver does not support panel action "${act.kind}".` };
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
            const uipiCleanup = await releaseInputsIfSupported(stepDrv, { signal: context?.signal });
            if (!uipiCleanup.ok && uipiCleanup.error) {
              ledger.lastTakeoverSignalError = uipiCleanup.error;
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
        const panelStepOutcome = typeof stepRes?.outcome?.status === 'string'
          ? stepRes.outcome.status.toLowerCase()
          : (typeof stepRes?.outcome === 'string' ? stepRes.outcome.toLowerCase() : null);
        if (panelStepOutcome === 'planned' || panelStepOutcome === 'accepted') {
          panelPlanned += 1;
        } else {
          panelExecuted += 1;
        }
      }
    }

    const panelIsDryRunOnly = panelExecuted === 0 && panelPlanned > 0;
    if (lastPoint && panelExecuted > 0) {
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
      control: {
        holder: ledger.takeoverActive ? 'human' : 'free',
        kind: ledger.takeoverActive ? (ledger.takeoverKind || (ledger.acquiredBy === 'agent' ? 'agent_pause' : 'manual_lock')) : 'soft',
        epoch: Number(ledger.takeoverEpoch || 0),
      },
      lastAction: panelIsDryRunOnly ? null : ledger.lastAction,
      ...(panelPlanned > 0 ? { executed: panelExecuted, planned: panelPlanned, ...(panelExecuted === 0 ? { dryRun: true } : {}) } : {}),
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
      activeSettings = normalizeDiveSettings(context.settings);
    }

    if (action === 'state') {
      const rtState = await resolveActiveDeviceRuntime({ signal: context?.signal });
      if (rtState.active) {
        let snap = await deviceRuntimeAdapter.snapshot({ signal: context?.signal });
        let inv = recordRustSnapshot(snap);
        const rawSettingsForPolicy = context?.settings ?? rawActiveSettings;
        if (hasExplicitControlPolicyConfig(rawSettingsForPolicy)) {
          const syncRes = await syncRustControlPolicyForSettings(activeSettings, {
            rawSettings: rawSettingsForPolicy,
            snap,
            targetKey: inv.selectedTargetId || 'local:primary',
            signal: context?.signal,
          });
          if (syncRes?.error) {
            const isUnknownDelivery = isUnknownDeliveryError(syncRes.error);
            return {
              ok: false,
              code: isUnknownDelivery ? 'delivery_unknown_after_send' : (syncRes.error?.code || 'control_policy_sync_failed'),
              ...(isUnknownDelivery ? { deliveryStatus: 'unknown', remoteRequestSent: true } : {}),
              message: redactRuntimeMessage(syncRes.error?.message || String(syncRes.error)),
            };
          }
          if (syncRes?.synced) {
            try {
              snap = await deviceRuntimeAdapter.snapshot({ signal: context?.signal });
              inv = recordRustSnapshot(snap);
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
        }
        const activeTarget = inv.targets.find((t) => t.id === inv.selectedTargetId) || null;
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
            observeGridOverlay: Boolean(caps.observeGridOverlay),
          },
          ...(getDeviceRuntimeDiagnostics() ? { deviceRuntime: getDeviceRuntimeDiagnostics() } : {}),
          emergencyLatched: emergencyState.latched,
          emergencyEpoch: emergencyState.epoch,
          selectedTargetId: inv.selectedTargetId,
          targets: inv.targets,
          providers: [],
          takeoverActive: Boolean(activeTarget?.takeoverActive),
          controlledBy: activeTarget?.controlledBy || 'agent',
          driverBackend: 'cua-devices',
          rustBridgeAvailable: true,
        };
      }
      const stateSettings = normalizeDiveSettings(context?.settings ?? activeSettings);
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
      const liveInv = overlayLiveLedger(inv);
      const strippedTargets = liveInv.targets.map(stripInternalTargetFields);
      const snapshot = projectLegacyInventoryToSnapshot({
        ...liveInv,
        targets: strippedTargets,
        emergencyLatched: emergencyState.latched,
        emergencyEpoch: emergencyState.epoch,
      });
      return {
        ok: true,
        snapshot,
        capabilities: {
          emergencyStop: false,
          lifecycle: false,
          windowRescue: false,
        },
        ...(getDeviceRuntimeDiagnostics() ? { deviceRuntime: getDeviceRuntimeDiagnostics() } : {}),
        emergencyLatched: emergencyState.latched,
        emergencyEpoch: emergencyState.epoch,
        selectedTargetId: inv.selectedTargetId,
        targets: strippedTargets,
        providers: inv.providers,
        virtualScreen: inv.virtualScreen,
        takeoverActive,
        controlledBy: takeoverActive ? 'human' : (ledger?.controlledBy || 'agent'),
        takeoverReason: ledger?.takeoverReason || (coreStopped ? 'Core session stopped' : null),
        coexistence,
        driverBackend: getDriverBackend(),
        rustBridgeAvailable: getDriverBackend() === 'rust-bridge' || Boolean(activeDriverSelection?.probe?.found),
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
        reason: body.reason || (nextActive ? 'Locked from Dive Preview' : null),
        ...(body.retryCleanup === true ? { retryCleanup: true } : {}),
      }, context, { fromHumanPanel });
      const parsed = JSON.parse(res.output);
      if (parsed && typeof parsed === 'object' && parsed.ok !== false) {
        const ctrlKind = parsed.takeoverActive ? (body.kind === 'soft' ? 'soft' : 'manual_lock') : 'soft';
        parsed.control = {
          holder: parsed.takeoverActive ? 'human' : 'free',
          kind: ctrlKind,
          epoch: Number(parsed.epoch || 0),
          cause: parsed.reason || null,
        };
      }
      return parsed;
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
        const rtState = await resolveActiveDeviceRuntime({ signal: context?.signal, forceProbe: true });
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
          target: body.target || '',
          op: body.op,
          owner: resolveCallOwner(context, 'dive-preview'),
          callId: resolveCallId(body.requestId || body.callId, 'panel'),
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
        const snap = await deviceRuntimeAdapter.snapshot({ signal: context?.signal }).catch(() => null);
        if (snap) recordRustSnapshot(snap);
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
      const rtState = await resolveActiveDeviceRuntime({ signal: context?.signal, forceProbe: true });
      const caps = getAdapterNegotiatedCapabilities();
      if (!rtState.active || !caps.emergencyStop) {
        return {
          ok: false,
          code: 'unsupported_capability',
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
        emergencyState.epoch = Number(transition.emergency_epoch || 0);
        emergencyState.reason = wantLatched ? (body.reason || 'panel_estop') : null;
        broadcastStreamEvent({
          type: 'stateChanged',
          emergencyLatched: emergencyState.latched,
          emergencyEpoch: emergencyState.epoch,
        });
        const snap = await deviceRuntimeAdapter.snapshot({ signal: context?.signal }).catch(() => null);
        if (snap && Number(snap.emergency_epoch || 0) >= emergencyState.epoch) {
          recordRustSnapshot(snap);
        } else if (snap) {
          recordRustSnapshot({
            ...snap,
            emergency_latched: emergencyState.latched,
            emergency_epoch: emergencyState.epoch,
          });
        }
        return {
          ok: true,
          emergencyLatched: emergencyState.latched,
          emergencyEpoch: emergencyState.epoch,
          transition,
          ...(snap ? { snapshot: snap } : {}),
        };
      } catch (err) {
        const isUnknownDelivery = isUnknownDeliveryError(err);
        return {
          ok: false,
          code: isUnknownDelivery ? 'delivery_unknown_after_send' : (err?.code || 'emergency_stop_failed'),
          ...(isUnknownDelivery
            ? { remoteRequestSent: true, deliveryStatus: 'unknown' }
            : { emergencyLatched: emergencyState.latched, emergencyEpoch: emergencyState.epoch }),
          message: redactRuntimeMessage(err?.message || 'Emergency Stop transition failed.'),
        };
      }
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
      if (obs.providerId === 'cua-devices') {
        return {
          ok: true,
          targetId: obs.targetId,
          dataUrl: `data:${obs.mimeType || 'image/png'};base64,${obs.imageBase64}`,
          imageSize: obs.imageSize,
          logicalSize: obs.logicalSize,
          cursorNorm,
          foregroundWindow: obs.foregroundWindow,
          takeoverActive: Boolean(obs.takeoverActive),
          controlledBy: obs.controlledBy || 'agent',
          lastAction: null,
          capturedAtMs: obs.capturedAtMs,
        };
      }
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

    return { ok: false, error: `Unsupported Dive panel action: ${String(action)}` };
  }

  async function openPanelStream(stream, args = {}, session, context = {}) {
    if (stream !== 'screen') {
      throw new Error(`Unsupported Dive panel stream: ${String(stream)}`);
    }
    const body = args && typeof args === 'object' ? args : {};
    const rtState = await resolveActiveDeviceRuntime({ signal: session.signal });
    if (rtState.active && typeof deviceRuntimeAdapter.subscribeScreen === 'function' && deviceRuntimeAdapter.supportsScreenStream?.()) {
      const snap = await deviceRuntimeAdapter.snapshot({ signal: session.signal });
      recordRustSnapshot(snap);
      let currentRecord = findSnapshotTargetRecord(snap, body.targetId || selectedTargetId || null);
      if (!currentRecord) {
        const err = new Error(body.targetId
          ? `Target "${body.targetId}" was not found in the active Rust cua-devices catalog.`
          : 'No targets are available in the active Rust cua-devices catalog.');
        err.code = 'target_not_found';
        throw err;
      }

      const baseOffer = encodeScreenOfferToRust({
        offers: body.offers,
        maxEdge: body.maxEdge ?? body.maxWidth ?? 1280,
        fps: body.fps ?? 16,
        bitrate: body.bitrate,
        maxBufferedFrames: body.maxBufferedFrames,
        maxBufferedBytes: body.maxBufferedBytes,
      });

      let closed = false;
      let paused = false;
      let subGeneration = 0;
      let activeSubAbort = null;
      let activeSubSessionAbortHandler = null;
      let activeRustStream = null;
      let currentTargetKey = currentRecord.key;
      let currentEpoch = 0;

      const teardownActiveSub = () => {
        subGeneration += 1;
        if (activeSubSessionAbortHandler && session.signal) {
          try { session.signal.removeEventListener('abort', activeSubSessionAbortHandler); } catch {}
          activeSubSessionAbortHandler = null;
        }
        if (activeSubAbort) {
          try { activeSubAbort.abort(new Error('Subscription replaced or closed')); } catch {}
          activeSubAbort = null;
        }
        if (activeRustStream) {
          try { activeRustStream.close?.(); } catch {}
          activeRustStream = null;
        }
      };

      const dispatchTranslatedFrame = (translated) => {
        if (closed || !translated) return;
        if (translated.kind === 'binary') {
          session.sendBinary(translated.bytes);
          return;
        }
        if (translated.kind === 'control' && translated.message) {
          if (translated.message.type === 'ready' && translated.message.epoch !== undefined) {
            currentEpoch = Number(translated.message.epoch) >>> 0;
          }
          session.sendText(translated.message);
        }
      };

      const pumpStreamLoop = async (rustStream, myGen, { readySeen = false } = {}) => {
        let sawReady = Boolean(readySeen);
        let sawTerminal = false;
        try {
          while (!closed && myGen === subGeneration && !session.signal?.aborted) {
            const next = await rustStream.next();
            if (next.done) {
              if (!closed && !paused && myGen === subGeneration && !session.signal?.aborted && !sawTerminal) {
                if (sawReady) {
                  session.sendText({
                    type: 'lost',
                    targetId: currentTargetKey,
                    targetKey: currentTargetKey,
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
              if (msgType === 'lost' || msgType === 'closed') sawTerminal = true;
            }
            dispatchTranslatedFrame(next.value);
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
          if (activeRustStream === rustStream) {
            try { rustStream.close?.(); } catch {}
            activeRustStream = null;
          }
        }
      };

      const openRustSubscription = async (targetRecord, runtimeInstance, { awaitReady = false } = {}) => {
        teardownActiveSub();
        if (closed || session.signal?.aborted) return null;
        const myGen = ++subGeneration;
        const subAbort = new AbortController();
        activeSubAbort = subAbort;
        if (session.signal) {
          const onSessionAbort = () => {
            try { subAbort.abort(session.signal.reason || new Error('Session aborted')); } catch {}
          };
          activeSubSessionAbortHandler = onSessionAbort;
          if (session.signal.aborted) {
            onSessionAbort();
          } else {
            session.signal.addEventListener('abort', onSessionAbort, { once: true });
          }
        }

        const binding = buildBindingFromTargetRecord(targetRecord, runtimeInstance);
        const rustStream = deviceRuntimeAdapter.subscribeScreen({
          binding,
          offer: baseOffer,
          signal: subAbort.signal,
        });
        activeRustStream = rustStream;

        if (!awaitReady) {
          void pumpStreamLoop(rustStream, myGen, { readySeen: false });
          return null;
        }

        let readyMsg = null;
        for (let step = 0; step < 8; step += 1) {
          const next = await rustStream.next();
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
            dispatchTranslatedFrame(next.value);
          } else {
            dispatchTranslatedFrame(next.value);
          }
        }
        if (!readyMsg) {
          const err = new Error('Screen stream did not emit a Ready control frame.');
          err.code = 'stream_missing_ready';
          throw err;
        }
        void pumpStreamLoop(rustStream, myGen, { readySeen: true });
        return readyMsg;
      };

      const cleanup = () => {
        if (closed) return;
        closed = true;
        session.signal?.removeEventListener?.('abort', cleanup);
        teardownActiveSub();
        liveStreamSubscribers.delete(subscriber);
      };

      const subscriber = {
        sendMeta(meta) {
          if (closed) return;
          session.sendText(meta);
        },
        nudgeFrame() {},
        close: cleanup,
      };
      liveStreamSubscribers.add(subscriber);
      session.signal?.addEventListener?.('abort', cleanup, { once: true });

      let initialReadyMsg;
      try {
        initialReadyMsg = await openRustSubscription(currentRecord, snap.runtime_instance, { awaitReady: true });
      } catch (err) {
        cleanup();
        throw err;
      }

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

      return {
        result: {
          protocol: 'dive.screen.v2',
          headerFormat: 'dive.screen.v2',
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
            if ((msg?.type === 'bind' || msg?.type === 'selectTarget') && typeof (msg.target || msg.targetId) === 'string') {
              const nextKey = canonicalizeTargetKey(msg.target || msg.targetId);
              if (!nextKey) return;
              void (async () => {
                try {
                  const selReceipt = await deviceRuntimeAdapter.lifecycle({
                    target: nextKey,
                    op: 'select',
                    owner: resolveCallOwner(context, 'dive-preview'),
                    callId: resolveCallId('', 'panel-bind'),
                    signal: session.signal,
                  });
                  if (isLifecycleReceiptFailure(selReceipt)) {
                    if (!closed) {
                      session.sendText({
                        type: 'streamError',
                        ok: false,
                        targetId: nextKey,
                        code: selReceipt.error_code || `lifecycle_${selReceipt.status}`,
                        message: redactRuntimeMessage(
                          selReceipt.error_message || `Selecting target "${nextKey}" failed (${selReceipt.status}).`,
                        ),
                      });
                    }
                    return;
                  }
                  const nextSnap = await deviceRuntimeAdapter.snapshot({ signal: session.signal });
                  recordRustSnapshot(nextSnap);
                  const nextRec = findSnapshotTargetRecord(nextSnap, nextKey);
                  if (!nextRec) {
                    if (!closed) {
                      session.sendText({
                        type: 'streamError',
                        ok: false,
                        targetId: nextKey,
                        code: 'target_not_found',
                        message: `Target "${nextKey}" was not found in the active Rust cua-devices catalog.`,
                      });
                    }
                    return;
                  }
                  currentRecord = nextRec;
                  currentTargetKey = nextRec.key;
                  selectedTargetId = nextRec.key;
                  if (!paused && !closed) {
                    await openRustSubscription(nextRec, nextSnap.runtime_instance, { awaitReady: false });
                  }
                } catch (err) {
                  if (!closed && !session.signal?.aborted) {
                    session.sendText({
                      type: 'streamError',
                      ok: false,
                      targetId: nextKey,
                      code: err?.code || 'stream_bind_failed',
                      message: redactRuntimeMessage(err?.message || String(err)),
                    });
                  }
                }
              })();
            } else if (msg?.type === 'pause' || msg?.type === 'setPaused') {
              const nextPaused = Boolean(msg.paused);
              if (paused !== nextPaused) {
                paused = nextPaused;
                if (paused) {
                  teardownActiveSub();
                } else if (!closed) {
                  void (async () => {
                    const freshSnap = await deviceRuntimeAdapter.snapshot({ signal: session.signal }).catch(() => null);
                    if (freshSnap) recordRustSnapshot(freshSnap);
                    const rec = freshSnap ? (findSnapshotTargetRecord(freshSnap, currentTargetKey) || currentRecord) : currentRecord;
                    const inst = freshSnap?.runtime_instance || snap.runtime_instance;
                    if (!closed && !paused) {
                      await openRustSubscription(rec, inst, { awaitReady: false });
                    }
                  })();
                }
              }
            } else if (msg?.type === 'requestKeyframe' || msg?.type === 'nudgeFrame') {
              if (!closed && !paused) {
                void (async () => {
                  const freshSnap = await deviceRuntimeAdapter.snapshot({ signal: session.signal }).catch(() => null);
                  if (freshSnap) recordRustSnapshot(freshSnap);
                  const rec = freshSnap ? (findSnapshotTargetRecord(freshSnap, currentTargetKey) || currentRecord) : currentRecord;
                  const inst = freshSnap?.runtime_instance || snap.runtime_instance;
                  if (!closed && !paused) {
                    await openRustSubscription(rec, inst, { awaitReady: false });
                  }
                })();
              }
            } else if (msg?.type === 'close') {
              cleanup();
            } else if (msg?.type === 'humanAction') {
              const { fromHumanPanel: _ignoredFlag, overrideHumanTakeover: _ignoredOverride, ...actionPayload } = msg;
              const actionEpoch = currentEpoch;
              const actionTargetId = currentTargetKey;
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
                      message: redactRuntimeMessage(res.message || res.error || 'Input failed'),
                      ...(res.executed !== undefined ? { executed: res.executed } : {}),
                    });
                  } else if (res && res.ok === true) {
                    session.sendText({
                      type: 'actionResult',
                      ok: true,
                      targetId: res.targetId || actionTargetId,
                      epoch: actionEpoch,
                      kind: actionKind,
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
                      message: redactRuntimeMessage(err?.message || 'Input failed'),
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

    let currentTargetId = body.targetId || selectedTargetId || 'local:primary';
    const maxWidth = Math.min(5120, Math.max(320, Math.round(Number(body.maxWidth) || 1280)));
    const reqFps = Number(body.fps) || 16;
    const intervalMs = Math.min(2000, Math.max(16, Math.round(1000 / Math.min(60, Math.max(1, reqFps)))));
    const maxBufferedBytes = body.maxBufferedBytes !== undefined && Number.isFinite(Number(body.maxBufferedBytes))
      ? Math.max(0, Math.round(Number(body.maxBufferedBytes)))
      : Math.round(1.5 * 1024 * 1024);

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
      if (maxBufferedBytes > 0 && typeof session.bufferedAmount === 'function' && session.bufferedAmount() > maxBufferedBytes) {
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
        const nextLedger = getLedgerEntry(canonicalLedgerKey(nextId, knownPrimaryMonitorId || 'local:monitor-0'));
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
          takeoverActive: Boolean(nextLedger?.takeoverActive),
          controlledBy: nextLedger?.controlledBy || 'agent',
          control: buildStreamControlSnapshot(resolvedTarget, nextLedger),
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
        takeoverActive: ledger.takeoverActive,
        controlledBy: ledger.controlledBy,
        control: buildStreamControlSnapshot(target, ledger),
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
      activeSettings = normalizeDiveSettings(appContext.settings);
      syncOperatorMcpPoolConfig(activeSettings);
    }
    await ensureLocalDriverForSettings(activeSettings);
    await ensureSelectionLoaded({ kikiHome: appContext.userHome ? path.join(appContext.userHome, '.kiki') : undefined });
    if (deviceRuntimeAdapter?.isMounted?.()) {
      const rt = await resolveActiveDeviceRuntime({ signal: appContext.signal }).catch(() => null);
      if (rt?.active && hasExplicitControlPolicyConfig(appContext.settings)) {
        await syncRustControlPolicyForSettings(activeSettings, {
          rawSettings: appContext.settings,
          signal: appContext.signal,
        });
      }
    }
    appContext.signal?.addEventListener?.('abort', () => {
      void dispose();
    }, { once: true });
    return { ok: true };
  }

  async function dispose() {
    for (const child of activeOperatorFollowChildren.keys()) {
      // Gently close follow observer CLI processes only; never tree-kill a shared daemon.
      try { child.kill(); } catch {}
    }
    activeOperatorFollowChildren.clear();
    if (ownsOperatorMcpPool) {
      await operatorMcpPool.dispose();
    }
    for (const sub of Array.from(liveStreamSubscribers)) {
      try { sub.sendMeta?.({ type: 'closing' }); } catch {}
      try { sub.close?.(); } catch {}
    }
    liveStreamSubscribers.clear();
    rustLastFrameRefs.clear();
    rustSnapshotCache.value = null;
    rustSnapshotCache.raw = null;
    rustSnapshotCache.at = 0;
    rustSnapshotCache.runtimeInstance = null;
    panelPendingModifiers.clear();
    try { deviceRuntimeAdapter?.dispose?.(); } catch {}
    await disposeAutoFallbackDriver();
    if (driver) {
      const d = driver;
      driver = null;
      activeDriverSelection = null;
      activeDriverKind = null;
      await d.dispose();
    }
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
      output: JSON.stringify(payload, null, 2),
    };
  }

  async function runOperatorTargetPreChecks(scope, { settings, context, signal }) {
    const rtState = await resolveActiveDeviceRuntime({ signal });
    if (rtState.active) {
      const snap = await deviceRuntimeAdapter.snapshot({ signal });
      recordRustSnapshot(snap);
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
            && (r.control?.holder === 'human' || r.control?.kind === 'agent_pause'),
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
        if (rec && (rec.control?.holder === 'human' || rec.control?.kind === 'agent_pause')) {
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

    if (scope.touchesLocal) {
      if (!localCleanupConfirmed) {
        return formatOperatorRequestErrorResult({
          error: 'takeover_cleanup_unconfirmed',
          detail: 'Operator task blocked: previous local stop/input-release cleanup is unconfirmed.',
        });
      }
      if (scope.writesLocal && isAnyLocalTakeoverActive()) {
        const lockedEntry = getActiveLocalTakeoverLedger();
        return formatOperatorRequestErrorResult({
          error: 'human_takeover_active',
          detail: lockedEntry?.takeoverReason
            ? `Operator task blocked: local desktop is locked under Human Takeover (${lockedEntry.takeoverReason}).`
            : 'Operator task blocked: local desktop is currently locked under Human Takeover.',
        });
      }
      if (scope.writesLocal && settings.operationMode === 'background_strict') {
        return formatOperatorRequestErrorResult({
          error: 'background_strict_denied',
          detail: 'Operator task denied: operationMode is background_strict, so local desktop writes are disabled.',
        });
      }
    }

    for (const remoteRef of scope.remoteTargets) {
      if (!remoteRef.targetId || remoteRef.targetId.toLowerCase() === 'auto' || !remoteRef.writes) continue;
      const existingLedger = targetLedger.get(remoteRef.targetId);
      if (existingLedger?.takeoverActive && existingLedger.acquiredBy === 'agent') {
        return formatOperatorRequestErrorResult({
          error: 'human_takeover_active',
          detail: `Operator task blocked: remote target "${remoteRef.targetId}" is locked under Human Takeover.`,
        });
      }
      let liveChecked = false;
      try {
        const remoteLookup = await resolveRemoteTarget(remoteRef.targetId, {
          context,
          signal,
          fast: false,
        });
        if (remoteLookup?.target) {
          liveChecked = true;
          if (remoteLookup.target.providerTakeoverActive) {
            const remoteLedger = getLedgerEntry(remoteRef.targetId);
            remoteLedger.takeoverActive = true;
            remoteLedger.controlledBy = 'human';
            remoteLedger.acquiredBy = 'human';
            return formatOperatorRequestErrorResult({
              error: 'human_takeover_active',
              detail: `Operator task blocked: remote target "${remoteRef.targetId}" is locked under Human Takeover on its provider.`,
            });
          }
          if (existingLedger?.takeoverActive && existingLedger.acquiredBy !== 'agent') {
            existingLedger.takeoverActive = false;
            existingLedger.controlledBy = remoteLookup.target.controlledBy || 'agent';
            existingLedger.acquiredBy = null;
            existingLedger.takeoverReason = null;
          }
        }
      } catch {
        // Remote provider bus lookup is best-effort; fall back to local ledger when unavailable.
      }
      if (!liveChecked && existingLedger?.takeoverActive) {
        return formatOperatorRequestErrorResult({
          error: 'human_takeover_active',
          detail: `Operator task blocked: remote target "${remoteRef.targetId}" is locked under Human Takeover.`,
        });
      }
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

  async function maybeAutoStartOperatorDaemon({
    ipcEndpoint = '',
    configPath = '',
    binaryPath = '',
    bridgeBinaryPath = '',
    signal = null,
  } = {}) {
    return ensureDiveDaemonStarted({
      ipcEndpoint,
      configPath,
      binaryPath,
      bridgeBinaryPath,
      env,
      hostPlatform: platform,
      ...(homeDir !== undefined ? { homeDir } : {}),
      ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
      signal,
      singleFlightMap: daemonStartInFlight,
      ...(resolveCliSpawnProcess() ? { spawnProcess: resolveCliSpawnProcess() } : {}),
    });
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

    const effectiveEndpoint = resolveEffectiveIpcEndpoint();
    const bridgeBin = activeDriverSelection?.binaryPath || settings.bridgeBinaryPath || '';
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
      ipcEndpoint: effectiveEndpoint,
      binaryPath: settings.cliBinaryPath,
      bridgeBinaryPath: bridgeBin,
      env,
      hostPlatform: platform,
      ...(homeDir !== undefined ? { homeDir } : {}),
      ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
      signal,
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
          takeoverCancelRequested: false,
          cancelInFlight: null,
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
      ...(resolveCliSpawnProcess() ? { spawnProcess: resolveCliSpawnProcess() } : {}),
    });

    let runRes = await dispatchV1Contract();
    if (isColdDaemonOfflineResult(runRes)) {
      if (trackedEntry) {
        deleteTrackedOperatorEntry(trackedEntry);
        trackedEntry = null;
      }
      const startRes = await maybeAutoStartOperatorDaemon({
        ipcEndpoint: effectiveEndpoint,
        configPath,
        binaryPath: settings.cliBinaryPath,
        bridgeBinaryPath: bridgeBin,
        signal,
      });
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

    // If panel takeover arrived during admission of a detached task, ensure it settles via directional cancel.
    if (runRes.kind === 'task_view' && runRes.payload.state !== 'finished' && trackedEntry?.takeoverCancelRequested) {
      const settled = await cancelTrackedOperatorTask(trackedEntry, {
        reason: trackedEntry.takeoverCancelReason || 'human_takeover',
        settings,
      });
      if (settled.taskView) {
        return {
          output: JSON.stringify(settled.taskView, null, 2),
        };
      }
    }

    return {
      output: JSON.stringify(runRes.payload, null, 2),
    };
  }

  async function resolveSessionTargetScopeForV2Run(sessionId, { settings, effectiveEndpoint, configPath = '', bridgeBin, signal }) {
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
      ipcEndpoint: effectiveEndpoint,
      configPath,
      binaryPath: settings.cliBinaryPath || '',
      bridgeBinaryPath: bridgeBin,
      env,
      hostPlatform: platform,
      ...(homeDir !== undefined ? { homeDir } : {}),
      ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
      rpcTimeoutMs: 2_000,
      signal,
      mcpPool: resolveOperatorMcpPool(settings),
      noAutoLaunch: true,
      ...(resolveCliSpawnProcess() ? { spawnProcess: resolveCliSpawnProcess() } : {}),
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
      if (sess.active_task_id) rememberTaskProtocol(effectiveEndpoint, sess.active_task_id, 2);
      if (sess.head_task_id) rememberTaskProtocol(effectiveEndpoint, sess.head_task_id, 2);
      return { scope: built, targetSummary: sess.target_summary || '' };
    }
    return { scope: null };
  }

  async function executeOperatorV2Run({ request, detach, taskId, configPath }, context = {}) {
    const signal = context?.signal || null;
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    const effectiveEndpoint = resolveEffectiveIpcEndpoint();
    const bridgeBin = activeDriverSelection?.binaryPath || settings.bridgeBinaryPath || '';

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
      const resolved = await resolveSessionTargetScopeForV2Run(request.session_id, {
        settings,
        effectiveEndpoint,
        configPath,
        bridgeBin,
        signal,
      });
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

    const dispatchV2Run = () => runOperatorV2({
      request,
      detach,
      taskId,
      configPath: normalizedConfigPath,
      ipcEndpoint: effectiveEndpoint,
      binaryPath: settings.cliBinaryPath,
      bridgeBinaryPath: bridgeBin,
      env,
      hostPlatform: platform,
      ...(homeDir !== undefined ? { homeDir } : {}),
      ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
      ...(configuredRpcTimeoutMs !== undefined ? { rpcTimeoutMs: configuredRpcTimeoutMs } : {}),
      signal,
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
          takeoverCancelRequested: false,
          cancelInFlight: null,
          followChild: null,
          lastReceipt: null,
          createdAtMs: Date.now(),
          updatedAtMs: Date.now(),
        };
        activeOperatorTasks.set(mapKey, trackedEntry);
      },
      onRunAck: (ack) => {
        if (ack.task_id) rememberTaskProtocol(effectiveEndpoint, ack.task_id, 2);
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
      ...(resolveCliSpawnProcess() ? { spawnProcess: resolveCliSpawnProcess() } : {}),
    });

    let runRes = await dispatchV2Run();
    if (isColdDaemonOfflineResult(runRes)) {
      if (trackedEntry) {
        deleteTrackedOperatorEntry(trackedEntry);
        trackedEntry = null;
      }
      const startRes = await maybeAutoStartOperatorDaemon({
        ipcEndpoint: effectiveEndpoint,
        configPath: normalizedConfigPath,
        binaryPath: settings.cliBinaryPath,
        bridgeBinaryPath: bridgeBin,
        signal,
      });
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

    // If panel takeover arrived during admission of a detached started v2 task, settle via directional cancel.
    if (
      runRes.kind === 'run_ack'
      && runRes.payload?.disposition === 'started'
      && runRes.payload?.task_view?.state !== 'finished'
      && trackedEntry?.takeoverCancelRequested
    ) {
      const settled = await cancelTrackedOperatorTask(trackedEntry, {
        reason: trackedEntry.takeoverCancelReason || 'human_takeover',
        settings,
      });
      if (settled.cancelResponse) {
        return {
          output: JSON.stringify(settled.cancelResponse, null, 2),
        };
      }
    }

    return {
      output: JSON.stringify(runRes.payload, null, 2),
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
        output: JSON.stringify(chunk, null, 2),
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
    const signal = context?.signal || null;
    const settings = normalizeDiveSettings(context?.settings ?? activeSettings);
    const taskIdForLookup = checked.control.task_id || '';
    const tracked = taskIdForLookup ? findTrackedOperatorEntryByTaskId(taskIdForLookup) : null;
    const effectiveEndpoint = tracked?.ipcEndpoint || resolveEffectiveIpcEndpoint();
    const binaryPath = tracked?.binaryPath || settings.cliBinaryPath || '';
    const bridgeBin = activeDriverSelection?.binaryPath || settings.bridgeBinaryPath || '';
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
          ipcEndpoint: effectiveEndpoint,
          binaryPath,
          bridgeBinaryPath: bridgeBin,
          env,
          hostPlatform: platform,
          ...(homeDir !== undefined ? { homeDir } : {}),
          ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
          signal,
          ...(resolveCliSpawnProcess() ? { spawnProcess: resolveCliSpawnProcess() } : {}),
        });
      }
      const configuredRpcTimeoutMs = resolveOperatorRpcTimeoutMs(settings);
      let res = await runOperatorControlV2({
        control: checked.control,
        ipcEndpoint: effectiveEndpoint,
        configPath: tracked?.configPath || '',
        binaryPath,
        bridgeBinaryPath: bridgeBin,
        env,
        hostPlatform: platform,
        ...(homeDir !== undefined ? { homeDir } : {}),
        ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
        ...(configuredRpcTimeoutMs !== undefined ? { rpcTimeoutMs: configuredRpcTimeoutMs } : {}),
        signal,
        mcpPool: resolveOperatorMcpPool(settings),
        noAutoLaunch: true,
        ...(resolveCliSpawnProcess() ? { spawnProcess: resolveCliSpawnProcess() } : {}),
      });
      if (
        !res.ok
        && checked.protocolVersion === 'auto'
        && !isKnownV2
        && res.requestError?.error === 'operator_v2_unsupported'
      ) {
        res = await runOperatorControl({
          control: checked.control,
          ipcEndpoint: effectiveEndpoint,
          binaryPath,
          bridgeBinaryPath: bridgeBin,
          env,
          hostPlatform: platform,
          ...(homeDir !== undefined ? { homeDir } : {}),
          ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
          signal,
          ...(resolveCliSpawnProcess() ? { spawnProcess: resolveCliSpawnProcess() } : {}),
        });
      }
      return res;
    };

    let controlRes = await dispatchControl();
    if (isColdDaemonOfflineResult(controlRes)) {
      const startRes = await maybeAutoStartOperatorDaemon({
        ipcEndpoint: effectiveEndpoint,
        configPath: tracked?.configPath || '',
        binaryPath,
        bridgeBinaryPath: bridgeBin,
        signal,
      });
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
      output: JSON.stringify(controlRes.payload, null, 2),
    };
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

    if (!localCleanupConfirmed) {
      return localCleanupUnconfirmedActResult(executionTargetId);
    }
    const localOpBusy = await checkActiveOperatorCollisionForTarget({
      isLocal: true,
      targetId: executionTargetId,
      settings,
      signal,
      skipColdSync: true,
    });
    if (localOpBusy) return localOpBusy;
    if (isAnyLocalTakeoverActive()) {
      const lockedEntry = getActiveLocalTakeoverLedger();
      return {
        isError: true,
        output: JSON.stringify(formatErrorPayload({
          code: 'human_takeover_active',
          targetId: executionTargetId,
          executionTargetId,
          takeoverActive: true,
          controlledBy: 'human',
          reason: lockedEntry?.takeoverReason || 'Human Takeover is active on the local desktop.',
          message: 'dive_run blocked: local desktop is currently locked under Human Takeover. Wait for the user to release takeover in Dive Preview.',
        }), null, 2),
      };
    }
    if (settings.operationMode === 'background_strict') {
      return {
        isError: true,
        output: JSON.stringify(formatErrorPayload({
          code: 'background_strict_denied',
          targetId: executionTargetId,
          executionTargetId,
          message: 'dive_run denied: operationMode is background_strict, so shared foreground desktop automation is disabled.',
        }), null, 2),
      };
    }

    const entryLocalTakeoverEpoch = localTakeoverEpoch;
    const entryLocalAbortSignal = localTakeoverAbortController.signal;
    const runSignal = signal
      ? AbortSignal.any([signal, entryLocalAbortSignal])
      : entryLocalAbortSignal;

    const cliRes = await runDiveCli({
      prompt: args?.prompt,
      configPath: args?.configPath,
      headless: args?.headless !== undefined ? Boolean(args.headless) : true,
      reasoningEffort: args?.reasoningEffort,
      timeoutMs: args?.timeoutMs,
      binaryPath: settings.cliBinaryPath,
      env,
      hostPlatform: platform,
      ...(homeDir !== undefined ? { homeDir } : {}),
      ...(cliRepoRoot !== undefined ? { repoRoot: cliRepoRoot } : {}),
      signal: runSignal,
      ...(cliSpawnProcess ? { spawnProcess: cliSpawnProcess } : (spawnProcess ? { spawnProcess } : {})),
    });

    if (localTakeoverEpoch !== entryLocalTakeoverEpoch || entryLocalAbortSignal.aborted) {
      const lockedEntry = getActiveLocalTakeoverLedger();
      return {
        isError: true,
        output: JSON.stringify(formatErrorPayload({
          code: 'human_takeover_active',
          interruptedByTakeover: true,
          targetId: executionTargetId,
          executionTargetId,
          takeoverActive: isAnyLocalTakeoverActive(),
          controlledBy: isAnyLocalTakeoverActive() ? 'human' : 'agent',
          reason: lockedEntry?.takeoverReason || 'Human Takeover interrupted the in-flight dive_run session.',
          message: 'dive_run was stopped immediately because Human Takeover was engaged on the local desktop.',
          ...(cliRes?.binaryPath ? { binaryPath: cliRes.binaryPath } : {}),
          ...(cliRes?.elapsedMs !== undefined ? { elapsedMs: cliRes.elapsedMs } : {}),
        }), null, 2),
      };
    }

    if (!cliRes.ok) {
      return {
        isError: true,
        output: JSON.stringify({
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
        output: JSON.stringify({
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
        output: JSON.stringify({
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
    handlePanelRequest,
    openPanelStream,
  };
}
