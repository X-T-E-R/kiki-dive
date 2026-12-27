# K1 Baseline — kiki-cua 原版样本

- 采集时间：`2026-12-20T09:12:04.344Z`
- 插件：`integrations/kiki-cua/` · manifest `0.1.9` · tools 与 definitions 一致：`true`
- entry 注册工具：`cua_targets` (execute=true)、`cua_observe` (execute=true)、`cua_act` (execute=true)、`cua_windows` (execute=true)
- 运行时：Node `v24.22.2` · platform `win32`
- 采集口径：Collected against unmodified original kiki-cua plugin code. The local display driver is a deterministic in-script stub with no physical desktop input; provider bus flow uses real loopback HTTP via createCuaProviderServer. All secrets and embedded PNG base64 are redacted.
- 脱敏：`authToken`、`humanPanelToken` 全部替换为 `<redacted>`；`imageBase64` 仅保留字节数、MIME 元数据与 SHA-256；本机绝对路径归一化为占位符。
- 原始结构化样本：`evidence/wu-1.2/k1_baseline.json`；采集脚本：`evidence/wu-1.2/collect_k1_baseline.mjs`。

## (a) 4 工具契约清单

| 工具 | disclosure | concurrencySafe | accesses | 参数 schema 摘要 |
| --- | --- | --- | --- | --- |
| `cua_targets` | `inline` | `true` | `all` | required: none; properties: `action` (string, enum:list\|select\|takeover, default:"list"); `targetId` (string); `takeoverActive` (boolean); `reason` (string) |
| `cua_observe` | `inline` | `true` | `all` | required: none; properties: `targetId` (string); `maxWidth` (integer, default:1280, range:240..3840); `maxHeight` (integer, default:900, range:240..3840); `zoom` (object); `coordinateMode` (string, enum:normalized_1000\|normalized_01\|target_pixels\|image_pixels, default:"normalized_1000"); `overlay` (string, enum:none\|grid\|som, default:"none"); `includeAccessibility` (boolean, default:false) |
| `cua_act` | `inline` | `false` | `all` | required: `actions`; properties: `targetId` (string); `coordinateMode` (string, enum:normalized_1000\|normalized_01\|target_pixels\|image_pixels, default:"normalized_1000"); `zoomRelative` (boolean, default:false); `actions` (array, items:1..16, of:object); `observeAfter` (boolean, default:true); `settleMs` (integer, default:180, range:0..5000); `overrideHumanTakeover` (boolean, default:false) |
| `cua_windows` | `deferred` | `false` | `all` | required: none; properties: `action` (string, enum:list\|focus\|restore, default:"list"); `hwnd` (string); `windowId` (string); `query` (string); `pinTarget` (boolean, default:false) |

### `cua_targets`

List, select, or toggle Human Takeover protection across local desktop displays (local:primary, local:monitor-*), pinned local windows (local:window:<hwnd>), and active remote display/input target providers discovered via kiki.cua.provider.v1. Selected targetId persists across calls.

```json
{
  "type": "object",
  "required": [],
  "additionalProperties": false,
  "properties": {
    "action": {
      "type": "string",
      "description": "list returns all local and remote targets; select persists targetId; takeover sets or releases Human Takeover lock.",
      "enum": [
        "list",
        "select",
        "takeover"
      ],
      "default": "list"
    },
    "targetId": {
      "type": "string",
      "description": "Target identifier such as local:primary, local:monitor-0, local:window:0x1042A, or a remote provider target id."
    },
    "takeoverActive": {
      "type": "boolean",
      "description": "For action=\"takeover\": true locks target under human control; false hands control back to the agent."
    },
    "reason": {
      "type": "string",
      "description": "Optional short note recorded when toggling Human Takeover."
    }
  }
}
```

### `cua_observe`

Capture a crisp PNG screenshot, cursor position, active window metadata, and optional bounded accessibility controls from the selected local or remote target. Supports full-resolution native zoom cropping before bicubic downscaling plus optional 0..1000 grid or Set-of-Mark ([1], [2]) overlays.

```json
{
  "type": "object",
  "required": [],
  "additionalProperties": false,
  "properties": {
    "targetId": {
      "type": "string",
      "description": "Optional target identifier; defaults to the currently selected target (or local:primary)."
    },
    "maxWidth": {
      "type": "integer",
      "description": "Maximum output image width in pixels after optional zoom crop.",
      "default": 1280,
      "minimum": 240,
      "maximum": 3840
    },
    "maxHeight": {
      "type": "integer",
      "description": "Maximum output image height in pixels after optional zoom crop.",
      "default": 900,
      "minimum": 240,
      "maximum": 3840
    },
    "zoom": {
      "type": "object",
      "description": "High-resolution region cropped from the native full-resolution buffer before downscaling, expressed in coordinateMode.",
      "required": [
        "x",
        "y",
        "width",
        "height"
      ],
      "additionalProperties": false,
      "properties": {
        "x": {
          "type": "number"
        },
        "y": {
          "type": "number"
        },
        "width": {
          "type": "number"
        },
        "height": {
          "type": "number"
        }
      }
    },
    "coordinateMode": {
      "type": "string",
      "description": "Coordinate space: normalized_1000 (0..1000, default), normalized_01 (0..1), target_pixels, or image_pixels.",
      "enum": [
        "normalized_1000",
        "normalized_01",
        "target_pixels",
        "image_pixels"
      ],
      "default": "normalized_1000"
    },
    "overlay": {
      "type": "string",
      "description": "Visual overlay drawn on the returned PNG: none, grid (0..1000 ruler ticks every 100 units), or som ([1], [2] badges on interactive UIA controls).",
      "enum": [
        "none",
        "grid",
        "som"
      ],
      "default": "none"
    },
    "includeAccessibility": {
      "type": "boolean",
      "description": "Include bounded interactive accessibility controls (capped at <=120 items with 750ms timeout).",
      "default": false
    }
  }
}
```

### `cua_act`

Execute 1..16 deterministic mouse, keyboard, wait, or clipboard actions on the selected local or remote target. Enforces Human Takeover protection (manual lock or physical mouse displacement > takeoverThresholdPx aborts immediately with human_takeover_active) and captures a settled post-action screenshot by default.

```json
{
  "type": "object",
  "required": [
    "actions"
  ],
  "additionalProperties": false,
  "properties": {
    "targetId": {
      "type": "string",
      "description": "Optional target identifier; defaults to the currently selected target."
    },
    "coordinateMode": {
      "type": "string",
      "description": "Coordinate space: normalized_1000 (0..1000, default), normalized_01 (0..1), target_pixels, or image_pixels.",
      "enum": [
        "normalized_1000",
        "normalized_01",
        "target_pixels",
        "image_pixels"
      ],
      "default": "normalized_1000"
    },
    "zoomRelative": {
      "type": "boolean",
      "description": "When true, map action coordinates inside the cropBounds of the most recent zoomed cua_observe on this target.",
      "default": false
    },
    "actions": {
      "type": "array",
      "description": "Ordered batch of 1..16 deterministic actions.",
      "minItems": 1,
      "maxItems": 16,
      "items": {
        "type": "object",
        "required": [
          "kind"
        ],
        "additionalProperties": false,
        "properties": {
          "kind": {
            "type": "string",
            "description": "Deterministic computer-use micro-action kind.",
            "enum": [
              "click",
              "move",
              "mouse_down",
              "mouse_up",
              "drag",
              "scroll",
              "type",
              "key",
              "hold_key",
              "wait",
              "clipboard_get",
              "clipboard_set"
            ]
          },
          "x": {
            "type": "number",
            "description": "Horizontal coordinate for click, move, mouse_down, mouse_up, or scroll."
          },
          "y": {
            "type": "number",
            "description": "Vertical coordinate for click, move, mouse_down, mouse_up, or scroll."
          },
          "startX": {
            "type": "number",
            "description": "Drag start horizontal coordinate."
          },
          "startY": {
            "type": "number",
            "description": "Drag start vertical coordinate."
          },
          "endX": {
            "type": "number",
            "description": "Drag end horizontal coordinate."
          },
          "endY": {
            "type": "number",
            "description": "Drag end vertical coordinate."
          },
          "button": {
            "type": "string",
            "description": "Mouse button (defaults to left).",
            "enum": [
              "left",
              "right",
              "middle"
            ]
          },
          "count": {
            "type": "integer",
            "description": "Click count: 1 (single), 2 (double), or 3 (triple).",
            "minimum": 1,
            "maximum": 3
          },
          "modifiers": {
            "type": "array",
            "description": "Optional modifier keys held during click (e.g. [\"ctrl\", \"shift\"]).",
            "items": {
              "type": "string"
            }
          },
          "deltaX": {
            "type": "number",
            "description": "Horizontal scroll notches or pixels (positive scrolls right)."
          },
          "deltaY": {
            "type": "number",
            "description": "Vertical scroll notches (positive scrolls down, negative scrolls up)."
          },
          "text": {
            "type": "string",
            "description": "Text payload for type or clipboard_set."
          },
          "submit": {
            "type": "boolean",
            "description": "Press Enter after typing text."
          },
          "mode": {
            "type": "string",
            "description": "Text injection mode for type (auto uses Unicode events for short text and Win+V-excluded clipboard paste for multiline/CJK).",
            "enum": [
              "auto",
              "unicode",
              "clipboard"
            ]
          },
          "key": {
            "type": "string",
            "description": "Key or chord string such as \"Enter\", \"Ctrl+C\", \"Ctrl+Shift+Esc\", or key to hold for hold_key."
          },
          "keys": {
            "type": "array",
            "description": "Key sequence or chord tokens (e.g. [\"Ctrl\", \"Shift\", \"P\"]).",
            "items": {
              "type": "string"
            }
          },
          "durationMs": {
            "type": "integer",
            "description": "Duration in milliseconds for wait, hold_key, or drag.",
            "minimum": 0,
            "maximum": 10000
          },
          "label": {
            "type": "string",
            "description": "Optional element description for external grounding refinement when groundingEndpoint is configured."
          }
        }
      }
    },
    "observeAfter": {
      "type": "boolean",
      "description": "Capture and return a post-action screenshot after settleMs so one call completes act + verify.",
      "default": true
    },
    "settleMs": {
      "type": "integer",
      "description": "Delay in milliseconds before post-action observation when observeAfter is true.",
      "default": 180,
      "minimum": 0,
      "maximum": 5000
    },
    "overrideHumanTakeover": {
      "type": "boolean",
      "description": "Set true only when explicitly instructed by the user to resume control while Human Takeover is active.",
      "default": false
    }
  }
}
```

### `cua_windows`

List visible top-level local desktop windows with bounds, process name, DPI, UIPI elevation, and HWND/windowId, or focus/restore a specific window (optionally pinning local:window:<hwnd> as a selectable target).

```json
{
  "type": "object",
  "required": [],
  "additionalProperties": false,
  "properties": {
    "action": {
      "type": "string",
      "description": "Window operation: list visible windows, focus a window to foreground, or restore a minimized window.",
      "enum": [
        "list",
        "focus",
        "restore"
      ],
      "default": "list"
    },
    "hwnd": {
      "type": "string",
      "description": "Target window handle (e.g. \"0x1042A\" or decimal string) for focus/restore."
    },
    "windowId": {
      "type": "string",
      "description": "Alias for hwnd / cross-platform window identifier."
    },
    "query": {
      "type": "string",
      "description": "Case-insensitive substring filter on window title or process name."
    },
    "pinTarget": {
      "type": "boolean",
      "description": "When true during focus/restore, pin local:window:<hwnd> into cua_targets for window-scoped capture.",
      "default": false
    }
  }
}
```

## (b) `kiki.cua.provider.v1` 回环发现与原子租约心跳

- 协议：`kiki.cua.provider.v1` · provider：`kiki-uu-baseline` · 目标：`uu:k1-baseline-desk`
- 回环端点：`http://127.0.0.1:59619`（仅 127.0.0.1，临时端口）
- 租约文件：`kiki-uu-baseline.json` · mode `666` · 516 bytes · 陈旧残留 `.tmp` 文件：0（心跳写入窗口内瞬时 `.tmp` 最大值 0，每次读取均可解析）
- 心跳配置：heartbeatMs=`80`，ttlMs=`1000`；实测更新次数 `3`，`updatedAtMs` 从 `1797757923413` 推进到 `1797757923746`（Δ=`333` ms），读取解析失败 `0` 次
- 发现结果：providers=`1`，rejected=`0`

租约文件脱敏快照：

```json
{
  "protocol": "kiki.cua.provider.v1",
  "providerId": "kiki-uu-baseline",
  "displayName": "K1 Baseline Remote Provider",
  "pid": 91228,
  "endpoint": "http://127.0.0.1:59619",
  "authToken": "<redacted>",
  "humanPanelToken": "<redacted>",
  "startedAtMs": 1797757923288,
  "updatedAtMs": 1797757924188,
  "ttlMs": 1000,
  "capabilities": [
    "targets",
    "observe",
    "act",
    "clipboard",
    "takeover"
  ]
}
```

发现结果脱敏快照：

```json
{
  "providers": [
    {
      "protocol": "kiki.cua.provider.v1",
      "providerId": "kiki-uu-baseline",
      "displayName": "K1 Baseline Remote Provider",
      "pid": 91228,
      "endpoint": "http://127.0.0.1:59619",
      "authToken": "<redacted>",
      "humanPanelToken": "<redacted>",
      "startedAtMs": 1797757923288,
      "updatedAtMs": 1797757924188,
      "ttlMs": 1000,
      "capabilities": [
        "targets",
        "observe",
        "act",
        "clipboard",
        "takeover"
      ]
    }
  ],
  "rejected": []
}
```

## (c) `/v1/health`、`/v1/targets`、`/v1/observe`、`/v1/act`、`/v1/takeover` 真实 HTTP 往返样本

| 样本 | 请求 | HTTP 状态 | 结果摘要 |
| --- | --- | --- | --- |
| health | `GET /v1/health` | 200 | ok=`true` providerId=`kiki-uu-baseline` |
| targets | `GET /v1/targets` | 200 | targetId=`uu:k1-baseline-desk` takeoverActive=`false` |
| observe | `POST /v1/observe` | 200 | mimeType=`image/png` imageSize=`320x200` imageBase64=`redacted(2250 bytes)` |
| act | `POST /v1/act` | 200 | ok=`true` executed=`1` |
| takeover | `POST /v1/takeover` | 200 | ok=`true` takeoverActive=`true` controlledBy=`human` |

### health

```json
{
  "request": {
    "method": "GET",
    "path": "/v1/health",
    "headers": {
      "Accept": "application/json",
      "Authorization": "Bearer <redacted>"
    }
  },
  "response": {
    "httpStatus": 200,
    "contentType": "application/json; charset=utf-8",
    "body": {
      "ok": true,
      "providerId": "kiki-uu-baseline",
      "pid": 91228,
      "updatedAtMs": 1797757924270
    }
  }
}
```

### targets_unlocked

```json
{
  "request": {
    "method": "GET",
    "path": "/v1/targets",
    "headers": {
      "Accept": "application/json",
      "Authorization": "Bearer <redacted>"
    }
  },
  "response": {
    "httpStatus": 200,
    "contentType": "application/json; charset=utf-8",
    "body": {
      "ok": true,
      "targets": [
        {
          "id": "uu:k1-baseline-desk",
          "providerId": "kiki-uu-baseline",
          "kind": "remote-desktop",
          "label": "K1 Baseline Remote Surface",
          "platform": "desktop",
          "online": true,
          "takeoverActive": false,
          "controlledBy": "agent",
          "dimensions": {
            "width": 1280,
            "height": 800,
            "scaleFactor": 1
          },
          "capabilities": [
            "screenshot",
            "zoom",
            "click",
            "move",
            "drag",
            "scroll",
            "type",
            "key",
            "clipboard",
            "takeover"
          ]
        }
      ]
    }
  }
}
```

### observe

```json
{
  "request": {
    "method": "POST",
    "path": "/v1/observe",
    "headers": {
      "Accept": "application/json",
      "Authorization": "Bearer <redacted>",
      "Content-Type": "application/json"
    },
    "body": {
      "targetId": "uu:k1-baseline-desk",
      "maxWidth": 320,
      "maxHeight": 200,
      "coordinateMode": "normalized_1000"
    }
  },
  "response": {
    "httpStatus": 200,
    "contentType": "application/json; charset=utf-8",
    "body": {
      "ok": true,
      "targetId": "uu:k1-baseline-desk",
      "capturedAtMs": 1797757924299,
      "mimeType": "image/png",
      "imageBase64": {
        "redacted": true,
        "originalKey": "imageBase64",
        "encoding": "base64",
        "bytes": 2250,
        "sha256": "819e0b620281ed9b09e15067570b8da3a9693f367eee36555a11e178bdf7c67f"
      },
      "imageSize": {
        "width": 320,
        "height": 200
      },
      "logicalSize": {
        "width": 1280,
        "height": 800
      },
      "cropBounds": null,
      "contentRect": {
        "x": 0,
        "y": 0,
        "width": 1280,
        "height": 800
      },
      "cursor": {
        "x": 160,
        "y": 100
      },
      "takeoverActive": false,
      "controlledBy": "agent",
      "accessibility": []
    }
  }
}
```

### act_unlocked

```json
{
  "request": {
    "method": "POST",
    "path": "/v1/act",
    "headers": {
      "Accept": "application/json",
      "Authorization": "Bearer <redacted>",
      "Content-Type": "application/json"
    },
    "body": {
      "targetId": "uu:k1-baseline-desk",
      "coordinateMode": "normalized_1000",
      "actions": [
        {
          "kind": "click",
          "x": 500,
          "y": 400
        }
      ],
      "overrideHumanTakeover": false
    }
  },
  "response": {
    "httpStatus": 200,
    "contentType": "application/json; charset=utf-8",
    "body": {
      "ok": true,
      "targetId": "uu:k1-baseline-desk",
      "executed": 1,
      "results": [
        {
          "kind": "click",
          "x": 500,
          "y": 400
        }
      ],
      "lastPoint": {
        "x": 500,
        "y": 400,
        "normX": 500,
        "normY": 400
      },
      "takeoverActive": false,
      "controlledBy": "agent"
    }
  }
}
```

### takeover_lock_by_panel

```json
{
  "request": {
    "method": "POST",
    "path": "/v1/takeover",
    "headers": {
      "Accept": "application/json",
      "Authorization": "Bearer <redacted>",
      "Content-Type": "application/json",
      "X-Kiki-Human-Panel-Token": "<valid-human-panel-token:redacted>"
    },
    "body": {
      "targetId": "uu:k1-baseline-desk",
      "active": true,
      "holder": "human",
      "reason": "K1 baseline panel lock"
    }
  },
  "response": {
    "httpStatus": 200,
    "contentType": "application/json; charset=utf-8",
    "body": {
      "ok": true,
      "targetId": "uu:k1-baseline-desk",
      "takeoverActive": true,
      "controlledBy": "human"
    }
  }
}
```

## (d) 409 `human_takeover_active` 锁闭响应与无法自解/伪造面板身份的实证

- 锁闭建立：POST /v1/takeover with a valid X-Kiki-Human-Panel-Token (human panel gesture)
- 直接 provider-bus 调用（`actProviderTarget`）：HTTP `409`，code=`human_takeover_active`，takeoverActive=`true`，远端收到请求计数 1→2
- 普通 `cua_act` 工具传 `overrideHumanTakeover: true`：isError=`true`，code=`human_takeover_active`，远端 `/v1/act` 收到请求计数 2→2
- 普通 `cua_targets` 工具试图自解 takeover：isError=`true`，code=`human_takeover_active`，远端 `/v1/takeover` 收到请求计数 1→1
- 伪造内部面板标志 `fromHumanPanel: false`：code=`human_takeover_active`，远端 `/v1/takeover` 收到请求计数 1→1
- 伪造 HTTP `X-Kiki-Human-Panel-Token` 调 `/v1/act`（`overrideHumanTakeover:true`）：HTTP `409`，code=`human_takeover_active`，锁仍保持
- 伪造 HTTP 面板头调 `/v1/takeover`（`active:false`）：ok=`false`，code=`human_takeover_active`，释放计数 0→0
- 受信面板入口 `fromHumanPanel: true` 释放：ok=`true`，takeoverActive=`false`，controlledBy=`agent`，释放计数 0→1；释放后独立回读 `GET /v1/targets` 为 takeoverActive=`false`

完整锁闭与身份伪造证伪样本：

```json
{
  "lock_established_via": "POST /v1/takeover with a valid X-Kiki-Human-Panel-Token (human panel gesture)",
  "direct_provider_bus_act_409": {
    "requestBody": {
      "targetId": "uu:k1-baseline-desk",
      "coordinateMode": "normalized_1000",
      "actions": [
        {
          "kind": "click",
          "x": 500,
          "y": 400
        }
      ],
      "overrideHumanTakeover": false
    },
    "result": {
      "ok": false,
      "code": "human_takeover_active",
      "targetId": "uu:k1-baseline-desk",
      "takeoverActive": true,
      "controlledBy": "human",
      "message": "Remote target is locked under Human Takeover; a verified panel gesture is required.",
      "httpStatus": 409
    },
    "remoteActAttemptsBefore": 1,
    "remoteActAttemptsAfter": 2
  },
  "agent_tool_cua_act_cannot_override": {
    "request": {
      "tool": "cua_act",
      "args": {
        "targetId": "uu:k1-baseline-desk",
        "actions": [
          {
            "kind": "click",
            "x": 500,
            "y": 400
          }
        ],
        "observeAfter": false,
        "overrideHumanTakeover": true
      }
    },
    "isError": true,
    "result": {
      "ok": false,
      "code": "human_takeover_active",
      "targetId": "uu:k1-baseline-desk",
      "takeoverActive": true,
      "controlledBy": "human",
      "reason": "Human Takeover is active on this target.",
      "executed": 0,
      "message": "Action blocked: target \"uu:k1-baseline-desk\" is locked under Human Takeover. Wait for the user to release takeover in the Preview Panel."
    },
    "remoteActAttemptsBefore": 2,
    "remoteActAttemptsAfter": 2
  },
  "agent_tool_takeover_release_denied": {
    "request": {
      "tool": "cua_targets",
      "args": {
        "action": "takeover",
        "targetId": "uu:k1-baseline-desk",
        "takeoverActive": false
      }
    },
    "isError": true,
    "result": {
      "ok": false,
      "code": "human_takeover_active",
      "targetId": "uu:k1-baseline-desk",
      "takeoverActive": true,
      "controlledBy": "human",
      "reason": "Human Takeover is active on this target.",
      "message": "Cannot release Human Takeover on \"uu:k1-baseline-desk\" from an agent tool while held by the user. Ask the user to hand back control from the Preview Panel."
    },
    "remoteTakeoverCallsBefore": 1,
    "remoteTakeoverCallsAfter": 1
  },
  "forged_internal_panel_identity_denied": {
    "request": {
      "call": "service.handlePanelRequest('takeover', { targetId, active: false }, {}, {})",
      "fromHumanPanel": false
    },
    "result": {
      "ok": false,
      "code": "human_takeover_active",
      "targetId": "uu:k1-baseline-desk",
      "takeoverActive": true,
      "controlledBy": "human",
      "reason": "Human Takeover is active on this target.",
      "message": "Cannot release Human Takeover on \"uu:k1-baseline-desk\" from an agent tool while held by the user. Ask the user to hand back control from the Preview Panel."
    },
    "remoteTakeoverCallsBefore": 1,
    "remoteTakeoverCallsAfter": 1
  },
  "forged_http_panel_header_act_409": {
    "roundTrip": {
      "request": {
        "method": "POST",
        "path": "/v1/act",
        "headers": {
          "Accept": "application/json",
          "Authorization": "Bearer <redacted>",
          "Content-Type": "application/json",
          "X-Kiki-Human-Panel-Token": "<forged-invalid-token>"
        },
        "body": {
          "targetId": "uu:k1-baseline-desk",
          "coordinateMode": "normalized_1000",
          "actions": [
            {
              "kind": "click",
              "x": 500,
              "y": 400
            }
          ],
          "overrideHumanTakeover": true
        }
      },
      "response": {
        "httpStatus": 409,
        "contentType": "application/json; charset=utf-8",
        "body": {
          "ok": false,
          "code": "human_takeover_active",
          "targetId": "uu:k1-baseline-desk",
          "takeoverActive": true,
          "controlledBy": "human",
          "message": "Remote target is locked under Human Takeover; a verified panel gesture is required."
        }
      }
    },
    "remoteActAttemptsBefore": 2,
    "remoteActAttemptsAfter": 3,
    "remainedLocked": true
  },
  "forged_http_panel_header_takeover_release_denied": {
    "roundTrip": {
      "request": {
        "method": "POST",
        "path": "/v1/takeover",
        "headers": {
          "Accept": "application/json",
          "Authorization": "Bearer <redacted>",
          "Content-Type": "application/json",
          "X-Kiki-Human-Panel-Token": "<forged-invalid-token>"
        },
        "body": {
          "targetId": "uu:k1-baseline-desk",
          "active": false,
          "holder": "agent"
        }
      },
      "response": {
        "httpStatus": 200,
        "contentType": "application/json; charset=utf-8",
        "body": {
          "ok": false,
          "code": "human_takeover_active",
          "targetId": "uu:k1-baseline-desk",
          "takeoverActive": true,
          "controlledBy": "human",
          "message": "Only a verified human panel request can release Human Takeover."
        }
      }
    },
    "remoteTakeoverCallsBefore": 1,
    "remoteTakeoverCallsAfter": 2,
    "releaseCallsBefore": 0,
    "releaseCallsAfter": 0
  },
  "trusted_panel_release": {
    "request": {
      "call": "service.handlePanelRequest('takeover', { targetId, active: false }, {}, { fromHumanPanel: true })",
      "fromHumanPanel": true,
      "note": "entry.mjs handlePanelRequest hardcodes { fromHumanPanel: true } for the trusted host panel route."
    },
    "result": {
      "ok": true,
      "targetId": "uu:k1-baseline-desk",
      "takeoverActive": false,
      "controlledBy": "agent",
      "reason": null
    },
    "remoteTakeoverCallsBefore": 2,
    "remoteTakeoverCallsAfter": 3,
    "releaseCallsBefore": 0,
    "releaseCallsAfter": 1,
    "remoteTakeoverHistory": [
      {
        "active": true,
        "holder": "human",
        "reason": "K1 baseline panel lock",
        "fromHumanPanel": true
      },
      {
        "active": false,
        "holder": "agent",
        "reason": null,
        "fromHumanPanel": false
      },
      {
        "active": false,
        "holder": "agent",
        "reason": null,
        "fromHumanPanel": true
      }
    ],
    "postReleaseReadbackTargets": {
      "httpStatus": 200,
      "contentType": "application/json; charset=utf-8",
      "body": {
        "ok": true,
        "targets": [
          {
            "id": "uu:k1-baseline-desk",
            "providerId": "kiki-uu-baseline",
            "kind": "remote-desktop",
            "label": "K1 Baseline Remote Surface",
            "platform": "desktop",
            "online": true,
            "takeoverActive": false,
            "controlledBy": "agent",
            "dimensions": {
              "width": 1280,
              "height": 800,
              "scaleFactor": 1
            },
            "capabilities": [
              "screenshot",
              "zoom",
              "click",
              "move",
              "drag",
              "scroll",
              "type",
              "key",
              "clipboard",
              "takeover"
            ]
          }
        ]
      }
    }
  }
}
```

`remoteStats` 计数：

```json
{
  "listTargetsCalls": 7,
  "observeCalls": 1,
  "actAttempts": 3,
  "actExecuted": 1,
  "actBlockedHumanTakeover": 2,
  "takeoverCalls": 3,
  "takeoverReleaseCalls": 1,
  "takeoverHistory": [
    {
      "active": true,
      "holder": "human",
      "reason": "K1 baseline panel lock",
      "fromHumanPanel": true
    },
    {
      "active": false,
      "holder": "agent",
      "reason": null,
      "fromHumanPanel": false
    },
    {
      "active": false,
      "holder": "agent",
      "reason": null,
      "fromHumanPanel": true
    }
  ]
}
```

