import assert from 'node:assert/strict';
import { mkdtemp, mkdir, rm } from 'node:fs/promises';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { createCuaService } from '../lib/cua-service.mjs';
import { createCuaProviderServer } from '../lib/provider-bus.mjs';
import { createCuaSlotHandlers } from '../lib/slots.mjs';

const pluginRoot = fileURLToPath(new URL('../', import.meta.url));
const repoRoot = path.resolve(pluginRoot, '../../..');
const tempBaseDir = path.resolve(repoRoot, '../../.tmp/kiki-cua-test');

async function makeIsolatedTmpDir(prefix) {
  await mkdir(tempBaseDir, { recursive: true });
  return mkdtemp(path.join(tempBaseDir, `${prefix}-`));
}

function createE5LocalDriver() {
  let focusedWindow = null;
  return {
    async listMonitors() {
      return {
        monitors: [
          {
            index: 0,
            id: 'local:monitor-0',
            deviceName: 'DISPLAY1',
            primary: true,
            bounds: { x: 0, y: 0, width: 1920, height: 1080 },
            workArea: { x: 0, y: 0, width: 1920, height: 1040 },
            dpiX: 144,
            dpiY: 144,
            scaleFactor: 1.5,
          },
        ],
        virtualScreen: { x: 0, y: 0, width: 1920, height: 1080 },
        cursor: { x: 200, y: 200 },
        selfElevated: false,
      };
    },
    async listWindows() {
      return { windows: focusedWindow ? [{ ...focusedWindow, bounds: { ...focusedWindow.bounds } }] : [] };
    },
    async focusWindow(hwnd) {
      focusedWindow = {
        hwnd,
        windowId: hwnd,
        title: 'Sample Editor',
        bounds: { x: 100, y: 80, width: 1200, height: 800 },
        scaleFactor: 1.5,
        dpi: 144,
        isForeground: true,
      };
      return { ...focusedWindow, bounds: { ...focusedWindow.bounds } };
    },
    async releaseAllInputs() {
      return { ok: true };
    },
    async dispose() {},
  };
}

async function startSingleTargetProvider({ busDir }) {
  return createCuaProviderServer({
    providerId: 'kiki-uu-remote',
    displayName: 'E5 Test Remote Provider',
    busDir,
    handlers: {
      async listTargets() {
        return [
          {
            id: 'uu:desk-remote',
            providerId: 'kiki-uu-remote',
            kind: 'remote-desktop',
            label: 'Remote Workstation Surface',
            platform: 'desktop',
            online: true,
            takeoverActive: false,
            controlledBy: 'agent',
            dimensions: { width: 2561, height: 1510, scaleFactor: 1 },
            capabilities: ['screenshot', 'zoom', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'clipboard', 'takeover'],
          },
        ];
      },
    },
  });
}

async function makeService({ workDir }) {
  const service = createCuaService({
    localDriver: createE5LocalDriver(),
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'providers') },
    dataDir: path.join(workDir, 'state'),
  });
  const slots = createCuaSlotHandlers(service);
  return { service, slots };
}

test('E5 cold toolContext: focus switching between monitor and window targets stays silent for every hop', async () => {
  const workDir = await makeIsolatedTmpDir('e5-cold-focus');
  try {
    const { service, slots } = await makeService({ workDir });
    const coldPayload = { toolContext: 'cold' };

    await service.executeTool('cua_targets', { action: 'select', targetId: 'local:monitor-0' }, {});
    assert.deepEqual(await slots['E5:prompt-context'](coldPayload, {}), { sections: [] });

    const pinned = await service.executeTool('cua_windows', { action: 'focus', hwnd: '0x20010', pinTarget: true }, {});
    assert.equal(Boolean(pinned.isError), false, pinned.output);
    await service.executeTool('cua_targets', { action: 'select', targetId: 'local:window:0x20010' }, {});
    assert.deepEqual(await slots['E5:prompt-context'](coldPayload, {}), { sections: [] });

    await service.executeTool('cua_targets', { action: 'select', targetId: 'local:primary' }, {});
    assert.deepEqual(await slots['E5:prompt-context'](coldPayload, {}), { sections: [] });

    await service.dispose();
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('E5 cold toolContext: takeover engage and release signals on the selected target are never swallowed', async () => {
  const workDir = await makeIsolatedTmpDir('e5-cold-takeover');
  try {
    const { service, slots } = await makeService({ workDir });
    const coldPayload = { toolContext: 'cold' };

    assert.deepEqual(await slots['E5:prompt-context'](coldPayload, {}), { sections: [] });

    const engage = await service.executeTool('cua_targets', { action: 'takeover', targetId: 'local:primary', takeoverActive: true }, {});
    assert.equal(Boolean(engage.isError), false, engage.output);

    const warned = await slots['E5:prompt-context'](coldPayload, {});
    assert.equal(warned.sections.length, 1);
    assert.equal(warned.sections[0].id, 'cua-targets-context');
    assert.match(warned.sections[0].content, /Human Takeover is ACTIVE on selected target/);

    await service.handlePanelRequest('takeover', { targetId: 'local:primary', active: false }, {}, { fromHumanPanel: true });
    assert.deepEqual(await slots['E5:prompt-context'](coldPayload, {}), { sections: [] });

    await service.dispose();
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('E5 active toolContext: first step exposes selected target and the full remote target list', async () => {
  const workDir = await makeIsolatedTmpDir('e5-active-remote');
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  const providerServer = await startSingleTargetProvider({ busDir });
  try {
    const { service, slots } = await makeService({ workDir });

    const res = await slots['E5:prompt-context']({ toolContext: 'active' }, {});
    assert.equal(res.sections.length, 1);
    assert.equal(res.sections[0].id, 'cua-targets-context');
    assert.equal(res.sections[0].title, 'Computer Use targets');
    assert.match(res.sections[0].content, /Selected target: local:primary/);
    assert.match(res.sections[0].content, /Remote CUA targets \(1\): uu:desk-remote \(Remote Workstation Surface, 2561x1510\)/);
    assert.doesNotMatch(res.sections[0].content, /Human Takeover is ACTIVE/);

    await service.executeTool('cua_targets', { action: 'takeover', targetId: 'local:primary', takeoverActive: true }, {});
    const warned = await slots['E5:prompt-context']({ toolContext: 'active' }, {});
    assert.match(warned.sections[0].content, /Human Takeover is ACTIVE on selected target/);

    await service.dispose();
  } finally {
    await providerServer.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('E5 active toolContext: local-only targets without any remote still surface the Selected target line', async () => {
  const workDir = await makeIsolatedTmpDir('e5-active-local-only');
  try {
    const { service, slots } = await makeService({ workDir });

    const res = await slots['E5:prompt-context']({ toolContext: 'active' }, {});
    assert.equal(res.sections.length, 1);
    assert.match(res.sections[0].content, /Selected target: local:primary/);
    assert.doesNotMatch(res.sections[0].content, /Remote CUA targets/);

    await service.executeTool('cua_targets', { action: 'select', targetId: 'local:monitor-0' }, {});
    const switched = await slots['E5:prompt-context']({ toolContext: 'active' }, {});
    assert.match(switched.sections[0].content, /Selected target: local:monitor-0/);

    await service.dispose();
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('E5 legacy host without toolContext keeps byte-identical original behavior', async () => {
  const workDir = await makeIsolatedTmpDir('e5-legacy');
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  const providerServer = await startSingleTargetProvider({ busDir });
  try {
    const { service, slots } = await makeService({ workDir });

    const baseline = await slots['E5:prompt-context']({}, {});
    const undefinedKey = await slots['E5:prompt-context']({ toolContext: undefined }, {});
    const unknownValue = await slots['E5:prompt-context']({ toolContext: 'warm' }, {});
    assert.equal(baseline.sections.length, 1);
    assert.equal(
      baseline.sections[0].content,
      'Selected target: local:primary. Remote CUA targets (1): uu:desk-remote (Remote Workstation Surface, 2561x1510).',
    );
    assert.deepEqual(undefinedKey, baseline);
    assert.deepEqual(unknownValue, baseline);

    await service.executeTool('cua_targets', { action: 'select', targetId: 'local:monitor-0' }, {});
    const legacySwitch = await slots['E5:prompt-context']({}, {});
    assert.equal(
      legacySwitch.sections[0].content,
      'Selected target: local:monitor-0. Remote CUA targets (1): uu:desk-remote (Remote Workstation Surface, 2561x1510).',
    );

    await service.executeTool('cua_targets', { action: 'takeover', targetId: 'local:primary', takeoverActive: true }, {});
    await service.executeTool('cua_targets', { action: 'select', targetId: 'local:primary' }, {});
    const legacyTakeover = await slots['E5:prompt-context']({}, {});
    assert.equal(
      legacyTakeover.sections[0].content,
      'Selected target: local:primary. Human Takeover is ACTIVE on selected target (plugin__kiki_cua__cua_act will pause until released). Remote CUA targets (1): uu:desk-remote (Remote Workstation Surface, 2561x1510).',
    );
    await service.handlePanelRequest('takeover', { targetId: 'local:primary', active: false }, {}, { fromHumanPanel: true });

    await service.dispose();
  } finally {
    await providerServer.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('E5 legacy host without toolContext and no remote or takeover still returns empty sections', async () => {
  const workDir = await makeIsolatedTmpDir('e5-legacy-local-only');
  try {
    const { service, slots } = await makeService({ workDir });

    assert.deepEqual(await slots['E5:prompt-context']({}, {}), { sections: [] });
    assert.deepEqual(await slots['E5:prompt-context']({ toolContext: undefined }, {}), { sections: [] });

    await service.executeTool('cua_targets', { action: 'select', targetId: 'local:monitor-0' }, {});
    assert.deepEqual(await slots['E5:prompt-context']({}, {}), { sections: [] });

    await service.dispose();
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});
