//! Event types flowing through the single `mpsc::UnboundedReceiver<AppEvent>`
//! that drives the UI loop.
//!
//! ## Vim-flavored input model
//!
//! Cursor movement uses `h j k` and chords like `g g`. Vertical movement is
//! the only direction the views use, so `l` is repurposed (k9s-style) to open
//! the logs view. Single-letter actions (`l` logs, `f` favorite, `s`
//! subscription, `r` refresh, `1/7` window, `w` wrap, `e` errors-only) avoid
//! clobbering `j`/`k`. Esc is the only back / quit key; `q` stays free for
//! view-scoped actions (queues on the storage account overview). Lane 3 is responsible for the chord state
//! machine (e.g. tracking the first `g` of `g g`).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::azure::metrics::{MetricsResult, TimeRange};
use crate::azure::resources::Resource;
use crate::azure::subscriptions::Subscription;
use crate::ui::state::View;

/// Everything that can happen to the app.
#[derive(Debug)]
pub enum AppEvent {
    /// Periodic tick (e.g. for clock in title bar, in-flight spinner).
    Tick,
    /// Raw keyboard input from crossterm.
    Key(KeyEvent),
    /// Bracketed paste from crossterm (enabled by the terminal guard). Kept
    /// distinct from `Key` so a paste can be routed into the focused text
    /// input as a unit — without bracketed paste a terminal delivers pastes
    /// as a burst of key events, and every character that happens to be bound
    /// (`q`, `r`, `s`, `y`, `o`, …) fires its action.
    Paste(String),
    /// Terminal resize.
    Resize { width: u16, height: u16 },

    /// Background load completion: subscription list.
    ///
    /// `scope` is the `AppState::scope_generation` the fetch was issued under.
    /// Every subscription-scope-level load event carries it; the handlers drop
    /// results from a previous scope (the user switched subscription or
    /// re-logged-in while the fetch was in flight) instead of displaying data
    /// that no longer matches what's pinned. Sub-resource loads keyed by ARM id
    /// don't need it — their cache keys can't collide across scopes.
    SubscriptionsLoaded {
        scope: u64,
        result: Result<Vec<Subscription>, String>,
    },
    /// Background load completion: resource list for the active subscription set.
    ResourcesLoaded {
        scope: u64,
        result: Result<Vec<Resource>, String>,
    },
    /// Background load completion: metrics for a specific resource id. The
    /// success payload carries both the loaded series and a per-metric error
    /// map for ones that the resource's plan doesn't expose.
    ///
    /// `range` is the chart window the fetch was issued for. The handler drops
    /// results whose range no longer matches `state.metrics.range` — switching
    /// the window mid-flight must not render the old range's series under the
    /// new range's axis labels.
    MetricsLoaded {
        resource_id: String,
        range: TimeRange,
        result: Result<MetricsResult, String>,
    },
    /// Background load completion: logs for a specific resource id.
    ///
    /// `append` distinguishes the initial / refresh fetch (`false` — replace
    /// the cached vec) from a paginated older-than fetch (`true` — push the
    /// page onto the end of the existing vec).
    LogsLoaded {
        resource_id: String,
        append: bool,
        /// The `logs.generation` this fetch was issued under. The handler drops
        /// the page if it no longer matches the current generation — a stale
        /// in-flight fetch must not clobber a buffer the user has since refiltered.
        generation: u64,
        result: Result<crate::azure::logs::LogsPage, String>,
    },
    /// Lines or a connection-state change from a Container App's live log
    /// stream. `generation` is the `logs.generation` the stream was started
    /// under; events from a stream that has since been replaced are dropped.
    LiveLog {
        resource_id: String,
        generation: u64,
        event: crate::azure::container_app_live_logs::LiveEvent,
    },
    /// Background load completion: Azure Resource Health availability for a
    /// specific resource id.
    HealthLoaded {
        resource_id: String,
        result: Result<crate::azure::resource_health::ResourceAvailability, String>,
    },
    /// Background load completion: the fixed-24h Errors+Traffic series used to
    /// compute the health badge, independent of the chart's selected range.
    /// Fired alongside `HealthLoaded` from `spawn_load_health`.
    HealthMetricsLoaded {
        resource_id: String,
        result: Result<Vec<crate::azure::metrics::MetricSeries>, String>,
    },
    /// Background load completion: configured CPU/memory caps from a
    /// Container App's template. Only fired for `ResourceKind::ContainerApp`.
    ContainerAppOverviewLoaded {
        resource_id: String,
        result: Result<crate::azure::container_app_overview::ContainerAppOverview, String>,
    },
    /// Background load completion: active-revision metadata (name, image,
    /// replicas, scale) from a Container App. Fired alongside `HealthLoaded`
    /// for Container Apps since both come from the same revisions response.
    ContainerAppRevisionMetaLoaded {
        resource_id: String,
        result: Result<Option<crate::azure::container_app_revisions::ActiveRevisionMeta>, String>,
    },
    /// Background load completion: per-replica live status (containers, ready,
    /// restart count) for a Container App's active revision. Fired downstream
    /// of `ContainerAppRevisionMetaLoaded` since the replicas endpoint needs
    /// the revision name in its path.
    ContainerAppReplicasLoaded {
        resource_id: String,
        result: Result<Vec<crate::azure::container_app_replicas::ReplicaInstance>, String>,
    },
    /// Background load completion: a Function App's `config/web` — its deployed
    /// container image (for the VERSION column) plus its public-access posture
    /// (for the Detail `network:` row). Only fired for `ResourceKind::FunctionApp`.
    /// `Err` leaves both blank silently.
    FunctionAppImageLoaded {
        resource_id: String,
        result: Result<crate::azure::function_app_config::WebConfig, String>,
    },
    /// Background load completion: a Function App's application settings (OS env
    /// vars) from the `config/appsettings/list` action. Only fired for
    /// `ResourceKind::FunctionApp`. `Err` is commonly a 403 for read-only
    /// principals (the action returns secrets).
    FunctionAppSettingsLoaded {
        resource_id: String,
        result: Result<Vec<crate::azure::env_vars::EnvVar>, String>,
    },
    /// Background load completion: a Function App's per-function trigger summary
    /// from the `functions` list. Only fired for `ResourceKind::FunctionApp`.
    /// `Ok(vec![])` means no functions are synced to ARM (e.g. run-from-package
    /// apps); `Err` is surfaced as a hint in the Detail overview.
    FunctionAppTriggersLoaded {
        resource_id: String,
        result: Result<Vec<crate::azure::function_app_triggers::FunctionTrigger>, String>,
    },
    /// Background load completion: a directory principal's display name resolved
    /// via Microsoft Graph (best-effort; `Err` / `Ok(None)` ⇒ fall back to the
    /// object-id). Keyed by the object-id.
    PrincipalResolved {
        object_id: String,
        result: Result<Option<String>, String>,
    },
    /// Background load completion: list of APIs for an APIM service.
    ApimApisLoaded {
        service_id: String,
        result: Result<Vec<crate::azure::apim::Api>, String>,
    },
    /// Background load completion: list of operations for an APIM API.
    ApimOperationsLoaded {
        api_id: String,
        result: Result<Vec<crate::azure::apim::Operation>, String>,
    },
    /// Background load completion: policy XML for an APIM operation. `Ok(None)`
    /// means APIM reported no policy is configured (404 swallowed in the
    /// fetcher); `Ok(Some(xml))` is the raw document.
    ApimOperationPolicyLoaded {
        operation_id: String,
        result: Result<Option<String>, String>,
    },
    /// Background load completion: backend pools (and their members) for one
    /// Application Gateway, keyed by gateway resource id.
    AppGatewayBackendsLoaded {
        resource_id: String,
        result: Result<Vec<crate::azure::appgw_backends::BackendPool>, String>,
    },
    /// Background load completion: list of storage accounts for the current
    /// subscription scope. `scope` — see [`AppEvent::SubscriptionsLoaded`].
    StorageAccountsLoaded {
        scope: u64,
        result: Result<Vec<crate::azure::storage::StorageAccount>, String>,
    },
    /// Background load completion: list of blob containers for one storage
    /// account, keyed by ARM id.
    StorageContainersLoaded {
        account_id: String,
        result: Result<Vec<crate::azure::storage::BlobContainer>, String>,
    },
    /// Background load completion: per-account aggregate stats (container /
    /// blob / file / queue / table counts and totals) for the storage account
    /// overview view, keyed by ARM id.
    StorageOverviewLoaded {
        account_id: String,
        result: Result<crate::azure::storage::StorageAccountStats, String>,
    },
    /// Background load completion: list of blobs in one container. `key` is the
    /// `(account, container)` pair flattened by
    /// [`crate::ui::state::StorageCache::blobs_key`].
    StorageBlobsLoaded {
        key: String,
        /// `None` for the first page of a folder (replaces the cache entry);
        /// `Some(marker)` for a continuation page, which is appended only if
        /// the cached listing still expects that marker.
        from_marker: Option<String>,
        result: Result<crate::azure::storage::BlobPage, String>,
    },
    /// Background progress: the container size walk finished another listing
    /// page. `partial` is the running total so far; the row shows it with a
    /// "…" suffix until [`Self::StorageContainerSizeLoaded`] lands. `key` —
    /// see [`Self::StorageBlobsLoaded`].
    StorageContainerSizeProgress {
        key: String,
        partial: crate::azure::storage::ContainerSize,
    },
    /// Background load completion: the container size walk finished (or
    /// failed). `key` — see [`Self::StorageBlobsLoaded`].
    StorageContainerSizeLoaded {
        key: String,
        result: Result<crate::azure::storage::ContainerSize, String>,
    },
    /// Background load completion: queues (with approximate message counts)
    /// for one storage account, keyed by ARM id.
    StorageQueuesLoaded {
        account_id: String,
        result: Result<crate::azure::storage::QueueListing, String>,
    },
    /// Background load completion: peeked messages for one queue. `key` is
    /// [`crate::ui::state::StorageCache::messages_key`].
    StorageQueueMessagesLoaded {
        key: String,
        result: Result<Vec<crate::azure::storage::QueueMessage>, String>,
    },
    /// Background load completion: metadata + body preview for one blob. `key`
    /// is the `(account, container, blob)` triple flattened by
    /// [`crate::ui::state::StorageCache::blob_preview_key`].
    StorageBlobPreviewLoaded {
        key: String,
        result: Result<crate::azure::storage::BlobPreview, String>,
    },
    /// Background load completion: one page of `StorageBlobLogs` rows for the
    /// storage access-logs view. `generation` mirrors
    /// `AccessLog::generation` — a page fetched under an older
    /// query scope (window / container / exclude-me) is discarded on landing.
    /// `append` marks a scroll-past-bottom *older-than* page — see
    /// `KeyVaultAccessLoaded`.
    StorageAccessLoaded {
        generation: u64,
        append: bool,
        result: Result<crate::azure::storage_logs::AccessPage, String>,
    },
    /// Background load completion: list of container registries for the
    /// current subscription scope. `scope` — see [`AppEvent::SubscriptionsLoaded`].
    RegistriesLoaded {
        scope: u64,
        result: Result<Vec<crate::azure::registries::Registry>, String>,
    },
    /// Background load completion: list of repositories inside one registry,
    /// keyed by registry ARM id.
    RegistryRepositoriesLoaded {
        registry_id: String,
        result: Result<Vec<crate::azure::registries::Repository>, String>,
    },
    /// Background load completion: list of tags for one repository, keyed by
    /// the `(registry_id, repository)` pair flattened by
    /// [`crate::ui::state::RegistryCache::tags_key`].
    RegistryTagsLoaded {
        key: String,
        result: Result<Vec<crate::azure::registries::Tag>, String>,
    },
    /// Background load completion: one page of `ContainerRegistryRepositoryEvents`
    /// rows for the registry access-logs view. `generation` mirrors
    /// `AccessLog::generation` — a page fetched under an older
    /// query scope (window / repository / exclude-me) is discarded on landing.
    /// `append` marks a scroll-past-bottom *older-than* page — see
    /// `KeyVaultAccessLoaded`.
    RegistryAccessLoaded {
        generation: u64,
        append: bool,
        result: Result<crate::azure::registry_logs::AccessPage, String>,
    },
    /// Background load completion: registry-wide pull/push counts from
    /// Monitor platform metrics for the access-logs view's activity chart.
    /// Guarded by the same `AccessLog::generation` token as the event page —
    /// the chart depends on the window, which is part of that scope.
    RegistryAccessMetricsLoaded {
        generation: u64,
        result: Result<crate::azure::registry_metrics::RegistryActivity, String>,
    },
    /// Background load completion: one registry's total pull count over the
    /// PULLS-column window, keyed by registry ARM id. `generation` mirrors
    /// `RegistryCache::pulls_generation` — a total fetched under an older
    /// window is discarded on landing.
    RegistryPullTotalLoaded {
        registry_id: String,
        generation: u64,
        result: Result<f64, String>,
    },
    /// Background load completion: per-repository logged activity for one
    /// registry over the PULLS window. `generation` as in
    /// [`AppEvent::RegistryPullTotalLoaded`].
    RegistryRepoActivityLoaded {
        registry_id: String,
        generation: u64,
        result: Result<
            std::collections::HashMap<String, crate::azure::registry_logs::RepoActivity>,
            String,
        >,
    },
    /// Background load completion: list of consumption Logic Apps for the
    /// current subscription scope. `scope` — see [`AppEvent::SubscriptionsLoaded`].
    LogicAppsLoaded {
        scope: u64,
        result: Result<Vec<crate::azure::logic_apps::LogicApp>, String>,
    },
    /// Background load completion: run history for one workflow, keyed by
    /// workflow ARM id.
    LogicAppRunsLoaded {
        workflow_id: String,
        result: Result<Vec<crate::azure::logic_apps::WorkflowRun>, String>,
    },
    /// Background load completion: trigger firing history for one workflow,
    /// keyed by workflow ARM id.
    LogicAppTriggerHistoryLoaded {
        workflow_id: String,
        result: Result<Vec<crate::azure::logic_apps::TriggerHistory>, String>,
    },
    /// Background load completion: action breakdown for one run, keyed by the
    /// `(workflow_id, run_name)` pair flattened by
    /// [`crate::ui::state::LogicAppsCache::actions_key`].
    LogicAppActionsLoaded {
        key: String,
        result: Result<Vec<crate::azure::logic_apps::RunAction>, String>,
    },
    /// Background load completion: downloaded message content for one action /
    /// trigger firing, keyed by [`crate::ui::state::LogicContentSource::key`].
    LogicAppContentLoaded {
        key: String,
        result: Result<crate::azure::logic_apps::ActionContent, String>,
    },
    /// Background load completion: list of Cosmos DB (SQL/Core) accounts for
    /// the current subscription scope. `scope` — see [`AppEvent::SubscriptionsLoaded`].
    CosmosAccountsLoaded {
        scope: u64,
        result: Result<Vec<crate::azure::cosmos::CosmosAccount>, String>,
    },
    /// Background load completion: list of SQL databases inside one Cosmos
    /// account, keyed by account ARM id.
    CosmosDatabasesLoaded {
        account_id: String,
        result: Result<Vec<crate::azure::cosmos::CosmosDatabase>, String>,
    },
    /// Background load completion: list of SQL containers inside one database.
    /// `key` is the `(account_id, db_name)` pair flattened by
    /// [`crate::ui::state::CosmosCache::containers_key`].
    CosmosContainersLoaded {
        key: String,
        result: Result<Vec<crate::azure::cosmos::CosmosContainer>, String>,
    },
    /// Background load completion: one page of items for one container.
    /// `key` is the `(account_id, db, coll)` triple flattened by
    /// [`crate::ui::state::CosmosCache::items_key`]. `from_token` is the
    /// continuation the page was fetched with: `None` = first page (replaces
    /// the cache), `Some` = next page (appended only if the cache still ends
    /// at that token, so a page racing a refresh is dropped).
    CosmosItemsLoaded {
        key: String,
        from_token: Option<String>,
        result: Result<crate::azure::cosmos::CosmosItemPreview, String>,
    },
    /// Background load completion: document count for one container, keyed
    /// like [`Self::CosmosItemsLoaded`].
    CosmosItemCountLoaded {
        key: String,
        result: Result<u64, String>,
    },
    /// Background load completion: flat list of Azure SQL elastic pools +
    /// single databases for the current subscription scope. Resource Graph
    /// control-plane call. `scope` — see [`AppEvent::SubscriptionsLoaded`].
    SqlResourcesLoaded {
        scope: u64,
        result: Result<Vec<crate::azure::sql::SqlResource>, String>,
    },
    /// Background load completion: utilization metrics for one pool / database,
    /// keyed by ARM id. Mirrors [`AppEvent::MetricsLoaded`] but scoped to the
    /// SQL category's cache; `range` plays the same stale-window role.
    SqlMetricsLoaded {
        resource_id: String,
        range: TimeRange,
        result: Result<crate::azure::metrics::MetricsResult, String>,
    },
    /// Background load completion: list of Key Vaults for the current
    /// subscription scope. Resource Graph control-plane call. `scope` — see
    /// [`AppEvent::SubscriptionsLoaded`].
    KeyVaultsLoaded {
        scope: u64,
        result: Result<Vec<crate::azure::key_vault::KeyVault>, String>,
    },
    /// Background load completion: list of secrets *or* certificates inside
    /// one vault. `key` is the `(vault_id, kind)` pair flattened by
    /// [`crate::ui::state::KeyVaultCache::items_key`]. Data-plane call.
    KeyVaultItemsLoaded {
        key: String,
        result: Result<Vec<crate::azure::key_vault::KeyVaultItem>, String>,
    },
    /// Background load completion: the decoded plaintext value of a single
    /// secret, fetched on an explicit user reveal (`x` / Enter). Carries
    /// `(vault_id, name)` so a stale result can't populate a modal the user
    /// has since closed or reopened on a different secret. Data-plane call.
    KeyVaultSecretValueLoaded {
        vault_id: String,
        name: String,
        result: Result<String, String>,
    },
    /// Background load completion: one page of Key Vault `AuditEvent` rows
    /// for the access-logs view. `generation` mirrors
    /// `AccessLog::generation` — a page fetched under an older
    /// query scope (window / item / exclude-me) is discarded on landing.
    /// `append` marks a scroll-past-bottom *older-than* page (push onto the
    /// end) vs. the initial / refresh fetch (replace), mirroring `LogsLoaded`.
    KeyVaultAccessLoaded {
        generation: u64,
        append: bool,
        result: Result<crate::azure::key_vault_logs::AccessPage, String>,
    },
    /// Background load completion: the SQL audit principal roll-up.
    /// `generation` mirrors `SqlAuditState::generation` — a page fetched under
    /// an older query scope (window / target) is discarded on landing.
    SqlAuditPrincipalsLoaded {
        generation: u64,
        result: Result<crate::azure::sql_audit::PrincipalsPage, String>,
    },
    /// Background load completion: one page of audit events for the pinned
    /// principal. Same generation guard as `SqlAuditPrincipalsLoaded`.
    /// `append` distinguishes the initial / refresh fetch (`false` — replace
    /// the buffer) from a scroll-past-bottom *older-than* page (`true` — push
    /// onto the end), mirroring `LogsLoaded`.
    SqlAuditEventsLoaded {
        generation: u64,
        append: bool,
        result: Result<crate::azure::sql_audit::EventsPage, String>,
    },
    /// Background load completion: the audited database's user list (⚠ live
    /// T-SQL, `sys.database_principals`) for the roll-up's silent-users
    /// merge. `Err` becomes a note, never a fatal error. Guarded by
    /// `SqlAuditState::generation`.
    SqlAuditDbUsersLoaded {
        generation: u64,
        result: Result<Vec<crate::azure::sql_tds::DbUser>, String>,
    },
    /// Background load completion: open sessions on the pinned SQL target
    /// (⚠ live T-SQL, `sys.dm_exec_sessions`). Guarded by
    /// `SqlSessionsState::generation`.
    SqlSessionsLoaded {
        generation: u64,
        result: Result<Vec<crate::azure::sql_tds::DbSession>, String>,
    },
    /// Background load completion: list of Service Bus namespaces for the
    /// current subscription scope. Resource Graph control-plane call. `scope` —
    /// see [`AppEvent::SubscriptionsLoaded`].
    ServiceBusNamespacesLoaded {
        scope: u64,
        result: Result<Vec<crate::azure::service_bus::ServiceBusNamespace>, String>,
    },
    /// Background load completion: list of queues inside one namespace, keyed
    /// by namespace ARM id.
    ServiceBusQueuesLoaded {
        namespace_id: String,
        result: Result<Vec<crate::azure::service_bus::ServiceBusQueue>, String>,
    },
    /// Background load completion: list of topics inside one namespace, keyed
    /// by namespace ARM id.
    ServiceBusTopicsLoaded {
        namespace_id: String,
        result: Result<Vec<crate::azure::service_bus::ServiceBusTopic>, String>,
    },
    /// Background load completion: list of subscriptions on one topic. `key` is
    /// the `(namespace_id, topic)` pair flattened by
    /// [`crate::ui::state::ServiceBusCache::subscriptions_key`].
    ServiceBusSubscriptionsLoaded {
        key: String,
        result: Result<Vec<crate::azure::service_bus::ServiceBusSubscription>, String>,
    },
    /// Background load completion: the tenant's app registrations (with
    /// best-effort last-sign-in enrichment). Microsoft Graph, tenant-scoped —
    /// `scope` still guards against a re-login changing tenants mid-flight.
    AppRegistrationsLoaded {
        scope: u64,
        result: Result<crate::azure::app_registrations::AppRegistrationList, String>,
    },
    /// Background load completion: one page of sign-in rows for the pinned
    /// app registration. `generation` mirrors
    /// `AppRegistrationCache::sign_ins_generation` — a page fetched under an
    /// older query scope (window / exclude-me) is discarded on landing.
    AppRegistrationSignInsLoaded {
        generation: u64,
        result: Result<crate::azure::app_registration_logs::SignInPage, String>,
    },
    /// Completion of a guarded env-var write (add or edit). On `Ok` the cache is
    /// updated optimistically from `applied` and a confirming refetch is kicked
    /// off; on `Err` the message is shown in the still-open editor so the user
    /// can retry or cancel. `is_demo` suppresses the (pointless) refetch in the
    /// mock tenant so the simulated edit sticks.
    EnvVarWriteCompleted {
        applied: crate::ui::state::AppliedEnvEdit,
        is_demo: bool,
        result: Result<(), String>,
    },
}

/// Logical actions produced by the input handler. Lane 3 maps `KeyEvent` →
/// `Action` then applies the action to `AppState`. Centralising this keeps the
/// keymap declarative and makes tests easy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Quit,
    Back,
    MoveLeft,
    MoveDown,
    MoveUp,
    MoveRight,
    HalfPageDown,
    HalfPageUp,
    GotoTop,
    GotoBottom,
    NextPanel,
    PrevPanel,
    OpenSelected,
    OpenLogs,
    ToggleErrorsOnly,
    /// Logs view: toggle the server-side "hide health probes" filter — the
    /// KQL query drops request rows whose URL targets a conventional
    /// health-check route (`/health`, `/healthz`, liveness/readiness probes,
    /// App Service's `/robots933456.txt` warm-up ping). Bound to `H`, scoped
    /// to the logs view.
    ToggleHideHealth,
    /// Logs view: run the `/` query **server-side** — refetch with the text
    /// as a KQL filter, so it reaches rows that were never loaded. Bound to
    /// `Ctrl-s`, both inside the search box (instead of `Enter`, which only
    /// searches the loaded rows) and afterwards on a committed query. Never
    /// triggered implicitly: it is a full scan of the time window.
    ServerSearch,
    /// Logs view (Container Apps): switch between historical Log Analytics
    /// rows and the real-time log stream. Bound to `t` (tail).
    ToggleLiveTail,
    ToggleFavorite,
    ToggleFavoritesOnly,
    StartSearch,
    /// Jump cursor to the next/previous log line whose source or message
    /// contains `state.logs.search_input` (case-insensitive). Only meaningful
    /// in the logs view; no-op elsewhere.
    NextMatch,
    PrevMatch,
    /// Jump the logs cursor to the next error-level line below it, fetching
    /// older pages as needed until one is found, the window is exhausted, or
    /// the user cancels with Esc. Only meaningful in the logs view.
    JumpToError,
    /// Key Vault access-logs view: toggle the server-side "exclude me" filter
    /// (your UPN / sign-in IP, decoded from the bearer token's claims).
    ToggleExcludeSelf,
    /// Key Vault access-logs view: focus the free-form window input so the
    /// user can type a custom range like "6m" or "1y".
    SetCustomWindow,
    /// 30-day window (`3`) — audit views only; their default lookback, one
    /// key-press away after narrowing to 1h/1d/7d.
    SetWindowMonth,
    /// 1-year window (`9`) — audit views only. The digit ladder's top rung
    /// (`y` itself is yank); the practical max, since Log Analytics retention
    /// rarely reaches further.
    SetWindowYear,
    /// Open the SQL open-sessions view (`u` in the SQL views). ⚠ Backed by
    /// live T-SQL over TDS; the handlers refuse when `sql_live_queries` is
    /// off in config.
    OpenSessions,
    SwitchSubscription,
    /// Cycle the logs view's client-side source filter through the distinct
    /// `LogLine::source` values in the cached buffer (all → A → B → … → all).
    /// Bound to `Tab` / `Shift+Tab` (forward / back) inside the logs view, shown
    /// as a source tab-bar atop the page. (Previously `s`; freed so `s` can mean
    /// shell, k9s-style.)
    CycleSourceFilter,
    /// Reverse of [`Self::CycleSourceFilter`] — bound to `Shift+Tab` in logs.
    CycleSourceFilterBack,
    /// Shell into the selected Container App's running container via
    /// `az containerapp exec` (k9s-style). Bound to `s` in the Detail and Logs
    /// views; for non-Container-App resources the handler falls back to `s`'s
    /// global switch-subscription meaning.
    ShellIntoContainer,
    /// Open the top-level Storage mode (blob accounts list). Bound to `S`
    /// (capital so it doesn't collide with `s` = switch subscription).
    OpenStorage,
    /// Storage account overview: open the account's queues list. Bound to `q`
    /// there only (Enter on the overview opens the blob containers).
    OpenQueues,
    /// Storage containers view: walk the selected container's full blob
    /// listing and show its blob count / total size in the SIZE column —
    /// the portal's "Calculate size". Bound to `c` there only; Azure has no
    /// per-container capacity metric, so this is an on-demand enumeration.
    CalculateSize,
    /// Storage containers view: [`Self::CalculateSize`] for every container
    /// currently listed (after the filter). Bound to `C` there only.
    CalculateAllSizes,
    /// Storage blobs view: sort by the next / previous column (NAME → SIZE →
    /// CONTENT-TYPE → LAST MODIFIED → TYPE), ascending. Bound to `Tab` /
    /// `Shift+Tab` there only.
    CycleSort,
    CycleSortBack,
    /// Storage blobs view: flip the sort direction. Bound to `i` there only.
    InvertSort,
    /// Open the top-level Container Registries mode. Bound to `R` (capital so
    /// it doesn't collide with `r` = refresh).
    OpenRegistries,
    /// Logic Apps run-history view: open the pinned workflow's trigger firing
    /// history. Bound to `t` inside `LogicAppRuns` only.
    OpenTriggerHistory,
    Refresh,
    SetWindowHour,
    SetWindowDay,
    SetWindowWeek,
    /// Toggle word-wrap in the logs view so long source/message cells render
    /// as multi-line rows instead of being truncated. Bound to `w`.
    ToggleWrap,
    /// Open the dedicated env-vars page for the selected API asset. Bound to
    /// `e` while in Detail (in the logs views `e` stays errors-only). No-op for
    /// resource kinds without env vars.
    OpenEnvVars,
    /// Reveal / re-mask (k9s-style "decode") env-var values in the env-vars
    /// page. Bound to `x`.
    DecodeSecret,
    /// Open the guarded editor on the selected env var. Bound to `Ctrl+E` in the
    /// env-vars page only — the Ctrl modifier keeps write-mode deliberately hard
    /// to enter by accident.
    EditEnvVar,
    /// Open the guarded editor to add a new env var. Bound to `Ctrl+N` in the
    /// env-vars page only.
    AddEnvVar,
    Help,
    /// Open the vim/k9s-style command palette (`:`).
    StartCommand,
    /// Vim-style yank: copy something contextual (selected log line, displayed
    /// error, selected resource id, …) to the system clipboard via OSC52.
    Yank,
    /// Vim-style visual-line mode toggle (`V`). In the logs view this anchors a
    /// multi-line selection at the current row; `j`/`k` extend it and `y` yanks
    /// the whole span. Pressing `V` again (or `Esc`) cancels. No-op elsewhere.
    ToggleVisualLine,
    /// Open the contextual target (selected resource / subscription) in the
    /// Azure Portal in the system default browser.
    OpenInBrowser,
    /// Sentinel emitted on the *first* `g` of a `g g` chord. The event loop
    /// stashes pending state and waits for the second key. Also returned for
    /// any key the input handler doesn't recognise.
    Noop,
}

/// Translate a single key event into a logical [`Action`].
///
/// `view` is provided so view-specific keymaps can diverge later (currently
/// only used to decide that the help overlay treats every key as Back).
///
/// `search_active` reflects whether `state.resources_nav.filter_active` is set. When
/// the search input has focus, all *printable* keys belong to the input field
/// and we surface them as [`Action::Noop`]; only `Esc` (close) and `Enter`
/// (apply) reach the global handler.
///
/// The `g g` chord is **not** resolved here — it requires history. The caller
/// (event loop) holds the chord state and consults [`is_chord_starter`] /
/// [`resolve_chord`].
pub fn key_to_action(key: KeyEvent, view: View, search_active: bool) -> Action {
    // Ctrl+C first, before any mode-specific capture: raw mode disables
    // SIGINT, so the reflexive interrupt press must be honoured as a key or
    // it does nothing during a slow fetch. It mirrors Esc exactly (Back —
    // quit-confirm at the root, one level up elsewhere), including while the
    // search input owns printable keys.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Action::Back;
    }

    // `Ctrl-s` sends the logs search to the server. Resolved ahead of the
    // search-mode capture because it is the box's second commit key.
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && key.code == KeyCode::Char('s')
        && view == View::Logs
    {
        return Action::ServerSearch;
    }

    // Search-mode capture: the input field eats most keys, but vertical
    // navigation must continue to drive the underlying list so the user can
    // pick a row without leaving the search box.
    if search_active {
        return match key.code {
            KeyCode::Esc => Action::Back,
            KeyCode::Enter => Action::OpenSelected,
            KeyCode::Up => Action::MoveUp,
            KeyCode::Down => Action::MoveDown,
            KeyCode::PageDown => Action::HalfPageDown,
            KeyCode::PageUp => Action::HalfPageUp,
            _ => Action::Noop,
        };
    }

    // Help view: any key dismisses.
    if view == View::Help {
        return Action::Back;
    }

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    match key.code {
        KeyCode::Esc => Action::Back,

        // Guarded env-var write entry. Ctrl-gated and scoped to the env-vars
        // page so it can never collide with `e` (errors-only) / `n` (next match)
        // elsewhere, and so write mode takes a deliberate chord to enter.
        KeyCode::Char('e') if ctrl && view == View::EnvVars => Action::EditEnvVar,
        KeyCode::Char('n') if ctrl && view == View::EnvVars => Action::AddEnvVar,

        // Navigation
        KeyCode::Char('h') if !ctrl => Action::MoveLeft,
        KeyCode::Char('j') if !ctrl => Action::MoveDown,
        KeyCode::Char('k') if !ctrl => Action::MoveUp,
        // `l` is intentionally NOT bound to MoveRight: k9s-style, lowercase `l`
        // opens the logs view (see the `Char('l')` arm further down).
        KeyCode::Down => Action::MoveDown,
        KeyCode::Up => Action::MoveUp,
        KeyCode::Left => Action::MoveLeft,
        KeyCode::Right => Action::MoveRight,

        // Half-page jumps (Ctrl-d / Ctrl-u). NB ratatui PageUp/PageDown also map.
        KeyCode::Char('d') if ctrl => Action::HalfPageDown,
        KeyCode::Char('u') if ctrl => Action::HalfPageUp,
        KeyCode::PageDown => Action::HalfPageDown,
        KeyCode::PageUp => Action::HalfPageUp,

        // Top / bottom. `g` alone is a chord starter; the caller resolves `g g`.
        KeyCode::Char('G') => Action::GotoBottom,
        KeyCode::Char('g') => Action::Noop, // chord starter — handled by caller

        // Search match navigation (logs view consumes; other views ignore).
        KeyCode::Char('n') => Action::NextMatch,
        KeyCode::Char('N') => Action::PrevMatch,

        // Panel cycling — except in the logs view, where Tab / Shift+Tab cycle
        // the source filter (shown as a tab-bar). Routing it to a dedicated
        // action keeps `after_action` from treating it like a panel switch and
        // refetching the log buffer on every keystroke.
        KeyCode::Tab => match view {
            View::Logs
            | View::KeyVaultAccessLogs
            | View::RegistryAccessLogs
            | View::StorageAccessLogs
            | View::AppRegistrationSignIns
            | View::SqlAuditEvents => Action::CycleSourceFilter,
            View::StorageBlobs => Action::CycleSort,
            _ => Action::NextPanel,
        },
        KeyCode::BackTab => match view {
            View::Logs
            | View::KeyVaultAccessLogs
            | View::RegistryAccessLogs
            | View::StorageAccessLogs
            | View::AppRegistrationSignIns
            | View::SqlAuditEvents => Action::CycleSourceFilterBack,
            View::StorageBlobs => Action::CycleSortBack,
            _ => Action::PrevPanel,
        },

        KeyCode::Enter => Action::OpenSelected,

        // Action keys (uppercase or distinct from hjkl).
        // Lowercase `l` opens the logs view (k9s-style), but when the user is
        // *already* inside the logs/log-detail view we fall back to vim-style
        // MoveRight so the key isn't a no-op there. Uppercase `L` is kept as
        // a universal alias for muscle memory.
        KeyCode::Char('l') if !ctrl => match view {
            // Horizontal nav in views that use it; elsewhere `l` opens logs.
            // (In the KV access view it's inert — pressing `l` again inside
            // the log you just opened shouldn't re-enter it.)
            View::Logs
            | View::LogDetail
            | View::EnvVars
            | View::KeyVaultAccessLogs
            | View::RegistryAccessLogs
            | View::StorageAccessLogs
            | View::AppRegistrationSignIns
            | View::SqlAuditPrincipals
            | View::SqlAuditEvents
            | View::SqlAuditEventDetail
            | View::SqlSessions => Action::MoveRight,
            _ => Action::OpenLogs,
        },
        KeyCode::Char('L') => Action::OpenLogs,
        // `e` opens the env-vars page from Detail, but stays errors-only inside
        // the logs views (mirrors how `l` is context-aware).
        KeyCode::Char('e') => match view {
            View::Logs | View::LogDetail => Action::ToggleErrorsOnly,
            View::Detail => Action::OpenEnvVars,
            _ => Action::ToggleErrorsOnly,
        },
        // `E` seeks the next error line, auto-fetching older pages; scoped to
        // the logs view so it can't shadow future bindings elsewhere.
        KeyCode::Char('E') => match view {
            View::Logs => Action::JumpToError,
            _ => Action::Noop,
        },
        // `H` hides health-probe requests server-side; scoped like `E`.
        KeyCode::Char('H') => match view {
            View::Logs => Action::ToggleHideHealth,
            _ => Action::Noop,
        },
        // Access-logs-only keys, scoped so they stay free elsewhere.
        KeyCode::Char('m') => match view {
            View::KeyVaultAccessLogs
            | View::RegistryAccessLogs
            | View::StorageAccessLogs
            | View::AppRegistrationSignIns => Action::ToggleExcludeSelf,
            _ => Action::Noop,
        },
        KeyCode::Char('t') => match view {
            // On the registries list, `t` adjusts the PULLS column's window.
            View::KeyVaultAccessLogs
            | View::RegistryAccessLogs
            | View::StorageAccessLogs
            | View::AppRegistrationSignIns
            | View::Registries
            | View::SqlAuditPrincipals
            | View::SqlAuditEvents => Action::SetCustomWindow,
            View::LogicAppRuns => Action::OpenTriggerHistory,
            View::Logs => Action::ToggleLiveTail,
            _ => Action::Noop,
        },
        // `c` / `C` measure a container (all listed containers) on the storage
        // containers list. Scoped so the key stays free elsewhere; Ctrl+C was
        // already resolved to Back above.
        KeyCode::Char('c') => match view {
            View::StorageContainers => Action::CalculateSize,
            _ => Action::Noop,
        },
        KeyCode::Char('C') => match view {
            View::StorageContainers => Action::CalculateAllSizes,
            _ => Action::Noop,
        },
        KeyCode::Char('i') => match view {
            View::StorageBlobs => Action::InvertSort,
            _ => Action::Noop,
        },
        KeyCode::Char('x') => Action::DecodeSecret,
        KeyCode::Char('f') => Action::ToggleFavorite,
        KeyCode::Char('F') => Action::ToggleFavoritesOnly,
        KeyCode::Char('/') => Action::StartSearch,
        // `s` shells into a container (k9s-style) on the Container App Detail /
        // Logs views; the handler falls back to switch-subscription when the
        // resource isn't a Container App. Everywhere else it switches
        // subscription directly. (Log source cycling moved to `Tab`.)
        KeyCode::Char('s') => match view {
            View::Detail | View::Logs => Action::ShellIntoContainer,
            _ => Action::SwitchSubscription,
        },
        KeyCode::Char('S') => Action::OpenStorage,
        // `q` opens the queues list from the storage account overview (Enter
        // there opens the blob containers); inert elsewhere. Esc is the only
        // back / quit key, so `q` carries no global meaning.
        KeyCode::Char('q') => match view {
            View::StorageAccountOverview => Action::OpenQueues,
            _ => Action::Noop,
        },
        KeyCode::Char('R') => Action::OpenRegistries,
        KeyCode::Char('r') => Action::Refresh,
        // Digit-keyed time-range shortcuts, grouped numerically:
        // `0` → 1h (less than a day), `1` → 1d, `7` → 7d (a week).
        KeyCode::Char('0') => Action::SetWindowHour,
        KeyCode::Char('1') => Action::SetWindowDay,
        KeyCode::Char('7') => Action::SetWindowWeek,
        // `3` → 30d and `9` → 1y, only where that much lookback means
        // something (the audit views); inert elsewhere. `9` is the ladder's
        // top rung — `y` itself is taken by yank.
        KeyCode::Char('3') => match view {
            View::SqlAuditPrincipals | View::SqlAuditEvents | View::AppRegistrationSignIns => {
                Action::SetWindowMonth
            }
            _ => Action::Noop,
        },
        KeyCode::Char('9') => match view {
            View::SqlAuditPrincipals | View::SqlAuditEvents => Action::SetWindowYear,
            _ => Action::Noop,
        },
        // `u` → open sessions (live T-SQL ⚠), scoped to the SQL views so the
        // key stays free elsewhere.
        KeyCode::Char('u') => match view {
            View::SqlResources | View::SqlDetail | View::SqlAuditPrincipals => Action::OpenSessions,
            _ => Action::Noop,
        },
        KeyCode::Char('w') => Action::ToggleWrap,
        KeyCode::Char('?') => Action::Help,
        KeyCode::Char(':') => Action::StartCommand,
        KeyCode::Char('y') => Action::Yank,
        // Visual-line mode (k9s/vim `V`). Only the logs view acts on it; other
        // views let it fall through to the global handler as a no-op.
        KeyCode::Char('V') => Action::ToggleVisualLine,
        KeyCode::Char('o') => Action::OpenInBrowser,

        _ => Action::Noop,
    }
}

/// Returns `true` when this key event is the *first* `g` of a potential `g g`
/// chord. The event loop should stash the time and wait for the next key.
pub fn is_chord_starter(key: KeyEvent, search_active: bool) -> bool {
    !search_active
        && matches!(key.code, KeyCode::Char('g'))
        && !key.modifiers.contains(KeyModifiers::CONTROL)
}

/// Given a pending chord starter and the next key, return the resolved action
/// (and `true` if the chord was consumed). If the second key doesn't complete
/// any known chord, the caller should clear the pending state and process the
/// new key normally.
pub fn resolve_chord(starter: char, next: KeyEvent) -> Option<Action> {
    match (starter, next.code) {
        ('g', KeyCode::Char('g')) => Some(Action::GotoTop),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }
    fn key_shift(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::SHIFT)
    }
    fn key_ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn hjk_maps_to_directions_and_l_opens_logs() {
        // Lowercase `l` opens logs from non-logs views; inside the logs view
        // itself it falls back to MoveRight so it isn't a no-op there.
        let v = View::List;
        assert_eq!(key_to_action(key('h'), v, false), Action::MoveLeft);
        assert_eq!(key_to_action(key('j'), v, false), Action::MoveDown);
        assert_eq!(key_to_action(key('k'), v, false), Action::MoveUp);
        assert_eq!(key_to_action(key('l'), v, false), Action::OpenLogs);
        assert_eq!(
            key_to_action(key('l'), View::Logs, false),
            Action::MoveRight
        );
        assert_eq!(
            key_to_action(key('l'), View::LogDetail, false),
            Action::MoveRight
        );
    }

    #[test]
    fn arrow_keys_also_navigate() {
        let v = View::List;
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(key_to_action(down, v, false), Action::MoveDown);
        assert_eq!(key_to_action(up, v, false), Action::MoveUp);
    }

    #[test]
    fn both_cases_of_l_open_logs() {
        // Lowercase mimics k9s; uppercase is kept as an alias for muscle memory.
        let v = View::Detail;
        assert_eq!(key_to_action(key_shift('L'), v, false), Action::OpenLogs);
        assert_eq!(key_to_action(key('l'), v, false), Action::OpenLogs);
    }

    #[test]
    fn gg_chord_via_resolve_chord() {
        // First `g` is reported as a chord starter, returning Noop.
        assert_eq!(key_to_action(key('g'), View::List, false), Action::Noop);
        assert!(is_chord_starter(key('g'), false));
        // Second `g` resolves to GotoTop.
        assert_eq!(resolve_chord('g', key('g')), Some(Action::GotoTop));
        // `g` followed by something else does not resolve.
        assert!(resolve_chord('g', key('j')).is_none());
    }

    #[test]
    fn capital_g_jumps_to_bottom_directly() {
        assert_eq!(
            key_to_action(key_shift('G'), View::List, false),
            Action::GotoBottom
        );
    }

    #[test]
    fn search_active_captures_letters_but_lets_esc_and_enter_through() {
        let v = View::List;
        // Letters become Noop because the input field consumes them.
        assert_eq!(key_to_action(key('j'), v, true), Action::Noop);
        assert_eq!(key_to_action(key('q'), v, true), Action::Noop);
        assert_eq!(key_to_action(key('L'), v, true), Action::Noop);
        // Esc cancels search → Back.
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(key_to_action(esc, v, true), Action::Back);
        // Enter applies search → OpenSelected sentinel.
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(key_to_action(enter, v, true), Action::OpenSelected);
    }

    #[test]
    fn search_active_lets_arrow_keys_through_for_list_navigation() {
        let v = View::List;
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let pgdn = KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE);
        let pgup = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(key_to_action(down, v, true), Action::MoveDown);
        assert_eq!(key_to_action(up, v, true), Action::MoveUp);
        assert_eq!(key_to_action(pgdn, v, true), Action::HalfPageDown);
        assert_eq!(key_to_action(pgup, v, true), Action::HalfPageUp);
    }

    #[test]
    fn ctrl_d_and_ctrl_u_are_half_page() {
        let v = View::List;
        assert_eq!(key_to_action(key_ctrl('d'), v, false), Action::HalfPageDown);
        assert_eq!(key_to_action(key_ctrl('u'), v, false), Action::HalfPageUp);
        // Lowercase `d` without ctrl is no longer bound — `1` is the day-window
        // action now that `w` is repurposed for wrap.
        assert_eq!(key_to_action(key('d'), v, false), Action::Noop);
        assert_eq!(key_to_action(key('1'), v, false), Action::SetWindowDay);
    }

    #[test]
    fn capital_v_toggles_visual_line() {
        // `V` maps to the visual-line toggle; only the logs view acts on it,
        // but the keymap itself is view-independent.
        assert_eq!(
            key_to_action(key_shift('V'), View::Logs, false),
            Action::ToggleVisualLine
        );
        assert_eq!(
            key_to_action(key_shift('V'), View::List, false),
            Action::ToggleVisualLine
        );
    }

    #[test]
    fn capital_s_opens_storage_mode() {
        // Lowercase `s` switches subscription; capital `S` enters the
        // top-level Storage mode. Keep them distinct so muscle memory for
        // the existing subscription picker doesn't accidentally yank the
        // user out of their current view.
        let v = View::List;
        assert_eq!(
            key_to_action(key('s'), v, false),
            Action::SwitchSubscription
        );
        assert_eq!(key_to_action(key_shift('S'), v, false), Action::OpenStorage);
    }

    #[test]
    fn action_keys_match_table() {
        let v = View::List;
        assert_eq!(key_to_action(key('e'), v, false), Action::ToggleErrorsOnly);
        assert_eq!(key_to_action(key('f'), v, false), Action::ToggleFavorite);
        assert_eq!(
            key_to_action(key_shift('F'), v, false),
            Action::ToggleFavoritesOnly
        );
        assert_eq!(key_to_action(key('/'), v, false), Action::StartSearch);
        assert_eq!(
            key_to_action(key('s'), v, false),
            Action::SwitchSubscription
        );
        assert_eq!(key_to_action(key('r'), v, false), Action::Refresh);
        assert_eq!(key_to_action(key('0'), v, false), Action::SetWindowHour);
        assert_eq!(key_to_action(key('7'), v, false), Action::SetWindowWeek);
        assert_eq!(key_to_action(key('w'), v, false), Action::ToggleWrap);
        assert_eq!(key_to_action(key('?'), v, false), Action::Help);
        assert_eq!(key_to_action(key(':'), v, false), Action::StartCommand);
        assert_eq!(key_to_action(key('o'), v, false), Action::OpenInBrowser);
    }

    #[test]
    fn t_toggles_live_tail_in_logs_only() {
        assert_eq!(
            key_to_action(key('t'), View::Logs, false),
            Action::ToggleLiveTail
        );
        assert_eq!(key_to_action(key('t'), View::List, false), Action::Noop);
    }

    #[test]
    fn shift_h_toggles_hide_health_in_logs_only() {
        assert_eq!(
            key_to_action(key_shift('H'), View::Logs, false),
            Action::ToggleHideHealth
        );
        assert_eq!(
            key_to_action(key_shift('H'), View::List, false),
            Action::Noop
        );
        assert_eq!(
            key_to_action(key_shift('H'), View::LogDetail, false),
            Action::Noop
        );
    }

    #[test]
    fn s_shells_into_container_on_detail_and_logs() {
        // `s` is the k9s shell key on the Detail and Logs views (the handler
        // decides whether the resource is actually a Container App). Source
        // cycling moved to Tab; the per-line detail keeps switch-subscription.
        assert_eq!(
            key_to_action(key('s'), View::Detail, false),
            Action::ShellIntoContainer
        );
        assert_eq!(
            key_to_action(key('s'), View::Logs, false),
            Action::ShellIntoContainer
        );
        assert_eq!(
            key_to_action(key('s'), View::LogDetail, false),
            Action::SwitchSubscription
        );
    }

    #[test]
    fn ctrl_c_mirrors_esc_everywhere() {
        // Raw mode swallows SIGINT, so Ctrl+C must be an in-band key that
        // behaves exactly like Esc (Back) — in every view…
        for v in [View::List, View::Detail, View::Logs, View::EnvVars] {
            assert_eq!(key_to_action(key_ctrl('c'), v, false), Action::Back);
        }
        // …and even while the search input owns printable keys, where it
        // cancels the input like Esc instead of being swallowed as Noop.
        assert_eq!(key_to_action(key_ctrl('c'), View::List, true), Action::Back);
        // Plain `c` stays unbound.
        assert_eq!(key_to_action(key('c'), View::List, false), Action::Noop);
    }

    #[test]
    fn tab_cycles_panels() {
        let v = View::List;
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        let backtab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(key_to_action(tab, v, false), Action::NextPanel);
        assert_eq!(key_to_action(backtab, v, false), Action::PrevPanel);
    }

    #[test]
    fn help_view_dismisses_on_any_key() {
        assert_eq!(key_to_action(key('x'), View::Help, false), Action::Back);
        assert_eq!(key_to_action(key('?'), View::Help, false), Action::Back);
    }

    #[test]
    fn c_measures_containers_only_in_storage_containers_view() {
        assert_eq!(
            key_to_action(key('c'), View::StorageContainers, false),
            Action::CalculateSize
        );
        assert_eq!(
            key_to_action(key_shift('C'), View::StorageContainers, false),
            Action::CalculateAllSizes
        );
        // Free everywhere else — and Ctrl+C keeps its interrupt meaning.
        assert_eq!(key_to_action(key('c'), View::List, false), Action::Noop);
        assert_eq!(
            key_to_action(key('c'), View::StorageBlobs, false),
            Action::Noop
        );
        assert_eq!(
            key_to_action(key_ctrl('c'), View::StorageContainers, false),
            Action::Back
        );
    }

    #[test]
    fn q_opens_queues_only_from_storage_overview() {
        assert_eq!(
            key_to_action(key('q'), View::StorageAccountOverview, false),
            Action::OpenQueues
        );
        // `q` is no longer back / quit anywhere — Esc owns that.
        for v in [View::Subscriptions, View::List, View::StorageContainers] {
            assert_eq!(key_to_action(key('q'), v, false), Action::Noop);
        }
        // Uppercase `Q` is unbound.
        assert_eq!(
            key_to_action(key_shift('Q'), View::StorageAccountOverview, false),
            Action::Noop
        );
    }

    #[test]
    fn ctrl_e_n_enter_write_mode_only_inside_env_vars() {
        // Ctrl-gated + view-scoped so write mode is deliberate and never steals
        // `e` (errors-only) / `n` (next match) elsewhere.
        assert_eq!(
            key_to_action(key_ctrl('e'), View::EnvVars, false),
            Action::EditEnvVar
        );
        assert_eq!(
            key_to_action(key_ctrl('n'), View::EnvVars, false),
            Action::AddEnvVar
        );
        // Outside the env-vars page the chords fall through to their normal
        // (non-write) meanings.
        assert_eq!(
            key_to_action(key_ctrl('e'), View::Detail, false),
            Action::OpenEnvVars
        );
        assert_ne!(
            key_to_action(key_ctrl('n'), View::List, false),
            Action::AddEnvVar
        );
        // Plain (un-modified) e/n in the env-vars page must NOT enter write mode.
        assert_ne!(
            key_to_action(key('e'), View::EnvVars, false),
            Action::EditEnvVar
        );
        assert_ne!(
            key_to_action(key('n'), View::EnvVars, false),
            Action::AddEnvVar
        );
    }

    #[test]
    fn ctrl_s_is_server_search_in_logs_even_while_typing() {
        assert_eq!(
            key_to_action(key_ctrl('s'), View::Logs, false),
            Action::ServerSearch
        );
        assert_eq!(
            key_to_action(key_ctrl('s'), View::Logs, true),
            Action::ServerSearch
        );
        // Plain `s` keeps its meaning, and the chord is inert elsewhere.
        assert_eq!(
            key_to_action(key('s'), View::Logs, false),
            Action::ShellIntoContainer
        );
        assert_ne!(
            key_to_action(key_ctrl('s'), View::List, false),
            Action::ServerSearch
        );
    }
}
