export const COORDINATE_MODES = ['normalized_1000', 'normalized_01', 'target_pixels', 'image_pixels'];
export const OPERATION_MODES = ['preferred', 'background_strict', 'foreground', 'isolated'];
export const DRIVER_BACKENDS = ['auto', 'rust-bridge', 'legacy'];
export const REASONING_EFFORTS = ['off', 'none', 'xlow', 'low', 'medium', 'high', 'xhigh', '2xhigh', '3xhigh', 'max'];
export const DEFAULT_AUTO_YIELD_THRESHOLD_PX = 48;

export const DIVE_SETTINGS_SCHEMA = {
  schemaVersion: 1,
  schema: {
    type: 'object',
    properties: {
      driverBackend: {
        type: 'string',
        title: 'Local driver backend',
        description: 'Local desktop driver binding: auto (prefers installed cua-kiki-bridge with built-in platform fallback), rust-bridge (require cua-kiki-bridge), or legacy.',
        enum: DRIVER_BACKENDS,
        default: 'auto',
        localizations: {
          'zh-CN': {
            title: '本机驱动后端',
            description: '本机桌面驱动策略：auto（优先探测已安装的 cua-kiki-bridge，未安装时平滑回退内置平台驱动）、rust-bridge（强制直连 Rust 底座）或 legacy。',
          },
        },
      },
      bridgeBinaryPath: {
        type: 'string',
        title: 'cua-kiki-bridge binary path',
        description: 'Optional explicit path to the cua-kiki-bridge executable (advanced; auto-detected from PATH, ~/.kikidive/bin, or ~/.cargo/bin when empty).',
        default: '',
        advanced: true,
        localizations: {
          'zh-CN': {
            title: 'cua-kiki-bridge 可执行文件路径',
            description: '可选的 cua-kiki-bridge 二进制路径（留空时自动探测 PATH、~/.kikidive/bin 与 ~/.cargo/bin）。',
          },
        },
      },
      cliBinaryPath: {
        type: 'string',
        title: 'kikidive / rust-cua CLI binary path',
        description: 'Optional explicit path to the kikidive or rust-cua executable used by dive_run (advanced; auto-detected from PATH or ~/.kikidive/bin when empty).',
        default: '',
        advanced: true,
        localizations: {
          'zh-CN': {
            title: 'kikidive / rust-cua CLI 路径',
            description: '可选的 kikidive 或 rust-cua 二进制路径，供 dive_run 长链路视觉任务调用（留空时自动探测 PATH 与 ~/.kikidive/bin）。',
          },
        },
      },
      defaultMaxWidth: {
        type: 'number',
        title: 'Default maximum capture width',
        description: 'Default screenshot width limit in pixels (clamped to integer 640..3840).',
        default: 1280,
        localizations: {
          'zh-CN': {
            title: '默认最大截图宽度',
            description: '默认截图缩放上限像素宽度（整数范围 640..3840）。',
          },
        },
      },
      operationMode: {
        type: 'string',
        title: 'Operation mode',
        description: 'User-first coexistence mode: preferred, background_strict, foreground, or isolated.',
        enum: OPERATION_MODES,
        default: 'preferred',
        localizations: {
          'zh-CN': {
            title: '操作方式',
            description: '人机共存操作方式：优先不打扰、仅后台不打扰、前台共用或独立席位。',
          },
        },
      },
      autoYield: {
        type: 'boolean',
        title: 'Auto-yield on physical mouse movement',
        description: 'When enabled, moving the physical mouse beyond takeoverThresholdPx automatically engages Human Takeover. Disabled by default.',
        default: false,
        localizations: {
          'zh-CN': {
            title: '物理鼠标移动自动让行',
            description: '开启后，物理鼠标移动超过阈值（takeoverThresholdPx）时自动进入人工接管；默认关闭，关闭时普通鼠标移动绝不暂停或撤权。',
          },
        },
      },
      takeoverThresholdPx: {
        type: 'number',
        title: 'Human takeover mouse threshold (px)',
        description: 'Physical mouse displacement in pixels that engages auto-yield when autoYield is true (falls back to 48 when autoYield is true without a positive value; inactive when autoYield is false).',
        default: 0,
        localizations: {
          'zh-CN': {
            title: '人工接管鼠标位移阈值 (px)',
            description: '仅在自动让行开启时生效的物理鼠标位移阈值；开启但未提供正数时回退 48 px，关闭自动让行时恒为 0 不触发。',
          },
        },
      },
    },
  },
};

function parseOptionalBoolean(value) {
  if (value === true || value === 'true') return true;
  if (value === false || value === 'false') return false;
  return undefined;
}

export function normalizeDiveSettings(raw = {}) {
  const src = raw && typeof raw === 'object' ? raw : {};
  const rawMaxW = Number(src.defaultMaxWidth);
  const defaultMaxWidth = Number.isFinite(rawMaxW)
    ? Math.min(3840, Math.max(640, Math.round(rawMaxW)))
    : 1280;

  const rawThreshold = Number(src.takeoverThresholdPx);
  const configuredThreshold = Number.isFinite(rawThreshold)
    ? Math.min(2000, Math.max(0, Math.round(rawThreshold)))
    : 0;
  const explicitAutoYield = parseOptionalBoolean(src.autoYield);
  let autoYield = false;
  if (explicitAutoYield === true) {
    autoYield = true;
  } else if (explicitAutoYield === false) {
    autoYield = false;
  } else if (configuredThreshold > 0 && configuredThreshold !== DEFAULT_AUTO_YIELD_THRESHOLD_PX) {
    autoYield = true;
  }
  const effectiveTakeoverThresholdPx = autoYield
    ? (configuredThreshold > 0 ? configuredThreshold : DEFAULT_AUTO_YIELD_THRESHOLD_PX)
    : 0;
  const takeoverThresholdPx = effectiveTakeoverThresholdPx;

  const operationMode = typeof src.operationMode === 'string' && OPERATION_MODES.includes(src.operationMode)
    ? src.operationMode
    : 'preferred';
  const rawBackend = typeof src.driverBackend === 'string'
    ? src.driverBackend
    : (typeof src.localDriverBackend === 'string' ? src.localDriverBackend : '');
  const driverBackend = DRIVER_BACKENDS.includes(rawBackend) ? rawBackend : 'auto';
  const bridgeBinaryPath = typeof src.bridgeBinaryPath === 'string' && src.bridgeBinaryPath.trim()
    ? src.bridgeBinaryPath.trim()
    : '';
  const cliBinaryPath = typeof src.cliBinaryPath === 'string' && src.cliBinaryPath.trim()
    ? src.cliBinaryPath.trim()
    : '';

  return {
    driverBackend,
    bridgeBinaryPath,
    cliBinaryPath,
    defaultMaxWidth,
    operationMode,
    autoYield,
    takeoverThresholdPx,
    effectiveTakeoverThresholdPx,
  };
}

const coordinateModeProperty = {
  type: 'string',
  enum: COORDINATE_MODES,
  default: 'normalized_1000',
  description: 'Coordinate space: normalized_1000 (0..1000, default), normalized_01 (0..1), target_pixels, or image_pixels.',
};

const actionItemSchema = {
  type: 'object',
  properties: {
    kind: {
      type: 'string',
      enum: [
        'click',
        'move',
        'mouse_down',
        'mouse_up',
        'drag',
        'scroll',
        'type',
        'key',
        'hold_key',
        'wait',
        'clipboard_get',
        'clipboard_set',
      ],
      description: 'Deterministic micro-action kind. Double-click uses kind="click" with count=2; right-click uses kind="click" with button="right" (no separate double_click/right_click kinds).',
    },
    x: { type: 'number', description: 'Horizontal coordinate for click, move, mouse_down, mouse_up, or scroll.' },
    y: { type: 'number', description: 'Vertical coordinate for click, move, mouse_down, mouse_up, or scroll.' },
    startX: { type: 'number', description: 'Drag start horizontal coordinate.' },
    startY: { type: 'number', description: 'Drag start vertical coordinate.' },
    endX: { type: 'number', description: 'Drag end horizontal coordinate.' },
    endY: { type: 'number', description: 'Drag end vertical coordinate.' },
    button: {
      type: 'string',
      enum: ['left', 'right', 'middle'],
      description: 'Mouse button (defaults to left).',
    },
    count: {
      type: 'integer',
      minimum: 1,
      maximum: 3,
      description: 'Click count: 1 (single), 2 (double), or 3 (triple).',
    },
    modifiers: {
      type: 'array',
      items: { type: 'string' },
      description: 'Optional modifier keys held during click (e.g. ["ctrl", "shift"]).',
    },
    deltaX: { type: 'number', description: 'Horizontal scroll notches (positive scrolls right, negative scrolls left; 1 notch = 120 Win32 wheel units).' },
    deltaY: { type: 'number', description: 'Vertical scroll notches (positive scrolls down, negative scrolls up; 1 notch = 120 Win32 wheel units).' },
    text: { type: 'string', description: 'Text payload for type or clipboard_set.' },
    submit: { type: 'boolean', description: 'Press Enter after typing text.' },
    mode: {
      type: 'string',
      enum: ['auto', 'unicode', 'clipboard'],
      description: 'Text injection mode for type: auto uses direct Unicode key injection on Rust bridge (or Unicode for short ASCII and Win+V-excluded clipboard paste for multiline/CJK on built-in Win32 fallback); unicode forces direct Unicode events; clipboard forces Win+V-excluded paste.',
    },
    key: { type: 'string', description: 'Key or chord string such as "Enter", "Ctrl+C", "Ctrl+Shift+Esc", or key to hold for hold_key.' },
    keys: {
      type: 'array',
      items: { type: 'string' },
      description: 'Key sequence or chord tokens (e.g. ["Ctrl", "Shift", "P"]).',
    },
    durationMs: {
      type: 'integer',
      minimum: 0,
      maximum: 10000,
      description: 'Duration in milliseconds for wait, hold_key, or drag.',
    },
    label: {
      type: 'string',
      description: 'Optional human-readable element label recorded with the action.',
    },
  },
  required: ['kind'],
  additionalProperties: false,
};

export const definitions = [
  {
    schemaVersion: 1,
    name: 'dive_targets',
    description: 'List, select, or toggle Human Takeover protection across local desktop displays (local:primary, local:monitor-0/local:monitor-N aliases, or native Windows \\\\.\\DISPLAYn IDs), pinned local windows (local:window:<hwnd>), and active remote display/input target providers discovered via kiki.cua.provider.v1 (uu:*, pve:*, v42:*). Selected targetId persists across calls and never silently falls back to local:primary when a selected remote target goes offline.',
    parameters: {
      type: 'object',
      properties: {
        action: {
          type: 'string',
          enum: ['list', 'select', 'takeover'],
          default: 'list',
          description: 'list returns all local and remote targets; select persists targetId; takeover sets or releases Human Takeover lock.',
        },
        targetId: {
          type: 'string',
          description: 'Target identifier such as local:primary, local:monitor-0 (or \\\\.\\DISPLAY1), local:window:0x1042A, or a remote provider target id (e.g. uu:*, pve:*, v42:*).',
        },
        takeoverActive: {
          type: 'boolean',
          description: 'For action="takeover": true locks the target (recorded as acquiredBy="agent" when set via this tool); false releases an agent-acquired lock. Locks engaged by the user from Dive Preview (acquiredBy="human") must be released from Dive Preview.',
        },
        reason: {
          type: 'string',
          description: 'Optional short note recorded when toggling Human Takeover.',
        },
      },
      required: [],
      additionalProperties: false,
    },
    accesses: [{ kind: 'all' }],
    concurrencySafe: true,
    disclosure: 'inline',
  },
  {
    schemaVersion: 1,
    name: 'dive_observe',
    description: 'Capture a crisp high-DPI PNG screenshot, cursor position, foreground window metadata, and optional bounded accessibility controls from the selected local or remote target. Prefers the native Rust cua-kiki-bridge driver (with auto fallback when not yet downloaded) and supports full-resolution native zoom cropping plus 0..1000 grid or Set-of-Mark overlays.',
    parameters: {
      type: 'object',
      properties: {
        targetId: {
          type: 'string',
          description: 'Optional target identifier; defaults to the currently selected target (or local:primary).',
        },
        maxWidth: {
          type: 'integer',
          minimum: 240,
          maximum: 3840,
          default: 1280,
          description: 'Maximum output image width in pixels after optional zoom crop.',
        },
        maxHeight: {
          type: 'integer',
          minimum: 240,
          maximum: 3840,
          default: 900,
          description: 'Maximum output image height in pixels after optional zoom crop.',
        },
        zoom: {
          type: 'object',
          description: 'High-resolution region cropped from the native full-resolution buffer before downscaling, expressed in coordinateMode.',
          properties: {
            x: { type: 'number' },
            y: { type: 'number' },
            width: { type: 'number' },
            height: { type: 'number' },
          },
          required: ['x', 'y', 'width', 'height'],
          additionalProperties: false,
        },
        coordinateMode: coordinateModeProperty,
        overlay: {
          type: 'string',
          enum: ['none', 'grid', 'som'],
          default: 'none',
          description: 'Visual overlay drawn on the returned PNG: none, grid (0..1000 ruler ticks every 100 units), or som ([1], [2] badges on interactive UIA controls).',
        },
        includeAccessibility: {
          type: 'boolean',
          default: false,
          description: 'Include bounded interactive accessibility controls.',
        },
        format: {
          type: 'string',
          enum: ['png', 'jpeg'],
          description: 'Optional output image encoding format override.',
        },
        quality: {
          type: 'integer',
          minimum: 1,
          maximum: 100,
          description: 'Optional JPEG quality override (1..100).',
        },
        maxAccessibilityNodes: {
          type: 'integer',
          minimum: 1,
          maximum: 256,
          description: 'Optional maximum accessibility tree nodes returned when includeAccessibility is true.',
        },
        maxAccessibilityDepth: {
          type: 'integer',
          minimum: 1,
          maximum: 32,
          description: 'Optional maximum accessibility tree depth traversed when includeAccessibility is true.',
        },
      },
      required: [],
      additionalProperties: false,
    },
    accesses: [{ kind: 'all' }],
    concurrencySafe: true,
    disclosure: 'inline',
  },
  {
    schemaVersion: 1,
    name: 'dive_act',
    description: 'Execute 1..16 deterministic mouse, keyboard, wait, or clipboard micro-actions on the selected local or remote target. Respects manual Human Takeover protection (autoYield defaults to false so normal pointer movement never interrupts) and captures a settled post-action screenshot by default.',
    parameters: {
      type: 'object',
      properties: {
        targetId: {
          type: 'string',
          description: 'Optional target identifier; defaults to the currently selected target.',
        },
        coordinateMode: coordinateModeProperty,
        zoomRelative: {
          type: 'boolean',
          default: false,
          description: 'When true, map action coordinates inside the cropBounds of the most recent zoomed dive_observe on this target using crop-relative [0..1000] coordinates (for coordinateMode="normalized_1000"), [0..1] (for "normalized_01"), or crop-relative pixels.',
        },
        screenshotId: {
          anyOf: [{ type: 'string' }, { type: 'integer' }],
          description: 'Optional geometry guard matching the latest dive_observe observationId / screenshotId on this target; returns code="stale_observation" if stale or geometry changed.',
        },
        observationId: {
          anyOf: [{ type: 'integer' }, { type: 'string' }],
          description: 'Alias for screenshotId geometry guard.',
        },
        actions: {
          type: 'array',
          minItems: 1,
          maxItems: 16,
          items: actionItemSchema,
          description: 'Ordered batch of 1..16 deterministic actions.',
        },
        observeAfter: {
          type: 'boolean',
          default: true,
          description: 'Capture and return a post-action screenshot after the effective settle delay (see settleMs) so one call completes act + verify.',
        },
        settleMs: {
          type: 'integer',
          minimum: 0,
          maximum: 5000,
          description: 'Optional delay in milliseconds before post-action observation when observeAfter is true. When omitted on local targets, batched action runs containing only passive actions (move, wait) use 0 ms, while runs with UI-mutating actions (click, drag, scroll, type, key, mouse_down, mouse_up, hold_key), serial fallback paths, and remote targets use 180 ms. Pass an explicit value (0..5000) to override.',
        },
        overrideHumanTakeover: {
          type: 'boolean',
          default: false,
          description: 'Reserved flag; human-held takeover locks must be released from the Dive Preview panel.',
        },
      },
      required: ['actions'],
      additionalProperties: false,
    },
    accesses: [{ kind: 'all' }],
    disclosure: 'inline',
  },
  {
    schemaVersion: 1,
    name: 'dive_windows',
    description: 'List visible top-level local desktop windows with bounds, process name, DPI, UIPI elevation, and HWND/windowId, or focus/restore a specific window (optionally pinning local:window:<hwnd> into dive_targets).',
    parameters: {
      type: 'object',
      properties: {
        action: {
          type: 'string',
          enum: ['list', 'focus', 'restore'],
          default: 'list',
          description: 'Window operation: list visible windows, focus a window to foreground, or restore a minimized window.',
        },
        hwnd: {
          type: 'string',
          description: 'Target window handle (e.g. "0x1042A" or decimal string) for focus/restore.',
        },
        windowId: {
          type: 'string',
          description: 'Alias for hwnd / cross-platform window identifier.',
        },
        query: {
          type: 'string',
          description: 'Case-insensitive substring filter on window title or process name.',
        },
        pinTarget: {
          type: 'boolean',
          default: false,
          description: 'When true during focus/restore, pin local:window:<hwnd> into dive_targets for window-scoped capture.',
        },
      },
      required: [],
      additionalProperties: false,
    },
    accesses: [{ kind: 'all' }],
    disclosure: 'deferred',
  },
  {
    schemaVersion: 1,
    name: 'dive_run',
    description: 'Delegate a multi-step natural-language visual GUI task to the local kikidive / rust-cua autonomous engine (using the SkyDive relay or BYOK route configured in ~/.kikidive/) and return its structured execution receipt plus optional final desktop observation.',
    parameters: {
      type: 'object',
      properties: {
        prompt: {
          type: 'string',
          description: 'Natural-language desktop task instruction for kikidive / rust-cua.',
        },
        configPath: {
          type: 'string',
          description: 'Optional explicit path to a deskdive.toml config file (defaults to ~/.kikidive/deskdive.toml).',
        },
        headless: {
          type: 'boolean',
          default: true,
          description: 'Pass --headless to suppress the native HUD overlay during autonomous execution.',
        },
        reasoningEffort: {
          type: 'string',
          enum: REASONING_EFFORTS,
          description: 'Optional reasoning effort passed as --reasoning-effort to kikidive run (omitted when unspecified for compatibility with older binaries).',
        },
        timeoutMs: {
          type: 'integer',
          minimum: 1000,
          maximum: 600000,
          default: 180000,
          description: 'Maximum wall-clock execution timeout in milliseconds (1000..600000).',
        },
        observeAfter: {
          type: 'boolean',
          default: true,
          description: 'Capture and attach a final post-run desktop observation after the autonomous task succeeds.',
        },
        targetId: {
          type: 'string',
          description: 'Optional target identifier for the post-run observation when observeAfter is true (defaults to the local execution target local:primary; kikidive run always executes on the local desktop).',
        },
      },
      required: ['prompt'],
      additionalProperties: false,
    },
    accesses: [{ kind: 'all' }],
    disclosure: 'deferred',
  },
];
