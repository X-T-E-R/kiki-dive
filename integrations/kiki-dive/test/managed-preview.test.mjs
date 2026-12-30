import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { channel } from 'node:diagnostics_channel';
import { once } from 'node:events';
import { existsSync } from 'node:fs';
import { mkdir, mkdtemp, rm } from 'node:fs/promises';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { panelContext } from './panel-client.mjs';
import { mountPanelBridge } from './preview-fixture.mjs';

// RFB 3.8 loopback peer: send changing full-screen pixels, observe actual PointerEvents.
async function rfbPeer(t) {
  const pointers = [];
  const sockets = new Set();
  const width = 480, height = 270;
  let updates = 0;
  const server = net.createServer(async socket => {
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
    socket.setNoDelay();
    const read = async n => {
      let bytes;
      while (!(bytes = socket.read(n))) {
        if (socket.readableEnded || socket.destroyed) throw new Error('EOF');
        await once(socket, 'readable');
      }
      return bytes;
    };
    try {
      socket.write('RFB 003.008\n');
      assert.equal(String(await read(12)), 'RFB 003.008\n');
      socket.write(Buffer.of(1, 1));
      assert.equal((await read(1))[0], 1);
      socket.write(Buffer.alloc(4));
      await read(1);
      socket.write(Buffer.from('01e0010e2018000100ff00ff00ff10080000000000000003464156', 'hex'));
      const update = Buffer.alloc(16 + width * height * 4);
      Buffer.from('000000010000000001e0010e00000000', 'hex').copy(update);
      while (socket.readable) {
        const kind = (await read(1))[0];
        if (kind === 0) await read(19);
        else if (kind === 2) await read(4 * (await read(3)).readUInt16BE(1));
        else if (kind === 3) {
          await read(9);
          await delay(32);
          update.fill(32 + (++updates % 128), 16);
          socket.write(update);
        } else if (kind === 5) {
          const p = await read(5);
          pointers.push([p[0], p.readUInt16BE(1), p.readUInt16BE(3)]);
        } else if (kind === 4) await read(7);
        else if (kind === 6) await read((await read(7)).readUInt32BE(3));
        else assert.fail(`Unexpected RFB message ${kind}`);
      }
    } catch (error) {
      if (error.message !== 'EOF' && error.code !== 'ECONNRESET') throw error;
    }
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => { for (const socket of sockets) socket.destroy(); server.close(); });
  const address = `127.0.0.1:${server.address().port}`;
  return { address, target: `vnc:${address}`, pointers };
}

async function dragAcrossRefreshes(t, plugin, context) {
  const { address, target, pointers } = await rfbPeer(t);
  const connected = await plugin.handlePanelRequest('lifecycle', { op: 'connect', target, address }, context);
  assert.equal(connected.ok, true, connected.message);
  const selected = await plugin.handlePanelRequest('select', { targetId: target }, context);
  assert.equal(selected.ok, true, selected.message);
  const inputs = [], acks = [], ready = [];
  let screen, frames = 0;
  const { shell, state } = mountPanelBridge(t, async (name, args, port) => {
    if (name === 'screen') assert.equal(args.targetId, target);
    const handle = await plugin.openPanelStream(name, args, {
      sendBinary(bytes) { frames++; port.postMessage(bytes); },
      sendText(msg) {
        if (msg.type === 'inputAck') acks.push(msg);
        if (msg.type === 'ready') ready.push(msg);
        port.postMessage(JSON.stringify(msg));
      },
    }, context);
    if (name === 'input') inputs.push(handle);
    if (name === 'screen') screen = handle;
    port.on('message', msg => msg.__kikiStreamControl === 'close' ? handle.onClose() : handle.onText(msg));
    return handle.result;
  });
  try {
    await t.waitFor(() => assert.ok(inputs.length && state().phase === 'streaming', JSON.stringify(state())), { timeout: 5000 });
    assert.equal(state().actualCodec, 'rect-v1');
    assert.equal(state().targetKey, target);
    const { bindingRef, subscriptionId } = state();
    const fb = shell.frameSink.getRectFramebuffer();
    assert.deepEqual([fb.width, fb.height], [480, 270]);
    assert.ok(fb.rgba[0] > 0);
    const point = { uiX: 30, uiY: 100, layout: { offsetX: 0, offsetY: 0, width: 480, height: 270 }, geometry: state().geometry };
    const { inputRouter } = shell;
    assert.equal(inputRouter.handlePointerDown(point).accepted, true);
    const start = performance.now();
    for (let i = 1; i <= 120; ++i) {
      await delay(Math.max(0, start + i * 1000 / 60 - performance.now()));
      if (i === 10 || i === 65) shell.session.requestKeyframe('test');
      if (i === 35 || i === 90) screen.onText({ type: 'clientStats', bindingRef, fps: 30, dropped: i === 35 ? 1 : 0, presentMs: 0 });
      if (i === 110) screen.onText({ type: 'nudgeFrame' });
      point.uiX += 3;
      assert.equal(inputRouter.handlePointerMove(point).accepted, true);
    }
    assert.equal(inputRouter.handlePointerUp(point).accepted, true);
    await t.waitFor(() => assert.equal(acks.length, 122, JSON.stringify(shell.inputStreamQueue.getStats())), { timeout: 4000 });
    assert.deepEqual(acks.map(a => a.seq), Array.from({ length: 122 }, (_, i) => i + 1));
    for (const ack of acks) assert.ok(ack.ok && ack.executed === 1 && ack.bindingRef === bindingRef, JSON.stringify(ack));
    assert.equal(inputs.length, 1);
    assert.ok(ready.length >= 5 && ready.every(r => r.bindingRef === bindingRef));
    assert.ok(new Set([subscriptionId, ...ready.map(r => r.subscriptionId)]).size >= 6);
    assert.ok(frames > ready.length);
    await t.waitFor(() => assert.equal(pointers.at(-1)?.[0], 0));
    const held = pointers.filter(([mask]) => mask === 1);
    assert.equal(held.length, 121);
    assert.ok(held.every(([, x, y], i) => Math.abs(30 + i * 3 - x) <= 1 && Math.abs(y - 100) <= 1));
    t.diagnostic(`rect-v1 480x270 frames=${frames} refreshes=${ready.length} inputs=${inputs.length} ordered ACK=${acks.length}/122 RFB=${pointers.length} finalMask=${pointers.at(-1)[0]}`);
  } finally { shell.dispose(); }
}

test('managed preview: live RFB drag survives video refresh and deactivate preserves an external lease', { timeout: 45000 }, async t => {
  const binary = process.env.KIKI_DIVE_TEST_BINARY;
  if (!binary) return t.skip('Set KIKI_DIVE_TEST_BINARY to the engine-neutral release executable.');
  const home = await mkdtemp(path.join(os.tmpdir(), 'dive-managed-'));
  const pipe = process.platform === 'win32' ? `\\\\.\\pipe\\dive-${randomUUID()}` : path.join(home, 'main.sock');
  const cfg = path.join(home,'cfg');
  const locks = path.join(home,'locks');
  const runtimeFile = path.join(cfg, 'run/device-ipc.runtime.json');
  const env = { KIKI_HOME: home, KIKIDIVE_HOME: cfg, KIKI_DIVE_CONFIG_DIR: cfg, RUSTCUA_CONFIG_DIR: cfg,
    DESKDIVE_HOME: cfg, RUSTCUA_LOCK_DIR: locks, KIKI_DIVE_DEVICE_RUNTIME_FILE: runtimeFile,
    KIKI_DIVE_DEVICE_IPC_ENDPOINT: '', RUSTCUA_IPC_ENDPOINT: pipe, KIKIDIVE_MANAGED_GRACE_MS: '300',
    KIKI_DIVE_CLI_BIN: '', RUSTCUA_CLI_BIN: '' };
  const previous = { ...process.env };
  Object.assign(process.env, env);
  t.after(async () => {
    for (const k of Object.keys(env)) {
      if (previous[k] === undefined) delete process.env[k]; else process.env[k] = previous[k];
    }
    await rm(home, { recursive: true, force: true, maxRetries: 5 });
  });
  await mkdir(cfg); await mkdir(locks);
  const plugin = await import('../entry.mjs');
  const context = { ...panelContext, userHome: home, kikiHome: home, dataDir: path.join(home, 'data'), settings: { managedCliBinaryPath: binary, deviceRuntimeFile: runtimeFile } };
  const args = ['--json', '--ipc-endpoint', pipe, 'daemon'];
  const status = () => JSON.parse(execFileSync(binary, [...args, 'status'], { windowsHide: true, timeout: 5000 })).status;
  const children = [];
  const observer = ({ process }) => children.push(process);
  const cp = channel('child_process');
  cp.subscribe(observer);
  let other, pid;
  try {
    await plugin.activate(context);
    const state = await plugin.handlePanelRequest('state', {}, context);
    assert.equal(state.capabilities.managedBrowserOwner, true);
    const start = children.find(p => p.spawnargs.includes('--lease'));
    assert.ok(start);
    const { instance, lifecycle_mode } = status();
    assert.equal(lifecycle_mode, 'managed');
    pid = instance.pid;
    other = spawn(binary, [...args, 'attach', '--runtime-instance', instance.nonce], { windowsHide: true, stdio: 'pipe' });
    const lines = createInterface({ input: other.stdout });
    const [receipt] = await once(lines, 'line', { signal: AbortSignal.timeout(5000) });
    assert.equal(JSON.parse(receipt).runtime_instance, instance.nonce);
    await dragAcrossRefreshes(t, plugin, context);
    await plugin.deactivate();
    assert.equal(start.exitCode, 0);
    await delay(600);
    assert.equal(other.exitCode, null);
    assert.equal(status().instance.nonce, instance.nonce);
    await plugin.activate(context);
    await plugin.handlePanelRequest('state', {}, context);
    const attach = children.find(p => p !== other && p.spawnargs.includes('attach'));
    assert.ok(attach);
    await plugin.deactivate();
    assert.equal(attach.exitCode, 0);
    assert.equal(status().instance.nonce, instance.nonce);
    t.diagnostic(`daemon=${pid} runtime=${instance.nonce} startExit=${start.exitCode} attachExit=${attach.exitCode} externalAlive=${other.exitCode === null}`);
  } finally {
    cp.unsubscribe(observer);
    await plugin.deactivate();
    if (other) {
      other.stdin.end();
      await t.waitFor(() => assert.equal(other.exitCode, 0));
    }
    if (pid) {
      await t.waitFor(() => {
        assert.equal(existsSync(runtimeFile), false);
        assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' });
      }, { timeout: 8000 });
      t.diagnostic(`last EOF: externalExit=${other?.exitCode} daemonExited=true discovery=false`);
    }
  }
});
