---
plan_id: PLAN-005
status: archived
completion_kind: delivered
feature_name: AutoGet CLI 多 URL 与输入清单
author: [Codex]
created_at: 2026-11-30
updated_at: 2026-11-30
plan_revision: 1
current_step: 5
total_steps: 5
depends_on: [PLAN-001]
supersedes_spec_components: [docs/specs/http-cli.md]
new_spec_components: []
touched_goals: []
---

# PLAN-005 · AutoGet CLI 多 URL 与输入清单

## 0. 变更摘要

扩展 `auto-get` 命令，接受多个位置 URL 及 `-i FILE` UTF-8 清单，继续复用单文件传输与不覆盖发布。

## 1. 目标

- 同一条命令可以下载多个 HTTP(S) URL，也可以读取每行一个 URL 的本地文本文件。
- 保持单 URL、`-O`、安全默认文件名和单文件 CLI 的出口约定。批量传输失败反馈可定位，后续条目继续尝试。

## 2. 架构方案

在 [src/main.rs](../../../src/main.rs) 先收集和校验全部下载项，再依次调用现有 `download_core::download`。本计划独立于 PLAN-004 桌面托管。

计划和进度位于 AutoGet `main`。实施拟用 `D:/autostack/.wt/get-005/auto-get`、`codex/get-005-dev`，同组 AutoLang 真实 detached 依赖。

## 3. 技术栈

沿用 Rust CLI、现有 `Source` 校验、流式落盘和退出码。真实回环 HTTP 通过已有 [tests/test_cli.py](../../../tests/test_cli.py) 测试，先构建产物再运行。

## 4. 需求分析与背景调查

用户于 2026-11-30 要求新增多 URL 与每行一个 URL 的输入文件。基线 AutoGet `5c15cee`，见 [PLAN-001](001-http-cli.md) 与 [HTTP CLI 规范](../../specs/http-cli.md)。基线的 `parse_args` 只接受一个 URL。服务的并发调度属于独立入口。

## 5. 详细设计

- 语法 `auto-get [URL ...] [-i FILE] [-O FILE]`，实际至少一个 URL，`-i` 与 `-O` 各最多一个。两种输入可合用，位置参数按给定顺序先处理，再处理清单行。
- 清单采用 UTF-8，接受文件开头 BOM、CRLF、空行和行首尾空白。逐行使用同一 URL 与默认名校验，错误带 1 起始行号，诊断不含原始 URL。清单 I/O 错误退出 1，无效编码、用法或无有效条目退出 2。
- 当有效条目恰好一个时允许 `-O`；多个条目与 `-O` 组合退出 2。用法错误必须在任何请求前返回。
- 逐项顺序传输，使用同一安全文件名判断和不覆盖发布。某项传输失败或发生目标冲突后，后续项继续。全部成功退出 0，任一传输失败退出 1，失败诊断带条目位置及目标名。单 URL 的成功和失败输出保留既有结构。

| delta_id | 动作 | 目标 | 验收 |
|---|---|---|---|
| SD-01 | modify | `docs/specs/http-cli.md` | 记录批量输入、处理顺序、命名、继续执行及退出码（AC-01–03） |

## 6. 测试设计

使用 `cargo build --locked --offline --bin auto-get` 显式准备 CLI，随后 `python tests/test_cli.py target/debug/auto-get.exe -v --durations 0`。

| 用例 | 判定 |
|---|---|
| C-01 | 两个位置 URL、UTF-8 BOM/CRLF 清单和合用，核对实际请求顺序与所有目标字节 |
| C-02 | 只有一个清单 URL 时 `-O` 可用。多条 + `-O`、无 URL、无效清单行、无效编码及缺失文件均在发请求前退出 |
| C-03 | 404 与同名冲突不改变已保存结果，后续 URL 仍完成，退出 1，错误不含 URL query |
| C-04 | 原有 CLI 用例全过，单项诊断及默认命名仍适用 |

## 7. 验收标准

| ID | owner_stage | 可观察结果 |
|---|---|---|
| AC-01 | work | C-01、C-02，通过位置 URL 和清单得到预期下载结果与处理顺序 |
| AC-02 | work | C-03、C-04，失败继续、同名保护、退出码与脱敏正确 |
| AC-03 | work | `cargo fmt --check` 通过，README 与 SD-01 和程序一致，所有新增用例实测不超过 10 秒 |
| AC-04 | review | 独立复核实现、测试证据及 SD-01 |
| AC-05 | merge | 核对实现与规范，按本仓流程合入归档 |

## 8. 执行步骤

有原生 TODO 工具时先登记下列任务。

- [x] T-01 实现 CLI 批量解析与执行
  - owner_stage: work。修改 `src/main.rs`，复用已有传输。关联 AC-01、AC-02。
- [x] T-02 验证真实下载与回归
  - owner_stage: work。扩充 `tests/test_cli.py`，构建真实二进制并验证 C-01–04。
- [x] T-03 更新使用说明并交接
  - owner_stage: work。补 README、准备 SD-01，提交实现并记录版本和实测。AC-03。
- [x] T-04 独立复审
  - owner_stage: review。依赖 T-03，按 AC-04 交付复审结论。
- [x] T-05 合入与归档
  - owner_stage: merge。依赖 T-04，按 AC-05 核验、合入并归档。

## 9. 复审记录

- 2026-11-30 · stage new · PLAN-005 r1 · pass · next work T-01。已授权计划内 CLI 实现和验证。
- 2026-11-30 · stage work · PLAN-005 r1 · pass · next review T-04。AC-01–03、C-01–04 已通过。实施树 `D:/autostack/.wt/get-005/auto-get`，分支 `codex/get-005-dev`，base `5c15cee`，code `0fce0bdb95f0c2d87597a45f9a0cded47764020a`，AutoLang `8a61741ae6bea798a92121b63bdbf790eaf76a64`。Windows dev CLI SHA256 `b91a4d24be29067c5b2c129e28bbf93f94b2bb0c9c29448648deb42753c6b02a`。

| 实际入口 | 结果 | 耗时 |
|---|---|---|
| `cargo build --locked --offline --bin auto-get` | 退出 0，显式准备 CLI | 25.964 秒 |
| `python tests/test_cli.py target/debug/auto-get.exe -v --durations 0` | 12/12，7 个原有用例与 5 个新增用例，使用预编译 CLI | runner 1.282 秒，shell 总计 1.547 秒，单独发现时间未测 |
| `cargo fmt --check` 与 `git diff --check` | 均退出 0 | 合计 0.235 秒 |

| 新增用例 | 实际行为 | 耗时（dev，含设置和清理） |
|---|---|---|
| `test_multiple_urls_in_one_invocation` | 两项按顺序请求并落盘 | 0.109 秒 |
| `test_input_file_accepts_utf8_bom_crlf_and_blank_lines` | Unicode 清单路径、BOM、CRLF、空行、两文件字节一致 | 0.141 秒 |
| `test_positional_urls_precede_file_urls_and_single_file_item_allows_output` | 合用顺序及单行 `-O` | 0.171 秒 |
| `test_invalid_input_and_ambiguous_output_fail_before_download` | 无请求、无输出，诊断行号和退出码正确 | 0.095 秒 |
| `test_batch_continues_after_http_failure_and_output_collision` | HTTP 404 与目标冲突保留文件、继续后续项目，出口为 1 | 0.191 秒 |

- 2026-11-30 · stage review · review_scope final · PLAN-005 r1 · pass · next merge T-05。实现会话复审，从提交、冻结 diff 和实际进程重建证据。实施树 `D:/autostack/.wt/get-005/auto-get`，分支 `codex/get-005-dev`，base `5c15cee59b6c97d66f17dcb8dac72bcc0349616f`，reviewed `0fce0bdb95f0c2d87597a45f9a0cded47764020a`，AutoLang `8a61741ae6bea798a92121b63bdbf790eaf76a64`。SD-01 受检源 SHA256 `e5b03b82bf95b260d93d332c2f72cb4531c301a0ceecd6d4f5c4c1f331ba9edc`。AC-01 通过 C-01/02 及空清单保留单 URL 的正控。AC-02 通过 C-03/04 及后续 URL 目标名无效时首请求未发送的负控。AC-03 的 README、规范行为和时间限制均核对通过。AC-04 复审通过，无阻塞发现。合入时补单文件与批量能力的来源说明。AC-05 尚待落地和归档。

| 复审入口 | 结果 | 耗时 |
|---|---|---|
| `python tests/test_cli.py target/debug/auto-get.exe -v --durations 0` | 12/12，复用并核对工作阶段 CLI SHA256，测试路径无编译 | runner 1.131 秒，shell 1.323 秒 |
| 两个补充 CLI 用例 | 第二个位置 URL 的文件名含编码斜杠时退出 2，零请求、零文件（0.058 秒）。全空 UTF-8 BOM 清单加一个位置参数与 `-O` 仍成功（0.078 秒） | runner 0.136 秒 |
| `cargo fmt --check` 与冻结 diff 空白检查 | 退出 0 | 合计 0.323 秒 |

五个新增持久用例按上表同序重测为 0.094、0.110、0.222、0.062、0.127 秒，均低于 10 秒。本阶段未重新构建 CLI。发现阶段时间未单列。

- 2026-11-30 · stage merge · PLAN-005:r1 · prepared/landed/canonical_verified。已复审实现 `0fce0bdb95f0c2d87597a45f9a0cded47764020a` 之后仅完善规范来源说明，交付提交 `92e57e290d08de9a1dd9f433305db3ea3700f34e`。`git rebase main` 无改写，实施树 guard 通过，`git merge --ff-only codex/get-005-dev` 快进至该交付提交。主检出的 `docs/specs/http-cli.md` SHA256 为 `5d858f0e55cad17082c353250b421772bae0a3e22b439ad4fd2284105b3323a7`，与准备版本一致。

| 合入验证入口 | 结果 | 耗时 |
|---|---|---|
| 主检出 `cargo build --locked --offline --bin auto-get` | 退出 0，AutoLang `9ebc62dafbd5712ac3aafff7edad8bfe51bfac55` 的根 Cargo.toml 与 `crates/a2r-std` 对 8a61741ae 无差异，CLI SHA256 `2e16e22364341cb4313dfef8fb80f4f47a7f3708f579afb7e8b1335ee6fbca07` | 4.419 秒。等待其他 AutoUI 构建的时间未单独计时 |
| 主检出 `python tests/test_cli.py target/debug/auto-get.exe -v --durations 0` | 12/12，现有套件；五个新增持久用例按原表顺序为 0.126、0.110、0.156、0.125、0.117 秒 | runner 1.183 秒，shell 1.410 秒 |

- 2026-11-30 · stage merge · PLAN-005:r1 · pass · archived/cleaned。归档提交 `7516b211c98c76f31ec751f7d5e84492249f9fff`，位置 `docs/plans/archived/005-cli-batch-input.md`，交付类别 delivered，链接及规范哈希已核对。AutoGet 和 AutoLang 两个 005 工作树分别通过 `wt-guard.ps1` 后移除，已合分支 `codex/get-005-dev` 和组目录已清理。唯一暂存稿归属已核实，删除 `plan-artifacts/plan-005` 并登记关闭记录。PLAN-004 和路线图在途改动继续保留。本轮重建了主检出的 dev CLI。

## 10. 待澄清事项

- 本计划无阻塞决定。
