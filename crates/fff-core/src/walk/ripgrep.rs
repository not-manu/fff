use crate::file_picker::FilePickerIgnoreOptions;
use crate::ignore::non_git_repo_overrides;
use crate::scm::is_metadata_path;
use crate::types::FileItem;
use crate::walk::{WalkIgnoreRules, WalkOutput};
use ignore::WalkBuilder;
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[tracing::instrument(skip_all, name = "ripgrep walker", level = "info")]
pub(crate) fn walk_collect_files(
    base_path: &Path,
    backend: Option<crate::scm::ScmBackend>,
    follow_symlinks: bool,
    threads: usize,
    synced_files_count: &Arc<AtomicUsize>,
    ignore_options: &FilePickerIgnoreOptions,
    _scope: Option<&Path>,
) -> crate::Result<WalkOutput> {
    let use_git = !ignore_options.disable_git;
    let use_non_git_defaults = backend.is_none() && use_git;
    let mut walk_builder = WalkBuilder::new(base_path);
    walk_builder
        // this is a very important guard for the user opening ~/ or other root non-git dir
        .hidden(use_non_git_defaults)
        .git_ignore(use_git)
        .git_exclude(use_git)
        .git_global(use_git)
        .ignore(!ignore_options.disable_ignore_files)
        .follow_links(follow_symlinks)
        .threads(threads);

    if !use_git {
        walk_builder.filter_entry(|entry| entry.file_name() != ".git");
    }

    if use_non_git_defaults
        && let Some(overrides) = non_git_repo_overrides(base_path)
    {
        walk_builder.overrides(overrides);
    }

    let walker = walk_builder.build_parallel();

    // Single lock for both collections: every entry is either a file or a
    // dir, so this keeps one mutex acquisition per entry.
    let collected =
        parking_lot::Mutex::new((Vec::<(FileItem, String)>::new(), Vec::<String>::new()));
    walker.run(|| {
        let collected = &collected;
        let counter = Arc::clone(synced_files_count);
        let base_path = base_path.to_path_buf();

        Box::new(move |result| {
            let Ok(entry) = result else {
                return ignore::WalkState::Continue;
            };

            if entry.file_type().is_some_and(|ft| ft.is_file()) {
                let path = entry.path();

                // Ignore walkers sometimes surface files inside `.git/`
                // when the base is itself a git repo — skip them.
                if is_metadata_path(path, backend) {
                    return ignore::WalkState::Continue;
                }

                let metadata = entry.metadata().ok();
                let (file_item, rel_path) =
                    FileItem::new_from_walk(path, &base_path, None, metadata.as_ref());

                collected.lock().0.push((file_item, rel_path));
                counter.fetch_add(1, Ordering::Relaxed);
            } else if entry.depth() > 0 && entry.file_type().is_some_and(|ft| ft.is_dir()) {
                let path = entry.path();
                if !is_metadata_path(path, backend)
                    && let Ok(rel) = path.strip_prefix(&base_path)
                {
                    let mut rel = crate::path_utils::to_canonical_slashes(&rel.to_string_lossy())
                        .into_owned();
                    rel.push('/');
                    collected.lock().1.push(rel);
                }
            }
            ignore::WalkState::Continue
        })
    });

    let (pairs, dirs) = collected.into_inner();
    Ok(WalkOutput {
        pairs,
        dirs,
        // Ripgrep lets .ignore re-include hidden entries in a non-Git root.
        ignore_rules: backend.is_none().then(|| WalkIgnoreRules {
            inner: walk_builder.build_matchers().pop().expect("one walk root"),
        }),
    })
}
