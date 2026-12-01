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
| AutoScape 普通网页下载交接 | AutoGet · [PLAN-007](plans/archived/007-browser-download-handoff.md) · AutoScape、AutoOS、AutoUI 分工 | 同一次浏览器下载只有一个候选。确认后由 AutoGet 独占接管，交接尚未成立时浏览器原下载继续 |
| 智能发现与其他浏览器接入 | AutoGet、浏览器扩展。依赖首条正式交接链 | 统一候选识别、确认、去重与回退 |
| BitTorrent 首版 | AutoGet · [PLAN-008](plans/archived/008-bittorrent-downloads.md)（已交付，aria2 1.37.0 受管 worker） | BitTorrent v1 的 `.torrent` 和 magnet、选文件、piece 校验、暂停续传与多文件不覆盖发布。下载完成后停止做种 |
| BitTorrent 做种设置 | 依赖首版任务发布及 worker 生命周期 | 用户明确开启后按时间或分享率限制，完成文件和做种状态各自可观察 |
| HLS/DASH 点播 | AutoGet。队列稳定后单独立项，先验证 FFmpeg | 轨道和清晰度选择、分片完整性以及音视频合并，产物可播放 |

BitTorrent 与点播适配可以分别验证。直播、站点解析、授权会话接入、DRM 边界另行定义。
