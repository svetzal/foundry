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

A retried submission with the same request ID returns the original
investigation. A new submission with a new ID is a separate instruction.

## Operational observations

An anomaly in the ops digest can open an investigation. Foundry recognizes a
repeated observation by the ID of its source event. The page marks these
entries as operational observations.

The executive reads the registry and recent records for tasks, campaigns, and
initiatives. It can request a provider check on the daemon host. Foundry
records the result and gives it to Codex for assessment.

Each check uses a live request and counts against the account's usage.

Each operator instruction can start one task, campaign, or initiative.
Select a single run for one task. A campaign has two cycles. An initiative
starts with a campaign in the selected project and a shared budget of two cycles.

If a delegated campaign asks for a missing cycle outcome, the executive can
supply the matching work-item result and request one recheck. You can open the
campaign to inspect the evidence or supply new evidence yourself.

Use the source page to change its budget, pause a campaign, or answer a source
question.

Foundry keeps `executive.json` and `executive-observations.json` beside
the work-item ledger. By default, these files are in the Foundry home.
The daemon publishes updates to the dashboard. If an assessment fails because
the provider is unavailable, the daemon retries with increasing delays.
