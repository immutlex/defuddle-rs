use std::collections::VecDeque;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use cap_std::fs::Dir;
use rmcp::{ErrorData, schemars::JsonSchema};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{cancelled_request_error, open_workspace_root};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const DEFAULT_LIMIT: usize = 10;
const MAX_LIMIT: usize = 50;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchSavedRequest {
    pub query: String,
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SearchSavedResponse {
    pub results: Vec<SavedHit>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SavedHit {
    pub path: String,
    pub title: String,
    pub snippet: String,
}

pub(super) struct Search {
    terms: Vec<String>,
    limit: usize,
}

struct DocumentMatch {
    path: PathBuf,
    title: String,
    snippet: String,
    len: usize,
    body_counts: Vec<usize>,
    title_matches: Vec<bool>,
}

impl Search {
    pub(super) fn new(request: SearchSavedRequest) -> Result<Self, ErrorData> {
        let mut terms: Vec<_> = words(&request.query)
            .map(|(_, word)| word.to_lowercase())
            .collect();
        terms.sort_unstable();
        terms.dedup();
        if terms.is_empty() {
            return Err(ErrorData::invalid_params(
                "query must contain at least one word",
                None,
            ));
        }
        let limit = request.limit.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(ErrorData::invalid_params(
                format!("limit must be between 1 and {MAX_LIMIT}"),
                None,
            ));
        }
        Ok(Self { terms, limit })
    }

    pub(super) fn run(
        &self,
        root: &Path,
        cancellation: &CancellationToken,
    ) -> Result<SearchSavedResponse, ErrorData> {
        let (_, directory) =
            open_workspace_root(root).map_err(|error| search_error(Path::new("."), error))?;
        let mut dirs = vec![PathBuf::from(".")];
        let mut matches = Vec::new();
        let mut doc_count = 0;
        let mut total_words = 0;
        let mut doc_freq = vec![0; self.terms.len()];

        while let Some(dir) = dirs.pop() {
            let entries = directory
                .read_dir(&dir)
                .map_err(|error| search_error(&dir, error))?;
            for entry in entries {
                if cancellation.is_cancelled() {
                    return Err(cancelled_request_error());
                }
                let entry = entry.map_err(|error| search_error(&dir, error))?;
                let path = if dir == Path::new(".") {
                    PathBuf::from(entry.file_name())
                } else {
                    dir.join(entry.file_name())
                };
                let kind = entry
                    .file_type()
                    .map_err(|error| search_error(&path, error))?;
                if kind.is_dir() {
                    dirs.push(path);
                } else if kind.is_file()
                    && path.extension().is_some_and(|ext| ext == "md")
                    && let Some(text) = read_markdown(&directory, &path)
                        .map_err(|error| search_error(&path, error))?
                {
                    doc_count += 1;
                    if let Some(hit) =
                        self.match_document(path, &text, &mut total_words, &mut doc_freq)
                    {
                        matches.push(hit);
                    }
                }
            }
        }

        let average_len = (total_words as f64 / doc_count.max(1) as f64).max(1.0);
        let idf: Vec<_> = doc_freq
            .iter()
            .map(|&df| (1.0 + (doc_count as f64 - df as f64 + 0.5) / (df as f64 + 0.5)).ln())
            .collect();
        let mut ranked: Vec<_> = matches
            .into_iter()
            .map(|hit| {
                let score = hit.score(average_len, &idf);
                (hit, score)
            })
            .collect();
        ranked.sort_unstable_by(|(left, left_score), (right, right_score)| {
            right_score
                .total_cmp(left_score)
                .then_with(|| left.path.cmp(&right.path))
        });
        Ok(SearchSavedResponse {
            results: ranked
                .into_iter()
                .take(self.limit)
                .map(|(hit, _)| SavedHit {
                    path: hit
                        .path
                        .iter()
                        .map(|part| part.to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/"),
                    title: hit.title,
                    snippet: hit.snippet,
                })
                .collect(),
        })
    }

    fn term(&self, word: &str) -> Option<usize> {
        self.terms.binary_search(&word.to_lowercase()).ok()
    }

    fn match_document(
        &self,
        path: PathBuf,
        text: &str,
        total_words: &mut usize,
        doc_freq: &mut [usize],
    ) -> Option<DocumentMatch> {
        let (metadata_title, body) = frontmatter(text);
        let title = metadata_title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .or_else(|| {
                body.lines().find_map(|line| {
                    line.strip_prefix("# ")
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                })
            });
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let title = title.unwrap_or(&stem);
        let mut title_matches = vec![false; self.terms.len()];
        for (_, word) in words(title) {
            if let Some(index) = self.term(word) {
                title_matches[index] = true;
            }
        }

        let mut body_counts = vec![0; self.terms.len()];
        let mut nearby = VecDeque::new();
        let (mut anchor, mut best_count, mut len) = (0, 0, 0);
        for (start, word) in words(body) {
            len += 1;
            if let Some(index) = self.term(word) {
                body_counts[index] += 1;
                while nearby.front().is_some_and(|offset| start - offset > 120) {
                    nearby.pop_front();
                }
                nearby.push_back(start);
                if nearby.len() > best_count {
                    best_count = nearby.len();
                    anchor = nearby[0];
                }
            }
        }
        *total_words += len;
        let mut matched = false;
        for (index, df) in doc_freq.iter_mut().enumerate() {
            if title_matches[index] || body_counts[index] != 0 {
                *df += 1;
                matched = true;
            }
        }
        if !matched {
            return None;
        }
        Some(DocumentMatch {
            title: title.to_owned(),
            snippet: snippet(if best_count == 0 { title } else { body }, anchor),
            path,
            len,
            body_counts,
            title_matches,
        })
    }
}

impl DocumentMatch {
    fn score(&self, average_len: f64, idf: &[f64]) -> f64 {
        let norm = 1.2 * (0.25 + 0.75 * self.len as f64 / average_len);
        idf.iter()
            .enumerate()
            .map(|(index, idf)| {
                let tf = self.body_counts[index] as f64;
                let boost = if self.title_matches[index] { 2.0 } else { 0.0 };
                idf * (2.2 * tf / (tf + norm) + boost)
            })
            .sum()
    }
}

fn read_markdown(directory: &Dir, path: &Path) -> io::Result<Option<String>> {
    let canonical = directory.canonicalize(path)?;
    if canonical != path {
        return Ok(None);
    }
    let metadata = directory.symlink_metadata(&canonical)?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return Ok(None);
    }
    let file = directory.open(canonical)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Ok(None);
    }
    match String::from_utf8(bytes) {
        Ok(text) => Ok(Some(text)),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "skipping non-UTF-8 Markdown");
            Ok(None)
        }
    }
}

fn search_error(path: &Path, error: io::Error) -> ErrorData {
    ErrorData::internal_error(
        format!("search saved Markdown at {}: {error}", path.display()),
        None,
    )
}

fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.match_indices(|ch: char| !ch.is_alphanumeric())
        .chain(std::iter::once((text.len(), "")))
        .scan(0, |start, (end, separator)| {
            let word = (*start, &text[*start..end]);
            *start = end + separator.len();
            Some(word)
        })
        .filter(|(_, word)| !word.is_empty())
}

fn frontmatter(text: &str) -> (Option<String>, &str) {
    #[derive(Deserialize)]
    struct Title {
        title: Option<String>,
    }
    if let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    {
        let mut end = 0;
        for line in rest.split_inclusive('\n') {
            if line.trim_end_matches(['\r', '\n']) == "---" {
                if let Ok(metadata) = serde_yaml::from_str::<Title>(&rest[..end]) {
                    return (metadata.title, &rest[end + line.len()..]);
                }
                break;
            }
            end += line.len();
        }
    }
    (None, text)
}

fn snippet(body: &str, anchor: usize) -> String {
    let start = body[..anchor]
        .char_indices()
        .rev()
        .nth(59)
        .map_or(0, |(offset, _)| offset);
    let end = body[start..]
        .char_indices()
        .nth(240)
        .map_or(body.len(), |(offset, _)| start + offset);
    body[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
