//! Git repositories that exist only in memory, behind the shell gateway.
//!
//! A test that needs Git's *state* (a branch lands, a worktree goes away, a
//! ref moves underneath a proof) runs the real block against [`MemoryGit`],
//! whose checkouts are directories in a [`MemoryDir`](super::MemoryDir). It
//! understands only the commands Foundry and its test fixtures issue and
//! panics on any other, so a new command is a decision made here rather than
//! a silent success.
//!
//! What it leaves out, on purpose: `.gitignore`, hooks, tags, and merging
//! within one file (two sides that both change a file differently conflict).
//! `memory_git_agrees_with_real_git` runs one script against this and real
//! Git; it is an integration test, so run it after changing anything here.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fixture: a violated expectation must stop the test that made it"
)]

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;

use crate::files;
use crate::files::FileProbe as _;
use crate::gateway::fakes::ShellInvocation;
use crate::gateway::{CommandResult, ShellGateway};
use crate::time::UtcDateTime;

mod args;
mod commands;

type Tree = BTreeMap<String, Vec<u8>>;

/// Why a command failed: its exit code and what it wrote to stderr.
struct Failure(i32, String);

/// A command's stdout, or its failure.
type Answer<T = String> = std::result::Result<T, Failure>;

fn fatal<T>(message: impl std::fmt::Display) -> Answer<T> {
    Err(Failure(128, format!("fatal: {message}\n")))
}

#[derive(Clone)]
struct Commit {
    parents: Vec<String>,
    tree: Tree,
    message: String,
    time: i64,
}

#[derive(Clone, PartialEq)]
enum Head {
    /// A full branch ref. It may not exist yet, as before a first commit.
    Branch(String),
    Detached(String),
}

struct Worktree {
    path: PathBuf,
    head: Head,
    index: Tree,
    /// Where to return to, and the files in conflict, when a rebase stopped.
    stopped_rebase: Option<(String, Vec<String>)>,
}

struct Repository {
    /// The Git directory that every worktree of the repository shares.
    directory: PathBuf,
    /// `None` for a bare repository.
    head: Option<Head>,
    worktrees: Vec<Worktree>,
    refs: BTreeMap<String, String>,
    /// The commits this repository holds; others are unknown to it.
    objects: BTreeSet<String>,
    config: BTreeMap<String, String>,
    fetch_head: Option<String>,
}

/// When a machine's clock starts: 2026-01-01T00:00:00Z.
const START: i64 = 1_767_225_600;

struct Store {
    /// Unix seconds. Each command starts one second after the last.
    now: i64,
    commits: BTreeMap<String, Commit>,
    repositories: Vec<Repository>,
}

/// Which repository, and which of its worktrees, a command ran in.
#[derive(Clone, Copy)]
struct Place {
    repository: usize,
    worktree: Option<usize>,
}

/// In-memory Git, and a shell on which every command other than `git`
/// succeeds and prints nothing (a project's gates, for one).
///
/// It has its own clock, which starts at 2026-01-01T00:00:00Z and moves on one
/// second for each command, so commits made alike are still distinct.
pub struct MemoryGit {
    store: Mutex<Store>,
    invocations: Mutex<Vec<ShellInvocation>>,
}

impl MemoryGit {
    /// A machine with no repositories.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Self::starting_at(START)
    }

    /// A machine with no repositories whose clock starts at `seconds` (Unix).
    #[must_use]
    pub fn starting_at(seconds: i64) -> Arc<Self> {
        Arc::new(Self {
            store: Mutex::new(Store {
                now: seconds,
                commits: BTreeMap::new(),
                repositories: Vec::new(),
            }),
            invocations: Mutex::default(),
        })
    }

    /// Every command run through the gateway, in order. Commands a test ran
    /// itself, with [`git`](Self::git) and its variants, are not among them.
    #[must_use]
    pub fn invocations(&self) -> Vec<ShellInvocation> {
        self.invocations.lock().unwrap().clone()
    }

    /// Run `git args` in `directory` and return its trimmed output.
    ///
    /// # Panics
    ///
    /// When the command fails.
    pub fn git(&self, directory: &Path, args: &[&str]) -> String {
        self.git_at(directory, None, args)
    }

    /// [`git`](Self::git), committing and moving refs as of `date`
    /// (RFC 3339 or `@<seconds> +0000`).
    ///
    /// # Panics
    ///
    /// When the command fails.
    pub fn git_at(&self, directory: &Path, date: Option<&str>, args: &[&str]) -> String {
        let result = self.answer(directory, args, date.map(parse_date));
        assert!(result.success, "git {args:?} ({}): {}", result.exit_code, result.stderr);
        result.stdout.trim_end().to_string()
    }

    /// Whether `git args` succeeds in `directory`.
    #[must_use]
    pub fn succeeds(&self, directory: &Path, args: &[&str]) -> bool {
        self.answer(directory, args, None).success
    }

    /// Run one command as a [`RepositoryCommands`](crate::gateway::RepositoryCommands)
    /// gateway does, recording it among the [`invocations`](Self::invocations).
    /// Every program other than `git` succeeds and prints nothing.
    ///
    /// # Errors
    ///
    /// Fails when `directory` does not exist.
    pub fn run_command(
        &self,
        directory: &Path,
        program: &str,
        args: &[&str],
    ) -> Result<CommandResult> {
        self.serve(directory, program, args, None, None)
    }

    /// [`run_command`](Self::run_command) on this machine, for whatever takes a
    /// [`RepositoryCommands`](crate::gateway::RepositoryCommands) gateway.
    #[must_use]
    pub fn commands(self: &Arc<Self>) -> Arc<crate::gateway::RepositoryCommands> {
        let git = Arc::clone(self);
        Arc::new(move |directory: &Path, program: &str, args: &[&str]| {
            git.run_command(directory, program, args)
        })
    }

    fn serve(
        &self,
        directory: &Path,
        program: &str,
        args: &[&str],
        env: Option<&[(String, String)]>,
        timeout: Option<Duration>,
    ) -> Result<CommandResult> {
        self.invocations.lock().unwrap().push(ShellInvocation {
            command: program.to_string(),
            args: args.iter().map(ToString::to_string).collect(),
            working_dir: directory.display().to_string(),
            env: env.map_or_default(<[_]>::to_vec),
            timeout,
        });
        anyhow::ensure!(directory.present(), "failed to spawn command: {program}");
        if program != "git" {
            return Ok(crate::gateway::fakes::printed(""));
        }
        Ok(self.answer(directory, args, None))
    }

    fn answer(&self, directory: &Path, args: &[&str], time: Option<i64>) -> CommandResult {
        // Held throughout: no command sees another half done.
        let mut store = self.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        store.now += 1;
        let time = time.unwrap_or(store.now);
        match store.run(directory, args, time) {
            Ok(stdout) => CommandResult {
                stdout,
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            Err(Failure(exit_code, stderr)) => CommandResult {
                stdout: String::new(),
                stderr,
                exit_code,
                success: false,
            },
        }
    }
}

impl ShellGateway for MemoryGit {
    fn run<'a>(
        &'a self,
        working_dir: &'a Path,
        command: &'a str,
        args: &'a [&'a str],
        env: Option<&'a [(String, String)]>,
        timeout: Option<Duration>,
    ) -> Pin<Box<dyn Future<Output = Result<CommandResult>> + Send + 'a>> {
        Box::pin(async move { self.serve(working_dir, command, args, env, timeout) })
    }
}

fn parse_date(date: &str) -> i64 {
    match date.strip_prefix('@') {
        Some(seconds) => seconds.split(' ').next().unwrap().parse().unwrap(),
        None => date.parse::<UtcDateTime>().unwrap().timestamp(),
    }
}

/// Forty hex digits that depend only on `parts`.
fn object_id(parts: &impl std::hash::Hash) -> String {
    let word = |salt: u8| {
        let mut hasher = DefaultHasher::new();
        salt.hash(&mut hasher);
        parts.hash(&mut hasher);
        hasher.finish()
    };
    let mut id = format!("{:016x}{:016x}{:016x}", word(0), word(1), word(2));
    id.truncate(40);
    id
}

/// The paths on which two trees differ.
fn changed<'t>(from: &'t Tree, to: &'t Tree) -> BTreeSet<&'t String> {
    from.keys()
        .chain(to.keys())
        .filter(|path| from.get(*path) != to.get(*path))
        .collect()
}

/// `ours` with what `theirs` changed since `base`, or the conflicting paths.
fn merge(base: &Tree, ours: &Tree, theirs: &Tree) -> std::result::Result<Tree, Vec<String>> {
    let mut merged = ours.clone();
    let mut conflicts = Vec::new();
    for path in changed(base, theirs) {
        if ours.get(path) != base.get(path) && ours.get(path) != theirs.get(path) {
            conflicts.push(path.clone());
        } else if let Some(contents) = theirs.get(path) {
            merged.insert(path.clone(), contents.clone());
        } else {
            merged.remove(path);
        }
    }
    if conflicts.is_empty() {
        Ok(merged)
    } else {
        Err(conflicts)
    }
}

/// Whether `path` is `within` or below it. `.` holds everything.
fn below(path: &str, within: &str) -> bool {
    within == "."
        || path == within
        || path.strip_prefix(within).is_some_and(|rest| rest.starts_with('/'))
}

/// The files in a checkout, apart from Git's own.
fn on_disk(root: &Path) -> Tree {
    fn visit(root: &Path, directory: &Path, tree: &mut Tree) {
        for entry in files::read_dir(directory).into_iter().flatten().flatten() {
            let path = entry.path();
            if path == root.join(".git") {
                continue;
            }
            if entry.file_type().unwrap().is_dir() {
                visit(root, &path, tree);
            } else {
                let name = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                tree.insert(name, files::read(&path).unwrap());
            }
        }
    }
    let mut tree = Tree::new();
    visit(root, root, &mut tree);
    tree
}

fn put(root: &Path, name: &str, contents: Option<&Vec<u8>>) {
    let path = root.join(name);
    if let Some(contents) = contents {
        files::create_dir_all(path.parent().unwrap()).unwrap();
        files::write(path, contents).unwrap();
    } else if path.present() {
        files::remove_file(&path).unwrap();
        // Git leaves no empty directories behind.
        let mut parent = path.parent().unwrap();
        while parent != root && files::read_dir(parent).unwrap().next().is_none() {
            files::remove_dir(parent).unwrap();
            parent = parent.parent().unwrap();
        }
    }
}

#[cfg(test)]
mod tests;
