//! 会话记录, as a user reads and tidies it, over conversations written the way
//! the recorder writes them.

mod support;

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use kiki_desktop_core::session_trace::{set_agent_session_archived_in_dir, set_agent_session_pinned_in_dir};
use kiki_dive::nav::Page;
use nsh_core::{Checked, prelude::*};
use nsh_testing::DragOptions;
use serde_json::{Value, json};
use support::{Running, settings_in};

const HOUR: u64 = 3_600_000;
const DAY: u64 = 24 * HOUR;
const SOON: Duration = Duration::from_secs(10);

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

/// Where the backend keeps the conversations.
fn run_dir(on: &Running) -> PathBuf {
    on.dir.path().join("run")
}

fn trace_path(run: &Path, id: &str) -> PathBuf {
    run.join(format!("skydive-session-{id}.jsonl"))
}

fn write_lines(run: &Path, id: &str, at: u64, lines: &[(&str, Value)]) {
    let mut body = String::new();
    for (n, (kind, data)) in lines.iter().enumerate() {
        let seconds = (at + n as u64 * 1000) as f64 / 1000.0;
        let line = json!({"seq": n + 1, "ts": seconds, "kind": kind, "data": data});
        body.push_str(&line.to_string());
        body.push('\n');
    }
    fs::write(trace_path(run, id), body).unwrap();
}

/// A conversation that began at `at` with `prompt`, over unless `live`.
fn write(run: &Path, id: &str, at: u64, prompt: &str, live: bool, lines: &[(&str, Value)]) {
    write_lines(run, id, at, lines);
    let ended = (!live).then(|| at + lines.len() as u64 * 1000);
    let manifest = json!({
        "schema_version": 1,
        "format": "rustcua-skydive-session",
        "started_unix_ms": at,
        "ended_unix_ms": ended,
        "meta": {"session_id": id, "model": "sd-model", "reasoning": "medium", "prompt": prompt},
        "event_count": lines.len(),
        "video_frames": 0,
    });
    fs::write(manifest_path(run, id), manifest.to_string()).unwrap();
}

fn manifest_path(run: &Path, id: &str) -> PathBuf {
    run.join(format!("skydive-session-{id}.manifest.json"))
}

/// Says in the manifest how it came to its end.
fn ended(run: &Path, id: &str, summary: Value) {
    let raw = fs::read_to_string(manifest_path(run, id)).unwrap();
    let mut manifest: Value = serde_json::from_str(&raw).unwrap();
    manifest["summary"] = summary;
    fs::write(manifest_path(run, id), manifest.to_string()).unwrap();
}

/// A conversation this version cannot read.
fn write_newer(run: &Path) -> PathBuf {
    let path = run.join("brain-session-newer.jsonl");
    let head = json!({"kind": "session", "schema_version": 99, "session_id": "newer", "created_at_ms": now()});
    fs::write(&path, format!("{head}\n")).unwrap();
    path
}

fn short(run: &Path, id: &str, at: u64, prompt: &str) {
    let reply = json!({"text": format!("{prompt}，好了。")});
    write(run, id, at, prompt, false, &[("assistant.text", reply)]);
}

/// A gray PNG of this size.
fn png(width: u32, height: u32) -> Vec<u8> {
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend(kind);
        out.extend(data);
        let mut crc = u32::MAX;
        for byte in &out[start..] {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & 0_u32.wrapping_sub(crc & 1));
            }
        }
        out.extend((!crc).to_be_bytes());
    }
    let row = [vec![0], vec![0x80; width as usize]].concat();
    let raw = row.repeat(height as usize);
    let (mut a, mut b) = (1_u32, 0_u32);
    for byte in &raw {
        a = (a + u32::from(*byte)) % 65521;
        b = (b + a) % 65521;
    }
    // One stored block.
    let size = u16::try_from(raw.len()).unwrap();
    let mut data = vec![0x78, 0x01, 0x01];
    data.extend(size.to_le_bytes());
    data.extend((!size).to_le_bytes());
    data.extend(&raw);
    data.extend((b << 16 | a).to_be_bytes());

    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let head = [&width.to_be_bytes()[..], &height.to_be_bytes(), &[8, 0, 0, 0, 0]].concat();
    chunk(&mut out, b"IHDR", &head);
    chunk(&mut out, b"IDAT", &data);
    chunk(&mut out, b"IEND", &[]);
    out
}

fn frame(id: &str, media: &str, source: &str) -> (&'static str, Value) {
    (
        "vision_frame_attached",
        json!({
            "media_id": media,
            "rel_path": format!("media/{id}/{media}.png"),
            "mime_type": "image/png",
            "width": 64,
            "height": 36,
            "bytes": 2400,
            "source": source,
        }),
    )
}

fn write_picture(run: &Path, id: &str, media: &str, width: u32, height: u32) {
    let dir = run.join("media").join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{media}.png")), png(width, height)).unwrap();
}

/// The page, once `fill` wrote what is on disk.
fn sessions(fill: impl FnOnce(&Path)) -> Result<Running, String> {
    let dir = tempfile::tempdir().unwrap();
    let run = dir.path().join("run");
    fs::create_dir_all(&run).unwrap();
    fill(&run);
    let mut on = settings_in(dir, Page::SkyDive);
    on.ui.wait_for("role:button[会话记录]")?;
    on.ui.press("role:button[会话记录]")?;
    on.ui.wait_for("role:header[会话记录]")?;
    Ok(on)
}

fn wait_for_file(what: &str, check: impl Fn() -> bool) {
    let until = std::time::Instant::now() + SOON;
    while !check() {
        assert!(std::time::Instant::now() < until, "never on disk: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn sidecar(run: &Path) -> String {
    fs::read_to_string(run.join("sessions-meta.json")).unwrap_or_default()
}

#[test]
fn a_conversation_shows_what_was_said_and_done() -> Result<(), String> {
    let mut on = sessions(|run| {
        let click = json!({
            "command_id": "c1", "kind": "click", "status": "succeeded", "duration_ms": 1500,
            "command": {"type": "click", "x": 640, "y": 320},
            "output": {"clicked": "确定按钮"},
        });
        let typing = json!({
            "command_id": "c2", "kind": "type", "status": "failed", "duration_ms": 300,
            "command": {"type": "type", "text": "你好"},
            "detail": "输入框没有焦点",
        });
        let skipped = json!({
            "command_id": "c3", "kind": "scroll", "status": "interrupted",
            "command": {"type": "scroll", "x": 1, "y": 1},
        });
        let lost = json!({"command_id": "c4", "kind": "hotkey", "command": {"type": "hotkey", "keys": ["ctrl", "s"]}});
        let thought = json!({"text": "先找到按钮\n再按下去", "duration_ms": 2000});
        let lines = [
            ("assistant.thinking", thought),
            ("cmd.exec", click),
            ("cmd.exec", typing),
            ("cmd.exec", skipped),
            ("cmd.exec", lost),
            ("assistant.text", json!({"text": "已经按下确定。"})),
            ("focus.paused", json!({"reason": "window_minimized"})),
        ];
        write(run, "one", now() - HOUR, "帮我按下确定", false, &lines);
    })?;
    // The latest one is open.
    on.ui.wait_for("role:header[帮我按下确定]")?;
    on.ui.wait_for("已经按下确定。")?;
    on.ui.wait_for("已暂停桌面控制")?;
    on.ui.wait_for("目标窗口已最小化")?;
    assert!(on.ui.screen().shows("sd-model · medium"));
    assert!(on.ui.screen().shows("1 步失败"), "{:#?}", on.ui.screen().texts());
    assert!(!on.ui.screen().shows("思考"));

    on.ui.press("label:/已执行 4 步工具.*1 步已中止 · 1 步没有完成/")?;
    on.ui.press("label:/^思考/")?;
    on.ui.wait_for("text:/再按下去/")?;
    on.ui.press("label:/^思考/")?;

    on.ui.press("label:点击坐标 (640, 320)")?;
    on.ui.wait_for("调用入参")?;
    on.ui.wait_for("text:/640/")?;
    on.ui.wait_for("返回结果")?;
    on.ui.wait_for("text:/确定按钮/")?;
    on.ui.wait_for("1.5 s")?;
    on.ui.press("label:点击坐标 (640, 320)")?;
    on.ui.wait_for_gone("返回结果", SOON)?;

    // A failure says so before it is opened, and why once it is.
    on.ui.press("label:输入文本「你好」 · 没有执行成功")?;
    on.ui.wait_for("错误输出")?;
    on.ui.wait_for("text:/输入框没有焦点/")?;
    on.ui.press("label:输入文本「你好」 · 没有执行成功")?;
    // One the user stopped did not fail, nor did one nobody knows the end of.
    for (label, count) in [("失败", 1), ("已中止", 1), ("没有完成", 1)] {
        assert_eq!(on.ui.screen().count(&format!("label:{label}"))?, count, "{label}");
    }
    // What the tools are called inside is not for the user.
    assert!(!on.ui.screen().matches("label:/skydive\\./")?);

    on.ui.press("role:button[全部折叠]")?;
    on.ui.wait_for_gone("label:/^输入文本/", SOON)?;
    Ok(())
}

#[test]
fn a_reply_can_be_copied() -> Result<(), String> {
    let mut on = sessions(|run| short(run, "one", now() - HOUR, "整理桌面"))?;
    on.ui.wait_for("整理桌面，好了。")?;
    on.ui.press("role:button[复制] >> nth=1")?;
    on.ui.wait_for("label:已复制")?;
    assert_eq!(on.ui.screen().clipboard(), Some("整理桌面，好了。"));
    Ok(())
}

#[test]
fn conversations_are_found_and_put_away() -> Result<(), String> {
    let mut on = sessions(|run| {
        short(run, "one", now() - HOUR, "整理桌面");
        short(run, "two", now() - 2 * HOUR, "打开浏览器");
        short(run, "old", now() - 60 * DAY, "很久以前的事");
    })?;
    let run = run_dir(&on);
    on.ui.wait_for("role:button[整理桌面]")?;
    on.ui.wait_for("role:button[打开浏览器]")?;
    on.ui.wait_for("text:活跃 3")?;
    // Old ones are folded away.
    assert!(!on.ui.screen().matches("role:button[很久以前的事]")?);
    on.ui.press("role:button[更早 · 1]")?;
    on.ui.wait_for("role:button[很久以前的事]")?;

    // The search reaches them folded or not.
    on.ui.press("role:button[更早 · 1]")?;
    on.ui.type_text("label:搜索会话", "很久")?;
    on.ui.wait_for("role:button[很久以前的事]")?;
    on.ui.wait_for_gone("role:button[打开浏览器]", SOON)?;
    on.ui.wait_for("role:header[很久以前的事]")?;
    on.ui.clear("label:搜索会话")?;
    on.ui.type_text("label:搜索会话", "没有这个")?;
    on.ui.wait_for("没有匹配的会话记录")?;
    on.ui.press("label:清除搜索")?;
    on.ui.press("role:button[通用对话]")?;
    on.ui.wait_for("没有匹配的会话记录")?;
    on.ui.press("role:button[全部引擎]")?;

    // Pinned, it leads the list; archived, it leaves it.
    on.ui.right_click("role:button[打开浏览器]")?;
    on.ui.press("role:menuitem[置顶]")?;
    on.ui.wait_for("role:button[置顶 1]")?;
    assert!(sidecar(&run).contains("two"));
    on.ui.press("role:button[更多：整理桌面]")?;
    on.ui.press("role:menuitem[归档]")?;
    on.ui.wait_for("text:归档 1")?;
    on.ui.wait_for_gone("role:button[整理桌面]", SOON)?;
    on.ui.press("text:归档 1")?;
    on.ui.wait_for("role:button[整理桌面]")?;
    on.ui.wait_for("role:button[取消归档]")?;
    on.ui.press("role:button[取消归档]")?;
    on.ui.wait_for("暂无已归档会话")?;
    Ok(())
}

#[test]
fn a_title_is_changed_and_given_back() -> Result<(), String> {
    let mut on = sessions(|run| short(run, "one", now() - HOUR, "整理桌面"))?;
    let run = run_dir(&on);
    for (typed, shown) in [("周报素材", "周报素材"), ("", "整理桌面")] {
        let was = if typed.is_empty() {
            "周报素材"
        } else {
            "整理桌面"
        };
        on.ui.wait_for(&format!("role:button[{was}]"))?;
        on.ui.press(&format!("role:button[更多：{was}]"))?;
        on.ui.press("role:menuitem[重命名]")?;
        on.ui.clear("label:重命名会话标题")?;
        if !typed.is_empty() {
            on.ui.type_text("label:重命名会话标题", typed)?;
        }
        on.ui.submit("label:重命名会话标题")?;
        on.ui.wait_for(&format!("role:button[{shown}]"))?;
        on.ui.wait_for(&format!("role:header[{shown}]"))?;
        assert_eq!(sidecar(&run).contains("周报素材"), !typed.is_empty());
    }

    // Its own title is one choice away.
    on.ui.press("role:button[更多：整理桌面]")?;
    on.ui.wait_for("role:menuitem[重命名]")?;
    assert!(!on.ui.screen().matches("role:menuitem[恢复自动标题]")?);
    on.ui.press("role:menuitem[重命名]")?;
    on.ui.clear("label:重命名会话标题")?;
    on.ui.type_text("label:重命名会话标题", "周报素材")?;
    on.ui.submit("label:重命名会话标题")?;
    on.ui.wait_for("role:button[更多：周报素材]")?;
    on.ui.press("role:button[更多：周报素材]")?;
    on.ui.press("role:menuitem[恢复自动标题]")?;
    on.ui.wait_for("role:header[整理桌面]")?;
    assert!(!sidecar(&run).contains("周报素材"));

    // Escape leaves it as it was.
    on.ui.press("role:button[更多：整理桌面]")?;
    on.ui.press("role:menuitem[重命名]")?;
    on.ui.type_text("label:重命名会话标题", "不要")?;
    on.ui.press_key("Escape")?;
    on.ui.wait_for("role:button[整理桌面]")?;
    assert!(!sidecar(&run).contains("不要"));
    Ok(())
}

#[test]
fn a_conversation_is_deleted_once_confirmed() -> Result<(), String> {
    let mut on = sessions(|run| {
        short(run, "one", now() - HOUR, "整理桌面");
        short(run, "two", now() - 2 * HOUR, "打开浏览器");
        write_picture(run, "one", "aaaa", 64, 36);
    })?;
    let run = run_dir(&on);
    on.ui.wait_for("role:button[整理桌面]")?;
    for sure in [false, true] {
        on.ui.press("role:button[更多：整理桌面]")?;
        on.ui.press("role:menuitem[永久删除]")?;
        on.ui.wait_for("永久删除「整理桌面」及其截图？")?;
        assert!(trace_path(&run, "one").exists());
        on.ui.press(if sure {
            "role:button[确认删除]"
        } else {
            "role:button[取消]"
        })?;
        if !sure {
            on.ui.wait_for("role:button[整理桌面]")?;
        }
    }
    on.ui.wait_for_gone("role:button[整理桌面]", SOON)?;
    // The next one takes its place.
    on.ui.wait_for("role:header[打开浏览器]")?;
    assert!(!trace_path(&run, "one").exists());
    assert!(!run.join("media").join("one").exists());
    Ok(())
}

#[test]
fn a_change_that_fails_says_so() -> Result<(), String> {
    let mut on = sessions(|run| short(run, "one", now() - HOUR, "整理桌面"))?;
    let run = run_dir(&on);
    on.ui.wait_for("role:header[整理桌面]")?;
    // Titles and pins this version cannot read are not written over.
    fs::write(run.join("sessions-meta.json"), "{broken").unwrap();
    on.ui.press("role:button[归档]")?;
    on.ui.wait_for("text:/标题和归档记录已损坏/")?;
    assert!(on.ui.screen().shows("活跃 1"));
    assert_eq!(sidecar(&run), "{broken");
    fs::remove_file(run.join("sessions-meta.json")).unwrap();
    on.ui.press("role:button[归档]")?;
    on.ui.wait_for("text:归档 1")?;
    on.ui.wait_for_gone("text:/标题和归档记录已损坏/", SOON)?;
    Ok(())
}

#[test]
fn a_running_one_is_followed_and_kept() -> Result<(), String> {
    let click = |n: u32| {
        let id = format!("c{n}");
        json!({"command_id": id, "kind": "click", "status": "succeeded",
               "command": {"type": "click", "x": n, "y": n}})
    };
    let mut lines = vec![("cmd.exec", click(1)), ("cmd.exec", click(2))];
    let at = now() - 60_000;
    let mut lock = None;
    let mut on = sessions(|run| {
        write(run, "live", at, "一直在跑", true, &lines);
        short(run, "two", now() - 2 * HOUR, "打开浏览器");
        // As its writer holds it.
        let file = File::create(format!("{}.lock", trace_path(run, "live").display())).unwrap();
        file.lock().unwrap();
        lock = Some(file);
    })?;
    let run = run_dir(&on);
    on.ui.wait_for("role:header[一直在跑]")?;
    on.ui.wait_for("text:进行中")?;
    on.ui.wait_for("label:/已执行 2 步工具/")?;
    on.ui.press("label:/已执行 2 步工具/")?;
    on.ui.wait_for("label:/^点击坐标/")?;

    on.ui.press("role:button[更多：一直在跑]")?;
    on.ui.press("role:menuitem[永久删除]").ok();
    on.ui.press_key("Escape")?;
    assert!(!on.ui.screen().shows("确认删除"));
    assert!(trace_path(&run, "live").exists());

    // It goes on by itself: what was open stays open, and it is still the one
    // shown.
    lines.push(("cmd.exec", click(3)));
    write_lines(&run, "live", at, &lines);
    on.ui.wait_for_within("label:/已执行 3 步工具/", SOON)?;
    assert_eq!(on.ui.screen().count("label:/^点击坐标/")?, 3);

    // Its writer is gone without an end.
    drop(lock);
    on.ui.wait_for_within("text:意外中断", SOON)?;
    on.ui.wait_for("role:header[一直在跑]")?;
    Ok(())
}

#[test]
fn others_come_and_go_by_themselves() -> Result<(), String> {
    let mut on = sessions(|run| short(run, "one", now() - HOUR, "整理桌面"))?;
    let run = run_dir(&on);
    on.ui.wait_for("role:header[整理桌面]")?;
    short(&run, "two", now(), "打开浏览器");
    on.ui.wait_for_within("role:button[打开浏览器]", SOON)?;
    // The one being read stays.
    assert!(on.ui.screen().matches("role:header[整理桌面]")?);

    fs::remove_file(trace_path(&run, "one")).unwrap();
    on.ui.wait_for_gone("role:button[整理桌面]", SOON)?;
    on.ui.wait_for("role:header[打开浏览器]")?;
    Ok(())
}

#[test]
fn how_each_ended_is_told_apart() -> Result<(), String> {
    let mut on = sessions(|run| {
        for (n, (id, prompt)) in [("stopped", "停下的"), ("failed", "出错的"), ("lost", "断掉的")]
            .iter()
            .enumerate()
        {
            let at = now() - (n as u64 + 1) * HOUR;
            write(
                run,
                id,
                at,
                prompt,
                *id == "lost",
                &[("assistant.text", json!({"text": "正在做。"}))],
            );
        }
        ended(run, "stopped", json!({"emergency_stop": true}));
        ended(run, "failed", json!({"error": "gone"}));
    })?;
    for (prompt, state) in [("停下的", "已停止"), ("出错的", "执行出错"), ("断掉的", "意外中断")] {
        on.ui.wait_for(&format!("role:button[{prompt}]"))?;
        on.ui.press(&format!("role:button[{prompt}]"))?;
        on.ui.wait_for(&format!("role:header[{prompt}]"))?;
        on.ui.wait_for(&format!("text:{state}"))?;
        assert_eq!(on.ui.screen().count(&format!("role:image[{state}]"))?, 1);
    }
    Ok(())
}

#[test]
fn no_conversation_and_no_list_are_told_apart() -> Result<(), String> {
    let mut on = sessions(|_| {})?;
    on.ui.wait_for("暂无本地会话记录")?;
    on.ui.wait_for("选择一个会话查看完整轨迹")?;
    on.ui.press("role:button[返回设置]")?;
    on.ui.wait_for("role:header[SkyDive]")?;
    Ok(())
}

#[test]
fn one_that_cannot_be_read_says_why_and_can_only_be_deleted() -> Result<(), String> {
    const WHY: &str = "会话文件的格式不受支持，可能由更新的版本写入。";
    let mut file = PathBuf::new();
    let mut on = sessions(|run| {
        file = write_newer(run);
        short(run, "one", now() - HOUR, "整理桌面");
    })?;
    on.ui.wait_for("role:header[无法读取的会话]")?;
    // In the list, and where it would be read.
    assert_eq!(on.ui.screen().count(&format!("text:{WHY}"))?, 2);
    on.ui.wait_for("text:无法读取")?;
    for button in ["归档", "全部展开", "重试"] {
        assert!(!on.ui.screen().matches(&format!("role:button[{button}]"))?, "{button}");
    }
    // Only the other one can be pinned.
    assert_eq!(on.ui.screen().count("role:button[置顶]")?, 1);
    on.ui.press("role:button[更多：无法读取的会话]")?;
    on.ui.wait_for("role:menuitem[永久删除]")?;
    assert_eq!(on.ui.screen().count("role:menuitem")?, 1);
    on.ui.press_key("Escape")?;
    on.ui.wait_for_gone("role:menuitem[永久删除]", SOON)?;

    on.ui.press("role:button[永久删除]")?;
    on.ui.press("role:button[取消]")?;
    assert!(file.exists());
    on.ui.press("role:button[永久删除]")?;
    on.ui.press("role:button[确认删除]")?;
    on.ui.wait_for("role:header[整理桌面]")?;
    on.ui.wait_for("role:button[归档]")?;
    assert!(!file.exists());
    Ok(())
}

#[test]
fn one_with_damage_is_read_and_says_so() -> Result<(), String> {
    const LOST: &str = "text:有 1 条记录已损坏，没有显示。";
    let mut on = sessions(|run| {
        short(run, "one", now() - HOUR, "整理桌面");
        let mut trace = fs::read_to_string(trace_path(run, "one")).unwrap();
        trace.push_str("{\"seq\":2,\n");
        fs::write(trace_path(run, "one"), trace).unwrap();
    })?;
    on.ui.wait_for("整理桌面，好了。")?;
    assert_eq!(on.ui.screen().count(LOST)?, 2);
    assert!(on.ui.screen().matches("role:button[归档]")?);
    Ok(())
}

#[test]
fn screenshots_open_over_the_window() -> Result<(), String> {
    let mut on = sessions(|run| {
        let lines = [
            frame("one", "aaaa", "initial_screen"),
            frame("one", "bbbb", "roi_zoom"),
            frame("one", "cccc", "desktop_observe"),
            ("assistant.text", json!({"text": "看过了。"})),
        ];
        write(run, "one", now() - HOUR, "看看屏幕", false, &lines);
        write_picture(run, "one", "aaaa", 64, 36);
        write_picture(run, "one", "bbbb", 250, 250);
    })?;
    on.ui.wait_for("看过了。")?;
    on.ui.wait_for("缺图")?;
    on.ui.press("role:button[开始时的屏幕]")?;
    on.ui.wait_for("1 / 3")?;
    on.ui.wait_for("text:/64×36/")?;
    on.ui.wait_for("适配")?;

    on.ui.press("role:button[放大]")?;
    on.ui.wait_for("150%")?;
    on.ui.press_key("0")?;
    on.ui.wait_for("适配")?;
    // A press on the picture shows it at its own size, and whole again.
    on.ui.press("id:sessions-stage")?;
    on.ui.wait_for("适配窗口")?;
    on.ui.press("id:sessions-stage")?;
    on.ui.wait_for_gone("适配窗口", SOON)?;

    on.ui.press_key("ArrowRight")?;
    on.ui.wait_for("2 / 3")?;

    // Larger than the window, it moves with a drag, which is no press.
    on.ui.wait_for("text:/250×250/")?;
    for zoom in ["150%", "200%", "300%", "400%", "500%"] {
        on.ui.press("role:button[放大]")?;
        on.ui.wait_for(zoom)?;
    }
    let left = |on: &Running| {
        let place = on.ui.screen().layout("id:sessions-stage >> label:局部放大").unwrap().unwrap();
        place.bounds.origin.x.0
    };
    let before = left(&on);
    on.ui.drag(
        "id:sessions-stage",
        Point::new(px(-60.0), px(0.0)),
        DragOptions::default(),
    )?;
    assert_eq!(left(&on), before - 60.0);
    assert!(on.ui.screen().shows("500%"));

    on.ui.press("role:button[下一张]")?;
    on.ui.wait_for("3 / 3")?;
    on.ui.wait_for("无法读取原始截图")?;
    // Around the end to the first.
    on.ui.press_key("ArrowRight")?;
    on.ui.wait_for("1 / 3")?;
    on.ui.press_key("Escape")?;
    on.ui.wait_for_gone("1 / 3", SOON)?;
    on.ui.wait_for("role:header[看看屏幕]")?;
    Ok(())
}

#[test]
fn old_ones_are_cleaned_by_the_rules() -> Result<(), String> {
    let mut on = sessions(|run| {
        short(run, "new", now() - HOUR, "整理桌面");
        for (id, prompt) in [("old", "很久以前的事"), ("pinned", "留着的"), ("archived", "收起来的")] {
            short(run, id, now() - 60 * DAY, prompt);
        }
        set_agent_session_pinned_in_dir(run, "pinned", true).unwrap();
        set_agent_session_archived_in_dir(run, "archived", true).unwrap();
        write_newer(run);
    })?;
    let run = run_dir(&on);
    let saved = |on: &Running| fs::read_to_string(on.config_path()).unwrap_or_default();
    on.ui.wait_for("role:button[更早 · 1]")?;
    on.ui.press("role:button[本地清理规则]")?;
    on.ui.wait_for("role:header[本地会话清理规则]")?;
    on.ui.wait_for("label:启用自动清理")?;
    let auto = |on: &Running| {
        on.ui
            .screen()
            .accessibility_state("label:启用自动清理")
            .unwrap()
            .checked
    };
    assert_eq!(auto(&on), Some(Checked::False));
    on.ui.clear("label:保留天数")?;
    on.ui.type_text("label:保留天数", "30")?;
    on.ui.submit("label:保留天数")?;
    on.ui.wait_for("超过 30 天清理")?;

    // An estimate neither saves nor deletes.
    let before = saved(&on);
    on.ui.press("role:button[预估清理]")?;
    on.ui.wait_for("text:/将清理 1 条/")?;
    on.ui.wait_for("text:/跳过：置顶 1 条、已归档 1 条、无法读取 1 条/")?;
    assert_eq!(saved(&on), before);
    assert!(trace_path(&run, "old").exists());

    on.ui.press("role:button[立即清理]")?;
    on.ui.press("role:button[取消]")?;
    assert!(trace_path(&run, "old").exists());
    on.ui.press("role:button[立即清理]")?;
    on.ui.press("role:button[确认清理]")?;
    on.ui.wait_for("已完成本地清理")?;
    assert_eq!(on.app.load_config().session_retention.max_age_days, 30);
    wait_for_file("the old one gone", || !trace_path(&run, "old").exists());
    for id in ["new", "pinned", "archived"] {
        assert!(trace_path(&run, id).exists(), "{id}");
    }
    assert!(!on.app.load_config().session_retention.enabled);

    on.ui.press("label:启用自动清理")?;
    on.ui.wait_for_gone("已完成本地清理", SOON)?;
    on.ui.press("role:button[保存规则]")?;
    on.ui.wait_for("清理规则已保存。")?;
    assert!(saved(&on).contains("auto_delete = true"));
    on.ui.press("role:button[关闭]")?;
    on.ui.wait_for_gone("role:button[更早 · 1]", SOON)?;
    on.ui.wait_for("role:button[整理桌面]")?;
    Ok(())
}

#[test]
fn a_cleanup_that_failed_is_told_after_the_page_was_left() -> Result<(), String> {
    let mut on = sessions(|run| short(run, "old", now() - 60 * DAY, "很久以前的事"))?;
    let run = run_dir(&on);
    on.ui.press("role:button[本地清理规则]")?;
    on.ui.wait_for("label:启用自动清理")?;
    on.ui.press("label:启用自动清理")?;
    on.ui.press("role:button[立即清理]")?;
    let held = on.hold("deskdive.toml");
    on.ui.press("role:button[确认清理]")?;
    on.ui.press("role:button[关闭]")?;
    on.ui.wait_for_gone("role:header[本地会话清理规则]", SOON)?;
    on.ui.press("role:button[返回设置]")?;
    on.leave()?;
    // Titles and pins this version cannot read are not written over.
    fs::write(run.join("sessions-meta.json"), "{broken").unwrap();
    drop(held);
    on.ui.wait_for("text:/^会话没有清理完：.*标题和归档记录已损坏/")?;
    assert!(trace_path(&run, "old").exists());
    Ok(())
}

#[test]
fn rules_that_cannot_be_read_are_not_written_over() -> Result<(), String> {
    const BROKEN: &str = "[session_retention\nmax_age_days = 7\n";
    let mut on = sessions(|_| {})?;
    fs::write(on.config_path(), BROKEN).unwrap();
    on.ui.press("role:button[本地清理规则]")?;
    on.ui.wait_for("读取本地清理规则失败，已锁定写入以保护现有规则。")?;
    assert!(!on.ui.screen().shows("保存规则"));
    assert_eq!(fs::read_to_string(on.config_path()).unwrap(), BROKEN);

    fs::write(on.config_path(), "[session_retention]\nmax_age_days = 7\n").unwrap();
    on.ui.press("role:button[重新读取]")?;
    on.ui.wait_for("超过 7 天清理")?;
    Ok(())
}

/// A service that is there and takes no request.
fn deaf_service(on: &Running) {
    let endpoint = on.app.ipc_endpoint.clone();
    #[cfg(windows)]
    {
        let (ready, listening) = std::sync::mpsc::channel();
        on.app.spawn(async move {
            let pipe = || {
                tokio::net::windows::named_pipe::ServerOptions::new()
                    .create(&endpoint)
                    .unwrap()
            };
            let mut next = pipe();
            ready.send(()).unwrap();
            loop {
                next.connect().await.unwrap();
                let served = std::mem::replace(&mut next, pipe());
                drop(served);
            }
        });
        listening.recv().unwrap();
    }
    #[cfg(unix)]
    {
        let listener = std::os::unix::net::UnixListener::bind(endpoint).unwrap();
        std::thread::spawn(move || listener.incoming().for_each(drop));
    }
}

#[test]
fn a_rule_the_service_did_not_take_is_told() -> Result<(), String> {
    let mut on = sessions(|_| {})?;
    deaf_service(&on);
    on.ui.press("role:button[本地清理规则]")?;
    on.ui.wait_for("label:启用自动清理")?;
    on.ui.press("label:启用自动清理")?;
    on.ui.press("role:button[保存规则]")?;
    on.ui.wait_for_within("清理规则已保存。", SOON)?;
    on.ui.wait_for("text:设置已保存，但运行中的服务没有全部采用")?;
    assert!(on.app.load_config().session_retention.enabled);
    Ok(())
}
