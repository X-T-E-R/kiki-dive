import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

import {
  ensureDiveDaemonStarted,
  queryDiveCliTargets,
  queryDiveDaemonStatus,
  redactOperatorDiagnosticText,
  runDiveCli,
} from '../lib/dive-cli.mjs';
import { createOperatorMcpPool } from '../lib/operator-mcp-client.mjs';

const CHILD_SCRIPT_SOURCE = `
import { readFileSync } from 'node:fs';

function writeAll(stream, buf) {
  if (!buf || buf.length === 0) return Promise.resolve();
  return new Promise((resolve, reject) => {
    const onError = (err) => {
      stream.off('error', onError);
      reject(err);
    };
    stream.on('error', onError);
    stream.write(buf, () => {
      stream.off('error', onError);
      resolve();
    });
  });
}

const payload = JSON.parse(readFileSync(process.env.R2_C01_PAYLOAD_PATH, 'utf8'));
const outBuf = payload.stdout !== undefined && payload.stdout !== null
  ? Buffer.from(payload.stdout, 'utf8')
  : Buffer.alloc(0);
const errBuf = payload.stderr !== undefined && payload.stderr !== null
  ? Buffer.from(payload.stderr, 'utf8')
  : Buffer.alloc(0);
await Promise.all([writeAll(process.stdout, outBuf), writeAll(process.stderr, errBuf)]);
process.exitCode = Number.isInteger(payload.exitCode) ? payload.exitCode : 0;
`;

function countReplacement(text) {
  return (String(text).match(/\uFFFD/g) || []).length;
}

function makeDummyBinaryPath(workDir) {
  return path.join(workDir, process.platform === 'win32' ? 'kikidive.exe' : 'kikidive');
}

function makePayloadSpawner(childScript, invocations, captureStdout = true) {
  return (file, args, opts) => {
    const child = spawn(process.execPath, [childScript, ...args], opts);
    const outChunks = [];
    const errChunks = [];
    if (captureStdout) {
      child.stdout.on('data', (chunk) => outChunks.push(Buffer.from(chunk)));
    }
    child.stderr.on('data', (chunk) => errChunks.push(Buffer.from(chunk)));
    const exited = new Promise((resolve) => {
      child.once('exit', (code, signal) => resolve({ code, signal }));
    });
    invocations.push({ file, args, opts, child, outChunks, errChunks, exited });
    return child;
  };
}

test('C01-1: runDiveCli decodes multi-byte Chinese UTF-8 across 64 KiB pipe chunks on stdout, stderr and message', async () => {
  const workDir = await mkdtemp(path.join(os.tmpdir(), 'kiki-dive-r2-c01-cli-'));
  try {
    const binaryPath = makeDummyBinaryPath(workDir);
    await writeFile(binaryPath, 'placeholder', 'utf8');
    const childScript = path.join(workDir, 'emit-cli-payload.mjs');
    await writeFile(childScript, CHILD_SCRIPT_SOURCE, 'utf8');
    const payloadPath = path.join(workDir, 'cli-payload.json');

    const stdoutRaw = 'ID:' + '中文诊断输出堆栈'.repeat(10000) + '.END-STDOUT';
    const stderrRaw = 'ER:' + '错误诊断中文堆栈'.repeat(10000) + '.END-STDERR';
    assert.ok(Buffer.byteLength(stdoutRaw, 'utf8') >= 131072);
    assert.ok(Buffer.byteLength(stderrRaw, 'utf8') >= 131072);
    // Prefix byte lengths divisible by 3 align every 3-byte Chinese code point so the 64 KiB pipe
    // boundaries fall inside multi-byte characters for naive per-chunk toString('utf8') decoding.
    assert.equal(Buffer.byteLength('ID:', 'utf8') % 3, 0);
    assert.equal(Buffer.byteLength('ER:', 'utf8') % 3, 0);

    const invocations = [];
    const spawnProcess = makePayloadSpawner(childScript, invocations, true);

    // Case A: exit 0 with non-JSON stdout + stderr surfaces both raw stdout and raw stderr fields.
    await writeFile(payloadPath, JSON.stringify({ stdout: stdoutRaw, stderr: stderrRaw, exitCode: 0 }), 'utf8');
    const res0 = await runDiveCli({
      prompt: 'c01-utf8-stdout-stderr',
      binaryPath,
      headless: true,
      env: { ...process.env, R2_C01_PAYLOAD_PATH: payloadPath },
      timeoutMs: 20_000,
      spawnProcess,
    });

    assert.equal(res0.ok, false);
    assert.equal(res0.code, 'invalid_cli_output');
    assert.equal(countReplacement(res0.message), 0, 'message must contain 0 U+FFFD');
    assert.equal(countReplacement(res0.stdout), 0, 'stdout must contain 0 U+FFFD');
    assert.equal(countReplacement(res0.stderr), 0, 'stderr must contain 0 U+FFFD');
    assert.equal(res0.stdout, stdoutRaw, 'stdout must match original Chinese text verbatim');
    assert.equal(res0.stderr, stderrRaw, 'stderr must match original Chinese text verbatim');

    const invA = invocations[0];
    const rawOutA = Buffer.concat(invA.outChunks);
    const rawErrA = Buffer.concat(invA.errChunks);
    assert.equal(Buffer.compare(rawOutA, Buffer.from(stdoutRaw, 'utf8')), 0, 'raw stdout pipe bytes must match independently');
    assert.equal(Buffer.compare(rawErrA, Buffer.from(stderrRaw, 'utf8')), 0, 'raw stderr pipe bytes must match independently');
    assert.ok(invA.outChunks.length >= 2, `expected multiple stdout pipe chunks, got ${invA.outChunks.length}`);
    assert.ok(invA.errChunks.length >= 2, `expected multiple stderr pipe chunks, got ${invA.errChunks.length}`);
    assert.ok(rawOutA.length >= 131072);
    assert.ok(rawErrA.length >= 131072);
    // Falsifiability guard: naive per-chunk decoding of these real OS pipe chunks corrupts the sample.
    assert.ok(
      countReplacement(invA.outChunks.map((chunk) => chunk.toString('utf8')).join('')) > 0,
      'stdout sample must cross a 64 KiB pipe chunk boundary mid-UTF-8',
    );
    assert.ok(
      countReplacement(invA.errChunks.map((chunk) => chunk.toString('utf8')).join('')) > 0,
      'stderr sample must cross a 64 KiB pipe chunk boundary mid-UTF-8',
    );
    const exitA = await invA.exited;
    assert.equal(exitA.code, 0);
    assert.equal(exitA.signal, null);

    // Case B: exit 3 with structured JSON error on stdout (large Chinese detail) + large Chinese stderr.
    const detailText = '配置解析失败中文详情'.repeat(9000) + '.END-DETAIL';
    let jsonStdout = '';
    let padUsed = '';
    for (let padLen = 0; padLen < 3; padLen += 1) {
      const pad = 'p'.repeat(padLen);
      const candidate = JSON.stringify({ ok: false, code: 'config', pad, detail: detailText });
      const detailIdx = candidate.indexOf(detailText);
      assert.ok(detailIdx > 0);
      if (Buffer.byteLength(candidate.slice(0, detailIdx), 'utf8') % 3 === 0) {
        jsonStdout = candidate;
        padUsed = pad;
        break;
      }
    }
    assert.ok(jsonStdout, 'failed to align JSON detail offset to a 3-byte code point boundary');
    assert.ok(Buffer.byteLength(jsonStdout, 'utf8') >= 131072);
    const stderrRawB = 'ER:' + '报错信息中文详情'.repeat(10000) + '.END-STDERR-B';
    await writeFile(payloadPath, JSON.stringify({ stdout: jsonStdout, stderr: stderrRawB, exitCode: 3 }), 'utf8');

    const res3 = await runDiveCli({
      prompt: 'c01-utf8-json-error',
      binaryPath,
      headless: true,
      env: { ...process.env, R2_C01_PAYLOAD_PATH: payloadPath },
      timeoutMs: 20_000,
      spawnProcess,
    });

    assert.equal(res3.ok, false);
    assert.equal(res3.code, 'config');
    assert.equal(res3.exitCode, 3);
    assert.equal(countReplacement(res3.message), 0, 'message from JSON stdout must contain 0 U+FFFD');
    assert.equal(countReplacement(res3.stderr), 0, 'stderr must contain 0 U+FFFD');
    assert.equal(res3.message, detailText, 'message must match original Chinese detail verbatim');
    assert.equal(res3.error, detailText, 'error mirror must match original Chinese detail verbatim');
    assert.equal(res3.stderr, stderrRawB, 'stderr must match original Chinese stderr verbatim');
    assert.equal(res3.result?.detail, detailText, 'parsed JSON result must retain original Chinese detail');
    assert.equal(res3.result?.pad, padUsed);

    const invB = invocations[1];
    const rawOutB = Buffer.concat(invB.outChunks);
    const rawErrB = Buffer.concat(invB.errChunks);
    assert.equal(Buffer.compare(rawOutB, Buffer.from(jsonStdout, 'utf8')), 0, 'raw JSON stdout bytes must match independently');
    assert.equal(Buffer.compare(rawErrB, Buffer.from(stderrRawB, 'utf8')), 0, 'raw stderr bytes must match independently');
    assert.ok(invB.outChunks.length >= 2, `expected multiple stdout pipe chunks, got ${invB.outChunks.length}`);
    assert.ok(invB.errChunks.length >= 2, `expected multiple stderr pipe chunks, got ${invB.errChunks.length}`);
    assert.ok(
      countReplacement(invB.outChunks.map((chunk) => chunk.toString('utf8')).join('')) > 0,
      'JSON stdout sample must cross a 64 KiB pipe chunk boundary mid-UTF-8',
    );
    assert.ok(
      countReplacement(invB.errChunks.map((chunk) => chunk.toString('utf8')).join('')) > 0,
      'stderr sample must cross a 64 KiB pipe chunk boundary mid-UTF-8',
    );
    const exitB = await invB.exited;
    assert.equal(exitB.code, 3);
    assert.equal(exitB.signal, null);
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('C01-2: createOperatorMcpPool preserves multi-line Chinese stderr, TOML caret alignment, and cleans up child/connection', async () => {
  const workDir = await mkdtemp(path.join(os.tmpdir(), 'kiki-dive-r2-c01-mcp-'));
  const pool = createOperatorMcpPool({ redactDiagnostic: redactOperatorDiagnosticText });
  try {
    const binaryPath = makeDummyBinaryPath(workDir);
    await writeFile(binaryPath, 'placeholder', 'utf8');
    const childScript = path.join(workDir, 'emit-mcp-payload.mjs');
    await writeFile(childScript, CHILD_SCRIPT_SOURCE, 'utf8');
    const payloadPath = path.join(workDir, 'mcp-payload.json');

    const hugeDiagnostic = '配置解析中文诊断'.repeat(6000);
    assert.ok(Buffer.byteLength(hugeDiagnostic, 'utf8') >= 131072);
    const buildStderr = (fieldSpaces) => [
      'kikidive: Invalid model configuration: bad.toml: Invalid configuration TOML: TOML parse error at line 2, column 14',
      '  |',
      `2 | access_method = "查询 ticket=123456&query=x${fieldSpaces}两字段间保留多空格  ${hugeDiagnostic}"`,
      '  |              ^ 非法配置值：保留中文、多空格与插入符列对齐',
      '  |',
      '  = 第4行诊断：字段   名称   值   均原样保留',
    ].join('\n');

    // Align the huge Chinese diagnostic to a byte offset divisible by 3 so real 64 KiB pipe chunks
    // split a multi-byte character inside the MCP stderr stream too.
    let expectedStderr = '';
    for (const extra of ['', ' ', '  ']) {
      const candidate = buildStderr(`   ${extra}`);
      const markerIdx = candidate.indexOf(hugeDiagnostic);
      assert.ok(markerIdx > 0);
      if (Buffer.byteLength(candidate.slice(0, markerIdx), 'utf8') % 3 === 0) {
        expectedStderr = candidate;
        break;
      }
    }
    assert.ok(expectedStderr, 'failed to align MCP stderr diagnostic offset to a 3-byte code point boundary');
    assert.ok(Buffer.byteLength(expectedStderr, 'utf8') >= 131072);
    const expectedNewlines = (expectedStderr.match(/\n/g) || []).length;
    assert.ok(expectedNewlines >= 5);

    await writeFile(payloadPath, JSON.stringify({ stdout: '', stderr: expectedStderr, exitCode: 3 }), 'utf8');

    const pipeEndpoint = `\\\\.\\pipe\\r2-c01-mcp-${process.pid}-${Date.now()}`;
    const configPath = path.join(workDir, 'bad.toml');
    await writeFile(configPath, '[skydive]\naccess_method = "bad"\n', 'utf8');

    const invocations = [];
    const spawnProcess = makePayloadSpawner(childScript, invocations, false);

    const callRes = await pool.callTool({
      binaryPath,
      ipcEndpoint: pipeEndpoint,
      configPath,
      headless: true,
      autoLaunch: false,
      env: { ...process.env, R2_C01_PAYLOAD_PATH: payloadPath },
      hostPlatform: process.platform,
      spawnProcess,
      toolName: 'operator_status',
      args: {},
      timeoutMs: 20_000,
    });

    assert.equal(callRes.ok, false);
    assert.equal(callRes.fallbackToCli, true);
    const error = callRes.error;
    assert.ok(error instanceof Error);
    assert.equal(error.code, 'mcp_disconnected');
    assert.equal(error.exitCode, 3);
    assert.equal(error.preStartFailure, true);
    assert.equal(error.written, false);
    assert.equal(countReplacement(error.stderr), 0, 'MCP error.stderr must contain 0 U+FFFD');
    assert.equal(error.stderr, expectedStderr, 'MCP error.stderr must preserve full multi-line text and spacing');
    assert.equal((error.stderr.match(/\n/g) || []).length, expectedNewlines, 'all internal newlines must be preserved');
    assert.ok(error.stderr.includes('  两字段间保留多空格  '), 'multi-space field alignment must be preserved');
    assert.ok(error.stderr.includes('  |              ^ 非法配置值'), 'TOML caret line alignment must be preserved');
    assert.equal(countReplacement(error.message), 0, 'MCP error.message must contain 0 U+FFFD');
    assert.ok(error.message.includes(expectedStderr), 'MCP error.message must include full multi-line stderr');
    assert.equal((error.message.match(/\n/g) || []).length, expectedNewlines, 'MCP error.message must keep all internal newlines');

    assert.equal(pool.activeCount(), 0, 'failed MCP boot must evict connection');
    assert.equal(
      pool.hasLiveConnection({ binaryPath, ipcEndpoint: pipeEndpoint, configPath, hostPlatform: process.platform }),
      false,
    );
    assert.equal(invocations.length, 1, 'must not spawn extra MCP child processes');
    const inv = invocations[0];
    const rawErr = Buffer.concat(inv.errChunks);
    assert.equal(Buffer.compare(rawErr, Buffer.from(expectedStderr, 'utf8')), 0, 'raw MCP stderr pipe bytes must match independently');
    assert.ok(inv.errChunks.length >= 2, `expected multiple stderr pipe chunks, got ${inv.errChunks.length}`);
    assert.ok(
      countReplacement(inv.errChunks.map((chunk) => chunk.toString('utf8')).join('')) > 0,
      'MCP stderr sample must cross a 64 KiB pipe chunk boundary mid-UTF-8',
    );
    const exitInfo = await inv.exited;
    assert.equal(exitInfo.code, 3);
    assert.equal(exitInfo.signal, null);
    assert.equal(inv.child.exitCode, 3, 'spawned MCP child must have exited');
  } finally {
    await pool.dispose();
    assert.equal(pool.activeCount(), 0, 'pool must have zero active connections after dispose');
    await rm(workDir, { recursive: true, force: true });
  }
});

test('C01-3: sibling CLI readers (targets list, daemon status, daemon start) also decode whole UTF-8 stderr', async () => {
  const workDir = await mkdtemp(path.join(os.tmpdir(), 'kiki-dive-r2-c01-siblings-'));
  try {
    const binaryPath = makeDummyBinaryPath(workDir);
    await writeFile(binaryPath, 'placeholder', 'utf8');
    const childScript = path.join(workDir, 'emit-sibling-payload.mjs');
    await writeFile(childScript, CHILD_SCRIPT_SOURCE, 'utf8');
    const payloadPath = path.join(workDir, 'sibling-payload.json');

    const stderrRaw = 'ER:' + '目标发现与守护状态中文诊断'.repeat(4000) + '.END-SIBLING';
    assert.ok(Buffer.byteLength(stderrRaw, 'utf8') >= 131072);
    assert.equal(Buffer.byteLength('ER:', 'utf8') % 3, 0);
    await writeFile(payloadPath, JSON.stringify({ stdout: '', stderr: stderrRaw, exitCode: 2 }), 'utf8');

    const invocations = [];
    const spawnProcess = makePayloadSpawner(childScript, invocations, true);
    const env = { ...process.env, R2_C01_PAYLOAD_PATH: payloadPath };

    const targetsRes = await queryDiveCliTargets({
      binaryPath,
      env,
      timeoutMs: 20_000,
      spawnProcess,
    });
    assert.equal(targetsRes.ok, false);
    assert.equal(countReplacement(targetsRes.message), 0);
    assert.equal(countReplacement(targetsRes.stderr), 0);
    assert.equal(targetsRes.message, stderrRaw);
    assert.equal(targetsRes.stderr, stderrRaw);

    const statusRes = await queryDiveDaemonStatus({
      binaryPath,
      env,
      timeoutMs: 20_000,
      spawnProcess,
    });
    assert.equal(statusRes.ok, false);
    assert.equal(countReplacement(statusRes.stderr), 0);
    assert.equal(statusRes.stderr, stderrRaw);

    const startRes = await ensureDiveDaemonStarted({
      binaryPath,
      env,
      timeoutMs: 20_000,
      spawnProcess,
      singleFlightMap: new Map(),
    });
    assert.equal(startRes.ok, false);
    assert.equal(countReplacement(startRes.message), 0);
    assert.equal(countReplacement(startRes.stderr), 0);
    assert.equal(startRes.stderr, stderrRaw);
    assert.ok(startRes.message.includes(stderrRaw), 'daemon start failure message must keep full raw stderr');

    assert.equal(invocations.length, 3, 'each CLI reader must spawn exactly one real subprocess');
    for (const inv of invocations) {
      const rawErr = Buffer.concat(inv.errChunks);
      assert.equal(Buffer.compare(rawErr, Buffer.from(stderrRaw, 'utf8')), 0, 'raw stderr pipe bytes must match independently');
      assert.ok(inv.errChunks.length >= 2);
      assert.ok(
        countReplacement(inv.errChunks.map((chunk) => chunk.toString('utf8')).join('')) > 0,
        'stderr sample must cross a 64 KiB pipe chunk boundary mid-UTF-8',
      );
      const exitInfo = await inv.exited;
      assert.equal(exitInfo.code, 2);
      assert.equal(exitInfo.signal, null);
    }
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});
