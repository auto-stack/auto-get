# AutoGet 产品路线

里程碑由 [AutoOS PLAN-081](../../auto-os/docs/plans/archive/081-auto-get.md) 迁入，模块边界见[下载产品架构](design/auto-get-download-architecture.md)。已分配的产品计划从 001 开始。后续里程碑在开工时按本仓顺序取号。

| 里程碑 | 主责与前置 | 产品验收 |
|---|---|---|
| HTTP CLI 首版 | AutoGet · [PLAN-001](plans/archived/001-http-cli.md) · [CLI 规范](specs/http-cli.md) | 单 URL 流式保存，退出码与实际结果一致，同名文件和异常响应有真实测试 |
| HTTP 后台队列与续传 | AutoGet · [PLAN-002](plans/archived/002-http-queue-service.md) · [服务规范](specs/downloads-service.md) | 并行下载受全局和来源限制，暂停和跨重启恢复后字节匹配，远端版本变化时重新下载 |
| 下载中心与 App 接入 | AutoGet、Explorer、Reader、AutoOS。Explorer 可先接入。Reader 依赖 AutoUI 的多 daemon 支持 | 桌面冷启，独立界面与嵌入组件管理同一任务，跨 App 授权正确，Reader 的 Notes 功能通过复验 |
| HTTP 单文件并行分片 | AutoGet。依赖稳定的任务服务、校验与续传 | 同版本合法范围重组正确，范围失配回退单连接，结果逐字节一致 |
| 智能发现与浏览器交接 | AutoGet、浏览器扩展。依赖产品服务可接收候选 | 同一资源只出现一个候选，用户可以确认，拒绝或接管失败时浏览器下载继续 |
| BitTorrent | AutoGet。队列稳定后单独立项，先验证 aria2 worker | magnet 与 `.torrent`、选文件、piece 校验、多文件安全发布与做种设置 |
| HLS/DASH 点播 | AutoGet。队列稳定后单独立项，先验证 FFmpeg | 轨道和清晰度选择、分片完整性以及音视频合并，产物可播放 |

BitTorrent 与点播适配可以分别验证。直播、站点解析、授权会话接入、DRM 边界另行定义。
