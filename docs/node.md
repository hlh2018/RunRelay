# 节点设置与升级

## 并发、缓存与保留期

0.4.1 起，整任务模式从 Agent 首次受理请求的 `created_at_ms` 起算，默认保留 **30 天**。一天按 24 小时计算。上传、排队和计算都占用保留期。重新提交同一任务、断线重连、计算结束或回收文件都不会重置时间。实际策略以 `runrelay --json agent status` 为准。

### 从开发机调整

先核对已配对的目标节点和版本。以下示例将节点切换到整任务保留 30 天。不需要重启服务或重新配对。

```powershell
runrelay --json agent status
runrelay --json agent config set --job-retention-days 30
runrelay --json agent status
```

- 使用 0.4.1 或更新的客户端和 Agent。可选 `7`、`30`、`90` 或 `never`，也接受 `null` 表示不清理。没有任意天数或立即删除命令。
- 修改适用于**节点上的全部现有和后续任务**。缩短保留期可能立即停止已超时的计算，并在清理时删除尚未取回的结果。调整前先核对在跑任务并取回需要保留的文件。延长保留期无法恢复已删除的内容，也不能撤销已发出的终止请求。
- 成功时返回节点状态。核对 `retention_mode` 为 `jobs`、`job_retention_basis` 为 `created_at_ms`、`retention_override` 为 `true`，以及 `job_retention_days` 的值。保存失败时维持原策略。若连接中断，先用 `agent status` 核实。
- 配对客户端通过原有双向 TLS 设置保留期。设置写入节点的 `jobs/.retention.json`，重启后仍优先于 `limits.json` 中的保留期。不会改动并发数、缓存上限或管理员文件。若要交回本地配置管理，在停服期间将该覆盖文件移出 `jobs/` 并备份，核对本地设置后再启动。

### 整任务清理规则

**到期即停止保留，与是否回收无关。** 例如 1 月 1 日 10 时首次提交的任务，30 天期限到 1 月 31 日 10 时。即使 1 月 30 日才完成或只取回部分文件，到期时间也不变。仅在开发机执行 `build` 不开始计时。

| 到期时的任务状态 | 处理方式 |
| --- | --- |
| `succeeded`、`failed`、`interrupted` | 保留原终态，清理目录。即使结果或诊断未下载也会清理 |
| `uploading`、`queued` | 清除未完成上传或撤出队列，不再启动。查询返回 `interrupted` 并说明已过期 |
| `running` | 停止该任务的计算，确认进程退出后清理。过期停止显示为 `interrupted`，未保存的进度可能丢失 |

Agent 启动时先检查到期任务再恢复队列，此后每小时检查。运行任务会持续检查期限，排队任务在启动前再次检查。Windows 上每个计算使用独立的 Job Object，终止和等待范围包括该任务派生的进程。Agent 意外退出后，新版可按原任务路径和 `process.json` 标识找回仍存在的进程组。不会按程序名、端口或旧 PID 批量结束进程。旧版本没有这个标识，升级前请核实旧计算已退出。

清理范围为整个 `jobs/<id>/`，包括标准日志、程序、输入、输出、应用自写的日志、存档和临时文件。节点自身的 `service.log`、共享缓存和开发机已下载的文件不受影响。状态记录损坏、无法核对任务身份或请求时间、目录存在链接或重解析点时，跳过相关目录并报告原因。无法确认在管进程退出时继续等待。

清理前在 `jobs/.history/<id>.json` 保留小型记录。不要删除该记录。清理后 `inspect` 提供 `job_expired_at_ms`、`manifest_sha256` 和原日志长度，`manifest` 和 `results` 为 `null`。同号同包重提返回历史状态，不会再算。同号不同包被拒绝。0.3.x 或更早版本无法识别这些历史记录，请避免降级。

### 本地配置与旧版迁移

Agent 的 `--home` 下可放置 UTF-8 无 BOM 的 `limits.json`。由管理员修改后重启 Agent。下例与新节点默认值一致。

```json
{
  "max_jobs": 4,
  "cache_mib": 4096,
  "job_retention_days": 30
}
```

| 选项 | 默认值 | 作用 |
| --- | --- | --- |
| `max_jobs` | 4 | 同时执行 1 到 1024 个任务。超出排队。程序线程数、CPU 和内存由程序和操作系统管理 |
| `cache_mib` | 4096 | 入口程序和 `--asset` 文件共用的磁盘缓存上限，单位 MiB。0 停止使用缓存，原缓存保留 |
| `job_retention_days` | 30 | 整任务保留期，可填 `7`、`30`、`90` 或 JSON 的 `null` |

例如 4096 MiB 等于 4 GiB。相同内容的 EXE、DLL 按 SHA-256 在不同任务间复用，命中后复制并复验，每个任务使用自己的工作副本。输入仍按任务上传。空间不足时优先淘汰最久未使用的缓存项，下一次缺失会从客户端补传。可通过 `inspect` 查看 `cache.hits` 和 `cache.reused_bytes`。这个上限不约束任务目录大小或求解器内存。

升级已有节点时，0.4.0 的整任务设置保留原天数，计时起点统一改为首次受理，启动时可能立即清理旧任务。**原 7 天分项清理策略**继续兼容。只要本地配置显式含有以下任一旧字段（包括 `null`），且还没有远程覆盖，`retention_mode` 就是 `legacy`。

- `log_retention_days` 从成功或失败终态起计，只清理 stdout 和 stderr。
- `fetched_retention_days` 从完整回收确认起计，只清理已验证的程序、依赖、输入和结果清单中的文件。应用自写文件、状态和清单继续保留。

旧字段各自可取 `null`、`7`、`30` 或 `90`。切换时使用上面的远程命令即可，两个旧计时器会停止。也可在本地移除两个旧字段后设置 `job_retention_days`。本地文件同时指定新旧字段、存在未知字段、重复字段或非法保留期时，Agent 拒绝启动。

## Windows 签名升级

编译产物只有 `runrelay.exe` 和 `runrelay-agent.exe`。客户端在开发机运行。服务器的两个服务使用两份独立的 Agent 文件。升级服务没有监听端口，只管理固定位置的主 Agent。普通前台运行和不需要远程升级的服务可省略升级组件。

### 首次设置

1. 在开发机使用配对的客户端目录执行 `runrelay --json agent keygen`。单独保管并备份 `release.key`，限制访问，禁止上传。只将 `release.pub` 送至服务器并核对命令返回的公钥 SHA-256。已有密钥不会覆盖。日常通信仍使用原证书。
2. 将主程序放在 `<home>/runrelay-agent.exe`，在 `<home>/updater/runrelay-agent.exe` 放一份独立的同版程序，两份均需支持签名升级。主服务按 [README](../README.md#windows-服务与升级) 注册，安装路径和数据目录在此布局下相同。从 0.2.0 首次升级需要管理员本地备份替换。保持已有证书、任务、服务参数及防火墙范围。
3. 管理员预建 `cache`、`updates/inbox`、`updates/control`，在节点执行下列安装命令。注册使用 LocalService 和服务专属 SID。安装不会自动放宽文件、服务或网络权限。

   ```powershell
   $homeDir = 'C:\RunRelay'
   & "$homeDir\updater\runrelay-agent.exe" --home $homeDir updater install
   ```

4. 保持目录仅管理员和系统可管理。按下表给服务 SID 增补最小权限，子目录授权应覆盖所需子项。主 Agent 的证书、锁、日志与 jobs 权限仍按 README。备份主服务原有安全描述符，保留原访问控制项，仅为升级服务添加对主服务的查询状态、启动和停止权限。
5. 在服务器按序启动 `RunRelayAgent` 和 `RunRelayUpdater`。检查 `Get-Service RunRelay*` 和客户端的 `agent status`。首次启用时 `update.previous` 为空。两个服务均无需在开发机注册。

| 位置 | NT SERVICE\RunRelayAgent | NT SERVICE\RunRelayUpdater |
| --- | --- | --- |
| 根目录、updates 目录 | 读取执行 | 读取执行 |
| 主 Agent 文件 | 读取执行 | 读取执行和写入 |
| updater 目录及其程序 | 无需授权 | 读取执行 |
| release.pub | 只读 | 只读 |
| limits.json | 只读 | 无需授权 |
| cache、jobs | 修改 | 无需授权 |
| updates/inbox | 修改 | 修改 |
| updates/control | 读取执行 | 修改 |
| service.log | 读写 | 读写 |

### 日常操作

先核实发布来源、目标节点和待发布 EXE 的 SHA-256。客户端使用本地发布私钥签名，执行下列命令时复用配对的双向 TLS 连接。不要签署未经确认的构建。部署时暂停提交新任务。

```powershell
runrelay --json agent version
runrelay --json agent status
runrelay --json agent upgrade --exe .\dist\runrelay-agent.exe
runrelay --json agent status
```

升级只接受版本更高且含 Agent 版本标识的程序，文件最大 64 MiB。客户端和服务器验证签名，签名绑定一次性随机数、当前程序摘要、操作和目标版本、大小与摘要。升级服务再次独立验证签名与程序内容，保存受保护的备份和进行中记录，等待已接收任务完成，停服期间客户端可能暂时无法连接。主服务原路径替换并报告运行后客户端核对版本和摘要。启动失败时尝试恢复旧程序。客户端约等 120 秒，超时后操作可能仍在进行，先查状态，切勿重提计算。

使用 `runrelay --json agent rollback` 签名切换到上一份已保存的程序。只有一份可直接回退的上一版，请先检查任务和版本兼容性。升级服务自身按管理员维护流程单独更新，替换后复核其读取执行权限。若恢复失败，管理员应核对 Windows 服务状态、`service.log`、`updates/control/state.json` 和备份摘要，保留现场再恢复，避免手动覆盖正常运行的程序。
