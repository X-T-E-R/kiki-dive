#!/usr/bin/env python3
"""Deterministic tests for model-packs/ and workers/omniparser-v3/.

No model weights are downloaded and no inference result is fabricated: tests
verify lock metadata, fail-closed SHA-256 rejection, the cua-perception/1
frame protocol, top-left letterbox / inverse-mapping math on 4K images, and
honest Gap reporting of benchmark_compare.py when weights or runtimes are
absent.
"""

from __future__ import annotations

import base64
import hashlib
import io
import json
import os
import re
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
WORKERS_DIR = REPO_ROOT / "workers" / "omniparser-v3"
MODEL_PACKS_DIR = REPO_ROOT / "model-packs"
LOCK_PATH = MODEL_PACKS_DIR / "artifacts.lock.json"
MANIFEST_PATH = WORKERS_DIR / "manifest.json"
FETCH_SCRIPT = MODEL_PACKS_DIR / "fetch_model_packs.py"
WORKER_SCRIPT = WORKERS_DIR / "worker.py"
BENCHMARK_SCRIPT = WORKERS_DIR / "benchmark_compare.py"

if str(WORKERS_DIR) not in sys.path:
    sys.path.insert(0, str(WORKERS_DIR))

import benchmark_compare  # noqa: E402
import worker  # noqa: E402

try:
    import numpy as np
    from PIL import Image
except Exception as exc:  # pragma: no cover
    np = None  # type: ignore[assignment]
    Image = None  # type: ignore[assignment]
    _IMPORT_ERROR = f"{type(exc).__name__}: {exc}"
else:
    _IMPORT_ERROR = None

HEX64 = re.compile(r"^[0-9a-f]{64}$")
ENV = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
REQUIRED_PACK_FIELDS = (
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


def run_cli(argv: list[str], timeout: int = 120) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-B", *argv],
        cwd=str(REPO_ROOT),
        env=ENV,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def tiny_png_bytes(width: int = 64, height: int = 64) -> tuple[bytes, int, int]:
    if Image is None:
        raise RuntimeError(f"Pillow unavailable: {_IMPORT_ERROR}")
    image = Image.new("RGB", (width, height), (240, 240, 240))
    buffer = io.BytesIO()
    image.save(buffer, format="PNG")
    return buffer.getvalue(), width, height


def parse_request_frame(capture_id: str, png_bytes: bytes, width: int, height: int) -> bytes:
    payload = {
        "protocol": worker.PROTOCOL_VERSION,
        "request_id": f"test-{capture_id}",
        "method": "parse",
        "params": {
            "capture_id": capture_id,
            "image": {
                "media_type": "image/png",
                "width": width,
                "height": height,
                "byte_length": len(png_bytes),
                "data_base64": base64.b64encode(png_bytes).decode("ascii"),
            },
        },
    }
    return json.dumps(payload).encode("utf-8")


class ModelPackLockTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.lock = json.loads(LOCK_PATH.read_text(encoding="utf-8"))
        cls.packs = {pack["pack_id"]: pack for pack in cls.lock["model_packs"]}

    def test_lock_schema_v2_preserves_donor_top_level_fields(self) -> None:
        lock = self.lock
        self.assertEqual(lock["schema_version"], 2)
        for key in ("onnx_runtime", "corresponding_source", "artifacts", "model_packs"):
            self.assertIn(key, lock)
        self.assertEqual(lock["onnx_runtime"]["version"], "1.26.0")
        self.assertEqual(lock["onnx_runtime"]["license"], "MIT")
        self.assertEqual(
            set(lock["onnx_runtime"]["targets"]),
            {"aarch64-apple-darwin", "x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"},
        )
        self.assertEqual(len(lock["corresponding_source"]), 6)
        self.assertEqual(len(lock["artifacts"]), 4)
        self.assertEqual(lock["artifacts"][0]["filename"], "omniparser-icon-detect-1280-opset17.onnx")
        self.assertEqual(
            lock["artifacts"][0]["sha256"],
            "d8a876bf7f9fb73d7da9432904ade7fa78e092e9a91674e5a2806b45562a9ab2",
        )
        for item in lock["corresponding_source"]:
            self.assertRegex(item["sha256"], HEX64)

    def test_four_independent_model_packs_with_complete_metadata(self) -> None:
        expected_ids = {
            "omniparser-v2-onnx-agpl",
            "omniparser-v3-torchscript-mit",
            "omniparser-icon-caption-mit",
            "ppocrv5-en-onnx-apache2",
        }
        self.assertEqual(set(self.packs), expected_ids)
        self.assertEqual(len(self.lock["model_packs"]), 4)
        for pack_id, pack in self.packs.items():
            with self.subTest(pack=pack_id):
                for field in REQUIRED_PACK_FIELDS:
                    self.assertIn(field, pack, f"{pack_id} missing {field}")
                self.assertEqual(pack["pack_id"], pack_id)
                self.assertIs(pack["independent_toggle"], True)
                self.assertTrue(pack["license"])
                self.assertTrue(pack["runtime_engine"])
                self.assertIsInstance(pack["runtime_requirements"], list)
                self.assertTrue(pack["runtime_requirements"])
                self.assertIsInstance(pack["worker_entrypoint"], str)
                self.assertIn("workers/", pack["worker_entrypoint"])
                self.assertIsInstance(pack["known_gaps"], list)
                self.assertTrue(pack["known_gaps"])
                self.assertTrue(pack["artifacts"])

    def test_every_artifact_sha256_is_64_hex_with_size_and_source(self) -> None:
        for artifact in self.lock["artifacts"]:
            self.assertRegex(artifact["sha256"], HEX64)
        for pack_id, pack in self.packs.items():
            for artifact in pack["artifacts"]:
                with self.subTest(pack=pack_id, artifact=artifact.get("filename")):
                    self.assertRegex(artifact["sha256"], HEX64)
                    self.assertIsInstance(artifact["size"], int)
                    self.assertGreater(artifact["size"], 0)
                    self.assertTrue(artifact.get("origin"))
                    self.assertTrue(artifact.get("revision"))
                    self.assertIn("license", artifact)
                    if artifact.get("url") is not None:
                        self.assertTrue(artifact["url"].startswith("https://"))
                    if artifact.get("kind") == "runtime-library":
                        target = self.lock["onnx_runtime"]["targets"][artifact["target"]]
                        self.assertEqual(artifact["sha256"], target["sha256"])
                        self.assertEqual(artifact["size"], target["size"])
                        self.assertEqual(artifact["url"], target["archive_url"])
                        self.assertEqual(artifact["archive_sha256"], target["archive_sha256"])
                        self.assertEqual(artifact["filename"], target["filename"])

    def test_pinned_v2_v3_caption_and_ocr_facts(self) -> None:
        v2 = self.packs["omniparser-v2-onnx-agpl"]
        self.assertEqual(v2["license"], "AGPL-3.0-only")
        self.assertEqual(v2["runtime_engine"], "onnxruntime_cpu")
        onnx_artifact = next(
            a for a in v2["artifacts"] if a["filename"] == "omniparser-icon-detect-1280-opset17.onnx"
        )
        self.assertIsNone(onnx_artifact["url"])
        self.assertEqual(
            onnx_artifact["sha256"],
            "d8a876bf7f9fb73d7da9432904ade7fa78e092e9a91674e5a2806b45562a9ab2",
        )
        self.assertEqual(onnx_artifact["size"], 80933219)
        self.assertEqual(
            onnx_artifact["source_sha256"],
            "dab3d4351ad00b035db829909a4db98354d5a90f6990e4ac00222a9a95d4bf57",
        )

        v3 = self.packs["omniparser-v3-torchscript-mit"]
        self.assertEqual(v3["license"], "MIT")
        self.assertEqual(v3["runtime_engine"], "pytorch_torchscript")
        model = next(a for a in v3["artifacts"] if a["filename"] == "icon_detect_v3-model.pt")
        self.assertEqual(
            model["sha256"],
            "11c6cbb77f22569fab22d86c76407a83ec81ab89dbfe28279854822d6e3fb00c",
        )
        self.assertEqual(model["size"], 281182680)
        self.assertEqual(
            model["url"],
            "https://huggingface.co/microsoft/OmniParser-v2.0/resolve/"
            "f55d0750e5b94db2125ef0b45b0fa4a85ddc59b4/icon_detect_v3/model.pt",
        )
        self.assertEqual(v3["inference_spec"]["imgsz"], 1280)
        self.assertEqual(v3["inference_spec"]["strides"], [8, 16, 32])
        self.assertEqual(v3["inference_spec"]["conf_threshold"], 0.05)
        self.assertEqual(v3["inference_spec"]["iou_threshold"], 0.45)
        self.assertEqual(v3["inference_spec"]["letterbox_anchor"], "top_left")
        self.assertEqual(v3["inference_spec"]["letterbox_fill"], [114, 114, 114])

        caption = self.packs["omniparser-icon-caption-mit"]
        self.assertEqual(caption["license"], "MIT")
        safetensors = next(
            a for a in caption["artifacts"] if a["filename"] == "icon_caption-model.safetensors"
        )
        self.assertEqual(
            safetensors["sha256"],
            "01b934b0fe2d07b181e2d07752f16ae27c9d0ea88ddffe13a9a003aa9680f233",
        )
        self.assertEqual(safetensors["size"], 1083916964)
        caption_filenames = {a["filename"] for a in caption["artifacts"]}
        self.assertEqual(
            caption_filenames,
            {
                "icon_caption-model.safetensors",
                "icon_caption-config.json",
                "icon_caption-generation_config.json",
                "icon_caption-LICENSE",
            },
        )

        ocr = self.packs["ppocrv5-en-onnx-apache2"]
        self.assertEqual(ocr["license"], "Apache-2.0")
        ocr_files = {a["filename"]: a for a in ocr["artifacts"]}
        self.assertEqual(
            ocr_files["ppocrv5-mobile-det.onnx"]["sha256"],
            "a431985659dc921974177a95adcfbb90fd9e51989a5e04d70d0b75f597b6e61d",
        )
        self.assertEqual(
            ocr_files["ppocrv5-mobile-rec-en.onnx"]["sha256"],
            "b5f833dfc5d0eb71da397b4efa06ebeee9b431b690a47d6af40d77d8eabc557f",
        )
        self.assertEqual(
            ocr_files["ppocrv5-mobile-rec-en-inference.yml"]["sha256"],
            "27e91d0582f40168aa218303c76e184bc78fa7a5d105aad0cfbad8458b441067",
        )
        gap_text = " ".join(ocr["known_gaps"])
        self.assertIn("Chinese OCR", gap_text)
        self.assertIn("character table", gap_text)

    def test_worker_manifest_matches_lock(self) -> None:
        manifest = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
        detector = manifest["detector"]
        v3 = self.packs["omniparser-v3-torchscript-mit"]
        model = next(a for a in v3["artifacts"] if a["filename"] == "icon_detect_v3-model.pt")
        self.assertEqual(detector["sha256"], model["sha256"])
        self.assertEqual(detector["size"], model["size"])
        self.assertEqual(detector["filename"], model["filename"])
        self.assertEqual(detector["imgsz"], 1280)
        self.assertEqual(detector["strides"], [8, 16, 32])
        self.assertEqual(detector["conf_threshold"], 0.05)
        self.assertEqual(detector["iou_threshold"], 0.45)
        self.assertEqual(detector["letterbox_anchor"], "top_left")
        self.assertEqual(detector["letterbox_fill"], [114, 114, 114])
        caption = self.packs["omniparser-icon-caption-mit"]
        lock_by_filename = {a["filename"]: a for a in caption["artifacts"]}
        manifest_filenames = set()
        for artifact in manifest["icon_caption"]["artifacts"]:
            manifest_filenames.add(artifact["filename"])
            lock_artifact = lock_by_filename[artifact["filename"]]
            self.assertEqual(artifact["sha256"], lock_artifact["sha256"])
            self.assertEqual(artifact["size"], lock_artifact["size"])
            self.assertEqual(artifact["url"], lock_artifact["url"])
        self.assertEqual(manifest_filenames, set(lock_by_filename))


class FetchModelPacksTests(unittest.TestCase):
    def test_list_succeeds_and_reports_four_packs(self) -> None:
        result = run_cli([str(FETCH_SCRIPT), "--list"])
        self.assertEqual(result.returncode, 0, result.stderr)
        for pack_id in (
            "omniparser-v2-onnx-agpl",
            "omniparser-v3-torchscript-mit",
            "omniparser-icon-caption-mit",
            "ppocrv5-en-onnx-apache2",
        ):
            self.assertIn(f"[{pack_id}]", result.stdout)
        self.assertIn("AGPL-3.0-only", result.stdout)
        self.assertIn("DISTRIBUTOR_INPUT", result.stdout)
        self.assertIn("Chinese OCR", result.stdout)
        self.assertIn("host target", result.stdout)

    def test_verify_only_fails_closed_when_weights_are_missing(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            result = run_cli(
                [
                    str(FETCH_SCRIPT),
                    "--verify-only",
                    "--pack",
                    "omniparser-v3-torchscript-mit",
                    "--dest",
                    temp_dir,
                ]
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.returncode, 3)
            self.assertIn("FAIL", result.stdout)
            self.assertIn("icon_detect_v3-model.pt", result.stdout)
            self.assertIn("missing", result.stdout)

    def test_verify_only_rejects_tampered_file_without_deleting(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            tampered = Path(temp_dir) / "icon_detect_v3-model.pt"
            tampered.write_bytes(b"tampered-model-bytes")
            result = run_cli(
                [
                    str(FETCH_SCRIPT),
                    "--verify-only",
                    "--pack",
                    "omniparser-v3-torchscript-mit",
                    "--dest",
                    temp_dir,
                ]
            )
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("size_mismatch", result.stdout)
            self.assertTrue(tampered.exists(), "verify-only must not mutate destination files")

    def test_fetch_deletes_corrupted_existing_file_and_exits_nonzero(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            tampered = Path(temp_dir) / "icon_detect_v3-model.pt"
            tampered.write_bytes(b"corrupted-existing-file")
            result = run_cli(
                [
                    str(FETCH_SCRIPT),
                    "--pack",
                    "omniparser-v3-torchscript-mit",
                    "--dest",
                    temp_dir,
                ]
            )
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("failed verification", result.stderr)
            self.assertFalse(tampered.exists(), "corrupted file must be removed immediately")

    def test_dry_run_plans_without_creating_destination(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            dest = Path(temp_dir) / "not-created-yet"
            result = run_cli(
                [
                    str(FETCH_SCRIPT),
                    "--pack",
                    "omniparser-v3-torchscript-mit",
                    "--dest",
                    str(dest),
                    "--dry-run",
                ]
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("would_download", result.stdout)
            self.assertFalse(dest.exists(), "dry-run must not write to disk")

            result_v2 = run_cli(
                [
                    str(FETCH_SCRIPT),
                    "--pack",
                    "omniparser-v2-onnx-agpl",
                    "--dest",
                    str(dest),
                    "--dry-run",
                ]
            )
            self.assertEqual(result_v2.returncode, 0, result_v2.stderr)
            self.assertIn("distributor_input_required", result_v2.stdout)

    def test_unknown_pack_is_usage_error(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            result = run_cli(
                [str(FETCH_SCRIPT), "--pack", "no-such-pack", "--dest", temp_dir, "--dry-run"]
            )
            self.assertEqual(result.returncode, 2)
            self.assertIn("unknown pack_id", result.stderr)


class WorkerCodecAndMathTests(unittest.TestCase):
    def setUp(self) -> None:
        if np is None or Image is None:
            self.fail(f"numpy/Pillow required for tests: {_IMPORT_ERROR}")

    def test_frame_codec_is_4_byte_big_endian_length_prefixed(self) -> None:
        payload = b'{"protocol":"cua-perception/1"}'
        frame = worker.encode_frame(payload)
        self.assertEqual(frame[:4], struct.pack(">I", len(payload)))
        self.assertEqual(len(frame), 4 + len(payload))
        self.assertEqual(frame[4:], payload)

        stream = io.BytesIO(frame + struct.pack(">I", 0) + frame)
        self.assertEqual(worker.read_frame(stream), payload)
        self.assertEqual(worker.read_frame(stream), b"")
        self.assertEqual(worker.read_frame(stream), payload)
        self.assertIsNone(worker.read_frame(stream))

        with self.assertRaises(worker.FrameError) as context:
            worker.encode_frame(b"x" * (worker.MAX_FRAME_BYTES + 1))
        self.assertEqual(context.exception.code, "invalid_frame")

    def test_frame_codec_rejects_truncated_or_oversized_frames(self) -> None:
        with self.assertRaises(worker.FrameError) as prefix_error:
            worker.read_frame(io.BytesIO(b"\x00\x00"))
        self.assertEqual(prefix_error.exception.code, "invalid_frame")
        self.assertIn("incomplete", prefix_error.exception.message)

        truncated = struct.pack(">I", 10) + b"abc"
        with self.assertRaises(worker.FrameError) as payload_error:
            worker.read_frame(io.BytesIO(truncated))
        self.assertIn("only 3 were received", payload_error.exception.message)

        oversized = struct.pack(">I", worker.MAX_FRAME_BYTES + 1)
        with self.assertRaises(worker.FrameError) as oversized_error:
            worker.read_frame(io.BytesIO(oversized))
        self.assertIn("maximum is", oversized_error.exception.message)

    def test_verify_file_sha256_accepts_valid_and_rejects_tampered(self) -> None:
        data = b"rustcua-sha256-fixture"
        expected = hashlib.sha256(data).hexdigest()
        with tempfile.TemporaryDirectory() as temp_dir:
            path = Path(temp_dir) / "weights.bin"
            path.write_bytes(data)
            ok = worker.verify_file_sha256(path, expected)
            self.assertTrue(ok["ok"])
            self.assertEqual(ok["actual_sha256"], expected)
            self.assertEqual(ok["size"], len(data))
            self.assertIsNone(ok["error"])

            path.write_bytes(data + b"!")
            tampered = worker.verify_file_sha256(path, expected)
            self.assertFalse(tampered["ok"])
            self.assertEqual(tampered["error"], "sha256_mismatch")
            self.assertNotEqual(tampered["actual_sha256"], expected)

            missing = worker.verify_file_sha256(Path(temp_dir) / "absent.bin", expected)
            self.assertFalse(missing["ok"])
            self.assertEqual(missing["error"], "missing")

            invalid = worker.verify_file_sha256(path, "zz")
            self.assertEqual(invalid["error"], "invalid_expected_sha256")

    def test_letterbox_top_left_anchor_and_fill_on_4k(self) -> None:
        wide = Image.new("RGB", (3840, 2160), (12, 34, 56))
        # Distinct horizontal bands survive 3x bilinear downsampling as solid rows.
        for y in range(0, 36):
            for x in range(3840):
                wide.putpixel((x, y), (200, 10, 20))
        for y in range(2124, 2160):
            for x in range(3840):
                wide.putpixel((x, y), (20, 10, 200))
        box = worker.letterbox_image(wide, imgsz=1280)
        self.assertEqual(box["anchor"], "top_left")
        self.assertEqual((box["resized_width"], box["resized_height"]), (1280, 720))
        self.assertEqual((box["pad_right"], box["pad_bottom"]), (0, 560))
        self.assertAlmostEqual(box["scale"], 1280.0 / 3840.0, places=12)
        canvas = box["canvas"]
        self.assertEqual(canvas.size, (1280, 1280))
        # The resized strip sits at the top-left corner (0,0), not centered vertically.
        expected_strip = wide.resize((1280, 720), Image.BILINEAR)
        self.assertEqual(
            canvas.crop((0, 0, 1280, 720)).tobytes(), expected_strip.tobytes()
        )
        self.assertEqual(canvas.getpixel((0, 0)), (200, 10, 20))
        self.assertEqual(canvas.getpixel((1279, 719)), (20, 10, 200))
        # Rows 720..1279 are (114,114,114) fill.
        self.assertEqual(canvas.getpixel((0, 720)), (114, 114, 114))
        self.assertEqual(canvas.getpixel((640, 1000)), (114, 114, 114))
        self.assertEqual(canvas.getpixel((1279, 1279)), (114, 114, 114))

    def test_letterbox_portrait_pads_right_top_left_anchor(self) -> None:
        tall = Image.new("RGB", (1080, 1920), (90, 100, 110))
        for y in range(1920):
            for x in range(0, 30):
                tall.putpixel((x, y), (12, 34, 56))
        box = worker.letterbox_image(tall, imgsz=1280)
        self.assertEqual((box["resized_width"], box["resized_height"]), (720, 1280))
        self.assertEqual((box["pad_right"], box["pad_bottom"]), (560, 0))
        canvas = box["canvas"]
        expected_strip = tall.resize((720, 1280), Image.BILINEAR)
        self.assertEqual(
            canvas.crop((0, 0, 720, 1280)).tobytes(), expected_strip.tobytes()
        )
        self.assertEqual(canvas.getpixel((0, 0)), (12, 34, 56))
        self.assertEqual(canvas.getpixel((719, 640)), (90, 100, 110))
        self.assertEqual(canvas.getpixel((720, 0)), (114, 114, 114))
        self.assertEqual(canvas.getpixel((1279, 1279)), (114, 114, 114))

    def test_unmap_boxes_to_original_on_4k_has_sub_pixel_precision(self) -> None:
        scale = worker.letterbox_geometry(3840, 2160, 1280)["scale"]
        canvas_boxes = np.array(
            [
                [100.0, 200.0, 300.0, 400.0],
                [1000.0, 500.0, 1100.0, 600.0],
                [1200.0, 700.0, 1300.0, 800.0],
                [-5.0, -7.0, 3.0, 3.0],
            ],
            dtype=np.float32,
        )
        original = worker.unmap_boxes_to_original(canvas_boxes, scale, 3840, 2160)
        expected = np.array(
            [
                [300.0, 600.0, 900.0, 1200.0],
                [3000.0, 1500.0, 3300.0, 1800.0],
                [3600.0, 2100.0, 3840.0, 2160.0],
                [0.0, 0.0, 9.0, 9.0],
            ],
            dtype=np.float32,
        )
        self.assertTrue(np.allclose(original, expected, atol=1e-2), original)
        self.assertLessEqual(float(np.max(np.abs(original[0] - expected[0]))), 1e-2)

        empty = worker.unmap_boxes_to_original(np.zeros((0, 4), dtype=np.float32), scale, 3840, 2160)
        self.assertEqual(empty.shape, (0, 4))
        with self.assertRaises(ValueError):
            worker.unmap_boxes_to_original(canvas_boxes, 0.0, 3840, 2160)

    def test_decode_stride_heads_sigmoid_ltrb_and_nms(self) -> None:
        imgsz, strides = 32, (8, 16, 32)
        heads = []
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
        decoded = worker.decode_stride_heads(
            heads, strides=strides, imgsz=imgsz, conf_threshold=0.05, iou_threshold=0.45
        )
        expected_boxes = np.array([[12.0, 4.0, 28.0, 20.0], [2.0, 2.0, 6.0, 6.0]], dtype=np.float32)
        expected_scores = np.array(
            [1.0 / (1.0 + np.exp(-4.0)), 1.0 / (1.0 + np.exp(-2.5))], dtype=np.float32
        )
        self.assertEqual(decoded["candidates_before_nms"], 3)
        self.assertEqual(decoded["kept"], 2)
        self.assertTrue(np.allclose(decoded["boxes"], expected_boxes, atol=1e-4), decoded["boxes"])
        self.assertTrue(np.allclose(decoded["scores"], expected_scores, atol=1e-5))

        # The nms_fn hook receives boxes/scores and decides kept indices.
        calls = []

        def fake_nms(boxes: "np.ndarray", scores: "np.ndarray", iou_threshold: float) -> "np.ndarray":
            calls.append((boxes.shape, scores.shape, iou_threshold))
            return np.array([int(np.argmax(scores))], dtype=np.int64)

        hooked = worker.decode_stride_heads(
            heads, strides=strides, imgsz=imgsz, nms_fn=fake_nms
        )
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0], ((3, 4), (3,), 0.45))
        self.assertEqual(hooked["kept"], 1)
        self.assertTrue(np.allclose(hooked["boxes"], expected_boxes[:1], atol=1e-4))

        with self.assertRaises(ValueError):
            worker.decode_stride_heads(heads[:2], strides=strides, imgsz=imgsz)
        with self.assertRaises(ValueError):
            worker.decode_stride_heads(heads, strides=strides, imgsz=imgsz + 1)

    def test_roundtrip_original_box_survives_letterbox_and_unmap(self) -> None:
        original_boxes = np.array(
            [[2448.0, 330.0, 2500.0, 382.0], [96.0, 1200.0, 160.0, 1265.0]], dtype=np.float32
        )
        geometry = worker.letterbox_geometry(3840, 2160, 1280)
        scale = geometry["scale"]
        canvas_boxes = (original_boxes * np.float32(scale)).astype(np.float32)
        restored = worker.unmap_boxes_to_original(canvas_boxes, scale, 3840, 2160)
        self.assertTrue(np.allclose(restored, original_boxes, atol=1e-2), restored)


class WorkerProtocolTests(unittest.TestCase):
    def _health_payload(self, request_id: str = "test-health") -> bytes:
        return json.dumps(
            {
                "protocol": worker.PROTOCOL_VERSION,
                "request_id": request_id,
                "method": "health",
                "params": {},
            }
        ).encode("utf-8")

    def test_health_honestly_reports_not_ready_without_weights(self) -> None:
        with tempfile.TemporaryDirectory() as weights_dir:
            instance = worker.Worker(manifest_path=MANIFEST_PATH, weights_dir=weights_dir)
            response = instance.handle_payload(self._health_payload())
            self.assertEqual(response["protocol"], "cua-perception/1")
            self.assertEqual(response["status"], "ok")
            self.assertEqual(response["request_id"], "test-health")
            result = response["result"]
            self.assertIs(result["ready"], False)
            self.assertEqual(result["protocol"], "cua-perception/1")
            self.assertEqual(result["runtime"], "pytorch_torchscript")
            self.assertEqual(result["weights"]["status"], "missing")
            self.assertIs(result["weights"]["exists"], False)
            self.assertEqual(result["license_metadata"]["detector"], "MIT")
            joined = " ".join(result["missing_requirements"])
            self.assertIn("detector weights missing", joined)
            self.assertIn(result["weights"]["expected_sha256"], joined)
            self.assertTrue(result["remediation_commands"])
            self.assertIn("fetch_model_packs.py --pack omniparser-v3-torchscript-mit", result["remediation_commands"][0])

    def test_health_enable_caption_reports_caption_gap(self) -> None:
        with tempfile.TemporaryDirectory() as weights_dir:
            instance = worker.Worker(
                manifest_path=MANIFEST_PATH, weights_dir=weights_dir, enable_caption=True
            )
            result = instance.health()
            self.assertIs(result["ready"], False)
            self.assertTrue(result["caption"]["enabled"])
            self.assertFalse(result["caption"]["ready"])
            caption_missing = " ".join(result["caption"]["missing_requirements"])
            self.assertIn("icon_caption-model.safetensors", caption_missing)
            self.assertNotIn("icon_caption", result["capabilities"])

    def test_tampered_weights_are_rejected_by_self_test_and_parse(self) -> None:
        with tempfile.TemporaryDirectory() as weights_dir:
            tampered = Path(weights_dir) / "icon_detect_v3-model.pt"
            tampered.write_bytes(b"this-is-not-the-real-model")
            instance = worker.Worker(manifest_path=MANIFEST_PATH, weights_dir=weights_dir)
            health = instance.health()
            self.assertIs(health["ready"], False)
            self.assertIn(health["weights"]["status"], ("size_mismatch", "sha256_mismatch"))
            self.assertTrue(
                any("mismatch" in requirement for requirement in health["missing_requirements"])
            )

            self_test = instance.handle_payload(
                json.dumps(
                    {
                        "protocol": worker.PROTOCOL_VERSION,
                        "request_id": "tamper-selftest",
                        "method": "self_test",
                        "params": {},
                    }
                ).encode("utf-8")
            )
            self.assertEqual(self_test["status"], "error")
            self.assertEqual(self_test["error"]["code"], "artifact_hash_mismatch")
            self.assertIn("weights", self_test["error"]["details"])
            self.assertIn("detector_sha256_failed", self_test["error"]["details"]["checks"])

            png_bytes, width, height = tiny_png_bytes()
            parse_response = instance.handle_payload(parse_request_frame("tamper-parse", png_bytes, width, height))
            self.assertEqual(parse_response["status"], "error")
            self.assertEqual(parse_response["error"]["code"], "artifact_hash_mismatch")
            self.assertEqual(parse_response["request_id"], "test-tamper-parse")
            self.assertEqual(tampered.read_bytes(), b"this-is-not-the-real-model")

    def test_self_test_runs_math_checks_then_reports_artifact_missing(self) -> None:
        with tempfile.TemporaryDirectory() as weights_dir:
            instance = worker.Worker(manifest_path=MANIFEST_PATH, weights_dir=weights_dir)
            response = instance.handle_payload(
                json.dumps(
                    {
                        "protocol": worker.PROTOCOL_VERSION,
                        "request_id": "missing-selftest",
                        "method": "self_test",
                        "params": {},
                    }
                ).encode("utf-8")
            )
            self.assertEqual(response["status"], "error")
            self.assertEqual(response["error"]["code"], "artifact_missing")
            checks = response["error"]["details"]["checks"]
            self.assertIn("letterbox_top_left_4k", checks)
            self.assertIn("decode_stride_heads_sigmoid_ltrb_nms", checks)
            self.assertIn("unmap_boxes_4k_clamped", checks)
            self.assertIn("frame_codec_roundtrip", checks)

    def test_parse_without_weights_returns_artifact_missing_never_fake_result(self) -> None:
        with tempfile.TemporaryDirectory() as weights_dir:
            instance = worker.Worker(manifest_path=MANIFEST_PATH, weights_dir=weights_dir)
            png_bytes, width, height = tiny_png_bytes()
            response = instance.handle_payload(parse_request_frame("no-weights", png_bytes, width, height))
            self.assertEqual(response["status"], "error")
            self.assertEqual(response["error"]["code"], "artifact_missing")
            self.assertNotIn("result", response)
            self.assertIn("missing_requirements", response["error"]["details"])

    def test_protocol_errors_are_structured(self) -> None:
        with tempfile.TemporaryDirectory() as weights_dir:
            instance = worker.Worker(manifest_path=MANIFEST_PATH, weights_dir=weights_dir)
            invalid_json = instance.handle_payload(b"{not json")
            self.assertEqual(invalid_json["status"], "error")
            self.assertEqual(invalid_json["error"]["code"], "invalid_json")

            wrong_protocol = instance.handle_payload(
                json.dumps(
                    {
                        "protocol": "cua-perception/2",
                        "request_id": "wrong-proto",
                        "method": "health",
                        "params": {},
                    }
                ).encode("utf-8")
            )
            self.assertEqual(wrong_protocol["error"]["code"], "incompatible_protocol")
            self.assertEqual(wrong_protocol["request_id"], "wrong-proto")

            unknown_method = instance.handle_payload(
                json.dumps(
                    {
                        "protocol": worker.PROTOCOL_VERSION,
                        "request_id": "unknown-method",
                        "method": "teleport",
                        "params": {},
                    }
                ).encode("utf-8")
            )
            self.assertEqual(unknown_method["error"]["code"], "invalid_request")

            unknown_field = instance.handle_payload(
                json.dumps(
                    {
                        "protocol": worker.PROTOCOL_VERSION,
                        "request_id": "extra-field",
                        "method": "health",
                        "params": {},
                        "surprise": True,
                    }
                ).encode("utf-8")
            )
            self.assertEqual(unknown_field["error"]["code"], "invalid_request")

            non_empty_health = instance.handle_payload(
                json.dumps(
                    {
                        "protocol": worker.PROTOCOL_VERSION,
                        "request_id": "nonempty",
                        "method": "health",
                        "params": {"x": 1},
                    }
                ).encode("utf-8")
            )
            self.assertEqual(non_empty_health["error"]["code"], "invalid_request")

            bad_image = instance.handle_payload(
                json.dumps(
                    {
                        "protocol": worker.PROTOCOL_VERSION,
                        "request_id": "bad-image",
                        "method": "parse",
                        "params": {
                            "capture_id": "bad-image",
                            "image": {
                                "media_type": "image/png",
                                "width": 64,
                                "height": 64,
                                "byte_length": 10,
                                "data_base64": "AAAA",
                            },
                        },
                    }
                ).encode("utf-8")
            )
            self.assertEqual(bad_image["error"]["code"], "invalid_image")
            self.assertEqual(bad_image["request_id"], "bad-image")

    def test_stdio_subprocess_and_health_check_cli(self) -> None:
        with tempfile.TemporaryDirectory() as weights_dir:
            health_result = run_cli(
                [
                    str(WORKER_SCRIPT),
                    "--manifest",
                    str(MANIFEST_PATH),
                    "--weights-dir",
                    weights_dir,
                    "--health-check",
                ]
            )
            self.assertEqual(health_result.returncode, 1, health_result.stderr)
            payload = json.loads(health_result.stdout)
            self.assertEqual(payload["status"], "ok")
            self.assertEqual(payload["result"]["protocol"], "cua-perception/1")
            self.assertIs(payload["result"]["ready"], False)

            proc = subprocess.Popen(
                [
                    sys.executable,
                    "-B",
                    str(WORKER_SCRIPT),
                    "--manifest",
                    str(MANIFEST_PATH),
                    "--weights-dir",
                    weights_dir,
                ],
                cwd=str(REPO_ROOT),
                env=ENV,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            assert proc.stdin is not None and proc.stdout is not None
            try:
                proc.stdin.write(worker.encode_frame(self._health_payload("stdio-health")))
                proc.stdin.flush()
                raw_health = worker.read_frame(proc.stdout)
                self.assertIsNotNone(raw_health)
                health = json.loads(raw_health.decode("utf-8"))
                self.assertEqual(health["request_id"], "stdio-health")
                self.assertIs(health["result"]["ready"], False)

                proc.stdin.write(
                    worker.encode_frame(
                        json.dumps(
                            {
                                "protocol": worker.PROTOCOL_VERSION,
                                "request_id": "stdio-self-test",
                                "method": "self_test",
                                "params": {},
                            }
                        ).encode("utf-8")
                    )
                )
                proc.stdin.flush()
                raw_self_test = worker.read_frame(proc.stdout)
                self.assertIsNotNone(raw_self_test)
                self_test = json.loads(raw_self_test.decode("utf-8"))
                self.assertEqual(self_test["status"], "error")
                self.assertEqual(self_test["error"]["code"], "artifact_missing")

                # An oversized length prefix must yield an error frame and terminate cleanly.
                proc.stdin.write(struct.pack(">I", worker.MAX_FRAME_BYTES + 1))
                proc.stdin.flush()
                raw_frame_error = worker.read_frame(proc.stdout)
                self.assertIsNotNone(raw_frame_error)
                frame_error = json.loads(raw_frame_error.decode("utf-8"))
                self.assertEqual(frame_error["error"]["code"], "invalid_frame")
                self.assertIn("maximum is", frame_error["error"]["message"])
                try:
                    proc.stdin.close()
                except OSError:
                    pass
                return_code = proc.wait(timeout=20)
                self.assertEqual(return_code, 0)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5)
                for stream in (proc.stdin, proc.stdout, proc.stderr):
                    if stream is not None:
                        stream.close()


class BenchmarkCompareTests(unittest.TestCase):
    def test_benchmark_reports_honest_gaps_and_measured_zoom_baseline(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            weights_dir = Path(temp_dir) / "weights"
            output_path = Path(temp_dir) / "report.json"
            result = run_cli(
                [
                    str(BENCHMARK_SCRIPT),
                    "--v3-weights-dir",
                    str(weights_dir),
                    "--enable-caption",
                    "--inverse-iterations",
                    "500",
                    "--output",
                    str(output_path),
                ],
                timeout=180,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertTrue(output_path.is_file())
            report = json.loads(output_path.read_text(encoding="utf-8"))
            routes = {route["route_id"]: route for route in report["routes"]}

            self.assertIn("native_hd_zoom_baseline", routes)
            self.assertIn("icon_detect_v2_onnx_agpl", routes)
            self.assertIn("icon_detect_v3_torchscript_mit", routes)
            self.assertIn("icon_detect_v3_torchscript_mit_with_caption", routes)
            self.assertEqual(report["corpus"]["kind"], "synthetic_smoke")
            self.assertEqual(report["corpus"]["canvas_sizes"], [[3840, 2160], [3840, 2160]])
            self.assertGreaterEqual(report["corpus"]["target_count"], 8)
            self.assertEqual(
                report["gaps"],
                [
                    "icon_detect_v2_onnx_agpl",
                    "icon_detect_v3_torchscript_mit",
                    "icon_detect_v3_torchscript_mit_with_caption",
                ],
            )
            self.assertIs(report["all_routes_measured"], False)

            zoom = routes["native_hd_zoom_baseline"]
            self.assertEqual(zoom["status"], "Measured")
            self.assertIs(zoom["passed"], True)
            metrics = zoom["metrics"]
            self.assertGreater(metrics["probes"], 0)
            self.assertEqual(metrics["hit_rate"], 1.0)
            self.assertEqual(metrics["misclick_rate"], 0.0)
            self.assertEqual(metrics["coordinate_error_px_max"], 0.0)
            self.assertEqual(metrics["zero_px_error_probes"], metrics["probes"])
            self.assertEqual(metrics["native_pixel_color_match_rate"], 1.0)
            self.assertIsNotNone(metrics["latency_ms"]["inverse_map_mean"])
            self.assertGreaterEqual(metrics["latency_ms"]["inverse_map_mean"], 0.0)
            self.assertIsNotNone(metrics["peak_memory_mb"])
            self.assertGreater(metrics["peak_memory_mb"], 0.0)

            v2 = routes["icon_detect_v2_onnx_agpl"]
            self.assertEqual(v2["status"], "Gap")
            self.assertIsNone(v2["metrics"])
            self.assertTrue(v2["gap_reasons"])
            self.assertIn("fetch_model_packs.py --pack omniparser-v2-onnx-agpl", v2["fetch_command"])
            self.assertIn("--cua-perception-bin", v2["measure_command"])

            v3 = routes["icon_detect_v3_torchscript_mit"]
            self.assertEqual(v3["status"], "Gap")
            self.assertIsNone(v3["metrics"])
            v3_reason = " ".join(v3["gap_reasons"])
            self.assertIn("detector weights missing", v3_reason)
            self.assertIn("icon_detect_v3-model.pt", v3_reason)
            self.assertIn("fetch_model_packs.py --pack omniparser-v3-torchscript-mit", v3["fetch_command"])
            self.assertIn("--v3-weights-dir", v3["measure_command"])

            caption = routes["icon_detect_v3_torchscript_mit_with_caption"]
            self.assertEqual(caption["status"], "Gap")
            self.assertIsNone(caption["metrics"])
            self.assertIn("omniparser-icon-caption-mit", caption["fetch_command"])

            self.assertIn("[Measured] native_hd_zoom_baseline", result.stdout)
            self.assertIn("[Gap]", result.stdout)

    def test_synthetic_corpus_writer_and_inverse_zoom_mapping(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            corpus_dir = Path(temp_dir) / "corpus"
            result = run_cli([str(BENCHMARK_SCRIPT), "--write-synthetic-corpus", str(corpus_dir)])
            self.assertEqual(result.returncode, 0, result.stderr)
            manifest = json.loads((corpus_dir / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(len(manifest["samples"]), 2)
            for sample in manifest["samples"]:
                self.assertTrue((corpus_dir / sample["image"]).is_file())
                self.assertEqual(sample["canvas"], {"width": 3840, "height": 2160})
                for probe in sample["zoom_probes"]:
                    view = probe["view"]
                    delivery = probe["delivery"]
                    mapped = benchmark_compare.inverse_zoom_point(
                        probe["point_in_view"], view, delivery
                    )
                    self.assertEqual(
                        mapped,
                        (
                            probe["expected_original_pixel"]["x"],
                            probe["expected_original_pixel"]["y"],
                        ),
                    )

        view = {"x": 100, "y": 50, "width": 200, "height": 100}
        native = {"width": 200, "height": 100}
        self.assertEqual(benchmark_compare.inverse_zoom_point({"x": 0, "y": 0}, view, native), (100, 50))
        self.assertEqual(benchmark_compare.inverse_zoom_point({"x": 199, "y": 99}, view, native), (299, 149))
        upscaled = {"width": 400, "height": 200}
        self.assertEqual(benchmark_compare.inverse_zoom_point({"x": 0, "y": 0}, view, upscaled), (100, 50))
        self.assertEqual(benchmark_compare.inverse_zoom_point({"x": 2, "y": 2}, view, upscaled), (101, 51))
        with self.assertRaises(ValueError):
            benchmark_compare.inverse_zoom_point({"x": 400, "y": 0}, view, upscaled)

    def test_score_regions_hit_and_misclick_math(self) -> None:
        samples = [
            {
                "id": "s1",
                "targets": [
                    {"id": "t1", "bounds": {"x": 100, "y": 100, "width": 24, "height": 24}},
                    {"id": "t2", "bounds": {"x": 500, "y": 500, "width": 20, "height": 20}},
                ],
            }
        ]
        regions = {
            "s1": [
                {"kind": "icon", "bounds": {"x": 100, "y": 100, "width": 24, "height": 24}},
                {"kind": "icon", "bounds": {"x": 900, "y": 900, "width": 16, "height": 16}},
                {"kind": "text", "bounds": {"x": 500, "y": 500, "width": 20, "height": 20}},
            ]
        }
        score = benchmark_compare.score_regions(samples, regions)
        self.assertEqual(score["targets"], 2)
        self.assertEqual(score["hits"], 1)
        self.assertEqual(score["hit_rate"], 0.5)
        self.assertEqual(score["predicted_icons"], 2)
        self.assertEqual(score["false_positives"], 1)
        self.assertEqual(score["misclick_rate"], 0.5)


if __name__ == "__main__":
    unittest.main()
