//! The SkyDive page, as a user works it. The service is a server of the test's
//! own on 127.0.0.1; no browser is opened.

mod support;

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use divekit_contract::{ExecutionMode, MonitorInfo, Rect};
use divekit_desktop::{CoreDaemonServer, spawn_core_ipc_server};
use kiki_dive_runtime::{
    config::{SkydiveAccessMethod, SkydiveCursorSpeed, SkydiveMediaMode},
    control::core_runtime::{CoreControlConfig, CoreControlHandle},
    desktop::FakeDesktop,
};
use kiki_desktop_core::{
    DesktopApp,
    skydive_oauth::{CodexOAuthEndpoints, cancel_login, start_login_with_endpoints},
};
use kiki_dive::nav::Page;
use nsh_core::prelude::*;
use nsh_testing::DragOptions;
use support::{Running, settings_at};

const SOON: Duration = Duration::from_secs(10);
const RELAY: &str = "[skydive]\naccess_method = \"relay\"\n";

/// Answers every request with what `answer` gives for its path and its
/// `authorization`. Gives its address.
fn service(answer: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let answer = answer.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).ok();
                let (mut key, mut length) = (String::new(), 0_usize);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        match name.to_ascii_lowercase().as_str() {
                            "authorization" => key = value.trim().to_owned(),
                            "content-length" => length = value.trim().parse().unwrap_or(0),
                            _ => {}
                        }
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).ok();
                let path = first.split(' ').nth(1).unwrap_or_default();
                let (status, body) = answer(path, &key);
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .ok();
            });
        }
    });
    address
}

/// An address nobody listens at.
fn nowhere() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

fn good_relay() -> String {
    service(|path, key| {
        if key != "Bearer relay-key-1234" {
            return (401, "{}".to_owned());
        }
        if path.starts_with("/backend-api/wham/usage") {
            (200, r#"{"secondary_window":{"used_percent":42.5}}"#.to_owned())
        } else {
            (200, r#"{"selection":{"available":true,"aeon_id":"a"}}"#.to_owned())
        }
    })
}

#[test]
fn a_relay_is_saved_once_it_answers() -> Result<(), String> {
    let relay = good_relay();
    let mut on = settings_at(Page::SkyDive, RELAY);
    on.ui.wait_for("未配置")?;
    on.ui.type_text("label:中转地址", &format!("{relay}/"))?;
    on.ui.type_text("label:中转密钥", "relay-key-1234")?;
    on.ui.press("验证并保存")?;
    on.wait_saved("the relay", |c| c.ui.skydive_gateway.base_url == relay);
    on.ui.wait_for("已就绪")?;
    on.ui.wait_for_gone("role:button[取消]", SOON)?;

    on.ui.wait_for("查看使用量")?;
    on.ui.press("查看使用量")?;
    on.ui.wait_for("text:/使用量（刚刚）：已用 42.5%/")?;
    on.ui.press("刷新账号关联")?;
    on.ui.wait_for("text:/账号默认关联（刚刚）：已关联/")?;

    // What was found is about the connection as it was.
    on.ui.press("本机账号登录")?;
    on.wait_saved("the account", |c| {
        c.skydive.access_method == SkydiveAccessMethod::LocalOauth
    });
    on.ui.press("中转服务")?;
    on.ui.wait_for("已配置")?;
    assert_eq!(on.ui.screen().matches("text:/已用 42.5%/"), Ok(false));
    on.ui.press("检查连接")?;
    on.ui.wait_for("已就绪")?;
    Ok(())
}

/// A service on this computer that knows nothing of the settings.
fn run_another_service(on: &Running) {
    let endpoint = on.app.ipc_endpoint.clone();
    let (done, wait) = std::sync::mpsc::channel();
    on.app.spawn(async move {
        let desktop = FakeDesktop::with_monitors(vec![MonitorInfo {
            id: "only".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }])
        .unwrap();
        let control = CoreControlHandle::start(
            CoreControlConfig {
                execution_mode: ExecutionMode::DryRun,
                ..CoreControlConfig::default()
            },
            Arc::new(desktop),
        )
        .await
        .unwrap();
        let serving = spawn_core_ipc_server(endpoint, CoreDaemonServer::new(control, None)).unwrap();
        done.send(()).unwrap();
        serving.await.ok();
    });
    wait.recv_timeout(SOON).unwrap();
}

#[test]
fn a_relay_saved_but_not_taken_up_says_so() -> Result<(), String> {
    let relay = good_relay();
    let mut on = settings_at(Page::SkyDive, RELAY);
    run_another_service(&on);
    on.ui.type_text("label:中转地址", &relay)?;
    on.ui.type_text("label:中转密钥", "relay-key-1234")?;
    on.ui.press("验证并保存")?;
    on.wait_saved("the relay", |c| c.ui.skydive_gateway.base_url == relay);
    on.ui
        .wait_for("text:/中转服务认证通过.*设置已保存，但运行中的服务还没用上：/")?;
    on.ui.wait_for("已就绪")?;
    Ok(())
}

#[test]
fn a_relay_that_refuses_changes_nothing() -> Result<(), String> {
    let relay = service(|_, _| (401, "{}".to_owned()));
    let mut on = settings_at(Page::SkyDive, RELAY);
    on.ui.type_text("label:中转地址", &relay)?;
    on.ui.type_text("label:中转密钥", "wrong-key")?;
    on.ui.press("验证并保存")?;
    on.ui.wait_for("text:/中转服务拒绝了当前凭据/")?;
    assert_eq!(on.app.load_config().ui.skydive_gateway.base_url, "");
    assert_eq!(on.ui.screen().input_text("label:中转地址")?, Some(relay.as_str()));

    // Nor does it keep the rest from being saved.
    on.ui.press("会话")?;
    on.ui.press("14 天")?;
    on.wait_saved("14 days", |c| c.skydive.history_retention_days == 14);
    Ok(())
}

#[test]
fn what_became_of_a_relay_is_told_after_the_page_was_left() -> Result<(), String> {
    let silent = Arc::new(Mutex::new(()));
    let wait = silent.clone();
    let relay = service(move |_, key| {
        drop(wait.lock());
        (if key == "Bearer relay-key-1234" { 200 } else { 401 }, "{}".to_owned())
    });
    let mut on = settings_at(Page::SkyDive, RELAY);
    run_another_service(&on);
    let save_and_leave = |on: &mut Running, key: &str| {
        on.ui.type_text("label:中转地址", &relay)?;
        on.ui.type_text("label:中转密钥", key)?;
        let held = silent.lock().unwrap();
        on.ui.press("验证并保存")?;
        on.leave()?;
        drop(held);
        Ok::<_, String>(())
    };
    save_and_leave(&mut on, "wrong-key")?;
    on.ui.wait_for("text:/^中转设置没有保存：中转服务拒绝了当前凭据/")?;
    assert_eq!(on.app.load_config().ui.skydive_gateway.base_url, "");

    on.ui.press("role:button[SkyDive]")?;
    on.ui.wait_for("label:中转地址")?;
    save_and_leave(&mut on, "relay-key-1234")?;
    on.wait_saved("the relay", |c| c.ui.skydive_gateway.base_url == relay);
    on.ui.wait_for("设置已保存，但运行中的服务没有全部采用")?;
    Ok(())
}

#[test]
fn a_relay_out_of_reach_says_so() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, RELAY);
    on.ui.type_text("label:中转地址", &nowhere())?;
    on.ui.type_text("label:中转密钥", "relay-key-1234")?;
    on.ui.press("验证并保存")?;
    on.ui
        .wait_for_within("text:/请检查(网络|服务地址)/", Duration::from_secs(40))?;
    on.ui.wait_for("验证并保存")?;
    assert_eq!(on.app.load_config().ui.skydive_gateway.base_url, "");
    Ok(())
}

#[test]
fn a_relay_is_looked_over_before_it_is_tried() -> Result<(), String> {
    let mut on = settings_at(
        Page::SkyDive,
        "[skydive]\naccess_method = \"relay\"\n[ui.skydive_gateway]\nbase_url = \"https://old.example.com\"\n",
    );
    on.ui.press("验证并保存")?;
    on.ui.wait_for("请输入中转密钥。")?;
    on.ui.clear("label:中转地址")?;
    on.ui.type_text("label:中转地址", "http://relay.example.com")?;
    on.ui.press("验证并保存")?;
    on.ui
        .wait_for("公网地址请使用 HTTPS；本机及局域网地址允许使用 HTTP。")?;
    on.ui.press("role:button[取消]")?;
    on.ui.wait_for_gone("text:/公网地址请使用/", SOON)?;
    assert_eq!(
        on.ui.screen().input_text("label:中转地址")?,
        Some("https://old.example.com")
    );
    Ok(())
}

#[test]
fn a_kept_key_is_not_sent_to_a_new_address() -> Result<(), String> {
    let relay = good_relay();
    let mut on = settings_at(Page::SkyDive, RELAY);
    on.ui.type_text("label:中转地址", &relay)?;
    on.ui.type_text("label:中转密钥", "relay-key-1234")?;
    on.ui.press("验证并保存")?;
    on.ui.wait_for("已就绪")?;
    on.ui.wait_for("清除已存密钥")?;
    on.ui.type_text("label:中转地址", "/other")?;
    on.ui.press("验证并保存")?;
    on.ui
        .wait_for("中转地址已更改，请重新输入并验证中转密钥。")?;
    on.ui.press("role:button[取消]")?;
    on.ui.press("清除已存密钥")?;
    on.ui.wait_for("未配置")?;
    Ok(())
}

#[test]
fn how_media_travels_is_the_relays_to_choose() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    on.ui.wait_for("直连")?;
    on.ui.wait_for("不适用")?;
    on.ui
        .wait_for("用账号登录时固定直连，登录凭据不会交给中继。")?;
    assert!(!on.ui.screen().enabled("label:音画传输")?);
    on.ui.press("中转服务")?;
    on.ui.wait_for("中继")?;
    on.ui.wait_for_gone("不适用", SOON)?;
    on.ui.press("label:音画传输")?;
    on.ui.press("跟随服务")?;
    on.wait_saved("the service's way", |c| {
        c.ui.skydive_gateway.media_mode == SkydiveMediaMode::ServiceDefault
    });
    Ok(())
}

/// `bytes` in base64url, unpadded.
fn base64url(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let bits = chunk
            .iter()
            .chain([0, 0].iter())
            .take(3)
            .fold(0_u32, |bits, byte| bits << 8 | u32::from(*byte));
        for i in 0..=chunk.len() {
            out.push(DIGITS[(bits >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// What the token service gives for a code: an account signed in for `seconds`,
/// and `renewal` to go on with.
fn tokens(seconds: i64, renewal: Option<&str>) -> String {
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + seconds;
    let claims = serde_json::json!({
        "email": "pilot@example.com",
        "exp": exp,
        "https://api.openai.com/auth": {
            "chatgpt_plan_type": "plus",
            "chatgpt_account_id": "acct-1",
        }
    });
    let jwt = format!(
        "{}.{}.{}",
        base64url(b"{\"alg\":\"none\"}"),
        base64url(claims.to_string().as_bytes()),
        base64url(b"signature")
    );
    serde_json::json!({ "access_token": jwt, "id_token": jwt, "refresh_token": renewal }).to_string()
}

/// No browser opens, and what the page asks by itself is asked of services of the
/// test's own: one that takes no code, and one that takes every account.
fn offline() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let token = service(|_, _| (400, "{}".to_owned()));
        let account = service(|_, _| (200, "{}".to_owned()));
        // SAFETY: always safe on Windows, where these tests run. Elsewhere no
        // other thread of this process reads these names before the page does.
        unsafe {
            std::env::set_var("RUSTCUA_NO_BROWSER", "1");
            std::env::set_var("RUSTCUA_SKYDIVE_TOKEN_URL", token);
            std::env::set_var("RUSTCUA_SKYDIVE_OAUTH_CHECK_URL", &account);
            std::env::set_var("RUSTCUA_SKYDIVE_OAUTH_BASE_URL", account);
            std::env::set_var(
                "RUSTCUA_SKYDIVE_REDIRECT_URI",
                "http://127.0.0.1:0/auth/callback",
            );
        }
    });
}

/// Starts a sign-in as the button does, but with `token` for the token service
/// and `check` for the one that takes the account or does not.
fn start(on: &Running, token: String, check: String) {
    offline();
    let app = on.app.clone();
    let (done, wait) = std::sync::mpsc::channel();
    on.app.spawn(async move {
        let started = start_login_with_endpoints(
            Some(app.clone()),
            app.config_dir.clone(),
            app.oauth_login.clone(),
            CodexOAuthEndpoints {
                token_endpoint: token,
                check_endpoint: check,
                ..CodexOAuthEndpoints::default()
            },
            false,
            false,
        )
        .await;
        done.send(started.map(|_| ())).ok();
    });
    wait.recv_timeout(SOON).unwrap().unwrap();
}

/// Where the browser is sent once the user agreed. `None` while no sign-in waits.
fn callback(app: &DesktopApp) -> Option<String> {
    let held = app.oauth_login.lock().unwrap();
    let held = held.as_ref()?;
    Some(format!(
        "{}?code=the-code&state={}",
        held.endpoints.redirect_uri, held.state
    ))
}

/// Gives up the sign-in still waiting when the test ends: its listener would keep
/// the backend from going away.
struct GiveUp(DesktopApp);

impl Drop for GiveUp {
    fn drop(&mut self) {
        cancel_login(&self.0.oauth_login);
    }
}

fn paste(on: &mut Running, field: &str, text: String) -> Result<(), String> {
    let mut content = PasteEvent::default();
    content.text = text;
    on.ui.paste(field, &content)
}

/// Signs in with an account that the service at `check` is asked about.
fn sign_in(on: &mut Running, check: String) -> Result<(), String> {
    start(on, service(|_, _| (200, tokens(3_600, None))), check);
    finish(on)?;
    on.ui.wait_for("pilot@example.com")?;
    on.ui.wait_for_gone("授权链接", SOON)
}

/// Pastes back what the browser was sent to.
fn finish(on: &mut Running) -> Result<(), String> {
    on.ui.wait_for("授权链接")?;
    let answer = callback(&on.app).unwrap();
    paste(on, "label:回调链接", answer)?;
    on.ui.press("完成登录")
}

#[test]
fn an_account_signs_in_with_the_link_pasted_back() -> Result<(), String> {
    let asked = Arc::new(AtomicBool::new(false));
    let answers = asked.clone();
    let check = service(move |_, _| {
        while !answers.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
        }
        (200, "{}".to_owned())
    });
    let mut on = settings_at(Page::SkyDive, "");
    on.ui.wait_for("生成授权链接")?;
    start(&on, service(|_, _| (200, tokens(3_600, None))), check);
    on.ui.wait_for("授权链接")?;
    on.ui.wait_for("等待授权")?;
    assert!(!on.ui.screen().enabled("完成登录")?);

    // Another sign-in's answer: this one still waits.
    paste(
        &mut on,
        "label:回调链接",
        "http://127.0.0.1:1455/auth/callback?code=x&state=another".to_owned(),
    )?;
    on.ui.press("完成登录")?;
    on.ui.wait_for("text:/回调 state 校验不匹配/")?;
    on.ui.wait_for("等待授权")?;

    // Signed in here is one thing, taken by the service another.
    on.ui.clear("label:回调链接")?;
    finish(&mut on)?;
    on.ui.wait_for("pilot@example.com")?;
    on.ui.wait_for("已登录")?;
    on.ui.wait_for("正在核验")?;
    on.ui.wait_for_gone("授权链接", SOON)?;
    asked.store(true, Ordering::Relaxed);
    on.ui.wait_for("已核验")?;
    on.ui.wait_for("text:/^已核验服务权限/")?;

    on.ui.press("退出登录")?;
    on.ui.wait_for("生成授权链接")?;
    on.ui.wait_for("未配置")?;
    assert!(!on.ui.shows("已核验"));
    Ok(())
}

#[test]
fn an_account_the_service_does_not_take_stays_signed_in() -> Result<(), String> {
    for (status, state, why) in [
        (403, "服务不接受", "text:/被服务拒绝（HTTP 403）/"),
        (503, "未能核验", "text:/服务返回异常状态（HTTP 503）/"),
    ] {
        let mut on = settings_at(Page::SkyDive, "");
        sign_in(&mut on, service(move |_, _| (status, "{}".to_owned())))?;
        on.ui.wait_for(state)?;
        on.ui.wait_for(why)?;
        assert!(on.ui.shows("pilot@example.com") && on.ui.shows("已登录"));
        assert!(!on.ui.shows("登录未完成") && !on.ui.shows("生成授权链接"));

        // The page says so again, whenever it is opened.
        on.ui.press("role:button[外观与提示]")?;
        on.ui.wait_for("role:header[外观与提示]")?;
        on.ui.press("role:button[SkyDive]")?;
        on.ui.wait_for(state)?;

        // Asked again, the service has come round.
        on.ui.press("检查连接")?;
        on.ui.wait_for("已核验")?;
        on.ui.wait_for_gone(why, SOON)?;
    }
    Ok(())
}

#[test]
fn a_sign_in_that_cannot_go_on_has_to_be_done_again() -> Result<(), String> {
    // The account is over at once, and its renewal is refused.
    let given = AtomicBool::new(false);
    let token = service(move |_, _| {
        if given.swap(true, Ordering::Relaxed) {
            (400, r#"{"error":"invalid_grant"}"#.to_owned())
        } else {
            (200, tokens(-60, Some("renewal-1")))
        }
    });
    let mut on = settings_at(Page::SkyDive, "");
    start(&on, token, nowhere());
    finish(&mut on)?;
    on.ui.wait_for("需要重新登录")?;
    on.ui
        .wait_for("本机 OpenAI 账号的登录已失效，请重新登录。")?;
    on.ui.wait_for("生成授权链接")?;
    assert!(!on.ui.shows("已登录"));
    Ok(())
}

#[test]
fn a_code_not_taken_starts_over() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    start(&on, service(|_, _| (400, "{}".to_owned())), nowhere());
    finish(&mut on)?;
    on.ui.wait_for("text:/授权码兑换被拒绝/")?;
    on.ui.wait_for("登录未完成")?;
    on.ui.wait_for("生成授权链接")?;
    Ok(())
}

#[test]
fn a_link_the_browser_did_not_open_is_there_to_copy() -> Result<(), String> {
    const WHY: &str = "已设置为不自动打开浏览器，请复制授权链接，在浏览器中打开。";
    offline();
    let mut on = settings_at(Page::SkyDive, "");
    let _over = GiveUp(on.app.clone());
    on.ui.press("生成授权链接")?;
    on.ui.wait_for(WHY)?;
    on.ui.wait_for("等待授权")?;
    on.ui.press("复制链接")?;
    on.ui.wait_for("已复制")?;
    let copied = on.ui.screen().clipboard().unwrap_or_default().to_owned();
    assert!(copied.starts_with("https://"), "{copied}");
    assert!(on.ui.shows(&copied));
    on.ui.wait_for_gone(WHY, SOON)?;
    Ok(())
}

#[test]
fn giving_up_another_account_keeps_the_one_signed_in() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    let _over = GiveUp(on.app.clone());
    sign_in(&mut on, service(|_, _| (200, "{}".to_owned())))?;
    on.ui.wait_for("已核验")?;
    on.ui.press("切换账号")?;
    on.ui.wait_for("复制链接")?;
    assert!(on.ui.shows("pilot@example.com"));
    on.ui.press("role:button[取消]")?;
    on.ui.wait_for("已取消登录。")?;
    on.ui.wait_for_gone("复制链接", SOON)?;
    assert!(on.ui.shows("pilot@example.com") && on.ui.shows("已核验"));

    // Told once, not at every visit.
    on.ui.press("role:button[外观与提示]")?;
    on.ui.wait_for("role:header[外观与提示]")?;
    on.ui.press("role:button[SkyDive]")?;
    on.ui.wait_for("pilot@example.com")?;
    on.ui.settle();
    assert!(!on.ui.shows("已取消登录。"));
    Ok(())
}

#[test]
fn a_sign_in_can_be_started_again_and_again() -> Result<(), String> {
    offline();
    let mut on = settings_at(Page::SkyDive, "");
    let _over = GiveUp(on.app.clone());
    for _ in 0..2 {
        on.ui.press("生成授权链接")?;
        on.ui.wait_for("复制链接")?;
        // Nothing is left busy by the button that is gone.
        on.ui.wait_for("重新生成授权链接")?;
        let first = callback(&on.app);
        let app = on.app.clone();
        on.ui.press("重新生成授权链接")?;
        on.ui.wait_until("another link", SOON, |_| {
            callback(&app).is_some_and(|link| Some(link) != first)
        })?;
        // Not before the new link is all there.
        on.ui.wait_for("重新生成授权链接")?;
        finish(&mut on)?;
        on.ui.wait_for("text:/授权码兑换被拒绝/")?;
        on.ui.wait_for_gone("复制链接", SOON)?;
        assert!(on.app.oauth_login.lock().unwrap().is_none());
    }
    Ok(())
}

#[test]
fn a_sign_in_goes_on_while_the_page_is_away() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    start(&on, nowhere(), nowhere());
    on.ui.wait_for("授权链接")?;
    on.ui.press("role:button[外观与提示]")?;
    on.ui.wait_for("role:header[外观与提示]")?;
    on.ui.press("role:button[SkyDive]")?;
    on.ui.wait_for("授权链接")?;
    on.ui.press("role:button[取消]")?;
    on.ui.wait_for("已取消登录。")?;
    assert!(on.app.oauth_login.lock().unwrap().is_none());
    on.ui.wait_for("生成授权链接")?;
    Ok(())
}

#[test]
fn instructions_are_saved_when_asked() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    on.ui.press("会话")?;
    on.ui.type_text("label:任务说明", "说中文")?;
    on.ui.wait_for("UTF-8 用量：9 / 32,768 B")?;
    on.ui.press("保存说明")?;
    on.wait_saved("the instructions", |c| c.skydive.instructions == "说中文");
    on.ui.wait_for_gone("保存说明", SOON)?;

    paste(&mut on, "label:任务说明", "x".repeat(32_768))?;
    on.ui
        .wait_for("任务说明超出 32,768 字节上限（当前 32,777 B）。")?;
    assert!(!on.ui.screen().enabled("保存说明")?);
    on.ui.press("role:button[取消]")?;
    on.ui.wait_for("UTF-8 用量：9 / 32,768 B")?;
    Ok(())
}

#[test]
fn instructions_refused_stay_and_hold_nothing_back() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    on.ui.press("会话")?;
    on.ui
        .type_text("label:任务说明", "sk-abcdefghijklmnopqrstuvwxyz0123456789")?;
    on.ui.press("保存说明")?;
    on.ui.wait_for("text:/skydive.instructions/")?;
    assert_eq!(on.ui.screen().matches("text:/设置未保存/"), Ok(false));
    on.ui.wait_for("保存说明")?;
    assert_eq!(
        on.ui.screen().input_text("label:任务说明")?,
        Some("sk-abcdefghijklmnopqrstuvwxyz0123456789")
    );
    on.ui.press("30 天")?;
    on.wait_saved("30 days", |c| {
        c.skydive.history_retention_days == 30 && c.skydive.instructions.is_empty()
    });
    Ok(())
}

#[test]
fn what_is_kept_of_a_task() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "[skydive]\nmodel = \"sd-next\"\n");
    on.ui.press("会话")?;
    on.ui.press("自定义")?;
    on.wait_saved("7 days", |c| c.skydive.history_retention_days == 7);
    on.ui.clear("label:历史保留天数")?;
    on.ui.type_text("label:历史保留天数", "45")?;
    on.ui.submit("label:历史保留天数")?;
    on.wait_saved("45 days", |c| c.skydive.history_retention_days == 45);

    on.ui.type_text("label:默认保存目录", "D:\\out")?;
    on.ui.submit("label:默认保存目录")?;
    on.wait_saved("the folder", |c| {
        c.skydive.save_directory.as_deref() == Some("D:\\out")
    });
    on.ui.clear("label:默认保存目录")?;
    on.ui.submit("label:默认保存目录")?;
    on.wait_saved("no folder", |c| c.skydive.save_directory.is_none());

    // A model this version does not list is still the one in use.
    on.ui.wait_for("sd-next")?;
    on.ui.press("label:实时模型")?;
    on.ui.press("sd-pro")?;
    on.wait_saved("the model", |c| c.skydive.model == "sd-pro");
    Ok(())
}

#[test]
fn how_hard_it_thinks() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    // Past the end of the rail.
    on.ui.drag(
        "role:adjustable[思考强度]",
        point(px(2000.0), px(0.0)),
        DragOptions::default(),
    )?;
    on.wait_saved("the hardest", |c| c.skydive.reasoning_effort == "max");
    Ok(())
}

#[test]
fn a_pointers_pace_comes_with_its_points() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    on.ui.press("标注与动作")?;
    on.ui.press("审慎")?;
    on.wait_saved("careful", |c| {
        c.skydive.cursor_speed == SkydiveCursorSpeed::Careful
            && c.skydive.cursor_points_per_sec == 2600
    });
    on.ui.press("自定义")?;
    on.ui.wait_for("自定义移动速度")?;
    on.ui.clear("label:自定义移动速度")?;
    on.ui.type_text("label:自定义移动速度", "3000")?;
    on.ui.submit("label:自定义移动速度")?;
    on.wait_saved("3000 points", |c| {
        c.skydive.cursor_speed == SkydiveCursorSpeed::Custom
            && c.skydive.cursor_points_per_sec == 3000
    });

    assert!(!on.ui.screen().enabled("label:记住标签草稿")?);
    on.ui.press("矢量")?;
    on.ui.press("label:记住标签草稿")?;
    on.wait_saved("no drafts", |c| !c.skydive.drawing.label_preview);
    Ok(())
}

#[test]
fn a_limit_can_be_taken_off() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    on.ui.press("连接详情")?;
    on.ui.press("role:checkbox[不设上限] >> nth=0")?;
    on.wait_saved("no deadline", |c| c.skydive.session_created_timeout_ms == 0);
    on.ui.press("role:checkbox[不设上限] >> nth=1")?;
    on.wait_saved("half an hour", |c| c.skydive.timeout_secs == 1_800);
    on.ui.press("前往画面与实时视频")?;
    on.ui.wait_for("role:header[屏幕与画质]")?;
    on.ui.wait_for("视频尺寸")?;
    Ok(())
}

#[test]
fn a_tools_result_has_a_limit_of_the_users_choice() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    on.ui.press("连接详情")?;
    on.ui.press("16 KB")?;
    on.wait_saved("16 KB", |c| c.skydive.max_tool_result_bytes == Some(16_384));
    on.ui.press("64 KB（通道上限）")?;
    on.wait_saved("what the channel takes", |c| {
        c.skydive.max_tool_result_bytes == Some(0)
    });
    assert_eq!(
        on.ui.screen().matches("label:工具结果上限字节数"),
        Ok(false)
    );

    on.ui.press("自定义")?;
    on.wait_saved("a number to start from", |c| {
        c.skydive.max_tool_result_bytes == Some(32_768)
    });
    on.ui.clear("label:工具结果上限字节数")?;
    on.ui.type_text("label:工具结果上限字节数", "100000")?;
    on.ui.submit("label:工具结果上限字节数")?;
    on.wait_saved("the most there is", |c| {
        c.skydive.max_tool_result_bytes == Some(65_536)
    });

    on.ui.press("默认 8 KB")?;
    on.wait_saved("nothing", |c| c.skydive.max_tool_result_bytes.is_none());
    let saved = std::fs::read_to_string(on.config_path()).unwrap();
    assert!(!saved.contains("max_tool_result_bytes"), "{saved}");
    Ok(())
}

#[test]
fn the_search_reaches_what_is_folded() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    on.ui.type_text("label:搜索设置", "标注方式与指针速度")?;
    on.ui.submit("label:搜索设置")?;
    on.ui.wait_for("role:header[SkyDive]")?;
    on.ui.wait_for("启用标注画布")?;
    Ok(())
}
