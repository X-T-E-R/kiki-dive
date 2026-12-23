export const KIKI_DIVE_PLUGIN_ID = 'kiki-dive';

export function buildDiveGuiSlots(pluginId = KIKI_DIVE_PLUGIN_ID, liveSummary = null) {
  const targets = Array.isArray(liveSummary?.targets) ? liveSummary.targets : [];
  const selectedId = liveSummary?.selectedTargetId || 'local:primary';
  const activeTarget = targets.find((t) => t.id === selectedId) || targets[0];
  const takeover = Boolean(activeTarget?.takeoverActive);

  const slots = [
    {
      slot: 'composer-toolbar',
      pluginId,
      id: 'dive-preview-toolbar',
      label: {
        default: 'Dive',
        en: 'Dive',
        zh: 'Dive 预览',
      },
      tooltip: {
        default: 'Open live Kiki Dive desktop & cross-device preview in workspace',
        en: 'Open live Kiki Dive desktop & cross-device preview in workspace',
        zh: '在工作区打开 Kiki Dive 桌面与跨端实时画面及接管控制',
      },
      icon: 'monitor',
      tone: takeover ? 'warning' : 'neutral',
      order: 35,
      action: {
        kind: 'open_plugin_panel',
        panelId: 'preview',
      },
    },
    {
      slot: 'slash-command',
      pluginId,
      id: 'dive-preview-slash',
      icon: 'monitor',
      command: 'dive-preview',
      description: {
        default: 'Open the live Dive Preview workspace tab',
        en: 'Open the live Dive Preview workspace tab',
        zh: '打开 Kiki Dive 实时预览工作区面板',
      },
      needsSession: false,
      action: {
        kind: 'open_plugin_panel',
        panelId: 'preview',
      },
    },
    {
      slot: 'tool-card-renderer',
      pluginId,
      id: 'dive-tool-card',
      icon: 'monitor',
      toolNames: ['dive_targets', 'dive_observe', 'dive_act', 'dive_windows', 'dive_run'],
      actionVerb: {
        default: 'Kiki Dive',
        en: 'Kiki Dive',
        zh: 'Dive 操控',
      },
      targetFieldPath: 'args.targetId',
      summaryFields: [
        {
          label: { default: 'Target', en: 'Target', zh: '目标' },
          sourcePath: 'args.targetId',
          format: 'code',
        },
        {
          label: { default: 'Action', en: 'Action', zh: '动作' },
          sourcePath: 'args.action',
          format: 'badge',
        },
      ],
      detailFields: [],
    },
  ];

  if (activeTarget) {
    slots.push({
      slot: 'status-capsule',
      pluginId,
      id: 'dive-target-capsule',
      icon: 'monitor',
      label: {
        default: activeTarget.id,
        en: activeTarget.id,
        zh: activeTarget.id,
      },
      valueText: takeover ? 'Takeover' : `${activeTarget.dimensions?.width || 0}×${activeTarget.dimensions?.height || 0}`,
      dotTone: takeover ? 'warn' : 'ok',
      order: 30,
      action: {
        kind: 'open_plugin_panel',
        panelId: 'preview',
      },
    });
  }

  return slots;
}

export const DIVE_HTTP_ROUTES = [
  { method: 'GET', subpath: '/preview/state', scopeAcl: 'session' },
  { method: 'POST', subpath: '/preview/frame', scopeAcl: 'session' },
  { method: 'POST', subpath: '/preview/action', scopeAcl: 'session' },
  { method: 'POST', subpath: '/preview/takeover', scopeAcl: 'session' },
];

export function createDiveSlotHandlers(diveService, { pluginId = KIKI_DIVE_PLUGIN_ID } = {}) {
  return {
    async 'E5:prompt-context'(payload = {}, context = {}) {
      try {
        const inv = typeof diveService.peekTargets === 'function'
          ? await diveService.peekTargets({ context, maxAgeMs: 15_000, waitBudgetMs: 200 })
          : await diveService.collectAllTargets({ context, fast: true });
        const toolContext = payload?.toolContext;
        const remote = inv.targets.filter((t) => t.providerId !== 'local' && t.online !== false);
        const active = inv.targets.find((t) => t.id === inv.selectedTargetId);
        const parts = [`Selected target: ${inv.selectedTargetId}`];
        if (active?.takeoverActive) {
          parts.push('Human Takeover is ACTIVE on selected target (plugin__kiki_dive__dive_act will pause until released)');
        }
        if (toolContext === 'cold') {
          if (!active?.takeoverActive) {
            return { sections: [] };
          }
        } else {
          if (toolContext !== 'active' && remote.length === 0 && !active?.takeoverActive) {
            return { sections: [] };
          }
          if (remote.length > 0) {
            parts.push(`Remote Dive targets (${remote.length}): ${remote.map((t) => `${t.id} (${t.label}, ${t.dimensions?.width}x${t.dimensions?.height})`).join('; ')}`);
          }
        }
        return {
          sections: [
            {
              id: 'dive-targets-context',
              title: 'Kiki Dive targets',
              content: parts.join('. ') + '.',
            },
          ],
        };
      } catch {
        return { sections: [] };
      }
    },

    async 'E8:tool-pipeline'(payload = {}) {
      return { action: 'continue', args: payload?.args };
    },

    async 'E12:server-gui-slots'(payload = {}, context = {}) {
      const kind = payload?.kind ?? payload?.action ?? 'describe';

      if (kind === 'describe') {
        let liveSummary = null;
        try {
          liveSummary = typeof diveService.peekTargets === 'function'
            ? await diveService.peekTargets({ context, maxAgeMs: 15_000, waitBudgetMs: 200 })
            : await diveService.collectAllTargets({ context, fast: true });
        } catch {}
        return {
          guiSlots: buildDiveGuiSlots(pluginId, liveSummary),
          routes: DIVE_HTTP_ROUTES,
        };
      }

      if (kind === 'http-route') {
        const subpath = String(payload.subpath || '').replace(/^\/+|\/+$/g, '');
        const body = payload.body && typeof payload.body === 'object' ? payload.body : {};
        if (subpath === 'preview/state' && payload.method === 'GET') {
          return { status: 200, data: await diveService.handlePanelRequest('state', { fast: true }, context) };
        }
        if (subpath === 'preview/frame' && payload.method === 'POST') {
          return { status: 200, data: await diveService.handlePanelRequest('frame', body, context) };
        }
        if (subpath === 'preview/action' && payload.method === 'POST') {
          const { fromHumanPanel: _ignored, ...sanitized } = body;
          return { status: 200, data: await diveService.handlePanelRequest('action', sanitized, context, { fromHumanPanel: true }) };
        }
        if (subpath === 'preview/takeover' && payload.method === 'POST') {
          const { fromHumanPanel: _ignored, ...sanitized } = body;
          return { status: 200, data: await diveService.handlePanelRequest('takeover', sanitized, context, { fromHumanPanel: true }) };
        }
        return { status: 404, errorMessage: `Unknown Dive route: ${payload.method} /${subpath}` };
      }

      return {
        guiSlots: buildDiveGuiSlots(pluginId),
        routes: DIVE_HTTP_ROUTES,
      };
    },
  };
}
