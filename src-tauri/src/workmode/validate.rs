use std::path::{Component, Path, PathBuf};

pub const MAX_OPS: usize = 500;

/// Joins `rel` onto `root` and rejects anything that would escape it — no `..` or `.`
/// components, no absolute paths, no symlink hops out of the tree. Called by the executor
/// immediately before every single filesystem operation, not just once at plan time, since
/// approval (Preview Mode) can happen arbitrarily long after the plan was generated.
pub fn resolve_within_root(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(format!("Refusing to touch an absolute path: {rel}"));
    }
    for comp in rel_path.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(format!("Refusing to touch a path with `..` or `.` segments: {rel}"));
        }
    }

    // Walk the path segment by segment so we catch a symlink at any ancestor, not just the leaf.
    let mut check = root.to_path_buf();
    for comp in rel_path.components() {
        check.push(comp);
        if check.exists() {
            let meta = std::fs::symlink_metadata(&check).map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() {
                return Err(format!("Refusing to follow a symlink: {}", check.display()));
            }
        }
    }

    let joined = root.join(rel_path);

    // Belt-and-suspenders: if the destination's parent already exists, canonicalize both
    // it and root and confirm the parent is still inside — covers a symlinked ancestor of
    // `root` itself resolving somewhere unexpected.
    if let Some(parent) = joined.parent() {
        if parent.exists() {
            let canon_root = root.canonicalize().map_err(|e| e.to_string())?;
            let canon_parent = parent.canonicalize().map_err(|e| e.to_string())?;
            if !canon_parent.starts_with(&canon_root) {
                return Err(format!("Path escapes the granted folder: {rel}"));
            }
        }
    }

    Ok(joined)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("luna_workmode_validate_{name}_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn accepts_a_normal_relative_path() {
        let root = temp_dir("ok");
        let resolved = resolve_within_root(&root, "Photos/img.jpg").unwrap();
        assert_eq!(resolved, root.join("Photos").join("img.jpg"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rejects_dot_dot_traversal() {
        let root = temp_dir("dotdot");
        assert!(resolve_within_root(&root, "../escape.txt").is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rejects_absolute_path() {
        let root = temp_dir("abs");
        assert!(resolve_within_root(&root, "/etc/passwd").is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn rejects_symlink_escape() {
        let root = temp_dir("symlink");
        let outside = temp_dir("symlink_outside");
        let link = root.join("escape_link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        assert!(resolve_within_root(&root, "escape_link/inside.txt").is_err());

        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }
}
