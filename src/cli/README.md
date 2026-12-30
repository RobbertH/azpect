# azpect CLI

These read-only commands print their result and exit, so scripts and AI agents
can use the same `az login` session as the TUI:

```sh
azpect resources --kind contapp --name checkout
azpect health ca-checkout-api
azpect logs ca-checkout-api --since 1d --errors --search redis --limit 20
azpect metrics ca-checkout-api --since 7d
```

> **Experimental.** Command names, options and the output format (text and
> `--json`) can change in any release, without a major version bump. If a
> script depends on the output, pin the `azpect` version.

The default output is short: tab-separated tables and one line per log row.
Add `--json` for the full data. A resource is its exact name, or its full Azure
ID when more than one resource has that name. `--since` accepts `1h`, `1d` or
`7d`. When there are older log rows, the last line gives the `--before` value
for the next page; keep the other options the same.

The commands do not print app settings, Key Vault values, or the hidden tags
that hold App Insights keys. Log rows are printed as they are, so they can
contain anything that your apps write to their logs.

Errors go to stderr with a non-zero exit code. Add `--demo` to try the commands
without a login.

## Skill for AI agents

[`skills/azpect/SKILL.md`](../../skills/azpect/SKILL.md) teaches an agent when and how
to use these commands. Copy the `skills/azpect` folder, or ask your agent to
copy it in your preferred skills folder.
