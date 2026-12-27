/**
 * Zero-dependency Node.js stdlib ESM Native Named Pipe / Unix Socket IPC Transport
 * for the Rust `cua-devices` `DeviceIpcServer` sub-endpoint.
 *
 * Wire protocol (verified 1:1 against `src/daemon/ipc.rs:1030-1155` & `crates/cua-devices/src/ipc.rs`):
 *   - OS local transport: Windows `\\.\pipe\...` or Unix `.sock` via `node:net` (`net.connect`)
 *   - Framing: `u32 BE` byte-length prefix + `rmp_serde::to_vec_named` MessagePack Named Map
 *   - Bounds: `MAX_REQUEST_BYTES = 1 MiB`, `MAX_RESPONSE_BYTES = 64 MiB`
 *   - Discovery: `KIKI_DIVE_DEVICE_IPC_ENDPOINT` -> `KIKI_DIVE_DEVICE_RUNTIME_FILE`
 *     -> `<configDir>/run/device-ipc.runtime.json` (default `~/.kikidive/run/device-ipc.runtime.json`)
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
} from './device-runtime-adapter.mjs';

export const MAX_REQUEST_BYTES = 1024 * 1024; // 1 MiB (`src/daemon/ipc.rs:1030`)
export const MAX_RESPONSE_BYTES = 64 * 1024 * 1024; // 64 MiB (`src/daemon/ipc.rs:1031`)
export const DEFAULT_DEVICE_IPC_TIMEOUT_MS = 15_000; // 15s (`crates/cua-devices/src/ipc.rs:31`)
export const DEFAULT_CREDENTIAL_TTL_MS = 120_000;

const MAX_MSGPACK_DEPTH = 128;
const MAX_SAFE_BIGINT = BigInt(Number.MAX_SAFE_INTEGER);
const MIN_SAFE_BIGINT = BigInt(Number.MIN_SAFE_INTEGER);
const MAX_UINT64 = 0xffffffffffffffffn;
const MIN_INT64 = -0x8000000000000000n;

const TEXT_ENCODER = new TextEncoder();
const TEXT_DECODER = new TextDecoder('utf-8', { fatal: true });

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
  'act',
  'takeover',
  'release_takeover',
  'set_control_policy',
  'emergency_stop',
  'clear_emergency_stop',
  'window_action',
]);

const SECRET_KV_RE = /(["']?(?:secret|host_token|hostToken|password|vncPassword|pairingCode|pairCode|ticket|rfbTicket|apiKey|busToken)["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s,;\}\]]+)/gi;

const DIAGNOSTIC_TEXT_KEYS = new Set([
  'message',
  'error_message',
  'errorMessage',
  'reason',
  'cause',
  'detail',
  'details',
  'stderr',
  'stdout',
  'description',
  'diagnostic',
  'diagnostics',
]);

/**
 * Redact known secret values (any non-empty string, including short 1-2 char secrets)
 * and secret-looking key/value pairs from diagnostics.
 */
export function redactIpcDiagnostic(rawMessage, sensitiveValues = []) {
  let out = typeof rawMessage === 'string' ? rawMessage : String(rawMessage ?? '');
  if (!out) return '';
  if (Array.isArray(sensitiveValues) && sensitiveValues.length > 0) {
    const ordered = Array.from(
      new Set(sensitiveValues.filter((v) => typeof v === 'string' && v.length > 0)),
    ).sort((a, b) => b.length - a.length);
    for (const val of ordered) {
      out = out.split(val).join('[REDACTED]');
    }
  }
  out = out.replace(SECRET_KV_RE, '$1[REDACTED]');
  return out;
}

/**
 * Recursively redact diagnostic string fields in structured IPC payloads/receipts
 * based on DTO field semantics (`ConnectionState.reason`, `CapabilityState.blocked_by`,
 * `LifecycleReceipt.error_message`, `ActionReceipt.error_message`, `DeviceError.*`, etc.)
 * without mutating execution identifiers (`key`/`target_key`/`id`/`name`/`codec`),
 * structured codes, or binary buffers (`Uint8Array` / `ArrayBuffer`).
 */
export function redactDiagnosticPayload(value, sensitiveValues = [], depth = 0, inDiagnosticField = false) {
  if (depth > 16 || value === null || value === undefined) return value;
  if (typeof value === 'string') {
    return inDiagnosticField ? redactIpcDiagnostic(value, sensitiveValues) : value;
  }
  if (typeof value !== 'object') return value;
  if (value instanceof Uint8Array || ArrayBuffer.isView(value) || value instanceof ArrayBuffer) return value;
  if (Array.isArray(value)) {
    return value.map((item) => redactDiagnosticPayload(item, sensitiveValues, depth + 1, inDiagnosticField));
  }
  const out = {};
  for (const [k, v] of Object.entries(value)) {
    if (k === 'code' || k === 'error_code' || k === 'status' || k === 'op' || k === 'delivery_status' || k === 'outcome') {
      out[k] = v;
      continue;
    }
    const isDiagField = inDiagnosticField || DIAGNOSTIC_TEXT_KEYS.has(k) || k === 'blocked_by';
    out[k] = redactDiagnosticPayload(v, sensitiveValues, depth + 1, isDiagField);
  }
  return out;
}

// ── Pure ESM MessagePack Codec (rmp_serde::to_vec_named compatible) ──────────

class MsgPackWriter {
  constructor(initialCapacity = 512) {
    this.buf = new Uint8Array(initialCapacity);
    this.view = new DataView(this.buf.buffer);
    this.offset = 0;
  }

  ensure(extra) {
    const needed = this.offset + extra;
    if (needed <= this.buf.byteLength) return;
    let nextCap = this.buf.byteLength;
    while (nextCap < needed) {
      nextCap = Math.min(nextCap * 2, Math.max(needed, nextCap + 4 * 1024 * 1024));
    }
    const next = new Uint8Array(nextCap);
    next.set(this.buf.subarray(0, this.offset), 0);
    this.buf = next;
    this.view = new DataView(this.buf.buffer);
  }

  writeU8(v) {
    this.ensure(1);
    this.buf[this.offset++] = v & 0xff;
  }

  writeU16(v) {
    this.ensure(2);
    this.view.setUint16(this.offset, v, false);
    this.offset += 2;
  }

  writeU32(v) {
    this.ensure(4);
    this.view.setUint32(this.offset, v, false);
    this.offset += 4;
  }

  writeU64(v) {
    this.ensure(8);
    this.view.setBigUint64(this.offset, v, false);
    this.offset += 8;
  }

  writeI8(v) {
    this.ensure(1);
    this.view.setInt8(this.offset, v);
    this.offset += 1;
  }

  writeI16(v) {
    this.ensure(2);
    this.view.setInt16(this.offset, v, false);
    this.offset += 2;
  }

  writeI32(v) {
    this.ensure(4);
    this.view.setInt32(this.offset, v, false);
    this.offset += 4;
  }

  writeI64(v) {
    this.ensure(8);
    this.view.setBigInt64(this.offset, v, false);
    this.offset += 8;
  }

  writeF64(v) {
    this.ensure(8);
    this.view.setFloat64(this.offset, v, false);
    this.offset += 8;
  }

  writeBytes(bytes) {
    this.ensure(bytes.byteLength);
    this.buf.set(bytes, this.offset);
    this.offset += bytes.byteLength;
  }

  writeString(str) {
    const encoded = TEXT_ENCODER.encode(str);
    const len = encoded.byteLength;
    if (len <= 0x1f) {
      this.writeU8(0xa0 | len);
    } else if (len <= 0xff) {
      this.writeU8(0xd9);
      this.writeU8(len);
    } else if (len <= 0xffff) {
      this.writeU8(0xda);
      this.writeU16(len);
    } else if (len <= 0xffffffff) {
      this.writeU8(0xdb);
      this.writeU32(len);
    } else {
      throw new DeviceIpcError('invalid_msgpack_encode', `String exceeds u32 length: ${len}`);
    }
    this.writeBytes(encoded);
  }

  writeBinary(bytes) {
    const len = bytes.byteLength;
    if (len <= 0xff) {
      this.writeU8(0xc4);
      this.writeU8(len);
    } else if (len <= 0xffff) {
      this.writeU8(0xc5);
      this.writeU16(len);
    } else if (len <= 0xffffffff) {
      this.writeU8(0xc6);
      this.writeU32(len);
    } else {
      throw new DeviceIpcError('invalid_msgpack_encode', `Binary exceeds u32 length: ${len}`);
    }
    this.writeBytes(bytes);
  }

  writeIntNumber(v) {
    if (v >= 0) {
      if (v <= 0x7f) {
        this.writeU8(v);
      } else if (v <= 0xff) {
        this.writeU8(0xcc);
        this.writeU8(v);
      } else if (v <= 0xffff) {
        this.writeU8(0xcd);
        this.writeU16(v);
      } else if (v <= 0xffffffff) {
        this.writeU8(0xce);
        this.writeU32(v);
      } else {
        this.writeU8(0xcf);
        this.writeU64(BigInt(v));
      }
      return;
    }
    if (v >= -32) {
      this.writeU8(v & 0xff);
    } else if (v >= -128) {
      this.writeU8(0xd0);
      this.writeI8(v);
    } else if (v >= -32768) {
      this.writeU8(0xd1);
      this.writeI16(v);
    } else if (v >= -2147483648) {
      this.writeU8(0xd2);
      this.writeI32(v);
    } else {
      this.writeU8(0xd3);
      this.writeI64(BigInt(v));
    }
  }

  writeBigInt(v) {
    if (v >= 0n) {
      if (v > MAX_UINT64) {
        throw new RangeError(`MessagePack uint64 overflow: ${v}`);
      }
      if (v <= 0x7fn) {
        this.writeU8(Number(v));
      } else if (v <= 0xffn) {
        this.writeU8(0xcc);
        this.writeU8(Number(v));
      } else if (v <= 0xffffn) {
        this.writeU8(0xcd);
        this.writeU16(Number(v));
      } else if (v <= 0xffffffffn) {
        this.writeU8(0xce);
        this.writeU32(Number(v));
      } else {
        this.writeU8(0xcf);
        this.writeU64(v);
      }
      return;
    }
    if (v < MIN_INT64) {
      throw new RangeError(`MessagePack int64 underflow: ${v}`);
    }
    if (v >= -32n) {
      this.writeU8(Number(v) & 0xff);
    } else if (v >= -128n) {
      this.writeU8(0xd0);
      this.writeI8(Number(v));
    } else if (v >= -32768n) {
      this.writeU8(0xd1);
      this.writeI16(Number(v));
    } else if (v >= -2147483648n) {
      this.writeU8(0xd2);
      this.writeI32(Number(v));
    } else {
      this.writeU8(0xd3);
      this.writeI64(v);
    }
  }

  writeValue(value, depth = 0) {
    if (depth > MAX_MSGPACK_DEPTH) {
      throw new DeviceIpcError('invalid_msgpack_encode', `MessagePack nesting depth exceeded ${MAX_MSGPACK_DEPTH}`);
    }
    if (value === null || value === undefined) {
      this.writeU8(0xc0);
      return;
    }
    const t = typeof value;
    if (t === 'boolean') {
      this.writeU8(value ? 0xc3 : 0xc2);
      return;
    }
    if (t === 'number') {
      if (Number.isInteger(value) && Number.isSafeInteger(value) && !Object.is(value, -0)) {
        this.writeIntNumber(value);
      } else {
        this.writeU8(0xcb);
        this.writeF64(value);
      }
      return;
    }
    if (t === 'bigint') {
      this.writeBigInt(value);
      return;
    }
    if (t === 'string') {
      this.writeString(value);
      return;
    }
    if (value instanceof Uint8Array) {
      this.writeBinary(value);
      return;
    }
    if (value instanceof ArrayBuffer) {
      this.writeBinary(new Uint8Array(value));
      return;
    }
    if (ArrayBuffer.isView(value)) {
      this.writeBinary(new Uint8Array(value.buffer, value.byteOffset, value.byteLength));
      return;
    }
    if (Array.isArray(value)) {
      const len = value.length;
      if (len <= 0x0f) {
        this.writeU8(0x90 | len);
      } else if (len <= 0xffff) {
        this.writeU8(0xdc);
        this.writeU16(len);
      } else if (len <= 0xffffffff) {
        this.writeU8(0xdd);
        this.writeU32(len);
      } else {
        throw new DeviceIpcError('invalid_msgpack_encode', `Array exceeds u32 length: ${len}`);
      }
      for (let i = 0; i < len; i += 1) {
        this.writeValue(value[i], depth + 1);
      }
      return;
    }
    if (value instanceof Map) {
      const entries = [];
      for (const [k, v] of value.entries()) {
        if (v !== undefined) entries.push([k, v]);
      }
      this.writeMapHeader(entries.length);
      for (const [k, v] of entries) {
        this.writeValue(k, depth + 1);
        this.writeValue(v, depth + 1);
      }
      return;
    }
    if (t === 'object') {
      const keys = Object.keys(value);
      const entries = [];
      for (let i = 0; i < keys.length; i += 1) {
        const k = keys[i];
        const v = value[k];
        if (v !== undefined) entries.push([k, v]);
      }
      this.writeMapHeader(entries.length);
      for (let i = 0; i < entries.length; i += 1) {
        this.writeString(entries[i][0]);
        this.writeValue(entries[i][1], depth + 1);
      }
      return;
    }
    throw new DeviceIpcError('invalid_msgpack_encode', `Unsupported MessagePack value type: ${t}`);
  }

  writeMapHeader(len) {
    if (len <= 0x0f) {
      this.writeU8(0x80 | len);
    } else if (len <= 0xffff) {
      this.writeU8(0xde);
      this.writeU16(len);
    } else if (len <= 0xffffffff) {
      this.writeU8(0xdf);
      this.writeU32(len);
    } else {
      throw new DeviceIpcError('invalid_msgpack_encode', `Map exceeds u32 length: ${len}`);
    }
  }

  finish() {
    return this.buf.subarray(0, this.offset);
  }
}

export function encodeMsgPack(value) {
  const writer = new MsgPackWriter();
  writer.writeValue(value, 0);
  return writer.finish();
}

export function decodeMsgPack(input, { maxDepth = MAX_MSGPACK_DEPTH } = {}) {
  let bytes;
  if (input instanceof Uint8Array) {
    bytes = input;
  } else if (input instanceof ArrayBuffer) {
    bytes = new Uint8Array(input);
  } else if (ArrayBuffer.isView(input)) {
    bytes = new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
  } else {
    throw new DeviceIpcError('invalid_msgpack_frame', 'Expected Uint8Array or ArrayBuffer for MessagePack decode.');
  }
  if (bytes.byteLength === 0) {
    throw new DeviceIpcError('invalid_msgpack_frame', 'Empty MessagePack buffer.');
  }

  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const end = bytes.byteLength;
  let offset = 0;

  function requireBytes(n) {
    if (n < 0 || offset + n > end) {
      throw new DeviceIpcError(
        'invalid_msgpack_frame',
        `Truncated MessagePack payload at offset ${offset}: need ${n} bytes, have ${end - offset}.`,
      );
    }
  }

  function readU8() {
    requireBytes(1);
    return bytes[offset++];
  }

  function readU16() {
    requireBytes(2);
    const v = view.getUint16(offset, false);
    offset += 2;
    return v;
  }

  function readU32() {
    requireBytes(4);
    const v = view.getUint32(offset, false);
    offset += 4;
    return v;
  }

  function readStr(len) {
    requireBytes(len);
    const slice = bytes.subarray(offset, offset + len);
    offset += len;
    try {
      return TEXT_DECODER.decode(slice);
    } catch (err) {
      throw new DeviceIpcError('invalid_msgpack_frame', `Invalid UTF-8 in MessagePack string: ${err?.message || err}`);
    }
  }

  function readBin(len) {
    requireBytes(len);
    // Copy into an independent Uint8Array so retained media frames do not pin receive slabs.
    const out = bytes.slice(offset, offset + len);
    offset += len;
    return out;
  }

  function readArray(count, depth) {
    if (count > end - offset) {
      throw new DeviceIpcError(
        'invalid_msgpack_frame',
        `MessagePack array count ${count} exceeds remaining ${end - offset} bytes.`,
      );
    }
    const arr = new Array(count);
    for (let i = 0; i < count; i += 1) {
      arr[i] = readValue(depth + 1);
    }
    return arr;
  }

  function readMap(count, depth) {
    if (count * 2 > end - offset) {
      throw new DeviceIpcError(
        'invalid_msgpack_frame',
        `MessagePack map count ${count} exceeds remaining ${end - offset} bytes.`,
      );
    }
    const obj = {};
    for (let i = 0; i < count; i += 1) {
      const k = readValue(depth + 1);
      const v = readValue(depth + 1);
      const keyStr = typeof k === 'string' ? k : String(k);
      if (keyStr === '__proto__') {
        Object.defineProperty(obj, '__proto__', { value: v, enumerable: true, writable: true, configurable: true });
      } else {
        obj[keyStr] = v;
      }
    }
    return obj;
  }

  function readExt(len) {
    requireBytes(1 + len);
    const type = view.getInt8(offset);
    offset += 1;
    const data = bytes.slice(offset, offset + len);
    offset += len;
    return { extType: type, data };
  }

  function readValue(depth) {
    if (depth > maxDepth) {
      throw new DeviceIpcError('invalid_msgpack_frame', `MessagePack nesting depth exceeded ${maxDepth}.`);
    }
    const prefix = readU8();

    // Positive fixint (0x00..0x7f)
    if (prefix <= 0x7f) return prefix;
    // Fixmap (0x80..0x8f)
    if (prefix <= 0x8f) return readMap(prefix & 0x0f, depth);
    // Fixarray (0x90..0x9f)
    if (prefix <= 0x9f) return readArray(prefix & 0x0f, depth);
    // Fixstr (0xa0..0xbf)
    if (prefix <= 0xbf) return readStr(prefix & 0x1f);
    // Negative fixint (0xe0..0xff)
    if (prefix >= 0xe0) return prefix - 256;

    switch (prefix) {
      case 0xc0:
        return null;
      case 0xc1:
        throw new DeviceIpcError('invalid_msgpack_frame', 'Encountered reserved MessagePack byte 0xc1.');
      case 0xc2:
        return false;
      case 0xc3:
        return true;
      case 0xc4:
        return readBin(readU8());
      case 0xc5:
        return readBin(readU16());
      case 0xc6:
        return readBin(readU32());
      case 0xc7:
        return readExt(readU8());
      case 0xc8:
        return readExt(readU16());
      case 0xc9:
        return readExt(readU32());
      case 0xca: {
        requireBytes(4);
        const v = view.getFloat32(offset, false);
        offset += 4;
        return v;
      }
      case 0xcb: {
        requireBytes(8);
        const v = view.getFloat64(offset, false);
        offset += 8;
        return v;
      }
      case 0xcc:
        return readU8();
      case 0xcd:
        return readU16();
      case 0xce:
        return readU32();
      case 0xcf: {
        requireBytes(8);
        const v = view.getBigUint64(offset, false);
        offset += 8;
        return v <= MAX_SAFE_BIGINT ? Number(v) : v;
      }
      case 0xd0: {
        requireBytes(1);
        const v = view.getInt8(offset);
        offset += 1;
        return v;
      }
      case 0xd1: {
        requireBytes(2);
        const v = view.getInt16(offset, false);
        offset += 2;
        return v;
      }
      case 0xd2: {
        requireBytes(4);
        const v = view.getInt32(offset, false);
        offset += 4;
        return v;
      }
      case 0xd3: {
        requireBytes(8);
        const v = view.getBigInt64(offset, false);
        offset += 8;
        return v >= MIN_SAFE_BIGINT && v <= MAX_SAFE_BIGINT ? Number(v) : v;
      }
      case 0xd4:
        return readExt(1);
      case 0xd5:
        return readExt(2);
      case 0xd6:
        return readExt(4);
      case 0xd7:
        return readExt(8);
      case 0xd8:
        return readExt(16);
      case 0xd9:
        return readStr(readU8());
      case 0xda:
        return readStr(readU16());
      case 0xdb:
        return readStr(readU32());
      case 0xdc:
        return readArray(readU16(), depth);
      case 0xdd:
        return readArray(readU32(), depth);
      case 0xde:
        return readMap(readU16(), depth);
      case 0xdf:
        return readMap(readU32(), depth);
      default:
        throw new DeviceIpcError('invalid_msgpack_frame', `Unsupported MessagePack prefix 0x${prefix.toString(16)}.`);
    }
  }

  const decoded = readValue(0);
  if (offset !== end) {
    throw new DeviceIpcError(
      'invalid_msgpack_frame',
      `Trailing unconsumed bytes in MessagePack frame: consumed ${offset} of ${end} bytes.`,
    );
  }
  return decoded;
}

// ── u32 BE Length-Prefixed Framing (`src/daemon/ipc.rs:1030-1072`) ───────────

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
        : path.join(homeDir || os.homedir(), '.kikidive'));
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
      error: redactIpcDiagnostic(err?.message || String(err)),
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
      error: redactIpcDiagnostic(err?.message || String(err)),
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
      error: redactIpcDiagnostic(`Invalid JSON in runtime file: ${err?.message || err}`),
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
  const knownSecrets = [];

  function rememberSecret(val) {
    if (typeof val !== 'string' || val.length === 0) return;
    if (knownSecrets.includes(val)) return;
    knownSecrets.push(val);
    if (knownSecrets.length > 32) {
      knownSecrets.shift();
    }
  }

  function trackSocket(sock) {
    activeSockets.add(sock);
    sock.once('close', () => {
      activeSockets.delete(sock);
    });
  }

  function sensitiveTokens(extra = []) {
    const out = [...knownSecrets];
    if (explicitHostToken) out.push(explicitHostToken);
    if (lastDiscovery?.hostToken) out.push(lastDiscovery.hostToken);
    if (Array.isArray(extra)) {
      for (const s of extra) {
        if (typeof s === 'string' && s) out.push(s);
      }
    }
    return out;
  }

  function redactResponseFrame(decoded, extraSecrets = []) {
    if (!decoded || typeof decoded !== 'object') return decoded;
    const toks = sensitiveTokens(extraSecrets);
    if (decoded.payload === undefined || decoded.payload === null) return decoded;
    const isTopLevelErrorString = decoded.type === 'error' && typeof decoded.payload === 'string';
    return {
      ...decoded,
      payload: redactDiagnosticPayload(decoded.payload, toks, 0, isTopLevelErrorString),
    };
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
    if (disc.found && disc.hostToken) {
      rememberSecret(disc.hostToken);
    }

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
        const msg = redactIpcDiagnostic(err?.message || String(err), sensitiveTokens(secrets));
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
            const msg = redactIpcDiagnostic(writeErr?.message || String(writeErr), sensitiveTokens(secrets));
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
  }) {
    const opName = typeof envelope?.request?.op === 'string' ? envelope.request.op : '';
    const isMutating = MUTATING_IPC_OPS.has(opName);
    const framed = frameMsgPack(envelope, { maxBytes: maxRequestBytes });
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
        try { socket.destroy(); } catch {}
        if (err) {
          if (err instanceof Error && typeof err.message === 'string') {
            err.message = redactIpcDiagnostic(err.message, sensitiveTokens(secrets));
          }
          reject(err);
        } else {
          resolve(redactResponseFrame(value, secrets));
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
        const msg = redactIpcDiagnostic(err?.message || String(err), sensitiveTokens(secrets));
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
    timeoutMs: reqTimeoutMs = activeTimeoutMs,
    includeHostToken = false,
    secrets = [],
  } = {}) {
    if (!envelope || typeof envelope !== 'object') {
      throw new DeviceIpcError('invalid_request', 'Device IPC envelope must be an object.');
    }
    const target = resolveTarget({ endpointOverride });
    if (!target) {
      throw new DeviceIpcError(
        'transport_before_dispatch',
        `Device IPC runtime endpoint is not available (checked ${resolveDeviceRuntimeFilePath({ runtimeFile: explicitRuntimeFile, configDir: explicitConfigDir, env, homeDir: activeHomeDir })}).`,
        { unavailable: true, retryable: true },
      );
    }

    const wantsToken = Boolean(includeHostToken || (typeof envelope.host_token === 'string' && envelope.host_token));
    const buildEnvelopeForTarget = (t) => {
      if (!wantsToken) return envelope;
      const freshTok = t.hostToken || envelope.host_token || null;
      if (!freshTok || freshTok === envelope.host_token) return envelope;
      return { ...envelope, host_token: freshTok };
    };

    try {
      return await exchangeOnce({
        target,
        envelope: buildEnvelopeForTarget(target),
        signal,
        reqTimeoutMs,
        secrets,
      });
    } catch (err) {
      if (err?.aborted || signal?.aborted || !err?.retryable) {
        throw err;
      }
      // Daemon may have restarted and updated device-ipc.runtime.json with a new pipe/token.
      const reloaded = resolveTarget({ endpointOverride, forceReload: true });
      if (!reloaded) throw err;
      const changedTarget = reloaded.endpoint !== target.endpoint
        || reloaded.runtimeInstance !== target.runtimeInstance
        || reloaded.hostToken !== target.hostToken;
      if (!changedTarget) throw err;
      return exchangeOnce({
        target: reloaded,
        envelope: buildEnvelopeForTarget(reloaded),
        signal,
        reqTimeoutMs,
        secrets,
      });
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
    rememberSecret(rawSecret);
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
        const parsed = parseDeviceIpcError(raw.payload);
        parsed.message = redactIpcDiagnostic(parsed.message, sensitiveTokens([rawSecret]));
        throw parsed;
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
      if (err instanceof Error && typeof err.message === 'string') {
        err.message = redactIpcDiagnostic(err.message, sensitiveTokens([rawSecret]));
      }
      throw err;
    }
  }

  /**
   * Open a long-lived streaming IPC connection (`watch` or `subscribe_screen`) and yield
   * each decoded `DeviceIpcResponse` frame in order until EOF, error, close(), or AbortSignal.
   */
  function openMessageStream({ request, expectedType, signal = null, endpointOverride = null, includeHostToken = false }) {
    let socket = null;
    let closed = false;
    let streamError = null;
    let started = false;
    const queue = [];
    const waiters = [];

    const wakeAll = () => {
      while (waiters.length > 0) {
        const w = waiters.shift();
        if (queue.length > 0) {
          w.resolve({ value: queue.shift(), done: false });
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

      const envelope = {
        protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
        request,
        ...(includeHostToken && target.hostToken ? { host_token: target.hostToken } : {}),
      };
      const framed = frameMsgPack(envelope, { maxBytes: maxRequestBytes });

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
          const changed = Boolean(
            reloaded
            && (reloaded.endpoint !== target.endpoint
              || reloaded.runtimeInstance !== target.runtimeInstance
              || reloaded.hostToken !== target.hostToken),
          );
          if (changed) {
            const retryEnvelope = {
              protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
              request,
              ...(includeHostToken && reloaded.hostToken ? { host_token: reloaded.hostToken } : {}),
            };
            try {
              connectedSocket = await connectAndWrite({
                targetEndpoint: reloaded.endpoint,
                framedBytes: frameMsgPack(retryEnvelope, { maxBytes: maxRequestBytes }),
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
            const parsed = parseDeviceIpcError(redactDiagnosticPayload(decoded.payload, sensitiveTokens()));
            parsed.message = redactIpcDiagnostic(parsed.message, sensitiveTokens());
            failStream(parsed);
            return;
          }
          if (expectedType && decoded.type !== expectedType) {
            failStream(new DeviceIpcError(
              'unexpected_response_type',
              `Expected stream frame type "${expectedType}", received "${String(decoded.type)}".`,
            ));
            return;
          }
          const redactedFrame = redactResponseFrame(decoded);
          queue.push(redactedFrame.payload);
        }
        wakeAll();
      });

      socket.once('error', (err) => {
        if (closed || signal?.aborted) {
          endStream();
          return;
        }
        const msg = redactIpcDiagnostic(err?.message || String(err), sensitiveTokens());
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
      async next() {
        if (!started) {
          await start();
        }
        if (queue.length > 0) {
          return { value: queue.shift(), done: false };
        }
        if (streamError) {
          const err = streamError;
          streamError = null;
          throw err;
        }
        if (closed) {
          return { value: undefined, done: true };
        }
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
        after_rev: Math.max(0, Math.trunc(Number(afterRev) || 0)),
        scope: scopeObj,
      },
      expectedType: 'watch_event',
      signal: opts?.signal ?? signal,
      endpointOverride: opts?.endpoint || null,
      includeHostToken: false,
    });
  }

  function subscribeScreen({ binding, offer = {}, signal = null } = {}, opts = {}) {
    if (!binding || typeof binding !== 'object') {
      throw new DeviceIpcError('invalid_request', 'subscribeScreen requires a valid Binding object.');
    }
    return openMessageStream({
      request: {
        op: 'subscribe_screen',
        binding,
        offer: offer && typeof offer === 'object' ? offer : {},
      },
      expectedType: 'screen_frame',
      signal: opts?.signal ?? signal,
      endpointOverride: opts?.endpoint || null,
      includeHostToken: false,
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
    lastDiscovery = null;
    lastDiscoveryError = null;
  }

  function dispose() {
    for (const sock of Array.from(activeSockets)) {
      try { sock.destroy(); } catch {}
    }
    activeSockets.clear();
    knownSecrets.length = 0;
  }

  return {
    isNativeTransport: true,
    resolveTarget,
    hasAvailableEndpoint,
    getHostToken,
    getDiscoveryInfo,
    rememberSecret,
    redactDiagnostic: (text, extra = []) => redactIpcDiagnostic(text, sensitiveTokens(extra)),
    redactPayload: (val, extra = []) => redactDiagnosticPayload(val, sensitiveTokens(extra)),
    exchange,
    issueCredentialRef,
    watch,
    subscribeScreen,
    configure,
    dispose,
  };
}
