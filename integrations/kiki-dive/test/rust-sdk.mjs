import { execFileSync } from 'node:child_process';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const productRoot = fileURLToPath(new URL('../../../', import.meta.url));

function cargo(cwd, args) {
  return execFileSync('cargo', args, {
    cwd,
    env: { ...process.env, RUSTC_WRAPPER: '' },
    encoding: 'utf8',
    maxBuffer: 64 * 1024 * 1024,
    windowsHide: true,
  });
}

function lockedSdkRoot() {
  const metadata = JSON.parse(cargo(productRoot, ['metadata', '--offline', '--locked', '--format-version', '1']));
  const devices = metadata.packages.filter((pkg) => pkg.name === 'divekit-devices');
  if (devices.length !== 1) throw new Error(`Expected one locked divekit-devices package, found ${devices.length}`);
  return path.resolve(path.dirname(devices[0].manifest_path), '../..');
}

export const sdkRoot = process.env.KIKI_DIVE_TEST_RUST_ROOT
  ? path.resolve(process.env.KIKI_DIVE_TEST_RUST_ROOT)
  : lockedSdkRoot();
export const RUST_FIXTURES_DIR = path.join(sdkRoot, 'crates/divekit-devices/fixtures');

let executable;
export function ensureRealRustHarness() {
  if (executable) return executable;
  const build = cargo(sdkRoot, [
    'build', '--offline', '--locked', '-p', 'divekit-devices', '--features', 'desktop,ipc',
    '--example', 'ipc_test_harness', '--message-format=json',
  ]);
  for (const line of build.trimEnd().split('\n')) {
    const event = JSON.parse(line);
    if (event.reason === 'compiler-artifact' && event.target.name === 'ipc_test_harness' && event.executable) {
      executable = event.executable;
      return executable;
    }
  }
  throw new Error(`Cargo emitted no ipc_test_harness executable from ${sdkRoot}`);
}
