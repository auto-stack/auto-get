# AutoGet HTTP CLI 规范

单文件能力由 [PLAN-001](../plans/archived/001-http-cli.md) 交付（`c41dd3051c5fa72c725701e02347f5a98f9066d0`）。多 URL 和输入清单由 PLAN-005 交付（`0fce0bdb95f0c2d87597a45f9a0cded47764020a`）。AutoLang `a2r-std` 验证基线为 `8a61741ae6bea798a92121b63bdbf790eaf76a64`。

## 1. 适用范围与定位

`auto-get` CLI 支持批量提交 HTTP(S) URL，各项依次使用同包导出的 `download_core` 单文件流式下载。底层传输复用 `a2r-std::http` 的 `transfer_download` 与 `transfer_wait_typed`。[AutoLang 文件传输契约](../../../auto-lang/docs/specs/stdlib/design/http-file-transfer.md)

## 2. CLI 语法与参数解析

```text
Usage: auto-get [URL ...] [-i FILE] [-O FILE]
```

- 接受一个或多个位置 URL、一个 URL 清单，或两者合用。先按命令行顺序处理位置 URL，再按行处理清单。至少需要一项。
- `-i FILE` 读取 UTF-8，每行一个 URL。允许文件开头的 UTF-8 BOM 和 CRLF，去掉每行首尾空白并跳过空行。无效行报原始行号，诊断省略 URL。
- `-O FILE` 仅在总条数为一时可用，可以放在 URL 前后。两个选项各最多出现一次，均须带非空路径。
- `--help` 与 `-h` 仅允许作为唯一参数，输出用法并以退出码 0 结束。其余以 `-` 开头的未知参数按用法错误拒绝。
- 传输前完成所有条目的 URL 和输出文件名校验。进入传输后每项独立发布，某项失败时继续下一项。

## 3. URL 校验与默认文件名

- 输入 URL 必须解析为 `http` 或 `https` 协议且包含主机名。
- 拒绝携带内嵌用户名或密码的 URL（`URL credentials are unsupported`）。
- 解析后清除 URL fragment（`#...`）。
- 未指定 `-O` 时，从输入 URL 路径的最后一个 `/` 分隔段推导目标文件名：
  - 末段为空（如目录 URL）时默认取 `index.html`。
  - 对末段执行一次 UTF-8 百分号解码（`percent_decode_str`）。
  - 拒绝以下情况并提示使用 `-O` 指定路径：非 UTF-8 解码结果；以 `.` 或空格结尾；包含控制字符或 `< > : " / \ | ? *`；主文件名（首个 `.` 之前去除尾部空格并转大写）匹配 Windows 设备名（`CON`、`PRN`、`AUX`、`NUL`、`CONIN$`、`CONOUT$`、`COM1`–`COM9`、`COM¹`/`²`/`³`、`LPT1`–`LPT9`、`LPT¹`/`²`/`³`）。
- 指定 `-O FILE` 时，目标文件的父目录必须已存在（空父路径视为当前目录 `.`）。

## 4. HTTP 传输与响应完整性

- HTTP 重定向沿用共享 `a2r-std` 客户端策略；无论是否发生重定向，最终目标文件名仍由输入 URL 或 `-O` 决定（不使用 `Content-Disposition` 覆盖）。
- 默认传输预算沿用共享内核默认值：单文件上限 1 GiB、总时限 10 分钟、空闲时限 60 秒。
- 仅当同时满足以下全部条件时才允许发布目标文件：
  1. HTTP 状态码存在且等于 `200`（非 200 状态返回 `UnexpectedStatus(status)`）。
  2. 传输收据结果为 `TransferOutcome::Success`（否则返回 `Transfer(kind)`）。
  3. 收据未声明截断（若 `total` 存在则 `total == bytes`）。
  4. 响应头中不包含 `Content-Range`（忽略大小写；带 `Content-Range` 的 200 返回 `PartialResponse`）。

## 5. 暂存、原子不覆盖发布与失败清理

- 发起网络请求前先通过 `fs::symlink_metadata(destination)` 检查目标是否存在；若已存在则立即返回 `AlreadyExists` 错误而不发起请求。
- 在目标父目录下创建前缀为 `.auto-get-` 的私有临时目录，并在其中创建必须为有效 Unicode 路径的临时文件作为传输目标。
- 传输校验通过后使用 `persist_noclobber(destination)` 原子发布。若下载期间另有写入者创建了同名目标文件，发布失败并保留既有文件。
- 任何正常失败路径（网络、超时、TLS 校验失败、非 200、部分响应或发布竞争）均不覆盖既有目标，并清理本次创建的 `.auto-get-*` 暂存目录；进程被强制终止后的残留暂存回收由后续服务里程碑定义。

## 6. 输出、错误脱敏与退出码

| 退出码 | 场景 | 标准输出 / 标准错误 |
|---|---|---|
| `0` | `--help`/`-h` 或全部下载成功 | 用法或每个已保存文件的 `Saved <destination> (<bytes> bytes)` 输出到 stdout |
| `1` | 清单无法读取或任一项传输、TLS、响应、文件或竞争错误 | 错误输出到 stderr，批量传输错误附条目序号和目标名，省略请求 URL 及其查询串 |
| `2` | 参数错误、无效编码、非法 URL、URL 凭据、危险默认文件名 | 诊断及用法输出到 stderr，发出任何网络请求前退出 |

## 7. 库接口（`download_core`）

- `Source::parse(input: &str) -> Result<Source, &'static str>`：校验 HTTP(S) URL、主机、凭据并去除 fragment。
- `Source::suggested_filename(&self) -> Result<String, &'static str>`：按 §3 规则推导或拒绝默认文件名。
- `download(source: &Source, destination: &Path) -> Result<u64, DownloadError>`：执行 §4–§5 的前置检查、暂存、流式传输、完整性校验与不覆盖发布，成功返回写入字节数。
- `DownloadError`：`File(io::Error)`、`UnexpectedStatus(u16)`、`PartialResponse`、`Transfer(&'static str)`。

### 嵌入式制品下载（`auto-get-download`）

`download_file` 接受异步 HTTP client、来源、目标、预期字节数与摘要，并通过回调报告实际暂存字节和校验阶段。HTTP client 的代理、TLS 和允许的跳转由调用方设置。下载库无后台服务和 SQLite 依赖。

达到 16 MiB 的资源在返回合法的 Range 和强 ETag 时使用最多四个并发分块，分块匹配已批准跳转后的资源身份。缺少可用 Range、分块身份变化或分块传输耗尽网络重试时，在剩余时限内使用原 URL 回退到单连接。两条路径均校验完整长度与摘要后再不覆盖发布，失败时回收本次调用的暂存文件。返回值报告实际完成模式。

## 8. 边界与后续里程碑

多任务后台队列、跨进程恢复、桌面「下载」界面、FeaturePack 与其他协议（BitTorrent、HLS/DASH）见[产品路线](../roadmap.md)与[下载产品架构](../design/auto-get-download-architecture.md)。
