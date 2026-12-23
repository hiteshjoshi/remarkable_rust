//! reMarkable cloud sync v3 — direct native-bundle upload.
//!
//! This is the protocol every reMarkable device speaks to
//! `internal.cloud.remarkable.com`. It's free with any reMarkable account
//! — Connect is a separate paid tier that adds storage and templates, but
//! the core sync API is open to everyone. Uploading a notebook this way
//! ships the real binary `.rm` files we built in Phase 1-3 directly, with
//! no SSH, no USB cable, and no cloud-side EPUB conversion.
//!
//! ## Protocol overview
//!
//! Files are stored as content-addressed blobs keyed by SHA-256. To add a
//! new document:
//!
//! 1. `PUT /sync/v3/files/<sha256>` for every file in the bundle.
//! 2. Build a *doc-index* blob: a text listing of `<file-hash>:0:<name>:0:<size>`
//!    lines, sorted by name. `PUT` it under its own hash.
//! 3. `GET /sync/v3/root` → `{ hash, generation }`. Fetch and parse the
//!    *root index* blob at `hash` — it's the same line format but lists
//!    every document.
//! 4. Replace-or-append our doc's entry, serialize, hash, `PUT` the new
//!    root blob.
//! 5. `PUT /sync/v3/root` with `{ hash, generation, broadcast: true }`.
//!    Server compares `generation` to its stored value; on a race it
//!    returns 412 and we retry from step 3.
//!
//! ## Schema versions
//!
//! Indexes carry their schema on the first line (`3` or `4`).
//! - v4 hashes are `sha256(blob_bytes)`.
//! - v3 hashes are `sha256(concat(binary_child_hashes))` sorted by id.
//! - v4 indexes include a `0:<label>:<count>:<totalSize>` totals row right
//!   after the schema line; v3 does not.
//!
//! We always honour the schema the server is currently using.

use std::{future::Future, sync::RwLock};

use base64::Engine;
use futures::stream::{self, StreamExt};
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::notebook::Bundle;
use crate::retry::{retry_rate_aware, Policy};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PageEntry {
    pub ordinal: u32,
    pub page_uuid: String,
    pub blob_hash: String,
    pub size: u64,
    pub page_no: u32,
    pub rm_filename: String,
    /// The device's per-page edit time (`cPages.pages[].modifed`, epoch ms).
    /// `None` for legacy `.content` (flat `pages` list), which is why
    pub modified_ms: Option<i64>,
}

const SYNC_HOST: &str = "https://internal.cloud.remarkable.com";
const FETCH_CONCURRENCY: usize = 16;
const MAX_BLOB_ERROR_BYTES: usize = 64 * 1024;

pub type BlobStream = futures::stream::BoxStream<'static, Result<bytes::Bytes>>;

/// Index schema identifiers used by the cloud.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schema {
    V3,
    V4,
}

impl Schema {
    fn as_str(self) -> &'static str {
        match self {
            Schema::V3 => "3",
            Schema::V4 => "4",
        }
    }

    fn from_str(s: &str) -> Result<Self> {
        match s.trim() {
            "3" => Ok(Schema::V3),
            "4" => Ok(Schema::V4),
            other => Err(Error::InvalidResponse(format!(
                "unknown index schema {other:?}"
            ))),
        }
    }
}

/// One line of an index blob: a child hash plus the friendly name it's
/// stored under. For doc-indexes `id` is the filename
/// (e.g. `<doc>.metadata`); for the root index it's the docID (UUID).
#[derive(Debug, Clone)]
pub struct IndexEntry {
    pub hash: String,
    pub id: String,
    pub subfiles: u32,
    pub size: u64,
}

#[derive(Debug)]
pub struct RootState {
    pub schema: Schema,
    pub root_hash: String,
    pub generation: i64,
    pub entries: Vec<IndexEntry>,
}

/// The `{ hash, generation }` pointer `GET /sync/v3/root` returns. The
/// hash names the root index blob; the generation is the optimistic-
/// concurrency counter the server bumps on every change.
#[derive(Debug, Deserialize)]
struct RootPointer {
    hash: String,
    generation: i64,
}

/// Async client for the sync v3 endpoints.
pub struct SyncClient {
    http: reqwest::Client,
    token: RwLock<String>,
    base_url: String,
}

impl SyncClient {
    pub fn new(token: impl Into<String>) -> Result<Self> {
        Self::with_base_url(token, SYNC_HOST)
    }

    pub fn with_base_url(token: impl Into<String>, base_url: impl Into<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .connect_timeout(std::time::Duration::from_secs(10))
            .user_agent(concat!("rr/", env!("CARGO_PKG_VERSION")))
            // The sync API doesn't 30x in practice, but keep manual redirect
            // handling so a GCS signed-URL bounce wouldn't carry our custom
            // `rm-*` headers along — those would confuse GCS.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(Error::Network)?;
        Ok(Self {
            http,
            token: RwLock::new(token.into()),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        })
    }

    pub fn replace_token(&self, token: String) {
        *self
            .token
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = token;
    }

    fn root_url(&self) -> String {
        format!("{}/sync/v3/root", self.base_url)
    }

    fn files_url(&self, hash: &str) -> String {
        format!("{}/sync/v3/files/{hash}", self.base_url)
    }

    fn auth_headers(&self) -> Result<HeaderMap> {
        let mut h = HeaderMap::new();
        let token = self
            .token
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        h.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|e| Error::Config(format!("bad bearer header: {e}")))?,
        );
        Ok(h)
    }

    /// `GET /sync/v3/root` — just the pointer `{ hash, generation }`,
    /// without downloading the root index blob it references.
    async fn fetch_root_pointer(&self) -> Result<RootPointer> {
        let url = self.root_url();
        tracing::debug!(method = "GET", url = %url, "sync_v3 root pointer fetch");
        let resp = self
            .http
            .get(&url)
            .headers(self.auth_headers()?)
            .send()
            .await
            .map_err(Error::Network)?;
        let status = resp.status();
        tracing::debug!(status = %status, "sync_v3 root pointer response");
        let body = resp.bytes().await.map_err(Error::Network)?;
        if !status.is_success() {
            return Err(Error::Api {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&body).into_owned(),
            });
        }
        let p: RootPointer = serde_json::from_slice(&body)?;
        tracing::debug!(
            root_hash = %p.hash,
            generation = p.generation,
            "sync_v3 root pointer"
        );
        Ok(p)
    }

    /// Current root generation — one cheap HTTP call, no index download.
    /// The generation increments on every cloud-side change, so consumers
    /// polling for changes can compare it against their last-seen value
    /// and skip the full list/fetch cycle when nothing moved.
    pub async fn root_generation(&self) -> Result<u64> {
        let p = self.fetch_root_pointer().await?;
        // The server has never handed out a negative generation; treat one
        // as a protocol violation rather than silently wrapping the cast.
        u64::try_from(p.generation).map_err(|_| {
            Error::InvalidResponse(format!("negative root generation {}", p.generation))
        })
    }

    /// `GET /sync/v3/root` and fetch the root index blob it points at.
    pub async fn load_root(&self) -> Result<RootState> {
        let p = self.fetch_root_pointer().await?;
        let index_body = self.get_blob(&p.hash, "root.docSchema").await?;
        let (schema, entries) = parse_index(&index_body)?;
        Ok(RootState {
            schema,
            root_hash: p.hash,
            generation: p.generation,
            entries,
        })
    }

    /// Enumerate every document/folder visible to this token by walking
    /// the root index and pulling each entry's `.metadata` blob.
    ///
    /// This is the listing path that works for **any** reMarkable account —
    /// the higher-level `/doc/v2/files` endpoint requires Connect-tier
    /// scopes, but `/sync/v3/*` is open to every paired device. We pay one
    /// `load_root` plus two GETs per document (the doc-index, then the
    /// `.metadata` blob inside it). Per-doc work is fanned out with a
    /// bounded concurrency so a 200-document library still completes in a
    /// few seconds without hammering the server.
    ///
    /// Strict: an entry whose metadata can't be decoded fails the whole list
    /// with `Error::ListIncomplete`, same as a transport failure. Callers that
    /// delete whatever is missing from the list (local sync) need this. Use
    /// [`Self::list_documents_lenient`] to skip undecodable entries instead.
    pub async fn list_documents(&self) -> Result<Vec<DocumentInfo>> {
        let outcome = self.list_documents_lenient().await?;
        if outcome.skipped.is_empty() {
            return Ok(outcome.documents);
        }
        Err(Error::ListIncomplete {
            entries: outcome.documents.len() + outcome.skipped.len(),
            resolved: outcome.documents.len(),
            failed: outcome
                .skipped
                .into_iter()
                .map(|s| (s.id, Error::InvalidResponse(s.reason)))
                .collect(),
        })
    }

    /// Like [`Self::list_documents`], but an entry whose `.docSchema` or
    /// `.metadata` is unreadable (missing, 404, malformed, undecodable) is skipped
    /// and reported in [`ListOutcome::skipped`] instead of failing the whole
    /// list. Transport failures (network, 401/403, 429, 5xx, timeouts) still
    /// fail with `Error::ListIncomplete`, and a 404 on the root pointer or root
    /// index fails outright, so a list that returns `Ok` only lacks entries
    /// named in `skipped`. Callers that reconcile deletions must treat skipped
    /// ids as present-but-unknown, never as deleted.
    pub async fn list_documents_lenient(&self) -> Result<ListOutcome> {
        let root = self.load_root().await?;
        // The root index is one fetch and already tells us the library size —
        // the walk that follows costs two sequential round-trips per entry at
        // FETCH_CONCURRENCY in flight. Logging the count and the elapsed time
        // is what turns "list timed out" into "this library is N documents and
        // needed M ms", which is the difference between guessing at the 90s
        // bound and sizing it. Three users are currently stuck behind it with
        // no way to tell whether their data or our budget is the problem.
        let entry_count = root.entries.len();
        let started = std::time::Instant::now();
        tracing::info!(entries = entry_count, "list: walking library");
        // ponytail: per-doc metadata caching keyed by entry hash (O(changed) instead of O(N)) is deliberately out of scope here.
        let ListOutcome {
            documents: mut out,
            skipped,
        } = match walk_entries(root.entries, Policy::list_entry(), |entry| async move {
            self.fetch_document_info(&entry).await
        })
        .await
        {
            Ok(out) => out,
            Err(error) => {
                if let Error::ListIncomplete {
                    entries,
                    resolved,
                    failed,
                } = &error
                {
                    tracing::warn!(
                        entries,
                        resolved,
                        failed = failed.len(),
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "list: walk incomplete"
                    );
                }
                return Err(error);
            }
        };
        tracing::info!(
            entries = entry_count,
            resolved = out.len(),
            skipped = skipped.len(),
            failed = 0,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "list: walk complete"
        );
        // Folders first, then documents, alphabetised within each group.
        // This matches what `rr ls` users have grown used to and keeps
        // output deterministic for golden tests.
        out.sort_by(|a, b| {
            let ord = b.is_folder().cmp(&a.is_folder());
            if ord != std::cmp::Ordering::Equal {
                ord
            } else {
                a.visible_name
                    .to_lowercase()
                    .cmp(&b.visible_name.to_lowercase())
            }
        });
        Ok(ListOutcome {
            documents: out,
            skipped,
        })
    }

    /// Download every v6 `.rm` page blob for a document, in index order.
    /// The inverse of the push path: root index → doc `.docSchema` → each
    /// `<doc>/<page>.rm` blob. Returns raw v6 page bytes ready for `crate::v6`.
    pub async fn download_document_pages(&self, doc_id: &str) -> Result<Vec<Vec<u8>>> {
        let root = self.load_root().await?;
        let entry = root
            .entries
            .iter()
            .find(|e| e.id == doc_id)
            .ok_or_else(|| Error::InvalidResponse(format!("doc {doc_id} not in root index")))?;
        let doc_index = self
            .get_blob(&entry.hash, &format!("{doc_id}.docSchema"))
            .await?;
        let (_schema, doc_entries) = parse_index(&doc_index)?;
        // Only real page blobs — auxiliary `.rm` files like `toc.rm` aren't
        // v6 and must not be handed to `crate::v6` by callers.
        let mut pages = Vec::new();
        for e in select_page_entries(&doc_entries, &[]) {
            pages.push(self.get_blob(&e.hash, &e.id).await?);
        }
        Ok(pages)
    }

    /// Full content fetch for one document: root index → doc `.docSchema`
    /// → page blobs, each parsed through [`crate::v6::parse`]. Pages come
    /// back in the device's display order (from the `.content` blob's
    /// `cPages.pages` list), falling back to doc-index order when the
    /// `.content` blob is missing or unparseable. A PDF-backed document
    /// propagates a `.content` fetch error because that blob owns its slot map.
    ///
    /// Returns `Error::Api { status: 404, .. }` when `uuid` isn't in the
    /// root index, so callers can distinguish "unknown doc" from transport
    /// failures.
    pub async fn fetch_document(&self, uuid: &str) -> Result<DocBundle> {
        let (bundle, _) = self.fetch_document_with_pdf(uuid).await?;
        Ok(bundle)
    }

    /// Fetch the document plan and its small metadata blobs without fetching
    /// any page bodies. This is the header-first entry point for protocol 2.
    pub async fn fetch_document_manifest(&self, doc_id: &str) -> Result<Manifest> {
        let root = self.load_root().await?;
        let root_entry = root
            .entries
            .iter()
            .find(|entry| entry.id == doc_id)
            .ok_or_else(|| Error::Api {
                status: 404,
                body: format!("doc {doc_id} not in root index"),
            })?;
        let snapshot_hash = root_entry.hash.clone();
        let doc_index = self
            .get_blob(&snapshot_hash, &format!("{doc_id}.docSchema"))
            .await?;
        let (_schema, doc_entries) = parse_index(&doc_index)?;

        let metadata_entry = doc_entries
            .iter()
            .find(|entry| entry.id.ends_with(".metadata"))
            .ok_or_else(|| {
                Error::InvalidResponse(format!("doc {doc_id} has no .metadata entry"))
            })?;
        let metadata = self
            .get_blob(&metadata_entry.hash, &metadata_entry.id)
            .await?;
        let meta: DocMetaBlob = serde_json::from_slice(&metadata).map_err(|error| {
            Error::InvalidResponse(format!("decode metadata for {doc_id}: {error}"))
        })?;

        let pdf_entry = if doc_entries.iter().any(|entry| entry.id.ends_with(".epub")) {
            None
        } else {
            doc_entries.iter().find(|entry| entry.id.ends_with(".pdf"))
        };
        let content = match doc_entries
            .iter()
            .find(|entry| entry.id.ends_with(".content"))
        {
            Some(entry) => content_fetch_result(
                doc_id,
                pdf_entry.is_some(),
                self.get_blob(&entry.hash, &entry.id).await,
            )?,
            None => None,
        };
        let content_hash = content_entry_hash(&doc_entries);
        let tags = content
            .as_deref()
            .map(crate::content_tags::parse_content_tags)
            .unwrap_or_default();
        let pages = plan_manifest_page_entries(&doc_entries, content.as_deref(), pdf_entry);
        let pdf = pdf_entry.map(|entry| {
            pdf_backing_from_entries(
                entry,
                content
                    .as_deref()
                    .map(content_pdf_slots)
                    .unwrap_or_default(),
                &doc_entries,
            )
        });

        Ok(Manifest {
            uuid: doc_id.to_owned(),
            name: meta.visible_name.unwrap_or_default(),
            snapshot_hash,
            tags,
            content_hash,
            pages,
            content,
            metadata,
            pdf,
        })
    }

    /// Full content fetch plus the tablet's complete PDF page map when this
    /// document has a PDF backing (but is not an epub).
    pub async fn fetch_document_with_pdf(
        &self,
        uuid: &str,
    ) -> Result<(DocBundle, Option<PdfBacking>)> {
        let root = self.load_root().await?;
        let entry = root
            .entries
            .iter()
            .find(|e| e.id == uuid)
            .ok_or_else(|| Error::Api {
                status: 404,
                body: format!("doc {uuid} not in root index"),
            })?;
        let doc_index = self
            .get_blob(&entry.hash, &format!("{uuid}.docSchema"))
            .await?;
        let (_schema, doc_entries) = parse_index(&doc_index)?;

        // Visible name from the `.metadata` blob — same path `rr ls` uses.
        let meta_entry = doc_entries
            .iter()
            .find(|e| e.id.ends_with(".metadata"))
            .ok_or_else(|| Error::InvalidResponse(format!("doc {uuid} has no .metadata entry")))?;
        let meta_bytes = self.get_blob(&meta_entry.hash, &meta_entry.id).await?;
        let meta: DocMetaBlob = serde_json::from_slice(&meta_bytes)
            .map_err(|e| Error::InvalidResponse(format!("decode metadata for {uuid}: {e}")))?;

        let pdf_entry = if doc_entries.iter().any(|e| e.id.ends_with(".epub")) {
            None
        } else {
            doc_entries.iter().find(|e| e.id.ends_with(".pdf"))
        };

        // Display order lives in `.content`, not the doc index (which is
        // sorted by filename). A missing or odd blob falls back to index
        // order, but a fetch failure for a real PDF must propagate because
        // an empty slot map would silently discard its printed base.
        let content_bytes = match doc_entries.iter().find(|e| e.id.ends_with(".content")) {
            Some(c) => content_fetch_result(
                uuid,
                pdf_entry.is_some(),
                self.get_blob(&c.hash, &c.id).await,
            )?,
            None => None,
        };
        let pdf_slots = pdf_entry
            .and(content_bytes.as_deref())
            .map(content_pdf_slots)
            .unwrap_or_default();
        let page_order = if pdf_slots.is_empty() {
            content_bytes
                .as_deref()
                .map(content_page_order)
                .unwrap_or_default()
        } else {
            pdf_slots
                .iter()
                .map(|(page_uuid, _)| page_uuid.clone())
                .collect()
        };

        // Pick which blobs are actual drawable pages to parse, in display
        // order. Auxiliary `.rm` files (notably `toc.rm`) are excluded here
        // so they never reach the v6 parser.
        let ordered = select_page_entries(&doc_entries, &page_order);
        let page_modified = content_bytes
            .as_deref()
            .map(content_page_modified_ms)
            .unwrap_or_default();

        let mut pages = Vec::with_capacity(ordered.len());
        for (i, e) in ordered.iter().enumerate() {
            let bytes = self.get_blob(&e.hash, &e.id).await?;
            // A single unparseable page must NOT fail the whole document —
            // the user should still read every page that does decode. On a
            // parse error, log it and emit an empty placeholder page flagged
            // `parse_failed` rather than propagating the error.
            let (blocks, parse_failed) = match crate::v6::parse(&bytes) {
                Ok(blocks) => (blocks, false),
                Err(err) => {
                    tracing::warn!(
                        doc = %uuid,
                        page = %e.id,
                        page_no = i as u32 + 1,
                        error = %err,
                        "fetch_document: page parse failed; emitting empty placeholder page"
                    );
                    (Vec::new(), true)
                }
            };
            pages.push(PageContent {
                page_no: i as u32 + 1,
                hash: e.hash.clone(),
                blocks,
                modified_ms: page_uuid_of(&e.id).and_then(|id| page_modified.get(id).copied()),
                parse_failed,
            });
        }

        let pdf = pdf_entry.map(|pdf| pdf_backing_from_entries(pdf, pdf_slots, &doc_entries));
        Ok((
            DocBundle {
                uuid: uuid.to_string(),
                visible_name: meta.visible_name.unwrap_or_default(),
                pages,
            },
            pdf,
        ))
    }

    /// For one root entry: GET its `.docSchema` index, find the entry whose
    /// `id` ends in `.metadata`, GET that blob, parse out visible name,
    /// type, and parent.
    async fn fetch_document_info(&self, entry: &IndexEntry) -> Result<DocumentInfo> {
        let doc_id = entry.id.clone();
        let doc_index_body = self
            .get_blob(&entry.hash, &format!("{doc_id}.docSchema"))
            .await?;
        let (_schema, doc_entries) = parse_index(&doc_index_body)?;

        let meta_entry = doc_entries
            .iter()
            .find(|e| e.id.ends_with(".metadata"))
            .ok_or_else(|| {
                Error::InvalidResponse(format!("doc {doc_id} has no .metadata entry"))
            })?;

        let meta_bytes = self.get_blob(&meta_entry.hash, &meta_entry.id).await?;
        let meta: DocMetaBlob = serde_json::from_slice(&meta_bytes)
            .map_err(|e| Error::InvalidResponse(format!("decode metadata for {doc_id}: {e}")))?;

        // The authoritative document format is the `.content` blob's
        // Derive the format from the doc's component files (already loaded —
        // no extra fetch). Checking `.epub` before `.pdf` correctly separates
        // epubs (which carry BOTH) from real PDFs (which carry only `.pdf`).
        // We deliberately do NOT read the `.content` blob here: that's one
        // extra fetch per doc, which doubled the list cost and timed out
        // large libraries.
        let file_type = file_type_from_components(&doc_entries);
        let content_hash = content_entry_hash(&doc_entries);

        // The cloud stores soft-deletes with `deleted: true` but still keeps
        // them in the root index for a while. Surface them as a separate
        // field so callers can filter (we hide them in `rr ls`).
        Ok(DocumentInfo {
            id: doc_id,
            visible_name: meta.visible_name.unwrap_or_default(),
            doc_type: meta.type_field.unwrap_or_default(),
            parent: meta.parent.filter(|p| !p.is_empty()),
            deleted: meta.deleted.unwrap_or(false),
            file_type,
            // Device stores lastModified as a stringified epoch-ms; parse to
            // i64, degrading absent/non-numeric values to None.
            last_modified: meta
                .last_modified
                .as_deref()
                .and_then(|s| s.parse::<i64>().ok()),
            content_hash,
            // The root index entry's hash for this doc — already in hand
            // (we used it above to fetch the doc's `.docSchema`). This is the
            // content-address hash that moves iff the doc's content changed.
            hash: entry.hash.clone(),
        })
    }

    /// Fetch ONE `.content` blob by its content-address hash (as reported in
    /// [`DocumentInfo::content_hash`]) and parse its native tags. One upstream
    /// GET, no root/index walk — callers already hold the hash from the list.
    pub async fn fetch_content_tags(
        &self,
        doc_id: &str,
        content_hash: &str,
    ) -> Result<crate::content_tags::ContentTags> {
        let bytes = self
            .get_blob(content_hash, &format!("{doc_id}.content"))
            .await?;
        Ok(crate::content_tags::parse_content_tags(&bytes))
    }

    /// Fetch a blob by its content hash.
    ///
    /// The server REQUIRES an `rm-filename` header on GETs to
    /// `/sync/v3/files/<hash>`, even though the blob is content-addressed
    /// and the name is just a routing hint. The 400 response when the
    /// header is missing says "unexpected 'rm-filename' http header" —
    /// confusingly, this is the API's way of saying it expected the
    /// header and didn't get it. Pass the friendly name the parent index
    /// stored this hash under (e.g. `root.docSchema`, `<docID>.docSchema`,
    /// `<docID>.metadata`).
    pub async fn get_blob(&self, hash: &str, rm_filename: &str) -> Result<Vec<u8>> {
        let url = self.files_url(hash);
        tracing::debug!(method = "GET", url = %url, rm_filename = rm_filename, "sync_v3 blob fetch");
        let mut headers = self.auth_headers()?;
        headers.insert(
            HeaderName::from_static("rm-filename"),
            HeaderValue::from_str(rm_filename)
                .map_err(|e| Error::Config(format!("bad rm-filename: {e}")))?,
        );
        let resp = self
            .http
            .get(&url)
            .headers(headers)
            .send()
            .await
            .map_err(Error::Network)?;
        let status = resp.status();
        tracing::debug!(status = %status, "sync_v3 blob fetch response");
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|header| header.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        let body = resp.bytes().await.map_err(Error::Network)?;
        if !status.is_success() {
            return Err(blob_error(status.as_u16(), retry_after, body.to_vec()));
        }
        Ok(body.to_vec())
    }

    /// Fetch a blob by its content hash without buffering it in memory.
    pub async fn get_blob_stream(&self, hash: &str, rm_filename: &str) -> Result<BlobStream> {
        let url = self.files_url(hash);
        tracing::debug!(method = "GET", url = %url, rm_filename = rm_filename, "sync_v3 blob stream fetch");
        let mut headers = self.auth_headers()?;
        headers.insert(
            HeaderName::from_static("rm-filename"),
            HeaderValue::from_str(rm_filename)
                .map_err(|e| Error::Config(format!("bad rm-filename: {e}")))?,
        );
        let mut resp = self
            .http
            .get(&url)
            .headers(headers)
            .send()
            .await
            .map_err(Error::Network)?;
        let status = resp.status();
        tracing::debug!(status = %status, "sync_v3 blob stream fetch response");
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|header| header.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        if !status.is_success() {
            let mut body = Vec::with_capacity(MAX_BLOB_ERROR_BYTES);
            while body.len() < MAX_BLOB_ERROR_BYTES {
                let Some(chunk) = resp.chunk().await.map_err(Error::Network)? else {
                    break;
                };
                let remaining = MAX_BLOB_ERROR_BYTES.saturating_sub(body.len());
                body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            }
            return Err(blob_error(status.as_u16(), retry_after, body));
        }
        Ok(resp
            .bytes_stream()
            .map(|chunk| chunk.map_err(Error::Network))
            .boxed())
    }

    /// `PUT /sync/v3/files/<hash>` — upload a single content-addressed
    /// blob. Carries the friendly filename, byte count, and a CRC32C hash
    /// in lowercase headers the server explicitly checks for.
    pub async fn put_blob(&self, hash: &str, data: &[u8], rm_filename: &str) -> Result<()> {
        let mut headers = self.auth_headers()?;
        // These three headers must be lowercase on the wire — the server
        // canonicalises lookups against the literal byte sequence. reqwest's
        // HeaderName::from_static stores lowercase by construction so we're
        // safe using it directly.
        headers.insert(
            HeaderName::from_static("rm-filename"),
            HeaderValue::from_str(rm_filename)
                .map_err(|e| Error::Config(format!("bad rm-filename: {e}")))?,
        );
        headers.insert(
            HeaderName::from_static("rm-filesize"),
            HeaderValue::from_str(&data.len().to_string())
                .map_err(|e| Error::Config(format!("bad rm-filesize: {e}")))?,
        );
        headers.insert(
            HeaderName::from_static("x-goog-hash"),
            HeaderValue::from_str(&format!("crc32c={}", crc32c_base64(data)))
                .map_err(|e| Error::Config(format!("bad x-goog-hash: {e}")))?,
        );

        let url = self.files_url(hash);
        tracing::debug!(
            method = "PUT",
            url = %url,
            rm_filename = rm_filename,
            rm_filesize = data.len(),
            "sync_v3 blob upload"
        );
        let resp = self
            .http
            .put(&url)
            .headers(headers)
            .body(data.to_vec())
            .send()
            .await
            .map_err(Error::Network)?;
        let status = resp.status();
        tracing::debug!(status = %status, "sync_v3 blob upload response");

        // 3xx — the sync server is handing us a signed URL (typically GCS).
        // PUT the bytes to that URL with only the headers it accepts.
        if status.is_redirection() {
            if let Some(location) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
            {
                tracing::debug!(redirect = %location, "following signed-URL redirect");
                return self.put_to_signed_url(&location, data).await;
            }
            let body = resp.bytes().await.map_err(Error::Network)?;
            return Err(Error::Api {
                status: status.as_u16(),
                body: format!(
                    "redirect without Location header: {}",
                    String::from_utf8_lossy(&body).trim()
                ),
            });
        }

        if status.is_success() {
            return Ok(());
        }
        let body = resp.bytes().await.map_err(Error::Network)?;
        Err(Error::Api {
            status: status.as_u16(),
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }

    /// Upload `data` to a server-supplied signed URL (GCS / S3 style).
    /// These URLs reject our `rm-*` headers, so we send only `x-goog-hash`
    /// for CRC32C verification when the URL is GCS.
    async fn put_to_signed_url(&self, url: &str, data: &[u8]) -> Result<()> {
        let mut req = self.http.put(url).body(data.to_vec());
        // GCS uses x-goog-hash and respects nothing else from our custom
        // header set. S3-style signed URLs (if reMarkable ever switches)
        // tolerate it being absent.
        if url.contains("googleapis.com") || url.contains("storage.googleapis") {
            req = req.header("x-goog-hash", format!("crc32c={}", crc32c_base64(data)));
        }
        let resp = req.send().await.map_err(Error::Network)?;
        let status = resp.status();
        tracing::debug!(status = %status, "signed-URL upload response");
        if status.is_success() {
            return Ok(());
        }
        let body = resp.bytes().await.map_err(Error::Network)?;
        Err(Error::Api {
            status: status.as_u16(),
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }

    /// `PUT /sync/v3/root` with the current generation. On 412 the caller
    /// is expected to re-fetch root and retry.
    pub async fn update_root(
        &self,
        new_hash: &str,
        current_generation: i64,
    ) -> Result<UpdateRootOutcome> {
        let mut headers = self.auth_headers()?;
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            HeaderName::from_static("rm-filename"),
            HeaderValue::from_static("roothash"),
        );

        #[derive(Serialize)]
        struct RootUpdateReq<'a> {
            broadcast: bool,
            hash: &'a str,
            generation: i64,
        }
        let body = serde_json::to_vec(&RootUpdateReq {
            broadcast: true,
            hash: new_hash,
            generation: current_generation,
        })?;

        let resp = self
            .http
            .put(self.root_url())
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(Error::Network)?;
        let status = resp.status();
        if status == reqwest::StatusCode::PRECONDITION_FAILED {
            return Ok(UpdateRootOutcome::GenerationRace);
        }
        let body = resp.bytes().await.map_err(Error::Network)?;
        if !status.is_success() {
            return Err(Error::Api {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&body).into_owned(),
            });
        }
        #[derive(Deserialize)]
        struct Resp {
            #[serde(default)]
            generation: i64,
        }
        let r: Resp = serde_json::from_slice(&body).unwrap_or(Resp {
            generation: current_generation + 1,
        });
        Ok(UpdateRootOutcome::Updated {
            new_generation: r.generation,
        })
    }

    /// Upload an entire notebook bundle to the cloud as a new document.
    /// Atomically attaches it to the root index via optimistic-concurrency
    /// retries.
    pub async fn upload_bundle(&self, bundle: &Bundle) -> Result<UploadResult> {
        // 1. Snapshot files we need to push.
        let doc_uuid = bundle.doc_uuid.to_string();
        let files = bundle_files(bundle);

        // 2. PUT every blob with its rm-filename.
        let mut doc_entries: Vec<IndexEntry> = Vec::with_capacity(files.len());
        for f in &files {
            let hash = sha256_hex(&f.bytes);
            self.put_blob(&hash, &f.bytes, &f.cloud_name).await?;
            doc_entries.push(IndexEntry {
                hash,
                id: f.cloud_name.clone(),
                subfiles: 0,
                size: f.bytes.len() as u64,
            });
        }

        // 3. Publish the doc index and swap the root pointer.
        self.publish_document(doc_uuid, doc_entries).await
    }

    /// Upload a PDF or EPUB as-is — no conversion, so it works on accounts
    /// without Connect. Mirrors what the official web uploader writes: a
    /// `.metadata`, a `.content` with `fileType` set, a `.pagedata`, and the
    /// file itself as `<uuid>.<ext>`, all in one doc index.
    ///
    /// `file_type` is both the `.content` fileType and the blob extension:
    /// `"pdf"` or `"epub"`. The caller validates it.
    pub async fn upload_raw_document(
        &self,
        visible_name: &str,
        file_type: &str,
        bytes: &[u8],
        parent: Option<&str>,
    ) -> Result<UploadResult> {
        let doc_uuid = uuid::Uuid::new_v4().to_string();
        let now_ms = chrono::Utc::now().timestamp_millis().to_string();

        let metadata = serde_json::json!({
            "parent": parent.unwrap_or(""),
            "pinned": false,
            "new": false,
            "source": "",
            "createdTime": now_ms,
            "lastModified": now_ms,
            "type": "DocumentType",
            "visibleName": visible_name,
            "lastOpened": "0",
            "lastOpenedPage": 0,
        });
        let content = raw_document_content(file_type, bytes.len(), &now_ms);

        let files = [
            CloudFile {
                cloud_name: format!("{doc_uuid}.metadata"),
                bytes: metadata.to_string().into_bytes(),
            },
            CloudFile {
                cloud_name: format!("{doc_uuid}.content"),
                bytes: content.to_string().into_bytes(),
            },
            CloudFile {
                cloud_name: format!("{doc_uuid}.pagedata"),
                bytes: b"Blank\n".to_vec(),
            },
            CloudFile {
                cloud_name: format!("{doc_uuid}.{file_type}"),
                bytes: bytes.to_vec(),
            },
        ];

        let mut doc_entries: Vec<IndexEntry> = Vec::with_capacity(files.len());
        for f in &files {
            let hash = sha256_hex(&f.bytes);
            self.put_blob(&hash, &f.bytes, &f.cloud_name).await?;
            doc_entries.push(IndexEntry {
                hash,
                id: f.cloud_name.clone(),
                subfiles: 0,
                size: f.bytes.len() as u64,
            });
        }

        self.publish_document(doc_uuid, doc_entries).await
    }

    /// Shared tail of every new-document upload: PUT the doc index, splice
    /// it into the root index, swap the root pointer under its generation,
    /// retrying a few times on the generation race.
    async fn publish_document(
        &self,
        doc_uuid: String,
        doc_entries: Vec<IndexEntry>,
    ) -> Result<UploadResult> {
        const MAX_ATTEMPTS: usize = 3;
        for attempt in 0..MAX_ATTEMPTS {
            let root = self.load_root().await?;

            // Build the doc-index for our doc and PUT it.
            let doc_body = serialize_index(root.schema, &doc_uuid, &doc_entries, false);
            let doc_index_hash = hash_index(root.schema, &doc_entries, &doc_body)?;
            self.put_blob(&doc_index_hash, &doc_body, &format!("{doc_uuid}.docSchema"))
                .await?;

            // Replace-or-append our doc into the root entries.
            let total_size: u64 = doc_entries.iter().map(|e| e.size).sum();
            let new_entry = IndexEntry {
                hash: doc_index_hash.clone(),
                id: doc_uuid.clone(),
                subfiles: doc_entries.len() as u32,
                size: total_size,
            };
            let new_root_entries = replace_or_append(root.entries.clone(), new_entry);

            // Serialize + hash + upload new root index.
            let root_body = serialize_index(root.schema, ".", &new_root_entries, true);
            let new_root_hash = hash_index(root.schema, &new_root_entries, &root_body)?;
            self.put_blob(&new_root_hash, &root_body, "root.docSchema")
                .await?;

            // Atomically swap the root pointer.
            match self.update_root(&new_root_hash, root.generation).await? {
                UpdateRootOutcome::Updated { new_generation } => {
                    return Ok(UploadResult {
                        doc_id: doc_uuid,
                        doc_index_hash,
                        new_root_hash,
                        new_generation,
                    });
                }
                UpdateRootOutcome::GenerationRace if attempt + 1 < MAX_ATTEMPTS => {
                    continue;
                }
                UpdateRootOutcome::GenerationRace => {
                    return Err(Error::Other(
                        "root generation race after 3 retries — try again".into(),
                    ));
                }
            }
        }
        unreachable!()
    }

    /// Move a document (or an empty folder) to the tablet's trash by
    /// rewriting one blob: its `.metadata` `parent` becomes `"trash"`. That
    /// is what the device itself does, so the item lands in Trash and the
    /// user can restore it. Deliberately NOT `cloud_api::delete_many`, which
    /// drops the blobs server-side and is unrecoverable.
    ///
    /// Same write path as [`Self::upload_bundle`] from the doc index up:
    /// PUT the new metadata blob, rewrite the doc index, splice it into the
    /// root index, then swap the root pointer under its generation. Unknown
    /// metadata fields are preserved — the blob is edited as JSON, never
    /// re-serialised from our own struct, so firmware fields we don't model
    /// survive the round trip.
    pub async fn move_to_trash(&self, doc_id: &str) -> Result<TrashOutcome> {
        const MAX_ATTEMPTS: usize = 3;
        for attempt in 0..MAX_ATTEMPTS {
            let root = self.load_root().await?;
            let Some(root_entry) = root.entries.iter().find(|entry| entry.id == doc_id) else {
                return Ok(TrashOutcome::NotFound);
            };

            let doc_index_name = format!("{doc_id}.docSchema");
            let doc_body = self.get_blob(&root_entry.hash, &doc_index_name).await?;
            let (doc_schema, mut doc_entries) = parse_index(&doc_body)?;

            let meta_name = format!("{doc_id}.metadata");
            let Some(slot) = doc_entries.iter().position(|entry| entry.id == meta_name) else {
                return Err(Error::InvalidResponse(format!(
                    "document {doc_id} has no .metadata entry"
                )));
            };
            let meta_bytes = self.get_blob(&doc_entries[slot].hash, &meta_name).await?;
            let mut meta: serde_json::Value = serde_json::from_slice(&meta_bytes)?;
            if meta.get("parent").and_then(serde_json::Value::as_str) == Some(TRASH_PARENT) {
                return Ok(TrashOutcome::AlreadyTrashed);
            }
            let Some(fields) = meta.as_object_mut() else {
                return Err(Error::InvalidResponse(format!(
                    "document {doc_id} .metadata is not a JSON object"
                )));
            };
            let now_ms = chrono::Utc::now().timestamp_millis().to_string();
            fields.insert("parent".into(), TRASH_PARENT.into());
            fields.insert("lastModified".into(), now_ms.into());
            // The device marks the metadata dirty and bumps its revision on
            // any metadata edit; mirror both so other clients accept ours.
            fields.insert("metadatamodified".into(), true.into());
            let version = fields
                .get("version")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(1);
            fields.insert("version".into(), (version.saturating_add(1)).into());
            let new_meta = serde_json::to_vec_pretty(&meta)?;

            let meta_hash = sha256_hex(&new_meta);
            self.put_blob(&meta_hash, &new_meta, &meta_name).await?;
            doc_entries[slot] = IndexEntry {
                hash: meta_hash,
                id: meta_name,
                subfiles: 0,
                size: new_meta.len() as u64,
            };

            let new_doc_body = serialize_index(doc_schema, doc_id, &doc_entries, false);
            let new_doc_hash = hash_index(doc_schema, &doc_entries, &new_doc_body)?;
            self.put_blob(&new_doc_hash, &new_doc_body, &doc_index_name)
                .await?;

            let new_root_entries = replace_or_append(
                root.entries.clone(),
                IndexEntry {
                    hash: new_doc_hash,
                    id: doc_id.to_owned(),
                    subfiles: doc_entries.len() as u32,
                    size: doc_entries.iter().map(|entry| entry.size).sum(),
                },
            );
            let root_body = serialize_index(root.schema, ".", &new_root_entries, true);
            let new_root_hash = hash_index(root.schema, &new_root_entries, &root_body)?;
            self.put_blob(&new_root_hash, &root_body, "root.docSchema")
                .await?;

            match self.update_root(&new_root_hash, root.generation).await? {
                UpdateRootOutcome::Updated { new_generation } => {
                    return Ok(TrashOutcome::Trashed { new_generation });
                }
                UpdateRootOutcome::GenerationRace if attempt + 1 < MAX_ATTEMPTS => continue,
                UpdateRootOutcome::GenerationRace => {
                    return Err(Error::Other(
                        "root generation race after 3 retries — try again".into(),
                    ));
                }
            }
        }
        unreachable!()
    }

    /// Debug aid for `rr cat`: one of a document's blobs by suffix
    /// (`content`, `metadata`, `pagedata`, `pdf`, `epub`), resolved through
    /// root index → doc index → blob.
    pub async fn cat_blob(&self, doc_id: &str, suffix: &str) -> Result<Vec<u8>> {
        let root = self.load_root().await?;
        let Some(root_entry) = root.entries.iter().find(|entry| entry.id == doc_id) else {
            return Err(Error::Other(format!("no item with id {doc_id}")));
        };
        let doc_body = self
            .get_blob(&root_entry.hash, &format!("{doc_id}.docSchema"))
            .await?;
        let (_, entries) = parse_index(&doc_body)?;
        let blob_name = format!("{doc_id}.{suffix}");
        let Some(entry) = entries.iter().find(|entry| entry.id == blob_name) else {
            return Err(Error::Other(format!("no .{suffix} blob in {doc_id}")));
        };
        self.get_blob(&entry.hash, &entry.id).await
    }

    /// Find or create a folder through the same sync/v3 bundle upload path
    /// as notebooks. The metadata scan comes first so repeated calls reuse
    /// the live folder instead of creating reMarkable's allowed duplicates.
    pub async fn create_folder(
        &self,
        name: &str,
        parent: Option<&str>,
    ) -> Result<CreateFolderResult> {
        // Lenient: one undecodable entry elsewhere in the library must not
        // block folder creation. An unreadable entry can't be matched by
        // name anyway.
        let documents = self.list_documents_lenient().await?.documents;
        if let Some(uuid) = matching_folder_id(&documents, name, parent) {
            return Ok(CreateFolderResult {
                uuid: uuid.to_string(),
                created: false,
            });
        }

        let mut opts = crate::notebook::BundleOptions::folder(name);
        if let Some(parent) = parent.filter(|parent| !parent.is_empty()) {
            opts = opts.with_parent(parent);
        }
        let bundle = Bundle::build(&opts)?;
        let uploaded = self.upload_bundle(&bundle).await?;
        Ok(CreateFolderResult {
            uuid: uploaded.doc_id,
            created: true,
        })
    }
}

fn content_fetch_result(
    uuid: &str,
    pdf_backed: bool,
    result: Result<Vec<u8>>,
) -> Result<Option<Vec<u8>>> {
    match result {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if pdf_backed => Err(error),
        Err(error) => {
            tracing::warn!(doc = %uuid, error = %error, "fetch_document: .content fetch failed; using index order");
            Ok(None)
        }
    }
}

/// What the root-update PUT returned.
#[derive(Debug)]
pub enum UpdateRootOutcome {
    Updated { new_generation: i64 },
    GenerationRace,
}

/// One row returned by [`SyncClient::list_documents`]. Shaped to match the
/// fields `rr ls` and the deprecated `cloud_api::FileItem` consumed, so
/// the CLI surface doesn't have to care which endpoint the data came from.
#[derive(Debug, Clone)]
pub struct DocumentInfo {
    pub id: String,
    pub visible_name: String,
    /// Either `"DocumentType"` or `"CollectionType"` (folder), matching the
    /// device-side metadata format.
    pub doc_type: String,
    pub parent: Option<String>,
    pub deleted: bool,
    /// The underlying document format, read from the `.content` blob's
    /// authoritative `fileType`: `"pdf"`, `"epub"`, or `"notebook"` (native
    /// `.rm` handwriting/typed — the only format whose content we can
    /// currently read). Falls back to a component-file heuristic when
    /// `.content` is missing/unparseable. Empty for folders. Lets callers
    /// index only readable formats instead of imported books/planners whose
    /// content lives in a source file we don't parse.
    pub file_type: String,
    /// Epoch **milliseconds** from the `.metadata` `lastModified` field;
    /// `None` if absent or unparseable. The tablet's own notion of when the
    /// doc last changed — surfaced so callers can order/answer time queries.
    pub last_modified: Option<i64>,
    /// The content-address hash of this doc's `<uuid>.content` blob from the
    /// per-doc index, i.e. the blob that holds the tag data; `None` when the
    /// doc has no `.content` entry. It moves iff the `.content` JSON changed
    /// (tags, page order, settings) and is much quieter than [`Self::hash`],
    /// which moves on every stroke.
    pub content_hash: Option<String>,
    /// The doc's content-address hash from the root index entry. Changes iff
    /// the doc's content changed, so it's THE signal for incremental sync:
    /// callers persist it and only re-fetch a doc whose hash moved.
    pub hash: String,
}

impl DocumentInfo {
    pub fn is_folder(&self) -> bool {
        self.doc_type == "CollectionType"
    }
}

/// Result of [`SyncClient::list_documents_lenient`]: every entry that
/// resolved, plus the entries skipped because their metadata was unreadable.
#[derive(Debug)]
pub struct ListOutcome {
    pub documents: Vec<DocumentInfo>,
    pub skipped: Vec<SkippedEntry>,
}

/// A root-index entry left out of a list because its `.docSchema` or
/// `.metadata` could not be read or decoded. Not a deletion: the entry is
/// still in the cloud, we just can't tell what it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedEntry {
    pub id: String,
    pub reason: String,
}

/// A per-entry failure that is a property of the stored data, not of the
/// transport: a malformed `.docSchema`, a missing or undecodable `.metadata`,
/// or a 404 on one of the entry's own blobs (a dangling root-index entry whose
/// content was never uploaded or was garbage-collected). Retrying won't fix
/// it, so the walk skips the entry instead of failing. Everything else
/// (network, 401/403, 429, 5xx) is transport. Only per-entry fetches reach
/// this predicate: a 404 on the root pointer or root index happens in
/// `load_root`, before the walk, and stays fatal.
fn is_undecodable_entry(error: &Error) -> bool {
    matches!(
        error,
        Error::InvalidResponse(_) | Error::Json(_) | Error::Api { status: 404, .. }
    )
}

/// Fan `fetch` over `entries` at FETCH_CONCURRENCY with per-entry retry
/// (`policy`). An entry whose data is undecodable ([`is_undecodable_entry`])
/// is skipped and reported. Any other failure after retries fails the whole
/// walk with `Error::ListIncomplete`, because downstream treats the list as
/// the complete truth and soft-deletes whatever is missing: a transport gap
/// must never look like a deletion. A walk where every entry was skipped also
/// fails, since that points at a systemic problem rather than one bad doc.
async fn walk_entries<F, Fut>(
    entries: Vec<IndexEntry>,
    policy: Policy,
    fetch: F,
) -> Result<ListOutcome>
where
    F: Fn(IndexEntry) -> Fut,
    Fut: Future<Output = Result<DocumentInfo>>,
{
    let entries_len = entries.len();
    let fetch = &fetch;
    let results = stream::iter(entries)
        .map(|entry| {
            let id = entry.id.clone();
            async move {
                let result = retry_rate_aware(policy, || fetch(entry.clone())).await;
                (id, result)
            }
        })
        .buffer_unordered(FETCH_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;

    let mut resolved = Vec::with_capacity(entries_len);
    let mut skipped = Vec::new();
    let mut failed = Vec::new();
    for (id, result) in results {
        match result {
            Ok(info) => resolved.push(info),
            Err(error) if is_undecodable_entry(&error) => skipped.push((id, error)),
            Err(error) => failed.push((id, error)),
        }
    }
    if resolved.is_empty() && !skipped.is_empty() {
        // Nothing decoded at all: don't hand back an empty "complete" list.
        failed.append(&mut skipped);
    }
    if failed.is_empty() {
        skipped.sort_by(|a, b| a.0.cmp(&b.0));
        let skipped = skipped
            .into_iter()
            .map(|(id, error)| {
                let reason = error.to_string();
                tracing::warn!(doc = %id, reason = %reason, "rr list: skipped {id}: {reason}");
                SkippedEntry { id, reason }
            })
            .collect();
        return Ok(ListOutcome {
            documents: resolved,
            skipped,
        });
    }

    // Failing anyway: report skipped entries alongside the transport failures
    // so resolved + failed == entries.
    failed.append(&mut skipped);
    failed.sort_by(|a, b| a.0.cmp(&b.0));
    for (id, error) in &failed {
        tracing::warn!(doc = %id, error = %error, "list: entry failed after retries");
    }
    Err(Error::ListIncomplete {
        entries: entries_len,
        resolved: resolved.len(),
        failed,
    })
}

fn blob_error(status: u16, retry_after: Option<u64>, body: Vec<u8>) -> Error {
    if status == 429 {
        Error::RateLimited {
            retry_after_secs: retry_after.unwrap_or(1),
        }
    } else {
        Error::Api {
            status,
            body: String::from_utf8_lossy(&body).into_owned(),
        }
    }
}

/// One document's full parsed content, as returned by
/// [`SyncClient::fetch_document`].
#[derive(Debug, Clone)]
pub struct DocBundle {
    pub uuid: String,
    pub visible_name: String,
    /// Pages in display order, 1-based `page_no`.
    pub pages: Vec<PageContent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdfBacking {
    pub hash: String,
    pub entry_id: String,
    pub slots: Vec<PdfPageSlot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdfPageSlot {
    pub page_uuid: String,
    pub pdf_page_index: Option<u32>,
    pub rm_hash: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Manifest {
    pub uuid: String,
    pub name: String,
    pub snapshot_hash: String,
    pub tags: crate::content_tags::ContentTags,
    pub content_hash: Option<String>,
    pub pages: Vec<PageEntry>,
    pub content: Option<Vec<u8>>,
    pub metadata: Vec<u8>,
    pub pdf: Option<PdfBacking>,
}

/// One parsed page of a [`DocBundle`].
#[derive(Debug, Clone)]
pub struct PageContent {
    pub page_no: u32,
    /// reMarkable content-address hash of the page blob (hex). Stable
    /// key for dedup: same hash ⇒ same content ⇒ never re-extract.
    pub hash: String,
    pub blocks: Vec<crate::v6::Block>,
    /// The device's per-page edit time (`cPages.pages[].modifed`, epoch ms)
    /// from `.content`. `None` for legacy `.content` (flat `pages` list) or
    /// when the entry is missing/unparseable.
    pub modified_ms: Option<i64>,
    /// True when this page's blob failed to parse as v6 lines-format. The
    /// blob was fetched but couldn't be decoded, so [`blocks`] is empty and
    /// the page is a placeholder: a single bad page never sinks the whole
    /// document fetch. Downstream OCR/markdown treats it as a blank page.
    pub parse_failed: bool,
}

/// Read the authoritative document format out of a `.content` blob's
/// `fileType` field: `"notebook"`, `"pdf"`, or `"epub"`. Returns `None`
/// for anything that isn't parseable JSON with a non-empty string
/// `fileType` (native notebooks often store `fileType: ""`), so callers
/// fall back to the component-file heuristic.
/// Format classifier from the doc's component-file list (no extra fetch).
/// Checks `.epub` before `.pdf` because reMarkable stores every epub WITH a
/// converted `.pdf`, so a real epub has both while a real PDF has only
/// `.pdf`. `"epub"` / `"pdf"` / `"notebook"`.
fn file_type_from_components(doc_entries: &[IndexEntry]) -> String {
    // Order matters: reMarkable stores every epub WITH a converted `.pdf`
    // component, so a real epub has BOTH `.epub` and `.pdf` while a real PDF
    // has only `.pdf`. Check `.epub` FIRST so epubs aren't mislabeled as pdf.
    // This is derived purely from the doc's file list (already in hand) — no
    // extra `.content` fetch, which would double the per-doc requests and
    // time out large libraries.
    if doc_entries.iter().any(|e| e.id.ends_with(".epub")) {
        "epub"
    } else if doc_entries.iter().any(|e| e.id.ends_with(".pdf")) {
        "pdf"
    } else {
        "notebook"
    }
    .to_string()
}

fn content_entry_hash(doc_entries: &[IndexEntry]) -> Option<String> {
    doc_entries
        .iter()
        .find(|entry| entry.id.ends_with(".content"))
        .map(|entry| entry.hash.clone())
}

/// Pull the display-order page-uuid list out of a `.content` blob.
/// Handles both the modern `cPages.pages[].id` shape and the legacy
/// flat `pages: [uuid, ...]` array. Returns empty on anything else —
/// callers fall back to doc-index order.
fn content_page_order(bytes: &[u8]) -> Vec<String> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Vec::new();
    };
    if let Some(pages) = v.pointer("/cPages/pages").and_then(|p| p.as_array()) {
        return pages
            .iter()
            .filter_map(|p| p.get("id").and_then(|id| id.as_str()))
            .map(str::to_owned)
            .collect();
    }
    if let Some(pages) = v.get("pages").and_then(|p| p.as_array()) {
        return pages
            .iter()
            .filter_map(|p| p.as_str())
            .map(str::to_owned)
            .collect();
    }
    Vec::new()
}

/// Per-page edit times from a v3 `.content` blob: `cPages.pages[].modifed`
/// (sic — the device spells it that way), an epoch-ms timestamp the tablet
/// bumps when that page is edited. Keyed by page uuid. The device writes it
/// as a string; a bare number is accepted too. Legacy flat `pages` lists and
/// missing/non-positive values yield no entry.
pub fn content_page_modified_ms(bytes: &[u8]) -> std::collections::HashMap<String, i64> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return std::collections::HashMap::new();
    };
    let Some(pages) = v.pointer("/cPages/pages").and_then(|p| p.as_array()) else {
        return std::collections::HashMap::new();
    };
    pages
        .iter()
        .filter_map(|page| {
            let id = page.get("id")?.as_str()?;
            let modified = match page.get("modifed")? {
                serde_json::Value::String(text) => text.trim().parse::<i64>().ok()?,
                serde_json::Value::Number(n) => n.as_i64()?,
                _ => return None,
            };
            (modified > 0).then(|| (id.to_owned(), modified))
        })
        .collect()
}

/// Pull the tablet's complete display-order PDF page map from `.content`.
/// Deleted modern entries are omitted; inserted pages carry no PDF index.
fn content_pdf_slots(bytes: &[u8]) -> Vec<(String, Option<u32>)> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Vec::new();
    };
    if let Some(pages) = v.pointer("/cPages/pages").and_then(|p| p.as_array()) {
        return pages
            .iter()
            .filter(|page| {
                page.pointer("/deleted/value")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
                    < 1
            })
            .filter_map(|page| {
                let page_uuid = page.get("id")?.as_str()?.to_owned();
                let pdf_page_index = page
                    .pointer("/redir/value")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok());
                Some((page_uuid, pdf_page_index))
            })
            .collect();
    }
    let Some(pages) = v.get("pages").and_then(|p| p.as_array()) else {
        return Vec::new();
    };
    let redirections = v.get("redirectionPageMap").and_then(|map| map.as_array());
    pages
        .iter()
        .enumerate()
        .filter_map(|(index, page)| {
            let page_uuid = page.as_str()?.to_owned();
            let pdf_page_index = redirections
                .and_then(|map| map.get(index))
                .and_then(serde_json::Value::as_i64)
                .filter(|value| *value >= 0)
                .and_then(|value| u32::try_from(value).ok());
            Some((page_uuid, pdf_page_index))
        })
        .collect()
}

fn pdf_backing_from_entries(
    pdf_entry: &IndexEntry,
    slots: Vec<(String, Option<u32>)>,
    doc_entries: &[IndexEntry],
) -> PdfBacking {
    let rm_hashes: std::collections::HashMap<&str, &str> = doc_entries
        .iter()
        .filter_map(|entry| Some((page_uuid_of(&entry.id)?, entry.hash.as_str())))
        .collect();
    PdfBacking {
        hash: pdf_entry.hash.clone(),
        entry_id: pdf_entry.id.clone(),
        slots: slots
            .into_iter()
            .map(|(page_uuid, pdf_page_index)| PdfPageSlot {
                rm_hash: rm_hashes
                    .get(page_uuid.as_str())
                    .map(|hash| (*hash).to_owned()),
                page_uuid,
                pdf_page_index,
            })
            .collect(),
    }
}

/// Choose the drawable-page blobs to parse, in display order.
///
/// `.rm` entries are named `<doc>/<page-uuid>.rm`. Only real *page* blobs
/// are v6 lines-format; auxiliary `.rm` files (notably `toc.rm`, a
/// table-of-contents blob) share the extension but are NOT v6, so feeding
/// them to [`crate::v6::parse`] reads a garbage `payload_len` and errors.
/// Real pages are named with a reMarkable page UUID, so we restrict to
/// UUID-named `.rm` entries — and, when the `.content` page list is
/// available, order by it (that list never mentions `toc.rm`).
fn select_page_entries<'a>(
    doc_entries: &'a [IndexEntry],
    page_order: &[String],
) -> Vec<&'a IndexEntry> {
    let rm_entries: Vec<&IndexEntry> = doc_entries
        .iter()
        .filter(|e| e.id.ends_with(".rm"))
        .filter(|e| page_uuid_of(&e.id).is_some_and(looks_like_page_uuid))
        .collect();

    if page_order.is_empty() {
        // No display order (missing/odd `.content`): every UUID-named page
        // blob, in doc-index order.
        return rm_entries;
    }

    let mut by_page: std::collections::HashMap<&str, &IndexEntry> = rm_entries
        .iter()
        .filter_map(|e| Some((page_uuid_of(&e.id)?, *e)))
        .collect();
    let mut out: Vec<&IndexEntry> = page_order
        .iter()
        .filter_map(|pid| by_page.remove(pid.as_str()))
        .collect();
    // A genuine page the `.content` list forgot still gets fetched — better
    // a page out of order than a page lost. `rm_entries` is already
    // restricted to UUID-named blobs, so this can't pull in `toc.rm`.
    out.extend(
        rm_entries
            .iter()
            .copied()
            .filter(|e| page_uuid_of(&e.id).is_some_and(|pid| page_order.iter().all(|p| p != pid))),
    );
    out
}

fn plan_manifest_page_entries(
    doc_entries: &[IndexEntry],
    content: Option<&[u8]>,
    pdf_entry: Option<&IndexEntry>,
) -> Vec<PageEntry> {
    let slots = pdf_entry
        .and(content)
        .map(content_pdf_slots)
        .unwrap_or_default();
    let page_order = if slots.is_empty() {
        content.map(content_page_order).unwrap_or_default()
    } else {
        slots.iter().map(|(uuid, _)| uuid.clone()).collect()
    };
    let ordered = select_page_entries(doc_entries, &page_order);
    let page_modified = content.map(content_page_modified_ms).unwrap_or_default();
    let mut pages: Vec<PageEntry> = ordered
        .into_iter()
        .enumerate()
        .map(|(index, entry)| PageEntry {
            ordinal: u32::try_from(index.saturating_add(1)).unwrap_or(u32::MAX),
            page_uuid: page_uuid_of(&entry.id).unwrap_or_default().to_owned(),
            blob_hash: entry.hash.clone(),
            size: entry.size,
            page_no: 0,
            rm_filename: entry.id.clone(),
            modified_ms: page_uuid_of(&entry.id).and_then(|id| page_modified.get(id).copied()),
        })
        .collect();

    if slots.is_empty() {
        for page in &mut pages {
            page.page_no = page.ordinal;
        }
        return pages;
    }

    let mut assigned = vec![false; pages.len()];
    let slot_hashes: Vec<Option<&str>> = slots
        .iter()
        .map(|(page_uuid, _)| {
            doc_entries
                .iter()
                .find(|entry| page_uuid_of(&entry.id) == Some(page_uuid.as_str()))
                .map(|entry| entry.hash.as_str())
        })
        .collect();
    for (slot_index, slot_hash) in slot_hashes.into_iter().enumerate() {
        let Some(slot_hash) = slot_hash else {
            continue;
        };
        if let Some((page_index, page)) = pages
            .iter_mut()
            .enumerate()
            .find(|(index, page)| !assigned[*index] && page.blob_hash == slot_hash)
        {
            page.page_no = u32::try_from(slot_index.saturating_add(1)).unwrap_or(u32::MAX);
            assigned[page_index] = true;
        }
    }
    let mut tail = u32::try_from(slots.len()).unwrap_or(u32::MAX);
    for (index, page) in pages.iter_mut().enumerate() {
        if !assigned[index] {
            tail = tail.saturating_add(1);
            page.page_no = tail;
        }
    }
    pages
}

/// `<doc-uuid>/<page-uuid>.rm` → `<page-uuid>`.
fn page_uuid_of(entry_id: &str) -> Option<&str> {
    entry_id
        .rsplit_once('/')
        .map(|(_, name)| name)
        .and_then(|name| name.strip_suffix(".rm"))
}

/// Does `s` look like a reMarkable page UUID (`8-4-4-4-12` lowercase hex)?
/// Drawable pages are named with one; auxiliary `.rm` blobs like `toc.rm`
/// are not, so this is how we keep non-page files out of the v6 parser.
fn looks_like_page_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    b.iter().enumerate().all(|(i, &c)| match i {
        8 | 13 | 18 | 23 => c == b'-',
        _ => c.is_ascii_hexdigit(),
    })
}

/// Minimal view of a `.metadata` blob — only the fields `rr ls` needs.
/// Every field is optional because old documents on the cloud predate the
/// current schema and may omit pieces.
#[derive(Debug, Deserialize)]
struct DocMetaBlob {
    #[serde(rename = "visibleName", default)]
    visible_name: Option<String>,
    #[serde(rename = "type", default)]
    type_field: Option<String>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    deleted: Option<bool>,
    /// Device-side `.metadata` last-modified stamp: epoch **milliseconds**
    /// as a string (the device stores it stringified — see notebook.rs:674).
    /// Kept as `Option<String>` here and parsed to `i64` downstream, so a
    /// missing or non-numeric value degrades to `None` rather than failing
    /// the whole metadata decode.
    #[serde(rename = "lastModified", default)]
    last_modified: Option<String>,
}

/// Summary returned by [`SyncClient::upload_bundle`].
#[derive(Debug, Clone)]
pub struct UploadResult {
    pub doc_id: String,
    pub doc_index_hash: String,
    pub new_root_hash: String,
    pub new_generation: i64,
}

/// Result of [`SyncClient::create_folder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateFolderResult {
    pub uuid: String,
    pub created: bool,
}

/// The device's own name for the trash: a document whose metadata `parent`
/// is this string shows up under Trash and can be restored there.
pub const TRASH_PARENT: &str = "trash";

/// Result of [`SyncClient::move_to_trash`]. The two no-op cases are outcomes
/// rather than errors because a caller retrying a trash (queue redelivery,
/// a replace that already ran) must be able to treat them as success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrashOutcome {
    Trashed { new_generation: i64 },
    AlreadyTrashed,
    NotFound,
}

/// `.content` for a raw PDF/EPUB in the cPages / formatVersion 2 layout the
/// current firmware and web viewer expect. The legacy `pages` +
/// `redirectionPageMap` layout uploads fine but the web viewer 404s on it.
/// The page count is unknown until the device opens the file; one
/// placeholder page keeps the schema valid and the device repopulates it.
fn raw_document_content(file_type: &str, size: usize, now_ms: &str) -> serde_json::Value {
    let page_uuid = uuid::Uuid::new_v4().to_string();
    let author_uuid = uuid::Uuid::new_v4().to_string();
    serde_json::json!({
        "coverPageNumber": -1,
        "customZoomCenterX": 0,
        "customZoomCenterY": 1080,
        "customZoomOrientation": "portrait",
        "customZoomPageHeight": 2160,
        "customZoomPageWidth": 1620,
        "customZoomScale": 1,
        "cPages": {
            "lastOpened": {"timestamp": "1:1", "value": ""},
            "original": {"timestamp": "0:0", "value": 0},
            "pages": [{
                "id": page_uuid,
                "idx": {"timestamp": "1:1", "value": ""},
                "modifed": now_ms,
                "redir": {"timestamp": "1:1", "value": 0},
                "scrollTime": {"timestamp": "1:1", "value": ""},
                "template": {"timestamp": "1:1", "value": "Blank"},
                "verticalScroll": {"timestamp": "1:1", "value": 0}
            }],
            "uuids": [{"first": author_uuid, "second": 1}]
        },
        "documentMetadata": {},
        "extraMetadata": {},
        "fileType": file_type,
        "fontName": "",
        "formatVersion": 2,
        "lineHeight": -1,
        "orientation": "portrait",
        "pageCount": 1,
        "pageTags": [],
        "sizeInBytes": size.to_string(),
        "tags": [],
        "textAlignment": "justify",
        "textScale": 1,
        "zoomMode": "bestFit"
    })
}

/// One file the cloud needs: bytes plus the friendly filename the server
/// stamps the blob with via `rm-filename` and the doc index references it
/// by.
struct CloudFile {
    cloud_name: String,
    bytes: Vec<u8>,
}

/// Flatten a [`Bundle`] into the per-file list the cloud expects.
fn bundle_files(bundle: &Bundle) -> Vec<CloudFile> {
    let doc = bundle.doc_uuid.to_string();
    let mut out = Vec::with_capacity(3 + bundle.pages.len() * 2);
    out.push(CloudFile {
        cloud_name: format!("{doc}.metadata"),
        bytes: bundle.metadata_json.clone().into_bytes(),
    });
    out.push(CloudFile {
        cloud_name: format!("{doc}.content"),
        bytes: bundle.content_json.clone().into_bytes(),
    });
    if !bundle.pagedata.is_empty() {
        out.push(CloudFile {
            cloud_name: format!("{doc}.pagedata"),
            bytes: bundle.pagedata.clone().into_bytes(),
        });
    }
    if let Some(pdf) = &bundle.pdf {
        out.push(CloudFile {
            cloud_name: format!("{doc}.pdf"),
            bytes: pdf.clone(),
        });
    }
    for page in &bundle.pages {
        let pid = page.uuid.to_string();
        out.push(CloudFile {
            cloud_name: format!("{doc}/{pid}.rm"),
            bytes: page.rm_bytes.clone(),
        });
        out.push(CloudFile {
            cloud_name: format!("{doc}/{pid}-metadata.json"),
            bytes: page.metadata_json.clone().into_bytes(),
        });
        // Per-image PNG attachments live at
        // `<doc>/<page-uuid>/<image-uuid>.png` and ship as additional
        // blobs in the doc-index so the device knows to fetch them.
        for img in &page.images {
            out.push(CloudFile {
                cloud_name: format!("{doc}/{pid}/{}", img.filename),
                bytes: img.png_bytes.clone(),
            });
        }
    }
    out
}

fn matching_folder_id<'a>(
    documents: &'a [DocumentInfo],
    name: &str,
    parent: Option<&str>,
) -> Option<&'a str> {
    let requested_parent = parent.filter(|value| !value.is_empty());
    let requested_name = name.to_lowercase();
    documents
        .iter()
        .find(|document| {
            document.is_folder()
                && !document.deleted
                && document.parent.as_deref() == requested_parent
                && document.visible_name.to_lowercase() == requested_name
        })
        .map(|document| document.id.as_str())
}

/// Insert `entry` into `entries`, replacing any existing entry with the
/// same `id`. Returns a new vector — callers want the original preserved.
fn replace_or_append(mut entries: Vec<IndexEntry>, entry: IndexEntry) -> Vec<IndexEntry> {
    if let Some(slot) = entries.iter_mut().find(|e| e.id == entry.id) {
        *slot = entry;
    } else {
        entries.push(entry);
    }
    entries
}

/// Parse a root or doc-index blob body. Format:
/// - Line 1: schema id (`3` or `4`).
/// - v4 only: optional totals line `0:<label>:<count>:<totalSize>`.
/// - Each subsequent line: `<hash>:<type>:<id>:<subfiles>:<size>`.
fn parse_index(body: &[u8]) -> Result<(Schema, Vec<IndexEntry>)> {
    let text = std::str::from_utf8(body)
        .map_err(|e| Error::InvalidResponse(format!("index blob is not utf-8: {e}")))?;
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let schema_line = lines
        .next()
        .ok_or_else(|| Error::InvalidResponse("empty index blob".into()))?;
    let schema = Schema::from_str(schema_line)?;

    let mut entries = Vec::new();
    let mut first_after_schema = true;
    for line in lines {
        // v4 totals row: "0:<label>:<count>:<totalSize>". Detected by 4
        // colon-separated fields whose first field is exactly "0".
        if schema == Schema::V4 && first_after_schema {
            first_after_schema = false;
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() == 4 && parts[0] == "0" {
                continue;
            }
        }
        first_after_schema = false;

        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() < 5 {
            continue;
        }
        let subfiles = parts[3].parse::<u32>().unwrap_or(0);
        let size = parts[4].parse::<u64>().unwrap_or(0);
        entries.push(IndexEntry {
            hash: parts[0].to_string(),
            id: parts[2].to_string(),
            subfiles,
            size,
        });
    }
    Ok((schema, entries))
}

/// Serialize an index blob. `label` is the docID for doc indexes or `"."`
/// for the root. `is_root` controls the per-entry "type" field, which is
/// `"80000000"` only for the v3 root and `"0"` everywhere else.
fn serialize_index(schema: Schema, label: &str, entries: &[IndexEntry], is_root: bool) -> Vec<u8> {
    let mut sorted: Vec<&IndexEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));

    let mut out = String::new();
    out.push_str(schema.as_str());
    out.push('\n');

    if schema == Schema::V4 && !label.is_empty() {
        let total: u64 = sorted.iter().map(|e| e.size).sum();
        out.push_str(&format!("0:{label}:{}:{}\n", sorted.len(), total));
    }

    let type_field = if schema == Schema::V3 && is_root {
        "80000000"
    } else {
        "0"
    };

    for e in sorted {
        out.push_str(&format!(
            "{}:{}:{}:{}:{}\n",
            e.hash, type_field, e.id, e.subfiles, e.size
        ));
    }
    out.into_bytes()
}

/// Compute the hash that goes into a parent (root pointer or parent
/// doc-index entry).
///
/// - v4: SHA-256 over the serialised blob bytes.
/// - v3: SHA-256 over the concatenation of the *binary-decoded* child
///   hashes, ordered by id. Yes, decoded — the server expects raw bytes
///   here, not the hex string.
fn hash_index(schema: Schema, entries: &[IndexEntry], body: &[u8]) -> Result<String> {
    match schema {
        Schema::V4 => Ok(sha256_hex(body)),
        Schema::V3 => {
            let mut sorted: Vec<&IndexEntry> = entries.iter().collect();
            sorted.sort_by(|a, b| a.id.cmp(&b.id));
            let mut hasher = Sha256::new();
            for e in sorted {
                let raw = hex::decode(&e.hash).map_err(|err| {
                    Error::InvalidResponse(format!("bad child hash {:?}: {err}", e.hash))
                })?;
                hasher.update(&raw);
            }
            Ok(hex::encode(hasher.finalize()))
        }
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

fn crc32c_base64(data: &[u8]) -> String {
    let v: u32 = crc32c::crc32c(data);
    let bytes = v.to_be_bytes();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[test]
    fn blob_stream_is_send() {
        fn assert_send<T: Send>() {}

        assert_send::<BlobStream>();
    }

    fn walk_test_entries() -> Vec<IndexEntry> {
        ["a", "b", "c", "d"]
            .into_iter()
            .map(|id| IndexEntry {
                hash: format!("hash-{id}"),
                id: id.to_string(),
                subfiles: 0,
                size: 1,
            })
            .collect()
    }

    fn walk_test_document(entry: &IndexEntry) -> DocumentInfo {
        DocumentInfo {
            id: entry.id.clone(),
            visible_name: entry.id.clone(),
            doc_type: "DocumentType".into(),
            parent: None,
            deleted: false,
            file_type: "notebook".into(),
            last_modified: None,
            content_hash: None,
            hash: entry.hash.clone(),
        }
    }

    fn walk_test_policy() -> Policy {
        Policy {
            max_attempts: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(1),
        }
    }

    fn attempt_count(attempts: &Mutex<HashMap<String, u32>>, id: &str) -> u32 {
        attempts
            .lock()
            .unwrap()
            .get(id)
            .copied()
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn walk_entries_retries_429_then_succeeds() {
        let attempts = Arc::new(Mutex::new(HashMap::<String, u32>::new()));
        let fetch_attempts = Arc::clone(&attempts);
        let result = walk_entries(walk_test_entries(), walk_test_policy(), move |entry| {
            let attempts = Arc::clone(&fetch_attempts);
            async move {
                let attempt = {
                    let mut counts = attempts.lock().unwrap();
                    let count = counts.entry(entry.id.clone()).or_default();
                    *count += 1;
                    *count
                };
                if entry.id == "b" && attempt < 3 {
                    Err(Error::RateLimited {
                        retry_after_secs: 0,
                    })
                } else {
                    Ok(walk_test_document(&entry))
                }
            }
        })
        .await;

        let outcome = result.unwrap();
        assert_eq!(outcome.documents.len(), 4);
        assert!(outcome.skipped.is_empty());
        assert_eq!(attempt_count(&attempts, "b"), 3);
        for id in ["a", "c", "d"] {
            assert_eq!(attempt_count(&attempts, id), 1);
        }
    }

    #[tokio::test]
    async fn walk_entries_fails_when_one_entry_never_resolves() {
        let attempts = Arc::new(Mutex::new(HashMap::<String, u32>::new()));
        let fetch_attempts = Arc::clone(&attempts);
        let result = walk_entries(walk_test_entries(), walk_test_policy(), move |entry| {
            let attempts = Arc::clone(&fetch_attempts);
            async move {
                {
                    let mut counts = attempts.lock().unwrap();
                    *counts.entry(entry.id.clone()).or_default() += 1;
                }
                if entry.id == "b" {
                    Err(Error::Api {
                        status: 429,
                        body: "slow down".into(),
                    })
                } else {
                    Ok(walk_test_document(&entry))
                }
            }
        })
        .await;

        let error = result.unwrap_err();
        match &error {
            Error::ListIncomplete {
                entries,
                resolved,
                failed,
            } => {
                assert_eq!(*entries, 4);
                assert_eq!(*resolved, 3);
                assert_eq!(failed.len(), 1);
                assert_eq!(failed[0].0, "b");
            }
            other => panic!("expected ListIncomplete, got {other:?}"),
        }
        assert_eq!(attempt_count(&attempts, "b"), 3);
        assert!(error
            .to_string()
            .starts_with("list incomplete: 3/4 entries"));
        assert!(error.to_string().contains("429"));
    }

    #[tokio::test]
    async fn walk_entries_skips_undecodable_metadata_without_retry() {
        let attempts = Arc::new(Mutex::new(HashMap::<String, u32>::new()));
        let fetch_attempts = Arc::clone(&attempts);
        let result = walk_entries(walk_test_entries(), walk_test_policy(), move |entry| {
            let attempts = Arc::clone(&fetch_attempts);
            async move {
                {
                    let mut counts = attempts.lock().unwrap();
                    *counts.entry(entry.id.clone()).or_default() += 1;
                }
                if entry.id == "b" {
                    // The real prod shape: serde fails on the metadata blob.
                    let decode =
                        serde_json::from_slice::<DocMetaBlob>(b"\x00not json").unwrap_err();
                    Err(Error::InvalidResponse(format!(
                        "decode metadata for b: {decode}"
                    )))
                } else {
                    Ok(walk_test_document(&entry))
                }
            }
        })
        .await;

        let outcome = result.expect("one undecodable entry must not fail the list");
        let mut ids: Vec<_> = outcome.documents.iter().map(|d| d.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["a", "c", "d"]);
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].id, "b");
        assert!(outcome.skipped[0].reason.contains("decode metadata for b"));
        assert_eq!(attempt_count(&attempts, "b"), 1);
    }

    #[tokio::test]
    async fn walk_entries_skips_missing_metadata_and_bad_json() {
        let result = walk_entries(
            walk_test_entries(),
            walk_test_policy(),
            |entry| async move {
                match entry.id.as_str() {
                    "a" => Err(Error::InvalidResponse(
                        "doc a has no .metadata entry".into(),
                    )),
                    "c" => Err(Error::Json(
                        serde_json::from_str::<serde_json::Value>("{").unwrap_err(),
                    )),
                    _ => Ok(walk_test_document(&entry)),
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(outcome_ids(&result.documents), ["b", "d"]);
        let skipped: Vec<_> = result.skipped.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(skipped, ["a", "c"]);
    }

    #[tokio::test]
    async fn walk_entries_transport_error_still_fails_even_with_skips() {
        let result = walk_entries(
            walk_test_entries(),
            walk_test_policy(),
            |entry| async move {
                match entry.id.as_str() {
                    "a" => Err(Error::InvalidResponse("decode metadata for a".into())),
                    "c" => Err(Error::Api {
                        status: 503,
                        body: "unavailable".into(),
                    }),
                    _ => Ok(walk_test_document(&entry)),
                }
            },
        )
        .await;

        match result {
            Err(Error::ListIncomplete {
                entries,
                resolved,
                failed,
            }) => {
                assert_eq!(entries, 4);
                assert_eq!(resolved, 2);
                let ids: Vec<_> = failed.iter().map(|(id, _)| id.as_str()).collect();
                assert_eq!(ids, ["a", "c"]);
            }
            other => panic!("expected ListIncomplete, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn walk_entries_fails_when_every_entry_is_undecodable() {
        let result = walk_entries(
            walk_test_entries(),
            walk_test_policy(),
            |entry| async move {
                Err::<DocumentInfo, _>(Error::InvalidResponse(format!(
                    "decode metadata for {}",
                    entry.id
                )))
            },
        )
        .await;

        assert!(matches!(
            result,
            Err(Error::ListIncomplete {
                entries: 4,
                resolved: 0,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn walk_entries_skips_entry_blob_404_without_retry() {
        let attempts = Arc::new(Mutex::new(HashMap::<String, u32>::new()));
        let fetch_attempts = Arc::clone(&attempts);
        let result = walk_entries(walk_test_entries(), walk_test_policy(), move |entry| {
            let attempts = Arc::clone(&fetch_attempts);
            async move {
                {
                    let mut counts = attempts.lock().unwrap();
                    *counts.entry(entry.id.clone()).or_default() += 1;
                }
                if entry.id == "b" {
                    Err(Error::Api {
                        status: 404,
                        body: r#"{"message":"file not found"}"#.into(),
                    })
                } else {
                    Ok(walk_test_document(&entry))
                }
            }
        })
        .await;

        let outcome = result.expect("a dangling entry must not fail the list");
        assert_eq!(outcome_ids(&outcome.documents), ["a", "c", "d"]);
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].id, "b");
        assert!(outcome.skipped[0].reason.contains("404"));
        assert_eq!(attempt_count(&attempts, "b"), 1);
    }

    #[tokio::test]
    async fn walk_entries_auth_errors_stay_fatal() {
        for status in [401u16, 403] {
            let result = walk_entries(
                walk_test_entries(),
                walk_test_policy(),
                move |entry| async move {
                    if entry.id == "c" {
                        Err(Error::Api {
                            status,
                            body: "nope".into(),
                        })
                    } else {
                        Ok(walk_test_document(&entry))
                    }
                },
            )
            .await;
            assert!(
                matches!(result, Err(Error::ListIncomplete { resolved: 3, .. })),
                "HTTP {status} must fail the list"
            );
        }
    }

    #[tokio::test]
    async fn walk_entries_fails_when_every_entry_is_404() {
        let result = walk_entries(
            walk_test_entries(),
            walk_test_policy(),
            |_entry| async move {
                Err::<DocumentInfo, _>(Error::Api {
                    status: 404,
                    body: "file not found".into(),
                })
            },
        )
        .await;

        assert!(matches!(
            result,
            Err(Error::ListIncomplete {
                entries: 4,
                resolved: 0,
                ..
            })
        ));
    }

    /// Minimal blocking HTTP/1.1 server standing in for the sync host:
    /// `/sync/v3/root` and `/sync/v3/files/<hash>` are answered from `routes`
    /// (path -> (status, body)); anything unrouted is a 404.
    fn mock_sync_server(routes: HashMap<String, (u16, String)>) -> String {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let routes = routes.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).is_err() {
                        return;
                    }
                    loop {
                        let mut line = String::new();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) if line == "\r\n" => break,
                            Ok(_) => {}
                        }
                    }
                    let path = request_line.split_whitespace().nth(1).unwrap_or("");
                    let (status, body) = routes
                        .get(path)
                        .cloned()
                        .unwrap_or((404, r#"{"message":"file not found"}"#.into()));
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                });
            }
        });
        format!("http://{addr}")
    }

    /// A three-document library: root index -> per-doc `.docSchema` ->
    /// `.metadata`. `dangling` names a doc listed in the root index whose
    /// `.docSchema` blob is not served (404), the prod failure shape.
    fn mock_library(dangling: Option<&str>) -> HashMap<String, (u16, String)> {
        let docs = ["doc-a", "doc-b", "doc-c"];
        let mut routes = HashMap::new();
        routes.insert(
            "/sync/v3/root".to_string(),
            (200, r#"{"hash":"roothash","generation":7}"#.to_string()),
        );
        let mut root = String::from("3\n");
        for doc in docs {
            root.push_str(&format!("idx-{doc}:80000000:{doc}:2:0\n"));
            if Some(doc) == dangling {
                continue;
            }
            routes.insert(
                format!("/sync/v3/files/idx-{doc}"),
                (
                    200,
                    format!("3\nmeta-{doc}:0:{doc}.metadata:0:1\nc-{doc}:0:{doc}.content:0:1\n"),
                ),
            );
            routes.insert(
                format!("/sync/v3/files/meta-{doc}"),
                (
                    200,
                    format!(r#"{{"visibleName":"{doc}","type":"DocumentType"}}"#),
                ),
            );
        }
        routes.insert("/sync/v3/files/roothash".to_string(), (200, root));
        routes
    }

    #[tokio::test]
    async fn list_lenient_skips_entry_whose_blob_404s() {
        let base = mock_sync_server(mock_library(Some("doc-b")));
        let client = SyncClient::with_base_url("token", base).unwrap();
        let outcome = client.list_documents_lenient().await.unwrap();
        assert_eq!(outcome_ids(&outcome.documents), ["doc-a", "doc-c"]);
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].id, "doc-b");
        assert!(outcome.skipped[0].reason.contains("HTTP 404"));

        // Strict listing still refuses to hand back a partial library.
        assert!(matches!(
            client.list_documents().await,
            Err(Error::ListIncomplete {
                entries: 3,
                resolved: 2,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn list_lenient_skips_entry_whose_metadata_404s() {
        let mut routes = mock_library(None);
        routes.remove("/sync/v3/files/meta-doc-c");
        let base = mock_sync_server(routes);
        let client = SyncClient::with_base_url("token", base).unwrap();
        let outcome = client.list_documents_lenient().await.unwrap();
        assert_eq!(outcome_ids(&outcome.documents), ["doc-a", "doc-b"]);
        assert_eq!(outcome.skipped[0].id, "doc-c");
    }

    #[tokio::test]
    async fn list_lenient_fails_when_root_index_404s() {
        let mut routes = mock_library(None);
        routes.remove("/sync/v3/files/roothash");
        let base = mock_sync_server(routes);
        let client = SyncClient::with_base_url("token", base).unwrap();
        let error = client.list_documents_lenient().await.unwrap_err();
        assert!(
            matches!(error, Error::Api { status: 404, .. }),
            "root 404 must be fatal, got {error:?}"
        );
    }

    #[tokio::test]
    async fn list_lenient_fails_when_root_pointer_404s() {
        let mut routes = mock_library(None);
        routes.remove("/sync/v3/root");
        let base = mock_sync_server(routes);
        let client = SyncClient::with_base_url("token", base).unwrap();
        assert!(matches!(
            client.list_documents_lenient().await,
            Err(Error::Api { status: 404, .. })
        ));
    }

    #[tokio::test]
    async fn list_lenient_entry_5xx_still_fails() {
        let mut routes = mock_library(None);
        routes.insert(
            "/sync/v3/files/idx-doc-b".to_string(),
            (502, "bad gateway".to_string()),
        );
        let base = mock_sync_server(routes);
        let client = SyncClient::with_base_url("token", base).unwrap();
        match client.list_documents_lenient().await {
            Err(Error::ListIncomplete {
                entries,
                resolved,
                failed,
            }) => {
                assert_eq!((entries, resolved), (3, 2));
                assert_eq!(failed[0].0, "doc-b");
                assert!(matches!(failed[0].1, Error::Api { status: 502, .. }));
            }
            other => panic!("expected ListIncomplete, got {other:?}"),
        }
    }

    fn outcome_ids(documents: &[DocumentInfo]) -> Vec<&str> {
        let mut ids: Vec<_> = documents.iter().map(|d| d.id.as_str()).collect();
        ids.sort();
        ids
    }

    #[test]
    fn list_incomplete_is_retryable() {
        let error = Error::ListIncomplete {
            entries: 1,
            resolved: 0,
            failed: vec![("a".into(), Error::InvalidResponse("missing".into()))],
        };
        assert!(error.is_retryable());
    }

    #[test]
    fn blob_error_maps_rate_limits() {
        assert!(matches!(
            blob_error(429, Some(7), Vec::new()),
            Error::RateLimited {
                retry_after_secs: 7
            }
        ));
        assert!(matches!(
            blob_error(429, None, Vec::new()),
            Error::RateLimited {
                retry_after_secs: 1
            }
        ));
        assert!(matches!(
            blob_error(500, None, b"server error".to_vec()),
            Error::Api {
                status: 500,
                body
            } if body == "server error"
        ));
    }

    #[test]
    fn schema_round_trip() {
        assert_eq!(Schema::V3.as_str(), "3");
        assert_eq!(Schema::V4.as_str(), "4");
        assert!(matches!(Schema::from_str("3"), Ok(Schema::V3)));
        assert!(matches!(Schema::from_str("4"), Ok(Schema::V4)));
        assert!(Schema::from_str("5").is_err());
    }

    #[test]
    fn parse_v4_index_with_totals_row() {
        let body = b"4\n0:.:2:300\nabc:0:doc1:1:100\ndef:0:doc2:1:200\n";
        let (schema, entries) = parse_index(body).unwrap();
        assert_eq!(schema, Schema::V4);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].hash, "abc");
        assert_eq!(entries[0].id, "doc1");
        assert_eq!(entries[1].size, 200);
    }

    #[test]
    fn parse_v3_index_without_totals_row() {
        let body = b"3\nabc:80000000:doc1:1:100\ndef:80000000:doc2:1:200\n";
        let (schema, entries) = parse_index(body).unwrap();
        assert_eq!(schema, Schema::V3);
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn serialize_round_trips_through_parse() {
        let entries = vec![
            IndexEntry {
                hash: "deadbeef".repeat(8),
                id: "z.rm".into(),
                subfiles: 0,
                size: 42,
            },
            IndexEntry {
                hash: "cafebabe".repeat(8),
                id: "a.rm".into(),
                subfiles: 0,
                size: 7,
            },
        ];
        let body = serialize_index(Schema::V4, "docid", &entries, false);
        let (schema, parsed) = parse_index(&body).unwrap();
        assert_eq!(schema, Schema::V4);
        // Entries come back sorted by id, so a.rm before z.rm.
        assert_eq!(parsed[0].id, "a.rm");
        assert_eq!(parsed[1].id, "z.rm");
    }

    #[test]
    fn replace_or_append_replaces_by_id() {
        let entries = vec![
            IndexEntry {
                hash: "a".into(),
                id: "1".into(),
                subfiles: 0,
                size: 1,
            },
            IndexEntry {
                hash: "b".into(),
                id: "2".into(),
                subfiles: 0,
                size: 2,
            },
        ];
        let updated = replace_or_append(
            entries.clone(),
            IndexEntry {
                hash: "z".into(),
                id: "2".into(),
                subfiles: 0,
                size: 99,
            },
        );
        assert_eq!(updated.len(), 2);
        assert_eq!(updated.iter().find(|e| e.id == "2").unwrap().hash, "z");

        let appended = replace_or_append(
            entries,
            IndexEntry {
                hash: "c".into(),
                id: "3".into(),
                subfiles: 0,
                size: 3,
            },
        );
        assert_eq!(appended.len(), 3);
        assert_eq!(appended.last().unwrap().id, "3");
    }

    #[test]
    fn folder_bundle_files_are_exactly_metadata_and_content() {
        let bundle = Bundle::build(&crate::notebook::BundleOptions::folder("remarkdown")).unwrap();
        let names: Vec<String> = bundle_files(&bundle)
            .into_iter()
            .map(|file| file.cloud_name)
            .collect();
        let doc = bundle.doc_uuid.to_string();

        assert_eq!(
            names,
            vec![format!("{doc}.metadata"), format!("{doc}.content")]
        );
    }

    #[test]
    fn folder_idempotency_short_circuits_case_insensitive_root_match() {
        let root_folder = DocumentInfo {
            id: "11111111-1111-4111-8111-111111111111".into(),
            visible_name: "RemarkDown".into(),
            doc_type: "CollectionType".into(),
            parent: None,
            deleted: false,
            file_type: String::new(),
            last_modified: None,
            content_hash: None,
            hash: "root-folder-hash".into(),
        };
        let nested_folder = DocumentInfo {
            id: "22222222-2222-4222-8222-222222222222".into(),
            parent: Some("parent-folder".into()),
            ..root_folder.clone()
        };

        assert_eq!(
            matching_folder_id(&[nested_folder, root_folder], "remarkdown", None),
            Some("11111111-1111-4111-8111-111111111111")
        );
    }

    #[test]
    fn v4_hash_is_sha256_of_body() {
        let body = b"4\nabc:0:x:0:1\n";
        let entries = vec![IndexEntry {
            hash: "abc".into(),
            id: "x".into(),
            subfiles: 0,
            size: 1,
        }];
        let got = hash_index(Schema::V4, &entries, body).unwrap();
        assert_eq!(got, sha256_hex(body));
    }

    #[test]
    fn v3_hash_is_sha256_of_concatenated_decoded_child_hashes() {
        // Two children sorted by id; v3 hash is sha256 of decoded hashes,
        // sorted.
        let entries = vec![
            IndexEntry {
                hash: "aa".repeat(32), // 64 hex chars, valid 32 bytes
                id: "z".into(),
                subfiles: 0,
                size: 1,
            },
            IndexEntry {
                hash: "bb".repeat(32),
                id: "a".into(),
                subfiles: 0,
                size: 2,
            },
        ];
        // Expected: sha256(bytes("bb"*32) || bytes("aa"*32)) — sorted by id
        // means "a" first, then "z".
        let mut h = Sha256::new();
        h.update(hex::decode("bb".repeat(32)).unwrap());
        h.update(hex::decode("aa".repeat(32)).unwrap());
        let expected = hex::encode(h.finalize());
        let got = hash_index(Schema::V3, &entries, &[]).unwrap();
        assert_eq!(got, expected);
    }

    #[test]
    fn crc32c_matches_known_vector() {
        // From RFC 3720 Appendix B.4: CRC32C of "123456789" is 0xE3069283.
        let v = crc32c::crc32c(b"123456789");
        assert_eq!(v, 0xE306_9283);
    }

    #[test]
    fn content_page_order_reads_cpages_shape() {
        let body = br#"{"cPages":{"pages":[{"id":"p-one"},{"id":"p-two"}]}}"#;
        assert_eq!(content_page_order(body), vec!["p-one", "p-two"]);
    }

    #[test]
    fn content_page_order_reads_legacy_flat_pages() {
        let body = br#"{"pages":["a","b","c"]}"#;
        assert_eq!(content_page_order(body), vec!["a", "b", "c"]);
    }

    #[test]
    fn content_page_modified_reads_cpages_timestamps() {
        let body = br#"{"cPages":{"pages":[
            {"id":"a","idx":{"value":"ba"},"modifed":"1700000000000"},
            {"id":"b","idx":{"value":"bb"},"modifed":1700000000001},
            {"id":"c","idx":{"value":"bc"}},
            {"id":"d","modifed":"garbage"},
            {"id":"e","modifed":"0"}
        ]}}"#;
        let map = content_page_modified_ms(body);
        assert_eq!(map.get("a"), Some(&1_700_000_000_000));
        assert_eq!(map.get("b"), Some(&1_700_000_000_001));
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn content_page_modified_is_empty_for_legacy_and_garbage() {
        assert!(content_page_modified_ms(br#"{"pages":["a","b"]}"#).is_empty());
        assert!(content_page_modified_ms(b"not json").is_empty());
    }

    #[test]
    fn content_page_order_tolerates_garbage() {
        assert!(content_page_order(b"not json").is_empty());
        assert!(content_page_order(br#"{"pages": 7}"#).is_empty());
    }

    #[test]
    fn document_info_carries_content_entry_hash() {
        let entries = vec![
            IndexEntry {
                hash: "metadata-hash".into(),
                id: "doc.metadata".into(),
                subfiles: 0,
                size: 1,
            },
            IndexEntry {
                hash: "content-hash".into(),
                id: "doc.content".into(),
                subfiles: 0,
                size: 1,
            },
        ];
        assert_eq!(
            content_entry_hash(&entries).as_deref(),
            Some("content-hash")
        );
        assert_eq!(content_entry_hash(&entries[..1]), None);
    }

    #[test]
    fn manifest_page_no_matches_content_tag_page_no() {
        const PAGE_ONE: &str = "11111111-1111-4111-8111-111111111111";
        const PAGE_TWO: &str = "22222222-2222-4222-8222-222222222222";
        const PAGE_THREE: &str = "33333333-3333-4333-8333-333333333333";
        let page_entry = |page_uuid: &str| IndexEntry {
            hash: format!("hash-{page_uuid}"),
            id: format!("doc/{page_uuid}.rm"),
            subfiles: 0,
            size: 1,
        };
        let content = format!(
            r#"{{
                "cPages":{{"pages":[
                    {{"id":"{PAGE_ONE}"}},
                    {{"id":"{PAGE_TWO}","deleted":{{"value":1}}}},
                    {{"id":"{PAGE_THREE}"}}
                ]}},
                "pageTags":[{{"name":"important","pageId":"{PAGE_THREE}"}}]
            }}"#
        );
        let entries = vec![page_entry(PAGE_ONE), page_entry(PAGE_THREE)];

        let pages = plan_manifest_page_entries(&entries, Some(content.as_bytes()), None);
        let tags = crate::content_tags::parse_content_tags(content.as_bytes());
        let tagged = tags.page_tags.first().expect("tagged page");
        let planned = pages
            .iter()
            .find(|page| page.page_uuid == tagged.page_uuid)
            .expect("planned page");
        assert_eq!(tagged.page_no, planned.page_no);
    }

    #[test]
    fn content_pdf_slots_reads_modern_redirection_inserted_and_deleted_pages() {
        let body = br#"{"cPages":{"pages":[
          {"id":"p-one","redir":{"value":0}},
          {"id":"p-inserted"},
          {"id":"p-deleted","redir":{"value":1},"deleted":{"value":1}},
          {"id":"p-three","redir":{"value":2}}
        ]}}"#;
        assert_eq!(
            content_pdf_slots(body),
            vec![
                ("p-one".to_string(), Some(0)),
                ("p-inserted".to_string(), None),
                ("p-three".to_string(), Some(2)),
            ]
        );
    }

    #[test]
    fn content_pdf_slots_reads_legacy_redirection_map() {
        let body = br#"{"pages":["p-one","p-inserted","p-three"],"redirectionPageMap":[0,-1,2]}"#;
        assert_eq!(
            content_pdf_slots(body),
            vec![
                ("p-one".to_string(), Some(0)),
                ("p-inserted".to_string(), None),
                ("p-three".to_string(), Some(2)),
            ]
        );
    }

    #[test]
    fn pdf_bundle_files_are_metadata_content_and_pdf_blob() {
        let pdf = b"%PDF-1.7\n%%EOF\n".to_vec();
        let bundle = Bundle::build(&crate::notebook::BundleOptions::pdf("P", pdf.clone())).unwrap();
        let doc = bundle.doc_uuid.to_string();
        let files = bundle_files(&bundle);
        let names: Vec<&str> = files.iter().map(|f| f.cloud_name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                format!("{doc}.metadata"),
                format!("{doc}.content"),
                format!("{doc}.pdf"),
            ]
        );
        assert_eq!(files[2].bytes, pdf);
        // Our own reader classifies the uploaded components as a real PDF
        // and finds no page slots until the device writes cPages.
        let entries: Vec<IndexEntry> = names.iter().map(|n| entry(n)).collect();
        assert_eq!(file_type_from_components(&entries), "pdf");
        assert!(content_pdf_slots(&files[1].bytes).is_empty());
    }

    #[test]
    fn content_pdf_slots_tolerates_garbage() {
        assert!(content_pdf_slots(b"not json").is_empty());
        assert!(content_pdf_slots(br#"{"pages":7}"#).is_empty());
    }

    #[test]
    fn pdf_backing_pairs_slots_with_existing_rm_hashes() {
        let pdf = entry(&format!("{DOC}.pdf"));
        let doc_entries = vec![
            pdf.clone(),
            entry(&format!("{DOC}/{P1}.rm")),
            entry(&format!("{DOC}/{P2}.rm")),
        ];
        let backing = pdf_backing_from_entries(
            &pdf,
            vec![
                (P1.to_string(), Some(0)),
                ("33333333-3333-4333-8333-333333333333".to_string(), Some(1)),
                (P2.to_string(), None),
            ],
            &doc_entries,
        );
        assert_eq!(backing.hash, format!("hash-of-{DOC}.pdf"));
        assert_eq!(
            backing.slots,
            vec![
                PdfPageSlot {
                    page_uuid: P1.to_string(),
                    pdf_page_index: Some(0),
                    rm_hash: Some(format!("hash-of-{DOC}/{P1}.rm")),
                },
                PdfPageSlot {
                    page_uuid: "33333333-3333-4333-8333-333333333333".to_string(),
                    pdf_page_index: Some(1),
                    rm_hash: None,
                },
                PdfPageSlot {
                    page_uuid: P2.to_string(),
                    pdf_page_index: None,
                    rm_hash: Some(format!("hash-of-{DOC}/{P2}.rm")),
                },
            ]
        );
    }

    #[test]
    fn doc_meta_blob_parses_last_modified_present_absent_and_garbage() {
        // Mirrors the parse in fetch_document_info: stringified epoch-ms →
        // Some(i64); absent or non-numeric → None (never fails the decode).
        let parse = |json: &str| -> Option<i64> {
            let m: DocMetaBlob = serde_json::from_str(json).unwrap();
            m.last_modified
                .as_deref()
                .and_then(|s| s.parse::<i64>().ok())
        };
        assert_eq!(
            parse(r#"{"visibleName":"n","lastModified":"1720598400000"}"#),
            Some(1_720_598_400_000)
        );
        assert_eq!(parse(r#"{"visibleName":"n"}"#), None);
        assert_eq!(
            parse(r#"{"visibleName":"n","lastModified":"not-a-number"}"#),
            None
        );
    }

    #[test]
    fn file_type_from_components_checks_epub_before_pdf() {
        const D: &str = "d5406b68-c71d-4677-bc8b-919800c88d00";
        // An epub carries BOTH a .pdf and a .epub. Checking .epub first
        // classifies it correctly as epub (the old .pdf-first order misread
        // these as pdf).
        let epub = vec![
            entry(&format!("{D}.epub")),
            entry(&format!("{D}.pdf")),
            entry(&format!("{D}.content")),
        ];
        assert_eq!(file_type_from_components(&epub), "epub");

        // A real PDF carries only a .pdf, no .epub.
        let pdf = vec![entry(&format!("{D}.pdf")), entry(&format!("{D}.content"))];
        assert_eq!(file_type_from_components(&pdf), "pdf");

        let epub_only = vec![entry(&format!("{D}.epub"))];
        assert_eq!(file_type_from_components(&epub_only), "epub");

        let notebook = vec![
            entry(&format!("{D}.content")),
            entry(&format!("{D}/page.rm")),
        ];
        assert_eq!(file_type_from_components(&notebook), "notebook");
    }

    #[test]
    fn pdf_content_fetch_errors_propagate_but_notebook_errors_fall_back() {
        let pdf_error = content_fetch_result(
            DOC,
            true,
            Err(Error::InvalidResponse("content unavailable".into())),
        );
        assert!(pdf_error.is_err());

        let notebook = content_fetch_result(
            DOC,
            false,
            Err(Error::InvalidResponse("content unavailable".into())),
        );
        assert!(matches!(notebook, Ok(None)));
    }

    #[test]
    fn page_uuid_of_strips_doc_prefix_and_rm_suffix() {
        assert_eq!(page_uuid_of("doc-uuid/page-uuid.rm"), Some("page-uuid"));
        assert_eq!(page_uuid_of("doc-uuid/page.metadata"), None);
        assert_eq!(page_uuid_of("no-slash.rm"), None);
    }

    fn entry(id: &str) -> IndexEntry {
        IndexEntry {
            hash: format!("hash-of-{id}"),
            id: id.to_string(),
            subfiles: 0,
            size: 1,
        }
    }

    const DOC: &str = "d5406b68-c71d-4677-bc8b-919800c88d00";
    const P1: &str = "11111111-1111-4111-8111-111111111111";
    const P2: &str = "22222222-2222-4222-8222-222222222222";

    #[test]
    fn looks_like_page_uuid_accepts_uuids_rejects_aux_names() {
        assert!(looks_like_page_uuid(DOC));
        assert!(looks_like_page_uuid(P1));
        // `toc.rm` yields "toc" — not a UUID.
        assert!(!looks_like_page_uuid("toc"));
        assert!(!looks_like_page_uuid(""));
        assert!(!looks_like_page_uuid("11111111-1111-4111-8111-11111111111")); // 35 chars
        assert!(!looks_like_page_uuid(
            "zzzzzzzz-1111-4111-8111-111111111111"
        )); // non-hex
    }

    #[test]
    fn select_page_entries_excludes_toc_rm() {
        // Doc file set includes a real page plus an auxiliary `toc.rm`.
        let doc_entries = vec![
            entry(&format!("{DOC}.metadata")),
            entry(&format!("{DOC}.content")),
            entry(&format!("{DOC}/toc.rm")),
            entry(&format!("{DOC}/{P1}.rm")),
        ];
        // No `.content` page order → falls back to UUID-named page blobs.
        let selected = select_page_entries(&doc_entries, &[]);
        let ids: Vec<&str> = selected.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec![format!("{DOC}/{P1}.rm").as_str()]);
        // toc.rm is never selected, so it never reaches the v6 parser.
        assert!(!ids.iter().any(|id| id.ends_with("toc.rm")));
    }

    #[test]
    fn select_page_entries_orders_by_content_and_still_drops_toc() {
        let doc_entries = vec![
            entry(&format!("{DOC}/{P2}.rm")),
            entry(&format!("{DOC}/toc.rm")),
            entry(&format!("{DOC}/{P1}.rm")),
        ];
        // `.content` lists P1 then P2; toc.rm is (as always) absent from it.
        let order = vec![P1.to_string(), P2.to_string()];
        let selected = select_page_entries(&doc_entries, &order);
        let ids: Vec<&str> = selected.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                format!("{DOC}/{P1}.rm").as_str(),
                format!("{DOC}/{P2}.rm").as_str(),
            ]
        );
        assert!(!ids.iter().any(|id| id.ends_with("toc.rm")));
    }

    #[test]
    fn select_page_entries_keeps_page_missing_from_content() {
        // A real page P2 the `.content` list forgot is still fetched.
        let doc_entries = vec![
            entry(&format!("{DOC}/{P1}.rm")),
            entry(&format!("{DOC}/{P2}.rm")),
            entry(&format!("{DOC}/toc.rm")),
        ];
        let order = vec![P1.to_string()];
        let selected = select_page_entries(&doc_entries, &order);
        let ids: Vec<&str> = selected.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().any(|id| id.ends_with(&format!("{P2}.rm"))));
        assert!(!ids.iter().any(|id| id.ends_with("toc.rm")));
    }

    #[test]
    fn non_page_rm_bytes_fail_v6_parse_but_are_recoverable() {
        // The resilience contract: a non-v6 `.rm` blob (what `toc.rm` would
        // be) fails `v6::parse` — the guard/decoder rejects it rather than
        // allocating gigabytes — and `fetch_document` swallows that into an
        // empty `parse_failed` page instead of erroring the whole doc.
        let garbage = b"this is not a reMarkable v6 lines file at all";
        assert!(crate::v6::parse(garbage).is_err());
    }

    #[test]
    fn urls_anchor_to_sync_host() {
        assert!(SYNC_HOST.contains("remarkable.com"));
        let client = SyncClient::new("token").unwrap();
        assert!(client.root_url().starts_with(SYNC_HOST));
        assert!(client.files_url("abc").starts_with(SYNC_HOST));
        assert!(client.files_url("abc").ends_with("/abc"));
    }

    #[test]
    fn manifest_page_entries_follow_content_order_and_number_pdf_slots() {
        let uuid1 = "00000000-0000-4000-8000-000000000001";
        let uuid2 = "00000000-0000-4000-8000-000000000002";
        let uuid3 = "00000000-0000-4000-8000-000000000003";
        let placeholder = "00000000-0000-4000-8000-000000000099";
        let entry = |uuid: &str, hash: &str| IndexEntry {
            hash: hash.to_owned(),
            id: format!("doc/{uuid}.rm"),
            subfiles: 0,
            size: 10,
        };
        let pdf = IndexEntry {
            hash: "pdf-hash".into(),
            id: "doc.pdf".into(),
            subfiles: 0,
            size: 20,
        };
        let entries = vec![
            entry(uuid1, "hash-1"),
            entry(uuid2, "hash-2"),
            entry(uuid3, "hash-3"),
            pdf.clone(),
        ];
        let content = serde_json::to_vec(&serde_json::json!({
            "cPages": {"pages": [
                {"id": uuid2, "redir": {"value": 0}},
                {"id": placeholder, "redir": {"value": 1}},
                {"id": uuid1}
            ]}
        }))
        .unwrap();

        let pages = plan_manifest_page_entries(&entries, Some(&content), Some(&pdf));
        assert_eq!(pages.len(), 3);
        assert_eq!(pages[0].page_uuid, uuid2);
        assert_eq!(pages[0].ordinal, 1);
        assert_eq!(pages[0].page_no, 1);
        assert_eq!(pages[1].page_uuid, uuid1);
        assert_eq!(pages[1].ordinal, 2);
        assert_eq!(pages[1].page_no, 3);
        assert_eq!(pages[2].page_uuid, uuid3);
        assert_eq!(pages[2].ordinal, 3);
        assert_eq!(pages[2].page_no, 4);
    }

    /// Like [`mock_sync_server`] but method-aware and recording: any PUT is
    /// accepted (blob uploads are content-addressed, so the test cannot know
    /// the hashes in advance) and every request is captured so a test can
    /// assert what was written.
    fn recording_sync_server(
        routes: HashMap<String, (u16, String)>,
    ) -> (String, Arc<Mutex<Vec<(String, String, String)>>>) {
        use std::io::{BufRead as _, BufReader, Read as _, Write as _};
        use std::net::TcpListener;

        let seen: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorder = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let routes = routes.clone();
                let recorder = Arc::clone(&recorder);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).is_err() {
                        return;
                    }
                    let mut length = 0usize;
                    loop {
                        let mut line = String::new();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) if line == "\r\n" => break,
                            Ok(_) => {
                                let lower = line.to_ascii_lowercase();
                                if let Some(value) = lower.strip_prefix("content-length:") {
                                    length = value.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                    let mut body = vec![0u8; length];
                    if length > 0 && reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let path = parts.next().unwrap_or("").to_owned();
                    recorder
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((
                            method.clone(),
                            path.clone(),
                            String::from_utf8_lossy(&body).into_owned(),
                        ));
                    let (status, response_body) = match (method.as_str(), routes.get(&path)) {
                        ("PUT", _) if path == "/sync/v3/root" => {
                            (200, r#"{"hash":"newroot","generation":8}"#.to_string())
                        }
                        ("PUT", _) => (200, String::new()),
                        (_, Some(route)) => route.clone(),
                        (_, None) => (404, r#"{"message":"file not found"}"#.into()),
                    };
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response_body}",
                        response_body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                });
            }
        });
        (format!("http://{addr}"), seen)
    }

    /// v3 index hashes are hex-decoded when a parent index is re-hashed, so
    /// this fixture uses real-shaped hashes where `mock_library` can get away
    /// with labels.
    fn trash_library(parent: &str) -> HashMap<String, (u16, String)> {
        let doc_index = "aa".repeat(32);
        let meta_hash = "bb".repeat(32);
        let content_hash = "cc".repeat(32);
        let mut routes = HashMap::new();
        routes.insert(
            "/sync/v3/root".to_string(),
            (200, r#"{"hash":"roothash","generation":7}"#.to_string()),
        );
        routes.insert(
            "/sync/v3/files/roothash".to_string(),
            (200, format!("3\n{doc_index}:80000000:doc-a:2:0\n")),
        );
        routes.insert(
            format!("/sync/v3/files/{doc_index}"),
            (
                200,
                format!(
                    "3\n{meta_hash}:0:doc-a.metadata:0:1\n{content_hash}:0:doc-a.content:0:1\n"
                ),
            ),
        );
        routes.insert(
            format!("/sync/v3/files/{meta_hash}"),
            (
                200,
                format!(
                    r#"{{"visibleName":"Planner","type":"DocumentType","parent":"{parent}","version":4,"pinned":true,"deviceOnlyField":"keep me"}}"#
                ),
            ),
        );
        routes
    }

    #[tokio::test]
    async fn move_to_trash_reparents_metadata_and_swaps_the_root() {
        let (base, seen) = recording_sync_server(trash_library("folder-1"));
        let client = SyncClient::with_base_url("token", base).unwrap();

        let outcome = client.move_to_trash("doc-a").await.unwrap();
        assert_eq!(outcome, TrashOutcome::Trashed { new_generation: 8 });

        let requests = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let metadata_put = requests
            .iter()
            .find(|(method, _, body)| method == "PUT" && body.contains("visibleName"))
            .expect("the metadata blob should have been uploaded");
        let written: serde_json::Value = serde_json::from_str(&metadata_put.2).unwrap();
        assert_eq!(written["parent"], "trash");
        assert_eq!(written["metadatamodified"], true);
        assert_eq!(written["version"], 5);
        // Nothing else about the document changes, including fields we don't
        // model.
        assert_eq!(written["visibleName"], "Planner");
        assert_eq!(written["pinned"], true);
        assert_eq!(written["deviceOnlyField"], "keep me");
        assert_ne!(written["lastModified"], serde_json::Value::Null);

        let root_put = requests
            .iter()
            .find(|(method, path, _)| method == "PUT" && path == "/sync/v3/root")
            .expect("the root pointer should have been swapped");
        assert!(root_put.2.contains("\"generation\":7"));
    }

    #[tokio::test]
    async fn move_to_trash_is_a_no_op_for_an_already_trashed_document() {
        let (base, seen) = recording_sync_server(trash_library("trash"));
        let client = SyncClient::with_base_url("token", base).unwrap();

        assert_eq!(
            client.move_to_trash("doc-a").await.unwrap(),
            TrashOutcome::AlreadyTrashed
        );
        let requests = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            !requests.iter().any(|(method, _, _)| method == "PUT"),
            "an already-trashed document must not be written again"
        );
    }

    #[tokio::test]
    async fn move_to_trash_reports_an_unknown_document() {
        let (base, _) = recording_sync_server(trash_library("folder-1"));
        let client = SyncClient::with_base_url("token", base).unwrap();
        assert_eq!(
            client.move_to_trash("doc-missing").await.unwrap(),
            TrashOutcome::NotFound
        );
    }

    #[test]
    fn raw_document_content_uses_the_cpages_format_version_2_layout() {
        for file_type in ["pdf", "epub"] {
            let bytes =
                serde_json::to_vec(&raw_document_content(file_type, 12345, "1700000000000"))
                    .unwrap();
            let content: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(content["formatVersion"], 2);
            assert_eq!(content["fileType"], file_type);
            assert_eq!(content["cPages"]["pages"].as_array().unwrap().len(), 1);
            assert_eq!(content["customZoomPageWidth"], 1620);
            assert_eq!(content["customZoomPageHeight"], 2160);
            assert_eq!(content["sizeInBytes"], "12345");
            assert_eq!(content["cPages"]["pages"][0]["modifed"], "1700000000000");
            assert!(
                content.get("pages").is_none(),
                "legacy layout must not leak in"
            );
        }
    }

    #[tokio::test]
    async fn upload_raw_document_puts_four_blobs_then_publishes() {
        let (base, seen) = recording_sync_server(trash_library("folder-1"));
        let client = SyncClient::with_base_url("token", base).unwrap();
        let pdf = b"%PDF-1.4 fake";

        let result = client
            .upload_raw_document("Paper", "pdf", pdf, Some("folder-1"))
            .await
            .unwrap();
        assert_eq!(result.new_generation, 8);

        let requests = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let puts: Vec<&(String, String, String)> =
            requests.iter().filter(|(m, _, _)| m == "PUT").collect();
        // metadata, content, pagedata, pdf, doc index, root index, root pointer
        assert_eq!(puts.len(), 7, "{puts:#?}");
        assert!(puts.iter().any(|(_, _, body)| body.as_bytes() == pdf));
        assert!(puts.iter().any(|(_, _, body)| body == "Blank\n"));

        let metadata: serde_json::Value = puts
            .iter()
            .find_map(|(_, _, body)| {
                serde_json::from_str::<serde_json::Value>(body)
                    .ok()
                    .filter(|v| v.get("visibleName").is_some())
            })
            .expect("metadata blob uploaded");
        assert_eq!(metadata["visibleName"], "Paper");
        assert_eq!(metadata["parent"], "folder-1");
        assert_eq!(metadata["type"], "DocumentType");

        let content: serde_json::Value = puts
            .iter()
            .find_map(|(_, _, body)| {
                serde_json::from_str::<serde_json::Value>(body)
                    .ok()
                    .filter(|v| v.get("fileType").is_some())
            })
            .expect("content blob uploaded");
        assert_eq!(content["fileType"], "pdf");
        assert_eq!(content["sizeInBytes"], pdf.len().to_string());

        let doc_index = puts
            .iter()
            .find(|(_, _, body)| body.contains(".pdf:0:"))
            .expect("doc index uploaded");
        assert_eq!(doc_index.2.lines().count(), 5, "schema line + 4 entries");

        let root_put = requests
            .iter()
            .find(|(method, path, _)| method == "PUT" && path == "/sync/v3/root")
            .expect("root pointer swapped");
        assert!(root_put.2.contains("\"generation\":7"));
    }

    #[tokio::test]
    async fn cat_blob_resolves_a_suffix_through_the_doc_index() {
        let (base, _) = recording_sync_server(trash_library("folder-1"));
        let client = SyncClient::with_base_url("token", base).unwrap();

        let bytes = client.cat_blob("doc-a", "metadata").await.unwrap();
        let meta: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(meta["visibleName"], "Planner");

        let err = client.cat_blob("doc-a", "pdf").await.unwrap_err();
        assert!(err.to_string().contains("no .pdf blob"), "{err}");
        let err = client.cat_blob("doc-missing", "content").await.unwrap_err();
        assert!(err.to_string().contains("doc-missing"), "{err}");
    }
}
