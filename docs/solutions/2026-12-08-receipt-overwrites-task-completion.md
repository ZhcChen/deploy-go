---
date: 2026-12-08
topic: receipt-overwrites-task-completion
---

# 日志回执覆盖完成状态：脚本成功的任务被报告为无退出码的失败

2026-12-08 qfy-malls 反馈测试部署反复出现“prepare 日志已写出 `[完成] deploy-go-prepare 完成`，任务却是 failed、release 未执行”，近 4 次 3 次失败，重试有时成功。

## 现象

- 任务结果为 `{"status":"failed","exit_code":null,"error_code":null,"summary":null}`；控制台显示退出码“-”、错误“-”，目标运行的错误码只有状态串 `failed`。
- 结果事件在 `deploy.finished` 之后约 5ms 发出；两阶段准备的制品上传根本没有开始，发布门禁因此不会派发 release。
- 节点 `/var/lib/deploy-go-agent/tasks/<task_id>/completion.json` 是 `{"exit_code":0,"error_code":null}`，但同目录 `journal.json` 仍是 `state=running`、`pid` 未清、`exit_code=null`，而 `result_sequence` 已有值。成功对照的 journal 是 `succeeded`、`exit_code=0`。

`pid` 未清是关键：`apply_completion` 会清掉 `pid`，磁盘上还留着它，说明完成状态写入后又被一份旧快照整份覆盖。

## 根因

Agent 内有两个写者对同一个 `journal.json` 做“读整份 → 写整份”，却没有互斥：

1. `Executor::poll_completion` 读取 journal、应用 `completion.json`、写回，**不持** `event_lock`。
2. `TaskEventReceipt` 回执处理在 `event_lock` 内 `load` 后**无条件** `store_journal`，然后 `acknowledge`。

任务结束时最后一批日志的回执集中到达。回执处理读到旧的 `running` 状态，在 `poll_completion` 写入 `Succeeded` 之后把旧状态写回。随后监控循环的 `drain_outputs` 从磁盘重载，拿到 `running`：两阶段准备跳过制品上传；`send_result` 再次重载，`result_for` 把非终态一律映射为 `Failed`，于是上报无退出码的失败。

回执写回原本的用意是：`load` 会用 outbox 中的 checkpoint 修正 journal，而 `acknowledge` 会删除 outbox 文件，必须先把修正落盘。常态下磁盘 journal 已含 checkpoint，这次写回没有必要。

## 影响面

正式库同型结果（`status=failed`、`exit_code` 与 `error_code` 均为空）自 2026-11-16 起共 18 次：`deployment_prepare` 7 次（全部在 12-07、12-08），`deployment_release` 11 次。结尾事件越多（多模块构建）越容易撞上。

- prepare 中招：制品未上传，release 未执行，重试安全。已核对 qfy-malls 的 3 个样本，均符合上述特征。
- release 的 11 次**未确认**是同一原因：唯一还能在测试环境节点01上查到的样本（`task_01M97D2AAARXH5KSX2PHWF3DPX`）没有 `completion.json`，走的是特权发布路径，不经过 `poll_completion`；其余样本在其他节点，未查。

## 修复

- 回执处理改用 `load_persisting_checkpoint`：只有 outbox checkpoint 确实修正了 journal 时才写回，常态下不写。
- `poll_completion` 的两个调用点改为 `poll_completion_locked`，在 `event_lock` 内应用 completion，与 `drain_*`、`deliver`、`send_result` 的“重载 → 写回”互斥。
- 回归测试 `receipt_never_rewrites_task_journal`（回执不改写已含 checkpoint 的 journal）与 `completion_is_applied_under_event_lock`；两者都经变异验证（恢复无条件写回、去掉加锁，测试分别失败）。

## 排查方法

```sql
-- 同型失败：Agent 上报 failed 但没有任何退出码或错误码
SELECT stage, substr(finished_at,1,10), COUNT(*) FROM agent_tasks
WHERE status='failed' AND json_extract(result_json,'$.exit_code') IS NULL
  AND json_extract(result_json,'$.error_code') IS NULL GROUP BY 1,2 ORDER BY 2 DESC;
```

然后在节点上对比该任务目录的 `completion.json` 与 `journal.json`：前者 `exit_code:0`、后者仍为 `running` 且带 `pid`，即为本问题。

## 教训

- 同一份持久化状态的所有读改写必须走同一把锁，或者只写自己负责的字段；“读出来原样写回”不是无害操作。
- `result_for` 把非终态映射为 `Failed` 掩盖了“在非终态上发结果”的逻辑错误；看到无退出码、无错误码的失败，先怀疑状态被覆盖，而不是脚本失败。
- 不要在节点上运行 `deploy-go-agent --version`：这个二进制不认该参数，会按 Agent 启动。查版本看 `journalctl -u deploy-go-agent` 启动日志里的 `version` 字段。

## 上线记录（2026-12-08）

- 修复 `89741321`，五组件升至 0.3.37（`0c189005`）。门禁在本机执行：`make api-check`（999 个测试通过）、`make agent-check`、`make docs-check`、`make api-client-check`、`make deploy-production-check`。远端 `rust-check` 未能作为证据：远端源码 mtime 统一为 1970，cargo 复用了缓存里另一版本的 `agent-protocol` 产物（含本仓库不存在的 `release_parameters` 字段）而编译失败，与本修复无关；清理远端缓存需另行授权。
- 用户在对话中说“部署正式环境”。部署前核对 qfy-test2 身份 `DESKTOP-H0KSULB`、x86_64，API/Web active，无活动部署、任务或进行中的升级。`make deploy-production` 成功（总 482 秒，远程构建 465 秒），API 18:12:51 启动，`NRestarts=0`，`/healthz` 返回 ok，Web 200。
- 节点自动升级：测试环境节点01（`DESKTOP-H0KSULB`）18:13:45 起运行 0.3.37，生产节点（`iZbp15rbuh6t405dsbcwpcZ`）随后升级成功；预发布节点（`iZbp1av9q87uija1odtivvZ`）自 2026-12-07 06:56 起离线，升级任务处于 `waiting_for_online`，上线后自动升级。API 启动初期自动升级扫描出现 `database is locked`，随后自行恢复派发。
- 修复后的真实两阶段部署尚未验证，待 qfy-malls 重发后核对。
