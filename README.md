# RunRelay

RunRelay 是一个用 Rust 开发的远程任务工具。项目目标是让用户在开发机上编译程序，只向计算节点发送运行包和输入文件，再通过本地命令行查看进度、增量读取日志和取回结果。

## 文档导航

| 你要做什么 | 从这里开始 |
| --- | --- |
| 了解第一版要解决的问题、边界和名词 | [产品需求](docs/requirements.md) |
| 查看运行包、配对、协议与任务状态 | [第一版架构](docs/architecture.md) |
| 为计算程序实现文件、日志与退出约定 | [计算程序输入输出约定 v1](docs/program-io.md) |
| 设置整任务保留期、磁盘缓存和升级 | [节点设置与升级](docs/node.md) |
| 让本地 AI 部署、跟踪进度、恢复读取、核对结果 | [AI 操作指南](docs/ai-operations.md) |
| 在仓库中使用 AI 辅助开发 | [AGENTS.md](AGENTS.md) |
| 复测断线、重试、日志实时性和完整性 | [验收场景](docs/acceptance.md) |
| 了解早期试验、技术取舍和参考资料 | [设计依据](docs/decisions.md) |

## 当前进度

已实现本地编译与运行包生成、双向 TLS 配对、远程部署、异步执行、实时日志、分块续传和结果回收。任务记录保存在文件系统中。Windows x64 已用合成任务验证本机双进程和跨机部署、签名升级、双路日志续读与结果校验。Linux 和生产负载尚未实测。

| 程序 | 用途 |
| --- | --- |
| `runrelay` | 开发机客户端，提供 `init`、`build`、`run`、`submit`、`status`、`inspect`、`wait`、`logs`、`fetch` |
| `runrelay-agent` | 计算节点执行端，提供 `init`、`serve` 和 [Windows 服务管理](#windows-服务与升级) |
| `runrelay-bootstrap` | 可选的 [Windows 升级服务启动器](docs/node.md#windows-签名升级)，提供 `check` 和 `install` |

三个程序都支持 `--help`、`--version` 和 `info`。直接运行会显示帮助并退出。`info` 只显示当前程序的版本和本地平台信息。开发中的命令以本次构建的 `--help` 和实际测试为准。

## 本地运行

使用近期稳定版 Rust 工具链（已验证 Rust 1.101.0，Windows MSVC 需安装 C++ 构建工具），在仓库根目录执行以下命令。依赖版本见 [Cargo.lock](Cargo.lock)。

```sh
cargo run -- --help
cargo run -- info
cargo run --bin runrelay-agent -- info
cargo run --bin runrelay-bootstrap -- info
```

构建发布版的可执行文件。

```sh
cargo build --locked --release --bins
```

Windows 下的 `target/release/` 包含 `runrelay.exe`、`runrelay-agent.exe` 和 `runrelay-bootstrap.exe`。仅开发机需要客户端。计算节点启用签名升级时才需要启动器。

## Windows 快速验证

在仓库根目录打开两个 PowerShell 终端。第一次使用时在终端一初始化两个独立的身份并交换**公开证书**。默认数据目录为 `.runrelay/client` 和 `.runrelay/agent`。后续使用保留原目录，直接启动 `serve`。

```powershell
.\target\release\runrelay.exe init
.\target\release\runrelay-agent.exe init
Copy-Item .runrelay\client\client.der .runrelay\agent\
Copy-Item .runrelay\agent\server.der .runrelay\client\
.\target\release\runrelay-agent.exe serve
```

终端二编译并运行[示例程序](examples/relay-demo/src/main.rs)。示例会输出进度，等待两秒，把输入复制到嵌套的结果目录。每次新计算使用新编号。

```powershell
$rr = '.\target\release\runrelay.exe'
& $rr --json run demo-001 --manifest-path examples/relay-demo/Cargo.toml --bin relay-demo --input examples/relay-demo/sample.txt -- "hello world"
& $rr --json inspect demo-001
& $rr --json --retries 3 logs demo-001 --stream both --follow --resume
& $rr --json wait demo-001
& $rr --json fetch demo-001
Get-Content .runrelay\client\results\demo-001\report\copy.txt
```

### 部署到受控内网

1. 将匹配节点平台的 `runrelay-agent.exe` 放到计算节点。使用专用低权限账号和仅该账号可写的私有目录。在两端分别执行自己的 `init`。需要固定数据目录时使用全局参数 `--home`，或分别设置 `RUNRELAY_HOME`、`RUNRELAY_AGENT_HOME`。
2. 通过可信渠道把客户端的 `client.der` 交给节点，把节点的 `server.der` 交给客户端。用 `Get-FileHash -Algorithm SHA256` 核对各自 `init` 打印的指纹。两端的 `.key` 都留在生成它的机器。每个节点使用单独的客户端目录。
3. 在节点执行 `runrelay-agent serve --listen <节点内网IP>:7643`，在开发机设置 `$env:RUNRELAY_SERVER = '<节点内网IP>:7643'` 或使用 `--server`。默认地址是 `127.0.0.1:7643`。仅允许授权开发机访问该端口。任务继承 Agent 账号权限，首版没有沙箱，只部署可信程序。
4. 开发机可先用 `build` 检查运行包，再用 `submit` 部署，也可用 `run` 合并两步。节点无需安装 Rust 或接收项目目录。两端当前需使用相同 OS 和 CPU 架构。请确认业务程序需要的 DLL 和系统运行库可用。

跨网段部署时，先核对 Agent 的监听地址、端口和节点实际看到的客户端来源。经过地址转换后，来源可能与开发机的网卡地址不同，也可能由多台设备共用。只在获准的网络和来源范围内放行 Agent，保留双向证书验证。远程桌面连通只能证明远程桌面可用。

RunRelay 使用双向 TLS 上的自定义 TCP 协议。`--server` 接受 `主机:端口`，不接受 HTTP URL。经过网关时，需要端到端透传 TCP，转发目标须与 Agent 实际监听的端口一致。可以先用 `runrelay --json status <已有任务编号>` 验证路径，无需发起新计算。

| CLI 错误提示 | 优先核对 |
| --- | --- |
| `cannot connect` | TCP 连接未建立。核对 Agent 是否在监听、目标地址和端口是否正确、路由与防火墙是否允许访问 |
| `TLS handshake failed` | TCP 已连接，客户端握手未完成。核对双方证书、系统时间、防火墙和网关 TCP 透传设置 |
| `sending request` 或 `reading agent response` | 客户端已进入请求或响应阶段。若提交回执缺失，用原编号查询状态 |

旧版客户端遇到握手错误时可能显示 `sending request`。连接失败仍返回退出码 1，`--json` 仍在标准错误输出 `error` 字段。脚本不要依赖完整错误文案。

### Windows 服务与升级

从 0.2.0 开始，Windows 版 Agent 可通过同一个 EXE 注册、管理和运行原生服务。开发机只需要客户端。`serve` 仍可前台运行，与服务互斥使用同一数据目录。从 0.3.0 起默认同时运行 4 个任务，超过后进入 `queued`，不限制 CPU 和内存。开发机用 `runrelay --json agent status` 查询节点版本、运行数、排队数和生效配置。

在计算节点完成证书配对，把 EXE 放在固定且仅管理员可修改的位置。以下命令在节点的管理员 PowerShell 中执行，示例只监听回环地址。跨机访问需在安装时指定节点实际内网 IP 和固定端口，按上文限制防火墙来源。

```powershell
$agent = 'C:\RunRelay\runrelay-agent.exe'
$data = 'C:\RunRelay\data'
& $agent --home $data service install --listen 127.0.0.1:7643
& $agent --json service status
```

安装会验证证书和密钥、记录绝对路径，遇到同名服务会拒绝覆盖。服务名为 `RunRelayAgent`，使用 `LocalService` 和独立服务 SID，延迟自动启动，异常崩溃后由 Windows 安排 5 秒后重启。

0.4.2 起，`service install` 会创建或校验 `<home>/limits.json`，仅给 `NT SERVICE\RunRelayAgent` 增补该文件的读写权限。安装不会修改其他文件的 ACL 或防火墙。已有服务升级前请按[本地配置与旧版迁移](docs/node.md#本地配置与旧版迁移)补一次文件权限。

首次启动前，给该服务 SID 授予程序和目录的读取执行权限、配对证书和私钥的读取权限、`jobs` 和 `cache` 及子项的修改权限、`agent.lock` 和 `service.log` 的读写权限。预先创建缺少的目录和空文件，避免授予整个安装目录写权限。

```powershell
& $agent service start
& $agent --json service status
```

`status` 只读，返回 `name`、`state`、`pid`。未安装时返回 `not_installed` 和空 PID。使用 `service stop` 停服，`service restart` 重启。正常停止时关闭监听，等待已启动的任务写完终态和结果。管理命令每阶段最多等 60 秒，超时返回 1，服务可能仍在 `stop_pending`。再次查询状态，待 `stopped` 后按需启动。参数错误返回 2。仅在服务停止后执行 `service uninstall`，返回 `marked_for_deletion` 表示已提交删除请求，保留数据和证书。

未启用签名升级时，手工升级前暂停提交，核对待部署版本及文件哈希。停止服务并确认进程退出，备份旧 EXE，保持原路径和文件权限替换程序。再启动服务，核对节点上的 `--version`、服务状态和监听进程，从开发机查询已有任务。失败时停服并换回备份。兼容升级无需重复注册或重新生成证书。0.2.0 沿用 0.1.0 的传输协议、任务文件布局和日志游标。

0.5.1 起，独立的 `updater/runrelay-bootstrap.exe` 托管 `RunRelayUpdater` 服务。原有节点按[迁移说明](docs/node.md#从旧升级服务迁移)切换服务路径，原来的 `RunRelayAgent` 服务和配对信息保持不变。首次在服务器配置后，开发机可通过 `runrelay agent upgrade --exe PATH` 发起签名升级，使用 `runrelay agent rollback` 回滚。开发机不注册服务。已有整任务清理记录时不要降级到无法识别历史编号的旧版 Agent。

0.5.0 起，安装[固定启动器](docs/node.md#windows-签名升级)后可以从开发机创建签名整包、预览变更、升级和回滚 Agent 与 Updater。相同程序只传一份，已有组件可复用。切换主程序时服务会等待已接收的计算结束并重启。

```powershell
runrelay --json agent package --exe .\target\release\runrelay-agent.exe --out server.zip
runrelay --json agent upgrade --package server.zip --dry-run
runrelay --json agent upgrade --package server.zip
```

### 节点配置与任务保留期

0.4.2 起，新节点默认 `job_retention_days = 0`，**不自动清理任务**。设置正整数后，从 Agent 首次受理请求的 `created_at_ms` 起计时，一天为 24 小时。所有状态使用同一期限，完成、重试和回收都不会延长。到期会删除未下载的结果，仍在计算的任务会被停止并在确认退出后清理。清理范围包括整个任务目录、标准流、程序自己的日志和临时文件。共享的程序磁盘缓存（默认 4096 MiB）单独管理。

并发、缓存和保留期统一保存在 `<home>/limits.json`。首次启动会合并并移除旧的 `jobs/.retention.json`，保留原有显式设置。仅设置过 `log_retention_days` 或 `fetched_retention_days` 的节点继续沿用分项清理。0.5.0 起支持在线调整三项设置。下面将并发设为 3 路，缓存设为 4096 MiB，节点全部任务的保留期设为 7 天。先核对节点和待保留的诊断文件。

```powershell
runrelay --json agent status
runrelay --json agent config set --max-jobs 3 --cache-mib 4096 --job-retention-days 7
```

将 `--job-retention-days` 改成 `0` 可关闭清理。新版允许自定整数天数，仍接受 `never` 和 `null`。远程设置持久化，无须重启。运行中的任务持续检查期限，其余目录在启动时和此后每小时检查。变更前请核对长时间运行的任务并及时取回结果。详见[节点设置与升级](docs/node.md)。

### 运行自己的程序

推荐按[计算程序输入输出约定 v1](docs/program-io.md)接入。0.3.1 起，`run` 和 `build` 支持重复指定 `--expect-output 相对路径`。缺少必需结果时即使进程返回 0，任务也会标记失败。

从 0.6.0 起，`build` 和 `run` 默认保留可执行文件名，`submit` 按已打包的清单启动。比如 `--exe .\dist\solver.exe` 在 Windows 任务管理器的“详细信息”里显示为 `solver.exe`。同名任务各用自己的 `jobs/<id>/work/`，按任务 ID 区分。`--bin` 使用 Cargo 实际生成的文件名。两种方式都只记录文件名，省略本机目录。

下面假定 `runrelay` 已在 PATH 中。用 `--exe` 导入本机已编译的程序，也可改用 `--bin` 选择 Cargo 目标。`--asset` 和 `--input` 均可重复，每次指定一个普通文件。不会扫描源码目录。工具会过滤常见源码、私钥和调试文件，提交前仍需审核清单、参数及文件内容。

```powershell
runrelay --json build calc-042 --exe .\dist\solver.exe --asset .\dist\math.dll --input .\data\case.csv -- --steps 100
runrelay --json submit calc-042
runrelay --json status calc-042
runrelay --json logs calc-042 --offset 0 --limit 4096
runrelay --json wait calc-042
runrelay --json fetch calc-042 --out .\results\calc-042
```

工作目录中，入口程序与依赖放在一起。0.3.2 起计算接口使用小写环境变量。`runrelay_input_dir` 和 `runrelay_output_dir` 始终指向目录。恰好一个输入时可直接读 `runrelay_input_file`，恰好一个必需结果时可直接写 `runrelay_output_file`。日志写入标准输出或标准错误，及时刷新。主进程退出前应写完并关闭所有结果文件。

### 升级到保留原文件名的版本

1. 暂停新提交，等当前计算结束后，先[升级节点 Agent 和 Updater](docs/node.md#创建和部署整包)。原名包要求 Agent 至少为 0.6.0，建议整包使用 0.6.1 或更高版本，以便 [Updater 在重启后正确完成清理](docs/node.md#回滚与恢复)。已有的独立启动器可继续使用。
2. 更新开发机上的 `runrelay`，用 `runrelay --json agent status` 核对目标节点及版本。
3. 更新各项目打包脚本。将实际程序传给 `--exe`，去掉预先改名为 `app.exe` 的步骤及重复打包入口的 `--asset`。从 `files` 中查找唯一的 `role` 为 `program` 的条目，核对 `name` 和摘要后再提交。已直接传原文件且没有固定名称检查的脚本无需修改。

旧包照原清单运行，入口仍可叫 `app.exe` 或 `app`。重试使用原编号和原包。要改用原名重新计算时，换新任务 ID 打包。运行中的任务和已归档的记录都保持原样。

### 查看和接手任务

`runrelay --json status ID` 只查状态。`runrelay --json inspect ID` 还会返回节点上的运行包清单、上传进度、两路日志长度和已发布的结果清单。即使没有本地运行包，也能使用已配对的身份查看任务。查询不会推进游标、启动计算或下载文件。

| `inspect` 的 JSON 字段 | 含义 |
| --- | --- |
| `state`、`manifest` | 与 `status` 和 `build` 同格式。清单含参数和 SHA-256，请按敏感数据处理 |
| `upload_offsets` | 上传中每个文件收到的字节数，顺序对应 `manifest.files`。其他状态为 `null` |
| `logs.stdout`、`logs.stderr` | `size` 是节点文件长度，`cursor` 是本地保存的下次读取位置，`unread_bytes` 是差值。游标超出文件长度时差值为 `null`，需核对任务和客户端目录 |
| `results` | 已发布的结果文件清单。空数组表示没有文件，`null` 表示无可用清单 |
| `job_expired_at_ms`、`manifest_sha256` | 整任务清理后提供。保留历史状态和清单摘要，`manifest`、`results` 为 `null`。未完成的任务标记为 `interrupted`。同编号同包重提返回历史状态 |

`logs ID --stream both` 一次轮流读取两路日志，始终用 JSON Lines 标注流名。快照每路一块，`--follow` 持续到两路都读完终态尾部。`--limit` 和 `--offset` 分别作用于每一路。双流和单流模式共用各自的 `--resume` 游标。需要不同起点时分别读取单流。0.3.0 前的客户端无法识别排队状态，0.3.1 前的节点无法验证声明的必需结果。建议两端同步更新。

### 断线后继续

全局参数 `--retries N` 让一次命令最多额外尝试 N 次重连（0–10，默认 0）。例如 `runrelay --json --retries 3 submit calc-042`。遇到暂时性网络错误时等待一秒再连接，读取从原偏移继续，上传先重新核对清单和已收长度。证书不匹配、业务错误和校验失败需先排查原因。重连次数耗尽或关闭 CLI 后，按下表继续。

| 情况 | 使用原编号的操作 |
| --- | --- |
| 上传中断、启动回执丢失 | 先 `status`，需要时对原包再执行 `submit`。已启动的任务不会重跑 |
| 日志中断 | 重新执行 `logs ID --stream both --follow --resume`。只有 `--resume` 更新本地游标 |
| 下载中断 | 重新执行相同的 `fetch`，保留原目标目录与临时文件。校验相同的结果会跳过，本地有冲突时停止 |
| 节点异常退出 | 重启同一数据目录的 Agent 后查询状态。`interrupted` 需要人工核实原进程，工具不会自动重新计算 |
| 状态文件损坏或编号不匹配 | 查看 Agent 启动警告，保留原文件并核实进程。修复后重启 Agent，该编号恢复前拒绝操作。其他任务仍可使用 |

运行包创建后保存在客户端目录的 `packages/ID` 中。每个编号绑定一个包，修改输入、参数或程序后需换编号。断线续传不会恢复已终止程序的计算现场。

AI 或脚本使用 `--json`，持续日志逐行输出 JSON。快照每次默认最多 65536 字节。`next_offset` 是下一次开始读取的字节位置。中文跨块或二进制数据使用 `data_base64` 还原。退出码 0 代表操作成功，1 代表操作失败，2 代表参数错误，3 代表 `wait` 等到非成功终态。程序的退出码另见 `exit_code`。详见 [AI 操作指南](docs/ai-operations.md)。

## 开发检查

项目使用 [rustfmt.toml](rustfmt.toml) 统一 Rust 2024 格式。独立示例工程可用 `cargo fmt --manifest-path examples/relay-demo/Cargo.toml -- --check` 单独检查。

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

文档规则见 [.markdownlint.json](.markdownlint.json)。已安装 markdownlint-cli2 时可运行 `markdownlint-cli2 "*.md" "docs/**/*.md"`。

可选的长测试包括 A05 的三组 60 秒日志任务，以及 A03/A08 的 32 MiB 传输实验。后者在上传和下载中途分别停止并重启专用测试 Agent。

```sh
cargo test --locked --release --test workflow -- --ignored --nocapture
```
