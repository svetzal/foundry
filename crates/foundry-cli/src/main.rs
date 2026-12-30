#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

mod campaign_commands;
mod capture_commands;
mod commands;
mod daemon;
mod event_commands;
mod gates_commands;
mod init_commands;
mod initiative_commands;
mod origin;
mod pacing_commands;
mod queue_commands;
mod recovery_commands;
mod registry_commands;
mod render;
mod sentinel_commands;
mod workflow_commands;

pub mod proto {
    #![allow(clippy::all, clippy::pedantic)]
    tonic::include_proto!("foundry");
}

/// Arguments for `foundry task`.
///
/// A named group rather than inline fields so the dispatch arm stays one line.
#[derive(clap::Args)]
struct TaskArgs {
    /// Project name from registry
    project: String,

    /// Concrete task description for the coding agent
    description: String,

    /// Agent backend to run on: claude or codex
    /// (overrides the daemon default for this run)
    #[arg(long)]
    agent: Option<String>,

    /// Free-text note recorded with this dispatch in the work-item ledger,
    /// alongside this machine's hostname. Opaque — it changes nothing about how
    /// the task runs.
    #[arg(long)]
    origin: Option<String>,

    /// Start only after this work item has settled landed (repeatable). A
    /// dependency that settles any other way moves this task to
    /// `needs_decision`, where `queue release` runs it regardless.
    #[arg(long, value_name = "WORK_ITEM_ID")]
    after: Vec<String>,

    /// Start no earlier than this time: RFC 3339, or a duration from now such
    /// as 30m, 2h or 1d
    #[arg(long, value_name = "TIME|DURATION")]
    not_before: Option<String>,

    /// Record that this task follows up on an open work item (repeatable).
    /// Lineage only: the task's base and objective are unchanged, and it does
    /// not wait for the item. When this task lands, each continued item still
    /// open settles landed, superseded by it.
    #[arg(long, value_name = "WORK_ITEM_ID")]
    continues: Vec<String>,
}

impl TaskArgs {
    async fn run(&self, addr: &str) -> Result<()> {
        workflow_commands::task(
            addr,
            &self.project,
            &self.description,
            self.agent.as_deref(),
            self.origin.as_deref(),
            &workflow_commands::TaskOptions {
                after: &self.after,
                not_before: self.not_before.as_deref(),
                continues: &self.continues,
            },
        )
        .await
    }
}

#[derive(Parser)]
#[command(name = "foundry", about = "Foundry — engineering workflow controller")]
#[command(version)]
struct Cli {
    /// Daemon address to connect to
    #[arg(long, global = true)]
    addr: Option<String>,

    /// Skip daemon RPCs and use explicit offline file access where supported
    #[arg(long, global = true)]
    offline: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run a command with full logs and bounded output (example: foundry capture -- cargo test)
    Capture {
        #[arg(long)]
        log_dir: Option<std::path::PathBuf>,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Emit an event into the system
    Emit {
        /// Event type (e.g., `vulnerability_detected`)
        event_type: String,

        /// Target project
        #[arg(long)]
        project: String,

        /// Throttle level: full, `dry_run`
        #[arg(long, default_value = "full")]
        throttle: String,

        /// Additional payload as JSON
        #[arg(long)]
        payload: Option<String>,

        /// Wait for processing to complete, then show the trace
        #[arg(long)]
        wait: bool,
    },

    /// Show status of active workflows
    Status {
        /// Specific workflow ID (omit for all active)
        workflow_id: Option<String>,

        /// Filter to workflows whose trace contains the given span id.
        #[arg(long)]
        span: Option<String>,
    },

    /// Stream live events in real-time
    Watch {
        /// Filter by project name (omit for all projects)
        #[arg(long)]
        project: Option<String>,
    },

    /// View the trace of a completed event chain
    Trace {
        /// The root event ID to look up
        event_id: String,

        /// Show raw output and payloads for each block
        #[arg(long)]
        verbose: bool,

        /// Print events in chronological order (legacy 0.16 format).
        ///
        /// By default `trace` renders the OTel-shaped span tree. Use `--flat`
        /// to fall back to the pre-0.17 event-tree view.
        #[arg(long, default_value_t = false)]
        flat: bool,
    },

    /// Trigger a maintenance run for all or specific projects
    Run {
        /// Limit run to a single project by name
        #[arg(long)]
        project: Option<String>,

        /// Throttle level: full, `dry_run`
        #[arg(long, default_value = "full")]
        throttle: String,
    },

    /// Validate project gate health without running iterate/maintain
    Validate {
        /// Project names to validate (omit for --all)
        projects: Vec<String>,

        /// Validate all projects in registry
        #[arg(long)]
        all: bool,
    },

    /// Show durable trace history from the daemon or explicit offline trace files
    History {
        /// Date to show (YYYY-MM-DD); omit for recent 7 days
        date: Option<String>,

        /// Filter by project name
        #[arg(long)]
        project: Option<String>,
    },

    /// Run a single iteration cycle on a project
    Iterate {
        /// Project name from registry
        project: String,

        /// Agent backend to run on: claude or codex
        /// (overrides the daemon default for this run)
        #[arg(long)]
        agent: Option<String>,
    },

    /// Run one user-provided coding task on a project
    Task(TaskArgs),

    /// Show a project's outdated dependencies, what maintenance would apply
    /// under its update policy, and what the majors lane would dispatch.
    /// Changes nothing.
    Deps {
        /// Project name from registry
        project: String,

        /// Preview under this policy (patch, minor, major) instead of the
        /// registered one; the registry is not changed
        #[arg(long, value_parser = ["patch", "minor", "major"])]
        policy: Option<String>,
    },

    /// Scout a project for intent drift (bug candidates)
    Scout {
        /// Project name from registry
        project: String,

        /// Agent backend to run on: claude or codex
        /// (overrides the daemon default for this run)
        #[arg(long)]
        agent: Option<String>,
    },

    /// Check GitHub Actions pipeline health and remediate failures
    Pipeline {
        /// Project name from registry
        project: String,

        /// Agent backend to run on: claude or codex
        /// (overrides the daemon default for this run)
        #[arg(long)]
        agent: Option<String>,
    },

    /// Run an agent-driven release workflow for a project
    Release {
        /// Project name from registry
        project: String,

        /// Version bump type: patch, minor, or major (auto-detected if omitted)
        #[arg(long)]
        bump: Option<String>,
    },

    /// Install (or remove) the Foundry skill for Claude agents
    Init {
        /// Install into the project (.claude/skills/foundry/) instead of globally
        #[arg(long)]
        local: bool,

        /// Accepted for compatibility; global is the default (no-op)
        #[arg(long)]
        global: bool,

        /// Overwrite files even if an installed version is newer (downgrade)
        #[arg(long)]
        force: bool,

        /// Remove the installed Foundry skill and clean the lock entry
        #[arg(long)]
        remove: bool,

        /// Emit machine-readable JSON instead of human output
        #[arg(long)]
        json: bool,
    },

    /// Show or derive quality gates for a project
    Gates {
        /// Project name from registry
        project: Option<String>,

        /// Use a directory path instead of a registry project name
        #[arg(long)]
        dir: Option<String>,

        /// Derive gates by inspecting the project (writes .hone-gates.json)
        #[arg(long)]
        init: bool,
    },

    /// Inspect or control work items (queue, queue show, queue open, queue answer, queue close, queue cancel, queue hold, queue release, queue resume)
    ///
    /// `foundry queue` prints running, queued, stopped and recently settled work
    /// on one screen; `foundry queue show <id>` prints one item's full durable
    /// record followed by its `work_item_*` events; `foundry queue open` prints
    /// only what has stopped: what needs you, and what Foundry is settling
    /// itself. `close` discharges an open obligation; `cancel` withdraws
    /// waiting work; `hold` and `release` take a queued item out of the scheduler's hands and give it back.
    Queue {
        #[command(subcommand)]
        command: Option<QueueCommands>,

        /// Emit machine-readable JSON instead of human output
        #[arg(long)]
        json: bool,

        /// List only the items one source dispatched, as `<kind>:<ref>`:
        /// `campaign:<name>` (every cycle), `sentinel:<name>`,
        /// `operator:<host>` or `work_item:<parent id>`. Applies to the list
        /// forms, before or after `open`.
        #[arg(long, value_name = "KIND:REF", global = true)]
        source: Option<String>,
    },

    /// Manage the project registry
    #[command(subcommand)]
    Registry(Box<RegistryCommands>),

    /// Manage scheduled sentinels (proactive workflow triggers)
    #[command(subcommand)]
    Sentinel(SentinelCommands),

    /// Manage durable objective campaigns
    #[command(subcommand)]
    Campaign(CampaignCommands),
    /// Manage outcomes shared across registered projects
    #[command(subcommand)]
    Initiative(initiative_commands::Commands),
    /// Record and inspect findings shared by initiative members
    #[command(subcommand)]
    Finding(initiative_commands::FindingCommands),

    /// Inspect or control the pacing stage between admission and execution
    ///
    /// `pacing show` prints the limits in force, what is running per
    /// repository and on this host, every waiting item with its reason, and
    /// which lanes are paused. `pause` and `resume` stop and restart new
    /// starts in a lane (running items are untouched; the pause survives a
    /// daemon restart). `drain` pauses every lane and waits until nothing is
    /// running: the quiet point a daemon restart or a release promotion needs.
    #[command(subcommand)]
    Pacing(PacingCommands),
}

#[derive(Subcommand)]
enum PacingCommands {
    /// Show the limits, running and waiting items, and paused lanes
    Show {
        /// Emit machine-readable JSON instead of human output
        #[arg(long)]
        json: bool,
    },
    /// Stop new starts in a lane; running items are untouched
    Pause {
        /// Which lane: interactive, campaign, maintenance or all (the default)
        #[arg(long, default_value = "all")]
        lane: String,
        /// Operator context recorded beside this CLI's hostname
        #[arg(long)]
        origin: Option<String>,
    },
    /// Allow new starts in a lane again
    Resume {
        /// Which lane: interactive, campaign, maintenance or all (the default)
        #[arg(long, default_value = "all")]
        lane: String,
        /// Operator context recorded beside this CLI's hostname
        #[arg(long)]
        origin: Option<String>,
    },
    /// Pause every lane, then wait until nothing is running, printing each
    /// item as it settles; exits 0 when the daemon is idle
    Drain {
        /// Give up after this long (a duration such as 30m or 2h) and exit
        /// non-zero naming what still runs
        #[arg(long, value_name = "DURATION")]
        timeout: Option<String>,
        /// Operator context recorded beside this CLI's hostname
        #[arg(long)]
        origin: Option<String>,
    },
}

#[derive(Subcommand)]
enum CampaignCommands {
    /// Add a campaign from a JSON definition file
    Add { file: std::path::PathBuf },
    /// List campaigns
    List,
    /// Show one campaign: its definition, why it waits on its owner when
    /// escalated, what the owner can run now, and its cycles in the ledger
    Show {
        name: String,
        /// Emit machine-readable JSON instead of human output
        #[arg(long)]
        json: bool,
    },
    /// Show stage time, token usage, and external completion (example: foundry campaign report atlas --json)
    Report {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Derive and dispatch one next objective from live state
    Advance {
        name: String,

        /// Free-text note recorded with the dispatched cycle in the work-item
        /// ledger, alongside this machine's hostname. Opaque — it changes
        /// nothing about how the cycle runs.
        #[arg(long)]
        origin: Option<String>,
    },
    /// Pause automatic advancement
    Pause { name: String },
    /// Record a binding owner decision for the next formation
    ///
    /// On an active or paused campaign the decision is recorded and nothing
    /// else changes. On an escalated campaign it also returns the campaign to
    /// active.
    Decide {
        name: String,
        /// The decision; every later formation treats it as binding
        #[arg(long)]
        decision: String,
        /// Add owner-authorized cycles with the decision (escalated campaigns
        /// only; required when an escalated campaign has spent its budget).
        /// For a paused campaign, use `resume --add-cycles` instead
        #[arg(long, default_value_t = 0)]
        add_cycles: u64,
    },
    /// Change a campaign's done evidence or formation prompt limit with an
    /// auditable owner reason \[mutates\]
    ///
    /// Give exactly one of `--done-evidence` and `--formation-prompt-bytes`.
    ///
    /// `--done-evidence`: the file holds a JSON array in the shape of a definition's
    /// `done_evidence`. The change is recorded as an owner decision that keeps
    /// the previous and the new evidence. An escalated campaign returns to
    /// active, so its next advance re-forms against the new gates. Online, the
    /// new gates run once against trunk and their results are printed
    /// (example: `foundry campaign edit atlas --done-evidence gates.json --reason "grep matched README text"`)
    ///
    /// `--formation-prompt-bytes`: changes only the limit. The status stays, so
    /// an escalated campaign still waits for its answer, and a campaign that
    /// stopped on the limit plans again after `foundry campaign recover`
    /// (example: `foundry campaign edit atlas --formation-prompt-bytes 131072 --reason "long mission"`)
    #[command(group = clap::ArgGroup::new("change").required(true).args(["done_evidence", "formation_prompt_bytes"]))]
    Edit {
        name: String,
        /// JSON file with the replacement done-evidence array
        #[arg(long, value_name = "FILE")]
        done_evidence: Option<std::path::PathBuf>,
        /// Largest formation prompt, in bytes
        #[arg(long, value_name = "N")]
        formation_prompt_bytes: Option<usize>,
        /// Why it changes; formation reads it as a binding owner decision
        #[arg(long)]
        reason: String,
    },
    /// Mark an authorized campaign complete with an auditable reason
    Complete {
        name: String,
        #[arg(long)]
        reason: String,
    },
    /// Stop a campaign permanently with an auditable reason
    Cancel {
        name: String,
        #[arg(long)]
        reason: String,
        /// Terminate the in-flight cycle immediately, killing the running agent.
        /// Its work is committed and preserved, and its work item stays
        /// `preserved` in `foundry queue open` until you resume or close it
        #[arg(long)]
        now: bool,
        /// Throw away the terminated cycle's work instead of keeping it: the
        /// cycle's work item settles `cancelled` and its worktree and branch
        /// are removed (requires --now)
        #[arg(long)]
        discard_work: bool,
    },
    /// Reassess an operational blocker from new evidence \[mutates\]
    /// (example: `foundry campaign recover atlas --recovery recovery_123 --evidence "Toolchain installed"`)
    Recover {
        name: String,
        #[arg(long = "recovery")]
        recovery_id: String,
        #[arg(long, required = true)]
        evidence: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// Resume an authorized paused or escalated campaign
    Resume {
        name: String,
        /// Add owner-authorized cycles to the campaign budget before resuming
        #[arg(long, default_value_t = 0)]
        add_cycles: u64,
    },
}

#[derive(Subcommand)]
enum QueueCommands {
    /// Reconcile work now and print this invocation’s digest (daemon required)
    Reconcile {
        /// Delete orphan foundry-task branches, local and on origin, that
        /// origin's registered branch contains. Without it, orphan branches
        /// are only listed with their proof: run that first to see the plan.
        #[arg(long)]
        prune_branches: bool,
    },
    /// Continue preserved work, or an open follow-up, through a new linked
    /// task, queued for the pacing scheduler
    Resume {
        id: String,
        #[arg(long)]
        origin: Option<String>,
        /// Start only after this work item has settled landed (repeatable)
        #[arg(long, value_name = "WORK_ITEM_ID")]
        after: Vec<String>,
        /// Start no earlier than this time: RFC 3339, or a duration from now
        /// such as 30m, 2h or 1d
        #[arg(long, value_name = "TIME|DURATION")]
        not_before: Option<String>,
    },
    /// Take a queued item out of the scheduler's hands until released
    Hold {
        id: String,
        /// Operator context recorded beside this CLI's hostname
        #[arg(long)]
        origin: Option<String>,
    },
    /// Return a held item, or one waiting on a decision about a dependency,
    /// to the queue
    Release {
        id: String,
        /// Operator context recorded beside this CLI's hostname
        #[arg(long)]
        origin: Option<String>,
    },
    /// Answer a question Foundry asks you; `queue open` prints its id and options
    #[command(group = clap::ArgGroup::new("reply").required(true).multiple(true))]
    Answer {
        /// The question's id, as `foundry queue open` prints it
        id: String,
        /// Choose this option of the question
        #[arg(long, value_name = "OPTION_ID", group = "reply")]
        option: Option<String>,
        /// Answer in your own words, or add them to the option
        #[arg(long, value_name = "WORDS", group = "reply")]
        text: Option<String>,
    },
    /// Close an open obligation; Foundry then removes its worktree and task branches
    Close {
        id: String,
        /// Why the owner is discharging this obligation (must be nonblank)
        #[arg(long)]
        reason: String,
        /// Operator context recorded beside this CLI's hostname
        #[arg(long)]
        origin: Option<String>,
    },
    /// Cancel submitted, queued or held work before it starts
    Cancel {
        id: String,
        /// Operator context recorded beside this CLI's hostname
        #[arg(long)]
        origin: Option<String>,
    },
    /// Show one work item's full durable record and its lifecycle events
    Show {
        /// Work-item id (e.g. `wi_0123456789abcdef01234567`)
        id: String,

        /// Emit machine-readable JSON instead of human output
        #[arg(long)]
        json: bool,
    },

    /// Show only what has stopped: what needs you, and what Foundry is settling
    Open {
        /// Emit machine-readable JSON instead of human output
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum SentinelCommands {
    /// List all sentinels
    List,

    /// Show details for a single sentinel
    Show {
        /// Sentinel name
        name: String,
    },

    /// Mark a sentinel as enabled
    Enable {
        /// Sentinel name
        name: String,
    },

    /// Mark a sentinel as disabled
    Disable {
        /// Sentinel name
        name: String,
    },
}

#[derive(Subcommand)]
enum RegistryCommands {
    /// Create an empty registry file during explicit offline recovery
    Init,

    /// List all projects from the daemon-owned registry
    List {
        /// Print registered projects as JSON
        #[arg(long)]
        json: bool,
    },

    /// Show details for a project from the daemon-owned registry
    Show {
        /// Project name
        name: String,
    },

    /// Add a project to the daemon-owned registry
    Add {
        /// Project name
        #[arg(long)]
        name: String,

        /// Absolute path to the project
        #[arg(long)]
        path: String,

        /// Technology stack: rust, python, typescript, elixir, cpp, swift, kotlin
        #[arg(long)]
        stack: String,

        /// AI agent name
        #[arg(long)]
        agent: String,

        /// GitHub repo slug (owner/repo)
        #[arg(long)]
        repo: String,

        /// Default branch
        #[arg(long, default_value = "main")]
        branch: String,

        /// Enable iterate action
        #[arg(long)]
        iterate: bool,

        /// Enable maintain action
        #[arg(long)]
        maintain: bool,

        /// Enable push action
        #[arg(long)]
        push: bool,

        /// Enable audit action
        #[arg(long)]
        audit: bool,

        /// Enable release action
        #[arg(long)]
        release: bool,

        /// Install via shell command
        #[arg(long)]
        install_command: Option<String>,

        /// Install via Homebrew formula
        #[arg(long)]
        install_brew: Option<String>,

        /// Human-readable notes about the project
        #[arg(long)]
        notes: Option<String>,

        /// Command timeout in seconds
        #[arg(long)]
        timeout_secs: Option<u64>,

        /// How far maintenance may move dependencies: patch, minor, or major
        /// (unset behaves as minor and is flagged in the maintenance summary)
        #[arg(long, value_parser = ["patch", "minor", "major"])]
        update_policy: Option<String>,

        /// Skill install after the binary install: `true` runs
        /// `<binary> init --global --force` (binary from the brew formula or
        /// the project name; skipped with no install config), `false`
        /// disables it, any other value is a command run verbatim
        #[arg(long, value_name = "true|false|COMMAND")]
        installs_skill: Option<String>,
    },

    /// Remove a project from the daemon-owned registry
    Remove {
        /// Project name
        name: String,
    },

    /// Edit a project's settings in the daemon-owned registry
    Edit {
        /// Project name
        name: String,

        /// Update path
        #[arg(long)]
        path: Option<String>,

        /// Update stack
        #[arg(long)]
        stack: Option<String>,

        /// Update agent
        #[arg(long)]
        agent: Option<String>,

        /// Update repo
        #[arg(long)]
        repo: Option<String>,

        /// Update branch
        #[arg(long)]
        branch: Option<String>,

        /// Set skip reason (empty string to clear)
        #[arg(long)]
        skip: Option<String>,

        /// Set iterate action
        #[arg(long)]
        iterate: Option<bool>,

        /// Set maintain action
        #[arg(long)]
        maintain: Option<bool>,

        /// Set push action
        #[arg(long)]
        push: Option<bool>,

        /// Set audit action
        #[arg(long)]
        audit: Option<bool>,

        /// Set release action
        #[arg(long)]
        release: Option<bool>,

        /// Set install command
        #[arg(long)]
        install_command: Option<String>,

        /// Set install brew formula
        #[arg(long)]
        install_brew: Option<String>,

        /// Remove the install configuration (command or brew)
        #[arg(long, conflicts_with_all = ["install_command", "install_brew"])]
        clear_install: bool,

        /// Set notes
        #[arg(long)]
        notes: Option<String>,

        /// Set timeout in seconds
        #[arg(long)]
        timeout_secs: Option<u64>,

        /// Set how far maintenance may move dependencies: patch, minor, or major
        #[arg(long, value_parser = ["patch", "minor", "major"])]
        update_policy: Option<String>,

        /// Set the skill install: `true` (derived `<binary> init --global
        /// --force`), `false` (disabled), or a command run verbatim
        #[arg(long, value_name = "true|false|COMMAND")]
        installs_skill: Option<String>,
    },
}

/// The client-side files `--offline` commands read and change.
struct ClientPaths {
    registry: PathBuf,
    campaigns: PathBuf,
    sentinels: PathBuf,
    work_items: PathBuf,
    events_dir: PathBuf,
}

impl ClientPaths {
    fn from_env() -> Self {
        Self {
            registry: foundry_sdk::paths::registry_path(),
            campaigns: foundry_sdk::paths::campaigns_path(),
            sentinels: foundry_sdk::paths::sentinels_path(),
            work_items: foundry_sdk::paths::work_items_path(),
            events_dir: foundry_sdk::paths::events_dir(),
        }
    }
}

async fn handle_registry_command(
    sub: RegistryCommands,
    path: &std::path::Path,
    addr: &str,
    offline: bool,
) -> Result<()> {
    match sub {
        RegistryCommands::Init => registry_commands::init(path, offline),
        RegistryCommands::List { json } => registry_commands::list(path, addr, offline, json).await,
        RegistryCommands::Show { name } => {
            registry_commands::show(path, addr, offline, &name).await
        }
        RegistryCommands::Add {
            name,
            path: project_path,
            stack,
            agent,
            repo,
            branch,
            iterate,
            maintain,
            push,
            audit,
            release,
            install_command,
            install_brew,
            notes,
            timeout_secs,
            update_policy,
            installs_skill,
        } => {
            let spec = registry_commands::SpecArgs {
                name,
                path: project_path,
                stack,
                agent,
                repo,
                branch,
                iterate,
                maintain,
                push,
                audit,
                release,
                install_command,
                install_brew,
                notes,
                timeout_secs,
                update_policy,
                installs_skill,
            };
            registry_commands::add_from_args(path, addr, offline, spec).await
        }
        RegistryCommands::Remove { name } => {
            registry_commands::remove(path, addr, offline, &name).await
        }
        RegistryCommands::Edit {
            name,
            path: project_path,
            stack,
            agent,
            repo,
            branch,
            skip,
            iterate,
            maintain,
            push,
            audit,
            release,
            install_command,
            install_brew,
            clear_install,
            notes,
            timeout_secs,
            update_policy,
            installs_skill,
        } => {
            let edits = registry_commands::EditArgs {
                path: project_path,
                stack,
                agent,
                repo,
                branch,
                skip,
                iterate,
                maintain,
                push,
                audit,
                release,
                install_command,
                install_brew,
                clear_install,
                notes,
                timeout_secs,
                update_policy,
                installs_skill,
            };
            registry_commands::edit_from_args(path, addr, offline, &name, edits).await
        }
    }
}

/// Dispatch one `foundry queue` invocation.
///
/// A bare `foundry queue` (no subcommand) is the overview, so `--json` is
/// accepted both on the parent and on each subcommand. `--source` selects
/// one dispatcher's items in the two list forms and is refused elsewhere
/// rather than silently ignored.
async fn handle_queue_command(
    command: Option<QueueCommands>,
    parent_json: bool,
    source: Option<&str>,
    paths: &ClientPaths,
    addr: &str,
    offline: bool,
) -> Result<()> {
    if source.is_some() && !matches!(command, None | Some(QueueCommands::Open { .. })) {
        anyhow::bail!("--source applies to `foundry queue` and `foundry queue open` only");
    }
    let list_paths = queue_commands::ListPaths {
        work_items: &paths.work_items,
        campaigns: &paths.campaigns,
        events_dir: &paths.events_dir,
    };
    match command {
        None => {
            queue_commands::list(
                list_paths,
                addr,
                offline,
                queue_commands::View::Overview,
                parent_json,
                source,
            )
            .await
        }
        Some(QueueCommands::Reconcile { prune_branches }) => {
            queue_commands::reconcile(addr, offline, prune_branches).await
        }
        Some(QueueCommands::Answer { id, option, text }) => {
            queue_commands::answer(addr, offline, &id, option.as_deref(), text.as_deref()).await
        }
        Some(QueueCommands::Close { id, reason, origin }) => {
            queue_commands::cancel_item(addr, offline, &id, Some(&reason), origin.as_deref()).await
        }
        Some(QueueCommands::Resume {
            id,
            origin,
            after,
            not_before,
        }) => {
            queue_commands::resume_item(
                addr,
                offline,
                &id,
                origin.as_deref(),
                &after,
                not_before.as_deref(),
            )
            .await
        }
        Some(QueueCommands::Hold { id, origin }) => {
            queue_commands::hold_or_release_item(addr, offline, &id, origin.as_deref(), false).await
        }
        Some(QueueCommands::Release { id, origin }) => {
            queue_commands::hold_or_release_item(addr, offline, &id, origin.as_deref(), true).await
        }
        Some(QueueCommands::Cancel { id, origin }) => {
            queue_commands::cancel_item(addr, offline, &id, None, origin.as_deref()).await
        }
        Some(QueueCommands::Open { json }) => {
            queue_commands::list(
                list_paths,
                addr,
                offline,
                queue_commands::View::Open,
                json || parent_json,
                source,
            )
            .await
        }
        Some(QueueCommands::Show { id, json }) => {
            queue_commands::show(
                &paths.work_items,
                &paths.events_dir,
                addr,
                offline,
                &id,
                json || parent_json,
            )
            .await
        }
    }
}

async fn handle_sentinel_command(
    sub: SentinelCommands,
    path: &std::path::Path,
    addr: &str,
    offline: bool,
) -> Result<()> {
    match sub {
        SentinelCommands::List => sentinel_commands::list(path, addr, offline).await,
        SentinelCommands::Show { name } => {
            sentinel_commands::show(path, addr, offline, &name).await
        }
        SentinelCommands::Enable { name } => {
            sentinel_commands::enable(path, addr, offline, &name).await
        }
        SentinelCommands::Disable { name } => {
            sentinel_commands::disable(path, addr, offline, &name).await
        }
    }
}

async fn handle_campaign_command(
    command: CampaignCommands,
    paths: &ClientPaths,
    addr: &str,
    offline: bool,
) -> Result<()> {
    let campaigns_path = &paths.campaigns;
    match command {
        CampaignCommands::Add { file } => {
            campaign_commands::add(campaigns_path, &paths.registry, addr, offline, &file).await
        }
        CampaignCommands::Report { name, json } => {
            campaign_commands::report(campaigns_path, addr, offline, &name, json).await
        }
        CampaignCommands::List => campaign_commands::list(campaigns_path, addr, offline).await,
        CampaignCommands::Show { name, json } => {
            let paths = campaign_commands::ShowPaths {
                campaigns: campaigns_path,
                work_items: &paths.work_items,
                events_dir: &paths.events_dir,
            };
            campaign_commands::show(paths, addr, offline, &name, json).await
        }
        CampaignCommands::Advance { name, origin } => {
            campaign_commands::advance(addr, campaigns_path, offline, &name, origin.as_deref())
                .await
        }
        CampaignCommands::Pause { name } => {
            campaign_commands::pause(campaigns_path, addr, offline, &name).await
        }
        CampaignCommands::Decide {
            name,
            decision,
            add_cycles,
        } => {
            campaign_commands::decide(campaigns_path, addr, offline, &name, &decision, add_cycles)
                .await
        }
        CampaignCommands::Edit {
            name,
            done_evidence,
            formation_prompt_bytes,
            reason,
        } => match (done_evidence, formation_prompt_bytes) {
            (Some(file), None) => {
                campaign_commands::edit(campaigns_path, addr, offline, &name, &file, &reason).await
            }
            (None, Some(bytes)) => {
                campaign_commands::edit_prompt_limit(
                    campaigns_path,
                    addr,
                    offline,
                    &name,
                    bytes,
                    &reason,
                )
                .await
            }
            _ => unreachable!("clap's `change` group admits exactly one of the two"),
        },
        CampaignCommands::Complete { name, reason } => {
            campaign_commands::complete(campaigns_path, addr, offline, &name, &reason).await
        }
        CampaignCommands::Cancel {
            name,
            reason,
            now,
            discard_work,
        } => {
            campaign_commands::cancel(
                campaigns_path,
                addr,
                offline,
                &name,
                &reason,
                now,
                discard_work,
            )
            .await
        }
        CampaignCommands::Recover {
            name,
            recovery_id,
            evidence,
            json,
        } => {
            let output = recovery_commands::recover(
                addr,
                offline,
                recovery_commands::Scope::Campaign,
                &name,
                &recovery_id,
                evidence,
                json,
            )
            .await?;
            print!("{output}");
            Ok(())
        }
        CampaignCommands::Resume { name, add_cycles } => {
            campaign_commands::resume(campaigns_path, addr, offline, &name, add_cycles).await
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let addr = daemon::resolve_daemon_addr(
        cli.addr.as_deref(),
        foundry_sdk::paths::daemon_url().as_deref(),
    );

    dispatch_command(cli, &addr, &ClientPaths::from_env()).await
}

async fn dispatch_command(cli: Cli, addr: &str, paths: &ClientPaths) -> Result<()> {
    match cli.command {
        Commands::Capture { log_dir, command } => capture_commands::run(log_dir, command).await,
        Commands::Emit {
            event_type,
            project,
            throttle,
            payload,
            wait,
        } => event_commands::emit(addr, &event_type, &project, &throttle, payload, wait).await,
        Commands::Status { workflow_id, span } => {
            event_commands::status(addr, workflow_id, span).await
        }
        Commands::Watch { project } => event_commands::watch(addr, project).await,
        Commands::Trace {
            event_id,
            verbose,
            flat,
        } => event_commands::trace(addr, &event_id, verbose, flat).await,
        Commands::Run { project, throttle } => {
            workflow_commands::run(addr, project, &throttle).await
        }
        Commands::Validate { projects, all } => {
            workflow_commands::validate(addr, projects, all, &paths.registry).await
        }
        Commands::Iterate { project, agent } => {
            workflow_commands::iterate(addr, &project, agent.as_deref()).await
        }
        Commands::Task(args) => args.run(addr).await,
        Commands::Deps { project, policy } => {
            workflow_commands::deps(addr, &project, policy.as_deref()).await
        }
        Commands::Scout { project, agent } => {
            workflow_commands::scout(addr, &project, agent.as_deref()).await
        }
        Commands::Pipeline { project, agent } => {
            workflow_commands::pipeline(addr, &project, agent.as_deref()).await
        }
        Commands::Release { project, bump } => {
            workflow_commands::release(addr, &project, bump).await
        }
        Commands::History { date, project } => {
            event_commands::history(addr, cli.offline, date.as_deref(), project.as_deref()).await
        }
        Commands::Init {
            local,
            global: _, // accepted for registry compatibility; global is the default
            force,
            remove,
            json,
        } => {
            if remove {
                init_commands::remove(local, json)
            } else {
                init_commands::run(local, force, json)
            }
        }
        Commands::Gates { project, dir, init } => {
            handle_gates_command(project.as_deref(), dir.as_deref(), init, &paths.registry)
        }
        Commands::Queue {
            command,
            json,
            source,
        } => handle_queue_command(command, json, source.as_deref(), paths, addr, cli.offline).await,
        Commands::Registry(sub) => {
            handle_registry_command(*sub, &paths.registry, addr, cli.offline).await
        }
        Commands::Initiative(sub) => {
            initiative_commands::run(sub, &paths.campaigns, &paths.registry, addr, cli.offline)
                .await
        }
        Commands::Finding(sub) => {
            initiative_commands::finding(sub, &paths.campaigns, addr, cli.offline).await
        }
        Commands::Campaign(sub) => handle_campaign_command(sub, paths, addr, cli.offline).await,
        Commands::Sentinel(sub) => {
            handle_sentinel_command(sub, &paths.sentinels, addr, cli.offline).await
        }
        Commands::Pacing(sub) => handle_pacing_command(sub, addr, cli.offline).await,
    }
}

fn handle_gates_command(
    project: Option<&str>,
    dir: Option<&str>,
    init: bool,
    registry: &std::path::Path,
) -> Result<()> {
    let project_dir = gates_commands::resolve_project_dir(project, dir, registry)?;
    if init {
        gates_commands::init(&project_dir)
    } else {
        gates_commands::show(&project_dir)
    }
}

/// Dispatch one `foundry pacing` invocation.
async fn handle_pacing_command(sub: PacingCommands, addr: &str, offline: bool) -> Result<()> {
    match sub {
        PacingCommands::Show { json } => pacing_commands::show(addr, offline, json).await,
        PacingCommands::Pause { lane, origin } => {
            pacing_commands::pause(addr, offline, &lane, origin.as_deref()).await
        }
        PacingCommands::Resume { lane, origin } => {
            pacing_commands::resume(addr, offline, &lane, origin.as_deref()).await
        }
        PacingCommands::Drain { timeout, origin } => {
            pacing_commands::drain(addr, offline, timeout.as_deref(), origin.as_deref()).await
        }
    }
}

#[cfg(test)]
mod dispatch_tests;

#[cfg(test)]
mod cli_surface_tests {
    use super::*;

    #[test]
    fn task_accepts_an_optional_origin() {
        let cli = Cli::try_parse_from([
            "foundry",
            "task",
            "acme",
            "do the thing",
            "--origin",
            "asked by Stacey",
        ])
        .expect("parse");

        match cli.command {
            Commands::Task(args) => assert_eq!(args.origin.as_deref(), Some("asked by Stacey")),
            _ => panic!("expected the task subcommand"),
        }
    }

    #[test]
    fn task_without_origin_parses_as_before() {
        let cli = Cli::try_parse_from(["foundry", "task", "acme", "do the thing"]).expect("parse");

        match cli.command {
            Commands::Task(args) => assert_eq!(args.origin, None),
            _ => panic!("expected the task subcommand"),
        }
    }

    #[test]
    fn campaign_advance_accepts_an_optional_origin() {
        let cli = Cli::try_parse_from([
            "foundry", "campaign", "advance", "tidy-cli", "--origin", "by hand",
        ])
        .expect("parse");

        match cli.command {
            Commands::Campaign(CampaignCommands::Advance { origin, .. }) => {
                assert_eq!(origin.as_deref(), Some("by hand"));
            }
            _ => panic!("expected the campaign advance subcommand"),
        }
    }

    #[test]
    fn campaign_edit_requires_exactly_one_change_and_a_reason() {
        let cli = Cli::try_parse_from([
            "foundry",
            "campaign",
            "edit",
            "atlas",
            "--done-evidence",
            "gates.json",
            "--reason",
            "the grep matched README text",
        ])
        .expect("parse");
        match cli.command {
            Commands::Campaign(CampaignCommands::Edit {
                name,
                done_evidence,
                formation_prompt_bytes,
                reason,
            }) => {
                assert_eq!(name, "atlas");
                assert_eq!(done_evidence, Some(std::path::PathBuf::from("gates.json")));
                assert_eq!(formation_prompt_bytes, None);
                assert_eq!(reason, "the grep matched README text");
            }
            _ => panic!("expected the campaign edit subcommand"),
        }
        let edit = |args: &[&str]| {
            Cli::try_parse_from(["foundry", "campaign", "edit", "atlas"].iter().chain(args))
        };
        assert!(matches!(
            edit(&["--formation-prompt-bytes", "65536", "--reason", "why"])
                .expect("parse")
                .command,
            Commands::Campaign(CampaignCommands::Edit {
                done_evidence: None,
                formation_prompt_bytes: Some(65_536),
                ..
            })
        ));
        assert!(edit(&["--formation-prompt-bytes", "65536"]).is_err(), "no reason");
        assert!(
            edit(&[
                "--formation-prompt-bytes",
                "65536",
                "--done-evidence",
                "gates.json",
                "--reason",
                "why",
            ])
            .is_err(),
            "both changes"
        );
        for missing in [
            vec!["foundry", "campaign", "edit", "atlas", "--reason", "why"],
            vec![
                "foundry",
                "campaign",
                "edit",
                "atlas",
                "--done-evidence",
                "gates.json",
            ],
        ] {
            assert!(Cli::try_parse_from(&missing).is_err(), "{missing:?} must be refused");
        }
    }

    #[test]
    fn task_accepts_repeatable_after_and_a_not_before() {
        let cli = Cli::try_parse_from([
            "foundry",
            "task",
            "acme",
            "do the thing",
            "--after",
            "wi_a",
            "--after",
            "wi_b",
            "--not-before",
            "2h",
        ])
        .expect("parse");

        match cli.command {
            Commands::Task(args) => {
                assert_eq!(args.after, vec!["wi_a".to_string(), "wi_b".to_string()]);
                assert_eq!(args.not_before.as_deref(), Some("2h"));
                assert!(
                    args.continues.is_empty(),
                    "expected `args.continues` to be empty: {:?}",
                    args.continues
                );
            }
            _ => panic!("expected the task subcommand"),
        }
    }

    #[test]
    fn task_accepts_repeatable_continues() {
        let cli = Cli::try_parse_from([
            "foundry",
            "task",
            "acme",
            "fix the review findings",
            "--continues",
            "wi_a",
            "--continues",
            "wi_b",
        ])
        .expect("parse");

        match cli.command {
            Commands::Task(args) => {
                assert_eq!(args.continues, vec!["wi_a".to_string(), "wi_b".to_string()]);
                assert!(args.after.is_empty(), "continuing is not waiting");
            }
            _ => panic!("expected the task subcommand"),
        }
    }

    #[test]
    fn queue_resume_hold_release_and_pacing_parse() {
        let cli = Cli::try_parse_from([
            "foundry",
            "queue",
            "resume",
            "wi_p",
            "--after",
            "wi_a",
            "--not-before",
            "30m",
        ])
        .expect("parse");
        match cli.command {
            Commands::Queue {
                command:
                    Some(QueueCommands::Resume {
                        after, not_before, ..
                    }),
                ..
            } => {
                assert_eq!(after, vec!["wi_a".to_string()]);
                assert_eq!(not_before.as_deref(), Some("30m"));
            }
            _ => panic!("expected queue resume"),
        }
        assert!(Cli::try_parse_from(["foundry", "queue", "answer", "ex1"]).is_err());
        match Cli::try_parse_from([
            "foundry", "queue", "answer", "ex1", "--option", "close", "--text", "Enough.",
        ])
        .expect("parse")
        .command
        {
            Commands::Queue {
                command: Some(QueueCommands::Answer { id, option, text }),
                ..
            } => assert_eq!(
                (id.as_str(), option.as_deref(), text.as_deref()),
                ("ex1", Some("close"), Some("Enough."))
            ),
            _ => panic!("expected queue answer"),
        }
        assert!(matches!(
            Cli::try_parse_from(["foundry", "queue", "hold", "wi_q"])
                .expect("parse")
                .command,
            Commands::Queue {
                command: Some(QueueCommands::Hold { .. }),
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["foundry", "queue", "release", "wi_q"])
                .expect("parse")
                .command,
            Commands::Queue {
                command: Some(QueueCommands::Release { .. }),
                ..
            }
        ));
        match Cli::try_parse_from(["foundry", "pacing", "pause", "--lane", "campaign"])
            .expect("parse")
            .command
        {
            Commands::Pacing(PacingCommands::Pause { lane, .. }) => assert_eq!(lane, "campaign"),
            _ => panic!("expected pacing pause"),
        }
        match Cli::try_parse_from(["foundry", "pacing", "resume"]).expect("parse").command {
            Commands::Pacing(PacingCommands::Resume { lane, .. }) => assert_eq!(lane, "all"),
            _ => panic!("expected pacing resume"),
        }
        match Cli::try_parse_from(["foundry", "pacing", "drain", "--timeout", "10m"])
            .expect("parse")
            .command
        {
            Commands::Pacing(PacingCommands::Drain { timeout, .. }) => {
                assert_eq!(timeout.as_deref(), Some("10m"));
            }
            _ => panic!("expected pacing drain"),
        }
        assert!(matches!(
            Cli::try_parse_from(["foundry", "pacing", "show", "--json"])
                .expect("parse")
                .command,
            Commands::Pacing(PacingCommands::Show { json: true })
        ));
    }

    #[test]
    fn an_empty_origin_is_accepted() {
        let cli = Cli::try_parse_from(["foundry", "task", "acme", "do the thing", "--origin", ""])
            .expect("parse");

        match cli.command {
            Commands::Task(args) => assert_eq!(args.origin.as_deref(), Some("")),
            _ => panic!("expected the task subcommand"),
        }
    }
}

#[cfg(test)]
mod initiative_parse_tests {
    use super::{Cli, Commands};
    use crate::initiative_commands;
    use clap::Parser;

    #[test]
    fn initiative_decide_preserves_legacy_syntax_and_optional_budget_extension() {
        for extra in [vec![], vec!["--add-cycles", "3"]] {
            let mut args = vec![
                "foundry",
                "initiative",
                "decide",
                "shared",
                "--decision",
                "Use the verified contract",
            ];
            args.extend(extra);
            let cli = Cli::try_parse_from(args).expect("initiative decide syntax");
            let Commands::Initiative(initiative_commands::Commands::Decide { add_cycles, .. }) =
                cli.command
            else {
                panic!("expected decide")
            };
            assert!(add_cycles == 0 || add_cycles == 3);
        }
    }

    #[test]
    fn initiative_pin_and_owner_hold_have_explicit_members() {
        let cli = Cli::try_parse_from([
            "foundry",
            "initiative",
            "advance",
            "shared",
            "--member",
            "first",
        ])
        .expect("pin syntax");
        let Commands::Initiative(initiative_commands::Commands::Advance { member, .. }) =
            cli.command
        else {
            panic!("expected advance")
        };
        assert_eq!(member.as_deref(), Some("first"));
        assert!(
            Cli::try_parse_from([
                "foundry",
                "initiative",
                "hold",
                "shared",
                "--member",
                "first",
                "--reason",
                "Owner is reviewing"
            ])
            .is_ok()
        );
    }
}
