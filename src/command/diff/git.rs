use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

use spinoff::{spinners, Color, Spinner};

use super::types::{compact_commit_id, is_binary_content, DiffComparison, FileDiff, FileStatus};
use super::{DiffOptions, PrInfo};
use crate::commit_reference::CommitReference;
use crate::vcs::VcsBackend;

/// Max concurrent `gh api` requests when fetching PR file contents.
/// GitHub's documented secondary rate limit caps concurrent requests at 100
/// (shared across REST+GraphQL); 8 keeps us comfortably under that while
/// still giving a large speedup over serial fetching.
const PR_FETCH_CONCURRENCY: usize = 8;

pub fn get_current_branch(backend: &dyn VcsBackend) -> String {
    backend
        .get_current_branch()
        .ok()
        .flatten()
        .unwrap_or_else(|| "unknown".to_string())
}

struct DiffRevision {
    reference: String,
    label: String,
}

impl DiffRevision {
    fn at_commit(commit_id: String, backend: &dyn VcsBackend) -> Self {
        let short = compact_commit_id(&commit_id);
        // A location must remain usable even if several objects share a short ID.
        let label = if short != commit_id
            && backend.resolve_ref(&short).is_ok_and(|resolved| resolved == commit_id)
        {
            short
        } else {
            commit_id.clone()
        };
        Self { reference: commit_id, label }
    }

    fn resolve(reference: &str, backend: &dyn VcsBackend) -> Self {
        match backend.resolve_ref(reference) {
            Ok(commit_id) => Self::at_commit(commit_id, backend),
            Err(_) => Self {
                reference: reference.to_string(),
                label: reference.to_string(),
            },
        }
    }

    fn parent_of(commit: &Self, backend: &dyn VcsBackend) -> Self {
        match backend.get_parent_ref_or_empty(&commit.reference) {
            Ok(reference)
                if reference.is_empty()
                    || (backend.name() == "git"
                        && reference == "4b825dc642cb6eb9a060e54bf8d69288fbee4904") =>
            {
                Self {
                    reference: String::new(),
                    label: "empty tree".to_string(),
                }
            }
            Ok(reference) => Self::resolve(&reference, backend),
            Err(_) => Self {
                reference: String::new(),
                label: format!("parent of {}", commit.label),
            },
        }
    }
}

enum DiffRefs {
    WorkingTree {
        base: DiffRevision,
    },
    Single {
        base: DiffRevision,
        target: DiffRevision,
    },
    Range {
        base: DiffRevision,
        target: DiffRevision,
    },
    RangeToWorkingTree {
        base: DiffRevision,
        parent: DiffRevision,
    },
}

impl DiffRefs {
    fn single(commit_id: &str, backend: &dyn VcsBackend) -> Self {
        let target = DiffRevision::resolve(commit_id, backend);
        let base = DiffRevision::parent_of(&target, backend);
        Self::Single { base, target }
    }

    fn from_options(options: &DiffOptions, backend: &dyn VcsBackend) -> Self {
        match &options.reference {
            None => Self::WorkingTree {
                base: DiffRevision::resolve(backend.working_copy_parent_ref(), backend),
            },
            Some(CommitReference::Single(sha)) => Self::single(sha, backend),
            Some(CommitReference::Range { from, to }) => Self::Range {
                base: DiffRevision::resolve(from, backend),
                target: DiffRevision::resolve(to, backend),
            },
            Some(CommitReference::TripleDots { from, to }) => {
                let base = DiffRevision::resolve(from, backend);
                let target = DiffRevision::resolve(to, backend);
                let base = match backend.get_merge_base(&base.reference, &target.reference) {
                    Ok(commit_id) => DiffRevision::at_commit(commit_id, backend),
                    Err(e) => {
                        eprintln!(
                            "Warning: failed to find merge-base for {}...{}: {}. Using '{}' as base.",
                            from, to, e, from
                        );
                        base
                    }
                };
                Self::Range { base, target }
            }
            Some(CommitReference::RangeToWorkingTree { from }) => Self::RangeToWorkingTree {
                base: DiffRevision::resolve(from, backend),
                parent: DiffRevision::resolve(backend.working_copy_parent_ref(), backend),
            },
        }
    }

    fn base(&self) -> &DiffRevision {
        match self {
            Self::WorkingTree { base }
            | Self::Single { base, .. }
            | Self::Range { base, .. }
            | Self::RangeToWorkingTree { base, .. } => base,
        }
    }

    fn target(&self) -> Option<&DiffRevision> {
        match self {
            Self::Single { target, .. } | Self::Range { target, .. } => Some(target),
            Self::WorkingTree { .. } | Self::RangeToWorkingTree { .. } => None,
        }
    }

    fn comparison(&self) -> DiffComparison {
        DiffComparison {
            base: self.base().label.clone(),
            target: self
                .target()
                .map(|target| target.label.clone())
                .unwrap_or_else(|| "working tree".to_string()),
        }
    }

    fn changed_files(&self, backend: &dyn VcsBackend) -> Vec<String> {
        match self {
            Self::Single { target, .. } => backend
                .get_changed_files(&target.reference)
                .unwrap_or_default(),
            Self::Range { base, target } => backend
                .get_range_changed_files(&base.reference, &target.reference)
                .unwrap_or_default(),
            Self::WorkingTree { .. } => {
                backend.get_working_tree_changed_files().unwrap_or_default()
            }
            Self::RangeToWorkingTree { base, parent } => {
                let range_files = backend
                    .get_range_changed_files(&base.reference, &parent.reference)
                    .unwrap_or_default();
                let wt_files = backend.get_working_tree_changed_files().unwrap_or_default();
                let mut seen = std::collections::HashSet::new();
                range_files
                    .into_iter()
                    .chain(wt_files)
                    .filter(|file| seen.insert(file.clone()))
                    .collect()
            }
        }
    }
}

fn load_diffs(
    refs: DiffRefs,
    file_filter: &Option<Vec<String>>,
    backend: &dyn VcsBackend,
) -> (Vec<FileDiff>, DiffComparison) {
    let comparison = refs.comparison();
    let workdir = backend.workdir().unwrap_or(Path::new(""));
    let diffs = refs
        .changed_files(backend)
        .into_iter()
        .filter(|filename| {
            file_filter
                .as_ref()
                .map(|filter| filter.contains(filename))
                .unwrap_or(true)
        })
        .map(|filename| {
            let path = Path::new(&filename);
            let old_content = if refs.base().reference.is_empty() {
                String::new()
            } else {
                backend
                    .get_file_content_at_ref(&refs.base().reference, path)
                    .unwrap_or_default()
            };
            let new_content = match refs.target() {
                Some(target) => backend
                    .get_file_content_at_ref(&target.reference, path)
                    .unwrap_or_default(),
                None => fs::read_to_string(workdir.join(path)).unwrap_or_default(),
            };
            let status = if old_content.is_empty() && !new_content.is_empty() {
                FileStatus::Added
            } else if !old_content.is_empty() && new_content.is_empty() {
                FileStatus::Deleted
            } else {
                FileStatus::Modified
            };
            let is_binary =
                is_binary_content(&old_content) || is_binary_content(&new_content);
            FileDiff {
                filename,
                old_content,
                new_content,
                status,
                is_binary,
            }
        })
        .collect();
    (diffs, comparison)
}

pub fn load_file_diffs(
    options: &DiffOptions,
    backend: &dyn VcsBackend,
) -> (Vec<FileDiff>, DiffComparison) {
    load_diffs(DiffRefs::from_options(options, backend), &options.file, backend)
}

pub fn load_pr_file_diffs(pr_info: &PrInfo) -> Result<Vec<FileDiff>, String> {
    let repo_arg = format!("{}/{}", pr_info.repo_owner, pr_info.repo_name);

    let mut spinner = Spinner::new(
        spinners::Dots,
        format!(
            "Fetching file list for {}/{}#{}",
            pr_info.repo_owner, pr_info.repo_name, pr_info.number
        ),
        Color::Cyan,
    );

    // Get PR diff to find changed files
    let output = Command::new("gh")
        .args([
            "pr",
            "diff",
            &pr_info.number.to_string(),
            "--repo",
            &repo_arg,
        ])
        .output();

    let output = match output {
        Ok(o) => o,
        Err(e) => {
            let msg = format!("Failed to run gh pr diff: {}", e);
            spinner.fail(&msg);
            return Err(msg);
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = format!("gh pr diff failed: {}", stderr.trim());
        spinner.fail(&msg);
        return Err(msg);
    }

    let diff_output = String::from_utf8_lossy(&output.stdout);
    let changed_files = parse_changed_files_from_diff(&diff_output);
    let n = changed_files.len();

    if n == 0 {
        spinner.success("PR has no changed files");
        return Ok(Vec::new());
    }

    let base_repo = format!("{}/{}", pr_info.base_repo_owner, pr_info.repo_name);
    let head_repo = pr_info
        .head_repo_owner
        .as_ref()
        .map(|owner| {
            format!(
                "{}/{}",
                owner,
                pr_info.head_repo_name.as_deref().unwrap_or(&pr_info.repo_name)
            )
        })
        .unwrap_or_else(|| base_repo.clone());

    let contents = fetch_pr_file_contents_parallel(
        &changed_files,
        &base_repo,
        &pr_info.base_ref_oid,
        &head_repo,
        &pr_info.head_ref_oid,
        &mut spinner,
    );

    let file_diffs: Vec<FileDiff> = changed_files
        .into_iter()
        .zip(contents.into_iter())
        .map(|(filename, (old_content, new_content))| {
            let status = if old_content.is_empty() && !new_content.is_empty() {
                FileStatus::Added
            } else if !old_content.is_empty() && new_content.is_empty() {
                FileStatus::Deleted
            } else {
                FileStatus::Modified
            };

            let is_binary =
                is_binary_content(&old_content) || is_binary_content(&new_content);
            FileDiff {
                filename,
                old_content,
                new_content,
                status,
                is_binary,
            }
        })
        .collect();

    spinner.success(&format!("Fetched {} files", n));
    Ok(file_diffs)
}

#[derive(Clone, Copy)]
enum Side {
    Old,
    New,
}

struct FetchTask {
    idx: usize,
    filename: String,
    repo: String,
    git_ref: String,
    side: Side,
}

enum FetchEvent {
    Started(String),
    Finished {
        idx: usize,
        side: Side,
        filename: String,
        content: String,
    },
}

/// Fetch (old, new) contents for every changed file using a bounded worker
/// pool, updating `spinner` with live progress.
fn fetch_pr_file_contents_parallel(
    files: &[String],
    base_repo: &str,
    base_ref: &str,
    head_repo: &str,
    head_ref: &str,
    spinner: &mut Spinner,
) -> Vec<(String, String)> {
    let n = files.len();
    let mut tasks: Vec<FetchTask> = Vec::with_capacity(2 * n);
    for (idx, filename) in files.iter().enumerate() {
        tasks.push(FetchTask {
            idx,
            filename: filename.clone(),
            repo: base_repo.to_string(),
            git_ref: base_ref.to_string(),
            side: Side::Old,
        });
        tasks.push(FetchTask {
            idx,
            filename: filename.clone(),
            repo: head_repo.to_string(),
            git_ref: head_ref.to_string(),
            side: Side::New,
        });
    }
    // Pop from the back, so process files in listed order.
    tasks.reverse();

    let total = tasks.len();
    let queue = Arc::new(Mutex::new(tasks));
    let (tx, rx) = mpsc::channel::<FetchEvent>();

    let worker_count = PR_FETCH_CONCURRENCY.min(total);
    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let queue = Arc::clone(&queue);
        let tx = tx.clone();
        handles.push(thread::spawn(move || loop {
            let task = { queue.lock().unwrap().pop() };
            let Some(task) = task else { break };
            let _ = tx.send(FetchEvent::Started(task.filename.clone()));
            let content = fetch_file_content_from_github(&task.repo, &task.git_ref, &task.filename);
            let _ = tx.send(FetchEvent::Finished {
                idx: task.idx,
                side: task.side,
                filename: task.filename,
                content,
            });
        }));
    }
    drop(tx);

    let mut contents: Vec<(String, String)> = vec![(String::new(), String::new()); n];
    let mut done = 0usize;
    let mut in_flight: Vec<String> = Vec::new();
    let mut last_finished: Option<String> = None;

    while let Ok(ev) = rx.recv() {
        match ev {
            FetchEvent::Started(name) => {
                in_flight.push(name);
            }
            FetchEvent::Finished {
                idx,
                side,
                filename,
                content,
            } => {
                if let Some(pos) = in_flight.iter().position(|f| f == &filename) {
                    in_flight.swap_remove(pos);
                }
                match side {
                    Side::Old => contents[idx].0 = content,
                    Side::New => contents[idx].1 = content,
                }
                done += 1;
                last_finished = Some(filename);
            }
        }
        spinner.update_text(format_fetch_progress(done, total, &in_flight, last_finished.as_deref()));
    }

    for h in handles {
        let _ = h.join();
    }

    contents
}

fn format_fetch_progress(
    done: usize,
    total: usize,
    in_flight: &[String],
    last_finished: Option<&str>,
) -> String {
    let current = if let Some(name) = in_flight.last() {
        name.as_str()
    } else if let Some(name) = last_finished {
        name
    } else {
        ""
    };
    if current.is_empty() {
        format!("Fetching files [{}/{}]", done, total)
    } else {
        format!("Fetching files [{}/{}] · {}", done, total, current)
    }
}

fn fetch_file_content_from_github(repo: &str, git_ref: &str, path: &str) -> String {
    let api_path = format!("repos/{}/contents/{}?ref={}", repo, path, git_ref);
    let output = Command::new("gh")
        .args([
            "api",
            &api_path,
            "-H",
            "Accept: application/vnd.github.raw+json",
        ])
        .output();

    match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
        _ => String::new(),
    }
}

fn parse_changed_files_from_diff(diff: &str) -> Vec<String> {
    let mut files = Vec::new();

    for line in diff.lines() {
        if line.starts_with("diff --git") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 4 {
                let b_path = parts[3];
                if let Some(filename) = b_path.strip_prefix("b/") {
                    files.push(filename.to_string());
                } else {
                    files.push(b_path.to_string());
                }
            }
        }
    }

    files
}

/// Load file diffs for a single commit (comparing commit to its parent).
/// Uses VcsBackend for backend-agnostic file content retrieval.
pub fn load_single_commit_diffs(
    commit_id: &str,
    file_filter: &Option<Vec<String>>,
    backend: &dyn VcsBackend,
) -> (Vec<FileDiff>, DiffComparison) {
    load_diffs(DiffRefs::single(commit_id, backend), file_filter, backend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcs::test_utils::{git, make_temp_dir, RepoGuard};
    use crate::vcs::GitBackend;
    use std::fs;

    #[test]
    fn test_range_and_triple_dot_comparisons() {
        let repo = RepoGuard::new();
        let backend = GitBackend::from_cwd().expect("should open repo");
        let initial_branch = backend.get_current_branch().unwrap().unwrap();
        let merge_base = backend.resolve_ref("HEAD").unwrap();

        git(&repo.dir, &["checkout", "-b", "feature"]);
        fs::write(repo.dir.join("README.md"), "feature\n").unwrap();
        git(&repo.dir, &["add", "."]);
        git(&repo.dir, &["commit", "-m", "feature"]);
        git(&repo.dir, &["checkout", &initial_branch]);
        fs::write(repo.dir.join("README.md"), "base branch\n").unwrap();
        git(&repo.dir, &["add", "."]);
        git(&repo.dir, &["commit", "-m", "base branch"]);

        let mut options = DiffOptions {
            reference: Some(CommitReference::Range {
                from: initial_branch.clone(),
                to: "feature".to_string(),
            }),
            pr: None,
            detect_pr: false,
            file: None,
            watch: false,
            theme: None,
            stacked: false,
            focus: None,
            origin: None,
            wrap: false,
            mouse: false,
        };
        let (diffs, comparison) = load_file_diffs(&options, &backend);
        assert_eq!(comparison.base, backend.resolve_ref("HEAD").unwrap()[..7]);
        assert_eq!(comparison.target, backend.resolve_ref("feature").unwrap()[..7]);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].old_content, "base branch\n");
        assert_eq!(diffs[0].new_content, "feature\n");

        options.reference = Some(CommitReference::TripleDots {
            from: initial_branch,
            to: "feature".to_string(),
        });
        let (diffs, triple_comparison) = load_file_diffs(&options, &backend);
        assert_eq!(triple_comparison.base, merge_base[..7]);
        assert_eq!(triple_comparison.target, comparison.target);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].old_content, "hello\n");
        assert_eq!(diffs[0].new_content, "feature\n");
    }

    #[test]
    fn test_load_diffs_keeps_resolved_revisions_when_head_moves() {
        let repo = RepoGuard::new();
        fs::write(repo.dir.join("README.md"), "selected\n").unwrap();
        fs::write(repo.dir.join("added.txt"), "selected addition\n").unwrap();
        git(&repo.dir, &["add", "."]);
        git(&repo.dir, &["commit", "-m", "selected"]);

        let backend = GitBackend::from_cwd().expect("should open repo");
        let target = backend.resolve_ref("HEAD").unwrap();
        let base = backend.resolve_ref("HEAD^").unwrap();
        let refs = DiffRefs::single("HEAD", &backend);

        fs::write(repo.dir.join("README.md"), "later\n").unwrap();
        fs::write(repo.dir.join("added.txt"), "later addition\n").unwrap();
        git(&repo.dir, &["add", "."]);
        git(&repo.dir, &["commit", "-m", "later"]);

        let (diffs, comparison) = load_diffs(refs, &None, &backend);
        assert_eq!(comparison.base, base[..7]);
        assert_eq!(comparison.target, target[..7]);
        assert_eq!(diffs.len(), 2);
        let readme = diffs.iter().find(|diff| diff.filename == "README.md").unwrap();
        assert_eq!(readme.old_content, "hello\n");
        assert_eq!(readme.new_content, "selected\n");
        let added = diffs.iter().find(|diff| diff.filename == "added.txt").unwrap();
        assert_eq!(added.new_content, "selected addition\n");
    }

    #[test]
    fn test_unresolved_revision_labels_are_not_shortened() {
        let _repo = RepoGuard::new();
        let backend = GitBackend::from_cwd().expect("should open repo");
        for reference in [
            "missing/long-revision-☃",
            "1234567890123456789012345678901234567890",
        ] {
            let (diffs, comparison) = load_single_commit_diffs(reference, &None, &backend);
            assert!(diffs.is_empty());
            assert_eq!(comparison.target, reference);
            assert_eq!(comparison.base, format!("parent of {}", reference));
        }
    }

    #[test]
    fn test_load_file_diffs_working_tree_untracked_in_new_dir() {
        let _lock = crate::vcs::test_utils::cwd_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = make_temp_dir("git-diff-wt-untracked-dir");
        let original = std::env::current_dir().expect("get cwd");

        git(&dir, &["init"]);
        git(&dir, &["config", "user.email", "test@example.com"]);
        git(&dir, &["config", "user.name", "Test User"]);

        // Initial commit
        fs::write(dir.join("existing.txt"), "existing content\n").expect("write existing");
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-m", "initial"]);

        // Create untracked files in a NEW directory
        fs::create_dir_all(dir.join("new_dir")).expect("create new dir");
        fs::write(dir.join("new_dir/file1.txt"), "file 1\n").expect("write file1");
        fs::write(dir.join("new_dir/file2.txt"), "file 2\n").expect("write file2");

        std::env::set_current_dir(&dir).expect("set cwd");

        let backend = GitBackend::from_cwd().expect("should open repo");
        let options = super::super::DiffOptions {
            reference: None,
            pr: None,
            detect_pr: false,
            file: None,
            watch: false,
            theme: None,
            stacked: false,
            focus: None,
            origin: None,
            wrap: false,
            mouse: false,
        };

        let (diffs, comparison) = load_file_diffs(&options, &backend);
        assert_eq!(comparison.base, backend.resolve_ref("HEAD").unwrap()[..7]);
        assert_eq!(comparison.target, "working tree");
        let filenames: Vec<&str> = diffs.iter().map(|d| d.filename.as_str()).collect();

        // Should have individual files from the untracked directory, not just "new_dir/"
        assert!(
            diffs.iter().any(|d| d.filename == "new_dir/file1.txt"),
            "should include new_dir/file1.txt, got: {:?}",
            filenames
        );
        assert!(
            diffs.iter().any(|d| d.filename == "new_dir/file2.txt"),
            "should include new_dir/file2.txt, got: {:?}",
            filenames
        );

        // Verify they're detected as Added with correct content
        let file1 = diffs
            .iter()
            .find(|d| d.filename == "new_dir/file1.txt")
            .unwrap();
        assert_eq!(file1.status, FileStatus::Added);
        assert!(file1.old_content.is_empty());
        assert_eq!(file1.new_content, "file 1\n");

        let _ = std::env::set_current_dir(&original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_file_diffs_range_to_working_tree() {
        let _lock = crate::vcs::test_utils::cwd_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = make_temp_dir("git-diff-range-to-wt");
        let original = std::env::current_dir().expect("get cwd");

        git(&dir, &["init"]);
        git(&dir, &["config", "user.email", "test@example.com"]);
        git(&dir, &["config", "user.name", "Test User"]);

        // Base commit (will be referenced as HEAD~1 later)
        fs::write(dir.join("base.txt"), "base\n").expect("write base");
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-m", "base"]);

        // Commit on top — committed change
        fs::write(dir.join("committed.txt"), "committed\n").expect("write committed");
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-m", "add committed"]);

        // Working tree changes (uncommitted)
        fs::write(dir.join("uncommitted.txt"), "uncommitted\n").expect("write uncommitted");
        fs::write(dir.join("base.txt"), "base modified\n").expect("modify base");

        std::env::set_current_dir(&dir).expect("set cwd");

        let backend = crate::vcs::GitBackend::from_cwd().expect("should open repo");
        let options = super::super::DiffOptions {
            reference: Some(crate::commit_reference::CommitReference::RangeToWorkingTree {
                from: "HEAD~1".to_string(),
            }),
            pr: None,
            detect_pr: false,
            file: None,
            watch: false,
            theme: None,
            stacked: false,
            focus: None,
            origin: None,
            wrap: false,
            mouse: false,
        };

        let (diffs, comparison) = load_file_diffs(&options, &backend);
        assert_eq!(comparison.base, backend.resolve_ref("HEAD~1").unwrap()[..7]);
        assert_eq!(comparison.target, "working tree");
        let filenames: Vec<&str> = diffs.iter().map(|d| d.filename.as_str()).collect();

        // Should include both the committed file and the uncommitted/modified ones
        assert!(
            filenames.contains(&"committed.txt"),
            "should include committed file, got: {:?}",
            filenames
        );
        assert!(
            filenames.contains(&"uncommitted.txt"),
            "should include untracked working tree file, got: {:?}",
            filenames
        );
        assert!(
            filenames.contains(&"base.txt"),
            "should include modified working tree file, got: {:?}",
            filenames
        );

        // base.txt: old=from HEAD~1 ("base\n"), new=working tree ("base modified\n")
        let base = diffs.iter().find(|d| d.filename == "base.txt").unwrap();
        assert_eq!(base.old_content, "base\n");
        assert_eq!(base.new_content, "base modified\n");

        // committed.txt: old=empty (not in HEAD~1), new=fs content
        let committed = diffs.iter().find(|d| d.filename == "committed.txt").unwrap();
        assert_eq!(committed.old_content, "");
        assert_eq!(committed.new_content, "committed\n");

        let _ = std::env::set_current_dir(&original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_single_commit_diffs_added_file() {
        let _repo = RepoGuard::new();
        let backend = GitBackend::from_cwd().expect("should open repo");

        // HEAD is the initial commit with README.md added
        let (diffs, comparison) = load_single_commit_diffs("HEAD", &None, &backend);
        assert_eq!(comparison.base, "empty tree");
        assert_eq!(comparison.target, backend.resolve_ref("HEAD").unwrap()[..7]);

        assert_eq!(diffs.len(), 1, "should have 1 file diff");
        assert_eq!(diffs[0].filename, "README.md");
        assert_eq!(diffs[0].status, FileStatus::Added);
        assert!(
            diffs[0].old_content.is_empty(),
            "old content should be empty for added file"
        );
        assert_eq!(diffs[0].new_content.trim(), "hello");
    }

    #[test]
    fn test_load_single_commit_diffs_modified_file() {
        let _lock = crate::vcs::test_utils::cwd_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = make_temp_dir("git-diff-modified");
        let original = std::env::current_dir().expect("get cwd");

        git(&dir, &["init"]);
        git(&dir, &["config", "user.email", "test@example.com"]);
        git(&dir, &["config", "user.name", "Test User"]);

        // First commit
        fs::write(dir.join("file.txt"), "original content\n").expect("write file");
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-m", "first"]);

        // Second commit - modify file
        fs::write(dir.join("file.txt"), "modified content\n").expect("modify file");
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-m", "second"]);

        std::env::set_current_dir(&dir).expect("set cwd");

        let backend = GitBackend::from_cwd().expect("should open repo");
        let (diffs, comparison) = load_single_commit_diffs("HEAD", &None, &backend);
        assert_eq!(comparison.base, backend.resolve_ref("HEAD^").unwrap()[..7]);
        assert_eq!(comparison.target, backend.resolve_ref("HEAD").unwrap()[..7]);

        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].filename, "file.txt");
        assert_eq!(diffs[0].status, FileStatus::Modified);
        assert_eq!(diffs[0].old_content, "original content\n");
        assert_eq!(diffs[0].new_content, "modified content\n");

        let _ = std::env::set_current_dir(&original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_single_commit_diffs_multiple_files() {
        let _lock = crate::vcs::test_utils::cwd_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = make_temp_dir("git-diff-multi");
        let original = std::env::current_dir().expect("get cwd");

        git(&dir, &["init"]);
        git(&dir, &["config", "user.email", "test@example.com"]);
        git(&dir, &["config", "user.name", "Test User"]);

        // Commit with multiple files
        fs::write(dir.join("a.txt"), "file a\n").expect("write a");
        fs::write(dir.join("b.txt"), "file b\n").expect("write b");
        fs::write(dir.join("c.txt"), "file c\n").expect("write c");
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-m", "multi"]);

        std::env::set_current_dir(&dir).expect("set cwd");

        let backend = GitBackend::from_cwd().expect("should open repo");
        let (diffs, _) = load_single_commit_diffs("HEAD", &None, &backend);

        assert_eq!(diffs.len(), 3, "should have 3 file diffs");

        let filenames: Vec<&str> = diffs.iter().map(|d| d.filename.as_str()).collect();
        assert!(filenames.contains(&"a.txt"));
        assert!(filenames.contains(&"b.txt"));
        assert!(filenames.contains(&"c.txt"));

        let _ = std::env::set_current_dir(&original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_single_commit_diffs_with_filter() {
        let _lock = crate::vcs::test_utils::cwd_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = make_temp_dir("git-diff-filter");
        let original = std::env::current_dir().expect("get cwd");

        git(&dir, &["init"]);
        git(&dir, &["config", "user.email", "test@example.com"]);
        git(&dir, &["config", "user.name", "Test User"]);

        fs::write(dir.join("wanted.txt"), "wanted\n").expect("write wanted");
        fs::write(dir.join("unwanted.txt"), "unwanted\n").expect("write unwanted");
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-m", "filter test"]);

        std::env::set_current_dir(&dir).expect("set cwd");

        let backend = GitBackend::from_cwd().expect("should open repo");
        let filter = Some(vec!["wanted.txt".to_string()]);
        let (diffs, _) = load_single_commit_diffs("HEAD", &filter, &backend);

        assert_eq!(diffs.len(), 1, "filter should limit to 1 file");
        assert_eq!(diffs[0].filename, "wanted.txt");

        let _ = std::env::set_current_dir(&original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_stacked_diff_integration_git() {
        let _lock = crate::vcs::test_utils::cwd_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = make_temp_dir("git-stacked-integration");
        let original = std::env::current_dir().expect("get cwd");

        git(&dir, &["init"]);
        git(&dir, &["config", "user.email", "test@example.com"]);
        git(&dir, &["config", "user.name", "Test User"]);

        // Base commit
        fs::write(dir.join("base.txt"), "base\n").expect("write base");
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-m", "base"]);

        // Commit A
        fs::write(dir.join("a.txt"), "commit A\n").expect("write a");
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-m", "commit A"]);

        // Commit B
        fs::write(dir.join("b.txt"), "commit B\n").expect("write b");
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-m", "commit B"]);

        std::env::set_current_dir(&dir).expect("set cwd");

        let backend = GitBackend::from_cwd().expect("should open repo");

        // Get commits in range (simulating stacked diff)
        let commits = backend
            .get_commits_in_range("HEAD~2", "HEAD")
            .expect("should get commits");

        assert_eq!(commits.len(), 2, "should have 2 commits");
        assert_eq!(commits[0].summary, "commit A");
        assert_eq!(commits[1].summary, "commit B");

        // Load diffs for each commit (as stacked diff would do)
        let (diffs_a, comparison_a) =
            load_single_commit_diffs(&commits[0].commit_id, &None, &backend);
        assert_eq!(comparison_a.target, commits[0].commit_id[..7]);
        assert_eq!(diffs_a.len(), 1);
        assert_eq!(diffs_a[0].filename, "a.txt");
        assert_eq!(diffs_a[0].new_content, "commit A\n");

        let (diffs_b, comparison_b) =
            load_single_commit_diffs(&commits[1].commit_id, &None, &backend);
        assert_eq!(comparison_b.target, commits[1].commit_id[..7]);
        assert_eq!(comparison_b.base, comparison_a.target);
        assert_eq!(diffs_b.len(), 1);
        assert_eq!(diffs_b[0].filename, "b.txt");
        assert_eq!(diffs_b[0].new_content, "commit B\n");

        let _ = std::env::set_current_dir(&original);
        let _ = fs::remove_dir_all(&dir);
    }
}
