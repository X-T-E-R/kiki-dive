# WU-1.2 Ego Browser Live & Regression Entry Points

- **Offline deterministic regressions** (mock runner + real compiled helper exe + Node `.mjs` semantics):
  ```bash
  cargo test --manifest-path crates/cua-browser/Cargo.toml
  ```
- **Windows live `ego-browser` isolated matrix** (`rcua-<uuid>` Space + `about:blank` synthetic DOM only; never touches user Spaces/profiles/cache):
  ```bash
  cargo test --manifest-path crates/cua-browser/Cargo.toml --test ego_live -- --ignored --nocapture --test-threads=1
  ```
  or via PowerShell wrapper:
  ```powershell
  pwsh scripts/wu-1.2/ego/live.ps1
  ```
- **Captured evidence artifacts**: `evidence/wu-1.2/ego/`
  - `native_baseline_shot.png` & `native_baseline_report.json`
  - `driver_live_shot.png` & `driver_live_report.json`
  - `delay_interrupt_report.json`
