pub mod auth;
pub mod dispatcher;
pub mod status_websocket;
pub mod store;
pub mod upgrades;
pub mod websocket;

use std::path::{Path as FsPath, PathBuf};

use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;
use utoipa::ToSchema;

use crate::{
    AppState, RequestId, audit,
    auth::AuthUser,
    error::{ApiError, ApiResult},
    pagination,
};

pub const ENVIRONMENTS: [&str; 4] = ["dev", "test", "staging", "prod"];
pub(crate) const WORKSPACE_MIN_PROTOCOL_VERSION: i64 = 14;

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateAgentRequest {
    name: String,
    node_id: Option<String>,
    environment: String,
}

#[derive(Serialize, ToSchema)]
pub struct AgentUpgradeSummary {
    pub state: String,
    pub job_id: Option<String>,
    pub current_version: Option<String>,
    pub target_version: Option<String>,
    pub phase: Option<String>,
    pub error_code: Option<String>,
    pub error_summary: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct AgentResponse {
    id: String,
    node_id: String,
    name: String,
    environment: String,
    status: String,
    protocol_version: Option<i64>,
    registered_at: Option<String>,
    last_seen_at: Option<String>,
    agent_version: Option<String>,
    hostname: Option<String>,
    architecture: Option<String>,
    agent_upgrade: Option<AgentUpgradeSummary>,
    /// 该 Agent 所在节点的本机是否已开启并发部署（Agent 声明了 `concurrent_deployments_v1`）。
    /// 为 false 时节点设置的并发数不会生效，实际仍是一次一个。
    concurrent_deployments_enabled: bool,
    revoked_at: Option<String>,
    created_at: String,
}

#[derive(sqlx::FromRow)]
struct AgentListRow {
    id: String,
    node_id: String,
    name: String,
    environment: String,
    node_status: String,
    protocol_version: Option<i64>,
    registered_at: Option<String>,
    last_seen_at: Option<String>,
    agent_version: Option<String>,
    hostname: Option<String>,
    architecture: Option<String>,
    capabilities_json: Option<String>,
    upgrade_job_id: Option<String>,
    upgrade_target_version: Option<String>,
    upgrade_status: Option<String>,
    upgrade_phase: Option<String>,
    upgrade_error_code: Option<String>,
    upgrade_error_summary: Option<String>,
    upgrade_updated_at: Option<String>,
    revoked_at: Option<String>,
    created_at: String,
}

#[derive(Serialize, ToSchema)]
pub struct AgentListResponse {
    items: Vec<AgentResponse>,
    next_cursor: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct AgentEnrollmentResponse {
    agent: AgentResponse,
    enrollment_token: String,
    enrollment_expires_at: String,
    install_command: String,
}

#[derive(Serialize, ToSchema)]
pub struct AgentInstallCommandResponse {
    agent_id: String,
    enrollment_token: String,
    enrollment_expires_at: String,
    install_command: String,
}

#[derive(Serialize, ToSchema)]
pub struct AgentReleaseResponse {
    version: String,
    active: bool,
    protocol_minimum: u64,
    protocol_maximum: u64,
}

#[derive(Serialize, ToSchema)]
pub struct AgentReleaseListResponse {
    current_version: Option<String>,
    items: Vec<AgentReleaseResponse>,
}

#[derive(Clone, Debug)]
pub struct AgentInstallation {
    public_base_url: Url,
    release_dir: PathBuf,
    api_version: String,
}

#[derive(Clone, Debug)]
struct AgentRelease {
    version: String,
    download_version: String,
    dir: PathBuf,
    manifest: serde_json::Value,
}

#[derive(Debug, Error)]
pub enum AgentInstallationError {
    #[error("Agent 发布目录不存在或不可读")]
    InvalidReleaseDir,
    #[error("Agent manifest 不是合法 JSON")]
    InvalidJson,
    #[error("Agent manifest 不符合发布 schema")]
    InvalidSchema,
    #[error("Agent manifest 与当前控制协议不兼容")]
    IncompatibleProtocol,
}

impl AgentInstallation {
    /// 固定发布目录的消费者可显式指定其 API 版本；测试 fixture 不随包版本漂移。
    pub fn with_api_version(mut self, version: String) -> Self {
        self.api_version = version;
        self
    }
    pub fn from_dir(
        public_base_url: Url,
        release_dir: PathBuf,
    ) -> Result<Self, AgentInstallationError> {
        if !release_dir.is_dir() {
            return Err(AgentInstallationError::InvalidReleaseDir);
        }
        let installation = Self {
            public_base_url,
            release_dir,
            api_version: env!("CARGO_PKG_VERSION").to_owned(),
        };
        installation.list_releases()?;
        Ok(installation)
    }

    fn validate_manifest(
        &self,
        manifest: &[u8],
    ) -> Result<serde_json::Value, AgentInstallationError> {
        let manifest: serde_json::Value =
            serde_json::from_slice(manifest).map_err(|_| AgentInstallationError::InvalidJson)?;
        let schema_source = match manifest["schema_version"].as_u64() {
            Some(1) => include_str!("../../../agent/release/manifest-v1.schema.json"),
            Some(2) => include_str!("../../../agent/release/manifest-v2.schema.json"),
            Some(3)
                if manifest["artifacts"]
                    .as_array()
                    .is_some_and(|artifacts| artifacts.len() == 4) =>
            {
                include_str!("../../../agent/release/manifest-v3-legacy.schema.json")
            }
            Some(4) => include_str!("../../../agent/release/manifest-v4.schema.json"),
            _ => include_str!("../../../agent/release/manifest.schema.json"),
        };
        let schema: serde_json::Value =
            serde_json::from_str(schema_source).expect("Agent release schema must be valid JSON");
        let validator = jsonschema::validator_for(&schema)
            .map_err(|_| AgentInstallationError::InvalidSchema)?;
        if !validator.is_valid(&manifest) {
            return Err(AgentInstallationError::InvalidSchema);
        }
        if manifest["schema_version"].as_u64() == Some(2)
            && manifest["agent_version"] != manifest["executor_version"]
        {
            return Err(AgentInstallationError::InvalidSchema);
        }
        let minimum = manifest["protocol"]["minimum"].as_u64().unwrap_or(u64::MAX);
        let maximum = manifest["protocol"]["maximum"].as_u64().unwrap_or_default();
        let supported_minimum = u64::from(deploy_go_agent_protocol::MIN_SUPPORTED_PROTOCOL_VERSION);
        let supported_maximum = u64::from(deploy_go_agent_protocol::PROTOCOL_VERSION);
        if maximum < supported_minimum || minimum > supported_maximum {
            return Err(AgentInstallationError::IncompatibleProtocol);
        }
        let _ = manifest["agent_version"]
            .as_str()
            .ok_or(AgentInstallationError::InvalidSchema)?;
        Ok(manifest)
    }

    fn read_release(&self, dir: &FsPath) -> Result<Option<AgentRelease>, AgentInstallationError> {
        let manifest_path = dir.join("deploy-go-agent-manifest.json");
        let Ok(manifest_bytes) = std::fs::read(&manifest_path) else {
            return Ok(None);
        };
        let manifest = self.validate_manifest(&manifest_bytes)?;
        let version = manifest["agent_version"]
            .as_str()
            .ok_or(AgentInstallationError::InvalidSchema)?
            .to_owned();
        let download_version = version.replace('.', "_");
        let dir_name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if dir_name != version && dir_name != download_version {
            return Ok(None);
        }
        Ok(Some(AgentRelease {
            version,
            download_version,
            dir: dir.to_path_buf(),
            manifest,
        }))
    }

    fn list_releases(&self) -> Result<Vec<AgentRelease>, AgentInstallationError> {
        let mut releases = Vec::new();
        let mut incompatible_release_found = false;
        for entry in std::fs::read_dir(&self.release_dir)
            .map_err(|_| AgentInstallationError::InvalidReleaseDir)?
        {
            let path = entry
                .map_err(|_| AgentInstallationError::InvalidReleaseDir)?
                .path();
            let hidden = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with('.'));
            if !path.is_dir() || hidden {
                continue;
            }
            match self.read_release(&path) {
                Ok(Some(release)) => releases.push(release),
                Ok(None) => {}
                Err(AgentInstallationError::IncompatibleProtocol) => {
                    incompatible_release_found = true;
                }
                Err(error) => return Err(error),
            }
        }
        if releases.is_empty() && incompatible_release_found {
            return Err(AgentInstallationError::IncompatibleProtocol);
        }
        releases.sort_by(|left, right| left.version.cmp(&right.version));
        Ok(releases)
    }

    fn find_release(&self, version: &str) -> Result<Option<AgentRelease>, AgentInstallationError> {
        let normalized = version.replace('_', ".");
        for release in self.list_releases()? {
            if release.version == normalized {
                return Ok(Some(release));
            }
        }
        Ok(None)
    }

    fn current(&self) -> Result<Option<AgentRelease>, AgentInstallationError> {
        self.find_release(&self.api_version)
    }

    pub fn current_upgrade_target(
        &self,
    ) -> Result<Option<(String, String)>, AgentInstallationError> {
        let Some(release) = self.current()? else {
            return Ok(None);
        };
        if release.manifest["schema_version"].as_u64() != Some(4) {
            return Ok(None);
        }
        let bytes = serde_json::to_vec(&self.api_manifest(&release))
            .map_err(|_| AgentInstallationError::InvalidReleaseDir)?;
        Ok(Some((
            release.version,
            format!("sha256:{:x}", Sha256::digest(bytes)),
        )))
    }

    fn current_or_unavailable(&self, request_id: &str) -> ApiResult<AgentRelease> {
        self.current()
            .map_err(|_| ApiError::internal(request_id))?
            .filter(|release| supports_install_command(&release.manifest))
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "agent_installation_unavailable",
                    "当前 API 版本对应的 Agent 发布物尚未同步",
                    request_id,
                )
            })
    }

    #[allow(clippy::too_many_arguments)] // 安装命令参数是受控固定列表，拆结构体收益有限
    fn command(
        &self,
        release: &AgentRelease,
        agent_id: &str,
        node_id: &str,
        capability_public_key: &str,
        release_public_key: &str,
        enrollment_token: &str,
        rebind: bool,
    ) -> String {
        let api_base = self.public_base_url.as_str().trim_end_matches('/');
        let mut control_url = self.public_base_url.clone();
        control_url
            .set_scheme("wss")
            .expect("HTTPS URL always accepts the WSS scheme");
        control_url.set_path("/api/v1/agent/control");
        let rebind = if rebind {
            " 'DEPLOY_GO_AGENT_REBIND=1'"
        } else {
            ""
        };
        format!(
            "sudo env 'DEPLOY_GO_AGENT_ID={agent_id}' 'DEPLOY_GO_NODE_ID={node_id}' 'DEPLOY_GO_TERMINAL_CAPABILITY_PUBLIC_KEY={capability_public_key}' 'DEPLOY_GO_RELEASE_AUTHORIZATION_PUBLIC_KEY={release_public_key}' 'DEPLOY_GO_AGENT_API_BASE_URL={api_base}' 'DEPLOY_GO_AGENT_CONTROL_URL={control_url}' 'DEPLOY_GO_AGENT_MANIFEST_URL={manifest_url}' 'DEPLOY_GO_AGENT_ENROLLMENT_TOKEN={enrollment_token}'{rebind} bash -c \"curl --fail --silent --show-error --location --proto '=https' --tlsv1.2 '{install_url}' | bash\"",
            manifest_url = self.release_url(release, "manifest.json"),
            install_url = self.release_url(release, "install.sh"),
            enrollment_token = enrollment_token,
        )
    }

    fn release_url(&self, release: &AgentRelease, suffix: &str) -> String {
        format!(
            "{}/api/v1/agent/download/{}/{}",
            self.public_base_url.as_str().trim_end_matches('/'),
            release.download_version,
            suffix
        )
    }

    fn api_manifest(&self, release: &AgentRelease) -> serde_json::Value {
        let mut manifest = release.manifest.clone();
        if manifest["schema_version"].as_u64() == Some(1) {
            manifest["systemd_unit"]["url"] = self.release_url(release, "systemd-unit").into();
            for artifact in manifest["artifacts"]
                .as_array_mut()
                .expect("Agent manifest 已通过 schema 校验")
            {
                let architecture = artifact["architecture"]
                    .as_str()
                    .expect("Agent manifest 已通过 schema 校验");
                artifact["url"] = self
                    .release_url(release, &format!("agent/{architecture}"))
                    .into();
            }
        } else {
            manifest["systemd_units"]["agent"]["url"] =
                self.release_url(release, "systemd-unit/agent").into();
            if manifest["schema_version"].as_u64() >= Some(3) {
                manifest["systemd_units"]["runner"]["url"] =
                    self.release_url(release, "systemd-unit/runner").into();
            }
            if manifest["schema_version"].as_u64() == Some(4) {
                manifest["systemd_units"]["updater"]["url"] =
                    self.release_url(release, "systemd-unit/updater").into();
                // 兼容仍在运行的旧 Agent，下载面不暴露其不认识的扩展字段。
                if let Some(object) = manifest.as_object_mut() {
                    object.remove("runner_protocol");
                }
            }
            manifest["systemd_units"]["executor"]["url"] =
                self.release_url(release, "systemd-unit/executor").into();
            manifest["executor_config"]["url"] =
                self.release_url(release, "executor-config").into();
            for artifact in manifest["artifacts"]
                .as_array_mut()
                .expect("Agent manifest 已通过 schema 校验")
            {
                let component = artifact["component"]
                    .as_str()
                    .expect("Agent manifest 已通过 schema 校验");
                let architecture = artifact["architecture"]
                    .as_str()
                    .expect("Agent manifest 已通过 schema 校验");
                artifact["url"] = self
                    .release_url(release, &format!("{component}/{architecture}"))
                    .into();
            }
        }
        manifest
    }

    async fn serve_file(
        &self,
        path: &FsPath,
        content_type: &'static str,
        filename: &str,
        request_id: &str,
    ) -> ApiResult<Response> {
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|_| ApiError::not_found(request_id))?;
        let mut response = Response::new(Body::from(bytes));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        response.headers_mut().insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
                .expect("静态 ASCII 文件名可以转为 header"),
        );
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
        response.headers_mut().insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        Ok(response)
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/agents", get(list).post(create))
        .route("/agents/{agent_id}", get(show))
        .route("/agents/{agent_id}/revoke", post(revoke))
        .route(
            "/agents/{agent_id}/install-command",
            post(create_install_command),
        )
        .route("/agent/install", get(installer))
        .route("/agent/releases", get(list_releases))
        .route("/agent/releases/{version}", delete(delete_release))
        .route(
            "/agent/download/{version}/manifest.json",
            get(download_manifest),
        )
        .route(
            "/agent/download/{version}/install.sh",
            get(download_install_script),
        )
        .route(
            "/agent/download/{version}/agent/{arch}",
            get(download_agent),
        )
        .route(
            "/agent/download/{version}/executor/{arch}",
            get(download_executor),
        )
        .route(
            "/agent/download/{version}/updater/{arch}",
            get(download_updater),
        )
        .route("/agent/download/{version}/systemd-unit", get(download_unit))
        .route(
            "/agent/download/{version}/systemd-unit/{component}",
            get(download_component_unit),
        )
        .route(
            "/agent/download/{version}/executor-config",
            get(download_executor_config),
        )
        .route("/agent-upgrades", get(upgrades::list_api))
        .route("/agent-upgrades/{id}", get(upgrades::show_api))
        .route("/agent-upgrades/{id}/retry", post(upgrades::retry_api))
        .route("/agent-upgrades/{id}/recover", post(upgrades::recover_api))
        .merge(auth::router())
        .merge(websocket::router())
}

fn agent_response(row: AgentListRow) -> AgentResponse {
    let upgrade_state = upgrade_state(&row);
    let is_latest = upgrade_state == "latest";
    let current_version = row.agent_version.clone();
    let concurrent_deployments_enabled =
        declares_concurrent_deployments(row.capabilities_json.as_deref());
    AgentResponse {
        id: row.id,
        node_id: row.node_id,
        name: row.name,
        environment: row.environment,
        status: if row.node_status == "online" && row.revoked_at.is_none() {
            "online".to_owned()
        } else {
            "offline".to_owned()
        },
        protocol_version: row.protocol_version,
        registered_at: row.registered_at,
        last_seen_at: row.last_seen_at,
        agent_version: row.agent_version,
        hostname: row.hostname,
        architecture: row.architecture,
        agent_upgrade: Some(AgentUpgradeSummary {
            state: upgrade_state,
            job_id: row.upgrade_job_id,
            current_version,
            target_version: row.upgrade_target_version,
            phase: if is_latest { None } else { row.upgrade_phase },
            error_code: if is_latest {
                None
            } else {
                row.upgrade_error_code
            },
            error_summary: if is_latest {
                None
            } else {
                row.upgrade_error_summary
            },
            updated_at: row.upgrade_updated_at,
        }),
        concurrent_deployments_enabled,
        revoked_at: row.revoked_at,
        created_at: row.created_at,
    }
}

/// Agent 是否声明了并发部署能力。能力列表缺失、无法解析（含未知能力）一律视为未开启。
fn declares_concurrent_deployments(capabilities_json: Option<&str>) -> bool {
    capabilities_json
        .and_then(|value| serde_json::from_str::<Vec<String>>(value).ok())
        .is_some_and(|capabilities| {
            capabilities
                .iter()
                .any(|item| item == "concurrent_deployments_v1")
        })
}

fn upgrade_state(row: &AgentListRow) -> String {
    if row.architecture.as_deref() != Some(upgrades::UPGRADE_ARCHITECTURE) {
        return "blocked_unsupported_architecture".to_owned();
    }
    if row.protocol_version.unwrap_or_default() < 17
        || !row
            .capabilities_json
            .as_deref()
            .and_then(|value| serde_json::from_str::<Vec<String>>(value).ok())
            .is_some_and(|capabilities| {
                capabilities
                    .iter()
                    .any(|item| item == upgrades::UPGRADE_CAPABILITY)
            })
    {
        return "blocked_bootstrap_required".to_owned();
    }
    if row.agent_version.as_deref() == Some(env!("CARGO_PKG_VERSION")) {
        return "latest".to_owned();
    }
    match row.upgrade_status.as_deref() {
        Some(status) => status.to_owned(),
        None => "waiting_upgrade".to_owned(),
    }
}

#[utoipa::path(operation_id = "agents_show", get, path = "/api/v1/agents/{agent_id}", params(("agent_id" = String, Path)), responses((status = 200, body = AgentResponse), (status = 401, body = crate::error::ErrorResponse), (status = 403, body = crate::error::ErrorResponse), (status = 404, body = crate::error::ErrorResponse)))]
pub(crate) async fn show(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(agent_id): Path<String>,
    actor: AuthUser,
) -> ApiResult<Json<AgentResponse>> {
    actor.require_administrator(request_id.as_str())?;
    let row = sqlx::query_as::<_, AgentListRow>(
        "SELECT a.id,a.node_id,n.name,a.environment,n.status AS node_status,a.protocol_version,a.registered_at,a.last_seen_at,a.agent_version,a.hostname,a.architecture,a.capabilities_json,j.id AS upgrade_job_id,j.target_version AS upgrade_target_version,j.status AS upgrade_status,j.phase AS upgrade_phase,j.error_code AS upgrade_error_code,j.error_summary AS upgrade_error_summary,j.updated_at AS upgrade_updated_at,a.revoked_at,a.created_at FROM agents a JOIN nodes n ON n.id=a.node_id LEFT JOIN agent_upgrade_jobs j ON j.id=(SELECT id FROM agent_upgrade_jobs WHERE agent_id=a.id ORDER BY updated_at DESC,id DESC LIMIT 1) WHERE a.id=? AND a.archived_at IS NULL",
    )
    .bind(agent_id)
    .fetch_optional(state.pool())
    .await
    .map_err(|_| ApiError::internal(request_id.as_str()))?
    .ok_or_else(|| ApiError::not_found(request_id.as_str()))?;
    Ok(Json(agent_response(row)))
}

#[utoipa::path(operation_id = "agents_list", get, path = "/api/v1/agents", params(("limit" = Option<u32>, Query), ("after" = Option<String>, Query)), responses((status = 200, body = AgentListResponse), (status = 401, body = crate::error::ErrorResponse), (status = 403, body = crate::error::ErrorResponse), (status = 422, body = crate::error::ErrorResponse)))]
pub(crate) async fn list(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Query(query): Query<pagination::ListQuery>,
    actor: AuthUser,
) -> ApiResult<Json<AgentListResponse>> {
    actor.require_administrator(request_id.as_str())?;
    let limit = pagination::limit(&query, request_id.as_str())?;
    let (created_at, id) = pagination::decode_after(&query, request_id.as_str())?
        .unwrap_or_else(|| ("0000".to_owned(), "".to_owned()));
    let rows = sqlx::query_as::<_, AgentListRow>(
        "SELECT a.id,a.node_id,n.name,a.environment,n.status AS node_status,a.protocol_version,a.registered_at,a.last_seen_at,a.agent_version,a.hostname,a.architecture,a.capabilities_json,j.id AS upgrade_job_id,j.target_version AS upgrade_target_version,j.status AS upgrade_status,j.phase AS upgrade_phase,j.error_code AS upgrade_error_code,j.error_summary AS upgrade_error_summary,j.updated_at AS upgrade_updated_at,a.revoked_at,a.created_at FROM agents a JOIN nodes n ON n.id=a.node_id LEFT JOIN agent_upgrade_jobs j ON j.id=(SELECT id FROM agent_upgrade_jobs WHERE agent_id=a.id ORDER BY updated_at DESC,id DESC LIMIT 1) WHERE a.archived_at IS NULL AND (a.created_at>? OR (a.created_at=? AND a.id>?)) ORDER BY a.created_at,a.id LIMIT ?",
    )
    .bind(&created_at)
    .bind(&created_at)
    .bind(&id)
    .bind((limit + 1) as i64)
    .fetch_all(state.pool())
    .await
    .map_err(|_| ApiError::internal(request_id.as_str()))?;
    let (rows, next_cursor) = pagination::finish(rows, limit, |row| (&row.created_at, &row.id));
    Ok(Json(AgentListResponse {
        items: rows.into_iter().map(agent_response).collect(),
        next_cursor,
    }))
}

#[utoipa::path(operation_id = "agents_create_install_command", post, path = "/api/v1/agents/{agent_id}/install-command", params(("agent_id" = String, Path)), responses((status = 200, body = AgentInstallCommandResponse), (status = 401, body = crate::error::ErrorResponse), (status = 403, body = crate::error::ErrorResponse), (status = 404, body = crate::error::ErrorResponse), (status = 503, body = crate::error::ErrorResponse)))]
pub(crate) async fn create_install_command(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(agent_id): Path<String>,
    actor: AuthUser,
    headers: HeaderMap,
) -> ApiResult<Json<AgentInstallCommandResponse>> {
    actor.require_administrator(request_id.as_str())?;
    actor.verify_csrf(&headers, request_id.as_str())?;
    let installation = state.agent_installation().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_installation_unavailable",
            "Agent 发布配置尚未就绪",
            request_id.as_str(),
        )
    })?;
    let mut transaction = state.pool().begin().await.map_err(|error| {
        tracing::error!(%error, request_id = request_id.as_str(), "创建 Agent 安装命令事务失败");
        ApiError::internal(request_id.as_str())
    })?;
    // 已登记但没有任何有效凭证族（例如因 refresh token 复用被整族撤销）时，节点本机仍留着同一 Agent ID 的
    // 失效凭证；命令不带 rebind 标记的话安装器会跳过重新登记，节点无法恢复。
    let agent: Option<(String, Option<String>, bool)> =
        sqlx::query_as("SELECT a.node_id,a.revoked_at,a.registered_at IS NOT NULL AND NOT EXISTS(SELECT 1 FROM agent_credential_families f WHERE f.agent_id=a.id AND f.revoked_at IS NULL) AND EXISTS(SELECT 1 FROM nodes n WHERE n.id=a.node_id AND n.archived_at IS NULL) FROM agents a WHERE a.id=? AND a.archived_at IS NULL")
            .bind(&agent_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|error| {
                tracing::error!(%error, request_id = request_id.as_str(), agent_id = %agent_id, "查询 Agent 安装命令目标失败");
                ApiError::internal(request_id.as_str())
            })?;
    let Some((node_id, revoked_at, credentials_lost)) = agent else {
        return Err(ApiError::not_found(request_id.as_str()));
    };
    let rebind = revoked_at.is_some() || credentials_lost;
    let enrollment = auth::issue_enrollment(&mut transaction, &agent_id, Some(actor.id.as_str()))
        .await
        .map_err(|error| {
            tracing::error!(%error, request_id = request_id.as_str(), agent_id = %agent_id, "签发 Agent 登记令牌失败");
            ApiError::internal(request_id.as_str())
        })?;
    audit::record(
        &mut transaction,
        Some(&actor.id),
        "agent.install_command.create",
        "agent",
        &agent_id,
        request_id.as_str(),
        json!({"rebind":rebind}),
    )
    .await
    .map_err(|error| {
        tracing::error!(%error, request_id = request_id.as_str(), agent_id = %agent_id, "记录 Agent 安装命令审计失败");
        ApiError::internal(request_id.as_str())
    })?;
    transaction
        .commit()
        .await
        .map_err(|error| {
            tracing::error!(%error, request_id = request_id.as_str(), agent_id = %agent_id, "提交 Agent 安装命令事务失败");
            ApiError::internal(request_id.as_str())
        })?;
    let release = installation
        .current_or_unavailable(request_id.as_str())
        .map_err(|error| {
            tracing::error!(
                ?error,
                request_id = request_id.as_str(),
                "读取当前 Agent 发布物失败"
            );
            error
        })?;
    let capability_public_key = state
        .terminal_signer()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "terminal_capability_unavailable",
                "终端授权签名器未配置",
                request_id.as_str(),
            )
        })?
        .public_key_base64();
    let release_public_key = state
        .release_signer()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "release_authorization_unavailable",
                "特权发布授权签名器未配置",
                request_id.as_str(),
            )
        })?
        .public_key_base64();
    Ok(Json(AgentInstallCommandResponse {
        install_command: installation.command(
            &release,
            &agent_id,
            &node_id,
            &capability_public_key,
            &release_public_key,
            &enrollment.token,
            rebind,
        ),
        agent_id,
        enrollment_token: enrollment.token,
        enrollment_expires_at: enrollment.expires_at,
    }))
}

pub(crate) async fn installer() -> Response {
    install_script_response()
}

fn install_script_response() -> Response {
    let mut response = Response::new(Body::from(include_str!(
        "../../../agent/install/install.sh"
    )));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/x-shellscript; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn download_install_script(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(version): Path<String>,
) -> ApiResult<Response> {
    let installation = state.agent_installation().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_installation_unavailable",
            "Agent 发布配置尚未就绪",
            request_id.as_str(),
        )
    })?;
    installation
        .find_release(&version)
        .map_err(|_| ApiError::internal(request_id.as_str()))?
        .ok_or_else(|| ApiError::not_found(request_id.as_str()))?;
    Ok(install_script_response())
}

async fn download_manifest(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(version): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let installation = state.agent_installation().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_installation_unavailable",
            "Agent 发布配置尚未就绪",
            request_id.as_str(),
        )
    })?;
    let release = installation
        .find_release(&version)
        .map_err(|_| ApiError::internal(request_id.as_str()))?
        .ok_or_else(|| ApiError::not_found(request_id.as_str()))?;
    Ok(Json(installation.api_manifest(&release)))
}

async fn download_agent(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path((version, arch)): Path<(String, String)>,
) -> ApiResult<Response> {
    download_release_binary(
        &state,
        &version,
        &arch,
        "deploy-go-agent",
        request_id.as_str(),
    )
    .await
}

async fn download_executor(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path((version, arch)): Path<(String, String)>,
) -> ApiResult<Response> {
    download_release_binary(
        &state,
        &version,
        &arch,
        "deploy-go-agent-executor",
        request_id.as_str(),
    )
    .await
}

async fn download_updater(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path((version, arch)): Path<(String, String)>,
) -> ApiResult<Response> {
    download_release_binary(
        &state,
        &version,
        &arch,
        "deploy-go-agent-updater",
        request_id.as_str(),
    )
    .await
}

async fn download_release_binary(
    state: &AppState,
    version: &str,
    arch: &str,
    component: &str,
    request_id: &str,
) -> ApiResult<Response> {
    let installation = state.agent_installation().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_installation_unavailable",
            "Agent 发布配置尚未就绪",
            request_id,
        )
    })?;
    let release = installation
        .find_release(version)
        .map_err(|_| ApiError::internal(request_id))?
        .ok_or_else(|| ApiError::not_found(request_id))?;
    let filename = match arch {
        "x86_64" | "aarch64" => format!("{component}-linux-{arch}"),
        _ => return Err(ApiError::not_found(request_id)),
    };
    installation
        .serve_file(
            &release.dir.join(&filename),
            "application/octet-stream",
            &filename,
            request_id,
        )
        .await
}

async fn download_unit(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(version): Path<String>,
) -> ApiResult<Response> {
    let installation = state.agent_installation().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_installation_unavailable",
            "Agent 发布配置尚未就绪",
            request_id.as_str(),
        )
    })?;
    let release = installation
        .find_release(&version)
        .map_err(|_| ApiError::internal(request_id.as_str()))?
        .ok_or_else(|| ApiError::not_found(request_id.as_str()))?;
    installation
        .serve_file(
            &release.dir.join("deploy-go-agent.service"),
            "text/plain; charset=utf-8",
            "deploy-go-agent.service",
            request_id.as_str(),
        )
        .await
}

async fn download_component_unit(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path((version, component)): Path<(String, String)>,
) -> ApiResult<Response> {
    let installation = state.agent_installation().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_installation_unavailable",
            "Agent 发布配置尚未就绪",
            request_id.as_str(),
        )
    })?;
    let release = installation
        .find_release(&version)
        .map_err(|_| ApiError::internal(request_id.as_str()))?
        .ok_or_else(|| ApiError::not_found(request_id.as_str()))?;
    let filename = match component.as_str() {
        "agent" => "deploy-go-agent.service",
        "runner" => "deploy-go-agent-runner.service",
        "executor" => "deploy-go-agent-executor.service",
        "updater" => "deploy-go-agent-updater.service",
        _ => return Err(ApiError::not_found(request_id.as_str())),
    };
    installation
        .serve_file(
            &release.dir.join(filename),
            "text/plain; charset=utf-8",
            filename,
            request_id.as_str(),
        )
        .await
}

async fn download_executor_config(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(version): Path<String>,
) -> ApiResult<Response> {
    let installation = state.agent_installation().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_installation_unavailable",
            "Agent 发布配置尚未就绪",
            request_id.as_str(),
        )
    })?;
    let release = installation
        .find_release(&version)
        .map_err(|_| ApiError::internal(request_id.as_str()))?
        .ok_or_else(|| ApiError::not_found(request_id.as_str()))?;
    installation
        .serve_file(
            &release.dir.join("executor.json.in"),
            "application/json; charset=utf-8",
            "executor.json.in",
            request_id.as_str(),
        )
        .await
}

#[utoipa::path(operation_id = "agent_releases_list", get, path = "/api/v1/agent/releases", responses((status = 200, body = AgentReleaseListResponse), (status = 401, body = crate::error::ErrorResponse), (status = 403, body = crate::error::ErrorResponse), (status = 503, body = crate::error::ErrorResponse)))]
pub(crate) async fn list_releases(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    actor: AuthUser,
) -> ApiResult<Json<AgentReleaseListResponse>> {
    actor.require_administrator(request_id.as_str())?;
    let installation = state.agent_installation().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_installation_unavailable",
            "Agent 发布配置尚未就绪",
            request_id.as_str(),
        )
    })?;
    let releases = installation
        .list_releases()
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
    let current = installation
        .current()
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
    Ok(Json(AgentReleaseListResponse {
        current_version: current.as_ref().map(|release| release.version.clone()),
        items: releases
            .into_iter()
            .map(|release| AgentReleaseResponse {
                active: current
                    .as_ref()
                    .is_some_and(|current| current.version == release.version),
                version: release.version,
                protocol_minimum: release.manifest["protocol"]["minimum"]
                    .as_u64()
                    .unwrap_or_default(),
                protocol_maximum: release.manifest["protocol"]["maximum"]
                    .as_u64()
                    .unwrap_or_default(),
            })
            .collect(),
    }))
}

#[utoipa::path(operation_id = "agent_releases_delete", delete, path = "/api/v1/agent/releases/{version}", params(("version" = String, Path)), responses((status = 204), (status = 401, body = crate::error::ErrorResponse), (status = 403, body = crate::error::ErrorResponse), (status = 404, body = crate::error::ErrorResponse), (status = 409, body = crate::error::ErrorResponse), (status = 503, body = crate::error::ErrorResponse)))]
pub(crate) async fn delete_release(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(version): Path<String>,
    actor: AuthUser,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    actor.require_administrator(request_id.as_str())?;
    actor.verify_csrf(&headers, request_id.as_str())?;
    let installation = state.agent_installation().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_installation_unavailable",
            "Agent 发布配置尚未就绪",
            request_id.as_str(),
        )
    })?;
    let release = installation
        .find_release(&version)
        .map_err(|_| ApiError::internal(request_id.as_str()))?
        .ok_or_else(|| ApiError::not_found(request_id.as_str()))?;
    if release.version == installation.api_version {
        return Err(ApiError::conflict(
            "agent_release_current",
            "当前 API 版本对应的 Agent 发布物不能清理",
            request_id.as_str(),
        ));
    }
    tokio::fs::remove_dir_all(&release.dir)
        .await
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
    let mut transaction = state
        .pool()
        .begin()
        .await
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
    audit::record(
        &mut transaction,
        Some(&actor.id),
        "agent_release.delete",
        "agent_release",
        &release.version,
        request_id.as_str(),
        json!({"version": release.version}),
    )
    .await
    .map_err(|_| ApiError::internal(request_id.as_str()))?;
    transaction
        .commit()
        .await
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(operation_id = "agents_revoke", post, path = "/api/v1/agents/{agent_id}/revoke", params(("agent_id" = String, Path)), responses((status = 204), (status = 401, body = crate::error::ErrorResponse), (status = 403, body = crate::error::ErrorResponse), (status = 404, body = crate::error::ErrorResponse)))]
pub(crate) async fn revoke(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(agent_id): Path<String>,
    actor: AuthUser,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    actor.require_administrator(request_id.as_str())?;
    actor.verify_csrf(&headers, request_id.as_str())?;
    let now = chrono::Utc::now().to_rfc3339();
    let mut transaction = state
        .pool()
        .begin()
        .await
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
    let agent: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT node_id,revoked_at FROM agents WHERE id=?")
            .bind(&agent_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|_| ApiError::internal(request_id.as_str()))?;
    let Some((node_id, revoked_at)) = agent else {
        return Err(ApiError::not_found(request_id.as_str()));
    };
    if revoked_at.is_none() {
        sqlx::query("UPDATE agents SET revoked_at=?,updated_at=?,version=version+1 WHERE id=?")
            .bind(&now)
            .bind(&now)
            .bind(&agent_id)
            .execute(&mut *transaction)
            .await
            .map_err(|_| ApiError::internal(request_id.as_str()))?;
        sqlx::query("UPDATE agent_enrollment_tokens SET revoked_at=COALESCE(revoked_at,?) WHERE agent_id=? AND consumed_at IS NULL")
            .bind(&now)
            .bind(&agent_id)
            .execute(&mut *transaction)
            .await
            .map_err(|_| ApiError::internal(request_id.as_str()))?;
        sqlx::query("UPDATE agent_credential_families SET revoked_at=COALESCE(revoked_at,?),revoke_reason=COALESCE(revoke_reason,'administrator_revoked') WHERE agent_id=?")
            .bind(&now)
            .bind(&agent_id)
            .execute(&mut *transaction)
            .await
            .map_err(|_| ApiError::internal(request_id.as_str()))?;
        sqlx::query("UPDATE agent_refresh_credentials SET revoked_at=COALESCE(revoked_at,?) WHERE family_id IN (SELECT id FROM agent_credential_families WHERE agent_id=?)")
            .bind(&now)
            .bind(&agent_id)
            .execute(&mut *transaction)
            .await
            .map_err(|_| ApiError::internal(request_id.as_str()))?;
        sqlx::query(
            "UPDATE agent_access_sessions SET revoked_at=COALESCE(revoked_at,?) WHERE agent_id=?",
        )
        .bind(&now)
        .bind(&agent_id)
        .execute(&mut *transaction)
        .await
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
        crate::terminals::store::close_sessions_for_agent_in(
            &mut transaction,
            &agent_id,
            "agent_identity_revoked",
        )
        .await
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
        sqlx::query("UPDATE nodes SET status='offline',updated_at=?,version=version+1 WHERE id=? AND status!='disabled'")
            .bind(&now)
            .bind(node_id)
            .execute(&mut *transaction)
            .await
            .map_err(|_| ApiError::internal(request_id.as_str()))?;
        audit::record(
            &mut transaction,
            Some(&actor.id),
            "agent.revoke",
            "agent",
            &agent_id,
            request_id.as_str(),
            json!({}),
        )
        .await
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
    }
    transaction
        .commit()
        .await
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
    state
        .terminal_connections()
        .authorization_revoked_for_agent(&state, &agent_id, "agent_identity_revoked")
        .await;
    state.agent_connections().disconnect(&agent_id);
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(operation_id = "agents_create", post, path = "/api/v1/agents", request_body = CreateAgentRequest, responses((status = 201, body = AgentEnrollmentResponse), (status = 401, body = crate::error::ErrorResponse), (status = 403, body = crate::error::ErrorResponse), (status = 409, body = crate::error::ErrorResponse), (status = 422, body = crate::error::ErrorResponse)))]
pub(crate) async fn create(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    actor: AuthUser,
    headers: HeaderMap,
    crate::http::ApiJson(payload): crate::http::ApiJson<CreateAgentRequest>,
) -> ApiResult<impl IntoResponse> {
    actor.require_administrator(request_id.as_str())?;
    actor.verify_csrf(&headers, request_id.as_str())?;
    if !ENVIRONMENTS.contains(&payload.environment.as_str()) {
        return Err(ApiError::validation(
            "环境必须是 dev、test、staging、prod 之一",
            request_id.as_str(),
        ));
    }
    let installation = state.agent_installation().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_installation_unavailable",
            "Agent 发布配置尚未就绪",
            request_id.as_str(),
        )
    })?;
    let mut transaction = state
        .pool()
        .begin()
        .await
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
    let (agent_id, node_id) = if let Some(node_id) = payload.node_id.as_deref() {
        store::bind_existing_node_in(&mut transaction, node_id, &payload.environment)
            .await
            .map_err(|error| map_create_error(error, request_id.as_str()))?
    } else {
        store::create_with_node_in(&mut transaction, &payload.name, &payload.environment)
            .await
            .map_err(|error| map_create_error(error, request_id.as_str()))?
    };
    let node_name: String = sqlx::query_scalar("SELECT name FROM nodes WHERE id=?")
        .bind(&node_id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
    let enrollment = auth::issue_enrollment(&mut transaction, &agent_id, Some(actor.id.as_str()))
        .await
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
    audit::record(
        &mut transaction,
        Some(&actor.id),
        "agent.create",
        "agent",
        &agent_id,
        request_id.as_str(),
        json!({"node_id":node_id,"name":node_name,"environment":payload.environment,"existing_node":payload.node_id.is_some()}),
    )
    .await
    .map_err(|_| ApiError::internal(request_id.as_str()))?;
    transaction
        .commit()
        .await
        .map_err(|_| ApiError::internal(request_id.as_str()))?;
    let release = installation.current_or_unavailable(request_id.as_str())?;
    let capability_public_key = state
        .terminal_signer()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "terminal_capability_unavailable",
                "终端授权签名器未配置",
                request_id.as_str(),
            )
        })?
        .public_key_base64();
    let release_public_key = state
        .release_signer()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "release_authorization_unavailable",
                "特权发布授权签名器未配置",
                request_id.as_str(),
            )
        })?
        .public_key_base64();
    let install_command = installation.command(
        &release,
        &agent_id,
        &node_id,
        &capability_public_key,
        &release_public_key,
        &enrollment.token,
        false,
    );
    Ok((
        StatusCode::CREATED,
        Json(AgentEnrollmentResponse {
            agent: AgentResponse {
                id: agent_id,
                node_id,
                name: node_name,
                environment: payload.environment,
                status: "offline".to_owned(),
                protocol_version: None,
                registered_at: None,
                last_seen_at: None,
                agent_version: None,
                hostname: None,
                architecture: None,
                agent_upgrade: None,
                concurrent_deployments_enabled: false,
                revoked_at: None,
                created_at: chrono::Utc::now().to_rfc3339(),
            },
            install_command,
            enrollment_token: enrollment.token,
            enrollment_expires_at: enrollment.expires_at,
        }),
    ))
}

fn map_create_error(error: store::CreateAgentError, request_id: &str) -> ApiError {
    match error {
        store::CreateAgentError::InvalidName => {
            ApiError::validation("Agent 名称格式不正确", request_id)
        }
        store::CreateAgentError::NameConflict => {
            ApiError::conflict("agent_name_conflict", "Agent 名称已存在", request_id)
        }
        store::CreateAgentError::NodeNotFound => ApiError::not_found(request_id),
        store::CreateAgentError::NodeAlreadyBound => {
            ApiError::conflict("node_agent_conflict", "节点已经关联 Agent", request_id)
        }
        store::CreateAgentError::Database(_) => ApiError::internal(request_id),
    }
}

fn supports_install_command(manifest: &serde_json::Value) -> bool {
    matches!(manifest["schema_version"].as_u64(), Some(3) | Some(4))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{AgentInstallation, AgentInstallationError, Sha256, supports_install_command};
    use sha2::Digest;

    #[test]
    fn install_command_accepts_paired_v4_release() {
        assert!(supports_install_command(
            &serde_json::json!({"schema_version": 4})
        ));
        assert!(supports_install_command(
            &serde_json::json!({"schema_version": 3})
        ));
        assert!(!supports_install_command(
            &serde_json::json!({"schema_version": 2})
        ));
    }

    #[test]
    fn rejects_legacy_v1_release() {
        let manifest = serde_json::json!({
            "schema_version": 1,
            "agent_version": "0.0.9",
            "protocol": {"minimum": 1, "maximum": 5},
            "systemd_unit": {
                "url": "https://release.example.test/deploy-go-agent.service",
                "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            },
            "artifacts": [
                {
                    "os": "linux",
                    "architecture": "x86_64",
                    "url": "https://release.example.test/deploy-go-agent-linux-x86_64",
                    "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                },
                {
                    "os": "linux",
                    "architecture": "aarch64",
                    "url": "https://release.example.test/deploy-go-agent-linux-aarch64",
                    "sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                }
            ]
        });
        let release_dir = std::env::temp_dir().join(format!(
            "deploy-go-agent-legacy-release-test-{}",
            std::process::id()
        ));
        let version_dir = release_dir.join("0.0.9");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("deploy-go-agent-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let error = AgentInstallation::from_dir(
            "https://deploy.example.test".parse().unwrap(),
            release_dir.clone(),
        )
        .unwrap_err();
        std::fs::remove_dir_all(release_dir).unwrap();
        assert!(matches!(
            error,
            AgentInstallationError::IncompatibleProtocol
        ));
    }

    #[test]
    fn rejects_manifest_outside_current_protocol_range() {
        let mut manifest: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../agent/tests/fixtures/release/0.1.0/deploy-go-agent-manifest.json"
        ))
        .unwrap();
        let unsupported = deploy_go_agent_protocol::PROTOCOL_VERSION + 1;
        manifest["protocol"] =
            serde_json::json!({"minimum": unsupported, "maximum": unsupported + 1});
        let release_dir = std::env::temp_dir().join(format!(
            "deploy-go-agent-release-test-{}",
            std::process::id()
        ));
        let version_dir = release_dir.join("0.1.0");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("deploy-go-agent-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let error = AgentInstallation::from_dir(
            "https://deploy.example.test".parse().unwrap(),
            release_dir.clone(),
        )
        .unwrap_err();
        std::fs::remove_dir_all(release_dir).unwrap();

        assert!(matches!(
            error,
            AgentInstallationError::IncompatibleProtocol
        ));
    }

    #[test]
    fn accepts_v3_manifest_without_pairing_protocol_fields() {
        let mut manifest: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../agent/tests/fixtures/release/0.1.0/deploy-go-agent-manifest.json"
        ))
        .unwrap();
        let object = manifest.as_object_mut().unwrap();
        object.remove("runner_protocol");
        object.remove("executor_protocol");

        let release_dir = std::env::temp_dir().join(format!(
            "deploy-go-agent-legacy-v3-release-test-{}",
            std::process::id()
        ));
        let version_dir = release_dir.join("0.1.0");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("deploy-go-agent-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let installation = AgentInstallation::from_dir(
            "https://deploy.example.test".parse().unwrap(),
            release_dir.clone(),
        )
        .unwrap();
        assert_eq!(installation.list_releases().unwrap().len(), 1);
        std::fs::remove_dir_all(release_dir).unwrap();
    }

    #[test]
    fn upgrade_target_digest_matches_the_served_manifest() {
        let installation = AgentInstallation::from_dir(
            "https://deploy.example.test".parse().unwrap(),
            PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../agent/tests/fixtures/release"
            )),
        )
        .unwrap()
        // fixture 目录里最新的 schema v4 发布版本；不能绑定包版本，否则每次升版本都会失效。
        .with_api_version("0.3.20".to_owned());
        let (version, digest) = installation.current_upgrade_target().unwrap().unwrap();
        assert_eq!(version, "0.3.20");
        let release = installation.current().unwrap().unwrap();
        let served = serde_json::to_vec(&installation.api_manifest(&release)).unwrap();
        assert_eq!(digest, format!("sha256:{:x}", Sha256::digest(served)));
    }

    #[test]
    fn ignores_hidden_backup_releases_with_an_incompatible_protocol() {
        let release_dir = std::env::temp_dir().join(format!(
            "deploy-go-agent-hidden-backup-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&release_dir);
        let current_dir = release_dir.join("0.2.0");
        let legacy_dir = release_dir.join("0.1.0");
        let backup_dir = release_dir.join(".0.2.0.backup-test");
        std::fs::create_dir_all(&current_dir).unwrap();
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::create_dir_all(&backup_dir).unwrap();

        let current: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../agent/tests/fixtures/release/0.2.0/deploy-go-agent-manifest.json"
        ))
        .unwrap();
        let mut backup = current.clone();
        backup["protocol"] = serde_json::json!({"minimum": 1, "maximum": 9});
        let mut legacy = current.clone();
        legacy["protocol"] = serde_json::json!({"minimum": 1, "maximum": 6});
        std::fs::write(
            current_dir.join("deploy-go-agent-manifest.json"),
            serde_json::to_vec(&current).unwrap(),
        )
        .unwrap();
        std::fs::write(
            legacy_dir.join("deploy-go-agent-manifest.json"),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        std::fs::write(
            backup_dir.join("deploy-go-agent-manifest.json"),
            serde_json::to_vec(&backup).unwrap(),
        )
        .unwrap();

        let installation = AgentInstallation::from_dir(
            "https://deploy.example.test".parse().unwrap(),
            release_dir.clone(),
        )
        .unwrap();
        assert_eq!(installation.list_releases().unwrap().len(), 1);
        std::fs::remove_dir_all(release_dir).unwrap();
    }
}
