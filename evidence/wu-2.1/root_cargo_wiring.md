# WU-2.1 → WU-0.1 Root Workspace & Wiring Handoff (`V1`)

> 适用分支：`wu/2.1`（基线 `391c55a81bee059ed948d6c2439104a1d254711e`）
> `WU-2.1` 严格遵守独占写域，**未修改**根 `Cargo.toml`、`Cargo.lock`、`build.rs`、`src/lib.rs`、`src/desktop/driver.rs`、`src/host/local.rs`、`crates/cua-contract/`、`scripts/check_architecture.py` 或 `THIRD_PARTY_MANIFEST.md`（均归 `WU-0.1` 独占）。以下补丁与接线点可直接供 `WU-0.1` 在 W2 合流时落笔。

---

## 1. 根 `Cargo.toml` 精确注册补丁（`WU-0.1` 执行）

### 1.1 将 `crates/cua-vision` 纳入根 `[workspace].members`，并保持 `workers/cua-perception` 物理分列

`crates/cua-vision` 只依赖 `base64`、`image`、`serde`、`serde_json`、`sha2`、`tempfile`、`thiserror`、`tokio`、`tracing`、`uuid` 以及同代平台绑定（Windows `windows-sys = "0.101"` / Unix `libc = "0.2"`），**零模型/HTTP/录制/音频/TUI/ORT 依赖**，形态 A（`--no-default-features`）完全安全。

`workers/cua-perception` 依赖 `ort = "=2.0.0-rc.10"` 与 `libloading = "0.8"`，是按 `EXECUTION_PLAN.md:126` 独立分列运行的外部子进程，**必须保持独立 workspace**（在根 `Cargo.toml` 列入 `exclude = ["workers/cua-perception"]`，避免渗入根 `Cargo.lock` 与形态 A 依赖图）。

```toml
[workspace]
members = [
    ".",
    "crates/cua-contract",
    "crates/cua-a11y",
    "crates/cua-a11y/xa11y-core",
    "crates/cua-a11y/xa11y-windows",
    "crates/cua-a11y/xa11y-macos",
    "crates/cua-a11y/xa11y-linux",
    "crates/cua-kiki-bridge",
    "crates/cua-vision",
    "tools/cua-testkit",
]
exclude = ["workers/cua-perception"]
resolver = "2"
```

同步收口 `crates/cua-vision/Cargo.toml`：
1. 删除首行过渡 `[workspace]` 空表；
2. 将镜像的 `[lints.rust]` / `[lints.clippy]` 替换为：
   ```toml
   [lints]
   workspace = true
   ```
3. 保持 `crates/cua-vision` 不提交独立 `Cargo.lock`（交根 `Cargo.lock` 统一锁定）；`workers/cua-perception` 保持独立 `[workspace]`。

### 1.2 根 `deskdive` 包依赖与集成测试注册

在根 `Cargo.toml` 中添加：

```toml
[dependencies]
cua-vision = { path = "crates/cua-vision" }

[[test]]
name = "wu21_same_frame_pool"
path = "tests/wu-2.1/v1_same_frame_pool.rs"
```

### 1.3 形态 A 依赖隔离核验
- `crates/cua-vision` 不含任何 `FORM_A_FORBIDDEN_CRATES`（`clap`、`cosmic-text`、`cpal`、`crossterm`、`csv`、`cua-brain`、`ratatui`、`reqwest`、`sys-locale`、`tokio-tungstenite`、`toml`）及 `ort`/`libloading`。
- Windows 进程隔离使用 `windows-sys = "0.101"` 的 Job Object（与根包同代），无 `windows = "0.61"` 重复依赖，且不含任何 `NamedPipeServer`/`CreateNamedPipe`/`TcpListener`/`UnixListener` 监听器符号（`check_architecture.py` A4 已实测零违规）。

---

## 2. `src/desktop/driver.rs` 精确接线点（`WU-0.1` 执行）

当前 `src/desktop/driver.rs:294-365` 在 `observe_inner()` 中存在"先按 `request.max_size` 缩小，再存入 `DesktopCore::history`"的退化路径。合流接线步骤：

1. **在 `DesktopCore`（`src/desktop/driver.rs:121-129`）挂入 `source_pool` 与 `capture_service`**：
   - 持有 `source_pool: crate::frame::SharedSourceFramePool`（或将 `history` 的原图存储迁至 `SourceFramePool`，保持 16 槽 + 64 MiB 预算）与 `captures: cua_vision::capture_registry::CaptureService`。
2. **调整 `observe_inner()`（`src/desktop/driver.rs:276-364`）**：
   - 在 line 294 执行 `image::imageops::resize` **之前**，当 `publish == true` 时先将未降采样原图 `frame`（尺寸严格等于 `(bounds.width, bounds.height)`）写入 `core.source_pool.insert(&full_obs, scene_revision)`；
   - `publish == false`（`observe_passive` / 预览路径）**绝不调用 `source_pool.insert`、绝不推进 `scene_revision`、绝不给旧帧续命**；
   - 对调用方若指定 `request.max_size`，只在原图入池后对返回副本按需等比缩小，确保后续同帧局部高清 `zoom` 始终从 `source_pool.crop_hd(observation_id, roi, ...)` 切出真实未降采样原图。
3. **最终投递点一次消费与修订号复核（`EXECUTION_PLAN.md:55`）**：
   - 在 `DesktopBackend::apply()` / `apply_paced()` 实际注入输入前（`src/desktop/driver.rs` 最终投递处），调用 `CaptureService::admit_action(CaptureActionRequest { capture_id, binding, target, current_native_action_dimensions, screenshot_x, screenshot_y, current_scene_revision })`；
   - 消费后同一父帧及所有兄弟高清裁片原子失效（`CaptureLookupError::Consumed`），F7→F8 场景变更拒绝（`SceneRevisionMismatch`），尺寸变化拒绝（`NativeActionFrameMismatch`），`0.1` 不再另发第二套帧票。

---

## 3. `src/host/local.rs` 精确接线点（`WU-0.1` 执行）

当前 `src/host/local.rs:88-128` 的 `observe_since()` 每次带 `roi` 都重新截全屏后调 `observation::crop(&obs.frame, ...)`。合流接线步骤：

1. **同帧高清裁片派生**：
   - 对已有 `observation_id` 的局部 `zoom` 请求，改为调用 `crate::host::observation::derive_zoom_view(&pool, observation_id, roi, request.max_size)`（或单帧路径 `crate::host::observation::crop_same_frame_hd(&obs, roi, request.max_size, scene_revision)`）；
   - 若源图已被 16 槽 / 64 MiB 预算淘汰，直接透出 `SourceFrameError::Evicted { observation_id }` 要求调用方重新观察，**绝不拿低清缩略图插值冒充高清、绝不悄悄换绑新图**。
2. **同帧派生票注册与比较令牌**：
   - 利用 `zoom.transform.to_affine_coefficients()` 构造 `ScreenshotToActionTransform::new(m11, m12, m21, m22, tx, ty)`，经 `CaptureService::publish_derived_crop(DerivedCapturePublication { parent_capture_id, ... })` 注册派生裁片票；
   - 比较令牌改用 `ObserveToken::from_zoom_crop(&obs, request, &zoom)`。

---

## 4. `scripts/check_architecture.py` 与 `THIRD_PARTY_MANIFEST.md` 登记建议（`WU-0.1` 执行）

### 4.1 `scripts/check_architecture.py` 棘轮
`WU-2.1` 全部触及与新增文件生产代码均为 **0 处裸 `.unwrap()`**（全仓基线维持 `283`，无任何新增）。建议在 `RATCHET_TOUCHED_ZERO` 追加：
- `"src/frame.rs"`
- `"src/host/observation.rs"`
- `"crates/cua-vision/src/lib.rs"`
- `"crates/cua-vision/src/capture_registry.rs"`
- `"crates/cua-vision/src/observation_revision.rs"`
- `"crates/cua-vision/src/perception_client.rs"`
- `"crates/cua-vision/src/perception_client/containment.rs"`
- `"crates/cua-vision/src/tiling.rs"`
- `"crates/cua-vision/src/visual_contract.rs"`

### 4.2 `THIRD_PARTY_MANIFEST.md` 来源条目
| 组件 / 目录 | 上游来源与固定提交 | 原始许可 | 交付形态 |
|---|---|---|---|
| `crates/cua-vision/src/{capture_registry,perception_client,visual_contract}.rs` | `donors/cua` (`b3a4fcebd8f089a362d06e4df4e1a5db95491189`) | MIT | 主 workspace 库 crate |
| `crates/cua-vision/src/observation_revision.rs` | `donors/open-computer-use` (`bb825fd7fcd4aaf8306aea0d06b3472d7e0adc4b`) | MIT / Apache-2.0 | 主 workspace 库 crate |
| `workers/cua-perception/` | `donors/cua/libs/cua-driver/rust/crates/cua-perception` (`b3a4fcebd8f089a362d06e4df4e1a5db95491189`) | MIT（进程代码） | 独立外置子进程 |
| `model-packs/artifacts.lock.json` & `workers/omniparser-v3/` | `microsoft/OmniParser-v2.0` (`f55d0750e5b94db2125ef0b45b0fa4a85ddc59b4`) + PaddleOCR PP-OCRv5 + ORT 1.26.0 | `icon_detect` AGPL-3.0-only；`icon_detect_v3` MIT；`icon_caption` MIT；PP-OCRv5 Apache-2.0；ORT MIT | 独立分列可选模型包（不捆绑主包） |

---

## 5. 合流后门禁验收命令

```bash
cargo clippy --manifest-path crates/cua-vision/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path crates/cua-vision/Cargo.toml
cargo clippy --manifest-path workers/cua-perception/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path workers/cua-perception/Cargo.toml
cargo test --locked --lib frame
cargo test --locked --no-default-features --lib
cargo test --locked --test wu21_same_frame_pool
PYTHONDONTWRITEBYTECODE=1 python -m unittest discover -s workers/omniparser-v3 -p "test_*.py" -v
PYTHONDONTWRITEBYTECODE=1 python scripts/check_architecture.py . --check-ratchet --diff-base 83eb2ae
```
