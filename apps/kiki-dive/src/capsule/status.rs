//! What the assistant is doing, in words, and what its power button does.

use kiki_dive_contract::MicMode;
use kiki_desktop_core::{
    assistant_power::{
        AssistantControlState, AssistantEngineKind, AssistantPhase, AssistantPowerState,
        AssistantSnapshot, SentVideo,
    },
    commands::{DaemonLifecycleDto, DaemonLifecycleState},
};
use nsh_core::prelude::*;

use super::motion::MarkState;
use crate::ui::Icon;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Power {
    /// The service has not said what it is.
    Unconfirmed,
    Off,
    Starting,
    On,
    Stopping,
}

/// What the power button does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    Verify,
    /// Nothing: the assistant is on its way off.
    Stopping,
    Stop,
    CancelStart,
    /// After an emergency stop.
    Recover,
    Start,
}

impl PowerAction {
    pub const fn label(self) -> &'static str {
        match self {
            PowerAction::Verify => "核实助手状态",
            PowerAction::Stopping => "正在停止助手",
            PowerAction::Stop => "停止助手",
            PowerAction::CancelStart => "取消开启",
            PowerAction::Recover => "恢复并开启",
            PowerAction::Start => "开启助手",
        }
    }

    pub const fn icon(self) -> Icon {
        match self {
            PowerAction::Verify => Icon::RefreshCw,
            PowerAction::Stopping | PowerAction::Stop | PowerAction::CancelStart => Icon::Square,
            PowerAction::Recover | PowerAction::Start => Icon::Play,
        }
    }
}

/// The assistant's state as the capsule shows it. The level of the microphone
/// is not in it: it changes many times a second.
#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub power: Power,
    pub engine: AssistantEngineKind,
    pub phase: AssistantPhase,
    pub estop: bool,
    pub takeover: bool,
    pub mark: MarkState,
    /// A few characters, for the bar.
    pub short: SharedString,
    /// The card's title.
    pub title: SharedString,
    /// What is connected, captured and sent.
    pub activity: SharedString,
    /// What went wrong and still matters.
    pub error: Option<SharedString>,
    pub mic: MicMode,
    pub capturing: bool,
    pub muted: bool,
    pub in_flight: u32,
    pub epoch: u64,
    pub work_session: Option<String>,
}

impl Status {
    pub fn of(snapshot: &AssistantSnapshot, lifecycle: &DaemonLifecycleDto) -> Self {
        let power = if snapshot.confirmed {
            match snapshot.power {
                AssistantPowerState::Off => Power::Off,
                AssistantPowerState::Starting => Power::Starting,
                AssistantPowerState::On => Power::On,
                AssistantPowerState::Stopping => Power::Stopping,
            }
        } else {
            Power::Unconfirmed
        };
        let estop = snapshot.control == AssistantControlState::EstopLatched
            || snapshot.phase == AssistantPhase::Estop;
        let takeover = snapshot.control == AssistantControlState::Takeover
            || snapshot.phase == AssistantPhase::Takeover;
        let error = snapshot
            .problem()
            .map(|e| SharedString::from(e.trim().to_owned()))
            .filter(|e| !e.is_empty());
        let (short, title) = names(snapshot, lifecycle.state, power, estop, takeover);
        Self {
            power,
            engine: snapshot.engine,
            phase: snapshot.phase,
            estop,
            takeover,
            mark: mark(snapshot, power, estop, takeover),
            short,
            title,
            activity: activity(snapshot),
            error,
            mic: snapshot.mic_mode,
            capturing: snapshot.actual.capturing_mic,
            muted: snapshot.speaker_muted,
            in_flight: snapshot.actual.in_flight_requests,
            epoch: snapshot.session_epoch,
            work_session: snapshot.work_session_id.clone(),
        }
    }

    pub fn power_action(&self) -> PowerAction {
        match self.power {
            Power::Unconfirmed => PowerAction::Verify,
            Power::Stopping => PowerAction::Stopping,
            Power::On => PowerAction::Stop,
            Power::Starting => PowerAction::CancelStart,
            Power::Off if self.estop => PowerAction::Recover,
            Power::Off => PowerAction::Start,
        }
    }

    /// On, and doing nothing.
    pub fn resting(&self) -> bool {
        self.power == Power::On
            && self.in_flight == 0
            && !self.takeover
            && matches!(self.phase, AssistantPhase::Idle | AssistantPhase::Listening)
    }
}

pub const fn engine_name(engine: AssistantEngineKind) -> &'static str {
    match engine {
        AssistantEngineKind::Skydive => "SkyDive",
        AssistantEngineKind::Chat => "通用对话",
    }
}

pub const fn mic_name(mode: MicMode) -> &'static str {
    match mode {
        MicMode::Ptt => "按键",
        MicMode::Continuous => "常开",
        MicMode::Off => "闭麦",
    }
}

pub const fn next_mic(mode: MicMode) -> MicMode {
    match mode {
        MicMode::Ptt => MicMode::Continuous,
        MicMode::Continuous => MicMode::Off,
        MicMode::Off => MicMode::Ptt,
    }
}

fn mark(snapshot: &AssistantSnapshot, power: Power, estop: bool, takeover: bool) -> MarkState {
    if power == Power::Unconfirmed {
        return MarkState::Idle;
    }
    if estop {
        return MarkState::Stopped;
    }
    if power != Power::On {
        return MarkState::Idle;
    }
    if takeover {
        return MarkState::Takeover;
    }
    match snapshot.phase {
        AssistantPhase::Thinking => MarkState::Thinking,
        AssistantPhase::Working => MarkState::Working,
        AssistantPhase::Listening | AssistantPhase::Speaking => MarkState::Listening,
        _ => MarkState::Idle,
    }
}

fn names(
    snapshot: &AssistantSnapshot,
    service: DaemonLifecycleState,
    power: Power,
    estop: bool,
    takeover: bool,
) -> (SharedString, SharedString) {
    match service {
        DaemonLifecycleState::Starting => return ("服务启动中…".into(), "服务启动中…".into()),
        DaemonLifecycleState::Stopping => {
            return ("正在关闭…".into(), "正在关闭本地服务…".into());
        }
        DaemonLifecycleState::WaitingForDesktop => {
            return ("等待桌面…".into(), "等待桌面恢复…".into());
        }
        _ => {}
    }
    let short = match power {
        Power::Unconfirmed => "待核实",
        _ if estop => "已急停",
        Power::Off => "已关闭",
        Power::Starting => "开启中",
        Power::Stopping => "关闭中",
        Power::On if takeover => "已接管",
        Power::On => match snapshot.phase {
            AssistantPhase::Working => "执行中",
            AssistantPhase::Thinking => "思考中",
            AssistantPhase::Speaking => "播报中",
            AssistantPhase::Listening => "在听",
            _ if snapshot.actual.capturing_mic => "在听",
            _ if snapshot.engine == AssistantEngineKind::Skydive => "实时在线",
            _ => "待命",
        },
    };
    (short.into(), snapshot.activity_label.clone().into())
}

fn activity(snapshot: &AssistantSnapshot) -> SharedString {
    if !snapshot.confirmed {
        return "尚未收到桌面宿主确认，当前状态待核实".into();
    }
    let actual = &snapshot.actual;
    let either = |on: bool, yes: &'static str, no: &'static str| if on { yes } else { no };
    let mut items = vec![
        either(actual.connected, "连接：已建立", "连接：未建连").to_owned(),
        either(actual.capturing_mic, "麦克风：正在采集", "麦克风：未采集").to_owned(),
        either(
            actual.capturing_system_audio,
            "系统声音：采集中",
            "系统声音：关闭",
        )
        .to_owned(),
        either(
            actual.sharing_screen,
            "共享屏幕：推送中",
            "共享屏幕：未推送",
        )
        .to_owned(),
    ];
    if let Some(video) = &actual.video {
        items.push(picture(video));
    }
    if actual.wake_word_active {
        items.push("唤醒词：监听中".to_owned());
    }
    if actual.watching_screen {
        items.push("屏幕巡检：运行中".to_owned());
    }
    if actual.in_flight_requests > 0 {
        items.push(format!("在飞请求：{}", actual.in_flight_requests));
    }
    items.join(" · ").into()
}

/// What SkyDive is really sent.
fn picture(video: &SentVideo) -> String {
    let SentVideo {
        width, height, fps, ..
    } = video;
    let rate = match video.bitrate_bps {
        None => "码率自动".to_owned(),
        Some(bps) if bps < 1_000_000 => format!("{} kbps", bps / 1000),
        Some(bps) => {
            let rate = format!("{:.1}", f64::from(bps) / 1_000_000.0);
            format!("{} Mbps", rate.trim_end_matches(".0"))
        }
    };
    format!("画面：{width}×{height}，{fps} 帧/秒，{rate}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lifecycle(state: DaemonLifecycleState) -> DaemonLifecycleDto {
        DaemonLifecycleDto {
            connected: true,
            ..DaemonLifecycleDto::unconnected(state, true, None)
        }
    }

    fn status(change: impl FnOnce(&mut AssistantSnapshot)) -> Status {
        let mut snapshot = AssistantSnapshot::initial_off(AssistantEngineKind::Chat, MicMode::Ptt);
        change(&mut snapshot);
        snapshot.recompute_label();
        Status::of(&snapshot, &lifecycle(DaemonLifecycleState::Ready))
    }

    #[test]
    fn every_state_has_its_name_and_its_button() {
        let cases: [(fn(&mut AssistantSnapshot), &str, PowerAction); 7] = [
            (|_| {}, "已关闭", PowerAction::Start),
            (
                |s| s.power = AssistantPowerState::Starting,
                "开启中",
                PowerAction::CancelStart,
            ),
            (
                |s| s.power = AssistantPowerState::On,
                "待命",
                PowerAction::Stop,
            ),
            (
                |s| s.power = AssistantPowerState::Stopping,
                "关闭中",
                PowerAction::Stopping,
            ),
            (
                |s| s.control = AssistantControlState::EstopLatched,
                "已急停",
                PowerAction::Recover,
            ),
            (|s| s.confirmed = false, "待核实", PowerAction::Verify),
            (
                |s| {
                    s.power = AssistantPowerState::On;
                    s.control = AssistantControlState::Takeover;
                },
                "已接管",
                PowerAction::Stop,
            ),
        ];
        for (change, short, action) in cases {
            let status = status(change);
            assert_eq!(
                (status.short.as_str(), status.power_action()),
                (short, action)
            );
        }
    }

    #[test]
    fn a_stop_is_never_called_an_emergency_stop() {
        let stopped = status(|s| s.power = AssistantPowerState::Stopping);
        assert!(!stopped.estop);
        assert_ne!(stopped.mark, MarkState::Stopped);
    }

    #[test]
    fn the_details_tell_the_picture_that_is_really_sent() {
        let of = |bitrate_bps| {
            let on = status(|s| {
                s.power = AssistantPowerState::On;
                s.actual.video = Some(SentVideo {
                    width: 1600,
                    height: 900,
                    fps: 24,
                    bitrate_bps,
                });
            });
            let details = on.activity.to_string();
            details.split(" · ").last().unwrap_or_default().to_owned()
        };
        assert_eq!(of(None), "画面：1600×900，24 帧/秒，码率自动");
        assert_eq!(of(Some(8_000_000)), "画面：1600×900，24 帧/秒，8 Mbps");
        assert_eq!(of(Some(2_500_000)), "画面：1600×900，24 帧/秒，2.5 Mbps");
        assert_eq!(of(Some(640_000)), "画面：1600×900，24 帧/秒，640 kbps");
    }

    #[test]
    fn the_engine_has_the_name_the_settings_give_it() {
        let on = status(|s| s.power = AssistantPowerState::On);
        assert_eq!(on.title.as_str(), "通用对话 · 按键待命");
    }

    #[test]
    fn the_service_on_its_way_up_comes_first() {
        let snapshot = AssistantSnapshot::initial_off(AssistantEngineKind::Chat, MicMode::Ptt);
        let status = Status::of(&snapshot, &lifecycle(DaemonLifecycleState::Starting));
        assert_eq!(status.short.as_str(), "服务启动中…");
        assert_eq!(status.power_action(), PowerAction::Start);
        let status = Status::of(&snapshot, &lifecycle(DaemonLifecycleState::WaitingForDesktop));
        assert_eq!(status.title.as_str(), "等待桌面恢复…");
    }
}
