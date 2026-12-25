use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::api::schema::{InstalledPluginInfo, PluginManifestLinkHandler, PLUGIN_HOOK_EVENT_KINDS};
use crate::app::state::InstalledPluginRegistry;
use crate::persist::plugin_registry::{CachedRegistry, MANIFEST_UNAVAILABLE_WARNING_PREFIX};
use crate::platform::FileStamp;
use crate::plugin_installations::{retain_registered, Leases};

use super::manifest::{
    effective_platforms, ensure_platform_supported, parse_plugin_manifest,
    resolve_plugin_manifest_path, ParsedManifest,
};
use super::plugin_manifest_available;

#[derive(Default)]
pub(crate) struct PluginRegistryCache {
    registry: CachedRegistry,
    manifests: HashMap<String, CachedManifest>,
}

impl PluginRegistryCache {
    pub(super) fn refresh(
        &mut self,
        leases: &mut Leases,
        plugins: &mut PluginState,
        verify_paths: bool,
    ) -> std::io::Result<()> {
        let now = SystemTime::now();
        let registry_changed = self
            .registry
            .refresh(now, |entries| retain_registered(leases, entries))?;
        let mut changed = registry_changed;
        if registry_changed {
            let mut previous = std::mem::take(&mut self.manifests);
            for entry in self.registry.entries() {
                self.manifests
                    .entry(entry.manifest_path.clone())
                    .or_insert_with(|| {
                        let path = Path::new(&entry.manifest_path);
                        match previous.remove(&entry.manifest_path) {
                            Some(mut cached) => {
                                cached.refresh(path, now, verify_paths);
                                cached
                            }
                            None => CachedManifest::read(path, now),
                        }
                    });
            }
        } else {
            for (path, cached) in &mut self.manifests {
                changed |= cached.refresh(Path::new(path), now, verify_paths);
            }
        }
        if changed || plugins.dispatch.is_none() {
            self.rebuild(plugins);
        }
        Ok(())
    }

    pub(super) fn verify_manifest_paths(&mut self, plugins: &mut PluginState) {
        let mut changed = false;
        let now = SystemTime::now();
        for (path, manifest) in &mut self.manifests {
            changed |= manifest.refresh(Path::new(path), now, true);
        }
        if changed {
            self.rebuild(plugins);
        }
    }

    fn rebuild(&self, plugins: &mut PluginState) {
        let mut entries = HashMap::with_capacity(self.registry.entries().len());
        let mut patterns = HashMap::new();
        for registered in self.registry.entries() {
            let entry = match &self.manifests[&registered.manifest_path].parsed {
                Ok(manifest) => {
                    let mut entry = manifest.plugin.clone();
                    entry.enabled = registered.enabled;
                    entry.source = registered.source.clone();
                    patterns.insert(manifest.plugin.plugin_id.as_str(), &manifest.link_patterns);
                    entry
                }
                Err((_, message)) => {
                    let mut entry = registered.clone();
                    entry.warnings =
                        vec![format!("{MANIFEST_UNAVAILABLE_WARNING_PREFIX}{message}")];
                    entry
                }
            };
            // Preserve the last entry when manifests declare duplicate plugin IDs.
            entries.insert(entry.plugin_id.clone(), entry);
        }
        let dispatch = DispatchIndex::new(&entries, |plugin, index| {
            patterns.get(plugin.plugin_id.as_str())?.get(index).cloned()
        });
        *plugins = PluginState {
            entries,
            dispatch: Some(dispatch),
        };
    }
}

type ManifestResult = Result<ParsedManifest, (&'static str, String)>;

struct CachedManifest {
    canonical_path: Option<PathBuf>,
    stamp: Option<FileStamp>,
    parsed: ManifestResult,
}

impl CachedManifest {
    fn read(path: &Path, now: SystemTime) -> Self {
        let (path, stamp) = Self::inspect(path, now);
        Self::parse(path, stamp)
    }

    fn refresh(&mut self, path: &Path, now: SystemTime, verify_path: bool) -> bool {
        // A retargeted symlink to the same inode cannot change hook or link
        // eligibility, but can change the plugin root. On dispatch misses only
        // check identity; verify canonical paths before exposing or using them.
        if !verify_path
            && self.stamp.as_ref().is_some_and(|cached| {
                FileStamp::of(path).is_ok_and(|stamp| &stamp == cached && stamp.is_settled(now))
            })
        {
            return false;
        }
        let (path, stamp) = Self::inspect(path, now);
        if stamp.is_some()
            && stamp == self.stamp
            && path.as_ref().ok() == self.canonical_path.as_ref()
        {
            return false;
        }
        let next = Self::parse(path, stamp);
        let changed = match (&self.parsed, &next.parsed) {
            (Ok(previous), Ok(next)) => previous.plugin != next.plugin,
            (Err(previous), Err(next)) => previous != next,
            _ => true,
        };
        *self = next;
        changed
    }

    fn inspect(
        path: &Path,
        now: SystemTime,
    ) -> (Result<PathBuf, (&'static str, String)>, Option<FileStamp>) {
        let path = resolve_plugin_manifest_path(path);
        let stamp = path
            .as_ref()
            .ok()
            .and_then(|path| FileStamp::of(path).ok())
            .filter(|stamp| stamp.is_file && stamp.is_settled(now));
        (path, stamp)
    }

    fn parse(path: Result<PathBuf, (&'static str, String)>, stamp: Option<FileStamp>) -> Self {
        match path {
            Ok(path) => {
                let parsed = parse_plugin_manifest(&path);
                // A read failure can be transient even if the file's metadata stays the same.
                let stamp = if matches!(&parsed, Err(("plugin_manifest_read_failed", _))) {
                    None
                } else {
                    stamp
                };
                Self {
                    canonical_path: Some(path),
                    stamp,
                    parsed,
                }
            }
            Err(error) => Self {
                canonical_path: None,
                stamp: None,
                parsed: Err(error),
            },
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct PluginState {
    entries: InstalledPluginRegistry,
    dispatch: Option<DispatchIndex>,
}

impl Deref for PluginState {
    type Target = InstalledPluginRegistry;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl DerefMut for PluginState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.dispatch = None;
        &mut self.entries
    }
}

impl PluginState {
    pub(super) fn ensure_dispatch_index(&mut self) {
        // Nonpersistent apps have entries but no parsed on-disk snapshot.
        self.dispatch.get_or_insert_with(|| {
            DispatchIndex::new(&self.entries, |plugin, index| {
                regex::Regex::new(&plugin.link_handlers[index].pattern).ok()
            })
        });
    }

    pub(super) fn has_event_hooks(&self, event: &str) -> bool {
        self.dispatch
            .as_ref()
            .is_some_and(|index| index.hooks.contains_key(event))
    }

    pub(super) fn event_hooks(&self, event: &str) -> Option<EventHooks> {
        self.dispatch.as_ref()?.hooks.get(event).cloned()
    }

    pub(super) fn has_link_handler(&self, url: &str) -> bool {
        self.matching_link(url).is_some()
    }

    pub(super) fn find_link_handler(
        &mut self,
        url: &str,
    ) -> Option<(InstalledPluginInfo, PluginManifestLinkHandler)> {
        self.ensure_dispatch_index();
        let link = self.matching_link(url)?;
        let plugin = &self.entries[&link.plugin_id];
        Some((plugin.clone(), plugin.link_handlers[link.index].clone()))
    }

    fn matching_link(&self, url: &str) -> Option<&IndexedLink> {
        self.dispatch
            .as_ref()?
            .links
            .iter()
            .find(|link| link.pattern.is_match(url))
    }
}

type EventHooks = Arc<[(String, usize)]>;

#[derive(Debug)]
struct IndexedLink {
    plugin_id: String,
    index: usize,
    pattern: regex::Regex,
}

#[derive(Debug)]
struct DispatchIndex {
    hooks: HashMap<&'static str, EventHooks>,
    links: Vec<IndexedLink>,
}

impl DispatchIndex {
    fn new(
        entries: &InstalledPluginRegistry,
        pattern: impl Fn(&InstalledPluginInfo, usize) -> Option<regex::Regex>,
    ) -> Self {
        let mut hooks: HashMap<_, Vec<_>> = HashMap::new();
        let mut links = Vec::new();
        for plugin in entries
            .values()
            .filter(|plugin| plugin.enabled && plugin_manifest_available(plugin))
        {
            for (index, hook) in plugin.events.iter().enumerate() {
                let Some(event) = PLUGIN_HOOK_EVENT_KINDS
                    .iter()
                    .map(|kind| kind.dot_name())
                    .find(|&event| event == hook.on)
                else {
                    continue;
                };
                if ensure_platform_supported(
                    effective_platforms(&hook.platforms, &plugin.platforms),
                    event,
                )
                .is_ok()
                {
                    hooks
                        .entry(event)
                        .or_default()
                        .push((plugin.plugin_id.clone(), index));
                }
            }
            for (index, handler) in plugin.link_handlers.iter().enumerate() {
                if ensure_platform_supported(
                    effective_platforms(&handler.platforms, &plugin.platforms),
                    &handler.id,
                )
                .is_err()
                {
                    continue;
                }
                let Some(action) = plugin
                    .actions
                    .iter()
                    .find(|action| action.id == handler.action)
                else {
                    continue;
                };
                if ensure_platform_supported(
                    effective_platforms(&action.platforms, &plugin.platforms),
                    &action.id,
                )
                .is_err()
                {
                    continue;
                }
                if let Some(pattern) = pattern(plugin, index) {
                    links.push(IndexedLink {
                        plugin_id: plugin.plugin_id.clone(),
                        index,
                        pattern,
                    });
                }
            }
        }
        links.sort_unstable_by(|left, right| {
            left.plugin_id
                .cmp(&right.plugin_id)
                .then(left.index.cmp(&right.index))
        });
        Self {
            hooks: hooks
                .into_iter()
                .map(|(event, hooks)| (event, hooks.into()))
                .collect(),
            links,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    const MANIFEST: &str = r#"
id = "example.alias"
name = "Alias test"
version = "1.0.0"
min_herdr_version = "0.6.10"
platforms = ["linux", "macos", "windows"]

[[actions]]
id = "open"
title = "Open"
command = ["true"]

[[link_handlers]]
id = "handler"
title = "Handler"
pattern = "^https://example\\.com"
action = "open"
"#;

    #[test]
    fn canonical_path_is_rechecked_before_dispatch_even_for_the_same_inode() {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("herdr-plugin-alias-{}-{id}", std::process::id()));
        let first = base.join("first");
        let second = base.join("second");
        let alias = base.join("manifest.toml");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let first_manifest = first.join("herdr-plugin.toml");
        let second_manifest = second.join("herdr-plugin.toml");
        std::fs::write(&first_manifest, MANIFEST).unwrap();
        std::fs::hard_link(&first_manifest, &second_manifest).unwrap();
        std::os::unix::fs::symlink(&first_manifest, &alias).unwrap();

        let now = || SystemTime::now() + Duration::from_secs(5);
        let mut cached = CachedManifest::read(&alias, now());
        assert_eq!(
            cached.parsed.as_ref().unwrap().plugin.plugin_root,
            first.canonicalize().unwrap().display().to_string()
        );

        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&second_manifest, &alias).unwrap();
        cached.refresh(&alias, now(), false);
        cached.refresh(&alias, now(), true);
        let parsed = cached.parsed.as_ref().unwrap();
        assert_eq!(
            parsed.plugin.plugin_root,
            second.canonicalize().unwrap().display().to_string()
        );
        assert!(parsed.link_patterns[0].is_match("https://example.com"));

        std::fs::remove_dir_all(base).unwrap();
    }
}
