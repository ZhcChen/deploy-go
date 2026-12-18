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

## 未修复

第 3 层的保留清理仍会每小时持写锁约一分钟，心跳写库失败仍会断开连接；修复后断开可以重连，但触发源还在。修法方向：查询排除已清理的部署，并按部署分批提交。

## 上线证据（2026-12-18）

- 用户在对话中说“部署正式环境”。首次 `make deploy-production` 卡在新建 builder 拉取 `moby/buildkit` 镜像约 19 分钟（见部署手册“日志与排障”），中止时仍在构建阶段，控制面未改动；以 `DEPLOY_BUILD_PROXY_URL=` 重跑成功，总耗时 223 秒（Rust 176、Web 13、安装 13）。
- API/Web 新 PID 3618585/3618650，12:37:22 启动，`NRestarts=0`，`readyz`、`healthz`、公网均 200。
- 启动后保留清理持写锁，测试环境节点01 的凭证刷新连续 500，12:39:18 刷新成功并重连，凭证族未被撤销；12:39:53 自动升级到 0.3.38 成功，升级租约与维护锁为 0。
- 生产节点01（qfy-prod-1，用户授权重新绑定）：只读 `doctor` 全部通过后，13:26:56 在控制台撤销节点身份，13:27:39 重新生成安装命令（带 rebind 标记，安装 0.3.38），在节点执行成功；13:28:00 上线，新凭证族建立，撤销标记清除，三个服务 active，`RUNTIME_PAIRING` 为 0.3.38，原排队的升级任务转为成功。安装命令只经本机 `0600` 临时文件传到节点，用后删除。
- 预发布环境01（用户决定不再使用）：13:28:28 在控制台归档，审计 `node.archive`；其上的部署目标与历史记录保留。该机器（qfy-ali-test）上的 Agent 进程未停，仍会每分钟刷新凭证并收到 401。
- 流程缺口：凭证族因复用被撤销时 Agent 本身不是“已撤销”，直接重新生成的安装命令不带 rebind 标记，必须先手动撤销（已写入恢复手册）。
- **未验证**：线上尚未再次出现“心跳断开后刷新竞态”的真实场景，修复效果目前只有测试证据。
