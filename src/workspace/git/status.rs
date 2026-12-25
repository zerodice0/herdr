use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::workspace::{GitSpaceMetadata, WorkspaceGitStatusSnapshot};

use super::{
    config::{deps_current, read_config, stamp, upstream_full_ref, ConfigCtx, FileDep},
    discovery::{
        automatic_workspace_label, canonicalize_best_effort_path, fallback_label_from_cwd,
        git_ref_storage_is_reftable, git_rev_parse_verify, git_space_metadata_from_info,
        git_symbolic_head_full, git_worktree_info, prepare_ref_oid, read_git_ref_file,
        read_ref_oid, GitWorktreeInfo, PackedRefRequests, PackedRefsCache, RefInput,
    },
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GitStatusRefreshDemand {
    pub branch: bool,
    pub ahead_behind: bool,
}

impl GitStatusRefreshDemand {
    #[cfg(test)]
    pub const ALL: Self = Self {
        branch: true,
        ahead_behind: true,
    };

    pub fn is_empty(self) -> bool {
        !self.branch && !self.ahead_behind
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitStatusCacheEntry {
    pub fingerprint: Option<GitStatusFingerprint>,
    pub retry_after: Option<Instant>,
    pub snapshot: WorkspaceGitStatusSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitStatusFingerprint {
    pub head: GitHeadIdentity,
    pub upstream: Option<GitUpstreamIdentity>,
    repository_context: Arc<RepoContext>,
    head_reusable: bool,
    head_ref: RefInput,
    upstream_ref: RefInput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RepoContext {
    info: GitWorktreeInfo,
    reftable: bool,
    standard_refs: bool,
    deps: Vec<FileDep>,
    config: Option<Arc<ConfigCtx>>,
}

fn repo_context(cwd: &Path, now: SystemTime) -> Option<RepoContext> {
    let info = git_worktree_info(cwd)?;
    let reftable = git_ref_storage_is_reftable(&info.git_common_dir);
    let standard_refs = !reftable
        && !info.is_bare
        && info.git_common_dir.ends_with(".git")
        && if info.is_linked_worktree {
            info.git_dir.parent() == Some(info.git_common_dir.join("worktrees").as_path())
        } else {
            info.git_dir == info.repo_root.join(".git")
        };
    let mut paths = vec![
        info.git_dir.join("HEAD"),
        info.repo_root.join(".git"),
        info.git_dir.join("commondir"),
        info.git_common_dir.join("config"),
    ];
    paths.extend(info.is_linked_worktree.then(|| info.git_dir.join("config")));
    let mut deps: Vec<_> = paths.into_iter().map(|path| stamp(path, None)).collect();
    deps[0].2 &= git_worktree_info(cwd).as_ref() == Some(&info)
        && git_ref_storage_is_reftable(&info.git_common_dir) == reftable
        && deps_current(&deps);
    for dep in &mut deps[1..] {
        dep.2 &= dep
            .1
            .as_ref()
            .is_none_or(|stamp| !stamp.is_file || stamp.is_settled(now));
    }
    Some(RepoContext {
        info,
        reftable,
        standard_refs,
        deps,
        config: None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitHeadIdentity {
    Branch {
        full_ref: String,
        short_name: String,
        oid: Option<String>,
    },
    Detached {
        oid: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitUpstreamIdentity {
    pub remote: String,
    pub merge_ref: String,
    pub full_ref: String,
    pub oid: Option<String>,
}

pub fn git_status_cache_key(cwd: &Path) -> Option<PathBuf> {
    git_worktree_info(cwd).map(|info| canonicalize_best_effort_path(&info.repo_root))
}

pub fn git_status_cache_key_for_space(space: &GitSpaceMetadata) -> PathBuf {
    canonicalize_best_effort_path(&space.repo_root)
}

#[cfg(test)]
pub fn git_status_snapshot_for_cwd(
    cwd: &Path,
    cached: Option<&GitStatusCacheEntry>,
) -> (WorkspaceGitStatusSnapshot, Option<GitStatusCacheEntry>) {
    git_status_snapshot_for_cwd_with_demand(cwd, cached, GitStatusRefreshDemand::ALL)
}

#[cfg(test)]
pub(crate) fn git_status_snapshot_for_cwd_with_demand(
    cwd: &Path,
    cached: Option<&GitStatusCacheEntry>,
    demand: GitStatusRefreshDemand,
) -> StatusUpdate {
    git_status_snapshots_for_cwds(
        std::iter::once((cwd, cached)),
        demand,
        &mut PackedRefsCache::default(),
    )
    .pop()
    .expect("one checkout status")
}

pub(crate) type StatusUpdate = (WorkspaceGitStatusSnapshot, Option<GitStatusCacheEntry>);

pub(crate) fn git_status_snapshots_for_cwds<'a>(
    checkouts: impl IntoIterator<Item = (&'a Path, Option<&'a GitStatusCacheEntry>)>,
    demand: GitStatusRefreshDemand,
    packed: &mut PackedRefsCache,
) -> Vec<StatusUpdate> {
    let time = SystemTime::now();
    let mut requests = PackedRefRequests::default();
    let instant = Instant::now();
    let prepared: Vec<_> = checkouts
        .into_iter()
        .map(|(cwd, cached)| {
            let cached_miss = cached.filter(|entry| {
                entry.fingerprint.is_none()
                    && entry
                        .retry_after
                        .is_some_and(|retry_after| retry_after > instant)
            });
            let repo = if cached_miss.is_none() {
                prepare_checkout(cwd, cached, demand.ahead_behind, time, &mut requests)
            } else {
                None
            };
            (cwd, cached, cached_miss, repo)
        })
        .collect();

    packed.resolve(requests, time);
    let updates = prepared
        .into_iter()
        .map(|(cwd, cached, cached_miss, repo)| {
            if let Some(cached) = cached_miss {
                return (cached.snapshot.clone(), Some(cached.clone()));
            }
            finish_checkout(cwd, cached, demand, repo, packed)
        })
        .collect();
    packed.retain_reusable();
    updates
}

fn prepare_checkout(
    cwd: &Path,
    cached: Option<&GitStatusCacheEntry>,
    include_upstream: bool,
    now: SystemTime,
    requests: &mut PackedRefRequests,
) -> Option<(GitSpaceMetadata, Option<GitStatusFingerprint>)> {
    let old = cached
        .and_then(|entry| entry.fingerprint.as_ref())
        .filter(|old| deps_current(&old.repository_context.deps));
    let ctx = match old {
        Some(old) => Arc::clone(&old.repository_context),
        None => Arc::new(repo_context(cwd, now)?),
    };
    let space = if ctx.standard_refs && old.is_some() {
        cached
            .and_then(|entry| entry.snapshot.space.clone())
            .unwrap_or_else(|| git_space_metadata_from_info(&ctx.info))
    } else {
        git_space_metadata_from_info(&ctx.info)
    };
    let fingerprint = prepare_fingerprint(ctx, old, include_upstream, now, requests);
    Some((space, fingerprint))
}

fn finish_checkout(
    cwd: &Path,
    cached: Option<&GitStatusCacheEntry>,
    demand: GitStatusRefreshDemand,
    repo: Option<(GitSpaceMetadata, Option<GitStatusFingerprint>)>,
    packed: &PackedRefsCache,
) -> StatusUpdate {
    let Some((space, mut fingerprint)) = repo else {
        let snapshot = WorkspaceGitStatusSnapshot {
            auto_label: fallback_label_from_cwd(cwd),
            branch: None,
            ahead_behind: None,
            space: None,
        };
        return (
            snapshot.clone(),
            Some(GitStatusCacheEntry {
                fingerprint: None,
                retry_after: Some(Instant::now() + Duration::from_secs(30)),
                snapshot,
            }),
        );
    };

    let ahead_behind = if demand.ahead_behind {
        fingerprint.as_mut().and_then(|fingerprint| {
            fingerprint.resolve_packed(packed);
            if let Some(cached) = cached.filter(|entry| {
                entry.fingerprint.as_ref().is_some_and(|previous| {
                    previous.head == fingerprint.head
                        && previous.upstream == fingerprint.upstream
                        && previous.repository_context == fingerprint.repository_context
                })
            }) {
                cached.snapshot.ahead_behind
            } else {
                let (head, upstream) = fingerprint.head_oid().zip(fingerprint.upstream_oid())?;
                git_ahead_behind_between(cwd, head, upstream)
            }
        })
    } else {
        None
    };
    let branch = (demand.branch || demand.ahead_behind)
        .then(|| fingerprint.as_ref()?.branch_name().map(str::to_string))
        .flatten();
    let snapshot = WorkspaceGitStatusSnapshot {
        auto_label: automatic_workspace_label(cwd, &space.repo_root),
        branch,
        ahead_behind,
        space: Some(space),
    };
    (
        snapshot.clone(),
        fingerprint.map(|fingerprint| GitStatusCacheEntry {
            fingerprint: Some(fingerprint),
            retry_after: None,
            snapshot,
        }),
    )
}

#[cfg(test)]
pub(super) fn git_status_fingerprint(cwd: &Path) -> Option<GitStatusFingerprint> {
    let now = SystemTime::now();
    let mut requests = PackedRefRequests::default();
    let (_, fingerprint) = prepare_checkout(cwd, None, true, now, &mut requests)?;
    let mut fingerprint = fingerprint?;
    let mut packed = PackedRefsCache::default();
    packed.resolve(requests, now);
    fingerprint.resolve_packed(&packed);
    Some(fingerprint)
}

fn prepare_fingerprint(
    mut repo: Arc<RepoContext>,
    previous: Option<&GitStatusFingerprint>,
    include_upstream: bool,
    now: SystemTime,
    requests: &mut PackedRefRequests,
) -> Option<GitStatusFingerprint> {
    let mut head = if let Some(previous) = previous.filter(|entry| entry.head_reusable) {
        previous.head.clone()
    } else if repo.reftable {
        read_head_identity_from_git(&repo.info)?
    } else {
        read_head_identity_from_files(&repo.info)?
    };
    // A cached HEAD is usable only if it was read after settling and all
    // checkout discovery dependencies (including HEAD itself) still match.
    let head_reusable = repo.standard_refs
        && repo.deps[0].2
        && repo.deps[0]
            .1
            .as_ref()
            .is_some_and(|stamp| stamp.is_file && stamp.is_settled(now))
        && (previous.is_some_and(|entry| entry.head_reusable) || deps_current(&repo.deps[..1]));
    let mut head_ref = RefInput::Uncached;
    let mut upstream_ref = RefInput::Uncached;
    let mut upstream = None;
    if let GitHeadIdentity::Branch {
        full_ref,
        short_name,
        oid,
    } = &mut head
    {
        if repo.standard_refs {
            if include_upstream {
                let old = previous
                    .filter(|old| old.branch_name() == Some(short_name.as_str()))
                    .map(|old| (&old.head_ref, old.head_oid()));
                (head_ref, *oid) =
                    prepare_ref_oid(&repo.info.git_common_dir, full_ref, old, now, requests);
            } else {
                *oid = None;
            }
        } else if !repo.reftable {
            *oid = read_ref_oid(&repo.info.git_common_dir, full_ref);
        }

        if include_upstream {
            upstream = read_upstream(&mut repo, short_name, previous);
            if let Some(upstream) = upstream.as_mut().filter(|_| repo.standard_refs) {
                let old = previous.and_then(|old| {
                    let old_upstream = old.upstream.as_ref()?;
                    (old_upstream.full_ref == upstream.full_ref)
                        .then_some((&old.upstream_ref, old_upstream.oid.as_deref()))
                });
                (upstream_ref, upstream.oid) = prepare_ref_oid(
                    &repo.info.git_common_dir,
                    &upstream.full_ref,
                    old,
                    now,
                    requests,
                );
            }
        }
    }

    Some(GitStatusFingerprint {
        head,
        upstream,
        repository_context: repo,
        head_reusable,
        head_ref,
        upstream_ref,
    })
}

impl GitStatusFingerprint {
    fn resolve_packed(&mut self, packed: &PackedRefsCache) {
        let dir = &self.repository_context.info.git_common_dir;
        if let (RefInput::Packed, GitHeadIdentity::Branch { full_ref, oid, .. }) =
            (&self.head_ref, &mut self.head)
        {
            *oid = packed.oid(dir, full_ref).map(str::to_string);
        }
        if let (RefInput::Packed, Some(upstream)) = (&self.upstream_ref, &mut self.upstream) {
            upstream.oid = packed.oid(dir, &upstream.full_ref).map(str::to_string);
        }
    }

    fn branch_name(&self) -> Option<&str> {
        match &self.head {
            GitHeadIdentity::Branch { short_name, .. } => Some(short_name.as_str()),
            GitHeadIdentity::Detached { .. } => None,
        }
    }

    fn head_oid(&self) -> Option<&str> {
        match &self.head {
            GitHeadIdentity::Branch { oid, .. } => oid.as_deref(),
            GitHeadIdentity::Detached { oid } => Some(oid.as_str()),
        }
    }

    fn upstream_oid(&self) -> Option<&str> {
        self.upstream
            .as_ref()
            .and_then(|upstream| upstream.oid.as_deref())
    }
}

fn read_head_identity_from_git(info: &GitWorktreeInfo) -> Option<GitHeadIdentity> {
    if let Some(full_ref) = git_symbolic_head_full(&info.repo_root) {
        let short_name = full_ref.strip_prefix("refs/heads/")?.to_string();
        let oid = git_rev_parse_verify(&info.repo_root, &full_ref);
        return Some(GitHeadIdentity::Branch {
            full_ref,
            short_name,
            oid,
        });
    }

    git_rev_parse_verify(&info.repo_root, "HEAD").map(|oid| GitHeadIdentity::Detached { oid })
}

fn read_head_identity_from_files(info: &GitWorktreeInfo) -> Option<GitHeadIdentity> {
    let head = read_git_ref_file(&info.git_dir.join("HEAD"))?;
    let head = head.trim();
    if let Some(full_ref) = head.strip_prefix("ref: ") {
        let short_name = full_ref.strip_prefix("refs/heads/")?.to_string();
        return Some(GitHeadIdentity::Branch {
            full_ref: full_ref.to_string(),
            short_name,
            oid: None,
        });
    }

    (!head.is_empty()).then(|| GitHeadIdentity::Detached {
        oid: head.to_string(),
    })
}

fn read_upstream(
    repo: &mut Arc<RepoContext>,
    branch: &str,
    previous: Option<&GitStatusFingerprint>,
) -> Option<GitUpstreamIdentity> {
    if repo
        .config
        .as_ref()
        .is_some_and(|context| context.0 == branch && deps_current(&context.2))
    {
        if let Some(upstream) = previous
            .filter(|_| repo.standard_refs)
            .and_then(|old| old.upstream.as_ref())
        {
            return Some(upstream.clone());
        }
    } else {
        let config = read_config(&repo.info, branch);
        Arc::make_mut(repo).config = Some(Arc::new(config));
    }
    let config = repo.config.as_ref()?.1.as_ref()?;
    let full_ref = upstream_full_ref(config)?;
    let oid = if repo.reftable {
        git_rev_parse_verify(&repo.info.repo_root, &full_ref)
    } else if repo.standard_refs {
        None
    } else {
        read_ref_oid(&repo.info.git_common_dir, &full_ref)
    };
    Some(GitUpstreamIdentity {
        remote: config.remote.clone(),
        merge_ref: config.merge_ref.clone(),
        full_ref,
        oid,
    })
}

fn git_ahead_behind_between(
    cwd: &Path,
    head_oid: &str,
    upstream_oid: &str,
) -> Option<(usize, usize)> {
    let range = format!("{head_oid}...{upstream_oid}");
    let output = crate::noninteractive_process::command("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-list", "--left-right", "--count", &range])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8(output.stdout).ok()?;
    parse_git_ahead_behind_output(&stdout)
}

fn parse_git_ahead_behind_output(stdout: &str) -> Option<(usize, usize)> {
    let mut parts = stdout.split_whitespace();
    let ahead = parts.next()?.parse().ok()?;
    let behind = parts.next()?.parse().ok()?;
    Some((ahead, behind))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::git::{
        git_space_metadata,
        test_support::{run_git, temp_test_dir, write_fake_tracked_repo},
    };

    #[cfg(target_os = "linux")]
    #[test]
    fn cache_key_from_space_preserves_non_utf8_checkout_path() {
        use std::os::unix::ffi::OsStringExt;

        let base = temp_test_dir("non-utf8-key");
        let root = base.join(std::ffi::OsString::from_vec(vec![
            b'r', b'e', b'p', b'o', 0x80,
        ]));
        write_fake_tracked_repo(&root);
        let space = git_space_metadata(&root).expect("Git metadata");

        assert_eq!(
            git_status_cache_key_for_space(&space),
            std::fs::canonicalize(&root).unwrap()
        );

        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn git_status_cache_key_ignores_invalid_git_marker() {
        let base = temp_test_dir("invalid-git-root");
        let cwd = base.join("workspace");
        std::fs::create_dir_all(base.join(".git")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();

        assert_eq!(git_status_cache_key(&cwd), None);

        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn non_git_refresh_reuses_cached_miss_without_rechecking_filesystem() {
        let root = temp_test_dir("cached-miss");
        let cwd = root.join("deep/nested");
        std::fs::create_dir_all(&cwd).unwrap();

        let (initial, cache_entry) = git_status_snapshot_for_cwd(&cwd, None);
        let cache_entry = cache_entry.expect("non-Git result should be cached");
        std::fs::remove_dir_all(&root).unwrap();

        let (cached, update) = git_status_snapshot_for_cwd(&cwd, Some(&cache_entry));

        assert_eq!(cached, initial);
        assert_eq!(update, Some(cache_entry));
    }

    #[test]
    fn expired_non_git_cache_detects_repository_created_in_place() {
        let root = temp_test_dir("expired-miss");
        let (_, cache_entry) = git_status_snapshot_for_cwd(&root, None);
        let mut cache_entry = cache_entry.expect("non-Git result should be cached");
        cache_entry.retry_after = Some(Instant::now() - Duration::from_secs(1));
        write_fake_tracked_repo(&root);

        let (snapshot, update) = git_status_snapshot_for_cwd(&root, Some(&cache_entry));

        assert_eq!(snapshot.branch.as_deref(), Some("main"));
        assert!(update.is_some_and(|entry| entry.fingerprint.is_some()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cached_repo_identity_clears_when_head_disappears() {
        let root = temp_test_dir("missing-head");
        write_fake_tracked_repo(&root);
        let (_, cached) = git_status_snapshot_for_cwd(&root, None);
        std::fs::remove_file(root.join(".git/HEAD")).unwrap();

        let (snapshot, _) = git_status_snapshot_for_cwd(&root, cached.as_ref());

        assert_eq!(snapshot.space, None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn branch_only_refresh_skips_ahead_behind_cache_work() {
        let root = temp_test_dir("branch-only");
        write_fake_tracked_repo(&root);

        let (snapshot, update) = git_status_snapshot_for_cwd_with_demand(
            &root,
            None,
            GitStatusRefreshDemand {
                branch: true,
                ahead_behind: false,
            },
        );

        assert_eq!(snapshot.branch.as_deref(), Some("main"));
        assert_eq!(snapshot.ahead_behind, None);
        assert!(update.is_some_and(|entry| entry.fingerprint.is_some()));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn git_status_reuses_cached_ahead_behind_when_fingerprint_matches() {
        let root = temp_test_dir("cache-hit");
        write_fake_tracked_repo(&root);
        let fingerprint = git_status_fingerprint(&root).unwrap();
        let cached = GitStatusCacheEntry {
            fingerprint: Some(fingerprint),
            retry_after: None,
            snapshot: WorkspaceGitStatusSnapshot {
                auto_label: "repo".into(),
                branch: Some("main".into()),
                ahead_behind: Some((2, 1)),
                space: git_space_metadata(&root),
            },
        };

        let (snapshot, update) = git_status_snapshot_for_cwd(&root, Some(&cached));

        assert_eq!(snapshot.branch.as_deref(), Some("main"));
        assert_eq!(snapshot.ahead_behind, Some((2, 1)));
        assert_eq!(update.unwrap().snapshot.ahead_behind, Some((2, 1)));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn git_status_does_not_reuse_cache_when_branch_changes_at_same_oid() {
        let root = temp_test_dir("branch-switch");
        write_fake_tracked_repo(&root);
        let fingerprint = git_status_fingerprint(&root).unwrap();
        let cached = GitStatusCacheEntry {
            fingerprint: Some(fingerprint),
            retry_after: None,
            snapshot: WorkspaceGitStatusSnapshot {
                auto_label: "repo".into(),
                branch: Some("main".into()),
                ahead_behind: Some((4, 0)),
                space: git_space_metadata(&root),
            },
        };
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/feature\n").unwrap();
        std::fs::write(
            root.join(".git/refs/heads/feature"),
            "1111111111111111111111111111111111111111\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".git/config"),
            "[branch \"feature\"]\n\tremote = origin\n\tmerge = refs/heads/main\n",
        )
        .unwrap();

        let (snapshot, _) = git_status_snapshot_for_cwd(&root, Some(&cached));

        assert_eq!(snapshot.branch.as_deref(), Some("feature"));
        assert_eq!(snapshot.ahead_behind, None);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn git_status_clears_ahead_behind_when_upstream_is_unset() {
        let root = temp_test_dir("upstream-unset");
        write_fake_tracked_repo(&root);
        let fingerprint = git_status_fingerprint(&root).unwrap();
        let cached = GitStatusCacheEntry {
            fingerprint: Some(fingerprint),
            retry_after: None,
            snapshot: WorkspaceGitStatusSnapshot {
                auto_label: "repo".into(),
                branch: Some("main".into()),
                ahead_behind: Some((0, 3)),
                space: git_space_metadata(&root),
            },
        };
        std::fs::write(root.join(".git/config"), "").unwrap();

        let (snapshot, _) = git_status_snapshot_for_cwd(&root, Some(&cached));

        assert_eq!(snapshot.branch.as_deref(), Some("main"));
        assert_eq!(snapshot.ahead_behind, None);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn git_status_rebuilds_config_when_missing_include_appears() {
        let root = temp_test_dir("include-appears");
        write_fake_tracked_repo(&root);
        std::fs::write(
            root.join(".git/config"),
            "[branch \"main\"]\n\tremote = origin\n\tmerge = refs/heads/main\n[include]\n\tpath = branch.cfg\n",
        )
        .unwrap();
        let (_, cached) = git_status_snapshot_for_cwd(&root, None);
        std::fs::write(
            root.join(".git/branch.cfg"),
            "[branch \"main\"]\n\tremote = fork\n\tmerge = refs/heads/main\n",
        )
        .unwrap();

        let (_, updated) = git_status_snapshot_for_cwd(&root, cached.as_ref());

        let upstream = updated.unwrap().fingerprint.unwrap().upstream.unwrap();
        assert_eq!(upstream.remote, "fork");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn linked_checkout_batch_refreshes_packed_refs_and_respects_loose_overrides() {
        let (base, repo, checkout) =
            crate::workspace::git::test_support::create_repo_with_linked_worktree("shared-packed");
        let repo = std::fs::canonicalize(repo).unwrap();
        let checkout = std::fs::canonicalize(checkout).unwrap();
        let branch = git_symbolic_head_full(&repo).unwrap();
        let branch = branch.strip_prefix("refs/heads/").unwrap();
        let first = git_rev_parse_verify(&repo, "HEAD").unwrap();
        run_git(
            &checkout,
            &["commit", "--quiet", "--allow-empty", "-m", "second"],
        );
        let second = git_rev_parse_verify(&checkout, "HEAD").unwrap();
        for (branch, upstream) in [(branch, "first"), ("testr56", "second")] {
            run_git(
                &repo,
                &["config", &format!("branch.{branch}.remote"), "origin"],
            );
            run_git(
                &repo,
                &[
                    "config",
                    &format!("branch.{branch}.merge"),
                    &format!("refs/heads/{upstream}"),
                ],
            );
        }
        let packed_path = repo.join(".git/packed-refs");
        std::fs::write(
            &packed_path,
            format!("{first} refs/remotes/origin/first\n{first} refs/remotes/origin/second\n"),
        )
        .unwrap();

        let refresh = |packed: &mut PackedRefsCache, cached: &[StatusUpdate]| {
            git_status_snapshots_for_cwds(
                [repo.as_path(), checkout.as_path()]
                    .into_iter()
                    .enumerate()
                    .map(|(i, cwd)| (cwd, cached.get(i).and_then(|update| update.1.as_ref()))),
                GitStatusRefreshDemand::ALL,
                packed,
            )
        };
        let mut packed = PackedRefsCache::default();
        let initial = refresh(&mut packed, &[]);
        assert_eq!(initial[0].0.ahead_behind, Some((0, 0)));
        assert_eq!(initial[1].0.ahead_behind, Some((1, 0)));

        let loose = repo.join(".git/refs/remotes/origin/second");
        std::fs::create_dir_all(loose.parent().unwrap()).unwrap();
        std::fs::write(&loose, " \n").unwrap();
        let broken = refresh(&mut packed, &initial);
        assert_eq!(broken[0].0.ahead_behind, Some((0, 0)));
        assert_eq!(broken[1].0.ahead_behind, None);

        std::fs::write(&loose, format!("{second}\n")).unwrap();
        std::fs::write(
            &packed_path,
            format!("{second} refs/remotes/origin/first\n{first} refs/remotes/origin/second\n"),
        )
        .unwrap();
        let moved = refresh(&mut packed, &broken);
        assert_eq!(moved[0].0.ahead_behind, Some((0, 1)));
        assert_eq!(moved[1].0.ahead_behind, Some((0, 0)));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn git_status_fingerprint_reads_packed_refs() {
        let root = temp_test_dir("packed-refs");
        write_fake_tracked_repo(&root);
        std::fs::remove_file(root.join(".git/refs/remotes/origin/main")).unwrap();
        std::fs::write(
            root.join(".git/packed-refs"),
            "# pack-refs with: peeled fully-peeled sorted\n2222222222222222222222222222222222222222 refs/remotes/origin/main\n",
        )
        .unwrap();

        let fingerprint = git_status_fingerprint(&root).unwrap();

        assert_eq!(
            fingerprint.upstream.unwrap().oid.as_deref(),
            Some("2222222222222222222222222222222222222222")
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn linked_worktree_refresh_keeps_checkout_name_as_auto_label() {
        let (base, _, checkout) =
            crate::workspace::git::test_support::create_repo_with_linked_worktree(
                "linked-refresh-label",
            );

        let (snapshot, _) = git_status_snapshot_for_cwd(&checkout, None);

        assert_eq!(
            snapshot.auto_label,
            checkout.file_name().unwrap().to_str().unwrap()
        );

        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn git_status_cache_key_is_per_linked_worktree_checkout() {
        let base = temp_test_dir("linked-worktree-keys");
        let common_dir = base.join("repo/.git");
        let worktree_one = base.join("one");
        let worktree_two = base.join("two");
        let git_dir_one = common_dir.join("worktrees/one");
        let git_dir_two = common_dir.join("worktrees/two");
        std::fs::create_dir_all(&git_dir_one).unwrap();
        std::fs::create_dir_all(&git_dir_two).unwrap();
        std::fs::create_dir_all(&worktree_one).unwrap();
        std::fs::create_dir_all(&worktree_two).unwrap();
        std::fs::write(
            worktree_one.join(".git"),
            format!("gitdir: {}\n", git_dir_one.display()),
        )
        .unwrap();
        std::fs::write(
            worktree_two.join(".git"),
            format!("gitdir: {}\n", git_dir_two.display()),
        )
        .unwrap();
        std::fs::write(git_dir_one.join("HEAD"), "ref: refs/heads/one\n").unwrap();
        std::fs::write(git_dir_two.join("HEAD"), "ref: refs/heads/two\n").unwrap();

        assert_ne!(
            git_status_cache_key(&worktree_one),
            git_status_cache_key(&worktree_two)
        );

        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn git_status_fingerprint_reads_reftable_branch_identity() {
        let root = temp_test_dir("reftable-fingerprint");
        let root_arg = root.to_string_lossy().to_string();
        let output = std::process::Command::new("git")
            .args(["init", "--ref-format=reftable", "-b", "main", &root_arg])
            .output()
            .unwrap();
        if !output.status.success() {
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        run_git(&root, &["config", "user.email", "herdr@example.invalid"]);
        run_git(&root, &["config", "user.name", "Herdr Test"]);
        run_git(&root, &["commit", "--allow-empty", "-m", "initial"]);

        let fingerprint = git_status_fingerprint(&root).unwrap();

        assert_eq!(
            fingerprint.head,
            GitHeadIdentity::Branch {
                full_ref: "refs/heads/main".into(),
                short_name: "main".into(),
                oid: git_rev_parse_verify(&root, "HEAD"),
            }
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn git_status_recomputes_ahead_behind_when_head_moves() {
        let base = temp_test_dir("head-moves");
        let remote = base.join("remote.git");
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let remote_arg = remote.to_string_lossy().to_string();
        run_git(&base, &["init", "--bare", &remote_arg]);
        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.email", "herdr@example.invalid"]);
        run_git(&repo, &["config", "user.name", "Herdr Test"]);
        run_git(&repo, &["commit", "--allow-empty", "-m", "initial"]);
        run_git(&repo, &["branch", "-M", "main"]);
        run_git(&repo, &["remote", "add", "origin", &remote_arg]);
        run_git(&repo, &["push", "-u", "origin", "main"]);

        let (initial, cache_entry) = git_status_snapshot_for_cwd(&repo, None);
        assert_eq!(initial.ahead_behind, Some((0, 0)));
        run_git(&repo, &["commit", "--allow-empty", "-m", "ahead"]);

        let (updated, _) = git_status_snapshot_for_cwd(&repo, cache_entry.as_ref());

        assert_eq!(updated.branch.as_deref(), Some("main"));
        assert_eq!(updated.ahead_behind, Some((1, 0)));

        std::fs::remove_dir_all(base).unwrap();
    }
}
