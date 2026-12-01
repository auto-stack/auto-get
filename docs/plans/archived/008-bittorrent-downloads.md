---
plan_id: PLAN-008
status: archived
feature_name: AutoGet BitTorrent 首版
author: [Codex]
created_at: 2026-12-01
updated_at: 2026-12-01
plan_revision: 1
completion_kind: delivered
current_step: 8
total_steps: 8
depends_on: [PLAN-002, PLAN-003, PLAN-004, PLAN-006]
supersedes_spec_components: [docs/specs/downloads-service.md, docs/specs/download-center-and-featurepack.md]
new_spec_components: []
touched_goals: []
---

# PLAN-008 · AutoGet BitTorrent 首版

## 0. 变更摘要

在下载中心加入 BitTorrent v1 下载。用户可打开 `.torrent` 或粘贴 `btih` magnet，确认文件范围后提交。AutoGet 用同一个任务 ID 贯穿元数据获取、传输、恢复、校验和发布。

## 1. 目标

- 接受 `.torrent` 和 magnet。显示文件名及大小，用户确认后按选择传输并发布；单文件和多文件均使用一条任务。
- 在同一服务和队列中提供进度、暂停、继续、取消及重启恢复。引擎校验 piece 完整性，发布时核对选中文件与已验证的结果。
- 多文件作为一个目录发布，冲突时保留既有内容。默认完成即停止做种，确认页说明传输过程中可能向同伴分享片段。
- 首版以 AutoGet 下载中心的 Windows 运行链为范围。做种设置、BitTorrent v2/hybrid、CLI 和其他 App 的 BT 入口、HLS/DASH 分别沿路线图安排。

## 2. 架构方案

AutoGet 继续管理任务 ID、授权目录、SQLite 记录、调度、状态和最终发布。新增 BitTorrent 引擎适配层，首选由服务管理独立 aria2c worker。引擎处理 peer 传输及 piece 校验，AutoGet 持久保存受管任务与 worker 任务的关联。元数据准备先经过确认与路径校验，再进入文件传输。

实现和复审顺序使用 `D:/autostack/auto-get` 独立 clone 的 `main`，遵循 AutoOS AGENTS §2.1 的单写入者交付方式。实施前回读该仓基线及与 GET-007 的共享文件变化。T-01 可在独立夹具中推进，不占用 GET-007 的真实桌面验收入口。

## 3. 技术栈

沿用 AutoGet Rust、Tokio、SQLite 和下载中心受管代理。aria2 是候选引擎，手册所列元数据获取、文件选择、会话恢复和完成后做种选项由 T-01 在目标 Windows 产物上验证。显式固定 worker 版本、摘要和分发材料，准备 Windows dev 构建及受控 BitTorrent 夹具。 [aria2 官方手册](https://aria2.github.io/manual/en/html/aria2c.html) · [aria2 源码与发布信息](https://github.com/aria2/aria2)

## 4. 需求分析与背景调查

- AutoGet 本地基线 `43eb78f5d80d15222619d5e33b1f2a0b1df56c01`。[GET-006](archived/006-http-single-file-parallel-ranges.md) 已归档，交付 HTTP 分片恢复与发布证据。[GET-007](007-browser-download-handoff.md) 的 T-01–03 已有交付记录，最后一份回执仍等待解锁后的正式桌面点击验收。BT 执行使用同仓新基线，其功能验收不消费浏览器交接协议。
- [服务规范 v0.5](../specs/downloads-service.md) 中任务记录已含 `source_type`、owner、版本、暂存与发布意图。[service.rs](../../src/service.rs) 的任务调度和启动目前按 HTTP origin 及 URL 解析。新增协议须明确调度及分派，并兼容旧记录。
- [store.rs](../../src/store.rs) 的 `recover_on_startup` 与 [publish.rs](../../src/publish.rs) 的 `publish_staged`、`resolve_pending_publish` 可作为状态及安全发布参考。现有 HTTP 文件级发布证据需要验证如何扩展到 BT 多文件目录。
- [下载产品架构](../design/auto-get-download-architecture.md) 已把 BT 列为可独立验证的引擎，首选 aria2，目标包括选文件、恢复、多文件发布及后续做种策略。
- 用户此前明确要求未来支持 BitTorrent，并于 2026-12-01 要求继续规划下一项。本轮授权建立 GET-008 草案。分发合规、Windows worker 准入和恢复细节由 T-01 用可复跑实验定案。

## 5. 详细设计

### 5.1 导入和文件选择

- `.torrent` 通过下载中心明确选取，受管代理按元数据字节传给服务。magnet 先在任务自有暂存区获取元数据，核对 v1 info hash，展示文件明细后再接受用户选择。等待选择时只保留受限的准备状态，确认后进入载荷队列。取消、元数据超时或格式错误有确定终态，作用范围仅为该任务的准备数据。
- 启动载荷传输前验证完整清单，包括未选中文件在边界 piece 中可能涉及的写入。禁止绝对路径、父目录逃逸、Windows 保留名、大小写归一冲突及可重解析路径。冻结 AutoGet 校验清单与 worker 实际采用的路径序列，存在重复或歧义字段时拒绝。保存根经过现有目录 policy 校验，worker 只写任务自有暂存，传输及发布均不追随链接。
- 首版支持范围由 T-01 固定。记录元数据请求体、文件数、文件长度和选中总量上限，以及跨文件 piece、暂存开销和可用空间的预算。输入越界、容量不足、版本不支持、引擎不可用分别具名，作出错误裁决后无后台载荷传输。

### 5.2 引擎、状态和恢复

- 复用 AutoGet 的所有者、活动任务槽、状态及回执。BT 的同伴和元数据限额单独明确，不沿用 HTTP 每 origin 或每文件分片数。进度按选中文件聚合，同一个任务 ID 对齐准备、传输及结果，重放提交按主体与规范化输入幂等。
- AutoGet 管理受信的 worker 执行件和生命周期。若使用 RPC，仅服务通过已核验的本机受管通道操作，凭据与 FeaturePack 凭据各自隔离。端口抢占、进程退出、服务关闭和重启后旧 worker 的归属均有可观测判定，退出只回收自己启动的进程。公开 API 和下载中心仅暴露稳定任务身份与必要进度。
- 服务持久化 info hash、元数据身份、确认文件集合、暂存及 worker 恢复证据。服务或 worker 重启后核对这些证据，保留有效片段并校验残留数据，恢复同一任务。暂停后不继续调度；取消回收其自有准备数据及 worker 状态；迟到事件按任务版本拒绝。暂存证明缺失时具名失败或安全重新排队，由 T-01 冻结各分支。
- 首版默认禁止完成后做种。实际传输前提示下载中的 peer 上传可能性。T-01 验证公开 magnet 的对等方发现方式和 private torrent 限制。测试使用受控 swarm 并监测实际连接。

### 5.3 校验与安全发布

- 服务由引擎的完整性结果和独立选中文件清单共同裁决完成，核对所有选中文件的路径、长度及相应 piece 结果。存在边界 piece 时，未选中文件的临时内容留在受管暂存区。
- 同卷准备经验证的发布对象。多文件把选中集合整体发布到一个目标目录，单文件沿既有不覆盖合同。Windows 下的原子无覆盖发布和发布后未落库的恢复是 T-01 的必测路径。已有目标、未完成或异常恢复时可区分自有与外来结果，任务只有发布成功后才标记完成。
- 下载中心增加添加种子、选择文件和任务详情，已完成的单文件或目录沿现有入口定位。保留 HTTP(S) 下载、GET-007 浏览器交接、Explorer 权限与旧客户端的原有调用路径。旧服务通过能力发现保持普通下载入口可用。

### 规范增量

| delta_id | 动作 | 目标 | 交付后规则 | 验收 |
|---|---|---|---|---|
| SD-01 | modify | `docs/specs/downloads-service.md` | 增加 BT v1 能力、元数据及文件选择、授权与引擎生命周期、重启恢复、多文件安全发布。 | AC-01–05 |
| SD-02 | modify | `docs/specs/download-center-and-featurepack.md` | 记录下载中心的 BitTorrent 添加、文件选择、单任务展示、做种默认及最终文件定位。 | AC-01、AC-03、AC-05 |

## 6. 测试设计

用例待实现与执行。T-01 首先构建单机小型 tracker 和已知字节的 seed，隔离公网 peer 和 Web seed，确保测试能区分元数据流量、未选文件的边界 piece、实际载荷与上传。使用预构建的服务、worker 和前端执行件。用受控屏障触发暂停、退出、失败及发布窗口，新增用例逐例计时，日常单例控制在 10 秒内。测试根与实际用户配置分离。

| 用例 | owner_stage / AC | 入口与判定 |
|---|---|---|
| V-01 | work / AC-01 | 真实 `.torrent` 与私有回环 magnet 分别获取同一清单。确认前零文件载荷，同一导入重放只有一条任务。 |
| V-02 | work / AC-02 | 导入包含非法及冲突路径、歧义路径字段、超预算声明或不支持版本的元数据。确认拒绝发生在 worker 文件写入和最终发布之前。对比合法嵌套清单。 |
| V-03 | work / AC-02、AC-03 | 受控 swarm 下选择部分文件，覆盖跨文件 piece、暂停、继续、取消、杀 worker 和服务重启。记录实际传输、同一任务 ID、有效片段复用、片段损坏后的修复及晚到事件裁决。 |
| V-04 | work / AC-04 | 单文件和多文件分别核对最终 bytes 与可定位路径，植入已有同名目标、校验损坏与发布窗口进程退出。确认无覆盖、无部分最终目录、无错误的完成回执。 |
| V-05 | work / AC-03、AC-05 | Windows 下载中心真实导入、选择和定位，验证完成后停止做种及已有进程不被占用处理误停。旧服务/旧库、HTTP 分片、Explorer、浏览器交接和 CLI 按真实对应入口回归。 |

## 7. 验收标准

| ID | owner_stage | 验收 |
|---|---|---|
| AC-01 | work | V-01、V-05 证明两种导入路径、确认前无载荷以及独立用户意图与重放去重。 |
| AC-02 | work | V-02、V-03 证明清单准入、边界 piece 处理和资源预算。 |
| AC-03 | work | V-03、V-05 证明可恢复暂停/退出及受管 worker 生命周期，完成后停止做种。 |
| AC-04 | work | V-04 证明选中文件校验、可定位的不覆盖发布及异常恢复。 |
| AC-05 | work | V-05 证明 Windows 正式入口及 HTTP、旧库和 FeaturePack 兼容。 |
| AC-06 | review | 绑定代码、worker 和规范增量复审，重点复验输入、进程归属、持久化与发布。 |
| AC-07 | merge | 核验分发材料与版本、合入已审规范、归档并清理。 |

验收结果（2026-12-01，提交 `d1867ea`）：

| ID | 结果 | 证据 |
|---|---|---|
| AC-01 | 通过 | `test_v01_torrent_and_magnet_admit_the_same_manifest_before_any_payload`（两种导入得同一清单、确认前保存目录为空、同导入重放同一任务、跨主体 403）；桌面 `test_v05_desktop_imports_selects_and_locates_a_torrent` 与 `..._magnet_...`。 |
| AC-02 | 通过 | `test_v02_inadmissible_manifests_are_refused_before_any_write`（非法/冲突/歧义路径、piece 长度越界、越界选择均拒绝且零写入）；`test_v02_partial_selection_covers_shared_pieces_and_publishes_only_selected`（跨文件 piece、只发布选中文件）；单测 `a_boundary_piece_needs_its_neighbour_on_disk`、`a_tampered_selection_is_refused_even_when_its_piece_spans_an_absent_file`。 |
| AC-03 | 通过 | `test_v03_pause_and_resume_keep_the_task_and_its_pieces`、`test_v03_cancel_*`、`test_v03_a_magnet_cancel_...`、`test_v03_pausing_a_resolving_magnet_...`、`test_v03_service_restart_requeues_and_finishes_the_same_task`；`test_v03_a_resolving_magnet_is_never_picked_up_by_the_scheduler`；做种停止由 `--seed-time=0` 与完成即关引擎保证。 |
| AC-04 | 通过 | `test_v04_whole_multi_file_selection_publishes_every_admitted_byte`（逐文件 SHA-256）、`test_v04_existing_destination_is_never_overwritten`、`test_v04_multi_file_destination_keeps_foreign_content`、`test_v04_interrupted_multi_file_publish_is_settled_by_its_plan`（崩溃重启后要么全对要么全无）、`test_v04_a_publish_failure_keeps_the_verified_stage_for_retry`。 |
| AC-05 | 通过 | `test_bittorrent_desktop.py` 3/3 走真实 VM 前门（按路径导入、清单选择、完成后定位、magnet 先取元数据）；回归 `test_service` 24/24、`test_cli` 12/12、`test_hosting` 6/6（含旧库与发布件回执）、`test_dual_track` 7/7（HTTP 分片与 FeaturePack 入口未变）。 |
| AC-06 | 通过 | 一次独立只读复审 + 一轮逐项人工核验；F1–F14 全部处置（见 §9），每条有对应回归用例；修复后重跑全部套件。 |
| AC-07 | 通过 | 规范 SD-01（downloads-service v0.6 §5.1）与 SD-02（下载中心 v0.5）已合入；`pack --bt-engine` 产物 30 件经独立 `verify` 通过，引擎摘要 `be2099c2…`；计划归档至 `docs/plans/archived/`，路线图与 README 已更新；本仓工作树干净、无残留进程。 |

## 8. 执行步骤

有原生 TODO 工具时，实施前登记这些任务。T-01 是当前首项，输出可复跑探针和明确的 Windows 交付边界。

- [x] T-01 验证 Windows 引擎与发布前置
  - owner_stage: work。核对 aria2 候选产物的版本、来源和分发材料，验证元数据分离、边界 piece、部分片段恢复、worker 归属、多文件无覆盖发布与 GUI 导入接缝。冻结资源上限、发现策略和失败裁决，交 AC-01–05 的可行性决策。
  - 证据（2026-12-01）：引擎固定为 aria2 **1.37.0 win-64bit-build1**（`aria2-1.37.0-win-64bit-build1.zip` sha256 `67d015301eef0b612191212d564c5bb0a14b5b9c4796b76454276a4d28d9b288`；`aria2c.exe` sha256 `be2099c214f63a3cb4954b09a0becd6e2e34660b886d4c898d260febfe9d70c2`，`--version` 报 BitTorrent/Metalink/Async DNS，GPLv2，包内含 `COPYING`）。
    探针与受控夹具位于 `D:/autostack/plan-artifacts/plan-008/t01/fixture/`：`bencode.py` `d73d3d49`、`build_fixture.py` `30b403f5`、`tracker.py` `08fa67c3`、`probe.py` `903ade56`、`probe_rpc.py` `00fadd2a`、`probe_rpc2.py` `476d4678`、`probe_rpc3.py` `34fd2c9a`（sha256 前缀）；夹具为 32 KiB piece 的多文件（100 KiB/40 KiB/7 KiB，跨文件 piece）与单文件（150123 B）v1 private torrent 加单机 tracker，无公网 peer。
    CLI 结论：`metadata` 场景 magnet + `--bt-metadata-only --bt-save-metadata` 得 `660cacc2…torrent`，载荷文件 0 个，证明确认前零载荷；`select`/`boundary` 场景 `--select-file=2` 目标 40960 B sha256 `9508e7a5…` 与夹具一致，但 aria2 **同时预分配了未选文件**（`episode-01.bin` 102400 B、`readme.txt` 7168 B 为占位内容，sha256 与夹具不符）——因此发布必须只搬选中文件，未选占位不得进入结果；`resume` 场景限速中途 kill 后重跑，终值 sha256 `cd60f17d…` 与夹具一致；`seedstop` 场景 `--seed-time=0` 完成后进程退出码 0；`noclobber` 场景目标已存在时 aria2 以退出码 13 拒绝且既有 24 B 文件未被改动。
    RPC 结论（服务采用的通道）：`--enable-rpc --rpc-listen-all=false --rpc-secret=<随机>` 仅回环可用；`aria2.tellStatus` 提供 `status/completedLength/totalLength/files[].selected/numSeeders/connections/downloadSpeed`；`forcePause`→`unpause` 期间 `completedLength` 保留；**完成后 worker 不会自行退出**，须服务侧 `aria2.shutdown` 或回收自有子进程；magnet 元数据经 `aria2.addUri([[magnet]], {"bt-metadata-only":"true","bt-save-metadata":"true"})` 2.5 s 完成并落盘同名 `.torrent`，回算 infohash 与 btih 一致且载荷目录为空；跨 worker 恢复实测 `probe_rpc3` 首个 worker 暂停在 16384 B，新 worker 首轮 `completedLength` 即 16384 → 复用了 `.aria2` 控制文件的已校验片段，最终 sha256 `cd60f17d…` 一致。
    冻结裁决：① 引擎为受管 aria2c 子进程，每任务一个，端口与 RPC 密钥随机、仅回环、退出只回收本服务启动的 PID；② 元数据走 `bt-metadata-only`，确认前不写载荷；③ 选择用 1-based `select-file`，结果以脚本自行核验的 piece 哈希为准而非 aria2 的目录内容；④ 完成后由服务 shutdown 并等待退出，禁止做种（`seed-time=0`）；⑤ 资源上限从 AutoGet 调度读取，worker 侧使用 `--max-overall-download-limit` 等显式参数，不沿用 HTTP 每 origin/每文件预算；⑥ 分发材料为官方 zip + 固定摘要 + 包内 `COPYING`（GPLv2，附源码来源链接），由 T-07/AC-07 复核。
- [x] T-02 接入元数据准入与选文件
  - owner_stage: work。依赖 T-01。以新 BT 输入和现有鉴权链处理导入、去重、路径和资源预算，建立待确认状态。走 V-01、V-02。
  - 证据（2026-12-01）：新增 `src/torrent.rs`（自写 bencode 解码 + 准入 + magnet 解析 + 选中范围 piece 重组校验）、`src/bt_service.rs`（导入/清单/选择/元数据获取）。`.torrent` 在创建任务前解析准入，不合规清单不产生任务；magnet 任务先以占位目标创建，`bt-metadata-only` 取得清单并核对 btih 后改写为真实发布目标（修复：此前多文件 magnet 会把占位路径当作发布目标）。清单落在服务数据目录 `meta/<task_id>.torrent`，确认前保存目录零写入。授权复用 `submit`/`get`，跨主体 403。单测：`cargo test --lib` 37/37（含 `torrent::tests` 6 例）。服务级 V-01/V-02 见 T-06。
- [x] T-03 接入调度、worker 和重启恢复
  - owner_stage: work。依赖 T-02。扩展 `src/service.rs` 与 `src/store.rs` 的协议分派、任务槽、持久身份和恢复。走 V-03、V-05 的进程控制路径。
  - 证据（2026-12-01）：新增 `src/bittorrent.rs`（受管 aria2c worker：随机回环端口与密钥、`--stop-with-process=<服务PID>`、`create_no_window`、`Drop` 兜底 kill、`tellStatus` 进度/bitfield 解析、错误码映射）。`DownloadService` 增加 `BtLimits` 与 `engine_pid`，`run_task` 按 `source_type` 分派到 `run_torrent`。`store.rs` 增加 `AwaitingSelection` 状态、四列 BT 字段与 `bt_publish_plan` 列（沿用可重复升级模式）、`await_torrent_selection`/`confirm_torrent_selection`/`set_torrent_target`/`record_bt_publish_plan`，以及独立的 `recover_torrent_task`（不复用 HTTP 的「目标已存在即失败」规则）。取消与失败回收任务自有暂存、清单与计划。引擎关闭等待从 5 s 收紧到 300 ms 后强制结束，使单例耗时稳定在 10 秒内。
- [x] T-04 核验完整性并发布
  - owner_stage: work。依赖 T-02、T-03。在 `src/publish.rs` 或相邻 BT 发布模块落地真实字节和清单校验，覆盖发布冲突和中断。走 V-04。
  - 证据（2026-12-01）：新增 `src/bt_publish.rs`。引擎完成后先关引擎，再按清单重组选中范围覆盖的每个 piece 比对 SHA-1（不符 `piece_mismatch` 且不发布）；未选中邻居缺失时只接受引擎 bitfield 证据并单独计数。发布前写 `bt_publish_plan`，再硬链接：单文件沿用 `link_no_clobber`，多文件逐文件链接并在任一目标被占时回滚已链接项。`destination_is_published`/`staging_intact` 供重启裁决。单测 4 例（单文件不覆盖、多文件整组、被占回滚、计划未记录则不链接）。
- [x] T-05 接入 Windows 下载中心
  - owner_stage: work。依赖 T-02–04。改 `src/front/app.at`、`src/front/downloads_store.at` 和 `src/back/`，完成导入、选文件、状态、说明和定位。
  - 证据（2026-12-01）：代理新增 `dc_torrent_import`/`dc_torrent_manifest`/`dc_torrent_select` 与 `dc_task`，`kind=torrent` 时由代理读取路径并自行 base64（`.at` 无 base64 库），并新增 `base64_encode`。前端 `新建下载` 增加 `来源` 三态与 `.torrent` 路径、magnet 输入；清单面板可逐项勾选、默认全选、`开始下载`/`取消`；详情面板增加 BitTorrent 说明区块、`选择文件` 按钮与 `种子文件`/`磁力链接` 站点标签；`等待选择文件` 状态与具名错误文案补齐。`auto build` 前端与生成后端均通过。
- [x] T-06 回归并提交执行证据
  - owner_stage: work。依赖 T-03–05。执行 V-01–05，复跑既有 `tests/test_service.py`、`tests/test_cli.py` 和预构建 `tests/test_dual_track.py`，记录进程、输入、字节证明和计时。
  - 证据（2026-12-01，复审后最终值）：新增 `tests/bt_fixture.py`（自建 tracker + aria2 做种 + 确定性字节）、`tests/test_bittorrent.py`（16 例，71.3 s）、`tests/test_bittorrent_desktop.py`（3 例，15.2 s）。单例计时：V-01 清单与 magnet 8.2 s / 元数据拒绝 1.3 s；V-02 准入 1.4 s / 跨文件 piece 部分选择 8.4 s→4.5 s（关闭等待收紧后）；V-03 暂停续传 5.4 s / 取消 1.4 s / 重启 4.6 s；V-04 单文件已占 8.3 s / 多文件已占 8.7 s / 整选择 8.6 s / 校验 8.3 s——全部 ≤10 s。桌面 V-05：路径导入+选择+定位 5.3 s、magnet 8.6 s、缺失路径 1.9 s。回归：`cargo test --lib` 40/40；`tests/test_service.py` 24/24；`tests/test_cli.py` 12/12；`tests/test_hosting.py` 6/6（并修复其先于本计划的既有失败：health 期望未含 PLAN-007 的 `handoff` 字段）；`tests/test_dual_track.py` 7/7（17.7 s）。
- [x] T-07 复审引擎和发布
  - owner_stage: review。依赖 T-06。复核版本、资源、拒绝/崩溃窗口、旧客户端及 SD-01/02，交 AC-06。
  - 证据（2026-12-01）：一次独立只读复审（另一上下文，未修改文件）+ 自查。逐项核对：输入安全（每个路径分量与 torrent 名均过 Windows 保留名/`..`/反斜杠/尾随点空格/控制字符/大小写冲突检查，v2/hybrid 与 piece 数失配被拒，info hash 取自 info 原始字节切片）；确认前零载荷（清单落在服务数据目录 `meta/`）；进程归属（随机回环端口与密钥、`--stop-with-process`、`Drop` 兜底、禁用 DHT/LPD）；引擎路径只来自运营配置，代理自读 `.torrent` 字节；发布只搬选中文件、不覆盖、多文件回滚；校验独立于引擎；BT 恢复不套用 HTTP 的「目标已存在即失败」；`/api/torrents/*` 映射 `submit`/`get` 且跨主体 403；取消在四种状态都回收自有暂存、清单与计划。
  - 复审发现并修复 F1（blocker 级）：共享 piece 的未选中邻居缺失时，曾以引擎 bitfield 作为该 piece 的证据，理论上可发布被篡改的选中字节。改为从暂存字节重组校验、缺邻居即 `verify_io` 失败，并新增篡改反例 `a_tampered_selection_is_refused_even_when_its_piece_spans_an_absent_file`（`cargo test --lib` 38/38）。修复后重跑 BT 集成 11/11 与桌面 3/3。
  - 第二轮复审（独立只读上下文）确认 F1 后另报 14 项，逐项裁决与处置：
    - F2（magnet 任务可能在元数据未就绪时被调度器拾起后失败）→ 新增 `resolving` 状态与 `begin_torrent_resolve`，调度器只取 `queued`；回归 `test_v03_a_resolving_magnet_is_never_picked_up_by_the_scheduler`。
    - F3（晚到元数据事件复活已取消任务）→ 新增 `fail_if_active`（只在 `queued/resolving/running/verifying` 上生效）；回归 `test_v03_a_magnet_cancel_is_not_undone_by_its_late_metadata`。
    - F4（发布失败即删除已校验暂存）→ 仅 `destination_exists`/`target_taken` 与校验失败时清理，IO/记录失败保留暂存；回归 `test_v04_a_publish_failure_keeps_the_verified_stage_for_retry`。
    - F5（中断的多文件发布留下部分结果）→ 发布计划不再被状态转换清空，恢复时按计划先删除「链接已执行、暂存已消失」的目标再重排；新增调试态故障点 `bt_plan_recorded`/`bt_file_linked`；回归 `test_v04_interrupted_multi_file_publish_is_settled_by_its_plan`（崩溃后重启，要么 3 个文件字节全对，要么 0 个）。
    - F6（queued/paused 取消不清清单；magnet 拉取目录泄漏）→ 取消分支与 `reclaim_if_terminal`/恢复路径统一清理清单、拉取目录、暂存与计划；回归 `test_v03_cancel_from_queued_and_paused_also_reclaims_side_files`。
    - F7（verifying 窗口的取消被忽略）→ 发布前重查 `control.is_canceled()`；F8（verifying 转换用陈旧版本）→ 转换前重读最新 `version`。
    - F10（目标树中的链接可把硬链接引出保存目录）→ `unsafe_ancestor` 预检重解析点/非目录祖先；Windows 的 junction 不是 `is_symlink`，因此按 `FILE_ATTRIBUTE_REPARSE_POINT` 判定，目标根自身是重解析点也拒绝；回归 `a_reparse_point_in_the_target_tree_refuses_the_publication`。
    - F11/F12（随机失败静默为全零密钥、端口回退到固定值）→ 密钥与两个端口都失败即拒绝启动。
    - F13（`COM¹`/`LPT²` 上标设备名未拒绝）→ 与 `lib.rs` 对齐；回归 `superscript_device_names_are_refused_like_lib_rs`。
    - F9（`percent_decode` 可能在多字节字符中间切片 panic）→ 改为按字节解码；回归 `percent_decoding_never_slices_mid_codepoint`。
    - F14（失败任务的暂存永久滞留）→ BitTorrent 失败任务现在可取消（HTTP 语义不变），取消即回收；`retry` 仍保留可复用暂存。
    - 第二轮独立复审因网络超时未能返回报告（非代码问题），改由逐项人工核验：F1–F14 的修复在当前代码中逐条确认成立，并追加两处自查修复与一条 F10 回归。
    - 自查追加（第二轮复审期间发现）：`resolving` 的 magnet 被暂停时原先会等待一个并不存在的 worker 而挂起 → 暂停分支改为直接置 `paused`；`resume` 一个无清单的 BitTorrent 任务会把它排入可调度队列并被当作普通任务启动 → 改为重新进入 `resolving` 并重启元数据获取；`fetch_magnet_metadata` 每次等待后重读任务，暂停/取消即停止。回归 `test_v03_pausing_a_resolving_magnet_returns_at_once_and_keeps_its_state`。终态 BitTorrent 任务在恢复时也清空 `bt_publish_plan`，避免陈旧计划残留。
    - 未采纳：F15（代理按用户给的路径读取 ≤1 MiB 文件）是既定设计（服务不打开客户端路径），且只有能解析为 torrent 的字节才会回显，风险已记录在案。
  - 复审后的完整回归：`cargo test --lib` 41/41；`test_bittorrent` 17/17（整套 71–83 s；逐例复测 1.3–8.5 s，最长 `test_v03_pausing_a_resolving_magnet_returns_at_once_and_keeps_its_state` 8.5 s，全部 ≤10 s）；`test_bittorrent_desktop` 3/3（15.7 s）；`test_service` 24/24；`test_cli` 12/12；`test_hosting` 6/6；`test_dual_track` 7/7（19.8 s）；无残留 `aria2c`/`downloads-service` 进程。
  - 发布材料（AC-07 前置）：`scripts/release.py` 支持 `--bt-engine/--bt-engine-extra`，把 `aria2c.exe` 与 `COPYING` 打入 `engine/`、逐文件哈希并写入 `torrent_engine` 回执；`verify` 校验材料存在且都在哈希清单内，并以托管模式带 `DOWNLOADS_BT_ENGINE` 拉起、核对 health 真的声明 `bittorrent`。实测生成 `auto-get-0.1.0+a0925c2`（30 件）并通过独立 `verify`，引擎摘要 `be2099c2…` 与 T-01 直采一致。宿主 launcher 需按 `hosted_env.bt_engine` 投递该路径（属 T-08/组合树的落地项）。
- [x] T-08 合入规范并归档
  - owner_stage: merge。依赖 T-07。核对组合发布件和分发材料，合入已审规范，更新路线图并归档，交 AC-07。
  - 证据（2026-12-01）：SD-01 写入 [downloads-service 规范](../specs/downloads-service.md) §1/§2/§5.1（v0.6，BitTorrent 能力、准入、引擎生命周期、恢复、多文件发布、接口与错误码）；SD-02 写入 [下载中心与 FeaturePack 规范](../specs/download-center-and-featurepack.md)（v0.5，`来源` 三态、清单选择面板、做种说明、站点标签、定位语义、代理入口与引擎分发）。路线图 BitTorrent 首版行指向本计划。分发材料随 `pack --bt-engine` 打包并由 `verify` 复核；组合树 pin 属 AutoOS 装配项，不在本仓。

## 9. 复审记录

- 2026-12-01 · stage new · PLAN-008 r1 · outcome pass · 已检查当前服务、旧库和发布模块、GET-007 联合验收状态、官方引擎文档。next work T-01。验证方案待执行。
- 2026-12-01 · stage work · PLAN-008 r1 · outcome pass · worktree `D:/autostack/auto-get`（独立 clone，`main`，遵循 AutoOS AGENTS §2.1）· base_commit `794b345` · code_commit 见本次提交 · dependency_revisions: auto-lang `9ff9c8078`（只读）· task_ids T-01–T-06 · evidence: §8 各任务行、§6 测试表、`D:/autostack/plan-artifacts/plan-008/t01/`（引擎 zip/可执行摘要、`fixture/` 七个探针脚本与其 sha256、`trace.log`）· blockers: 无 · next_responsible_role: review。
  - 修复记录（本轮发现并修正的缺陷）：① 多文件发布目标误用保存根（首版把 `managed_target` 当文件）→ 改为 `destination_in(dir, meta)` 并新增 `set_torrent_target` 供 magnet 取得清单后改写；② 取消/等待选择遗留 `.auto-get-<id>` 暂存 → 三条取消路径与 `run_task` 收尾都回收任务自有暂存、清单与计划；③ 导入在用户保存目录写清单 → 清单移入服务数据目录 `meta/<task_id>.torrent`，确认前保存目录零写入；④ 引擎 `aria2.shutdown` 耗时约 4 s 使 pause 用例达 13 s → 300 ms 宽限后强制结束；⑤ 多文件子路径已被占用时未整体拒绝 → 发布前预检并回滚；⑥ 共享 piece 的未选中邻居不在暂存时曾以引擎 bitfield 作为证据（可能发布被篡改的选中字节）→ 改为 fail-closed，并以 `src/bt_publish.rs` 的篡改反例固化（`a_tampered_selection_is_refused_even_when_its_piece_spans_an_absent_file`）。
  - 未被本轮覆盖（交由 review/merge 与后续计划）：做种设置（路线图单独立项）、BT v2/hybrid、HLS/DASH、CLI 与其他 App 的 BT 入口；发布件尚未携带引擎分发材料（T-08/AC-07 复核项）。

## 10. 待澄清事项

- T-01 先冻结 Windows 可交付引擎、资源上下限及多文件发布原语。引擎生命周期、暂存隔离和崩溃恢复需有真实探针证据才可开始依赖实现。若能力不足，在该任务中记录缺口与可复验的替代方案。
