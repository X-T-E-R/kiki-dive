import { createDiveService } from './lib/dive-service.mjs';
import { definitions } from './lib/definitions.mjs';
import { createDiveSlotHandlers } from './lib/slots.mjs';

const diveService = createDiveService();

export function register(api) {
  for (const definition of definitions) {
    api.registerTool(definition, async (args, context) => {
      try {
        context?.signal?.throwIfAborted?.();
        return await diveService.executeTool(definition.name, args ?? {}, context ?? {});
      } catch (error) {
        const rawMessage = error?.message || String(error);
        const message = rawMessage.replace(/^desktop error:\s*/i, '').trim() || rawMessage;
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

export async function activate(context) {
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

export const slots = createDiveSlotHandlers(diveService);

export const __FAST_PANEL_BOOT_V2__ = true;
