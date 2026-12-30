//! 设备与工具 as a user works it, on a machine whose devices are made up: a
//! provider of remote computers and an MCP server on loopback, an `adb` and a
//! browser that are scripts. No real device, no network, no daemon.

mod support;

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock, PoisonError, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use kiki_dive_runtime::config::{CredentialsStore, EnvFileStore, McpTransportKind, SecretValue, TargetDeviceKind};
use kiki_desktop_core::commands::{self, ToolCapabilityReport};
use kiki_dive::nav::Page;
use nsh_core::Checked;
use support::{Running, settings_at, settings_in};

const SOON: Duration = Duration::from_secs(15);

/// What is around the machine during a test.
#[derive(Default)]
struct Around {
    /// The provider's targets, as it reports them; without any there is none.
    remotes: Option<&'static str>,
    /// What `adb devices -l` prints after its first line.
    phones: &'static str,
    /// The address `adb connect` reaches a phone at.
    reachable: &'static str,
    /// `adb` answers nothing but this error.
    adb_error: Option<&'static str>,
    /// What the UU client's `device list` does, as a shell has it; without any there
    /// is no client.
    paired: Option<&'static str>,
    browser: Option<&'static str>,
}

struct Machine {
    dir: PathBuf,
    port: u16,
}

static REMOTES: Mutex<&str> = Mutex::new("");

/// Held by a test while the MCP server is not to answer.
static SILENT: Mutex<()> = Mutex::new(());

/// What a line of a script's file ends in.
const EOL: &str = if cfg!(windows) { "\r\n" } else { "\n" };

const TOKEN: &str = "token-of-the-docs-server-42";

/// A program in `dir` that runs what is given for the system.
fn script(dir: &Path, name: &str, windows: &str, unix: &str) -> PathBuf {
    let (path, text) = if cfg!(windows) {
        (dir.join(format!("{name}.cmd")), format!("@echo off\r\n{windows}\r\n"))
    } else {
        (dir.join(name), format!("#!/bin/sh\ncd \"$(dirname \"$0\")\"\n{unix}\n"))
    };
    std::fs::write(&path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn machine() -> &'static Machine {
    static MACHINE: OnceLock<Machine> = OnceLock::new();
    MACHINE.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("kiki-dive-devices-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("bus")).unwrap();
        let adb = script(
            &dir,
            "adb",
            concat!(
                "if exist \"%~dp0adb-error.txt\" (type \"%~dp0adb-error.txt\" 1>&2 & exit /b 1)\r\n",
                "if not \"%~1\"==\"connect\" (type \"%~dp0phones.txt\" & exit /b 0)\r\n",
                ":held\r\n",
                "if exist \"%~dp0held.txt\" (ping -n 2 127.0.0.1 >nul & goto held)\r\n",
                "findstr /x /l /c:\"%~2\" \"%~dp0reachable.txt\" >nul\r\n",
                "if errorlevel 1 (echo failed to connect to %~2 & exit /b 0)\r\n",
                "findstr /b /l /c:\"%~2 \" \"%~dp0phones.txt\" >nul || >>\"%~dp0phones.txt\" echo %~2 device model:Pixel_8\r\n",
                "echo connected to %~2",
            ),
            concat!(
                "if [ -e adb-error.txt ]; then cat adb-error.txt >&2; exit 1; fi\n",
                "if [ \"$1\" != connect ]; then cat phones.txt; exit; fi\n",
                "while [ -e held.txt ]; do sleep 0.05; done\n",
                "if ! grep -qx \"$2\" reachable.txt; then echo \"failed to connect to $2\"; exit; fi\n",
                "grep -q \"^$2 \" phones.txt || echo \"$2 device model:Pixel_8\" >> phones.txt\n",
                "echo \"connected to $2\"",
            ),
        );
        let browser = script(
            &dir,
            "browser",
            "if not exist \"%~dp0browser.txt\" exit /b 1\r\ntype \"%~dp0browser.txt\"",
            "cat browser.txt",
        );
        // SAFETY: every test waits here before it starts a thread of its own.
        unsafe {
            std::env::set_var("ADB_PATH", adb);
            std::env::set_var("EGO_BROWSER_BIN", browser);
            std::env::set_var("KIKI_CUA_BUS_DIR", dir.join("bus"));
            let path = std::env::var_os("PATH").unwrap_or_default();
            let found = std::iter::once(dir.clone()).chain(std::env::split_paths(&path));
            std::env::set_var("PATH", std::env::join_paths(found).unwrap());
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || answer(stream));
            }
        });
        Machine { dir, port }
    })
}

/// Answers one request to the provider, or to the MCP server at `/mcp`.
fn answer(stream: TcpStream) {
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    while reader.read_line(&mut head).is_ok_and(|n| n > 2) {}
    let of = |name: &str| {
        head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim().to_owned())
        })
    };
    let mut body = vec![0; of("content-length").and_then(|n| n.parse().ok()).unwrap_or(0)];
    let _ = reader.read_exact(&mut body);
    let (status, body) = if head.contains(" /v1/health") {
        ("200 OK", r#"{"ok":true,"providerId":"kiki-uu-remote"}"#.to_owned())
    } else if head.contains(" /v1/targets") {
        let targets = REMOTES.lock().unwrap_or_else(PoisonError::into_inner);
        ("200 OK", format!(r#"{{"ok":true,"targets":[{}]}}"#, *targets))
    } else if !head.starts_with("POST") {
        ("405 Method Not Allowed", String::new())
    } else if of("authorization").as_deref() != Some(&format!("Bearer {TOKEN}")) {
        ("401 Unauthorized", String::new())
    } else {
        mcp(&serde_json::from_slice(&body).unwrap_or_default())
    };
    let _ = write!(
        reader.into_inner(),
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
}

/// An MCP server with two tools.
fn mcp(request: &serde_json::Value) -> (&'static str, String) {
    let Some(id) = request.get("id") else {
        return ("202 Accepted", String::new());
    };
    drop(SILENT.lock().unwrap_or_else(PoisonError::into_inner));
    let tool = |name: &str| {
        serde_json::json!({ "name": name, "description": name, "inputSchema": { "type": "object" } })
    };
    let result = match request["method"].as_str() {
        Some("initialize") => serde_json::json!({
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "docs", "version": "2.0.0" },
        }),
        Some("tools/list") => serde_json::json!({ "tools": [tool("search_docs"), tool("open_doc")] }),
        _ => serde_json::json!({}),
    };
    let answer = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
    ("200 OK", answer.to_string())
}

/// Lets `adb connect` reach a phone at `address` from now on.
fn reach(address: &str) {
    std::fs::write(machine().dir.join("reachable.txt"), format!("{address}{EOL}")).unwrap();
}

/// While it is there, `adb connect` gives no answer.
struct Held(PathBuf);

impl Held {
    fn now() -> Self {
        let held = machine().dir.join("held.txt");
        std::fs::write(&held, "").unwrap();
        Self(held)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Puts `around` in place. One test at a time has the machine.
fn with(around: Around) -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    let machine = machine();
    let turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    *REMOTES.lock().unwrap_or_else(PoisonError::into_inner) = around.remotes.unwrap_or_default();
    let lease = machine.dir.join("bus/provider.json");
    let _ = std::fs::remove_file(&lease);
    if around.remotes.is_some() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
        std::fs::write(
            lease,
            format!(
                r#"{{"protocol":"kiki.cua.provider.v1","providerId":"kiki-uu-remote","displayName":"测试远程服务","endpoint":"http://127.0.0.1:{}","authToken":"0123456789abcdef0123","updatedAtMs":{now},"ttlMs":600000}}"#,
                machine.port,
            ),
        )
        .unwrap();
    }
    std::fs::write(
        machine.dir.join("phones.txt"),
        format!("List of devices attached{EOL}{}{EOL}", around.phones),
    )
    .unwrap();
    reach(around.reachable);
    let _ = std::fs::remove_file(machine.dir.join("uuyc-cli"));
    if let Some(list) = around.paired {
        script(&machine.dir, "uuyc-cli", "", &format!("[ \"$2\" = status ] && echo '[]' && exit\n{list}"));
    }
    for (name, text) in [("browser.txt", around.browser), ("adb-error.txt", around.adb_error)] {
        let file = machine.dir.join(name);
        let _ = std::fs::remove_file(&file);
        if let Some(text) = text {
            std::fs::write(file, text).unwrap();
        }
    }
    turn
}

/// The page, once it has looked around.
fn devices(config: &str) -> Result<Running, String> {
    let mut on = settings_at(Page::Devices, config);
    looked(&mut on)?;
    Ok(on)
}

fn looked(on: &mut Running) -> Result<(), String> {
    on.ui.wait_until("a look around", SOON, |s| {
        s.enabled("label:刷新设备") == Ok(true) && !s.shows("正在检测…")
    })
}

/// Keeping a device has the page look around again on its own, which the button waits for.
fn refresh(on: &mut Running) -> Result<(), String> {
    let until = Instant::now() + SOON;
    loop {
        looked(on)?;
        match on.ui.press("刷新设备") {
            Err(_) if Instant::now() < until => {}
            pressed => return pressed.map(drop),
        }
    }
}

/// Until the permissions have been judged by what there is.
fn judged(on: &mut Running) -> Result<(), String> {
    on.ui.wait_until("the permissions judged", SOON, |s| {
        s.enabled("label:允许 SkyDive 使用读取剪贴板") == Ok(false)
    })
}

fn stored_keys(on: &Running) -> String {
    std::fs::read_to_string(on.config_path().with_file_name("env")).unwrap_or_default()
}

/// Until `key` is not stored any more.
fn key_goes(on: &Running, key: &str) {
    let until = Instant::now() + SOON;
    while stored_keys(on).contains(key) {
        assert!(Instant::now() < until, "the key stayed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

const LAB: &str = r#"{"id":"vnc:10.0.0.5:5900","label":"实验室主机","transport":"vnc","online":true,"state":"active","dimensions":{"width":1920,"height":1080}}"#;

#[test]
fn what_is_found_shows_as_it_is() -> Result<(), String> {
    let _machine = with(Around {
        remotes: Some(concat!(
            r#"{"id":"vnc:10.0.0.5:5900","label":"实验室主机","transport":"vnc","online":true,"state":"active"},"#,
            r#"{"id":"pve:host:103","label":"虚拟机","transport":"pve","online":true,"takeoverActive":true}"#,
        )),
        phones: "R5CT device model:Pixel_8\r\nHUAWEI1 unauthorized",
        browser: Some("1.4.2"),
        ..Around::default()
    });
    let mut on = devices(
        "[targets.devices.old]\nkind = \"android\"\nlabel = \"旧手机\"\nserial = \"192.168.1.20:5555\"\n\
         [targets.devices.seat]\nkind = \"isolated\"\nlabel = \"席位\"\nserial = \"seat-1\"\n",
    )?;
    judged(&mut on)?;
    let screen = on.ui.screen();
    for shown in [
        "测试远程服务",
        "服务已连接",
        "可以使用",
        "需要你处理",
        "pve:host:103 · 有人正在操作这台电脑，结束接管后 AI 才能继续。",
        "HUAWEI1 · 请在手机上允许这台电脑进行 USB 调试。",
        "192.168.1.20:5555 · 手机没有连上，请确认它与电脑在同一网络并已打开无线调试。",
        "重新连接",
        "不支持",
        "seat-1 · 未支持：这个版本还不能在隔离桌面里执行操作。",
        "v1.4.2",
    ] {
        assert!(screen.shows(shown), "{shown}: {:#?}", screen.texts());
    }
    // What works needs no reason.
    for never in ["没有检测到手机。", "没有检测到远程电脑。", "没有检测到 Ego 浏览器。"] {
        assert!(!screen.shows(never), "{never}");
    }
    Ok(())
}

#[test]
fn a_kept_device_is_not_a_connected_one() -> Result<(), String> {
    let _machine = with(Around::default());
    let mut on = devices(
        "[targets.devices.lab]\nkind = \"remote\"\nlabel = \"机房主机\"\nserial = \"vnc:10.0.0.9:5900\"\n",
    )?;
    judged(&mut on)?;
    let screen = on.ui.screen();
    assert!(screen.shows("机房主机"));
    for never in ["可以使用", "已连接", "重新连接", "添加远程电脑"] {
        assert!(!screen.shows(never), "{never}: {:#?}", screen.texts());
    }
    for shown in [
        "未连接",
        "没有检测到手机，用数据线连上并打开 USB 调试后会自动出现。",
        "没有检测到手机。",
        "没有检测到 Ego 浏览器。",
        "还没有添加或启用 MCP 服务。",
        "本机控制服务未连接。",
        "暂未添加外部 MCP 工具服务器",
    ] {
        assert!(screen.shows(shown), "{shown}: {:#?}", screen.texts());
    }

    on.ui.press("移除 机房主机")?;
    on.ui.press("确认移除")?;
    on.wait_saved("nothing kept", |c| c.targets.devices.is_empty());
    on.ui.wait_for_gone("机房主机", SOON)
}

#[test]
fn phones_that_cannot_be_looked_for_are_not_shown_as_none() -> Result<(), String> {
    let _machine = with(Around {
        adb_error: Some("cannot connect to daemon"),
        ..Around::default()
    });
    let on = devices("")?;
    let screen = on.ui.screen();
    assert!(screen.matches("text:/^查找手机失败：.*cannot connect to daemon/")?, "{:#?}", screen.texts());
    assert!(!screen.shows("没有检测到手机，用数据线连上并打开 USB 调试后会自动出现。"));
    Ok(())
}

/// The client is an `.exe` on Windows, which no script can stand in for.
#[cfg(unix)]
#[test]
fn paired_computers_say_whether_they_can_be_connected() -> Result<(), String> {
    let machine = with(Around {
        paired: Some(concat!(
            r#"echo '[{"id":"pc-1","name":"客厅电脑","status":"online"},"#,
            r#"{"id":"pc-2","name":"书房电脑","status":"offline"}]'"#,
        )),
        ..Around::default()
    });
    let mut on = devices("")?;
    let screen = on.ui.screen();
    for shown in ["客厅电脑", "书房电脑", "未连接", "不在线", "text:/请先打开那台电脑和它的 UU 远程。$/"] {
        assert!(screen.matches(shown)?, "{shown}: {:#?}", screen.texts());
    }
    drop(machine);

    let _machine = with(Around {
        paired: Some("echo 'please sign in' >&2; exit 1"),
        ..Around::default()
    });
    refresh(&mut on)?;
    on.ui.wait_for("text:/^读取 UU 远程的设备列表失败：.*please sign in/")?;
    on.ui.wait_for_gone("客厅电脑", SOON)
}

#[test]
fn a_refresh_finds_what_came_and_what_went() -> Result<(), String> {
    let machine = with(Around::default());
    let mut on = devices("")?;
    assert!(on.ui.screen().shows("没有检测到远程电脑，打开本机的远程桌面软件后会自动出现。"));
    drop(machine);
    let machine = with(Around { remotes: Some(LAB), ..Around::default() });
    refresh(&mut on)?;
    on.ui.wait_for("实验室主机")?;
    looked(&mut on)?;

    on.ui.press("保存为常用设备")?;
    on.wait_saved("the found computer", |c| {
        c.targets.devices.values().any(|d| {
            d.kind == TargetDeviceKind::Remote
                && d.label == "实验室主机"
                && d.resource_id.as_deref() == Some("vnc:10.0.0.5:5900")
        })
    });
    // Looked for again as the one that is kept, and still there.
    on.ui.wait_for("移除 实验室主机")?;
    looked(&mut on)?;
    assert!(on.ui.screen().shows("可以使用"));
    drop(machine);
    let _machine = with(Around::default());
    refresh(&mut on)?;
    on.ui.wait_for_gone("可以使用", SOON)?;
    assert!(on.ui.screen().shows("实验室主机"));
    Ok(())
}

#[test]
fn a_wireless_phone_is_kept_once_it_is_connected() -> Result<(), String> {
    const AT: &str = "192.168.1.20:5555";
    let _machine = with(Around { reachable: AT, ..Around::default() });
    let mut on = devices("")?;
    on.ui.press("添加无线手机")?;
    on.ui.press("连接并保存")?;
    on.ui.wait_for("请填手机无线调试里显示的 IP 地址和端口，例如 192.168.1.20:5555。")?;
    on.ui.type_text("label:无线地址", "192.168.1.9:5555")?;
    on.ui.press("连接并保存")?;
    on.ui.wait_for("text:/^手机没有连上，.*（failed to connect to 192.168.1.9:5555）。$/")?;
    assert!(on.app.load_config().targets.devices.is_empty());

    on.ui.clear("label:无线地址")?;
    on.ui.type_text("label:无线地址", AT)?;
    on.ui.submit("label:无线地址")?;
    on.wait_saved("the phone under the name of its model", |c| {
        c.targets.devices.values().any(|d| {
            d.kind == TargetDeviceKind::Android
                && d.label.starts_with("Pixel_8")
                && d.serial.as_deref() == Some(AT)
        })
    });
    on.ui.wait_for_gone("label:无线地址", SOON)?;
    on.ui.wait_for("可以使用")?;

    // The same phone under another name is the same entry.
    on.ui.press("添加无线手机")?;
    on.ui.type_text("label:设备名称", "备用机")?;
    on.ui.type_text("label:无线地址", AT)?;
    on.ui.press("连接并保存")?;
    on.wait_saved("its new name", |c| {
        c.targets.devices.len() == 1 && c.targets.devices.values().all(|d| d.label == "备用机")
    });

    on.ui.press("移除 备用机")?;
    on.ui.press("取消")?;
    on.ui.press("移除 备用机")?;
    on.ui.press("确认移除")?;
    on.wait_saved("nothing kept", |c| c.targets.devices.is_empty());
    on.ui.wait_for_gone("备用机", SOON)?;
    // Let go of, not disconnected.
    on.ui.wait_for("保存为常用设备")
}

#[test]
fn a_kept_wireless_phone_is_connected_again() -> Result<(), String> {
    let _machine = with(Around::default());
    let mut on = devices(
        "[targets.devices.phone]\nkind = \"android\"\nlabel = \"测试机\"\nserial = \"192.168.1.20:5555\"\n\
         [targets.devices.cable]\nkind = \"android\"\nlabel = \"有线机\"\nserial = \"R5CT\"\n",
    )?;
    assert_eq!(on.ui.screen().count("label:重新连接")?, 1, "only the wireless one");
    on.ui.press("重新连接")?;
    on.ui.wait_for("text:/^手机没有连上，.*（failed to connect to 192.168.1.20:5555）。$/")?;

    reach("192.168.1.20:5555");
    on.ui.press("重新连接")?;
    on.ui.wait_for("可以使用")?;
    on.ui.wait_for_gone("重新连接", SOON)?;
    assert!(!on.ui.screen().matches("text:/failed to connect/")?);
    Ok(())
}

#[test]
fn a_wireless_phone_is_seen_to_though_the_page_was_left() -> Result<(), String> {
    const AT: &str = "192.168.1.20:5555";
    let _machine = with(Around { reachable: AT, ..Around::default() });
    let mut on = devices("")?;
    on.ui.press("添加无线手机")?;
    on.ui.type_text("label:无线地址", AT)?;
    let held = Held::now();
    on.ui.press("连接并保存")?;
    on.leave()?;
    drop(held);
    on.wait_saved("the phone", |c| {
        c.targets.devices.values().any(|d| d.serial.as_deref() == Some(AT))
    });

    reach("");
    std::fs::write(machine().dir.join("phones.txt"), format!("List of devices attached{EOL}")).unwrap();
    on.ui.press("role:button[设备与工具]")?;
    looked(&mut on)?;
    let held = Held::now();
    on.ui.press("重新连接")?;
    on.leave()?;
    drop(held);
    on.ui.wait_for("text:/^重新连接手机时出错：手机没有连上/")?;
    Ok(())
}

#[test]
fn a_refused_device_stays_in_its_form_and_holds_up_nothing() -> Result<(), String> {
    const AT: &str = "192.168.1.20:5555";
    let _machine = with(Around { reachable: AT, ..Around::default() });
    let mut on = devices("")?;
    on.ui.press("添加无线手机")?;
    on.ui.type_text("label:设备名称", "sk-notaname")?;
    on.ui.type_text("label:无线地址", AT)?;
    on.ui.press("连接并保存")?;
    on.ui.press("label:允许读取文件")?;
    on.wait_saved("the switch", |c| !c.chat.tools.enable_read_builtins);
    on.ui.wait_for("text:/^没有保存：.*疑似包含密钥$/")?;
    assert_eq!(on.ui.screen().input_text("label:设备名称")?, Some("sk-notaname"));
    assert!(on.app.load_config().targets.devices.is_empty());

    on.ui.clear("label:设备名称")?;
    on.ui.type_text("label:设备名称", "测试机")?;
    on.ui.press("连接并保存")?;
    on.wait_saved("the phone", |c| c.targets.devices.values().any(|d| d.label == "测试机"));
    Ok(())
}

#[test]
fn the_workspace_and_the_browser_save() -> Result<(), String> {
    let _machine = with(Around::default());
    let mut on = devices("")?;
    on.ui.type_text("label:工作目录", "  /work  ")?;
    on.ui.submit("label:工作目录")?;
    on.wait_saved("the folder", |c| c.chat.tools.workspace_root.as_deref() == Some("/work"));
    on.ui.clear("label:工作目录")?;
    on.ui.submit("label:工作目录")?;
    on.wait_saved("no folder", |c| c.chat.tools.workspace_root.is_none());

    for label in ["允许修改或创建文件", "允许运行终端命令", "允许向我发送消息"] {
        on.ui.press(&format!("label:{label}"))?;
    }
    on.wait_saved("three switches", |c| {
        let t = &c.chat.tools;
        !t.enable_write_builtins && !t.enable_run_command && !t.enable_host_delivery && t.enable_read_builtins
    });

    on.ui.press("不设上限")?;
    on.wait_saved("no limit", |c| c.tools.ego.timeout_ms == 0);
    on.ui.press("label:允许向我发送消息")?;
    on.wait_saved("still no limit after another change", |c| {
        c.chat.tools.enable_host_delivery && c.tools.ego.timeout_ms == 0
    });
    Ok(())
}

#[test]
fn a_remote_server_is_added_limited_and_removed_with_its_key() -> Result<(), String> {
    let _machine = with(Around::default());
    let mut on = devices("")?;
    on.ui.press("添加 MCP 服务器")?;
    on.ui.press("远程连接")?;
    on.ui.type_text("label:服务器名称", "Docs")?;
    on.ui.type_text("label:服务器地址", "mcp.example.com")?;
    on.ui.type_text("label:访问令牌 / 密钥", TOKEN)?;
    on.ui.press("添加服务器")?;
    on.ui.wait_for("服务器地址需以 http:// 或 https:// 开头。")?;
    on.ui.clear("label:服务器地址")?;
    on.ui.type_text("label:服务器地址", "https://mcp.example.com")?;
    on.ui.press("添加服务器")?;
    on.wait_saved("the server and the name of its key", |c| {
        c.tools.mcp.servers.get("docs").is_some_and(|s| {
            s.enabled
                && s.transport == McpTransportKind::Http
                && s.url.as_deref() == Some("https://mcp.example.com")
                && s.credential_ref.as_deref() == Some("MCP_DOCS_API_KEY")
        })
    });
    assert!(stored_keys(&on).contains(TOKEN));
    assert!(!std::fs::read_to_string(on.config_path()).unwrap().contains(TOKEN));
    // Saved is not connected.
    on.ui.wait_for("还没有连接，开始对话或测试连接时会连上。")?;
    assert!(!on.ui.screen().shows("已连接"));

    on.ui.press("密钥与工具")?;
    on.ui.wait_for("全部工具都可用")?;
    on.ui.type_text("label:只用这些工具", "search_docs")?;
    on.ui.press("添加")?;
    on.wait_saved("the one tool", |c| c.tools.mcp.servers["docs"].allowed_tools == ["search_docs"]);
    on.ui.press("移除工具 search_docs")?;
    on.wait_saved("every tool", |c| c.tools.mcp.servers["docs"].allowed_tools.is_empty());

    on.ui.press("label:允许 SkyDive 使用外部 MCP 工具服务器")?;
    on.wait_saved("the permission", |c| {
        c.tools.permissions.get("skydive").and_then(|t| t.get("mcp_external_tools")) == Some(&false)
    });
    on.ui.press("label:启用 Docs")?;
    on.wait_saved("the server off", |c| !c.tools.mcp.servers["docs"].enabled);
    on.ui.wait_for("已停用")?;
    on.ui.wait_for("还没有添加或启用 MCP 服务。")?;

    on.ui.press("移除 Docs")?;
    on.ui.press("确认删除")?;
    on.wait_saved("no server", |c| c.tools.mcp.servers.is_empty());
    key_goes(&on, TOKEN);
    Ok(())
}

#[test]
fn a_local_server_gets_its_keys_in_its_environment() -> Result<(), String> {
    let _machine = with(Around::default());
    let mut on = devices("")?;
    on.ui.press("添加 MCP 服务器")?;
    on.ui.press("添加服务器")?;
    on.ui.wait_for("请填写服务器名称与启动命令或地址。")?;
    on.ui.type_text("label:服务器名称", "GitHub 工具")?;
    on.ui.type_text("label:启动命令与参数", r#"npx -y "C:\My Files\server.js""#)?;
    on.ui.type_text("label:访问令牌 / 密钥", "first-secret-value")?;
    on.ui.press("添加服务器")?;
    on.ui.wait_for("环境变量名与密钥需要同时填写。")?;
    on.ui.type_text("label:环境变量名", "GITHUB_TOKEN")?;
    on.ui.press("添加服务器")?;
    on.wait_saved("the server and where its key goes", |c| {
        c.tools.mcp.servers.get("github").is_some_and(|s| {
            s.command.as_deref() == Some("npx")
                && s.args == ["-y", r"C:\My Files\server.js"]
                && s.env_refs.get("GITHUB_TOKEN").map(String::as_str) == Some("MCP_GITHUB_GITHUB_TOKEN")
        })
    });
    assert!(stored_keys(&on).contains("first-secret-value"));

    on.ui.press("密钥与工具")?;
    on.ui.type_text("label:新环境变量名", "TEAM_ID")?;
    on.ui.type_text("label:新环境变量的密钥", "second-secret-value")?;
    on.ui.press("保存密钥")?;
    on.wait_saved("a second variable", |c| c.tools.mcp.servers["github"].env_refs.len() == 2);

    // A server that names a key which is not there would never start.
    on.ui.wait_until("both keys", SOON, |s| s.count("label:清除已存密钥") == Ok(2))?;
    on.ui.press("label:清除已存密钥 >> nth=0")?;
    on.wait_saved("only the key that is left", |c| {
        c.tools.mcp.servers["github"].env_refs.keys().eq(["TEAM_ID"])
    });
    key_goes(&on, "first-secret-value");
    Ok(())
}

#[test]
fn a_server_is_added_with_its_key_though_the_page_was_left() -> Result<(), String> {
    let _machine = with(Around::default());
    let mut on = devices("")?;
    let add = |on: &mut Running| {
        on.ui.press("添加 MCP 服务器")?;
        on.ui.press("远程连接")?;
        on.ui.type_text("label:服务器名称", "Docs")?;
        on.ui.type_text("label:服务器地址", "https://mcp.example.com")?;
        on.ui.type_text("label:访问令牌 / 密钥", TOKEN)?;
        let held = on.hold("env");
        on.ui.press("添加服务器")?;
        on.leave()?;
        Ok::<_, String>(held)
    };
    let held = add(&mut on)?;
    on.keys_work(false);
    drop(held);
    on.ui.wait_for("text:/^服务器没有添加：保存密钥失败/")?;
    assert!(on.app.load_config().tools.mcp.servers.is_empty());

    on.keys_work(true);
    on.ui.press("role:button[设备与工具]")?;
    looked(&mut on)?;
    drop(add(&mut on)?);
    on.wait_saved("the server and the name of its key", |c| {
        c.tools.mcp.servers.get("docs").is_some_and(|s| s.credential_ref.is_some())
    });
    assert!(stored_keys(&on).contains(TOKEN));
    Ok(())
}

/// A page with the made up MCP server saved as `id`, and with its key when
/// `keyed`. Connections are the process's: each test has an id of its own.
fn with_docs(id: &str, keyed: bool) -> Result<Running, String> {
    let dir = tempfile::tempdir().unwrap();
    let port = machine().port;
    let key = format!("MCP_{}_API_KEY", id.to_uppercase());
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "[tools.mcp.servers.{id}]\nname = \"Docs\"\ntransport = \"http\"\n\
             url = \"http://127.0.0.1:{port}/mcp\"\ncredential_ref = \"{key}\"\n",
        ),
    )
    .unwrap();
    if keyed {
        EnvFileStore::new(dir.path().join("env")).store(&key, &SecretValue::new(TOKEN)).unwrap();
    }
    let mut on = settings_in(dir, Page::Devices);
    looked(&mut on)?;
    Ok(on)
}

#[test]
fn a_test_shows_whether_a_server_connects() -> Result<(), String> {
    let _machine = with(Around::default());
    let mut on = with_docs("tried", true)?;
    on.ui.wait_for("还没有连接，开始对话或测试连接时会连上。")?;
    let silent = SILENT.lock().unwrap_or_else(PoisonError::into_inner);
    on.ui.press("测试连接")?;
    on.ui.wait_for("正在测试…")?;
    assert!(on.ui.screen().shows("正在连接"));
    assert!(!on.ui.screen().enabled("label:正在测试…")?);
    drop(silent);
    on.ui.wait_for("已连接")?;
    on.ui.wait_for("text:/可用 2 个工具$/")?;
    on.ui.wait_for_gone("还没有连接，开始对话或测试连接时会连上。", SOON)?;

    // Of a server that is off the list says only that; the test says the rest.
    on.ui.press("label:启用 Docs")?;
    on.ui.wait_for("已停用")?;
    on.ui.press("密钥与工具")?;
    on.ui.type_text("label:只用这些工具", "open_doc")?;
    on.ui.press("添加")?;
    on.ui.press("测试连接")?;
    on.ui.wait_for("text:/可用 1 个工具，服务共提供 2 个$/")?;
    assert!(on.ui.screen().shows("已停用"));
    Ok(())
}

#[test]
fn a_server_a_conversation_connects_shows_as_connected() -> Result<(), String> {
    let _machine = with(Around::default());
    let mut on = with_docs("borrowed", true)?;
    on.ui.wait_for("还没有连接，开始对话或测试连接时会连上。")?;
    let silent = SILENT.lock().unwrap_or_else(PoisonError::into_inner);
    let app = on.app.clone();
    on.app.spawn(async move { commands::test_mcp_connection(&app, "borrowed").await });
    on.ui.wait_for("正在连接")?;
    drop(silent);
    on.ui.wait_for("已连接")?;
    on.ui.wait_for("text:/可用 2 个工具$/")
}

#[test]
fn a_server_that_does_not_connect_says_why() -> Result<(), String> {
    let _machine = with(Around::default());
    let mut on = with_docs("keyless", false)?;
    on.ui.wait_for("连接失败")?;
    on.ui.wait_for("text:/^没有找到凭据 MCP_KEYLESS_API_KEY/")?;
    // Without its key it asks for one; with the key it only waits to be tried.
    on.ui.press("密钥与工具")?;
    on.ui.type_text("label:访问令牌 / 密钥", TOKEN)?;
    on.ui.submit("label:访问令牌 / 密钥")?;
    on.ui.wait_for_gone("连接失败", SOON)?;
    on.ui.press("测试连接")?;
    on.ui.wait_for("已连接")?;

    // The backend lets go of a key that is removed.
    on.ui.press("label:清除已存密钥")?;
    on.wait_saved("no name of a key", |c| c.tools.mcp.servers["keyless"].credential_ref.is_none());
    key_goes(&on, TOKEN);
    on.ui.wait_for_gone("已连接", SOON)?;
    on.ui.press("测试连接")?;
    on.ui.wait_for("连接失败")?;
    Ok(())
}

/// What the backend says of the permissions.
fn capabilities(on: &Running) -> Vec<ToolCapabilityReport> {
    let (tell, told) = mpsc::channel();
    let app = on.app.clone();
    on.app.spawn(async move { tell.send(commands::probe_tool_capabilities(&app).await) });
    told.recv_timeout(SOON).unwrap().unwrap()
}

#[test]
fn a_permission_is_a_choice_unless_nothing_would_use_it() -> Result<(), String> {
    let _machine = with(Around::default());
    let mut on = devices("")?;
    judged(&mut on)?;
    let (screen, reports) = (on.ui.screen(), capabilities(&on));
    // Everything is allowed until the user switches it off.
    let allowed = |label: &str| {
        screen.accessibility_state(label).map(|s| s.checked == Some(Checked::True))
    };
    let (skydive, chat) = ("label:/^允许 SkyDive 使用/", "label:/^允许通用对话使用/");
    for all in [skydive, chat] {
        assert_eq!(screen.count(all)?, reports.len());
        for (n, _) in reports.iter().enumerate() {
            let one = format!("{all} >> nth={n}");
            assert_eq!(allowed(&one)?, screen.enabled(&one)?, "{one}");
        }
    }
    let supported = reports.iter().filter(|r| r.supported);
    assert!(supported.flat_map(|r| r.allowed.values()).all(|allowed| *allowed));

    // It cannot be used now, which is no reason not to decide.
    assert!(on.ui.screen().shows("本机控制服务未连接。"));
    on.ui.press("label:允许通用对话使用本机电脑控制")?;
    on.ui.press("label:允许 SkyDive 使用列举桌面窗口")?;
    on.wait_saved("each engine's own permission", |c| {
        let of = |engine: &str, tool: &str| {
            c.tools.permissions.get(engine).and_then(|t| t.get(tool)).copied()
        };
        of("chat", "desktop_input") == Some(false)
            && of("skydive", "desktop_input").is_none()
            && of("skydive", "window_list") == Some(false)
    });

    let screen = on.ui.screen();
    for tool in ["读取剪贴板", "写入剪贴板", "隔离桌面"] {
        assert!(!screen.enabled(&format!("label:允许 SkyDive 使用{tool}"))?, "{tool}");
        assert!(!screen.enabled(&format!("label:允许通用对话使用{tool}"))?, "{tool}");
    }
    assert!(screen.shows("未支持：AI 还没有读写剪贴板的工具。"));
    Ok(())
}

#[test]
fn local_programs_are_listed_as_configured() -> Result<(), String> {
    let _machine = with(Around::default());
    let mut on = devices(
        "[uplinks.helper]\nenabled = true\nkind = \"acp\"\nexecutable = \"/opt/helper\"\n",
    )?;
    on.ui.wait_for("已配置 1 项")?;
    on.ui.press("本地协作程序")?;
    on.ui.wait_for("/opt/helper")?;
    assert!(on.ui.screen().shows("helper"));
    Ok(())
}
