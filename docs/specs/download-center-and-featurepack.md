# AutoGet 独立下载中心与紧凑 FeaturePack 规范

Status: v0.2 active; delivered by [PLAN-003](../plans/archived/003-download-center-featurepack.md) (`d2e9dfd8322ee3668aa112578dc5af1e0f89e01a`, AutoLang `8a61741ae`, AutoUI `882df947`, AutoWeb `5d97406`, AutoMan `30891a5`), updated by [PLAN-004](../plans/archived/004-desktop-hosting-provider.md) (desktop hosting and release artifacts; requires AutoUI PLAN-133 managed VM backend process, auto-ui `9e6ef8e1`).

## 1. 独立下载中心（AutoGet）

- **项目入口**：[pac.at](../../pac.at)（`name: "auto-get"`, `accent: "indigo"`, `theme: "light"`, `front_port: 17852`, `back_port: 17853`, `api: "vm"`, `back_process: "managed"`, `daemon: "auto-get"`）、前端 [app.at](../../src/front/app.at) 与状态库 [downloads_store.at](../../src/front/downloads_store.at)、后端代理 [api.at](../../src/back/api.at) / [db.at](../../src/back/db.at)。
- **桌面启动形态（PLAN-004）**：端口由 OS 分配（前端 17852、代理 17853、daemon 建议 17854，实际以 `apps.manifest` 为准）；`back_process: "managed"` 需要 AutoUI PLAN-133 合同：代理作为受管独立 VM 进程启动，宿主把 `AUTO_GET_DAEMON=<url>`、`host.env` 字面量与受管凭据逐键投递到该子进程环境（继承的同名键先剔除）。桌面嵌入本应用前必须已存在 `gen/front/vue/src/lib/api.ts`（生成过程产物，发布件携带）。
- **界面与筛选契约**：
  - 左侧应用栏固定「全部应用」（`all`）与「AutoGet」（`auto-get`），并按 `/api/sources` 全集动态展示其他存在可见任务记录的来源 App（保留已完成/失败历史入口，未知 `source_app_id` 回退显示原 ID）。
  - 顶部栏展示当前来源名称、关键词搜索框（`搜索任务`）、`+ 新建下载` 表单（同一新建意图重试保留 `request_id`，提交成功后清空）以及状态标签（`全部`、`下载中`、`排队中`、`已暂停`、`已完成`、`失败`）。切换来源 App 保留当前状态筛选；任一筛选条件变更重置游标并递增 `view_epoch`。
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
- **网关边界（如实记录）**：该核验为无认证的接口串匹配，能挡住错端点/普通占用者，但不能阻止在固定端口上刻意仿冒 `downloads.fpack/1` 的监听者收取凭据；daemon 侧认证属后续计划（交 OS 082 或单独立项）。
- **发布件（PLAN-004）**：[scripts/release.py](../../scripts/release.py) 提供 `build`（显式 release 构建，非日常验证）、`pack`（不编译，组装版本目录）与 `verify`（独立核对）。布局 `<out>/auto-get-<version>/`：稳定名 `downloads-service.exe`、`auto-get.exe`、`app/`（`pac.at`、`src/**`、`app/gen/front/vue/src/lib/api.ts`）与 `release-manifest.json`（schema `auto-get-release/1`：源码提交与脏标记、逐文件哈希、auto-lang 提交、产物 SHA-256/字节、`health_interface`、端口、`hosted_env`/`proxy_env` 键与预期相对路径）。`verify` 校验哈希、路径与多余/缺失文件，并以托管模式拉起发布二进制核对健康接口；失败一律非 0。回执本身不是信任锚：交付时须在计划记录/OS 082 pin 中带外发布回执 SHA-256。已知限制：`verify` 仅豁免顶层 `release-manifest.json`（子目录同名文件漏检）、`--version` 未做字符校验、`--app` 缺 `pac.at` 时诊断不干净；列为跟进项。
- **凭据隔离**：下载中心代理读取 `AUTO_GET_DAEMON`（桌面托管，优先）或 `DOWNLOADS_SERVICE_URL`（独立入口）、`DOWNLOADS_FP_CRED`、`DOWNLOADS_TARGET_DIR`；独立验证宿主（[verify-host/](../../verify-host/pac.at)）读取 `HOST_DOWNLOADS_SERVICE_URL`、`HOST_DOWNLOADS_CRED`、`HOST_DOWNLOADS_TARGET_DIR` 且仅允许 `scope: "owner"`。两者均以独立 OS 进程运行后端，凭据永不回传前端或浏览器。
- **后端形态与工具链边界**：`api: "rust"` 生成后端不可用于本代理（生成代码对 `http.post_json`/`process` 等报 E0423/E0433/E0308，且同步 HTTP 在 Tokio 线程 `block_on` panic）；桌面托管改用 `api: "vm"` + `back_process: "managed"`（AutoUI PLAN-133），代理以受管独立 VM 进程运行；独立开发/验收仍可用 `auto.exe service --server vm -B <port>` 起独立 OS 后端进程，两者都支持 `http.post_json` 与 `process.spawn(["explorer.exe", ...])`。

## 4. 验证覆盖

- [tests/test_dual_track.py](../../tests/test_dual_track.py)（4/4；实测单例 1.4–4.0s。已知竞态：Vue C-01 在“切换应用后立即断言已完成筛选”处偶发 `broken.tar` 计数 1，属既有测试等待缺陷，另行跟踪）：覆盖 Vue/Chromium 与 Iced/VM（`auto.exe run -r vm` + MCP `autoui_snapshot`）全局队列、来源切换与状态保留、验证宿主与下载中心共享同一 `task_id` 的暂停/重开/Range 206 续传/SHA-256 校验、越权路径拒绝与断线重连恢复。
- [tests/test_service.py](../../tests/test_service.py)（8/8）：覆盖 `global_operations` 跨主体拒绝与受控全局操作、`/api/sources` 聚合、组合筛选与稳定分页。
