//! Which engine new tasks use, and what each still needs.

mod support;

use kiki_dive_runtime::config::DefaultEngine;
use kiki_dive::nav::Page;
use support::settings_at;

const ENGINE: &str = "label:新任务默认使用";

/// A service on this machine, which asks for no key.
const LOCAL: &str = r#"
[providers.lan]
kind = "openai-compat"
endpoint = "http://127.0.0.1:9/v1"
model = "m"

[routing]
brain = "lan"
"#;
const CLOUD: &str = r#"
[providers.far]
kind = "openai-compat"
endpoint = "https://models.invalid/v1"
model = "m"
api_key_env = "KIKI_TEST_NO_SUCH_KEY"

[routing]
brain = "far"
"#;

#[test]
fn a_service_that_needs_no_key_is_ready() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, LOCAL);
    on.ui.press(ENGINE)?;
    on.ui.wait_for("已配置通用对话模型")?;
    on.ui.press("text:已配置通用对话模型")?;
    on.wait_saved("the chat", |c| c.control.default_engine == Some(DefaultEngine::Chat));
    Ok(())
}

#[test]
fn what_an_engine_needs_is_named_and_leads_to_its_setting() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, CLOUD);
    on.ui.press(ENGINE)?;
    on.ui.wait_for("尚未完成登录或中转设置")?;
    on.ui.wait_for("首选模型还没有填密钥")?;
    on.ui.press("text:首选模型还没有填密钥")?;
    on.ui.wait_for("已配置的服务")?;
    Ok(())
}
