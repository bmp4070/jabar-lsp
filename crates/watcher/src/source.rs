//! Source changes reach the native writer directly so they can be applied
//! while compiler shard generation is still in progress.

use notify::{
    Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind},
};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PathChange {
    File,
    Priority,
    /// A folder or a path whose type may have changed, including rename endpoints.
    Tree,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SourceChange {
    Path(PathBuf, PathChange),
    Audit,
    Recovery,
    WatchLost,
}

pub struct SourceWatcher {
    watcher: RecommendedWatcher,
    #[cfg(target_os = "linux")]
    directories: std::collections::BTreeMap<PathBuf, bool>,
}

impl SourceWatcher {
    pub fn start(
        root: &Path,
        accepts: impl Fn(&Path) -> bool + Send + 'static,
        emit: impl Fn(SourceChange) + Send + 'static,
    ) -> notify::Result<Self> {
        let root_path = root.to_owned();
        let watcher = RecommendedWatcher::new(
            move |result: notify::Result<Event>| match result {
                Ok(event) => dispatch(&root_path, &accepts, &emit, event),
                Err(error) => {
                    tracing::warn!(%error, "native file watch failed");
                    emit(SourceChange::WatchLost);
                }
            },
            Config::default().with_follow_symlinks(false),
        )?;
        let mut source = Self {
            watcher,
            #[cfg(target_os = "linux")]
            directories: Default::default(),
        };
        #[cfg(target_os = "linux")]
        source.watch_directory(root)?;
        #[cfg(not(target_os = "linux"))]
        source.watcher.watch(root, RecursiveMode::Recursive)?;
        Ok(source)
    }

    // Recursive inotify registration walks excluded trees before the callback
    // can filter them. Register each directory as the source walker enters it.
    #[cfg(target_os = "linux")]
    pub fn watch_directory(&mut self, path: &Path) -> notify::Result<()> {
        if let Some(seen) = self.directories.get_mut(path) {
            *seen = true;
        } else {
            self.watcher.watch(path, RecursiveMode::NonRecursive)?;
            self.directories.insert(path.to_owned(), true);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn begin_discovery(&mut self) {
        for seen in self.directories.values_mut() {
            *seen = false;
        }
    }

    #[cfg(target_os = "linux")]
    pub fn finish_discovery(&mut self) {
        // A root ignore-rule change can exclude previously watched directories.
        self.directories.retain(|dir, seen| {
            if !*seen {
                unwatch(&mut self.watcher, dir);
            }
            *seen
        });
    }

    #[cfg(target_os = "linux")]
    pub fn forget_tree(&mut self, path: &Path) {
        // A moved directory's descriptor follows the inode, not its old path.
        let removed: Vec<_> = self
            .directories
            .range(path.to_owned()..)
            .take_while(|(dir, _)| dir.starts_with(path))
            .map(|(dir, _)| dir.clone())
            .collect();
        for dir in removed {
            self.directories.remove(&dir);
            unwatch(&mut self.watcher, &dir);
        }
    }
}

#[cfg(target_os = "linux")]
fn unwatch(watcher: &mut RecommendedWatcher, dir: &Path) {
    // inotify may already have removed a deleted directory.
    if let Err(error) = watcher.unwatch(dir)
        && !matches!(error.kind, notify::ErrorKind::WatchNotFound)
    {
        tracing::debug!(%error, "failed to remove directory watch");
    }
}

fn dispatch(
    root: &Path,
    accepts: &impl Fn(&Path) -> bool,
    emit: &impl Fn(SourceChange),
    event: Event,
) {
    let rescan = event.need_rescan();
    if rescan && event.paths.is_empty() {
        emit(SourceChange::Recovery);
        return;
    }
    let tree = rescan
        || matches!(
            event.kind,
            EventKind::Any
                | EventKind::Create(CreateKind::Any | CreateKind::Folder | CreateKind::Other)
                | EventKind::Remove(RemoveKind::Any | RemoveKind::Folder | RemoveKind::Other)
                | EventKind::Modify(ModifyKind::Any | ModifyKind::Name(_))
        );
    if !tree
        && !matches!(
            event.kind,
            EventKind::Create(_)
                | EventKind::Remove(_)
                | EventKind::Modify(_)
                | EventKind::Access(AccessKind::Close(AccessMode::Write))
        )
    {
        return;
    }
    for path in event.paths {
        if rescan && path == root {
            emit(SourceChange::Recovery);
        } else if path.ends_with(".git/info/exclude") && path == root.join(".git/info/exclude") {
            emit(SourceChange::Path(root.to_owned(), PathChange::Tree));
        } else if !path.strip_prefix(root).is_ok_and(accepts) {
            continue;
        } else if path.file_name().is_some_and(|name| name == ".gitignore" || name == ".ignore") {
            if let Some(parent) = path.parent() {
                emit(SourceChange::Path(parent.to_owned(), PathChange::Tree));
            }
        } else if tree {
            emit(SourceChange::Path(path, PathChange::Tree));
        } else if path.extension().is_some_and(|ext| ext == "java") {
            emit(SourceChange::Path(path, PathChange::File));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::Flag;

    #[test]
    fn rescan_filters_excluded_paths_and_preserves_scope() {
        let root = Path::new("/repo");
        let changes = std::cell::RefCell::new(Vec::new());
        let rescan = |event| {
            dispatch(
                root,
                &|path| !path.starts_with("build"),
                &|change| changes.borrow_mut().push(change),
                event,
            );
        };
        let missed = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        rescan(missed.clone().add_path(root.join("build/classes")));
        assert!(changes.borrow().is_empty());
        rescan(missed.clone().add_path(root.join("src")));
        rescan(missed);
        assert_eq!(
            changes.into_inner(),
            [SourceChange::Path(root.join("src"), PathChange::Tree), SourceChange::Recovery]
        );
    }
}
