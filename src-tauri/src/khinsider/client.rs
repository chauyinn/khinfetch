use std::time::Duration;

use reqwest::header::{
    HeaderMap, ACCEPT, ACCEPT_LANGUAGE, REFERER, RETRY_AFTER, UPGRADE_INSECURE_REQUESTS,
};
use reqwest::{redirect::Policy, Client, StatusCode};
use url::Url;

use crate::domain::{AlbumDetails, AlbumSummary, AppError, AppResult};

use super::parser::{
    parse_album_details, parse_download_variants, parse_search_results, ResolvedVariant,
};
use super::url_policy::{validate_html_url, validate_source, validate_source_url, SourceUrl};

const BASE_URL: &str = "https://downloads.khinsider.com/";
const MAX_HTML_BYTES: u64 = 8 * 1024 * 1024;

pub const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36";

pub(crate) const CLOUDFLARE_CHALLENGE_MESSAGE: &str =
    "Blocked by a Cloudflare security challenge (HTTP 403). Your current network or proxy node may be restricted; try switching networks or nodes and retry.";

pub(crate) fn is_cloudflare_challenge(status: StatusCode, headers: &HeaderMap) -> bool {
    status == StatusCode::FORBIDDEN
        && headers
            .get("cf-mitigated")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("challenge"))
}

#[derive(Clone)]
pub struct KhinsiderClient {
    client: Client,
    base_url: Url,
}

impl KhinsiderClient {
    pub fn new(_version: &str) -> AppResult<Self> {
        let client = Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirect(Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 {
                    return attempt.error(std::io::Error::other("too many HTML redirects"));
                }
                if validate_html_url(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error(std::io::Error::other("HTML redirect is not allowed"))
                }
            }))
            .build()
            .map_err(|error| {
                AppError::internal(format!("Failed to initialize HTTP client: {error}"))
            })?;
        let base_url =
            Url::parse(BASE_URL).map_err(|error| AppError::internal(error.to_string()))?;
        Ok(Self { client, base_url })
    }

    pub async fn search(&self, query: &str) -> AppResult<Vec<AlbumSummary>> {
        let mut url = self
            .base_url
            .join("search")
            .map_err(|error| AppError::internal(error.to_string()))?;
        url.query_pairs_mut()
            .append_pair("search", query)
            .append_pair("albumListSize", "compact");
        let (final_url, html) = self.fetch_html(url).await?;
        parse_search_results(&html, &final_url).map_err(Into::into)
    }

    pub async fn album_details(&self, source: &SourceUrl) -> AppResult<AlbumDetails> {
        let (final_url, html) = self.fetch_html(source.url.clone()).await?;
        let final_source = validate_source(&final_url)?;
        parse_album_details(&html, &final_source.url, final_source.kind).map_err(Into::into)
    }

    pub(crate) async fn resolve_track_variants(
        &self,
        track_page_url: &str,
    ) -> AppResult<Vec<ResolvedVariant>> {
        let source = validate_source_url(track_page_url)?;
        let (final_url, html) = self.fetch_html(source.url).await?;
        validate_source(&final_url)?;
        parse_download_variants(&html, &final_url).map_err(Into::into)
    }

    async fn fetch_html(&self, url: Url) -> AppResult<(Url, String)> {
        if !validate_html_url(&url) {
            return Err(
                AppError::invalid_url("Request URL does not belong to Khinsider")
                    .with_key("url_not_khinsider"),
            );
        }

        let mut last_error: Option<AppError> = None;
        for attempt in 0..=3 {
            let response = self
                .client
                .get(url.clone())
                .header(
                    ACCEPT,
                    "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8",
                )
                .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9")
                .header(REFERER, BASE_URL)
                .header("Sec-Fetch-Site", "same-origin")
                .header("Sec-Fetch-Mode", "navigate")
                .header("Sec-Fetch-Dest", "document")
                .header("Sec-Fetch-User", "?1")
                .header(UPGRADE_INSECURE_REQUESTS, "1")
                .send()
                .await;

            let response = match response {
                Ok(response) => response,
                Err(error) if attempt < 3 && (error.is_timeout() || error.is_connect()) => {
                    let detail = error.to_string();
                    last_error = Some(
                        AppError::network(format!("Network request failed: {detail}"), true)
                            .with_key("network_request_failed")
                            .with_param("detail", detail),
                    );
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                    continue;
                }
                Err(error) => {
                    let detail = error.to_string();
                    return Err(AppError::network(
                        format!("Network request failed: {detail}"),
                        true,
                    )
                    .with_key("network_request_failed")
                    .with_param("detail", detail));
                }
            };

            let status = response.status();
            if status == StatusCode::TOO_MANY_REQUESTS {
                if attempt < 3 {
                    let delay = response
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.parse::<u64>().ok())
                        .unwrap_or(1 << attempt);
                    tokio::time::sleep(Duration::from_secs(delay.min(30))).await;
                    continue;
                }
                return Err(AppError::rate_limited(
                    "Too many requests to the site. Please try again later",
                )
                .with_key("rate_limited"));
            }
            if status.is_server_error() && attempt < 3 {
                last_error = Some(
                    AppError::network(format!("Site returned HTTP {status}"), true)
                        .with_key("site_http_status")
                        .with_param("status", status.to_string()),
                );
                tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                continue;
            }
            if !status.is_success() {
                if is_cloudflare_challenge(status, response.headers()) {
                    return Err(AppError::network(CLOUDFLARE_CHALLENGE_MESSAGE, false)
                        .with_key("cloudflare_challenge"));
                }
                let retryable = status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT;
                return Err(
                    AppError::network(format!("Site returned HTTP {status}"), retryable)
                        .with_key("site_http_status")
                        .with_param("status", status.to_string()),
                );
            }
            if response
                .content_length()
                .is_some_and(|length| length > MAX_HTML_BYTES)
            {
                return Err(AppError::parse_changed(
                    "Page content exceeded the maximum allowed size",
                )
                .with_key("page_too_large"));
            }

            let final_url = response.url().clone();
            let bytes = response.bytes().await.map_err(|error| {
                let detail = error.to_string();
                AppError::network(format!("Failed to read page: {detail}"), true)
                    .with_key("page_read_failed")
                    .with_param("detail", detail)
            })?;
            if bytes.len() as u64 > MAX_HTML_BYTES {
                return Err(AppError::parse_changed(
                    "Page content exceeded the maximum allowed size",
                )
                .with_key("page_too_large"));
            }
            return Ok((final_url, String::from_utf8_lossy(&bytes).into_owned()));
        }

        Err(last_error.unwrap_or_else(|| {
            AppError::network("Network request failed", true).with_key("network_request_failed")
        }))
    }
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderMap, HeaderValue};
    use reqwest::StatusCode;

    use super::is_cloudflare_challenge;

    #[test]
    fn detects_cloudflare_challenge_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-mitigated", HeaderValue::from_static("challenge"));
        assert!(is_cloudflare_challenge(StatusCode::FORBIDDEN, &headers));

        headers.insert("cf-mitigated", HeaderValue::from_static("Challenge"));
        assert!(is_cloudflare_challenge(StatusCode::FORBIDDEN, &headers));
        assert!(!is_cloudflare_challenge(StatusCode::OK, &headers));

        assert!(!is_cloudflare_challenge(
            StatusCode::FORBIDDEN,
            &HeaderMap::new()
        ));
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    #[tokio::test]
    #[ignore]
    async fn test_live_album_details() {
        let client = KhinsiderClient::new("0.1.3").unwrap();
        let source =
            validate_source_url("https://downloads.khinsider.com/game-soundtracks/album/minecraft")
                .unwrap();
        let details = client.album_details(&source).await;
        println!(
            "Details result: {:?}",
            details.as_ref().map(|d| &d.summary.title)
        );
        assert!(details.is_ok());
    }

    #[tokio::test]
    #[ignore]
    async fn test_live_search_and_aria_math() {
        let client = KhinsiderClient::new("0.1.3").unwrap();
        let search_results = client.search("minecraft").await.unwrap();
        println!("Search count: {}", search_results.len());
        let aria_math = search_results
            .iter()
            .find(|s| s.title.contains("Aria Math"))
            .expect("Aria Math found");
        println!("Aria Math URL: {}", aria_math.source_url);
        let source = validate_source_url(&aria_math.source_url).unwrap();
        let details = client.album_details(&source).await.unwrap();
        println!("Aria Math tracks count: {}", details.tracks.len());
        assert!(!details.tracks.is_empty());
    }
}
