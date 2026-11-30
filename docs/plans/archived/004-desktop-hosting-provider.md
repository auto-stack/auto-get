---
plan_id: PLAN-004
status: archived
feature_name: AutoGet 桌面托管与发布件
author: [Codex]
created_at: 2026-11-28
updated_at: 2026-11-30
plan_revision: 2
current_step: 6
total_steps: 6
depends_on: [PLAN-003, "auto-ui/PLAN-133"]
supersedes_spec_components: [docs/specs/downloads-service.md, docs/specs/download-center-and-featurepack.md]
new_spec_components: []
touched_goals: []
---

# PLAN-004 · AutoGet 桌面托管与发布件

## 0. 变更摘要

把 PLAN-003 的独立开发运行链准备成 AutoOS 可托管的产品。AutoGet 交付服务启动配置、可隔离运行的代理和稳定发布件。[AutoOS PLAN-082](../../../../auto-os/docs/plans/082-auto-get-explorer-desktop-integration.md)负责注册和 Explorer 联合验收。

## 1. 目标

- 由桌面宿主按明确的端口、数据目录和 policy 启动 `downloads-service`，仍以 `downloads.fpack/1` 检活。
- 下载中心后端在独立进程中消费受管地址和自己的凭据，真实完成列表、提交、控制和打开完成文件目录。
- 交付可追溯、名称稳定的 Windows 服务与对应桌面产物。保持现有 CLI、独立动态端口入口、已存任务及 FeaturePack 兼容。

## 2. 架构方案

桌面启动链 → 受管下载服务 → SQLite 与目标目录；AutoGet 窗口 → 独立代理 → 已核验服务。窗口 proxy 路径是 `/api/dc/*`，服务路径是 `/api/*`，各用独立端口。权限沿 PLAN-003 的 `operations`、`global_operations` 与目录 scope。Explorer 的生产凭据投递归宿主计划。

拟使用 `D:/autostack/.wt/get-004/auto-get`、`codex/get-004-dev`，同组真实依赖检出，无文件系统链接。AutoGet 产品实现先交付，AutoOS 组合检出随后钉版本。

## 3. 技术栈

Rust/Tokio/SQLite 服务复用 `src/bin/downloads_service.rs`；Auto `.at` 后端复用 `src/back/api.at`、`src/back/db.at`；`pac.at` 用于桌面启动元数据。独立进程 VM 代理为有运行证据的候选，T-01 从生产桌面启动器核实可发布形式。普通验证采用 dev 产物，正式发布另记录精确产物和 SHA。

## 4. 需求分析与背景调查

| 依据 | 观察 |
|---|---|
| [PLAN-003](003-download-center-featurepack.md) / 本地 AutoGet `5c15cee` | 双轨窗口、验证宿主及权限交付均已归档。独立测试用进程环境、VM 服务和 dev 产物 |
| [downloads_service.rs](../../../src/bin/downloads_service.rs)、[run_standalone.py](../../../scripts/run_standalone.py) | 已有 `--data-dir`、`--policy`、`--bind`、`--port-file`，绑定默认动态。本体缺托管 env 入口 |
| [pac.at](../../../pac.at)、[db.at](../../../src/back/db.at) | 前后端 17830/17831 与 AutoOS 的音乐播放器冲突；代理缺省地址 17839 是数据库应用端口 |
| [下载中心与 FeaturePack 规范](../../specs/download-center-and-featurepack.md) | 已复现当前 Rust API 后端同步 HTTP 进入 Tokio 会 panic，且缺 `process` 导出。现有双轨依靠独立 VM 后端进程 |
| [AutoUI 宿主契约](../../../../auto-ui/docs/specs/runtime/featurepack-daemon-hosting.md) | 宿主通过 spawn env 传端口和配置，按 daemon 健康版本识别服务，凭据随目标后端子进程投递 |

本轮授权为规划，交付后由 `/goal` 继续执行。组合 pin 使用完成审查、能从正确产品远端取得的提交：交付提交 `a37d90e` 已随 `main` 推送至 `origin/main`（`1421e7d..3a36d07`）。

- 2026-11-30 · `/goal finish plan 004` 授权按 `/auto-plan-goal` 端到端交付 PLAN-004（work、review、bounded repair、merge，限于 `auto-get` 仓）。工作树 `D:/autostack/.wt/get-004/auto-get` @ `codex/get-004-dev`，基线 `5c15cee`；同组只读依赖 auto-lang `8a61741ae`、auto-ui `882df947`、auto-web `5d97406`、auto-down `456c86a`。工具链为主检出开发构建：`auto.exe` sha256 `eddb2cce…`（2026-11-19）；桌面代理重验使用 AutoUI PLAN-133 工作树 `D:/autostack/.wt/ui-133/auto-ui` @ `ee53ee6e`（reviewed）的 `auto-ui-tool.exe`（sha256 `230dd1f9…`，`--features ace-vue`）。

## 5. 详细设计

- 托管模式由显式配置进入，服务读取宿主给定的端口、数据根和 policy 路径，限定 loopback。明确缺项和无效配置的拒绝语义，验证宿主实例身份所使用的数据根与服务实际 SQLite/锁目录相同。保留独立 CLI 参数及随机端口模式。具体 env 键与路径展开在 T-01 固定，并同步 OS 082。
- 下载中心代理按可信启动配置取地址和凭据。托管优先消费 `AUTO_GET_DAEMON` 或 T-01 验实的等价生产键，独立入口保留显式 `DOWNLOADS_SERVICE_URL`。缺少有效地址时返回具名不可用；移除 17839 隐式回退。凭据只进入代理后端，核对工作数据和目标目录可控。
- 更新经 OS 分配的前端和 proxy 端口。候选 17852/17853/17854 分别用于前端、proxy、daemon，当前 manifest 未见占用，T-01 同步重查及确认。正式标记 `pac.at` 的 daemon 依赖、后端启动方式和安装布局应由组合首个真实启动验证。
- 在生产候选路径重验孤立代理的 HTTP 访问与打开任务实际目录，保持 Vue/VM 应用行为。若桌面现有入口无法启动隔离后端，从 T-01 产出复现、影响和框架 owner，转前置计划；开发手工起进程不能计为桌面验收。
- 发布命令显式生成稳定 `downloads-service.exe` 和启动器需要的产物，回执含源码、依赖、产物 SHA、健康版本与预期相对路径。发布含版本路径和失败诊断，目标机无需现场编译。

| delta_id | 动作 | 目标 | 验收 |
|---|---|---|---|
| SD-01 | modify | `docs/specs/downloads-service.md` | 固化托管 env、loopback、配置拒绝和独立启动兼容（AC-01） |
| SD-02 | modify | `docs/specs/download-center-and-featurepack.md` | 固化发布件、代理入口、公开配置和凭据边界（AC-02–03） |

## 6. 测试设计

预先构建，测试体只调用真实预编译产物。下列用例待实施。

| 用例 | 入口与判定 |
|---|---|
| C-01 | 仅用约定托管 env 启动，指定 loopback 端口与数据目录，健康版本匹配，错误/非 loopback 配置亮明诊断，现有 CLI 参数启动仍通 |
| C-02 | 从拟交付生产后端入口运行真实代理，收据命中同一服务，scope 正确，打开完成目录走真实入口。错端点/缺凭据不得发送带凭据请求或落盘 |
| C-03 | 重启服务后既有库可读，任务 ID 与最终文件字节一致。错配置不回退到 17839，新端口不改变 003 功能 |
| C-04 | 构建回执能独立核对产物身份、路径与健康版本。重跑 CLI、服务和双轨既有套件 |

## 7. 验收标准

| ID | owner_stage | 可观察结果 |
|---|---|---|
| AC-01 | work | 真实托管和独立两种服务入口通过 C-01、C-03，健康版本、目标端口和数据根均匹配 |
| AC-02 | work | 代理来自可交付的隔离进程入口，通过 C-02。前端与代理诊断中无凭据 |
| AC-03 | work | 稳定发布件、回执与回归通过 C-04，可供 OS 082 组合 |
| AC-04 | review | 独立复核实现、生产入口证据、保留兼容和 SD-01–02 |
| AC-05 | merge | 沉淀规范和版本，提供可获取的交付 SHA 给 OS 082 |

## 8. 执行步骤

有原生 TODO 工具时先登记下列任务。

- [x] T-01 复现托管入口并核定配置
  - owner_stage: work。真实桌面启动器 `auto run --desktop`（隔离 `AUTO_OS_ROOT`/`AUTO_DESKTOP_APPS` 单应用清单），脚本与回执在 `D:/autostack/plan-artifacts/plan-004/t01/`（`probe_desktop*.py`、`desktop-*-receipt.json`）。
    - 生产链：AutoOS `scripts/desktop.ps1` → `auto run --desktop` → `DesktopBackends::start`。端口 17852/17853/17854 在 `apps.manifest` 未占用、无监听。
    - 服务托管入口成立：声明 daemon 后启动器按路径、仅凭 env 拉起 `downloads-service.exe`，7.773s 内 17854 返回 `downloads.fpack/1`，`service.lock`/`tasks.db` 落在声明数据根（desktop-7；desktop-10 为 4.844s）。
    - 主干工具（`ccdd96b8…`）下隔离代理不成立：`api: "rust"` 生成后端 E0423（`http.post_json` 原样发射）/E0433（`a2r_std::process`）/E0308（`try/catch` 降级），启动器中止（desktop-5/7）；`api: "vm"` 为进程内会话，无 daemon ensure、无宿主 env，返回 `service_unconfigured`（desktop-8）。→ 转前置 AutoUI PLAN-133（r2 记录）。
    - 桌面嵌入要求应用已有 `gen/front/vue/src/lib/api.ts`，否则被跳过（desktop-1）；生成后端构建要求 producer 组 `{auto-lang, auto-ui, auto-web, auto-down}` 同组一致（desktop-3/4）。
    - 固定 env：服务 `DOWNLOADS_HOSTED=1`、`DOWNLOADS_SERVICE_PORT`（`env_port`）、`DOWNLOADS_DATA_DIR`、`DOWNLOADS_POLICY`（`daemon.env` 字面值，服务展开 `%VAR%`/`$VAR`/`${VAR}`）；代理 `AUTO_GET_DAEMON`、`DOWNLOADS_FP_CRED`、`DOWNLOADS_TARGET_DIR`。
- [x] T-02 实现服务托管配置
  - owner_stage: work。`9337f50`：新增 `src/hosting.rs`、`policy::validate_policy_file`，接线 `src/bin/downloads_service.rs`。`cargo fmt --check` 通过；`cargo test --locked` 12/12（新增 5 例）；C-01、C-03 见 T-04。
- [x] T-03 接通可发布代理与桌面产物
  - owner_stage: work。`9337f50` + `05113b4`：`pac.at` 端口 17852/17853、`daemon: "auto-get"`、`api: "vm"` + `back_process: "managed"`（PLAN-133 声明）；`src/back/db.at` 与 `verify-host/src/back/db.at` 优先 `AUTO_GET_DAEMON`、移除 17839 回退、带凭据请求前核验 `downloads.fpack/1`（`service_mismatch`/`service_address_invalid`/`service_unconfigured`）；`scripts/release.py`（build/pack/verify）。
  - 生产路径 C-02（desktop-10，AutoUI `ee53ee6e`）：`desktop-backends.json` 行 `"process": "managed"`、`"daemon": "auto-get"`；代理为独立进程 `auto-ui-tool.exe --internal-vm-http-server …\srcackpi.at`（PID 53380，父进程为桌面工具 29384），`/__auto/health/ready` 200 且 `bound = 127.0.0.1:17853`；路由 `target http://127.0.0.1:17853`、`strip: true`，两个路由文件均不含凭据值；经代理 `/api/dc/health` 返回 daemon 健康，`/api/dc/snapshot` 返回全局 sources/list，`/api/dc/submit` 创建的任务在 daemon `/api/list` 以 `auto-get-center` 主体、同一 `task_id` 出现。
- [x] T-04 验证并交接真实产物
  - owner_stage: work。实现提交 `9337f50`、`05113b4`（树干净）。`tests/test_hosting.py` 6/6；既有套件 `test_cli.py` 7/7、`test_service.py` 8/8、`test_dual_track.py` 4/4。`release.py build --profile release` 115.6s 产出 `auto-get-0.1.0+5c15cee`（`downloads-service.exe` sha256 `ed32617c…`，基于提交前树），独立 `verify` 通过。耗时表见 §9。交 T-05。
- [x] T-05 独立复审
  - owner_stage: review。独立复审子代理在 `05113b4` 上复核 AC-01–04 与 SD-01/02，结论 pass（8 项非阻断发现，见 §9）。
- [x] T-06 沉淀规范与版本交接
  - owner_stage: merge。`a37d90e` 落两份规范（v0.3/v0.2）；`--ff-only` 合入 main；归档本计划；工作树与暂存区清理完毕。AC-05。

## 9. 复审记录

- 2026-11-28 · stage new · PLAN-004 r1 · pass · next work T-01。运行证据待实施，产品仓交付是 OS 082 的装配前置。
- 2026-11-30 · 依赖交接 · PLAN-004 r2 · outcome blocked（AC-02）· next [AutoUI PLAN-133](../../../../auto-ui/docs/plans/archived/133-managed-vm-backend-process.md)。T-01 的真实桌面 Rust 路线中，daemon 返回 `downloads.fpack/1`，生成后端报 E0308、E0423、E0433，未产出可用代理。VM 路线进入进程内 session，HTTP 200 的业务体为 `service_unconfigured`，未启动独立后端。回执位于 `D:/autostack/plan-artifacts/plan-004/t01`，`desktop-7-receipt.json` SHA256 `d0858d9094ca35589eed6ecb6fa3ccf5d7f4efabe65158973aa7d38d90b9ee6c`，`desktop-8-receipt.json` SHA256 `46893ce4890a4f5475737c5f3d98cad0a1fafcdb668cdca56529d2f624496dce`。独立运行及托管服务的证据 `test-hosting-3.log` 记录 6/6，与桌面验收分别计。原 `codex/get-004-dev` 的产品 WIP 保留，任务和验收未置完成。

- 2026-11-30 · `stage: work | plan_id: PLAN-004 | plan_revision: r2 | outcome: pass | worktree_path: D:/autostack/.wt/get-004/auto-get | branch: codex/get-004-dev | base_commit: 5c15cee | code_commit: 05113b4 | dependency_revisions: auto-lang=8a61741ae, auto-ui=882df947, auto-web=5d97406, auto-down=456c86a; 桌面代理依赖 AutoUI PLAN-133 `ee53ee6e`（reviewed，未合入主干） | task_ids: T-01,T-02,T-03,T-04 | evidence: 见 §8 与 `D:/autostack/plan-artifacts/plan-004/t01/` | blockers: 无实现阻塞；merge 前置 = PLAN-133 合入 | next_responsible_role: review`

| Test module / actual scope | Result | Preparation/build | Tests | Total wall time |
|---|---|---|---|---|
| `cargo fmt --check` | pass | — | <0.2s | <0.2s |
| `cargo test --locked` (`download_core`) | 12/12 | 增量 <5s | 0.12–0.45s | <5s |
| `tests/test_hosting.py`（含 `pac.at` 声明后复跑） | 6/6 | dev 产物 + `auto build` 预生成 | 12.5s / 15.8s | 同左 |
| `tests/test_cli.py` | 7/7 | reused | 0.538s | 0.814s |
| `tests/test_service.py` | 8/8 | reused | 2.711s | 2.898s |
| `tests/test_dual_track.py`（主检出工具） | 4/4 | reused | 12.150s / 10.923s | 16.5s / — |
| `tests/test_dual_track.py`（PLAN-133 工具） | 首轮 3/4（C-03 等待 `gated.bin` 超时 12.431s），随后两轮完整复跑 4/4（10.232s 等） | reused | — | — |
| `scripts/release.py build --profile release` | pass（显式发布构建，非日常验证） | cargo release 115.6s | — | 116.5s |
| 真实桌面 `auto run --desktop`（desktop-10） | daemon 4.844s、受管代理 5.449s 就绪 | — | — | — |

| New case ID | Behavior & oracle | Profile | Elapsed (s) | ≤10s gate |
|---|---|---|---|---|
| `test_c01_hosted_env_only_entry_named_rejections_and_standalone_entry` | env-only 启动绑定声明端口、SQLite/lock 在数据根；9 种具名拒绝 + CLI `--bind 0.0.0.0` 退出 2 且无副作用；`%VAR%` 展开；独立 CLI 不变 | dev | 1.602 / 1.656 | Pass |
| `test_c02_proxy_managed_address_hits_same_service_with_scope_and_open_dir` | 仅 `AUTO_GET_DAEMON` 的代理命中同一托管服务；提交落地；snapshot scope；`open_dir` 返回真实 `managed_target` | dev | 1.186 / 1.279 | Pass |
| `test_c02_proxy_wrong_endpoint_or_address_sends_no_credential` | 异构监听者只收到无凭据的 `/api/health`；非 loopback/非法地址拒绝；零写入 | dev | 1.607 / 1.706 | Pass |
| `test_c02_proxy_unconfigured_or_missing_credential_is_named_without_fallback` | 无地址 → `service_unconfigured`、17839 哨兵零请求；缺凭据 → `missing_credential`、无任务 | dev | 1.641 / 1.749 | Pass |
| `test_c03_hosted_restart_keeps_task_ids_and_file_bytes` | 同端口同数据根重启后任务 ID、目标与 SHA-256 一致；错误配置被拒不监听 | dev | 1.957 / 2.070 | Pass |
| `test_c04_release_receipt_verifies_identity_paths_and_health_version` | 回执绑定二进制/源码哈希、路径、端口；verify 通过并对篡改、多余、缺失文件失败；具名打包诊断 | dev | 4.536 / 7.341 | Pass |
| `hosting::tests::*`（5 例） | 托管配置解析、具名拒绝、变量展开、仅显式进入 | dev | <0.14 | Pass |

- `stage: goal | plan_id: PLAN-004 | plan_revision: r2 | round: 1 | from: executing | to: review | status: execution_done | outcome: pass | worktree: D:/autostack/.wt/get-004/auto-get | commit: 05113b4 | next: review`
- `stage: goal | plan_id: PLAN-004 | plan_revision: r2 | round: 2 | from: review | to: merge | status: reviewed | outcome: pass | worktree: D:/autostack/.wt/get-004/auto-get | commit: 05113b4 | next: merge`

- `stage: review | review_scope: final | reviewer_identity: 独立复审子代理（与实现不同上下文；只读代码、复跑套件与反例探测，未改源码） | plan_id: PLAN-004 | plan_revision: r2 | outcome: pass | worktree_path: D:/autostack/.wt/get-004/auto-get | branch: codex/get-004-dev | reviewed_commit: 05113b44077c98b18b4d574cd02e770b14b54dbd | base_commit: 5c15cee | dependency_revisions: auto-lang=8a61741ae, auto-ui=882df947（实现基线）；生产代理依赖 AutoUI PLAN-133，复审时已合入 auto-ui master `9e6ef8e1` | spec_inputs: modify docs/specs/downloads-service.md（SD-01）、docs/specs/download-center-and-featurepack.md（SD-02） | acceptance_results: AC-01=pass, AC-02=pass（含 F-04 边界）, AC-03=pass（含 F-01–03/05–06）, AC-04=pass（本次复审） | pending_closeout_gates: 见 §10 | findings: F-01 verify 按文件名豁免 `release-manifest.json`，子目录同名文件漏检（`release.py:224`）；F-02 `--app` 缺 `pac.at` 时 pack 崩溃并留下半成品；F-03 `--version` 可路径穿越；F-04 服务网关无认证、为子串匹配（仿冒监听者可收凭据，设计级，转 OS 082/后续计划并写入 SD-02）；F-05 回执自身无锚（需带外发布回执哈希）；F-06 回执依赖身份只记 auto-lang，T-04 发布件基于脏树；F-07 托管配置残留宽松（`+65535`/`017854` 可解析；数据根为文件或含尾空格时退出 1 而非具名 2）；F-08 既有 `test_dual_track` Vue C-01 竞态（5 跑 2 败，非本计划引入）；F-09 C-04 8.845s 逼近上限、`--allow-dirty` 分支未测、`start_vm_proxy` 超时不回收。全部非阻断 | evidence: 复审 scratch `D:/autostack/plan-artifacts/plan-004/review/`；模块耗时 test_cli 1.3s、test_service 2.6s、test_hosting 13.2/14.1/18.5s、test_dual_track 15.3/6.6/14.2/14.2s、pack 1.3s、verify 0.9s；新用例 3 轮区间 c01 1.67–2.92s、c02a 1.15–1.24s、c02b 1.68–1.74s、c02c 1.70–1.79s、c03 1.92–2.03s、c04 4.57–8.85s | next: merge`

- `stage: merge | key: PLAN-004:r2 | outcome: pass | prepared: reviewed 05113b4 rebased onto main 710d52e; delivery commit a37d90e（rebased 07c4205←9337f50、38fe288←05113b4，`git range-diff` 等价；`a37d90e` 仅两份规范 SD-01/SD-02）; targets docs/specs/downloads-service.md（v0.3）、docs/specs/download-center-and-featurepack.md（v0.2） | landed: main --ff-only to a37d90e145c77fe2bc85a3dc5a58a30dd63d6635; smoke_main=pass（cargo test 12/12 0.07s；test_cli 7/7；test_service 8/8；test_hosting 6/6 14.989s，含补生成 API client 的就绪前置） | canonical_verified: docs/specs/downloads-service.md blob SHA256 0387ef900005532c1f644afaf7f052437bf0f20ccbe9d68abaec2c3e36870352；docs/specs/download-center-and-featurepack.md blob SHA256 1c04572ac69cb80c382ed2bc67ca5d35618542902d15e6d7871894002350f68a（按提交内 blob，LF 归一） | release: `D:/autostack/plan-artifacts/plan-004/merge/release/auto-get-0.1.0+a37d90e`（干净树，22 产物，verify pass，健康 `downloads.fpack/1`）；`release-manifest.json` SHA256 67f39c7323ca893f…；`downloads-service.exe` a3175ed8f69b9fe8…；`auto-get.exe` 30a90217f33b5754…；工具提交 auto-ui `9e6ef8e1`、auto-web `5d97406`、auto-down `456c86a`、auto-man `30891a5`（auto.exe sha256 eddb2cce…、auto-ui-tool sha256 cdd96b86…） | archived: docs/plans/archived/004-desktop-hosting-provider.md completion_kind=delivered | cleaned: 见下一条 | deployment_observation: target/debug 与 target/release 均为开发/发布构建；生产桌面安装与 AutoOS 组合部署归 OS 082`
- `stage: merge | key: PLAN-004:r2 | cleaned: wt-guard clean on D:/autostack/.wt/get-004/auto-get（移除 pnpm 在 gen/ 下的 junction 与 verify-host/deps/downloadsfp 后）及四份依赖工作树；auto-get 工作树与分支 codex/get-004-dev 删除，依赖工作树 auto-lang/auto-ui/auto-web/auto-down 删除；组目录 D:/autostack/.wt/get-004 已移除；D:/autostack/plan-artifacts/plan-004/ 已删除（含 t01/review/merge 与 release 中间产物；文件数统计因清点脚本转义失败未取到）并刷新注册表（归档计划 blob 哈希见保留注册表） | follow_ups: F-01 verify 子目录同名豁免、F-02 --app 缺 pac.at 诊断、F-03 --version 字符校验、F-05 回执带外哈希（本次已记录回执 SHA-256）、F-06 回执依赖身份补 auto-ui/auto-web/auto-down/auto、F-08 既有 test_dual_track Vue C-01 等待竞态、F-09 C-04 余量收紧与 --allow-dirty 分支补测；owner=AutoGet 后续维护`

- `stage: goal | plan_id: PLAN-004 | plan_revision: r2 | round: 3 | from: merge | to: done | status: archived | outcome: pass | worktree: D:/autostack/auto-get | commit: c0d02c5 | next: done`

## 10. 待澄清事项

- **已完成的合并门**：① AutoUI PLAN-133 已合入 master `9e6ef8e1` 并归档，合并时把 §4/T-03 的 `ee53ee6e` 引用更新为主干 SHA，OS 082 pin 取主干；② 从合并提交、干净树重出发布件并记录回执 SHA-256 与 auto-ui/auto-web/auto-down/auto 工具提交；③ 写入 SD-01/SD-02，含 F-04（网关无认证、子串匹配的仿冒边界）与 F-07（托管配置残留宽松）的如实表述，daemon 认证转 OS 082/后续计划；④ 合并提交上重跑回归，`test_dual_track` 要求完整 4/4，F-08 竞态单独跟踪；⑤ F-01–F-03、F-05–F-06、F-09 记为合并后跟进项，F-05 以带外回执哈希缓解；⑥ AC-05 归档并发布交付 SHA。
- 交付可用性（已推送）：2026-11-30 执行 `git push origin main`，`1421e7d..3a36d07  main -> main`；`origin/main` tip = `3a36d076d94c7d6f928bd8a0f5ee95daa3ee99b4`。远端可取性核验：`git branch -r --contains a37d90e` = `origin/main`；全新 bare clone `git@github.com:auto-stack/auto-get.git` 中 `cat-file -e a37d90e^{commit}` 通过，`a37d90e:docs/specs/downloads-service.md` blob SHA256 `0387ef90…`、`downloads-center-and-featurepack.md` blob SHA256 `1c04572a…`，与 §9 记录一致。OS 082 可直接 pin `a37d90e`。
- 发布件字节随 plan-artifacts 删除，可由交付提交重建：`python scripts/release.py build --profile release --skip-app-gen`（需已 `auto build` 生成 API client；工具提交见 §9）。
- `stage: merge | key: PLAN-004:r2 | pushed: origin/main 1421e7d..3a36d07（含交付 a37d90e 与归档/清理回执）；fresh-clone 核验 commit 与两份规范 blob 哈希可取（0387ef90… / 1c04572a…）`
- 生产路径打开目录只验到入口可达（未知任务 404 透传）；真实 `explorer.exe` 定位由 OS 082 联合验收复验。
- 既有事实：`verify-host/pac.at` 仍为 `api: "rust"` 且端口 17832/17833 与照片应用重叠，属测试宿主，本计划未改。三个端口及路径与 OS 082 一起冻结。
