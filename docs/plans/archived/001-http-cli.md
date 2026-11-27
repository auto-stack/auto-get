---
plan_id: PLAN-001
status: archived
completion_kind: delivered
feature_name: AutoGet 下载架构与 HTTP CLI 首版
author: [Codex]
created_at: 2026-11-27
updated_at: 2026-11-27
plan_revision: 1
current_step: 6
total_steps: 6
supersedes_spec_components: []
new_spec_components: [docs/specs/http-cli.md]
touched_goals: []
---

# PLAN-001 · AutoGet 下载架构与 HTTP CLI 首版

## 0. 变更摘要

从 [AutoOS PLAN-081](../../../../auto-os/docs/plans/archive/081-auto-get.md) r2 迁入。独立仓初始化于 `D:/autostack/auto-get`，产品计划从 001 编号。原产品设计、调研和里程碑分别落在[下载架构](../../design/auto-get-download-architecture.md)与[产品路线](../../roadmap.md)。首版沿用已验证的 CLI 和测试。

## 1. 目标

- 从命令行下载一个 HTTP(S) URL 到本地，流式写入，支持 `-O`，可用退出码判断成功，失败时保留原文件。
- 交付底层库、持久任务服务、独立「下载」界面、嵌入式 FeaturePack 的产品设计。设计覆盖任务归属、并行、续传、协议识别、浏览器交接和跨 App 接入。
- 服务、UI、并发、断点续传、单文件分片、嗅探和其他协议按[产品路线](../../roadmap.md)独立立项。当前 CLI 独立运行。

## 2. 架构方案

`auto-get` CLI 使用同一 Cargo 包导出的 `download_core`，它使用 AutoLang 流式传输并负责验证响应、目标命名与发布。后续 AutoGet 拥有 `downloads-service`、桌面「下载」与 `downloads-fpack`。AutoOS 负责注册、policy 签发和多 App 验收，AutoUI 负责通用 daemon 托管。[四层职责与 App 接入](../../design/auto-get-download-architecture.md)

### 后续 UI 实施参考

- [完整下载中心 v2](../../design/assets/auto-get-download-center-v2.png)用于独立应用。左侧按来源 App 切换，顶部按状态筛选，队列和任务详情显示来源 App。
- [简洁下载概览](../../design/assets/auto-get-download-overview-v1.png)用于 FeaturePack 的紧凑列表。单列卡片展示文件名、状态、进度和当前操作。

## 3. 技术栈

Rust Cargo，复用 `a2r-std` 的 `transfer_download` 和 `transfer_wait_typed`。使用 `url`/ `percent-encoding` 解析 URL 及默认文件名，`tempfile` 处理隔离暂存和不覆盖发布。Cargo 从 `../auto-lang/crates/a2r-std` 读取依赖。Windows 验收使用预编译 CLI 与 Python 标准库回环服务器。

## 4. 需求分析与背景调查

用户要求参考 XDM、Notes 并先实现 wget 式下载。2026-11-27 明确迁入独立本地仓、重编计划编号，并在建立 GitHub 远端后继续提交与推送。AutoOS 原实现位于 `codex/os-081-dev@2ee5071`，计划迁移前正文见 AutoOS `fd62f4c:docs/plans/081-auto-get.md`。AutoLang 验证基线为 `8a61741ae`。

- 现有 HTTP 传输已支持增量写入与严格 Range 续传原语。传输选项 `on_exists:fail` 只在请求前检查，收据接受一般 2xx。CLI 在自有暂存目录内执行传输，只在收据表明是完整 200 时发布，最终使用不覆盖操作处理竞争。[AutoLang 文件传输契约](../../../../auto-lang/docs/specs/stdlib/design/http-file-transfer.md)
- XDM 提供产品功能参考。Notes 的构建时组件、健康版本门、受管凭据、单实例与双应用验收为 FeaturePack 参考。浏览器、Range、BitTorrent 和 HLS/DASH 的来源与选择见[下载架构](../../design/auto-get-download-architecture.md)。

## 5. 详细设计

- `auto-get URL [-O FILE]`，`-O FILE` 也可放在 URL 前，`--help` 输出用法。URL 必须是带主机且无内嵌凭据的 HTTP(S)，去除 fragment。默认从输入 URL 取末路径段并解码一次。目录 URL 取 `index.html`。拒绝分隔符、控制字符、Windows 设备名和有歧义的结尾，提示用 `-O`。显式路径的父目录必须已存在。
- HTTP 重定向沿共享客户端，目标名仍由输入 URL 或 `-O` 决定。仅完整 HTTP 200 发布。成功输出路径与字节数，退出码 0。调用错误 2，下载、文件或响应错误 1。错误输出不含 URL 查询串。
- 同父目录的私有暂存承载下载，发布不覆盖既有目标。网络或文件错误、截断、异常 206、竞争创建同名文件时保留既有文件，正常失败清理暂存。强制终止后的暂存回收由后续服务设计定义。
- 首版沿用共享内核默认 1 GiB 文件预算、10 分钟总时限和 60 秒空闲时限。库入口接收已校验的 URL 与输出路径，返回完成字节数或错误。

### 规范增量

| delta_id | 动作 | 目标 | 前后规则与理由 | 验收 |
|---|---|---|---|---|
| SD-01 | add | `docs/specs/http-cli.md` | 记录经验证的 CLI 输入、输出、发布、退出行为和支持范围 | AC-01–03 |

## 6. 测试设计

先用 `cargo build --locked` 生成 CLI，再执行 `python tests/test_cli.py target/debug/auto-get.exe -v --durations 0`。测试使用真实文件与回环服务器，逐项记录耗时。

| 用例 | 入口与判定 |
|---|---|
| C-01 | 默认文件名、Unicode `-O`、重定向、chunked 二进制、编码名与目录 URL。输出路径、文件内容和字节数一致 |
| C-02 | 404、未请求的 206、带 Content-Range 的 200、截断的 Content-Length。退出 1，最终目标缺席，正常清理暂存 |
| C-03 | 目标预存在、下载中途竞争创建目标。既有字节不变，退出 1，正常清理暂存 |
| C-04 | 无 URL、`file:`、URL 凭据、危险默认名、缺失 `-O` 值、`--help`。退出码匹配，拒绝时不发请求 |
| C-05 | 本地自签 TLS 失败且无目标，公开可信 HTTPS 下载与独立请求内容一致。人工证据单列 |

## 7. 验收标准

| ID | owner_stage | 可观察结果 |
|---|---|---|
| AC-01 | work | 架构与路线说明四层所有权、Notes 接线、首批 App 与协议阶段。AutoOS 迁移记录指向独立仓计划 |
| AC-02 | work | 从独立仓构建，C-01、C-04、C-05 验证下载、命名、退出、帮助与 HTTPS |
| AC-03 | work | C-02、C-03 区分完整文件、异常响应与目标竞争，验证失败清理及无覆盖 |
| AC-04 | review | 在 `auto-get` 独立仓核验绑定的提交与依赖、AC-01–03 和 SD-01 |
| AC-05 | merge | 审核通过后在本仓沉淀 CLI Spec、归档计划。桌面登记与跨 App 验收后续另立 AutoOS 计划 |

## 8. 执行步骤

有原生 TODO 工具时先登记 T-01 至 T-06，工作证据绑定本仓 `main`。

- [x] T-01 迁移设计和路线
  - owner_stage: work。落地 `docs/design/auto-get-download-architecture.md`、`docs/roadmap.md` 和本计划。AC-01。
- [x] T-02 迁移下载库、CLI 与测试
  - owner_stage: work。迁移 `Cargo.toml`、`Cargo.lock`、`src/`、`tests/test_cli.py`，依赖改为同层检出。AC-02–03。
- [x] T-03 独立仓重跑验收
  - owner_stage: work。从本仓根构建并运行 CLI 测试，记录依赖与结果。AC-02–03。
- [x] T-04 确立独立仓首个提交
  - owner_stage: work。用户建立 GitHub 远端后继续提交与推送，并将当前证据绑定到实现提交。AC-02–03。
- [x] T-05 复审首版
  - owner_stage: review。复核本仓提交、AutoLang 版本、验收证据与 SD-01。AC-04。
- [x] T-06 沉淀与归档
  - owner_stage: merge。沉淀 CLI Spec，按复审结果归档。AC-05。

## 9. 复审记录

- 2026-11-27 · AutoOS PLAN-081 r2 · 原 work 通过，代码 `2ee507199a4f0e140f3529f1c1d783187822fdfc`，AutoLang `8a61741ae6bea798a92121b63bdbf790eaf76a64`。Windows MSVC dev 构建 51.244 秒，7/7 CLI 测试 0.512 秒，单例 0.031–0.142 秒。本地自签 TLS 被拒（0.078 秒），公开可信 HTTPS 取得 3,215 字节，与独立请求的 SHA256 `a8660fa4f47bd5e3db1cd5d5baad983d8b6f3f1e8a1a04b8552f3c2ce8f33c18` 一致（1.825 秒）。
- 2026-11-27 · PLAN-001 r1 · 从独立仓根执行 `cargo build --locked --offline`（Windows MSVC dev，47.597 秒）、`cargo fmt --check` 和 CLI 套件（7/7，0.483 秒，单例 0.032–0.104 秒），均通过。AutoLang 同层检出为 `8a61741ae6bea798a92121b63bdbf790eaf76a64`。CLI 源码、测试和锁文件与原实现字节一致，复验产物 SHA256 `c1948a85c17773d169ff26047f0b9219f1f067490eec52dee83524e4bb8208f8`。本地自签 TLS 仍被拒（0.065 秒），公开可信 HTTPS 下载与原独立参考 SHA256 一致（0.895 秒）。首个提交待办。
- 2026-11-27 · stage work · PLAN-001 r1 · pass · next review（T-05）。独立仓 `D:/autostack/auto-get`，分支 `main`，实现与验收绑定首个提交 `c41dd3051c5fa72c725701e02347f5a98f9066d0`。该提交已推送到 `git@github.com:auto-stack/auto-get.git`，本地 `main` 跟踪 `origin/main`。AC-01–03 证据见上。
- `stage: review | review_scope: final | reviewer_identity: execution-session (independent context unavailable; reconstructed from committed artifacts and live command output) | plan_id: PLAN-001 | plan_revision: r1 | outcome: pass | worktree_path: D:/autostack/auto-get | branch: main | reviewed_commit: c41dd3051c5fa72c725701e02347f5a98f9066d0 | base_commit: none (initial repo commit) | dependency_revisions: auto-lang@8a61741ae6bea798a92121b63bdbf790eaf76a64 | spec_inputs: new_spec_components=[docs/specs/http-cli.md], supersedes_spec_components=[], touched_goals=[] | acceptance_results: AC-01=pass (architecture+roadmap+AutoOS 081 migration pointer), AC-02=pass (C-01/C-04 live 7/7 pass; C-05 reused from c41dd3051c5fa72c725701e02347f5a98f9066d0 / binary SHA256 c1948a85c17773d169ff26047f0b9219f1f067490eec52dee83524e4bb8208f8), AC-03=pass (C-02/C-03 live pass, no overwrite & temp cleanup verified), AC-04=pass (SD-01 target docs/specs/http-cli.md, no legacy ledger writes) | pending_closeout_gates: T-06 merge/spec/archive | findings: none | evidence: cargo fmt --check (0.196s, exit 0), cargo build --locked --offline dev (0.311s, exit 0, SHA256 c1948a85c17773d169ff26047f0b9219f1f067490eec52dee83524e4bb8208f8), python tests/test_cli.py target/debug/auto-get.exe -v --durations 0 (7/7 pass, 0.502s runner / 0.716s total; max case 0.126s <= 10.000s: test_encoded_filenames_and_directory_urls=0.126s, test_failed_or_partial_responses_never_publish=0.096s, test_default_name_and_redirect_keep_the_requested_name=0.065s, test_destination_created_during_download_is_preserved=0.065s, test_usage_errors_and_help=0.062s, test_chunked_response_and_unicode_output=0.057s, test_existing_destination_preserved_without_request=0.031s; no implicit build in tests/test_cli.py) | next: merge`
- `stage: goal | plan_id: PLAN-001 | plan_revision: r1 | round: 1 | from: review | to: merge | status: reviewed | outcome: pass | worktree: D:/autostack/auto-get | commit: c41dd3051c5fa72c725701e02347f5a98f9066d0 | next: merge`
- `stage: merge | key: PLAN-001:r1 | outcome: pass | prepared: worktree=D:/autostack/.wt/get-001/auto-get branch=plan-001-spec target=docs/specs/http-cli.md delivery_commit=69c4e78dda5b419d32ed5e84bfae9049a4ef1535 | landed: main --ff-only to 69c4e78dda5b419d32ed5e84bfae9049a4ef1535 | canonical_verified: docs/specs/http-cli.md SHA256=D56CF0BA5A644C3DF6441616E922E0CA4D706EECAE791908745310F4FAAC8F1B | archived: docs/plans/archived/001-http-cli.md completion_kind=delivered commit=795720b | cleaned: wt-guard clean, worktree D:/autostack/.wt/get-001/auto-get removed, branch plan-001-spec deleted, empty group dir D:/autostack/.wt/get-001 removed, no plan-artifacts/plan-001 scope created | deployment_observation: target/debug/auto-get.exe (SHA256 C1948A85C17773D169FF26047F0B9219F1F067490EEC52DEE83524E4BB8208F8) is dev build only; no release/production binary affected`
- `stage: goal | plan_id: PLAN-001 | plan_revision: r1 | round: 1 | from: merge | to: done | status: archived | outcome: pass | worktree: D:/autostack/auto-get | commit: 69c4e78dda5b419d32ed5e84bfae9049a4ef1535 | next: done`

## 10. 待澄清事项

- 首版无待澄清事项。独立复审和 Spec 沉淀分别由 T-05、T-06 承接。
