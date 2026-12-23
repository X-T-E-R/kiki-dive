# workers/omniparser-v3

可插拔 OmniParser `icon_detect_v3` Worker（YOLOv9-E 自包含 TorchScript，MIT）与可选 `icon_caption`（Florence-2 base，MIT）。与 `workers/cua-perception` 共用 `cua-perception/1` 协议：4 字节大端长度前缀 + JSON 负载的 stdio 帧。运行时不下载任何东西，也不会伪造推理结果；权重缺失或哈希不符时返回结构化错误。

## 目录文件

| 文件 | 作用 |
|---|---|
| `manifest.json` | 机器可读推理规格：`imgsz=1280`、`strides=[8,16,32]`、`conf_threshold=0.05`、`iou_threshold=0.45`、`letterbox_anchor="top_left"`、`letterbox_fill=[114,114,114]`，以及 `icon_detect_v3` 与 `icon_caption` 的期望 SHA-256、URL 与许可元数据 |
| `worker.py` | `cua-perception/1` Worker（`health` / `self_test` / `parse`）与纯函数 `letterbox_image`、`decode_stride_heads`、`unmap_boxes_to_original`、`verify_file_sha256` |
| `benchmark_compare.py` | 三路对照基准：原生高清 `zoom` 基线、v2 `icon_detect`（ONNX/AGPL）、v3 `icon_detect_v3`（TorchScript/MIT），支持 `--enable-caption` 对照 |
| `test_worker.py` | `unittest` 套件：锁文件元数据、取件器失败关闭、帧编解码、SHA-256 拦截、4K letterbox 与逆坐标映射、基准诚实输出 `Gap` |

## 运行时与权重

推理需要 `torch`（`torch.jit.load(..., map_location="cpu").eval()`）与 `torchvision.ops.nms`，另需 `numpy` 与 `Pillow`；不需要 `onnxruntime`，也不需要 `ultralytics`——TorchScript 不能交给 `ort` 直接加载。`--enable-caption` 额外需要 `transformers`（Florence-2 自定义代码 `trust_remote_code=True`）与 `safetensors`。

```bash
# 拉取 v3 检测包（281,182,680 字节）与 MIT 许可文本
python model-packs/fetch_model_packs.py --pack omniparser-v3-torchscript-mit --dest model-packs/downloads

# 可选：拉取图标描述包（约 1.08 GB）
python model-packs/fetch_model_packs.py --pack omniparser-icon-caption-mit --dest model-packs/downloads

# 运行依赖（本机当前已有 torch 2.15.0+cpu，缺 torchvision 与 transformers）
python -m pip install torch torchvision numpy Pillow
python -m pip install transformers safetensors   # 仅 --enable-caption 需要
```

## 一键健康检查与自检

```bash
# 权重存在、SHA-256 通过且 torch/torchvision 可导入时 ready=true 且退出码 0；
# 否则如实输出 ready=false、missing_requirements 与 remediation_commands，退出码 1
python workers/omniparser-v3/worker.py \
  --manifest workers/omniparser-v3/manifest.json \
  --weights-dir model-packs/downloads --health-check

# 自检：纯 numpy/PIL 跑 letterbox（4K 与竖屏）、sigmoid+ltrb 解码+NMS、4K 逆坐标映射、帧编解码；
# 随后核验权重 SHA-256。无权重时返回 status="error", code="artifact_missing" 且退出码 1
python workers/omniparser-v3/worker.py \
  --manifest workers/omniparser-v3/manifest.json \
  --weights-dir model-packs/downloads --self-test
```

`--weights-dir` 省略时依次取环境变量 `RUSTCUA_OMNIPARSER_V3_WEIGHTS_DIR`、仓库内 `model-packs/downloads`。

## 协议要点

请求与响应均为 4 字节大端长度 + UTF-8 JSON，单帧上限 16 MiB。

请求：`{"protocol":"cua-perception/1","request_id":"...","method":"health|self_test|parse","params":{...}}`

- `health`：`params` 必须为 `{}`。`result` 含 `ready`、`protocol`、`runtime:"pytorch_torchscript"`、`identity`、`weights`（路径、期望/实际 SHA-256、状态）、`runtime_modules`、`caption`、`license_metadata`、`inference_spec`、`missing_requirements`、`remediation_commands`、`known_gaps`。
- `self_test`：`params` 必须为 `{}`。先跑确定性数学检查，再核验权重哈希；权重缺失返回 `artifact_missing`，哈希或长度不符返回 `artifact_hash_mismatch`；全部就绪时额外尝试 `torch.jit.load`。
- `parse`：`params` 为 `{"capture_id":"...","image":{"media_type":"image/png|image/jpeg","width":W,"height":H,"byte_length":N,"data_base64":"..."}}`。只有权重哈希通过且 `torch`/`torchvision` 就绪时才执行 TorchScript 推理；返回与 `cua-perception/1` 一致的 `regions`（`kind:"icon"`、整数 `bounds`、`confidence`、`class_id`、`label`）及 `detector` 元数据。错误码：`artifact_missing`、`artifact_hash_mismatch`、`runtime_unavailable`、`inference_failed`、`invalid_image`、`invalid_request`、`invalid_json`、`incompatible_protocol`、`internal_error`。

推理严格遵循微软模型卡公式：左上对齐 letterbox（填充 `(114,114,114)`，双线性缩放，`scale = min(1280/W, 1280/H)`）；每个 stride 的 `cls_logits` 做 sigmoid，`box_ltrb` 以网格单元中心为基准解码为 `[(cx-left)*s, (cy-top)*s, (cx+right)*s, (cy+bottom)*s]`；`score > 0.05` 过滤后经 `torchvision.ops.nms(..., 0.45)`；最后 `boxes / scale` 回映原图并夹取到 `[0,W]×[0,H]`。`--enable-caption` 时在检测框裁剪图上调用 Florence-2 `<CAPTION>`；若描述权重或运行时未就绪，`parse` 仍返回检测结果并附 `caption_status.status = "Gap"` 写明缺口，不伪造描述。

纯函数（无需 GPU 或权重即可测试）：

- `letterbox_image(image, imgsz=1280)` → 含 `canvas`、`scale`、`resized_width/height`、`pad_right/bottom` 的字典
- `decode_stride_heads(outputs, strides=(8,16,32), imgsz=1280, conf_threshold=0.05, iou_threshold=0.45, nms_fn=None)` → `{"boxes","scores","candidates_before_nms","kept"}`
- `unmap_boxes_to_original(boxes, scale, orig_w, orig_h)` → 原图像素坐标 `xyxy`
- `verify_file_sha256(path, expected_sha256)` → `{"ok","actual_sha256","size","error",...}`

## 对照基准

```bash
# 未提供 --corpus-dir 时生成确定性 4K 合成冒烟语料（2 张 3840x2160 画布，16 个小图标，6 个 zoom 探针）
python workers/omniparser-v3/benchmark_compare.py \
  --v3-weights-dir model-packs/downloads \
  --output .tmp/benchmark_compare.json

# 需要图标描述对照时追加 --enable-caption；任一 Gap 也希望非零退出时追加 --require-all（退出码 3）
```

提供自有语料时用 `--write-synthetic-corpus <dir>` 查看目录格式：`manifest.json` 列出每张样本的 `image`、`canvas`、`targets`（真实图标框）与 `zoom_probes`（`view`、`delivery`、`point_in_view`、`expected_original_pixel`）。三条路线：

1. `native_hd_zoom_baseline`：无外部模型；原生裁片 + `L + floor((2i+1)W/(2w))` 逆坐标映射，实测命中率、误点率、坐标误差（像素）、裁片与逆映射延迟、峰值内存，并对 1:1 裁片做交付像素与回映原像素颜色一致性回读。
2. `icon_detect_v2_onnx_agpl`：需同时提供 `--cua-perception-bin`、`--v2-manifest`、`--ort-lib`；缺一即 `status:"Gap"`。
3. `icon_detect_v3_torchscript_mit`：通过 stdio 帧启动 `worker.py`，用 `health` 判断是否 `ready`；权重或 `torch`/`torchvision` 缺失时 `status:"Gap"`，`metrics` 为 `null`。

指标定义：命中率 = 被命中真值目标数 / 真值目标总数（预测图标框中心落入目标框内或 IoU ≥ 0.5）；误点率 = 未匹配任何真值目标的预测图标数 / 预测图标总数；延迟为单样本请求墙钟时间（毫秒）；峰值内存由操作系统回读（Worker 路线取子进程峰值工作集，zoom 基线取基准进程峰值）。

凡 `status:"Gap"` 均给出 `gap_reasons`、`fetch_command` 与 `measure_command`，绝不用 fixture 伪造推理分数。完整命令示例：

```bash
python model-packs/fetch_model_packs.py --pack omniparser-v3-torchscript-mit --dest model-packs/downloads
python -m pip install torchvision
python workers/omniparser-v3/benchmark_compare.py \
  --v3-weights-dir model-packs/downloads --output .tmp/benchmark_compare.json
```

## 已知缺口与未实测项

- 本工作树未内置模型权重；当前机器缺 `torchvision` 与 `transformers`，因此 `icon_detect_v3` 与 `icon_caption` 的真实权重推理尚未在本机实跑，基准与自检如实报 `Gap` / `artifact_missing`。
- `icon_caption` 仅钉住 `model.safetensors`、`config.json`、`generation_config.json`、`LICENSE`；Florence-2 处理器/分词器文件不在该目录，`trust_remote_code` 加载若缺处理器资产会在 `caption_status` 中如实报 `Gap`。
- 中文 OCR 未锁定：本仓只钉住英文 `en_PP-OCRv5_mobile_rec_onnx` 与英文字典，中文 rec 权重与字表需另行锁验（见 `model-packs/README.md`）。
