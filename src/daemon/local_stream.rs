//! Generic local task streams and Codex App Server on stdio.
use crate::config::{UplinkConfig, UplinkKind};

use super::{
    AgentPermissionDecision as Decision, AgentPermissionRequest, JobRef,
    uplink::{Session, Steering, invalid},
};
use crate::control::CommandOutcome;
use serde_json::{Value, json};
use std::io;

pub fn codex_app_server() -> UplinkConfig {
    UplinkConfig {
        enabled: false,
        kind: UplinkKind::CodexAppServer,
        executable: "codex".into(),
        argv: vec!["app-server".into()],
    }
}

/// One job per process. Each JSON line carries the same job_ref. The agent
/// consumes prompt/steer (text) and cancel, emits progress (message) and
/// finished (snake_case CommandOutcome). EOF alone never signals success.
pub(super) async fn run(s: &mut Session<'_>, text: String) -> io::Result<CommandOutcome> {
    s.steering = Steering::Local;
    s.cancel = Some(json!({"type":"cancel","job_ref":s.job}));
    s.send(json!({"type":"prompt","job_ref":s.job,"text":text}))
        .await?;
    loop {
        let frame = s.read().await?;
        if frame["job_ref"] != json!(s.job) {
            continue;
        }
        match frame["type"].as_str() {
            Some("progress") => s.progress(&frame["message"]).await?,
            Some("finished") => return Ok(serde_json::from_value(frame["outcome"].clone())?),
            _ => return Err(invalid()),
        }
    }
}

async fn codex_frame(s: &mut Session<'_>) -> io::Result<Value> {
    loop {
        let frame = s.read().await?;
        if frame.get("error").is_some() {
            return Err(invalid());
        }
        let (Some(id), Some(method)) = (frame.get("id"), frame.get("method")) else {
            return Ok(frame);
        };
        let (id, method) = (id.clone(), method.as_str().unwrap_or_default());
        match Approval::asked(s.job, method, &frame["params"]) {
            Some((request, approval)) => {
                s.ask(request, move |decision| approval.answer(id, decision)).await?;
            }
            None => s.send(unsupported(id)).await?,
        }
    }
}

fn unsupported(id: Value) -> Value {
    json!({"id":id,"error":{"code":-32601,"message":"Unsupported method"}})
}

/// The shape in which Codex wants the answer to one of its approval requests.
#[derive(Debug, PartialEq)]
enum Approval {
    Item,
    /// A managed policy wants a person to decide on the spot. Codex sends it only
    /// to clients that say they can do that, and this one does not.
    InPerson,
    /// What a turn asks to be allowed on top of its sandbox.
    Permissions(Value),
    /// Before the item API.
    Legacy,
}

impl Approval {
    fn asked(job: JobRef, method: &str, p: &Value) -> Option<(AgentPermissionRequest, Self)> {
        let text = |value: &Value| {
            let text = value.as_str()?.split_whitespace().collect::<Vec<_>>().join(" ");
            (!text.is_empty()).then_some(text)
        };
        let reason = text(&p["reason"]);
        let (approval, title) = match method {
            "item/commandExecution/requestApproval" => {
                let command = text(&p["command"]).or(reason).unwrap_or_else(|| "运行命令".into());
                if p["kind"] == "humanCommand" {
                    (Self::InPerson, format!("企业策略要求本人当场确认：{command}"))
                } else {
                    (Self::Item, command)
                }
            }
            "item/fileChange/requestApproval" => (Self::Item, reason.unwrap_or_else(|| "修改文件".into())),
            "item/permissions/requestApproval" => {
                let mut asked = p["permissions"].as_object().cloned().unwrap_or_default();
                asked.retain(|name, grant| matches!(name.as_str(), "network" | "fileSystem") && !grant.is_null());
                (
                    Self::Permissions(asked.into()),
                    reason.unwrap_or_else(|| "使用沙箱以外的权限".into()),
                )
            }
            "execCommandApproval" => {
                let words: Vec<_> = p["command"].as_array().into_iter().flatten().filter_map(text).collect();
                let command = (!words.is_empty()).then(|| words.join(" "));
                (Self::Legacy, command.or(reason).unwrap_or_else(|| "运行命令".into()))
            }
            "applyPatchApproval" => (Self::Legacy, reason.unwrap_or_else(|| "修改文件".into())),
            _ => return None,
        };
        let request = AgentPermissionRequest {
            allow: (approval != Self::InPerson).then(|| "accept".into()),
            allow_once: Some("accept".into()),
            reject_once: Some("decline".into()),
            ..AgentPermissionRequest::new(job, &title)
        };
        Some((request, approval))
    }

    fn answer(self, id: Value, decision: Decision) -> Value {
        let accept = matches!(decision, Decision::Allow { .. } | Decision::AllowOnce { .. });
        let result = match self {
            Self::InPerson if decision == Decision::Cancelled => return unsupported(id),
            Self::Item | Self::InPerson => json!({"decision":if accept { "accept" } else { "decline" }}),
            Self::Permissions(asked) => {
                json!({"permissions":if accept { asked } else { json!({}) },"scope":"turn"})
            }
            Self::Legacy => json!({"decision":if accept { "approved" } else { "denied" }}),
        };
        json!({"id":id,"result":result})
    }
}

async fn result(s: &mut Session<'_>, id: u64) -> io::Result<Value> {
    loop {
        let frame = codex_frame(s).await?;
        if frame["id"] == id {
            return frame.get("result").cloned().ok_or_else(invalid);
        }
    }
}

pub(super) async fn run_codex(s: &mut Session<'_>, text: String) -> io::Result<CommandOutcome> {
    s.send(json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"kikidive","title":"Kiki Dive","version":env!("CARGO_PKG_VERSION")}}})).await?;
    result(s, 1).await?;
    s.send(json!({"method":"initialized"})).await?;
    s.send(json!({"id":2,"method":"thread/start","params":{}}))
        .await?;
    let reply = result(s, 2).await?;
    let thread = reply["thread"]["id"].as_str().ok_or_else(invalid)?;
    s.send(json!({"id":3,"method":"turn/start","params":{"threadId":thread,"input":[{"type":"text","text":text}]}})).await?;
    let reply = result(s, 3).await?;
    let turn = reply["turn"]["id"].as_str().ok_or_else(invalid)?;
    s.cancel =
        Some(json!({"id":4,"method":"turn/interrupt","params":{"threadId":thread,"turnId":turn}}));
    s.steering = Steering::Codex {
        thread: thread.into(),
        turn: turn.into(),
    };
    while let Some(text) = s.queue.pop_front() {
        s.steer(text).await?;
    }
    loop {
        let frame = codex_frame(s).await?;
        let p = &frame["params"];
        if p["threadId"] != thread {
            continue;
        }
        match frame["method"].as_str() {
            Some("item/agentMessage/delta") if p["turnId"] == turn => {
                s.progress(&p["delta"]).await?
            }
            Some("turn/completed") if p["turn"]["id"] == turn => {
                return Ok(match p["turn"]["status"].as_str() {
                    Some("completed") => CommandOutcome::Completed,
                    Some("interrupted") => CommandOutcome::Cancelled,
                    _ => CommandOutcome::Failed,
                });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(method: &str, params: Value) -> Option<(AgentPermissionRequest, Approval)> {
        Approval::asked(JobRef(uuid::Uuid::new_v4()), method, &params)
    }

    /// The decisions the daemon and the card can make about `request`.
    fn decisions(request: &AgentPermissionRequest) -> [Decision; 3] {
        let option = |id: &Option<String>| id.clone().unwrap();
        [
            Decision::AllowOnce { option_id: option(&request.allow_once) },
            Decision::RejectOnce { option_id: option(&request.reject_once) },
            Decision::Cancelled,
        ]
    }

    #[test]
    fn each_approval_is_answered_in_its_own_shape() {
        let yes_no = |yes: &str, no: &str| [json!({"decision":yes}), json!({"decision":no}), json!({"decision":no})];
        let network = json!({"enabled":true});
        for (method, params, title, results) in [
            (
                "item/commandExecution/requestApproval",
                json!({"threadId":"t","command":"cargo  test\n--all","reason":"why"}),
                "cargo test --all",
                yes_no("accept", "decline"),
            ),
            (
                "item/commandExecution/requestApproval",
                json!({"kind":"command","command":null,"reason":"reach the net"}),
                "reach the net",
                yes_no("accept", "decline"),
            ),
            (
                "item/fileChange/requestApproval",
                json!({"grantRoot":"/tmp","reason":null}),
                "修改文件",
                yes_no("accept", "decline"),
            ),
            (
                "item/permissions/requestApproval",
                json!({"permissions":{"network":network,"fileSystem":null,"other":1},"reason":"fetch"}),
                "fetch",
                [
                    json!({"permissions":{"network":network},"scope":"turn"}),
                    json!({"permissions":{},"scope":"turn"}),
                    json!({"permissions":{},"scope":"turn"}),
                ],
            ),
            (
                "execCommandApproval",
                json!({"command":["git","push"],"cwd":"/"}),
                "git push",
                yes_no("approved", "denied"),
            ),
            (
                "applyPatchApproval",
                json!({"fileChanges":{}}),
                "修改文件",
                yes_no("approved", "denied"),
            ),
        ] {
            let (request, _) = asked(method, params.clone()).unwrap();
            assert_eq!(request.title, title, "{method}");
            let allow = Decision::Allow { option_id: request.allow.clone().unwrap() };
            assert!(request.offers(&allow));
            let allowed = asked(method, params.clone()).unwrap().1.answer(json!(7), allow);
            assert_eq!(allowed, json!({"id":7,"result":results[0]}), "{method}");
            for (decision, result) in decisions(&request).into_iter().zip(results) {
                assert!(request.offers(&decision));
                let (_, approval) = asked(method, params.clone()).unwrap();
                assert_eq!(approval.answer(json!("a"), decision), json!({"id":"a","result":result}), "{method}");
            }
        }
    }

    #[test]
    fn only_a_person_answers_what_a_policy_reserves_for_one() {
        let params = json!({"kind":"humanCommand","command":"git push"});
        let ask = || asked("item/commandExecution/requestApproval", params.clone()).unwrap();
        let (request, _) = ask();
        assert_eq!(request.allow, None);
        assert!(request.title.contains("本人") && request.title.contains("git push"));
        let [accept, decline, cancelled] = decisions(&request);
        assert_eq!(ask().1.answer(json!(1), accept)["result"]["decision"], "accept");
        assert_eq!(ask().1.answer(json!(1), decline)["result"]["decision"], "decline");
        assert_eq!(ask().1.answer(json!(1), cancelled), unsupported(json!(1)));
    }

    #[test]
    fn other_requests_stay_unsupported() {
        for method in ["item/tool/requestUserInput", "mcpServer/elicitation/request", "item/tool/call", ""] {
            assert!(asked(method, json!({"reason":"x"})).is_none(), "{method}");
        }
    }
}
