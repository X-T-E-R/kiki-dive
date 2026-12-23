//! Where the settings window is: its page, and the field to bring into view.

use std::{collections::HashSet, rc::Rc, sync::LazyLock, time::Duration};

use kiki_desktop_core::SettingsTarget;
use nsh_core::prelude::*;

use crate::ui::Icon;

/// How long a field that was asked for stays marked.
const MARKED: Duration = Duration::from_millis(2_400);

/// How many components a field's news may pass through before its page goes.
const ROUNDS: u32 = 4;

/// A page of the settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Page {
    SkyDive,
    Chat,
    Voice,
    Execution,
    Display,
    Devices,
    Appearance,
    Plugins,
    Sessions,
    Diagnostics,
}

/// The pages by group, in the sidebar's order.
pub const GROUPS: [(&str, &[Page]); 3] = [
    ("模型与声音", &[Page::SkyDive, Page::Chat, Page::Voice]),
    ("操作", &[Page::Execution, Page::Display, Page::Devices]),
    (
        "应用",
        &[Page::Appearance, Page::Plugins, Page::Sessions, Page::Diagnostics],
    ),
];

impl Page {
    /// Its name in links to it.
    pub const fn id(self) -> &'static str {
        match self {
            Page::SkyDive => "skydive",
            Page::Chat => "chat",
            Page::Voice => "voice",
            Page::Execution => "execution",
            Page::Display => "display",
            Page::Devices => "devices",
            Page::Appearance => "appearance",
            Page::Plugins => "plugins",
            Page::Sessions => "sessions",
            Page::Diagnostics => "diagnostics",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Page::SkyDive => "SkyDive",
            Page::Chat => "通用对话",
            Page::Voice => "语音与辅助",
            Page::Execution => "执行与快捷键",
            Page::Display => "屏幕与画质",
            Page::Devices => "设备与工具",
            Page::Appearance => "外观与提示",
            Page::Plugins => "插件",
            Page::Sessions => "会话记录",
            Page::Diagnostics => "诊断与日志",
        }
    }

    pub const fn icon(self) -> Icon {
        match self {
            Page::SkyDive => Icon::Sparkles,
            Page::Chat => Icon::MessageSquare,
            Page::Voice => Icon::Mic,
            Page::Execution => Icon::SlidersHorizontal,
            Page::Display => Icon::Monitor,
            Page::Devices => Icon::Cpu,
            Page::Appearance => Icon::Palette,
            Page::Plugins => Icon::Plug,
            Page::Sessions => Icon::History,
            Page::Diagnostics => Icon::Activity,
        }
    }

    /// The page named `id`, by its name now or one it had before.
    pub fn named(id: &str) -> Option<Page> {
        GROUPS
            .iter()
            .flat_map(|(_, pages)| pages.iter())
            .find(|page| page.id() == id)
            .copied()
            .or(match id {
                "models" => Some(Page::SkyDive),
                "runtime" => Some(Page::Execution),
                "targets" => Some(Page::Display),
                _ => None,
            })
    }
}

/// A part of the voice page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VoiceTab {
    Tts,
    Input,
    Models,
    Vision,
}

/// A field to bring into view, and the folded section it is in.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub field: SharedString,
    pub section: Option<SharedString>,
    /// Which request this is: asked for twice, a field reveals itself twice.
    pub request: u64,
}

/// The settings window's place. `Copy`, as signals are.
#[derive(Clone, Copy)]
pub struct Nav {
    /// Whether the window is open.
    pub open: Signal<bool>,
    /// Counts the times the window was asked for: each brings it to the front.
    pub asked: Signal<u64>,
    pub page: Signal<Page>,
    pub voice_tab: Signal<VoiceTab>,
    /// Where the conversations page goes back to.
    pub back: Signal<Page>,
    /// The field asked for last; its row reveals itself.
    pub target: Signal<Option<Target>>,
    /// The row to mark for a moment.
    pub marked: Signal<Option<SharedString>>,
    /// Takes what is being typed in the field that has the focus.
    pub(crate) typing: Stored<Option<Rc<dyn Fn()>>>,
    /// What leaves once the fields' news is heard, in order.
    leaving: Stored<Vec<Box<dyn FnOnce()>>>,
    /// Has [`Self::heard`] called behind the events sent so far.
    pub(crate) queue: Stored<Option<Rc<dyn Fn(u32)>>>,
}

impl Nav {
    pub(crate) fn new() -> Self {
        let marked = signal(None::<SharedString>);
        effect(move || {
            if marked.with(Option::is_some) {
                set_timeout(MARKED, move || marked.set(None));
            }
        });
        Self {
            open: signal(false),
            asked: signal(0),
            page: signal(Page::SkyDive),
            voice_tab: signal(VoiceTab::Tts),
            back: signal(Page::SkyDive),
            target: signal(None),
            marked,
            typing: stored(None),
            leaving: stored(Vec::new()),
            queue: stored(None),
        }
    }

    /// Runs `leave`, with which the field that has the focus may go. What is
    /// being typed in it is taken first, and `leave` queues behind that: the
    /// page hears nothing from its fields once it goes itself.
    pub(crate) fn leave(&self, leave: impl FnOnce() + 'static) {
        let (Some(take), Some(queue)) = (self.typing.get(), self.queue.get()) else {
            batch(leave);
            return;
        };
        take();
        self.leaving.with(|leaving| leaving.push(Box::new(leave)));
        queue(ROUNDS);
    }

    /// The event `queue` sent has come back, and all sent before it was heard.
    /// What a listener told its own listener meanwhile is `rounds` deep.
    pub(crate) fn heard(&self, rounds: u32) {
        if let (Some(left), Some(queue)) = (rounds.checked_sub(1), self.queue.get()) {
            queue(left);
            return;
        }
        for leave in self.leaving.replace(Vec::new()) {
            batch(leave);
        }
    }

    pub fn go(&self, page: Page) {
        let nav = *self;
        self.leave(move || nav.turn_to(page));
    }

    fn turn_to(self, page: Page) {
        let from = self.page.get_untracked();
        if from == page {
            return;
        }
        if from != Page::Sessions {
            self.back.set(from);
        }
        self.page.set(page);
    }

    /// Goes to `page` and brings `field`, in the folded `section`, into view.
    pub fn go_to_field(&self, page: Page, section: Option<&'static str>, field: impl Into<SharedString>) {
        let (nav, field) = (*self, field.into());
        self.leave(move || nav.turn_to_field(page, section, field));
    }

    fn turn_to_field(self, page: Page, section: Option<&'static str>, field: SharedString) {
        self.turn_to(page);
        let request = self.target.with_untracked(|t| t.as_ref().map_or(0, |t| t.request)) + 1;
        self.target.set(Some(Target {
            field: field.clone(),
            section: section.map(SharedString::from),
            request,
        }));
        self.marked.set(Some(field));
    }

    pub fn open_entry(&self, entry: &'static SearchEntry) {
        let nav = *self;
        self.leave(move || nav.turn_to_entry(entry));
    }

    fn turn_to_entry(self, entry: &'static SearchEntry) {
        if let Some(tab) = entry.voice_tab {
            self.voice_tab.set(tab);
        }
        self.turn_to_field(entry.page, entry.section, entry.field.into());
    }

    /// Opens the window at `target`; an unknown page leaves it where it is.
    pub fn open(&self, target: &SettingsTarget) {
        let (nav, target) = (*self, target.clone());
        self.leave(move || {
            nav.open.set(true);
            nav.asked.update(|n| *n += 1);
            if let Some(page) = target.tab.as_deref().and_then(Page::named) {
                nav.turn_to(page);
            }
            if let Some(field) = target.field {
                match entry_of(&field) {
                    Some(entry) => nav.turn_to_entry(entry),
                    None => nav.turn_to_field(nav.page.get_untracked(), None, field.into()),
                }
            }
        });
    }
}

/// A setting the search finds, or a part of a page with several.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchEntry {
    pub label: &'static str,
    pub page: Page,
    pub voice_tab: Option<VoiceTab>,
    pub section: Option<&'static str>,
    pub field: &'static str,
    /// What else it is called, separated by spaces.
    keywords: &'static str,
    /// The settings of a part, with the names they are shown under.
    rows: &'static [(&'static str, &'static str)],
}

/// The settings of each part, as entries of their own.
static ROWS: LazyLock<Vec<Vec<SearchEntry>>> = LazyLock::new(|| {
    let rows = |part: &SearchEntry| {
        let row = |&(label, field)| SearchEntry {
            label,
            field,
            keywords: "",
            rows: &[],
            ..*part
        };
        part.rows.iter().map(row).collect()
    };
    SEARCH.iter().map(rows).collect()
});

/// The entry that leads to the row `field`.
pub fn entry_of(field: &str) -> Option<&'static SearchEntry> {
    ROWS.iter().flatten().chain(SEARCH).find(|entry| entry.field == field)
}

/// The settings every word of `query` is in. A part stands for its settings
/// unless one is named.
pub fn search(query: &str) -> Vec<&'static SearchEntry> {
    let query = query.trim().to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<&SearchEntry> = Vec::new();
    for (part, rows) in SEARCH.iter().zip(ROWS.iter()) {
        let names: Vec<String> = rows.iter().map(|row| row.label.to_lowercase()).collect();
        let about = format!(
            "{} {} {} {}",
            part.label,
            part.page.label(),
            part.keywords,
            names.join(" ")
        );
        let about = about.to_lowercase();
        if !words.iter().all(|word| about.contains(word)) {
            continue;
        }
        let before = found.len();
        let named = |name: &String| words.iter().any(|word| name.contains(word));
        found.extend(
            rows.iter()
                .zip(&names)
                .filter(|(_, name)| named(name))
                .map(|(row, _)| row),
        );
        if found.len() == before {
            found.push(part);
        }
    }
    found.sort_by_key(|entry| {
        let label = entry.label.to_lowercase();
        (label != query, !words.iter().all(|word| label.contains(word)))
    });
    // Shown under two names, a row is still one.
    let mut seen = HashSet::new();
    found.retain(|entry| seen.insert(entry.field));
    found
}

/// The parts of the pages.
pub static SEARCH: &[SearchEntry] = &[
    SearchEntry {
        label: "SkyDive 本机账号登录与中转服务",
        page: Page::SkyDive,
        voice_tab: None,
        section: None,
        field: "skydive-access-method",
        keywords: "skydive 登录 账号 本机账号 中转 中转服务 中转地址 中转密钥",
        rows: &[("接入方式", "skydive-access-method")],
    },
    SearchEntry {
        label: "音画传输（中继 / 直连 / 跟随服务）",
        page: Page::SkyDive,
        voice_tab: None,
        section: None,
        field: "skydive-media-mode",
        keywords: "传输方式 中继 直连 跟随服务 视频传输",
        rows: &[("音画传输", "skydive-media-mode")],
    },
    SearchEntry {
        label: "SkyDive 思考强度（9 档滑条）",
        page: Page::SkyDive,
        voice_tab: None,
        section: None,
        field: "skydive-reasoning-effort",
        keywords: "推理强度 reasoning effort xlow xhigh 2xhigh 3xhigh max 滑条",
        rows: &[("思考强度", "skydive-reasoning-effort")],
    },
    SearchEntry {
        label: "SkyDive 实时模型与会话",
        page: Page::SkyDive,
        voice_tab: None,
        section: Some("skydive-session"),
        field: "skydive-model",
        keywords: "推理强度 继续上次任务",
        rows: &[
            ("实时模型", "skydive-model"),
            ("任务说明", "skydive-instructions"),
            ("历史保留", "skydive-history"),
            ("默认保存目录", "skydive-save-directory"),
        ],
    },
    SearchEntry {
        label: "标注方式与指针速度",
        page: Page::SkyDive,
        voice_tab: None,
        section: Some("skydive-motion"),
        field: "skydive-drawing-profile",
        keywords: "标注与动作 手绘 矢量 标注",
        rows: &[
            ("标注方式", "skydive-drawing-profile"),
            ("启用标注画布", "skydive-canvases"),
            ("记住标签草稿", "skydive-label-preview"),
            ("指针速度", "skydive-cursor-speed"),
            ("自定义移动速度", "skydive-cursor-points"),
            ("短笔画停留间隔", "skydive-stroke-settle"),
            ("等待时抵扣已耗时", "skydive-elapsed-credit"),
        ],
    },
    SearchEntry {
        label: "SkyDive 连接详情与会话超时",
        page: Page::SkyDive,
        voice_tab: None,
        section: Some("skydive-details"),
        field: "skydive-session-timeout",
        keywords: "",
        rows: &[
            ("会话建立超时", "skydive-session-timeout"),
            ("单次会话总时长上限", "skydive-session-limit"),
            ("快速建连", "skydive-instant-connect"),
            ("查询账号默认关联", "skydive-primary-dot"),
            ("启用帧统计", "skydive-frame-telemetry"),
            ("无原生提示模式", "skydive-headless"),
        ],
    },
    SearchEntry {
        label: "SkyDive 工具结果上限",
        page: Page::SkyDive,
        voice_tab: None,
        section: Some("skydive-details"),
        field: "skydive-tool-result-bytes",
        keywords: "工具结果 截断 上限 8 KB 64",
        rows: &[("工具结果上限", "skydive-tool-result-bytes")],
    },
    SearchEntry {
        label: "通用对话首选模型与备用顺序",
        page: Page::Chat,
        voice_tab: None,
        section: None,
        field: "chat-primary-model",
        keywords: "通用对话 首选 备用 添加服务 openai anthropic gemini ollama 本机模型",
        rows: &[
            ("首选模型", "chat-primary-model"),
            ("添加一个模型服务", "chat-primary-model"),
            ("备用顺序", "chat-fallbacks"),
        ],
    },
    SearchEntry {
        label: "已配置的模型服务、密钥与连接测试",
        page: Page::Chat,
        voice_tab: None,
        section: None,
        field: "chat-services",
        keywords: "已配置的服务 服务密钥 api key 测试连接 编辑 删除",
        rows: &[],
    },
    SearchEntry {
        label: "任务分工（判断、定位、核对）",
        page: Page::Chat,
        voice_tab: None,
        section: Some("chat-roles"),
        field: "chat-role-decide",
        keywords: "任务分工 语音识别 恢复本机默认",
        rows: &[
            ("判断", "chat-role-decide"),
            ("定位", "chat-role-motor"),
            ("核对", "chat-role-verify"),
        ],
    },
    SearchEntry {
        label: "系统提示词与费用上限",
        page: Page::Chat,
        voice_tab: None,
        section: Some("chat-prompt-cost"),
        field: "chat-system-prompt",
        keywords: "系统提示词、费用与本机参考资料",
        rows: &[
            ("系统提示词", "chat-system-prompt"),
            ("通用对话工具权限", "chat-tools"),
            ("单次请求默认超时", "chat-timeout"),
            ("单次任务费用上限", "chat-cost"),
            ("启用本机记忆档", "chat-memory"),
            ("记忆档名称", "chat-memory-profile"),
        ],
    },
    SearchEntry {
        label: "上下文自动压缩阈值（tokens）",
        page: Page::Chat,
        voice_tab: None,
        section: None,
        field: "chat-auto-compact-tokens",
        keywords: "上下文 自动压缩 压缩阈值 token tokens 250000 auto_compact_tokens",
        rows: &[("自动压缩阈值（tokens）", "chat-auto-compact-tokens")],
    },
    SearchEntry {
        label: "语音播报与如何收到回复",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Tts),
        section: None,
        field: "voice-delivery-mode",
        keywords: "朗读 播报 语音播报 tts 声音 音色 试听 只看文字 音画同步",
        rows: &[
            ("如何收到回复", "voice-delivery-mode"),
            ("扬声器输出设备", "voice-output-device"),
        ],
    },
    SearchEntry {
        label: "播报来源、本地播报模型与语速",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Tts),
        section: None,
        field: "voice-tts-source",
        keywords: "手动卸载",
        rows: &[
            ("播报来源", "voice-tts-source"),
            ("当前本地播报模型", "voice-tts-model"),
            ("驻留与闲置卸载", "voice-tts-residency"),
            ("合成失败时允许改用本机语音", "voice-tts-fallback"),
            ("语速", "voice-tts-rate"),
        ],
    },
    SearchEntry {
        label: "OpenAI 兼容语音服务",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Tts),
        section: None,
        field: "voice-tts-services",
        keywords: "语音密钥 添加语音服务",
        rows: &[("当前使用的兼容语音", "voice-tts-profile")],
    },
    SearchEntry {
        label: "播报等待时间与不设上限",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Tts),
        section: Some("voice-tts-timeouts"),
        field: "voice-first-pcm-timeout",
        keywords: "等待时间 超时 不设上限 封麦 输入暂停确认",
        rows: &[
            ("作用范围", "voice-tts-timeout-scope"),
            ("等待首段可播声音", "voice-first-pcm-timeout"),
            ("等待下一段声音", "voice-stream-idle-timeout"),
            ("排队到开播", "voice-start-deadline"),
            ("音画同步等字", "voice-sync-hold-timeout"),
        ],
    },
    SearchEntry {
        label: "进度队列、缓冲与容量",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Tts),
        section: Some("voice-tts-queue"),
        field: "voice-tts-backlog",
        keywords: "",
        rows: &[
            ("待播普通进度处理", "voice-tts-backlog"),
            ("朗读标注标签", "voice-tts-label-readout"),
            ("合成并发路数", "voice-tts-parallelism"),
            ("起播预缓冲", "voice-tts-prebuffer"),
            ("每路缓冲", "voice-tts-buffer"),
            ("消息隐私与脱敏", "voice-tts-privacy"),
        ],
    },
    SearchEntry {
        label: "麦克风、按住说话与共享系统声音",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Input),
        section: None,
        field: "voice-mic-mode",
        keywords: "持续开启 语音输入 听写 防回声",
        rows: &[
            ("麦克风", "voice-mic-device"),
            ("麦克风输入方式", "voice-mic-mode"),
            ("按住说话快捷键", "voice-ptt-shortcut"),
            ("AI 说话期间保持麦克风常开（全双工）", "voice-duplex"),
            ("随时开口打断", "voice-barge-in"),
            ("共享系统声音", "voice-system-audio"),
            ("系统声音来源", "voice-system-device"),
        ],
    },
    SearchEntry {
        label: "语音识别来源、本地识别模型与精修",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Input),
        section: None,
        field: "voice-asr-source",
        keywords: "asr",
        rows: &[
            ("识别来源", "voice-asr-source"),
            ("当前本地识别模型", "voice-asr-model"),
            ("麦克风上行路由", "voice-mic-route"),
            ("驻留与闲置卸载", "voice-asr-residency"),
            ("兼容识别服务", "voice-asr-service"),
            ("二遍精修模型（可选）", "voice-asr-refiner"),
        ],
    },
    SearchEntry {
        label: "唤醒词",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Input),
        section: None,
        field: "voice-wake-enabled",
        keywords: "语音唤醒",
        rows: &[("启用唤醒词", "voice-wake-enabled"), ("唤醒词列表", "voice-wake-words")],
    },
    SearchEntry {
        label: "说完判断与音频编码",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Input),
        section: Some("voice-endpointing"),
        field: "voice-early-asr",
        keywords: "opus",
        rows: &[
            ("提前识别起点", "voice-early-asr"),
            ("最短静默时间", "voice-min-silence"),
            ("最短发声时间", "voice-min-speech"),
            ("音频编码码率", "voice-opus-bitrate"),
        ],
    },
    SearchEntry {
        label: "半双工外放防啸叫参数",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Input),
        section: Some("voice-half-duplex"),
        field: "voice-echo-tail",
        keywords: "",
        rows: &[
            ("外放回声尾窗", "voice-echo-tail"),
            ("外放封麦确认等待", "voice-gate-timeout"),
        ],
    },
    SearchEntry {
        label: "自定义语音脚本与 HTTP API（识别与播报）",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Tts),
        section: None,
        field: "voice-custom-tts-editor",
        keywords: "自定义脚本 自定义 api http 脚本 静音自检 asr tts 语音接口 自签证书",
        rows: &[],
    },
    SearchEntry {
        label: "语音模型下载、量化切换、本地导入与运行时",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Models),
        section: None,
        field: "voice-models-search",
        keywords: "模型下载 下载中心 本地模型 sherpa handy transcribe audio.cpp qwen3 x-asr kokoro melotts piper voxcpm cosyvoice gguf onnx 运行时 vulkan cuda 导入本地 从链接添加 本地导入与独立收据 清理缓存",
        rows: &[("搜索模型", "voice-models-search")],
    },
    SearchEntry {
        label: "辅助看图与识别文字",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Vision),
        section: None,
        field: "voice-vision-slot",
        keywords: "ocr 视觉识别 视觉看图与文字识别 视觉 看图 图像理解",
        rows: &[("辅助看图", "voice-vision-slot"), ("识别文字", "voice-ocr-slot")],
    },
    SearchEntry {
        label: "图像清晰度与尺寸",
        page: Page::Voice,
        voice_tab: Some(VoiceTab::Vision),
        section: Some("voice-vision-size"),
        field: "voice-vision-edge",
        keywords: "",
        rows: &[
            ("辅助看图最长边", "voice-vision-edge"),
            ("识别文字最长边", "voice-ocr-edge"),
        ],
    },
    SearchEntry {
        label: "谁优先、移动鼠标暂停与执行方式",
        page: Page::Execution,
        voice_tab: None,
        section: None,
        field: "exec-operation-mode",
        keywords: "后台优先 直接执行 逐步确认 预演 只指导",
        rows: &[
            ("谁优先", "exec-operation-mode"),
            ("我移动鼠标时暂停", "exec-auto-yield"),
            ("动鼠标触发阈值", "exec-deadband"),
            ("执行方式", "exec-execution-mode"),
            ("执行节奏", "exec-pacing"),
        ],
    },
    SearchEntry {
        label: "全局快捷键与急停",
        page: Page::Execution,
        voice_tab: None,
        section: None,
        field: "exec-hotkeys",
        keywords: "快捷键 热键 双按",
        rows: &[
            ("唤起悬浮助手", "exec-hotkeys"),
            ("人工接管 / 恢复", "exec-hotkey-takeover"),
            ("全局急停", "exec-hotkey-estop"),
            ("连按两次 Esc 急停", "exec-double-escape"),
        ],
    },
    SearchEntry {
        label: "动作范围与本机服务限制",
        page: Page::Execution,
        voice_tab: None,
        section: Some("exec-advanced"),
        field: "exec-local-only",
        keywords: "",
        rows: &[
            ("模型仅使用本机服务", "exec-local-only"),
            ("限定结果核对区域", "exec-verify-region"),
            ("核对区域坐标与尺寸", "exec-verify-region-sides"),
        ],
    },
    SearchEntry {
        label: "多显示器排布、切屏策略与单窗专注",
        page: Page::Display,
        voice_tab: None,
        section: None,
        field: "display-monitors",
        keywords: "本机显示器与共享范围 屏幕 显示器 主屏 跟随鼠标 缩略图条 单窗 窗口",
        rows: &[
            ("多屏策略", "display-strategy"),
            ("共享专注范围", "display-scope"),
            ("选择专注应用", "display-focus-app"),
            ("绑定目标窗口", "display-focus-window"),
        ],
    },
    SearchEntry {
        label: "SkyDive 实时视频尺寸、帧率与码率",
        page: Page::Display,
        voice_tab: None,
        section: Some("display-video"),
        field: "display-video",
        keywords: "实时视频 分辨率 自适应",
        rows: &[
            ("视频尺寸", "display-video-size"),
            ("画面预算", "display-video-size"),
            ("帧率", "display-video-fps"),
            ("码率策略", "display-video-quality"),
            ("目标码率", "display-video-bitrate"),
            ("关键帧间隔", "display-video-keyframe"),
        ],
    },
    SearchEntry {
        label: "发送截图格式、画质与最长边",
        page: Page::Display,
        voice_tab: None,
        section: Some("display-screenshot"),
        field: "display-screenshot-format",
        keywords: "画质 jpeg 质量 png 压缩级别 截图",
        rows: &[
            ("作用范围", "display-screenshot-scope"),
            ("图片格式", "display-screenshot-format"),
            ("JPEG 质量", "display-screenshot-quality"),
            ("色度子采样", "display-screenshot-subsampling"),
            ("PNG 压缩级别", "display-screenshot-compression"),
            ("最长边限制", "display-screenshot-max-edge"),
            ("缩放算法", "display-screenshot-filter"),
        ],
    },
    SearchEntry {
        label: "系统光标与界面结构读取",
        page: Page::Display,
        voice_tab: None,
        section: Some("display-capture"),
        field: "display-structure",
        keywords: "",
        rows: &[
            ("采集画面包含系统光标", "display-capture-cursor"),
            ("界面结构读取深度与超时", "display-structure"),
            ("读取层数", "display-structure"),
            ("读取节点数", "display-structure"),
            ("读取超时", "display-structure"),
        ],
    },
    SearchEntry {
        label: "可操作的设备与添加连接",
        page: Page::Devices,
        voice_tab: None,
        section: None,
        field: "devices-list",
        keywords: "设备 远程电脑 远程桌面 uu 手机设备（Android） 无线手机 无线调试 添加受控设备",
        rows: &[("本机电脑", "devices-list")],
    },
    SearchEntry {
        label: "Ego 浏览器与脚本超时",
        page: Page::Devices,
        voice_tab: None,
        section: None,
        field: "devices-ego-timeout",
        keywords: "ego 浏览器 浏览器自动化",
        rows: &[("脚本超时", "devices-ego-timeout")],
    },
    SearchEntry {
        label: "外部 MCP 工具服务器与连接测试",
        page: Page::Devices,
        voice_tab: None,
        section: None,
        field: "devices-mcp",
        keywords: "mcp 外部工具 添加 服务器 测试连接 白名单 密钥 环境变量",
        rows: &[],
    },
    SearchEntry {
        label: "按模型分配工具权限",
        page: Page::Devices,
        voice_tab: None,
        section: None,
        field: "devices-allow-desktop",
        keywords: "工具授权 权限 skydive 通用对话",
        rows: &[
            ("本机电脑控制", "devices-allow-desktop"),
            ("列举桌面窗口", "devices-allow-windows"),
            ("浏览器自动化（Ego）", "devices-allow-browser"),
            ("外部 MCP 工具服务器", "devices-allow-mcp"),
            ("向我发送消息", "devices-allow-message"),
            ("发送结果卡片", "devices-allow-artifact"),
            ("读取剪贴板", "devices-allow-clipboard-read"),
            ("写入剪贴板", "devices-allow-clipboard-write"),
            ("远程电脑", "devices-allow-remote"),
            ("手机设备控制", "devices-allow-phone"),
            ("隔离桌面", "devices-allow-seat"),
        ],
    },
    SearchEntry {
        label: "通用对话工作目录与终端权限",
        page: Page::Devices,
        voice_tab: None,
        section: None,
        field: "devices-chat-tools",
        keywords: "本机工作区与终端 终端 文件权限",
        rows: &[
            ("工作目录", "devices-chat-tools"),
            ("允许读取文件", "devices-chat-read"),
            ("允许修改或创建文件", "devices-chat-write"),
            ("允许运行终端命令", "devices-chat-run"),
            ("允许向我发送消息", "devices-chat-deliver"),
        ],
    },
    SearchEntry {
        label: "本地协作程序",
        page: Page::Devices,
        voice_tab: None,
        section: Some("devices-programs"),
        field: "devices-programs",
        keywords: "外部助手 codex claude code uplinks",
        rows: &[],
    },
    SearchEntry {
        label: "桌面悬浮助手：显示开关、底部悬浮条与顶部悬浮球",
        page: Page::Appearance,
        voice_tab: None,
        section: None,
        field: "appearance-capsule-visible",
        keywords: "悬浮 悬浮条 悬浮球 唤起 隐藏悬浮 胶囊 复位位置",
        rows: &[
            ("显示桌面悬浮助手", "appearance-capsule-visible"),
            ("收起形态", "appearance-capsule-mode"),
            ("水平停靠位置", "appearance-capsule-anchor"),
        ],
    },
    SearchEntry {
        label: "界面外观：浅色、深色与跟随系统",
        page: Page::Appearance,
        voice_tab: None,
        section: None,
        field: "appearance-theme",
        keywords: "主题 浅色深色主题",
        rows: &[("界面外观", "appearance-theme")],
    },
    SearchEntry {
        label: "减弱动效",
        page: Page::Appearance,
        voice_tab: None,
        section: None,
        field: "appearance-reduced-motion",
        keywords: "动画 动态效果 减少动画",
        rows: &[],
    },
    SearchEntry {
        label: "试看操作提示",
        page: Page::Appearance,
        voice_tab: None,
        section: None,
        field: "appearance-preview",
        keywords: "预览 演示 试一下",
        rows: &[],
    },
    SearchEntry {
        label: "鼠标提示：操作指针、轨迹与点击",
        page: Page::Appearance,
        voice_tab: None,
        section: Some("appearance-pointer"),
        field: "appearance-pointer-cursor",
        keywords: "",
        rows: &[
            ("显示操作指针", "appearance-pointer-cursor"),
            ("指针样式", "appearance-cursor-style"),
            ("移动轨迹与点击涟漪", "appearance-trail"),
            ("拖拽曲线与滚动方向", "appearance-drag"),
            ("指针尺寸", "appearance-cursor-size"),
            ("轨迹停留", "appearance-trail-lifetime"),
        ],
    },
    SearchEntry {
        label: "按键与文字提示",
        page: Page::Appearance,
        voice_tab: None,
        section: Some("appearance-keystrokes"),
        field: "appearance-keystrokes-shown",
        keywords: "按键与文字",
        rows: &[
            ("显示按键提示气泡", "appearance-keystrokes-shown"),
            ("按键提示范围", "appearance-keystroke-mode"),
            ("同屏最大气泡数", "appearance-pills"),
            ("入退场动效", "appearance-keystroke-animation"),
            ("停留时长", "appearance-hold"),
            ("淡出时长", "appearance-fade"),
            ("额外隐藏普通文本输入", "appearance-mask-text"),
            ("不显示按键内容的应用", "appearance-muted-apps"),
        ],
    },
    SearchEntry {
        label: "步骤与标注提示",
        page: Page::Appearance,
        voice_tab: None,
        section: Some("appearance-steps"),
        field: "appearance-wait",
        keywords: "步骤与标注 边缘光晕",
        rows: &[
            ("等待与观察提示", "appearance-wait"),
            ("浏览器操作步骤提示", "appearance-browser-steps"),
            ("屏幕引导标注", "appearance-annotations"),
            ("标注绘制速度倍数", "appearance-ink-speed"),
            ("柔和边缘提示", "appearance-edge-glow"),
            ("边缘提示宽度", "appearance-edge-glow-width"),
        ],
    },
    SearchEntry {
        label: "提示位置、缩放与刷新",
        page: Page::Appearance,
        voice_tab: None,
        section: Some("appearance-placement"),
        field: "appearance-anchor",
        keywords: "",
        rows: &[
            ("提示停靠位置", "appearance-anchor"),
            ("离边缘的距离", "appearance-offset"),
            ("坐标", "appearance-offset"),
            ("界面提示缩放", "appearance-scale"),
            ("刷新率策略", "appearance-refresh"),
        ],
    },
    SearchEntry {
        label: "安装本地插件与恢复内置提示",
        page: Page::Plugins,
        voice_tab: None,
        section: None,
        field: "plugins-install",
        keywords: "插件 恢复内置提示",
        rows: &[("安装本地插件", "plugins-install")],
    },
    SearchEntry {
        label: "外观包",
        page: Page::Plugins,
        voice_tab: None,
        section: None,
        field: "plugins-ui-pack",
        keywords: "皮肤 配色 提示外观 默认外观",
        rows: &[],
    },
    SearchEntry {
        label: "会话记录、时间线与自动清理规则",
        page: Page::Sessions,
        voice_tab: None,
        section: None,
        field: "sessions-viewer",
        keywords: "会话 记录 时间线 轨迹 归档 置顶 清理 截图 上下文 思考链",
        rows: &[],
    },
    SearchEntry {
        label: "服务状态",
        page: Page::Diagnostics,
        voice_tab: None,
        section: None,
        field: "diagnostics-status",
        keywords: "诊断 当前异常与告警",
        rows: &[],
    },
    SearchEntry {
        label: "本机控制服务",
        page: Page::Diagnostics,
        voice_tab: None,
        section: None,
        field: "diagnostics-service",
        keywords: "重启服务 停止服务 重新探测 重连控制服务",
        rows: &[],
    },
    SearchEntry {
        label: "快捷键与急停",
        page: Page::Diagnostics,
        voice_tab: None,
        section: None,
        field: "diagnostics-shortcuts",
        keywords: "键盘监听 输入监控 热键 是否起作用",
        rows: &[],
    },
    SearchEntry {
        label: "语音监听",
        page: Page::Diagnostics,
        voice_tab: None,
        section: None,
        field: "diagnostics-listening",
        keywords: "麦克风 语音识别 唤醒词",
        rows: &[],
    },
    SearchEntry {
        label: "屏幕提示",
        page: Page::Diagnostics,
        voice_tab: None,
        section: None,
        field: "diagnostics-hints",
        keywords: "操作提示 hud",
        rows: &[],
    },
    SearchEntry {
        label: "脱敏诊断包",
        page: Page::Diagnostics,
        voice_tab: None,
        section: None,
        field: "diagnostics-export",
        keywords: "预览、复制或导出 诊断文件 复制摘要",
        rows: &[],
    },
    SearchEntry {
        label: "桌面日志 desktop.log",
        page: Page::Diagnostics,
        voice_tab: None,
        section: None,
        field: "diagnostics-log",
        keywords: "本地运行日志（desktop.log） 打开日志目录",
        rows: &[],
    },
    SearchEntry {
        label: "会话轨迹查看器",
        page: Page::Diagnostics,
        voice_tab: None,
        section: None,
        field: "diagnostics-sessions",
        keywords: "会话记录 时间线",
        rows: &[],
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_are_found_by_their_names_and_their_former_ones() {
        assert_eq!(Page::named("voice"), Some(Page::Voice));
        assert_eq!(Page::named("runtime"), Some(Page::Execution));
        assert_eq!(Page::named("nowhere"), None);
    }

    #[test]
    fn a_search_needs_every_word() {
        assert!(search("  ").is_empty());
        assert!(!search("急停").is_empty());
        assert!(search("急停 不存在的词").is_empty());
        assert!(search("OPENAI").iter().any(|e| e.page == Page::Chat));
    }

    #[test]
    fn a_setting_called_by_its_name_comes_before_the_part_it_is_in() {
        for (query, field) in [
            ("急停", "exec-hotkey-estop"),
            ("全局急停", "exec-hotkey-estop"),
            ("连按两次 Esc", "exec-double-escape"),
            ("接管 / 恢复", "exec-hotkey-takeover"),
            ("唤起悬浮助手", "exec-hotkeys"),
            // Of the part: none of its settings is called that.
            ("热键", "exec-hotkeys"),
        ] {
            assert_eq!(search(query)[0].field, field, "{query}");
        }
        assert!(search("急停").iter().all(|e| e.field != "exec-hotkeys"));
    }

    #[test]
    fn every_row_is_found_by_its_name_and_its_id() {
        let mut ids = HashSet::new();
        for (part, rows) in SEARCH.iter().zip(ROWS.iter()) {
            for row in rows {
                assert!(search(row.label).iter().any(|e| e.field == row.field), "{}", row.label);
            }
            let fields: HashSet<_> = rows.iter().chain([part]).map(|e| e.field).collect();
            for field in fields {
                assert!(ids.insert(field), "{field} is in two parts");
                assert_eq!(entry_of(field).unwrap().page, part.page);
            }
        }
    }
}
