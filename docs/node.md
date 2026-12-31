# 节点设置与升级

## 并发、缓存与保留期

0.4.2 起，新节点默认并发 4 路，整任务保留期为 **0 天，关闭自动清理**。要启用清理，将 `job_retention_days` 设为正整数。一天按 24 小时计算，从 Agent 首次受理请求的 `created_at_ms` 起算。上传、排队和计算都占用保留期。重新提交同一任务、断线重连、计算结束或回收文件都不会重置时间。实际策略以 `runrelay --json agent status` 为准。

### 从开发机调整

先核对已配对的目标节点和版本。以下示例将节点切换到整任务保留 7 天。不需要重启服务或重新配对。

```powershell
runrelay --json agent status
runrelay --json agent config set --job-retention-days 7
runrelay --json agent status
```

- 0.4.2 起，客户端和 Agent 支持自定整数天数，例如 `1`、`7`、`14` 或 `365`。用 `--job-retention-days 0` 关闭自动清理，也兼容 `never` 和 `null`。负数和小数会被拒绝。0.4.1 节点只支持 7、30、90 天和关闭，新客户端会将 0 转成旧协议的 `null`。
- 修改适用于**节点上的全部现有和后续任务**。缩短保留期可能立即停止已超时的计算，并在清理时删除尚未取回的结果。调整前先核对在跑任务并取回需要保留的文件。延长保留期无法恢复已删除的内容，也不能撤销已发出的终止请求。
- 成功时返回节点状态。核对 `retention_mode` 为 `jobs`、`job_retention_basis` 为 `created_at_ms` 和 `job_retention_days` 的值。0.4.2 起，兼容字段 `retention_override` 始终为 `false`，表示没有额外的覆盖文件。0.4.1 远程设置后该字段为 `true`。
- 0.4.2 起，配对客户端通过双向 TLS 设置保留期时，Agent 直接保存到 `<home>/limits.json`，保留文件中最新的并发和缓存值。保留期保存成功后立即生效。保存失败时运行中策略不变。若连接中断，先用 `agent status` 核实。

### 在线调整并发和缓存

0.5.0 的状态包含 `live_limits: true`。用已配对客户端传入一项或多项，至少指定一项。下面是自定义设置示例。

```powershell
runrelay --json agent config set --max-jobs 3 --cache-mib 4096 --job-retention-days 7
runrelay --json agent config set --max-jobs 2
runrelay --json agent status
```

- 提高并发时，等待中的任务按队列顺序填补空位。降低并发时，正在执行的任务继续运行，直到在跑数量降到新上限以下才启动下一项。缩短保留期仍会停止过期计算。
- 缓存上限以 MiB 计，0 暂停复用且保留现有缓存。设为正数时按新上限尝试淘汰，文件占用等导致的清理失败可在后续写入时重试。任务工作副本不受影响。
- 一次请求整组写入 `limits.json`。校验或保存失败，当前运行设置保持不变。未传的字段保留磁盘原值，进程中只更新指定项。单独改并发、缓存会保留旧的分项清理策略。手工编辑依旧需要重启。
- 对旧节点只能单独设置保留期。组合请求会在发送前报错。检查响应的三个值，未收到确认就先查询状态。

### 整任务清理规则

**启用清理后，是否回收都不改变期限。** 例如 1 月 1 日 10 时首次提交的任务，7 天期限到 1 月 8 日 10 时。即使 1 月 7 日才完成或只取回部分文件，到期时间也不变。仅在开发机执行 `build` 不开始计时。

| 到期时的任务状态 | 处理方式 |
| --- | --- |
| `succeeded`、`failed`、`interrupted` | 保留原终态，清理目录。即使结果或诊断未下载也会清理 |
| `uploading`、`queued` | 清除未完成上传或撤出队列，不再启动。查询返回 `interrupted` 并说明已过期 |
| `running` | 停止该任务的计算，确认进程退出后清理。过期停止显示为 `interrupted`，未保存的进度可能丢失 |

Agent 启动时先检查到期任务再恢复队列，此后每小时检查。运行任务会持续检查期限，排队任务在启动前再次检查。Windows 上每个计算使用独立的 Job Object，终止和等待范围包括该任务派生的进程。Agent 意外退出后，新版可按原任务路径和 `process.json` 标识找回仍存在的进程组。不会按程序名、端口或旧 PID 批量结束进程。旧版本没有这个标识，升级前请核实旧计算已退出。

清理范围为整个 `jobs/<id>/`，包括标准日志、程序、输入、输出、应用自写的日志、存档和临时文件。节点自身的 `service.log`、共享缓存和开发机已下载的文件不受影响。状态记录损坏、无法核对任务身份或请求时间、目录存在链接或重解析点时，跳过相关目录并报告原因。无法确认在管进程退出时继续等待。

清理前在 `jobs/.history/<id>.json` 保留小型记录。不要删除该记录。清理后 `inspect` 提供 `job_expired_at_ms`、`manifest_sha256` 和原日志长度，`manifest` 和 `results` 为 `null`。同号同包重提返回历史状态，不会再算。同号不同包被拒绝。0.3.x 或更早版本无法识别这些历史记录，请避免降级。

### 本地配置与旧版迁移

Agent 的 `--home` 下用一份 UTF-8 无 BOM 的 `limits.json` 管理三项设置。0.4.2 起，新安装服务或首次前台启动时自动创建缺失的文件。手工编辑后重启 Agent 生效。建议停服编辑，避免与远程修改同时写入。下例为新节点默认值。

```json
{
  "max_jobs": 4,
  "cache_mib": 4096,
  "job_retention_days": 0
}
```

| 选项 | 默认值 | 作用 |
| --- | --- | --- |
| `max_jobs` | 4 | 同时执行 1 到 1024 个任务。超出排队。程序线程数、CPU 和内存由程序和操作系统管理 |
| `cache_mib` | 4096 | 入口程序和 `--asset` 文件共用的磁盘缓存上限，单位 MiB。0 停止使用缓存，原缓存保留 |
| `job_retention_days` | 0 | 整任务保留天数，填正整数启用，0 关闭。兼容旧配置中的 JSON `null` |

例如 4096 MiB 等于 4 GiB。相同内容的 EXE、DLL 按 SHA-256 在不同任务间复用，命中后复制并复验，每个任务使用自己的工作副本。输入仍按任务上传。空间不足时优先淘汰最久未使用的缓存项，下一次缺失会从客户端补传。可通过 `inspect` 查看 `cache.hits` 和 `cache.reused_bytes`。这个上限不约束任务目录大小或求解器内存。

**已有 Windows 服务升级前**，管理员先确认实际 `--home` 和原设置，备份配置。若原来缺少 `limits.json`，先创建该文件，内容为 `{}`。确认目标是普通文件后，在节点的管理员 PowerShell 中执行一次以下授权。请将示例路径换成实际数据目录。签名升级不会更改配置文件的权限。完成这一步后无须重新注册服务。

```powershell
$homeDir = 'C:\RunRelay'
$limits = Join-Path $homeDir 'limits.json'
& "$env:SystemRoot\System32\icacls.exe" $limits /grant 'NT SERVICE\RunRelayAgent:(R,W)' /L
if ($LASTEXITCODE -ne 0) { throw 'Failed to grant limits.json access' }
```

首次启动在清理或恢复队列前处理旧配置。

- 存在旧的 `jobs/.retention.json` 时，沿用其中实际生效的天数，将 `null` 转为 `0`，删除两个旧的分项字段，保留并发和缓存设置。写入 `limits.json` 成功后才移除旧文件。例如旧覆盖文件里设了 30 天，升级后仍是 30 天。要改为 7 天，先确认迁移完成，再从开发机设置。
- 没有覆盖文件且没有分项配置时，保留已有的显式天数。未填写天数时，0.4.1 上隐含的 30 天会改为 0。需要保持原期限的节点请显式填写 `30`。如需回退到 0.4.1，应停服后先确认配置兼容，旧版无法读取数字 0 或固定选项以外的天数，关闭清理应写 `null`。
- 配置无效、迁移写入受阻或旧文件移除失败时停止启动，修复后可重试。写入期间的 `jobs/.limits.rollback` 只用于中断恢复，正常写完即移除。若重启时还在，Agent 会先用它恢复上一次配置，切勿手工改动。
- 配置写入会保留原文件权限。手工替换文件后需复核权限。计算程序继承 Agent 身份，也能写入该配置，只运行可信程序。

升级已有节点时，0.4.0 的整任务设置保留原天数，计时起点统一改为首次受理，启动时可能立即清理旧任务。**原 7 天分项清理策略**继续兼容。如果没有旧覆盖文件，且本地配置显式含有以下任一旧字段（包括 `null`），`retention_mode` 就是 `legacy`。

- `log_retention_days` 从成功或失败终态起计，只清理 stdout 和 stderr。
- `fetched_retention_days` 从完整回收确认起计，只清理已验证的程序、依赖、输入和结果清单中的文件。应用自写文件、状态和清单继续保留。

旧字段各自可取 `null`、`7`、`30` 或 `90`。切换时使用上面的远程命令即可，两个旧计时器会停止。也可在本地移除两个旧字段后设置 `job_retention_days`。本地文件同时指定新旧字段、存在未知字段、重复字段或非法保留期时，Agent 拒绝启动。

## Windows 签名升级

0.5.1 起，构建产物包括开发机客户端 `runrelay.exe`、服务器上的 `runrelay-agent.exe` 和可选的 `runrelay-bootstrap.exe`。Windows 节点仍然只有两个服务。

| 角色 | 相对节点数据目录的路径 | 运行方式 |
| --- | --- | --- |
| Agent | `runrelay-agent.exe` | `RunRelayAgent` 主服务，管理任务、日志、配置和传输 |
| Bootstrap | `updater/runrelay-bootstrap.exe` | `RunRelayUpdater` 固定服务入口，核对受保护的版本信息并启动 Updater |
| Updater | `updates/control/updater-<sha256>.exe` | 每次升级按需启动，复验签名、更新程序和恢复旧版 |

Bootstrap 没有监听端口，也不能执行计算任务。首次启动时，它从主 Agent 复制初始 Updater。已有节点继续使用 `update.updater` 指向的受保护版本。正常部署只切换 Agent 和 Updater，启动器可以长期保留原版本。普通前台运行和无需远程升级的节点可省略启动器。

### 检查安装

在服务器本地检查已放置的文件，示例路径请替换为实际的 `--home`。

```powershell
$homeDir = 'C:\RunRelay'
$boot = Join-Path $homeDir 'updater\runrelay-bootstrap.exe'
& $boot --home $homeDir --json check
Get-CimInstance Win32_Service -Filter "Name='RunRelayUpdater'" |
    Select-Object State, StartName, PathName
```

`check` 比较当前安装文件和受保护的摘要，不写入状态、不执行 Updater、不启动服务。初次安装时 `initialized` 为假，显示即将作为 Updater 来源的主程序。已有节点会显示磁盘上的启动器及已选中的 Updater。若 `pending` 为真，主程序可能尚未写完，先完成恢复。服务端的 `check` 与客户端的 `agent status` 分别检查磁盘和上次启动登记的信息。通过 Windows 服务状态核对实际启动路径。

### 首次设置

1. 在开发机使用配对的客户端目录执行 `runrelay --json agent keygen`。单独保管并备份 `release.key`，限制访问，禁止上传。只将 `release.pub` 送至服务器并核对命令返回的公钥 SHA-256。已有密钥不会覆盖。日常通信仍使用原证书。
2. 将主程序放在 `<home>/runrelay-agent.exe`，将独立启动器放在 `<home>/updater/runrelay-bootstrap.exe`。全新安装需要支持 Updater 的主程序（0.5.0 及以上）。主服务按 [README](../README.md#windows-服务与升级) 注册，安装路径和数据目录在此布局下相同。从 0.2.0 首次升级需要管理员本地备份替换。保持已有证书、任务、服务参数及防火墙范围。
3. 管理员预建 `cache`、`updates/inbox`、`updates/control`，在节点执行下列安装命令。注册使用 LocalService 和服务专属 SID。升级服务的安装不会自动放宽文件、服务或网络权限。

   ```powershell
   $homeDir = 'C:\RunRelay'
   & "$homeDir\updater\runrelay-bootstrap.exe" --home $homeDir --json check
   & "$homeDir\updater\runrelay-bootstrap.exe" --home $homeDir install
   ```

4. 保持目录仅管理员和系统可管理。按下表给服务 SID 增补最小权限，子目录授权应覆盖所需子项。主 Agent 的证书、锁、日志与 jobs 权限仍按 README。备份主服务原有安全描述符，保留原访问控制项，仅为升级服务添加对主服务的查询状态、启动和停止权限。
5. 在服务器按序启动 `RunRelayAgent` 和 `RunRelayUpdater`。检查 `Get-Service RunRelay*` 和客户端的 `agent status`。首次启用时 `update.previous` 为空。两个服务均无需在开发机注册。

| 位置 | NT SERVICE\RunRelayAgent | NT SERVICE\RunRelayUpdater |
| --- | --- | --- |
| 根目录、updates 目录 | 读取执行 | 读取执行 |
| 主 Agent 文件 | 读取执行 | 读取执行和写入 |
| updater 目录及其程序 | 无需授权 | 读取执行 |
| release.pub | 只读 | 只读 |
| limits.json | 读写，0.4.2 起新装主服务时自动授予 | 无需授权 |
| cache、jobs | 修改 | 无需授权 |
| updates/inbox | 修改 | 修改 |
| updates/control | 读取执行 | 修改 |
| service.log | 读写 | 读写 |

### 从旧升级服务迁移

1. 先暂停提交。核对节点版本、任务、签名公钥和目标摘要，确认 `running` 和 `queued` 为 0、`update.pending` 为假，且没有 `updates/inbox/request.json`。0.5.0 之前的节点应先通过原有单程序签名通道更新主程序并完成[配置迁移](#本地配置与旧版迁移)。
2. 在节点用管理员权限备份旧启动程序、服务的 `PathName`、`updates/control/state.json` 和配置。将已核对来源和 SHA-256 的新启动器放在 `updater/runrelay-bootstrap.exe`，沿用原启动程序的读取执行权限。保留旧文件以便恢复。按[检查安装](#检查安装)执行只读检查。
3. 只停止 `RunRelayUpdater`。在 Windows 服务控制管理器中只修改原服务的可执行路径和参数，命令行格式为 `"<home>\updater\runrelay-bootstrap.exe" --home "<home>" run`。保留服务名、服务账户、启动方式、恢复设置和权限。现有服务不重复执行 `install`。旧的 `runrelay-agent updater install` 命令现在也指向独立启动器，要求已放置新文件。
4. 启动 `RunRelayUpdater`，核对其实际路径和运行状态。从开发机检查 `agent status`，确认 `update.bootstrap` 使用新摘要，`update.current`、`update.updater` 和上一对版本都未改变。若切换失败，先停升级服务，在没有其他升级操作时恢复原启动路径、原程序和配套状态备份，再启动升级服务。
5. 以后仅更新启动器时，在节点上先停止升级服务，再原位备份、替换并检查独立 EXE，保持管理员控制的权限，最后启动升级服务并确认摘要。无需重启主服务或重新配对。

### 创建和部署整包

核实发布来源、节点和两个组件的 SHA-256。发布私钥保留在开发机。以下示例复用配对目录和独立发布密钥。创建文件时不会覆盖现有 ZIP。部署时暂停提交新任务。

```powershell
runrelay --json agent package --exe .\dist\runrelay-agent.exe --out server.zip
runrelay --json agent status
runrelay --json agent upgrade --package server.zip --dry-run
runrelay --json agent upgrade --package server.zip
runrelay --json agent status
```

- `package` 在本地创建固定四项的 ZIP，含 `manifest.json`、`manifest.sig`、`runrelay-agent.exe` 和 `runrelay-updater.exe`。默认复用同一 EXE，也可以用 `--updater PATH` 指定独立构建。每个程序最多 64 MiB。包不包含证书、私钥、配置、任务或计算程序。
- `--dry-run` 查询节点、验签并比较版本与摘要，不上传文件、不重启。查看 `agent_changed`、`updater_changed` 和 `upload_bytes`（程序原始字节数，不含传输开销）。同版同内容返回 0，实际部署会拒绝无变化请求。每个有变化的组件都必须具有更高的版本号。单独更新主程序仍可传 `--exe PATH`，与 `--package` 互斥。
- 客户端只读取固定条目，校验签名并按节点的一次性随机数、当前两个摘要、目标版本、大小、摘要和操作签名。通过双向 TLS 按文件传输，未变的组件跳过，两个相同目标只传一份。服务端不解压 ZIP。Agent 接收后，Updater 再次核验请求与程序内容，先试运行目标 Updater 的版本检查，再保存备份和进行中状态。
- 只换 Updater 时，主服务保持运行。主程序变化时会停止接收新任务，等待已受理的计算结束并重启，期间客户端可能暂时无法连接。确认启动成功后一起提交两个版本。客户端约等 120 秒，超时后操作可能仍在进行，先查状态，切勿重提计算。返回的 `deployment` 含实际部署计划。

### 回滚与恢复

从 0.6.1 起，Updater 重启时会区分中断发生的阶段。替换尚在进行时先恢复旧版。若已写入最终状态、只剩收件目录未清理，则清除失效请求和候选文件，保留已记录的结果。用 `runrelay --json agent status` 核对 `update.pending`、`update.error` 和两个组件的版本与摘要。

`runrelay --json agent rollback` 用签名请求切换到服务器上保存的上一对版本，无须上传程序。检查 `update.previous`、`update.previous_updater` 的版本和摘要，操作后复核当前两项。只保留一对可直接切换的上一版。配置、证书、任务和缓存不随软件回滚，已删除的数据不会恢复。

若启动失败，升级程序尝试恢复旧版。替换中断时，启动器根据受保护的进行中记录调用上次已提交的 Updater 恢复主程序。若无法恢复，管理员应核对 Windows 服务状态、`service.log`、`updates/control/state.json` 和备份摘要，保留现场，避免手动覆盖正常运行的程序。
