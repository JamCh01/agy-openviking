//! Clean-room HTTP REST client for `OpenViking` (`/health`, `/api/v1/*`, and `/mcp` probes).

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE, USER_AGENT,
};
use reqwest::{Certificate, Client, ClientBuilder, RequestBuilder, Response};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use url::Url;

use crate::config::ResolvedConfig;
use crate::wire::{
    OvAddMessageRequest, OvApiError, OvArchiveRetry, OvArchiveRetryRequest,
    OvBatchAddMessagesRequest, OvCommitRequest, OvContextEntry, OvContextSearchRequest,
    OvCreateSessionRequest, OvEnvelope, OvFindRequest, OvFsEntry, OvHealthResponse,
    OvLegacyRecallRequest, OvMatchedItem, OvRuleSearchRequest, OvSearchResult,
    OvSessionConfigRequest, OvSessionMeta, OvSkillItem, OvSkillList, OvSystemStatusResult, OvTask,
};

/// Errors returned by `OpenViking` HTTP operations.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("network or timeout error: {0}")]
    Transport(#[from] reqwest::Error),

    #[error("HTTP {status}: {message}")]
    HttpStatus {
        status: u16,
        code: Option<String>,
        message: String,
        /// The server marked the error `details.retryable` (a 409 conflict worth retrying).
        retryable: bool,
    },

    #[error("invalid JSON response: {0}")]
    InvalidJson(String),

    /// A 2xx reply that is not an `OpenViking` JSON envelope, such as a gateway or SSO login
    /// page. The write did not reach `OpenViking`, so it must not count as delivered.
    #[error("HTTP {status} without an OpenViking JSON envelope: {preview}")]
    UnexpectedBody { status: u16, preview: String },
}

impl ClientError {
    /// Returns `true` when a failed session write should be preserved in the offline WAL
    /// (network/timeout errors, HTTP 401/403 credential errors awaiting remediation, HTTP 408,
    /// 429, 5xx, a 409 the server marked `details.retryable`, or a 2xx page from something
    /// other than `OpenViking`).
    #[must_use]
    pub fn should_queue_to_wal(&self) -> bool {
        match self {
            ClientError::Transport(_) | ClientError::UnexpectedBody { .. } => true,
            ClientError::HttpStatus {
                status, retryable, ..
            } => {
                matches!(*status, 401 | 403 | 408 | 429)
                    || *status >= 500
                    || (*status == 409 && *retryable)
            }
            ClientError::InvalidJson(_) => false,
        }
    }

    /// Returns the upstream HTTP status code when available.
    #[must_use]
    pub fn status_code(&self) -> Option<u16> {
        match self {
            ClientError::HttpStatus { status, .. } => Some(*status),
            ClientError::Transport(_)
            | ClientError::InvalidJson(_)
            | ClientError::UnexpectedBody { .. } => None,
        }
    }

    /// Whether `OpenViking` itself said that it does not have the session or file. The 404 page
    /// of a proxy says nothing about it. Nor does the server's answer to a path it does not know,
    /// which has the same code and the message `Not Found`.
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            ClientError::HttpStatus { status: 404, code: Some(code), message, .. }
                if code == "NOT_FOUND" && message != "Not Found"
        )
    }
}

/// Whether a server version such as `v0.5.8` or `0.5.7.dev44` is at least `min`; only the
/// release part counts, and an unreadable version does not qualify.
#[must_use]
pub fn server_at_least(version: &str, min: (u64, u64, u64)) -> bool {
    let mut parts = version
        .trim()
        .trim_start_matches(['v', 'V'])
        .split('.')
        .map(|part| {
            part.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse::<u64>()
                .ok()
        });
    let mut next = || parts.next().flatten();
    match (next(), next(), next()) {
        (Some(major), Some(minor), patch) => (major, minor, patch.unwrap_or(0)) >= min,
        _ => false,
    }
}

/// Measured outcome of a `GET /health` check.
#[derive(Debug, Clone)]
pub struct HealthProbe {
    pub response: OvHealthResponse,
    pub latency_ms: u128,
}

/// `OpenViking` HTTP REST client.
///
/// Hooks run once per prompt, and reading the macOS keychain costs about 120 ms, so requests
/// start on the bundled Mozilla roots plus the extra CA bundle. A certificate those cannot
/// verify retries once on a client that adds the operating system's trust store; later
/// requests of this process stay on it.
#[derive(Clone)]
pub struct OvClient {
    http: Client,
    with_system_store: Arc<OnceLock<Option<Client>>>,
    cfg: ResolvedConfig,
}

impl OvClient {
    /// Constructs a new `OvClient` on the shared rustls configuration.
    pub fn try_new(cfg: ResolvedConfig) -> Result<Self, ClientError> {
        let http = Self::configure(tls_client_builder(&cfg, false), &cfg).build()?;
        Ok(Self {
            http,
            with_system_store: Arc::new(OnceLock::new()),
            cfg,
        })
    }

    /// The configuration this client was built from.
    #[must_use]
    pub fn config(&self) -> &ResolvedConfig {
        &self.cfg
    }

    fn configure(builder: ClientBuilder, cfg: &ResolvedConfig) -> ClientBuilder {
        builder
            .connect_timeout(Duration::from_millis(cfg.timeout_ms.min(5_000)))
            .timeout(Duration::from_millis(cfg.timeout_ms))
    }

    /// Sends `request`, retrying once with the system trust store after a certificate failure.
    /// Both attempts together have the time that the caller gave the request.
    async fn execute(&self, request: RequestBuilder) -> reqwest::Result<Response> {
        let started = Instant::now();
        let request = request.build()?;
        if let Some(Some(upgraded)) = self.with_system_store.get() {
            return upgraded.execute(request).await;
        }
        let retry = request.try_clone();
        let result = self.http.execute(request).await;
        let Err(ref err) = result else {
            return result;
        };
        if !self.cfg.uses_https() || !is_certificate_error(err) {
            return result;
        }
        let upgraded = self.with_system_store.get_or_init(|| {
            let client = Self::configure(tls_client_builder(&self.cfg, true), &self.cfg).build();
            self.cfg.log_debug(
                "client",
                "system_trust_store",
                json!({ "error": client.as_ref().err().map(ToString::to_string) }),
            );
            client.ok()
        });
        match (upgraded, retry) {
            (Some(client), Some(mut request)) => {
                let limit = request.timeout().copied();
                let limit = limit.unwrap_or(Duration::from_millis(self.cfg.timeout_ms));
                *request.timeout_mut() = Some(limit.saturating_sub(started.elapsed()));
                client.execute(request).await
            }
            _ => result,
        }
    }

    /// Builds the standard `OpenViking` authentication and actor headers for this configuration.
    #[must_use]
    pub fn default_headers(&self) -> HeaderMap {
        build_ov_headers(&self.cfg, ActorPeer::Always)
    }

    /// Probes `GET /health` and measures round-trip latency.
    pub async fn health(&self, timeout: Duration) -> Result<HealthProbe, ClientError> {
        let url = format!("{}/health", self.cfg.base_url);
        let start = Instant::now();
        let resp = self
            .http
            .get(&url)
            .headers(self.default_headers())
            .timeout(timeout)
            .send_on(self)
            .await?;
        let latency_ms = start.elapsed().as_millis();
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(parse_http_error(status.as_u16(), &text));
        }
        let response: OvHealthResponse = serde_json::from_str(&text)
            .map_err(|err| ClientError::InvalidJson(format!("{err}: {text}")))?;
        Ok(HealthProbe {
            response,
            latency_ms,
        })
    }

    /// Queries `GET /api/v1/system/status` to verify authenticated tenant identity.
    pub async fn system_status(
        &self,
        timeout: Duration,
    ) -> Result<OvSystemStatusResult, ClientError> {
        let url = format!("{}/api/v1/system/status", self.cfg.base_url);
        let resp = self
            .http
            .get(&url)
            .headers(self.default_headers())
            .timeout(timeout)
            .send_on(self)
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(parse_http_error(status.as_u16(), &text));
        }
        let env: OvEnvelope<OvSystemStatusResult> = serde_json::from_str(&text)
            .map_err(|err| ClientError::InvalidJson(format!("{err}: {text}")))?;
        if env.status.as_deref() == Some("error") {
            let msg = env
                .error
                .as_ref()
                .and_then(|e| e.message.clone())
                .unwrap_or_else(|| "API status=error".to_string());
            let retryable = env.error.as_ref().is_some_and(OvApiError::retryable);
            return Err(ClientError::HttpStatus {
                status: status.as_u16(),
                code: env.error.and_then(|e| e.code),
                message: msg,
                retryable,
            });
        }
        Ok(env.result.unwrap_or_default())
    }

    /// Lists the folder `uri` with `GET /api/v1/fs/ls`: up to `limit` entries and their abstracts.
    pub async fn list_entries(
        &self,
        uri: &str,
        recursive: bool,
        limit: usize,
        timeout: Duration,
    ) -> Result<Vec<OvFsEntry>, ClientError> {
        let mut endpoint = Url::parse(&format!("{}/api/v1/fs/ls", self.cfg.base_url))
            .map_err(|err| ClientError::InvalidJson(err.to_string()))?;
        endpoint
            .query_pairs_mut()
            .append_pair("uri", uri)
            .append_pair("recursive", if recursive { "true" } else { "false" })
            .append_pair("include_abstract", "true")
            .append_pair("abs_limit", "512")
            .append_pair("node_limit", &limit.to_string());

        let resp = self
            .http
            .get(endpoint)
            .headers(self.default_headers())
            .timeout(timeout)
            .send_on(self)
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(parse_http_error(status.as_u16(), &text));
        }
        let env: OvEnvelope<Vec<OvFsEntry>> = serde_json::from_str(&text)
            .map_err(|err| ClientError::InvalidJson(format!("{err}: {text}")))?;
        Ok(env.result.unwrap_or_default())
    }

    /// Reads the text of a startup profile when available.
    pub async fn read_profile(&self, uri: &str, timeout: Duration) -> Option<String> {
        let env = self
            .http
            .get(format!("{}/api/v1/content/read", self.cfg.base_url))
            .headers(self.default_headers())
            .query(&[("uri", uri)])
            .timeout(timeout)
            .send_on(self)
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json::<OvEnvelope<String>>()
            .await
            .ok()?;
        env.result
    }

    /// Lists both skill roots through `GET /api/v1/skills`; older servers without the endpoint
    /// return an error and the caller falls back to listing the roots.
    pub async fn list_skills(
        &self,
        node_limit: usize,
        timeout: Duration,
    ) -> Result<Vec<OvSkillItem>, ClientError> {
        let resp = self
            .http
            .get(format!("{}/api/v1/skills", self.cfg.base_url))
            .headers(self.default_headers())
            .query(&[("node_limit", node_limit.to_string())])
            .timeout(timeout)
            .send_on(self)
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(parse_http_error(status.as_u16(), &text));
        }
        let env: OvEnvelope<OvSkillList> =
            serde_json::from_str(&text).map_err(|err| ClientError::InvalidJson(err.to_string()))?;
        Ok(env.result.unwrap_or_default().skills)
    }

    /// Recall for one user turn: the context search (`POST /api/v1/search/search`,
    /// `mode: "context"`), then `find` over memories and skills when the server fails inside
    /// it (5xx). A server that does not know the search (404, 405) or a field of it (a 400 or
    /// 422 naming that field) is older than 0.4.23, and is asked for its
    /// `POST /api/v1/search/recall` preset first. After a 5xx that would run the same code
    /// again, and 0.6.0 no longer has it. Any other error ends recall. The preset and `find`
    /// cannot honour `recallExcludeUris` and `find` cannot honour the actor peer scope, so
    /// recall stops there rather than search wider than configured. All requests share
    /// `timeout`.
    pub async fn recall(
        &self,
        query: &str,
        session_id: &str,
        timeout: Duration,
    ) -> Result<Recalled, ClientError> {
        let deadline = Instant::now() + timeout;
        let Miss { error: first, next } =
            match self.context_search(query, session_id, timeout).await {
                Ok(recalled) => return Ok(recalled),
                Err(miss) => miss,
            };
        if next == Next::None || !self.cfg.recall_exclude_uris.is_empty() {
            return Err(first);
        }
        self.cfg.log_debug(
            "client",
            "recall_fallback",
            json!({ "from": "context", "error": first.to_string() }),
        );

        if next == Next::Older {
            let Some(left) = time_left(deadline) else {
                return Err(first);
            };
            match self.legacy_recall(query, left).await {
                Ok(recalled) => return Ok(recalled),
                Err(miss) if miss.next == Next::None => return Err(miss.error),
                Err(miss) => self.cfg.log_debug(
                    "client",
                    "recall_fallback",
                    json!({ "from": "recall", "error": miss.error.to_string() }),
                ),
            }
        }

        if self.cfg.recall_peer_scope == "actor" {
            return Err(first);
        }
        let Some(left) = time_left(deadline) else {
            return Err(first);
        };
        match self.fallback_find(query, left).await {
            Ok(recalled) => Ok(recalled),
            Err(err) => {
                self.cfg.log_debug(
                    "client",
                    "recall_find_failed",
                    json!({ "error": err.to_string() }),
                );
                Err(first)
            }
        }
    }

    async fn context_search(
        &self,
        query: &str,
        session_id: &str,
        timeout: Duration,
    ) -> Result<Recalled, Miss> {
        let exclude_uris: Vec<String> = self
            .cfg
            .recall_exclude_uris
            .iter()
            .take(200)
            .cloned()
            .collect();

        let req_body = OvContextSearchRequest {
            query: query.to_string(),
            mode: "context".to_string(),
            session_id: if session_id.is_empty() {
                None
            } else {
                Some(session_id.to_string())
            },
            dedup_turns: Some(self.cfg.recall_dedup_turns),
            purpose: Some("coding"),
            quotas: self.cfg.explicit_recall_limit.map(coding_quotas),
            max_tokens: self.cfg.recall_max_tokens,
            rewrite: self.cfg.recall_rewrite.clone(),
            rewrite_max_bullets: self
                .cfg
                .recall_rewrite
                .as_ref()
                .and(self.cfg.recall_rewrite_max_bullets),
            score_threshold: Some(self.cfg.score_threshold),
            peer_scope: if self.cfg.recall_peer_scope == "actor" {
                Some("actor".to_string())
            } else {
                None
            },
            exclude_uris,
            query_expansion: self.cfg.effective_query_expansion().map(str::to_string),
            events_time_decay_protection: self.cfg.recall_events_decay_protection.clone(),
        };

        let url = format!("{}/api/v1/search/search", self.cfg.base_url);
        let resp = self
            .http
            .post(&url)
            .headers(self.default_headers())
            .timeout(timeout)
            .json(&req_body)
            .send_on(self)
            .await?;
        let status = resp.status().as_u16();
        let text = resp.text().await?;
        if !(200..300).contains(&status) {
            return Err(Miss::http(status, &text));
        }
        let budget = recall_char_budget(&self.cfg);
        rendered_search("context", status, &text, budget).map_err(Miss::from)
    }

    /// Searches the experience memories for a failed command (`recallOnError`) or a skill
    /// (`skillExperience`), leaving out `known_uris`. The request names no session, because the
    /// server would then count hits as shown that the caller drops, and no older endpoint is
    /// asked. The caller sets the deadline.
    pub async fn search_experiences(
        &self,
        query: &str,
        known_uris: &[String],
    ) -> Result<Vec<OvContextEntry>, ClientError> {
        let exclude_uris = self.cfg.recall_exclude_uris.iter().chain(known_uris);
        let req_body = OvContextSearchRequest {
            query: query.to_string(),
            mode: "context".to_string(),
            session_id: None,
            dedup_turns: None,
            quotas: Some(json!({ "experiences": 5 })),
            purpose: None,
            max_tokens: Some(1_500),
            rewrite: None,
            rewrite_max_bullets: None,
            score_threshold: Some(self.cfg.score_threshold),
            peer_scope: (self.cfg.recall_peer_scope == "actor").then(|| "actor".to_string()),
            exclude_uris: exclude_uris.take(200).cloned().collect(),
            query_expansion: Some("off".to_string()),
            events_time_decay_protection: None,
        };
        let url = format!("{}/api/v1/search/search", self.cfg.base_url);
        let resp = self
            .http
            .post(&url)
            .headers(self.default_headers())
            .json(&req_body)
            .send_on(self)
            .await?;
        let status = resp.status().as_u16();
        let text = resp.text().await?;
        if !(200..300).contains(&status) {
            return Err(parse_http_error(status, &text));
        }
        search_result(status, &text).map(|result| result.entries)
    }

    /// The `/recall` preset of servers without the context search we send. Its request model
    /// forbids extra fields, so only the fields it knows are sent; the character budget
    /// follows the context budget at four characters a token.
    async fn legacy_recall(&self, query: &str, timeout: Duration) -> Result<Recalled, Miss> {
        let body = OvLegacyRecallRequest {
            query: query.to_string(),
            quotas: legacy_quotas(self.cfg.recall_limit),
            max_chars: recall_char_budget(&self.cfg),
            min_score: self.cfg.score_threshold,
            render: true,
            peer_scope: (self.cfg.recall_peer_scope == "actor").then(|| "actor".to_string()),
        };
        let url = format!("{}/api/v1/search/recall", self.cfg.base_url);
        let resp = self
            .http
            .post(&url)
            .headers(self.default_headers())
            .timeout(timeout)
            .json(&body)
            .send_on(self)
            .await?;
        let status = resp.status().as_u16();
        let text = resp.text().await?;
        if !(200..300).contains(&status) {
            return Err(Miss::http(status, &text));
        }
        let budget = recall_char_budget(&self.cfg);
        rendered_search("recall", status, &text, budget).map_err(Miss::from)
    }

    async fn fallback_find(&self, query: &str, timeout: Duration) -> Result<Recalled, ClientError> {
        let url = format!("{}/api/v1/search/find", self.cfg.base_url);
        let find = async |target: &str| -> Result<Vec<OvMatchedItem>, ClientError> {
            let body = OvFindRequest {
                query: query.to_string(),
                target_uri: target.to_string(),
                limit: self.cfg.recall_limit,
                score_threshold: self.cfg.score_threshold,
            };
            let resp = self
                .http
                .post(&url)
                .headers(self.default_headers())
                .timeout(timeout)
                .json(&body)
                .send_on(self)
                .await?
                .error_for_status()?;
            let env = resp.json::<OvEnvelope<OvSearchResult>>().await?;
            let result = env.result.unwrap_or_default();
            let mut items = result.memories;
            items.extend(result.resources);
            items.extend(result.skills);
            Ok(items)
        };
        let (memories, skills) =
            tokio::join!(find("viking://~/memories"), find("viking://~/skills"));
        let (items, partial) = match (memories, skills) {
            (Err(err), Err(_)) => return Err(err),
            (Ok(items), Err(err)) | (Err(err), Ok(items)) => (items, Some(err.to_string())),
            (Ok(mut items), Ok(skills)) => {
                items.extend(skills);
                (items, None)
            }
        };
        // Memories and skills compete for the same slots. Each target was asked for the
        // whole limit, so the best hits overall are all here.
        let mut items = rank_hits(items);
        items.truncate(self.cfg.recall_limit);
        Ok(Recalled {
            text: format_matched_items(&items, recall_char_budget(&self.cfg)),
            via: "find",
            hits: items.iter().map(RecallHit::from).collect(),
            stats: None,
            partial,
        })
    }

    /// Appends a message to `POST /api/v1/sessions/{session_id}/messages`,
    /// auto-creating the session if the server returns `404 Not Found`.
    pub async fn add_session_message(
        &self,
        session_id: &str,
        msg: &OvAddMessageRequest,
    ) -> Result<(), ClientError> {
        let encoded_id = urlencoding_segment(session_id);
        let url = format!(
            "{}/api/v1/sessions/{encoded_id}/messages",
            self.cfg.base_url
        );

        let first = self
            .http
            .post(&url)
            .headers(self.default_headers())
            .json(msg)
            .send_on(self)
            .await?;
        let first_status = first.status();
        let first_text = first.text().await?;

        if first_status.as_u16() != 404 {
            return write_outcome(first_status.as_u16(), &first_text);
        }

        let create_url = format!("{}/api/v1/sessions", self.cfg.base_url);
        let _ = self
            .http
            .post(&create_url)
            .headers(self.default_headers())
            .json(&OvCreateSessionRequest {
                session_id: session_id.to_string(),
            })
            .send_on(self)
            .await;

        let retry = self
            .http
            .post(&url)
            .headers(self.default_headers())
            .json(msg)
            .send_on(self)
            .await?;
        let retry_status = retry.status();
        let retry_text = retry.text().await?;
        write_outcome(retry_status.as_u16(), &retry_text)
    }

    /// Sends up to 100 messages through `POST /api/v1/sessions/{session_id}/messages/batch`.
    /// `Ok(false)` means the server has no batch endpoint (404/405) and the caller should
    /// send one message at a time; that path also creates a missing session.
    pub async fn add_session_messages_batch(
        &self,
        session_id: &str,
        messages: &[OvAddMessageRequest],
    ) -> Result<bool, ClientError> {
        let encoded_id = urlencoding_segment(session_id);
        let url = format!(
            "{}/api/v1/sessions/{encoded_id}/messages/batch",
            self.cfg.base_url
        );
        let resp = self
            .http
            .post(&url)
            .headers(self.default_headers())
            .json(&OvBatchAddMessagesRequest { messages })
            .send_on(self)
            .await?;
        let status = resp.status().as_u16();
        let text = resp.text().await?;
        if matches!(status, 404 | 405) {
            return Ok(false);
        }
        write_outcome(status, &text).map(|()| true)
    }

    /// Reads `pending_tokens` and counters from `GET /api/v1/sessions/{session_id}`.
    pub async fn session_meta(&self, session_id: &str) -> Result<OvSessionMeta, ClientError> {
        let encoded_id = urlencoding_segment(session_id);
        let url = format!("{}/api/v1/sessions/{encoded_id}", self.cfg.base_url);
        let resp = self
            .http
            .get(&url)
            .headers(self.default_headers())
            .send_on(self)
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(parse_http_error(status.as_u16(), &text));
        }
        let env: OvEnvelope<OvSessionMeta> =
            serde_json::from_str(&text).map_err(|err| ClientError::InvalidJson(err.to_string()))?;
        Ok(env.result.unwrap_or_default())
    }

    /// Commits a session via `POST /api/v1/sessions/{session_id}/commit` and returns the address
    /// of the new archive, if the reply names one. `with_summary` asks for a summary in it, which
    /// the server writes in the background.
    pub async fn commit_session(
        &self,
        session_id: &str,
        with_summary: bool,
    ) -> Result<Option<String>, ClientError> {
        let encoded_id = urlencoding_segment(session_id);
        let url = format!("{}/api/v1/sessions/{encoded_id}/commit", self.cfg.base_url);
        let request = self.http.post(url).json(&OvCommitRequest {
            keep_recent_count: 0,
            enable_working_memory: with_summary,
        });
        let text = self.enveloped(request).await?;
        // The commit is accepted, whatever else the reply says.
        let envelope: Option<OvEnvelope<Value>> = serde_json::from_str(&text).ok();
        let archive =
            envelope.and_then(|reply| Some(reply.result?["archive_uri"].as_str()?.into()));
        Ok(archive)
    }

    /// Sets the session's auto-commit policy and event tags with
    /// `PATCH /api/v1/sessions/{session_id}/config`. `Ok(false)` means the server has no such
    /// endpoint (before 0.4.14). A session that the server does not have is an error.
    pub async fn set_session_config(
        &self,
        session_id: &str,
        config: &OvSessionConfigRequest,
    ) -> Result<bool, ClientError> {
        let encoded_id = urlencoding_segment(session_id);
        let url = format!("{}/api/v1/sessions/{encoded_id}/config", self.cfg.base_url);
        let resp = self
            .http
            .patch(&url)
            .headers(self.default_headers())
            .json(config)
            .send_on(self)
            .await?;
        let status = resp.status().as_u16();
        let text = resp.text().await?;
        match write_outcome(status, &text) {
            Err(err) if matches!(status, 404 | 405) && !err.is_not_found() => Ok(false),
            outcome => outcome.map(|()| true),
        }
    }

    /// Lists what is below a directory with `GET /api/v1/fs/tree`, hidden files too, `depth`
    /// levels down and up to `limit` entries.
    pub async fn list_tree(
        &self,
        uri: &str,
        depth: usize,
        limit: usize,
    ) -> Result<Vec<OvFsEntry>, ClientError> {
        let request = self
            .http
            .get(format!("{}/api/v1/fs/tree", self.cfg.base_url))
            .query(&[("uri", uri), ("output", "original")])
            .query(&[("show_all_hidden", true)])
            .query(&[("level_limit", depth), ("node_limit", limit)]);
        self.result_of(request).await
    }

    /// Reads a file with `GET /api/v1/content/read`: a memory with `raw` as the server stores it,
    /// else without the metadata at its end.
    pub async fn read_content(&self, uri: &str, raw: bool) -> Result<String, ClientError> {
        let url = format!("{}/api/v1/content/read", self.cfg.base_url);
        let request = self.http.get(url).query(&[("uri", uri)]);
        self.result_of(request.query(&[("raw", raw)])).await
    }

    /// Deletes one file with `DELETE /api/v1/fs`. The server refuses a directory, because the
    /// request does not say `recursive`.
    pub async fn delete_file(&self, uri: &str) -> Result<(), ClientError> {
        let url = format!("{}/api/v1/fs", self.cfg.base_url);
        self.enveloped(self.http.delete(url).query(&[("uri", uri)]))
            .await
            .map(drop)
    }

    /// Deletes a session, its messages and its archives with
    /// `DELETE /api/v1/sessions/{session_id}`.
    pub async fn delete_session(&self, session_id: &str) -> Result<(), ClientError> {
        let encoded_id = urlencoding_segment(session_id);
        let url = format!("{}/api/v1/sessions/{encoded_id}", self.cfg.base_url);
        self.enveloped(self.http.delete(url)).await.map(drop)
    }

    /// Extracts the memories of a failed commit again with
    /// `POST /api/v1/sessions/{session_id}/archives/{archive_id}/retry`. The reply names the task
    /// that does it.
    pub async fn retry_archive(
        &self,
        session_id: &str,
        archive_id: &str,
        messages_sha256: &str,
    ) -> Result<OvArchiveRetry, ClientError> {
        let session = urlencoding_segment(session_id);
        let archive = urlencoding_segment(archive_id);
        let base_url = &self.cfg.base_url;
        let url = format!("{base_url}/api/v1/sessions/{session}/archives/{archive}/retry");
        let body = OvArchiveRetryRequest {
            expected_messages_sha256: messages_sha256,
        };
        self.result_of(self.http.post(url).json(&body)).await
    }

    /// Reads how far a background task is with `GET /api/v1/tasks/{task_id}`.
    pub async fn task(&self, task_id: &str) -> Result<OvTask, ClientError> {
        let encoded_id = urlencoding_segment(task_id);
        let url = format!("{}/api/v1/tasks/{encoded_id}", self.cfg.base_url);
        self.result_of(self.http.get(url)).await
    }

    /// Sends `request` and returns the `result` in the reply.
    async fn result_of<T: Default + DeserializeOwned>(
        &self,
        request: RequestBuilder,
    ) -> Result<T, ClientError> {
        let text = self.enveloped(request).await?;
        let envelope: OvEnvelope<T> =
            serde_json::from_str(&text).map_err(|err| ClientError::InvalidJson(err.to_string()))?;
        envelope
            .result
            .ok_or_else(|| ClientError::InvalidJson("the reply has no result".to_string()))
    }

    /// Sends `request` and returns the reply, which has to pass [`write_outcome`].
    async fn enveloped(&self, request: RequestBuilder) -> Result<String, ClientError> {
        let resp = request
            .headers(self.default_headers())
            .send_on(self)
            .await?;
        let status = resp.status().as_u16();
        let text = resp.text().await?;
        write_outcome(status, &text)?;
        Ok(text)
    }

    /// Searches the compiled Rules that apply to a task with `POST /api/v1/rules/search` and
    /// returns the envelope's `result`: the matched `rules`, their `rendered` text and the
    /// `delivery`, plus `judge` and `warning` when the server sets them.
    pub async fn search_rules(
        &self,
        request: &OvRuleSearchRequest,
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        let url = format!("{}/api/v1/rules/search", self.cfg.base_url);
        let resp = self
            .http
            .post(&url)
            .headers(self.default_headers())
            .timeout(timeout)
            .json(request)
            .send_on(self)
            .await?;
        let status = resp.status().as_u16();
        let text = resp.text().await?;
        if !(200..300).contains(&status) {
            return Err(parse_http_error(status, &text));
        }
        let unexpected = || ClientError::UnexpectedBody {
            status,
            preview: text.trim().chars().take(120).collect(),
        };
        let envelope =
            serde_json::from_str::<OvEnvelope<Value>>(&text).map_err(|_| unexpected())?;
        if envelope.status.as_deref() == Some("error") {
            return Err(parse_http_error(status, &text));
        }
        match envelope.result {
            Some(result @ Value::Object(_)) => Ok(result),
            _ => Err(unexpected()),
        }
    }
}

/// The HTTP client every component builds on: rustls with the bundled Mozilla roots, the
/// operating system's trust store, and the CA bundle from `OPENVIKING_CA_CERTS`. The store is
/// read only for `https` servers; reading the macOS keychain costs time a plain-HTTP local
/// server does not need.
pub fn http_client_builder(cfg: &ResolvedConfig) -> ClientBuilder {
    tls_client_builder(cfg, cfg.uses_https())
}

/// [`http_client_builder`] for a server other than the configured one (`setup` checks a new
/// url before saving it).
pub fn tls_client_builder(cfg: &ResolvedConfig, https: bool) -> ClientBuilder {
    // `SSL_CERT_FILE` / `SSL_CERT_DIR` replace the system store when set (rustls-native-certs).
    let mut builder = Client::builder().tls_built_in_native_certs(https);
    match extra_root_certificates(cfg) {
        Ok(certs) => {
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
        }
        Err(err) => cfg.log_debug("client", "ca_certs_error", json!({ "error": err })),
    }
    builder
}

/// The certificates of the extra CA bundle; empty when none is configured.
///
/// # Errors
///
/// The configured file cannot be read or holds no PEM certificate.
pub fn extra_root_certificates(cfg: &ResolvedConfig) -> Result<Vec<Certificate>, String> {
    let Some(path) = cfg.ca_certs.as_ref() else {
        return Ok(Vec::new());
    };
    let pem =
        std::fs::read(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let certs = Certificate::from_pem_bundle(&pem)
        .map_err(|err| format!("{} is not a PEM bundle: {err}", path.display()))?;
    if certs.is_empty() {
        return Err(format!("{} holds no PEM certificate", path.display()));
    }
    Ok(certs)
}

/// `RequestBuilder::send` routed through [`OvClient::execute`].
trait SendOn {
    async fn send_on(self, client: &OvClient) -> reqwest::Result<Response>;
}

impl SendOn for RequestBuilder {
    async fn send_on(self, client: &OvClient) -> reqwest::Result<Response> {
        client.execute(self).await
    }
}

/// A TLS failure that more trusted roots might fix (rustls reports it as an invalid peer
/// certificate, usually `UnknownIssuer`).
fn is_certificate_error(err: &reqwest::Error) -> bool {
    let mut source: Option<&dyn std::error::Error> = Some(err);
    while let Some(cause) = source {
        if cause
            .to_string()
            .to_ascii_lowercase()
            .contains("invalid peer certificate")
        {
            return true;
        }
        source = cause.source();
    }
    false
}

/// Whether the actor-peer header goes on a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorPeer {
    /// Hooks act for the workspace they run in, so they always name its peer.
    Always,
    /// A long-lived MCP proxy names the peer only for actor-scoped recall; broad recall spans
    /// every peer under the user, as the Codex and Claude Code proxies do.
    ActorScopeOnly,
}

/// Builds the `OpenViking` request headers. Only `Authorization: Bearer` carries the key
/// (`X-API-Key` would duplicate it into a header that logs rarely redact), and identity
/// headers go out only when `authMode` is `trusted`.
#[must_use]
pub fn build_ov_headers(cfg: &ResolvedConfig, actor_peer: ActorPeer) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    let ua = format!(
        "openviking-memory-antigravity/{}",
        env!("CARGO_PKG_VERSION")
    );
    if let Ok(v) = HeaderValue::from_str(&ua) {
        headers.insert(USER_AGENT, v);
    }

    let key = cfg.api_key.trim();
    if !key.is_empty() {
        if let Ok(bearer) = HeaderValue::from_str(&format!("Bearer {key}")) {
            headers.insert(AUTHORIZATION, bearer);
        }
    }

    if cfg.auth_mode == "trusted" {
        for (name, value) in [
            ("x-openviking-account", &cfg.account),
            ("x-openviking-user", &cfg.user),
        ] {
            if let Ok(v) = HeaderValue::from_str(value.trim()) {
                if !value.trim().is_empty() {
                    headers.insert(HeaderName::from_static(name), v);
                }
            }
        }
    }

    let send_peer = match actor_peer {
        ActorPeer::Always => true,
        ActorPeer::ActorScopeOnly => cfg.recall_peer_scope == "actor",
    };
    if send_peer && !cfg.peer_id.trim().is_empty() {
        if let Ok(v) = HeaderValue::from_str(cfg.peer_id.trim()) {
            headers.insert(HeaderName::from_static("x-openviking-actor-peer"), v);
        }
    }

    for (name, value) in &cfg.extra_headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.insert(name, value);
        }
    }

    headers
}

/// The server's context budget when a request sets none.
const SERVER_RECALL_MAX_TOKENS: usize = 1_600;

/// Characters kept of one hit's summary in a list the client renders itself: upstream's
/// `recallMaxContentChars` default. The `read` tool expands the URI to the whole text.
const HIT_SUMMARY_MAX_CHARS: usize = 500;

/// The recall budget in characters, four to a token and at least 1000: what the deprecated
/// preset is asked to fill, and what a list of hits the client renders itself may take.
fn recall_char_budget(cfg: &ResolvedConfig) -> usize {
    cfg.recall_max_tokens
        .unwrap_or(SERVER_RECALL_MAX_TOKENS)
        .saturating_mul(4)
        .max(1_000)
}

/// Spreads `limit` slots over weighted sources with a one-slot floor each, as the upstream
/// `scaleQuotas` does: every next slot goes to the source furthest below its share.
fn scale_quotas(limit: usize, weights: &[(&str, i64)]) -> serde_json::Map<String, Value> {
    let total: i64 = weights.iter().map(|&(_, weight)| weight).sum();
    let slots = i64::try_from(limit).unwrap_or(50);
    let mut counts = vec![1_i64; weights.len()];
    for _ in weights.len()..limit {
        let gap = |i: usize| slots * weights[i].1 - counts[i] * total;
        let best = (1..weights.len()).fold(0, |best, i| if gap(i) > gap(best) { i } else { best });
        counts[best] += 1;
    }
    weights
        .iter()
        .zip(counts)
        .map(|(&(key, _), n)| (key.to_owned(), Value::from(n)))
        .collect()
}

/// The coding preset's quotas.
fn coding_quotas(limit: usize) -> Value {
    Value::Object(scale_quotas(
        limit,
        &[
            ("events", 1),
            ("entities", 2),
            ("preferences", 1),
            ("experiences", 1),
            ("resources", 3),
            ("skills", 2),
        ],
    ))
}

/// The deprecated `/recall` preset's memory quotas, which leave experiences out.
fn legacy_quotas(limit: usize) -> Value {
    let mut quotas = scale_quotas(
        limit,
        &[("events", 10), ("entities", 10), ("preferences", 3)],
    );
    quotas.insert("experiences".to_owned(), Value::from(0));
    Value::Object(quotas)
}

/// What recall found, and the server path that answered: `context`, `recall` (the deprecated
/// preset) or `find`.
#[derive(Debug)]
pub struct Recalled {
    /// The text to inject, `None` when there is nothing relevant.
    pub text: Option<String>,
    pub via: &'static str,
    /// The hits in the server's order, raw ones by score. Not every one is in the text.
    pub hits: Vec<RecallHit>,
    /// The `stats` of the reply as they came. `find` has none.
    pub stats: Option<Value>,
    /// Why a part of the search failed, when the rest of it answered.
    pub partial: Option<String>,
}

/// One hit of a recall. What the server did not say is `None`.
#[derive(Debug, Serialize)]
pub struct RecallHit {
    pub uri: String,
    pub category: Option<String>,
    pub score: Option<f64>,
    /// Whose memory it is: `actor_peer`, `self` or `other_peer`.
    pub origin: Option<String>,
    /// How much of it the server rendered: `uri`, `abstract`, `overview` or `full`.
    pub detail: Option<String>,
}

impl From<&OvContextEntry> for RecallHit {
    fn from(entry: &OvContextEntry) -> Self {
        let word = |value: &Option<Value>| value.as_ref()?.as_str().map(str::to_string);
        Self {
            uri: entry.uri.clone(),
            category: entry.category.clone().or_else(|| entry.kind.clone()),
            score: entry.score.as_ref().and_then(Value::as_f64),
            origin: word(&entry.origin),
            detail: word(&entry.detail),
        }
    }
}

impl From<&OvMatchedItem> for RecallHit {
    fn from(item: &OvMatchedItem) -> Self {
        let category = item.category.clone().filter(|name| !name.is_empty());
        Self {
            uri: item.uri.clone(),
            category: category.or_else(|| item.context_type.clone()),
            score: item.score,
            origin: None,
            detail: None,
        }
    }
}

/// Why a recall path produced no block, and which one may still answer.
struct Miss {
    error: ClientError,
    next: Next,
}

/// What is worth another request after a recall path has failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    /// The request itself was wrong or refused, or nobody answered.
    None,
    /// The server failed inside the search. A simpler one may still work.
    Find,
    /// The server does not know the request.
    Older,
}

impl Miss {
    fn http(status: u16, body: &str) -> Self {
        Self {
            error: parse_http_error(status, body),
            next: match status {
                404 | 405 => Next::Older,
                400 | 422 if names_unknown_field(body) => Next::Older,
                500..=599 => Next::Find,
                _ => Next::None,
            },
        }
    }
}

impl From<ClientError> for Miss {
    fn from(error: ClientError) -> Self {
        Self {
            error,
            next: Next::None,
        }
    }
}

impl From<reqwest::Error> for Miss {
    fn from(error: reqwest::Error) -> Self {
        ClientError::Transport(error).into()
    }
}

/// Whether a 400 or 422 rejects a field the server does not know, which means the server
/// predates the request rather than that the request is wrong. The whole body counts, since
/// the field name may sit outside the message; `mode` counts only as a whole word, so an
/// error about a model does not.
fn names_unknown_field(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    lower.contains("extra")
        || lower.contains("unexpected")
        || lower.match_indices("mode").any(|(at, found)| {
            !lower[..at].ends_with(word) && !lower[at + found.len()..].starts_with(word)
        })
}

/// The rest of a shared recall budget, or `None` when too little is left for a request.
fn time_left(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| *left >= Duration::from_millis(250))
}

/// What a 2xx search reply on the path `via` holds. Raw hits, which the server did not fit to a
/// budget, are listed within `budget` characters.
fn rendered_search(
    via: &'static str,
    status: u16,
    text: &str,
    budget: usize,
) -> Result<Recalled, ClientError> {
    let mut result = search_result(status, text)?;
    let mut listed = std::mem::take(&mut result.memories);
    listed.append(&mut result.resources);
    listed.append(&mut result.skills);
    let listed = rank_hits(listed);
    let hits = if result.entries.is_empty() {
        listed.iter().map(RecallHit::from).collect()
    } else {
        result.entries.iter().map(RecallHit::from).collect()
    };
    // The reply is a 200 also when the server could not search everything.
    let errors = result.stats.as_ref();
    let errors = errors.and_then(|stats| stats.get("retrieval_errors")?.as_array());
    let errors: Vec<&str> = errors
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let partial = (!errors.is_empty()).then(|| errors.join("; "));
    Ok(Recalled {
        text: render_search_result(&result, &listed, budget),
        via,
        hits,
        stats: result.stats,
        partial,
    })
}

/// The result in a 2xx search reply, empty when the envelope carries none.
fn search_result(status: u16, text: &str) -> Result<OvSearchResult, ClientError> {
    let env: OvEnvelope<OvSearchResult> = serde_json::from_str(text)
        .map_err(|err| ClientError::InvalidJson(format!("{err}: {text}")))?;
    if env.status.as_deref() == Some("error") {
        let message = env
            .error
            .as_ref()
            .and_then(|e| e.message.clone())
            .unwrap_or_else(|| "search returned error".to_string());
        let retryable = env.error.as_ref().is_some_and(OvApiError::retryable);
        return Err(ClientError::HttpStatus {
            status,
            code: env.error.and_then(|e| e.code),
            message,
            retryable,
        });
    }
    Ok(env.result.unwrap_or_default())
}

/// The text to inject, `None` when the server found nothing relevant. `listed` are the raw hits.
fn render_search_result(
    res: &OvSearchResult,
    listed: &[OvMatchedItem],
    budget: usize,
) -> Option<String> {
    let rewrite = res.stats.as_ref().and_then(|stats| stats.get("rewrite"));
    if rewrite
        .and_then(Value::as_str)
        .is_some_and(|r| r.eq_ignore_ascii_case("no_relevant"))
    {
        return None;
    }

    if let Some(ref digest) = res.digest {
        let trimmed = digest.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    if let Some(ref rendered) = res.rendered {
        let trimmed = rendered.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    if !res.entries.is_empty() {
        let mut lines = Vec::with_capacity(res.entries.len());
        for entry in &res.entries {
            let cat = entry
                .category
                .as_deref()
                .or(entry.kind.as_deref())
                .unwrap_or("memory");
            let body = entry
                .text
                .as_deref()
                .or(entry.content.as_deref())
                .or(entry.summary.as_deref())
                .or(entry.abstract_text.as_deref())
                .map_or("", str::trim);
            if body.is_empty() {
                lines.push(format!("- [{cat}] {}", entry.uri));
            } else {
                lines.push(format!("- [{cat}] {}: {body}", entry.uri));
            }
        }
        let joined = lines.join("\n");
        if !joined.trim().is_empty() {
            return Some(joined);
        }
    }

    format_matched_items(listed, budget)
}

/// Hits gathered from several buckets as one ranking: best score first, the server's order
/// among equals, and each URI once.
fn rank_hits(mut items: Vec<OvMatchedItem>) -> Vec<OvMatchedItem> {
    let score = |item: &OvMatchedItem| item.score.filter(|s| s.is_finite()).unwrap_or(0.0);
    items.sort_by(|a, b| score(b).total_cmp(&score(a)));
    let mut seen = HashSet::new();
    items.retain(|item| {
        let uri = item.uri.trim();
        !uri.is_empty() && seen.insert(uri.to_owned())
    });
    items
}

/// Hits as `- [kind] uri: summary` lines in the order given, within `budget` characters as
/// upstream's fallback list is: a hit whose line no longer fits keeps only its URI, and a hit
/// that does not fit even so is left out.
fn format_matched_items(items: &[OvMatchedItem], budget: usize) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0;
    for item in items {
        let uri = item.uri.trim();
        if uri.is_empty() {
            continue;
        }
        let kind = item
            .context_type
            .as_deref()
            .or(item.category.as_deref())
            .unwrap_or("memory");
        let bare = format!("- [{kind}] {uri}");
        let full = [&item.content, &item.abstract_text, &item.overview]
            .into_iter()
            .flatten()
            .map(|text| one_line(text, HIT_SUMMARY_MAX_CHARS))
            .find(|summary| !summary.is_empty())
            .map(|summary| format!("{bare}: {summary}"));
        // Every line after the first also costs the newline before it.
        let newline = usize::from(!lines.is_empty());
        let fits = |line: &String| used + newline + line.chars().count() <= budget;
        let line = match full {
            Some(full) if fits(&full) => full,
            _ if fits(&bare) => bare,
            _ => continue,
        };
        used += newline + line.chars().count();
        lines.push(line);
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// `text` on one line, clipped to `most` characters.
#[must_use]
pub fn one_line(text: &str, most: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(most) {
        Some((cut, _)) => format!("{}…", line[..cut].trim_end()),
        None => line,
    }
}

/// A write counts as delivered only when `OpenViking` itself answered 2xx with a JSON
/// envelope that is not `status: "error"`. Gateways and SSO proxies can answer 200 with an
/// HTML page, which must not advance the capture cursor.
fn write_outcome(status: u16, text: &str) -> Result<(), ClientError> {
    if !(200..300).contains(&status) {
        return Err(parse_http_error(status, text));
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(envelope)) => {
            if envelope.get("status").and_then(Value::as_str) == Some("error") {
                Err(parse_http_error(status, text))
            } else {
                Ok(())
            }
        }
        _ => Err(ClientError::UnexpectedBody {
            status,
            preview: text.trim().chars().take(120).collect(),
        }),
    }
}

fn parse_http_error(status: u16, text: &str) -> ClientError {
    if let Ok(val) = serde_json::from_str::<Value>(text) {
        if let Some(err_obj) = val.get("error").and_then(Value::as_object) {
            let code = err_obj
                .get("code")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| format!("HTTP {status}"), ToString::to_string);
            let retryable = err_obj
                .get("details")
                .and_then(|d| d.get("retryable"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            return ClientError::HttpStatus {
                status,
                code,
                message: msg,
                retryable,
            };
        }
    }
    let fallback = text.trim();
    ClientError::HttpStatus {
        status,
        code: None,
        message: if fallback.is_empty() {
            format!("HTTP {status}")
        } else {
            fallback.chars().take(300).collect()
        },
        retryable: false,
    }
}

fn urlencoding_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn only_unknown_field_rejections_reach_older_recall_paths() {
        for body in [
            r#"{"detail":[{"type":"extra_forbidden","loc":["body","mode"],"msg":"Extra inputs are not permitted"}]}"#,
            "unknown field mode",
            "search() got an unexpected keyword argument 'purpose'",
            r#"{"status":"error","error":{"code":"INVALID_ARGUMENT","message":"invalid mode: context"}}"#,
        ] {
            assert!(names_unknown_field(body), "{body}");
            assert_eq!(Miss::http(422, body).next, Next::Older, "{body}");
        }
        for body in [
            r#"{"status":"error","error":{"code":"INVALID_ARGUMENT","message":"the embedding model rejected the query"}}"#,
            "query must not be empty",
            "unsupported search_mode_v2",
        ] {
            assert!(!names_unknown_field(body), "{body}");
            assert_eq!(Miss::http(400, body).next, Next::None, "{body}");
        }
        for (next, statuses) in [
            (Next::Older, [404, 405].as_slice()),
            (Next::Find, &[500, 502, 503, 504]),
            (Next::None, &[401, 403, 429]),
        ] {
            for status in statuses {
                assert_eq!(Miss::http(*status, "").next, next, "{status}");
            }
        }
    }

    #[test]
    fn timeouts_and_retryable_conflicts_wait_in_the_queue() {
        let queued = |status: u16, body: &str| parse_http_error(status, body).should_queue_to_wal();
        let conflict = |retryable: &str| {
            format!(
                r#"{{"status":"error","error":{{"code":"CONFLICT","message":"session is committing","details":{{"retryable":{retryable}}}}}}}"#
            )
        };
        assert!(queued(408, ""));
        assert!(queued(409, &conflict("true")));
        assert!(!queued(409, &conflict("false")));
        assert!(!queued(
            409,
            r#"{"status":"error","error":{"code":"CONFLICT","message":"exists"}}"#
        ));
        assert!(!queued(409, "conflict"));
        for status in [401, 403, 429, 500, 503] {
            assert!(queued(status, ""), "{status}");
        }
        for status in [400, 404, 413, 422] {
            assert!(!queued(status, ""), "{status}");
        }
        // The envelope form of a 2xx reply carries the same flag.
        let env: OvEnvelope<Value> = serde_json::from_str(&conflict("true")).unwrap();
        assert!(env.error.as_ref().is_some_and(OvApiError::retryable));
    }

    fn hit(uri: &str, kind: &str, score: Option<f64>, summary: &str) -> OvMatchedItem {
        OvMatchedItem {
            uri: uri.to_owned(),
            context_type: Some(kind.to_owned()),
            abstract_text: Some(summary.to_owned()),
            score,
            ..OvMatchedItem::default()
        }
    }

    #[test]
    fn hits_from_every_bucket_rank_by_score_once_each() {
        let ranked = rank_hits(vec![
            hit("viking://~/memories/a.md", "memory", Some(0.5), "a"),
            hit("viking://~/memories/b.md", "memory", Some(0.4), "b"),
            hit("viking://~/skills/fmt", "skill", Some(0.9), "fmt"),
            hit("viking://~/memories/a.md", "memory", Some(0.3), "a again"),
            hit(" ", "memory", Some(1.0), "no uri"),
        ]);
        let uris: Vec<&str> = ranked.iter().map(|item| item.uri.as_str()).collect();
        assert_eq!(
            uris,
            [
                "viking://~/skills/fmt",
                "viking://~/memories/a.md",
                "viking://~/memories/b.md"
            ]
        );
        assert_eq!(ranked[1].abstract_text.as_deref(), Some("a"));
        let unscored = rank_hits(vec![
            hit("viking://~/memories/z.md", "memory", None, "z"),
            hit("viking://~/memories/y.md", "memory", None, "y"),
        ]);
        assert_eq!(
            unscored[0].uri, "viking://~/memories/z.md",
            "without scores the server's order stands"
        );
    }

    #[test]
    fn listed_hits_take_one_clipped_line_each_within_the_budget() {
        let long = "记忆".repeat(400);
        let items = [
            hit(
                "viking://~/skills/fmt",
                "skill",
                Some(0.9),
                "Formats\n  Rust   code.",
            ),
            hit("viking://~/memories/long.md", "memory", Some(0.8), &long),
            hit("viking://~/memories/short.md", "memory", Some(0.7), "short"),
        ];
        let text = format_matched_items(&items, 10_000).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            [
                "- [skill] viking://~/skills/fmt: Formats Rust code.".to_owned(),
                format!(
                    "- [memory] viking://~/memories/long.md: {}…",
                    "记忆".repeat(250)
                ),
                "- [memory] viking://~/memories/short.md: short".to_owned(),
            ]
        );

        // Out of room, a hit keeps its URI, and one that does not fit even so is left out.
        let bare = "- [memory] viking://~/memories/long.md";
        let budget = lines[0].chars().count() + 1 + bare.chars().count();
        assert_eq!(
            format_matched_items(&items, budget).unwrap(),
            format!("{}\n{bare}", lines[0])
        );
    }

    #[test]
    fn quotas_spread_slots_by_weight_with_a_floor_of_one() {
        assert_eq!(
            legacy_quotas(10),
            // Ideal shares 4.35, 4.35 and 1.30: the last slot goes to the first of the tied
            // sources furthest below their share, as upstream's `scaleQuotas` gives it.
            json!({"events": 5, "entities": 4, "preferences": 1, "experiences": 0})
        );
        assert_eq!(
            legacy_quotas(1),
            json!({"events": 1, "entities": 1, "preferences": 1, "experiences": 0})
        );
        assert_eq!(
            coding_quotas(10),
            json!({"events": 1, "entities": 2, "preferences": 1, "experiences": 1, "resources": 3, "skills": 2})
        );
        let total: i64 = coding_quotas(20)
            .as_object()
            .unwrap()
            .values()
            .map(|n| n.as_i64().unwrap())
            .sum();
        assert_eq!(total, 20);
    }

    fn cfg(extra: &[(&str, &str)]) -> ResolvedConfig {
        let temp = tempfile::TempDir::new().unwrap();
        let mut env: HashMap<String, String> = [
            ("HOME", temp.path().to_str().unwrap()),
            ("OPENVIKING_CREDENTIAL_SOURCE", "env"),
            ("OPENVIKING_URL", "http://127.0.0.1:1933"),
            ("OPENVIKING_API_KEY", "user-key"),
            ("OPENVIKING_ACCOUNT", "acct"),
            ("OPENVIKING_USER", "alice"),
            ("OPENVIKING_PEER_ID", "github.com-org-repo"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        for (k, v) in extra {
            env.insert((*k).to_string(), (*v).to_string());
        }
        ResolvedConfig::load_with_env(Some(temp.path()), &env)
    }

    fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
        headers.get(name).and_then(|v| v.to_str().ok())
    }

    #[test]
    fn headers_follow_auth_mode_peer_scope_and_extra_headers() {
        let trusted = build_ov_headers(&cfg(&[]), ActorPeer::Always);
        assert_eq!(header(&trusted, "authorization"), Some("Bearer user-key"));
        assert_eq!(
            header(&trusted, "x-api-key"),
            None,
            "the key travels only as Bearer"
        );
        assert_eq!(header(&trusted, "x-openviking-account"), Some("acct"));
        assert_eq!(
            header(&trusted, "x-openviking-actor-peer"),
            Some("github.com-org-repo")
        );

        let api_key = build_ov_headers(
            &cfg(&[("OPENVIKING_AUTH_MODE", "api_key")]),
            ActorPeer::Always,
        );
        assert_eq!(header(&api_key, "x-openviking-account"), None);
        assert_eq!(header(&api_key, "x-openviking-user"), None);

        let broad_mcp = build_ov_headers(&cfg(&[]), ActorPeer::ActorScopeOnly);
        assert_eq!(header(&broad_mcp, "x-openviking-actor-peer"), None);
        let actor_mcp = build_ov_headers(
            &cfg(&[("OPENVIKING_RECALL_PEER_SCOPE", "actor")]),
            ActorPeer::ActorScopeOnly,
        );
        assert_eq!(
            header(&actor_mcp, "x-openviking-actor-peer"),
            Some("github.com-org-repo")
        );

        let extra = build_ov_headers(
            &cfg(&[(
                "OPENVIKING_EXTRA_HEADERS",
                r#"{"CF-Access-Client-Id":"svc"}"#,
            )]),
            ActorPeer::Always,
        );
        assert_eq!(header(&extra, "cf-access-client-id"), Some("svc"));
    }
}
