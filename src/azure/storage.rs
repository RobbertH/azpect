//! Read-only Azure Storage **blob** and **queue** inspection (no tables/files).
//!
//! ## Contract (do not change without coordinating with the UI lane)
//!
//! The public functions the UI consumes:
//!
//! - [`list_accounts`] — Resource Graph KQL discovery of storage accounts
//!   across the supplied subscriptions.
//! - [`list_containers`] — ARM control-plane GET that lists blob containers
//!   for one account (no data-plane permissions required).
//! - [`list_blobs`] — Data-plane XML enumeration of one "folder" level of a
//!   container (delimiter listing: virtual directories + the blobs directly
//!   under the prefix), one page at a time (requires `Storage Blob Data
//!   Reader` on the account).
//! - [`preview_blob`] — Data-plane HEAD + optional ranged GET that yields
//!   metadata plus a UTF-8 text preview (or a textual marker for binary
//!   content) for one blob.
//! - [`list_queues`] — ARM control-plane GET for the queue names, plus a
//!   data-plane HEAD per queue for its approximate message count (requires
//!   `Storage Queue Data Reader`; names still list without it).
//! - [`peek_messages`] — Data-plane *peek* of up to 32 messages at the front
//!   of one queue. Peek never dequeues or hides a message.
//!
//! ## Scope decisions worth flagging
//!
//! - **AAD bearer only**: no SAS-token codepath. The bearer audience for the
//!   blob endpoints is `https://storage.azure.com/.default` (see
//!   [`crate::azure::auth::SCOPE_STORAGE`]) — this is distinct from ARM, and a
//!   common 403 failure mode is the identity having only `Reader` on the
//!   account (sufficient for control-plane container listing) but missing
//!   `Storage Blob Data Reader` (required for blob enumeration). The error
//!   message bubbled up from [`list_blobs`] / [`preview_blob`] calls this out
//!   explicitly so the UI can surface it.
//! - **Pagination**: matches `resources.rs` precedent — we cap at 1000 results
//!   per call and `tracing::warn!` if the server signals more.
//! - **Read-only**: no DELETE/PUT codepaths, even stubs. Queue messages are
//!   only ever *peeked* (`peekonly=true`) — never received, which would make
//!   them invisible to the real consumer and bump their dequeue count.

use anyhow::{anyhow, Context};
use chrono::{DateTime, Utc};
use reqwest::header::HeaderMap;
use serde::Deserialize;

use crate::azure::auth::AzureAuth;
use crate::azure::client::{percent_encode_path, ArmClient, StorageClient};

/// Storage account discovered via Resource Graph.
#[derive(Clone, Debug)]
pub struct StorageAccount {
    /// Full ARM resource id.
    pub id: String,
    pub name: String,
    pub resource_group: String,
    pub subscription_id: String,
    pub location: String,
    /// e.g. `StorageV2`, `BlockBlobStorage`.
    pub kind: Option<String>,
    /// SKU name, e.g. `Standard_LRS`, `Standard_GRS`, `Premium_LRS`. Optional
    /// because Resource Graph may omit it on legacy / classic accounts.
    pub sku: Option<String>,
    /// `Hot` / `Cool` (and rarer tiers). Only meaningful on v2 / blob-only
    /// accounts; `None` on premium / classic.
    pub access_tier: Option<String>,
    /// ADLS Gen2 marker (`isHnsEnabled`). Hierarchical namespace.
    pub is_hns_enabled: Option<bool>,
    /// `supportsHttpsTrafficOnly`. Almost always true for modern accounts.
    pub https_only: Option<bool>,
    /// `allowBlobPublicAccess`. `Some(true)` → anonymous public containers
    /// are permitted (account-wide gate); `Some(false)` → blocked; `None` →
    /// the field was absent from the Resource Graph row.
    pub allow_blob_public_access: Option<bool>,
    /// `properties.creationTime` parsed to UTC. `None` if Resource Graph
    /// omitted the field (rare — present on every account I've seen).
    pub created_at: Option<DateTime<Utc>>,
}

/// One container under a storage account.
#[derive(Clone, Debug)]
pub struct BlobContainer {
    pub name: String,
    /// `"None"`, `"Blob"`, `"Container"`, or `None` if the field was absent.
    pub public_access: Option<String>,
    pub last_modified: Option<DateTime<Utc>>,
    pub has_immutability_policy: Option<bool>,
}

/// One blob within a container.
#[derive(Clone, Debug)]
pub struct Blob {
    pub name: String,
    pub size: u64,
    pub content_type: Option<String>,
    pub last_modified: Option<DateTime<Utc>>,
    /// `"BlockBlob"`, `"PageBlob"`, or `"AppendBlob"`.
    pub blob_type: String,
}

/// One page of a delimiter listing — what [`list_blobs`] returns.
///
/// `prefixes` are the virtual directories directly under the requested
/// prefix (full prefix including the trailing `/`, e.g. `events/2026/`);
/// `blobs` are the blobs directly under it (full names, as always). A
/// `Some(next_marker)` means the server has more rows for the same prefix —
/// pass it back to [`list_blobs`] to continue.
#[derive(Clone, Debug, Default)]
pub struct BlobPage {
    pub prefixes: Vec<String>,
    pub blobs: Vec<Blob>,
    pub next_marker: Option<String>,
}

/// Metadata returned by HEAD on a single blob.
#[derive(Clone, Debug)]
pub struct BlobMetadata {
    pub content_type: Option<String>,
    pub content_length: u64,
    pub etag: Option<String>,
    pub last_modified: Option<DateTime<Utc>>,
    pub content_md5: Option<String>,
}

/// Result of walking one container's full blob listing — what the portal's
/// "Calculate size" button on a container computes. Counts *current* base
/// blobs only: snapshots and previous versions are not enumerated, so on an
/// account with versioning or soft delete this can undercount what billing
/// charges for. On an ADLS Gen2 (HNS) account directory placeholders show up
/// as zero-byte blobs and inflate `blob_count` slightly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContainerSize {
    pub blob_count: u64,
    pub total_bytes: u64,
}

impl ContainerSize {
    /// Fold one listing page into the running total.
    pub fn absorb(&mut self, page: &[Blob]) {
        self.blob_count += page.len() as u64;
        self.total_bytes += page.iter().map(|b| b.size).sum::<u64>();
    }
}

/// Per-account aggregated stats sourced from Azure Monitor metrics. Mirrors
/// the "Storage browser → account overview" panel in the Azure portal: a
/// snapshot of container / blob / file / queue / table counts and totals.
///
/// Each field is `Option` because Azure Monitor returns metrics per *service*
/// (blob, file, queue, table). An account that disables one service (or whose
/// signed-in identity lacks the role on that scope) will surface a 4xx for
/// that sub-fetch; we leave the corresponding fields as `None` rather than
/// failing the whole call. The UI renders `—` for missing values.
///
/// All counts/byte fields land via the `Average` aggregation of daily-grain
/// metrics, taking the latest non-stale datapoint. The portal does the same
/// computation, which is why the numbers track 1:1 with the "overview" tile.
#[derive(Clone, Debug, Default)]
pub struct StorageAccountStats {
    pub used_capacity_bytes: Option<u64>,
    pub container_count: Option<u64>,
    pub blob_count: Option<u64>,
    pub blob_capacity_bytes: Option<u64>,
    pub file_share_count: Option<u64>,
    pub file_count: Option<u64>,
    pub file_capacity_bytes: Option<u64>,
    pub queue_count: Option<u64>,
    pub queue_message_count: Option<u64>,
    pub queue_capacity_bytes: Option<u64>,
    pub table_count: Option<u64>,
    pub table_entity_count: Option<u64>,
    pub table_capacity_bytes: Option<u64>,
    /// Latest data-point timestamp across every populated metric — communicates
    /// the freshness lag explicitly so the UI can surface "as of N hours ago".
    /// `None` if no metric returned a point.
    pub as_of: Option<DateTime<Utc>>,
}

/// What the preview path actually decided to return for the body.
#[derive(Clone, Debug)]
pub enum BlobPreviewBody {
    /// Decoded text, already truncated to the caller's `max_bytes`.
    Text(String),
    /// We chose not to fetch the body; `reason` is a short user-facing string
    /// like `"binary content (application/octet-stream, 1.2 MB)"`.
    Binary { reason: String },
}

/// Metadata + body produced by [`preview_blob`].
#[derive(Clone, Debug)]
pub struct BlobPreview {
    pub metadata: BlobMetadata,
    pub body: BlobPreviewBody,
}

/// One queue under a storage account.
#[derive(Clone, Debug)]
pub struct StorageQueue {
    pub name: String,
    /// `x-ms-approximate-messages-count` — never lower than the real count,
    /// and it includes messages currently invisible (in flight / delayed).
    /// `None` when the data-plane lookup failed (see
    /// [`QueueListing::count_error`]).
    pub approximate_message_count: Option<u64>,
}

impl StorageQueue {
    /// Azure Functions (and the WebJobs SDK) move a message that keeps
    /// failing to `<queue>-poison` — a non-empty one is the queue analogue of
    /// a Service Bus dead-letter count.
    pub fn is_poison(&self) -> bool {
        self.name.ends_with("-poison")
    }
}

/// Result of [`list_queues`]: the names come from the control plane, the
/// counts from the data plane, so the second can fail while the first works.
#[derive(Clone, Debug, Default)]
pub struct QueueListing {
    pub queues: Vec<StorageQueue>,
    /// Why message counts are missing — typically a 403 because the identity
    /// has `Reader` but not `Storage Queue Data Reader`.
    pub count_error: Option<String>,
}

/// One message returned by [`peek_messages`].
#[derive(Clone, Debug)]
pub struct QueueMessage {
    pub message_id: String,
    pub insertion_time: Option<DateTime<Utc>>,
    /// `None` when absent; never-expiring messages carry year 9999.
    pub expiration_time: Option<DateTime<Utc>>,
    /// How often the message has been received and not deleted. Above zero
    /// on a peek means a consumer picked it up and failed (or is slow).
    pub dequeue_count: u64,
    /// The body exactly as stored — often base64, see [`Self::decoded_text`].
    pub text: String,
}

impl QueueMessage {
    /// The body base64-decoded, when it is base64 of printable UTF-8. The
    /// Functions queue binding and the v12 SDKs' default encoder store bodies
    /// that way, so the raw text is unreadable. `None` → show [`Self::text`].
    pub fn decoded_text(&self) -> Option<String> {
        use base64::Engine;
        let raw = self.text.trim();
        if raw.is_empty() || !raw.len().is_multiple_of(4) {
            return None;
        }
        let bytes = base64::engine::general_purpose::STANDARD.decode(raw).ok()?;
        let text = String::from_utf8(bytes).ok()?;
        let printable = text
            .chars()
            .all(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'));
        printable.then_some(text)
    }
}

/// Resource Graph KQL for storage accounts. Same body/`subscriptions` envelope
/// as [`super::resources::KQL`]. The extra `sku` / `properties.*` projections
/// feed the metadata columns rendered by `views::storage_accounts` — they
/// piggyback on the existing call so there's no second ARM round-trip.
// Projects the raw `sku` and `properties` dynamic blobs and lets the Rust
// parser dig into them. Earlier versions used KQL `tobool(properties.foo)` to
// produce flat columns, but Resource Graph silently returned null for some
// tenants/account types, leaving every metadata column as `?` in the UI.
// Pulling the whole blob is more defensive and adds negligible bytes per row.
const ACCOUNTS_KQL: &str = r#"
Resources
| where type == 'microsoft.storage/storageaccounts'
| project id, name, type, kind, location, resourceGroup, subscriptionId, sku, properties
| order by name asc
"#;

/// API version used for the ARM control-plane container listing call.
const STORAGE_CONTROL_API_VERSION: &str = "2023-05-01";

/// `maxresults` per list-blobs page for the blobs view. The view follows the
/// continuation marker on demand (scroll to the bottom) rather than walking
/// the whole prefix up front, so a page is a UI unit, not a cap.
pub const LIST_BLOBS_PAGE_SIZE: u32 = 1000;

/// The service maximum for `numofmessages` on a peek.
pub const PEEK_MAX_MESSAGES: u32 = 32;

/// Concurrent data-plane HEADs while filling in queue message counts.
const QUEUE_COUNT_CONCURRENCY: usize = 8;

/// Page size for the container size walk ([`measure_container`]). The
/// service maximum — the walk wants as few round trips as possible and never
/// keeps a page around after summing it.
const SIZE_WALK_PAGE_SIZE: u32 = 5000;

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Enumerate storage accounts across `subscription_ids`. Empty slice → all
/// subscriptions visible to the credential (Resource Graph default scope).
pub async fn list_accounts(
    auth: &AzureAuth,
    subscription_ids: &[String],
) -> anyhow::Result<Vec<StorageAccount>> {
    if auth.is_demo() {
        return Ok(crate::azure::demo::storage_accounts(subscription_ids));
    }
    let client = ArmClient::new(auth.clone())?;

    let body = if subscription_ids.is_empty() {
        serde_json::json!({ "query": ACCOUNTS_KQL })
    } else {
        serde_json::json!({
            "subscriptions": subscription_ids,
            "query": ACCOUNTS_KQL,
        })
    };

    let resp = client
        .post(
            "/providers/Microsoft.ResourceGraph/resources?api-version=2022-10-01",
            &body,
        )
        .await
        .context("resource graph: list storage accounts")?;

    let rows = resp
        .get("data")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("resource graph response missing 'data' array"))?;

    if rows.len() >= 1000 {
        tracing::warn!(
            "resource graph returned {} storage accounts; pagination not implemented in v1",
            rows.len()
        );
    }

    Ok(rows.iter().filter_map(parse_account).collect())
}

/// List blob containers under a storage account via the ARM control plane.
/// Does NOT require any data-plane (`Storage Blob Data Reader`) permissions —
/// `Reader` on the account is sufficient. Container *contents* require
/// data-plane access; see [`list_blobs`].
pub async fn list_containers(
    auth: &AzureAuth,
    account: &StorageAccount,
) -> anyhow::Result<Vec<BlobContainer>> {
    if auth.is_demo() {
        return Ok(crate::azure::demo::storage_containers(account));
    }
    let client = ArmClient::new(auth.clone())?;
    let path = format!(
        "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Storage/storageAccounts/{}/blobServices/default/containers",
        account.subscription_id, account.resource_group, account.name
    );
    let resp = client
        .get(&path, &[("api-version", STORAGE_CONTROL_API_VERSION)])
        .await
        .with_context(|| format!("list containers for storage account '{}'", account.name))?;

    Ok(parse_containers_json(&resp))
}

/// Fetch the per-account stats panel ("Storage browser → account overview" in
/// the portal) for `account`. Issues **five** Azure Monitor metrics calls in
/// parallel — one each at account scope and at the four service scopes (blob,
/// file, queue, table) — and stitches the results into [`StorageAccountStats`].
///
/// Resilience: a sub-service whose call 4xxs (404 = service disabled, 403 =
/// missing data-plane role on that scope, etc.) leaves its fields as `None`
/// instead of failing the whole call. The portal's overview tile renders the
/// same partial state — there's no value in being stricter than the official
/// UI.
///
/// Cache aggressively at the caller: these metrics update at most a few times
/// per day server-side, so re-fetching on every view re-entry is pure waste.
pub async fn fetch_account_overview_stats(
    auth: &AzureAuth,
    account: &StorageAccount,
) -> anyhow::Result<StorageAccountStats> {
    if auth.is_demo() {
        return Ok(crate::azure::demo::storage_overview(account));
    }
    let account_scope = OverviewScope {
        path: account.id.clone(),
        metrics: ACCOUNT_METRICS,
    };
    let blob_scope = OverviewScope {
        path: format!("{}/blobServices/default", account.id),
        metrics: BLOB_METRICS,
    };
    let file_scope = OverviewScope {
        path: format!("{}/fileServices/default", account.id),
        metrics: FILE_METRICS,
    };
    let queue_scope = OverviewScope {
        path: format!("{}/queueServices/default", account.id),
        metrics: QUEUE_METRICS,
    };
    let table_scope = OverviewScope {
        path: format!("{}/tableServices/default", account.id),
        metrics: TABLE_METRICS,
    };

    let client = ArmClient::new(auth.clone())?;
    // Parallel by-scope: five concurrent ARM calls, one per service. We use
    // `tokio::join!` (not `try_join!`) so a 4xx on one scope doesn't poison
    // the rest — the per-scope helper folds errors into `None` values.
    let (acct, blob, file, queue, table) = tokio::join!(
        fetch_overview_metrics(&client, &account_scope),
        fetch_overview_metrics(&client, &blob_scope),
        fetch_overview_metrics(&client, &file_scope),
        fetch_overview_metrics(&client, &queue_scope),
        fetch_overview_metrics(&client, &table_scope),
    );

    let mut stats = StorageAccountStats::default();
    let mut latest: Option<DateTime<Utc>> = None;

    let mut apply = |name: &str, point: (Option<u64>, DateTime<Utc>)| {
        let (value, ts) = point;
        if value.is_none() {
            return;
        }
        match name {
            "UsedCapacity" => stats.used_capacity_bytes = value,
            "ContainerCount" => stats.container_count = value,
            "BlobCount" => stats.blob_count = value,
            "BlobCapacity" => stats.blob_capacity_bytes = value,
            "FileShareCount" => stats.file_share_count = value,
            "FileCount" => stats.file_count = value,
            "FileCapacity" => stats.file_capacity_bytes = value,
            "QueueCount" => stats.queue_count = value,
            "QueueMessageCount" => stats.queue_message_count = value,
            "QueueCapacity" => stats.queue_capacity_bytes = value,
            "TableCount" => stats.table_count = value,
            "TableEntityCount" => stats.table_entity_count = value,
            "TableCapacity" => stats.table_capacity_bytes = value,
            _ => {}
        }
        if let Some(prev) = latest {
            if ts > prev {
                latest = Some(ts);
            }
        } else {
            latest = Some(ts);
        }
    };

    for (scope, result) in [
        (&account_scope, acct),
        (&blob_scope, blob),
        (&file_scope, file),
        (&queue_scope, queue),
        (&table_scope, table),
    ] {
        match result {
            Ok(points) => {
                for (name, point) in points {
                    apply(name, point);
                }
            }
            Err(e) => {
                // A 4xx on any one service tile is expected (e.g. classic
                // accounts without file shares 404 on /fileServices/default).
                // Log and move on — the missing fields render as `—`.
                tracing::debug!(
                    "storage overview: metrics fetch for {} failed: {e:#}",
                    scope.path
                );
            }
        }
    }

    stats.as_of = latest;
    Ok(stats)
}

/// One Azure Monitor scope to query in [`fetch_account_overview_stats`]:
/// either the account itself or one of its sub-service scopes. `metrics`
/// holds the `(physical_name, aggregation)` pairs to request.
struct OverviewScope {
    path: String,
    metrics: &'static [(&'static str, &'static str)],
}

const ACCOUNT_METRICS: &[(&str, &str)] = &[("UsedCapacity", "Average")];
const BLOB_METRICS: &[(&str, &str)] = &[
    ("BlobCount", "Average"),
    ("BlobCapacity", "Average"),
    ("ContainerCount", "Average"),
];
const FILE_METRICS: &[(&str, &str)] = &[
    ("FileCount", "Average"),
    ("FileCapacity", "Average"),
    ("FileShareCount", "Average"),
];
const QUEUE_METRICS: &[(&str, &str)] = &[
    ("QueueCount", "Average"),
    ("QueueMessageCount", "Average"),
    ("QueueCapacity", "Average"),
];
const TABLE_METRICS: &[(&str, &str)] = &[
    ("TableCount", "Average"),
    ("TableEntityCount", "Average"),
    ("TableCapacity", "Average"),
];

/// One parsed Monitor datapoint: the requested metric's canonical name plus
/// `(value, timestamp)`. `value` is `None` only when the response was empty
/// for that series — negative / non-finite numbers are filtered upstream.
type OverviewDatapoint = (&'static str, (Option<u64>, DateTime<Utc>));

/// Single Azure Monitor metrics call for one scope. Returns the latest
/// `(value, timestamp)` per requested metric, with `value = None` for series
/// that came back empty. Whole-call errors propagate so the caller can decide
/// whether to fold them into `None` (partial-success) or surface them.
async fn fetch_overview_metrics(
    client: &ArmClient,
    scope: &OverviewScope,
) -> anyhow::Result<Vec<OverviewDatapoint>> {
    let names = scope
        .metrics
        .iter()
        .map(|(n, _)| *n)
        .collect::<Vec<_>>()
        .join(",");
    let path = format!(
        "{}/providers/Microsoft.Insights/metrics",
        scope.path.trim_end_matches('/')
    );
    let value = client
        .get(
            &path,
            &[
                ("api-version", "2018-01-01"),
                ("metricnames", &names),
                ("aggregation", "Average"),
                // P1D timespan + daily grain matches what the portal shows for
                // capacity / object-count metrics, which only update a few
                // times per day server-side.
                ("timespan", "P1D"),
                ("interval", "PT1H"),
            ],
        )
        .await?;
    Ok(parse_overview_metrics_response(&value, scope.metrics))
}

/// Pluck the latest datapoint per requested metric out of an Azure Monitor
/// response. Returns one entry per *known* requested metric (skips ones that
/// the response omitted entirely or where every datapoint was null). Public
/// for tests.
pub(crate) fn parse_overview_metrics_response(
    value: &serde_json::Value,
    requested: &'static [(&'static str, &'static str)],
) -> Vec<OverviewDatapoint> {
    let mut out = Vec::new();
    let metrics = match value.get("value").and_then(|v| v.as_array()) {
        Some(a) => a,
        None => return out,
    };

    for m in metrics {
        let name = m
            .get("name")
            .and_then(|n| n.get("value"))
            .and_then(|n| n.as_str())
            .unwrap_or("");
        // Resolve the canonical &'static str so the caller can match on it.
        let Some((known, _agg)) = requested.iter().find(|(n, _)| *n == name) else {
            continue;
        };
        let timeseries = m
            .get("timeseries")
            .and_then(|t| t.as_array())
            .and_then(|a| a.first());
        let Some(ts) = timeseries else { continue };
        let data = match ts.get("data").and_then(|d| d.as_array()) {
            Some(d) => d,
            None => continue,
        };
        // Walk newest → oldest, take the first datapoint with a real value.
        // Some metrics return a window with a stale tail of nulls (capacity
        // updates lag the bucket boundary); we don't want to display 0 in
        // those cases.
        // Walk newest → oldest, take the first datapoint with a real *and*
        // physically meaningful value. Capacity / count metrics can never be
        // negative — if Monitor returns one (or NaN / infinity), treat the
        // point as missing so the UI shows `—` rather than 0 or a wrapped
        // u64 cast to "16 EB".
        let latest = data.iter().rev().find_map(|pt| {
            let ts_str = pt.get("timeStamp").and_then(|t| t.as_str())?;
            let ts = DateTime::parse_from_rfc3339(ts_str)
                .ok()?
                .with_timezone(&Utc);
            let v = pt.get("average").and_then(|x| x.as_f64())?;
            if !v.is_finite() || v < 0.0 {
                return None;
            }
            Some((v, ts))
        });
        if let Some((v, ts)) = latest {
            out.push((*known, (Some(v.round() as u64), ts)));
        }
    }

    out
}

/// List one folder level of `container` for `account_name` via the data
/// plane: a `delimiter=/` listing under `prefix` (`""` for the container
/// root), which yields the virtual directories directly below it plus the
/// blobs directly below it.
///
/// Pagination: one page of [`LIST_BLOBS_PAGE_SIZE`] rows per call. When the
/// result carries a `next_marker`, call again with it as `marker` to fetch
/// the following page for the same prefix. Azure counts prefixes and blobs
/// together towards `maxresults`.
pub async fn list_blobs(
    auth: &AzureAuth,
    account_name: &str,
    container: &str,
    prefix: &str,
    marker: Option<&str>,
) -> anyhow::Result<BlobPage> {
    if auth.is_demo() {
        return Ok(crate::azure::demo::storage_blobs(
            account_name,
            container,
            prefix,
            marker,
        ));
    }
    let client = StorageClient::new(auth.clone())?;
    let mut url = format!(
        "https://{account_name}.blob.core.windows.net/{container}?restype=container&comp=list&delimiter=%2F&maxresults={LIST_BLOBS_PAGE_SIZE}"
    );
    if !prefix.is_empty() {
        url.push_str("&prefix=");
        url.push_str(&percent_encode_path(prefix));
    }
    if let Some(m) = marker.filter(|m| !m.is_empty()) {
        url.push_str("&marker=");
        url.push_str(&percent_encode_path(m));
    }

    let body = client
        .get_xml(&url)
        .await
        .map_err(|e| classify_data_plane_error(account_name, e))?;

    if body.trim().is_empty() {
        return Ok(BlobPage::default());
    }

    parse_list_blobs_page(&body)
}

/// Walk the *entire* blob listing of `container` page by page and sum it —
/// the on-demand "calculate size" behind the containers view's SIZE column.
///
/// Azure exposes no per-container capacity figure (the `BlobCapacity` metric
/// only splits by tier / blob type), so enumeration is the only exact route.
/// A container with millions of blobs means thousands of pages; `on_page`
/// fires with the running total after each one so the UI can show progress
/// rather than a spinner, and the caller is expected to run this off the UI
/// thread. Pages are summed and dropped — memory stays flat however large the
/// container is.
pub async fn measure_container(
    auth: &AzureAuth,
    account_name: &str,
    container: &str,
    mut on_page: impl FnMut(ContainerSize),
) -> anyhow::Result<ContainerSize> {
    if auth.is_demo() {
        return Ok(crate::azure::demo::storage_container_size(
            account_name,
            container,
        ));
    }
    let client = StorageClient::new(auth.clone())?;
    let base = format!(
        "https://{account_name}.blob.core.windows.net/{container}?restype=container&comp=list&maxresults={SIZE_WALK_PAGE_SIZE}"
    );
    let mut total = ContainerSize::default();
    let mut marker: Option<String> = None;
    loop {
        let mut url = base.clone();
        if let Some(m) = marker.as_deref() {
            url.push_str("&marker=");
            url.push_str(&percent_encode_path(m));
        }
        let body = client
            .get_xml(&url)
            .await
            .map_err(|e| classify_data_plane_error(account_name, e))?;
        if body.trim().is_empty() {
            break;
        }
        let page = parse_list_blobs_page(&body)?;
        total.absorb(&page.blobs);
        on_page(total);
        match page.next_marker {
            Some(m) => marker = Some(m),
            None => break,
        }
    }
    Ok(total)
}

/// Fetch metadata + a bounded preview body for one blob.
///
/// Decision rule for the body:
///   - Textual MIME (`text/*`, `application/json`, `application/xml`,
///     `application/javascript`) → fetch up to `max_bytes`, decode UTF-8 lossy.
///   - Never-text MIME (`image/*`, `video/*`, `audio/*`, `font/*`) → return a
///     `Binary { reason }` marker without touching the body.
///   - Anything else (missing, `application/octet-stream`, the
///     `application/vnd.ms-excel` a CSV upload often gets, …) → fetch the same
///     head and show it if the bytes themselves look like text.
pub async fn preview_blob(
    auth: &AzureAuth,
    account_name: &str,
    container: &str,
    blob: &str,
    max_bytes: u64,
) -> anyhow::Result<BlobPreview> {
    if auth.is_demo() {
        return Ok(crate::azure::demo::blob_preview(
            account_name,
            container,
            blob,
        ));
    }
    let client = StorageClient::new(auth.clone())?;
    let url = format!(
        "https://{account_name}.blob.core.windows.net/{container}/{}",
        percent_encode_path(blob)
    );

    let headers = client
        .head(&url)
        .await
        .map_err(|e| classify_data_plane_error(account_name, e))?;

    let metadata = parse_blob_metadata(&headers);

    let binary = |metadata: BlobMetadata| {
        let reason = format!(
            "binary content ({}, {})",
            metadata.content_type.as_deref().unwrap_or("unknown type"),
            human_bytes(metadata.content_length),
        );
        BlobPreview {
            metadata,
            body: BlobPreviewBody::Binary { reason },
        }
    };

    let kind = classify_content_type(metadata.content_type.as_deref());
    if kind == ContentKind::Binary {
        return Ok(binary(metadata));
    }
    if metadata.content_length == 0 {
        // A ranged GET on an empty blob answers 416; nothing to fetch anyway.
        return Ok(BlobPreview {
            metadata,
            body: BlobPreviewBody::Text(String::new()),
        });
    }

    let end = max_bytes.saturating_sub(1);
    let range = format!("bytes=0-{end}");
    let bytes = client
        .get_bytes_range(&url, &range)
        .await
        .map_err(|e| classify_data_plane_error(account_name, e))?;
    let truncated = metadata.content_length > bytes.len() as u64;
    let mut text = match kind {
        ContentKind::Text => String::from_utf8_lossy(&bytes).into_owned(),
        // Content type says nothing useful (`application/octet-stream`,
        // `application/vnd.ms-excel` for an uploaded CSV, …): trust the bytes.
        _ => match sniff_text(&bytes, truncated) {
            Some(text) => text,
            None => return Ok(binary(metadata)),
        },
    };
    if text.len() as u64 > max_bytes {
        // Lossy decoding can produce a longer string (replacement chars are
        // 3 bytes each); honour the caller's cap.
        let mut end = max_bytes as usize;
        while !text.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        text.truncate(end);
    }
    Ok(BlobPreview {
        metadata,
        body: BlobPreviewBody::Text(text),
    })
}

/// List the queues under `account` with their approximate message counts.
///
/// Names come from the ARM control plane (`Reader` suffices, like
/// [`list_containers`]). Counts need one data-plane HEAD per queue, which
/// requires `Storage Queue Data Reader`: the first queue is probed alone and,
/// if that fails (missing role, firewalled account), the rest are skipped and
/// the listing carries the reason in [`QueueListing::count_error`] instead of
/// failing outright.
pub async fn list_queues(
    auth: &AzureAuth,
    account: &StorageAccount,
) -> anyhow::Result<QueueListing> {
    if auth.is_demo() {
        return Ok(crate::azure::demo::storage_queues(account));
    }
    use futures::StreamExt;

    let arm = ArmClient::new(auth.clone())?;
    let path = format!(
        "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Storage/storageAccounts/{}/queueServices/default/queues",
        account.subscription_id, account.resource_group, account.name
    );
    let resp = arm
        .get(&path, &[("api-version", STORAGE_CONTROL_API_VERSION)])
        .await
        .with_context(|| format!("list queues for storage account '{}'", account.name))?;
    if resp.get("nextLink").and_then(|v| v.as_str()).is_some() {
        tracing::warn!(
            "list-queues for '{}' returned a nextLink; pagination not implemented in v1",
            account.name
        );
    }
    let mut queues = parse_queues_json(&resp);

    let Some(first) = queues.first() else {
        return Ok(QueueListing::default());
    };
    let data = StorageClient::new(auth.clone())?;
    let probe = queue_message_count(&data, &account.name, &first.name).await;
    let count_error = match probe {
        Ok(n) => {
            queues[0].approximate_message_count = Some(n);
            // Owned names: a stream over `&StorageQueue` trips the
            // higher-ranked lifetime check once this future is `tokio::spawn`ed.
            let names: Vec<String> = queues[1..].iter().map(|q| q.name.clone()).collect();
            let (data, account_name) = (&data, account.name.as_str());
            let rest: Vec<anyhow::Result<u64>> = futures::stream::iter(names)
                .map(|name| async move { queue_message_count(data, account_name, &name).await })
                .buffered(QUEUE_COUNT_CONCURRENCY)
                .collect()
                .await;
            let mut first_err = None;
            for (q, r) in queues[1..].iter_mut().zip(rest) {
                match r {
                    Ok(n) => q.approximate_message_count = Some(n),
                    Err(e) => {
                        first_err.get_or_insert_with(|| format!("{e:#}"));
                    }
                }
            }
            first_err
        }
        Err(e) => Some(format!("{e:#}")),
    };
    Ok(QueueListing {
        queues,
        count_error,
    })
}

/// Data-plane `HEAD {queue}?comp=metadata`; the count rides in the
/// `x-ms-approximate-messages-count` response header.
async fn queue_message_count(
    client: &StorageClient,
    account_name: &str,
    queue: &str,
) -> anyhow::Result<u64> {
    let url = format!("https://{account_name}.queue.core.windows.net/{queue}?comp=metadata");
    let headers = client
        .head(&url)
        .await
        .map_err(|e| classify_queue_error(account_name, e))?;
    headers
        .get("x-ms-approximate-messages-count")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .ok_or_else(|| anyhow!("queue '{queue}': response had no approximate message count"))
}

/// Peek up to [`PEEK_MAX_MESSAGES`] messages from the front of `queue`.
///
/// Peek is the read-only primitive: no visibility timeout is set, the dequeue
/// count is untouched, and the consumer never notices. The flip side is that
/// it only sees *visible* messages — ones a consumer is processing right now,
/// or that were enqueued with an initial delay, are skipped.
pub async fn peek_messages(
    auth: &AzureAuth,
    account_name: &str,
    queue: &str,
) -> anyhow::Result<Vec<QueueMessage>> {
    if auth.is_demo() {
        return Ok(crate::azure::demo::storage_queue_messages(
            account_name,
            queue,
        ));
    }
    let client = StorageClient::new(auth.clone())?;
    let url = format!(
        "https://{account_name}.queue.core.windows.net/{queue}/messages?peekonly=true&numofmessages={PEEK_MAX_MESSAGES}"
    );
    let body = client
        .get_xml(&url)
        .await
        .map_err(|e| classify_queue_error(account_name, e))?;
    if body.trim().is_empty() {
        return Ok(Vec::new());
    }
    parse_peek_messages_xml(&body)
}

// ---------------------------------------------------------------------------
// Parsers — JSON
// ---------------------------------------------------------------------------

/// Pull a boolean out of a JSON value that might be `true` / `false`, the
/// strings `"true"` / `"false"` (case-insensitive), or `null`. Resource Graph
/// has been observed to surface storage-account boolean properties in either
/// of the first two shapes depending on the resource type / tenant.
fn extract_bool(v: &serde_json::Value) -> Option<bool> {
    if let Some(b) = v.as_bool() {
        return Some(b);
    }
    if let Some(s) = v.as_str() {
        match s.to_ascii_lowercase().as_str() {
            "true" => return Some(true),
            "false" => return Some(false),
            _ => return None,
        }
    }
    None
}

fn parse_account(v: &serde_json::Value) -> Option<StorageAccount> {
    let ty = v.get("type")?.as_str()?.to_lowercase();
    if ty != "microsoft.storage/storageaccounts" {
        return None;
    }
    let id = v.get("id")?.as_str()?.to_string();
    let name = v
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    let resource_group = v
        .get("resourceGroup")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    let subscription_id = v
        .get("subscriptionId")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    let location = v
        .get("location")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    let kind = v
        .get("kind")
        .and_then(|n| n.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let props = v.get("properties");
    let sku = v
        .get("sku")
        .and_then(|s| s.get("name"))
        .and_then(|n| n.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let access_tier = props
        .and_then(|p| p.get("accessTier"))
        .and_then(|n| n.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let is_hns_enabled = props
        .and_then(|p| p.get("isHnsEnabled"))
        .and_then(extract_bool);
    let https_only = props
        .and_then(|p| p.get("supportsHttpsTrafficOnly"))
        .and_then(extract_bool);
    let allow_blob_public_access = props
        .and_then(|p| p.get("allowBlobPublicAccess"))
        .and_then(extract_bool);
    let created_at = props
        .and_then(|p| p.get("creationTime"))
        .and_then(|n| n.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc));
    Some(StorageAccount {
        id,
        name,
        resource_group,
        subscription_id,
        location,
        kind,
        sku,
        access_tier,
        is_hns_enabled,
        https_only,
        allow_blob_public_access,
        created_at,
    })
}

/// Public for tests — parses the ARM `value: []` response from the
/// list-containers endpoint.
pub(crate) fn parse_containers_json(v: &serde_json::Value) -> Vec<BlobContainer> {
    let Some(items) = v.get("value").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let name = item
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                return None;
            }
            let props = item.get("properties");
            let public_access = props
                .and_then(|p| p.get("publicAccess"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let last_modified = props
                .and_then(|p| p.get("lastModifiedTime"))
                .and_then(|v| v.as_str())
                .and_then(parse_rfc3339);
            let has_immutability_policy = props
                .and_then(|p| p.get("hasImmutabilityPolicy"))
                .and_then(|v| v.as_bool());
            Some(BlobContainer {
                name,
                public_access,
                last_modified,
                has_immutability_policy,
            })
        })
        .collect()
}

/// Public for tests — parses the ARM `value: []` response from the
/// list-queues endpoint. Counts are left `None`; the data plane fills them.
pub(crate) fn parse_queues_json(v: &serde_json::Value) -> Vec<StorageQueue> {
    let Some(items) = v.get("value").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let name = item.get("name").and_then(|n| n.as_str())?;
            (!name.is_empty()).then(|| StorageQueue {
                name: name.to_string(),
                approximate_message_count: None,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Parsers — XML (list_blobs)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct XmlEnumerationResults {
    #[serde(rename = "Blobs", default)]
    blobs: XmlBlobs,
    #[serde(rename = "NextMarker", default)]
    next_marker: String,
}

#[derive(Debug, Default, Deserialize)]
struct XmlBlobs {
    #[serde(rename = "Blob", default)]
    blob: Vec<XmlBlob>,
    /// Virtual directories — only present on `delimiter` listings.
    #[serde(rename = "BlobPrefix", default)]
    blob_prefix: Vec<XmlBlobPrefix>,
}

#[derive(Debug, Deserialize)]
struct XmlBlobPrefix {
    #[serde(rename = "Name")]
    name: String,
}

#[derive(Debug, Deserialize)]
struct XmlBlob {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Properties", default)]
    properties: XmlBlobProperties,
}

#[derive(Debug, Default, Deserialize)]
struct XmlBlobProperties {
    #[serde(rename = "Content-Length", default)]
    content_length: Option<u64>,
    #[serde(rename = "Content-Type", default)]
    content_type: Option<String>,
    #[serde(rename = "Last-Modified", default)]
    last_modified: Option<String>,
    #[serde(rename = "BlobType", default)]
    blob_type: Option<String>,
}

/// Parse one list-blobs page into its virtual directories, its rows and the
/// continuation marker (`None` when this was the last page). Public for
/// tests.
pub(crate) fn parse_list_blobs_page(body: &str) -> anyhow::Result<BlobPage> {
    let parsed: XmlEnumerationResults =
        quick_xml::de::from_str(body).map_err(|e| anyhow!("parse list-blobs xml: {e}"))?;

    let next_marker = Some(parsed.next_marker).filter(|m| !m.is_empty());
    let prefixes = parsed
        .blobs
        .blob_prefix
        .into_iter()
        .map(|p| p.name)
        .collect();
    let blobs = parsed
        .blobs
        .blob
        .into_iter()
        .map(|b| {
            let last_modified = b
                .properties
                .last_modified
                .as_deref()
                .and_then(parse_http_date);
            Blob {
                name: b.name,
                size: b.properties.content_length.unwrap_or(0),
                content_type: b.properties.content_type.filter(|s| !s.is_empty()),
                last_modified,
                blob_type: b.properties.blob_type.unwrap_or_default(),
            }
        })
        .collect();
    Ok(BlobPage {
        prefixes,
        blobs,
        next_marker,
    })
}

// ---------------------------------------------------------------------------
// Parsers — XML (peek_messages)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct XmlQueueMessagesList {
    #[serde(rename = "QueueMessage", default)]
    messages: Vec<XmlQueueMessage>,
}

#[derive(Debug, Deserialize)]
struct XmlQueueMessage {
    #[serde(rename = "MessageId", default)]
    message_id: String,
    #[serde(rename = "InsertionTime", default)]
    insertion_time: Option<String>,
    #[serde(rename = "ExpirationTime", default)]
    expiration_time: Option<String>,
    #[serde(rename = "DequeueCount", default)]
    dequeue_count: Option<u64>,
    #[serde(rename = "MessageText", default)]
    message_text: Option<String>,
}

/// Public for tests — parses the `QueueMessagesList` body of a peek.
pub(crate) fn parse_peek_messages_xml(body: &str) -> anyhow::Result<Vec<QueueMessage>> {
    let parsed: XmlQueueMessagesList =
        quick_xml::de::from_str(body).map_err(|e| anyhow!("parse peek-messages xml: {e}"))?;
    Ok(parsed
        .messages
        .into_iter()
        .map(|m| QueueMessage {
            message_id: m.message_id,
            insertion_time: m.insertion_time.as_deref().and_then(parse_http_date),
            expiration_time: m.expiration_time.as_deref().and_then(parse_http_date),
            dequeue_count: m.dequeue_count.unwrap_or(0),
            text: m.message_text.unwrap_or_default(),
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Parsers — HEAD headers
// ---------------------------------------------------------------------------

fn parse_blob_metadata(headers: &HeaderMap) -> BlobMetadata {
    let content_length = headers
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let content_type = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let etag = headers
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let last_modified = headers
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_http_date);
    let content_md5 = headers
        .get("content-md5")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    BlobMetadata {
        content_type,
        content_length,
        etag,
        last_modified,
        content_md5,
    }
}

// ---------------------------------------------------------------------------
// Error classification
// ---------------------------------------------------------------------------

/// Convert raw transport errors into a clearer, role-aware message for the UI.
fn classify_data_plane_error(account_name: &str, e: anyhow::Error) -> anyhow::Error {
    classify_service_error(account_name, "blob", "Storage Blob Data Reader", e)
}

/// [`classify_data_plane_error`] for the queue endpoint.
fn classify_queue_error(account_name: &str, e: anyhow::Error) -> anyhow::Error {
    classify_service_error(account_name, "queue", "Storage Queue Data Reader", e)
}

/// Shared body of the per-service classifiers: `service` is the endpoint's
/// subdomain (`blob`, `queue`) and `role` the data-plane role it needs.
fn classify_service_error(
    account_name: &str,
    service: &str,
    role: &str,
    e: anyhow::Error,
) -> anyhow::Error {
    let msg = format!("{e}");
    let lower = msg.to_lowercase();
    if msg.contains("azure api error 403") || lower.contains(" 403 ") || lower.contains("forbidden")
    {
        // Keep the service's own error code: it separates a missing role
        // (`AuthorizationPermissionMismatch`) from a network rule
        // (`AuthorizationFailure`) or a rejected token (`AuthenticationFailed`).
        let code = xml_tag(&msg, "Code")
            .map(|c| format!(" ({c})"))
            .unwrap_or_default();
        return anyhow!(
            "403 from storage data plane{code}: identity likely lacks '{role}' role \
             on account '{account_name}' (or the account's firewall blocks this network). \
             Control-plane access (Reader) is not sufficient for {service} data."
        );
    }
    if lower.contains("dns")
        || lower.contains("failed to lookup")
        || lower.contains("no such host")
        || lower.contains("name or service not known")
    {
        return anyhow!(
            "DNS lookup failed for '{account_name}.{service}.core.windows.net' — does the storage \
             account '{account_name}' exist (or is it firewalled to a private endpoint)? \
             underlying error: {msg}"
        );
    }
    e
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Text of the first `<tag>…</tag>` element in an XML error body, if any.
fn xml_tag<'a>(body: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let start = body.find(&open)? + open.len();
    let end = body[start..].find(&format!("</{tag}>"))?;
    Some(body[start..start + end].trim()).filter(|s| !s.is_empty())
}

fn parse_rfc3339(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Azure storage XML returns RFC1123 timestamps (e.g.
/// `Wed, 18 May 2026 12:00:00 GMT`); HEAD's `Last-Modified` is the same.
fn parse_http_date(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc2822(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|| parse_rfc3339(s))
}

/// What a blob's declared content type tells us about previewing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentKind {
    /// Declared textual: preview without second-guessing.
    Text,
    /// Declared as a media type that is never text: don't fetch the body.
    Binary,
    /// Missing or generic: fetch the head of the blob and [`sniff_text`] it.
    Unknown,
}

fn classify_content_type(content_type: Option<&str>) -> ContentKind {
    const TEXT_PREFIXES: &[&str] = &[
        "text/",
        "application/json",
        "application/xml",
        "application/javascript",
    ];
    const BINARY_PREFIXES: &[&str] = &["image/", "video/", "audio/", "font/"];
    let Some(ct) = content_type else {
        return ContentKind::Unknown;
    };
    let lower = ct.to_ascii_lowercase();
    if TEXT_PREFIXES.iter().any(|p| lower.starts_with(p)) || lower == "image/svg+xml" {
        ContentKind::Text
    } else if BINARY_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        ContentKind::Binary
    } else {
        ContentKind::Unknown
    }
}

/// Decode `bytes` if they look like text, `None` if they look binary.
/// Accepts UTF-16 with a BOM (Excel's "Unicode text" export) and UTF-8
/// without NULs or other stray control bytes. `truncated` means `bytes` is
/// only the head of the blob, so a multi-byte char cut off at the very end is
/// tolerated.
fn sniff_text(bytes: &[u8], truncated: bool) -> Option<String> {
    if let Some(le) = match bytes {
        [0xFF, 0xFE, ..] => Some(true),
        [0xFE, 0xFF, ..] => Some(false),
        _ => None,
    } {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| {
                if le {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            })
            .collect();
        return Some(String::from_utf16_lossy(&units));
    }
    let valid = match std::str::from_utf8(bytes) {
        Ok(s) => s,
        // `error_len() == None` = input ended mid-character.
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&bytes[..e.valid_up_to()]).ok()?
        }
        Err(_) => return None,
    };
    let is_binary_control = |c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t' | '\x0C');
    if valid.chars().any(is_binary_control) {
        return None;
    }
    Some(valid.trim_start_matches('\u{FEFF}').to_string())
}

pub(crate) fn human_bytes(n: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if n >= GB {
        format!("{:.1} GB", n as f64 / GB as f64)
    } else if n >= MB {
        format!("{:.1} MB", n as f64 / MB as f64)
    } else if n >= KB {
        format!("{:.1} KB", n as f64 / KB as f64)
    } else {
        format!("{n} B")
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_storage_account_row() {
        let row = json!({
            "id": "/subscriptions/sub1/resourceGroups/rg1/providers/Microsoft.Storage/storageAccounts/mystg",
            "name": "mystg",
            "type": "microsoft.storage/storageaccounts",
            "kind": "StorageV2",
            "location": "westeurope",
            "resourceGroup": "rg1",
            "subscriptionId": "sub1"
        });
        let acct = parse_account(&row).expect("expected an account");
        assert_eq!(acct.name, "mystg");
        assert_eq!(acct.resource_group, "rg1");
        assert_eq!(acct.subscription_id, "sub1");
        assert_eq!(acct.location, "westeurope");
        assert_eq!(acct.kind.as_deref(), Some("StorageV2"));
        // Metadata fields are absent in this fixture → all `None`.
        assert_eq!(acct.sku, None);
        assert_eq!(acct.access_tier, None);
        assert_eq!(acct.is_hns_enabled, None);
        assert_eq!(acct.https_only, None);
        assert_eq!(acct.allow_blob_public_access, None);
    }

    #[test]
    fn parses_storage_account_metadata_columns() {
        // Shape Resource Graph actually returns: `sku` is `{name, tier}` and
        // metadata booleans live under `properties`.
        let full = json!({
            "id": "/subscriptions/s/resourceGroups/rg/providers/Microsoft.Storage/storageAccounts/full",
            "name": "full",
            "type": "microsoft.storage/storageaccounts",
            "kind": "StorageV2",
            "location": "westeurope",
            "resourceGroup": "rg",
            "subscriptionId": "s",
            "sku": { "name": "Standard_GRS", "tier": "Standard" },
            "properties": {
                "accessTier": "Hot",
                "isHnsEnabled": true,
                "supportsHttpsTrafficOnly": true,
                "allowBlobPublicAccess": false,
            }
        });
        let acct = parse_account(&full).expect("expected an account");
        assert_eq!(acct.sku.as_deref(), Some("Standard_GRS"));
        assert_eq!(acct.access_tier.as_deref(), Some("Hot"));
        assert_eq!(acct.is_hns_enabled, Some(true));
        assert_eq!(acct.https_only, Some(true));
        assert_eq!(acct.allow_blob_public_access, Some(false));

        // Same shape but with string booleans — Resource Graph has been
        // observed surfacing these as strings on some tenants.
        let stringy = json!({
            "id": "/subscriptions/s/resourceGroups/rg/providers/Microsoft.Storage/storageAccounts/stringy",
            "name": "stringy",
            "type": "microsoft.storage/storageaccounts",
            "kind": "StorageV2",
            "location": "westeurope",
            "resourceGroup": "rg",
            "subscriptionId": "s",
            "sku": { "name": "Standard_LRS" },
            "properties": {
                "accessTier": "Cool",
                "isHnsEnabled": "false",
                "supportsHttpsTrafficOnly": "True",
                "allowBlobPublicAccess": "FALSE",
            }
        });
        let acct = parse_account(&stringy).expect("expected an account");
        assert_eq!(acct.is_hns_enabled, Some(false));
        assert_eq!(acct.https_only, Some(true));
        assert_eq!(acct.allow_blob_public_access, Some(false));

        // Properties bag entirely missing → all metadata None, account still parses.
        let bare = json!({
            "id": "/subscriptions/s/resourceGroups/rg/providers/Microsoft.Storage/storageAccounts/bare",
            "name": "bare",
            "type": "microsoft.storage/storageaccounts",
            "kind": "Storage",
            "location": "westeurope",
            "resourceGroup": "rg",
            "subscriptionId": "s",
        });
        let acct = parse_account(&bare).expect("expected an account");
        assert_eq!(acct.sku, None);
        assert_eq!(acct.access_tier, None);
        assert_eq!(acct.is_hns_enabled, None);
        assert_eq!(acct.https_only, None);
        assert_eq!(acct.allow_blob_public_access, None);
    }

    #[test]
    fn skips_non_storage_rows_in_account_parser() {
        let row = json!({
            "id": "/subscriptions/x/resourceGroups/y/providers/Microsoft.Web/sites/z",
            "name": "z",
            "type": "microsoft.web/sites",
            "kind": "functionapp",
            "location": "westeurope",
            "resourceGroup": "y",
            "subscriptionId": "x"
        });
        assert!(parse_account(&row).is_none());
    }

    #[test]
    fn parses_list_containers_json() {
        // Trimmed-down ARM response shape from
        // `/blobServices/default/containers?api-version=2023-05-01`.
        let payload = json!({
            "value": [
                {
                    "id": "/subscriptions/s/resourceGroups/r/providers/Microsoft.Storage/storageAccounts/a/blobServices/default/containers/logs",
                    "name": "logs",
                    "type": "Microsoft.Storage/storageAccounts/blobServices/containers",
                    "properties": {
                        "publicAccess": "None",
                        "lastModifiedTime": "2026-05-18T12:34:56.0000000Z",
                        "hasImmutabilityPolicy": false
                    }
                },
                {
                    "name": "public-assets",
                    "properties": {
                        "publicAccess": "Blob",
                        "lastModifiedTime": "2026-04-01T09:00:00.0000000Z",
                        "hasImmutabilityPolicy": true
                    }
                },
                {
                    // No properties block at all — should still parse the name.
                    "name": "bare"
                },
                {
                    // Missing name — must be skipped.
                    "properties": { "publicAccess": "None" }
                }
            ]
        });

        let parsed = parse_containers_json(&payload);
        assert_eq!(parsed.len(), 3);

        assert_eq!(parsed[0].name, "logs");
        assert_eq!(parsed[0].public_access.as_deref(), Some("None"));
        assert_eq!(parsed[0].has_immutability_policy, Some(false));
        assert!(parsed[0].last_modified.is_some());

        assert_eq!(parsed[1].name, "public-assets");
        assert_eq!(parsed[1].public_access.as_deref(), Some("Blob"));
        assert_eq!(parsed[1].has_immutability_policy, Some(true));

        assert_eq!(parsed[2].name, "bare");
        assert_eq!(parsed[2].public_access, None);
        assert_eq!(parsed[2].has_immutability_policy, None);
        assert_eq!(parsed[2].last_modified, None);
    }

    #[test]
    fn list_containers_json_handles_missing_value_array() {
        // 200 with `{}` body shouldn't blow up — return an empty list.
        let parsed = parse_containers_json(&json!({}));
        assert!(parsed.is_empty());
    }

    #[test]
    fn parses_list_blobs_xml_happy_path() {
        // Real-world XML shape from the ListBlobs REST API (trimmed).
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<EnumerationResults ServiceEndpoint="https://acct.blob.core.windows.net/" ContainerName="logs">
  <Blobs>
    <Blob>
      <Name>app/2026/05/18.log</Name>
      <Properties>
        <Last-Modified>Mon, 18 May 2026 12:34:56 GMT</Last-Modified>
        <Etag>0x8DC123</Etag>
        <Content-Length>4096</Content-Length>
        <Content-Type>text/plain</Content-Type>
        <BlobType>BlockBlob</BlobType>
      </Properties>
    </Blob>
    <Blob>
      <Name>img/cat.png</Name>
      <Properties>
        <Last-Modified>Tue, 01 Apr 2026 09:00:00 GMT</Last-Modified>
        <Content-Length>10485760</Content-Length>
        <Content-Type>image/png</Content-Type>
        <BlobType>BlockBlob</BlobType>
      </Properties>
    </Blob>
  </Blobs>
  <NextMarker />
</EnumerationResults>"#;
        let page = parse_list_blobs_page(xml).expect("parse should succeed");
        assert!(page.prefixes.is_empty());
        assert!(page.next_marker.is_none());
        let blobs = page.blobs;
        assert_eq!(blobs.len(), 2);

        assert_eq!(blobs[0].name, "app/2026/05/18.log");
        assert_eq!(blobs[0].size, 4096);
        assert_eq!(blobs[0].content_type.as_deref(), Some("text/plain"));
        assert_eq!(blobs[0].blob_type, "BlockBlob");
        assert!(blobs[0].last_modified.is_some());

        assert_eq!(blobs[1].name, "img/cat.png");
        assert_eq!(blobs[1].size, 10_485_760);
        assert_eq!(blobs[1].content_type.as_deref(), Some("image/png"));
    }

    #[test]
    fn parses_list_blobs_xml_empty_container() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<EnumerationResults ServiceEndpoint="https://acct.blob.core.windows.net/" ContainerName="empty">
  <Blobs />
  <NextMarker />
</EnumerationResults>"#;
        let page = parse_list_blobs_page(xml).expect("parse should succeed");
        assert!(page.blobs.is_empty());
        assert!(page.prefixes.is_empty());
    }

    #[test]
    fn parses_delimiter_listing_prefixes_and_blobs() {
        // A `delimiter=/` listing under `app/` yields the sub-directories as
        // `BlobPrefix` entries (full prefix, trailing slash) next to the
        // blobs directly under the prefix. The element order on the wire is
        // interleaved by name (`.keep` sorts before `2025/`, `readme.txt`
        // after `2026/`), so `<Blob>` appears in two separate runs. The
        // parser keeps the two kinds apart; without quick-xml's
        // `overlapped-lists` feature the second run fails as
        // "duplicate field `Blob`".
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<EnumerationResults ServiceEndpoint="https://acct.blob.core.windows.net/" ContainerName="logs">
  <Prefix>app/</Prefix>
  <Delimiter>/</Delimiter>
  <Blobs>
    <Blob>
      <Name>app/.keep</Name>
      <Properties><Content-Length>0</Content-Length><BlobType>BlockBlob</BlobType></Properties>
    </Blob>
    <BlobPrefix><Name>app/2025/</Name></BlobPrefix>
    <BlobPrefix><Name>app/2026/</Name></BlobPrefix>
    <Blob>
      <Name>app/readme.txt</Name>
      <Properties><Content-Length>12</Content-Length><BlobType>BlockBlob</BlobType></Properties>
    </Blob>
  </Blobs>
  <NextMarker />
</EnumerationResults>"#;
        let page = parse_list_blobs_page(xml).expect("parse should succeed");
        assert_eq!(page.prefixes, vec!["app/2025/", "app/2026/"]);
        assert_eq!(page.blobs.len(), 2);
        assert_eq!(page.blobs[0].name, "app/.keep");
        assert_eq!(page.blobs[1].name, "app/readme.txt");
        assert!(page.next_marker.is_none());
    }

    #[test]
    fn list_blobs_page_surfaces_continuation_marker() {
        // A non-empty NextMarker means there is another page: the size walk
        // follows it immediately, the blobs view on demand.
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<EnumerationResults ServiceEndpoint="https://acct.blob.core.windows.net/" ContainerName="big">
  <Blobs>
    <Blob><Name>a</Name><Properties><Content-Length>10</Content-Length></Properties></Blob>
    <Blob><Name>b</Name><Properties><Content-Length>32</Content-Length></Properties></Blob>
  </Blobs>
  <NextMarker>2!72!MDAwMDE0IWE=</NextMarker>
</EnumerationResults>"#;
        let page = parse_list_blobs_page(xml).expect("parse should succeed");
        assert_eq!(page.blobs.len(), 2);
        assert_eq!(page.next_marker.as_deref(), Some("2!72!MDAwMDE0IWE="));
    }

    #[test]
    fn list_blobs_page_last_page_has_no_marker() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<EnumerationResults ServiceEndpoint="https://acct.blob.core.windows.net/" ContainerName="small">
  <Blobs><Blob><Name>a</Name><Properties><Content-Length>10</Content-Length></Properties></Blob></Blobs>
  <NextMarker />
</EnumerationResults>"#;
        let page = parse_list_blobs_page(xml).expect("parse should succeed");
        assert_eq!(page.next_marker, None);
    }

    #[test]
    fn container_size_absorb_accumulates_across_pages() {
        let blob = |size: u64| Blob {
            name: "x".into(),
            size,
            content_type: None,
            last_modified: None,
            blob_type: "BlockBlob".into(),
        };
        let mut total = ContainerSize::default();
        total.absorb(&[blob(10), blob(20)]);
        total.absorb(&[]);
        total.absorb(&[blob(5)]);
        assert_eq!(
            total,
            ContainerSize {
                blob_count: 3,
                total_bytes: 35
            }
        );
    }

    #[test]
    fn content_type_classification() {
        use ContentKind::*;
        assert_eq!(classify_content_type(Some("text/csv")), Text);
        assert_eq!(
            classify_content_type(Some("Application/JSON; charset=utf-8")),
            Text
        );
        assert_eq!(classify_content_type(Some("image/svg+xml")), Text);
        assert_eq!(classify_content_type(Some("image/png")), Binary);
        assert_eq!(classify_content_type(Some("video/mp4")), Binary);
        // Generic / misleading types are decided by the bytes instead.
        assert_eq!(
            classify_content_type(Some("application/octet-stream")),
            Unknown
        );
        assert_eq!(
            classify_content_type(Some("application/vnd.ms-excel")),
            Unknown
        );
        assert_eq!(classify_content_type(None), Unknown);
    }

    #[test]
    fn sniff_text_accepts_text_and_rejects_binary() {
        assert_eq!(
            sniff_text(b"id,name\r\n1,caf\xc3\xa9\n", false).as_deref(),
            Some("id,name\r\n1,caf\u{e9}\n")
        );
        // UTF-8 BOM is dropped.
        assert_eq!(
            sniff_text(b"\xef\xbb\xbfa,b", false).as_deref(),
            Some("a,b")
        );
        // UTF-16 LE with BOM (Excel "Unicode text").
        assert_eq!(
            sniff_text(b"\xff\xfea\x00,\x00b\x00", false).as_deref(),
            Some("a,b")
        );
        // NULs, control bytes and invalid UTF-8 mean binary.
        assert_eq!(sniff_text(b"PK\x03\x04\x00\x00", false), None);
        assert_eq!(sniff_text(b"\x89PNG\r\n\x1a\n", false), None);
        assert_eq!(sniff_text(b"abc\xff\xfedef", false), None);
    }

    #[test]
    fn sniff_text_tolerates_a_char_cut_by_the_range_end() {
        // "é" is C3 A9; the ranged GET stopped after C3.
        assert_eq!(sniff_text(b"caf\xc3", true).as_deref(), Some("caf"));
        assert_eq!(sniff_text(b"caf\xc3", false), None);
    }

    #[test]
    fn human_bytes_formats_each_magnitude() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(2_048), "2.0 KB");
        assert_eq!(human_bytes(1_572_864), "1.5 MB");
        assert_eq!(human_bytes(2 * 1024 * 1024 * 1024), "2.0 GB");
    }

    #[test]
    fn url_encoders_preserve_slashes_and_escape_spaces() {
        assert_eq!(percent_encode_path("foo bar/baz"), "foo%20bar/baz");
        assert_eq!(
            percent_encode_path("dir/with space/file.txt"),
            "dir/with%20space/file.txt"
        );
    }

    #[test]
    fn classifies_403_with_role_hint() {
        let err = classify_data_plane_error("acct", anyhow!("azure api error 403: forbidden"));
        let msg = format!("{err}");
        assert!(msg.contains("Storage Blob Data Reader"), "got: {msg}");
        assert!(msg.contains("acct"), "got: {msg}");
    }

    #[test]
    fn classified_403_keeps_the_service_error_code() {
        let err = classify_data_plane_error(
            "acct",
            anyhow!(
                "azure api error 403: <?xml version=\"1.0\"?><Error><Code>AuthorizationFailure</Code><Message>no</Message></Error>"
            ),
        );
        let msg = format!("{err}");
        assert!(
            msg.starts_with("403 from storage data plane (AuthorizationFailure):"),
            "got: {msg}"
        );
    }

    #[test]
    fn classifies_dns_failure_with_account_name() {
        let err = classify_data_plane_error(
            "ghost",
            anyhow!("network error: dns error: failed to lookup address"),
        );
        let msg = format!("{err}");
        assert!(msg.contains("ghost.blob.core.windows.net"), "got: {msg}");
    }

    #[test]
    fn parses_list_queues_json() {
        // Trimmed ARM response from
        // `/queueServices/default/queues?api-version=2023-05-01`.
        let payload = json!({
            "value": [
                {
                    "id": "/subscriptions/s/resourceGroups/r/providers/Microsoft.Storage/storageAccounts/a/queueServices/default/queues/orders",
                    "name": "orders",
                    "type": "Microsoft.Storage/storageAccounts/queueServices/queues",
                    "properties": { "metadata": {} }
                },
                { "name": "orders-poison" },
                { "properties": {} }
            ]
        });
        let queues = parse_queues_json(&payload);
        let names: Vec<&str> = queues.iter().map(|q| q.name.as_str()).collect();
        assert_eq!(names, vec!["orders", "orders-poison"]);
        assert!(queues.iter().all(|q| q.approximate_message_count.is_none()));
        assert!(!queues[0].is_poison());
        assert!(queues[1].is_poison());
        assert!(parse_queues_json(&json!({})).is_empty());
    }

    #[test]
    fn parses_peek_messages_xml() {
        // Shape from the Peek Messages REST API. Bodies are XML-escaped on
        // the wire; never-expiring messages carry year 9999.
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<QueueMessagesList>
  <QueueMessage>
    <MessageId>5974b586-0df3-4e2d-ad0c-18e3892bfca2</MessageId>
    <InsertionTime>Fri, 09 Oct 2026 21:04:30 GMT</InsertionTime>
    <ExpirationTime>Fri, 16 Oct 2026 21:04:30 GMT</ExpirationTime>
    <DequeueCount>3</DequeueCount>
    <MessageText>{&quot;orderId&quot;:42}</MessageText>
  </QueueMessage>
  <QueueMessage>
    <MessageId>b1</MessageId>
    <InsertionTime>Sat, 10 Oct 2026 08:00:00 GMT</InsertionTime>
    <ExpirationTime>Fri, 31 Dec 9999 23:59:59 GMT</ExpirationTime>
    <DequeueCount>0</DequeueCount>
    <MessageText>aGVsbG8=</MessageText>
  </QueueMessage>
</QueueMessagesList>"#;
        let msgs = parse_peek_messages_xml(xml).expect("parse should succeed");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].message_id, "5974b586-0df3-4e2d-ad0c-18e3892bfca2");
        assert_eq!(msgs[0].dequeue_count, 3);
        assert_eq!(msgs[0].text, r#"{"orderId":42}"#);
        assert_eq!(
            msgs[0].insertion_time.map(|t| t.to_rfc3339()).as_deref(),
            Some("2026-10-09T21:04:30+00:00")
        );
        assert_eq!(msgs[1].dequeue_count, 0);
        assert_eq!(
            msgs[1]
                .expiration_time
                .map(|t| t.format("%Y").to_string())
                .as_deref(),
            Some("9999")
        );
        assert_eq!(msgs[1].text, "aGVsbG8=");
    }

    #[test]
    fn parses_empty_peek() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?><QueueMessagesList />"#;
        assert!(parse_peek_messages_xml(xml).unwrap().is_empty());
    }

    #[test]
    fn decodes_base64_message_bodies_only_when_printable() {
        let msg = |text: &str| QueueMessage {
            message_id: "m".into(),
            insertion_time: None,
            expiration_time: None,
            dequeue_count: 0,
            text: text.into(),
        };
        // `{"orderId":42}` as the Functions binding stores it.
        assert_eq!(
            msg("eyJvcmRlcklkIjo0Mn0=").decoded_text().as_deref(),
            Some(r#"{"orderId":42}"#)
        );
        // Plain JSON / text isn't base64 → shown raw.
        assert_eq!(msg(r#"{"orderId":42}"#).decoded_text(), None);
        assert_eq!(msg("hello world").decoded_text(), None);
        // Valid base64 of non-UTF-8 bytes (or control bytes) stays raw.
        assert_eq!(msg("test").decoded_text(), None);
        assert_eq!(msg("AAECAw==").decoded_text(), None);
        assert_eq!(msg("").decoded_text(), None);
    }

    #[test]
    fn classifies_queue_403_with_queue_role_hint() {
        let err = classify_queue_error("acct", anyhow!("azure api error 403: forbidden"));
        let msg = format!("{err}");
        assert!(msg.contains("Storage Queue Data Reader"), "got: {msg}");
        assert!(!msg.contains("Blob"), "got: {msg}");
        let err = classify_queue_error("ghost", anyhow!("dns error: failed to lookup address"));
        assert!(format!("{err}").contains("ghost.queue.core.windows.net"));
    }

    #[test]
    fn parse_http_date_accepts_rfc1123() {
        let dt = parse_http_date("Mon, 18 May 2026 12:34:56 GMT").expect("should parse");
        assert_eq!(dt.to_rfc3339(), "2026-05-18T12:34:56+00:00");
    }

    #[test]
    fn parse_overview_metrics_picks_latest_nonnull_datapoint() {
        // Real-world shape from /providers/Microsoft.Insights/metrics with
        // `metricnames=BlobCount,BlobCapacity,ContainerCount&aggregation=Average`.
        // The trailing datapoint in `BlobCount` is null (capacity-style metrics
        // often have a stale-tail bucket); the parser must skip to the previous
        // entry rather than returning 0.
        let payload = json!({
            "value": [
                {
                    "name": { "value": "BlobCount", "localizedValue": "Blob Count" },
                    "unit": "Count",
                    "timeseries": [{
                        "data": [
                            { "timeStamp": "2026-05-19T00:00:00Z", "average": 100.0 },
                            { "timeStamp": "2026-05-20T00:00:00Z", "average": 4_360_000.0 },
                            { "timeStamp": "2026-05-21T00:00:00Z" }
                        ]
                    }]
                },
                {
                    "name": { "value": "BlobCapacity", "localizedValue": "Blob Capacity" },
                    "unit": "Bytes",
                    "timeseries": [{
                        "data": [
                            { "timeStamp": "2026-05-20T00:00:00Z", "average": 5_012_316_192_768.0 }
                        ]
                    }]
                },
                {
                    "name": { "value": "ContainerCount", "localizedValue": "Container Count" },
                    "unit": "Count",
                    "timeseries": [{
                        "data": [
                            { "timeStamp": "2026-05-20T00:00:00Z", "average": 49.0 }
                        ]
                    }]
                }
            ]
        });

        let out = parse_overview_metrics_response(&payload, BLOB_METRICS);
        // 3 metrics requested, 3 returned.
        assert_eq!(out.len(), 3);
        let map: std::collections::HashMap<_, _> = out.into_iter().collect();
        assert_eq!(map.get("BlobCount").unwrap().0, Some(4_360_000));
        assert_eq!(map.get("BlobCapacity").unwrap().0, Some(5_012_316_192_768));
        assert_eq!(map.get("ContainerCount").unwrap().0, Some(49));
        // Latest stamp must be 2026-05-20 (the null tail is ignored).
        assert_eq!(
            map.get("BlobCount").unwrap().1.to_rfc3339(),
            "2026-05-20T00:00:00+00:00",
        );
    }

    #[test]
    fn parse_overview_metrics_handles_empty_or_missing_series() {
        // `FileShareCount` returns an entry but with empty data — must NOT show
        // up in the output (UI surfaces `—` for missing fields).
        let payload = json!({
            "value": [
                {
                    "name": { "value": "FileCount", "localizedValue": "File Count" },
                    "unit": "Count",
                    "timeseries": [{ "data": [] }]
                },
                {
                    "name": { "value": "FileShareCount", "localizedValue": "File Share Count" },
                    "unit": "Count",
                    "timeseries": []
                }
                // FileCapacity entirely omitted.
            ]
        });
        let out = parse_overview_metrics_response(&payload, FILE_METRICS);
        // None of the three requested metrics produced a usable point.
        assert!(
            out.is_empty(),
            "empty / missing series should yield no entries, got {out:?}",
        );
    }

    #[test]
    fn parse_overview_metrics_skips_unknown_metric_names() {
        // A response with an unrelated metric name must not appear in the
        // output, even if the data shape is otherwise valid.
        let payload = json!({
            "value": [
                {
                    "name": { "value": "RandomMetric", "localizedValue": "x" },
                    "unit": "Count",
                    "timeseries": [{
                        "data": [{ "timeStamp": "2026-05-20T00:00:00Z", "average": 5.0 }]
                    }]
                },
                {
                    "name": { "value": "QueueCount", "localizedValue": "Queue Count" },
                    "unit": "Count",
                    "timeseries": [{
                        "data": [{ "timeStamp": "2026-05-20T00:00:00Z", "average": 3.0 }]
                    }]
                }
            ]
        });
        let out = parse_overview_metrics_response(&payload, QUEUE_METRICS);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "QueueCount");
        assert_eq!(out[0].1 .0, Some(3));
    }

    #[test]
    fn parse_overview_metrics_clamps_negative_or_nonfinite_to_none() {
        // Capacity metrics shouldn't return negatives, but defend against it
        // (and against NaN / infinity) — saturating-as-u64 would wrap to a
        // huge number that the UI would then format as petabytes.
        let payload = json!({
            "value": [
                {
                    "name": { "value": "UsedCapacity", "localizedValue": "Used Capacity" },
                    "unit": "Bytes",
                    "timeseries": [{
                        "data": [{ "timeStamp": "2026-05-20T00:00:00Z", "average": -42.0 }]
                    }]
                }
            ]
        });
        let out = parse_overview_metrics_response(&payload, ACCOUNT_METRICS);
        assert!(
            out.is_empty(),
            "negative average must be filtered, got {out:?}"
        );
    }
}
