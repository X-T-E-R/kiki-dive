#!/usr/bin/env python3
"""Fetch and verify Kiki Dive Model Packs from model-packs/artifacts.lock.json.

Pure Python standard library. Every artifact is verified byte-for-byte against
its pinned SHA-256 and size before it lands in the destination directory. A
hash mismatch deletes the damaged file immediately and exits non-zero.

Exit codes:
  0  every selected artifact is present and verified (or --list / --dry-run)
  1  SHA-256 / size / network / extraction failure (damaged file removed)
  2  usage or lock configuration error
  3  required artifacts are missing or not downloadable (fail closed)
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import sys
import tarfile
import urllib.error
import urllib.request
import zipfile
from pathlib import Path
from typing import Any, Iterable

HEX64 = re.compile(r"^[0-9a-f]{64}$")
CHUNK_BYTES = 1024 * 1024
USER_AGENT = "kikidive-model-pack-fetcher/1"

# Required metadata for every pack in schema v2.
PACK_REQUIRED_FIELDS = (
    "pack_id",
    "role",
    "license",
    "runtime_engine",
    "runtime_requirements",
    "worker_entrypoint",
    "independent_toggle",
    "artifacts",
    "known_gaps",
)


class LockError(Exception):
    """Raised when artifacts.lock.json does not match the v2 schema."""


class FetchError(Exception):
    """Raised when a download or verification step fails closed."""


def load_lock(path: Path) -> dict[str, Any]:
    with path.open("r", encoding="utf-8") as handle:
        lock = json.load(handle)
    validate_lock(lock)
    return lock


def validate_lock(lock: dict[str, Any]) -> None:
    if not isinstance(lock, dict):
        raise LockError("lock root must be a JSON object")
    if lock.get("schema_version") != 2:
        raise LockError(f"unsupported lock schema_version: {lock.get('schema_version')!r}")
    for key in ("onnx_runtime", "corresponding_source", "artifacts", "model_packs"):
        if key not in lock:
            raise LockError(f"lock is missing required top-level field {key!r}")
    packs = lock["model_packs"]
    if not isinstance(packs, list) or not packs:
        raise LockError("model_packs must be a non-empty array")
    seen_ids: set[str] = set()
    for pack in packs:
        if not isinstance(pack, dict):
            raise LockError("every model pack must be an object")
        missing = [field for field in PACK_REQUIRED_FIELDS if field not in pack]
        if missing:
            raise LockError(f"pack {pack.get('pack_id')!r} is missing fields: {', '.join(missing)}")
        pack_id = pack["pack_id"]
        if not isinstance(pack_id, str) or not pack_id:
            raise LockError("pack_id must be a non-empty string")
        if pack_id in seen_ids:
            raise LockError(f"duplicate pack_id: {pack_id}")
        seen_ids.add(pack_id)
        if not isinstance(pack["artifacts"], list) or not pack["artifacts"]:
            raise LockError(f"pack {pack_id} has no artifacts")
        for artifact in pack["artifacts"]:
            _validate_artifact(pack_id, artifact)


def _validate_artifact(pack_id: str, artifact: Any) -> None:
    if not isinstance(artifact, dict):
        raise LockError(f"pack {pack_id}: artifact must be an object")
    filename = artifact.get("filename")
    if not isinstance(filename, str) or not filename:
        raise LockError(f"pack {pack_id}: artifact filename must be a non-empty string")
    if Path(filename).name != filename or filename in (".", ".."):
        raise LockError(f"pack {pack_id}: unsafe artifact filename {filename!r}")
    sha256 = artifact.get("sha256")
    if not isinstance(sha256, str) or not HEX64.match(sha256):
        raise LockError(f"pack {pack_id}: artifact {filename} sha256 must be 64 lowercase hex chars")
    size = artifact.get("size")
    if not isinstance(size, int) or isinstance(size, bool) or size <= 0:
        raise LockError(f"pack {pack_id}: artifact {filename} size must be a positive integer")
    url = artifact.get("url")
    if url is not None and (not isinstance(url, str) or not url.startswith("https://")):
        raise LockError(f"pack {pack_id}: artifact {filename} url must be null or https")
    if artifact.get("kind") == "runtime-library":
        if not isinstance(artifact.get("target"), str) or not artifact["target"]:
            raise LockError(f"pack {pack_id}: runtime library {filename} needs a target triple")
        if artifact.get("archive_member"):
            archive_sha = artifact.get("archive_sha256")
            if not isinstance(archive_sha, str) or not HEX64.match(archive_sha):
                raise LockError(f"pack {pack_id}: runtime library {filename} needs archive_sha256")
            if artifact.get("archive_format") not in ("zip", "tar.gz"):
                raise LockError(f"pack {pack_id}: runtime library {filename} has unsupported archive_format")


def host_target() -> str:
    machine = platform.machine().lower()
    arch = {
        "amd64": "x86_64",
        "x86_64": "x86_64",
        "arm64": "aarch64",
        "aarch64": "aarch64",
    }.get(machine, machine)
    if sys.platform == "win32":
        return f"{arch}-pc-windows-msvc"
    if sys.platform == "darwin":
        return f"{arch}-apple-darwin"
    if sys.platform.startswith("linux"):
        return f"{arch}-unknown-linux-gnu"
    return f"{arch}-{sys.platform}"


def select_packs(lock: dict[str, Any], pack_ids: Iterable[str] | None) -> list[dict[str, Any]]:
    packs = lock["model_packs"]
    by_id = {pack["pack_id"]: pack for pack in packs}
    if not pack_ids:
        return list(packs)
    selected: list[dict[str, Any]] = []
    for pack_id in pack_ids:
        if pack_id not in by_id:
            known = ", ".join(sorted(by_id))
            raise LockError(f"unknown pack_id {pack_id!r}; known packs: {known}")
        if by_id[pack_id] not in selected:
            selected.append(by_id[pack_id])
    return selected


def resolve_artifacts(
    packs: list[dict[str, Any]], target: str
) -> tuple[list[tuple[dict[str, Any], dict[str, Any]]], list[tuple[dict[str, Any], dict[str, Any]]]]:
    """Split pack artifacts into (selected for this target, skipped for other targets)."""
    selected: list[tuple[dict[str, Any], dict[str, Any]]] = []
    skipped: list[tuple[dict[str, Any], dict[str, Any]]] = []
    for pack in packs:
        for artifact in pack["artifacts"]:
            artifact_target = artifact.get("target")
            if artifact_target and artifact_target != target:
                skipped.append((pack, artifact))
            else:
                selected.append((pack, artifact))
    return selected, skipped


def sha256_file(path: Path) -> tuple[str, int]:
    digest = hashlib.sha256()
    total = 0
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(CHUNK_BYTES)
            if not chunk:
                break
            digest.update(chunk)
            total += len(chunk)
    return digest.hexdigest(), total


def verify_file(path: Path, expected_sha256: str, expected_size: int) -> dict[str, Any]:
    """Verify one file against pinned SHA-256 and byte size.

    Returns a dict with status one of: ok, missing, not_regular_file,
    size_mismatch, sha256_mismatch.
    """
    if not path.exists():
        return {"path": str(path), "status": "missing"}
    if path.is_symlink() or not path.is_file():
        return {"path": str(path), "status": "not_regular_file"}
    actual_sha256, actual_size = sha256_file(path)
    if actual_size != expected_size:
        return {
            "path": str(path),
            "status": "size_mismatch",
            "expected_size": expected_size,
            "actual_size": actual_size,
            "actual_sha256": actual_sha256,
        }
    if actual_sha256.lower() != expected_sha256.lower():
        return {
            "path": str(path),
            "status": "sha256_mismatch",
            "expected_sha256": expected_sha256.lower(),
            "actual_sha256": actual_sha256,
            "size": actual_size,
        }
    return {
        "path": str(path),
        "status": "ok",
        "sha256": actual_sha256,
        "size": actual_size,
    }


def _download_file(url: str, destination: Path) -> tuple[str, int]:
    digest = hashlib.sha256()
    total = 0
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(request, timeout=120) as response, destination.open("wb") as out:
            while True:
                chunk = response.read(CHUNK_BYTES)
                if not chunk:
                    break
                digest.update(chunk)
                total += len(chunk)
                out.write(chunk)
    except (urllib.error.URLError, OSError) as error:
        raise FetchError(f"download failed for {url}: {error}") from error
    return digest.hexdigest(), total


def _extract_archive_member(archive: Path, archive_format: str, member: str, destination: Path) -> None:
    if archive_format == "zip":
        with zipfile.ZipFile(archive) as bundle:
            names = bundle.namelist()
            chosen = _match_member(names, member)
            if chosen is None:
                raise FetchError(f"archive member {member!r} not found in {archive.name}")
            with bundle.open(chosen) as source, destination.open("wb") as out:
                while True:
                    chunk = source.read(CHUNK_BYTES)
                    if not chunk:
                        break
                    out.write(chunk)
        return
    if archive_format == "tar.gz":
        with tarfile.open(archive, mode="r:gz") as bundle:
            names = bundle.getnames()
            chosen = _match_member(names, member)
            if chosen is None:
                raise FetchError(f"archive member {member!r} not found in {archive.name}")
            extracted = bundle.extractfile(chosen)
            if extracted is None:
                raise FetchError(f"archive member {member!r} is not a regular file")
            with extracted, destination.open("wb") as out:
                while True:
                    chunk = extracted.read(CHUNK_BYTES)
                    if not chunk:
                        break
                    out.write(chunk)
        return
    raise FetchError(f"unsupported archive format: {archive_format!r}")


def _match_member(names: list[str], member: str) -> str | None:
    if member in names:
        return member
    normalized = member.lstrip("./")
    for name in names:
        if name.lstrip("./") == normalized:
            return name
    return None


def _unlink_if_exists(path: Path) -> None:
    try:
        path.unlink()
    except FileNotFoundError:
        return


def _ensure_dir(dest: Path) -> None:
    if dest.exists() and not dest.is_dir():
        raise FetchError(f"destination exists and is not a directory: {dest}")
    dest.mkdir(parents=True, exist_ok=True)


def _fetch_one(artifact: dict[str, Any], dest: Path, target: str, dry_run: bool) -> dict[str, Any]:
    filename = artifact["filename"]
    final_path = dest / filename
    expected_sha = artifact["sha256"]
    expected_size = artifact["size"]
    url = artifact.get("url")
    archive_member = artifact.get("archive_member")

    existing = verify_file(final_path, expected_sha, expected_size)
    if existing["status"] == "ok":
        return {"filename": filename, "action": "verified_existing", "path": str(final_path)}
    if existing["status"] in ("size_mismatch", "sha256_mismatch"):
        if dry_run:
            return {
                "filename": filename,
                "action": "would_delete_corrupted_then_download",
                "detail": existing,
            }
        # A damaged file in the destination is removed immediately and the run fails closed.
        _unlink_if_exists(final_path)
        raise FetchError(
            f"{filename}: existing file failed verification ({existing['status']}); removed {final_path}"
        )
    if existing["status"] == "not_regular_file":
        if dry_run:
            return {"filename": filename, "action": "blocked_not_regular_file", "path": str(final_path)}
        raise FetchError(f"{filename}: destination is not a regular file: {final_path}")

    if url is None:
        return {
            "filename": filename,
            "action": "distributor_input_required",
            "detail": "lock records url: null; supply this exact file manually",
        }
    if dry_run:
        return {
            "filename": filename,
            "action": "would_download_extract" if archive_member else "would_download",
            "url": url,
            "sha256": expected_sha,
            "size": expected_size,
        }

    _ensure_dir(dest)
    if archive_member:
        archive_temp = dest / f".{filename}.archive.part"
        member_temp = dest / f".{filename}.part"
        try:
            archive_sha, _archive_size = _download_file(url, archive_temp)
            expected_archive_sha = artifact["archive_sha256"]
            if archive_sha.lower() != expected_archive_sha.lower():
                _unlink_if_exists(archive_temp)
                raise FetchError(
                    f"{filename}: archive sha256 mismatch: expected {expected_archive_sha}, got {archive_sha}"
                )
            _extract_archive_member(archive_temp, artifact["archive_format"], archive_member, member_temp)
            _unlink_if_exists(archive_temp)
            actual_sha, actual_size = sha256_file(member_temp)
            if actual_sha.lower() != expected_sha.lower() or actual_size != expected_size:
                _unlink_if_exists(member_temp)
                raise FetchError(
                    f"{filename}: extracted member failed verification: sha256 {actual_sha} "
                    f"size {actual_size} (expected {expected_sha} / {expected_size})"
                )
            os.replace(member_temp, final_path)
        except FetchError:
            _unlink_if_exists(archive_temp)
            _unlink_if_exists(member_temp)
            raise
        return {
            "filename": filename,
            "action": "downloaded_extracted",
            "path": str(final_path),
            "sha256": expected_sha,
            "size": expected_size,
        }

    temp_path = dest / f".{filename}.part"
    try:
        actual_sha, actual_size = _download_file(url, temp_path)
        if actual_sha.lower() != expected_sha.lower() or actual_size != expected_size:
            _unlink_if_exists(temp_path)
            raise FetchError(
                f"{filename}: downloaded file failed verification: sha256 {actual_sha} "
                f"size {actual_size} (expected {expected_sha} / {expected_size}); removed partial file"
            )
        os.replace(temp_path, final_path)
    except FetchError:
        _unlink_if_exists(temp_path)
        raise
    return {
        "filename": filename,
        "action": "downloaded",
        "path": str(final_path),
        "sha256": expected_sha,
        "size": expected_size,
    }


def list_packs(lock: dict[str, Any], target: str) -> str:
    lines = [
        f"Kiki Dive Model Packs (lock schema v{lock['schema_version']}, host target {target})",
        "",
    ]
    for pack in lock["model_packs"]:
        selected, skipped = resolve_artifacts([pack], target)
        lines.append(
            f"[{pack['pack_id']}] {pack.get('display_name', '')}\n"
            f"  role: {pack['role']}\n"
            f"  license: {pack['license']}\n"
            f"  runtime_engine: {pack['runtime_engine']}\n"
            f"  independent_toggle: {pack['independent_toggle']}\n"
            f"  worker_entrypoint: {pack['worker_entrypoint']}"
        )
        for artifact in pack["artifacts"]:
            state = "host" if any(a is artifact for _, a in selected) else f"other-target:{artifact['target']}"
            if artifact.get("url") is None:
                source = "DISTRIBUTOR_INPUT (url: null)"
            elif artifact.get("archive_member"):
                source = f"{artifact['url']} -> {artifact['archive_member']}"
            else:
                source = artifact["url"]
            lines.append(
                f"    - {artifact['filename']}  role={artifact.get('role', '?')}  "
                f"size={artifact['size']}  sha256={artifact['sha256']}  [{state}]\n"
                f"      source: {source}"
            )
        for gap in pack.get("known_gaps", []):
            lines.append(f"    ! gap: {gap}")
        lines.append("")
    lines.append("Fetch:  python model-packs/fetch_model_packs.py --pack <pack_id> --dest <dir>")
    lines.append("Verify: python model-packs/fetch_model_packs.py --verify-only --dest <dir> [--pack <pack_id>]")
    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Fetch and SHA-256 verify Kiki Dive Model Packs from model-packs/artifacts.lock.json"
    )
    parser.add_argument(
        "--lock",
        type=Path,
        default=Path(__file__).resolve().parent / "artifacts.lock.json",
        help="path to artifacts.lock.json (default: next to this script)",
    )
    parser.add_argument("--list", action="store_true", help="list packs and artifacts, then exit")
    parser.add_argument(
        "--pack",
        action="append",
        default=None,
        metavar="PACK_ID",
        help="pack_id to process; repeatable; default is all packs",
    )
    parser.add_argument("--dest", type=Path, default=None, help="destination directory for verified artifacts")
    parser.add_argument("--verify-only", action="store_true", help="verify existing files without downloading")
    parser.add_argument("--dry-run", action="store_true", help="show planned actions without network or writes")
    parser.add_argument(
        "--target",
        default=None,
        help="target triple used to choose runtime libraries (default: detected host target)",
    )
    parser.add_argument(
        "--allow-partial",
        action="store_true",
        help="exit 0 even when distributor-supplied or unfetchable artifacts are missing",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.verify_only and args.dry_run:
        parser.error("--verify-only and --dry-run cannot be combined")
    if not args.list and args.dest is None:
        parser.error("--dest is required unless --list is used")

    try:
        lock = load_lock(args.lock)
    except (OSError, json.JSONDecodeError, LockError) as error:
        print(f"error: cannot load lock {args.lock}: {error}", file=sys.stderr)
        return 2

    target = args.target or host_target()
    targets = lock.get("onnx_runtime", {}).get("targets", {})
    if args.target and args.target not in targets:
        print(
            f"error: unknown --target {args.target!r}; lock targets: {', '.join(sorted(targets))}",
            file=sys.stderr,
        )
        return 2

    if args.list:
        print(list_packs(lock, target))
        return 0

    try:
        packs = select_packs(lock, args.pack)
    except LockError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2

    selected, skipped = resolve_artifacts(packs, target)
    dest: Path = args.dest

    if not args.dry_run and not args.verify_only:
        try:
            _ensure_dir(dest)
        except (FetchError, OSError) as error:
            print(f"error: {error}", file=sys.stderr)
            return 2

    ok_count = 0
    missing: list[dict[str, Any]] = []
    corrupted = False
    for pack, artifact in selected:
        filename = artifact["filename"]
        expected_sha = artifact["sha256"]
        expected_size = artifact["size"]
        label = f"{pack['pack_id']}/{filename}"
        if args.verify_only:
            result = verify_file(dest / filename, expected_sha, expected_size)
            if result["status"] == "ok":
                print(f"OK      {label} sha256={expected_sha}")
                ok_count += 1
                continue
            print(f"FAIL    {label} status={result['status']} path={result['path']}")
            if result["status"] in ("size_mismatch", "sha256_mismatch"):
                corrupted = True
            else:
                missing.append({"pack_id": pack["pack_id"], "artifact": artifact, "result": result})
            continue
        try:
            outcome = _fetch_one(artifact, dest, target, args.dry_run)
        except FetchError as error:
            print(f"FAIL    {label} {error}", file=sys.stderr)
            return 1
        action = outcome["action"]
        if action in ("verified_existing", "downloaded", "downloaded_extracted"):
            print(f"{'DRY-RUN' if args.dry_run else 'OK     '} {label} action={action}")
            ok_count += 1
        elif action.startswith("would_"):
            print(f"DRY-RUN {label} action={action}")
            ok_count += 1
        elif action == "distributor_input_required":
            print(f"GAP     {label} action={action} (url is null; supply the exact verified file)")
            missing.append({"pack_id": pack["pack_id"], "artifact": artifact, "result": outcome})
        else:
            print(f"FAIL    {label} action={action}")
            missing.append({"pack_id": pack["pack_id"], "artifact": artifact, "result": outcome})

    for pack, artifact in skipped:
        print(
            f"SKIP    {pack['pack_id']}/{artifact['filename']} "
            f"(runtime library for {artifact['target']}, host target is {target})"
        )
    has_host_runtime = any(
        artifact.get("kind") == "runtime-library" and artifact.get("target") == target
        for _, artifact in selected
    )
    has_any_runtime = any(
        artifact.get("kind") == "runtime-library"
        for pack in packs
        for artifact in pack["artifacts"]
    )
    if has_any_runtime and not has_host_runtime:
        print(
            f"WARN    no ONNX Runtime library pinned for host target {target}; "
            f"pinned targets: {', '.join(sorted(targets))}",
            file=sys.stderr,
        )

    print(f"summary: verified={ok_count} missing_or_unfetchable={len(missing)} skipped={len(skipped)}")
    if corrupted or (missing and not (args.dry_run or args.allow_partial)):
        for item in missing:
            print(
                f"  GAP {item['pack_id']}/{item['artifact']['filename']} "
                f"sha256={item['artifact']['sha256']}",
                file=sys.stderr,
            )
        return 1 if corrupted else 3
    return 0


if __name__ == "__main__":
    sys.exit(main())
