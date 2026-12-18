# Agent 故障与恢复

## 适用范围

本手册用于 Agent 离线、凭证失效、重装/升级失败及 API 或 Agent 重启后的恢复。对真实节点查看日志、重启、清理或重装前，必须获得当前对话中的具体授权。

组件诊断容量、集中采集、目录权限和缺口说明见 `docs/runbooks/log-retention.md`；可靠任务输出不按组件日志轮转规则回收。

## 离线排查顺序

1. 在 Web 核对 Agent 是否已撤销、最后在线时间、版本、hostname 和节点 ID。
2. 经明确授权后，在节点以服务用户先执行只读诊断：

   ```bash
   sudo -u deploy-go-agent /usr/local/bin/deploy-go-agent status
   sudo -u deploy-go-agent /usr/local/bin/deploy-go-agent doctor
   ```

3. `doctor` 出现 `FAIL` 时按对应检查项修复。退出码为 `0` 只表示本机配置、凭证、Agent service 与匿名 HTTPS `/readyz` 没有决定性失败；`CONTROL_CHANNEL_AUTH` 固定为 `WARN/未验证`，因此不能据此认定 WSS upgrade、Agent 鉴权或心跳成功。
4. Agent 仍离线时，执行诊断输出的固定下一步命令，检查三个 unit 状态与最近日志：

   ```bash
   systemctl status deploy-go-agent deploy-go-agent-runner deploy-go-agent-executor
   journalctl -u deploy-go-agent -u deploy-go-agent-runner -u deploy-go-agent-executor --since '30 minutes ago' --no-pager
   ```

5. 核对 API `/readyz`、公开 HTTPS 地址、WSS 反向代理、DNS、时间和 TLS 信任。必要时核对 `/etc/deploy-go-agent/config` 的控制 URL，但不读取或输出 `/var/lib/deploy-go-agent/credentials.json` 内容。不要关闭 TLS 校验；不要手动把 token 拼进命令参数、shell history 或日志中试探。

Agent 会退避重连。access token 有效期为 30 分钟，并在到期前通过 refresh token 换取新 access/refresh token；同一 WebSocket 上的 `auth.refresh` 成功不会把节点短暂标为离线。确认后的旧 refresh token 被重用时，整个凭证族会被撤销并留下审计记录。

### 0.3.30 发布物下载前凭证刷新失败

`artifact_download_access_failed` 表示下载前的访问凭证准备失败，业务 release 尚未启动；
`artifact_download_failed` 表示传输、响应、摘要或本地 I/O 失败。
部署输出会记录固定 `stage/category`，可用时包含 `http_status`，组件诊断同时包含 task ID；
不记录 token、响应正文、URL、私有路径或数据库错误原文。

若 `stage=access category=http http_status=Some(500)`，按对应时间检索控制面的
`/api/v1/agent/refresh` 请求，并以 request ID 关联“Agent 凭证刷新数据库操作失败”。
该日志包含固定操作阶段和 SQLite 错误码：`5` 为 BUSY，`517` 为 BUSY_SNAPSHOT；
其他错误码需单独判断。0.3.30 刷新事务在读取前使用 `BEGIN IMMEDIATE`，
避免 WAL 读快照升级写事务的竞争窗口；锁等待仍受连接的 busy timeout 约束。
不要把数据库失败当作凭证失效进行重新绑定，也不要盲目重发业务部署。

### 控制面写锁竞争后节点因 `refresh_token_reuse` 永久离线（0.3.37 及更早）

症状：控制面日志先出现一段 `database is locked` 和 `Agent 心跳写库失败`，随后 `Agent 控制连接异常关闭 reason="heartbeat_write_failed"`；几秒后该 Agent 的 `/api/v1/agent/refresh` 有一次 200，紧接着一个耗时数秒的 401，之后全部 401。`agent_credential_families.revoke_reason='refresh_token_reuse'`，审计有 `agent.refresh_token_reuse`。2026-12-07 预发布环境01、2026-12-15 生产节点01 均为此故障。

根因：Agent 的运行日志投递以 5 秒超时包住凭证刷新，超时会在 HTTP 请求等待写锁时取消它，锁随之释放，但服务端仍在处理该请求；控制连接随即用同一个旧 refresh token 再发一次。后发的请求先拿到写锁并完成轮换确认，迟到的那个请求随后被判为复用，整个凭证族被撤销。

完整分析与上线证据见[解决记录](../solutions/2026-12-18-refresh-token-reuse-offline-nodes.md)。

修复（0.3.38 起）：Agent 在独立任务中持锁完成刷新，调用方取消不再中断刷新；服务端对“确认之前就已开始的同一 `rotation_id` 请求”返回 401 `rotation_already_confirmed`，不撤销凭证族，确认之后才发出的请求仍按复用撤销。

恢复：凭证族已撤销的节点无法自愈，重启 Agent 无效，也收不到自动升级；按下方“撤销与重新绑定”处理（需对该节点的明确授权）。注意此时 Agent 的“身份状态”仍显示有效。安装命令不带 `DEPLOY_GO_AGENT_REBIND=1` 时，安装器会因本机已有同一 Agent ID 的凭证而跳过重新登记，所以运行前必须核对命令里带有 rebind 标记：

- 含“已登记过且没有任何有效凭证族时自动带 rebind 标记”修复的控制面（0.3.38 之后的部署）：直接在节点详情“协同程序”页签点“重新生成安装命令”即可，审计 `agent.install_command.create` 的 `rebind` 为 `true`。两种情况不会自动带标记，仍要先点“撤销节点身份”：节点已归档；凭证族没有被撤销、只是 refresh token 过期（节点离线超过凭证有效期，刷新只返回 401，凭证族仍算有效，此时直接重新登记会得到 409 `agent_already_registered`）。
- 0.3.38 及更早的控制面只在 Agent 已被管理员撤销时才带该标记：要先点“撤销节点身份”，再点“重新生成安装命令”。

只读核对：

```bash
sqlite3 -readonly /var/lib/deploy-go/deploy-go.db "select f.revoked_at,f.revoke_reason from agent_credential_families f where f.agent_id='<agent_id>' order by created_at desc limit 1;"
```

## 撤销与重新绑定

管理员撤销 Agent 后，主控关闭活动 WebSocket、撤销 enrollment/access/refresh 凭证并把节点置为离线。恢复时：

1. 在 Web 为同一 Agent 重新生成安装命令。
2. 经授权在原节点运行带 rebind 标记的新命令。
3. 核对安装器没有覆盖不同 Agent ID，服务恢复在线后重新执行 `SystemInspect`。
4. 不删除节点、部署目标或历史部署记录。

若本地凭证文件损坏或丢失，不手工构造 refresh token；使用上述 rebind 流程。若怀疑 token 泄露，先撤销 Agent，再排查日志和命令历史。

## 重启与任务恢复

- API 重启时 Agent 节点先标为离线；Agent 重连后以新的 connection generation 取代旧连接。
- Agent 报告本地 durable runner journal 中的任务 ID、payload digest、状态和日志偏移，API 进行 reconcile。
- task ID/digest 一致且进程身份可验证时继续跟踪并补传日志；不一致、PID 身份不可证明或缺少原子完成标记时进入 `interrupted`。
- `interrupted` 不会自动重跑。核对应用状态后通过 retry 创建新 deployment，保留原记录和日志。
- 投递租约未 ACK 时可以重投同一 task；Agent 必须按 task ID 和 digest 返回已有状态，不能重复启动脚本。
- 两阶段 prepare 进程已结束但制品尚未上传时，Agent 对账会以 `Accepted` 请求主控按幂等路径重新下发 prepare；恢复制品上传后再发送终态，不会把未上传制品的 prepare 误报为 `succeeded`。

### 特权 release 终态与关联恢复

以下行为自 **0.3.31** 起生效。该修复在节点侧由 Agent 与 executor 实现，必须随配对发布物一起升级到节点；只升级控制面不会让节点上的 monitor 获得这些行为，旧版本 Agent 遇到同样的故障仍可能停留在 running。

- ReleaseStart 前 Agent 将 `deployment_id`、`target_run_id` 和 `PrivilegedRelease` phase 原子写入 task journal；恢复继续使用原 task/job ID 与 payload digest，不再次创建 release。
- reconcile 不在对账批处理里等待 monitor 所有权（owner 会一直持有到终态）：特权 release 任务一律按 `Accepted` 上报，由主控幂等重派并以 Duplicate ACK 重新挂接；同时派发独立的恢复任务，等待既有 owner 退出（旧连接关闭后 owner 会自行退出），再在持有所有权的状态下重读 durable journal、回填 descriptor 关联字段并续接原 job。只补关联字段，不得用早先快照覆盖 monitor 更新的输出游标或终态。取消恢复走同一入口。
- descriptor 暂时读不到（不是缺失或损坏）时，恢复任务按退避重试，不会放弃监控，也不会在缺少 descriptor 时抢先查询 executor；只有 descriptor 明确缺失或损坏才进入下一条的“只观察原 job”路径。
- descriptor 缺失、损坏或关联冲突时，只能凭可信核心 journal 查询原 executor job；不能重建事件时即使节点 job 成功也必须以 `interrupted` 回报。核心 journal 不可信时报告 `Unknown`，不查询 executor、不生成终态。
- executor 输出超限后，`truncated` 是 job 级标志，job 终态后**每一页**都为 true。Agent 必须先读完所有仍可读取的连续帧（可能多页），终态 `Failed/output_limit_exceeded` 再收敛为同码失败；其他截断、游标逆序或序号冲突不允许成功收敛。终态 job 的多页输出读完一页立即读下一页，不做退避。
- 终态 job 的输出不会再增长：executor 宣告的最后序号大于 Agent 已持久化序号，而连续约 13 秒（6 轮退避重试）仍读不到任何新帧，属于永久序号冲突，以 `interrupted` / `release_output_sequence_conflict` 收敛，不再无限等待，也不推断成功。
- 事件重建遇到永久数据错误（解析失败，或单行超过 1 MiB 的完整性违规）时，Agent 以 `interrupted` / `release_event_data_invalid` 收敛，终态前后的重建都是如此；磁盘写满、权限等系统 I/O 错误才按暂时错误退避重试。
- 输出已因超限被截断的 job，即使退出码为 0（超限与退出竞争时可能出现 `Succeeded` 且 `truncated=true`）也不会被报告成功：尾部事件可能已丢失，无法验证事件协议，Agent 保守地以 `interrupted` / `release_output_truncated_unexpectedly` 收敛。需要按只读排查确认节点侧实际结果，不要据此重发部署。
- `interrupted` 只表示 Agent 无法证明结果：Agent **不会**因此取消 executor 里仍在运行的 release job，也不会重跑它。运维必须先只读核对节点侧 job 的实际状态，再决定是否由有授权的人处理。
- durable 输出帧目录在最终 `TaskResult` 回执 ACK 前不会被回收，因此 journal 游标 `N` 对应的 1..=N 帧必然存在。若历史帧缺失、被软链接或目录替换、不可解析或超出单帧上限，属于永久完整性损坏：以 `interrupted` / `release_output_persistence_failed` 收敛，不得当作临时 I/O 无限重试；磁盘写满、权限等暂时性写入错误仍退避重试。
- 节点 release-job 的成功状态不等于控制面部署成功。只有控制面收到并投影 Agent `TaskResult` 后才确认父 deployment 终态；不要依据健康检查或 current release 手工补写状态。
- 控制面只由 Agent 生成的 `stage=release` `deploy.started` 外层边界事件（业务脚本不得输出，见 `docs/standards/deploy-script-contract.md`）把 target run 从 `downloading/artifact_download` 推进到 `running/release`；该事件在 monitor 挂接到真实 release job 之后才产生，通用 Running task state 不表示远端脚本已经开始。
- 投递面的暂时故障（本地 outbox 写入失败、journal 暂不可读）不会结束 monitor：它保留 `PrivilegedRelease` 恢复阶段退避重试，终态先 durable 保存，再重复投递同一个逻辑 `TaskResult`，期间不会再次启动 release。

## 本地任务或部署工作目录占用过高

### 0.3.24 分支发现 journal_error 与 Broker 启动失败

0.3.24 的可靠日志初始化可能先创建 2770 任务目录，在 `RestrictSUIDSGID`
保护下无法修正为 3700，留下没有 journal 的零状态 sidecar。四个残留即可占满
512 MiB 准入预留，即使没有实际日志。Broker 还会将其误当活动任务并拒绝启动。

修复版本先按 journal 权限契约创建根目录和任务目录。仅受管属主/组匹配、
2770/3700、空目录或唯一 schema=1 的零状态日志 sidecar、没有 journal、进程、
spec、输出或其他文件的目录可以免计预留；Broker 对同类 2770 残留跳过恢复。
这些文件保持原样，不删除、不 chmod；3770 活动目录不豁免身份校验。
失败 discovery 保留，旧 task 不自动重跑；新的部署请求会创建新的 discovery task。

部署修复控制面并等待节点自动升级后，只读核对：

```bash
systemctl is-active deploy-go-agent deploy-go-agent-runner deploy-go-agent-executor
journalctl -u deploy-go-agent-runner --since '5 minutes ago' --no-pager
```

`journal_error` 现在保留为分支发现错误码，节点日志记录初始化失败的内部原因；
日志预算不足单独返回 `node_log_spool_budget_exceeded`。不通过关闭 systemd 安全保护、
全局更改权限或删除任务根目录恢复。含额外文件或无法证明身份的目录仍须保留并调查。

### v18 日志与升级缓存回收

新成对版本重启并协商 v18 后，仅新任务启用 `log-delivery-v1.json` 和
`log-outbox-v1/`。stdout/stderr 每段 4 MiB；日志正文仍集中保存于控制面。
本地消息先持久化再发送，控制面完成日志/事件投影后返回 `task_event_receipt`。
连续确认才推进回收水位，断线后重放包括终态未确认任务；不会通过 reconcile 跳过缺失日志。
既有单任务正文预算保持不变，新格式 outbox 单任务 128 MiB、节点缓存预算 512 MiB。
降权 Runner 不枚举任务根目录，节点配额由 Agent 准入预留；特权输出也按节点配额检查。

旧任务保持原有格式与收尾语义。首次扫描写入 `legacy-log-migration-v1.json`，
旧日志登记为 retained，重启不重复登记。该标记不表示历史正文已上传，不能据此删除。
缺 journal、损坏 journal、未确认日志和未知布局默认保留，不手工清零发送偏移。

Runner Broker 的 cleanup 只接受任务 ID，不接受目录路径；它核对受管 spec、
终态与活动任务保护，并以创建者权限删除 checkout/staging。成功但未上传的 prepare staging 保留。
秘密文件销毁后，清理不再要求它们存在。不能以全局 chown/chmod 替代该权限契约。

相同版本和 manifest 的自动升级失败后，先等待 60 秒、再等待 300 秒，三次后暂停自动重试。
修复原因后可在控制面手动重试；新版本/manifest 独立计算。归档节点继续不自动升级，安装保持串行。
升级缓存默认 7 天回收，仅删除非当前、确认终态 job；交接过 executor 的任务，还必须有
`/var/lib/deploy-go-agent-updater/completions/<job_id>.json` 的 root 所有、不可组写终态证明。
无证明、未知旧目录和未决事务保留。

获准后可只读查看格式与容量：

```bash
du -sh /var/lib/deploy-go-agent/tasks /var/lib/deploy-go-agent/upgrades
find /var/lib/deploy-go-agent/tasks -maxdepth 2 -name 'log-delivery-v1.json' -o -name 'legacy-log-retained-v1.json'
ls -l /var/lib/deploy-go-agent-updater/completions
journalctl -u deploy-go-agent --since '1 hour ago' --no-pager
```

回滚旧 Agent 前先停止新任务准入，等待新格式任务终态且日志全部确认；保留 journal、sidecar、
outbox 和未确认分段。旧二进制不能直接接管新格式活跃任务。数据库 migration 按向前兼容保留。
内存验收同时记录 RSS/PSS 与 cgroup anon/file；不能把 file cache 当作堆泄漏，也不能用刚重启后的峰值代替同负载比较。

Agent 对 `tasks/` 与 `apps/deployments/` 的回收不是“删除正在运行目录”：活跃任务、终态但尚未
成功落库结果的任务，以及等待手动发布的 prepare staging 都会被保护。默认任务 journal 保留 7 天，
部署工作目录保留 30 天，Agent 启动后立即扫描并按 `DEPLOY_GO_AGENT_STORAGE_CLEANUP_INTERVAL_SECONDS`
（默认 1 小时）周期执行；终态结果发送后 checkout/staging 会先被后台回收，同一部署仍有活跃任务
时会暂缓回收，等待后续扫描处理。

部署工作目录由 runner 身份创建（属主 `deploy-go-runner`、权限 `2750`），Agent 自己无权删除。超过保留期的目录这样回收：

- Agent 每轮扫描判定哪些部署目录已超过 `DEPLOY_GO_AGENT_DEPLOYMENT_RETENTION_SECONDS` 且没有任务在用，
  再逐个向 runner broker（root）发 `reclaim_deployment` 请求，请求里只有部署目录名。
- broker 不读任何任务文件，只独立核对三件事：目标在 `apps/deployments` 下、是真实目录（不是符号链接）、
  修改时间早于 broker 自己读到的保留期；核对通过后删除，删完才应答。同一时刻只删一个，单个目录最长 10 分钟。
- 成功时 `deploy-go-agent-runner` 日志输出 `已回收过期部署工作目录`
  （`diagnostic_event="runner_deployment_root_reclaimed"`，带 `deployment_id`），Agent 的
  `执行节点存储回收完成` 行里 `removed_deployment_dirs` 计入这些目录。
- 失败时 broker 输出 `过期部署工作目录回收失败`（`runner_deployment_root_reclaim_failed`），Agent 输出
  `Runner 未能回收过期部署目录` 并带错误码：`reclaim_not_expired`（broker 认为未过期，通常是两个服务读到的
  保留期不一致）、`reclaim_failed`（删除出错，原因看 broker 日志；目录层数超过 256、超时、名字指向符号链接都在此列）。
  失败的目录保持原样，修改时间尽量恢复，下一轮继续尝试。
- Agent 输出 `Runner 正在回收其他部署目录，留待下一轮` 或 `有活动任务尚未写入任务描述，过期部署目录回收留待下一轮`
  属于正常顺延；连续多轮都是这两条才需要排查（前者看 broker 是否有删除卡住，后者看是否有任务长期停在执行中）。

注意事项：

- 修改保留期后要同时重启 `deploy-go-agent` 与 `deploy-go-agent-runner`：两者各自在启动时读取配置，
  只重启一个会出现 `reclaim_not_expired` 或迟迟不回收。
- prepare 成功后一直等待手动发布的部署，暂存内容同样在保留期（默认 30 天）后回收；此后再点发布会因暂存内容缺失而失败，
  需要重新发起部署。回收与同一部署的新任务恰好同时开始时结果相同。
- 0.3.38 及更早版本没有这条通道，Agent 日志会每小时对每个超期目录输出一条 `存储目录回收失败 … Permission denied`，
  目录只增不减。升级后的第一轮扫描逐个清掉积压，积压多时这一轮会持续较久，期间不影响任务启动与取消。
- Agent 已升级而 broker 还是旧进程时，broker 对该请求回 `invalid_request`，Agent 退回自己删除（仍会 `Permission denied`）；
  重启 `deploy-go-agent-runner` 后恢复。

处理步骤：

1. 先确认节点 Agent 已是含本地存储回收的版本，并核对 `/etc/deploy-go-agent/config` 中的三个
   `DEPLOY_GO_AGENT_*_RETENTION_SECONDS` / `DEPLOY_GO_AGENT_STORAGE_CLEANUP_INTERVAL_SECONDS`。
2. 查看 Agent 最近日志中 `执行节点存储回收完成` 的行，确认没有持续删除失败或越界告警；过期部署目录的回收看
   `journalctl -u deploy-go-agent-runner` 中的 `已回收过期部署工作目录` 与 `过期部署工作目录回收失败`。
3. 占用仍高时用 `du -sh /var/lib/deploy-go-agent/tasks /var/lib/deploy-go-agent/apps/deployments`
   做只读定位；不要手工删除 journal，避免破坏断线重放。
4. 若某个部署目录被保护且长时间不释放，先在主控确认部署已终态且无重试/手动发布排队；确认后
   通过 retry 或归档闭环，不要越过保留期直接清理。

## 升级失败

1. 查看安装器错误和 systemd 日志，确认失败发生在 v3 历史或 v4 当前 manifest 配对、checksum、unit/config 校验、executor/runner/updater Socket、Agent 重启还是健康检查。
2. 健康检查失败时确认 Agent、executor、updater 三个二进制、四个 unit 和 executor 配置已经成对恢复；旧环境仅有 Agent 时确认原 Agent 重新 active。
3. 不兼容 manifest 或架构必须修正发布物，不能跳过 SHA-256 或兼容矩阵。
4. rollback 后 Agent 仍离线时按“离线排查顺序”处理；不要删除 journal 来伪造恢复。

## 自动升级状态与人工恢复

自动升级只面向已经人工 bootstrap 到协议 v17、`agent_upgrade_v1`、executor v4 和 Linux
`x86_64` 成对发布物的节点。旧 Agent 会显示 `等待人工安装`，不会收到远程安装命令。

管理员可在节点列表/详情查看 `等待升级`、`等待上线`、`等待空闲`、`正在下载`、`正在安装`、
`等待重连`、`升级失败` 和 `架构不支持`。列表状态来自 HTTP 快照，WebSocket 只用于通知刷新；
WebSocket 断开不代表节点离线。

下载租约过期会由控制面自动收敛为 `upgrade_download_lease_expired` 并释放本任务维护锁，
确认发布目录和节点网络正常后可使用“重试”。安装或等待重连阶段不能直接重试，因为节点可能
仍在切换成对服务；必须先确认节点上的四个 unit、updater journal 和 Agent 版本。

若确认本次安装事务已经回滚或现场需要放弃恢复，管理员在升级详情执行“人工恢复”。该操作需要
当前 session 的 CSRF token，只允许 `installing`/`reconnecting`，会把任务标为失败并记录
`upgrade_manual_recovery_required`，同时仅释放该任务的维护锁。之后先按下面的节点侧核对完成
bootstrap 或重新安装成对发布物，再重试；不要直接删除 `/var/lib/deploy-go-agent/upgrades`、
updater transaction journal 或业务应用工作目录。

只读核对命令：

```bash
systemctl is-active deploy-go-agent deploy-go-agent-runner deploy-go-agent-executor deploy-go-agent-updater
find /var/lib/deploy-go-agent/upgrades -maxdepth 3 -type f -name 'upgrade-state.json' -o -name '*.json' -print
find /var/lib/deploy-go-agent-updater/transactions -maxdepth 1 -type f -name 'upgrade_*.json' -print
```

若 updater journal 处于 `committed`，不要再次安装；若处于 `rolled_back`，确认旧版本三个服务
均 active 后再从控制面重试；若处于 `stopped`、`switched` 或无法读取，保留现场并先人工确认，
必要时使用“人工恢复”释放控制面门禁。

## executor、终端或特权 release 不可用

1. v11 Agent 无法建立控制连接，或节点因 executor 故障离线时，先检查 `deploy-go-agent-executor` 是否 active，以及 `/run/deploy-go-agent/executor.sock` 是否为 `0660 root:deploy-go-agent`。
   若服务 active 但 `doctor` 的 `EXECUTOR_PROTOCOL` 失败，还应核对 Socket 的监听进程和命令行。旧版 executor 会忽略 `--help`、`--version` 等参数并重绑 Socket；主程序 `deploy-go-agent` 同样不识别 `--version`，未知参数会按主 Agent 启动（当前 shell 没有加载 `/etc/deploy-go-agent/config` 时在读取配置处退出），查版本看控制台节点详情或集中诊断日志的 `component_started`；不要仅凭 systemd 状态认定当前监听者就是受管服务。保留现场后，在获得节点恢复授权的前提下，只停止核实过的误启动进程，再重启受管 executor，并重新检查 `EXECUTOR_PROTOCOL`、`RUNTIME_PAIRING` 和 `PRIVILEGED_RELEASE`。
2. 核对 `/etc/deploy-go-agent/executor.json` 中 uid/gid 是否与 `id deploy-go-agent` 一致；不得输出 Agent 凭证文件。
3. v11 缺少 PTY 或 release executor 能力时会在启动前退出，不能继续承担普通部署。修复或重新运行同版本安装器后，按 executor、runner、Agent 顺序恢复服务。
4. 终端清理异常时先关闭活动会话或等待其收敛，再停止 Agent、runner 和 executor。不得直接删除 Socket 来假装 PTY 已退出。
5. 需要卸载时先撤销主控身份，再运行安装器的 `--uninstall`；凭证和任务数据默认保留，是否删除必须另行确认。
6. `doctor` 显示 executor v4、`privileged_release` capability 可用后，可在获准的测试节点执行 `sudo -u deploy-go-agent /usr/local/bin/deploy-go-agent privileged-release-self-test`。该命令不替代业务部署授权，也不得在生产节点擅自执行。

## 分支刷新或任务出现 invalid_task

症状：Web 刷新 Git 分支失败；`agent_tasks` 的 `result_json` 为 `{"error_code":"invalid_task"}`；节点 `/var/lib/deploy-go-agent/tasks/<task_id>` 存在但为空（journal 未写入）。

可能根因一：Agent systemd unit 启用 `RestrictSUIDSGID=true`。任务目录已由 setgid 父目录继承为 `3700/3770` 时，旧 Agent 仍无条件执行 `chmod 3700`，被 seccomp 以 EPERM 拒绝，导致 journal 写入未发生。

处理：
1. 升级到含目录权限守卫（已允许的 setgid 权限不重复 `chmod`）的 Agent 版本，重试刷新或重新提交任务。
2. 若旧版本必须临时恢复，可在 `deploy-go-agent.service.d` 添加 `RestrictSUIDSGID=false` 并重启 Agent；该放宽应在随后的 Agent 升级中移除。
3. 空任务目录可安全保留，Agent 会将其视为无 journal 并跳过；确认后也可按最小影响清理对应空目录。

可能根因二：`tasks` 根目录残留 `.probe_*` 等非法目录名。Agent 遍历任务目录时不应把探针目录误判为任务；含目录名校验的 Agent 版本会跳过这些目录。残留目录可移到 tasks 根目录之外，无需删除。

## Git 认证失败（git_authentication_failed）

症状：GitLab 已配置部署公钥，但 Agent 分支刷新或两阶段 prepare 仍返回 `git_authentication_failed`。

根因：OpenSSH 拒绝私钥文件权限不是 `0600`。旧 Agent 以 `0640` 写入 `tasks/<task_id>/git-key` 以便 runner 组读取，OpenSSH 会按“权限过宽”拒绝。

处理：
1. 升级到写入 `0600` 的 Agent 版本。Agent 的 Git 分支刷新以 Agent 用户直接读取 `git-key`；两阶段 runner 由 root runner broker 生成属主为 runner 用户的 `runner-git-key`（`0600`）后再启动，不依赖组读取。
2. 新版本部署后重新发起任务；无需修改 GitLab 公钥。
3. 不要手工把私钥改为其他权限或复制到系统目录；任务结束由 Agent 清理 `git-key` 与 `runner-git-key`。

## Git 检出失败诊断

两阶段 `prepare` 的 Git 失败必须先按 Agent 返回的具体 `error_code` 排查，不要把所有失败都当作克隆超时：

两阶段 prepare 的 Git 物化由 `deploy-go-runner` 单一负责。Agent 只校验受管路径并清理旧版本或失败任务留下的 checkout 残留，不会先以 `deploy-go-agent` 创建同一个 Git 目录。若日志同时出现两个执行身份对同一 checkout 执行 Git，应先确认节点 Agent 已升级到包含该责任边界修复的成对发布物。

- `git_authentication_failed`：检查 Git 凭证租约、执行用户、SSH 公钥和私钥权限。
- `git_repository_unreachable`：检查 DNS、路由、SSH 端口和仓库服务端可达性。
- `git_timeout`：确认任务 `timeout_seconds` 和 Git 各阶段耗时；只有原始错误确认为超时后才调整预算。
- `git_checkout_directory_invalid`：检查任务 checkout 目录是否残留非 Git 目录；Agent 只允许清理任务目录内的受管 checkout。
- `git_checkout_cleanup_failed`：保留现场并检查目录属主和权限，不得使用全局递归删除。
- `git_checkout_ownership_untrusted`：已存在的 checkout 目录或其 `.git` 的属主不是当前执行身份（或 Git 报了 `dubious ownership`）。部署日志的诊断行会给出执行身份 `euid/egid` 和 checkout、`.git`、父目录的 `uid/gid/mode`（只有数字，没有路径和内容），据此判断是旧 Agent 创建的残留还是被别的身份改过。不要设置全局或通配 `safe.directory`。
- `git_checkout_permission_denied`：Git 访问**本地文件系统**被拒绝（如 `Unable to create '.git/index.lock': Permission denied`），不是远端认证失败；0.3.32 及更早版本会把它误报成 `git_authentication_failed`。按诊断行里的 `uid/gid/mode` 核对目录权限与执行身份是否匹配。
- `git_commit_unavailable`：确认目标 commit 已推送到目标仓库且凭证可读取该 commit。

若出现 `fatal: detected dubious ownership in repository`，不要设置全局或通配 `safe.directory`。先确认 checkout 是否由旧 Agent 创建、是否存在半成品目录，以及当前 runner 是否为 `deploy-go-runner`；新版本会在 runner 物化前清理受管残留，并让 runner 从空目录创建 checkout。清理失败应按 `git_checkout_cleanup_failed` 处理，不能手工删除活动任务目录。

Git 物化逻辑会在任务 checkout 目录存在但缺少 `.git` 时安全清理该受管目录并重新克隆；清理失败会返回独立错误，不再伪装成“检出目录不是 Git 仓库”。`fetch` 的认证失败、网络错误和超时也会保留原始分类。

## Git sparse checkout 失败

`git_sparse_checkout_invalid` 表示来源策略或路径规则未通过 Agent 二次校验；
`git_sparse_checkout_unavailable` 表示 partial clone 或 sparse checkout 能力不可用，
或 `sparse-checkout set` 规则物化执行失败（没有单独的 `failed` 错误码）。sparse 不会静默回退为 full，
避免未声明资料进入构建工作区。paths 相对仓库根锚定，只会物化声明的路径。

处理顺序：

1. 在 Web 核对来源的 `source_materialization` 是否为显式 sparse、paths 是否包含构建入口和依赖目录。
2. 核对目标 Agent 已升级到协议 v16 并上报 `git_sparse_checkout_v1`；升级前不能通过手工修改 deployment snapshot 绕过门禁。
3. 修正来源策略后重新保存、刷新分支并生成新预览；已确认部署仍使用原 snapshot，不能直接改历史部署。
4. 若 partial clone 失败，先修复 Agent 的 Git 版本、网络或仓库服务端能力；需要完整检出时，应由管理员明确把来源策略改为 full 并重新生成部署。

## 本地复演

```bash
cargo test -p deploy-go-api --test agents -- agent_websocket:: agent_dispatcher::
cargo test -p deploy-go-api --test deployments -- deployment_runtime:: deployment_recovery::
cargo test -p deploy-go-agent --test recovery
make agent-install-check
```

恢复测试必须使用可控 clock、本地 mock WSS/HTTP 和隔离目录。
