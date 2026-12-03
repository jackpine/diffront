use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::diff::Diff;

/// A diff the user can pick without typing its arguments.
#[derive(Clone)]
pub struct BaseOption {
    pub label: String,
    pub args: Vec<String>,
}

impl BaseOption {
    fn new(label: impl Into<String>, args: &[&str]) -> Self {
        Self {
            label: label.into(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
        }
    }

    fn since_branch(label: impl Into<String>, branch: &str) -> Self {
        Self::new(label, &["--merge-base", branch])
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Commit {
    pub sha: String,
    pub short: String,
    pub subject: String,
    pub author: String,
    pub when: String,
    /// False for a commit kept only because it has comments after leaving the range.
    pub in_range: bool,
}

/// An entry in the commit list.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PushMode {
    FastForward,
    ForceWithLease,
}

#[derive(Debug, PartialEq)]
pub enum Push {
    Pushed,
    /// The remote branch has commits that aren't in HEAD, e.g. after a rebase.
    Diverged,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Revision {
    Commit(Commit),
    Staged,
    Unstaged,
}

/// Identifies a `Revision` across reloads of the commit list.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RevisionKey {
    Commit(String),
    Staged,
    Unstaged,
}

impl Revision {
    pub fn key(&self) -> RevisionKey {
        match self {
            Self::Commit(commit) => RevisionKey::Commit(commit.sha.clone()),
            Self::Staged => RevisionKey::Staged,
            Self::Unstaged => RevisionKey::Unstaged,
        }
    }

    pub fn subject(&self) -> &str {
        match self {
            Self::Commit(commit) => &commit.subject,
            Self::Staged => "Staged changes",
            Self::Unstaged => "Unstaged changes",
        }
    }

    /// A short tag: the abbreviated sha, or which uncommitted changes.
    pub fn label(&self) -> &str {
        match self {
            Self::Commit(commit) => &commit.short,
            Self::Staged => "staged",
            Self::Unstaged => "unstaged",
        }
    }

    /// Names this revision's diff in exported comments.
    pub fn source(&self) -> String {
        match self {
            Self::Commit(commit) => format!("commit {} ({})", commit.short, commit.subject),
            Self::Staged => "git diff --cached".to_string(),
            Self::Unstaged => "git diff + untracked files".to_string(),
        }
    }
}

/// The git repository containing the current directory.
#[derive(Clone)]
pub struct Repo {
    root: PathBuf,
    working_dir: PathBuf,
}

impl Repo {
    pub fn discover() -> Result<Self, String> {
        let root = Self::run(
            Command::new("git").args(["rev-parse", "--show-toplevel"]),
            &[0],
        )?;
        let working_dir = std::env::current_dir()
            .map_err(|err| format!("failed to read the current directory: {err}"))?;
        Ok(Self {
            root: PathBuf::from(root.trim_end()),
            working_dir,
        })
    }

    #[cfg(test)]
    pub fn at(path: &std::path::Path) -> Self {
        Self {
            root: path.to_path_buf(),
            working_dir: path.to_path_buf(),
        }
    }

    /// Names the diff that `patch` produces for these arguments.
    pub fn describe(args: &[String]) -> String {
        if args.is_empty() {
            "git diff HEAD + untracked files".to_string()
        } else {
            format!("git diff {}", args.join(" "))
        }
    }

    pub fn name(&self) -> String {
        self.root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.root.display().to_string())
    }

    /// Commits under `args`, then whichever uncommitted changes the diff includes.
    pub fn revisions(&self, args: &[String]) -> Result<Vec<Revision>, String> {
        let mut revisions: Vec<Revision> = self
            .commits(args)?
            .into_iter()
            .map(Revision::Commit)
            .collect();
        revisions.extend(self.uncommitted(args)?);
        Ok(revisions)
    }

    /// Commits being reviewed under `args`, or recent history if that range is empty.
    fn commits(&self, args: &[String]) -> Result<Vec<Commit>, String> {
        const RECENT: &str = "HEAD";
        let revisions = Self::revision_args(args);
        let range = match revisions.as_slice() {
            [] => self
                .default_branch()
                .map(|branch| format!("{branch}..HEAD")),
            [range] if range.contains("..") => Some(range.replace("...", "..")),
            [base] => Some(format!("{base}..HEAD")),
            [from, to, ..] => Some(format!("{from}..{to}")),
        };
        let commits = match range {
            Some(range) => self.log(&range)?,
            None => Vec::new(),
        };
        if commits.is_empty() && revisions.is_empty() {
            self.log(RECENT)
        } else {
            Ok(commits)
        }
    }

    /// Staged and unstaged changes, when non-empty and compared against by `args`.
    fn uncommitted(&self, args: &[String]) -> Result<Vec<Revision>, String> {
        let against_worktree = match Self::revision_args(args).as_slice() {
            [] => true,
            [base] => !base.contains(".."),
            _ => false,
        };
        if !against_worktree {
            return Ok(Vec::new());
        }
        let cached = args
            .iter()
            .any(|arg| arg == "--cached" || arg == "--staged");
        let mut revisions = Vec::new();
        if self.differs(&["--cached"])? {
            revisions.push(Revision::Staged);
        }
        if !cached && (self.differs(&[])? || !self.untracked_files()?.is_empty()) {
            revisions.push(Revision::Unstaged);
        }
        Ok(revisions)
    }

    fn differs(&self, args: &[&str]) -> Result<bool, String> {
        let output = Command::new("git")
            .current_dir(&self.root)
            .args(["diff", "--quiet"])
            .args(args)
            .output()
            .map_err(|err| format!("failed to run git: {err}"))?;
        match output.status.code() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(String::from_utf8_lossy(&output.stderr).trim().to_string()),
        }
    }

    fn revision_args(args: &[String]) -> Vec<&str> {
        args.iter()
            .take_while(|arg| *arg != "--")
            .filter(|arg| !arg.starts_with('-'))
            .map(String::as_str)
            .collect()
    }

    fn log(&self, range: &str) -> Result<Vec<Commit>, String> {
        let log = Self::run(
            Command::new("git").current_dir(&self.root).args([
                "log",
                "--no-color",
                "--max-count=200",
                "--reverse",
                "--format=%H%x00%h%x00%s%x00%an%x00%ar",
                range,
            ]),
            &[0],
        )?;
        Ok(log.lines().filter_map(Self::parse_log_line).collect())
    }

    fn parse_log_line(line: &str) -> Option<Commit> {
        let mut fields = line.split('\0').map(str::to_string);
        Some(Commit {
            sha: fields.next()?,
            short: fields.next()?,
            subject: fields.next()?,
            author: fields.next()?,
            when: fields.next()?,
            in_range: true,
        })
    }

    pub fn revision_diff(&self, key: &RevisionKey) -> Result<Diff, String> {
        self.parse(&self.revision_patch(key)?)
    }

    fn revision_patch(&self, key: &RevisionKey) -> Result<String, String> {
        match key {
            RevisionKey::Commit(sha) => self.commit_patch(sha),
            RevisionKey::Staged => Self::run(
                Self::diff_command().current_dir(&self.root).arg("--cached"),
                &[0],
            ),
            RevisionKey::Unstaged => Ok(Self::run(
                Self::diff_command().current_dir(&self.root),
                &[0],
            )? + &self.untracked_patch()?),
        }
    }

    /// Unified diff of one commit, against its first parent.
    fn commit_patch(&self, sha: &str) -> Result<String, String> {
        Self::run(
            Command::new("git").current_dir(&self.root).args([
                "-c",
                "core.quotepath=off",
                "show",
                "--format=",
                "--patch",
                "--first-parent",
                "--no-color",
                "--no-ext-diff",
                "--full-index",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                sha,
            ]),
            &[0],
        )
    }

    pub fn blob_lines(&self, blob: &str) -> Result<Vec<String>, String> {
        let content = Self::run(
            Command::new("git")
                .current_dir(&self.root)
                .args(["cat-file", "blob", blob]),
            &[0],
        )?;
        Ok(content.lines().map(str::to_string).collect())
    }

    /// Common review bases, with the default branch first.
    pub fn base_options(&self) -> Vec<BaseOption> {
        const MAX_RECENT_BRANCHES: usize = 5;
        let default_branch = self.default_branch();
        let current_branch = self.git_output(&["symbolic-ref", "--quiet", "--short", "HEAD"]);
        let mut options = Vec::new();
        if let Some(branch) = &default_branch {
            options.push(BaseOption::since_branch(
                format!("{branch} (default branch)"),
                branch,
            ));
        }
        options.push(BaseOption::new("Uncommitted changes", &[]));
        options.push(BaseOption::new("Staged changes", &["--cached"]));
        if self.ref_exists("HEAD~1") {
            options.push(BaseOption::new("Last commit", &["HEAD~1", "HEAD"]));
        }
        let recent = self
            .git_output(&[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(refname:short)",
                "refs/heads",
            ])
            .unwrap_or_default();
        let default_name = default_branch
            .as_deref()
            .map(|branch| branch.strip_prefix("origin/").unwrap_or(branch));
        options.extend(
            recent
                .lines()
                .filter(|branch| Some(*branch) != current_branch.as_deref())
                .filter(|branch| Some(*branch) != default_name)
                .take(MAX_RECENT_BRANCHES)
                .map(|branch| BaseOption::since_branch(branch, branch)),
        );
        options
    }

    fn default_branch(&self) -> Option<String> {
        self.git_output(&[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ])
        .or_else(|| {
            let configured = self.git_output(&["config", "init.defaultBranch"]);
            configured
                .into_iter()
                .chain(["main".to_string(), "master".to_string()])
                .find(|branch| self.ref_exists(&format!("refs/heads/{branch}")))
        })
    }

    fn ref_exists(&self, reference: &str) -> bool {
        self.git_output(&["rev-parse", "--verify", "--quiet", reference])
            .is_some()
    }

    fn git_output(&self, args: &[&str]) -> Option<String> {
        let output =
            Self::run(Command::new("git").current_dir(&self.root).args(args), &[0]).ok()?;
        let output = output.trim_end();
        (!output.is_empty()).then(|| output.to_string())
    }

    /// The diff for `git diff <args>`, or all uncommitted work when `args` is empty.
    /// Hashes the patch behind `diff(args)`, to notice when it changes.
    pub fn diff_fingerprint(&self, args: &[String]) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.patch(args).hash(&mut hasher);
        hasher.finish()
    }

    /// Hashes the commit list under `args` and its uncommitted diffs, to notice when they change.
    pub fn revisions_fingerprint(&self, args: &[String]) -> u64 {
        let mut hasher = DefaultHasher::new();
        let keys = self
            .revisions(args)
            .map(|revisions| revisions.iter().map(Revision::key).collect::<Vec<_>>());
        keys.hash(&mut hasher);
        let uncommitted = keys
            .iter()
            .flatten()
            .filter(|key| !matches!(key, RevisionKey::Commit(_)));
        for key in uncommitted {
            self.revision_patch(key).hash(&mut hasher);
        }
        hasher.finish()
    }

    pub fn diff(&self, args: &[String]) -> Result<Diff, String> {
        self.parse(&self.patch(args)?)
    }

    /// Parses `patch`, noting where files continue past their last hunk.
    fn parse(&self, patch: &str) -> Result<Diff, String> {
        let mut diff = Diff::parse(patch);
        let (files, blobs): (Vec<usize>, Vec<&str>) = diff.tail_candidates().into_iter().unzip();
        let old_lens = self.blob_line_counts(&blobs)?;
        diff.add_tails(files.into_iter().zip(old_lens));
        Ok(diff)
    }

    /// Counts each blob's lines in one `git cat-file`, the way a diff numbers them.
    fn blob_line_counts(&self, blobs: &[&str]) -> Result<Vec<u32>, String> {
        if blobs.is_empty() {
            return Ok(Vec::new());
        }
        let failed = |err: std::io::Error| format!("failed to run git: {err}");
        let mut child = Command::new("git")
            .current_dir(&self.root)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(failed)?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let request: String = blobs.iter().map(|blob| format!("{blob}\n")).collect();
        // Written from another thread, so a full stdout pipe can't stall both sides.
        let writer = std::thread::spawn(move || stdin.write_all(request.as_bytes()));
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let mut counts = Vec::with_capacity(blobs.len());
        let mut header = String::new();
        let mut content = Vec::new();
        for _ in blobs {
            header.clear();
            stdout.read_line(&mut header).map_err(failed)?;
            let Some(size) = header
                .trim_end()
                .rsplit_once(' ')
                .and_then(|(_, size)| size.parse::<u64>().ok())
            else {
                counts.push(0);
                continue;
            };
            content.clear();
            (&mut stdout)
                .take(size + 1)
                .read_to_end(&mut content)
                .map_err(failed)?;
            content.pop();
            let newlines = content.iter().filter(|byte| **byte == b'\n').count();
            let unterminated = content.last().is_some_and(|byte| *byte != b'\n');
            counts.push((newlines + usize::from(unterminated)) as u32);
        }
        writer
            .join()
            .expect("writer thread panicked")
            .map_err(failed)?;
        child.wait().map_err(failed)?;
        Ok(counts)
    }

    fn patch(&self, args: &[String]) -> Result<String, String> {
        if args.is_empty() {
            self.uncommitted_patch()
        } else {
            Self::run(
                Self::diff_command()
                    .current_dir(&self.working_dir)
                    .args(args),
                &[0],
            )
        }
    }

    fn uncommitted_patch(&self) -> Result<String, String> {
        let base = self.base_tree()?;
        let patch = Self::run(Self::diff_command().current_dir(&self.root).arg(base), &[0])?;
        Ok(patch + &self.untracked_patch()?)
    }

    fn untracked_patch(&self) -> Result<String, String> {
        let mut patch = String::new();
        for path in self.untracked_files()? {
            // `--no-index` exits 1 when the files differ.
            patch += &Self::run(
                Self::diff_command().current_dir(&self.root).args([
                    "--no-index",
                    "--",
                    "/dev/null",
                    &path,
                ]),
                &[0, 1],
            )?;
        }
        Ok(patch)
    }

    fn base_tree(&self) -> Result<String, String> {
        let has_commits = Command::new("git")
            .current_dir(&self.root)
            .args(["rev-parse", "--verify", "--quiet", "HEAD"])
            .output()
            .map_err(|err| format!("failed to run git: {err}"))?
            .status
            .success();
        if has_commits {
            return Ok("HEAD".to_string());
        }
        let empty_tree = Self::run(
            Command::new("git").current_dir(&self.root).args([
                "hash-object",
                "-t",
                "tree",
                "/dev/null",
            ]),
            &[0],
        )?;
        Ok(empty_tree.trim_end().to_string())
    }

    fn untracked_files(&self) -> Result<Vec<String>, String> {
        let listing = Self::run(
            Command::new("git").current_dir(&self.root).args([
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
            ]),
            &[0],
        )?;
        // A trailing slash marks a nested repository, which has no diffable content.
        Ok(listing
            .split('\0')
            .filter(|path| !path.is_empty() && !path.ends_with('/'))
            .map(str::to_string)
            .collect())
    }

    /// A `git diff` whose output format doesn't depend on the user's git config.
    fn diff_command() -> Command {
        let mut command = Command::new("git");
        command.args([
            "-c",
            "core.quotepath=off",
            "diff",
            "--patch",
            "--no-color",
            "--no-ext-diff",
            "--full-index",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ]);
        command
    }

    /// Pushes the current branch to origin, reporting a rejected non-fast-forward push as `Diverged`.
    pub fn push(&self, mode: PushMode) -> Result<Push, String> {
        let mut command = Command::new("git");
        command
            .current_dir(&self.root)
            .args(["push", "--set-upstream"]);
        if mode == PushMode::ForceWithLease {
            command.arg("--force-with-lease");
        }
        command.args(["origin", "HEAD"]);
        match Self::run(&mut command, &[0]) {
            Ok(_) => Ok(Push::Pushed),
            Err(err) if err.contains("(non-fast-forward)") => Ok(Push::Diverged),
            Err(err) => Err(err),
        }
    }

    /// Opens the current branch's pull request in the browser, starting a new one if none exists.
    pub fn open_pull_request(&self) -> Result<(), String> {
        let gh =
            |args: &[&str]| Self::run(Command::new("gh").current_dir(&self.root).args(args), &[0]);
        match gh(&["pr", "view", "--web"]) {
            Err(err) if err.contains("no pull requests found") => {
                gh(&["pr", "create", "--web"]).map(|_| ())
            }
            result => result.map(|_| ()),
        }
    }

    fn run(command: &mut Command, ok_codes: &[i32]) -> Result<String, String> {
        let output = command.output().map_err(|err| {
            format!(
                "failed to run {}: {err}",
                command.get_program().to_string_lossy()
            )
        })?;
        if output
            .status
            .code()
            .is_some_and(|code| ok_codes.contains(&code))
        {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::Row;

    struct TestRepo(PathBuf);

    impl TestRepo {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("diffront-git-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            let repo = Self(path);
            repo.git(&["init", "-q", "-b", "main"]);
            repo.commit("first");
            repo
        }

        fn git(&self, args: &[&str]) {
            let status = Command::new("git")
                .current_dir(&self.0)
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        }

        fn commit(&self, message: &str) {
            self.git(&["commit", "-q", "--allow-empty", "-m", message]);
        }

        fn subjects(&self, args: &[&str]) -> Vec<String> {
            let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            Repo::at(&self.0)
                .commits(&args)
                .unwrap()
                .into_iter()
                .map(|commit| commit.subject)
                .collect()
        }

        fn labels(&self) -> Vec<String> {
            Repo::at(&self.0)
                .base_options()
                .into_iter()
                .map(|option| option.label)
                .collect()
        }
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn default_branch_comes_first_and_current_branch_is_skipped() {
        let repo = TestRepo::new("options");
        repo.git(&["branch", "other"]);
        repo.git(&["checkout", "-q", "-b", "feature"]);
        repo.commit("second");
        assert_eq!(
            repo.labels(),
            vec![
                "main (default branch)",
                "Uncommitted changes",
                "Staged changes",
                "Last commit",
                "other",
            ]
        );
    }

    #[test]
    fn origin_head_decides_the_default_branch() {
        let repo = TestRepo::new("origin");
        repo.git(&["update-ref", "refs/remotes/origin/develop", "HEAD"]);
        repo.git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/develop",
        ]);
        assert_eq!(repo.labels()[0], "origin/develop (default branch)");
    }

    #[test]
    fn diverged_push_needs_force_with_lease() {
        let remote = TestRepo::new("push-remote");
        remote.git(&["checkout", "-q", "--detach"]);
        let repo = TestRepo::new("push");
        repo.git(&["remote", "add", "origin", remote.0.to_str().unwrap()]);
        repo.git(&["fetch", "-q", "origin"]);
        repo.git(&["reset", "-q", "--hard", "origin/main"]);
        repo.commit("second");
        let push = |mode| Repo::at(&repo.0).push(mode);
        assert_eq!(push(PushMode::FastForward), Ok(Push::Pushed));

        repo.git(&["commit", "-q", "--amend", "--allow-empty", "-m", "amended"]);
        assert_eq!(push(PushMode::FastForward), Ok(Push::Diverged));
        assert_eq!(push(PushMode::ForceWithLease), Ok(Push::Pushed));
    }

    #[test]
    fn single_commit_repo_has_no_last_commit_option() {
        let repo = TestRepo::new("single");
        assert!(!repo.labels().contains(&"Last commit".to_string()));
    }

    #[test]
    fn commit_range_follows_the_diff_arguments() {
        let repo = TestRepo::new("range");
        repo.git(&["checkout", "-q", "-b", "feature"]);
        repo.commit("second");
        repo.commit("third");
        assert_eq!(repo.subjects(&[]), vec!["second", "third"]);
        assert_eq!(
            repo.subjects(&["--merge-base", "main"]),
            vec!["second", "third"]
        );
        assert_eq!(repo.subjects(&["main...HEAD"]), vec!["second", "third"]);
        assert_eq!(repo.subjects(&["HEAD~1"]), vec!["third"]);
        assert_eq!(repo.subjects(&["HEAD~2", "HEAD~1"]), vec!["second"]);
        assert_eq!(repo.subjects(&["HEAD~1", "--", "src"]), vec!["third"]);
    }

    #[test]
    fn default_branch_with_nothing_ahead_shows_recent_history() {
        let repo = TestRepo::new("recent");
        repo.commit("second");
        assert_eq!(repo.subjects(&[]), vec!["first", "second"]);
    }

    fn labels_of(repo: &TestRepo, args: &[&str]) -> Vec<String> {
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        Repo::at(&repo.0)
            .revisions(&args)
            .unwrap()
            .iter()
            .map(|revision| revision.label().to_string())
            .filter(|label| *label == "staged" || *label == "unstaged")
            .collect()
    }

    #[test]
    fn uncommitted_entries_appear_when_the_diff_includes_them() {
        let repo = TestRepo::new("uncommitted");
        assert!(labels_of(&repo, &[]).is_empty());

        std::fs::write(repo.0.join("staged.txt"), "s\n").unwrap();
        repo.git(&["add", "staged.txt"]);
        assert_eq!(labels_of(&repo, &[]), vec!["staged"]);

        std::fs::write(repo.0.join("untracked.txt"), "u\n").unwrap();
        assert_eq!(labels_of(&repo, &[]), vec!["staged", "unstaged"]);
        assert_eq!(labels_of(&repo, &["main"]), vec!["staged", "unstaged"]);
        assert_eq!(labels_of(&repo, &["--cached"]), vec!["staged"]);
        assert!(labels_of(&repo, &["main..HEAD"]).is_empty());

        let root = Repo::at(&repo.0);
        let staged = root.revision_patch(&RevisionKey::Staged).unwrap();
        let unstaged = root.revision_patch(&RevisionKey::Unstaged).unwrap();
        assert!(staged.contains("+s") && !staged.contains("+u"));
        assert!(unstaged.contains("+u") && !unstaged.contains("+s"));
    }

    #[test]
    fn diffs_end_with_a_tail_where_the_old_file_continues() {
        let repo = TestRepo::new("tail");
        let old: String = (1..=10).map(|n| format!("{n}\n")).collect();
        std::fs::write(repo.0.join("long.txt"), &old).unwrap();
        std::fs::write(repo.0.join("short.txt"), "a\nb").unwrap();
        repo.git(&["add", "-A"]);
        repo.commit("files");
        std::fs::write(repo.0.join("long.txt"), old.replacen("2\n", "two\n", 1)).unwrap();
        std::fs::write(repo.0.join("short.txt"), "a\nc").unwrap();

        let diff = Repo::at(&repo.0).diff(&["HEAD".to_string()]).unwrap();
        let tails: Vec<&Row> = diff
            .rows
            .iter()
            .filter(|row| matches!(row, Row::Tail { .. }))
            .collect();
        assert_eq!(
            tails,
            [&Row::Tail {
                file: 0,
                old_len: 10
            }]
        );
    }

    #[test]
    fn root_commit_has_a_patch() {
        let repo = TestRepo::new("root");
        std::fs::write(repo.0.join("a.txt"), "one\n").unwrap();
        repo.git(&["add", "-A"]);
        repo.commit("add file");
        let root = Repo::at(&repo.0);
        let sha = root.commits(&[]).unwrap().pop().unwrap().sha;
        assert!(root.commit_patch(&sha).unwrap().contains("+one"));
    }
}
