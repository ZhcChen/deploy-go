use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use deploy_go_agent_protocol::{
    DeploymentExecuteTask, DeploymentPrepareTask, DeploymentReleaseTask, DeploymentStage,
    GitRefsQueryTask,
};
use serde_json::Value;
use thiserror::Error;
use tokio::process::Command;

use crate::staging::StagingLimits;
use crate::{
    git,
    journal::{
        Completion, JournalError, JournalState, JournalStore, RecoveryState, TaskJournal,
        TransferPhase, apply_completion, process_start_time,
    },
    runner::{ProcessIdentity, RunnerSpec, TwoStageRunnerSpec},
    runner_service::RunnerServiceClient,
};

pub const WRAPPER_VERSION: &str = "1";
pub const DEFAULT_LOG_BUDGET_BYTES: u64 = 50 * 1024 * 1024;
pub const DEFAULT_STAGING_SIZE_LIMIT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub const DEFAULT_STAGING_MAX_FILES: usize = 4096;
/// runner 在 two_stage 准备阶段先检出仓库、后写 process.json，
/// 大仓库检出耗时可能远超默认窗口；身份等待预算跟随任务超时并受此上限约束。
const IDENTITY_WAIT_MAX_SECONDS: u64 = 120;

#[derive(Debug, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct ExternalOutputFrame {
    sequence: u64,
    stream: deploy_go_agent_protocol::OutputStream,
    data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Executor {
    journal: JournalStore,
    data_dir: Option<PathBuf>,
    runner_binary: PathBuf,
    runner_service: Option<RunnerServiceClient>,
    cancel_grace: Duration,
    log_budget_bytes: u64,
    staging_size_limit_bytes: u64,
    staging_max_files: usize,
    admission_lock: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug, Error)]
pub enum ExecuteError {
    #[error("任务字段无效")]
    InvalidTask,
    #[error("脚本路径逃逸工作根目录")]
    PathOutsideWorkRoot,
    #[error("脚本或环境文件不可访问")]
    InaccessiblePath,
    #[error("包装器版本不受支持")]
    UnsupportedWrapper,
    #[error("任务 payload 与已有 journal 冲突")]
    PayloadConflict,
    #[error("任务已存在")]
    Duplicate,
    #[error("工作区路径不安全")]
    WorkspaceUnsafe,
    #[error("工作区快照失败")]
    WorkspaceSnapshot,
    #[error("任务进程身份无法验证")]
    ProcessIdentityMismatch,
    #[error("任务 journal 操作失败")]
    Journal(#[from] JournalError),
    #[error("任务进程操作失败")]
    Io(#[from] io::Error),
    #[error("任务状态无效")]
    InvalidState,
    #[error("Git 检出失败（{code}）")]
    GitCheckout { code: &'static str },
    #[error("Git sparse checkout 不可用")]
    GitSparseCheckoutUnavailable,
    #[error("Git sparse checkout 策略无效")]
    GitSparseCheckoutInvalid,
}

impl Executor {
    pub fn enable_reliable_logs(&self, enabled: bool) {
        self.journal.enable_reliable_logs(enabled);
    }
    pub fn reliable_logs_enabled(&self) -> bool {
        self.journal.reliable_logs_enabled()
    }
    pub fn new(journal_root: PathBuf) -> Result<Self, ExecuteError> {
        Ok(Self {
            journal: JournalStore::new(journal_root),
            data_dir: None,
            runner_binary: std::env::current_exe()?,
            runner_service: None,
            cancel_grace: Duration::from_secs(30),
            log_budget_bytes: DEFAULT_LOG_BUDGET_BYTES,
            staging_size_limit_bytes: DEFAULT_STAGING_SIZE_LIMIT_BYTES,
            staging_max_files: DEFAULT_STAGING_MAX_FILES,
            admission_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    pub fn with_runner_binary(mut self, path: PathBuf) -> Self {
        self.runner_binary = path;
        self.runner_service = None;
        self
    }

    pub fn with_data_dir(mut self, path: PathBuf) -> Self {
        self.data_dir = Some(path);
        self
    }

    pub fn with_runner_service(mut self, socket_path: PathBuf) -> Self {
        self.runner_service = Some(RunnerServiceClient::new(socket_path));
        self
    }

    pub fn with_cancel_grace(mut self, grace: Duration) -> Self {
        self.cancel_grace = grace;
        self
    }

    pub fn with_log_budget(mut self, bytes: u64) -> Self {
        self.log_budget_bytes = bytes;
        self
    }

    pub fn with_staging_limits(mut self, size_limit_bytes: u64, max_files: usize) -> Self {
        self.staging_size_limit_bytes = size_limit_bytes;
        self.staging_max_files = max_files;
        self
    }

    pub fn staging_limits(&self) -> StagingLimits {
        StagingLimits {
            size_limit_bytes: self.staging_size_limit_bytes,
            max_files: self.staging_max_files,
        }
    }

    pub fn validate_dispatch_identity(
        &self,
        task_id: &str,
        idempotency_key: &str,
        payload_digest: &str,
    ) -> Result<(), ExecuteError> {
        crate::journal::validate_identity(task_id, idempotency_key, payload_digest)?;
        Ok(())
    }

    pub async fn execute(
        &self,
        task_id: &str,
        idempotency_key: &str,
        payload_digest: &str,
        task: &DeploymentExecuteTask,
    ) -> Result<TaskJournal, ExecuteError> {
        let mut spec = validate_task(task)?;
        spec.log_budget_bytes = self.log_budget_bytes;
        self.execute_spec(task_id, idempotency_key, payload_digest, spec)
            .await
    }

    pub async fn execute_prepare(
        &self,
        task_id: &str,
        idempotency_key: &str,
        payload_digest: &str,
        task: &DeploymentPrepareTask,
        credential_file: Option<PathBuf>,
    ) -> Result<TaskJournal, ExecuteError> {
        validate_two_stage_paths(&task.work_root, &task.checkout_dir, Some(&task.output_dir))?;
        let workspace = task.source_policy == deploy_go_agent_protocol::SourcePolicy::Workspace;
        if workspace {
            let workspace_path = task
                .workspace_path
                .as_deref()
                .ok_or(ExecuteError::WorkspaceUnsafe)?;
            snapshot_workspace(
                Path::new(workspace_path),
                Path::new(&task.checkout_dir),
                &self.staging_limits(),
            )?;
        } else {
            validate_git_source(&task.repository_url, &task.commit_sha)?;
            reject_symlink_components_within(
                Path::new(&task.work_root),
                Path::new(&task.checkout_dir),
            )?;
            git::reset_checkout_for_runner(Path::new(&task.checkout_dir)).map_err(|error| {
                tracing::warn!(
                    error = %error,
                    diagnostics = %git::checkout_diagnostics(Path::new(&task.checkout_dir)),
                    "prepare 阶段清理 runner checkout 残留失败"
                );
                ExecuteError::GitCheckout {
                    code: error.error_code(),
                }
            })?;
        }
        validate_release_metadata(&task.release_version, &task.modules, task.timeout_seconds)?;
        let spec = RunnerSpec {
            deployment_id: task.deployment_id.clone(),
            script_path: PathBuf::from("make"),
            argument_tokens: vec![
                "--no-print-directory".to_owned(),
                "-C".to_owned(),
                task.checkout_dir.clone(),
                "deploy-go-prepare".to_owned(),
            ],
            environment_file_references: Vec::new(),
            environment_directory: None,
            timeout_seconds: task.timeout_seconds,
            log_budget_bytes: self.log_budget_bytes,
            two_stage: Some(TwoStageRunnerSpec {
                stage: DeploymentStage::Prepare,
                checkout_dir: PathBuf::from(&task.checkout_dir),
                work_root: PathBuf::from(&task.work_root),
                repository_url: if workspace {
                    None
                } else {
                    Some(task.repository_url.clone())
                },
                source_materialization: if workspace {
                    None
                } else {
                    task.source_materialization.clone()
                },
                commit_sha: task.commit_sha.clone(),
                credential_file: if workspace { None } else { credential_file },
                environment: task.environment.clone(),
                release_version: task.release_version.clone(),
                target_code: None,
                modules: task.modules.clone(),
                artifact_dir: Some(PathBuf::from(&task.output_dir)),
                staging_size_limit_bytes: self.staging_size_limit_bytes,
                staging_max_files: self.staging_max_files,
                git_lease_id: if workspace {
                    None
                } else {
                    task.git_credential_lease_id.clone()
                },
            }),
        };
        self.execute_spec(task_id, idempotency_key, payload_digest, spec)
            .await
    }

    pub async fn execute_release(
        &self,
        task_id: &str,
        idempotency_key: &str,
        payload_digest: &str,
        task: &DeploymentReleaseTask,
        environment_directory: Option<PathBuf>,
    ) -> Result<TaskJournal, ExecuteError> {
        validate_two_stage_paths(
            &task.work_root,
            &task.checkout_dir,
            Some(&task.artifact_dir),
        )?;
        validate_release_metadata(&task.release_version, &task.modules, task.timeout_seconds)?;
        if task.target_code.is_empty()
            || task.target_code.len() > 256
            || !task
                .target_code
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        {
            return Err(ExecuteError::InvalidTask);
        }
        let spec = RunnerSpec {
            deployment_id: task.deployment_id.clone(),
            script_path: PathBuf::from("make"),
            argument_tokens: vec![
                "--no-print-directory".to_owned(),
                "-C".to_owned(),
                task.checkout_dir.clone(),
                "deploy-go-release".to_owned(),
            ],
            environment_file_references: Vec::new(),
            environment_directory,
            timeout_seconds: task.timeout_seconds,
            log_budget_bytes: self.log_budget_bytes,
            two_stage: Some(TwoStageRunnerSpec {
                stage: DeploymentStage::Release,
                checkout_dir: PathBuf::from(&task.checkout_dir),
                work_root: PathBuf::from(&task.work_root),
                repository_url: None,
                source_materialization: None,
                commit_sha: task.commit_sha.clone(),
                credential_file: None,
                environment: task.environment.clone(),
                release_version: task.release_version.clone(),
                target_code: Some(task.target_code.clone()),
                modules: task.modules.clone(),
                artifact_dir: Some(PathBuf::from(&task.artifact_dir)),
                staging_size_limit_bytes: self.staging_size_limit_bytes,
                staging_max_files: self.staging_max_files,
                git_lease_id: None,
            }),
        };
        self.execute_spec(task_id, idempotency_key, payload_digest, spec)
            .await
    }

    pub async fn execute_cross_node_release(
        &self,
        task_id: &str,
        idempotency_key: &str,
        payload_digest: &str,
        task: &DeploymentReleaseTask,
        credential_file: Option<PathBuf>,
        environment_directory: Option<PathBuf>,
    ) -> Result<TaskJournal, ExecuteError> {
        let spec = self.cross_node_release_spec(task, credential_file, environment_directory)?;
        self.execute_spec(task_id, idempotency_key, payload_digest, spec)
            .await
    }

    pub async fn start_admitted_cross_node_release(
        &self,
        task_id: &str,
        payload_digest: &str,
        task: &DeploymentReleaseTask,
        credential_file: Option<PathBuf>,
        environment_directory: Option<PathBuf>,
    ) -> Result<TaskJournal, ExecuteError> {
        let spec = self.cross_node_release_spec(task, credential_file, environment_directory)?;
        self.execute_spec_admitted(task_id, payload_digest, spec)
            .await
    }

    pub fn validate_cross_node_release_payload(
        &self,
        task: &DeploymentReleaseTask,
    ) -> Result<(), ExecuteError> {
        match task.checkout_mode {
            deploy_go_agent_protocol::ReleaseCheckoutMode::Git => {
                let repository_url = task
                    .repository_url
                    .as_deref()
                    .ok_or(ExecuteError::InvalidTask)?;
                validate_git_source(repository_url, &task.commit_sha)?;
            }
            deploy_go_agent_protocol::ReleaseCheckoutMode::Artifact => {
                if !task.privileged
                    || task.repository_url.is_some()
                    || task.git_credential_lease_id.is_some()
                    || task.commit_sha.len() != 40
                    || !task.commit_sha.bytes().all(|byte| byte.is_ascii_hexdigit())
                    || task.artifact_download.is_none()
                    || task.modules.len() != 1
                {
                    return Err(ExecuteError::InvalidTask);
                }
            }
            deploy_go_agent_protocol::ReleaseCheckoutMode::WorkspaceArtifact => {
                if !task.privileged
                    || task.repository_url.is_some()
                    || task.git_credential_lease_id.is_some()
                    || task.commit_sha.len() != 40
                    || !task.commit_sha.bytes().all(|byte| byte.is_ascii_hexdigit())
                    || task.modules.is_empty()
                    || task.modules.len() > 32
                {
                    return Err(ExecuteError::InvalidTask);
                }
            }
        }
        validate_two_stage_paths(
            &task.work_root,
            &task.checkout_dir,
            Some(&task.artifact_dir),
        )?;
        reject_symlink_ancestors(Path::new(&task.work_root))?;
        reject_symlink_ancestors(Path::new(&task.checkout_dir))?;
        reject_symlink_ancestors(Path::new(&task.artifact_dir))?;
        validate_release_metadata(&task.release_version, &task.modules, task.timeout_seconds)?;
        validate_target_code(&task.target_code)
    }

    fn cross_node_release_spec(
        &self,
        task: &DeploymentReleaseTask,
        credential_file: Option<PathBuf>,
        environment_directory: Option<PathBuf>,
    ) -> Result<RunnerSpec, ExecuteError> {
        if task.checkout_mode == deploy_go_agent_protocol::ReleaseCheckoutMode::WorkspaceArtifact {
            validate_two_stage_paths(
                &task.work_root,
                &task.checkout_dir,
                Some(&task.artifact_dir),
            )?;
            validate_release_metadata(&task.release_version, &task.modules, task.timeout_seconds)?;
            validate_target_code(&task.target_code)?;
            return Ok(RunnerSpec {
                deployment_id: task.deployment_id.clone(),
                script_path: PathBuf::from("make"),
                argument_tokens: vec![
                    "--no-print-directory".to_owned(),
                    "-C".to_owned(),
                    task.checkout_dir.clone(),
                    "deploy-go-release".to_owned(),
                ],
                environment_file_references: Vec::new(),
                environment_directory,
                timeout_seconds: task.timeout_seconds,
                log_budget_bytes: self.log_budget_bytes,
                two_stage: Some(TwoStageRunnerSpec {
                    stage: DeploymentStage::Release,
                    checkout_dir: PathBuf::from(&task.checkout_dir),
                    work_root: PathBuf::from(&task.work_root),
                    repository_url: None,
                    source_materialization: None,
                    commit_sha: task.commit_sha.clone(),
                    credential_file: None,
                    environment: task.environment.clone(),
                    release_version: task.release_version.clone(),
                    target_code: Some(task.target_code.clone()),
                    modules: task.modules.clone(),
                    artifact_dir: Some(PathBuf::from(&task.artifact_dir)),
                    staging_size_limit_bytes: self.staging_size_limit_bytes,
                    staging_max_files: self.staging_max_files,
                    git_lease_id: None,
                }),
            });
        }
        let repository_url = task
            .repository_url
            .as_deref()
            .ok_or(ExecuteError::InvalidTask)?;
        validate_git_source(repository_url, &task.commit_sha)?;
        validate_two_stage_paths(
            &task.work_root,
            &task.checkout_dir,
            Some(&task.artifact_dir),
        )?;
        validate_release_metadata(&task.release_version, &task.modules, task.timeout_seconds)?;
        validate_target_code(&task.target_code)?;
        let spec = RunnerSpec {
            deployment_id: task.deployment_id.clone(),
            script_path: PathBuf::from("make"),
            argument_tokens: vec![
                "--no-print-directory".to_owned(),
                "-C".to_owned(),
                task.checkout_dir.clone(),
                "deploy-go-release".to_owned(),
            ],
            environment_file_references: Vec::new(),
            environment_directory,
            timeout_seconds: task.timeout_seconds,
            log_budget_bytes: self.log_budget_bytes,
            two_stage: Some(TwoStageRunnerSpec {
                stage: DeploymentStage::Release,
                checkout_dir: PathBuf::from(&task.checkout_dir),
                work_root: PathBuf::from(&task.work_root),
                repository_url: Some(repository_url.to_owned()),
                source_materialization: task.source_materialization.clone(),
                commit_sha: task.commit_sha.clone(),
                credential_file,
                environment: task.environment.clone(),
                release_version: task.release_version.clone(),
                target_code: Some(task.target_code.clone()),
                modules: task.modules.clone(),
                artifact_dir: Some(PathBuf::from(&task.artifact_dir)),
                staging_size_limit_bytes: self.staging_size_limit_bytes,
                staging_max_files: self.staging_max_files,
                git_lease_id: task.git_credential_lease_id.clone(),
            }),
        };
        Ok(spec)
    }

    pub async fn run_refs_query(
        &self,
        task_id: &str,
        task: &GitRefsQueryTask,
        credential_file: Option<PathBuf>,
    ) -> Result<TaskJournal, ExecuteError> {
        let heads = git::list_remote_heads(
            &task.repository_url,
            credential_file.as_deref(),
            task.timeout_seconds,
        )
        .await;
        match heads {
            Ok(heads) => {
                let refs = heads
                    .iter()
                    .map(|head| {
                        serde_json::json!({"name": head.name, "ref": format!("refs/heads/{}", head.name), "sha": head.sha})
                    })
                    .collect::<Vec<_>>();
                self.complete_task(
                    task_id,
                    JournalState::Succeeded,
                    None,
                    Some(serde_json::json!({"refs": refs})),
                )
            }
            Err(error) => self.complete_task(
                task_id,
                JournalState::Failed,
                Some(git_error_code(&error)),
                None,
            ),
        }
    }

    async fn execute_spec(
        &self,
        task_id: &str,
        idempotency_key: &str,
        payload_digest: &str,
        spec: RunnerSpec,
    ) -> Result<TaskJournal, ExecuteError> {
        let _admission = self.admission_lock.lock().await;
        match self.journal.load(task_id) {
            Ok(existing) if existing.payload_digest != payload_digest => {
                return Err(ExecuteError::PayloadConflict);
            }
            Ok(_) => {
                return Err(ExecuteError::Duplicate);
            }
            Err(JournalError::Missing) => {}
            Err(error) => {
                return Err(error.into());
            }
        }
        if let Some(existing) = self.journal.find_by_idempotency_key(idempotency_key)? {
            return if existing.payload_digest == payload_digest {
                Err(ExecuteError::Duplicate)
            } else {
                Err(ExecuteError::PayloadConflict)
            };
        }
        let mut journal = self
            .journal
            .create(task_id, idempotency_key, payload_digest)?;
        journal.git_lease_id = spec
            .two_stage
            .as_ref()
            .and_then(|two_stage| two_stage.git_lease_id.clone());
        self.journal.store(&journal)?;
        match self.spawn_spec(journal, spec).await {
            Ok(journal) => Ok(journal),
            Err(error) => {
                let _ = self.complete_task(
                    task_id,
                    JournalState::Failed,
                    Some(execute_error_code(&error).to_owned()),
                    None,
                );
                Err(error)
            }
        }
    }

    async fn execute_spec_admitted(
        &self,
        task_id: &str,
        payload_digest: &str,
        spec: RunnerSpec,
    ) -> Result<TaskJournal, ExecuteError> {
        let _admission = self.admission_lock.lock().await;
        let mut journal = self.journal.load(task_id)?;
        if journal.payload_digest != payload_digest {
            return Err(ExecuteError::PayloadConflict);
        }
        if matches!(
            journal.state,
            JournalState::Succeeded
                | JournalState::Failed
                | JournalState::Canceled
                | JournalState::Interrupted
        ) || journal.pid.is_some()
            || journal.result_sequence.is_some()
        {
            return Err(ExecuteError::Duplicate);
        }
        if self.journal.task_dir(task_id).join("cancel").is_file() {
            return Err(ExecuteError::InvalidState);
        }
        journal.transfer_phase = None;
        journal.git_lease_id = spec
            .two_stage
            .as_ref()
            .and_then(|two_stage| two_stage.git_lease_id.clone());
        self.journal.store(&journal)?;
        match self.spawn_spec(journal, spec).await {
            Ok(journal) => Ok(journal),
            Err(error) => {
                let _ = self.complete_task(
                    task_id,
                    JournalState::Failed,
                    Some(execute_error_code(&error).to_owned()),
                    None,
                );
                Err(error)
            }
        }
    }

    async fn spawn_spec(
        &self,
        mut journal: TaskJournal,
        mut spec: RunnerSpec,
    ) -> Result<TaskJournal, ExecuteError> {
        let task_dir = self.journal.task_dir(&journal.task_id);
        if let Err(error) = materialize_runner_references(&task_dir, &mut spec) {
            cleanup_secret(&task_dir);
            return Err(error);
        }
        let spec_path = task_dir.join("runner-spec.json");
        write_private_json(&spec_path, &spec)?;
        let identity_wait = identity_wait_budget(spec.timeout_seconds);

        if let Some(service) = &self.runner_service {
            service.launch(&journal.task_id).await?;
        } else {
            let mut runner = Command::new(&self.runner_binary);
            runner
                .arg("runner")
                .arg(&spec_path)
                .arg(&task_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(false);
            runner.spawn()?;
        }

        let identity = wait_for_identity(&task_dir, identity_wait).await?;
        journal.state = JournalState::Running;
        journal.pid = Some(identity.pid);
        journal.process_start_time = identity.start_time;
        self.journal.store(&journal)?;
        Ok(journal)
    }

    pub async fn finish(&self, task_id: &str) -> Result<TaskJournal, ExecuteError> {
        let mut journal = self.journal.load(task_id)?;
        let task_dir = self.journal.task_dir(task_id);
        wait_for_completion(&task_dir, Duration::from_secs(5)).await?;
        let completion: Completion = read_json(&task_dir.join("completion.json"))?;
        apply_completion(&mut journal, completion);
        self.journal.store(&journal)?;
        cleanup_secret(&task_dir);
        Ok(journal)
    }

    pub async fn cancel(&self, task_id: &str) -> Result<TaskJournal, ExecuteError> {
        let (pid, expected_start) = {
            let _admission = self.admission_lock.lock().await;
            let journal = self.journal.load(task_id)?;
            self.write_cancel_marker(task_id)?;
            match (journal.pid, journal.process_start_time) {
                (Some(pid), Some(start)) => (pid, start),
                _ if journal.transfer_phase.is_some() => {
                    return self.complete_task(task_id, JournalState::Canceled, None, None);
                }
                _ => return Err(ExecuteError::ProcessIdentityMismatch),
            }
        };
        if let Some(service) = &self.runner_service {
            service.cancel(task_id, self.cancel_grace).await?;
        } else {
            if process_start_time(pid).ok() != Some(expected_start) {
                return Err(ExecuteError::ProcessIdentityMismatch);
            }
            signal_group(pid, nix::sys::signal::Signal::SIGTERM)?;
            let deadline = tokio::time::Instant::now() + self.cancel_grace;
            while process_start_time(pid).ok() == Some(expected_start)
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if process_start_time(pid).ok() == Some(expected_start) {
                signal_group(pid, nix::sys::signal::Signal::SIGKILL)?;
            }
        }
        wait_for_completion(&self.journal.task_dir(task_id), Duration::from_secs(5)).await?;
        self.finish(task_id).await
    }

    pub fn load(&self, task_id: &str) -> Result<TaskJournal, ExecuteError> {
        Ok(self.journal.load(task_id)?)
    }

    pub fn load_persisting_checkpoint(&self, task_id: &str) -> Result<TaskJournal, ExecuteError> {
        Ok(self.journal.load_persisting_checkpoint(task_id)?)
    }

    pub fn recover(&self, task_id: &str) -> Result<RecoveryState, ExecuteError> {
        let state = self.journal.recover(task_id)?;
        if matches!(
            state,
            RecoveryState::Terminal(_) | RecoveryState::Interrupted(_)
        ) {
            cleanup_secret(&self.journal.task_dir(task_id));
        }
        Ok(state)
    }

    pub fn poll_completion(&self, task_id: &str) -> Result<Option<TaskJournal>, ExecuteError> {
        let task_dir = self.journal.task_dir(task_id);
        let completion_path = task_dir.join("completion.json");
        if !completion_path.exists() {
            return Ok(None);
        }
        let mut journal = self.journal.load(task_id)?;
        let completion: Completion = read_json(&completion_path)?;
        apply_completion(&mut journal, completion);
        self.journal.store(&journal)?;
        cleanup_secret(&task_dir);
        Ok(Some(journal))
    }

    pub fn active_task_ids(&self) -> Result<Vec<String>, ExecuteError> {
        Ok(self.journal.active_task_ids()?)
    }

    pub fn delivery_task_ids(&self) -> Result<Vec<String>, ExecuteError> {
        Ok(self.journal.delivery_task_ids()?)
    }

    pub fn task_dir(&self, task_id: &str) -> PathBuf {
        self.journal.task_dir(task_id)
    }

    pub fn is_cancel_requested(&self, task_id: &str) -> bool {
        self.journal.task_dir(task_id).join("cancel").is_file()
    }

    pub async fn request_cancel(&self, task_id: &str) -> Result<(), ExecuteError> {
        let _admission = self.admission_lock.lock().await;
        self.journal.load(task_id)?;
        self.write_cancel_marker(task_id)
    }

    fn write_cancel_marker(&self, task_id: &str) -> Result<(), ExecuteError> {
        fs::write(self.journal.task_dir(task_id).join("cancel"), b"")?;
        Ok(())
    }

    pub fn cleanup_secret(&self, task_id: &str) {
        cleanup_secret(&self.journal.task_dir(task_id));
    }

    pub fn cleanup_terminal_sources(&self, task_id: &str) {
        let Ok(journal) = self.journal.load(task_id) else {
            return;
        };
        let Some(data_dir) = self.data_dir.as_deref() else {
            return;
        };
        crate::storage_cleanup::cleanup_executor_terminal_sources(
            &self.journal.task_dir(task_id),
            &journal,
            data_dir,
        );
    }

    pub fn store_journal(&self, journal: &TaskJournal) -> Result<(), ExecuteError> {
        Ok(self.journal.store(journal)?)
    }

    pub fn persist_external_output(
        &self,
        task_id: &str,
        sequence: u64,
        stream: deploy_go_agent_protocol::OutputStream,
        bytes: &[u8],
    ) -> Result<(), ExecuteError> {
        self.journal.load(task_id)?;
        if sequence == 0 {
            return Err(ExecuteError::InvalidTask);
        }
        let task_dir = self.journal.task_dir(task_id);
        let frames = task_dir.join("executor-output-frames");
        crate::log_delivery::reject_symlink(&frames).map_err(external_frame_error)?;
        fs::create_dir_all(&frames).map_err(external_frame_layout_error)?;
        let path = frames.join(format!("{sequence:020}.json"));
        let frame = ExternalOutputFrame {
            sequence,
            stream,
            data: bytes.to_vec(),
        };
        let mut remaining = self.log_budget_bytes;
        for current in 1..sequence {
            let path = frames.join(format!("{current:020}.json"));
            crate::log_delivery::reject_symlink(&path).map_err(external_frame_error)?;
            if fs::metadata(&path).map_err(external_frame_error)?.len() > 1024 * 1024 {
                return Err(ExecuteError::InvalidState);
            }
            let existing = read_external_output_frame(&path)?;
            remaining = remaining
                .checked_sub(existing.data.len() as u64)
                .ok_or(ExecuteError::InvalidState)?;
        }
        if bytes.len() > 128 * 1024 || bytes.len() as u64 > remaining {
            crate::log_delivery::atomic_json(
                &task_dir.join("log-budget-exceeded.json"),
                &serde_json::json!({"error_code":"log_budget_exceeded"}),
            )?;
            return Err(ExecuteError::InvalidTask);
        }
        crate::log_delivery::reject_symlink(&path).map_err(external_frame_error)?;
        crate::log_delivery::ensure_node_capacity(
            &task_dir,
            self.log_budget_bytes.saturating_add(bytes.len() as u64 * 4),
        )?;
        if path.exists() {
            let existing: ExternalOutputFrame = read_json(&path)?;
            if existing != frame {
                return Err(ExecuteError::PayloadConflict);
            }
        } else {
            atomic_json(path, &frame)?;
        }
        let rebuild = task_dir.join("log-rebuild-v1");
        crate::log_delivery::reject_symlink(&rebuild).map_err(external_frame_error)?;
        if rebuild.exists() {
            fs::remove_dir_all(&rebuild)?;
        }
        fs::create_dir(&rebuild)?;
        if crate::log_delivery::enabled(&task_dir) {
            fs::copy(
                task_dir.join(crate::log_delivery::STATE_FILE),
                rebuild.join(crate::log_delivery::STATE_FILE),
            )?;
        }
        let mut stdout = crate::log_delivery::LogWriter::create(&rebuild.join("stdout.log"))?;
        let mut stderr = crate::log_delivery::LogWriter::create(&rebuild.join("stderr.log"))?;
        let mut remaining = self.log_budget_bytes;
        for current in 1..=sequence {
            let frame = read_external_output_frame(&frames.join(format!("{current:020}.json")))?;
            if frame.data.len() as u64 > remaining {
                crate::log_delivery::atomic_json(
                    &task_dir.join("log-budget-exceeded.json"),
                    &serde_json::json!({"error_code":"log_budget_exceeded"}),
                )?;
                return Err(ExecuteError::InvalidTask);
            }
            remaining -= frame.data.len() as u64;
            match frame.stream {
                deploy_go_agent_protocol::OutputStream::Stdout => stdout.write_all(&frame.data)?,
                deploy_go_agent_protocol::OutputStream::Stderr => stderr.write_all(&frame.data)?,
            }
        }
        stdout.sync_all()?;
        stderr.sync_all()?;
        drop(stdout);
        drop(stderr);
        for entry in fs::read_dir(&rebuild)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_str().is_some_and(|name| name.ends_with(".log")) {
                fs::rename(entry.path(), task_dir.join(name))?;
            }
        }
        fs::File::open(&task_dir)?.sync_all()?;
        fs::remove_dir_all(rebuild)?;
        Ok(())
    }

    pub fn set_transfer_phase(
        &self,
        task_id: &str,
        phase: Option<TransferPhase>,
    ) -> Result<TaskJournal, ExecuteError> {
        let mut journal = self.journal.load(task_id)?;
        journal.transfer_phase = phase;
        journal.state = JournalState::Running;
        self.journal.store(&journal)?;
        Ok(journal)
    }

    /// 仅测试使用：按真实 durable 布局铺好 1..=last_sequence 的历史输出帧，模拟 Agent 重启或
    /// monitor 接管前已经持久化的输出游标。`first_frame` 用于携带 release 脚本的协议标记。
    #[cfg(test)]
    pub(crate) fn seed_external_output_history(
        &self,
        task_id: &str,
        last_sequence: u64,
        first_frame: &[u8],
    ) -> Result<(), ExecuteError> {
        let frames = self
            .journal
            .task_dir(task_id)
            .join("executor-output-frames");
        fs::create_dir_all(&frames)?;
        for sequence in 1..=last_sequence {
            let frame = ExternalOutputFrame {
                sequence,
                stream: deploy_go_agent_protocol::OutputStream::Stdout,
                data: if sequence == 1 {
                    first_frame.to_vec()
                } else {
                    format!("seeded-{sequence}\n").into_bytes()
                },
            };
            fs::write(
                frames.join(format!("{sequence:020}.json")),
                serde_json::to_vec(&frame).map_err(|_| ExecuteError::InvalidState)?,
            )?;
        }
        Ok(())
    }

    pub fn begin_privileged_release(
        &self,
        task_id: &str,
        deployment_id: &str,
        target_run_id: &str,
    ) -> Result<TaskJournal, ExecuteError> {
        let mut journal = self.journal.load(task_id)?;
        if journal.transfer_phase == Some(TransferPhase::PrivilegedRelease) {
            if journal.deployment_id.as_deref() != Some(deployment_id)
                || journal.target_run_id.as_deref() != Some(target_run_id)
            {
                return Err(ExecuteError::InvalidState);
            }
            return Ok(journal);
        }
        if matches!(
            journal.state,
            JournalState::Succeeded
                | JournalState::Failed
                | JournalState::Canceled
                | JournalState::Interrupted
        ) {
            return Err(ExecuteError::InvalidState);
        }
        journal.state = JournalState::Running;
        journal.transfer_phase = Some(TransferPhase::PrivilegedRelease);
        journal.external_output_sequence = 0;
        journal.deployment_id = Some(deployment_id.to_owned());
        journal.target_run_id = Some(target_run_id.to_owned());
        self.journal.store(&journal)?;
        Ok(journal)
    }

    pub async fn create_task(
        &self,
        task_id: &str,
        idempotency_key: &str,
        payload_digest: &str,
    ) -> Result<TaskJournal, ExecuteError> {
        let _admission = self.admission_lock.lock().await;
        match self.journal.load(task_id) {
            Ok(existing) if existing.payload_digest != payload_digest => {
                return Err(ExecuteError::PayloadConflict);
            }
            Ok(_) => return Err(ExecuteError::Duplicate),
            Err(JournalError::Missing) => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(existing) = self.journal.find_by_idempotency_key(idempotency_key)? {
            return if existing.payload_digest == payload_digest {
                Err(ExecuteError::Duplicate)
            } else {
                Err(ExecuteError::PayloadConflict)
            };
        }
        Ok(self
            .journal
            .create(task_id, idempotency_key, payload_digest)?)
    }

    pub async fn create_transfer_task(
        &self,
        task_id: &str,
        idempotency_key: &str,
        payload_digest: &str,
        phase: TransferPhase,
    ) -> Result<TaskJournal, ExecuteError> {
        let _admission = self.admission_lock.lock().await;
        match self.journal.load(task_id) {
            Ok(existing) if existing.payload_digest != payload_digest => {
                return Err(ExecuteError::PayloadConflict);
            }
            Ok(_) => return Err(ExecuteError::Duplicate),
            Err(JournalError::Missing) => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(existing) = self.journal.find_by_idempotency_key(idempotency_key)? {
            return if existing.payload_digest == payload_digest {
                Err(ExecuteError::Duplicate)
            } else {
                Err(ExecuteError::PayloadConflict)
            };
        }
        let mut journal = self
            .journal
            .create(task_id, idempotency_key, payload_digest)?;
        journal.state = JournalState::Running;
        journal.transfer_phase = Some(phase);
        self.journal.store(&journal)?;
        Ok(journal)
    }

    pub fn complete_task(
        &self,
        task_id: &str,
        state: JournalState,
        error_code: Option<String>,
        result_data: Option<Value>,
    ) -> Result<TaskJournal, ExecuteError> {
        self.complete_task_with_exit_code(task_id, state, error_code, result_data, None)
    }

    pub fn complete_task_with_exit_code(
        &self,
        task_id: &str,
        state: JournalState,
        error_code: Option<String>,
        result_data: Option<Value>,
        exit_code: Option<i32>,
    ) -> Result<TaskJournal, ExecuteError> {
        if !matches!(
            state,
            JournalState::Succeeded
                | JournalState::Failed
                | JournalState::Canceled
                | JournalState::Interrupted
        ) {
            return Err(ExecuteError::InvalidState);
        }
        let mut journal = self.journal.load(task_id)?;
        if matches!(
            journal.state,
            JournalState::Succeeded
                | JournalState::Failed
                | JournalState::Canceled
                | JournalState::Interrupted
        ) {
            if journal.result_sequence.is_none()
                && journal.exit_code.is_none()
                && exit_code.is_some()
            {
                journal.exit_code = exit_code;
                self.journal.store(&journal)?;
            }
            return Ok(journal);
        }
        journal.state = state;
        journal.error_code = error_code;
        journal.result_data = result_data;
        if exit_code.is_some() {
            journal.exit_code = exit_code;
        }
        journal.transfer_phase = None;
        self.journal.store(&journal)?;
        cleanup_secret(&self.journal.task_dir(task_id));
        Ok(journal)
    }
}

fn validate_task(task: &DeploymentExecuteTask) -> Result<RunnerSpec, ExecuteError> {
    if task.wrapper_version != WRAPPER_VERSION {
        return Err(ExecuteError::UnsupportedWrapper);
    }
    if task.deployment_id.is_empty()
        || task.deployment_id.len() > 128
        || !task
            .deployment_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        || !(1..=86_400).contains(&task.timeout_seconds)
        || task.argument_tokens.len() > 128
        || task
            .argument_tokens
            .iter()
            .any(|token| token.len() > 4096 || token.chars().any(char::is_control))
        || task.environment_file_references.len() > 64
    {
        return Err(ExecuteError::InvalidTask);
    }
    let root = canonical_directory(Path::new(&task.work_root))?;
    let script = fs::canonicalize(&task.script_path).map_err(|_| ExecuteError::InaccessiblePath)?;
    if !script.starts_with(&root) || script == root || !script.is_file() {
        return Err(ExecuteError::PathOutsideWorkRoot);
    }
    #[cfg(unix)]
    if nix::unistd::access(&script, nix::unistd::AccessFlags::X_OK).is_err() {
        return Err(ExecuteError::InaccessiblePath);
    }
    let mut references = Vec::with_capacity(task.environment_file_references.len());
    let mut environment_keys = HashSet::new();
    for reference in &task.environment_file_references {
        if !valid_environment_key(&reference.environment_key)
            || matches!(
                reference.environment_key.as_str(),
                "DEPLOY_ID" | "DEPLOY_CANCEL_FILE" | "DEPLOY_ENV_DIR"
            )
            || !environment_keys.insert(reference.environment_key.as_str())
        {
            return Err(ExecuteError::InvalidTask);
        }
        let path =
            fs::canonicalize(&reference.file_path).map_err(|_| ExecuteError::InaccessiblePath)?;
        if !path.is_file() || OpenOptions::new().read(true).open(&path).is_err() {
            return Err(ExecuteError::InaccessiblePath);
        }
        references.push((reference.environment_key.clone(), path));
    }
    Ok(RunnerSpec {
        deployment_id: task.deployment_id.clone(),
        script_path: script,
        argument_tokens: task.argument_tokens.clone(),
        environment_file_references: references,
        environment_directory: None,
        timeout_seconds: task.timeout_seconds,
        log_budget_bytes: DEFAULT_LOG_BUDGET_BYTES,
        two_stage: None,
    })
}

pub(crate) fn execute_error_code(error: &ExecuteError) -> &'static str {
    match error {
        ExecuteError::InvalidTask => "invalid_task",
        ExecuteError::PathOutsideWorkRoot => "path_outside_work_root",
        ExecuteError::InaccessiblePath => "inaccessible_path",
        ExecuteError::UnsupportedWrapper => "unsupported_wrapper",
        ExecuteError::PayloadConflict => "payload_conflict",
        ExecuteError::Duplicate => "duplicate_task",
        ExecuteError::WorkspaceUnsafe => "workspace_unsafe",
        ExecuteError::WorkspaceSnapshot => "workspace_snapshot_failed",
        ExecuteError::ProcessIdentityMismatch => "process_identity_mismatch",
        ExecuteError::Journal(crate::journal::JournalError::Io(error))
            if error.to_string() == "node_log_spool_budget_exceeded" =>
        {
            "node_log_spool_budget_exceeded"
        }
        ExecuteError::Journal(_) => "journal_error",
        ExecuteError::Io(_) => "runner_unavailable",
        ExecuteError::InvalidState => "invalid_state",
        ExecuteError::GitCheckout { code } => code,
        ExecuteError::GitSparseCheckoutUnavailable => "git_sparse_checkout_unavailable",
        ExecuteError::GitSparseCheckoutInvalid => "git_sparse_checkout_invalid",
    }
}

fn validate_two_stage_paths(
    work_root: &str,
    checkout_dir: &str,
    artifact_dir: Option<&str>,
) -> Result<(), ExecuteError> {
    let root = PathBuf::from(work_root);
    let checkout = PathBuf::from(checkout_dir);
    if !root.is_absolute()
        || !checkout.is_absolute()
        || !absolute_path_within(&checkout, &root)
        || checkout == root
    {
        return Err(ExecuteError::PathOutsideWorkRoot);
    }
    if let Some(artifact_dir) = artifact_dir {
        let artifact = PathBuf::from(artifact_dir);
        if !artifact.is_absolute()
            || !absolute_path_within(&artifact, &root)
            || artifact == checkout
            || absolute_path_within(&artifact, &checkout)
            || absolute_path_within(&checkout, &artifact)
        {
            return Err(ExecuteError::PathOutsideWorkRoot);
        }
    }
    Ok(())
}

fn absolute_path_within(path: &Path, root: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    !relative.components().any(|component| {
        matches!(
            component,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    })
}

fn reject_symlink_ancestors(path: &Path) -> Result<(), ExecuteError> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(ExecuteError::PathOutsideWorkRoot);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(ExecuteError::Io(error)),
        }
    }
    Ok(())
}

fn reject_symlink_components_within(root: &Path, path: &Path) -> Result<(), ExecuteError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| ExecuteError::PathOutsideWorkRoot)?;
    let root_metadata = fs::symlink_metadata(root).map_err(ExecuteError::Io)?;
    if root_metadata.file_type().is_symlink() {
        return Err(ExecuteError::PathOutsideWorkRoot);
    }
    let mut current = root.to_owned();
    for component in relative.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(ExecuteError::PathOutsideWorkRoot);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(ExecuteError::Io(error)),
        }
    }
    Ok(())
}

fn snapshot_workspace(
    workspace_path: &Path,
    checkout_dir: &Path,
    limits: &StagingLimits,
) -> Result<(), ExecuteError> {
    if !workspace_path.is_absolute()
        || !checkout_dir.is_absolute()
        || absolute_path_within(checkout_dir, workspace_path)
        || absolute_path_within(workspace_path, checkout_dir)
    {
        return Err(ExecuteError::WorkspaceUnsafe);
    }
    reject_symlink_ancestors(workspace_path)?;
    reject_symlink_ancestors(checkout_dir)?;
    let metadata =
        fs::symlink_metadata(workspace_path).map_err(|_| ExecuteError::WorkspaceUnsafe)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(ExecuteError::WorkspaceUnsafe);
    }
    if checkout_dir.exists() {
        fs::remove_dir_all(checkout_dir).map_err(|_| ExecuteError::WorkspaceSnapshot)?;
    }
    fs::create_dir_all(checkout_dir).map_err(|_| ExecuteError::WorkspaceSnapshot)?;
    let mut files = 0_usize;
    let mut total = 0_u64;
    snapshot_workspace_inner(workspace_path, checkout_dir, limits, &mut files, &mut total)
}

fn snapshot_workspace_inner(
    source: &Path,
    destination: &Path,
    limits: &StagingLimits,
    files: &mut usize,
    total: &mut u64,
) -> Result<(), ExecuteError> {
    for entry in fs::read_dir(source).map_err(|_| ExecuteError::WorkspaceSnapshot)? {
        let entry = entry.map_err(|_| ExecuteError::WorkspaceSnapshot)?;
        let source_path = entry.path();
        let metadata =
            fs::symlink_metadata(&source_path).map_err(|_| ExecuteError::WorkspaceSnapshot)?;
        if metadata.file_type().is_symlink() || (!metadata.is_dir() && !metadata.is_file()) {
            return Err(ExecuteError::WorkspaceUnsafe);
        }
        #[cfg(unix)]
        if metadata.is_file() {
            use std::os::unix::fs::MetadataExt;
            if metadata.nlink() != 1 {
                return Err(ExecuteError::WorkspaceUnsafe);
            }
        }
        let relative = source_path
            .strip_prefix(source)
            .map_err(|_| ExecuteError::WorkspaceUnsafe)?;
        let destination_path = destination.join(relative);
        if metadata.is_dir() {
            fs::create_dir(&destination_path).map_err(|_| ExecuteError::WorkspaceSnapshot)?;
            snapshot_workspace_inner(&source_path, &destination_path, limits, files, total)?;
            continue;
        }
        *files = files.saturating_add(1);
        *total = total.saturating_add(metadata.len());
        if *files > limits.max_files || *total > limits.size_limit_bytes {
            return Err(ExecuteError::WorkspaceSnapshot);
        }
        let mut input =
            fs::File::open(&source_path).map_err(|_| ExecuteError::WorkspaceSnapshot)?;
        let mut output =
            fs::File::create(&destination_path).map_err(|_| ExecuteError::WorkspaceSnapshot)?;
        io::copy(&mut input, &mut output).map_err(|_| ExecuteError::WorkspaceSnapshot)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                &destination_path,
                fs::Permissions::from_mode(metadata.permissions().mode()),
            )
            .map_err(|_| ExecuteError::WorkspaceSnapshot)?;
        }
    }
    Ok(())
}

fn validate_git_source(repository_url: &str, commit_sha: &str) -> Result<(), ExecuteError> {
    if repository_url.is_empty()
        || repository_url.len() > 2048
        || repository_url.chars().any(char::is_control)
        || repository_url.split("://").nth(1).is_some_and(|authority| {
            authority
                .split('/')
                .next()
                .is_some_and(|host| host.contains('@'))
        })
        || !(commit_sha.len() == 40 && commit_sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(ExecuteError::InvalidTask);
    }
    Ok(())
}

fn validate_release_metadata(
    release_version: &str,
    modules: &[String],
    timeout_seconds: u32,
) -> Result<(), ExecuteError> {
    if release_version.is_empty()
        || release_version.len() > 256
        || release_version.chars().any(char::is_control)
        || !(1..=86_400).contains(&timeout_seconds)
        || modules.is_empty()
        || modules.len() > 128
    {
        return Err(ExecuteError::InvalidTask);
    }
    let mut seen = HashSet::new();
    for module in modules {
        if module.is_empty()
            || module.len() > 128
            || !module.bytes().enumerate().all(|(index, byte)| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || (index > 0 && matches!(byte, b'.' | b'-' | b'_'))
            })
            || !seen.insert(module.as_str())
        {
            return Err(ExecuteError::InvalidTask);
        }
    }
    Ok(())
}

fn validate_target_code(target_code: &str) -> Result<(), ExecuteError> {
    if target_code.is_empty()
        || target_code.len() > 256
        || !target_code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(ExecuteError::InvalidTask);
    }
    Ok(())
}

fn git_error_code(error: &git::GitError) -> String {
    error.error_code().to_owned()
}

fn cleanup_secret(task_dir: &Path) {
    let _ = fs::remove_file(task_dir.join("git-key"));
    let _ = fs::remove_file(task_dir.join("runner-git-key"));
    crate::env_sync::cleanup_task_env(task_dir);
    cleanup_private_directory(&task_dir.join("refs"));
}

fn materialize_runner_references(
    task_dir: &Path,
    spec: &mut RunnerSpec,
) -> Result<(), ExecuteError> {
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if spec.environment_file_references.is_empty() {
        return Ok(());
    }
    let references_dir = task_dir.join("refs");
    cleanup_private_directory(&references_dir);
    fs::create_dir(&references_dir)?;
    #[cfg(unix)]
    fs::set_permissions(&references_dir, fs::Permissions::from_mode(0o2750))?;
    for (index, (_, source)) in spec.environment_file_references.iter_mut().enumerate() {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let input = options.open(&*source)?;
        let metadata = input.metadata()?;
        #[cfg(unix)]
        if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > 1024 * 1024 {
            cleanup_private_directory(&references_dir);
            return Err(ExecuteError::InaccessiblePath);
        }
        #[cfg(not(unix))]
        if !metadata.is_file() || metadata.len() > 1024 * 1024 {
            cleanup_private_directory(&references_dir);
            return Err(ExecuteError::InaccessiblePath);
        }
        let target = references_dir.join(format!("reference-{index:03}"));
        let mut target_options = OpenOptions::new();
        target_options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            target_options
                .mode(0o640)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let mut output = target_options.open(&target)?;
        std::io::copy(&mut input.take(1024 * 1024 + 1), &mut output)?;
        if output.metadata()?.len() > 1024 * 1024 {
            cleanup_private_directory(&references_dir);
            return Err(ExecuteError::InaccessiblePath);
        }
        output.sync_all()?;
        *source = target;
    }
    Ok(())
}

fn cleanup_private_directory(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        let _ = fs::remove_file(path);
    } else {
        let _ = fs::remove_dir_all(path);
    }
}

fn canonical_directory(path: &Path) -> Result<PathBuf, ExecuteError> {
    if !path.is_absolute() {
        return Err(ExecuteError::PathOutsideWorkRoot);
    }
    let canonical = fs::canonicalize(path).map_err(|_| ExecuteError::InaccessiblePath)?;
    if canonical.is_dir() {
        Ok(canonical)
    } else {
        Err(ExecuteError::InaccessiblePath)
    }
}

fn valid_environment_key(key: &str) -> bool {
    (1..=64).contains(&key.len())
        && key.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_uppercase() || byte == b'_' || (index > 0 && byte.is_ascii_digit())
        })
}

fn write_private_json(path: &Path, value: &impl serde::Serialize) -> Result<(), ExecuteError> {
    let bytes = serde_json::to_vec(value).map_err(|_| ExecuteError::InvalidTask)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o640);
    }
    let mut file = options.open(path)?;
    std::io::Write::write_all(&mut file, &bytes)?;
    file.sync_all()?;
    Ok(())
}

fn atomic_json(path: PathBuf, value: &impl serde::Serialize) -> Result<(), ExecuteError> {
    let parent = path.parent().ok_or(ExecuteError::InvalidTask)?;
    let temporary = parent.join(format!(".frame-{}.tmp", ulid::Ulid::new()));
    let result = (|| {
        write_private_json(&temporary, value)?;
        fs::rename(&temporary, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, ExecuteError> {
    serde_json::from_slice(&fs::read(path)?).map_err(|_| ExecuteError::InvalidState)
}

/// durable 输出帧契约：`journal.external_output_sequence = N` 表示 1..=N 的帧已落盘，
/// 且在最终 ACK 之前不会被回收。因此这些帧上的缺失、软链接替换或内容损坏都是永久完整性
/// 违规，必须收敛为非成功中断；若按临时 I/O 退避重试，monitor 会对同一 job 无限等待。
fn external_frame_error(error: io::Error) -> ExecuteError {
    match error.kind() {
        io::ErrorKind::NotFound
        | io::ErrorKind::InvalidData
        | io::ErrorKind::IsADirectory
        | io::ErrorKind::NotADirectory
        | io::ErrorKind::Other => ExecuteError::InvalidState,
        _ => ExecuteError::Io(error),
    }
}

/// 帧目录必须始终是真实目录：路径被占用成普通文件说明 durable 布局被破坏，
/// 而 ENOSPC/EACCES 仍属于节点侧暂时不可写。
fn external_frame_layout_error(error: io::Error) -> ExecuteError {
    match error.kind() {
        io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory => ExecuteError::InvalidState,
        _ => external_frame_error(error),
    }
}

fn read_external_output_frame(path: &Path) -> Result<ExternalOutputFrame, ExecuteError> {
    fs::read(path)
        .map_err(external_frame_error)
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|_| ExecuteError::InvalidState))
}

async fn wait_for_identity(
    task_dir: &Path,
    timeout: Duration,
) -> Result<ProcessIdentity, ExecuteError> {
    let path = task_dir.join("process.json");
    let completion_path = task_dir.join("completion.json");
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if path.exists() {
            return read_json(&path);
        }
        if completion_path.exists() {
            // runner 可能在记录进程身份前就因校验失败退出，任务已完成，无需 PID。
            return Ok(ProcessIdentity {
                pid: 0,
                start_time: None,
            });
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(ExecuteError::InvalidState);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn identity_wait_budget(timeout_seconds: u32) -> Duration {
    Duration::from_secs(u64::from(timeout_seconds).clamp(1, IDENTITY_WAIT_MAX_SECONDS))
}

async fn wait_for_completion(task_dir: &Path, timeout: Duration) -> Result<(), ExecuteError> {
    let path = task_dir.join("completion.json");
    let deadline = tokio::time::Instant::now() + timeout;
    while !path.exists() {
        if tokio::time::Instant::now() >= deadline {
            return Err(ExecuteError::InvalidState);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

fn signal_group(pid: u32, signal: nix::sys::signal::Signal) -> Result<(), ExecuteError> {
    use nix::{sys::signal::kill, unistd::Pid};
    let pid = i32::try_from(pid).map_err(|_| ExecuteError::ProcessIdentityMismatch)?;
    kill(Pid::from_raw(-pid), signal).map_err(|error| ExecuteError::Io(io::Error::other(error)))
}

#[cfg(test)]
mod workspace_tests {
    use super::*;

    #[test]
    fn identity_wait_budget_follows_task_timeout_with_a_cap() {
        assert_eq!(identity_wait_budget(600), Duration::from_secs(120));
        assert_eq!(identity_wait_budget(120), Duration::from_secs(120));
        assert_eq!(identity_wait_budget(30), Duration::from_secs(30));
        assert_eq!(identity_wait_budget(0), Duration::from_secs(1));
    }

    fn limits() -> StagingLimits {
        StagingLimits {
            size_limit_bytes: 1024 * 1024,
            max_files: 64,
        }
    }

    #[test]
    fn snapshot_copies_files_and_directories_without_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let workspace = root.join("workspace");
        let checkout = root.join("checkout");
        fs::create_dir_all(workspace.join("scripts")).unwrap();
        fs::write(workspace.join("Makefile"), b"all:\n\ttrue\n").unwrap();
        fs::write(workspace.join("scripts/deploy.sh"), b"#!/bin/sh\nexit 0\n").unwrap();

        snapshot_workspace(&workspace, &checkout, &limits()).unwrap();
        assert_eq!(
            fs::read(checkout.join("Makefile")).unwrap(),
            b"all:\n\ttrue\n"
        );
        assert!(checkout.join("scripts/deploy.sh").is_file());
    }

    #[test]
    fn snapshot_rejects_symlinks_non_directories_and_containment() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        let checkout = directory.path().join("checkout");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("target"), b"content").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("target", workspace.join("link")).unwrap();
        }
        assert!(snapshot_workspace(&workspace, &checkout, &limits()).is_err());

        let contained_checkout = workspace.join("checkout");
        fs::create_dir_all(&contained_checkout).unwrap();
        assert!(snapshot_workspace(&workspace, &contained_checkout, &limits()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_rejects_hard_links() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        let checkout = directory.path().join("checkout");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("deploy.sh"), b"#!/bin/sh\nexit 0\n").unwrap();
        fs::hard_link(
            workspace.join("deploy.sh"),
            workspace.join("deploy-link.sh"),
        )
        .unwrap();
        assert!(snapshot_workspace(&workspace, &checkout, &limits()).is_err());
    }
}
