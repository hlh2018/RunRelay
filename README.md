# RunRelay

RunRelay 是一个用 Rust 开发的远程任务工具。项目目标是让用户在开发机上编译程序，只向计算节点发送运行包和输入文件，再通过本地命令行查看进度、增量读取日志和取回结果。

## 当前进度

项目已提供两个可独立编译的命令行入口。

| 程序 | 用途 |
| --- | --- |
| `runrelay` | 开发机上的命令行客户端 |
| `runrelay-agent` | 计算节点上的执行端 |

目前两个程序都支持 `--help`、`--version` 和 `info`。直接运行会显示帮助并退出。`info` 只显示当前程序的版本和本地平台信息。当前版本不会监听端口、连接服务器或启动计算任务。

## 本地运行

使用支持 Rust 2024 Edition 的稳定版 Rust 工具链，在仓库根目录执行以下命令。当前没有第三方依赖。

```sh
cargo run -- --help
cargo run -- info
cargo run --bin runrelay-agent -- info
```

构建两个发布版本的可执行文件。

```sh
cargo build --locked --release --bins
```

Windows 上的输出文件为 `target/release/runrelay.exe` 和 `target/release/runrelay-agent.exe`。

## 开发检查

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## 第一阶段计划

1. 在本地用测试程序跑通单次任务，按任务编号保存状态、标准输出、标准错误和结果文件。
2. 支持按偏移量读取日志，并验证暂停读取后可以补齐缺失内容。
3. 在受控的内网环境验证运行包传输、任务提交和结果回收。远程执行前需要设计身份验证和任务权限。

第一阶段优先在 Windows 验证，保留移植到 Linux 的空间。任务数据先保存在文件系统中。本地运行数据可放在已被 Git 忽略的 `.runrelay/` 目录下。
