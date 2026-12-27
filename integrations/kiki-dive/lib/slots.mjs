export const KIKI_DIVE_PLUGIN_ID = 'kiki-dive';

export const DIVE_SLOT_ICON = 'panel';

export function buildDiveGuiSlots(pluginId = KIKI_DIVE_PLUGIN_ID, liveSummary = null) {
  const targets = Array.isArray(liveSummary?.targets) ? liveSummary.targets : [];
  const hasExplicitSelected = typeof liveSummary?.selectedTargetId === 'string' && liveSummary.selectedTargetId.trim().length > 0;
  const selectedId = hasExplicitSelected ? liveSummary.selectedTargetId.trim() : (targets[0]?.id || null);
  const activeTarget = selectedId
    ? (targets.find((t) => t.id === selectedId) || null)
    : null;
  const takeover = Boolean(activeTarget?.takeoverActive);
  const emergencyLatched = Boolean(liveSummary?.emergencyLatched);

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
      icon: DIVE_SLOT_ICON,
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
      icon: DIVE_SLOT_ICON,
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
      icon: DIVE_SLOT_ICON,
      toolNames: ['dive_targets', 'dive_observe', 'dive_act', 'dive_windows', 'dive_run', 'dive_control'],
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

  const isColdEmpty = liveSummary?.freshness === 'cold' && targets.length === 0;
  const capsuleTarget = activeTarget
    || (isColdEmpty
      ? { id: selectedId || 'Dive', verified: false, presence: 'unknown', dimensions: { width: 0, height: 0 } }
      : (selectedId
        ? { id: selectedId, missing: true, online: false, presence: 'offline', dimensions: { width: 0, height: 0 } }
        : (liveSummary ? { id: 'Dive', verified: false, presence: 'unknown', dimensions: { width: 0, height: 0 } } : null)));
  if (capsuleTarget) {
    const isPhone = capsuleTarget.platform === 'android'
      || capsuleTarget.kind === 'android_phone'
      || String(capsuleTarget.id || '').startsWith('phone:');
    const w = Number(capsuleTarget.dimensions?.width || 0);
    const h = Number(capsuleTarget.dimensions?.height || 0);
    const phase = capsuleTarget.connection?.phase || null;
    const isUnverified = capsuleTarget.presence === 'unknown'
      || capsuleTarget.verified === false
      || (liveSummary?.freshness === 'cold' && w === 0 && h === 0 && !capsuleTarget.missing);
    const isOffline = Boolean(capsuleTarget.missing)
      || capsuleTarget.online === false
      || phase === 'lost'
      || phase === 'detached'
      || phase === 'offline';

    let valueText;
    let dotTone;
    if (emergencyLatched) {
      valueText = 'E-Stop';
      dotTone = 'danger';
    } else if (isOffline && !isUnverified) {
      valueText = 'Offline';
      dotTone = 'warn';
    } else if (takeover) {
      valueText = 'Takeover';
      dotTone = 'warn';
    } else if (isUnverified) {
      valueText = 'Unverified';
      dotTone = 'neutral';
    } else if (w > 0 && h > 0) {
      valueText = `${w}×${h}`;
      dotTone = 'ok';
    } else {
      valueText = 'Unverified';
      dotTone = 'neutral';
    }

    slots.push({
      slot: 'status-capsule',
      pluginId,
      id: 'dive-target-capsule',
      icon: isPhone ? 'smartphone' : DIVE_SLOT_ICON,
      label: {
        default: capsuleTarget.id,
        en: capsuleTarget.id,
        zh: capsuleTarget.id,
      },
      valueText,
      dotTone,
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

export const DEFAULT_E5_MAX_CONTEXT_BYTES = 2048;

function utf8Bytes(str) {
  return Buffer.byteLength(String(str ?? ''), 'utf8');
}

function truncateUtf8(str, maxBytes) {
  const s = String(str ?? '');
  if (maxBytes <= 0) return '';
  if (utf8Bytes(s) <= maxBytes) return s;
  const suffix = '...';
  const suffixBytes = utf8Bytes(suffix);
  const limit = Math.max(0, maxBytes - suffixBytes);
  let out = '';
  for (const ch of s) {
    if (utf8Bytes(out + ch) > limit) break;
    out += ch;
  }
  return out + (limit > 0 ? suffix : '');
}

function escapeXmlAttr(value) {
  return String(value ?? '')
    .replace(/&/g, '&amp;')
    .replace(/"/g, '&quot;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;');
}

function formatOperatorSessionLine(sess) {
  const attrs = [
    `id="${escapeXmlAttr(sess.session_id)}"`,
    `state="${escapeXmlAttr(sess.state || 'running')}"`,
    `engine="${escapeXmlAttr(sess.engine || 'auto')}"`,
    ...(sess.provider ? [`provider="${escapeXmlAttr(sess.provider)}"`] : []),
    ...(sess.model ? [`model="${escapeXmlAttr(sess.model)}"`] : []),
    ...(sess.target_summary ? [`target="${escapeXmlAttr(sess.target_summary)}"`] : []),
    ...(typeof sess.queued_count === 'number' && sess.queued_count > 0 ? [`queued="${sess.queued_count}"`] : []),
    ...(sess.pending_input?.pending_id ? [`pending_id="${escapeXmlAttr(sess.pending_input.pending_id)}"`] : []),
  ];
  return `  <session ${attrs.join(' ')} />`;
}

function packBoundedSessionBlock(sessions, budgetBytes, { trailingHint = '' } = {}) {
  if (!Array.isArray(sessions) || sessions.length === 0 || budgetBytes <= 0) return '';

  const openTag = '<operator-sessions>';
  const closeTag = '</operator-sessions>';
  const hintSuffix = trailingHint ? `\n${trailingHint}` : '';
  const keptLines = [];

  for (let i = 0; i < sessions.length; i += 1) {
    const line = formatOperatorSessionLine(sessions[i]);
    const remaining = sessions.length - (i + 1);
    const omittedLine = remaining > 0 ? `  <omitted count="${remaining}" />` : '';
    const candidateLines = [...keptLines, line, ...(omittedLine ? [omittedLine] : [])];
    const candidateBlock = `${openTag}\n${candidateLines.join('\n')}\n${closeTag}${hintSuffix}`;
    if (utf8Bytes(candidateBlock) > budgetBytes) {
      const totalOmitted = sessions.length - keptLines.length;
      const fallbackWithHint = `${openTag}\n${[...keptLines, `  <omitted count="${totalOmitted}" />`].join('\n')}\n${closeTag}${hintSuffix}`;
      if (utf8Bytes(fallbackWithHint) <= budgetBytes) return fallbackWithHint;
      const fallbackNoHint = `${openTag}\n${[...keptLines, `  <omitted count="${totalOmitted}" />`].join('\n')}\n${closeTag}`;
      if (utf8Bytes(fallbackNoHint) <= budgetBytes) return fallbackNoHint;
      const minimalOmitted = `${openTag}\n  <omitted count="${sessions.length}" />\n${closeTag}`;
      return utf8Bytes(minimalOmitted) <= budgetBytes ? minimalOmitted : '';
    }
    keptLines.push(line);
  }

  return `${openTag}\n${keptLines.join('\n')}\n${closeTag}${hintSuffix}`;
}

function formatBoundedRemoteSummary(remoteTargets, offlineCount, budgetBytes) {
  if (!Array.isArray(remoteTargets) || remoteTargets.length === 0 || budgetBytes <= 0) {
    return '';
  }
  const prefix = `Remote Dive targets (${remoteTargets.length}): `;
  const compactCount = offlineCount > 0
    ? `Remote Dive targets: ${remoteTargets.length} online (${offlineCount} offline)`
    : `Remote Dive targets: ${remoteTargets.length} online`;

  const kept = [];
  for (let i = 0; i < remoteTargets.length; i += 1) {
    const t = remoteTargets[i];
    const dims = t.dimensions?.width && t.dimensions?.height
      ? `, ${t.dimensions.width}x${t.dimensions.height}`
      : '';
    const entry = `${t.id} (${t.label || t.id}${dims})`;
    const remaining = remoteTargets.length - (i + 1);
    const tail = remaining > 0 ? `; +${remaining} omitted` : '';
    const candidate = `${prefix}${[...kept, entry].join('; ')}${tail}`;
    if (utf8Bytes(candidate) > budgetBytes) {
      if (kept.length === 0) {
        return utf8Bytes(compactCount) <= budgetBytes ? compactCount : truncateUtf8(compactCount, budgetBytes);
      }
      const omitted = remoteTargets.length - kept.length;
      const bounded = `${prefix}${kept.join('; ')}; +${omitted} omitted`;
      return utf8Bytes(bounded) <= budgetBytes ? bounded : compactCount;
    }
    kept.push(entry);
  }

  return `${prefix}${kept.join('; ')}`;
}

/**
 * Pack the entire E5 prompt-context section strictly within `maxBytes` UTF-8 bytes.
 * Priority order:
 *   1. Selected target + takeover / emergency warning
 *   2. Awaiting-input / active operator sessions
 *   3. Online remote/phone targets (truncated cleanly with exact omitted count)
 */
export function packBoundedE5Content({
  selectedTargetId = null,
  takeoverActive = false,
  emergencyLatched = false,
  sessions = [],
  trailingHint = '',
  remoteTargets = [],
  offlineRemoteCount = 0,
  maxBytes = DEFAULT_E5_MAX_CONTEXT_BYTES,
} = {}) {
  const budget = Number.isFinite(Number(maxBytes)) && Number(maxBytes) > 0
    ? Math.round(Number(maxBytes))
    : DEFAULT_E5_MAX_CONTEXT_BYTES;

  const cleanSelectedId = typeof selectedTargetId === 'string' && selectedTargetId.trim()
    ? selectedTargetId.trim()
    : null;
  const headParts = [cleanSelectedId ? `Selected target: ${cleanSelectedId}` : 'Selected target: unverified'];
  if (emergencyLatched) {
    headParts.push('Emergency Stop is LATCHED (all automation halted until cleared)');
  } else if (takeoverActive) {
    headParts.push('Human Takeover is ACTIVE on selected target (plugin__kiki_dive__dive_act will pause until released)');
  }

  const headLine = `${headParts.join('. ')}.`;
  if (utf8Bytes(headLine) >= budget) {
    return truncateUtf8(headLine, budget);
  }

  const hasSessions = Array.isArray(sessions) && sessions.length > 0;
  const hasRemote = Array.isArray(remoteTargets) && remoteTargets.length > 0;

  let remainingBytes = budget - utf8Bytes(headLine);
  let sessionBlock = '';
  let remoteLine = '';

  // Priority 2: Sessions (awaiting_input / active) reserve up to their needed budget first,
  // while leaving room for at least a compact remote target count if remote targets exist.
  if (hasSessions) {
    const reserveForRemote = hasRemote ? Math.min(80, Math.floor(remainingBytes * 0.25)) : 0;
    const sessionBudget = Math.max(0, remainingBytes - 1 - reserveForRemote);
    sessionBlock = packBoundedSessionBlock(sessions, sessionBudget, { trailingHint });
    if (sessionBlock) {
      remainingBytes -= utf8Bytes(`\n${sessionBlock}`);
    }
  }

  // Priority 3: Online remote targets fit into remaining UTF-8 budget.
  // Exact join cost for `${headParts.join('. ')}. ${remoteLine}.` vs `${headParts.join('. ')}.` is 2 bytes (" " + ".").
  const inlineJoinCost = utf8Bytes(' .');
  if (hasRemote && remainingBytes > inlineJoinCost + 4) {
    const remoteBudget = Math.max(0, remainingBytes - inlineJoinCost);
    remoteLine = formatBoundedRemoteSummary(remoteTargets, offlineRemoteCount, remoteBudget);
  }

  let firstSentence = remoteLine
    ? `${headParts.join('. ')}. ${remoteLine}.`
    : headLine;

  if (sessionBlock) {
    let combined = `${firstSentence}\n${sessionBlock}`;
    if (utf8Bytes(combined) <= budget) return combined;
    // Never slice inside the XML <operator-sessions> block: drop remoteLine first,
    // then re-pack the session block strictly within the remaining whole-block budget.
    firstSentence = headLine;
    combined = `${firstSentence}\n${sessionBlock}`;
    if (utf8Bytes(combined) <= budget) return combined;
    const strictSessionBudget = Math.max(0, budget - utf8Bytes(firstSentence) - 1);
    const repackedSession = packBoundedSessionBlock(sessions, strictSessionBudget, { trailingHint });
    if (repackedSession) {
      const candidate = `${firstSentence}\n${repackedSession}`;
      if (utf8Bytes(candidate) <= budget) return candidate;
    }
    return utf8Bytes(firstSentence) <= budget ? firstSentence : truncateUtf8(firstSentence, budget);
  }

  if (utf8Bytes(firstSentence) <= budget) return firstSentence;
  return utf8Bytes(headLine) <= budget ? headLine : truncateUtf8(headLine, budget);
}

export function createDiveSlotHandlers(diveService, { pluginId = KIKI_DIVE_PLUGIN_ID } = {}) {
  return {
    async 'E5:prompt-context'(payload = {}, context = {}) {
      try {
        const toolContext = payload?.toolContext;
        const isCold = toolContext === 'cold';
        const [inv, opCtx] = await Promise.all([
          typeof diveService.peekTargets === 'function'
            ? diveService.peekTargets({
                context,
                maxAgeMs: 15_000,
                waitBudgetMs: isCold ? 0 : 200,
                noSpawn: isCold,
              })
            : diveService.collectAllTargets({ context, fast: true }),
          typeof diveService.peekOperatorContext === 'function'
            ? diveService.peekOperatorContext({
                context,
                maxAgeMs: 15_000,
                waitBudgetMs: isCold ? 0 : 200,
                noSpawn: isCold,
              }).catch(() => ({ sessions: [] }))
            : Promise.resolve({ sessions: [] }),
        ]);

        const maxContextBytes = payload?.maxBytes
          ?? context?.settings?.operatorContextMaxBytes
          ?? DEFAULT_E5_MAX_CONTEXT_BYTES;
        const targets = Array.isArray(inv?.targets) ? inv.targets : [];
        const remoteOnline = targets.filter((t) => t.providerId !== 'local' && t.online !== false);
        const remoteOfflineCount = targets.filter((t) => t.providerId !== 'local' && t.online === false).length;
        const active = targets.find((t) => t.id === inv.selectedTargetId);
        const sessions = Array.isArray(opCtx?.sessions) ? opCtx.sessions : [];
        const awaitingSessions = sessions.filter((s) => s?.state === 'awaiting_input' || Boolean(s?.pending_input));
        const activeOrPausedSessions = sessions.filter((s) => s?.state && s.state !== 'idle');
        const emergencyLatched = Boolean(inv?.emergencyLatched);

        if (isCold) {
          if (!active?.takeoverActive && !emergencyLatched && awaitingSessions.length === 0) {
            return { sections: [] };
          }
          const content = packBoundedE5Content({
            selectedTargetId: inv.selectedTargetId,
            takeoverActive: Boolean(active?.takeoverActive),
            emergencyLatched,
            sessions: awaitingSessions,
            trailingHint: awaitingSessions.length > 0
              ? 'Reply to awaiting sessions via plugin__kiki_dive__dive_run({session_id, message, reply_to}).'
              : '',
            remoteTargets: [],
            maxBytes: maxContextBytes,
          });
          return {
            sections: [
              {
                id: 'dive-targets-context',
                title: 'Kiki Dive targets',
                content,
              },
            ],
          };
        }

        const cleanSelectedTargetId = typeof inv?.selectedTargetId === 'string' && inv.selectedTargetId.trim()
          ? inv.selectedTargetId.trim()
          : null;

        if (!cleanSelectedTargetId && remoteOnline.length === 0 && !active?.takeoverActive && !emergencyLatched && activeOrPausedSessions.length === 0) {
          return { sections: [] };
        }

        if (toolContext !== 'active' && remoteOnline.length === 0 && !active?.takeoverActive && !emergencyLatched && activeOrPausedSessions.length === 0) {
          return { sections: [] };
        }

        const content = packBoundedE5Content({
          selectedTargetId: cleanSelectedTargetId,
          takeoverActive: Boolean(active?.takeoverActive),
          emergencyLatched,
          sessions: activeOrPausedSessions,
          trailingHint: activeOrPausedSessions.length > 0
            ? 'Use plugin__kiki_dive__dive_control({op:"discover"}) for engines/models/targets/tools.'
            : '',
          remoteTargets: remoteOnline,
          offlineRemoteCount: remoteOfflineCount,
          maxBytes: maxContextBytes,
        });

        return {
          sections: [
            {
              id: 'dive-targets-context',
              title: 'Kiki Dive targets',
              content,
            },
          ],
        };
      } catch {
        return { sections: [] };
      }
    },

    async 'E12:server-gui-slots'(payload = {}, context = {}) {
      const kind = payload?.kind ?? payload?.action ?? 'describe';

      if (kind === 'describe') {
        let liveSummary = null;
        try {
          liveSummary = typeof diveService.peekTargets === 'function'
            ? await diveService.peekTargets({ context, maxAgeMs: 15_000, waitBudgetMs: 0, noSpawn: true })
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
