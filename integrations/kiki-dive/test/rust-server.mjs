import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { writeFile } from 'node:fs/promises';
import path from 'node:path';
import readline from 'node:readline';
import { DEVICE_IPC_PROTOCOL_VERSION } from '../lib/device-runtime-adapter.mjs';
import { sdkRoot as REPO_ROOT, ensureRealRustHarness } from './rust-sdk.mjs';

export function makeUniqueEndpoint(tmpDir, label = 'ipc') {
  const id = randomUUID().slice(0, 12);
  if (process.platform === 'win32') {
    return `\\\\.\\pipe\\kiki-dive-w3b-${label}-${id}`;
  }
  return path.join('/tmp', `w3b-${id}.sock`);
}

export async function writeRuntimeDiscoveryFile(runtimeFile, {
  endpoint,
  runtimeInstance,
  hostToken = null,
  pid = process.pid,
} = {}) {
  const payload = {
    schema_version: 1,
    protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
    endpoint,
    runtime_instance: runtimeInstance,
    pid,
    ...(hostToken ? { host_token: hostToken } : {}),
  };
  await writeFile(runtimeFile, JSON.stringify(payload, null, 2), 'utf8');
  return payload;
}

export async function startRealRustDeviceServer({ endpoint, hostToken = 'isolated-host-tok', twoMonitors = false }) {
  const binPath = ensureRealRustHarness();
  const child = spawn(binPath, [endpoint, hostToken, twoMonitors ? 'two' : 'one'], {
    cwd: REPO_ROOT,
    stdio: ['pipe', 'pipe', 'pipe'],
    windowsHide: true,
  });

  let stderr = '';
  child.stderr.on('data', (d) => { stderr += d.toString(); });

  const rl = readline.createInterface({ input: child.stdout });
  const lineQueue = [];
  const waiters = [];
  rl.on('line', (line) => {
    if (waiters.length > 0) {
      const resolve = waiters.shift();
      resolve(line);
    } else {
      lineQueue.push(line);
    }
  });

  const nextLine = () => {
    if (lineQueue.length > 0) return Promise.resolve(lineQueue.shift());
    return new Promise((resolve, reject) => {
      const onExit = (code) => {
        reject(new Error(`Real Rust DeviceIpcServer exited early (code=${code}, stderr=${stderr})`));
      };
      child.once('exit', onExit);
      waiters.push((line) => {
        child.off('exit', onExit);
        resolve(line);
      });
    });
  };

  const boot = JSON.parse(await nextLine());
  assert.equal(boot.ready, true);

  let closed = false;
  return {
    boot,
    pid: boot.pid,
    runtimeInstance: boot.runtime_instance,
    binding: boot.binding,
    targets: boot.targets,
    async cmd(name) {
      child.stdin.write(`${name}\n`);
      return JSON.parse(await nextLine());
    },
    async state() {
      return this.cmd('state');
    },
    async close() {
      if (closed) return;
      closed = true;
      if (child.exitCode === null && child.signalCode === null) {
        await new Promise((resolve) => {
          const timer = setTimeout(() => child.kill(), 3000);
          child.once('exit', () => {
            clearTimeout(timer);
            resolve();
          });
          child.stdin.end('quit\n');
        });
      }
      rl.close();
      assert.equal(child.exitCode, 0, `Rust server ${boot.pid} exited abnormally: ${stderr}`);
    },
  };
}

export async function waitForRuntimeState(rust, check) {
  const deadline = Date.now() + 3000;
  let state;
  do {
    state = await rust.state();
    if (check(state)) return state;
    await new Promise((resolve) => setTimeout(resolve, 10));
  } while (Date.now() < deadline);
  assert.fail(`Rust state did not settle: ${JSON.stringify(state)}`);
}
