---
plan_id: PLAN-006
status: archived
completion_kind: delivered
feature_name: AutoGet HTTP 单文件并行分片与整文件校验
author: [Codex]
created_at: 2026-11-30
updated_at: 2026-11-30
plan_revision: 1
current_step: 8
total_steps: 8
depends_on: [PLAN-002, PLAN-003, PLAN-004]
supersedes_spec_components: [docs/specs/downloads-service.md, docs/specs/download-center-and-featurepack.md]
new_spec_components: []
touched_goals: []
---

# PLAN-006 · AutoGet HTTP 单文件并行分片与整文件校验

## 0. 变更摘要

在 AutoGet 后台服务增加自动分片传输。一次提交从排队到发布始终使用同一个任务 ID，分片并行下载，各自保存进度。服务按条件回退单连接，合并后核验区间和整文件长度，并支持可选的预期 CRC32 和 SHA-256。

## 1. 目标

- 对满足条件的 HTTP(S) 文件自动规划多个字节区间，并行传输。下载中心和 FeaturePack 继续显示一条任务及其整文件进度。
- 暂停、网络中断或服务重启后，复用同一远端版本的已完成分片，从每个未完成分片的已持久位置继续。验证器变化或范围协议不适用时，从头以单连接下载。
- 全部区间覆盖、长度验证和已提供的预期校验值均通过后，才将暂存文件原子发布到目标路径。保持目标文件冲突时不覆盖。
- 本次改动范围为 AutoGet 后台 HTTP(S) 服务及下载中心的可选校验值输入。独立 HTTP CLI 沿用现有契约。AutoScape 下载交接、Reader、多协议和系统服务身份核验仍按各自路线立项。

## 2. 架构方案

`DownloadService` 管理一个外部任务及其内部工作协程。调度器仍按任务与来源计额。每个任务的协调器选择现有单连接传输或新增分片传输，汇总子分片的进度和结局。`TaskStore` 持久化有效区间、远端身份和各片已持久字节。校验与发布走收敛后的共用路径。下载中心通过现有受管代理提交，已接入的 Explorer 和 FeaturePack 沿用原有任务操作。

实施与复审顺序使用独立 clone `D:/autostack/auto-get` 的 `main`，遵循 AutoOS AGENTS §2.1 的单写入者规则。AutoLang 等框架依赖只读，跨仓引用使用真实检出。

## 3. 技术栈

复用 Rust、`reqwest`、Tokio、`rusqlite`、同卷暂存和现有 `sha2`。CRC32 采用 IEEE 变体，优先验证锁文件中已有的 `crc32fast` 能否直接复用。用 Python 标准库回环 HTTP 服务控制范围请求、ETag、断流及并发交错。测试消费显式准备的 dev 构建件。

## 4. 需求分析与背景调查

- AutoGet 主干基线 `6b804430d828f708cf2efb2ca26c3eeec3a9c105`。[服务规范 v0.3](../../specs/downloads-service.md) 的默认活动任务上限为全局 4、每 HTTP origin 2，单任务一条连接。[下载产品架构](../../design/auto-get-download-architecture.md) 已约定用强 ETag、合法 206 和受限并发做分片。
- [engine.rs](../../../src/engine.rs) 的 `run_resumable_download` 使用一个 `ResumeInput`、一个 `.part` 与 `TransferControl`，已有严格范围解析和硬链接不覆盖发布。传输限制为 1 GiB、单次 10 分钟、空闲 60 秒。
- [service.rs](../../../src/service.rs) 的 `schedule_pending` 与 `run_task` 管任务槽和版本化进度。`submit` 的幂等指纹来自 URL 和受管目标。`retry` 当前清理单连接暂存并重下。分片的可恢复网络故障需要按故障类别保留其已持久区间。
- [store.rs](../../../src/store.rs) 的 `TaskStore::recover_on_startup` 面向单个暂存路径。现行恢复在部分路径上按目标文件长度补记完成。新分片任务和带预期校验值的任务必须凭发布证据补记，避免把同长度的外来文件当作自己的成品。
- [http_api.rs](../../../src/http_api.rs)、[下载中心代理](../../../src/back/api.at) 和[下载中心表单](../../../src/front/app.at) 已有提交入口。Windows 桌面组合和权限回归以已归档的 [OS-082](../../../auto-os/docs/plans/archive/082-auto-get-explorer-desktop-integration.md) 为参照。
- 用户于 2026-11-30 确认单任务自动分片、并行下载、分片级续传和可选整文件 CRC 校验，并要求建立 PLAN-006。本轮授权建立执行计划与登记编号。

## 5. 详细设计

### 5.1 分片条件与调度

- 以小范围 GET 探测实际 206、准确的总长度、强 ETag 和 identity 表示。默认大文件门槛暂定 16 MiB，单任务最多 4 个分片。已有可续传的单连接任务继续使用其原路径。全局与每来源活动任务上限保持，默认最多 16/8 条并行数据请求，探测与重试也计入单任务预算。所有请求和协程随任务收口。分片阈值、区间计算及资源限制由 T-01 以可复跑的夹具确认。
- 区间保持连续、无重叠并覆盖总长。每次分片或分片续传发送精确有界的 `Range`、`If-Range` 和 `Accept-Encoding: identity`。校验最终资源、强 ETag、`Content-Range` 的起止与总长，以及实际接收的字节边界。无可靠长度或强 ETag、小文件、200 忽略 Range、版本变化、错误 206 或不适用的 416，均沿原任务 ID 转单连接。先停止并回收当前分片，作废其暂存与 checkpoint，再开启单连接的新传输代次。遇到无效代次只回退一次，后续沿单连接既有错误语义收口。

### 5.2 分片持久化与恢复

- 首选同卷独立暂存分片，再流式组装到发布暂存文件。分片元数据包含任务 ID、传输代次、序号、区间、已持久长度和暂存身份。总进度汇总同一代次的有效字节，回退时如实重置。保留既有大小、时间及任务槽限制，暂存峰值按分片与组装文件合计估算，空间不足以具名文件错误收口。
- 只有同步到磁盘并成功写入 SQLite 的字节可用于恢复。崩溃恢复核对本地文件与 checkpoint，截掉未提交尾部。单片缺失或短于已确认前缀时，仅重做该片，前提是远端身份仍一致。已完成分片跳过，未完成分片从各自有效偏移请求。
- 暂停等待在途写入和 checkpoint 收口，运行中重启后重新排队。临时网络中断允许在原任务时限内有界重试，重试仅补该片。次数耗尽时保留有效 checkpoint，用户重试时重新核验身份后复用。主动取消清理任务自有暂存。进度、发布、取消和回退沿任务版本与传输代次裁决，迟到回调无权覆盖新代次或已完成结果。

### 5.3 校验与发布

- 依据区间顺序合并，同时确认覆盖、分片长度和实际整文件长度。`/api/submit` 提议可选 `checksum: {"algorithm":"crc32","value":"89abcdef"}`，接受 `crc32` 的 8 位十六进制及 `sha256` 的 64 位十六进制，统一规范化大小写。格式错误或未知算法按输入错误处理。现有无校验值的请求形状与指纹保持可重放。同一幂等键改用不同预期值时返回冲突。
- 下载中心在新建下载区域提供可选校验算法与值，经其受管代理送至服务。现有三参代理入口和 FeaturePack 行为保持兼容。带校验值的下载中心提交先通过服务公开能力确认支持所选算法，未声明能力时报告不可用，避免旧服务忽略可选字段后仍被界面视为已启用校验。`downloads.fpack/1` 的健康版本和普通请求兼容。校验值由用户或接入方明确传入。缺省执行结构与长度验证。已提供预期值时，对整文件流式计算并比对，再发布。校验失败为具名 `checksum_mismatch`，最终路径保持原状，重试重做不可信的数据。单连接回退同样应用预期值。
- 写盘同步后走同卷原子不覆盖发布。新增模式在发布前持久化已验证结果及发布意图，并保留足以证明最终文件归属的暂存证据，供服务在上下文丢失时恢复。T-01 用 Windows 实测选择可用的文件身份核对方法，并覆盖链接成功后与完成记录落库前崩溃的窗口。目标冲突、临时磁盘故障、晚到取消分别按实际发布结果收口。

### 规范增量

| delta_id | 动作 | 目标 | 前后规则和理由 | 验收 |
|---|---|---|---|---|
| SD-01 | modify | `docs/specs/downloads-service.md` | 从单连接任务扩展为条件式、受限分片，写明 checkpoint、回退、校验能力发现、幂等和崩溃发布证据 | AC-01–05 |
| SD-02 | modify | `docs/specs/download-center-and-featurepack.md` | 保持一条任务卡片和所有者范围，记录下载中心可选预期校验输入及失败状态 | AC-01、AC-04、AC-05 |

## 6. 测试设计

以下用例尚未执行。先单独准备 `cargo build --locked` 、Rust 测试执行件（`cargo test --locked --no-run`）与 UI/代理生成件。日常测试体使用已构建的 Windows dev 二进制，总计时分别记录准备和执行，每个新增测试用例控制在 10 秒内。服务用例扩展 [test_service.py](../../../tests/test_service.py)，双轨沿 [test_dual_track.py](../../../tests/test_dual_track.py) 使用预构建输入。小夹具通过内部参数降低分片门槛，并单独断言生产默认值。工作、复审、合入分别验证其所属任务。

| 用例 | owner_stage / AC | 入口及区分性预期 |
|---|---|---|
| V-01 | work / AC-01 | 经真实 `/api/submit` 下载带偏移特征的文件。回环源捕获同任务多个范围的重叠在途时间，验证任务/请求上限，`list` 仅一条，产物与独立 oracle 逐字节相同。 |
| V-02 | work / AC-02 | 一片完成、一片部分写入时分别暂停、模拟网络中断和终止服务。记录重启或重试后的实际 Range 起点，已完成片零重取，未完成片从有效偏移继续。单片尾部未提交或丢失时，证明其余片保留。 |
| V-03 | work / AC-03 | 回环源分别返回忽略 Range 的 200、变更 ETag、错误位置/总长的 206、416 或无可靠范围能力。验证同一任务开启全新单连接，旧代次无越界追加和迟到写。 |
| V-04 | work / AC-04 | 真实提交正确与错误 CRC32、SHA-256 及缺省值，覆盖分片与单连接回退。错误长度、未知算法、幂等摘要值变化、校验失败分别观察具名错误以及无最终文件。摘要预期由独立 oracle 产生。 |
| V-05 | work / AC-05 | 原子发布前后设置受控故障点，验证重启后的归属凭据、同长度外来目标零覆盖、迟到取消维持已完成记录。覆盖旧数据库及旧 `.part` 读取，复跑鉴权和幂等回归。 |
| V-06 | work / AC-04、AC-05 | 下载中心从真实 Vue 与 VM 前门提交可选预期校验值，响应和任务状态同步。只声明旧版健康信息的服务拒绝带校验值提交，普通下载仍可用。沿用已部署请求格式检查 Explorer/FeaturePack 同任务与权限，复跑既有 CLI。 |

## 7. 验收标准

| ID | owner_stage | 验收 |
|---|---|---|
| AC-01 | work | V-01 证明自动分片、真实并行、一条外部任务、原有任务槽以及字节一致。 |
| AC-02 | work | V-02 证明独立片级 checkpoint 在暂停、中断和真正的服务重启后生效。 |
| AC-03 | work | V-03 各类远端失配具名或有确定的回退路径，最终单连接产物完整，同一任务 ID 可追踪。 |
| AC-04 | work | V-04、V-06 覆盖可选值完整走通，错误值拒绝发布，缺省仍核对覆盖和长度。 |
| AC-05 | work | V-05、V-06 证明原子不覆盖、无错误补记完成、旧数据和已部署接口继续可用。 |
| AC-06 | review | 校核当前提交、关键反例、启动恢复和 SD-01/02，给出绑定源码的独立复审结论。 |
| AC-07 | merge | 合入已复审版本，核对规范源与 Git 提交，归档并清理本计划证据范围。 |

## 8. 执行步骤

有原生 TODO 工具时，在实施前登记以下任务。T-01 是当前可执行入口，以 §4 基线开始，并把决策和夹具执行命令写回本计划。

- [x] T-01 验证范围与发布可行性
  - owner_stage: work。用 `engine.rs` 既有 HTTP 传输和回环夹具，对 206、任务探测预算、同卷暂存容量及 Windows 发布身份的两个崩溃窗口做有界验证。明确缺省阈值、重试预算和可执行的测试故障点。交 AC-01–05 可执行方案。
  - 证据（2026-11-30）：本机 C: 为 NTFS。`GetFileInformationByHandle` 的卷序列号 + 文件索引在硬链接前后一致，“意图已记未链接 / 已链接未删暂存 / 已删暂存未落库”三个窗口都能区分自家成品与同长度外来文件（`publish::tests::file_identity_distinguishes_published_stage_from_foreign_file`）。范围探测定为独立 `Range: bytes=0-0`（须 206 + `bytes 0-0/<总长>` + 强 ETag + 最终 URL 未变）。缺省值：分片门槛 16 MiB、单任务 4 片、全局 16 / 每来源 8 条在途数据请求、网络重试 3 次（200 ms 起三倍退避、上限 5 s）、checkpoint 每 256 KiB；由 `segments::tests::production_defaults_match_the_service_limits` 断言。容量用 `GetDiskFreeSpaceExW`：分片需 2× 总长，不足则走单连接。测试故障点为 debug 构建专属的 `DOWNLOADS_FAULT_POINT=intent_recorded|linked|stage_removed`，release 构建不含该行为。命令 `cargo test --locked --lib publish`，回执 `D:/autostack/plan-artifacts/plan-006/t01/publish-unit.log`。
- [x] T-02 持久化分片与恢复
  - owner_stage: work。依赖 T-01。改 `TaskStore::open` 和 `recover_on_startup`。添加可重复升级的元数据，建立 durable checkpoint 及发布意图路径。覆盖 V-02、V-05。
  - 证据：`TaskStore::open` 以可重复执行的 `ALTER TABLE` 增列（`checksum_algo/value`、`transfer_gen`、`evidence`、`publish_part/total/identity`）并建 `segments` 表；`recover_on_startup` 按“发布意图 → 分片 checkpoint → 证据 → 旧行规则”裁决。单测 `old_database_upgrades_repeatably_and_keeps_its_rows`（0.13s）、`segment_recovery_truncates_uncommitted_tails_and_redoes_short_files`（0.08s）、`publish_intent_settles_every_interrupted_window_by_identity`（0.16s）、`evidence_tasks_complete_only_with_proof`（0.08s）；服务级 V-02c、V-05。
- [x] T-03 实现自动分片、调度和回退
  - owner_stage: work。依赖 T-02。新增分片传输模块并接入 `DownloadService::run_task`、暂停、取消及重试。跑 V-01–03。
  - 证据：新增 `src/segments.rs`（区间规划、`OriginBudget` 请求预算、探测、分片工作协程、组装），`service.rs::execute` 在同一 `task_id` 上依次处理单连接续传、分片续传（先用带 `If-Range` 的探测重新自证身份）、新规划与回退；回退作废代次（`fallback` 回执、`transfer_gen` 加一）后走单连接。V-01 两例、V-02 三例、V-03 见 §9。实施中由追踪发现并修复三处缺陷：规划未把暂存根与 ETag 落库，重启后整文件重下；回退后暂存目录未清理；最后一次重试失败后仍多等一个 5 秒退避。
- [x] T-04 接入整文件校验与发布
  - owner_stage: work。依赖 T-02、T-03。修改 `http_api.rs`、`SubmitParams`、幂等指纹与传输发布路径。跑 V-04、V-05，核对正确与错误校验值。
  - 证据：新增 `src/publish.rs`（CRC-32 IEEE 自实现并与 `zlib.crc32` 对拍、SHA-256、文件身份、`publish_staged` 统一“校验 → 记录意图 → 硬链接”）。`/api/submit` 接受可选 `checksum`，无校验值时指纹与此前逐字节相同；`/api/health` 增 `capabilities.checksum_algorithms`；单连接引擎经 `publish_recorder` 与 `expected_checksum` 走同一路径。独立 oracle 为 Python `zlib.crc32` / `hashlib.sha256`。V-04、V-05 见 §9。
- [x] T-05 接入下载中心的校验值输入
  - owner_stage: work。依赖 T-04。改 `src/front/app.at`、`downloads_store.at` 及 `src/back/api.at`、`db.at`，通过实际 Vue、VM 前门验证 V-06。
  - 证据：新建面板增 `校验` 切换与校验值输入，详情增校验行与固定中文失败标签，`FpTaskView` 未改；代理新增五参 `POST /api/dc/submit_checked`（三参入口逐字不变；输入校验 → 读取健康能力 → 未声明则 `checksum_unsupported` 且不发提交）。顺带修正既有缺陷：`app.at` 中未被引用的 `running` 模型变量使 Vue 产物只在它变化时启动刷新定时器，界面停在首次快照；已移除并由 V-06 Vue 例验证状态同步。V-06 三例见 §9。
- [x] T-06 回归并提交执行证据
  - owner_stage: work。依赖 T-03–05。运行 `cargo test --locked`、`python tests/test_service.py target/debug/downloads-service.exe`、`python tests/test_cli.py target/debug/auto-get.exe`，并以准备好的依赖执行 V-06。记录版本、字节 oracle、回落路径、计时和既有回归结果，交 AC-01–05。
  - 证据：见 §9 work 记录与计时表。实现提交 `da9469f`、`52751b8`、`342f9da`（`main`，基线 `6b80443`），auto-lang `3cac8069`。准备阶段产物由 `auto build`（主仓 16.7s、verify-host 24.9s）生成，用例内不触发编译。
- [x] T-07 实施复审
  - owner_stage: review。依赖 T-06。复核旧库恢复、发布窗口、远端失配及规范增量，交 AC-06。
  - 证据：独立复审两轮（§9）。第一轮 `needs_fix`（F1–F10，规范 5 句不实），修复提交 `71673ea`；第二轮在 `71673ea` 上重放反例后 `pass`，F1–F7 闭环，AC-01–AC-05 通过。
- [x] T-08 合入规范并归档
  - owner_stage: merge。依赖 T-07。归档并更新对应路线图链接，交 AC-07。
  - 证据：规范 SD-01（`downloads-service.md` v0.4）与 SD-02（`download-center-and-featurepack.md` v0.3）随 `b699a45`、`71673ea` 落在 `main`；本提交按第二轮复审的 N1/N2 改正两句措辞、把计划移入 `docs/plans/archived/` 并更新路线图链接；合入提交上重跑冒烟（见 §9 merge 记录）。未改动已复审的代码。

## 9. 复审记录

- 2026-11-30 · stage new · PLAN-006 r1 · outcome pass · 已核对当前规范、任务调度、单连接恢复、提交链及计划号。next work T-01。测试设计待执行。

- `stage: work | plan_id: PLAN-006 | plan_revision: r1 | outcome: pass | worktree_path: D:/autostack/auto-get | branch: main | base_commit: 6b80443 | code_commit: da9469f, 52751b8, 342f9da | dependency_revisions: auto-lang=3cac8069（只读）；AutoLang 工具 D:/autostack/auto-man/target/debug/auto.exe | task_ids: T-01,T-02,T-03,T-04,T-05,T-06 | evidence: 见 §8 与 D:/autostack/plan-artifacts/plan-006/ | blockers: 无 | next_responsible_role: review`

| Test module / actual scope | Result | Preparation/build | Tests | Total wall time |
|---|---|---|---|---|
| `cargo test --locked`（`download_core` 单测） | 21/21（12 既有 + 9 新增） | 增量 <4s | 0.14s | 1.1s（已构建） |
| `tests/test_cli.py`（`target/debug/auto-get.exe`） | 12/12，复用 dev 产物 | 0 | 1.4s | 1.6s |
| `tests/test_service.py`（`target/debug/downloads-service.exe`） | 16/16（8 既有 + 8 新增） | 复用 dev 产物 | 13.8s | 13.8s |
| `tests/test_hosting.py` | 6/6 | `auto build` 预生成 | 13.4s | 13.6s |
| `tests/test_dual_track.py`（Vue + VM，含 V-06） | 7/7，连续三轮 | `auto build`（主仓 16.7s、verify-host 24.9s） | 19.3s / 21.0s / 17.5s | 同左 |
| `cargo clippy --locked --all-targets` | 新代码 0 告警；余 4 条为既有代码（`engine.rs` append、`service.rs` 三处 return） | — | — | — |

机器占用核对：上述为工作阶段的定向回归，非合入门的统一全集；期间另有会话在 `D:/autostack/.wt/lang-1097` 构建 auto-lang（`cargo build -p auto-lang`），与本计划无关，未触碰。本会话调试脚本遗留的两个 `auto.exe service --server vm` 进程（PID 29176、40228）已确认属本会话并终止。

| New case ID | What behavior and oracle it tests | Profile | Actual elapsed seconds | Result / ≤10s gate |
|---|---|---|---|---|
| `SegmentedTests.test_v01_parallel_ranges_stay_one_task_and_byte_identical` | 来源用 4 方屏障同放四个分片请求（串行客户端必破屏障）；`list` 仅一条任务；四个有界区间覆盖 2 MiB；产物与独立随机 oracle 逐字节相同；无残留暂存 | dev | 0.281 | Pass |
| `SegmentedTests.test_v01_request_budget_caps_in_flight_segment_requests` | 两任务八片竞争：`--max-requests-global 3` 时来源在途峰值为 3，`--max-requests-origin 5` 时为 5 | dev | 1.797 | Pass |
| `SegmentedTests.test_v02_pause_and_resume_each_segment_from_its_own_offset` | 一片停在线上时暂停：`segments.persisted` 为 `[整片, 部分, 整片, 整片]`；续传先发带 If-Range 的探测，再只请求该片从 `persisted` 起 | dev | 0.422 | Pass |
| `SegmentedTests.test_v02_network_interruption_retries_only_the_broken_segment` | 第 2 片传输中断一次：只补该片，Range 起点等于已持久偏移，其余片各请求一次 | dev | 0.505 | Pass |
| `SegmentedTests.test_v02_restart_reuses_completed_segments_and_trusts_only_checkpoints` | 终止服务后：磁盘尾部未提交、另一片被截短；重启后仅重请求该片（从 256 KiB 边界 checkpoint）与被截短片（从 0），已完成片零重取 | dev | 0.366 | Pass |
| `SegmentedTests.test_v03_remote_mismatches_fall_back_to_one_connection_same_task` | 六类失配（忽略 Range、错误 206 起点 / 总长、恒 416、探测后版本变化、弱 ETag）均完成且产物正确；回退情形只有一次明文 GET、一条 `fallback` 回执、`transfer_gen = 1`，坏分片被截断不越界 | dev | 1.077 | Pass |
| `SegmentedTests.test_v04_optional_checksum_gates_publication` | 正确 CRC32 / SHA-256（大小写不敏感）发布且任务 `checksum` 规范化；错误值 `checksum_mismatch`、无最终文件、`retry` 重下；畸形输入 400；同键异值 409；回退路径同样校验；无校验值时截断响应不发布 | dev | 4.243 | Pass |
| `SegmentedTests.test_v05_interrupted_publish_is_settled_by_evidence` | 三个发布崩溃窗口：已删暂存 → `recover_published`；未链接 → 重新链接；同长度外来文件占位 → `destination_exists` 且文件不变；未发布的任务不被同长度文件补记；目标冲突不覆盖；晚到取消保持 `completed` | dev | 0.821 | Pass |
| `DualTrackTests.test_v06_legacy_service_declines_checksum_and_keeps_plain_downloads` | 只返回 v0.3 健康体的服务：带校验值提交得 `checksum_unsupported` 且零提交请求，普通下载照常转发 | dev + `auto build` | 0.700 | Pass |
| `DualTrackTests.test_v06_vue_checksum_submit_status_and_failures` | 真实 Vue 新建表单选 SHA-256 / CRC32 并填值，经代理提交分片下载；详情显示规范化校验行与中文失败提示；缺省提交无校验输入框且任务无 `checksum`；畸形输入在代理被拒 | dev + `auto build` + Chromium | 2.363 | Pass |
| `DualTrackTests.test_v06_vm_checksum_submit_through_vm_front_door` | 真实 VM 渲染器经 MCP `autoui_find` / `autoui_type` / `autoui_action` 完成同样的提交，快照含 `SHA-256 <值>`、`CRC32 00000000` 与失败提示 | dev + `auto build` + VM | 5.982 | Pass |
| `publish::tests::crc32_matches_ieee_reference_and_checksums_normalize` | CRC-32 对拍 `zlib.crc32(b"123456789") = cbf43926`；算法名大小写不敏感、值严格十六进制 | dev | <0.01 | Pass |
| `publish::tests::publish_requires_matching_checksum_and_records_identity` | 错误校验不记录意图、不发布；正确校验记录身份，发布后目标身份等于记录 | dev | <0.01 | Pass |
| `publish::tests::file_identity_distinguishes_published_stage_from_foreign_file` | T-01 文件身份与三个崩溃窗口 | dev | <0.01 | Pass |
| `segments::tests::ranges_are_contiguous_complete_and_bounded` | 区间连续、无重叠、覆盖全长 | dev | <0.01 | Pass |
| `segments::tests::production_defaults_match_the_service_limits` | 生产默认值 16 MiB / 4 / 16 / 8 / 3 | dev | <0.01 | Pass |
| `store::tests::old_database_upgrades_repeatably_and_keeps_its_rows` | 旧库升级可重复、旧行保留、列不重复 | dev | 0.130 | Pass |
| `store::tests::segment_recovery_truncates_uncommitted_tails_and_redoes_short_files` | 截掉未提交尾部；短于 checkpoint 的片从 0 重做；其余保留 | dev | 0.080 | Pass |
| `store::tests::publish_intent_settles_every_interrupted_window_by_identity` | 重新链接 / 外来文件不覆盖 / 暂存丢失重新排队 | dev | 0.160 | Pass |
| `store::tests::evidence_tasks_complete_only_with_proof` | 同长度外来目标不补记；预期校验一致才补记 | dev | 0.080 | Pass |

既有用例的夹具调整（语义按设计变化，断言未放松）：来源夹具对无 `If-Range` 的 `bytes=0-0` 探测回 206；健康体断言改为“v1 字段不变 + `capabilities`”；暂停续传例新增断言“先探测、1 MiB 仍单连接”。`test_dual_track.py` 的 C-01 等待竞态改为等待筛选快照到达（PLAN-004 记录的 F-08）。逐例计时回执 `D:/autostack/plan-artifacts/plan-006/t06/new-case-timings.json`。

- `stage: review | review_scope: final | reviewer_identity: 独立复审子代理（与实现不同上下文；只读代码、复跑套件、以脚本探测反例，未改源码） | plan_id: PLAN-006 | plan_revision: r1 | outcome: needs_fix | worktree_path: D:/autostack/auto-get | branch: main | reviewed_commit: b699a45 | 复跑：单测 21/21、CLI 12/12、服务 16/16、双轨 7/7、托管 6/6，20 个新增用例均 ≤10s（最慢 VM 6.34s） | findings: F1 major 回退不中止在途分片（已执行确认）；F2 major `GetDiskFreeSpaceExW` 入参缺 NUL 结尾；F3 minor `part_path` 未校验即 `remove_dir_all`（已执行确认，可删任意目录）；F4 minor 响应头阶段空闲超时不重试；F5 minor 分片发布在硬链接前不响应取消；F6 minor `checksum` 接受数组与带空白算法名；F7–F10 note；规范 5 句不实；计划 §9 `test_cli` 计数误记 7/7（实为 12/12） | evidence: D:/autostack/plan-artifacts/plan-006/review/（probe_review.py、probe_a.log、new-case-timings.json 等） | next: work（有界修复）

修复轮 1（work，同一 clone）：

| finding | 不变量 | 受影响路径 | 修复与永久用例 | 当前结果 |
|---|---|---|---|---|
| F1 | 代次作废后，任何在途分片不得继续传输或写入 | 分片流式读取循环、预算等待、退避等待 | 根因比复审描述更深：`notify_waiters()` 只唤醒已注册的等待者，工作协程在通知之后才创建 `notified()` 就永久错过（暂停 / 取消同样受影响）。新增 `TransferControl::wait_paused_or_canceled`（先注册等待再读标志），`segments.rs` 的 14 处等待全部改用；流循环同时监听中止。新用例 `test_v03b_fallback_stops_segments_already_streaming`（一片停在合法 206 体内、另一片回 200：明文 GET 须在 1.5s 内到达，修复前 >3s） | 通过 |
| F2 | Win32 字符串入参以 NUL 结尾 | `available_bytes` | 追加 `0` | 通过（编译 + 容量检查路径被 V-01 间接触发） |
| F3 | 只信任 / 删除任务自己的暂存 | 恢复、取消、重试、回退清理、发布意图暂存 | `segments::is_owned_staging` + `TaskRecord::owned_staging`；新单测 `recovery_never_touches_staging_the_task_does_not_own` | 通过 |
| F4 | 响应头阶段的超时与其他中断一样消耗重试预算 | `request.send()` 超时分支 | 同传输错误处理（checkpoint、退避、耗尽判定） | 通过（阅读 + 既有超时路径） |
| F5 | 硬链接前的取消取消发布 | `service.rs::publish` | 调用 `publish_staged` 前检查 `control.is_canceled()` | 通过（阅读；无可控故障点，未单独执行） |
| F6 | `checksum` 形状严格 | `http_api.rs::parse_checksum` | 改为 `Value` 手工校验；V-04 增数组与带空白算法名两例 | 通过 |
| F7 | 不做无用的摘要计算 | `assemble` | 移除组装阶段的摘要，发布前统一计算一次 | 通过 |

- `stage: review | review_scope: final round 2 | reviewer_identity: 同一独立复审上下文 | plan_id: PLAN-006 | plan_revision: r1 | outcome: pass | reviewed_commit: 71673ea（父 b699a45） | rerun: 单测 22/22、CLI 12/12、服务 17/17、双轨 7/7、托管 6/6；新增用例最慢 VM 7.415s | closed: F1（执行确认：回退后明文 GET 0.02–0.04s 内到达）–F7 | open notes: N1 `recover_resumable` 分支仍读取未校验归属的 `part_path`（只读元数据，运行时被过滤，不删除）；N2 `checksum` 对象的多余成员被接受；F8–F10 | 未执行验证: F4 60 秒响应头停顿、F5 硬链接前取消（阅读确认）；release 构建不含故障点、磁盘写满映射、断电持久性、非 NTFS 卷 | evidence: D:/autostack/plan-artifacts/plan-006/review/round2/ | next: merge

复跑（修复后）：单测 22/22、CLI 12/12、服务 17/17（连续三轮）、双轨 7/7、托管 6/6；新增用例最慢 VM 7.53s（机器同时有他人构建）。既有断言的两处调整均为把时序上界换成语义不变量：V-03 坏分片“不得跑完整区间”，V-04 短 206 场景“四片各至少一次、每片至多四次、全部被截断”。

- `stage: merge | key: PLAN-006:r1 | outcome: pass | reviewed: 71673ea（第二轮复审 pass） | landed: main 本地 6b80443..归档提交，代码与已复审提交一致，其后仅文档 | docs: SD-01 downloads-service.md v0.4、SD-02 download-center-and-featurepack.md v0.3，按复审 N1/N2 改正两句措辞（checksum 多余成员被忽略；单连接续传分支只读取未校验归属的 part_path 元数据） | 文档检查: 5 份变更文档 57 个相对链接全部可达 | 统一回归: 复用第二轮复审在同一代码上的结果（单测 22/22、CLI 12/12、服务 17/17、双轨 7/7、托管 6/6）；归档提交上另跑单测 22/22；合入时机器上有他人会话的 cargo/rustc 在构建，未叠加全量重跑 | archived: 计划移入 docs/plans/archived，roadmap 与 README 链接更新 | cleaned: D:/autostack/plan-artifacts/plan-006/ 删除，必要结论已并入本文件 | pushed: 否，待用户确认

## 10. 待澄清事项

- ~~T-01 用本机 Windows 的同卷暂存、文件身份接口和故障注入夹具确认发布恢复实现。实测确认缺省分片阈值和有界网络重试参数，记录数值及理由后再推进相关实施任务。~~ 已完成，数值与理由见 §8 T-01。
- 与计划文本的实现偏差（已写入 SD-01/SD-02，待复审确认）：① 探测是独立的 `bytes=0-0` 请求，每个新任务多一个往返；② 回退原因只在实现内部分类，不进入 `error_code` 或回执；③ 分片续传前必须用带 `If-Range` 的探测重新证明远端身份，否则已完成分片可能与新版本混用；④ 新增 `evidence` 标记区分 PLAN-006 之前创建的行，旧行保留按长度补记完成的规则；⑤ 分片暂存按 2× 总长预估峰值，空间不足时走单连接而非失败。
- 范围外观察（未改，列为跟进）：`verify-host/src/front/app.at` 同样保留未被引用的 `running` 模型变量，其 Vue 产物同样不会周期刷新；属测试宿主，本计划只约束下载中心。
- 跟进项（不阻塞归档）：① N1 `recover_resumable` 分支对 `part_path` 补归属校验；② N2 是否拒绝 `checksum` 对象的多余成员（现按 SD-01 如实表述为忽略）；③ `verify-host/src/front/app.at` 的 `running` 变量；④ F8 `OriginBudget.origins` 不收缩；⑤ 仅阅读确认的 F4/F5 可在后续补可控故障点。
- 本计划在独立 clone 的 `main` 上直接提交（§2、AutoOS AGENTS §2.1），尚未 push；推送需用户确认。
