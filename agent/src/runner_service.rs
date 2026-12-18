#[cfg(all(unix, not(any(target_os = "linux", test))))]
use std::io::Read;
#[cfg(all(unix, not(any(target_os = "linux", test))))]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
#[cfg(any(target_os = "linux", test))]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
#[cfg(any(target_os = "linux", test))]
use std::sync::Arc;
#[cfg(any(target_os = "linux", test))]
use std::{io::Read, path::Path};

use serde::{Deserialize, Serialize};
#[cfg(any(target_os = "linux", test))]
use tokio::net::UnixListener;
#[cfg(any(target_os = "linux", test))]
use tokio::process::Command;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

const PROTOCOL_VERSION: u16 = 1;
const MAX_FRAME_BYTES: usize = 4096;
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(any(target_os = "linux", test))]
const INACTIVE_TASK_MODE: u32 = 0o3700;
#[cfg(any(target_os = "linux", test))]
const ACTIVE_TASK_MODE: u32 = 0o3770;
pub const DEFAULT_RUNNER_SOCKET_PATH: &str = "/run/deploy-go-agent-runner/runner.sock";
#[cfg(any(target_os = "linux", test))]
const DEFAULT_RUNNER_HOME: &str = "/var/lib/deploy-go-runner";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LaunchRequest {
    version: u16,
    action: RequestAction,
    task_id: String,
    cancel_grace_millis: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RequestAction {
    Launch,
    Cancel,
    Version,
    Cleanup,
    /// 查询 broker 当前的并发上限。旧 broker 不认识该动作，会返回 `invalid_request`，
    /// 客户端据此按“不支持并发”处理；旧 Agent 从不发送它。
    Capacity,
    /// 让 broker 删除一个超过保留期的部署工作目录，`task_id` 字段携带部署目录名（不是任务）。
    /// 请求结构不变：新旧版本混跑时旧 broker 只是不认识该动作，返回 `invalid_request`，
    /// Agent 据此按原方式自己尝试。broker 不读取任何任务文件，只在固定的受管目录下按名字删除。
    ReclaimDeployment,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LaunchResponse {
    version: u16,
    accepted: bool,
    error_code: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionResponse {
    version: u16,
    package_version: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapacityResponse {
    version: u16,
    /// 同时允许启动的 runner 数；1 表示串行（默认）。
    max_concurrent_tasks: u16,
}

#[cfg(any(target_os = "linux", test))]
enum RunnerReply {
    Launch(LaunchResponse),
    Version(VersionResponse),
    Capacity(CapacityResponse),
}

/// broker 当前活动的 runner 任务集合与并发上限。
///
/// 这是 broker 的安全不变量：活动任务数不得超过上限，超过即 `runner_busy`；上限由节点本机配置决定
/// （默认 1，即进程级全局串行），不由 Agent 进程内的锁替代。任务目录的权限切换按任务独立进行。
#[cfg(any(target_os = "linux", test))]
#[derive(Debug)]
struct ActiveTasks {
    max: usize,
    ids: tokio::sync::Mutex<std::collections::BTreeSet<String>>,
    /// 是否正在删除过期部署目录；同一时刻只删一个，避免多个删除同时占满磁盘 IO。
    reclaiming: std::sync::atomic::AtomicBool,
    /// 部署工作目录的保留期：broker 启动时从自己的本机配置读取，不采信请求方的值。
    deployment_retention: std::time::Duration,
}

/// 删除结束（包括 panic）时复位标记，否则之后的回收请求会一直被拒绝。
#[cfg(any(target_os = "linux", test))]
struct ReclaimGuard(Arc<ActiveTasks>);

#[cfg(any(target_os = "linux", test))]
impl Drop for ReclaimGuard {
    fn drop(&mut self) {
        self.0
            .reclaiming
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

/// 单个部署目录的删除时限。超时后已删除的部分不回滚，目录的修改时间尽量恢复，下一轮继续。
const RECLAIM_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// 删除一个超过保留期的部署工作目录。部署目录由 runner 身份创建（`2750`），只有 broker（root）能删除。
///
/// 哪些部署仍在使用由 Agent 判定（它拥有任务 journal）；broker 不读取任何任务文件，只独立强制三件事：
/// 目标固定在 `data_dir/apps/deployments/<name>`、它是真实目录、修改时间早于 broker 自己配置的保留期。
/// 路径从 `data_dir` 起逐级以不跟随符号链接的方式打开，删除全程相对已打开的目录句柄：
/// `apps` 与 `apps/deployments` 对 runner 身份可写，按完整路径删除会被符号链接替换引到受管目录之外。
#[cfg(any(target_os = "linux", test))]
async fn reclaim_deployment(
    active_tasks: &Arc<ActiveTasks>,
    data_dir: PathBuf,
    name: String,
    retention: std::time::Duration,
    deadline: std::time::Duration,
) -> Result<(), &'static str> {
    if retention.is_zero() {
        return Err("reclaim_disabled");
    }
    let deployment = name.clone();
    let outcome = run_exclusive_reclaim(active_tasks, move || {
        crate::safe_remove::remove_below(
            &data_dir,
            &Path::new("apps").join("deployments").join(&name),
            &crate::safe_remove::Requirements {
                directory_only: true,
                min_age: Some(retention),
                deadline: Some(std::time::Instant::now() + deadline),
            },
        )
    })
    .await?;
    match outcome {
        Ok(()) => {
            tracing::info!(
                diagnostic_event = "runner_deployment_root_reclaimed",
                deployment_id = deployment.as_str(),
                "已回收过期部署工作目录"
            );
            Ok(())
        }
        Err(crate::safe_remove::RemoveError::Missing) => Err("reclaim_not_found"),
        Err(crate::safe_remove::RemoveError::TooRecent) => Err("reclaim_not_expired"),
        Err(error) => {
            tracing::warn!(
                diagnostic_event = "runner_deployment_root_reclaim_failed",
                deployment_id = deployment.as_str(),
                error = %error,
                "过期部署工作目录回收失败"
            );
            Err("reclaim_failed")
        }
    }
}

/// 在阻塞线程里执行一次删除，同一时刻只允许一个；已有一个在进行时返回 `runner_busy`。
///
/// 占用标记随删除线程释放，而不是随本 future：等待方被丢弃时删除仍在进行，不能提前放行下一个。
#[cfg(any(target_os = "linux", test))]
async fn run_exclusive_reclaim<F>(
    active_tasks: &Arc<ActiveTasks>,
    work: F,
) -> Result<Result<(), crate::safe_remove::RemoveError>, &'static str>
where
    F: FnOnce() -> Result<(), crate::safe_remove::RemoveError> + Send + 'static,
{
    if active_tasks
        .reclaiming
        .swap(true, std::sync::atomic::Ordering::AcqRel)
    {
        return Err("runner_busy");
    }
    let guard = ReclaimGuard(Arc::clone(active_tasks));
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        work()
    })
    .await
    .map_err(|_| "reclaim_failed")
}

/// broker 自己读取保留期（runner 单元与 Agent 共用同一份本机配置，解析规则也相同）。
#[cfg(any(target_os = "linux", test))]
fn deployment_retention_from_env() -> std::time::Duration {
    crate::storage_cleanup::deployment_retention_from(
        std::env::var("DEPLOY_GO_AGENT_DEPLOYMENT_RETENTION_SECONDS")
            .ok()
            .as_deref(),
    )
}

#[cfg(any(target_os = "linux", test))]
impl ActiveTasks {
    fn new(max: usize) -> Self {
        Self {
            max: max.max(1),
            ids: tokio::sync::Mutex::new(std::collections::BTreeSet::new()),
            reclaiming: std::sync::atomic::AtomicBool::new(false),
            deployment_retention: std::time::Duration::from_secs(
                crate::storage_cleanup::DEFAULT_DEPLOYMENT_RETENTION_SECONDS,
            ),
        }
    }

    fn with_deployment_retention(mut self, retention: std::time::Duration) -> Self {
        self.deployment_retention = retention;
        self
    }

    /// 启动一个 runner 前占用名额。已在集合内（重复启动）或名额用尽都返回 `runner_busy`。
    async fn try_acquire(&self, task_id: &str) -> Result<(), &'static str> {
        let mut ids = self.ids.lock().await;
        if ids.contains(task_id) || ids.len() >= self.max {
            return Err("runner_busy");
        }
        ids.insert(task_id.to_owned());
        Ok(())
    }

    /// 清理终态任务前的占位。串行（上限 1）时保持原行为：任何任务活动都拒绝；
    /// 并发时只拒绝目标任务自己仍活动的情况，且不占用启动名额，避免满载时清理饿死。
    async fn try_acquire_for_cleanup(&self, task_id: &str) -> Result<(), &'static str> {
        let mut ids = self.ids.lock().await;
        if (self.max == 1 && !ids.is_empty()) || ids.contains(task_id) {
            return Err("runner_busy");
        }
        ids.insert(task_id.to_owned());
        Ok(())
    }

    async fn contains(&self, task_id: &str) -> bool {
        self.ids.lock().await.contains(task_id)
    }

    async fn release(&self, task_id: &str) {
        self.ids.lock().await.remove(task_id);
    }

    async fn seed(&self, task_ids: impl IntoIterator<Item = String>) {
        self.ids.lock().await.extend(task_ids);
    }
}

/// 是否向控制面声明 `concurrent_deployments_v1`：只有 broker 明确报告上限大于 1 才声明。
/// `None`（broker 不可达、旧版本不认识该动作、响应无效）与 1 一样，都按“不支持并发”处理。
pub fn advertises_concurrent_deployments(broker_capacity: Option<u16>) -> bool {
    broker_capacity.is_some_and(|capacity| capacity > 1)
}

/// `RunnerServiceClient::reclaim_deployment` 的失败原因。
#[derive(Debug)]
pub enum ReclaimError {
    /// broker 不认识该动作（旧版本）或认为请求不合法。
    Unsupported,
    /// broker 正在删除另一个部署目录。
    Busy,
    /// broker 拒绝或删除失败，附带错误码。
    Rejected(String),
    /// 连接失败或超时。
    Transport(std::io::Error),
}

impl std::fmt::Display for ReclaimError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => formatter.write_str("invalid_request"),
            Self::Busy => formatter.write_str("runner_busy"),
            Self::Rejected(code) => formatter.write_str(code),
            Self::Transport(error) => write!(formatter, "{error}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RunnerServiceClient {
    socket_path: PathBuf,
}

impl RunnerServiceClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    pub async fn launch(&self, task_id: &str) -> std::io::Result<()> {
        let response = self.request(RequestAction::Launch, task_id, None).await?;
        accepted(response)
    }

    pub async fn cleanup(&self, task_id: &str) -> std::io::Result<()> {
        accepted(self.request(RequestAction::Cleanup, task_id, None).await?)
    }

    /// 请求 broker 删除一个超过保留期的部署工作目录，等它删完才返回。
    pub async fn reclaim_deployment(&self, deployment_id: &str) -> Result<(), ReclaimError> {
        let response = tokio::time::timeout(
            RECLAIM_DEADLINE + REQUEST_TIMEOUT,
            self.request_inner(RequestAction::ReclaimDeployment, deployment_id, None),
        )
        .await
        .map_err(|_| {
            ReclaimError::Transport(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "runner request timed out",
            ))
        })?
        .map_err(ReclaimError::Transport)?;
        if response.accepted {
            return Ok(());
        }
        Err(match response.error_code.as_deref() {
            Some("invalid_request") => ReclaimError::Unsupported,
            Some("runner_busy") => ReclaimError::Busy,
            code => ReclaimError::Rejected(code.unwrap_or("runner_launch_rejected").to_owned()),
        })
    }

    pub async fn cancel(&self, task_id: &str, grace: std::time::Duration) -> std::io::Result<()> {
        let grace_millis = grace.min(std::time::Duration::from_secs(30)).as_millis() as u64;
        let response = self
            .request(RequestAction::Cancel, task_id, Some(grace_millis))
            .await?;
        accepted(response)
    }

    pub async fn probe(&self) -> bool {
        matches!(
            self.request(RequestAction::Launch, "", None).await,
            Ok(LaunchResponse {
                version: PROTOCOL_VERSION,
                accepted: false,
                error_code: Some(code),
            }) if code == "invalid_request"
        )
    }

    /// 查询 broker 的并发上限。旧 broker 不认识 `capacity` 动作，会回一个 `LaunchResponse`（`invalid_request`），
    /// 无法解析为 `CapacityResponse`，此处返回 `None`；调用方把 `None` 与 1 都当作“不支持并发”。
    pub async fn probe_capacity(&self) -> Option<u16> {
        match self.request_capacity().await {
            Ok(CapacityResponse {
                version: PROTOCOL_VERSION,
                max_concurrent_tasks,
            }) if max_concurrent_tasks >= 1 => Some(max_concurrent_tasks),
            _ => None,
        }
    }

    pub async fn probe_version(&self) -> Option<String> {
        match self.request_version().await {
            Ok(VersionResponse {
                version: PROTOCOL_VERSION,
                package_version,
            }) if !package_version.is_empty() => Some(package_version),
            _ => None,
        }
    }

    async fn request(
        &self,
        action: RequestAction,
        task_id: &str,
        cancel_grace_millis: Option<u64>,
    ) -> std::io::Result<LaunchResponse> {
        let timeout = cancel_grace_millis
            .map(|millis| std::time::Duration::from_millis(millis) + REQUEST_TIMEOUT)
            .unwrap_or(REQUEST_TIMEOUT);
        tokio::time::timeout(
            timeout,
            self.request_inner(action, task_id, cancel_grace_millis),
        )
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "runner request timed out")
        })?
    }

    async fn request_inner(
        &self,
        action: RequestAction,
        task_id: &str,
        cancel_grace_millis: Option<u64>,
    ) -> std::io::Result<LaunchResponse> {
        let mut stream = UnixStream::connect(&self.socket_path).await?;
        write_frame(
            &mut stream,
            &LaunchRequest {
                version: PROTOCOL_VERSION,
                action,
                task_id: task_id.to_owned(),
                cancel_grace_millis,
            },
        )
        .await?;
        let response: LaunchResponse = read_frame(&mut stream).await?;
        if response.version != PROTOCOL_VERSION {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "runner protocol mismatch",
            ));
        }
        Ok(response)
    }

    async fn request_capacity(&self) -> std::io::Result<CapacityResponse> {
        tokio::time::timeout(REQUEST_TIMEOUT, async {
            let mut stream = UnixStream::connect(&self.socket_path).await?;
            write_frame(
                &mut stream,
                &LaunchRequest {
                    version: PROTOCOL_VERSION,
                    action: RequestAction::Capacity,
                    task_id: String::new(),
                    cancel_grace_millis: None,
                },
            )
            .await?;
            read_frame::<CapacityResponse>(&mut stream).await
        })
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "runner capacity probe timed out",
            )
        })?
    }

    async fn request_version(&self) -> std::io::Result<VersionResponse> {
        tokio::time::timeout(REQUEST_TIMEOUT, async {
            let mut stream = UnixStream::connect(&self.socket_path).await?;
            write_frame(
                &mut stream,
                &LaunchRequest {
                    version: PROTOCOL_VERSION,
                    action: RequestAction::Version,
                    task_id: String::new(),
                    cancel_grace_millis: None,
                },
            )
            .await?;
            let response: VersionResponse = read_frame(&mut stream).await?;
            if response.version != PROTOCOL_VERSION {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "runner protocol mismatch",
                ));
            }
            Ok(response)
        })
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "runner version probe timed out",
            )
        })?
    }
}

fn accepted(response: LaunchResponse) -> std::io::Result<()> {
    if response.accepted {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            response
                .error_code
                .unwrap_or_else(|| "runner_launch_rejected".to_owned()),
        ))
    }
}

#[cfg(target_os = "linux")]
pub async fn serve_from_env() -> anyhow::Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        anyhow::bail!("runner broker 必须以 root 运行");
    }
    let socket_path = required_absolute_env("DEPLOY_GO_RUNNER_SOCKET")?;
    let task_root = required_absolute_env("DEPLOY_GO_RUNNER_TASK_ROOT")?;
    let allowed_uid = required_id_env("DEPLOY_GO_RUNNER_ALLOWED_UID")?;
    let allowed_gid = required_id_env("DEPLOY_GO_RUNNER_ALLOWED_GID")?;
    let runner_uid = required_id_env("DEPLOY_GO_RUNNER_UID")?;
    let runner_gid = required_id_env("DEPLOY_GO_RUNNER_GID")?;
    ensure_runner_home(&runner_home_path(), runner_uid, runner_gid)?;
    serve(
        &socket_path,
        &task_root,
        allowed_uid,
        allowed_gid,
        runner_uid,
        runner_gid,
        max_concurrent_from_env()?,
    )
    .await
}

/// 本机是否开启同节点并发部署：`DEPLOY_GO_RUNNER_CONCURRENT`（`true` 或 `false`，默认 `false`）。
/// 开启后上限固定为协议常量 `MAX_CONCURRENT_DEPLOYMENTS_PER_NODE`（16），与控制面节点设置的最大值一致，
/// 因此控制面与 broker 的上限不会不匹配；关闭时为 1（进程级全局串行，现状）。
/// 配置了无法识别的值时拒绝启动（fail-closed），不会悄悄选择某个并发数。
#[cfg(target_os = "linux")]
fn max_concurrent_from_env() -> anyhow::Result<usize> {
    parse_concurrent_setting(std::env::var("DEPLOY_GO_RUNNER_CONCURRENT").ok().as_deref())
}

#[cfg(any(target_os = "linux", test))]
fn parse_concurrent_setting(value: Option<&str>) -> anyhow::Result<usize> {
    match value {
        None | Some("false") => Ok(1),
        Some("true") => Ok(usize::from(
            deploy_go_agent_protocol::MAX_CONCURRENT_DEPLOYMENTS_PER_NODE,
        )),
        Some(_) => anyhow::bail!("DEPLOY_GO_RUNNER_CONCURRENT 只接受 true 或 false"),
    }
}

#[cfg(unix)]
pub async fn run_cancel_from_args() -> anyhow::Result<()> {
    use anyhow::{Context, ensure};

    ensure!(
        unsafe { libc::geteuid() } != 0,
        "runner-cancel 不得以 root 运行"
    );
    let mut args = std::env::args_os().skip(2);
    let task_dir = PathBuf::from(args.next().context("runner-cancel 缺少任务目录")?);
    let grace_millis: u64 = args
        .next()
        .context("runner-cancel 缺少宽限时间")?
        .into_string()
        .map_err(|_| anyhow::anyhow!("runner-cancel 宽限时间无效"))?
        .parse()
        .context("runner-cancel 宽限时间无效")?;
    ensure!(args.next().is_none(), "runner-cancel 参数过多");
    ensure!(grace_millis <= 30_000, "runner-cancel 宽限时间过长");

    cancel_as_runner(&task_dir, grace_millis).await
}

#[cfg(unix)]
async fn cancel_as_runner(task_dir: &std::path::Path, grace_millis: u64) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let file = options
        .open(task_dir.join("process.json"))
        .context("读取任务进程身份失败")?;
    let metadata = file.metadata().context("读取任务进程元数据失败")?;
    let current_uid = unsafe { libc::geteuid() };
    ensure!(
        metadata.is_file()
            && metadata.uid() == current_uid
            && metadata.nlink() == 1
            && metadata.mode() & 0o007 == 0,
        "任务进程身份文件不可信"
    );
    let identity: crate::runner::ProcessIdentity =
        serde_json::from_reader(file.take(4097)).context("解析任务进程身份失败")?;
    let expected_start = identity.start_time.context("任务进程缺少启动时间")?;
    ensure!(
        crate::journal::process_start_time(identity.pid).ok() == Some(expected_start),
        "任务进程身份不匹配"
    );
    let raw_pid = i32::try_from(identity.pid).context("任务 PID 无效")?;
    let group = Pid::from_raw(-raw_pid);
    kill(group, Signal::SIGTERM).context("发送 SIGTERM 失败")?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(grace_millis);
    while crate::journal::process_start_time(identity.pid).ok() == Some(expected_start)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    if crate::journal::process_start_time(identity.pid).ok() == Some(expected_start) {
        kill(group, Signal::SIGKILL).context("发送 SIGKILL 失败")?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub async fn run_cancel_from_args() -> anyhow::Result<()> {
    anyhow::bail!("runner-cancel 仅支持 Unix")
}

#[cfg(not(target_os = "linux"))]
pub async fn serve_from_env() -> anyhow::Result<()> {
    anyhow::bail!("runner broker 仅支持 Linux")
}

#[cfg(any(target_os = "linux", test))]
async fn serve(
    socket_path: &Path,
    task_root: &Path,
    allowed_uid: u32,
    allowed_gid: u32,
    runner_uid: u32,
    runner_gid: u32,
    max_concurrent: usize,
) -> anyhow::Result<()> {
    let parent = socket_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("runner socket 缺少父目录"))?;
    std::fs::create_dir_all(parent)?;
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path)?;
    let recovered = recover_active_tasks(task_root, allowed_uid, runner_uid, runner_gid)?;
    // 重启后恢复所有可信的活动 runner；数量超过本机上限说明状态不可信，fail-closed 拒绝启动。
    if recovered.len() > max_concurrent {
        anyhow::bail!(
            "检测到 {} 个活动 runner，超过本机并发上限 {max_concurrent}，拒绝启动 broker",
            recovered.len()
        );
    }
    let active_tasks = Arc::new(
        ActiveTasks::new(max_concurrent).with_deployment_retention(deployment_retention_from_env()),
    );
    active_tasks
        .seed(recovered.iter().map(|(task_id, _, _)| task_id.clone()))
        .await;
    tracing::info!(
        diagnostic_event = "runner_broker_capacity",
        max_concurrent_tasks = active_tasks.max
    );
    for (task_id, pid, start_time) in recovered {
        tracing::info!(
            diagnostic_event = "runner_task_recovered",
            task_id = task_id.as_str()
        );
        let recovered_tasks = Arc::clone(&active_tasks);
        let recovered_root = task_root.to_owned();
        let recovered_dir = task_root.join(&task_id);
        tokio::spawn(async move {
            while crate::journal::process_start_time(pid).ok() == Some(start_time) {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            revoke_and_clear_task(
                &recovered_tasks,
                &task_id,
                &recovered_root,
                &recovered_dir,
                allowed_uid,
                runner_gid,
            )
            .await;
        });
    }
    #[cfg(unix)]
    {
        std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o660))?;
        let path = std::ffi::CString::new(socket_path.as_os_str().as_encoded_bytes())?;
        if unsafe { libc::chown(path.as_ptr(), u32::MAX, allowed_gid) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    loop {
        let (mut stream, _) = listener.accept().await?;
        let task_root = task_root.to_owned();
        let active_tasks = Arc::clone(&active_tasks);
        tokio::spawn(async move {
            let reply = match authorize_peer(&stream, allowed_uid, allowed_gid) {
                Ok(()) => {
                    handle_request(
                        &mut stream,
                        &task_root,
                        allowed_uid,
                        runner_uid,
                        runner_gid,
                        active_tasks,
                    )
                    .await
                }
                Err(_) => Err("unauthorized_peer"),
            };
            write_reply(&mut stream, reply).await;
        });
    }
}

#[cfg(any(target_os = "linux", test))]
async fn write_reply(stream: &mut UnixStream, reply: Result<RunnerReply, &'static str>) {
    match reply {
        Ok(RunnerReply::Launch(response)) => {
            let _ = write_frame(stream, &response).await;
        }
        Ok(RunnerReply::Version(response)) => {
            let _ = write_frame(stream, &response).await;
        }
        Ok(RunnerReply::Capacity(response)) => {
            let _ = write_frame(stream, &response).await;
        }
        Err(code) => {
            let response = LaunchResponse {
                version: PROTOCOL_VERSION,
                accepted: false,
                error_code: Some(code.to_owned()),
            };
            let _ = write_frame(stream, &response).await;
        }
    }
}

#[cfg(any(target_os = "linux", test))]
async fn handle_request(
    stream: &mut UnixStream,
    task_root: &Path,
    allowed_uid: u32,
    runner_uid: u32,
    runner_gid: u32,
    active_tasks: Arc<ActiveTasks>,
) -> Result<RunnerReply, &'static str> {
    let request: LaunchRequest = read_frame(stream).await.map_err(|_| "invalid_request")?;
    if matches!(request.action, RequestAction::Version) {
        if request.version != PROTOCOL_VERSION
            || !request.task_id.is_empty()
            || request.cancel_grace_millis.is_some()
        {
            return Err("invalid_request");
        }
        return Ok(RunnerReply::Version(VersionResponse {
            version: PROTOCOL_VERSION,
            package_version: env!("CARGO_PKG_VERSION").to_owned(),
        }));
    }
    if matches!(request.action, RequestAction::Capacity) {
        if request.version != PROTOCOL_VERSION
            || !request.task_id.is_empty()
            || request.cancel_grace_millis.is_some()
        {
            return Err("invalid_request");
        }
        return Ok(RunnerReply::Capacity(CapacityResponse {
            version: PROTOCOL_VERSION,
            max_concurrent_tasks: u16::try_from(active_tasks.max).unwrap_or(1),
        }));
    }
    if matches!(request.action, RequestAction::ReclaimDeployment) {
        // `task_id` 在这里是部署目录名：与任务标识同一套字符集，不含路径分隔符与 `.`。
        if request.version != PROTOCOL_VERSION
            || !valid_task_id(&request.task_id)
            || request.cancel_grace_millis.is_some()
        {
            return Err("invalid_request");
        }
        let data_dir = task_root.parent().ok_or("invalid_request")?.to_owned();
        reclaim_deployment(
            &active_tasks,
            data_dir,
            request.task_id,
            active_tasks.deployment_retention,
            RECLAIM_DEADLINE,
        )
        .await?;
        return Ok(RunnerReply::Launch(LaunchResponse {
            version: PROTOCOL_VERSION,
            accepted: true,
            error_code: None,
        }));
    }
    if request.version != PROTOCOL_VERSION || !valid_task_id(&request.task_id) {
        return Err("invalid_request");
    }
    tracing::info!(
        diagnostic_event = "runner_request_accepted",
        task_id = request.task_id.as_str()
    );
    if matches!(request.action, RequestAction::Cleanup) {
        if request.cancel_grace_millis.is_some() {
            return Err("invalid_request");
        }
        // 与启动共享门禁；仅接收任务身份，路径和终态从受管文件推导。
        // 串行（上限 1）时任何任务活动都拒绝；并发时只拒绝目标任务自己仍活动的情况。
        active_tasks
            .try_acquire_for_cleanup(&request.task_id)
            .await?;
        let outcome = async {
            let task_dir = task_root.join(&request.task_id);
            read_owned_cleanup_spec(
                task_root,
                &task_dir,
                &task_dir.join("runner-spec.json"),
                allowed_uid,
                runner_gid,
            )?;
            let data_dir = task_root.parent().ok_or("invalid_request")?;
            let journal = crate::journal::JournalStore::new(task_root.to_owned())
                .load(&request.task_id)
                .map_err(|_| "journal_invalid")?;
            if matches!(
                journal.state,
                crate::journal::JournalState::Accepted | crate::journal::JournalState::Running
            ) || journal.pid.is_some()
                || journal.transfer_phase.is_some()
                || journal.result_sequence.is_none()
            {
                return Err("cleanup_task_not_terminal");
            }
            // 这里有意同步删除：清理的占位与启动名额共用一个集合，broker 是单线程运行时，
            // 同步执行期间别的请求只是排队；挪到阻塞线程后，同时到达的启动会看到占位而被拒绝。
            crate::storage_cleanup::cleanup_executor_terminal_sources(
                &task_dir, &journal, data_dir,
            );
            Ok(RunnerReply::Launch(LaunchResponse {
                version: PROTOCOL_VERSION,
                accepted: true,
                error_code: None,
            }))
        }
        .await;
        // 无论成功还是任一提前返回，都必须释放占位，否则会泄漏名额。
        active_tasks.release(&request.task_id).await;
        return outcome;
    }
    if matches!(request.action, RequestAction::Cancel) {
        let grace = request.cancel_grace_millis.ok_or("invalid_request")?;
        if grace > 30_000 {
            return Err("invalid_request");
        }
        if !active_tasks.contains(&request.task_id).await {
            return Err("runner_task_not_active");
        }
        let task_dir = task_root.join(&request.task_id);
        validate_task_dir(
            task_root,
            &task_dir,
            allowed_uid,
            runner_gid,
            ACTIVE_TASK_MODE,
        )?;
        let executable = runner_executable()?;
        let mut command = Command::new(executable);
        command
            .arg("runner-cancel")
            .arg(&task_dir)
            .arg(grace.to_string())
            .env_clear()
            .env(
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            )
            .env("LANG", "C.UTF-8")
            .env("HOME", runner_home_path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        set_runner_identity(&mut command, runner_uid, runner_gid);
        return match command.status().await {
            Ok(status) if status.success() => Ok(RunnerReply::Launch(LaunchResponse {
                version: PROTOCOL_VERSION,
                accepted: true,
                error_code: None,
            })),
            _ => Err("runner_cancel_failed"),
        };
    }
    if request.cancel_grace_millis.is_some() {
        return Err("invalid_request");
    }
    let task_dir = task_root.join(&request.task_id);
    let spec_path = task_dir.join("runner-spec.json");
    let spec = read_owned_spec(task_root, &task_dir, &spec_path, allowed_uid, runner_gid)?;
    let executable = runner_executable()?;
    active_tasks.try_acquire(&request.task_id).await?;
    let spec = match prepare_runner_credential(&spec, &task_dir, runner_uid, runner_gid) {
        Ok(spec) => spec,
        Err(code) => {
            clear_active_task(&active_tasks, &request.task_id).await;
            return Err(code);
        }
    };
    if set_task_mode(
        task_root,
        &task_dir,
        allowed_uid,
        runner_gid,
        INACTIVE_TASK_MODE,
        ACTIVE_TASK_MODE,
    )
    .is_err()
    {
        let _ = std::fs::remove_file(task_dir.join("runner-git-key"));
        clear_active_task(&active_tasks, &request.task_id).await;
        return Err("task_permission_failed");
    }
    let launch_marker = task_dir.join("runner-launch.lock");
    let mut marker_options = std::fs::OpenOptions::new();
    marker_options.write(true).create_new(true);
    #[cfg(unix)]
    marker_options.mode(0o640);
    let marker = match marker_options.open(&launch_marker) {
        Ok(marker) => marker,
        Err(_) => {
            let _ = std::fs::remove_file(task_dir.join("runner-git-key"));
            revoke_and_clear_task(
                &active_tasks,
                &request.task_id,
                task_root,
                &task_dir,
                allowed_uid,
                runner_gid,
            )
            .await;
            return Err("runner_already_launched");
        }
    };
    drop(marker);
    let mut command = Command::new(executable);
    command
        .arg("runner-stdin")
        .arg(&task_dir)
        .env_clear()
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .env("LANG", "C.UTF-8")
        .env("HOME", runner_home_path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(false);
    set_runner_identity(&mut command, runner_uid, runner_gid);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => {
            let _ = std::fs::remove_file(&launch_marker);
            let _ = std::fs::remove_file(task_dir.join("runner-git-key"));
            revoke_and_clear_task(
                &active_tasks,
                &request.task_id,
                task_root,
                &task_dir,
                allowed_uid,
                runner_gid,
            )
            .await;
            return Err("runner_spawn_failed");
        }
    };
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill().await;
        let _ = std::fs::remove_file(&launch_marker);
        let _ = std::fs::remove_file(task_dir.join("runner-git-key"));
        revoke_and_clear_task(
            &active_tasks,
            &request.task_id,
            task_root,
            &task_dir,
            allowed_uid,
            runner_gid,
        )
        .await;
        return Err("runner_spawn_failed");
    };
    if stdin.write_all(&spec).await.is_err() || stdin.shutdown().await.is_err() {
        let _ = child.kill().await;
        let _ = std::fs::remove_file(launch_marker);
        let _ = std::fs::remove_file(task_dir.join("runner-git-key"));
        revoke_and_clear_task(
            &active_tasks,
            &request.task_id,
            task_root,
            &task_dir,
            allowed_uid,
            runner_gid,
        )
        .await;
        return Err("runner_spawn_failed");
    }
    let process_identity = task_dir.join("process.json");
    let task_id = request.task_id;
    let task_root = task_root.to_owned();
    tokio::spawn(async move {
        let _ = child.wait().await;
        if !process_identity.is_file() {
            let _ = std::fs::remove_file(launch_marker);
        }
        revoke_and_clear_task(
            &active_tasks,
            &task_id,
            &task_root,
            &task_dir,
            allowed_uid,
            runner_gid,
        )
        .await;
    });
    Ok(RunnerReply::Launch(LaunchResponse {
        version: PROTOCOL_VERSION,
        accepted: true,
        error_code: None,
    }))
}

#[cfg(any(target_os = "linux", test))]
async fn clear_active_task(active_tasks: &ActiveTasks, task_id: &str) {
    active_tasks.release(task_id).await;
}

#[cfg(any(target_os = "linux", test))]
async fn revoke_and_clear_task(
    active_tasks: &ActiveTasks,
    task_id: &str,
    task_root: &Path,
    task_dir: &Path,
    allowed_uid: u32,
    shared_gid: u32,
) {
    if revoke_task_access(task_root, task_dir, allowed_uid, shared_gid).is_ok() {
        clear_active_task(active_tasks, task_id).await;
    }
}

#[cfg(any(target_os = "linux", test))]
fn recover_active_tasks(
    task_root: &Path,
    allowed_uid: u32,
    runner_uid: u32,
    runner_gid: u32,
) -> anyhow::Result<Vec<(String, u32, u64)>> {
    let mut recovered = Vec::new();
    for entry in std::fs::read_dir(task_root)? {
        let entry = entry?;
        let Some(task_id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !valid_task_id(&task_id) {
            continue;
        }
        let task_dir = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&task_dir) else {
            continue;
        };
        let mode = metadata.mode() & 0o7777;
        if mode == INACTIVE_TASK_MODE {
            continue;
        }
        if mode == 0o2770
            && metadata.uid() == allowed_uid
            && metadata.gid() == runner_gid
            && crate::log_delivery::is_uninitialized_task(&task_dir)?
        {
            continue;
        }
        validate_task_dir(
            task_root,
            &task_dir,
            allowed_uid,
            runner_gid,
            ACTIVE_TASK_MODE,
        )
        .map_err(|code| anyhow::anyhow!("活动任务目录不可信：{task_id} ({code})"))?;
        let identity_path = task_dir.join("process.json");
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let file = options
            .open(identity_path)
            .map_err(|_| anyhow::anyhow!("活动任务进程身份缺失：{task_id}"))?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != runner_uid
            || metadata.nlink() != 1
            || metadata.mode() & 0o007 != 0
        {
            anyhow::bail!("活动任务进程身份不可信：{task_id}");
        }
        let identity =
            serde_json::from_reader::<_, crate::runner::ProcessIdentity>(file.take(4097))
                .map_err(|_| anyhow::anyhow!("活动任务进程身份无效：{task_id}"))?;
        let start_time = identity
            .start_time
            .ok_or_else(|| anyhow::anyhow!("活动任务进程缺少启动时间：{task_id}"))?;
        if crate::journal::process_start_time(identity.pid).ok() != Some(start_time)
            || process_uid(identity.pid) != Some(runner_uid)
        {
            revoke_task_access(task_root, &task_dir, allowed_uid, runner_gid)
                .map_err(|_| anyhow::anyhow!("陈旧 runner 目录权限恢复失败：{task_id}"))?;
            continue;
        }
        recovered.push((task_id, identity.pid, start_time));
    }
    Ok(recovered)
}

#[cfg(any(target_os = "linux", test))]
fn process_uid(pid: u32) -> Option<u32> {
    std::fs::metadata(format!("/proc/{pid}"))
        .ok()
        .map(|metadata| metadata.uid())
}

#[cfg(any(target_os = "linux", test))]
fn set_runner_identity(command: &mut Command, runner_uid: u32, runner_gid: u32) {
    unsafe {
        command.pre_exec(move || {
            libc::umask(0o027);
            if (libc::geteuid() == 0 && libc::setgroups(0, std::ptr::null()) != 0)
                || libc::setgid(runner_gid) != 0
                || libc::setuid(runner_uid) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// 仅单元测试使用：单元测试里 `current_exe()` 是测试二进制本身，它把 `runner-stdin <dir>` 当作
/// 测试过滤器、跑完就退出且不读 stdin，父进程写 spec 时会随机遇到 BrokenPipe（Linux 容器里约 1/3 概率）。
/// 测试可以在此注入一个真正会读完 stdin 的 runner。生产构建不含这段代码。
#[cfg(test)]
static TEST_RUNNER_EXECUTABLE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(any(target_os = "linux", test))]
fn runner_executable() -> Result<PathBuf, &'static str> {
    #[cfg(test)]
    if let Some(path) = TEST_RUNNER_EXECUTABLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    {
        return Ok(path);
    }
    let current = std::env::current_exe().map_err(|_| "runner_unavailable")?;
    resolve_runner_executable(current)
}

#[cfg(any(target_os = "linux", test))]
fn runner_home_path() -> PathBuf {
    std::env::var_os("DEPLOY_GO_RUNNER_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| PathBuf::from(DEFAULT_RUNNER_HOME))
}

#[cfg(target_os = "linux")]
fn ensure_runner_home(path: &Path, runner_uid: u32, runner_gid: u32) -> anyhow::Result<()> {
    use std::ffi::CString;
    use std::os::unix::fs::PermissionsExt;

    if path.is_symlink() {
        anyhow::bail!("runner home 不能是符号链接: {}", path.display());
    }
    std::fs::create_dir_all(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    let path_c = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| anyhow::anyhow!("runner home 路径无效"))?;
    if unsafe { libc::chown(path_c.as_ptr(), runner_uid, runner_gid) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn resolve_runner_executable(current: PathBuf) -> Result<PathBuf, &'static str> {
    if current.exists() {
        return Ok(current);
    }
    let Some(stripped) = current
        .to_str()
        .and_then(|value| value.strip_suffix(" (deleted)"))
    else {
        return Err("runner_unavailable");
    };
    let fallback = PathBuf::from(stripped);
    if fallback.exists() {
        Ok(fallback)
    } else {
        Err("runner_unavailable")
    }
}

#[cfg(any(target_os = "linux", test))]
fn read_owned_spec(
    task_root: &Path,
    task_dir: &Path,
    spec_path: &Path,
    allowed_uid: u32,
    shared_gid: u32,
) -> Result<Vec<u8>, &'static str> {
    let bytes = read_owned_cleanup_spec(task_root, task_dir, spec_path, allowed_uid, shared_gid)?;
    let spec =
        serde_json::from_slice::<crate::runner::RunnerSpec>(&bytes).map_err(|_| "spec_invalid")?;
    validate_task_secret_references(&spec, task_dir, allowed_uid, shared_gid)?;
    Ok(bytes)
}

#[cfg(any(target_os = "linux", test))]
fn read_owned_cleanup_spec(
    task_root: &Path,
    task_dir: &Path,
    spec_path: &Path,
    allowed_uid: u32,
    shared_gid: u32,
) -> Result<Vec<u8>, &'static str> {
    validate_task_dir(
        task_root,
        task_dir,
        allowed_uid,
        shared_gid,
        INACTIVE_TASK_MODE,
    )?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let file = options.open(spec_path).map_err(|_| "spec_invalid")?;
    let metadata = file.metadata().map_err(|_| "spec_invalid")?;
    if !metadata.is_file() {
        return Err("spec_invalid");
    }
    #[cfg(unix)]
    if metadata.uid() != allowed_uid || metadata.nlink() != 1 || metadata.mode() & 0o007 != 0 {
        return Err("spec_invalid");
    }
    let mut bytes = Vec::new();
    file.take(64 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "spec_invalid")?;
    if bytes.len() > 64 * 1024 {
        return Err("spec_invalid");
    }
    serde_json::from_slice::<crate::runner::RunnerSpec>(&bytes).map_err(|_| "spec_invalid")?;
    Ok(bytes)
}

#[cfg(any(target_os = "linux", test))]
fn validate_task_secret_references(
    spec: &crate::runner::RunnerSpec,
    task_dir: &Path,
    allowed_uid: u32,
    shared_gid: u32,
) -> Result<(), &'static str> {
    if let Some(directory) = &spec.environment_directory {
        if directory != &task_dir.join("env") {
            return Err("spec_secret_path_invalid");
        }
        validate_shared_path(directory, allowed_uid, shared_gid, true)?;
    }
    for (_, path) in &spec.environment_file_references {
        if path.parent() != Some(task_dir.join("refs").as_path()) {
            return Err("spec_secret_path_invalid");
        }
        validate_shared_path(path, allowed_uid, shared_gid, false)?;
    }
    if let Some(path) = spec
        .two_stage
        .as_ref()
        .and_then(|two_stage| two_stage.credential_file.as_ref())
    {
        if path != &task_dir.join("git-key") {
            return Err("spec_secret_path_invalid");
        }
        validate_private_path(path, allowed_uid, shared_gid)?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn validate_private_path(
    path: &Path,
    allowed_uid: u32,
    shared_gid: u32,
) -> Result<(), &'static str> {
    let metadata = std::fs::symlink_metadata(path).map_err(|_| "spec_secret_path_invalid")?;
    if metadata.file_type().is_symlink()
        || metadata.uid() != allowed_uid
        || metadata.gid() != shared_gid
        || metadata.mode() & 0o077 != 0
        || !metadata.is_file()
        || metadata.nlink() != 1
    {
        return Err("spec_secret_path_invalid");
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn prepare_runner_credential(
    spec_bytes: &[u8],
    task_dir: &Path,
    runner_uid: u32,
    runner_gid: u32,
) -> Result<Vec<u8>, &'static str> {
    let mut spec: crate::runner::RunnerSpec =
        serde_json::from_slice(spec_bytes).map_err(|_| "runner_spec_invalid")?;
    let Some(source) = spec
        .two_stage
        .as_ref()
        .and_then(|two_stage| two_stage.credential_file.as_ref())
        .cloned()
    else {
        return Ok(spec_bytes.to_vec());
    };
    if source != task_dir.join("git-key") {
        return Err("spec_secret_path_invalid");
    }
    let target = task_dir.join("runner-git-key");
    let _ = std::fs::remove_file(&target);
    let mut input_options = std::fs::OpenOptions::new();
    input_options.read(true);
    #[cfg(unix)]
    input_options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let input = input_options
        .open(&source)
        .map_err(|_| "runner_credential_failed")?;
    let input_metadata = input.metadata().map_err(|_| "runner_credential_failed")?;
    #[cfg(unix)]
    if !input_metadata.is_file()
        || input_metadata.nlink() != 1
        || input_metadata.mode() & 0o077 != 0
        || input_metadata.len() > 1024 * 1024
    {
        return Err("runner_credential_failed");
    }
    #[cfg(not(unix))]
    if !input_metadata.is_file() || input_metadata.len() > 1024 * 1024 {
        return Err("runner_credential_failed");
    }
    let mut output_options = std::fs::OpenOptions::new();
    output_options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        output_options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut output = output_options
        .open(&target)
        .map_err(|_| "runner_credential_failed")?;
    std::io::copy(&mut input.take(1024 * 1024 + 1), &mut output)
        .map_err(|_| "runner_credential_failed")?;
    let output_metadata = output.metadata().map_err(|_| "runner_credential_failed")?;
    if output_metadata.len() > 1024 * 1024 {
        let _ = std::fs::remove_file(&target);
        return Err("runner_credential_failed");
    }
    output.sync_all().map_err(|_| "runner_credential_failed")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if output_metadata.uid() != runner_uid || output_metadata.gid() != runner_gid {
            let path = std::ffi::CString::new(target.as_os_str().as_encoded_bytes())
                .map_err(|_| "runner_credential_failed")?;
            if unsafe { libc::chown(path.as_ptr(), runner_uid, runner_gid) } != 0 {
                let _ = std::fs::remove_file(&target);
                return Err("runner_credential_failed");
            }
        }
    }
    if let Some(two_stage) = spec.two_stage.as_mut() {
        two_stage.credential_file = Some(target);
    }
    serde_json::to_vec(&spec).map_err(|_| "runner_credential_failed")
}

#[cfg(any(target_os = "linux", test))]
fn validate_shared_path(
    path: &Path,
    allowed_uid: u32,
    shared_gid: u32,
    directory: bool,
) -> Result<(), &'static str> {
    let metadata = std::fs::symlink_metadata(path).map_err(|_| "spec_secret_path_invalid")?;
    if metadata.file_type().is_symlink()
        || metadata.uid() != allowed_uid
        || metadata.gid() != shared_gid
        || metadata.mode() & 0o007 != 0
        || (directory && !metadata.is_dir())
        || (!directory && (!metadata.is_file() || metadata.nlink() != 1))
    {
        return Err("spec_secret_path_invalid");
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn validate_task_dir(
    task_root: &Path,
    task_dir: &Path,
    allowed_uid: u32,
    shared_gid: u32,
    expected_mode: u32,
) -> Result<(), &'static str> {
    let root = std::fs::canonicalize(task_root).map_err(|_| "task_root_invalid")?;
    let task_metadata = std::fs::symlink_metadata(task_dir).map_err(|_| "task_invalid")?;
    if task_metadata.file_type().is_symlink() || !task_metadata.is_dir() {
        return Err("task_invalid");
    }
    #[cfg(unix)]
    if task_metadata.uid() != allowed_uid
        || task_metadata.gid() != shared_gid
        || task_metadata.mode() & 0o7777 != expected_mode
    {
        return Err("task_invalid");
    }
    let canonical_task = std::fs::canonicalize(task_dir).map_err(|_| "task_invalid")?;
    if canonical_task.parent() != Some(root.as_path()) {
        return Err("task_invalid");
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn set_task_mode(
    task_root: &Path,
    task_dir: &Path,
    allowed_uid: u32,
    shared_gid: u32,
    current_mode: u32,
    new_mode: u32,
) -> Result<(), &'static str> {
    validate_task_dir(task_root, task_dir, allowed_uid, shared_gid, current_mode)?;
    std::fs::set_permissions(task_dir, std::fs::Permissions::from_mode(new_mode))
        .map_err(|_| "task_permission_failed")
}

#[cfg(any(target_os = "linux", test))]
fn revoke_task_access(
    task_root: &Path,
    task_dir: &Path,
    allowed_uid: u32,
    shared_gid: u32,
) -> Result<(), &'static str> {
    set_task_mode(
        task_root,
        task_dir,
        allowed_uid,
        shared_gid,
        ACTIVE_TASK_MODE,
        INACTIVE_TASK_MODE,
    )
}

#[cfg(target_os = "linux")]
fn authorize_peer(stream: &UnixStream, allowed_uid: u32, allowed_gid: u32) -> std::io::Result<()> {
    let credentials = stream.peer_cred()?;
    if credentials.uid() == allowed_uid && credentials.gid() == allowed_gid {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "unauthorized runner peer",
        ))
    }
}

#[cfg(all(not(target_os = "linux"), test))]
fn authorize_peer(
    _stream: &UnixStream,
    _allowed_uid: u32,
    _allowed_gid: u32,
) -> std::io::Result<()> {
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn valid_task_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[cfg(target_os = "linux")]
fn required_absolute_env(name: &str) -> anyhow::Result<PathBuf> {
    let value = std::env::var_os(name).ok_or_else(|| anyhow::anyhow!("缺少 {name}"))?;
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        anyhow::bail!("{name} 必须是绝对路径");
    }
    Ok(path)
}

#[cfg(target_os = "linux")]
fn required_id_env(name: &str) -> anyhow::Result<u32> {
    std::env::var(name)
        .map_err(anyhow::Error::from)?
        .parse()
        .map_err(anyhow::Error::from)
}

async fn write_frame<T: Serialize>(stream: &mut UnixStream, value: &T) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    if bytes.is_empty() || bytes.len() > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "runner frame too large",
        ));
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await
}

async fn read_frame<T: for<'de> Deserialize<'de>>(stream: &mut UnixStream) -> std::io::Result<T> {
    let length = stream.read_u32().await? as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid runner frame",
        ));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(std::io::Error::other)
}

/// 供本 crate 其他模块的测试使用的 broker 替身。
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// 在临时套接字上用真实的请求处理逻辑提供服务（不校验对端身份，任务相关身份取当前用户）。
    pub(crate) fn spawn_broker(socket: &Path, task_root: PathBuf) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(socket).unwrap();
        let active_tasks = Arc::new(ActiveTasks::new(1));
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let reply = handle_request(
                    &mut stream,
                    &task_root,
                    uid,
                    uid,
                    gid,
                    Arc::clone(&active_tasks),
                )
                .await;
                write_reply(&mut stream, reply).await;
            }
        })
    }

    /// 对任何请求都回同一个错误码并计数：模拟旧版本（`invalid_request`）或正忙（`runner_busy`）的 broker。
    pub(crate) fn spawn_rejecting_broker(
        socket: &Path,
        code: &'static str,
        requests: Arc<std::sync::atomic::AtomicUsize>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let length = stream.read_u32().await.unwrap() as usize;
                let mut bytes = vec![0; length];
                stream.read_exact(&mut bytes).await.unwrap();
                requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                write_reply(&mut stream, Err(code)).await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_is_advertised_only_when_the_broker_reports_more_than_one() {
        assert!(!advertises_concurrent_deployments(None));
        assert!(!advertises_concurrent_deployments(Some(0)));
        assert!(!advertises_concurrent_deployments(Some(1)));
        assert!(advertises_concurrent_deployments(Some(2)));
        assert!(advertises_concurrent_deployments(Some(16)));
    }

    #[test]
    fn concurrency_setting_accepts_only_true_or_false_and_fails_closed() {
        assert_eq!(parse_concurrent_setting(None).unwrap(), 1);
        assert_eq!(parse_concurrent_setting(Some("false")).unwrap(), 1);
        assert_eq!(
            parse_concurrent_setting(Some("true")).unwrap(),
            usize::from(deploy_go_agent_protocol::MAX_CONCURRENT_DEPLOYMENTS_PER_NODE)
        );
        // 任何其他值（含大小写变体、数字、空串）都拒绝，不会悄悄选择某个并发数。
        for invalid in ["TRUE", "True", "1", "0", "yes", "on", "", " true", "16"] {
            assert!(
                parse_concurrent_setting(Some(invalid)).is_err(),
                "{invalid:?}"
            );
        }
    }

    #[tokio::test]
    async fn active_tasks_enforce_the_limit_and_reject_duplicates() {
        let tasks = ActiveTasks::new(2);
        tasks.try_acquire("task_a").await.unwrap();
        // 同一任务重复启动被拒绝，不占用第二个名额。
        assert_eq!(tasks.try_acquire("task_a").await, Err("runner_busy"));
        tasks.try_acquire("task_b").await.unwrap();
        assert_eq!(tasks.try_acquire("task_c").await, Err("runner_busy"));
        assert!(tasks.contains("task_a").await && tasks.contains("task_b").await);
        assert!(!tasks.contains("task_c").await);
        // 释放一个后可以补上；释放未持有的任务不影响其他任务。
        tasks.release("task_a").await;
        tasks.release("task_unknown").await;
        assert!(!tasks.contains("task_a").await && tasks.contains("task_b").await);
        tasks.try_acquire("task_c").await.unwrap();
        assert_eq!(tasks.try_acquire("task_d").await, Err("runner_busy"));
        // 上限至少为 1，0 不会让 broker 永久拒绝全部任务。
        let floor = ActiveTasks::new(0);
        floor.try_acquire("task_only").await.unwrap();
        assert_eq!(floor.try_acquire("task_next").await, Err("runner_busy"));
    }

    #[tokio::test]
    async fn serial_limit_keeps_the_original_cleanup_gate() {
        // 上限 1（默认）：清理与启动互斥，任何任务活动时清理都被拒绝，且清理期间不能启动新任务。
        let serial = ActiveTasks::new(1);
        serial.try_acquire("task_running").await.unwrap();
        assert_eq!(
            serial.try_acquire_for_cleanup("task_done").await,
            Err("runner_busy")
        );
        serial.release("task_running").await;
        serial.try_acquire_for_cleanup("task_done").await.unwrap();
        assert_eq!(serial.try_acquire("task_next").await, Err("runner_busy"));
        serial.release("task_done").await;
        serial.try_acquire("task_next").await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_cleanup_only_blocks_its_own_task_and_does_not_leak_slots() {
        let tasks = ActiveTasks::new(3);
        tasks.try_acquire("task_a").await.unwrap();
        tasks.try_acquire("task_b").await.unwrap();
        // 别的任务活动时，清理一个已终态的任务不被拒绝。
        tasks.try_acquire_for_cleanup("task_done").await.unwrap();
        // 目标任务自己仍活动（或正在清理）时才被拒绝。
        assert_eq!(
            tasks.try_acquire_for_cleanup("task_a").await,
            Err("runner_busy")
        );
        assert_eq!(
            tasks.try_acquire_for_cleanup("task_done").await,
            Err("runner_busy")
        );
        // 清理结束必须释放占位，否则名额会泄漏。
        tasks.release("task_done").await;
        tasks.try_acquire("task_c").await.unwrap();
        for id in ["task_a", "task_b", "task_c"] {
            tasks.release(id).await;
        }
        for _ in 0..5 {
            tasks.try_acquire_for_cleanup("task_loop").await.unwrap();
            tasks.release("task_loop").await;
        }
        tasks.try_acquire("task_final").await.unwrap();
    }

    fn deployment_fixture(data: &Path, name: &str, modified_secs_ago: Option<u64>) -> PathBuf {
        let root = data.join("apps").join("deployments").join(name);
        std::fs::create_dir_all(root.join("checkout")).unwrap();
        std::fs::write(root.join("checkout").join("Makefile"), "build:\n").unwrap();
        if let Some(ago) = modified_secs_ago {
            let modified = std::time::SystemTime::now() - std::time::Duration::from_secs(ago);
            std::fs::File::open(&root)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
        root
    }

    const DAY: u64 = 24 * 60 * 60;

    /// 线上超过保留期的部署目录一直没被回收：目录属主是 runner（2750），Agent 自己删除必然失败。
    /// broker 按名字删除，并独立核对“是受管目录下的真实目录、且已超过保留期”。
    #[tokio::test]
    async fn reclaim_removes_only_an_expired_real_directory_below_the_managed_root() {
        let fixture = tempfile::tempdir().unwrap();
        let data = fixture.path().join("data");
        let outside = fixture.path().join("outside");
        std::fs::create_dir_all(outside.join("deployment_victim")).unwrap();
        std::fs::write(outside.join("deployment_victim").join("keep"), "x").unwrap();
        let retention = std::time::Duration::from_secs(30 * DAY);
        let deadline = std::time::Duration::from_secs(60);
        let tasks = Arc::new(ActiveTasks::new(1));
        // 回收不占用启动名额，串行节点上有任务在跑也不受影响。
        tasks.try_acquire("task_running").await.unwrap();
        let reclaim = |name: &str, retention| {
            reclaim_deployment(&tasks, data.clone(), name.to_owned(), retention, deadline)
        };
        let idle = || !tasks.reclaiming.load(std::sync::atomic::Ordering::Acquire);

        let expired = deployment_fixture(&data, "deployment_expired", Some(31 * DAY));
        assert_eq!(reclaim("deployment_expired", retention).await, Ok(()));
        assert!(!expired.exists());
        assert!(idle());

        // 请求方说过期不算数：broker 按自己的保留期核对。
        let recent = deployment_fixture(&data, "deployment_recent", Some(29 * DAY));
        assert_eq!(
            reclaim("deployment_recent", retention).await,
            Err("reclaim_not_expired")
        );
        assert!(recent.join("checkout").join("Makefile").is_file());
        assert!(idle());

        assert_eq!(
            reclaim("deployment_absent", retention).await,
            Err("reclaim_not_found")
        );

        // 保留期为 0 表示不按年龄回收。
        let kept = deployment_fixture(&data, "deployment_kept", Some(31 * DAY));
        assert_eq!(
            reclaim("deployment_kept", std::time::Duration::ZERO).await,
            Err("reclaim_disabled")
        );
        assert!(kept.is_dir());

        // 名字指向符号链接：拒绝，链接和它指向的内容都不动。
        let link = data
            .join("apps")
            .join("deployments")
            .join("deployment_link");
        std::os::unix::fs::symlink(outside.join("deployment_victim"), &link).unwrap();
        assert_eq!(
            reclaim("deployment_link", retention).await,
            Err("reclaim_failed")
        );
        assert!(std::fs::symlink_metadata(&link).is_ok());

        // 整个 apps/deployments 被换成指向外部的符号链接：外部同名目录不受影响。
        let hijacked = fixture.path().join("hijacked");
        std::fs::create_dir_all(hijacked.join("apps")).unwrap();
        std::os::unix::fs::symlink(&outside, hijacked.join("apps").join("deployments")).unwrap();
        let victim = std::fs::File::open(outside.join("deployment_victim")).unwrap();
        victim
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(
            reclaim_deployment(
                &tasks,
                hijacked,
                "deployment_victim".to_owned(),
                retention,
                deadline
            )
            .await,
            Err("reclaim_failed")
        );
        assert!(outside.join("deployment_victim").join("keep").is_file());
        assert!(idle());
        assert!(tasks.contains("task_running").await);
    }

    #[tokio::test]
    async fn only_one_reclaim_runs_at_a_time_and_the_marker_follows_the_deleting_thread() {
        let tasks = Arc::new(ActiveTasks::new(1));
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let first = tokio::spawn({
            let tasks = Arc::clone(&tasks);
            async move {
                run_exclusive_reclaim(&tasks, move || {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                })
                .await
            }
        });
        tokio::task::spawn_blocking(move || started_rx.recv().unwrap())
            .await
            .unwrap();

        // 第一个删除还在进行：第二个被拒绝，它的工作一步都不执行。
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second = run_exclusive_reclaim(&tasks, {
            let ran = Arc::clone(&ran);
            move || {
                ran.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        })
        .await;
        assert!(matches!(second, Err("runner_busy")));
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));

        // 等待方消失（请求方断开）不等于删除结束：仍然不能放行下一个。
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        assert!(matches!(
            run_exclusive_reclaim(&tasks, || Ok(())).await,
            Err("runner_busy")
        ));

        // 删除线程结束后标记复位，可以再来。
        release_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while tasks.reclaiming.load(std::sync::atomic::Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline, "占用标记没有复位");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(matches!(
            run_exclusive_reclaim(&tasks, || Ok(())).await,
            Ok(Ok(()))
        ));
        // 删除失败、线程 panic 同样复位。
        assert!(matches!(
            run_exclusive_reclaim(&tasks, || Err(crate::safe_remove::RemoveError::TooDeep)).await,
            Ok(Err(crate::safe_remove::RemoveError::TooDeep))
        ));
        assert!(matches!(
            run_exclusive_reclaim(&tasks, || panic!("删除线程异常")).await,
            Err("reclaim_failed")
        ));
        assert!(!tasks.reclaiming.load(std::sync::atomic::Ordering::Acquire));
    }

    async fn reclaim_request(
        data: &Path,
        request: serde_json::Value,
    ) -> Result<LaunchResponse, &'static str> {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        write_frame(&mut client, &request).await.unwrap();
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        match handle_request(
            &mut server,
            &data.join("tasks"),
            uid,
            uid,
            gid,
            Arc::new(ActiveTasks::new(1)),
        )
        .await
        {
            Ok(RunnerReply::Launch(response)) => Ok(response),
            Ok(_) => panic!("回收请求只应得到 LaunchResponse"),
            Err(code) => Err(code),
        }
    }

    /// 请求只能携带一个不含路径分隔符的名字；其余形态一律在动文件系统之前拒绝。
    #[tokio::test]
    async fn reclaim_request_accepts_only_a_plain_deployment_name() {
        let fixture = tempfile::tempdir().unwrap();
        let data = fixture.path().join("data");
        std::fs::create_dir_all(data.join("tasks")).unwrap();
        let expired = deployment_fixture(&data, "deployment_expired", Some(31 * DAY));
        // tasks 目录与部署目录同级：名字里带 `..` 就能指到它。
        let request = |task_id: &str| serde_json::json!({"version": 1, "action": "reclaim_deployment", "task_id": task_id, "cancel_grace_millis": null});
        for bad in [
            "",
            ".",
            "..",
            "../../tasks",
            "deployment_expired/checkout",
            "/etc",
            "deployment expired",
            &"a".repeat(129),
        ] {
            assert_eq!(
                reclaim_request(&data, request(bad)).await.err(),
                Some("invalid_request"),
                "{bad:?}"
            );
        }
        assert_eq!(
            reclaim_request(
                &data,
                serde_json::json!({"version": 2, "action": "reclaim_deployment", "task_id": "deployment_expired", "cancel_grace_millis": null})
            )
            .await
            .err(),
            Some("invalid_request")
        );
        assert_eq!(
            reclaim_request(
                &data,
                serde_json::json!({"version": 1, "action": "reclaim_deployment", "task_id": "deployment_expired", "cancel_grace_millis": 1})
            )
            .await
            .err(),
            Some("invalid_request")
        );
        // 请求结构拒绝未知字段：无法附带路径。
        assert_eq!(
            reclaim_request(
                &data,
                serde_json::json!({"version": 1, "action": "reclaim_deployment", "task_id": "deployment_expired", "cancel_grace_millis": null, "path": "/etc"})
            )
            .await
            .err(),
            Some("invalid_request")
        );
        assert!(expired.join("checkout").join("Makefile").is_file());
        assert!(data.join("tasks").is_dir());

        // 合法请求：目录从任务根目录的上一级推导，保留期是 broker 自己的（这里为默认 30 天）。
        assert_eq!(
            reclaim_request(&data, request("deployment_absent"))
                .await
                .err(),
            Some("reclaim_not_found")
        );
        let response = reclaim_request(&data, request("deployment_expired"))
            .await
            .unwrap();
        assert!(response.accepted);
        assert!(!expired.exists());
    }

    /// 旧 broker 不认识新动作时回 `invalid_request`，客户端据此区分“不支持”“正忙”和其他失败。
    #[tokio::test]
    async fn reclaim_client_distinguishes_unsupported_busy_and_rejected() {
        let fixture = tempfile::tempdir().unwrap();
        for (code, name) in [
            ("invalid_request", "legacy"),
            ("runner_busy", "busy"),
            ("reclaim_not_expired", "recent"),
        ] {
            let socket = fixture.path().join(format!("{name}.sock"));
            let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let broker = test_support::spawn_rejecting_broker(&socket, code, Arc::clone(&requests));
            let outcome = RunnerServiceClient::new(socket)
                .reclaim_deployment("deployment_01")
                .await;
            match (code, outcome) {
                ("invalid_request", Err(ReclaimError::Unsupported))
                | ("runner_busy", Err(ReclaimError::Busy)) => {}
                ("reclaim_not_expired", Err(ReclaimError::Rejected(rejected))) => {
                    assert_eq!(rejected, "reclaim_not_expired");
                }
                (code, outcome) => panic!("{code}: {outcome:?}"),
            }
            assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
            broker.abort();
        }
        assert!(matches!(
            RunnerServiceClient::new(fixture.path().join("absent.sock"))
                .reclaim_deployment("deployment_01")
                .await,
            Err(ReclaimError::Transport(_))
        ));
    }

    #[test]
    fn recovery_skips_pristine_initialization_residue_but_rejects_process_residue() {
        let fixture = tempfile::tempdir().unwrap();
        let dir = fixture.path().join("task_uninitialized");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o2770)).unwrap();
        crate::log_delivery::initialize(&dir).unwrap();
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        assert!(
            recover_active_tasks(fixture.path(), uid, uid, gid)
                .unwrap()
                .is_empty()
        );
        std::fs::write(dir.join("process.json"), b"{}").unwrap();
        assert!(recover_active_tasks(fixture.path(), uid, uid, gid).is_err());
    }

    #[test]
    fn terminal_cleanup_validates_spec_without_resurrecting_destroyed_secrets() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("tasks");
        let dir = root.join("task_cleanup");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o3710)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o3700)).unwrap();
        let spec = crate::runner::RunnerSpec {
            deployment_id: "deployment_cleanup".into(),
            script_path: "/bin/true".into(),
            argument_tokens: vec![],
            environment_file_references: vec![("ENV_FILE".into(), dir.join("refs/missing"))],
            environment_directory: Some(dir.join("env")),
            timeout_seconds: 30,
            log_budget_bytes: 1024,
            two_stage: None,
        };
        let path = dir.join("runner-spec.json");
        std::fs::write(&path, serde_json::to_vec(&spec).unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        assert!(read_owned_spec(&root, &dir, &path, uid, gid).is_err());
        assert!(read_owned_cleanup_spec(&root, &dir, &path, uid, gid).is_ok());
        assert!(read_owned_cleanup_spec(&root, &dir, &path, uid + 1, gid).is_err());
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/dev/null", &path).unwrap();
        assert!(read_owned_cleanup_spec(&root, &dir, &path, uid, gid).is_err());
    }

    #[test]
    fn runner_executable_falls_back_from_deleted_current_exe() {
        let fixture = tempfile::tempdir().unwrap();
        let current = fixture.path().join("deploy-go-agent (deleted)");
        let fallback = fixture.path().join("deploy-go-agent");
        std::fs::write(&fallback, b"binary").unwrap();
        assert_eq!(resolve_runner_executable(current).unwrap(), fallback);
    }

    #[test]
    fn task_ids_and_paths_are_bounded() {
        assert!(valid_task_id("task_01ABC"));
        assert!(!valid_task_id("../task"));
        assert!(!valid_task_id(""));
    }

    #[test]
    #[cfg(unix)]
    fn task_secret_references_cannot_escape_the_task_directory() {
        let fixture = tempfile::tempdir().unwrap();
        let task_dir = fixture.path().join("task");
        let env_dir = task_dir.join("env");
        std::fs::create_dir_all(&env_dir).unwrap();
        std::fs::set_permissions(&env_dir, std::fs::Permissions::from_mode(0o2750)).unwrap();
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let mut spec = crate::runner::RunnerSpec {
            deployment_id: "deployment_01ABC".to_owned(),
            script_path: PathBuf::from("/bin/true"),
            argument_tokens: Vec::new(),
            environment_file_references: Vec::new(),
            environment_directory: Some(env_dir),
            timeout_seconds: 30,
            log_budget_bytes: 1024,
            two_stage: None,
        };
        assert!(validate_task_secret_references(&spec, &task_dir, uid, gid).is_ok());

        spec.environment_directory = Some(fixture.path().join("outside"));
        assert_eq!(
            validate_task_secret_references(&spec, &task_dir, uid, gid),
            Err("spec_secret_path_invalid")
        );
    }

    #[cfg(unix)]
    fn spec_with_git_credential(task_dir: &Path) -> crate::runner::RunnerSpec {
        crate::runner::RunnerSpec {
            deployment_id: "deployment_01ABC".to_owned(),
            script_path: PathBuf::from("/bin/true"),
            argument_tokens: Vec::new(),
            environment_file_references: Vec::new(),
            environment_directory: None,
            timeout_seconds: 30,
            log_budget_bytes: 1024,
            two_stage: Some(crate::runner::TwoStageRunnerSpec {
                stage: deploy_go_agent_protocol::DeploymentStage::Prepare,
                checkout_dir: task_dir.join("checkout"),
                work_root: task_dir.join("work"),
                repository_url: Some("git@example.test:repo.git".to_owned()),
                source_materialization: None,
                commit_sha: "0123456789abcdef".to_owned(),
                credential_file: Some(task_dir.join("git-key")),
                environment: deploy_go_agent_protocol::Environment::Test,
                release_version: "20260813".to_owned(),
                target_code: None,
                modules: vec!["api".to_owned()],
                artifact_dir: Some(task_dir.join("staging")),
                staging_size_limit_bytes: 1024,
                staging_max_files: 10,
                git_lease_id: None,
            }),
        }
    }

    #[cfg(unix)]
    #[test]
    fn git_key_requires_0600_and_agent_ownership() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let task_dir = fixture.path().join("task");
        std::fs::create_dir_all(&task_dir).unwrap();
        let key_path = task_dir.join("git-key");
        std::fs::write(&key_path, b"private").unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let spec = spec_with_git_credential(&task_dir);
        assert_eq!(
            validate_task_secret_references(&spec, &task_dir, uid, gid),
            Err("spec_secret_path_invalid")
        );

        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(validate_task_secret_references(&spec, &task_dir, uid, gid).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn prepare_runner_credential_creates_private_runner_copy() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let task_dir = fixture.path().join("task");
        std::fs::create_dir_all(&task_dir).unwrap();
        let key_path = task_dir.join("git-key");
        std::fs::write(&key_path, b"private-key").unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let spec = spec_with_git_credential(&task_dir);
        let bytes = serde_json::to_vec(&spec).unwrap();

        let updated = prepare_runner_credential(&bytes, &task_dir, uid, gid).unwrap();
        let parsed: crate::runner::RunnerSpec = serde_json::from_slice(&updated).unwrap();
        let credential = parsed
            .two_stage
            .expect("two_stage spec")
            .credential_file
            .expect("credential path");
        assert_eq!(credential, task_dir.join("runner-git-key"));
        assert_eq!(
            std::fs::metadata(&credential).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read(&credential).unwrap(), b"private-key");
        assert_eq!(
            std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// 注入一个会把 stdin 读到 EOF 的 runner 脚本，并在离开作用域（含 panic）时还原。
    struct TestRunnerGuard;

    impl TestRunnerGuard {
        fn install(directory: &Path) -> Self {
            let script = directory.join("test-runner.sh");
            std::fs::write(&script, "#!/bin/sh\ncat >/dev/null\n").unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            *TEST_RUNNER_EXECUTABLE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(script);
            Self
        }
    }

    impl Drop for TestRunnerGuard {
        fn drop(&mut self) {
            *TEST_RUNNER_EXECUTABLE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    #[tokio::test]
    async fn capacity_probe_reports_the_configured_limit() {
        let fixture = tempfile::tempdir().unwrap();
        let task_root = fixture.path().join("tasks");
        std::fs::create_dir_all(&task_root).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&task_root, std::fs::Permissions::from_mode(0o3710)).unwrap();
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        for limit in [1_usize, 4, 16] {
            let socket = fixture.path().join(format!("capacity-{limit}.sock"));
            let (service_socket, service_root) = (socket.clone(), task_root.clone());
            let service = tokio::spawn(async move {
                serve(&service_socket, &service_root, uid, gid, uid, gid, limit).await
            });
            for _ in 0..100 {
                if socket.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let client = RunnerServiceClient::new(socket);
            assert_eq!(client.probe_capacity().await, Some(limit as u16));
            // 既有的探测与版本动作不受影响。
            assert!(client.probe().await);
            assert_eq!(
                client.probe_version().await.as_deref(),
                Some(env!("CARGO_PKG_VERSION"))
            );
            service.abort();
        }
    }

    /// 向后兼容：旧 broker 不认识 `capacity` 动作，会回一个 `LaunchResponse`（`invalid_request`）。
    /// 新 Agent 必须把它当作“不支持并发”（`None`），而不是出错或误判为支持。
    #[tokio::test]
    async fn capacity_probe_degrades_against_a_legacy_broker() {
        let fixture = tempfile::tempdir().unwrap();
        let socket = fixture.path().join("legacy.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let legacy = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                // 旧 broker 的 `LaunchRequest` 没有 `capacity` 变体，反序列化失败后回 invalid_request。
                let raw = stream.read_u32().await.unwrap() as usize;
                let mut bytes = vec![0; raw];
                stream.read_exact(&mut bytes).await.unwrap();
                let rejected = LaunchResponse {
                    version: PROTOCOL_VERSION,
                    accepted: false,
                    error_code: Some("invalid_request".to_owned()),
                };
                write_frame(&mut stream, &rejected).await.unwrap();
            }
        });
        let client = RunnerServiceClient::new(socket);
        assert_eq!(client.probe_capacity().await, None);
        legacy.abort();
        // 连接不上（broker 未运行）同样是 None。
        let missing = RunnerServiceClient::new(fixture.path().join("absent.sock"));
        assert_eq!(missing.probe_capacity().await, None);
    }

    #[tokio::test]
    async fn client_launches_only_a_fixed_task_spec() {
        let fixture = tempfile::tempdir().unwrap();
        let _runner = TestRunnerGuard::install(fixture.path());
        let task_root = fixture.path().join("tasks");
        let task_dir = task_root.join("task_01ABC");
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::create_dir(task_root.join("probe")).unwrap();
        #[cfg(unix)]
        {
            std::fs::set_permissions(&task_root, std::fs::Permissions::from_mode(0o3710)).unwrap();
            std::fs::set_permissions(&task_dir, std::fs::Permissions::from_mode(0o3700)).unwrap();
            std::fs::set_permissions(
                task_root.join("probe"),
                std::fs::Permissions::from_mode(0o3700),
            )
            .unwrap();
        }
        let spec_path = task_dir.join("runner-spec.json");
        let spec = crate::runner::RunnerSpec {
            deployment_id: "deployment_01ABC".to_owned(),
            script_path: PathBuf::from("/bin/true"),
            argument_tokens: vec![],
            environment_file_references: vec![],
            environment_directory: None,
            timeout_seconds: 30,
            log_budget_bytes: 1024,
            two_stage: None,
        };
        std::fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&spec_path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let socket = fixture.path().join("runner.sock");
        #[cfg(unix)]
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        #[cfg(not(unix))]
        let (uid, gid) = (0, 0);
        let service_socket = socket.clone();
        let service_root = task_root.clone();
        let service = tokio::spawn(async move {
            serve(&service_socket, &service_root, uid, gid, uid, gid, 1).await
        });
        for _ in 0..100 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let client = RunnerServiceClient::new(socket);
        assert!(client.probe().await);
        assert_eq!(
            client.probe_version().await.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert!(!task_root.join("probe/runner-launch.lock").exists());
        client.launch("task_01ABC").await.unwrap();
        assert!(task_dir.join("runner-launch.lock").is_file());
        service.abort();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn runner_identity_can_cancel_its_process_group() {
        let fixture = tempfile::tempdir().unwrap();
        let mut command = tokio::process::Command::new("sleep");
        command.arg("30");
        command.process_group(0);
        let mut child = command.spawn().unwrap();
        let pid = child.id().unwrap();
        let identity = crate::runner::ProcessIdentity {
            pid,
            start_time: Some(crate::journal::process_start_time(pid).unwrap()),
        };
        let process_path = fixture.path().join("process.json");
        std::fs::write(&process_path, serde_json::to_vec(&identity).unwrap()).unwrap();
        std::fs::set_permissions(&process_path, std::fs::Permissions::from_mode(0o640)).unwrap();

        cancel_as_runner(fixture.path(), 100).await.unwrap();
        let status = child.wait().await.unwrap();
        assert!(!status.success());
    }
}
