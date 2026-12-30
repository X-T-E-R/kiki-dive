//! The forms of a script and of a web service.

use kiki_dive_contract::voice_hub::{HttpTlsMode, VoiceSlot};
use nsh_core::prelude::*;

use super::{
    Editor,
    draft::{AnswerKind, BodyKind, LaunchMode, Row, ScriptAnswer},
    fields::{Count, arguments, block, count, fold, line, part, path, pick, switch, table, words},
};
use crate::ui::{ButtonTone, button};

const TIMEOUT: Count = Count {
    unit: "ms",
    step: 1_000.0,
    max: 86_400_000.0,
    zero: Some(("不限", 30_000.0)),
};
const IDLE: Count = Count {
    unit: "秒",
    step: 60.0,
    max: 86_400.0,
    zero: Some(("不自动卸载", 300.0)),
};
const AUDIO_FORMATS: &[(&str, &str)] = &[("wav", "WAV"), ("pcm", "裸 PCM"), ("auto", "自动探测")];

/// Interpreters, with the arguments that have each take a command.
const SHELLS: [(&str, &str, &[&str]); 4] = [
    ("cmd", "cmd.exe", &["/D", "/S", "/C"]),
    ("PowerShell", "powershell.exe", &["-NoProfile", "-Command"]),
    ("pwsh", "pwsh", &["-NoProfile", "-Command"]),
    ("bash", "bash", &["-c"]),
];

fn form() -> View {
    view().gap(px(12.0))
}

pub fn script(editor: Editor) -> impl IntoElement {
    let speaks = editor.slot == VoiceSlot::Tts;
    let mode = computed(move || editor.draft.with(|d| d.script.mode));
    let answer = computed(move || editor.draft.with(|d| d.script.answer));
    form()
        .child(pick(
            editor,
            "启动方式",
            &[("argv", "独立参数"), ("shell", "Shell 解释器")],
            part!(script.mode),
        ))
        .child(
            when(
                move || mode.get() == LaunchMode::Argv,
                move || {
                    form()
                        .child(path(
                            editor,
                            "可执行程序或解释器",
                            "python",
                            false,
                            part!(script.program),
                        ))
                        .child(arguments(editor, "参数", part!(script.args)))
                },
            )
            .otherwise(move || {
                form()
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(6.0))
                            .children(SHELLS.map(|(name, program, args)| {
                                button()
                                    .label(name)
                                    .small(true)
                                    .tone(ButtonTone::Secondary)
                                    .on_press(move || {
                                        editor.edit(|d| {
                                            d.script.shell = program.to_owned();
                                            d.script.shell_args = args.iter().map(|a| Row::new("", *a)).collect();
                                        });
                                    })
                            })),
                    )
                    .child(words(editor, "解释器程序", "cmd.exe", part!(script.shell)))
                    .child(arguments(editor, "解释器参数", part!(script.shell_args)))
                    .child(block(editor, "Shell 命令", "", 3, false, part!(script.command)))
            }),
        )
        .child(pick(
            editor,
            "输入传递方式",
            if speaks {
                &[("stdinText", "stdin 文本"), ("textArg", "参数占位符 {text}")]
            } else {
                &[
                    ("audioPath", "临时 WAV 路径 {audio_path}"),
                    ("stdinWav", "stdin WAV"),
                    ("stdinPcm", "stdin 裸 PCM"),
                ]
            },
            part!(script.input),
        ))
        .child(speaks.then(|| {
            form()
                .child(pick(
                    editor,
                    "音频输出",
                    &[("stdout", "stdout"), ("outputPath", "文件 {output_path}")],
                    part!(script.via),
                ))
                .child(pick(editor, "音频格式", AUDIO_FORMATS, part!(script.audio.format)))
                .child(switch(editor, "边生成边播放", part!(script.audio.streaming)))
                .child(when(
                    move || {
                        editor
                            .draft
                            .with(|d| d.script.audio.format != kiki_dive_contract::voice_hub::ScriptAudioFormat::Wav)
                    },
                    move || {
                        pcm(
                            editor,
                            |d| d.script.audio.sample_rate_hz,
                            |d, hz| d.script.audio.sample_rate_hz = Some(hz),
                            |d| d.script.audio.channels,
                            |d, n| d.script.audio.channels = Some(n),
                            part!(script.audio.sample_format),
                        )
                    },
                ))
        }))
        .child((!speaks).then(|| {
            form()
                .child(pick(
                    editor,
                    "识别结果",
                    &[("text", "stdout 纯文本"), ("json", "stdout JSON")],
                    part!(script.answer),
                ))
                .child(when(
                    move || answer.get() == ScriptAnswer::Json,
                    move || words(editor, "JSON Pointer", "/text", part!(script.pointer)),
                ))
        }))
        .child(fold("高级参数", move || {
            form()
                .child(path(editor, "工作目录", "", true, part!(script.cwd)))
                .child(switch(editor, "继承父进程环境变量", part!(script.inherit_env)))
                .child(table(editor, "环境变量", "添加环境变量", part!(script.env)))
                .child(
                    line()
                        .child(count(
                            editor,
                            "执行超时",
                            TIMEOUT,
                            |d| d.script.timeout_ms,
                            |d, ms| d.script.timeout_ms = ms,
                        ))
                        .child(count(
                            editor,
                            "闲置自动卸载",
                            IDLE,
                            |d| d.script.idle_unload_secs,
                            |d, secs| d.script.idle_unload_secs = secs,
                        )),
                )
        }))
}

type Of<T> = fn(&super::draft::Draft) -> T;
type Set<T> = fn(&mut super::draft::Draft, T);

/// What sound without a header of its own is.
fn pcm(
    editor: Editor,
    rate: Of<Option<u32>>,
    set_rate: Set<u32>,
    channels: Of<Option<u16>>,
    set_channels: Set<u16>,
    format: super::fields::Part<Option<kiki_dive_contract::voice_hub::PcmSampleFormat>>,
) -> impl IntoElement {
    use super::super::service::labelled;
    use crate::ui::number_field;
    let rate = computed(move || editor.draft.with(rate));
    let channels = computed(move || editor.draft.with(channels));
    form()
        .child(
            line()
                .child(labelled(
                    "采样率",
                    view().items_start().child(
                        number_field()
                            .label("采样率")
                            .unit("Hz")
                            .step(1_000.0)
                            .min(8_000.0)
                            .max(192_000.0)
                            .value(move || f64::from(rate.get().unwrap_or(24_000)))
                            .on_change(move |hz: &f64| {
                                let hz = *hz as u32;
                                editor.edit(|d| set_rate(d, hz));
                            }),
                    ),
                ))
                .child(labelled(
                    "声道数",
                    view().items_start().child(
                        number_field()
                            .label("声道数")
                            .min(1.0)
                            .max(8.0)
                            .value(move || f64::from(channels.get().unwrap_or(1)))
                            .on_change(move |n: &f64| {
                                let n = *n as u16;
                                editor.edit(|d| set_channels(d, n));
                            }),
                    ),
                )),
        )
        .child(pick(
            editor,
            "样本格式",
            &[("s16le", "s16le"), ("f32le", "f32le")],
            format,
        ))
}

pub fn http(editor: Editor) -> impl IntoElement {
    let speaks = editor.slot == VoiceSlot::Tts;
    form()
        .child(words(
            editor,
            "完整请求地址",
            if speaks {
                "https://api.example.com/v1/audio/speech"
            } else {
                "https://api.example.com/v1/audio/transcriptions"
            },
            part!(http.endpoint),
        ))
        .child(table(editor, "请求头", "添加请求头", part!(http.headers)))
        .child(
            line()
                .child(words(editor, "模型 {model}", "", part!(http.model)))
                .child(speaks.then(|| words(editor, "音色 {voice}", "", part!(http.voice)))),
        )
        .child(pick(
            editor,
            "请求体格式",
            if speaks {
                &[
                    ("json", "JSON"),
                    ("form", "表单"),
                    ("text", "文本"),
                    ("raw", "原始正文"),
                ]
            } else {
                &[
                    ("multipart", "文件上传（multipart）"),
                    ("raw", "音频正文"),
                    ("json", "JSON"),
                    ("form", "表单"),
                ]
            },
            part!(http.body),
        ))
        .child(request_body(editor))
        .child(pick(
            editor,
            "响应格式",
            if speaks {
                &[
                    ("audio", "音频"),
                    ("jsonBase64Audio", "JSON 内 Base64 音频"),
                    ("sseBase64Audio", "SSE 内 Base64 音频"),
                ]
            } else {
                &[("json", "JSON"), ("text", "纯文本"), ("sseText", "SSE 文本")]
            },
            part!(http.answer),
        ))
        .child(response(editor))
        .child(fold("高级参数", move || more(editor)))
}

fn request_body(editor: Editor) -> impl IntoElement {
    let body = computed(move || editor.draft.with(|d| d.http.body));
    dynamic(move || match body.get() {
        BodyKind::Json => form().child(block(editor, "JSON 请求体模板", "", 5, true, part!(http.json))),
        BodyKind::Multipart => form()
            .child(words(editor, "文件字段名", "file", part!(http.file_field)))
            .child(pick(editor, "上传格式", AUDIO_FORMATS, part!(http.file_format)))
            .child(table(editor, "表单字段", "添加表单字段", part!(http.fields))),
        BodyKind::Form => form().child(table(editor, "表单字段", "添加表单字段", part!(http.fields))),
        BodyKind::Raw | BodyKind::Text => form()
            .child(words(
                editor,
                "Content-Type",
                if body.get_untracked() == BodyKind::Text {
                    "text/plain; charset=utf-8"
                } else {
                    "application/octet-stream"
                },
                part!(http.content_type),
            ))
            .child(block(editor, "正文模板", "{text}", 3, false, part!(http.template))),
    })
}

fn response(editor: Editor) -> impl IntoElement {
    let answer = computed(move || editor.draft.with(|d| d.http.answer));
    let compressed = computed(move || {
        editor
            .draft
            .with(|d| d.http.audio.format == kiki_dive_contract::voice_hub::ScriptAudioFormat::Wav)
    });
    let sound = move || {
        form()
            .child(pick(editor, "返回音频格式", AUDIO_FORMATS, part!(http.audio.format)))
            .child(when(
                move || !compressed.get(),
                move || {
                    pcm(
                        editor,
                        |d| d.http.audio.sample_rate_hz,
                        |d, hz| d.http.audio.sample_rate_hz = Some(hz),
                        |d| d.http.audio.channels,
                        |d, n| d.http.audio.channels = Some(n),
                        part!(http.audio.sample_format),
                    )
                },
            ))
    };
    let pointer = move || words(editor, "JSON Pointer", "/text", part!(http.pointer));
    let sentinel = move || words(editor, "结束哨兵", "[DONE]", part!(http.done_sentinel));
    dynamic(move || match answer.get() {
        AnswerKind::Text => form(),
        AnswerKind::Json => form().child(pointer()),
        AnswerKind::SseText => form().child(line().child(pointer()).child(sentinel())),
        AnswerKind::Audio => sound().child(switch(editor, "边收边播", part!(http.audio.streaming))),
        AnswerKind::JsonBase64Audio => form().child(pointer()).child(sound()),
        AnswerKind::SseBase64Audio => form()
            .child(
                line()
                    .child(words(editor, "音频字段", "/audio", part!(http.audio_field)))
                    .child(words(editor, "事件类型", "", part!(http.event_type)))
                    .child(words(editor, "结束事件类型", "", part!(http.done_event_type)))
                    .child(sentinel()),
            )
            .child(sound()),
    })
}

fn more(editor: Editor) -> impl IntoElement {
    let tls = computed(move || editor.draft.with(|d| d.http.tls));
    form()
        .child(
            line()
                .child(words(editor, "请求方法", "POST", part!(http.method)))
                .child(words(editor, "代理地址", "http://127.0.0.1:7890", part!(http.proxy))),
        )
        .child(block(editor, "额外 JSON 覆盖字段", "", 3, true, part!(http.extra_json)))
        .child(pick(
            editor,
            "TLS 证书",
            &[
                ("system", "系统信任"),
                ("customCa", "自定义 CA"),
                ("insecure", "允许自签证书"),
            ],
            part!(http.tls),
        ))
        .child(when(
            move || tls.get() == HttpTlsMode::CustomCa,
            move || path(editor, "CA PEM 文件", "", false, part!(http.ca_pem_path)),
        ))
        .child(
            line()
                .child(count(
                    editor,
                    "请求超时",
                    TIMEOUT,
                    |d| d.http.timeout_ms,
                    |d, ms| d.http.timeout_ms = ms,
                ))
                .child(count(
                    editor,
                    "最大重定向次数",
                    Count {
                        unit: "次",
                        step: 1.0,
                        max: 50.0,
                        zero: Some(("不跟随", 5.0)),
                    },
                    |d| u64::from(d.http.redirects.unwrap_or(5)),
                    |d, n| d.http.redirects = u32::try_from(n).ok(),
                ))
                .child(count(
                    editor,
                    "闲置自动卸载",
                    IDLE,
                    |d| d.http.idle_unload_secs,
                    |d, secs| d.http.idle_unload_secs = secs,
                )),
        )
}
