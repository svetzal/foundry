//! Command-line parsing for [`MemoryGit`](super::MemoryGit).

use std::collections::BTreeMap;

/// One Git command's options, positional words, and paths after `--`.
pub(super) struct Args<'a> {
    options: BTreeMap<&'a str, &'a str>,
    pub(super) words: Vec<&'a str>,
    pub(super) paths: Vec<&'a str>,
}

impl<'a> Args<'a> {
    /// Parse `args`, where each of `flags` stands alone and each of `valued`
    /// takes a value, as `--name=value` or as the next argument.
    ///
    /// Panics on an option that is in neither list: the caller does not model it.
    pub(super) fn parse(args: &[&'a str], flags: &[&str], valued: &[&str]) -> Self {
        let mut parsed = Self {
            options: BTreeMap::new(),
            words: Vec::new(),
            paths: Vec::new(),
        };
        let mut rest = args[1..].iter().copied();
        while let Some(arg) = rest.next() {
            if arg == "--" {
                parsed.paths = rest.collect();
                break;
            }
            let (name, inline) = match arg.split_once('=') {
                Some((name, value)) if name.starts_with("--") => (name, Some(value)),
                _ => (arg, None),
            };
            if !arg.starts_with('-') {
                parsed.words.push(arg);
            } else if valued.contains(&name) {
                let value = inline.or_else(|| rest.next()).expect("the option takes a value");
                parsed.options.insert(name, value);
            } else if flags.contains(&arg) || matches!(arg, "-q" | "--quiet" | "--end-of-options") {
                parsed.options.insert(arg, "");
            } else {
                panic!("MemoryGit does not model `git {}`: {arg}", args.join(" "));
            }
        }
        parsed
    }

    pub(super) fn has(&self, flag: &str) -> bool {
        self.options.contains_key(flag)
    }

    pub(super) fn value(&self, name: &str) -> Option<&'a str> {
        self.options.get(name).copied()
    }

    /// `text`, or nothing when the command was asked to be quiet.
    pub(super) fn unless_quiet(&self, text: &str) -> String {
        let quiet = ["-q", "--quiet", "-qm", "-qam"].iter().any(|flag| self.has(flag));
        if quiet {
            String::new()
        } else {
            text.to_string()
        }
    }

    /// Whether `path` is one the command was limited to, or it had no limit.
    pub(super) fn selects(&self, path: &str) -> bool {
        self.paths.is_empty() || self.paths.iter().any(|within| super::below(path, within))
    }
}
