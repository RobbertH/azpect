# azpect

A terminal UI for inspecting the health of Azure APIs at a glance.
Inspired by [k9s](https://github.com/derailed/k9s) and [flowrs](https://github.com/jvanbuel/flowrs), with vim-like keybindings.

`azpect` lists Function Apps, Web Apps, API Management instances, Container Apps, and Application Gateways across every subscription you can access. It also drills into Storage accounts (containers / blobs browsed folder by folder, sortable and paged, plus queues with approximate message counts and a read-only peek of the first 32 messages), Container Registries (repositories / tags), Cosmos DB (databases / containers with item counts / paged, filterable items), Key Vaults (secrets + certificates, metadata only), Service Bus (queues / topics / subscriptions, with active and dead-letter message counts), and Entra ID App registrations (credential health, last sign-in, and a per-app sign-in log via Microsoft Graph — handy for spotting registrations nothing uses anymore).

![API resources across subscriptions, with health badges](https://raw.githubusercontent.com/RobbertH/azpect/main/assets/apis.png)

## Install

### Homebrew (macOS, Linux)

```sh
brew install RobbertH/tap/azpect
```

Or tap once and install by name:

```sh
brew tap RobbertH/tap
brew install azpect
```

Upgrade later with `brew upgrade azpect`.

## CLI

`azpect` also has read-only commands that print a short result and exit:
`resources`, `health`, `logs` and `metrics`. Scripts and AI agents can use them
to investigate your Azure resources with the same `az login` session as the TUI.

See the [CLI README](src/cli/README.md) for examples, options, and a skill that
you can give to your AI agents.

The CLI is experimental: command names, options and the output format (text
and `--json`) can change in any release.

## Demo mode

```sh
azpect --demo
```

Browses a built-in mock tenant (the fictional "Contoso" company) with fake
subscriptions, resources, metrics, and logs. No `az login` needed and no
network calls are made — handy for trying the UI, demos, and screenshots.

## Configuration

State (favorites, last subscription, last category, theme, default time
window) is stored under `${XDG_CONFIG_HOME:-~/.config}/azpect/config.toml`.
The file is created on first run. On launch azpect reopens the top-level
section (apis, storage, registries, …) you were in when you last quit.

In every list of named things — resources, storage accounts, queues, blobs,
secrets, … — `f` stars the row under the cursor and `F` shows only the
starred ones.

Line numbers are off by default. `:set number` (or `:set nu`) shows them,
`:set nonumber` hides them, `:set number!` toggles; the choice is saved as
`line_numbers` in the config file. `:N` jumps to line N either way.

## Authentication

`azpect` uses the [azure_identity](https://docs.rs/azure_identity/latest/azure_identity/) crate's
`DefaultAzureCredential`, which picks up your existing `az login` session.
`az` must be on your `PATH`.

## License

MIT OR Apache-2.0.
