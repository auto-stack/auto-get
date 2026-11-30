---
plan_id: PLAN-007
status: executing
feature_name: AutoGet 浏览器下载交接协议与 AutoScape 首接
author: [Codex]
created_at: 2026-11-30
updated_at: 2026-12-01
plan_revision: 1
current_step: 3
total_steps: 7
depends_on: [PLAN-004, PLAN-006, "auto-os/PLAN-082"]
supersedes_spec_components: [docs/specs/downloads-service.md, docs/specs/download-center-and-featurepack.md]
new_spec_components: []
touched_goals: []
---

# PLAN-007 · AutoGet 浏览器下载交接协议与 AutoScape 首接

## 0. 变更摘要

为普通网页文件定义从 AutoScape 到 AutoGet 的交接协议。用户在浏览器确认后，AutoGet 才接管传输。候选、交接和最终任务同源可查，拒绝或确认交接失败时仍可由浏览器下载。

## 1. 目标

- 首个消费者为 Windows AutoScape。网页下载事件形成候选，向用户提供「用 AutoGet 下载」和「继续浏览器下载」两条操作。候选保留来源、建议文件名和已知大小，满足条件的公开 HTTP(S) GET 可交接。
- 同一次浏览器下载只有一个候选、最多一个 AutoGet 任务、任一时刻只由一方执行文件传输。用户分别发起的同 URL 下载保持独立。
- AutoGet 全局窗口按 AutoScape 来源显示同一个任务，关闭浏览器后下载继续，完成文件可从现有入口定位。
- 优先保证拒绝、超时、服务不可用和进程重启时的归属清楚。依赖登录会话、请求体、`blob:`、`data:`、媒体嗅探和浏览器扩展沿后续产品路线处理。

## 2. 架构方案

| 主责 | 改面 |
|---|---|
| AutoGet（GET-007） | 交接能力声明、持久的候选与确认协议、所有者及幂等规则、调度和任务可见性。联合验收入本计划。 |
| AutoScape（产品 owner 后续取号） | WebView2 下载事件、用户确认界面、原下载回退、结果未知的恢复与确认记录。 |
| AutoUI / AutoOS（框架和装配 owner） | 原生可信调用通道、服务进程身份、每 App 权限签发与组合 pin。对照 OS-082 的部署边界另行登记实际改面。 |

实现和复审在各自主责仓的独立产品 clone 顺序进行。AutoGet 使用 `D:/autostack/auto-get` 的 `main`，AutoScape 使用 `D:/autostack/auto-scape` 的 `main`。框架变更按各仓计划工作树规约处理。

## 3. 技术栈

沿用 AutoGet Rust、Tokio、SQLite、HTTP(S) 任务服务与 `downloads.fpack/1` 的显式增量能力发现。AutoScape 使用其现有 Windows WebView2 宿主和 Auto 外壳。使用真实 WebView2、受控 HTTP 源、故障注入和预构建的 dev 产物验收。[Microsoft WebView2 下载事件文档](https://learn.microsoft.com/en-us/microsoft-edge/webview2/reference/win32/icorewebview2downloadstartingeventargs?view=webview2-1.0.4314.35)

## 4. 需求分析与背景调查

- [GET-006](archived/006-http-single-file-parallel-ranges.md) 已归档，本地 AutoGet `main` 为 `d3cc9fa6573150d543be1457acb28253de5345a4`。当前 AutoOS `4c7aea5` 仍固定 GET-004 的 `a37d90e`。联合验收重新核对已交付且远端可取的源码和发布件，避免把本地归档与桌面实际运行版本混用。
- [服务规范](../specs/downloads-service.md) 与 [service.rs](../../src/service.rs) 的 `DownloadService::submit` 已支持主体内幂等，请求成功会直接进入调度。[store.rs](../../src/store.rs) 可追踪任务和回执，现有立即提交路径不足以表达浏览器仍持有传输的阶段。
- AutoScape `6711d35` 在 [webview_probe.rs](../../../auto-scape/src/webview_probe.rs) 持有原生 WebView2 事件订阅，在 [browser_shell.rs](../../../auto-scape/src/browser_shell.rs) 裁决宿主事件。[AutoScape 路线图](../../../auto-scape/docs/design/strategy/ase-m0-delivery-roadmap.md) 已登记下载交接。当前浏览器以 `launch: native` 注册，`pac.at` 未声明下载服务。WebView2 官方 API 提供下载事件延迟完成与取消，实际的取消证据及释放时机由 T-01 在本仓锁定的运行时实测。
- [OS-082](../../../auto-os/docs/plans/archive/082-auto-get-explorer-desktop-integration.md) 实证的是下载中心和 Explorer 两个受管 VM 代理。原生浏览器的凭据承载与 [OS082-DAEMON-IDENTITY](../../../auto-os/docs/plans/DEBTS.md#os-082-下载服务身份核验open) 仍需验证。仅验证健康接口版本不足以向桌面浏览器生产路径投递凭据。
- 2026-11-30，用户确认 GET-006 已完成并要求规划下一项。本轮建立 GET-007 草案和跨仓路线指针。
- 2026-11-30，用户以 `/goal finish plan 007` 授权整链交付：在本仓 `main` 的工作、复审、有界修复与合入。不授权改动目标、验收、兼容承诺、仓库范围或预算。

## 5. 详细设计

### 5.1 候选与输入边界

- 从原生下载事件取得稳定事件标识，按浏览器配置与事件去重，将其映射为一次交接意图。同一用户另一次明确点击使用新标识。
- 首版仅接纳宿主能正向确认、可用普通 HTTP(S) GET 重取的资源。浏览器会话 Cookie、Authorization、Referer、表单请求体及页面脚本变量保持在浏览器。未能确认请求方式、资源资格或重定向边界的事件继续走原浏览器下载。验收用回环源由测试环境明确授权。
- 使用经清洗的建议文件名与 OS 签发的保存目录，服务仍执行路径校验和不覆盖发布。用户确认与服务准备均有截止时点，未在窗口内完成的交接释放浏览器原有下载流程，其迟到响应不能夺取归属。

### 5.2 交接与恢复

- 服务通过显式能力声明公布可用的交接协议。建议按「准备、确认、查询、放弃」定义动作，落地接口名由 T-01 固定。准备阶段验证主体与目标并持久记录，超时可回收，且在下载列表和调度中保持不可见。继续用现有 `/api/submit` 提交普通下载的客户端行为保持兼容。
- 用户同意且原生宿主确认浏览器原传输已退出后，才提交接管。服务按 `(owner_principal, handoff_id)` 校验身份与输入，使用同一事务确认意图并创建唯一任务。查询、重放、任务进度、来源聚合和回执从同一任务结果读取。异主体访问、同键异参、过期确认及放弃后的迟到确认均具名拒绝。
- 浏览器还拥有传输时，拒绝、取消候选、准备失败或超时均释放浏览器原下载，准备记录可丢弃。浏览器已退出且确认响应丢失时，客户端按原标识查询或幂等重放，同时显示「确认接管中」。取得明确的永久未接管结果后，用户可选择用浏览器重新下载。
- 浏览器退出或崩溃后，从可信宿主的交接记录恢复。交接终点不明确时保持可见的待确认状态，取得归属证据后才启动或重试传输。T-01 必须观察关闭页签、浏览器进程退出和确认响应丢失，确认实际宿主能辨别的状态。T-01 若无法证明正常回退及明确取消，收窄启用路径并回到计划复核。

### 5.3 受管接入与组合前置

- 原生调用链承载 AutoScape 专用普通主体，任务来源为 `autoscape`，与注册 ID `auto-scape` 的映射由受管签发固定。网页和渲染进程拿不到凭据。服务对普通主体授予自己的交接、列表与任务操作，中心继续使用既有全局能力。
- 生产启用前由 owner 补齐原生可信通道与服务进程身份验证，覆盖同接口版本的非受管实例、可信实例重启及错误通道。发现未核验实例时保持浏览器本地下载，未验证的路径不列为可交付组合。
- AutoScape 只开放普通文件候选，AutoGet 任务列表及下载中心沿用现有视图展示真实任务。新动作由 AutoScape 产品 owner 落地；AutoOS 按实际产品交付版本更新组合 pin 和权限。

### 规范增量

| delta_id | 操作 | 目标 | 交付后规则 | 验收 |
|---|---|---|---|---|
| SD-01 | modify | `docs/specs/downloads-service.md` | 增补浏览器交接能力发现、准备和确认的生效点、主体内幂等、放弃和过期与重启恢复。 | AC-01–03 |
| SD-02 | modify | `docs/specs/download-center-and-featurepack.md` | 确认前候选不可见，确认后沿用一个任务 ID、AutoScape 来源及既有列表/定位行为。 | AC-02、AC-04 |

AutoScape 原生操作和 AutoOS/AutoUI 受管边界的规范变更由对应 owner 计划核定。

## 6. 测试设计

用例待实现与执行。服务用例复用 [test_service.py](../../tests/test_service.py) 的回环入口，原生测试复用 AutoScape 项目真实 WebView2 测试方式。构建与用例分开计时，测试只用预构建 dev 产物。故障通过可控屏障触发，新增单例控制在 10 秒内。源服务器记录实际文件请求，SQLite/HTTP 回执及真实文件字节提供独立判定。

| 用例 | owner_stage / AC | 可观察结果 |
|---|---|---|
| V-01 | work / AC-01 | 真实网页产生普通 GET 候选，重复事件一条。拒绝、确认前服务不可用或准备超时后，WebView2 完成原下载，AutoGet 无任务、无文件传输。不可确认的 POST、会话和 blob 走浏览器路径。 |
| V-02 | work / AC-02 | 提前准备和并发确认；准备时零传输，确认后恰一个任务。同键异参、跨主体、过期或放弃后的领用失败。重复显式点击产生独立意图。 |
| V-03 | work / AC-03 | 分别丢失准备和确认响应，关闭页签或进程，并重启服务。核对实际下载方、状态查询、重放和回执。等待中禁止第二方开始传输，恢复后一个可见任务或具名待处理状态。 |
| V-04 | work / AC-04 | 从真正的 Windows AutoScape 网页确认接管。AutoGet 按 AutoScape 来源查得同一 ID，关闭浏览器后完成，定位实际文件并核对字节。 |
| V-05 | work / AC-03、AC-04 | 使用错误与未核验的服务、旧版能力、隔离主体、普通 HTTP/Explorer 任务与现有 FeaturePack。审计可信通道与公开输出，验证旧调用及原有权限边界。 |

## 7. 验收标准

| ID | owner_stage | 验收 |
|---|---|---|
| AC-01 | work | V-01 证明普通网页候选与真实原生回退，确认资格不足时原下载可继续。 |
| AC-02 | work | V-02 证明真正的接管前无后台传输，任务创建幂等且主体归属正确。 |
| AC-03 | work | V-03、V-05 证明结果未知和重启路径保持单一下载方，服务身份及凭据受管。 |
| AC-04 | work | V-04、V-05 在真实生产入口验收来源、后台完成与定位，并回归兼容性。 |
| AC-05 | review | 对照 AutoGet、AutoScape 和受管宿主的实际交付版本、故障证据及 SD-01/02 给出复审结论。 |
| AC-06 | merge | 核验真实组合引用、发布件、规范与提交的一致性，归档。 |

## 8. 执行步骤

有原生 TODO 工具时，在实施前登记下列任务。T-01 是当前可执行入口，查证实际运行时和归属交接边界。

- [x] T-01 验证原生下载事件和交接前置
  - owner_stage: work。查 WebView2 的下载事件、取消/延迟释放、GET 资格和进程退出证据，给出有界试验。冻结候选标识、状态转换、截止时点、版本与失败时的回退。登记 AutoScape、AutoUI、AutoOS 的主责验收和未交付前置，交 AC-01–04。
  - 证据（2026-11-30）：独立探针 `dlprobe`（dev 构建，绑定与 AutoScape `Cargo.lock` 相同的 `webview2-com 0.39.1` / `windows 0.62.2`），真实 Evergreen WebView2 运行时 `158.0.4370.45`，200% DPI 显示，真实鼠标输入（`SendInput`）。回环源 `run_t01.py` 独立记录每个请求、每块写入和连接断开，两侧用同一墙钟合并。源码、日志与 `summary.json` 在 `D:/autostack/plan-artifacts/plan-007/t01/`（`probe/src/main.rs`、`run_t01.py`、`run/<场景>/{report.json,server.jsonl}`、`suite.log`）。11 个场景各一次全量运行，单场景 3.3–10.1 s。
  - 实测事实：
    - F01 `DownloadStarting` 对 GET 链接、POST 表单、`blob:` 和不可渲染导航都会触发；有用户手势时在源站请求后 5–40 ms 到达。事件提供 URI、Content-Disposition、MIME、已知总长、建议路径和进度；**不提供请求方法、请求标识或用户手势标志**。重复事件由宿主自身去重，候选标识必须由宿主生成。
    - F02 `add_WebResourceRequestedFilter("*")` 对同一请求先于下载事件 ≤5 ms 触发，带 `Method`、`ResourceContext=DOCUMENT` 和请求头；请求携带页面 `Cookie`、`Referer`（会话只在浏览器）。`blob:` 不产生请求。GET 资格由此正向确认。
    - F03 **延迟（Deferral）不暂停传输**：持延迟 2.5 s 期间源站送完 1.2 MB，`BytesReceived` 到满；`Complete()` 后文件落在宿主指定路径且逐字节一致。
    - F04 `Pause()`：状态立即变 `Interrupted/USER_PAUSED(28)`、`CanResume=true`、`BytesReceived` 停在 0，但源站仍完整送达且连接不断；`Resume()+Complete()` 后文件完整。**不是传输停止**。
    - F05 `Cancel`（事件参数或 `DownloadOperation.Cancel`，含持延迟期间）：66–400 ms 内状态变 `Interrupted/USER_CANCELED(26)`，源站 0.2–0.4 s 后见连接中止，用户下载目录无新文件。**唯一可观测的“浏览器传输已退出”信号。**
    - F06 不调用 `Complete()` 直接释放延迟对象也会取消下载（源站约 360 ms 后断开）。
    - F07 `Handled=false` + `Complete()`：WebView2 原下载流程继续并完整落盘、逐字节一致（拒绝路径）。
    - F08 持延迟期间 `controller.Close()`：源站 240 ms 后断开，但 COM 对象一直报旧的 `InProgress`，关闭后宿主看不到终态。
    - F09 持延迟期间宿主进程退出：源站约 200 ms 后断开，该 profile 的 6 个 `msedgewebview2.exe` 在 1 s 内全部消失。浏览器侧传输随宿主进程消亡。
    - F10 同一链接两次真实点击（间隔 400 ms）产生两个请求和两个独立事件，不得按 URL 合并。
    - F11 脚本触发的无手势下载事件被延迟并成批到达，原生验收必须用真实输入。
  - 冻结的交接规则：
    - 候选标识：AutoScape 为每个事件生成 128 位随机 `handoff_id`，提示前先落本地交接记录；一次浏览器下载对应一个候选。资格：事件 URI 为 `http(s)` 且紧邻前有一条同 URI、`Method=GET` 的 `DOCUMENT` 请求；不合格事件不接管（`Handled=false`）。
    - 候选阶段：宿主持延迟并显示确认，**此间浏览器拥有传输，AutoGet 零传输**。决定截止 30 s。接受：先 `prepare`（AutoGet 校验并持久化意图、不传输）成功后再 `Cancel`，等到 `Interrupted/USER_CANCELED`（≤2 s）才 `confirm`。浏览器在决定前已完成则候选按“浏览器已完成”处理并 `abandon`，AutoGet 不建任务。拒绝、超时、服务不可用或准备失败：`Handled=false` 释放，浏览器原下载继续。
    - 恢复：宿主按本地记录（`prepared → browser_cancelled → confirm_sent`）续跑下一步，未知步骤先向 AutoGet 查询；间隙中双方都不传输（浏览器已随关闭或退出停止）。
    - 协议版本 `autoscape.handoff/1`；准备意图 10 分钟内可确认、可重放，过期具名拒绝。
  - 联合前置登记：AutoScape 侧原生入口、确认界面、回退与交接记录尚无计划号（其路线图写“后续按本仓取号”）；AutoUI/AutoOS 的原生可信通道和服务进程身份仍未交付，[OS082-DAEMON-IDENTITY](../../../auto-os/docs/plans/DEBTS.md) 仍开放。T-03 依赖这两项。
- [x] T-02 实现 AutoGet 交接协议
  - owner_stage: work。依赖 T-01。在 `src/http_api.rs`、`src/service.rs`、`src/store.rs` 接入持久意图、鉴权和事务式确认，覆盖相关回环及并发用例。
  - 证据（2026-12-01）：`store.rs` 新增 `handoffs` 表与 `prepare_handoff` / `confirm_handoff` / `abandon_handoff` / `get_handoff`，任务与回执插入抽为 `insert_new_task`，`/api/submit` 行为不变；确认在同一事务内建任务并置 `confirmed`，任务 `request_id` 为 `handoff:<id>`。`service.rs` 新增 `handoff_prepare` / `handoff_confirm` / `handoff_get` / `handoff_abandon`、惰性过期和具名错误 `HandoffError`；`http_api.rs` 新增四个 `POST /api/handoff/*` 路由、健康能力 `capabilities.handoff` 和错误映射；daemon 增测试专用 `--handoff-ttl-ms`（生产默认 600000 ms，由单测断言）。操作名为 `handoff_prepare` / `handoff_confirm` / `handoff_get` / `handoff_abandon`，`global_operations` 对交接无效。
  - 规范增量 SD-01（`downloads-service.md` v0.5）与 SD-02（`download-center-and-featurepack.md` v0.4）已写入工作树。
  - 区分性核查：把“确认后不落状态”作为受控变异，`HandoffTests` 5 例中 3 例失败（`prepared != confirmed`、重放返回 500 UNIQUE、放弃已确认意图未报 `handoff_confirmed`），单测 `handoff_confirm_is_transactional_idempotent_and_principal_scoped` 失败；还原后全部通过。
- [x] T-03 接通 AutoScape 与受管身份
  - owner_stage: work。依赖 T-01、T-02 合同冻结。由各 owner 在自己计划中交付原生 WebView2 入口、确认与回退、可信通道与 OS 签发；本计划核对对应版本及门槛。
  - 进行中（2026-12-01）：各仓计划号与工作树——AutoScape [PLAN-015](../../../auto-scape/docs/plans/015-browser-download-handoff.md)（`D:/autostack/.wt/scape-015/auto-scape`，分支 `codex/plan-015-dev`）、AutoOS [PLAN-083](../../../auto-os/docs/plans/083-autoscape-autosget-handoff-consumer.md)（`D:/autostack/.wt/os-083/auto-os`，分支 `codex/plan-083-dev`，提交 `c5016b8`：manifest 登记、`auto-scape` 主体签发、规范表）、AutoUI PLAN-135（`D:/autostack/.wt/ui-135/auto-ui`，分支 `plan-135-dev`，提交 `b6b5879f`：原生子进程按 App 注册 ID 解析 daemon 配置，单测 1/1）。AutoScape 的实现提交为 `1780a29`、`57039ed`、`3de7715`（规范），工作记录在其计划 §8–§9。三仓改动均已由独立上下文复审（只读）后合入并归档：
    - AutoScape PLAN-015：复审一轮 `needs_fix`（无阻塞，应修 7 条：回环地址校验可用用户信息绕过、ID 可由时钟推导、恢复在 UI 线程做 HTTP、关闭时可能按错提示框、接受路径测试排序不足、解析阶段未补确认/放弃、缺分支测试），修复提交 `16b7f49`（变基后）后复核 `pass`；`main` 快进至 `b1bac88`，计划归档。最终证据：单元 8/8（0.03s）、集成 5/5（36.40s；6.70 / 5.23 / 5.37 / 5.35 / 5.46s）、受影响既有套件 5/5。未覆盖分支清单见其归档计划 §9。
    - AutoUI PLAN-135：复审 `pass`（无阻塞；目录名启动的缺口记为已知限制）；变基到 `de91ee4a` 后 `master` 快进至 `895fa2b4`，计划归档；变基后重跑 `scoped_daemon_resolves_for_a_named_consumer_only` 1/1（0.01s，冷构建 4m02s）。
    - AutoOS PLAN-083：复审提出的三条应修（凭据数量与目录范围表述、`$ScapeRoot` 规范化、注明 AutoUI 依赖）随 `8401b09` 处理；`main` 快进至 `77e3fd3`，计划归档。组合 gitlink pin 留 T-07。
  - 发现：AutoUI 桌面的原生子进程启动路径（`session.rs::ensure_manifest_daemon`）解析 daemon 配置时不带消费 App 身份；对声明了 `consumer_credentials` 的 daemon 这会判为 Invalid，原生进程拿不到地址与凭据。AutoUI PLAN-135 让该路径以 App 注册 ID 解析。
  - 联合验证（2026-12-01，无桌面输入，锁屏桌面）：真实 `auto-scape.exe`（AutoScape `1780a29`）连接真实 `downloads-service.exe`（AutoGet `b2c64c1`），环境变量按桌面宿主的投递合同设置，源站独立记录传输。脚本 `D:/autostack/plan-artifacts/plan-007/t03/joint.py`，三种路径：
    - 接受：记录 `seen → accepting → prepared → browser_cancelled → confirmed`；源站先见浏览器传输在 300000 字节处连接断开，再见 AutoGet 的范围探测与完整 1200000 字节；服务恰一个任务（`source_app_id=autoscape`、`request_id=handoff:<id>`、`owner_principal=auto-scape`、`completed`）；文件与源站逐字节一致。进程 4.21 s。
    - 拒绝：记录 `seen → released → finished`；服务零任务；浏览器独自完成 1200000 字节，文件一致。进程 6.80 s。
    - 服务未启动：记录 `seen → released → finished`；浏览器独自完成，文件一致。进程 6.39 s。
  - 重启恢复（2026-12-01，AutoScape `57039ed`，真实服务；脚本 `t03/recover_joint.py`）：前一进程停在 `browser_cancelled` 后退出，重启的 AutoScape 记 `recovered_confirmed`，服务新建唯一任务并完成，文件一致（进程 5.53 s）；停在 `prepared` 且无浏览器停止记录时记 `recovered_closed`，服务放弃意图，无任务、无文件、零传输（进程 4.25 s）。
- [ ] T-04 走通真实联合下载和定位
  - owner_stage: work。依赖 T-02、T-03。用正式 Windows 启动方式完成 V-01、V-04、V-05，核对任务 ID、来源、文件和浏览器状态。
  - 进行中（2026-12-01 02:28 工作站解锁后）：
    - AutoGet 发布件：在干净的 `main`（`43eb78f`）上 `scripts/release.py build` → `auto-get-0.1.0+43eb78f`（24 件，1m07s），`install-autoget-release.ps1` 校验身份并装入组合树 `apps/auto-get/dist`。
    - 组合树 `D:/autostack/.wt/os-007/auto-os`（分支 `plan-007-compose`，基线 `77e3fd3`）：gitlink `apps/auto-get` → `43eb78f`、`apps/auto-scape` → `b1bac88`；AutoScape 原生 exe 由 `apps/auto-scape/scripts/build-auto-os.ps1 -MirrorRoot D:/autostack` 在子模块内构建（7m09s）。
    - 真实点击联合（`t03/joint_real.py`，`wvclick` 真实鼠标，真实服务，组合树 exe）：接受——`seen → accepting → prepared → browser_cancelled → confirmed`，服务恰一个任务（`autoscape`、`handoff:<id>`、`completed`），文件逐字节一致，进程 8.63s；拒绝——`seen → released → finished`，服务零任务，浏览器完成，文件一致，进程 9.03s。
    - 桌面宿主构建受阻（均为上游既有状态，非本计划改动）：Vue 入口依赖的 `auto`（auto-man）`--locked` 构建失败——auto-man 主检出 `Cargo.lock` 已被别的会话改动且与 auto-ui 主干不一致；AutoOS 桌面宿主 `os-desktop`/`auto-ui-tool` 在 auto-ui 主干及两组固定基线（AutoScape pin `b5874336`、OS-082 pin `9e6ef8e1`）上默认特性均编不过（`ase_gallery.rs` 无条件引用仅 `ace-bridge` 可见的模块）；`os-desktop` 的 `Cargo.lock` 与这些兄弟依赖不一致；带 `ace-bridge` 构建则因 AutoOS 工作区拿不到 AutoUI 的 iced 补丁而失败；在私有 auto-man 检出里让 cargo 更新锁后构建 `auto`，又因 auto-man `30891a5` 对现有 ace 板块 `Rc` 不满足 `Send` 而失败。结论：当前各仓主干的桌面 CLI 与桌面宿主都无法构建，这是 auto-man / auto-ui / auto-os 的既有状态，其中 auto-man 不在本目标授权范围内。
    - 真实点击补充两项（服务不可达、错版监听者）在 02:50 复跑时未取得结果：工作站此时已自动回到锁屏，点击未落到窗口（进程以等待超时退出 9，无交接记录）。
  - 部分证据（未完成）：见 T-03 的无桌面输入联合验证（覆盖 V-04 的任务 ID、来源与文件字节，V-01 的拒绝后浏览器完成、AutoGet 零任务）。未完成部分：经 AutoOS 桌面正式启动 AutoScape 并取得宿主投递的配置（依赖 AutoUI PLAN-135 合入后的桌面构建）、真实鼠标点击（工作站自 2026-12-01 01:05 起锁屏）、V-05 的错误服务与旧能力。
- [ ] T-05 验证中断与重启并提交证据
  - owner_stage: work。依赖 T-02–04。复跑 V-02、V-03 和既有服务/FeaturePack 兼容，记录实际配置、进程与执行时间，交 AC-01–04。
  - 部分证据（未完成）：服务侧 V-02、V-03 与兼容回归已在 T-02 提交 `b2c64c1` 上执行（见 §9 计时表）；宿主重启恢复见 T-03 的真实服务验证；浏览器侧进程退出与关闭 WebView 的传输终止见 T-01 的 F08、F09。仍缺：在真实 AutoScape 中关闭页签/退出进程并以真实服务复跑 V-03、真实输入，以及 V-05 的桌面组合核对。
- [ ] T-06 复审交接及规范增量
  - owner_stage: review。依赖 T-05。复查丢失确认、重复请求、非受管服务和真实桌面结果，交 AC-05。
- [ ] T-07 准备组合交付并归档
  - owner_stage: merge。依赖 T-06。核对已发布产品与系统 pin，写回规范、路线图和归档，交 AC-06。

## 9. 复审记录

- 2026-11-30 · stage new · PLAN-007 r1 · outcome pass · 已核对 GET-006、现有组合 pin、AutoScape 事件边界和 OS 身份债务。next work T-01。各联合前置的交付状态见 §10。

- `stage: work | plan_id: PLAN-007 | plan_revision: r1 | outcome: blocked | worktree_path: D:/autostack/auto-get | branch: main | base_commit: d3cc9fa | code_commit: a69e5c6, b2c64c1（规范 ac100ef，计划 198fd71） | dependency_revisions: auto-lang=a79b74f15（只读）；WebView2 运行时 158.0.4370.45，webview2-com 0.39.1 | task_ids: T-01, T-02 | evidence: 见 §8 与 D:/autostack/plan-artifacts/plan-007/（`t01/`：`probe/src/main.rs` sha256 前缀 729d3943、`run_t01.py` 10aa0e0f、`suite.log` bdf8cc8a、`run/summary.json` b4e146b8；`t02/`：`cargo-test.log`、`test-service.log`、`test-cli.log`、`test-dual.log`） | blockers: T-03 的联合前置未交付，见 §10 | next_responsible_role: user`

  就绪记录：
  - 工作项结果：AC-02、AC-03 的服务侧（V-02 全部、V-03 的服务重启与丢失响应、V-05 的隔离主体与旧调用兼容）通过；AC-01、AC-04 及 V-03 的原生中断路径需要真实 AutoScape，未执行。AC-02、AC-03、AC-04 仍为未达成，不交复审。
  - 未关闭的合同内发现：无。T-01 的实测改变了 §4 对“延迟即暂停”的假设（F03），设计按 §8 T-01 的冻结规则执行，目标、验收与范围不变；SD-01 已写入宿主义务。复审时需据此复核 §4、§5.2 的措辞。
  - 测试（2026-12-01，dev 构建，`b2c64c1` 之前的 `a69e5c6` 代码加 `b2c64c1` 的健康窗口修正；修正后重跑 `HandoffTests` 5/5、`cargo test` 25/25 与既有健康用例）：

    | Test module / actual scope | Result | Preparation/build | Tests | Total wall time |
    |---|---|---|---|---|
    | `cargo test --locked --offline`（`download_core` 单测） | 25/25（22 既有 + 3 新增） | 增量 <5s | 0.21s | 3.8s |
    | `tests/test_service.py`（`target/debug/downloads-service.exe`） | 22/22（17 既有 + 5 新增） | 复用 dev 产物 | 17.7s | 18.0s |
    | `tests/test_cli.py`（`target/debug/auto-get.exe`） | 12/12，复用 dev 产物 | 0 | 1.4s | 1.5s |
    | `tests/test_dual_track.py`（Vue/VM 前门与 FeaturePack 兼容） | 7/7，复用预构建产物 | 0 | 18.2s | 20.6s |

    机器占用：启动回归前曾后台轮询约 6 分钟等待他会话编译结束（23:59–00:06），回归执行期间（00:06–00:07）他会话（`lang-1170` 的 `ace-text-runtime` 构建与 `case-ac-language-parity` 测试）再次启动，未再次等候；结果全部通过。T-01 探针的 11 场景全量运行中 `transfer_cancel` 一例探针未产出报告（驱动 90 s 超时），单独复跑 3/3 通过，原因未定位（同批其余 10 例正常）。

    | New case ID | 行为与判定 | Profile | Actual elapsed seconds | Result / <=10s gate |
    |---|---|---|---|---|
    | `store::tests::handoff_confirm_is_transactional_idempotent_and_principal_scoped` | 准备不建任务；同键异参冲突；确认恰建一个任务且重放同 ID；放弃已确认意图报 `HandoffConfirmed`；他主体不可见；放弃后确认报 `HandoffClosed` 且不建任务 | dev | 0.19 | Pass |
    | `store::tests::handoff_table_is_created_for_databases_from_earlier_plans` | PLAN-006 之前的库结构打开即建 `handoffs` 表，重开后意图仍在 | dev | 0.07 | Pass |
    | `service::handoff_defaults_tests::production_handoff_window_and_protocol_name_are_fixed` | 协议名 `autoscape.handoff/1`、默认窗口 600000 ms、负夹取为 0 | dev | 0.06 | Pass |
    | `HandoffTests.test_handoff_health_capability_is_additive` | 健康响应同时含校验算法与 `handoff` 能力，v1 字段不变 | dev 服务 | 0.36（含进程启动与清理） | Pass |
    | `HandoffTests.test_handoff_prepare_is_invisible_and_confirm_creates_one_task` | 准备后列表/来源/源站请求为空；6 个并发确认同一 `task_id`、仅一个 `created`；文件逐字节等于源；全局窗口同一 ID；同 URL 第二意图为独立任务 | dev 服务 | 1.11 | Pass |
    | `HandoffTests.test_handoff_named_rejections` | 同键异参 409 `handoff_conflict`、越权路径 403、畸形 ID/URL 400、无操作授权 403、跨主体与未知 ID 404 `handoff_not_found`、放弃后确认 409 `handoff_abandoned`、放弃已确认 409 `handoff_confirmed` | dev 服务 | 0.57 | Pass |
    | `HandoffTests.test_handoff_expired_intent_refuses_late_confirm` | 窗口内确认成功、窗口外确认 409 `handoff_expired` 且重放准备不重开；健康报告生效的窗口 | dev 服务 | 1.09 | Pass |
    | `HandoffTests.test_handoff_survives_restart_and_lost_responses` | 丢失准备响应后重启、丢失确认响应后重启，`get` 与重放收敛到同一任务，文件逐字节一致，列表仅一个任务 | dev 服务 | 1.19 | Pass |

- `stage: goal | plan_id: PLAN-007 | plan_revision: r1 | round: 1 | from: drafting | to: executing | status: executing | outcome: blocked | worktree: D:/autostack/auto-get | commit: 3764c91 | next: user`

- `stage: goal | plan_id: PLAN-007 | plan_revision: r1 | round: 2 | from: executing | to: executing | status: executing | outcome: waiting | worktree: D:/autostack/auto-get | commit: 1e0d464 | next: user`

- `stage: goal | plan_id: PLAN-007 | plan_revision: r1 | round: 3 | from: executing | to: executing | status: executing | outcome: pass | worktree: D:/autostack/auto-get | commit: 5934d93 | next: work`

- `stage: work | plan_id: PLAN-007 | plan_revision: r1 | outcome: waiting | worktree_path: D:/autostack/auto-get（另见 AutoScape `.wt/scape-015`、AutoUI `.wt/ui-135`、AutoOS `.wt/os-083`） | branch: main | base_commit: d3cc9fa | code_commit: b2c64c1（AutoGet）；1780a29 / 57039ed / 3de7715（AutoScape，codex/plan-015-dev）；b6b5879f（AutoUI，plan-135-dev）；c5016b8（AutoOS，codex/plan-083-dev） | dependency_revisions: auto-lang=a79b74f15（只读）；WebView2 运行时 158.0.4370.45 | task_ids: T-03（实现已交付，待各仓合入）、T-04（部分）、T-05（部分） | evidence: §8 T-03 的无桌面输入联合验证与重启恢复验证；日志在 D:/autostack/plan-artifacts/plan-007/t03/ | blockers: 工作站锁屏，真实输入与桌面正式启动无法执行 | next_responsible_role: user`

| Test module / actual scope（2026-12-01，T-03） | Result | Preparation/build | Tests | Total wall time |
|---|---|---|---|---|
| AutoScape `cargo test --locked --offline --lib download_handoff` | 6/6 | dev 增量 | 0.03s | 4.9s |
| AutoScape `--test autoscape_download_handoff`（真实进程、回环源站与桩服务） | 4/4 | 复用 dev 产物，`--prep-only` 预构建 provider | 22.38s | 29.8s（含编译） |
| AutoScape 既有 `autoscape_webview_new_tab` / `autoscape_plan010_omnibox_and_tabs` | 2/2、3/3 | 复用 | 10.03s、11.91s | 28.7s |
| AutoUI `--lib scoped_daemon_resolves_for_a_named_consumer_only` | 1/1 | C: 盘冷构建 5m15s | 0.01s | 5m15s |
| 联合 `t03/joint.py`（accept / decline / service_down，真实服务） | 三路径符合预期 | 复用两边 dev 产物 | 4.80s / 6.80s / 6.39s | — |
| 联合 `t03/recover_joint.py`（stopped / unknown，真实服务） | 两路径符合预期 | 复用 | 5.53s / 4.25s | — |

| New case ID（AutoScape PLAN-015） | 行为与判定 | Profile | Actual elapsed seconds | Result / <=10s gate |
|---|---|---|---|---|
| `p015_v01_decline_keeps_the_browser_download` | 拒绝后 `seen → released → finished`，桩服务零调用，源站完整送达，文件字节一致 | dev | 6.75 | Pass |
| `p015_v02_accept_cancels_the_browser_then_confirms` | `seen → accepting → prepared → browser_cancelled → confirmed`，先 prepare 后 confirm，源站连接被切断且字节不足，交接目录无浏览器文件 | dev | 4.18 | Pass |
| `p015_v03_post_download_is_skipped_and_stays_with_the_browser` | POST 只记 `skipped → finished`，桩服务零调用，浏览器完成 | dev | 5.43 | Pass |
| `p015_v04_unavailable_service_releases_the_browser_download` | 服务 5xx 时接受也释放，`released → finished` | dev | 5.91 | Pass |
| `p015_v05_*`（六例单测） | 文件名清洗、GET 资格、交接记录最新步、未受管即关闭、重启恢复两种分支、具名拒绝与未知结果的区分 | dev | 各 <0.1 | Pass |
| AutoUI `scoped_daemon_resolves_for_a_named_consumer_only` | 无身份失败；`auto-scape` 得到地址与凭据；未声明 App 无凭据 | dev | 0.01 | Pass |

- `stage: goal | plan_id: PLAN-007 | plan_revision: r1 | round: 4 | from: executing | to: executing | status: executing | outcome: waiting | worktree: D:/autostack/auto-get | commit: 67e48fb | next: user`

- `stage: goal | plan_id: PLAN-007 | plan_revision: r1 | round: 5 | from: executing | to: executing | status: executing | outcome: waiting | worktree: D:/autostack/auto-get | commit: 94e4d22 | next: user（解锁工作站）`

- `stage: goal | plan_id: PLAN-007 | plan_revision: r1 | round: 6 | from: executing | to: executing | status: executing | outcome: blocked | worktree: D:/autostack/auto-get | commit: e791cd0 | next: user（解锁工作站）`

- `stage: work | plan_id: PLAN-007 | plan_revision: r1 | outcome: blocked | worktree_path: D:/autostack/auto-get；组合树 D:/autostack/.wt/os-007/auto-os（分支 plan-007-compose） | branch: main | base_commit: d3cc9fa | code_commit: b2c64c1（AutoGet 服务）；AutoGet 发布件 auto-get-0.1.0+43eb78f | task_ids: T-04（部分） | evidence: §8 T-04；D:/autostack/plan-artifacts/plan-007/t04/（release/、real-accept/、real-decline/、各构建日志） | blockers: 桌面入口无法从各仓主干构建（上游）；工作站间歇锁屏 | next_responsible_role: user`

- `stage: goal | plan_id: PLAN-007 | plan_revision: r1 | round: 7 | from: executing | to: executing | status: executing | outcome: blocked | worktree: D:/autostack/auto-get | commit: b41c248 | next: user`

- **阻塞（2026-12-01 02:55）**：T-04 的“正式 Windows 启动方式”尚未完成，两个独立原因。
  1. 上游：桌面 CLI（auto-man `auto run --desktop`）与桌面宿主（auto-os `os-desktop`）从当前各仓主干都构建不出来——auto-man 锁文件与 auto-ui 主干不一致且其代码对现有 ace 板块编不过；auto-ui 默认特性下 `ase_gallery` 引用仅 `ace-bridge` 可见的模块；auto-os 工作区不含 iced 补丁。解除条件：auto-man / auto-ui / auto-os 的 owner 让标准桌面入口可从主干构建（或提供可用的桌面预构建件），之后按 `scripts/desktop.ps1` 以组合树为 OS 根启动。
  - 2026-12-01 用户决定：**把 auto-man 加入本目标授权范围，由本目标修复**标准桌面入口的构建问题（按 auto-man 仓流程立项）。
  2. 环境：工作站自动锁屏，真实鼠标输入间歇不可用。解除条件：验收期间保持解锁（调长自动锁屏时间）。
  已取得的替代证据：正式构建的 AutoScape exe + 真实鼠标点击 + 真实服务的接受与拒绝两条路径（见 T-04）。仍缺：经桌面启动器启动 AutoScape 并取得宿主投递配置的实证、下载中心按 AutoScape 来源显示同一任务、真实点击下的服务不可达与错版监听者。

## 10. 待澄清事项

- T-01 先证明锁定的 WebView2 实际运行时可以正向区分可转交下载，给出浏览器原传输停止的可观测证据，以及重启不丢失用户意图的方案。
- 原生受管通道和服务实例身份尚待 owner 交付。T-01 核实 owner 计划、版本和复现实验；生产签发及真实桌面接入等待这两项前置通过。
- 联合验收前确认 GET-006 及新增交接版本的正式发布可获取性，记录实际采用的 AutoGet/AutoScape/AutoUI 及 AutoOS pin。
- **阻塞（2026-12-01）**：T-03 需要 AutoScape 与 AutoUI/AutoOS 的交付，均不在本仓，也都不存在。AutoScape `6711d35` 没有进行中的计划（`docs/plans` 仅 `archived`），其路线图写“后续按本仓取号”；AutoOS `4c7aea5` 未交付 AutoScape 的原生可信通道、服务进程身份和 `auto-scape` 主体签发，[OS082-DAEMON-IDENTITY](../../../auto-os/docs/plans/DEBTS.md) 仍开放。本目标的授权范围是 PLAN-007 与本仓，不包括在其他仓立项。T-04、T-05、T-06、T-07 因此无法开始。
  - 2026-12-01 用户决定：**扩展本目标授权**，由同一目标在 AutoScape、AutoUI、AutoOS 各自按其仓流程立项并交付 T-03 的联合前置，再回到 T-03–T-07。目标、验收、兼容承诺与预算不变。
  - 解除条件（任选其一，需用户决定）：
    1. 扩展本目标授权，由同一目标在 AutoScape（原生入口、确认界面、回退与交接记录）、AutoUI/AutoOS（可信通道、进程身份、主体签发与组合 pin）各自立项并交付，然后回到 T-03；
    2. 由各仓 owner 分别交付上述三项，交付后以同一目标 `/goal finish plan 007` 继续 T-03。
- **等待（2026-12-01 01:05 起）**：工作站处于锁屏，真实鼠标注入无法生效。解除条件：解锁工作站并保持到联合验收结束，然后以 `/goal finish plan 007` 继续 T-04。 截至 02:10 连续三个等待轮次（第 4–6 轮）工作站仍锁屏，按目标循环规则记为 `blocked`；其余可独立进行的工作（T-03 三仓交付、复审与合入）已完成，没有不依赖桌面输入的剩余工作。AutoOS 的组合 gitlink pin（`apps/auto-get` 仍在 `a37d90e`、`apps/auto-scape` 在 `dbb5a96`）与含 AutoUI PLAN-135 的桌面构建随 T-04/T-07 进行。T-04 的正式桌面启动与真实点击验收（V-01、V-04、V-05）需要桌面保持解锁。已完成的替代证据见 T-03（无桌面输入的真实服务联合验证）。另有两条修正：拒绝路径不再用 `Handled=false`（实测 WebView2 自身流程不采用宿主路径，文件会落到用户默认下载目录），改为宿主保持接管并完成延迟，由浏览器继续写入交接目录；下载目标路径须按平台分隔符拼写。
- 环境：2026-12-01 01:40 D: 盘写满（681 GB，100%），导致一次 AutoUI 测试构建失败；已删除本目标在 `.wt/ui-135` 的构建产物（8.3 GB），`D:/autostack/.wt/scape-015/auto-scape/target`（7.7 GB）仍保留供联合验证复跑，归档时清理。
  - 交付 AutoScape 侧时须遵循 §8 T-01 的冻结规则：`Cancel` 后等到 `Interrupted/USER_CANCELED` 再 `confirm`；延迟对象必须存活到决定作出；无手势的脚本下载不能作为验收输入。
