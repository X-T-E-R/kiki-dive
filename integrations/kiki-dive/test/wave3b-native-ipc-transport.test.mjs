import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { getEventListeners } from 'node:events';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { mkdtemp, readdir, readFile, rm, unlink, writeFile } from 'node:fs/promises';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import readline from 'node:readline';
import test from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

import {
  MAX_RESPONSE_BYTES,
  createFrameAccumulator,
  createNativeDeviceIpcTransport,
  decodeMsgPack,
  encodeMsgPack,
  frameMsgPack,
  readDeviceRuntimeDiscovery,
  redactIpcDiagnostic,
  resolveDeviceRuntimeFilePath,
} from '../lib/device-ipc-transport.mjs';
import {
  DEVICE_IPC_PROTOCOL_VERSION,
  DeviceIpcError,
  createDeviceRuntimeAdapter,
  decodeUuid,
  encodeActionStepsToRust,
  toRustCoordinateMode,
  toRustMediaKind,
} from '../lib/device-runtime-adapter.mjs';
import { createDiveService } from '../lib/dive-service.mjs';
import {
  applyGridOverlayToPng,
  createSyntheticSurfacePng,
  decodePngToRgba,
  parsePngDimensions,
} from '../lib/png-utils.mjs';
import { resolveCuaProviderBusDir } from '../lib/provider-bus.mjs';
import { writeProviderLeaseAtomically } from './loopback-provider.mjs';
import { createDiveSlotHandlers } from '../lib/slots.mjs';
import { createInputRouter } from '../preview/input-router.mjs';
import { createScreenSession } from '../preview/screen-session.mjs';
import { bytesToHex, hexToBytes } from '../preview/wire-v2.mjs';

const PLUGIN_ROOT = fileURLToPath(new URL('../', import.meta.url));
const REPO_ROOT = process.env.KIKI_DIVE_TEST_RUST_ROOT || path.resolve(PLUGIN_ROOT, '../..');
const RUST_FIXTURES_DIR = path.resolve(REPO_ROOT, 'crates/cua-devices/fixtures');
const RUST_GOLDEN_HEADER_HEX = '4b44020300030020000000070000000300000400000000000000000000bc614e';

// Valid 1x1 PNG bytes for fault-injection frame payloads
const PNG_1X1_BYTES = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO7+X8sAAAAASUVORK5CYII=',
  'base64',
);

// Real Rust cross-process harness source compiled out-of-tree against this worktree's
// `crates/cua-devices` + `deskdive::desktop::FakeDesktop` (zero modifications inside repo).
const RUST_HARNESS_RS = String.raw`
use cua_devices::*;
use deskdive::desktop::{FakeDesktop, FocusCandidate, MonitorInfo, Rect};
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).expect("mode or endpoint arg required");

    if mode == "read" {
        let mut buf = Vec::new();
        io::stdin().read_to_end(&mut buf).unwrap();
        match rmp_serde::from_slice::<DeviceIpcWireRequest>(&buf) {
            Ok(w) => println!("{}", serde_json::to_string(&w).unwrap()),
            Err(e) => println!("{}", serde_json::json!({ "error": e.to_string() })),
        }
        return;
    }

    if mode == "scalar" {
        let mut buf = Vec::new();
        io::stdin().read_to_end(&mut buf).unwrap();
        let v = rmp_serde::from_slice::<(u64, i64, f32, Vec<i32>, Option<String>, String)>(&buf).unwrap();
        assert_eq!(
            v,
            (
                u64::MAX,
                i64::MIN,
                1.5f32,
                vec![-2147483648, 0, 2147483647],
                None,
                "跨端".to_string()
            )
        );
        io::stdout().write_all(&rmp_serde::to_vec_named(&v).unwrap()).unwrap();
        return;
    }

    if mode == "bounds" {
        let mut buf = Vec::new();
        io::stdin().read_to_end(&mut buf).unwrap();
        let v = rmp_serde::from_slice::<(Vec<u64>, Vec<i64>)>(&buf).unwrap();
        assert_eq!(
            v.0,
            vec![
                4_294_967_296u64,
                9_007_199_254_740_991u64,
                9_007_199_254_740_992u64,
                u64::MAX,
            ]
        );
        assert_eq!(
            v.1,
            vec![
                -2_147_483_649i64,
                -9_007_199_254_740_991i64,
                -9_007_199_254_740_992i64,
                i64::MIN,
            ]
        );
        io::stdout().write_all(&rmp_serde::to_vec_named(&v).unwrap()).unwrap();
        return;
    }

    if mode == "scalar_f64" {
        let mut buf = Vec::new();
        io::stdin().read_to_end(&mut buf).unwrap();
        let v = rmp_serde::from_slice::<f64>(&buf).unwrap();
        assert!(
            v == 0.0 && v.is_sign_negative(),
            "expected -0.0, got {v}"
        );
        io::stdout().write_all(&rmp_serde::to_vec_named(&v).unwrap()).unwrap();
        return;
    }

    let endpoint = PathBuf::from(mode);
    let host_token = args.get(2).cloned().unwrap_or_else(|| "isolated-test-token".to_string());
    let two_monitors = args.get(3).map(|s| s == "two").unwrap_or(false);

    let fake = if two_monitors {
        Arc::new(
            FakeDesktop::with_monitors(vec![
                MonitorInfo {
                    id: "primary".into(),
                    bounds: Rect { x: 0, y: 0, width: 1280, height: 720 },
                    scale_factor: 1.0,
                    primary: true,
                    work_area: None,
                },
                MonitorInfo {
                    id: "secondary".into(),
                    bounds: Rect { x: 1280, y: 0, width: 800, height: 600 },
                    scale_factor: 1.0,
                    primary: false,
                    work_area: None,
                },
            ])
            .unwrap(),
        )
    } else {
        Arc::new(FakeDesktop::new())
    };
    fake.set_windows(Some(vec![FocusCandidate {
        id: "0x1234".into(),
        title: "DemoWin".into(),
        app: Some("demo.exe".into()),
        class: None,
    }]));

    let rt = DeviceRuntime::new_in_memory();
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    let cancel = CancellationToken::new();
    let svc = DeviceIpcServer::new(endpoint, Arc::clone(&rt), cancel.clone())
        .with_host_control_token(host_token);
    let task = svc.spawn().unwrap();

    let snap0 = rt.snapshot(&CatalogScope::default());
    let binding0 = rt.current_binding("local:primary").unwrap();
    println!(
        "{}",
        serde_json::json!({
            "ready": true,
            "pid": std::process::id(),
            "runtime_instance": snap0.runtime_instance.to_string(),
            "binding": binding0,
            "targets": snap0.records.iter().map(|r| r.key.clone()).collect::<Vec<_>>()
        })
    );
    io::stdout().flush().unwrap();

    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let cmd = match line {
            Ok(l) => l.trim().to_string(),
            Err(_) => break,
        };
        match cmd.as_str() {
            "state" => {
                let snap = rt.snapshot(&CatalogScope::default());
                let primary_rec = snap.records.iter().find(|r| r.key == "local:primary");
                println!(
                    "{}",
                    serde_json::json!({
                        "n": fake.recorded().len(),
                        "calls": fake.recorded(),
                        "held_buttons": fake.held_buttons(),
                        "held_keys": fake.held_keys(),
                        "subscribers_primary": rt.screen_hub().subscriber_count("local:primary"),
                        "subscribers_mon1": rt.screen_hub().subscriber_count("local:monitor-1"),
                        "obs_primary": rt.latest_writer_observation_id("local:primary"),
                        "latched": rt.arbiter().is_emergency_latched(),
                        "has_active_gesture": rt.arbiter().has_active_human_gesture(&PhysicalDomainKey::Local),
                        "selected": snap.selected,
                        "control_primary": primary_rec.map(|r| &r.control)
                    })
                );
                io::stdout().flush().unwrap();
            }
            "soft_takeover" => {
                let _ = rt
                    .takeover(
                        "local:primary",
                        ActorOrigin::Human,
                        ControlKind::Soft,
                        "human",
                        Some("human_soft_move".to_string()),
                    )
                    .await
                    .unwrap();
                println!("{}", serde_json::json!({ "ok": true, "cmd": "soft_takeover" }));
                io::stdout().flush().unwrap();
            }
            "manual_lock" => {
                let _ = rt
                    .takeover(
                        "local:primary",
                        ActorOrigin::Human,
                        ControlKind::ManualLock,
                        "human",
                        Some("human_manual_lock".to_string()),
                    )
                    .await
                    .unwrap();
                println!("{}", serde_json::json!({ "ok": true, "cmd": "manual_lock" }));
                io::stdout().flush().unwrap();
            }
            "enable_last_actor_wins" => {
                let st = rt.set_control_policy(
                    "local:primary",
                    ControlPolicy {
                        auto_yield: false,
                        deadband_px: 48,
                        last_actor_wins: true,
                    },
                );
                println!("{}", serde_json::json!({ "ok": true, "cmd": "enable_last_actor_wins", "control": st }));
                io::stdout().flush().unwrap();
            }
            "release_takeover" => {
                let _ = rt
                    .release_takeover("local:primary", ActorOrigin::Human, None)
                    .await
                    .unwrap();
                println!("{}", serde_json::json!({ "ok": true, "cmd": "release_takeover" }));
                io::stdout().flush().unwrap();
            }
            "estop" => {
                let _ = rt.emergency_stop("external_estop").await;
                println!("{}", serde_json::json!({ "ok": true, "cmd": "estop" }));
                io::stdout().flush().unwrap();
            }
            "unlatch" => {
                let _ = rt.clear_emergency_stop(ActorOrigin::Human).unwrap();
                println!("{}", serde_json::json!({ "ok": true, "cmd": "unlatch" }));
                io::stdout().flush().unwrap();
            }
            "preset_policy" => {
                let st = rt.set_control_policy(
                    "local:primary",
                    ControlPolicy {
                        auto_yield: true,
                        deadband_px: 81,
                        last_actor_wins: false,
                    },
                );
                println!("{}", serde_json::json!({ "ok": true, "cmd": "preset_policy", "control": st }));
                io::stdout().flush().unwrap();
            }
            other if other.starts_with("consume_cred ") => {
                let rest = other.trim_start_matches("consume_cred ").trim();
                let (cred_ref, expected) = rest.split_once(' ').unwrap_or((rest, ""));
                match rt.consume_credential_ref(cred_ref) {
                    Ok(secret) => {
                        println!(
                            "{}",
                            serde_json::json!({
                                "ok": true,
                                "cmd": "consume_cred",
                                "matched": secret.as_str() == expected,
                                "len": secret.len()
                            })
                        );
                    }
                    Err(e) => {
                        println!(
                            "{}",
                            serde_json::json!({
                                "ok": false,
                                "cmd": "consume_cred",
                                "code": e.code(),
                                "message": e.to_string()
                            })
                        );
                    }
                }
                io::stdout().flush().unwrap();
            }
            "quit" | "" => break,
            _ => break,
        }
    }

    cancel.cancel();
    let _ = task.await;
}
`;

let cachedHarnessBin = null;

function ensureRealRustHarness() {
  if (cachedHarnessBin && existsSync(cachedHarnessBin)) {
    return cachedHarnessBin;
  }
  const hasher = createHash('sha256')
    .update(RUST_HARNESS_RS)
    .update(REPO_ROOT);
  for (const rel of [
    'Cargo.lock',
    'crates/cua-contract/src/arbiter.rs',
    'crates/cua-devices/Cargo.toml',
    'crates/cua-devices/src/credentials.rs',
    'crates/cua-devices/src/ipc.rs',
    'crates/cua-devices/src/runtime.rs',
    'crates/cua-devices/src/model.rs',
    'crates/cua-devices/src/adapter.rs',
    'crates/cua-devices/src/adapters/mod.rs',
    'crates/cua-devices/src/stream.rs',
    'src/frame.rs',
  ]) {
    const abs = path.join(REPO_ROOT, rel);
    if (existsSync(abs)) {
      hasher.update(rel).update(readFileSync(abs));
    }
  }
  const hash = hasher.digest('hex').slice(0, 16);

  const cacheDir = path.join(os.tmpdir(), `kiki-dive-w3b-rust-harness-${hash}`);
  const targetDir = path.join(os.tmpdir(), 'kiki-dive-w3b-rust-target');
  mkdirSync(cacheDir, { recursive: true });
  mkdirSync(targetDir, { recursive: true });

  const binPath = path.join(cacheDir, process.platform === 'win32' ? 'harness.exe' : 'harness');
  if (existsSync(binPath)) {
    cachedHarnessBin = binPath;
    return binPath;
  }

  const srcPath = path.join(cacheDir, 'harness.rs');
  writeFileSync(srcPath, RUST_HARNESS_RS, 'utf8');

  const env = {
    ...process.env,
    CARGO_TARGET_DIR: targetDir,
  };
  const cargoOut = execFileSync(
    'cargo',
    ['build', '--locked', '--offline', '-p', 'cua-devices', '--message-format=json'],
    {
      cwd: REPO_ROOT,
      env,
      windowsHide: true,
      encoding: 'utf8',
      maxBuffer: 32 * 1024 * 1024,
    },
  );

  const wanted = new Set([
    'cua_devices',
    'cua_contract',
    'deskdive',
    'cua_screen_wire',
    'rmp_serde',
    'serde',
    'serde_json',
    'uuid',
    'tokio',
    'tokio_util',
    'futures',
  ]);
  const externs = new Map();
  const depDirs = new Set();

  for (const line of cargoOut.split(/\r?\n/)) {
    if (!line.trim()) continue;
    let row;
    try {
      row = JSON.parse(line);
    } catch {
      continue;
    }
    if (!Array.isArray(row.filenames) || row.filenames.length === 0) continue;
    const f = row.filenames[0];
    depDirs.add(path.dirname(f));
    const name = row.target?.name;
    if (name && wanted.has(name) && f.endsWith('.rlib')) {
      externs.set(name, f);
    }
  }

  const rustcArgs = ['--edition=2024', srcPath, '-o', binPath];
  for (const [name, file] of externs.entries()) {
    rustcArgs.push('--extern', `${name}=${file}`);
  }
  for (const dir of depDirs) {
    rustcArgs.push('-L', `dependency=${dir}`);
  }
  execFileSync('rustc', rustcArgs, {
    cwd: REPO_ROOT,
    env,
    windowsHide: true,
    encoding: 'utf8',
  });

  cachedHarnessBin = binPath;
  return binPath;
}

function makeUniqueEndpoint(tmpDir, label = 'ipc') {
  const id = randomUUID().slice(0, 12);
  if (process.platform === 'win32') {
    return `\\\\.\\pipe\\kiki-dive-w3b-${label}-${id}`;
  }
  return path.join(tmpDir, `kiki-dive-w3b-${label}-${id}.sock`);
}

async function writeRuntimeDiscoveryFile(runtimeFile, {
  endpoint,
  runtimeInstance,
  hostToken = null,
  pid = process.pid,
} = {}) {
  const payload = {
    schema_version: 1,
    protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
    endpoint,
    runtime_instance: runtimeInstance,
    pid,
    ...(hostToken ? { host_token: hostToken } : {}),
  };
  await writeFile(runtimeFile, JSON.stringify(payload, null, 2), 'utf8');
  return payload;
}

async function startRealRustDeviceServer({ endpoint, hostToken = 'isolated-host-tok', twoMonitors = false }) {
  const binPath = ensureRealRustHarness();
  const child = spawn(binPath, [endpoint, hostToken, twoMonitors ? 'two' : 'one'], {
    cwd: REPO_ROOT,
    stdio: ['pipe', 'pipe', 'pipe'],
    windowsHide: true,
  });

  let stderr = '';
  child.stderr.on('data', (d) => { stderr += d.toString(); });

  const rl = readline.createInterface({ input: child.stdout });
  const lineQueue = [];
  const waiters = [];
  rl.on('line', (line) => {
    if (waiters.length > 0) {
      const resolve = waiters.shift();
      resolve(line);
    } else {
      lineQueue.push(line);
    }
  });

  const nextLine = () => {
    if (lineQueue.length > 0) return Promise.resolve(lineQueue.shift());
    return new Promise((resolve, reject) => {
      const onExit = (code) => {
        reject(new Error(`Real Rust DeviceIpcServer exited early (code=${code}, stderr=${stderr})`));
      };
      child.once('exit', onExit);
      waiters.push((line) => {
        child.off('exit', onExit);
        resolve(line);
      });
    });
  };

  const boot = JSON.parse(await nextLine());
  assert.equal(boot.ready, true);

  let closed = false;
  return {
    boot,
    pid: boot.pid,
    runtimeInstance: boot.runtime_instance,
    binding: boot.binding,
    targets: boot.targets,
    async cmd(name) {
      child.stdin.write(`${name}\n`);
      return JSON.parse(await nextLine());
    },
    async state() {
      return this.cmd('state');
    },
    async close() {
      if (closed) return;
      closed = true;
      try { child.stdin.write('quit\n'); } catch {}
      try { child.stdin.end(); } catch {}
      await new Promise((resolve) => {
        const timer = setTimeout(() => {
          try { child.kill(); } catch {}
          resolve();
        }, 3000);
        timer.unref?.();
        child.once('exit', () => {
          clearTimeout(timer);
          resolve();
        });
      });
      rl.close();
    },
  };
}

/**
 * Transparent byte-level TCP/Pipe proxy used ONLY to inject deterministic
 * delay (B12 slow snapshot) or drop-once fault (B02 transient disconnect)
 * in front of a REAL Rust DeviceIpcServer.
 */
async function startTransparentPipeProxy(listenEndpoint, targetEndpoint, {
  delayMs = () => 0,
  shouldDropOnce = () => false,
  onClientFrame = null,
} = {}) {
  const sockets = new Set();
  const server = net.createServer((client) => {
    sockets.add(client);
    client.on('close', () => sockets.delete(client));
    client.on('error', () => {});

    if (typeof onClientFrame === 'function') {
      const acc = createFrameAccumulator();
      client.on('data', (chunk) => {
        try {
          for (const frame of acc.push(chunk)) {
            onClientFrame(decodeMsgPack(frame));
          }
        } catch {
          // Observational tap must never interfere with transparent byte forwarding.
        }
      });
    }

    if (shouldDropOnce()) {
      client.once('data', () => {
        client.destroy();
      });
      return;
    }

    const delay = Number(delayMs()) || 0;
    const connectUpstream = () => {
      if (client.destroyed) return;
      const upstream = net.createConnection(targetEndpoint);
      sockets.add(upstream);
      upstream.on('close', () => {
        sockets.delete(upstream);
        if (!client.destroyed) client.end();
      });
      upstream.on('error', () => {
        if (!client.destroyed) client.destroy();
      });
      client.on('close', () => {
        if (!upstream.destroyed) upstream.destroy();
      });
      client.pipe(upstream);
      upstream.pipe(client);
    };

    if (delay > 0) {
      client.pause();
      const timer = setTimeout(() => {
        if (!client.destroyed) {
          connectUpstream();
          client.resume();
        }
      }, delay);
      timer.unref?.();
    } else {
      connectUpstream();
    }
  });

  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(listenEndpoint, () => resolve());
  });

  return {
    async close() {
      for (const s of sockets) {
        try { s.destroy(); } catch {}
      }
      await new Promise((resolve) => server.close(() => resolve()));
    },
  };
}

/**
 * Minimal raw fault-injection pipe server used ONLY for byte-level wire faults
 * (truncated post-send responses, upstream 401/500 secret-echo redaction,
 * pre-Ready EOF, unexpected post-Ready EOF, corrupt grid PNG, AbortSignal socket drop).
 * Never used as protocol-compatibility proof against Rust.
 */
async function startFaultInjectionServer(endpoint, onRequest) {
  const activeSockets = new Set();
  const server = net.createServer((socket) => {
    activeSockets.add(socket);
    const acc = createFrameAccumulator({ maxBytes: 1024 * 1024 });
    let handled = false;
    socket.on('close', () => activeSockets.delete(socket));
    socket.on('error', () => {});
    socket.on('data', async (chunk) => {
      if (handled) return;
      let frames;
      try {
        frames = acc.push(chunk);
      } catch {
        socket.destroy();
        return;
      }
      if (frames.length === 0) return;
      handled = true;
      const reqEnvelope = decodeMsgPack(frames[0]);
      try {
        const res = await onRequest(reqEnvelope, {
          socket,
          sendFrame(payloadObj) {
            if (!socket.destroyed) socket.write(frameMsgPack(payloadObj));
          },
          end() {
            if (!socket.destroyed) socket.end();
          },
        });
        if (res !== undefined && !socket.destroyed) {
          socket.write(frameMsgPack(res));
          socket.end();
        }
      } catch (err) {
        if (!socket.destroyed) {
          socket.write(frameMsgPack({
            type: 'error',
            payload: { code: 'fault_server_error', message: err?.message || String(err) },
          }));
          socket.end();
        }
      }
    });
  });

  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(endpoint, () => resolve());
  });

  return {
    get activeConnections() {
      return activeSockets.size;
    },
    async close() {
      for (const s of activeSockets) {
        try { s.destroy(); } catch {}
      }
      await new Promise((resolve) => server.close(() => resolve()));
    },
  };
}

async function loadRustFixture(name) {
  const raw = await readFile(path.join(RUST_FIXTURES_DIR, name), 'utf8');
  return JSON.parse(raw);
}

test('W3B-01: cross-language byte-level interop with real Rust rmp_serde + framing coalesced/split/malformed guards + 16B binary UUID DTO boundary', async () => {
  const binPath = ensureRealRustHarness();

  // 1. Cross-language round-trip: JS encodeMsgPack -> REAL Rust rmp_serde::from_slice -> Rust rmp_serde::to_vec_named -> JS decodeMsgPack
  const scalarTuple = [
    18446744073709551615n, // u64::MAX
    -9223372036854775808n, // i64::MIN
    1.5,
    [-2147483648, 0, 2147483647],
    null,
    '跨端',
  ];
  const jsEncodedScalars = encodeMsgPack(scalarTuple);
  const rustRoundTripBytes = execFileSync(binPath, ['scalar'], {
    input: Buffer.from(jsEncodedScalars),
    cwd: REPO_ROOT,
    windowsHide: true,
  });
  const decodedFromRust = decodeMsgPack(new Uint8Array(rustRoundTripBytes));
  assert.deepEqual(decodedFromRust, scalarTuple);

  // 2. Full 16-step ActionEnvelope produced by REAL encodeActionStepsToRust -> parsed by REAL Rust rmp_serde::from_slice::<DeviceIpcWireRequest>
  const instUuid = randomUUID();
  const sampleBinding = {
    key: 'local:primary',
    runtime_instance: instUuid,
    connection_generation: 1,
    geometry_rev: 1,
  };
  const encodedSteps = encodeActionStepsToRust([
    { kind: 'click', x: 123.5, y: 456.25, button: 'left', count: 1 },
    { kind: 'move', x: 500, y: 500 },
    { kind: 'mouse_down', x: 10, y: 20, button: 'left' },
    { kind: 'mouse_up', x: 10, y: 20, button: 'left' },
    { kind: 'drag', startX: 10, startY: 10, endX: 90, endY: 90, button: 'left', durationMs: 120 },
    { kind: 'scroll', deltaX: -3, deltaY: -120 },
    { kind: 'type', text: '你好 Rust 🦀', submit: false },
    { kind: 'key', keys: ['Control', 'c'] },
    { kind: 'hold_key', key: 'Shift', durationMs: 80 },
    { kind: 'long_press', x: 200, y: 200, durationMs: 600 },
    { kind: 'swipe', startX: 100, startY: 100, endX: 100, endY: 500, durationMs: 250 },
    { kind: 'wait', durationMs: 50 },
    { kind: 'release_all' },
    { kind: 'key_down', key: 'a' },
    { kind: 'key_up', key: 'a' },
    { kind: 'click', x: 300, y: 300, button: 'right', count: 2 },
  ], { coordinateMode: 'normalized_1000', logicalSize: { width: 1280, height: 720 } });
  assert.equal(encodedSteps.error, undefined);
  assert.equal(encodedSteps.steps.length, 16);

  const fullActWire = {
    protocol_version: 1,
    host_token: null,
    request: {
      op: 'act',
      actor_origin: 'agent',
      envelope: {
        binding: sampleBinding,
        lease_epoch: 0,
        owner_id: 'kiki-dive',
        frame_ref: {
          binding: sampleBinding,
          observation_id: 7,
          source_seq: 1,
          captured_at_ms: 1730000000000,
          passive: false,
          transform: {
            source_px: [1280, 720],
            delivered_px: [1280, 720],
            content_rect: { x: 0, y: 0, width: 1280, height: 720 },
            crop_bounds: { x: 100, y: 50, width: 400, height: 300 },
            rotation: 0,
          },
        },
        call_id: 'interop-16-steps',
        coordinate_mode: toRustCoordinateMode('normalized_1000'),
        steps: encodedSteps.steps,
        observe_after: false,
        override_human_takeover: true,
      },
    },
  };
  const rustParsedJson = execFileSync(binPath, ['read'], {
    input: Buffer.from(encodeMsgPack(fullActWire)),
    cwd: REPO_ROOT,
    windowsHide: true,
    encoding: 'utf8',
  });
  const rustParsed = JSON.parse(rustParsedJson);
  assert.equal(rustParsed.error, undefined, `Rust rejected JS ActionEnvelope: ${rustParsedJson}`);
  assert.equal(rustParsed.request.op, 'act');
  assert.equal(rustParsed.request.envelope.steps.length, 16);

  // 3. Framing: single push with TWO complete coalesced frames + 1-byte split reassembly
  const f1 = frameMsgPack({ seq: 1, msg: 'first' });
  const f2 = frameMsgPack({ seq: 2, msg: 'second' });
  const coalesced = Buffer.concat([Buffer.from(f1), Buffer.from(f2)]);
  const accCoalesced = createFrameAccumulator({ maxBytes: MAX_RESPONSE_BYTES });
  const outTwo = accCoalesced.push(coalesced);
  assert.equal(outTwo.length, 2, 'Single push of two complete frames MUST yield both frames');
  assert.deepEqual(decodeMsgPack(outTwo[0]), { seq: 1, msg: 'first' });
  assert.deepEqual(decodeMsgPack(outTwo[1]), { seq: 2, msg: 'second' });

  const accSplit = createFrameAccumulator({ maxBytes: MAX_RESPONSE_BYTES });
  const splitOut = [];
  for (let i = 0; i < coalesced.length; i += 1) {
    splitOut.push(...accSplit.push(coalesced.subarray(i, i + 1)));
  }
  assert.equal(splitOut.length, 2);
  assert.deepEqual(decodeMsgPack(splitOut[1]), { seq: 2, msg: 'second' });

  // 4. Malformed frame / MsgPack rejection
  assert.throws(() => createFrameAccumulator({ maxBytes: 64 }).push(Buffer.from([0, 0, 0, 0])), /zero-length/i);
  assert.throws(() => createFrameAccumulator({ maxBytes: 16 }).push(Buffer.from([0, 0, 0, 32, 1, 2])), /exceeds limit/i);
  assert.throws(() => decodeMsgPack(new Uint8Array([0xc1])), /reserved/i);
  assert.throws(() => decodeMsgPack(new Uint8Array([0x01, 0x02])), /trailing/i);
  assert.throws(() => decodeMsgPack(new Uint8Array([0xa2, 0xff, 0xfe])), /UTF-8/i);

  // 5. 16-byte binary UUID decoding at DTO boundary (without touching arbitrary binary media)
  const uuidBytes = new Uint8Array([
    0x7c, 0x3b, 0x1a, 0x20, 0x99, 0x41, 0x4e, 0x77,
    0xa0, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde,
  ]);
  assert.equal(decodeUuid(uuidBytes), '7c3b1a20-9941-4e77-a012-3456789abcde');
  assert.equal(decodeUuid('7c3b1a20-9941-4e77-a012-3456789abcde'), '7c3b1a20-9941-4e77-a012-3456789abcde');
  assert.equal(toRustCoordinateMode('normalized_1000'), 'normalized1000');
  assert.equal(toRustMediaKind('jpeg'), 'jpeg');

  // 6. All 9 Rust Golden Fixtures round-trip cleanly
  for (const name of [
    'handshake_ack.json',
    'snapshot_l0.json',
    'watch_events.json',
    'lifecycle_receipts.json',
    'action_receipts.json',
    'control_transitions.json',
    'error_protocol_version_mismatch.json',
    'screen_v2_header_32b.json',
    'compact_six_tools_schema.json',
  ]) {
    const fixture = await loadRustFixture(name);
    assert.deepEqual(decodeMsgPack(encodeMsgPack(fixture)), fixture, `Fixture mismatch: ${name}`);
  }
});

test('W3B-02: verbatim entry.mjs against REAL Rust DeviceIpcServer (B01 cold+hot-swap, B03 policy/takeover/strict, B04 guards, B07 zoom/zoomRelative, B08 2-target stream+cleanup, B09 keyboard, B11 settle/obs+1/overlay/pin)', async (t) => {
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'kiki-dive-w3b-real-'));
  t.after(async () => { await rm(tmpDir, { recursive: true, force: true }).catch(() => {}); });

  const runtimeFile = path.join(tmpDir, 'device-ipc.runtime.json');
  const ep1Direct = makeUniqueEndpoint(tmpDir, 'rust1-direct');
  const ep1 = makeUniqueEndpoint(tmpDir, 'rust1');
  const tok1 = 'real-rust-tok-1';

  // Import verbatim entry.mjs fresh (cache-busted so singleton state is clean for this test)
  const entryUrl = `${pathToFileURL(path.join(PLUGIN_ROOT, 'entry.mjs')).href}?w3b02=${Date.now()}`;
  const entry = await import(entryUrl);
  const tools = new Map();
  entry.register({ registerTool: (def, fn) => tools.set(def.name, fn) });
  t.after(async () => { await entry.deactivate().catch(() => {}); });

  // B01a: Cold boot with missing runtime.json -> honest offline degradation
  await entry.activate({
    dataDir: tmpDir,
    settings: { deviceRuntimeFile: runtimeFile, deviceIpcEndpoint: '' },
  });
  const coldOffline = JSON.parse((await tools.get('dive_targets')({ action: 'list' }, {})).output);
  assert.equal(coldOffline.ok, true);
  assert.notEqual(coldOffline.driverBackend, 'cua-devices');

  // B01b: Start REAL Rust DeviceIpcServer #1 (2 monitors: local:primary 1280x720 + local:monitor-1 800x600)
  // fronted by a zero-modification transparent byte tap so B09 can independently verify wire host_token!
  const rust1 = await startRealRustDeviceServer({ endpoint: ep1Direct, hostToken: tok1, twoMonitors: true });
  t.after(async () => { await rust1.close(); });
  const observedClientWireReqs = [];
  const ep1Tap = await startTransparentPipeProxy(ep1, ep1Direct, {
    onClientFrame(wireReq) { observedClientWireReqs.push(wireReq); },
  });
  t.after(async () => { await ep1Tap.close(); });
  await writeRuntimeDiscoveryFile(runtimeFile, {
    endpoint: ep1,
    runtimeInstance: rust1.runtimeInstance,
    hostToken: tok1,
    pid: rust1.pid,
  });

  // B03-R2a: Preset Rust policy to true/81px; read-only state WITHOUT explicit plugin settings MUST NOT overwrite host policy!
  await rust1.cmd('preset_policy');
  const roState = await entry.handlePanelRequest('state', {}, {});
  assert.equal(roState.ok, true);
  assert.equal(
    roState.capabilities.transientCredentials,
    true,
    'transientCredentials MUST be true when real Rust handshake_ack advertises credentials.transient_ref.v1',
  );
  const rustAfterRoState = await rust1.state();
  assert.equal(rustAfterRoState.control_primary.policy.auto_yield, true, 'Read-only state without settings MUST NOT clobber host auto_yield');
  assert.equal(rustAfterRoState.control_primary.policy.deadband_px, 81, 'Read-only state without settings MUST NOT clobber host deadband_px');

  // Wave 3A+3B cross-end transient credential channel: real Named Pipe issue_credential_ref + one-time Rust consume + replay rejection!
  const credTransport = createNativeDeviceIpcTransport({ runtimeFile, env: {} });
  const credAdapter = createDeviceRuntimeAdapter({ transport: credTransport, clientName: 'kiki-dive' });
  t.after(() => { try { credAdapter.dispose(); } catch {} });
  await credAdapter.ensureHandshake();
  assert.equal(credAdapter.getNegotiatedCapabilities().transientCredentials, true);

  const realTransientSecret = 'Wave3CrossEnd-VncSecret!42';
  const issuedRaw = await credTransport.issueCredentialRef({
    target: 'vnc:10.0.0.5:5900',
    op: 'connect',
    purpose: 'vnc_connect',
    ttlMs: 60_000,
    secret: realTransientSecret,
  });
  assert.equal(typeof issuedRaw.credential_ref, 'string');
  assert.ok(issuedRaw.credential_ref.startsWith('cred_') && issuedRaw.credential_ref.length > 8, `Expected opaque cred_ ref, got: ${JSON.stringify(issuedRaw)}`);
  assert.ok(Number.isFinite(issuedRaw.expires_at_ms) && issuedRaw.expires_at_ms > Date.now(), `Expected future expires_at_ms, got: ${JSON.stringify(issuedRaw)}`);
  assert.equal(JSON.stringify(issuedRaw).includes(realTransientSecret), false, 'Plaintext secret MUST NOT appear in issue_credential_ref response');
  assert.equal(JSON.stringify(credAdapter.getStatus()).includes(realTransientSecret), false, 'Plaintext secret MUST NOT appear in adapter status/diagnostics');

  const firstConsume = await rust1.cmd(`consume_cred ${issuedRaw.credential_ref} ${realTransientSecret}`);
  assert.equal(firstConsume.ok, true, `First Rust consume_credential_ref MUST succeed: ${JSON.stringify(firstConsume)}`);
  assert.equal(firstConsume.matched, true, 'Rust CredentialVault MUST resolve the exact issued secret once');
  assert.equal(firstConsume.len, realTransientSecret.length);
  assert.equal(JSON.stringify(firstConsume).includes(realTransientSecret), false);

  const secondConsume = await rust1.cmd(`consume_cred ${issuedRaw.credential_ref} ${realTransientSecret}`);
  assert.equal(secondConsume.ok, false, 'Replaying a consumed credential_ref MUST be rejected by Rust server');
  assert.equal(secondConsume.code, 'invalid_request');
  assert.match(secondConsume.message, /not found|already consumed/i);

  const realAdapterSecret = 'Wave3CrossEnd-AdapterSecret!99';
  const adapterCredRef = await credAdapter.issueCredentialRef({
    target: 'vnc:10.0.0.5:5900',
    op: 'connect',
    purpose: 'vnc_connect',
    ttlMs: 60_000,
    secret: realAdapterSecret,
  });
  assert.ok(typeof adapterCredRef === 'string' && adapterCredRef.startsWith('cred_') && adapterCredRef.length > 8);
  assert.equal(adapterCredRef.includes(realAdapterSecret), false, 'Plaintext secret MUST NOT appear in adapter cred_ref');
  const adapterFirstConsume = await rust1.cmd(`consume_cred ${adapterCredRef} ${realAdapterSecret}`);
  assert.equal(adapterFirstConsume.ok, true);
  assert.equal(adapterFirstConsume.matched, true);
  const adapterSecondConsume = await rust1.cmd(`consume_cred ${adapterCredRef} ${realAdapterSecret}`);
  assert.equal(adapterSecondConsume.ok, false);
  assert.equal(adapterSecondConsume.code, 'invalid_request');

  for (const f of await readdir(tmpDir)) {
    const content = await readFile(path.join(tmpDir, f), 'utf8').catch(() => '');
    assert.equal(content.includes(realTransientSecret), false, `Plaintext transient secret leaked into ${f}`);
    assert.equal(content.includes(realAdapterSecret), false, `Plaintext adapter secret leaked into ${f}`);
  }

  // H6: Read-only state MUST NOT overwrite Rust host policy (remains 81); explicit setControlPolicy updates it to 72!
  const readOnlyState = await entry.handlePanelRequest('state', {}, {
    settings: {
      deviceRuntimeFile: runtimeFile,
      deviceIpcEndpoint: '',
      autoYield: true,
      takeoverThresholdPx: 72,
    },
  });
  assert.equal(readOnlyState.ok, true);
  assert.equal(
    readOnlyState.snapshot.records.find((r) => r.key === 'local:primary').control.policy.deadband_px,
    81,
    'Read-only state MUST NOT overwrite host deadband_px=81',
  );
  assert.equal((await rust1.state()).control_primary.policy.deadband_px, 81, 'Host policy must remain untouched after state query');

  // Explicit setControlPolicy syncs to Rust AND returns freshly synced snapshot immediately!
  const syncedState = await entry.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    autoYield: true,
    takeoverThresholdPx: 72,
  }, {
    settings: {
      deviceRuntimeFile: runtimeFile,
      deviceIpcEndpoint: '',
    },
  });
  assert.equal(syncedState.ok, true);
  const syncedPrimaryRec = syncedState.snapshot.records.find((r) => r.key === 'local:primary');
  assert.equal(syncedPrimaryRec.control.policy.auto_yield, true);
  assert.equal(syncedPrimaryRec.control.policy.deadband_px, 72, 'setControlPolicy response MUST reflect newly synced deadband_px=72');
  const rustStatePolicy = await rust1.state();
  assert.equal(rustStatePolicy.control_primary.policy.auto_yield, true, 'autoYield must sync to Rust');
  assert.equal(rustStatePolicy.control_primary.policy.deadband_px, 72, 'takeoverThresholdPx must sync to Rust deadband_px');

  // B03-R3a: External host changes policy back to 81 -> explicit setControlPolicy with SAME {autoYield:true, takeoverThresholdPx:72}
  // MUST NOT be skipped by a stale client cache; Rust & returned snapshot MUST both return to 72!
  await rust1.cmd('preset_policy');
  assert.equal((await rust1.state()).control_primary.policy.deadband_px, 81);
  const resyncedState = await entry.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    autoYield: true,
    takeoverThresholdPx: 72,
  }, {
    settings: {
      deviceRuntimeFile: runtimeFile,
      deviceIpcEndpoint: '',
    },
  });
  assert.equal(resyncedState.ok, true);
  assert.equal(
    resyncedState.snapshot.records.find((r) => r.key === 'local:primary').control.policy.deadband_px,
    72,
    'Re-syncing same settings after external host drift MUST update snapshot to 72',
  );
  assert.equal((await rust1.state()).control_primary.policy.deadband_px, 72, 'Re-syncing same settings after external host drift MUST write 72 to Rust');

  // B03-R3b: deadbandPx alias MUST be consumed by normalizeDiveSettings ({autoYield:true, deadbandPx:96} -> true/96; {deadbandPx:64} without autoYield:true -> false/0)
  const deadbandWithYield = await entry.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    autoYield: true,
    deadbandPx: 96,
  }, {
    settings: {
      deviceRuntimeFile: runtimeFile,
      deviceIpcEndpoint: '',
    },
  });
  assert.equal(deadbandWithYield.ok, true);
  assert.equal(deadbandWithYield.snapshot.records.find((r) => r.key === 'local:primary').control.policy.deadband_px, 96);
  assert.equal((await rust1.state()).control_primary.policy.deadband_px, 96, '{autoYield:true, deadbandPx:96} MUST sync 96px (not default 48px)');

  // F2: Partial policy update ({deadbandPx:64}) MUST preserve authoritative auto_yield:true and only update deadband_px!
  const deadbandOnly = await entry.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    deadbandPx: 64,
  }, {
    settings: {
      deviceRuntimeFile: runtimeFile,
      deviceIpcEndpoint: '',
    },
  });
  assert.equal(deadbandOnly.ok, true);
  const deadbandOnlyRec = deadbandOnly.snapshot.records.find((r) => r.key === 'local:primary');
  assert.equal(deadbandOnlyRec.control.policy.auto_yield, true, 'F2: partial {deadbandPx:64} MUST preserve authoritative auto_yield:true');
  assert.equal(deadbandOnlyRec.control.policy.deadband_px, 64, 'F2: partial {deadbandPx:64} MUST update deadband_px to 64');
  const rustAfterDeadbandOnly = await rust1.state();
  assert.equal(rustAfterDeadbandOnly.control_primary.policy.auto_yield, true);
  assert.equal(rustAfterDeadbandOnly.control_primary.policy.deadband_px, 64);

  // Explicit autoYield:false + deadbandPx:0 disables auto_yield
  const disableYield = await entry.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    autoYield: false,
    deadbandPx: 0,
  }, {
    settings: {
      deviceRuntimeFile: runtimeFile,
      deviceIpcEndpoint: '',
    },
  });
  assert.equal(disableYield.ok, true);
  assert.equal((await rust1.state()).control_primary.policy.auto_yield, false);
  assert.equal((await rust1.state()).control_primary.policy.deadband_px, 0);

  const list1 = JSON.parse((await tools.get('dive_targets')({ action: 'list' }, {})).output);
  assert.equal(list1.ok, true);
  assert.equal(list1.driverBackend, 'cua-devices');
  assert.equal(list1.runtimeInstance, rust1.runtimeInstance, '16B binary UUID MUST decode to canonical UUID string');
  assert.equal(list1.targets.length, 2, 'Two-monitor FakeDesktop must expose 2 real targets');
  assert.ok(list1.targets.some((x) => x.id === 'local:primary'));
  assert.ok(list1.targets.some((x) => x.id === 'local:monitor-1'));

  // Establish daemon #1's FIRST real observation on local:primary (internal Rust observation_id === 1!)
  // Save THIS exact 1st-frame screenshotId & observationId alias for true 1:1 cross-daemon B04 collision proof.
  const initObs = await tools.get('dive_observe')({ targetId: 'local:primary' }, {});
  assert.notEqual(initObs.isError, true, `Initial observe failed: ${initObs.output}`);
  assert.equal((await rust1.state()).obs_primary, 1, 'Daemon #1 initial observe MUST have internal Rust observation_id === 1');
  const initObsMeta = JSON.parse(
    Array.isArray(initObs.output)
      ? initObs.output.find((p) => p && p.type === 'text')?.text
      : initObs.output,
  );
  const daemon1FirstShotId = String(initObsMeta.screenshotId);
  const daemon1FirstObsAlias = initObsMeta.observationId;
  assert.ok(daemon1FirstShotId.endsWith(':local:primary:1'), `Daemon #1 first screenshotId must bind raw obs_id=1, got: ${daemon1FirstShotId}`);

  // B03b: Real human/soft takeover + explicit overrideHumanTakeover: false MUST reject (0 new Rust calls)
  await rust1.cmd('soft_takeover');
  const beforeSoft = (await rust1.state()).n;
  const softRejected = await tools.get('dive_act')({
    targetId: 'local:primary',
    overrideHumanTakeover: false,
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, {});
  assert.equal(softRejected.isError, true, 'Explicit overrideHumanTakeover:false MUST be rejected under soft takeover');
  assert.equal((await rust1.state()).n, beforeSoft, 'Rust FakeDesktop must execute 0 actions when rejected');

  // Symmetric positive: explicit overrideHumanTakeover: true succeeds on soft takeover!
  const softAllowed = await tools.get('dive_act')({
    targetId: 'local:primary',
    overrideHumanTakeover: true,
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, {});
  assert.notEqual(softAllowed.isError, true, `softAllowed failed: ${softAllowed.output}`);
  assert.ok((await rust1.state()).n > beforeSoft, 'Explicit overrideHumanTakeover:true must execute on Rust');
  await rust1.cmd('release_takeover');

  // B03c: operationMode='background_strict' MUST deny mutating local click while allowing wait
  const beforeStrict = (await rust1.state()).n;
  const strictDenied = await tools.get('dive_act')({
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, { settings: { operationMode: 'background_strict' } });
  assert.equal(strictDenied.isError, true);
  assert.equal(JSON.parse(strictDenied.output).code, 'background_strict_denied');
  assert.equal((await rust1.state()).n, beforeStrict);

  const strictWaitOk = await tools.get('dive_act')({
    targetId: 'local:primary',
    actions: [{ kind: 'wait', durationMs: 5 }],
    observeAfter: false,
  }, { settings: { operationMode: 'background_strict' } });
  assert.notEqual(strictWaitOk.isError, true);

  // B07: zoom normalized_1000 (100,100,200,200) on 1280x720 -> ROI (128,72,256,144),
  // then zoomRelative click at center (500,500) -> full-screen (0.2, 0.2) = pixel (256, 144) in REAL Rust!
  const zoomObsTool = await tools.get('dive_observe')({
    targetId: 'local:primary',
    coordinateMode: 'normalized_1000',
    zoom: { x: 100, y: 100, width: 200, height: 200 },
  }, {});
  assert.notEqual(zoomObsTool.isError, true);
  const zoomTextPart = Array.isArray(zoomObsTool.output)
    ? zoomObsTool.output.find((p) => p && p.type === 'text')?.text
    : zoomObsTool.output;
  const zoomMeta = JSON.parse(zoomTextPart);
  assert.ok(zoomMeta.cropBounds, 'Zoom observe MUST return non-null cropBounds');
  assert.equal(zoomMeta.cropBounds.x, 128);
  assert.equal(zoomMeta.cropBounds.y, 72);
  assert.equal(zoomMeta.cropBounds.width, 256);
  assert.equal(zoomMeta.cropBounds.height, 144);
  const capturedShotId = String(zoomMeta.screenshotId);

  // B04a: Wrong explicit screenshotId MUST fail closed with stale_observation and 0 Rust dispatch!
  const beforeStale = (await rust1.state()).n;
  const staleAct = await tools.get('dive_act')({
    targetId: 'local:primary',
    screenshotId: '999999',
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, {});
  assert.equal(staleAct.isError, true);
  assert.equal(JSON.parse(staleAct.output).code, 'stale_observation');
  assert.equal((await rust1.state()).n, beforeStale, 'Stale screenshotId must dispatch 0 actions');

  // B07 continued: valid screenshotId + zoomRelative: true clicks center of crop -> full-screen (256, 144)
  const relClick = await tools.get('dive_act')({
    targetId: 'local:primary',
    screenshotId: capturedShotId,
    coordinateMode: 'normalized_1000',
    zoomRelative: true,
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, {});
  assert.notEqual(relClick.isError, true, `zoomRelative click failed: ${relClick.output}`);
  const afterZoomClick = await rust1.state();
  const lastCalls = afterZoomClick.calls.slice(beforeStale);
  const clickCall = lastCalls.find((c) => c && c.click && c.click.point);
  assert.ok(clickCall, `Expected Rust FakeDesktop to record click at (0.2, 0.2), got: ${JSON.stringify(lastCalls)}`);
  assert.ok(
    Math.abs(clickCall.click.point.x - 0.2) < 1e-4 && Math.abs(clickCall.click.point.y - 0.2) < 1e-4,
    `Expected full-screen (0.2, 0.2) for zoomRelative center of (100,100,200,200), got: ${JSON.stringify(clickCall)}`,
  );

  // B07-R2: 1280x720 ROI (128,72,768,432) delivered as 320x180 -> image_pixels default scroll MUST land at (0.4, 0.4), NOT (0.7, 0.7)!
  const scaledZoomObs = await tools.get('dive_observe')({
    targetId: 'local:primary',
    coordinateMode: 'normalized_1000',
    zoom: { x: 100, y: 100, width: 600, height: 600 },
    maxWidth: 320,
    maxHeight: 180,
  }, {});
  assert.notEqual(scaledZoomObs.isError, true);
  const scaledZoomMeta = JSON.parse(
    Array.isArray(scaledZoomObs.output)
      ? scaledZoomObs.output.find((p) => p && p.type === 'text')?.text
      : scaledZoomObs.output,
  );
  assert.equal(scaledZoomMeta.imageSize.width, 320);
  assert.equal(scaledZoomMeta.imageSize.height, 180);
  const beforeImgScroll = (await rust1.state()).n;
  const imgPxScroll = await tools.get('dive_act')({
    targetId: 'local:primary',
    coordinateMode: 'image_pixels',
    zoomRelative: true,
    actions: [{ kind: 'scroll', deltaY: -120 }],
    observeAfter: false,
  }, {});
  assert.notEqual(imgPxScroll.isError, true, `image_pixels default scroll failed: ${imgPxScroll.output}`);
  const scrollCalls = (await rust1.state()).calls.slice(beforeImgScroll);
  const scrollCall = scrollCalls.find((c) => c && c.scroll && (c.scroll.target || c.scroll.point));
  const scrollPt = scrollCall?.scroll?.target || scrollCall?.scroll?.point;
  assert.ok(scrollPt, `Expected scroll call in Rust calls: ${JSON.stringify(scrollCalls)}`);
  assert.ok(
    Math.abs(scrollPt.x - 0.4) < 0.005 && Math.abs(scrollPt.y - 0.4) < 0.005,
    `Expected image_pixels default scroll at (0.4, 0.4), got: ${JSON.stringify(scrollCall)}`,
  );

  // B07-R3: Non-relative (zoomRelative: false) image_pixels single click(160,90) AND mixed batch [click(160,90), default scroll]
  // MUST BOTH land on (0.4, 0.4) with ZERO drift (never shift to 0.125, 0.125)!
  const beforeNonRelSingle = (await rust1.state()).n;
  const nonRelSingle = await tools.get('dive_act')({
    targetId: 'local:primary',
    coordinateMode: 'image_pixels',
    zoomRelative: false,
    actions: [{ kind: 'click', x: 160, y: 90 }],
    observeAfter: false,
  }, {});
  assert.notEqual(nonRelSingle.isError, true, `Non-relative image_pixels single click failed: ${nonRelSingle.output}`);
  const nonRelSingleCalls = (await rust1.state()).calls.slice(beforeNonRelSingle);
  const nonRelSingleClick = nonRelSingleCalls.find((c) => c && c.click && c.click.point);
  assert.ok(
    nonRelSingleClick
      && Math.abs(nonRelSingleClick.click.point.x - 0.4) < 0.005
      && Math.abs(nonRelSingleClick.click.point.y - 0.4) < 0.005,
    `Non-relative image_pixels click(160,90) MUST land at (0.4, 0.4), got: ${JSON.stringify(nonRelSingleCalls)}`,
  );

  const beforeNonRelMixed = (await rust1.state()).n;
  const nonRelMixed = await tools.get('dive_act')({
    targetId: 'local:primary',
    coordinateMode: 'image_pixels',
    zoomRelative: false,
    actions: [
      { kind: 'click', x: 160, y: 90 },
      { kind: 'scroll', deltaY: -120 },
    ],
    observeAfter: false,
  }, {});
  assert.notEqual(nonRelMixed.isError, true, `Non-relative image_pixels mixed click+scroll failed: ${nonRelMixed.output}`);
  const nonRelMixedCalls = (await rust1.state()).calls.slice(beforeNonRelMixed);
  const mixedClick = nonRelMixedCalls.find((c) => c && c.click && c.click.point);
  const mixedScroll = nonRelMixedCalls.find((c) => c && c.scroll && (c.scroll.target || c.scroll.point));
  const mixedScrollPt = mixedScroll?.scroll?.target || mixedScroll?.scroll?.point;
  assert.ok(
    mixedClick
      && Math.abs(mixedClick.click.point.x - 0.4) < 0.005
      && Math.abs(mixedClick.click.point.y - 0.4) < 0.005,
    `Mixed batch click(160,90) MUST stay at (0.4, 0.4), got: ${JSON.stringify(nonRelMixedCalls)}`,
  );
  assert.ok(
    mixedScrollPt
      && Math.abs(mixedScrollPt.x - 0.4) < 0.005
      && Math.abs(mixedScrollPt.y - 0.4) < 0.005,
    `Mixed batch default scroll MUST also land at (0.4, 0.4), got: ${JSON.stringify(nonRelMixedCalls)}`,
  );

  // B04b: Stale panel inputEnvelope (geometryRev: 99, leaseEpoch: 77) MUST be forwarded verbatim & rejected by Rust!
  const beforeStalePanel = (await rust1.state()).n;
  const stalePanelRes = await entry.handlePanelRequest('action', {
    targetId: 'local:primary',
    inputEnvelope: {
      kind: 'pointer_down',
      norm1000X: 500,
      norm1000Y: 500,
      button: 'left',
      geometryRev: 99,
      leaseEpoch: 77,
    },
  }, {});
  assert.equal(stalePanelRes.ok, false, 'Stale panel geometryRev/leaseEpoch MUST be rejected by Rust');
  assert.equal((await rust1.state()).n, beforeStalePanel, 'Stale panel action must execute 0 actions');

  // B09: Real ScreenSession + InputRouter + real Rust takeover (human/manual_lock) + wire host_token verification + Space preservation!
  const b09Emitted = [];
  let b09PresentedFrames = 0;
  const b09Router = createInputRouter({
    onEmitInput(env) { b09Emitted.push(env); },
  });
  const b09ScreenAc = new AbortController();
  const b09Session = createScreenSession({
    transport: {
      async openScreenStream(offer, { onControl, onBinary, onClose }) {
        const openedStream = await entry.openPanelStream('screen', {
          targetId: offer.targetId,
          maxWidth: offer.maxEdge || 640,
          fps: offer.fps || 12,
        }, {
          signal: b09ScreenAc.signal,
          sendText(m) { onControl?.(m); },
          sendBinary(b) { onBinary?.(b); },
        }, {});
        return {
          result: openedStream.result,
          sendControl(msg) { openedStream.onText(JSON.stringify(msg)); },
          close() {
            try { openedStream.onClose(); } catch {}
            onClose?.();
          },
        };
      },
    },
    frameSink: {
      resetForTargetSwitch() {},
      setCodecMetadata() {},
      invalidateInFlight() {},
      async pushFrame(frame) {
        if (frame?.payload && frame.payload.length > 8) {
          b09PresentedFrames += 1;
          return { presented: true };
        }
        return { presented: false };
      },
    },
    inputRouter: b09Router,
  });
  await b09Session.open('local:primary', { maxEdge: 640, fps: 12 });
  t.after(() => {
    try { b09Session.close(); } catch {}
    try { b09ScreenAc.abort(); } catch {}
  });
  const b09ReadyDeadline = Date.now() + 4000;
  while (b09Session.getState().phase !== 'streaming' && Date.now() < b09ReadyDeadline) {
    await new Promise((r) => setTimeout(r, 25));
  }
  assert.equal(b09Session.getState().phase, 'streaming', 'Real ScreenSession must reach streaming from real Rust KD\\x02 frames');
  assert.ok(b09PresentedFrames >= 1, 'Real ScreenSession must decode and present real Rust frames');

  // 1) H1: In free state (real Rust holder='free'), production InputRouter accepts keyboard directly with softPreempt!
  assert.equal((await rust1.state()).control_primary.holder, 'free');
  const freeKeyPreempt = b09Router.handleKeyDown({ key: 'z', code: 'KeyZ' });
  assert.equal(freeKeyPreempt.accepted, true);
  assert.equal(freeKeyPreempt.softPreempt, true);
  b09Router.handleKeyUp({ key: 'z', code: 'KeyZ' });
  await new Promise((r) => setTimeout(r, 40));

  // 2) Trigger REAL Rust human/manual_lock via entry.handlePanelRequest('takeover', { active: true })!
  const realLockRes = await entry.handlePanelRequest('takeover', { targetId: 'local:primary', active: true }, {});
  assert.equal(realLockRes.ok, true);
  assert.equal(realLockRes.takeoverActive, true);
  const rustLockedState = await rust1.state();
  assert.equal(rustLockedState.control_primary.holder, 'human', 'Rust server MUST truly enter human holder');
  assert.equal(rustLockedState.control_primary.kind, 'manual_lock', 'Rust server MUST truly enter manual_lock');
  b09Router.setControlState({
    holder: rustLockedState.control_primary.holder,
    kind: rustLockedState.control_primary.kind,
    emergencyLatched: false,
  });
  b09Router.setBinding({
    targetKey: 'local:primary',
    subscriptionId: b09Session.getState().subscriptionId,
    epoch: b09Session.getState().epoch,
    geometryRev: b09Session.getState().geometryRev,
    leaseEpoch: rustLockedState.control_primary.epoch,
  });

  // 3) Under REAL Rust manual_lock: InputRouter accepts Space (' '), 'a', and Ctrl+C and dispatches via entry.mjs!
  //    Verify on the REAL named-pipe wire that EVERY panel act carries host_token===tok1, returns ok:true,
  //    executes directly on Rust FakeDesktop WHILE STILL LOCKED (preserving ManualLock!),
  //    while an unauthenticated Agent dive_act on the same lock carries NO host_token and is rejected by Rust!
  assert.equal(b09Router.handleKeyDown({ key: ' ', code: 'Space' }).accepted, true);
  assert.equal(b09Router.handleKeyUp({ key: ' ', code: 'Space' }).accepted, true);
  assert.equal(b09Router.handleKeyDown({ key: 'a', code: 'KeyA' }).accepted, true);
  assert.equal(b09Router.handleKeyUp({ key: 'a', code: 'KeyA' }).accepted, true);
  assert.equal(b09Router.handleKeyDown({ key: 'Control', code: 'ControlLeft' }).accepted, true);
  assert.equal(b09Router.handleKeyDown({ key: 'c', code: 'KeyC' }).accepted, true);
  assert.equal(b09Router.handleKeyUp({ key: 'c', code: 'KeyC' }).accepted, true);
  assert.equal(b09Router.handleKeyUp({ key: 'Control', code: 'ControlLeft' }).accepted, true);
  assert.ok(b09Emitted.length >= 4);

  const wireStartLocked = observedClientWireReqs.length;
  const beforeLockedKeys = (await rust1.state()).n;
  for (const env of b09Emitted) {
    const r = await entry.handlePanelRequest('action', { targetId: env.targetId, inputEnvelope: env }, {});
    assert.equal(
      r.ok,
      true,
      `Trusted human panel action ${env.kind}(${env.key}) MUST succeed under real ManualLock: ${JSON.stringify(r)}`,
    );
  }
  const panelLockedActs = observedClientWireReqs
    .slice(wireStartLocked)
    .filter((w) => w?.request?.op === 'act');
  assert.ok(panelLockedActs.length >= 3, `Expected >=3 panel act wire frames under real lock, got ${panelLockedActs.length}`);
  assert.ok(
    panelLockedActs.every((w) => w.host_token === tok1),
    `Every trusted panel act under real manual_lock MUST carry host_token=${tok1}, got: ${JSON.stringify(panelLockedActs.map((w) => w.host_token))}`,
  );
  const lockedWireStepsJson = JSON.stringify(panelLockedActs.map((w) => w.request?.envelope?.steps));
  assert.ok(lockedWireStepsJson.includes('"Space"'), `Wire steps must preserve Space key: ${lockedWireStepsJson}`);
  assert.ok(lockedWireStepsJson.includes('"a"'), `Wire steps must include 'a': ${lockedWireStepsJson}`);
  assert.ok(lockedWireStepsJson.includes('Control') && lockedWireStepsJson.includes('"c"'), `Wire steps must include Ctrl+C: ${lockedWireStepsJson}`);

  const afterLockedKeysState = await rust1.state();
  assert.ok(
    afterLockedKeysState.n > beforeLockedKeys,
    `Rust FakeDesktop MUST execute trusted human panel actions inside ManualLock (before=${beforeLockedKeys}, after=${afterLockedKeysState.n})`,
  );
  const lockedKeyCalls = afterLockedKeysState.calls.slice(beforeLockedKeys);
  const lockedKeyJson = JSON.stringify(lockedKeyCalls);
  assert.ok(lockedKeyJson.includes('"Space"'), `Expected Space key executed inside ManualLock in Rust FakeDesktop calls: ${lockedKeyJson}`);
  assert.ok(lockedKeyJson.includes('"a"'), `Expected single key 'a' executed inside ManualLock in Rust FakeDesktop calls: ${lockedKeyJson}`);
  assert.ok(
    lockedKeyJson.includes('Control') && lockedKeyJson.includes('"c"'),
    `Expected Ctrl+C combo executed inside ManualLock in Rust FakeDesktop calls: ${lockedKeyJson}`,
  );
  assert.equal(
    afterLockedKeysState.control_primary.holder,
    'human',
    'Human panel passthrough inside ManualLock MUST keep holder === "human"',
  );
  assert.equal(
    afterLockedKeysState.control_primary.kind,
    'manual_lock',
    'Human panel passthrough inside ManualLock MUST keep kind === "manual_lock" (never release lock)',
  );

  // Unauthenticated Agent dive_act under the exact same real manual_lock MUST NOT attach host_token & MUST be blocked by Rust!
  const wireBeforeAgentLocked = observedClientWireReqs.length;
  const rustCountBeforeAgentLocked = afterLockedKeysState.n;
  const agentBlockedUnderLock = await tools.get('dive_act')({
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, {});
  assert.equal(agentBlockedUnderLock.isError, true, 'Agent dive_act must be rejected under real Rust manual_lock');
  assert.equal(
    JSON.parse(agentBlockedUnderLock.output).code,
    'human_takeover_active',
    `Agent dive_act under ManualLock must return human_takeover_active, got: ${agentBlockedUnderLock.output}`,
  );
  assert.equal((await rust1.state()).n, rustCountBeforeAgentLocked, 'Blocked Agent must execute 0 actions');
  const agentLockedActs = observedClientWireReqs
    .slice(wireBeforeAgentLocked)
    .filter((w) => w?.request?.op === 'act');
  assert.ok(agentLockedActs.every((w) => !w.host_token), `Agent act MUST NEVER attach host_token, got: ${JSON.stringify(agentLockedActs)}`);

  // 4) Trigger REAL EmergencyStop: even trusted human panel action with valid host_token MUST fail with emergency_stop_latched & FakeDesktop +0!
  const b09EstopLatch = await entry.handlePanelRequest('emergency_stop', { latched: true, reason: 'b09_estop_full_lock' }, {});
  assert.equal(b09EstopLatch.ok, true);
  assert.equal(b09EstopLatch.emergencyLatched, true);
  const rustUnderEstop = await rust1.state();
  assert.equal(rustUnderEstop.latched, true);
  const countUnderEstop = rustUnderEstop.n;

  const panelBlockedByEstop = await entry.handlePanelRequest('action', {
    targetId: 'local:primary',
    inputEnvelope: {
      kind: 'key_down',
      key: 'a',
      code: 'KeyA',
      targetId: 'local:primary',
      geometryRev: b09Session.getState().geometryRev,
      leaseEpoch: rustUnderEstop.control_primary.epoch,
    },
  }, {});
  assert.equal(panelBlockedByEstop.ok, false, `Human panel action MUST fail while EmergencyStop is latched: ${JSON.stringify(panelBlockedByEstop)}`);
  assert.equal(panelBlockedByEstop.code, 'emergency_stop_latched');
  assert.equal((await rust1.state()).n, countUnderEstop, 'Human panel action under EmergencyStop MUST execute 0 actions on Rust FakeDesktop');

  // Independently verify real Rust DeviceIpcServer::act_with_origin ALSO blocks a direct wire act carrying valid host_token===tok1!
  const wireBeforeDirectEstop = observedClientWireReqs.length;
  const directEstopReceipt = await credAdapter.act({
    binding: {
      key: 'local:primary',
      runtime_instance: rust1.runtimeInstance,
      connection_generation: rust1.binding.connection_generation,
      geometry_rev: rust1.binding.geometry_rev,
    },
    lease_epoch: rustUnderEstop.control_primary.epoch,
    owner_id: 'kiki-dive',
    frame_ref: null,
    call_id: `b09-direct-estop-${randomUUID().slice(0, 8)}`,
    coordinate_mode: toRustCoordinateMode('normalized_1000'),
    steps: [{ kind: 'key', keys: ['a'] }],
    observe_after: false,
    override_human_takeover: true,
  }, { includeHostToken: true, actorOrigin: 'human' });
  const directEstopWireActs = observedClientWireReqs
    .slice(wireBeforeDirectEstop)
    .filter((w) => w?.request?.op === 'act');
  assert.equal(directEstopWireActs.length, 1);
  assert.equal(directEstopWireActs[0].host_token, tok1, 'Direct trusted wire act under E-Stop MUST carry valid host_token');
  assert.equal(directEstopReceipt.delivery_status, 'not_dispatched');
  assert.equal(directEstopReceipt.error_code, 'emergency_stop_latched');
  assert.equal((await rust1.state()).n, countUnderEstop, 'Direct trusted wire act under EmergencyStop MUST execute 0 actions on Rust FakeDesktop');

  // Clear REAL EmergencyStop -> ManualLock remains intact & trusted human panel action recovers immediately!
  const b09EstopClear = await entry.handlePanelRequest('emergency_stop', { latched: false }, {});
  assert.equal(b09EstopClear.ok, true);
  assert.equal(b09EstopClear.emergencyLatched, false);
  const rustAfterEstopClear = await rust1.state();
  assert.equal(rustAfterEstopClear.latched, false);
  assert.equal(rustAfterEstopClear.control_primary.holder, 'human');
  assert.equal(rustAfterEstopClear.control_primary.kind, 'manual_lock');

  b09Router.setBinding({
    targetKey: 'local:primary',
    subscriptionId: b09Session.getState().subscriptionId,
    epoch: b09Session.getState().epoch,
    geometryRev: b09Session.getState().geometryRev,
    leaseEpoch: rustAfterEstopClear.control_primary.epoch,
  });
  const recoveryStart = b09Emitted.length;
  assert.equal(b09Router.handleKeyDown({ key: 'z', code: 'KeyZ' }).accepted, true);
  assert.equal(b09Router.handleKeyUp({ key: 'z', code: 'KeyZ' }).accepted, true);
  const recoveryEnvelopes = b09Emitted.slice(recoveryStart);
  assert.ok(recoveryEnvelopes.length >= 1);
  for (const env of recoveryEnvelopes) {
    const r = await entry.handlePanelRequest('action', { targetId: env.targetId, inputEnvelope: env }, {});
    assert.equal(r.ok, true, `Human panel action after clearing EmergencyStop MUST succeed: ${JSON.stringify(r)}`);
  }
  const rustAfterRecovery = await rust1.state();
  assert.ok(rustAfterRecovery.n > rustAfterEstopClear.n, 'Human panel action after clearing EmergencyStop MUST execute on Rust FakeDesktop');
  assert.ok(
    JSON.stringify(rustAfterRecovery.calls.slice(rustAfterEstopClear.n)).includes('"z"'),
    `Expected post-unlatch key 'z' in Rust FakeDesktop calls: ${JSON.stringify(rustAfterRecovery.calls.slice(rustAfterEstopClear.n))}`,
  );
  assert.equal(rustAfterRecovery.control_primary.holder, 'human');
  assert.equal(rustAfterRecovery.control_primary.kind, 'manual_lock');

  // Release real lock & close B09 screen session cleanly
  b09Session.close();
  b09ScreenAc.abort();
  const realUnlockRes = await entry.handlePanelRequest('takeover', { targetId: 'local:primary', active: false }, {});
  assert.equal(realUnlockRes.ok, true);
  assert.equal((await rust1.state()).control_primary.holder, 'free');

  // B11: omitted settleMs defaults to 180ms for mutating writes, 0ms for explicit settleMs:0 & passive local wait; obs counter strictly +1!
  const obsBeforeOmitted = (await rust1.state()).obs_primary;
  const tOmittedStart = Date.now();
  const actOmittedSettle = await tools.get('dive_act')({
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: true,
  }, {});
  const omittedElapsed = Date.now() - tOmittedStart;
  assert.notEqual(actOmittedSettle.isError, true, actOmittedSettle.isError ? actOmittedSettle.output : undefined);
  assert.ok(omittedElapsed >= 150, `Omitted settleMs on mutating write MUST default to ~180ms, actual=${omittedElapsed}ms`);
  assert.equal((await rust1.state()).obs_primary - obsBeforeOmitted, 1, 'Omitted settleMs observeAfter MUST capture exactly +1 frame');

  const obsBeforeZero = (await rust1.state()).obs_primary;
  const tZeroStart = Date.now();
  const actZeroSettle = await tools.get('dive_act')({
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: true,
    settleMs: 0,
  }, {});
  const zeroElapsed = Date.now() - tZeroStart;
  assert.notEqual(actZeroSettle.isError, true);
  assert.ok(zeroElapsed < 140, `Explicit settleMs:0 MUST NOT wait 180ms, actual=${zeroElapsed}ms`);
  assert.equal((await rust1.state()).obs_primary - obsBeforeZero, 1, 'Explicit settleMs:0 observeAfter MUST capture exactly +1 frame');

  const somRes = await tools.get('dive_observe')({ targetId: 'local:primary', overlay: 'som' }, {});
  assert.equal(somRes.isError, true, 'overlay=som MUST fail honestly');
  assert.equal(JSON.parse(somRes.output).code, 'unsupported_capability');

  const gridRes = await tools.get('dive_observe')({ targetId: 'local:primary', overlay: 'grid' }, {});
  assert.notEqual(gridRes.isError, true, `overlay=grid on valid Rust PNG failed: ${gridRes.output}`);

  // B03c + B11: dive_windows background_strict denied + pinTarget passes through real focus to lifecycle(bind) -> exact unsupported_capability!
  const winStrictDenied = await tools.get('dive_windows')({ action: 'focus', hwnd: '0x1234' }, {
    settings: { operationMode: 'background_strict' },
  });
  assert.equal(winStrictDenied.isError, true);
  assert.equal(JSON.parse(winStrictDenied.output).code, 'background_strict_denied');

  const winPinRes = await tools.get('dive_windows')({ action: 'focus', hwnd: '0x1234', pinTarget: true }, {});
  assert.equal(winPinRes.isError, true, 'Local window lifecycle(bind) unsupported on Wave 0 FakeDesktop must fail honestly');
  const winPinParsed = JSON.parse(winPinRes.output);
  assert.equal(winPinParsed.code, 'unsupported_capability', `pinTarget must reach lifecycle(bind) and return unsupported_capability, got: ${winPinRes.output}`);
  assert.equal(winPinParsed.pinnedTargetId, 'local:window:0x1234');

  // B08: Real Rust subscribe_screen with 32B KD\x02 binary frames, REAL 2-target switch, honest bind error, and 0 lingering AbortSignal listeners!
  const streamAc = new AbortController();
  const receivedBinary = [];
  const receivedText = [];
  const streamSession = {
    signal: streamAc.signal,
    sendBinary(bytes) { receivedBinary.push(new Uint8Array(bytes)); },
    sendText(msg) { receivedText.push(msg); },
  };
  const opened = await entry.openPanelStream('screen', { targetId: 'local:primary', maxWidth: 640, fps: 12 }, streamSession, {});
  assert.equal(opened.result.protocol, 'dive.screen.v2');
  assert.match(opened.result.subscriptionId, /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i);
  assert.equal(opened.result.targetKey, 'local:primary');

  // Wait for real 32B KD\x02 media frame from Rust ScreenHub
  const deadline = Date.now() + 3000;
  while (receivedBinary.length === 0 && Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 25));
  }
  assert.ok(receivedBinary.length >= 1, 'Expected >=1 real dive.screen.v2 binary frame from Rust');
  assert.equal(bytesToHex(receivedBinary[0].subarray(0, 3)), '4b4402', 'Must carry real KD\\x02 32B header');
  assert.equal((await rust1.state()).subscribers_primary, 1);

  // B08-R2: Active pause MUST NOT emit lost/stream_eof, and resume MUST re-subscribe and deliver new KD\x02 frames!
  const textBeforePause = receivedText.length;
  opened.onText(JSON.stringify({ type: 'setPaused', paused: true }));
  const pauseDeadline = Date.now() + 2000;
  while (Date.now() < pauseDeadline) {
    if ((await rust1.state()).subscribers_primary === 0) break;
    await new Promise((r) => setTimeout(r, 20));
  }
  assert.equal((await rust1.state()).subscribers_primary, 0, 'Active pause must drop Rust subscription');
  await new Promise((r) => setTimeout(r, 60));
  assert.equal(
    receivedText.slice(textBeforePause).some((m) => m?.type === 'lost'),
    false,
    `Active pause MUST NEVER emit lost/stream_eof, got: ${JSON.stringify(receivedText.slice(textBeforePause))}`,
  );

  const binBeforeResume = receivedBinary.length;
  opened.onText(JSON.stringify({ type: 'setPaused', paused: false }));
  const resumeDeadline = Date.now() + 3000;
  while (receivedBinary.length <= binBeforeResume && Date.now() < resumeDeadline) {
    await new Promise((r) => setTimeout(r, 25));
  }
  assert.ok(receivedBinary.length > binBeforeResume, 'Resume after active pause MUST deliver fresh KD\\x02 media frames');
  assert.equal((await rust1.state()).subscribers_primary, 1);

  // Switch to REAL second target local:monitor-1 -> verify subscribers move from primary(0) to monitor-1(1)!
  opened.onText(JSON.stringify({ type: 'bind', target: 'local:monitor-1' }));
  const switchDeadline = Date.now() + 3000;
  while (Date.now() < switchDeadline) {
    const st = await rust1.state();
    if (st.subscribers_primary === 0 && st.subscribers_mon1 === 1) break;
    await new Promise((r) => setTimeout(r, 30));
  }
  const switchedState = await rust1.state();
  assert.equal(switchedState.subscribers_primary, 0, 'Old target subscription must tear down');
  assert.equal(switchedState.subscribers_mon1, 1, 'Real second target local:monitor-1 must become active');

  // Invalid bind target MUST emit streamError and MUST NOT spoof selection
  const textBeforeBadBind = receivedText.length;
  opened.onText(JSON.stringify({ type: 'bind', target: 'local:nonexistent-999' }));
  const badBindDeadline = Date.now() + 2000;
  while (receivedText.length === textBeforeBadBind && Date.now() < badBindDeadline) {
    await new Promise((r) => setTimeout(r, 25));
  }
  const errEvent = receivedText.slice(textBeforeBadBind).find((m) => m?.type === 'streamError');
  assert.ok(errEvent, `Invalid bind MUST emit streamError, got: ${JSON.stringify(receivedText.slice(textBeforeBadBind))}`);

  // Close stream -> Rust subscribers drop to 0 AND live session.signal has 0 lingering abort listeners!
  opened.onClose();
  const closeDeadline = Date.now() + 2000;
  while (Date.now() < closeDeadline) {
    const st = await rust1.state();
    if (st.subscribers_mon1 === 0) break;
    await new Promise((r) => setTimeout(r, 25));
  }
  assert.equal((await rust1.state()).subscribers_mon1, 0);
  assert.equal(getEventListeners(streamAc.signal, 'abort').length, 0, 'onClose MUST remove all abort listeners on live session.signal');

  // B01c: Hot-swap to REAL Rust DeviceIpcServer #2 (new endpoint, new 16B UUID, new hostToken)
  const ep2 = makeUniqueEndpoint(tmpDir, 'rust2');
  const tok2 = 'real-rust-tok-2';
  const rust2 = await startRealRustDeviceServer({ endpoint: ep2, hostToken: tok2, twoMonitors: false });
  t.after(async () => { await rust2.close(); });
  await rust1.close();
  await writeRuntimeDiscoveryFile(runtimeFile, {
    endpoint: ep2,
    runtimeInstance: rust2.runtimeInstance,
    hostToken: tok2,
    pid: rust2.pid,
  });

  const list2 = JSON.parse((await tools.get('dive_targets')({ action: 'list' }, {})).output);
  assert.equal(list2.ok, true);
  assert.equal(list2.driverBackend, 'cua-devices');
  assert.equal(list2.runtimeInstance, rust2.runtimeInstance);
  assert.notEqual(list2.runtimeInstance, rust1.runtimeInstance);

  // B04-R3: True 1:1 raw observation_id collision proof!
  // Both daemon #1's saved first frame AND daemon #2's first frame have internal Rust observation_id === 1.
  // Old daemon #1 screenshotId AND old public observationId alias MUST BOTH reject with stale_observation (0 writes),
  // while daemon #2's fresh screenshotId & observationId alias BOTH succeed (+1 each)!
  const daemon2Obs = await tools.get('dive_observe')({ targetId: 'local:primary' }, {});
  assert.notEqual(daemon2Obs.isError, true);
  assert.equal((await rust2.state()).obs_primary, 1, 'Daemon #2 first observe MUST ALSO have internal Rust observation_id === 1');
  const daemon2ObsMeta = JSON.parse(
    Array.isArray(daemon2Obs.output)
      ? daemon2Obs.output.find((p) => p && p.type === 'text')?.text
      : daemon2Obs.output,
  );
  assert.ok(String(daemon2ObsMeta.screenshotId).endsWith(':local:primary:1'), `Daemon #2 first screenshotId must bind raw obs_id=1, got: ${daemon2ObsMeta.screenshotId}`);
  assert.notEqual(daemon2ObsMeta.screenshotId, daemon1FirstShotId, 'Cross-daemon screenshotId MUST differ even when BOTH raw Rust observation_id === 1');
  assert.notEqual(daemon2ObsMeta.observationId, daemon1FirstObsAlias, 'Cross-daemon observationId alias MUST differ even when BOTH raw Rust observation_id === 1');

  const d2Before = (await rust2.state()).n;
  const oldShotRejected = await tools.get('dive_act')({
    targetId: 'local:primary',
    screenshotId: daemon1FirstShotId,
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, {});
  assert.equal(oldShotRejected.isError, true);
  assert.equal(JSON.parse(oldShotRejected.output).code, 'stale_observation');
  assert.equal((await rust2.state()).n, d2Before, 'Old daemon #1 obs_id=1 screenshotId must execute 0 actions on daemon #2');

  const oldAliasRejected = await tools.get('dive_act')({
    targetId: 'local:primary',
    observationId: daemon1FirstObsAlias,
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, {});
  assert.equal(oldAliasRejected.isError, true);
  assert.equal(JSON.parse(oldAliasRejected.output).code, 'stale_observation');
  assert.equal((await rust2.state()).n, d2Before, 'Old daemon #1 obs_id=1 observationId alias must execute 0 actions on daemon #2');

  const freshShotOk = await tools.get('dive_act')({
    targetId: 'local:primary',
    screenshotId: daemon2ObsMeta.screenshotId,
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, {});
  assert.notEqual(freshShotOk.isError, true, `Fresh daemon #2 screenshotId failed: ${freshShotOk.output}`);
  assert.equal((await rust2.state()).n, d2Before + 1);

  const freshAliasOk = await tools.get('dive_act')({
    targetId: 'local:primary',
    observationId: daemon2ObsMeta.observationId,
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, {});
  assert.notEqual(freshAliasOk.isError, true, `Fresh daemon #2 observationId alias failed: ${freshAliasOk.output}`);
  assert.equal((await rust2.state()).n, d2Before + 2);

  // Verify post-restart E-Stop uses tok2 against REAL Rust #2
  const estop2 = await entry.handlePanelRequest('emergency_stop', { latched: true, reason: 'hot_swap_test' }, {});
  assert.equal(estop2.ok, true);
  assert.equal(estop2.emergencyLatched, true);
  assert.equal((await rust2.state()).latched, true);
});

test('W3B-03: B02 transient disconnect never falls back to legacy driver while Rust holds E-Stop + external unlatch takes effect immediately + B10 online Operator pre-checks ignore legacy provider-bus', async (t) => {
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'kiki-dive-w3b-b02-b10-'));
  t.after(async () => { await rm(tmpDir, { recursive: true, force: true }).catch(() => {}); });

  const runtimeFile = path.join(tmpDir, 'device-ipc.runtime.json');
  const realEp = makeUniqueEndpoint(tmpDir, 'b02-real');
  const proxyEp = makeUniqueEndpoint(tmpDir, 'b02-proxy');
  const tok = 'b02-host-token';

  const rust = await startRealRustDeviceServer({ endpoint: realEp, hostToken: tok, twoMonitors: false });
  t.after(async () => { await rust.close(); });

  let dropNextOnce = false;
  const proxy = await startTransparentPipeProxy(proxyEp, realEp, {
    shouldDropOnce: () => {
      if (dropNextOnce) {
        dropNextOnce = false;
        return true;
      }
      return false;
    },
  });
  t.after(async () => { await proxy.close(); });

  await writeRuntimeDiscoveryFile(runtimeFile, {
    endpoint: proxyEp,
    runtimeInstance: rust.runtimeInstance,
    hostToken: tok,
    pid: rust.pid,
  });

  let legacyDriverCalls = 0;
  const spyLegacyDriver = {
    backend: 'spy-legacy',
    async listMonitors() {
      legacyDriverCalls += 1;
      return {
        monitors: [{ id: 'local:monitor-0', primary: true, bounds: { x: 0, y: 0, width: 1280, height: 720 }, scaleFactor: 1 }],
        virtualScreen: { x: 0, y: 0, width: 1280, height: 720 },
      };
    },
    async screenshot() {
      legacyDriverCalls += 1;
      return { mimeType: 'image/png', imageBase64: PNG_1X1_BYTES.toString('base64'), imageSize: { width: 1, height: 1 } };
    },
    async act() {
      legacyDriverCalls += 1;
      return { ok: true, executed: 1 };
    },
    async dispose() {},
  };

  // Start isolated legacy kiki.cua.provider.v1 HTTP server for B10
  let legacyProviderRequests = 0;
  const providerServer = http.createServer((req, res) => {
    legacyProviderRequests += 1;
    if (req.url === '/v1/targets') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({
        ok: true,
        targets: [{
          id: 'uu:demo-1',
          name: 'Legacy UU',
          providerTakeoverActive: true,
          takeoverActive: true,
          controlledBy: 'human',
        }],
      }));
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise((resolve) => providerServer.listen(0, '127.0.0.1', resolve));
  t.after(() => new Promise((resolve) => providerServer.close(() => resolve())));
  const providerPort = providerServer.address().port;

  // Register legacy provider in the production discovery directory
  const providerBusDir = resolveCuaProviderBusDir({ env: { KIKI_HOME: tmpDir } });
  const providerAuthToken = 'legacy-provider-auth-token-0123456789abcdef';
  await writeProviderLeaseAtomically(providerBusDir, {
    protocol: 'kiki.cua.provider.v1',
    providerId: 'legacy-uu',
    displayName: 'Legacy UU',
    endpoint: `http://127.0.0.1:${providerPort}`,
    authToken: providerAuthToken,
    pid: process.pid,
    updatedAtMs: Date.now(),
    ttlMs: 60_000,
  });

  const nativeTransport = createNativeDeviceIpcTransport({ runtimeFile, env: {} });
  const adapter = createDeviceRuntimeAdapter({ transport: nativeTransport, clientName: 'kiki-dive' });
  const service = createDiveService({
    deviceRuntimeAdapter: adapter,
    localDriver: spyLegacyDriver,
    dataDir: tmpDir,
    homeDir: tmpDir,
    cliRepoRoot: tmpDir,
    env: { KIKI_HOME: tmpDir },
  });
  t.after(async () => { await service.dispose().catch(() => {}); });

  // Handshake, capture initial observation, & latch Emergency Stop directly on REAL Rust
  const initList = JSON.parse((await service.executeTool('dive_targets', { action: 'list' }, {})).output);
  assert.equal(initList.driverBackend, 'cua-devices');
  const preObs = await service.executeTool('dive_observe', { targetId: 'local:primary' }, {});
  assert.notEqual(preObs.isError, true);
  await rust.cmd('estop');

  // Inject ONE transient snapshot disconnect -> next dive_act MUST reconnect to REAL Rust and stay blocked (0 legacy calls!)
  dropNextOnce = true;
  await service.executeTool('dive_targets', { action: 'list' }, {}).catch(() => null);

  const blockedAfterDrop = await service.executeTool('dive_act', {
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, {});
  assert.equal(blockedAfterDrop.isError, true);
  assert.equal(JSON.parse(blockedAfterDrop.output).code, 'emergency_stop_latched');
  assert.equal(legacyDriverCalls, 0, 'Transient disconnect MUST NEVER fall back to legacy local driver');

  // External unlatch on REAL Rust -> next dive_act MUST refresh snapshot and execute immediately!
  await rust.cmd('unlatch');
  const beforeUnlatchedAct = (await rust.state()).n;
  const unlatchedAct = await service.executeTool('dive_act', {
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 400, y: 300 }],
    observeAfter: false,
  }, {});
  assert.notEqual(unlatchedAct.isError, true, `External unlatch failed to unblock dive_act: ${unlatchedAct.output}`);
  assert.ok((await rust.state()).n > beforeUnlatchedAct);
  assert.equal(legacyDriverCalls, 0);

  // B10: Online Operator pre-checks MUST use Rust DeviceRuntime and NEVER query legacy provider-bus!
  // 1) Remote target locked ONLY on legacy HTTP provider-bus -> pre-check must NOT call legacy HTTP and must NOT fail with human_takeover_active
  const remoteRun = await service.executeTool('dive_run', {
    contract: {
      schema_version: 2,
      engine: 'byok',
      provider: 'vision-lab',
      model: 'reader',
      target: 'remote:uu:demo-1',
      goal: 'Inspect remote demo target',
      mode: 'execute',
      allowed_side_effects: ['click'],
      acceptance_criteria: [{
        id: 'c1',
        description: 'check remote',
        check: { kind: 'text_contains', text: 'ok' },
      }],
    },
  }, {
    kikiHome: tmpDir,
    settings: { cliBinaryPath: path.join(tmpDir, 'nonexistent-rust-cua-bin') },
  });
  assert.equal(legacyProviderRequests, 0, 'Online Rust Operator pre-check MUST make 0 requests to legacy provider-bus');
  const remoteRunBody = JSON.parse(remoteRun.output);
  assert.notEqual(remoteRunBody.error, 'invalid_input', `remoteRun contract invalid: ${remoteRun.output}`);
  assert.notEqual(remoteRunBody.error, 'human_takeover_active', 'Legacy provider lock must NOT veto online Rust Operator');

  // 2) Takeover Philosophy v2 paired check on REAL Rust:
  //    a) Under L1 soft_takeover with last_actor_wins = true, local Operator pre-check MUST allow through (not human_takeover_active)
  //    b) Under explicit L2 manual_lock, local Operator pre-check MUST block with human_takeover_active
  //    c) After release_takeover, local Operator pre-check MUST recover and allow through again
  const makeLocalContract = () => ({
    contract: {
      schema_version: 2,
      engine: 'byok',
      provider: 'vision-lab',
      model: 'reader',
      target: 'local:primary',
      goal: 'Click local button',
      mode: 'execute',
      allowed_side_effects: ['click'],
      acceptance_criteria: [{
        id: 'c1',
        description: 'check local',
        check: { kind: 'text_contains', text: 'ok' },
      }],
    },
  });
  const localRunCtx = {
    kikiHome: tmpDir,
    settings: { cliBinaryPath: path.join(tmpDir, 'nonexistent-rust-cua-bin') },
  };

  await rust.cmd('enable_last_actor_wins');
  await rust.cmd('soft_takeover');
  const localRunSoft = await service.executeTool('dive_run', makeLocalContract(), localRunCtx);
  const localRunSoftBody = JSON.parse(localRunSoft.output);
  assert.notEqual(localRunSoftBody.error, 'invalid_input', `localRunSoft contract invalid: ${localRunSoft.output}`);
  assert.notEqual(
    localRunSoftBody.error,
    'human_takeover_active',
    `L1 soft_takeover with last_actor_wins=true MUST pass pre-check, got: ${localRunSoft.output}`,
  );

  await rust.cmd('manual_lock');
  const localRunBlocked = await service.executeTool('dive_run', makeLocalContract(), localRunCtx);
  assert.equal(localRunBlocked.isError, true);
  assert.equal(JSON.parse(localRunBlocked.output).error, 'human_takeover_active', `Unexpected localRunBlocked: ${localRunBlocked.output}`);

  await rust.cmd('release_takeover');
  const localRunAfterRelease = await service.executeTool('dive_run', makeLocalContract(), localRunCtx);
  const localRunAfterReleaseBody = JSON.parse(localRunAfterRelease.output);
  assert.notEqual(
    localRunAfterReleaseBody.error,
    'human_takeover_active',
    `After release_takeover pre-check MUST recover, got: ${localRunAfterRelease.output}`,
  );

  // D4 Anti-Slop: When native DeviceRuntime is mounted and offline, NEVER fall back to legacy kiki.cua.provider.v1
  // HTTP bus for Operator pre-checks OR dive_act writes!
  await proxy.close();
  await rust.close();
  await unlink(runtimeFile).catch(() => {});

  const offlineRemoteRun = await service.executeTool('dive_run', {
    contract: {
      schema_version: 2,
      engine: 'byok',
      provider: 'vision-lab',
      model: 'reader',
      target: 'remote:uu:demo-1',
      goal: 'Inspect remote demo target offline control',
      mode: 'execute',
      allowed_side_effects: ['click'],
      acceptance_criteria: [{
        id: 'c1',
        description: 'check remote',
        check: { kind: 'text_contains', text: 'ok' },
      }],
    },
  }, {
    kikiHome: tmpDir,
    settings: { cliBinaryPath: path.join(tmpDir, 'nonexistent-rust-cua-bin') },
  });
  assert.equal(legacyProviderRequests, 0, `D4 Anti-Slop: mounted offline DeviceRuntime MUST NOT query legacy kiki.cua.provider.v1 (requests=${legacyProviderRequests})`);
  assert.equal(offlineRemoteRun.isError, true);
  assert.equal(JSON.parse(offlineRemoteRun.output).error, 'cli_binary_not_found');

  const offlineAct = await service.executeTool('dive_act', {
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, {});
  assert.equal(offlineAct.isError, true);
  assert.equal(JSON.parse(offlineAct.output).code, 'device_runtime_unavailable');
  assert.equal(legacyDriverCalls, 0, 'D4 Anti-Slop: mounted offline DeviceRuntime MUST NOT fall back to legacy local driver writes');
});

test('W3B-04: byte-level fault injection (B05 truncated post-send -> unknown & issue_credential_ref no-replay, C01 verbatim local diagnostics + zero plaintext config write, B08 pre-Ready EOF & post-Ready lost, B11 corrupt grid PNG)', async (t) => {
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'kiki-dive-w3b-faults-'));
  t.after(async () => { await rm(tmpDir, { recursive: true, force: true }).catch(() => {}); });

  const runtimeFile = path.join(tmpDir, 'device-ipc.runtime.json');
  const ep1 = makeUniqueEndpoint(tmpDir, 'f1');
  const ep2 = makeUniqueEndpoint(tmpDir, 'f2');
  const inst1 = randomUUID();
  const inst2 = randomUUID();
  const tok1 = 'fault-host-token-AAA111';
  const tok2 = 'fault-host-token-BBB222';
  const secretPw = 'UltraSecretFaultPw!9876';

  const handshakeFixture = await loadRustFixture('handshake_ack.json');
  const snapshotFixture = await loadRustFixture('snapshot_l0.json');

  let mode = 'normal';
  let s1ActCount = 0;
  let s1CredCount = 0;
  let s2CredCount = 0;
  let s1SelectCount = 0;
  let s1RefreshCount = 0;
  let s1PolicyCount = 0;
  let truncateNextSnapshotAfterPolicy = false;
  let observeValidPng = false;
  let lastPanelActHostToken = null;
  let snapshotEchoSecret = null;
  let activeScreenSocket = null;
  const shortPw = 'xy';
  const collidingPw = 'primary';

  const sendTruncatedFrame = (socket) => {
    const header = Buffer.alloc(4);
    header.writeUInt32BE(64, 0);
    socket.write(Buffer.concat([header, Buffer.from([1, 2, 3, 4, 5])]));
    socket.end();
  };

  const s2 = await startFaultInjectionServer(ep2, async (env) => {
    const req = env.request;
    if (req.op === 'handshake') {
      return { type: 'handshake_ack', payload: { ...handshakeFixture, runtime_instance: inst2, pid: 2002 } };
    }
    if (req.op === 'issue_credential_ref') {
      s2CredCount += 1;
      return { type: 'credential_ref', payload: { credential_ref: 's2-ref', expires_at_ms: Date.now() + 60_000 } };
    }
    return { type: 'error', payload: { code: 'unexpected', message: req.op } };
  });
  t.after(async () => { await s2.close(); });

  const s1 = await startFaultInjectionServer(ep1, async (env, { socket, sendFrame, end }) => {
    const req = env.request;
    if (req.op === 'handshake') {
      return { type: 'handshake_ack', payload: { ...handshakeFixture, runtime_instance: inst1, pid: 1001 } };
    }
    if (req.op === 'snapshot') {
      if (truncateNextSnapshotAfterPolicy) {
        truncateNextSnapshotAfterPolicy = false;
        sendTruncatedFrame(socket);
        return undefined;
      }
      const cloned = structuredClone(snapshotFixture);
      cloned.runtime_instance = inst1;
      if (snapshotEchoSecret && Array.isArray(cloned.records) && cloned.records[0]) {
        cloned.records[0].connection = {
          ...(cloned.records[0].connection || {}),
          reason: `401 connect failed with ${snapshotEchoSecret} and ${tok1}`,
        };
      }
      return { type: 'snapshot', payload: cloned };
    }
    if (req.op === 'set_control_policy') {
      s1PolicyCount += 1;
      if (mode === 'truncate_policy_write') {
        sendTruncatedFrame(socket);
        return undefined;
      }
      if (mode === 'truncate_policy_refresh') {
        truncateNextSnapshotAfterPolicy = true;
      }
      return {
        type: 'control_policy',
        payload: {
          holder: 'free',
          kind: 'soft',
          epoch: 1,
          policy: req.policy,
        },
      };
    }
    if (req.op === 'observe') {
      // Return valid PNG when testing B06 primary-password non-corruption, or invalid bytes for B11 corrupt-grid guard
      return {
        type: 'observed',
        payload: {
          frame_ref: {
            target_key: 'local:primary',
            observation_id: 1,
            source_seq: 1,
            captured_at_ms: Date.now(),
            geometry_rev: 1,
            transform: {
              source_px: [1280, 720],
              delivered_px: [1280, 720],
              content_rect: { x: 0, y: 0, width: 1280, height: 720 },
              crop_bounds: null,
              rotation: 0,
            },
          },
          encoding: 'png',
          width: observeValidPng ? 1 : 10,
          height: observeValidPng ? 1 : 10,
          bytes: observeValidPng ? new Uint8Array(PNG_1X1_BYTES) : new Uint8Array([0xde, 0xad, 0xbe, 0xef]),
          pointer: null,
          active_window_title: null,
        },
      };
    }
    if (req.op === 'act') {
      s1ActCount += 1;
      if (mode === 'capture_panel_act_token') {
        lastPanelActHostToken = env.host_token ?? null;
        return {
          type: 'act_receipt',
          payload: {
            call_id: req.envelope.call_id,
            delivery_status: 'accepted',
            outcome: 'accepted',
            completed_steps: 1,
            deduplicated: false,
          },
        };
      }
      // B05: Send valid 4B header claiming 64B payload + only 5 bytes then EOF!
      sendTruncatedFrame(socket);
      return undefined;
    }
    if (req.op === 'takeover' || req.op === 'window_action') {
      if (mode === 'truncate_all_writes') {
        sendTruncatedFrame(socket);
        return undefined;
      }
    }
    if (req.op === 'issue_credential_ref') {
      s1CredCount += 1;
      if (mode === 'cred_drop_with_rollover') {
        // Rotate runtime.json to Server 2 right as Server 1 drops after receiving secret!
        await writeRuntimeDiscoveryFile(runtimeFile, { endpoint: ep2, runtimeInstance: inst2, hostToken: tok2, pid: 2002 });
        socket.destroy();
        return undefined;
      }
      return {
        type: 'credential_ref',
        payload: { credential_ref: 'cred_ref_9001', expires_at_ms: Date.now() + 120_000 },
      };
    }
    if (req.op === 'lifecycle') {
      if (mode === 'truncate_all_writes' && (req.request?.op === 'select' || req.request?.op === 'refresh')) {
        if (req.request.op === 'select') s1SelectCount += 1;
        if (req.request.op === 'refresh') s1RefreshCount += 1;
        sendTruncatedFrame(socket);
        return undefined;
      }
      if (mode === 'colliding_primary_401') {
        return {
          type: 'lifecycle',
          payload: {
            operation_id: randomUUID(),
            status: 'failed',
            target_key: req.request.target,
            op: req.request.op,
            coalesced: false,
            deduplicated: false,
            error_code: 'auth_401',
            error_message: `401 rejected password ${collidingPw}`,
          },
        };
      }
      if (mode === 'short_secret_401') {
        // B06: 2-char short password echoed WITHOUT key name!
        return {
          type: 'lifecycle',
          payload: {
            operation_id: randomUUID(),
            status: 'failed',
            target_key: req.request.target,
            op: req.request.op,
            coalesced: false,
            deduplicated: false,
            error_code: 'auth_401',
            error_message: `401 rejected bare ${shortPw} during auth`,
          },
        };
      }
      // B06: Upstream 401 echoes raw password & host_token in BOTH error_message AND nested record.connection.reason!
      const rec = structuredClone(snapshotFixture.records[0]);
      rec.connection = {
        ...(rec.connection || {}),
        reason: `nested 401 failed with ${secretPw} and ${tok1}`,
      };
      return {
        type: 'lifecycle',
        payload: {
          operation_id: randomUUID(),
          status: 'failed',
          target_key: req.request.target,
          op: req.request.op,
          coalesced: false,
          deduplicated: false,
          record: rec,
          error_code: 'auth_401',
          error_message: `401 Unauthorized: rejected secret=${secretPw} token=${tok1}`,
        },
      };
    }
    if (req.op === 'emergency_stop') {
      if (mode === 'truncate_all_writes') {
        sendTruncatedFrame(socket);
        return undefined;
      }
      // B06: Upstream 500 echoes host_token!
      return {
        type: 'error',
        payload: {
          code: 'internal_500',
          message: `500 Internal Error while verifying host_token=${tok1}`,
        },
      };
    }
    if (req.op === 'subscribe_screen') {
      if (mode === 'stream_eof_before_ready') {
        socket.end();
        return undefined;
      }
      if (mode === 'stream_eof_after_ready') {
        activeScreenSocket = socket;
        sendFrame({
          type: 'screen_frame',
          payload: {
            frame: 'ready',
            payload: {
              subscription_id: randomUUID(),
              binding: {
                target_key: 'local:primary',
                runtime_instance: inst1,
                connection_generation: 1,
                geometry_rev: 1,
              },
              epoch: 4,
              actual_codec: 'jpeg',
              geometry: {
                rev: 1,
                source_px: [1280, 720],
                logical_px: [1280, 720],
                origin_px: [0, 0],
                content_rect: { x: 0, y: 0, width: 1280, height: 720 },
                rotation: 0,
                dpi: 1.0,
              },
              control: { holder: 'free', kind: 'soft', epoch: 0, policy: { auto_yield: false, deadband_px: 48, last_actor_wins: false } },
            },
          },
        });
        // Keep open briefly, then trigger unexpected EOF without sending Lost frame
        setTimeout(() => {
          if (!socket.destroyed) socket.end();
        }, 40);
        return undefined;
      }
    }
    return { type: 'error', payload: { code: 'unsupported', message: req.op } };
  });
  t.after(async () => { await s1.close(); });

  await writeRuntimeDiscoveryFile(runtimeFile, { endpoint: ep1, runtimeInstance: inst1, hostToken: tok1, pid: 1001 });

  const transport = createNativeDeviceIpcTransport({ runtimeFile, env: {} });
  const adapter = createDeviceRuntimeAdapter({ transport, clientName: 'kiki-dive' });
  const service = createDiveService({ deviceRuntimeAdapter: adapter, dataDir: tmpDir });
  t.after(async () => { await service.dispose().catch(() => {}); });

  // 1. B05a: Truncated post-send act response MUST return delivery_unknown_after_send + deliveryStatus:'unknown' + remoteRequestSent:true
  const truncAct = await service.executeTool('dive_act', {
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 500, y: 500 }],
    observeAfter: false,
  }, {});
  assert.equal(truncAct.isError, true);
  const truncParsed = JSON.parse(truncAct.output);
  assert.equal(truncParsed.code, 'delivery_unknown_after_send');
  assert.equal(truncParsed.deliveryStatus, 'unknown');
  assert.equal(truncParsed.remoteRequestSent, true);
  assert.equal(s1ActCount, 1);

  // 1b. B05-R2: Truncated post-send emergency_stop, takeover, AND window_action MUST ALL report unknown delivery (never fake cached emergencyLatched)!
  mode = 'truncate_all_writes';
  const truncEstop = await service.handlePanelRequest('emergency_stop', { latched: true }, {}, { fromHumanPanel: true });
  assert.equal(truncEstop.ok, false);
  assert.equal(truncEstop.code, 'delivery_unknown_after_send');
  assert.equal(truncEstop.deliveryStatus, 'unknown');
  assert.equal(truncEstop.remoteRequestSent, true);
  assert.equal(truncEstop.emergencyLatched, undefined, 'Unknown E-Stop delivery MUST NOT fabricate cached emergencyLatched=false');

  const truncTakeover = await service.executeTool('dive_targets', { action: 'takeover', targetId: 'local:primary', takeoverActive: true }, {});
  assert.equal(truncTakeover.isError, true);
  const truncTakeoverParsed = JSON.parse(truncTakeover.output);
  assert.equal(truncTakeoverParsed.code, 'delivery_unknown_after_send');
  assert.equal(truncTakeoverParsed.deliveryStatus, 'unknown');
  assert.equal(truncTakeoverParsed.remoteRequestSent, true);

  const truncWin = await service.executeTool('dive_windows', { action: 'focus', hwnd: '0x1234' }, {});
  assert.equal(truncWin.isError, true);
  const truncWinParsed = JSON.parse(truncWin.output);
  assert.equal(truncWinParsed.code, 'delivery_unknown_after_send');
  assert.equal(truncWinParsed.deliveryStatus, 'unknown');
  assert.equal(truncWinParsed.remoteRequestSent, true);

  // 1b2. B05-R3: dive_targets.select, panel select, AND dive_targets.refresh truncated post-send MUST ALL return the exact 3 unknown fields with 1x dispatch (zero replay)!
  const selBefore = s1SelectCount;
  const truncToolSelect = await service.executeTool('dive_targets', { action: 'select', targetId: 'local:monitor-1' }, {});
  assert.equal(truncToolSelect.isError, true);
  const truncToolSelectParsed = JSON.parse(truncToolSelect.output);
  assert.equal(truncToolSelectParsed.code, 'delivery_unknown_after_send');
  assert.equal(truncToolSelectParsed.deliveryStatus, 'unknown');
  assert.equal(truncToolSelectParsed.remoteRequestSent, true);
  assert.equal(s1SelectCount, selBefore + 1, 'Truncated dive_targets.select MUST dispatch once (no replay)');

  const truncPanelSelect = await service.handlePanelRequest('select', { targetId: 'local:primary' }, {}, { fromHumanPanel: true });
  assert.equal(truncPanelSelect.ok, false);
  assert.equal(truncPanelSelect.code, 'delivery_unknown_after_send');
  assert.equal(truncPanelSelect.deliveryStatus, 'unknown');
  assert.equal(truncPanelSelect.remoteRequestSent, true);
  assert.equal(s1SelectCount, selBefore + 2, 'Truncated panel select MUST dispatch once (no replay)');

  const refBefore = s1RefreshCount;
  const truncRefresh = await service.executeTool('dive_targets', { action: 'refresh' }, {});
  assert.equal(truncRefresh.isError, true);
  const truncRefreshParsed = JSON.parse(truncRefresh.output);
  assert.equal(truncRefreshParsed.code, 'delivery_unknown_after_send');
  assert.equal(truncRefreshParsed.deliveryStatus, 'unknown');
  assert.equal(truncRefreshParsed.remoteRequestSent, true);
  assert.equal(s1RefreshCount, refBefore + 1, 'Truncated dive_targets.refresh MUST dispatch once (no replay)');

  // 1b3. H6 + B03-R3: Read-only state MUST make 0 set_control_policy calls; explicit truncated setControlPolicy write OR truncated post-sync snapshot refresh MUST BOTH fail explicitly!
  const polBefore = s1PolicyCount;
  const readOnlySt = await service.handlePanelRequest('state', { fast: true }, {
    settings: { autoYield: true, deadbandPx: 74 },
  }, { fromHumanPanel: true });
  assert.equal(readOnlySt.ok, true);
  assert.equal(s1PolicyCount, polBefore, 'Read-only state MUST NOT emit set_control_policy');

  mode = 'truncate_policy_write';
  const truncPolicyWrite = await service.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    autoYield: true,
    deadbandPx: 74,
  }, {}, { fromHumanPanel: true });
  assert.equal(truncPolicyWrite.ok, false, 'Truncated set_control_policy MUST NOT return ok:true');
  assert.equal(truncPolicyWrite.code, 'delivery_unknown_after_send');
  assert.equal(truncPolicyWrite.deliveryStatus, 'unknown');
  assert.equal(truncPolicyWrite.remoteRequestSent, true);
  assert.equal(s1PolicyCount, polBefore + 1);

  mode = 'truncate_policy_refresh';
  const truncPolicyRefresh = await service.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    autoYield: true,
    deadbandPx: 77,
  }, {}, { fromHumanPanel: true });
  assert.equal(truncPolicyRefresh.ok, false, 'Truncated post-write snapshot refresh MUST NOT return ok:true with stale pre-write snapshot');
  assert.equal(truncPolicyRefresh.code, 'delivery_unknown_after_send');
  assert.equal(truncPolicyRefresh.deliveryStatus, 'unknown');
  assert.equal(truncPolicyRefresh.remoteRequestSent, true);
  assert.equal(s1PolicyCount, polBefore + 2);
  mode = 'normal';

  // 1c. B09-R2: Trusted panel human action MUST attach host_token on outbound Rust act envelope
  mode = 'capture_panel_act_token';
  const panelTokRes = await service.handlePanelRequest('action', {
    targetId: 'local:primary',
    inputEnvelope: { kind: 'key_down', key: ' ', code: 'Space' },
  }, {}, { fromHumanPanel: true });
  assert.equal(panelTokRes.ok, true, JSON.stringify(panelTokRes));
  assert.equal(lastPanelActHostToken, tok1, 'Trusted human panel act MUST carry host_token');
  mode = 'normal';

  // 2. C01: Local diagnostics from lifecycle 401 & snapshot preserve verbatim details (no post-decode regex rewriting),
  // while transient credential input is still cleared in memory after issue_credential_ref and never written to disk!
  snapshotEchoSecret = secretPw;
  const credBody = { op: 'connect', target: 'vnc:10.0.0.5:5900', transientCredential: { vncPassword: secretPw } };
  const lc401 = await service.handlePanelRequest('lifecycle', credBody, {}, { fromHumanPanel: true });
  assert.equal(lc401.ok, false);
  assert.equal(lc401.code, 'auth_401');
  assert.equal(lc401.message.includes('[REDACTED]'), false, `Local diagnostic must not be regex-rewritten: ${lc401.message}`);
  assert.equal(lc401.receipt.record.connection.reason.includes('[REDACTED]'), false);
  assert.equal(lc401.snapshot.records[0].connection.reason.includes('[REDACTED]'), false);
  assert.equal(credBody.transientCredential.vncPassword, undefined, 'Transient credential input must still be cleared in memory');
  snapshotEchoSecret = null;

  // 2b. Short 2-character password error preserves error code and verbatim message without corruption.
  mode = 'short_secret_401';
  const shortCredBody = { op: 'connect', target: 'vnc:10.0.0.5:5900', transientCredential: { vncPassword: shortPw } };
  const shortLc = await service.handlePanelRequest('lifecycle', shortCredBody, {}, { fromHumanPanel: true });
  assert.equal(shortLc.ok, false);
  assert.equal(shortLc.code, 'auth_401', 'Error code must be preserved');
  assert.equal(shortLc.message.includes(shortPw), true, `Local diagnostic must remain verbatim: ${shortLc.message}`);
  assert.equal(shortLc.receipt.error_message.includes(shortPw), true);
  mode = 'normal';

  // 2c. Password "primary" colliding with business target key "local:primary" leaves business target key intact so dive_observe("local:primary") succeeds!
  mode = 'colliding_primary_401';
  const collidingBody = { op: 'connect', target: 'vnc:10.0.0.5:5900', transientCredential: { vncPassword: collidingPw } };
  const collidingLc = await service.handlePanelRequest('lifecycle', collidingBody, {}, { fromHumanPanel: true });
  assert.equal(collidingLc.ok, false);
  assert.equal(collidingLc.code, 'auth_401');
  mode = 'normal';

  const postCollidingState = await service.handlePanelRequest('state', {}, {}, { fromHumanPanel: true });
  assert.equal(postCollidingState.ok, true);
  assert.equal(postCollidingState.capabilities.transientCredentials, true, 'Fixture peer advertising credentials.transient_ref.v1 MUST negotiate transientCredentials === true');
  assert.equal(
    postCollidingState.snapshot.records.some((r) => r.key === 'local:primary'),
    true,
    `Business target key "local:primary" MUST NOT be corrupted: ${JSON.stringify(postCollidingState.snapshot.records.map((r) => r.key))}`,
  );
  observeValidPng = true;
  const postCollidingObs = await service.executeTool('dive_observe', { targetId: 'local:primary' }, {});
  observeValidPng = false;
  assert.notEqual(postCollidingObs.isError, true, `dive_observe("local:primary") MUST succeed after "${collidingPw}" password error: ${postCollidingObs.output}`);

  // 3. emergency_stop 500 preserves verbatim local diagnostic message and error code.
  const estop500 = await service.handlePanelRequest('emergency_stop', { latched: true }, {}, { fromHumanPanel: true });
  assert.equal(estop500.ok, false);
  assert.equal(estop500.code, 'internal_500');
  assert.equal(estop500.message.includes('[REDACTED]'), false);

  // 4. B08a: Pre-Ready EOF MUST reject with stream_closed_before_ready (NEVER fabricate Ready / jpeg / epoch 0)
  mode = 'stream_eof_before_ready';
  await assert.rejects(
    () => service.openPanelStream('screen', { targetId: 'local:primary' }, {
      signal: new AbortController().signal,
      sendBinary() {},
      sendText() {},
    }, {}),
    (err) => err?.code === 'stream_closed_before_ready',
  );

  // 5. B08b: Unexpected EOF AFTER real Ready MUST emit { type: 'lost', reason: 'stream_eof' }
  mode = 'stream_eof_after_ready';
  const lostEvents = [];
  const lostAc = new AbortController();
  const openedLost = await service.openPanelStream('screen', { targetId: 'local:primary' }, {
    signal: lostAc.signal,
    sendBinary() {},
    sendText(m) { lostEvents.push(m); },
  }, {});
  assert.equal(openedLost.result.epoch, 4);
  const lostDeadline = Date.now() + 2000;
  while (!lostEvents.some((e) => e?.type === 'lost') && Date.now() < lostDeadline) {
    await new Promise((r) => setTimeout(r, 20));
  }
  const lostMsg = lostEvents.find((e) => e?.type === 'lost');
  assert.ok(lostMsg, `Expected lost event after post-Ready EOF, got: ${JSON.stringify(lostEvents)}`);
  assert.equal(lostMsg.reason, 'stream_eof');
  openedLost.onClose();
  assert.equal(getEventListeners(lostAc.signal, 'abort').length, 0);

  // 6. B11: Corrupt non-PNG frame with overlay='grid' MUST fail with grid_overlay_failed (never swallow error)
  const badGrid = await service.executeTool('dive_observe', { targetId: 'local:primary', overlay: 'grid' }, {});
  assert.equal(badGrid.isError, true);
  assert.equal(JSON.parse(badGrid.output).code, 'grid_overlay_failed');

  // 7. B05b: issue_credential_ref post-send disconnect with simultaneous runtime.json rollover MUST NOT replay onto Server 2!
  mode = 'cred_drop_with_rollover';
  const s1Before = s1CredCount;
  const rolloverRes = await service.handlePanelRequest('lifecycle', {
    op: 'connect',
    target: 'vnc:10.0.0.5:5900',
    transientCredential: { vncPassword: secretPw },
  }, {}, { fromHumanPanel: true });
  assert.equal(rolloverRes.ok, false);
  assert.equal(rolloverRes.code, 'delivery_unknown_after_send');
  assert.equal(s1CredCount - s1Before, 1, 'Server 1 must receive issue_credential_ref exactly once');
  assert.equal(s2CredCount, 0, 'Server 2 MUST NEVER receive replayed issue_credential_ref after post-send drop');

  // 8. Symmetric negative counterexample: legacy peer whose handshake_ack omits credentials.transient_ref.v1
  //    MUST negotiate handshaked:true, snapshot:true, and transientCredentials:false!
  const epLegacyCaps = makeUniqueEndpoint(tmpDir, 'legacy-caps');
  const instLegacyCaps = randomUUID();
  const legacyRuntimeFile = path.join(tmpDir, 'legacy-caps.runtime.json');
  const legacyCapsServer = await startFaultInjectionServer(epLegacyCaps, async (env) => {
    const req = env.request;
    if (req.op === 'handshake') {
      return {
        type: 'handshake_ack',
        payload: {
          ...handshakeFixture,
          runtime_instance: instLegacyCaps,
          pid: 3003,
          capabilities: handshakeFixture.capabilities.filter((c) => c !== 'credentials.transient_ref.v1'),
        },
      };
    }
    if (req.op === 'snapshot') {
      const cloned = structuredClone(snapshotFixture);
      cloned.runtime_instance = instLegacyCaps;
      return { type: 'snapshot', payload: cloned };
    }
    return { type: 'error', payload: { code: 'unsupported', message: req.op } };
  });
  t.after(async () => { await legacyCapsServer.close(); });
  await writeRuntimeDiscoveryFile(legacyRuntimeFile, {
    endpoint: epLegacyCaps,
    runtimeInstance: instLegacyCaps,
    hostToken: tok1,
    pid: 3003,
  });
  const legacyCapsTransport = createNativeDeviceIpcTransport({ runtimeFile: legacyRuntimeFile, env: {} });
  const legacyCapsAdapter = createDeviceRuntimeAdapter({ transport: legacyCapsTransport, clientName: 'kiki-dive' });
  const legacyCapsService = createDiveService({ deviceRuntimeAdapter: legacyCapsAdapter, dataDir: tmpDir });
  t.after(async () => { await legacyCapsService.dispose().catch(() => {}); });
  const legacyCapsState = await legacyCapsService.handlePanelRequest('state', {}, {}, { fromHumanPanel: true });
  assert.equal(legacyCapsState.ok, true);
  assert.equal(legacyCapsState.driverBackend, 'cua-devices', 'Legacy peer handshake MUST succeed (not offline early-return)');
  assert.equal(legacyCapsState.capabilities.lifecycle, true);
  assert.equal(legacyCapsState.capabilities.screenV2, true);
  assert.equal(
    legacyCapsState.capabilities.transientCredentials,
    false,
    'transientCredentials MUST be false when server handshake_ack lacks credentials.transient_ref.v1',
  );
  assert.equal(legacyCapsAdapter.getNegotiatedCapabilities().handshaked, true);
  assert.equal(legacyCapsAdapter.getNegotiatedCapabilities().transientCredentials, false);

  // Zero plaintext secret written anywhere in tmpDir
  for (const f of await readdir(tmpDir)) {
    const content = await readFile(path.join(tmpDir, f), 'utf8').catch(() => '');
    assert.equal(content.includes(secretPw), false, `Plaintext secret leaked into ${f}`);
  }
  assert.equal(
    redactIpcDiagnostic('查询 https://host/test?ticket=123456&query=x'),
    '查询 https://host/test?ticket=123456&query=x',
    'redactIpcDiagnostic must pass local diagnostics through verbatim',
  );
  if (activeScreenSocket && !activeScreenSocket.destroyed) activeScreenSocket.destroy();
});

test('W3B-05: B12 E5/E12 latency budgets under 350ms slow real Rust pipe + F07 AbortSignal socket teardown + standalone entry.mjs zero-leak exit against real Rust', async (t) => {
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'kiki-dive-w3b-b12-f07-'));
  t.after(async () => { await rm(tmpDir, { recursive: true, force: true }).catch(() => {}); });

  const runtimeFile = path.join(tmpDir, 'device-ipc.runtime.json');
  const realEp = makeUniqueEndpoint(tmpDir, 'b12-real');
  const slowEp = makeUniqueEndpoint(tmpDir, 'b12-slow');
  const tok = 'b12-tok';

  const rust = await startRealRustDeviceServer({ endpoint: realEp, hostToken: tok, twoMonitors: false });
  t.after(async () => { await rust.close(); });

  let delayEnabled = true;
  const slowProxy = await startTransparentPipeProxy(slowEp, realEp, {
    delayMs: () => (delayEnabled ? 350 : 0),
  });
  t.after(async () => { await slowProxy.close(); });

  await writeRuntimeDiscoveryFile(runtimeFile, {
    endpoint: slowEp,
    runtimeInstance: rust.runtimeInstance,
    hostToken: tok,
    pid: rust.pid,
  });

  const transport = createNativeDeviceIpcTransport({ runtimeFile, env: {} });
  const adapter = createDeviceRuntimeAdapter({ transport, clientName: 'kiki-dive' });
  const service = createDiveService({ deviceRuntimeAdapter: adapter, dataDir: tmpDir, homeDir: tmpDir, cliRepoRoot: tmpDir, env: {} });
  const slots = createDiveSlotHandlers(service);
  t.after(async () => { await service.dispose().catch(() => {}); });

  // B12a: Cold E5 (waitBudgetMs: 0) MUST return immediately (<80ms) even when Rust pipe delays 350ms!
  const tColdE5 = Date.now();
  const coldE5 = await slots['E5:prompt-context']({ toolContext: 'cold' }, {});
  const coldE5Ms = Date.now() - tColdE5;
  assert.ok(coldE5Ms < 80, `Cold E5 exceeded 0ms budget: ${coldE5Ms}ms`);
  assert.deepEqual(coldE5.sections, []);

  // B12b: E12 server-gui-slots (waitBudgetMs: 0) MUST return immediately (<80ms) under 350ms slow pipe!
  const tE12 = Date.now();
  const e12Cold = await slots['E12:server-gui-slots']({ kind: 'describe' }, {});
  const e12Ms = Date.now() - tE12;
  assert.ok(e12Ms < 80, `E12 exceeded 0ms budget: ${e12Ms}ms`);
  assert.ok(Array.isArray(e12Cold.guiSlots));

  // B12c: Active E5 (waitBudgetMs: 200) MUST cut off at ~200ms (<300ms) rather than hanging 350ms+!
  const tWarmE5 = Date.now();
  await slots['E5:prompt-context']({ toolContext: 'active' }, {});
  const warmE5Ms = Date.now() - tWarmE5;
  assert.ok(warmE5Ms < 300, `Warm E5 exceeded 200ms budget: ${warmE5Ms}ms`);

  // Once background snapshot settles, E5 hits cache with real Rust target!
  delayEnabled = false;
  const settleDeadline = Date.now() + 2000;
  let warmText = '';
  while (Date.now() < settleDeadline) {
    const res = await slots['E5:prompt-context']({ toolContext: 'active' }, {});
    warmText = res?.sections?.[0]?.content || '';
    if (warmText.includes('local:primary')) break;
    await new Promise((r) => setTimeout(r, 30));
  }
  assert.ok(warmText.includes('local:primary'), `Expected cached real Rust target in E5, got: ${warmText}`);

  // F07: AbortSignal immediately drops in-flight watch socket with 0 lingering listeners
  const watchAc = new AbortController();
  const watchStream = adapter.watch({ signal: watchAc.signal });
  const nextEventPromise = watchStream.next();
  await new Promise((r) => setTimeout(r, 40));
  watchAc.abort(new Error('cancel_watch'));
  await nextEventPromise.catch(() => null);
  watchStream.close();
  assert.equal(getEventListeners(watchAc.signal, 'abort').length, 0);

  // Standalone entry.mjs subprocess boots against REAL Rust DeviceIpcServer, lists real targets, and exits 0 cleanly
  await writeRuntimeDiscoveryFile(runtimeFile, {
    endpoint: realEp,
    runtimeInstance: rust.runtimeInstance,
    hostToken: tok,
    pid: rust.pid,
  });
  const entryUrl = pathToFileURL(path.join(PLUGIN_ROOT, 'entry.mjs')).href;
  const script = `
    const entry = await import(${JSON.stringify(entryUrl)});
    const tools = new Map();
    entry.register({ registerTool: (def, fn) => tools.set(def.name, fn) });
    await entry.activate({});
    const out = JSON.parse((await tools.get('dive_targets')({ action: 'list' }, {})).output);
    if (!out.ok || out.driverBackend !== 'cua-devices' || out.runtimeInstance !== ${JSON.stringify(rust.runtimeInstance)}) {
      console.error('UNEXPECTED', out);
      process.exit(2);
    }
    await entry.deactivate();
  `;
  const childRes = await new Promise((resolve, reject) => {
    const child = spawn(process.execPath, ['--input-type=module', '-e', script], {
      env: {
        ...process.env,
        KIKI_DIVE_DEVICE_RUNTIME_FILE: runtimeFile,
        KIKI_DIVE_DEVICE_IPC_ENDPOINT: '',
      },
      stdio: ['ignore', 'pipe', 'pipe'],
      windowsHide: true,
    });
    let stderr = '';
    child.stderr.on('data', (d) => { stderr += d.toString(); });
    const timer = setTimeout(() => {
      try { child.kill(); } catch {}
      reject(new Error(`Standalone entry.mjs hung after deactivate() (stderr=${stderr})`));
    }, 5000);
    child.once('exit', (code) => {
      clearTimeout(timer);
      resolve({ code, stderr });
    });
  });
  assert.equal(childRes.code, 0, `Standalone entry.mjs failed: ${childRes.stderr}`);

  // Discovery path & mtime-cached read helper check
  assert.equal(
    resolveDeviceRuntimeFilePath({ env: {}, homeDir: tmpDir }),
    path.join(tmpDir, '.kikidive', 'run', 'device-ipc.runtime.json'),
  );
  const disc = readDeviceRuntimeDiscovery({ runtimeFile, env: {} });
  assert.equal(disc.found, true);
  assert.equal(disc.endpoint, realEp);
  assert.equal(disc.hostToken, tok);
});

test('W3C-01: @msgpack/msgpack 3.1.3 wire-format parity (BigInt/integer boundaries, undefined/-0, __proto__, binary views, ext, strict errors, depth 128/129, real Rust rmp_serde round-trip, PNG + 32B media frame)', async () => {
  const binPath = ensureRealRustHarness();

  // 1. Integer / BigInt wire tags and real Rust rmp_serde round-trip.
  const encTag = (v) => encodeMsgPack(v)[0];
  assert.equal(encTag(0xffffffff), 0xce, 'u32 max must encode as uint32');
  assert.equal(encTag(2 ** 32), 0xcf, '2^32 number must project to uint64');
  assert.equal(encTag(Number.MAX_SAFE_INTEGER), 0xcf, 'MAX_SAFE_INTEGER must project to uint64');
  assert.equal(encTag(-0x80000000), 0xd2, '-2^31 must encode as int32');
  assert.equal(encTag(-2147483649), 0xd3, '-2^31-1 number must project to int64');
  assert.equal(encTag(Number.MIN_SAFE_INTEGER), 0xd3, 'MIN_SAFE_INTEGER must project to int64');
  assert.equal(encTag(0xffffffffffffffffn), 0xcf);
  assert.equal(encTag(-0x8000000000000000n), 0xd3);
  assert.equal(encTag(2 ** 53), 0xcb, 'unsafe JS integer 2^53 encodes float64');
  assert.equal(encTag(-0), 0xcb, '-0 must encode float64');
  assert.throws(
    () => encodeMsgPack(0x10000000000000000n),
    (err) => err instanceof RangeError && /uint64 overflow/i.test(err.message),
  );
  assert.throws(
    () => encodeMsgPack(-0x8000000000000001n),
    (err) => err instanceof RangeError && /int64 underflow/i.test(err.message),
  );

  const boundsInput = [
    [4294967296, 9007199254740991, 9007199254740992n, 0xffffffffffffffffn],
    [-2147483649, -9007199254740991, -9007199254740992n, -0x8000000000000000n],
  ];
  const rustEcho = execFileSync(binPath, ['bounds'], {
    input: Buffer.from(encodeMsgPack(boundsInput)),
    cwd: REPO_ROOT,
    windowsHide: true,
  });
  const boundsDecoded = decodeMsgPack(new Uint8Array(rustEcho));
  assert.deepEqual(boundsDecoded, [
    [4294967296, 9007199254740991, 9007199254740992n, 18446744073709551615n],
    [-2147483649, -9007199254740991, -9007199254740992n, -9223372036854775808n],
  ]);
  assert.equal(typeof boundsDecoded[0][0], 'number');
  assert.equal(typeof boundsDecoded[0][2], 'bigint', '2^53 beyond MAX_SAFE_INTEGER must stay bigint');
  assert.equal(boundsDecoded[0][3], 18446744073709551615n);
  assert.equal(boundsDecoded[1][3], -9223372036854775808n);
  assert.equal(decodeMsgPack(encodeMsgPack(-2147483649)), -2147483649);
  assert.equal(decodeMsgPack(encodeMsgPack(-2147483648)), -2147483648);
  assert.equal(decodeMsgPack(encodeMsgPack(4294967296)), 4294967296);
  assert.equal(decodeMsgPack(new Uint8Array([0xcf, 0, 0x20, 0, 0, 0, 0, 0, 0])), 9007199254740992n);
  assert.equal(decodeMsgPack(new Uint8Array([0xcf, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff])), 0xffffffffffffffffn);
  assert.equal(decodeMsgPack(new Uint8Array([0xd3, 0x80, 0, 0, 0, 0, 0, 0, 0])), -0x8000000000000000n);

  // 2. undefined semantics: object omit, array nil, Map omit
  const undefEncoded = encodeMsgPack({
    keep: 1,
    drop: undefined,
    arr: [1, undefined, 3],
    map: new Map([['m1', 1], ['gone', undefined], ['m2', 2]]),
  });
  const undefDecoded = decodeMsgPack(undefEncoded);
  assert.deepEqual(undefDecoded, { keep: 1, arr: [1, null, 3], map: { m1: 1, m2: 2 } });
  assert.equal('drop' in undefDecoded, false, 'undefined object property must be omitted');
  assert.equal('gone' in undefDecoded.map, false, 'undefined Map entry must be omitted');
  assert.deepEqual(Array.from(encodeMsgPack([undefined])), [0x91, 0xc0]);

  // 3. -0 float64 round-trip (JS and REAL Rust f64 echo)
  const negZeroEncoded = encodeMsgPack(-0);
  assert.equal(negZeroEncoded[0], 0xcb);
  assert.equal(Object.is(decodeMsgPack(negZeroEncoded), -0), true);
  const negZeroRustEcho = execFileSync(binPath, ['scalar_f64'], {
    input: Buffer.from(negZeroEncoded),
    cwd: REPO_ROOT,
    windowsHide: true,
  });
  assert.equal(Object.is(decodeMsgPack(new Uint8Array(negZeroRustEcho)), -0), true);

  // 4. __proto__: decode raw map + encode own __proto__ property, no prototype pollution
  const protoWire = new Uint8Array([
    0x82,
    0xa9, ...Buffer.from('__proto__', 'latin1'),
    0x81, 0xa8, ...Buffer.from('polluted', 'latin1'), 0xc3,
    0xa1, 0x61, 0x01,
  ]);
  const protoDecoded = decodeMsgPack(protoWire);
  assert.equal(Object.getPrototypeOf(protoDecoded), Object.prototype, 'decoded __proto__ map must not change prototype');
  assert.equal(Object.prototype.polluted, undefined);
  assert.equal(({}).polluted, undefined);
  assert.deepEqual(Object.keys(protoDecoded).sort(), ['__proto__', 'a']);
  assert.equal(Object.getOwnPropertyDescriptor(protoDecoded, '__proto__').enumerable, true);
  assert.deepEqual(protoDecoded['__proto__'], { polluted: true });
  assert.equal(protoDecoded.a, 1);

  const ownProtoObj = { a: 1 };
  Object.defineProperty(ownProtoObj, '__proto__', {
    value: { nested: 2 },
    enumerable: true,
    writable: true,
    configurable: true,
  });
  const ownProtoRoundTrip = decodeMsgPack(encodeMsgPack(ownProtoObj));
  assert.equal(Object.getPrototypeOf(ownProtoRoundTrip), Object.prototype);
  assert.deepEqual(Object.keys(ownProtoRoundTrip).sort(), ['__proto__', 'a']);
  assert.deepEqual(ownProtoRoundTrip['__proto__'], { nested: 2 });
  assert.equal(ownProtoRoundTrip.a, 1);
  const jsonProto = JSON.parse('{"__proto__":123,"b":2}');
  const jsonProtoBack = decodeMsgPack(encodeMsgPack(jsonProto));
  assert.equal(Object.getPrototypeOf(jsonProtoBack), Object.prototype);
  assert.equal(Object.getOwnPropertyDescriptor(jsonProtoBack, '__proto__').value, 123);
  assert.equal(jsonProtoBack.b, 2);

  // 5. Binary views with non-zero byteOffset, ArrayBuffer, decoded copy isolation
  const backing = new Uint8Array(64 * 1024);
  backing.set([0, 0, 10, 20, 30, 40, 0, 0], 8);
  const subView = backing.subarray(10, 14);
  assert.equal(subView.byteOffset, 10);
  assert.deepEqual(decodeMsgPack(encodeMsgPack(subView)), new Uint8Array([10, 20, 30, 40]));
  const i16Backing = new ArrayBuffer(16);
  new Uint8Array(i16Backing).set([9, 9, 1, 2, 3, 4, 0, 0]);
  const i16Slice = new Int16Array(i16Backing, 2, 2);
  assert.equal(i16Slice.byteOffset, 2);
  assert.deepEqual(decodeMsgPack(encodeMsgPack(i16Slice)), new Uint8Array([1, 2, 3, 4]));
  const arrayBuffer = new Uint8Array([5, 6, 7, 8]).buffer;
  assert.deepEqual(decodeMsgPack(encodeMsgPack(arrayBuffer)), new Uint8Array([5, 6, 7, 8]));

  const largeBacking = new Uint8Array(256 * 1024);
  largeBacking.set([0xc4, 0x04, 1, 2, 3, 4], 4096);
  const decodedBin = decodeMsgPack(largeBacking.subarray(4096, 4102));
  assert.equal(decodedBin instanceof Uint8Array, true);
  assert.equal(Buffer.isBuffer(decodedBin), false);
  assert.deepEqual(decodedBin, new Uint8Array([1, 2, 3, 4]));
  assert.notEqual(decodedBin.buffer, largeBacking.buffer);
  assert.equal(decodedBin.buffer.byteLength, 4);
  assert.equal(decodedBin.byteOffset, 0);
  largeBacking[4098] = 99;
  assert.deepEqual(decodedBin, new Uint8Array([1, 2, 3, 4]));

  // 6. Ext types -> { extType, data } with independent copied Uint8Array, plus encode round-trip
  const rawExtBacking = new Uint8Array(64);
  rawExtBacking.set([0xd4, 0x05, 0x41], 10);
  const extDecoded = decodeMsgPack(rawExtBacking.subarray(10, 13));
  assert.deepEqual(extDecoded, { extType: 5, data: new Uint8Array([0x41]) });
  assert.equal(extDecoded.data.buffer.byteLength, 1);
  rawExtBacking[12] = 0x7f;
  assert.equal(extDecoded.data[0], 0x41);
  assert.deepEqual(decodeMsgPack(new Uint8Array([0xd4, 0xfb, 0x41])), { extType: -5, data: new Uint8Array([0x41]) });
  assert.deepEqual(decodeMsgPack(new Uint8Array([0xc7, 0x03, 0x07, 1, 2, 3])), { extType: 7, data: new Uint8Array([1, 2, 3]) });
  assert.deepEqual(decodeMsgPack(new Uint8Array([0xd6, 0xff, 1, 2, 3, 4])), { extType: -1, data: new Uint8Array([1, 2, 3, 4]) });
  const extEncoded = encodeMsgPack({ extType: 5, data: new Uint8Array([1, 2, 3]) });
  assert.deepEqual(Array.from(extEncoded.subarray(0, 3)), [0xc7, 0x03, 0x05]);
  assert.deepEqual(decodeMsgPack(extEncoded), { extType: 5, data: new Uint8Array([1, 2, 3]) });

  // 7. Strict error mapping: DeviceIpcError('invalid_msgpack_frame' / 'invalid_msgpack_encode')
  const assertDecodeErr = (bytes, pattern) => {
    assert.throws(
      () => decodeMsgPack(bytes),
      (err) => err instanceof DeviceIpcError && err.code === 'invalid_msgpack_frame' && pattern.test(err.message),
    );
  };
  assertDecodeErr(new Uint8Array(0), /empty/i);
  assertDecodeErr(new Uint8Array([0xda, 0x00, 0x10, 0x41]), /truncat|insufficient/i);
  assertDecodeErr(new Uint8Array([0xc6, 0x00, 0x00, 0x00, 0x10, 1, 2]), /truncat|insufficient/i);
  assertDecodeErr(new Uint8Array([0x01, 0x02]), /trailing/i);
  assertDecodeErr(new Uint8Array([0xc1]), /reserved/i);
  assertDecodeErr(new Uint8Array([0xa2, 0xff, 0xfe]), /UTF-8/i);
  assertDecodeErr(new Uint8Array([0x81, 0xa1, 0xff, 0x01]), /UTF-8/i);
  assert.throws(
    () => decodeMsgPack('not-bytes'),
    (err) => err instanceof DeviceIpcError && err.code === 'invalid_msgpack_frame',
  );

  // 8. Depth boundary: 128 containers pass / 129 containers error for BOTH encode and decode,
  // including extension scalars (`{ extType, data }`) and empty containers (`[]`, `{}`, `Map`).
  const wrap = (levels, leaf) => {
    let v = leaf;
    for (let i = 0; i < levels; i += 1) v = [v];
    return v;
  };
  const unwrap = (v) => {
    let cur = v;
    let levels = 0;
    while (Array.isArray(cur) && cur.length === 1) {
      levels += 1;
      cur = cur[0];
    }
    return { levels, leaf: cur };
  };
  const depth128Bytes = encodeMsgPack(wrap(128, 42));
  const depth128Unwrapped = unwrap(decodeMsgPack(depth128Bytes));
  assert.equal(depth128Unwrapped.levels, 128);
  assert.equal(depth128Unwrapped.leaf, 42);

  // C02: 128 containers + extension scalar (`0x91 × 128 + 0xd4 0x01 0x01`) MUST round-trip losslessly!
  const raw128Ext = new Uint8Array([...Array(128).fill(0x91), 0xd4, 0x01, 0x01]);
  const decoded128Ext = unwrap(decodeMsgPack(raw128Ext));
  assert.equal(decoded128Ext.levels, 128);
  assert.deepEqual(decoded128Ext.leaf, { extType: 1, data: new Uint8Array([1]) });
  const encoded128Ext = encodeMsgPack(wrap(128, { extType: 1, data: new Uint8Array([1]) }));
  assert.deepEqual(encoded128Ext, raw128Ext, '128-level ext scalar must encode to exact wire bytes');
  assert.deepEqual(unwrap(decodeMsgPack(encoded128Ext)).leaf, { extType: 1, data: new Uint8Array([1]) });

  // C02: 127 containers + empty container (`[]`, `{}`, `Map`) = 128 containers total -> BOTH encode and decode PASS!
  assert.equal(unwrap(decodeMsgPack(encodeMsgPack(wrap(127, [])))).levels, 127);
  assert.deepEqual(unwrap(decodeMsgPack(encodeMsgPack(wrap(127, [])))).leaf, []);
  assert.deepEqual(unwrap(decodeMsgPack(encodeMsgPack(wrap(127, {})))).leaf, {});
  assert.deepEqual(unwrap(decodeMsgPack(encodeMsgPack(wrap(127, new Map())))).leaf, {});

  // C02: 129 containers (scalar, ext scalar, or empty `[]`/`{}`/`Map`) MUST reject consistently on BOTH encode and decode!
  for (const tooDeepVal of [
    wrap(129, 42),
    wrap(129, { extType: 1, data: new Uint8Array([1]) }),
    wrap(128, []),
    wrap(128, {}),
    wrap(128, new Map()),
  ]) {
    assert.throws(
      () => encodeMsgPack(tooDeepVal),
      (err) => err instanceof DeviceIpcError && err.code === 'invalid_msgpack_encode' && /depth/i.test(err.message),
    );
  }
  for (const tooDeepWire of [
    new Uint8Array([...Array(129).fill(0x91), 0x2a]),
    new Uint8Array([...Array(129).fill(0x91), 0xd4, 0x01, 0x01]),
    new Uint8Array([...Array(128).fill(0x91), 0x90]),
    new Uint8Array([...Array(128).fill(0x91), 0x80]),
    new Uint8Array([...Array(128).fill(0x91), 0xdc, 0x00, 0x00]),
    new Uint8Array([...Array(128).fill(0x91), 0xde, 0x00, 0x00]),
  ]) {
    assert.throws(
      () => decodeMsgPack(tooDeepWire),
      (err) => err instanceof DeviceIpcError && err.code === 'invalid_msgpack_frame' && /depth/i.test(err.message),
    );
  }

  // 9. Real PNG screenshot + 32B header media frame round-trip
  const realPng = createSyntheticSurfacePng(320, 180);
  const pngRound = decodeMsgPack(encodeMsgPack(new Uint8Array(realPng)));
  assert.equal(pngRound instanceof Uint8Array, true);
  assert.equal(Buffer.from(pngRound).equals(realPng), true);
  const dim = parsePngDimensions(pngRound);
  assert.equal(dim.width, 320);
  assert.equal(dim.height, 180);
  const header32 = new Uint8Array(32);
  header32.set([0x4b, 0x44, 0x02]); // KD\x02
  for (let i = 3; i < 32; i += 1) header32[i] = i;
  const mediaPayload = new Uint8Array(2048);
  for (let i = 0; i < mediaPayload.length; i += 1) mediaPayload[i] = (i * 37) & 0xff;
  const mediaWire = new Uint8Array(32 + mediaPayload.length);
  mediaWire.set(header32, 0);
  mediaWire.set(mediaPayload, 32);
  const mediaDecoded = decodeMsgPack(encodeMsgPack({
    type: 'screen_frame',
    payload: { frame: 'media', payload: { wire_bytes: mediaWire } },
  }));
  assert.equal(mediaDecoded.payload.payload.wire_bytes instanceof Uint8Array, true);
  assert.equal(mediaDecoded.payload.payload.wire_bytes.byteLength, 32 + mediaPayload.length);
  assert.equal(Buffer.from(mediaDecoded.payload.payload.wire_bytes).equals(Buffer.from(mediaWire)), true);
  assert.deepEqual(Array.from(mediaDecoded.payload.payload.wire_bytes.subarray(0, 3)), [0x4b, 0x44, 0x02]);
});

test('W3C-02: REAL Rust DeviceIpcServer server-side grid overlay negotiation (observe.overlay.grid.v1 / applied_overlay, no double paint, format preserved) + legacy daemon JS fallback & corrupt PNG error', async (t) => {
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'kiki-dive-w3c-grid-'));
  t.after(async () => { await rm(tmpDir, { recursive: true, force: true }).catch(() => {}); });

  const runtimeFile = path.join(tmpDir, 'device-ipc.runtime.json');
  const directEp = makeUniqueEndpoint(tmpDir, 'grid-direct');
  const tapEp = makeUniqueEndpoint(tmpDir, 'grid-tap');
  const hostToken = 'w3c-grid-tok';

  const rust = await startRealRustDeviceServer({ endpoint: directEp, hostToken, twoMonitors: false });
  t.after(async () => { await rust.close(); });

  const wireRequests = [];
  const tap = await startTransparentPipeProxy(tapEp, directEp, {
    onClientFrame(wireReq) { wireRequests.push(wireReq); },
  });
  t.after(async () => { await tap.close(); });

  await writeRuntimeDiscoveryFile(runtimeFile, {
    endpoint: tapEp,
    runtimeInstance: rust.runtimeInstance,
    hostToken,
    pid: rust.pid,
  });

  const transport = createNativeDeviceIpcTransport({ runtimeFile, env: {} });
  const adapter = createDeviceRuntimeAdapter({ transport, clientName: 'kiki-dive' });
  const service = createDiveService({ deviceRuntimeAdapter: adapter, dataDir: tmpDir });
  t.after(async () => { await service.dispose().catch(() => {}); });

  // 1. Handshake advertises observe.overlay.grid.v1 -> negotiated capability true
  const ack = await adapter.ensureHandshake();
  assert.equal(
    ack.capabilities.includes('observe.overlay.grid.v1'),
    true,
    `handshake must advertise observe.overlay.grid.v1, got: ${JSON.stringify(ack.capabilities)}`,
  );
  assert.equal(adapter.hasCapability('observe.overlay.grid.v1'), true);
  const negCaps = adapter.getNegotiatedCapabilities();
  assert.equal(negCaps.handshaked, true);
  assert.equal(negCaps.observeGridOverlay, true);
  const stateRes = await service.handlePanelRequest('state', {}, {}, { fromHumanPanel: true });
  assert.equal(stateRes.ok, true);
  assert.equal(stateRes.capabilities.observeGridOverlay, true);

  const parseObserveTool = (toolRes) => {
    assert.notEqual(toolRes.isError, true, `dive_observe failed: ${JSON.stringify(toolRes.output)}`);
    const parts = Array.isArray(toolRes.output) ? toolRes.output : [];
    const textPart = parts.find((p) => p?.type === 'text');
    const imagePart = parts.find((p) => p?.type === 'image_url');
    const meta = JSON.parse(textPart.text);
    const url = imagePart?.imageUrl?.url || '';
    const b64 = url.includes(',') ? url.slice(url.indexOf(',') + 1) : '';
    return { meta, bytes: Buffer.from(b64, 'base64') };
  };

  // 2. Plain observe (no overlay) has applied_overlay null and omits wire overlay field
  const wireBeforePlain = wireRequests.length;
  const plainObs = parseObserveTool(await service.executeTool('dive_observe', { targetId: 'local:primary' }, {}));
  assert.equal(plainObs.meta.applied_overlay, null);
  assert.equal(plainObs.meta.mimeType, 'image/png');
  const plainWire = wireRequests.slice(wireBeforePlain).map((r) => r.request).filter((r) => r.op === 'observe');
  assert.ok(plainWire.length >= 1, 'plain observe must hit Rust server');
  assert.equal(Object.prototype.hasOwnProperty.call(plainWire[0], 'overlay'), false, 'plain observe must omit overlay field');
  const plainRgba = decodePngToRgba(plainObs.bytes);
  assert.equal(plainRgba.width, 1280);
  assert.equal(plainRgba.height, 720);
  assert.equal(plainObs.meta.imageSize.width, 1280);
  assert.equal(plainObs.meta.imageSize.height, 720);

  // 3. dive_observe({ overlay: 'grid' }) sends overlay:'grid' and returns applied_overlay:'grid' painted by Rust
  const wireBeforeGrid = wireRequests.length;
  const gridObs = parseObserveTool(await service.executeTool('dive_observe', { targetId: 'local:primary', overlay: 'grid' }, {}));
  assert.equal(gridObs.meta.overlay, 'grid');
  assert.equal(gridObs.meta.applied_overlay, 'grid');
  assert.equal(gridObs.meta.mimeType, 'image/png');
  const gridWire = wireRequests.slice(wireBeforeGrid).map((r) => r.request).filter((r) => r.op === 'observe');
  assert.ok(gridWire.length >= 1);
  assert.equal(gridWire[0].overlay, 'grid');
  assert.equal(gridWire[0].options?.encoding, 'png');

  const gridRgba = decodePngToRgba(gridObs.bytes);
  assert.equal(gridRgba.width, 1280);
  assert.equal(gridRgba.height, 720);
  const gx = Math.round((500 / 1000) * (1280 - 1));
  const gy = Math.round((500 / 1000) * (720 - 1));
  const pxOff = (gy * 1280 + gx) * 4;
  assert.notDeepEqual(
    Array.from(gridRgba.rgba.subarray(pxOff, pxOff + 4)),
    Array.from(plainRgba.rgba.subarray(pxOff, pxOff + 4)),
    'grid major line pixel must differ from ungridded frame',
  );
  let diffPixels = 0;
  for (let i = 0; i < gridRgba.rgba.length; i += 4) {
    if (
      gridRgba.rgba[i] !== plainRgba.rgba[i]
      || gridRgba.rgba[i + 1] !== plainRgba.rgba[i + 1]
      || gridRgba.rgba[i + 2] !== plainRgba.rgba[i + 2]
      || gridRgba.rgba[i + 3] !== plainRgba.rgba[i + 3]
    ) {
      diffPixels += 1;
    }
  }
  assert.ok(diffPixels > 1000, `expected substantial grid pixel diff, got ${diffPixels}`);

  // Direct adapter observe with overlay:'grid' yields same single-painted raster
  const directGridFrame = await adapter.observe({
    target: 'local:primary',
    options: { passive: true, encoding: 'png', include_accessibility: false },
    overlay: 'grid',
  });
  assert.equal(directGridFrame.applied_overlay, 'grid');
  const directGridRgba = decodePngToRgba(Buffer.from(directGridFrame.bytes));
  assert.deepEqual(
    Buffer.from(gridRgba.rgba),
    Buffer.from(directGridRgba.rgba),
    'dive_observe grid frame must equal single Rust-painted raster',
  );
  assert.equal(
    Buffer.from(gridObs.bytes).equals(Buffer.from(directGridFrame.bytes)),
    true,
    'service must pass Rust-encoded PNG through untouched',
  );

  // Double-paint counterexample: JS applyGridOverlayToPng on already-gridded PNG differs at line pixels
  const doubleRgba = decodePngToRgba(applyGridOverlayToPng(gridObs.bytes));
  assert.equal(
    Buffer.from(doubleRgba.rgba).equals(Buffer.from(gridRgba.rgba)),
    false,
    'double-painted frame must differ from single-painted frame',
  );
  assert.notDeepEqual(
    Array.from(doubleRgba.rgba.subarray(pxOff, pxOff + 4)),
    Array.from(gridRgba.rgba.subarray(pxOff, pxOff + 4)),
    'service must not double-paint Rust-gridded PNG',
  );

  // 4. format:'jpeg' + overlay:'grid' preserves requested format and applies Rust grid
  const jpegGridObs = parseObserveTool(await service.executeTool(
    'dive_observe',
    { targetId: 'local:primary', overlay: 'grid', format: 'jpeg', quality: 85 },
    {},
  ));
  assert.equal(jpegGridObs.meta.mimeType, 'image/jpeg');
  assert.equal(jpegGridObs.meta.applied_overlay, 'grid');
  assert.deepEqual(Array.from(jpegGridObs.bytes.subarray(0, 2)), [0xff, 0xd8], 'must be real JPEG bytes');

  // 5. Legacy daemon (handshake lacks observe.overlay.grid.v1) smooth JS fallback paints once + corrupt PNG error
  const currentHandshake = await loadRustFixture('handshake_ack.json');
  assert.equal(currentHandshake.capabilities.includes('observe.overlay.grid.v1'), true, 'current golden fixture must advertise observe.overlay.grid.v1');
  const legacyHandshake = {
    ...currentHandshake,
    capabilities: currentHandshake.capabilities.filter((c) => c !== 'observe.overlay.grid.v1'),
  };
  assert.equal(legacyHandshake.capabilities.includes('observe.overlay.grid.v1'), false, 'legacy handshake must omit observe.overlay.grid.v1');
  const snapshotFixture = await loadRustFixture('snapshot_l0.json');
  const legacyEp = makeUniqueEndpoint(tmpDir, 'legacy-grid');
  const legacyInst = randomUUID();
  const legacyRuntimeFile = path.join(tmpDir, 'legacy-grid.runtime.json');
  const legacyPng = createSyntheticSurfacePng(240, 140);
  let legacyServeBadPng = false;
  const legacyObserveRequests = [];
  const legacyServer = await startFaultInjectionServer(legacyEp, async (env) => {
    const req = env.request;
    if (req.op === 'handshake') {
      return { type: 'handshake_ack', payload: { ...legacyHandshake, runtime_instance: legacyInst, pid: 4004 } };
    }
    if (req.op === 'snapshot') {
      const cloned = structuredClone(snapshotFixture);
      cloned.runtime_instance = legacyInst;
      return { type: 'snapshot', payload: cloned };
    }
    if (req.op === 'observe') {
      legacyObserveRequests.push(req);
      return {
        type: 'observed',
        payload: {
          frame_ref: {
            binding: { runtime_instance: legacyInst, key: 'local:primary', connection_generation: 1, geometry_rev: 1 },
            observation_id: 1,
            source_seq: 1,
            captured_at_ms: Date.now(),
            passive: false,
            transform: {
              source_px: [240, 140],
              delivered_px: [240, 140],
              content_rect: { x: 0, y: 0, width: 240, height: 140 },
              crop_bounds: null,
              rotation: 0,
            },
          },
          encoding: 'png',
          width: 240,
          height: 140,
          bytes: legacyServeBadPng ? new Uint8Array([0xde, 0xad, 0xbe, 0xef]) : new Uint8Array(legacyPng),
          pointer: null,
          active_window_title: null,
        },
      };
    }
    return { type: 'error', payload: { code: 'unsupported', message: req.op } };
  });
  t.after(async () => { await legacyServer.close(); });
  await writeRuntimeDiscoveryFile(legacyRuntimeFile, {
    endpoint: legacyEp,
    runtimeInstance: legacyInst,
    hostToken: 'legacy-tok',
    pid: 4004,
  });
  const legacyTransport = createNativeDeviceIpcTransport({ runtimeFile: legacyRuntimeFile, env: {} });
  const legacyAdapter = createDeviceRuntimeAdapter({ transport: legacyTransport, clientName: 'kiki-dive' });
  const legacyService = createDiveService({ deviceRuntimeAdapter: legacyAdapter, dataDir: tmpDir });
  t.after(async () => { await legacyService.dispose().catch(() => {}); });

  const legacyAck = await legacyAdapter.ensureHandshake();
  assert.equal(legacyAck.capabilities.includes('observe.overlay.grid.v1'), false);
  assert.equal(legacyAdapter.getNegotiatedCapabilities().observeGridOverlay, false);
  const legacyState = await legacyService.handlePanelRequest('state', {}, {}, { fromHumanPanel: true });
  assert.equal(legacyState.capabilities.observeGridOverlay, false);

  const legacyGridObs = parseObserveTool(await legacyService.executeTool(
    'dive_observe',
    { targetId: 'local:primary', overlay: 'grid', format: 'jpeg' },
    {},
  ));
  assert.equal(legacyGridObs.meta.applied_overlay, null);
  assert.equal(legacyObserveRequests.length, 1);
  assert.equal(
    Object.prototype.hasOwnProperty.call(legacyObserveRequests[0], 'overlay'),
    false,
    'legacy daemon request must omit overlay',
  );
  assert.equal(legacyObserveRequests[0].options?.encoding, 'png', 'legacy fallback must request PNG');
  const expectedJsGrid = applyGridOverlayToPng(legacyPng);
  const expectedRgba = decodePngToRgba(expectedJsGrid);
  const actualLegacyRgba = decodePngToRgba(legacyGridObs.bytes);
  assert.deepEqual(
    Buffer.from(actualLegacyRgba.rgba),
    Buffer.from(expectedRgba.rgba),
    'legacy JS fallback must paint grid exactly once',
  );
  const doubleJsRgba = decodePngToRgba(applyGridOverlayToPng(legacyGridObs.bytes));
  assert.equal(
    Buffer.from(doubleJsRgba.rgba).equals(Buffer.from(actualLegacyRgba.rgba)),
    false,
    'single JS fallback paint must differ from double JS paint',
  );

  legacyServeBadPng = true;
  const legacyBadPngRes = await legacyService.executeTool('dive_observe', { targetId: 'local:primary', overlay: 'grid' }, {});
  assert.equal(legacyBadPngRes.isError, true);
  const legacyBadPngErr = JSON.parse(legacyBadPngRes.output);
  assert.equal(legacyBadPngErr.code, 'grid_overlay_failed');
});

test('W3C-03: C01 verbatim IPC diagnostics (URL ticket/Chinese/numbers + own __proto__ on request & watch stream), X01 explicit deadbandPx:0 -> Rust DeviceRuntime 4-state parity, and RUSTCUA_CONFIG_DIR runtime discovery', async (t) => {
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'kiki-dive-w3c-r1-'));
  t.after(async () => { await rm(tmpDir, { recursive: true, force: true }).catch(() => {}); });

  // 1. RUSTCUA_CONFIG_DIR discovery priority: KIKIDIVE_HOME > RUSTCUA_CONFIG_DIR > ~/.kikidive
  const customCfgDir = path.join(tmpDir, 'custom-rustcua-cfg');
  const kikiHomeDir = path.join(tmpDir, 'custom-kikidive-home');
  assert.equal(
    resolveDeviceRuntimeFilePath({ env: { RUSTCUA_CONFIG_DIR: customCfgDir }, homeDir: tmpDir }),
    path.join(path.resolve(customCfgDir), 'run', 'device-ipc.runtime.json'),
    'RUSTCUA_CONFIG_DIR alone must resolve to <dir>/run/device-ipc.runtime.json',
  );
  assert.equal(
    resolveDeviceRuntimeFilePath({
      env: { KIKIDIVE_HOME: kikiHomeDir, RUSTCUA_CONFIG_DIR: customCfgDir },
      homeDir: tmpDir,
    }),
    path.join(path.resolve(kikiHomeDir), 'run', 'device-ipc.runtime.json'),
    'KIKIDIVE_HOME must take precedence over RUSTCUA_CONFIG_DIR',
  );
  assert.equal(
    resolveDeviceRuntimeFilePath({ env: {}, homeDir: tmpDir }),
    path.join(path.resolve(tmpDir), '.kikidive', 'run', 'device-ipc.runtime.json'),
    'Neither env var set must fall back to ~/.kikidive/run/device-ipc.runtime.json',
  );

  // 2. C01: Real Named Pipe exchange & watch stream preserve verbatim ticket URL, Chinese, numbers, and own __proto__ without prototype mutation
  const diagEp = makeUniqueEndpoint(tmpDir, 'c01-diag');
  const diagInst = randomUUID();
  const diagRuntimeFile = path.join(tmpDir, 'c01-diag.runtime.json');
  const diagText = '查询 https://host/test?ticket=123456&query=x 状态码=502';
  const handshakeFixture = await loadRustFixture('handshake_ack.json');

  const diagServer = await startFaultInjectionServer(diagEp, async (env, { sendFrame, end }) => {
    const req = env.request;
    if (req.op === 'handshake') {
      return { type: 'handshake_ack', payload: { ...handshakeFixture, runtime_instance: diagInst, pid: 5005 } };
    }
    if (req.op === 'error_probe') {
      return { type: 'error', payload: { code: 'adapter_failure', message: diagText, count: 42 } };
    }
    if (req.op === 'proto_probe') {
      const payload = Object.assign(
        Object.defineProperty({}, '__proto__', {
          value: { tag: 'own-key', code: 7 },
          enumerable: true,
          writable: true,
          configurable: true,
        }),
        { message: diagText, count: 99 },
      );
      return { type: 'proto_ack', payload };
    }
    if (req.op === 'watch') {
      const evPayload = Object.assign(
        Object.defineProperty({}, '__proto__', {
          value: { stream: true },
          enumerable: true,
          writable: true,
          configurable: true,
        }),
        { type: 'diagnostic_event', message: diagText, seq: 1 },
      );
      sendFrame({ type: 'watch_event', payload: evPayload });
      end();
      return undefined;
    }
    return { type: 'error', payload: { code: 'unsupported', message: req.op } };
  });
  t.after(async () => { await diagServer.close(); });

  await writeRuntimeDiscoveryFile(diagRuntimeFile, {
    endpoint: diagEp,
    runtimeInstance: diagInst,
    hostToken: 'c01-tok',
    pid: 5005,
  });

  const diagTransport = createNativeDeviceIpcTransport({ runtimeFile: diagRuntimeFile, env: {} });
  t.after(() => diagTransport.dispose());

  const errRes = await diagTransport.exchange({
    protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
    request: { op: 'error_probe' },
  });
  assert.equal(errRes.type, 'error');
  assert.equal(errRes.payload.message, diagText, 'Request error diagnostic URL/Chinese/numbers must remain verbatim');
  assert.equal(errRes.payload.count, 42);

  const protoRes = await diagTransport.exchange({
    protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
    request: { op: 'proto_probe' },
  });
  assert.equal(Object.getPrototypeOf(protoRes.payload), Object.prototype, 'Response payload prototype must stay Object.prototype');
  assert.equal(Object.prototype.hasOwnProperty.call(protoRes.payload, '__proto__'), true, 'Own __proto__ key must survive exchange');
  assert.deepEqual(protoRes.payload['__proto__'], { tag: 'own-key', code: 7 });
  assert.equal(protoRes.payload.message, diagText);
  assert.equal(protoRes.payload.count, 99);

  const watchEvents = [];
  for await (const ev of diagTransport.watch({ afterRev: 0, scope: 'default' })) {
    watchEvents.push(ev);
  }
  assert.equal(watchEvents.length, 1);
  assert.equal(Object.getPrototypeOf(watchEvents[0]), Object.prototype, 'Stream event prototype must stay Object.prototype');
  assert.equal(Object.prototype.hasOwnProperty.call(watchEvents[0], '__proto__'), true, 'Own __proto__ key must survive watch stream');
  assert.deepEqual(watchEvents[0]['__proto__'], { stream: true });
  assert.equal(watchEvents[0].message, diagText);

  // 3. X01: Real entry.mjs -> handlePanelRequest('state') -> Named Pipe -> REAL Rust DeviceRuntime
  // Verify all 4 policy states: explicit 0 (deadbandPx & takeoverThresholdPx), explicit 1, omitted (default 48), and autoYield=false.
  const rustEp = makeUniqueEndpoint(tmpDir, 'x01-rust');
  const rustTok = 'x01-host-tok';
  const rust = await startRealRustDeviceServer({ endpoint: rustEp, hostToken: rustTok, twoMonitors: false });
  t.after(async () => { await rust.close(); });

  const x01ConfigDir = path.join(tmpDir, 'x01-cfg');
  const x01RuntimeFile = path.join(x01ConfigDir, 'run', 'device-ipc.runtime.json');
  mkdirSync(path.dirname(x01RuntimeFile), { recursive: true });
  await writeRuntimeDiscoveryFile(x01RuntimeFile, {
    endpoint: rustEp,
    runtimeInstance: rust.runtimeInstance,
    hostToken: rustTok,
    pid: rust.pid,
  });

  const prevRustcuaConfigDir = process.env.RUSTCUA_CONFIG_DIR;
  const prevKikidiveHome = process.env.KIKIDIVE_HOME;
  const prevRuntimeFileEnv = process.env.KIKI_DIVE_DEVICE_RUNTIME_FILE;
  delete process.env.KIKIDIVE_HOME;
  delete process.env.KIKI_DIVE_DEVICE_RUNTIME_FILE;
  process.env.RUSTCUA_CONFIG_DIR = x01ConfigDir;
  const entry = await import(`../entry.mjs?x01=${Date.now()}`);
  t.after(async () => {
    await entry.deactivate?.().catch(() => {});
    if (prevRustcuaConfigDir === undefined) delete process.env.RUSTCUA_CONFIG_DIR;
    else process.env.RUSTCUA_CONFIG_DIR = prevRustcuaConfigDir;
    if (prevKikidiveHome === undefined) delete process.env.KIKIDIVE_HOME;
    else process.env.KIKIDIVE_HOME = prevKikidiveHome;
    if (prevRuntimeFileEnv === undefined) delete process.env.KIKI_DIVE_DEVICE_RUNTIME_FILE;
    else process.env.KIKI_DIVE_DEVICE_RUNTIME_FILE = prevRuntimeFileEnv;
  });

  await entry.activate({
    dataDir: path.join(tmpDir, 'x01-data'),
    settings: { deviceIpcEndpoint: '' },
  });

  const stReadOnly = await entry.handlePanelRequest('state', {}, {});
  assert.equal(stReadOnly.ok, true);
  assert.equal(stReadOnly.driverBackend, 'cua-devices', 'entry.mjs must discover Rust runtime via RUSTCUA_CONFIG_DIR');

  // State 1a: explicit deadbandPx: 0 + autoYield: true -> Rust MUST receive & store auto_yield=true, deadband_px=0 (NOT 48!)
  const stZeroDeadband = await entry.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    autoYield: true,
    deadbandPx: 0,
  }, {});
  assert.equal(stZeroDeadband.ok, true);
  assert.equal(stZeroDeadband.snapshot.records.find((r) => r.key === 'local:primary').control.policy.auto_yield, true);
  assert.equal(stZeroDeadband.snapshot.records.find((r) => r.key === 'local:primary').control.policy.deadband_px, 0);
  let rustPolicy = (await rust.state()).control_primary.policy;
  assert.equal(rustPolicy.auto_yield, true);
  assert.equal(rustPolicy.deadband_px, 0, 'Explicit deadbandPx:0 MUST arrive at Rust DeviceRuntime as 0');

  // State 1b: explicit takeoverThresholdPx: 0 + autoYield: true -> Rust MUST store auto_yield=true, deadband_px=0
  const stZeroThreshold = await entry.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    autoYield: true,
    takeoverThresholdPx: 0,
  }, {});
  assert.equal(stZeroThreshold.ok, true);
  rustPolicy = (await rust.state()).control_primary.policy;
  assert.equal(rustPolicy.auto_yield, true);
  assert.equal(rustPolicy.deadband_px, 0, 'Explicit takeoverThresholdPx:0 MUST arrive at Rust DeviceRuntime as 0');

  // State 2: explicit deadbandPx: 1 + autoYield: true -> Rust stores true / 1
  const stOne = await entry.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    autoYield: true,
    deadbandPx: 1,
  }, {});
  assert.equal(stOne.ok, true);
  rustPolicy = (await rust.state()).control_primary.policy;
  assert.equal(rustPolicy.auto_yield, true);
  assert.equal(rustPolicy.deadband_px, 1);

  // State 3 (F2): partial update { autoYield: true } with threshold omitted MUST preserve existing deadband_px (1) instead of resetting it!
  const stOmitted = await entry.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    autoYield: true,
  }, {});
  assert.equal(stOmitted.ok, true);
  rustPolicy = (await rust.state()).control_primary.policy;
  assert.equal(rustPolicy.auto_yield, true);
  assert.equal(rustPolicy.deadband_px, 1, 'F2: omitted threshold on partial setControlPolicy must preserve authoritative deadband_px=1');

  // State 4: autoYield: false -> Rust stores false / 0
  const stDisabled = await entry.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    autoYield: false,
    deadbandPx: 0,
  }, {});
  assert.equal(stDisabled.ok, true);
  rustPolicy = (await rust.state()).control_primary.policy;
  assert.equal(rustPolicy.auto_yield, false);
  assert.equal(rustPolicy.deadband_px, 0);
});

test('W3C-04 (63a Closure Real Rust E2E): createInputRouter -> handlePanelRequest -> DeviceIpcServer DOWN/MOVE/UP zero epoch_revoked + [move,press,move,release], finished Human/Soft re-begins, partial setControlPolicy preserves autoYield, and E-Stop permits dive_run(mode=observe) while blocking execute', async (t) => {
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'w3c04-real-rust-h1-f2-d05-'));
  t.after(() => rm(tmpDir, { recursive: true, force: true }).catch(() => {}));

  const rustEp = makeUniqueEndpoint(tmpDir, 'w3c04-rust');
  const rustTok = 'w3c04-host-tok';
  const rust = await startRealRustDeviceServer({ endpoint: rustEp, hostToken: rustTok, twoMonitors: false });
  t.after(async () => { await rust.close(); });

  const runtimeFile = path.join(tmpDir, 'device-ipc.runtime.json');
  await writeRuntimeDiscoveryFile(runtimeFile, {
    endpoint: rustEp,
    runtimeInstance: rust.runtimeInstance,
    hostToken: rustTok,
    pid: rust.pid,
  });

  const transport = createNativeDeviceIpcTransport({ runtimeFile, env: {} });
  const adapter = createDeviceRuntimeAdapter({ transport, clientName: 'kiki-dive' });
  const service = createDiveService({
    deviceRuntimeAdapter: adapter,
    dataDir: tmpDir,
    homeDir: tmpDir,
    cliRepoRoot: tmpDir,
    env: {},
  });
  t.after(async () => { await service.dispose().catch(() => {}); });

  // Establish active frame on real Rust LocalDesktopAdapter
  const obsRes = await service.executeTool('dive_observe', { targetId: 'local:primary' }, {});
  assert.notEqual(obsRes.isError, true, `Initial observe failed: ${obsRes.output}`);
  await rust.cmd('enable_last_actor_wins');

  const initSnap = await adapter.snapshot();
  const primaryRec = initSnap.records.find((r) => r.key === 'local:primary');
  assert.ok(primaryRec);
  const startEpoch = Number(primaryRec.control.epoch || 0);
  const geomRev = Number(primaryRec.geometry?.rev || 0);

  const layout = { offsetX: 0, offsetY: 0, width: 1280, height: 720, rotation: 0 };
  const geometry = { sourceWidth: 1280, sourceHeight: 720, contentRect: { x: 0, y: 0, width: 1280, height: 720 }, rotation: 0 };

  const emitted = [];
  const router = createInputRouter({
    onEmitInput(env) { emitted.push(env); },
  });
  router.setSessionPhase('streaming');
  router.setControlState({ holder: primaryRec.control.holder, kind: primaryRec.control.kind, emergencyLatched: false });
  router.setBinding({
    targetKey: 'local:primary',
    subscriptionId: 'sub-w3c04-1',
    epoch: 1,
    geometryRev: geomRev,
    leaseEpoch: startEpoch,
  });

  const beforeCalls = (await rust.state()).calls.length;

  // 1) H1: Real DOWN -> sustained hold (>150ms, proving persistent gesture socket does NOT immediately control_eof) -> MOVE -> UP
  const panelCtx = { panelSessionId: 'w3c04-panel-sess-1' };
  const d1 = router.handlePointerDown({ pointerId: 1, uiX: 384, uiY: 216, layout, geometry });
  assert.equal(d1.accepted, true);
  assert.equal(d1.softPreempt, true);
  const resDown = await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: d1.envelope }, panelCtx, { fromHumanPanel: true });
  assert.equal(resDown.ok, true, `DOWN failed: ${JSON.stringify(resDown)}`);
  assert.ok(resDown.control?.epoch > startEpoch, 'DOWN human_preempt_begin must advance epoch');
  assert.equal(
    transport.hasGestureControl({ target: 'local:primary', sessionId: 'sub-w3c04-1' }),
    true,
    'Transport MUST keep human_preempt_begin control socket open after ACK',
  );
  router.setControlState({ holder: resDown.control.holder, kind: resDown.control.kind });
  router.setBinding({ leaseEpoch: resDown.control.epoch });

  // Wait 180ms to prove the gesture stays active on real Rust (no premature 1ms control_eof!)
  await new Promise((r) => setTimeout(r, 180));
  const stateDuringHold = await rust.state();
  assert.equal(stateDuringHold.has_active_gesture, true, 'Real Rust gesture MUST stay active during sustained hold');

  // While human holds pointer down, Agent write MUST be rejected (zero writes added to FakeDesktop)
  const callsDuringHoldBefore = stateDuringHold.calls.length;
  const agentDuringHold = await service.executeTool('dive_act', {
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 500, y: 500 }],
    overrideHumanTakeover: true,
    observeAfter: false,
  }, {});
  assert.equal(agentDuringHold.isError, true, 'Agent write during active human hold must be rejected');
  assert.equal(JSON.parse(agentDuringHold.output).code, 'human_takeover_active');
  assert.equal((await rust.state()).calls.length, callsDuringHoldBefore, 'Zero Agent actions may reach FakeDesktop while human holds pointer');

  const m1 = router.handlePointerMove({ pointerId: 1, uiX: 640, uiY: 360, layout, geometry });
  assert.equal(m1.accepted, true);
  assert.equal(m1.envelope.leaseEpoch, resDown.control.epoch, 'MOVE envelope MUST carry updated post-DOWN leaseEpoch');
  const resMove = await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: m1.envelope }, panelCtx, { fromHumanPanel: true });
  assert.equal(resMove.ok, true, `MOVE failed (must NOT get epoch_revoked): ${JSON.stringify(resMove)}`);

  const u1 = router.handlePointerUp({ pointerId: 1, uiX: 640, uiY: 360, layout, geometry });
  assert.equal(u1.accepted, true);
  assert.equal(u1.envelope.leaseEpoch, resDown.control.epoch, 'UP envelope MUST carry updated post-DOWN leaseEpoch');
  const resUp = await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: u1.envelope }, panelCtx, { fromHumanPanel: true });
  assert.equal(resUp.ok, true, `UP failed (must NOT get epoch_revoked): ${JSON.stringify(resUp)}`);
  assert.equal(
    transport.hasGestureControl({ target: 'local:primary', sessionId: 'sub-w3c04-1' }),
    false,
    'Transport MUST close held gesture control socket after human_gesture_end succeeds',
  );
  assert.equal((await rust.state()).has_active_gesture, false, 'Real Rust gesture MUST end cleanly after UP');
  if (resUp.control) {
    router.setControlState({ holder: resUp.control.holder, kind: resUp.control.kind });
    router.setBinding({ leaseEpoch: resUp.control.epoch });
  }

  const afterGesture1Calls = (await rust.state()).calls.slice(beforeCalls);
  const extractOpName = (c) => (typeof c === 'string' ? c : Object.keys(c || {})[0] || String(c));
  const gesture1Ops = afterGesture1Calls.map(extractOpName);
  assert.deepEqual(gesture1Ops, ['move', 'press', 'move', 'release']);

  // 1b) H2 Tri-state under last_actor_wins=true on real Rust:
  // Finished Human/Soft + law=true: overrideHumanTakeover=false MUST explicitly yield (0 writes!),
  // whereas omitted overrideHumanTakeover naturally reclaims!
  const beforeExplicitYieldCalls = (await rust.state()).calls.length;
  const agentExplicitYield = await service.executeTool('dive_act', {
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 400, y: 400 }],
    overrideHumanTakeover: false,
    observeAfter: false,
  }, {});
  assert.equal(agentExplicitYield.isError, true, 'H2: overrideHumanTakeover=false MUST yield even when last_actor_wins=true');
  assert.equal(JSON.parse(agentExplicitYield.output).code, 'human_takeover_active');
  assert.equal((await rust.state()).calls.length, beforeExplicitYieldCalls, 'H2: overrideHumanTakeover=false MUST execute 0 writes on FakeDesktop');

  const agentAutoReclaim = await service.executeTool('dive_act', {
    targetId: 'local:primary',
    actions: [{ kind: 'click', x: 400, y: 400 }],
    observeAfter: false,
  }, {});
  assert.notEqual(agentAutoReclaim.isError, true, `H2: omitted overrideHumanTakeover must follow law=true and reclaim: ${agentAutoReclaim.output}`);
  assert.ok((await rust.state()).calls.length > beforeExplicitYieldCalls, 'H2: omitted overrideHumanTakeover reclaim MUST reach FakeDesktop');

  // Re-sync router binding after agent reclaim advanced epoch
  const postReclaimSnap = await adapter.snapshot();
  const postReclaimRec = postReclaimSnap.records.find((r) => r.key === 'local:primary');
  router.setControlState({ holder: postReclaimRec.control.holder, kind: postReclaimRec.control.kind });
  router.setBinding({ leaseEpoch: postReclaimRec.control.epoch });

  // 1c) H1 Control-socket abnormal EOF auto-releases gesture on real Rust without human_gesture_end
  const waitForGestureInactive = async (label) => {
    const deadline = Date.now() + 2000;
    while (Date.now() < deadline) {
      if (!(await rust.state()).has_active_gesture) return;
      await new Promise((r) => setTimeout(r, 25));
    }
    assert.fail(`${label}: real Rust gesture remained active after EOF`);
  };
  await adapter.humanPreemptBegin({
    target: 'local:primary',
    sessionId: 'sess-ctrl-eof',
    ownerId: 'dive-preview',
    cause: 'test_ctrl_eof',
  });
  assert.equal((await rust.state()).has_active_gesture, true);
  assert.equal(transport.closeGestureControl({ target: 'local:primary', sessionId: 'sess-ctrl-eof' }), true);
  await waitForGestureInactive('control_eof');

  // 1d) H1 Screen-stream abnormal EOF (with host_token + session_id) auto-releases gesture on real Rust
  const preScreenSnap = await adapter.snapshot();
  const preScreenRec = preScreenSnap.records.find((r) => r.key === 'local:primary');
  const screenSub = adapter.subscribeScreen({
    binding: {
      key: preScreenRec.key,
      runtime_instance: preScreenSnap.runtime_instance,
      connection_generation: preScreenRec.connection.generation,
      geometry_rev: preScreenRec.geometry.rev,
    },
    offer: { preferredCodecs: ['jpeg'], maxFps: 15 },
    sessionId: 'sess-screen-eof',
  });
  const readyFrame = await screenSub.next();
  assert.equal(readyFrame.done, false);
  assert.equal(readyFrame.value?.kind, 'control');
  assert.equal(readyFrame.value?.message?.type, 'ready');
  await adapter.humanPreemptBegin({
    target: 'local:primary',
    sessionId: 'sess-screen-eof',
    ownerId: 'dive-preview',
    cause: 'test_screen_eof',
  });
  assert.equal((await rust.state()).has_active_gesture, true);
  // Close ONLY the screen stream (leaving the gesture control socket open!) -> Rust ipc.rs:751 MUST end gesture via screen_eof
  screenSub.close();
  await waitForGestureInactive('screen_eof');
  transport.closeGestureControl({ target: 'local:primary', sessionId: 'sess-screen-eof' });

  // Refresh router state before gesture #2
  const preG2Snap = await adapter.snapshot();
  const preG2Rec = preG2Snap.records.find((r) => r.key === 'local:primary');
  router.setControlState({ holder: preG2Rec.control.holder, kind: preG2Rec.control.kind });
  router.setBinding({ leaseEpoch: preG2Rec.control.epoch });

  // 2) H1: After gesture #1 ended, target is in finished Human/Soft. Next DOWN MUST re-begin (softPreempt=true)
  // AND even rapid-fire MOVE/UP emitted BEFORE setBinding finishes MUST succeed without epoch_revoked!
  const beforeGesture2Calls = (await rust.state()).calls.length;
  const d2 = router.handlePointerDown({ pointerId: 2, uiX: 256, uiY: 144, layout, geometry });
  assert.equal(d2.accepted, true);
  assert.equal(d2.softPreempt, true, 'Finished Human/Soft must NOT skip softPreempt on next DOWN');
  // Emit MOVE and UP BEFORE awaiting DOWN (simulating fast browser events before setBinding)
  const m2 = router.handlePointerMove({ pointerId: 2, uiX: 512, uiY: 288, layout, geometry });
  const u2 = router.handlePointerUp({ pointerId: 2, uiX: 512, uiY: 288, layout, geometry });
  const r2Down = await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: d2.envelope }, panelCtx, { fromHumanPanel: true });
  const r2Move = await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: m2.envelope }, panelCtx, { fromHumanPanel: true });
  const r2Up = await service.handlePanelRequest('action', { targetId: 'local:primary', inputEnvelope: u2.envelope }, panelCtx, { fromHumanPanel: true });
  assert.equal(r2Down.ok, true, `Gesture 2 DOWN failed: ${JSON.stringify(r2Down)}`);
  assert.equal(r2Move.ok, true, `Gesture 2 rapid MOVE failed: ${JSON.stringify(r2Move)}`);
  assert.equal(r2Up.ok, true, `Gesture 2 rapid UP failed: ${JSON.stringify(r2Up)}`);
  const gesture2Ops = (await rust.state()).calls.slice(beforeGesture2Calls).map(extractOpName);
  assert.ok(gesture2Ops.some((op) => /release|up/i.test(op)), `Gesture 2 must deliver real release: ${JSON.stringify(gesture2Ops)}`);

  // 3) F2: Partial setControlPolicy({ policy: { deadbandPx: 123 } }) MUST preserve authoritative auto_yield:true & last_actor_wins:false
  await rust.cmd('preset_policy');
  const beforeF2 = (await rust.state()).control_primary.policy;
  assert.equal(beforeF2.auto_yield, true);
  assert.equal(beforeF2.deadband_px, 81);
  assert.equal(beforeF2.last_actor_wins, false);

  const partialPolicyRes = await service.handlePanelRequest('setControlPolicy', {
    targetId: 'local:primary',
    policy: { deadbandPx: 123 },
  }, {}, { fromHumanPanel: true });
  assert.equal(partialPolicyRes.ok, true, JSON.stringify(partialPolicyRes));
  const afterF2 = (await rust.state()).control_primary.policy;
  assert.equal(afterF2.auto_yield, true, 'F2: partial deadbandPx update MUST preserve auto_yield=true');
  assert.equal(afterF2.deadband_px, 123, 'F2: partial deadbandPx update MUST set deadband_px=123');
  assert.equal(afterF2.last_actor_wins, false, 'F2: partial deadbandPx update MUST preserve last_actor_wins=false');

  // 4) D-05: Under real Rust emergency_latched=true, dive_run(mode="observe") passes pre-check while mode="execute" is blocked!
  await rust.cmd('estop');
  const missingCliCtx = { settings: { cliBinaryPath: path.join(tmpDir, 'nonexistent-cli-bin') } };
  const observeRunUnderEstop = await service.executeTool('dive_run', {
    contract: {
      schema_version: 2,
      engine: 'byok',
      provider: 'vision-lab',
      model: 'reader',
      target: 'local:desktop',
      goal: 'Read screen text while estop is latched',
      mode: 'observe',
      allowed_side_effects: [],
      acceptance_criteria: [{ id: 'c1', description: 'read only', check: { kind: 'text_contains', text: 'ok' } }],
    },
  }, missingCliCtx);
  assert.equal(observeRunUnderEstop.isError, true);
  assert.equal(
    JSON.parse(observeRunUnderEstop.output).error,
    'cli_binary_not_found',
    `D-05: dive_run(mode="observe") MUST bypass emergency_stop_latched pre-check, got: ${observeRunUnderEstop.output}`,
  );

  const executeRunUnderEstop = await service.executeTool('dive_run', {
    contract: {
      schema_version: 2,
      engine: 'byok',
      provider: 'vision-lab',
      model: 'reader',
      target: 'local:desktop',
      goal: 'Click button while estop is latched',
      mode: 'execute',
      allowed_side_effects: ['click'],
      acceptance_criteria: [{ id: 'c1', description: 'write', check: { kind: 'text_contains', text: 'ok' } }],
    },
  }, missingCliCtx);
  assert.equal(executeRunUnderEstop.isError, true);
  assert.equal(
    JSON.parse(executeRunUnderEstop.output).error,
    'emergency_stop_latched',
    `D-05: dive_run(mode="execute") MUST remain blocked under emergency_latched, got: ${executeRunUnderEstop.output}`,
  );
  await rust.cmd('unlatch');
});

async function waitForRuntimeState(rust, check) {
  const deadline = Date.now() + 3000;
  let state;
  do {
    state = await rust.state();
    if (check(state)) return state;
    await new Promise((resolve) => setTimeout(resolve, 10));
  } while (Date.now() < deadline);
  assert.fail(`Rust state did not settle: ${JSON.stringify(state)}`);
}

test('W3D R6-02: same transport A → B releases only the issued lease and retires every socket generation', async (t) => {
  const tmp = await mkdtemp(path.join(os.tmpdir(), 'dive-r6-'));
  const token = randomUUID();
  const servers = [];
  const transport = createNativeDeviceIpcTransport({ env: {}, homeDir: tmp });
  const adapter = createDeviceRuntimeAdapter({ transport, hostToken: token });
  t.after(async () => {
    try { await adapter.dispose(); } finally {
      for (const { proxy, rust } of servers) { await proxy.close(); await rust.close(); }
      await rm(tmp, { recursive: true, force: true });
    }
  });
  for (const label of ['a', 'b']) {
    const endpoint = makeUniqueEndpoint(tmp, label);
    const upstream = makeUniqueEndpoint(tmp, `${label}-real`);
    const rust = await startRealRustDeviceServer({ endpoint: upstream, hostToken: token });
    const seen = [];
    const proxy = await startTransparentPipeProxy(endpoint, upstream, { onClientFrame: (wire) => seen.push(wire.request) });
    servers.push({ rust, proxy, endpoint, seen });
  }
  const [a, b] = servers;
  const target = 'local:primary';
  const claim = { targetKeys: [target] };
  const hold = async (rust) => {
    const screen = adapter.subscribeScreen({ binding: rust.binding, sessionId: 'screen', offer: { preferredCodecs: ['jpeg'] } });
    assert.equal((await screen.next()).value.message.type, 'ready');
    await adapter.humanPreemptBegin({ target, sessionId: 'control' });
    const state = await rust.state();
    assert.equal(state.has_active_gesture, true);
    assert.equal(state.subscribers_primary, 1);
  };
  const retired = (state) => !state.has_active_gesture && !state.subscribers_primary;
  await adapter.configure({ endpoint: a.endpoint });
  await adapter.handshake();
  const old = await adapter.claim(claim);
  assert.equal(old.lease_id, 1);
  assert.equal(old.runtime_instance, a.rust.runtimeInstance);
  await adapter.configure({ endpoint: b.endpoint });
  await adapter.handshake();
  assert.deepEqual(a.seen.filter((r) => r.op === 'release_lease'), [{
    op: 'release_lease', lease_id: 1, runtime_instance: a.rust.runtimeInstance, owner_id: old.owner_id,
  }]);
  assert.notEqual((await a.rust.state()).control_primary.holder, 'agent');
  await assert.rejects(adapter.releaseLease({ leaseId: old.lease_id }), { code: 'invalid_lease' });
  const sameNumber = await adapter.claim(claim);
  assert.equal(sameNumber.lease_id, old.lease_id);
  await assert.rejects(adapter.releaseLease({ leaseId: old.lease_id }), { code: 'invalid_lease' });
  await assert.rejects(adapter.releaseLease({ lease: old }), { code: 'invalid_lease' });
  assert.deepEqual(b.seen.filter((r) => r.op === 'release_lease'), []);
  await adapter.releaseLease({ lease: sameNumber });
  assert.equal(b.seen.at(-1).runtime_instance, b.rust.runtimeInstance);

  await hold(b.rust);
  await adapter.configure({ endpoint: a.endpoint });
  await adapter.handshake();
  await waitForRuntimeState(b.rust, retired);
  for (let cycle = 0; cycle < 2; cycle++) {
    if (cycle) await adapter.configure({ transport, endpoint: a.endpoint });
    await adapter.ensureHandshake();
    await hold(a.rust);
    await Promise.all([adapter.dispose(), adapter.dispose()]);
    await waitForRuntimeState(a.rust, retired);
  }
});

test('W3D F2: one snapshot EOF refuses a partial save, then a healthy retry changes just deadband', async (t) => {
  const tmp = await mkdtemp(path.join(os.tmpdir(), 'dive-f2-'));
  const upstream = makeUniqueEndpoint(tmp, 'policy');
  const endpoint = makeUniqueEndpoint(tmp, 'proxy');
  const rust = await startRealRustDeviceServer({ endpoint: upstream });
  const requests = [];
  let drop = false;
  const proxy = await startTransparentPipeProxy(endpoint, upstream, {
    shouldDropOnce() { const fault = drop; drop = false; return fault; },
    onClientFrame(wire) { requests.push(wire.request.op); },
  });
  const adapter = createDeviceRuntimeAdapter({ transport: createNativeDeviceIpcTransport({ endpoint, env: {}, homeDir: tmp }), hostToken: 'isolated-host-tok' });
  const service = createDiveService({ deviceRuntimeAdapter: adapter, dataDir: tmp });
  t.after(async () => {
    await service.dispose();
    await proxy.close();
    await rust.close();
    await rm(tmp, { recursive: true, force: true });
  });
  await rust.cmd('preset_policy');
  await adapter.handshake();
  const save = () => service.handlePanelRequest('setControlPolicy', { targetId: 'local:primary', policy: { deadbandPx: 123 } });
  drop = true;
  const failed = await save();
  assert.equal(failed.ok, false);
  assert.equal(failed.code, 'transport_before_dispatch');
  assert.deepEqual(requests, ['handshake', 'snapshot']);
  assert.deepEqual((await rust.state()).control_primary.policy, { auto_yield: true, deadband_px: 81, last_actor_wins: false });
  assert.equal((await save()).ok, true);
  assert.equal(requests.filter((op) => op === 'set_control_policy').length, 1);
  assert.deepEqual((await rust.state()).control_primary.policy, { auto_yield: true, deadband_px: 123, last_actor_wins: false });
});

async function withPanelRuntime(t) {
  const tmp = await mkdtemp(path.join(os.tmpdir(), 'dive-h1-'));
  const endpoint = makeUniqueEndpoint(tmp, 'panel');
  const rust = await startRealRustDeviceServer({ endpoint });
  const transport = createNativeDeviceIpcTransport({ endpoint, homeDir: tmp, env: {} });
  const adapter = createDeviceRuntimeAdapter({ transport, hostToken: 'isolated-host-tok' });
  const service = createDiveService({ deviceRuntimeAdapter: adapter, dataDir: tmp });
  t.after(async () => {
    await service.dispose();
    await rust.close();
    await rm(tmp, { recursive: true, force: true });
  });
  const target = 'local:primary';
  async function panel(id, stream = false) {
    const ctx = { panelSessionId: id, sessionId: 'same-host' };
    const subscription = stream && await service.openPanelStream('screen', { targetId: target }, {
      signal: new AbortController().signal, sendText() {}, sendBinary() {},
    }, ctx);
    const data = (await adapter.snapshot()).records.find((r) => r.key === target);
    const router = createInputRouter();
    router.setSessionPhase('streaming');
    router.setControlState(data.control);
    router.setBinding({ targetKey: target, subscriptionId: subscription?.result?.subscriptionId || '',
      epoch: 1, geometryRev: data.geometry.rev, leaseEpoch: data.control.epoch });
    const send = async ({ envelope }) => {
      const result = await service.handlePanelRequest('action', { inputEnvelope: envelope }, ctx, { fromHumanPanel: true });
      assert.equal(result.ok, true, JSON.stringify(result));
      if (result.control) router.setBinding({ leaseEpoch: result.control.epoch });
    };
    const point = { uiX: 100, uiY: 150, layout: { offsetX: 0, offsetY: 0, width: 800, height: 600 },
      geometry: { sourceWidth: 800, sourceHeight: 600 } };
    return {
      down: (button) => send(router.handlePointerDown({ ...point, button })),
      move: () => send(router.handlePointerMove({ ...point, uiX: 200 })),
      up: () => send(router.handlePointerUp({ ...point, uiX: 200 })),
      keyDown: (key) => send(router.handleKeyDown({ key })),
      keyUp: (key) => send(router.handleKeyUp({ key })),
      disconnect: () => subscription ? subscription.onClose() : transport.closeGestureControl({ target, sessionId: id }),
    };
  }
  return { rust, panel, transport };
}

test('W3D H1: controller EOF releases A left only, B stays active, C presses left; L2 stream close preserves lock', async (t) => {
  const { rust, panel, transport } = await withPanelRuntime(t);
  const a = await panel('a');
  const b = await panel('b');
  await a.down('left');
  await b.down('right');
  const before = await rust.state();
  assert.equal(a.disconnect(), true);
  const after = await waitForRuntimeState(rust, (s) => s.n > before.n);
  assert.deepEqual(after.calls.slice(before.n), [{ release: { button: 'left' } }]);
  assert.equal(after.has_active_gesture, true);
  assert.deepEqual(after.held_buttons, ['right']);
  const c = await panel('c');
  await c.down('left');
  assert.equal(c.disconnect(), true);
  assert.equal(b.disconnect(), true);
  await waitForRuntimeState(rust, (s) => !s.has_active_gesture);

  await rust.cmd('manual_lock');
  for (const id of ['one', 'two']) {
    const p = await panel(id, true);
    await p.down('left');
    assert.equal(transport.hasGestureControl(), true);
    const held = await rust.state();
    assert.equal(held.has_active_gesture, true);
    assert.deepEqual(held.calls.at(-1), { press: { button: 'left' } });
    p.disconnect();
    assert.deepEqual(held.held_buttons, ['left']);
    const released = await waitForRuntimeState(rust, (s) => !s.has_active_gesture && s.subscribers_primary === 0 && !s.held_buttons.length);
    assert.deepEqual(released.held_buttons, []);
    assert.equal(released.control_primary.kind, 'manual_lock');
  }
});

test('W3D H1: real keyboard press/release brackets drag, sustained w and stream EOF release', async (t) => {
  const { rust, panel } = await withPanelRuntime(t);
  const p = await panel('keyboard', true);
  const offset = (await rust.state()).n;
  await p.keyDown('Control');
  assert.deepEqual((await rust.state()).calls.slice(offset), [{ key_down: { key: 'Control' } }]);
  await p.down('left');
  await p.move();
  await p.up();
  await p.keyUp('Control');
  assert.deepEqual((await rust.state()).calls.slice(offset).map((c) => Object.keys(c)[0]),
    ['key_down', 'move', 'press', 'move', 'release', 'key_up']);
  await p.keyDown('w');
  await new Promise((r) => setTimeout(r, 120));
  assert.deepEqual((await rust.state()).calls.slice(offset + 6), [{ key_down: { key: 'w' } }]);
  await p.keyUp('w');
  assert.deepEqual((await rust.state()).calls.at(-1), { key_up: { key: 'w' } });
  await p.keyDown('Shift');
  assert.deepEqual((await rust.state()).held_keys, ['Shift']);
  p.disconnect();
  const released = await waitForRuntimeState(rust, (s) => !s.has_active_gesture && !s.held_keys.length);
  assert.deepEqual(released.held_keys, []);
});
