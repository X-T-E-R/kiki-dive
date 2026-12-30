/**
 * Thin Versioned IPC Boundary for the Wave 0 Rust `cua-devices` Sub-Endpoint.
 *
 * Aligns 1:1 with the compiled Rust wire schema in:
 *   - `crates/cua-devices/src/ipc.rs` (`DeviceIpcWireRequest`, `DeviceIpcRequest`,
 *     `DeviceIpcResponse`, `WireScreenStreamFrame`)
 *   - `crates/cua-devices/src/model.rs` (`CatalogScope`, `LifecycleRequest`,
 *     `ActionEnvelope`, `ObserveOptions`, `ControlState`, `DeviceError`)
 *   - `crates/cua-devices/src/stream.rs` (`ScreenOffer`, `ScreenReady`, `ScreenMeta`,
 *     `ScreenLost`)
 *
 * Strictly a thin codec/projection boundary:
 *   - Zero self-maintained capability tables (capabilities come from `handshake_ack`)
 *   - Zero duplicate physical-domain arbitration (Rust `TargetRecord.input_domains` is authoritative)
 *   - Fails honestly with `device_runtime_not_mounted` when no live Rust transport is attached
 */

import { defaultScrollCenter } from './coordinates.mjs';

export const DEVICE_IPC_PROTOCOL_VERSION = 1;

export const LIFECYCLE_OPS = Object.freeze([
  'refresh',
  'select',
  'pair',
  'connect',
  'disconnect',
  'reconnect',
  'forget',
  'bind',
  'open_client',
]);

export const DELIVERY_STATUSES = Object.freeze([
  'not_dispatched',
  'accepted',
  'executed_with_evidence',
  'unknown',
]);

const CONTROL_HOLDERS = new Set(['free', 'agent', 'human']);
const CONTROL_KINDS = new Set(['soft', 'manual_lock', 'agent_pause']);
const SECRET_FIELD_RE = /^(password|vncPassword|pairingCode|pairCode|ticket|rfbTicket|busToken|token|secret|apiKey)$/i;

export class DeviceIpcError extends Error {
  constructor(code, message, details = {}) {
    super(message || code);
    this.name = 'DeviceIpcError';
    this.code = code || 'device_ipc_error';
    Object.assign(this, details);
  }
}

export function canonicalizeTargetKey(rawKey) {
  const trimmed = typeof rawKey === 'string' ? rawKey.trim() : '';
  if (!trimmed) return '';

  const lower = trimmed.toLowerCase();
  if (lower === 'local:primary' || lower === 'local:desktop') return 'local:primary';
  if (/^local:monitor-\d+$/i.test(trimmed)) return `local:monitor-${trimmed.slice('local:monitor-'.length)}`;
  if (/^local:window:/i.test(trimmed)) return `local:window:${trimmed.slice('local:window:'.length)}`;
  if (/^(\\\\.\\|\/\/\.\/)display\d+$/i.test(trimmed)) {
    const num = trimmed.replace(/^.*display/i, '');
    return `\\\\.\\DISPLAY${num}`;
  }

  const unwrapped = lower.startsWith('remote:') ? trimmed.slice('remote:'.length) : trimmed;
  const uLower = unwrapped.toLowerCase();

  if (uLower.startsWith('uuyc:')) return `uu-device:${unwrapped.slice('uuyc:'.length)}`;
  if (uLower.startsWith('uu-device:')) return `uu-device:${unwrapped.slice('uu-device:'.length)}`;
  if (uLower.startsWith('uu:')) return `uu:${unwrapped.slice('uu:'.length)}`;
  if (uLower.startsWith('pve:')) return `pve:${unwrapped.slice('pve:'.length)}`;
  if (uLower.startsWith('vnc:')) return `vnc:${unwrapped.slice('vnc:'.length)}`;
  if (uLower.startsWith('v42:')) return `v42:${unwrapped.slice('v42:'.length)}`;
  if (uLower.startsWith('android:')) return `phone:${unwrapped.slice('android:'.length)}`;
  if (uLower.startsWith('phone:')) return `phone:${unwrapped.slice('phone:'.length)}`;

  return trimmed;
}

export function assertNoSecretFields(obj, pathPrefix = '') {
  if (!obj || typeof obj !== 'object') return;
  if (Array.isArray(obj)) {
    for (let i = 0; i < obj.length; i += 1) {
      assertNoSecretFields(obj[i], `${pathPrefix}[${i}]`);
    }
    return;
  }
  for (const [key, value] of Object.entries(obj)) {
    const fieldPath = pathPrefix ? `${pathPrefix}.${key}` : key;
    if (SECRET_FIELD_RE.test(key) && value !== undefined && value !== null && value !== '') {
      throw new DeviceIpcError(
        'secret_persistence_forbidden',
        `Refusing to serialize transient secret field "${fieldPath}" into persistent storage.`,
        { field: fieldPath },
      );
    }
    if (value && typeof value === 'object') {
      assertNoSecretFields(value, fieldPath);
    }
  }
}

/**
 * Preserve u64/i64 wire integers (`rev`, `connection_generation`, `leaseEpoch`, `emergency_epoch`)
 * across JSON without silent IEEE-754 precision loss: safe integers stay numbers; BigInt or
 * out-of-range integers become exact decimal strings.
 */
export function encodeJsonSafeInt(raw, fallback = 0) {
  if (typeof raw === 'bigint') {
    if (raw >= 0n && raw <= BigInt(Number.MAX_SAFE_INTEGER)) {
      return Number(raw);
    }
    return raw.toString(10);
  }
  if (typeof raw === 'string') {
    const trimmed = raw.trim();
    if (/^\d+$/.test(trimmed)) {
      try {
        const bi = BigInt(trimmed);
        return bi <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(bi) : trimmed;
      } catch {
        return trimmed;
      }
    }
  }
  if (typeof raw === 'number' && Number.isFinite(raw)) {
    return Number.isSafeInteger(raw) ? raw : Math.trunc(raw).toString(10);
  }
  return fallback;
}

export function decodeProtocolU64(raw, fallback = 0) {
  if (typeof raw === 'bigint') {
    if (raw < 0n) return fallback;
    return raw <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(raw) : raw;
  }
  if (typeof raw === 'string') {
    const trimmed = raw.trim();
    if (/^\d+$/.test(trimmed)) {
      const bi = BigInt(trimmed);
      return bi <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(bi) : bi;
    }
    return fallback;
  }
  if (Number.isSafeInteger(raw) && raw >= 0) return raw;
  return fallback;
}

export function toWireU64(raw, fallback = 0) {
  return decodeProtocolU64(raw, fallback);
}

export function compareProtocolU64(a, b) {
  const ba = BigInt(encodeDecimalIntString(a, '0'));
  const bb = BigInt(encodeDecimalIntString(b, '0'));
  if (ba < bb) return -1;
  if (ba > bb) return 1;
  return 0;
}

export function jsonSafeClone(value) {
  if (typeof value === 'bigint') {
    return encodeJsonSafeInt(value);
  }
  if (value === null || value === undefined || typeof value !== 'object') {
    return value;
  }
  if (ArrayBuffer.isView(value) || value instanceof ArrayBuffer) {
    return value;
  }
  if (Array.isArray(value)) {
    return value.map((item) => jsonSafeClone(item));
  }
  const out = {};
  for (const [k, v] of Object.entries(value)) {
    if (v !== undefined) {
      out[k] = jsonSafeClone(v);
    }
  }
  return out;
}

export function encodeDecimalIntString(raw, fallback = '0') {
  if (typeof raw === 'bigint') return raw.toString(10);
  if (typeof raw === 'string' && /^\d+$/.test(raw.trim())) return raw.trim();
  if (typeof raw === 'number' && Number.isFinite(raw)) return String(Math.max(0, Math.trunc(raw)));
  return fallback;
}

/**
 * Build a versioned `DeviceIpcWireRequest` matching `crates/cua-devices/src/ipc.rs:53-62`.
 */
export function createDeviceIpcEnvelope(
  request,
  { protocolVersion = DEVICE_IPC_PROTOCOL_VERSION, hostToken = null, runtimeInstance = null } = {},
) {
  if (!request || typeof request !== 'object') {
    throw new DeviceIpcError('invalid_request', 'Device IPC request must be a plain object.');
  }
  const cleanInstance = typeof runtimeInstance === 'string' && runtimeInstance.trim()
    ? runtimeInstance.trim()
    : '';
  return {
    protocol_version: protocolVersion,
    request,
    ...(typeof hostToken === 'string' && hostToken ? { host_token: hostToken } : {}),
    ...(cleanInstance ? { runtime_instance: cleanInstance } : {}),
  };
}

/**
 * Unwrap tagged `DeviceIpcResponse` (`{ type, payload }`) matching `ipc.rs:175-192`.
 */
export function unwrapDeviceIpcResponse(raw, expectedType = null) {
  if (!raw || typeof raw !== 'object') {
    throw new DeviceIpcError('invalid_response', 'Device IPC response must be an object.');
  }
  if (raw.type === 'error') {
    throw parseDeviceIpcError(raw.payload);
  }
  if (typeof raw.type === 'string') {
    if (expectedType && raw.type !== expectedType) {
      throw new DeviceIpcError(
        'unexpected_response_type',
        `Expected DeviceIpcResponse type "${expectedType}", received "${raw.type}".`,
      );
    }
    return raw.payload;
  }
  // Allow bare golden fixture payloads when passed directly to decode helpers
  if (raw.code === 'protocol_version_mismatch' || (raw.ok === false && raw.code)) {
    throw parseDeviceIpcError(raw);
  }
  return raw;
}

export function parseDeviceIpcError(payload) {
  if (!payload || typeof payload !== 'object') {
    return new DeviceIpcError('device_ipc_error', String(payload || 'Unknown Device IPC error'));
  }
  const code = typeof payload.code === 'string' && payload.code.trim()
    ? payload.code.trim()
    : (typeof payload.error === 'string' ? payload.error : 'device_ipc_error');
  if (code === 'protocol_version_mismatch') {
    return new DeviceIpcError(
      'protocol_version_mismatch',
      `Device IPC protocol version mismatch: client v${payload.client_version} vs server v${payload.server_version}`,
      {
        client_version: payload.client_version,
        server_version: payload.server_version,
      },
    );
  }
  const message = typeof payload.message === 'string' && payload.message.trim()
    ? payload.message
    : (typeof payload.reason === 'string' && payload.reason.trim()
      ? payload.reason
      : (typeof payload.detail === 'string' && payload.detail.trim()
        ? payload.detail
        : (typeof payload.error_message === 'string' && payload.error_message.trim()
          ? payload.error_message
          : code)));
  return new DeviceIpcError(code, message, {
    ...(payload.capability ? { capability: payload.capability } : {}),
    ...(payload.target ? { target: payload.target } : {}),
    ...(payload.call_id ? { call_id: payload.call_id } : {}),
    ...(payload.domain ? { domain: payload.domain } : {}),
    ...(payload.epoch !== undefined ? { epoch: payload.epoch } : {}),
  });
}

/**
 * Decode a `uuid::Uuid` wire value from either 16-byte MessagePack bin (`rmp_serde`)
 * or a standard hyphenated UUID string (JSON fixtures / text codecs).
 * Never applied to arbitrary binary payloads such as PNG/JPEG/H.264 bytes.
 */
export function decodeUuid(raw) {
  if (typeof raw === 'string') {
    return raw.trim();
  }
  if (raw instanceof Uint8Array || ArrayBuffer.isView(raw)) {
    const view = raw instanceof Uint8Array
      ? raw
      : new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength);
    if (view.byteLength === 16) {
      let hex = '';
      for (let i = 0; i < 16; i += 1) {
        hex += view[i].toString(16).padStart(2, '0');
      }
      return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20, 32)}`;
    }
  }
  return '';
}

export function decodeBinding(raw) {
  if (!raw || typeof raw !== 'object') return null;
  return {
    runtime_instance: decodeUuid(raw.runtime_instance),
    key: typeof raw.key === 'string' ? raw.key : '',
    connection_generation: decodeProtocolU64(raw.connection_generation, 0),
    geometry_rev: decodeProtocolU64(raw.geometry_rev, 0),
  };
}

export function decodeFrameRef(raw) {
  if (!raw || typeof raw !== 'object') return null;
  return {
    ...raw,
    binding: decodeBinding(raw.binding),
    observation_id: decodeProtocolU64(raw.observation_id, 0),
    source_seq: decodeProtocolU64(raw.source_seq, 0),
    captured_at_ms: decodeProtocolU64(raw.captured_at_ms, 0),
    passive: Boolean(raw.passive),
  };
}

export function decodeDeviceLease(raw) {
  if (!raw || typeof raw !== 'object') return null;
  return {
    ...raw,
    lease_id: raw.lease_id,
    runtime_instance: decodeUuid(raw.runtime_instance),
  };
}

export function decodeHandshakeAck(raw) {
  const body = unwrapDeviceIpcResponse(raw, 'handshake_ack');
  if (!body || typeof body !== 'object') {
    throw new DeviceIpcError('invalid_handshake', 'Handshake ack must be an object.');
  }
  const protocolVersion = Number(body.protocol_version);
  if (!Number.isInteger(protocolVersion) || protocolVersion !== DEVICE_IPC_PROTOCOL_VERSION) {
    throw new DeviceIpcError(
      'protocol_version_mismatch',
      `Unsupported Device IPC protocol version: expected ${DEVICE_IPC_PROTOCOL_VERSION}, received ${body.protocol_version}`,
      {
        client_version: DEVICE_IPC_PROTOCOL_VERSION,
        server_version: Number.isInteger(protocolVersion) ? protocolVersion : null,
      },
    );
  }
  const runtimeInstance = decodeUuid(body.runtime_instance);
  if (!runtimeInstance) {
    throw new DeviceIpcError('invalid_handshake', 'Handshake ack missing runtime_instance.');
  }
  return {
    protocol_version: protocolVersion,
    runtime_instance: runtimeInstance,
    pid: Number.isInteger(body.pid) ? body.pid : null,
    capabilities: Array.isArray(body.capabilities) ? body.capabilities.filter((c) => typeof c === 'string') : [],
  };
}

export function decodeControlState(raw) {
  if (!raw || typeof raw !== 'object') {
    return {
      holder: 'free',
      kind: 'soft',
      epoch: 0,
      cause: null,
      owner_id: null,
      policy: null,
    };
  }
  return {
    holder: CONTROL_HOLDERS.has(raw.holder) ? raw.holder : 'free',
    kind: CONTROL_KINDS.has(raw.kind) ? raw.kind : 'soft',
    epoch: decodeProtocolU64(raw.epoch, 0),
    cause: typeof raw.cause === 'string' ? raw.cause : null,
    owner_id: typeof raw.owner_id === 'string' ? raw.owner_id : null,
    policy: typeof raw.policy?.auto_yield === 'boolean' && Number.isFinite(raw.policy.deadband_px)
      && typeof raw.policy.last_actor_wins === 'boolean' ? {
        auto_yield: raw.policy.auto_yield,
        deadband_px: raw.policy.deadband_px,
        last_actor_wins: raw.policy.last_actor_wins,
      } : null,
  };
}

export function decodeTargetRecord(raw) {
  if (!raw || typeof raw !== 'object' || typeof raw.key !== 'string') {
    throw new DeviceIpcError('invalid_target_record', 'TargetRecord missing key.');
  }
  const hasExplicitUsable = Boolean(
    raw.caps
    && typeof raw.caps === 'object'
    && Object.hasOwn(raw.caps, 'usable')
    && Array.isArray(raw.caps.usable),
  );
  return {
    key: raw.key,
    aliases: Array.isArray(raw.aliases) ? raw.aliases.filter((a) => typeof a === 'string') : [],
    kind: typeof raw.kind === 'string' ? raw.kind : 'unknown',
    label: typeof raw.label === 'string' ? raw.label : raw.key,
    origin: typeof raw.origin === 'string' ? raw.origin : 'discovered',
    saved: Boolean(raw.saved),
    endpoints: Array.isArray(raw.endpoints) ? raw.endpoints : [],
    presence: typeof raw.presence === 'string' ? raw.presence : 'unknown',
    connection: {
      phase: typeof raw.connection?.phase === 'string' ? raw.connection.phase : 'detached',
      generation: decodeProtocolU64(raw.connection?.generation, 0),
      live_ref: raw.connection?.live_ref ?? null,
      transport: raw.connection?.transport ?? null,
      reason: raw.connection?.reason ?? null,
    },
    caps: {
      supported: Array.isArray(raw.caps?.supported) ? raw.caps.supported : [],
      ...(hasExplicitUsable ? { usable: raw.caps.usable } : { usable: undefined }),
      blocked_by: raw.caps?.blocked_by && typeof raw.caps.blocked_by === 'object' ? raw.caps.blocked_by : {},
    },
    last_verified_at_ms: Number.isFinite(Number(raw.last_verified_at_ms)) ? Number(raw.last_verified_at_ms) : null,
    stale_since_ms: Number.isFinite(Number(raw.stale_since_ms)) ? Number(raw.stale_since_ms) : null,
    geometry: raw.geometry && typeof raw.geometry === 'object' ? raw.geometry : null,
    input_domains: Array.isArray(raw.input_domains) ? raw.input_domains : [],
    control: decodeControlState(raw.control),
    revision: decodeProtocolU64(raw.revision, 0),
  };
}

export function decodeSnapshotL0(raw) {
  const body = unwrapDeviceIpcResponse(raw, 'snapshot');
  if (!body || typeof body !== 'object') {
    throw new DeviceIpcError('invalid_snapshot', 'SnapshotResponse must be an object.');
  }
  return {
    runtime_instance: decodeUuid(body.runtime_instance),
    rev: decodeProtocolU64(body.rev, 0),
    selected: typeof body.selected === 'string' ? body.selected : null,
    freshness: typeof body.freshness === 'string' ? body.freshness : 'stale',
    emergency_latched: Boolean(body.emergency_latched),
    emergency_epoch: decodeProtocolU64(body.emergency_epoch, 0),
    records: Array.isArray(body.records) ? body.records.map(decodeTargetRecord) : [],
  };
}

export function decodeWatchEvent(raw) {
  const body = unwrapDeviceIpcResponse(raw, 'watch_event');
  if (!body || typeof body !== 'object' || typeof body.kind !== 'string') {
    throw new DeviceIpcError('invalid_watch_event', 'WatchEvent missing kind.');
  }
  if (body.kind === 'upsert') {
    return { kind: 'upsert', rev: decodeProtocolU64(body.rev, 0), record: decodeTargetRecord(body.record) };
  }
  if (body.kind === 'remove') {
    return { kind: 'remove', rev: decodeProtocolU64(body.rev, 0), key: String(body.key || '') };
  }
  if (body.kind === 'selection') {
    return {
      kind: 'selection',
      rev: decodeProtocolU64(body.rev, 0),
      scope: typeof body.scope === 'string' ? body.scope : 'default',
      selected: typeof body.selected === 'string' ? body.selected : null,
    };
  }
  if (body.kind === 'emergency') {
    return {
      kind: 'emergency',
      rev: decodeProtocolU64(body.rev, 0),
      latched: Boolean(body.latched),
      epoch: decodeProtocolU64(body.epoch, 0),
      reason: typeof body.reason === 'string' ? body.reason : null,
    };
  }
  if (body.kind === 'reset') {
    const snap = decodeSnapshotL0(body.snapshot);
    return { kind: 'reset', rev: snap.rev, snapshot: snap };
  }
  throw new DeviceIpcError('invalid_watch_event', `Unknown WatchEvent kind: ${body.kind}`);
}

export function decodeLifecycleReceipt(raw) {
  const body = unwrapDeviceIpcResponse(raw, 'lifecycle');
  if (!body || typeof body !== 'object') {
    throw new DeviceIpcError('invalid_lifecycle_receipt', 'LifecycleReceipt must be an object.');
  }
  return {
    operation_id: decodeUuid(body.operation_id),
    target_key: typeof body.target_key === 'string' ? body.target_key : '',
    op: typeof body.op === 'string' ? body.op : '',
    status: typeof body.status === 'string' ? body.status : 'unknown',
    coalesced: Boolean(body.coalesced),
    deduplicated: Boolean(body.deduplicated),
    record: body.record ? decodeTargetRecord(body.record) : null,
    candidates: Array.isArray(body.candidates) ? body.candidates : null,
    error_code: typeof body.error_code === 'string' ? body.error_code : null,
    error_message: typeof body.error_message === 'string' ? body.error_message : null,
  };
}

export function decodeActionReceipt(raw) {
  const body = unwrapDeviceIpcResponse(raw, 'act_receipt');
  if (!body || typeof body !== 'object') {
    throw new DeviceIpcError('invalid_action_receipt', 'ActionReceipt must be an object.');
  }
  const deliveryStatus = DELIVERY_STATUSES.includes(body.delivery_status)
    ? body.delivery_status
    : 'unknown';
  const cleanupUnconfirmed = typeof body.cleanup_unconfirmed === 'string' && body.cleanup_unconfirmed.trim()
    ? body.cleanup_unconfirmed
    : (Array.isArray(body.cleanup_unconfirmed) && body.cleanup_unconfirmed.length > 0
        ? body.cleanup_unconfirmed.map((item) => String(item))
        : null);
  const observeAfterError = typeof body.observe_after_error === 'string' && body.observe_after_error.trim()
    ? body.observe_after_error
    : null;
  return {
    call_id: typeof body.call_id === 'string' ? body.call_id : '',
    delivery_status: deliveryStatus,
    outcome: typeof body.outcome === 'string' ? body.outcome : deliveryStatus,
    completed_steps: Number.isFinite(Number(body.completed_steps)) ? Number(body.completed_steps) : 0,
    first_unknown_step: Number.isFinite(Number(body.first_unknown_step)) ? Number(body.first_unknown_step) : null,
    deduplicated: Boolean(body.deduplicated),
    error_code: typeof body.error_code === 'string' ? body.error_code : null,
    error_message: typeof body.error_message === 'string' ? body.error_message : null,
    evidence_ref: body.evidence_ref && typeof body.evidence_ref === 'object' ? decodeFrameRef(body.evidence_ref) : null,
    cleanup_unconfirmed: cleanupUnconfirmed,
    observe_after_error: observeAfterError,
  };
}

export function decodeObservedFrame(raw) {
  const body = unwrapDeviceIpcResponse(raw, 'observed');
  if (!body || typeof body !== 'object') {
    throw new DeviceIpcError('invalid_observed_frame', 'ObservedFrame must be an object.');
  }
  const bytes = body.bytes instanceof Uint8Array
    ? body.bytes
    : (ArrayBuffer.isView(body.bytes)
        ? new Uint8Array(body.bytes.buffer, body.bytes.byteOffset, body.bytes.byteLength)
        : (typeof body.bytes === 'string'
            ? Buffer.from(body.bytes, 'base64')
            : new Uint8Array(body.bytes || [])));
  const pointer = Array.isArray(body.pointer) && body.pointer.length >= 2
    ? [Number(body.pointer[0]) || 0, Number(body.pointer[1]) || 0]
    : null;
  return {
    frame_ref: body.frame_ref && typeof body.frame_ref === 'object' ? decodeFrameRef(body.frame_ref) : null,
    encoding: typeof body.encoding === 'string' ? body.encoding : 'png',
    width: Number.isFinite(Number(body.width)) ? Number(body.width) : 0,
    height: Number.isFinite(Number(body.height)) ? Number(body.height) : 0,
    bytes,
    pointer,
    active_window_title: typeof body.active_window_title === 'string' ? body.active_window_title : null,
    applied_overlay: typeof body.applied_overlay === 'string' ? body.applied_overlay : null,
    accessibility: body.accessibility ?? null,
  };
}

export function decodeWindowEntries(raw) {
  const body = unwrapDeviceIpcResponse(raw, 'windows');
  if (!Array.isArray(body)) {
    throw new DeviceIpcError('invalid_windows_response', 'Windows response must be an array.');
  }
  return body
    .filter((entry) => entry && typeof entry === 'object')
    .map((entry) => ({
      hwnd: String(entry.hwnd ?? ''),
      title: typeof entry.title === 'string' ? entry.title : '',
      process_name: typeof entry.process_name === 'string' ? entry.process_name : null,
      bounds: entry.bounds && typeof entry.bounds === 'object'
        ? {
            x: Math.round(Number(entry.bounds.x) || 0),
            y: Math.round(Number(entry.bounds.y) || 0),
            width: Math.max(0, Math.round(Number(entry.bounds.width) || 0)),
            height: Math.max(0, Math.round(Number(entry.bounds.height) || 0)),
          }
        : null,
      dpi: Number.isFinite(Number(entry.dpi)) && Number(entry.dpi) > 0 ? Number(entry.dpi) : null,
      elevated_uipi: Boolean(entry.elevated_uipi),
      visible: entry.visible !== false,
    }));
}

export function decodeControlTransition(raw) {
  const body = unwrapDeviceIpcResponse(raw, 'control_transition');
  if (!body || typeof body !== 'object') {
    throw new DeviceIpcError('invalid_control_transition', 'ControlTransition must be an object.');
  }
  return {
    target_key: typeof body.target_key === 'string' ? body.target_key : null,
    domains: Array.isArray(body.domains) ? body.domains : [],
    control: body.control ? decodeControlState(body.control) : null,
    revoked_epoch: decodeProtocolU64(body.revoked_epoch, 0),
    emergency_latched: Boolean(body.emergency_latched),
    emergency_epoch: decodeProtocolU64(body.emergency_epoch, 0),
    released_adapters: Array.isArray(body.released_adapters) ? body.released_adapters : [],
    cleanup_unconfirmed: Array.isArray(body.cleanup_unconfirmed) ? body.cleanup_unconfirmed : [],
  };
}

const RUST_CODEC_TO_WIRE = Object.freeze({
  jpeg: 'jpeg',
  png: 'png',
  h264_annex_b: 'h264-annexb',
  'h264-annexb': 'h264-annexb',
  rect_v1: 'rect-v1',
  'rect-v1': 'rect-v1',
  rgba_raw: 'rgba-raw',
  'rgba-raw': 'rgba-raw',
});

const WIRE_CODEC_TO_RUST = Object.freeze({
  jpeg: 'jpeg',
  jpg: 'jpeg',
  png: 'png',
  'h264-annexb': 'h264_annex_b',
  h264_annex_b: 'h264_annex_b',
  'rect-v1': 'rect_v1',
  rect_v1: 'rect_v1',
  'rgba-raw': 'rgba_raw',
  rgba_raw: 'rgba_raw',
});

const TOOL_COORD_MODE_TO_RUST = Object.freeze({
  normalized_1000: 'normalized1000',
  normalized1000: 'normalized1000',
  normalized_01: 'normalized01',
  normalized01: 'normalized01',
  target_pixels: 'target_pixels',
  image_pixels: 'image_pixels',
});

/**
 * Convert tool/panel coordinateMode string to Rust `CoordinateMode` serde variant
 * (`crates/cua-devices/src/model.rs:450-457` uses `snake_case`: `normalized1000`, `normalized01`).
 */
export function toRustCoordinateMode(mode, { zoomRelative, cropped } = {}) {
  const raw = typeof mode === 'string' ? mode.trim().toLowerCase() : '';
  const wire = TOOL_COORD_MODE_TO_RUST[raw || 'normalized_1000'];
  if (!wire) throw new DeviceIpcError('invalid_actions', `Unsupported coordinate mode: ${raw}`);
  if (zoomRelative && wire === 'target_pixels') return 'crop_pixels';
  if (cropped && !zoomRelative && wire.startsWith('normalized')) return `target_${wire}`;
  return wire;
}

export function toRustMediaKind(codec) {
  const raw = typeof codec === 'string' ? codec.trim().toLowerCase() : '';
  return WIRE_CODEC_TO_RUST[raw] || null;
}

export function buildBindingFromTargetRecord(record, runtimeInstance = '') {
  if (!record || typeof record !== 'object' || typeof record.key !== 'string' || !record.key.trim()) {
    throw new DeviceIpcError('invalid_binding', 'TargetRecord is required to build a Rust Binding.');
  }
  const inst = decodeUuid(runtimeInstance);
  if (!inst) {
    throw new DeviceIpcError('invalid_binding', 'runtime_instance is required to build a Rust Binding.');
  }
  return {
    runtime_instance: inst,
    key: record.key,
    connection_generation: toWireU64(record.connection?.generation ?? 0, 0),
    geometry_rev: toWireU64(record.geometry?.rev ?? 0, 0),
  };
}

const UNBOUNDED_OBSERVE_DIM_PX = 2_147_483_647;

export function encodeObserveOptionsToRust({
  passive = false,
  format = 'png',
  encoding = null,
  quality = null,
  maxWidth = null,
  maxHeight = null,
  roi = null,
  includeAccessibility = false,
} = {}) {
  const encRaw = typeof encoding === 'string' && encoding.trim()
    ? encoding.trim().toLowerCase()
    : (typeof format === 'string' && format.trim() ? format.trim().toLowerCase() : 'png');
  const rustEncoding = encRaw === 'jpg' || encRaw === 'jpeg'
    ? 'jpeg'
    : (encRaw === 'rgba_raw' || encRaw === 'rgba-raw' ? 'rgba_raw' : 'png');
  const opts = {
    passive: Boolean(passive),
    encoding: rustEncoding,
    include_accessibility: Boolean(includeAccessibility),
  };
  if (quality !== null && quality !== undefined && Number.isFinite(Number(quality))) {
    opts.quality = Math.min(100, Math.max(1, Math.round(Number(quality))));
  }
  const hasMw = maxWidth !== null && maxWidth !== undefined && maxWidth !== '' && Number.isFinite(Number(maxWidth));
  const hasMh = maxHeight !== null && maxHeight !== undefined && maxHeight !== '' && Number.isFinite(Number(maxHeight));
  const mw = hasMw ? Math.round(Number(maxWidth)) : null;
  const mh = hasMh ? Math.round(Number(maxHeight)) : null;
  if (mw !== null && mw > 0 && mh !== null && mh > 0) {
    opts.max_size = [mw, mh];
  } else if (mw !== null && mw > 0) {
    opts.max_size = [mw, UNBOUNDED_OBSERVE_DIM_PX];
  } else if (mh !== null && mh > 0) {
    opts.max_size = [UNBOUNDED_OBSERVE_DIM_PX, mh];
  }
  if (roi && typeof roi === 'object') {
    const rw = Math.round(Number(roi.width));
    const rh = Math.round(Number(roi.height));
    const x = Math.round(Number(roi.x ?? 0));
    const y = Math.round(Number(roi.y ?? 0));
    if (![x, y, rw, rh].every(Number.isFinite) || rw <= 0 || rh <= 0) {
      throw new DeviceIpcError('invalid_zoom_bounds', 'ROI requires finite coordinates and positive dimensions.');
    }
    opts.roi = { x, y, width: rw, height: rh };
  }
  return opts;
}

export function encodeScreenOfferToRust({
  offers = null,
  maxEdge = null,
  maxWidth = null,
  fps = null,
  bitrate = null,
  maxBufferedFrames = null,
  maxBufferedBytes = null,
} = {}) {
  const mappedOffers = Array.isArray(offers)
    ? offers.map(toRustMediaKind).filter(Boolean)
    : [];
  const offer = {
    offers: mappedOffers.length > 0 ? mappedOffers : ['h264_annex_b', 'rect_v1', 'jpeg', 'png'],
  };
  const edge = Number(maxEdge ?? maxWidth);
  if (Number.isFinite(edge) && edge > 0) {
    offer.max_edge = Math.round(edge);
  }
  const f = Number(fps);
  if (Number.isFinite(f) && f > 0) {
    offer.fps = Math.round(f);
  }
  const br = Number(bitrate);
  if (Number.isFinite(br) && br > 0) {
    offer.bitrate = Math.round(br);
  }
  if (maxBufferedFrames !== null && maxBufferedFrames !== undefined && Number.isFinite(Number(maxBufferedFrames))) {
    offer.max_buffered_frames = Math.max(1, Math.round(Number(maxBufferedFrames)));
  }
  if (maxBufferedBytes !== null && maxBufferedBytes !== undefined && Number.isFinite(Number(maxBufferedBytes))) {
    offer.max_buffered_bytes = Math.max(0, Math.round(Number(maxBufferedBytes)));
  }
  return offer;
}

function normalizeRustMouseButton(raw) {
  const b = typeof raw === 'string' ? raw.trim().toLowerCase() : '';
  if (b === 'right' || b === 'middle' || b === 'left') return b;
  return 'left';
}

function normalizeKeyName(raw) {
  if (raw === ' ') return 'Space';
  return String(raw ?? '').trim();
}

function normalizeKeyArray(raw) {
  if (Array.isArray(raw)) {
    return raw.map(normalizeKeyName).filter(Boolean);
  }
  if (raw === ' ') return ['Space'];
  if (typeof raw === 'string' && raw.trim()) {
    return raw.split('+').map(normalizeKeyName).filter(Boolean);
  }
  return [];
}

/**
 * Translate tool/panel actions into exact Rust `ActionStep` variants (`crates/cua-devices/src/model.rs:460-546`).
 */
export function encodeActionStepsToRust(actions, coordContext = {}) {
  if (!Array.isArray(actions) || actions.length === 0) {
    return { error: 'At least one action step is required.' };
  }
  const steps = [];
  for (let i = 0; i < actions.length; i += 1) {
    const a = actions[i];
    if (!a || typeof a !== 'object' || typeof a.kind !== 'string') {
      return { error: `Action at index ${i} is missing a valid kind.` };
    }
    const kind = a.kind.trim().toLowerCase();
    switch (kind) {
      case 'click':
      case 'double_click':
      case 'triple_click':
      case 'right_click':
      case 'middle_click': {
        const x = Number(a.x);
        const y = Number(a.y);
        if (!Number.isFinite(x) || !Number.isFinite(y)) {
          return { error: `${kind} at index ${i} requires finite x and y.` };
        }
        const defaultBtn = kind === 'right_click' ? 'right' : (kind === 'middle_click' ? 'middle' : 'left');
        const defaultCount = kind === 'double_click' ? 2 : (kind === 'triple_click' ? 3 : 1);
        const count = Number.isFinite(Number(a.count)) ? Math.max(1, Math.min(255, Math.round(Number(a.count)))) : defaultCount;
        const modifiers = Array.isArray(a.modifiers) ? a.modifiers.map((m) => String(m)).filter(Boolean) : [];
        steps.push({
          kind: 'click',
          x,
          y,
          button: a.button ? normalizeRustMouseButton(a.button) : defaultBtn,
          count,
          modifiers,
        });
        break;
      }
      case 'move': {
        const x = Number(a.x);
        const y = Number(a.y);
        if (!Number.isFinite(x) || !Number.isFinite(y)) {
          return { error: `move at index ${i} requires finite x and y.` };
        }
        steps.push({ kind: 'move', x, y });
        break;
      }
      case 'mouse_down':
      case 'mouse_up': {
        const hasX = a.x !== undefined && a.x !== null && Number.isFinite(Number(a.x));
        const hasY = a.y !== undefined && a.y !== null && Number.isFinite(Number(a.y));
        steps.push({
          kind,
          ...(hasX ? { x: Number(a.x) } : {}),
          ...(hasY ? { y: Number(a.y) } : {}),
          button: normalizeRustMouseButton(a.button),
        });
        break;
      }
      case 'drag':
      case 'swipe': {
        const sx = Number(a.start_x ?? a.startX ?? a.fromX ?? a.x);
        const sy = Number(a.start_y ?? a.startY ?? a.fromY ?? a.y);
        const ex = Number(a.end_x ?? a.endX ?? a.toX);
        const ey = Number(a.end_y ?? a.endY ?? a.toY);
        if (!Number.isFinite(sx) || !Number.isFinite(sy) || !Number.isFinite(ex) || !Number.isFinite(ey)) {
          return { error: `${kind} at index ${i} requires finite start/end coordinates.` };
        }
        const dur = a.duration_ms ?? a.durationMs;
        steps.push({
          kind: 'drag',
          start_x: sx,
          start_y: sy,
          end_x: ex,
          end_y: ey,
          button: normalizeRustMouseButton(a.button),
          ...(Number.isFinite(Number(dur)) && Number(dur) >= 0 ? { duration_ms: Math.round(Number(dur)) } : {}),
        });
        break;
      }
      case 'scroll': {
        const rustMode = toRustCoordinateMode(coordContext.coordinateMode, {
          zoomRelative: Boolean(coordContext.zoomRelative),
          cropped: Boolean(coordContext.cropped),
        });
        const [defX, defY] = defaultScrollCenter(rustMode, coordContext);
        const x = a.x !== undefined && a.x !== null ? Number(a.x) : defX;
        const y = a.y !== undefined && a.y !== null ? Number(a.y) : defY;
        const dx = Number(a.delta_x ?? a.deltaX ?? 0);
        const dy = Number(a.delta_y ?? a.deltaY ?? 0);
        if (!Number.isFinite(x) || !Number.isFinite(y) || !Number.isFinite(dx) || !Number.isFinite(dy)) {
          return { error: `scroll at index ${i} requires finite coordinates and deltas.` };
        }
        steps.push({ kind: 'scroll', x, y, delta_x: dx, delta_y: dy });
        break;
      }
      case 'type':
      case 'paste': {
        const text = typeof a.text === 'string' ? a.text : String(a.value ?? '');
        steps.push({ kind: 'type', text, submit: Boolean(a.submit) });
        break;
      }
      case 'key':
      case 'hotkey': {
        const keys = normalizeKeyArray(a.keys ?? a.key);
        if (keys.length === 0) {
          return { error: `${kind} at index ${i} requires at least one key.` };
        }
        steps.push({ kind: 'key', keys });
        break;
      }
      case 'key_down':
      case 'key_up': {
        const key = normalizeKeyName(a.key ?? a.code ?? '');
        if (!key) return { error: `${kind} at index ${i} requires a key.` };
        steps.push({ kind, key });
        break;
      }
      case 'hold_key': {
        const key = typeof a.key === 'string' ? a.key.trim() : '';
        const dur = Math.max(0, Math.round(Number(a.duration_ms ?? a.durationMs ?? a.ms ?? 0)));
        if (!key) return { error: `hold_key at index ${i} requires a key.` };
        steps.push({ kind: 'hold_key', key, duration_ms: dur });
        break;
      }
      case 'wait': {
        const dur = Math.max(0, Math.round(Number(a.duration_ms ?? a.durationMs ?? a.ms ?? 0)));
        steps.push({ kind: 'wait', duration_ms: dur });
        break;
      }
      case 'release_all': {
        steps.push({ kind: 'release_all' });
        break;
      }
      case 'long_press': {
        const x = Number(a.x);
        const y = Number(a.y);
        const dur = Math.max(0, Math.round(Number(a.duration_ms ?? a.durationMs ?? a.ms ?? 600)));
        if (!Number.isFinite(x) || !Number.isFinite(y)) {
          return { error: `long_press at index ${i} requires finite x and y.` };
        }
        steps.push({ kind: 'long_press', x, y, duration_ms: dur });
        break;
      }
      case 'wake':
        steps.push({ kind: 'wake' });
        break;
      case 'sleep':
        steps.push({ kind: 'sleep' });
        break;
      case 'launch': {
        const value = String(a.value ?? a.app ?? a.package ?? '').trim();
        if (!value) return { error: `launch at index ${i} requires a value.` };
        steps.push({ kind: 'launch', value });
        break;
      }
      case 'open_url': {
        const value = String(a.value ?? a.url ?? '').trim();
        if (!value) return { error: `open_url at index ${i} requires a url/value.` };
        steps.push({ kind: 'open_url', value });
        break;
      }
      case 'shell': {
        const argv = Array.isArray(a.argv)
          ? a.argv.map((s) => String(s))
          : (typeof a.command === 'string' && a.command.trim() ? a.command.trim().split(/\s+/) : []);
        if (argv.length === 0) return { error: `shell at index ${i} requires non-empty argv.` };
        steps.push({ kind: 'shell', argv, root: Boolean(a.root) });
        break;
      }
      default:
        return { error: `Action kind "${kind}" is not supported by Rust DeviceRuntime ActionStep.` };
    }
  }
  return { steps };
}

/**
 * Translate a Rust `WireScreenStreamFrame` (`{ frame, payload }` or wrapped in
 * `{ type: 'screen_frame', payload }`) into the Preview `ScreenSession` event shape.
 */
export function translateRustScreenFrame(raw) {
  const frameObj = raw?.type === 'screen_frame' ? raw.payload : raw;
  if (!frameObj || typeof frameObj !== 'object' || typeof frameObj.frame !== 'string') {
    throw new DeviceIpcError('invalid_screen_frame', 'WireScreenStreamFrame missing frame tag.');
  }
  const p = frameObj.payload || {};
  switch (frameObj.frame) {
    case 'ready': {
      const geom = p.geometry || null;
      const binding = decodeBinding(p.binding);
      return {
        kind: 'control',
        message: {
          type: 'ready',
          subscriptionId: decodeUuid(p.subscription_id),
          targetKey: binding?.key || '',
          runtimeInstance: binding?.runtime_instance || '',
          generation: decodeProtocolU64(binding?.connection_generation, 0),
          epoch: (Number(p.epoch) || 0) >>> 0,
          geometryRev: decodeProtocolU64(binding?.geometry_rev ?? geom?.rev, 0),
          actualCodec: RUST_CODEC_TO_WIRE[p.actual_codec] || String(p.actual_codec || 'none'),
          reason: p.reason ?? null,
          geometry: geom
            ? {
                rev: Number(geom.rev || p.binding?.geometry_rev || 0) >>> 0,
                source_px: geom.source_px,
                sourceWidth: geom.source_px?.[0] ?? 0,
                sourceHeight: geom.source_px?.[1] ?? 0,
                contentRect: geom.content_rect || { x: 0, y: 0, width: geom.source_px?.[0] ?? 0, height: geom.source_px?.[1] ?? 0 },
                rotation: Number(geom.rotation || 0),
                dpi: Number(geom.dpi || 1),
              }
            : null,
          control: p.control ? decodeControlState(p.control) : null,
        },
      };
    }
    case 'media': {
      const wireBytes = p.wire_bytes instanceof Uint8Array
        ? p.wire_bytes
        : new Uint8Array(p.wire_bytes || []);
      return { kind: 'binary', bytes: wireBytes };
    }
    case 'meta':
      return {
        kind: 'control',
        message: {
          type: 'meta',
          epoch: (Number(p.epoch) || 0) >>> 0,
          geometryRev: (Number(p.geometry_rev) || 0) >>> 0,
          sourcePx: p.source_px,
          contentRect: p.content_rect,
          rotation: Number(p.rotation || 0),
          actualCodec: RUST_CODEC_TO_WIRE[p.codec] || String(p.codec || 'none'),
        },
      };
    case 'lost':
      return {
        kind: 'control',
        message: {
          type: 'lost',
          targetKey: String(p.target_key || ''),
          epoch: (Number(p.epoch) || 0) >>> 0,
          reason: String(p.reason || 'target_disconnected'),
          lastSeq: (Number(p.last_seq) || 0) >>> 0,
        },
      };
    case 'takeover':
      return {
        kind: 'control',
        message: {
          type: 'takeover',
          control: decodeControlState(p),
        },
      };
    case 'closed':
      return {
        kind: 'control',
        message: {
          type: 'closed',
          reason: String(p.reason || 'closed'),
        },
      };
    default:
      throw new DeviceIpcError('invalid_screen_frame', `Unknown WireScreenStreamFrame tag: ${frameObj.frame}`);
  }
}

/**
 * Project a Rust `SnapshotResponse` into the transitional `dive-service` inventory shape.
 */
export function projectSnapshotToLegacyInventory(snapshot) {
  const snap = decodeSnapshotL0(snapshot);
  const targets = snap.records.map((rec) => {
    const isLocal = rec.kind === 'local_display' || rec.kind === 'local_window' || rec.key.startsWith('local:');
    const srcW = rec.geometry?.source_px?.[0] ?? rec.geometry?.logical_px?.[0] ?? 0;
    const srcH = rec.geometry?.source_px?.[1] ?? rec.geometry?.logical_px?.[1] ?? 0;
    const takeoverActive = rec.control.holder === 'human' || rec.control.kind === 'agent_pause' || snap.emergency_latched;
    return {
      id: rec.key,
      aliases: rec.aliases,
      providerId: isLocal ? 'local' : (rec.connection.transport || 'cua-devices'),
      kind: rec.kind,
      label: rec.label,
      platform: rec.kind === 'android_phone' || rec.key.startsWith('phone:') ? 'android' : 'desktop',
      online: rec.presence === 'online' || rec.connection.phase === 'ready',
      presence: rec.presence,
      connection: rec.connection,
      saved: rec.saved,
      takeoverActive,
      controlledBy: rec.control.holder === 'human' ? 'human' : 'agent',
      control: rec.control,
      dimensions: {
        width: srcW,
        height: srcH,
        scaleFactor: rec.geometry?.dpi || 1,
      },
      geometry: rec.geometry,
      capabilities: Array.isArray(rec.caps?.usable) ? rec.caps.usable : rec.caps.supported,
      caps: rec.caps,
      inputDomains: rec.input_domains,
      revision: rec.revision,
    };
  });

  return {
    runtimeInstance: snap.runtime_instance,
    rev: snap.rev,
    freshness: snap.freshness,
    selectedTargetId: snap.selected || (targets[0]?.id ?? null),
    emergencyLatched: snap.emergency_latched,
    emergencyEpoch: snap.emergency_epoch,
    targets,
    providers: [],
  };
}

/**
 * Create a thin client adapter for the Wave 0 Rust `DeviceIpcServer` sub-endpoint.
 * Every outbound request matches `crates/cua-devices/src/ipc.rs` field-for-field.
 */
export function createDeviceRuntimeAdapter({
  transport = null,
  endpoint = null,
  clientName = 'kiki-dive',
  hostToken = null,
  requiredCapabilities = [],
} = {}) {
  let activeTransport = transport;
  let activeEndpoint = endpoint;
  let activeHostToken = hostToken;
  let handshakeInfo = null;
  let handshakePromise = null;
  let handshakedEndpoint = null;
  let handshakedRuntimeInstance = null;
  let lastDiscovery = null;
  let lastProbeError = null;
  const claimedLeases = new Map();
  const pendingClaims = new Set();
  const runtimeChangeListeners = new Set();
  let bindingGeneration = 0;
  let disposePromise = null;

  function notifyRuntimeInstanceChange(previousInstance, nextInstance, reason = 'runtime_instance_changed') {
    for (const listener of runtimeChangeListeners) {
      try {
        listener({ previousInstance, nextInstance, reason });
      } catch {}
    }
  }

  function isMounted() {
    return !disposePromise && typeof activeTransport?.exchange === 'function';
  }

  function isNativeTransport() {
    return Boolean(activeTransport?.isNativeTransport === true);
  }

  function clearHandshakeState() {
    handshakeInfo = null;
    handshakePromise = null;
    handshakedEndpoint = null;
    handshakedRuntimeInstance = null;
  }

  function leaseTicket({ lease_id, runtime_instance, owner_id }) {
    const instance = decodeUuid(runtime_instance);
    if (!(Number.isSafeInteger(lease_id) || typeof lease_id === 'bigint') || lease_id < 0
      || !instance || typeof owner_id !== 'string' || !owner_id.trim()) {
      throw new DeviceIpcError('invalid_lease', 'A lease requires its issued lease_id, runtime_instance and owner_id.');
    }
    return { lease_id, runtime_instance: instance, owner_id };
  }

  function releaseTicket(ticket, signal) {
    const key = `${ticket.runtime_instance}:${ticket.lease_id}`;
    const held = claimedLeases.get(key);
    if (held && held.ticket.owner_id !== ticket.owner_id) {
      throw new DeviceIpcError('invalid_lease', 'Lease owner does not match the issued ticket.');
    }
    if (held?.release) return held.release;
    const envelope = createDeviceIpcEnvelope({ op: 'release_lease', ...ticket });
    const release = activeTransport.exchange(envelope, { endpoint: held?.endpoint ?? activeEndpoint, signal })
      .then((raw) => {
        unwrapDeviceIpcResponse(raw, 'lease_released');
        claimedLeases.delete(key);
        return { ok: true };
      }).finally(() => { if (held) held.release = null; });
    if (held) held.release = release;
    return release;
  }

  function syncTransportDiscovery() {
    if (!isNativeTransport() || typeof activeTransport.getDiscoveryInfo !== 'function') {
      return null;
    }
    const disc = activeTransport.getDiscoveryInfo();
    const prev = lastDiscovery;
    lastDiscovery = disc;

    if (!disc?.available) {
      if (handshakeInfo) clearHandshakeState();
      return disc;
    }

    const endpointChanged = Boolean(
      (handshakedEndpoint && disc.endpoint && disc.endpoint !== handshakedEndpoint)
      || (prev?.endpoint && disc.endpoint && disc.endpoint !== prev.endpoint),
    );
    const instanceChanged = Boolean(
      (handshakedRuntimeInstance && disc.runtimeInstance && disc.runtimeInstance !== handshakedRuntimeInstance)
      || (prev?.runtimeInstance && disc.runtimeInstance && disc.runtimeInstance !== prev.runtimeInstance),
    );
    const pidChanged = Boolean(prev?.pid && disc.pid && disc.pid !== prev.pid);

    if (endpointChanged || instanceChanged || pidChanged) {
      const prevInst = handshakedRuntimeInstance || prev?.runtimeInstance || null;
      clearHandshakeState();
      lastProbeError = null;
      if (prevInst && disc.runtimeInstance && prevInst !== disc.runtimeInstance) {
        notifyRuntimeInstanceChange(prevInst, disc.runtimeInstance, 'discovery_changed');
      }
    }
    return disc;
  }

  function effectiveEndpoint() {
    if (typeof activeEndpoint === 'string' && activeEndpoint.trim()) return activeEndpoint.trim();
    if (isNativeTransport()) {
      const disc = syncTransportDiscovery();
      return disc?.endpoint || null;
    }
    return null;
  }

  function effectiveHostToken() {
    if (typeof activeHostToken === 'string' && activeHostToken.trim()) {
      return activeHostToken.trim();
    }
    if (isNativeTransport() && typeof activeTransport.getHostToken === 'function') {
      const tok = activeTransport.getHostToken();
      if (typeof tok === 'string' && tok.trim()) return tok.trim();
    }
    return null;
  }

  function hasHostToken() {
    return Boolean(effectiveHostToken());
  }

  function supportsWatch() {
    if (!activeTransport || typeof activeTransport.watch !== 'function') return false;
    if (handshakeInfo) {
      return Boolean(handshakeInfo.capabilities?.includes('catalog.watch.v1'));
    }
    return true;
  }

  function supportsScreenStream() {
    if (!activeTransport || typeof activeTransport.subscribeScreen !== 'function') return false;
    if (handshakeInfo) {
      return Boolean(handshakeInfo.capabilities?.includes('screen.dive_screen_v2'));
    }
    return true;
  }

  function isOnline() {
    if (!isMounted()) return false;
    if (!isNativeTransport()) return !lastProbeError;
    const disc = syncTransportDiscovery();
    return Boolean(disc?.available && handshakeInfo);
  }

  function getNegotiatedCapabilities() {
    const caps = new Set(Array.isArray(handshakeInfo?.capabilities) ? handshakeInfo.capabilities : []);
    const handshaked = Boolean(isMounted() && handshakeInfo);
    const native = isNativeTransport();
    return {
      handshaked,
      snapshot: Boolean(handshaked && caps.has('catalog.snapshot.l0')),
      emergencyStop: Boolean(handshaked && hasHostToken() && caps.has('control.emergency_stop.v1')),
      lifecycle: Boolean(handshaked && caps.has('lifecycle.v1')),
      takeover: Boolean(handshaked && caps.has('control.takeover.v1')),
      humanPreempt: Boolean(handshaked && hasHostToken() && caps.has('control.human_preempt.v1')),
      screenV2: Boolean(handshaked && caps.has('screen.dive_screen_v2')),
      windowRescue: Boolean(handshaked && caps.has('windows.rescue.v1')),
      transientCredentials: Boolean(
        handshaked
        && caps.has('credentials.transient_ref.v1')
        && activeTransport
        && typeof activeTransport.issueCredentialRef === 'function',
      ),
      watch: Boolean(handshaked && supportsWatch()),
      observe: Boolean(handshaked && (caps.has('observe.passive_isolated.v1') || caps.has('catalog.snapshot.l0'))),
      observeGridOverlay: Boolean(handshaked && caps.has('observe.overlay.grid.v1')),
      act: Boolean(handshaked && (caps.has('arbiter.physical_domains.v1') || caps.has('local.desktop.v1'))),
      windows: Boolean(handshaked && (caps.has('local.desktop.v1') || caps.has('windows.rescue.v1'))),
    };
  }

  function getStatus() {
    const disc = isNativeTransport() ? syncTransportDiscovery() : null;
    const mounted = isMounted();
    const native = isNativeTransport();
    const online = native ? Boolean(disc?.available && handshakeInfo) : Boolean(mounted && !lastProbeError);
    return {
      mounted,
      native,
      online,
      handshaked: Boolean(handshakeInfo),
      endpoint: effectiveEndpoint(),
      runtimeInstance: handshakeInfo?.runtime_instance || disc?.runtimeInstance || null,
      pid: handshakeInfo?.pid ?? disc?.pid ?? null,
      runtimeFile: disc?.runtimeFile || null,
      hasHostToken: hasHostToken(),
      capabilities: Array.isArray(handshakeInfo?.capabilities) ? [...handshakeInfo.capabilities] : [],
      lastError: lastProbeError ? { code: lastProbeError.code || 'device_ipc_error', message: lastProbeError.message } : null,
    };
  }

  async function sendRequest(request, expectedType, { signal, expectedRuntimeInstance = handshakedRuntimeInstance, includeHostToken = false, skipAutoHandshake = false, secrets = [], timeoutMs = undefined, endpoint = activeEndpoint } = {}) {
    if (!isMounted()) {
      throw new DeviceIpcError(
        'device_runtime_not_mounted',
        'Wave 0 Rust cua-devices sub-endpoint transport is not mounted.',
        { endpoint: activeEndpoint },
      );
    }
    const native = isNativeTransport();
    if (native) {
      syncTransportDiscovery();
      if (!skipAutoHandshake && request?.op !== 'handshake' && !handshakeInfo) {
        await ensureHandshake({ signal });
      }
    }
    signal?.throwIfAborted();
    if (request.op !== 'handshake' && expectedRuntimeInstance && expectedRuntimeInstance !== handshakedRuntimeInstance) {
      throw new DeviceIpcError('runtime_instance_mismatch', 'Device runtime changed before dispatch.');
    }
    const token = includeHostToken ? effectiveHostToken() : null;
    const pinnedRuntimeInstance = request?.op !== 'handshake' && handshakedRuntimeInstance
      ? handshakedRuntimeInstance
      : null;
    const envelope = createDeviceIpcEnvelope(request, {
      protocolVersion: DEVICE_IPC_PROTOCOL_VERSION,
      hostToken: token,
      runtimeInstance: pinnedRuntimeInstance,
    });
    try {
      const raw = await activeTransport.exchange(envelope, {
        signal,
        endpoint,
        ...(pinnedRuntimeInstance ? { expectedRuntimeInstance: pinnedRuntimeInstance } : {}),
        ...(timeoutMs !== undefined ? { timeoutMs } : {}),
        ...(native ? { includeHostToken, secrets } : {}),
      });
      if (native) {
        syncTransportDiscovery();
      }
      return unwrapDeviceIpcResponse(raw, expectedType);
    } catch (err) {
      if (err?.code === 'runtime_instance_mismatch') {
        const prevInst = handshakedRuntimeInstance;
        clearHandshakeState();
        lastProbeError = err;
        notifyRuntimeInstanceChange(prevInst, err?.actualRuntimeInstance || null, 'runtime_instance_mismatch');
      } else if (native && (err?.code === 'transport_before_dispatch' || err?.code === 'delivery_unknown_after_send')) {
        clearHandshakeState();
        lastProbeError = err;
      }
      throw err;
    }
  }

  async function performHandshake({ capabilities = requiredCapabilities, signal } = {}) {
    const generation = bindingGeneration;
    const discBefore = isNativeTransport() ? syncTransportDiscovery() : null;
    if (discBefore?.available && claimedLeases.size) {
      for (const [key, { ticket, endpoint }] of claimedLeases) {
        if (endpoint !== discBefore.endpoint || (discBefore.runtimeInstance && ticket.runtime_instance !== discBefore.runtimeInstance)) {
          try {
            await releaseTicket(ticket);
          } catch (error) {
            claimedLeases.delete(key);
            console.error('Dive previous runtime lease release unconfirmed', error);
          }
        }
      }
    }
    const payload = await sendRequest({
      op: 'handshake',
      client_name: clientName,
      required_capabilities: Array.isArray(capabilities) ? capabilities : [],
    }, 'handshake_ack', { signal, skipAutoHandshake: true });
    if (generation !== bindingGeneration || disposePromise) {
      throw new DeviceIpcError('device_runtime_unavailable', 'Device binding closed during handshake.');
    }
    const ack = decodeHandshakeAck({ type: 'handshake_ack', payload });
    for (const reqCap of capabilities) {
      if (!ack.capabilities.includes(reqCap)) {
        throw new DeviceIpcError(
          'unsupported_capability',
          `Device runtime does not support required capability "${reqCap}".`,
          { capability: reqCap },
        );
      }
    }
    const discAfter = isNativeTransport() ? activeTransport.getDiscoveryInfo?.() : discBefore;
    const prevInst = handshakedRuntimeInstance;
    handshakeInfo = ack;
    handshakedEndpoint = activeEndpoint || discAfter?.endpoint || discBefore?.endpoint || null;
    handshakedRuntimeInstance = ack.runtime_instance;
    lastProbeError = null;
    if (prevInst && prevInst !== ack.runtime_instance) {
      notifyRuntimeInstanceChange(prevInst, ack.runtime_instance, 'handshake_restarted');
    }
    return ack;
  }

  async function ensureHandshake({ signal } = {}) {
    if (!isMounted()) return null;
    if (isNativeTransport()) {
      syncTransportDiscovery();
    }
    if (handshakeInfo) return handshakeInfo;
    if (!handshakePromise) {
      const pending = performHandshake({ signal }).finally(() => {
        if (handshakePromise === pending) handshakePromise = null;
      });
      handshakePromise = pending;
    }
    return handshakePromise;
  }

  async function ensureOnline({ signal = null, forceProbe = false } = {}) {
    if (!isMounted()) {
      return { online: false, reason: 'not_mounted', handshake: null, discovery: null };
    }
    if (!isNativeTransport()) {
      try {
        const handshake = (forceProbe && (!handshakeInfo || lastProbeError))
          ? await performHandshake({ signal })
          : await ensureHandshake({ signal });
        return { online: Boolean(handshake), reason: 'injected', handshake, discovery: null };
      } catch (err) {
        clearHandshakeState();
        lastProbeError = err;
        return {
          online: false,
          reason: err?.code || 'handshake_failed',
          handshake: null,
          discovery: null,
          error: err,
        };
      }
    }
    const disc = syncTransportDiscovery();
    if (!disc?.available) {
      return {
        online: false,
        reason: 'no_endpoint',
        handshake: null,
        discovery: disc,
        error: disc?.error || null,
      };
    }
    if (handshakeInfo && !forceProbe) {
      return { online: true, reason: 'handshaked', handshake: handshakeInfo, discovery: disc };
    }
    try {
      const handshake = forceProbe
        ? await performHandshake({ signal })
        : await ensureHandshake({ signal });
      return {
        online: Boolean(handshake),
        reason: 'handshaked',
        handshake,
        discovery: activeTransport.getDiscoveryInfo?.() || disc,
      };
    } catch (err) {
      lastProbeError = err;
      if (err?.code === 'protocol_version_mismatch' || err?.code === 'invalid_handshake' || err?.aborted || signal?.aborted) {
        throw err;
      }
      if (err?.code === 'transport_before_dispatch') {
        clearHandshakeState();
        const osCode = String(err?.transportCode || err?.cause?.code || '');
        const trulyOffline = osCode === 'ENOENT' || osCode === 'ECONNREFUSED' || osCode === 'ENOTFOUND';
        if (trulyOffline) {
          return {
            online: false,
            reason: 'unreachable',
            handshake: null,
            discovery: activeTransport.getDiscoveryInfo?.() || disc,
            error: err,
          };
        }
      }
      throw err;
    }
  }

  async function configure({
    transport: nextTransport,
    endpoint: nextEndpoint,
    runtimeFile: nextRuntimeFile,
    configDir: nextConfigDir,
    hostToken: nextHostToken,
    homeDir: nextHomeDir,
    timeoutMs: nextTimeoutMs,
  } = {}) {
    const rebind = disposePromise || (nextTransport !== undefined && nextTransport !== activeTransport)
      || (nextEndpoint !== undefined && nextEndpoint !== activeEndpoint)
      || (nextHostToken !== undefined && nextHostToken !== activeHostToken)
      || nextRuntimeFile !== undefined || nextConfigDir !== undefined || nextHomeDir !== undefined;
    if (rebind) {
      await dispose();
      bindingGeneration += 1;
      disposePromise = null;
      lastProbeError = null;
    }
    if (nextTransport !== undefined) activeTransport = nextTransport;
    if (nextEndpoint !== undefined) activeEndpoint = nextEndpoint;
    if (nextHostToken !== undefined) activeHostToken = nextHostToken;
    if (isNativeTransport() && typeof activeTransport.configure === 'function') {
      const patch = {};
      if (nextEndpoint !== undefined) patch.endpoint = nextEndpoint;
      if (nextRuntimeFile !== undefined) patch.runtimeFile = nextRuntimeFile;
      if (nextConfigDir !== undefined) patch.configDir = nextConfigDir;
      if (nextHostToken !== undefined) patch.hostToken = nextHostToken;
      if (nextHomeDir !== undefined) patch.homeDir = nextHomeDir;
      if (nextTimeoutMs !== undefined) patch.timeoutMs = nextTimeoutMs;
      if (Object.keys(patch).length > 0) {
        await activeTransport.configure(patch);
      }
    }
  }

  function dispose() {
    if (disposePromise) return disposePromise;
    disposePromise = (async () => {
      await Promise.allSettled(pendingClaims);
      const releases = await Promise.allSettled(Array.from(claimedLeases.values(), ({ ticket }) => releaseTicket(ticket)));
      clearHandshakeState();
      lastDiscovery = null;
      await activeTransport?.dispose?.();
      const failed = releases.find((r) => r.status === 'rejected');
      if (failed) throw failed.reason;
    })();
    return disposePromise;
  }

  return {
    protocolVersion: DEVICE_IPC_PROTOCOL_VERSION,
    get endpoint() { return effectiveEndpoint(); },
    get bindingGeneration() { return bindingGeneration; },
    isMounted,
    isNativeTransport,
    isOnline,
    hasHostToken,
    supportsWatch,
    supportsScreenStream,
    getHandshake: () => handshakeInfo,
    getNegotiatedCapabilities,
    getStatus,
    onRuntimeInstanceChange(listener) {
      if (typeof listener !== 'function') return () => {};
      runtimeChangeListeners.add(listener);
      return () => {
        runtimeChangeListeners.delete(listener);
      };
    },
    hasCapability(cap) {
      return Boolean(handshakeInfo?.capabilities?.includes(cap));
    },
    redactText(text) {
      return typeof text === 'string' ? text : String(text ?? '');
    },
    configure,
    dispose,

    handshake: performHandshake,
    ensureHandshake,
    ensureOnline,

    async snapshot({ scope = 'default', signal } = {}) {
      const scopeObj = typeof scope === 'string' ? { scope } : { scope: scope?.scope || 'default' };
      const payload = await sendRequest({ op: 'snapshot', scope: scopeObj }, 'snapshot', { signal });
      return decodeSnapshotL0({ type: 'snapshot', payload });
    },

    watch({ afterRev = 0, scope = 'default', signal = null } = {}) {
      if (!supportsWatch()) {
        throw new DeviceIpcError('unsupported_capability', 'Connected device runtime transport does not support watch streams.');
      }
      const rawStream = activeTransport.watch(
        { afterRev, scope, signal },
        {
          signal,
          endpoint: activeEndpoint,
          ...(handshakedRuntimeInstance ? { runtimeInstance: handshakedRuntimeInstance } : {}),
        },
      );
      return {
        close: () => rawStream.close?.(),
        async next() {
          const item = await rawStream.next();
          if (item.done) return item;
          return { value: decodeWatchEvent(item.value), done: false };
        },
        async return() {
          return rawStream.return ? rawStream.return() : { value: undefined, done: true };
        },
        [Symbol.asyncIterator]() {
          return this;
        },
      };
    },

    async issueCredentialRef({
      target = '',
      op = 'connect',
      purpose = null,
      ttlMs = undefined,
      sessionId = '',
      secret,
      signal,
    } = {}) {
      if (!activeTransport || typeof activeTransport.issueCredentialRef !== 'function') {
        throw new DeviceIpcError(
          'transient_credential_channel_unavailable',
          'Connected device runtime does not provide a one-time transient credential channel.',
          { target: target ? canonicalizeTargetKey(target) : '', op },
        );
      }
      if (isNativeTransport() && !handshakeInfo) {
        await ensureHandshake({ signal });
      }
      try {
        const ref = await activeTransport.issueCredentialRef({
          target: target ? canonicalizeTargetKey(target) : '',
          op: String(op || 'connect'),
          ...(purpose ? { purpose } : {}),
          ...(ttlMs !== undefined ? { ttlMs } : {}),
          sessionId: String(sessionId || ''),
          secret,
        }, { signal, endpoint: activeEndpoint });
        const refStr = typeof ref === 'string'
          ? ref.trim()
          : (typeof ref?.credential_ref === 'string'
              ? ref.credential_ref.trim()
              : (typeof ref?.credentialRef === 'string' ? ref.credentialRef.trim() : ''));
        if (!refStr) {
          throw new DeviceIpcError(
            'invalid_credential_ref',
            'Transient credential channel returned an empty credential_ref.',
          );
        }
        return refStr;
      } catch (err) {
        throw err;
      }
    },

    async lifecycle({
      target = '',
      op,
      owner = clientName,
      callId = '',
      scope = 'default',
      address,
      sshHost,
      credentialRef,
      sessionId,
      waitMs,
      secrets = [],
      signal,
    } = {}) {
      if (!LIFECYCLE_OPS.includes(op)) {
        throw new DeviceIpcError('invalid_lifecycle_op', `Unsupported lifecycle op: ${String(op)}`);
      }
      const cleanOwner = typeof owner === 'string' && owner.trim() ? owner.trim() : clientName;
      const cleanCallId = typeof callId === 'string' && callId.trim() ? callId.trim() : '';
      if (!cleanCallId) {
        throw new DeviceIpcError('invalid_request', 'lifecycle requires non-empty owner and call_id');
      }
      const request = {
        target: target ? canonicalizeTargetKey(target) : '',
        op,
        owner: cleanOwner,
        call_id: cleanCallId,
        scope: typeof scope === 'string' ? scope : (scope?.scope || 'default'),
        ...(address ? { address } : {}),
        ...(sshHost ? { ssh_host: sshHost } : {}),
        ...(credentialRef ? { credential_ref: credentialRef } : {}),
        ...(sessionId ? { session_id: sessionId } : {}),
        ...(Number.isFinite(Number(waitMs)) ? { wait_ms: Number(waitMs) } : {}),
      };
      const payload = await sendRequest({ op: 'lifecycle', request }, 'lifecycle', { signal, secrets });
      return decodeLifecycleReceipt({ type: 'lifecycle', payload });
    },

    async claim({ targetKeys = [], ownerId = clientName, overrideSoftTakeover = undefined, signal } = {}) {
      const keys = (Array.isArray(targetKeys) ? targetKeys : [targetKeys])
        .map((k) => canonicalizeTargetKey(k))
        .filter(Boolean);
      if (keys.length === 0) {
        throw new DeviceIpcError('invalid_request', 'claim requires at least one target key.');
      }
      const resolvedOwner = typeof ownerId === 'string' && ownerId.trim() ? ownerId.trim() : clientName;
      const hasExplicitOverride = typeof overrideSoftTakeover === 'boolean';
      const endpoint = effectiveEndpoint();
      const pending = sendRequest({
        op: 'claim',
        target_keys: keys,
        owner_id: resolvedOwner,
        override_soft_takeover: hasExplicitOverride ? overrideSoftTakeover : false,
        use_domain_policy: !hasExplicitOverride,
      }, 'lease', { signal, endpoint }).then((payload) => {
        const lease = decodeDeviceLease(payload);
        const ticket = leaseTicket(lease ?? {});
        claimedLeases.set(`${ticket.runtime_instance}:${ticket.lease_id}`, { ticket, endpoint });
        return lease;
      });
      pendingClaims.add(pending);
      try {
        return await pending;
      } finally {
        pendingClaims.delete(pending);
      }
    },

    async releaseLease({ leaseId = undefined, runtimeInstance = null, ownerId = null, lease = null, signal } = {}) {
      const ticket = leaseTicket(lease ?? { lease_id: leaseId, runtime_instance: runtimeInstance, owner_id: ownerId });
      if (!isMounted() || (handshakeInfo && ticket.runtime_instance !== handshakeInfo.runtime_instance)) {
        throw new DeviceIpcError('invalid_lease', 'Lease does not belong to the active runtime.');
      }
      return releaseTicket(ticket, signal);
    },

    async observe({ target, options = {}, overlay = null, signal } = {}) {
      const targetKey = canonicalizeTargetKey(target);
      if (!targetKey) {
        throw new DeviceIpcError('invalid_request', 'observe requires a target key.');
      }
      const rustOptions = options && typeof options === 'object' && ('include_accessibility' in options || 'max_size' in options)
        ? options
        : encodeObserveOptionsToRust(options || {});
      const payload = await sendRequest({
        op: 'observe',
        target: targetKey,
        options: rustOptions,
        ...(overlay === 'grid' ? { overlay: 'grid' } : {}),
      }, 'observed', { signal });
      return decodeObservedFrame({ type: 'observed', payload });
    },

    async act(envelope, { signal, includeHostToken = false, actorOrigin = undefined, timeoutMs = undefined } = {}) {
      const normalizedOrigin = typeof actorOrigin === 'string' && actorOrigin.trim()
        ? actorOrigin.trim()
        : (typeof envelope?.actor_origin === 'string' && envelope.actor_origin.trim()
            ? envelope.actor_origin.trim()
            : undefined);
      let wireEnvelope = envelope && typeof envelope === 'object' ? { ...envelope } : envelope;
      if (wireEnvelope && typeof wireEnvelope === 'object') {
        if ('actor_origin' in wireEnvelope) {
          delete wireEnvelope.actor_origin;
        }
        if ('override_human_takeover' in wireEnvelope && 'override_soft_takeover' in wireEnvelope) {
          delete wireEnvelope.override_soft_takeover;
        }
        if (wireEnvelope.binding && typeof wireEnvelope.binding === 'object') {
          wireEnvelope.binding = {
            ...wireEnvelope.binding,
            connection_generation: toWireU64(wireEnvelope.binding.connection_generation, 0),
            geometry_rev: toWireU64(wireEnvelope.binding.geometry_rev, 0),
          };
        }
        if (wireEnvelope.lease_epoch !== undefined && wireEnvelope.lease_epoch !== null) {
          wireEnvelope.lease_epoch = toWireU64(wireEnvelope.lease_epoch, 0);
        }
      }
      const req = {
        op: 'act',
        envelope: wireEnvelope,
        ...(normalizedOrigin ? { actor_origin: normalizedOrigin } : {}),
      };
      const payload = await sendRequest(req, 'act_receipt', {
        signal,
        expectedRuntimeInstance: envelope.binding?.runtime_instance,
        includeHostToken: Boolean(includeHostToken),
        ...(timeoutMs !== undefined ? { timeoutMs } : {}),
      });
      return decodeActionReceipt({ type: 'act_receipt', payload });
    },

    async takeover({ target, actor = 'human', kind = 'manual_lock', ownerId = clientName, cause = null, signal } = {}) {
      const payload = await sendRequest({
        op: 'takeover',
        target: canonicalizeTargetKey(target),
        actor,
        kind,
        owner_id: ownerId,
        ...(cause ? { cause } : {}),
      }, 'control_transition', { signal, includeHostToken: actor !== 'agent' });
      return decodeControlTransition({ type: 'control_transition', payload });
    },

    async releaseTakeover({ target, actor = 'human', ownerId = null, cause = null, signal } = {}) {
      const payload = await sendRequest({
        op: 'release_takeover',
        target: canonicalizeTargetKey(target),
        actor,
        ...(ownerId ? { owner_id: ownerId } : {}),
        ...(cause ? { cause } : {}),
      }, 'control_transition', { signal, includeHostToken: actor !== 'agent' });
      return decodeControlTransition({ type: 'control_transition', payload });
    },

    async humanPreemptBegin({ target, sessionId = '', ownerId = clientName, cause = 'preview_human_preempt', expectedRuntimeInstance, signal } = {}) {
      const resolvedOwner = String(ownerId || clientName);
      const resolvedSession = String(sessionId || resolvedOwner);
      const payload = await sendRequest({
        op: 'human_preempt_begin',
        target: canonicalizeTargetKey(target),
        session_id: resolvedSession,
        owner_id: resolvedOwner,
        ...(cause ? { cause: String(cause) } : {}),
      }, 'control_transition', { signal, expectedRuntimeInstance, includeHostToken: true });
      return decodeControlTransition({ type: 'control_transition', payload });
    },

    async humanGestureEnd({ target, sessionId = '', cause = 'gesture_end', signal } = {}) {
      const resolvedSession = String(sessionId || clientName);
      const payload = await sendRequest({
        op: 'human_gesture_end',
        target: canonicalizeTargetKey(target),
        session_id: resolvedSession,
        ...(cause ? { cause: String(cause) } : {}),
      }, 'control_transition', { signal, includeHostToken: true });
      return decodeControlTransition({ type: 'control_transition', payload });
    },

    closeGestureControl({ target = null, sessionId = null } = {}) {
      if (!activeTransport || typeof activeTransport.closeGestureControl !== 'function') {
        return false;
      }
      const normalizedTarget = target !== null ? canonicalizeTargetKey(target) : null;
      return activeTransport.closeGestureControl({
        target: normalizedTarget,
        sessionId: sessionId !== null ? String(sessionId) : null,
      });
    },

    hasGestureControl({ target = null, sessionId = null } = {}) {
      if (!activeTransport || typeof activeTransport.hasGestureControl !== 'function') {
        return false;
      }
      const normalizedTarget = target !== null ? canonicalizeTargetKey(target) : null;
      return activeTransport.hasGestureControl({
        target: normalizedTarget,
        sessionId: sessionId !== null ? String(sessionId) : null,
      });
    },

    async setControlPolicy({ target, policy, signal } = {}) {
      const targetKey = canonicalizeTargetKey(target);
      if (!targetKey || !policy || typeof policy !== 'object') {
        throw new DeviceIpcError('invalid_request', 'setControlPolicy requires target and policy.');
      }
      const rawDeadband = policy.deadband_px ?? policy.deadbandPx;
      const parsedDeadband = rawDeadband === undefined || rawDeadband === null || rawDeadband === ''
        ? NaN
        : Number(rawDeadband);
      const deadbandPx = Number.isFinite(parsedDeadband)
        ? Math.max(0, Math.round(parsedDeadband))
        : 48;
      const payload = await sendRequest({
        op: 'set_control_policy',
        target: targetKey,
        policy: {
          auto_yield: Boolean(policy.auto_yield ?? policy.autoYield),
          deadband_px: deadbandPx,
          last_actor_wins: Boolean(policy.last_actor_wins ?? policy.lastActorWins),
        },
      }, 'control_policy', { signal, includeHostToken: true });
      return decodeControlState(payload);
    },

    async emergencyStop({ reason = 'user_estop', signal } = {}) {
      const payload = await sendRequest({ op: 'emergency_stop', reason }, 'control_transition', {
        signal,
        includeHostToken: true,
      });
      return decodeControlTransition({ type: 'control_transition', payload });
    },

    async clearEmergencyStop({ actor = 'human', signal } = {}) {
      const payload = await sendRequest({ op: 'clear_emergency_stop', actor }, 'control_transition', {
        signal,
        includeHostToken: true,
      });
      return decodeControlTransition({ type: 'control_transition', payload });
    },

    async listWindows({ target = null, query = null, signal } = {}) {
      const payload = await sendRequest({
        op: 'list_windows',
        ...(target ? { target: canonicalizeTargetKey(target) } : {}),
        ...(typeof query === 'string' && query.trim() ? { query: query.trim() } : {}),
      }, 'windows', { signal });
      return decodeWindowEntries({ type: 'windows', payload });
    },

    async windowAction({ target = null, action, windowId = '', signal } = {}) {
      return sendRequest({
        op: 'window_action',
        ...(target ? { target: canonicalizeTargetKey(target) } : {}),
        action: String(action || ''),
        window_id: String(windowId || ''),
      }, 'window_action_result', { signal });
    },

    subscribeScreen({ binding, offer = {}, sessionId = null, includeHostToken = undefined, signal = null } = {}) {
      if (!supportsScreenStream()) {
        throw new DeviceIpcError('unsupported_capability', 'Connected device runtime transport does not support subscribe_screen streams.');
      }
      const rustOffer = offer && typeof offer === 'object' && Array.isArray(offer.offers) && offer.offers.every((c) => c === 'jpeg' || c === 'png' || c === 'h264_annex_b' || c === 'rect_v1' || c === 'rgba_raw')
        ? offer
        : encodeScreenOfferToRust(offer || {});
      const cleanSessionId = typeof sessionId === 'string' && sessionId.trim() ? sessionId.trim() : null;
      const shouldIncludeHostToken = includeHostToken !== undefined
        ? Boolean(includeHostToken)
        : Boolean(cleanSessionId);
      const token = shouldIncludeHostToken ? effectiveHostToken() : null;
      const pinnedInstance = decodeUuid(binding?.runtime_instance) || handshakedRuntimeInstance || null;
      const rawStream = activeTransport.subscribeScreen(
        { binding, offer: rustOffer, ...(cleanSessionId ? { sessionId: cleanSessionId } : {}), signal },
        {
          signal,
          endpoint: activeEndpoint,
          includeHostToken: shouldIncludeHostToken,
          ...(token ? { hostToken: token } : {}),
          ...(pinnedInstance ? { runtimeInstance: pinnedInstance } : {}),
        },
      );
      return {
        close: () => rawStream.close?.(),
        async next() {
          const item = await rawStream.next();
          if (item.done) return item;
          return { value: translateRustScreenFrame(item.value), done: false };
        },
        async return() {
          return rawStream.return ? rawStream.return() : { value: undefined, done: true };
        },
        [Symbol.asyncIterator]() {
          return this;
        },
      };
    },
  };
}
