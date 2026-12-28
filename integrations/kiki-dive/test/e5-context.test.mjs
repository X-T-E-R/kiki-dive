import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { mkdtemp, mkdir, rm } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { createDiveService } from '../lib/dive-service.mjs';
import { createCuaProviderServer } from '../lib/provider-bus.mjs';
import { createDiveSlotHandlers } from '../lib/slots.mjs';

const pluginRoot = fileURLToPath(new URL('../', import.meta.url));
const kikiPluginsRoot = path.resolve(pluginRoot, '../../..');
const hasKikiPluginsScripts = existsSync(path.join(kikiPluginsRoot, 'scripts', 'validate-registration.mjs'));
const tempBaseDir = hasKikiPluginsScripts
  ? path.join(kikiPluginsRoot, '.tmp', 'kiki-dive-e5-test')
  : path.join(os.tmpdir(), 'kiki-dive-e5-test');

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
  const service = createDiveService({
    localDriver: createE5LocalDriver(),
    env: { KIKI_CUA_BUS_DIR: path.join(workDir, 'providers'), PATH: '' },
    homeDir: path.join(workDir, 'home'),
    cliRepoRoot: path.join(workDir, 'repo'),
    dataDir: path.join(workDir, 'state'),
  });
  const slots = createDiveSlotHandlers(service);
  return { service, slots };
}

test('E5 cold toolContext stays silent on focus switches and surfaces takeover warnings with plugin__kiki_dive__dive_act', async () => {
  const workDir = await makeIsolatedTmpDir('e5-cold');
  try {
    const { service, slots } = await makeService({ workDir });
    const coldPayload = { toolContext: 'cold' };

    await service.executeTool('dive_targets', { action: 'select', targetId: 'local:monitor-0' }, {});
    assert.deepEqual(await slots['E5:prompt-context'](coldPayload, {}), { sections: [] });

    await service.executeTool('dive_targets', { action: 'takeover', targetId: 'local:monitor-0', takeoverActive: true }, {});
    const warned = await slots['E5:prompt-context'](coldPayload, {});
    assert.equal(warned.sections.length, 1);
    assert.equal(warned.sections[0].id, 'dive-targets-context');
    assert.equal(warned.sections[0].title, 'Kiki Dive targets');
    assert.match(warned.sections[0].content, /plugin__kiki_dive__dive_act will pause until released/);

    await service.handlePanelRequest('takeover', { targetId: 'local:monitor-0', active: false }, {}, { fromHumanPanel: true });
    assert.deepEqual(await slots['E5:prompt-context'](coldPayload, {}), { sections: [] });

    await service.dispose();
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
});

test('E5 active toolContext exposes selected target and shared remote provider targets once catalog is ready', async () => {
  const workDir = await makeIsolatedTmpDir('e5-active');
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  const providerServer = await startSingleTargetProvider({ busDir });
  try {
    const { service, slots } = await makeService({ workDir });

    // Warm catalog deterministically before asserting active 1-section projection
    await service.executeTool('dive_targets', { action: 'refresh' }, {});
    const res = await slots['E5:prompt-context']({ toolContext: 'active' }, {});
    assert.equal(res.sections.length, 1);
    assert.equal(res.sections[0].id, 'dive-targets-context');
    assert.equal(res.sections[0].title, 'Kiki Dive targets');
    assert.match(res.sections[0].content, /Selected target: local:primary/);
    assert.match(res.sections[0].content, /Remote Dive targets \(1\): uu:desk-remote \(Remote Workstation Surface, 2561x1510\)/);

    await service.dispose();
  } finally {
    await providerServer.close();
    await rm(workDir, { recursive: true, force: true });
  }
});

test('E5 active toolContext stays silent without literal null when bounded 200ms peek times out before catalog is ready', async () => {
  const workDir = await makeIsolatedTmpDir('e5-active-slow');
  const busDir = path.join(workDir, 'providers');
  await mkdir(busDir, { recursive: true });
  const slowServer = await createCuaProviderServer({
    providerId: 'kiki-uu-remote',
    displayName: 'Slow E5 Remote Provider',
    busDir,
    handlers: {
      async listTargets() {
        await new Promise((r) => setTimeout(r, 380));
        return [{
          id: 'uu:desk-slow',
          providerId: 'kiki-uu-remote',
          kind: 'remote-desktop',
          label: 'Slow Remote Surface',
          platform: 'desktop',
          online: true,
          dimensions: { width: 1920, height: 1080, scaleFactor: 1 },
          capabilities: ['screenshot'],
        }];
      },
    },
  });
  try {
    const { service, slots } = await makeService({ workDir });
    const unverifiedRes = await slots['E5:prompt-context']({ toolContext: 'active' }, {});
    assert.deepEqual(unverifiedRes, { sections: [] }, 'Bounded 200ms timeout before first catalog snapshot must stay silent rather than emitting literal Selected target: null.');
    await service.dispose();
  } finally {
    await slowServer.close();
    await rm(workDir, { recursive: true, force: true });
  }
});
