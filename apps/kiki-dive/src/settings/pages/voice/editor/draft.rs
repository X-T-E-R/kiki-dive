//! What is typed into the editor, flat, and the definition it stands for.

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
};

use kiki_dive_contract::voice_hub::{
    CustomProviderKind, HttpBodySpec, HttpHeader, HttpResponseSpec, HttpSpec, HttpTlsMode, HttpTlsSpec,
    PcmSampleFormat, ScriptAudioFormat, ScriptAudioVia, ScriptInputMode, ScriptLaunch, ScriptOutputSpec, ScriptSpec,
    VoiceProviderDefinition, VoiceSlot,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A line of a list or a table, told apart from others with the same text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub key: u64,
    pub name: String,
    pub value: String,
}

impl Row {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            key: NEXT.fetch_add(1, Ordering::Relaxed),
            name: name.into(),
            value: value.into(),
        }
    }
}

fn values(rows: &[Row]) -> Vec<String> {
    rows.iter().map(|r| r.value.clone()).collect()
}

fn list(values: &[String]) -> Vec<Row> {
    values.iter().map(|v| Row::new("", v)).collect()
}

fn table(map: &BTreeMap<String, String>) -> Vec<Row> {
    map.iter().map(|(name, value)| Row::new(name, value)).collect()
}

fn map(rows: &[Row], what: &str) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    for row in rows {
        let name = row.name.trim();
        if name.is_empty() {
            if row.value.is_empty() {
                continue;
            }
            return Err(format!("{what}里有一项没有名称。"));
        }
        if map.insert(name.to_owned(), row.value.clone()).is_some() {
            return Err(format!("{what}里「{name}」重复了。"));
        }
    }
    Ok(map)
}

fn text(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// The JSON in `source`; `None` when it is empty.
///
/// # Errors
/// Where it is not JSON, in words.
pub fn json(source: &str) -> Result<Option<Value>, String> {
    if source.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(source)
        .map(Some)
        .map_err(|e| format!("JSON 解析错误：{e}"))
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

/// How sound comes back.
#[derive(Clone, Debug, PartialEq)]
pub struct Audio {
    pub format: ScriptAudioFormat,
    pub streaming: bool,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u16>,
    pub sample_format: Option<PcmSampleFormat>,
}

impl Default for Audio {
    fn default() -> Self {
        Self {
            format: ScriptAudioFormat::Wav,
            streaming: false,
            sample_rate_hz: Some(24_000),
            channels: Some(1),
            sample_format: Some(PcmSampleFormat::S16le),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScriptAnswer {
    Text,
    Json,
    Audio,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LaunchMode {
    Argv,
    Shell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BodyKind {
    Multipart,
    Json,
    Raw,
    Text,
    Form,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AnswerKind {
    Text,
    Json,
    SseText,
    Audio,
    JsonBase64Audio,
    SseBase64Audio,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Script {
    pub mode: LaunchMode,
    pub program: String,
    pub args: Vec<Row>,
    pub shell: String,
    pub shell_args: Vec<Row>,
    pub command: String,
    pub cwd: String,
    pub env: Vec<Row>,
    pub inherit_env: bool,
    pub timeout_ms: u64,
    pub input: ScriptInputMode,
    pub answer: ScriptAnswer,
    pub pointer: String,
    pub via: ScriptAudioVia,
    pub audio: Audio,
    pub idle_unload_secs: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Http {
    pub preset: Option<String>,
    pub method: String,
    pub endpoint: String,
    pub headers: Vec<Row>,
    pub model: String,
    pub voice: String,
    pub body: BodyKind,
    pub file_field: String,
    pub file_format: ScriptAudioFormat,
    pub fields: Vec<Row>,
    pub json: String,
    pub content_type: String,
    pub template: String,
    pub extra_json: String,
    pub answer: AnswerKind,
    pub pointer: String,
    pub audio_field: String,
    pub event_type: String,
    pub done_event_type: String,
    pub done_sentinel: String,
    pub audio: Audio,
    pub timeout_ms: u64,
    pub tls: HttpTlsMode,
    pub ca_pem_path: String,
    pub proxy: String,
    pub redirects: Option<u32>,
    pub idle_unload_secs: u64,
}

/// Both kinds are kept, so changing between them loses nothing; only the one
/// chosen is saved.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    pub slot: VoiceSlot,
    pub id: String,
    pub name: String,
    pub kind: CustomProviderKind,
    pub script: Script,
    pub http: Http,
}

impl Script {
    fn new(slot: VoiceSlot) -> Self {
        let speaks = slot == VoiceSlot::Tts;
        let args: &[&str] = if speaks {
            &["--stdin", "--pcm"]
        } else {
            &["--wav", "{audio_path}"]
        };
        Self {
            mode: LaunchMode::Argv,
            program: String::new(),
            args: args.iter().map(|a| Row::new("", *a)).collect(),
            shell: "cmd.exe".to_owned(),
            shell_args: list(&["/D".to_owned(), "/S".to_owned(), "/C".to_owned()]),
            command: String::new(),
            cwd: String::new(),
            env: Vec::new(),
            inherit_env: true,
            timeout_ms: 0,
            input: if speaks {
                ScriptInputMode::StdinText
            } else {
                ScriptInputMode::AudioPath
            },
            answer: if speaks {
                ScriptAnswer::Audio
            } else {
                ScriptAnswer::Text
            },
            pointer: "/text".to_owned(),
            via: ScriptAudioVia::Stdout,
            audio: Audio::default(),
            idle_unload_secs: 300,
        }
    }

    fn take(&mut self, spec: ScriptSpec) {
        match spec.launch {
            ScriptLaunch::Argv { program, args } => {
                self.mode = LaunchMode::Argv;
                self.program = program;
                self.args = list(&args);
            }
            ScriptLaunch::Shell { program, args, command } => {
                self.mode = LaunchMode::Shell;
                self.shell = program;
                self.shell_args = list(&args);
                self.command = command;
            }
        }
        self.cwd = spec.cwd.unwrap_or_default();
        self.env = table(&spec.env);
        self.inherit_env = spec.inherit_env;
        self.timeout_ms = spec.timeout_ms;
        self.input = spec.input;
        match spec.output {
            ScriptOutputSpec::Text => self.answer = ScriptAnswer::Text,
            ScriptOutputSpec::Json { pointer } => {
                self.answer = ScriptAnswer::Json;
                self.pointer = pointer;
            }
            ScriptOutputSpec::Audio {
                via,
                format,
                streaming,
                sample_rate_hz,
                channels,
                sample_format,
            } => {
                self.answer = ScriptAnswer::Audio;
                self.via = via;
                self.audio = Audio {
                    format,
                    streaming,
                    sample_rate_hz,
                    channels,
                    sample_format,
                };
            }
        }
    }

    fn spec(&self) -> Result<ScriptSpec, String> {
        let launch = match self.mode {
            LaunchMode::Argv => ScriptLaunch::Argv {
                program: text(&self.program).ok_or("请填写可执行程序。")?,
                args: values(&self.args),
            },
            LaunchMode::Shell => {
                if self.command.trim().is_empty() {
                    return Err("请填写 Shell 命令。".to_owned());
                }
                ScriptLaunch::Shell {
                    program: text(&self.shell).ok_or("请填写解释器程序。")?,
                    args: values(&self.shell_args),
                    command: self.command.clone(),
                }
            }
        };
        Ok(ScriptSpec {
            launch,
            cwd: text(&self.cwd),
            env: map(&self.env, "环境变量")?,
            inherit_env: self.inherit_env,
            timeout_ms: self.timeout_ms,
            input: self.input,
            output: match self.answer {
                ScriptAnswer::Text => ScriptOutputSpec::Text,
                ScriptAnswer::Json => ScriptOutputSpec::Json {
                    pointer: self.pointer.trim().to_owned(),
                },
                ScriptAnswer::Audio => ScriptOutputSpec::Audio {
                    via: self.via,
                    format: self.audio.format,
                    streaming: self.audio.streaming,
                    sample_rate_hz: self.audio.sample_rate_hz,
                    channels: self.audio.channels,
                    sample_format: self.audio.sample_format,
                },
            },
        })
    }
}

impl Http {
    fn new(slot: VoiceSlot) -> Self {
        let speaks = slot == VoiceSlot::Tts;
        Self {
            preset: None,
            method: "POST".to_owned(),
            endpoint: String::new(),
            headers: vec![Row::new("Authorization", "")],
            model: String::new(),
            voice: String::new(),
            body: if speaks { BodyKind::Json } else { BodyKind::Multipart },
            file_field: "file".to_owned(),
            file_format: ScriptAudioFormat::Wav,
            fields: Vec::new(),
            json: if speaks {
                "{\n  \"input\": \"{text}\",\n  \"voice\": \"{voice}\"\n}".to_owned()
            } else {
                String::new()
            },
            content_type: String::new(),
            template: if speaks { "{text}".to_owned() } else { String::new() },
            extra_json: String::new(),
            answer: if speaks { AnswerKind::Audio } else { AnswerKind::Json },
            pointer: "/text".to_owned(),
            audio_field: "/audio".to_owned(),
            event_type: String::new(),
            done_event_type: String::new(),
            done_sentinel: "[DONE]".to_owned(),
            audio: Audio::default(),
            timeout_ms: 0,
            tls: HttpTlsMode::System,
            ca_pem_path: String::new(),
            proxy: String::new(),
            redirects: Some(5),
            idle_unload_secs: 0,
        }
    }

    fn take(&mut self, spec: HttpSpec) {
        self.preset = spec.preset;
        self.method = spec.method;
        self.endpoint = spec.endpoint;
        self.headers = spec.headers.iter().map(|h| Row::new(&h.name, &h.value)).collect();
        self.model = spec.model.unwrap_or_default();
        self.voice = spec.voice.unwrap_or_default();
        match spec.body {
            HttpBodySpec::Multipart {
                file_field,
                file_format,
                fields,
            } => {
                self.body = BodyKind::Multipart;
                self.file_field = file_field;
                self.file_format = file_format;
                self.fields = table(&fields);
            }
            HttpBodySpec::Json { template } => {
                self.body = BodyKind::Json;
                self.json = pretty(&template);
            }
            HttpBodySpec::Raw { content_type, template } => {
                self.body = BodyKind::Raw;
                self.content_type = content_type.unwrap_or_default();
                self.template = template;
            }
            HttpBodySpec::Text { content_type, template } => {
                self.body = BodyKind::Text;
                self.content_type = content_type.unwrap_or_default();
                self.template = template;
            }
            HttpBodySpec::Form { fields } => {
                self.body = BodyKind::Form;
                self.fields = table(&fields);
            }
        }
        self.extra_json = spec.extra_json.as_ref().map(pretty).unwrap_or_default();
        self.take_answer(spec.response);
        self.timeout_ms = spec.timeout_ms;
        self.tls = spec.tls.mode;
        self.ca_pem_path = spec.tls.ca_pem_path.unwrap_or_default();
        self.proxy = spec.proxy.unwrap_or_default();
        self.redirects = spec.redirects;
    }

    fn take_answer(&mut self, response: HttpResponseSpec) {
        match response {
            HttpResponseSpec::Text => self.answer = AnswerKind::Text,
            HttpResponseSpec::Json { pointer } => {
                self.answer = AnswerKind::Json;
                self.pointer = pointer;
            }
            HttpResponseSpec::SseText { pointer, done_sentinel } => {
                self.answer = AnswerKind::SseText;
                self.pointer = pointer.unwrap_or_default();
                self.done_sentinel = done_sentinel.unwrap_or_default();
            }
            HttpResponseSpec::Audio {
                format,
                streaming,
                sample_rate_hz,
                channels,
                sample_format,
            } => {
                self.answer = AnswerKind::Audio;
                self.audio = Audio {
                    format,
                    streaming,
                    sample_rate_hz,
                    channels,
                    sample_format,
                };
            }
            HttpResponseSpec::JsonBase64Audio {
                pointer,
                format,
                sample_rate_hz,
                channels,
                sample_format,
            } => {
                self.answer = AnswerKind::JsonBase64Audio;
                self.pointer = pointer;
                self.audio = Audio {
                    format,
                    streaming: false,
                    sample_rate_hz,
                    channels,
                    sample_format,
                };
            }
            HttpResponseSpec::SseBase64Audio {
                audio_field,
                event_type,
                done_event_type,
                done_sentinel,
                format,
                sample_rate_hz,
                channels,
                sample_format,
            } => {
                self.answer = AnswerKind::SseBase64Audio;
                self.audio_field = audio_field;
                self.event_type = event_type.unwrap_or_default();
                self.done_event_type = done_event_type.unwrap_or_default();
                self.done_sentinel = done_sentinel.unwrap_or_default();
                self.audio = Audio {
                    format,
                    streaming: false,
                    sample_rate_hz,
                    channels,
                    sample_format,
                };
            }
        }
    }

    fn spec(&self) -> Result<HttpSpec, String> {
        let headers = self
            .headers
            .iter()
            // The one that is there to be filled in need not be.
            .filter(|h| !h.value.is_empty())
            .map(|h| match text(&h.name) {
                Some(name) => Ok(HttpHeader {
                    name,
                    value: h.value.clone(),
                }),
                None => Err("请求头里有一项没有名称。".to_owned()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        if self.tls == HttpTlsMode::CustomCa && self.ca_pem_path.trim().is_empty() {
            return Err("请填写 CA PEM 文件路径。".to_owned());
        }
        Ok(HttpSpec {
            preset: self.preset.clone(),
            method: text(&self.method).ok_or("请填写请求方法。")?,
            endpoint: text(&self.endpoint).ok_or("请填写完整请求地址。")?,
            headers,
            model: text(&self.model),
            voice: text(&self.voice),
            body: match self.body {
                BodyKind::Multipart => HttpBodySpec::Multipart {
                    file_field: text(&self.file_field).ok_or("请填写文件字段名。")?,
                    file_format: self.file_format,
                    fields: map(&self.fields, "表单字段")?,
                },
                BodyKind::Json => HttpBodySpec::Json {
                    template: json(&self.json)?.ok_or("请填写 JSON 请求体模板。")?,
                },
                BodyKind::Raw => HttpBodySpec::Raw {
                    content_type: text(&self.content_type),
                    template: self.template.clone(),
                },
                BodyKind::Text => HttpBodySpec::Text {
                    content_type: text(&self.content_type),
                    template: self.template.clone(),
                },
                BodyKind::Form => HttpBodySpec::Form {
                    fields: map(&self.fields, "表单字段")?,
                },
            },
            extra_json: json(&self.extra_json)?,
            response: self.response(),
            timeout_ms: self.timeout_ms,
            tls: HttpTlsSpec {
                mode: self.tls,
                ca_pem_path: text(&self.ca_pem_path),
            },
            proxy: text(&self.proxy),
            redirects: self.redirects,
        })
    }

    fn response(&self) -> HttpResponseSpec {
        let audio = &self.audio;
        let pointer = self.pointer.trim().to_owned();
        match self.answer {
            AnswerKind::Text => HttpResponseSpec::Text,
            AnswerKind::Json => HttpResponseSpec::Json { pointer },
            AnswerKind::SseText => HttpResponseSpec::SseText {
                pointer: text(&self.pointer),
                done_sentinel: text(&self.done_sentinel),
            },
            AnswerKind::Audio => HttpResponseSpec::Audio {
                format: audio.format,
                streaming: audio.streaming,
                sample_rate_hz: audio.sample_rate_hz,
                channels: audio.channels,
                sample_format: audio.sample_format,
            },
            AnswerKind::JsonBase64Audio => HttpResponseSpec::JsonBase64Audio {
                pointer,
                format: audio.format,
                sample_rate_hz: audio.sample_rate_hz,
                channels: audio.channels,
                sample_format: audio.sample_format,
            },
            AnswerKind::SseBase64Audio => HttpResponseSpec::SseBase64Audio {
                audio_field: self.audio_field.trim().to_owned(),
                event_type: text(&self.event_type),
                done_event_type: text(&self.done_event_type),
                done_sentinel: text(&self.done_sentinel),
                format: audio.format,
                sample_rate_hz: audio.sample_rate_hz,
                channels: audio.channels,
                sample_format: audio.sample_format,
            },
        }
    }
}

impl Draft {
    pub fn new(slot: VoiceSlot, kind: CustomProviderKind) -> Self {
        let script = kind == CustomProviderKind::Script;
        let name = match (slot == VoiceSlot::Tts, script) {
            (true, true) => "自定义播报脚本",
            (true, false) => "自定义播报接口",
            (false, true) => "自定义识别脚本",
            (false, false) => "自定义识别接口",
        };
        Self {
            slot,
            id: String::new(),
            name: name.to_owned(),
            kind,
            script: Script::new(slot),
            http: Http::new(slot),
        }
    }

    pub fn of(definition: VoiceProviderDefinition) -> Self {
        let mut draft = Self::new(definition.slot, definition.kind);
        draft.id = definition.id;
        draft.name = definition.name;
        if let Some(spec) = definition.script {
            draft.script.take(spec);
        }
        if let Some(spec) = definition.http {
            draft.http.take(spec);
        }
        match definition.kind {
            CustomProviderKind::Script => {
                draft.script.idle_unload_secs = definition.idle_unload_secs;
            }
            CustomProviderKind::Http => draft.http.idle_unload_secs = definition.idle_unload_secs,
        }
        draft
    }

    /// The definition it stands for.
    ///
    /// # Errors
    /// What is missing or wrong, in words.
    pub fn definition(&self) -> Result<VoiceProviderDefinition, String> {
        let script = self.kind == CustomProviderKind::Script;
        Ok(VoiceProviderDefinition {
            id: self.id.trim().to_owned(),
            name: text(&self.name).ok_or("请填写配置名称。")?,
            slot: self.slot,
            kind: self.kind,
            script: script.then(|| self.script.spec()).transpose()?,
            http: (!script).then(|| self.http.spec()).transpose()?,
            idle_unload_secs: if script {
                self.script.idle_unload_secs
            } else {
                self.http.idle_unload_secs
            },
        })
    }

    /// Whether `other` says the same.
    pub fn same(&self, other: &Draft) -> bool {
        self.plain() == other.plain()
    }

    /// Without what tells equal lines apart.
    fn plain(&self) -> Draft {
        let mut plain = self.clone();
        for rows in [
            &mut plain.script.args,
            &mut plain.script.shell_args,
            &mut plain.script.env,
            &mut plain.http.headers,
            &mut plain.http.fields,
        ] {
            for row in rows {
                row.key = 0;
            }
        }
        plain
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn read(value: Value) -> VoiceProviderDefinition {
        serde_json::from_value(value).expect("a definition")
    }

    fn unchanged(value: Value) {
        let definition = read(value);
        assert_eq!(Draft::of(definition.clone()).definition(), Ok(definition));
    }

    #[test]
    fn a_saved_script_comes_back_as_it_was() {
        unchanged(json!({
            "id": "s", "name": "脚本", "slot": "tts", "kind": "script", "idleUnloadSecs": 30,
            "script": {
                "launch": {"mode": "shell", "program": "pwsh", "args": ["-Command", ""],
                           "command": "  say $env:KIKI_TEXT | out"},
                "cwd": "D:/声音", "env": {"API_KEY": "k", "A": ""}, "inheritEnv": false,
                "timeoutMs": "9007199254740993", "input": "textArg",
                "output": {"kind": "audio", "via": "outputPath", "format": "pcm",
                           "streaming": true, "sampleRateHz": 22050, "sampleFormat": "f32le"}
            }
        }));
        unchanged(json!({
            "id": "a", "name": "识别", "slot": "asr", "kind": "script", "idleUnloadSecs": 0,
            "script": {
                "launch": {"mode": "argv", "program": "C:/Program Files/识别.exe",
                           "args": ["", "a b", "{audio_path}"]},
                "env": {}, "inheritEnv": true, "timeoutMs": "0", "input": "stdinPcm",
                "output": {"kind": "json", "pointer": "/a/0"}
            }
        }));
    }

    #[test]
    fn a_saved_service_comes_back_as_it_was() {
        let http = |body: Value, response: Value| {
            unchanged(json!({
                "id": "h", "name": "接口", "slot": "tts", "kind": "http", "idleUnloadSecs": 0,
                "http": {
                    "preset": "p", "method": "PUT", "endpoint": "http://127.0.0.1:9/x",
                    "headers": [{"name": "A", "value": "1"}, {"name": "A", "value": "2"}],
                    "model": "m", "voice": "v", "body": body, "extraJson": {"n": [1, null]},
                    "response": response, "timeoutMs": "1500",
                    "tls": {"mode": "customCa", "caPemPath": "/ca.pem"},
                    "proxy": "http://127.0.0.1:1", "redirects": 0
                }
            }));
        };
        http(
            json!({"kind": "json", "template": {"input": "{text}", "n": 1.5}}),
            json!({"kind": "sseBase64Audio", "audioField": "/d", "eventType": "e",
                   "doneEventType": "f", "doneSentinel": "g", "format": "auto"}),
        );
        http(
            json!({"kind": "multipart", "fileField": "f", "fileFormat": "pcm",
                   "fields": {"k": "v"}}),
            json!({"kind": "sseText"}),
        );
        http(
            json!({"kind": "raw", "contentType": "x/y", "template": " {text} "}),
            json!({"kind": "jsonBase64Audio", "pointer": "/a", "format": "wav", "channels": 2}),
        );
        http(json!({"kind": "form", "fields": {}}), json!({"kind": "text"}));
        http(
            json!({"kind": "text", "template": "t"}),
            json!({"kind": "audio", "format": "pcm", "streaming": true, "sampleRateHz": 16000}),
        );
    }

    #[test]
    fn what_is_missing_is_named() {
        let mut draft = Draft::new(VoiceSlot::Tts, CustomProviderKind::Http);
        assert_eq!(draft.definition(), Err("请填写完整请求地址。".to_owned()));
        draft.http.endpoint = "http://127.0.0.1:9".to_owned();
        draft.http.json = "{".to_owned();
        assert!(draft.definition().unwrap_err().starts_with("JSON 解析错误："));
        draft.http.json = "{}".to_owned();
        draft.http.headers.push(Row::new(" ", "x"));
        assert!(draft.definition().unwrap_err().contains("没有名称"));
        draft.http.headers.pop();
        // An Authorization left empty is not sent.
        assert_eq!(draft.definition().unwrap().http.unwrap().headers, []);
    }

    #[test]
    fn drafts_are_compared_by_what_they_say() {
        let kind = CustomProviderKind::Script;
        let (a, mut b) = (Draft::new(VoiceSlot::Asr, kind), Draft::new(VoiceSlot::Asr, kind));
        assert!(a.same(&b));
        b.script.args.push(Row::new("", ""));
        assert!(!a.same(&b));
    }
}
