import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { EventEmitter } from 'node:events';
import { copyFile, mkdir, mkdtemp, readdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';
import { PassThrough } from 'node:stream';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';
import { buildNeutralDigestIndex, stageNeutralBundle, stagePluginBundle } from '../../../scripts/stage-neutral-release.mjs';
import { createNativeDeviceIpcTransport, decodeMsgPack, encodeMsgPack } from '../lib/device-ipc-transport.mjs';
import { buildBindingFromTargetRecord, createDeviceRuntimeAdapter, decodeWatchEvent, jsonSafeClone } from '../lib/device-runtime-adapter.mjs';
import { createDiveService } from '../lib/dive-service.mjs';
import { installKikiDivePrerequisite, sha256Hex } from '../lib/prerequisite-installer.mjs';
import { computeContextualCapabilities } from '../preview/control-badge.mjs';
import { createCoalescingInputQueue, createInputRouter } from '../preview/input-router.mjs';
import { createTargetPicker } from '../preview/target-picker.mjs';
import { inputClient, panelContext } from './panel-client.mjs';
import { mountPanelStreams } from './preview-fixture.mjs';
import { sdkRoot } from './rust-sdk.mjs';
import { makeUniqueEndpoint, startRealRustDeviceServer, waitForRuntimeState, writeRuntimeDiscoveryFile } from './rust-server.mjs';

const root = path.resolve(import.meta.dirname, '..');
const tsRoot = process.env.KIKI_TS_SOURCE;
const p1hRoot = process.env.KIKI_TS_P1H_SOURCE;
const A = 'local:primary';
const B = 'local:monitor-1';
const ctx = { ...panelContext, workspaceId: 'ws', sessionId: 'one', principal: 'user' };
const screenArgs = { targetId: A, awaitClientReady: true, offers: ['jpeg'], fps: 12 };
const down = { kind: 'pointer_down', gesturePhase: 'begin', norm1000X: 310, norm1000Y: 420, button: 'left' };
const up = { ...down, kind: 'pointer_up', gesturePhase: 'end' };

async function loadHost(t, source) {
  const core = path.resolve(source, 'packages/agent-core-v2');
  const require = createRequire(path.join(core, 'package.json'));
  const unregister = require('tsx/esm/api').register();
  t.after(unregister);
  const load = file => import(pathToFileURL(path.resolve(core, file)));
  return {
    ...await load('src/app/plugin/host.ts'),
    ...await load('src/app/plugin/manifest.ts'),
    ...await load(require.resolve('@kiki/protocol')),
  };
}

async function tempHome(t) {
  const home = await mkdtemp(path.join(os.tmpdir(), 'dive-w1-'));
  t.after(() => rm(home, { recursive: true, force: true, maxRetries: 3 }));
  return home;
}

async function rustFixture(t) {
  const home = await tempHome(t);
  const runtimeFile = path.join(home, 'device.json');
  const endpoint = makeUniqueEndpoint(home);
  const hostToken = randomUUID();
  const rust = await startRealRustDeviceServer({ endpoint, hostToken, twoMonitors: true });
  t.after(() => rust.close());
  await writeRuntimeDiscoveryFile(runtimeFile, { endpoint, hostToken, pid: rust.pid, runtimeInstance: rust.runtimeInstance });
  const settings = { deviceRuntimeFile: runtimeFile, cliBinaryPath: path.join(home, 'absent.exe') };
  const tr = createNativeDeviceIpcTransport({ runtimeFile, homeDir: home, env: {} });
  const adapter = createDeviceRuntimeAdapter({ transport: tr });
  return { home, runtimeFile, rust, settings, tr, adapter };
}

function cli(command, args, cwd) {
  execFileSync(command, args, { cwd, windowsHide: true, timeout: 30000 });
}

async function packageRelease(home) {
  const artifactsDir = path.join(home, 'artifacts');
  await mkdir(artifactsDir);
  const { meta } = await stagePluginBundle({ outDir: home });
  const version = meta.prerequisiteVersion;
  const target = 'x86_64-pc-windows-msvc';
  const binaryPath = process.env.KIKI_DIVE_TEST_BINARY || path.resolve(root, '../../../../workspace/target/release/kikidive.exe');
  const scrcpyAssetsDir = path.join(sdkRoot, 'crates/divekit-devices-android/assets');
  await stageNeutralBundle({ version, target, binaryPath, scrcpyAssetsDir, outDir: home });
  const zip = path.join(artifactsDir, `kiki-dive-plugin-v${meta.version}.zip`);
  const archive = path.join(artifactsDir, `kikidive-neutral-${target}.zip`);
  for (const [out, dir] of [[zip, meta.id], [archive, version]]) {
    if (process.platform === 'win32') cli(path.join(process.env.SystemRoot, 'System32/tar.exe'), ['-a', '--options', 'zip:compression=store', '-cf', out, dir], home);
    else cli('zip', ['-qr', out, dir], home);
  }
  const { manifest } = await buildNeutralDigestIndex({ version, artifactsDir,
    outManifestPath: path.join(artifactsDir, 'neutral-assets-manifest.json'), outSumsPath: path.join(artifactsDir, 'SHA256SUMS-neutral') });
  assert.equal(manifest.plugin.sha256, sha256Hex(await readFile(zip)));
  assert.equal(manifest.minPluginVersion, meta.version);
  const unpack = path.join(home, 'unpack');
  await mkdir(unpack);
  if (process.platform === 'win32') cli(path.join(process.env.SystemRoot, 'System32/tar.exe'), ['-xf', zip], unpack);
  else cli('unzip', ['-q', zip], unpack);
  return { plugin: path.join(unpack, meta.id), manifest, artifactsDir, binaryPath, target };
}

function makeHost(api, kiki, home) {
  return new api.PluginHost('kiki-dive', kiki.entry, kiki.tools, undefined, undefined, { resident: true }, home);
}

test('W1 A1–A4: publish ZIP → TS parser, PluginHost install & rollback, E12 protocol', { timeout: 120000 }, async t => {
  if (!tsRoot) return t.skip('Set KIKI_TS_SOURCE to the Kiki TS source tree for the PluginHost install test.');
  const api = await loadHost(t, tsRoot);
  const home = await tempHome(t);
  const { plugin, artifactsDir, binaryPath, manifest, target } = await packageRelease(home);
  const parsed = await api.parseManifest(plugin);
  assert.deepEqual(parsed.diagnostics, []);
  assert.equal(parsed.manifest.prerequisites.items[0].setting, 'managedCliBinaryPath');
  const file = path.join(plugin, 'kimi.plugin.json');
  const original = await readFile(file, 'utf8');
  const raw = JSON.parse(original);
  assert.ok(Buffer.byteLength(JSON.stringify(raw['x-kiki'].tools)) <= 15600);
  assert.ok((await stat(path.join(plugin, 'panel.html'))).size <= 262144);
  raw['x-kiki'].panels[0].icon = 'panel';
  await writeFile(file, JSON.stringify(raw));
  assert.match(JSON.stringify((await api.parseManifest(plugin)).diagnostics), /Unrecognized key.*icon/);
  delete raw['x-kiki'].panels[0].icon;
  raw['x-kiki'].prerequisites.items[0].dependsOn = ['nonexistent'];
  await writeFile(file, JSON.stringify(raw));
  assert.match(JSON.stringify((await api.parseManifest(plugin)).diagnostics), /Invalid x-kiki.prerequisites/);
  await writeFile(file, original);

  const data = path.join(home, 'plugins/data/kiki-dive');
  const destination = path.join(data, `kikidive-${manifest.version}.exe`);
  const jar = path.join(data, 'assets/scrcpy-server-v4.0.jar');
  const host = makeHost(api, parsed.manifest.kiki, home);
  const settings = { cliBinaryPath: path.join(home, 'explicit.exe'), deviceRuntimeFile: path.join(home, 'none') };
  const key = 'KIKI_DIVE_PREREQUISITE_ASSET_DIR';
  const prev = process.env[key];
  process.env[key] = artifactsDir;
  try {
    await host.activate({}, home, data);
    const cold = await describe(api, host, settings);
    assert.equal(cold.dotTone, 'idle');
    const result = await host.installPrerequisite(destination);
    assert.equal(result, destination);
    assert.equal(sha256Hex(await readFile(result)), sha256Hex(await readFile(binaryPath)));
    assert.equal(sha256Hex(await readFile(jar)), '84924bd564a1eb6089c872c7521f968058977f91f5ff02514a8c74aff3210f3a');
    await writeFile(jar, 'old jar');
    await writeFile(destination, 'previous version');
    const before = await readdir(data);
    const options = { localAssetDir: artifactsDir, assetManifest: manifest, platform: 'win32', arch: 'x64' };
    const input = { consent: true, destination };
    await assert.rejects(installKikiDivePrerequisite(input, { ...options, _onBeforeBinarySwap: async () => {
      assert.ok((await stat(jar)).size > 1000);
      throw new Error('binary swap denied');
    } }), /binary swap denied/);
    assert.equal(await readFile(jar, 'utf8'), 'old jar');
    assert.equal(await readFile(destination, 'utf8'), 'previous version');
    assert.deepEqual(await readdir(data), before);
    manifest.targets[target].sha256 = '0'.repeat(64);
    await assert.rejects(installKikiDivePrerequisite(input, options), { code: 'prerequisite_sha256_mismatch' });
    assert.deepEqual(await readdir(data), before);
    assert.equal(await host.installPrerequisite(destination), destination);
    assert.equal(sha256Hex(await readFile(destination)), sha256Hex(await readFile(binaryPath)));
  } finally {
    await host.stopAndWait();
    if (prev === undefined) delete process.env[key]; else process.env[key] = prev;
  }
});

async function describe(api, host, settings, scope = {}) {
  const res = await host.invokeSlot({ pluginId: 'kiki-dive', generation: 1, slot: 'E12:server-gui-slots', payload: { kind: 'describe' }, ...scope }, settings);
  assert.equal(res.pluginId, 'kiki-dive');
  assert.deepEqual(res.value.routes.map(r => [r.method, r.subpath]), [['GET', '/preview/state'], ['POST', '/preview/frame']]);
  const slots = res.value.guiSlots.map(item => api.pluginGuiSlotDeclarationSchema.parse(item));
  return slots.find(item => item.slot === 'status-capsule');
}

function waitMessage(stream, predicate) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => { off(); reject(new Error('Missing stream response')); }, 5000);
    const off = stream.onText(raw => {
      const msg = JSON.parse(raw);
      if (predicate(msg)) { clearTimeout(timer); off(); resolve(msg); }
    });
  });
}

test('W1 P1-H: real mounted streams → Rust 60Hz, input-only EOF, E12, physical stop aborts the bound tool', { timeout: 45000 }, async t => {
  if (!p1hRoot) return t.skip('Set KIKI_TS_P1H_SOURCE to the Kiki TS P1-H source tree for the mounted stream test.');
  const api = await loadHost(t, p1hRoot);
  const { home, rust, settings } = await rustFixture(t);
  const { manifest } = await api.parseManifest(root);
  const host = makeHost(api, manifest.kiki, home);
  const scope = { workspaceId: ctx.workspaceId, sessionId: ctx.sessionId, panelInstanceId: ctx.panelInstanceId, principal: ctx.principal };
  const open = (name, args) => host.openPanelStream('preview', name, args, settings, scope);
  try {
    await host.activate(settings, home, path.join(home, 'data'));
    const catalog = await open('catalog', {});
    assert.equal(catalog.result.mode, 'watch');
    await assert.rejects(host.openPanelStream('preview', 'input', {}, settings, {}), /[Mm]ounted panel/);
    const capsule = () => describe(api, host, settings, { workspaceId: scope.workspaceId, sessionId: scope.sessionId });
    assert.equal((await capsule()).dotTone, 'ok');
    const screen = await open('screen', screenArgs);
    const input = await open('input', { bindingRef: screen.result.bindingRef });
    let frameCount = 0;
    const first = Promise.withResolvers();
    screen.onBinary(bytes => { frameCount++; first.resolve(bytes); });
    await delay(150);
    assert.equal(frameCount, 0);
    screen.sendText(JSON.stringify({ type: 'clientReady' }));
    assert.equal((await first.promise).subarray(0, 4).toString('hex'), '4b440201');
    const acks = [];
    const queue = createCoalescingInputQueue({ send(envelope, seq) {
      input.sendText(JSON.stringify({ type: 'humanAction', seq, bindingRef: envelope.bindingRef, kind: envelope.kind,
        phase: envelope.gesturePhase, gestureId: envelope.gestureId, payload: { inputEnvelope: envelope } }));
    } });
    const router = createInputRouter({ onEmitInput: envelope => queue.enqueue(envelope) });
    router.setBinding({ ...screen.result, leaseEpoch: screen.result.control.epoch });
    router.setSessionPhase('streaming');
    const point = { uiX: 10, uiY: 100, layout: { offsetX: 0, offsetY: 0, width: 800, height: 600 }, geometry: { sourceWidth: 800, sourceHeight: 600 } };
    input.onText(raw => {
      const ack = JSON.parse(raw);
      const env = queue.handleAck(ack);
      if (env && ack.control) router.setBinding({ leaseEpoch: ack.control.epoch });
      acks.push(ack);
    });
    assert.equal(router.handlePointerDown(point).accepted, true);
    const start = performance.now();
    for (let i = 1; i <= 180; ++i) {
      await delay(Math.max(0, i * 1000 / 60 - (performance.now() - start)));
      point.uiX = 10 + 3 * i;
      assert.equal(router.handlePointerMove(point).accepted, true);
    }
    assert.equal(router.handlePointerUp(point).accepted, true);
    const drag = await waitForRuntimeState(rust, state => state.calls.at(-1)?.release);
    assert.equal(drag.calls.at(-2).move.point.x, 0.688);
    assert.deepEqual(drag.held_buttons, []);
    assert.ok(acks.every(ack => ack.ok), JSON.stringify(acks.filter(ack => !ack.ok)));
    assert.equal(queue.getStats().sentCount + queue.getStats().coalescedCount, 182);
    router.handlePointerDown(point);
    await waitForRuntimeState(rust, s => s.held_buttons.includes('left'));
    input.close();
    await waitForRuntimeState(rust, s => !s.has_active_gesture && !s.held_buttons.length && s.subscribers_primary === 1);
    await rust.cmd('manual_lock');
    await host.requestPanel('state', {}, settings, undefined, scope);
    assert.equal((await capsule()).valueText, 'Takeover');
    await rust.cmd('release_takeover');
    const transition = waitMessage(catalog, m => m.type === 'catalogEvent' && m.event.kind === 'emergency' && m.event.latched);
    await rust.cmd('estop');
    await transition;
    assert.equal((await capsule()).dotTone, 'error');
    const cleared = waitMessage(catalog, m => m.requestId === 'clear');
    catalog.sendText(JSON.stringify({ type: 'clear_emergency_stop', requestId: 'clear' }));
    assert.equal((await cleared).confirmed, true);
    assert.equal((await rust.state()).latched, false);
    assert.notEqual((await capsule()).dotTone, 'error');
    screen.close();
    catalog.close();
    await host.execute('dive_observe', { targetId: A }, new AbortController().signal, undefined, settings,
      { workspaceId: scope.workspaceId, sessionId: scope.sessionId, agentId: 'agent' });
    const task = host.execute('dive_act', { targetId: A, actions: [{ kind: 'wait', ms: 4000 }], observeAfter: false },
      new AbortController().signal, undefined, settings, { workspaceId: scope.workspaceId, sessionId: scope.sessionId, agentId: 'agent' });
    const interrupted = task.then(value => ({ value }), error => ({ error }));
    await t.waitFor(() => assert.ok([...host.pending.values()].some(call =>
      call.binding?.runtimeInstance === rust.runtimeInstance && call.binding.domains.includes('all'))), { timeout: 5000 });
    await rust.cmd('estop');
    const outcome = await interrupted;
    assert.equal(outcome.error?.name, 'PluginControlAbortError', JSON.stringify(outcome.value));
  } finally { await host.stopAndWait(); }
});

test('W1 P3: hidden selection without disconnect switches the live stream before resuming', async t => {
  const { shell, screens, state, catalog, post, present } = await mountPanelStreams(t);
  const controls = [];
  screens[0].port.on('message', msg => controls.push(typeof msg === 'string' ? JSON.parse(msg) : msg));
  await present(screens[0], Uint8Array.of(210, 14, 20, 255));
  post({ kind: 'visibility', visible: false });
  catalog.postMessage({ type: 'catalogEvent', event: { kind: 'selection', selected: B, rev: 2 } });
  await t.waitFor(() => assert.equal(shell.picker.getViewModel().selectedKey, B));
  assert.equal(state().phase, 'paused');
  assert.equal(state().hasActiveStream, true);
  assert.equal(state().targetKey, A);
  assert.equal(screens.length, 1);
  post({ kind: 'visibility', visible: true });
  assert.deepEqual(screens.map(s => s.key), [A, B]);
  await t.waitFor(() => assert.equal(state().hasActiveStream, true));
  assert.equal(state().targetKey, B);
  assert.equal(state().phase, 'connecting');
  assert.equal(state().awaitingFirstFrame, true);
  await t.waitFor(() => assert.equal(controls.at(-1)?.__kikiStreamControl, 'close'));
  assert.deepEqual(controls.filter(c => c.type === 'pause').map(c => c.paused), [true]);
  await present(screens[1], Uint8Array.of(20, 77, 145, 255));
});

async function direct(t) {
  const fx = await rustFixture(t);
  const { tr, adapter, home, settings } = fx;
  const service = createDiveService({ deviceRuntimeAdapter: adapter, dataDir: home, homeDir: home, env: {} });
  let gate;
  const exchange = tr.exchange;
  tr.exchange = async (env, opts) => {
    if (gate && gate.op === env.request.op) {
      const held = gate;
      gate = null;
      held.started.resolve();
      await held.release.promise;
    }
    return exchange(env, opts);
  };
  await service.activate({ settings });
  t.after(() => service.dispose());
  const events = [];
  const catalog = await service.openPanelStream('catalog', {}, { sendText: msg => events.push(msg) }, ctx);
  return { ...fx, service, events, catalog, hold(op) {
    gate = { op, started: Promise.withResolvers(), release: Promise.withResolvers() };
    return gate;
  } };
}

test('W1: pause during refresh, selection change and runtime replacement retire old input bindings', async t => {
  const { rust, service, adapter } = await direct(t);
  const paused = await inputClient(service, ctx);
  const before = (await rust.state()).n;
  paused.view.onText({ type: 'requestKeyframe' });
  paused.view.onText({ type: 'pause', paused: true });
  assert.equal((await paused.send(down)).code, 'stale_binding_ref');
  paused.close();
  const switched = await inputClient(service, ctx);
  assert.equal((await service.handlePanelRequest('select', { targetId: B }, ctx)).ok, true);
  assert.equal((await switched.send(down)).code, 'stale_binding_ref');
  switched.close();
  assert.equal((await service.handlePanelRequest('select', { targetId: A }, ctx)).ok, true);
  const old = await inputClient(service, ctx);
  const next = await rustFixture(t);
  await adapter.configure({ transport: next.tr });
  const live = await adapter.ensureOnline({ forceProbe: true });
  assert.equal(live.handshake.runtime_instance, next.rust.runtimeInstance);
  assert.notEqual(live.handshake.runtime_instance, old.view.result.runtimeInstance);
  await assert.rejects(service.openPanelStream('input', { bindingRef: old.view.result.bindingRef }, {}, ctx), { code: 'stale_binding_ref' });
  assert.equal((await rust.state()).n, before);
  old.close();
});

test('W1 B1: revoked snapshot, old unlatched command and queued selects never dispatch', { timeout: 15000 }, async t => {
  const { rust, service, events, catalog, hold } = await direct(t);
  const client = await inputClient(service, ctx);
  const gate = hold('snapshot');
  const before = await rust.state();
  void client.send(down);
  await gate.started.promise;
  service.revokeScope(ctx);
  assert.ok(events.some(m => m.type === 'scopeRevoked'));
  gate.release.resolve();
  await delay(150);
  const after = await rust.state();
  assert.equal(after.n, before.n);
  assert.deepEqual(after.held_buttons, []);
  await rust.cmd('estop');
  catalog.onText({ type: 'clear_emergency_stop', requestId: 'stale' });
  await delay(100);
  assert.equal((await rust.state()).latched, true);
  await rust.cmd('unlatch');
  const pending = hold('lifecycle');
  const first = service.handlePanelRequest('select', { targetId: B }, ctx);
  await pending.started.promise;
  const second = service.handlePanelRequest('select', { targetId: A }, ctx);
  await delay(25);
  service.revokeScope(ctx);
  pending.release.resolve();
  assert.equal((await second).code, 'scope_revoked');
  assert.equal((await first).ok, false);
});

test('W1 B2–B5: A1 → delayed B → A2, late UP/ACK cannot mutate A2, Rust selections and traces isolated', { timeout: 20000 }, async t => {
  const { rust, service, events, hold, adapter } = await direct(t);
  const other = { ...ctx, sessionId: 'two' };
  const otherEvents = [];
  const otherCatalog = await service.openPanelStream('catalog', {}, { sendText: m => otherEvents.push(m) }, other);
  const select = (targetId, context = ctx) => service.handlePanelRequest('select', { targetId }, context);
  assert.equal((await select(B, other)).ok, true);
  assert.equal((await select(A)).ok, true);
  const a1 = await inputClient(service, ctx);
  const old = await a1.send(down);
  assert.equal(old.ok, true, JSON.stringify(old));
  a1.view.onClose();
  await waitForRuntimeState(rust, s => s.held_buttons.length === 0);
  const gate = hold('lifecycle');
  const b = select(B);
  await gate.started.promise;
  const a = select(A);
  gate.release.resolve();
  await b;
  assert.equal((await a).ok, true);
  const selected = await adapter.snapshot({ scope: otherCatalog.result.scope });
  assert.equal(selected.selected, B);
  const picker = createTargetPicker();
  assert.equal(picker.applySnapshot(selected).selectedKey, B);
  await assert.rejects(service.openPanelStream('screen', { targetId: B }, {}, ctx), { code: 'stale_target_selection' });
  const a2 = await inputClient(service, ctx);
  assert.equal(a2.view.result.epoch, a1.view.result.epoch);
  assert.notEqual(a2.view.result.bindingRef, old.bindingRef);
  const q = createCoalescingInputQueue({ send() {} });
  q.enqueue({ ...down, bindingRef: a2.view.result.bindingRef });
  const fresh = await a2.send(down);
  assert.equal(fresh.ok, true, JSON.stringify(fresh));
  assert.equal(q.handleAck(old), null);
  assert.equal(q.handleAck(fresh).bindingRef, fresh.bindingRef);
  const before = await rust.state();
  assert.equal((await a1.send(up)).staleCleanup, true);
  const after = await rust.state();
  assert.deepEqual(after.held_buttons, ['left']);
  assert.equal(after.n, before.n);
  const blocked = hold('snapshot');
  void a2.send({ ...down, kind: 'pointer_move', gesturePhase: 'active' });
  await blocked.started.promise;
  const ctl = await service.openPanelStream('catalog', {}, { sendText: m => events.push(m) }, ctx);
  ctl.onText({ type: 'emergency_stop', requestId: 'stop' });
  await waitForRuntimeState(rust, s => s.latched && !s.held_buttons.length);
  blocked.release.resolve();
  a2.close();
  await rust.cmd('unlatch');
  await service.handlePanelRequest('state', {}, ctx);
  const observed = await service.executeTool('dive_observe', { targetId: A }, { ...ctx, origin: 'tool', agentId: 'agent' });
  assert.ok(!observed.isError, observed.output);
  const result = await service.executeTool('dive_act', { targetId: A, coordinateMode: 'normalized_01',
    actions: [{ kind: 'drag', startX: 0.1, startY: 0.2, endX: 0.7, endY: 0.9 }], observeAfter: false }, { ...ctx, origin: 'tool', agentId: 'agent' });
  assert.ok(!result.isError, result.output);
  const trace = events.find(m => m.type === 'aiActionTrace');
  const { x, y, x2, y2 } = trace.steps[0];
  assert.deepEqual([x, y, x2, y2], [100, 200, 700, 900]);
  assert.ok(!otherEvents.some(m => m.type === 'aiActionTrace'));
});

test('W1 B2: phone strip omits unsupported rotation and delivers Back through the bound input stream', async t => {
  const { rust, service } = await direct(t);
  const client = await inputClient(service, ctx);
  t.after(() => client.close());
  const router = createInputRouter();
  router.setBinding({ ...client.view.result, leaseEpoch: client.view.result.control.epoch });
  router.setSessionPhase('streaming');
  const { actions } = computeContextualCapabilities({ kind: 'android_phone', key: 'phone:test',
    connection: { phase: 'ready' }, caps: { supported: ['pair', 'connect', 'observe', 'act', 'stream', 'shell'], usable: ['act', 'stream'] },
  }, { sessionPhase: 'streaming' });
  assert.ok(!actions.some(a => a.action.kind === 'rotate' && !a.disabled));
  const before = await rust.state();
  const rejected = await client.send(router.pulse({ kind: 'rotate', value: 'toggle' }).envelope);
  assert.equal(rejected.code, 'invalid_action');
  assert.equal((await rust.state()).n, before.n);
  const back = actions.find(a => a.id === 'phone_back');
  assert.equal(back.disabled, false);
  const ack = await client.send(router.pulse(back.action).envelope);
  assert.equal(ack.ok, true, JSON.stringify(ack));
  const after = await rust.state();
  assert.equal(after.n, before.n + 1);
  assert.match(JSON.stringify(after.calls.at(-1)), /back/i);
});

test('W1 B6: MessagePack Reset → full JSON → input envelope → exact wire binding', () => {
  const values = [2n ** 53n - 1n, 2n ** 53n, 2n ** 53n + 1n];
  for (const n of values) {
    const event = decodeWatchEvent(decodeMsgPack(encodeMsgPack({ type: 'watch_event', payload: { kind: 'reset',
      snapshot: { runtime_instance: randomUUID(), rev: n, emergency_epoch: n,
        records: [{ key: A, connection: { generation: n }, control: { epoch: n } }] } } })));
    const { snapshot, rev } = JSON.parse(JSON.stringify(jsonSafeClone(event)));
    assert.equal(BigInt(rev), n);
    assert.equal(BigInt(snapshot.emergency_epoch), n);
    const record = snapshot.records[0];
    const router = createInputRouter();
    router.setSessionPhase('streaming');
    router.setBinding({ targetKey: A, leaseEpoch: record.control.epoch });
    assert.equal(BigInt(JSON.parse(JSON.stringify(router.handleKeyDown({ key: 'x' }).envelope)).leaseEpoch), n);
    const binding = buildBindingFromTargetRecord(record, snapshot.runtime_instance);
    assert.equal(BigInt(decodeMsgPack(encodeMsgPack(binding)).connection_generation), n);
  }
});

function processPipe() {
  const child = Object.assign(new EventEmitter(), { stdin: new PassThrough(), stdout: new PassThrough(), stderr: new PassThrough(), exitCode: null });
  child.stdin.once('finish', () => setImmediate(() => {
    child.exitCode = 0;
    child.emit('exit', 0);
    child.emit('close', 0);
  }));
  return child;
}

test('W1 R2: cold single flight, one or all waiters cancel; dispose before/after lease receipt', async t => {
  const home = await tempHome(t);
  for (const scenario of ['one', 'all', 'dispose']) {
    const created = Promise.withResolvers();
    const leases = [];
    const id = randomUUID();
    const status = { instance: { nonce: id }, lifecycle_mode: 'managed', authoritative_device_runtime_instance: randomUUID(), operator_capabilities: [] };
    const adapter = createDeviceRuntimeAdapter({ transport: createNativeDeviceIpcTransport({ env: {}, runtimeFile: path.join(home, 'absent') }) });
    const service = createDiveService({ deviceRuntimeAdapter: adapter, homeDir: home, env: {}, cliSpawnProcess(_, argv, opts) {
      const child = processPipe();
      assert.equal(opts.env.KIKI_DIVE_FORBID_STANDALONE_EGO, '1');
      if (argv.includes('status')) setImmediate(() => { child.stdout.end(JSON.stringify({ status })); child.emit('close', 0); });
      else { assert.deepEqual(argv.slice(-4), ['daemon', 'start', '--managed', '--lease']); leases.push(child); created.resolve(child); }
      return child;
    } });
    await service.activate({ settings: { cliBinaryPath: process.execPath } });
    assert.equal(leases.length, 0);
    const callers = [new AbortController(), new AbortController()];
    const pending = callers.map(({ signal }) => service.handlePanelRequest('state', {}, { signal }));
    const child = await created.promise;
    await delay(15);
    callers[0].abort();
    if (scenario === 'all') callers[1].abort();
    if (scenario === 'dispose') await service.dispose();
    child.stdout.write(JSON.stringify({ runtime_instance: id, authoritative_device_runtime_instance: status.authoritative_device_runtime_instance, lifecycle_mode: 'managed' }) + '\n');
    await Promise.allSettled(pending);
    assert.equal(leases.length, 1);
    assert.equal(child.stdin.writableEnded, scenario !== 'one');
    await service.dispose();
    assert.equal(child.stdin.writableEnded, true);
  }
});

test('W1 R1: managed-only install pins the negotiated CLI and endpoint for prompt, contracts, continuation and control', async t => {
  const { adapter, rust, home, runtimeFile } = await rustFixture(t);
  const managedCliBinaryPath = path.join(home, 'kikidive-0.6.0.exe');
  await copyFile(process.execPath, managedCliBinaryPath);
  const settings = { managedCliBinaryPath, deviceRuntimeFile: runtimeFile };
  const nonce = randomUUID();
  const endpoint = makeUniqueEndpoint(home);
  const status = { instance: { nonce, pid: process.pid }, lifecycle_mode: 'managed', device_owner_mode: 'owner',
    authoritative_device_runtime_instance: rust.runtimeInstance, operator_versions: [1, 2], operator_capabilities: ['managed_browser_owner.v1'] };
  const calls = [];
  const service = createDiveService({ deviceRuntimeAdapter: adapter, homeDir: home, dataDir: home, cliRepoRoot: home,
    bridgeIpcEndpoint: endpoint, env: { PATH: '' }, operatorMcpMode: 'cli', cliSpawnProcess(binary, argv) {
      const child = processPipe();
      calls.push({ binary, argv });
      setImmediate(() => {
        if (argv.includes('attach')) {
          child.stdout.write(JSON.stringify({ attached: true, runtime_instance: nonce }) + '\n');
        } else if (argv.includes('daemon') && argv.includes('status')) {
          child.stdout.end(JSON.stringify({ status }));
          child.emit('close', 0);
        } else {
          child.stdout.end(JSON.stringify({ ok: false, error: 'isolated_receiver', admitted: false }));
          child.emit('close', 1);
        }
      });
      return child;
    } });
  t.after(() => service.dispose());
  await service.activate({ settings });
  assert.equal((await service.handlePanelRequest('state', {}, ctx)).capabilities.managedBrowserOwner, true);
  const contract = { goal: 'Inspect receipt', target: A, acceptance_criteria: [
    { id: 'r', description: 'Receipt visible', check: { kind: 'window_title_eq', title: 'Receipt' } },
  ] };
  const session_id = randomUUID();
  for (const [name, args, marker] of [
    ['dive_run', { prompt: 'Inspect receipt', observeAfter: false }, '--prompt'],
    ['dive_run', { contract: { ...contract, schema_version: 1, mode: 'observe' }, detach: true }, '--task'],
    ['dive_run', { contract: { ...contract, schema_version: 2, mode: 'read_only', engine: 'auto' }, detach: true }, '--stdin'],
    ['dive_run', { session_id, message: 'Check again', detach: true }, '--stdin'],
    ['dive_control', { op: 'status', session_id }, 'control'],
  ]) {
    const start = calls.length;
    const result = await service.executeTool(name, args, { settings });
    assert.match(result.output, /isolated_receiver/);
    assert.doesNotMatch(result.output, /cli_binary_not_found/);
    const batch = calls.slice(start);
    if (name === 'dive_run') assert.ok(batch.some(c => c.argv.includes('run') && c.argv.includes(marker)), result.output);
    if (name === 'dive_control' || args.session_id) assert.ok(batch.some(c => c.argv.includes('control')), result.output);
  }
  assert.ok(calls.some(c => c.argv.includes('attach')));
  assert.ok(calls.some(c => c.argv.includes('status')));
  for (const { binary, argv } of calls) {
    assert.equal(binary, managedCliBinaryPath);
    assert.equal(argv[argv.indexOf('--ipc-endpoint') + 1], endpoint, JSON.stringify(argv));
  }
  calls.length = 0;
  const overridden = await service.executeTool('dive_run', { prompt: 'Explicit override', observeAfter: false },
    { settings: { ...settings, cliBinaryPath: process.execPath } });
  assert.ok(calls.some(c => c.argv.includes('--prompt')), overridden.output);
  assert.ok(calls.every(c => c.binary === process.execPath));
});

test('W1 R1/R2: managed attach pins main nonce and compares the separate Device id; old Operator receives no run', async t => {
  const { adapter, rust, home } = await rustFixture(t);
  const nonce = randomUUID();
  const status = { instance: { nonce, pid: process.pid }, lifecycle_mode: 'managed', device_owner_mode: 'owner',
    authoritative_device_runtime_instance: rust.runtimeInstance, operator_versions: [1, 2], operator_capabilities: [] };
  const leases = [];
  const dispatched = [];
  const service = createDiveService({ deviceRuntimeAdapter: adapter, dataDir: home, env: {}, operatorMcpMode: 'cli',
    cliSpawnProcess(_path, argv, options) {
      assert.equal(options.env.KIKI_DIVE_FORBID_STANDALONE_EGO, '1');
      const child = processPipe();
      setImmediate(() => {
        if (argv.includes('attach')) {
          assert.deepEqual(argv.slice(-4), ['daemon', 'attach', '--runtime-instance', nonce]);
          leases.push(child);
          child.stdout.write(JSON.stringify({ attached: true, runtime_instance: nonce }) + '\n');
          return;
        }
        if (argv.includes('status')) {
          child.stdout.end(JSON.stringify({ status }));
          child.emit('close', 0);
        } else {
          dispatched.push(argv);
          child.stderr.end('isolated receiver reached');
          child.emit('close', 1);
        }
      });
      return child;
    } });
  const settings = { cliBinaryPath: process.execPath };
  const run = () => service.executeTool('dive_run', { prompt: 'Inspect isolated test surface', observeAfter: false }, { settings });
  try {
    await service.activate({ settings });
    const state = await service.handlePanelRequest('state', {}, ctx);
    assert.equal(state.capabilities.managedBrowserOwner, false);
    assert.equal(leases.length, 1);
    assert.equal(leases[0].stdin.writableEnded, false);
    assert.equal(JSON.parse((await run()).output).error, 'managed_browser_owner_unavailable');
    assert.equal(dispatched.length, 0);
    status.operator_capabilities.push('managed_browser_owner.v1');
    const result = await run();
    assert.equal(result.isError, true);
    assert.equal(dispatched.length, 1, result.output);
    assert.match(dispatched[0].join(' '), /Inspect isolated test surface/);
    assert.equal(leases.length, 1);
    status.authoritative_device_runtime_instance = randomUUID();
    await assert.rejects(run(), { code: 'runtime_instance_mismatch' });
    assert.equal(dispatched.length, 1);
  } finally { await service.dispose(); }
  assert.equal(leases[0].stdin.writableEnded, true);
  assert.equal(leases[0].exitCode, 0);
});

test('W1 B4: two panels share one upstream; unexpected EOF freezes old references, then Reset and new physical events arrive', async t => {
  const { rust, tr, adapter, settings, home } = await rustFixture(t);
  const streams = [];
  const open = tr.watch;
  tr.watch = (...args) => { const stream = open(...args); streams.push(stream); return stream; };
  const service = createDiveService({ deviceRuntimeAdapter: adapter, dataDir: home, env: {} });
  t.after(() => service.dispose());
  await service.activate({ settings });
  const events = [];
  const ports = await Promise.all(['a', 'b'].map(panelInstanceId => service.openPanelStream('catalog', {}, {
    sendText: message => events.push({ panelInstanceId, message }),
  }, { ...ctx, panelInstanceId })));
  const client = await inputClient(service, ctx);
  assert.equal(streams.length, 1);
  streams[0].close();
  await t.waitFor(() => assert.equal(events.filter(e => e.message.event?.kind === 'reset').length, 2));
  assert.equal(streams.length, 2);
  assert.equal((await client.send(down)).code, 'stale_binding_ref');
  ports[0].onClose();
  await rust.cmd('estop');
  await t.waitFor(() => assert.ok(events.some(e => e.message.event?.latched)));
  assert.deepEqual(events.filter(e => e.message.event?.latched).map(e => e.panelInstanceId), ['b']);
  ports[1].onClose();
});

test('W1 B3: stale decoder support and bitmap completions after same-epoch switch cannot affect the new canvas', async () => {
  const { createFrameSink } = await import('../preview/frame-sink.mjs');
  const { createScreenSession } = await import('../preview/screen-session.mjs');
  const { encodeMediaFrameV2, MEDIA_FLAGS } = await import('../preview/wire-v2.mjs');
  const support = Promise.withResolvers();
  const decoded = Promise.withResolvers();
  const presented = [];
  const rejected = [];
  const streams = [];
  let configs = 0;
  let bitmaps = 0;
  const sink = createFrameSink({
    VideoDecoderCtor: class { static isConfigSupported() { ++configs; return support.promise; } },
    EncodedVideoChunkCtor: class {},
    canvas: { getContext: () => ({ fillRect() {}, drawImage(bitmap) { presented.push(bitmap.label); } }) },
    createImageBitmapFn: () => { ++bitmaps; return decoded.promise; },
    onCodecFailed: info => rejected.push(info),
  });
  const session = createScreenSession({ frameSink: sink, transport: {
    async openScreenStream(offer, handlers) {
      streams.push({ offer, handlers });
      return { initialReady: { bindingRef: randomUUID(), targetKey: offer.targetId, epoch: 1, subscriptionId: randomUUID() }, close() {} };
    },
  } });
  await session.open(A, { offers: ['h264-annexb', 'jpeg'] });
  const first = streams[0].handlers;
  first.onBinary(encodeMediaFrameV2({ kind: 'h264-annexb', flags: MEDIA_FLAGS.CONFIG, epoch: 1, seq: 1, ptsUs: 1 },
    Uint8Array.from([0, 0, 0, 1, 103, 100, 0, 32, 0, 0, 0, 1, 104, 222, 173])));
  first.onBinary(encodeMediaFrameV2({ kind: 'jpeg', epoch: 1, seq: 2, ptsUs: 2 }, Uint8Array.of(1)));
  assert.equal(configs, 1);
  assert.equal(bitmaps, 1);
  session.freezeSelection();
  assert.equal(session.getState().bindingRef, '');
  await session.open(B);
  session.handleCodecFailed('h264-annexb');
  await session.open(A, { offers: ['h264-annexb', 'jpeg'] });
  assert.deepEqual(streams.at(-1).offer.offers, ['h264-annexb', 'jpeg']);
  const current = session.getState().bindingRef;
  support.resolve({ supported: false });
  decoded.resolve({ label: 'A1', width: 10, height: 10, close() {} });
  await delay(10);
  assert.deepEqual(rejected, []);
  assert.deepEqual(presented, []);
  assert.equal(session.getState().bindingRef, current);
  assert.equal(session.getState().awaitingFirstFrame, true);
  session.close();
  sink.dispose();
});

test('W1 B3: consumer stats reduce actual Rust subscription fps then max_edge and recover', async t => {
  const { tr, service } = await direct(t);
  const offers = [];
  const subscribe = tr.subscribeScreen;
  tr.subscribeScreen = (request, options) => { offers.push(request.offer); return subscribe(request, options); };
  const events = [];
  const screen = await service.openPanelStream('screen', { ...screenArgs, maxEdge: 1280 }, {
    sendText: msg => events.push(msg), sendBinary() {},
  }, ctx);
  const bindingRef = screen.result.bindingRef;
  let subscriptionId = screen.result.subscriptionId;
  screen.onText({ type: 'clientReady' });
  for (const [dropped, fps, edge] of [[1, 6, 1280], [2, 6, 640], [0, 6, 1280], [0, 12, 1280]]) {
    screen.onText({ type: 'clientStats', bindingRef, dropped, visibleEdge: 640, queueDepth: 0, presentMs: 5 });
    await t.waitFor(() => assert.ok(events.some(e => e.type === 'ready')));
    const ready = events.splice(0).find(e => e.type === 'ready');
    assert.equal(ready.bindingRef, bindingRef);
    assert.notEqual(ready.subscriptionId, subscriptionId);
    subscriptionId = ready.subscriptionId;
    assert.equal(offers.at(-1).fps, fps);
    assert.equal(offers.at(-1).max_edge, edge);
  }
  screen.onClose();
});
