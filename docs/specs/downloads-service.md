# AutoGet 后台下载服务规范（downloads-service）

Status: v0.6 active; baseline delivered by [PLAN-002](../plans/archived/002-http-queue-service.md) (`f024aee695859b05331782b4a58e42e7d90d45c6`), extended by [PLAN-003](../plans/archived/003-download-center-featurepack.md) (`d2e9dfd8322ee3668aa112578dc5af1e0f89e01a`, AutoLang `8a61741ae`), [PLAN-004](../plans/archived/004-desktop-hosting-provider.md) (hosted entry) and [PLAN-006](../plans/archived/006-http-single-file-parallel-ranges.md) (conditional parallel ranges, per-segment resume, optional whole-file checksums, evidence-backed publish), [PLAN-007](../plans/archived/007-browser-download-handoff.md) (browser handoff intents: prepare, confirm, get, abandon), and [PLAN-008](../plans/archived/008-bittorrent-downloads.md) (BitTorrent v1: manifest admission, file selection, managed engine worker, piece verification, multi-file no-clobber publish).

## 1. 定位与运行模式

`downloads-service` 是 AutoGet 的单用户 loopback、单实例、SQLite 持久化后台下载服务，接口版本为 `downloads.fpack/1`。

- **独立启动参数（v0.2 参数语义逐字不变）**：`--data-dir <DIR> --policy <PATH> [--bind 127.0.0.1:0] [--max-global 4] [--max-per-origin 2] [--port-file <PATH>]`。
- **分片传输参数（PLAN-006，全部可省略，默认即生产值）**：`[--segment-threshold 16777216] [--max-segments 4] [--max-requests-global 16] [--max-requests-origin 8]`，单位为字节、个数。`--segment-threshold` 是启用分片的最小资源长度，`--max-segments` 是单任务分片上限（夹取到 1–16），两个 `--max-requests-*` 是全局与每来源在途数据请求上限（最小 1）。**交接窗口参数（PLAN-007，仅测试覆盖用）**：`[--handoff-ttl-ms 600000]` 是已准备交接意图可被确认的毫秒数（负值按 0）。**BitTorrent 参数（PLAN-008）**：`[--bt-engine <PATH>]` 是受管 `aria2c` 执行件路径（缺省不启用 BitTorrent，接口不声明该能力）；`[--bt-max-peers 50]`、`[--bt-seed-time 0]`、`[--bt-stop-timeout 60]` 是该任务的同伴数、完成后做种秒数（首版固定 0）与无进展超时秒数。托管模式不接受任何命令行参数，固定使用以上默认值；托管启动从 `DOWNLOADS_BT_ENGINE` 读取随发布件携带的引擎路径。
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
- **PLAN-006 增量**：`checksum_algo` / `checksum_value`（提交时给定的预期整文件校验，规范化为小写十六进制；JSON 中为 `checksum: {"algorithm","value"}`，缺省为 `null`）、`transfer_gen`（传输代次，每次回退单连接加一，JSON 同名暴露）、`evidence`（该任务的发布是否要求发布证据；PLAN-006 起创建的任务均为 1，旧行为 0）、发布意图三列 `publish_part` / `publish_total` / `publish_identity`（仅在一次发布的“意图已记录、完成记录未写”窗口内非空，不对外暴露）。分片任务的 `part_path` 是暂存目录（`<目标目录>/.auto-get-<task_id>/`，内含 `seg-<序号>` 与组装文件 `assemble.part`），单连接任务仍是单个 `.part` 文件。
- **`handoffs` 表（PLAN-007）**：`(owner_principal, handoff_id)` 为主键，保存浏览器宿主准备的一次交接意图：`fingerprint`（URL 与受管目标的摘要，同键异参据此判定）、`input`（确认时创建任务所需的全部字段，JSON）、`state`（`prepared` → `confirmed` 或 `abandoned`）、`abandon_reason`（`caller` 或 `expired`）、`task_id`（确认后唯一任务的 ID）、`known_size`（浏览器报告的候选大小，可空，仅展示）。意图不是任务：不进入调度、`/api/list` 与 `/api/sources`，直到确认在同一事务内创建任务并把它置为 `confirmed`。
- **BitTorrent 列（PLAN-008）**：`torrent_info_hash`（v1 info hash，40 位小写十六进制）、`torrent_name`（单文件名或多文件目录名）、`torrent_selected`（逗号分隔的 1 基文件序号，确认前为 NULL）、`torrent_meta_path`（该任务已准入 `info` 字节的落盘路径，只在服务数据目录 `meta/<task_id>.torrent` 下被视为有效）、`bt_publish_plan`（一次 BitTorrent 发布「计划已记录、完成记录未写」窗口内的计划 JSON，对外不暴露）。多文件任务的 `managed_target` 是发布目录 `<保存目录>/<torrent name>`，单文件任务是 `<保存目录>/<文件名>`。
- **`segments` 表（PLAN-006）**：`(task_id, idx)` 为主键，`gen`、`start_byte`、`end_byte`（含端点）为规划区间，`persisted` 是已同步到磁盘并落库的字节数，也是恢复时唯一可信的长度。

- 状态集合：`queued`、`resolving`、`running`、`verifying`、`completed`、`paused`、`failed`、`canceled`，以及仅 BitTorrent 使用的 `awaiting_selection`（清单已准入、等待用户确认文件集合；它不占调度槽、不传输载荷，可暂停或取消）。
- 乐观并发控制：进度与状态流转均校验 `WHERE task_id = ? AND version = ?` 并递增 `version`，过时版本事件返回冲突错误且不覆盖状态。
- 操作回执：`receipts` 表持久化每次关键状态流转（`submit`、`start`、`pause`、`resume`、`cancel`、`retry`、`complete`、`fail`、`recover_*`），支持通过 `/api/receipt` 读取最新回执。

## 3. 并发调度、暂停与断点续传

- 并发限流：默认全局活动任务上限 `4`、每来源（`scheme://host[:port]`）活动任务上限 `2`；`queued` 任务按 `seq ASC` 顺序调度。
- **自动分片（PLAN-006）**：每个新任务先发一个 `Range: bytes=0-0`、`Accept-Encoding: identity` 的探测请求。只有探测返回 `206`、`Content-Range: bytes 0-0/<总长>`、强 ETag、最终 URL 等于请求 URL，且总长不小于 `--segment-threshold`（默认 16 MiB）并且目标卷可用空间不少于 2 倍总长时，才规划分片：按 `--max-segments`（默认 4）等分为连续、无重叠、覆盖全长的区间。其余情况（`200`、弱或缺失 ETag、错误 206、`416`、重定向、小文件、空间不足）直接走单连接。已在续传的单连接任务保持原路径。
- **数据请求预算（PLAN-006）**：探测、分片请求及其重试都占用预算——单任务最多 `--max-segments` 条在途请求，全局最多 `--max-requests-global`（默认 16），每来源最多 `--max-requests-origin`（默认 8）。任务槽上限不变。
- **分片请求契约（PLAN-006）**：每次请求发送精确有界的 `Range: bytes=<起>-<止>`、`If-Range: <强 ETag>` 与 `Accept-Encoding: identity`。响应须为 `206`，`Content-Range` 的起止与总长精确等于所请求区间，返回的 ETag（若有）为同一强 ETag，`Content-Length`（若有）等于区间长度，且实际接收字节不越过区间终点。
- **回退单连接（PLAN-006）**：以下任一情形使当前分片代次整体作废——停止并回收在途分片（已在传输中的分片连接随即被切断，只保留其已同步的前缀）、删除暂存目录与 `segments` 行、`transfer_gen` 加一并写入 `fallback` 回执，然后在同一 `task_id` 上以单连接从 0 开始新传输：探测之外收到的 `200`（来源忽略 Range，或 `If-Range` 因远端版本变化而失配）、`416`、`Content-Range` / ETag / `Content-Length` 不符、越过区间终点、被重定向。每次激活只回退一次，之后沿用单连接既有错误语义。回退原因在实现内部以 `range_ignored`、`range_not_satisfiable`、`invalid_partial_response`、`redirected` 区分，不进入任务的 `error_code`，回执只记录 `fallback` 动作。
- **分片 checkpoint 与重试（PLAN-006）**：每个分片独立写盘，每跨越一个 256 KiB 边界、在暂停 / 中断 / 完成时先 `sync_data` 再把已持久字节数写入 `segments`。只有同步并落库的字节可用于恢复。网络中断（传输错误、空闲 60 秒超时、响应体提前结束、`408` 与 `5xx`）在同一任务 10 分钟总时限内按 200 ms 起三倍退避（上限 5 秒）有界重试，默认重试 3 次；重试只补该片，从其已持久偏移继续。重试耗尽时任务转 `failed`（`transport` 或 `timeout`），checkpoint 保留，用户 `retry` 重新排队后复用。非瞬时 HTTP 状态直接以 `http_status` 失败。磁盘写满以 `insufficient_space` 收口。
- 暂停语义：调用 `pause` 后停止继续读取网络，待在途写入 `flush` 与 `sync_data` 收口后，持久化 `part_path`、`bytes_written`、`total_bytes` 与强 `etag`（仅接受非 `W/` 的带引号强 ETag）。分片任务（PLAN-006）的 `pause` 等待全部分片的在途写入与 checkpoint 收口，`bytes_written` 是同一代次各片已持久字节之和，`part_path` 为暂存目录；`resume` 与重启后的恢复先用带 `If-Range` 的探测重新证明远端身份（同一强 ETag 与总长），一致则已完成分片零重取、未完成分片从各自 `persisted` 继续，否则作废 checkpoint 并重新规划。所有分片完成后进入组装与校验，此时到达的 `pause` 不再打断，任务按实际发布结果收口。
- 取消语义（PLAN-006）：`cancel` 清理任务自有暂存（单连接 `.part` 或分片暂存目录）与 `segments` 行；发布（硬链接）之后的晚到 `cancel` 不改变 `completed`。
- 续传语义：`resume` 核对磁盘 `.part` 长度与 `bytes_written` 一致且存在强 ETag 时，发送 `Range: bytes=<offset>-`、`If-Range: <etag>` 与 `Accept-Encoding: identity`：
  - `206 Partial Content`：严格校验 `Content-Range` 起点等于 `offset`、区间合法且 `total` 一致（以及返回时的强 ETag 一致）后追加写入，否则转 `failed`（`invalid_partial_response`）并清理 `.part`。
  - `200 OK`：若为续传请求（说明服务端忽略 Range 或 `If-Range` 失配），截断并从 0 重写 `.part`，绝不直接追加。
  - `416 Range Not Satisfiable`：仅当本地 `.part` 长度精确等于已知总长度（或 `Content-Range: bytes */<total>`）时进入发布校验，否则转 `failed`（`range_not_satisfiable`）。
- 原子不覆盖发布：使用同父目录 `.auto-get-*.part` 暂存，完成 EOF 长度校验与 `sync_all` 后通过硬链接原子发布并删除 `.part`；若目标已存在则拒绝覆盖并保留既有文件。提交发布后的迟到 `cancel` 保留 `completed` 状态。
- **整文件校验（PLAN-006）**：提交可选给定预期校验。缺省时仍执行结构与长度验证：分片按区间顺序流式组装，逐片核对长度并确认组装总长等于 `Content-Range` 总长；单连接沿用 EOF 长度校验。给定预期值时对完整暂存文件计算并与预期比对，匹配后才发布；不匹配以具名 `checksum_mismatch` 失败，最终路径保持原状，暂存全部删除，`retry` 重新下载数据。两条路径都在暂存文件完整落盘后对整文件计算一次。支持 `crc32`（IEEE，`zlib.crc32` 变体，8 位十六进制）与 `sha256`（64 位十六进制），算法名大小写不敏感，值须为精确位数的十六进制字符，统一规范化为小写。
- **暂存归属（PLAN-006）**：服务只信任、恢复或删除任务自己的暂存——分片目录必须恰为 `<目标目录>/.auto-get-<task_id>`，单连接暂存必须是目标目录下直接的 `.auto-get-*.part` 文件。存储中指向别处的 `part_path` 或发布意图暂存路径不会被链接或删除；恢复的分片与发布意图分支直接忽略它，单连接续传分支只读取其元数据，任务运行时不使用它（从 0 下载）。发布意图记录之后、硬链接之前到达的 `cancel` 取消发布并清理暂存。
- **发布证据（PLAN-006）**：链接之前，服务先把已验证暂存文件的路径、长度与文件身份（Windows：卷序列号 + 文件索引；Unix：设备号 + inode）作为发布意图写入 SQLite，再硬链接、删除暂存、落完成记录（落完成记录时清空意图）。`evidence = 1` 的任务只有在凭据成立时才补记完成：记录的发布意图能证明目标就是暂存文件，或目标文件内容与预期校验值一致。目标路径上的同长度外来文件既不会被覆盖，也不会被当作成品。

## 4. HTTP API、幂等与 Policy 鉴权

- `GET /api/health`（同时兼容 `POST /api/health`）：返回 HTTP 200 与 `{"status":"ok","interface":"downloads.fpack/1","capabilities":{"checksum_algorithms":["crc32","sha256"],"handoff":{"protocol":"autoscape.handoff/1","prepare_ttl_ms":600000}}}`。`capabilities` 是 PLAN-006 的增量字段，只声明服务公开支持的能力，供接入方在提交可选字段前确认；`handoff`（PLAN-007）同理，未声明它的服务不支持浏览器交接。v1 的两个字段不变。
- 任务端点（`POST` JSON 信封，必含 `interface_version == "downloads.fpack/1"` 与 `cred`）：
  - `/api/submit`：按 `(owner_principal, request_id)` 幂等；同键同参返回原任务（`created: false`），同键异参返回 `409 conflict`。忽略客户端自报的 `source_app_id` 或 `scope`，始终以 policy 解析的 `principal`、`source_app_id` 与 `dir_scopes` 为准。
  - `/api/submit` 的可选 `checksum`（PLAN-006）：形状为 `{"algorithm":"crc32","value":"89abcdef"}`。它必须是一个含这两个字符串成员的对象，多余成员被忽略；数组、非字符串成员、带首尾空白的算法名、未知算法、值长度不符或非十六进制字符均返回 `400 invalid_request` 且不创建任务（`"checksum": null` 等同于未提供）。幂等指纹在无校验值时与此前版本逐字节相同（可重放）；带校验值时把规范化后的 `算法:值` 并入指纹，因此同一幂等键改用不同预期值（包括去掉校验值）返回 `409 conflict`，同一预期值的不同大小写写法视为同参。任务 JSON 增加 `checksum` 与 `transfer_gen`。
  - 具名错误码增量（PLAN-006）：`checksum_mismatch`（校验不匹配，未发布）、`insufficient_space`（空间不足）、`destination_exists`（目标已存在，未覆盖）；其余沿用 v0.3。回执动作增量：`fallback`（分片代次作废）、`verify`（进入校验与发布）、`recover_published`（凭发布证据补记完成）、`recover_verified`（凭预期校验一致补记完成）、`recover_segments`（分片 checkpoint 恢复并重新排队）、`recover_destination_exists`（恢复时发现目标被占）、`recover_requeue`、`recover_publish_failed`。
  - `/api/get`、`/api/pause`、`/api/resume`、`/api/cancel`、`/api/retry`、`/api/receipt`：默认仅允许任务所属 `owner_principal` 调用；仅当凭据在 policy 中显式声明 `global_operations` 且包含对应操作名时，方允许跨 `owner_principal` 读取或控制（且 `receipt` 始终返回任务原属主体的最新回执，不转移所有权）。
  - `/api/reveal` 接收 `task_id` 并沿用 `/api/get` 的任务授权。Windows 下在 Explorer 中选中已完成任务的实际发布文件，成功返回 `{"ok":true,"path":"…"}`。未完成的任务返回 `409 conflict`。`/api/hls/reveal` 保留 HLS 专用合同。
  - `/api/list`：支持可选 `scope`（`"owner"` 缺省 | `"global"`，后者要求 `global_operations` 含 `"list"`）、`state` / `states`（多状态数组）、`source_app_id` 与大小写不敏感关键词 `query`（匹配 `managed_target`、`source_ref`、`source_app_id`、`task_id`）。全部过滤在授权范围之后、稳定 `cursor` + `limit` 分页之前执行；不带扩展字段时保持 v1 既有行为。
  - `/api/sources`：要求凭据具备 `"sources"` 或 `"list"` 操作授权；在授权任务全集（不受当前页或状态筛选限制）按 `source_app_id` 聚合 `total_count`、`active_count`、`queued_count`、`paused_count`、`completed_count`、`failed_count`、`canceled_count`；`scope: "global"` 要求 `global_operations` 含 `"list"` 或 `"sources"`。
- 浏览器交接端点（PLAN-007，协议 `autoscape.handoff/1`；同一 `POST` JSON 信封与接口版本门）。意图按 `(owner_principal, handoff_id)` 归属，只认 policy 解析出的 `principal`、`source_app_id` 与 `dir_scopes`，客户端自报的一律忽略；`global_operations` 对这四个端点无效，任何凭据都读不到或动不了别的主体的意图。已确认的任务仍按普通任务规则出现在列表与任务操作中。
  - `/api/handoff/prepare`（操作 `handoff_prepare`；`handoff_id`、`url`、`target` 必填，`known_size` 可选）：校验 HTTP(S) URL、目标父目录在 `dir_scopes` 内、`handoff_id` 为 1–128 个无首尾空白的可见 ASCII 字符，然后持久化意图。响应 `{"ok":true,"created":bool,"handoff":{...}}`，`handoff` 含 `protocol`、`handoff_id`、`state`、`abandon_reason`、`task_id`、`known_size`、`expires_at_ms`（仅 `prepared` 时有），确认后另带 `task`。**准备不创建任务、不调度、不传输任何字节。** 同键同参返回原记录（`created: false`，无论其状态）；同键异参返回 `409 handoff_conflict`。意图按主体各自独立，所以别的主体用自己的凭据对同一 `handoff_id` 调用 prepare 会建立它自己的意图，不返回 404。不带校验值，指纹与无校验值的 `/api/submit` 相同算法。
  - `/api/handoff/confirm`（操作 `handoff_confirm`；`handoff_id`）：在同一事务内创建唯一任务并把意图置为 `confirmed`，随后才进入调度。任务的 `request_id` 固定为 `handoff:<handoff_id>`，`source_app_id` 来自 policy，回执从该任务读取。确认时会按**当时**的 policy 再核一次目标目录：准备后 `dir_scopes` 被收窄、目标已不在授权范围内时返回 `403 permission_denied`，不建任务，意图保持 `prepared`。若该主体已有一个 `request_id` 为 `handoff:<handoff_id>` 的任务（例如此前经 `/api/submit` 提交了同键请求），确认返回 `409 handoff_key_taken`，同样不建任务。重放返回同一任务（`created: false`）；并发确认只有一个 `created: true`。意图已关闭时具名拒绝且绝不创建任务：过期 `409 handoff_expired`、调用方放弃 `409 handoff_abandoned`；两者另带 `"reason": "expired" | "caller"`。
  - `/api/handoff/get`（操作 `handoff_get`）与 `/api/handoff/abandon`（操作 `handoff_abandon`）：查询当前状态；放弃一个尚未确认的意图（幂等，`abandon_reason: "caller"`）。对已确认的意图放弃返回 `409 handoff_confirmed`，任务须走 `/api/cancel`。在 `confirm`、`get`、`abandon` 上，未知或不属于调用主体的 `handoff_id` 为 `404 handoff_not_found`。
  - 生效时点（PLAN-007 T-01 实测的宿主义务）：服务不知道浏览器是否仍在传输。宿主必须在调用 `confirm` 之前拿到浏览器原传输已停止的凭据；`prepare` 可以提前调用，重复的用户点击各自使用新的 `handoff_id`。
- 接口版本门：非 `downloads.fpack/1` 返回 `400 unsupported_version`，无状态写入；非法 `scope` 或未知状态名返回 `400 invalid_request`。
- Policy 鉴权：每次请求实时读取 policy 文件，根据 `cred` 解析 `owner_principal`、`source_app_id`、`operations`、`global_operations`（缺省空）与 `dir_scopes`。拒绝未授权凭据、未授权操作、未授权 `global` 访问，以及父目录不在 `dir_scopes` 内的目标路径（`403 permission_denied`）；`global_operations` 绝不扩大 `submit` 的 `dir_scopes`。

## 5. 重启恢复

服务启动时扫描 SQLite 中未终结任务（`queued`、`resolving`、`running`、`verifying`），依次按下列规则裁决，前一条命中即止（PLAN-006）：
- **发布意图未清**（发布被打断）：目标文件身份等于记录的身份 → 补记 `completed`（`recover_published`）并清掉残留暂存；目标不存在而暂存文件身份与长度吻合 → 重新硬链接后补记 `completed`；目标已被其他文件占用 → 以 `destination_exists` 失败且不触碰该文件（`recover_destination_exists`）；暂存与目标都不存在 → 清理后重新排队从头下载。
- **存在 `segments` 行**：逐片把磁盘文件与 `persisted` 对齐——截掉未提交的尾部；文件缺失或短于 `persisted` 时仅该片从 0 重做，其余片保留——再以各片 `persisted` 之和更新 `bytes_written` 并置回 `queued`（`recover_segments`）。缺少强 ETag、总长或暂存目录时作废 checkpoint 重新排队。
- **`evidence = 1` 的任务**：目标已存在时，仅当预期校验与目标内容一致才补记 `completed`（`recover_verified`），否则以 `destination_exists` 失败并保留该文件；目标不存在时按下列单连接规则处理。
- **旧行（`evidence = 0`）沿用 v0.3 规则**：若 `managed_target` 已存在且长度完整、`.part` 已不存在，则补齐 `completed` 状态与回执；
- 若 `.part` 存在且具备强 ETag，则以磁盘实际长度更新 `bytes_written` 并置回 `queued` 以便自动续传；
- 否则清理残余 `.part` 并重置为可重新排队状态。

运行中被终止的分片任务重启后重新排队，并在复用任何分片之前用带 `If-Range` 的探测重新证明远端身份。

交接意图随 SQLite 持久（PLAN-007）：服务重启后 `prepared` 意图在窗口内仍可确认，`confirmed` 意图仍指向原任务，因此丢失的准备或确认响应由 `get` 查询或同参重放收敛到同一个任务。窗口不因重启重置：过期在该意图的下一次 `prepare` 重放、`confirm`、`get` 或 `abandon` 时判定（惰性），判定后状态为 `abandoned` / `expired`。

## 5.1 BitTorrent v1（PLAN-008）

- **引擎**：受管 `aria2c` 子进程，每个任务激活一个。它只监听随机回环端口，RPC 仅回环、每次启动随机密钥且禁用 DHT/LPD/Web seed 与 torrent 跟随。进程以 `--stop-with-process=<服务PID>` 启动，退出只回收本服务启动的 PID；完成后服务先 `shutdown`、短宽限后强制结束，禁止做种（`--seed-time=0`）。
- **调度与生命周期**：`.torrent` 导入直接进入 `awaiting_selection`；magnet 任务先进入 `resolving`（调度器只取 `queued`，因此元数据未就绪的任务不会被激活）再异步取元数据，成功后才转到 `awaiting_selection`。元数据获取是异步事件：它在每次等待之后重读任务，只有仍处于 `resolving` 时才写回；任务已被取消、暂停或终结时不得被改写（`fail_if_active` 只在 `queued/resolving/running/verifying` 上生效）。`resolving` 任务可直接取消或暂停（没有 worker 可等，也不会因为等待 worker 而挂起），`resume` 一个尚无清单的 BitTorrent 任务会重新进入 `resolving` 再取元数据，而不是交给调度器。
- **准入**：`.torrent` 由受管代理读取字节、base64 交给服务；服务在创建任务前解析并准入，不合规清单不产生任务。拒绝项：bencode 畸形、`meta version`（v2/hybrid）、piece 长度不在 16 KiB–16 MiB、文件数超 2000、名字/路径为空或含 `..`/绝对路径/反斜杠/控制字符/Windows 保留名/尾随点或空格、大小写归一后重复的路径、info 字典重复键、声明总长与 piece 数不一致、单文件与文件列表并存。magnet 只接受 `urn:btih:` 的 40 位十六进制或 32 位 base32；任务先以占位目标创建，元数据经 `bt-metadata-only` 取得（仅元数据，不写载荷）并核对 btih 后才改写为真实发布目标并进入 `awaiting_selection`。
- **选择与资源**：确认的文件集合去重、按 1 基序号校验，统计选中总量；超过 `max_selection_bytes`（默认 64 GiB）或暂存与最终副本放不下时具名拒绝且不调度。跨文件 piece 由服务自行从暂存字节重组并比对哈希；若该 piece 需要的未选中邻居已不在暂存（引擎可能只落盘选中文件），校验以 `verify_io` 失败而不是接受引擎早期 bitfield——引擎的完整性结果早于暂存内容可能被改动的时点，不能作为将要发布字节的证据。
- **校验与发布**：引擎报告完成后服务关闭引擎，再按 torrent 清单重组选中范围覆盖的每个 piece 并比对 SHA-1；任一不符或缺邻居以 `piece_mismatch` / `verify_io` 失败且不发布。发布字节数只计入选中范围内的部分，边界 piece 中属于未选中邻居的字节不进入结果。校验失败、读写失败或计划未能记录时**保留**已校验暂存，`retry` 可直接重发布而不必重新下载；目标被他人占用（`destination_exists`）或校验本身失败时才清理暂存。多文件发布前会拒绝目标树中已存在的重解析点或非目录祖先，硬链接不会经由链接写到保存目录之外。发布前把计划（暂存根、目标、每个选中文件的相对路径/长度/文件身份）写入 `bt_publish_plan`，然后硬链接：单文件沿用既有不覆盖合同，多文件在目标目录逐个硬链接，任一目标已存在则回滚本次已链接的文件并保留外来内容。发布成功才标记 `completed`。
- **恢复**：启动扫描未终结 BitTorrent 任务。存在发布计划时按计划裁决——目标已全部是本任务的发布文件则补记完成；暂存完好则清掉计划后重排、重新校验并发布；否则（发布被中途打断）先删除「链接已执行、暂存已消失」的那些目标，再把任务置回 `queued`，使中断的多文件发布要么整体完成、要么不留下任何部分结果。无发布计划时仅保留已准入清单并置回 `queued`；`resolving` 的 magnet 任务清掉其拉取目录后重排；已终结任务在恢复时清掉其暂存、清单与拉取目录。引擎的 `.aria2` 控制文件使同一任务的新 worker 复用已校验片段。取消在 `queued`/`resolving`/`awaiting_selection`/`paused`/`running`/`verifying`/`failed` 各状态都删除任务自有暂存（`<保存目录>/.auto-get-<task_id>/`）、该任务清单、拉取目录与发布计划；`verifying` 窗口内到达的取消优先于发布，不落任何最终文件。
- **接口**：`POST /api/torrents/import`（`request_id`、`target_dir` 与 `torrent_base64` 或 `magnet` 二选一，要求 `submit`）、`POST /api/torrents/get`（`task_id`，要求 `get`，返回 `manifest`）、`POST /api/torrents/select`（`task_id` 与 `files` 1 基数组，要求 `submit`）。三者按普通任务的主体隔离：他人任务返回 `403 permission_denied`。`/api/health` 的 `capabilities.bittorrent` 只在配置了引擎时出现（`{"protocol":"autoget.torrent/1","seed_time":0}`），未声明它的服务仍是可用的普通下载目标。具名错误码：`torrent_engine_unavailable`、`torrent_metadata`、`torrent_metadata_timeout`、`torrent_metadata_mismatch`、`torrent_malformed`、`torrent_rejected`、`torrent_selection_missing`、`torrent_selection_stale`、`torrent_unavailable`、`piece_mismatch`、`verify_io`、`destination_exists`、`insufficient_space`。回执动作增量：`metadata`（清单已准入）、`select`（选择已确认）、`recover_bt_requeue`、`recover_bt_publish`。

## 6. 边界与关联规范

- 单文件 CLI 与 `download_core::{Source, DownloadError, download}` 契约见 [HTTP CLI 规范](http-cli.md)。
- 桌面独立应用 UI、`downloads-fpack` 组件接入、单文件多连接分片与多协议扩展见[产品路线](../roadmap.md)与[下载产品架构](../design/auto-get-download-architecture.md)。
