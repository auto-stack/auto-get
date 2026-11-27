# AutoGet 下载产品架构

AutoGet（`auto-get`）提供 AutoOS 的下载能力，桌面入口名为「下载 / Downloads」。首版把普通文件当作字节流。产品目标包括多个下载任务并行、同一文件的多连接分片、断点续传、浏览器发现与交接，以及 BitTorrent 和 HLS/DASH 点播。

首版实现见 [PLAN-001](../plans/archived/001-http-cli.md) 与 [HTTP CLI 规范](../specs/http-cli.md)。后续各里程碑及验收见[产品路线](../roadmap.md)。本文由 [AutoOS PLAN-081](../../../auto-os/docs/plans/archive/081-auto-get.md) r2 的产品设计与调研迁入。

## 所有权与模块

| 层 | 所有者与依赖 | 边界 |
|---|---|---|
| 底层传输 | AutoLang `a2r_std::http` 处理请求、流与单次文件传输，AutoGet `download-core` 管理下载请求、目标发布和错误 | 首版库及 CLI 同一 Cargo 包，分别导出 `download_core` 和 `auto-get`。后续按接入引擎抽协议适配器 |
| 任务服务 | AutoGet `downloads-service`，单用户 loopback、单实例、SQLite | 持有任务 ID、队列、状态、checkpoint、路径策略、恢复、授权与用户偏好。App 通过服务访问任务 |
| 独立应用 | AutoGet 桌面「下载」 | 粘贴链接或选择文件，查看全局任务、暂停、继续、取消、重试，打开已完成文件或目录。列表和进度复用 FeaturePack 组件 |
| FeaturePack | AutoGet `downloads-fpack`，接口 `downloads.fpack/1`，拟定 UI 包 `downloadsfp` | 构建时路径依赖。导出 `FpDownloadButton`、`FpDownloadProgress`、`FpDownloadList`，服务调用经消费方 App 后端代理 |
| 组合与运行时 | AutoOS 持有 manifest、policy 签发和组合验收，AutoUI 提供桌面 ensure、健康检查与凭据投递 | 使用 Notes 已交付的发现、启动和验证路径。AutoGet 定义下载数据和 policy 语义 |

产品代码和计划归 `auto-get` 独立仓。AutoOS 的桌面注册、装配和跨 App 联合验收由 AutoOS 对应计划承接。登记前确认应用端口并遵循 AutoOS 的 App 子模块流程。[Notes FeaturePack 契约](../../../auto-os/docs/specs/communication/featurepack-v0.md) · [AutoUI daemon 托管](../../../auto-ui/docs/specs/runtime/featurepack-daemon-hosting.md) · [AutoOS App 子模块流程](../../../auto-os/docs/design/strategy/app-submodule-workflow.md)

## CLI 首版

Rust 通过 `transfer_download` 与 `transfer_wait_typed` 复用 AutoLang 文件传输核心。AutoGet 解析 HTTP(S) URL，从收据判断完整 HTTP 200，在目标父目录暂存并执行不覆盖发布。普通文件下载可独立运行。Cargo 依赖真实兄弟检出，Windows 验证使用 Python 标准库回环夹具。输入、退出码和发布边界见 [HTTP CLI 规范](../specs/http-cli.md) 与 [PLAN-001](../plans/archived/001-http-cli.md)。[AutoLang HTTP 传输](../../../auto-lang/docs/specs/stdlib/design/http-file-transfer.md)

## 系统服务、队列与续传

- 任务记录包含 `task_id`、`owner_principal`、`request_id`、来源类型与引用、受管输出目标、状态、已写和总字节、版本、失败码和时间。提交按 `(principal, request_id)` 幂等，同键异参拒绝。分页列表保持稳定顺序，操作回执可以重读。
- 状态为 `queued → resolving → running → verifying → completed`，旁路 `paused`、`failed`、`canceled`。重启时将未收口的任务送入恢复流程。过时版本的进度与完成事件被拒绝。提交后的迟到取消保留完成结果。恢复对照 SQLite 记录、同卷的暂存文件、checkpoint 与最终回执，确保只发布一个结果。
- 调度分别限制全局活动任务数、每来源并行任务数和单任务并行分片数。首个服务里程碑建议全局 4、每源 2、每个 HTTP 任务 1 条连接，实测后调优。单文件分片使用强 ETag、已知长度及可校验的 206。每段先验证范围和表示身份，再合并。范围不满足时走单连接。
- 暂停时先等待在途写入完成，再记录临时文件、已持久字节、完整长度和强 ETag。续传带 `Range` 与 `If-Range`。206 必须匹配范围，200 或验证器变化时重新下载，416 仅在可证明文件完整时进入验证。PLAN-727 的失败清理机制意味着服务需要先验证能保留前缀的 checkpoint 接口。服务立项首先验证所选 Auto SDK 前门中的实际传输、取消、进度和重启恢复。[HTTP Range](https://www.rfc-editor.org/rfc/rfc9110.html#name-range-requests) · [AutoLang 文件传输](../../../auto-lang/docs/specs/stdlib/design/http-file-transfer.md)
- 服务入口拟定 `submit`、`get`、`list`、`pause`、`resume`、`cancel`、`retry`、`receipt`。组件以分页和有界轮询读取状态，重启后按任务 ID 重连。App 传建议名、受管目标能力和业务关联引用，服务选择路径并返回已发布的文件引用。

## 独立应用与 FeaturePack

桌面「下载」用浅色底和 indigo 主色。全局下载中心的左侧图标栏切换来源 App，内容区顶部工具栏筛选任务状态，右栏展示选中任务详情。[下载中心 v2 界面稿](assets/auto-get-download-center-v2.png) · [v1 界面稿](assets/auto-get-download-center-v1.png)

- 图标栏固定「全部应用」和 AutoGet。默认进入「全部下载」。AutoScape 等其他 App 有任务记录后出现，任务完成后只要历史仍在就保留入口。应用图标提供悬停名称、无障碍名称和键盘焦点，选中 App 的名称显示在内容区标题中。
- 状态工具栏提供「全部」「下载中」「已暂停」「已完成」「失败」。切换 App 时保留状态筛选，组合无结果时显示对应的空状态，例如「AutoScape 没有下载中的任务」。
- 全部应用视图在文件名下显示来源 App 的小图标和名称。详情分开显示「来源应用」和「下载站点」。任务记录保存由服务根据可信调用身份确定的 `source_app_id`，用于展示和筛选。窗口内手动新建的任务归入 AutoGet，任务授权继续使用 `owner_principal`。

下载概览采用单列多行卡片，可作为 `FpDownloadList` 的紧凑视图。每张卡片展示文件名、当前状态和一个适用操作，进行中和暂停任务另显示下载量与进度。[下载概览界面稿](assets/auto-get-download-overview-v1.png)

- 独立界面显示进度、速度、来源、状态筛选和具名错误。桌面管理主体默认查看用户全局任务。队列复用 `FpDownloadList`，组件接收快照与能力标记，通过宿主办理任务动作。UI 和后端走经验证的 Auto/AutoUI 前门，验收覆盖 AutoOS 适用的双轨。
- AutoOS 登记 daemon，`GET /api/health` 校验 `downloads.fpack/1`。运行时把服务地址和受管凭据注入消费者后端子进程。服务根据 principal、操作和 owner/app scope 授权，拒绝跨 App 查看或控制任务，以及选取未授权的本机路径。
- Explorer 可以先提交 URL，选择受管目录并定位已完成文件。Reader 下载出版物资源并显式导入，书目仍由 Reader 管理。Reader 的 `pac.at` 已声明 `daemon: "015-notes"`。AutoUI `882df947` 的 `crates/auto-ui-runtime/src/ui/session.rs` 只读取一个 `Option<String>`，因此 Reader 接入前由 AutoUI 先验收多 daemon、各自凭据和健康版本门，以及 Notes 单依赖兼容。
- 联合验收从真实桌面打开两 App，验证单服务冷启、两方同时创建任务、越权拒绝、独立界面与嵌入界面操作同一任务、消费者关闭后继续、服务重启后状态恢复。[Notes 产品闭环](../../../auto-os/docs/plans/archived/067-notes-featurepack-product-closure.md)

## 浏览器发现与协议适配

- 从粘贴链接、页面选中后提交、授权的浏览器下载事件开始。智能发现根据 URL、MIME、`Content-Disposition`、manifest 结构与经授权的站点规则生成去重候选，携带来源和分类依据。用户确认后创建任务。扩展只有收到服务接管回执时才取消浏览器原任务，拒绝或服务不可用时浏览器可以继续。原会话资源通过单独验证的最小权限交接，避免收集全局 cookie。
- 浏览器下载事件、网络观察和 Native Messaging 使用各自的权限。浏览器到本机的桥提交候选，目标路径由 AutoGet 控制。远程文件名仅用于建议。每个请求和重定向按服务的来源及授权策略验证。[Chrome Downloads](https://developer.chrome.com/docs/extensions/reference/api/downloads) · [Web Request](https://developer.chrome.com/docs/extensions/reference/api/webRequest) · [Native Messaging](https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging) · [RFC 6266](https://www.rfc-editor.org/rfc/rfc6266.html)
- 引擎适配以 `resolve/start/checkpoint/stop/recover` 为边界，返回可统一展示的进度、终态与协议专属产物。BitTorrent 首选验证 aria2，维护 AutoGet task ID 与 worker ID 的对应，覆盖 magnet、`.torrent`、选文件、piece 校验、发布和做种。HLS/DASH 首选验证 FFmpeg，独立表达 manifest、轨道选择、分片和合并。首期视频支持有权下载的非 DRM 点播。平台解析、直播和有会话授权的输入单独立项。候选 worker 需验证 Windows 打包、许可证、来源、取消和恢复。[aria2](https://aria2.github.io/manual/en/html/aria2c.html) · [BitTorrent BEP 3](https://www.bittorrent.org/beps/bep_0003.html) · [HLS RFC 8216](https://www.rfc-editor.org/rfc/rfc8216.html) · [FFmpeg 格式](https://ffmpeg.org/ffmpeg-formats.html)

[XDM](https://github.com/subhra74/xdm#features) 的多连接分片、队列、浏览器接管和视频发现是功能参考。AutoGet 将任务并行、单文件分片和候选发现分开验收。
