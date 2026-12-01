---
plan_id: PLAN-009
status: execution_done
feature_name: AutoGet HLS 点播下载首版
author: [Codex]
created_at: 2026-12-02
updated_at: 2026-12-02
plan_revision: 1
current_step: 6
total_steps: 8
depends_on: [PLAN-002, PLAN-003, PLAN-004, PLAN-006]
supersedes_spec_components: [docs/specs/downloads-service.md, docs/specs/download-center-and-featurepack.md]
new_spec_components: []
touched_goals: []
---

# PLAN-009 · AutoGet HLS 点播下载首版

## 0. 变更摘要

在 AutoGet 下载中心粘贴一个 HLS 点播清单地址，选择清晰度和音轨后下载。所选音视频分片在同一条任务下并行传输，暂停或重启后可复用已验证的分片，最后合成一个可离线播放和定位的 MP4。

## 1. 目标

- 首版接受用户有权下载、无需会话授权且未加密的 HTTP(S) HLS 点播。覆盖单清晰度媒体清单、多清晰度主清单和独立音轨。首版输出 H.264 视频与 AAC 音频的单个 MP4，保留源编码。
- 选择提交、分片下载、暂停、继续、重试、合并及发布沿用同一任务 ID。下载中心可以查看已完成分片数和合并阶段，取消后停止传输及本地封装。
- AutoGet 独立仓承担服务、下载中心及 Windows 发布件。DASH、AutoScape 媒体发现、会话授权、字幕和直播录制见[产品路线](../roadmap.md)。加密清单和 DRM 内容在首版明确拒绝。

## 2. 架构方案

AutoGet 负责联网、清单解析、选择、调度、分片与恢复。FFmpeg/ffprobe 作为受管子进程，读取任务自有暂存，完成本地封装与检查。现有下载服务继续持有任务、授权和发布状态，下载中心通过同一受管代理发起 HLS 任务。旧任务记录和 HTTP、BT 分派保持兼容。

实现与复审顺序使用 `D:/autostack/auto-get` 独立 clone 的 `main`。本计划验证独立 Windows 发布件及既有 FeaturePack 合同。AutoOS 组合使用父仓 gitlink 所选版本，装配更新及系统桌面验收遵循父仓的产品交付流程。

## 3. 技术栈

服务沿用 Rust、Tokio、现有 HTTP 客户端与 SQLite。HLS 准入按 RFC 8216 约定的播放列表、初始化段、分段范围与音轨关系。以解析库与代表性清单做有限试验后确定依赖，固定已纳入支持矩阵的标签与失败分支。 [RFC 8216](https://www.rfc-editor.org/rfc/rfc8216.html)

封装首选 FFmpeg stream copy，使用 ffprobe 查看封装后的流、编码、时长和时间戳。T-01 在 Windows 固定可检验的发行件、摘要、来源及许可证材料，验证离线封装、错误退出、超时和进程退出。 [FFmpeg 文档](https://ffmpeg.org/ffmpeg.html#Streamcopy) · [ffprobe 文档](https://ffmpeg.org/ffprobe.html)

## 4. 需求分析与背景调查

- AutoGet 起草基线 `5e4b0e41e7d64679a75c560f1f3b966501a1e6aa`。[GET-006](archived/006-http-single-file-parallel-ranges.md) 已交付 HTTP 分片、校验与安全发布。[GET-008](archived/008-bittorrent-downloads.md) 有新增协议的能力发现、选择和受管进程先例。[GET-007](archived/007-browser-download-handoff.md) 提供 AutoScape 普通文件交接，流媒体首版使用独立的手工入口。
- [service.rs](../../src/service.rs) 已按来源协议分派任务，调度仍须核对 HLS 多来源请求的预算。[store.rs](../../src/store.rs) 负责状态和启动恢复。[publish.rs](../../src/publish.rs) 提供 `publish_staged` 与 `resolve_pending_publish`，HLS 产物遵循单文件发布合同。[app.at](../../src/front/app.at) 与 [downloads_store.at](../../src/front/downloads_store.at) 已承载下载中心的显式来源选择和任务详情。
- [下载产品架构](../design/auto-get-download-architecture.md) 把 HLS/DASH 列为独立媒体适配器。起草时 AutoOS `apps/auto-get` gitlink 固定在 `43eb78f5d80d15222619d5e33b1f2a0b1df56c01`，早于本计划基线。T-01 回读组合 pin，交付回执分别记录独立产物与组合版本。
- 用户要求继续规划后续下载能力并点名流媒体视频。本轮范围为 AutoGet 计划与产品路线图。

## 5. 详细设计

### 5.1 准入、预览与选择

- 下载中心提供显式的 HLS 入口。解析 HTTP(S) 清单内容，支持直接媒体清单与主清单所引用的选定变体和音轨。首版以所选轨道都具有 `EXT-X-ENDLIST` 且为完整有限点播为准。预览显示可选清晰度和音轨语言，默认值可见，确认前只拉取必要清单。若源发生变化导致确认项已失效，提示重新预览。
- 首版覆盖 MPEG-TS 和使用 `EXT-X-MAP` 的 fMP4。T-01 冻结独立音轨封装、`EXT-X-BYTERANGE`、时间线 discontinuity 等边界的支持矩阵。范围未获验证时明确拒绝。开放清单、加密轨道、超预算和不支持的编码提供可区分错误。清单遗漏编码时以本地媒体探测裁决。
- 预览、查看、确认与既有服务鉴权和主体隔离一致，按主体与请求 ID 去重。新增可发现的 HLS 能力和显式导入、查看与确认合同，待 T-01 冻结字段和命名。相对 URI 按所在清单的最终 URL 解析，每次重定向重新执行访问策略，限制协议、网络目标、重定向次数和清单深度。首版不接收浏览器凭据，日志和回执不保存 URL 查询凭据。

### 5.2 并行传输与续传

- 每条任务冻结清晰度、音轨、分片顺序及初始化段的关联，按全局、任务及实际来源预算调度请求。用户可先看到已下载分片数，字节总量有可靠值时显示字节进度。设置超时、重试、请求体/清单大小、分片数及暂存上限，带宽和磁盘不可无限增长。
- SQLite 持久化轨道、分片序号、资源 URI（含必要的可续传引用）、范围、初始化段关联、远端验证信息及本地分片校验。先可靠写入暂存再提交校验点。重启或继续时核对所选清单与本地、远端证据，复用仍可信的完整分片。证据不足的分片重取。轨道、范围或时间线的变化使旧世代失效时重新取得一致清单或要求用户重选，进度随实际保留的数据更新。首版承诺分片级恢复，分片内的未完成字节可以重新获取。
- 暂停停止新增请求并保留有效暂存，继续沿原任务恢复。取消停止该任务的请求与受管子进程，清理自有暂存。任务版本控制拒绝迟到的传输或封装结果，使用既有发布提交点裁决取消与完成的竞争。

### 5.3 本地封装与发布

- AutoGet 根据校验后的本地分片和时间线生成封装输入，子进程仅可访问任务自有、已核验的本地文件。输入路径和参数由服务生成，媒体工具禁用网络协议。音视频按所选轨道显式映射，经 stream copy 输出到与目标同卷的暂存文件。封装暂停或重启后可以重跑本地步骤。
- 发布前核对清单分片齐全、范围和长度一致、本地校验匹配，并用 ffprobe 验证选中的音视频流、时长及时间戳。T-01 固定时长和音画同步的可测误差，测试另抽查实际解码。HLS 没有可用的源端校验值时，回执分别说明本地传输完整性与媒体可播放性。
- 利用单文件的持久化发布证明及不覆盖发布，路径经过现有目录授权与文件名规则。完成前不显示最终文件。封装失败、同名冲突或发布窗口重启均有确定状态及恢复规则。完成后使用下载中心现有入口定位文件。

### 规范增量

| delta_id | 动作 | 目标 | 交付前后规则及理由 | 验收 |
|---|---|---|---|---|
| SD-01 | modify | `docs/specs/downloads-service.md` | 服务在 HTTP 和 BT 之外新增 HLS 能力、预览和确认、请求预算、分片身份证明、跨重启恢复、本地媒体校验及发布与定位接口。 | AC-01–05 |
| SD-02 | modify | `docs/specs/download-center-and-featurepack.md` | 下载中心增加 HLS 导入、画质与音轨选择、单任务进度和已发布 MP4 的 Explorer 选中，旧服务按能力声明展示对应入口。 | AC-01、AC-05 |

## 6. 测试设计

以下为待实施的用例。使用预构建服务与媒体工具、固定的合成视频和本机隔离 HTTP 夹具。夹具允许观测每项请求、并发、重试、轨道、分片哈希及输出内容。生产默认访问策略与测试通过显式配置隔离。使用可同步的暂停、服务退出和发布屏障，记录单例耗时，常规单例目标在 10 秒内。

| 用例 | owner_stage / AC | 可观测结果 |
|---|---|---|
| V-01 | work / AC-01 | 单清晰度、多清晰度、默认或用户选择的独立音轨均可确认。确认前无载荷，相同请求 ID 只创建同一任务，其他主体不可查看或确认。 |
| V-02 | work / AC-02 | 加密、开放清单、非准入编解码、越界清单及跳转到禁用目标均按合同拒绝。用夹具请求日志核对合法跨来源清单和分片遵守每来源与全局并发上限。 |
| V-03 | work / AC-03 | 暂停、服务实际退出和再启动后沿同一 ID 完成。用请求计数证明可信分片复用，篡改缓存、弱验证器和远端重发同 URI 均有响应，改变初始化段或时间线后产物只包含一代内容。 |
| V-04 | work / AC-04 | 代表性 TS 与 fMP4、独立音轨产物能抽样实际解码，音画与选择相符。工具缺失或退出、分片损坏、合并取消、发布窗口重启及已有文件冲突不会产生错误完成或覆盖。确认工具未发出网络请求。 |
| V-05 | work / AC-05 | Windows 独立下载中心真实导入、选择、暂停、继续、观察合并并定位 MP4，断网后播放。验证旧库与旧服务的能力发现、HTTP 下载、`aget`、BT、GET-007 交接及 Vue/VM FeaturePack 入口。 |

## 7. 验收标准

| ID | owner_stage | 验收 |
|---|---|---|
| AC-01 | work | V-01 证明 HLS 主清单和媒体清单均可准入，确认时冻结所选轨道，同一任务贯穿并保持主体隔离。 |
| AC-02 | work | V-02 证明不支持的输入有确定失败、重定向与网络目标受策略约束，合法分片实现有界并行。 |
| AC-03 | work | V-03 证明暂停和重启复用可信分片，坏片与远端变化可识别，输出不混入其他版本。 |
| AC-04 | work | V-04 证明预期轨道可播放、待发布字节可追溯，工具退出、取消和发布冲突得到安全裁决。 |
| AC-05 | work | V-05 证明 Windows 下载和定位闭环，旧协议及宿主入口兼容。 |
| AC-06 | review | 绑定提交、发布件、媒体夹具与拟议规范增量，独立复核版本切换、子进程边界和发布恢复。 |
| AC-07 | merge | 复核发布件与许可清单，将已审增量沉淀到规范并归档。记录供 AutoOS 装配选用的交付版本。 |

## 8. 执行步骤

有原生任务跟踪工具时，开工前登记下列任务 ID。

- [x] T-01 冻结首版媒体合同
  - owner_stage: work。用 Windows 上预构建的 TS、fMP4 和独立音轨样例验证本地封装、播放、封装进程停机及无网络行为。留下支持矩阵、明确的上限、错误与持续时间容差、版本/来源/摘要/许可回执。若任一目标形态无法满足 AC，回写结果供复审范围。
  - 2026-12-02 Windows 实测，选择 Gyan 8.1.2 Essentials Windows x64、GPL-3.0 构建。GitHub 资产 ID 459496605，.7z SHA-256 e25b682664025d49034c981afb4bae36238a40f29a3cc1c713ad9a8b5b3528f6。ffmpeg.exe 1326dde4c84ff1f96fe6b8916c5bed29e163e9b5dccf995f6f3db069d143ec5e，ffprobe.exe b49ccc7c6547b141ad5a2f6ec69cc04323d7133d7704d70b331b904c63eecb07，附带 LICENSE。 [发行来源](https://github.com/GyanD/codexffmpeg/releases/tag/8.1.2)
  - 用 `D:/autostack/plan-artifacts/plan-009/probe.py` 预生成 3 秒样例并实测封装、探测、完整解码。TS 3.029333 s（运行 0.414 s），fMP4 3.021333 s（0.066 s），独立音轨 3.021333 s（0.065 s）。三者都是 H.264/AAC。媒体输入的协议白名单拒绝回环 HTTP，进程回收接入 Windows Job 后由 V-04 验证。
  - 冻结 H.264/AAC、TS、固定初始化段的 fMP4、同时间线独立 AAC 音轨。拒绝 byte-range、discontinuity 与不支持的新标签。源端强 ETag + 本地 SHA-256 为原片复用依据。每清单 1 MiB，每任务 4096 个分片及初始化对象、4 GiB 载荷和最多 4 个并发请求，沿用全局和实际 origin 预算。时长容差 0.5 s，音视频开始时间差容差 0.25 s。
- [x] T-02 接入预览、确认与能力发现
  - owner_stage: work。依赖 T-01。扩展现有受管 API、来源分派与存储，落实所选轨道、鉴权、请求幂等及失败原因。走 V-01、V-02。
  - `src/hls.rs` 验证清单及选择。`/api/hls/preview` 返回按凭据主体绑定的清单版本、画质和音轨。`/api/hls/confirm` 按同一请求 ID 幂等创建任务并事务写入所选轨道。`/api/hls/get` 返回进度。V-01 检查确认前只下载清单、回放及跨主体拒绝。V-02 检查加密、直播、超限、非准入编解码、字节范围和禁用跳转。
- [x] T-03 接入分片调度和跨重启恢复
  - owner_stage: work。依赖 T-02。接入 `src/service.rs` 与 `src/store.rs` 的调度和版本管理，建立任务自有媒体暂存。走 V-02、V-03。
  - `src/hls_net.rs` 按实际来源获取共享额度，逐跳验证地址并固定 DNS 结果。`src/hls_service.rs` 下载、刷盘、按任务写入 SQLite 分片证明。V-03 真正停止服务后重启并恢复原 ID，用 HTTP 请求日志证明强 ETag 分片免重复传输。覆盖弱 ETag、同 URI 内容更新、本地 SHA-256 损坏和 init 引用变化。
- [x] T-04 接入本地封装、校验和发布
  - owner_stage: work。依赖 T-01、T-03。由服务管理媒体工具，复用 `src/publish.rs` 的单文件发布能力。走 V-04。
  - `src/hls_mux.rs` 只把服务生成的本地播放列表交给 FFmpeg。音视频 stream copy 后探测编码、尺寸和时长。Windows Job 在服务退出时回收工具，暂停后等待进程退出再回执。V-04 以解码、故障注入和真实文件字节验证坏片拒绝、已发布文件的重启识别与同名不覆盖。
- [x] T-05 接入下载中心和 Windows 产物
  - owner_stage: work。依赖 T-02–04。接通 `src/front/`、`src/back/` 的 HLS 入口和进度，核验 `scripts/release.py` 的媒体工具分发与能力发现。走 V-05。
  - Windows 上以当前 Vue 静态构建和实际 VM API 代理操作下载中心。选择 160×90 法语音轨、暂停、继续，下载完成后由 Explorer 严格选中 MP4 路径。停止本地媒体源后，用 FFmpeg 完整解码并用 Chromium 播放本地文件，确认视频尺寸和时钟前进。合并阶段由服务验证状态及封装进程核对。文件定位改用 Windows Shell 的真实选中项接口，沿用此前代理入口。
  - `scripts/release.py pack` 以 Windows debug 产物组装 `0.1.0+20fab88`，显式选择 FFmpeg 发行包根目录。`verify` 校验 36 件产物和实际托管 health 的 `autoget.hls/1`。包回执 `D:/autostack/plan-artifacts/plan-009/package/auto-get-0.1.0+20fab88/release-manifest.json`，SHA-256 `f3a4c4a071f4bd1de6e137a3abeb3c96a09ac931b180ba28e008b71a0b5d9bcf`。
- [x] T-06 回归并记录交付证据
  - owner_stage: work。依赖 T-03–05。跑 V-01–05、AutoGet `cargo test --lib` 及现有 `tests/test_service.py`、`tests/test_cli.py`、`tests/test_hosting.py`、`tests/test_bittorrent.py`、`tests/test_dual_track.py` 对应回归，保留请求、任务版本、媒体检查与真实界面证据。
  - 工作阶段证据见下表。受影响旧协议模块沿用预构建依赖，单独执行。工作阶段用量与复审阶段的统一回归分别计入。
- [ ] T-07 独立复审
  - owner_stage: review。依赖 T-06。逐项复核 AC-01–06，绑定代码、发布件与规范增量。
- [ ] T-08 合入规范和归档
  - owner_stage: merge。依赖 T-07。按审定版本归档，留下发布件和组合装配所需回执。对应 AC-07。

## 9. 复审记录

### 2026-12-02 工作阶段交接

`stage: work | plan_id: PLAN-009 | plan_revision: 1 | outcome: pass | branch: main | next_responsible_role: review`

- 独立检出 `D:/autostack/auto-get`，起草基线 `5e4b0e41e7d64679a75c560f1f3b966501a1e6aa`，实现 `20fab887de6f04f4dbb718db91f285d70d3c19b5`。AutoLang 打包回读 `b267cf959bb5075cb48fb4fe000b0c276f93ae07`，与 T-01 基线相比 `crates/a2r-std` 内容无变化。实际 `auto.exe` 摘要 `eddb2cce50fd8afe08cd26959c2fe52e090eb833b5c8b9a3f27538b28d947fcf`。
- 运行的 Vue 产物摘要 `1b5d22831e3ebaa92b6b765dde1d312cc8bec86f847163da069d4fd3789b7f0e`。用主清单两个实际分辨率与两条合成音轨区分选择，夹具在测试前用 `scripts/prepare_hls_fixture.py` 和固定版 FFmpeg 准备。下载中心用例执行真实文件选中，旧 VM Explorer 命令行只打开目录的实验不计入通过结果。
- AC-01–05 工作验收通过。T-07/08 待独立复审与归档。组合 pin 起草至交接仍为 `43eb78f5d80d15222619d5e33b1f2a0b1df56c01`。

| 运行范围 | 结果 | 准备或编译 | 执行及清理 | 外层墙钟或备注 |
|---|---|---|---|---|
| Windows 三种输入的封装、探测与解码 | 3/3，通过 | 准备夹具，另计 | 0.414 / 0.066 / 0.065 s | 协议白名单另用 HTTP 清单验证拒绝 |
| `cargo test --locked --lib` | 42/42，通过 | dev/test 5.90 s | 0.28 s | 6.49 s |
| `tests/test_hls.py` | 12/12，通过 | 上次 dev 构建 4.62 s | 9.563 s | 缺失工具用例在最终隔离配置上重放 0.222 s |
| `tests/test_hls_desktop.py`，真实定位 | 1/1，通过 | 夹具生成约 4.68 s，Vue 构建 2.72 s | 5.366 s | 早期 11.974 s 的已通过尝试保留。完善浏览器等待与定位后 3.935 s 和 5.366 s |
| `tests/test_service.py` 与 `tests/test_cli.py` | 24/24、12/12，通过 | 预构建 | 16.734 / 1.612 s | 16.95 / 1.79 s |
| `tests/test_bittorrent.py` | 17/17，通过 | 预构建 aria2 | 77.325 s | 77.45 s |
| `tests/test_hosting.py` | 6/6，通过 | 预构建 | 12.108 s | 12.30 s |
| `tests/test_dual_track.py` | 7/7，通过 | 预构建，使用本次生成的 Vue 产物 | 19.208 s | 25.99 s |

各模块未单独记录发现和清理时长，新增用例的计时含用例内初始化和清理。

| 新增用例 | 判定 | 含初始化和清理的秒数 |
|---|---|---:|
| `test_broken_fragment_never_publishes` | 坏 fMP4 片具名失败，取消后只清理自有暂存 | 0.579 |
| `test_changed_remote_fragment_restarts_generation` | 同 URI 内容变化后重新获取该代，输出可解码 | 1.691 |
| `test_corrupt_checkpoint_refetches_only_affected_fragment` | 本地等长坏片重取，另一片复用 | 1.289 |
| `test_fmp4_verified_offline` | 发布后关闭原站并解码 | 0.968 |
| `test_new_init_map_requires_new_selection` | init 变更触发重选并清零，目录无产物 | 0.324 |
| `test_parallelism_across_two_origins_obeys_both_budgets` | 两个 origin 并发，分别限制为 1，全局限制为 2 | 1.076 |
| `test_pause_restart_and_reuse_ts` | 停服务恢复同一任务，304 对照实测无重复下载 | 0.555 |
| `test_publish_crash_recovers_same_file` | 链接后故障、原站停止后重启，文件字节一致 | 0.421 |
| `test_rejects_open_encrypted_and_forbidden_redirect` | 无载荷的具名拒绝 | 0.197 |
| `test_selected_tracks_and_existing_target` | 用户隔离、轨道选择、幂等和不覆盖 | 1.222 |
| `test_weak_validator_forces_fresh_fragments` | 弱 ETag 不能恢复缓存世代 | 1.037 |
| `test_without_media_tools_plain_service_stays_available` | 无媒体工具时 HLS 具名拒绝，普通下载接口可用 | 0.222 |
| `hls_mux::tests::paused_tool_is_reaped_before_returning` | 实际子进程退出后才返回暂停 | 0.253 |
| `test_hls_desktop.DesktopTest.runTest` | 下载中心选择、暂停续传、Explorer 选中和离线播放 | 5.366 |

## 10. 待澄清事项

- 固定版媒体工具、HLS 输入支持矩阵及恢复证据已记录在 T-01。独立复审仍按 AC-06 核对 Windows 工具和交付回执。
- AutoOS 组合 pin 与 AutoGet 独立交付版本各自记录，后续装配以实际 Windows 发布件和组合验证回执为准。
