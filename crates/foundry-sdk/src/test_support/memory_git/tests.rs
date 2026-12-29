use std::path::Path;

use super::MemoryGit;
use crate::files;
use crate::gateway::ShellGateway as _;
use crate::test_support::MemoryDir;

/// Runs one Git command: its exit code and stdout.
type Run<'a> = &'a dyn Fn(&Path, &[&str]) -> (i32, String);

/// Every kind of state Foundry relies on, as a transcript. `root` is a new,
/// empty directory; files are written through `write`.
#[allow(clippy::too_many_lines, reason = "one script, read from top to bottom")]
fn transcript(root: &Path, run: Run<'_>, write: &dyn Fn(&Path, &str)) -> String {
    let (origin, repo) = (root.join("origin.git"), root.join("repo"));
    let task = root.join("worktrees/task");
    let bundle = root.join("kept.bundle");
    let text = |path: &Path| path.display().to_string();
    let mut transcript = String::new();
    let mut ids: Vec<String> = Vec::new();
    let mut step = |directory: &Path, args: &[&str]| {
        let (code, stdout) = run(directory, args);
        let mut entry = format!("$ git {}\n{code}\n{stdout}", args.join(" "))
            .replace('\0', "\n")
            .replace(&text(root), "ROOT");
        // Object ids differ between the two; which of them are equal must not.
        for word in entry.split(|c: char| !c.is_ascii_hexdigit()) {
            if word.len() == 40 && !ids.iter().any(|id| id == word) {
                ids.push(word.to_string());
            }
        }
        for (index, id) in ids.iter().enumerate() {
            let name = format!("ID{index}");
            entry = entry.replace(id, &name).replace(&id[..7], &name);
        }
        transcript.push_str(&entry);
    };
    let commit = |step: &mut dyn FnMut(&Path, &[&str]), at: &Path, file: &str, body: &str| {
        write(&at.join(file), body);
        step(at, &["add", "-A", "--", "."]);
        assert_eq!(run(at, &["commit", "-q", "-m", &format!("change {file}")]).0, 0);
    };

    step(root, &["init", "-q", "--bare", "-b", "main", &text(&origin)]);
    step(root, &["init", "-q", "-b", "main", &text(&repo)]);
    step(&repo, &["remote", "add", "origin", &text(&origin)]);
    write(&repo.join("README.md"), "one\n");
    write(&repo.join("src/lib.rs"), "a\n");
    step(&repo, &["status", "--porcelain"]);
    step(&repo, &["status", "--porcelain", "--untracked-files=all"]);
    commit(&mut step, &repo, "README.md", "one\n");
    step(&repo, &["push", "-q", "-u", "origin", "main"]);
    step(&repo, &["for-each-ref", "--format=%(refname) %(objectname)"]);

    // A task branch in its own worktree, landed after trunk moved.
    step(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "foundry-task/a",
            &text(&task),
            "main",
        ],
    );
    commit(&mut step, &task, "task.txt", "work\n");
    step(&task, &["push", "-q", "origin", "foundry-task/a"]);
    step(&task, &["rev-list", "--count", "HEAD", "--not", "--remotes"]);
    commit(&mut step, &repo, "README.md", "two\n");
    step(&repo, &["merge-base", "--is-ancestor", "foundry-task/a", "main"]);
    step(&repo, &["merge", "-q", "--ff-only", "foundry-task/a"]);
    step(&repo, &["merge-base", "foundry-task/a", "main"]);
    step(&repo, &["cherry", "main", "foundry-task/a"]);
    step(&task, &["rebase", "-q", "main"]);
    step(&task, &["log", "--reverse", "--format=%H%x09%s", "main..HEAD"]);
    step(&repo, &["cherry", "main", "origin/foundry-task/a"]);
    step(&task, &["push", "-q", "origin", "foundry-task/a"]);
    step(&repo, &["merge", "-q", "--ff-only", "foundry-task/a"]);
    step(&repo, &["cherry", "main", "origin/foundry-task/a"]);
    step(
        &repo,
        &[
            "merge-tree",
            "--write-tree",
            "--no-messages",
            "main",
            "origin/foundry-task/a",
        ],
    );
    step(&repo, &["rev-parse", "main^{tree}"]);
    step(&repo, &["worktree", "list", "--porcelain", "-z"]);
    step(&repo, &["branch", "-D", "foundry-task/a"]);
    step(&repo, &["worktree", "remove", &text(&task)]);
    step(
        &repo,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/foundry-task/a",
        ],
    );
    step(&repo, &["branch", "-d", "foundry-task/a"]);

    // Branches on origin: leases, deletion, tracking refs.
    let remote = "refs/heads/foundry-task/a";
    step(&repo, &["ls-remote", "--heads", "origin", remote]);
    step(&repo, &["fetch", "-q", "--tags"]);
    step(&repo, &["rev-list", "--left-right", "--count", "HEAD...origin/main"]);
    step(
        &repo,
        &[
            "rev-list",
            "--left-right",
            "--count",
            "HEAD...origin/absent",
        ],
    );
    step(&repo, &["tag", "--sort=-v:refname"]);
    let (_, held) = run(&repo, &["rev-parse", "origin/foundry-task/a"]);
    let (_, main) = run(&repo, &["rev-parse", "main"]);
    let delete = format!(":{remote}");
    for expected in [main.trim(), held.trim(), held.trim()] {
        let lease = format!("--force-with-lease={remote}:{expected}");
        step(&repo, &["push", "-q", "--no-verify", &lease, "origin", &delete]);
        step(&repo, &["ls-remote", "--heads", "origin", remote]);
    }
    step(
        &repo,
        &[
            "update-ref",
            "--no-deref",
            "-d",
            "refs/heads/absent",
            main.trim(),
        ],
    );
    let every = "+refs/heads/*:refs/remotes/origin/*";
    step(&origin, &["update-ref", "refs/heads/foundry-task/b", "refs/heads/main"]);
    let fetch = [
        "fetch",
        "--porcelain",
        "--verbose",
        "--no-write-fetch-head",
        "origin",
        every,
    ];
    step(&repo, &fetch);
    step(&repo, &fetch);

    // A conflict stops a rebase, and aborting it restores the branch.
    step(&repo, &["checkout", "-q", "-b", "foundry-task/c", "main~1"]);
    commit(&mut step, &repo, "README.md", "ours\n");
    step(&repo, &["checkout", "-q", "main"]);
    commit(&mut step, &repo, "README.md", "theirs\n");
    step(
        &repo,
        &[
            "merge-tree",
            "--write-tree",
            "--no-messages",
            "main",
            "main",
        ],
    );
    step(&repo, &["checkout", "-q", "foundry-task/c"]);
    assert_ne!(run(&repo, &["rebase", "-q", "main"]).0, 0);
    step(&repo, &["diff", "--name-only", "--diff-filter=U"]);
    step(&repo, &["rebase", "--abort"]);
    step(&repo, &["branch", "--show-current"]);
    step(&repo, &["status", "--porcelain"]);
    step(&repo, &["show", "HEAD:README.md"]);

    // What is staged, unstaged and thrown away.
    write(&repo.join("README.md"), "edited\n");
    write(&repo.join("new.txt"), "new\n");
    step(&repo, &["checkout", "-q", "main"]);
    step(&repo, &["add", "new.txt"]);
    step(&repo, &["status", "--porcelain"]);
    step(&repo, &["diff", "--cached", "--quiet"]);
    step(&repo, &["diff", "--name-only", "HEAD"]);
    step(&repo, &["reset", "-q", "--hard", "HEAD"]);
    step(&repo, &["status", "--porcelain"]);

    // A bundle carries a branch to a repository that never saw it.
    step(&repo, &["bundle", "create", &text(&bundle), "HEAD", "foundry-task/c"]);
    step(&repo, &["bundle", "list-heads", &text(&bundle)]);
    step(&repo, &["bundle", "verify", &text(&bundle)]);
    let one_ref = root.join("one-ref.bundle");
    step(&repo, &["bundle", "create", &text(&one_ref), "foundry-task/c"]);
    step(&repo, &["bundle", "verify", &text(&one_ref)]);
    let damaged = root.join("damaged.bundle");
    write(&damaged, "not a bundle\n");
    step(&repo, &["bundle", "verify", &text(&damaged)]);
    step(&repo, &["bundle", "verify", &text(&root.join("absent.bundle"))]);
    step(&repo, &["bundle", "list-heads", &text(&damaged)]);
    let other = root.join("other");
    step(root, &["clone", "-q", &text(&origin), &text(&other)]);
    step(
        &other,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "foundry-task/c^{commit}",
        ],
    );
    step(&other, &["fetch", "-q", &text(&bundle), "refs/heads/foundry-task/c"]);
    step(&other, &["rev-parse", "FETCH_HEAD"]);
    step(&other, &["pull", "-q", "--ff-only", "origin", "main"]);
    step(&other, &["rev-parse", "HEAD"]);
    transcript
}

fn in_memory(root: &Path) -> String {
    let git = MemoryGit::new();
    transcript(
        root,
        &|directory, args| {
            let result = git.answer(directory, args, None);
            (result.exit_code, result.stdout)
        },
        &|path, contents| {
            files::create_dir_all(path.parent().unwrap()).unwrap();
            files::write(path, contents).unwrap();
        },
    )
}

#[test]
#[ignore = "integration: needs git"]
fn memory_git_agrees_with_real_git() {
    let real = tempfile::tempdir().unwrap();
    let time = std::cell::Cell::new(super::START);
    let on_disk = transcript(
        real.path(),
        &|directory, args| {
            time.set(time.get() + 1);
            let date = format!("@{} +0000", time.get());
            let output = std::process::Command::new("git")
                .current_dir(directory)
                .args(args)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", real.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .envs([("GIT_AUTHOR_NAME", "Test"), ("GIT_COMMITTER_NAME", "Test")])
                .envs([
                    ("GIT_AUTHOR_EMAIL", "t@example.com"),
                    ("GIT_COMMITTER_EMAIL", "t@example.com"),
                ])
                .envs([("GIT_AUTHOR_DATE", &date), ("GIT_COMMITTER_DATE", &date)])
                .output()
                .unwrap();
            (output.status.code().unwrap(), String::from_utf8(output.stdout).unwrap())
        },
        &|path, contents| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        },
    );
    let memory = MemoryDir::new();

    assert_same(&in_memory(memory.path()), &on_disk);
}

/// Compare step by step, so a failure names the command that differs.
fn assert_same(memory: &str, real: &str) {
    for (memory, real) in memory.split("$ ").zip(real.split("$ ")) {
        assert_eq!(memory, real);
    }
    assert_eq!(memory, real);
}

#[test]
fn a_task_branch_lands_and_a_conflict_is_undone() {
    let root = MemoryDir::new();

    let transcript = in_memory(root.path());

    assert!(transcript.contains("$ git diff --name-only --diff-filter=U\n0\nREADME.md\n"));
    assert!(transcript.contains("$ git show HEAD:README.md\n0\nours\n"));
}

#[tokio::test]
async fn commands_through_the_gateway_are_recorded_and_other_programs_succeed() {
    let root = MemoryDir::new();
    let git = MemoryGit::new();
    git.git(root.path(), &["init", "-q"]);

    let env = [("GIT_NO_REPLACE_OBJECTS".to_string(), "1".to_string())];
    let inside = ["rev-parse", "--is-inside-work-tree"];
    let answer = git.run(root.path(), "git", &inside, Some(&env), None).await.unwrap();
    let gate = git.run(root.path(), "sh", &["-c", "true"], None, None).await.unwrap();

    assert_eq!(answer.stdout, "true\n");
    assert!(gate.success);
    let recorded = git.invocations();
    assert_eq!(recorded.len(), 2, "the fixture's own command is not recorded");
    assert_eq!(recorded[0].env, env);
}

#[test]
#[should_panic(expected = "does not model `git gc --auto`")]
fn an_unknown_command_is_refused_loudly() {
    let root = MemoryDir::new();
    let git = MemoryGit::new();
    git.git(root.path(), &["init", "-q"]);

    git.git(root.path(), &["gc", "--auto"]);
}
