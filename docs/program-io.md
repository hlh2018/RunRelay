# 计算程序输入输出约定 v1

**一个 RunRelay 任务启动一个入口进程。入口读输入目录，向输出目录交付文件，等本次计算结束后退出。** 入口可以自己计算，也可以管理本次任务的子进程。Windows Agent 自 0.4.1 起会等所属进程树退出后收集结果。程序应在入口退出前完成交付和子进程收尾。到期时仍在计算的任务会被终止，见[保留策略](node.md)。

- 多实例程序应按任务隔离配置、端口、日志和工作目录，并由入口管理本次启动的子进程。下文以两份输入和一个结果为例。
- 自动部署时，先用 `runrelay --json agent status` 核对目标节点的 `version`、`io_version` 和 `max_jobs`。任务跟踪和续传见 [AI 操作指南](ai-operations.md)。

本页以 Windows x64、RunRelay 0.6.0 为例。节点报告 `io_version` 为数字 `1`。0.3.2 起计算进程收到小写名称，0.3.1 使用大写。Windows 按名称查找环境变量时忽略大小写。按原始拼写枚举变量或在区分大小写的系统上部署时，应同时核对版本和程序读取的名称。

## 一次任务的文件布局

以一个请求和一份配置为例。Agent 为每个编号创建独立工作目录。下图中的 `work/` 是入口进程的当前目录。

```text
work/
├── solver.exe                      --exe 指定的入口，按原名启动
├── engine.exe                      --asset 指定的配套程序
├── runtime.dll                     --asset 指定的依赖
├── inputs/                         Agent 在启动前准备
│   ├── setting.json                --input
│   └── request.json                --input
└── outputs/                        Agent 创建空目录，计算程序写入
    ├── result.json                 --expect-output result.json
    └── logs/compute.log            可选，同样会被回收
```

`--exe` 直接指定原始程序。`--bin` 使用 Cargo 生成的文件名。每个任务的入口都是清单中唯一的 `program`，无须再作为 `--asset` 上传。相同的 `solver.exe` 可在多个任务中并行运行，各自通过工作目录定位依赖。旧包仍按原清单启动，见[升级顺序](../README.md#升级到保留原文件名的版本)。

`--input` 和 `--asset` 每次只接收一个普通文件，可以重复。文件按原文件名放置，不保留本机父目录。同一目标目录内重名或仅大小写不同会被拒绝。业务参数放在 `--` 后，按顺序传给入口。标准输入已关闭，程序应能在无桌面、无交互的环境中运行。

## Agent 注入的六个环境变量

| 变量 | 何时提供 | 值 |
| --- | --- | --- |
| `runrelay_io_version` | 始终 | 字符串 `1` |
| `runrelay_job_id` | 始终 | 本次 RunRelay 任务编号，供关联日志和业务任务 |
| `runrelay_input_dir` | 始终 | `inputs/` 的绝对目录路径。按只读方式使用 |
| `runrelay_output_dir` | 始终 | `outputs/` 的绝对目录路径。程序自行创建子目录 |
| `runrelay_input_file` | 恰好一个 `--input` | 该输入文件的绝对路径 |
| `runrelay_output_file` | 恰好一个 `--expect-output` | 该目标文件的绝对路径，文件由程序创建 |

**目录变量始终指向目录。** 多文件程序可以一直用目录和约定文件名。两个文件变量是单文件场景的便利项，分别计数。条件不满足时变量缺省。`--asset` 不计入输入，输出文件变量由提交时的声明决定。

| 输入数 | 必需结果数 | 可用的文件变量 | 程序做法 |
| --- | --- | --- | --- |
| 1 | 1 | 两个均有 | 直接读取输入文件，写入目标文件 |
| 2 | 1 | 仅 `runrelay_output_file` | 在输入目录下分别读请求和配置，写入目标文件 |
| 1 | 0 或多份 | 仅 `runrelay_input_file` | 读取输入文件，在输出目录按约定名称写出 |
| 0 或多份 | 0 或多份 | 两个均缺省 | 使用目录变量 |

## 进度、日志和完成

1. 将进度写到 stdout，警告和错误写到 stderr，及时刷新。推荐 UTF-8，每条消息一行。Agent 会自动保存这两路输出，客户端可用 `logs --stream both --follow --resume` 增量读取。
2. 需要交付详细文件日志时，程序可自行创建 `outputs/logs/`。这些文件随 `fetch` 回收。`logs` 命令只读取标准流。整任务到期会清理任务目录中的原始日志、存档和临时文件。旧策略不会清理未列入清单的文件，见[节点保留策略](node.md)。
3. 使用后台服务时，入口要跟踪业务任务 ID，等到明确终态，核实结果属于本次任务，并收尾自己启动的进程。不要收到受理回执就退出。状态不明时保留证据，报告错误，避免重复提交。
4. 入口退出前写完并关闭所有交付文件。退出码 0 表示程序确认成功，非零表示失败。Agent 在入口退出后对 `outputs/` 做一次递归快照。此后继续写入的内容无法可靠回收。
5. v1 没有 `runrelay_log_dir`、`runrelay_log_file` 或 `runrelay_status_file`。写一个状态文件不能改变 Agent 对入口进程的判断。客户端断线不会取消计算。入口崩溃或 Agent 异常退出后，需另行核实子进程和业务终态。

## 结果与失败语义

- `--expect-output` 可以重复，填写相对 `outputs/` 的精确路径，子目录用正斜线，例如 `report/copy.txt`。声明用于验收文件存在性，不会给程序自动追加 `--out` 参数，也不会从其他目录搬运文件。未声明时允许空结果。
- Agent 收集所有合规输出，包括未声明的文件。仅交付允许回收的内容。使用普通文件、可移植名称，不使用链接、重解析点、大小写冲突或以 `.runrelay-part-` 开头的路径段。上限为 4096 个文件、32 层子目录、768 KiB 的结果清单。
- 程序退出 0、快照成功且必需文件齐全，任务才是 `succeeded`。缺少必需文件时任务为 `failed`，即使 `exit_code` 为 0，`wait` 也返回 3。非零退出时仍可回收已生成并列入清单的诊断文件。业务内容正确性由计算程序和调用方验证。
- `inspect` 只读，返回结果清单及摘要。`fetch` 按文件校验长度和 SHA-256。空清单或缺少必需结果时不会确认完整回收。完整回收的 `fetched_at_ms` 与任务状态分别记录。

## 用仓库示例验证

在仓库根目录使用已配对的测试节点，确保 `runrelay` 在 PATH。下列命令会启动一个合成任务，每次新计算更换编号。

```powershell
runrelay --json run io-demo --manifest-path examples/relay-demo/Cargo.toml --bin relay-demo --input examples/relay-demo/sample.txt --expect-output report/copy.txt
runrelay --json logs io-demo --stream both --follow --resume
runrelay --json wait io-demo
runrelay --json inspect io-demo
runrelay --json fetch io-demo --out .\results\io-demo
```

核对 `results/io-demo/report/copy.txt` 与原输入一致。另用新编号把必需文件改成 `report/missing.txt`，应能观察到入口退出 0、任务失败、已有的 `report/copy.txt` 仍在结果清单中。
