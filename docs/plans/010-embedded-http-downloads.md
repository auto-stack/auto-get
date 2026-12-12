---
plan_id: PLAN-010
status: execution_done
feature_name: AutoGet 进程内 HTTP 下载与 AutoMan 安装接入
author: [Codex]
created_at: 2026-12-10
updated_at: 2026-12-10
plan_revision: 1
depends_on: []
current_step: 3
total_steps: 4
supersedes_spec_components: [docs/specs/http-cli.md]
new_spec_components: []
touched_goals: []
---

# PLAN-010 AutoGet 进程内 HTTP 下载与 AutoMan 安装接入

## 0. 变更摘要

将现有 HTTP 下载引擎提取为轻量库，供 AutoGet 后台服务和 AutoMan 原生制品安装共享。

## 1. 目标

AutoMan 直接调用 AutoGet 下载制品，保留代理设置、进度、完整性校验及安装事务。具备强 ETag 和有效 Range 响应的制品使用受限并发分块，其他来源回退到单流。

## 2. 架构方案

AutoGet 提供独立的 `auto-get-download` crate，复用服务的单文件引擎、分块协调、检验与发布。安装器传入 HTTP 客户端、签名索引声明的长度和摘要以及进度回调。AutoMan 负责索引信任、允许的 HTTPS 跳转、运行时检查和后续激活。

## 3. 技术栈

Rust、reqwest、Tokio、SHA-256。新增依赖以 AutoMan 的兄弟检出路径解析，Core 无 SQLite、AutoGet 后台进程或图形依赖。

## 4. 需求分析与背景调查

- AutoGet `ec841ef` 的 `download_core::download` 只提供单流。服务的 `engine.rs`、`segments.rs` 已实现 Range 协商、强 ETag、分块限流和断点检查；现有分块探测遇到跳转会回退。
- AutoMan [签名制品安装设计 §3.1](../../../auto-man/docs/design/auto-install-unified-base.md#31-签名静态索引与预编译制品拉取) 早已计划复用 AutoGet。现行接口见 [AutoPacs PLAN-002](../../../auto-pacs/docs/plans/002-signed-artifact-cli.md) 和 [安装规范](../../../auto-man/docs/specs/software/install-provider.md)。提交 `f0aaca4` 为 AutoMan 接入基线，AutoPacs 安装布局记录基线为 `2fc78de`。
- 真实 AutoScape v0.1.0 Release 的单字节请求收到 GitHub 302 和 CDN 的 206，响应含强 ETag 与 `Content-Range: bytes 0-0/55808897`。
- 用户授权完成库验证及 AutoMan 下载模块接入。AutoGet 从独立 `D:/autostack/auto-get` 的 `main` 开发。AutoMan 在现有 AutoPacs 002 实现 worktree 衔接，期间由一个写入者维持两个提交序列。

## 5. 详细设计

库入口接收受调用方管控的异步 HTTP client。对足够大的制品，最多四个分块请求使用已批准跳转后的 URL、强 ETag 和严格范围校验。服务原有 Range 跳转决策保持原样。收到不支持分块的响应或分块网络重试耗尽时，在剩余时限内从原 URL 发起单流下载，使用同一 client 和签名声明的字节边界。暂存由本次调用所有，失败后清理。制品整文件摘要通过后，才以不覆盖方式交回安装器。

AutoMan 的索引用现有 HTTPS 策略，制品 client 使用同一套代理解析和跳转许可。仅下载制品 ZIP 的实现切换到 AutoGet。继续从签名索引获得 SHA-256、解包后逐文件校验，沿用现有 TUI、JSON、宿主适配、安装根和启动器。不增加后台下载服务依赖。

### 规范增量

| ID | 目标 | 行为变化 | 验收 |
|---|---|---|---|
| SD-01 | `docs/specs/http-cli.md` §7 | 增加进程内制品下载库契约 | AC-01、AC-02 |
| SD-02 | `auto-man/docs/specs/software/install-provider.md` §7 | 制品下载复用库，保持 AutoMan 信任边界和错误契约 | AC-03 |

## 6. 测试设计

| ID | 验证内容 |
|---|---|
| V-01 | 本机受控 HTTP fixture 验证跳转后的分块范围、实际并发、单流回退、内容和报告进度；负例验证长度、摘要、拒绝的跳转和目标冲突。 |
| V-02 | 真实 AutoScape v0.1.0 预览签名索引与 GitHub CDN，检查有效代理连接记录、分块或单流模式、清理 ZIP、inventory 和 launcher。另用不可达和无效代理确认拒绝与错误提示。 |
| V-03 | 重跑受影响的 AutoGet HTTP 引擎和服务分块测试，以及 AutoMan 安装核心、Core CLI 套件。核对下载库依赖树。 |

## 7. 验收标准

- **AC-01** 库可离开桌面和下载服务运行，Range 受控并发与单流回退共用校验与发布条件。
- **AC-02** 超长、截断、摘要不符、重定向不受许可或目标冲突时不发布数据。进度对应实际落盘字节。
- **AC-03** 现有 `auto install` 使用库完成真实 Release 安装。代理设置、失败诊断、Core 模式、签名和解包完整性保持兼容。

## 8. 执行步骤

- [x] T-01 `owner_stage: work` 核对已实现能力、真实 Release Range 和 AutoMan 签名约束。V-01、V-02 基线。
- [x] T-02 `owner_stage: work` 提取 `crates/auto-get-download`，提供签名制品可用的库入口并通过 V-01。
- [x] T-03 `owner_stage: work` AutoMan 切换下载实现，运行 V-02、V-03，提交两仓实现。
- [ ] T-04 `owner_stage: review` 独立复核两仓提交、库边界与 V-01 至 V-03。

## 9. 复审记录

2026-12-10 · stage: new · PLAN-010 r1 · outcome: pass · next: work。语义基线为用户授权、AutoMan 安装设计 §3.1、AutoPacs PLAN-002 r5 和上述源码提交。

2026-12-10 · stage: work · T-01/T-02。AutoGet 库提交 `ee7bd79`。真实 Release 经直连、v2rayN HTTP 10809 和 SOCKS5 10808 均确认跳转后的 206 和强 ETag。独立库 fixture 验证四条范围请求存在实际重叠、Range 回退、文件内容和进度，单用例进程墙钟 3.258 秒。校验拒绝和不覆盖用例墙钟 0.108 秒。首次编译失败因不可变绑定多次赋值已修复，修复后定向准备 2.489 秒。临时证据根为 `D:/autostack/plan-artifacts/plan-010/`。

2026-12-10 · stage: work · T-02 最终代码基线 `65386ea`。`0222c93` 修正跨 crate 的接口可见性，并复验 AutoGet CLI 与服务。HTTP 分块在暂时性网络故障后耗尽重试时回退完整文件，保留签名校验。最终嵌入库定向测试墙钟为并发与回退 2.593 秒、拒绝与不覆盖 0.038 秒、耗尽分块重试后回退 3.976 秒、代理与绕过 0.097 秒。HTTP 引擎单元 7 项，执行墙钟 0.087 秒。AutoGet 服务定向 4 项，执行墙钟 5.060 秒。AutoGet CLI 12 项，执行墙钟 2.633 秒。服务与 CLI 准备 8.633 秒；库单元及常规集成准备 1.950 秒；代理用例单独准备 1.787 秒。

2026-12-10 · stage: work · V-02。AutoMan `8d86463` 配对 AutoGet `65386ea`。Full 候选 `auto.exe` 的 SHA-256 为 `016c035fa6b7a1c983c0fa307a40193ca12fe22f9754212adff3f9aee4e5e943`，最终准备墙钟 16.909 秒。真实 AutoScape 0.1.0 GitHub 制品经 v2rayN HTTP 10809 成功安装。观测到同一进程的四条代理 TCP 连接，安装任务记录四个分块，签名声明的 55,808,897 字节和 SHA-256 校验通过。已回读 inventory、验证 launcher 版本并确认清理 ZIP 和暂存。任务墙钟 193.830 秒，含整个探测脚本为 195.367 秒。先前 HTTP 试跑达到观察窗口 90 秒，另一次 SOCKS5 和直连尝试出现传输超时。独立环境下，无效代理返回 `invalid_argument`，不可达 HTTP 代理返回 `provider_unavailable`，均未安装载荷。证据位于 `release-v2ray-http-8ba955d5/`。

2026-12-10 · stage: work · V-03。AutoMan 的安装核心、任务存储、Nix 替身和 WinGet 替身分别通过 12、13、5、5 项，执行墙钟 0.746、0.560、1.043、1.528 秒。Core CLI `plan006_install_cli` 通过 6 项，执行墙钟 1.745 秒。预构建分别为 16.541 和 43.439 秒。该批制品基于集成时的库基线，覆盖既有宿主和结构化 CLI 行为；最终库新增的分块失败回退由最终库测试及配对 Full 候选覆盖。Python 安装事务 12 项执行与清理墙钟 1.228 秒。SDK 源归属和路径重写经定向核对，Core/Full 的锁与库依赖树已检查。全量发行打包留给交付阶段。发现与清理的各自耗时未单独采集。

2026-12-10 · stage: work · PLAN-010 r1 · outcome: pass · next: review。T-01 至 T-03 完成，AC-01 至 AC-03 已有工作阶段证据。实现基线为 AutoGet `65386ea` 与 AutoMan `8d86463`。AutoMan 工作树为 `C:/Users/zhaop/.codex/worktrees/pacs-002/auto-man`，分支 `codex/plan-002-signed-artifact-cli`。

## 10. 待澄清事项

库与客户端进入独立复审后再确定发布和 AutoOS 组合 pin。正式签名索引继续由 AutoPacs PLAN-001 交付。
