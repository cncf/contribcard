//! This module is in charge of collecting contributions from GitHub.

use std::{
    env,
    fmt::Write,
    io::{Seek, SeekFrom, Write as IoWrite},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Result, bail, ensure};
use chrono::DateTime;
use deadpool::unmanaged::{Object, Pool, PoolError};
use duckdb::{AccessMode, Config, OptionalExt};
use futures::stream::{self, StreamExt};
use reqwest::{
    StatusCode,
    header::{self, HeaderMap},
};
use serde_json::Value;
use tempfile::NamedTempFile;
use tracing::{debug, instrument, trace, warn};

use crate::build::db;
use crate::build::settings::Settings;

/// GitHub API base url.
const API_BASE_URL: &str = "https://api.github.com";

/// GitHub API error message returned when listing commits for an empty
/// repository.
const EMPTY_REPOSITORY_MESSAGE: &str = "Git Repository is empty.";

/// Minimum rate limit remaining value to consider a token valid.
const MIN_RATELIMIT_REMAINING: u64 = 100;

/// Error message returned when all GitHub tokens have been exhausted.
const NO_TOKENS_AVAILABLE_ERR: &str = "no GitHub tokens with remaining rate limit available";

/// GitHub API rate limit remaining header name.
const RATELIMIT_REMAINING_HEADER: &str = "x-ratelimit-remaining";

/// Collect and cache contributions (commits, issues, prs) from GitHub.
///
/// A collector instance can be used to collect contributions from multiple
/// repositories concurrently and store them in a cache database. The first
/// run may take some time, but subsequent runs will collect information in an
/// incremental way, so they'll much faster.
///
/// The level of concurrency will depend on the number of tokens provided.
pub(crate) struct Collector {
    cache_db_file: String,
    cache_lock: Arc<Mutex<()>>,
    http_clients: Pool<reqwest::Client>,
}

impl Collector {
    /// Create a new Collector instance.
    pub(crate) fn new(cache_db_file: &str) -> Result<Self> {
        // Setup GitHub tokens
        let Ok(tokens) = env::var("GITHUB_TOKENS") else {
            bail!("required GITHUB_TOKENS not provided");
        };
        let tokens: Vec<String> = tokens.split(',').map(ToString::to_string).collect();

        Ok(Self {
            cache_db_file: cache_db_file.to_owned(),
            cache_lock: Arc::new(Mutex::new(())),
            http_clients: Pool::from(
                tokens.iter().map(|token| Self::new_http_client(token)).collect::<Vec<reqwest::Client>>(),
            ),
        })
    }

    /// Collect contributions (commits, issues, prs) from GitHub for each of
    /// the repositories in the GitHub organizations provided.
    #[instrument(skip(self, settings))]
    pub(crate) async fn collect_contributions(&self, settings: &Settings) -> Result<()> {
        debug!("collecting contributions");

        // Fetch organizations' repositories
        let mut repositories = vec![];
        for org in &settings.organizations {
            repositories.extend(self.list_repositories(org).await?);
        }
        for repo in &settings.repositories {
            let pair = repo.split('/').collect::<Vec<&str>>();
            ensure!(
                pair.len() == 2,
                "repository format must be owner/repo, found: {repo}"
            );
            repositories.push((pair[0].to_string(), pair[1].to_string()));
        }

        // Collect contributions from each repository
        if !repositories.is_empty() {
            let concurrency = self.http_clients.status().size;
            ensure!(
                !self.http_clients.is_closed() && concurrency > 0,
                "{NO_TOKENS_AVAILABLE_ERR}"
            );

            let tokens_exhausted = AtomicBool::new(false);
            stream::iter(repositories)
                .for_each_concurrent(concurrency, |(owner, repo)| {
                    let tokens_exhausted = &tokens_exhausted;
                    async move {
                        if self.http_clients.is_closed() {
                            tokens_exhausted.store(true, Ordering::Relaxed);
                            return;
                        }
                        if let Err(err) = self.collect_commits(&owner, &repo).await {
                            if self.http_clients.is_closed() {
                                tokens_exhausted.store(true, Ordering::Relaxed);
                            }
                            warn!("error collecting commits for repository ({owner}/{repo}): {err:?}");
                        }
                        if self.http_clients.is_closed() {
                            tokens_exhausted.store(true, Ordering::Relaxed);
                            return;
                        }
                        if let Err(err) = self.collect_issues_and_prs(&owner, &repo).await {
                            if self.http_clients.is_closed() {
                                tokens_exhausted.store(true, Ordering::Relaxed);
                            }
                            warn!("error collecting issues and prs for repository ({owner}/{repo}): {err:?}");
                        }
                    }
                })
                .await;

            ensure!(
                !tokens_exhausted.load(Ordering::Relaxed),
                "{NO_TOKENS_AVAILABLE_ERR}"
            );
        }

        debug!("done!");
        Ok(())
    }

    /// List repositories in the GitHub organization provided.
    #[instrument(skip(self))]
    pub(crate) async fn list_repositories(&self, org: &str) -> Result<Vec<(String, String)>> {
        let mut repositories = vec![];

        // Fetch repositories pages until there are no more available
        let mut url = format!("{API_BASE_URL}/orgs/{org}/repos?type=public&per_page=100");
        loop {
            // Fetch page
            let (headers, Some(mut body)) = self.fetch_page(&url).await? else {
                break;
            };

            // Parse response and extract repositories
            body.seek(SeekFrom::Start(0))?;
            let v: Value = serde_json::from_reader(&body)?;
            if let Some(repos) = v.as_array() {
                for repo in repos {
                    let is_fork = repo["fork"].as_bool().expect("fork to be a boolean");
                    if !is_fork {
                        repositories.push((
                            org.to_string(),
                            repo["name"].as_str().expect("name to be a string").to_string(),
                        ));
                    }
                }
            }

            // Get next page url
            let Some(next_page_url) = Self::next_page(&headers)? else {
                break;
            };
            url = next_page_url;
        }

        Ok(repositories)
    }

    /// Collect and cache all commits available since the last one processed.
    #[instrument(skip(self))]
    async fn collect_commits(&self, owner: &str, repo: &str) -> Result<()> {
        trace!(owner, repo, "collecting commits");

        // Setup temporary database in memory
        let tmp_db = duckdb::Connection::open_in_memory()?;
        tmp_db.execute(db::CREATE_COMMIT_TABLE, [])?;

        // Build first page url
        let mut url = format!("{API_BASE_URL}/repos/{owner}/{repo}/commits?per_page=100");
        if let Some(ts) = self.last_timestamp(db::GET_LAST_COMMIT_TS, &[&owner, &repo])? {
            write!(url, "&since={ts}")?;
        }

        // Fetch commits pages until there are no more available
        loop {
            // Fetch page
            let (headers, Some(body)) = self.fetch_page(&url).await? else {
                break;
            };

            // Load page commits into temporary database
            tmp_db.execute(
                db::LOAD_COMMITS_FROM_JSON_FILE,
                [
                    owner,
                    repo,
                    body.path().to_str().expect("path to be valid unicode"),
                ],
            )?;

            // Get next page url
            let Some(next_page_url) = Self::next_page(&headers)? else {
                break;
            };
            url = next_page_url;
        }

        // Copy commits collected from temporary database to cache database
        let _cache_guard = self.cache_lock.lock().unwrap();
        tmp_db.execute(&format!("attach '{}' as cache;", self.cache_db_file), [])?;
        tmp_db.execute(db::COPY_COMMITS_TO_CACHE, [])?;

        trace!(owner, repo, "done!");
        Ok(())
    }

    /// Collect and cache all issues and pull requests available since the last
    /// one processed.
    #[instrument(skip(self))]
    async fn collect_issues_and_prs(&self, owner: &str, repo: &str) -> Result<()> {
        trace!(owner, repo, "collecting issues and prs");

        // Setup temporary database in memory
        let tmp_db = duckdb::Connection::open_in_memory()?;
        tmp_db.execute(db::CREATE_ISSUE_TABLE, [])?;
        tmp_db.execute(db::CREATE_PULL_REQUEST_TABLE, [])?;

        // Build first page url
        let mut url = format!("{API_BASE_URL}/repos/{owner}/{repo}/issues?state=all&per_page=100");
        if let Some(ts) = self.last_timestamp(db::GET_LAST_ISSUE_OR_PULL_REQUEST_TS, &[&owner, &repo])? {
            write!(url, "&since={ts}")?;
        }

        // Fetch issues pages until there are no more available
        loop {
            // Fetch page
            let (headers, Some(body)) = self.fetch_page(&url).await? else {
                break;
            };

            // Load page issues into temporary database
            tmp_db.execute(
                db::LOAD_ISSUES_FROM_JSON_FILE,
                [
                    owner,
                    repo,
                    body.path().to_str().expect("path to be valid unicode"),
                ],
            )?;

            // Load page pull requests into temporary database
            tmp_db.execute(
                db::LOAD_PULL_REQUESTS_FROM_JSON_FILE,
                [
                    owner,
                    repo,
                    body.path().to_str().expect("path to be valid unicode"),
                ],
            )?;

            // Get next page url
            let Some(next_page_url) = Self::next_page(&headers)? else {
                break;
            };
            url = next_page_url;
        }

        // Copy issues and pull requests collected from temporary database to
        // the cache database
        let _cache_guard = self.cache_lock.lock().unwrap();
        tmp_db.execute(&format!("attach '{}' as cache;", self.cache_db_file), [])?;
        tmp_db.execute(db::COPY_ISSUES_TO_CACHE, [])?;
        tmp_db.execute(db::COPY_PULL_REQUESTS_TO_CACHE, [])?;

        trace!(owner, repo, "done!");
        Ok(())
    }

    /// Extract the error message field from a GitHub API JSON response body.
    fn error_message(body: &str) -> Option<String> {
        let value: Value = serde_json::from_str(body).ok()?;
        let message = value.get("message")?.as_str()?.trim();
        if message.is_empty() {
            return None;
        }
        Some(message.to_owned())
    }

    /// Fetch the page requested and return the response headers and a file
    /// with the body content (unless the response or repository is empty).
    #[instrument(skip(self))]
    async fn fetch_page(&self, url: &str) -> Result<(HeaderMap, Option<NamedTempFile>)> {
        trace!("fetching page: {url}");

        // Get an http client from the pool and do the request
        let client = match self.http_clients.get().await {
            Ok(client) => client,
            Err(PoolError::Closed) => bail!("{NO_TOKENS_AVAILABLE_ERR}"),
            Err(err) => return Err(err.into()),
        };
        let response = client.get(url).send().await?;
        let status = response.status();
        let headers = response.headers().clone();

        // Remove client from the pool if the token is about to reach the rate limit
        if Self::is_ratelimit_low(&headers) {
            warn!("token is about to reach the rate limit, removing client from pool");
            let _ = Object::take(client);
            if self.http_clients.status().size == 0 {
                self.http_clients.close();
            }
        }

        // Check response status, treating empty repositories as an empty page
        if status != StatusCode::OK {
            let message = response.text().await.ok().and_then(|body| Self::error_message(&body));
            if status == StatusCode::CONFLICT && message.as_deref() == Some(EMPTY_REPOSITORY_MESSAGE) {
                debug!("repository is empty");
                return Ok((headers, None));
            }
            if let Some(message) = message {
                bail!("unexpected status code ({status:?}): {message}");
            }
            bail!("unexpected status code ({status:?})");
        }

        // Copy body to a temporary file unless it is empty
        let body = response.text().await?;
        if Self::is_empty_json_array(&body) {
            return Ok((headers, None));
        }
        let mut tmp_file = NamedTempFile::new()?;
        tmp_file.write_all(body.as_bytes())?;

        Ok((headers, Some(tmp_file)))
    }

    /// Check if a response body is an empty JSON array.
    fn is_empty_json_array(body: &str) -> bool {
        body.trim()
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .is_some_and(|inner| inner.trim().is_empty())
    }

    /// Check if the response headers indicate the token is close to the rate
    /// limit.
    fn is_ratelimit_low(headers: &HeaderMap) -> bool {
        let Some(value) = headers.get(RATELIMIT_REMAINING_HEADER) else {
            debug!("{RATELIMIT_REMAINING_HEADER} header not present");
            return false;
        };

        if let Ok(value_str) = value.to_str()
            && let Ok(remaining) = value_str.parse::<u64>()
        {
            return remaining <= MIN_RATELIMIT_REMAINING;
        }

        warn!(?value, "invalid {RATELIMIT_REMAINING_HEADER} header value");
        false
    }

    /// Get the timestamp of the most recent record for a given entity using
    /// the provided sql query.
    #[instrument(skip(self, params), err)]
    fn last_timestamp(&self, sql: &str, params: &[&dyn duckdb::ToSql]) -> Result<Option<String>> {
        // Open read-only connection to cache database
        let db = duckdb::Connection::open_with_flags(
            &self.cache_db_file,
            Config::default().access_mode(AccessMode::ReadOnly)?,
        )?;

        // Get timestamp of the last entry using the sql provided
        let ts: Option<String> = db.query_row(sql, params, |row| row.get(0)).optional()?.map(|ts: i64| {
            DateTime::from_timestamp_millis(ts / 1000)
                .expect("last timestamp to be valid")
                .to_rfc3339()
        });

        Ok(ts)
    }

    /// Return the next page url from the information in the link header.
    #[instrument(err)]
    fn next_page(headers: &HeaderMap) -> Result<Option<String>> {
        // Get link header
        let Some(link_header) = headers.get("link") else {
            return Ok(None);
        };

        // Parse link header and extract next page url
        let rels = parse_link_header::parse_with_rel(link_header.to_str()?)?;
        if let Some(next_page_url) = rels.get("next") {
            return Ok(Some(next_page_url.raw_uri.clone()));
        }

        Ok(None)
    }

    /// Create a new http client using the token provided.
    #[instrument(skip(token))]
    fn new_http_client(token: &str) -> reqwest::Client {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_str("application/vnd.github+json").unwrap(),
        );
        headers.insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        headers.insert(
            "X-GitHub-Api-Version",
            header::HeaderValue::from_str("2022-11-28").unwrap(),
        );

        reqwest::Client::builder()
            .user_agent(format!(
                "{}/{}",
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION")
            ))
            .default_headers(headers)
            .build()
            .expect("client to be valid")
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        future::{Future, poll_fn},
        task::Poll,
        time::Duration,
    };

    use axum::{Router, routing::get};
    use reqwest::header::HeaderValue;
    use tokio::{net::TcpListener, sync::Notify, task::JoinHandle, time::timeout};

    use crate::build::settings::Theme;

    use super::*;

    #[tokio::test]
    async fn collect_contributions_errors_when_pool_closed_with_pending_repositories() {
        // Setup collector with a closed pool and one pending repository
        let collector = collector_with_clients(1);
        collector.http_clients.close();
        let settings = sample_settings(vec!["org/repo".to_string()]);

        // Run collection
        let result = collector.collect_contributions(&settings).await;

        // Check exhaustion error is propagated
        let err = result.unwrap_err();
        assert_eq!(err.to_string(), NO_TOKENS_AVAILABLE_ERR);
    }

    #[test]
    fn error_message_parses_json_message_field() {
        assert_eq!(
            Collector::error_message(r#"{"message":"Git Repository is empty."}"#).as_deref(),
            Some("Git Repository is empty.")
        );
        assert_eq!(Collector::error_message(r#"{"message":"  "}"#), None);
        assert_eq!(Collector::error_message(r#"{"message":409}"#), None);
        assert_eq!(Collector::error_message(r#"{"status":"409"}"#), None);
        assert_eq!(Collector::error_message("<html>502 Bad Gateway</html>"), None);
    }

    #[tokio::test]
    async fn fetch_page_closes_pool_and_wakes_waiters_when_last_client_removed() {
        // Setup test server returning 403 with exhausted rate limit after a barrier
        let request_received = Arc::new(Notify::new());
        let release_response = Arc::new(Notify::new());
        let server = spawn_gated_test_server(
            StatusCode::FORBIDDEN,
            ratelimit_headers("0"),
            r#"{"message":"API rate limit exceeded"}"#,
            Arc::clone(&request_received),
            Arc::clone(&release_response),
        )
        .await;
        let collector = Arc::new(collector_with_clients(1));

        // Start first request and wait until it holds the only pooled client
        let first_collector = Arc::clone(&collector);
        let first_url = server.url.clone();
        let first = tokio::spawn(async move { first_collector.fetch_page(&first_url).await });
        timeout(Duration::from_secs(2), request_received.notified())
            .await
            .expect("first request to reach server");

        // Start a second request and poll it once so it is parked waiting on the pool
        let mut second = Box::pin(collector.fetch_page(&server.url));
        assert!(poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx))).await.is_pending());

        // Release first response so the last client is removed and the pool closes
        release_response.notify_one();

        // Check both the waiting request and a subsequent request fail promptly
        let first_err = timeout(Duration::from_secs(2), first)
            .await
            .expect("first request not to hang")
            .unwrap()
            .unwrap_err();
        assert!(first_err.to_string().contains("unexpected status code (403): API rate limit exceeded"));

        let second_err = timeout(Duration::from_secs(2), second)
            .await
            .expect("waiting request not to hang")
            .unwrap_err();
        assert_eq!(second_err.to_string(), NO_TOKENS_AVAILABLE_ERR);

        let third_err = timeout(Duration::from_secs(2), collector.fetch_page(&server.url))
            .await
            .expect("subsequent request not to hang")
            .unwrap_err();
        assert_eq!(third_err.to_string(), NO_TOKENS_AVAILABLE_ERR);
        assert!(collector.http_clients.is_closed());
    }

    #[tokio::test]
    async fn fetch_page_errors_on_non_empty_repository_conflict() {
        // Setup test server returning a generic conflict response
        let headers = ratelimit_headers("4999");
        let server = spawn_test_server(
            StatusCode::CONFLICT,
            headers,
            r#"{"message":"Repository is unavailable"}"#,
        )
        .await;
        let collector = collector_with_clients(1);

        // Fetch page
        let result = collector.fetch_page(&server.url).await;

        // Check error includes message and client stays in pool
        let err = result.unwrap_err();
        assert!(err.to_string().contains("unexpected status code (409): Repository is unavailable"));
        assert_eq!(collector.http_clients.status().size, 1);
    }

    #[tokio::test]
    async fn fetch_page_errors_on_non_json_error_body() {
        // Setup test server returning a 502 HTML response
        let server = spawn_test_server(
            StatusCode::BAD_GATEWAY,
            HeaderMap::new(),
            "<html>502 Bad Gateway</html>",
        )
        .await;
        let collector = collector_with_clients(1);

        // Fetch page
        let result = collector.fetch_page(&server.url).await;

        // Check error reports status code without raw HTML body
        let err = result.unwrap_err();
        assert_eq!(err.to_string(), "unexpected status code (502)");
        assert_eq!(collector.http_clients.status().size, 1);
    }

    #[tokio::test]
    async fn fetch_page_handles_invalid_ratelimit_header() {
        // Setup test server with non-integer rate limit header
        let headers = ratelimit_headers("not-an-int");
        let server = spawn_test_server(StatusCode::OK, headers, r#"[{"sha":"abc"}]"#).await;
        let collector = collector_with_clients(1);

        // Fetch page
        let (_, body) = collector.fetch_page(&server.url).await.unwrap();

        // Check body is returned and client stays in pool
        let body_file = body.expect("body file to be present");
        assert_eq!(
            fs::read_to_string(body_file.path()).unwrap(),
            r#"[{"sha":"abc"}]"#
        );
        assert_eq!(collector.http_clients.status().size, 1);
    }

    #[tokio::test]
    async fn fetch_page_handles_missing_ratelimit_header() {
        // Setup test server without x-ratelimit-remaining header
        let server = spawn_test_server(StatusCode::OK, HeaderMap::new(), r#"[{"sha":"abc"}]"#).await;
        let collector = collector_with_clients(1);

        // Fetch page
        let (_, body) = collector.fetch_page(&server.url).await.unwrap();

        // Check body is returned without panicking and client stays in pool
        let body_file = body.expect("body file to be present");
        assert_eq!(
            fs::read_to_string(body_file.path()).unwrap(),
            r#"[{"sha":"abc"}]"#
        );
        assert_eq!(collector.http_clients.status().size, 1);
    }

    #[tokio::test]
    async fn fetch_page_keeps_client_on_negative_ratelimit_header() {
        // Setup test server with malformed negative rate limit header
        let headers = ratelimit_headers("-1");
        let server = spawn_test_server(StatusCode::OK, headers, r#"[{"sha":"abc"}]"#).await;
        let collector = collector_with_clients(1);

        // Fetch page
        let (_, body) = collector.fetch_page(&server.url).await.unwrap();

        // Check negative value is treated as invalid and client stays in pool
        assert!(body.is_some());
        assert_eq!(collector.http_clients.status().size, 1);
        assert!(!collector.http_clients.is_closed());
    }

    #[tokio::test]
    async fn fetch_page_keeps_client_when_ratelimit_above_threshold() {
        // Setup test server with rate limit remaining just above threshold
        let headers = ratelimit_headers("101");
        let server = spawn_test_server(StatusCode::OK, headers, r#"[{"sha":"abc"}]"#).await;
        let collector = collector_with_clients(1);

        // Fetch page
        let (_, body) = collector.fetch_page(&server.url).await.unwrap();

        // Check body is returned and client stays in pool
        assert!(body.is_some());
        assert_eq!(collector.http_clients.status().size, 1);
        assert_eq!(collector.http_clients.status().available, 1);
    }

    #[tokio::test]
    async fn fetch_page_keeps_pool_open_when_other_clients_remain() {
        // Setup test servers for low and healthy rate limit responses
        let low_server =
            spawn_test_server(StatusCode::OK, ratelimit_headers("100"), r#"[{"sha":"first"}]"#).await;
        let healthy_server =
            spawn_test_server(StatusCode::OK, ratelimit_headers("4999"), r#"[{"sha":"second"}]"#).await;
        let collector = collector_with_clients(2);

        // Fetch first page, evicting one client while still reading its non-empty body
        let (_, first_body) = collector.fetch_page(&low_server.url).await.unwrap();
        let first_file = first_body.expect("first body file to be present");
        assert_eq!(
            fs::read_to_string(first_file.path()).unwrap(),
            r#"[{"sha":"first"}]"#
        );
        assert_eq!(collector.http_clients.status().size, 1);
        assert!(!collector.http_clients.is_closed());

        // Fetch second page using the remaining pooled client
        let (_, second_body) = collector.fetch_page(&healthy_server.url).await.unwrap();
        let second_file = second_body.expect("second body file to be present");
        assert_eq!(
            fs::read_to_string(second_file.path()).unwrap(),
            r#"[{"sha":"second"}]"#
        );
        assert_eq!(collector.http_clients.status().size, 1);
        assert!(!collector.http_clients.is_closed());
    }

    #[tokio::test]
    async fn fetch_page_removes_client_on_rate_limited_error() {
        // Setup test server returning 403 with exhausted rate limit
        let headers = ratelimit_headers("0");
        let server = spawn_test_server(StatusCode::FORBIDDEN, headers, r#"{"message":"rate limit"}"#).await;
        let collector = collector_with_clients(1);

        // Fetch page
        let result = collector.fetch_page(&server.url).await;

        // Check error is returned and exhausted client is removed from pool
        let err = result.unwrap_err();
        assert!(err.to_string().contains("unexpected status code (403): rate limit"));
        assert_eq!(collector.http_clients.status().size, 0);
        assert!(collector.http_clients.is_closed());
    }

    #[tokio::test]
    async fn fetch_page_removes_client_when_ratelimit_low() {
        // Setup test server with rate limit remaining at threshold
        let headers = ratelimit_headers("100");
        let server = spawn_test_server(StatusCode::OK, headers, "[]").await;
        let collector = collector_with_clients(1);

        // Fetch page
        let (_, body) = collector.fetch_page(&server.url).await.unwrap();

        // Check empty body returns None and client is removed from pool
        assert!(body.is_none());
        assert_eq!(collector.http_clients.status().size, 0);
        assert!(collector.http_clients.is_closed());
    }

    #[tokio::test]
    async fn fetch_page_returns_none_and_removes_client_for_empty_repo_with_low_ratelimit() {
        // Setup test server returning empty repository 409 with low rate limit
        let headers = ratelimit_headers("100");
        let server = spawn_test_server(
            StatusCode::CONFLICT,
            headers,
            r#"{"message":"Git Repository is empty.","status":"409"}"#,
        )
        .await;
        let collector = collector_with_clients(1);

        // Fetch page
        let (_, body) = collector.fetch_page(&server.url).await.unwrap();

        // Check empty page is returned and exhausted client is removed from pool
        assert!(body.is_none());
        assert_eq!(collector.http_clients.status().size, 0);
        assert!(collector.http_clients.is_closed());
    }

    #[tokio::test]
    async fn fetch_page_returns_none_for_empty_json_array_with_whitespace() {
        // Setup test server returning a whitespace-padded empty JSON array
        let headers = ratelimit_headers("4999");
        let server = spawn_test_server(StatusCode::OK, headers, "[\n\n]").await;
        let collector = collector_with_clients(1);

        // Fetch page
        let (_, body) = collector.fetch_page(&server.url).await.unwrap();

        // Check empty body returns None and client stays in pool
        assert!(body.is_none());
        assert_eq!(collector.http_clients.status().size, 1);
    }

    #[tokio::test]
    async fn fetch_page_returns_none_for_empty_repository_conflict() {
        // Setup test server returning GitHub empty repository 409 response
        let headers = ratelimit_headers("4999");
        let server = spawn_test_server(
            StatusCode::CONFLICT,
            headers,
            r#"{"message":"Git Repository is empty.","documentation_url":"https://docs.github.com/rest/commits/commits#list-commits","status":"409"}"#,
        )
        .await;
        let collector = collector_with_clients(1);

        // Fetch page
        let (_, body) = collector.fetch_page(&server.url).await.unwrap();

        // Check empty repository is treated as empty page and client stays in pool
        assert!(body.is_none());
        assert_eq!(collector.http_clients.status().size, 1);
    }

    #[test]
    fn is_empty_json_array_handles_edge_cases() {
        assert!(Collector::is_empty_json_array("[]"));
        assert!(Collector::is_empty_json_array("[\n\n]"));
        assert!(Collector::is_empty_json_array(" [ \t ] "));
        assert!(!Collector::is_empty_json_array(""));
        assert!(!Collector::is_empty_json_array("[1]"));
        assert!(!Collector::is_empty_json_array("[[]]"));
        assert!(!Collector::is_empty_json_array("[]x"));
    }

    #[test]
    fn is_ratelimit_low_handles_non_utf8_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            RATELIMIT_REMAINING_HEADER,
            HeaderValue::from_bytes(&[0xff]).unwrap(),
        );

        assert!(!Collector::is_ratelimit_low(&headers));
    }

    // Helpers.

    /// Local HTTP server handle that aborts on drop.
    struct TestServer {
        handle: JoinHandle<()>,
        url: String,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    /// Create a Collector backed by the requested number of test HTTP clients.
    fn collector_with_clients(count: usize) -> Collector {
        let clients = (0..count)
            .map(|idx| Collector::new_http_client(&format!("test-token-{idx}")))
            .collect::<Vec<_>>();
        Collector {
            cache_db_file: String::new(),
            cache_lock: Arc::new(Mutex::new(())),
            http_clients: Pool::from(clients),
        }
    }

    /// Create response headers containing x-ratelimit-remaining.
    fn ratelimit_headers(remaining: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            RATELIMIT_REMAINING_HEADER,
            HeaderValue::from_str(remaining).unwrap(),
        );
        headers
    }

    /// Create minimal settings with the repositories provided.
    fn sample_settings(repositories: Vec<String>) -> Settings {
        Settings {
            organizations: vec![],
            repositories,
            theme: Theme {
                base_url: String::new(),
                email_subject: String::new(),
                favicon_url: String::new(),
                logo_url: String::new(),
                og_description: String::new(),
                og_image_url: String::new(),
                og_title: String::new(),
                social_message: String::new(),
            },
        }
    }

    /// Spawn a local HTTP server that pauses before sending its response.
    async fn spawn_gated_test_server(
        status: StatusCode,
        headers: HeaderMap,
        body: &'static str,
        request_received: Arc<Notify>,
        release_response: Arc<Notify>,
    ) -> TestServer {
        let app = Router::new().route(
            "/",
            get(move || {
                let headers = headers.clone();
                let request_received = Arc::clone(&request_received);
                let release_response = Arc::clone(&release_response);
                async move {
                    request_received.notify_one();
                    release_response.notified().await;
                    (status, headers, body)
                }
            }),
        );
        spawn_router(app).await
    }

    /// Spawn a local HTTP server serving the provided router.
    async fn spawn_router(app: Router) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        TestServer {
            handle,
            url: format!("http://{addr}/"),
        }
    }

    /// Spawn a local HTTP server returning the provided status, headers, and body.
    async fn spawn_test_server(status: StatusCode, headers: HeaderMap, body: &'static str) -> TestServer {
        let app = Router::new().route(
            "/",
            get(move || {
                let headers = headers.clone();
                async move { (status, headers, body) }
            }),
        );
        spawn_router(app).await
    }
}
