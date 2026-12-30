/**
 * Unified Dive Preview ControlBadge & Contextual Capability Bar.
 *
 * Separates control ownership cleanly:
 *   - `holder`: `free` | `agent` | `human`
 *   - `kind`: `soft` | `manual_lock` | `agent_pause`
 *   - `emergencyLatched`: strictly independent boolean (confirmed by backend only)
 *   - `emergencyStopSupported`: hides/disables E-Stop when runtime does not support it
 *
 * Lost-state invariants:
 *   - Physically disables all contextual write controls (phone nav, text input, UU window actions)
 *   - Collapses duplicate reconnect buttons so ONLY the single primary lost-banner CTA appears
 */

import { classifyTargetGroup, describeTargetProtocolBadge } from './target-picker.mjs';

export function computeControlBadgeState({
  control = null,
  emergencyLatched = false,
  emergencyUnconfirmed = false,
  cleanupPending = false,
  emergencyStopSupported = false,
  sessionPhase = 'idle',
  locale = 'en',
} = {}) {
  const isZh = String(locale || '').toLowerCase().startsWith('zh');
  const holder = control?.holder || 'free';
  const kind = control?.kind || 'soft';
  const epoch = Number(control?.epoch || 0);

  if (emergencyUnconfirmed) {
    return {
      tone: 'danger',
      holder,
      kind,
      epoch,
      emergencyLatched: Boolean(emergencyLatched),
      emergencyUnconfirmed: true,
      cleanupPending: Boolean(cleanupPending),
      emergencyStopSupported,
      badgeLabel: isZh ? '急停未确认' : 'E-Stop Unconfirmed',
      takeoverButtonLabel: isZh ? '重试急停' : 'Retry E-Stop',
      takeoverAction: 'retry_estop',
      showTakeoverButton: false,
      canTakeover: false,
      estopButtonLabel: isZh ? '重试急停' : 'Retry E-Stop',
      estopActive: true,
      showEstopButton: emergencyStopSupported,
    };
  }

  if (emergencyLatched) {
    return {
      tone: 'danger',
      holder,
      kind,
      epoch,
      emergencyLatched: true,
      emergencyUnconfirmed: false,
      cleanupPending: Boolean(cleanupPending),
      emergencyStopSupported,
      badgeLabel: isZh ? '急停已锁' : 'E-Stop Latched',
      takeoverButtonLabel: isZh ? '解除急停' : 'Clear E-Stop',
      takeoverAction: 'clear_estop',
      showTakeoverButton: emergencyStopSupported,
      canTakeover: false,
      estopButtonLabel: isZh ? '解除急停' : 'Clear E-Stop',
      estopActive: true,
      showEstopButton: emergencyStopSupported,
    };
  }

  if (cleanupPending && holder === 'free' && kind === 'soft' && sessionPhase === 'streaming') {
    // Keep explicit holder label when caller passes cleanupPending in banner, while exposing
    // dedicated `cleanupPending` & `cleanupLabel` fields for distinct 4-state UI display.
  }

  if (sessionPhase === 'lost') {
    return {
      tone: 'danger',
      holder,
      kind,
      epoch,
      emergencyLatched: false,
      emergencyStopSupported,
      badgeLabel: isZh ? '已失联' : 'Lost',
      takeoverButtonLabel: isZh ? '重连' : 'Reconnect',
      takeoverAction: 'reconnect',
      // Hide duplicate topbar Reconnect button while lost — the lost banner owns the single primary CTA
      showTakeoverButton: false,
      canTakeover: false,
      estopButtonLabel: isZh ? '急停' : 'E-Stop',
      estopActive: false,
      showEstopButton: emergencyStopSupported,
    };
  }

  if (holder === 'human' && kind === 'manual_lock') {
    return {
      tone: cleanupPending ? 'danger' : 'warn',
      holder,
      kind,
      epoch,
      emergencyLatched: false,
      emergencyUnconfirmed: false,
      cleanupPending: Boolean(cleanupPending),
      cleanupLabel: cleanupPending ? (isZh ? '清理待确认' : 'Cleanup Pending') : null,
      emergencyStopSupported,
      badgeLabel: isZh ? '人工锁定' : 'Human Lock',
      takeoverButtonLabel: isZh ? '交还控制' : 'Release Control',
      takeoverAction: 'release_takeover',
      showTakeoverButton: true,
      canTakeover: true,
      estopButtonLabel: isZh ? '急停' : 'E-Stop',
      estopActive: false,
      showEstopButton: emergencyStopSupported,
    };
  }

  if (holder === 'human' && kind === 'soft') {
    return {
      tone: 'warn',
      holder,
      kind,
      epoch,
      emergencyLatched: false,
      emergencyUnconfirmed: false,
      cleanupPending: false,
      emergencyStopSupported,
      badgeLabel: isZh ? '短暂让路' : 'Brief Yield',
      takeoverButtonLabel: isZh ? '锁定人工' : 'Lock Manual',
      takeoverAction: 'engage_manual_lock',
      showTakeoverButton: true,
      canTakeover: true,
      estopButtonLabel: isZh ? '急停' : 'E-Stop',
      estopActive: false,
      showEstopButton: emergencyStopSupported,
    };
  }

  if (kind === 'agent_pause') {
    return {
      tone: 'warn',
      holder,
      kind,
      epoch,
      emergencyLatched: false,
      emergencyStopSupported,
      badgeLabel: isZh ? '代理暂停' : 'Agent Paused',
      takeoverButtonLabel: isZh ? '人工接管' : 'Takeover',
      takeoverAction: 'engage_manual_lock',
      showTakeoverButton: true,
      canTakeover: true,
      estopButtonLabel: isZh ? '急停' : 'E-Stop',
      estopActive: false,
      showEstopButton: emergencyStopSupported,
    };
  }

  if (holder === 'agent') {
    return {
      tone: 'accent',
      holder,
      kind,
      epoch,
      emergencyLatched: false,
      emergencyStopSupported,
      badgeLabel: isZh ? '代理控制中' : 'Agent Active',
      takeoverButtonLabel: isZh ? '人工接管' : 'Takeover',
      takeoverAction: 'engage_manual_lock',
      showTakeoverButton: true,
      canTakeover: true,
      estopButtonLabel: isZh ? '急停' : 'E-Stop',
      estopActive: false,
      showEstopButton: emergencyStopSupported,
    };
  }

  return {
    tone: cleanupPending ? 'danger' : 'neutral',
    holder: 'free',
    kind: 'soft',
    epoch,
    emergencyLatched: false,
    emergencyUnconfirmed: false,
    cleanupPending: Boolean(cleanupPending),
    cleanupLabel: cleanupPending ? (isZh ? '清理待确认' : 'Cleanup Pending') : null,
    emergencyStopSupported,
    badgeLabel: isZh ? '空闲' : 'Free',
    takeoverButtonLabel: isZh ? '人工接管' : 'Takeover',
    takeoverAction: 'engage_manual_lock',
    showTakeoverButton: true,
    canTakeover: true,
    estopButtonLabel: isZh ? '急停' : 'E-Stop',
    estopActive: false,
    showEstopButton: emergencyStopSupported,
  };
}

/**
 * Compute target-capability-specific contextual controls.
 * Disables all write controls when the session is lost/closed or emergency-latched,
 * and omits duplicate reconnect controls when the lost banner already provides the CTA.
 */
export function computeContextualCapabilities(targetRecord, {
  locale = 'en',
  sessionPhase = 'idle',
  emergencyLatched = false,
  lifecycleSupported = true,
  windowRescueSupported = true,
} = {}) {
  const isZh = String(locale || '').toLowerCase().startsWith('zh');
  if (!targetRecord) {
    return { visible: false, mode: 'none', actions: [], hasTextInput: false, writesDisabled: true };
  }

  const isLost = sessionPhase === 'lost' || sessionPhase === 'closed' || targetRecord.connection?.phase === 'lost';
  const writesDisabled = isLost || Boolean(emergencyLatched);
  const group = classifyTargetGroup(targetRecord);
  const proto = describeTargetProtocolBadge(targetRecord);
  const usableCaps = new Set(Array.isArray(targetRecord.caps?.usable) ? targetRecord.caps.usable : []);
  const supportedCaps = new Set([
    ...usableCaps,
    ...(Array.isArray(targetRecord.caps?.supported) ? targetRecord.caps.supported : []),
    ...(Array.isArray(targetRecord.capabilities) ? targetRecord.capabilities : []),
  ]);

  if (group === 'phone') {
    return {
      visible: true,
      mode: 'phone',
      writesDisabled,
      hasTextInput: true,
      textPlaceholder: isZh ? '输入中文/文本发送到手机...' : 'Type text to phone (IME / clipboard)...',
      actions: [
        { id: 'phone_back', label: isZh ? '返回' : 'Back', disabled: writesDisabled, action: { kind: 'key', key: 'Back' } },
        { id: 'phone_home', label: isZh ? '主页' : 'Home', disabled: writesDisabled, action: { kind: 'key', key: 'Home' } },
        { id: 'phone_recents', label: isZh ? '多任务' : 'Recents', disabled: writesDisabled, action: { kind: 'key', key: 'AppSwitch' } },
        { id: 'phone_power', label: isZh ? '电源' : 'Power', disabled: writesDisabled, action: { kind: 'wake' } },
      ],
    };
  }

  if (proto === 'UU' || supportedCaps.has('window_rescue')) {
    const actions = [];
    const hasWindowHandle = Boolean(
      targetRecord.connection?.live_ref
      || targetRecord.hwnd
      || targetRecord.windowId
    );
    if (windowRescueSupported || supportedCaps.has('window_rescue')) {
      actions.push({ id: 'uu_rescue', label: isZh ? '一键救窗' : 'Rescue Window', disabled: writesDisabled, action: { kind: 'windows_rescue' } });
    }
    if (hasWindowHandle) {
      actions.push({ id: 'uu_focus', label: isZh ? '聚焦窗口' : 'Focus Window', disabled: writesDisabled, action: { kind: 'windows_focus' } });
    }
    return {
      visible: actions.length > 0,
      mode: 'uu',
      writesDisabled,
      hasTextInput: false,
      actions,
    };
  }

  if (proto === 'PVE' || proto === 'VNC') {
    const needsAuth = targetRecord.connection?.phase === 'needs_auth';
    const actions = [];
    // Never duplicate the lost-banner Reconnect button while lost!
    if (!isLost && lifecycleSupported) {
      actions.push({ id: 'rfb_reconnect', label: isZh ? '重连会话' : 'Reconnect', disabled: false, action: { kind: 'lifecycle_reconnect' } });
    }
    if (lifecycleSupported) {
      actions.push({
        id: 'rfb_auth',
        label: needsAuth ? (isZh ? '输入瞬时密码' : 'Enter Password') : (isZh ? '重设瞬时密码' : 'Auth'),
        disabled: false,
        action: { kind: 'open_vnc_auth' },
        emphasized: needsAuth,
      });
    }
    return {
      visible: actions.length > 0,
      mode: proto.toLowerCase(),
      writesDisabled,
      hasTextInput: false,
      actions,
    };
  }

  return { visible: false, mode: 'local', actions: [], hasTextInput: false, writesDisabled };
}

export function createControlBadgeController({
  onTakeoverToggle = null,
  onEmergencyToggle = null,
  onContextAction = null,
  onSendText = null,
} = {}) {
  let state = {
    targetRecord: null,
    control: { holder: 'free', kind: 'soft', epoch: 0 },
    emergencyLatched: false,
    emergencyUnconfirmed: false,
    cleanupPending: false,
    emergencyStopSupported: false,
    lifecycleSupported: true,
    windowRescueSupported: true,
    sessionPhase: 'idle',
    locale: 'en',
  };

  return {
    update(patch) {
      state = { ...state, ...patch };
      return this.getViewModel();
    },

    getViewModel() {
      const badge = computeControlBadgeState({
        control: state.control,
        emergencyLatched: state.emergencyLatched,
        emergencyUnconfirmed: state.emergencyUnconfirmed,
        cleanupPending: state.cleanupPending,
        emergencyStopSupported: state.emergencyStopSupported,
        sessionPhase: state.sessionPhase,
        locale: state.locale,
      });
      const contextual = computeContextualCapabilities(state.targetRecord, {
        locale: state.locale,
        sessionPhase: state.sessionPhase,
        emergencyLatched: state.emergencyLatched,
        lifecycleSupported: state.lifecycleSupported,
        windowRescueSupported: state.windowRescueSupported,
      });
      return { badge, contextual };
    },

    async triggerPrimaryControl() {
      const { badge } = this.getViewModel();
      if (badge.takeoverAction === 'clear_estop') {
        if (!state.emergencyStopSupported) return { ok: false, reason: 'emergency_stop_unsupported' };
        return onEmergencyToggle?.(false);
      }
      if (badge.takeoverAction === 'retry_estop') {
        if (!state.emergencyStopSupported) return { ok: false, reason: 'emergency_stop_unsupported' };
        return onEmergencyToggle?.(true);
      }
      if (badge.takeoverAction === 'retry_cleanup') {
        return onTakeoverToggle?.(false, { retryCleanup: true });
      }
      if (badge.takeoverAction === 'reconnect') {
        return onContextAction?.({ kind: 'lifecycle_reconnect' });
      }
      if (badge.takeoverAction === 'release_takeover') {
        return onTakeoverToggle?.(false);
      }
      return onTakeoverToggle?.(true);
    },

    async triggerEmergencyStop() {
      if (!state.emergencyStopSupported) {
        return { ok: false, reason: 'emergency_stop_unsupported' };
      }
      return onEmergencyToggle?.(!state.emergencyLatched);
    },

    async triggerContextAction(action) {
      const isLost = state.sessionPhase === 'lost' || state.sessionPhase === 'closed' || state.targetRecord?.connection?.phase === 'lost';
      const allowedWhileLost = action?.kind === 'lifecycle_reconnect' || action?.kind === 'open_vnc_auth';
      if ((isLost && !allowedWhileLost) || (state.emergencyLatched && !allowedWhileLost)) {
        return { ok: false, reason: isLost ? 'target_lost_frozen' : 'emergency_latched' };
      }
      return onContextAction?.(action);
    },

    async submitTextInput(text) {
      const isLost = state.sessionPhase === 'lost' || state.sessionPhase === 'closed' || state.targetRecord?.connection?.phase === 'lost';
      if (isLost || state.emergencyLatched) {
        return { ok: false, reason: isLost ? 'target_lost_frozen' : 'emergency_latched' };
      }
      const clean = String(text ?? '');
      if (!clean) return { ok: false, reason: 'empty_text' };
      return onSendText?.(clean);
    },
  };
}
