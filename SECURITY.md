# Security Policy

## Reporting a vulnerability

If you discover a security issue in DeskDive (for example, credential leakage in logs/diagnostics, bypass of step confirmation when the user has turned it on, unintended input injection during paused/terminated states, or overlay spoofing), please report it privately via GitHub Security Advisories on `https://github.com/lymvista/DeskDive/security/advisories/new` instead of opening a public issue.

## Security model and boundaries

DeskDive is a desktop automation tool that observes the screen and injects mouse/keyboard input under user supervision:
- **Credentials**: API keys are loaded strictly from process environment variables or `~/.config/deskdive/env` and are redacted from debug output, logs, and diagnostics. Never place literal secrets in TOML config files.
- **Direct execution by default**: In the default `standard` mode every action a connected model or agent requests runs without approval. Connect only models and agents you trust with your desktop.
- **Emergency stop**: Pressing `Escape` twice or clicking `Stop` locks the session (`Terminated`) and releases held synthetic inputs. With `auto_yield` turned on, physical mouse movement over the deadband or keystrokes outside DeskDive also move a running session to `Paused`.
- **Step confirmation (opt-in)**: With `execution_mode = "step_confirm"`, each action freezes in `Reviewing`, releases held inputs, and requires an explicit desktop click on `Confirm` before the deadline. Timeouts always discard the proposal cleanly. When the active overlay does not support local confirmation (for example, headless or non-confirming overlays), actions fail immediately without entering `Reviewing` or applying input.
- **No remote confirmation**: MCP tools and remote model responses cannot confirm, bypass, or clear a `Reviewing` gate.

## Official distribution channels

Official DeskDive binaries, install scripts, and `SHA256SUMS` are published only from `https://github.com/lymvista/DeskDive` (GitHub Releases and `main`) and indexed at `https://lymvista.github.io/DeskDive/`. Third-party download websites and community-maintained packages are unaffiliated; verify downloaded archives against the release `SHA256SUMS` on GitHub Releases before running them.

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/) (for Windows release binaries built via GitHub Actions).

### Roles and responsibilities

- **Committers and Reviewers**: `@lymvista` (all external pull requests are reviewed before merge).
- **Approvers**: `@lymvista` (every release signing request requires manual approval).

All signing and source repository accounts require multi-factor authentication (MFA). Only release artifacts built directly from public source in this repository via GitHub Actions (`.github/workflows/release.yml`) are submitted for signing.

### Privacy policy

This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.

In practice, DeskDive sends screenshots, audio, or text prompts strictly to the model endpoints explicitly configured by the user (local loopback/LAN servers or user-configured API providers). DeskDive collects no analytics, telemetry, or crash reports of its own.

