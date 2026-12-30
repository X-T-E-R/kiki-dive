//! 通用对话, as a user works it. The model services are on this computer: one
//! that is not there, and one that answers as told.

mod support;

use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    time::Duration,
};

use kiki_dive_runtime::config::{AppConfig, DefaultEngine, ProviderConfig};
use kiki_desktop_core::commands;
use kiki_dive::nav::Page;
use support::{Running, settings_at};

const SOON: Duration = Duration::from_secs(10);

/// Two services: 甲 answers, 乙 is free.
const TWO: &str = r#"
[routing]
brain = "one"
[providers.one]
kind = "openai-compat"
display_name = "甲"
model = "m-1"
endpoint = "http://127.0.0.1:1/v1"
[providers.two]
kind = "openai-compat"
display_name = "乙"
model = "m-2"
endpoint = "http://127.0.0.1:1/v1"
"#;

const MODELS: &str = r#"{"data":[{"id":"small"},{"id":"large"}]}"#;

/// A model service that answers every request with `status` and `body`, and what
/// it was asked.
fn service(status: &'static str, body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = [0; 4096];
            let length = stream.read(&mut request).unwrap_or(0);
            seen.lock().unwrap().push(String::from_utf8_lossy(&request[..length]).into_owned());
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (address, asked)
}

fn only(config: &AppConfig) -> (&String, &ProviderConfig) {
    assert_eq!(config.providers.len(), 1);
    config.providers.iter().next().unwrap()
}

fn key(on: &Running, id: &str) -> Option<String> {
    commands::reveal_secret_impl(&on.app, &format!("provider:{id}")).unwrap().value
}

/// The page with 甲 and 乙 on it, once it knows how they are.
fn with_services(config: &str) -> Result<Running, String> {
    let mut on = settings_at(Page::Chat, config);
    on.ui.wait_for("label:编辑 乙")?;
    Ok(on)
}

fn choose(on: &mut Running, select: &str, option: &str) -> Result<(), String> {
    on.ui.press(&format!("label:{select}"))?;
    on.ui.press(&format!("text:{option}"))
}

#[test]
fn the_first_service_answers_and_takes_new_tasks() -> Result<(), String> {
    let mut on = settings_at(Page::Chat, "");
    on.ui.press("label:Ollama")?;
    on.ui.wait_for("text:添加服务 · Ollama 本机")?;
    assert!(!on.ui.screen().shows("服务密钥"));
    on.ui.press("role:button[保存]")?;
    on.ui.wait_for("text:已保存服务并自动设为新任务默认。")?;
    let config = on.app.load_config();
    let (id, provider) = only(&config);
    assert_eq!(config.routing.brain.provider(), id);
    assert_eq!(config.control.default_engine, Some(DefaultEngine::Chat));
    assert_eq!(provider.model.as_deref(), Some("qwen2.5-vl:32b"));
    assert_eq!(provider.endpoint.as_deref(), Some("http://127.0.0.1:11434"));
    assert_eq!(provider.credential_name, None);
    on.ui.wait_for("text:已配置的服务")?;
    on.ui.wait_for("text:用于：通用对话首选")?;
    on.ui.wait_for("text:未测试")?;
    on.ui.press("知道了")?;
    on.ui.wait_for_gone("text:已保存服务并自动设为新任务默认。", SOON)?;
    Ok(())
}

#[test]
fn a_cloud_service_is_saved_with_its_key_and_not_without() -> Result<(), String> {
    let mut on = settings_at(Page::Chat, "");
    on.ui.press("label:OpenAI")?;
    on.ui.press("role:button[保存]")?;
    on.ui.wait_for("text:请选择或填写一个模型名称。")?;
    on.ui.wait_for("text:云端服务需要提供密钥。")?;
    assert!(on.app.load_config().providers.is_empty());

    on.ui.type_text("label:模型名称", "gpt-5.2")?;
    on.ui.type_text("label:服务密钥", "Bearer abc")?;
    on.ui.press("role:button[保存]")?;
    on.ui.wait_for("text:只粘贴密钥本身，去掉前缀和空格。")?;
    on.ui.clear("label:服务密钥")?;
    on.ui.type_text("label:服务密钥", "test-key-1234")?;
    on.ui.press("role:button[保存]")?;
    on.ui.wait_for("text:已保存服务并自动设为新任务默认。")?;

    let config = on.app.load_config();
    let (id, provider) = only(&config);
    assert_eq!(key(&on, id).as_deref(), Some("test-key-1234"));
    assert!(provider.credential_name.is_some(), "a key not named is not used");
    let file = std::fs::read_to_string(on.config_path()).unwrap();
    assert!(!file.contains("test-key-1234"));
    Ok(())
}

#[test]
fn a_compatible_service_needs_an_address_and_no_key() -> Result<(), String> {
    let mut on = settings_at(Page::Chat, "");
    on.ui.press("label:自定义兼容服务")?;
    on.ui.type_text("label:模型名称", "local-model")?;
    on.ui.type_text("label:服务地址", "http://models.example.com/v1")?;
    on.ui.press("role:button[保存]")?;
    on.ui
        .wait_for("text:公网地址请使用 HTTPS；本机及局域网地址允许使用 HTTP。")?;
    on.ui.clear("label:服务地址")?;
    on.ui.type_text("label:服务地址", "http://127.0.0.1:1/v1/")?;
    on.ui.press("role:button[保存]")?;
    on.wait_saved("the service", |c| !c.providers.is_empty());
    let config = on.app.load_config();
    let (_, provider) = only(&config);
    assert_eq!(provider.endpoint.as_deref(), Some("http://127.0.0.1:1/v1"));
    assert_eq!(provider.credential_name, None);
    on.ui.wait_for("text:未测试")?;
    let screen = on.ui.screen();
    assert!(!screen.shows("缺少密钥") && !screen.shows("还没有填密钥。"));
    Ok(())
}

#[test]
fn leaving_the_form_saves_nothing() -> Result<(), String> {
    let mut on = settings_at(Page::Chat, "");
    on.ui.press("label:OpenAI")?;
    on.ui.type_text("label:服务密钥", "test-key-1234")?;
    on.ui.press("role:button[取消]")?;
    on.ui.wait_for("text:添加一个模型服务")?;
    assert!(on.app.load_config().providers.is_empty());
    let kept = std::fs::read_dir(on.config_path().parent().unwrap())
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.unwrap().path()).ok())
        .any(|text| text.contains("test-key-1234"));
    assert!(!kept);
    Ok(())
}

/// The key is saved first: what fails after it shows in the form, and trying again
/// is about the same service.
#[test]
fn a_service_that_is_not_saved_stays_in_the_form() -> Result<(), String> {
    let mut on = settings_at(Page::Chat, "");
    let env = on.config_path().with_file_name("env");
    std::fs::create_dir(&env).unwrap();
    on.ui.press("label:OpenAI")?;
    on.ui.type_text("label:模型名称", "gpt-5.2")?;
    on.ui.type_text("label:服务密钥", "test-key-1234")?;
    on.ui.press("role:button[保存]")?;
    on.ui.wait_for("text:保存密钥失败，请检查本机凭据目录权限。")?;
    assert!(on.app.load_config().providers.is_empty());

    std::fs::remove_dir(&env).unwrap();
    on.ui.press("role:button[保存]")?;
    on.ui.wait_for("text:已保存服务并自动设为新任务默认。")?;
    let config = on.app.load_config();
    let (id, _) = only(&config);
    assert_eq!(key(&on, id).as_deref(), Some("test-key-1234"));
    Ok(())
}

/// Keeps the key file from being written until dropped.
fn keys_held(on: &Running) -> std::fs::File {
    let lock = std::fs::File::create(on.config_path().with_file_name("env.lock")).unwrap();
    lock.lock().unwrap();
    lock
}

/// Leaves the page while `held` keeps the key file, which cannot be written after it.
fn leave_and_break_the_keys(on: &mut Running, held: std::fs::File) -> Result<(), String> {
    on.ui.press("role:button[外观与提示]")?;
    on.ui.wait_for("role:header[外观与提示]")?;
    let env = on.config_path().with_file_name("env");
    let _ = std::fs::remove_file(&env);
    std::fs::create_dir(&env).unwrap();
    drop(held);
    Ok(())
}

#[test]
fn a_key_that_was_not_saved_is_told_after_the_page_was_left() -> Result<(), String> {
    let mut on = with_services(TWO)?;
    let held = keys_held(&on);
    on.ui.type_text("label:甲 的密钥", "test-key-1234")?;
    on.ui.submit("label:甲 的密钥")?;
    leave_and_break_the_keys(&mut on, held)?;
    on.ui.wait_for("text:保存密钥失败，请检查本机凭据目录权限。")?;
    Ok(())
}

#[test]
fn a_service_that_was_not_saved_is_told_after_the_page_was_left() -> Result<(), String> {
    let mut on = settings_at(Page::Chat, "");
    on.ui.press("label:OpenAI")?;
    on.ui.type_text("label:模型名称", "gpt-5.2")?;
    on.ui.type_text("label:服务密钥", "test-key-1234")?;
    let held = keys_held(&on);
    on.ui.press("role:button[保存]")?;
    leave_and_break_the_keys(&mut on, held)?;
    on.ui.wait_for("text:服务没有保存：保存密钥失败，请检查本机凭据目录权限。")?;
    assert!(on.app.load_config().providers.is_empty());
    Ok(())
}

#[test]
fn a_key_that_outlived_its_service_is_told_after_the_page_was_left() -> Result<(), String> {
    let mut on = with_services(TWO)?;
    on.ui.type_text("label:乙 的密钥", "test-key-1234")?;
    on.ui.submit("label:乙 的密钥")?;
    on.wait_saved("the key's name", |c| c.providers["two"].credential_name.is_some());
    on.ui.press("label:删除 乙")?;
    on.ui.wait_for("role:checkbox[同时删除密钥]")?;
    let held = keys_held(&on);
    on.ui.press("role:button[确认删除]")?;
    on.wait_saved("one service", |c| !c.providers.contains_key("two"));
    leave_and_break_the_keys(&mut on, held)?;
    on.ui.wait_for("text:/服务已移除，但它的密钥还留在本机/")?;
    Ok(())
}

#[test]
fn a_connection_test_says_what_it_found() -> Result<(), String> {
    let (refusing, _) = service("401 Unauthorized", "{}");
    let (answering, _) = service("200 OK", MODELS);
    let config = format!(
        "{}\n[providers.three]\nkind = \"openai-compat\"\ndisplay_name = \"丙\"\nmodel = \"m\"\nendpoint = \"{answering}\"\n",
        TWO.replacen("http://127.0.0.1:1/v1", &refusing, 1)
    );
    let mut on = with_services(&config)?;
    on.ui.press("label:测试连接 甲")?;
    on.ui.wait_for_within("text:密钥被拒", SOON)?;
    on.ui.wait_for("text:密钥被拒绝，请核对后重新填写。")?;
    on.ui.press("label:测试连接 乙")?;
    on.ui.wait_for_within("text:连接失败", SOON)?;
    on.ui.wait_for("text:/^无法连接模型服务/")?;
    on.ui.press("label:测试连接 丙")?;
    on.ui.wait_for_within("text:已连通", SOON)?;
    on.ui.wait_for("text:服务提供 2 个模型。")?;
    // Known as long as the app runs.
    on.ui.press("role:button[外观与提示]")?;
    on.ui.wait_for_gone("text:已配置的服务", SOON)?;
    on.ui.press("role:button[通用对话]")?;
    on.ui.wait_for("text:已连通")?;
    Ok(())
}

#[test]
fn the_models_a_service_has_are_offered() -> Result<(), String> {
    let (address, asked) = service("200 OK", MODELS);
    let mut on = settings_at(Page::Chat, "");
    let env = on.config_path().with_file_name("env");
    on.ui.press("label:自定义兼容服务")?;
    on.ui.type_text("label:服务地址", &address)?;
    on.ui.type_text("label:服务密钥", "test-key-1234")?;
    on.ui.press("role:button[拉取模型]")?;
    on.ui.wait_for_within("text:从 2 个模型中选择", SOON)?;
    assert!(asked.lock().unwrap()[0].contains("Bearer test-key-1234"));
    assert!(!env.exists(), "a key that is only tried is not saved");
    choose(&mut on, "服务提供的模型", "large")?;
    // Another key may see other models.
    on.ui.type_text("label:服务密钥", "5")?;
    on.ui.wait_for_gone("label:服务提供的模型", SOON)?;
    on.ui.press("role:button[保存]")?;
    on.wait_saved("the chosen model", |c| {
        c.providers.values().any(|p| p.model.as_deref() == Some("large"))
    });
    Ok(())
}

/// Services may share an address, each with a key of its own.
#[test]
fn a_service_is_only_asked_with_its_own_key() -> Result<(), String> {
    let (address, asked) = service("200 OK", MODELS);
    let mut on = with_services(&TWO.replace("http://127.0.0.1:1/v1", &address))?;
    on.ui.type_text("label:甲 的密钥", "key-of-one-1234")?;
    on.ui.submit("label:甲 的密钥")?;
    on.wait_saved("whose key it is", |c| c.providers["one"].credential_name.is_some());

    on.ui.press("label:编辑 乙")?;
    on.ui.press("role:button[拉取模型]")?;
    on.ui.wait_for_within("text:从 2 个模型中选择", SOON)?;
    on.ui.press("role:button[取消]")?;

    on.ui.press("role:button[添加服务]")?;
    choose(&mut on, "类型", "自定义兼容服务")?;
    on.ui.type_text("label:服务地址", &address)?;
    on.ui.press("role:button[拉取模型]")?;
    on.ui.wait_for_within("text:从 2 个模型中选择", SOON)?;
    on.ui.press("role:button[取消]")?;
    {
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 2);
        assert!(asked.iter().all(|r| !r.contains("key-of-one-1234")), "{asked:#?}");
    }

    on.ui.press("label:编辑 甲")?;
    on.ui.press("role:button[拉取模型]")?;
    on.ui.wait_for_within("text:从 2 个模型中选择", SOON)?;
    assert!(asked.lock().unwrap()[2].contains("Bearer key-of-one-1234"));
    Ok(())
}

#[test]
fn a_service_is_changed_in_place() -> Result<(), String> {
    let mut on = with_services(TWO)?;
    on.ui.press("label:编辑 乙")?;
    on.ui.wait_for("text:编辑服务 · 兼容服务")?;
    on.ui.clear("label:模型名称")?;
    on.ui.type_text("label:模型名称", "m-3")?;
    on.ui.press("label:支持看图")?;
    on.ui.press("role:button[保存修改]")?;
    on.ui.wait_for("text:已更新服务配置。")?;
    let config = on.app.load_config();
    let two = &config.providers["two"];
    assert_eq!((two.model.as_deref(), two.vision), (Some("m-3"), Some(false)));
    assert_eq!(two.display_name.as_deref(), Some("乙"));
    assert_eq!(config.providers["one"].model.as_deref(), Some("m-1"));
    Ok(())
}

#[test]
fn a_key_saved_for_a_service_is_the_one_it_uses() -> Result<(), String> {
    let mut on = with_services(TWO)?;
    on.ui.type_text("label:甲 的密钥", "test-key-1234")?;
    on.ui.submit("label:甲 的密钥")?;
    on.wait_saved("the key's name", |c| c.providers["one"].credential_name.is_some());
    assert_eq!(key(&on, "one").as_deref(), Some("test-key-1234"));
    on.ui.press("label:清除已存密钥")?;
    // A named key that is gone would fail every request.
    on.wait_saved("no key's name", |c| c.providers["one"].credential_name.is_none());
    assert_eq!(key(&on, "one"), None);
    Ok(())
}

/// The cloud is never asked here: what is missing is known without it.
#[test]
fn a_service_says_that_its_key_is_missing() -> Result<(), String> {
    let cloud = "[providers.cloud]\nkind = \"anthropic\"\ndisplay_name = \"云\"\nmodel = \"m\"\n\
                 endpoint = \"https://models.invalid\"\napi_key_env = \"KIKI_TEST_NO_SUCH_KEY\"\n";
    let mut on = settings_at(Page::Chat, cloud);
    on.ui.wait_for("text:缺少密钥")?;
    on.ui.wait_for("text:还没有填密钥。")?;
    on.ui.type_text("label:云 的密钥", "test-key-1234")?;
    on.ui.submit("label:云 的密钥")?;
    on.ui.wait_for("text:未测试")?;
    on.ui.wait_for_gone("text:还没有填密钥。", SOON)?;
    on.ui.press("label:清除已存密钥")?;
    on.ui.wait_for("text:缺少密钥")?;
    Ok(())
}

#[test]
fn removing_a_service_in_use_says_what_ends_with_it() -> Result<(), String> {
    let config = TWO.replace("brain = \"one\"", "brain = \"one\"\ndecide = \"two\"");
    let mut on = with_services(&config)?;
    on.ui.press("label:删除 乙")?;
    on.ui.wait_for("text:还在用于：判断")?;
    on.ui.press("role:button[取消]")?;
    assert!(on.app.load_config().providers.contains_key("two"));
    on.ui.press("label:删除 乙")?;
    on.ui.press("role:button[仍要删除]")?;
    on.ui.wait_for("text:已移除该服务配置。")?;
    let left = on.app.load_config();
    assert!(left.providers.contains_key("one") && !left.providers.contains_key("two"));
    assert_eq!(left.routing.decide.provider(), "local");

    on.ui.press("label:删除 甲")?;
    on.ui.wait_for("text:还在用于：通用对话首选")?;
    on.ui.press("role:button[仍要删除]")?;
    on.ui.wait_for("text:添加一个模型服务")?;
    assert_eq!(on.app.load_config().routing.brain.provider(), "disabled");

    // Every other setting still saves.
    on.ui.press("role:button[外观与提示]")?;
    on.ui.press("深色")?;
    on.wait_saved("the dark theme", |c| c.ui.theme == kiki_dive_runtime::config::UiTheme::Dark);
    Ok(())
}

#[test]
fn a_use_the_page_did_not_know_of_is_asked_about_first() -> Result<(), String> {
    let mut on = with_services(TWO)?;
    // By another program: nothing tells the page.
    let file = std::fs::read_to_string(on.config_path()).unwrap();
    std::fs::write(
        on.config_path(),
        file.replace("brain = \"one\"", "brain = \"one\"\nspeech = \"two\""),
    )
    .unwrap();
    on.ui.press("label:删除 乙")?;
    on.ui.press("role:button[确认删除]")?;
    on.ui.wait_for("text:还在用于：听写")?;
    assert!(on.app.load_config().providers.contains_key("two"));
    on.ui.press("role:button[仍要删除]")?;
    on.ui.wait_for("text:已移除该服务配置。")?;
    let left = on.app.load_config();
    assert!(!left.providers.contains_key("two"));
    assert_eq!(left.routing.speech.provider(), "disabled");
    Ok(())
}

#[test]
fn a_removed_service_takes_its_key_along_unless_told_not_to() -> Result<(), String> {
    fn stored(on: &Running, id: &str) -> Option<String> {
        commands::reveal_secret_impl(&on.app, &commands::default_key_name("PROVIDER", id)).unwrap().value
    }
    let mut on = with_services(TWO)?;
    for (name, id) in [("甲", "one"), ("乙", "two")] {
        let field = format!("label:{name} 的密钥");
        on.ui.type_text(&field, "test-key-1234")?;
        on.ui.submit(&field)?;
        on.wait_saved("the key's name", |c| c.providers[id].credential_name.is_some());
    }
    on.ui.press("label:删除 乙")?;
    on.ui.wait_for("role:checkbox[同时删除密钥]")?;
    on.ui.press("role:button[确认删除]")?;
    on.ui.wait_for("text:已移除该服务配置和密钥。")?;
    assert_eq!(stored(&on, "two"), None);

    on.ui.press("label:删除 甲")?;
    on.ui.press("role:checkbox[同时删除密钥]")?;
    on.ui.press("role:button[仍要删除]")?;
    on.ui.wait_for("text:已移除该服务配置，密钥留在本机。")?;
    assert_eq!(stored(&on, "one").as_deref(), Some("test-key-1234"));
    Ok(())
}

#[test]
fn a_removed_service_without_a_key_offers_nothing_about_one() -> Result<(), String> {
    let mut on = with_services(TWO)?;
    on.ui.press("label:删除 乙")?;
    on.ui.wait_for("text:服务配置会删除。")?;
    assert!(!on.ui.screen().shows("同时删除密钥"));
    on.ui.press("role:button[确认删除]")?;
    on.ui.wait_for("text:已移除该服务配置。")?;
    Ok(())
}

/// Something other than this page can have given it away.
#[test]
fn a_role_neither_engine_uses_says_so_and_goes_back() -> Result<(), String> {
    let config = TWO.replace("brain = \"one\"", "brain = \"one\"\nmotor = \"two\"");
    let mut on = with_services(&config)?;
    on.ui.press("label:任务分工")?;
    on.ui.wait_for("text:通用对话 不适用")?;
    on.ui.wait_for("text:SkyDive 不适用")?;
    on.ui.wait_for("text:/SkyDive 自己判断、操作和核对。/")?;
    on.ui.press("role:button[恢复本机默认]")?;
    on.wait_saved("its own", |c| c.routing.motor.provider() == "direct");
    on.ui.wait_for_gone("text:通用对话 不适用", SOON)?;
    Ok(())
}

#[test]
fn the_primary_and_the_order_after_it() -> Result<(), String> {
    let mut on = settings_at(
        Page::Chat,
        &format!("{TWO}\n[providers.three]\nkind = \"ollama\"\ndisplay_name = \"丙\"\nmodel = \"m\"\n"),
    );
    fn order(c: &AppConfig) -> Vec<&str> {
        c.routing.brain_fallbacks.iter().map(|r| r.provider()).collect()
    }
    choose(&mut on, "首选模型", "乙")?;
    on.wait_saved("乙 first, then 甲", |c| {
        c.routing.brain.provider() == "two" && order(c) == ["one"]
    });
    choose(&mut on, "加入备用", "丙")?;
    on.wait_saved("丙 last", |c| order(c) == ["one", "three"]);
    on.ui.press("label:上移 丙")?;
    on.wait_saved("丙 before 甲", |c| order(c) == ["three", "one"]);
    on.ui.press("label:移出备用 甲")?;
    on.wait_saved("only 丙", |c| order(c) == ["three"]);
    Ok(())
}

#[test]
fn a_model_written_into_the_route_shows_and_goes() -> Result<(), String> {
    let config = TWO.replace("brain = \"one\"", "brain = { provider = \"one\", model = \"other\" }");
    let mut on = with_services(&config)?;
    on.ui.wait_for("text:首选模型实际使用 other")?;
    on.ui.press("role:button[改用 m-1]")?;
    on.wait_saved("the service's own model", |c| {
        c.routing.brain == kiki_dive_runtime::config::RoleRoute::Named("one".to_owned())
    });
    Ok(())
}

#[test]
fn a_wrong_threshold_is_its_own_error() -> Result<(), String> {
    let mut on = settings_at(Page::Chat, "[chat]\nauto_compact_tokens = -1\n");
    on.ui.wait_for("text:/auto_compact_tokens：超出允许范围/")?;
    on.ui.press("label:系统提示词、费用与本机参考资料")?;
    on.ui.type_text("label:系统提示词", "用中文")?;
    on.wait_saved("the prompt", |c| c.chat.system_prompt == "用中文");

    on.ui.clear("label:自动压缩阈值（tokens）")?;
    on.ui.type_text("label:自动压缩阈值（tokens）", "1.5")?;
    on.ui.submit("label:自动压缩阈值（tokens）")?;
    on.ui.wait_for("text:请输入非负整数（0 表示关闭自动压缩）。")?;
    on.ui.clear("label:自动压缩阈值（tokens）")?;
    on.ui.type_text("label:自动压缩阈值（tokens）", "120000")?;
    on.ui.submit("label:自动压缩阈值（tokens）")?;
    on.ui
        .wait_for("text:当前已保存：120000 tokens（默认 250000）")?;
    assert_eq!(on.app.load_config().chat.auto_compact_tokens, 120_000);
    on.ui.press("role:button[关闭压缩]")?;
    on.ui.wait_for("text:当前已保存：0（已关闭自动压缩）")?;
    on.ui.press("role:button[恢复默认]")?;
    on.wait_saved("the default", |c| c.chat.auto_compact_tokens == 250_000);
    Ok(())
}

#[test]
fn limits_and_notes_of_every_conversation() -> Result<(), String> {
    let mut on = settings_at(Page::Chat, "");
    on.ui.press("label:系统提示词、费用与本机参考资料")?;
    on.ui.wait_for("text:SkyDive 不适用")?;
    on.ui.wait_for("text:通用对话 不适用")?;
    on.ui
        .wait_for("text:/还没有选好对话模型。\\nSkyDive 的费用由服务端结算/")?;
    // Both limits have 不设上限: the time's is first.
    on.ui.press("label:不设上限 >> nth=0")?;
    on.wait_saved("no time limit", |c| c.control.model_timeout_secs == Some(0));
    on.ui.press("label:不设上限 >> nth=0")?;
    on.wait_saved("a minute", |c| c.control.model_timeout_secs == Some(60));
    on.ui.press("label:不设上限 >> nth=1")?;
    on.wait_saved("five dollars", |c| {
        c.control.max_session_micro_usd == Some(5_000_000)
    });

    on.ui.press("label:启用本机记忆档")?;
    on.ui.wait_for("label:记忆档名称")?;
    on.ui.clear("label:记忆档名称")?;
    on.ui.type_text("label:记忆档名称", "工作")?;
    on.ui.submit("label:记忆档名称")?;
    on.ui
        .wait_for("text:名称请使用 48 位以内的字母、数字、下划线或连字符。")?;
    on.wait_saved("the notes on, under the name before", |c| {
        c.memory.enabled && c.memory.profile.as_str() == "default"
    });
    on.ui.clear("label:记忆档名称")?;
    on.ui.type_text("label:记忆档名称", "work")?;
    on.ui.submit("label:记忆档名称")?;
    on.wait_saved("the new name", |c| c.memory.profile.as_str() == "work");
    Ok(())
}

#[test]
fn the_search_opens_the_folded_prompt() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    on.ui.type_text("label:搜索设置", "系统提示词")?;
    on.ui.submit("label:搜索设置")?;
    on.ui.wait_for("role:header[通用对话]")?;
    on.ui.wait_for("label:系统提示词")?;
    Ok(())
}
