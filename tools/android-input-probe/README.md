# android-input-probe

Android/ADB 接收端探针夹具，用于 M2/M3/M6 的真机核验（双小米 UHID 8B/14B 坐标、压力、接触尺寸与 L2/L3 行为）。

这是测试夹具，**不随主产品交付**，不在 Cargo workspace 内，也不是自动化 Helper。它是普通前台 Activity `dev.kikidive.inputprobe.InputProbeActivity`：不声明 AccessibilityService，不声明任何权限，只在 `dispatchTouchEvent` 和自身 View 状态里记录接收端实际观察到的事件。所有判定数据都来自接收端写出的 JSONL，不读取发送端请求体。

## 文件

| 路径 | 作用 |
|---|---|
| `app/src/main/AndroidManifest.xml` | 单一前台 Activity；`fullSensor` 支持 0/90/180/270°；`configChanges="orientation\|screenSize\|screenLayout"`；无权限、无 service |
| `app/src/main/java/dev/kikidive/inputprobe/InputProbeActivity.java` | 探针 Activity：事件记录、九宫格、滚动列表、EditText、帧序号角标 |
| `build.sh` | 纯 SDK 命令行构建：`aapt2 → javac → d8 → jar → zipalign → apksigner`，输出已签名的 `build/input-probe.apk` |
| `probe_verify.py` | 仅用 Python 标准库的核验函数与 `--self-test` |

## 构建

需要 Android SDK（build-tools + 任一 platform 的 `android.jar`）和 JDK 17。脚本自动探测 `ANDROID_HOME` / `ANDROID_SDK_ROOT`，Windows 默认 `%LOCALAPPDATA%\Android\Sdk`，也可在 Git Bash / Linux / macOS 下运行。

```bash
bash tools/android-input-probe/build.sh
```

输出：

```text
tools/android-input-probe/build/input-probe.apk
```

APK 使用 `build/debug.keystore` 的一次性调试密钥签名，仅用于夹具装机。没有 Gradle 工程；不要为此新增 Gradle wrapper。`build/` 是生成物，不需要提交。

## 安装与启动

```bash
SERIAL=ca03b197   # 或 2a64d9a9；每台手机分别安装、分别取证
adb -s "$SERIAL" install -r tools/android-input-probe/build/input-probe.apk
adb -s "$SERIAL" shell am start -n dev.kikidive.inputprobe/.InputProbeActivity
```

## 日志落盘与拉取

探针把每条事件写成一行 JSON 追加到 `getExternalFilesDir(null)/probe_events.jsonl`，同时 `Log.i("KikiInputProbe", <同一行 JSON>)`：

```text
/sdcard/Android/data/dev.kikidive.inputprobe/files/probe_events.jsonl
```

若外部存储不可用，自动退到应用内部 `getFilesDir()/probe_events.jsonl`，实际路径写在 `meta` 事件和 `state` 事件前的 `logPath` 中，也可在首次拉取前从 logcat 找到。

```bash
# 拉取接收端 JSONL（独立读取端）
adb -s "$SERIAL" exec-out cat /sdcard/Android/data/dev.kikidive.inputprobe/files/probe_events.jsonl > probe_events.jsonl

# 同步核对 logcat 镜像
adb -s "$SERIAL" logcat -d -s KikiInputProbe

# manifest 打开了 android:debuggable，外部路径被 ROM 挡住时可用 run-as 读内部路径
adb -s "$SERIAL" shell run-as dev.kikidive.inputprobe cat files/probe_events.jsonl > probe_events.jsonl
```

界面顶栏的 **清空** 按钮（输入页底部还有 **清空日志**）开始一次全新测量：把 JSONL 截断为空，同时重置接收端计数与界面状态（九宫格命中次数清零、EditText 清空、`paste_count/enter_count/submit_count` 归零、`lastCoastDelta` 清空），保留当前页面与压力/尺寸标签选择，随后写入新的 `meta`、`state` 与一条空文本 `text` 事件。点击“清空”本身的那次触摸发生在截断之前，也会被一起清掉。每类条件开始前点一次清空，就能得到只属于该条件的干净日志，粘贴计数也从零开始。

## 界面与事件字段

顶栏固定显示帧序号角标：

```text
f<frame> r<rotation_deg> <real_width>x<real_height> d<lastDeviceId>/<lastDisplayId> sy<scrollY> c<lastCoastDelta> P:<pressure tag> S:<size tag>
```

角标在每次触摸事件、滚动变化、文本变化、切页、旋转和 250 ms 心跳时递增，用来区分新帧与旧帧。触摸事件里还会写入 `rotation_deg`，旋转核验不要只看宽高。

顶栏按钮切换三个页面，每次切页写 `marker` 事件：

1. **九宫格**：3×3 网格铺满内容区。每格在 `ACTION_DOWN` 时把命中次数加一，并在格子上显示次数和该次收到的 `rawX,rawY`；同时写 `grid_hit` 事件。格子不改写坐标，不吸附、不偏移。
2. **列表**：顶部有“复位列表至中段”按钮，把 `ScrollView` 滚到固定初位（第 20 行，44 dp 行高）。滚动时按节流写 `scroll` 事件携带实时 `scroll_y`；任何起始于列表区域内的手势在 `UP`/`CANCEL` 后 300 ms 由主线程 Handler 采样一次 `scroll_y`，写 `coast` 事件：`scroll_y_at_up`、`scroll_y_after_300ms`、`coast_delta_px`、`gesture_scroll_delta_px`、`elapsed_ms` 等。
3. **输入**：多行普通 `EditText`（`textMultiLine|textNoSuggestions`，`setShowSoftInputOnFocus(false)`，避免软键盘弹出改变布局）。`text` 事件记录实际字符 `text`、`utf8_bytes`、`char_count`、`code_point_count`、`paste_count`、`enter_count`、`submit_count`。粘贴次数在 `onTextContextMenuItem` 里对 `android.R.id.paste` 与 `android.R.id.pasteAsPlainText` 计数，`KEYCODE_PASTE` 279 也走这条路径；Enter/小键盘 Enter 键按 `onKeyDown` 计数；**提交** 按钮点击计 `submit_count`。

输入页底部一行有四个按钮：**压力:无 / 压力:128 / …** 循环按钮、**尺寸:无 / 尺寸:W128 / …** 循环按钮、**提交**、**清空日志**。两个标签按钮位于固定位置，每点一次按固定顺序切到下一个值，适合脚本用同一坐标连点：

- **压力标签**点击循环：`无 → 128 → 256 → 512 → 768 → 1023 → 无`，当前值写入后续触摸事件的 `pressure_level`，同时显示在顶栏角标 `P:<值>`。
- **尺寸标签**点击循环：`无 → W128 → W256 → W512 → W768 → H128 → H256 → H512 → H768 → 无`，当前值写入后续触摸事件的 `size_tag`，同时显示在顶栏角标 `S:<值>`。`W*` 表示宽扫描（高固定 384），`H*` 表示交换宽高后的高扫描（宽固定 384）。

标签只是界面当前选择，不是测量结果。标签按钮的点击本身也会作为触摸事件落盘：切换标签请用非被测通道（手指或 `adb shell input tap`），核验时传被测通道的 `device_id`；不要用被测 UHID 通道去点标签按钮。顶栏角标实时显示当前 `P:`/`S:` 选择，脚本可在点击后截图或拉取 `marker` 事件确认。

### JSONL 事件类型

**`touch`** 覆盖 `dispatchTouchEvent` 的每个 `MotionEvent`，字段完整包含：

```json
{
  "kind": "touch",
  "ts_wall_ms": 1767000000000,
  "deviceId": 12,
  "source": 4098,
  "displayId": 0,
  "actionMasked": 2,
  "actionIndex": 0,
  "downTime": 123456789,
  "eventTime": 123456800,
  "pointerCount": 1,
  "rotation_deg": 0,
  "pressure_level": 512,
  "size_tag": "W256",
  "pointers": [
    {"pointerId": 0, "x": 540.0, "y": 1200.0, "rawX": 540.0, "rawY": 1200.0,
     "pressure": 0.5, "touchMajor": 384.0, "touchMinor": 256.0, "size": 384.0, "toolType": 1}
  ],
  "history": [
    {"eventTime": 123456796, "pointers": [{"pointerId": 0, "...": "..."}]}
  ]
}
```

- `pointers` 与 `history[].pointers` 的每个指针都取当前值或历史值；历史 `rawX/rawY` 用当前指针的窗口到屏幕偏移换算。
- `MotionEvent.getDisplayId()` 在公开 SDK 存根里是隐藏方法，代码用反射读取；被隐藏 API 策略挡住时退回到 Activity 所在显示 ID，仍记录在 `displayId`。
- `ts_wall_ms` 是接收端写日志时的墙钟毫秒，`eventTime` / `downTime` 是 `MotionEvent` 自带时间戳，跨设备不直接相减。
- `history` 覆盖 App 合并 MOVE 时折叠进去的历史点。

**`grid_hit`**：`cell` 0..8、`hit_count`、`deviceId`、`source`、`actionMasked`、`rawX/rawY`、`local_x/local_y`。

**`scroll`**：`scroll_y`、`delta_px`、`frame_seq`。

**`coast`**：`gesture_id`、`actionMasked`、`downTime`、`up_event_time`、`elapsed_ms`、`scroll_y_at_down`、`scroll_y_at_up`、`scroll_y_after_300ms`、`coast_delta_px`、`gesture_scroll_delta_px`、`frame_seq`。

**`text`**：`reason`（`edit` / `paste` / `enter_key` / `submit`）、`text`、`utf8_bytes`、`char_count`、`code_point_count`、`paste_count`、`enter_count`、`submit_count`。

**`marker`**：`reason`、`mode`、`pressure_level`、`size_tag`、`frame_seq`。

**`state`**：`reason`、`mode`、`frame_seq`、`rotation_deg`、`real_width/real_height`、`density_dpi`、`grid_hits`、`scroll_y`、`edit_utf8_bytes`、`edit_char_count`、`paste_count`、`enter_count`、`submit_count`。

**`meta`**：`log_path`、`sdk_int`、`model`、`fingerprint`、显示尺寸/方向、当前标签。

## 核验函数

`probe_verify.py` 只用标准库，可被测试脚本直接导入，也可命令行自测：

```bash
python tools/android-input-probe/probe_verify.py --self-test
```

返回 dict 均至少有 `passed` 与 `reason`。输入可以用 `parse_jsonl(open(...))` 或 `load_jsonl(path)`。

| 函数 | 核验内容 |
|---|---|
| `parse_jsonl(lines)` | 逐行解析，跳过空行；坏 JSON 或非对象记录抛 `ValueError` 并带行号与截断预览，不静默吞行 |
| `verify_nine_point_accuracy(events, targets, tolerance_px, device_id=None)` | 每个目标对应恰好一次 `ACTION_DOWN`；`e_inf = max(\|actual_x - target_x\|, \|actual_y - target_y\|)`，逐点比较 `e_inf <= tolerance_px`，同时报告 `max_e_inf_px`。多一次、少一次 DOWN 都判失败 |
| `verify_pressure_monotonicity(events, expected_levels, device_id=None)` | 优先按 `pressure_level` 标签分组；如果没有任何事件带匹配标签，自动退回按观测压力就近归到期望的归一化档位（`level/1024`，期望值 ≤1 时原样）。取活跃样本（DOWN/MOVE/POINTER_DOWN，含 history，不含 UP）的 `pressure` 中位数，要求严格递增。某档没有样本时 `missing_levels` 列出该档、`median=None`，**不填零**。返回 `grouping` 标明用了哪种分组 |
| `verify_contact_extent_monotonicity(events, device_id=None)` | 优先按 `size_tag` 的 `W*` 与 `H*` 两组分别做宽扫描、高扫描；没有任何尺寸标签时退回按时间顺序把完整手势均分成 8 段，映射到标准顺序 `W128/W256/W512/W768/H128/H256/H512/H768`（手指数必须是 8 的倍数，否则判红）。每组按数值升序检查 `touchMajor` 与 `touchMinor` 中位数均非降且至少一个通道真实变化（首 < 尾）。允许驱动旋向交换与缩半；两组都过才通过。`capabilities.touch_major/touch_minor/size` 报告每轴是否可见；只有 major 变化时整体通过但 `touch_minor=false`。返回 `grouping` 标明分组来源 |
| `verify_read_vs_fling(read_samples, fling_samples, read_scroll_deltas=None, fling_scroll_deltas=None)` | 接受探针 `coast` 事件字典（取 `\|coast_delta_px\|` 与 `\|gesture_scroll_delta_px\|`）或旧写法纯数值 `coast_delta_px` 序列（可配 `*_scroll_deltas`）。两组都必须有真实手势滚动 `median(\|gesture_scroll_delta_px\|) > 0`，且 `median(fling coast) > median(read coast)`；允许阅读动作在 `UP` 后停稳 `median(read coast) == 0`。缺手势滚动证据的纯数值旧调用仍要求两组 coast 中位数 > 0。返回的 `read`/`fling` 各自包含 coast 与 gesture_scroll 汇总 |
| `verify_text_delivery(events, expected_text, expected_paste_count=1, expected_enter_count=None, expected_submit_count=None)` | 取最后一条 `text` 事件：`paste_count == expected_paste_count`（默认 1；纯 ASCII 直输传 0），`observed_text == expected_text` 为逐码点精确一致（不做 NFC/NFD 归一、不 trim），记录的 `utf8_bytes` 与实得文本字节数一致；指定 `expected_enter_count` / `expected_submit_count` 时对应计数字段必须存在且相等，否则判红 |

## M2 核验命令与步骤

方向先在显示服务侧确认，探针的 `state`/`touch` 里记的 `rotation_deg`、`real_width/real_height` 是接收端自己的回读。

**九点精度**：切到 **九宫格**，点 **清空**，用被测通道按目标顺序点击九个目标点，拉取后：

```python
from probe_verify import load_jsonl, verify_nine_point_accuracy

events = load_jsonl("probe_events.jsonl")
w, h = 1080.0, 2400.0
targets = [(w * fx, h * fy) for fy in (0.1, 0.5, 0.9) for fx in (0.1, 0.5, 0.9)]
tol = 1.0 + quantization_steps_px   # 1 逻辑像素 + 各实际量化环节各折算 1 像素
res = verify_nine_point_accuracy(events, targets, tol)
print(res["passed"], res["reason"], res["max_e_inf_px"])
```

九宫格铺满内容区，内容矩形 10%/50%/90% 的九个点正好落在 9 个格子里；每次 `grid_hit` 的 `hit_count` 也应当逐格只到 1。若日志里混入了切页等其他设备的点击，传 `device_id=<被测设备 id>` 只取被测通道。

**read vs fling**：切到 **列表**。每次测量先点 **复位列表至中段**，再在同一可见段做手势；每次 `UP` 后 300 ms 生成一条 `coast` 事件，其中 `gesture_scroll_delta_px` 是 `DOWN → UP` 手势期间的真实滚动位移，`coast_delta_px` 是 `UP` 后 300 ms 的续滑位移。`read` 与 `fling` 各 20 次，直接把带这两个字段的 `coast` 事件分成两组传入（核验按绝对值取位移大小，负值表示反向滚动）：

```python
from probe_verify import load_jsonl, verify_read_vs_fling

events = load_jsonl("probe_events.jsonl")
coasts = [e for e in events if e.get("kind") == "coast"]
res = verify_read_vs_fling(coasts[:20], coasts[20:40])   # 或清空日志分两组各测各的
print(res["passed"], res["reason"], res["read"]["gesture_scroll"], res["median_diff_px"])
```

阅读动作在 `DOWN → UP` 期间真实滚动、`UP` 后停稳即 `gesture_scroll_delta_px != 0` 且 `coast_delta_px == 0`，此时判绿的条件是两组手势滚动中位数都 > 0 且 `median(fling coast) > median(read coast)`。若只传旧写法纯数值 `coast_delta_px`，需要同时传 `read_scroll_deltas` / `fling_scroll_deltas` 才能证明手势真的滚动了；都没传时仍按旧规则要求两组 coast 中位数都 > 0。任何一组 `gesture_scroll_delta_px` 中位数为 0（完全没滚动）都判红，即使 coast 数值不同。

**长按、双指、多通道** 直接看 `touch` 事件：`actionMasked` 0=DOWN、1=UP、2=MOVE、5=POINTER_DOWN、6=POINTER_UP；`actionIndex`、`pointerCount`、`pointers[].pointerId` 与 `history` 记录完整序列，`source`、`deviceId`、`displayId`、`eventTime` 逐条可核。`UP` 的 `pressure` 为 0 是正常的。

## M3 核验步骤

切到 **输入**，点一下 `EditText` 让它拿到焦点（软键盘被禁用不弹出，布局不位移），由被测通道送入文本，再拉取：

```python
from probe_verify import load_jsonl, verify_text_delivery

events = load_jsonl("probe_events.jsonl")
expected = "中文 A\U0001f642e\u0301\tline1\nline2 %s"   # 与发送原文逐码点同一串
res = verify_text_delivery(events, expected)            # 默认期望 paste_count == 1
print(res["passed"], res["reason"], res["paste_count"], res["enter_count"], res["submit_count"])

# 纯 ASCII 直输：要求不走粘贴路径，逐码点一致，且没有误触发 Enter/Submit
ascii_expected = "hello ASCII 123"
res = verify_text_delivery(events, ascii_expected, expected_paste_count=0,
                           expected_enter_count=0, expected_submit_count=0)

# submit=true 路径：期望恰好 1 次 Enter 与 1 次提交
res = verify_text_delivery(events, expected, expected_enter_count=1, expected_submit_count=1)
```

多行文本、Tab、`%s` 都会原样保留在 `EditText` 的 `Editable` 里。重复粘贴时 `paste_count > 1` 判红；即使界面文字最终被改回与期望一致，`paste_count == 2` 仍判红；`expected_paste_count=0` 时若实际 `paste_count=1`（误走粘贴路径）判红。点击 **提交** 或按 Enter 只改变 `submit_count` / `enter_count` 并追加 `text` 事件，不影响粘贴次数；传入 `expected_enter_count` 或 `expected_submit_count` 后，日志缺该字段（例如旧日志没有计数）或与期望不等（如无 ACK 时误按 Enter 导致期望 `0` 实为 `1`，或期望 `enter_count=1` 实为 `0`）都判红。默认不传 `expected_enter_count` / `expected_submit_count` 时保持原行为，不校验这两个计数。

## M6 核验步骤

每台手机先取得 UHID 新输入节点的 `deviceId`：对比注册前后 `getevent -lp`、`dumpsys input`，注册后让 UHID 在九宫格上点一下，`touch` 事件的 `deviceId/source/displayId` 就是接收端归属证据；后续 `probe_verify` 都带 `device_id=<该 deviceId>`（切标签用触摸屏点击，其事件不属于该 UHID 设备）。

**压力**：切到 **输入** 页，用触摸屏点击或 `adb shell input tap` 点“压力:无”按钮一次切到 128，之后每个档位再用 UHID 在固定中心做 10 次独立触摸；切下一档时再点一次该按钮，依次到 1023（点 5 次后按钮显示 `压力:1023`，角标 `P:1023`）。标签按钮位置固定，脚本对同一坐标连点即可。如果脚本不点标签按钮，只要 50 次触摸按 128/256/512/768/1023 顺序均匀发送且已按被测 `device_id` 过滤，`verify_pressure_monotonicity` 会退回按观测压力就近分档，但无法证明 raw 档位与 App 分档的方向对应，正式记录以标签模式为准：

```python
from probe_verify import load_jsonl, verify_pressure_monotonicity

events = load_jsonl("probe_events.jsonl")
res = verify_pressure_monotonicity(events, [128, 256, 512, 768, 1023], device_id=uhid_device_id)
print(res["passed"], res["reason"], res["medians"], res["missing_levels"])
```

常量 1.0 会因中位数不严格递增判红；某档完全没样本时 `missing_levels` 非空、该档 `median` 为 `None`，不会用 0 补位。evdev 原值、`InputReader` 轴范围/校准与 `getPressure()` 的对照，另用新增节点上的 `getevent -lt` 按时间对齐这些 `touch` 事件。

**接触尺寸**：切到 **输入** 页，点“尺寸:无”循环按钮切到 `W128`，每档用固定压力在中心做触摸；每档结束后再点一次同一按钮，依次经过 `W256`、`W512`、`W768`（宽变、高固定 384）以及 `H128`、`H256`、`H512`、`H768`（宽固定 384、高变），角标 `S:W128` 等实时显示当前标签。不用标签按钮时，未打标签的手势会按标准 8 段顺序切分，要求 32 个完整手势且按 `W128…H768` 顺序发送（按被测 `device_id` 过滤并清空准备阶段的点击）；各档触摸次数不等或顺序不同会判红：

```python
from probe_verify import load_jsonl, verify_contact_extent_monotonicity

events = load_jsonl("probe_events.jsonl")
res = verify_contact_extent_monotonicity(events, device_id=uhid_device_id)
print(res["passed"], res["reason"], res["capabilities"])
```

判定：`touchMajor`、`touchMinor` 各自在宽扫描与高扫描的中位数序列都必须非降，且至少一个通道首尾有真实增长；两组扫描都满足才 `passed=True`。`capabilities` 分别报告 major / minor / size 是否可见：只有 major 变化时整体通过但 `touch_minor=False`，按 M6 只报 major。恒定值如 1.0 两组扫描都没有真实变化，判红；中途回落判红；忽略大小写、重复样本数不足 2 个标签也判红。

M6 第 1 步的注册/重连/退出与 `getevent -lp`、`dumpsys input` 差集核对由真机测试脚本另做；探针只提供接收端 `deviceId/source/displayId/eventTime`、坐标、压力与接触尺寸证据。

## 自测

```bash
python tools/android-input-probe/probe_verify.py --self-test
```

自测覆盖正例与反例：九点超差坐标（4 px > 2 px）、少一次/多一次触摸、恒定压力 1.0、缺档不补零、压力递减、恒定接触尺寸 1.0、旋向交换与缩半通过、仅 major 可见、非单调回落、`fling <= read`、纯数值零位移无滚动证据、coast 事件字典中阅读已滚动但 `UP` 后停稳对比甩动续滑（绿）、任一组 `gesture_scroll_delta_px == 0`（红）、纯 ASCII 直输 `expected_paste_count=0` 的正反例、Enter/Submit 计数期望不符或字段缺失（红）、重复粘贴、NFC/NFD 归一差异、`utf8_bytes` 不一致等。失败项以红色 `RED` 标出并以非零码退出。

## 说明与边界

- 夹具不参与 `cargo test` 默认快测，不弹任何窗口，不向扬声器发声，也不自动连设备；真机安装与运行只在显式 M2/M3/M6 验收时按需执行。
- `displayId` 因 `MotionEvent.getDisplayId()` 不在公开 SDK 存根中而使用反射，失败时回退为 Activity 自身显示 ID。
- 输入页禁用了软键盘显示，`EditText` 只接收系统/通道送来的键事件、`commitText` 与粘贴；需要给 EditText 焦点时先点一下它。
- 屏幕旋转由 `fullSensor` + `configChanges` 处理，不重建 Activity，页面状态和日志 writer 保持连续；若 ROM 在旋转时仍重建了 Activity，JSONL 仍以追加方式保留旧事件，新实例会重新写 `meta`。
