/**
 * Unified Dive Preview TargetPicker.
 *
 * Manages the unified cross-device catalog grouped into:
 *   1. `local`  — Local displays & pinned windows
 *   2. `remote` — UU Remote, PVE VM, VNC, V42 Desktop
 *   3. `phone`  — Android phones (USB & Wireless, deduplicated by canonical key)
 *
 * Key invariants:
 *   - No hardcoded default `local:primary` selection before authoritative snapshot arrives.
 *   - Frozen lost row stays pinned when selected target goes missing — never silently snaps back.
 *   - Ambiguous UU connections surface real window thumbnail `candidates` for explicit `bind`.
 *   - Transient auth forms distinguish Android `pair` vs `connect` and PVE vs VNC, clear DOM
 *     secrets synchronously, zero secrets in memory after dispatch, and KEEP the modal open with
 *     the real backend error if submission fails (never silently closing or faking success).
 */

export const TARGET_GROUPS = Object.freeze([
  { id: 'local', labelEn: 'Local Desktop', labelZh: '本机桌面' },
  { id: 'remote', labelEn: 'Remote Desktop', labelZh: '远端桌面' },
  { id: 'phone', labelEn: 'Android Phones', labelZh: 'Android 手机' },
]);

export function classifyTargetGroup(record) {
  const key = String(record?.key || record?.id || '').toLowerCase();
  const kind = String(record?.kind || '').toLowerCase();
  if (kind === 'android_phone' || kind === 'phone' || key.startsWith('phone:') || key.startsWith('android:')) {
    return 'phone';
  }
  if (kind === 'local_display' || kind === 'local_window' || key.startsWith('local:') || key.startsWith('\\\\.\\display')) {
    return 'local';
  }
  return 'remote';
}

export function describeTargetProtocolBadge(record) {
  const key = String(record?.key || record?.id || '').toLowerCase();
  const kind = String(record?.kind || '').toLowerCase();
  if (key.startsWith('uu-device:') || key.startsWith('uu:') || kind.includes('uu')) return 'UU';
  if (key.startsWith('pve:') || kind.includes('pve')) return 'PVE';
  if (key.startsWith('vnc:') || kind.includes('vnc')) return 'VNC';
  if (key.startsWith('v42:') || kind.includes('v42')) return 'V42';
  if (key.startsWith('phone:') || kind.includes('phone')) return 'ADB';
  if (key.startsWith('local:window:')) return 'WIN';
  return 'LOCAL';
}

export function computeRowActions(record, { lifecycleSupported = true } = {}) {
  if (!lifecycleSupported) return [];
  const group = classifyTargetGroup(record);
  const phase = record?.connection?.phase || (record?.presence === 'online' ? 'ready' : 'detached');
  const isLocal = group === 'local';
  const actions = [];

  if (isLocal) {
    if (phase === 'lost' || phase === 'detached') {
      actions.push('reconnect');
    }
    return actions;
  }

  if (phase === 'ready' || phase === 'degraded') {
    actions.push('disconnect');
  } else if (phase === 'lost') {
    actions.push('reconnect');
  } else if (phase === 'connecting' || phase === 'verifying') {
    // Rust cua-devices LifecycleOp has no `cancel` variant; keep row read-only while connecting/verifying.
  } else if (phase === 'ambiguous') {
    actions.push('bind');
  } else {
    actions.push('connect');
  }

  if (record?.saved || record?.origin === 'saved' || record?.presence === 'paired') {
    actions.push('forget');
  }
  return actions;
}

export function createTargetPicker({
  onSelect = null,
  onLifecycle = null,
  onBindCandidate = null,
  onTransientAuthSubmit = null,
  onChange = null,
} = {}) {
  let records = [];
  let browserSources = [];
  let selectedKey = '';
  let pendingSelectKey = null;
  let selectGen = 0;
  let searchQuery = '';
  let lifecycleSupported = true;
  let frozenLostSelected = null;
  let pendingCandidates = null;
  let activeTransientForm = null; // null | { kind: 'android_wireless' | 'remote_desktop', mode?, targetKey?, errorMessage? }

  function emitChange() {
    if (typeof onChange === 'function') {
      onChange(getViewModel());
    }
  }

  function matchesSearch(rec, q) {
    if (!q) return true;
    const hay = [
      rec.key,
      rec.label,
      rec.kind,
      describeTargetProtocolBadge(rec),
      ...(Array.isArray(rec.aliases) ? rec.aliases : []),
    ]
      .filter(Boolean)
      .join(' ')
      .toLowerCase();
    return hay.includes(q);
  }

  function getViewModel() {
    const q = searchQuery.trim().toLowerCase();
    const byKey = new Map();
    for (const r of records) {
      byKey.set(r.key, r);
    }

    const effectiveList = [...records];
    if (selectedKey && !byKey.has(selectedKey)) {
      const lostRow = frozenLostSelected && frozenLostSelected.key === selectedKey
        ? frozenLostSelected
        : {
            key: selectedKey,
            aliases: [],
            kind: classifyTargetGroup({ key: selectedKey }) === 'phone' ? 'android_phone' : 'remote_desktop',
            label: selectedKey,
            presence: 'offline',
            saved: true,
            connection: { phase: 'lost', generation: 0, reason: 'target_offline_frozen' },
            control: { holder: 'free', kind: 'soft', epoch: 0 },
            geometry: null,
          };
      effectiveList.unshift(lostRow);
    }

    const groups = TARGET_GROUPS.map((g) => {
      const items = effectiveList
        .filter((r) => classifyTargetGroup(r) === g.id && matchesSearch(r, q))
        .map((r) => ({
          ...r,
          group: g.id,
          protocolBadge: describeTargetProtocolBadge(r),
          isSelected: r.key === selectedKey,
          isPending: r.key === pendingSelectKey,
          isFrozenLost: r.key === selectedKey && r.connection?.phase === 'lost',
          availableActions: computeRowActions(r, { lifecycleSupported }),
        }));
      return { ...g, items };
    });

    const filteredBrowserSources = browserSources
      .filter((src) => {
        if (!q) return true;
        const hay = [src.id, src.title, src.url, src.profile, src.host].filter(Boolean).join(' ').toLowerCase();
        return hay.includes(q);
      })
      .map((src) => ({ ...src, softwareView: true }));

    const selectedRecord = effectiveList.find((r) => r.key === selectedKey) || null;
    return {
      selectedKey,
      pendingSelectKey,
      selectedRecord,
      searchQuery,
      lifecycleSupported,
      totalCount: effectiveList.length,
      groups,
      browserSources: filteredBrowserSources,
      pendingCandidates,
      activeTransientForm,
    };
  }

  return {
    getViewModel,

    setLifecycleSupported(supported) {
      lifecycleSupported = Boolean(supported);
      emitChange();
    },

    setBrowserSources(list) {
      browserSources = Array.isArray(list) ? list.filter((item) => item && typeof item === 'object') : [];
      emitChange();
    },

    updateTargetControl(targetKey, controlPatch) {
      if (!targetKey || !controlPatch) return false;
      let updated = false;
      for (const r of records) {
        if (r.key === targetKey) {
          r.control = { ...(r.control || {}), ...controlPatch };
          updated = true;
        }
      }
      if (frozenLostSelected && frozenLostSelected.key === targetKey) {
        frozenLostSelected.control = { ...(frozenLostSelected.control || {}), ...controlPatch };
        updated = true;
      }
      if (updated) emitChange();
      return updated;
    },

    applySnapshot(snapshot) {
      const nextRecords = Array.isArray(snapshot?.records) ? snapshot.records : [];
      const prevSelected = records.find((r) => r.key === selectedKey) || frozenLostSelected;
      records = nextRecords;

      if (snapshot?.selected && typeof snapshot.selected === 'string') {
        selectedKey = snapshot.selected;
      } else if (!selectedKey && records.length > 0) {
        selectedKey = records[0].key;
      }

      const found = records.find((r) => r.key === selectedKey);
      if (found) {
        frozenLostSelected = found.connection?.phase === 'lost' ? found : null;
      } else if (selectedKey && !selectedKey.startsWith('local:')) {
        frozenLostSelected = {
          ...(prevSelected || { key: selectedKey, label: selectedKey, aliases: [], kind: 'remote_desktop', saved: true }),
          key: selectedKey,
          presence: 'offline',
          connection: {
            ...(prevSelected?.connection || { generation: 0 }),
            phase: 'lost',
            reason: 'target_disconnected',
          },
        };
      }
      emitChange();
      return getViewModel();
    },

    setSearchQuery(query) {
      searchQuery = String(query ?? '');
      emitChange();
    },

    async selectTarget(key) {
      if (!key || typeof key !== 'string') return { ok: false, error: 'invalid_target_key' };
      const gen = ++selectGen;
      if (typeof onSelect !== 'function') {
        selectedKey = key;
        pendingSelectKey = null;
        const found = records.find((r) => r.key === key);
        if (found && found.connection?.phase !== 'lost') {
          frozenLostSelected = null;
        }
        emitChange();
        return { ok: true, targetKey: selectedKey };
      }
      pendingSelectKey = key;
      emitChange();
      let res;
      try {
        res = await onSelect(key, { gen, isCurrent: () => gen === selectGen });
      } catch (err) {
        if (gen !== selectGen) {
          return { ok: false, stale: true, targetKey: key };
        }
        pendingSelectKey = null;
        emitChange();
        return {
          ok: false,
          targetKey: key,
          error: err?.code || 'select_failed',
          message: err?.message || String(err),
        };
      }
      if (gen !== selectGen) {
        // Stale completion from an older selection: never overwrite the newer selection/pending state.
        return { ok: false, stale: true, targetKey: key };
      }
      pendingSelectKey = null;
      if (res && res.ok === false) {
        // Backend rejected selection: preserve the previously effective selectedKey.
        emitChange();
        return res;
      }
      const confirmedKey = (typeof res?.selectedTargetId === 'string' && res.selectedTargetId)
        || (typeof res?.targetId === 'string' && res.targetId)
        || key;
      selectedKey = confirmedKey;
      const found = records.find((r) => r.key === confirmedKey);
      if (found && found.connection?.phase !== 'lost') {
        frozenLostSelected = null;
      }
      emitChange();
      return res || { ok: true, targetKey: selectedKey };
    },

    async triggerRowAction(key, op, extra = {}) {
      if (!key || !op) return { ok: false, error: 'missing_args' };
      if (op === 'bind' && pendingCandidates && pendingCandidates.targetKey === key) {
        emitChange();
        return { ok: true, awaitingBindSelection: true };
      }
      if (typeof onLifecycle !== 'function') {
        return { ok: false, error: 'lifecycle_handler_missing' };
      }
      const res = await onLifecycle({ target: key, op, ...extra });
      if (res?.status === 'candidate' || (Array.isArray(res?.candidates) && res.candidates.length > 0)) {
        const rec = records.find((r) => r.key === key);
        pendingCandidates = {
          targetKey: key,
          targetLabel: rec?.label || key,
          candidates: res.candidates || [],
        };
        emitChange();
      }
      return res;
    },

    openCandidateBindModal({ targetKey, targetLabel, candidates }) {
      pendingCandidates = {
        targetKey,
        targetLabel: targetLabel || targetKey,
        candidates: Array.isArray(candidates) ? candidates : [],
      };
      emitChange();
    },

    closeCandidateBindModal() {
      pendingCandidates = null;
      emitChange();
    },

    async confirmCandidateBind(sessionId) {
      if (!pendingCandidates || !sessionId) return { ok: false, error: 'missing_candidate' };
      const targetKey = pendingCandidates.targetKey;
      const chosen = pendingCandidates.candidates.find((c) => c.sessionId === sessionId);
      if (!chosen) return { ok: false, error: 'unknown_candidate_session' };
      const res = typeof onBindCandidate === 'function'
        ? await onBindCandidate({ targetKey, sessionId, candidate: chosen })
        : await onLifecycle?.({ target: targetKey, op: 'bind', sessionId });
      if (res && res.ok === false) {
        return res;
      }
      pendingCandidates = null;
      emitChange();
      return res || { ok: true, targetKey, sessionId };
    },

    openTransientForm(kind, targetKey = null, { mode = null } = {}) {
      activeTransientForm = {
        kind,
        ...(mode ? { mode } : {}),
        ...(targetKey ? { targetKey } : {}),
        errorMessage: null,
      };
      emitChange();
    },

    setTransientFormMode(mode) {
      if (!activeTransientForm) return;
      activeTransientForm = { ...activeTransientForm, mode, errorMessage: null };
      emitChange();
    },

    closeTransientForm() {
      activeTransientForm = null;
      emitChange();
    },

    /**
     * Submit an Android wireless (`pair` | `connect`) or PVE/VNC transient credential form.
     *
     * Security & honesty invariants:
     *   - Clears DOM secret inputs synchronously BEFORE async I/O.
     *   - Zeroes all secret properties on the transient payload in `finally`.
     *   - NEVER writes to localStorage, sessionStorage, URL, or disk.
     *   - If the backend rejects (`res.ok === false` or throws), KEEPS the modal open with
     *     the real error message instead of silently closing or faking success!
     */
    async submitTransientForm({ kind, mode = null, fields = {}, secretInputEls = [] }) {
      const payload = { kind, ...(mode ? { mode } : {}), ...fields };
      for (const el of secretInputEls) {
        if (el && typeof el === 'object' && 'value' in el) {
          el.value = '';
        }
      }
      try {
        if (typeof onTransientAuthSubmit !== 'function') {
          if (activeTransientForm) {
            activeTransientForm = { ...activeTransientForm, errorMessage: 'Transient auth handler is not mounted.' };
            emitChange();
          }
          return { ok: false, code: 'handler_not_mounted', message: 'Transient auth handler is not mounted.' };
        }
        const res = await onTransientAuthSubmit(payload);
        if (res && res.ok === false) {
          const errMsg = res.message || res.error || res.code || 'Connection failed';
          if (activeTransientForm) {
            activeTransientForm = { ...activeTransientForm, errorMessage: errMsg };
            emitChange();
          }
          return res;
        }
        activeTransientForm = null;
        emitChange();
        return res || { ok: true };
      } catch (err) {
        const errMsg = err?.message || String(err);
        if (activeTransientForm) {
          activeTransientForm = { ...activeTransientForm, errorMessage: errMsg };
          emitChange();
        }
        return { ok: false, code: err?.code || 'submit_failed', message: errMsg };
      } finally {
        for (const secretKey of ['password', 'vncPassword', 'pairingCode', 'ticket', 'secret']) {
          if (secretKey in payload) {
            payload[secretKey] = '';
            delete payload[secretKey];
          }
        }
      }
    },
  };
}
