/**
 * Zero-dependency Node.js stdlib ESM Native Named Pipe / Unix Socket IPC Transport
 * for the Rust `cua-devices` `DeviceIpcServer` sub-endpoint.
 *
 * Wire protocol (verified 1:1 against `src/daemon/ipc.rs:1030-1155` & `crates/cua-devices/src/ipc.rs`):
 *   - OS local transport: Windows `\\.\pipe\...` or Unix `.sock` via `node:net` (`net.connect`)
 *   - Framing: `u32 BE` byte-length prefix + `rmp_serde::to_vec_named` MessagePack Named Map
 *   - Bounds: `MAX_REQUEST_BYTES = 1 MiB`, `MAX_RESPONSE_BYTES = 64 MiB`
 *   - Discovery: `KIKI_DIVE_DEVICE_IPC_ENDPOINT` -> `KIKI_DIVE_DEVICE_RUNTIME_FILE`
 *     -> `<configDir>/run/device-ipc.runtime.json` (`KIKIDIVE_HOME` -> `RUSTCUA_CONFIG_DIR` -> `~/.kikidive`)
 *   - Cancellation (F07): `AbortSignal` immediately destroys the underlying socket -> peer EOF
 *   - Delivery safety (F05): pre-send errors (`transport_before_dispatch`) may reload runtime.json
 *     and retry once on a restarted daemon; post-send mutating errors (`delivery_unknown_after_send`)
 *     NEVER auto-retry.
 */

import { readFileSync, statSync } from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';

import {
  DEVICE_IPC_PROTOCOL_VERSION,
  DeviceIpcError,
  parseDeviceIpcError,
  toWireU64,
} from './device-runtime-adapter.mjs';
import {
  DecodeError,
  Decoder,
  Encoder,
  ExtData,
  ExtensionCodec,
} from './vendor/msgpack-3.1.3.mjs';

export const MAX_REQUEST_BYTES = 1024 * 1024; // 1 MiB (`src/daemon/ipc.rs:1030`)
export const MAX_RESPONSE_BYTES = 64 * 1024 * 1024; // 64 MiB (`src/daemon/ipc.rs:1031`)
export const DEFAULT_DEVICE_IPC_TIMEOUT_MS = 15_000; // 15s (`crates/cua-devices/src/ipc.rs:31`)
export const DEFAULT_CREDENTIAL_TTL_MS = 120_000;

const RECONNECTABLE_ERR_CODES = new Set([
  'ENOENT',
  'ECONNREFUSED',
  'EPIPE',
  'ECONNRESET',
  'ENOTCONN',
  'EACCES',
  'EPERM',
]);

const MUTATING_IPC_OPS = new Set([
  'issue_credential_ref',
  'lifecycle',
  'claim',
  'release_lease',
  'human_preempt_begin',
  'human_gesture_end',
  'retry_release_inputs',
  'act',
  'takeover',
  'release_takeover',
  'set_control_policy',
  'emergency_stop',
  'clear_emergency_stop',
  'window_action',
]);

export const DEFAULT_STREAM_MAX_QUEUED_FRAMES = 2;
export const DEFAULT_STREAM_MAX_QUEUED_BYTES = 256 * 1024;

export function computeActBudgetTimeoutMs(steps, baseTimeoutMs = DEFAULT_DEVICE_IPC_TIMEOUT_MS) {
  if (!Number.isFinite(baseTimeoutMs) || baseTimeoutMs <= 0) {
    return baseTimeoutMs;
  }
  if (!Array.isArray(steps) || steps.length === 0) {
    return baseTimeoutMs;
  }
  let explicitWaitMs = 0;
  for (const step of steps) {
    if (!step || typeof step !== 'object') continue;
    const kind = String(step.kind || '');
    if (kind === 'wait' || kind === 'hold_key' || kind === 'drag' || kind === 'swipe' || kind === 'long_press') {
      const duration = Number(step.duration_ms ?? step.durationMs ?? step.ms);
      if (Number.isFinite(duration)) explicitWaitMs += Math.max(0, duration);
    }
  }
  const dynamicMs = steps.length * 400 + explicitWaitMs + 5_000;
  return Math.max(baseTimeoutMs, dynamicMs);
}

/**
 * Local diagnostic text pass-through (no regex rewriting or truncation).
 */
export function redactIpcDiagnostic(rawMessage) {
  return typeof rawMessage === 'string' ? rawMessage : String(rawMessage ?? '');
}

/**
 * Local diagnostic payload pass-through (preserves exact decoded keys, prototype, and values).
 */
export function redactDiagnosticPayload(value) {
  return value;
}

// ── MessagePack Codec (`@msgpack/msgpack@3.1.3` vendored, rmp_serde::to_vec_named compatible) ──

const MAX_MSGPACK_DEPTH = 128;
const MAX_SAFE_BIGINT = BigInt(Number.MAX_SAFE_INTEGER);
const MIN_SAFE_BIGINT = BigInt(Number.MIN_SAFE_INTEGER);
const MAX_UINT64 = 0xffffffffffffffffn;
const MIN_INT64 = -0x8000000000000000n;
const MAX_UINT32 = 0xffffffff;
const MIN_INT32 = -0x80000000;
const STRICT_TEXT_DECODER = new TextDecoder('utf-8', { fatal: true });
const PROTO_KEY = Symbol('msgpack.__proto__');

function isArrayBufferLike(value) {
  return value instanceof ArrayBuffer
    || (typeof SharedArrayBuffer !== 'undefined' && value instanceof SharedArrayBuffer);
}

function isBinaryLike(value) {
  return isArrayBufferLike(value) || ArrayBuffer.isView(value);
}

function toUint8ArrayView(input) {
  if (input instanceof ArrayBuffer) return new Uint8Array(input);
  if (ArrayBuffer.isView(input)) {
    return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
  }
  if (typeof SharedArrayBuffer !== 'undefined' && input instanceof SharedArrayBuffer) {
    return new Uint8Array(input);
  }
  return null;
}

class CompatExtensionCodec extends ExtensionCodec {
  tryToEncode(object) {
    if (object instanceof ExtData) return object;
    if (
      object
      && typeof object === 'object'
      && !Array.isArray(object)
      && !ArrayBuffer.isView(object)
      && !isArrayBufferLike(object)
    ) {
      const keys = Object.keys(object);
      if (
        keys.length === 2
        && keys.includes('extType')
        && keys.includes('data')
        && Number.isInteger(object.extType)
        && object.extType >= -128
        && object.extType <= 127
        && isBinaryLike(object.data)
      ) {
        const bytes = ArrayBuffer.isView(object.data)
          ? new Uint8Array(object.data.buffer, object.data.byteOffset, object.data.byteLength)
          : new Uint8Array(object.data);
        return new ExtData(object.extType, bytes);
      }
    }
    return null;
  }

  decode(data, type) {
    return { extType: type, data };
  }
}

const COMPAT_EXTENSION_CODEC = new CompatExtensionCodec();

class CompatEncoder extends Encoder {
  constructor({ containerMaxDepth = MAX_MSGPACK_DEPTH, ...options } = {}) {
    super({
      useBigInt64: true,
      ignoreUndefined: true,
      maxDepth: containerMaxDepth + 1,
      extensionCodec: COMPAT_EXTENSION_CODEC,
      ...options,
    });
    this.containerMaxDepth = containerMaxDepth;
  }

  assertContainerDepth(depth) {
    if (depth > this.containerMaxDepth) {
      throw new DeviceIpcError('invalid_msgpack_encode', `MessagePack nesting depth exceeded ${this.containerMaxDepth}`);
    }
  }

  encodeNumber(object) {
    if (Object.is(object, -0)) {
      // Preserve negative zero as IEEE-754 float64 (`0xcb`), matching the legacy codec.
      this.encodeNumberAsFloat(object);
      return;
    }
    if (Number.isSafeInteger(object)) {
      // `@msgpack/msgpack` with `useBigInt64: true` would otherwise encode integers
      // outside signed/unsigned 32-bit range as float64; project them to true
      // uint64 (`0xcf`) / int64 (`0xd3`) wire types for Rust `u64` / `i64`.
      if (object > MAX_UINT32 || object < MIN_INT32) {
        this.encodeBigInt64(BigInt(object));
        return;
      }
    }
    super.encodeNumber(object);
  }

  encodeBigInt64(object) {
    if (object > MAX_UINT64) {
      throw new RangeError(`MessagePack uint64 overflow: ${object}`);
    }
    if (object < MIN_INT64) {
      throw new RangeError(`MessagePack int64 underflow: ${object}`);
    }
    super.encodeBigInt64(object);
  }

  encodeArray(object, depth) {
    this.assertContainerDepth(depth);
    super.encodeArray(object, depth);
  }

  encodeMap(object, depth) {
    this.assertContainerDepth(depth);
    super.encodeMap(object, depth);
  }

  encodeObject(object, depth) {
    if (object instanceof Map) {
      this.encodeMapEntries(object, depth);
      return;
    }
    if (isArrayBufferLike(object)) {
      this.encodeBinary(object);
      return;
    }
    super.encodeObject(object, depth);
  }

  encodeMapEntries(map, depth) {
    this.assertContainerDepth(depth);
    const entries = [];
    for (const [key, value] of map.entries()) {
      if (value !== undefined) entries.push([key, value]);
    }
    const size = entries.length;
    if (size < 16) {
      this.writeU8(0x80 + size);
    } else if (size < 0x10000) {
      this.writeU8(0xde);
      this.writeU16(size);
    } else if (size < 0x100000000) {
      this.writeU8(0xdf);
      this.writeU32(size);
    } else {
      throw new Error(`Too large map object: ${size}`);
    }
    for (const [key, value] of entries) {
      this.doEncode(key, depth + 1);
      this.doEncode(value, depth + 1);
    }
  }
}

class CompatDecoder extends Decoder {
  constructor({ maxDepth = MAX_MSGPACK_DEPTH, ...options } = {}) {
    super({
      useBigInt64: true,
      extensionCodec: COMPAT_EXTENSION_CODEC,
      ...options,
    });
    this.maxDepth = maxDepth;
    this.proxyToTarget = new WeakMap();
    this.hasProtoProxy = false;
    this.mapKeyConverter = (key) => {
      if (key === PROTO_KEY) {
        // @msgpack/msgpack rejects `__proto__` map keys; store them as ordinary own
        // enumerable data properties without touching the prototype chain.
        const state = this.stack && typeof this.stack.top === 'function' ? this.stack.top() : null;
        if (state && state.map && !this.proxyToTarget.has(state.map)) {
          const target = state.map;
          const proxy = new Proxy(target, {
            set(t, prop, value) {
              if (prop === '__proto__') {
                Object.defineProperty(t, '__proto__', {
                  value,
                  enumerable: true,
                  writable: true,
                  configurable: true,
                });
                return true;
              }
              return Reflect.set(t, prop, value);
            },
          });
          this.proxyToTarget.set(proxy, target);
          this.hasProtoProxy = true;
          state.map = proxy;
        }
        return '__proto__';
      }
      if (typeof key === 'string' || typeof key === 'number') return key;
      if (typeof key === 'bigint') return key.toString();
      return String(key);
    };
  }

  readHeadByte() {
    const headByte = super.readHeadByte();
    if (
      this.stack.length >= this.maxDepth
      && (
        (headByte >= 0x80 && headByte <= 0x9f) // fixmap (0x80..0x8f) or fixarray (0x90..0x9f), including empty containers
        || headByte === 0xdc // array 16
        || headByte === 0xdd // array 32
        || headByte === 0xde // map 16
        || headByte === 0xdf // map 32
      )
    ) {
      throw new RangeError(`MessagePack nesting depth exceeded ${this.maxDepth}.`);
    }
    return headByte;
  }

  createExtraByteError(posToShow) {
    return new RangeError(
      `Trailing unconsumed bytes in MessagePack frame: extra ${this.view.byteLength - this.pos}`
      + ` of ${this.view.byteLength} byte(s) found at buffer[${posToShow}].`,
    );
  }

  decodeString(byteLength, headerOffset) {
    if (byteLength > this.maxStrLength) {
      throw new DecodeError(`Max length exceeded: UTF-8 byte length (${byteLength}) > maxStrLength (${this.maxStrLength})`);
    }
    if (this.bytes.byteLength < this.pos + headerOffset + byteLength) {
      throw new RangeError('Insufficient data');
    }
    const offset = this.pos + headerOffset;
    let str;
    try {
      str = STRICT_TEXT_DECODER.decode(this.bytes.subarray(offset, offset + byteLength));
    } catch (cause) {
      throw new DecodeError(`Invalid UTF-8 in MessagePack string: ${cause?.message || cause}`);
    }
    this.pos += headerOffset + byteLength;
    if (str === '__proto__' && this.stateIsMapKey()) {
      return PROTO_KEY;
    }
    return str;
  }

  decodeBinary(byteLength, headOffset) {
    if (byteLength > this.maxBinLength) {
      throw new DecodeError(`Max length exceeded: bin length (${byteLength}) > maxBinLength (${this.maxBinLength})`);
    }
    if (!this.hasRemaining(byteLength + headOffset)) {
      throw new RangeError('Insufficient data');
    }
    const offset = this.pos + headOffset;
    // Copy into an independent Uint8Array so retained media frames never pin receive buffers.
    const copy = this.bytes.slice(offset, offset + byteLength);
    this.pos += headOffset + byteLength;
    return copy;
  }

  readU64AsBigInt() {
    const value = this.view.getBigUint64(this.pos);
    this.pos += 8;
    return value <= MAX_SAFE_BIGINT ? Number(value) : value;
  }

  readI64AsBigInt() {
    const value = this.view.getBigInt64(this.pos);
    this.pos += 8;
    return value >= MIN_SAFE_BIGINT && value <= MAX_SAFE_BIGINT ? Number(value) : value;
  }
}

function unwrapProtoProxies(value, proxyToTarget) {
  if (value === null || typeof value !== 'object') return value;
  if (value instanceof Uint8Array) return value;
  if (proxyToTarget.has(value)) {
    const target = proxyToTarget.get(value);
    for (const key of Object.keys(target)) {
      const current = target[key];
      const next = unwrapProtoProxies(current, proxyToTarget);
      if (next !== current) {
        if (key === '__proto__') {
          Object.defineProperty(target, '__proto__', {
            value: next,
            enumerable: true,
            writable: true,
            configurable: true,
          });
        } else {
          target[key] = next;
        }
      }
    }
    return target;
  }
  if (Array.isArray(value)) {
    for (let i = 0; i < value.length; i += 1) {
      const current = value[i];
      const next = unwrapProtoProxies(current, proxyToTarget);
      if (next !== current) value[i] = next;
    }
    return value;
  }
  for (const key of Object.keys(value)) {
    const current = value[key];
    const next = unwrapProtoProxies(current, proxyToTarget);
    if (next !== current) {
      if (key === '__proto__') {
        Object.defineProperty(value, '__proto__', {
          value: next,
          enumerable: true,
          writable: true,
          configurable: true,
        });
      } else {
        value[key] = next;
      }
    }
  }
  return value;
}

function normalizeDecodeError(err) {
  const message = typeof err?.message === 'string' ? err.message : String(err);
  if (err instanceof RangeError) {
    if (/^Trailing unconsumed bytes\b/i.test(message)) {
      return new DeviceIpcError('invalid_msgpack_frame', message, { cause: err });
    }
    if (/nesting depth exceeded/i.test(message)) {
      return new DeviceIpcError('invalid_msgpack_frame', message, { cause: err });
    }
    return new DeviceIpcError('invalid_msgpack_frame', `Truncated MessagePack payload: ${message}.`, { cause: err });
  }
  if (/\b0xc1\b/i.test(message)) {
    return new DeviceIpcError('invalid_msgpack_frame', 'Encountered reserved MessagePack byte 0xc1.', { cause: err });
  }
  if (/UTF-8/i.test(message)) {
    return new DeviceIpcError('invalid_msgpack_frame', message, { cause: err });
  }
  return new DeviceIpcError('invalid_msgpack_frame', message || 'Invalid MessagePack payload.', { cause: err });
}

export function encodeMsgPack(value, { maxDepth = MAX_MSGPACK_DEPTH } = {}) {
  const encoder = new CompatEncoder({ containerMaxDepth: maxDepth });
  try {
    return encoder.encode(value);
  } catch (err) {
    if (err instanceof DeviceIpcError) throw err;
    if (err instanceof RangeError && /MessagePack (?:uint64 overflow|int64 underflow)/.test(err.message)) {
      throw err;
    }
    const message = typeof err?.message === 'string' ? err.message : String(err);
    if (/Too deep objects in depth/i.test(message)) {
      throw new DeviceIpcError('invalid_msgpack_encode', `MessagePack nesting depth exceeded ${maxDepth}`, { cause: err });
    }
    throw new DeviceIpcError('invalid_msgpack_encode', message, { cause: err });
  }
}

export function decodeMsgPack(input, { maxDepth = MAX_MSGPACK_DEPTH } = {}) {
  const bytes = toUint8ArrayView(input);
  if (!bytes) {
    throw new DeviceIpcError('invalid_msgpack_frame', 'Expected Uint8Array or ArrayBuffer for MessagePack decode.');
  }
  if (bytes.byteLength === 0) {
    throw new DeviceIpcError('invalid_msgpack_frame', 'Empty MessagePack buffer.');
  }
  const decoder = new CompatDecoder({ maxDepth });
  let decoded;
  try {
    decoded = decoder.decode(bytes);
  } catch (err) {
    if (err instanceof DeviceIpcError) throw err;
    throw normalizeDecodeError(err);
  }
  if (decoder.hasProtoProxy) {
    decoded = unwrapProtoProxies(decoded, decoder.proxyToTarget);
  }
  return decoded;
}

// ── u32 BE Length-Prefixed Framing (`src/daemon/ipc.rs:1030-1072`) ───────────

const UUID_HYPHEN_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export function encodeUuidBytes(raw) {
  if (raw instanceof Uint8Array && raw.byteLength === 16) return raw;
  if (ArrayBuffer.isView(raw) && raw.byteLength === 16) {
    return new Uint8Array(raw.buffer, raw.byteOffset, 16);
  }
  if (typeof raw !== 'string') return null;
  const trimmed = raw.trim();
  if (!UUID_HYPHEN_RE.test(trimmed)) return null;
  const buf = Buffer.from(trimmed.replace(/-/g, ''), 'hex');
  return new Uint8Array(buf.buffer, buf.byteOffset, 16);
}

function prepareWireEnvelopeForMsgPack(envelope) {
  if (!envelope || typeof envelope !== 'object') return envelope;
  if (typeof envelope.runtime_instance === 'string' && envelope.runtime_instance.trim()) {
    const uuidBytes = encodeUuidBytes(envelope.runtime_instance);
    if (uuidBytes) {
      return { ...envelope, runtime_instance: uuidBytes };
    }
  }
  return envelope;
}

export function frameMsgPack(value, { maxBytes = MAX_REQUEST_BYTES } = {}) {
  const payload = encodeMsgPack(value);
  if (payload.byteLength === 0 || payload.byteLength > maxBytes) {
    throw new DeviceIpcError(
      'ipc_frame_too_large',
      `Device IPC frame size ${payload.byteLength} exceeds limit ${maxBytes} bytes.`,
      { byteLength: payload.byteLength, maxBytes },
    );
  }
  const framed = new Uint8Array(4 + payload.byteLength);
  new DataView(framed.buffer).setUint32(0, payload.byteLength, false);
  framed.set(payload, 4);
  return framed;
}

export function createFrameAccumulator({ maxBytes = MAX_RESPONSE_BYTES } = {}) {
  const chunks = [];
  let headOffset = 0;
  let bufferedBytes = 0;
  let expectedLength = null;

  function consumeExact(n) {
    if (n === 0) return new Uint8Array(0);
    const first = chunks[0];
    const firstAvail = first.byteLength - headOffset;
    if (firstAvail >= n) {
      const slice = first.subarray(headOffset, headOffset + n);
      headOffset += n;
      bufferedBytes -= n;
      if (headOffset >= first.byteLength) {
        chunks.shift();
        headOffset = 0;
      }
      return slice;
    }
    const out = new Uint8Array(n);
    let written = 0;
    while (written < n) {
      const cur = chunks[0];
      const avail = cur.byteLength - headOffset;
      const take = Math.min(avail, n - written);
      out.set(cur.subarray(headOffset, headOffset + take), written);
      written += take;
      headOffset += take;
      bufferedBytes -= take;
      if (headOffset >= cur.byteLength) {
        chunks.shift();
        headOffset = 0;
      }
    }
    return out;
  }

  return {
    get pendingBytes() {
      return bufferedBytes;
    },

    push(chunk) {
      const view = chunk instanceof Uint8Array
        ? chunk
        : new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength);
      if (view.byteLength > 0) {
        chunks.push(view);
        bufferedBytes += view.byteLength;
      }
      const frames = [];
      while (true) {
        if (expectedLength === null) {
          if (bufferedBytes < 4) break;
          const hdr = consumeExact(4);
          const len = new DataView(hdr.buffer, hdr.byteOffset, 4).getUint32(0, false);
          if (len === 0) {
            throw new DeviceIpcError('invalid_ipc_frame', 'Device IPC received zero-length frame header.');
          }
          if (len > maxBytes) {
            throw new DeviceIpcError(
              'ipc_frame_too_large',
              `Device IPC response frame ${len} bytes exceeds limit ${maxBytes} bytes.`,
              { byteLength: len, maxBytes },
            );
          }
          expectedLength = len;
        }
        if (bufferedBytes < expectedLength) break;
        const body = consumeExact(expectedLength);
        expectedLength = null;
        frames.push(body);
      }
      return frames;
    },

    assertCleanEof() {
      if (expectedLength !== null || bufferedBytes > 0) {
        throw new DeviceIpcError(
          'ipc_frame_truncated',
          `Device IPC stream ended mid-frame (expected=${expectedLength ?? 'header'}, buffered=${bufferedBytes} bytes).`,
        );
      }
    },
  };
}

// ── Same-User Runtime Discovery (`device-ipc.runtime.json`) ──────────────────

export function resolveDeviceRuntimeFilePath({
  runtimeFile = null,
  configDir = null,
  env = process.env,
  homeDir = undefined,
} = {}) {
  if (typeof runtimeFile === 'string' && runtimeFile.trim()) {
    return path.resolve(runtimeFile.trim());
  }
  const envRuntime = typeof env?.KIKI_DIVE_DEVICE_RUNTIME_FILE === 'string'
    ? env.KIKI_DIVE_DEVICE_RUNTIME_FILE.trim()
    : '';
  if (envRuntime) {
    return path.resolve(envRuntime);
  }
  const resolvedConfigDir = (typeof configDir === 'string' && configDir.trim())
    ? configDir.trim()
    : ((typeof env?.KIKIDIVE_HOME === 'string' && env.KIKIDIVE_HOME.trim())
        ? env.KIKIDIVE_HOME.trim()
        : ((typeof env?.RUSTCUA_CONFIG_DIR === 'string' && env.RUSTCUA_CONFIG_DIR.trim())
            ? env.RUSTCUA_CONFIG_DIR.trim()
            : path.join(homeDir || os.homedir(), '.kikidive')));
  return path.join(path.resolve(resolvedConfigDir), 'run', 'device-ipc.runtime.json');
}

const discoveryFileCache = new Map();

export function readDeviceRuntimeDiscovery({
  runtimeFile = null,
  configDir = null,
  env = process.env,
  homeDir = undefined,
  forceReload = false,
} = {}) {
  const resolvedPath = resolveDeviceRuntimeFilePath({ runtimeFile, configDir, env, homeDir });
  let st = null;
  try {
    st = statSync(resolvedPath);
  } catch (err) {
    discoveryFileCache.delete(resolvedPath);
    if (err?.code === 'ENOENT') {
      return { found: false, runtimeFile: resolvedPath, error: null };
    }
    return {
      found: false,
      runtimeFile: resolvedPath,
      error: err?.message || String(err),
    };
  }

  if (!forceReload) {
    const cached = discoveryFileCache.get(resolvedPath);
    if (cached && cached.mtimeMs === st.mtimeMs && cached.size === st.size) {
      return cached.result;
    }
  }

  let text;
  try {
    text = readFileSync(resolvedPath, 'utf8');
  } catch (err) {
    discoveryFileCache.delete(resolvedPath);
    if (err?.code === 'ENOENT') {
      return { found: false, runtimeFile: resolvedPath, error: null };
    }
    return {
      found: false,
      runtimeFile: resolvedPath,
      error: err?.message || String(err),
    };
  }

  const cacheAndReturn = (result) => {
    if (discoveryFileCache.size >= 32) {
      discoveryFileCache.clear();
    }
    discoveryFileCache.set(resolvedPath, { mtimeMs: st.mtimeMs, size: st.size, result });
    return result;
  };

  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch (err) {
    return cacheAndReturn({
      found: false,
      runtimeFile: resolvedPath,
      error: `Invalid JSON in runtime file: ${err?.message || err}`,
    });
  }

  if (!parsed || typeof parsed !== 'object') {
    return cacheAndReturn({
      found: false,
      runtimeFile: resolvedPath,
      error: 'Runtime discovery file must contain a JSON object.',
    });
  }
  if (parsed.schema_version !== undefined && Number(parsed.schema_version) !== 1) {
    return cacheAndReturn({
      found: false,
      runtimeFile: resolvedPath,
      error: `Unsupported runtime discovery schema_version: ${String(parsed.schema_version)}`,
    });
  }
  const endpoint = typeof parsed.endpoint === 'string' ? parsed.endpoint.trim() : '';
  if (!endpoint) {
    return cacheAndReturn({
      found: false,
      runtimeFile: resolvedPath,
      error: 'Runtime discovery file missing non-empty endpoint.',
    });
  }

  const hostToken = typeof parsed.host_token === 'string' && parsed.host_token.trim()
    ? parsed.host_token.trim()
    : null;
  const runtimeInstance = typeof parsed.runtime_instance === 'string'
    ? parsed.runtime_instance.trim()
    : '';
  const protocolVersion = Number.isInteger(Number(parsed.protocol_version))
    ? Number(parsed.protocol_version)
    : DEVICE_IPC_PROTOCOL_VERSION;
  const pid = Number.isInteger(Number(parsed.pid)) ? Number(parsed.pid) : null;

  return cacheAndReturn({
    found: true,
    source: 'runtime_file',
    runtimeFile: resolvedPath,
    schemaVersion: Number(parsed.schema_version ?? 1),
    endpoint,
    protocolVersion,
    runtimeInstance,
    pid,
    hostToken,
    error: null,
  });
}

function inferCredentialPurpose(target = '', op = '', explicitPurpose = null) {
  if (typeof explicitPurpose === 'string' && explicitPurpose.trim()) {
    return explicitPurpose.trim();
  }
  const cleanOp = String(op || '').trim().toLowerCase();
  const cleanTarget = String(target || '').trim().toLowerCase();
  if (cleanOp === 'pair' || cleanTarget.startsWith('phone:') || cleanTarget.startsWith('android:')) {
    return 'adb_pairing_code';
  }
  if (cleanTarget.startsWith('vnc:') || cleanTarget.startsWith('pve:')) {
    return 'vnc_password';
  }
  return 'generic';
}

// ── Native Named Pipe / Unix Socket IPC Transport ────────────────────────────

export function createNativeDeviceIpcTransport({
  endpoint = null,
  runtimeFile = null,
  configDir = null,
  hostToken = null,
  timeoutMs = DEFAULT_DEVICE_IPC_TIMEOUT_MS,
  maxRequestBytes = MAX_REQUEST_BYTES,
  maxResponseBytes = MAX_RESPONSE_BYTES,
  env = process.env,
  homeDir = undefined,
  onRuntimeChange = null,
} = {}) {
  let explicitEndpoint = typeof endpoint === 'string' && endpoint.trim() ? endpoint.trim() : null;
  let explicitRuntimeFile = typeof runtimeFile === 'string' && runtimeFile.trim() ? runtimeFile.trim() : null;
  let explicitConfigDir = typeof configDir === 'string' && configDir.trim() ? configDir.trim() : null;
  let explicitHostToken = typeof hostToken === 'string' && hostToken.trim() ? hostToken.trim() : null;
  let activeHomeDir = homeDir;
  let activeTimeoutMs = Number.isFinite(Number(timeoutMs)) && Number(timeoutMs) >= 0
    ? Number(timeoutMs)
    : DEFAULT_DEVICE_IPC_TIMEOUT_MS;
  let runtimeChangeListener = typeof onRuntimeChange === 'function' ? onRuntimeChange : null;

  let lastDiscovery = null;
  let lastDiscoveryError = null;
  const activeSockets = new Set();
  const activeGestureSockets = new Map();

  function trackSocket(sock) {
    activeSockets.add(sock);
    sock.once('close', () => {
      activeSockets.delete(sock);
    });
  }

  function makeGestureSocketKey(target, sessionId) {
    const cleanTarget = typeof target === 'string' ? target.trim().toLowerCase() : '';
    const cleanSession = typeof sessionId === 'string' ? sessionId.trim() : '';
    if (!cleanTarget || !cleanSession) return '';
    return `${cleanTarget}::${cleanSession}`;
  }

  function retainGestureSocket(key, socket) {
    if (!key || !socket || socket.destroyed) return;
    const prev = activeGestureSockets.get(key);
    activeGestureSockets.set(key, socket);
    socket.on('error', () => {
      // Swallow post-ACK transport errors on idle keepalive gesture handles.
    });
    socket.once('close', () => {
      if (activeGestureSockets.get(key) === socket) {
        activeGestureSockets.delete(key);
      }
    });
    socket.unref?.();
    if (prev && prev !== socket) {
      try { prev.destroy(); } catch {}
    }
  }

  function closeGestureControl({ target = null, sessionId = null } = {}) {
    if (target !== null || sessionId !== null) {
      const key = makeGestureSocketKey(target, sessionId);
      if (!key) return false;
      const sock = activeGestureSockets.get(key);
      if (!sock) return false;
      activeGestureSockets.delete(key);
      try { sock.destroy(); } catch {}
      return true;
    }
    let closedAny = false;
    for (const [k, sock] of Array.from(activeGestureSockets.entries())) {
      activeGestureSockets.delete(k);
      try { sock.destroy(); } catch {}
      closedAny = true;
    }
    return closedAny;
  }

  function hasGestureControl({ target = null, sessionId = null } = {}) {
    if (target !== null || sessionId !== null) {
      const key = makeGestureSocketKey(target, sessionId);
      const sock = key ? activeGestureSockets.get(key) : null;
      return Boolean(sock && !sock.destroyed);
    }
    for (const sock of activeGestureSockets.values()) {
      if (sock && !sock.destroyed) return true;
    }
    return false;
  }

  function notifyIfDiscoveryChanged(next) {
    if (!next) return;
    const prev = lastDiscovery;
    const changed = Boolean(
      prev
      && (prev.endpoint !== next.endpoint
        || prev.runtimeInstance !== next.runtimeInstance
        || prev.hostToken !== next.hostToken),
    );
    lastDiscovery = next;
    lastDiscoveryError = null;
    if (changed) dispose();
    if (changed && typeof runtimeChangeListener === 'function') {
      try {
        runtimeChangeListener({
          endpoint: next.endpoint,
          runtimeInstance: next.runtimeInstance,
          pid: next.pid,
          protocolVersion: next.protocolVersion,
          hasHostToken: Boolean(next.hostToken),
          source: next.source,
          runtimeFile: next.runtimeFile,
        });
      } catch {}
    }
  }

  function resolveTarget({ endpointOverride = null, forceReload = false } = {}) {
    const overrideEp = typeof endpointOverride === 'string' && endpointOverride.trim()
      ? endpointOverride.trim()
      : null;
    const envEp = typeof env?.KIKI_DIVE_DEVICE_IPC_ENDPOINT === 'string' && env.KIKI_DIVE_DEVICE_IPC_ENDPOINT.trim()
      ? env.KIKI_DIVE_DEVICE_IPC_ENDPOINT.trim()
      : null;

    const directEp = overrideEp || explicitEndpoint || envEp;
    const disc = readDeviceRuntimeDiscovery({
      runtimeFile: explicitRuntimeFile,
      configDir: explicitConfigDir,
      env,
      homeDir: activeHomeDir,
      forceReload,
    });

    if (directEp) {
      const matchingDiscToken = disc.found && disc.endpoint === directEp ? disc.hostToken : null;
      const resolved = {
        endpoint: directEp,
        hostToken: explicitHostToken || matchingDiscToken || null,
        runtimeInstance: disc.found && disc.endpoint === directEp ? disc.runtimeInstance : '',
        pid: disc.found && disc.endpoint === directEp ? disc.pid : null,
        protocolVersion: disc.found && disc.endpoint === directEp ? disc.protocolVersion : DEVICE_IPC_PROTOCOL_VERSION,
        source: overrideEp ? 'override' : (explicitEndpoint ? 'configured' : 'env'),
        runtimeFile: disc.runtimeFile,
      };
      notifyIfDiscoveryChanged(resolved);
      return resolved;
    }

    if (disc.found) {
      const resolved = {
        endpoint: disc.endpoint,
        hostToken: explicitHostToken || disc.hostToken || null,
        runtimeInstance: disc.runtimeInstance,
        pid: disc.pid,
        protocolVersion: disc.protocolVersion,
        source: 'runtime_file',
        runtimeFile: disc.runtimeFile,
      };
      notifyIfDiscoveryChanged(resolved);
      return resolved;
    }

    lastDiscoveryError = disc.error;
    return null;
  }

  function hasAvailableEndpoint() {
    return resolveTarget() !== null;
  }

  function getHostToken() {
    const target = resolveTarget();
    return target?.hostToken || explicitHostToken || null;
  }

  function getDiscoveryInfo() {
    const resolved = resolveTarget();
    const runtimePath = resolveDeviceRuntimeFilePath({
      runtimeFile: explicitRuntimeFile,
      configDir: explicitConfigDir,
      env,
      homeDir: activeHomeDir,
    });
    if (!resolved) {
      return {
        available: false,
        endpoint: null,
        runtimeInstance: '',
        pid: null,
        protocolVersion: DEVICE_IPC_PROTOCOL_VERSION,
        hasHostToken: Boolean(explicitHostToken),
        source: null,
        runtimeFile: runtimePath,
        error: lastDiscoveryError,
      };
    }
    return {
      available: true,
      endpoint: resolved.endpoint,
      runtimeInstance: resolved.runtimeInstance,
      pid: resolved.pid,
      protocolVersion: resolved.protocolVersion,
      hasHostToken: Boolean(resolved.hostToken),
      source: resolved.source,
      runtimeFile: resolved.runtimeFile,
      error: null,
    };
  }

  function connectAndWrite({
    targetEndpoint,
    framedBytes,
    signal = null,
    connectTimeoutMs = activeTimeoutMs,
    secrets = [],
  }) {
    if (signal?.aborted) {
      return Promise.reject(new DeviceIpcError('cancelled', 'Device IPC request aborted before connect.', { aborted: true }));
    }

    return new Promise((resolve, reject) => {
      let settled = false;
      let sent = false;
      const socket = net.connect(targetEndpoint);
      trackSocket(socket);

      let timer = null;
      const cleanupListeners = () => {
        if (timer) {
          clearTimeout(timer);
          timer = null;
        }
        signal?.removeEventListener?.('abort', onAbort);
        socket.removeListener('connect', onConnect);
        socket.removeListener('error', onError);
        socket.removeListener('close', onClose);
      };

      const fail = (err) => {
        if (settled) return;
        settled = true;
        cleanupListeners();
        try { socket.destroy(); } catch {}
        reject(err);
      };

      const onAbort = () => {
        fail(new DeviceIpcError('cancelled', 'Device IPC request aborted by caller signal.', {
          aborted: true,
          sent,
        }));
      };

      const onError = (err) => {
        const msg = err?.message || String(err);
        fail(new DeviceIpcError(
          sent ? 'delivery_unknown_after_send' : 'transport_before_dispatch',
          `Device IPC socket error (${err?.code || 'IO'}): ${msg}`,
          {
            cause: err,
            transportCode: err?.code || null,
            sent,
            retryable: !sent && RECONNECTABLE_ERR_CODES.has(err?.code),
          },
        ));
      };

      const onClose = () => {
        fail(new DeviceIpcError(
          sent ? 'delivery_unknown_after_send' : 'transport_before_dispatch',
          'Device IPC socket closed before write completed.',
          { sent, retryable: !sent },
        ));
      };

      const onConnect = () => {
        socket.write(framedBytes, (writeErr) => {
          if (settled) return;
          if (writeErr) {
            const msg = writeErr?.message || String(writeErr);
            fail(new DeviceIpcError('transport_before_dispatch', `Device IPC write failed: ${msg}`, {
              cause: writeErr,
              transportCode: writeErr?.code || null,
              sent: false,
              retryable: RECONNECTABLE_ERR_CODES.has(writeErr?.code),
            }));
            return;
          }
          sent = true;
          settled = true;
          cleanupListeners();
          resolve(socket);
        });
      };

      if (connectTimeoutMs > 0) {
        timer = setTimeout(() => {
          fail(new DeviceIpcError('transport_before_dispatch', `Device IPC connect timed out after ${connectTimeoutMs}ms.`, {
            timedOut: true,
            sent: false,
            retryable: true,
          }));
        }, connectTimeoutMs);
        timer.unref?.();
      }

      signal?.addEventListener?.('abort', onAbort, { once: true });
      socket.once('connect', onConnect);
      socket.once('error', onError);
      socket.once('close', onClose);
    });
  }

  async function exchangeOnce({
    target,
    envelope,
    signal = null,
    reqTimeoutMs = activeTimeoutMs,
    secrets = [],
    keepSocketOpenOnSuccess = false,
  }) {
    const opName = typeof envelope?.request?.op === 'string' ? envelope.request.op : '';
    const isMutating = MUTATING_IPC_OPS.has(opName);
    const framed = frameMsgPack(prepareWireEnvelopeForMsgPack(envelope), { maxBytes: maxRequestBytes });
    const startMs = Date.now();
    const socket = await connectAndWrite({
      targetEndpoint: target.endpoint,
      framedBytes: framed,
      signal,
      connectTimeoutMs: reqTimeoutMs,
      secrets,
    });

    const elapsed = Date.now() - startMs;
    const remainingMs = reqTimeoutMs > 0 ? Math.max(1, reqTimeoutMs - elapsed) : 0;

    return new Promise((resolve, reject) => {
      let settled = false;
      const accumulator = createFrameAccumulator({ maxBytes: maxResponseBytes });
      let timer = null;

      const finish = (err, value) => {
        if (settled) return;
        settled = true;
        if (timer) {
          clearTimeout(timer);
          timer = null;
        }
        signal?.removeEventListener?.('abort', onAbort);
        socket.removeListener('data', onData);
        socket.removeListener('error', onError);
        socket.removeListener('end', onEnd);
        socket.removeListener('close', onClose);
        if (err) {
          try { socket.destroy(); } catch {}
          reject(err);
        } else if (keepSocketOpenOnSuccess) {
          resolve({ response: value, socket });
        } else {
          try { socket.destroy(); } catch {}
          resolve(value);
        }
      };

      const onAbort = () => {
        finish(new DeviceIpcError('cancelled', 'Device IPC exchange aborted by caller signal.', {
          aborted: true,
          sent: true,
        }));
      };

      const onData = (chunk) => {
        let frames;
        try {
          frames = accumulator.push(chunk);
        } catch (frameErr) {
          if (isMutating) {
            finish(new DeviceIpcError(
              'delivery_unknown_after_send',
              `Device IPC response frame was corrupt after write dispatch (${frameErr?.message || frameErr}).`,
              { cause: frameErr, sent: true, retryable: false, truncated: true },
            ));
            return;
          }
          finish(frameErr);
          return;
        }
        if (frames.length === 0) return;
        try {
          const decoded = decodeMsgPack(frames[0]);
          finish(null, decoded);
        } catch (decodeErr) {
          if (isMutating) {
            finish(new DeviceIpcError(
              'delivery_unknown_after_send',
              `Device IPC response decode failed after write dispatch (${decodeErr?.message || decodeErr}).`,
              { cause: decodeErr, sent: true, retryable: false, truncated: true },
            ));
            return;
          }
          finish(decodeErr);
        }
      };

      const onError = (err) => {
        const msg = err?.message || String(err);
        const code = isMutating ? 'delivery_unknown_after_send' : 'transport_before_dispatch';
        finish(new DeviceIpcError(code, `Device IPC read error (${err?.code || 'IO'}): ${msg}`, {
          cause: err,
          transportCode: err?.code || null,
          sent: true,
          retryable: !isMutating && RECONNECTABLE_ERR_CODES.has(err?.code),
        }));
      };

      const onEnd = () => {
        let truncErr = null;
        try {
          accumulator.assertCleanEof();
        } catch (e) {
          truncErr = e;
        }
        if (isMutating) {
          const detail = truncErr
            ? `Device IPC response was truncated after write dispatch (${truncErr.message}).`
            : 'Device IPC peer closed connection before sending a response after write dispatch.';
          finish(new DeviceIpcError('delivery_unknown_after_send', detail, {
            ...(truncErr ? { cause: truncErr, truncated: true } : {}),
            sent: true,
            retryable: false,
          }));
          return;
        }
        if (truncErr) {
          finish(truncErr);
          return;
        }
        finish(new DeviceIpcError('transport_before_dispatch', 'Device IPC peer closed connection before sending a response.', {
          sent: true,
          retryable: true,
        }));
      };

      const onClose = () => {
        if (!settled) onEnd();
      };

      if (remainingMs > 0) {
        timer = setTimeout(() => {
          const code = isMutating ? 'delivery_unknown_after_send' : 'transport_before_dispatch';
          finish(new DeviceIpcError(code, `Device IPC request "${opName || 'unknown'}" timed out after ${reqTimeoutMs}ms.`, {
            timedOut: true,
            sent: true,
            retryable: false,
          }));
        }, remainingMs);
        timer.unref?.();
      }

      if (signal?.aborted) {
        onAbort();
        return;
      }
      signal?.addEventListener?.('abort', onAbort, { once: true });
      socket.on('data', onData);
      socket.once('error', onError);
      socket.once('end', onEnd);
      socket.once('close', onClose);
    });
  }

  async function exchange(envelope, {
    signal = null,
    endpoint: endpointOverride = null,
    timeoutMs: explicitReqTimeoutMs = undefined,
    includeHostToken = false,
    secrets = [],
  } = {}) {
    if (!envelope || typeof envelope !== 'object') {
      throw new DeviceIpcError('invalid_request', 'Device IPC envelope must be an object.');
    }
    const reqTimeoutMs = explicitReqTimeoutMs !== undefined && Number.isFinite(Number(explicitReqTimeoutMs)) && Number(explicitReqTimeoutMs) >= 0
      ? Number(explicitReqTimeoutMs)
      : (envelope?.request?.op === 'act'
          ? computeActBudgetTimeoutMs(envelope?.request?.envelope?.steps, activeTimeoutMs)
          : activeTimeoutMs);
    // A lease belongs to the endpoint that issued it, even after discovery rotates.
    if (endpointOverride && envelope.request?.op === 'release_lease') {
      return exchangeOnce({ target: { endpoint: endpointOverride }, envelope, signal, reqTimeoutMs });
    }
    const target = resolveTarget({ endpointOverride });
    if (!target) {
      throw new DeviceIpcError(
        'transport_before_dispatch',
        `Device IPC runtime endpoint is not available (checked ${resolveDeviceRuntimeFilePath({ runtimeFile: explicitRuntimeFile, configDir: explicitConfigDir, env, homeDir: activeHomeDir })}).`,
        { unavailable: true, retryable: true },
      );
    }

    const pinnedInstance = (typeof envelope.runtime_instance === 'string' && envelope.runtime_instance.trim())
      ? envelope.runtime_instance.trim()
      : null;
    if (pinnedInstance && target.runtimeInstance && target.runtimeInstance !== pinnedInstance) {
      throw new DeviceIpcError(
        'runtime_instance_mismatch',
        `Device runtime instance changed (expected ${pinnedInstance}, found ${target.runtimeInstance}); refusing to dispatch pinned request into new instance.`,
        {
          expectedRuntimeInstance: pinnedInstance,
          actualRuntimeInstance: target.runtimeInstance,
          retryable: false,
        },
      );
    }

    const wantsToken = Boolean(includeHostToken || (typeof envelope.host_token === 'string' && envelope.host_token));
    const buildEnvelopeForTarget = (t) => {
      if (!wantsToken) return envelope;
      const freshTok = t.hostToken || envelope.host_token || null;
      if (!freshTok || freshTok === envelope.host_token) return envelope;
      return { ...envelope, host_token: freshTok };
    };

    const opName = typeof envelope?.request?.op === 'string' ? envelope.request.op : '';
    const isPreemptBegin = opName === 'human_preempt_begin';
    const isGestureEnd = opName === 'human_gesture_end';
    const gestureKey = (isPreemptBegin || isGestureEnd)
      ? makeGestureSocketKey(envelope.request?.target, envelope.request?.session_id)
      : '';

    const finalizeExchangeResult = (raw) => {
      if (isPreemptBegin) {
        const resp = raw?.response;
        const sock = raw?.socket;
        if (resp && typeof resp === 'object' && resp.type === 'control_transition' && gestureKey && sock) {
          retainGestureSocket(gestureKey, sock);
        } else if (sock) {
          try { sock.destroy(); } catch {}
        }
        return resp;
      }
      if (isGestureEnd && gestureKey && raw && typeof raw === 'object' && raw.type !== 'error') {
        closeGestureControl({
          target: envelope.request?.target,
          sessionId: envelope.request?.session_id,
        });
      }
      return raw;
    };

    try {
      return finalizeExchangeResult(await exchangeOnce({
        target,
        envelope: buildEnvelopeForTarget(target),
        signal,
        reqTimeoutMs,
        secrets,
        keepSocketOpenOnSuccess: isPreemptBegin,
      }));
    } catch (err) {
      if (err?.aborted || signal?.aborted || !err?.retryable) {
        throw err;
      }
      // Daemon may have restarted and updated device-ipc.runtime.json with a new pipe/token.
      const reloaded = resolveTarget({ endpointOverride, forceReload: true });
      if (!reloaded) throw err;
      if (pinnedInstance && reloaded.runtimeInstance && reloaded.runtimeInstance !== pinnedInstance) {
        throw new DeviceIpcError(
          'runtime_instance_mismatch',
          `Device runtime restarted (expected ${pinnedInstance}, found ${reloaded.runtimeInstance}); refusing to replay pinned request with a new token.`,
          {
            expectedRuntimeInstance: pinnedInstance,
            actualRuntimeInstance: reloaded.runtimeInstance,
            retryable: false,
          },
        );
      }
      const changedTarget = reloaded.endpoint !== target.endpoint
        || reloaded.runtimeInstance !== target.runtimeInstance
        || reloaded.hostToken !== target.hostToken;
      if (!changedTarget) throw err;
      return finalizeExchangeResult(await exchangeOnce({
        target: reloaded,
        envelope: buildEnvelopeForTarget(reloaded),
        signal,
        reqTimeoutMs,
        secrets,
        keepSocketOpenOnSuccess: isPreemptBegin,
      }));
    }
  }

  async function issueCredentialRef(
    {
      secret,
      purpose = null,
      ttlMs = DEFAULT_CREDENTIAL_TTL_MS,
      target = '',
      op = '',
      signal: argSignal = null,
    } = {},
    opts = {},
  ) {
    const signal = opts?.signal ?? argSignal ?? null;
    const rawSecret = typeof secret === 'string' ? secret : '';
    if (!rawSecret) {
      throw new DeviceIpcError('invalid_request', 'issueCredentialRef requires a non-empty secret string.');
    }
    const resolvedPurpose = inferCredentialPurpose(target, op, purpose);
    const hasTtl = ttlMs !== null && ttlMs !== undefined && Number.isFinite(Number(ttlMs));
    const resolvedTtl = hasTtl ? Math.round(Number(ttlMs)) : DEFAULT_CREDENTIAL_TTL_MS;
    const discovered = resolveTarget({ endpointOverride: opts?.endpoint || null });
    const hostTok = discovered?.hostToken || explicitHostToken || null;
    const envelope = {
      protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
      request: {
        op: 'issue_credential_ref',
        secret: rawSecret,
        purpose: resolvedPurpose,
        ...(resolvedTtl > 0 ? { ttl_ms: resolvedTtl } : {}),
      },
      ...(hostTok ? { host_token: hostTok } : {}),
    };

    try {
      const raw = await exchange(envelope, {
        signal,
        endpoint: opts?.endpoint || null,
        includeHostToken: Boolean(hostTok),
        secrets: [rawSecret],
      });
      if (!raw || typeof raw !== 'object') {
        throw new DeviceIpcError('invalid_response', 'issue_credential_ref returned non-object response.');
      }
      if (raw.type === 'error') {
        throw parseDeviceIpcError(raw.payload);
      }
      if (raw.type !== 'credential_ref' || !raw.payload || typeof raw.payload !== 'object') {
        throw new DeviceIpcError(
          'unexpected_response_type',
          `Expected "credential_ref" response, received "${String(raw.type)}".`,
        );
      }
      const credRef = typeof raw.payload.credential_ref === 'string' ? raw.payload.credential_ref.trim() : '';
      if (!credRef) {
        throw new DeviceIpcError('invalid_credential_ref', 'Server returned empty credential_ref.');
      }
      return {
        credential_ref: credRef,
        expires_at_ms: Number.isFinite(Number(raw.payload.expires_at_ms)) ? Number(raw.payload.expires_at_ms) : null,
      };
    } catch (err) {
      throw err;
    }
  }

  /**
   * Open a long-lived streaming IPC connection (`watch` or `subscribe_screen`) and yield
   * each decoded `DeviceIpcResponse` frame in order until EOF, error, close(), or AbortSignal.
   */
  function openMessageStream({
    request,
    expectedType,
    signal = null,
    endpointOverride = null,
    includeHostToken = false,
    hostToken: streamHostToken = null,
    runtimeInstance: streamRuntimeInstance = null,
    maxQueuedFrames = DEFAULT_STREAM_MAX_QUEUED_FRAMES,
    maxQueuedBytes = DEFAULT_STREAM_MAX_QUEUED_BYTES,
  }) {
    let socket = null;
    let closed = false;
    let streamError = null;
    let started = false;
    let socketPaused = false;
    let queuedBytes = 0;
    const queue = [];
    const waiters = [];
    const frameCap = Number.isFinite(Number(maxQueuedFrames)) && Number(maxQueuedFrames) > 0
      ? Math.max(1, Math.trunc(Number(maxQueuedFrames)))
      : DEFAULT_STREAM_MAX_QUEUED_FRAMES;
    const byteCap = Number.isFinite(Number(maxQueuedBytes)) && Number(maxQueuedBytes) > 0
      ? Math.max(1, Math.trunc(Number(maxQueuedBytes)))
      : DEFAULT_STREAM_MAX_QUEUED_BYTES;

    const shiftQueue = () => {
      const entry = queue.shift();
      queuedBytes = Math.max(0, queuedBytes - (entry?.byteLength || 0));
      return entry?.payload;
    };

    const maybePauseSocket = () => {
      if (closed || !socket || socketPaused || waiters.length > 0) return;
      if (queue.length >= frameCap || queuedBytes >= byteCap) {
        socketPaused = true;
        try { socket.pause(); } catch {}
      }
    };

    const maybeResumeSocket = () => {
      if (closed || !socket || !socketPaused) return;
      if (waiters.length > 0 || (queue.length < frameCap && queuedBytes < byteCap)) {
        socketPaused = false;
        try { socket.resume(); } catch {}
      }
    };

    const wakeAll = () => {
      while (waiters.length > 0) {
        const w = waiters.shift();
        if (queue.length > 0) {
          w.resolve({ value: shiftQueue(), done: false });
        } else if (streamError) {
          const err = streamError;
          streamError = null;
          w.reject(err);
        } else if (closed) {
          w.resolve({ value: undefined, done: true });
        } else {
          waiters.unshift(w);
          break;
        }
      }
      if (waiters.length > 0) {
        maybeResumeSocket();
      } else {
        maybePauseSocket();
      }
    };

    const failStream = (err) => {
      if (closed) return;
      closed = true;
      streamError = err;
      cleanup();
      wakeAll();
    };

    const endStream = () => {
      if (closed) return;
      closed = true;
      cleanup();
      wakeAll();
    };

    const onAbort = () => {
      endStream();
    };

    const cleanup = () => {
      signal?.removeEventListener?.('abort', onAbort);
      if (socket) {
        const s = socket;
        socket = null;
        try { s.destroy(); } catch {}
      }
    };

    const start = async () => {
      if (started) return;
      started = true;
      if (signal?.aborted) {
        endStream();
        return;
      }
      const target = resolveTarget({ endpointOverride });
      if (!target) {
        failStream(new DeviceIpcError(
          'transport_before_dispatch',
          `Device IPC runtime endpoint is not available for streaming op "${request.op}".`,
          { unavailable: true },
        ));
        return;
      }

      const pinnedInstance = (typeof streamRuntimeInstance === 'string' && streamRuntimeInstance.trim())
        ? streamRuntimeInstance.trim()
        : null;
      if (pinnedInstance && target.runtimeInstance && target.runtimeInstance !== pinnedInstance) {
        failStream(new DeviceIpcError(
          'runtime_instance_mismatch',
          `Device runtime instance changed (expected ${pinnedInstance}, found ${target.runtimeInstance}); refusing to open pinned stream on new instance.`,
          { expectedRuntimeInstance: pinnedInstance, actualRuntimeInstance: target.runtimeInstance },
        ));
        return;
      }

      const resolvedToken = includeHostToken
        ? (target.hostToken || streamHostToken || explicitHostToken || null)
        : null;
      const envelope = {
        protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
        request,
        ...(resolvedToken ? { host_token: resolvedToken } : {}),
        ...(pinnedInstance ? { runtime_instance: pinnedInstance } : {}),
      };
      const framed = frameMsgPack(prepareWireEnvelopeForMsgPack(envelope), { maxBytes: maxRequestBytes });

      let connectedSocket;
      try {
        connectedSocket = await connectAndWrite({
          targetEndpoint: target.endpoint,
          framedBytes: framed,
          signal,
          connectTimeoutMs: activeTimeoutMs,
        });
      } catch (err) {
        if (err?.aborted || signal?.aborted) {
          endStream();
          return;
        }
        if (err?.retryable) {
          const reloaded = resolveTarget({ endpointOverride });
          if (pinnedInstance && reloaded?.runtimeInstance && reloaded.runtimeInstance !== pinnedInstance) {
            failStream(new DeviceIpcError(
              'runtime_instance_mismatch',
              `Device runtime restarted (expected ${pinnedInstance}, found ${reloaded.runtimeInstance}); refusing to rebind pinned stream.`,
              { expectedRuntimeInstance: pinnedInstance, actualRuntimeInstance: reloaded.runtimeInstance },
            ));
            return;
          }
          const changed = Boolean(
            reloaded
            && (reloaded.endpoint !== target.endpoint
              || reloaded.runtimeInstance !== target.runtimeInstance
              || reloaded.hostToken !== target.hostToken),
          );
          if (changed) {
            const retryToken = includeHostToken
              ? (reloaded.hostToken || streamHostToken || explicitHostToken || null)
              : null;
            const retryEnvelope = {
              protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
              request,
              ...(retryToken ? { host_token: retryToken } : {}),
              ...(pinnedInstance ? { runtime_instance: pinnedInstance } : {}),
            };
            try {
              connectedSocket = await connectAndWrite({
                targetEndpoint: reloaded.endpoint,
                framedBytes: frameMsgPack(prepareWireEnvelopeForMsgPack(retryEnvelope), { maxBytes: maxRequestBytes }),
                signal,
                connectTimeoutMs: activeTimeoutMs,
              });
            } catch (retryErr) {
              if (retryErr?.aborted || signal?.aborted) endStream();
              else failStream(retryErr);
              return;
            }
          } else {
            failStream(err);
            return;
          }
        } else {
          failStream(err);
          return;
        }
      }

      if (closed || signal?.aborted) {
        try { connectedSocket.destroy(); } catch {}
        endStream();
        return;
      }

      socket = connectedSocket;
      signal?.addEventListener?.('abort', onAbort, { once: true });
      const accumulator = createFrameAccumulator({ maxBytes: maxResponseBytes });

      socket.on('data', (chunk) => {
        if (closed) return;
        let frames;
        try {
          frames = accumulator.push(chunk);
        } catch (frameErr) {
          failStream(frameErr);
          return;
        }
        for (const rawFrame of frames) {
          let decoded;
          try {
            decoded = decodeMsgPack(rawFrame);
          } catch (decodeErr) {
            failStream(decodeErr);
            return;
          }
          if (!decoded || typeof decoded !== 'object') {
            failStream(new DeviceIpcError('invalid_response', 'Device IPC stream received non-object frame.'));
            return;
          }
          if (decoded.type === 'error') {
            failStream(parseDeviceIpcError(decoded.payload));
            return;
          }
          if (expectedType && decoded.type !== expectedType) {
            failStream(new DeviceIpcError(
              'unexpected_response_type',
              `Expected stream frame type "${expectedType}", received "${String(decoded.type)}".`,
            ));
            return;
          }
          const frameBytes = rawFrame?.byteLength || 0;
          queue.push({ payload: decoded.payload, byteLength: frameBytes });
          queuedBytes += frameBytes;
        }
        wakeAll();
        maybePauseSocket();
      });

      socket.once('error', (err) => {
        if (closed || signal?.aborted) {
          endStream();
          return;
        }
        const msg = err?.message || String(err);
        failStream(new DeviceIpcError('transport_stream_error', `Device IPC stream error: ${msg}`, {
          cause: err,
          transportCode: err?.code || null,
        }));
      });

      socket.once('end', () => {
        if (closed || signal?.aborted) {
          endStream();
          return;
        }
        try {
          accumulator.assertCleanEof();
        } catch (truncErr) {
          failStream(truncErr);
          return;
        }
        endStream();
      });

      socket.once('close', () => {
        if (!closed) endStream();
      });
    };

    const streamObj = {
      close() {
        endStream();
      },
      getBufferedStats() {
        return { frames: queue.length, bytes: queuedBytes, paused: socketPaused };
      },
      async next() {
        if (!started) {
          await start();
        }
        if (queue.length > 0) {
          const val = shiftQueue();
          maybeResumeSocket();
          return { value: val, done: false };
        }
        if (streamError) {
          const err = streamError;
          streamError = null;
          throw err;
        }
        if (closed) {
          return { value: undefined, done: true };
        }
        maybeResumeSocket();
        return new Promise((resolve, reject) => {
          waiters.push({ resolve, reject });
        });
      },
      async return() {
        endStream();
        return { value: undefined, done: true };
      },
      async throw(err) {
        endStream();
        throw err;
      },
      [Symbol.asyncIterator]() {
        return this;
      },
    };

    // Kick off connection immediately so callers don't pay extra startup latency.
    void start();
    return streamObj;
  }

  function watch({ afterRev = 0, scope = 'default', signal = null } = {}, opts = {}) {
    const scopeObj = typeof scope === 'string'
      ? { scope: scope.trim() || 'default' }
      : { scope: scope?.scope || 'default' };
    return openMessageStream({
      request: {
        op: 'watch',
        after_rev: toWireU64(afterRev),
        scope: scopeObj,
      },
      expectedType: 'watch_event',
      signal: opts?.signal ?? signal,
      endpointOverride: opts?.endpoint || null,
      includeHostToken: false,
      runtimeInstance: typeof opts?.runtimeInstance === 'string' && opts.runtimeInstance.trim() ? opts.runtimeInstance.trim() : null,
    });
  }

  function subscribeScreen({ binding, offer = {}, sessionId = null, signal = null } = {}, opts = {}) {
    if (!binding || typeof binding !== 'object') {
      throw new DeviceIpcError('invalid_request', 'subscribeScreen requires a valid Binding object.');
    }
    const cleanSessionId = typeof sessionId === 'string' && sessionId.trim() ? sessionId.trim() : null;
    const includeHostToken = opts?.includeHostToken !== undefined
      ? Boolean(opts.includeHostToken)
      : Boolean(cleanSessionId);
    const runtimeInstance = (typeof opts?.runtimeInstance === 'string' && opts.runtimeInstance.trim())
      ? opts.runtimeInstance.trim()
      : (typeof binding.runtime_instance === 'string' && binding.runtime_instance.trim() ? binding.runtime_instance.trim() : null);
    return openMessageStream({
      request: {
        op: 'subscribe_screen',
        binding,
        offer: offer && typeof offer === 'object' ? offer : {},
        ...(cleanSessionId ? { session_id: cleanSessionId } : {}),
      },
      expectedType: 'screen_frame',
      signal: opts?.signal ?? signal,
      endpointOverride: opts?.endpoint || null,
      includeHostToken,
      hostToken: typeof opts?.hostToken === 'string' && opts.hostToken.trim() ? opts.hostToken.trim() : null,
      runtimeInstance,
      ...(opts?.maxQueuedFrames !== undefined ? { maxQueuedFrames: opts.maxQueuedFrames } : {}),
      ...(opts?.maxQueuedBytes !== undefined ? { maxQueuedBytes: opts.maxQueuedBytes } : {}),
    });
  }

  function configure({
    endpoint: nextEndpoint,
    runtimeFile: nextRuntimeFile,
    configDir: nextConfigDir,
    hostToken: nextHostToken,
    timeoutMs: nextTimeoutMs,
    homeDir: nextHomeDir,
    onRuntimeChange: nextOnRuntimeChange,
  } = {}) {
    const bindingChanged = (nextEndpoint !== undefined && nextEndpoint !== explicitEndpoint)
      || (nextRuntimeFile !== undefined && nextRuntimeFile !== explicitRuntimeFile)
      || (nextConfigDir !== undefined && nextConfigDir !== explicitConfigDir)
      || (nextHostToken !== undefined && nextHostToken !== explicitHostToken)
      || (nextHomeDir !== undefined && nextHomeDir !== activeHomeDir);
    const closing = bindingChanged ? dispose() : null;
    if (nextEndpoint !== undefined) {
      explicitEndpoint = typeof nextEndpoint === 'string' && nextEndpoint.trim() ? nextEndpoint.trim() : null;
    }
    if (nextRuntimeFile !== undefined) {
      explicitRuntimeFile = typeof nextRuntimeFile === 'string' && nextRuntimeFile.trim() ? nextRuntimeFile.trim() : null;
    }
    if (nextConfigDir !== undefined) {
      explicitConfigDir = typeof nextConfigDir === 'string' && nextConfigDir.trim() ? nextConfigDir.trim() : null;
    }
    if (nextHostToken !== undefined) {
      explicitHostToken = typeof nextHostToken === 'string' && nextHostToken.trim() ? nextHostToken.trim() : null;
    }
    if (nextTimeoutMs !== undefined && Number.isFinite(Number(nextTimeoutMs)) && Number(nextTimeoutMs) >= 0) {
      activeTimeoutMs = Number(nextTimeoutMs);
    }
    if (nextHomeDir !== undefined) {
      activeHomeDir = nextHomeDir;
    }
    if (nextOnRuntimeChange !== undefined) {
      runtimeChangeListener = typeof nextOnRuntimeChange === 'function' ? nextOnRuntimeChange : null;
    }
    if (bindingChanged) {
      lastDiscovery = null;
      lastDiscoveryError = null;
    }
    return closing;
  }

  function dispose() {
    activeGestureSockets.clear();
    const closing = Array.from(activeSockets, (socket) => new Promise((resolve) => {
      socket.once('close', resolve);
      socket.destroy();
    }));
    return Promise.all(closing);
  }

  return {
    isNativeTransport: true,
    resolveTarget,
    hasAvailableEndpoint,
    getHostToken,
    getDiscoveryInfo,
    rememberSecret: () => {},
    redactDiagnostic: (text) => redactIpcDiagnostic(text),
    redactPayload: (val) => val,
    exchange,
    issueCredentialRef,
    watch,
    subscribeScreen,
    closeGestureControl,
    hasGestureControl,
    configure,
    dispose,
  };
}
