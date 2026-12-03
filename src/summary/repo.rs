use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Resolves each project and shared ancestor once, without invoking Git or reading its config.
#[derive(Default)]
pub(super) struct Resolver {
    cache: HashMap<PathBuf, Option<PathBuf>>,
}

impl Resolver {
    pub fn resolve(&mut self, project: &Path) -> Option<PathBuf> {
        let mut visited = Vec::new();
        let mut result = None;
        let mut resolved = false;
        for directory in project.ancestors().take(64) {
            if let Some(cached) = self.cache.get(directory) {
                result = cached.clone();
                resolved = true;
                break;
            }
            visited.push(directory.to_path_buf());
            let marker = directory.join(".git");
            if marker.exists() {
                result = common_root(&marker, directory);
                resolved = true;
                break;
            }
        }
        if resolved || visited.last().is_some_and(|path| path.parent().is_none()) {
            for directory in visited {
                self.cache.insert(directory, result.clone());
            }
        } else {
            self.cache.insert(project.to_path_buf(), None);
        }
        result
    }
}

fn common_root(marker: &Path, checkout: &Path) -> Option<PathBuf> {
    let git_dir = if marker.is_dir() {
        marker.to_path_buf()
    } else {
        let contents = read_small(marker)?;
        let target = contents.trim().strip_prefix("gitdir:")?.trim();
        if target.is_empty() {
            return None;
        }
        checkout.join(target)
    };
    let common_file = git_dir.join("commondir");
    let common = if common_file.exists() {
        let contents = read_small(&common_file)?;
        let target = contents.trim();
        if target.is_empty() {
            return None;
        }
        git_dir.join(target)
    } else {
        git_dir
    };
    let common = common.canonicalize().ok()?;
    if !common.is_dir() {
        return None;
    }
    if common.file_name().is_some_and(|name| name == ".git") {
        common.parent().map(Path::to_path_buf)
    } else {
        Some(common)
    }
}

fn read_small(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > 8192 {
        return None;
    }
    let mut contents = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(8193)
        .read_to_string(&mut contents)
        .ok()?;
    (contents.len() <= 8192).then_some(contents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn linked_worktrees_and_subdirectories_share_the_main_repository() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        let tree = dir.path().join("feature");
        fs::create_dir_all(main.join(".git/worktrees/feature")).unwrap();
        fs::create_dir_all(main.join("src/nested")).unwrap();
        fs::create_dir_all(tree.join("src")).unwrap();
        fs::write(
            tree.join(".git"),
            "gitdir: ../main/.git/worktrees/feature\n",
        )
        .unwrap();
        fs::write(main.join(".git/worktrees/feature/commondir"), "../..\n").unwrap();
        let mut resolver = Resolver::default();
        let expected = Some(main.canonicalize().unwrap());
        assert_eq!(resolver.resolve(&tree.join("src")), expected);
        assert_eq!(resolver.resolve(&main.join("src/nested")), expected);
    }

    #[test]
    fn nested_repositories_take_precedence_over_parent_repositories() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        let nested = parent.join("nested");
        fs::create_dir_all(parent.join(".git")).unwrap();
        fs::create_dir_all(nested.join(".git")).unwrap();
        let mut resolver = Resolver::default();
        assert_eq!(
            resolver.resolve(&parent),
            Some(parent.canonicalize().unwrap())
        );
        assert_eq!(
            resolver.resolve(&nested),
            Some(nested.canonicalize().unwrap())
        );
    }

    #[test]
    fn reaching_the_depth_limit_does_not_cache_unverified_ancestors_as_non_repositories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let mut deep = dir.path().to_path_buf();
        for _ in 0..80 {
            deep.push("x");
        }
        let nearer = deep.ancestors().nth(50).unwrap();
        let mut resolver = Resolver::default();
        assert_eq!(resolver.resolve(&deep), None);
        assert_eq!(
            resolver.resolve(nearer),
            Some(dir.path().canonicalize().unwrap())
        );
    }

    #[test]
    fn invalid_or_oversized_pointers_and_missing_repositories_are_safe() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".git"), "gitdir: \n").unwrap();
        assert_eq!(Resolver::default().resolve(dir.path()), None);
        fs::write(dir.path().join(".git"), "x".repeat(8193)).unwrap();
        assert_eq!(Resolver::default().resolve(dir.path()), None);
        fs::remove_file(dir.path().join(".git")).unwrap();
        let expected = Resolver::default().resolve(dir.path());
        assert_eq!(
            Resolver::default().resolve(&dir.path().join("missing")),
            expected
        );
    }
}
