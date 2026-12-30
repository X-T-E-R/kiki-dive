/**
 * Unified Dive Preview FrameSink.
 *
 * Routes incoming `dive.screen.v2` frames by `actualCodec` / `header.kind`:
 *   - `h264-annexb`: WebCodecs VideoDecoder (prefer-hardware -> no-preference fallback),
 *     strict Annex-B NAL inspection (SPS/PPS != IDR), IDR keyframe recovery, seq/baseSeq
 *     continuity check, configurable queue budget
 *   - `rect-v1`: RFB-compatible dirty-rect compositor (Raw / Deflate / CopyRect) with
 *     strict `baseSeq` continuity, broken-chain invalidation, and async generation guard
 *   - `jpeg` / `png`: `createImageBitmap` drop-oldest keep-newest pipeline with strict
 *     post-await `(sinkToken, epoch)` verification (zero un-decoded presented backdoor)
 *   - `rgba-raw`: direct RGBA ImageData presentation
 *
 * Applies clockwise rotation (0/90/180/270) consistently with `InputRouter`.
 */

import { isEpochCurrent } from './wire-v2.mjs';

const DIRTY_FRAME_MAGIC = 0x02;
const DIRTY_FRAME_HEADER_BYTES = 12;
export const RECT_RAW_RGBA = 0;
export const RECT_DEFLATE_RGBA = 1;
export const RECT_COPYRECT = 2;

const DEFAULT_MAX_H264_DECODE_QUEUE = 10;
const DEFAULT_KEYFRAME_REQ_COOLDOWN_MS = 350;

/**
 * Inspect Annex-B NAL units in `bytes`:
 *   - NAL 7 = SPS (extracts `avc1.PPCCLL`)
 *   - NAL 8 = PPS
 *   - NAL 5 = IDR slice (true keyframe)
 *   - NAL 1 = Non-IDR slice (P/B delta frame)
 */
export function inspectAnnexBNals(bytes) {
  const result = {
    nalTypes: [],
    hasSps: false,
    hasPps: false,
    hasIdr: false,
    hasNonIdrSlice: false,
    spsCodec: null,
  };
  if (!(bytes instanceof Uint8Array) || bytes.byteLength < 4) return result;
  for (let i = 0; i < bytes.byteLength - 3; i += 1) {
    let startLen = 0;
    if (bytes[i] === 0 && bytes[i + 1] === 0 && bytes[i + 2] === 1) {
      startLen = 3;
    } else if (i + 3 < bytes.byteLength && bytes[i] === 0 && bytes[i + 1] === 0 && bytes[i + 2] === 0 && bytes[i + 3] === 1) {
      startLen = 4;
    }
    if (!startLen) continue;
    const naluOff = i + startLen;
    if (naluOff >= bytes.byteLength) break;
    const naluType = bytes[naluOff] & 0x1f;
    result.nalTypes.push(naluType);
    if (naluType === 7) {
      result.hasSps = true;
      if (!result.spsCodec && naluOff + 3 < bytes.byteLength) {
        const profile = bytes[naluOff + 1].toString(16).padStart(2, '0');
        const compat = bytes[naluOff + 2].toString(16).padStart(2, '0');
        const level = bytes[naluOff + 3].toString(16).padStart(2, '0');
        result.spsCodec = `avc1.${profile}${compat}${level}`;
      }
    } else if (naluType === 8) {
      result.hasPps = true;
    } else if (naluType === 5) {
      result.hasIdr = true;
    } else if (naluType === 1) {
      result.hasNonIdrSlice = true;
    }
    i = naluOff;
  }
  return result;
}

/**
 * Parse Annex B byte stream for an H.264 SPS NALU (type 7) and extract `avc1.PPCCLL`.
 */
export function extractAvcCodecFromAnnexB(bytes) {
  return inspectAnnexBNals(bytes).spsCodec;
}

/**
 * Unpack RFB-style `rect-v1` payload.
 */
export function parseRectV1Payload(bytes) {
  if (!(bytes instanceof Uint8Array) || bytes.byteLength < DIRTY_FRAME_HEADER_BYTES || bytes[0] !== DIRTY_FRAME_MAGIC) {
    return { ok: false, error: 'Invalid rect-v1 frame header' };
  }
  const dv = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const flags = bytes[1];
  const frameSeq = dv.getUint32(2, false);
  const fbWidth = dv.getUint16(6, false);
  const fbHeight = dv.getUint16(8, false);
  const rectCount = dv.getUint16(10, false);
  const rects = [];
  let off = DIRTY_FRAME_HEADER_BYTES;
  for (let i = 0; i < rectCount; i += 1) {
    if (off + 13 > bytes.byteLength) {
      return { ok: false, error: `Truncated rect header at index ${i}` };
    }
    const encoding = dv.getUint8(off);
    const x = dv.getUint16(off + 1, false);
    const y = dv.getUint16(off + 3, false);
    const width = dv.getUint16(off + 5, false);
    const height = dv.getUint16(off + 7, false);
    if (encoding === RECT_COPYRECT) {
      const srcX = dv.getUint16(off + 9, false);
      const srcY = dv.getUint16(off + 11, false);
      rects.push({ encoding, x, y, width, height, srcX, srcY });
      off += 13;
    } else if (encoding === RECT_RAW_RGBA || encoding === RECT_DEFLATE_RGBA) {
      const dataLen = dv.getUint32(off + 9, false);
      off += 13;
      if (off + dataLen > bytes.byteLength) {
        return { ok: false, error: `Truncated rect data at index ${i}` };
      }
      rects.push({
        encoding,
        x,
        y,
        width,
        height,
        data: bytes.subarray(off, off + dataLen),
      });
      off += dataLen;
    } else {
      return { ok: false, error: `Unknown rect-v1 encoding: ${encoding}` };
    }
  }
  return { ok: true, flags, frameSeq, fbWidth, fbHeight, rectCount, rects };
}

export function packRectV1Payload({ flags = 0, frameSeq = 0, fbWidth, fbHeight, rects = [] }) {
  let bodyLen = DIRTY_FRAME_HEADER_BYTES;
  for (const r of rects) {
    bodyLen += 13 + (r.encoding === RECT_COPYRECT ? 0 : (r.data?.byteLength || 0));
  }
  const out = new Uint8Array(bodyLen);
  const dv = new DataView(out.buffer);
  out[0] = DIRTY_FRAME_MAGIC;
  out[1] = flags;
  dv.setUint32(2, frameSeq, false);
  dv.setUint16(6, Math.max(1, fbWidth), false);
  dv.setUint16(8, Math.max(1, fbHeight), false);
  dv.setUint16(10, rects.length, false);
  let off = DIRTY_FRAME_HEADER_BYTES;
  for (const r of rects) {
    dv.setUint8(off, r.encoding & 0xff);
    dv.setUint16(off + 1, r.x & 0xffff, false);
    dv.setUint16(off + 3, r.y & 0xffff, false);
    dv.setUint16(off + 5, r.width & 0xffff, false);
    dv.setUint16(off + 7, r.height & 0xffff, false);
    if (r.encoding === RECT_COPYRECT) {
      dv.setUint16(off + 9, r.srcX & 0xffff, false);
      dv.setUint16(off + 11, r.srcY & 0xffff, false);
      off += 13;
    } else {
      const data = r.data || new Uint8Array(0);
      dv.setUint32(off + 9, data.byteLength >>> 0, false);
      out.set(data, off + 13);
      off += 13 + data.byteLength;
    }
  }
  return out;
}

async function defaultInflateDeflate(bytes) {
  if (typeof DecompressionStream !== 'function') {
    throw new Error('DecompressionStream unavailable for rect-v1 deflate');
  }
  const ds = new DecompressionStream('deflate');
  const writer = ds.writable.getWriter();
  // Drain readable concurrently with writing so large buffers (e.g. 1920x1080 RGBA = 8.3 MiB)
  // never deadlock on TransformStream backpressure.
  const readPromise = new Response(ds.readable).arrayBuffer();
  const writePromise = writer.write(bytes).then(() => writer.close());
  const [, ab] = await Promise.all([writePromise, readPromise]);
  return new Uint8Array(ab);
}

function isSeqStrictlyNewer(candidateSeq, currentSeq) {
  const diff = ((candidateSeq >>> 0) - (currentSeq >>> 0)) >>> 0;
  return diff > 0 && diff < 0x80000000;
}

/**
 * Pure RGBA dirty-rect framebuffer compositor with:
 *   - Broken reference-chain invalidation (once a gap/error occurs, ALL deltas are rejected
 *     until a new FULL_FRAME arrives)
 *   - Async generation guard so a slow Deflate from an old epoch/reset NEVER overwrites the
 *     active framebuffer after `reset()`.
 */
export class RectFramebuffer {
  constructor({ inflate = defaultInflateDeflate } = {}) {
    this.inflate = inflate;
    this.width = 0;
    this.height = 0;
    this.rgba = null;
    this.lastSeq = null;
    this.epoch = null;
    this.resetGen = 0;
    this.chainBroken = false;
  }

  reset(nextEpoch = null) {
    this.resetGen += 1;
    this.width = 0;
    this.height = 0;
    this.rgba = null;
    this.lastSeq = null;
    this.epoch = nextEpoch;
    this.chainBroken = false;
  }

  invalidateChain() {
    this.lastSeq = null;
    this.chainBroken = true;
  }

  async applyFrame({ header, payload }) {
    const startGen = this.resetGen;
    const frameEpoch = header.epoch >>> 0;
    const frameSeq = header.seq >>> 0;
    if (this.epoch !== null && !isEpochCurrent(this.epoch, frameEpoch)) {
      return { ok: false, reason: 'stale_epoch' };
    }
    if (this.epoch !== null && (this.epoch >>> 0) === frameEpoch && this.lastSeq !== null && !isSeqStrictlyNewer(frameSeq, this.lastSeq)) {
      return { ok: false, reason: 'stale_seq' };
    }
    const isFull = Boolean(header.isFullFrame || header.isKeyframe);
    if (!isFull) {
      if (this.chainBroken || this.lastSeq === null || !this.rgba) {
        return { ok: false, reason: this.chainBroken ? 'chain_broken_awaiting_full_frame' : 'missing_base_frame', needsFullFrame: true };
      }
      if ((header.baseSeq >>> 0) !== (this.lastSeq >>> 0)) {
        // Invalidate reference chain immediately so subsequent deltas referencing stale baseSeq cannot sneak in
        this.invalidateChain();
        return {
          ok: false,
          reason: 'base_seq_gap',
          needsFullFrame: true,
          expectedBaseSeq: header.baseSeq,
          actualBaseSeq: header.baseSeq,
        };
      }
    }

    const parsed = parseRectV1Payload(payload);
    if (!parsed.ok) {
      this.invalidateChain();
      return { ok: false, reason: 'malformed_rect_v1', error: parsed.error, needsFullFrame: true };
    }

    if (this.width !== parsed.fbWidth || this.height !== parsed.fbHeight || !this.rgba) {
      if (!isFull) {
        this.invalidateChain();
        return { ok: false, reason: 'dimension_changed_without_full_frame', needsFullFrame: true };
      }
    }

    // Pre-inflate all deflate rects BEFORE mutating the shared framebuffer so any async
    // target switch or error leaves the active framebuffer completely untouched.
    const preparedRects = [];
    for (const r of parsed.rects) {
      if (r.x + r.width > parsed.fbWidth || r.y + r.height > parsed.fbHeight) {
        this.invalidateChain();
        return { ok: false, reason: 'rect_out_of_bounds', needsFullFrame: true };
      }
      if (r.encoding === RECT_COPYRECT) {
        if (r.srcX + r.width > parsed.fbWidth || r.srcY + r.height > parsed.fbHeight) {
          this.invalidateChain();
          return { ok: false, reason: 'copyrect_out_of_bounds', needsFullFrame: true };
        }
        preparedRects.push(r);
      } else {
        const raw = r.encoding === RECT_DEFLATE_RGBA ? await this.inflate(r.data) : r.data;
        // Re-check generation & epoch after EVERY await
        if (this.resetGen !== startGen || (this.epoch !== null && !isEpochCurrent(this.epoch, frameEpoch))) {
          return { ok: false, reason: 'stale_after_inflate' };
        }
        const rowBytes = r.width * 4;
        if (raw.byteLength < rowBytes * r.height) {
          this.invalidateChain();
          return { ok: false, reason: 'rect_rgba_underflow', needsFullFrame: true };
        }
        preparedRects.push({ ...r, raw });
      }
    }

    // Final synchronous commit guarded by generation + epoch + monotonic seq
    if (this.resetGen !== startGen || (this.epoch !== null && !isEpochCurrent(this.epoch, frameEpoch))) {
      return { ok: false, reason: 'stale_after_inflate' };
    }
    if (this.epoch !== null && (this.epoch >>> 0) === frameEpoch && this.lastSeq !== null && !isSeqStrictlyNewer(frameSeq, this.lastSeq)) {
      return { ok: false, reason: 'stale_seq_after_inflate' };
    }
    if (!isFull && (this.chainBroken || this.lastSeq === null || !this.rgba || (header.baseSeq >>> 0) !== (this.lastSeq >>> 0))) {
      return { ok: false, reason: 'chain_invalidated_during_inflate', needsFullFrame: true };
    }

    if (this.width !== parsed.fbWidth || this.height !== parsed.fbHeight || !this.rgba) {
      this.width = parsed.fbWidth;
      this.height = parsed.fbHeight;
      this.rgba = new Uint8ClampedArray(this.width * this.height * 4);
    }

    const stride = this.width * 4;
    for (const r of preparedRects) {
      if (r.encoding === RECT_COPYRECT) {
        const rowBytes = r.width * 4;
        const temp = new Uint8ClampedArray(rowBytes * r.height);
        for (let row = 0; row < r.height; row += 1) {
          const srcOff = (r.srcY + row) * stride + r.srcX * 4;
          temp.set(this.rgba.subarray(srcOff, srcOff + rowBytes), row * rowBytes);
        }
        for (let row = 0; row < r.height; row += 1) {
          const dstOff = (r.y + row) * stride + r.x * 4;
          this.rgba.set(temp.subarray(row * rowBytes, (row + 1) * rowBytes), dstOff);
        }
      } else {
        const rowBytes = r.width * 4;
        for (let row = 0; row < r.height; row += 1) {
          const dstOff = (r.y + row) * stride + r.x * 4;
          this.rgba.set(r.raw.subarray(row * rowBytes, (row + 1) * rowBytes), dstOff);
        }
      }
    }

    this.epoch = frameEpoch;
    this.lastSeq = header.seq >>> 0;
    this.chainBroken = false;
    return { ok: true, width: this.width, height: this.height, rgba: this.rgba, seq: this.lastSeq };
  }
}

class FpsWindow {
  constructor(windowMs = 1000) {
    this.windowMs = windowMs;
    this.stamps = [];
  }

  record(nowMs) {
    this.stamps.push(nowMs);
    this.prune(nowMs);
  }

  prune(nowMs) {
    const cutoff = nowMs - this.windowMs;
    while (this.stamps.length > 0 && this.stamps[0] < cutoff) {
      this.stamps.shift();
    }
  }

  fps(nowMs) {
    this.prune(nowMs);
    return this.stamps.length;
  }

  reset() {
    this.stamps.length = 0;
  }
}

function normalizeRot(rot) {
  const r = ((Math.round(Number(rot) || 0) % 360) + 360) % 360;
  return (r === 90 || r === 180 || r === 270) ? r : 0;
}

export function createFrameSink({
  canvas = null,
  onRequestKeyframe = null,
  onCodecFailed = null,
  onFramePresented = null,
  onStats = null,
  inflate = defaultInflateDeflate,
  VideoDecoderCtor = typeof VideoDecoder === 'function' ? VideoDecoder : null,
  EncodedVideoChunkCtor = typeof EncodedVideoChunk === 'function' ? EncodedVideoChunk : null,
  createImageBitmapFn = typeof createImageBitmap === 'function' ? createImageBitmap : null,
  maxH264DecodeQueue = DEFAULT_MAX_H264_DECODE_QUEUE,
  maxConsecutiveCodecFailures = 3,
  keyframeCooldownMs = DEFAULT_KEYFRAME_REQ_COOLDOWN_MS,
  now = () => (typeof performance !== 'undefined' ? performance.now() : Date.now()),
} = {}) {
  const ctx = canvas ? canvas.getContext('2d', { alpha: false }) : null;
  const rectFb = new RectFramebuffer({ inflate });
  const arrivedWin = new FpsWindow(1000);
  const presentedWin = new FpsWindow(1000);

  let activeEpoch = 0;
  let sinkToken = 0;
  let actualCodec = 'none';
  let degradedReason = null;
  let sourceWidth = 0;
  let sourceHeight = 0;
  let rotation = 0;
  let droppedFrames = 0;
  let keyframeRequests = 0;
  let lastKeyframeReqMs = -Infinity;
  let hasPresentedFrame = false;

  // WebCodecs H.264 decoder state
  let decoder = null;
  let configuredCodec = null;
  let waitingForKeyframe = true;
  let cachedConfigBytes = null;
  let lastDecodedH264Seq = null;
  let pendingH264Chunks = [];
  let configuringPromise = null;
  let decoderGen = 0;
  let consecutiveH264Failures = 0;
  let codecFailedNotifiedEpoch = null;

  function recordH264Failure(epoch, reason, { immediate = false } = {}) {
    consecutiveH264Failures += 1;
    const threshold = Math.max(1, Number(maxConsecutiveCodecFailures) || 3);
    if (immediate || consecutiveH264Failures >= threshold) {
      closeVideoDecoder();
      degradedReason = reason || 'h264_codec_failed';
      if (codecFailedNotifiedEpoch !== (epoch >>> 0)) {
        codecFailedNotifiedEpoch = epoch >>> 0;
        if (typeof onCodecFailed === 'function') {
          onCodecFailed({ codec: 'h264-annexb', reason: degradedReason, epoch: epoch >>> 0 });
        }
      }
      emitStats();
      return true;
    }
    return false;
  }

  // Bitmap (JPEG/PNG) drop-old-keep-new state
  let bitmapInFlight = false;
  let pendingBitmap = null;

  function emitStats() {
    if (typeof onStats === 'function') {
      onStats(getStats());
    }
  }

  function requestKeyframeThrottled(epoch, reason) {
    const t = now();
    if (keyframeCooldownMs > 0 && t - lastKeyframeReqMs < keyframeCooldownMs) return false;
    lastKeyframeReqMs = t;
    keyframeRequests += 1;
    if (typeof onRequestKeyframe === 'function') {
      onRequestKeyframe({ epoch: epoch >>> 0, reason });
    }
    emitStats();
    return true;
  }

  function clearCanvas() {
    if (!canvas || !ctx) return;
    ctx.fillStyle = '#EAE8E1';
    ctx.fillRect(0, 0, canvas.width || 1, canvas.height || 1);
  }

  function closeVideoDecoder() {
    decoderGen += 1;
    configuringPromise = null;
    pendingH264Chunks = [];
    waitingForKeyframe = true;
    cachedConfigBytes = null;
    lastDecodedH264Seq = null;
    configuredCodec = null;
    if (decoder) {
      try {
        if (decoder.state !== 'closed') decoder.close();
      } catch {}
      decoder = null;
    }
  }

  function presentDimensions(w, h) {
    if (w > 0 && h > 0) {
      sourceWidth = w;
      sourceHeight = h;
      const effW = (rotation === 90 || rotation === 270) ? h : w;
      const effH = (rotation === 90 || rotation === 270) ? w : h;
      if (canvas && (canvas.width !== effW || canvas.height !== effH)) {
        canvas.width = effW;
        canvas.height = effH;
      }
    }
  }

  function drawRotatedImage(imageSource, w, h) {
    if (!ctx || !canvas) return;
    const effW = (rotation === 90 || rotation === 270) ? h : w;
    const effH = (rotation === 90 || rotation === 270) ? w : h;
    if (rotation === 0) {
      ctx.drawImage(imageSource, 0, 0, w, h);
      return;
    }
    ctx.save();
    if (rotation === 90) {
      ctx.translate(effW, 0);
      ctx.rotate(Math.PI / 2);
    } else if (rotation === 180) {
      ctx.translate(effW, effH);
      ctx.rotate(Math.PI);
    } else if (rotation === 270) {
      ctx.translate(0, effH);
      ctx.rotate(-Math.PI / 2);
    }
    ctx.drawImage(imageSource, 0, 0, w, h);
    ctx.restore();
  }

  function drawRgbaPixels(rgba, w, h) {
    if (!ctx || !canvas || typeof ImageData !== 'function') return;
    if (rotation === 0) {
      ctx.putImageData(new ImageData(rgba, w, h), 0, 0);
      return;
    }
    if (typeof document !== 'undefined') {
      const off = document.createElement('canvas');
      off.width = w;
      off.height = h;
      const octx = off.getContext('2d');
      if (octx) {
        octx.putImageData(new ImageData(rgba, w, h), 0, 0);
        drawRotatedImage(off, w, h);
      }
    }
  }

  function markPresented(header, width, height, token) {
    if (token !== sinkToken) return false;
    if (header.hasEpoch !== false && header.epoch !== null && !isEpochCurrent(activeEpoch, header.epoch)) {
      return false;
    }
    const t = now();
    presentDimensions(width, height);
    presentedWin.record(t);
    hasPresentedFrame = true;
    consecutiveH264Failures = 0;
    if (typeof onFramePresented === 'function') {
      onFramePresented({
        token,
        epoch: header.epoch === null ? activeEpoch : (header.epoch >>> 0),
        geometryRev: (header.geometryRev || 0) >>> 0,
        seq: (header.seq || 0) >>> 0,
        width: sourceWidth,
        height: sourceHeight,
        actualCodec,
      });
    }
    emitStats();
    return true;
  }

  async function ensureH264Decoder(codecProfile, gen, epoch, token) {
    const codec = codecProfile || 'avc1.640020';
    if (!VideoDecoderCtor || !EncodedVideoChunkCtor) {
      degradedReason = 'webcodecs_unavailable';
      emitStats();
      return null;
    }
    if (decoder && decoder.state === 'configured' && configuredCodec === codec) {
      return decoder;
    }
    let cfg = { codec, optimizeForLatency: true, hardwareAcceleration: 'prefer-hardware' };
    try {
      if (typeof VideoDecoderCtor.isConfigSupported === 'function') {
        const support = await VideoDecoderCtor.isConfigSupported(cfg);
        if (gen !== decoderGen || token !== sinkToken) return null;
        if (!support?.supported) {
          cfg = { codec, optimizeForLatency: true, hardwareAcceleration: 'no-preference' };
          const swSupport = await VideoDecoderCtor.isConfigSupported(cfg);
          if (gen !== decoderGen || token !== sinkToken) return null;
          if (!swSupport?.supported) {
            recordH264Failure(epoch, 'h264_config_unsupported', { immediate: true });
            return null;
          }
          degradedReason = 'software_h264_fallback';
        }
      }
    } catch {
      if (gen !== decoderGen || token !== sinkToken) return null;
      cfg = { codec, optimizeForLatency: true, hardwareAcceleration: 'no-preference' };
      degradedReason = 'software_h264_fallback';
    }
    if (gen !== decoderGen || token !== sinkToken || !isEpochCurrent(activeEpoch, epoch)) return null;

    if (!decoder || decoder.state === 'closed') {
      decoder = new VideoDecoderCtor({
        output(videoFrame) {
          try {
            if (gen !== decoderGen || token !== sinkToken || !isEpochCurrent(activeEpoch, epoch)) return;
            const w = videoFrame.displayWidth || videoFrame.codedWidth || sourceWidth;
            const h = videoFrame.displayHeight || videoFrame.codedHeight || sourceHeight;
            presentDimensions(w, h);
            drawRotatedImage(videoFrame, w, h);
            markPresented({ epoch, geometryRev: 0, seq: lastDecodedH264Seq || 0 }, w, h, token);
          } finally {
            try { videoFrame.close?.(); } catch {}
          }
        },
        error() {
          if (gen !== decoderGen || token !== sinkToken) return;
          waitingForKeyframe = true;
          lastDecodedH264Seq = null;
          pendingH264Chunks = [];
          if (!recordH264Failure(epoch, 'h264_decoder_error')) {
            requestKeyframeThrottled(epoch, 'h264_decoder_error');
          }
        },
      });
    }
    decoder.configure(cfg);
    configuredCodec = codec;
    return decoder;
  }

  function concatUint8(a, b) {
    const out = new Uint8Array(a.byteLength + b.byteLength);
    out.set(a, 0);
    out.set(b, a.byteLength);
    return out;
  }

  function handleH264Frame(frame, token) {
    const { header, payload } = frame;
    const epoch = header.epoch >>> 0;
    const seq = header.seq >>> 0;
    const baseSeq = header.baseSeq >>> 0;

    if (!VideoDecoderCtor || !EncodedVideoChunkCtor) {
      droppedFrames += 1;
      degradedReason = 'webcodecs_unavailable';
      recordH264Failure(epoch, 'webcodecs_unavailable', { immediate: true });
      return { ok: false, reason: 'webcodecs_unavailable' };
    }

    const nals = inspectAnnexBNals(payload);
    // True IDR requires NAL 5 (or explicit KEYFRAME without pure config-only NALs)
    const isConfigOnly = (nals.hasSps || nals.hasPps) && !nals.hasIdr && !nals.hasNonIdrSlice;
    const isTrueIdr = nals.hasIdr || (Boolean(header.isKeyframe) && !isConfigOnly && nals.nalTypes.length === 0);

    // 1. Pure SPS/PPS config packet: cache config & pre-configure decoder, NEVER treat as IDR!
    if (isConfigOnly) {
      cachedConfigBytes = payload.slice();
      const detected = nals.spsCodec || configuredCodec || 'avc1.640020';
      const needsCfg = !decoder || decoder.state !== 'configured' || configuredCodec !== detected;
      if (needsCfg && !configuringPromise) {
        const gen = decoderGen;
        configuringPromise = ensureH264Decoder(detected, gen, epoch, token)
          .then((dec) => {
            if (gen !== decoderGen || token !== sinkToken) return;
            configuringPromise = null;
            if (!dec || dec.state !== 'configured') return;
            // Flush ONLY if a real IDR arrived while configuring
            const queued = pendingH264Chunks.splice(0);
            const lastIdrIdx = queued.map((c) => c.isIdr).lastIndexOf(true);
            if (lastIdrIdx === -1) {
              waitingForKeyframe = true;
              return;
            }
            for (let i = lastIdrIdx; i < queued.length; i += 1) {
              dec.decode(new EncodedVideoChunkCtor({
                type: queued[i].isIdr ? 'key' : 'delta',
                timestamp: queued[i].ptsUs,
                data: queued[i].data,
              }));
              lastDecodedH264Seq = queued[i].seq;
            }
            waitingForKeyframe = false;
          })
          .catch(() => {
            if (gen !== decoderGen || token !== sinkToken) return;
            configuringPromise = null;
            waitingForKeyframe = true;
            requestKeyframeThrottled(epoch, 'h264_configure_failed');
          });
      }
      return { ok: true, configCached: true, presented: false };
    }

    // 2. True IDR keyframe
    if (isTrueIdr) {
      if (nals.hasSps || nals.hasPps) {
        cachedConfigBytes = null; // In-band config present
      }
      const chunkBytes = (!nals.hasSps && cachedConfigBytes) ? concatUint8(cachedConfigBytes, payload) : payload;
      const detected = nals.spsCodec || (cachedConfigBytes ? extractAvcCodecFromAnnexB(cachedConfigBytes) : null) || configuredCodec || 'avc1.640020';
      const needsCfg = !decoder || decoder.state !== 'configured' || configuredCodec !== detected || Boolean(configuringPromise);
      if (needsCfg) {
        pendingH264Chunks = [{ isIdr: true, seq, baseSeq, ptsUs: header.ptsUs, data: chunkBytes }];
        const gen = decoderGen;
        if (!configuringPromise) {
          configuringPromise = ensureH264Decoder(detected, gen, epoch, token)
            .then((dec) => {
              if (gen !== decoderGen || token !== sinkToken) return;
              configuringPromise = null;
              if (!dec || dec.state !== 'configured') return;
              const queued = pendingH264Chunks.splice(0);
              const lastIdrIdx = queued.map((c) => c.isIdr).lastIndexOf(true);
              if (lastIdrIdx === -1) {
                waitingForKeyframe = true;
                requestKeyframeThrottled(epoch, 'missing_keyframe_after_configure');
                return;
              }
              for (let i = lastIdrIdx; i < queued.length; i += 1) {
                dec.decode(new EncodedVideoChunkCtor({
                  type: queued[i].isIdr ? 'key' : 'delta',
                  timestamp: queued[i].ptsUs,
                  data: queued[i].data,
                }));
                lastDecodedH264Seq = queued[i].seq;
              }
              waitingForKeyframe = false;
            })
            .catch(() => {
              if (gen !== decoderGen || token !== sinkToken) return;
              configuringPromise = null;
              waitingForKeyframe = true;
              requestKeyframeThrottled(epoch, 'h264_configure_failed');
            });
        }
        return { ok: true, queued: true, presented: false };
      }

      try {
        decoder.decode(new EncodedVideoChunkCtor({
          type: 'key',
          timestamp: header.ptsUs,
          data: chunkBytes,
        }));
        waitingForKeyframe = false;
        lastDecodedH264Seq = seq;
        return { ok: true, decoded: true };
      } catch {
        droppedFrames += 1;
        waitingForKeyframe = true;
        lastDecodedH264Seq = null;
        if (!recordH264Failure(epoch, 'h264_decode_exception')) {
          requestKeyframeThrottled(epoch, 'h264_decode_exception');
        }
        return { ok: false, reason: 'h264_decode_exception' };
      }
    }

    // 3. Delta P-frame
    if (configuringPromise) {
      // Only queue a delta frame during async configure if a real IDR is already queued
      // AND reference chain continuity holds (including monotonic seq+1 when baseSeq === 0)!
      const hasQueuedIdr = pendingH264Chunks.some((c) => c.isIdr);
      const prevQueued = pendingH264Chunks[pendingH264Chunks.length - 1];
      const expectedNextQueuedSeq = prevQueued ? ((prevQueued.seq + 1) >>> 0) : null;
      const chainMatches = hasQueuedIdr && (baseSeq !== 0 ? prevQueued.seq === baseSeq : seq === expectedNextQueuedSeq);
      if (chainMatches && pendingH264Chunks.length < 48) {
        pendingH264Chunks.push({ isIdr: false, seq, baseSeq, ptsUs: header.ptsUs, data: payload });
        return { ok: true, queued: true, presented: false };
      }
      droppedFrames += 1;
      requestKeyframeThrottled(epoch, hasQueuedIdr ? 'h264_seq_gap' : 'orphan_p_frame');
      return { ok: false, reason: hasQueuedIdr ? 'h264_seq_gap' : 'waiting_for_keyframe' };
    }

    if (waitingForKeyframe || !decoder || decoder.state !== 'configured' || lastDecodedH264Seq === null) {
      droppedFrames += 1;
      requestKeyframeThrottled(epoch, 'orphan_p_frame');
      return { ok: false, reason: 'waiting_for_keyframe' };
    }

    // Continuity check: validate explicit baseSeq when non-zero, or strict monotonic seq === last + 1
    // when the encoder omits baseSeq (baseSeq === 0, e.g. scrcpy/H.264 streams).
    const expectedNextSeq = (lastDecodedH264Seq + 1) >>> 0;
    const chainContinuous = baseSeq !== 0 ? (baseSeq === lastDecodedH264Seq) : (seq === expectedNextSeq);
    if (!chainContinuous) {
      droppedFrames += 1;
      waitingForKeyframe = true;
      lastDecodedH264Seq = null;
      requestKeyframeThrottled(epoch, 'h264_seq_gap');
      return { ok: false, reason: 'h264_seq_gap' };
    }

    if (maxH264DecodeQueue > 0 && Number(decoder.decodeQueueSize || 0) > maxH264DecodeQueue) {
      droppedFrames += 1;
      waitingForKeyframe = true;
      lastDecodedH264Seq = null;
      requestKeyframeThrottled(epoch, 'decode_backpressure');
      return { ok: false, reason: 'decode_backpressure' };
    }

    try {
      decoder.decode(new EncodedVideoChunkCtor({
        type: 'delta',
        timestamp: header.ptsUs,
        data: payload,
      }));
      lastDecodedH264Seq = seq;
      return { ok: true, decoded: true };
    } catch {
      droppedFrames += 1;
      waitingForKeyframe = true;
      lastDecodedH264Seq = null;
      requestKeyframeThrottled(epoch, 'h264_decode_exception');
      return { ok: false, reason: 'h264_decode_exception' };
    }
  }

  async function handleBitmapFrame(frame, token) {
    if (!createImageBitmapFn || typeof Blob !== 'function') {
      droppedFrames += 1;
      return { ok: false, reason: 'image_bitmap_unavailable' };
    }
    if (bitmapInFlight) {
      pendingBitmap = { frame, token };
      droppedFrames += 1;
      return { ok: true, coalesced: true, presented: false };
    }
    bitmapInFlight = true;
    let current = { frame, token };
    let presentedAny = false;
    try {
      while (current) {
        const { frame: next, token: nextToken } = current;
        current = null;
        if (nextToken !== sinkToken) break;
        if (next.header.hasEpoch !== false && next.header.epoch !== null && !isEpochCurrent(activeEpoch, next.header.epoch)) {
          break;
        }
        const mime = next.header.kind === 'jpeg' ? 'image/jpeg' : 'image/png';
        const blob = new Blob([next.payload], { type: mime });
        const bmp = await createImageBitmapFn(blob);
        try {
          if (
            nextToken === sinkToken
            && (next.header.hasEpoch === false || next.header.epoch === null || isEpochCurrent(activeEpoch, next.header.epoch))
          ) {
            presentDimensions(bmp.width, bmp.height);
            drawRotatedImage(bmp, bmp.width, bmp.height);
            if (markPresented(next.header, bmp.width, bmp.height, nextToken)) {
              presentedAny = true;
            }
          }
        } finally {
          bmp.close?.();
        }
        if (pendingBitmap) {
          current = pendingBitmap;
          pendingBitmap = null;
        }
      }
      return { ok: presentedAny, presented: presentedAny };
    } finally {
      bitmapInFlight = false;
      if (pendingBitmap) {
        const trailing = pendingBitmap;
        pendingBitmap = null;
        if (trailing.token === sinkToken) {
          void handleBitmapFrame(trailing.frame, trailing.token);
        }
      }
    }
  }

  async function handleRectV1Frame(frame, token) {
    const res = await rectFb.applyFrame(frame);
    if (token !== sinkToken || !isEpochCurrent(activeEpoch, frame.header.epoch)) {
      return { ok: false, reason: 'stale_after_rect_apply' };
    }
    if (!res.ok) {
      droppedFrames += 1;
      if (res.needsFullFrame) {
        requestKeyframeThrottled(frame.header.epoch, res.reason);
      }
      return res;
    }
    presentDimensions(res.width, res.height);
    drawRgbaPixels(res.rgba, res.width, res.height);
    const presented = markPresented(frame.header, res.width, res.height, token);
    return { ...res, ok: presented, presented };
  }

  function handleRgbaRawFrame(frame, token) {
    const { header, payload } = frame;
    const w = frame.width || sourceWidth;
    const h = frame.height || sourceHeight;
    if (!w || !h || payload.byteLength < w * h * 4) {
      droppedFrames += 1;
      return { ok: false, reason: 'rgba_size_mismatch' };
    }
    presentDimensions(w, h);
    const clamped = new Uint8ClampedArray(payload.buffer, payload.byteOffset, w * h * 4);
    drawRgbaPixels(clamped, w, h);
    const presented = markPresented(header, w, h, token);
    return { ok: presented, presented };
  }

  function getStats() {
    const t = now();
    return {
      token: sinkToken,
      epoch: activeEpoch,
      actualCodec,
      degradedReason,
      sourceWidth,
      sourceHeight,
      rotation,
      arrivedFps: arrivedWin.fps(t),
      presentedFps: presentedWin.fps(t),
      droppedFrames,
      keyframeRequests,
      hasPresentedFrame,
      decodeQueueSize: Number(decoder?.decodeQueueSize || 0),
      waitingForKeyframe,
      lastDecodedH264Seq,
      lastRectSeq: rectFb.lastSeq,
    };
  }

  return {
    getStats,
    getRectFramebuffer: () => rectFb,

    setCodecMetadata({ codec, reason = null, width = 0, height = 0, rotation: nextRot = undefined } = {}) {
      if (codec) actualCodec = codec;
      degradedReason = reason;
      if (nextRot !== undefined) rotation = normalizeRot(nextRot);
      if (width > 0 && height > 0) {
        sourceWidth = width;
        sourceHeight = height;
      }
      emitStats();
    },

    invalidateInFlight() {
      // Called on lost/closed so pending async ImageBitmap / Deflate / VideoDecoder callbacks
      // can NEVER present stale frames or resurrect input after disconnect.
      sinkToken += 1;
      pendingBitmap = null;
      rectFb.resetGen += 1;
      consecutiveH264Failures = 0;
      codecFailedNotifiedEpoch = null;
      closeVideoDecoder();
      emitStats();
    },

    resetForTargetSwitch(nextEpoch = 0, { clearDisplay = true } = {}) {
      sinkToken += 1;
      consecutiveH264Failures = 0;
      codecFailedNotifiedEpoch = null;
      activeEpoch = nextEpoch >>> 0;
      lastKeyframeReqMs = -Infinity; // Never let old target's cooldown suppress new target's recovery!
      closeVideoDecoder();
      rectFb.reset(activeEpoch);
      pendingBitmap = null;
      arrivedWin.reset();
      presentedWin.reset();
      sourceWidth = 0;
      sourceHeight = 0;
      rotation = 0;
      degradedReason = null;
      if (clearDisplay) {
        hasPresentedFrame = false;
        clearCanvas();
      }
      emitStats();
    },

    async pushFrame(frame) {
      if (!frame || !frame.header) return { ok: false, reason: 'invalid_frame' };
      const token = sinkToken;
      if (frame.header.hasEpoch !== false && frame.header.epoch !== null && !isEpochCurrent(activeEpoch, frame.header.epoch)) {
        droppedFrames += 1;
        return { ok: false, reason: 'stale_epoch' };
      }
      arrivedWin.record(now());
      actualCodec = frame.header.kind;

      switch (frame.header.kind) {
        case 'h264-annexb':
          return handleH264Frame(frame, token);
        case 'rect-v1':
          return handleRectV1Frame(frame, token);
        case 'jpeg':
        case 'png':
          return handleBitmapFrame(frame, token);
        case 'rgba-raw':
          return handleRgbaRawFrame(frame, token);
        default:
          droppedFrames += 1;
          return { ok: false, reason: `unsupported_kind:${frame.header.kind}` };
      }
    },

    dispose() {
      sinkToken += 1;
      closeVideoDecoder();
      rectFb.reset(null);
      pendingBitmap = null;
    },
  };
}
