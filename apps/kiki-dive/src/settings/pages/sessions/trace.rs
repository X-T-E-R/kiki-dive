//! A conversation as the timeline reads it: what was said, and between that
//! the steps taken, in groups.

use std::{
    collections::{HashMap, HashSet},
    ops::Deref,
    sync::Arc,
};

use kiki_desktop_core::session_trace::{
    ClickPointOverlay, ContextInjectionItem, NoticeLevel, SessionTraceDetail, ToolCallStatus, TraceBlock,
    TraceMediaRef, TraceTokenUsage,
};
use nsh_core::prelude::SharedString;
use serde_json::Value;

use super::format;

/// The longest text shown of one value. A copy takes all of it.
const LONGEST: usize = 20_000;

/// Compared by address first: rows are compared on every change of the list
/// they are in.
#[derive(Debug)]
pub struct Shared<T>(Arc<T>);

impl<T> Shared<T> {
    pub fn new(value: T) -> Self {
        Shared(Arc::new(value))
    }
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Shared(self.0.clone())
    }
}

impl<T: PartialEq> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl<T> Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Trace {
    pub context: Option<Shared<Context>>,
    pub items: Vec<Item>,
    /// Every screenshot, in the order of the timeline.
    pub shots: Vec<Shared<Shot>>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    User(Shared<Message>),
    Reply(Shared<Reply>),
    Group(Shared<Group>),
    Notice(Shared<Notice>),
}

/// What the model was given before the first message.
#[derive(Clone, Debug, PartialEq)]
pub struct Context {
    pub summary: SharedString,
    pub captured: bool,
    pub truncated: bool,
    pub prompt: Option<SharedString>,
    pub tools: Vec<ToolInfo>,
    pub observation: Option<SharedString>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolInfo {
    pub name: SharedString,
    pub side_effect: SharedString,
    pub description: SharedString,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub id: SharedString,
    pub at: i64,
    pub text: SharedString,
    pub observation: Option<SharedString>,
    pub shots: Vec<Shared<Shot>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reply {
    pub id: SharedString,
    pub text: SharedString,
    /// Model, tokens and time.
    pub facts: SharedString,
    /// Why it ended, when not because it was done.
    pub note: Option<SharedString>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub id: SharedString,
    pub level: NoticeLevel,
    pub title: SharedString,
    pub detail: Option<SharedString>,
}

/// The steps between two messages.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub id: SharedString,
    pub summary: SharedString,
    pub failed: Option<SharedString>,
    pub running: bool,
    pub tokens: Option<SharedString>,
    pub duration: Option<SharedString>,
    pub steps: Vec<Shared<Step>>,
    pub shots: Vec<Shared<Shot>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub id: SharedString,
    pub kind: StepKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum StepKind {
    Thinking {
        summary: SharedString,
        text: SharedString,
        tokens: Option<SharedString>,
        duration: Option<SharedString>,
        truncated: bool,
    },
    Tool(Tool),
    Frame(Shared<Shot>),
    /// A turn of the model that only called tools.
    Turn(SharedString),
    /// What the context gained on the way.
    Context {
        title: SharedString,
        summary: SharedString,
        truncated: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tool {
    pub title: SharedString,
    /// Tells its icon. Not for the user.
    pub name: SharedString,
    /// What came of it, or why it failed.
    pub result: Option<SharedString>,
    pub status: ToolCallStatus,
    pub duration: Option<SharedString>,
    /// The tokens and time of the turn that called it.
    pub turn: Option<SharedString>,
    pub decision: Option<SharedString>,
    pub arguments: Option<SharedString>,
    pub output: Option<SharedString>,
    pub shots: Vec<Shared<Shot>>,
}

/// Which side of an action a screenshot is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Before,
    After,
    Neither,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Shot {
    /// One place in the timeline; a picture may be in several.
    pub key: SharedString,
    pub media: SharedString,
    pub role: Role,
    pub name: SharedString,
    /// Pixels; 0 when not recorded.
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    /// Where the action pressed.
    pub marks: Vec<Mark>,
    /// Why there is no file.
    pub missing: Option<SharedString>,
}

impl Shot {
    /// Width × height · size.
    pub fn facts(&self, width: u32, height: u32, bytes: u64) -> SharedString {
        let mut facts = Vec::new();
        if width > 0 && height > 0 {
            facts.push(format!("{width}×{height}"));
        }
        if bytes > 0 {
            facts.push(format::bytes(bytes));
        }
        facts.join(" · ").into()
    }
}

/// A place an action pressed, as fractions of the picture.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub step: usize,
    pub label: SharedString,
    pub x: f32,
    pub y: f32,
    /// Where a drag ended.
    pub to: Option<(f32, f32)>,
}

/// One line of the timeline. The steps of an open group are lines of their
/// own: there may be hundreds.
#[derive(Clone, Debug, PartialEq)]
pub enum Line {
    Context(Shared<Context>),
    User(Shared<Message>),
    Reply(Shared<Reply>),
    Notice(Shared<Notice>),
    Group(Shared<Group>),
    Step(Shared<Step>),
}

pub const CONTEXT: &str = "context";

impl Line {
    pub fn key(&self) -> SharedString {
        match self {
            Line::Context(_) => CONTEXT.into(),
            Line::User(m) => m.id.clone(),
            Line::Reply(r) => r.id.clone(),
            Line::Notice(n) => n.id.clone(),
            Line::Group(g) => g.id.clone(),
            Line::Step(s) => s.id.clone(),
        }
    }
}

impl Trace {
    pub fn lines(&self, open: &HashSet<SharedString>) -> Vec<Line> {
        let mut lines = Vec::with_capacity(self.items.len() + 1);
        lines.extend(self.context.clone().map(Line::Context));
        for item in &self.items {
            match item {
                Item::User(m) => lines.push(Line::User(m.clone())),
                Item::Reply(r) => lines.push(Line::Reply(r.clone())),
                Item::Notice(n) => lines.push(Line::Notice(n.clone())),
                Item::Group(g) => {
                    lines.push(Line::Group(g.clone()));
                    if open.contains(&g.id) {
                        lines.extend(g.steps.iter().cloned().map(Line::Step));
                    }
                }
            }
        }
        lines
    }

    pub fn groups(&self) -> impl Iterator<Item = &SharedString> {
        self.items.iter().filter_map(|item| match item {
            Item::Group(g) => Some(&g.id),
            _ => None,
        })
    }
}

impl From<SessionTraceDetail> for Trace {
    fn from(detail: SessionTraceDetail) -> Self {
        let context = detail
            .context_injections
            .iter()
            .find(|c| c.is_initial_context)
            .or(detail.context_injections.first());
        let first = context.map(|c| c.index);
        let mut items = Vec::new();
        let mut steps = Vec::new();
        for block in detail.timeline {
            match block {
                TraceBlock::ContextInjection { injection_index, .. } if Some(injection_index) == first => {}
                TraceBlock::ContextInjection { .. }
                | TraceBlock::Thinking { .. }
                | TraceBlock::ToolCall { .. }
                | TraceBlock::VisionFrame { .. } => steps.push(block),
                TraceBlock::AssistantMessage {
                    ref text,
                    has_tool_calls: true,
                    ..
                } if text.trim().is_empty() => steps.push(block),
                said => {
                    items.extend(group(std::mem::take(&mut steps)));
                    items.extend(said_item(said));
                }
            }
        }
        items.extend(group(steps));

        let mut shots = Vec::new();
        let mut seen = HashSet::new();
        for item in &items {
            let of = match item {
                Item::User(m) => &m.shots,
                Item::Group(g) => &g.shots,
                _ => continue,
            };
            shots.extend(of.iter().filter(|s| seen.insert(s.key.clone())).cloned());
        }
        Trace {
            context: context.map(|c| Shared::new(initial(c))),
            items,
            shots,
        }
    }
}

fn some_text(text: Option<String>) -> Option<SharedString> {
    text.filter(|t| !t.trim().is_empty()).map(Into::into)
}

/// The start of `text`, and whether that is not all of it.
pub fn clip(text: &SharedString) -> (SharedString, bool) {
    match text.char_indices().nth(LONGEST) {
        Some((end, _)) => (SharedString::from(text[..end].to_owned()), true),
        None => (text.clone(), false),
    }
}

/// A value as the user reads it: a string as it is, anything else as JSON.
fn readable(value: &Value) -> Option<SharedString> {
    let text = match value {
        Value::Null => return None,
        Value::String(text) => text.clone(),
        Value::Object(map) if map.is_empty() => return None,
        Value::Array(items) if items.is_empty() => return None,
        value => serde_json::to_string_pretty(value).unwrap_or_default(),
    };
    some_text(Some(text))
}

fn initial(c: &ContextInjectionItem) -> Context {
    let digest = c.instructions_digest.as_deref().map(|digest| {
        let digest = digest.rsplit(':').next().unwrap_or(digest);
        format!("指纹 {}", digest.chars().take(8).collect::<String>())
    });
    let summary = [
        c.model.clone().filter(|m| !m.is_empty()),
        (!c.tools.is_empty()).then(|| format!("{} 个工具", c.tools.len())),
        digest,
    ];
    Context {
        summary: summary.into_iter().flatten().collect::<Vec<_>>().join(" · ").into(),
        captured: c.body_captured,
        truncated: c.truncated,
        prompt: some_text(c.system_prompt.clone()),
        tools: c
            .tools
            .iter()
            .map(|tool| ToolInfo {
                name: tool.name.clone().into(),
                side_effect: tool.side_effect.clone().unwrap_or_default().into(),
                description: tool.description.clone().into(),
            })
            .collect(),
        observation: c.initial_observation.as_ref().and_then(readable),
    }
}

fn tokens(usage: &TraceTokenUsage) -> Option<String> {
    let parts: Vec<_> = [
        ("入", usage.input_tokens),
        ("缓存", usage.cached_tokens),
        ("思考", usage.reasoning_tokens),
        ("出", usage.output_tokens),
    ]
    .into_iter()
    .filter(|(_, n)| *n > 0)
    .map(|(name, n)| format!("{name} {}", format::count(n)))
    .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// What was said, or a notice.
fn said_item(block: TraceBlock) -> Option<Item> {
    Some(match block {
        TraceBlock::UserMessage {
            id,
            timestamp_ms,
            text,
            initial_observation_summary,
            images,
            ..
        } => Item::User(Shared::new(Message {
            at: i64::try_from(timestamp_ms).unwrap_or(0),
            text: text.trim().to_owned().into(),
            observation: some_text(initial_observation_summary),
            shots: images
                .into_iter()
                .map(|m| Shared::new(shot(&id, m, Role::Neither, Vec::new())))
                .collect(),
            id: id.into(),
        })),
        TraceBlock::AssistantMessage {
            id,
            text,
            model,
            finish_note,
            usage,
            elapsed_ms,
            duration_ms,
            ..
        } => Item::Reply(Shared::new(Reply {
            id: id.into(),
            text: text.trim().to_owned().into(),
            facts: turn_facts(model.as_deref(), usage.as_ref(), elapsed_ms.or(duration_ms)),
            note: some_text(finish_note),
        })),
        TraceBlock::Notice {
            id,
            level,
            title,
            detail,
            ..
        } => Item::Notice(Shared::new(Notice {
            id: id.into(),
            level,
            title: title.into(),
            detail: some_text(detail),
        })),
        _ => return None,
    })
}

fn turn_facts(model: Option<&str>, usage: Option<&TraceTokenUsage>, elapsed: Option<u64>) -> SharedString {
    [
        model.filter(|m| !m.is_empty()).map(str::to_owned),
        usage.and_then(tokens),
        elapsed.map(format::duration),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
    .into()
}

/// The tokens and the time of the model's turns: several blocks of one turn
/// tell them, and they count once.
#[derive(Default)]
struct Turns {
    usage: HashMap<String, TraceTokenUsage>,
    elapsed: HashMap<String, u64>,
}

impl Turns {
    fn of(blocks: &[TraceBlock]) -> Self {
        let mut turns = Turns::default();
        // The model's own message has the last word.
        for block in blocks {
            if let TraceBlock::AssistantMessage {
                turn_id,
                usage,
                elapsed_ms,
                duration_ms,
                ..
            } = block
            {
                turns.take(turn_id, usage.as_ref(), elapsed_ms.or(*duration_ms));
            }
        }
        for block in blocks {
            match block {
                TraceBlock::Thinking {
                    turn_id,
                    usage,
                    duration_ms,
                    ..
                } => turns.take(turn_id, usage.as_ref(), *duration_ms),
                TraceBlock::ToolCall { turn_id, usage, .. } => {
                    turns.take(turn_id, usage.as_ref(), None);
                }
                _ => {}
            }
        }
        turns
    }

    fn take(&mut self, turn: &str, usage: Option<&TraceTokenUsage>, elapsed: Option<u64>) {
        if let Some(usage) = usage
            && !self.usage.contains_key(turn)
        {
            self.usage.insert(turn.to_owned(), usage.clone());
        }
        if let Some(elapsed) = elapsed.filter(|ms| *ms > 0) {
            self.elapsed.entry(turn.to_owned()).or_insert(elapsed);
        }
    }

    fn line(&self, turn: &str) -> Option<SharedString> {
        let usage = self.usage.get(turn).and_then(tokens);
        let elapsed = self.elapsed.get(turn).copied().map(format::duration);
        let parts: Vec<_> = [
            usage.map(|u| format!("本轮用量：{u}")),
            elapsed.map(|ms| format!("模型耗时 {ms}")),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join(" · ").into())
    }
}

fn group(blocks: Vec<TraceBlock>) -> Option<Item> {
    let turns = Turns::of(&blocks);
    let (mut thoughts, mut tools, mut acts, mut looks) = (0, 0, 0, 0);
    let (mut frames, mut contexts, mut failed, mut stopped, mut lost) = (0, 0, 0, 0, 0);
    let mut running = false;
    let mut duration: u64 = turns.elapsed.values().sum();
    let mut steps = Vec::with_capacity(blocks.len());
    let mut shots: Vec<Shared<Shot>> = Vec::new();
    for block in blocks {
        let (id, kind) = match block {
            TraceBlock::Thinking {
                id,
                text,
                summary,
                reasoning_tokens,
                duration_ms,
                truncated,
                ..
            } => {
                thoughts += 1;
                let kind = StepKind::Thinking {
                    summary: summary.into(),
                    text: text.into(),
                    tokens: reasoning_tokens
                        .filter(|n| *n > 0)
                        .map(|n| format!("{} tok", format::count(n)).into()),
                    duration: duration_ms.map(|ms| format::duration(ms).into()),
                    truncated,
                };
                (id, kind)
            }
            TraceBlock::ToolCall {
                id,
                turn_id,
                tool_name,
                summary_zh,
                arguments,
                status,
                duration_ms,
                output,
                output_summary,
                authorization_label,
                images,
                click_points,
                ..
            } => {
                tools += 1;
                match tool_name.as_str() {
                    "desktop_act" => acts += 1,
                    "desktop_observe" => looks += 1,
                    _ => {}
                }
                duration += duration_ms.unwrap_or(0);
                match status {
                    ToolCallStatus::Error => failed += 1,
                    ToolCallStatus::Stopped => stopped += 1,
                    ToolCallStatus::Interrupted => lost += 1,
                    ToolCallStatus::Running => running = true,
                    ToolCallStatus::Succeeded => {}
                }
                let of_tool = tool_shots(&id, images, &click_points);
                shots.extend(of_tool.iter().cloned());
                let kind = StepKind::Tool(Tool {
                    title: summary_zh.unwrap_or_default().into(),
                    name: tool_name.into(),
                    result: some_text(output_summary),
                    status,
                    duration: duration_ms.map(|ms| format::duration(ms).into()),
                    turn: turns.line(&turn_id),
                    decision: some_text(authorization_label),
                    arguments: readable(&arguments),
                    output: output.as_ref().and_then(readable),
                    shots: of_tool,
                });
                (id, kind)
            }
            TraceBlock::VisionFrame { id, media, .. } => {
                frames += 1;
                let frame = Shared::new(shot(&id, media, Role::Neither, Vec::new()));
                shots.push(frame.clone());
                (id, StepKind::Frame(frame))
            }
            TraceBlock::AssistantMessage {
                id,
                model,
                usage,
                elapsed_ms,
                duration_ms,
                ..
            } => {
                let facts = turn_facts(model.as_deref(), usage.as_ref(), elapsed_ms.or(duration_ms));
                (id, StepKind::Turn(facts))
            }
            TraceBlock::ContextInjection {
                id,
                injection_index,
                truncated,
                tool_count,
                added_tools,
                ..
            } => {
                contexts += 1;
                let summary = if added_tools.is_empty() {
                    format!("{tool_count} 个工具")
                } else {
                    format!("新增工具：{}", added_tools.join("、"))
                };
                let kind = StepKind::Context {
                    title: format!("上下文增量更新 #{injection_index}").into(),
                    summary: summary.into(),
                    truncated,
                };
                (id, kind)
            }
            _ => continue,
        };
        steps.push(Shared::new(Step { id: id.into(), kind }));
    }

    let first = steps.first()?.id.clone();
    let mut summary = vec![if tools > 0 {
        format!("已执行 {tools} 步工具")
    } else if thoughts + frames > 0 || contexts == 0 {
        format!("过程 {} 步", steps.len())
    } else {
        format!("上下文更新 {contexts} 项")
    }];
    for (n, before, after) in [
        (thoughts, "思考", "次"),
        (acts, "桌面操作", "次"),
        (looks, "截屏", "次"),
        (if looks == 0 { shots.len() } else { 0 }, "画面", "张"),
    ] {
        if n > 0 {
            summary.push(format!("{before} {n} {after}"));
        }
    }
    let ended = |n: usize, status: ToolCallStatus| (n > 0).then(|| format!("{n} 步{}", status.label()));
    summary.extend(ended(stopped, ToolCallStatus::Stopped));
    summary.extend(ended(lost, ToolCallStatus::Interrupted));
    let (mut input, mut output) = (0, 0);
    for usage in turns.usage.values() {
        input += usage.input_tokens;
        output += usage.output_tokens;
    }
    let tokens =
        (input + output > 0).then(|| format!("入 {} / 出 {}", format::count(input), format::count(output)).into());
    Some(Item::Group(Shared::new(Group {
        // A group grows at its end while the conversation runs.
        id: format!("group:{first}").into(),
        summary: summary.join(" · ").into(),
        failed: ended(failed, ToolCallStatus::Error).map(Into::into),
        running,
        tokens,
        duration: (duration > 0).then(|| format::duration(duration).into()),
        steps,
        shots,
    })))
}

fn tool_shots(owner: &str, images: Vec<TraceMediaRef>, points: &[ClickPointOverlay]) -> Vec<Shared<Shot>> {
    let before = |m: &TraceMediaRef| matches!(m.source.as_str(), "pre_action_baseline" | "initial_screen");
    let acted = images.iter().any(before);
    let (mut first, mut then) = (Vec::new(), Vec::new());
    for media in images {
        if before(&media) {
            let marks = marks(&media, points);
            first.push(Shared::new(shot(owner, media, Role::Before, marks)));
        } else {
            let role = match media.source.as_str() {
                "post_action" | "desktop_observe" if acted => Role::After,
                _ => Role::Neither,
            };
            then.push(Shared::new(shot(owner, media, role, Vec::new())));
        }
    }
    first.append(&mut then);
    first
}

/// The points an action pressed in the picture taken before it.
fn marks(media: &TraceMediaRef, points: &[ClickPointOverlay]) -> Vec<Mark> {
    let here = |p: &&ClickPointOverlay| {
        p.observation_id.is_none() || media.observation_id.is_none() || p.observation_id == media.observation_id
    };
    let points: Vec<_> = if points.iter().any(|p| here(&p)) {
        points.iter().filter(here).collect()
    } else {
        // The backend marks a picture that no point is of with the first one.
        points.iter().take(usize::from(media.click_point.is_some())).collect()
    };
    points
        .into_iter()
        .filter_map(|p| {
            let (x, y) = fraction(media, p.x, p.y)?;
            Some(Mark {
                step: p.step_index + 1,
                label: p.label.clone().unwrap_or_default().into(),
                x,
                y,
                to: p.to_x.zip(p.to_y).and_then(|(x, y)| fraction(media, x, y)),
            })
        })
        .collect()
}

/// Points come as fractions; older ones as pixels.
fn fraction(media: &TraceMediaRef, x: f64, y: f64) -> Option<(f32, f32)> {
    let (x, y) = if x > 1.001 || y > 1.001 {
        if media.width == 0 || media.height == 0 {
            return None;
        }
        (x / f64::from(media.width), y / f64::from(media.height))
    } else {
        (x, y)
    };
    let inside = |v: f64| (0.0..=1.0).contains(&v).then_some(v as f32);
    Some((inside(x)?, inside(y)?))
}

fn shot(owner: &str, media: TraceMediaRef, role: Role, marks: Vec<Mark>) -> Shot {
    let missing =
        (!media.available_on_disk).then(|| some_text(media.persist_error).unwrap_or_else(|| "截图文件已不可用".into()));
    Shot {
        key: format!("{owner}/{}/{}", media.media_id, media.seq).into(),
        media: media.media_id.into(),
        role,
        name: media.label.into(),
        width: media.width,
        height: media.height,
        bytes: media.bytes,
        marks,
        missing,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn usage(input: u64, output: u64) -> Value {
        json!({
            "input_tokens": input, "cached_tokens": 0, "reasoning_tokens": 0,
            "output_tokens": output, "total_tokens": input + output,
        })
    }

    fn block(value: Value) -> TraceBlock {
        serde_json::from_value(value).expect("a block")
    }

    fn tool(id: &str, turn: &str, status: &str) -> TraceBlock {
        block(json!({
            "kind": "tool_call", "id": id, "seq": 1, "timestamp_ms": 1, "turn_id": turn,
            "call_id": id, "tool_name": "desktop_act", "summaryZh": "点击坐标",
            "arguments": {"steps": []}, "status": status, "is_error": status == "error",
            "duration_ms": 500, "output": null, "output_summary": null,
            "authorization_decision": null, "authorization_label": null, "observation_id": null,
            "after_observation_id": null, "images": [], "click_points": [],
            "usage": usage(100, 10),
        }))
    }

    fn turn(id: &str, turn: &str, text: &str) -> TraceBlock {
        block(json!({
            "kind": "assistant_message", "id": id, "seq": 1, "timestamp_ms": 1, "turn_id": turn,
            "text": text, "model": "m", "finish_reason": "stop", "usage": usage(100, 10),
            "ttft_ms": null, "elapsed_ms": 1500, "context_turns": null, "shared_turns": null,
            "has_tool_calls": text.is_empty(),
        }))
    }

    #[test]
    fn steps_between_messages_make_one_group() {
        let steps = vec![
            turn("t1", "a", ""),
            tool("one", "a", "succeeded"),
            tool("two", "a", "error"),
            tool("three", "a", "stopped"),
            tool("four", "a", "interrupted"),
        ];
        let Some(Item::Group(group)) = group(steps) else {
            panic!("a group");
        };
        assert_eq!(group.id, "group:t1");
        assert_eq!(
            group.summary,
            "已执行 4 步工具 · 桌面操作 4 次 · 1 步已中止 · 1 步没有完成"
        );
        assert_eq!(group.failed.as_deref(), Some("1 步失败"));
        // One turn, however many blocks tell its tokens.
        assert_eq!(group.tokens.as_deref(), Some("入 100 / 出 10"));
        assert_eq!(group.duration.as_deref(), Some("3.5 s"));
        let StepKind::Tool(tool) = &group.steps[1].kind else {
            panic!("a tool");
        };
        assert_eq!(tool.turn.as_deref(), Some("本轮用量：入 100 · 出 10 · 模型耗时 1.5 s"));
        assert_eq!(tool.output, None);
    }

    #[test]
    fn what_is_closed_has_no_lines() {
        let Some(Item::Group(steps)) = group(vec![tool("one", "a", "succeeded")]) else {
            panic!("a group");
        };
        let trace = Trace {
            items: vec![Item::Group(steps.clone())],
            ..Trace::default()
        };
        assert_eq!(trace.lines(&HashSet::new()).len(), 1);
        let open = HashSet::from([steps.id.clone()]);
        let lines = trace.lines(&open);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].key(), "one");
    }

    fn media(id: &str, source: &str) -> TraceMediaRef {
        serde_json::from_value(json!({
            "media_id": id, "rel_path": "", "mime_type": "image/png", "width": 200, "height": 100,
            "bytes": 10, "observation_id": 4, "monitor_id": null, "source": source, "roi": null,
            "source_bounds": null, "turn_id": null, "tool_call_id": null, "label": "操作前", "seq": 1, "timestamp_ms": 1, "available_on_disk": true,
            "persist_error": null,
        }))
        .expect("a picture")
    }

    #[test]
    fn pictures_of_an_action_go_before_and_after() {
        let point = |x: f64, y: f64, observation: u64| -> ClickPointOverlay {
            serde_json::from_value(json!({
                "step_index": 0, "op": "click", "x": x, "y": y, "to_x": null, "to_y": null,
                "button": "left", "label": "点击", "observation_id": observation,
            }))
            .expect("a point")
        };
        let shots = tool_shots(
            "call",
            vec![media("after", "post_action"), media("before", "pre_action_baseline")],
            &[point(0.5, 0.25, 4), point(50.0, 50.0, 4), point(0.1, 0.1, 9)],
        );
        let roles: Vec<_> = shots.iter().map(|s| s.role).collect();
        assert_eq!(roles, [Role::Before, Role::After]);
        let at: Vec<_> = shots[0].marks.iter().map(|m| (m.x, m.y)).collect();
        assert_eq!(at, [(0.5, 0.25), (0.25, 0.5)]);
        assert!(shots[1].marks.is_empty());
        assert_eq!(
            (shots[0].name.as_str(), shots[0].marks[0].label.as_str()),
            ("操作前", "点击")
        );
    }

    #[test]
    fn a_long_value_is_shown_in_part() {
        let long: SharedString = "字".repeat(LONGEST + 5).into();
        let (shown, cut) = clip(&long);
        assert!(cut);
        assert_eq!(shown.chars().count(), LONGEST);
        assert_eq!(clip(&"short".into()), ("short".into(), false));
    }
}
