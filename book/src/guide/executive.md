# Executive

The executive looks for work that has stopped and settles it. It repairs what it
can, decides what it may, and asks you the rest in plain words. It also carries
out instructions you give it.

Use the Executive page in ops-visualizer to read its records, answer its
questions and submit instructions. You can also answer with
[`foundry queue answer`](./work-queue.md#answer-a-question). Foundry keeps every record when you close the
browser. The daemon uses Codex by default. Check `codex login status` or
`claude auth status` under the account that runs the daemon.

## Ask a follow-up

Open a conversation on the Executive page to ask about an investigation.
Foundry saves the question before calling the agent. If the daemon restarts
before it saves the answer, it asks again. Only one question can wait for an
answer per investigation. Questions cannot approve decisions or start work.
Use the decision controls to give an answer that authorizes work.

## Investigate stopped work

Open the investigation and ask "Which attempt failed? Compare the review
with the preserved workflow and check whether this repository can use
the runners." An initial instruction and a follow-up can both request
evidence. On a repair question, choosing **Try again** passes the latest
successful reply (up to 3,000 characters) to the next repair for verification.
An unanswered or failed last question passes no findings.

Foundry gives the model a query guide on each turn. The daemon handles up
to four batches of four reads. A project investigation stays in that project.
A general investigation can choose any registered project. The daemon can
also read the Operations runner guide, ARM image definition and x64 package
list. It uses the Operations checkout that contains the intake directory.

- Work history is paged by submission time. A work item links to its
  verification trace and preserved branch. Foundry reads the last four
  linked agents' final reports from the start and settlement months.
  Tool output and private reasoning stay out of the reports.
- Git reads use the local checkout. They never fetch, switch branches or
  change files. Use the preserved ref to inspect work that has not landed.
- GitHub reads use the daemon account's `gh` access. They cover repository
  metadata, recent Actions runs, jobs and runner groups visible to the
  repository. Check totals for partial lists. A denied group lookup leaves
  eligibility unknown. Provisioning files describe the intended image.
  They cannot attest to a running machine.

The model receives bounded excerpts. Foundry filters common secret patterns
and sensitive filenames. Keep secrets out of tracked files and reports.
The executive has no general shell or GitHub write command.

## Investigation sessions

The executive uses the Codex `deep` model in `agents.json` for assessments,
campaign decisions and recovery checks. Claude assessments and Codex login
probes use their provider's `balanced` model.

For instructions and observations, Foundry saves the assessment provider and
conversation ID in the investigation journal. Each assessment starts a new CLI
process. The provider keeps the conversation on the daemon host. Each turn
has its own session log and usage record.

After a restart, Foundry reads the journal and checks the current work state.
When another assessment is due, it resumes the saved conversation with the
current evidence. If the provider reports that the conversation is missing,
Foundry can start a fresh conversation with the journal and current evidence.
An interrupted first turn can also start fresh. A login failure keeps the
saved ID for retry.

Only Foundry acts on an assessment. If a diagnostic was reserved but its
result was lost, Foundry reports an unknown outcome and does not repeat it.
A pending dispatch keeps its original admission ID.

To use Claude for new assessments, set `assessment_provider` to `claude`.
Existing investigations keep their provider. Campaign decisions and recovery
checks keep their separate Codex calls.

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
| An active campaign that has run a cycle and that nothing continues | Advances it |
| An active campaign that stopped because something was unavailable | Waits, then checks again |
| An active campaign that waits for evidence or a precondition | Asks you once |
| A failed run that a later run of the same kind has done again | Closes it, and names the later run |
| A failed release, remediation or other run that may change a repository | Asks you once |
| A failed run that only reads, and that no schedule repeats | Closes it after ten minutes |
| A scheduled run that failed three times in a row | Asks you once |

Work and its continuations count as one obligation. A repair that fails is the
next attempt of the same obligation, not a new record.

The executive leaves these to something else:

- work of a live campaign or initiative that is still moving
- work that is queued, running or held
- major upgrades, while the nightly retries them
- failed validations, digests and scans, while a nightly or a sentinel runs them
  again and fewer than three have failed in a row
- work that you cancelled, closed or kept

It does nothing in a project that is skipped, unregistered or excluded by the
policy. Stopped work there waits for you.

### Every stopped item has a holder

Each item in `preserved`, `needs_decision` or `failed` is held by Foundry, held
by you, or kept because you asked for that. `foundry queue open` sorts them that
way, and `foundry queue show <id>` prints the next step. Foundry says it holds an
item only when something in Foundry acts on it: a repair, a scheduled run, or a
campaign that is moving. See
[Who settles stopped work](./work-queue.md#who-settles-stopped-work).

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
- At most two repairs wait or run at once. The oldest obligation goes first. The
  others say that they wait their turn.

### Work no repair fits

Foundry never repeats a release or a remediation by itself. The same goes for
any other failed run that may change a repository and that no schedule repeats.
It asks you one question:

- **Start it again** starts the same run once more and closes the failed work.
- **Close it** closes the failed work and does nothing else.

All failures of the same run in one project share that question. At most three
questions of this kind wait for you at a time. The oldest failure comes first.

### Runs that a schedule repeats

A failed validation, digest, scan or nightly summary waits for the next scheduled
run. A good run closes it. After three failures in a row, Foundry stops waiting
and asks you the question above. When you close it, Foundry asks again only after
three further failures.

An open security finding works the same way. When three good nightly runs have
passed and none had a clean audit, Foundry asks you.

### Runs that only read

Some runs change no repository: a drift scout, a dependency listing, a
validation, a digest, or a supply-chain scan with automatic fixes off. When one
fails and no schedule repeats it, nothing is left to repair. Foundry waits ten
minutes, so that whoever started it sees the failure. Then it closes the item
with the reason. Run it again when you need it.

### Work that waits for other work

A task that waited for work that did not land asks whether to run without it, or
to close it. While that other work is still to be settled, the task waits with
it and asks nothing.

A major upgrade becomes a question when three good nightly runs have passed it
by, or when no nightly would take it up.

### Campaigns that stand still

An active campaign can stop with nothing left to continue it. Its last advance
failed, or its last work settled and no advance followed. The executive advances
it, ten minutes later at the earliest. The limit of two attempts applies. When
you cancelled or closed the campaign's last work, the executive asks first.

It never advances a paused campaign or a member of an initiative. It also leaves
a campaign alone that has run no cycle or has used all its cycles, unless a
failed advance is what stopped it.

### Blocked campaigns

A campaign that meets a problem outside its project records an
[operational recovery](./campaigns.md#operational-recovery) and stops. For an
active campaign outside an initiative, the next step depends on the kind:

| Kind | What the executive does |
|------|-------------------------|
| `runner_unavailable`, `environment_unavailable`, `capability_unavailable`, `access_unavailable` | These can pass without anyone doing something. It checks again 15 minutes after the campaign stopped. If the campaign is still blocked, it checks once more an hour after that. Then it asks you |
| `missing_evidence`, `unmet_precondition` | Only you can say when this is fixed. It asks you straight away. A planning prompt over the campaign's [limit](./campaigns.md#changing-the-prompt-limit) is an `unmet_precondition` |

A check resolves the recovery and advances the campaign, as
`foundry campaign recover` followed by `foundry campaign advance` would. It
records no owner decision and adds no cycles.

The question is **Is what blocks the campaign fixed?**

- **It is fixed, try again** checks the campaign now. Your words go to the
  campaign as the evidence of what changed. When it is still blocked, Foundry
  asks again.
- **Leave it** pauses the campaign. Continue it with `foundry campaign resume`.

A blocked campaign is one record, however often a check fails. It shows in
`foundry queue open` even when no work item stopped. If you recover the campaign
yourself, the record completes.

### Failed maintenance

A nightly run maintains a project first and iterates on it afterwards.
Maintenance repairs red gates itself, so the executive acts only on what
maintenance could not repair. It reads the trace of the failed run:

- **Maintenance ran, and required gates still failed.** The executive queues a
  repair. The task names each failed gate, its command and its output. It may
  not weaken, skip or reconfigure a gate.
- **The run stopped before maintenance ran.** The executive does nothing and
  opens no record. The next nightly maintains the project first. After three
  such failures in a row it queues a repair for the failed gates.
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
- **For a stopped or blocked campaign,** trying again advances it. **Leave it**
  pauses it.
- **For an instruction that follows work,** your answer goes to that task,
  campaign or initiative.
- **For any other instruction or observation,** your answer starts a new
  assessment with the original permission.

You can also decide on the campaign's page, or settle the work with the CLI. The question then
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
  "assessment_provider": "codex",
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
leaves its records as they are. Stopped work then waits for you, and its next
step says to repair the file. When you turn `self_heal` off or exclude a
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
