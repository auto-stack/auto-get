# AutoGet 独立下载中心与紧凑 FeaturePack 规范

Status: v0.1 active; delivered by [PLAN-003](../plans/archived/003-download-center-featurepack.md) (`d2e9dfd8322ee3668aa112578dc5af1e0f89e01a`, AutoLang `8a61741ae`, AutoUI `882df947`, AutoWeb `5d97406`, AutoMan `30891a5`).

## 1. 独立下载中心（AutoGet）

- **项目入口**：[pac.at](../../pac.at)（`name: "auto-get"`, `accent: "indigo"`, `theme: "light"`, `front_port: 17830`, `back_port: 17831`）、前端 [app.at](../../src/front/app.at) 与状态库 [downloads_store.at](../../src/front/downloads_store.at)、后端代理 [api.at](../../src/back/api.at) / [db.at](../../src/back/db.at)。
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

- **独立服务启动**：[scripts/run_standalone.py](../../scripts/run_standalone.py) 封装 `downloads-service.exe` 启动（`--data-dir`、`--policy`、`--bind`、`--port-file`）与 `GET /api/health`（`downloads.fpack/1`）就绪门。
- **凭据隔离**：下载中心代理读取 `DOWNLOADS_SERVICE_URL`、`DOWNLOADS_FP_CRED`、`DOWNLOADS_TARGET_DIR`；独立验证宿主（[verify-host/](../../verify-host/pac.at)）读取 `HOST_DOWNLOADS_SERVICE_URL`、`HOST_DOWNLOADS_CRED`、`HOST_DOWNLOADS_TARGET_DIR` 且仅允许 `scope: "owner"`。两者均以独立 OS 进程运行后端，凭据永不回传前端或浏览器。
- **已知工具链边界（`auto-lang 8a61741ae`）**：`a2r-std::http::post_sync` 在 `api: "rust"` Tokio 线程触发 `block_on` 运行时 panic 且 `a2r-std/src/lib.rs` 未导出 `pub mod process;`；当前双轨通过 `auto.exe service --server vm -B <port>` 启动每宿主独立 OS 后端进程，同时支持 `http.post_json` 与 `process.spawn(["explorer.exe", ...])`。

## 4. 验证覆盖

- [tests/test_dual_track.py](../../tests/test_dual_track.py)（4/4，全部 `<= 3.5s`）：覆盖 Vue/Chromium 与 Iced/VM（`auto.exe run -r vm` + MCP `autoui_snapshot`）全局队列、来源切换与状态保留、验证宿主与下载中心共享同一 `task_id` 的暂停/重开/Range 206 续传/SHA-256 校验、越权路径拒绝与断线重连恢复。
- [tests/test_service.py](../../tests/test_service.py)（8/8）：覆盖 `global_operations` 跨主体拒绝与受控全局操作、`/api/sources` 聚合、组合筛选与稳定分页。
