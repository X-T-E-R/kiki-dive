# Operator v2：调用方选执行器，现场决定可用能力

> **历史设计记录（拆仓前路径对照）**：本文记录 2026-12-26 时的设计决议。现役两仓布局中，原 `apps/rust-cua/` 已迁名为 `apps/kiki-dive-cli/`（唯一独立 CLI 二进制 `kikidive`），根包 `deskdive` 已改名为 `kiki-dive-runtime`，底层操作与设备驱动已拆入独立仓 `X-T-E-R/divekit`。

这是形态 B 的设计决议，不是已发布接口。对照 2026-12-26 的 Rust 候选 `wu-operator-rust@a95eff8` 和插件候选 `wu-operator-plugin@b056388`；主仓 `integration@c14c8ca` 与已安装的五工具插件都不是这两份候选。v1 调用继续按原合同；下文取代上一版并发设计中“在飞追加一律报忙”和“非本机必走 SkyDive”的设想。

**同一台手机，今天可以指定自己的视觉模型，明天可以指定 SkyDive 实时流。** 两个执行器抢同一台手机要串行；同一个执行器带两台不同手机应能并行。模型是谁、眼睛看哪里、手能做什么，分别由路由、目标和本轮合同回答。切模型不换电脑，换协议不冒充原模型还记得上下文。

证据索引：`R` 为 Rust 候选根，`A=R/apps/rust-cua/src`，`D=R/src/daemon`，`B=R/crates/cua-brain/src`，`T=R/crates/cua-targets/src`，`Z=R/crates/zenpi-embedded/src`；`P` 为插件候选的 `integrations/kiki-dive`，`K` 为 Kiki 宿主资源根，`M=K/plugins/managed`。`donors` 引用各仓 Git HEAD 的相对路径，稀疏检出按同版 blob 定位。这里借交互协议与反例，运行时直接用仓内实现。

## 一、先把真实派单跑顺

九个样本里，26 次父级输入有 **17 次是上一轮结束后的续派**，分布在 4 个案例，最长一例续派 13 次，在飞纠偏为 0。最长单轮 870302 ms。这些案例显示续聊值得优先支持，不能据此推算排队与抢占的实际使用率。最有约束力的是“只读查账 → 指定材料发信 → 再只读盘点”：历史要留下，发信授权要到期。[原设计第 19、106–122 行](operator-mode-design.md#权限是这一阶段的不由历史目标推断)

主控先查一次 `discover`，选好引擎与模型，派单立即拿到 `session_id`、`task_id`、解析后的绑定和资源。要补充就给会话发消息；要阻止本轮走错路就显式 `steer`。要扩大权限或换任务阶段就给同一个会话一份新合同。主控只等“需要我答复、暂停、结束”，拿到结果、数值或单据、证据引用、未确认项及至多三条标为非可信的顺手发现。检查点和过程按需拉取。

### 有五处看似小改，其实会令结果失真

| 旧假设 | 反例与决定 |
|---|---|
| 现有 BYOK 只能用一个模型 | Operator 只收 effort，但普通 `run` 已能在内存改 provider、model、effort，连 `RoleRoute::WithModel` 都处理了。`A/cli_entry.rs:1698–1784,2970`；`A/brain_run.rs:116–168,2941–2942` 还有 `brain_fallbacks`。**复用这套覆写和解析，显式点名时收起隐式替补**，不要新增模型配置系统。 |
| 取消 `if !is_operator` 就能跨端 | `D/operator.rs:367–381` 和 `A/operator/mod.rs:139–286,708–752` 两道拒绝之外，`A/brain_run.rs:2621–2624,2716–2769,2819–2869,3728–3767` 的开场观测、工具、检查点、释放前复核都指向本机。只改挂载会把本机桌面当作手机证据；反方向 `A/skydive_cli.rs:1810–1819` **已在挂通用工具**，也得缩到本轮。 |
| 冻结按能力过滤就够了 | `A/tool_wiring.rs:406–464` 给通用 runner 的 `required_capabilities` 是空集，`read_only` 只决定并发调度，参数原样交给 runner。按设备筛描述符后还要把真实调用固定到那台设备。 |
| `FollowUp` 就是下一张合同 | `Z/input_queue.rs:454–507,531–548` 在当前根轮将停时消费，挂在旧用户输入下。`A/brain_run.rs:2953–2995,3445–3473` 的 Chat 后续轮则用内存队列。两者都没有下一轮独立的授权、预算、证据和回执。 |
| `verified` 已能拦截投递不明 | `A/operator/evidence.rs:384–399` 确实检查，但 `A/brain_run.rs:3891–3917,4088` 和 `A/operator/mod.rs:1434–1459` 传入 `has_unknown_delivery:false`；后者计的是 `commands_succeeded`。非本机工具真正执行了什么，必须从执行端接回来。 |

## 二、一次解析三项选择，两个引擎共用同一份执行计划

### 发现的是本机可选项，不是厂商宣传目录

`control({op:"discover"})` 默认给摘要：协议版本、可选引擎及默认绑定、目标计数、工具组、可续方式、不可用原因和下一次精查示例。用 `scope:models|targets|tools|schema` 与 `engine/provider/target` 下钻，`cursor/limit` 分页。`scope:schema` 加 `topic` 只取一块精确参数和例子。普通发现不打模型、不连全部 MCP、不试点设备。预览与启动共用解析器，启动时用当前配置和设备再解析一次；发现结果不发租约。

- **BYOK**：读 daemon 当前生效的 `AppConfig.providers/routing`、`brain` 与 `brain_fallbacks` 的显式模型、可充当 Brain 的其他 provider 及各自有效默认模型。按 `(engine,provider,model)` 合并来源，保留默认顺序；`provider` 是配置 ID，`model` 是该连接上的模型标识，不拆斜杠。复用 `R/src/config/mod.rs:434–476,1609–1628,2319–2338`、`B/routing.rs:98–169`、`A/brain_run.rs:265–298`。按条解析，坏的无关条目不吞掉可用候选；`BrainConfig::from_app` 会先遍历校验所有 provider，v2 走选中路径及实际依赖的投影，不写回配置。
- **主动刷新**：限定一个已配置的 provider，复用 `R/crates/kiki-desktop-core/src/commands/provider_probe.rs:64–165` 的凭据归属、`local_only`、协议 URL 和结果解析，抽取共享部分到可被形态 B 调用的下层，别让 daemon 反依赖桌面应用。设置页接受临时 endpoint、key，Operator 不接这些字段。探测失败保留本地选项；`configured`、`listed`、`credential_present`、`last_confirmed`、`unknown` 分开，列出过不等于能推理。自定义模型可显式试用，不拿静态注册表封死新别名。
- **SkyDive**：来源是生效的 `skydive.model`、`reasoning_effort`、接入方式和真实可得的网关能力，`R/src/config/mod.rs:882–922`、`A/operator/mod.rs:321–340`。本版未见能列全账号可用模型的 Sky 协议，返回 `model_list_complete:false`，允许显式模型名按 bootstrap 验证；`provider` 留空，接入方式不是 BYOK provider。`B/skydive/protocol.rs:1985–2046` 九档是 wire 词汇，不是每个账号、模型都接受九档的证明。
- **设备与工具**：沿用 `A/capability_report.rs:125–239` 区分支持、可用、用户开关；再附该引擎能否挂载、可验的谓词、能否并行/取图、观测时间和阻塞原因。设备是本机、手机、远端；Ego、文件、MCP、Skills 是软件能力。不要把浏览器伪装成第 N 台电脑。只投影已校验的 ID、显示名、能力、布尔与错误码；不回配置对象、路径、URL、凭据引用、环境变量、上游正文。模型列表和错误文本也经出口脱敏。

### 解析顺序决定这单究竟由谁执行

1. **先约束，后排序**。显式引擎必须命中。指定 provider 限定 BYOK；指定模型只按对应引擎与 provider 匹配。未指定 provider 而模型重名，返回 `ambiguous_model` 和可选组合；已指定引擎、默认连接明确时可在该连接上使用自定义 ID。没有任何引擎或 provider 线索的未知名不跨服务碰运气。互斥参数报 `incompatible_selection`，不忽略其中一项。
2. **自动只选一次**。续轮省略或 `auto` 保持上轮实际绑定，失效报 `binding_unavailable`，不跟设置里的新默认偷偷漂移。新会话先按目标形态、工具、授权、感知能力、预算过滤；对无额外要求且两边都满足的任务，延续 v1 偏好：本机优先已有 BYOK 默认，实时拼屏选 Sky，单手机/远端优先已配 Sky，也可用 BYOK。指定 BYOK、Skill 或有效的纯工具任务绝不因设备是手机而切 Sky。无合格组合时逐项报缺口。保留原自动路由允许的同引擎替补，只在还没发生外部效果、没有不确定投递、候选仍满足全部约束时使用，逐个核对工具/视觉/资费；绑定后及显式选择不静默换路。
3. **区分请求、实际发送和对端确认**。每轮回 `requested`、`resolved:{engine,provider?,model,reasoning_effort?,source}`、`wire`、`confirmed?`、`adjustments`、`context_fidelity`。启动时未发出的字段留空；只有服务端回报才填 `confirmed`。`B/zenpi_bridge.rs:916–998` 会按 wire 映射档位，例如特定 Chat 路线的 `xhigh` 实发 `high`；`off→none`、Sky `minimal→xlow` 也明示。显式参数无法表达或被丢弃则报错。`D/server/jobs.rs:714–718` 超时兜底不能再从目标猜引擎，取准备结果中的真实绑定。
4. **把选择送到线头**。BYOK 用 `apply_run_overrides` 共用的无副作用内核，不沿用 `A/operator/mod.rs:298–319` 的“找不到就取第一个 provider”；随选中线路重算媒体、辅助视觉、工具、费率和上下文预算。Sky 给 `A/operator/mod.rs:1082–1092` 的 `SkydiveConnectCliOverrides` 补 `model`，effort 已有；顺 `A/skydive_cli.rs:1720–1726,1955–1958,2840–2844` 到 `B/skydive/protocol.rs:2334–2337,2367` 的 `session.model` 与 `session.computer.reasoning_effort`。本机指定显示器也要解析并绑定到实际视频源、输入和取证，不能只填写目标标签。

### 设备计划和软件工具共用挂载入口

把 `resolve_target_plan` 中的设备解析与 `requires_skydive` 拆开。输出一份不可变的本轮计划：实际目标、每个 tile 的模式、观察器、可写资源键、软件能力、允许的工具描述符、有效路由与预算。`A/tool_wiring.rs:5883–5998` 的 `mount_configured_targets` 增加可选范围，普通 Chat/独立 Sky 保留原用法。Operator 在发现、注册、实际调用使用同一份范围；投影前裁掉无关工具，执行前由绑定的 runner 检查当下租约、接管、目标和几何。`A/brain_run.rs:2861–2887` 与 `A/skydive_cli.rs:2760–2818` 的冻结视图、实时撤权继续使用。

| 用户选项 | 执行与观察闭环 |
|---|---|
| BYOK 本机 | 继续用 `DesktopE1Runtime`、绑定显示器、原生窗口与看屏工具。只在含本机时才有本机首帧、焦点、动作、取证和释放逻辑。 |
| BYOK `phone:<serial>` | 直接用 `AndroidPhoneAdapter` 和已保存的无线设备映射；`T/phone.rs:357–362,831–849` 的非空 serial 集只限定输入，还应固定观测/枚举，防止空集代表全部。`A/tool_wiring.rs:5033–5052` 已可把截图变为视觉输入。用独立新鲜 screencap 核验，不能数 ADB 退出码。 |
| BYOK `remote:<id>` 或现有远端别名 | 用 `kiki.cua.provider.v1` 既有 provider 和 `GuardedRemoteTarget`。`T/uu_remote.rs:1352–1422` 可枚举、默认选目标和接管，Operator 只投影所选目标，不挂夺回控制权的入口。`A/surfaces/remote.rs:55–80,137,370–374` 处理 `screenshotId` 与 `imageBase64`，而 `B/zenpi_bridge.rs:1743–1798` 只识别顶层 `image_base64/png_base64`；共用前者解码和几何，再交后者，验证真正发给模型的是该远端图。 |
| BYOK 纯软件或附加能力 | `target:null` 显式表示纯工具，须给可完成目标的能力；省略 `target` 且无 `surfaces` 的新任务仍默认本机。Ego 沿用 `T/ego.rs:122–148,189–193`；MCP 精选 server 与 tool，受现有 `allowed_tools` 约束。`A/mcp_runtime.rs:114–138` 的 `POOL.retain` 依据全局启用集断连，**不能把本轮子集当全局配置**。连接池仍按生效配置维护，本轮只请求/借用所需连接，裁剪不改变其他任务的池与注册。 |
| BYOK Skills | 指定已发现的名称，在 `B/zenpi_bridge.rs:547–556` 注册资源工具，同时用 `Z/skills.rs:169–251,299–316` 和 `Z/core.rs:2341–2355,4107,5390` 装载所选资源、目录和正文。只开布尔值会得到空技能集。不是复制 Kiki 私有技能目录；技能不授予工具权限，找不到明确报缺。 |
| Sky 本机、单手机、单远端、拼好机 | 本机用现有实时链，单非本机沿用单 tile，多块复用 `SurfacePlan/SurfaceRouter`，能力和取证按 tile；拼好机是一份实时流和一组租约，不是并发多轮。现有 BYOK 逐工具观察不假装提供合成实时流。Sky 的通用工具也按任务裁剪，避免同设备同时有原生输入、surface 和裸 target 三条写路。`B/tool_catalog.rs:24–30` 的 8 是**实时会话工具上限**，与外部 MCP 的 8 无关；保留交卷和必要 surface 工具，必要项被裁或协商失败就在动作前报缺。 |

`observe` 在宿主只给被动读取，禁止输入、可写调用和隐式切焦。`read_only` 可为查阅而导航，拿掉可机械区分的修改 API、命令、写文件；明确报告 `navigation_only` 的业务约束靠指令与现场核查，像素点击或 `ego_run` 不是可证明无副作用的沙箱。要绝对零输入用 `observe`。`execute` 必须有本轮 `allowed_side_effects`，授权内直达，不附加普遍二次确认；仍遵守用户选定的 Guide、DryRun、StepConfirm、设备与工具设置。工具 ID 取配置允许集与所请求能力的交集；`tools:[]` 表示无附加工具，不是 MCP 配置中“空即所有”。新能力默认不全挂，不用字符串解析 `forbidden_actions`。纯工具的核验应绑定相同资源的独立读回，否则给 `evidence_missing`，不能抓本机兜底。

## 三、保留会话，逐轮换合同

`session_id` 是 daemon 持久生成的逻辑会话 UUID，首个受理回执就有。`task_id` 每轮唯一，结算后不改。`submission_id` 标识一封输入，`rev` 只表示本轮已接纳的纠偏版本，`cursor` 只用来读事件。这些标识都不借用 JSON-RPC 请求号。Sky 连接 ID、BYOK journal ID、路径、root turn ID 属于内部绑定；`A/brain_run.rs:3902` 和 `A/operator/mod.rs:1445` 的 v1 `session_id` 来源不同，不能直接当成 v2 续派句柄。

| 操作 | 选择与历史 |
|---|---|
| 同会话普通续轮 | 复用已选执行器、实际目标和必要工具范围，重新取当前配置交集和现场。新合同完整重置授权、预算、验收和证据；只发消息时生成**新的查阅任务**，用新问题做目标并生成一项描述性判据，权限至多 `read_only`，上轮 `observe` 仍为 `observe`，不继承写入、截图留存或旧验收。需要写就传新合同。 |
| 同引擎改 effort 或模型 | 在下一轮边界处理；单改 effort 不必重建上下文。换模型显式选 `context_mode:direct`（BYOK 同连接，历史兼容）或 `summary`（Sky）。已开始的轮不热换模型；想下一轮换可排队，轮到时重新检查绑定版本，变化则报 `binding_changed`。模型或档位变更成功后成为本会话新默认。 |
| BYOK 直接恢复 | `A/operator/mod.rs:1010–1025` 接上 `A/brain_run.rs:2256–2282,3201–3316,3347,3660` 的 `ChatSessionHooks` 和 `on_journal_bound`，记实际获选的文件而非猜文件名。`SessionStore::open_existing` 只检查，`Z/core.rs:7660–7703` 在唯一 owner 内可写恢复，修补悬空工具，不重放。恢复失败报原因，不悄悄冷开。 |
| Sky 续轮 | `B/skydive/session.rs:2628–2641` 在终态报告发回后关流。下一轮保留逻辑 ID，新建实时连接，传脱敏事实、未决投递、证据引用与新合同，标 `context_fidelity:summary`。不保活 WebRTC 冒充完整模型上下文。 |
| 切引擎或换服务连接 | 原会话不原地换。回 `handoff_required` 和带源 `task_id` 的示例；显式 `handoff_from` + **新合同**创建新会话，记录来源，只带批准传递的脱敏摘要，不复制密钥、原图、输入坐标、授权、待办动作。可换目标，到新现场先观察。v1 `resume_from` 继续是同目标摘要新单，不能改名冒充原账本恢复。 |
| 独立试另一条路 | `fork_from` 指定已结算的源 `task_id`，P1 先限空闲 BYOK 最新干净边界，检查源头未变，生成新 ID、新账本和新合同。仅复制上下文，不回滚真实世界。非最新边界待树能力验证；Sky 无完整历史时只能显式 handoff。 |

**换模要在恢复后落实。** `Z/core.rs:2109–2174,2224–2253,7911–7952` 会读回旧 `model_selected` 并检查连接。不能只在恢复前改 `AppConfig`。沿用原连接恢复，准备绑定新模型、effort、视觉与计量的完整 backend，按 `Z/core.rs:364–380,1813–1924` 的 `Agent::select_connection` 做空闲、未决输入、历史和版本校验，先落一个事件再交换。`select_model` 单独调用要求注册表、保留原 effort（`:1730–1789`）。失败保留旧选择，历史不兼容时显式交接。`Z/protocols/history.rs:1–9` 能变换部分历史，不证明附件、连接和上下文上限都兼容。保留现有自动压缩；`compact` 用原模型压缩会计费，`fresh` 需要可重建状态，P1 才另开选择，不把 Kiki 三态冒充 zenpi 已有开关。

**为什么不立即开放 `fork_to`？** `Z/session.rs:1904–1968` 的线性分叉过滤 operation、mailbox 等，却没过滤 `input_queue`。`Z/input_queue.rs:510–548` 修复投影的 ID 又取决于会话 ID。新 ID 下恢复有重复投影风险，连“当前没有积压”也不充分。先用已消费 steer、未消费输入、外置媒体和未知动作做分叉反例，确认子本不复投、不继承待执行项与授权、引用可读，才宣告支持。不要另写 JSONL 拷贝器。

## 四、一封输入只归属一轮，忙不等于拒收

采用 Kiki `AgentSend` 的同会话寻址与投递回执（`K/docs/zh/reference/tools.md:344–359,375–379`），结合 `donors/vibex/crates/core/src/operator.rs:4182–4201` 的 `queue|steer`。选择 **默认 queue**，因 GUI 的纠偏会使余下输入失效；不是所有“再看一下”都值得中断正在提交的动作。旧 `control(op:steer,task_id)` 仍是严格只针对这一轮。

| 到达现场 | `queue` | `steer` |
|---|---|---|
| 空闲 | 起新轮，`started` | 同左；带 `expected_task_id` 且原轮已结束则 `turn_changed`，不新开 |
| 正在运行 | FIFO 保存下一轮，`queued`；不碰当前 rev、输入与最终报告 | 仅可发同范围纠偏。阻止旧方向未发动作，记录在飞动作结果，送入本轮成功后 `steered`；改工具、授权、模型或预算须排下一轮 |
| 正收尾 | 排队到 owner 退出 | 确证尚未投递且本轮正常结束，按空闲规则只转一次；已投递或结果不明绝不再开一轮 |
| 人接管、等答复、清理未完、结果不明 | 给对应恢复动作，不由队列自动唤起；已排任务可见、可撤销 | 同左，普通文字不能清接管锁、答错问题或解除急停 |

`disposition` 描述调度决定，另给 `delivery:stored|forwarded|applied|unknown|rejected`、`submission_id`、归属的 `task_id`、`rev?` 和 `queue_position?`。排队时就预分配下一轮 ID，不能把当前 ID 当下一轮；`started` 也不代表成功。BYOK 邮箱入列只算 stored，进入持久输入投影才算 applied；Sky 传输成功只是 forwarded，见当前版本的进度确认才记已确认，不能推断模型理解了。回包丢失用原 ID 查或重传，返回同一归属及最新投递状态。不同内容撞 ID 报 `id_conflict`。

- **串行的是决定，不是整段推理**。daemon 以会话为单位序列化收件、决定投向、分配 rev、受理 final、取消和切换 owner。先在短事务保留唯一提交和目标代际，才允许投递；I/O 在锁外，完成时核对相同代际。旧实现 `D/server/jobs.rs:956–1025` 先算 `rev+1`，解锁等 ACK 后才入表，两封信可能同号。final 和 steer 共享同一个决策点，不能只看 `has_accepted_final()` 再异步发送。新 rev 挂起时旧报告不能结算；队列里的下一轮不影响本轮完成。
- **单写**。沿用形态 B 已有 SQLite 能力（`R/src/delivery/store.rs:598`）做私有任务索引：会话绑定、逐轮状态和回执、投递 ID 与去重摘要、待发输入、事件及产物引用。只由当前 Agent 写 zenpi JSONL，daemon 不追加模型历史。下一轮消息保存在任务索引，由 owner 完成结算、撤销旧端口和关账后才提交一次新 root；当轮纠偏复用 `InputPort` 与 `InputKind::Steer`，保留逐条 ID，不把 `A/brain_run.rs:1484–1513` 合并后的随机 ID 当逐条消费凭证。`QueueMode::All` 不是并发执行许可。禁止旧 `CarriedSteers`、Chat 内存后续轮、未消费队列在新合同下自动补发。
- **崩溃不是事务回滚**。提交前持久记录 task、候选 journal 位置及输入 ID，在根输入写入可核对的宿主关联，绑定成功记真实 journal/turn；`B/zenpi_bridge.rs:630–657` 已有跟踪同一 root 的入口。重启只读比对：已入账补回执，确未发且仍允许的才继续；无法分辨或已触及外部效果则 `interrupted/unknown`，只读复核，不重放。不要声称 SQLite 与 JSONL 天然原子。恢复出的旧 `Received` 逐项对账，失效项由唯一 owner 经 `Z/core.rs:1100–1115` 撤销；存储故障不报已收。
- **暂停保留的是会话，不是键鼠或阻塞线程**。单轮仍可结算 `needs_human`；会话变为 `paused_human` 或 `awaiting_input`，持久保存 `pending_id`、问题类型、所缺信息、证据和恢复条件。复用 `send_user_message` 的结构化报告与 `A/operator/delivery.rs:86–123`，不再添一套审批工具。普通问题用同会话 `reply_to` + 消息答复；要继续某次写入就带作用明确的新合同。人工操作在设备端完成，接管释放由宿主确认，再显式续轮、重取观察。记录人工改变后的事实，不录按键和秘密；过期答复拒收，重复答复幂等。人类接管与 UIPI 零重试，撤销时先关输入闸，停止本轮和待自动执行的后续，明确列出保留项。只有真实快捷键才进入急停。

借鉴边界：[codex-acp steering](https://github.com/agentclientprotocol/codex-acp/blob/main/docs/steering.md) 的普通 v2 `session/prompt` 可在结束竞态下改起一次新轮；四个 outcome 属于 `_session/steering` 扩展，并非所有 [ACP v2](https://agentclientprotocol.com/protocol/v2) 对端的承诺。[Codex app-server](https://github.com/openai/codex/blob/main/codex-rs/app-server/README.md) 重连补未结束 item 是 best effort，不是完整持久事件流；[Claude Code Sessions](https://code.claude.com/docs/en/sessions) 区分恢复和分叉。`donors/cua/libs/cua/crates/cua-spaces/src/mcp/tools.rs:1269–1282` 用 force 和事后 phase 推测三态，底层 `cua-agents/src/runs.rs:1568–1639` 实际写 inbox，不能用“现在 working”倒推刚才那封信的归属。

## 五、设备并发：按真实资源一起拿，一起放

把 `D/server.rs:72`、`D/server/jobs.rs:222–249,554–580` 的全局单槽拆为原 Uplink 的旧作业槽和按任务登记的 Operator。**所有涉及同一物理输入的入口共用一个仲裁点**，包括旧 Operator、Uplink 涉及本机时、插件原子写和 v2 两种执行器。沿用原 E1 租约与 `R/src/control/claim.rs:23–105` 进程锁；daemon 的任务表负责多设备同时预留，不能用第二套锁替换底层执行期检查。多个 daemon 可命中同设备时按规范资源键共用同一排他域，跨进程用现有 try-lock 模式按序尝试、冲突立即退还，不能把锁域建在不同配置目录里。

- 全部本机屏幕、窗口共用一套键鼠。`phone:auto`、USB/无线别名先解析为真实设备，远端前缀与总线目标取同一规范 ID；证据不足以区分别名时按最小共享域排他，不把标签不同当隔离证明。运行中断连不改选。对照 `M/kiki-phone/lib/phone-run.mjs:1244–1276`、`M/kiki-uu-remote/lib/uu-service.mjs:1218–1285`。有独立 Space 证明的 Ego 按 Space，否则按共享浏览器；涉及前台或共享窗口则同时占桌面。无资源声明的任意脚本或外部 MCP 不承诺能推断其触及的设备，需有可绑定资源的适配器才能宣称与该设备隔离。第三方直接运行的 ADB 脚本并不受 daemon 锁控制。
- `read_only` 仍会导航，取写租约。只有真正不切焦、不破坏写者观察 ID 的被动观测才共享。对照 `R/src/control/mod.rs:1475–1576`。拼屏按每块的真实模式取并集、去重，一次预留或全部退还。BYOK 写手机 A 时 Sky 请求 A+B 不能先占 B；另一单 B 应能立即开跑。跨会话设备冲突回 `resource_busy`、冲突键和可等句柄，不让整机排队。`donors/cua/libs/cua/typescript/src/spaces/thread.ts:119–149` 只解决单 Space 的进程内排队，不能替代集合预留。
- 每个写入口检查任务与租约代际，切 DOM/视觉通道先重观测。人接管命中任一可写 tile，就暂停**这一整单**，不误停无关手机；重查 `D/server.rs:1475,1649,1936,2047,2081,2875` 的非定向取消、`P/lib/dive-service.mjs:701–720,822–929,6996–7035` 的本地追踪。插件 Map 只作视图，按任务和代际删除，不是锁真源。程序取消、单机接管、全局急停、daemon 关机须分流。`D/server/jobs.rs:744–822` 的清理超时只允许回未确认，不能当作阻塞线程、子进程或远端输入已退；原 owner 退出或获可靠隔离证明再放行相冲突资源。
- Sky 并行还要隔离 holder、状态库、会话文件、trace、录制和端口。`A/skydive_cli.rs:2416–2423,2472,2572–2586,2942–3004`、`B/skydive/state_store.rs:35–73` 里有全局路径与单例状态。Operator 用任务私有资源，不能动普通会话的指针。复用 `A/surfaces/phone_stream.rs:522–529,989–1056` 的 scid 与定向清理。只对已验证的并行组合通告支持，不能把同账号上游并发额度写成常量。

## 六、结果要能拿到另一台机器上核实

**状态快照与轨迹分开。** `D/server/jobs.rs:72–73,172–191,498–531` 的 8 份历史、64 条进度保留作 v1 热视图。v2 的 `status` 给会话状态、当前轮、实际绑定、最后活动时间、待答、排队摘要及最后回执；`inspect` 按会话单调序号读取稀疏事件，可按任务过滤。`cursor` 绑定会话、筛选和存储代际，返回 `next_cursor/has_more/coverage`，过期给缺口与最早可读点。先持久化后通知；先订阅再读快照，合并时按序号去重，断线或广播溢出从持久索引补读。`D/ipc.rs:2204–2256` 已有订阅样板。`donors/cua/libs/cua/crates/cua-agents/src/runs.rs:1529–1542` 提醒：大事件不能让游标永远卡住，正文外置，索引仍可翻页。

- BYOK 从 `A/brain_run.rs:1871–1927` 的 `ChatTurnEvent` 起步。`ToolStarted` 是模型提出调用，不是物理执行。另从执行端记录 `task_id,seq,rev,kind,tool,call_id,target,tile?,observation_id?,delivery?,elapsed_ms,artifact_ids?`；仅出短摘要和允许字段。Sky 在命令批次、surface、工具结果、版本确认和关流处发同形已知事件，不造逐 token 轨迹。借 `M/kiki-v42/lib/orchestrator.mjs:1554–1656` 的 `rows:null`、`degraded_reason`，缺什么说什么。一次返回默认不附图、不附原始参数、模型隐式推理或完整日志。
- 读附件用 `task_id + artifact_id + offset + length`，不接客户端路径。宿主在快照生成时登记所属任务、真实来源、MIME、长度、摘要、保留期。图走宿主生成的可交付副本；文本复用 `Z/tool_output.rs:973–1014` 的 `read_redacted_range`，不能直接出 `read_range`。`Z/core.rs:1492–1505` 的 `Agent::read_tool_output` 要求 idle，在飞只读已发布且归属明确的不可变产物，不起第二个可写 Agent。`metadata` 不产生截图附件；若合同禁止采集像素，必须用纯文本通道，禁止把“不留图”冒充“不看图”。
- 分块按字节回 `mime,size,offset,next_offset,eof,sha256,data_base64`，摘要针对交付版本，先脱敏再分块。MCP 可给完整小图的 image 内容，Kiki 支持看图才内联，否则重组校验后给**调用方本机**附件。`D/ipc.rs:1010` 响应上限 64 MiB，`P/lib/dive-cli.mjs:24,1172,1481` Operator stdout 16 MiB；原始 `n` 字节编码占 `4×ceil(n/3)`，还要给 JSON、宿主及文本副本留空间。按最小协商窗口分页，不搬 vibex 单次 20 MiB 上限（`donors/vibex/crates/core/src/operator.rs:4133–4148`）。过期、非本任务、摘要不符分别报错。
- 用量先回本轮实际 `BrainRunTelemetry` 和可得的 usage；`Z/trajectory.rs:331–375,429–463` 的 `summary_json()` 按可见历史统计，会话累计与本轮分列，缺 TTFT、缓存或费用写未知，不为每次 `status` 扫完整账本。`Z/governance.rs:14–21,81` 的 `ResourceLimits` 恢复的是账本预算，P1 再接有执行消费的增量限制。P0 保留 `R/src/config/mod.rs:641–664` 的超时优先级及 `A/operator/mod.rs:755–782` 的资费要求，等待超时不取消任务；设置正任务时限的排队项从受理计时，轮到时过期不执行。耗尽给部分证据、原因和续派点，不报完成。

### 消息投递、设备动作与业务验收是三份证据

动作沿用 `A/tool_wiring.rs:4426` 起的逐项结果，按 `call_id + action_index` 回 `effect.delivery`、`retry`、`next`。对照 `donors/open-computer-use/packages/cua-driver/typescript/computer-use/index.d.ts:20–28` 和 `donors/agent-desktop/src/dispatch/disposition.rs:3–25`：

| 设备结果 | 可用判断 |
|---|---|
| `not_delivered` | 证实未发；仅重试不会重复效果时 `safe`。接管/UIPI 仍停手。 |
| `delivered_verified` / `delivered_unverified` | 已送到，有或没有匹配后置条件。写操作不重发；回读不符也不能推断没送达。 |
| `delivery_uncertain` / `unknown` | 已发但失去终值 / 缺少判定依据。写操作 `unsafe`，只读核实，未解决时不得 `verified` 或自动重做。 |

例如五步中第三步超时，前两步已送、第三步不确定、末两步未发；汇总保留未知索引、已执行前缀和未发后缀，不把整批归成“失败可重试”。跨重启复用 `Z/core.rs:2732,2907–2922` 的未决操作和恢复裁决；确证目标状态后追加核实事件，不改写旧回执。Sky 无逐项反馈时只给可证的批次粒度。

`D/operator.rs:76–101,499–535` 现有 `window_title_eq/ax_value_eq` 限本机。P0 加 `window_present`、`ax_present`、`text_contains`，前两者用 `exists:false` 表示消失；沿用 `when:checkpoint|final`，行动后 `wait_for` 引同一检查定义，在宿主按剩余时限做可取消的只读采样，回实际耗时和稳定样本。用 `matched/mismatch/unknown` 区分命中、明确反证和无从判断。断线、旧帧、裁剪、同名歧义、树未遍历全或不可信区域零命中都不是“已消失”。若源没有完整性证明则不通告负向检查；只有画面的 tile 不接受 AX 谓词。参考 `donors/cua/libs/cua-driver/rust/crates/cua-driver-core/src/expectation.rs:600–632`、`donors/open-computer-use/packages/cua-driver/typescript/computer-use/runtime.d.ts:13–19`。在 `A/operator/evidence.rs:312–399` 同步扩展判据与 `verified` 判定；描述性证据可报完成但不是机器验真。要求判据缺证、未消未知写入、陈旧 rev、未清理、DryRun 或 execute 零执行都不能给出已核验成功。

**缓存先保住已有行为。** `donors/DSDiveX/lib/agent.js:644–676` 跳过等待帧、静态前缀在前；本仓 `A/brain_run.rs:2771–2783,2918–2929,3175–3199` 已有稳定系统词和动态尾部，`A/tool_wiring.rs:4412–4424` 已根据实际副作用更新参考帧。P0 验证跨端也按目标、几何和代际隔离，只让等待刷新当前帧，不覆盖最后有效的操作前帧。不要再加一套历史图缓存或硬限两张，更不据源代码宣称命中率提高。

## 七、两个 Operator 工具够用，前提是说明也要瘦

**`run` 送入工作，`control` 查验、等待或停止。** 插件仍是四个原子工具加 `dive_run/dive_control`，形态 B MCP 保留 `R/src/mcp/tools.rs:81–120` 的六个原子工具加 `operator_run/operator_control`。不另开 models、sessions、events 或 artifact 工具。第三个只读 inspect 只有在真实宿主必须按工具名分配只读权，或同管道控制无法并发且独立工具确实能解除阻塞时才值得；改名字本身解不了 `output_order`。

以下两份 JSON Schema 是**新增 v2 分支的模型可见投影**，不是替代 v1 的完整校验器。共用字段留在同一层，长尾嵌套结构走 `discover(scope:schema,topic:...)` 提供的 DTO 精确说明，真实入口用 Rust 类型按操作一次解析并返回具体字段和下一次合法调用。版本分派在边界，不向模型复制两个完整合同。

```json
{
  "type":"object","additionalProperties":false,
  "properties":{
    "session_id":{"type":"string","format":"uuid"},
    "submission_id":{"type":"string","format":"uuid"},
    "message":{"type":"string","minLength":1},
    "delivery_mode":{"enum":["queue","steer"],"default":"queue"},
    "expected_task_id":{"type":"string","format":"uuid"},
    "reply_to":{"type":"string"},
    "handoff_from":{"type":"string","format":"uuid"},
    "contract":{
      "type":"object","required":["schema_version","goal","mode","acceptance_criteria"],
      "additionalProperties":false,
      "properties":{
        "schema_version":{"const":2},"goal":{"type":"string","minLength":1},
        "mode":{"enum":["observe","read_only","execute"]},
        "engine":{"enum":["auto","byok","skydive"]},"provider":{"type":"string"},
        "model":{"type":"string"},"reasoning_effort":{"type":"string"},
        "context_mode":{"enum":["direct","summary"]},
        "target":{"type":["string","null"]},"surfaces":{"type":"object"},
        "tools":{"type":"array","items":{"type":"string"}},
        "skills":{"type":"array","items":{"type":"string"}},
        "allowed_side_effects":{"type":"array","items":{"type":"string"}},
        "forbidden_actions":{"type":"array","items":{"type":"string"}},
        "caller_context":{"type":"string"},"budget":{"type":"object"},
        "evidence_mode":{"enum":["metadata","screenshot"]},
        "acceptance_criteria":{"type":"array","minItems":1,"items":{"type":"object","required":["id","description"]}}
      },"not":{"required":["target","surfaces"]}
    }
  },
  "oneOf":[{"required":["contract"]},{"required":["session_id","message"]}],
  "not":{"anyOf":[{"required":["contract","message"]},{"required":["session_id","handoff_from"]}]}
}
```

```json
{
  "type":"object","required":["op"],"additionalProperties":false,
  "properties":{
    "op":{"enum":["discover","list","status","inspect","artifact","wait","cancel"]},
    "scope":{"enum":["summary","models","targets","tools","schema"]},
    "topic":{"type":"string"},"engine":{"enum":["auto","byok","skydive"]},
    "provider":{"type":"string"},"target":{"type":"string"},"refresh":{"type":"boolean"},
    "session_id":{"type":"string","format":"uuid"},"task_id":{"type":"string","format":"uuid"},
    "submission_id":{"type":"string","format":"uuid"},"cursor":{"type":"string"},
    "limit":{"type":"integer","minimum":1},"artifact_id":{"type":"string"},
    "offset":{"type":"integer","minimum":0},"length":{"type":"integer","minimum":1},
    "tasks":{"type":"array","minItems":1,"items":{"type":"string","format":"uuid"}},
    "wait_ms":{"type":"integer","minimum":0}
  }
}
```

精确分支约定：新建给合同；同会话用 `session_id` 加 `message` 或新合同二选一；合同只走 queue，`expected_task_id` 只限 steer，`reply_to` 必须命中当前待答。`handoff_from` 只配新合同；P1 `fork_from` 同位置互斥。省略提交 ID 时客户端发送前生成并保留，断线重查同一 ID。`execute` 保持 `D/operator.rs:293–323` 的显式副作用规则。`tools` 只收发现返回的能力 ID。补充与查询可很短，以下各行是独立参数，ID 和模型名仅为示意：

```jsonl
{"op":"discover","scope":"models","engine":"byok"}
{"contract":{"schema_version":2,"engine":"byok","provider":"vision-lab","model":"reader","reasoning_effort":"high","target":"phone:A","goal":"查收件箱最近一张回单","mode":"read_only","acceptance_criteria":[{"id":"r","description":"回单编号及时间"}]}}
{"session_id":"10000000-0000-4000-8000-000000000001","message":"再按编号核一下金额"}
{"session_id":"10000000-0000-4000-8000-000000000001","message":"先停下翻页，按日期倒序看","delivery_mode":"steer","expected_task_id":"20000000-0000-4000-8000-000000000002"}
{"handoff_from":"20000000-0000-4000-8000-000000000002","contract":{"schema_version":2,"engine":"skydive","model":"realtime-demo","reasoning_effort":"medium","surfaces":{"layout":"split","main":"R1","tiles":[{"id":"R1","ref":"remote:demo","mode":"direct"},{"id":"P1","ref":"phone:A","mode":"observe"}]},"goal":"按手机回单核对远端订单","mode":"read_only","acceptance_criteria":[{"id":"a","tile":"R1","description":"订单金额"},{"id":"b","tile":"P1","description":"回单金额"}]}}
{"op":"wait","tasks":["20000000-0000-4000-8000-000000000002"],"wait_ms":15000}
{"op":"inspect","session_id":"10000000-0000-4000-8000-000000000001","limit":10}
{"op":"artifact","task_id":"20000000-0000-4000-8000-000000000002","artifact_id":"a1","offset":0,"length":32768}
```

`list` 分页列会话；`status` 可按会话、单轮或提交 ID 查，`inspect` 按会话或任务读轨迹；`artifact` 要求任务和附件；`wait` 等任务集合任一达到待答、暂停或终态，返回所有已满足项与其余状态，`0` 只快查，等待取消只退订。`cancel` 针对 task，含已预分配 ID 的排队项；停掉活动轮时冻结其后续，防止下一封立刻夺回。旧 `op:steer`、`after_seq` 仍走 v1。共形的 `status/cancel` 按已登记 task 版本投影，不猜旧 UUID 是新会话。

**发现和等待不占操作队列。** `R/src/mcp/rmcp_adapter.rs:229–337,879–913` 的入场票与回包顺序都要处理，长等候和大附件不能卡住 steer、cancel、`session_stop`；按请求 ID 关联，保留既有原子调用顺序。插件 `P/lib/definitions.mjs:1107–1116` 现为 `accesses:all`，也要检查宿主是否实际允许重叠，未验前用立即返回和有界 wait，不能只加 `concurrencySafe:true`。CLI 复用 `--task -`、`--detach`、`status --follow` 的 UTF-8/NDJSON 管道，v2 消息与控制对象走 stdin。没有真实唤醒通道时只承诺 wait/follow，E5 不是后台通知。

**给模型看的上下文**：复用 `P/lib/slots.mjs:110–145` 的 E5、15 秒缓存与 200 ms 等待预算；cold 只报接管和待答，active 只放当前目标、默认绑定、相关会话短摘要及下钻指令。参考 `M/kiki-v42/lib/slots.mjs:140–161` 与 `lib/lease-store.mjs:504–575` 省去滚动正文，按可配字节预算截整条并标省略数，不在静态 system prompt 刷机型、密钥或模型表。静态指导只需“先 discover；续派用 session_id；改方向才 steer；投递不明先核实；需要原件按 ID 读取”。

## 八、实施次序和舍弃项

### P0 必须一起交付的结果，按依赖分波

| 波次 | 现有入口与增量 | 能推翻实现的验收 |
|---|---|---|
| 1. 可选且真生效 | Rust 先给出唯一 v2 DTO、发现、解析和选定绑定；保留 `operator_version:1`，`D/lifecycle.rs:93–125` 增可选版本集及能力。`A/cli_entry.rs:2223`、`R/src/mcp/rmcp_adapter.rs:469–478,1051–1055` 旧端精确比对，不能直接把 1 换成 2。 | 从真实入口指定非默认 provider/model/effort，在接收端看 BYOK 请求和 Sky bootstrap；反例含同名、缺凭据、禁用能力、无资费与替补，配置文件不变，错误出口无密钥。 |
| 2. 设备与能力 | 复用两引擎现有 runner，先交统一目标绑定、作用域挂载、实际取证和每项投递，再把全局作业拆成按资源预留。 | BYOK 手机与远端、本机零采集和零输入，正对照本机能看到输入；Ego、指定 MCP、指定 Skill 确实消费；其他任务池不断。Sky 单机、手机、远端、拼屏各从源端回读；A 与 B 时间重叠，A 与 A+B 排他，失败不占 B；本机接管不误杀 B。 |
| 3. 一条可续的会话 | 唯一 owner、持久索引、同连接改绑定、摘要交接、两种投递、暂停/答复和取消。 | 同一 BYOK 连续 14 轮跨重启，首轮独有事实仍可用；查→写→查不继承授权。两封并发纠偏不共号，报告竞态、ACK 丢失和异常退出都不重复正文或动作。人接管后旧批次零续发，过期答复无效；独立任务继续。 |
| 4. 外部调用能验收 | 同一协议接 CLI、MCP、插件、E5 和两处 Skill。复用 `P/lib/definitions.mjs:239–249,438–513,1030–1117`、`P/lib/dive-cli.mjs:957–1028,1818–1912`，v1 分支照旧。 | 断线跨 64 条进度、跨 8 个旧任务找回证据；另一台机器分块取图校验。缺树不判消失，第三步超时不重发。慢 wait 同管道发 stop/cancel 仍立即到执行端。新旧组合不识 v2 明报，不能退回旧 prompt 偷跑。 |

保留 `R/apps/rust-cua/tests/operator_protocol.rs:380,736,923,1276` 和 `P/test/operator.test.mjs:774,900,1039,1133,1195,1393` 的旧用法、虚报、干跑、断线和接管回归。插件现版 manifest 对 `parameters` 作无空格 UTF-8 JSON 序列化，`dive_run` 4717 B、`dive_control` 1300 B，合计 6017 B。交付时量**实际注册且展开后的**两项及总量；避免整份 v1/v2 并排，长说明下钻，不以 deferred 掩盖膨胀。计数分别核插件 6、支持 Operator 的 MCP 8、未挂载时原 6 和形态 A 桌面 4。最后在同一发布构建、隔离目录和真实端验收；默认快测不动人机设备，真机另行显式执行。

### P1 延后；高成本专项再后置

先做验证过的 BYOK 干净分叉、可读名与检索、手动 compact/fresh、预算增量、按 ID 编辑未消费队列。宿主已有可靠回调、可去重且有断线恢复后，再加完成唤醒与会话来源集成。任意树节点分叉、`export_steps` 离线重放、完整进程树 `SelfTargetGuard` 留 P2；若先引入屏内审批，阻止自点审批必须与那张卡同时交付。没有审批卡就不加全桌面进程黑名单。

### 坚决不抄

- 不按自然语言切权限（`donors/terminator/crates/terminator-mcp-agent/src/server.rs:5217–5233`）；不把人接管只存成旗标而循环仍跑（`donors/bytebot/packages/bytebot-agent/src/tasks/tasks.service.ts:334–339`、`src/agent/agent.processor.ts:84–104,134–149`）。借 `donors/lucky-skydive/Sources/Skydive/Session/DesktopSession.swift:1097–1121` 的松键、暂停、通知和 `donors/Windows-MCP/src/windows_mcp/desktop/control.py:409–425` 的逐击代际检查，不抄自动抢回、强制让路、硬封麦或危险词键名单。
- 不把 `isSensitive` 一类无人消费的声明当脱敏，不把退出码 0 当完成（`donors/Agent-S/integrations/openclaw/agent_s_wrapper.py:79–92`），不把中断补成 `Completed.`。不靠易失闭包恢复问题（`donors/zavora-cua-mcp/src/mcp-tasks.ts:340–364`），不把单次 rename 当并发互斥。
- 不做任意代码万能工具、整套企业租户权限系统、叶子 DAG、第二套远端协议或逐工具搬运。不让 DOM 和物理输入对同一目标各自下发（`donors/UI-TARS-desktop/multimodal/agent-tars/core/src/environments/local/browser/browser-control-strategies/browser-hybrid-strategy.ts:10–15`）。`donors/cua/libs/cua-spacesd/crates/cua-spacesd-server/src/http/mcp.rs:12–23` 的跨连接身份只说明资源归属，不能充当模型历史。形态 A、`src/desktop/win32/plan.rs` 与既有用户数据都不在这次改造范围。
