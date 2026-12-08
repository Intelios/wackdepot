//! Links out to the repository's page on GitHub — the repo itself, a
//! branch, a commit. The base URL comes from the remote the user fetches
//! from (origin, then upstream, then the first remote), which is also the
//! one GitHub Desktop views.

use wackdepot_core::remote::Remote;

/// What "View on GitHub" points at.
#[derive(Clone, Debug)]
pub enum GitHubTarget {
    /// The repository's front page.
    Repository,
    /// A branch's tree page (`/tree/<name>`).
    Branch(String),
    /// A commit page (`/commit/<sha>`).
    Commit(String),
}

/// The repository's web URL (`https://github.com/owner/name`), when any
/// remote points at github.com. Takes the already-loaded remote list —
/// the snapshot reads it once per refresh, not once per consumer.
pub fn repository_url(remotes: &[Remote]) -> Option<String> {
    let mut remotes: Vec<&Remote> = remotes.iter().collect();
    // The clone source first: that's the fork (or the repo itself), not an
    // upstream the user probably can't push to. Then the rest, stable.
    remotes.sort_by_key(|r| {
        if r.name == "origin" {
            0
        } else if r.name == "upstream" {
            1
        } else {
            2
        }
    });
    remotes
        .iter()
        .find_map(|r| wackdepot_github::RepositoryId::from_remote(&r.fetch_url))
        .map(|id| format!("https://github.com/{}", id.full_name()))
}

impl GitHubTarget {
    /// The full URL under `base` (as [`repository_url`] returns it).
    pub fn url(&self, base: &str) -> String {
        match self {
            Self::Repository => base.to_string(),
            Self::Branch(name) => format!("{base}/tree/{}", url_path(name)),
            Self::Commit(sha) => format!("{base}/commit/{sha}"),
        }
    }
}

/// Percent-encodes `name` for a URL path, keeping `/` intact: GitHub
/// resolves `…/tree/feat/thing` to the branch `feat/thing`, while `%2F`
/// breaks that lookup. Everything else outside the URL-safe set is
/// escaped so unusual names still land on a valid URL.
fn url_path(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(name: &str, url: &str) -> Remote {
        Remote {
            name: name.to_string(),
            fetch_url: url.to_string(),
            push_url: url.to_string(),
        }
    }

    #[test]
    fn prefers_origin_then_upstream_then_any_remote() {
        let remotes = vec![
            remote("fork", "git@github.com:me/fork.git"),
            remote("upstream", "https://github.com/them/project.git"),
        ];
        assert_eq!(
            repository_url(&remotes).as_deref(),
            Some("https://github.com/them/project")
        );
        let remotes = vec![
            remote("fork", "git@github.com:me/fork.git"),
            remote("upstream", "https://github.com/them/project.git"),
            remote("origin", "https://github.com/me/project"),
        ];
        assert_eq!(
            repository_url(&remotes).as_deref(),
            Some("https://github.com/me/project")
        );
    }

    #[test]
    fn skips_non_github_remotes_and_reports_none() {
        assert_eq!(repository_url(&[]), None);
        let remotes = vec![remote("origin", "https://gitlab.example.com/a/b.git")];
        assert_eq!(repository_url(&remotes), None);
    }

    #[test]
    fn target_urls() {
        let base = "https://github.com/a/b";
        assert_eq!(GitHubTarget::Repository.url(base), base);
        assert_eq!(
            GitHubTarget::Commit("abc123".into()).url(base),
            "https://github.com/a/b/commit/abc123"
        );
        assert_eq!(
            GitHubTarget::Branch("feat/thing".into()).url(base),
            "https://github.com/a/b/tree/feat/thing"
        );
        assert_eq!(
            GitHubTarget::Branch("fix this?".into()).url(base),
            "https://github.com/a/b/tree/fix%20this%3F"
        );
    }
}
