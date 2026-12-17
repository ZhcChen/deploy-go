use std::{fmt, sync::Arc};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Mutex;
use ulid::Ulid;
use url::Url;

use crate::credential_store::{
    AgentCredentials, CredentialError, CredentialStore, PendingRotation,
};
use crate::http_client::new_agent_client;

#[derive(Clone)]
pub struct PreparedAccess {
    pub access_token: String,
    pub access_expires_at: String,
    pub rotation_id: Option<String>,
}

impl fmt::Debug for PreparedAccess {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedAccess")
            .field("access_token", &"[REDACTED]")
            .field("access_expires_at", &self.access_expires_at)
            .field("rotation_id", &self.rotation_id)
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum TokenRefreshError {
    #[error("Agent 凭证文件无效")]
    Credential(#[from] CredentialError),
    #[error("Agent token 刷新请求失败")]
    Transport,
    #[error("Agent token 刷新返回 HTTP {0}")]
    HttpStatus(u16),
    #[error("Agent token 刷新被拒绝")]
    Rejected,
    #[error("Agent token 刷新响应无效")]
    InvalidResponse,
    #[error("Agent token 轮换状态冲突")]
    StateConflict,
}

#[async_trait]
pub trait AccessProvider: Send + Sync {
    async fn prepare(&self) -> Result<PreparedAccess, TokenRefreshError>;
    async fn commit(&self, rotation_id: &str) -> Result<(), TokenRefreshError>;
}

#[async_trait]
pub trait TokenRefresher: Send + Sync {
    async fn refresh(
        &self,
        refresh_token: &str,
        rotation_id: &str,
    ) -> Result<TokenPair, TokenRefreshError>;
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenPair {
    pub agent_id: String,
    pub rotation_id: String,
    pub access_token: String,
    pub access_expires_at: String,
    pub refresh_token: String,
    pub refresh_expires_at: String,
}

impl fmt::Debug for TokenPair {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TokenPair")
            .field("agent_id", &self.agent_id)
            .field("rotation_id", &self.rotation_id)
            .field("access_token", &"[REDACTED]")
            .field("access_expires_at", &self.access_expires_at)
            .field("refresh_token", &"[REDACTED]")
            .field("refresh_expires_at", &self.refresh_expires_at)
            .finish()
    }
}

#[derive(Clone)]
pub struct HttpTokenRefresher {
    client: reqwest::Client,
    endpoint: Url,
}

#[derive(Serialize)]
struct RefreshBody<'a> {
    refresh_token: &'a str,
    rotation_id: &'a str,
}

impl HttpTokenRefresher {
    pub fn new(endpoint: Url) -> Self {
        Self::with_client(
            endpoint,
            new_agent_client(std::time::Duration::from_secs(15)),
        )
    }

    pub fn with_client(endpoint: Url, client: reqwest::Client) -> Self {
        Self { client, endpoint }
    }
}

#[async_trait]
impl TokenRefresher for HttpTokenRefresher {
    async fn refresh(
        &self,
        refresh_token: &str,
        rotation_id: &str,
    ) -> Result<TokenPair, TokenRefreshError> {
        let response = self
            .client
            .post(self.endpoint.clone())
            .json(&RefreshBody {
                refresh_token,
                rotation_id,
            })
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await
            .map_err(|_| TokenRefreshError::Transport)?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(TokenRefreshError::Rejected);
        }
        if !response.status().is_success() {
            return Err(TokenRefreshError::HttpStatus(response.status().as_u16()));
        }
        response
            .json()
            .await
            .map_err(|_| TokenRefreshError::InvalidResponse)
    }
}

pub struct CredentialAccessProvider {
    store: Arc<dyn CredentialPersistence>,
    refresher: Arc<dyn TokenRefresher>,
    state_lock: Arc<Mutex<()>>,
}

trait CredentialPersistence: Send + Sync {
    fn load(&self) -> Result<AgentCredentials, CredentialError>;
    fn store(&self, credentials: &AgentCredentials) -> Result<(), CredentialError>;
}

impl CredentialPersistence for CredentialStore {
    fn load(&self) -> Result<AgentCredentials, CredentialError> {
        CredentialStore::load(self)
    }

    fn store(&self, credentials: &AgentCredentials) -> Result<(), CredentialError> {
        CredentialStore::store(self, credentials)
    }
}

impl CredentialAccessProvider {
    pub fn new(store: CredentialStore, refresher: Arc<dyn TokenRefresher>) -> Self {
        Self {
            store: Arc::new(store),
            refresher,
            state_lock: Arc::new(Mutex::new(())),
        }
    }
}

#[async_trait]
impl AccessProvider for CredentialAccessProvider {
    async fn prepare(&self) -> Result<PreparedAccess, TokenRefreshError> {
        // 调用方可能带超时（如运行日志投递）。若在 HTTP 刷新途中取消，锁会提前释放、
        // 服务端仍在处理旧请求，下一个调用方会用同一 refresh token 再发一次，迟到的一方
        // 会被判为复用并撤销整个凭证族。因此刷新在独立任务中持锁完成，结果落盘后由
        // 后续调用方从待确认缓存取用；调用方取消只放弃等待，不中断刷新。
        let store = Arc::clone(&self.store);
        let refresher = Arc::clone(&self.refresher);
        let state_lock = Arc::clone(&self.state_lock);
        tokio::spawn(async move {
            let _guard = state_lock.lock_owned().await;
            prepare_locked(store.as_ref(), refresher.as_ref()).await
        })
        .await
        .map_err(|_| TokenRefreshError::StateConflict)?
    }

    async fn commit(&self, rotation_id: &str) -> Result<(), TokenRefreshError> {
        let _guard = self.state_lock.lock().await;
        let credentials = self.store.load()?;
        let pending = credentials
            .pending_rotation
            .as_ref()
            .filter(|pending| pending.rotation_id == rotation_id)
            .ok_or(TokenRefreshError::StateConflict)?;
        let next_refresh_token = pending
            .next_refresh_token
            .clone()
            .ok_or(TokenRefreshError::StateConflict)?;
        self.store.store(&AgentCredentials {
            agent_id: credentials.agent_id,
            refresh_token: next_refresh_token,
            pending_rotation: None,
        })?;
        Ok(())
    }
}

/// 必须在持有 `state_lock` 时调用。
async fn prepare_locked(
    store: &dyn CredentialPersistence,
    refresher: &dyn TokenRefresher,
) -> Result<PreparedAccess, TokenRefreshError> {
    let mut credentials = store.load()?;
    if let Some(access) = cached_pending_access(&credentials)? {
        return Ok(access);
    }
    if let Some(next_refresh_token) = credentials
        .pending_rotation
        .as_ref()
        .and_then(|pending| pending.next_refresh_token.clone())
    {
        // 服务端已签发 successor，重试旧 token 会吊销整个 credential family。
        credentials = AgentCredentials {
            agent_id: credentials.agent_id,
            refresh_token: next_refresh_token,
            pending_rotation: None,
        };
        store.store(&credentials)?;
    }
    if credentials.pending_rotation.is_none() {
        credentials.pending_rotation = Some(PendingRotation {
            rotation_id: format!("rotation_{}", Ulid::new()),
            next_refresh_token: None,
            access_token: None,
            access_expires_at: None,
        });
        store.store(&credentials)?;
    }
    let rotation_id = credentials
        .pending_rotation
        .as_ref()
        .ok_or(TokenRefreshError::StateConflict)?
        .rotation_id
        .clone();
    let pair = refresher
        .refresh(&credentials.refresh_token, &rotation_id)
        .await?;
    validate_pair(
        &credentials,
        credentials
            .pending_rotation
            .as_ref()
            .ok_or(TokenRefreshError::StateConflict)?,
        &pair,
    )?;
    let mut updated = credentials.clone();
    let pending = updated
        .pending_rotation
        .as_mut()
        .ok_or(TokenRefreshError::StateConflict)?;
    if let Some(expected) = &pending.next_refresh_token
        && expected != &pair.refresh_token
    {
        return Err(TokenRefreshError::StateConflict);
    }
    pending.next_refresh_token = Some(pair.refresh_token.clone());
    pending.access_token = Some(pair.access_token.clone());
    pending.access_expires_at = Some(pair.access_expires_at.clone());
    store.store(&updated)?;
    Ok(PreparedAccess {
        access_token: pair.access_token,
        access_expires_at: pair.access_expires_at,
        rotation_id: Some(rotation_id),
    })
}

fn cached_pending_access(
    credentials: &AgentCredentials,
) -> Result<Option<PreparedAccess>, TokenRefreshError> {
    let Some(pending) = credentials.pending_rotation.as_ref() else {
        return Ok(None);
    };
    let (Some(access_token), Some(access_expires_at)) = (
        pending.access_token.as_ref(),
        pending.access_expires_at.as_ref(),
    ) else {
        return Ok(None);
    };
    let expires_at = DateTime::parse_from_rfc3339(access_expires_at)
        .map_err(|_| TokenRefreshError::StateConflict)?;
    if expires_at <= Utc::now() {
        return Ok(None);
    }
    Ok(Some(PreparedAccess {
        access_token: access_token.clone(),
        access_expires_at: access_expires_at.clone(),
        rotation_id: Some(pending.rotation_id.clone()),
    }))
}

fn validate_pair(
    credentials: &AgentCredentials,
    pending: &PendingRotation,
    pair: &TokenPair,
) -> Result<(), TokenRefreshError> {
    let access_expiry = DateTime::parse_from_rfc3339(&pair.access_expires_at)
        .map_err(|_| TokenRefreshError::InvalidResponse)?;
    let refresh_expiry = DateTime::parse_from_rfc3339(&pair.refresh_expires_at)
        .map_err(|_| TokenRefreshError::InvalidResponse)?;
    if pair.agent_id != credentials.agent_id
        || pair.rotation_id != pending.rotation_id
        || pair.access_token.len() < 32
        || pair.refresh_token.len() < 32
        || pair.access_token.chars().any(char::is_whitespace)
        || pair.refresh_token.chars().any(char::is_whitespace)
        || access_expiry <= Utc::now()
        || refresh_expiry <= Utc::now()
    {
        return Err(TokenRefreshError::InvalidResponse);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    struct FailingStore {
        credentials: AgentCredentials,
    }

    impl CredentialPersistence for FailingStore {
        fn load(&self) -> Result<AgentCredentials, CredentialError> {
            Ok(self.credentials.clone())
        }

        fn store(&self, _: &AgentCredentials) -> Result<(), CredentialError> {
            Err(CredentialError::Io(io::Error::other("store failed")))
        }
    }

    struct NeverCalledRefresher;

    #[async_trait]
    impl TokenRefresher for NeverCalledRefresher {
        async fn refresh(&self, _: &str, _: &str) -> Result<TokenPair, TokenRefreshError> {
            panic!("本地提交失败时不得请求 refresh")
        }
    }

    #[tokio::test]
    async fn pending_successor_is_not_refreshed_when_local_commit_fails() {
        let provider = CredentialAccessProvider {
            store: Arc::new(FailingStore {
                credentials: AgentCredentials {
                    agent_id: "agent_01".to_owned(),
                    refresh_token: "refresh_old_012345678901234567890123456789".to_owned(),
                    pending_rotation: Some(PendingRotation {
                        rotation_id: "rotation_00000001".to_owned(),
                        next_refresh_token: Some(
                            "refresh_new_012345678901234567890123456789".to_owned(),
                        ),
                        access_token: None,
                        access_expires_at: None,
                    }),
                },
            }),
            refresher: Arc::new(NeverCalledRefresher),
            state_lock: Arc::new(Mutex::new(())),
        };

        assert!(matches!(
            provider.prepare().await,
            Err(TokenRefreshError::Credential(CredentialError::Io(_)))
        ));
    }
    struct MemoryStore {
        credentials: std::sync::Mutex<AgentCredentials>,
    }

    impl CredentialPersistence for MemoryStore {
        fn load(&self) -> Result<AgentCredentials, CredentialError> {
            Ok(self.credentials.lock().unwrap().clone())
        }

        fn store(&self, credentials: &AgentCredentials) -> Result<(), CredentialError> {
            *self.credentials.lock().unwrap() = credentials.clone();
            Ok(())
        }
    }

    /// 模拟服务端等写锁：请求发出后阻塞，直到测试放行。
    struct GatedRefresher {
        calls: std::sync::atomic::AtomicUsize,
        started: tokio::sync::Notify,
        release: tokio::sync::Semaphore,
    }

    #[async_trait]
    impl TokenRefresher for GatedRefresher {
        async fn refresh(
            &self,
            refresh_token: &str,
            rotation_id: &str,
        ) -> Result<TokenPair, TokenRefreshError> {
            assert_eq!(refresh_token, "refresh_old_012345678901234567890123456789");
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.started.notify_one();
            let _permit = self.release.acquire().await.unwrap();
            Ok(TokenPair {
                agent_id: "agent_01".to_owned(),
                rotation_id: rotation_id.to_owned(),
                access_token: "access_new_0123456789012345678901234567890".to_owned(),
                access_expires_at: (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339(),
                refresh_token: "refresh_new_012345678901234567890123456789".to_owned(),
                refresh_expires_at: (Utc::now() + chrono::Duration::days(90)).to_rfc3339(),
            })
        }
    }

    #[tokio::test]
    async fn cancelled_caller_does_not_cause_a_second_refresh_with_the_same_token() {
        let refresher = Arc::new(GatedRefresher {
            calls: std::sync::atomic::AtomicUsize::new(0),
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        });
        let provider = CredentialAccessProvider {
            store: Arc::new(MemoryStore {
                credentials: std::sync::Mutex::new(AgentCredentials {
                    agent_id: "agent_01".to_owned(),
                    refresh_token: "refresh_old_012345678901234567890123456789".to_owned(),
                    pending_rotation: None,
                }),
            }),
            refresher: refresher.clone(),
            state_lock: Arc::new(Mutex::new(())),
        };

        // 带超时的调用方（如运行日志投递）在 HTTP 刷新途中放弃等待。
        let started = refresher.started.notified();
        let cancelled =
            tokio::time::timeout(std::time::Duration::from_millis(50), provider.prepare()).await;
        assert!(cancelled.is_err());
        started.await;

        // 另一个调用方紧接着请求访问凭证，此时第一次刷新仍在途。
        let second = tokio::spawn({
            let provider = Arc::new(provider);
            async move { provider.prepare().await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(refresher.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        refresher.release.add_permits(1);
        let access = second.await.unwrap().unwrap();
        assert_eq!(
            access.access_token,
            "access_new_0123456789012345678901234567890"
        );
        assert_eq!(
            refresher.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "被取消的刷新必须继续完成并被复用，不能再用同一 refresh token 发起第二次刷新"
        );
    }
}
