# Executive

Use the Executive page in ops-visualizer to investigate activity or request new
work. Foundry keeps the instruction and its history when you close the browser.
The daemon runs assessments through its local Codex CLI. On a Mac signed in to
Codex with ChatGPT, the executive uses that login. You can check the login with
`codex login status` under the account that runs the daemon.

## Queue an instruction

1. Open **Executive** in the Foundry navigation.
2. Check the daemon host in the sidebar.
3. Enter the outcome you want. Include any limits that apply to this work.
4. Select a permission. Use **Investigate only** to request a finding.
5. Select a registered project if you authorize a single run, campaign, or
   initiative.
6. Select **Queue instruction**.

For example, ask the executive to inspect a maintenance failure and identify
which projects still need action. Select **Investigate only** for this request.

## Follow the work

Find the original instruction under **Investigations**. Open questions appear
first, followed by active work. The latest update tells you what the executive found
and what it is waiting for.
Follow the link to manage the work in its own page.

When the executive asks a question, enter evidence in the reply field.
The reply wakes the same investigation with its original permission. If a
linked campaign or initiative needs a decision, use its own controls.

When you request a task, campaign, or initiative, the executive checks whether
it can start the work or follow an existing item. If it returns advice alone,
Foundry asks it to choose an action. A second advice-only response leaves the
request open for attention and states that no work started.

A retried submission with the same request ID returns the original
investigation. A new submission with a new ID is a separate instruction.

## Operational observations

An anomaly in the ops digest can open an investigation. Foundry recognizes a
repeated observation by the ID of its source event. The page marks these
entries as operational observations.

The executive reads the registry and recent records for tasks, campaigns, and
initiatives. It can request a provider check on the daemon host. Foundry
records the result and gives it to Codex for assessment.

An observation of a campaign escalation closes itself when nobody waits for its
answer any more: the campaign left `escalated`, or it escalated again with a new
question. Its last update says which. A message that only repeats that the
campaign is escalated replaces nothing. The investigation stays open when you
have replied to it, when work or a maintenance run is linked to it, or when
Foundry has no record of the campaign.

Each check uses a live request and counts against the account's usage.

Each operator instruction can start one task, campaign, or initiative.
Select a single run for one task. A campaign has two cycles. An initiative
starts with a campaign in the selected project and a shared budget of two cycles.

## Reconciliation findings

Each open finding identifies a project, a condition, and the affected work item
or Git ref. The card shows how often Foundry saw it and when. **Assessed** means
the executive has explained the evidence. The finding stays open until a
successful, complete reconciliation shows the condition has cleared.

An unchanged sighting updates the card without an assessment. Changed evidence
starts another assessment on the same card. A recurrence after resolution
links to the previous occurrence. Older report-level investigations remain
in the history.

## Campaign settlement rechecks

Foundry can recommend supplying a missing cycle outcome when the delegated
campaign's own ledger entry answers the entire recovery request. It checks
the work item, the campaign, and the cycle. A failure before review can
explain why no Git ref exists. A request that requires a preserved ref still
needs that ref.

By default the executive presents the evidence for the operator to use in
the campaign recovery control. To authorize automatic rechecks for selected
projects, set `executive-policy.json` beside the daemon's work-item ledger.
For example:

```json
{"campaign_settlement_recheck_projects": ["sample-rs"]}
```

The executive reads this policy before applying the remedy. Automatic action
requires an exact project match, an active campaign delegated by this
instruction, and remaining cycle budget. Its history records the authorization
and whether the campaign accepted the evidence. Follow the campaign to verify
the outcome. Another request for the same settlement stops the automatic
retry. An unreadable policy prevents automatic action.

Use the source page to change its budget, pause a campaign, or answer a source
question.

Foundry keeps `executive.json` and `executive-observations.json` beside
the work-item ledger. By default, these files are in the Foundry home.
The daemon publishes updates to the dashboard. If an assessment fails because
the provider is unavailable, the daemon retries with increasing delays.
