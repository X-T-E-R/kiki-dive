/**
 * `dive.screen.v2` wire protocol codec (32-byte Big-Endian media header,
 * configurable fragment reassembly, control signaling, 32-bit epoch guard,
 * and transitional legacy 16-byte frame decoder).
 *
 * Byte-exact parity with Wave 0 Rust `cua-devices` fixture `screen_v2_header_32b.json`:
 *   [0..2]   magic = "KD" (0x4B, 0x44)
 *   [2]      version = 2
 *   [3]      kind: 1=jpeg, 2=png, 3=h264-annexb, 4=rect-v1, 5=rgba-raw
 *   [4..6]   flags (u16 BE): bit0=CONFIG, bit1=KEYFRAME, bit2=FULL_FRAME, bit3=FRAGMENT_END
 *   [6..8]   header_bytes = 32 (u16 BE)
 *   [8..12]  epoch (u32 BE)
 *   [12..16] geometry_rev (u32 BE)
 *   [16..20] seq (u32 BE)
 *   [20..24] base_seq (u32 BE)
 *   [24..32] pts_us (u64 BE)
 */

export const SCREEN_V2_PROTOCOL = 'dive.screen.v2';
export const SCREEN_V2_MAGIC_0 = 0x4b; // 'K'
export const SCREEN_V2_MAGIC_1 = 0x44; // 'D'
export const SCREEN_V2_VERSION = 2;
export const SCREEN_V2_HEADER_BYTES = 32;

export const MEDIA_KIND_CODE = Object.freeze({
  jpeg: 1,
  png: 2,
  'h264-annexb': 3,
  h264_annex_b: 3,
  'rect-v1': 4,
  rect_v1: 4,
  'rgba-raw': 5,
  rgba_raw: 5,
});

export const MEDIA_KIND_BY_CODE = Object.freeze({
  1: 'jpeg',
  2: 'png',
  3: 'h264-annexb',
  4: 'rect-v1',
  5: 'rgba-raw',
});

export const MEDIA_KIND_RUST_NAME = Object.freeze({
  1: 'jpeg',
  2: 'png',
  3: 'h264_annex_b',
  4: 'rect_v1',
  5: 'rgba_raw',
});

export const MEDIA_FLAGS = Object.freeze({
  CONFIG: 0x0001,
  KEYFRAME: 0x0002,
  FULL_FRAME: 0x0004,
  FRAGMENT_END: 0x0008,
  FRAGMENTED: 0x0010,
});

export const CONTROL_MESSAGE_TYPES = Object.freeze([
  'open',
  'ready',
  'meta',
  'clientReady',
  'bind',
  'bound',
  'input',
  'lost',
  'takeover',
  'selected',
  'stateChanged',
  'closed',
  'pause',
  'requestKeyframe',
  'close',
]);

// Legacy `kiki-dive-png-stream-v1` constants (must match `lib/dive-service.mjs:49-52`)
export const LEGACY_DIVE_MAGIC = 0x4b; // 'K'
export const LEGACY_STREAM_PNG_KIND = 0x02;
export const LEGACY_STREAM_JPEG_KIND = 0x03;
export const LEGACY_DIVE_HEADER_BYTES = 16;

function toUint8View(input) {
  if (input instanceof Uint8Array) return input;
  if (input instanceof ArrayBuffer) return new Uint8Array(input);
  if (ArrayBuffer.isView(input)) return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
  throw new TypeError('Expected ArrayBuffer or Uint8Array');
}

export function resolveMediaKindCode(kind) {
  if (typeof kind === 'number' && MEDIA_KIND_BY_CODE[kind]) return kind;
  if (typeof kind === 'string') {
    const code = MEDIA_KIND_CODE[kind.trim().toLowerCase()];
    if (code) return code;
  }
  throw new Error(`Unknown dive.screen.v2 media kind: ${String(kind)}`);
}

/**
 * Strictly compare 32-bit unsigned epochs without 6-bit or 8-bit truncation.
 */
export function isEpochCurrent(expectedEpoch, incomingEpoch) {
  if (!Number.isInteger(expectedEpoch) || !Number.isInteger(incomingEpoch)) return false;
  if (expectedEpoch < 0 || incomingEpoch < 0) return false;
  return (expectedEpoch >>> 0) === (incomingEpoch >>> 0);
}

/**
 * Encode a 32-byte Big-Endian `dive.screen.v2` header.
 */
export function encodeMediaHeaderV2({
  kind,
  flags = 0,
  epoch = 0,
  geometryRev = 0,
  seq = 0,
  baseSeq = 0,
  ptsUs = 0,
} = {}) {
  const kindCode = resolveMediaKindCode(kind);
  const out = new Uint8Array(SCREEN_V2_HEADER_BYTES);
  const dv = new DataView(out.buffer);
  dv.setUint8(0, SCREEN_V2_MAGIC_0);
  dv.setUint8(1, SCREEN_V2_MAGIC_1);
  dv.setUint8(2, SCREEN_V2_VERSION);
  dv.setUint8(3, kindCode);
  dv.setUint16(4, flags & 0xffff, false);
  dv.setUint16(6, SCREEN_V2_HEADER_BYTES, false);
  dv.setUint32(8, epoch >>> 0, false);
  dv.setUint32(12, geometryRev >>> 0, false);
  dv.setUint32(16, seq >>> 0, false);
  dv.setUint32(20, baseSeq >>> 0, false);
  const ptsBig = typeof ptsUs === 'bigint' ? ptsUs : BigInt(Math.max(0, Math.trunc(Number(ptsUs) || 0)));
  dv.setBigUint64(24, ptsBig & 0xffffffffffffffffn, false);
  return out;
}

export function encodeMediaFrameV2(headerFields, payload = new Uint8Array(0)) {
  const header = encodeMediaHeaderV2(headerFields);
  const body = toUint8View(payload);
  const packet = new Uint8Array(header.byteLength + body.byteLength);
  packet.set(header, 0);
  packet.set(body, header.byteLength);
  return packet;
}

/**
 * Decode a `dive.screen.v2` binary frame (32B BE header + payload slice).
 */
export function decodeMediaFrameV2(input) {
  let bytes;
  try {
    bytes = toUint8View(input);
  } catch (err) {
    return { ok: false, error: err.message };
  }
  if (bytes.byteLength < SCREEN_V2_HEADER_BYTES) {
    return { ok: false, error: `Truncated frame: ${bytes.byteLength} < ${SCREEN_V2_HEADER_BYTES}` };
  }
  const dv = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const magic0 = dv.getUint8(0);
  const magic1 = dv.getUint8(1);
  if (magic0 !== SCREEN_V2_MAGIC_0 || magic1 !== SCREEN_V2_MAGIC_1) {
    return { ok: false, error: `Invalid magic: 0x${magic0.toString(16)}${magic1.toString(16)}` };
  }
  const version = dv.getUint8(2);
  if (version !== SCREEN_V2_VERSION) {
    return { ok: false, error: `Unsupported screen protocol version: ${version}` };
  }
  const kindCode = dv.getUint8(3);
  const kind = MEDIA_KIND_BY_CODE[kindCode];
  if (!kind) {
    return { ok: false, error: `Unknown media kind code: ${kindCode}` };
  }
  const flags = dv.getUint16(4, false);
  const headerBytes = dv.getUint16(6, false);
  if (headerBytes < SCREEN_V2_HEADER_BYTES || headerBytes > bytes.byteLength) {
    return { ok: false, error: `Invalid headerBytes: ${headerBytes}` };
  }

  const epoch = dv.getUint32(8, false);
  const geometryRev = dv.getUint32(12, false);
  const seq = dv.getUint32(16, false);
  const baseSeq = dv.getUint32(20, false);
  const ptsUsBigInt = dv.getBigUint64(24, false);
  const ptsUs = ptsUsBigInt <= BigInt(Number.MAX_SAFE_INTEGER)
    ? Number(ptsUsBigInt)
    : Number.MAX_SAFE_INTEGER;

  const payload = bytes.subarray(headerBytes);
  return {
    ok: true,
    header: {
      magic: [magic0, magic1],
      version,
      kindCode,
      kind,
      rustKind: MEDIA_KIND_RUST_NAME[kindCode],
      flags,
      isConfig: Boolean(flags & MEDIA_FLAGS.CONFIG),
      isKeyframe: Boolean(flags & MEDIA_FLAGS.KEYFRAME),
      isFullFrame: Boolean(flags & MEDIA_FLAGS.FULL_FRAME),
      isFragmentEnd: Boolean(flags & MEDIA_FLAGS.FRAGMENT_END),
      isFragmented: Boolean(flags & MEDIA_FLAGS.FRAGMENTED),
      headerBytes,
      epoch,
      geometryRev,
      seq,
      baseSeq,
      ptsUs,
      ptsUsBigInt,
    },
    payload,
  };
}

export function bytesToHex(input) {
  const bytes = toUint8View(input);
  let out = '';
  for (let i = 0; i < bytes.byteLength; i += 1) {
    out += bytes[i].toString(16).padStart(2, '0');
  }
  return out;
}

export function hexToBytes(hex) {
  const clean = String(hex || '').replace(/\s+/g, '');
  if (clean.length % 2 !== 0 || !/^[0-9a-fA-F]*$/.test(clean)) {
    throw new Error('Invalid hex string');
  }
  const out = new Uint8Array(clean.length / 2);
  for (let i = 0; i < out.length; i += 1) {
    out[i] = parseInt(clean.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

/**
 * Split a large frame payload into bounded `dive.screen.v2` fragment packets.
 */
export function fragmentMediaFrameV2(headerFields, payload, maxChunkPayloadBytes = 256 * 1024) {
  const body = toUint8View(payload);
  const chunkLimit = Math.max(16, Math.floor(maxChunkPayloadBytes) - 4);
  if (body.byteLength <= chunkLimit) {
    const flags = (headerFields.flags || 0) | MEDIA_FLAGS.FRAGMENT_END;
    return [encodeMediaFrameV2({ ...headerFields, flags }, body)];
  }
  const fragCount = Math.ceil(body.byteLength / chunkLimit);
  if (fragCount > 65535) {
    throw new Error(`Payload too large to fragment: ${fragCount} chunks`);
  }
  const packets = [];
  for (let i = 0; i < fragCount; i += 1) {
    const start = i * chunkLimit;
    const end = Math.min(body.byteLength, start + chunkLimit);
    const slice = body.subarray(start, end);
    const chunkPayload = new Uint8Array(4 + slice.byteLength);
    const dv = new DataView(chunkPayload.buffer);
    dv.setUint16(0, i, false);
    dv.setUint16(2, fragCount, false);
    chunkPayload.set(slice, 4);
    const isLast = i === fragCount - 1;
    const flags = ((headerFields.flags || 0) | MEDIA_FLAGS.FRAGMENTED | (isLast ? MEDIA_FLAGS.FRAGMENT_END : 0))
      & (isLast ? 0xffff : ~MEDIA_FLAGS.FRAGMENT_END);
    packets.push(encodeMediaFrameV2({ ...headerFields, flags }, chunkPayload));
  }
  return packets;
}

/**
 * Reassembles fragmented `dive.screen.v2` frames per `(epoch, seq)` and clears
 * stale fragments immediately whenever the active epoch advances.
 *
 * `maxFrameBytes = 0` disables the artificial payload cap (accommodates 5K RGBA etc.).
 */
export class FragmentReassembler {
  constructor({ maxInFlightFrames = 4, maxFrameBytes = 0 } = {}) {
    this.maxInFlightFrames = Math.max(1, Number(maxInFlightFrames) || 4);
    this.maxFrameBytes = Math.max(0, Number(maxFrameBytes) || 0);
    this.activeEpoch = null;
    this.pending = new Map();
  }

  reset(nextEpoch = null) {
    this.activeEpoch = nextEpoch;
    this.pending.clear();
  }

  push(decodedFrame) {
    const { header, payload } = decodedFrame;
    if (this.activeEpoch !== null && !isEpochCurrent(this.activeEpoch, header.epoch)) {
      return { status: 'dropped_stale_epoch' };
    }
    if (!header.isFragmented) {
      return { status: 'complete', header, payload };
    }
    if (payload.byteLength < 4) {
      return { status: 'invalid_fragment', error: 'Fragment payload shorter than 4 bytes' };
    }
    const dv = new DataView(payload.buffer, payload.byteOffset, 4);
    const fragIndex = dv.getUint16(0, false);
    const fragCount = dv.getUint16(2, false);
    if (fragCount === 0 || fragIndex >= fragCount) {
      return { status: 'invalid_fragment', error: `Invalid fragment ${fragIndex}/${fragCount}` };
    }
    const chunk = payload.subarray(4);
    const key = `${header.epoch}:${header.seq}`;
    let entry = this.pending.get(key);
    if (!entry) {
      if (this.pending.size >= this.maxInFlightFrames) {
        const oldestKey = this.pending.keys().next().value;
        this.pending.delete(oldestKey);
      }
      entry = {
        header,
        fragCount,
        parts: new Array(fragCount).fill(null),
        receivedCount: 0,
        totalBytes: 0,
      };
      this.pending.set(key, entry);
    }
    if (entry.fragCount !== fragCount) {
      this.pending.delete(key);
      return { status: 'invalid_fragment', error: 'Fragment count mismatch' };
    }
    if (entry.parts[fragIndex] === null) {
      entry.totalBytes += chunk.byteLength;
      if (this.maxFrameBytes > 0 && entry.totalBytes > this.maxFrameBytes) {
        this.pending.delete(key);
        return { status: 'oversized_fragment', error: `Frame exceeded ${this.maxFrameBytes} bytes` };
      }
      entry.parts[fragIndex] = chunk;
      entry.receivedCount += 1;
    }

    if (entry.receivedCount === entry.fragCount) {
      this.pending.delete(key);
      const assembled = new Uint8Array(entry.totalBytes);
      let offset = 0;
      for (const part of entry.parts) {
        assembled.set(part, offset);
        offset += part.byteLength;
      }
      return {
        status: 'complete',
        header: { ...header, isFragmentEnd: true },
        payload: assembled,
      };
    }

    return { status: 'incomplete', received: entry.receivedCount, expected: entry.fragCount };
  }
}

/**
 * Transitional decoder for legacy Dive `kiki-dive-png-stream-v1` 16-byte frames
 * aligned 1:1 with `lib/dive-service.mjs` (`STREAM_PNG_KIND=0x02`, `STREAM_JPEG_KIND=0x03`,
 * distinguishing `v1` f64BE timestamp vs `epoch-u32-v2` u32BE epoch + u32BE tsMs).
 */
export function decodeLegacyDiveFrame(input, { headerFormat = 'auto' } = {}) {
  let bytes;
  try {
    bytes = toUint8View(input);
  } catch {
    return null;
  }
  if (bytes.byteLength <= LEGACY_DIVE_HEADER_BYTES || bytes[0] !== LEGACY_DIVE_MAGIC) return null;
  // Distinguish from dive.screen.v2 ('K','D', version=2)
  if (bytes[1] === SCREEN_V2_MAGIC_1 && bytes.byteLength >= SCREEN_V2_HEADER_BYTES && bytes[2] === SCREEN_V2_VERSION) {
    return null;
  }
  const dv = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const rawKind = dv.getUint8(1);
  if (rawKind !== LEGACY_STREAM_PNG_KIND && rawKind !== LEGACY_STREAM_JPEG_KIND) return null;
  const width = dv.getUint16(2, false);
  const height = dv.getUint16(4, false);
  const seq = dv.getUint16(6, false);

  let effectiveFormat = headerFormat;
  if (effectiveFormat === 'auto') {
    // IEEE-754 double Unix ms timestamps (2001..5138) have upper u32 around 0x426d..0x42c8
    const asF64 = dv.getFloat64(8, false);
    const asU32 = dv.getUint32(8, false);
    if (Number.isFinite(asF64) && asF64 >= 1e12 && asF64 <= 1e14 && asU32 >= 0x42000000 && asU32 <= 0x43000000) {
      effectiveFormat = 'v1';
    } else {
      effectiveFormat = 'epoch-u32-v2';
    }
  }

  let epoch = null;
  let hasEpoch = false;
  let ptsUs = 0;
  if (effectiveFormat === 'v1' || effectiveFormat === 'kiki-dive-png-stream-v1') {
    effectiveFormat = 'v1';
    const tsMs = dv.getFloat64(8, false);
    ptsUs = Number.isFinite(tsMs) && tsMs >= 0 ? Math.round(tsMs * 1000) : 0;
  } else {
    effectiveFormat = 'epoch-u32-v2';
    epoch = dv.getUint32(8, false);
    hasEpoch = true;
    const tsMs = dv.getUint32(12, false);
    ptsUs = tsMs * 1000;
  }

  const kind = rawKind === LEGACY_STREAM_JPEG_KIND ? 'jpeg' : 'png';
  return {
    ok: true,
    legacy: true,
    legacyHeaderFormat: effectiveFormat,
    hasEpoch,
    width,
    height,
    header: {
      magic: [LEGACY_DIVE_MAGIC, rawKind],
      version: 1,
      kindCode: rawKind,
      kind,
      flags: MEDIA_FLAGS.KEYFRAME | MEDIA_FLAGS.FULL_FRAME | MEDIA_FLAGS.FRAGMENT_END,
      isConfig: false,
      isKeyframe: true,
      isFullFrame: true,
      isFragmentEnd: true,
      isFragmented: false,
      headerBytes: LEGACY_DIVE_HEADER_BYTES,
      epoch,
      hasEpoch,
      geometryRev: 1,
      seq,
      baseSeq: 0,
      ptsUs,
    },
    payload: bytes.subarray(LEGACY_DIVE_HEADER_BYTES),
  };
}

// ── Control Signaling Codecs (`dive.screen.v2`) ──────────────────────────────

export function encodeControlMessage(msg) {
  if (!msg || typeof msg !== 'object' || !CONTROL_MESSAGE_TYPES.includes(msg.type)) {
    throw new Error(`Invalid dive.screen.v2 control message type: ${String(msg?.type)}`);
  }
  return JSON.stringify(msg);
}

export function decodeControlMessage(raw) {
  let obj = raw;
  if (typeof raw === 'string') {
    try {
      obj = JSON.parse(raw);
    } catch {
      return { ok: false, error: 'Malformed control JSON' };
    }
  }
  if (!obj || typeof obj !== 'object' || typeof obj.type !== 'string') {
    return { ok: false, error: 'Missing control message type' };
  }
  return { ok: true, message: obj };
}

export function detectSupportedMediaOffers({ hasWebCodecs = typeof VideoDecoder === 'function' } = {}) {
  const offers = [];
  if (hasWebCodecs) offers.push('h264-annexb');
  offers.push('rect-v1', 'jpeg', 'png');
  return offers;
}

export function createOpenOffer({
  targetId,
  offers = null,
  maxEdge = undefined,
  fps = undefined,
  bitrate = undefined,
  inputCaps = ['pointer', 'wheel', 'keyboard', 'touch'],
} = {}) {
  const resolvedOffers = Array.isArray(offers) && offers.length > 0 ? offers : detectSupportedMediaOffers();
  return {
    type: 'open',
    protocol: SCREEN_V2_PROTOCOL,
    targetId,
    offers: resolvedOffers,
    ...(maxEdge !== undefined ? { maxEdge } : {}),
    ...(fps !== undefined ? { fps } : {}),
    ...(bitrate !== undefined ? { bitrate } : {}),
    inputCaps,
  };
}

export function createClientReady(epoch) {
  return { type: 'clientReady', epoch: epoch >>> 0 };
}

export function createBindRequest(target, selectionRev = 0, expectedEpoch = null) {
  return {
    type: 'bind',
    target,
    selectionRev: selectionRev >>> 0,
    ...(expectedEpoch !== null && expectedEpoch !== undefined ? { expectedEpoch: expectedEpoch >>> 0 } : {}),
  };
}

export function createRequestKeyframe(epoch, reason = 'decoder_recovery') {
  return { type: 'requestKeyframe', epoch: epoch >>> 0, reason };
}

export function createPauseControl(paused) {
  return { type: 'pause', paused: Boolean(paused) };
}

export function safeEpoch(value = 0) {
  if (Number.isSafeInteger(value) && value >= 0) return value;
  if (typeof value === 'bigint' || (typeof value === 'string' && /^\d+$/.test(value))) return String(value);
  throw new RangeError('Invalid protocol epoch');
}

export function createInputEnvelope({
  targetId = '',
  subscriptionId,
  epoch,
  geometryRev,
  leaseEpoch = 0,
  seq = 0,
  pointerId = 0,
  kind,
  ...rest
}) {
  return {
    type: 'input',
    ...(targetId ? { targetId } : {}),
    subscriptionId,
    epoch: epoch >>> 0,
    geometryRev: geometryRev >>> 0,
    leaseEpoch: safeEpoch(leaseEpoch),
    seq: seq >>> 0,
    pointerId,
    kind,
    ...rest,
  };
}
