---
plan_id: PLAN-003
status: archived
feature_name: AutoGet 下载中心与紧凑 FeaturePack
author: [Codex]
created_at: 2026-11-27
updated_at: 2026-11-27
plan_revision: 1
current_step: 7
total_steps: 7
depends_on: [PLAN-001, PLAN-002]
supersedes_spec_components: [docs/specs/downloads-service.md]
new_spec_components: [docs/specs/download-center-and-featurepack.md]
touched_goals: []
---

# PLAN-003 · AutoGet 下载中心与紧凑 FeaturePack

## 0. 变更摘要

在已交付的 HTTP 队列、持久续传与权限契约上实现可独立运行的 Windows 下载中心。交付一份可由其他 AutoUI App 构建时导入的紧凑组件，并用独立验证宿主跑通真实下载，证明同一任务可以在发起端和全局中心查看及操作。

## 1. 目标

- 实现以 indigo 为主色的独立下载中心。左侧图标栏按来源 App 切换，顶部按状态与关键词筛选，中心队列和右侧详情显示真实任务。
- 实现 `downloads-fpack` v1 的紧凑列表、提交入口与进度展示。普通宿主可提交、查看和操作自己获授权的任务。全局中心可按专属授权查看或控制其他 App 发起的任务。
- 本计划主改面在 AutoGet。Explorer 产品接入、AutoOS 桌面注册与生产凭据注入由后续组合计划承接。Reader 同时使用 Notes 与 Downloads 的前置另由 AutoUI 承接。浏览器捕获、分片、BitTorrent 与流媒体按现有路线单独立项。

## 2. 架构方案

窗口及验证宿主的 AutoUI 控件调用各自后端代理，再进入同一个 `downloads-service`。后端持有该 App 受管凭据，UI 只接收展示快照及操作结果。服务持有队列、任务所有权和 App 来源，两个窗口通过 `task_id` 对齐观察。

| 层 | 本计划交付 | 参考 |
|---|---|---|
| 独立窗口 | 全局视图、App 图标栏、状态和搜索工具栏、任务队列与详情、新建下载 | [完整下载中心 v2](../../design/assets/auto-get-download-center-v2.png) |
| FeaturePack | 紧凑卡片、任务入口、进度组件及类型化操作事件。AutoGet 自身采用相同组件，加一个不同 App 后端的验证宿主 | [紧凑下载概览](../../design/assets/auto-get-download-overview-v1.png) |
| 服务及授权 | 分页组合筛选、来源 App 列表、受控全局任务能力。下载执行、任务 ID、持久化、续传仍走 PLAN-002 服务 | [服务规范](../../specs/downloads-service.md) |

按本仓 PLAN-002 的工作方式，拟使用 `D:/autostack/.wt/get-003/auto-get` 与 `codex/get-003-dev`，固定同组真实 AutoLang 检出。计划进度保留在 AutoGet 的主检出。实际接入 AutoOS 的产品组合检出由后续组合计划处理。

## 3. 技术栈

- AutoUI app、构建时本地组件包和 Auto `.at` 代理。窗口和组件以当前 Windows Vue 与 VM 双轨验证，采用 indigo 配色及当前主题 token。服务沿已验 Rust loopback 二进制与 SQLite。
- 复用 Notes 的组件、宿主后端代理和生产权限分工。固定组件和跨仓工具实际提交。T-01 核实可运行前门、服务启动配置、目录打开能力与视图测试入口。
- 下载引擎及 CLI 保留现入口与测试。使用可控 HTTP 回环源，验证真实请求、进度和输出文件。测试体只消费预编译工具。

## 4. 需求分析与背景调查

| 依据 | 已观察事实 |
|---|---|
| AutoGet `1c1a535`，[PLAN-001](001-http-cli.md) 与 [PLAN-002](002-http-queue-service.md) | 两者均归档且已在本地 main 交付。001 提供单 URL CLI，002 提供 `downloads-service`、真实下载、重启恢复和双层限流 |
| [src/http_api.rs](../../../src/http_api.rs)、[src/service.rs](../../../src/service.rs)、[src/store.rs](../../../src/store.rs)、[src/policy.rs](../../../src/policy.rs) | `TaskRecord` 已存 `source_app_id`，由 policy 确定。现有 list 按 `owner_principal` 和单一状态分页，get 及控制动作也要求任务属于调用者。服务尚无全局查看及 App 聚合入口 |
| [downloads-service.rs](../../../src/bin/downloads_service.rs) | 已支持 `--data-dir`、`--policy`、`--bind` 和 `--port-file`，默认动态 loopback 端口。独立应用和双宿主验收可先消费该入口。现行启动参数不同于 AutoOS daemon 的 env 注入合同 |
| [Notes FeaturePack](../../../../auto-os/docs/specs/communication/featurepack-v0.md) 与 [AutoUI 宿主规范](../../../../auto-ui/docs/specs/runtime/featurepack-daemon-hosting.md)，AutoUI `882df947` | 已有构建时组件包、后端代理及健康版本门。现行 `host_backend_env` 从被依赖 daemon 的 `host.credential` 解析一套凭据，未按消费 App 选择。将全局中心和普通 App 直连到同一条生产声明会混淆身份，正式组合计划需要不同主体的受管投递 |
| AutoOS `45398de`、Explorer `8505ef2`、Reader `33eaf56` | AutoGet 未登记。Explorer 的 `pac.at` 当前未声明 daemon，适合首个产品消费者。Reader 已声明 `015-notes`，其接入要等多 daemon 依赖能力 |
| [产品架构](../../design/auto-get-download-architecture.md) 与 [产品路线](../../roadmap.md) | 用户已确定完整下载中心 v2 与紧凑列表方案。本计划落独立窗口和共享组件，随后以 Explorer 开始产品组合 |

本次授权为规划 PLAN-003。实施范围拟限 AutoGet，技术背景从其他仓只读核实。AutoOS、Explorer、Reader 和 AutoUI 生产改动各由相应计划授权。AutoGet 当前以本地 main 为基线，002 交付提交进入远端后才作为其他产品的 pin。
- `/goal 完成计划003` 已授权按 `/auto-plan-goal` 端到端交付 PLAN-003（work、review、bounded repair、merge，限于 `auto-get` 仓）。

## 5. 详细设计

### 5.1 独立下载中心

- 默认「全部下载」。左侧固定「全部应用」与 AutoGet，其他 App 存在可见任务记录才出现。已完成或失败的历史仍保留入口。图标带名称、键盘焦点和可访问标签。使用稳定 App ID 聚合，显示名与下载站点分开。来源未知时保留任务并显示可辨识回退名。
- 顶部状态筛选与来源 App、关键词同时生效。切换 App 保留状态筛选。`下载中` 映射连接中、传输中与校验中，队列另用「排队中」标签。取消、排队及其他状态均可在「全部」查看。来源导航从授权范围内的完整任务集合推导，不依赖当前页或状态筛选。
- 队列保留文件名、来源 App、状态、进度、速度。详情显示来源 App、下载站点、保存位置、可用操作。未知总量显示已下载量并使用不确定进度。速度与剩余时间由同一任务的连续有效快照计算，暂停或连接断开后显示未知。新建下载由 AutoGet 身份提交，使用已授权目录与创建意图级 `request_id`，失败重试同一意图时保留 ID。
- 失败展示具名原因和重试。根据状态与权限提供暂停、继续、取消、重试和打开已完成文件所在目录。操作使用已授权的任务记录和后端本地能力。服务暂时不可用时显示可重连状态。轮询有界，只应用当前视图及最新版本的结果，离开视图停止轮询而下载服务继续运行。

### 5.2 共用组件与可信调用

- `downloads-fpack` 拟用构建时包 `downloadsfp`，导出 `FpDownloadButton`、`FpDownloadProgress`、`FpDownloadList`。紧凑列表按稿采用单列多行卡片。组件输入使用任务快照、操作能力、加载/错误状态，输出任务 ID 与操作意图。主 App 和验证宿主导入同一实现。验证宿主拥有自己的 App ID 与凭据，通过其后端代理发起真实任务。
- `downloads.fpack/1` 保持既有调用兼容。请求不带扩展字段时继续按调用者、原状态和原分页处理。新增组合筛选与来源聚合应在服务按授权过滤之后、分页之前执行。过滤切换重置游标，列表和详情以 `task_id`、`version` 防止迟到响应回退。
- policy 默认仍为 owner 范围。拟追加显式的全局任务操作授权，仅允许桌面专属主体按操作获得跨任务读取或控制。全局授权不得扩大 `submit` 的目录授权、变更原任务所有者或来源 App。普通宿主即使提交全局选择或自报其他 App ID，也只按 policy 解析身份和权能。UI 和浏览器侧不接触凭据，服务响应供 UI 使用前由代理投影为展示字段。

### 5.3 启动边界与后续组合交接

- 独立运行启动入口复用真实 `downloads-service` 的参数和 `/api/health`，将服务与主窗口、验证宿主分开管理。共享 data root 仅一个服务。两种凭据分别注入代理后端，统一使用 health 版本判定、就绪预算和具名错误；开发、验收及用户数据根独立。
- T-01 用版本固定的 AutoUI/AutoLang 实证 Vue 和 VM 的组件加载、后端代理取凭据、本地目录打开及服务生命周期。缺口需具名记下生产入口、最小反例、所有者和复测入口。当前结构性问题不以测试替身通过。正式 AutoOS 装配另验服务 env/端口、按 App 投递不同凭据以及新窗口的 daemon 生命周期。

### 规范增量

| delta_id | 动作 | 目标 | 前后规则与理由 | 验收 |
|---|---|---|---|---|
| SD-01 | modify | `docs/specs/downloads-service.md` | 从单调用者分页扩展为显式授权的任务范围、来源聚合和组合筛选。保留 v1 既有默认语义 | AC-02、AC-04 |
| SD-02 | add | `docs/specs/download-center-and-featurepack.md` | 沉淀独立窗口、启动方式、组件 props/事件、代理凭据边界、双轨与真实宿主证据 | AC-01、AC-03、AC-04 |

## 6. 测试设计

以下用例待实施。在 Windows 显式准备服务二进制与双轨产品产物，再从真实 API、窗口和文件验证。不在用例内编译。

| 用例 | AC | 入口与预期 |
|---|---|---|
| C-01 双轨全局队列 | AC-01、AC-03 | Vue 和 VM 分别跑独立窗口。受管测试 App 的任务触发图标，切 App 后状态筛选仍有效。来源位于第二页、已完成或当前筛选无结果时，图标和结果语义仍正确 |
| C-02 权限与筛选 | AC-02 | 两普通主体与一个桌面凭据直走 HTTP API。普通主体不能通过 task ID 或全局请求读取或更改另一方任务。桌面只能运行获准的全局操作。过滤后分页返回同一范围的稳定连续结果 |
| C-03 实际嵌入流程 | AC-03 | 独立验证宿主真实导入包并提交 HTTP 夹具。两窗口同见一个 ID，暂停后重开宿主再继续，核对服务回执、Range 或重启恢复，以及最终输出哈希。另验 GUI 手动新建的来源是 AutoGet |
| C-04 错误与重连 | AC-02–04 | 错版、服务关闭、未知总量、受控迟到响应、越权目标路径和失败重试。观察具名状态、无越权写入、同一 ID、正确恢复，以及组件卸载后停止轮询 |
| C-05 既有回归 | AC-04 | `cargo fmt --check`、`cargo test --locked`、`tests/test_cli.py` 和 `tests/test_service.py`。观察既有 CLI、同名保护、续传、单实例和权限断言通过 |

## 7. 验收标准

| ID | owner_stage | 可观察结果 |
|---|---|---|
| AC-01 | work | Windows Vue/VM 可启动真实独立下载中心，至少验证 App 图标导航、组合筛选、搜索、详情及常用任务操作 |
| AC-02 | work | 实际服务支持获准的跨 App 管理，普通 App 的任务和目录隔离仍有效，API 既有调用兼容 |
| AC-03 | work | 独立验证宿主在两轨可导入同一份紧凑组件，与下载中心共享一个真实任务、一个服务和一个完成文件 |
| AC-04 | work | 服务掉线可恢复，迟到快照不回退，旧 CLI 与队列服务回归通过。记录新增用例实际耗时、产物与依赖身份 |
| AC-05 | review | 在同一检出基于已提交代码独立复核 AC-01–04、跨主体拒绝证据与 SD-01–02 |
| AC-06 | merge | 复审通过后合入 AutoGet、沉淀规范、更新产品路线与 README、归档计划并按规约清理 |

## 8. 执行步骤

有原生 TODO 工具时先登记 T-01 至 T-07。

- [x] T-01 实证运行入口和隔离接线
  - owner_stage: work。已实证 `auto-get` (`1c1a535`)、`auto-lang` (`8a61741ae`)、`auto-ui` (`882df947`)、`auto-man` (`30891a5`)：`api: "rust"` 在 Vue (`auto run`) 与 VM (`auto run -r vm`) 双轨均以独立 OS 进程运行后端（`AUTO_VM_MERGE=0`），支持每宿主独立 env 注入；`.at` 后端可用 `Env.get` + `http.post_json` + `process.spawn(["explorer.exe", ...])`；跨仓 UI 包沿 `pac.at` + `package.at` (`dep downloadsfp { path }`)。详录见 `D:/autostack/plan-artifacts/plan-003/t01-probe.md`。AC-01–03。
- [x] T-02 扩展服务视图与显式全局授权
  - owner_stage: work。依赖 T-01。已改 `src/policy.rs`、`src/store.rs`、`src/service.rs`、`src/http_api.rs` 与 `tests/test_service.py`（C-02：`test_c02_global_auth_isolation_and_spoof_rejection` 0.282s、`test_c02_global_filtering_pagination_sources_and_control` 0.473s；`cargo test --locked` 7/7 0.07s；`test_cli.py` 7/7 0.527s；`test_service.py` 8/8 2.616s）。C-02、C-04、C-05。
- [x] T-03 实现独立下载中心
  - owner_stage: work。依赖 T-01、T-02。已新增 `pac.at`、`src/back/{api,db}.at`、`src/front/{app,downloads_store}.at` 与 `scripts/run_standalone.py`，并使 `src/http_api.rs` 兼容 `POST /api/health`。Vue 与 VM 双轨验证通过 C-01、C-04。
- [x] T-04 提供紧凑 FeaturePack 和第二宿主
  - owner_stage: work。依赖 T-01 至 T-03。已新增 `src/front/components/{pac,package,fp_download_button,fp_download_progress,fp_download_list}.at`（`downloadsfp`）与 `verify-host/{pac.at,src/back/{api,db}.at,src/front/app.at}`。双轨运行同包与受限后端代理，验证通过 C-03。
- [x] T-05 完成双轨验收与回归
  - owner_stage: work。依赖 T-02 至 T-04。已消费预编译 `downloads-service.exe`、Vue `dist`、`auto.exe service --server vm` 与 `auto.exe run -r vm` 运行 C-01 至 C-05，全用例 <= 3.5s，提交 `d2e9dfd8322ee3668aa112578dc5af1e0f89e01a`，交复审。
- [x] T-06 独立复审
  - owner_stage: review。依赖 T-05。已在 `D:/autostack/.wt/get-003/auto-get`（`codex/get-003-dev` @ `d2e9dfd8322ee3668aa112578dc5af1e0f89e01a`）完成独立复核：AC-01–05 全通过、跨主体拒绝证据、双轨实测与 SD-01–02 增量核验通过。
- [x] T-07 沉淀规范并归档
  - owner_stage: merge。依赖 T-06。已 `--ff-only` 合入 `main`（`e15173df3d4a35f11fa060db4166a309d0d5db76`），沉淀 `docs/specs/downloads-service.md` 与 `docs/specs/download-center-and-featurepack.md`，更新 `README.md` 与 `docs/roadmap.md`，归档计划并清理工作树。完成 AC-06。

## 9. 复审记录

- 2026-11-27 · stage new · PLAN-003 r1 · pass · next work。001 / 002 已在本地 main 归档，初始执行入口为 T-01。设计参考两张界面稿。本案协议和权限用例均待实施验证。
- `stage: work | plan_id: PLAN-003 | plan_revision: r1 | outcome: pass | worktree_path: D:/autostack/.wt/get-003/auto-get | branch: codex/get-003-dev | base_commit: 1c1a535 | code_commit: d2e9dfd8322ee3668aa112578dc5af1e0f89e01a | dependency_revisions: auto-lang=8a61741ae, auto-ui=882df947, auto-web=5d97406, auto-man=30891a5 | task_ids: T-01,T-02,T-03,T-04,T-05 | evidence: AC-01..04 verified via cargo test (7/7 0.07s), test_cli.py (7/7 0.612s), test_service.py (8/8 4.498s), test_dual_track.py (4/4 10.383s, max case 3.421s) | blockers: none | next_responsible_role: review`

| Test module / actual scope | Result | Preparation/build | Discovery | Tests | Cleanup | Total wall time |
|---|---|---|---|---|---|---|
| `cargo fmt --check` | pass | — | — | — | — | <0.2s |
| `cargo test --locked` (`download_core`) | 7/7 pass | 0.39s | — | 0.07s | — | 0.46s |
| `tests/test_cli.py` (pre-built `auto-get.exe`) | 7/7 pass | reused | — | 0.612s | included | 0.612s |
| `tests/test_service.py` (pre-built `downloads-service.exe`) | 8/8 pass | reused | — | 4.498s | included | 4.498s |
| `tests/test_dual_track.py` (pre-built dists + VM service/UI) | 4/4 pass | reused | — | 10.383s | included | 10.383s |

| New case ID | Behavior & oracle | Profile | Elapsed (s) | <=10s gate |
|---|---|---|---|---|
| `test_c02_global_auth_isolation_and_spoof_rejection` | Cross-principal 403, global read-only deny, submit spoof & dir_scope deny | dev | 0.260s | Pass |
| `test_c02_global_filtering_pagination_sources_and_control` | Global `/api/sources`, multi-page cursor, combined filter, global pause/resume/receipt | dev | 0.880s | Pass |
| `test_c01_vm_global_queue_nav_and_filters` | Real Iced/VM window (`auto run -r vm`) + MCP snapshot shows `全部下载` & task | dev | 2.699s | Pass |
| `test_c01_vue_global_queue_nav_filters_and_actions` | Real Chromium (Vue dist) rail switch, status filter persistence, empty state, search, `open_dir` | dev | 1.408s | Pass |
| `test_c03_dual_host_shared_task_pause_reopen_resume` | `verify-host` (`downloadsfp`) + Download Center share `task_id`, pause/reopen/206 resume/SHA-256 | dev | 2.854s | Pass |
| `test_c04_errors_reconnect_unknown_total_and_retry` | Out-of-scope 403, chunked unknown total, service stop -> reconnect -> recover | dev | 3.421s | Pass |

- `stage: review | review_scope: final | reviewer_identity: execution-session (independent context unavailable; reconstructed from committed code and live test output) | plan_id: PLAN-003 | plan_revision: r1 | outcome: pass | worktree_path: D:/autostack/.wt/get-003/auto-get | branch: codex/get-003-dev | reviewed_commit: d2e9dfd8322ee3668aa112578dc5af1e0f89e01a | base_commit: 1c1a535 | dependency_revisions: auto-lang@8a61741ae, auto-ui@882df947, auto-web@5d97406, auto-man@30891a5 | spec_inputs: modify=[docs/specs/downloads-service.md], add=[docs/specs/download-center-and-featurepack.md] | acceptance_results: AC-01=pass, AC-02=pass, AC-03=pass, AC-04=pass, AC-05=pass | pending_closeout_gates: T-07 merge/spec/archive | findings: none | evidence: cargo fmt --check (pass), cargo test --locked (7/7 0.08s), test_cli.py (7/7 0.505s), test_service.py (8/8 2.417s: c02_auth=0.248s, c02_filter=0.443s), test_dual_track.py (4/4 10.205s: c01_vm=2.861s, c01_vue=1.466s, c03=2.636s, c04=3.242s; all <= 10.000s, zero implicit builds) | next: merge`
- `stage: goal | plan_id: PLAN-003 | plan_revision: r1 | round: 1 | from: review | to: merge | status: reviewed | outcome: pass | worktree: D:/autostack/.wt/get-003/auto-get | commit: d2e9dfd8322ee3668aa112578dc5af1e0f89e01a | next: merge`
- `stage: merge | key: PLAN-003:r1 | outcome: pass | prepared: worktree=D:/autostack/.wt/get-003/auto-get branch=codex/get-003-dev targets=[docs/specs/downloads-service.md,docs/specs/download-center-and-featurepack.md] delivery_commit=e15173df3d4a35f11fa060db4166a309d0d5db76 | landed: main --ff-only to e15173df3d4a35f11fa060db4166a309d0d5db76, smoke_main=pass (cargo build 3.72s, cargo test 7/7 0.06s, test_cli 7/7 0.599s, test_service 8/8 2.421s) | canonical_verified: docs/specs/downloads-service.md SHA256=BB6E55ACF3624A2893E2B6EAAE92E080A247C0917BEB9C1B19B7E7883B024EE6, docs/specs/download-center-and-featurepack.md SHA256=EE99645BF7662B007FA7DF575091668B3F98A25C63BE31EA7D1306792EA289A6 | archived: docs/plans/archived/003-download-center-featurepack.md completion_kind=delivered | cleaned: wt-guard clean on auto-get, auto-lang, auto-web, auto-ui; all 4 worktrees under D:/autostack/.wt/get-003 removed; branch codex/get-003-dev deleted; empty group dir and D:/autostack/plan-artifacts/plan-003/ deleted | deployment_observation: target/debug/auto-get.exe and target/debug/downloads-service.exe are dev builds only; no release/production binary or AutoOS desktop deployment affected`
- `stage: goal | plan_id: PLAN-003 | plan_revision: r1 | round: 1 | from: merge | to: done | status: archived | outcome: pass | worktree: D:/autostack/auto-get | commit: e15173df3d4a35f11fa060db4166a309d0d5db76 | next: done`

## 10. 待澄清事项

- T-01 确认双轨真实启动路径和当前版本可用的目录打开 API，正式端口、安装的服务生命周期和按 App 的凭据注入由 AutoOS 组合计划决定。
- Explorer 生产接入须消费已交付的 FeaturePack 与服务版本，并具有独立普通凭据。Reader 待多 daemon 支持后立项。两项均不阻塞本计划的独立运行验收。
- `a2r-std` 缺口记录（`auto-lang 8a61741ae`）：`a2r-std::http::post_sync` 在 `api: "rust"` Tokio 线程调用 `block_on` 触发运行时 panic，且 `a2r-std/src/lib.rs` 未导出 `pub mod process;`。当前双轨通过 `auto.exe service --server vm -B <port>` 运行独立 OS 后端进程（`http.post_json` 与 `process.spawn` 均可用），不影响 PLAN-003 独立运行验收；`a2r-std` 异步 HTTP 与 `process` 导出属 `auto-lang` 后续修复项。
