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

#[derive(Debug)]
pub enum SourceChange {
    Path(PathBuf, PathChange),
    Audit,
    WatchLost,
}

pub struct SourceWatcher {
    _watcher: RecommendedWatcher,
}

impl SourceWatcher {
    pub fn start(
        root: &Path,
        accepts: impl Fn(&Path) -> bool + Send + 'static,
        emit: impl Fn(SourceChange) + Send + 'static,
    ) -> notify::Result<Self> {
        let root_path = root.to_owned();
        let git_exclude = root.join(".git/info/exclude");
        let mut watcher = RecommendedWatcher::new(
            move |result: notify::Result<Event>| {
                let event = match result {
                    Ok(event) if !event.need_rescan() => event,
                    Ok(_) => {
                        emit(SourceChange::WatchLost);
                        return;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "native file watch failed");
                        emit(SourceChange::WatchLost);
                        return;
                    }
                };
                let tree = matches!(
                    event.kind,
                    EventKind::Any
                        | EventKind::Create(
                            CreateKind::Any | CreateKind::Folder | CreateKind::Other
                        )
                        | EventKind::Remove(
                            RemoveKind::Any | RemoveKind::Folder | RemoveKind::Other
                        )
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
                    if path == git_exclude {
                        emit(SourceChange::Path(root_path.clone(), PathChange::Tree));
                    } else if !path.strip_prefix(&root_path).is_ok_and(&accepts) {
                        continue;
                    } else if path
                        .file_name()
                        .is_some_and(|name| name == ".gitignore" || name == ".ignore")
                    {
                        if let Some(parent) = path.parent() {
                            emit(SourceChange::Path(parent.to_owned(), PathChange::Tree));
                        }
                    } else if tree {
                        emit(SourceChange::Path(path, PathChange::Tree));
                    } else if path.extension().is_some_and(|ext| ext == "java") {
                        emit(SourceChange::Path(path, PathChange::File));
                    }
                }
            },
            Config::default().with_follow_symlinks(false),
        )?;
        watcher.watch(root, RecursiveMode::Recursive)?;
        Ok(Self { _watcher: watcher })
    }
}
