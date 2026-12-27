//! One-shot, read-only queries for scripts and agents: `azpect resources`, `health`, `logs`, `metrics`.
//!
//! An agent pays for every token it reads, so the default output is small: few columns, few rows, and summaries
//! in place of data points. `--json` gives the full data.
//!
//! N.B.: Nothing here may change Azure or print secrets. App settings and Key Vault values stay in the TUI.

use anyhow::{anyhow, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use clap::{Args, Subcommand};
use serde_json::json;

use crate::azure::auth::AzureAuth;
use crate::azure::health::{self, ErrorCount, HealthReport};
use crate::azure::logs::{self, LogFilters, LogLine, LogsPage};
use crate::azure::metrics::{self, MetricKind, MetricSeries, MetricsResult, TimeRange};
use crate::azure::resources::{self, Resource, ResourceKind};
use crate::azure::subscriptions::{self, Subscription};
use crate::error::friendly_azure_error;

#[derive(Subcommand, Debug)]
pub enum Query {
    /// List resources in all subscriptions.
    Resources(ResourcesArgs),
    /// Show the health of one resource and the signals behind it.
    Health(HealthArgs),
    /// Show the log lines of one resource, newest first.
    Logs(LogsArgs),
    /// Summarize the metrics of one resource.
    Metrics(MetricsArgs),
}

#[derive(Args, Debug)]
pub struct ResourcesArgs {
    /// Only this kind: funcapp, webapp, apim, contapp or appgw.
    #[arg(long, value_parser = parse_kind)]
    kind: Option<ResourceKind>,
    /// Only names that contain this text (ignores case).
    #[arg(long)]
    name: Option<String>,
    /// Print the full data as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
pub struct HealthArgs {
    /// Resource name, or full Azure resource ID.
    resource: String,
    /// Print the full data as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
pub struct LogsArgs {
    /// Resource name, or full Azure resource ID.
    resource: String,
    /// Time window: 1h, 1d or 7d.
    #[arg(long, default_value = "1h", value_parser = parse_since)]
    since: TimeRange,
    /// Only errors. For APIM this includes 4xx. For Container Apps it matches words such as "error" or "exception".
    #[arg(long)]
    errors: bool,
    /// Only rows that contain this text (ignores case).
    #[arg(long)]
    search: Option<String>,
    /// Hide the traffic of health probes.
    #[arg(long)]
    hide_health: bool,
    /// Maximum number of rows. Rows that share the last timestamp are always shown together.
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=logs::PAGE_SIZE as i64))]
    limit: u32,
    /// Only rows older than this RFC 3339 time, inside the --since window. Use it to get the next page.
    #[arg(long)]
    before: Option<DateTime<Utc>>,
    /// Print the full data as JSON, with all columns of each row.
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
pub struct MetricsArgs {
    /// Resource name, or full Azure resource ID.
    resource: String,
    /// Time window: 1h, 1d or 7d.
    #[arg(long, default_value = "1h", value_parser = parse_since)]
    since: TimeRange,
    /// Print the full data as JSON, with all data points.
    #[arg(long)]
    json: bool,
}

/// Runs one query and returns the text for stdout.
pub async fn run(auth: &AzureAuth, query: Query) -> anyhow::Result<String> {
    match query {
        Query::Resources(args) => run_resources(auth, args).await,
        Query::Health(args) => run_health(auth, args).await,
        Query::Logs(args) => run_logs(auth, args).await,
        Query::Metrics(args) => run_metrics(auth, args).await,
    }
}

async fn run_resources(auth: &AzureAuth, args: ResourcesArgs) -> anyhow::Result<String> {
    let (subs, mut found) = load_inventory(auth).await?;
    let name = args.name.unwrap_or_default().to_lowercase();
    found
        .retain(|r| args.kind.is_none_or(|k| k == r.kind) && r.name.to_lowercase().contains(&name));
    if args.json {
        let rows: Vec<_> = found.iter().map(|r| resource_json(r, &subs)).collect();
        return Ok(format!("{}\n", json!(rows)));
    }
    Ok(resources_text(&found, &subs))
}

async fn run_health(auth: &AzureAuth, args: HealthArgs) -> anyhow::Result<String> {
    let resource = find_resource(auth, &args.resource).await?;
    let report = health::check(auth, &resource).await;
    if let (Err(availability), Err(metrics)) = (&report.availability, &report.metrics) {
        bail!(
            "no health data for {}. Availability: {}. Metrics: {}",
            resource.name,
            short_error(availability),
            short_error(metrics)
        );
    }
    if args.json {
        return Ok(format!("{}\n", health_json(&resource, &report)));
    }
    Ok(health_text(&resource, &report))
}

async fn run_logs(auth: &AzureAuth, args: LogsArgs) -> anyhow::Result<String> {
    // Without this check, a `--before` from a longer window gives "no rows", and that looks like the end of the logs
    if let Some(before) = args.before {
        if before <= Utc::now() - args.since.duration() {
            bail!(
                "--before {} is outside the --since {} window. Use a longer --since.",
                cursor(before),
                args.since.label()
            );
        }
    }
    let resource = find_resource(auth, &args.resource).await?;
    if !logs::supports_logs(resource.kind) {
        bail!(
            "azpect cannot read logs for {} resources",
            resource.kind.short_tag()
        );
    }
    let filters = LogFilters {
        errors_only: args.errors,
        hide_health: args.hide_health,
        search: args.search.as_deref(),
    };
    let page = logs::fetch(auth, &resource, args.since, filters, args.before, None)
        .await
        .map_err(azure_error)?;
    let (lines, next_before) = limit_page(page, args.limit as usize);
    if args.json {
        return Ok(format!("{}\n", logs_json(&lines, next_before)));
    }
    Ok(logs_text(&lines, next_before, args.since))
}

async fn run_metrics(auth: &AzureAuth, args: MetricsArgs) -> anyhow::Result<String> {
    let resource = find_resource(auth, &args.resource).await?;
    let result = metrics::fetch(auth, &resource, args.since)
        .await
        .map_err(azure_error)?;
    if args.json {
        return Ok(format!(
            "{}\n",
            json!({
                "id": resource.id,
                "since": args.since.label(),
                "interval": args.since.pretty_interval(),
                "series": result.series,
                "missing": result.missing,
            })
        ));
    }
    Ok(metrics_text(&result))
}

/// Accepts the same tags that `resources` prints, so an agent can copy one from the output.
fn parse_kind(s: &str) -> Result<ResourceKind, String> {
    [
        ResourceKind::FunctionApp,
        ResourceKind::WebApp,
        ResourceKind::Apim,
        ResourceKind::ContainerApp,
        ResourceKind::AppGateway,
    ]
    .into_iter()
    .find(|k| k.short_tag().eq_ignore_ascii_case(s))
    .ok_or_else(|| "use funcapp, webapp, apim, contapp or appgw".to_string())
}

fn parse_since(s: &str) -> Result<TimeRange, String> {
    [TimeRange::Hour, TimeRange::Day, TimeRange::Week]
        .into_iter()
        .find(|r| r.label() == s)
        .ok_or_else(|| "use 1h, 1d or 7d".to_string())
}

async fn load_inventory(auth: &AzureAuth) -> anyhow::Result<(Vec<Subscription>, Vec<Resource>)> {
    let subs = subscriptions::list(auth).await.map_err(azure_error)?;
    if subs.is_empty() {
        bail!("this login cannot see any Azure subscription. Try `az login`.");
    }
    let ids: Vec<String> = subs.iter().map(|s| s.id.clone()).collect();
    let found = resources::list(auth, &ids).await.map_err(azure_error)?;
    Ok((subs, found))
}

async fn find_resource(auth: &AzureAuth, wanted: &str) -> anyhow::Result<Resource> {
    let (_, all) = load_inventory(auth).await?;
    pick_resource(all, wanted)
}

/// Returns the resource with this exact name or ID (ignores case).
///
/// We never guess. The same name can exist in more than one subscription, and an agent would not notice that it
/// reads the logs of staging in place of production. Each error lists what to pass in the next call.
fn pick_resource(all: Vec<Resource>, wanted: &str) -> anyhow::Result<Resource> {
    let (mut matches, others): (Vec<_>, Vec<_>) = all
        .into_iter()
        .partition(|r| r.name.eq_ignore_ascii_case(wanted) || r.id.eq_ignore_ascii_case(wanted));
    if matches.len() > 1 {
        let ids: Vec<&str> = matches.iter().map(|r| r.id.as_str()).collect();
        bail!(
            "{} resources have the name {wanted}. Pass the full ID:\n{}",
            ids.len(),
            ids.join("\n")
        );
    }
    if let Some(resource) = matches.pop() {
        return Ok(resource);
    }

    let needle = wanted.to_lowercase();
    let similar: Vec<&str> = others
        .iter()
        .filter(|r| r.name.to_lowercase().contains(&needle))
        .map(|r| r.name.as_str())
        .take(10)
        .collect();
    if similar.is_empty() {
        bail!("no resource has the name {wanted}. Run `azpect resources` to list them.");
    }
    bail!(
        "no resource has the name {wanted}. Similar names: {}",
        similar.join(", ")
    );
}

/// Cuts the page to `limit` rows and returns the `--before` value for the next page, if there are older rows.
///
/// `--before` is a strict "older than", so a cut between two rows with the same timestamp would lose the second
/// row. We keep such rows together, and thus the page can be a little longer than `limit`.
fn limit_page(page: LogsPage, limit: usize) -> (Vec<LogLine>, Option<DateTime<Utc>>) {
    let mut lines = page.lines;
    let mut keep = limit.min(lines.len());
    while keep > 0 && keep < lines.len() && lines[keep].ts == lines[keep - 1].ts {
        keep += 1;
    }
    let has_older = page.has_more || keep < lines.len();
    lines.truncate(keep);
    let next_before = lines.last().map(|l| l.ts).filter(|_| has_older);
    (lines, next_before)
}

fn resources_text(found: &[Resource], subs: &[Subscription]) -> String {
    if found.is_empty() {
        return "no resources match\n".to_string();
    }
    let mut out = String::from("name\tkind\tstate\tresource_group\tsubscription\n");
    for r in found {
        let sub = subscription_name(r, subs);
        let state = r.state.as_deref().filter(|s| !s.is_empty()).unwrap_or("-");
        out.push_str(&format!(
            "{}\t{}\t{state}\t{}\t{sub}\n",
            r.name,
            r.kind.short_tag(),
            r.resource_group
        ));
    }
    out
}

/// Falls back to the subscription ID.
fn subscription_name<'a>(resource: &'a Resource, subs: &'a [Subscription]) -> &'a str {
    subs.iter()
        .find(|s| s.id.eq_ignore_ascii_case(&resource.subscription_id))
        .map_or(&resource.subscription_id, |s| &s.display_name)
}

fn resource_json(resource: &Resource, subs: &[Subscription]) -> serde_json::Value {
    let mut r = resource.clone();
    // The portal keeps the App Insights key and connection string in `hidden-link: ...` tags
    r.meta.tags.retain(|(k, _)| !k.starts_with("hidden-"));
    let mut value = json!(r);
    value["kind"] = json!(r.kind.short_tag());
    value["subscription"] = json!(subscription_name(resource, subs));
    value["meta"]["tags"] = pairs_json(&r.meta.tags);
    value
}

fn pairs_json(pairs: &[(String, String)]) -> serde_json::Value {
    pairs
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn health_text(resource: &Resource, report: &HealthReport) -> String {
    let mut out = format!(
        "{}\t{}\t{}\nstate: {}\n",
        resource.name,
        resource.kind.short_tag(),
        report.status.label(),
        resource.state.as_deref().unwrap_or("unknown")
    );
    match &report.availability {
        Ok(a) => {
            let reason = a.reason.as_ref().map(|r| format!(" ({r})"));
            out.push_str(&format!(
                "availability: {:?}{}\n",
                a.state,
                reason.unwrap_or_default()
            ));
        }
        Err(e) => out.push_str(&format!("availability: failed: {}\n", short_error(e))),
    }
    match &report.metrics {
        Ok(series) => {
            let window = health::window_errors(series).map_or("unknown".to_string(), |w| {
                ratio_text(&w, health::SUSTAINED_DEGRADED, health::SUSTAINED_CRITICAL)
            });
            out.push_str(&format!("5xx in 24h: {window}\n"));
            if let Some(bin) = health::worst_bin(series) {
                out.push_str(&format!(
                    "worst 15m from {}: {}\n",
                    bin.ts.to_rfc3339_opts(SecondsFormat::Secs, true),
                    ratio_text(&bin, health::SPIKE_DEGRADED, health::SPIKE_CRITICAL)
                ));
            }
        }
        Err(e) => out.push_str(&format!("5xx in 24h: failed: {}\n", short_error(e))),
    }
    out
}

/// Formats an error ratio with its limits, so that the reader can see why the badge has its value.
fn ratio_text(count: &ErrorCount, degraded: f64, critical: f64) -> String {
    format!(
        "{:.0} of {:.0} requests = {:.2}% (degraded > {:.0}%, critical > {:.0}%)",
        count.errors_5xx,
        count.requests,
        100.0 * count.ratio(),
        100.0 * degraded,
        100.0 * critical
    )
}

fn health_json(resource: &Resource, report: &HealthReport) -> serde_json::Value {
    let availability = match &report.availability {
        Ok(a) => json!({"state": a.state, "reason": a.reason}),
        Err(e) => json!({"error": short_error(e)}),
    };
    let last_24h = match &report.metrics {
        Ok(series) => json!({
            "total": health::window_errors(series),
            "worst_15m": health::worst_bin(series),
        }),
        Err(e) => json!({"error": short_error(e)}),
    };
    json!({
        "id": resource.id,
        "name": resource.name,
        "kind": resource.kind.short_tag(),
        "status": report.status.label(),
        "state": resource.state,
        "availability": availability,
        "last_24h": last_24h,
    })
}

fn azure_error(e: anyhow::Error) -> anyhow::Error {
    anyhow!(short_error(&format!("{e:#}")))
}

/// The readable part of an Azure error, cut to a fixed length. Azure Monitor can list every valid metric name in one
/// message, and that is a waste of tokens.
fn short_error(raw: &str) -> String {
    const MAX_CHARS: usize = 300;
    let message = friendly_azure_error(raw);
    match message.char_indices().nth(MAX_CHARS) {
        Some((end, _)) => format!("{}…", &message[..end]),
        None => message,
    }
}

fn logs_text(lines: &[LogLine], next_before: Option<DateTime<Utc>>, since: TimeRange) -> String {
    if lines.is_empty() {
        return format!("no log rows match in the last {}\n", since.label());
    }
    let mut out = String::new();
    for l in lines {
        // Stack traces have many lines and deep indents. One row per line keeps the output safe for grep and head.
        let message = message_text(l);
        let message = message.split_whitespace().collect::<Vec<_>>().join(" ");
        out.push_str(&format!(
            "{} {} {} {message}\n",
            l.ts.to_rfc3339_opts(SecondsFormat::Millis, true),
            format!("{:?}", l.level).to_uppercase(),
            l.source
        ));
    }
    if let Some(ts) = next_before {
        out.push_str(&format!(
            "# older rows: repeat with --before {}\n",
            cursor(ts)
        ));
    }
    out
}

/// App Insights request rows have no message column, so we build one from the columns that identify the request.
fn message_text(line: &LogLine) -> String {
    if !line.message.is_empty() {
        return line.message.clone();
    }
    ["ResultCode", "Name", "Url"]
        .iter()
        .filter_map(|column| line.fields.iter().find(|(k, _)| k == column))
        .map(|(_, v)| v.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

fn logs_json(lines: &[LogLine], next_before: Option<DateTime<Utc>>) -> serde_json::Value {
    let rows: Vec<_> = lines
        .iter()
        .map(|l| {
            json!({
                "ts": l.ts,
                "level": l.level,
                "source": l.source,
                "message": l.message,
                "fields": pairs_json(&l.fields),
            })
        })
        .collect();
    json!({"lines": rows, "next_before": next_before.map(cursor)})
}

/// Full precision, see `older_than_clause`: a rounded cursor skips rows.
fn cursor(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn metrics_text(result: &MetricsResult) -> String {
    let mut out = String::from("metric\tunit\ttotal\tavg\tmax\tmax_at\tlatest\tpeak_replica\n");
    for s in &result.series {
        out.push_str(&series_row(s));
    }
    let mut missing: Vec<String> = result
        .missing
        .iter()
        .map(|(kind, e)| format!("# {kind:?} not available: {}\n", short_error(e)))
        .collect();
    missing.sort();
    out.push_str(&missing.concat());
    out
}

fn series_row(s: &MetricSeries) -> String {
    let unit = if s.unit.is_empty() { "-" } else { &s.unit };
    let max = s.points.iter().max_by(|a, b| a.value.total_cmp(&b.value));
    let (Some(max), Some(latest)) = (max, s.latest()) else {
        return format!("{}\t{unit}\tno data\n", s.label);
    };
    // A sum has no meaning for levels such as memory. The unit alone is not enough: App Gateway capacity is a level,
    // but its unit is "count".
    let is_event_count = matches!(
        s.kind,
        MetricKind::Errors
            | MetricKind::ClientErrors
            | MetricKind::Traffic
            | MetricKind::Executions
    );
    let total = if is_event_count || s.unit == "s" {
        number(s.sum())
    } else {
        "-".to_string()
    };
    format!(
        "{}\t{unit}\t{total}\t{}\t{}\t{}\t{}\t{}\n",
        s.label,
        number(s.sum() / s.points.len() as f64),
        number(max.value),
        max.ts.to_rfc3339_opts(SecondsFormat::Secs, true),
        number(latest),
        s.peak_replica.map_or("-".to_string(), number)
    )
}

fn number(v: f64) -> String {
    if v.fract() == 0.0 || v.abs() >= 100.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::azure::health::HealthStatus;
    use crate::azure::logs::LogLevel;
    use crate::azure::metrics::MetricPoint;
    use crate::azure::resource_health::{AvailabilityState, ResourceAvailability};
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        query: Query,
    }

    async fn run_demo(args: &[&str]) -> anyhow::Result<String> {
        let cli = TestCli::try_parse_from([&["azpect"], args].concat())?;
        run(&AzureAuth::demo(), cli.query).await
    }

    fn at(minute: u32) -> DateTime<Utc> {
        format!("2020-01-01T00:{minute:02}:00Z").parse().unwrap()
    }

    fn resource(name: &str, resource_group: &str) -> Resource {
        Resource {
            id: format!("/subscriptions/s1/resourceGroups/{resource_group}/providers/p/{name}"),
            name: name.to_string(),
            kind: ResourceKind::FunctionApp,
            location: "westeurope".to_string(),
            resource_group: resource_group.to_string(),
            subscription_id: "s1".to_string(),
            state: Some("Running".to_string()),
            created_at: None,
            modified_at: None,
            meta: Default::default(),
        }
    }

    fn line(minute: u32, message: &str) -> LogLine {
        LogLine {
            ts: at(minute),
            level: LogLevel::Error,
            source: "AppTraces".to_string(),
            message: message.to_string(),
            fields: vec![("Level".to_string(), "Error".to_string())],
        }
    }

    fn page(lines: Vec<LogLine>, has_more: bool) -> LogsPage {
        LogsPage {
            lines,
            has_more,
            workspace_arm_id: None,
        }
    }

    fn series(kind: MetricKind, unit: &str, values: &[f64]) -> MetricSeries {
        MetricSeries {
            kind,
            label: format!("{kind:?}"),
            unit: unit.to_string(),
            points: (0..)
                .zip(values)
                .map(|(i, v)| MetricPoint {
                    ts: at(i * 15),
                    value: *v,
                })
                .collect(),
            peak_replica: None,
        }
    }

    #[test]
    fn pick_resource_matches_name_or_id_and_ignores_case() {
        let id = resource("api", "rg1").id;
        for wanted in ["API", id.to_uppercase().as_str()] {
            let all = vec![resource("api", "rg1"), resource("api-staging", "rg1")];
            assert_eq!(pick_resource(all, wanted).unwrap().id, id);
        }
    }

    #[test]
    fn pick_resource_lists_the_ids_when_the_name_is_not_unique() {
        let all = vec![resource("api", "rg1"), resource("api", "rg2")];
        let err = pick_resource(all, "api").unwrap_err().to_string();
        assert!(err.contains(&resource("api", "rg1").id));
        assert!(err.contains(&resource("api", "rg2").id));
    }

    #[test]
    fn pick_resource_never_accepts_a_partial_name_but_suggests_it() {
        let err = pick_resource(vec![resource("api-staging", "rg1")], "api").unwrap_err();
        assert!(err.to_string().contains("Similar names: api-staging"));
    }

    #[test]
    fn limit_page_keeps_rows_with_the_same_timestamp_together() {
        let lines = vec![line(3, "a"), line(2, "b"), line(2, "c"), line(1, "d")];
        let (kept, next_before) = limit_page(page(lines, false), 2);
        let messages: Vec<_> = kept.iter().map(|l| l.message.as_str()).collect();
        assert_eq!(messages, ["a", "b", "c"]);
        assert_eq!(next_before, Some(at(2)));
    }

    #[test]
    fn limit_page_gives_a_cursor_only_when_there_are_older_rows() {
        assert_eq!(limit_page(page(vec![line(1, "a")], false), 10).1, None);
        assert_eq!(
            limit_page(page(vec![line(1, "a")], true), 10).1,
            Some(at(1))
        );
        assert_eq!(limit_page(page(vec![], false), 10).1, None);
    }

    #[test]
    fn logs_text_puts_each_row_on_one_line() {
        let text = logs_text(&[line(1, "boom\n   at main")], Some(at(1)), TimeRange::Hour);
        assert_eq!(
            text,
            "2020-01-01T00:01:00.000Z ERROR AppTraces boom at main\n\
             # older rows: repeat with --before 2020-01-01T00:01:00Z\n"
        );
    }

    #[test]
    fn logs_text_describes_request_rows_that_have_no_message() {
        let mut request = line(1, "");
        request.fields = vec![
            ("Name".to_string(), "GET /orders".to_string()),
            ("ResultCode".to_string(), "500".to_string()),
        ];
        assert_eq!(
            logs_text(&[request], None, TimeRange::Hour),
            "2020-01-01T00:01:00.000Z ERROR AppTraces 500 GET /orders\n"
        );
    }

    #[test]
    fn resource_json_removes_the_tags_that_can_hold_secrets() {
        let mut r = resource("api", "rg1");
        r.meta.tags = vec![
            ("env".to_string(), "prod".to_string()),
            (
                "hidden-link: /app-insights-conn-string".to_string(),
                "InstrumentationKey=secret".to_string(),
            ),
        ];
        assert_eq!(
            resource_json(&r, &[])["meta"]["tags"],
            json!({"env": "prod"})
        );
    }

    #[test]
    fn health_text_shows_the_ratios_next_to_their_limits() {
        let report = HealthReport {
            status: HealthStatus::Degraded,
            availability: Ok(ResourceAvailability {
                state: AvailabilityState::Available,
                reason: None,
            }),
            metrics: Ok(vec![
                series(MetricKind::Errors, "count", &[0.0, 20.0]),
                series(MetricKind::Traffic, "count", &[900.0, 100.0]),
            ]),
        };
        assert_eq!(
            health_text(&resource("api", "rg1"), &report),
            "api\tFuncApp\tDEGRADED\n\
             state: Running\n\
             availability: Available\n\
             5xx in 24h: 20 of 1000 requests = 2.00% (degraded > 1%, critical > 5%)\n\
             worst 15m from 2020-01-01T00:15:00Z: 20 of 100 requests = 20.00% (degraded > 10%, critical > 30%)\n"
        );
    }

    #[test]
    fn health_text_shows_a_failed_signal() {
        let report = HealthReport {
            status: HealthStatus::Unknown,
            availability: Ok(ResourceAvailability {
                state: AvailabilityState::Unknown,
                reason: None,
            }),
            metrics: Err("azure api error 403: forbidden".to_string()),
        };
        assert!(health_text(&resource("api", "rg1"), &report)
            .ends_with("5xx in 24h: failed: azure api error 403: forbidden\n"));
    }

    #[test]
    fn short_error_cuts_long_messages() {
        assert_eq!(
            short_error(&"é".repeat(301)),
            format!("{}…", "é".repeat(300))
        );
        assert_eq!(short_error("short"), "short");
    }

    #[test]
    fn metrics_text_has_totals_for_events_but_not_for_levels() {
        let result = MetricsResult {
            series: vec![
                series(MetricKind::Traffic, "count", &[10.0, 30.0]),
                series(MetricKind::Memory, "bytes", &[100.0, 300.0]),
                series(MetricKind::Cpu, "count", &[10.0, 30.0]),
                series(MetricKind::Errors, "count", &[]),
            ],
            missing: [(MetricKind::Executions, "no table".to_string())].into(),
        };
        assert_eq!(
            metrics_text(&result),
            "metric\tunit\ttotal\tavg\tmax\tmax_at\tlatest\tpeak_replica\n\
             Traffic\tcount\t40\t20\t30\t2020-01-01T00:15:00Z\t30\t-\n\
             Memory\tbytes\t-\t200\t300\t2020-01-01T00:15:00Z\t300\t-\n\
             Cpu\tcount\t-\t20\t30\t2020-01-01T00:15:00Z\t30\t-\n\
             Errors\tcount\tno data\n\
             # Executions not available: no table\n"
        );
    }

    #[tokio::test]
    async fn resources_filters_by_kind_and_name() {
        let text = run_demo(&["resources", "--kind", "contapp", "--name", "CHECKOUT"])
            .await
            .unwrap();
        let names: Vec<_> = text
            .lines()
            .skip(1)
            .filter_map(|l| l.split('\t').next())
            .collect();
        assert_eq!(names, ["ca-checkout-api", "ca-checkout-api-stg"]);
    }

    #[tokio::test]
    async fn every_query_prints_valid_json() {
        for args in [
            &["resources", "--json"][..],
            &["health", "func-orders-prod", "--json"],
            &["logs", "func-orders-prod", "--since", "1d", "--json"],
            &["metrics", "func-orders-prod", "--json"],
        ] {
            let text = run_demo(args).await.unwrap();
            serde_json::from_str::<serde_json::Value>(&text).unwrap();
        }
    }

    #[tokio::test]
    async fn logs_for_an_application_gateway_is_a_clear_error() {
        let err = run_demo(&["logs", "agw-edge-prod"]).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "azpect cannot read logs for AppGW resources"
        );
    }

    #[tokio::test]
    async fn logs_before_returns_the_next_page() {
        let logs = ["logs", "func-orders-prod", "--since", "1d", "--limit", "3"];
        let first = run_demo(&logs).await.unwrap();
        let cursor = first.trim_end().rsplit(' ').next().unwrap();
        let second = run_demo(&[&logs[..], &["--before", cursor]].concat())
            .await
            .unwrap();
        // The timestamp column sorts as text, and the rows are newest first
        assert!(second.lines().next().unwrap()[..24] < first.lines().nth(2).unwrap()[..24]);
    }

    #[tokio::test]
    async fn logs_before_outside_the_window_is_an_error() {
        let err = run_demo(&[
            "logs",
            "func-orders-prod",
            "--before",
            "2020-01-01T00:00:00Z",
        ])
        .await
        .unwrap_err();
        assert!(err.to_string().contains("outside the --since 1h window"));
    }

    #[tokio::test]
    async fn invalid_option_values_are_rejected() {
        for args in [
            &["logs", "api", "--since", "2h"][..],
            &["logs", "api", "--limit", "0"],
            &["logs", "api", "--limit", "501"],
            &["resources", "--kind", "vm"],
        ] {
            assert!(run_demo(args).await.is_err(), "{args:?} must fail");
        }
    }
}
