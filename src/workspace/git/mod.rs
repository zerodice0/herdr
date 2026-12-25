mod config;
#[cfg(test)]
mod config_tests;
mod discovery;
mod status;
#[cfg(test)]
pub(super) mod test_support;

#[cfg(test)]
pub(crate) use self::status::git_status_snapshot_for_cwd_with_demand;
pub(crate) use self::{
    discovery::{automatic_workspace_label, PackedRefsCache},
    status::git_status_snapshots_for_cwds,
};

pub use self::{
    discovery::{
        derive_label_from_cwd, fallback_label_from_cwd, git_branch, git_space_metadata,
        GitSpaceMetadata,
    },
    status::{
        git_status_cache_key, git_status_cache_key_for_space, GitStatusCacheEntry,
        GitStatusRefreshDemand,
    },
};
