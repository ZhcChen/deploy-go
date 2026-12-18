-- 按部署查任务的索引。
--
-- 此前 agent_tasks 只有覆盖准备任务的部分唯一索引（agent_tasks_one_prepare_per_deployment），
-- 按 deployment_id 查全部任务要全表扫描。日志保留清理对每个过期部署都做这样的查询，
-- 而且在同一个写事务里处理全部过期部署，线上持写锁约一分钟，期间心跳与凭证刷新拿不到写锁
-- （2026-12 节点因 refresh_token_reuse 离线的触发源）。deployment_id 为空的非部署任务不进索引。
CREATE INDEX agent_tasks_deployment ON agent_tasks (deployment_id) WHERE deployment_id IS NOT NULL;
