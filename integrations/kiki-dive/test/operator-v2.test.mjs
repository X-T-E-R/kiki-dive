import test from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { mkdtemp, mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { deflateSync } from 'node:zlib';

import { register } from '../entry.mjs';
import { definitions, normalizeDiveSettings, validateDiveRunArgs, validateOperatorControlArgs } from '../lib/definitions.mjs';
import { operatorRunRequiresAutoLaunch } from '../lib/dive-cli.mjs';
import { createNativeDeviceIpcTransport } from '../lib/device-ipc-transport.mjs';
import { createDeviceRuntimeAdapter } from '../lib/device-runtime-adapter.mjs';
import { createDiveService } from '../lib/dive-service.mjs';
import { buildOperatorMcpArgs } from '../lib/operator-mcp-client.mjs';
import { createCuaProviderServer } from '../lib/provider-bus.mjs';
import { createDiveSlotHandlers } from '../lib/slots.mjs';

const TEST_DIR = path.dirname(fileURLToPath(import.meta.url));
const PLUGIN_ROOT = path.resolve(TEST_DIR, '..');
const REAL_RUST_CUA_CANDIDATES = [
  process.env.KIKI_DIVE_REAL_RUST_CUA_BIN || '',
  'C:/Programs/AI/RustCUA/workspace/target/debug/rust-cua.exe',
  path.resolve(PLUGIN_ROOT, '../../target/debug', process.platform === 'win32' ? 'rust-cua.exe' : 'rust-cua'),
].filter(Boolean);
const REAL_RUST_CUA_RELEASE_CANDIDATES = [
  process.env.KIKI_DIVE_REAL_RUST_CUA_RELEASE_BIN || '',
  'C:/Programs/AI/RustCUA/workspace/target/release/rust-cua.exe',
  path.resolve(PLUGIN_ROOT, '../../target/release', process.platform === 'win32' ? 'rust-cua.exe' : 'rust-cua'),
].filter(Boolean);

function makeMinimalPng(width = 32, height = 24) {
  const crcTable = new Uint32Array(256);
  for (let n = 0; n < 256; n += 1) {
    let c = n;
    for (let k = 0; k < 8; k += 1) {
      c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    }
    crcTable[n] = c >>> 0;
  }
  const crc32 = (buf) => {
    let c = 0xffffffff;
    for (let i = 0; i < buf.length; i += 1) {
      c = crcTable[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
    }
    return (c ^ 0xffffffff) >>> 0;
  };
  const chunk = (type, data) => {
    const typeBuf = Buffer.from(type, 'ascii');
    const lenBuf = Buffer.alloc(4);
    lenBuf.writeUInt32BE(data.length, 0);
    const crcBuf = Buffer.alloc(4);
    crcBuf.writeUInt32BE(crc32(Buffer.concat([typeBuf, data])), 0);
    return Buffer.concat([lenBuf, typeBuf, data, crcBuf]);
  };
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8;
  ihdr[9] = 6;
  const rows = Buffer.alloc((width * 4 + 1) * height, 0x70);
  for (let y = 0; y < height; y += 1) rows[y * (width * 4 + 1)] = 0;
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk('IHDR', ihdr),
    chunk('IDAT', deflateSync(rows)),
    chunk('IEND', Buffer.alloc(0)),
  ]);
}

const SAMPLE_PNG_BUF = makeMinimalPng();
const SAMPLE_PNG_BASE64 = SAMPLE_PNG_BUF.toString('base64');

async function makeIsolatedTmpDir(prefix) {
  return mkdtemp(path.join(os.tmpdir(), `kiki-dive-v2-${prefix}-`));
}

function hasAnyDollarRef(obj) {
  if (!obj || typeof obj !== 'object') return false;
  if (Array.isArray(obj)) return obj.some(hasAnyDollarRef);
  if ('$ref' in obj) return true;
  return Object.values(obj).some(hasAnyDollarRef);
}

function createFakeLocalDriver() {
  const clicks = [];
  return {
    clicks,
    async listMonitors() {
      return {
        monitors: [{
          id: 'local:monitor-0',
          label: 'Primary Monitor',
          primary: true,
          bounds: { x: 0, y: 0, width: 1920, height: 1080 },
          scaleFactor: 1,
        }],
        virtualScreen: { x: 0, y: 0, width: 1920, height: 1080 },
        cursor: { x: 240, y: 180 },
      };
    },
    async capture() {
      return {
        imageBase64: SAMPLE_PNG_BASE64,
        imageSize: { width: 32, height: 24 },
        logicalSize: { width: 1920, height: 1080 },
        targetOrigin: { x: 0, y: 0 },
        cursor: { x: 240, y: 180 },
        foregroundWindow: { hwnd: '0x100', title: 'Workspace', processName: 'app.exe', pid: 1000, dpi: 96, isElevated: false },
        accessibility: [],
      };
    },
    async mouseClick(pt) {
      clicks.push(pt);
      return { ok: true };
    },
    async listWindows() { return { windows: [] }; },
    async releaseAllInputs() { return { ok: true }; },
    async dispose() {},
  };
}

function makeFakeV2CliSource() {
  return `
import fs from 'node:fs';
import crypto from 'node:crypto';

const statePath = process.env.FAKE_OP_V2_STATE;

function loadState() {
  return JSON.parse(fs.readFileSync(statePath, 'utf8'));
}
function saveState(st) {
  fs.writeFileSync(statePath, JSON.stringify(st, null, 2), 'utf8');
}
function readStdin() {
  return new Promise((resolve) => {
    const chunks = [];
    process.stdin.on('data', (c) => chunks.push(c));
    process.stdin.on('end', () => resolve(Buffer.concat(chunks).toString('utf8')));
  });
}
function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}
function makeV2Receipt(taskId, sessionId, overrides = {}) {
  return {
    schema_version: 2,
    task_id: taskId,
    session_id: sessionId,
    engine: 'byok',
    targets: [{ target: 'phone:SER-A', kind: 'phone', mode: 'read_only' }],
    rev: 1,
    status: 'completed',
    completed: true,
    verified: true,
    summary: '已核对手机回单编号 #8841。',
    verification_evidence: [{
      criterion_id: 'r',
      target: 'phone:SER-A',
      kind: 'text_contains',
      result: 'matched',
      observed: 'Receipt #8841',
      observation_id: '101',
      at_ms: 1800000000100,
      artifact_id: 'art-png-1',
    }],
    blocker: null,
    artifacts: [{ artifact_id: 'art-png-1', kind: 'screenshot', target: 'phone:SER-A', path: 'art-png-1.png', mime: 'image/png' }],
    side_finds: [],
    actions_planned: 1,
    actions_executed: 1,
    cost_micro_usd: 420,
    elapsed_ms: 120,
    warnings: [],
    binding: {
      requested: { engine: 'byok', provider: 'vision-lab', model: 'reader', reasoning_effort: 'high' },
      resolved: { engine: 'byok', provider: 'vision-lab', model: 'reader', reasoning_effort: 'high' },
      wire: { engine: 'byok', provider: 'vision-lab', model: 'reader', reasoning_effort: 'high' },
      confirmed: { provider: 'vision-lab', model: 'reader', reasoning_effort: 'high' },
      adjustments: [],
      context_fidelity: 'full',
    },
    action_deliveries: [],
    has_unknown_delivery: false,
    ...overrides,
  };
}

function resourcesForContract(contract) {
  if (!contract || contract.target === null) return [];
  const access = contract.mode === 'observe' ? 'passive_read' : 'write';
  const target = contract.target || 'local:desktop';
  const lower = target.toLowerCase();
  if (lower.startsWith('local:') || lower.startsWith('display:')) {
    return [{ key: { kind: 'local' }, access }];
  }
  if (lower.startsWith('phone:')) {
    return [{ key: { kind: 'phone', id: target.slice(6) }, access }];
  }
  const rem = lower.startsWith('remote:') ? target.slice(7) : target;
  return [{ key: { kind: 'remote', id: rem }, access }];
}

async function main() {
  const argv = process.argv.slice(2);
  const state = loadState();
  const mode = state.mode || 'v2';

  // Legacy CLI binary that rejects v2 flags/subcommands
  if (mode === 'old_cli_binary') {
    state.calls.push({ kind: 'old_cli', argv });
    saveState(state);
    if (argv.includes('daemon') && argv.includes('status')) {
      process.exit(3);
    }
    if (argv.includes('control')) {
      process.stderr.write("error: unrecognized subcommand 'control'\\n");
      process.exit(2);
    }
    if (argv.includes('--stdin')) {
      process.stderr.write("error: unexpected argument '--stdin' found\\n");
      process.exit(2);
    }
    if (argv.includes('--active')) {
      process.stderr.write("error: unexpected argument '--active' found\\n");
      process.exit(2);
    }
    process.stderr.write('unexpected fallback call!\\n');
    process.exit(9);
  }

  if (mode === 'v1_daemon_only') {
    state.calls.push({ kind: 'v1_daemon_business', argv });
    saveState(state);
    process.stdout.write(JSON.stringify({
      ok: false,
      error: 'operator_v2_unsupported',
      detail: 'connected resident service does not advertise Operator protocol v2',
      admitted: false,
    }) + '\\n');
    process.exit(4);
  }

  // Daemon status probe (must NOT be called by Operator v2 after removing redundant +42.8ms gate)
  const daemonIdx = argv.indexOf('daemon');
  if (daemonIdx >= 0 && argv[daemonIdx + 1] === 'status') {
    state.calls.push({ kind: 'daemon_status', argv });
    saveState(state);
    process.stdout.write(JSON.stringify({
      status: {
        operator_version: 1,
        operator_versions: [1, 2],
        operator_capabilities: ['discover', 'sessions', 'queue_steer', 'chunked_artifacts', 'wait'],
        session: { state: 'ready' },
      },
    }) + '\\n');
    process.exit(0);
  }

  const opIdx = argv.indexOf('operator');
  if (opIdx < 0) {
    state.calls.push({ kind: 'legacy_non_operator', argv });
    saveState(state);
    process.exit(2);
  }
  const sub = argv[opIdx + 1];

  if (sub === 'run') {
    const raw = await readStdin();
    const req = JSON.parse(raw);
    state.calls.push({ kind: 'operator_run_v2', argv, req });

    if (req.message) {
      const sess = state.sessions[req.session_id];
      if (!sess) {
        saveState(state);
        process.stdout.write(JSON.stringify({
          ok: false,
          error: 'session_not_found',
          detail: 'Unknown session_id',
          admitted: false,
        }) + '\\n');
        process.exit(5);
      }
      if (req.reply_to) {
        if (!sess.pending_input || sess.pending_input.pending_id !== req.reply_to) {
          saveState(state);
          process.stdout.write(JSON.stringify({
            ok: false,
            error: 'stale_reply_to',
            detail: 'reply_to does not match current pending_id',
            admitted: false,
          }) + '\\n');
          process.exit(5);
        }
        sess.pending_input = null;
        sess.state = 'running';
        const taskId = req.task_id || crypto.randomUUID();
        sess.active_task_id = taskId;
        sess.head_task_id = taskId;
        state.tasks[taskId] = {
          task_id: taskId,
          session_id: sess.session_id,
          state: 'running',
          rev: 2,
          last_seq: 1,
          receipt: makeV2Receipt(taskId, sess.session_id, { summary: '已根据回复继续完成。' }),
        };
        saveState(state);
        process.stdout.write(JSON.stringify({
          session_id: sess.session_id,
          task_id: taskId,
          submission_id: req.submission_id,
          disposition: 'started',
          delivery: 'applied',
          state: 'running',
          rev: 2,
          resources: sess.resources || [],
          task_view: {
            task_id: taskId,
            state: 'running',
            rev: 2,
            events: [{ seq: 1, timestamp_ms: Date.now(), message: 'resumed_from_reply' }],
            next_cursor: 1,
            last_seq: 1,
            gap: false,
            receipt: null,
          },
        }) + '\\n');
        process.exit(0);
      }

      const deliveryMode = req.delivery_mode || 'queue';
      if (deliveryMode === 'steer') {
        const targetTaskId = req.expected_task_id || sess.active_task_id;
        saveState(state);
        process.stdout.write(JSON.stringify({
          session_id: sess.session_id,
          task_id: targetTaskId,
          submission_id: req.submission_id,
          disposition: 'steered',
          delivery: 'forwarded',
          state: 'running',
          rev: 2,
          resources: sess.resources || [],
        }) + '\\n');
        process.exit(0);
      }

      // Default queue
      const queuedTaskId = req.task_id || crypto.randomUUID();
      sess.queued_count = (sess.queued_count || 0) + 1;
      sess.queued = sess.queued || [];
      sess.queued.push({
        task_id: queuedTaskId,
        submission_id: req.submission_id,
        goal: req.message,
        mode: 'read_only',
        position: sess.queued_count,
        created_at_ms: Date.now(),
      });
      state.tasks[queuedTaskId] = {
        task_id: queuedTaskId,
        session_id: sess.session_id,
        state: 'running',
        queued: true,
        rev: 1,
        last_seq: 0,
        resources: sess.resources || [],
        receipt: null,
      };
      state.submissions[req.submission_id] = {
        submission_id: req.submission_id,
        session_id: sess.session_id,
        task_id: queuedTaskId,
        delivery_mode: 'queue',
        disposition: 'queued',
        delivery: 'stored',
        rev: 1,
        created_at_ms: Date.now(),
      };
      saveState(state);
      process.stdout.write(JSON.stringify({
        session_id: sess.session_id,
        task_id: queuedTaskId,
        submission_id: req.submission_id,
        disposition: 'queued',
        delivery: 'stored',
        state: 'running',
        rev: 1,
        queue_position: sess.queued_count,
        resources: sess.resources || [],
      }) + '\\n');
      process.exit(0);
    }

    // Contract run (new session, session+contract, or handoff_from+contract)
    const contract = req.contract;
    const sessionId = req.session_id || crypto.randomUUID();
    const taskId = req.task_id || crypto.randomUUID();
    const resources = resourcesForContract(contract);
    const engine = contract.engine === 'skydive' ? 'skydive' : 'byok';
    const provider = contract.provider || (engine === 'byok' ? 'vision-lab' : null);
    const model = contract.model || (engine === 'skydive' ? 'sd-fast' : 'reader');
    const targetSummary = contract.target === null
      ? 'pure_tools'
      : (contract.target || (contract.surfaces ? 'split' : 'local:desktop'));

    state.sessions[sessionId] = {
      session_id: sessionId,
      state: 'running',
      engine,
      provider,
      model,
      reasoning_effort: contract.reasoning_effort || null,
      target_summary: targetSummary,
      head_task_id: taskId,
      active_task_id: taskId,
      pending_input: null,
      queued_count: 0,
      queued: [],
      last_activity_ms: Date.now(),
      last_summary: contract.goal,
      resources,
    };
    state.tasks[taskId] = {
      task_id: taskId,
      session_id: sessionId,
      state: 'running',
      rev: 1,
      last_seq: 1,
      resources,
      receipt: makeV2Receipt(taskId, sessionId, {
        engine,
        summary: req.handoff_from ? ('已交接自 ' + req.handoff_from) : ('已完成: ' + contract.goal),
      }),
    };
    state.submissions[req.submission_id] = {
      submission_id: req.submission_id,
      session_id: sessionId,
      task_id: taskId,
      delivery_mode: 'queue',
      disposition: 'started',
      delivery: 'applied',
      rev: 1,
      created_at_ms: Date.now(),
    };
    saveState(state);

    process.stdout.write(JSON.stringify({
      session_id: sessionId,
      task_id: taskId,
      submission_id: req.submission_id,
      disposition: 'started',
      delivery: 'applied',
      state: 'running',
      rev: 1,
      binding: {
        requested: { engine: contract.engine || 'auto', provider, model, reasoning_effort: contract.reasoning_effort || null },
        resolved: { engine, provider, model, reasoning_effort: contract.reasoning_effort || null },
        wire: { engine, provider, model, reasoning_effort: contract.reasoning_effort || null },
        adjustments: [],
        context_fidelity: req.handoff_from ? 'summary' : 'full',
      },
      resources,
      task_view: {
        task_id: taskId,
        state: 'running',
        rev: 1,
        events: [{ seq: 1, timestamp_ms: Date.now(), message: 'started' }],
        next_cursor: 1,
        last_seq: 1,
        gap: false,
        receipt: null,
        resources,
      },
    }) + '\\n');
    process.exit(0);
  }

  if (sub === 'status') {
    if (argv.includes('--active')) {
      state.calls.push({ kind: 'operator_status_active', argv });
      saveState(state);
      const active = Object.values(state.sessions)
        .filter((s) => s.state !== 'idle')
        .map(({ resources, ...rest }) => rest);
      // Mirror Rust skip_serializing_if = Vec::is_empty when empty
      process.stdout.write(JSON.stringify(active.length > 0 ? { active_sessions: active } : {}) + '\\n');
      process.exit(0);
    }

    const taskId = argv[opIdx + 2];
    const follow = argv.includes('--follow');
    state.calls.push({ kind: follow ? 'operator_follow' : 'operator_status_v1', argv, taskId });
    saveState(state);
    const task = state.tasks[taskId];
    if (!task) {
      process.stdout.write(JSON.stringify({ ok: false, error: 'unknown_task', detail: 'Task not found', task_id: taskId }) + '\\n');
      process.exit(5);
    }
    if (follow) {
      task.state = 'finished';
      const sess = state.sessions[task.session_id];
      if (sess) sess.state = 'idle';
      saveState(state);
      process.stdout.write(JSON.stringify({
        task_id: taskId,
        state: 'finished',
        rev: task.rev,
        events: [{ seq: 2, timestamp_ms: Date.now(), message: 'done' }],
        next_cursor: 2,
        last_seq: 2,
        gap: false,
        receipt: task.receipt,
      }) + '\\n');
      process.exit(0);
    }
    process.stdout.write(JSON.stringify({
      task_id: taskId,
      state: task.state,
      rev: task.rev,
      events: [],
      next_cursor: task.last_seq,
      last_seq: task.last_seq,
      gap: false,
      receipt: task.state === 'finished' ? task.receipt : null,
    }) + '\\n');
    process.exit(0);
  }

  if (sub === 'control') {
    const raw = await readStdin();
    const ctrl = JSON.parse(raw);
    state.calls.push({ kind: 'operator_control_v2', op: ctrl.op, ctrl });
    saveState(state);

    if (ctrl.op === 'discover') {
      const resp = {
        protocol_version: 1,
        supported_versions: [1, 2],
        scope: ctrl.scope || 'summary',
        engines: [
          { engine: 'byok', available: true, default_provider: 'vision-lab', default_model: 'reader', default_reasoning_effort: 'high', model_list_complete: true },
          { engine: 'skydive', available: true, default_model: 'sd-fast', default_reasoning_effort: 'medium', model_list_complete: false },
        ],
        ...(ctrl.scope === 'models' ? {
          models: [{ engine: 'byok', provider: 'vision-lab', model: 'reader', status: 'configured', credential_present: true, supports_vision: true, has_tariff: true, default_reasoning_effort: 'high', sources: ['config'] }],
        } : {}),
        ...(ctrl.scope === 'targets' ? {
          targets: [
            { id: 'local:primary', kind: 'local_desktop', display_name: 'Primary', supported: true, available: true, enabled: true, engines: ['byok', 'skydive'], verifiable_predicates: ['window_title_eq', 'window_present', 'ax_value_eq', 'ax_present', 'text_contains'], can_parallel: false, can_screenshot: true, resource_key: 'local' },
            { id: 'phone:SER-A', kind: 'phone', display_name: 'Phone A', supported: true, available: true, enabled: true, engines: ['byok', 'skydive'], verifiable_predicates: ['text_contains'], can_parallel: true, can_screenshot: true, resource_key: 'phone:SER-A' },
          ],
        } : {}),
        ...(ctrl.scope === 'tools' ? {
          tools: [{ id: 'workspace', group: 'workspace', display_name: 'Workspace', supported: true, available: true, enabled: true, engines: ['byok'] }],
        } : {}),
        ...(ctrl.scope === 'schema' ? {
          schema: { topic: ctrl.topic || 'contract', fields: ['schema_version', 'goal', 'mode', 'acceptance_criteria'] },
        } : {}),
      };
      process.stdout.write(JSON.stringify(resp) + '\\n');
      process.exit(0);
    }

    if (ctrl.op === 'list') {
      const sessions = Object.values(state.sessions).map(({ resources, ...rest }) => rest);
      process.stdout.write(JSON.stringify({
        sessions: ctrl.limit ? sessions.slice(0, ctrl.limit) : sessions,
        has_more: false,
        total: sessions.length,
      }) + '\\n');
      process.exit(0);
    }

    if (ctrl.op === 'status') {
      if (ctrl.active) {
        const active = Object.values(state.sessions)
          .filter((s) => s.state !== 'idle')
          .map(({ resources, ...rest }) => rest);
        process.stdout.write(JSON.stringify(active.length > 0 ? { active_sessions: active } : {}) + '\\n');
        process.exit(0);
      }
      if (ctrl.submission_id) {
        const rec = state.submissions[ctrl.submission_id];
        if (!rec) {
          process.stdout.write(JSON.stringify({ ok: false, error: 'unknown_task', detail: 'Submission not found', admitted: false }) + '\\n');
          process.exit(5);
        }
        process.stdout.write(JSON.stringify({ submission: rec }) + '\\n');
        process.exit(0);
      }
      if (ctrl.session_id) {
        const sess = state.sessions[ctrl.session_id];
        if (!sess) {
          process.stdout.write(JSON.stringify({ ok: false, error: 'session_not_found', detail: 'Session not found', admitted: false }) + '\\n');
          process.exit(5);
        }
        const { resources, ...cleanSess } = sess;
        process.stdout.write(JSON.stringify({ session: cleanSess }) + '\\n');
        process.exit(0);
      }
      const task = state.tasks[ctrl.task_id];
      if (!task) {
        process.stdout.write(JSON.stringify({ ok: false, error: 'unknown_task', detail: 'Task not found', task_id: ctrl.task_id, admitted: false }) + '\\n');
        process.exit(5);
      }
      const parentSess = state.sessions[task.session_id];
      const cleanParentSess = parentSess ? (({ resources: _r, ...rest }) => rest)(parentSess) : undefined;
      process.stdout.write(JSON.stringify({
        ...(cleanParentSess ? { session: cleanParentSess } : {}),
        task: {
          task_id: task.task_id,
          state: task.state,
          rev: task.rev,
          events: [],
          next_cursor: task.last_seq,
          last_seq: task.last_seq,
          gap: false,
          receipt: task.state === 'finished' ? task.receipt : null,
          resources: task.resources || [],
        },
      }) + '\\n');
      process.exit(0);
    }

    if (ctrl.op === 'inspect') {
      const sid = ctrl.session_id || (state.tasks[ctrl.task_id]?.session_id);
      if (!sid) {
        process.stdout.write(JSON.stringify({ ok: false, error: 'session_not_found', detail: 'Unknown inspect target', admitted: false }) + '\\n');
        process.exit(5);
      }
      process.stdout.write(JSON.stringify({
        session_id: sid,
        ...(ctrl.task_id ? { task_id: ctrl.task_id } : {}),
        events: [{
          seq: 1,
          session_id: sid,
          task_id: ctrl.task_id || state.sessions[sid]?.head_task_id || sid,
          rev: 1,
          kind: 'step',
          timestamp_ms: 1800000000050,
          summary: 'Checked inbox receipt',
          artifact_ids: ['art-png-1'],
        }],
        next_cursor: 'seq:1',
        has_more: false,
        coverage: { earliest_seq: 1, latest_seq: 1, gap: false, store_epoch: 1 },
      }) + '\\n');
      process.exit(0);
    }

    if (ctrl.op === 'artifact') {
      const art = state.artifacts[ctrl.artifact_id];
      if (!art) {
        process.stdout.write(JSON.stringify({ ok: false, error: 'artifact_not_found', detail: 'Artifact missing', admitted: false }) + '\\n');
        process.exit(5);
      }
      const rawBuf = Buffer.from(art.base64, 'base64');
      const offset = ctrl.offset || 0;
      const len = ctrl.length || rawBuf.length;
      const slice = rawBuf.subarray(offset, Math.min(rawBuf.length, offset + len));
      const nextOffset = offset + slice.length;
      const eof = nextOffset >= rawBuf.length;
      const sha256 = crypto.createHash('sha256').update(rawBuf).digest('hex');
      process.stdout.write(JSON.stringify({
        task_id: ctrl.task_id,
        artifact_id: ctrl.artifact_id,
        mime: art.mime,
        size: rawBuf.length,
        offset,
        next_offset: nextOffset,
        eof,
        sha256,
        data_base64: slice.toString('base64'),
      }) + '\\n');
      process.exit(0);
    }

    if (ctrl.op === 'wait') {
      if (state.slowWaitMs && state.slowWaitMs > 0) {
        await sleep(state.slowWaitMs);
      }
      const ready = [];
      const pending = [];
      for (const tid of ctrl.tasks) {
        const t = state.tasks[tid];
        if (!t) continue;
        const item = {
          task_id: tid,
          session_id: t.session_id,
          state: t.state,
          session_state: state.sessions[t.session_id]?.state || 'running',
          ...(t.state === 'finished' ? { receipt: t.receipt } : {}),
        };
        if (t.state === 'finished') ready.push(item);
        else pending.push(item);
      }
      process.stdout.write(JSON.stringify({
        ready,
        pending,
        timed_out: ready.length === 0,
      }) + '\\n');
      process.exit(0);
    }

    if (ctrl.op === 'cancel') {
      state.cancelCalls.push(ctrl.task_id);
      const task = state.tasks[ctrl.task_id];
      if (!task) {
        saveState(state);
        process.stdout.write(JSON.stringify({ ok: false, error: 'unknown_task', detail: 'Task not found', task_id: ctrl.task_id, admitted: false }) + '\\n');
        process.exit(5);
      }
      task.state = 'finished';
      const sess = state.sessions[task.session_id];
      const frozen = [];
      if (sess) {
        if (task.queued) {
          sess.queued = (sess.queued || []).filter((q) => q.task_id !== task.task_id);
          sess.queued_count = sess.queued.length;
        } else {
          for (const q of (sess.queued || [])) frozen.push(q.task_id);
          sess.queued = [];
          sess.queued_count = 0;
          sess.state = 'idle';
        }
      }
      task.receipt = makeV2Receipt(task.task_id, task.session_id, {
        status: 'cancelled',
        completed: false,
        verified: false,
        summary: '任务已定向取消。',
        verification_evidence: [],
        blocker: {
          code: 'caller_cancelled',
          detail: 'Cancelled via v2 control.',
          next_step: 'Start a new turn if needed.',
          screenshot_path: null,
        },
      });
      saveState(state);
      process.stdout.write(JSON.stringify({
        task_id: task.task_id,
        session_id: task.session_id,
        state: 'finished',
        frozen_queued_tasks: frozen,
        receipt: task.receipt,
      }) + '\\n');
      process.exit(0);
    }
  }

  process.exit(2);
}

main();
`;
}

async function setupFakeV2Fixture(workDir, initialState = {}) {
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const cliName = process.platform === 'win32' ? 'kikidive.exe' : 'kikidive';
  const fakeBinPath = path.join(binDir, cliName);
  await writeFile(fakeBinPath, '', 'utf8');

  const scriptPath = path.join(workDir, 'fake-operator-v2-cli.mjs');
  const statePath = path.join(workDir, 'fake-op-v2-state.json');
  await writeFile(scriptPath, makeFakeV2CliSource(), 'utf8');
  await writeFile(statePath, JSON.stringify({
    mode: 'v2',
    slowWaitMs: 0,
    calls: [],
    cancelCalls: [],
    sessions: {},
    tasks: {},
    submissions: {},
    artifacts: {
      'art-png-1': { mime: 'image/png', base64: SAMPLE_PNG_BASE64 },
      'art-txt-1': { mime: 'text/plain', base64: Buffer.from('0123456789ABCDEF-SECOND-HALF', 'utf8').toString('base64') },
    },
    ...initialState,
  }, null, 2), 'utf8');

  const spawned = [];
  const cliSpawnProcess = (exe, args, opts) => {
    spawned.push({ exe, args });
    if (exe === 'taskkill') {
      throw new Error('BUG: Operator v2 CLI must NEVER invoke taskkill!');
    }
    return spawn(process.execPath, [scriptPath, ...args], {
      ...opts,
      shell: false,
      env: { ...opts?.env, FAKE_OP_V2_STATE: statePath },
    });
  };

  return {
    binDir,
    fakeBinPath,
    spawned,
    async readState() {
      return JSON.parse(await readFile(statePath, 'utf8'));
    },
    async updateState(mutator) {
      const st = JSON.parse(await readFile(statePath, 'utf8'));
      mutator(st);
      await writeFile(statePath, JSON.stringify(st, null, 2), 'utf8');
    },
    cliSpawnProcess,
  };
}

function makeV2Contract(overrides = {}) {
  return {
    schema_version: 2,
    engine: 'byok',
    provider: 'vision-lab',
    model: 'reader',
    reasoning_effort: 'high',
    target: 'phone:SER-A',
    goal: '查收件箱最近一张回单',
    mode: 'read_only',
    acceptance_criteria: [{
      id: 'r',
      description: '回单编号及时间',
      check: { kind: 'text_contains', text: 'Receipt' },
      wait_for: {
        check: { kind: 'text_contains', text: 'Receipt' },
        timeout_ms: 5000,
        poll_interval_ms: 250,
        stable_samples: 2,
      },
    }],
    ...overrides,
  };
}

test('1. Compact 6-tool surface, slim expanded parameters bytes (<4KB vs 6017B v1), zero $ref, v2 validator rules & zero enterprise gates', async () => {
  const registeredDefs = [];
  register({
    registerTool(def) {
      registeredDefs.push(def);
    },
  });

  assert.equal(registeredDefs.length, 6);
  const diveRunDef = registeredDefs.find((d) => d.name === 'dive_run');
  const diveControlDef = registeredDefs.find((d) => d.name === 'dive_control');
  assert.equal(hasAnyDollarRef(diveRunDef.parameters), false);
  assert.equal(hasAnyDollarRef(diveControlDef.parameters), false);

  const runBytes = Buffer.byteLength(JSON.stringify(diveRunDef.parameters), 'utf8');
  const controlBytes = Buffer.byteLength(JSON.stringify(diveControlDef.parameters), 'utf8');
  const totalBytes = runBytes + controlBytes;
  assert.ok(runBytes < 3000, `dive_run parameters should be slim (<3000B), got ${runBytes}`);
  assert.ok(controlBytes < 1400, `dive_control parameters should be slim (<1400B), got ${controlBytes}`);
  assert.ok(totalBytes < 4000, `combined parameters should be slim (<4000B vs 6017B v1), got ${totalBytes}`);

  const manifest = JSON.parse(await readFile(path.join(PLUGIN_ROOT, 'kimi.plugin.json'), 'utf8'));
  assert.deepEqual(manifest['x-kiki'].tools, definitions);

  // Valid v2 branches pass validation
  const sid = '10000000-0000-4000-8000-000000000001';
  const tid = '20000000-0000-4000-8000-000000000002';
  assert.equal(validateDiveRunArgs({ contract: makeV2Contract() }).branch, 'operator_v2');
  assert.equal(validateDiveRunArgs({ contract: makeV2Contract({ target: null, tools: ['workspace'], skills: ['receipt-check'] }) }).branch, 'operator_v2');
  assert.equal(validateDiveRunArgs({ session_id: sid, message: '核对金额' }).branch, 'operator_v2');
  assert.equal(validateDiveRunArgs({ session_id: sid, message: '按日期倒序', delivery_mode: 'steer', expected_task_id: tid }).branch, 'operator_v2');
  assert.equal(validateDiveRunArgs({ session_id: sid, message: '已完成扫码', reply_to: 'pend-1' }).branch, 'operator_v2');
  assert.equal(validateDiveRunArgs({ handoff_from: tid, contract: makeV2Contract() }).branch, 'operator_v2');
  // Relaxed rules aligned with Rust: skydive+skills & discover(refresh:true) without provider are allowed
  assert.equal(validateDiveRunArgs({ contract: makeV2Contract({ engine: 'skydive', provider: undefined, skills: ['x'] }) }).branch, 'operator_v2');
  assert.equal(validateOperatorControlArgs({ op: 'discover', scope: 'models', refresh: true }).ok, true);

  // Invalid v2 combinations rejected with clear errors
  const invalidRuns = [
    { contract: makeV2Contract(), message: 'conflict' },
    { session_id: sid, handoff_from: tid, contract: makeV2Contract() },
    { contract: makeV2Contract(), delivery_mode: 'steer' },
    { session_id: sid, message: 'q', expected_task_id: tid }, // expected_task_id requires steer
    { message: 'no session' },
    { reply_to: 'p1', contract: makeV2Contract() },
    { handoff_from: tid }, // handoff_from requires contract
    { contract: makeV2Contract({ engine: 'skydive', provider: 'vision-lab' }) },
    { session_id: sid, message: 'mix', prompt: 'legacy' },
  ];
  for (const bad of invalidRuns) {
    assert.equal(validateDiveRunArgs(bad).ok, false, `must reject: ${JSON.stringify(bad)}`);
  }

  // Invalid control combinations rejected
  const invalidControls = [
    { op: 'inspect' }, // needs session_id or task_id
    { op: 'artifact', task_id: tid }, // needs artifact_id
    { op: 'wait', tasks: [] },
    { op: 'status' },
    { op: 'status', session_id: sid, task_id: tid },
  ];
  for (const bad of invalidControls) {
    assert.equal(validateOperatorControlArgs(bad).ok, false, `must reject control: ${JSON.stringify(bad)}`);
  }
});

test('2. Operator v2 full lifecycle: discover, model/provider run, queue vs steer, reply_to, handoff_from, list/status/inspect, chunked & image artifact, wait abort non-cancelling, cancel', async () => {
  const workDir = await makeIsolatedTmpDir('full-v2');
  const fx = await setupFakeV2Fixture(workDir);
  const service = createDiveService({
    localDriver: createFakeLocalDriver(),
    bridgeIpcEndpoint: 'ipc-op-v2-full',
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: fx.binDir },
    homeDir: path.join(workDir, 'home'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'data'),
    cliSpawnProcess: fx.cliSpawnProcess,
  });

  try {
    // 2a. discover across scopes
    for (const args of [
      { op: 'discover', scope: 'summary' },
      { op: 'discover', scope: 'models', engine: 'byok' },
      { op: 'discover', scope: 'targets' },
      { op: 'discover', scope: 'tools' },
      { op: 'discover', scope: 'schema', topic: 'contract' },
    ]) {
      const res = await service.executeTool('dive_control', args, {});
      assert.equal(Boolean(res.isError), false, res.output);
      const body = JSON.parse(res.output);
      assert.equal(body.scope, args.scope);
      assert.ok(body.supported_versions.includes(2));
    }

    // 2b. Start detached v2 contract with explicit provider/model/effort on phone:SER-A
    const startRes = await service.executeTool('dive_run', {
      contract: makeV2Contract(),
      detach: true,
    }, {});
    assert.equal(Boolean(startRes.isError), false, startRes.output);
    const ack = JSON.parse(startRes.output);
    assert.equal(ack.disposition, 'started');
    assert.equal(ack.binding.resolved.provider, 'vision-lab');
    assert.equal(ack.binding.resolved.model, 'reader');
    assert.ok(ack.session_id && ack.task_id && ack.submission_id);

    // 2c. Continue session with message -> default delivery_mode="queue", auto-generated submission_id sent on wire
    const queueRes = await service.executeTool('dive_run', {
      session_id: ack.session_id,
      message: '再按编号核一下金额',
    }, {});
    assert.equal(Boolean(queueRes.isError), false, queueRes.output);
    const queueAck = JSON.parse(queueRes.output);
    assert.equal(queueAck.disposition, 'queued');
    assert.equal(queueAck.delivery, 'stored');
    assert.equal(queueAck.queue_position, 1);

    // 2d. Explicit delivery_mode="steer" with expected_task_id
    const steerRes = await service.executeTool('dive_run', {
      session_id: ack.session_id,
      message: '按日期倒序看',
      delivery_mode: 'steer',
      expected_task_id: ack.task_id,
    }, {});
    assert.equal(Boolean(steerRes.isError), false, steerRes.output);
    const steerAck = JSON.parse(steerRes.output);
    assert.equal(steerAck.disposition, 'steered');
    assert.equal(steerAck.delivery, 'forwarded');

    // 2e. list, status (session_id, submission_id, task_id routed to v2), inspect
    const listRes = await service.executeTool('dive_control', { op: 'list', limit: 10 }, {});
    assert.equal(Boolean(listRes.isError), false, listRes.output);
    assert.equal(JSON.parse(listRes.output).total, 1);

    const statusBySub = await service.executeTool('dive_control', { op: 'status', submission_id: queueAck.submission_id }, {});
    assert.equal(Boolean(statusBySub.isError), false, statusBySub.output);
    assert.equal(JSON.parse(statusBySub.output).submission.disposition, 'queued');

    const statusBySess = await service.executeTool('dive_control', { op: 'status', session_id: ack.session_id }, {});
    assert.equal(Boolean(statusBySess.isError), false, statusBySess.output);
    assert.equal(JSON.parse(statusBySess.output).session.session_id, ack.session_id);

    const statusByTask = await service.executeTool('dive_control', { op: 'status', task_id: ack.task_id }, {});
    assert.equal(Boolean(statusByTask.isError), false, statusByTask.output);
    assert.equal(JSON.parse(statusByTask.output).task.task_id, ack.task_id);

    const inspectRes = await service.executeTool('dive_control', { op: 'inspect', session_id: ack.session_id, limit: 10 }, {});
    assert.equal(Boolean(inspectRes.isError), false, inspectRes.output);
    assert.equal(JSON.parse(inspectRes.output).events.length, 1);

    // 2f. Chunked text artifact read + complete small PNG image multimodal attachment
    const chunk1 = JSON.parse((await service.executeTool('dive_control', {
      op: 'artifact',
      task_id: ack.task_id,
      artifact_id: 'art-txt-1',
      offset: 0,
      length: 16,
    }, {})).output);
    assert.equal(chunk1.eof, false);
    assert.equal(chunk1.next_offset, 16);
    const chunk2 = JSON.parse((await service.executeTool('dive_control', {
      op: 'artifact',
      task_id: ack.task_id,
      artifact_id: 'art-txt-1',
      offset: 16,
      length: 64,
    }, {})).output);
    assert.equal(chunk2.eof, true);
    const reassembled = Buffer.concat([
      Buffer.from(chunk1.data_base64, 'base64'),
      Buffer.from(chunk2.data_base64, 'base64'),
    ]).toString('utf8');
    assert.equal(reassembled, '0123456789ABCDEF-SECOND-HALF');

    // Small complete PNG image with imageIn=true -> multimodal [text, image_url]
    const imgRes = await service.executeTool('dive_control', {
      op: 'artifact',
      task_id: ack.task_id,
      artifact_id: 'art-png-1',
      offset: 0,
      length: 65536,
    }, { imageIn: true });
    assert.equal(Boolean(imgRes.isError), false);
    assert.ok(Array.isArray(imgRes.output), 'complete small image artifact should return multimodal blocks');
    assert.equal(imgRes.output[0].type, 'text');
    assert.equal(JSON.parse(imgRes.output[0].text).image_attached, true);
    assert.equal(imgRes.output[1].type, 'image_url');
    assert.equal(imgRes.output[1].imageUrl.url, `data:image/png;base64,${SAMPLE_PNG_BASE64}`);

    // Same image with imageIn=false -> plain JSON with data_base64 intact
    const imgNoVision = await service.executeTool('dive_control', {
      op: 'artifact',
      task_id: ack.task_id,
      artifact_id: 'art-png-1',
      offset: 0,
      length: 65536,
    }, { imageIn: false });
    assert.equal(typeof imgNoVision.output, 'string');
    assert.equal(JSON.parse(imgNoVision.output).data_base64, SAMPLE_PNG_BASE64);

    // 2g. wait + AbortSignal on slow wait MUST only unsubscribe and NEVER cancel background task
    const quickWait = JSON.parse((await service.executeTool('dive_control', {
      op: 'wait',
      tasks: [ack.task_id],
      wait_ms: 0,
    }, {})).output);
    assert.equal(quickWait.timed_out, true);
    assert.equal(quickWait.pending.length, 1);

    await fx.updateState((st) => { st.slowWaitMs = 4000; });
    const waitAbort = new AbortController();
    setTimeout(() => waitAbort.abort(), 80);
    const abortedWait = await service.executeTool('dive_control', {
      op: 'wait',
      tasks: [ack.task_id],
      wait_ms: 5000,
    }, { signal: waitAbort.signal });
    assert.equal(abortedWait.isError, true);
    assert.equal(JSON.parse(abortedWait.output).error, 'wait_cancelled');
    assert.deepEqual((await fx.readState()).cancelCalls, [], 'Aborting wait MUST NOT send cancel to daemon');
    await fx.updateState((st) => { st.slowWaitMs = 0; });

    // 2h. reply_to answering an awaiting_input session
    await fx.updateState((st) => {
      st.sessions[ack.session_id].state = 'awaiting_input';
      st.sessions[ack.session_id].pending_input = {
        pending_id: 'pend-otp-1',
        task_id: ack.task_id,
        kind: 'needs_human',
        detail: 'Please confirm OTP',
        next_step: 'Reply after confirming',
        created_at_ms: Date.now(),
      };
    });
    const replyRes = await service.executeTool('dive_run', {
      session_id: ack.session_id,
      message: '已确认验证码',
      reply_to: 'pend-otp-1',
      detach: false,
    }, {});
    assert.equal(Boolean(replyRes.isError), false, replyRes.output);
    const replyReceipt = JSON.parse(replyRes.output);
    assert.equal(replyReceipt.schema_version, 2);
    assert.equal(replyReceipt.completed, true);

    // 2i. handoff_from creates a new session handing off from prior task_id
    const handoffRes = await service.executeTool('dive_run', {
      handoff_from: ack.task_id,
      contract: makeV2Contract({ goal: '核对远端订单', target: 'remote:uu:demo-1' }),
      detach: true,
    }, {});
    assert.equal(Boolean(handoffRes.isError), false, handoffRes.output);
    const handoffAck = JSON.parse(handoffRes.output);
    assert.notEqual(handoffAck.session_id, ack.session_id);
    assert.equal(handoffAck.binding.context_fidelity, 'summary');

    // 2j. v2 cancel freezes queued tasks and returns OperatorCancelResponse
    const cancelRes = await service.executeTool('dive_control', {
      op: 'cancel',
      task_id: ack.task_id,
    }, {});
    assert.equal(Boolean(cancelRes.isError), false, cancelRes.output);
    const cancelBody = JSON.parse(cancelRes.output);
    assert.equal(cancelBody.state, 'finished');
    assert.equal(cancelBody.frozen_queued_tasks.length, 1);
    assert.equal(cancelBody.frozen_queued_tasks[0], queueAck.task_id);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('3. Old binary & v1-only daemon fail honestly with operator_v2_unsupported and NEVER fall back to legacy {prompt}', async () => {
  // 3a. Old CLI binary that rejects `operator control` / `--stdin`
  const workDirA = await makeIsolatedTmpDir('old-cli');
  const fxA = await setupFakeV2Fixture(workDirA, { mode: 'old_cli_binary' });
  const svcA = createDiveService({
    localDriver: createFakeLocalDriver(),
    bridgeIpcEndpoint: 'ipc-old-cli',
    env: { KIKI_CUA_BUS_DIR: path.join(workDirA, 'bus'), PATH: fxA.binDir },
    homeDir: path.join(workDirA, 'home'),
    cliRepoRoot: path.join(workDirA, 'repo'),
    dataDir: path.join(workDirA, 'data'),
    cliSpawnProcess: fxA.cliSpawnProcess,
  });

  try {
    const discRes = await svcA.executeTool('dive_control', { op: 'discover' }, {});
    assert.equal(discRes.isError, true);
    const discErr = JSON.parse(discRes.output);
    assert.equal(discErr.error, 'operator_v2_unsupported');
    assert.equal(discErr.admitted, false);

    const runRes = await svcA.executeTool('dive_run', { contract: makeV2Contract({ target: 'local:primary' }) }, {});
    assert.equal(runRes.isError, true);
    const runErr = JSON.parse(runRes.output);
    assert.equal(runErr.error, 'operator_v2_unsupported');
    assert.equal(runErr.admitted, false);

    const calls = (await fxA.readState()).calls;
    assert.equal(calls.some((c) => c.argv.includes('--prompt')), false, 'Must NEVER degrade to legacy --prompt');

    // No ghost lock left behind on local desktop
    const actAfter = await svcA.executeTool('dive_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(Boolean(actAfter.isError), false, actAfter.output);
  } finally {
    await svcA.dispose();
    await rm(workDirA, { recursive: true, force: true });
  }

  // 3b. Resident v1-only daemon returning operator_v2_unsupported on direct business v2 call (ZERO extra daemon status spawn)
  const workDirB = await makeIsolatedTmpDir('v1-daemon');
  const fxB = await setupFakeV2Fixture(workDirB, { mode: 'v1_daemon_only' });
  const svcB = createDiveService({
    localDriver: createFakeLocalDriver(),
    bridgeIpcEndpoint: 'ipc-v1-daemon',
    env: { KIKI_CUA_BUS_DIR: path.join(workDirB, 'bus'), PATH: fxB.binDir },
    homeDir: path.join(workDirB, 'home'),
    cliRepoRoot: path.join(workDirB, 'repo'),
    dataDir: path.join(workDirB, 'data'),
    cliSpawnProcess: fxB.cliSpawnProcess,
  });

  try {
    const runRes = await svcB.executeTool('dive_run', { contract: makeV2Contract({ target: 'local:primary' }) }, {});
    assert.equal(runRes.isError, true);
    const runErr = JSON.parse(runRes.output);
    assert.equal(runErr.error, 'operator_v2_unsupported');
    assert.equal(runErr.admitted, false);

    const calls = (await fxB.readState()).calls;
    assert.equal(calls.length, 1, 'Cold v2 call must spawn only 1 business CLI process (no redundant daemon status probe)');
    assert.equal(calls.some((c) => c.argv.includes('daemon')), false, 'Must NEVER spawn extra daemon status probe');
    assert.equal(calls.some((c) => c.argv.includes('--prompt')), false, 'Must NEVER degrade to legacy --prompt');
  } finally {
    await svcB.dispose();
    await rm(workDirB, { recursive: true, force: true });
  }
});

test('4. Multi-target isolation (local takeover does not kill phone/pure-tools), status --active recovery, and E5:prompt-context cold/active + byte truncation', async () => {
  const workDir = await makeIsolatedTmpDir('multi-e5');
  const fx = await setupFakeV2Fixture(workDir);
  const service = createDiveService({
    localDriver: createFakeLocalDriver(),
    bridgeIpcEndpoint: 'ipc-multi-e5',
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: fx.binDir },
    homeDir: path.join(workDir, 'home'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'data'),
    cliSpawnProcess: fx.cliSpawnProcess,
  });

  try {
    // Launch 3 concurrent detached v2 tasks: local desktop, phone:SER-B, and pure-tools (target: null)
    const localAck = JSON.parse((await service.executeTool('dive_run', {
      contract: makeV2Contract({ target: 'local:primary', goal: '本机整理报表' }),
      detach: true,
    }, {})).output);
    const phoneAck = JSON.parse((await service.executeTool('dive_run', {
      contract: makeV2Contract({ target: 'phone:SER-B', goal: '手机查回单' }),
      detach: true,
    }, {})).output);
    const pureAck = JSON.parse((await service.executeTool('dive_run', {
      contract: makeV2Contract({ target: null, tools: ['workspace'], goal: '纯工具整理 JSON' }),
      detach: true,
    }, {})).output);

    // Local dive_act blocked by local task
    const busyAct = await service.executeTool('dive_act', {
      targetId: 'local:primary',
      actions: [{ kind: 'click', x: 500, y: 500 }],
      observeAfter: false,
    }, {});
    assert.equal(busyAct.isError, true);
    assert.equal(JSON.parse(busyAct.output).code, 'desktop_busy');

    // Engage panel Human Takeover on local:primary -> ONLY cancels local task, NEVER cancels phone or pure-tools!
    const tkRes = await service.handlePanelRequest('takeover', {
      targetId: 'local:primary',
      active: true,
      reason: 'local human takeover',
    }, {}, { fromHumanPanel: true });
    assert.equal(tkRes.ok, true, JSON.stringify(tkRes));

    const stAfterTk = await fx.readState();
    assert.ok(stAfterTk.cancelCalls.includes(localAck.task_id), 'Local task must be cancelled on local takeover');
    assert.equal(stAfterTk.cancelCalls.includes(phoneAck.task_id), false, 'Parallel phone task MUST survive local takeover');
    assert.equal(stAfterTk.cancelCalls.includes(pureAck.task_id), false, 'Parallel pure-tools task MUST survive local takeover');

    // Release takeover
    await service.handlePanelRequest('takeover', { targetId: 'local:primary', active: false }, {}, { fromHumanPanel: true });

    // Start a fresh local task, then create a brand-new DiveService instance (simulating restart) and recover via operator status --active
    const restartedLocalAck = JSON.parse((await service.executeTool('dive_run', {
      contract: makeV2Contract({ target: 'local:primary', goal: '重启前本机任务' }),
      detach: true,
    }, {})).output);

    const reloadedService = createDiveService({
      localDriver: createFakeLocalDriver(),
      bridgeIpcEndpoint: 'ipc-multi-e5',
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: fx.binDir },
      homeDir: path.join(workDir, 'home'),
      cliRepoRoot: path.join(workDir, 'repo'),
      dataDir: path.join(workDir, 'data'),
      cliSpawnProcess: fx.cliSpawnProcess,
    });
    const slots = createDiveSlotHandlers(reloadedService);

    try {
      const syncRes = await reloadedService.syncActiveOperatorSessions();
      assert.equal(syncRes.ok, true);
      assert.equal(syncRes.activeSessions.length, 3, 'Should rebuild all 3 active sessions from daemon');

      // Reloaded service now blocks local dive_act because local session was rebuilt from `operator status --active`!
      const reloadedBusy = await reloadedService.executeTool('dive_act', {
        targetId: 'local:primary',
        actions: [{ kind: 'click', x: 100, y: 100 }],
        observeAfter: false,
      }, {});
      assert.equal(reloadedBusy.isError, true);
      assert.equal(JSON.parse(reloadedBusy.output).code, 'desktop_busy');
      assert.equal(JSON.parse(reloadedBusy.output).activeTaskId, restartedLocalAck.task_id);

      // E5 cold stays silent when no takeover and no awaiting_input
      assert.deepEqual(await slots['E5:prompt-context']({ toolContext: 'cold' }, {}), { sections: [] });

      // E5 active lists active sessions + discover hint; tight maxBytes truncates by whole entry with <omitted count="N" />
      const activeFull = await slots['E5:prompt-context']({ toolContext: 'active', maxBytes: 4096 }, {});
      assert.equal(activeFull.sections.length, 1);
      assert.match(activeFull.sections[0].content, /<operator-sessions>/);
      assert.match(activeFull.sections[0].content, /phone:SER-B/);
      assert.match(activeFull.sections[0].content, /dive_control\(\{op:"discover"\}\)/);

      const activeTight = await slots['E5:prompt-context']({ toolContext: 'active', maxBytes: 340 }, {});
      assert.equal(activeTight.sections.length, 1);
      assert.match(activeTight.sections[0].content, /<omitted count="[1-3]" \/>/);

      // Mark phone session awaiting_input -> E5 cold now surfaces it with reply_to hint
      await fx.updateState((st) => {
        st.sessions[phoneAck.session_id].state = 'awaiting_input';
        st.sessions[phoneAck.session_id].pending_input = {
          pending_id: 'pend-cold-1',
          task_id: phoneAck.task_id,
          kind: 'needs_human',
          detail: 'Confirm login',
          next_step: 'Reply after login',
          created_at_ms: Date.now(),
        };
      });
      await reloadedService.syncActiveOperatorSessions();
      const coldPending = await slots['E5:prompt-context']({ toolContext: 'cold' }, {});
      assert.equal(coldPending.sections.length, 1);
      assert.match(coldPending.sections[0].content, /pending_id="pend-cold-1"/);
      assert.match(coldPending.sections[0].content, /reply_to/);
    } finally {
      await reloadedService.dispose();
    }
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

const realRustCuaBin = REAL_RUST_CUA_CANDIDATES.find((p) => existsSync(p));

test(
  '5. Real rust-cua.exe cross-end smoke (isolated KIKIDIVE_HOME + unique named pipe): discover, list, status --active, structured errors & zero-leak teardown',
  { skip: !realRustCuaBin ? 'rust-cua.exe debug binary not found' : false },
  async () => {
    const workDir = await makeIsolatedTmpDir('real-bin');
    const pipeName = process.platform === 'win32'
      ? `\\\\.\\pipe\\kiki-dive-v2-smoke-${process.pid}-${Date.now()}`
      : path.join(workDir, 'smoke.sock');
    const isolatedEnv = {
      ...process.env,
      HOME: workDir,
      USERPROFILE: workDir,
      LOCALAPPDATA: path.join(workDir, 'local-appdata'),
      KIKIDIVE_HOME: workDir,
      RUSTCUA_IPC_ENDPOINT: pipeName,
      KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'),
    };

    const daemon = spawn(realRustCuaBin, ['--ipc-endpoint', pipeName, 'daemon', 'run', '--headless'], {
      env: isolatedEnv,
      stdio: ['ignore', 'pipe', 'pipe'],
      windowsHide: true,
      shell: false,
    });
    let daemonStderr = '';
    daemon.stderr?.on('data', (chunk) => {
      daemonStderr += chunk.toString('utf8');
    });

    const service = createDiveService({
      localDriver: createFakeLocalDriver(),
      bridgeIpcEndpoint: pipeName,
      env: isolatedEnv,
      homeDir: workDir,
      cliRepoRoot: path.join(workDir, 'empty-repo'),
      dataDir: path.join(workDir, 'state'),
    });

    try {
      // Wait for real resident daemon IPC to come online
      let ready = false;
      for (let i = 0; i < 60; i += 1) {
        await new Promise((r) => setTimeout(r, 150));
        try {
          execFileSync(realRustCuaBin, ['--json', '--ipc-endpoint', pipeName, 'daemon', 'status'], {
            env: isolatedEnv,
            windowsHide: true,
            encoding: 'utf8',
            timeout: 2000,
          });
          ready = true;
          break;
        } catch {}
      }
      assert.equal(ready, true, `Real rust-cua daemon failed to start: ${daemonStderr}`);

      const ctx = { settings: { cliBinaryPath: realRustCuaBin } };

      // 5a. discover(summary)
      const discSummary = await service.executeTool('dive_control', { op: 'discover', scope: 'summary' }, ctx);
      assert.equal(Boolean(discSummary.isError), false, discSummary.output);
      const summaryBody = JSON.parse(discSummary.output);
      assert.equal(summaryBody.scope, 'summary');
      assert.ok(Array.isArray(summaryBody.supported_versions) && summaryBody.supported_versions.includes(2));
      assert.ok(Array.isArray(summaryBody.engines) && summaryBody.engines.length >= 2);

      // 5b. discover(schema, topic="contract") + targets + tools
      const discSchema = await service.executeTool('dive_control', { op: 'discover', scope: 'schema', topic: 'contract' }, ctx);
      assert.equal(Boolean(discSchema.isError), false, discSchema.output);
      assert.ok(JSON.parse(discSchema.output).schema, 'schema drill-down must return schema payload');

      const discTargets = await service.executeTool('dive_control', { op: 'discover', scope: 'targets' }, ctx);
      assert.equal(Boolean(discTargets.isError), false, discTargets.output);
      assert.equal(JSON.parse(discTargets.output).scope, 'targets');

      const discTools = await service.executeTool('dive_control', { op: 'discover', scope: 'tools' }, ctx);
      assert.equal(Boolean(discTools.isError), false, discTools.output);
      assert.equal(JSON.parse(discTools.output).scope, 'tools');

      // 5c. list (empty) & status(active:true) & syncActiveOperatorSessions (handles Rust `{}` cleanly!)
      const listRes = await service.executeTool('dive_control', { op: 'list' }, ctx);
      assert.equal(Boolean(listRes.isError), false, listRes.output);
      assert.deepEqual(JSON.parse(listRes.output), { sessions: [], has_more: false, total: 0 });

      const activeRes = await service.executeTool('dive_control', { op: 'status', active: true }, ctx);
      assert.equal(Boolean(activeRes.isError), false, activeRes.output);
      const syncRes = await service.syncActiveOperatorSessions({ settings: ctx.settings, timeoutMs: 3000 });
      assert.equal(syncRes.ok, true);
      assert.deepEqual(syncRes.activeSessions, []);

      // 5d. Unknown session_id on status -> unknown_task; unknown session_id on run message -> session_not_found
      const missingSess = await service.executeTool('dive_control', {
        op: 'status',
        session_id: '99999999-9999-4999-8999-999999999999',
      }, ctx);
      assert.equal(missingSess.isError, true);
      const missingBody = JSON.parse(missingSess.output);
      assert.equal(missingBody.ok, false);
      assert.equal(missingBody.error, 'unknown_task');
      assert.equal(missingBody.admitted, false);

      const missingRunSess = await service.executeTool('dive_run', {
        session_id: '99999999-9999-4999-8999-999999999999',
        message: 'continue unknown session',
      }, ctx);
      assert.equal(missingRunSess.isError, true);
      const missingRunBody = JSON.parse(missingRunSess.output);
      assert.equal(missingRunBody.ok, false);
      assert.equal(missingRunBody.error, 'session_not_found');
      assert.equal(missingRunBody.admitted, false);

      // 5e. Real operator run --stdin with unconfigured BYOK provider -> fails honestly with admitted:false & leaves zero ghost lock
      const uncfgRun = await service.executeTool('dive_run', {
        contract: makeV2Contract({ target: 'local:primary', provider: 'nonexistent-provider', model: 'missing-model' }),
        detach: true,
      }, ctx);
      assert.equal(uncfgRun.isError, true);
      const uncfgErr = JSON.parse(uncfgRun.output);
      assert.equal(uncfgErr.ok, false);
      assert.equal(uncfgErr.admitted, false);
      assert.notEqual(uncfgErr.error, 'operator_v2_unsupported');

      // Positive symmetry: local desktop is NOT ghost-locked after rejected v2 run
      const actFree = await service.executeTool('dive_act', {
        targetId: 'local:primary',
        actions: [{ kind: 'click', x: 300, y: 300 }],
        observeAfter: false,
      }, ctx);
      assert.equal(Boolean(actFree.isError), false, actFree.output);
    } finally {
      await service.dispose();
      try {
        execFileSync(realRustCuaBin, ['--json', '--ipc-endpoint', pipeName, 'daemon', 'stop'], {
          env: isolatedEnv,
          windowsHide: true,
          timeout: 3000,
        });
      } catch {}
      if (daemon.exitCode === null) {
        try { daemon.kill(); } catch {}
      }
      await new Promise((resolve) => {
        if (daemon.exitCode !== null) return resolve();
        const t = setTimeout(resolve, 1500);
        t.unref?.();
        daemon.once('exit', () => {
          clearTimeout(t);
          resolve();
        });
      });
      await rm(workDir, { recursive: true, force: true });
    }
  },
);

test('6. R2 regressions (OP2-PLUGIN-1, OP2-PLUGIN-2, zero extra daemon status spawn): reload auto-sync without manual call, session_id+message pre-checks, v2-first finished/queued status & cancel, default-length image artifact', async () => {
  const workDir = await makeIsolatedTmpDir('r2-regressions');
  const busDir = path.join(workDir, 'bus');
  await mkdir(busDir, { recursive: true });
  const fx = await setupFakeV2Fixture(workDir);

  let remoteTakeoverActive = false;
  const remoteProvider = await createCuaProviderServer({
    providerId: 'kiki-uu-remote',
    displayName: 'R2 Remote Provider',
    busDir,
    handlers: {
      async listTargets() {
        return [{
          id: 'uu:v2-remote-1',
          providerId: 'kiki-uu-remote',
          kind: 'remote-desktop',
          label: 'Remote V2 Surface',
          platform: 'desktop',
          online: true,
          takeoverActive: remoteTakeoverActive,
          controlledBy: remoteTakeoverActive ? 'human' : 'agent',
          dimensions: { width: 1280, height: 720, scaleFactor: 1 },
          capabilities: ['screenshot', 'click', 'takeover'],
        }];
      },
      async setTakeover({ active }) {
        remoteTakeoverActive = Boolean(active);
        return { ok: true, targetId: 'uu:v2-remote-1', takeoverActive: remoteTakeoverActive, controlledBy: remoteTakeoverActive ? 'human' : 'agent' };
      },
    },
  });

  const makeSvc = () => createDiveService({
    localDriver: createFakeLocalDriver(),
    bridgeIpcEndpoint: 'ipc-r2-reg',
    env: { KIKI_CUA_BUS_DIR: busDir, PATH: fx.binDir },
    homeDir: path.join(workDir, 'home'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'data'),
    cliSpawnProcess: fx.cliSpawnProcess,
  });

  const svcOrigin = makeSvc();
  try {
    // 6a. Start 3 detached tasks: local, phone, remote + enqueue a follow-up queued turn on local session
    const localAck = JSON.parse((await svcOrigin.executeTool('dive_run', {
      contract: makeV2Contract({ target: 'local:primary', goal: '本机正在执行' }),
      detach: true,
    }, {})).output);
    const queuedAck = JSON.parse((await svcOrigin.executeTool('dive_run', {
      session_id: localAck.session_id,
      message: '排队后续操作',
    }, {})).output);
    assert.equal(queuedAck.disposition, 'queued');

    const phoneAck = JSON.parse((await svcOrigin.executeTool('dive_run', {
      contract: makeV2Contract({ target: 'phone:SER-R2', goal: '并行手机任务' }),
      detach: true,
    }, {})).output);
    const remoteAck = JSON.parse((await svcOrigin.executeTool('dive_run', {
      contract: makeV2Contract({ target: 'remote:uu:v2-remote-1', goal: '远端任务' }),
      detach: true,
    }, {})).output);

    // Verify ZERO daemon status subprocess spawns happened during all v2 runs
    assert.equal(
      (await fx.readState()).calls.some((c) => c.kind === 'daemon_status'),
      false,
      'Must never spawn redundant daemon status subprocess on v2 calls',
    );

    // 6b. OP2-PLUGIN-1: Brand-new reloaded plugin instance (NO manual syncActiveOperatorSessions call!):
    // First dive_act immediately auto-syncs `operator status --active` and blocks with desktop_busy!
    const reloadedForAct = makeSvc();
    try {
      const firstAct = await reloadedForAct.executeTool('dive_act', {
        targetId: 'local:primary',
        actions: [{ kind: 'click', x: 500, y: 500 }],
        observeAfter: false,
      }, {});
      assert.equal(firstAct.isError, true, 'Reloaded plugin first dive_act must auto-sync and collide');
      const busyBody = JSON.parse(firstAct.output);
      assert.equal(busyBody.code, 'desktop_busy');
      assert.equal(busyBody.activeTaskId, localAck.task_id);
    } finally {
      await reloadedForAct.dispose();
    }

    // 6c. OP2-PLUGIN-1: { session_id, message, reply_to? } pre-checks under local takeover, background_strict & remote takeover
    // Test on a FRESH reloaded instance with cold cache (resolving session target via status({session_id}))!
    const reloadedForFollowup = makeSvc();
    try {
      await reloadedForFollowup.handlePanelRequest('takeover', {
        targetId: 'local:primary',
        active: true,
        reason: 'human locked local before followup',
      }, {}, { fromHumanPanel: true });

      // Notice: takeover above ALSO auto-synced on reload and cancelled localAck WITHOUT cancelling phoneAck or remoteAck!
      const stAfterReloadTk = await fx.readState();
      assert.ok(stAfterReloadTk.cancelCalls.includes(localAck.task_id), 'First panel takeover after reload MUST auto-sync and cancel local v2 task');
      assert.equal(stAfterReloadTk.cancelCalls.includes(phoneAck.task_id), false, 'Parallel phone task MUST survive reload local takeover');
      assert.equal(stAfterReloadTk.cancelCalls.includes(remoteAck.task_id), false, 'Parallel remote task MUST survive reload local takeover');

      // Now send { session_id, message } AND { session_id, message, reply_to } on that local session while local takeover is active -> MUST block BEFORE operator run!
      const runCallsBefore = (await fx.readState()).calls.filter((c) => c.kind === 'operator_run_v2').length;
      const blockedMsg = await reloadedForFollowup.executeTool('dive_run', {
        session_id: localAck.session_id,
        message: '继续点击提交',
      }, {});
      assert.equal(blockedMsg.isError, true);
      assert.equal(JSON.parse(blockedMsg.output).error, 'human_takeover_active');

      const blockedReply = await reloadedForFollowup.executeTool('dive_run', {
        session_id: localAck.session_id,
        message: '回复并继续',
        reply_to: 'pend-1',
      }, {});
      assert.equal(blockedReply.isError, true);
      assert.equal(JSON.parse(blockedReply.output).error, 'human_takeover_active');

      // Release local takeover, test background_strict blocks { session_id, message } on local session
      await reloadedForFollowup.handlePanelRequest('takeover', { targetId: 'local:primary', active: false }, {}, { fromHumanPanel: true });
      const strictMsg = await reloadedForFollowup.executeTool('dive_run', {
        session_id: localAck.session_id,
        message: '继续操作本机',
      }, { settings: { operationMode: 'background_strict' } });
      assert.equal(strictMsg.isError, true);
      assert.equal(JSON.parse(strictMsg.output).error, 'background_strict_denied');

      // Engage remote takeover on provider -> { session_id, message } on remote session MUST be blocked BEFORE operator run!
      remoteTakeoverActive = true;
      const blockedRemoteMsg = await reloadedForFollowup.executeTool('dive_run', {
        session_id: remoteAck.session_id,
        message: '继续操作远端',
      }, {});
      assert.equal(blockedRemoteMsg.isError, true);
      assert.equal(JSON.parse(blockedRemoteMsg.output).error, 'human_takeover_active');

      const runCallsAfter = (await fx.readState()).calls.filter((c) => c.kind === 'operator_run_v2').length;
      assert.equal(runCallsAfter, runCallsBefore, 'All blocked {session_id, message} calls must NOT spawn operator run');
      remoteTakeoverActive = false;
    } finally {
      await reloadedForFollowup.dispose();
    }

    // 6d. OP2-PLUGIN-2: Finished v2 task & pre-allocated queued task_id route via v2 `operator control --stdin`, NEVER silently degrading to v1!
    const syncReceiptRes = await svcOrigin.executeTool('dive_run', {
      contract: makeV2Contract({ target: 'phone:SER-R2', goal: '同步跑完的 v2 任务' }),
      detach: false,
    }, {});
    assert.equal(Boolean(syncReceiptRes.isError), false, syncReceiptRes.output);
    const finishedReceipt = JSON.parse(syncReceiptRes.output);
    assert.equal(finishedReceipt.schema_version, 2);

    // Task is now finished & deleted from activeOperatorTasks; status(task_id) MUST still use v2 control --stdin and return { session, task }!
    const v1StatusCallsBefore = (await fx.readState()).calls.filter((c) => c.kind === 'operator_status_v1').length;
    const finishedStatusRes = await svcOrigin.executeTool('dive_control', {
      op: 'status',
      task_id: finishedReceipt.task_id,
    }, {});
    assert.equal(Boolean(finishedStatusRes.isError), false, finishedStatusRes.output);
    const finishedStatusBody = JSON.parse(finishedStatusRes.output);
    assert.ok(finishedStatusBody.session, 'Finished v2 task status must return full v2 { session, task }');
    assert.equal(finishedStatusBody.task.task_id, finishedReceipt.task_id);
    assert.equal(finishedStatusBody.task.state, 'finished');
    assert.equal(
      (await fx.readState()).calls.filter((c) => c.kind === 'operator_status_v1').length,
      v1StatusCallsBefore,
      'Finished v2 task status MUST NOT degrade to v1 operator status CLI',
    );

    // Also verify on a brand-new reloaded service (not even in knownTaskProtocolByKey!):
    // Queue a new turn on phone session, then reload and call status & cancel on that pre-allocated queued task_id
    const phoneQueued = JSON.parse((await svcOrigin.executeTool('dive_run', {
      session_id: phoneAck.session_id,
      message: '手机排队后续轮',
    }, {})).output);
    assert.equal(phoneQueued.disposition, 'queued');

    const reloadedForControl = makeSvc();
    try {
      const qStatusRes = await reloadedForControl.executeTool('dive_control', {
        op: 'status',
        task_id: phoneQueued.task_id,
      }, {});
      assert.equal(Boolean(qStatusRes.isError), false, qStatusRes.output);
      const qStatusBody = JSON.parse(qStatusRes.output);
      assert.ok(qStatusBody.session && qStatusBody.task, 'Reloaded queued task status must return v2 { session, task }');

      const qCancelRes = await reloadedForControl.executeTool('dive_control', {
        op: 'cancel',
        task_id: phoneQueued.task_id,
      }, {});
      assert.equal(Boolean(qCancelRes.isError), false, qCancelRes.output);
      const qCancelBody = JSON.parse(qCancelRes.output);
      assert.equal(qCancelBody.task_id, phoneQueued.task_id);
      assert.equal(qCancelBody.session_id, phoneAck.session_id);
      assert.equal(qCancelBody.state, 'finished');
      assert.ok(Array.isArray(qCancelBody.frozen_queued_tasks));

      // 6e. artifact without explicit `length` on complete small image (<= 4 MiB) attaches multimodal image block
      const defaultLenImg = await reloadedForControl.executeTool('dive_control', {
        op: 'artifact',
        task_id: finishedReceipt.task_id,
        artifact_id: 'art-png-1',
        offset: 0,
      }, { imageIn: true });
      assert.equal(Boolean(defaultLenImg.isError), false);
      assert.ok(Array.isArray(defaultLenImg.output), 'Default-length small image artifact must attach multimodal image block');
      assert.equal(defaultLenImg.output[1].type, 'image_url');
    } finally {
      await reloadedForControl.dispose();
    }
  } finally {
    await svcOrigin.dispose();
    await remoteProvider.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

function percentileMs(samples, p) {
  const sorted = [...samples].sort((a, b) => a - b);
  const idx = Math.max(0, Math.min(sorted.length - 1, Math.ceil((p / 100) * sorted.length) - 1));
  return sorted[idx];
}

const realRustCuaReleaseBin = REAL_RUST_CUA_RELEASE_CANDIDATES.find((p) => existsSync(p));

function binarySupportsHeadlessMcp(binPath) {
  if (!binPath) return false;
  try {
    const out = execFileSync(binPath, ['mcp', '--help'], {
      windowsHide: true,
      encoding: 'utf8',
      timeout: 3000,
    });
    return out.includes('--headless') && out.includes('--no-auto-launch');
  } catch {
    return false;
  }
}

test(
  '7. P0-4 real release rust-cua.exe persistent MCP: offline zero-auto-launch, 1 spawn for warm list/discover/status/artifact (<15ms p50), concurrent wait+list+cancel multiplexing, non-cancelling wait abort, and millisecond dispose/close',
  { skip: !realRustCuaReleaseBin ? 'workspace/target/release/rust-cua.exe not found' : false },
  async () => {
    const supportsHeadlessMcp = binarySupportsHeadlessMcp(realRustCuaReleaseBin);
    const workDir = await makeIsolatedTmpDir('p0-4-release');
    const pipeName = process.platform === 'win32'
      ? `\\\\.\\pipe\\kiki-dive-p04-${process.pid}-${Date.now()}`
      : path.join(workDir, 'p04.sock');
    const offlinePipeName = process.platform === 'win32'
      ? `\\\\.\\pipe\\kiki-dive-p04-offline-${process.pid}-${Date.now()}`
      : path.join(workDir, 'p04-offline.sock');
    const cfgPath = path.join(workDir, 'deskdive.toml');
    const cfgPathB = path.join(workDir, 'deskdive-b.toml');

    let mockMode = 'fast';
    let onReqArrived = null;
    const mockServer = http.createServer((req, res) => {
      const chunks = [];
      req.on('data', (c) => chunks.push(c));
      req.on('end', () => {
        if (req.method !== 'POST' || !req.url?.endsWith('/chat/completions')) {
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({ data: [{ id: 'perf-m1' }] }));
          return;
        }
        onReqArrived?.();
        if (mockMode === 'slow') {
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.write(' ');
          const ticker = setInterval(() => {
            if (!res.writableEnded) res.write(' ');
          }, 15);
          const timer = setTimeout(() => {
            clearInterval(ticker);
            if (!res.writableEnded) res.end('{}');
          }, 8000);
          res.on('close', () => {
            clearInterval(ticker);
            clearTimeout(timer);
          });
          return;
        }
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({
          id: 'p04-completion',
          object: 'chat.completion',
          choices: [{
            index: 0,
            finish_reason: 'stop',
            message: {
              role: 'assistant',
              content: JSON.stringify({
                rev: 0,
                status: 'completed',
                summary: 'p0-4 observe completed',
                findings: [{ criterion_id: 'c1', observed: 'ok' }],
                blocker: null,
                side_finds: [],
              }),
            },
          }],
        }));
      });
    });

    await new Promise((resolve) => mockServer.listen(0, '127.0.0.1', resolve));
    const mockUrl = `http://127.0.0.1:${mockServer.address().port}/v1`;
    const tomlBody = [
      '[runtime]',
      `ipc_endpoint = ${JSON.stringify(pipeName)}`,
      '[models]',
      'brain = "mock"',
      '[providers.mock]',
      'kind = "openai-compatible"',
      `endpoint = ${JSON.stringify(mockUrl)}`,
      'model = "perf-m1"',
    ].join('\n') + '\n';
    await writeFile(cfgPath, tomlBody, 'utf8');
    await writeFile(cfgPathB, tomlBody + '# alternate config\n', 'utf8');

    const isolatedEnv = {
      ...process.env,
      HOME: workDir,
      USERPROFILE: workDir,
      LOCALAPPDATA: path.join(workDir, 'local-appdata'),
      KIKIDIVE_HOME: workDir,
      DESKDIVE_HOME: workDir,
      DESKDIVE_CONFIG: cfgPath,
      RUSTCUA_IPC_ENDPOINT: pipeName,
      DESKDIVE_DISABLE_OVERLAY: '1',
      DESKDIVE_NO_TRAY: '1',
      KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'),
    };
    const offlineIsolatedEnv = {
      ...isolatedEnv,
      LOCALAPPDATA: path.join(workDir, 'local-appdata-offline'),
      RUSTCUA_IPC_ENDPOINT: offlinePipeName,
    };

    const ctx = { settings: { cliBinaryPath: realRustCuaReleaseBin } };

    // 7.0 Cold offline dive_control(list) auto-launches the headless resident daemon via `daemon start --json` and succeeds.
    const offlineService = createDiveService({
      localDriver: createFakeLocalDriver(),
      bridgeIpcEndpoint: offlinePipeName,
      env: offlineIsolatedEnv,
      homeDir: workDir,
      cliRepoRoot: path.join(workDir, 'empty-repo'),
      dataDir: path.join(workDir, 'state-offline'),
      operatorMcpMode: 'mcp',
    });
    let daemon = null;
    const spawnedRecords = [];
    const countingSpawn = (exe, args, opts) => {
      const child = spawn(exe, args, opts);
      spawnedRecords.push({ exe, args: [...args], child });
      return child;
    };

    const service = createDiveService({
      localDriver: createFakeLocalDriver(),
      bridgeIpcEndpoint: pipeName,
      env: isolatedEnv,
      homeDir: workDir,
      cliRepoRoot: path.join(workDir, 'empty-repo'),
      dataDir: path.join(workDir, 'state'),
      cliSpawnProcess: countingSpawn,
      operatorMcpMode: 'mcp',
    });

    const defaultService = createDiveService({
      localDriver: createFakeLocalDriver(),
      bridgeIpcEndpoint: pipeName,
      env: isolatedEnv,
      homeDir: workDir,
      cliRepoRoot: path.join(workDir, 'empty-repo'),
      dataDir: path.join(workDir, 'state-default'),
    });

    const cliBaselineService = createDiveService({
      localDriver: createFakeLocalDriver(),
      bridgeIpcEndpoint: pipeName,
      env: isolatedEnv,
      homeDir: workDir,
      cliRepoRoot: path.join(workDir, 'empty-repo'),
      dataDir: path.join(workDir, 'state-cli'),
      operatorMcpMode: 'cli',
    });

    try {
      const offlineList = await offlineService.executeTool('dive_control', { op: 'list' }, ctx);
      assert.equal(Boolean(offlineList.isError), false, `Cold dive_control(list) must auto-launch daemon and succeed: ${offlineList.output}`);
      const offlineBody = JSON.parse(offlineList.output);
      assert.ok(Array.isArray(offlineBody.sessions), 'Auto-launched dive_control(list) must return sessions array');
      // Confirm daemon is running on offlinePipeName, then stop it cleanly before the warm benchmark
      let offlineDaemonRunning = false;
      try {
        execFileSync(realRustCuaReleaseBin, ['--json', '--ipc-endpoint', offlinePipeName, 'daemon', 'status'], {
          env: offlineIsolatedEnv,
          windowsHide: true,
          encoding: 'utf8',
          timeout: 2000,
        });
        offlineDaemonRunning = true;
      } catch {}
      assert.equal(offlineDaemonRunning, true, 'Cold dive_control(list) must auto-launch a resident daemon on offlinePipeName');
      try {
        execFileSync(realRustCuaReleaseBin, ['--json', '--ipc-endpoint', offlinePipeName, 'daemon', 'stop'], {
          env: offlineIsolatedEnv,
          windowsHide: true,
          encoding: 'utf8',
          timeout: 3000,
        });
      } catch {}
      await offlineService.dispose();

      daemon = spawn(realRustCuaReleaseBin, ['--ipc-endpoint', pipeName, '--config', cfgPath, 'daemon', 'run', '--headless'], {
        env: isolatedEnv,
        stdio: ['ignore', 'pipe', 'pipe'],
        windowsHide: true,
        shell: false,
      });
      let daemonStderr = '';
      daemon.stderr?.on('data', (chunk) => { daemonStderr += chunk.toString('utf8'); });

      let ready = false;
      for (let i = 0; i < 60; i += 1) {
        await new Promise((r) => setTimeout(r, 100));
        try {
          execFileSync(realRustCuaReleaseBin, ['--json', '--ipc-endpoint', pipeName, 'daemon', 'status'], {
            env: isolatedEnv,
            windowsHide: true,
            encoding: 'utf8',
            timeout: 2000,
          });
          ready = true;
          break;
        } catch {}
      }
      assert.equal(ready, true, `Release rust-cua daemon failed to start: ${daemonStderr}`);

      if (!supportsHeadlessMcp) {
        // Pre-merge 072a7d4 release binary lacks `mcp --headless --no-auto-launch`: verify clean CLI fallback without error
        const discCompat = await service.executeTool('dive_control', { op: 'discover', scope: 'summary' }, ctx);
        assert.equal(Boolean(discCompat.isError), false, discCompat.output);
        assert.ok(spawnedRecords[0].args.includes('--headless') && spawnedRecords[0].args.includes('--no-auto-launch'));
        const listCompat = await service.executeTool('dive_control', { op: 'list' }, ctx);
        assert.equal(Boolean(listCompat.isError), false, listCompat.output);
        const mismatchCompat = await service.executeTool('dive_run', {
          contract: {
            schema_version: 2,
            engine: 'byok',
            provider: 'mock',
            model: 'perf-m1',
            target: 'local:desktop',
            mode: 'observe',
            goal: 'Check config_mismatch on old binary fallback',
            acceptance_criteria: [{ id: 'c1', description: 'ok' }],
          },
          configPath: cfgPathB,
          detach: true,
        }, ctx);
        assert.equal(mismatchCompat.isError, true);
        const mismatchBody = JSON.parse(mismatchCompat.output);
        assert.equal(mismatchBody.error, 'config_mismatch');
        assert.equal(mismatchBody.admitted, false);
        console.log('[P0-4 release compat] current workspace/target/release/rust-cua.exe lacks mcp --headless/--no-auto-launch (072a7d4); verified offline zero-auto-launch, safe CLI fallback & config_mismatch.');
        return;
      }

      // 7a. Cold warm-up discover boots exactly 1 persistent `mcp --headless --no-auto-launch` process
      const coldDisc = await service.executeTool('dive_control', { op: 'discover', scope: 'summary' }, ctx);
      assert.equal(Boolean(coldDisc.isError), false, coldDisc.output);
      assert.equal(spawnedRecords.length, 1, 'First v2 call must spawn exactly 1 persistent mcp process');
      assert.ok(spawnedRecords[0].args.includes('mcp'));
      assert.ok(spawnedRecords[0].args.includes('--headless'));
      assert.ok(spawnedRecords[0].args.includes('--no-auto-launch'));
      const persistentChild = spawnedRecords[0].child;

      // 7b. 10x warm list + 10x warm discover(summary) with ZERO additional spawns and <15ms p50
      const listSamples = [];
      for (let i = 0; i < 10; i += 1) {
        const t0 = performance.now();
        const res = await service.executeTool('dive_control', { op: 'list' }, ctx);
        const elapsed = performance.now() - t0;
        assert.equal(Boolean(res.isError), false, res.output);
        listSamples.push(elapsed);
      }
      const discoverSamples = [];
      for (let i = 0; i < 10; i += 1) {
        const t0 = performance.now();
        const res = await service.executeTool('dive_control', { op: 'discover', scope: 'summary' }, ctx);
        const elapsed = performance.now() - t0;
        assert.equal(Boolean(res.isError), false, res.output);
        discoverSamples.push(elapsed);
      }

      // Also verify syncActiveOperatorSessions reuses the live persistent MCP connection (0 extra spawns)
      const syncRes = await service.syncActiveOperatorSessions({ settings: ctx.settings, timeoutMs: 2000 });
      assert.equal(syncRes.ok, true);
      assert.equal(spawnedRecords.length, 1, 'Warm list, discover, and active sync must spawn ZERO extra processes');

      // 7c. Run a real passive observe turn to produce a real image artifact, then fetch artifact & status(task_id) over the SAME 1 MCP child
      mockMode = 'fast';
      const observeRun = await service.executeTool('dive_run', {
        contract: {
          schema_version: 2,
          engine: 'byok',
          provider: 'mock',
          model: 'perf-m1',
          target: 'local:desktop',
          mode: 'observe',
          evidence_mode: 'screenshot',
          goal: 'Capture one observe evidence screenshot',
          acceptance_criteria: [{ id: 'c1', description: 'ok' }],
        },
        detach: false,
      }, ctx);
      assert.equal(Boolean(observeRun.isError), false, observeRun.output);
      const observeReceipt = JSON.parse(observeRun.output);
      assert.equal(observeReceipt.status, 'completed');
      assert.ok(Array.isArray(observeReceipt.artifacts) && observeReceipt.artifacts.length >= 1, 'Expected real artifact from observe run');
      const realArtifactId = observeReceipt.artifacts[0].id;

      // Verify status(task_id) over persistent MCP returns full v2 { session, task } cleanly without active:false hack
      const taskStatusRes = await service.executeTool('dive_control', {
        op: 'status',
        task_id: observeReceipt.task_id,
      }, ctx);
      assert.equal(Boolean(taskStatusRes.isError), false, taskStatusRes.output);
      const taskStatusBody = JSON.parse(taskStatusRes.output);
      assert.ok(taskStatusBody.session && taskStatusBody.task, 'MCP status(task_id) must return v2 { session, task }');
      assert.equal(taskStatusBody.task.task_id, observeReceipt.task_id);

      // Fetch real artifact 3 times with imageIn=true -> verify multimodal [text, image_url] & sha256 & 0 extra spawns
      const artifactSamples = [];
      for (let i = 0; i < 3; i += 1) {
        const t0 = performance.now();
        const artRes = await service.executeTool('dive_control', {
          op: 'artifact',
          task_id: observeReceipt.task_id,
          artifact_id: realArtifactId,
        }, { ...ctx, imageIn: true });
        artifactSamples.push(performance.now() - t0);
        assert.equal(Boolean(artRes.isError), false, typeof artRes.output === 'string' ? artRes.output : JSON.stringify(artRes.output));
        assert.ok(Array.isArray(artRes.output), 'Real image artifact must return multimodal [text, image_url]');
        const meta = JSON.parse(artRes.output[0].text);
        assert.equal(meta.image_attached, true);
        assert.equal(meta.eof, true);
        assert.ok(typeof meta.sha256 === 'string' && meta.sha256.length === 64);
        assert.equal(artRes.output[1].type, 'image_url');
      }

      assert.equal(spawnedRecords.length, 1, 'Entire run+status+artifact+list+discover batch must use ONLY 1 persistent mcp spawn');

      // 7c-2. Explicit mismatched configPath must fail with config_mismatch (admitted: false)
      const mismatchRes = await service.executeTool('dive_run', {
        contract: {
          schema_version: 2,
          engine: 'byok',
          provider: 'mock',
          model: 'perf-m1',
          target: 'local:desktop',
          mode: 'observe',
          goal: 'Verify config_mismatch enforcement',
          acceptance_criteria: [{ id: 'c1', description: 'ok' }],
        },
        configPath: cfgPathB,
        detach: true,
      }, ctx);
      assert.equal(mismatchRes.isError, true);
      const mismatchBody = JSON.parse(mismatchRes.output);
      assert.equal(mismatchBody.error, 'config_mismatch');
      assert.equal(mismatchBody.admitted, false);

      // Paired same-daemon single-shot CLI baseline (3 warm calls each)
      const cliListSamples = [];
      for (let i = 0; i < 3; i += 1) {
        const t0 = performance.now();
        const r = await cliBaselineService.executeTool('dive_control', { op: 'list' }, ctx);
        assert.equal(Boolean(r.isError), false, r.output);
        cliListSamples.push(performance.now() - t0);
      }
      const cliDiscoverSamples = [];
      for (let i = 0; i < 3; i += 1) {
        const t0 = performance.now();
        const r = await cliBaselineService.executeTool('dive_control', { op: 'discover', scope: 'summary' }, ctx);
        assert.equal(Boolean(r.isError), false, r.output);
        cliDiscoverSamples.push(performance.now() - t0);
      }

      const listP50 = percentileMs(listSamples, 50);
      const discoverP50 = percentileMs(discoverSamples, 50);
      const artifactP50 = percentileMs(artifactSamples, 50);
      const cliListP50 = percentileMs(cliListSamples, 50);
      const cliDiscoverP50 = percentileMs(cliDiscoverSamples, 50);
      console.log(
        `[P0-4 release perf] spawns=${spawnedRecords.length} mcp_list_p50=${listP50.toFixed(2)}ms (cli=${cliListP50.toFixed(2)}ms, ${(cliListP50 / listP50).toFixed(1)}x) mcp_discover_p50=${discoverP50.toFixed(2)}ms (cli=${cliDiscoverP50.toFixed(2)}ms, ${(cliDiscoverP50 / discoverP50).toFixed(1)}x) mcp_artifact_p50=${artifactP50.toFixed(2)}ms`,
      );
      assert.ok(
        listP50 < 15 && listP50 < cliListP50 / 4,
        `Warm persistent MCP list p50 must be <15ms and >4x faster than CLI (mcp=${listP50.toFixed(2)}ms vs cli=${cliListP50.toFixed(2)}ms)`,
      );
      assert.ok(
        discoverP50 < 15 && discoverP50 < cliDiscoverP50 / 3,
        `Warm persistent MCP discover p50 must be <15ms and >3x faster than CLI (mcp=${discoverP50.toFixed(2)}ms vs cli=${cliDiscoverP50.toFixed(2)}ms)`,
      );

      // 7d. Same persistent MCP connection: concurrent wait(10000ms) in flight while list & cancel penetrate immediately,
      //     AND wait AbortSignal neither kills the persistent MCP process nor cancels the remote task!
      mockMode = 'slow';
      let reqArrivedResolve;
      const reqArrived = new Promise((r) => { reqArrivedResolve = r; });
      onReqArrived = () => reqArrivedResolve?.();

      const slowRun = await service.executeTool('dive_run', {
        contract: {
          schema_version: 2,
          engine: 'byok',
          provider: 'mock',
          model: 'perf-m1',
          target: null,
          tools: ['files_read'],
          mode: 'read_only',
          goal: 'Hold open for concurrency test',
          acceptance_criteria: [{ id: 'c1', description: 'ok' }],
        },
        detach: true,
      }, ctx);
      assert.equal(Boolean(slowRun.isError), false, slowRun.output);
      const slowAck = JSON.parse(slowRun.output);
      assert.equal(slowAck.disposition, 'started');
      await Promise.race([reqArrived, new Promise((r) => setTimeout(r, 2000))]);

      const waitAbort = new AbortController();
      const abortableWaitPromise = service.executeTool('dive_control', {
        op: 'wait',
        tasks: [slowAck.task_id],
        wait_ms: 10_000,
      }, { ...ctx, signal: waitAbort.signal });

      await new Promise((r) => setTimeout(r, 40));
      const tListDuringWait = performance.now();
      const listDuringWait = await service.executeTool('dive_control', { op: 'list' }, ctx);
      const listDuringWaitMs = performance.now() - tListDuringWait;
      assert.equal(Boolean(listDuringWait.isError), false, listDuringWait.output);
      assert.ok(listDuringWaitMs < 200, `list during in-flight 10s wait must penetrate immediately (got ${listDuringWaitMs.toFixed(2)}ms)`);

      waitAbort.abort();
      const abortedWaitRes = await abortableWaitPromise;
      assert.equal(abortedWaitRes.isError, true);
      assert.equal(JSON.parse(abortedWaitRes.output).error, 'wait_cancelled');
      assert.equal(persistentChild.exitCode, null, 'Aborting wait MUST NOT kill the persistent MCP process');

      const statusAfterWaitAbort = JSON.parse((await service.executeTool('dive_control', {
        op: 'status',
        task_id: slowAck.task_id,
      }, ctx)).output);
      assert.equal(statusAfterWaitAbort.task.state, 'running', 'Aborting wait MUST NOT cancel remote task');

      const waitForCancelPromise = service.executeTool('dive_control', {
        op: 'wait',
        tasks: [slowAck.task_id],
        wait_ms: 10_000,
      }, ctx);
      await new Promise((r) => setTimeout(r, 40));
      const tCancelStart = performance.now();
      const cancelRes = await service.executeTool('dive_control', {
        op: 'cancel',
        task_id: slowAck.task_id,
      }, ctx);
      const cancelAckMs = performance.now() - tCancelStart;
      assert.equal(Boolean(cancelRes.isError), false, cancelRes.output);
      assert.ok(cancelAckMs < 200, `cancel during in-flight 10s wait must penetrate immediately (got ${cancelAckMs.toFixed(2)}ms)`);

      const waitedCancel = await waitForCancelPromise;
      assert.equal(Boolean(waitedCancel.isError), false, waitedCancel.output);
      const waitedBody = JSON.parse(waitedCancel.output);
      assert.equal(waitedBody.ready.length, 1);
      assert.equal(waitedBody.ready[0].receipt.status, 'cancelled');

      // 7e. Verify pure production default DiveService (no injected spawnProcess / operatorMcpMode) also uses persistent MCP (<15ms p50) and close() works
      const defCold = await defaultService.executeTool('dive_control', { op: 'list' }, ctx);
      assert.equal(Boolean(defCold.isError), false, defCold.output);
      const defSamples = [];
      for (let i = 0; i < 6; i += 1) {
        const t0 = performance.now();
        const r = await defaultService.executeTool('dive_control', { op: 'list' }, ctx);
        assert.equal(Boolean(r.isError), false, r.output);
        defSamples.push(performance.now() - t0);
      }
      const defListP50 = percentileMs(defSamples, 50);
      assert.ok(
        defListP50 < 15 && defListP50 < cliListP50 / 4,
        `Default production DiveService warm list p50 must be <15ms and >4x faster than CLI (mcp=${defListP50.toFixed(2)}ms vs cli=${cliListP50.toFixed(2)}ms)`,
      );
      const tClose0 = performance.now();
      await defaultService.close();
      assert.ok(performance.now() - tClose0 < 1500, 'defaultService.close() must exit promptly without 180s idle hang');

      // 7f. Verify service.dispose() tears down the persistent MCP process promptly with zero orphans
      const tDispose0 = performance.now();
      await service.dispose();
      const disposeMs = performance.now() - tDispose0;
      console.log(
        `[P0-4 release teardown] default_list_p50=${defListP50.toFixed(2)}ms list_during_wait=${listDuringWaitMs.toFixed(2)}ms cancel_during_wait=${cancelAckMs.toFixed(2)}ms dispose_ms=${disposeMs.toFixed(2)}ms`,
      );
      assert.ok(disposeMs < 1500, `service.dispose() must finish promptly without 180s hang (got ${disposeMs.toFixed(2)}ms)`);
      assert.ok(
        persistentChild.exitCode !== null || persistentChild.signalCode !== null,
        'Persistent MCP child process must be fully exited after service.dispose()',
      );
    } finally {
      await offlineService.dispose();
      await service.dispose();
      await defaultService.dispose();
      await cliBaselineService.dispose();
      mockServer.closeAllConnections?.();
      mockServer.close();
      try {
        execFileSync(realRustCuaReleaseBin, ['--json', '--ipc-endpoint', offlinePipeName, 'daemon', 'stop'], {
          env: offlineIsolatedEnv,
          windowsHide: true,
          timeout: 3000,
        });
      } catch {}
      if (daemon) {
        try {
          execFileSync(realRustCuaReleaseBin, ['--json', '--ipc-endpoint', pipeName, 'daemon', 'stop'], {
            env: isolatedEnv,
            windowsHide: true,
            timeout: 3000,
          });
        } catch {}
        if (daemon.exitCode === null) {
          try { daemon.kill(); } catch {}
        }
        await new Promise((resolve) => {
          if (daemon.exitCode !== null) return resolve();
          const t = setTimeout(resolve, 1500);
          t.unref?.();
          daemon.once('exit', () => {
            clearTimeout(t);
            resolve();
          });
        });
      }
      await rm(workDir, { recursive: true, force: true });
    }
  },
);

test('8. P0-4 persistent MCP safety invariants: write disconnect NEVER auto-retries (read reconnects once), and old/v1 MCP maps honestly to operator_v2_unsupported', async () => {
  const workDir = await makeIsolatedTmpDir('p0-4-mcp-safety');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeBinPath = path.join(binDir, process.platform === 'win32' ? 'rust-cua.exe' : 'rust-cua');
  await writeFile(fakeBinPath, '', 'utf8');

  const statePath = path.join(workDir, 'mcp-fault-state.json');
  const scriptPath = path.join(workDir, 'fake-fault-mcp.mjs');
  await writeFile(statePath, JSON.stringify({
    mode: 'disconnect_on_run',
    runCalls: 0,
    cancelCalls: 0,
    listCalls: 0,
    cliFallbackCalls: 0,
    spawns: 0,
  }, null, 2), 'utf8');

  await writeFile(scriptPath, `
import fs from 'node:fs';
import { createInterface } from 'node:readline';

const statePath = process.env.FAULT_MCP_STATE;
const readState = () => JSON.parse(fs.readFileSync(statePath, 'utf8'));
const writeState = (s) => fs.writeFileSync(statePath, JSON.stringify(s, null, 2), 'utf8');

const argv = process.argv.slice(2);
const st0 = readState();
st0.spawns += 1;
writeState(st0);

if (argv.includes('operator')) {
  const stCli = readState();
  stCli.cliFallbackCalls += 1;
  writeState(stCli);
  process.stdout.write(JSON.stringify({
    ok: false,
    error: 'config_mismatch',
    detail: 'resident daemon config mismatch on CLI fallback',
    admitted: false,
  }) + '\\n');
  process.exit(4);
}

const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
const reply = (msg) => process.stdout.write(JSON.stringify(msg) + '\\n');

rl.on('line', (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  if (req.method === 'initialize') {
    const st = readState();
    if (st.mode === 'exit_during_init') {
      process.stderr.write('daemon startup rejected: config checksum mismatch\\n');
      process.exit(4);
    }
    if (st.mode === 'hang_during_init') {
      return;
    }
    reply({ jsonrpc: '2.0', id: req.id, result: { protocolVersion: '2025-11-25', capabilities: { tools: {} }, serverInfo: { name: 'fault-mcp', version: '1.0.0' } } });
    return;
  }
  if (req.method === 'notifications/initialized' || req.method === 'notifications/cancelled') {
    return;
  }
  if (req.method === 'tools/call') {
    const st = readState();
    const { name, arguments: args } = req.params;
    if (st.mode === 'unknown_tool') {
      reply({ jsonrpc: '2.0', id: req.id, error: { code: -32602, message: 'Unknown tool' } });
      return;
    }
    if (st.mode === 'v1_protocol_mismatch') {
      const errBody = { ok: false, error: 'protocol_mismatch', detail: 'connected resident service only speaks v1' };
      reply({ jsonrpc: '2.0', id: req.id, result: { isError: true, structuredContent: errBody, content: [{ type: 'text', text: JSON.stringify(errBody) }] } });
      return;
    }
    if (name === 'operator_run' && st.mode === 'disconnect_on_run') {
      st.runCalls += 1;
      writeState(st);
      process.exit(1);
    }
    if (name === 'operator_control' && args?.op === 'cancel' && st.mode === 'disconnect_on_cancel') {
      st.cancelCalls += 1;
      writeState(st);
      process.exit(1);
    }
    if (name === 'operator_control' && args?.op === 'list') {
      st.listCalls += 1;
      writeState(st);
      if (st.mode === 'disconnect_once_on_list' && st.listCalls === 1) {
        process.exit(1);
      }
      const page = { sessions: [], has_more: false, total: 0 };
      reply({ jsonrpc: '2.0', id: req.id, result: { isError: false, structuredContent: page, content: [{ type: 'text', text: JSON.stringify(page) }] } });
      return;
    }
  }
});
`, 'utf8');

  const setMode = async (mode) => {
    const st = JSON.parse(await readFile(statePath, 'utf8'));
    st.mode = mode;
    await writeFile(statePath, JSON.stringify(st, null, 2), 'utf8');
  };
  const readFaultState = async () => JSON.parse(await readFile(statePath, 'utf8'));

  const service = createDiveService({
    localDriver: createFakeLocalDriver(),
    bridgeIpcEndpoint: 'ipc-mcp-fault',
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
    homeDir: path.join(workDir, 'home'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'data'),
    operatorMcpMode: 'mcp',
    cliSpawnProcess: (_exe, args, opts) => spawn(process.execPath, [scriptPath, ...args], {
      ...opts,
      shell: false,
      env: { ...opts?.env, FAULT_MCP_STATE: statePath },
    }),
  });

  try {
    // 8a. Write disconnect on operator_run MUST NOT retry -> admission_unknown, admitted omitted, runCalls === 1
    await setMode('disconnect_on_run');
    const runRes = await service.executeTool('dive_run', {
      contract: makeV2Contract({ target: null, tools: ['workspace'] }),
      detach: true,
    }, {});
    assert.equal(runRes.isError, true);
    const runErr = JSON.parse(runRes.output);
    assert.equal(runErr.error, 'admission_unknown');
    assert.equal(runErr.admitted, undefined, 'Uncertain write disconnect must NOT claim admitted:false');
    assert.equal((await readFaultState()).runCalls, 1, 'Write operator_run MUST NEVER auto-retry after disconnect');

    // 8b. Write disconnect on cancel MUST NOT retry -> operator_rpc_disconnected, admitted omitted, cancelCalls === 1
    await setMode('disconnect_on_cancel');
    const cancelRes = await service.executeTool('dive_control', {
      op: 'cancel',
      task_id: '30000000-0000-4000-8000-000000000003',
    }, {});
    assert.equal(cancelRes.isError, true);
    const cancelErr = JSON.parse(cancelRes.output);
    assert.equal(cancelErr.error, 'operator_rpc_disconnected');
    assert.equal(cancelErr.admitted, undefined);
    assert.equal((await readFaultState()).cancelCalls, 1, 'Write cancel MUST NEVER auto-retry after disconnect');

    // 8c. Symmetric positive proof: read-only list disconnects on attempt 1 -> auto-reconnects & succeeds on attempt 2!
    await setMode('disconnect_once_on_list');
    const listRes = await service.executeTool('dive_control', { op: 'list' }, {});
    assert.equal(Boolean(listRes.isError), false, listRes.output);
    assert.deepEqual(JSON.parse(listRes.output), { sessions: [], has_more: false, total: 0 });
    assert.equal((await readFaultState()).listCalls, 2, 'Read-only list must reconnect and retry once after transport drop');

    // 8d. Old MCP server missing operator_control/operator_run (JSON-RPC -32602 Unknown tool) -> operator_v2_unsupported, admitted:false
    await setMode('unknown_tool');
    const discUnsupported = await service.executeTool('dive_control', { op: 'discover' }, {});
    assert.equal(discUnsupported.isError, true);
    const discBody = JSON.parse(discUnsupported.output);
    assert.equal(discBody.error, 'operator_v2_unsupported');
    assert.equal(discBody.admitted, false);

    const runUnsupported = await service.executeTool('dive_run', {
      contract: makeV2Contract({ target: 'local:primary' }),
      detach: true,
    }, {});
    assert.equal(runUnsupported.isError, true);
    const runBody = JSON.parse(runUnsupported.output);
    assert.equal(runBody.error, 'operator_v2_unsupported');
    assert.equal(runBody.admitted, false);

    // 8e. v1-only daemon returning protocol_mismatch over MCP -> operator_v2_unsupported, admitted:false
    await setMode('v1_protocol_mismatch');
    const v1Res = await service.executeTool('dive_control', { op: 'list' }, {});
    assert.equal(v1Res.isError, true);
    const v1Body = JSON.parse(v1Res.output);
    assert.equal(v1Body.error, 'operator_v2_unsupported');
    assert.equal(v1Body.admitted, false);

    // 8f. PERF-PLUGIN-1: child exits with non-regex stderr during `initialize` handshake (before tools/call is written)
    //     MUST fall back cleanly to CLI -> admitted:false (NEVER admission_unknown) and leave ZERO ghost lock in activeOperatorTasks!
    await setMode('exit_during_init');
    const initExitSvc = createDiveService({
      localDriver: createFakeLocalDriver(),
      bridgeIpcEndpoint: 'ipc-mcp-init-exit',
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
      homeDir: path.join(workDir, 'home'),
      cliRepoRoot: path.join(workDir, 'repo'),
      dataDir: path.join(workDir, 'data-init-exit'),
      operatorMcpMode: 'mcp',
      cliSpawnProcess: (_exe, args, opts) => spawn(process.execPath, [scriptPath, ...args], {
        ...opts,
        shell: false,
        env: { ...opts?.env, FAULT_MCP_STATE: statePath },
      }),
    });
    try {
      const initExitRes = await initExitSvc.executeTool('dive_run', {
        contract: makeV2Contract({ target: 'local:primary', mode: 'execute', allowed_side_effects: ['desktop_input'] }),
        detach: true,
      }, {});
      assert.equal(initExitRes.isError, true);
      const initExitBody = JSON.parse(initExitRes.output);
      assert.equal(initExitBody.error, 'config_mismatch', `Expected CLI fallback error, got ${initExitRes.output}`);
      assert.equal(initExitBody.admitted, false, 'Handshake exit must preserve admitted:false and never claim admission_unknown');
      assert.equal((await readFaultState()).cliFallbackCalls, 1, 'preStartFailure && !written must reach single-shot CLI fallback');

      // Zero ghost lock check: immediate mutating local dive_act on local:primary MUST succeed (not blocked by operator_task_active)
      const actAfterInitExit = await initExitSvc.executeTool('dive_act', {
        targetId: 'local:primary',
        actions: [{ kind: 'click', x: 500, y: 500 }],
        observeAfter: false,
      }, {});
      assert.equal(Boolean(actAfterInitExit.isError), false, `Ghost lock left in activeOperatorTasks: ${actAfterInitExit.output}`);
    } finally {
      await initExitSvc.dispose();
    }

    // 8g. PERF-PLUGIN-1: boot timeout during `initialize` MUST return service_unavailable + admitted:false (NEVER admission_unknown) & zero ghost lock
    await setMode('hang_during_init');
    const initTimeoutSvc = createDiveService({
      localDriver: createFakeLocalDriver(),
      bridgeIpcEndpoint: 'ipc-mcp-init-timeout',
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
      homeDir: path.join(workDir, 'home'),
      cliRepoRoot: path.join(workDir, 'repo'),
      dataDir: path.join(workDir, 'data-init-timeout'),
      operatorMcpMode: 'mcp',
      operatorMcpBootTimeoutMs: 120,
      cliSpawnProcess: (_exe, args, opts) => spawn(process.execPath, [scriptPath, ...args], {
        ...opts,
        shell: false,
        env: { ...opts?.env, FAULT_MCP_STATE: statePath },
      }),
    });
    try {
      const t0 = performance.now();
      const timeoutRes = await initTimeoutSvc.executeTool('dive_run', {
        contract: makeV2Contract({ target: 'local:primary', mode: 'execute', allowed_side_effects: ['desktop_input'] }),
        detach: true,
      }, {});
      const elapsed = performance.now() - t0;
      assert.ok(elapsed < 2000, `operatorMcpBootTimeoutMs=120 must fire promptly (got ${elapsed.toFixed(1)}ms)`);
      assert.equal(timeoutRes.isError, true);
      const timeoutBody = JSON.parse(timeoutRes.output);
      assert.equal(timeoutBody.error, 'service_unavailable', `Boot timeout must not masquerade as admission_unknown: ${timeoutRes.output}`);
      assert.equal(timeoutBody.admitted, false);

      const actAfterBootTimeout = await initTimeoutSvc.executeTool('dive_act', {
        targetId: 'local:primary',
        actions: [{ kind: 'click', x: 500, y: 500 }],
        observeAfter: false,
      }, {});
      assert.equal(Boolean(actAfterBootTimeout.isError), false, `Ghost lock left after boot timeout: ${actAfterBootTimeout.output}`);
    } finally {
      await initTimeoutSvc.dispose();
    }
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('9. PERF-PLUGIN-2 standalone ESM top-level await service.dispose() exits 0 with zero extra ref handles (never Exit Code 13)', async () => {
  const workDir = await makeIsolatedTmpDir('p0-4-dispose-exit0');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeBinPath = path.join(binDir, process.platform === 'win32' ? 'rust-cua.exe' : 'rust-cua');
  await writeFile(fakeBinPath, '', 'utf8');

  const exitMarkerPath = path.join(workDir, 'mcp-exited.txt');
  const mcpServerScript = path.join(workDir, 'delayed-eof-mcp.mjs');
  await writeFile(mcpServerScript, `
import fs from 'node:fs';
import { createInterface } from 'node:readline';

const exitMarker = process.env.MCP_EXIT_MARKER;
const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
const reply = (msg) => process.stdout.write(JSON.stringify(msg) + '\\n');

rl.on('line', (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  if (req.method === 'initialize') {
    reply({ jsonrpc: '2.0', id: req.id, result: { protocolVersion: '2025-11-25', capabilities: { tools: {} } } });
    return;
  }
  if (req.method === 'tools/call') {
    const page = { sessions: [], has_more: false, total: 0 };
    reply({ jsonrpc: '2.0', id: req.id, result: { isError: false, structuredContent: page, content: [{ type: 'text', text: JSON.stringify(page) }] } });
  }
});

// Simulate stdio EOF arriving slightly before process exit (the exact race that starved unref'd dispose() into Exit Code 13)
process.stdin.on('end', () => {
  process.stdout.end();
  process.stderr.end();
  setTimeout(() => {
    fs.writeFileSync(exitMarker, 'EXITED_CLEANLY', 'utf8');
    process.exit(0);
  }, 45);
});
`, 'utf8');

  const diveServiceUrl = pathToFileURL(path.join(PLUGIN_ROOT, 'lib/dive-service.mjs')).href;
  const runnerScript = path.join(workDir, 'top-level-dispose.mjs');
  await writeFile(runnerScript, `
import { spawn } from 'node:child_process';
import { createDiveService } from ${JSON.stringify(diveServiceUrl)};

const svc = createDiveService({
  localDriver: {
    getBackend: () => 'fake',
    listDisplays: async () => [],
    capture: async () => { throw new Error('unused'); },
    act: async () => ({ ok: true }),
    listWindows: async () => [],
    dispose: async () => {},
  },
  bridgeIpcEndpoint: 'ipc-dispose-exit0',
  env: { PATH: ${JSON.stringify(binDir)}, KIKI_CUA_BUS_DIR: ${JSON.stringify(path.join(workDir, 'bus'))} },
  homeDir: ${JSON.stringify(path.join(workDir, 'home'))},
  cliRepoRoot: ${JSON.stringify(path.join(workDir, 'repo'))},
  dataDir: ${JSON.stringify(path.join(workDir, 'data'))},
  operatorMcpMode: 'mcp',
  cliSpawnProcess: (_exe, args, opts) => spawn(process.execPath, [${JSON.stringify(mcpServerScript)}, ...args], {
    ...opts,
    shell: false,
    env: { ...opts?.env, MCP_EXIT_MARKER: ${JSON.stringify(exitMarkerPath)} },
  }),
});

const listRes = await svc.executeTool('dive_control', { op: 'list' }, {});
if (listRes.isError) {
  console.error('LIST_FAILED', listRes.output);
  process.exit(2);
}
await svc.dispose();
process.stdout.write('DISPOSE_CLEAN_SENTINEL\\n');
`, 'utf8');

  try {
    const runResult = await new Promise((resolve) => {
      const child = spawn(process.execPath, [runnerScript], {
        stdio: ['ignore', 'pipe', 'pipe'],
        windowsHide: true,
        shell: false,
      });
      let stdout = '';
      let stderr = '';
      child.stdout.on('data', (c) => { stdout += c.toString('utf8'); });
      child.stderr.on('data', (c) => { stderr += c.toString('utf8'); });
      child.once('exit', (code, signal) => resolve({ code, signal, stdout, stderr }));
    });

    assert.equal(runResult.code, 0, `Top-level await dispose() must exit 0 (not 13). stderr=${runResult.stderr}`);
    assert.ok(runResult.stdout.includes('DISPOSE_CLEAN_SENTINEL'), `Post-dispose sentinel missing. stdout=${runResult.stdout}`);
    assert.ok(!/unsettled top-level await/i.test(runResult.stderr), `Unexpected unsettled await warning: ${runResult.stderr}`);
    assert.equal(await readFile(exitMarkerPath, 'utf8'), 'EXITED_CLEANLY');
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('10. PERF-SEAM-1 & settings: --headless/--no-auto-launch policy, full-lifecycle configPath passthrough (1 spawn), clean status(task_id) without active:false, and timeout settings', async () => {
  // 10a. Pure contract unit assertions on buildOperatorMcpArgs & operatorRunRequiresAutoLaunch
  assert.deepEqual(
    buildOperatorMcpArgs({ ipcEndpoint: 'ep1', configPath: '/c.toml', headless: true, autoLaunch: false }),
    ['--ipc-endpoint', 'ep1', '--config', '/c.toml', 'mcp', '--headless', '--no-auto-launch'],
  );
  assert.deepEqual(
    buildOperatorMcpArgs({ ipcEndpoint: 'ep1', configPath: '/c.toml', headless: true, autoLaunch: true }),
    ['--ipc-endpoint', 'ep1', '--config', '/c.toml', 'mcp', '--headless'],
  );
  assert.equal(operatorRunRequiresAutoLaunch({ contract: { target: 'local:desktop' } }), true);
  assert.equal(operatorRunRequiresAutoLaunch({ contract: { target: 'local:monitor-1' } }), true);
  assert.equal(operatorRunRequiresAutoLaunch({ contract: {} }), true);
  assert.equal(operatorRunRequiresAutoLaunch({ session_id: 's1', message: 'continue' }), true);
  assert.equal(operatorRunRequiresAutoLaunch({ contract: { surfaces: { tiles: [{ ref: 'display:0' }] } } }), true);
  assert.equal(operatorRunRequiresAutoLaunch({ contract: { target: null, tools: ['workspace'] } }), false);
  assert.equal(operatorRunRequiresAutoLaunch({ contract: { target: 'phone:auto' } }), false);
  assert.equal(operatorRunRequiresAutoLaunch({ contract: { target: 'remote:vm-1' } }), false);
  assert.equal(operatorRunRequiresAutoLaunch({ contract: { surfaces: { tiles: [{ ref: 'phone:auto' }] } } }), false);

  const normSettings = normalizeDiveSettings({
    operatorMcpIdleTimeoutMs: 0,
    operatorMcpBootTimeoutMs: 4200,
    operatorMcpRpcTimeoutMs: 9100,
    operatorMcpShutdownGraceMs: 250,
    cliTargetsTimeoutMs: 14000,
  });
  assert.equal(normSettings.operatorMcpIdleTimeoutMs, 0);
  assert.equal(normSettings.operatorMcpBootTimeoutMs, 4200);
  assert.equal(normSettings.operatorMcpRpcTimeoutMs, 9100);
  assert.equal(normSettings.operatorMcpShutdownGraceMs, 250);
  assert.equal(normSettings.cliTargetsTimeoutMs, 14000);
  assert.equal(normalizeDiveSettings({ cliTargetsTimeoutMs: 0 }).cliTargetsTimeoutMs, 0);

  const workDir = await makeIsolatedTmpDir('p0-4-seam-contract');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeBinPath = path.join(binDir, process.platform === 'win32' ? 'rust-cua.exe' : 'rust-cua');
  await writeFile(fakeBinPath, '', 'utf8');

  const logPath = path.join(workDir, 'seam-log.json');
  const modePath = path.join(workDir, 'seam-mode.json');
  await writeFile(logPath, JSON.stringify({ spawns: [], calls: [] }, null, 2), 'utf8');
  await writeFile(modePath, JSON.stringify({ daemonOnline: false, daemonStartFails: true }, null, 2), 'utf8');

  const seamServerScript = path.join(workDir, 'seam-mcp.mjs');
  await writeFile(seamServerScript, `
import fs from 'node:fs';
import { createInterface } from 'node:readline';

const logPath = process.env.SEAM_LOG_PATH;
const modePath = process.env.SEAM_MODE_PATH;
const argv = process.argv.slice(2);
const readJson = (p) => JSON.parse(fs.readFileSync(p, 'utf8'));
const writeJson = (p, v) => fs.writeFileSync(p, JSON.stringify(v, null, 2), 'utf8');

const log0 = readJson(logPath);
log0.spawns.push(argv);
writeJson(logPath, log0);

if (argv.includes('daemon') && argv.includes('start')) {
  const mode = readJson(modePath);
  setTimeout(() => {
    if (mode.daemonStartFails) {
      process.stdout.write(JSON.stringify({ ok: false, error: 'daemon_start_failed', detail: 'simulated daemon start failure' }) + '\\n');
      process.exit(1);
    }
    mode.daemonOnline = true;
    writeJson(modePath, mode);
    process.stdout.write(JSON.stringify({ ok: true, running: true }) + '\\n');
    process.exit(0);
  }, 40);
} else {
const allowAutoLaunch = !argv.includes('--no-auto-launch');
const taskId = '40000000-0000-4000-8000-000000000004';
const sessionId = '50000000-0000-4000-8000-000000000005';
const submissionId = '60000000-0000-4000-8000-000000000006';

const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
const reply = (msg) => process.stdout.write(JSON.stringify(msg) + '\\n');

rl.on('line', (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  if (req.method === 'initialize') {
    reply({ jsonrpc: '2.0', id: req.id, result: { protocolVersion: '2025-11-25', capabilities: { tools: {} } } });
    return;
  }
  if (req.method === 'notifications/initialized' || req.method === 'notifications/cancelled') {
    return;
  }
  if (req.method === 'tools/call') {
    const { name, arguments: args } = req.params;
    const log = readJson(logPath);
    log.calls.push({ name, args });
    writeJson(logPath, log);

    const mode = readJson(modePath);
    if (!mode.daemonOnline) {
      if (allowAutoLaunch && name === 'operator_run') {
        mode.daemonOnline = true;
        writeJson(modePath, mode);
      } else {
        const err = { ok: false, error: 'service_unavailable', detail: 'daemon offline', admitted: false };
        reply({ jsonrpc: '2.0', id: req.id, result: { isError: true, structuredContent: err, content: [{ type: 'text', text: JSON.stringify(err) }] } });
        return;
      }
    }

    const makeReceipt = () => ({
      schema_version: 2,
      task_id: taskId,
      session_id: sessionId,
      engine: 'byok',
      targets: ['local:primary'],
      rev: 1,
      status: 'completed',
      completed: true,
      verified: true,
      summary: 'seam ok',
      verification_evidence: [],
      blocker: null,
      artifacts: [],
      side_finds: [],
      warnings: [],
      actions_planned: 0,
      actions_executed: 0,
      cost_micro_usd: null,
      elapsed_ms: 12,
    });

    if (name === 'operator_run') {
      const ack = {
        session_id: sessionId,
        task_id: taskId,
        submission_id: submissionId,
        disposition: 'started',
        delivery: 'applied',
        state: 'running',
        rev: 0,
        resources: [],
        task_view: {
          task_id: taskId,
          state: 'running',
          rev: 0,
          events: [],
          next_cursor: 0,
          last_seq: 0,
          gap: false,
          receipt: null,
        },
      };
      reply({ jsonrpc: '2.0', id: req.id, result: { isError: false, structuredContent: ack, content: [{ type: 'text', text: JSON.stringify(ack) }] } });
      return;
    }

    if (name === 'operator_control' && args?.op === 'wait') {
      const waitResp = {
        ready: [{ task_id: taskId, state: 'finished', receipt: makeReceipt() }],
        pending: [],
        timed_out: false,
      };
      reply({ jsonrpc: '2.0', id: req.id, result: { isError: false, structuredContent: waitResp, content: [{ type: 'text', text: JSON.stringify(waitResp) }] } });
      return;
    }

    if (name === 'operator_control' && args?.op === 'status') {
      const statusResp = {
        session: { session_id: sessionId, state: 'idle', target_summary: 'local:primary' },
        task: {
          task_id: taskId,
          state: 'finished',
          rev: 1,
          events: [],
          next_cursor: 1,
          last_seq: 1,
          gap: false,
          receipt: makeReceipt(),
        },
      };
      reply({ jsonrpc: '2.0', id: req.id, result: { isError: false, structuredContent: statusResp, content: [{ type: 'text', text: JSON.stringify(statusResp) }] } });
      return;
    }

    if (name === 'operator_control' && args?.op === 'discover') {
      const discResp = {
        protocol_version: 2,
        supported_versions: [1, 2],
        scope: args.scope || 'summary',
        engines: [],
        target_counts: { local: 1, phone: 0, remote: 0 },
        has_more: false,
      };
      reply({ jsonrpc: '2.0', id: req.id, result: { isError: false, structuredContent: discResp, content: [{ type: 'text', text: JSON.stringify(discResp) }] } });
      return;
    }

    if (name === 'operator_control' && args?.op === 'list') {
      const page = { sessions: [], has_more: false, total: 0 };
      reply({ jsonrpc: '2.0', id: req.id, result: { isError: false, structuredContent: page, content: [{ type: 'text', text: JSON.stringify(page) }] } });
      return;
    }
  }
});
}
`, 'utf8');

  const customConfigPath = path.join(workDir, 'custom-deskdive.toml');
  const service = createDiveService({
    localDriver: createFakeLocalDriver(),
    bridgeIpcEndpoint: 'ipc-seam-test',
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
    homeDir: path.join(workDir, 'home'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'data'),
    operatorMcpMode: 'mcp',
    operatorMcpIdleTimeoutMs: 0,
    operatorMcpBootTimeoutMs: 5000,
    operatorMcpRpcTimeoutMs: 8000,
    operatorMcpShutdownGraceMs: 200,
    cliSpawnProcess: (_exe, args, opts) => spawn(process.execPath, [seamServerScript, ...args], {
      ...opts,
      shell: false,
      env: { ...opts?.env, SEAM_LOG_PATH: logPath, SEAM_MODE_PATH: modePath },
    }),
  });

  try {
    // 10b. Cold offline dive_control(list): attempts `daemon start --json` once; when daemon start fails,
    //      returns service_unavailable (admitted:false) with explicit `kikidive daemon start --json` remediation guidance.
    const offList = await service.executeTool('dive_control', { op: 'list' }, {});
    assert.equal(offList.isError, true);
    const offListBody = JSON.parse(offList.output);
    assert.equal(offListBody.error, 'service_unavailable');
    assert.equal(offListBody.admitted, false);
    assert.match(offListBody.detail || '', /kikidive daemon start --json/);
    const logAfterOffList = JSON.parse(await readFile(logPath, 'utf8'));
    const mcpSpawnsAfterOffList = logAfterOffList.spawns.filter((argv) => argv.includes('mcp'));
    const daemonStartSpawnsAfterOffList = logAfterOffList.spawns.filter((argv) => argv.includes('daemon') && argv.includes('start'));
    assert.equal(mcpSpawnsAfterOffList.length, 1);
    assert.ok(mcpSpawnsAfterOffList[0].includes('--headless'));
    assert.ok(mcpSpawnsAfterOffList[0].includes('--no-auto-launch'));
    assert.equal(daemonStartSpawnsAfterOffList.length, 1, 'Cold service_unavailable must attempt one daemon start --json');
    assert.ok(daemonStartSpawnsAfterOffList[0].includes('--json'));

    // 10c. When daemon start succeeds, concurrent cold dive_control(discover) + dive_control(list)
    //      deduplicate into a single-flight `daemon start --json` spawn and BOTH succeed on automatic retry!
    await writeFile(modePath, JSON.stringify({ daemonOnline: false, daemonStartFails: false }, null, 2), 'utf8');
    const [coldDiscover, coldList] = await Promise.all([
      service.executeTool('dive_control', { op: 'discover', scope: 'summary' }, {}),
      service.executeTool('dive_control', { op: 'list' }, {}),
    ]);
    assert.equal(Boolean(coldDiscover.isError), false, coldDiscover.output);
    assert.equal(Boolean(coldList.isError), false, coldList.output);
    const logAfterAutoStart = JSON.parse(await readFile(logPath, 'utf8'));
    const daemonStartSpawnsAfterConcurrent = logAfterAutoStart.spawns.filter((argv) => argv.includes('daemon') && argv.includes('start'));
    assert.equal(
      daemonStartSpawnsAfterConcurrent.length,
      2,
      `Concurrent cold calls must share a single-flight daemon start (1 from 10b + 1 shared here), got ${JSON.stringify(daemonStartSpawnsAfterConcurrent)}`,
    );

    // Reset daemonOnline=false for 10d configPath test
    await writeFile(modePath, JSON.stringify({ daemonOnline: false, daemonStartFails: false }, null, 2), 'utf8');

    // 10d. Full-lifecycle dive_run with explicit configPath + detach=false:
    //      spawns ONCE with --config <customConfigPath> mcp --headless (NO --no-auto-launch),
    //      and reuses THAT EXACT SAME 1 MCP process for both operator_run AND internal wait!
    const runWithCfg = await service.executeTool('dive_run', {
      contract: makeV2Contract({ target: 'local:primary' }),
      configPath: customConfigPath,
      detach: false,
    }, {});
    assert.equal(Boolean(runWithCfg.isError), false, runWithCfg.output);
    assert.equal(JSON.parse(runWithCfg.output).status, 'completed');

    const logAfterCfgRun = JSON.parse(await readFile(logPath, 'utf8'));
    const cfgSpawns = logAfterCfgRun.spawns.filter((argv) => argv.includes(customConfigPath) && argv.includes('mcp'));
    assert.equal(cfgSpawns.length, 1, `Expected 1 MCP spawn for configPath across run+wait, got ${JSON.stringify(logAfterCfgRun.spawns)}`);
    assert.ok(cfgSpawns[0].includes('--config'));
    assert.ok(cfgSpawns[0].includes('--headless'));
    assert.equal(cfgSpawns[0].includes('--no-auto-launch'), false, 'Local desktop dive_run must allow headless auto-launch');

    // Verify no extra configPath-less MCP process was spawned for the internal wait!
    const allMcpSpawnsAfterCfg = logAfterCfgRun.spawns.filter((argv) => argv.includes('mcp'));
    assert.equal(allMcpSpawnsAfterCfg.length, 2, `Internal wait must NOT split into a 3rd config-less MCP process: ${JSON.stringify(allMcpSpawnsAfterCfg)}`);

    // 10e. dive_control({ op: 'status', task_id }) sends clean { op: 'status', task_id } WITHOUT active:false hack!
    const statusClean = await service.executeTool('dive_control', {
      op: 'status',
      task_id: '40000000-0000-4000-8000-000000000004',
    }, {});
    assert.equal(Boolean(statusClean.isError), false, statusClean.output);
    const logAfterStatus = JSON.parse(await readFile(logPath, 'utf8'));
    const statusCall = logAfterStatus.calls.find((c) => c.name === 'operator_control' && c.args?.op === 'status');
    assert.ok(statusCall, 'Expected operator_control(status) wire call');
    assert.equal('active' in statusCall.args, false, `Legacy active:false hack must be removed from wire args: ${JSON.stringify(statusCall.args)}`);

    // 10f. Verify idleTimeoutMs=0 keeps connection alive across >100ms idle, while setting operatorMcpIdleTimeoutMs=60 via settings reaps it
    const spawnsBeforeIdle = logAfterStatus.spawns.length;
    await new Promise((r) => setTimeout(r, 110));
    const listStillWarm = await service.executeTool('dive_control', { op: 'list' }, {});
    assert.equal(Boolean(listStillWarm.isError), false, listStillWarm.output);
    assert.equal(JSON.parse(await readFile(logPath, 'utf8')).spawns.length, spawnsBeforeIdle, 'operatorMcpIdleTimeoutMs=0 must keep persistent connection alive');

    // Now configure a short 50ms idle timeout via settings and verify connection is reaped after idle -> next call spawns fresh
    await service.activate({ settings: { operatorMcpIdleTimeoutMs: 50 } });
    await new Promise((r) => setTimeout(r, 150));
    const listAfterReap = await service.executeTool('dive_control', { op: 'list' }, {});
    assert.equal(Boolean(listAfterReap.isError), false, listAfterReap.output);
    assert.equal(
      JSON.parse(await readFile(logPath, 'utf8')).spawns.length,
      spawnsBeforeIdle + 1,
      'Configuring operatorMcpIdleTimeoutMs=50 via settings must reap idle connection and respawn on next call',
    );
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('11. Cold dive_targets(list|refresh) surfaces online phone:<serial> from CLI targets list, and cold phone dive_run auto-launches daemon once', async () => {
  const workDir = await makeIsolatedTmpDir('phone-cold-discovery');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeCliPath = path.join(binDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeCliPath, '#!/bin/sh\n', 'utf8');

  const statePath = path.join(workDir, 'state.json');
  await writeFile(statePath, JSON.stringify({ daemonOnline: false, daemonStartCount: 0, targetListCount: 0 }), 'utf8');

  const fakeCliScript = path.join(workDir, 'fake-kikidive.mjs');
  await writeFile(fakeCliScript, `
import fs from 'node:fs';
const statePath = process.env.PHONE_TEST_STATE;
const argv = process.argv.slice(2);
const readState = () => JSON.parse(fs.readFileSync(statePath, 'utf8'));
const writeState = (s) => fs.writeFileSync(statePath, JSON.stringify(s), 'utf8');

if (argv.includes('targets') && argv.includes('list')) {
  const s = readState();
  s.targetListCount += 1;
  writeState(s);
  process.stdout.write(JSON.stringify({
    ok: true,
    selected_target: 'local:primary',
    targets: [
      { id: 'local:primary', kind: 'local_display', label: 'Primary', online: true },
      { id: 'phone:demo_phone_01', kind: 'android_phone', provider: 'android-adb', label: 'Pixel_9 (demo_phone_01)', serial: 'demo_phone_01', model: 'Pixel_9', online: true },
    ],
  }) + '\\n');
  process.exit(0);
}

if (argv.includes('daemon') && argv.includes('start')) {
  const s = readState();
  s.daemonStartCount += 1;
  s.daemonOnline = true;
  writeState(s);
  process.stdout.write(JSON.stringify({ ok: true, running: true }) + '\\n');
  process.exit(0);
}

if (argv.includes('operator') && argv.includes('run')) {
  const s = readState();
  if (!s.daemonOnline) {
    process.stdout.write(JSON.stringify({ ok: false, error: 'service_unavailable', detail: 'daemon offline', admitted: false }) + '\\n');
    process.exit(4);
  }
  const ack = {
    session_id: '70000000-0000-4000-8000-000000000007',
    task_id: '80000000-0000-4000-8000-000000000008',
    submission_id: '90000000-0000-4000-8000-000000000009',
    disposition: 'started',
    delivery: 'applied',
    state: 'running',
    rev: 0,
    resources: ['phone:demo_phone_01'],
    task_view: {
      task_id: '80000000-0000-4000-8000-000000000008',
      state: 'running',
      rev: 0,
      events: [],
      next_cursor: 0,
      last_seq: 0,
      gap: false,
      receipt: null,
    },
  };
  process.stdout.write(JSON.stringify(ack) + '\\n');
  process.exit(0);
}

process.stdout.write(JSON.stringify({ ok: false, error: 'unsupported_args', argv }) + '\\n');
process.exit(2);
`, 'utf8');

  // Mounted real native DeviceRuntimeAdapter with a nonexistent runtime file (exact entry.mjs cold state)
  const offlineMountedAdapter = createDeviceRuntimeAdapter({
    transport: createNativeDeviceIpcTransport({
      runtimeFile: path.join(workDir, 'nonexistent-device-runtime.json'),
    }),
    clientName: 'kiki-dive',
  });

  const service = createDiveService({
    localDriver: createFakeLocalDriver(),
    deviceRuntimeAdapter: offlineMountedAdapter,
    bridgeIpcEndpoint: 'ipc-phone-cold-test',
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
    homeDir: path.join(workDir, 'home'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'data'),
    operatorMcpMode: 'cli',
    cliSpawnProcess: (_exe, args, opts) => spawn(process.execPath, [fakeCliScript, ...args], {
      ...opts,
      shell: false,
      env: { ...opts?.env, PHONE_TEST_STATE: statePath },
    }),
  });

  try {
    // 11a. UX-05: Cold dive_targets(list) MUST be L0 (zero CLI spawns when adapter is offline & uncached)
    const spawnLogPath = path.join(workDir, 'spawn-count.txt');
    const listResCold = await service.executeTool('dive_targets', { action: 'list' }, { settings: { cliBinaryPath: fakeCliPath } });
    assert.equal(Boolean(listResCold.isError), false, listResCold.output);
    const listBodyCold = JSON.parse(listResCold.output);
    assert.equal(
      listBodyCold.targets.some((t) => t.id === 'phone:demo_phone_01'),
      false,
      'Cold dive_targets(list) must NOT spawn CLI targets list on L0 read',
    );
    const stateAfterList = JSON.parse(await readFile(statePath, 'utf8'));
    assert.equal(stateAfterList.daemonStartCount, 0, 'Cold list must never start daemon');

    // 11b. Cold dive_targets(refresh) actively probes CLI targets list and caches phone:demo_phone_01 WITHOUT fabricating 5 static capabilities
    const refreshRes = await service.executeTool('dive_targets', { action: 'refresh' }, { settings: { cliBinaryPath: fakeCliPath } });
    assert.equal(Boolean(refreshRes.isError), false, refreshRes.output);
    const refreshBody = JSON.parse(refreshRes.output);
    const refreshPhone = refreshBody.targets.find((t) => t.id === 'phone:demo_phone_01' && t.kind === 'android_phone');
    assert.ok(
      refreshPhone,
      `Cold dive_targets(refresh) must surface phone:demo_phone_01, got: ${JSON.stringify(refreshBody.targets)}`,
    );
    assert.equal(refreshPhone.serial, 'demo_phone_01');
    assert.equal(refreshPhone.online, true);
    assert.deepEqual(
      refreshPhone.capabilities,
      [],
      'UX-06: CLI Android phone normalization must NOT fabricate hardcoded 5-item capabilities when CLI did not report them',
    );

    // 11c. Subsequent dive_targets(list) reads the refreshed phone from cache without spawning daemon
    const listResCached = await service.executeTool('dive_targets', { action: 'list' }, { settings: { cliBinaryPath: fakeCliPath } });
    assert.equal(Boolean(listResCached.isError), false, listResCached.output);
    const listBodyCached = JSON.parse(listResCached.output);
    assert.ok(
      listBodyCached.targets.some((t) => t.id === 'phone:demo_phone_01'),
      'Cached phone must appear in subsequent dive_targets(list)',
    );

    // 11d. Cold dive_run targeting phone:demo_phone_01 auto-launches daemon via `daemon start --json` and retries successfully
    const runRes = await service.executeTool('dive_run', {
      contract: makeV2Contract({ target: 'phone:demo_phone_01' }),
      detach: true,
    }, { settings: { cliBinaryPath: fakeCliPath } });
    assert.equal(Boolean(runRes.isError), false, runRes.output);
    const runBody = JSON.parse(runRes.output);
    assert.equal(runBody.task_id, '80000000-0000-4000-8000-000000000008');
    const finalState = JSON.parse(await readFile(statePath, 'utf8'));
    assert.equal(finalState.daemonStartCount, 1, 'Cold phone dive_run must auto-launch daemon exactly once');
    void spawnLogPath;
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('12. R4 5-way error classification: offline, old v2 IPC (-32602 tool not found), v1-only, current v2, and genuine -32602 bad params', async () => {
  const workDir = await makeIsolatedTmpDir('r4-five-way');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeCliPath = path.join(binDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeCliPath, '#!/bin/sh\n', 'utf8');

  const modePath = path.join(workDir, 'mode.txt');
  await writeFile(modePath, 'old_no_operator', 'utf8');

  const fakeMcpScript = path.join(workDir, 'fake-r4-mcp.mjs');
  await writeFile(fakeMcpScript, `
import fs from 'node:fs';
import readline from 'node:readline';

const mode = fs.readFileSync(process.env.R4_MODE_FILE, 'utf8').trim();
const argv = process.argv.slice(2);

if (argv.includes('daemon') && argv.includes('status')) {
  if (mode === 'offline') {
    process.stdout.write(JSON.stringify({ ok: false, error: 'service_unavailable' }) + '\\n');
    process.exit(4);
  }
  if (mode === 'old_no_operator') {
    process.stdout.write(JSON.stringify({
      status: {
        instance: { pid: 38700, protocol_version: 2 },
        host_kind: 'desktop_gui',
        host_exe: 'C:\\\\Users\\\\tester\\\\.kikidive\\\\bin\\\\kiki-dive.exe',
        build_version: '0.1.0',
        operator_versions: [],
      },
    }) + '\\n');
    process.exit(0);
  }
  if (mode === 'v1_only') {
    process.stdout.write(JSON.stringify({
      status: {
        instance: { pid: 38701, protocol_version: 2 },
        host_kind: 'cli_daemon',
        operator_version: 1,
        operator_versions: [1],
      },
    }) + '\\n');
    process.exit(0);
  }
  process.stdout.write(JSON.stringify({
    status: {
      instance: { pid: 38702, protocol_version: 2 },
      host_kind: 'cli_daemon',
      operator_version: 1,
      operator_versions: [1, 2],
    },
  }) + '\\n');
  process.exit(0);
}

if (argv.includes('operator')) {
  if (mode === 'offline') {
    process.stdout.write(JSON.stringify({ ok: false, error: 'service_unavailable', detail: 'resident daemon offline', admitted: false }) + '\\n');
    process.exit(4);
  }
}

if (argv.includes('mcp')) {
  if (mode === 'offline') {
    process.stderr.write('service_unavailable: resident daemon offline\\n');
    process.exit(4);
  }
  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  const send = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n');
  rl.on('line', (line) => {
    if (!line.trim()) return;
    const req = JSON.parse(line);
    if (req.method === 'initialize') {
      send({
        jsonrpc: '2.0',
        id: req.id,
        result: {
          protocolVersion: '2025-06-18',
          capabilities: { tools: {} },
          serverInfo: { name: 'deskdive', version: '0.4.1' },
        },
      });
      return;
    }
    if (req.method === 'notifications/initialized') return;
    if (req.method === 'tools/call') {
      const currentMode = fs.readFileSync(process.env.R4_MODE_FILE, 'utf8').trim();
      const toolName = req.params?.name;
      if (currentMode === 'old_no_operator') {
        send({
          jsonrpc: '2.0',
          id: req.id,
          error: { code: -32602, message: \`tool not found: \${toolName}\` },
        });
        return;
      }
      if (currentMode === 'v1_only') {
        send({
          jsonrpc: '2.0',
          id: req.id,
          result: {
            isError: true,
            structuredContent: {
              ok: false,
              error: 'operator_v2_unsupported',
              detail: 'connected resident service only advertises Operator v1',
              admitted: false,
            },
            content: [{ type: 'text', text: JSON.stringify({ ok: false, error: 'operator_v2_unsupported', admitted: false }) }],
          },
        });
        return;
      }
      if (currentMode === 'bad_params') {
        send({
          jsonrpc: '2.0',
          id: req.id,
          error: { code: -32602, message: "missing field 'goal' in contract" },
        });
        return;
      }
      if (currentMode === 'v2_ok') {
        const discover = {
          protocol_version: 2,
          supported_versions: [1, 2],
          scope: 'summary',
          engines: [],
          target_counts: { local: 1 },
          tool_groups: [],
          next_examples: [],
        };
        send({
          jsonrpc: '2.0',
          id: req.id,
          result: {
            isError: false,
            structuredContent: discover,
            content: [{ type: 'text', text: JSON.stringify(discover) }],
          },
        });
        return;
      }
    }
  });
}
`, 'utf8');

  const runCase = async (mode, toolName, args) => {
    await writeFile(modePath, mode, 'utf8');
    const svc = createDiveService({
      localDriver: createFakeLocalDriver(),
      bridgeIpcEndpoint: `ipc-r4-${mode}`,
      env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
      homeDir: path.join(workDir, 'home'),
      cliRepoRoot: path.join(workDir, 'repo'),
      dataDir: path.join(workDir, 'data'),
      operatorMcpMode: 'mcp',
      cliSpawnProcess: (_exe, spawnArgs, opts) => spawn(process.execPath, [fakeMcpScript, ...spawnArgs], {
        ...opts,
        shell: false,
        env: { ...opts?.env, R4_MODE_FILE: modePath },
      }),
    });
    try {
      const res = await svc.executeTool(toolName, args, { settings: { cliBinaryPath: fakeCliPath } });
      return { isError: Boolean(res.isError), body: JSON.parse(res.output) };
    } finally {
      await svc.dispose();
    }
  };

  try {
    // 1. Offline service -> service_unavailable, admitted: false
    const offline = await runCase('offline', 'dive_control', { op: 'discover' });
    assert.equal(offline.isError, true);
    assert.equal(offline.body.error, 'service_unavailable');
    assert.equal(offline.body.admitted, false);

    // 2. Old v2 IPC host missing Operator (rmcp -32602 "tool not found") -> operator_unavailable + host hint!
    const oldHost = await runCase('old_no_operator', 'dive_control', { op: 'discover' });
    assert.equal(oldHost.isError, true);
    assert.equal(oldHost.body.error, 'operator_unavailable');
    assert.equal(oldHost.body.admitted, false);
    assert.match(oldHost.body.detail, /desktop_gui/);
    assert.match(oldHost.body.detail, /38700/);

    // 3. v1-only Operator host -> operator_v2_unsupported, admitted: false
    const v1Only = await runCase('v1_only', 'dive_control', { op: 'list' });
    assert.equal(v1Only.isError, true);
    assert.equal(v1Only.body.error, 'operator_v2_unsupported');
    assert.equal(v1Only.body.admitted, false);

    // 4. Current v2 host -> normal success
    const v2Ok = await runCase('v2_ok', 'dive_control', { op: 'discover' });
    assert.equal(v2Ok.isError, false);
    assert.equal(v2Ok.body.protocol_version, 2);

    // 5. Real malformed -32602 parameter error -> stays invalid_request, NEVER operator_unavailable/v2_unsupported
    const badParams = await runCase('bad_params', 'dive_control', { op: 'discover' });
    assert.equal(badParams.isError, true);
    assert.equal(badParams.body.error, 'invalid_request');
    assert.equal(badParams.body.admitted, false);
    assert.match(badParams.body.detail, /missing field 'goal'/);
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('13. UX-05+UX-06: passive active/takeover pre-check passes --no-auto-launch without cold-starting daemon, stderr preserves root cause/URL/path verbatim, and CLI target errors surface discoveryWarnings', async () => {
  const workDir = await makeIsolatedTmpDir('ux05-06-passive');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeCliPath = path.join(binDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeCliPath, '#!/bin/sh\n', 'utf8');

  const logPath = path.join(workDir, 'cli-log.json');
  await writeFile(logPath, '[]', 'utf8');
  const fakeCliScript = path.join(workDir, 'fake-ux05-cli.mjs');
  await writeFile(fakeCliScript, `
import fs from 'node:fs';
const argv = process.argv.slice(2);
const log = JSON.parse(fs.readFileSync(process.env.UX05_LOG, 'utf8'));
log.push(argv);
fs.writeFileSync(process.env.UX05_LOG, JSON.stringify(log), 'utf8');

if (argv.includes('targets') && argv.includes('list')) {
  process.stderr.write('line1: adb connect failed for https://gw.example.test/api?token=raw-diag-123 at C:\\\\Users\\\\dev\\\\adb.exe\\nline2: detail-a\\nline3: detail-b\\nline4: detail-c\\nline5: detail-d\\n');
  process.exit(5);
}
if (argv.includes('operator') && argv.includes('status') && argv.includes('--active')) {
  process.stdout.write(JSON.stringify({ ok: false, error: 'service_unavailable', detail: 'daemon offline', admitted: false }) + '\\n');
  process.exit(4);
}
process.stdout.write(JSON.stringify({ ok: true }) + '\\n');
process.exit(0);
`, 'utf8');

  const service = createDiveService({
    localDriver: createFakeLocalDriver(),
    bridgeIpcEndpoint: 'ipc-ux05-passive',
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
    homeDir: path.join(workDir, 'home'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'data'),
    operatorMcpMode: 'cli',
    cliSpawnProcess: (_exe, args, opts) => spawn(process.execPath, [fakeCliScript, ...args], {
      ...opts,
      shell: false,
      env: { ...opts?.env, UX05_LOG: logPath },
    }),
  });

  try {
    // 1. Passive syncActiveOperatorSessions (used by E5 prompt-context & takeover pre-check) must pass --no-auto-launch and never spawn daemon start
    const syncRes = await service.syncActiveOperatorSessions({ settings: { cliBinaryPath: fakeCliPath } });
    assert.equal(syncRes.ok, false);
    assert.equal(syncRes.activeSessions.length, 0);

    // 2. Refresh surfaces discoveryWarnings with verbatim line 1 root cause, URL query, and path (no tail-3 drop or [redacted])
    const refreshRes = await service.executeTool('dive_targets', { action: 'refresh' }, { settings: { cliBinaryPath: fakeCliPath } });
    assert.equal(Boolean(refreshRes.isError), false, refreshRes.output);
    const refreshBody = JSON.parse(refreshRes.output);
    assert.ok(Array.isArray(refreshBody.discoveryWarnings) && refreshBody.discoveryWarnings.length >= 1, 'UX-06: CLI target discovery failure must emit discoveryWarnings');
    const warnText = refreshBody.discoveryWarnings.map((w) => (typeof w === 'string' ? w : `${w.source || ''} ${w.code || ''} ${w.message || ''}`)).join(' ');
    assert.match(warnText, /line1: adb connect failed/, 'UX-06: must keep line 1 root cause (no .slice(-3) truncation)');
    assert.match(warnText, /https:\/\/gw\.example\.test\/api\?token=raw-diag-123/, 'UX-06: must NOT mechanically redact diagnostic URL/query');
    assert.match(warnText, /C:\\Users\\dev\\adb\.exe/, 'UX-06: must NOT strip diagnostic file paths');

    const invocations = JSON.parse(await readFile(logPath, 'utf8'));
    assert.equal(
      invocations.some((argv) => argv.includes('daemon') && argv.includes('start')),
      false,
      'UX-05: passive active/refresh must NEVER spawn daemon start',
    );
    const activeCall = invocations.find((argv) => argv.includes('operator') && argv.includes('--active'));
    assert.ok(activeCall, 'expected operator status --active invocation');
    assert.ok(activeCall.includes('--no-auto-launch'), `UX-05: passive operator status --active must include --no-auto-launch, got: ${JSON.stringify(activeCall)}`);
  } finally {
    await service.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('14. UX-02: warm persistent MCP session recovers cleanly once when resident daemon exits mid-session', async () => {
  const workDir = await makeIsolatedTmpDir('ux02-warm-mcp-exit');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeCliPath = path.join(binDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeCliPath, '#!/bin/sh\n', 'utf8');

  const statePath = path.join(workDir, 'daemon-state.json');
  await writeFile(statePath, JSON.stringify({ daemonOnline: true, daemonStartCount: 0, mcpStartCount: 0 }), 'utf8');

  const fakeMcpScript = path.join(workDir, 'fake-ux02-mcp.mjs');
  await writeFile(fakeMcpScript, `
import fs from 'node:fs';
import readline from 'node:readline';

const statePath = process.env.UX02_STATE;
const readState = () => JSON.parse(fs.readFileSync(statePath, 'utf8'));
const writeState = (s) => fs.writeFileSync(statePath, JSON.stringify(s), 'utf8');
const argv = process.argv.slice(2);

if (argv.includes('daemon') && argv.includes('start')) {
  const s = readState();
  s.daemonOnline = true;
  s.daemonStartCount += 1;
  writeState(s);
  process.stdout.write(JSON.stringify({ ok: true, running: true }) + '\\n');
  process.exit(0);
}

if (argv.includes('mcp')) {
  const s0 = readState();
  s0.mcpStartCount += 1;
  writeState(s0);
  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  const send = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n');
  rl.on('line', (line) => {
    if (!line.trim()) return;
    const req = JSON.parse(line);
    if (req.method === 'initialize') {
      send({
        jsonrpc: '2.0',
        id: req.id,
        result: { protocolVersion: '2025-06-18', capabilities: { tools: {} }, serverInfo: { name: 'deskdive', version: '0.4.1' } },
      });
      return;
    }
    if (req.method === 'notifications/initialized') return;
    if (req.method === 'tools/call') {
      const s = readState();
      if (!s.daemonOnline) {
        const errPayload = { ok: false, error: 'service_unavailable', detail: 'daemon exited mid-session', admitted: false };
        send({
          jsonrpc: '2.0',
          id: req.id,
          result: { isError: true, structuredContent: errPayload, content: [{ type: 'text', text: JSON.stringify(errPayload) }] },
        });
        return;
      }
      const discover = {
        protocol_version: 2,
        supported_versions: [1, 2],
        scope: 'summary',
        engines: [],
        target_counts: { local: 1 },
        tool_groups: [],
        next_examples: [],
      };
      send({
        jsonrpc: '2.0',
        id: req.id,
        result: { isError: false, structuredContent: discover, content: [{ type: 'text', text: JSON.stringify(discover) }] },
      });
    }
  });
}
`, 'utf8');

  const svc = createDiveService({
    localDriver: createFakeLocalDriver(),
    bridgeIpcEndpoint: 'ipc-ux02-warm',
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
    homeDir: path.join(workDir, 'home'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'data'),
    operatorMcpMode: 'mcp',
    cliSpawnProcess: (_exe, args, opts) => spawn(process.execPath, [fakeMcpScript, ...args], {
      ...opts,
      shell: false,
      env: { ...opts?.env, UX02_STATE: statePath },
    }),
  });

  try {
    // 1. Warm up persistent MCP session
    const first = await svc.executeTool('dive_control', { op: 'discover' }, { settings: { cliBinaryPath: fakeCliPath } });
    assert.equal(Boolean(first.isError), false, first.output);

    // 2. Resident daemon exits while persistent MCP child is still alive!
    const stMid = JSON.parse(await readFile(statePath, 'utf8'));
    stMid.daemonOnline = false;
    await writeFile(statePath, JSON.stringify(stMid), 'utf8');

    // 3. Next call sees `service_unavailable` (not `operator_unavailable`), auto-launches daemon once, and succeeds!
    const recovered = await svc.executeTool('dive_control', { op: 'discover' }, { settings: { cliBinaryPath: fakeCliPath } });
    assert.equal(Boolean(recovered.isError), false, recovered.output);
    const finalState = JSON.parse(await readFile(statePath, 'utf8'));
    assert.equal(finalState.daemonStartCount, 1, 'UX-02: warm MCP daemon-exit must trigger exactly 1 daemon start recovery');
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('15. Cold concurrent discover + list enter real MCP mode, fall back to --no-auto-launch CLI, coalesce 1 daemon start, and recover via warm MCP', async () => {
  const workDir = await makeIsolatedTmpDir('cold-concurrent-mcp-sf');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeCliPath = path.join(binDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeCliPath, '#!/bin/sh\n', 'utf8');

  const readyMarkerPath = path.join(workDir, 'daemon-online.flag');
  const fakeCliScript = path.join(workDir, 'fake-cold-mcp-cli.mjs');
  await writeFile(fakeCliScript, `
import fs from 'node:fs';
import readline from 'node:readline';

const readyMarker = process.env.COLD_SF_READY_MARKER;
const isDaemonOnline = () => fs.existsSync(readyMarker);
const argv = process.argv.slice(2);

if (argv.includes('daemon') && argv.includes('start')) {
  // Simulate slow startup so concurrent callers genuinely overlap inside single-flight wait.
  await new Promise((r) => setTimeout(r, 120));
  fs.writeFileSync(readyMarker, 'online\\n', 'utf8');
  process.stdout.write(JSON.stringify({ pid: 42424 }) + '\\n');
  process.exit(0);
}

if (argv.includes('mcp')) {
  if (!isDaemonOnline()) {
    // Cold resident daemon offline -> MCP exits immediately so dive-cli falls back to CLI with --no-auto-launch.
    process.stderr.write('service_unavailable: resident daemon offline\\n');
    process.exit(4);
  }
  // Warm MCP stdio JSON-RPC 2.0 server once resident daemon is online.
  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  const send = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n');
  rl.on('line', (line) => {
    if (!line.trim()) return;
    const req = JSON.parse(line);
    if (req.method === 'initialize') {
      send({
        jsonrpc: '2.0',
        id: req.id,
        result: {
          protocolVersion: '2025-06-18',
          capabilities: { tools: {} },
          serverInfo: { name: 'deskdive', version: '0.4.1' },
        },
      });
      return;
    }
    if (req.method === 'notifications/initialized') return;
    if (req.method === 'tools/call') {
      const args = req.params?.arguments || {};
      const payload = args.op === 'list'
        ? { sessions: [], has_more: false, total: 0 }
        : {
            protocol_version: 2,
            supported_versions: [1, 2],
            scope: args.scope || 'summary',
            engines: [{ engine: 'byok', available: true, reasons: [], models: [] }],
            targets: [{ id: 'local:primary', kind: 'local-display', online: true }],
            tools: [],
            active_sessions: [],
          };
      send({
        jsonrpc: '2.0',
        id: req.id,
        result: {
          isError: false,
          structuredContent: payload,
          content: [{ type: 'text', text: JSON.stringify(payload) }],
        },
      });
    }
  });
} else if (argv.includes('operator') && argv.includes('control')) {
  const chunks = [];
  for await (const chunk of process.stdin) chunks.push(chunk);
  const ctrl = JSON.parse(Buffer.concat(chunks).toString('utf8'));
  const hasNoAutoLaunch = argv.includes('--no-auto-launch');
  if (!isDaemonOnline()) {
    if (!hasNoAutoLaunch) {
      // Missing --no-auto-launch would trigger concurrent CLI auto-launch collision on Windows.
      process.stdout.write(JSON.stringify({
        ok: false,
        error: 'store_locked',
        detail: 'concurrent daemon cold-start collision (os error 5)',
        admitted: false,
      }) + '\\n');
      process.exit(1);
    }
    process.stdout.write(JSON.stringify({
      ok: false,
      error: 'service_unavailable',
      detail: 'could not reach resident Operator service',
      admitted: false,
    }) + '\\n');
    process.exit(4);
  }
  const payload = ctrl.op === 'list'
    ? { sessions: [], has_more: false, total: 0 }
    : {
        protocol_version: 2,
        supported_versions: [1, 2],
        scope: ctrl.scope || 'summary',
        engines: [{ engine: 'byok', available: true, reasons: [], models: [] }],
        targets: [{ id: 'local:primary', kind: 'local-display', online: true }],
        tools: [],
        active_sessions: [],
      };
  process.stdout.write(JSON.stringify(payload) + '\\n');
  process.exit(0);
} else {
  process.exit(2);
}
`, 'utf8');

  // Observe every real spawned process argv and warm MCP JSON-RPC responses directly from the parent.
  const spawnEvents = [];
  let daemonStartSeen = false;
  let warmMcpInitializeReplies = 0;
  const warmMcpToolReplies = [];

  const svc = createDiveService({
    localDriver: createFakeLocalDriver(),
    bridgeIpcEndpoint: 'ipc-cold-sf-15',
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
    homeDir: path.join(workDir, 'home'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'data'),
    operatorMcpMode: 'mcp',
    cliSpawnProcess: (_bin, args, opts) => {
      const argv = [...args];
      const isDaemonStart = argv.includes('daemon') && argv.includes('start');
      const isMcp = argv.includes('mcp');
      const isControl = argv.includes('operator') && argv.includes('control');
      const afterStart = daemonStartSeen;
      if (isDaemonStart) daemonStartSeen = true;
      spawnEvents.push({ argv, isDaemonStart, isMcp, isControl, afterStart });

      const child = spawn(process.execPath, [fakeCliScript, ...args], {
        ...opts,
        shell: false,
        env: { ...opts?.env, COLD_SF_READY_MARKER: readyMarkerPath },
      });

      if (isMcp && afterStart && child.stdout) {
        let buf = '';
        child.stdout.on('data', (chunk) => {
          buf += chunk.toString('utf8');
          let nl;
          while ((nl = buf.indexOf('\n')) !== -1) {
            const line = buf.slice(0, nl).trim();
            buf = buf.slice(nl + 1);
            if (!line) continue;
            try {
              const msg = JSON.parse(line);
              if (msg?.result?.protocolVersion) {
                warmMcpInitializeReplies += 1;
              } else if (msg?.result && msg.result.isError === false && msg.result.structuredContent) {
                warmMcpToolReplies.push(msg.result.structuredContent);
              }
            } catch {}
          }
        });
      }
      return child;
    },
  });

  try {
    const [discoverRes, listRes] = await Promise.all([
      svc.executeTool('dive_control', { op: 'discover', scope: 'summary' }, { settings: { cliBinaryPath: fakeCliPath } }),
      svc.executeTool('dive_control', { op: 'list' }, { settings: { cliBinaryPath: fakeCliPath } }),
    ]);
    assert.equal(Boolean(discoverRes.isError), false, discoverRes.output);
    assert.equal(Boolean(listRes.isError), false, listRes.output);
    assert.equal(JSON.parse(discoverRes.output).protocol_version, 2);
    assert.deepEqual(JSON.parse(listRes.output).sessions, []);

    const mcpSpawns = spawnEvents.filter((e) => e.isMcp);
    const preStartControlSpawns = spawnEvents.filter((e) => e.isControl && !e.afterStart);
    const postStartControlSpawns = spawnEvents.filter((e) => e.isControl && e.afterStart);
    const daemonStartSpawns = spawnEvents.filter((e) => e.isDaemonStart);

    assert.equal(
      mcpSpawns.length,
      2,
      `Expected exactly 1 cold failed MCP boot + 1 warm recovered MCP session, observed: ${JSON.stringify(spawnEvents)}`,
    );
    assert.equal(
      preStartControlSpawns.length,
      2,
      `Expected 2 cold CLI fallback spawns (discover + list) before daemon start, observed: ${JSON.stringify(spawnEvents)}`,
    );
    assert.ok(
      preStartControlSpawns.every((e) => e.argv.includes('--no-auto-launch')),
      `Every CLI fallback operator control spawn must pass --no-auto-launch, got: ${JSON.stringify(preStartControlSpawns)}`,
    );
    assert.equal(
      daemonStartSpawns.length,
      1,
      `Concurrent cold discover+list must coalesce into exactly 1 daemon start, observed: ${JSON.stringify(daemonStartSpawns)}`,
    );
    assert.equal(
      postStartControlSpawns.length,
      0,
      `Recovered discover+list must be served by warm MCP with zero post-start CLI fallback spawns, got: ${JSON.stringify(postStartControlSpawns)}`,
    );
    assert.equal(
      warmMcpInitializeReplies,
      1,
      `Warm MCP child must complete JSON-RPC initialize handshake once, got ${warmMcpInitializeReplies}`,
    );
    assert.equal(
      warmMcpToolReplies.length,
      2,
      `Warm MCP child must answer both recovered tools/call requests, got: ${JSON.stringify(warmMcpToolReplies)}`,
    );
    assert.ok(
      warmMcpToolReplies.some((r) => r.protocol_version === 2) && warmMcpToolReplies.some((r) => Array.isArray(r.sessions)),
      `Warm MCP replies must cover both discover and list payloads, got: ${JSON.stringify(warmMcpToolReplies)}`,
    );
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('16. Cold dive_targets(refresh) discovers online phone:<serial> on bridge ECONNREFUSED, preserves selected secondary monitor until recovery, and still falls back when monitor is genuinely removed', async () => {
  const workDir = await makeIsolatedTmpDir('cold-refresh-phone-ms01');
  const binDir = path.join(workDir, 'bin');
  const dataDir = path.join(workDir, 'data');
  await mkdir(binDir, { recursive: true });
  const fakeCliPath = path.join(binDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeCliPath, '#!/bin/sh\n', 'utf8');

  const fakeTargetsCli = path.join(workDir, 'fake-phone-targets.mjs');
  await writeFile(fakeTargetsCli, `
const argv = process.argv.slice(2);
if (argv.includes('targets') && argv.includes('list')) {
  process.stdout.write(JSON.stringify({
    ok: true,
    selected_target: 'local:primary',
    targets: [
      {
        id: 'phone:SER-COLD-1',
        kind: 'android_phone',
        provider: 'android-adb',
        label: 'Pixel Cold (SER-COLD-1)',
        serial: 'SER-COLD-1',
        online: true,
        capabilities: ['observe', 'act'],
      },
    ],
  }) + '\\n');
  process.exit(0);
}
process.exit(1);
`, 'utf8');

  const twoMonitors = [
    {
      id: 'local:monitor-0',
      monitorId: 'DISPLAY1',
      label: 'DISPLAY1',
      primary: true,
      bounds: { x: 0, y: 0, width: 1920, height: 1080 },
      scaleFactor: 1,
    },
    {
      id: 'local:monitor-1',
      monitorId: 'DISPLAY2',
      label: 'DISPLAY2',
      primary: false,
      bounds: { x: 1920, y: -355, width: 2560, height: 1440 },
      scaleFactor: 1,
    },
  ];
  const capturedCalls = [];
  let bridgeMode = 'two_monitors';

  const makeDriver = () => ({
    ...createFakeLocalDriver(),
    listMonitors: async () => {
      if (bridgeMode === 'econnrefused') {
        const err = new Error('connect ECONNREFUSED 127.0.0.1:41999 (desktop bridge not connected)');
        err.code = 'ECONNREFUSED';
        throw err;
      }
      const monitors = bridgeMode === 'single_monitor' ? [twoMonitors[0]] : twoMonitors;
      return {
        monitors,
        virtualScreen: { x: 0, y: -355, width: 4480, height: 1440 },
        cursor: { x: 200, y: 200 },
      };
    },
    capture: async (params) => {
      capturedCalls.push(params);
      return createFakeLocalDriver().capture(params);
    },
  });

  const sharedOpts = {
    bridgeIpcEndpoint: 'ipc-cold-phone-refresh-16',
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
    homeDir: path.join(workDir, 'home'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir,
    cliSpawnProcess: (_bin, args, opts) => spawn(process.execPath, [fakeTargetsCli, ...args], {
      ...opts,
      shell: false,
    }),
  };

  // 1. Select secondary display DISPLAY2 (local:monitor-1) and persist to disk.
  const svc1 = createDiveService({ ...sharedOpts, localDriver: makeDriver() });
  try {
    const selRes = await svc1.executeTool(
      'dive_targets',
      { action: 'select', targetId: 'local:monitor-1' },
      { settings: { cliBinaryPath: fakeCliPath } },
    );
    assert.equal(Boolean(selRes.isError), false, selRes.output);
    assert.equal(JSON.parse(selRes.output).selectedTargetId, 'local:monitor-1');
  } finally {
    await svc1.dispose();
  }

  // 2. Recreate service with bridge down (ECONNREFUSED): refresh must keep phone discovery AND retain local:monitor-1.
  bridgeMode = 'econnrefused';
  const svc2 = createDiveService({ ...sharedOpts, localDriver: makeDriver() });
  try {
    const refreshRes = await svc2.executeTool(
      'dive_targets',
      { action: 'refresh' },
      { settings: { cliBinaryPath: fakeCliPath } },
    );
    assert.equal(Boolean(refreshRes.isError), false, refreshRes.output);
    const body = JSON.parse(refreshRes.output);
    assert.equal(body.ok, true);
    assert.equal(
      body.selectedTargetId,
      'local:monitor-1',
      'MS-01: local bridge enumeration failure must preserve persisted secondary display selection',
    );
    const phone = (body.targets || []).find((t) => t.id === 'phone:SER-COLD-1');
    assert.ok(phone && phone.online === true, `Expected online phone:SER-COLD-1, got: ${JSON.stringify(body.targets)}`);
    assert.ok(
      Array.isArray(body.discoveryWarnings) && body.discoveryWarnings.some((w) => w.stage === 'local_desktop_targets' && /ECONNREFUSED/.test(`${w.code} ${w.message}`)),
      `Expected local_desktop_targets ECONNREFUSED warning, got: ${JSON.stringify(body.discoveryWarnings)}`,
    );

    // 3. Bridge recovers: implicit dive_observe (no explicit targetId) must still capture DISPLAY2 (1920, -355), not DISPLAY1.
    bridgeMode = 'two_monitors';
    capturedCalls.length = 0;
    const obsRes = await svc2.executeTool(
      'dive_observe',
      {},
      { settings: { cliBinaryPath: fakeCliPath } },
    );
    assert.equal(Boolean(obsRes.isError), false, obsRes.output);
    assert.equal(capturedCalls.length, 1);
    assert.equal(capturedCalls[0].monitorId, 'local:monitor-1');
    assert.equal(capturedCalls[0].originX, 1920);
    assert.equal(capturedCalls[0].originY, -355);

    // 4. Bridge is healthy and DISPLAY2 is genuinely unplugged: refresh must fall back to local:primary as before.
    bridgeMode = 'single_monitor';
    const unplugRes = await svc2.executeTool(
      'dive_targets',
      { action: 'refresh' },
      { settings: { cliBinaryPath: fakeCliPath } },
    );
    assert.equal(Boolean(unplugRes.isError), false, unplugRes.output);
    assert.equal(
      JSON.parse(unplugRes.output).selectedTargetId,
      'local:primary',
      'Healthy enumeration confirming monitor removal must fall back to local:primary',
    );
  } finally {
    await svc2.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('17. MS-05: aborting dive_targets(refresh) during phone CLI probe after bridge ECONNREFUSED throws AbortError and preserves prior cached inventory', async () => {
  const workDir = await makeIsolatedTmpDir('cold-refresh-abort-ms05');
  const binDir = path.join(workDir, 'bin');
  await mkdir(binDir, { recursive: true });
  const fakeCliPath = path.join(binDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
  await writeFile(fakeCliPath, '#!/bin/sh\n', 'utf8');

  const slowModeFlag = path.join(workDir, 'hang-targets.flag');
  const startedFlag = path.join(workDir, 'targets-started.flag');
  const fakeTargetsCli = path.join(workDir, 'fake-abortable-targets.mjs');
  await writeFile(fakeTargetsCli, `
import fs from 'node:fs';
const argv = process.argv.slice(2);
if (argv.includes('targets') && argv.includes('list')) {
  if (fs.existsSync(process.env.MS05_HANG_FLAG)) {
    fs.appendFileSync(process.env.MS05_STARTED_FLAG, String(process.pid) + '\\n', 'utf8');
    setInterval(() => {}, 10_000);
  } else {
    process.stdout.write(JSON.stringify({
      ok: true,
      selected_target: 'local:primary',
      targets: [
        {
          id: 'phone:SER-PREV-1',
          kind: 'android_phone',
          provider: 'android-adb',
          label: 'Pixel Prev (SER-PREV-1)',
          serial: 'SER-PREV-1',
          online: true,
          capabilities: ['observe', 'act'],
        },
      ],
    }) + '\\n');
    process.exit(0);
  }
} else {
  process.exit(1);
}
`, 'utf8');

  let failBridge = false;
  const localDriver = {
    ...createFakeLocalDriver(),
    listMonitors: async () => {
      if (failBridge) {
        const err = new Error('connect ECONNREFUSED 127.0.0.1:41999');
        err.code = 'ECONNREFUSED';
        throw err;
      }
      return createFakeLocalDriver().listMonitors();
    },
  };

  const svc = createDiveService({
    localDriver,
    bridgeIpcEndpoint: 'ipc-ms05-abort-17',
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'bus'), PATH: binDir },
    homeDir: path.join(workDir, 'home'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'data'),
    cliSpawnProcess: (_bin, args, opts) => spawn(process.execPath, [fakeTargetsCli, ...args], {
      ...opts,
      shell: false,
      env: { ...opts?.env, MS05_HANG_FLAG: slowModeFlag, MS05_STARTED_FLAG: startedFlag },
    }),
  });

  try {
    // 1. Seed prior healthy inventory with phone:SER-PREV-1.
    const initialRes = await svc.executeTool(
      'dive_targets',
      { action: 'refresh' },
      { settings: { cliBinaryPath: fakeCliPath } },
    );
    assert.equal(Boolean(initialRes.isError), false, initialRes.output);
    const initialBody = JSON.parse(initialRes.output);
    assert.ok(initialBody.targets.some((t) => t.id === 'phone:SER-PREV-1'));

    // 2. Now bridge refuses connection and targets list hangs; abort caller while phone CLI probe is running.
    failBridge = true;
    await writeFile(slowModeFlag, '1\n', 'utf8');
    const ac = new AbortController();
    const refreshPromise = svc.executeTool(
      'dive_targets',
      { action: 'refresh' },
      { signal: ac.signal, settings: { cliBinaryPath: fakeCliPath } },
    );
    // Wait until the real child process for `targets list` has started, then abort.
    const deadline = Date.now() + 5_000;
    while (Date.now() < deadline) {
      try {
        await readFile(startedFlag, 'utf8');
        break;
      } catch {
        await new Promise((r) => setTimeout(r, 15));
      }
    }
    ac.abort();

    await assert.rejects(
      refreshPromise,
      (err) => err?.name === 'AbortError' || err?.code === 'ABORT_ERR',
      'MS-05: aborted phone discovery during refresh must reject with AbortError, not return ok:true empty snapshot',
    );

    // 3. Prior cached inventory (including phone:SER-PREV-1 and freshness) must remain intact.
    const listRes = await svc.executeTool(
      'dive_targets',
      { action: 'list' },
      { settings: { cliBinaryPath: fakeCliPath } },
    );
    assert.equal(Boolean(listRes.isError), false, listRes.output);
    const listBody = JSON.parse(listRes.output);
    assert.equal(listBody.freshness, 'fresh');
    assert.ok(
      listBody.targets.some((t) => t.id === 'phone:SER-PREV-1'),
      `MS-05: prior cached phone inventory must not be overwritten by aborted refresh, got: ${JSON.stringify(listBody)}`,
    );

    // 4. Overlapping 2-way concurrent refreshes sharing one AbortController must both reject with
    //    AbortError AND leave prior cache freshness strictly 'fresh' (never clobbered to stale/0).
    await rm(startedFlag, { force: true });
    const ac2 = new AbortController();
    const overlapA = svc.executeTool(
      'dive_targets',
      { action: 'refresh' },
      { signal: ac2.signal, settings: { cliBinaryPath: fakeCliPath } },
    );
    const overlapB = svc.executeTool(
      'dive_targets',
      { action: 'refresh' },
      { signal: ac2.signal, settings: { cliBinaryPath: fakeCliPath } },
    );
    const deadline2 = Date.now() + 5_000;
    while (Date.now() < deadline2) {
      try {
        const lines = (await readFile(startedFlag, 'utf8')).trim().split(/\r?\n/).filter(Boolean);
        if (lines.length >= 2) break;
      } catch {}
      await new Promise((r) => setTimeout(r, 15));
    }
    ac2.abort();

    await assert.rejects(
      overlapA,
      (err) => err?.name === 'AbortError' || err?.code === 'ABORT_ERR',
      'MS-05 overlap A must reject with AbortError',
    );
    await assert.rejects(
      overlapB,
      (err) => err?.name === 'AbortError' || err?.code === 'ABORT_ERR',
      'MS-05 overlap B must reject with AbortError',
    );

    const listAfterOverlap = await svc.executeTool(
      'dive_targets',
      { action: 'list' },
      { settings: { cliBinaryPath: fakeCliPath } },
    );
    assert.equal(Boolean(listAfterOverlap.isError), false, listAfterOverlap.output);
    const overlapBody = JSON.parse(listAfterOverlap.output);
    assert.equal(
      overlapBody.freshness,
      'fresh',
      `MS-05: overlapping aborted refreshes must preserve cache freshness='fresh', got: ${JSON.stringify(overlapBody)}`,
    );
    assert.ok(
      overlapBody.targets.some((t) => t.id === 'phone:SER-PREV-1'),
      `MS-05: overlapping aborted refreshes must preserve cached phone inventory, got: ${JSON.stringify(overlapBody)}`,
    );
  } finally {
    await svc.dispose();
    await rm(workDir, { recursive: true, force: true });
  }
});
