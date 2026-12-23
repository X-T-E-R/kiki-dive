//! Signing in with the user's own account: the link, the wait for the browser,
//! the callback pasted by hand, and the account once signed in.

use std::time::Duration;

use kiki_desktop_core::{
    DesktopApp, commands,
    skydive_oauth::{
        STATUS_CANCELLED, STATUS_DENIED, STATUS_EXCHANGE_FAILED, STATUS_SIGN_IN_ENDED,
        STATUS_TIMED_OUT, SkydiveAuthEvent, build_authorization_url,
    },
};
use nsh_core::{prelude::*, time::unix_ms};

use super::{access::Access, failure, line, open_in_browser};
use crate::{
    store::Store,
    theme,
    ui::{ButtonTone, Icon, badge, button, cell, text_field},
};

/// How long 已复制 shows.
const COPIED: Duration = Duration::from_millis(1_800);

/// A sign-in waiting for the browser.
#[derive(Clone, PartialEq)]
struct Pending {
    flow: String,
    url: String,
    /// Unix seconds.
    expires_at: i64,
}

impl Pending {
    /// The one the backend holds, whichever page was open when it began.
    fn read(app: &DesktopApp) -> Option<Self> {
        let held = app.oauth_login.lock().ok()?;
        let held = held.as_ref()?;
        Some(Self {
            flow: held.flow_id.clone(),
            url: build_authorization_url(
                &held.endpoints,
                &held.profile,
                &held.installation_id,
                &held.code_verifier,
                &held.state,
            )
            .ok()?,
            expires_at: held.expires_at_unix,
        })
    }
}

/// How the last sign-in ended.
#[derive(Clone, PartialEq)]
struct Ended {
    failed: bool,
    words: SharedString,
}

#[derive(Clone, Copy)]
pub struct Login {
    store: Store,
    /// The page: the button that starts something may be gone before it ends, taken
    /// away by the event that says so.
    owner: Owner,
    pending: Signal<Option<Pending>>,
    expired: Signal<bool>,
    ended: Signal<Option<Ended>>,
    /// Why the link was not opened or copied.
    link_error: Signal<Option<SharedString>>,
    callback: Signal<SharedString>,
    starting: Signal<bool>,
    completing: Signal<bool>,
    leaving: Signal<bool>,
}

impl Login {
    pub fn new(store: Store) -> Self {
        let login = Self {
            store,
            owner: Owner::current(),
            pending: signal(Pending::read(&store.app())),
            expired: signal(false),
            ended: signal(None),
            link_error: signal(None),
            callback: signal(SharedString::default()),
            starting: signal(false),
            completing: signal(false),
            leaving: signal(false),
        };
        let first = stored(true);
        effect(move || {
            let told = store.skydive_auth.get();
            let news = !first.replace(false);
            untracked(|| batch(|| login.follow(told.as_ref(), news)));
        });
        effect(move || {
            let until = login.pending.with(|p| p.as_ref().map(|p| p.expires_at));
            let left = until.map_or(0.0, |until| until as f64 - unix_ms() / 1000.0);
            login.expired.set(until.is_some() && left <= 0.0);
            if left > 0.0 {
                set_timeout(Duration::from_secs_f64(left), move || login.expired.set(true));
            }
        });
        login
    }

    /// Whether the browser may still answer.
    pub fn waiting(self) -> bool {
        self.pending.with(Option::is_some) && !self.expired.get()
    }

    pub fn failed(self) -> bool {
        self.expired.get() || self.ended.with(|e| e.as_ref().is_some_and(|e| e.failed))
    }

    /// `news` is false for what was told before the page was opened.
    fn follow(self, told: Option<&SkydiveAuthEvent>, news: bool) {
        self.pending.set(Pending::read(&self.store.app()));
        let Some(told) = told else { return };
        let failed = |words: &str| {
            Some(Ended {
                failed: true,
                words: words.to_owned().into(),
            })
        };
        self.ended.set(match told.status.as_str() {
            STATUS_DENIED => failed("你在浏览器中拒绝了授权。"),
            STATUS_TIMED_OUT => failed("等待浏览器授权超时，请重新开始登录。"),
            STATUS_EXCHANGE_FAILED if told.message.is_empty() => {
                failed("授权码兑换登录令牌失败，请重新登录。")
            }
            STATUS_EXCHANGE_FAILED | STATUS_SIGN_IN_ENDED => failed(&told.message),
            STATUS_CANCELLED if news => Some(Ended {
                failed: false,
                words: told.message.clone().into(),
            }),
            _ => None,
        });
    }

    fn start(self) {
        if self.starting.get_untracked() {
            return;
        }
        self.starting.set(true);
        self.ended.set(None);
        self.link_error.set(None);
        let call = self
            .store
            .call(|app| async move { commands::skydive_login_start(&app, Some(true)).await });
        let started = async move {
            match call.await?.browser_error {
                // The link to copy instead is on the page.
                Some(why) if !self.owner.is_live() => Err(why),
                link_error => Ok(link_error),
            }
        };
        self.store.finish(self.owner, "登录 SkyDive 时出错", started, move |started| {
            self.starting.set(false);
            self.callback.set(SharedString::default());
            self.pending.set(Pending::read(&self.store.app()));
            match started {
                Ok(link_error) => self.link_error.set(link_error.map(Into::into)),
                Err(message) => self.ended.set(Some(Ended {
                    failed: true,
                    words: message.into(),
                })),
            }
        });
    }

    fn cancel(self) {
        commands::skydive_login_cancel(&self.store.app());
        self.callback.set(SharedString::default());
    }

    fn complete(self) {
        let url = self.callback.get_untracked().trim().to_owned();
        let flow = self.pending.with_untracked(|p| p.as_ref().map(|p| p.flow.clone()));
        if url.is_empty() || self.completing.get_untracked() {
            return;
        }
        self.completing.set(true);
        self.ended.set(None);
        let call = self.store.call(move |app| async move {
            Ok(commands::skydive_login_complete(&app, flow, url).await)
        });
        let done = async move {
            let receipt = call.await?;
            if receipt.ok {
                return Ok(());
            }
            Err(receipt
                .error
                .unwrap_or_else(|| "授权码兑换登录令牌失败，请重新登录。".to_owned()))
        };
        self.store.finish(self.owner, "登录 SkyDive 时出错", done, move |done| {
            self.completing.set(false);
            self.pending.set(Pending::read(&self.store.app()));
            match done {
                Ok(()) => self.callback.set(SharedString::default()),
                // The event says the same, better.
                Err(message) if self.ended.with_untracked(Option::is_none) => {
                    self.ended.set(Some(Ended {
                        failed: true,
                        words: message.into(),
                    }));
                }
                Err(_) => {}
            }
        });
    }

    fn leave(self) {
        let store = self.store;
        self.leaving.set(true);
        let call = store.call(|app| async move { commands::skydive_logout(&app).await });
        let left = async move {
            let left = call.await;
            match left {
                Ok(()) => store.skydive_auth.set(None),
                // The account may be gone all the same.
                Err(_) => store.refresh(),
            }
            left
        };
        store.finish(self.owner, "退出登录时出错", left, move |left| {
            self.leaving.set(false);
            if let Err(message) = left {
                store.fail(message);
            }
        });
    }
}

pub fn login(access: Access) -> impl IntoElement {
    let login = access.login;
    let signed_in = computed(move || {
        login
            .store
            .snapshot
            .with(|s| s.skydive_status.oauth_signed_in)
    });
    let flow = computed(move || login.pending.with(|p| p.as_ref().map(|p| p.flow.clone())));
    view()
        .child(when(signed_in, move || account(login)))
        // A new link starts with nothing pasted under it.
        .child(dynamic(move || {
            let waits = flow.with(Option::is_some);
            untracked(|| {
                if waits {
                    waiting(login).into_element()
                } else {
                    idle(login, signed_in).into_element()
                }
            })
        }))
}

/// The account signed in, and the ways out of it.
fn account(login: Login) -> impl IntoElement {
    let store = login.store;
    let name = computed(move || {
        store.snapshot.with(|s| {
            s.skydive_status
                .oauth_account_display
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "本机账号".to_owned())
        })
    });
    let plan = computed(move || store.snapshot.with(|s| s.skydive_status.oauth_plan_type.clone()));
    cell().child(
        view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                view()
                    .flex_1()
                    .min_w(px(200.0))
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        text(move || name.get())
                            .text_size(px(13.5))
                            .font_weight(FontWeight::MEDIUM)
                            .selectable(true),
                    )
                    .child(badge().label("已登录"))
                    .child(when(
                        move || plan.with(|p| p.as_ref().is_some_and(|p| !p.is_empty())),
                        move || badge().label(move || plan.get().unwrap_or_default()),
                    )),
            )
            .child(
                view()
                    .flex_row()
                    .gap(px(8.0))
                    .child(
                        button()
                            .label("切换账号")
                            .small(true)
                            .busy(login.starting)
                            .disabled(move || login.pending.with(Option::is_some))
                            .on_press(move || login.start()),
                    )
                    .child(
                        button()
                            .label("退出登录")
                            .small(true)
                            .tone(ButtonTone::Quiet)
                            .busy(login.leaving)
                            .on_press(move || login.leave()),
                    ),
            ),
    )
}

fn ended(login: Login) -> impl IntoElement {
    when(
        move || login.ended.with(Option::is_some),
        move || {
            line(move || login.ended.get().map(|e| e.words).unwrap_or_default())
                .role(AccessibilityRole::Alert)
                .text_color(move || {
                    if login.ended.with(|e| e.as_ref().is_some_and(|e| e.failed)) {
                        theme::DANGER
                    } else {
                        theme::INK_SECONDARY
                    }
                })
                .selectable(true)
        },
    )
}

/// No sign-in going on. With an account signed in, the ways to begin are beside
/// it, and only how the last attempt ended is left to say.
fn idle(login: Login, signed_in: Memo<bool>) -> impl IntoElement {
    let last = computed(move || {
        login
            .store
            .snapshot
            .with(|s| s.skydive_status.oauth_account_display.clone())
    });
    dynamic(move || {
        let signed_in = signed_in.get();
        if signed_in && login.ended.with(Option::is_none) {
            return view().hidden().into_element();
        }
        untracked(|| {
            cell()
                .child(ended(login))
                .when(!signed_in, |cell| {
                    cell.child(when(
                        move || last.with(Option::is_some) && login.ended.with(Option::is_none),
                        move || {
                            line(move || {
                                format!("{} 的登录已过期", last.get().unwrap_or_default())
                            })
                        },
                    ))
                    .child(
                        view().flex_row().child(
                            button()
                                .label(move || {
                                    if login.starting.get() {
                                        "正在生成授权链接..."
                                    } else {
                                        "生成授权链接"
                                    }
                                })
                                .tone(ButtonTone::Primary)
                                .busy(login.starting)
                                .on_press(move || login.start()),
                        ),
                    )
                })
                .into_element()
        })
    })
}

/// The link, and where the browser's answer goes if it does not come by itself.
fn waiting(login: Login) -> impl IntoElement {
    let url = computed(move || {
        login
            .pending
            .with(|p| p.as_ref().map(|p| p.url.clone()).unwrap_or_default())
    });
    let copied = signal(false);
    let error = login.link_error;
    let copy = move || {
        error.set(None);
        let url = url.get_untracked();
        spawn(async move {
            if set_clipboard_text(url).await == ClipboardWrite::Failed {
                error.set(Some("写入剪贴板失败，请手动选中链接复制。".into()));
                return;
            }
            copied.set(true);
            timer(COPIED).await;
            copied.set(false);
        });
    };
    let open = move || error.set(open_in_browser(&url.get_untracked()).err());
    let busy = move || login.starting.get() || login.completing.get();
    cell()
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    text("授权链接")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM),
                )
                .child(
                    view()
                        .flex_row()
                        .gap(px(8.0))
                        .child(
                            button()
                                .label(move || if copied.get() { "已复制" } else { "复制链接" })
                                .icon(move || Some(if copied.get() { Icon::Check } else { Icon::Copy }))
                                .small(true)
                                .disabled(login.expired)
                                .on_press(copy),
                        )
                        .child(
                            button()
                                .label("打开浏览器")
                                .icon(Icon::ExternalLink)
                                .small(true)
                                .disabled(login.expired)
                                .on_press(open),
                        ),
                ),
        )
        .child(
            text(move || url.get())
                .selectable(true)
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(theme::INK_SECONDARY)
                .p(px(10.0))
                .rounded(px(7.0))
                .bg(theme::SURFACE_SUBTLE)
                .style_when(login.expired, |s| s.opacity(0.5)),
        )
        .child(when(
            move || error.with(Option::is_some),
            move || failure(move || error.get().unwrap_or_default()),
        ))
        .child(
            when(login.expired, || failure("授权链接已过期，请重新生成。"))
                .otherwise(|| line("未自动回跳，请粘贴回调链接后点击「完成登录」。")),
        )
        .child(
            view()
                .gap(px(6.0))
                .child(
                    text("回调链接 *")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM),
                )
                .child(
                    text_field()
                        .label("回调链接")
                        .placeholder(
                            "粘贴浏览器跳转后的完整回调地址，例如 http://127.0.0.1:1455/auth/callback?code=...&state=...",
                        )
                        .mono(true)
                        .lines(3)
                        .immediate(true)
                        .value(login.callback)
                        .disabled(move || busy() || login.expired.get())
                        .on_change(move |text: &SharedString| login.callback.set(text.clone())),
                ),
        )
        .child(ended(login))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(
                    button()
                        .label(move || {
                            if login.completing.get() {
                                "正在完成登录..."
                            } else {
                                "完成登录"
                            }
                        })
                        .tone(ButtonTone::Primary)
                        .busy(login.completing)
                        .disabled(move || {
                            busy()
                                || login.expired.get()
                                || login.callback.with(|c| c.trim().is_empty())
                        })
                        .on_press(move || login.complete()),
                )
                .child(
                    button()
                        .label(move || {
                            if login.starting.get() {
                                "正在生成授权链接..."
                            } else {
                                "重新生成授权链接"
                            }
                        })
                        .disabled(busy)
                        .on_press(move || login.start()),
                )
                .child(
                    button()
                        .label("取消")
                        .tone(ButtonTone::Quiet)
                        .disabled(busy)
                        .on_press(move || login.cancel()),
                ),
        )
}
