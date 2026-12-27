#!/usr/bin/env python3
"""Three-way icon-detection benchmark for RustCUA WU-2.1.

Compares on the same small-icon / 4K canvas corpus:
  1. native_hd_zoom_baseline    - no model dependency; same-frame native crop plus
                                  inverse coordinate mapping (measured live)
  2. icon_detect_v2_onnx_agpl   - ONNX / AGPL-3.0-only through workers/cua-perception
  3. icon_detect_v3_torchscript_mit - YOLOv9-E TorchScript / MIT through workers/omniparser-v3
                                  (plus an optional --enable-caption comparison route)

Every route whose weights or runtime are missing is reported as "status": "Gap"
with the exact gap reason and one-click fetch / measure commands. Results are
never fabricated with fixtures.
"""

from __future__ import annotations

import argparse
import base64
import io
import json
import math
import struct
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import worker as worker_module  # noqa: E402  (same-directory module)

try:
    import numpy as np
    from PIL import Image, ImageDraw

    Image.MAX_IMAGE_PIXELS = worker_module.MAX_IMAGE_PIXELS
except Exception as exc:  # pragma: no cover
    np = None  # type: ignore[assignment]
    Image = None  # type: ignore[assignment]
    ImageDraw = None  # type: ignore[assignment]
    _PIL_IMPORT_ERROR = f"{type(exc).__name__}: {exc}"
else:
    _PIL_IMPORT_ERROR = None

BENCHMARK_SCHEMA_VERSION = 1
CANVAS_4K = (3840, 2160)
DEFAULT_SEED = 20261220


# ---------------------------------------------------------------------------
# Synthetic 4K smoke corpus (deterministic input images + ground truth)
# ---------------------------------------------------------------------------


def _draw_icon(draw: "ImageDraw.ImageDraw", x: int, y: int, size: int, color: tuple[int, int, int], accent: tuple[int, int, int]) -> None:
    draw.rounded_rectangle([x, y, x + size - 1, y + size - 1], radius=max(2, size // 5), fill=color)
    margin = max(2, size // 4)
    draw.rectangle(
        [x + margin, y + margin, x + size - 1 - margin, y + size - 1 - margin],
        fill=accent,
    )


def _synthetic_layouts(seed: int) -> list[dict[str, Any]]:
    # Two deterministic 4K layouts with small (16-32 px) UI-like icons.
    base_a = [
        (96, 24, 24, (220, 68, 55), (255, 245, 240), "toolbar-save"),
        (216, 24, 24, (48, 132, 220), (240, 248, 255), "toolbar-open"),
        (336, 24, 24, (56, 168, 96), (240, 255, 244), "toolbar-check"),
        (456, 24, 24, (236, 170, 40), (60, 40, 0), "toolbar-warning"),
        (576, 24, 24, (120, 92, 200), (250, 246, 255), "toolbar-share"),
        (696, 24, 24, (90, 98, 110), (245, 245, 245), "toolbar-settings"),
        (248, 328, 28, (200, 60, 120), (255, 240, 248), "panel-favorite"),
        (2240, 420, 22, (30, 150, 160), (235, 255, 255), "canvas-pin"),
    ]
    base_b = [
        (64, 150, 32, (210, 76, 48), (255, 243, 236), "sidebar-home"),
        (64, 266, 32, (46, 110, 210), (238, 246, 255), "sidebar-cloud"),
        (64, 382, 32, (48, 158, 96), (238, 255, 244), "sidebar-lock"),
        (64, 498, 32, (232, 160, 32), (64, 44, 0), "sidebar-star"),
        (64, 614, 32, (112, 88, 196), (246, 242, 255), "sidebar-user"),
        (2900, 1540, 20, (190, 52, 64), (255, 240, 242), "panel-close"),
        (3090, 1540, 20, (50, 140, 90), (238, 255, 244), "panel-confirm"),
        (3280, 1540, 20, (70, 100, 180), (240, 244, 255), "panel-more"),
    ]
    # Seed perturbs the neutral background slightly so runs are identifiable.
    tint = (230 + seed % 7, 233 + seed % 5, 237 + seed % 3)
    return [
        {
            "id": "4k-toolbar-a",
            "background": tint,
            "icons": base_a,
            "chrome": [
                (0, 0, 3840, 71, (38, 42, 50)),
                (60, 180, 1800, 900, (250, 250, 252)),
                (1900, 180, 3760, 1980, (255, 255, 255)),
            ],
        },
        {
            "id": "4k-sidebar-b",
            "background": (tint[0], tint[1], tint[2] - 2),
            "icons": base_b,
            "chrome": [
                (0, 96, 179, 2080, (44, 48, 56)),
                (1860, 180, 3760, 1700, (252, 252, 254)),
            ],
        },
    ]


def _make_zoom_probes(sample_id: str, targets: list[dict[str, Any]], width: int, height: int) -> list[dict[str, Any]]:
    picks = [
        (targets[0], "native", 240, 160),
        (targets[min(len(targets) - 1, 2)], "native", 200, 160),
        (targets[-1], "upscaled_2x", 160, 120),
    ]
    probes: list[dict[str, Any]] = []
    for index, (target, mode, view_width, view_height) in enumerate(picks):
        bounds = target["bounds"]
        center_x = bounds["x"] + bounds["width"] // 2
        center_y = bounds["y"] + bounds["height"] // 2
        view_x = max(0, min(width - view_width, center_x - view_width // 2))
        view_y = max(0, min(height - view_height, center_y - view_height // 2))
        dx = center_x - view_x
        dy = center_y - view_y
        if mode == "native":
            delivery = {"width": view_width, "height": view_height}
            point_in_view = {"x": dx, "y": dy}
        else:
            delivery = {"width": view_width * 2, "height": view_height * 2}
            point_in_view = {"x": dx * 2, "y": dy * 2}
        probes.append(
            {
                "id": f"{sample_id}-probe-{index + 1}-{mode}",
                "target_id": target["id"],
                "mode": mode,
                "view": {
                    "x": view_x,
                    "y": view_y,
                    "width": view_width,
                    "height": view_height,
                },
                "delivery": delivery,
                "point_in_view": point_in_view,
                "expected_original_pixel": {"x": center_x, "y": center_y},
            }
        )
    return probes


def generate_synthetic_corpus(dest_dir: str | Path, seed: int = DEFAULT_SEED) -> dict[str, Any]:
    """Render deterministic 4K smoke corpus with small icons and ground truth."""
    if Image is None:
        raise RuntimeError(f"Pillow unavailable: {_PIL_IMPORT_ERROR}")
    root = Path(dest_dir)
    images_dir = root / "images"
    images_dir.mkdir(parents=True, exist_ok=True)
    width, height = CANVAS_4K
    samples: list[dict[str, Any]] = []
    for layout in _synthetic_layouts(seed):
        image = Image.new("RGB", (width, height), layout["background"])
        draw = ImageDraw.Draw(image)
        for x1, y1, x2, y2, color in layout["chrome"]:
            draw.rectangle([x1, y1, x2, y2], fill=color)
        targets: list[dict[str, Any]] = []
        for index, (x, y, size, color, accent, label) in enumerate(layout["icons"]):
            _draw_icon(draw, x, y, size, color, accent)
            targets.append(
                {
                    "id": f"{layout['id']}-icon-{index + 1}",
                    "kind": "icon",
                    "bounds": {"x": x, "y": y, "width": size, "height": size},
                    "label": label,
                    "color": list(color),
                }
            )
        relative_image = f"images/{layout['id']}.png"
        image.save(root / relative_image, format="PNG")
        samples.append(
            {
                "id": layout["id"],
                "image": relative_image,
                "canvas": {"width": width, "height": height},
                "targets": targets,
                "zoom_probes": _make_zoom_probes(layout["id"], targets, width, height),
            }
        )
    manifest = {
        "schema_version": 1,
        "name": "synthetic-4k-small-icons",
        "kind": "synthetic_smoke",
        "seed": seed,
        "samples": samples,
    }
    (root / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2), encoding="utf-8"
    )
    return manifest


def load_corpus(corpus_dir: Path) -> dict[str, Any]:
    manifest_path = corpus_dir / "manifest.json"
    if not manifest_path.is_file():
        raise FileNotFoundError(f"corpus manifest not found: {manifest_path}")
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    if not isinstance(manifest, dict) or not isinstance(manifest.get("samples"), list):
        raise ValueError("corpus manifest must contain a samples array")
    resolved_root = corpus_dir.resolve()
    for sample in manifest["samples"]:
        image_path = (corpus_dir / sample["image"]).resolve()
        if resolved_root not in image_path.parents:
            raise ValueError(f"sample image escapes corpus directory: {sample['image']}")
        if not image_path.is_file():
            raise FileNotFoundError(f"sample image missing: {image_path}")
    manifest["_resolved_dir"] = str(resolved_root)
    return manifest


# ---------------------------------------------------------------------------
# Native HD zoom baseline (no external model dependency)
# ---------------------------------------------------------------------------


def inverse_zoom_point(
    point_in_view: dict[str, Any], view: dict[str, Any], delivery: dict[str, Any]
) -> tuple[int, int]:
    """Map a delivered pixel index back to the original canvas pixel.

    Native left edge L, native width W, delivered width w:
        original_col = L + floor((2*i + 1) * W / (2*w))
    and identically for rows. A native 1:1 delivery (w == W) is the identity;
    an upscaled delivery resolves each delivered pixel to the nearest center
    pixel in the native crop with integer-exact arithmetic.
    """
    view_x = int(view["x"])
    view_y = int(view["y"])
    view_w = int(view["width"])
    view_h = int(view["height"])
    deliv_w = int(delivery["width"])
    deliv_h = int(delivery["height"])
    if view_w <= 0 or view_h <= 0 or deliv_w <= 0 or deliv_h <= 0:
        raise ValueError("view and delivery dimensions must be positive")
    pixel_x = int(point_in_view["x"])
    pixel_y = int(point_in_view["y"])
    if not (0 <= pixel_x < deliv_w and 0 <= pixel_y < deliv_h):
        raise ValueError("point_in_view lies outside the delivered view")
    source_x = view_x + ((2 * pixel_x + 1) * view_w) // (2 * deliv_w)
    source_y = view_y + ((2 * pixel_y + 1) * view_h) // (2 * deliv_h)
    return source_x, source_y


def _bounds_contains_point(bounds: dict[str, Any], x: int, y: int) -> bool:
    return (
        bounds["x"] <= x < bounds["x"] + bounds["width"]
        and bounds["y"] <= y < bounds["y"] + bounds["height"]
    )


def run_zoom_baseline(corpus: dict[str, Any], corpus_dir: Path, inverse_iterations: int = 2000) -> dict[str, Any]:
    phase_start = time.perf_counter_ns()
    if Image is None:
        return {
            "status": "Gap",
            "gap_reasons": [f"Pillow unavailable: {_PIL_IMPORT_ERROR}"],
            "metrics": None,
        }
    total_probes = 0
    hits = 0
    errors_px: list[float] = []
    native_pixel_checks = 0
    native_pixel_matches = 0
    probe_latencies_ms: list[float] = []
    per_probe: list[dict[str, Any]] = []
    inverse_map_seconds = 0.0
    inverse_map_count = 0
    for sample in corpus["samples"]:
        image_path = corpus_dir / sample["image"]
        with Image.open(image_path) as opened:
            image = opened.convert("RGB")
        actual_size = (image.width, image.height)
        declared = sample.get("canvas")
        if declared and actual_size != (declared["width"], declared["height"]):
            return {
                "status": "Gap",
                "gap_reasons": [
                    f"sample {sample['id']}: image size {actual_size} != declared canvas "
                    f"({declared['width']}x{declared['height']})"
                ],
                "metrics": None,
            }
        targets = {target["id"]: target for target in sample.get("targets", [])}
        for probe in sample.get("zoom_probes", []):
            view = probe["view"]
            delivery = probe["delivery"]
            if (
                view["x"] < 0
                or view["y"] < 0
                or view["x"] + view["width"] > image.width
                or view["y"] + view["height"] > image.height
            ):
                return {
                    "status": "Gap",
                    "gap_reasons": [f"probe {probe['id']}: view lies outside the canvas"],
                    "metrics": None,
                }
            total_probes += 1
            probe_start = time.perf_counter_ns()
            crop_box = (
                view["x"],
                view["y"],
                view["x"] + view["width"],
                view["y"] + view["height"],
            )
            cropped = image.crop(crop_box)
            delivered = cropped
            if (delivery["width"], delivery["height"]) != (cropped.width, cropped.height):
                delivered = cropped.resize(
                    (delivery["width"], delivery["height"]), Image.BILINEAR
                )
            mapped_x, mapped_y = inverse_zoom_point(
                probe["point_in_view"], view, delivery
            )
            probe_latency_ms = (time.perf_counter_ns() - probe_start) / 1_000_000.0
            probe_latencies_ms.append(probe_latency_ms)

            map_start = time.perf_counter_ns()
            for _ in range(inverse_iterations):
                inverse_zoom_point(probe["point_in_view"], view, delivery)
            inverse_map_seconds += (time.perf_counter_ns() - map_start) / 1_000_000_000.0
            inverse_map_count += inverse_iterations

            expected = probe["expected_original_pixel"]
            error = math.hypot(mapped_x - expected["x"], mapped_y - expected["y"])
            errors_px.append(error)
            target = targets.get(probe["target_id"])
            if target is not None and _bounds_contains_point(target["bounds"], mapped_x, mapped_y):
                hits += 1
            pixel_match: bool | None = None
            if (delivery["width"], delivery["height"]) == (view["width"], view["height"]):
                native_pixel_checks += 1
                delivered_pixel = delivered.getpixel(
                    (int(probe["point_in_view"]["x"]), int(probe["point_in_view"]["y"]))
                )
                original_pixel = image.getpixel((mapped_x, mapped_y))
                pixel_match = delivered_pixel == original_pixel
                if pixel_match:
                    native_pixel_matches += 1
            per_probe.append(
                {
                    "id": probe["id"],
                    "mode": probe.get("mode"),
                    "mapped_original_pixel": {"x": mapped_x, "y": mapped_y},
                    "expected_original_pixel": expected,
                    "error_px": error,
                    "target_hit": target is not None
                    and _bounds_contains_point(target["bounds"], mapped_x, mapped_y),
                    "native_pixel_color_match": pixel_match,
                    "latency_ms": probe_latency_ms,
                }
            )
    phase_ms = (time.perf_counter_ns() - phase_start) / 1_000_000.0
    hit_rate = hits / total_probes if total_probes else None
    misclick_rate = (total_probes - hits) / total_probes if total_probes else None
    max_error = max(errors_px) if errors_px else None
    pixel_match_rate = (
        native_pixel_matches / native_pixel_checks if native_pixel_checks else None
    )
    passed = (
        total_probes > 0
        and hit_rate == 1.0
        and max_error == 0.0
        and (pixel_match_rate == 1.0 if pixel_match_rate is not None else True)
    )
    peak_mb = worker_module.process_peak_memory_mb()
    return {
        "status": "Measured",
        "name": "Native HD zoom baseline (no external model)",
        "engine": "rustcua_native_zoom_crop_and_inverse_map",
        "license": "none (RustCUA native, no model weights)",
        "passed": passed,
        "gap_reasons": [],
        "metrics": {
            "probes": total_probes,
            "hits": hits,
            "hit_rate": hit_rate,
            "misclick_rate": misclick_rate,
            "coordinate_error_px_max": max_error,
            "coordinate_error_px_mean": (
                sum(errors_px) / len(errors_px) if errors_px else None
            ),
            "zero_px_error_probes": sum(1 for e in errors_px if e == 0.0),
            "native_pixel_color_match_rate": pixel_match_rate,
            "native_pixel_checks": native_pixel_checks,
            "latency_ms": {
                "probe_crop_and_map_mean": (
                    sum(probe_latencies_ms) / len(probe_latencies_ms)
                    if probe_latencies_ms
                    else None
                ),
                "inverse_map_mean": (
                    (inverse_map_seconds / inverse_map_count) * 1000.0
                    if inverse_map_count
                    else None
                ),
                "total_phase_ms": phase_ms,
            },
            "peak_memory_mb": peak_mb,
            "memory_measurement": "benchmark process peak working set (GetProcessMemoryInfo / ru_maxrss); includes harness and image loading",
            "per_probe": per_probe,
        },
    }


# ---------------------------------------------------------------------------
# Scoring for detection routes
# ---------------------------------------------------------------------------


def _rect_iou(a: dict[str, Any], b: dict[str, Any]) -> float:
    ax1, ay1 = a["x"], a["y"]
    ax2, ay2 = ax1 + a["width"], ay1 + a["height"]
    bx1, by1 = b["x"], b["y"]
    bx2, by2 = bx1 + b["width"], by1 + b["height"]
    ix1, iy1 = max(ax1, bx1), max(ay1, by1)
    ix2, iy2 = min(ax2, bx2), min(ay2, by2)
    inter = max(0, ix2 - ix1) * max(0, iy2 - iy1)
    union = a["width"] * a["height"] + b["width"] * b["height"] - inter
    return inter / union if union > 0 else 0.0


def _region_matches_target(region: dict[str, Any], target: dict[str, Any]) -> bool:
    bounds = region["bounds"]
    tb = target["bounds"]
    center_x = bounds["x"] + bounds["width"] / 2.0
    center_y = bounds["y"] + bounds["height"] / 2.0
    center_inside = tb["x"] <= center_x <= tb["x"] + tb["width"] and tb["y"] <= center_y <= tb["y"] + tb["height"]
    return center_inside or _rect_iou(bounds, tb) >= 0.5


def score_regions(
    samples: list[dict[str, Any]], regions_by_sample: dict[str, list[dict[str, Any]]]
) -> dict[str, Any]:
    total_targets = 0
    hits = 0
    total_predicted = 0
    false_positives = 0
    per_sample: list[dict[str, Any]] = []
    for sample in samples:
        targets = sample.get("targets", [])
        regions = [
            region
            for region in regions_by_sample.get(sample["id"], [])
            if region.get("kind") == "icon"
        ]
        matched_regions: set[int] = set()
        sample_hits = 0
        for target in targets:
            total_targets += 1
            matched = False
            for index, region in enumerate(regions):
                if _region_matches_target(region, target):
                    matched = True
                    matched_regions.add(index)
            if matched:
                hits += 1
                sample_hits += 1
        sample_fp = len(regions) - len(matched_regions)
        total_predicted += len(regions)
        false_positives += sample_fp
        per_sample.append(
            {
                "sample_id": sample["id"],
                "targets": len(targets),
                "hits": sample_hits,
                "predicted_icons": len(regions),
                "false_positives": sample_fp,
            }
        )
    return {
        "targets": total_targets,
        "hits": hits,
        "hit_rate": hits / total_targets if total_targets else None,
        "predicted_icons": total_predicted,
        "false_positives": false_positives,
        "misclick_rate": (false_positives / total_predicted) if total_predicted else 0.0,
        "per_sample": per_sample,
    }


# ---------------------------------------------------------------------------
# Subprocess measurement helpers
# ---------------------------------------------------------------------------


def sample_child_peak_mb(proc: "subprocess.Popen[bytes]") -> tuple[float | None, str]:
    """Read a still-running child process's peak memory via OS APIs."""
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

            handle = getattr(proc, "_handle", None)
            if handle is None:
                return None, "unavailable: no process handle"
            counters = ProcessMemoryCounters()
            counters.cb = ctypes.sizeof(counters)
            psapi = ctypes.windll.psapi
            psapi.GetProcessMemoryInfo.argtypes = [
                wintypes.HANDLE,
                ctypes.c_void_p,
                wintypes.DWORD,
            ]
            psapi.GetProcessMemoryInfo.restype = wintypes.BOOL
            if psapi.GetProcessMemoryInfo(
                wintypes.HANDLE(int(handle)), ctypes.byref(counters), counters.cb
            ):
                return (
                    float(counters.PeakWorkingSetSize) / (1024.0 * 1024.0),
                    "windows_peak_working_set_mb",
                )
            return None, "unavailable: GetProcessMemoryInfo failed"
        status_path = Path(f"/proc/{proc.pid}/status")
        if status_path.exists():
            for line in status_path.read_text(encoding="utf-8").splitlines():
                if line.startswith("VmHWM:"):
                    return int(line.split()[1]) / 1024.0, "linux_vmhwm_mb"
        return None, "unavailable: no VmHWM for this platform"
    except Exception as exc:
        return None, f"unavailable: {type(exc).__name__}: {exc}"


class StdioWorkerClient:
    """cua-perception/1 stdio client used to measure real worker processes."""

    def __init__(self, argv: list[str], cwd: str | None = None) -> None:
        self.argv = argv
        self.proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=cwd,
        )
        self._counter = 0

    def request(
        self, method: str, params: dict[str, Any], timeout_hint: str = ""
    ) -> tuple[dict[str, Any], float]:
        self._counter += 1
        request_id = f"benchmark-{method}-{self._counter}"
        payload = json.dumps(
            {
                "protocol": worker_module.PROTOCOL_VERSION,
                "request_id": request_id,
                "method": method,
                "params": params,
            }
        ).encode("utf-8")
        start = time.perf_counter_ns()
        assert self.proc.stdin is not None and self.proc.stdout is not None
        try:
            worker_module.write_frame(self.proc.stdin, payload)
            raw = worker_module.read_frame(self.proc.stdout)
        except Exception as exc:
            raise RuntimeError(
                f"worker stdio failure during {method}{timeout_hint}: {type(exc).__name__}: {exc}"
            ) from exc
        elapsed_ms = (time.perf_counter_ns() - start) / 1_000_000.0
        if raw is None:
            raise RuntimeError(
                f"worker closed stdout during {method}{timeout_hint}; stderr={self.stderr_tail()}"
            )
        try:
            response = json.loads(raw.decode("utf-8"))
        except Exception as exc:
            raise RuntimeError(
                f"worker returned non-JSON frame during {method}: {type(exc).__name__}: {exc}"
            ) from exc
        return response, elapsed_ms

    def stderr_tail(self, limit: int = 2000) -> str:
        try:
            if self.proc.poll() is None:
                return "(stderr not drained while process is running)"
            data = self.proc.stderr.read() if self.proc.stderr else b""
            return data.decode("utf-8", "replace").strip()[-limit:]
        except Exception as exc:
            return f"(stderr unavailable: {exc})"

    def close(self) -> str:
        stderr_text = ""
        try:
            if self.proc.stdin is not None:
                try:
                    self.proc.stdin.close()
                except OSError:
                    pass
            try:
                self.proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
            if self.proc.stderr is not None:
                stderr_text = self.proc.stderr.read().decode("utf-8", "replace").strip()[-2000:]
        finally:
            for stream in (self.proc.stdout, self.proc.stderr):
                try:
                    if stream is not None:
                        stream.close()
                except OSError:
                    pass
        return stderr_text


def _parse_request_params(sample: dict[str, Any], image_bytes: bytes, width: int, height: int) -> dict[str, Any]:
    encoded = base64.b64encode(image_bytes).decode("ascii")
    return {
        "capture_id": sample["id"],
        "image": {
            "media_type": "image/png",
            "width": width,
            "height": height,
            "byte_length": len(image_bytes),
            "data_base64": encoded,
        },
    }


def _image_dimensions(image_bytes: bytes) -> tuple[int, int]:
    if len(image_bytes) < 24 or image_bytes[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError("corpus sample is not a PNG")
    width = struct.unpack(">I", image_bytes[16:20])[0]
    height = struct.unpack(">I", image_bytes[20:24])[0]
    return width, height


def _run_model_route(
    *,
    route_id: str,
    name: str,
    engine: str,
    license_label: str,
    argv: list[str],
    corpus: dict[str, Any],
    corpus_dir: Path,
    fetch_command: str,
    measure_command: str,
    extra_capabilities: list[str] | None = None,
) -> dict[str, Any]:
    client: StdioWorkerClient | None = None
    try:
        startup_start = time.perf_counter_ns()
        client = StdioWorkerClient(argv)
        health_response, health_latency_ms = client.request("health", {})
        startup_ms = (time.perf_counter_ns() - startup_start) / 1_000_000.0
        health = health_response.get("result") if health_response.get("status") == "ok" else None
        if not isinstance(health, dict) or health.get("ready") is not True:
            missing: list[str] = []
            if isinstance(health, dict):
                missing = list(health.get("missing_requirements") or [])
            if not missing:
                error = health_response.get("error", {})
                missing = [
                    f"worker health failed: {error.get('code', 'unknown')}: {error.get('message', health_response)}"
                ]
            return {
                "route_id": route_id,
                "name": name,
                "engine": engine,
                "license": license_label,
                "status": "Gap",
                "metrics": None,
                "gap_reasons": missing,
                "missing_requirements": missing,
                "fetch_command": fetch_command,
                "measure_command": measure_command,
                "worker_health": health,
            }

        regions_by_sample: dict[str, list[dict[str, Any]]] = {}
        latencies_ms: list[float] = []
        caption_statuses: list[dict[str, Any]] = []
        for sample in corpus["samples"]:
            image_bytes = (corpus_dir / sample["image"]).read_bytes()
            width, height = _image_dimensions(image_bytes)
            params = _parse_request_params(sample, image_bytes, width, height)
            response, latency_ms = client.request("parse", params)
            if response.get("status") != "ok":
                error = response.get("error", {})
                reason = (
                    f"worker parse failed for {sample['id']}: "
                    f"{error.get('code', 'unknown')}: {error.get('message', '')}"
                )
                missing = []
                if isinstance(error.get("details"), dict):
                    missing = list(error["details"].get("missing_requirements") or [])
                return {
                    "route_id": route_id,
                    "name": name,
                    "engine": engine,
                    "license": license_label,
                    "status": "Gap",
                    "metrics": None,
                    "gap_reasons": [reason] + missing,
                    "missing_requirements": missing,
                    "fetch_command": fetch_command,
                    "measure_command": measure_command,
                    "worker_health": health,
                }
            result = response["result"]
            regions_by_sample[sample["id"]] = result.get("regions", [])
            latencies_ms.append(latency_ms)
            if "caption_status" in result:
                caption_statuses.append(result["caption_status"])
        peak_mb, memory_method = sample_child_peak_mb(client.proc)
        closed_stderr = client.close()
        client = None
        metrics = score_regions(corpus["samples"], regions_by_sample)
        metrics.update(
            {
                "samples_evaluated": len(corpus["samples"]),
                "latency_ms": {
                    "parse_mean": sum(latencies_ms) / len(latencies_ms) if latencies_ms else None,
                    "parse_max": max(latencies_ms) if latencies_ms else None,
                    "parse_total": sum(latencies_ms),
                    "worker_startup_and_health": startup_ms,
                    "health_roundtrip": health_latency_ms,
                },
                "peak_memory_mb": peak_mb,
                "memory_measurement": memory_method,
            }
        )
        captions = None
        if caption_statuses:
            captions = {
                "statuses": [status.get("status") for status in caption_statuses],
                "details": caption_statuses,
            }
            metrics["caption"] = captions
        route: dict[str, Any] = {
            "route_id": route_id,
            "name": name,
            "engine": engine,
            "license": license_label,
            "status": "Measured",
            "metrics": metrics,
            "gap_reasons": [],
            "missing_requirements": [],
            "fetch_command": fetch_command,
            "measure_command": measure_command,
            "worker_health": health,
            "capabilities": health.get("capabilities", []),
        }
        if extra_capabilities:
            route["extra_capabilities"] = extra_capabilities
        if closed_stderr:
            route["worker_stderr_tail"] = closed_stderr
        return route
    except Exception as exc:
        if client is not None:
            stderr_tail = client.close()
        else:
            stderr_tail = ""
        reason = f"{type(exc).__name__}: {exc}"
        if stderr_tail:
            reason += f"; worker stderr: {stderr_tail}"
        return {
            "route_id": route_id,
            "name": name,
            "engine": engine,
            "license": license_label,
            "status": "Gap",
            "metrics": None,
            "gap_reasons": [reason],
            "missing_requirements": [reason],
            "fetch_command": fetch_command,
            "measure_command": measure_command,
        }


# ---------------------------------------------------------------------------
# Route builders
# ---------------------------------------------------------------------------


def run_v2_route(
    args: argparse.Namespace, corpus: dict[str, Any], corpus_dir: Path
) -> dict[str, Any]:
    route_id = "icon_detect_v2_onnx_agpl"
    name = "icon_detect v2 (ONNX / AGPL-3.0-only via workers/cua-perception)"
    engine = "onnxruntime_cpu"
    license_label = "AGPL-3.0-only"
    fetch_command = (
        "python model-packs/fetch_model_packs.py --pack omniparser-v2-onnx-agpl "
        "--dest model-packs/downloads"
    )
    measure_command = (
        "python workers/omniparser-v3/benchmark_compare.py --corpus-dir <corpus-dir> "
        "--cua-perception-bin <workers/cua-perception/cua-perception[.exe]> "
        "--v2-manifest <model-manifest.json> --ort-lib <onnxruntime library> "
        "--v3-weights-dir model-packs/downloads --output .tmp/benchmark_compare.json"
    )
    gaps: list[str] = []
    if args.cua_perception_bin is None:
        gaps.append(
            "no --cua-perception-bin supplied; build workers/cua-perception for this host target "
            "and pass the compiled binary path"
        )
    elif not Path(args.cua_perception_bin).is_file():
        gaps.append(f"--cua-perception-bin is not a regular file: {args.cua_perception_bin}")
    if args.v2_manifest is None:
        gaps.append(
            "no --v2-manifest supplied; assemble model-manifest.json from "
            "workers/cua-perception/models/model-manifest.template.json after fetching the pack"
        )
    elif not Path(args.v2_manifest).is_file():
        gaps.append(f"--v2-manifest is not a regular file: {args.v2_manifest}")
    if args.ort_lib is None:
        gaps.append(
            "no --ort-lib supplied; fetch the ONNX Runtime 1.26.0 library for this host target "
            "(pack omniparser-v2-onnx-agpl pins it) and pass its path"
        )
    elif not Path(args.ort_lib).is_file():
        gaps.append(f"--ort-lib is not a regular file: {args.ort_lib}")
    if gaps:
        return {
            "route_id": route_id,
            "name": name,
            "engine": engine,
            "license": license_label,
            "status": "Gap",
            "metrics": None,
            "gap_reasons": gaps,
            "missing_requirements": gaps,
            "fetch_command": fetch_command,
            "measure_command": measure_command,
        }
    argv = [
        str(args.cua_perception_bin),
        "--manifest",
        str(args.v2_manifest),
        "--onnx-runtime-library",
        str(args.ort_lib),
        "--extension-id",
        "cua-perception",
        "--extension-version",
        "benchmark-compare",
    ]
    return _run_model_route(
        route_id=route_id,
        name=name,
        engine=engine,
        license_label=license_label,
        argv=argv,
        corpus=corpus,
        corpus_dir=corpus_dir,
        fetch_command=fetch_command,
        measure_command=measure_command,
    )


def run_v3_route(
    args: argparse.Namespace,
    corpus: dict[str, Any],
    corpus_dir: Path,
    *,
    enable_caption: bool,
    weights_dir: Path,
    manifest_path: Path,
) -> dict[str, Any]:
    route_id = (
        "icon_detect_v3_torchscript_mit_with_caption"
        if enable_caption
        else "icon_detect_v3_torchscript_mit"
    )
    name = (
        "icon_detect_v3 YOLOv9-E TorchScript + icon_caption (MIT via workers/omniparser-v3)"
        if enable_caption
        else "icon_detect_v3 YOLOv9-E TorchScript (MIT via workers/omniparser-v3)"
    )
    pack = "omniparser-icon-caption-mit" if enable_caption else "omniparser-v3-torchscript-mit"
    fetch_commands = [
        f"python model-packs/fetch_model_packs.py --pack omniparser-v3-torchscript-mit --dest {weights_dir}"
    ]
    if enable_caption:
        fetch_commands.append(
            f"python model-packs/fetch_model_packs.py --pack omniparser-icon-caption-mit --dest {weights_dir}"
        )
    fetch_command = " && ".join(fetch_commands)
    measure_command = (
        "python workers/omniparser-v3/benchmark_compare.py --corpus-dir <corpus-dir> "
        f"--v3-weights-dir {weights_dir} --manifest {manifest_path} "
        + ("--enable-caption " if enable_caption else "")
        + "--output .tmp/benchmark_compare.json"
    )
    worker_script = SCRIPT_DIR / "worker.py"
    argv = [
        sys.executable,
        "-B",
        str(worker_script),
        "--manifest",
        str(manifest_path),
        "--weights-dir",
        str(weights_dir),
    ]
    if enable_caption:
        argv.append("--enable-caption")
    if not manifest_path.is_file():
        reason = f"worker manifest is missing: {manifest_path}"
        return {
            "route_id": route_id,
            "name": name,
            "engine": "pytorch_torchscript",
            "license": "MIT" if not enable_caption else "MIT (detector and icon_caption)",
            "status": "Gap",
            "metrics": None,
            "gap_reasons": [reason],
            "missing_requirements": [reason],
            "fetch_command": fetch_command,
            "measure_command": measure_command,
        }
    route = _run_model_route(
        route_id=route_id,
        name=name,
        engine="pytorch_torchscript + transformers (icon_caption)" if enable_caption else "pytorch_torchscript",
        license_label="MIT" if not enable_caption else "MIT (icon_caption)",
        argv=argv,
        corpus=corpus,
        corpus_dir=corpus_dir,
        fetch_command=fetch_command,
        measure_command=measure_command,
        extra_capabilities=[pack],
    )
    return route


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Compare native HD zoom baseline vs OmniParser v2 ONNX vs v3 TorchScript on the same 4K corpus"
    )
    parser.add_argument(
        "--corpus-dir",
        type=Path,
        default=None,
        help="corpus directory containing manifest.json and images/ (default: deterministic synthetic 4K smoke corpus)",
    )
    parser.add_argument(
        "--write-synthetic-corpus",
        type=Path,
        default=None,
        help="write the deterministic synthetic 4K corpus to this directory and exit",
    )
    parser.add_argument("--seed", type=int, default=DEFAULT_SEED, help="seed for the synthetic corpus")
    parser.add_argument("--cua-perception-bin", default=None, help="path to compiled workers/cua-perception binary")
    parser.add_argument("--v2-manifest", default=None, help="path to model-manifest.json for v2 ONNX")
    parser.add_argument("--ort-lib", default=None, help="path to ONNX Runtime 1.26.0 library for v2")
    parser.add_argument(
        "--v3-weights-dir",
        type=Path,
        default=REPO_ROOT / "model-packs" / "downloads",
        help="directory holding fetched omniparser-v3 model-pack artifacts",
    )
    parser.add_argument(
        "--manifest",
        type=Path,
        default=SCRIPT_DIR / "manifest.json",
        help="path to workers/omniparser-v3/manifest.json",
    )
    parser.add_argument(
        "--enable-caption",
        action="store_true",
        help="also run a comparison route with icon_caption enabled",
    )
    parser.add_argument(
        "--inverse-iterations",
        type=int,
        default=2000,
        help="iterations for the inverse coordinate map latency measurement",
    )
    parser.add_argument("--output", type=Path, default=None, help="write the JSON report to this path")
    parser.add_argument(
        "--require-all",
        action="store_true",
        help="exit 3 when any route reports Gap instead of exiting 0 after writing the report",
    )
    return parser


def _print_summary(report: dict[str, Any]) -> None:
    print(f"corpus: {report['corpus']['name']} ({report['corpus']['kind']}, samples={report['corpus']['sample_count']})")
    for route in report["routes"]:
        if route["status"] == "Measured":
            metrics = route["metrics"]
            if "hit_rate" in metrics:
                print(
                    f"  [Measured] {route['route_id']}: hit_rate={metrics['hit_rate']} "
                    f"misclick_rate={metrics['misclick_rate']} "
                    f"latency_mean_ms={metrics['latency_ms'].get('parse_mean', metrics['latency_ms'].get('probe_crop_and_map_mean'))} "
                    f"peak_memory_mb={metrics.get('peak_memory_mb')}"
                )
            else:
                print(f"  [Measured] {route['route_id']}: {metrics}")
        else:
            print(f"  [Gap]      {route['route_id']}: {route['gap_reasons'][0] if route['gap_reasons'] else 'missing requirements'}")
            if route.get("fetch_command"):
                print(f"             fetch:   {route['fetch_command']}")
            if route.get("measure_command"):
                print(f"             measure: {route['measure_command']}")


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.write_synthetic_corpus is not None:
        manifest = generate_synthetic_corpus(args.write_synthetic_corpus, seed=args.seed)
        print(f"wrote synthetic corpus to {args.write_synthetic_corpus} ({len(manifest['samples'])} samples)")
        return 0

    temp_context: tempfile.TemporaryDirectory[str] | None = None
    try:
        if args.corpus_dir is not None:
            corpus_dir = args.corpus_dir
            corpus = load_corpus(corpus_dir)
            corpus_kind = corpus.get("kind", "provided")
        else:
            temp_context = tempfile.TemporaryDirectory(prefix="rustcua-benchmark-corpus-")
            corpus_dir = Path(temp_context.name)
            corpus = generate_synthetic_corpus(corpus_dir, seed=args.seed)
            corpus_kind = "synthetic_smoke"
    except Exception as exc:
        print(f"error: cannot load corpus: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 2

    try:
        routes: list[dict[str, Any]] = []
        zoom_route = run_zoom_baseline(
            corpus, corpus_dir, inverse_iterations=max(1, args.inverse_iterations)
        )
        zoom_route["route_id"] = "native_hd_zoom_baseline"
        routes.append(zoom_route)
        routes.append(run_v2_route(args, corpus, corpus_dir))
        weights_dir = args.v3_weights_dir if args.v3_weights_dir is not None else REPO_ROOT / "model-packs" / "downloads"
        manifest_path = args.manifest if args.manifest is not None else SCRIPT_DIR / "manifest.json"
        routes.append(
            run_v3_route(
                args,
                corpus,
                corpus_dir,
                enable_caption=False,
                weights_dir=weights_dir,
                manifest_path=manifest_path,
            )
        )
        if args.enable_caption:
            routes.append(
                run_v3_route(
                    args,
                    corpus,
                    corpus_dir,
                    enable_caption=True,
                    weights_dir=weights_dir,
                    manifest_path=manifest_path,
                )
            )

        def _count(key: str) -> int:
            return sum(
                len(sample.get(key, [])) for sample in corpus["samples"] if isinstance(sample, dict)
            )

        report = {
            "schema_version": BENCHMARK_SCHEMA_VERSION,
            "generated_at": datetime.now(timezone.utc).isoformat(),
            "corpus": {
                "dir": str(corpus_dir),
                "name": corpus.get("name", "unnamed"),
                "kind": corpus_kind,
                "sample_count": len(corpus["samples"]),
                "target_count": _count("targets"),
                "probe_count": _count("zoom_probes"),
                "canvas_sizes": [
                    [sample.get("canvas", {}).get("width"), sample.get("canvas", {}).get("height")]
                    for sample in corpus["samples"]
                ],
            },
            "metric_definitions": {
                "hit_rate": "matched ground-truth targets / total ground-truth targets; a predicted icon matches when its box center lies inside the target bounds or IoU >= 0.5",
                "misclick_rate": "predicted icon regions matching no ground-truth target / total predicted icon regions (0.0 when nothing was predicted)",
                "latency_ms": "wall-clock time; for worker routes it includes cua-perception/1 frame round-trip; for zoom baseline it is crop + inverse map per probe plus pure inverse-map loop mean",
                "peak_memory_mb": "OS-reported peak working set / RSS: child process for worker routes, benchmark process for the in-process zoom baseline",
                "zoom_coordinate_error_px": "Euclidean distance between inverse-mapped original pixel and expected original pixel (0 px expected)",
            },
            "routes": routes,
            "all_routes_measured": all(route["status"] == "Measured" for route in routes),
            "gaps": [route["route_id"] for route in routes if route["status"] == "Gap"],
        }

        if args.output is not None:
            args.output.parent.mkdir(parents=True, exist_ok=True)
            args.output.write_text(
                json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8"
            )
            _print_summary(report)
            print(f"report: {args.output}")
        else:
            print(json.dumps(report, ensure_ascii=False, indent=2))

        if args.require_all and report["gaps"]:
            return 3
        return 0
    finally:
        if temp_context is not None:
            temp_context.cleanup()


if __name__ == "__main__":
    sys.exit(main())
