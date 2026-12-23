import assert from 'node:assert/strict';
import { mkdtemp, rm } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

import {
  actProviderTarget,
  createCuaProviderServer,
  discoverCuaProviders,
  fetchProviderTargets,
  observeProviderTarget,
  setProviderTakeover,
} from '../lib/provider-bus.mjs';

async function startProvider({ handlers = {} } = {}) {
  const workDir = await mkdtemp(path.join(os.tmpdir(), 'kiki-cua-authority-'));
  const busDir = path.join(workDir, 'providers');
  const server = await createCuaProviderServer({
    providerId: 'test-remote-provider',
    displayName: 'Test Remote Provider',
    busDir,
    handlers: {
      async listTargets() {
        return [
          {
            id: 'remote:desk-1',
            providerId: 'test-remote-provider',
            kind: 'remote-desktop',
            label: 'Remote Surface',
            online: true,
            takeoverActive: false,
            controlledBy: 'agent',
            dimensions: { width: 1280, height: 800, scaleFactor: 1 },
            capabilities: ['screenshot', 'click', 'type', 'takeover'],
          },
        ];
      },
      ...handlers,
    },
  });
  const discovered = await discoverCuaProviders({ busDir });
  assert.equal(discovered.providers.length, 1);
  return {
    server,
    provider: discovered.providers[0],
    async close() {
      await server.close();
      await rm(workDir, { recursive: true, force: true });
    },
  };
}

test('backward compatibility: without authority hooks act/observe/targets/takeover keep exact v1 contract', async () => {
  const recorded = { observe: [], act: [], takeover: [], listTargets: 0 };
  let locked = false;
  const env = await startProvider({
    handlers: {
      async listTargets() {
        recorded.listTargets += 1;
        return [
          {
            id: 'remote:desk-1',
            providerId: 'test-remote-provider',
            kind: 'remote-desktop',
            label: 'Remote Surface',
            online: true,
            takeoverActive: locked,
            controlledBy: locked ? 'human' : 'agent',
            dimensions: { width: 1280, height: 800, scaleFactor: 1 },
            capabilities: ['screenshot', 'click', 'type', 'takeover'],
          },
        ];
      },
      async observe(body) {
        recorded.observe.push(body);
        return { ok: true, targetId: body.targetId, capturedAtMs: 1, mimeType: 'image/png', imageBase64: '', logicalSize: { width: 1280, height: 800 } };
      },
      async act(body) {
        recorded.act.push(body);
        if (locked) {
          return { ok: false, code: 'human_takeover_active', takeoverActive: true, message: 'Locked by operator' };
        }
        return { ok: true, targetId: body.targetId, executed: body.actions.length, results: body.actions.map((a) => ({ kind: a.kind })) };
      },
      async takeover(body) {
        recorded.takeover.push(body);
        locked = Boolean(body.active);
        return { ok: true, targetId: body.targetId, takeoverActive: locked, controlledBy: locked ? 'human' : 'agent' };
      },
    },
  });

  try {
    const observeBody = { targetId: 'remote:desk-1', maxWidth: 640, maxHeight: 400, coordinateMode: 'normalized_1000' };
    const observeRes = await observeProviderTarget(env.provider, observeBody);
    assert.equal(observeRes.ok, true);
    assert.deepEqual(recorded.observe[0], observeBody);

    const actBody = {
      targetId: 'remote:desk-1',
      coordinateMode: 'normalized_1000',
      actions: [{ kind: 'click', x: 420, y: 310 }],
      overrideHumanTakeover: false,
    };
    const actRes = await actProviderTarget(env.provider, actBody);
    assert.equal(actRes.ok, true);
    assert.deepEqual(recorded.act[0], actBody);
    assert.deepEqual(Object.keys(recorded.act[0]), Object.keys(actBody));

    const targets = await fetchProviderTargets(env.provider);
    assert.equal(targets.length, 1);
    assert.equal(targets[0].id, 'remote:desk-1');
    assert.equal(targets[0].providerId, 'test-remote-provider');

    const takeoverBody = { targetId: 'remote:desk-1', active: true, holder: 'human' };
    const takeoverRes = await setProviderTakeover(env.provider, takeoverBody);
    assert.equal(takeoverRes.ok, true);
    assert.deepEqual(recorded.takeover[0], takeoverBody);

    const lockedRes = await actProviderTarget(env.provider, actBody);
    assert.equal(lockedRes.ok, false);
    assert.equal(lockedRes.httpStatus, 409);
    assert.equal(lockedRes.code, 'human_takeover_active');
    assert.equal(lockedRes.takeoverActive, true);
    assert.equal(lockedRes.message, 'Locked by operator');
    assert.deepEqual(recorded.act[1], actBody);
  } finally {
    await env.close();
  }
});

test('authorizeRemoteAction denial returns structured rejection with zero remote /v1/act requests', async () => {
  let actCalls = 0;
  const env = await startProvider({
    handlers: {
      async act() {
        actCalls += 1;
        return { ok: true, targetId: 'remote:desk-1', executed: 1, results: [] };
      },
    },
  });

  try {
    const actBody = {
      targetId: 'remote:desk-1',
      coordinateMode: 'normalized_1000',
      actions: [{ kind: 'click', x: 100, y: 200 }],
      overrideHumanTakeover: false,
    };
    const authContexts = [];
    const settled = [];

    const denied = await actProviderTarget(env.provider, actBody, {
      authorizeRemoteAction: async (ctx) => {
        authContexts.push(ctx);
        return { ok: false, code: 'authority_lease_denied', message: 'No active execution authority lease.' };
      },
      onRemoteActionSettled: async (ctx) => settled.push(ctx),
    });

    assert.equal(actCalls, 0);
    assert.equal(settled.length, 0);
    assert.equal(authContexts.length, 1);
    assert.equal(authContexts[0].action, 'act');
    assert.equal(authContexts[0].method, 'POST');
    assert.equal(authContexts[0].route, '/v1/act');
    assert.deepEqual(authContexts[0].requestBody, actBody);
    assert.equal(authContexts[0].provider.providerId, 'test-remote-provider');
    assert.equal('authToken' in authContexts[0].provider, false);
    assert.equal('humanPanelToken' in authContexts[0].provider, false);

    assert.deepEqual(denied, {
      ok: false,
      code: 'authority_lease_denied',
      message: 'No active execution authority lease.',
      authorizationDenied: true,
      remoteRequestSent: false,
      providerId: 'test-remote-provider',
      targetId: 'remote:desk-1',
    });

    const falseDenied = await actProviderTarget(env.provider, actBody, {
      authorizeRemoteAction: async () => false,
    });
    assert.equal(falseDenied.ok, false);
    assert.equal(falseDenied.code, 'remote_action_denied');
    assert.equal(falseDenied.authorizationDenied, true);
    assert.equal(falseDenied.remoteRequestSent, false);
    assert.equal(actCalls, 0);

    const thrownDenied = await actProviderTarget(env.provider, actBody, {
      authorizeRemoteAction: async () => {
        const err = new Error('Lease was revoked by the host');
        err.code = 'authority_lease_revoked';
        throw err;
      },
      onRemoteActionSettled: async (ctx) => settled.push(ctx),
    });
    assert.equal(thrownDenied.ok, false);
    assert.equal(thrownDenied.code, 'authority_lease_revoked');
    assert.equal(thrownDenied.message, 'Lease was revoked by the host');
    assert.equal(thrownDenied.authorizationDenied, true);
    assert.equal(thrownDenied.remoteRequestSent, false);
    assert.equal(actCalls, 0);
    assert.equal(settled.length, 0);
  } finally {
    await env.close();
  }
});

test('authorized act forwards exact unmodified v1 body, settles in finally, and preserves 409', async () => {
  let locked = false;
  let throwNext = false;
  const recordedBodies = [];
  const env = await startProvider({
    handlers: {
      async act(body) {
        recordedBodies.push(body);
        if (throwNext) {
          throwNext = false;
          throw new Error('Simulated provider crash');
        }
        if (locked) {
          return { ok: false, code: 'human_takeover_active', takeoverActive: true, message: 'Locked by operator' };
        }
        return {
          ok: true,
          targetId: body.targetId,
          executed: body.actions.length,
          results: body.actions.map((a) => ({ kind: a.kind })),
        };
      },
    },
  });

  try {
    const actBody = {
      targetId: 'remote:desk-1',
      coordinateMode: 'target_pixels',
      actions: [
        { kind: 'click', x: 10, y: 20 },
        { kind: 'type', text: 'hello', submit: true },
      ],
      overrideHumanTakeover: false,
    };
    const permit = { ok: true, permitId: 'permit-001', leaseId: 'lease-abc' };
    const authCalls = [];
    const settlements = [];
    const hooks = {
      authorizeRemoteAction: async (ctx) => {
        authCalls.push(ctx);
        return permit;
      },
      onRemoteActionSettled: async (ctx) => {
        settlements.push(ctx);
      },
    };

    const okRes = await actProviderTarget(env.provider, actBody, hooks);
    assert.equal(okRes.ok, true);
    assert.equal(okRes.executed, 2);
    assert.equal(recordedBodies.length, 1);
    assert.deepEqual(recordedBodies[0], actBody);
    assert.equal('authorization' in recordedBodies[0], false);
    assert.equal(authCalls.length, 1);
    assert.equal(settlements.length, 1);
    assert.deepEqual(settlements[0].authorization, permit);
    assert.deepEqual(settlements[0].result, okRes);
    assert.equal(settlements[0].error, undefined);
    assert.deepEqual(settlements[0].requestBody, actBody);

    locked = true;
    const lockedRes = await actProviderTarget(env.provider, actBody, hooks);
    assert.equal(lockedRes.ok, false);
    assert.equal(lockedRes.httpStatus, 409);
    assert.equal(lockedRes.code, 'human_takeover_active');
    assert.equal(lockedRes.takeoverActive, true);
    assert.equal(lockedRes.message, 'Locked by operator');
    assert.equal(recordedBodies.length, 2);
    assert.deepEqual(recordedBodies[1], actBody);
    assert.equal(authCalls.length, 2);
    assert.equal(settlements.length, 2);
    assert.deepEqual(settlements[1].authorization, permit);
    assert.equal(settlements[1].error, undefined);
    assert.equal(settlements[1].result.httpStatus, 409);
    assert.equal(settlements[1].result.code, 'human_takeover_active');

    locked = false;
    throwNext = true;
    await assert.rejects(
      () => actProviderTarget(env.provider, actBody, hooks),
      (err) => err.status === 500 && /Simulated provider crash/.test(err.message),
    );
    assert.equal(authCalls.length, 3);
    assert.equal(settlements.length, 3);
    assert.deepEqual(settlements[2].authorization, permit);
    assert.ok(settlements[2].error instanceof Error);
    assert.equal(settlements[2].error.status, 500);
    assert.equal(settlements[2].result, undefined);
  } finally {
    await env.close();
  }
});

test('read-only observe/targets never request or occupy write authority hooks', async () => {
  let actCalls = 0;
  let observeCalls = 0;
  let listTargetsCalls = 0;
  const env = await startProvider({
    handlers: {
      async listTargets() {
        listTargetsCalls += 1;
        return [
          {
            id: 'remote:desk-1',
            providerId: 'test-remote-provider',
            kind: 'remote-desktop',
            label: 'Remote Surface',
            online: true,
            takeoverActive: false,
            controlledBy: 'agent',
            dimensions: { width: 1280, height: 800, scaleFactor: 1 },
            capabilities: ['screenshot', 'click', 'type', 'takeover'],
          },
        ];
      },
      async observe(body) {
        observeCalls += 1;
        return { ok: true, targetId: body.targetId, capturedAtMs: 1, mimeType: 'image/png', imageBase64: '', logicalSize: { width: 1280, height: 800 } };
      },
      async act() {
        actCalls += 1;
        return { ok: true, targetId: 'remote:desk-1', executed: 1, results: [] };
      },
    },
  });

  try {
    let authorityRequests = 0;
    let authoritySettlements = 0;
    const readonlyOptions = {
      authorizeRemoteAction: async () => {
        authorityRequests += 1;
        return { ok: true, permitId: 'should-never-be-issued' };
      },
      onRemoteActionSettled: async () => {
        authoritySettlements += 1;
      },
    };

    const targets = await fetchProviderTargets(env.provider, readonlyOptions);
    assert.equal(targets.length, 1);
    const observed = await observeProviderTarget(env.provider, {
      targetId: 'remote:desk-1',
      maxWidth: 640,
      maxHeight: 400,
      coordinateMode: 'normalized_1000',
    }, readonlyOptions);
    assert.equal(observed.ok, true);

    assert.equal(authorityRequests, 0);
    assert.equal(authoritySettlements, 0);
    assert.equal(actCalls, 0);
    assert.equal(observeCalls, 1);
    assert.equal(listTargetsCalls, 1);
  } finally {
    await env.close();
  }
});
