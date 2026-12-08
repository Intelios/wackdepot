//! Everything read from git for the open repository in one refresh.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use wackdepot_core::{branch, commit, graph, remote, stash, status};

/// Commits loaded into History.
pub const LOG_LIMIT: usize = 400;

/// Past this many changed files the per-file `+n −m` counts stop being
/// worth their cost: line stats read every untracked file off disk, and a
/// row count in the thousands means nobody is scanning them anyway. Rows,
/// selection and diffs all keep working — the counts alone go missing.
pub const LINE_STATS_MAX_FILES: usize = 1_000;

/// One coherent read of the repo. Shared (`Arc`) between the model and views.
#[derive(Debug, Default)]
pub struct Snapshot {
    pub status: Option<status::RepoStatus>,
    pub branches: Vec<branch::BranchInfo>,
    /// Remote-tracking refs (`origin/main`…) — merge sources.
    pub remote_branches: Vec<String>,
    pub log: Vec<commit::LogEntry>,
    pub graph: Vec<graph::GraphRow>,
    pub stashes: Vec<stash::StashEntry>,
    /// Commits on HEAD no remote has yet.
    pub unpushed: HashSet<String>,
    pub stats: status::LineStats,
    /// `(name, email)` git will commit as.
    pub identity: Option<(String, String)>,
    /// The tip commit is unpushed (Undo is safe to offer).
    pub tip_unpushed: bool,
    /// `https://github.com/owner/name` when a remote is hosted there —
    /// the base for every "View on GitHub" link.
    pub github: Option<String>,
    /// Tag names by the commit they point at — History marks releases.
    pub tags: HashMap<String, Vec<String>>,
    /// Configured remotes — empty means the repo has nowhere to push yet,
    /// which is what turns "Publish branch" into "Publish repository".
    pub remotes: Vec<remote::Remote>,
    /// The commit-list view of the changes, built on first use — the model
    /// and every row look up paths here instead of rescanning buckets.
    pub(crate) files: OnceLock<Arc<FileIndex>>,
}

/// The Changes list's working set, precomputed once per snapshot: the
/// merged, sorted file rows plus the lookups every row and click needs.
/// Before this, each painted row re-derived them by scanning every bucket
/// — quadratic in the number of files.
#[derive(Debug, Default)]
pub struct FileIndex {
    /// `(bucket, change)` rows in display order, merged across the buckets
    /// the commit treats as one group. A path on both sides of the index
    /// appears once, under Unstaged so its diff shows the pending part.
    pub rows: Vec<(Bucket, status::FileChange)>,
    /// Path → index in `rows`.
    pub pos: HashMap<String, usize>,
    /// Paths in the Conflicts group.
    pub conflicts: HashMap<String, usize>,
    /// Paths staged AND with worktree changes left — the indeterminate
    /// checkboxes.
    pub partials: HashSet<String>,
}

impl FileIndex {
    pub fn build(status: Option<&status::RepoStatus>) -> Self {
        let Some(s) = status else {
            return Self::default();
        };
        let unstaged_paths: HashSet<&str> = s.unstaged.iter().map(|f| f.path.as_str()).collect();
        // Porcelain v2 emits both buckets sorted by path, so the merged
        // display order is a three-way merge, not a sort — though a final
        // sort would cost little on a background thread, correctness of
        // the merge order is the same either way.
        let mut rows: Vec<(Bucket, status::FileChange)> = s
            .unstaged
            .iter()
            .map(|f| (Bucket::Unstaged, f.clone()))
            .chain(s.untracked.iter().map(|f| (Bucket::Untracked, f.clone())))
            .chain(
                s.staged
                    .iter()
                    .filter(|f| !unstaged_paths.contains(f.path.as_str()))
                    .map(|f| (Bucket::Staged, f.clone())),
            )
            .collect();
        rows.sort_by(|a, b| a.1.path.cmp(&b.1.path));
        let pos = rows
            .iter()
            .enumerate()
            .map(|(i, (_, f))| (f.path.clone(), i))
            .collect();
        let conflicts = s
            .conflicted
            .iter()
            .enumerate()
            .map(|(i, f)| (f.path.clone(), i))
            .collect();
        let partials = s
            .staged
            .iter()
            .filter(|f| unstaged_paths.contains(f.path.as_str()))
            .map(|f| f.path.clone())
            .collect();
        Self {
            rows,
            pos,
            conflicts,
            partials,
        }
    }
}

impl Snapshot {
    /// Read every query the UI needs, in parallel — each is its own git
    /// subprocess with no interdependency, so a refresh takes the time of
    /// the slowest one rather than their sum. Only `status` is serial
    /// first: line stats and the file index derive from it.
    pub fn load(repo: &Path) -> Result<Self, String> {
        let status =
            status::status(repo).map_err(|e| format!("Couldn't read {} — {e}", repo.display()))?;

        let mut branches = None;
        let mut remote_branches = None;
        let mut log = None;
        let mut stashes = None;
        let mut unpushed = None;
        let mut identity = None;
        let mut tip_unpushed = None;
        let mut tags = None;
        let mut remotes = None;
        let mut stats = None;
        let total_changes = status.conflicted.len()
            + status.staged.len()
            + status.unstaged.len()
            + status.untracked.len();
        let want_stats = total_changes <= LINE_STATS_MAX_FILES;
        let untracked = status.untracked.clone();

        std::thread::scope(|s| {
            s.spawn(|| branches = Some(branch::list_branches(repo).unwrap_or_default()));
            s.spawn(|| remote_branches = Some(branch::remote_branches(repo).unwrap_or_default()));
            s.spawn(|| log = Some(commit::list_log(repo, LOG_LIMIT).unwrap_or_default()));
            s.spawn(|| stashes = Some(stash::stash_list(repo).unwrap_or_default()));
            s.spawn(|| unpushed = Some(commit::unpushed_shas(repo).unwrap_or_default()));
            s.spawn(|| identity = Some(commit::author(repo).ok()));
            s.spawn(|| tip_unpushed = Some(commit::tip_is_unpushed(repo).unwrap_or(false)));
            s.spawn(|| tags = Some(branch::tags_by_commit(repo).unwrap_or_default()));
            s.spawn(|| remotes = Some(remote::list(repo).unwrap_or_default()));
            if want_stats {
                s.spawn(|| stats = Some(status::line_stats(repo, &untracked).unwrap_or_default()));
            }
        });

        let log = log.expect("scoped thread ran");
        let remotes = remotes.expect("scoped thread ran");
        Ok(Self {
            graph: graph::layout(&log),
            log,
            branches: branches.expect("scoped thread ran"),
            remote_branches: remote_branches.expect("scoped thread ran"),
            stashes: stashes.expect("scoped thread ran"),
            unpushed: unpushed.expect("scoped thread ran"),
            stats: stats.unwrap_or_default(),
            identity: identity.expect("scoped thread ran"),
            tip_unpushed: tip_unpushed.expect("scoped thread ran"),
            github: super::web::repository_url(&remotes),
            tags: tags.expect("scoped thread ran"),
            remotes,
            files: OnceLock::new(),
            status: Some(status),
        })
    }

    /// The precomputed commit-list view of the changes — built once per
    /// snapshot, shared by the model, the list and every row.
    pub fn files(&self) -> Arc<FileIndex> {
        self.files
            .get_or_init(|| Arc::new(FileIndex::build(self.status.as_ref())))
            .clone()
    }

    pub fn bucket(&self, bucket: Bucket) -> &[status::FileChange] {
        let Some(s) = &self.status else { return &[] };
        match bucket {
            Bucket::Conflicted => &s.conflicted,
            Bucket::Staged => &s.staged,
            Bucket::Unstaged => &s.unstaged,
            Bucket::Untracked => &s.untracked,
        }
    }

    /// `+added −removed` for a file row.
    pub fn line_stat(&self, bucket: Bucket, path: &str) -> Option<(u32, u32)> {
        let map = match bucket {
            Bucket::Staged => &self.stats.staged,
            _ => &self.stats.unstaged,
        };
        map.get(path).copied()
    }

    pub fn changed_count(&self) -> usize {
        Bucket::ALL.iter().map(|b| self.bucket(*b).len()).sum()
    }
}

/// The groups of the Changes list, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Bucket {
    Conflicted,
    Staged,
    Unstaged,
    Untracked,
}

impl Bucket {
    pub const ALL: [Bucket; 4] = [
        Bucket::Conflicted,
        Bucket::Staged,
        Bucket::Unstaged,
        Bucket::Untracked,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Bucket::Conflicted => "Conflicts",
            Bucket::Staged => "Staged",
            Bucket::Unstaged => "Changes",
            Bucket::Untracked => "Untracked",
        }
    }

    /// Which side of the index a file's diff is read from.
    pub fn side(self) -> wackdepot_core::diff::DiffSide {
        match self {
            Bucket::Staged => wackdepot_core::diff::DiffSide::Staged,
            _ => wackdepot_core::diff::DiffSide::Unstaged,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 10k untracked files — the bad-.gitignore scenario. Run with
    /// `cargo test -p wackdepot-ui large_repo -- --ignored --nocapture`.
    /// Not a CI test: timing depends on the machine, so it prints rather
    /// than asserts.
    #[test]
    #[ignore]
    fn large_repo_loads_fast() {
        let dir = tempfile::tempdir().unwrap();
        let g = wackdepot_core::Git::new(dir.path());
        g.run(["init", "-b", "main"]).unwrap();
        g.run(["config", "user.name", "T"]).unwrap();
        g.run(["config", "user.email", "t@t"]).unwrap();
        std::fs::write(dir.path().join("seed.txt"), "x\n").unwrap();
        g.run(["add", "seed.txt"]).unwrap();
        g.run(["commit", "-m", "init"]).unwrap();
        for i in 0..10_000 {
            let sub = dir.path().join(format!("dir{}", i % 50));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join(format!("file{i}.txt")), "line\n").unwrap();
        }
        let t0 = std::time::Instant::now();
        let snap = Snapshot::load(dir.path()).unwrap();
        let load = t0.elapsed();
        let t1 = std::time::Instant::now();
        let files = snap.files();
        let index = t1.elapsed();
        println!(
            "load: {load:?}, index build: {index:?}, rows: {}, stats skipped: {}",
            files.rows.len(),
            snap.stats.unstaged.is_empty()
        );
        assert_eq!(files.rows.len(), 10_000);
        // Over the threshold: no per-file line stats.
        assert!(snap.stats.unstaged.is_empty());
    }
}
