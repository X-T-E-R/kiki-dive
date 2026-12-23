#!/usr/bin/env python3
"""Pluggable OmniParser icon_detect_v3 worker speaking cua-perception/1.

Speaks the same 4-byte big-endian length-prefixed JSON stdio protocol as the
Rust workers/cua-perception worker (health / self_test / parse). This worker
runs OmniParser icon_detect_v3 (YOLOv9-E self-contained TorchScript, MIT) with
PyTorch + torchvision, and optionally icon_caption (Florence-2 base, MIT)
behind --enable-caption.

The worker never downloads anything and never fabricates inference: missing
weights or a missing runtime yield structured artifact_missing /
runtime_unavailable errors (or ready: false in health).
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import importlib
import io
import json
import os
import struct
import sys
import tempfile
from pathlib import Path
from typing import Any, BinaryIO, Callable, Sequence

PROTOCOL_VERSION = "cua-perception/1"
WORKER_ID = "omniparser-v3"
WORKER_VERSION = "0.1.0"
MAX_FRAME_BYTES = 16 * 1024 * 1024
MAX_IMAGE_BYTES = 8 * 1024 * 1024
MAX_IMAGE_DIMENSION = 8192
MAX_IMAGE_PIXELS = 32 * 1024 * 1024
READ_CHUNK_BYTES = 1024 * 1024
DEFAULT_IMGSZ = 1280
DEFAULT_FILL = (114, 114, 114)

try:
    import numpy as np
    from PIL import Image

    Image.MAX_IMAGE_PIXELS = MAX_IMAGE_PIXELS
    _MATH_IMPORT_ERROR: str | None = None
except Exception as exc:  # pragma: no cover - exercised only on broken installs
    np = None  # type: ignore[assignment]
    Image = None  # type: ignore[assignment]
    _MATH_IMPORT_ERROR = f"{type(exc).__name__}: {exc}"


# ---------------------------------------------------------------------------
# Frame codec (cua-perception/1: u32 big-endian length prefix + JSON payload)
# ---------------------------------------------------------------------------


class FrameError(Exception):
    """Protocol frame error mirroring the Rust FrameError codes."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


def encode_frame(payload: bytes) -> bytes:
    if len(payload) > MAX_FRAME_BYTES:
        raise FrameError(
            "invalid_frame",
            f"frame contains {len(payload)} bytes; maximum is {MAX_FRAME_BYTES}",
        )
    return struct.pack(">I", len(payload)) + payload


def write_frame(writer: BinaryIO, payload: bytes) -> None:
    writer.write(encode_frame(payload))
    writer.flush()


def read_frame(reader: BinaryIO) -> bytes | None:
    """Read one frame. Returns None on clean EOF at a frame boundary."""
    prefix = bytearray()
    while len(prefix) < 4:
        chunk = reader.read(4 - len(prefix))
        if not chunk:
            if not prefix:
                return None
            raise FrameError(
                "invalid_frame",
                f"frame length prefix is incomplete: received {len(prefix)} of 4 bytes",
            )
        prefix.extend(chunk)
    declared = struct.unpack(">I", bytes(prefix))[0]
    if declared == 0:
        return b""
    if declared > MAX_FRAME_BYTES:
        raise FrameError(
            "invalid_frame",
            f"frame declares {declared} bytes; maximum is {MAX_FRAME_BYTES}",
        )
    payload = bytearray()
    while len(payload) < declared:
        chunk = reader.read(declared - len(payload))
        if not chunk:
            raise FrameError(
                "invalid_frame",
                f"frame declares {declared} bytes but only {len(payload)} were received",
            )
        payload.extend(chunk)
    return bytes(payload)


# ---------------------------------------------------------------------------
# Pure math helpers (numpy / PIL only; deterministic without torch)
# ---------------------------------------------------------------------------


def _require_math() -> None:
    if _MATH_IMPORT_ERROR is not None or np is None or Image is None:
        raise RuntimeError(f"numpy/Pillow unavailable: {_MATH_IMPORT_ERROR}")


def letterbox_geometry(
    width: int, height: int, imgsz: int = DEFAULT_IMGSZ, fill: Sequence[int] = DEFAULT_FILL
) -> dict[str, Any]:
    """Top-left anchored letterbox geometry matching the Microsoft model card."""
    if width <= 0 or height <= 0:
        raise ValueError(f"image dimensions must be positive, got {width}x{height}")
    if imgsz <= 0:
        raise ValueError(f"imgsz must be positive, got {imgsz}")
    scale = min(imgsz / width, imgsz / height)
    resized_width = max(1, min(imgsz, int(round(width * scale))))
    resized_height = max(1, min(imgsz, int(round(height * scale))))
    return {
        "imgsz": imgsz,
        "original_width": width,
        "original_height": height,
        "scale": scale,
        "resized_width": resized_width,
        "resized_height": resized_height,
        "pad_right": imgsz - resized_width,
        "pad_bottom": imgsz - resized_height,
        "fill": [int(value) for value in fill],
        "anchor": "top_left",
    }


def letterbox_image(
    image: "Image.Image", imgsz: int = DEFAULT_IMGSZ, fill: Sequence[int] = DEFAULT_FILL
) -> dict[str, Any]:
    """Letterbox a PIL image into a square imgsz canvas anchored top-left.

    Mirrors the official reference:
      scale = min(imgsz / width, imgsz / height)
      resized = image.resize((round(width * scale), round(height * scale)), BILINEAR)
      canvas = Image.new("RGB", (imgsz, imgsz), (114, 114, 114))
      canvas.paste(resized, (0, 0))
    Returns a dict with canvas, scale, resized size and padding geometry.
    """
    _require_math()
    if not isinstance(image, Image.Image):
        raise TypeError(f"letterbox_image expects a PIL.Image.Image, got {type(image).__name__}")
    rgb = image.convert("RGB")
    geometry = letterbox_geometry(rgb.width, rgb.height, imgsz=imgsz, fill=fill)
    resized = rgb.resize(
        (geometry["resized_width"], geometry["resized_height"]), Image.BILINEAR
    )
    canvas = Image.new("RGB", (imgsz, imgsz), tuple(geometry["fill"]))
    canvas.paste(resized, (0, 0))
    geometry["canvas"] = canvas
    return geometry


def _as_float32_array(value: Any) -> "np.ndarray":
    if np is None:
        raise RuntimeError(f"numpy unavailable: {_MATH_IMPORT_ERROR}")
    if hasattr(value, "detach"):
        value = value.detach().cpu().numpy()
    return np.asarray(value, dtype=np.float32)


def nms_xyxy(boxes: "np.ndarray", scores: "np.ndarray", iou_threshold: float) -> "np.ndarray":
    """Deterministic greedy NMS on xyxy boxes; keeps IoU <= iou_threshold.

    Matches torchvision.ops.nms semantics (suppresses strictly greater IoU)
    and is used directly when torchvision is not installed, or as the pure
    reference path in deterministic tests.
    """
    if np is None:
        raise RuntimeError(f"numpy unavailable: {_MATH_IMPORT_ERROR}")
    boxes = np.ascontiguousarray(boxes, dtype=np.float32).reshape(-1, 4)
    scores = np.ascontiguousarray(scores, dtype=np.float32).reshape(-1)
    if boxes.shape[0] != scores.shape[0]:
        raise ValueError("boxes and scores must have the same length")
    order = np.argsort(-scores, kind="stable")
    kept: list[int] = []
    while order.size:
        current = int(order[0])
        kept.append(current)
        if order.size == 1:
            break
        rest = order[1:]
        box = boxes[current]
        others = boxes[rest]
        xx1 = np.maximum(box[0], others[:, 0])
        yy1 = np.maximum(box[1], others[:, 1])
        xx2 = np.minimum(box[2], others[:, 2])
        yy2 = np.minimum(box[3], others[:, 3])
        inter = np.clip(xx2 - xx1, 0.0, None) * np.clip(yy2 - yy1, 0.0, None)
        box_area = max(0.0, float(box[2] - box[0])) * max(0.0, float(box[3] - box[1]))
        rest_areas = np.clip(others[:, 2] - others[:, 0], 0.0, None) * np.clip(
            others[:, 3] - others[:, 1], 0.0, None
        )
        union = box_area + rest_areas - inter
        safe_union = np.where(union > 0.0, union, 1.0)
        iou = np.where(union > 0.0, inter / safe_union, 0.0)
        order = rest[iou <= iou_threshold]
    return np.asarray(kept, dtype=np.int64)


def decode_stride_heads(
    outputs: Sequence[Any],
    *,
    strides: Sequence[int] = (8, 16, 32),
    imgsz: int = DEFAULT_IMGSZ,
    conf_threshold: float = 0.05,
    iou_threshold: float = 0.45,
    nms_fn: Callable[["np.ndarray", "np.ndarray", float], Any] | None = None,
) -> dict[str, Any]:
    """Decode raw icon_detect_v3 heads per the official model card.

    outputs[2*i] is cls_logits with shape [1,1,G,G] (or [G,G]); raw logits
    need a sigmoid. outputs[2*i+1] is box_ltrb with shape [1,4,G,G] (or
    [4,G,G]): left/top/right/bottom distances from each grid cell center in
    grid units. Boxes are emitted in letterboxed-canvas pixel coordinates.

    nms_fn(boxes_np, scores_np, iou_threshold) -> kept indices can be supplied
    to run torchvision.ops.nms; otherwise the pure numpy nms_xyxy runs.
    Returns {"boxes", "scores", "candidates_before_nms", "kept"}.
    """
    if np is None:
        raise RuntimeError(f"numpy unavailable: {_MATH_IMPORT_ERROR}")
    strides = tuple(int(stride) for stride in strides)
    if len(outputs) != 2 * len(strides):
        raise ValueError(
            f"expected {2 * len(strides)} output tensors for strides {strides}, got {len(outputs)}"
        )
    all_boxes: list["np.ndarray"] = []
    all_scores: list["np.ndarray"] = []
    for index, stride in enumerate(strides):
        if stride <= 0 or imgsz % stride != 0:
            raise ValueError(f"stride {stride} does not divide imgsz {imgsz}")
        grid_expected = imgsz // stride
        cls = _as_float32_array(outputs[2 * index])
        while cls.ndim > 2 and cls.shape[0] == 1:
            cls = cls[0]
        if cls.ndim != 2 or cls.shape != (grid_expected, grid_expected):
            raise ValueError(
                f"cls head for stride {stride} must be [{grid_expected},{grid_expected}], got {cls.shape}"
            )
        ltrb = _as_float32_array(outputs[2 * index + 1])
        while ltrb.ndim > 3 and ltrb.shape[0] == 1:
            ltrb = ltrb[0]
        if ltrb.ndim != 3 or ltrb.shape != (4, grid_expected, grid_expected):
            raise ValueError(
                f"box head for stride {stride} must be [4,{grid_expected},{grid_expected}], got {ltrb.shape}"
            )
        # Numerically stable float32 sigmoid: exp(-|x|) never overflows.
        abs_cls = np.abs(cls)
        exp_neg_abs = np.exp(-abs_cls)
        positive = np.float32(1.0) / (np.float32(1.0) + exp_neg_abs)
        negative = exp_neg_abs / (np.float32(1.0) + exp_neg_abs)
        scores = np.where(cls >= 0, positive, negative).astype(np.float32)
        grid = grid_expected
        gy, gx = np.meshgrid(
            np.arange(grid, dtype=np.float32),
            np.arange(grid, dtype=np.float32),
            indexing="ij",
        )
        cx = gx + np.float32(0.5)
        cy = gy + np.float32(0.5)
        left, top, right, bottom = ltrb[0], ltrb[1], ltrb[2], ltrb[3]
        stride_f = np.float32(stride)
        boxes = np.stack(
            [
                (cx - left) * stride_f,
                (cy - top) * stride_f,
                (cx + right) * stride_f,
                (cy + bottom) * stride_f,
            ],
            axis=-1,
        ).reshape(-1, 4).astype(np.float32)
        all_boxes.append(boxes)
        all_scores.append(scores.reshape(-1))

    boxes = np.concatenate(all_boxes, axis=0) if all_boxes else np.zeros((0, 4), dtype=np.float32)
    scores = np.concatenate(all_scores, axis=0) if all_scores else np.zeros((0,), dtype=np.float32)
    keep_mask = scores > np.float32(conf_threshold)
    boxes = np.ascontiguousarray(boxes[keep_mask], dtype=np.float32)
    scores = np.ascontiguousarray(scores[keep_mask], dtype=np.float32)
    candidates_before_nms = int(scores.shape[0])
    if candidates_before_nms == 0:
        return {
            "boxes": np.zeros((0, 4), dtype=np.float32),
            "scores": np.zeros((0,), dtype=np.float32),
            "candidates_before_nms": 0,
            "kept": 0,
        }
    if nms_fn is not None:
        keep_indices = np.asarray(nms_fn(boxes, scores, float(iou_threshold)), dtype=np.int64)
    else:
        keep_indices = nms_xyxy(boxes, scores, float(iou_threshold))
    return {
        "boxes": np.ascontiguousarray(boxes[keep_indices], dtype=np.float32),
        "scores": np.ascontiguousarray(scores[keep_indices], dtype=np.float32),
        "candidates_before_nms": candidates_before_nms,
        "kept": int(keep_indices.shape[0]),
    }


def unmap_boxes_to_original(
    boxes: Any, scale: float, orig_w: int, orig_h: int
) -> "np.ndarray":
    """Map canvas xyxy boxes back to original pixels: boxes / scale, clamp.

    Top-left anchored letterbox means a single scale division. x is clamped to
    [0, orig_w] and y to [0, orig_h], matching the official reference.
    """
    if np is None:
        raise RuntimeError(f"numpy unavailable: {_MATH_IMPORT_ERROR}")
    if not isinstance(scale, (int, float)) or not (scale > 0.0) or scale != scale:
        raise ValueError(f"scale must be a positive finite number, got {scale!r}")
    if orig_w <= 0 or orig_h <= 0:
        raise ValueError(f"original dimensions must be positive, got {orig_w}x{orig_h}")
    array = _as_float32_array(boxes).reshape(-1, 4)
    scale_f = np.float32(scale)
    unmapped = (array / scale_f).astype(np.float32)
    unmapped[:, 0::2] = np.clip(unmapped[:, 0::2], np.float32(0.0), np.float32(orig_w))
    unmapped[:, 1::2] = np.clip(unmapped[:, 1::2], np.float32(0.0), np.float32(orig_h))
    return unmapped


def verify_file_sha256(path: str | os.PathLike[str], expected_sha256: str) -> dict[str, Any]:
    """Verify one file's SHA-256 byte-for-byte without following symlinks."""
    file_path = Path(path)
    expected = (expected_sha256 or "").strip().lower()
    result: dict[str, Any] = {
        "ok": False,
        "path": str(file_path),
        "expected_sha256": expected,
        "actual_sha256": None,
        "size": None,
        "error": None,
    }
    if len(expected) != 64 or any(ch not in "0123456789abcdef" for ch in expected):
        result["error"] = "invalid_expected_sha256"
        return result
    if not file_path.exists():
        result["error"] = "missing"
        return result
    if file_path.is_symlink() or not file_path.is_file():
        result["error"] = "not_regular_file"
        return result
    digest = hashlib.sha256()
    total = 0
    try:
        with file_path.open("rb") as handle:
            while True:
                chunk = handle.read(READ_CHUNK_BYTES)
                if not chunk:
                    break
                digest.update(chunk)
                total += len(chunk)
    except OSError as exc:
        result["error"] = f"read_error: {exc}"
        return result
    actual = digest.hexdigest()
    result["actual_sha256"] = actual
    result["size"] = total
    if actual != expected:
        result["error"] = "sha256_mismatch"
        return result
    result["ok"] = True
    return result


def process_peak_memory_mb() -> float | None:
    """Best-effort peek at this process's peak resident/working set memory."""
    try:
        if sys.platform == "win32":
            import ctypes
            from ctypes import wintypes

            class ProcessMemoryCounters(ctypes.Structure):
                _fields_ = [
                    ("cb", wintypes.DWORD),
                    ("PageFaultCount", wintypes.DWORD),
                    ("PeakWorkingSetSize", ctypes.c_size_t),
                    ("WorkingSetSize", ctypes.c_size_t),
                    ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
                    ("QuotaPagedPoolUsage", ctypes.c_size_t),
                    ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
                    ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
                    ("PagefileUsage", ctypes.c_size_t),
                    ("PeakPagefileUsage", ctypes.c_size_t),
                ]

            counters = ProcessMemoryCounters()
            counters.cb = ctypes.sizeof(counters)
            kernel32 = ctypes.windll.kernel32
            psapi = ctypes.windll.psapi
            kernel32.GetCurrentProcess.restype = wintypes.HANDLE
            psapi.GetProcessMemoryInfo.argtypes = [
                wintypes.HANDLE,
                ctypes.c_void_p,
                wintypes.DWORD,
            ]
            psapi.GetProcessMemoryInfo.restype = wintypes.BOOL
            if psapi.GetProcessMemoryInfo(
                kernel32.GetCurrentProcess(), ctypes.byref(counters), counters.cb
            ):
                return float(counters.PeakWorkingSetSize) / (1024.0 * 1024.0)
            return None
        import resource

        usage = float(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss)
        divisor = 1024.0 * 1024.0 if sys.platform == "darwin" else 1024.0
        return usage / divisor
    except Exception:
        return None


# ---------------------------------------------------------------------------
# Worker
# ---------------------------------------------------------------------------


class WorkerFailure(Exception):
    def __init__(self, code: str, message: str, details: dict[str, Any] | None = None) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.details = details


def _valid_sha256(value: Any) -> bool:
    return (
        isinstance(value, str)
        and len(value) == 64
        and all(ch in "0123456789abcdef" for ch in value)
    )


def default_weights_dir(script_path: Path | None = None) -> Path:
    env_value = os.environ.get("RUSTCUA_OMNIPARSER_V3_WEIGHTS_DIR")
    if env_value:
        return Path(env_value)
    script = script_path or Path(__file__).resolve()
    # workers/omniparser-v3/worker.py -> repo root
    repo_root = script.parents[2]
    return repo_root / "model-packs" / "downloads"


class Worker:
    def __init__(
        self,
        manifest_path: str | os.PathLike[str] | None = None,
        weights_dir: str | os.PathLike[str] | None = None,
        enable_caption: bool = False,
    ) -> None:
        script = Path(__file__).resolve()
        resolved_manifest = Path(manifest_path) if manifest_path else script.parent / "manifest.json"
        raw_manifest = resolved_manifest.read_bytes()
        self.manifest = json.loads(raw_manifest.decode("utf-8"))
        self.manifest_sha256 = hashlib.sha256(raw_manifest).hexdigest()
        self.manifest_path = resolved_manifest.resolve()
        self.weights_dir = (
            Path(weights_dir).resolve()
            if weights_dir is not None
            else default_weights_dir(script).resolve()
        )
        self.enable_caption = bool(enable_caption)
        self._validate_manifest()
        self._module_cache: dict[str, dict[str, Any]] = {}
        self._model: Any = None
        self._model_error: str | None = None

    def _validate_manifest(self) -> None:
        manifest = self.manifest
        if not isinstance(manifest, dict):
            raise ValueError("manifest root must be a JSON object")
        if manifest.get("protocol") != PROTOCOL_VERSION:
            raise ValueError(
                f"manifest protocol must be {PROTOCOL_VERSION!r}, got {manifest.get('protocol')!r}"
            )
        detector = manifest.get("detector")
        if not isinstance(detector, dict):
            raise ValueError("manifest is missing detector section")
        for field in ("filename", "sha256", "size", "imgsz", "strides", "conf_threshold", "iou_threshold"):
            if field not in detector:
                raise ValueError(f"manifest detector is missing {field!r}")
        if not _valid_sha256(detector["sha256"]):
            raise ValueError("manifest detector sha256 must be 64 lowercase hex characters")
        if detector.get("letterbox_anchor") != "top_left":
            raise ValueError("manifest detector letterbox_anchor must be 'top_left'")
        if list(detector.get("letterbox_fill", [])) != list(DEFAULT_FILL):
            raise ValueError("manifest detector letterbox_fill must be [114, 114, 114]")
        strides = detector["strides"]
        if not isinstance(strides, list) or len(strides) != 3:
            raise ValueError("manifest detector strides must be a 3-element array")
        if detector["imgsz"] != DEFAULT_IMGSZ:
            raise ValueError(f"manifest detector imgsz must be {DEFAULT_IMGSZ}")

    # -- module and artifact readiness -------------------------------------

    def _module_info(self, name: str) -> dict[str, Any]:
        if name in self._module_cache:
            return self._module_cache[name]
        try:
            module = importlib.import_module(name)
            version = getattr(module, "__version__", None)
            if version is None and name == "PIL.Image":
                version = getattr(importlib.import_module("PIL"), "__version__", None)
            info: dict[str, Any] = {"available": True, "version": version}
        except Exception as exc:
            info = {"available": False, "error": f"{type(exc).__name__}: {exc}"}
        self._module_cache[name] = info
        return info

    def _identity(self) -> dict[str, Any]:
        detector = self.manifest["detector"]
        identity = self.manifest.get("identity", {})
        extension = identity.get("extension") or {"id": WORKER_ID, "version": WORKER_VERSION}
        return {
            "backend": "pytorch_torchscript",
            "extension": {"id": extension.get("id", WORKER_ID), "version": extension.get("version", WORKER_VERSION)},
            "model": {
                "name": identity.get("name", "omniparser-icon-detect-v3"),
                "version": identity.get("version", "unknown"),
                "source_url": identity.get("source_url"),
                "source_revision": identity.get("source_revision"),
                "weights_filename": detector["filename"],
                "weights_sha256": detector["sha256"],
                "manifest_sha256": self.manifest_sha256,
            },
        }

    def _detector_artifact_status(self) -> dict[str, Any]:
        detector = self.manifest["detector"]
        path = self.weights_dir / detector["filename"]
        verification = verify_file_sha256(path, detector["sha256"])
        status = "ok" if verification["ok"] else (verification["error"] or "invalid")
        if verification["ok"] and verification["size"] != detector["size"]:
            status = "size_mismatch"
        return {
            "filename": detector["filename"],
            "path": str(path),
            "weights_dir": str(self.weights_dir),
            "expected_sha256": detector["sha256"],
            "expected_size": detector["size"],
            "exists": path.exists(),
            "sha256_ok": bool(verification["ok"]),
            "status": status,
            "actual_sha256": verification["actual_sha256"],
            "actual_size": verification["size"],
            "verification_error": verification["error"],
        }

    def _detector_missing_requirements(self, artifact: dict[str, Any]) -> list[str]:
        detector = self.manifest["detector"]
        missing: list[str] = []
        status = artifact["status"]
        if status == "missing":
            missing.append(
                f"detector weights missing: {artifact['path']} "
                f"(expected sha256 {detector['sha256']}, size {detector['size']})"
            )
        elif status == "sha256_mismatch":
            missing.append(
                f"detector weights sha256 mismatch for {artifact['path']}: "
                f"expected {detector['sha256']}, got {artifact['actual_sha256']} (file is corrupted or wrong)"
            )
        elif status == "size_mismatch":
            missing.append(
                f"detector weights size mismatch for {artifact['path']}: "
                f"expected {detector['size']}, got {artifact['actual_size']}"
            )
        elif status != "ok":
            missing.append(
                f"detector weights unreadable ({status}) at {artifact['path']}: {artifact['verification_error']}"
            )
        for module_name, pip_name, purpose in (
            ("torch", "torch", "torch.jit.load TorchScript execution"),
            ("torchvision", "torchvision", "torchvision.ops.nms"),
            ("numpy", "numpy", "preprocessing and head decoding"),
            ("PIL.Image", "Pillow", "image decoding and letterbox"),
        ):
            info = self._module_info(module_name)
            if not info["available"]:
                missing.append(
                    f"python module '{module_name}' is not importable ({info['error']}); "
                    f"required for {purpose}; install with: python -m pip install {pip_name}"
                )
        return missing

    def _remediation_commands(self, artifact: dict[str, Any]) -> list[str]:
        commands = [
            f"python model-packs/fetch_model_packs.py --pack {self.manifest.get('pack_id', 'omniparser-v3-torchscript-mit')} "
            f"--dest {self.weights_dir}"
        ]
        unavailable = [
            package_name
            for module_name, package_name in (
                ("torch", "torch"),
                ("torchvision", "torchvision"),
                ("numpy", "numpy"),
                ("PIL.Image", "Pillow"),
            )
            if not self._module_info(module_name)["available"]
        ]
        if unavailable:
            commands.append("python -m pip install " + " ".join(unavailable))
        return commands

    def _caption_status(self) -> dict[str, Any]:
        caption_cfg = self.manifest.get("icon_caption")
        result: dict[str, Any] = {
            "enabled": self.enable_caption,
            "ready": False,
            "missing_requirements": [],
            "artifacts": [],
        }
        if not isinstance(caption_cfg, dict):
            result["missing_requirements"].append("manifest has no icon_caption section")
            return result
        for artifact in caption_cfg.get("artifacts", []):
            path = self.weights_dir / artifact["filename"]
            verification = verify_file_sha256(path, artifact["sha256"])
            ok = bool(verification["ok"]) and verification["size"] == artifact["size"]
            entry = {
                "filename": artifact["filename"],
                "path": str(path),
                "expected_sha256": artifact["sha256"],
                "exists": path.exists(),
                "sha256_ok": bool(verification["ok"]),
                "status": "ok" if ok else (verification["error"] or "size_mismatch"),
                "required": bool(artifact.get("required", False)),
            }
            result["artifacts"].append(entry)
            if entry["required"] and not ok:
                result["missing_requirements"].append(
                    f"icon_caption artifact {artifact['filename']} is {entry['status']} at {path}"
                )
        for module_name, pip_name in (
            ("torch", "torch"),
            ("transformers", "transformers"),
            ("safetensors", "safetensors"),
            ("PIL.Image", "Pillow"),
        ):
            info = self._module_info(module_name)
            if not info["available"]:
                result["missing_requirements"].append(
                    f"python module '{module_name}' is not importable ({info['error']}); "
                    f"required for icon_caption; install with: python -m pip install {pip_name}"
                )
        result["ready"] = not result["missing_requirements"]
        return result

    def health(self) -> dict[str, Any]:
        artifact = self._detector_artifact_status()
        missing = self._detector_missing_requirements(artifact)
        caption = self._caption_status()
        detector = self.manifest["detector"]
        capabilities = ["health", "self_test", "parse", "icon_detection"]
        if self.enable_caption and caption["ready"]:
            capabilities.append("icon_caption")
        limitations = list(self.manifest.get("license_metadata", {}).get("limitations", []))
        if not self.enable_caption:
            limitations.append("icon_caption is disabled (pass --enable-caption to enable the optional MIT pack)")
        return {
            "ready": not missing,
            "protocol": PROTOCOL_VERSION,
            "runtime": "pytorch_torchscript",
            "identity": self._identity(),
            "capabilities": capabilities,
            "weights": artifact,
            "runtime_modules": {
                name: self._module_info(name) for name in ("torch", "torchvision", "numpy", "PIL.Image")
            },
            "caption": caption,
            "license_metadata": self.manifest.get("license_metadata", {}),
            "inference_spec": {
                "imgsz": detector["imgsz"],
                "strides": detector["strides"],
                "conf_threshold": detector["conf_threshold"],
                "iou_threshold": detector["iou_threshold"],
                "letterbox_anchor": detector.get("letterbox_anchor"),
                "letterbox_fill": detector.get("letterbox_fill"),
            },
            "missing_requirements": missing,
            "remediation_commands": self._remediation_commands(artifact),
            "known_gaps": limitations,
        }

    # -- self_test ----------------------------------------------------------

    def _math_self_checks(self) -> tuple[list[str], list[str]]:
        checks: list[str] = []
        errors: list[str] = []
        try:
            _require_math()
        except Exception as exc:
            return checks, [f"math environment unavailable: {exc}"]

        # 1. Top-left anchored letterbox on a 4K (3840x2160) image.
        try:
            wide = Image.new("RGB", (3840, 2160), (200, 30, 40))
            box = letterbox_image(wide, imgsz=DEFAULT_IMGSZ)
            canvas = box["canvas"]
            assert box["resized_width"] == 1280 and box["resized_height"] == 720, box
            assert abs(box["scale"] - (1280.0 / 3840.0)) < 1e-12, box["scale"]
            assert box["pad_right"] == 0 and box["pad_bottom"] == 560, box
            top_left = canvas.getpixel((0, 0))
            bottom_pad = canvas.getpixel((0, 1279))
            assert top_left == (200, 30, 40), f"top-left anchor broken: {top_left}"
            assert bottom_pad == DEFAULT_FILL, f"letterbox fill broken: {bottom_pad}"
            checks.append("letterbox_top_left_4k")
        except Exception as exc:
            errors.append(f"letterbox_top_left_4k failed: {exc}")

        # 1b. Portrait 1080x1920 pads right and stays top-left anchored.
        try:
            tall = Image.new("RGB", (1080, 1920), (10, 20, 30))
            box = letterbox_image(tall, imgsz=DEFAULT_IMGSZ)
            assert (box["resized_width"], box["resized_height"]) == (720, 1280), box
            assert box["pad_right"] == 560 and box["pad_bottom"] == 0, box
            assert box["canvas"].getpixel((0, 0)) == (10, 20, 30)
            assert box["canvas"].getpixel((1279, 0)) == DEFAULT_FILL
            checks.append("letterbox_top_left_portrait")
        except Exception as exc:
            errors.append(f"letterbox_top_left_portrait failed: {exc}")

        # 2. Synthetic stride head decode: sigmoid + ltrb decode + NMS.
        try:
            imgsz, strides = 32, (8, 16, 32)
            heads: list["np.ndarray"] = []
            for stride in strides:
                grid = imgsz // stride
                cls = np.full((1, 1, grid, grid), -10.0, dtype=np.float32)
                ltrb = np.zeros((1, 4, grid, grid), dtype=np.float32)
                if stride == 8:
                    cls[0, 0, 1, 2] = 4.0
                    ltrb[0, :, 1, 2] = [1.0, 1.0, 1.0, 1.0]
                    cls[0, 0, 0, 0] = 2.5
                    ltrb[0, :, 0, 0] = [0.25, 0.25, 0.25, 0.25]
                elif stride == 16:
                    cls[0, 0, 0, 1] = 3.0
                    ltrb[0, :, 0, 1] = [0.8, 0.1, 0.8, 0.6]
                heads.extend([cls, ltrb])
            decoded = decode_stride_heads(
                heads, strides=strides, imgsz=imgsz, conf_threshold=0.05, iou_threshold=0.45
            )
            expected_boxes = np.array([[12.0, 4.0, 28.0, 20.0], [2.0, 2.0, 6.0, 6.0]], dtype=np.float32)
            expected_scores = np.array(
                [1.0 / (1.0 + np.exp(-4.0)), 1.0 / (1.0 + np.exp(-2.5))], dtype=np.float32
            )
            assert decoded["candidates_before_nms"] == 3, decoded
            assert decoded["kept"] == 2, decoded
            assert np.allclose(decoded["boxes"], expected_boxes, atol=1e-4), decoded["boxes"]
            assert np.allclose(decoded["scores"], expected_scores, atol=1e-5), decoded["scores"]
            checks.append("decode_stride_heads_sigmoid_ltrb_nms")
        except Exception as exc:
            errors.append(f"decode_stride_heads_sigmoid_ltrb_nms failed: {exc}")

        # 3. Unmap 4K canvas boxes back to original pixels, including clamping.
        try:
            scale = min(1280.0 / 3840.0, 1280.0 / 2160.0)
            canvas_boxes = np.array(
                [[100.0, 200.0, 300.0, 400.0], [1200.0, 700.0, 1300.0, 800.0]], dtype=np.float32
            )
            original = unmap_boxes_to_original(canvas_boxes, scale, 3840, 2160)
            expected = np.array(
                [[300.0, 600.0, 900.0, 1200.0], [3600.0, 2100.0, 3840.0, 2160.0]], dtype=np.float32
            )
            assert np.allclose(original, expected, atol=1e-2), original
            checks.append("unmap_boxes_4k_clamped")
        except Exception as exc:
            errors.append(f"unmap_boxes_4k_clamped failed: {exc}")

        # 4. 4-byte big-endian frame codec round-trip.
        try:
            payload = b'{"method":"health"}'
            frame = encode_frame(payload)
            assert frame[:4] == struct.pack(">I", len(payload)), frame[:4]
            stream = io.BytesIO(frame + frame)
            assert read_frame(stream) == payload
            assert read_frame(stream) == payload
            assert read_frame(stream) is None
            checks.append("frame_codec_roundtrip")
        except Exception as exc:
            errors.append(f"frame_codec_roundtrip failed: {exc}")
        return checks, errors

    def self_test(self) -> dict[str, Any]:
        checks, math_errors = self._math_self_checks()
        if math_errors:
            raise WorkerFailure(
                "self_test_failed",
                "pure math self-test failed",
                {"checks": checks, "errors": math_errors},
            )
        detector = self.manifest["detector"]
        artifact = self._detector_artifact_status()
        status = artifact["status"]
        if status == "missing":
            raise WorkerFailure(
                "artifact_missing",
                f"detector weights missing: {artifact['path']}",
                {
                    "checks": checks,
                    "weights": artifact,
                    "missing_requirements": self._detector_missing_requirements(artifact),
                    "remediation_commands": self._remediation_commands(artifact),
                },
            )
        if status != "ok":
            checks.append("detector_sha256_failed")
            raise WorkerFailure(
                "artifact_hash_mismatch",
                f"detector weights failed verification ({status}): {artifact['path']}",
                {
                    "checks": checks,
                    "weights": artifact,
                    "missing_requirements": self._detector_missing_requirements(artifact),
                    "remediation_commands": self._remediation_commands(artifact),
                },
            )
        checks.append("detector_sha256")
        missing_runtime: list[str] = []
        for module_name, purpose in (
            ("torch", "TorchScript inference"),
            ("torchvision", "torchvision.ops.nms"),
            ("numpy", "head decoding"),
            ("PIL.Image", "image preprocessing"),
        ):
            info = self._module_info(module_name)
            if not info["available"]:
                missing_runtime.append(
                    f"python module '{module_name}' is not importable ({info['error']}); required for {purpose}"
                )
        runtime_ready = not missing_runtime
        if runtime_ready:
            try:
                model = self._load_model()
                if model is None:
                    raise RuntimeError(self._model_error or "model failed to load")
                if not callable(model):
                    raise RuntimeError("loaded TorchScript module is not callable")
                checks.append("torchscript_module_loads")
            except Exception as exc:
                raise WorkerFailure(
                    "self_test_failed",
                    f"TorchScript module failed to load: {exc}",
                    {"checks": checks, "weights": artifact, "reason": str(exc)},
                ) from exc
        return {
            "passed": True,
            "checks": checks,
            "weights_verified": True,
            "runtime_ready": runtime_ready,
            "missing_requirements": missing_runtime,
            "remediation_commands": [] if runtime_ready else self._remediation_commands(artifact),
            "weights": artifact,
            "identity": self._identity(),
            "license_metadata": self.manifest.get("license_metadata", {}),
        }

    # -- model loading and inference ---------------------------------------

    def _load_model(self) -> Any:
        if self._model is not None:
            return self._model
        if self._model_error is not None:
            return None
        try:
            torch = importlib.import_module("torch")
            detector = self.manifest["detector"]
            path = self.weights_dir / detector["filename"]
            self._model = torch.jit.load(str(path), map_location="cpu").eval()
        except Exception as exc:
            self._model_error = f"{type(exc).__name__}: {exc}"
            return None
        return self._model

    def _run_detector(self, image: "Image.Image") -> dict[str, Any]:
        torch = importlib.import_module("torch")
        torchvision = importlib.import_module("torchvision")  # noqa: F401 - readiness check
        from torchvision.ops import nms as torchvision_nms

        detector = self.manifest["detector"]
        if detector["imgsz"] != DEFAULT_IMGSZ:
            raise ValueError(f"unsupported imgsz {detector['imgsz']}")
        geometry = letterbox_image(image.convert("RGB"), imgsz=detector["imgsz"])
        canvas = geometry["canvas"]
        runtime_tensor = (
            torch.from_numpy(np.array(canvas)).permute(2, 0, 1).float()[None] / 255.0
        )
        model = self._load_model()
        if model is None:
            raise RuntimeError(self._model_error or "model failed to load")
        with torch.no_grad():
            outputs = model(runtime_tensor)
        if not isinstance(outputs, (list, tuple)) or len(outputs) != 2 * len(detector["strides"]):
            raise ValueError(
                f"unexpected TorchScript outputs: expected {2 * len(detector['strides'])} tensors, "
                f"got {type(outputs).__name__} len={len(outputs) if hasattr(outputs, '__len__') else '?'}"
            )

        def nms_fn(boxes: "np.ndarray", scores: "np.ndarray", iou_threshold: float) -> "np.ndarray":
            kept = torchvision_nms(
                torch.from_numpy(boxes),
                torch.from_numpy(scores),
                float(iou_threshold),
            )
            return kept.cpu().numpy()

        decoded = decode_stride_heads(
            outputs,
            strides=tuple(detector["strides"]),
            imgsz=detector["imgsz"],
            conf_threshold=float(detector["conf_threshold"]),
            iou_threshold=float(detector["iou_threshold"]),
            nms_fn=nms_fn,
        )
        orig_w, orig_h = image.size
        boxes_original = unmap_boxes_to_original(decoded["boxes"], geometry["scale"], orig_w, orig_h)
        return {
            "boxes": boxes_original,
            "scores": decoded["scores"],
            "geometry": {key: value for key, value in geometry.items() if key != "canvas"},
            "candidates_before_nms": decoded["candidates_before_nms"],
            "raw_tensors": len(outputs),
        }

    def _caption_regions(
        self, image: "Image.Image", regions: list[dict[str, Any]]
    ) -> dict[str, Any]:
        caption_cfg = self.manifest.get("icon_caption") or {}
        status = self._caption_status()
        if not status["ready"]:
            return {
                "status": "Gap",
                "enabled": True,
                "reason": "icon_caption pack or runtime is not ready; regions are returned without captions",
                "missing_requirements": status["missing_requirements"],
                "remediation_commands": [
                    f"python model-packs/fetch_model_packs.py --pack {caption_cfg.get('pack_id', 'omniparser-icon-caption-mit')} "
                    f"--dest {self.weights_dir}"
                ],
            }
        if not regions:
            return {"status": "ok", "captioned": 0}
        try:
            torch = importlib.import_module("torch")
            transformers = importlib.import_module("transformers")
            with tempfile.TemporaryDirectory(prefix="rustcua-icon-caption-") as staging_name:
                staging = Path(staging_name)
                for item in caption_cfg["artifacts"]:
                    if item["role"] == "license-text":
                        continue
                    source = self.weights_dir / item["filename"]
                    target = staging / item.get("model_filename", item["filename"])
                    try:
                        os.link(source, target)
                    except OSError:
                        if item["size"] > 64 * 1024 * 1024:
                            raise RuntimeError(
                                f"cannot hardlink {item['filename']} into staging directory; "
                                "place weights on a filesystem that supports hardlinks"
                            )
                        target.write_bytes(source.read_bytes())
                processor = transformers.AutoProcessor.from_pretrained(
                    str(staging), trust_remote_code=True
                )
                model = transformers.AutoModelForCausalLM.from_pretrained(
                    str(staging),
                    trust_remote_code=True,
                    torch_dtype=torch.float32,
                ).eval()
                prompt = caption_cfg.get("prompt_token", "<CAPTION>")
                width, height = image.size
                padded = Image.new("RGB", (width + 32, height + 32), tuple(DEFAULT_FILL))
                padded.paste(image.convert("RGB"), (16, 16))
                crops = []
                for region in regions:
                    bounds = region["bounds"]
                    crop_box = (
                        max(0, bounds["x"] + 16 - 4),
                        max(0, bounds["y"] + 16 - 4),
                        min(padded.width, bounds["x"] + 16 + bounds["width"] + 4),
                        min(padded.height, bounds["y"] + 16 + bounds["height"] + 4),
                    )
                    crops.append(padded.crop(crop_box))
                captioned = 0
                for index, crop in enumerate(crops):
                    inputs = processor(text=prompt, images=crop, return_tensors="pt")
                    with torch.no_grad():
                        generated = model.generate(
                            input_ids=inputs["input_ids"],
                            pixel_values=inputs["pixel_values"],
                            max_new_tokens=32,
                            num_beams=1,
                        )
                    text = processor.batch_decode(generated, skip_special_tokens=False)[0]
                    parsed = processor.post_process_generation(
                        text, task=prompt, image_size=(crop.width, crop.height)
                    )
                    caption = str(parsed.get(prompt, "")).strip()
                    if caption:
                        regions[index]["caption"] = caption
                        regions[index]["label"] = caption
                        captioned += 1
                return {"status": "ok", "captioned": captioned, "regions": len(regions)}
        except Exception as exc:
            return {
                "status": "Gap",
                "enabled": True,
                "reason": f"icon_caption inference failed: {type(exc).__name__}: {exc}",
                "missing_requirements": [f"caption runtime/model failure: {type(exc).__name__}: {exc}"],
            }

    def parse(self, params: dict[str, Any]) -> dict[str, Any]:
        capture_id = params.get("capture_id")
        if not isinstance(capture_id, str) or not (1 <= len(capture_id.encode("utf-8")) <= 256):
            raise WorkerFailure("invalid_request", "capture_id must contain 1 to 256 bytes")
        image_input = params.get("image")
        if not isinstance(image_input, dict):
            raise WorkerFailure("invalid_request", "params.image must be an object")
        decoded_image, image_sha256, width, height = validate_image(image_input)

        artifact = self._detector_artifact_status()
        if artifact["status"] != "ok":
            missing = self._detector_missing_requirements(artifact)
            if artifact["status"] == "missing":
                raise WorkerFailure(
                    "artifact_missing",
                    f"detector weights missing: {artifact['path']}",
                    {
                        "weights": artifact,
                        "missing_requirements": missing,
                        "remediation_commands": self._remediation_commands(artifact),
                    },
                )
            raise WorkerFailure(
                "artifact_hash_mismatch",
                f"detector weights failed verification ({artifact['status']}): {artifact['path']}",
                {
                    "weights": artifact,
                    "missing_requirements": missing,
                    "remediation_commands": self._remediation_commands(artifact),
                },
            )
        runtime_missing: list[str] = []
        for module_name, purpose in (
            ("torch", "torch.jit.load TorchScript execution"),
            ("torchvision", "torchvision.ops.nms"),
            ("numpy", "preprocessing and head decoding"),
            ("PIL.Image", "image decoding and letterbox"),
        ):
            info = self._module_info(module_name)
            if not info["available"]:
                runtime_missing.append(
                    f"python module '{module_name}' is not importable ({info['error']}); "
                    f"required for {purpose}"
                )
        if runtime_missing:
            raise WorkerFailure(
                "runtime_unavailable",
                "TorchScript runtime is unavailable on this machine",
                {
                    "missing_requirements": runtime_missing,
                    "remediation_commands": self._remediation_commands(artifact),
                },
            )

        try:
            inference = self._run_detector(decoded_image)
        except WorkerFailure:
            raise
        except Exception as exc:
            raise WorkerFailure(
                "inference_failed",
                f"icon_detect_v3 inference failed: {type(exc).__name__}: {exc}",
                {"weights": artifact, "reason": str(exc)},
            ) from exc

        regions = build_regions(
            inference["boxes"], inference["scores"], width, height
        )
        caption_status: dict[str, Any] | None = None
        if self.enable_caption:
            caption_status = self._caption_regions(decoded_image, regions)

        result: dict[str, Any] = {
            "capture_id": capture_id,
            "image": {"sha256": image_sha256, "width": width, "height": height},
            "coordinate_space": "image_pixels",
            "regions": regions,
            "runtime": "pytorch_torchscript",
            "identity": self._identity(),
            "text_geometry": "axis_aligned_bounds",
            "detector": {
                "imgsz": self.manifest["detector"]["imgsz"],
                "strides": self.manifest["detector"]["strides"],
                "conf_threshold": self.manifest["detector"]["conf_threshold"],
                "iou_threshold": self.manifest["detector"]["iou_threshold"],
                "letterbox_anchor": self.manifest["detector"]["letterbox_anchor"],
                "letterbox_fill": self.manifest["detector"]["letterbox_fill"],
                "letterbox": inference["geometry"],
                "raw_tensors": inference["raw_tensors"],
                "candidates_before_nms": inference["candidates_before_nms"],
                "kept": len(regions),
            },
            "process_metrics": {"peak_memory_mb": process_peak_memory_mb()},
        }
        if caption_status is not None:
            result["caption_status"] = caption_status
        return result

    # -- protocol -----------------------------------------------------------

    def handle_payload(self, payload: bytes) -> dict[str, Any]:
        try:
            return self._handle_payload(payload)
        except WorkerFailure as failure:
            return error_response(None, failure.code, failure.message, failure.details)
        except Exception as exc:  # never crash the stdio loop on one bad request
            print(f"omniparser-v3: unexpected error: {type(exc).__name__}: {exc}", file=sys.stderr)
            return error_response(
                None,
                "internal_error",
                f"unexpected worker error: {type(exc).__name__}: {exc}",
                {"reason": str(exc)},
            )

    def _handle_payload(self, payload: bytes) -> dict[str, Any]:
        try:
            value = json.loads(payload.decode("utf-8"))
        except Exception as exc:
            return error_response(
                None,
                "invalid_json",
                "request payload is not valid JSON",
                {"reason": str(exc)},
            )
        if not isinstance(value, dict):
            return error_response(
                None, "invalid_request", "request does not match the v1 schema",
                {"reason": "request payload must be a JSON object"},
            )
        raw_request_id = value.get("request_id")
        request_id: str | None = raw_request_id if isinstance(raw_request_id, str) else None
        allowed_keys = {"protocol", "request_id", "method", "params"}
        unexpected = sorted(set(value.keys()) - allowed_keys)
        missing = sorted(allowed_keys - set(value.keys()))
        if unexpected or missing or not isinstance(raw_request_id, str):
            reasons = []
            if missing:
                reasons.append(f"missing fields: {', '.join(missing)}")
            if unexpected:
                reasons.append(f"unknown fields: {', '.join(unexpected)}")
            if not isinstance(raw_request_id, str):
                reasons.append("request_id must be a string")
            return error_response(
                request_id,
                "invalid_request",
                "request does not match the v1 schema",
                {"reason": "; ".join(reasons)},
            )
        if value["protocol"] != PROTOCOL_VERSION:
            return error_response(
                request_id,
                "incompatible_protocol",
                f"unsupported protocol version: {value['protocol']}",
                {"supported": [PROTOCOL_VERSION]},
            )
        if not (1 <= len(request_id.encode("utf-8")) <= 128):
            return error_response(
                request_id,
                "invalid_request",
                "request_id must contain 1 to 128 bytes",
            )
        method = value["method"]
        params = value["params"]
        if not isinstance(method, str) or not isinstance(params, dict):
            return error_response(
                request_id,
                "invalid_request",
                "request does not match the v1 schema",
                {"reason": "method must be a string and params must be an object"},
            )
        try:
            if method == "health":
                if params:
                    raise WorkerFailure("invalid_request", "health params must be an empty object")
                result = self.health()
            elif method == "self_test":
                if params:
                    raise WorkerFailure("invalid_request", "self_test params must be an empty object")
                result = self.self_test()
            elif method == "parse":
                unexpected_params = sorted(set(params.keys()) - {"capture_id", "image"})
                missing_params = sorted({"capture_id", "image"} - set(params.keys()))
                if unexpected_params or missing_params:
                    raise WorkerFailure(
                        "invalid_request",
                        "parse params must contain exactly capture_id and image",
                        {
                            "missing_fields": missing_params,
                            "unknown_fields": unexpected_params,
                        },
                    )
                result = self.parse(params)
            else:
                raise WorkerFailure(
                    "invalid_request",
                    f"unsupported method: {method}",
                    {"supported": ["health", "self_test", "parse"]},
                )
        except WorkerFailure as failure:
            return error_response(request_id, failure.code, failure.message, failure.details)
        return ok_response(request_id, result)


# ---------------------------------------------------------------------------
# Image validation and region projection
# ---------------------------------------------------------------------------


def validate_image(image_input: dict[str, Any]) -> tuple["Image.Image", str, int, int]:
    expected_keys = {"media_type", "width", "height", "byte_length", "data_base64"}
    if set(image_input.keys()) != expected_keys:
        raise WorkerFailure(
            "invalid_request",
            "image metadata fields do not match the v1 schema",
            {
                "missing_fields": sorted(expected_keys - set(image_input.keys())),
                "unknown_fields": sorted(set(image_input.keys()) - expected_keys),
            },
        )
    media_type = image_input["media_type"]
    if media_type not in ("image/png", "image/jpeg"):
        raise WorkerFailure("invalid_image", "media_type must be image/png or image/jpeg")
    width = image_input["width"]
    height = image_input["height"]
    byte_length = image_input["byte_length"]
    data_base64 = image_input["data_base64"]
    if not all(isinstance(v, int) and not isinstance(v, bool) for v in (width, height, byte_length)):
        raise WorkerFailure("invalid_request", "width, height and byte_length must be integers")
    if not isinstance(data_base64, str):
        raise WorkerFailure("invalid_request", "data_base64 must be a string")
    if (
        width <= 0
        or height <= 0
        or width > MAX_IMAGE_DIMENSION
        or height > MAX_IMAGE_DIMENSION
        or width * height > MAX_IMAGE_PIXELS
    ):
        raise WorkerFailure(
            "invalid_image",
            "image dimensions exceed protocol limits",
            {
                "width": width,
                "height": height,
                "max_dimension": MAX_IMAGE_DIMENSION,
                "max_pixels": MAX_IMAGE_PIXELS,
            },
        )
    if byte_length <= 0 or byte_length > MAX_IMAGE_BYTES:
        raise WorkerFailure(
            "invalid_image",
            "image byte_length exceeds protocol limits",
            {"byte_length": byte_length, "max_bytes": MAX_IMAGE_BYTES},
        )
    expected_base64_length = ((byte_length + 2) // 3) * 4
    if len(data_base64) != expected_base64_length:
        raise WorkerFailure(
            "invalid_image",
            "data_base64 length is inconsistent with byte_length",
            {
                "declared_byte_length": byte_length,
                "expected_base64_length": expected_base64_length,
                "actual_base64_length": len(data_base64),
            },
        )
    try:
        raw = base64.b64decode(data_base64, validate=True)
    except Exception as exc:
        raise WorkerFailure(
            "invalid_image", "data_base64 is not valid base64", {"reason": str(exc)}
        ) from exc
    if len(raw) != byte_length:
        raise WorkerFailure(
            "invalid_image",
            "decoded image length does not match byte_length",
            {"expected": byte_length, "actual": len(raw)},
        )
    try:
        _require_math()
    except RuntimeError as exc:
        raise WorkerFailure(
            "runtime_unavailable",
            str(exc),
            {"missing_requirements": [str(exc)]},
        ) from exc
    expected_format = "PNG" if media_type == "image/png" else "JPEG"
    label = "PNG" if media_type == "image/png" else "JPEG"
    try:
        probe = Image.open(io.BytesIO(raw))
        actual_format = probe.format
        actual_size = probe.size
        probe.load()
    except Exception as exc:
        raise WorkerFailure(
            "invalid_image",
            f"image bytes are not a valid {label}",
            {"reason": f"{type(exc).__name__}: {exc}"},
        ) from exc
    if actual_format != expected_format:
        raise WorkerFailure(
            "invalid_image",
            f"image bytes are not a valid {label}",
            {"reason": f"decoded format is {actual_format}, expected {expected_format}"},
        )
    if actual_size != (width, height):
        raise WorkerFailure(
            "invalid_image",
            "decoded image dimensions do not match metadata",
            {
                "declared": {"width": width, "height": height},
                "actual": {"width": actual_size[0], "height": actual_size[1]},
            },
        )
    if actual_size[0] * actual_size[1] > MAX_IMAGE_PIXELS:
        raise WorkerFailure(
            "invalid_image", f"decoded {label} dimensions exceed image resource limits"
        )
    decoded = probe.convert("RGB")
    return decoded, hashlib.sha256(raw).hexdigest(), width, height


def build_regions(
    boxes: "np.ndarray", scores: "np.ndarray", width: int, height: int
) -> list[dict[str, Any]]:
    """Project float xyxy detections to the protocol's integer icon regions."""
    if np is None:
        raise RuntimeError(f"numpy unavailable: {_MATH_IMPORT_ERROR}")
    candidates: list[dict[str, Any]] = []
    for box, score in zip(np.asarray(boxes, dtype=np.float32), np.asarray(scores, dtype=np.float32)):
        if not np.all(np.isfinite(box)):
            continue
        x1 = max(0, int(np.floor(float(box[0]))))
        y1 = max(0, int(np.floor(float(box[1]))))
        x2 = max(0, min(width, int(np.ceil(float(box[2])))))
        y2 = max(0, min(height, int(np.ceil(float(box[3])))))
        x1 = min(x1, width)
        y1 = min(y1, height)
        if x2 <= x1 or y2 <= y1:
            continue
        candidates.append(
            {
                "x": x1,
                "y": y1,
                "width": x2 - x1,
                "height": y2 - y1,
                "confidence": float(score),
            }
        )
    candidates.sort(key=lambda item: (item["y"], item["x"], -item["confidence"]))
    regions: list[dict[str, Any]] = []
    for index, item in enumerate(candidates):
        regions.append(
            {
                "id": f"icon-{index + 1}",
                "kind": "icon",
                "bounds": {
                    "x": item["x"],
                    "y": item["y"],
                    "width": item["width"],
                    "height": item["height"],
                },
                "confidence": item["confidence"],
                "interactive": False,
                "class_id": 0,
                "label": "icon-class-0",
            }
        )
    return regions


# ---------------------------------------------------------------------------
# Response envelopes and CLI
# ---------------------------------------------------------------------------


def ok_response(request_id: str | None, result: dict[str, Any]) -> dict[str, Any]:
    response: dict[str, Any] = {"protocol": PROTOCOL_VERSION}
    if request_id is not None:
        response["request_id"] = request_id
    response["status"] = "ok"
    response["result"] = result
    return response


def error_response(
    request_id: str | None,
    code: str,
    message: str,
    details: dict[str, Any] | None = None,
) -> dict[str, Any]:
    response: dict[str, Any] = {"protocol": PROTOCOL_VERSION}
    if request_id is not None:
        response["request_id"] = request_id
    response["status"] = "error"
    error: dict[str, Any] = {"code": code, "message": message}
    if details is not None:
        error["details"] = details
    response["error"] = error
    return response


def serve_stdio(worker: Worker) -> int:
    stdin = sys.stdin.buffer
    stdout = sys.stdout.buffer
    while True:
        try:
            payload = read_frame(stdin)
        except FrameError as frame_error:
            response = error_response(None, frame_error.code, frame_error.message)
            write_frame(stdout, json.dumps(response, ensure_ascii=False).encode("utf-8"))
            return 0
        if payload is None:
            return 0
        response = worker.handle_payload(payload)
        write_frame(stdout, json.dumps(response, ensure_ascii=False).encode("utf-8"))


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Pluggable OmniParser icon_detect_v3 TorchScript worker speaking cua-perception/1"
    )
    parser.add_argument(
        "--manifest",
        default=str(Path(__file__).resolve().parent / "manifest.json"),
        help="path to the machine-readable worker manifest (default: manifest.json next to this script)",
    )
    parser.add_argument(
        "--weights-dir",
        default=None,
        help="directory holding fetched model-pack artifacts (default: model-packs/downloads)",
    )
    parser.add_argument(
        "--enable-caption",
        action="store_true",
        help="enable optional icon_caption (Florence-2, MIT) descriptions for detected icons",
    )
    parser.add_argument(
        "--health-check",
        action="store_true",
        help="print one health response JSON and exit 0 when ready, 1 otherwise",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="print one self_test response JSON and exit 0 when passed, 1 otherwise",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        worker = Worker(
            manifest_path=args.manifest,
            weights_dir=args.weights_dir,
            enable_caption=args.enable_caption,
        )
    except Exception as exc:
        print(f"omniparser-v3: failed to initialize worker: {exc}", file=sys.stderr)
        return 2
    if args.health_check:
        response = worker.handle_payload(
            json.dumps(
                {
                    "protocol": PROTOCOL_VERSION,
                    "request_id": "health-check",
                    "method": "health",
                    "params": {},
                }
            ).encode("utf-8")
        )
        print(json.dumps(response, ensure_ascii=False, indent=2))
        ready = response.get("status") == "ok" and response.get("result", {}).get("ready") is True
        return 0 if ready else 1
    if args.self_test:
        response = worker.handle_payload(
            json.dumps(
                {
                    "protocol": PROTOCOL_VERSION,
                    "request_id": "self-test",
                    "method": "self_test",
                    "params": {},
                }
            ).encode("utf-8")
        )
        print(json.dumps(response, ensure_ascii=False, indent=2))
        passed = (
            response.get("status") == "ok"
            and response.get("result", {}).get("passed") is True
        )
        return 0 if passed else 1
    return serve_stdio(worker)


if __name__ == "__main__":
    sys.exit(main())
