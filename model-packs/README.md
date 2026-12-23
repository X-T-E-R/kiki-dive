# Kiki Dive Model Packs

独立可选模型包清单（`artifacts.lock.json`，`schema_version: 2`）。四个包各自标注许可、运行时、入口与缺口，可单独拉取、单独启用或停用；原生高清 `zoom` 基线不依赖任何模型包。许可仅作客观标注，不作为删除或否决任何一代模型的理由。

## 分列清单

| `pack_id` | 角色 | 权重许可 | 运行时 | 入口 | 默认 |
|---|---|---|---|---|---|
| `omniparser-v2-onnx-agpl` | OmniParser v2 `icon_detect` 图标检测（YOLOv8 → ONNX opset17, 1280×1280） | AGPL-3.0-only | ONNX Runtime 1.26.0 CPU，经 `workers/cua-perception` | `workers/cua-perception/<cua-perception> --manifest <model-manifest.json> --onnx-runtime-library <lib> ...` | 关 |
| `omniparser-v3-torchscript-mit` | OmniParser `icon_detect_v3` 图标检测（YOLOv9-E TorchScript） | MIT | PyTorch `torch.jit.load` + `torchvision.ops.nms`，经 `workers/omniparser-v3/worker.py` | `python workers/omniparser-v3/worker.py --manifest workers/omniparser-v3/manifest.json --weights-dir model-packs/downloads` | 关 |
| `omniparser-icon-caption-mit` | `icon_caption` 图标功能描述（Florence-2 base） | MIT | PyTorch + `transformers` + `safetensors`，经同一 worker 的 `--enable-caption` | 同上加 `--enable-caption` | 关 |
| `ppocrv5-en-onnx-apache2` | PP-OCRv5 文本检测 + 英文识别与字典 | Apache-2.0 | ONNX Runtime 1.26.0 CPU，经 `workers/cua-perception` | 同 v2 包 | 关 |

每包的精确 `sha256`、字节数、固定修订 URL、来源与缺口见 `artifacts.lock.json` 的 `model_packs` 数组；上游锁文件的 `onnx_runtime`、`corresponding_source`、`artifacts` 原样保留。

## 许可标注

| 组件 | 许可 | 说明 |
|---|---|---|
| `icon_detect/model.pt` 与导出的 `omniparser-icon-detect-1280-opset17.onnx` | AGPL-3.0-only | 基于 Ultralytics YOLOv8；导出工具链（ultralytics 8.3.199）同为 AGPL-3.0-only |
| `icon_detect_v3/model.pt` | MIT | 基于 MIT 的 MultimediaTechLab/YOLO（YOLOv9-E）；许可全文 `icon_detect_v3/LICENSE` |
| `icon_caption/model.safetensors` | MIT | Florence-2 base 微调；许可全文 `icon_caption/LICENSE` |
| PP-OCRv5 移动端检测 / 英文识别 / 字典 | Apache-2.0 | 官方 PaddlePaddle Hugging Face 仓库 |
| ONNX Runtime 1.26.0 CPU | MIT | 三端官方归档与成员哈希保留自上游锁文件 |
| PyTorch / torchvision（v3 与 caption 运行时） | BSD-3-Clause | 系统 Python 环境提供，不随包下载 |

`icon_detect_v3` 与 `icon_caption` 组合即可获得纯 MIT 的 OmniParser 管线；`icon_detect` v2 的 AGPL 义务只附着于 `omniparser-v2-onnx-agpl` 包。

## 运行时对照

| 路线 | 引擎 | 权重 | 是否可由 `ort` 直接加载 | 关键约束 |
|---|---|---|---|---|
| 原生高清 `zoom` 基线 | Kiki Dive 原生裁片 + 逆坐标映射 | 无 | 不适用 | 无外部模型依赖；0 px 反变换误差可立即实测 |
| v2 `icon_detect` | ONNX Runtime 1.26.0 CPU | 80,933,219 B（派生 ONNX） | 是 | 派生 ONNX 无上游 URL，需分发方按锁定哈希提供 |
| v3 `icon_detect_v3` | PyTorch TorchScript CPU + `torchvision.ops.nms` | 281,182,680 B | 否 | `IMGSZ=1280`, `STRIDES=(8,16,32)`, `CONF=0.05`, `IOU=0.45`, 左上对齐 letterbox 填充 `(114,114,114)` |
| `icon_caption`（可选） | PyTorch + `transformers`（`trust_remote_code`） | 1,083,916,964 B | 否 | 独立开关，关闭时检测不受影响 |
| PP-OCRv5 英文 | ONNX Runtime 1.26.0 CPU | 4,826,518 + 7,848,423 + 3,964 B | 是 | 仅英文识别与英文字典 |

## 一键拉取与校验

```bash
# 列出全部包与缺口
python model-packs/fetch_model_packs.py --list

# 拉取 v3 检测包（TorchScript + MIT 许可文本）
python model-packs/fetch_model_packs.py --pack omniparser-v3-torchscript-mit --dest model-packs/downloads

# 拉取 v2 包：会自动下载上游 icon_detect/model.pt 与当前主机的 ONNX Runtime 1.26.0；
# 派生 ONNX 无下载 URL，命令以退出码 3 诚实报告缺口
python model-packs/fetch_model_packs.py --pack omniparser-v2-onnx-agpl --dest model-packs/downloads

# 拉取可选图标描述包（约 1.08 GB）
python model-packs/fetch_model_packs.py --pack omniparser-icon-caption-mit --dest model-packs/downloads

# 拉取 PP-OCRv5 英文包
python model-packs/fetch_model_packs.py --pack ppocrv5-en-onnx-apache2 --dest model-packs/downloads

# 仅校验已有文件（不联网）；缺失或哈希不符即非零退出
python model-packs/fetch_model_packs.py --verify-only --dest model-packs/downloads

# 预演（不联网、不写盘）
python model-packs/fetch_model_packs.py --pack omniparser-v3-torchscript-mit --dest model-packs/downloads --dry-run
```

退出码：`0` 全部选中文件已校验或仅列举/预演；`1` 哈希、字节数、网络或解包失败（损坏文件已立即删除）；`2` 用法或锁文件错误；`3` 选中包仍有缺失或不可下载的必需文件（含 `url: null` 的分发方输入）。

## 实测入口

```bash
# v3 worker 健康检查（缺权重、缺 torchvision 时如实返回 ready: false）
python workers/omniparser-v3/worker.py --manifest workers/omniparser-v3/manifest.json \
  --weights-dir model-packs/downloads --health-check

# 三路对照基准（原生 zoom 基线立即可测；缺权重/运行时的路线写 Gap）
python workers/omniparser-v3/benchmark_compare.py \
  --v3-weights-dir model-packs/downloads \
  --output .tmp/benchmark_compare.json
```

## 已知缺口

- **中文 OCR 字表未锁定**：当前只锁定英文 `en_PP-OCRv5_mobile_rec_onnx` 与其 `inference.yml` 字典。中文识别需另行锁定中文 rec 权重与中文字表，记录修订与 SHA-256 后才可声明支持。
- **v2 派生 ONNX 无上游下载地址**：`omniparser-icon-detect-1280-opset17.onnx` 是上游审定的逐字节导出产物，必须由分发方按锁定 SHA-256 提供；重新导出若字节不同需另立账本条目。
- **v3 无官方 ONNX 导出**：只能经 PyTorch + torchvision 运行，不能交给 ONNX Runtime。
- **icon_caption 体积与质量**：约 1.08 GB，需 `transformers` 自定义代码；小图标描述质量尚待真权重实测。
