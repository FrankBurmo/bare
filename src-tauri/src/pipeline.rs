//! Felles innlastingspipeline for HTTP, Gemini og Gopher.

use crate::converter;
use crate::fetcher::Fetcher;
use crate::gemini::{GeminiClient, GeminiError};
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

const CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(50).expect("cache capacity must be positive");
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

/// Mottaker for lastestatus, uavhengig av IPC.
pub(crate) type Status<'a> = &'a (dyn Fn(&str) + Sync);

/// Adapter for henting av dokumenter med én protokoll.
pub(crate) trait Protocol: Send + Sync {
    fn fetch<'a>(
        &'a self,
        url: &'a str,
        status: Status<'a>,
    ) -> impl Future<Output = Result<RawDocument, String>> + Send + 'a;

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

/// Respons fra nettverket før normalisering og rendering.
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
) -> Result<RenderedPage, String> {
    let cache_policy = protocol.cache_policy();
    if matches!(cache_policy, CachePolicy::ReadWrite) {
        let cached = lock_or_recover(&RENDER_CACHE, "render-cache")
            .get(url)
            .cloned();
        if let Some(page) = cached {
            status("Dokument: Hentet fra cache");
            return Ok(page);
        }
    }

    let RawDocument {
        body,
        final_url,
        bytes,
    } = protocol.fetch(url, status).await?;
    report_transfer(status, bytes);
    let document = normalize_to_markdown(body, &final_url, status)?;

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
    status("Dokument: Ferdig");

    if !matches!(cache_policy, CachePolicy::Bypass) {
        let mut cache = lock_or_recover(&RENDER_CACHE, "render-cache");
        if final_url != url {
            cache.put(final_url, page.clone());
        }
        cache.put(url.to_string(), page.clone());
    }
    Ok(page)
}

struct MarkdownDocument {
    markdown: String,
    title: Option<String>,
    was_converted: bool,
    render_status: Option<&'static str>,
}

impl MarkdownDocument {
    fn new(markdown: String, title: Option<String>, was_converted: bool) -> Self {
        let title = title.or_else(|| markdown::extract_title(&markdown));
        Self {
            markdown,
            title,
            was_converted,
            render_status: Some("Rendrer markdown..."),
        }
    }
}

fn normalize_to_markdown(
    body: RawBody,
    final_url: &str,
    status: Status<'_>,
) -> Result<MarkdownDocument, String> {
    Ok(match body {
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
                        status("Stoppet: Kun markdown");
                        return Err(format!(
                            "Innholdet er ikke markdown (Content-Type: {:?}). Konvertering er deaktivert i innstillingene.",
                            content_type
                        ));
                    }
                    ConversionMode::AskEverytime => {
                        status("Venter på brukervalg...");
                        return Err(format!(
                            "CONVERSION_PROMPT:Innholdet er HTML. Vil du konvertere det til markdown?:{final_url}"
                        ));
                    }
                    ConversionMode::ConvertAll => {}
                }
            }
            status("Konverterer HTML til markdown...");
            let result = converter::html_to_markdown(&content, Some(final_url), readability_enabled);
            MarkdownDocument::new(result.markdown, result.title, true)
        }
        RawBody::Gemtext(content) => {
            status("Konverterer gemtext...");
            let result = gemtext::gemtext_to_markdown(&content);
            MarkdownDocument::new(result.markdown, result.title, true)
        }
        RawBody::GeminiText(content) => MarkdownDocument {
            markdown: format!("```\n{content}\n```"),
            title: None,
            was_converted: true,
            render_status: Some("Rendrer tekst..."),
        },
        RawBody::Gophermap(items, kind) => {
            status(match &kind {
                GophermapKind::Menu => "Konverterer gophermap...",
                GophermapKind::Error => "Konverterer feilmelding...",
                GophermapKind::Search(_) => "Konverterer søkeresultater...",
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
    })
}

fn report_transfer(status: Status<'_>, bytes: usize) {
    status(&format!("Overfører data... ({bytes} bytes)"));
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
    async fn fetch<'a>(&'a self, url: &'a str, status: Status<'a>) -> Result<RawDocument, String> {
        let parsed = Url::parse(url).map_err(|error| error.to_string())?;
        let host = parsed.host_str().unwrap_or(url);
        let (emoji, name, tls) = if parsed.scheme() == "https" {
            ("🔒", "HTTPS", "/TLS")
        } else {
            ("🌐", "HTTP", "")
        };
        status(&format!("{emoji} {name}: Slår opp {host}..."));
        status(&format!("{emoji} {name}{tls}: Kobler til {host}..."));

        let result = FETCHER.fetch(url).await.map_err(|error| {
            status("Feil under henting");
            error.to_string()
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
        Ok(RawDocument {
            body,
            final_url: result.final_url,
            bytes,
        })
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
    async fn fetch<'a>(&'a self, url: &'a str, status: Status<'a>) -> Result<RawDocument, String> {
        let host = extract_host(url);
        status(&format!("📡 Gemini TLS-handshake (port 1965) med {host}..."));
        let response = GEMINI_CLIENT
            .fetch(url)
            .await
            .map_err(|error| gemini_error(error, status))?;

        let content = response.body.ok_or_else(|| {
            gemini_error(
                GeminiError::InvalidResponse("Responsen mangler innhold".to_string()),
                status,
            )
        })?;
        let bytes = content.len();
        let body = if response.meta.is_empty() || response.meta.starts_with("text/gemini") {
            RawBody::Gemtext(content)
        } else if response.meta.starts_with("text/") {
            RawBody::GeminiText(content)
        } else {
            report_transfer(status, bytes);
            return Err(format!(
                "Innholdstypen '{}' støttes ikke. Bare kan kun vise tekst-basert innhold.",
                response.meta
            ));
        };
        Ok(RawDocument {
            body,
            final_url: response.final_url,
            bytes,
        })
    }
}

fn gemini_error(error: GeminiError, status: Status<'_>) -> String {
    match error {
        GeminiError::InputRequired(prompt) => {
            status("Venter på brukerinput...");
            format!("GEMINI_INPUT_PROMPT:{prompt}")
        }
        GeminiError::SensitiveInputRequired(prompt) => {
            status("Venter på brukerinput...");
            format!("GEMINI_SENSITIVE_INPUT_PROMPT:{prompt}")
        }
        GeminiError::CertificateChanged {
            host,
            old_fp,
            new_fp,
        } => {
            status("Sertifikat-feil");
            format!(
                "⚠️ Sertifikatadvarsel for {host}!\n\n\
                 Sertifikatet har endret seg siden forrige besøk.\n\
                 Dette kan indikere et sikkerhetsbrudd.\n\n\
                 Gammelt fingerprint: {old_fp}\nNytt fingerprint: {new_fp}"
            )
        }
        GeminiError::ClientCertRequired => {
            status("Klientsertifikat påkrevd");
            "Denne Gemini-kapselen krever klientsertifikat.\n\
             Denne funksjonaliteten er ikke støttet ennå."
                .to_string()
        }
        error => {
            status("Feil under henting");
            error.to_string()
        }
    }
}

/// Gopher-navigasjon eller søk med brukerinput.
pub(crate) enum Gopher<'a> {
    Navigate,
    Search(&'a str),
}

impl Protocol for Gopher<'_> {
    async fn fetch<'a>(&'a self, url: &'a str, status: Status<'a>) -> Result<RawDocument, String> {
        let host = extract_host(url);
        let (response, menu_kind) = match self {
            Self::Navigate => {
                status(&format!("🐿️ Gopher: Kobler til {host} (port 70)..."));
                let response = gopher::fetch(url).await.map_err(|error| match error {
                    GopherError::SearchInputRequired => {
                        status("Venter på søkeinput...");
                        format!("GOPHER_SEARCH_PROMPT:{url}")
                    }
                    error => {
                        status("Feil under henting");
                        error.to_string()
                    }
                })?;
                (response, GophermapKind::Menu)
            }
            Self::Search(query) => {
                status(&format!("🐿️ Gopher: Søker på {host}..."));
                let response = gopher::search(url, query)
                    .await
                    .map_err(|error| error.to_string())?;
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
                report_transfer(status, bytes);
                return Err(format!("GOPHER_SEARCH_PROMPT:{url}"));
            }
        };
        Ok(RawDocument {
            body,
            final_url: response.final_url,
            bytes,
        })
    }

    fn cache_policy(&self) -> CachePolicy {
        match self {
            Self::Navigate => CachePolicy::ReadWrite,
            Self::Search(_) => CachePolicy::WriteOnly,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture<'a> {
        fetches: &'a AtomicUsize,
        final_url: &'a str,
        cache_policy: CachePolicy,
    }

    impl Protocol for Fixture<'_> {
        async fn fetch<'a>(&'a self, _: &'a str, _: Status<'a>) -> Result<RawDocument, String> {
            self.fetches.fetch_add(1, Ordering::Relaxed);
            let content = "# Pipeline".to_string();
            Ok(RawDocument {
                bytes: content.len(),
                body: RawBody::Markdown(content),
                final_url: self.final_url.to_string(),
            })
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
        let status = |message: &str| messages.lock().unwrap().push(message.to_string());

        for url in [original, final_url, original] {
            let page = load(url, &protocol, &status).await.unwrap();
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
                "Overfører data... (10 bytes)",
                "Rendrer markdown...",
                "Dokument: Ferdig",
                "Dokument: Hentet fra cache",
                "Dokument: Hentet fra cache",
            ]
            .map(str::to_string)
        );
    }

    #[test]
    fn gemini_plain_text_does_not_promote_markdown_headings() {
        let document = normalize_to_markdown(
            RawBody::GeminiText("# Not a heading".to_string()),
            "gemini://pipeline.test/plain",
            &|_| {},
        )
        .unwrap();

        let html = markdown::render(&document.markdown);
        assert!(html.contains("<pre"));
        assert!(!html.contains("<h1"));
        assert_eq!(document.title, None);
        assert!(document.was_converted);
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
                "gopher://pipeline.test/7search",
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
