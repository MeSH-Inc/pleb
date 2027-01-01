use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::Serialize;

use super::store::collection_access_denied;
use super::{
    CanonicalExtractOptions, CitationHandle, CollectionManifest, CollectionName, CommitSnapshot,
    EvidenceError, EvidenceStore, IntegrityReport, McpAccess, OriginKind, PassageUnit, SnapshotId,
    SnapshotRecord, UnitKind, DEFAULT_MAX_SNAPSHOTS, DEFAULT_MAX_TOTAL_BYTES,
};
use crate::extract;
use crate::extract::structure_view::{StructureSelection, StructureSource, StructureView};
use crate::fetch::{
    self, sha256_hex, ContentOutcome, FetchError, FetchOptions, ProjectionRecipe,
    PublicFetchRequest, UnsupportedContentReason,
};
use crate::runtime::RuntimeContext;
use crate::surface::Sha256Digest;
use crate::transport::{DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES, DEFAULT_PDF_MAX_RESPONSE_BYTES};

pub use super::store::{
    recover_evidence, CollectionSummary, CollectionVerifyReport, RecoveryAction, RecoveryCandidate,
    RecoveryOutput, VerifyIssue,
};

#[derive(Debug, Serialize, JsonSchema)]
pub struct InitOutput {
    #[serde(flatten)]
    pub summary: CollectionSummary,
    pub created: bool,
}

pub fn init_collection(
    state_dir: &Path,
    collection: &CollectionName,
    max_total_bytes: u64,
    max_snapshots: usize,
    mcp_access: McpAccess,
) -> Result<InitOutput, EvidenceError> {
    let (manifest, created) = EvidenceStore::new(state_dir)?.initialize_collection(
        collection,
        max_total_bytes,
        max_snapshots,
        mcp_access,
    )?;
    Ok(InitOutput {
        summary: (&manifest).into(),
        created,
    })
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Provenance {
    pub origin_kind: OriginKind,
    pub requested_url: Option<String>,
    pub final_url: Option<String>,
    pub representation_url: Option<String>,
    pub status_code: Option<u16>,
    pub content_type: Option<String>,
    pub title: Option<String>,
    pub strategy: String,
    pub acquired_sha256: String,
    pub projected_sha256: String,
    pub unit_index_sha256: String,
    pub extractor_version: String,
    pub captured_at_unix: u64,
    pub warning: Option<String>,
}

impl From<&SnapshotRecord> for Provenance {
    fn from(record: &SnapshotRecord) -> Self {
        Self {
            origin_kind: record.origin_kind,
            requested_url: record.requested_url.clone(),
            final_url: record.final_url.clone(),
            representation_url: record.representation_url.clone(),
            status_code: record.status_code,
            content_type: record.content_type.clone(),
            title: record.title.clone(),
            strategy: record.strategy.clone(),
            acquired_sha256: record.acquired_sha256.clone(),
            projected_sha256: record.projected_sha256.clone(),
            unit_index_sha256: record.unit_index_sha256.clone(),
            extractor_version: record.extractor_version.clone(),
            captured_at_unix: record.captured_at_unix,
            warning: record.warning.clone(),
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct PassageUnitSummary {
    pub citation: String,
    pub locator: String,
    pub kind: UnitKind,
    pub heading: String,
    pub heading_path: Vec<String>,
    pub byte_start: usize,
    pub byte_end: usize,
    pub alignment_key: String,
}

impl PassageUnitSummary {
    pub(super) fn new(
        collection: &CollectionName,
        snapshot_id: &SnapshotId,
        unit: PassageUnit,
    ) -> Self {
        Self {
            citation: format!("cite:{collection}/{snapshot_id}#{}", unit.locator),
            locator: unit.locator,
            kind: unit.kind,
            heading: unit.heading,
            heading_path: unit.heading_path,
            byte_start: unit.byte_start,
            byte_end: unit.byte_end,
            alignment_key: unit.alignment_key,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CaptureOutput {
    pub snapshot_id: SnapshotId,
    pub collection: CollectionName,
    pub citation: String,
    #[serde(flatten)]
    pub provenance: Provenance,
    pub content_outcome: ContentOutcome,
    pub source_bytes: u64,
    pub projected_bytes: u64,
    pub unit_count: usize,
    pub units: Vec<PassageUnitSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units_omitted: Option<usize>,
}

/// Maximum number of passage unit summaries materialized for CLI capture previews.
pub const CAPTURE_PREVIEW_UNIT_LIMIT: usize = 50;

impl CaptureOutput {
    /// Bound only the CLI JSON preview. The archived index stays complete.
    pub fn into_preview(mut self) -> Self {
        const BUDGET: usize = 40 * 1024 - 2; // Reserve the CLI newline and stay strictly below 40 KiB.
        let units = std::mem::take(&mut self.units);
        self.units_omitted = Some(self.unit_count);
        let encoded_len = |receipt: &Self| serde_json::to_vec(receipt).unwrap().len();
        if encoded_len(&self) > BUDGET {
            let p = &mut self.provenance;
            // Bound each display field even at JSON's worst-case sixfold escaping.
            for field in [
                &mut p.requested_url,
                &mut p.final_url,
                &mut p.representation_url,
                &mut p.content_type,
                &mut p.title,
                &mut p.warning,
            ]
            .into_iter()
            .filter_map(Option::as_mut)
            .chain([&mut p.strategy, &mut p.extractor_version])
            {
                if field.len() > 640 {
                    field.truncate(crate::extract::floor_char_boundary(field, 640));
                    field.push_str("… [omitted]");
                }
            }
        }
        let mut remaining = BUDGET - encoded_len(&self);
        for unit in units.into_iter().take(CAPTURE_PREVIEW_UNIT_LIMIT) {
            let bytes = serde_json::to_vec(&unit).unwrap().len() + 1;
            if bytes > remaining {
                break;
            }
            remaining -= bytes;
            self.units.push(unit);
        }
        self.units_omitted = self
            .unit_count
            .checked_sub(self.units.len())
            .filter(|&n| n > 0);
        self
    }

    pub(crate) fn from_record_capped(record: SnapshotRecord, max_units: Option<usize>) -> Self {
        let mut receipt = Self::receipt(&record);
        if max_units == Some(0) {
            return receipt;
        }
        let limit = max_units.unwrap_or(record.units.len());
        receipt.units = record
            .units
            .into_iter()
            .take(limit)
            .map(|unit| PassageUnitSummary::new(&record.collection, &record.snapshot_id, unit))
            .collect();
        if max_units.is_some() {
            receipt.units_omitted = receipt
                .unit_count
                .checked_sub(receipt.units.len())
                .filter(|&n| n > 0);
        }
        receipt
    }

    pub(crate) fn receipt(record: &SnapshotRecord) -> Self {
        Self {
            citation: document_citation(&record.collection, record.snapshot_id.as_str()),
            collection: record.collection.clone(),
            snapshot_id: record.snapshot_id.clone(),
            content_outcome: record.content_outcome,
            source_bytes: record.source_bytes,
            projected_bytes: record.projected_bytes,
            provenance: record.into(),
            unit_count: record.units.len(),
            units: Vec::new(),
            units_omitted: None,
        }
    }
}

impl From<SnapshotRecord> for CaptureOutput {
    fn from(record: SnapshotRecord) -> Self {
        Self::from_record_capped(record, None)
    }
}

pub async fn capture_public_snapshot(
    ctx: &RuntimeContext,
    collection: &CollectionName,
    url: &str,
    expected_sha256: Option<Sha256Digest>,
    max_collection_bytes: Option<u64>,
    default_mcp_access: McpAccess,
) -> Result<CaptureOutput, EvidenceError> {
    capture_public_snapshot_inner(
        ctx,
        collection,
        url,
        expected_sha256,
        max_collection_bytes,
        default_mcp_access,
        None,
    )
    .await
}

pub async fn capture_public_snapshot_with_unit_limit(
    ctx: &RuntimeContext,
    collection: &CollectionName,
    url: &str,
    expected_sha256: Option<Sha256Digest>,
    max_collection_bytes: Option<u64>,
    default_mcp_access: McpAccess,
    max_unit_summaries: usize,
) -> Result<CaptureOutput, EvidenceError> {
    capture_public_snapshot_inner(
        ctx,
        collection,
        url,
        expected_sha256,
        max_collection_bytes,
        default_mcp_access,
        Some(max_unit_summaries),
    )
    .await
}

async fn capture_public_snapshot_inner(
    ctx: &RuntimeContext,
    collection: &CollectionName,
    url: &str,
    expected_sha256: Option<Sha256Digest>,
    max_collection_bytes: Option<u64>,
    default_mcp_access: McpAccess,
    max_unit_summaries: Option<usize>,
) -> Result<CaptureOutput, EvidenceError> {
    let start = std::time::Instant::now();
    let hist_ticket = ctx.capture_history_ticket_async().await;
    let res = capture_public_snapshot_checked(
        ctx,
        collection,
        url,
        FetchOptions {
            expected_sha256,
            ..Default::default()
        },
        max_collection_bytes,
        CaptureAuthority::Local(default_mcp_access),
        max_unit_summaries,
    )
    .await;
    record_evidence_capture_history(
        ctx,
        hist_ticket,
        url,
        start.elapsed().as_millis() as u64,
        &res,
    )
    .await;
    res.map(|(receipt, _, _)| receipt)
}

/// Fetch once and archive the public canonical projection. The caller's
/// projection can differ from the archived one. Record a single fetch receipt
/// with its citation even if delivery of that projection fails.
pub async fn fetch_with_saved_evidence(
    ctx: &RuntimeContext,
    collection: &CollectionName,
    display_url: &str,
    opts: &fetch::FetchOptions,
) -> Result<fetch::FetchOutput, EvidenceError> {
    let capture_start = std::time::Instant::now();
    let hist_ticket = ctx.capture_history_ticket_async().await;
    let (receipt, acquired, canonical_projected) = capture_public_snapshot_checked(
        ctx,
        collection,
        display_url,
        opts.clone(),
        None,
        CaptureAuthority::LocalExisting,
        Some(0),
    )
    .await?;
    let raw_bytes = acquired.raw_bytes.len() as u64;
    let acq_final_url = acquired.final_url.clone();
    let acq_sha = acquired.acquired_sha256.clone();
    let ev_link = crate::history::EvidenceLinkReceipt {
        collection: receipt.collection.to_string(),
        snapshot_id: receipt.snapshot_id.to_string(),
        citation: receipt.citation.clone(),
    };
    let projected_res = fetch::project_acquired_to_fetch_output(
        ctx,
        acquired,
        Some(canonical_projected),
        &opts.extract,
        capture_start,
    )
    .await;
    let (out, error_kind, timing_ms) = match &projected_res {
        Ok(projected) => (Some(projected), None, projected.timing_ms),
        Err(err) => (
            None,
            Some(err.kind().to_string()),
            capture_start.elapsed().as_millis() as u64,
        ),
    };
    fetch::record_save_evidence_fetch_history(
        ctx,
        fetch::SaveEvidenceHistoryInput {
            out,
            raw_bytes,
            request_url: display_url,
            final_url: Some(&acq_final_url),
            acquired_sha256: Some(&acq_sha),
            evidence: ev_link,
            error_kind,
            timing_ms,
            options: opts,
            history_ticket: hist_ticket,
        },
    )
    .await;
    let mut projected = projected_res?;
    projected.evidence = Some(fetch::SavedEvidenceReceipt {
        collection: receipt.collection.to_string(),
        snapshot_id: receipt.snapshot_id.to_string(),
        citation: receipt.citation,
    });
    Ok(projected)
}

type CapturePreflight =
    std::sync::Arc<dyn Fn(&SnapshotRecord) -> Result<(), EvidenceError> + Send + Sync + 'static>;

enum CaptureAuthority {
    Local(McpAccess),
    LocalExisting,
    Mcp(CapturePreflight),
}

pub(crate) async fn capture_mcp_snapshot(
    ctx: &RuntimeContext,
    collection: &CollectionName,
    url: &str,
    expected_sha256: Option<Sha256Digest>,
    max_collection_bytes: Option<u64>,
    preflight: CapturePreflight,
) -> Result<CaptureOutput, EvidenceError> {
    let start = std::time::Instant::now();
    let hist_ticket = ctx.capture_history_ticket_async().await;
    let res = capture_public_snapshot_checked(
        ctx,
        collection,
        url,
        FetchOptions {
            expected_sha256,
            ..Default::default()
        },
        max_collection_bytes,
        CaptureAuthority::Mcp(preflight),
        None,
    )
    .await;
    record_evidence_capture_history(
        ctx,
        hist_ticket,
        url,
        start.elapsed().as_millis() as u64,
        &res,
    )
    .await;
    res.map(|(receipt, _, _)| receipt)
}

async fn record_evidence_capture_history(
    ctx: &RuntimeContext,
    hist_ticket: crate::history::HistoryTicket,
    url: &str,
    timing_ms: u64,
    res: &Result<
        (
            CaptureOutput,
            crate::fetch::AcquiredRepresentation,
            crate::fetch::ProjectedRepresentation,
        ),
        EvidenceError,
    >,
) {
    if !hist_ticket.is_enabled() {
        return;
    }
    let obs = match res {
        Ok((receipt, acquired, _)) => crate::history::EvidenceCaptureObservation {
            request_url: url.to_string(),
            final_url: Some(acquired.final_url.clone()),
            title: receipt.provenance.title.clone(),
            acquired_sha256: Some(receipt.provenance.acquired_sha256.clone()),
            projected_sha256: Some(receipt.provenance.projected_sha256.clone()),
            timing_ms,
            ok: true,
            evidence: Some(crate::history::EvidenceLinkReceipt {
                collection: receipt.collection.to_string(),
                snapshot_id: receipt.snapshot_id.to_string(),
                citation: receipt.citation.clone(),
            }),
            error_kind: None,
            redirect_urls: acquired.cache_evidence.redirect_urls.clone(),
        },
        Err(err) => crate::history::EvidenceCaptureObservation {
            request_url: url.to_string(),
            timing_ms,
            ok: false,
            error_kind: Some(err.kind().to_string()),
            ..Default::default()
        },
    };
    ctx.record_history_with_ticket_async(hist_ticket, move |rec| rec.record_evidence_capture(&obs))
        .await;
}

fn capture_public_request(
    ctx: &RuntimeContext,
    url: &str,
    options: FetchOptions,
) -> Result<PublicFetchRequest, EvidenceError> {
    // Validate the original render and resource choices before public
    // acquisition forces Cronet. Preserve representation selection and pins.
    PublicFetchRequest::new(
        ctx,
        url,
        FetchOptions {
            extract: CanonicalExtractOptions::canonical().to_extract_options(),
            respect_robots: true,
            no_cache: true,
            ..options
        },
        false,
    )
    .map_err(FetchError::from)
    .map_err(EvidenceError::from)
}

async fn capture_public_snapshot_checked(
    ctx: &RuntimeContext,
    collection: &CollectionName,
    url: &str,
    options: FetchOptions,
    max_collection_bytes: Option<u64>,
    authority: CaptureAuthority,
    max_unit_summaries: Option<usize>,
) -> Result<
    (
        CaptureOutput,
        crate::fetch::AcquiredRepresentation,
        crate::fetch::ProjectedRepresentation,
    ),
    EvidenceError,
> {
    let state_dir = ctx.config.state_dir.clone();
    let (initial_access, required_access, require_existing, is_local_hint) = match &authority {
        CaptureAuthority::Local(access) => (*access, McpAccess::None, false, true),
        CaptureAuthority::LocalExisting => (McpAccess::None, McpAccess::None, true, true),
        CaptureAuthority::Mcp(_) => (McpAccess::None, McpAccess::ReadWrite, true, false),
    };
    let initial = initial_manifest(collection, max_collection_bytes, initial_access)?;
    // Run synchronous `flock` preflight checks off the async/MCP cooperative dispatcher.
    {
        let state_dir_c = state_dir.clone();
        let collection_c = collection.clone();
        ctx.spawn_blocking_tracked(move || -> Result<(), EvidenceError> {
            let check = |manifest: &CollectionManifest| {
                check_budget(manifest, max_collection_bytes)?;
                if manifest.snapshots.len() >= manifest.max_snapshots {
                    return Err(EvidenceError::BudgetExceeded(
                        "collection snapshot limit".into(),
                    ));
                }
                Ok(())
            };
            if !require_existing {
                check_collection_if_present(&state_dir_c, &collection_c, check)?;
            } else {
                let store = existing_store(&state_dir_c, &collection_c, required_access)?;
                let locked = store.lock_collection_with_access(&collection_c, required_access)?;
                check(locked.manifest())?;
                locked.check_write_preflight()?;
            }
            Ok(())
        })
        .await
        .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
    }

    let request = capture_public_request(ctx, url, options)?;
    // Capture always uses the anonymous HTTP transport. CDP is never consulted.
    let hint_collection = is_local_hint.then_some(collection);
    let acquired = fetch::acquire_public_representation_typed(ctx, &request)
        .await
        .map_err(|err| format_capture_error(err, request.url(), hint_collection))?;
    if acquired.content_outcome != ContentOutcome::Complete {
        return Err(EvidenceError::IncompleteDocument(
            acquired.content_outcome.as_str().into(),
        ));
    }
    let projected = fetch::project_representation(
        ctx,
        &acquired.raw_bytes,
        &acquired.recipe,
        acquired.content_type.as_deref(),
        &request.options().extract,
    )
    .await?;
    // Offload synchronous `flock` + fsync commit to a tracked blocking task so
    // MCP ping/cancel/dispatch never stall on a contended collection lock and
    // in-place upgrades wait for the commit to finish before `execve`.
    let collection_c = collection.clone();
    let (record, acquired, projected) = ctx
        .spawn_blocking_tracked(
            move || -> Result<
                (
                    SnapshotRecord,
                    crate::fetch::AcquiredRepresentation,
                    crate::fetch::ProjectedRepresentation,
                ),
                EvidenceError,
            > {
                let check = |manifest: &CollectionManifest| {
                    check_budget(manifest, max_collection_bytes)?;
                    if manifest.snapshots.len() >= manifest.max_snapshots {
                        return Err(EvidenceError::BudgetExceeded(
                            "collection snapshot limit".into(),
                        ));
                    }
                    Ok(())
                };
                let (snapshot, admitted_digest) =
                    CommitSnapshot::public_http(&acquired, &projected);
                let record = match authority {
                    CaptureAuthority::LocalExisting => EvidenceStore::commit_into_existing(
                        &state_dir,
                        &collection_c,
                        snapshot,
                        Some(admitted_digest),
                        check,
                    )?,
                    CaptureAuthority::Local(_) | CaptureAuthority::Mcp(_) => {
                        EvidenceStore::commit_with_initial_manifest(
                            &state_dir,
                            initial,
                            snapshot,
                            Some(admitted_digest),
                            required_access,
                            check,
                            |record| match &authority {
                                CaptureAuthority::Mcp(preflight) => preflight(record),
                                CaptureAuthority::Local(_) | CaptureAuthority::LocalExisting => {
                                    Ok(())
                                }
                            },
                        )?
                    }
                };
                Ok((record, acquired, projected))
            },
        )
        .await
        .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
    Ok((
        CaptureOutput::from_record_capped(record, max_unit_summaries),
        acquired,
        projected,
    ))
}

fn format_capture_error(
    err: FetchError,
    requested_url: &str,
    collection: Option<&CollectionName>,
) -> FetchError {
    if let FetchError::Transport(ref source) = err {
        if let Some(refusal) =
            source.downcast_ref::<crate::transport::PublicCaptureDisallowedError>()
        {
            return FetchError::InvalidInput(capture_refusal_message(
                refusal,
                requested_url,
                collection,
            ));
        }
    }
    err
}

fn capture_refusal_message(
    error: &crate::transport::PublicCaptureDisallowedError,
    requested_url: &str,
    collection: Option<&CollectionName>,
) -> String {
    let (crate::policy::page_cache::PublicCaptureRefusal::SetCookie, Some(name)) =
        (error.refusal, collection)
    else {
        return error.to_string();
    };
    let url = if url::Url::parse(requested_url).is_ok_and(|u| {
        u.fragment().is_none()
            && u.username().is_empty()
            && u.password().is_none()
            && !crate::policy::page_cache::credential_query(&u)
    }) {
        fetch::shell_quote(requested_url)
    } else {
        "<url>".into()
    };
    let mime = error.mime.as_deref().unwrap_or("<mime>");
    format!(
        "public capture refused (set_cookie): response set a cookie; hint: if permitted, pin bytes offline with \
        pleb fetch --raw {url} | pleb evidence import {name} - --url {url} --content-type '{mime}' \
        (add --allow-mcp-exposure only if safe for MCP readers)"
    )
}

#[derive(Debug, Clone)]
pub enum ImportSource {
    Path(PathBuf),
    Stdin,
}

#[derive(Debug)]
pub struct ImportOptions {
    pub source: ImportSource,
    pub url: Option<String>,
    pub content_type: Option<String>,
    pub expected_sha256: Option<Sha256Digest>,
    pub allow_mcp_exposure: bool,
    pub max_collection_bytes: Option<u64>,
}

pub type ImportOutput = CaptureOutput;

pub async fn import_local_snapshot(
    state_dir: &Path,
    pdf_worker_executable: Option<&Path>,
    collection: &CollectionName,
    options: ImportOptions,
) -> Result<ImportOutput, EvidenceError> {
    import_local_snapshot_inner(state_dir, pdf_worker_executable, collection, options, None).await
}

pub async fn import_local_snapshot_with_unit_limit(
    state_dir: &Path,
    pdf_worker_executable: Option<&Path>,
    collection: &CollectionName,
    options: ImportOptions,
    max_unit_summaries: usize,
) -> Result<ImportOutput, EvidenceError> {
    import_local_snapshot_inner(
        state_dir,
        pdf_worker_executable,
        collection,
        options,
        Some(max_unit_summaries),
    )
    .await
}

async fn import_local_snapshot_inner(
    state_dir: &Path,
    pdf_worker_executable: Option<&Path>,
    collection: &CollectionName,
    options: ImportOptions,
    max_unit_summaries: Option<usize>,
) -> Result<ImportOutput, EvidenceError> {
    let check = |manifest: &CollectionManifest| {
        if manifest.mcp_access != McpAccess::None && !options.allow_mcp_exposure {
            return Err(EvidenceError::AccessDenied(
                "importing local files into an MCP-accessible collection requires --allow-mcp-exposure".into(),
            ));
        }
        check_budget(manifest, options.max_collection_bytes)
    };
    let initial = initial_manifest(collection, options.max_collection_bytes, McpAccess::None)?;
    check_collection_if_present(state_dir, collection, check)?;

    let base_url = options.url.as_deref().map(offline_base_url).transpose()?;
    let url_path = base_url.as_ref().map_or("", url::Url::path);
    let extension = match &options.source {
        ImportSource::Path(path) => path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase),
        ImportSource::Stdin => None,
    };
    let mut format_url = base_url.clone().unwrap_or_else(|| {
        url::Url::parse(extract::url::OFFLINE_NO_BASE_URL).expect("static offline URL")
    });
    if let Some(extension) = &extension {
        if url_path.is_empty() || matches!(extension.as_str(), "pdf" | "csv" | "tsv") {
            format_url.set_path(&format!("/document.{extension}"));
        }
    }

    let (raw_bytes, recipe, content_type) = match &options.source {
        ImportSource::Path(path) => read_import(
            open_import(path)?,
            &format_url,
            base_url.as_ref(),
            options.content_type.as_deref(),
            extension.as_deref(),
            url_path,
        )?,
        ImportSource::Stdin => read_import(
            io::stdin().lock(),
            &format_url,
            base_url.as_ref(),
            options.content_type.as_deref(),
            extension.as_deref(),
            url_path,
        )?,
    };
    let admitted_digest = fetch::verify_input_digest(&raw_bytes, options.expected_sha256.as_ref())?;
    if raw_bytes.is_empty() {
        return Err(EvidenceError::InvalidInput("empty import input".into()));
    }
    if recipe != ProjectionRecipe::Pdf {
        if let Some(detected) =
            extract::detect_evidence_binary_content(Some(content_type), &raw_bytes)
        {
            return Err(FetchError::UnsupportedContentType {
                url: "local import".into(),
                content_type: detected,
                byte_count: raw_bytes.len(),
                reason: UnsupportedContentReason::BinaryPayload,
                saved_file: None,
            }
            .into());
        }
    }
    let mut projected = fetch::project_representation_offline(
        pdf_worker_executable,
        &raw_bytes,
        &recipe,
        Some(content_type),
        &CanonicalExtractOptions::canonical().to_extract_options(),
    )
    .await?;
    if matches!(recipe, ProjectionRecipe::Html { .. }) {
        let doc = &mut projected.document;
        fn clean_title(mut title: String) -> Option<String> {
            title.retain(|c| !extract::is_concealed_unicode(c));
            let title = title
                .replace(char::is_control, " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            title
                .chars()
                .any(|c| {
                    !c.is_whitespace()
                        && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}')
                })
                .then_some(title)
        }
        doc.title = doc
            .title
            .take()
            .and_then(clean_title)
            .or_else(|| {
                extract::focus::heading_boundaries(&doc.content)
                    .filter(|h| h.level == 1)
                    .find_map(|h| clean_title(extract::focus::normalize_heading_label(&h.label)))
            })
            .or_else(|| {
                let html = extract::decode_text_bytes_cow(&raw_bytes, Some(content_type));
                if !crate::contains_ascii_ci(html.as_bytes(), b"<title") {
                    return None;
                }
                extract::ParsedHtml::parse(&html)
                    .fallback_titles()
                    .find_map(clean_title)
            });
    }
    let base_url = base_url.as_ref().map(url::Url::as_str);
    let record = EvidenceStore::commit_with_initial_manifest(
        state_dir,
        initial,
        CommitSnapshot {
            origin_kind: OriginKind::LocalImport,
            requested_url: base_url,
            final_url: base_url,
            representation_url: None,
            status_code: None,
            content_type: Some(content_type),
            strategy: "local_import",
            raw_bytes: &raw_bytes,
            recipe: &recipe,
            projected: &projected,
        },
        Some(&admitted_digest),
        McpAccess::None,
        check,
        |_| Ok(()),
    )?;
    Ok(CaptureOutput::from_record_capped(
        record,
        max_unit_summaries,
    ))
}

fn offline_base_url(raw: &str) -> Result<url::Url, EvidenceError> {
    let url = fetch::parse_http_url(raw)
        .map_err(|error| EvidenceError::InvalidInput(error.to_string()))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(EvidenceError::InvalidInput(
            "base URL must not contain userinfo credentials".into(),
        ));
    }
    Ok(url)
}

fn open_import(path: &Path) -> Result<File, EvidenceError> {
    let file = crate::anchored_file::open_path_without_symlinks(path).map_err(|error| {
        EvidenceError::InvalidInput(format!(
            "cannot open import input {}: {error}",
            path.display()
        ))
    })?;
    if !file.metadata()?.is_file() {
        return Err(EvidenceError::InvalidInput(
            "import input must be a regular file".into(),
        ));
    }
    Ok(file)
}

fn read_import<'a>(
    mut reader: impl Read,
    format_url: &url::Url,
    base_url: Option<&url::Url>,
    explicit_content_type: Option<&'a str>,
    extension: Option<&str>,
    url_path: &str,
) -> Result<(Vec<u8>, ProjectionRecipe, &'a str), EvidenceError> {
    const PREFIX_BYTES: u64 = 8 * 1024;
    let mut bytes = Vec::new();
    (&mut reader).take(PREFIX_BYTES).read_to_end(&mut bytes)?;
    let content_type = explicit_content_type.unwrap_or_else(|| {
        fetch::infer_offline_content_type_for_bytes(extension, url_path, &bytes)
    });
    let recipe = fetch::document_recipe(
        &bytes,
        format_url,
        base_url.map(ToString::to_string),
        Some(content_type),
    );
    let cap = if matches!(recipe, ProjectionRecipe::Pdf) {
        DEFAULT_PDF_MAX_RESPONSE_BYTES
    } else {
        DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES
    };
    reader
        .take((cap + 1 - bytes.len()) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(FetchError::ResponseTooLarge {
            url: "local import".into(),
            limit_bytes: cap,
        }
        .into());
    }
    Ok((bytes, recipe, content_type))
}

fn initial_manifest(
    collection: &CollectionName,
    max_collection_bytes: Option<u64>,
    mcp_access: McpAccess,
) -> Result<CollectionManifest, EvidenceError> {
    CollectionManifest::empty(
        collection,
        max_collection_bytes.unwrap_or(DEFAULT_MAX_TOTAL_BYTES),
        DEFAULT_MAX_SNAPSHOTS,
        mcp_access,
    )
}

fn check_budget(
    manifest: &CollectionManifest,
    max_collection_bytes: Option<u64>,
) -> Result<(), EvidenceError> {
    if max_collection_bytes.is_some_and(|bytes| bytes != manifest.max_total_bytes) {
        return Err(EvidenceError::InvalidInput(
            "collection already exists with a different byte budget".into(),
        ));
    }
    Ok(())
}

fn check_collection_if_present(
    state_dir: &Path,
    collection: &CollectionName,
    check: impl FnOnce(&CollectionManifest) -> Result<(), EvidenceError>,
) -> Result<(), EvidenceError> {
    if let Some(store) = EvidenceStore::open_existing(state_dir)? {
        match store.lock_collection(collection) {
            Ok(collection) => {
                check(collection.manifest())?;
                collection.check_write_preflight()?;
            }
            Err(EvidenceError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub(super) fn existing_store(
    state_dir: &Path,
    collection: &CollectionName,
    required_access: McpAccess,
) -> Result<EvidenceStore, EvidenceError> {
    EvidenceStore::open_existing_with_access(state_dir, required_access)?.ok_or_else(|| {
        if required_access == McpAccess::None {
            EvidenceError::NotFound(collection.to_string())
        } else {
            collection_access_denied()
        }
    })
}

fn document_citation(collection: &CollectionName, id: &str) -> String {
    format!("cite:{collection}/{id}#doc")
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ReadOutput {
    /// Plain UI and legacy MCP render this separately. Structured callers
    /// receive it through the existing provenance warning.
    #[serde(skip)]
    pub table_advisory: Option<&'static str>,
    pub citation: String,
    pub collection: CollectionName,
    pub snapshot_id: SnapshotId,
    pub locator: String,
    pub unit_kind: UnitKind,
    pub heading: String,
    pub heading_path: Vec<String>,
    pub alignment_key: String,
    pub byte_start: usize,
    pub byte_end: usize,
    pub cited_bytes: usize,
    pub slice_sha256: String,
    pub offset: usize,
    pub returned_bytes: usize,
    pub truncated: bool,
    pub next_offset: Option<usize>,
    pub content: String,
    pub provenance: Provenance,
    pub integrity: IntegrityReport,
    /// A derived view of the whole cited document, never a re-extraction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structure: Option<StructureView>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CitationOptions {
    pub offset: usize,
    pub max_bytes: Option<usize>,
    pub verify_blob: bool,
    pub structure: Option<StructureSelection>,
}

pub fn read_evidence_citation(
    state_dir: &Path,
    handle: &CitationHandle,
    options: CitationOptions,
) -> Result<ReadOutput, EvidenceError> {
    read_evidence_citation_with_access(state_dir, handle, options, McpAccess::None)
}

pub(crate) fn read_evidence_citation_with_access(
    state_dir: &Path,
    handle: &CitationHandle,
    options: CitationOptions,
    required_access: McpAccess,
) -> Result<ReadOutput, EvidenceError> {
    let CitationOptions {
        offset,
        max_bytes,
        verify_blob,
        structure,
    } = options;
    if structure.is_some() {
        handle.check_structure(offset)?;
    }
    let store = existing_store(state_dir, &handle.collection, required_access)?;
    let locked = store.lock_collection_with_access(&handle.collection, required_access)?;
    let read = locked.read_citation(handle, verify_blob)?;
    let cited = read.passage();
    if offset > cited.len() {
        return Err(EvidenceError::InvalidInput(
            "offset exceeds cited passage length".into(),
        ));
    }
    // Match fetch's forward alignment when an offset lands inside a character.
    let offset = extract::ceil_char_boundary(cited, offset);
    let (structure, content, truncated, next_offset) = if let Some(selector) = structure {
        let source = StructureSource {
            projection: cited,
            index: read.record.structure.as_ref().map(|s| &s.index),
            acquired_sha256: Some(&read.record.acquired_sha256),
            scope: read.record.extract_options.scope,
            extractor_version: &read.record.extractor_version,
            citation: Some(&handle.to_string()),
            incomplete: read.record.completeness_flags.is_some_and(|bits| bits != 0),
        };
        let (view, content) = source.view(selector, max_bytes);
        let truncated = view.incomplete();
        (Some(view), content, truncated, None)
    } else {
        let remaining = &cited[offset..];
        let returned_bytes =
            extract::floor_char_boundary(remaining, max_bytes.unwrap_or(remaining.len()));
        let truncated = returned_bytes < remaining.len();
        let next_offset = (truncated && returned_bytes != 0).then_some(offset + returned_bytes);
        (
            None,
            remaining[..returned_bytes].to_owned(),
            truncated,
            next_offset,
        )
    };
    let locator = handle.locator.to_string();
    let (unit_kind, heading, heading_path, alignment_key) = read.unit.as_ref().map_or_else(
        || {
            (
                UnitKind::Document,
                String::new(),
                Vec::new(),
                locator.clone(),
            )
        },
        |unit| {
            (
                unit.kind,
                unit.heading.clone(),
                unit.heading_path.clone(),
                unit.alignment_key.clone(),
            )
        },
    );
    let slice_sha256 =
        if read.byte_range.start == 0 && cited.len() as u64 == read.record.projected_bytes {
            read.record.projected_sha256.clone()
        } else if let Some(unit) = read
            .unit
            .as_ref()
            .filter(|unit| read.byte_range == (unit.byte_start..unit.byte_end))
        {
            unit.unit_sha256.clone()
        } else {
            sha256_hex(cited.as_bytes())
        };
    let start = read.byte_range.start + offset;
    let mut provenance = Provenance::from(&read.record);
    let table_advisory = (structure.is_none()
        && read.record.structure.as_ref().is_some_and(|saved| {
            saved
                .index
                .needs_table_context(start..start + content.len())
                || saved.index.has_unindexed_rows(&content)
        }))
    .then_some("Table layout may mislead. Check --structure tables on the same #doc citation.");
    if let Some(cue) = table_advisory {
        let warning = provenance.warning.get_or_insert_default();
        if !warning.is_empty() {
            warning.push_str("; ");
        }
        warning.push_str(cue);
    }
    Ok(ReadOutput {
        table_advisory,
        citation: handle.to_string(),
        collection: handle.collection.clone(),
        snapshot_id: handle.snapshot_id.clone(),
        locator,
        unit_kind,
        heading,
        heading_path,
        alignment_key,
        byte_start: read.byte_range.start,
        byte_end: read.byte_range.end,
        cited_bytes: cited.len(),
        slice_sha256,
        offset,
        returned_bytes: content.len(),
        truncated,
        next_offset,
        content,
        structure,
        provenance,
        integrity: read.integrity,
    })
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SnapshotSummary {
    pub title: Option<String>,
    pub unit_count: usize,
    pub origin_kind: OriginKind,
    pub snapshot_id: SnapshotId,
    pub citation: String,
    pub final_url: Option<String>,
    pub acquired_sha256: String,
    pub projected_sha256: String,
    pub bytes_on_disk: u64,
    pub captured_at_unix: u64,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ListOutput {
    Collections {
        collections: Vec<CollectionSummary>,
    },
    Snapshots {
        #[serde(flatten)]
        summary: CollectionSummary,
        snapshots: Vec<SnapshotSummary>,
    },
}

pub fn list_evidence(
    state_dir: &Path,
    collection: Option<&CollectionName>,
) -> Result<ListOutput, EvidenceError> {
    list_evidence_with_access(state_dir, collection, McpAccess::None)
}

pub(crate) fn list_evidence_with_access(
    state_dir: &Path,
    collection: Option<&CollectionName>,
    required_access: McpAccess,
) -> Result<ListOutput, EvidenceError> {
    if let Some(collection) = collection {
        let store = existing_store(state_dir, collection, required_access)?;
        let locked = store.lock_collection_with_access(collection, required_access)?;
        let manifest = locked.manifest();
        let summary = manifest.into();
        let mut snapshots = Vec::with_capacity(manifest.snapshots.len());
        for (id, entry) in &manifest.snapshots {
            crate::work::checkpoint()?;
            let snapshot_id = SnapshotId::parse(id)?;
            let (title, unit_count, origin_kind) = match (entry.unit_count, entry.origin_kind) {
                (Some(count), Some(origin)) => {
                    locked.check_cached_version(&snapshot_id, entry)?;
                    (entry.title.clone(), count, origin)
                }
                _ => {
                    // Only legacy entries need a verified record. Skip damaged
                    // legacy summaries without losing unrelated handles.
                    let record = match locked.read_record(&snapshot_id, entry) {
                        Ok(record) => record,
                        Err(error @ EvidenceError::UnsupportedSchemaVersion { .. }) => {
                            return Err(error)
                        }
                        Err(_) => continue,
                    };
                    (
                        record.title.as_deref().map(super::store::summary_title),
                        record.units.len(),
                        record.origin_kind,
                    )
                }
            };
            snapshots.push(SnapshotSummary {
                title,
                unit_count,
                origin_kind,
                citation: document_citation(collection, id),
                snapshot_id,
                final_url: entry.final_url.clone(),
                acquired_sha256: entry.acquired_sha256.clone(),
                projected_sha256: entry.projected_sha256.clone(),
                bytes_on_disk: entry.bytes_on_disk,
                captured_at_unix: entry.captured_at_unix,
            });
        }
        Ok(ListOutput::Snapshots { summary, snapshots })
    } else {
        let collections =
            match EvidenceStore::open_existing_with_access(state_dir, required_access)? {
                Some(store) => store.list_collections_with_access(required_access)?,
                None => Vec::new(),
            };
        Ok(ListOutput::Collections { collections })
    }
}

#[derive(Debug, Clone)]
pub enum DeleteTarget {
    Snapshot(SnapshotId),
    All,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DeleteOutput {
    pub collection: CollectionName,
    pub deleted_all: bool,
    pub deleted_snapshot_id: Option<SnapshotId>,
    pub remaining_snapshots: usize,
    pub total_bytes: u64,
}

pub fn delete_evidence(
    state_dir: &Path,
    collection: &CollectionName,
    target: DeleteTarget,
) -> Result<DeleteOutput, EvidenceError> {
    let store = EvidenceStore::open_existing(state_dir)?
        .ok_or_else(|| EvidenceError::NotFound(collection.to_string()))?;
    match target {
        DeleteTarget::Snapshot(id) => delete_snapshot(&store, collection, id, McpAccess::None),
        DeleteTarget::All => {
            store.delete_collection(collection)?;
            Ok(DeleteOutput {
                collection: collection.clone(),
                deleted_all: true,
                deleted_snapshot_id: None,
                remaining_snapshots: 0,
                total_bytes: 0,
            })
        }
    }
}

pub(crate) fn delete_mcp_snapshot(
    state_dir: &Path,
    collection: &CollectionName,
    snapshot_id: SnapshotId,
) -> Result<DeleteOutput, EvidenceError> {
    let store = existing_store(state_dir, collection, McpAccess::ReadWrite)?;
    delete_snapshot(&store, collection, snapshot_id, McpAccess::ReadWrite)
}

fn delete_snapshot(
    store: &EvidenceStore,
    collection: &CollectionName,
    snapshot_id: SnapshotId,
    required_access: McpAccess,
) -> Result<DeleteOutput, EvidenceError> {
    let manifest = store.delete_snapshot_with_access(collection, &snapshot_id, required_access)?;
    Ok(DeleteOutput {
        collection: collection.clone(),
        deleted_all: false,
        deleted_snapshot_id: Some(snapshot_id),
        remaining_snapshots: manifest.snapshots.len(),
        total_bytes: manifest.total_bytes,
    })
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct OutlineOutput {
    pub collection: CollectionName,
    pub snapshot_id: SnapshotId,
    pub offset: usize,
    pub unit_count: usize,
    pub units: Vec<PassageUnitSummary>,
}

pub fn outline_snapshot(
    state_dir: &Path,
    reference: super::diff::DiffReference,
    offset: usize,
    limit: usize,
) -> Result<OutlineOutput, EvidenceError> {
    let super::diff::DiffReference::Snapshot {
        collection,
        snapshot_id,
    } = reference
    else {
        return Err(EvidenceError::InvalidInput(
            "outline expects collection/snapshot_id".into(),
        ));
    };
    outline_with_access(
        state_dir,
        collection,
        snapshot_id,
        offset,
        limit,
        McpAccess::None,
    )
}

pub(crate) fn outline_with_access(
    state_dir: &Path,
    collection: CollectionName,
    snapshot_id: SnapshotId,
    offset: usize,
    limit: usize,
    access: McpAccess,
) -> Result<OutlineOutput, EvidenceError> {
    let store = existing_store(state_dir, &collection, access)?;
    let read = store
        .lock_collection_with_access(&collection, access)?
        .read_snapshot_and_projection(&snapshot_id, false)?;
    let unit_count = read.record.units.len();
    let units = read
        .record
        .units
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|unit| PassageUnitSummary::new(&collection, &snapshot_id, unit))
        .collect();
    Ok(OutlineOutput {
        collection,
        snapshot_id,
        offset,
        unit_count,
        units,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct VerifyOutput {
    pub ok: bool,
    pub collections_checked: usize,
    pub snapshots_verified: usize,
    pub blobs_verified: usize,
    pub collections: Vec<CollectionVerifyReport>,
}

/// Offline integrity and schema verification scan over one or all evidence collections.
/// Never creates missing state directories or mutates on-disk archives.
pub fn verify_evidence(
    state_dir: &Path,
    collection: Option<&CollectionName>,
) -> Result<VerifyOutput, EvidenceError> {
    let Some(store) = EvidenceStore::open_existing(state_dir)? else {
        if let Some(name) = collection {
            return Err(EvidenceError::NotFound(name.to_string()));
        }
        return Ok(VerifyOutput {
            ok: true,
            collections_checked: 0,
            snapshots_verified: 0,
            blobs_verified: 0,
            collections: Vec::new(),
        });
    };

    let names = match collection {
        Some(name) => vec![name.clone()],
        None => store.existing_collection_names()?,
    };

    let mut reports = Vec::with_capacity(names.len());
    for name in names {
        match store.lock_collection(&name) {
            Ok(locked) => reports.push(locked.verify_offline()),
            Err(EvidenceError::NotFound(_)) if collection.is_some() => {
                return Err(EvidenceError::NotFound(name.to_string()));
            }
            Err(error) => {
                let schema_version = match &error {
                    EvidenceError::UnsupportedSchemaVersion { found, .. } => Some(*found),
                    _ => None,
                };
                reports.push(CollectionVerifyReport {
                    collection: name,
                    ok: false,
                    schema_version,
                    snapshots_checked: 0,
                    blobs_verified: 0,
                    total_bytes: 0,
                    orphan_files: Vec::new(),
                    issues: vec![VerifyIssue::from_error(None, &error)],
                });
            }
        }
    }

    let ok = reports.iter().all(|r| r.ok);
    let collections_checked = reports.len();
    let snapshots_verified = reports
        .iter()
        .filter(|r| r.ok)
        .map(|r| r.snapshots_checked)
        .sum();
    let blobs_verified = reports.iter().map(|r| r.blobs_verified).sum();
    Ok(VerifyOutput {
        ok,
        collections_checked,
        snapshots_verified,
        blobs_verified,
        collections: reports,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn capture_preserves_negotiation_and_pins_but_validates_public_options() {
        use crate::policy::{RenderMode, SourceMode};
        let state = crate::evidence::tests::StateDirectory::new();
        let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
            state_dir: state.path().to_owned(),
            no_web_bot_auth: true,
            use_daemon: false,
            ..Default::default()
        })
        .unwrap();
        let url = "https://example.org/article";
        for source in [SourceMode::Auto, SourceMode::Literal, SourceMode::Negotiate] {
            let pin: Sha256Digest = sha256_hex(b"content").parse().unwrap();
            let options = FetchOptions {
                source,
                expected_sha256: Some(pin.clone()),
                ..Default::default()
            };
            let request = capture_public_request(&ctx, url, options).unwrap();
            assert_eq!(request.options().source, source);
            assert_eq!(request.options().expected_sha256.as_ref(), Some(&pin));
            assert_eq!(request.options().render, RenderMode::Cronet);
            assert!(request.options().respect_robots && request.options().no_cache);
        }
        let browser = FetchOptions {
            render: RenderMode::Cdp,
            ..Default::default()
        };
        assert_eq!(
            capture_public_request(&ctx, url, browser)
                .unwrap_err()
                .kind(),
            "invalid_input"
        );
    }

    #[test]
    fn refusal_uses_only_the_requested_url_and_validated_mime() {
        use crate::policy::page_cache::PublicCaptureRefusal;
        use crate::transport::PublicCaptureDisallowedError;
        let error = PublicCaptureDisallowedError::new(
            PublicCaptureRefusal::SetCookie,
            Some("text/html; boundary=private"),
        );
        let message = capture_refusal_message(
            &error,
            "https://example.org/a'b?c=1&d=2",
            Some(&"audit".parse().unwrap()),
        );
        assert!(message.contains(
            r"pleb fetch --raw 'https://example.org/a'\''b?c=1&d=2' | pleb evidence import audit -"
        ));
        assert!(message.contains("--content-type 'text/html'") && !message.contains("private"));
        for suffix in ["?access_token=SECRET", "#SECRET"] {
            let hint = capture_refusal_message(
                &error,
                &format!("https://example.org/{suffix}"),
                Some(&"audit".parse().unwrap()),
            );
            assert!(!hint.contains("SECRET") && hint.matches("<url>").count() == 2);
        }
        assert!(!capture_refusal_message(&error, "private", None).contains("private"));
    }
}
