# AutoGet 后台下载服务规范（downloads-service）

Status: v0.3 active; baseline delivered by [PLAN-002](../plans/archived/002-http-queue-service.md) (`f024aee695859b05331782b4a58e42e7d90d45c6`), extended by [PLAN-003](../plans/archived/003-download-center-featurepack.md) (`d2e9dfd8322ee3668aa112578dc5af1e0f89e01a`, AutoLang `8a61741ae`) and [PLAN-004](../plans/archived/004-desktop-hosting-provider.md) (hosted entry).

## 1. 定位与运行模式

`downloads-service` 是 AutoGet 的单用户 loopback、单实例、SQLite 持久化后台下载服务，接口版本为 `downloads.fpack/1`。

- **独立启动参数（保持 v0.2 语义逐字不变）**：`--data-dir <DIR> --policy <PATH> [--bind 127.0.0.1:0] [--max-global 4] [--max-per-origin 2] [--port-file <PATH>]`。
- **托管启动（AutoUI daemon 宿主）**：仅当进程环境 `DOWNLOADS_HOSTED` 非空时进入，且其值必须恰为 `1`；空值仍按独立入口处理。
  - 必填项全部来自进程环境（`apps.manifest` 的 `daemon.env` 字面量 + `env_port` 键）：`DOWNLOADS_SERVICE_PORT`（清单 `env_port`，1–65535）、`DOWNLOADS_DATA_DIR`（SQLite 与 `service.lock` 所在数据根，须与清单 `data_root` 一致）、`DOWNLOADS_POLICY`（须为启动时可读、可解析的 policy 文件）。
  - 路径值由服务展开 `%VAR%`、`$VAR`、`${VAR}`；展开后仍含变量或不是绝对路径即拒绝。
  - 只绑定 `127.0.0.1:<port>`；调度上限固定 4/2；不写 `--port-file`；仍打印 `LISTENING <addr>`。托管模式拒绝任何命令行参数（含 `--bind 0.0.0.0:<port>`）。
  - 具名拒绝：`hosted_{marker_invalid,cli_rejected,port_missing,port_invalid,data_dir_missing,data_dir_invalid,policy_missing,policy_invalid}`，以 `hosted config rejected: <code>: …` 打到 stderr、退出码 2，且发生在取锁、开库、监听之前（无任何文件副作用）。
  - 已知宽松点（如实记录）：端口按 Rust `u16` 解析，`+65535`、`017854` 可接受；数据根指向既有文件或路径含尾空格时在取锁阶段以退出码 1 失败而非具名 2。
  - daemon 端点端口（建议 17854）只由 `apps.manifest` 决定，不在本服务内固定。
- 单实例锁：启动时在 `<data-dir>/service.lock` 获取独占文件锁，第二实例启动立即失败退出（非 0 退出码）。
- 就绪输出：绑定监听后向 stdout 打印 `LISTENING <addr>` 并刷新，若指定 `--port-file` 则同步写入监听端口。

## 2. 数据模型与状态机

每条任务记录包含：`seq`（单调自增）、`task_id`、`owner_principal`、`source_app_id`、`request_id`、`source_type`、`source_ref`、`origin_key`、`managed_target`、`state`、`bytes_written`、`total_bytes`、`etag`、`part_path`、`version`、`error_code`、`error_message`、`created_at`、`updated_at`。

- 状态集合：`queued`、`resolving`、`running`、`verifying`、`completed`、`paused`、`failed`、`canceled`。
- 乐观并发控制：进度与状态流转均校验 `WHERE task_id = ? AND version = ?` 并递增 `version`，过时版本事件返回冲突错误且不覆盖状态。
- 操作回执：`receipts` 表持久化每次关键状态流转（`submit`、`start`、`pause`、`resume`、`cancel`、`retry`、`complete`、`fail`、`recover_*`），支持通过 `/api/receipt` 读取最新回执。

## 3. 并发调度、暂停与断点续传

- 并发限流：默认全局活动任务上限 `4`、每来源（`scheme://host[:port]`）活动任务上限 `2`，单任务使用 `1` 条 HTTP 连接；`queued` 任务按 `seq ASC` 顺序调度。
- 暂停语义：调用 `pause` 后停止继续读取网络，待在途写入 `flush` 与 `sync_data` 收口后，持久化 `part_path`、`bytes_written`、`total_bytes` 与强 `etag`（仅接受非 `W/` 的带引号强 ETag）。
- 续传语义：`resume` 核对磁盘 `.part` 长度与 `bytes_written` 一致且存在强 ETag 时，发送 `Range: bytes=<offset>-`、`If-Range: <etag>` 与 `Accept-Encoding: identity`：
  - `206 Partial Content`：严格校验 `Content-Range` 起点等于 `offset`、区间合法且 `total` 一致（以及返回时的强 ETag 一致）后追加写入，否则转 `failed`（`invalid_partial_response`）并清理 `.part`。
  - `200 OK`：若为续传请求（说明服务端忽略 Range 或 `If-Range` 失配），截断并从 0 重写 `.part`，绝不直接追加。
  - `416 Range Not Satisfiable`：仅当本地 `.part` 长度精确等于已知总长度（或 `Content-Range: bytes */<total>`）时进入发布校验，否则转 `failed`（`range_not_satisfiable`）。
- 原子不覆盖发布：使用同父目录 `.auto-get-*.part` 暂存，完成 EOF 长度校验与 `sync_all` 后通过硬链接原子发布并删除 `.part`；若目标已存在则拒绝覆盖并保留既有文件。提交发布后的迟到 `cancel` 保留 `completed` 状态。

## 4. HTTP API、幂等与 Policy 鉴权

- `GET /api/health`（同时兼容 `POST /api/health`）：返回 HTTP 200 与 `{"status":"ok","interface":"downloads.fpack/1"}`。
- 任务端点（`POST` JSON 信封，必含 `interface_version == "downloads.fpack/1"` 与 `cred`）：
  - `/api/submit`：按 `(owner_principal, request_id)` 幂等；同键同参返回原任务（`created: false`），同键异参返回 `409 conflict`。忽略客户端自报的 `source_app_id` 或 `scope`，始终以 policy 解析的 `principal`、`source_app_id` 与 `dir_scopes` 为准。
  - `/api/get`、`/api/pause`、`/api/resume`、`/api/cancel`、`/api/retry`、`/api/receipt`：默认仅允许任务所属 `owner_principal` 调用；仅当凭据在 policy 中显式声明 `global_operations` 且包含对应操作名时，方允许跨 `owner_principal` 读取或控制（且 `receipt` 始终返回任务原属主体的最新回执，不转移所有权）。
  - `/api/list`：支持可选 `scope`（`"owner"` 缺省 | `"global"`，后者要求 `global_operations` 含 `"list"`）、`state` / `states`（多状态数组）、`source_app_id` 与大小写不敏感关键词 `query`（匹配 `managed_target`、`source_ref`、`source_app_id`、`task_id`）。全部过滤在授权范围之后、稳定 `cursor` + `limit` 分页之前执行；不带扩展字段时保持 v1 既有行为。
  - `/api/sources`：要求凭据具备 `"sources"` 或 `"list"` 操作授权；在授权任务全集（不受当前页或状态筛选限制）按 `source_app_id` 聚合 `total_count`、`active_count`、`queued_count`、`paused_count`、`completed_count`、`failed_count`、`canceled_count`；`scope: "global"` 要求 `global_operations` 含 `"list"` 或 `"sources"`。
- 接口版本门：非 `downloads.fpack/1` 返回 `400 unsupported_version`，无状态写入；非法 `scope` 或未知状态名返回 `400 invalid_request`。
- Policy 鉴权：每次请求实时读取 policy 文件，根据 `cred` 解析 `owner_principal`、`source_app_id`、`operations`、`global_operations`（缺省空）与 `dir_scopes`。拒绝未授权凭据、未授权操作、未授权 `global` 访问，以及父目录不在 `dir_scopes` 内的目标路径（`403 permission_denied`）；`global_operations` 绝不扩大 `submit` 的 `dir_scopes`。

## 5. 重启恢复

服务启动时扫描 SQLite 中未终结任务（`queued`、`resolving`、`running`、`verifying`）：
- 若 `managed_target` 已存在且长度完整、`.part` 已不存在，则补齐 `completed` 状态与回执；
- 若 `.part` 存在且具备强 ETag，则以磁盘实际长度更新 `bytes_written` 并置回 `queued` 以便自动续传；
- 否则清理残余 `.part` 并重置为可重新排队状态。

## 6. 边界与关联规范

- 单文件 CLI 与 `download_core::{Source, DownloadError, download}` 契约见 [HTTP CLI 规范](http-cli.md)。
- 桌面独立应用 UI、`downloads-fpack` 组件接入、单文件多连接分片与多协议扩展见[产品路线](../roadmap.md)与[下载产品架构](../design/auto-get-download-architecture.md)。
