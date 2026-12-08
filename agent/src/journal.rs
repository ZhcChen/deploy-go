use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

static TEMPORARY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalState {
    Accepted,
    Running,
    Succeeded,
    Failed,
    Canceled,
    Interrupted,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferPhase {
    PrepareUpload,
    ReleaseDownload,
    ReleaseExtract,
    EnvSync,
    PrivilegedRelease,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskJournal {
    pub task_id: String,
    pub idempotency_key: String,
    pub payload_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_run_id: Option<String>,
    pub state: JournalState,
    pub pid: Option<u32>,
    pub process_start_time: Option<u64>,
    pub stdout_offset: u64,
    pub stderr_offset: u64,
    #[serde(default)]
    pub events_offset: u64,
    #[serde(default)]
    pub events_sent: u64,
    pub last_sequence: u64,
    #[serde(default)]
    pub result_sequence: Option<u64>,
    #[serde(default)]
    pub git_lease_id: Option<String>,
    pub exit_code: Option<i32>,
    pub error_code: Option<String>,
    #[serde(default)]
    pub result_data: Option<Value>,
    #[serde(default)]
    pub transfer_phase: Option<TransferPhase>,
    #[serde(default)]
    pub external_output_sequence: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    pub exit_code: Option<i32>,
    pub error_code: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RecoveryState {
    Accepted(TaskJournal),
    Running(TaskJournal),
    Terminal(TaskJournal),
    Interrupted(TaskJournal),
}

#[derive(Clone, Debug)]
pub struct JournalStore {
    root: PathBuf,
    reliable_logs: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Debug, Error)]
pub enum JournalError {
    #[error("任务 ID 或摘要无效")]
    InvalidIdentity,
    #[error("任务 journal 不存在")]
    Missing,
    #[error("任务 journal 内容无效")]
    InvalidJournal,
    #[error("任务 journal 文件操作失败")]
    Io(#[source] io::Error),
}

impl JournalStore {
    pub fn new(root: PathBuf) -> Self {
        if let Err(error) = crate::log_delivery::retain_legacy_logs(&root) {
            tracing::warn!(%error, "旧日志保留标记未完成，回收保持保护");
        }
        Self {
            root,
            reliable_logs: Default::default(),
        }
    }

    pub fn enable_reliable_logs(&self, enabled: bool) {
        self.reliable_logs
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }
    pub fn reliable_logs_enabled(&self) -> bool {
        self.reliable_logs
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn create(
        &self,
        task_id: &str,
        idempotency_key: &str,
        payload_digest: &str,
    ) -> Result<TaskJournal, JournalError> {
        validate_identity(task_id, idempotency_key, payload_digest)?;
        let task = TaskJournal {
            task_id: task_id.to_owned(),
            idempotency_key: idempotency_key.to_owned(),
            payload_digest: payload_digest.to_owned(),
            deployment_id: None,
            target_run_id: None,
            state: JournalState::Accepted,
            pid: None,
            process_start_time: None,
            stdout_offset: 0,
            stderr_offset: 0,
            events_offset: 0,
            events_sent: 0,
            last_sequence: 0,
            result_sequence: None,
            git_lease_id: None,
            exit_code: None,
            error_code: None,
            result_data: None,
            transfer_phase: None,
            external_output_sequence: 0,
        };
        if self
            .reliable_logs
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            ensure_directory_mode(&self.root, 0o3710)?;
            ensure_task_directory(&self.task_dir(task_id))?;
            crate::log_delivery::initialize(&self.task_dir(task_id)).map_err(JournalError::Io)?;
        }
        self.store(&task)?;
        Ok(task)
    }

    pub fn load(&self, task_id: &str) -> Result<TaskJournal, JournalError> {
        validate_task_id(task_id)?;
        let path = self.task_dir(task_id).join("journal.json");
        let bytes = fs::read(path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                JournalError::Missing
            } else {
                JournalError::Io(error)
            }
        })?;
        let mut task: TaskJournal =
            serde_json::from_slice(&bytes).map_err(|_| JournalError::InvalidJournal)?;
        validate_identity(&task.task_id, &task.idempotency_key, &task.payload_digest)?;
        if task.task_id != task_id {
            return Err(JournalError::InvalidJournal);
        }
        crate::log_delivery::recover_checkpoint(&self.task_dir(task_id), &mut task)
            .map_err(JournalError::Io)?;
        Ok(task)
    }

    /// 读取 journal，并仅在 outbox checkpoint 修正了内容时落盘修正结果。
    /// 常态下磁盘 journal 已含 checkpoint，不发生写入，避免用旧快照覆盖并发写入的终态。
    pub fn load_persisting_checkpoint(&self, task_id: &str) -> Result<TaskJournal, JournalError> {
        let recovered = self.load(task_id)?;
        let bytes =
            fs::read(self.task_dir(task_id).join("journal.json")).map_err(JournalError::Io)?;
        let on_disk: TaskJournal =
            serde_json::from_slice(&bytes).map_err(|_| JournalError::InvalidJournal)?;
        if on_disk != recovered {
            self.store(&recovered)?;
        }
        Ok(recovered)
    }

    pub fn store(&self, task: &TaskJournal) -> Result<(), JournalError> {
        validate_identity(&task.task_id, &task.idempotency_key, &task.payload_digest)?;
        ensure_directory_mode(&self.root, 0o3710)?;
        let task_dir = self.task_dir(&task.task_id);
        ensure_task_directory(&task_dir)?;
        atomic_write(&task_dir.join("journal.json"), task)
    }

    pub fn recover(&self, task_id: &str) -> Result<RecoveryState, JournalError> {
        let mut task = self.load(task_id)?;
        if task.transfer_phase.is_some() {
            return Ok(RecoveryState::Running(task));
        }
        let completion_path = self.task_dir(task_id).join("completion.json");
        if completion_path.exists() {
            let completion: Completion =
                serde_json::from_slice(&fs::read(completion_path).map_err(JournalError::Io)?)
                    .map_err(|_| JournalError::InvalidJournal)?;
            apply_completion(&mut task, completion);
            self.store(&task)?;
            return Ok(RecoveryState::Terminal(task));
        }
        match task.state {
            JournalState::Accepted => {
                task.state = JournalState::Interrupted;
                task.error_code = Some("runner_not_started".to_owned());
                self.store(&task)?;
                Ok(RecoveryState::Interrupted(task))
            }
            JournalState::Running => {
                if owns_process(&task) {
                    Ok(RecoveryState::Running(task))
                } else {
                    task.state = JournalState::Interrupted;
                    task.pid = None;
                    task.process_start_time = None;
                    task.error_code = Some("process_identity_lost".to_owned());
                    self.store(&task)?;
                    Ok(RecoveryState::Interrupted(task))
                }
            }
            JournalState::Succeeded
            | JournalState::Failed
            | JournalState::Canceled
            | JournalState::Interrupted => Ok(RecoveryState::Terminal(task)),
        }
    }

    pub fn find_by_idempotency_key(
        &self,
        idempotency_key: &str,
    ) -> Result<Option<TaskJournal>, JournalError> {
        validate_idempotency_key(idempotency_key)?;
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(JournalError::Io(error)),
        };
        for entry in entries {
            let entry = entry.map_err(JournalError::Io)?;
            if !entry.file_type().map_err(JournalError::Io)?.is_dir() {
                continue;
            }
            let Some(task_id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if validate_task_id(&task_id).is_err() {
                // 跳过探针或残留的非法目录，避免把普通扫描误判为 invalid_task。
                continue;
            }
            let task = match self.load(&task_id) {
                Err(JournalError::Missing) => continue,
                result => result?,
            };
            if task.idempotency_key == idempotency_key {
                return Ok(Some(task));
            }
        }
        Ok(None)
    }

    pub fn task_dir(&self, task_id: &str) -> PathBuf {
        self.root.join(task_id)
    }

    pub fn active_task_ids(&self) -> Result<Vec<String>, JournalError> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(JournalError::Io(error)),
        };
        let mut task_ids = Vec::new();
        for entry in entries {
            let entry = entry.map_err(JournalError::Io)?;
            if !entry.file_type().map_err(JournalError::Io)?.is_dir() {
                continue;
            }
            let Some(task_id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if validate_task_id(&task_id).is_err() {
                continue;
            }
            let task = match self.load(&task_id) {
                Err(JournalError::Missing) => continue,
                result => result?,
            };
            if matches!(task.state, JournalState::Accepted | JournalState::Running) {
                task_ids.push(task_id);
            }
        }
        task_ids.sort();
        Ok(task_ids)
    }

    pub fn delivery_task_ids(&self) -> Result<Vec<String>, JournalError> {
        let mut ids = self.active_task_ids()?;
        if let Ok(entries) = fs::read_dir(&self.root) {
            for entry in entries {
                let entry = entry.map_err(JournalError::Io)?;
                if !entry.file_type().map_err(JournalError::Io)?.is_dir() {
                    continue;
                }
                let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if validate_task_id(&id).is_ok()
                    && crate::log_delivery::enabled(&entry.path())
                    && !crate::log_delivery::finalized(&entry.path())
                    && !ids.contains(&id)
                {
                    ids.push(id);
                }
            }
        }
        ids.sort();
        Ok(ids)
    }
}

pub fn apply_completion(task: &mut TaskJournal, completion: Completion) {
    task.pid = None;
    task.process_start_time = None;
    task.exit_code = completion.exit_code;
    task.error_code = completion.error_code;
    task.state = if task.error_code.as_deref() == Some("task_canceled") {
        JournalState::Canceled
    } else if task.exit_code == Some(0) && task.error_code.is_none() {
        JournalState::Succeeded
    } else {
        JournalState::Failed
    };
}

pub fn process_start_time(pid: u32) -> io::Result<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let closing = stat
            .rfind(')')
            .ok_or_else(|| io::Error::other("invalid proc stat"))?;
        let fields = stat[closing + 1..].split_whitespace().collect::<Vec<_>>();
        fields
            .get(19)
            .ok_or_else(|| io::Error::other("missing proc start time"))?
            .parse()
            .map_err(|_| io::Error::other("invalid proc start time"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "process identity is only supported on Linux",
        ))
    }
}

fn owns_process(task: &TaskJournal) -> bool {
    match (task.pid, task.process_start_time) {
        (Some(pid), Some(expected)) => {
            process_start_time(pid).is_ok_and(|actual| actual == expected)
        }
        _ => false,
    }
}

pub(crate) fn validate_identity(
    task_id: &str,
    idempotency_key: &str,
    payload_digest: &str,
) -> Result<(), JournalError> {
    validate_task_id(task_id)?;
    validate_idempotency_key(idempotency_key)?;
    if payload_digest.len() < 16
        || payload_digest.len() > 128
        || !payload_digest
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'-' | b'_'))
    {
        return Err(JournalError::InvalidIdentity);
    }
    Ok(())
}

fn validate_idempotency_key(key: &str) -> Result<(), JournalError> {
    if key.len() < 16
        || key.len() > 128
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':'))
    {
        Err(JournalError::InvalidIdentity)
    } else {
        Ok(())
    }
}

fn validate_task_id(task_id: &str) -> Result<(), JournalError> {
    if task_id.is_empty()
        || task_id.len() > 128
        || !task_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Err(JournalError::InvalidIdentity)
    } else {
        Ok(())
    }
}

fn ensure_directory_mode(path: &Path, mode: u32) -> Result<(), JournalError> {
    crate::dir_guard::ensure_directory_mode(path, mode, &[mode]).map_err(JournalError::Io)
}

fn ensure_task_directory(path: &Path) -> Result<(), JournalError> {
    crate::dir_guard::ensure_directory_mode(path, 0o3700, &[0o3700, 0o3770])
        .map_err(JournalError::Io)
}

fn atomic_write(path: &Path, task: &TaskJournal) -> Result<(), JournalError> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary =
        path.with_extension(format!("tmp-{}-{timestamp}-{sequence}", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o640);
    let result = (|| {
        let mut file = options.open(&temporary).map_err(JournalError::Io)?;
        let bytes = serde_json::to_vec(task).map_err(|_| JournalError::InvalidJournal)?;
        file.write_all(&bytes).map_err(JournalError::Io)?;
        file.sync_all().map_err(JournalError::Io)?;
        fs::rename(&temporary, path).map_err(JournalError::Io)?;
        File::open(path.parent().ok_or(JournalError::InvalidJournal)?)
            .and_then(|directory| directory.sync_all())
            .map_err(JournalError::Io)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_journal_reads_legacy_format_and_omits_unset_deployment_context() {
        let directory = tempfile::tempdir().unwrap();
        let store = JournalStore::new(directory.path().join("tasks"));
        let created = store
            .create(
                "task_legacy_context",
                "idem_0123456789abcdef",
                "sha256:0123456789abcdef",
            )
            .unwrap();
        let path = store.task_dir(&created.task_id).join("journal.json");
        let mut legacy = serde_json::to_value(&created).unwrap();
        let object = legacy.as_object_mut().unwrap();
        object.remove("deployment_id");
        object.remove("target_run_id");
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let loaded = store.load(&created.task_id).unwrap();
        assert_eq!(loaded.deployment_id, None);
        assert_eq!(loaded.target_run_id, None);
        store.store(&loaded).unwrap();
        let persisted: serde_json::Value =
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert!(persisted.get("deployment_id").is_none());
        assert!(persisted.get("target_run_id").is_none());
    }

    #[test]
    fn task_journal_persists_deployment_context() {
        let directory = tempfile::tempdir().unwrap();
        let store = JournalStore::new(directory.path().join("tasks"));
        let mut journal = store
            .create(
                "task_release_context",
                "idem_0123456789abcdef",
                "sha256:0123456789abcdef",
            )
            .unwrap();
        journal.deployment_id = Some("deployment_test".into());
        journal.target_run_id = Some("run_test".into());
        store.store(&journal).unwrap();

        let loaded = store.load(&journal.task_id).unwrap();
        assert_eq!(loaded.deployment_id.as_deref(), Some("deployment_test"));
        assert_eq!(loaded.target_run_id.as_deref(), Some("run_test"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reliable_task_creation_does_not_chmod_inherited_setgid_directory() {
        use std::os::unix::{fs::PermissionsExt, process::CommandExt};
        const CHILD_ROOT: &str = "DEPLOY_GO_TEST_RESTRICTED_JOURNAL_ROOT";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let store = JournalStore::new(PathBuf::from(root));
            let old_path = store.task_dir("task_old_creation");
            fs::create_dir_all(&old_path).unwrap();
            assert_eq!(
                fs::set_permissions(&old_path, fs::Permissions::from_mode(0o3700))
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EPERM)
            );
            fs::remove_dir(&old_path).unwrap();
            store.enable_reliable_logs(true);
            let journal = store
                .create(
                    "task_seccomp",
                    "idem_0123456789abcdef",
                    "sha256:0123456789abcdef",
                )
                .unwrap();
            assert_eq!(store.load(&journal.task_id).unwrap(), journal);
            assert_eq!(
                fs::metadata(store.task_dir(&journal.task_id))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                0o3700
            );
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("tasks");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o3710)).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "journal::tests::reliable_task_creation_does_not_chmod_inherited_setgid_directory",
                "--nocapture",
            ])
            .env(CHILD_ROOT, root);
        unsafe {
            child.pre_exec(|| {
                #[cfg(target_arch = "x86_64")]
                let chmod_syscall = libc::SYS_chmod;
                #[cfg(not(target_arch = "x86_64"))]
                let chmod_syscall = libc::SYS_fchmodat;
                // 仅约束测试子进程，拒绝 chmod 类系统调用，复现 systemd 下禁止修正 setgid 的行为。
                let filter = [
                    libc::sock_filter {
                        code: 0x20,
                        jt: 0,
                        jf: 0,
                        k: 0,
                    },
                    libc::sock_filter {
                        code: 0x15,
                        jt: 3,
                        jf: 0,
                        k: chmod_syscall as u32,
                    },
                    libc::sock_filter {
                        code: 0x15,
                        jt: 2,
                        jf: 0,
                        k: libc::SYS_fchmod as u32,
                    },
                    libc::sock_filter {
                        code: 0x15,
                        jt: 1,
                        jf: 0,
                        k: libc::SYS_fchmodat as u32,
                    },
                    libc::sock_filter {
                        code: 0x06,
                        jt: 0,
                        jf: 0,
                        k: 0x7fff0000,
                    },
                    libc::sock_filter {
                        code: 0x06,
                        jt: 0,
                        jf: 0,
                        k: 0x00050000 | libc::EPERM as u32,
                    },
                ];
                let program = libc::sock_fprog {
                    len: filter.len() as u16,
                    filter: filter.as_ptr() as *mut _,
                };
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || libc::prctl(libc::PR_SET_SECCOMP, 2, &program) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn scans_skip_hidden_and_invalid_task_directories() {
        let directory = tempfile::tempdir().unwrap();
        let store = JournalStore::new(directory.path().join("tasks"));
        let task = store
            .create(
                "task_01ABC",
                "idem_0123456789abcdef",
                "sha256:0123456789abcdef",
            )
            .unwrap();
        std::fs::create_dir(store.task_dir(".probe_exact_348594")).unwrap();

        assert_eq!(
            store
                .find_by_idempotency_key("idem_0123456789abcdef")
                .unwrap(),
            Some(task)
        );
        assert_eq!(store.active_task_ids().unwrap(), ["task_01ABC"]);
    }
}
