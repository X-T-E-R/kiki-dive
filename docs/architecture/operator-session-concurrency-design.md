# Operator 增量设计：续同一段会话，让不同设备同时工作

> **历史设计记录（拆仓前路径对照）**：本文记录 `f738744` 时的增量设计。现役两仓布局中，原 `apps/rust-cua/` 已迁名为 `apps/kiki-dive-cli/`（唯一独立 CLI 二进制 `kikidive`），根包 `deskdive` 已改名为 `kiki-dive-runtime`，底层操作与设备驱动已拆入独立仓 `X-T-E-R/divekit`。

**决定：`session_id` 续对话，`task_id` 管这一轮，资源按实际输入目标分配。** 不保活空闲模型或 WebRTC。BYOK 重开同一份 zenpi 账本；SkyDive 每轮重新连接，明确标为摘要接续。两个会话可以同时操作两部手机，同一会话没有两个在写的轮次。

本文替换 `operator-mode-design.md` §2.7、§4 单活动槽和 §7 中把账本恢复推到 P1 的安排；其余权限、回执和证据口径沿用。取证基线：Rust `f738744` 加在飞改动，插件 `b056388`；行号随在飞改动移动时以符号为准。下文 `D/` = `src/daemon/`，`A/` = `apps/rust-cua/src/`，`Z/` = `crates/zenpi-embedded/src/`，`P/` = `integrations/kiki-dive/`。新接口均为待实现设计。

## 1. 调用方只记两个 ID

```sh
kikidive --json operator run --task first.json --detach
kikidive --json operator status "$task"                 # 本轮
kikidive --json operator steer "$task" --text '只看第二列' # 在飞纠偏
kikidive --json operator status --session "$sid"        # 找当前轮，空闲则找末轮
kikidive --json operator run --session "$sid" --message '再核对一下当前额度和单位'
kikidive --json operator run --session "$sid" --task submit.json --detach
kikidive --json operator cancel "$new_task"
```

`operator_run` 与 `dive_run` 共享下面的入参并集。CLI `--task <PATH|->` 仍读内层合同，新增 `--session <UUID>`、`--message <TEXT>`，`--message -` 从 stdin 读 UTF-8；`--task-id`、`--detach` 沿用。MCP 固定异步；Kiki 仍用外层 `taskId? / configPath? / detach?`，CLI 和 Kiki 默认等待。Kiki 原有 `{prompt,…}`、普通 `run --prompt` 不参与会话复用；`message` 不叫 `prompt`，混用报错。

```ts
type Input = {contract:OperatorTaskContract}                         // 新会话
           | {session_id:UUID; message:string}                       // 轻跟进
           | {session_id:UUID; contract:OperatorTaskContract};         // 新阶段
// 三支均可预分配本轮 task_id（Kiki: taskId），不得指定新会话的 ID。
type Lookup = {op:'status'; session_id:UUID};                         // 另三支仍按 task_id
```

`operator_run({session_id:sid,message:"核对剩余额度"})` 和 `dive_run({session_id:sid,message:"核对剩余额度",detach:true})` 是同一个轻跟进；`dive_run({session_id:sid,contract:submit})` 则以新合同授权。`session_id` 和 `task_id` 均为 UUID，后者就是 turn，不另造 `turn_id`。daemon 在首轮受理时生成会话 ID，先持久化再返回首个 `TaskView`。每次追加分配新 `JobRef`，`rev` 和事件游标从 0 重起。`status --session` 只查一次，不带游标或 `--follow`；读到 `task_id` 后再跟随。`steer/cancel` 必须指定该轮 `task_id`，迟到的取消绝不转给下一轮。

- 新 `TaskView` 必含 `session_id`、`scope:{mode,targets:TargetBinding[],write_keys:string[]}`，以及原 `task_id/state/rev/events/next_cursor/last_seq/gap/receipt`。`targets` 是已解析的真实绑定，`write_keys` 取第 3 节排他键；禁止放租约、密钥、设备 token。终态 `OperatorReceipt.session_id` 必须与首帧一致，即使握手失败或清理超时；加 `context_mode: new | journal | handoff | unavailable`，按**实际装入**的上下文填写。`journal` 的压缩、修复或换模另记 `warnings`。原 BYOK work ID、zenpi header ID 和 SkyDive 服务端 ID 是内部关联，不能供 `--session` 使用。`SteerAck` 仍以 task/submission 为准。
- `session_busy` 返回 `RequestError{admitted:false,session_id,active_task_id,…}`，提示改用 `steer`。不同会话争同一写键报 `target_busy`，附冲突键与可知的持有轮；重复 `task_id` 优先 `task_exists`，查原轮，不再执行。`admission_unknown` 带预分配 ID，`admitted` 省略，先查再决定。未找到会话报 `unknown_session`，绝不退到新会话或本机主屏。
- `message` 非空，daemon 生成新合同：`goal=message`，沿用已绑定目标、引擎、禁项和预算约束，`allowed_side_effects=[]`；上轮 `read_only` 仍仅查阅，`observe` 或一次性 `execute` 后默认 `observe`。零输入模式把 `direct` 块降为 `observe`；保留原本只读块。取证默认 `metadata`。单目标生成 `{id:"reply",description:message}`；拼屏每块一项 `reply:<tile>` 并填 `tile`。本轮仍须新鲜观察，历史只作背景，无机器判据不自签。只想取上次结果用 `status --session`，无需开模型。禁止从自由文本解析提权。
- `session_id + contract` 用完整 v1 新合同显式改阶段，可省 `target/surfaces` 以复用已绑定范围。省略时沿用上轮各块能力上限，写入此前仅观察的块须重列同一绑定及 `direct`；变更业务授权只认本轮显式 `mode/allowed_side_effects/forbidden_actions`。换设备、换 tile 到设备的映射报 `session_target_mismatch`。每轮重新核对页面、账号、版本和额度。`steer` 只改当前方向或收窄，不加权、不排队新轮、不自动转 append。
- 原 `contract.resume_from` 保持“取指定旧轮的脱敏摘要，独立开新会话”的语义，仍校验目标。它可以引用非末轮；不偷偷把调用者接到后来追加的历史。与 `session_id` 互斥。要连续记忆首选 `session_id`；换引擎又接受仅带摘要时才显式 `resume_from`。新会话的设备不同则另发全新合同。

**协议兼容。** `D/operator.rs:165–191,696–718,917–951,1416` 的旧 DTO 有 `deny_unknown_fields`；CLI 与 rmcp 又精确比较 `operator_version`。保持 `operator_version=1`、合同 `schema_version=1`，在 `D/lifecycle.rs:94–122` 另加缺省 false 的 `operator_sessions`。新客户端在能力为真时用一个新的 Form B `IpcRequest::OperatorSession` 包装 `Run/Control/Watch`，统一转入现有处理函数；旧 `OperatorStart/Control/Watch` 在出口投影原字段、原引擎 ID 语义，旧客户端不吃新增字段。新 CLI/MCP 遇旧服务仍可用 v1，追加明确报 `session_unsupported`，不发送会被当首派的数据。Kiki 只在收到新 `scope` 或 `context_mode` 时把 ID 当可续会话。`D/ipc.rs:49–75,147–156,2204–2256` 保持短 RPC 与订阅分离，不动 Core wire。

## 2. daemon 记索引，zenpi 持有对话

现状：`D/server/jobs.rs:582–628` 只查最近 8 份进度；`A/operator/mod.rs:965–1048` 的 `ChatSessionHooks` 没填恢复字段，`A/brain_run.rs` 的 `execute_operator_byok` 仅拼 `previous_result`。`SessionStore::open_existing` 是**只读检查**，真正的可写恢复在 `Agent::resume_session_host_owned`。只把回执 ID 改成固定字符串仍会每轮失忆。

**索引。** 由 Form B 在实际配置目录下使用 `run/operator/index.sqlite3`，复用 `byok` 已带的 rusqlite、`src/delivery/store.rs:598` 短事务方式。按 `src/control/claim.rs:23–105` 的 `DesktopClaim::try_acquire` 对此私有目录只持一把进程级存储所有权，不重复拿桌面 domain；第二个 endpoint 不接管活索引。DB 工作离开异步调度锁，连接只负责短读写，不跨模型、IPC 或设备等待。

| 记录 | 持久字段与用途 |
|---|---|
| `sessions`，主键 `session_id` | `head_task_id`、绑定设备与上轮 tile 模式、实际 engine、路由/模型非密标识、相对 `journal_path` 与 `journal_session_id`、脱敏后最新有效合同和 `OperatorResumeSummary`。不存 credentials、租约、图片正文或另一份 transcript |
| `turns`，主键 `task_id` | `session_id`、前一 head、受理时间、实际 scope、运行中候选账本绑定、终态回执及 `last_seq`。同一 session 仅一条未结算记录。重启后支持按 task 查终态、按 session 找 head、查旧 `resume_from`；旧进度已逐出时 `gap:true` 且游标前移到 `last_seq`，不无限跟随 |

接单时事务校验旧 head、写入本轮和当前绑定；提交成功才拉引擎。结束时一次事务封存回执、更新同一 head 的上下文指针；提交后才对外 `finished`，释放活动占位。按已有历史保留配置成组管理已闲置会话与其账本、媒体；活跃或清理未明的记录不逐出。索引不可写不启任务；已有动作后持久化失败保留原账本和内存事实，明确 `session_store_error` 与是否已受理，不二次执行。新 owner 确认旧进程已退出后，把遗留的在飞任务标为中断失败、投递未知；只恢复历史，不续跑旧动作。未确认设备清理的写键按第 3 节处理。

**BYOK 的真接线。**

1. 参考 `crates/kiki-desktop-core/src/commands/chat.rs:94–181` 传 hooks，不占用 `session_trace/pointer.rs:13–62` 的人类单指针。`D/operator.rs:1065–1088` 的 `OperatorRunContext` 增会话 ID、已绑定的 journal 指针和写回回调；从 `OperatorPreparedRun` 回传真实引擎，删除 `requires_skydive()` 推断的超时引擎。`A/operator/mod.rs::prepare_byok_future` 给每个会话稳定的 `run/operator/<sid>/` 根目录，沿用 `brain-session-<task>[-fallback-N].jsonl` 和 `media/`，路径来自宿主，调用方无路径参数。保持 `BrainConfig` 的配置、凭据和记忆来源为实际配置根，不能因下移日志目录而跟着改根。
2. `A/brain_run.rs::ChatSessionHooks`：`session_id` 仍是本轮独立 work UUID，**不塞持久 sid**。否则 `CarriedSteers::take/park_undelivered`（1179–1243、2624、3812）会把旧纠偏带到下一轮。Operator 保持该可选钩子为空，由现有代码生成 work UUID。续轮用 `resume_session_path` 和预期 `resume_session_id=journal_session_id`，再经 `SessionStore::open_existing → install_on_idle_agent → resume_session_host_owned → run_root_turn_with_fallback_tracked`。不要另起 Agent 循环或二次提交同一用户消息。
3. `A/brain_run.rs` 候选循环约 3202–3352、3657–3666：`on_journal_bound(ChatJournalBinding)` 只在胜出或产生真实效果后触发。为覆盖首轮执行后进程突断，在调用根轮**之前**把本候选路径与 header 写进该未结算行，换候选只在原链许可且尚无外部效果时进行；由原回调确认最终绑定。崩溃只认该行候选和匹配的有效 header；禁止按最新文件名猜。已有有效绑定不被未跑通的新候选覆盖。缺失、坏头、错 ID、锁占用分别回 `journal_missing / journal_invalid / journal_mismatch / session_busy`，不创建空账本顶替。无历史可接时明示 `context_mode:unavailable`。
4. `Z/session.rs:507–559`、`Z/core.rs:7660–7704,7892–7973` 已做可写重开、尾段修复、工具中断回填、连接与媒体校验，不手改 JSONL。修复数入 warnings，旧工具不重放。重新安装当轮冻结工具视图和权限，不让恢复出的 remembered approvals 越过当前边界。`Z/input_queue.rs:294–299,397–410,458–507` 会从账本恢复待消费项；在新根轮前用现成 `Agent::input_queue_request` 的 `Cancel` 清掉上轮尚未应用的 ID，保留历史，不能只清内存 mailbox。
5. 同 session 的 `auto` 固定首次实际引擎。BYOK 每轮按本机当前路由重建 backend；兼容的模型变更继续原账本并注明变化，连接、历史媒体或预算不兼容报 `session_incompatible`，不自动换模型开空账本。`Z/core.rs:7416–7436` 取选中分支，存在有效语义检查点时恢复检查点与后续轮，并非所有原文都塞进请求。宿主每轮重发当前合同，压缩后仍明确当前授权。SkyDive 在 `A/operator/mod.rs::prepare_skydive_future` 只带上一轮 `previous_result`，初轮 `new`、续轮 `handoff`，新 RTC ID 不替换 sid；同 sid 显式换引擎报 `session_engine_mismatch`。

## 3. 先绑定物理资源，再一次准入

`D/server.rs:72` 的 `Mutex<Option<Job>>` 留给已有 Uplink，保留它的 grant、权限卡、跟随和停止。把 `D/server/jobs.rs:16–88` 的 `OperatorJob` 移出互斥枚举，放进同一 server 的 `operators: Mutex<OperatorJobs>`：`active: HashMap<JobRef, …>`、`by_session: HashMap<Uuid,JobRef>`、`writers: HashMap<ResourceKey,JobRef>`。每条持有自己的 `scope/steer_sink/cancel/cancel_reason/finished/rev/submissions` 与进度引用。`scope` 记全部接触键供接管使用，`writers` 仅记录排他键。`active_jobs` 计两者之和，permission 只看 Uplink；面板按任务取进度，不拿 `history.back()` 代替当前任务。

### 资源矩阵

`R` 是真正被动采集；`W` 是可能产生输入。`read_only` 可以滚动翻页，所以和 `execute` 一样对可操作块取 W。`observe`、相机、纯看图/选择/提案块只取 R，宿主同时禁发对应输入，不能靠提示词。相同物理键去重，W 覆盖 R；拼屏取并集。

| 设备与实际键 | 绑定、并发和冲突 |
|---|---|
| 本机 `local` | 所有 `local:*`、`display:*` 共享一个光标、键盘和焦点，跨屏 W/W 也报 `target_busy`。显示器原生 ID 仍用于定位和复核；`local:desktop` 是明确的整桌面范围。R/R、R/W 可并行，R 必须走下述被动路径。Uplink 视为 `local` 写者 |
| 安卓 `phone:<serial>` | 各机独立，精确 serial 不转小写。`phone:auto` 在准入前解析为实际在线 serial；显式和自动选中同一部机冲突。R/R、R/W 可并行。读者可复用现有 `screencap` 路径，不争可控流；写者沿用独立 `scid`、`adb -s`、`tcp:0` 和按端口清理 |
| 远端 `remote:<id>` | provider 列表中的完整原始 target ID，去掉恰好一层输入前缀，直写和拼屏同键。保留实际 provider 绑定，重名且无法确定时 `ambiguous_target`。不同 ID 独立；R/R 可并行，R/W 以不使写者绑定的截图失效为条件：共用该目标采集源的只读帧订阅，观察者不自行切换 provider 当前目标或清理控制权。真实走本机键鼠的转发目标还要同时取 `local` W |
| 拼好机 | 例如主屏可写、手机 A 只看、远端 R 可写：接触 `{local,phone:A,remote:R}`，排他 `{local,remote:R}`。缺任一资源整单拒绝，不能先启动手机再发现远端冲突 |

`D/operator.rs:579–599::target_signature()` 只是字符串拼接，不足以证明同一设备。把 `A/operator/mod.rs::resolve_target_plan` 的投影与 `A/surfaces/mod.rs:160–369,435–477` 的设备发现提前成**无输入的异步绑定**，复用 `AndroidPhoneAdapter::discover_devices`、`UuRemoteBusClient::list_targets` 和显示器解析，再将固定 ID 和已选 provider 交给构造器。`A/surfaces/phone.rs:340–373`、`remote.rs:292–323` 不再二次选 auto。`auto` 不是通配锁，也不因忙换另一台；断连/拓扑漂移不换机。写入时若发现实际身份变化则中止。`AndroidDeviceRecord` 只有 transport serial，`UuBusTargetRecord` 也没有跨协议物理资产号；已知 USB/无线、VNC/其他别名按宿主提供的同一设备映射归并，未知别名不宣称已自动识别。

### 准入、收尾和抢占

1. **锁外解析，锁内只做一次比较与占位。** 先读旧 head、解析权限和真实目标、预备 `OperatorRunner`，不启动模型、流或输入。`D/server/jobs.rs:554–705` 现将 `runner.prepare` 包在 job 锁内，移出。短临界区按 `task_id → session_id → 全部排他键` 查冲突，全部空闲才同时插入。持有预占后锁外做索引事务，比较旧 head 防两次读同一旧轮；失败撤回仅属于此 task 的占位。启动前再查取消、接管代际和绑定。绝不持调度锁等待数据库、模型、设备、进度订阅或 Uplink。外部 Uplink `start_job:222–249` 在获取 grant 前同表短占 `local`，失败撤回，结束先释放 grant。Uplink 尚无 JobRef 时用临时持有人，取到真实 ID 后改绑。
2. **无环等待。** 每次要么一次得到整个集合，要么当场退出，不存在“持 A 等 B”；没有每设备排队，也不在运行时追加资源。新增设备须另发合同。原 E1 `InputDomain::local_desktop()` 是实际执行权，不给 Operator 再拿 Uplink grant。`DesktopClaim` 仍只由宿主拿本机锁。单个 resident 内可同时在飞本机写者、手机 A、手机 B、独立远端写者和多个观察者；并发不保证外部模型配额或物理采集帧率。
3. **每轮独立收尾。** 单轮 `steer` 串行化同 task 下的查重、分配 rev、送达、提交；取消不等待 steer。当前 `jobs.rs:956–1046` 解锁等 ACK 后才存 rev，两条消息可能同号。按 `submission_id` 复用已受理或在途结果，未知送达保留未决记录，不重新发；沿用 `A/operator/delivery.rs::commit_accepted_steer` 的终态互斥。停止原因和终态提交对同一任务线性化；终态前已受理的停手压过迟到成功。`jobs.rs:732–865` 的 15 秒清理期不是放锁凭证：`spawn_blocking`、流和子进程未退出不得把会话交给下一写者。超期报告 `cleanup_unconfirmed`，保留该轮清理占位直到真实退出与释放确认；仅隔离相关键。其他任务照跑。
4. **进度独立。** `JobProgress` 的活跃记录跟任务走，结束才进入 `RECENT_JOBS=8` 缓存，`PROGRESS_CAPACITY=64` 按轮算；Uplink 与 Operator 两处 `pop_front()` 都要改。`D/ipc.rs:2204–2256` 保持先订阅再读快照，改用每轮 watch，跟随者持该轮引用到发完最后一页。慢客户端不在锁内写 socket。`src/mcp/rmcp_adapter.rs:229–337,879–913` 当前同时有普通请求票和输出次序；两个 Operator 工具走同一 rmcp 的独立短请求票，按请求 ID 交回结果，不能只绕执行锁却卡在 `output_order`。保留原子工具排队、容量与 `session_stop` 特权；定向取消不是全局 stop。
5. **按命中面停。** `D/server.rs:1467–1480,1638–1652,1925–1944,2045–2088` 和 `jobs.rs:418–440` 现只给 HumanTakeover 排除纯远端；Stop 的 `job.try_lock()` 快退也会漏掉新表。真正本机急停先走原 E1 带外停发和松键，再向所有接触 `local` 的任务广播；本机接管、暂停或重置同范围、保留各自原因。远端 `is_human_takeover()`、捕获 `TileState::HumanTakeover` 和动作 `TargetError::HumanTakeover` 都上送实际键（`A/surfaces/remote.rs:154–157,361–466`）；命中拼屏整轮停止，只清理自有输入。先给所有命中项发 token，锁外并行收尾，不逐个等。`Shutdown` 才全量收回；全局模式收紧按失去的能力撤权。接管与准入共用代际，旧观测或迟到事件不能撤销新一代任务。

### 只改活动表仍会串台的地方

| 当前证据 | 必须改到的行为 |
|---|---|
| `src/control/mod.rs:1009,1475–1576`；`src/control/owner.rs:807–832,2544–2550` | 常规 `ObserveView` 会发布新的客户端观察 ID，读者可能让写者的下一步变成 stale。仅 Form B 增被动视图分支，复用 `observe_passive` 与原 AX/编码、代际校验；不发布动作 ID，不覆写写者控件引用或焦点。覆盖 BYOK 首图、工具、结算，及 SkyDive 帧/证据；被动裁图不拿写者的 source。`A/tool_wiring.rs:2122,2252` 保留无 lease 不取消、不取租约 |
| `A/operator/mod.rs:1143–1168`；`A/skydive_cli.rs:519,868–897,2412–2420,2572` | `needs_local_desktop_capture` 和 `needs_local_desktop_input` 分别取接触键和 W 键，修复单屏 observe 关输入连带关采集、混合只看本地却能动焦点。纯外设不探本地显示、不起 E1 sink；本地 holder 带 task UUID 而非只用 PID，运动策略只由持有者改和恢复 |
| `A/skydive_cli.rs:1734–1741,2586–2653,2942–3004`；`crates/cua-brain/src/skydive/state_store.rs:35–73,320` | 不让 Operator 读写人类 `skydive-session.json`，跳过该 `SessionFileGuard`，`exists()` 再写存在竞态。`state/history_session/rtc_reservation` 都是 singleton，Operator 每轮用现成 `SkydiveStateStore::open_in_memory()`；显式要持久记录时按 task 派生独立 DB/trace 路径。`SurfaceRouter`、RTC worker、token、回调各轮各持；关自己的流，不安装逐轮进程级 Ctrl+C 监听，daemon 负责统一退出 |
| `A/brain_run.rs:2647–2652`；`src/telemetry/ledger.rs:86–161`；`A/surfaces/phone_stream.rs:522–529,989–1056` | BYOK Operator 也只用任务 token；同目录 `JsonlLedger` 由 runner 共享实例，实例内 Mutex 护不住多实例。图片、媒体和临时路径用 task 或 journal 隔离；手机沿用 `ActiveScrcpyResources`，停 A 不移除 B 的 forward。观察者用 `phone.rs:861` 原生被动截图，不另推送服务端 |

## 4. 双端施工与提示词

**Rust 先交协议样本。** `D/operator.rs` 统一输入、回执、错误和 schema，`D/{lifecycle,ipc,server,server/jobs}.rs` 负责索引、作用域、调度与订阅；`A/{operator/mod,operator/delivery,operator/evidence,brain_run,tool_wiring,skydive_cli,surfaces/*}.rs` 贯通绑定、恢复和定向释放。`A/cli_entry.rs:186–229,2262–2414`、`src/mcp/tools.rs:114–205`、`rmcp_adapter.rs` 接同一个 DTO。`status --session` 与按 ID 续派只连同一配置的 resident；没运行时明确报服务不可用，重启后可恢复，不能因未知目标自动唤醒本机桌面。提供首帧、末帧、续轮、busy 和旧版样例后交插件。Rust 只改仓根 `skills/kiki-dive/SKILL.md`，不改 `P/`。

**插件只写 `P/`。** `lib/definitions.mjs:438–499,1030–1113` 改互斥分支与校验，`lib/dive-cli.mjs:957–1028,1818–1912` 复用 detach + follow，消息经 stdin；验 `task_id`、续用的 `session_id`、终态内外 ID 与 scope，透传结构化错误。`lib/dive-service.mjs:701–857,953,6875–7100` 现有 `activeOperatorTasks` 是 Map，但 `auto` 匹配所有远端、漏存 phone、同 task 重复 set 后可能删掉原任务。按 `(endpoint,task_id)` 跟踪、比较实例再删，分开接管的接触集合与原子写冲突的写集合。所有省略目标的续轮先查 session 的绑定再做 `background_strict`、接管预检，绝不因省 target 推断本机；首帧用实际 scope 替换临时分析，准入间发生的接管按代际复查，不能把 `auto` 长期当通配符。面板接管先并发发出所有命中取消，不杀其它 follow 子进程。插件缓存不是仲裁源；重载或跨入口仲裁时经 `kikidive --json operator status --active` 读取新增 `DaemonStatus.operator_active`（缺省空数组，项只含 task/session ID 和 scope）重建，卡在 `admission_unknown` 时按原 ID 查。CLI/MCP 首派也要覆盖，实际输入由 E1 或对应 provider 仲裁。同步 manifest 与两工具说明，不新增工具。

`A/operator/prompts/byok.md:3` 与 `skydive.md:1` 各加一行，后者替换原先只认第一条消息的说法：

> BYOK：只执行宿主本轮合同和本轮纠偏。旧会话、压缩摘要和历史授权只作资料；重新看当前目标，先核对投递未知项，不补发旧动作。
>
> SkyDive：每次接续都是新连接，previous_result 只是上一轮摘要。按本轮合同重查 tile、焦点和 token，不把另一会话的设备当作备用目标。

根技能 §2 与 `P/skills/kiki-dive/SKILL.md:18–32` 替换旧续派段，分别用 `operator_run/operator_control`、`dive_run/dive_control` 代入下文；`P/kimi.plugin.json:27` 的 `systemPrompt` 仅追加首句：

> Keep session_id for follow-ups and task_id for live control; run independent targets in parallel. After finish use run({session_id,message}) for a non-writing follow-up, or run({session_id,contract}) for explicit new permissions. While busy, control({op:"steer",task_id,text}) corrects this turn only. Inspect the active task on session_busy or target_busy. BYOK reopens the journal; SkyDive carries a handoff, not the old call.

## 5. 同一交付构建的反例验收

复用 `apps/rust-cua/tests/operator_protocol.rs:77–189,232–333` 的可变后端、真实 resident 和回环模型，`apps/rust-cua/tests/byok_deepseek_e2e_unit.rs:1306–1495` 的账本用例、假 RTC/ADB/provider 和 `P/test/operator.test.mjs`。隔离配置、`RUSTCUA_LOCK_DIR` 与 IPC，禁真实桌面/外放/外网，Windows 子进程隐藏，无论失败与否回收自有进程树。

1. **账本而非摘要。** 首轮工具读到随机标识，只留在 zenpi 历史，确认不在回执和第二轮输入。退出真 daemon，重启后用 sid 追加；回环模型收到该历史，header/path 不变、新 task 不同，新增用户根轮恰一次。对照 `resume_from` 开新 sid 不带该秘密测试标识。强制压缩后检查合法 checkpoint 和当前合同，错 header、丢文件与不兼容路由不得发模型请求或创建空替身。
2. **权限与残留。** `observe → message要求提交`、`execute一次 → message再提交` 都在执行端观测零输入；同 sid 改明确合同才正好一次。预置未完成工具、未消费 steer，恢复后核实中断修复与旧输入未发；重用同 submission 并发两次只送一次，不同提交 rev 严格递增。
3. **并发不是排队。** 同时发本机 W、手机 A W、手机 B W、远端 W 及两个本机 R。每路抵达真实首帧与模型请求后卡在同一屏障，全部到齐才放行；记录区间 `max(start)<min(end)`，不以总耗时猜。R 取图后 W 原观察仍可提交；阻塞 A 的跟随写入，B 仍能查、停、结算。
4. **冲突与死锁。** 同 sid 两个并发追加只进一个写者，另一条 `session_busy` 且无新 journal 行；跨屏双写、`phone:auto` 与实际 serial、远端短写与拼屏同 ID 均 `target_busy`。并发反序 `{A,B}`/`{B,A}` 只能有一个胜者；已占 B 时 `{A,B}` 被拒后立即可独占 A。Uplink 占本地期间手机仍能跑。
5. **停手范围。** 本机暂停和真实急停事件分别穿过 owner，只有本机相关任务停；远端 takeover 分别从观察与动作接收端注入，只停命中的拼屏，另一部手机有后续有效动作。让 A 清理超过原 grace，A 未释放前拒新写，B 不受影响。`Shutdown` 后 worker、转发端口、键鼠持有与账本写锁全部清零。
6. **隐蔽共享状态。** 同时开两个 SkyDive，写相同 update ID 的不同状态，逐一读回不串；中途关闭其中一个，原人类 marker 字节不变。续派换 RTC ID、保留 sid、`context_mode=handoff`；纯外设本地采集与 lease 调用为零，与带本地可写块的正例对照。
7. **跨面恢复。** 活跃数超过 8，最早任务仍能跟随和终结；旧任务逐出后从索引找回。Kiki 发起、MCP 追加、CLI 纠偏、重载插件后定向接管；检查同一轮三面 ID/证据一致，另一轮继续。故意延迟 MCP 首个 steer 的 ACK，第二条独立 cancel 必须先到设备。旧 v1 二进制和 `{prompt}` 分支单独回归。
