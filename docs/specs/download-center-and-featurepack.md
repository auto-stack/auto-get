# AutoGet 独立下载中心与紧凑 FeaturePack 规范

Status: v0.4 active; delivered by [PLAN-003](../plans/archived/003-download-center-featurepack.md) (`d2e9dfd8322ee3668aa112578dc5af1e0f89e01a`, AutoLang `8a61741ae`, AutoUI `882df947`, AutoWeb `5d97406`, AutoMan `30891a5`), updated by [PLAN-004](../plans/archived/004-desktop-hosting-provider.md) (desktop hosting and release artifacts; requires AutoUI PLAN-133 managed VM backend process, auto-ui `9e6ef8e1`) and [PLAN-006](../plans/archived/006-http-single-file-parallel-ranges.md) (optional whole-file checksum input, checksum state and failure display), extended by [PLAN-007](../plans/007-browser-download-handoff.md) (browser handoff intents stay invisible until confirmed).

## 1. 独立下载中心（AutoGet）

- **项目入口**：[pac.at](../../pac.at)（`name: "auto-get"`, `accent: "indigo"`, `theme: "light"`, `front_port: 17852`, `back_port: 17853`, `api: "vm"`, `back_process: "managed"`, `daemon: "auto-get"`）、前端 [app.at](../../src/front/app.at) 与状态库 [downloads_store.at](../../src/front/downloads_store.at)、后端代理 [api.at](../../src/back/api.at) / [db.at](../../src/back/db.at)。
- **桌面启动形态（PLAN-004）**：端口由 OS 分配（前端 17852、代理 17853、daemon 建议 17854，实际以 `apps.manifest` 为准）；`back_process: "managed"` 需要 AutoUI PLAN-133 合同：代理作为受管独立 VM 进程启动，宿主把 `AUTO_GET_DAEMON=<url>`、`host.env` 字面量与受管凭据逐键投递到该子进程环境（继承的同名键先剔除）。桌面嵌入本应用前必须已存在 `gen/front/vue/src/lib/api.ts`（生成过程产物，发布件携带）。
- **界面与筛选契约**：
  - 左侧应用栏固定「全部应用」（`all`）与「AutoGet」（`auto-get`），并按 `/api/sources` 全集动态展示其他存在可见任务记录的来源 App（保留已完成/失败历史入口，未知 `source_app_id` 回退显示原 ID）。
  - 顶部栏展示当前来源名称、关键词搜索框（`搜索任务`）、`+ 新建下载` 表单（同一新建意图重试保留 `request_id`，提交成功后清空）以及状态标签（`全部`、`下载中`、`排队中`、`已暂停`、`已完成`、`失败`）。切换来源 App 保留当前状态筛选；任一筛选条件变更重置游标并递增 `view_epoch`。
  - **可选校验（PLAN-006）**：`+ 新建下载` 面板第二行是 `校验` 切换（`不校验` / `CRC32` / `SHA-256`，同一时刻只有一个生效，缺省 `不校验`；再点一次已选算法即回到 `不校验`）和仅在选择算法后出现的 `校验值（十六进制）` 输入框。校验值由用户明确输入，界面不推测、不预填；提交成功后与链接、文件名一并清空。缺省 `不校验` 的提交走原有三参代理入口。
  - **任务详情（PLAN-006 增量）**：任务带预期校验时，详情面板在 `剩余时间` 之下增加一行 `校验`，显示 `CRC32 <值>` 或 `SHA-256 <值>`（服务规范化后的小写值）。失败任务的错误行显示固定中文提示并保留稳定错误码：`校验不匹配，文件未发布（checksum_mismatch）`、`目标文件已存在，未覆盖（destination_exists）`、`磁盘空间不足（insufficient_space）`；其他错误码原样显示。`FpTaskView` 及紧凑 FeaturePack 导出不变。
  - **周期刷新（PLAN-006 修正）**：队列与详情由 `interval`（1000 ms）驱动的 `Tick` 周期刷新，任务从下载中到已完成 / 失败的状态变化在界面同步可见。此前 `app.at` 里一个未被引用的 `running` 模型变量使 Vue 产物只在它变化时才启动定时器，界面因此停留在首次快照；该变量已移除。
  - **浏览器交接任务（PLAN-007）**：AutoScape 等浏览器宿主准备的交接意图（`/api/handoff/*`，见 [downloads-service 规范](downloads-service.md) §4）不是任务，在用户确认前不进入下载中心、来源列表、全局窗口或 FeaturePack。确认后服务创建唯一任务，其 `source_app_id` 取自 policy（AutoScape 为 `autoscape`），`request_id` 为 `handoff:<handoff_id>`；它从创建起就是普通任务：下载中心按现有来源筛选与详情展示同一 `task_id`，全局窗口与紧凑 FeaturePack 的既有视图不变，无需新增界面或组件。浏览器仍在传输的候选不属于下载中心，也不在此显示。
  - 中央队列复用 `FpDownloadList`（`compact: false`），右侧「任务详情」展示进度、已写/总量、来源应用、下载站点、保存位置、基于连续有效快照计算的剩余时间（暂停/断连/未知总量时显示 `未知`）、具名错误与可用操作（暂停、继续、取消、重试、打开目录）。
  - 迟到或旧版本快照受 `view_epoch` 与 `task.version` 守卫，绝不覆盖更新视图或回退状态；服务不可用时展示具名重连提示（「重新连接」）。

## 2. 紧凑 FeaturePack（`downloadsfp` / `downloads-fpack`）

- **包定义**：[src/front/components/pac.at](../../src/front/components/pac.at)（`name: "downloadsfp"`）与 [package.at](../../src/front/components/package.at)（`namespace: "downloads"`）。外部宿主通过 `dep downloadsfp { path: "<auto-get>/src/front/components" }` 构建时路径导入。
- **导出组件与类型**：
  - `FpDownloadButton(label: str, disabled: bool, on_submit: msg)`
  - `FpDownloadProgress(state: str, progress_pct: int, indeterminate: bool, bytes_label: str, speed_label: str)`
  - `FpDownloadList(items: []FpTaskView, selected_id: str, loading: bool, error_msg: str, empty_msg: str, compact: bool, show_source: bool, on_select: msg, on_action: msg, on_retry_connect: msg)`
  - `FpTaskView` 为扁平展示快照结构，组件零网络调用、零凭据持有。

## 3. 代理凭据边界与独立启动

- **独立服务启动**：[scripts/run_standalone.py](../../scripts/run_standalone.py) 封装 `downloads-service.exe` 启动（`--data-dir`、`--policy`、`--bind`、`--port-file`）与 `GET /api/health`（`downloads.fpack/1`）就绪门。托管启动契约见 [downloads-service 规范](downloads-service.md) §1。
- **代理地址与核验（PLAN-004）**：地址只取可信启动配置——先 `AUTO_GET_DAEMON`，再显式 `DOWNLOADS_SERVICE_URL`；无隐式回退（17839 回退已移除）。地址须匹配 `http://127.0.0.1:<digits>`。每次带凭据的调用前先发无凭据的 `POST /api/health` 核验 `"interface":"downloads.fpack/1"`，核验不通过即返回具名错误且不发送带凭据请求。具名错误：`service_unconfigured`、`service_address_invalid`、`service_mismatch`、`service_unreachable`、`missing_credential`。前端只显示固定中文提示，不回显地址或凭据。
- **可选校验的代理入口（PLAN-006）**：新增 `POST /api/dc/submit_checked`，参数 `request_id`、`url`、`filename`、`checksum_algorithm`、`checksum_value`；原三参 `POST /api/dc/submit` 逐字不变，已接入的 Explorer 与 FeaturePack 不受影响。代理先做输入校验——算法名大小写不敏感、仅接受 `crc32`（8 位）与 `sha256`（64 位），值须为精确位数的十六进制字符，否则返回 `invalid_request` 且不发送任何带凭据请求；再把值规范化为小写。随后代理重新读取无凭据的 `POST /api/health`，只有响应声明 `capabilities.checksum_algorithms` 且包含所选算法时才向服务提交 `checksum` 字段；未声明能力（PLAN-006 之前的服务）时返回具名错误 `checksum_unsupported`，不发送提交请求，避免旧服务静默丢弃可选字段后界面仍把文件视为已校验。普通下载不经过这道能力检查。新增前端中文提示固定，不回显地址或凭据。
- **网关边界（如实记录）**：该核验为无认证的接口串匹配，能挡住错端点/普通占用者，但不能阻止在固定端口上刻意仿冒 `downloads.fpack/1` 的监听者收取凭据；daemon 侧认证属后续计划（交 OS 082 或单独立项）。
- **发布件（PLAN-004）**：[scripts/release.py](../../scripts/release.py) 提供 `build`（显式 release 构建，非日常验证）、`pack`（不编译，组装版本目录）与 `verify`（独立核对）。布局 `<out>/auto-get-<version>/`：稳定名 `downloads-service.exe`、`auto-get.exe`、`app/`（`pac.at`、`src/**`、`app/gen/front/vue/src/lib/api.ts`）与 `release-manifest.json`（schema `auto-get-release/1`：源码提交与脏标记、逐文件哈希、auto-lang 提交、产物 SHA-256/字节、`health_interface`、端口、`hosted_env`/`proxy_env` 键与预期相对路径）。`verify` 校验哈希、路径与多余/缺失文件，并以托管模式拉起发布二进制核对健康接口；失败一律非 0。回执本身不是信任锚：交付时须在计划记录/OS 082 pin 中带外发布回执 SHA-256。已知限制：`verify` 仅豁免顶层 `release-manifest.json`（子目录同名文件漏检）、`--version` 未做字符校验、`--app` 缺 `pac.at` 时诊断不干净；列为跟进项。
- **凭据隔离**：下载中心代理读取 `AUTO_GET_DAEMON`（桌面托管，优先）或 `DOWNLOADS_SERVICE_URL`（独立入口）、`DOWNLOADS_FP_CRED`、`DOWNLOADS_TARGET_DIR`；独立验证宿主（[verify-host/](../../verify-host/pac.at)）读取 `HOST_DOWNLOADS_SERVICE_URL`、`HOST_DOWNLOADS_CRED`、`HOST_DOWNLOADS_TARGET_DIR` 且仅允许 `scope: "owner"`。两者均以独立 OS 进程运行后端，凭据永不回传前端或浏览器。
- **后端形态与工具链边界**：`api: "rust"` 生成后端不可用于本代理（生成代码对 `http.post_json`/`process` 等报 E0423/E0433/E0308，且同步 HTTP 在 Tokio 线程 `block_on` panic）；桌面托管改用 `api: "vm"` + `back_process: "managed"`（AutoUI PLAN-133），代理以受管独立 VM 进程运行；独立开发/验收仍可用 `auto.exe service --server vm -B <port>` 起独立 OS 后端进程，两者都支持 `http.post_json` 与 `process.spawn(["explorer.exe", ...])`。

## 4. 验证覆盖

- [tests/test_dual_track.py](../../tests/test_dual_track.py)（7/7；实测整套 17.5–21.0s，单例 0.7–4.4s）：覆盖 Vue/Chromium 与 Iced/VM（`auto.exe run -r vm` + MCP `autoui_snapshot`）全局队列、来源切换与状态保留、验证宿主与下载中心共享同一 `task_id` 的暂停/重开/Range 206 续传/SHA-256 校验、越权路径拒绝与断线重连恢复。PLAN-006 增补 V-06：Vue 前门提交带 SHA-256 / CRC32 的分片下载并核对详情校验行、失败提示与无最终文件，缺省提交仍走三参入口，畸形输入在代理被拒；VM 前门经 MCP `autoui_find` / `autoui_type` / `autoui_action` 完成同样的提交并读取快照中的校验行与失败提示；只声明 v0.3 健康信息的服务对带校验值的提交返回 `checksum_unsupported` 且收不到提交请求，而普通下载照常转发。PLAN-004 记录的 C-01 等待竞态（切换应用后立即断言筛选结果）已改为等待筛选快照到达，连续三轮整套通过。
- [tests/test_service.py](../../tests/test_service.py)（24/24：8 既有 + 9 PLAN-006 + 7 PLAN-007 `HandoffTests`）：既有 8 例覆盖 `global_operations` 跨主体拒绝与受控全局操作、`/api/sources` 聚合、组合筛选与稳定分页、暂停续传、ETag 变化 / 错误 206 / 416、重启恢复与晚到取消。PLAN-006 的 9 例（`SegmentedTests`，以 `--segment-threshold 65536` 让 2 MiB 资源分成 4 片）覆盖：真实并行分片且字节一致、全局与每来源请求预算、分片级暂停续传、网络中断只补坏片、终止服务后凭 checkpoint 恢复并截掉未提交尾部、六类远端失配回退单连接、回退时切断已在传输的分片、可选 CRC32 / SHA-256 与幂等指纹、发布意图三个崩溃窗口与同长度外来文件零覆盖、迟到取消保持已完成。PLAN-007 的 7 例覆盖：健康能力的 `handoff` 字段为增量；准备后列表、来源与源站请求数均为空，六个并发确认只建一个任务且文件字节一致，同 URL 的第二个意图是独立任务；同键异参、越权路径、畸形 ID/URL、无操作授权、跨主体与未知 ID、放弃后的确认各返回具名错误；过期意图拒绝迟到确认且不重开；丢失准备或确认响应并重启服务后，`get` 与重放收敛到同一任务；同键已有普通任务时确认具名拒绝 `handoff_key_taken`；准备后策略收窄目录则确认返回 `permission_denied`；带全局交接操作的中心凭据也读不到别的主体的意图。
