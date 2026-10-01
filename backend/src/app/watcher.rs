use crate::{AppState, Paths};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub(super) async fn watch_configuration(watcher_state: Arc<AppState>) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    let mut modified: Option<Vec<(PathBuf, Option<std::time::SystemTime>, u64)>> = None;
    loop {
        tokio::select! {_=watcher_state.shutdown.cancelled()=>break,_=interval.tick()=>{}}
        let paths = watcher_state.paths.clone();
        let Ok(current) =
            tokio::task::spawn_blocking(move || configuration_signature(&paths)).await
        else {
            continue;
        };
        if let Some(previous) = modified.replace(current.clone()) {
            if previous == current {
                continue;
            }
            if previous.first() != current.first()
                && let Err(error) = watcher_state.config.reload()
            {
                tracing::warn!(%error,"Settings reload rejected; retaining active state");
            }
            if previous.get(1) != current.get(1)
                && let Err(error) = watcher_state.mcp.initialize().await
            {
                tracing::warn!(%error,"MCP reload rejected; retaining active state");
                continue;
            }
            if previous.get(1..) != current.get(1..)
                && let Err(error) = watcher_state.tools.initialize().await
            {
                tracing::warn!(%error,"Tool reload rejected; retaining active state");
            }
        }
    }
}
fn configuration_signature(paths: &Paths) -> Vec<(PathBuf, Option<std::time::SystemTime>, u64)> {
    fn entry(path: &Path) -> (PathBuf, Option<std::time::SystemTime>, u64) {
        let metadata = fs::metadata(path).ok();
        (
            path.to_path_buf(),
            metadata.as_ref().and_then(|m| m.modified().ok()),
            metadata.map_or(0, |m| m.len()),
        )
    }
    let mut files = vec![
        entry(&paths.settings_path),
        entry(&paths.mcp_config_path),
        entry(&paths.tooling_config_path),
    ];
    let mut packs = Vec::new();
    for root in [&paths.system_toolpacks_dir, &paths.user_toolpacks_dir] {
        packs.extend(
            walkdir::WalkDir::new(root)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|file| {
                    file.file_type().is_file()
                        && file.path().extension().is_some_and(|ext| ext == "json")
                })
                .map(|file| entry(file.path())),
        );
    }
    packs.sort_by(|a, b| a.0.cmp(&b.0));
    files.extend(packs);
    files
}
