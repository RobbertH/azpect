---
name: azpect
description: Read-only Azure observability through the `azpect` CLI. Use to investigate why an Azure Function App, Web App, Container App, API Management or Application Gateway is failing or slow, to read its logs or metrics, or to find which of these resources exist.
---

# azpect

`azpect` uses the `az login` session of the user. It finds the subscription, the Log Analytics workspace and the correct log tables for you.

Always give a subcommand. `azpect` alone opens a full-screen TUI for humans, and your shell will hang.

## Investigate a resource

1. **Find the exact name.** `azpect resources --name <part of name>`. Skip this step if you have the exact name.
2. **Check the health.** `azpect health <name>` gives the status and the signals behind it for the last 24 hours. Note the time of the `worst 15m` line, if there is one.
3. **Read the errors.** `azpect logs <name> --since 1d --errors --limit 20`. Choose a `--since` window that includes the time from step 2.
4. **Read around the error.** Remove `--errors`, and use `--before` with a time just after the error, or `--search` with an ID or text from the error row.
5. **Compare the metrics.** `azpect metrics <name> --since 1d` shows if traffic, CPU or memory changed at the same time.

You are done when you can name the cause and show the log rows or numbers that prove it, or when you can say which data is missing.

## Keep the output small

The default output is a short summary. These options change how much you read:

- `--limit` sets the number of log rows. When there are older rows, the last line gives the `--before` value for the next page.
- `--search` and `--errors` filter in Azure, so the limit applies only to rows that match.
- `--hide-health` removes requests to health probe paths, such as `/healthz`. It is off by default.
- `--json` gives all columns and all data points. Use it when the text output does not have the field that you need.

`azpect <command> --help` lists all options.

## Read the results correctly

- **`IDLE`** means that the resource runs but had no traffic. It is not a failure.
- **`unknown`** in the 5xx line means that Azure gave no data. It does not mean zero errors.
- **No log rows** can mean a quiet app, or an app that does not send its logs to Log Analytics. Try `--since 7d` without filters before you decide.
- **`--errors` is wider or narrower than you expect** for two kinds. For API Management it includes 4xx. For Container Apps it matches words such as `error` or `exception`, so search for other text too.
- **Application Gateways** have health and metrics, but no logs.
- **Times** are in UTC.

## When a command fails

- **Login or token error:** ask the user to run `az login`.
- **More than one resource has the name:** use one of the full IDs from the error message.
- **`unrecognized subcommand`:** the installed version is too old. Ask the user to upgrade `azpect`.
- **Other Azure services**, such as Storage, Key Vault, Service Bus, Cosmos DB and SQL, are only in the TUI. Use `az` for them.
