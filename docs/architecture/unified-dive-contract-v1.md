# Unified Dive Contract v1 (`divekit-devices`)

**Status:** Canonical Specification · Post-split two-repository layout (`X-T-E-R/divekit` holds `crates/divekit-contract`, `crates/divekit-screen-wire`, `crates/divekit-core`, `crates/divekit-tools`, `crates/divekit-devices*`, and `crates/divekit-bridge`; `X-T-E-R/kiki-dive` holds `kiki-dive-runtime`, `apps/kiki-dive-cli` -> `kikidive`, `crates/cua-targets`, and `integrations/kiki-dive`).

This contract freezes the pure Rust, model-free device SDK (`divekit-devices` in `X-T-E-R/divekit`), its four Kiki/Dive semantic surfaces, physical input-domain arbitration, `dive.screen.v2` binary framing, versioned local sub-endpoint IPC, and compact 4-device-tool / 6-plugin-tool projection for both TypeScript Kiki (`integrations/kiki-dive/`) and native Rust Kiki hosts.

## 1. Crate & Dependency Boundaries

```text
Form A (in divekit):     integrations/kiki-cua -> divekit-bridge -> divekit-desktop + divekit-local-ipc + divekit-frame + divekit-contract
Embedded Core (divekit): Companion host -> divekit-core(--no-default-features) [+ pixels, divekit-tools]
Pure Device SDK:         Rust Kiki / consumer -> divekit-devices(default-features=false, features=["ipc","tools"])
Product Assembly:        apps/kiki-dive-cli (kikidive) -> kiki-dive-runtime + cua-brain + cua-targets + divekit/divekit-devices[all-devices]
```

- **Hard Purity Invariant (`divekit-devices` in `X-T-E-R/divekit`)**: `cargo tree -e features -p divekit-devices` MUST contain zero references to `kiki-dive-runtime`, `cua-brain`, `cua-browser`, `zenpi-embedded`, `rmcp`, `nsh`, `reqwest`, `rusqlite`, `sherpa-onnx`, or legacy `kiki.cua.provider.v1` HTTP bus code.
- **Zero Cycle Invariant**: `divekit-desktop` and `kiki-dive-runtime` NEVER depend on `divekit-devices`. Shared physical arbitration primitives (`PhysicalDomainKey`, `DomainAccess`, `DomainReservation`, `DomainConflict`, `DomainRevocationEvent`, `DomainArbiter`) live in `divekit-contract::arbiter`. Low-level same-user local IPC transport (`LocalListener`, `connect`, bounded u32 BE MessagePack framing) lives in `divekit-local-ipc`.
- **Form A Zero-Pollution Invariant**: `CoreIpcRequest` is unchanged; `divekit-bridge --no-default-features` in `X-T-E-R/divekit` remains strictly desktop-only.

## 2. Canonical Target Identity & Physical Input-Domain Arbitration

### 2.1 Canonical Target Keys & Aliases

| External Key / Alias | Canonical Key | Physical Domains (`canonical_domains_for_target`) |
|---|---|---|
| `local:primary`, `local:desktop`, `local:monitor-N`, `\\.\DISPLAYn`, `local:window:<hwnd>` | `local:primary` / `local:monitor-N` / `local:window:<hwnd>` | `[Local]` |
| `uu-device:<id>`, `uuyc:<id>`, `remote:uu-device:<id>` | `uu-device:<id>` | **`[Remote("uu-device:<id>"), Local]`** |
| `uu:<hwnd>`, `remote:uu:<hwnd>` | `uu:<hwnd>` | **`[Remote("uu:<hwnd>"), Local]`** |
| `pve:<sshHost>:<vmid>` | `pve:<sshHost>:<vmid>` | `[Remote("pve:<sshHost>:<vmid>")]` |
| `vnc:<host>:<port>` | `vnc:<host>:<port>` | `[Remote("vnc:<host>:<port>")]` |
| `v42:<computer>:desktop` | `v42:<computer>:desktop` | `[Remote("v42:<computer>:desktop")]` |
| `phone:<serial>`, `android:<serial>` | `phone:<serial>` | `[Phone("<serial>")]` |
| `ego:*`, `camera:*`, custom | preserved | `[Opaque(...)]` |

- **Atomic All-or-Nothing Multi-Domain Locking**: Reservations are normalized into a sorted `BTreeMap<PhysicalDomainKey, DomainAccess>` (upgrading `PassiveRead` -> `Write` if any request writes the same key). If any requested `Write` key conflicts with an active write, quarantined write, active human takeover lock, or latched emergency stop, **zero** keys are acquired.
- **UU Win32 Foreground Rule**: Because UU Remote Win32 foreground input shares the local physical cursor/keyboard, every write to `uu-device:*` / `uu:*` atomically acquires BOTH `Remote(...)` AND `Local`.
- **Single Arbiter Across Product Runtime & `divekit-devices`**: `apps/kiki-dive-cli/src/resident_daemon.rs` constructs one `UnifiedDomainArbiter` and one `DeviceRuntime` sharing the daemon's `runtime_instance` (`Uuid`) and `DesktopBackend` / `DesktopClaim`. `DaemonServer::with_domain_arbiter` injects that exact arbiter into Core IPC (`AcquireLease`, `ReleaseLease`, `Submit`, mutating `DesktopDirect`), Operator v2 (`operator_v2.rs`), Uplink (`jobs.rs`), and window actions. Direct Rust callers, `DeviceIpcClient` callers, Core MCP callers, and Operator tasks compete on the exact same physical write lock.
- **Atomic Write-Point Fence & Per-Owner Input Ownership**: `LocalDesktopAdapter::execute_steps` verifies `WriteFence { owner_id, lease_id, lease_epoch, domains, arbiter }` atomically inside `input_lock` before every OS input dispatch, tracks held buttons/keys per owner, and flushes only the releasing owner's inputs on `release_lease` so a stale `MouseUp`/`KeyUp` or delayed release never disturbs a newer owner's held gesture.

### 2.2 Takeover State Machine & Emergency Stop

- **Control State (`ControlState`)**:
  - `holder`: `free | agent | human`
  - `kind`: `soft | manual_lock | agent_pause`
  - `policy`: `{ auto_yield: false, deadband_px: 48, last_actor_wins: false }` (`last_actor_wins: true` default on `Phone(_)`; `auto_yield` and `deadband_px` are independently configurable; zero hardcoded dangerous-word or dangerous-key filter lists).
  - `epoch: u64`: strictly monotonic per domain.
  - `cause: Option<String>`, `owner_id: Option<String>`.
- **Independent Emergency Stop**: `emergency_latched: bool` and `emergency_epoch: u64` are strictly separate from per-domain takeover and from `ConnectionPhase`. Only explicit emergency stop latches `emergency_latched = true`. Normal pointer movement never triggers emergency stop.
- **Linearized Revocation**: High-priority `takeover`, `release_takeover`, and `emergency_stop`:
  1. Immediately increment `epoch` (and `emergency_epoch` for estop), revoking all active/queued write leases.
  2. Immediately fire non-blocking `DomainRevocationEvent` callbacks (cancelling matching Form B Operator tasks without waiting for slow model exit).
  3. Immediately invoke `DeviceAdapter::release_all_inputs()` in-place on affected adapters.
  4. Never allow `ActorOrigin::Agent` to set human takeover, release a human lock, or clear a latched emergency stop.

## 3. Four Semantic Surfaces

### Surface 1 — Catalog & Lifecycle
- `snapshot(scope) -> SnapshotResponse { runtime_instance, rev, selected, records, freshness, emergency_latched, emergency_epoch }`: L0 instant read-only snapshot; zero external process spawns and zero network/USB probing.
- `watch(after_rev, scope) -> CatalogWatcher`: Yields `WatchEvent::{Upsert, Remove, Selection, Emergency, Reset}`. Lagged consumers automatically receive `WatchEvent::Reset { snapshot }`.
- `lifecycle(LifecycleRequest { target, op, owner, call_id, scope, address, ssh_host, credential_ref, session_id, wait_ms }, cancel) -> LifecycleReceipt`:
  - `op`: `refresh | select | pair | connect | disconnect | reconnect | forget | bind | open_client`.
  - `(owner, call_id)` idempotency: identical payload returns cached receipt (`deduplicated: true`); mismatched payload returns `DeviceError::CallIdPayloadMismatch`.
  - In-flight `connect` coalescing on the same `target_key` (`coalesced: true`); cancelling one waiter never cancels other waiters; cancelling the final waiter cancels the underlying connect.
  - Explicit `wait_ms` returns `LifecycleStatus::Pending` with `operation_id` if still connecting.
  - `disconnect` preserves saved device config (`saved: true`), releases held inputs, emits `ScreenEvent::Lost`, and increments `connection.generation`. Only `forget` deletes from `DeviceStore`.

### Surface 2 — Control & Input
- `claim(target_keys, owner_id, override_soft_takeover) -> DeviceLease`
- `release_lease(lease_id)`
- `act(ActionEnvelope { binding, lease_epoch, lease_id, owner_id, frame_ref, call_id, coordinate_mode, steps, observe_after, override_soft_takeover }, cancel) -> ActionReceipt`:
  - `Binding = { runtime_instance, key, connection_generation, geometry_rev }`.
  - Strict anti-stale guard: mismatched `runtime_instance`, `connection_generation`, `geometry_rev`, `frame_ref.observation_id`, passive `frame_ref`, or `lost` target returns `DeliveryStatus::NotDispatched` with `error_code = "stale_observation"`.
  - Strict epoch guard: revoked `lease_epoch` returns `DeliveryStatus::NotDispatched` with `error_code = "epoch_revoked"`.
  - Exact delivery statuses: `not_dispatched | accepted | executed_with_evidence | unknown` (with `completed_steps`, `first_unknown_step`, `error_code`, `error_message`, `evidence_ref`).
  - Post-dispatch failures return `DeliveryStatus::Unknown` and are recorded in `(owner, call_id)` dedup ledger so retries never blindly replay a write.
- High-priority `takeover`, `release_takeover`, `set_control_policy`, `emergency_stop`, `clear_emergency_stop`.

### Surface 3 — Observation & `dive.screen.v2` Streaming
- `observe(target, ObserveOptions { passive, encoding, quality, max_size, roi, include_accessibility }, cancel) -> ObservedFrame`:
  - `passive == true`: routes strictly through `DesktopBackend::observe_passive` / `observe_passive_roi`, returns `frame_ref.observation_id == 0`, NEVER advances writer `observation_id`, NEVER steals focus, and succeeds concurrently while another writer holds a `Write` lease.
  - `passive == false`: active writer observation advancing `observation_id >= 1`.
- `subscribe(binding, ScreenOffer) -> ScreenSubscription`:
  - Fixed **32-byte Big-Endian** `dive.screen.v2` media header:
    - `[0..2]` `magic = "KD"` (`0x4B, 0x44`)
    - `[2]` `version = 2`
    - `[3]` `kind` (`1=jpeg`, `2=png`, `3=h264-annexb`, `4=rect-v1`, `5=rgba-raw`)
    - `[4..6]` `flags` (`u16 BE`: `bit0=CONFIG`, `bit1=KEYFRAME`, `bit2=FULL_FRAME`, `bit3=FRAGMENT_END`)
    - `[6..8]` `header_bytes = 32` (`u16 BE`)
    - `[8..12]` `epoch` (`u32 BE`)
    - `[12..16]` `geometry_rev` (`u32 BE`)
    - `[16..20]` `seq` (`u32 BE`)
    - `[20..24]` `base_seq` (`u32 BE`)
    - `[24..32]` `pts_us` (`u64 BE`)
  - **Unified Single Monotonic Epoch**: `ScreenReady.epoch` and every media frame `ScreenFrameHeader.epoch` derive strictly from the target's `connection.generation` (single monotonic source of truth; zero separate hub epoch drift).
  - **Capture-Start Watermark Barrier**: Every adapter capture allocates a monotonic `capture_seq` via `ScreenHub::begin_capture` before capture begins. Subscriptions record `min_capture_seq` and exact geometry (`geometry_rev`, `source_px`, `origin_px`, `crop`, `content_rect`, `dpi`, `rotation`), preventing late in-flight frames (`A1 -> B -> A2`) or diverged-geometry frames from leaking into a newer subscription.
  - **Honest Codec Negotiation & Immediate Close Purge**: Non-intersecting `ScreenOffer.offers` return `DeviceError::UnsupportedCapability` (never silent PNG fallback). `ScreenSubscription::close()` immediately purges all in-flight buffered frames before delivering `ScreenEvent::Closed`.
  - Per-consumer bounded isolation: JPEG/PNG/RGBA drop oldest keep newest; H.264 drops P-frames until paired `CONFIG + KEYFRAME` (either inline `CONFIG|KEYFRAME` or stashed `CONFIG` followed by `KEYFRAME`, never bare `CONFIG` or bare `KEYFRAME`) and signals `resync_notify`; `RectV1` checks `base_seq` continuity, purges orphaned deltas on overflow, and signals `resync_notify`.
  - Dropping or closing one consumer subscription never disconnects the target device. Target disconnect emits `ScreenEvent::Lost`, freezes the last frame, and rejects old-geometry input; reconnecting clears `lost` even with zero viewers so direct `observe` + `act` resumes cleanly.

### Surface 4 — Optional Operator & Persistence Port
- Form B Operator continues on `DaemonServer` sharing the exact `DomainArbiter` and advertising the mounted `device_ipc_endpoint`, `device_protocol_version`, `device_capabilities`, and `runtime_instance_id` on `DaemonStatus`.
- `DeviceStore` persists ONLY non-secret device configs (`[targets.devices]` in `~/.kikidive/config.toml` via atomic `toml_edit` write preserving unrelated sections, with read-only fallback from legacy `deskdive.toml`) plus lightweight runtime state (`selected_by_scope` + persistent `ManualLock`). Passwords, pairing codes, RFB tickets, bus tokens, live generations, and frames are rejected by `validate_non_secret_saved_device`.

## 4. Versioned Device Sub-Endpoint IPC (`DEVICE_IPC_PROTOCOL_VERSION = 1`)

- Transport: Same-user exclusive Windows Named Pipe (`\\.\pipe\deskdive-ipc-<SID>-devices` or `<main>-devices`) / Unix 0o600 socket (`<main>-devices.sock`), framed with `u32 BE` length + MessagePack (`MAX_REQUEST = 1 MiB`, `MAX_RESPONSE = 64 MiB`).
- Wire envelope: `DeviceIpcWireRequest { protocol_version: 1, request: DeviceIpcRequest, host_token?: String }`. Privileged `Human`/`System` control calls (`Takeover`, `ReleaseTakeover`, `EmergencyStop`, `ClearEmergencyStop`) require the in-process `host_control_token` (never exposed over `HandshakeAck`).
- Client write/lifecycle calls distinguish pre-send transport failures (`DeviceError::TransportBeforeDispatch`) from post-send/timeout failures (`DeviceError::DeliveryUnknownAfterSend`) so callers never blindly auto-replay writes.
- Version mismatch returns `DeviceIpcResponse::Error(DeviceError::ProtocolVersionMismatch { client_version, server_version })`.
- Missing required capability on `Handshake` returns `DeviceIpcResponse::Error(DeviceError::UnsupportedCapability { capability })`.
- Streaming operations (`Watch`, `SubscribeScreen`) hold a dedicated IPC connection pushing `WatchEvent` or `WireScreenStreamFrame` (`Ready`, raw 32-byte BE `dive.screen.v2` `Media`, `Meta`, `Lost`, `Takeover`, `Closed`), monitoring peer EOF so client disconnect immediately cancels waiters / closes subscriptions.

## 5. Golden Fixtures (`divekit/crates/divekit-devices/fixtures/`)

All golden JSON & binary artifacts live in `divekit/crates/divekit-devices/fixtures/` and are verified by `divekit-devices/tests/runtime_contract.rs` (in `X-T-E-R/divekit`) and `tests/tool_projection.rs` + `apps/kiki-dive-cli/tests/wave0_shared_authority.rs` (in `X-T-E-R/kiki-dive`):

- `handshake_ack.json` & `error_protocol_version_mismatch.json` (real `DeviceIpcServer`/`DeviceIpcClient`)
- `snapshot_l0.json` & `watch_events.json` (real `DeviceRuntime` transitions)
- `lifecycle_receipts.json` (`pending`, `ready`, real `cancelled`, `disconnected`)
- `action_receipts.json` (`not_dispatched_stale_observation`, `not_dispatched_epoch_revoked`, `executed_with_evidence`, `unknown_after_dispatch`)
- `control_transitions.json` (`takeover_manual_lock`, `emergency_stop_latched`)
- `screen_v2_header_32b.json` (hex + decoded struct for the 32-byte Big-Endian header)
- `compact_six_tools_schema.json` (pure 4-device tools from `divekit-tools` composed live with `kiki_dive_runtime::daemon::operator_{run,control}_tool_schema()`, 3 inline + 3 deferred, <= 16 KiB)
