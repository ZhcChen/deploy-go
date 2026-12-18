---
date: 2026-12-18
topic: refresh-token-reuse-offline-nodes
---

# 写锁竞争后节点因 refresh_token_reuse 永久离线

2026-12-07 预发布环境01、2026-12-15 生产节点01 先后离线且无法自愈，控制面显示节点未被撤销。

## 现象

- 控制面日志先有一段 `database is locked` 与 `Agent 心跳写库失败`，连续 3 次后 `Agent 控制连接异常关闭 reason="heartbeat_write_failed"`。
- 几秒后该 Agent 的 `/api/v1/agent/refresh` 出现一次 200，紧接一个耗时数秒的 401，此后全部 401。
- `agent_credential_families.revoke_reason='refresh_token_reuse'`，审计有 `agent.refresh_token_reuse`。

## 根因（三层）

1. **Agent 刷新可被取消**：运行日志投递用 `tokio::time::timeout(5s, access.prepare())`。超时在 HTTP 请求等待服务端写锁时取消它并释放互斥锁，服务端仍在处理；控制连接随即用同一个旧 refresh token 再刷新一次。
2. **服务端把在途重复当成复用**：后发的请求先拿到写锁并完成轮换确认，迟到的请求发现旧 token 已确认，撤销整个凭证族。
3. **触发源是每小时的保留清理**：`purge_expired_output`（`api/src/deployments/runtime.rs`）在一个 `BEGIN IMMEDIATE` 事务里查出全部过期部署并逐个处理，查询不排除已清理过的部署，集合只增不减（12-07 为 702 个，12-17 为 1121 个），持写锁约 45–60 秒。12-17 全天的锁冲突都落在该任务运行后的一两分钟内。API 启动时也会跑一次，所以每次部署后节点要等约 2 分钟才能重连。

## 修复（0.3.38，`c6f81ed5`）

- Agent：刷新在独立任务中持锁完成并落盘，调用方取消只放弃等待，后续调用方复用待确认结果。
- 控制面：确认之前就已开始的同一 `rotation_id` 请求返回 401 `rotation_already_confirmed`，不撤销凭证族；确认之后才发出的请求仍按复用撤销。
- 两条回归用例（`cancelled_caller_does_not_cause_a_second_refresh_with_the_same_token`、`in_flight_duplicate_refresh_after_confirmation_does_not_revoke_the_family`），分别撤掉修复后均失败。

独立只读复核未发现阻止上线的问题，留下的已知局限：

- 在途判定用墙钟比较；确认时间在等待写锁之前取值，判定只会偏严。
- 新分支只写日志，不写审计。
- Agent 对 `expired_pending_rotation` 没有专门处理（既有行为，未实测）。

## 后续修复（0.3.38 之后，2026-12-18 19:58 已部署）

- **保留清理不再长时间持写锁**（第 3 层）：`purge_expired_output` 先在锁外查出“确实还有东西可清”的过期部署，再按部署各开一个短事务，持锁后重新确认可清理条件；过期预览先判断有无再删。常态下整轮只读。新增 migration `0045` 给 `agent_tasks(deployment_id)` 建部分索引，原先按部署查任务是全表扫描。
  - 证据：在正式库的临时副本上（用后删除），建索引 14 毫秒；新的候选查询 35 毫秒返回 0 行，旧查询 5–9 秒返回 1100 多行并在同一事务里逐个处理。
  - 回归用例 `retention_with_nothing_left_to_purge_does_not_take_the_write_lock`、`retention_commits_each_deployment_in_its_own_transaction`、`retention_rechecks_a_candidate_after_taking_the_write_lock`、`retention_selects_deployments_by_each_kind_of_purgeable_content`、`agent_tasks_deployment_index_serves_per_deployment_lookups`；还原旧实现后前两条失败，去掉锁内复检或候选条件的任一分支后对应用例失败。
  - 已知局限：任务结果与事件记录不一致的过期部署（SQL 判据比不出来）每轮仍会短暂取一次写锁后跳过；取锁等待超过忙等时限时本轮中止，下一轮重试。
  - 未改：`purge_over_capacity_output`（输出超过预算才运行，当前远低于预算）；心跳写库连续失败仍会断开连接。
- **安装命令自动带 rebind 标记**：Agent 已登记过且没有任何有效凭证族时，重新生成的安装命令直接带 `DEPLOY_GO_AGENT_REBIND=1`，不必先手动撤销。已归档节点保持原行为；凭证族未撤销、只是 refresh token 过期的节点不在此列，仍要先撤销。回归用例 `agent_without_an_active_credential_family_receives_a_rebind_command`。控制台“身份状态”在这种情况下仍显示有效，未改。
- 上线证据（用户说“部署正式环境”，提交 `e2913515`，未升版本号，节点不升级）：以 `DEPLOY_BUILD_PROXY_URL=` 复用镜像站模式的 builder，总耗时 195 秒（Rust 160、Web 3、安装 14）。API/Web 19:58:23 启动，`NRestarts=0`，`readyz`、`healthz`、公网均 200；migration 到 45，索引 `agent_tasks_deployment` 存在。测试环境节点01、生产节点01 在启动后 20 秒内恢复在线（上次部署因启动时的保留清理持锁，等了约 2 分钟）；启动后 3 分钟内 API 日志 195 行全部为 INFO，没有锁冲突、慢查询或 500，没有新撤销的凭证族。
- **未验证**：整点运行的那一轮保留清理尚未观察；安装命令自动带 rebind 标记没有在线上实际触发过。

## 上线证据（2026-12-18）

- 用户在对话中说“部署正式环境”。首次 `make deploy-production` 卡在新建 builder 拉取 `moby/buildkit` 镜像约 19 分钟（见部署手册“日志与排障”），中止时仍在构建阶段，控制面未改动；以 `DEPLOY_BUILD_PROXY_URL=` 重跑成功，总耗时 223 秒（Rust 176、Web 13、安装 13）。
- API/Web 新 PID 3618585/3618650，12:37:22 启动，`NRestarts=0`，`readyz`、`healthz`、公网均 200。
- 启动后保留清理持写锁，测试环境节点01 的凭证刷新连续 500，12:39:18 刷新成功并重连，凭证族未被撤销；12:39:53 自动升级到 0.3.38 成功，升级租约与维护锁为 0。
- 生产节点01（qfy-prod-1，用户授权重新绑定）：只读 `doctor` 全部通过后，13:26:56 在控制台撤销节点身份，13:27:39 重新生成安装命令（带 rebind 标记，安装 0.3.38），在节点执行成功；13:28:00 上线，新凭证族建立，撤销标记清除，三个服务 active，`RUNTIME_PAIRING` 为 0.3.38，原排队的升级任务转为成功。安装命令只经本机 `0600` 临时文件传到节点，用后删除。
- 预发布环境01（用户决定不再使用）：13:28:28 在控制台归档，审计 `node.archive`；其上的部署目标与历史记录保留。该机器（qfy-ali-test）上的 Agent 进程当时未停，仍每分钟刷新凭证并收到 401；同日 16:37（用户授权卸载）按恢复手册处理：先核对主机名与控制面登记一致（`iZbp1av9q87uija1odtivvZ`）、节点上无任务子进程、控制面无活动任务，在控制台撤销节点身份（审计 `agent.revoke`，`2026-12-18T08:37:39Z`），再运行安装器 `--uninstall`。卸载后三个服务与 updater 的单元、程序文件和 socket 均不存在，无相关进程；`/etc/deploy-go-agent/config`、`/var/lib/deploy-go-agent`（约 215MB，含应用工作目录）、`/var/lib/deploy-go-agent-updater` 和系统用户 `deploy-go-agent` 按安装器约定保留，未删除。该机器上的 frp 服务与经它到 qfy-test2 的 SSH 跳板不受影响。
- 流程缺口：凭证族因复用被撤销时 Agent 本身不是“已撤销”，0.3.38 直接重新生成的安装命令不带 rebind 标记，当时先手动撤销；已在“后续修复”中补上。
- **未验证**：线上尚未再次出现“心跳断开后刷新竞态”的真实场景，修复效果目前只有测试证据。
