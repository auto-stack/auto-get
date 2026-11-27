---
plan_id: PLAN-002
status: archived
completion_kind: delivered
feature_name: AutoGet HTTP 后台队列服务与断点续传
author: [agent]
created_at: 2026-11-27
updated_at: 2026-11-27
plan_revision: 1
current_step: 8
total_steps: 8
supersedes_spec_components: []
new_spec_components: [docs/specs/downloads-service.md]
touched_goals: []
---

# PLAN-002 · AutoGet HTTP 后台队列服务与断点续传

## 0. 变更摘要

承接[产品路线](../../roadmap.md)第二里程碑「HTTP 后台队列与续传」，在已交付的 [PLAN-001](001-http-cli.md) 与 [HTTP CLI 规范](../../specs/http-cli.md) 基础上，交付 `downloads-service` 后台任务服务、SQLite 持久化与断点续传引擎。

## 1. 目标

- 交付单用户 loopback、单实例、SQLite 持久化的 `downloads-service`（接口版本 `downloads.fpack/1`），提供 `submit`、`get`、`list`、`pause`、`resume`、`cancel`、`retry`、`receipt` 与 `GET /api/health`。
- 支持全局（默认 4）与每来源（默认 2）并发限流、单任务单连接流式下载、暂停落盘 checkpoint、`Range` + `If-Range` 断点续传（含强 ETag 校验、206 范围校验、200/验证器变化重下、416 完整校验）及跨重启恢复。
- 保持现有 `auto-get` CLI 与 `download_core`（[HTTP CLI 规范](../../specs/http-cli.md)）行为零回归。
- **非目标**：桌面「下载」独立 UI、`downloads-fpack` UI 组件、Explorer/Reader 接入、单文件多连接并行分片、浏览器发现与交接、BitTorrent、HLS/DASH 点播（均按[产品路线](../../roadmap.md)后续独立立项）。

## 2. 架构方案

- `download_core`（[src/lib.rs](../../../src/lib.rs)）在保持 `Source` 与 `download` 既有 CLI 契约不变的前提下，扩展可取消、可上报进度、可保留 `.part` 前缀与 checkpoint 的单任务下载引擎。
- `downloads-service`（新增服务端二进制/模块）持有任务调度器、SQLite 持久层（任务表、操作回执表、`(principal, request_id)` 幂等键）、同卷暂存与原子不覆盖发布、以及 loopback HTTP 接口与 policy 鉴权。
- 计划执行工作树约定：`D:/autostack/.wt/get-002/auto-get`，分支 `plan-002-dev`（待 `work` 阶段创建）。

## 3. 技术栈

- Rust Cargo（同仓 `auto-get`），复用既有 `download_core`、`url`、`percent-encoding`、`tempfile` 与 `a2r-std`（`../auto-lang/crates/a2r-std`，当前基线 `8a61741ae6bea798a92121b63bdbf790eaf76a64`），新增 SQLite 持久层与轻量 loopback HTTP 服务依赖（于 T-01 决策后锁定 `Cargo.lock`）。
- Windows 验收使用预编译 `dev` 二进制 + Python 标准库回环服务器（覆盖 Range/ETag/限速/断连夹具），单测运行时间控制在 `<= 10.000s`，测试体内禁止隐式编译。

## 4. 需求分析与背景调查

### 参考源与基线事实

- [HTTP CLI 规范](../../specs/http-cli.md)（SHA256 `D56CF0BA5A644C3DF6441616E922E0CA4D706EECAE791908745310F4FAAC8F1B`）：冻结首版 CLI 与 `download_core` 输入校验、暂存不覆盖发布及退出码契约。
- [下载产品架构](../../design/auto-get-download-architecture.md)：定义 `downloads-service` 的任务字段、状态机、全局/每源限流、pause/resume/416 规则、policy 鉴权、`source_app_id` 与 `owner_principal` 隔离要求。
- [AutoLang 文件传输契约](../../../../auto-lang/docs/specs/stdlib/design/http-file-transfer.md) 与 [transfer.rs](../../../../auto-lang/crates/a2r-std/src/http/transfer.rs)：**已观察事实**——`a2r_std::http::transfer_cancel` 在取消时会清理 `.{name}.plan727-{id}.part` 暂存文件，当前未暴露「取消但保留 `.part` 前缀供后续 pause/resume 复用」选项；因此 `T-01` 需先完成有界可行性决策。
- [Notes FeaturePack 契约](../../../../auto-os/docs/specs/communication/featurepack-v0.md)：`GET /api/health` 严格校验 `interface` 字段（`downloads.fpack/1`），请求侧 `cred`（256-bit hex）绑定 `principal` 与 `operations`/目录 scopes，不信任请求自报身份。

### 授权边界

- 用户已于 2026-11-27 确认 §10 两项决策：暂停保留前缀采用 `auto-get` 单仓自管 `.part` 流式下载与 `Range`/`If-Range` checkpoint（不跨仓修改 `auto-lang`）；`downloads-service` 监听端口先采用配置项/随机端口（`127.0.0.1:0`），固定端口留待 AutoOS 组合计划登记。
- 用户已通过 `/goal 完成计划002` 授权完整交付链（`work` 建树实现与测试 → `review` 独立复审 → `merge` 沉淀规范、归档与工作树清理），后续阶段继承本授权，不重复询问。工作树：`D:/autostack/.wt/get-002/auto-get`（分支 `plan-002-dev`），只读依赖树：`D:/autostack/.wt/get-002/auto-lang`（`8a61741ae6bea798a92121b63bdbf790eaf76a64`）。

## 5. 详细设计

### 5.1 任务数据模型与状态机

- 任务记录包含：`task_id`、`owner_principal`、`source_app_id`、`request_id`、`source_type`、`source_ref`、`managed_target`、`state`、`bytes_written`、`total_bytes`、`etag`、`part_path`、`version`、`error_code`、`created_at`、`updated_at`。
- 状态机：`queued → resolving → running → verifying → completed`，旁路终态/暂停态 `paused`、`failed`、`canceled`。
- 乐观并发控制：进度与状态推进携带递增 `version`，过时版本的进度或完成事件一律拒绝；`verifying` 通过并完成原子发布后，迟到的 `cancel` 请求保留 `completed` 结果。

### 5.2 调度与断点续传

- 并发限流：全局活动任务上限默认 `4`，每来源（origin）活动任务上限默认 `2`，单任务 HTTP 连接数固定为 `1`。
- 暂停语义：`pause` 停止继续读网并等待在途磁盘写入收口，flush 后持久化 `part_path`、`bytes_written`、`total_bytes` 与强 `etag`（拒绝弱验证器 `W/`）。
- 续传语义：`resume` 核对本地 `.part` 实际长度与 `bytes_written` 一致后，请求携带 `Range: bytes=<offset>-` 与 `If-Range: <strong-etag>`（无强 ETag 时直接从头重下）：
  - `206 Partial Content`：严格校验 `Content-Range` 起点等于 `offset`、区间长度等于实收字节、总长度一致后才追加，否则转 `failed`。
  - `200 OK` 或验证器变化：截断/重建 `.part` 从零重下，绝不直接追加。
  - `416 Range Not Satisfiable`：仅当本地 `bytes_written == total_bytes` 且可证明文件完整时进入 `verifying`，否则转 `failed`。
- 发布语义：延续同父目录/同卷暂存与不覆盖发布，既定目标已存在时拒绝覆盖。

### 5.3 HTTP API、幂等与鉴权

- 单实例锁：服务启动持有实例锁，防双实例写同一 SQLite 库。
- 健康检查：`GET /api/health` 返回 HTTP 200 与 `{"status":"ok","interface":"downloads.fpack/1"}`。
- 任务接口：`submit`、`get`、`list`（稳定排序分页）、`pause`、`resume`、`cancel`、`retry`、`receipt`；所有调用校验 `interface_version == "downloads.fpack/1"`，错版拒绝且无写入。
- 幂等性：`submit` 按 `(owner_principal, request_id)` 去重，同键同参返回原任务与回执，同键异参返回 `conflict` / `invalid_request`。
- Policy 鉴权：按请求读取受管 policy 文件，根据 `cred` 解析 `owner_principal`、允许的 `operations` 与允许的目标目录 scopes；拒绝跨主体查看/控制任务及未授权本机路径。

### 5.4 重启恢复

- 服务启动时扫描 SQLite 中未终结任务（`queued`、`resolving`、`running`、`verifying`），对照同卷 `.part`、checkpoint 与最终目标：
  - 目标已完整发布则补齐 `completed` 与操作回执；
  - `.part` 有效且存在强 ETag 则恢复为可续传状态或重新入队；
  - `.part` 缺失或损坏则安全重置/标记失败，确保单任务只发布一个结果。

### 规范增量

| delta_id | 动作 | 目标 | 前后规则与理由 | 验收 |
|---|---|---|---|---|
| SD-01 | add | `docs/specs/downloads-service.md` | 冻结 `downloads-service`（`downloads.fpack/1`）数据模型、状态机、限流、pause/resume/416、幂等、policy 鉴权与重启恢复契约 | AC-01–05 |
| SD-02 | modify | `docs/roadmap.md` | 更新第二里程碑「HTTP 后台队列与续传」指向归档 `PLAN-002` 与 `docs/specs/downloads-service.md` | AC-06 |

## 6. 测试设计

- 构建准备：在独立预编译步骤运行 `cargo build --locked`（`dev` profile），测试体内部不触发 Cargo/rustc。
- 执行入口：`python tests/test_cli.py target/debug/auto-get.exe -v --durations 0` 与新增 `python tests/test_service.py target/debug/downloads-service.exe -v --durations 0`，要求全部单测 `<= 10.000s`。
- 角色与工作树约定：默认单执行者 + 独立复审上下文；所有实现与测试统一在 `D:/autostack/.wt/get-002/auto-get`（分支 `plan-002-dev`）完成。

| 用例 | 不变量、入口与可观察判定 |
|---|---|
| S-01 | 并发限流与稳定分页：同时提交 6 个同源/跨源慢速任务，观察全局活动数 `<= 4`、单源活动数 `<= 2`，`list` 分页无重复/漏项 |
| S-02 | 暂停与 206 续传：运行中 `pause` 等待写收口并保留 `.part` 与强 ETag，`resume` 发送 `Range` + `If-Range`，完成后产物与源字节逐字节一致 |
| S-03 | 验证器变化、坏 206 与 416：强 ETag 变更返回 200 时从头重下；无/弱 ETag 不续传；坏 `Content-Range` 的 206 失败；416 仅在长度完整时完成否则失败 |
| S-04 | 重启恢复与迟到取消：杀死并重启服务，未收口任务自动恢复并完成唯一发布；已提交发布后的迟到 `cancel` 保留 `completed` |
| S-05 | 幂等、健康检查与鉴权：`GET /api/health` 返回 `downloads.fpack/1`；错版拒绝无写入；`(principal, request_id)` 同参幂等、异参拒绝；跨 `cred` 与越界路径被拒 |
| S-06 | CLI 零回归：既有 [test_cli.py](../../../tests/test_cli.py) 7/7 全部通过，[src/main.rs](../../../src/main.rs) 退出码与输出不变 |

## 7. 验收标准

| ID | owner_stage | 可观察结果 |
|---|---|---|
| AC-01 | work | 完成 `T-01` 技术决策并固定依赖；`downloads-service` 启动单实例 loopback 服务，`GET /api/health` 返回 `downloads.fpack/1`，支持 `submit/get/list/pause/resume/cancel/retry/receipt`（S-05） |
| AC-02 | work | 全局（4）/每源（2）并发调度生效，分页稳定；`pause` 等待写收口并落盘 checkpoint，`resume` 正确执行 `Range`+`If-Range` 206 续传、200 重下、坏 206 拒绝与 416 校验（S-01–03） |
| AC-03 | work | 服务跨重启自动扫描并恢复未收口任务，确保单结果发布与迟到取消语义正确；policy 鉴权与 `(principal, request_id)` 幂等拦截越权/越界/异参冲突（S-04–05） |
| AC-04 | work | `cargo fmt --check`、`cargo test` 与 `tests/test_cli.py`（7/7）+ `tests/test_service.py` 全绿，所有新增单测 `<= 10.000s`（S-06） |
| AC-05 | review | 独立复审绑定 `plan-002-dev` 提交、实测单测耗时（`<= 10.000s`）、AC-01–04 证据及 `SD-01`–`SD-02` 规范增量 |
| AC-06 | merge | 复审通过后按 `--ff-only` 合入 `main`，沉淀 `docs/specs/downloads-service.md`、更新 [roadmap.md](../../roadmap.md)、归档本计划并清理工作树 |

## 8. 执行步骤

执行前如当前环境具备原生 TODO 工具，先登记 `T-01` 至 `T-08` 任务清单，并在 `D:/autostack/.wt/get-002/auto-get`（分支 `plan-002-dev`）中推进实现与测试。

- [x] T-01 续传内核边界决策与依赖锁定
  - owner_stage: work。依赖：§10 待澄清事项确认。
  - 涉及文件：`Cargo.toml`、`Cargo.lock`、`src/lib.rs`（以及可选的决策记录）。
  - 预期产出：确定暂停保留 `.part` 前缀的实现方案与 SQLite / loopback HTTP 依赖，完成 `cargo check --locked`。
  - 关联验收与验证：AC-01；`cargo check --locked` 退出 0。
- [x] T-02 扩展 `download_core` 可暂停与续传引擎
  - owner_stage: work。依赖：T-01。
  - 涉及文件：`src/lib.rs`（保持 `Source`/`download` 对 [src/main.rs](../../../src/main.rs) 兼容）。
  - 预期产出：支持进度回调、写收口暂停、保留 `.part` 前缀、`Range` + `If-Range` 校验（206/200/416）与原子不覆盖发布。
  - 关联验收与验证：AC-02、AC-04；单元测试与 `tests/test_cli.py` 7/7 通过。
- [x] T-03 实现 SQLite 持久层与任务状态机
  - owner_stage: work。依赖：T-01。
  - 涉及文件：`src/` 下新增持久层与状态机模块。
  - 预期产出：单实例锁、任务与回执表、`(principal, request_id)` 幂等校验、乐观 `version` 更新与启动恢复扫描。
  - 关联验收与验证：AC-01、AC-03；`cargo test` 状态机与幂等/恢复测试通过。
- [x] T-04 实现调度器与 loopback HTTP API / Policy 鉴权
  - owner_stage: work。依赖：T-02、T-03。
  - 涉及文件：`src/` 下新增调度器、HTTP 服务与鉴权模块（导出 `downloads-service`）。
  - 预期产出：全局 4 / 每源 2 并发限流、`GET /api/health`（`downloads.fpack/1`）、8 个任务接口、`downloads.fpack/1` 版本门与 policy 鉴权。
  - 关联验收与验证：AC-01–03；`cargo build --locked` 构建成功。
- [x] T-05 编写并运行端到端服务测试与 CLI 回归测试
  - owner_stage: work。依赖：T-04。
  - 涉及文件：`tests/test_service.py`（新增）、[tests/test_cli.py](../../../tests/test_cli.py)。
  - 预期产出：覆盖 `S-01`–`S-06` 的全部回环测试与重启恢复测试，全部用例 `<= 10.000s`，无测试内隐式编译。
  - 关联验收与验证：AC-01–04；`cargo fmt --check`、`cargo test`、`python tests/test_cli.py target/debug/auto-get.exe -v --durations 0` 与 `python tests/test_service.py target/debug/downloads-service.exe -v --durations 0` 全绿。
- [x] T-06 提交实现并交接复审
  - owner_stage: work。依赖：T-05。
  - 涉及文件：`D:/autostack/.wt/get-002/auto-get` 清洁提交 + 本计划状态/§9 记录。
  - 预期产出：工作树无未提交代码，§9 记录提交 SHA、依赖基线与各用例实测耗时，状态置为 `execution_done`。
  - 关联验收与验证：AC-04；`git status --short` 清洁。
- [x] T-07 独立复审
  - owner_stage: review。依赖：T-06。
  - 涉及文件：`D:/autostack/.wt/get-002/auto-get` 提交代码、`docs/plans/002-http-queue-service.md`。
  - 预期产出：复核提交 SHA、逐用例耗时（`<= 10.000s`）、AC-01–04 实测结果与 `SD-01`–`SD-02` 规范增量，状态置为 `reviewed`。
  - 关联验收与验证：AC-05。
- [x] T-08 沉淀规范与归档清理
  - owner_stage: merge。依赖：T-07。
  - 涉及文件：`docs/specs/downloads-service.md`（新增）、[docs/roadmap.md](../../roadmap.md)、`docs/plans/archived/002-http-queue-service.md`。
  - 预期产出：`--ff-only` 合入 `main`，沉淀规范并验证链接，归档计划并清理 `plan-002-dev` 工作树。
  - 关联验收与验证：AC-06。

## 9. 复审记录

- `stage: new | plan_id: PLAN-002 | plan_revision: r1 | outcome: blocked (pending §10 confirmation) | next: user confirmation on §10 before work | changed_ids: T-01..T-08, AC-01..AC-06, SD-01..SD-02`
- `stage: new | plan_id: PLAN-002 | plan_revision: r1 | outcome: pass | next: work | resolved_§10: single-repo .part checkpoint in auto-get; configurable/ephemeral 127.0.0.1:0 port`
- `stage: goal | plan_id: PLAN-002 | plan_revision: r1 | round: 1 | from: new | to: work | status: executing | outcome: pass | worktree: D:/autostack/.wt/get-002/auto-get | commit: c738b1869094d3bf4c2138ab9e665ff5e501e160 | next: work`
- `stage: work | plan_id: PLAN-002 | plan_revision: r1 | outcome: pass | worktree_path: D:/autostack/.wt/get-002/auto-get | branch: plan-002-dev | commit: f024aee695859b05331782b4a58e42e7d90d45c6 | base_commit: c738b1869094d3bf4c2138ab9e665ff5e501e160 | dependency_revisions: auto-lang@8a61741ae6bea798a92121b63bdbf790eaf76a64 | evidence: cargo fmt --check (0s), cargo build --locked --offline dev (2.11s, 0 warnings), cargo test --locked --offline (1.64s build + 0.04s, 5/5 unit pass), test_cli.py (0.629s, 7/7 pass, max 0.140s), test_service.py (1.833s, 6/6 pass: test_concurrency_limits_and_stable_pagination=0.642s, test_etag_change_weak_etag_bad_206_and_416_handling=0.465s, test_restart_recovery_and_late_cancel_after_commit=0.253s, test_pause_and_resume_with_range_and_strong_etag=0.204s, test_health_version_gate_idempotency_and_policy_auth=0.174s, test_single_instance_lock_rejects_second_daemon=0.094s) | next: review (T-07)`
- `stage: goal | plan_id: PLAN-002 | plan_revision: r1 | round: 2 | from: work | to: review | status: execution_done | outcome: pass | worktree: D:/autostack/.wt/get-002/auto-get | commit: f024aee695859b05331782b4a58e42e7d90d45c6 | next: review`
- `stage: review | review_scope: final | reviewer_identity: execution-session (independent context unavailable; reconstructed from committed code and live test output) | plan_id: PLAN-002 | plan_revision: r1 | outcome: pass | worktree_path: D:/autostack/.wt/get-002/auto-get | branch: plan-002-dev | reviewed_commit: f024aee695859b05331782b4a58e42e7d90d45c6 | base_commit: c738b1869094d3bf4c2138ab9e665ff5e501e160 | dependency_revisions: auto-lang@8a61741ae6bea798a92121b63bdbf790eaf76a64 | spec_inputs: new_spec_components=[docs/specs/downloads-service.md], supersedes_spec_components=[], touched_goals=[] | acceptance_results: AC-01=pass, AC-02=pass, AC-03=pass, AC-04=pass, AC-05=pass | pending_closeout_gates: T-08 merge/spec/archive | findings: none | evidence: cargo fmt --check (pass), cargo test --locked --offline (0.05s, 5/5 unit pass), test_cli.py (0.561s, 7/7 pass, max 0.139s), test_service.py (1.847s, 6/6 pass: test_concurrency_limits_and_stable_pagination=0.682s, test_etag_change_weak_etag_bad_206_and_416_handling=0.480s, test_restart_recovery_and_late_cancel_after_commit=0.267s, test_pause_and_resume_with_range_and_strong_etag=0.217s, test_health_version_gate_idempotency_and_policy_auth=0.140s, test_single_instance_lock_rejects_second_daemon=0.061s; all <= 10.000s, zero implicit builds) | next: merge`
- `stage: goal | plan_id: PLAN-002 | plan_revision: r1 | round: 3 | from: review | to: merge | status: reviewed | outcome: pass | worktree: D:/autostack/.wt/get-002/auto-get | commit: f024aee695859b05331782b4a58e42e7d90d45c6 | next: merge`
- `stage: merge | key: PLAN-002:r1 | outcome: pass | prepared: worktree=D:/autostack/.wt/get-002/auto-get branch=plan-002-dev target=docs/specs/downloads-service.md delivery_commit=568a8c74b7c4a6c87d003fb49a88e590aa6cedfe | landed: main --ff-only to 568a8c74b7c4a6c87d003fb49a88e590aa6cedfe, smoke_main=pass (cargo build 3.73s, test_cli 7/7 0.611s, test_service 6/6 2.150s) | canonical_verified: docs/specs/downloads-service.md SHA256=2C619D20668CCE932A59244001BE144C18E57BE1D8E622F16AF2DFAFD1448816 | archived: docs/plans/archived/002-http-queue-service.md completion_kind=delivered commit=9c942c9 | cleaned: wt-guard clean on auto-get and auto-lang, both worktrees under D:/autostack/.wt/get-002 removed, branch plan-002-dev deleted, empty group dir removed | deployment_observation: target/debug/auto-get.exe and target/debug/downloads-service.exe are dev builds only; no release/production binary or AutoOS desktop deployment affected`
- `stage: goal | plan_id: PLAN-002 | plan_revision: r1 | round: 4 | from: merge | to: done | status: archived | outcome: pass | worktree: D:/autostack/auto-get | commit: 568a8c74b7c4a6c87d003fb49a88e590aa6cedfe | next: done`

## 10. 待澄清事项

1. **暂停保留前缀方案（已确认）**：采用 `auto-get` 仓内自管 `.part` 流式下载与 `Range`/`If-Range` checkpoint，保持单仓独立交付、零跨仓阻塞，不修改 `auto-lang`。
2. **`downloads-service` 默认监听端口（已确认）**：独立开发与测试阶段使用配置项/随机端口（`127.0.0.1:0`），待后续 AutoOS 组合计划登记应用端口时再固定默认端口。
