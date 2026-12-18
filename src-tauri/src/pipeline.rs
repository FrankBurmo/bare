//! Felles innlastingspipeline for HTTP, Gemini og Gopher.

use crate::converter;
use crate::fetcher::Fetcher;
use crate::gemini::{GeminiClient, GeminiError, GeminiOutcome};
use crate::gemtext;
use crate::gopher::{self, GopherContentType, GopherError, GopherItem};
use crate::gophermap;
use crate::markdown;
use crate::mutex::lock_or_recover;
use crate::settings::{ConversionMode, SETTINGS};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex};
use url::Url;

const CACHE_CAPACITY: NonZeroUsize =
    NonZeroUsize::new(50).expect("cache capacity must be positive");
static RENDER_CACHE: LazyLock<Mutex<lru::LruCache<String, RenderedPage>>> =
    LazyLock::new(|| Mutex::new(lru::LruCache::new(CACHE_CAPACITY)));

static FETCHER: LazyLock<Fetcher> = LazyLock::new(Fetcher::new);
static GEMINI_CLIENT: LazyLock<GeminiClient> = LazyLock::new(GeminiClient::new);

/// Resultat fra markdown-rendering, også brukt av lokale IPC-kommandoer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderedPage {
    /// HTML-innhold
    pub html: String,
    /// Tittel ekstrahert fra markdown (hvis funnet)
    pub title: Option<String>,
    /// URL-en som ble brukt (etter eventuelle redirects)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Om innholdet ble hentet fra nettverket
    #[serde(default)]
    pub is_remote: bool,
    /// Om innholdet ble konvertert fra et annet format
    #[serde(default)]
    pub was_converted: bool,
}

/// Svar på en ekstern innlasting. Brukervalg er ikke feil.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LoadOutcome {
    Page {
        page: RenderedPage,
    },
    NeedsConversion {
        url: String,
    },
    NeedsInput {
        prompt: String,
        sensitive: bool,
        url: String,
    },
    NeedsSearch {
        url: String,
    },
}

/// Maskinlesbar feilkode for innlastingskommandoer.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum LoadErrorCode {
    InvalidUrl,
    HttpFetch,
    GeminiFetch,
    GopherFetch,
    MarkdownOnly,
    UnsupportedContent,
    CertificateChanged,
    ClientCertificateRequired,
}

/// Feil ved ekstern innlasting. `detail` inneholder kontekst fra protokollen.
#[derive(Debug, Serialize)]
pub struct LoadError {
    code: LoadErrorCode,
    detail: String,
}

impl LoadError {
    pub(crate) fn new(code: LoadErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

/// Lastestatus med oversettelsesnøkkel og eventuelle interpoleringsverdier.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "key", content = "args")]
pub(crate) enum LoadingStatus {
    #[serde(rename = "status.lookup")]
    Lookup {
        protocol: &'static str,
        host: String,
    },
    #[serde(rename = "status.connectHost")]
    ConnectHost {
        protocol: &'static str,
        host: String,
    },
    #[serde(rename = "status.geminiHandshake")]
    GeminiHandshake { host: String },
    #[serde(rename = "status.gopherSearch")]
    GopherSearch { host: String },
    #[serde(rename = "status.openingFile")]
    OpeningFile { filename: String },
    #[serde(rename = "status.transfer")]
    Transfer { bytes: usize },
    #[serde(rename = "status.converting")]
    Converting { format: &'static str },
    #[serde(rename = "status.convertingSearch")]
    ConvertingSearch,
    #[serde(rename = "status.convertingError")]
    ConvertingError,
    #[serde(rename = "status.rendering")]
    Rendering,
    #[serde(rename = "status.renderingText")]
    RenderingText,
    #[serde(rename = "status.loaded")]
    Loaded,
    #[serde(rename = "status.cached")]
    Cached,
    #[serde(rename = "status.fetchFailed")]
    FetchFailed,
    #[serde(rename = "status.waitingForChoice")]
    WaitingForChoice,
    #[serde(rename = "status.waitingForInput")]
    WaitingForInput,
    #[serde(rename = "status.certificateChanged")]
    CertificateChanged,
    #[serde(rename = "status.clientCertificateRequired")]
    ClientCertificateRequired,
    #[serde(rename = "status.markdownOnly")]
    MarkdownOnly,
}

/// Mottaker for lastestatus, uavhengig av IPC.
pub(crate) type Status<'a> = &'a (dyn Fn(LoadingStatus) + Sync);

/// Adapter for henting av dokumenter med én protokoll.
pub(crate) trait Protocol: Send + Sync {
    fn fetch<'a>(
        &'a self,
        url: &'a str,
        status: Status<'a>,
    ) -> impl Future<Output = Result<Fetched, LoadError>> + Send + 'a;

    fn cache_policy(&self) -> CachePolicy {
        CachePolicy::ReadWrite
    }
}

/// Cachetilgang for ulike innlastingstyper.
#[derive(Clone, Copy)]
pub(crate) enum CachePolicy {
    ReadWrite,
    WriteOnly,
    Bypass,
}

/// Nettverksrespons før normalisering, eller en forespørsel om brukerinput.
pub(crate) enum Fetched {
    Document(RawDocument),
    NeedsInput {
        prompt: String,
        sensitive: bool,
        url: String,
    },
    NeedsSearch {
        url: String,
    },
}

/// Dokument fra nettverket før normalisering og rendering.
pub(crate) struct RawDocument {
    body: RawBody,
    final_url: String,
    bytes: usize,
}

enum RawBody {
    Markdown(String),
    Html(String, HtmlPolicy),
    Gemtext(String),
    GeminiText(String),
    Gophermap(Vec<GopherItem>, GophermapKind),
}

enum HtmlPolicy {
    UseHttpSettings(Option<String>),
    Convert,
}

enum GophermapKind {
    Menu,
    Error,
    Search(String),
}

/// Hent, normaliser, render og cache et eksternt dokument.
pub(crate) async fn load(
    url: &str,
    protocol: &impl Protocol,
    status: Status<'_>,
) -> Result<LoadOutcome, LoadError> {
    let cache_policy = protocol.cache_policy();
    if matches!(cache_policy, CachePolicy::ReadWrite) {
        let cached = lock_or_recover(&RENDER_CACHE, "render-cache")
            .get(url)
            .cloned();
        if let Some(page) = cached {
            status(LoadingStatus::Cached);
            return Ok(LoadOutcome::Page { page });
        }
    }

    let RawDocument {
        body,
        final_url,
        bytes,
    } = match protocol.fetch(url, status).await? {
        Fetched::Document(document) => document,
        Fetched::NeedsInput {
            prompt,
            sensitive,
            url,
        } => {
            status(LoadingStatus::WaitingForInput);
            return Ok(LoadOutcome::NeedsInput {
                prompt,
                sensitive,
                url,
            });
        }
        Fetched::NeedsSearch { url } => {
            status(LoadingStatus::WaitingForInput);
            return Ok(LoadOutcome::NeedsSearch { url });
        }
    };
    status(LoadingStatus::Transfer { bytes });
    let Normalized::Markdown(document) = normalize_to_markdown(body, &final_url, status)? else {
        status(LoadingStatus::WaitingForChoice);
        return Ok(LoadOutcome::NeedsConversion { url: final_url });
    };

    if let Some(message) = document.render_status {
        status(message);
    }
    let page = RenderedPage {
        html: markdown::render(&document.markdown),
        title: document.title,
        url: Some(final_url.clone()),
        is_remote: true,
        was_converted: document.was_converted,
    };
    status(LoadingStatus::Loaded);

    if !matches!(cache_policy, CachePolicy::Bypass) {
        let mut cache = lock_or_recover(&RENDER_CACHE, "render-cache");
        if final_url != url {
            cache.put(final_url, page.clone());
        }
        cache.put(url.to_string(), page.clone());
    }
    Ok(LoadOutcome::Page { page })
}

enum Normalized {
    Markdown(MarkdownDocument),
    NeedsConversion,
}

struct MarkdownDocument {
    markdown: String,
    title: Option<String>,
    was_converted: bool,
    render_status: Option<LoadingStatus>,
}

impl MarkdownDocument {
    fn new(markdown: String, title: Option<String>, was_converted: bool) -> Self {
        let title = title.or_else(|| markdown::extract_title(&markdown));
        Self {
            markdown,
            title,
            was_converted,
            render_status: Some(LoadingStatus::Rendering),
        }
    }
}

fn normalize_to_markdown(
    body: RawBody,
    final_url: &str,
    status: Status<'_>,
) -> Result<Normalized, LoadError> {
    let document = match body {
        RawBody::Markdown(content) => MarkdownDocument::new(content, None, false),
        RawBody::Html(content, policy) => {
            let (conversion_mode, readability_enabled) = {
                let settings = lock_or_recover(&SETTINGS, "innstillinger");
                (
                    settings.conversion_mode.clone(),
                    settings.readability_enabled,
                )
            };
            if let HtmlPolicy::UseHttpSettings(content_type) = policy {
                match conversion_mode {
                    ConversionMode::MarkdownOnly => {
                        status(LoadingStatus::MarkdownOnly);
                        return Err(LoadError::new(
                            LoadErrorCode::MarkdownOnly,
                            content_type.unwrap_or_default(),
                        ));
                    }
                    ConversionMode::AskEverytime => return Ok(Normalized::NeedsConversion),
                    ConversionMode::ConvertAll => {}
                }
            }
            status(LoadingStatus::Converting { format: "HTML" });
            let result =
                converter::html_to_markdown(&content, Some(final_url), readability_enabled);
            MarkdownDocument::new(result.markdown, result.title, true)
        }
        RawBody::Gemtext(content) => {
            status(LoadingStatus::Converting { format: "Gemtext" });
            let result = gemtext::gemtext_to_markdown(&content);
            MarkdownDocument::new(result.markdown, result.title, true)
        }
        RawBody::GeminiText(content) => MarkdownDocument {
            markdown: format!("```\n{content}\n```"),
            title: None,
            was_converted: true,
            render_status: Some(LoadingStatus::RenderingText),
        },
        RawBody::Gophermap(items, kind) => {
            status(match &kind {
                GophermapKind::Menu => LoadingStatus::Converting {
                    format: "Gophermap",
                },
                GophermapKind::Error => LoadingStatus::ConvertingError,
                GophermapKind::Search(_) => LoadingStatus::ConvertingSearch,
            });
            let result = gophermap::to_markdown(&items, final_url);
            match kind {
                GophermapKind::Menu => MarkdownDocument::new(result.markdown, result.title, true),
                GophermapKind::Error => MarkdownDocument {
                    markdown: result.markdown,
                    title: Some("Gopher-feil".to_string()),
                    was_converted: true,
                    render_status: None,
                },
                GophermapKind::Search(query) => MarkdownDocument::new(
                    result.markdown,
                    result
                        .title
                        .or_else(|| Some(format!("Søkeresultater: {query}"))),
                    true,
                ),
            }
        }
    };
    Ok(Normalized::Markdown(document))
}

fn extract_host(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_string))
        .unwrap_or_else(|| url.to_string())
}

/// HTTP-navigasjon eller konvertering etter eksplisitt samtykke.
pub(crate) enum Http {
    Navigate,
    Convert,
}

impl Protocol for Http {
    async fn fetch<'a>(&'a self, url: &'a str, status: Status<'a>) -> Result<Fetched, LoadError> {
        let parsed = Fetcher::validate_url(url).map_err(|error| {
            status(LoadingStatus::FetchFailed);
            LoadError::new(LoadErrorCode::InvalidUrl, error.to_string())
        })?;
        let host = parsed.host_str().unwrap_or(url);
        let (lookup_protocol, connect_protocol) = if parsed.scheme() == "https" {
            ("🔒 HTTPS", "🔒 HTTPS/TLS")
        } else {
            ("🌐 HTTP", "🌐 HTTP")
        };
        status(LoadingStatus::Lookup {
            protocol: lookup_protocol,
            host: host.to_string(),
        });
        status(LoadingStatus::ConnectHost {
            protocol: connect_protocol,
            host: host.to_string(),
        });

        let result = FETCHER.fetch(url).await.map_err(|error| {
            status(LoadingStatus::FetchFailed);
            LoadError::new(LoadErrorCode::HttpFetch, error.to_string())
        })?;

        let bytes = result.content.len();
        let body = match self {
            Self::Convert => RawBody::Html(result.content, HtmlPolicy::Convert),
            Self::Navigate if result.is_markdown => RawBody::Markdown(result.content),
            Self::Navigate => RawBody::Html(
                result.content,
                HtmlPolicy::UseHttpSettings(result.content_type),
            ),
        };
        Ok(Fetched::Document(RawDocument {
            body,
            final_url: result.final_url,
            bytes,
        }))
    }

    fn cache_policy(&self) -> CachePolicy {
        match self {
            Self::Navigate => CachePolicy::ReadWrite,
            Self::Convert => CachePolicy::Bypass,
        }
    }
}

/// Gemini over TLS med TOFU.
pub(crate) struct Gemini;

impl Protocol for Gemini {
    async fn fetch<'a>(&'a self, url: &'a str, status: Status<'a>) -> Result<Fetched, LoadError> {
        status(LoadingStatus::GeminiHandshake {
            host: extract_host(url),
        });
        let response = match GEMINI_CLIENT
            .fetch(url)
            .await
            .map_err(|error| gemini_error(error, status))?
        {
            GeminiOutcome::Page(response) => response,
            GeminiOutcome::NeedsInput {
                prompt,
                sensitive,
                url,
            } => {
                return Ok(Fetched::NeedsInput {
                    prompt,
                    sensitive,
                    url,
                });
            }
        };

        let content = response.body;
        let bytes = content.len();
        let body = if response.meta.is_empty() || response.meta.starts_with("text/gemini") {
            RawBody::Gemtext(content)
        } else if response.meta.starts_with("text/") {
            RawBody::GeminiText(content)
        } else {
            status(LoadingStatus::Transfer { bytes });
            return Err(LoadError::new(
                LoadErrorCode::UnsupportedContent,
                response.meta,
            ));
        };
        Ok(Fetched::Document(RawDocument {
            body,
            final_url: response.final_url,
            bytes,
        }))
    }
}

fn gemini_error(error: GeminiError, status: Status<'_>) -> LoadError {
    let (message, code) = match &error {
        GeminiError::CertificateChanged { .. } => (
            LoadingStatus::CertificateChanged,
            LoadErrorCode::CertificateChanged,
        ),
        GeminiError::ClientCertRequired => (
            LoadingStatus::ClientCertificateRequired,
            LoadErrorCode::ClientCertificateRequired,
        ),
        GeminiError::InvalidUrl(_) => (LoadingStatus::FetchFailed, LoadErrorCode::InvalidUrl),
        _ => (LoadingStatus::FetchFailed, LoadErrorCode::GeminiFetch),
    };
    status(message);
    LoadError::new(code, error.to_string())
}

/// Gopher-navigasjon eller søk med brukerinput.
pub(crate) enum Gopher<'a> {
    Navigate,
    Search(&'a str),
}

impl Protocol for Gopher<'_> {
    async fn fetch<'a>(&'a self, url: &'a str, status: Status<'a>) -> Result<Fetched, LoadError> {
        let host = extract_host(url);
        let (response, menu_kind) = match self {
            Self::Navigate => {
                status(LoadingStatus::ConnectHost {
                    protocol: "🐿️ Gopher",
                    host,
                });
                let response = match gopher::fetch(url).await {
                    Ok(response) => response,
                    Err(GopherError::SearchInputRequired) => {
                        return Ok(Fetched::NeedsSearch {
                            url: url.to_string(),
                        });
                    }
                    Err(error) => return Err(gopher_error(error, status)),
                };
                (response, GophermapKind::Menu)
            }
            Self::Search(query) => {
                status(LoadingStatus::GopherSearch { host });
                let response = gopher::search(url, query)
                    .await
                    .map_err(|error| gopher_error(error, status))?;
                (response, GophermapKind::Search(query.to_string()))
            }
        };
        let bytes = response.body.len();
        let body = match response.content_type {
            GopherContentType::Menu => RawBody::Gophermap(response.items, menu_kind),
            GopherContentType::Text => RawBody::Markdown(response.body),
            GopherContentType::Html => RawBody::Html(response.body, HtmlPolicy::Convert),
            GopherContentType::Error => RawBody::Gophermap(response.items, GophermapKind::Error),
            GopherContentType::Search => {
                return Ok(Fetched::NeedsSearch {
                    url: url.to_string(),
                });
            }
        };
        Ok(Fetched::Document(RawDocument {
            body,
            final_url: response.final_url,
            bytes,
        }))
    }

    fn cache_policy(&self) -> CachePolicy {
        match self {
            Self::Navigate => CachePolicy::ReadWrite,
            Self::Search(_) => CachePolicy::WriteOnly,
        }
    }
}

fn gopher_error(error: GopherError, status: Status<'_>) -> LoadError {
    status(LoadingStatus::FetchFailed);
    let code = if matches!(&error, GopherError::InvalidUrl(_)) {
        LoadErrorCode::InvalidUrl
    } else {
        LoadErrorCode::GopherFetch
    };
    LoadError::new(code, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture<'a> {
        fetches: &'a AtomicUsize,
        final_url: &'a str,
        cache_policy: CachePolicy,
    }

    impl Protocol for Fixture<'_> {
        async fn fetch<'a>(&'a self, _: &'a str, _: Status<'a>) -> Result<Fetched, LoadError> {
            self.fetches.fetch_add(1, Ordering::Relaxed);
            let content = "# Pipeline".to_string();
            Ok(Fetched::Document(RawDocument {
                bytes: content.len(),
                body: RawBody::Markdown(content),
                final_url: self.final_url.to_string(),
            }))
        }

        fn cache_policy(&self) -> CachePolicy {
            self.cache_policy
        }
    }

    #[tokio::test]
    async fn renders_and_reuses_redirects_by_both_urls() {
        let original = "https://pipeline.test/redirect";
        let final_url = "https://pipeline.test/document.md";
        let fetches = AtomicUsize::new(0);
        let protocol = Fixture {
            fetches: &fetches,
            final_url,
            cache_policy: CachePolicy::ReadWrite,
        };
        let messages = Mutex::new(Vec::new());
        let status = |message| {
            messages
                .lock()
                .unwrap()
                .push(serde_json::to_value(message).unwrap());
        };

        for url in [original, final_url, original] {
            let LoadOutcome::Page { page } = load(url, &protocol, &status).await.unwrap() else {
                panic!("expected a rendered page");
            };
            assert!(page.html.contains(">Pipeline</h1>"));
            assert_eq!(page.title.as_deref(), Some("Pipeline"));
            assert_eq!(page.url.as_deref(), Some(final_url));
            assert!(page.is_remote);
            assert!(!page.was_converted);
        }
        assert_eq!(fetches.load(Ordering::Relaxed), 1);
        let messages = messages.into_inner().unwrap();
        assert_eq!(
            messages,
            [
                json!({"key": "status.transfer", "args": {"bytes": 10}}),
                json!({"key": "status.rendering"}),
                json!({"key": "status.loaded"}),
                json!({"key": "status.cached"}),
                json!({"key": "status.cached"}),
            ]
        );
    }

    #[test]
    fn gemini_plain_text_does_not_promote_markdown_headings() {
        let normalized = normalize_to_markdown(
            RawBody::GeminiText("# Not a heading".to_string()),
            "gemini://pipeline.test/plain",
            &|_| {},
        )
        .unwrap();
        let Normalized::Markdown(document) = normalized else {
            panic!("expected a Markdown document");
        };

        let html = markdown::render(&document.markdown);
        assert!(html.contains("<pre"));
        assert!(!html.contains("<h1"));
        assert_eq!(document.title, None);
        assert!(document.was_converted);
    }

    #[tokio::test]
    async fn gopher_search_prompt_is_a_success_but_invalid_urls_are_errors() {
        let url = "gopher://pipeline.test/7search";
        let outcome = load(url, &Gopher::Navigate, &|_| {}).await.unwrap();
        assert_eq!(
            serde_json::to_value(outcome).unwrap(),
            json!({"kind": "needsSearch", "url": url})
        );

        let error = load("not a URL", &Gopher::Navigate, &|_| {})
            .await
            .unwrap_err();
        let error = serde_json::to_value(error).unwrap();
        assert_eq!(error["code"], "invalidUrl");
        assert!(error["detail"].as_str().is_some_and(|s| !s.is_empty()));
    }

    #[test]
    fn prompts_keep_urls_and_server_text_as_separate_fields() {
        let url = "https://pipeline.test/article?next=https://pipeline.test/";
        assert_eq!(
            serde_json::to_value(LoadOutcome::NeedsConversion {
                url: url.to_string(),
            })
            .unwrap(),
            json!({"kind": "needsConversion", "url": url})
        );
        let url = "gemini://pipeline.test/redirect-target";
        let prompt = "Token: please enter a value";
        assert_eq!(
            serde_json::to_value(LoadOutcome::NeedsInput {
                prompt: prompt.to_string(),
                sensitive: true,
                url: url.to_string(),
            })
            .unwrap(),
            json!({"kind": "needsInput", "prompt": prompt, "sensitive": true, "url": url})
        );
    }

    #[tokio::test]
    async fn explicit_conversion_bypasses_cache_but_search_results_are_written() {
        for (url, cache_policy, expected_fetches) in [
            (
                "https://pipeline.test/explicit",
                Http::Convert.cache_policy(),
                3,
            ),
            (
                "gopher://pipeline.test/7cached-search",
                Gopher::Search("term").cache_policy(),
                2,
            ),
        ] {
            let fetches = AtomicUsize::new(0);
            let protocol = Fixture {
                fetches: &fetches,
                final_url: url,
                cache_policy,
            };
            let navigation = Fixture {
                cache_policy: CachePolicy::ReadWrite,
                ..protocol
            };
            load(url, &protocol, &|_| {}).await.unwrap();
            load(url, &navigation, &|_| {}).await.unwrap();
            load(url, &protocol, &|_| {}).await.unwrap();
            load(url, &navigation, &|_| {}).await.unwrap();
            assert_eq!(fetches.load(Ordering::Relaxed), expected_fetches);
        }
    }
}
