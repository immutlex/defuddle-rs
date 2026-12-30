pub mod constants;
pub mod elements;
pub mod extractors;
#[cfg(not(target_arch = "wasm32"))]
pub mod fetch;
#[cfg(not(target_arch = "wasm32"))]
pub use fetch::FetchLimits;
pub mod markdown;
#[cfg(not(target_arch = "wasm32"))]
pub mod mcp;
pub mod metadata;
#[cfg(not(target_arch = "wasm32"))]
pub mod python_api;
pub mod removals;
pub mod scoring;
pub mod standardize;

use dom_query::Document;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

#[cfg(not(target_arch = "wasm32"))]
uniffi::setup_scaffolding!();

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DefuddleResult {
    pub title: String,
    pub author: Option<String>,
    pub published: Option<String>,
    pub site: Option<String>,
    pub description: Option<String>,
    pub image: Option<String>,
    pub language: Option<String>,
    pub content_html: String,
    pub content_markdown: String,
    pub word_count: usize,
    pub untrusted_external: bool,
    #[schemars(schema_with = "schema_org_schema")]
    pub schema_org: Option<serde_json::Value>,
}

fn schema_org_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"anyOf": [{"type": "object", "additionalProperties": {}}, {"type": "null"}]})
}

pub struct Defuddle;

impl Defuddle {
    pub fn parse(html: &str, url: &str) -> Result<DefuddleResult, DefuddleError> {
        let parsed_url = Url::parse(url).map_err(|e| DefuddleError::InvalidUrl(e.to_string()))?;
        let doc = Document::from(html);

        let meta = metadata::extract(&doc, &parsed_url);
        let schema_org = metadata::extract_schema_org(&doc);

        if let Some(extracted) = extractors::try_extract(&doc, &parsed_url) {
            let content_markdown = markdown::convert(&extracted.content_html);
            let word_count = Document::from(extracted.content_html.as_str())
                .text()
                .split_whitespace()
                .count();
            return Ok(DefuddleResult {
                title: extracted.title.unwrap_or(meta.title),
                author: extracted.author.or(meta.author),
                published: extracted.published.or(meta.published),
                site: extracted.site.or(meta.site),
                description: meta.description,
                image: meta.image,
                language: meta.language,
                content_html: extracted.content_html,
                content_markdown,
                word_count,
                untrusted_external: false,
                schema_org,
            });
        }

        // Find main content
        let main_selector = scoring::find_main_content_selector(&doc);
        let main_sel = doc.select(&main_selector);
        let word_count = main_sel.text().split_whitespace().count();

        // Remove clutter via DOM mutation
        let main_sel = doc.select(&main_selector);
        removals::remove_clutter(&doc, &main_sel);

        // Strip title h1
        let title_text = meta.title.clone();
        for node in doc.select("h1").nodes().iter() {
            let h1_text = node.text().to_string();
            let h1_trimmed = h1_text.trim();
            let title_trimmed = title_text.trim();
            if h1_trimmed == title_trimmed
                || title_trimmed.starts_with(h1_trimmed)
                || h1_trimmed.starts_with(title_trimmed)
            {
                node.remove_from_parent();
                break;
            }
        }

        // Re-select after mutations and serialize
        let main_after = doc.select(&main_selector);
        let content_html = main_after.inner_html().to_string();
        let content_markdown = markdown::convert(&content_html);

        Ok(DefuddleResult {
            title: meta.title,
            author: meta.author,
            published: meta.published,
            site: meta.site,
            description: meta.description,
            image: meta.image,
            language: meta.language,
            content_html,
            content_markdown,
            word_count,
            untrusted_external: false,
            schema_org,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn fetch_and_parse(
        url: &str,
        limits: FetchLimits,
    ) -> Result<DefuddleResult, DefuddleError> {
        let html = fetch::get(url, limits).await?;
        let mut parsed = Self::parse(&html, url)?;
        parsed.untrusted_external = true;
        Ok(parsed)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn fetch_and_parse_with_broker(
        url: &str,
        broker_socket: &std::path::Path,
        limits: FetchLimits,
    ) -> Result<DefuddleResult, DefuddleError> {
        let html = fetch::get_with_broker(url, Some(broker_socket), limits).await?;
        let mut parsed = Self::parse(&html, url)?;
        parsed.untrusted_external = true;
        Ok(parsed)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DefuddleError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("HTTP fetch failed: {0}")]
    Fetch(String),
    #[error("parse error: {0}")]
    Parse(String),
}

#[cfg(target_arch = "wasm32")]
#[derive(Serialize)]
struct WasmErrorResponse<'a> {
    error: &'a str,
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_name = parseJson)]
pub fn wasm_parse_json(html: &str, url: &str) -> String {
    match Defuddle::parse(html, url) {
        Ok(result) => {
            serde_json::to_string(&result).unwrap_or_else(|e| format!("{{\"error\":\"{}\"}}", e))
        }
        Err(error) => {
            let msg = error.to_string();
            serde_json::to_string(&WasmErrorResponse { error: &msg })
                .unwrap_or_else(|_| "{\"error\":\"parse failed\"}".to_owned())
        }
    }
}
