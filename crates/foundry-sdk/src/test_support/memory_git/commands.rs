//! What each Git command does to [`MemoryGit`](super::MemoryGit)'s state.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use super::args::Args;
use super::{
    Answer, Commit, Failure, Head, Place, Repository, Store, Tree, Worktree, below, changed, fatal,
    merge, object_id, on_disk, put,
};
use crate::files;
use crate::files::FileProbe as _;

const HEADS: &str = "refs/heads/";
const TRACKING: &str = "refs/remotes/origin/";
/// How many digits of a commit id Git prints when asked for a short one.
const SHORT: usize = 7;

fn refused<T>(message: impl std::fmt::Display) -> Answer<T> {
    Err(Failure(1, format!("{message}\n")))
}

fn silent<T>() -> Answer<T> {
    Err(Failure(1, String::new()))
}

fn full_id(word: &str) -> bool {
    word.len() == 40 && word.bytes().all(|b| b.is_ascii_hexdigit())
}

/// One name per line (or per NUL).
fn listed<S: AsRef<str>>(names: impl IntoIterator<Item = S>, end: char) -> String {
    names.into_iter().fold(String::new(), |mut text, name| {
        text.push_str(name.as_ref());
        text.push(end);
        text
    })
}

/// `path` without `.` and `..`, joined to `from` when relative.
fn absolute(from: &Path, path: &str) -> PathBuf {
    let path = path.strip_prefix("file://").unwrap_or(path);
    from.join(path).components().fold(PathBuf::new(), |mut whole, part| {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                whole.pop();
            }
            part => whole.push(part),
        }
        whole
    })
}

/// Whether a ref (or path) matches a pattern with at most one `*`.
fn matches(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        Some((before, after)) => {
            name.len() >= before.len() + after.len()
                && name.starts_with(before)
                && name.ends_with(after)
        }
        None => name == pattern || name.starts_with(&format!("{}/", pattern.trim_end_matches('/'))),
    }
}

fn valid_ref(name: &str) -> bool {
    name.contains('/')
        && !name.ends_with('/')
        && !name.ends_with('.')
        && !["..", "//", "@{"].iter().any(|bad| name.contains(bad))
        && !name.contains(|c: char| c.is_ascii_control() || " ~^:?*[\\".contains(c))
        && name.split('/').all(|part| {
            !part.starts_with('.') && Path::new(part).extension().is_none_or(|e| e != "lock")
        })
}

/// A path, with its contents before and after.
type Change = (String, Option<Vec<u8>>, Option<Vec<u8>>);

/// Fill a `--format`'s `%` atoms.
fn formatted(format: &str, atom: &dyn Fn(&str) -> Option<String>) -> String {
    let mut text = String::new();
    let mut rest = format;
    while let Some(start) = rest.find('%') {
        text.push_str(&rest[..start]);
        rest = &rest[start + 1..];
        let length = match rest.as_bytes()[0] {
            b'(' => rest.find(')').unwrap() + 1,
            b'x' => 3,
            b'0' | b'c' | b'a' => 2,
            _ => 1,
        };
        let name = &rest[..length];
        text.push_str(&match name {
            "n" => "\n".to_string(),
            "00" => "\0".to_string(),
            hex if hex.starts_with('x') => {
                char::from(u8::from_str_radix(&hex[1..], 16).unwrap()).to_string()
            }
            _ => atom(name).unwrap_or_else(|| panic!("MemoryGit does not model %{name}")),
        });
        rest = &rest[length..];
    }
    text + rest
}

impl Repository {
    fn remote_url(&self, name: &str, push: bool) -> Option<&String> {
        push.then(|| self.config.get(&format!("remote.{name}.pushurl")))
            .flatten()
            .or_else(|| self.config.get(&format!("remote.{name}.url")))
    }

    fn set_ref(&mut self, name: &str, commit: Option<&str>) {
        if let Some(commit) = commit {
            self.refs.insert(name.to_string(), commit.to_string());
        } else {
            self.refs.remove(name);
        }
    }
}

impl Store {
    pub(super) fn run(&mut self, directory: &Path, args: &[&str], now: i64) -> Answer {
        let mut directory = directory.to_path_buf();
        let mut args = args;
        loop {
            match args {
                ["-C", path, rest @ ..] => {
                    directory = absolute(&directory, path);
                    args = rest;
                }
                ["-c", _, rest @ ..] | ["--literal-pathspecs" | "--no-pager", rest @ ..] => {
                    args = rest;
                }
                _ => break,
            }
        }
        match args[0] {
            "init" => return Ok(self.init(&directory, args)),
            "clone" => return self.clone_repository(&directory, args),
            "check-ref-format" => {
                return if valid_ref(args[1]) {
                    Ok(String::new())
                } else {
                    silent()
                };
            }
            _ => {}
        }
        let at = self.locate(&directory)?;
        match args[0] {
            "add" => self.add(at, args),
            "branch" => self.branch(at, args),
            "bundle" => self.bundle(at, &directory, args),
            "checkout" | "switch" => self.checkout(at, args),
            "cherry" => self.cherry(at, args),
            "cherry-pick" => self.cherry_pick(at, args, now),
            "clean" => self.clean(at, args),
            "commit" => self.commit(at, args, now),
            "config" => self.config(at, args),
            "diff" => self.diff(at, args),
            "fetch" => self.fetch(at, &directory, args),
            "for-each-ref" => Ok(self.for_each_ref(at, args)),
            "log" => self.log(at, args),
            "ls-files" => self.ls_files(at, args),
            "ls-remote" => self.ls_remote(at, args),
            "merge" => self.merge(at, args, now),
            "merge-base" => self.merge_base(at, args),
            "merge-tree" => self.merge_tree(at, args),
            "pull" => self.pull(at, &directory, args, now),
            "push" => self.push(at, args),
            "rebase" => self.rebase(at, args, now),
            "reflog" => self.reflog(at, args),
            "remote" => self.remote(at, args),
            "reset" => self.reset(at, args),
            "rev-list" => self.rev_list(at, args),
            "rev-parse" => self.rev_parse(at, args),
            "rm" => self.rm(at, args),
            "show" => self.show(at, args),
            "show-ref" => self.show_ref(at, args),
            "status" => self.status(at, args),
            "symbolic-ref" => self.symbolic_ref(at, args),
            // Nothing here can make a tag, so a listing is empty.
            "tag" if args[1..].iter().all(|arg| arg.starts_with("--sort=")) => Ok(String::new()),
            "update-ref" => self.update_ref(at, args),
            "worktree" => self.worktree(at, &directory, args),
            _ => panic!("MemoryGit does not model `git {}`", args.join(" ")),
        }
    }

    // --- finding things ---

    fn locate(&self, directory: &Path) -> Answer<Place> {
        for ancestor in directory.ancestors() {
            for (repository, held) in self.repositories.iter().enumerate() {
                if held.directory == ancestor && ancestor.present() {
                    return Ok(Place {
                        repository,
                        worktree: None,
                    });
                }
                let worktree = held.worktrees.iter().position(|w| w.path == ancestor);
                if worktree.is_some() && ancestor.join(".git").present() {
                    return Ok(Place {
                        repository,
                        worktree,
                    });
                }
            }
        }
        fatal("not a git repository (or any of the parent directories): .git")
    }

    fn at(&self, at: Place) -> &Repository {
        &self.repositories[at.repository]
    }

    fn at_mut(&mut self, at: Place) -> &mut Repository {
        &mut self.repositories[at.repository]
    }

    fn worktree_at(&self, at: Place) -> Answer<&Worktree> {
        match at.worktree {
            Some(index) => Ok(&self.at(at).worktrees[index]),
            None => fatal("this operation must be run in a work tree"),
        }
    }

    fn worktree_mut(&mut self, at: Place) -> &mut Worktree {
        let index = at.worktree.expect("the command already found its worktree");
        &mut self.at_mut(at).worktrees[index]
    }

    fn head(&self, at: Place) -> &Head {
        let repository = self.at(at);
        match at.worktree {
            Some(index) => &repository.worktrees[index].head,
            None => repository
                .head
                .as_ref()
                .or_else(|| repository.worktrees.first().map(|w| &w.head))
                .expect("a repository is bare or has a main worktree"),
        }
    }

    fn head_commit(&self, at: Place) -> Option<String> {
        match self.head(at) {
            Head::Branch(name) => self.at(at).refs.get(name).cloned(),
            Head::Detached(commit) => Some(commit.clone()),
        }
    }

    fn head_tree(&self, at: Place) -> Tree {
        self.head_commit(at).map_or_default(|c| self.commits[&c].tree.clone())
    }

    /// Point `HEAD`, and its branch when it is on one, at `commit`.
    fn move_head(&mut self, at: Place, commit: &str) {
        match self.head(at).clone() {
            Head::Branch(name) => self.at_mut(at).set_ref(&name, Some(commit)),
            Head::Detached(_) => self.worktree_mut(at).head = Head::Detached(commit.to_string()),
        }
    }

    fn full_ref(&self, at: Place, name: &str) -> Option<String> {
        ["", "refs/", "refs/tags/", HEADS, "refs/remotes/"]
            .iter()
            .map(|prefix| format!("{prefix}{name}"))
            .find(|full| self.at(at).refs.contains_key(full))
    }

    fn resolve(&self, at: Place, spec: &str) -> Option<String> {
        let spec = spec.strip_suffix("^{commit}").or(spec.strip_suffix("^0")).unwrap_or(spec);
        let split = spec.find(['^', '~']).unwrap_or(spec.len());
        let (name, mut steps) = spec.split_at(split);
        let repository = self.at(at);
        let mut commit = match name {
            "HEAD" | "@" => self.head_commit(at)?,
            "FETCH_HEAD" => repository.fetch_head.clone()?,
            _ => match self.full_ref(at, name) {
                Some(full) => repository.refs[&full].clone(),
                None if name.len() >= 4 => {
                    repository.objects.iter().find(|id| id.starts_with(name))?.clone()
                }
                None => return None,
            },
        };
        while let Some(step) = steps.chars().next() {
            let digits = steps[1..].find(['^', '~']).map_or(steps.len(), |end| end + 1);
            let count: usize = steps[1..digits].parse().unwrap_or(1);
            steps = &steps[digits..];
            let (parent, times) = if step == '^' {
                (count - 1, 1)
            } else {
                (0, count)
            };
            for _ in 0..times {
                commit = self.commits[&commit].parents.get(parent)?.clone();
            }
        }
        Some(commit)
    }

    fn commit_named(&self, at: Place, spec: &str) -> Answer<String> {
        self.resolve(at, spec)
            .map_or_else(|| fatal(format!("bad revision '{spec}'")), Ok)
    }

    /// `tips` and everything they descend from.
    fn ancestry<'c>(&self, tips: impl IntoIterator<Item = &'c String>) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut waiting: Vec<String> = tips.into_iter().cloned().collect();
        while let Some(commit) = waiting.pop() {
            if found.insert(commit.clone()) {
                waiting.extend(self.commits[&commit].parents.iter().cloned());
            }
        }
        found
    }

    fn descends(&self, commit: &String, from: &str) -> bool {
        self.ancestry([commit]).contains(from)
    }

    fn best_common(&self, a: &String, b: &String) -> Option<String> {
        let common = &self.ancestry([a]) & &self.ancestry([b]);
        common
            .iter()
            .find(|one| !common.iter().any(|other| other != *one && self.descends(other, one)))
            .cloned()
    }

    /// The commits a revision range selects, newest first.
    fn selected(&self, at: Place, revisions: &[&str]) -> Answer<Vec<String>> {
        let mut wanted = Vec::new();
        let mut unwanted = Vec::new();
        let mut negated = false;
        for revision in revisions {
            match *revision {
                "--not" => negated = !negated,
                "--remotes" | "--branches" | "--all" => {
                    let prefix = match *revision {
                        "--remotes" => "refs/remotes/",
                        "--branches" => HEADS,
                        _ => "refs/",
                    };
                    let tips = self.at(at).refs.iter().filter(|(name, _)| name.starts_with(prefix));
                    let side = if negated { &mut unwanted } else { &mut wanted };
                    side.extend(tips.map(|(_, commit)| commit.clone()));
                }
                revision => {
                    if let Some((from, to)) = revision.split_once("..") {
                        let or_head = |side| if str::is_empty(side) { "HEAD" } else { side };
                        unwanted.push(self.commit_named(at, or_head(from))?);
                        wanted.push(self.commit_named(at, or_head(to))?);
                    } else if let Some(name) = revision.strip_prefix('^') {
                        unwanted.push(self.commit_named(at, name)?);
                    } else {
                        let commit = self.commit_named(at, revision)?;
                        if negated { &mut unwanted } else { &mut wanted }.push(commit);
                    }
                }
            }
        }
        let selected = &self.ancestry(&wanted) - &self.ancestry(&unwanted);
        Ok(self.newest_first(selected))
    }

    fn newest_first(&self, mut commits: BTreeSet<String>) -> Vec<String> {
        let mut ordered = Vec::new();
        while !commits.is_empty() {
            let parents: BTreeSet<&String> =
                commits.iter().flat_map(|c| &self.commits[c].parents).collect();
            let newest = commits
                .iter()
                .filter(|commit| !parents.contains(commit))
                .max_by_key(|commit| self.commits[*commit].time)
                .expect("history has no cycles")
                .clone();
            commits.remove(&newest);
            ordered.push(newest);
        }
        ordered
    }

    fn parent_tree(&self, commit: &str) -> Tree {
        self.commits[commit]
            .parents
            .first()
            .map_or_default(|parent| self.commits[parent].tree.clone())
    }

    /// What a commit changed, however it came to its place in history.
    fn patch(&self, commit: &str) -> Vec<Change> {
        let (from, to) = (self.parent_tree(commit), &self.commits[commit].tree);
        changed(&from, to)
            .into_iter()
            .map(|path| (path.clone(), from.get(path).cloned(), to.get(path).cloned()))
            .collect()
    }

    fn remote_at(&self, at: Place, name: &str, push: bool) -> Answer<Place> {
        let url = self.at(at).remote_url(name, push).map_or(name, String::as_str);
        let path = absolute(&self.root(at), url);
        let found = self.repositories.iter().position(|held| {
            held.directory.present()
                && (held.directory == path || held.directory == path.join(".git"))
        });
        match found {
            Some(repository) => Ok(Place {
                repository,
                worktree: None,
            }),
            None => fatal(format!("'{url}' does not appear to be a git repository")),
        }
    }

    fn root(&self, at: Place) -> PathBuf {
        at.worktree
            .map_or(&self.at(at).directory, |index| &self.at(at).worktrees[index].path)
            .clone()
    }

    // --- changing things ---

    fn record(&mut self, at: Place, commit: Commit) -> String {
        let id = object_id(&(&commit.parents, &commit.tree, &commit.message, commit.time));
        self.commits.insert(id.clone(), commit);
        self.at_mut(at).objects.insert(id.clone());
        id
    }

    /// Bring the checkout and index from the index's tree to `tree`. Without
    /// `force`, refuse to overwrite anything that is not committed.
    fn check_out(&mut self, at: Place, tree: &Tree, force: bool) -> Answer<()> {
        let worktree = self.worktree_at(at)?;
        let disk = on_disk(&worktree.path);
        let mut touched: Vec<String> =
            changed(&worktree.index, tree).into_iter().cloned().collect();
        if force {
            touched.extend(
                changed(&disk, tree)
                    .into_iter()
                    .filter(|path| tree.contains_key(*path) || worktree.index.contains_key(*path))
                    .cloned(),
            );
        } else if let Some(path) = touched.iter().find(|path| {
            disk.get(*path) != worktree.index.get(*path) && disk.get(*path) != tree.get(*path)
        }) {
            return refused(format!(
                "error: Your local changes to the following files would be overwritten:\n\t{path}"
            ));
        }
        for path in &touched {
            put(&worktree.path, path, tree.get(path));
        }
        self.worktree_mut(at).index = tree.clone();
        Ok(())
    }

    fn new_worktree(&mut self, repository: usize, path: &Path, head: Head) -> Answer<()> {
        files::create_dir_all(path).unwrap();
        let link = path.join(".git");
        if self.repositories[repository].directory == link {
            files::create_dir_all(&link).unwrap();
        } else {
            let owner = &self.repositories[repository].directory;
            files::write(&link, format!("gitdir: {}\n", owner.display())).unwrap();
        }
        let worktrees = &mut self.repositories[repository].worktrees;
        worktrees.push(Worktree {
            path: path.to_path_buf(),
            head,
            index: Tree::new(),
            stopped_rebase: None,
        });
        let at = Place {
            repository,
            worktree: Some(worktrees.len() - 1),
        };
        let tree = self.head_tree(at);
        self.check_out(at, &tree, false)
    }

    fn init(&mut self, directory: &Path, args: &[&str]) -> String {
        let args = Args::parse(args, &["--bare"], &["-b", "--initial-branch"]);
        let path = absolute(directory, args.words.first().unwrap_or(&"."));
        let branch = args.value("-b").or(args.value("--initial-branch")).unwrap_or("main");
        let head = Head::Branch(format!("{HEADS}{branch}"));
        let bare = args.has("--bare");
        let git = if bare {
            path.clone()
        } else {
            path.join(".git")
        };
        files::create_dir_all(&git).unwrap();
        // A repository a test deleted leaves its place to the next one there.
        self.repositories.retain(|held| held.directory != git);
        self.repositories.push(Repository {
            directory: git,
            head: bare.then(|| head.clone()),
            worktrees: Vec::new(),
            refs: BTreeMap::new(),
            objects: BTreeSet::new(),
            config: BTreeMap::new(),
            fetch_head: None,
        });
        if !bare {
            let created = self.new_worktree(self.repositories.len() - 1, &path, head);
            assert!(created.is_ok(), "an unborn branch has nothing to check out");
        }
        String::new()
    }

    fn clone_repository(&mut self, directory: &Path, args: &[&str]) -> Answer {
        let parsed = Args::parse(args, &["--bare"], &["--branch", "-b"]);
        let [source, target] = parsed.words[..] else {
            panic!("MemoryGit clones to a named directory")
        };
        let path = absolute(directory, source);
        let bare = parsed.has("--bare");
        let from = self
            .repositories
            .iter()
            .position(|held| held.directory == path || held.directory == path.join(".git"));
        let Some(from) = from else {
            return fatal(format!("repository '{source}' does not exist"));
        };
        let from = Place {
            repository: from,
            worktree: None,
        };
        let theirs = match self.head(from) {
            Head::Branch(name) => name.strip_prefix(HEADS).unwrap().to_string(),
            Head::Detached(_) => panic!("MemoryGit clones only from a branch"),
        };
        let branch = parsed.value("--branch").or(parsed.value("-b")).unwrap_or(&theirs);
        let mut init = vec!["init", "-b", branch];
        init.extend(bare.then_some("--bare"));
        init.push(target);
        self.init(directory, &init);
        let repository = self.repositories.len() - 1;
        let at = Place {
            repository,
            worktree: (!bare).then_some(0),
        };
        let objects = self.at(from).objects.clone();
        let refs = self.at(from).refs.clone();
        let ours = self.at_mut(at);
        ours.objects = objects;
        ours.config.insert("remote.origin.url".into(), source.to_string());
        for (name, commit) in refs {
            if bare {
                ours.set_ref(&name, Some(&commit));
            } else if let Some(name) = name.strip_prefix(HEADS) {
                ours.set_ref(&format!("{TRACKING}{name}"), Some(&commit));
            }
        }
        if !bare {
            let tracked = format!("{TRACKING}{branch}");
            if let Some(commit) = ours.refs.get(&tracked).cloned() {
                ours.set_ref(&format!("{HEADS}{branch}"), Some(&commit));
                track(ours, branch);
                let tree = self.commits[&commit].tree.clone();
                self.check_out(at, &tree, false)?;
            }
        }
        Ok(String::new())
    }

    fn add(&mut self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["-A", "--all", "-N", "-f", "--force"], &[]);
        assert!(!args.has("-N"), "MemoryGit does not model intent to add");
        let worktree = self.worktree_at(at)?;
        let disk = on_disk(&worktree.path);
        let mut paths: Vec<&str> = args.words.iter().chain(&args.paths).copied().collect();
        if paths.is_empty() {
            paths.push(".");
        }
        let mut index = worktree.index.clone();
        for within in paths {
            let known = |tree: &Tree| tree.keys().any(|path| below(path, within));
            if within != "." && !known(&disk) && !known(&index) {
                return fatal(format!("pathspec '{within}' did not match any files"));
            }
            index.retain(|path, _| !below(path, within));
            index.extend(
                disk.iter()
                    .filter(|(p, _)| below(p, within))
                    .map(|(p, c)| (p.clone(), c.clone())),
            );
        }
        self.worktree_mut(at).index = index;
        Ok(String::new())
    }

    fn rm(&mut self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["--cached", "-r", "-f", "--ignore-unmatch"], &[]);
        let root = self.worktree_at(at)?.path.clone();
        for within in args.words.iter().chain(&args.paths) {
            let index = &mut self.worktree_mut(at).index;
            let removed: Vec<String> = index.keys().filter(|p| below(p, within)).cloned().collect();
            if removed.is_empty() && !args.has("--ignore-unmatch") {
                return fatal(format!("pathspec '{within}' did not match any files"));
            }
            for path in removed {
                index.remove(&path);
                if !args.has("--cached") {
                    put(&root, &path, None);
                }
            }
        }
        Ok(String::new())
    }

    fn commit(&mut self, at: Place, args: &[&str], now: i64) -> Answer {
        let args = Args::parse(
            args,
            &[
                "--allow-empty",
                "--amend",
                "--no-edit",
                "--no-verify",
                "--no-gpg-sign",
            ],
            &["-m", "-am", "-qm", "-qam", "--message"],
        );
        if args.has("-am") || args.has("-qam") {
            let disk = on_disk(&self.worktree_at(at)?.path);
            let index = &mut self.worktree_mut(at).index;
            *index = index
                .keys()
                .filter_map(|path| Some((path.clone(), disk.get(path)?.clone())))
                .collect();
        }
        let tree = self.worktree_at(at)?.index.clone();
        let head = self.head_commit(at);
        let amended = args.has("--amend").then(|| self.commits[head.as_ref().unwrap()].clone());
        let message = ["-m", "-am", "-qm", "-qam", "--message"]
            .iter()
            .find_map(|name| args.value(name))
            .map(str::to_string)
            .or_else(|| amended.as_ref().map(|c| c.message.clone()))
            .expect("a commit needs a message");
        if amended.is_none() && !args.has("--allow-empty") && tree == self.head_tree(at) {
            return refused("nothing to commit, working tree clean");
        }
        let parents = amended.map_or_else(|| head.into_iter().collect(), |c| c.parents);
        let id = self.record(
            at,
            Commit {
                parents,
                tree,
                message,
                time: now,
            },
        );
        self.move_head(at, &id);
        Ok(args.unless_quiet(&format!("[{}]\n", &id[..SHORT])))
    }

    fn checkout(&mut self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["--detach", "-f"], &["-b", "-B", "--orphan", "-c"]);
        if !args.paths.is_empty() {
            return self.restore(at, &args);
        }
        if let Some(name) = args.value("--orphan") {
            self.worktree_at(at)?;
            self.worktree_mut(at).head = Head::Branch(format!("{HEADS}{name}"));
            return Ok(String::new());
        }
        let created = args.value("-b").or(args.value("-B")).or(args.value("-c"));
        let mut target = args.words.first().copied().unwrap_or("HEAD");
        assert!(target != "-", "MemoryGit does not model `checkout -`");
        let mut head = None;
        if let Some(name) = created {
            let full = format!("{HEADS}{name}");
            if !args.has("-B") && self.at(at).refs.contains_key(&full) {
                return fatal(format!("a branch named '{name}' already exists"));
            }
            head = Some(full);
        } else if !args.has("--detach") {
            let full = format!("{HEADS}{target}");
            if self.at(at).refs.contains_key(&full) {
                head = Some(full);
            } else if let Some(tracked) =
                self.at(at).refs.get(&format!("{TRACKING}{target}")).cloned()
            {
                let repository = self.at_mut(at);
                repository.set_ref(&full, Some(&tracked));
                track(repository, target);
                head = Some(full);
            }
        }
        if let Some(full) = &head
            && let Some(holder) = self.checked_out(at, full)
        {
            return fatal(format!(
                "'{full}' is already used by worktree at '{}'",
                holder.display()
            ));
        }
        if created.is_some() && self.head_commit(at).is_none() {
            target = "";
        }
        if target.is_empty() {
            self.worktree_mut(at).head = Head::Branch(head.unwrap());
        } else {
            let Some(commit) = self.resolve(at, target) else {
                return refused(format!("error: pathspec '{target}' did not match any file(s)"));
            };
            let tree = self.commits[&commit].tree.clone();
            self.carry_over(at, &tree, args.has("-f"))?;
            if created.is_some() {
                self.at_mut(at).set_ref(head.as_ref().unwrap(), Some(&commit));
            }
            self.worktree_mut(at).head = head.map_or(Head::Detached(commit), Head::Branch);
        }
        Ok(String::new())
    }

    /// Switch to `tree`, keeping staged and unstaged changes to files on
    /// which it does not differ from `HEAD`.
    fn carry_over(&mut self, at: Place, tree: &Tree, force: bool) -> Answer<()> {
        let from = self.head_tree(at);
        let index = self.worktree_at(at)?.index.clone();
        let target = if force {
            tree.clone()
        } else {
            match merge(&from, &index, tree) {
                Ok(target) => target,
                Err(paths) => {
                    return refused(format!(
                        "error: Your local changes to the following files would be overwritten:\n\t{}",
                        paths.join("\n\t")
                    ));
                }
            }
        };
        self.check_out(at, &target, force)
    }

    /// `checkout [<commit>] -- <paths>`.
    fn restore(&mut self, at: Place, args: &Args<'_>) -> Answer {
        let worktree = self.worktree_at(at)?;
        let root = worktree.path.clone();
        let source = match args.words.first() {
            Some(name) => self.commits[&self.commit_named(at, name)?].tree.clone(),
            None => worktree.index.clone(),
        };
        for within in &args.paths {
            let found: Vec<_> = source.iter().filter(|(path, _)| below(path, within)).collect();
            if found.is_empty() {
                return refused(format!("error: pathspec '{within}' did not match any file(s)"));
            }
            for (path, contents) in found {
                put(&root, path, Some(contents));
                self.worktree_mut(at).index.insert(path.clone(), contents.clone());
            }
        }
        Ok(String::new())
    }

    /// The worktree, other than the one at `at`, that has a branch checked out.
    fn checked_out(&self, at: Place, full: &str) -> Option<PathBuf> {
        let head = Head::Branch(full.to_string());
        self.at(at)
            .worktrees
            .iter()
            .enumerate()
            .find(|(index, held)| Some(*index) != at.worktree && held.head == head)
            .map(|(_, held)| held.path.clone())
    }

    fn reset(&mut self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["--hard", "--keep", "--soft", "--mixed"], &[]);
        let commit = self.commit_named(at, args.words.first().unwrap_or(&"HEAD"))?;
        let tree = self.commits[&commit].tree.clone();
        self.worktree_at(at)?;
        if !args.paths.is_empty() {
            let index = &mut self.worktree_mut(at).index;
            index.retain(|path, _| !args.selects(path));
            index.extend(tree.into_iter().filter(|(path, _)| args.selects(path)));
            return Ok(String::new());
        }
        if args.has("--hard") {
            self.check_out(at, &tree, true)?;
        } else if args.has("--keep") {
            self.carry_over(at, &tree, false)?;
        } else if !args.has("--soft") {
            self.worktree_mut(at).index = tree;
        }
        self.worktree_mut(at).stopped_rebase = None;
        self.move_head(at, &commit);
        Ok(String::new())
    }

    fn clean(&mut self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["-fdx", "-fd", "-ffdx"], &[]);
        let worktree = self.worktree_at(at)?;
        for path in on_disk(&worktree.path).keys() {
            if args.selects(path) && !worktree.index.contains_key(path) {
                put(&worktree.path, path, None);
            }
        }
        Ok(String::new())
    }

    fn update_ref(&mut self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["-d", "--no-deref"], &[]);
        let (name, commit, expected) = if args.has("-d") {
            (args.words[0], None, args.words.get(1))
        } else {
            (args.words[0], Some(self.commit_named(at, args.words[1])?), args.words.get(2))
        };
        let current = self.at(at).refs.get(name);
        if let Some(expected) = expected
            && current.map(String::as_str) != Some(expected)
        {
            return refused(format!(
                "error: cannot lock ref '{name}': is at {} but expected {expected}",
                current.map_or("nothing", |c| c)
            ));
        }
        self.at_mut(at).set_ref(name, commit.as_deref());
        Ok(String::new())
    }

    fn symbolic_ref(&mut self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["--short"], &[]);
        match args.words[..] {
            ["HEAD"] => match self.head(at) {
                Head::Branch(name) if args.has("--short") => {
                    Ok(format!("{}\n", name.trim_start_matches(HEADS)))
                }
                Head::Branch(name) => Ok(format!("{name}\n")),
                Head::Detached(_) => fatal("ref HEAD is not a symbolic ref"),
            },
            ["HEAD", target] => {
                let head = Head::Branch(target.to_string());
                match at.worktree {
                    Some(_) => self.worktree_mut(at).head = head,
                    None => self.at_mut(at).head = Some(head),
                }
                Ok(String::new())
            }
            _ => panic!("MemoryGit models only HEAD as a symbolic ref"),
        }
    }

    fn branch(&mut self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(
            args,
            &["-D", "-d", "--show-current", "-m", "-M", "-f", "--list"],
            &["--merged", "--format", "--contains"],
        );
        if args.has("--show-current") {
            return Ok(match self.head(at) {
                Head::Branch(name) => format!("{}\n", name.trim_start_matches(HEADS)),
                Head::Detached(_) => String::new(),
            });
        }
        if args.has("-d") || args.has("-D") {
            let mut text = String::new();
            for name in &args.words {
                let commit = self.delete_branch(at, name, args.has("-D"))?;
                writeln!(text, "Deleted branch {name} (was {}).", &commit[..SHORT]).unwrap();
            }
            return Ok(args.unless_quiet(&text));
        }
        if args.has("-m") || args.has("-M") {
            let (from, to) = match args.words[..] {
                [from, to] => (format!("{HEADS}{from}"), to),
                [to] => match self.head(at) {
                    Head::Branch(name) => (name.clone(), to),
                    Head::Detached(_) => return fatal("cannot rename the current branch"),
                },
                _ => panic!("a rename names one or two branches"),
            };
            let to = Head::Branch(format!("{HEADS}{to}"));
            let repository = self.at_mut(at);
            if let Some(commit) = repository.refs.get(&from).cloned()
                && let Head::Branch(name) = &to
            {
                repository.set_ref(&from, None);
                repository.set_ref(name, Some(&commit));
            }
            for worktree in &mut repository.worktrees {
                if worktree.head == Head::Branch(from.clone()) {
                    worktree.head = to.clone();
                }
            }
            return Ok(String::new());
        }
        if let [name, rest @ ..] = &args.words[..]
            && !args.has("--list")
        {
            let full = format!("{HEADS}{name}");
            if self.at(at).refs.contains_key(&full) && !args.has("-f") {
                return fatal(format!("a branch named '{name}' already exists"));
            }
            let start = rest.first().unwrap_or(&"HEAD");
            let Some(commit) = self.resolve(at, start) else {
                return fatal(format!("not a valid object name: '{start}'"));
            };
            self.at_mut(at).set_ref(&full, Some(&commit));
            return Ok(String::new());
        }
        self.list_branches(at, &args)
    }

    fn delete_branch(&mut self, at: Place, name: &str, force: bool) -> Answer {
        let full = format!("{HEADS}{name}");
        let Some(commit) = self.at(at).refs.get(&full).cloned() else {
            return refused(format!("error: branch '{name}' not found"));
        };
        let nowhere = Place {
            worktree: None,
            ..at
        };
        if let Some(holder) = self.checked_out(nowhere, &full) {
            return refused(format!(
                "error: cannot delete branch '{name}' used by worktree at '{}'",
                holder.display()
            ));
        }
        if !force {
            let upstream = self
                .at(at)
                .config
                .contains_key(&format!("branch.{name}.merge"))
                .then(|| self.at(at).refs.get(&format!("{TRACKING}{name}")).cloned())
                .flatten()
                .or_else(|| self.head_commit(at));
            if !upstream.is_some_and(|into| self.descends(&into, &commit)) {
                return refused(format!("error: the branch '{name}' is not fully merged"));
            }
        }
        self.at_mut(at).set_ref(&full, None);
        Ok(commit)
    }

    fn list_branches(&self, at: Place, args: &Args<'_>) -> Answer {
        let merged = match args.value("--merged") {
            Some(into) => Some(self.ancestry([&self.commit_named(at, into)?])),
            None => None,
        };
        assert!(args.value("--contains").is_none(), "MemoryGit does not model --contains");
        let mut text = String::new();
        for (full, commit) in &self.at(at).refs {
            let Some(name) = full.strip_prefix(HEADS) else {
                continue;
            };
            if merged.as_ref().is_some_and(|merged| !merged.contains(commit))
                || !(args.words.is_empty() || args.words.iter().any(|w| matches(w, name)))
            {
                continue;
            }
            if let Some(format) = args.value("--format") {
                writeln!(text, "{}", self.ref_line(format, full, commit)).unwrap();
            } else {
                let mark = if *self.head(at) == Head::Branch(full.clone()) {
                    "*"
                } else {
                    " "
                };
                writeln!(text, "{mark} {name}").unwrap();
            }
        }
        Ok(text)
    }

    // --- history ---

    /// Apply what `commit` changed to the index and checkout.
    fn apply(&mut self, at: Place, commit: &str) -> Answer<std::result::Result<Tree, Vec<String>>> {
        let (from, to) = (self.parent_tree(commit), self.commits[commit].tree.clone());
        let ours = self.head_tree(at);
        match merge(&from, &ours, &to) {
            Ok(tree) => {
                self.check_out(at, &tree, false)?;
                Ok(Ok(tree))
            }
            Err(conflicts) => {
                let root = self.worktree_at(at)?.path.clone();
                for path in &conflicts {
                    let side = |tree: &Tree| {
                        String::from_utf8_lossy(tree.get(path).map_or(&[][..], |c| c)).into_owned()
                    };
                    let marked = format!(
                        "<<<<<<< HEAD\n{}=======\n{}>>>>>>> {}\n",
                        side(&ours),
                        side(&to),
                        &commit[..SHORT]
                    );
                    put(&root, path, Some(&marked.into_bytes()));
                }
                Ok(Err(conflicts))
            }
        }
    }

    fn cherry_pick(&mut self, at: Place, args: &[&str], now: i64) -> Answer {
        let args = Args::parse(args, &["--no-commit", "-n"], &[]);
        for name in &args.words {
            let commit = self.commit_named(at, name)?;
            match self.apply(at, &commit)? {
                Err(paths) => {
                    return refused(format!("error: could not apply: conflict in {paths:?}"));
                }
                Ok(tree) if !args.has("--no-commit") && !args.has("-n") => {
                    let message = self.commits[&commit].message.clone();
                    let parents = self.head_commit(at).into_iter().collect();
                    let id = self.record(
                        at,
                        Commit {
                            parents,
                            tree,
                            message,
                            time: now,
                        },
                    );
                    self.move_head(at, &id);
                }
                Ok(_) => {}
            }
        }
        Ok(String::new())
    }

    fn dirty(&self, at: Place) -> Answer<bool> {
        let worktree = self.worktree_at(at)?;
        let disk = on_disk(&worktree.path);
        Ok(worktree.index != self.head_tree(at)
            || worktree.index.iter().any(|(path, contents)| disk.get(path) != Some(contents)))
    }

    fn rebase(&mut self, at: Place, args: &[&str], now: i64) -> Answer {
        let args = Args::parse(args, &["--abort"], &[]);
        let head = self.worktree_at(at)?.head.clone();
        if args.has("--abort") {
            let Some((branch, _)) = self.worktree_mut(at).stopped_rebase.take() else {
                return fatal("no rebase in progress");
            };
            let tree = if let Some(full) = self.full_ref(at, &branch) {
                self.worktree_mut(at).head = Head::Branch(full.clone());
                self.commits[&self.at(at).refs[&full]].tree.clone()
            } else {
                self.worktree_mut(at).head = Head::Detached(branch.clone());
                self.commits[&branch].tree.clone()
            };
            self.check_out(at, &tree, true)?;
            return Ok(String::new());
        }
        if self.dirty(at)? {
            return refused("error: cannot rebase: You have unstaged changes.");
        }
        let onto = self.commit_named(at, args.words[0])?;
        let tip = self.commit_named(at, "HEAD")?;
        if self.descends(&tip, &onto) {
            return Ok(args.unless_quiet("Current branch is up to date.\n"));
        }
        let upstream = self.selected(at, &[&format!("{tip}..{onto}")])?;
        let known: Vec<_> = upstream.iter().map(|commit| self.patch(commit)).collect();
        let mut replayed = self.selected(at, &[&format!("{onto}..{tip}")])?;
        replayed.retain(|commit| {
            self.commits[commit].parents.len() < 2 && !known.contains(&self.patch(commit))
        });
        self.worktree_mut(at).head = Head::Detached(onto.clone());
        let tree = self.commits[&onto].tree.clone();
        self.check_out(at, &tree, true)?;
        for commit in replayed.into_iter().rev() {
            match self.apply(at, &commit)? {
                Ok(tree) => {
                    if tree == self.head_tree(at) {
                        continue;
                    }
                    let parents = self.head_commit(at).into_iter().collect();
                    let message = self.commits[&commit].message.clone();
                    let id = self.record(
                        at,
                        Commit {
                            parents,
                            tree,
                            message,
                            time: now,
                        },
                    );
                    self.move_head(at, &id);
                }
                Err(paths) => {
                    let back = match head {
                        Head::Branch(name) | Head::Detached(name) => name,
                    };
                    let message = paths.iter().fold(String::new(), |text, path| {
                        text + &format!("CONFLICT (content): Merge conflict in {path}\n")
                    });
                    self.worktree_mut(at).stopped_rebase = Some((back, paths));
                    return refused(format!(
                        "{message}error: could not apply {}",
                        &commit[..SHORT]
                    ));
                }
            }
        }
        let rebased = self.head_commit(at).unwrap();
        if let Head::Branch(name) = &head {
            self.at_mut(at).set_ref(name, Some(&rebased));
            self.worktree_mut(at).head = head;
        }
        Ok(String::new())
    }

    fn merge(&mut self, at: Place, args: &[&str], now: i64) -> Answer {
        let args = Args::parse(args, &["--ff-only", "--no-ff", "--no-edit"], &["-m"]);
        let theirs = self.commit_named(at, args.words[0])?;
        self.worktree_at(at)?;
        let Some(ours) = self.head_commit(at) else {
            return fatal("MemoryGit merges only into a branch with commits");
        };
        if self.descends(&ours, &theirs) {
            return Ok(args.unless_quiet("Already up to date.\n"));
        }
        let tree = self.commits[&theirs].tree.clone();
        if self.descends(&theirs, &ours) && !args.has("--no-ff") {
            self.carry_over(at, &tree, false)?;
            self.move_head(at, &theirs);
            return Ok(args.unless_quiet("Fast-forward\n"));
        }
        if args.has("--ff-only") {
            return fatal("Not possible to fast-forward, aborting.");
        }
        let base = self.best_common(&ours, &theirs).expect("the histories are related");
        let Ok(tree) = merge(&self.commits[&base].tree, &self.commits[&ours].tree, &tree) else {
            panic!("MemoryGit does not model a merge that stops on a conflict");
        };
        self.check_out(at, &tree, false)?;
        let message = args
            .value("-m")
            .map_or_else(|| format!("Merge '{}'", args.words[0]), str::to_string);
        let merged = Commit {
            parents: vec![ours, theirs],
            tree,
            message,
            time: now,
        };
        let id = self.record(at, merged);
        self.move_head(at, &id);
        Ok(String::new())
    }

    fn merge_base(&self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["--is-ancestor"], &[]);
        let [a, b] = args.words[..] else {
            panic!("merge-base compares two commits")
        };
        let (Some(a), Some(b)) = (self.resolve(at, a), self.resolve(at, b)) else {
            return fatal(format!("Not a valid commit name {a} or {b}"));
        };
        if args.has("--is-ancestor") {
            return if self.descends(&b, &a) {
                Ok(String::new())
            } else {
                silent()
            };
        }
        self.best_common(&a, &b).map_or_else(silent, |base| Ok(format!("{base}\n")))
    }

    fn merge_tree(&self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["--write-tree", "--no-messages"], &[]);
        let a = self.commit_named(at, args.words[0])?;
        let b = self.commit_named(at, args.words[1])?;
        let Some(base) = self.best_common(&a, &b) else {
            return fatal("refusing to merge unrelated histories");
        };
        let tree = |id: &String| &self.commits[id].tree;
        match merge(tree(&base), tree(&a), tree(&b)) {
            Ok(merged) => Ok(format!("{}\n", object_id(&merged))),
            Err(_) => silent(),
        }
    }

    fn cherry(&self, at: Place, args: &[&str]) -> Answer {
        let (upstream, head) = (args[1], args.get(2).unwrap_or(&"HEAD"));
        let known: Vec<_> = self
            .selected(at, &[&format!("{head}..{upstream}")])?
            .iter()
            .map(|commit| self.patch(commit))
            .collect();
        let mut text = String::new();
        for commit in self.selected(at, &[&format!("{upstream}..{head}")])?.iter().rev() {
            let mark = if known.contains(&self.patch(commit)) {
                '-'
            } else {
                '+'
            };
            writeln!(text, "{mark} {commit}").unwrap();
        }
        Ok(text)
    }

    fn rev_list(&self, at: Place, args: &[&str]) -> Answer {
        if let ["--left-right", "--count", range] = args[1..] {
            let (left, right) = range.split_once("...").expect("two sides to compare");
            let only =
                |side: &str, other: &str| Ok(self.selected(at, &[side, "--not", other])?.len());
            return Ok(format!("{}\t{}\n", only(left, right)?, only(right, left)?));
        }
        let (options, revisions): (Vec<&str>, Vec<&str>) = args[1..]
            .iter()
            .partition(|arg| matches!(**arg, "--count" | "--merges" | "--reverse" | "--no-merges"));
        let mut commits = self.selected(at, &revisions)?;
        if options.contains(&"--merges") {
            commits.retain(|commit| self.commits[commit].parents.len() > 1);
        }
        if options.contains(&"--no-merges") {
            commits.retain(|commit| self.commits[commit].parents.len() < 2);
        }
        if options.contains(&"--reverse") {
            commits.reverse();
        }
        if options.contains(&"--count") {
            return Ok(format!("{}\n", commits.len()));
        }
        Ok(listed(commits, '\n'))
    }

    fn described(&self, format: &str, id: &str) -> String {
        let commit = &self.commits[id];
        formatted(format, &|atom| {
            Some(match atom {
                "H" => id.to_string(),
                "h" => id[..SHORT].to_string(),
                "s" => commit.message.lines().next().unwrap_or_default().to_string(),
                "B" => commit.message.clone(),
                "ct" | "at" => commit.time.to_string(),
                "P" => commit.parents.join(" "),
                "T" => object_id(&commit.tree),
                _ => return None,
            })
        })
    }

    fn log(&self, at: Place, args: &[&str]) -> Answer {
        // `-8` and `-1` limit the count.
        let limit = args[1..].iter().find_map(|a| a.strip_prefix('-')?.parse::<usize>().ok());
        let args: Vec<&str> = args
            .iter()
            .copied()
            .filter(|a| a.strip_prefix('-').is_none_or(|n| n.parse::<usize>().is_err()))
            .collect();
        let args = Args::parse(
            &args,
            &["--reverse", "--oneline", "--no-show-signature"],
            &["--format", "-n", "--pretty"],
        );
        let limit = limit.or_else(|| args.value("-n")?.parse().ok()).unwrap_or(usize::MAX);
        let words = if args.words.is_empty() {
            &["HEAD"][..]
        } else {
            &args.words
        };
        let mut commits = self.selected(at, words)?;
        commits.truncate(limit);
        if args.has("--reverse") {
            commits.reverse();
        }
        let format = if args.has("--oneline") {
            "%h %s"
        } else {
            args.value("--format").unwrap()
        };
        Ok(listed(commits.iter().map(|id| self.described(format, id)), '\n'))
    }

    fn show(&self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["-s", "--name-status", "--name-only"], &["--format"]);
        let spec = args.words.first().copied().unwrap_or("HEAD");
        if let Some((commit, path)) = spec.split_once(':') {
            let commit = self.commit_named(at, commit)?;
            return match self.commits[&commit].tree.get(path) {
                Some(contents) => Ok(String::from_utf8_lossy(contents).into_owned()),
                None => fatal(format!("path '{path}' does not exist in '{commit}'")),
            };
        }
        let commit = self.commit_named(at, spec)?;
        let format = args.value("--format").unwrap_or("%H");
        let mut text = self.described(format, &commit);
        if !text.is_empty() {
            text.push('\n');
        }
        if args.has("--name-status") || args.has("--name-only") {
            let (from, to) = (self.parent_tree(&commit), &self.commits[&commit].tree);
            for path in changed(&from, to) {
                if args.has("--name-status") {
                    write!(text, "{}\t", letter(from.get(path), to.get(path))).unwrap();
                }
                writeln!(text, "{path}").unwrap();
            }
        }
        Ok(text)
    }

    fn reflog(&self, at: Place, args: &[&str]) -> Answer {
        let ["reflog", "show", "-1", "--format=%ct", name, "--"] = args else {
            panic!("MemoryGit does not model `git {}`", args.join(" "));
        };
        // As in real Git, `%ct` is the time of the commit the entry names.
        let Some(commit) = self.resolve(at, name) else {
            return fatal(format!("bad revision '{name}'"));
        };
        Ok(format!("{}\n", self.commits[&commit].time))
    }

    // --- reading state ---

    fn diff(&self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(
            args,
            &[
                "--name-only",
                "--name-status",
                "--cached",
                "-z",
                "--no-renames",
                "--no-color",
                "-U0",
                "--stat",
            ],
            &["--diff-filter"],
        );
        let worktree = self.worktree_at(at)?;
        let end = if args.has("-z") { '\0' } else { '\n' };
        let wanted = args.value("--diff-filter");
        if wanted == Some("U") {
            let conflicts = worktree.stopped_rebase.as_ref().map_or(&[][..], |(_, paths)| paths);
            return Ok(listed(conflicts, end));
        }
        let on_disk = on_disk(&worktree.path);
        let tracked: Tree = on_disk
            .into_iter()
            .filter(|(path, _)| worktree.index.contains_key(path))
            .collect();
        let tree = |name: &str| -> Answer<Tree> {
            Ok(self.commits[&self.commit_named(at, name)?].tree.clone())
        };
        let range = args
            .words
            .first()
            .and_then(|w| w.split_once("..").map(|r| (r, w.contains("..."))));
        let (from, to) = match (range, &args.words[..]) {
            (Some(((from, to), false)), _) => (tree(from)?, tree(to)?),
            (Some(((from, to), true)), _) => {
                let to = self.commit_named(at, to.trim_start_matches('.'))?;
                let from = self.commit_named(at, from)?;
                let base = self.best_common(&from, &to).expect("the histories are related");
                (self.commits[&base].tree.clone(), self.commits[&to].tree.clone())
            }
            (None, [from, to]) => (tree(from)?, tree(to)?),
            (None, [from]) if args.has("--cached") => (tree(from)?, worktree.index.clone()),
            (None, []) if args.has("--cached") => (self.head_tree(at), worktree.index.clone()),
            (None, [from]) => (tree(from)?, tracked),
            _ => (worktree.index.clone(), tracked),
        };
        let mut found: Vec<(&String, char)> = changed(&from, &to)
            .into_iter()
            .filter(|path| args.selects(path))
            .map(|path| (path, letter(from.get(path), to.get(path))))
            .collect();
        found.retain(|(_, letter)| wanted.is_none_or(|wanted| wanted.contains(*letter)));
        if args.has("--quiet") {
            return if found.is_empty() {
                Ok(String::new())
            } else {
                silent()
            };
        }
        if args.has("--name-only") {
            return Ok(listed(found.iter().map(|(path, _)| path), end));
        }
        Ok(found.iter().fold(String::new(), |text, (path, letter)| {
            if args.has("--name-status") {
                return text + &format!("{letter}\t{path}\n");
            }
            if args.has("--stat") {
                return text + &format!(" {path} | 1 +\n");
            }
            text + &patch_text(path, from.get(*path), to.get(*path))
        }))
    }

    fn ls_files(&self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["--others", "--exclude-standard", "-z"], &[]);
        let worktree = self.worktree_at(at)?;
        let end = if args.has("-z") { '\0' } else { '\n' };
        let disk = on_disk(&worktree.path);
        let names: Vec<&String> = if args.has("--others") {
            disk.keys().filter(|path| !worktree.index.contains_key(*path)).collect()
        } else {
            worktree.index.keys().collect()
        };
        let selected = names
            .into_iter()
            .filter(|path| args.selects(path) && args.words.iter().all(|word| below(path, word)));
        Ok(listed(selected, end))
    }

    fn status(&self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(
            args,
            &["--porcelain", "--short", "--branch", "--ignored", "-z"],
            &["--untracked-files"],
        );
        let worktree = self.worktree_at(at)?;
        let end = if args.has("-z") { '\0' } else { '\n' };
        let (head, index, disk) = (self.head_tree(at), &worktree.index, on_disk(&worktree.path));
        let mut lines = Vec::new();
        if args.has("--branch") {
            lines.push(match self.head(at) {
                Head::Branch(name) => format!("## {}", name.trim_start_matches(HEADS)),
                Head::Detached(_) => "## HEAD (no branch)".to_string(),
            });
        }
        let known: BTreeSet<&String> = head.keys().chain(index.keys()).collect();
        for path in known {
            if !args.selects(path) {
                continue;
            }
            let staged = letter(head.get(path), index.get(path));
            let unstaged = if index.contains_key(path) {
                letter(index.get(path), disk.get(path))
            } else {
                ' '
            };
            if (staged, unstaged) != (' ', ' ') {
                lines.push(format!("{staged}{unstaged} {path}"));
            }
        }
        let mut untracked = BTreeSet::new();
        for path in disk.keys().filter(|path| !index.contains_key(*path) && args.selects(path)) {
            // Git names a directory with nothing tracked in it, not its files.
            let whole = path
                .match_indices('/')
                .map(|(end, _)| &path[..=end])
                .find(|directory| !index.keys().any(|known| known.starts_with(directory)))
                .filter(|_| args.value("--untracked-files") != Some("all"));
            untracked.insert(whole.unwrap_or(path));
        }
        if args.value("--untracked-files") != Some("no") {
            lines.extend(untracked.into_iter().map(|path| format!("?? {path}")));
        }
        Ok(listed(lines, end))
    }

    fn rev_parse(&self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(
            args,
            &[
                "--verify",
                "--abbrev-ref",
                "--short",
                "--show-toplevel",
                "--is-shallow-repository",
                "--is-inside-work-tree",
                "--git-common-dir",
            ],
            &["--path-format"],
        );
        if args.has("--show-toplevel") {
            return Ok(format!("{}\n", self.worktree_at(at)?.path.display()));
        }
        if args.has("--is-shallow-repository") {
            return Ok("false\n".to_string());
        }
        if args.has("--is-inside-work-tree") {
            return Ok(format!("{}\n", at.worktree.is_some()));
        }
        if args.has("--git-common-dir") {
            assert_eq!(args.value("--path-format"), Some("absolute"));
            return Ok(format!("{}\n", self.at(at).directory.display()));
        }
        let mut text = String::new();
        for word in &args.words {
            if args.has("--abbrev-ref") {
                let name = match self.head(at) {
                    Head::Branch(name) if *word == "HEAD" => name.trim_start_matches(HEADS),
                    _ => word,
                };
                writeln!(text, "{name}").unwrap();
                continue;
            }
            let id = match word.strip_suffix("^{tree}") {
                Some(commit) => self.resolve(at, commit).map(|c| object_id(&self.commits[&c].tree)),
                // Git takes a whole object id at its word.
                None if full_id(word) => Some((*word).to_string()),
                None => self.resolve(at, word),
            };
            match id {
                Some(id) if args.has("--short") => writeln!(text, "{}", &id[..SHORT]).unwrap(),
                Some(id) => writeln!(text, "{id}").unwrap(),
                None if args.has("--quiet") || args.has("-q") => return silent(),
                None => return fatal(format!("Needed a single revision: '{word}'")),
            }
        }
        Ok(text)
    }

    fn show_ref(&self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["--verify"], &[]);
        assert!(args.has("--verify"), "MemoryGit models only `show-ref --verify`");
        let name = args.words[0];
        match self.at(at).refs.get(name) {
            Some(_) if args.has("--quiet") => Ok(String::new()),
            Some(commit) => Ok(format!("{commit} {name}\n")),
            None if args.has("--quiet") => silent(),
            None => fatal(format!("'{name}' - not a valid ref")),
        }
    }

    fn ref_line(&self, format: &str, name: &str, commit: &str) -> String {
        formatted(format, &|atom| {
            Some(match atom {
                "(refname)" => name.to_string(),
                "(refname:short)" => ["refs/heads/", "refs/remotes/", "refs/tags/"]
                    .iter()
                    .find_map(|prefix| name.strip_prefix(prefix))
                    .unwrap_or(name)
                    .to_string(),
                "(objectname)" => commit.to_string(),
                "(committerdate:unix)" => self.commits[commit].time.to_string(),
                _ => return None,
            })
        })
    }

    fn for_each_ref(&self, at: Place, args: &[&str]) -> String {
        let args = Args::parse(args, &[], &["--format"]);
        let format = args.value("--format").unwrap_or("%(objectname) commit\t%(refname)");
        let refs = self.at(at).refs.iter().filter(|(name, _)| {
            args.words.is_empty() || args.words.iter().any(|pattern| matches(pattern, name))
        });
        listed(refs.map(|(name, commit)| self.ref_line(format, name, commit)), '\n')
    }

    fn config(&mut self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["--get", "--local", "--unset"], &[]);
        let config = &mut self.at_mut(at).config;
        match args.words[..] {
            [name] if args.has("--unset") => {
                config.remove(name);
                Ok(String::new())
            }
            [name] => config.get(name).map_or_else(silent, |value| Ok(format!("{value}\n"))),
            [name, value] => {
                config.insert(name.to_string(), value.to_string());
                Ok(String::new())
            }
            _ => panic!("MemoryGit reads or sets one setting"),
        }
    }

    // --- worktrees ---

    fn worktree(&mut self, at: Place, directory: &Path, args: &[&str]) -> Answer {
        let command = args[1];
        let args =
            Args::parse(&args[1..], &["--detach", "--force", "--porcelain", "-z"], &["-b", "-B"]);
        match command {
            "list" => Ok(self.list_worktrees(at, &args)),
            "prune" => {
                let mut index = 0;
                self.at_mut(at).worktrees.retain(|worktree| {
                    index += 1;
                    index == 1 || worktree.path.join(".git").present()
                });
                Ok(String::new())
            }
            "remove" => self.remove_worktree(at, &absolute(directory, args.words[0]), &args),
            "add" => {
                let path = absolute(directory, args.words[0]);
                if path.present() && files::read_dir(&path).unwrap().next().is_some() {
                    return fatal(format!("'{}' already exists", path.display()));
                }
                let source = args.words.get(1).copied().unwrap_or("HEAD");
                let commit = self.commit_named(at, source)?;
                let named = format!("{HEADS}{source}");
                let head = if let Some(name) = args.value("-b").or(args.value("-B")) {
                    let full = format!("{HEADS}{name}");
                    if args.has("-b") && self.at(at).refs.contains_key(&full) {
                        return fatal(format!("a branch named '{name}' already exists"));
                    }
                    self.at_mut(at).set_ref(&full, Some(&commit));
                    Head::Branch(full)
                } else if self.at(at).refs.contains_key(&named) && !args.has("--detach") {
                    if let Some(holder) = self.checked_out(
                        Place {
                            worktree: None,
                            ..at
                        },
                        &named,
                    ) {
                        return fatal(format!(
                            "'{source}' is already used by worktree at '{}'",
                            holder.display()
                        ));
                    }
                    Head::Branch(named)
                } else {
                    Head::Detached(commit)
                };
                self.new_worktree(at.repository, &path, head)?;
                Ok(String::new())
            }
            _ => panic!("MemoryGit does not model `git worktree {command}`"),
        }
    }

    fn list_worktrees(&self, at: Place, args: &Args<'_>) -> String {
        let end = if args.has("-z") { '\0' } else { '\n' };
        let mut lines = Vec::new();
        let repository = self.at(at);
        if repository.head.is_some() {
            lines.extend([
                format!("worktree {}", repository.directory.display()),
                "bare".into(),
            ]);
            lines.push(String::new());
        }
        for (index, worktree) in repository.worktrees.iter().enumerate() {
            let place = Place {
                worktree: Some(index),
                ..at
            };
            let commit = self.head_commit(place).unwrap_or_else(|| "0".repeat(40));
            if !args.has("--porcelain") {
                lines.push(format!("{}  {}", worktree.path.display(), &commit[..SHORT]));
                continue;
            }
            lines.push(format!("worktree {}", worktree.path.display()));
            lines.push(format!("HEAD {commit}"));
            lines.push(match &worktree.head {
                Head::Branch(name) => format!("branch {name}"),
                Head::Detached(_) => "detached".to_string(),
            });
            if index > 0 && !worktree.path.join(".git").present() {
                lines.push("prunable gitdir file points to non-existent location".to_string());
            }
            lines.push(String::new());
        }
        listed(lines, end)
    }

    fn remove_worktree(&mut self, at: Place, path: &Path, args: &Args<'_>) -> Answer {
        let Some(index) = self.at(at).worktrees.iter().position(|w| w.path == path) else {
            return fatal(format!("'{}' is not a working tree", path.display()));
        };
        if index == 0 && self.at(at).head.is_none() {
            return fatal(format!("'{}' is a main working tree", path.display()));
        }
        let place = Place {
            worktree: Some(index),
            ..at
        };
        if path.present() {
            if !args.has("--force") && !self.status(place, &["status", "--porcelain"])?.is_empty() {
                return fatal(format!("'{}' contains modified or untracked files", path.display()));
            }
            files::remove_dir_all(path).unwrap();
        }
        self.at_mut(at).worktrees.remove(index);
        Ok(String::new())
    }

    // --- remotes ---

    fn remote(&mut self, at: Place, args: &[&str]) -> Answer {
        let command = args[1];
        let args = Args::parse(&args[1..], &["--push", "--all"], &[]);
        let name = args.words[0];
        let known = self.at(at).config.contains_key(&format!("remote.{name}.url"));
        if !known && command != "add" {
            return Err(Failure(2, format!("error: No such remote '{name}'\n")));
        }
        let config = &mut self.at_mut(at).config;
        match command {
            "add" => {
                config.insert(format!("remote.{name}.url"), args.words[1].to_string());
            }
            "set-url" => {
                let kind = if args.has("--push") { "pushurl" } else { "url" };
                config.insert(format!("remote.{name}.{kind}"), args.words[1].to_string());
            }
            "remove" => {
                config.retain(|key, _| !key.starts_with(&format!("remote.{name}.")));
                let tracking = format!("refs/remotes/{name}/");
                self.at_mut(at).refs.retain(|full, _| !full.starts_with(&tracking));
            }
            "get-url" => {
                let url = self.at(at).remote_url(name, args.has("--push")).unwrap();
                return Ok(format!("{url}\n"));
            }
            _ => panic!("MemoryGit does not model `git remote {command}`"),
        }
        Ok(String::new())
    }

    fn ls_remote(&self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(args, &["--heads", "--exit-code"], &[]);
        let remote = self.remote_at(at, args.words.first().unwrap_or(&"origin"), false)?;
        let mut rows: Vec<(String, String)> = Vec::new();
        if !args.has("--heads")
            && let Some(commit) = self.head_commit(remote)
        {
            rows.push((commit, "HEAD".to_string()));
        }
        rows.extend(
            self.at(remote).refs.iter().map(|(name, commit)| (commit.clone(), name.clone())),
        );
        rows.retain(|(_, name)| !args.has("--heads") || name.starts_with(HEADS));
        if let patterns @ [_, ..] = &args.words[1.min(args.words.len())..] {
            rows.retain(|(_, name)| {
                patterns.iter().any(|p| name == p || name.ends_with(&format!("/{p}")))
            });
        }
        if rows.is_empty() && args.has("--exit-code") {
            return Err(Failure(2, String::new()));
        }
        Ok(listed(rows.iter().map(|(commit, name)| format!("{commit}\t{name}")), '\n'))
    }

    /// Give one repository every commit that `tip` needs.
    fn send(&mut self, tip: &String, to: Place) {
        let objects = self.ancestry([tip]);
        self.at_mut(to).objects.extend(objects);
    }

    fn fetch(&mut self, at: Place, directory: &Path, args: &[&str]) -> Answer {
        let args = Args::parse(
            args,
            &[
                "--porcelain",
                "--verbose",
                "--no-write-fetch-head",
                "--no-tags",
                // No repository here has a tag to bring.
                "--tags",
                "--no-prune-tags",
                "--no-prune",
                "--prune",
                "--all",
            ],
            &[],
        );
        let source = args.words.first().copied().unwrap_or("origin");
        let bundle = absolute(directory, source);
        let offered = if bundle.is_present_file() {
            self.bundle_heads(&bundle)?
        } else {
            let remote = self.remote_at(at, source, false)?;
            let mut offered = self.at(remote).refs.clone();
            offered.extend(self.head_commit(remote).map(|commit| ("HEAD".to_string(), commit)));
            offered
        };
        let everything = format!("+{HEADS}*:refs/remotes/{source}/*");
        let mut specs = args.words.get(1..).unwrap_or_default().to_vec();
        let tracked = self.at(at).config.contains_key(&format!("remote.{source}.url"));
        if specs.is_empty() {
            specs.push(if tracked { &everything } else { "HEAD" });
        }
        let mut updates: Vec<(String, String, bool)> = Vec::new();
        let mut fetched = None;
        for spec in specs {
            let forced = spec.starts_with('+');
            let (from, to) = match spec.trim_start_matches('+').split_once(':') {
                Some((from, to)) => (from, Some(to)),
                None => (spec, None),
            };
            if let Some(prefix) = from.strip_suffix('*') {
                let to = to.unwrap().strip_suffix('*').unwrap();
                for (name, commit) in &offered {
                    if let Some(rest) = name.strip_prefix(prefix) {
                        fetched.get_or_insert_with(|| commit.clone());
                        updates.push((format!("{to}{rest}"), commit.clone(), forced));
                    }
                }
                if args.has("--prune") {
                    let gone = |name: &String| {
                        name.strip_prefix(to)
                            .is_some_and(|rest| !offered.contains_key(&format!("{prefix}{rest}")))
                    };
                    self.at_mut(at).refs.retain(|name, _| !gone(name));
                }
                continue;
            }
            let found = ["", "refs/", "refs/tags/", HEADS]
                .iter()
                .map(|prefix| format!("{prefix}{from}"))
                .find(|name| offered.contains_key(name));
            let Some(name) = found else {
                return fatal(format!("couldn't find remote ref {from}"));
            };
            let commit = offered[&name].clone();
            fetched.get_or_insert_with(|| commit.clone());
            if let Some(to) = to {
                let to = if to.starts_with("refs/") {
                    to.into()
                } else {
                    format!("{HEADS}{to}")
                };
                updates.push((to, commit, forced));
            } else if let Some(branch) = name.strip_prefix(HEADS)
                && tracked
            {
                updates.push((format!("refs/remotes/{source}/{branch}"), commit, true));
            }
        }
        if let Some(commit) = &fetched {
            self.send(commit, at);
            if !args.has("--no-write-fetch-head") {
                self.at_mut(at).fetch_head.clone_from(&fetched);
            }
        }
        let mut report = String::new();
        let mut rejected = false;
        for (name, commit, forced) in updates {
            self.send(&commit, at);
            let old = self.at(at).refs.get(&name).cloned();
            let mark = match &old {
                None => '*',
                Some(old) if *old == commit => '=',
                Some(old) if self.descends(&commit, old) => ' ',
                Some(_) if forced => '+',
                Some(_) => '!',
            };
            rejected |= mark == '!';
            if !matches!(mark, '=' | '!') {
                self.at_mut(at).set_ref(&name, Some(&commit));
            }
            if args.has("--porcelain") && (mark != '=' || args.has("--verbose")) {
                let old = old.unwrap_or_else(|| "0".repeat(40));
                writeln!(report, "{mark} {old} {commit} {name}").unwrap();
            }
        }
        if rejected {
            return refused("! [rejected] (non-fast-forward)");
        }
        Ok(report)
    }

    fn pull(&mut self, at: Place, directory: &Path, args: &[&str], now: i64) -> Answer {
        let args = Args::parse(args, &["--ff-only"], &[]);
        assert!(args.has("--ff-only"), "MemoryGit models only fast-forward pulls");
        let mut fetch = vec!["fetch"];
        fetch.extend(&args.words);
        self.fetch(at, directory, &fetch)?;
        let mut upstream = "FETCH_HEAD".to_string();
        if args.words.len() < 2 {
            let Head::Branch(name) = self.head(at).clone() else {
                return fatal("You are not currently on a branch.");
            };
            upstream = name.replace(HEADS, TRACKING);
        }
        let told = self.merge(at, &["merge", "--ff-only", &upstream], now)?;
        Ok(args.unless_quiet(&told))
    }

    fn push(&mut self, at: Place, args: &[&str]) -> Answer {
        let args = Args::parse(
            args,
            &[
                "--no-verify",
                "-u",
                "--set-upstream",
                "--force",
                "-f",
                "--delete",
            ],
            &["--force-with-lease"],
        );
        let source = args.words.first().copied().unwrap_or("origin");
        let remote = self.remote_at(at, source, true)?;
        let mut specs = args.words.get(1..).unwrap_or_default().to_vec();
        let current;
        if specs.is_empty() {
            let Head::Branch(name) = self.head(at) else {
                return fatal("You are not currently on a branch.");
            };
            current = name.clone();
            specs.push(&current);
        }
        for spec in specs {
            let spec = if args.has("--delete") {
                format!(":{spec}")
            } else {
                spec.to_string()
            };
            let force = args.has("--force") || args.has("-f") || spec.starts_with('+');
            let spec = spec.trim_start_matches('+');
            let (from, to) = spec.split_once(':').unwrap_or((spec, spec));
            let commit = if from.is_empty() {
                None
            } else {
                Some(self.commit_named(at, from)?)
            };
            let to = if to == "HEAD" {
                let Head::Branch(name) = self.head(at) else {
                    return fatal("HEAD is not a branch");
                };
                name.clone()
            } else if to.starts_with("refs/") {
                to.to_string()
            } else if self.at(at).refs.contains_key(&format!("refs/tags/{to}")) {
                format!("refs/tags/{to}")
            } else {
                format!("{HEADS}{to}")
            };
            self.update_remote(remote, &to, commit.as_ref(), &args, force)?;
            let ours = self.at_mut(at);
            if let Some(branch) = to.strip_prefix(HEADS)
                && ours.config.contains_key(&format!("remote.{source}.url"))
            {
                let tracking = format!("refs/remotes/{source}/{branch}");
                ours.set_ref(&tracking, commit.as_deref());
                if args.has("-u") || args.has("--set-upstream") {
                    track(ours, branch);
                }
            }
        }
        Ok(String::new())
    }

    fn update_remote(
        &mut self,
        remote: Place,
        name: &str,
        commit: Option<&String>,
        args: &Args<'_>,
        force: bool,
    ) -> Answer<()> {
        let rejected =
            |why: &str| refused(format!(" ! [rejected] {name} ({why})\nerror: failed to push"));
        let theirs = self.at(remote);
        let old = theirs.refs.get(name);
        let lease = args
            .value("--force-with-lease")
            .map(|lease| lease.split_once(':').expect("MemoryGit models only explicit leases"));
        if let Some((_, expected)) = lease.filter(|(leased, _)| *leased == name)
            && old.map_or_default(String::as_str) != expected
        {
            return rejected("stale info");
        }
        let denied = |setting: &str| theirs.config.get(setting).is_some_and(|v| v == "true");
        match (commit, old) {
            (None, None) => {
                return refused(format!(
                    "error: unable to delete '{name}': remote ref does not exist"
                ));
            }
            (None, Some(_)) if denied("receive.denyDeletes") => {
                return refused(format!(" ! [remote rejected] {name} (deletion prohibited)"));
            }
            (Some(new), Some(old)) if !force && lease.is_none() && !self.descends(new, old) => {
                return rejected("non-fast-forward");
            }
            _ => {}
        }
        if self.checked_out(remote, name).is_some() && old != commit {
            return refused(format!(
                " ! [remote rejected] {name} (branch is currently checked out)"
            ));
        }
        if let Some(commit) = commit {
            self.send(commit, remote);
        }
        self.at_mut(remote).set_ref(name, commit.map(String::as_str));
        Ok(())
    }

    // --- bundles ---

    fn bundle(&mut self, at: Place, directory: &Path, args: &[&str]) -> Answer {
        let path = absolute(directory, args[2]);
        // `git bundle` itself reports a file it cannot read with exit code 1.
        let heads_in = |store: &Self| {
            store.bundle_heads(&path).map_err(|Failure(_, message)| Failure(1, message))
        };
        match args[1] {
            "verify" => {
                let heads = heads_in(self)?;
                let contains = match heads.len() {
                    1 => "The bundle contains this ref:".to_string(),
                    count => format!("The bundle contains these {count} refs:"),
                };
                let listed =
                    listed(heads.iter().map(|(name, commit)| format!("{commit} {name}")), '\n');
                // `create` records every commit, never a range, so no bundle
                // here has a prerequisite.
                Ok(format!(
                    "{contains}\n{listed}The bundle records a complete history.\n\
                     The bundle uses this hash algorithm: sha1\n"
                ))
            }
            "list-heads" => {
                let heads = heads_in(self)?;
                Ok(listed(heads.iter().map(|(name, commit)| format!("{commit} {name}")), '\n'))
            }
            "create" => {
                let mut text = "# memory git bundle\n".to_string();
                for name in &args[3..] {
                    let commit = self.commit_named(at, name)?;
                    let full = self.full_ref(at, name).unwrap_or_else(|| (*name).to_string());
                    writeln!(text, "{commit} {full}").unwrap();
                }
                files::write(path, text).unwrap();
                Ok(String::new())
            }
            other => panic!("MemoryGit does not model `git bundle {other}`"),
        }
    }

    fn bundle_heads(&self, path: &Path) -> Answer<BTreeMap<String, String>> {
        let text = files::read_to_string(path).unwrap_or_default();
        let Some(heads) = text.strip_prefix("# memory git bundle\n") else {
            return fatal(format!("could not open '{}'", path.display()));
        };
        Ok(heads
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(commit, _)| self.commits.contains_key(*commit))
            .map(|(commit, name)| (name.to_string(), commit.to_string()))
            .collect())
    }
}

/// Record that a local branch follows origin's of the same name.
fn track(repository: &mut Repository, branch: &str) {
    repository
        .config
        .insert(format!("branch.{branch}.remote"), "origin".to_string());
    repository
        .config
        .insert(format!("branch.{branch}.merge"), format!("{HEADS}{branch}"));
}

/// How a file changed: added, deleted, modified, or (a space) not at all.
fn letter(from: Option<&Vec<u8>>, to: Option<&Vec<u8>>) -> char {
    match (from, to) {
        (None, Some(_)) => 'A',
        (Some(_), None) => 'D',
        (from, to) if from != to => 'M',
        _ => ' ',
    }
}

/// A patch that replaces the whole file: every line removed, then added.
fn patch_text(path: &str, from: Option<&Vec<u8>>, to: Option<&Vec<u8>>) -> String {
    let lines = |side: Option<&Vec<u8>>, mark: char| {
        String::from_utf8_lossy(side.map_or(&[][..], |c| c))
            .lines()
            .fold(String::new(), |text, line| text + &format!("{mark}{line}\n"))
    };
    let (old, new) = (lines(from, '-'), lines(to, '+'));
    format!(
        "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,{} +1,{} @@\n{old}{new}",
        old.lines().count(),
        new.lines().count()
    )
}
