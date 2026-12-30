//! Whether an engine is set up, for every place that offers one.

use kiki_dive_runtime::config::SkydiveAccessMethod;
use kiki_desktop_core::{assistant_power::AssistantEngineKind, commands::ProviderKey};

use crate::store::Store;

/// What an engine still needs before it can start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Missing {
    pub text: &'static str,
    /// The setting's row, on the engine's page.
    pub field: &'static str,
}

/// Follows what `engine` still needs.
pub fn missing(store: Store, engine: AssistantEngineKind) -> Option<Missing> {
    match engine {
        AssistantEngineKind::Skydive => store.snapshot.with(|s| {
            let status = &s.skydive_status;
            let ready = match s.config.skydive.access_method {
                SkydiveAccessMethod::LocalOauth => status.oauth_signed_in,
                SkydiveAccessMethod::Relay => {
                    !status.base_url.is_empty() && status.key_source != "none"
                }
            };
            (!ready).then_some(Missing {
                text: "尚未完成登录或中转设置",
                field: "skydive-access-method",
            })
        }),
        AssistantEngineKind::Chat => {
            let chosen = store.snapshot.with(|s| {
                let id = s.config.routing.brain.provider();
                (s.config.providers.contains_key(id)).then(|| id.to_owned())
            });
            let Some(chosen) = chosen else {
                return Some(Missing {
                    text: "尚未配置首选模型",
                    field: "chat-primary-model",
                });
            };
            let keyless = store
                .providers
                .with(|all| all.iter().any(|p| p.id == chosen && p.key == ProviderKey::Missing));
            keyless.then_some(Missing {
                text: "首选模型还没有填密钥",
                field: "chat-primary-model",
            })
        }
    }
}
