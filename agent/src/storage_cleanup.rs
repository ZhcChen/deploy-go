use std::{
    collections::HashSet,
    fs, io,
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use deploy_go_agent_protocol::{DeploymentReleaseTask, DeploymentStage};
use tracing::{debug, info, warn};

use crate::{
    journal::{JournalError, JournalState, JournalStore, TaskJournal},
    runner::RunnerSpec,
};

pub const DEFAULT_TASK_RETENTION_SECONDS: u64 = 7 * 24 * 60 * 60;
pub const DEFAULT_DEPLOYMENT_RETENTION_SECONDS: u64 = 30 * 24 * 60 * 60;
pub const DEFAULT_STORAGE_CLEANUP_INTERVAL_SECONDS: u64 = 60 * 60;

/// 解析 `DEPLOY_GO_AGENT_DEPLOYMENT_RETENTION_SECONDS`：缺失、无法解析或为 0 时取默认值。
///
/// Agent 与 runner broker 各自读取同一份本机配置，必须按同一规则解析，否则两边对“是否过期”的判断会不一致。
pub fn deployment_retention_from(value: Option<&str>) -> Duration {
    Duration::from_secs(
        value
            .and_then(|value| value.parse::<u64>().ok().filter(|&value| value > 0))
            .unwrap_or(DEFAULT_DEPLOYMENT_RETENTION_SECONDS),
    )
}

const PRIVILEGED_TASK_FILE: &str = "privileged-release-task.json";
const RUNNER_SPEC_FILE: &str = "runner-spec.json";
const JOURNAL_FILE: &str = "journal.json";
const UPLOADED_ARTIFACT_FILE: &str = "artifact.tar";

#[derive(Clone, Debug)]
pub struct StorageCleanup {
    data_dir: PathBuf,
    tasks_root: PathBuf,
    deployments_root: PathBuf,
    task_retention: Duration,
    deployment_retention: Duration,
    delegate_expired_deployment_roots: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub removed_upgrade_dirs: usize,
    pub removed_task_dirs: usize,
    pub removed_deployment_dirs: usize,
    pub removed_checkout_dirs: usize,
    pub removed_artifact_dirs: usize,
    pub removed_upload_archives: usize,
    pub reclaimed_deployments: usize,
    /// 已超过保留期、但交给 runner broker 删除的部署目录名（见 `with_delegated_deployment_roots`）。
    pub expired_deployment_roots: Vec<String>,
}

/// 把一个部署目录交给 broker 删除之前的最后一次判定。
#[derive(Debug, PartialEq, Eq)]
enum ReclaimState {
    /// 已过期，且没有活动任务引用它。
    Reclaim,
    /// 未过期，或有活动任务正在使用。
    Keep,
    /// 有活动任务读不出引用的部署，无法确定是否在用。
    Undetermined,
}

#[derive(Clone, Debug)]
struct TaskReference {
    deployment_id: String,
    stage: DeploymentStage,
    checkout_dir: Option<PathBuf>,
    artifact_dir: Option<PathBuf>,
}

impl StorageCleanup {
    pub async fn cleanup_runner_sources(
        &self,
        client: &crate::runner_service::RunnerServiceClient,
    ) {
        let Ok(entries) = fs::read_dir(&self.tasks_root) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(task_id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !valid_storage_name(&task_id) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(journal) = JournalStore::new(self.tasks_root.clone()).load(&task_id) else {
                continue;
            };
            if terminal(&journal.state)
                && !active(&journal)
                && journal.result_sequence.is_some()
                && entry.path().join(RUNNER_SPEC_FILE).is_file()
                && let Err(error) = client.cleanup(&task_id).await
            {
                debug!(%task_id, %error, "Runner 存储回收暂缓");
            }
        }
    }
    pub fn new(
        data_dir: PathBuf,
        task_retention: Duration,
        deployment_retention: Duration,
    ) -> Self {
        Self {
            tasks_root: data_dir.join("tasks"),
            deployments_root: data_dir.join("apps").join("deployments"),
            data_dir,
            task_retention,
            deployment_retention,
            delegate_expired_deployment_roots: false,
        }
    }

    /// runner broker 可达时，超过保留期的部署目录不由 Agent 自己删除，而是记入
    /// `CleanupReport::expired_deployment_roots`，再由 `reclaim_expired_deployment_roots` 交给 broker。
    ///
    /// 部署工作目录由 runner 身份创建（`2750`），Agent 只有组读权限，自己删除必然 `Permission denied`。
    /// 没有 broker 的环境保持原行为，由 Agent 自己删除。
    pub fn with_delegated_deployment_roots(mut self, delegated: bool) -> Self {
        self.delegate_expired_deployment_roots = delegated;
        self
    }

    /// 把 `run_once` 记下的过期部署目录逐个交给 runner broker 删除，返回实际删除的数量。
    ///
    /// 哪些部署仍在使用只有 Agent 能判定（任务 journal 归它所有），broker 只负责安全地删除并独立核对年龄。
    /// broker 是旧版本（不认识该请求）时退回由 Agent 自己删除，与升级前的行为一致。
    pub async fn reclaim_expired_deployment_roots(
        &self,
        client: &crate::runner_service::RunnerServiceClient,
        names: Vec<String>,
    ) -> usize {
        use crate::runner_service::ReclaimError;

        let mut removed = 0;
        for name in names {
            // 前面的删除可能持续较久，期间这个部署可能又有任务开始：发请求前重新确认一次。
            let cleanup = self.clone();
            let candidate = name.clone();
            let state = tokio::task::spawn_blocking(move || {
                cleanup.deployment_root_reclaim_state(&candidate)
            })
            .await
            .unwrap_or(ReclaimState::Keep);
            match state {
                ReclaimState::Reclaim => {}
                ReclaimState::Keep => continue,
                ReclaimState::Undetermined => {
                    // 有任务正在执行但读不到它用的是哪个部署（例如刚受理、任务描述还没写完）：
                    // 这一轮不再交给 broker 删除任何目录，下一轮再判定。
                    info!("有活动任务尚未写入任务描述，过期部署目录回收留待下一轮");
                    break;
                }
            }
            match client.reclaim_deployment(&name).await {
                Ok(()) => removed += 1,
                Err(ReclaimError::Unsupported) => {
                    let cleanup = self.clone();
                    let candidate = name.clone();
                    let removed_locally = tokio::task::spawn_blocking(move || {
                        remove_managed_tree(
                            &cleanup.deployments_root.join(candidate),
                            &cleanup.data_dir,
                            &mut CleanupReport::default(),
                        ) > 0
                    })
                    .await
                    .unwrap_or(false);
                    if removed_locally {
                        removed += 1;
                    }
                }
                Err(ReclaimError::Busy) => {
                    info!(deployment_id = %name, "Runner 正在回收其他部署目录，留待下一轮");
                    break;
                }
                // 目录在这期间已经不在了（例如同一部署的终态回收先一步删掉）。
                Err(ReclaimError::Rejected(code)) if code == "reclaim_not_found" => {}
                Err(error) => {
                    warn!(deployment_id = %name, error = %error, "Runner 未能回收过期部署目录");
                }
            }
        }
        removed
    }

    fn deployment_root_reclaim_state(&self, name: &str) -> ReclaimState {
        if self.deployment_retention.is_zero()
            || !valid_storage_name(name)
            || path_age_secs(&self.deployments_root.join(name), unix_time())
                .is_none_or(|age| age < deployment_retention_secs(self))
        {
            return ReclaimState::Keep;
        }
        let entries = match fs::read_dir(&self.tasks_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return ReclaimState::Reclaim,
            // 读不到任务目录就无法判断哪些部署仍在使用。
            Err(_) => return ReclaimState::Undetermined,
        };
        let store = JournalStore::new(self.tasks_root.clone());
        let mut undetermined = false;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(task_id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !valid_storage_name(&task_id) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(journal) = store.load(&task_id) else {
                continue;
            };
            if !active(&journal) {
                continue;
            }
            match read_task_reference(&path) {
                Some(reference) if reference.deployment_id == name => return ReclaimState::Keep,
                Some(_) => {}
                None => undetermined = true,
            }
        }
        if undetermined {
            ReclaimState::Undetermined
        } else {
            ReclaimState::Reclaim
        }
    }

    pub fn run_once(&self) -> CleanupReport {
        let mut report = CleanupReport::default();
        if self.task_retention.is_zero() && self.deployment_retention.is_zero() {
            return report;
        }
        let now = unix_time();
        self.cleanup_upgrades(now, &mut report);
        let entries = match fs::read_dir(&self.tasks_root) {
            Ok(entries) => entries.flatten().collect::<Vec<_>>(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                warn!(path = %self.tasks_root.display(), error = %error, "任务目录扫描失败");
                return report;
            }
        };
        let mut references: Vec<(PathBuf, TaskReference)> = Vec::new();
        let mut reclaimed_deployments = HashSet::new();
        let mut active_ids = HashSet::new();
        for entry in &entries {
            let path = entry.path();
            if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir())
                || !path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .is_some_and(valid_storage_name)
            {
                continue;
            }
            let Some(task_id) = path.file_name().and_then(|value| value.to_str()) else {
                continue;
            };
            let store = JournalStore::new(self.tasks_root.clone());
            let Ok(journal) = store.load(task_id) else {
                continue;
            };
            if active(&journal)
                && let Some(reference) = read_task_reference(&path)
            {
                active_ids.insert(reference.deployment_id);
            }
        }
        for entry in entries {
            let path = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir())
                || !valid_storage_name(entry.file_name().to_str().unwrap_or_default())
            {
                continue;
            }
            let store = JournalStore::new(self.tasks_root.clone());
            let Some(task_id) = path.file_name().and_then(|value| value.to_str()) else {
                continue;
            };
            let journal = match store.load(task_id) {
                Ok(journal) => journal,
                Err(JournalError::Missing) | Err(JournalError::InvalidJournal) => {
                    // 无法证明终态与日志交付时保留现场，目录年龄不能替代确认。
                    continue;
                }
                Err(_) => continue,
            };
            let reference = read_task_reference(&path);
            let terminal = terminal(&journal.state);
            let confirmed = terminal
                && (journal.result_sequence.is_some()
                    || path_age_secs(&path, now)
                        .is_some_and(|age| age >= task_retention_secs(self)));
            if confirmed {
                let deployment_busy = reference
                    .as_ref()
                    .is_some_and(|reference| active_ids.contains(reference.deployment_id.as_str()));
                let reclaim_deployment = if deployment_busy {
                    false
                } else {
                    cleanup_terminal_sources_inner(
                        &path,
                        &journal,
                        reference.as_ref(),
                        &self.data_dir,
                        &mut report,
                    )
                };
                if reclaim_deployment {
                    report.reclaimed_deployments += 1;
                    if let Some(reference) = &reference {
                        reclaimed_deployments.insert(reference.deployment_id.clone());
                    }
                }
            }
            if terminal
                && !crate::log_delivery::cleanup_protected(&path)
                && path_age_secs(&path, now).is_some_and(|age| age >= task_retention_secs(self))
                && remove_managed_tree(&path, &self.data_dir, &mut report) > 0
            {
                report.removed_task_dirs += 1;
                continue;
            }
            if let Some(reference) = reference {
                references.push((path, reference));
            }
        }
        self.cleanup_deployment_roots(now, &references, &reclaimed_deployments, &mut report);
        report
    }

    fn cleanup_upgrades(&self, now: i64, report: &mut CleanupReport) {
        let root = self.data_dir.join("upgrades");
        let active = crate::agent_upgrade::UpgradeStateStore::new(self.data_dir.clone()).load();
        let Ok(current) = active else {
            return;
        };
        let Ok(entries) = fs::read_dir(&root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir())
                || !entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with("upgrade_") && valid_storage_name(name))
                || current.as_ref().is_some_and(|state| {
                    path.file_name().and_then(|v| v.to_str()) == Some(&state.job_id)
                })
            {
                continue;
            }
            let Ok(Some(state)) = crate::agent_upgrade::UpgradeStateStore::new(path.clone()).load()
            else {
                continue;
            };
            if !matches!(state.phase.as_str(), "failed" | "succeeded")
                || (path.join("executor-handoff-v1").exists()
                    && !upgrade_transaction_finished(
                        &PathBuf::from("/var/lib/deploy-go-agent-updater/completions")
                            .join(format!("{}.json", state.job_id)),
                        &state,
                        0,
                    ))
                || path.file_name().and_then(|v| v.to_str()) != Some(&state.job_id)
                || chrono::DateTime::parse_from_rfc3339(&state.updated_at)
                    .ok()
                    .is_none_or(|finished| {
                        now.saturating_sub(finished.timestamp())
                            < DEFAULT_TASK_RETENTION_SECONDS as i64
                    })
            {
                continue;
            }
            if remove_managed_tree(&path, &self.data_dir, report) > 0 {
                report.removed_upgrade_dirs += 1;
            }
        }
    }

    fn cleanup_deployment_roots(
        &self,
        now: i64,
        references: &[(PathBuf, TaskReference)],
        reclaimed_deployments: &HashSet<String>,
        report: &mut CleanupReport,
    ) {
        let mut active_ids: HashSet<&str> = HashSet::new();
        let mut prepare_succeeded: HashSet<&str> = HashSet::new();
        for (path, reference) in references {
            let store = JournalStore::new(self.tasks_root.clone());
            let Some(task_id) = path.file_name().and_then(|value| value.to_str()) else {
                continue;
            };
            let Ok(journal) = store.load(task_id) else {
                continue;
            };
            if active(&journal) {
                active_ids.insert(&reference.deployment_id);
                continue;
            }
            if let (DeploymentStage::Prepare, JournalState::Succeeded) =
                (reference.stage.clone(), journal.state)
            {
                prepare_succeeded.insert(&reference.deployment_id);
            }
        }
        let entries = match fs::read_dir(&self.deployments_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => {
                warn!(path = %self.deployments_root.display(), error = %error, "部署工作目录扫描失败");
                return;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !valid_storage_name(&name) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            if active_ids.contains(name.as_str()) {
                continue;
            }
            if reclaimed_deployments.contains(&name) {
                if remove_managed_tree(&path, &self.data_dir, report) > 0 {
                    report.removed_deployment_dirs += 1;
                }
                continue;
            }
            if prepare_succeeded.contains(name.as_str())
                && path_age_secs(&path, now)
                    .is_some_and(|age| age < deployment_retention_secs(self))
            {
                // 保留可能仍处于手动等待发布阶段的 staging。
                continue;
            }
            // 不立即删除空目录：workspace 快照可能在 journal 写入前创建部署目录，
            // 空目录删除会与正在开始的 prepare 竞争。
            if path_age_secs(&path, now).is_none_or(|age| age < deployment_retention_secs(self)) {
                continue;
            }
            if self.delegate_expired_deployment_roots {
                report.expired_deployment_roots.push(name);
            } else if remove_managed_tree(&path, &self.data_dir, report) > 0 {
                report.removed_deployment_dirs += 1;
            }
        }
    }
}

fn upgrade_transaction_finished(
    proof: &Path,
    state: &crate::agent_upgrade::UpgradeState,
    expected_uid: u32,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(metadata) = fs::symlink_metadata(proof) else {
        return false;
    };
    if !metadata.is_file()
        || metadata.uid() != expected_uid
        || metadata.nlink() != 1
        || metadata.mode() & 0o022 != 0
        || metadata.len() > 4096
    {
        return false;
    }
    let Ok(bytes) = fs::read(proof) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    value["job_id"] == state.job_id
        && value["target_version"] == state.target_version
        && value["manifest_digest"] == state.manifest_digest
        && matches!(value["state"].as_str(), Some("committed" | "rolled_back"))
}

pub(crate) fn cleanup_executor_terminal_sources(
    task_dir: &Path,
    journal: &TaskJournal,
    data_dir: &Path,
) {
    let mut report = CleanupReport::default();
    let reference = read_task_reference(task_dir);
    if reference.as_ref().is_some_and(|reference| {
        active_same_deployment_exists(task_dir, data_dir, &reference.deployment_id)
    }) {
        return;
    }
    cleanup_terminal_sources_inner(task_dir, journal, reference.as_ref(), data_dir, &mut report);
}

fn cleanup_terminal_sources_inner(
    task_dir: &Path,
    journal: &TaskJournal,
    reference: Option<&TaskReference>,
    data_dir: &Path,
    report: &mut CleanupReport,
) -> bool {
    if crate::log_delivery::enabled(task_dir) && !crate::log_delivery::finalized(task_dir)
        || !terminal(&journal.state)
        || journal.result_sequence.is_none()
        || task_dir
            .file_name()
            .and_then(|value| value.to_str())
            .is_none_or(|name| !valid_storage_name(name))
    {
        return false;
    }
    let Some(reference) = reference else {
        return false;
    };
    let uploaded = task_dir.join(UPLOADED_ARTIFACT_FILE).is_file();
    let mut reclaimed = false;
    let remove_checkout = reference.stage == DeploymentStage::Release
        || journal.state != JournalState::Succeeded
        || uploaded;
    if remove_checkout
        && let Some(checkout) = &reference.checkout_dir
        && source_path_allowed(checkout, task_dir, data_dir, &reference.deployment_id)
        && remove_managed_tree(checkout, data_dir, report) > 0
    {
        report.removed_checkout_dirs += 1;
        reclaimed = true;
    }
    let remove_artifact = reference.stage == DeploymentStage::Release
        || journal.state != JournalState::Succeeded
        || uploaded;
    if remove_artifact
        && let Some(artifact) = &reference.artifact_dir
        && source_path_allowed(artifact, task_dir, data_dir, &reference.deployment_id)
        && remove_managed_tree(artifact, data_dir, report) > 0
    {
        report.removed_artifact_dirs += 1;
        reclaimed = true;
    }
    if remove_artifact
        && uploaded
        && remove_managed_tree(&task_dir.join(UPLOADED_ARTIFACT_FILE), data_dir, report) > 0
    {
        report.removed_upload_archives += 1;
    }
    if reclaimed {
        remove_empty_deployment_parent(reference.artifact_dir.as_deref(), data_dir, report);
    }
    reclaimed
}

/// 任务描述文件的大小上限；正常文件只有几 KB。
const MAX_TASK_FILE_BYTES: u64 = 1024 * 1024;

/// 读取任务目录里的描述文件。
///
/// 任务执行期间目录对 runner 组可写，不可信构建可以在里面放任意文件，而读取方可能是 root（runner broker
/// 的终态回收）：不跟随符号链接、不在管道上阻塞、限制大小，并且只认与任务目录同一属主、没有其他硬链接的
/// 普通文件（任务目录和里面的描述文件都由 Agent 创建，runner 放进去的文件属主不同）。读不到就当作没有。
fn read_task_file(task_dir: &Path, name: &str) -> Option<Vec<u8>> {
    use std::os::unix::fs::MetadataExt;

    let owner = fs::symlink_metadata(task_dir).ok()?.uid();
    read_task_file_owned_by(task_dir, name, owner)
}

fn read_task_file_owned_by(task_dir: &Path, name: &str, owner: u32) -> Option<Vec<u8>> {
    use std::{
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };

    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(task_dir.join(name))
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file()
        || metadata.uid() != owner
        || metadata.nlink() != 1
        || metadata.len() > MAX_TASK_FILE_BYTES
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_TASK_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_TASK_FILE_BYTES).then_some(bytes)
}

fn read_task_reference(task_dir: &Path) -> Option<TaskReference> {
    if let Some(bytes) = read_task_file(task_dir, PRIVILEGED_TASK_FILE)
        && let Ok(task) = serde_json::from_slice::<DeploymentReleaseTask>(&bytes)
    {
        return Some(TaskReference {
            deployment_id: task.deployment_id,
            stage: DeploymentStage::Release,
            checkout_dir: Some(PathBuf::from(task.checkout_dir)),
            artifact_dir: Some(PathBuf::from(task.artifact_dir)),
        });
    }
    let bytes = read_task_file(task_dir, RUNNER_SPEC_FILE)?;
    let spec: RunnerSpec = serde_json::from_slice(&bytes).ok()?;
    let two_stage = spec.two_stage?;
    Some(TaskReference {
        deployment_id: spec.deployment_id,
        stage: two_stage.stage,
        checkout_dir: Some(two_stage.checkout_dir),
        artifact_dir: two_stage.artifact_dir,
    })
}

fn source_path_allowed(path: &Path, task_dir: &Path, data_dir: &Path, deployment_id: &str) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let in_task = path.starts_with(task_dir)
        && path != task_dir
        && relative_components_normal(path, data_dir).is_some();
    let deployments = data_dir.join("apps").join("deployments");
    let in_deployment = path.strip_prefix(&deployments).is_ok_and(|relative| {
        let mut components = relative.components();
        let deployment = components.next().and_then(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        });
        deployment == Some(deployment_id)
            && components
                .next()
                .is_some_and(|component| matches!(component, Component::Normal(_)))
    });
    in_task || in_deployment
}

fn active_same_deployment_exists(
    current_task_dir: &Path,
    data_dir: &Path,
    deployment_id: &str,
) -> bool {
    let tasks_root = data_dir.join("tasks");
    let Ok(entries) = fs::read_dir(&tasks_root) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == current_task_dir
            || !path.is_dir()
            || !path
                .file_name()
                .and_then(|value| value.to_str())
                .is_some_and(valid_storage_name)
        {
            continue;
        }
        let Some(task_id) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        let store = JournalStore::new(tasks_root.clone());
        let Ok(journal) = store.load(task_id) else {
            continue;
        };
        if active(&journal)
            && read_task_reference(&path)
                .is_some_and(|reference| reference.deployment_id == deployment_id)
        {
            return true;
        }
    }
    false
}

fn remove_empty_deployment_parent(
    path: Option<&Path>,
    data_dir: &Path,
    report: &mut CleanupReport,
) {
    let Some(path) = path else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    let deployments = data_dir.join("apps").join("deployments");
    if parent.parent() != Some(deployments.as_path()) {
        return;
    }
    if directory_empty(parent).unwrap_or(false) && remove_managed_tree(parent, data_dir, report) > 0
    {
        report.removed_deployment_dirs += 1;
    }
}

/// 删除受管根目录 `root` 之下的普通文件或整棵目录树，返回是否删除（1 或 0）。目标本身是符号链接等特殊文件时拒绝。
///
/// 这个函数既被 Agent 以自身身份调用，也被以 root 运行的 runner broker 调用，而部署工作目录的祖先
/// 对运行不可信构建的 runner 身份可写：所以从 `root` 起逐级以不跟随符号链接的方式打开，
/// 删除全程相对已打开的目录句柄，祖先在检查之后被换成符号链接也不会被跟随。
fn remove_managed_tree(path: &Path, root: &Path, _report: &mut CleanupReport) -> u64 {
    let Some(relative) = managed_relative(path, root) else {
        warn!(path = %path.display(), "拒绝清理非受控路径");
        return 0;
    };
    match crate::safe_remove::remove_below(root, &relative, &Default::default()) {
        Ok(()) => {
            debug!(path = %path.display(), "已回收存储目录");
            1
        }
        Err(crate::safe_remove::RemoveError::Missing) => 0,
        Err(error) => {
            warn!(path = %path.display(), error = %error, "存储目录回收失败");
            0
        }
    }
}

fn managed_relative(path: &Path, root: &Path) -> Option<PathBuf> {
    if path == root {
        return None;
    }
    let relative = path.strip_prefix(root).ok()?;
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(relative.to_path_buf())
}

fn relative_components_normal(path: &Path, root: &Path) -> Option<()> {
    let relative = path.strip_prefix(root).ok()?;
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(())
}

fn directory_empty(path: &Path) -> io::Result<bool> {
    match fs::read_dir(path) {
        Ok(mut entries) => Ok(entries.next().transpose()?.is_none()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn valid_storage_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn terminal(state: &JournalState) -> bool {
    matches!(
        state,
        JournalState::Succeeded
            | JournalState::Failed
            | JournalState::Canceled
            | JournalState::Interrupted
    )
}

fn active(journal: &TaskJournal) -> bool {
    matches!(
        journal.state,
        JournalState::Accepted | JournalState::Running
    ) || journal.transfer_phase.is_some()
        || journal.pid.is_some()
}

fn task_retention_secs(cleanup: &StorageCleanup) -> i64 {
    i64::try_from(cleanup.task_retention.as_secs()).unwrap_or(i64::MAX)
}

fn deployment_retention_secs(cleanup: &StorageCleanup) -> i64 {
    i64::try_from(cleanup.deployment_retention.as_secs()).unwrap_or(i64::MAX)
}

fn path_age_secs(path: &Path, now: i64) -> Option<i64> {
    let journal_path = path.join(JOURNAL_FILE);
    let metadata = fs::symlink_metadata(if journal_path.is_file() {
        &journal_path
    } else {
        path
    })
    .ok()?;
    let modified = metadata.modified().ok()?;
    let age = now
        .saturating_sub(
            modified
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
        )
        .max(0);
    Some(age)
}

fn unix_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use deploy_go_agent_protocol::{Environment, MakeTarget, ReleaseCheckoutMode};
    use serde_json::json;
    use std::ffi::CString;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn updater_completion_requires_matching_trusted_terminal_proof() {
        let dir = tempfile::tempdir().unwrap();
        let proof = dir.path().join("proof.json");
        let state = crate::agent_upgrade::new_state(
            "upgrade_proof",
            "0.3.23",
            &format!("sha256:{}", "a".repeat(64)),
        );
        let uid = unsafe { libc::geteuid() };
        assert!(!upgrade_transaction_finished(&proof, &state, uid));
        for phase in [
            "prepared",
            "staged",
            "stopped",
            "switched",
            "verified",
            "committed",
            "rolled_back",
        ] {
            fs::write(&proof, serde_json::to_vec(&json!({"job_id":state.job_id,"target_version":state.target_version,"manifest_digest":state.manifest_digest,"state":phase})).unwrap()).unwrap();
            fs::set_permissions(&proof, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                upgrade_transaction_finished(&proof, &state, uid),
                matches!(phase, "committed" | "rolled_back")
            );
        }
        assert!(!upgrade_transaction_finished(&proof, &state, uid + 1));
        fs::set_permissions(&proof, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(!upgrade_transaction_finished(&proof, &state, uid));
    }

    #[test]
    fn upgrade_cleanup_only_reclaims_old_confirmed_inactive_jobs() {
        let root = tempfile::tempdir().unwrap();
        let old = (chrono::Utc::now() - chrono::Duration::days(8)).to_rfc3339();
        for (id, phase) in [
            ("upgrade_old", "failed"),
            ("upgrade_active", "installing"),
            ("upgrade_latest", "succeeded"),
        ] {
            let mut state = crate::agent_upgrade::new_state(
                id,
                "0.3.23",
                &format!("sha256:{}", "a".repeat(64)),
            );
            state.phase = phase.into();
            state.updated_at = old.clone();
            crate::agent_upgrade::save_job_state(root.path(), &state).unwrap();
        }
        fs::create_dir_all(root.path().join("upgrades/upgrade_unknown")).unwrap();
        let report = StorageCleanup::new(
            root.path().to_owned(),
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .run_once();
        assert_eq!(report.removed_upgrade_dirs, 1);
        assert!(!root.path().join("upgrades/upgrade_old").exists());
        for name in ["upgrade_active", "upgrade_latest", "upgrade_unknown"] {
            assert!(root.path().join("upgrades").join(name).exists());
        }
    }

    #[cfg(unix)]
    fn set_mtime_to_epoch(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let raw = CString::new(path.as_os_str().as_bytes()).unwrap();
        let times = [
            libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
        ];
        let result = unsafe { libc::utimensat(libc::AT_FDCWD, raw.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(result, 0);
    }

    fn task_journal(store: &JournalStore, task_id: &str) -> TaskJournal {
        store
            .create(task_id, "idem_0123456789abcdef", "sha256:0123456789abcdef")
            .unwrap()
    }

    fn terminal_journal(store: &JournalStore, task_id: &str, state: JournalState) -> TaskJournal {
        let mut journal = task_journal(store, task_id);
        journal.state = state;
        journal.result_sequence = Some(1);
        store.store(&journal).unwrap();
        journal
    }

    fn write_runner_spec(task_dir: &Path, deployment_id: &str, stage: DeploymentStage) {
        write_runner_spec_paths(
            task_dir,
            deployment_id,
            stage,
            &task_dir.join("checkout"),
            &task_dir.join("staging"),
        );
    }

    fn write_runner_spec_paths(
        task_dir: &Path,
        deployment_id: &str,
        stage: DeploymentStage,
        checkout: &Path,
        artifact: &Path,
    ) {
        fs::create_dir_all(checkout).unwrap();
        fs::create_dir_all(artifact).unwrap();
        fs::write(checkout.join("Makefile"), "build:\n\ttrue\n").unwrap();
        fs::write(artifact.join("deploy-go-artifact.json"), "{}").unwrap();
        let spec = json!({
            "deployment_id": deployment_id,
            "script_path": "/usr/bin/make",
            "argument_tokens": ["deploy-go-prepare"],
            "environment_file_references": [],
            "timeout_seconds": 60,
            "log_budget_bytes": 1024,
            "two_stage": {
                "stage": match stage {
                    DeploymentStage::Prepare => "prepare",
                    DeploymentStage::Release => "release",
                },
                "checkout_dir": checkout.to_string_lossy(),
                "work_root": task_dir.to_string_lossy(),
                "repository_url": null,
                "commit_sha": "0123456789abcdef0123456789abcdef01234567",
                "credential_file": null,
                "environment": "test",
                "release_version": "20260905000000",
                "target_code": null,
                "modules": ["api"],
                "artifact_dir": artifact.to_string_lossy(),
                "staging_size_limit_bytes": 1024,
                "staging_max_files": 16,
                "git_lease_id": null
            }
        });
        fs::write(
            task_dir.join(RUNNER_SPEC_FILE),
            serde_json::to_vec(&spec).unwrap(),
        )
        .unwrap();
    }

    fn write_privileged_release_task(
        task_dir: &Path,
        deployment_id: &str,
        checkout: &Path,
        artifact: &Path,
    ) {
        fs::create_dir_all(checkout).unwrap();
        fs::create_dir_all(artifact).unwrap();
        fs::write(checkout.join("Makefile"), "build:\n\ttrue\n").unwrap();
        fs::write(artifact.join("deploy-go-artifact.json"), "{}").unwrap();
        let task = DeploymentReleaseTask {
            deployment_id: deployment_id.to_owned(),
            target_code: "test".to_owned(),
            work_root: task_dir.to_string_lossy().into_owned(),
            checkout_dir: checkout.to_string_lossy().into_owned(),
            artifact_dir: artifact.to_string_lossy().into_owned(),
            environment: Environment::Test,
            release_version: "20260905000000".to_owned(),
            commit_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            modules: vec!["api".to_owned()],
            make_target: MakeTarget::DeployGoRelease,
            timeout_seconds: 60,
            cancel_file: task_dir.join("cancel").to_string_lossy().into_owned(),
            privileged: true,
            privileged_context: None,
            artifact_download: None,
            repository_url: None,
            git_credential_lease_id: None,
            application_slug: None,
            required_env: Vec::new(),
            checkout_mode: ReleaseCheckoutMode::Artifact,
            source_materialization: None,
            secret_environment: None,
        };
        fs::write(
            task_dir.join(PRIVILEGED_TASK_FILE),
            serde_json::to_vec(&task).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn removes_old_terminal_task_and_keeps_active_task() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let tasks = data.join("tasks");
        let store = JournalStore::new(tasks);
        terminal_journal(&store, "task_old", JournalState::Succeeded);
        set_mtime_to_epoch(&store.task_dir("task_old").join("journal.json"));
        terminal_journal(&store, "task_active", JournalState::Running);

        let cleanup = StorageCleanup::new(data, Duration::from_secs(3600), Duration::from_secs(60));
        let report = cleanup.run_once();
        assert!(!store.task_dir("task_old").exists());
        assert!(store.task_dir("task_active").exists());
        assert_eq!(report.removed_task_dirs, 1);
    }

    #[test]
    fn prepare_success_keeps_staging_until_deployment_retention() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let tasks = data.join("tasks");
        let store = JournalStore::new(tasks.clone());
        let task_id = "task_prepare";
        let task_dir = store.task_dir(task_id);
        terminal_journal(&store, task_id, JournalState::Succeeded);
        write_runner_spec(&task_dir, "deployment_01", DeploymentStage::Prepare);

        let cleanup = StorageCleanup::new(
            data.clone(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        cleanup.run_once();
        assert!(task_dir.join("staging").is_dir());
        assert!(task_dir.join("checkout").exists());
        assert!(task_dir.exists());
    }

    fn deployment_root(data: &Path, name: &str, expired: bool) -> PathBuf {
        let root = data.join("apps").join("deployments").join(name);
        fs::create_dir_all(root.join("checkout").join("src")).unwrap();
        fs::write(
            root.join("checkout").join("src").join("main.rs"),
            "fn main() {}",
        )
        .unwrap();
        if expired {
            set_mtime_to_epoch(&root);
        }
        root
    }

    fn set_age(path: &Path, seconds: u64) {
        fs::File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(seconds))
            .unwrap();
    }

    fn sorted(mut names: Vec<String>) -> Vec<String> {
        names.sort();
        names
    }

    /// 线上超过保留期的部署目录一直没被回收：目录属主是 runner（2750），Agent 自己删除必然失败。
    /// broker 可达时 Agent 只判定哪些过期且不在使用，逐个交给 broker 删除。
    #[tokio::test]
    async fn expired_deployment_roots_are_handed_to_the_broker_one_by_one() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("data");
        let store = JournalStore::new(data.join("tasks"));
        let expired = deployment_root(&data, "deployment_expired", true);
        let fresh = deployment_root(&data, "deployment_fresh", false);
        let active = deployment_root(&data, "deployment_active", true);
        let odd_name = deployment_root(&data, "not.managed", true);
        // 仍在执行的任务引用的部署，即使目录时间已过期也不能动。
        task_journal(&store, "task_active");
        write_runner_spec(
            &store.task_dir("task_active"),
            "deployment_active",
            DeploymentStage::Prepare,
        );
        let socket = directory.path().join("runner.sock");
        let broker = crate::runner_service::test_support::spawn_broker(&socket, data.join("tasks"));
        let client = crate::runner_service::RunnerServiceClient::new(socket);
        let cleanup = StorageCleanup::new(
            data.clone(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );

        // 委托模式下的扫描只记名字，不删除。
        let sweep = cleanup.clone().with_delegated_deployment_roots(true);
        let report = tokio::task::spawn_blocking(move || sweep.run_once())
            .await
            .unwrap();
        assert_eq!(report.removed_deployment_dirs, 0);
        assert_eq!(report.expired_deployment_roots, ["deployment_expired"]);
        assert!(expired.join("checkout").is_dir());

        assert_eq!(
            cleanup
                .reclaim_expired_deployment_roots(&client, report.expired_deployment_roots)
                .await,
            1
        );
        assert!(!expired.exists());
        assert!(fresh.join("checkout").is_dir());
        assert!(active.join("checkout").is_dir());
        assert!(odd_name.is_dir());

        // 扫描之后情况变了（任务开始使用、目录被刷新）：发请求前重新确认，不再交给 broker。
        // broker 不读任务文件，如果请求发出去，时间已过期的 deployment_active 会被它删掉。
        let handed_over = ["deployment_active", "deployment_fresh", "not.managed"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(
            cleanup
                .reclaim_expired_deployment_roots(&client, handed_over)
                .await,
            0
        );
        assert!(active.join("checkout").is_dir());
        assert!(fresh.join("checkout").is_dir());
        assert!(odd_name.is_dir());

        // Agent 的保留期比 broker 短（配置不一致）时，broker 按自己的保留期拒绝，目录保留。
        let between = deployment_root(&data, "deployment_between", false);
        set_age(&between, 2 * 3600);
        assert_eq!(
            cleanup
                .reclaim_expired_deployment_roots(&client, vec!["deployment_between".to_owned()])
                .await,
            0
        );
        assert!(between.join("checkout").is_dir());
        broker.abort();
    }

    #[tokio::test]
    async fn a_legacy_broker_leaves_the_removal_to_the_agent_and_a_busy_one_ends_the_round() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("data");
        fs::create_dir_all(data.join("tasks")).unwrap();
        let cleanup = StorageCleanup::new(
            data.clone(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        let names = || vec!["deployment_one".to_owned(), "deployment_two".to_owned()];

        // 旧 broker 不认识回收请求：退回 Agent 自己删除（与升级前行为一致）。
        let one = deployment_root(&data, "deployment_one", true);
        let two = deployment_root(&data, "deployment_two", true);
        let legacy_requests = Arc::new(AtomicUsize::new(0));
        let legacy_socket = directory.path().join("legacy.sock");
        let legacy = crate::runner_service::test_support::spawn_rejecting_broker(
            &legacy_socket,
            "invalid_request",
            Arc::clone(&legacy_requests),
        );
        let client = crate::runner_service::RunnerServiceClient::new(legacy_socket);
        // 扫描之后又被用过的目录不再是候选：既不发请求，更不能退回本地删除。
        let refreshed = deployment_root(&data, "deployment_refreshed", false);
        let mut handed_over = names();
        handed_over.push("deployment_refreshed".to_owned());
        assert_eq!(
            cleanup
                .reclaim_expired_deployment_roots(&client, handed_over)
                .await,
            2
        );
        assert!(!one.exists() && !two.exists());
        assert!(refreshed.join("checkout").is_dir());
        assert_eq!(legacy_requests.load(Ordering::SeqCst), 2);
        legacy.abort();

        // broker 正在删别的目录：本轮到此为止，不逐个重试，也不自己动手。
        let one = deployment_root(&data, "deployment_one", true);
        let two = deployment_root(&data, "deployment_two", true);
        let busy_requests = Arc::new(AtomicUsize::new(0));
        let busy_socket = directory.path().join("busy.sock");
        let busy = crate::runner_service::test_support::spawn_rejecting_broker(
            &busy_socket,
            "runner_busy",
            Arc::clone(&busy_requests),
        );
        let client = crate::runner_service::RunnerServiceClient::new(busy_socket);
        assert_eq!(
            cleanup
                .reclaim_expired_deployment_roots(&client, names())
                .await,
            0
        );
        assert!(one.is_dir() && two.is_dir());
        assert_eq!(busy_requests.load(Ordering::SeqCst), 1);
        busy.abort();

        // broker 拒绝或连不上：只记录，继续下一个，目录保留。
        let failing_requests = Arc::new(AtomicUsize::new(0));
        let failing_socket = directory.path().join("failing.sock");
        let failing = crate::runner_service::test_support::spawn_rejecting_broker(
            &failing_socket,
            "reclaim_failed",
            Arc::clone(&failing_requests),
        );
        let client = crate::runner_service::RunnerServiceClient::new(failing_socket);
        assert_eq!(
            cleanup
                .reclaim_expired_deployment_roots(&client, names())
                .await,
            0
        );
        assert!(one.is_dir() && two.is_dir());
        assert_eq!(failing_requests.load(Ordering::SeqCst), 2);
        failing.abort();

        // broker 连不上同样只记录：不退回本地删除（那是“旧 broker 明确不支持”时才做的事）。
        let client =
            crate::runner_service::RunnerServiceClient::new(directory.path().join("absent.sock"));
        assert_eq!(
            cleanup
                .reclaim_expired_deployment_roots(&client, names())
                .await,
            0
        );
        assert!(one.is_dir() && two.is_dir());
    }

    /// 任务已受理但任务描述还没写完时，读不出它用的是哪个部署：这一轮一个目录都不交给 broker。
    #[tokio::test]
    async fn an_active_task_without_a_readable_reference_defers_the_whole_round() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("data");
        let store = JournalStore::new(data.join("tasks"));
        let expired = deployment_root(&data, "deployment_expired", true);
        let cleanup = StorageCleanup::new(
            data.clone(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        assert_eq!(
            cleanup.deployment_root_reclaim_state("deployment_expired"),
            ReclaimState::Reclaim
        );
        // 终态任务没有任务描述不影响判定。
        terminal_journal(&store, "task_done", JournalState::Succeeded);
        assert_eq!(
            cleanup.deployment_root_reclaim_state("deployment_expired"),
            ReclaimState::Reclaim
        );
        // 活动任务、还没有任务描述。
        task_journal(&store, "task_starting");
        assert_eq!(
            cleanup.deployment_root_reclaim_state("deployment_expired"),
            ReclaimState::Undetermined
        );
        let requests = Arc::new(AtomicUsize::new(0));
        let socket = directory.path().join("runner.sock");
        // 用“不支持”的 broker：请求一旦发出，Agent 会退回本地删除并成功，目录就没了。
        let broker = crate::runner_service::test_support::spawn_rejecting_broker(
            &socket,
            "invalid_request",
            Arc::clone(&requests),
        );
        let client = crate::runner_service::RunnerServiceClient::new(socket);
        assert_eq!(
            cleanup
                .reclaim_expired_deployment_roots(&client, vec!["deployment_expired".to_owned()])
                .await,
            0
        );
        assert!(expired.join("checkout").is_dir());
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        // 任务描述写好后：引用别的部署则放行，引用它则保留。
        write_runner_spec(
            &store.task_dir("task_starting"),
            "deployment_other",
            DeploymentStage::Prepare,
        );
        assert_eq!(
            cleanup.deployment_root_reclaim_state("deployment_expired"),
            ReclaimState::Reclaim
        );
        write_runner_spec(
            &store.task_dir("task_starting"),
            "deployment_expired",
            DeploymentStage::Prepare,
        );
        assert_eq!(
            cleanup.deployment_root_reclaim_state("deployment_expired"),
            ReclaimState::Keep
        );
        broker.abort();
    }

    #[test]
    fn deployment_retention_falls_back_to_the_default_unless_positive() {
        let default = Duration::from_secs(DEFAULT_DEPLOYMENT_RETENTION_SECONDS);
        assert_eq!(
            deployment_retention_from(Some("3600")),
            Duration::from_secs(3600)
        );
        for invalid in [None, Some(""), Some("0"), Some("-1"), Some("30d")] {
            assert_eq!(deployment_retention_from(invalid), default, "{invalid:?}");
        }
    }

    #[test]
    fn without_a_broker_the_agent_removes_expired_deployment_roots_itself() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let store = JournalStore::new(data.join("tasks"));
        let expired = deployment_root(&data, "deployment_expired", true);
        let other = deployment_root(&data, "deployment_other", true);
        let fresh = deployment_root(&data, "deployment_fresh", false);
        // prepare 成功、可能还在等待手动发布：保留期内不动，委托与否都一样。
        let waiting = deployment_root(&data, "deployment_waiting", false);
        terminal_journal(&store, "task_prepare", JournalState::Succeeded);
        write_runner_spec(
            &store.task_dir("task_prepare"),
            "deployment_waiting",
            DeploymentStage::Prepare,
        );
        let cleanup = StorageCleanup::new(
            data.clone(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );

        let delegated = cleanup
            .clone()
            .with_delegated_deployment_roots(true)
            .run_once();
        assert_eq!(delegated.removed_deployment_dirs, 0);
        assert_eq!(
            sorted(delegated.expired_deployment_roots),
            ["deployment_expired", "deployment_other"]
        );
        assert!(expired.is_dir() && other.is_dir());

        let report = cleanup.run_once();
        assert_eq!(report.removed_deployment_dirs, 2);
        assert!(report.expired_deployment_roots.is_empty());
        assert!(!expired.exists() && !other.exists());
        assert!(fresh.join("checkout").is_dir());
        assert!(waiting.join("checkout").is_dir());
    }

    /// 任务执行期间目录对 runner 组可写：里面被放进符号链接、管道、硬链接、别人的文件或超大文件时，
    /// 读取任务描述既不能采信、也不能卡住或把内存读爆（读取方可能是 root）。
    #[test]
    fn task_reference_ignores_planted_links_pipes_and_oversized_files() {
        use std::os::unix::fs::MetadataExt;

        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let store = JournalStore::new(data.join("tasks"));
        task_journal(&store, "task_real");
        let task_dir = store.task_dir("task_real");
        write_runner_spec(&task_dir, "deployment_real", DeploymentStage::Prepare);
        let reference = |task_dir: &Path| {
            let task_dir = task_dir.to_path_buf();
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = sender.send(read_task_reference(&task_dir).map(|r| r.deployment_id));
            });
            receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("读取任务描述被卡住")
        };
        assert_eq!(reference(&task_dir).as_deref(), Some("deployment_real"));

        // 另一个任务的特权发布描述：由 Agent 自己写在任务目录里时会被采用……
        let forged = directory.path().join("forged.json");
        task_journal(&store, "task_other");
        let other_dir = store.task_dir("task_other");
        write_privileged_release_task(
            &other_dir,
            "deployment_other",
            &other_dir.join("checkout"),
            &other_dir.join("staging"),
        );
        assert_eq!(reference(&other_dir).as_deref(), Some("deployment_other"));
        fs::copy(other_dir.join(PRIVILEGED_TASK_FILE), &forged).unwrap();

        // ……以符号链接的形式出现时不跟随，退回任务自己的 runner 描述。
        let planted = task_dir.join(PRIVILEGED_TASK_FILE);
        std::os::unix::fs::symlink(&forged, &planted).unwrap();
        assert_eq!(reference(&task_dir).as_deref(), Some("deployment_real"));
        fs::remove_file(&planted).unwrap();

        // 硬链接进来的文件（还有别的名字指向它）不认。
        fs::hard_link(&forged, &planted).unwrap();
        assert_eq!(reference(&task_dir).as_deref(), Some("deployment_real"));
        fs::remove_file(&planted).unwrap();

        // 管道：没有写入方时普通的打开会一直阻塞。
        nix::unistd::mkfifo(&planted, nix::sys::stat::Mode::from_bits_truncate(0o660)).unwrap();
        assert_eq!(reference(&task_dir).as_deref(), Some("deployment_real"));
        fs::remove_file(&planted).unwrap();

        // 超过上限的文件不读；刚好在上限内的照常读取。
        let mut oversized = fs::read(&forged).unwrap();
        oversized.resize(MAX_TASK_FILE_BYTES as usize + 1, b' ');
        fs::write(&planted, &oversized).unwrap();
        assert_eq!(reference(&task_dir).as_deref(), Some("deployment_real"));
        oversized.truncate(MAX_TASK_FILE_BYTES as usize);
        fs::write(&planted, &oversized).unwrap();
        assert_eq!(reference(&task_dir).as_deref(), Some("deployment_other"));

        // 属主与任务目录不同的文件（runner 放进去的）不认。测试进程只有一个身份，直接指定期望属主。
        let owner = fs::symlink_metadata(&task_dir).unwrap().uid();
        assert!(read_task_file_owned_by(&task_dir, PRIVILEGED_TASK_FILE, owner).is_some());
        assert!(read_task_file_owned_by(&task_dir, PRIVILEGED_TASK_FILE, owner + 1).is_none());

        // runner 描述本身被换成链接时没有可用的引用。
        fs::remove_file(&planted).unwrap();
        fs::remove_file(task_dir.join(RUNNER_SPEC_FILE)).unwrap();
        std::os::unix::fs::symlink(
            other_dir.join(RUNNER_SPEC_FILE),
            task_dir.join(RUNNER_SPEC_FILE),
        )
        .unwrap();
        assert_eq!(reference(&task_dir), None);
    }

    /// 部署目录的祖先对 runner 身份可写，而删除可能由 root 执行：祖先在检查之后被换成指向外部的
    /// 符号链接时，按完整路径删除会删到外部的同名目录。这里一边反复替换一边删除，外部内容必须始终完好。
    #[test]
    fn removal_never_escapes_through_an_ancestor_swapped_for_a_symlink() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("data");
        let apps = data.join("apps");
        let deployments = apps.join("deployments");
        let outside = directory.path().join("outside");
        let victim = outside.join("deployment_target").join("keep");
        fs::create_dir_all(victim.parent().unwrap()).unwrap();
        fs::write(&victim, "x").unwrap();
        fs::create_dir_all(deployments.join("deployment_target")).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let attacker = std::thread::spawn({
            let stop = Arc::clone(&stop);
            let apps = apps.clone();
            let outside = outside.clone();
            move || {
                let live = apps.join("deployments");
                let parked = apps.join("parked");
                while !stop.load(Ordering::Relaxed) {
                    // 真实目录就位时补上目标，让删除方的检查能通过……
                    let _ = fs::create_dir_all(live.join("deployment_target").join("sub"));
                    let _ = fs::write(live.join("deployment_target").join("sub").join("f"), "x");
                    // ……再把它换成指向外部的符号链接。
                    if fs::rename(&live, &parked).is_ok() {
                        let _ = std::os::unix::fs::symlink(&outside, &live);
                        std::thread::yield_now();
                        let _ = fs::remove_file(&live);
                        let _ = fs::rename(&parked, &live);
                    }
                }
            }
        });
        let target = deployments.join("deployment_target");
        let until = std::time::Instant::now() + Duration::from_millis(1500);
        let (mut rounds, mut removed) = (0u64, 0u64);
        while std::time::Instant::now() < until && victim.is_file() {
            removed += remove_managed_tree(&target, &data, &mut CleanupReport::default());
            rounds += 1;
        }
        stop.store(true, Ordering::Relaxed);
        attacker.join().unwrap();
        assert!(
            victim.is_file(),
            "第 {rounds} 轮删除跟随了被替换的祖先目录，删到了受管目录之外"
        );
        // 替换期间确实有删除落在真实目录上并完成，否则上面的断言是空转。
        assert!(removed > 0, "{rounds} 轮里没有一次真正删除");
    }

    #[test]
    fn uploaded_prepare_removes_checkout_staging_and_archive() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let tasks = data.join("tasks");
        let store = JournalStore::new(tasks.clone());
        let task_id = "task_upload";
        let task_dir = store.task_dir(task_id);
        terminal_journal(&store, task_id, JournalState::Succeeded);
        write_runner_spec(&task_dir, "deployment_01", DeploymentStage::Prepare);
        fs::write(task_dir.join("artifact.tar"), b"archive").unwrap();

        let cleanup = StorageCleanup::new(
            data.clone(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        cleanup.run_once();
        assert!(!task_dir.join("checkout").exists());
        assert!(!task_dir.join("staging").exists());
        assert!(!task_dir.join("artifact.tar").exists());
        assert!(task_dir.exists());
    }

    #[test]
    fn release_reclaims_deployment_workdir_after_seal() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let tasks = data.join("tasks");
        let deployments = data.join("apps").join("deployments").join("deployment_01");
        let store = JournalStore::new(tasks.clone());
        let task_id = "task_release_root";
        let task_dir = store.task_dir(task_id);
        terminal_journal(&store, task_id, JournalState::Succeeded);
        write_runner_spec_paths(
            &task_dir,
            "deployment_01",
            DeploymentStage::Release,
            &deployments.join("checkout"),
            &deployments.join("staging"),
        );

        let cleanup = StorageCleanup::new(
            data.clone(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        cleanup.run_once();
        assert!(!deployments.exists());
        assert!(task_dir.exists());
    }

    #[test]
    fn terminal_release_waits_while_same_deployment_is_active() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let tasks = data.join("tasks");
        let deployments = data.join("apps").join("deployments").join("deployment_01");
        let store = JournalStore::new(tasks.clone());
        let terminal_task = store.task_dir("task_terminal");
        terminal_journal(&store, "task_terminal", JournalState::Succeeded);
        write_runner_spec_paths(
            &terminal_task,
            "deployment_01",
            DeploymentStage::Release,
            &deployments.join("checkout"),
            &deployments.join("staging"),
        );
        let active_task = store.task_dir("task_active");
        let mut journal = task_journal(&store, "task_active");
        journal.state = JournalState::Running;
        store.store(&journal).unwrap();
        write_runner_spec_paths(
            &active_task,
            "deployment_01",
            DeploymentStage::Release,
            &deployments.join("checkout"),
            &deployments.join("staging"),
        );

        let cleanup =
            StorageCleanup::new(data, Duration::from_secs(3600), Duration::from_secs(3600));
        cleanup.run_once();
        assert!(deployments.join("checkout").join("Makefile").is_file());
        assert!(
            deployments
                .join("staging")
                .join("deploy-go-artifact.json")
                .is_file()
        );
        assert!(store.task_dir("task_terminal").exists());
        assert!(store.task_dir("task_active").exists());
    }

    #[test]
    fn task_cannot_reclaim_another_deployment_workdir() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let tasks = data.join("tasks");
        let other = data.join("apps").join("deployments").join("deployment_02");
        let store = JournalStore::new(tasks.clone());
        let task_id = "task_cross_deployment";
        let task_dir = store.task_dir(task_id);
        terminal_journal(&store, task_id, JournalState::Succeeded);
        write_runner_spec_paths(
            &task_dir,
            "deployment_01",
            DeploymentStage::Release,
            &other.join("checkout"),
            &other.join("staging"),
        );

        let cleanup =
            StorageCleanup::new(data, Duration::from_secs(3600), Duration::from_secs(3600));
        cleanup.run_once();
        assert!(other.join("checkout").join("Makefile").is_file());
        assert!(
            other
                .join("staging")
                .join("deploy-go-artifact.json")
                .is_file()
        );
        assert!(task_dir.exists());
    }

    #[test]
    fn privileged_release_reclaims_task_checkout_and_staging() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let tasks = data.join("tasks");
        let store = JournalStore::new(tasks.clone());
        let task_id = "task_privileged";
        let task_dir = store.task_dir(task_id);
        terminal_journal(&store, task_id, JournalState::Succeeded);
        write_privileged_release_task(
            &task_dir,
            "deployment_01",
            &task_dir.join("checkout"),
            &task_dir.join("staging"),
        );

        let cleanup = StorageCleanup::new(
            data.clone(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        );
        cleanup.run_once();
        assert!(!task_dir.join("checkout").exists());
        assert!(!task_dir.join("staging").exists());
        assert!(task_dir.exists());
    }

    #[test]
    fn unreported_terminal_sources_are_not_reclaimed() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let tasks = data.join("tasks");
        let store = JournalStore::new(tasks.clone());
        let task_id = "task_unreported";
        let task_dir = store.task_dir(task_id);
        let mut journal = task_journal(&store, task_id);
        journal.state = JournalState::Succeeded;
        store.store(&journal).unwrap();
        write_runner_spec(&task_dir, "deployment_01", DeploymentStage::Release);

        let cleanup =
            StorageCleanup::new(data, Duration::from_secs(3600), Duration::from_secs(3600));
        cleanup.run_once();
        assert!(task_dir.join("checkout").is_dir());
        assert!(task_dir.join("staging").is_dir());
        assert!(task_dir.exists());
    }

    #[test]
    fn fresh_empty_deployment_is_not_deleted_before_journal_write() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let deployments = data.join("apps").join("deployments").join("deployment_01");
        fs::create_dir_all(&deployments).unwrap();

        let cleanup =
            StorageCleanup::new(data, Duration::from_secs(3600), Duration::from_secs(3600));
        cleanup.run_once();
        assert!(deployments.is_dir());
    }

    #[test]
    fn old_empty_deployment_is_reclaimed_after_retention() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let deployments = data.join("apps").join("deployments").join("deployment_01");
        fs::create_dir_all(&deployments).unwrap();
        set_mtime_to_epoch(&deployments);

        let cleanup = StorageCleanup::new(data, Duration::from_secs(3600), Duration::from_secs(60));
        cleanup.run_once();
        assert!(!deployments.exists());
    }

    #[test]
    fn release_terminal_reclaims_checkout_and_staging() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().to_path_buf();
        let tasks = data.join("tasks");
        let store = JournalStore::new(tasks.clone());
        let task_id = "task_release";
        let task_dir = store.task_dir(task_id);
        terminal_journal(&store, task_id, JournalState::Succeeded);
        write_runner_spec(&task_dir, "deployment_01", DeploymentStage::Release);

        let cleanup = StorageCleanup::new(
            data.clone(),
            Duration::from_secs(0),
            Duration::from_secs(3600),
        );
        cleanup.run_once();
        assert!(!task_dir.join("checkout").exists());
        assert!(!task_dir.join("staging").exists());
    }
}
