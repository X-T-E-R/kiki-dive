import assert from 'node:assert/strict';
import { createHash, randomBytes } from 'node:crypto';
import { mkdtemp, readFile, readdir, rm, stat, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { register } from '../../integrations/kiki-cua/entry.mjs';
import { createCuaService } from '../../integrations/kiki-cua/lib/cua-service.mjs';
import { definitions } from '../../integrations/kiki-cua/lib/definitions.mjs';
import { createSyntheticSurfacePng } from '../../integrations/kiki-cua/lib/png-utils.mjs';
import {
  CUA_PROVIDER_PROTOCOL,
  actProviderTarget,
  createCuaProviderServer,
  discoverCuaProviders,
} from '../../integrations/kiki-cua/lib/provider-bus.mjs';

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const pluginRoot = path.resolve(fileURLToPath(new URL('../../integrations/kiki-cua/', import.meta.url)));
const worktreeRoot = path.resolve(pluginRoot, '..', '..');
const outJsonPath = path.join(scriptDir, 'k1_baseline.json');
const outMdPath = path.join(scriptDir, 'k1_baseline.md');

const PROVIDER_ID = 'kiki-uu-baseline';
const TARGET_ID = 'uu:k1-baseline-desk';
const HEARTBEAT_MS = 80;
const TTL_MS = 1000;

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const sha256Bytes = (bytes) => createHash('sha256').update(bytes).digest('hex');

let tempRoot = '';

function scrubString(value) {
  let s = String(value);
  s = s.split(pluginRoot).join('<pluginRoot>/');
  s = s.split(worktreeRoot).join('<worktree>');
  if (tempRoot) s = s.split(tempRoot).join('<tmp>');
  const home = os.homedir();
  if (home) s = s.split(home).join('<home>');
  return s;
}

function sanitizeValue(value, key = '') {
  if (key === 'imageBase64' && typeof value === 'string') {
    const bytes = Buffer.from(value, 'base64');
    return {
      redacted: true,
      originalKey: 'imageBase64',
      encoding: 'base64',
      bytes: bytes.length,
      sha256: sha256Bytes(bytes),
    };
  }
  if (Array.isArray(value)) return value.map((item) => sanitizeValue(item));
  if (value && typeof value === 'object') {
    const out = {};
    for (const [k, v] of Object.entries(value)) {
      if (/^(authToken|humanPanelToken|authorization|x-kiki-human-panel-token)$/i.test(k)) {
        out[k] = '<redacted>';
      } else {
        out[k] = sanitizeValue(v, k);
      }
    }
    return out;
  }
  if (typeof value === 'string') return scrubString(value);
  return value;
}

function summarizeSchema(schema) {
  if (!schema || typeof schema !== 'object') return schema;
  const out = {};
  for (const key of ['type', 'description', 'enum', 'default', 'minimum', 'maximum', 'minItems', 'maxItems', 'required', 'additionalProperties']) {
    if (schema[key] !== undefined) out[key] = schema[key];
  }
  if (schema.properties && typeof schema.properties === 'object') {
    out.properties = {};
    for (const [name, prop] of Object.entries(schema.properties)) {
      out.properties[name] = summarizeSchema(prop);
    }
  }
  if (schema.items && typeof schema.items === 'object') {
    out.items = summarizeSchema(schema.items);
  }
  return out;
}

function createDeterministicLocalDriver() {
  const localPng = createSyntheticSurfacePng(64, 36, { x: 32, y: 18, radius: 6 });
  const cursor = { x: 10, y: 10 };
  return {
    async listMonitors() {
      return {
        monitors: [
          {
            index: 0,
            id: 'local:monitor-0',
            deviceName: 'DISPLAY1',
            primary: true,
            bounds: { x: 0, y: 0, width: 1280, height: 800 },
            workArea: { x: 0, y: 0, width: 1280, height: 760 },
            dpiX: 96,
            dpiY: 96,
            scaleFactor: 1,
          },
        ],
        virtualScreen: { x: 0, y: 0, width: 1280, height: 800 },
        cursor: { ...cursor },
        selfElevated: false,
      };
    },
    async getCursorPos() {
      return { ...cursor };
    },
    async listWindows() {
      return { windows: [] };
    },
    async capture() {
      return {
        imageBase64: localPng.toString('base64'),
        byteLength: localPng.length,
        imageSize: { width: 64, height: 36 },
        logicalSize: { width: 1280, height: 800 },
        targetOrigin: { x: 0, y: 0 },
        cropBounds: null,
        cursor: { ...cursor },
        foregroundWindow: null,
        accessibility: [],
      };
    },
    async mouseClick() { return { blocked: false, cursor: { ...cursor } }; },
    async mouseMove() { return { ...cursor }; },
    async mouseDown() { return { blocked: false, cursor: { ...cursor } }; },
    async mouseUp() { return { blocked: false, cursor: { ...cursor } }; },
    async mouseDrag() { return { blocked: false, cursor: { ...cursor } }; },
    async mouseScroll() { return { blocked: false, cursor: { ...cursor } }; },
    async keyChord() { return { blocked: false }; },
    async holdKey() { return { blocked: false }; },
    async typeText({ text }) { return { blocked: false, mode: 'unicode', length: String(text ?? '').length }; },
    async clipboardGet() { return { text: '' }; },
    async clipboardSet() { return { ok: true }; },
    async releaseAllInputs() { return { ok: true }; },
    async dispose() {},
  };
}

async function rawHttp(provider, method, route, { body, extraHeaders = {}, displayHeaders = {} } = {}) {
  const headers = {
    Authorization: `Bearer ${provider.authToken}`,
    Accept: 'application/json',
  };
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  Object.assign(headers, extraHeaders);
  const response = await fetch(`${provider.endpoint}${route}`, {
    method,
    headers,
    body: body !== undefined ? JSON.stringify(body) : undefined,
  });
  const text = await response.text();
  let parsed;
  try {
    parsed = text ? JSON.parse(text) : {};
  } catch {
    parsed = { unparsedTextPrefix: text.slice(0, 200) };
  }
  const recordedHeaders = { Accept: 'application/json', Authorization: 'Bearer <redacted>' };
  if (body !== undefined) recordedHeaders['Content-Type'] = 'application/json';
  Object.assign(recordedHeaders, displayHeaders);
  return {
    request: {
      method,
      path: route,
      headers: recordedHeaders,
      ...(body !== undefined ? { body: sanitizeValue(body) } : {}),
    },
    response: {
      httpStatus: response.status,
      contentType: response.headers.get('content-type'),
      body: sanitizeValue(parsed),
    },
  };
}

async function main() {
  tempRoot = await mkdtemp(path.join(os.tmpdir(), 'k1-baseline-'));
  const busDir = path.join(tempRoot, 'providers');
  const stateDir = path.join(tempRoot, 'state');
  const humanPanelToken = randomBytes(24).toString('hex');
  const forgedPanelToken = `forged-${'0'.repeat(32)}`;

  let locked = false;
  const remoteStats = {
    listTargetsCalls: 0,
    observeCalls: 0,
    actAttempts: 0,
    actExecuted: 0,
    actBlockedHumanTakeover: 0,
    takeoverCalls: 0,
    takeoverReleaseCalls: 0,
    takeoverHistory: [],
  };
  const samplePng = createSyntheticSurfacePng(320, 200, { x: 160, y: 100, radius: 16 });

  function targetDescriptor() {
    return {
      id: TARGET_ID,
      providerId: PROVIDER_ID,
      kind: 'remote-desktop',
      label: 'K1 Baseline Remote Surface',
      platform: 'desktop',
      online: true,
      takeoverActive: locked,
      controlledBy: locked ? 'human' : 'agent',
      dimensions: { width: 1280, height: 800, scaleFactor: 1 },
      capabilities: ['screenshot', 'zoom', 'click', 'move', 'drag', 'scroll', 'type', 'key', 'clipboard', 'takeover'],
    };
  }

  const providerServer = await createCuaProviderServer({
    providerId: PROVIDER_ID,
    displayName: 'K1 Baseline Remote Provider',
    busDir,
    humanPanelToken,
    ttlMs: TTL_MS,
    heartbeatMs: HEARTBEAT_MS,
    handlers: {
      async listTargets() {
        remoteStats.listTargetsCalls += 1;
        return [targetDescriptor()];
      },
      async observe(body) {
        remoteStats.observeCalls += 1;
        return {
          ok: true,
          targetId: body.targetId || TARGET_ID,
          capturedAtMs: Date.now(),
          mimeType: 'image/png',
          imageBase64: samplePng.toString('base64'),
          imageSize: { width: 320, height: 200 },
          logicalSize: { width: 1280, height: 800 },
          cropBounds: null,
          contentRect: { x: 0, y: 0, width: 1280, height: 800 },
          cursor: { x: 160, y: 100 },
          takeoverActive: locked,
          controlledBy: locked ? 'human' : 'agent',
          accessibility: [],
        };
      },
      async act(body, ctx) {
        remoteStats.actAttempts += 1;
        const allowedByHumanPanel = body.overrideHumanTakeover === true && ctx.fromHumanPanel === true;
        if (locked && !allowedByHumanPanel) {
          remoteStats.actBlockedHumanTakeover += 1;
          return {
            ok: false,
            code: 'human_takeover_active',
            targetId: body.targetId || TARGET_ID,
            takeoverActive: true,
            controlledBy: 'human',
            message: 'Remote target is locked under Human Takeover; a verified panel gesture is required.',
          };
        }
        remoteStats.actExecuted += 1;
        const actions = Array.isArray(body.actions) ? body.actions : [];
        return {
          ok: true,
          targetId: body.targetId || TARGET_ID,
          executed: actions.length,
          results: actions.map((action) => ({ kind: action.kind, x: action.x, y: action.y })),
          lastPoint: { x: 500, y: 400, normX: 500, normY: 400 },
          takeoverActive: locked,
          controlledBy: locked ? 'human' : 'agent',
        };
      },
      async takeover(body, ctx) {
        remoteStats.takeoverCalls += 1;
        const record = {
          active: Boolean(body.active),
          holder: body.holder || null,
          reason: body.reason || null,
          fromHumanPanel: ctx.fromHumanPanel === true,
        };
        remoteStats.takeoverHistory.push(record);
        if (body.active === false && locked && ctx.fromHumanPanel !== true) {
          return {
            ok: false,
            code: 'human_takeover_active',
            targetId: body.targetId || TARGET_ID,
            takeoverActive: true,
            controlledBy: 'human',
            message: 'Only a verified human panel request can release Human Takeover.',
          };
        }
        if (body.active === false) remoteStats.takeoverReleaseCalls += 1;
        locked = Boolean(body.active);
        return {
          ok: true,
          targetId: body.targetId || TARGET_ID,
          takeoverActive: locked,
          controlledBy: locked ? 'human' : 'agent',
        };
      },
    },
  });

  let service = null;
  try {
    // ------------------------------------------------------------------
    // (a) Tool contracts
    // ------------------------------------------------------------------
    const manifest = JSON.parse(await readFile(path.join(pluginRoot, 'kimi.plugin.json'), 'utf8'));
    assert.deepEqual(manifest['x-kiki'].tools, definitions);
    const registeredTools = [];
    await register({
      registerTool(definition, adapter) {
        registeredTools.push({ name: definition.name, hasExecute: typeof adapter === 'function' });
      },
    });
    assert.deepEqual(registeredTools.map((tool) => tool.name), ['cua_targets', 'cua_observe', 'cua_act', 'cua_windows']);
    assert.ok(registeredTools.every((tool) => tool.hasExecute === true));

    const toolContracts = definitions.map((definition) => ({
      name: definition.name,
      disclosure: definition.disclosure,
      concurrencySafe: definition.concurrencySafe,
      accesses: definition.accesses,
      description: definition.description,
      parameters: summarizeSchema(definition.parameters),
    }));

    // ------------------------------------------------------------------
    // (b) kiki.cua.provider.v1 loopback discovery + atomic lease heartbeat
    // ------------------------------------------------------------------
    const leasePath = providerServer.leasePath;
    const leaseFileName = path.basename(leasePath);
    const leaseRaw1 = JSON.parse(await readFile(leasePath, 'utf8'));
    const fileStat1 = await stat(leasePath);
    assert.equal(leaseRaw1.protocol, CUA_PROVIDER_PROTOCOL);
    assert.equal(leaseRaw1.providerId, PROVIDER_ID);
    assert.match(leaseRaw1.endpoint, /^http:\/\/127\.0\.0\.1:\d{2,5}$/);

    let heartbeatUpdates = 0;
    let firstUpdatedAtMs = leaseRaw1.updatedAtMs;
    let lastUpdatedAtMs = leaseRaw1.updatedAtMs;
    let parseFailures = 0;
    const waitStart = Date.now();
    while (Date.now() - waitStart < 1400 && heartbeatUpdates < 3) {
      await sleep(25);
      try {
        const current = JSON.parse(await readFile(leasePath, 'utf8'));
        if (current.updatedAtMs !== lastUpdatedAtMs) {
          heartbeatUpdates += 1;
          lastUpdatedAtMs = current.updatedAtMs;
        }
      } catch {
        parseFailures += 1;
      }
    }
    assert.equal(parseFailures, 0, 'lease file must always be atomically parseable');
    assert.ok(heartbeatUpdates >= 1, 'lease heartbeat must advance updatedAtMs');
    let transientTmpFilesSeen = 0;
    const staleTmpFiles = [];
    for (let attempt = 0; attempt < 25; attempt += 1) {
      const tmpNames = (await readdir(busDir)).filter((name) => name.endsWith('.tmp'));
      transientTmpFilesSeen = Math.max(transientTmpFilesSeen, tmpNames.length);
      for (const name of tmpNames) {
        const tmpStat = await stat(path.join(busDir, name)).catch(() => null);
        if (tmpStat && Date.now() - tmpStat.mtimeMs > HEARTBEAT_MS * 3) staleTmpFiles.push(name);
      }
      await sleep(10);
    }
    assert.equal(staleTmpFiles.length, 0, 'no stale atomic lease temp files should remain');

    const leaseRawFinal = JSON.parse(await readFile(leasePath, 'utf8'));
    const fileStatFinal = await stat(leasePath);
    const discovery = await discoverCuaProviders({ busDir });
    assert.equal(discovery.providers.length, 1);
    assert.equal(discovery.providers[0].providerId, PROVIDER_ID);
    const providerForCalls = discovery.providers[0];
    assert.equal(providerForCalls.protocol, CUA_PROVIDER_PROTOCOL);

    const providerBusSection = {
      protocol: CUA_PROVIDER_PROTOCOL,
      providerId: PROVIDER_ID,
      targetId: TARGET_ID,
      endpoint: scrubString(providerServer.endpoint),
      leaseFile: leaseFileName,
      leaseFileMetadata: {
        exists: true,
        modeOctal: (fileStat1.mode & 0o777).toString(8),
        sizeBytes: fileStatFinal.size,
        atomicStaleTmpFiles: staleTmpFiles.length,
        transientTmpFilesSeen,
      },
      leaseSnapshot: sanitizeValue(leaseRawFinal),
      heartbeat: {
        configuredHeartbeatMs: HEARTBEAT_MS,
        configuredTtlMs: TTL_MS,
        observedUpdates: heartbeatUpdates,
        firstUpdatedAtMs,
        lastUpdatedAtMs,
        deltaUpdatedAtMs: lastUpdatedAtMs - firstUpdatedAtMs,
        parseFailures,
      },
      discovery: {
        providers: sanitizeValue(discovery.providers),
        rejected: sanitizeValue(discovery.rejected),
      },
    };

    // ------------------------------------------------------------------
    // (c) Real HTTP round trips over the loopback provider server
    // ------------------------------------------------------------------
    const healthRoundTrip = await rawHttp(providerServer, 'GET', '/v1/health');
    assert.equal(healthRoundTrip.response.httpStatus, 200);
    assert.equal(healthRoundTrip.response.body.ok, true);
    assert.equal(healthRoundTrip.response.body.providerId, PROVIDER_ID);

    const targetsRoundTripUnlocked = await rawHttp(providerServer, 'GET', '/v1/targets');
    assert.equal(targetsRoundTripUnlocked.response.httpStatus, 200);
    assert.equal(targetsRoundTripUnlocked.response.body.ok, true);
    assert.equal(targetsRoundTripUnlocked.response.body.targets[0].id, TARGET_ID);
    assert.equal(targetsRoundTripUnlocked.response.body.targets[0].takeoverActive, false);

    const observeRoundTrip = await rawHttp(providerServer, 'POST', '/v1/observe', {
      body: {
        targetId: TARGET_ID,
        maxWidth: 320,
        maxHeight: 200,
        coordinateMode: 'normalized_1000',
      },
    });
    assert.equal(observeRoundTrip.response.httpStatus, 200);
    assert.equal(observeRoundTrip.response.body.ok, true);
    assert.equal(observeRoundTrip.response.body.mimeType, 'image/png');
    assert.equal(observeRoundTrip.response.body.imageSize.width, 320);
    assert.equal(observeRoundTrip.response.body.imageSize.height, 200);
    assert.equal(observeRoundTrip.response.body.imageBase64.redacted, true);
    assert.ok(observeRoundTrip.response.body.imageBase64.bytes > 0);

    const actRoundTrip = await rawHttp(providerServer, 'POST', '/v1/act', {
      body: {
        targetId: TARGET_ID,
        coordinateMode: 'normalized_1000',
        actions: [{ kind: 'click', x: 500, y: 400 }],
        overrideHumanTakeover: false,
      },
    });
    assert.equal(actRoundTrip.response.httpStatus, 200);
    assert.equal(actRoundTrip.response.body.ok, true);
    assert.equal(actRoundTrip.response.body.executed, 1);

    const takeoverRoundTrip = await rawHttp(providerServer, 'POST', '/v1/takeover', {
      body: {
        targetId: TARGET_ID,
        active: true,
        holder: 'human',
        reason: 'K1 baseline panel lock',
      },
      extraHeaders: { 'X-Kiki-Human-Panel-Token': humanPanelToken },
      displayHeaders: { 'X-Kiki-Human-Panel-Token': '<valid-human-panel-token:redacted>' },
    });
    assert.equal(takeoverRoundTrip.response.httpStatus, 200);
    assert.equal(takeoverRoundTrip.response.body.ok, true);
    assert.equal(takeoverRoundTrip.response.body.takeoverActive, true);
    assert.equal(locked, true);

    const httpRoundTrips = {
      health: healthRoundTrip,
      targets_unlocked: targetsRoundTripUnlocked,
      observe: observeRoundTrip,
      act_unlocked: actRoundTrip,
      takeover_lock_by_panel: takeoverRoundTrip,
    };

    // ------------------------------------------------------------------
    // (d) 409 human_takeover_active + cannot self-release / forge panel identity
    // ------------------------------------------------------------------
    const directActBody = {
      targetId: TARGET_ID,
      coordinateMode: 'normalized_1000',
      actions: [{ kind: 'click', x: 500, y: 400 }],
      overrideHumanTakeover: false,
    };
    const actAttemptsBeforeDirect = remoteStats.actAttempts;
    const directAct409 = await actProviderTarget(providerForCalls, directActBody);
    const actAttemptsAfterDirect = remoteStats.actAttempts;
    assert.equal(directAct409.httpStatus, 409);
    assert.equal(directAct409.ok, false);
    assert.equal(directAct409.code, 'human_takeover_active');
    assert.equal(directAct409.takeoverActive, true);
    assert.equal(actAttemptsAfterDirect - actAttemptsBeforeDirect, 1);
    assert.equal(locked, true);

    service = createCuaService({
      localDriver: createDeterministicLocalDriver(),
      env: { KIKI_CUA_BUS_DIR: busDir },
      dataDir: stateDir,
    });

    const selectRes = await service.executeTool('cua_targets', { action: 'select', targetId: TARGET_ID }, {});
    const selectParsed = JSON.parse(selectRes.output);
    assert.equal(selectParsed.ok, true);
    assert.equal(selectParsed.selectedTargetId, TARGET_ID);

    const agentActAttemptsBefore = remoteStats.actAttempts;
    const agentActRes = await service.executeTool('cua_act', {
      targetId: TARGET_ID,
      actions: [{ kind: 'click', x: 500, y: 400 }],
      observeAfter: false,
      overrideHumanTakeover: true,
    }, {});
    const agentActParsed = JSON.parse(agentActRes.output);
    const agentActAttemptsAfter = remoteStats.actAttempts;
    assert.equal(agentActRes.isError, true);
    assert.equal(agentActParsed.code, 'human_takeover_active');
    assert.equal(agentActAttemptsAfter - agentActAttemptsBefore, 0);

    const toolReleaseTakeoverBefore = remoteStats.takeoverCalls;
    const toolReleaseRes = await service.executeTool('cua_targets', {
      action: 'takeover',
      targetId: TARGET_ID,
      takeoverActive: false,
    }, {});
    const toolReleaseParsed = JSON.parse(toolReleaseRes.output);
    const toolReleaseTakeoverAfter = remoteStats.takeoverCalls;
    assert.equal(toolReleaseRes.isError, true);
    assert.equal(toolReleaseParsed.code, 'human_takeover_active');
    assert.equal(toolReleaseTakeoverAfter - toolReleaseTakeoverBefore, 0);
    assert.equal(locked, true);

    const forgedInternalTakeoverBefore = remoteStats.takeoverCalls;
    const forgedInternalRes = await service.handlePanelRequest('takeover', {
      targetId: TARGET_ID,
      active: false,
    }, {}, {});
    const forgedInternalTakeoverAfter = remoteStats.takeoverCalls;
    assert.equal(forgedInternalRes.ok, false);
    assert.equal(forgedInternalRes.code, 'human_takeover_active');
    assert.equal(forgedInternalTakeoverAfter - forgedInternalTakeoverBefore, 0);
    assert.equal(locked, true);

    const forgedActBefore = remoteStats.actAttempts;
    const forgedPanelAct = await rawHttp(providerServer, 'POST', '/v1/act', {
      body: {
        targetId: TARGET_ID,
        coordinateMode: 'normalized_1000',
        actions: [{ kind: 'click', x: 500, y: 400 }],
        overrideHumanTakeover: true,
      },
      extraHeaders: { 'X-Kiki-Human-Panel-Token': forgedPanelToken },
      displayHeaders: { 'X-Kiki-Human-Panel-Token': '<forged-invalid-token>' },
    });
    const forgedActAfter = remoteStats.actAttempts;
    assert.equal(forgedPanelAct.response.httpStatus, 409);
    assert.equal(forgedPanelAct.response.body.ok, false);
    assert.equal(forgedPanelAct.response.body.code, 'human_takeover_active');
    assert.equal(forgedActAfter - forgedActBefore, 1);
    assert.equal(locked, true);

    const forgedTakeoverBefore = remoteStats.takeoverCalls;
    const forgedReleaseCallsBefore = remoteStats.takeoverReleaseCalls;
    const forgedPanelTakeover = await rawHttp(providerServer, 'POST', '/v1/takeover', {
      body: { targetId: TARGET_ID, active: false, holder: 'agent' },
      extraHeaders: { 'X-Kiki-Human-Panel-Token': forgedPanelToken },
      displayHeaders: { 'X-Kiki-Human-Panel-Token': '<forged-invalid-token>' },
    });
    const forgedTakeoverAfter = remoteStats.takeoverCalls;
    const forgedReleaseCallsAfter = remoteStats.takeoverReleaseCalls;
    assert.equal(forgedPanelTakeover.response.body.ok, false);
    assert.equal(forgedPanelTakeover.response.body.code, 'human_takeover_active');
    assert.equal(forgedTakeoverAfter - forgedTakeoverBefore, 1);
    assert.equal(forgedReleaseCallsAfter - forgedReleaseCallsBefore, 0);
    assert.equal(locked, true);

    const trustedReleaseTakeoverBefore = remoteStats.takeoverCalls;
    const releaseCallsBeforeTrusted = remoteStats.takeoverReleaseCalls;
    const trustedPanelRelease = await service.handlePanelRequest('takeover', {
      targetId: TARGET_ID,
      active: false,
    }, {}, { fromHumanPanel: true });
    const trustedReleaseTakeoverAfter = remoteStats.takeoverCalls;
    const releaseCallsAfterTrusted = remoteStats.takeoverReleaseCalls;
    assert.equal(trustedPanelRelease.ok, true);
    assert.equal(trustedPanelRelease.takeoverActive, false);
    assert.equal(trustedPanelRelease.controlledBy, 'agent');
    assert.equal(trustedReleaseTakeoverAfter - trustedReleaseTakeoverBefore, 1);
    assert.equal(releaseCallsAfterTrusted - releaseCallsBeforeTrusted, 1);
    assert.equal(locked, false);

    const postReleaseTargets = await rawHttp(providerServer, 'GET', '/v1/targets');
    assert.equal(postReleaseTargets.response.body.targets[0].takeoverActive, false);

    const lockAndAuthority = {
      lock_established_via: 'POST /v1/takeover with a valid X-Kiki-Human-Panel-Token (human panel gesture)',
      direct_provider_bus_act_409: {
        requestBody: sanitizeValue(directActBody),
        result: sanitizeValue(directAct409),
        remoteActAttemptsBefore: actAttemptsBeforeDirect,
        remoteActAttemptsAfter: actAttemptsAfterDirect,
      },
      agent_tool_cua_act_cannot_override: {
        request: {
          tool: 'cua_act',
          args: {
            targetId: TARGET_ID,
            actions: [{ kind: 'click', x: 500, y: 400 }],
            observeAfter: false,
            overrideHumanTakeover: true,
          },
        },
        isError: Boolean(agentActRes.isError),
        result: sanitizeValue(agentActParsed),
        remoteActAttemptsBefore: agentActAttemptsBefore,
        remoteActAttemptsAfter: agentActAttemptsAfter,
      },
      agent_tool_takeover_release_denied: {
        request: {
          tool: 'cua_targets',
          args: { action: 'takeover', targetId: TARGET_ID, takeoverActive: false },
        },
        isError: Boolean(toolReleaseRes.isError),
        result: sanitizeValue(toolReleaseParsed),
        remoteTakeoverCallsBefore: toolReleaseTakeoverBefore,
        remoteTakeoverCallsAfter: toolReleaseTakeoverAfter,
      },
      forged_internal_panel_identity_denied: {
        request: {
          call: "service.handlePanelRequest('takeover', { targetId, active: false }, {}, {})",
          fromHumanPanel: false,
        },
        result: sanitizeValue(forgedInternalRes),
        remoteTakeoverCallsBefore: forgedInternalTakeoverBefore,
        remoteTakeoverCallsAfter: forgedInternalTakeoverAfter,
      },
      forged_http_panel_header_act_409: {
        roundTrip: forgedPanelAct,
        remoteActAttemptsBefore: forgedActBefore,
        remoteActAttemptsAfter: forgedActAfter,
        remainedLocked: true,
      },
      forged_http_panel_header_takeover_release_denied: {
        roundTrip: forgedPanelTakeover,
        remoteTakeoverCallsBefore: forgedTakeoverBefore,
        remoteTakeoverCallsAfter: forgedTakeoverAfter,
        releaseCallsBefore: forgedReleaseCallsBefore,
        releaseCallsAfter: forgedReleaseCallsAfter,
      },
      trusted_panel_release: {
        request: {
          call: "service.handlePanelRequest('takeover', { targetId, active: false }, {}, { fromHumanPanel: true })",
          fromHumanPanel: true,
          note: 'entry.mjs handlePanelRequest hardcodes { fromHumanPanel: true } for the trusted host panel route.',
        },
        result: sanitizeValue(trustedPanelRelease),
        remoteTakeoverCallsBefore: trustedReleaseTakeoverBefore,
        remoteTakeoverCallsAfter: trustedReleaseTakeoverAfter,
        releaseCallsBefore: releaseCallsBeforeTrusted,
        releaseCallsAfter: releaseCallsAfterTrusted,
        remoteTakeoverHistory: sanitizeValue(remoteStats.takeoverHistory),
        postReleaseReadbackTargets: postReleaseTargets.response,
      },
    };

    const baseline = {
      schema: 'k1-baseline/v1',
      collectedAt: new Date().toISOString(),
      platform: process.platform,
      nodeVersion: process.version,
      plugin: {
        relativePath: 'integrations/kiki-cua/',
        manifestVersion: manifest.version,
        manifestToolsMatchDefinitions: true,
        entryRegisterTools: registeredTools,
        collectionNote: 'Collected against unmodified original kiki-cua plugin code. The local display driver is a deterministic in-script stub with no physical desktop input; provider bus flow uses real loopback HTTP via createCuaProviderServer. All secrets and embedded PNG base64 are redacted.',
      },
      toolContracts,
      providerBus: providerBusSection,
      httpRoundTrips,
      lockAndAuthority,
      remoteStats: sanitizeValue(remoteStats),
      redaction: {
        authToken: '<redacted>',
        humanPanelToken: '<redacted>',
        imageBase64: 'replaced with byte count and SHA-256',
        localPaths: 'normalized to placeholders',
      },
    };

    await writeFile(outJsonPath, `${JSON.stringify(baseline, null, 2)}\n`, 'utf8');
    const md = renderMarkdown(baseline);
    await writeFile(outMdPath, md, 'utf8');

    process.stdout.write(`K1 baseline collected successfully.\n`);
    process.stdout.write(`JSON: ${path.relative(process.cwd(), outJsonPath)}\n`);
    process.stdout.write(`MD: ${path.relative(process.cwd(), outMdPath)}\n`);
    process.stdout.write(`Tools: ${toolContracts.map((tool) => `${tool.name}(${tool.disclosure})`).join(', ')}\n`);
    process.stdout.write(`Lease heartbeat updates observed: ${heartbeatUpdates}\n`);
    process.stdout.write(`HTTP: health 200, targets 200, observe 200, act 200, takeover 200; locked act 409 verified.\n`);
    process.stdout.write(`Self-release denied; forged panel identity denied; trusted panel release verified.\n`);
  } finally {
    if (service) await service.dispose().catch(() => {});
    await providerServer.close().catch(() => {});
    await rm(tempRoot, { recursive: true, force: true }).catch(() => {});
  }
}

function formatSchemaInline(schema) {
  const required = Array.isArray(schema?.required) && schema.required.length > 0
    ? schema.required.map((name) => `\`${name}\``).join(', ')
    : 'none';
  const properties = schema?.properties && typeof schema.properties === 'object'
    ? Object.entries(schema.properties).map(([name, prop]) => {
      const bits = [];
      if (prop.type) bits.push(prop.type);
      if (Array.isArray(prop.enum)) bits.push(`enum:${prop.enum.join('|')}`);
      if (prop.default !== undefined) bits.push(`default:${JSON.stringify(prop.default)}`);
      if (prop.minimum !== undefined || prop.maximum !== undefined) bits.push(`range:${prop.minimum}..${prop.maximum}`);
      if (prop.minItems !== undefined || prop.maxItems !== undefined) bits.push(`items:${prop.minItems}..${prop.maxItems}`);
      if (prop.items?.type) bits.push(`of:${prop.items.type}`);
      return `\`${name}\` (${bits.join(', ')})`;
    }).join('; ')
    : 'none';
  return `required: ${required}; properties: ${properties}`;
}

function renderMarkdown(baseline) {
  const lines = [];
  lines.push('# K1 Baseline — kiki-cua 原版样本');
  lines.push('');
  lines.push(`- 采集时间：\`${baseline.collectedAt}\``);
  lines.push(`- 插件：\`integrations/kiki-cua/\` · manifest \`${baseline.plugin.manifestVersion}\` · tools 与 definitions 一致：\`${baseline.plugin.manifestToolsMatchDefinitions}\``);
  lines.push(`- entry 注册工具：${baseline.plugin.entryRegisterTools.map((tool) => `\`${tool.name}\` (execute=${tool.hasExecute})`).join('、')}`);
  lines.push(`- 运行时：Node \`${baseline.nodeVersion}\` · platform \`${baseline.platform}\``);
  lines.push(`- 采集口径：${baseline.plugin.collectionNote}`);
  lines.push('- 脱敏：`authToken`、`humanPanelToken` 全部替换为 `<redacted>`；`imageBase64` 仅保留字节数、MIME 元数据与 SHA-256；本机绝对路径归一化为占位符。');
  lines.push('- 原始结构化样本：`evidence/wu-1.2/k1_baseline.json`；采集脚本：`evidence/wu-1.2/collect_k1_baseline.mjs`。');
  lines.push('');

  lines.push('## (a) 4 工具契约清单');
  lines.push('');
  lines.push('| 工具 | disclosure | concurrencySafe | accesses | 参数 schema 摘要 |');
  lines.push('| --- | --- | --- | --- | --- |');
  for (const tool of baseline.toolContracts) {
    const accesses = (tool.accesses || []).map((entry) => entry?.kind).filter(Boolean).join('|') || 'none';
    lines.push(`| \`${tool.name}\` | \`${tool.disclosure}\` | \`${Boolean(tool.concurrencySafe)}\` | \`${accesses}\` | ${formatSchemaInline(tool.parameters).replaceAll('|', '\\|')} |`);
  }
  lines.push('');
  for (const tool of baseline.toolContracts) {
    lines.push(`### \`${tool.name}\``);
    lines.push('');
    lines.push(tool.description);
    lines.push('');
    lines.push('```json');
    lines.push(JSON.stringify(tool.parameters, null, 2));
    lines.push('```');
    lines.push('');
  }

  lines.push('## (b) `kiki.cua.provider.v1` 回环发现与原子租约心跳');
  lines.push('');
  const bus = baseline.providerBus;
  lines.push(`- 协议：\`${bus.protocol}\` · provider：\`${bus.providerId}\` · 目标：\`${bus.targetId}\``);
  lines.push(`- 回环端点：\`${bus.endpoint}\`（仅 127.0.0.1，临时端口）`);
  lines.push(`- 租约文件：\`${bus.leaseFile}\` · mode \`${bus.leaseFileMetadata.modeOctal}\` · ${bus.leaseFileMetadata.sizeBytes} bytes · 陈旧残留 \`.tmp\` 文件：${bus.leaseFileMetadata.atomicStaleTmpFiles}（心跳写入窗口内瞬时 \`.tmp\` 最大值 ${bus.leaseFileMetadata.transientTmpFilesSeen}，每次读取均可解析）`);
  lines.push(`- 心跳配置：heartbeatMs=\`${bus.heartbeat.configuredHeartbeatMs}\`，ttlMs=\`${bus.heartbeat.configuredTtlMs}\`；实测更新次数 \`${bus.heartbeat.observedUpdates}\`，\`updatedAtMs\` 从 \`${bus.heartbeat.firstUpdatedAtMs}\` 推进到 \`${bus.heartbeat.lastUpdatedAtMs}\`（Δ=\`${bus.heartbeat.deltaUpdatedAtMs}\` ms），读取解析失败 \`${bus.heartbeat.parseFailures}\` 次`);
  lines.push(`- 发现结果：providers=\`${bus.discovery.providers.length}\`，rejected=\`${bus.discovery.rejected.length}\``);
  lines.push('');
  lines.push('租约文件脱敏快照：');
  lines.push('');
  lines.push('```json');
  lines.push(JSON.stringify(bus.leaseSnapshot, null, 2));
  lines.push('```');
  lines.push('');
  lines.push('发现结果脱敏快照：');
  lines.push('');
  lines.push('```json');
  lines.push(JSON.stringify(bus.discovery, null, 2));
  lines.push('```');
  lines.push('');

  lines.push('## (c) `/v1/health`、`/v1/targets`、`/v1/observe`、`/v1/act`、`/v1/takeover` 真实 HTTP 往返样本');
  lines.push('');
  const roundTrips = baseline.httpRoundTrips;
  lines.push('| 样本 | 请求 | HTTP 状态 | 结果摘要 |');
  lines.push('| --- | --- | --- | --- |');
  lines.push(`| health | \`GET /v1/health\` | ${roundTrips.health.response.httpStatus} | ok=\`${roundTrips.health.response.body.ok}\` providerId=\`${roundTrips.health.response.body.providerId}\` |`);
  lines.push(`| targets | \`GET /v1/targets\` | ${roundTrips.targets_unlocked.response.httpStatus} | targetId=\`${roundTrips.targets_unlocked.response.body.targets?.[0]?.id}\` takeoverActive=\`${roundTrips.targets_unlocked.response.body.targets?.[0]?.takeoverActive}\` |`);
  lines.push(`| observe | \`POST /v1/observe\` | ${roundTrips.observe.response.httpStatus} | mimeType=\`${roundTrips.observe.response.body.mimeType}\` imageSize=\`${roundTrips.observe.response.body.imageSize?.width}x${roundTrips.observe.response.body.imageSize?.height}\` imageBase64=\`redacted(${roundTrips.observe.response.body.imageBase64?.bytes} bytes)\` |`);
  lines.push(`| act | \`POST /v1/act\` | ${roundTrips.act_unlocked.response.httpStatus} | ok=\`${roundTrips.act_unlocked.response.body.ok}\` executed=\`${roundTrips.act_unlocked.response.body.executed}\` |`);
  lines.push(`| takeover | \`POST /v1/takeover\` | ${roundTrips.takeover_lock_by_panel.response.httpStatus} | ok=\`${roundTrips.takeover_lock_by_panel.response.body.ok}\` takeoverActive=\`${roundTrips.takeover_lock_by_panel.response.body.takeoverActive}\` controlledBy=\`${roundTrips.takeover_lock_by_panel.response.body.controlledBy}\` |`);
  lines.push('');
  for (const [name, roundTrip] of Object.entries(roundTrips)) {
    lines.push(`### ${name}`);
    lines.push('');
    lines.push('```json');
    lines.push(JSON.stringify(roundTrip, null, 2));
    lines.push('```');
    lines.push('');
  }

  lines.push('## (d) 409 `human_takeover_active` 锁闭响应与无法自解/伪造面板身份的实证');
  lines.push('');
  const lock = baseline.lockAndAuthority;
  lines.push(`- 锁闭建立：${lock.lock_established_via}`);
  lines.push(`- 直接 provider-bus 调用（\`actProviderTarget\`）：HTTP \`${lock.direct_provider_bus_act_409.result.httpStatus}\`，code=\`${lock.direct_provider_bus_act_409.result.code}\`，takeoverActive=\`${lock.direct_provider_bus_act_409.result.takeoverActive}\`，远端收到请求计数 ${lock.direct_provider_bus_act_409.remoteActAttemptsBefore}→${lock.direct_provider_bus_act_409.remoteActAttemptsAfter}`);
  lines.push(`- 普通 \`cua_act\` 工具传 \`overrideHumanTakeover: true\`：isError=\`${lock.agent_tool_cua_act_cannot_override.isError}\`，code=\`${lock.agent_tool_cua_act_cannot_override.result.code}\`，远端 \`/v1/act\` 收到请求计数 ${lock.agent_tool_cua_act_cannot_override.remoteActAttemptsBefore}→${lock.agent_tool_cua_act_cannot_override.remoteActAttemptsAfter}`);
  lines.push(`- 普通 \`cua_targets\` 工具试图自解 takeover：isError=\`${lock.agent_tool_takeover_release_denied.isError}\`，code=\`${lock.agent_tool_takeover_release_denied.result.code}\`，远端 \`/v1/takeover\` 收到请求计数 ${lock.agent_tool_takeover_release_denied.remoteTakeoverCallsBefore}→${lock.agent_tool_takeover_release_denied.remoteTakeoverCallsAfter}`);
  lines.push(`- 伪造内部面板标志 \`fromHumanPanel: false\`：code=\`${lock.forged_internal_panel_identity_denied.result.code}\`，远端 \`/v1/takeover\` 收到请求计数 ${lock.forged_internal_panel_identity_denied.remoteTakeoverCallsBefore}→${lock.forged_internal_panel_identity_denied.remoteTakeoverCallsAfter}`);
  lines.push(`- 伪造 HTTP \`X-Kiki-Human-Panel-Token\` 调 \`/v1/act\`（\`overrideHumanTakeover:true\`）：HTTP \`${lock.forged_http_panel_header_act_409.roundTrip.response.httpStatus}\`，code=\`${lock.forged_http_panel_header_act_409.roundTrip.response.body.code}\`，锁仍保持`);
  lines.push(`- 伪造 HTTP 面板头调 \`/v1/takeover\`（\`active:false\`）：ok=\`${lock.forged_http_panel_header_takeover_release_denied.roundTrip.response.body.ok}\`，code=\`${lock.forged_http_panel_header_takeover_release_denied.roundTrip.response.body.code}\`，释放计数 ${lock.forged_http_panel_header_takeover_release_denied.releaseCallsBefore}→${lock.forged_http_panel_header_takeover_release_denied.releaseCallsAfter}`);
  lines.push(`- 受信面板入口 \`fromHumanPanel: true\` 释放：ok=\`${lock.trusted_panel_release.result.ok}\`，takeoverActive=\`${lock.trusted_panel_release.result.takeoverActive}\`，controlledBy=\`${lock.trusted_panel_release.result.controlledBy}\`，释放计数 ${lock.trusted_panel_release.releaseCallsBefore}→${lock.trusted_panel_release.releaseCallsAfter}；释放后独立回读 \`GET /v1/targets\` 为 takeoverActive=\`${lock.trusted_panel_release.postReleaseReadbackTargets.body.targets?.[0]?.takeoverActive}\``);
  lines.push('');
  lines.push('完整锁闭与身份伪造证伪样本：');
  lines.push('');
  lines.push('```json');
  lines.push(JSON.stringify(lock, null, 2));
  lines.push('```');
  lines.push('');
  lines.push('`remoteStats` 计数：');
  lines.push('');
  lines.push('```json');
  lines.push(JSON.stringify(baseline.remoteStats, null, 2));
  lines.push('```');
  lines.push('');
  return `${lines.join('\n')}\n`;
}

await main();
