"""Stage the Android server shipped with this product's locked SDK."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys


SHA256 = '84924bd564a1eb6089c872c7521f968058977f91f5ff02514a8c74aff3210f3a'


def stage(destination):
    metadata = subprocess.check_output(
        ['cargo', 'metadata', '--locked', '--format-version', '1'],
        cwd=Path(__file__).resolve().parents[1],
        creationflags=getattr(subprocess, 'CREATE_NO_WINDOW', 0),
    )
    package, = (p for p in json.loads(metadata)['packages'] if p['name'] == 'divekit-devices-android')
    assets = Path(package['manifest_path']).parent / 'assets'
    manifest = assets / 'manifest.json'
    info = json.loads(manifest.read_bytes())
    jar = assets / 'scrcpy-server-v4.0.jar'
    license_file = assets / 'scrcpy-server-LICENSE'
    if (info['version'] != '4.0' or info['filename'] != jar.name or info['license_file'] != license_file.name
            or info['sha256'] != SHA256 or hashlib.sha256(jar.read_bytes()).hexdigest() != SHA256):
        raise SystemExit(f'Invalid scrcpy v4.0 manifest or JAR: {assets}')
    destination.mkdir(parents=True, exist_ok=True)
    for file in (jar, manifest, license_file):
        shutil.copyfile(file, destination / file.name)
    print(f'{jar}  sha256 {SHA256}')


if __name__ == '__main__':
    stage(Path(sys.argv[1]))
