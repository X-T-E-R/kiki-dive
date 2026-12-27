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
 * Build a versioned `DeviceIpcWireRequest` matching `crates/cua-devices/src/ipc.rs:53-62`.
 */
export function createDeviceIpcEnvelope(
  request,
  { protocolVersion = DEVICE_IPC_PROTOCOL_VERSION, hostToken = null } = {},
) {
  if (!request || typeof request !== 'object') {
    throw new DeviceIpcError('invalid_request', 'Device IPC request must be a plain object.');
  }
  return {
    protocol_version: protocolVersion,
    request,
    ...(typeof hostToken === 'string' && hostToken ? { host_token: hostToken } : {}),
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
    connection_generation: Number.isFinite(Number(raw.connection_generation)) ? Number(raw.connection_generation) : 0,
    geometry_rev: Number.isFinite(Number(raw.geometry_rev)) ? Number(raw.geometry_rev) : 0,
  };
}

export function decodeFrameRef(raw) {
  if (!raw || typeof raw !== 'object') return null;
  return {
    ...raw,
    binding: decodeBinding(raw.binding),
    observation_id: Number.isFinite(Number(raw.observation_id)) ? Number(raw.observation_id) : 0,
    source_seq: Number.isFinite(Number(raw.source_seq)) ? Number(raw.source_seq) : 0,
    captured_at_ms: Number.isFinite(Number(raw.captured_at_ms)) ? Number(raw.captured_at_ms) : 0,
    passive: Boolean(raw.passive),
  };
}

export function decodeDeviceLease(raw) {
  if (!raw || typeof raw !== 'object') return null;
  return {
    ...raw,
    lease_id: Number.isFinite(Number(raw.lease_id)) ? Number(raw.lease_id) : raw.lease_id,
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
      policy: { auto_yield: false, deadband_px: 48, last_actor_wins: false },
    };
  }
  return {
    holder: CONTROL_HOLDERS.has(raw.holder) ? raw.holder : 'free',
    kind: CONTROL_KINDS.has(raw.kind) ? raw.kind : 'soft',
    epoch: typeof raw.epoch === 'bigint' ? raw.epoch : (Number.isFinite(Number(raw.epoch)) ? Number(raw.epoch) : 0),
    cause: typeof raw.cause === 'string' ? raw.cause : null,
    owner_id: typeof raw.owner_id === 'string' ? raw.owner_id : null,
    policy: {
      auto_yield: Boolean(raw.policy?.auto_yield),
      deadband_px: Number.isFinite(Number(raw.policy?.deadband_px)) ? Number(raw.policy.deadband_px) : 48,
      last_actor_wins: Boolean(raw.policy?.last_actor_wins),
    },
  };
}

export function decodeTargetRecord(raw) {
  if (!raw || typeof raw !== 'object' || typeof raw.key !== 'string') {
    throw new DeviceIpcError('invalid_target_record', 'TargetRecord missing key.');
  }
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
      generation: Number.isFinite(Number(raw.connection?.generation)) ? Number(raw.connection.generation) : 0,
      live_ref: raw.connection?.live_ref ?? null,
      transport: raw.connection?.transport ?? null,
      reason: raw.connection?.reason ?? null,
    },
    caps: {
      supported: Array.isArray(raw.caps?.supported) ? raw.caps.supported : [],
      usable: Array.isArray(raw.caps?.usable) ? raw.caps.usable : [],
      blocked_by: raw.caps?.blocked_by && typeof raw.caps.blocked_by === 'object' ? raw.caps.blocked_by : {},
    },
    last_verified_at_ms: Number.isFinite(Number(raw.last_verified_at_ms)) ? Number(raw.last_verified_at_ms) : null,
    stale_since_ms: Number.isFinite(Number(raw.stale_since_ms)) ? Number(raw.stale_since_ms) : null,
    geometry: raw.geometry && typeof raw.geometry === 'object' ? raw.geometry : null,
    input_domains: Array.isArray(raw.input_domains) ? raw.input_domains : [],
    control: decodeControlState(raw.control),
    revision: Number.isFinite(Number(raw.revision)) ? Number(raw.revision) : 0,
  };
}

export function decodeSnapshotL0(raw) {
  const body = unwrapDeviceIpcResponse(raw, 'snapshot');
  if (!body || typeof body !== 'object') {
    throw new DeviceIpcError('invalid_snapshot', 'SnapshotResponse must be an object.');
  }
  return {
    runtime_instance: decodeUuid(body.runtime_instance),
    rev: Number.isFinite(Number(body.rev)) ? Number(body.rev) : 0,
    selected: typeof body.selected === 'string' ? body.selected : null,
    freshness: typeof body.freshness === 'string' ? body.freshness : 'stale',
    emergency_latched: Boolean(body.emergency_latched),
    emergency_epoch: Number.isFinite(Number(body.emergency_epoch)) ? Number(body.emergency_epoch) : 0,
    records: Array.isArray(body.records) ? body.records.map(decodeTargetRecord) : [],
  };
}

export function decodeWatchEvent(raw) {
  const body = unwrapDeviceIpcResponse(raw, 'watch_event');
  if (!body || typeof body !== 'object' || typeof body.kind !== 'string') {
    throw new DeviceIpcError('invalid_watch_event', 'WatchEvent missing kind.');
  }
  if (body.kind === 'upsert') {
    return { kind: 'upsert', rev: Number(body.rev) || 0, record: decodeTargetRecord(body.record) };
  }
  if (body.kind === 'remove') {
    return { kind: 'remove', rev: Number(body.rev) || 0, key: String(body.key || '') };
  }
  if (body.kind === 'selection') {
    return {
      kind: 'selection',
      rev: Number(body.rev) || 0,
      scope: typeof body.scope === 'string' ? body.scope : 'default',
      selected: typeof body.selected === 'string' ? body.selected : null,
    };
  }
  if (body.kind === 'emergency') {
    return {
      kind: 'emergency',
      rev: Number(body.rev) || 0,
      latched: Boolean(body.latched),
      epoch: Number(body.epoch) || 0,
      reason: typeof body.reason === 'string' ? body.reason : null,
    };
  }
  if (body.kind === 'reset') {
    return { kind: 'reset', snapshot: decodeSnapshotL0(body.snapshot) };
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
    revoked_epoch: Number.isFinite(Number(body.revoked_epoch)) ? Number(body.revoked_epoch) : 0,
    emergency_latched: Boolean(body.emergency_latched),
    emergency_epoch: Number.isFinite(Number(body.emergency_epoch)) ? Number(body.emergency_epoch) : 0,
    released_adapters: Array.isArray(body.released_adapters) ? body.released_adapters : [],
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
export function toRustCoordinateMode(mode) {
  const raw = typeof mode === 'string' ? mode.trim().toLowerCase() : '';
  return TOOL_COORD_MODE_TO_RUST[raw] || 'normalized1000';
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
    connection_generation: Math.max(0, Math.trunc(Number(record.connection?.generation ?? 0))),
    geometry_rev: Math.max(0, Math.trunc(Number(record.geometry?.rev ?? 0))),
  };
}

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
  const mw = Number(maxWidth);
  const mh = Number(maxHeight);
  if (Number.isFinite(mw) && mw > 0 && Number.isFinite(mh) && mh > 0) {
    opts.max_size = [Math.round(mw), Math.round(mh)];
  } else if (Number.isFinite(mw) && mw > 0) {
    opts.max_size = [Math.round(mw), Math.round(mw)];
  } else if (Number.isFinite(mh) && mh > 0) {
    opts.max_size = [Math.round(mh), Math.round(mh)];
  }
  if (roi && typeof roi === 'object') {
    const rw = Math.round(Number(roi.width));
    const rh = Math.round(Number(roi.height));
    if (Number.isFinite(rw) && rw > 0 && Number.isFinite(rh) && rh > 0) {
      opts.roi = {
        x: Math.round(Number(roi.x) || 0),
        y: Math.round(Number(roi.y) || 0),
        width: rw,
        height: rh,
      };
    }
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

function defaultScrollCenter({ coordinateMode = 'normalized_1000', logicalSize = null, imageSize = null } = {}) {
  const mode = toRustCoordinateMode(coordinateMode);
  if (mode === 'normalized01') return [0.5, 0.5];
  if (mode === 'target_pixels') {
    const w = Number(logicalSize?.width);
    const h = Number(logicalSize?.height);
    if (Number.isFinite(w) && w > 0 && Number.isFinite(h) && h > 0) return [w / 2, h / 2];
    return [0, 0];
  }
  if (mode === 'image_pixels') {
    const w = Number(imageSize?.width ?? logicalSize?.width);
    const h = Number(imageSize?.height ?? logicalSize?.height);
    if (Number.isFinite(w) && w > 0 && Number.isFinite(h) && h > 0) return [w / 2, h / 2];
    return [0, 0];
  }
  return [500, 500];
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
        const [defX, defY] = defaultScrollCenter(coordContext);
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
      case 'key_down': {
        const primary = normalizeKeyName(a.key ?? a.code ?? '');
        const mods = Array.isArray(a.modifiers) ? a.modifiers.map(normalizeKeyName).filter(Boolean) : [];
        const keys = [];
        for (const m of mods) {
          if (!keys.some((k) => k.toLowerCase() === m.toLowerCase())) keys.push(m);
        }
        if (primary && !keys.some((k) => k.toLowerCase() === primary.toLowerCase())) {
          keys.push(primary);
        }
        if (keys.length === 0) {
          return { error: `key_down at index ${i} requires a key.` };
        }
        steps.push({ kind: 'key', keys });
        break;
      }
      case 'key_up': {
        steps.push({ kind: 'release_all' });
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
          generation: Number(binding?.connection_generation || 0),
          epoch: (Number(p.epoch) || 0) >>> 0,
          geometryRev: (Number(binding?.geometry_rev ?? geom?.rev ?? 0)) >>> 0,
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
      capabilities: rec.caps.usable.length > 0 ? rec.caps.usable : rec.caps.supported,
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
 * Single canonical projection from legacy `dive-service` inventory to Wave 0 `SnapshotResponse`
 * (consumed by `handlePanelRequest('state')` so `preview-shell.mjs` holds zero duplicate mappers).
 */
export function projectLegacyInventoryToSnapshot(inv, { runtimeInstance = 'legacy-dive-service', rev = 1 } = {}) {
  const list = Array.isArray(inv?.targets) ? inv.targets : [];
  const records = list.map((t) => {
    const key = canonicalizeTargetKey(t.id || '');
    const isPhone = key.startsWith('phone:') || t.platform === 'android' || t.kind === 'android_phone';
    const isLocal = t.providerId === 'local' || key.startsWith('local:');
    const kind = t.kind === 'local-window'
      ? 'local_window'
      : (isPhone ? 'android_phone' : (isLocal ? 'local_display' : (t.kind || 'remote_desktop')));
    const w = Number(t.dimensions?.width || t.bounds?.width || 0);
    const h = Number(t.dimensions?.height || t.bounds?.height || 0);
    const dpi = Number(t.dimensions?.scaleFactor || t.scaleFactor || 1);
    const holder = t.takeoverActive ? 'human' : (t.controlledBy === 'human' ? 'human' : 'free');
    const controlKind = t.control?.kind || (t.takeoverActive ? (t.acquiredBy === 'agent' ? 'agent_pause' : 'manual_lock') : 'soft');
    const hasPolicy = t.control?.policy && typeof t.control.policy === 'object';
    const presence = t.presence || (t.online === false ? 'offline' : (t.online === true ? 'online' : 'unknown'));
    const phase = t.connection?.phase || (presence === 'online' ? 'ready' : (presence === 'offline' ? 'lost' : 'detached'));
    const supportedCaps = Array.isArray(t.caps?.supported)
      ? t.caps.supported
      : (Array.isArray(t.capabilities) ? t.capabilities : []);
    const usableCaps = Array.isArray(t.caps?.usable)
      ? t.caps.usable
      : (phase === 'ready' ? supportedCaps : []);
    return {
      key,
      aliases: Array.isArray(t.aliases) ? t.aliases : [],
      kind,
      label: t.label || key,
      origin: isLocal ? 'system' : 'discovered',
      saved: Boolean(t.saved),
      endpoints: Array.isArray(t.endpoints) ? t.endpoints : [],
      presence,
      connection: {
        phase,
        generation: Number(t.connection?.generation || 1),
        live_ref: t.connection?.live_ref ?? t.hwnd ?? null,
        transport: t.connection?.transport || t.providerId || 'legacy',
        reason: t.connection?.reason ?? null,
      },
      caps: {
        supported: supportedCaps,
        usable: usableCaps,
        blocked_by: t.caps?.blocked_by || {},
      },
      last_verified_at_ms: t.lastVerifiedAtMs ?? null,
      stale_since_ms: t.staleSinceMs ?? null,
      geometry: w > 0 && h > 0
        ? {
            rev: Number(t.geometry?.rev || 1),
            source_px: [w, h],
            logical_px: [Math.round(w / dpi), Math.round(h / dpi)],
            origin_px: [Number(t.bounds?.x || 0), Number(t.bounds?.y || 0)],
            content_rect: t.geometry?.content_rect || { x: 0, y: 0, width: w, height: h },
            rotation: Number(t.geometry?.rotation || 0),
            dpi,
            display_id: t.deviceName || key,
          }
        : null,
      input_domains: Array.isArray(t.inputDomains) ? t.inputDomains : [],
      control: {
        holder,
        kind: controlKind,
        epoch: Number(t.control?.epoch || 0),
        cause: t.takeoverReason || t.control?.cause || null,
        owner_id: t.control?.owner_id || null,
        policy: hasPolicy
          ? {
              auto_yield: Boolean(t.control.policy.auto_yield),
              deadband_px: Number.isFinite(Number(t.control.policy.deadband_px)) ? Number(t.control.policy.deadband_px) : 48,
              last_actor_wins: Boolean(t.control.policy.last_actor_wins),
            }
          : {
              auto_yield: false,
              deadband_px: 48,
              last_actor_wins: Boolean(t.supportsSoftTakeover),
            },
      },
      revision: Number(t.revision || rev),
    };
  });

  return {
    runtime_instance: runtimeInstance,
    rev,
    selected: inv?.selectedTargetId ? canonicalizeTargetKey(inv.selectedTargetId) : (records[0]?.key ?? null),
    freshness: inv?.freshness || (records.length > 0 ? 'fresh' : 'cold'),
    emergency_latched: Boolean(inv?.emergencyLatched),
    emergency_epoch: Number(inv?.emergencyEpoch || 0),
    records,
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

  function isMounted() {
    return Boolean(activeTransport && typeof activeTransport.exchange === 'function');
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
      clearHandshakeState();
      lastProbeError = null;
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
    if (!isNativeTransport()) return true;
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
      act: Boolean(handshaked && (caps.has('arbiter.physical_domains.v1') || caps.has('local.desktop.v1'))),
      windows: Boolean(handshaked && (caps.has('local.desktop.v1') || caps.has('windows.rescue.v1'))),
    };
  }

  function getStatus() {
    const disc = isNativeTransport() ? syncTransportDiscovery() : null;
    const mounted = isMounted();
    const native = isNativeTransport();
    const online = native ? Boolean(disc?.available && handshakeInfo) : mounted;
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

  function redactError(err, extraSecrets = []) {
    if (!err || typeof err !== 'object' || typeof err.message !== 'string') return err;
    if (typeof activeTransport?.redactDiagnostic === 'function') {
      err.message = activeTransport.redactDiagnostic(err.message, extraSecrets);
    } else {
      const tok = effectiveHostToken();
      const secrets = [...(Array.isArray(extraSecrets) ? extraSecrets : []), ...(tok ? [tok] : [])];
      for (const s of secrets) {
        if (typeof s === 'string' && s.length > 0) {
          err.message = err.message.split(s).join('[REDACTED]');
        }
      }
    }
    return err;
  }

  async function sendRequest(request, expectedType, { signal, includeHostToken = false, skipAutoHandshake = false, secrets = [] } = {}) {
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
    const token = includeHostToken ? effectiveHostToken() : null;
    const envelope = createDeviceIpcEnvelope(request, {
      protocolVersion: DEVICE_IPC_PROTOCOL_VERSION,
      hostToken: token,
    });
    try {
      const raw = await activeTransport.exchange(envelope, {
        signal,
        endpoint: activeEndpoint,
        ...(native ? { includeHostToken, secrets } : {}),
      });
      if (native) {
        syncTransportDiscovery();
      }
      return unwrapDeviceIpcResponse(raw, expectedType);
    } catch (err) {
      redactError(err, secrets);
      if (native && (err?.code === 'transport_before_dispatch' || err?.code === 'delivery_unknown_after_send')) {
        clearHandshakeState();
        lastProbeError = err;
      }
      throw err;
    }
  }

  async function performHandshake({ capabilities = requiredCapabilities, signal } = {}) {
    const discBefore = isNativeTransport() ? syncTransportDiscovery() : null;
    const payload = await sendRequest({
      op: 'handshake',
      client_name: clientName,
      required_capabilities: Array.isArray(capabilities) ? capabilities : [],
    }, 'handshake_ack', { signal, skipAutoHandshake: true });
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
    handshakeInfo = ack;
    handshakedEndpoint = activeEndpoint || discAfter?.endpoint || discBefore?.endpoint || null;
    handshakedRuntimeInstance = ack.runtime_instance;
    lastProbeError = null;
    return ack;
  }

  async function ensureHandshake({ signal } = {}) {
    if (!isMounted()) return null;
    if (isNativeTransport()) {
      syncTransportDiscovery();
    }
    if (handshakeInfo) return handshakeInfo;
    if (!handshakePromise) {
      handshakePromise = performHandshake({ signal }).finally(() => {
        handshakePromise = null;
      });
    }
    return handshakePromise;
  }

  async function ensureOnline({ signal = null, forceProbe = false } = {}) {
    if (!isMounted()) {
      return { online: false, reason: 'not_mounted', handshake: null, discovery: null };
    }
    if (!isNativeTransport()) {
      const handshake = await ensureHandshake({ signal }).catch(() => null);
      return { online: true, reason: 'injected', handshake, discovery: null };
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

  function configure({
    transport: nextTransport,
    endpoint: nextEndpoint,
    runtimeFile: nextRuntimeFile,
    configDir: nextConfigDir,
    hostToken: nextHostToken,
    homeDir: nextHomeDir,
    timeoutMs: nextTimeoutMs,
  } = {}) {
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
        activeTransport.configure(patch);
      }
    }
    clearHandshakeState();
    lastDiscovery = null;
    lastProbeError = null;
  }

  function dispose() {
    clearHandshakeState();
    lastDiscovery = null;
    if (activeTransport && typeof activeTransport.dispose === 'function') {
      activeTransport.dispose();
    }
  }

  return {
    protocolVersion: DEVICE_IPC_PROTOCOL_VERSION,
    get endpoint() { return effectiveEndpoint(); },
    isMounted,
    isNativeTransport,
    isOnline,
    hasHostToken,
    supportsWatch,
    supportsScreenStream,
    getHandshake: () => handshakeInfo,
    getNegotiatedCapabilities,
    getStatus,
    hasCapability(cap) {
      return Boolean(handshakeInfo?.capabilities?.includes(cap));
    },
    redactText(text, extraSecrets = []) {
      const dummy = { message: typeof text === 'string' ? text : String(text ?? '') };
      redactError(dummy, extraSecrets);
      return dummy.message;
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
        { signal, endpoint: activeEndpoint },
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
        if (err instanceof Error && typeof err.message === 'string' && typeof secret === 'string' && secret.length > 0) {
          err.message = err.message.split(secret).join('[REDACTED]');
        }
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
      const decoded = decodeLifecycleReceipt({ type: 'lifecycle', payload });
      if (decoded.error_message && typeof activeTransport?.redactDiagnostic === 'function') {
        decoded.error_message = activeTransport.redactDiagnostic(decoded.error_message, secrets);
      }
      return decoded;
    },

    async claim({ targetKeys = [], ownerId = clientName, overrideSoftTakeover = false, signal } = {}) {
      const keys = (Array.isArray(targetKeys) ? targetKeys : [targetKeys])
        .map((k) => canonicalizeTargetKey(k))
        .filter(Boolean);
      if (keys.length === 0) {
        throw new DeviceIpcError('invalid_request', 'claim requires at least one target key.');
      }
      const payload = await sendRequest({
        op: 'claim',
        target_keys: keys,
        owner_id: typeof ownerId === 'string' && ownerId.trim() ? ownerId.trim() : clientName,
        override_soft_takeover: Boolean(overrideSoftTakeover),
      }, 'lease', { signal });
      return decodeDeviceLease(payload);
    },

    async releaseLease({ leaseId, signal } = {}) {
      if (!Number.isFinite(Number(leaseId))) {
        throw new DeviceIpcError('invalid_request', 'releaseLease requires a numeric leaseId.');
      }
      await sendRequest({
        op: 'release_lease',
        lease_id: Math.trunc(Number(leaseId)),
      }, 'lease_released', { signal });
      return { ok: true };
    },

    async observe({ target, options = {}, signal } = {}) {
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
      }, 'observed', { signal });
      return decodeObservedFrame({ type: 'observed', payload });
    },

    async act(envelope, { signal, includeHostToken = false } = {}) {
      const payload = await sendRequest({ op: 'act', envelope }, 'act_receipt', {
        signal,
        includeHostToken: Boolean(includeHostToken),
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

    async setControlPolicy({ target, policy, signal } = {}) {
      const targetKey = canonicalizeTargetKey(target);
      if (!targetKey || !policy || typeof policy !== 'object') {
        throw new DeviceIpcError('invalid_request', 'setControlPolicy requires target and policy.');
      }
      const payload = await sendRequest({
        op: 'set_control_policy',
        target: targetKey,
        policy: {
          auto_yield: Boolean(policy.auto_yield ?? policy.autoYield),
          deadband_px: Math.max(0, Math.round(Number(policy.deadband_px ?? policy.deadbandPx ?? 48))),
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

    subscribeScreen({ binding, offer = {}, signal = null } = {}) {
      if (!supportsScreenStream()) {
        throw new DeviceIpcError('unsupported_capability', 'Connected device runtime transport does not support subscribe_screen streams.');
      }
      const rustOffer = offer && typeof offer === 'object' && Array.isArray(offer.offers) && offer.offers.every((c) => c === 'jpeg' || c === 'png' || c === 'h264_annex_b' || c === 'rect_v1' || c === 'rgba_raw')
        ? offer
        : encodeScreenOfferToRust(offer || {});
      const rawStream = activeTransport.subscribeScreen(
        { binding, offer: rustOffer, signal },
        { signal, endpoint: activeEndpoint },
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
