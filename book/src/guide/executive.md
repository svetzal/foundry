# Executive

The executive looks for work that has stopped and settles it. It repairs what it
can, decides what it may, and asks you the rest in plain words. It also carries
out instructions you give it.

Use the Executive page in ops-visualizer to read its records, answer its
questions and submit instructions. Foundry keeps every record when you close the
browser. The daemon runs assessments and decisions through its local Codex CLI.
Check the login with `codex login status` under the account that runs the daemon.

## What Foundry settles itself

The daemon reads the work-item ledger, the campaigns, the registry and the
policy when work changes, and at least once a minute. Each of these is one
obligation, with one record:

| What it finds | What it does |
|---------------|--------------|
| An open follow-up: work a landed task left over, or red CI on the main branch | Continues it |
| A preserved task | Resumes it from where it stopped |
| A failed task | Runs it again. Landing settles the failed one |
| A project whose newest maintenance run failed | Repairs the gates that failed |
| An escalated campaign outside an initiative | Decides, or asks you |

Work and its continuations count as one obligation. A repair that fails is the
next attempt of the same obligation, not a new record.

The executive leaves these alone:

- work of a live campaign or initiative, and the escalations of its members
- work that is queued, running or held
- major upgrades, which the nightly retries
- projects that are skipped, unregistered or excluded by the policy
- work that you cancelled or closed

When something else settles an obligation first, its record completes. The
record states an outcome only when the executive's own work, or your answer,
changed something.

### Repairs

A repair is an ordinary task. The scheduler paces it, and its gates and review
are the usual ones. The work item names **Foundry executive (standing
authority)** as its origin.

- The first attempt at follow-up or preserved work continues it as it is.
- A later attempt also gets the reason the last one stopped.
- After two attempts, the executive asks you.
- When someone cancels a repair, the executive asks before it tries again.
- At most two repairs wait or run at once. The oldest obligation goes first.

### Failed maintenance

A nightly run maintains a project first and iterates on it afterwards.
Maintenance repairs red gates itself, so the executive acts only on what
maintenance could not repair. It reads the trace of the failed run:

- **Maintenance ran, and required gates still failed.** The executive queues a
  repair. The task names each failed gate, its command and its output. It may
  not weaken, skip or reconfigure a gate.
- **The run stopped before maintenance ran.** The executive does nothing and
  opens no record. The next nightly maintains the project first.
- **The project has `maintain` disabled.** Nothing else would repair it. The
  executive queues a repair for its failed gates straight away.
- **No gate failed.** The cause is a login, the network or something similar.
  The executive waits for the next nightly. After three such failures in a row
  it asks you.

When three or more projects fail in one nightly without a failed gate, the
cause is on the host. The fleet observation reports it once.

After a repair lands, the executive waits for the next maintenance run. Only a
newer failure opens the record again.

### Decisions

For an escalated campaign, the executive reads the campaign record and the
project's checkout. It cannot write. It decides only when the answer stays
inside the mission, the done evidence and the recorded owner decisions, an
ordinary commit can reverse it, and one option is clearly better.

It asks you about more scope, public API or production behaviour, infrastructure,
credentials, money, releases, deleting data, weaker gates or security findings,
and anything you reserved. The daemon also makes it ask when:

- the campaign has used all its cycles
- the campaign has no `authorized_by` owner
- two of its decisions have not led to a landed cycle

A decision is recorded on the campaign with **Foundry executive (standing
authority)** as its author, never your name. The campaign then advances. If the
escalation changed in the meantime, nothing is recorded.

## Answer a question

A record that needs you shows one question, why Foundry did not settle it, and
usually a few options. One option can be marked as recommended. Choose an option,
write an answer, or do both.

- **For a campaign,** the option's decision and your words are recorded as your
  decision, and the campaign continues. If the campaign has used all its cycles,
  your answer also adds 2. The question says so.
- **For a repair,** **Try again** starts another repair with your words as
  guidance and allows two attempts. **Leave it** closes the unfinished work. For
  maintenance, a later failed night starts again.
- **For an instruction that follows work,** your answer goes to that task,
  campaign or initiative.
- **For any other instruction or observation,** your answer starts a new
  assessment with the original permission.

You can also answer on the campaign's page or with the CLI. The question then
completes itself. If Foundry cannot carry out an answer, the question comes back
with the reason.

## Queue an instruction

1. Open **Executive** in the Foundry navigation.
2. Check the daemon host in the sidebar.
3. Enter the outcome you want. Include any limits that apply to this work.
4. Select a permission. Use **Investigate only** to request a finding.
5. Select a registered project if you authorize a single run, campaign, or
   initiative.
6. Select **Queue instruction**.

Each instruction can start one task, campaign, or initiative. A campaign has two
cycles. An initiative starts with a campaign in the selected project and a shared
budget of two cycles.

When you request work, the executive checks whether it can start the work or
follow an existing item. If it returns advice alone, Foundry asks it to choose an
action. A second advice-only response leaves the request open for attention and
states that no work started. An instruction whose work Foundry is already
repairing waits for that repair.

A retried submission with the same request ID returns the original record.

## Operational observations

An urgent anomaly in the ops digest, such as a nightly that failed across the
fleet, can open an investigation. Foundry recognizes a repeated observation by the
ID of its source event. The executive reads the registry and recent records, and
can request a provider check on the daemon host. Each check uses a live request
and counts against the account's usage.

Reports of the work reconciler and of campaign escalations or completions open
no investigation. The executive reads the ledger and the campaigns instead.

## Policy

Set what the executive may do in `executive-policy.json`, beside the daemon's
work-item ledger. Every field is optional:

```json
{
  "self_heal": true,
  "self_heal_excluded_projects": ["foundry"],
  "max_active_repairs": 2,
  "campaign_settlement_recheck_projects": ["sample-rs"]
}
```

| Field | Default | Meaning |
|-------|---------|---------|
| `self_heal` | `true` | Repair work and decide escalations without being asked |
| `self_heal_excluded_projects` | `[]` | Projects the executive leaves alone |
| `max_active_repairs` | `2` | Most executive repairs waiting or running at once |
| `campaign_settlement_recheck_projects` | `[]` | Projects whose delegated campaigns may be rechecked from settled evidence |

A missing file means the defaults. When the file cannot be read, or names an
unknown field, the executive takes no action of its own, logs a warning and
leaves its records as they are. When you turn `self_heal` off or exclude a
project, its open records complete. Repairs that are already queued stay queued.

Exclude `foundry` on a production daemon. Foundry must not change itself there.

### Campaign settlement rechecks

A campaign that an instruction started can ask for the outcome of its own cycle.
When its ledger entry answers the whole request, the executive recommends that
evidence. For projects listed in the policy it submits the evidence itself. This
requires an exact project match, an active campaign and remaining cycles. Another
request for the same outcome goes to you.

## Files

Foundry keeps `executive.json` and `executive-observations.json` beside the
work-item ledger. If a check fails because a provider or a store is unavailable,
the daemon retries it with increasing delays.
