# AutoGet 产品路线

里程碑由 [AutoOS PLAN-081](../../auto-os/docs/plans/archive/081-auto-get.md) 迁入，模块边界见[下载产品架构](design/auto-get-download-architecture.md)。已分配的产品计划从 001 开始。后续里程碑在开工时按本仓顺序取号。

| 里程碑 | 主责与前置 | 产品验收 |
|---|---|---|
| HTTP CLI 首版 | AutoGet · [PLAN-001](plans/archived/001-http-cli.md) · [CLI 规范](specs/http-cli.md) | 单 URL 流式保存，退出码与实际结果一致，同名文件和异常响应有真实测试 |
| HTTP 后台队列与续传 | AutoGet · [PLAN-002](plans/archived/002-http-queue-service.md) · [服务规范](specs/downloads-service.md) | 并行下载受全局和来源限制，暂停和跨重启恢复后字节匹配，远端版本变化时重新下载 |
| 独立下载中心与紧凑 FeaturePack | AutoGet · [PLAN-003](plans/archived/003-download-center-featurepack.md) · [下载中心与 FeaturePack 规范](specs/download-center-and-featurepack.md) | Vue 和 VM 上，独立界面与验证宿主消费同一服务和任务，来源 App、状态及跨 App 授权正确 |
| AutoGet 桌面托管与发布件 | AutoGet · [PLAN-004](plans/archived/004-desktop-hosting-provider.md) | 可托管的下载服务与隔离代理通过实际入口验证，稳定发布件可供 AutoOS 装配 |
| AutoOS 装配与 Explorer 首接 | [AutoOS PLAN-082](../../auto-os/docs/plans/archive/082-auto-get-explorer-desktop-integration.md) · AutoGet、AutoUI、Explorer | 桌面冷启共享服务，分别投递两 App 的受管凭据。Explorer 与下载中心管理同一任务 |
| Reader 接入 | Reader、AutoUI。依赖多 daemon 支持 | Reader 同时使用 Notes 与 Downloads，复验原有 Notes 功能 |
| HTTP 单文件并行分片 | AutoGet · [PLAN-006](plans/archived/006-http-single-file-parallel-ranges.md) | 一个任务自动分片并行，各片独立续传，范围失配回退单连接，最终长度与可用的预期校验值通过后发布 |
| 进程内制品下载 | AutoGet、AutoMan · [PLAN-010](plans/010-embedded-http-downloads.md) | `auto install` 复用 HTTP 下载库，代理和 Range 分片在真实签名制品链验证 |
| AutoScape 普通网页下载交接 | AutoGet · [PLAN-007](plans/archived/007-browser-download-handoff.md) · AutoScape、AutoOS、AutoUI 分工 | 同一次浏览器下载只有一个候选。确认后由 AutoGet 独占接管，交接尚未成立时浏览器原下载继续 |
| 智能发现与其他浏览器接入 | AutoGet、浏览器扩展。依赖首条正式交接链 | 统一候选识别、确认、去重与回退 |
| BitTorrent 首版 | AutoGet · [PLAN-008](plans/archived/008-bittorrent-downloads.md)（已交付，aria2 1.37.0 受管 worker） | BitTorrent v1 的 `.torrent` 和 magnet、选文件、piece 校验、暂停续传与多文件不覆盖发布。下载完成后停止做种 |
| BitTorrent 做种设置 | 依赖首版任务发布及 worker 生命周期 | 用户明确开启后按时间或分享率限制，完成文件和做种状态各自可观察 |
| HLS 点播首版 | AutoGet · [PLAN-009](plans/009-hls-vod-downloads.md) | 从明确提供的清单选择清晰度和音轨，分片并行、暂停和重启后恢复，完成校验后输出可离线播放的 MP4 |
| DASH 静态点播 | AutoGet。复用 HLS 的调度、恢复和发布 | 输入未加密的静态 MPD，选择视频表示与音轨，验证初始化段、分片时间线与本地封装 |
| AutoScape 媒体发现 | AutoScape、AutoGet。依赖 HLS 首版和 GET-007 交接 | 播放页面展示可下载的媒体候选及来源。用户确认一次后建立一条有归属的下载任务，关闭提示后仍能继续播放 |
| HLS 直播录制 | AutoGet。依赖点播的分片完整性与封装 | 用户明确开始录制，按时长或容量上限约束，主动停止后封装已录制部分，能解释断线造成的缺口 |
| 会话授权与字幕 | AutoGet、浏览器。分别验证接口后立项 | 只使用用户会话明确授予的下载访问权；单独验证临时授权到期和字幕轨道选择。站点专用解析和 DRM 内容另行界定 |
