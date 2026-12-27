import { createDiveService } from './lib/dive-service.mjs';
import { createNativeDeviceIpcTransport } from './lib/device-ipc-transport.mjs';
import { createDeviceRuntimeAdapter } from './lib/device-runtime-adapter.mjs';
import { definitions } from './lib/definitions.mjs';
import { createDiveSlotHandlers } from './lib/slots.mjs';

const nativeDeviceIpcTransport = createNativeDeviceIpcTransport({
  endpoint: process.env.KIKI_DIVE_DEVICE_IPC_ENDPOINT || null,
  runtimeFile: process.env.KIKI_DIVE_DEVICE_RUNTIME_FILE || null,
});

const deviceRuntimeAdapter = createDeviceRuntimeAdapter({
  transport: nativeDeviceIpcTransport,
  endpoint: process.env.KIKI_DIVE_DEVICE_IPC_ENDPOINT || null,
  clientName: 'kiki-dive',
});

const diveService = createDiveService({ deviceRuntimeAdapter });

export function register(api) {
  for (const definition of definitions) {
    api.registerTool(definition, async (args, context) => {
      try {
        context?.signal?.throwIfAborted?.();
        return await diveService.executeTool(definition.name, args ?? {}, context ?? {});
      } catch (error) {
        const rawMessage = error?.message || String(error);
        const cleaned = rawMessage.replace(/^desktop error:\s*/i, '').trim() || rawMessage;
        const message = typeof deviceRuntimeAdapter?.redactText === 'function'
          ? deviceRuntimeAdapter.redactText(cleaned)
          : cleaned;
        const rawCode = typeof error?.code === 'string' && error.code.trim() ? error.code.trim() : '';
        const code = rawCode && rawCode !== 'desktop'
          ? rawCode
          : (/not found|no longer open|no longer exists/i.test(message) ? 'window_not_found' : 'tool_error');
        return {
          isError: true,
          output: JSON.stringify({
            ok: false,
            code,
            message,
            error: message,
            ...(error?.targetId ? { targetId: error.targetId } : {}),
            ...(Array.isArray(error?.searchedCandidates) ? { searchedCandidates: error.searchedCandidates } : {}),
          }, null, 2),
        };
      }
    });
  }
}

export async function activate(context = {}) {
  const hasTransportOverride = context?.deviceRuntimeTransport !== undefined;
  const endpointPatch = context?.settings?.deviceIpcEndpoint;
  const runtimeFilePatch = context?.settings?.deviceRuntimeFile;
  const timeoutMsPatch = context?.settings?.deviceIpcTimeoutMs;
  const hostTokenPatch = context?.deviceHostToken;
  const homeDirPatch = context?.userHome;

  if (
    hasTransportOverride
    || endpointPatch !== undefined
    || runtimeFilePatch !== undefined
    || timeoutMsPatch !== undefined
    || hostTokenPatch !== undefined
    || homeDirPatch !== undefined
  ) {
    deviceRuntimeAdapter.configure({
      ...(hasTransportOverride ? { transport: context.deviceRuntimeTransport } : {}),
      ...(endpointPatch !== undefined ? { endpoint: endpointPatch } : {}),
      ...(runtimeFilePatch !== undefined ? { runtimeFile: runtimeFilePatch } : {}),
      ...(timeoutMsPatch !== undefined ? { timeoutMs: timeoutMsPatch } : {}),
      ...(hostTokenPatch !== undefined ? { hostToken: hostTokenPatch } : {}),
      ...(homeDirPatch !== undefined ? { homeDir: homeDirPatch } : {}),
    });
  }
  return diveService.activate(context);
}

export async function deactivate() {
  await diveService.dispose();
}

export async function handlePanelRequest(action, args, context) {
  return diveService.handlePanelRequest(action, args, context, { fromHumanPanel: true });
}

export async function openPanelStream(stream, args, session, context) {
  return diveService.openPanelStream(stream, args, session, context);
}

export function getDeviceRuntimeAdapter() {
  return deviceRuntimeAdapter;
}

export const slots = createDiveSlotHandlers(diveService);

export const __FAST_PANEL_BOOT_V2__ = true;
