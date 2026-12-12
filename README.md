# AutoGet

AutoGet（`auto-get`）是 [AutoOS](../auto-os/README.md) 的下载产品，提供 HTTP(S) CLI、`download_core` 和独立的 [`auto-get-download` 嵌入式下载库](docs/specs/http-cli.md#嵌入式制品下载auto-get-download)。系统服务、桌面「下载」和 FeaturePack 见[产品路线](docs/roadmap.md)。

```powershell
.\target\debug\auto-get.exe https://www.rfc-editor.org/rfc/rfc1149.txt
.\target\debug\auto-get.exe https://www.rfc-editor.org/rfc/rfc1149.txt -O .\download.txt
.\target\debug\auto-get.exe https://example.org/one.zip https://example.org/two.zip
.\target\debug\auto-get.exe -i .\urls.txt
```

默认使用输入 URL 的最后一个路径段，目录 URL 保存为 `index.html`。用 `-O` 指定已有父目录中的目标文件。仅完整 HTTP 200 响应会发布，既有文件保留。默认传输上限为 1 GiB，总时限 10 分钟，空闲时限 60 秒。

`-i` 读取 UTF-8 文本，每行一个 URL，忽略空行。可同时给位置 URL 和清单，先下载位置 URL。多项按顺序处理，各自按 URL 命名，某项失败后继续。只有一项时可使用 `-O`。

退出码 0 表示全部成功，1 表示下载或文件错误，2 表示参数或清单内容错误。

## 构建与验证

在本仓根目录运行。Cargo 从真实兄弟检出 `../auto-lang` 读取 `a2r-std`，首版验证基线为 AutoLang `8a61741ae`。

```powershell
cargo build --locked
python tests/test_cli.py target/debug/auto-get.exe
python tests/test_service.py target/debug/downloads-service.exe
python tests/test_bittorrent.py target/debug/downloads-service.exe
python tests/test_bittorrent_desktop.py
python tests/test_dual_track.py
python tests/ace_acceptance.py -v
```

## Windows 下载中心的 HLS 点播

安装带媒体工具的 AutoGet 包后，新建下载时选择「HLS 视频」，输入未加密的点播清单，再选画质和音轨。任务完成后可在下载中心定位 MP4。用独立服务调试时，传入 `--hls-tools-dir` 指向固定版 FFmpeg 8.1.2 的 `bin`。打包时用 `--hls-tools` 指向解压后的发行包根目录，服务会从随包的 `engine/hls` 获取工具。

HLS 自动化验证使用预构建服务与合成媒体。先用 `python scripts/prepare_hls_fixture.py <ffmpeg.exe> <fixture-dir>` 生成样例，再设置 `HLS_TOOLS` 和 `HLS_FIXTURE` 执行 `python tests/test_hls.py`。实际界面测试还需要用当前源码生成的 Vue 静态构建，将其路径设为 `HLS_DESKTOP_DIST` 后执行 `python tests/test_hls_desktop.py`。设置 `HLS_DESKTOP_REAL_LOCATE=1` 时会在当前 Windows 会话打开 Explorer 并检查选中项。

## 文档

- [HTTP CLI 规范](docs/specs/http-cli.md)
- [后台下载服务规范](docs/specs/downloads-service.md)
- [独立下载中心与 FeaturePack 规范](docs/specs/download-center-and-featurepack.md)
- [产品架构](docs/design/auto-get-download-architecture.md)
- [产品路线](docs/roadmap.md)
- [PLAN-001 · HTTP CLI 首版](docs/plans/archived/001-http-cli.md)
- [PLAN-002 · HTTP 后台队列服务与断点续传](docs/plans/archived/002-http-queue-service.md)
- [PLAN-003 · AutoGet 下载中心与紧凑 FeaturePack](docs/plans/archived/003-download-center-featurepack.md)
- [PLAN-004 · AutoGet 桌面托管与发布件](docs/plans/archived/004-desktop-hosting-provider.md)
- [PLAN-006 · HTTP 单文件并行分片与整文件校验](docs/plans/archived/006-http-single-file-parallel-ranges.md)
- [PLAN-007 · 浏览器下载交接协议与 AutoScape 首接](docs/plans/archived/007-browser-download-handoff.md)
- [PLAN-008 · AutoGet BitTorrent 首版](docs/plans/archived/008-bittorrent-downloads.md)
- [PLAN-009 · HLS 点播下载首版](docs/plans/009-hls-vod-downloads.md)
- [AutoOS 原计划迁移记录](../auto-os/docs/plans/archive/081-auto-get.md)
