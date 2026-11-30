use std::path::{Path, PathBuf};

pub(crate) struct Instructions {
    root: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum InstructionsError {
    #[error("not found")]
    NotFound,
    #[error("invalid name: {0}")]
    InvalidName(String),
    #[error("path escapes agent root")]
    PathEscape,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl Instructions {
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn agent_root(&self, agent: &str) -> Result<PathBuf, InstructionsError> {
        validate_basename(agent)?;
        Ok(self.root.join(agent))
    }

    pub(crate) fn read(&self, agent: &str, rel_path: &str) -> Result<String, InstructionsError> {
        validate_relpath(rel_path)?;
        let agent_dir = self.agent_root(agent)?;
        let full = agent_dir.join(rel_path);
        let canonical = full.canonicalize().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => InstructionsError::NotFound,
            _ => InstructionsError::Io(e),
        })?;
        let canonical_root = agent_dir.canonicalize().map_err(InstructionsError::Io)?;
        if !canonical.starts_with(&canonical_root) {
            return Err(InstructionsError::PathEscape);
        }
        std::fs::read_to_string(&canonical).map_err(InstructionsError::Io)
    }

    pub(crate) fn list_tree(&self, agent: &str, cap: usize) -> Vec<String> {
        let agent_dir = match self.agent_root(agent) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        let canonical_root = match agent_dir.canonicalize() {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        collect_files(&canonical_root, &canonical_root, &mut out);
        out.sort();
        out.truncate(cap);
        out
    }
}

pub(crate) fn strip_frontmatter(input: &str) -> String {
    let after_bom = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let mut lines = after_bom.split_inclusive('\n');
    let is_delimiter = |line: &str| {
        let line = line.strip_suffix('\n').unwrap_or(line);
        line.strip_suffix('\r').unwrap_or(line) == "---"
    };
    match lines.next() {
        Some(first) if is_delimiter(first) => {}
        _ => return input.to_string(),
    }
    if lines.by_ref().any(is_delimiter) {
        return lines.collect();
    }
    input.to_string()
}

fn validate_basename(name: &str) -> Result<(), InstructionsError> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.starts_with('.') {
        return Err(InstructionsError::InvalidName(name.to_string()));
    }
    Ok(())
}

fn validate_relpath(rel: &str) -> Result<(), InstructionsError> {
    if rel.is_empty() || rel.starts_with('/') {
        return Err(InstructionsError::InvalidName(rel.to_string()));
    }
    for component in rel.split('/') {
        if component.is_empty() || component.contains('\\') || component.starts_with('.') {
            return Err(InstructionsError::InvalidName(rel.to_string()));
        }
    }
    Ok(())
}

pub(crate) fn slice_lines(body: &str, offset: Option<usize>, limit: Option<usize>) -> String {
    if offset.is_none() && limit.is_none() {
        return body.to_string();
    }
    page(body.lines().collect(), offset, limit).join("\n")
}

pub(crate) fn page<T>(items: Vec<T>, offset: Option<usize>, limit: Option<usize>) -> Vec<T> {
    let skip = offset.unwrap_or(1).saturating_sub(1);
    let take = limit.unwrap_or(usize::MAX);
    items.into_iter().skip(skip).take(take).collect()
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let path = entry.path();
        if file_type.is_dir() {
            collect_files(root, &path, out);
        } else if file_type.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                if let Some(s) = rel.to_str() {
                    out.push(s.to_string());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_doubles::write_md;

    #[test]
    fn validate_basename_rejects_path_separators() {
        assert!(validate_basename("foo/bar").is_err());
        assert!(validate_basename("foo\\bar").is_err());
    }

    #[test]
    fn read_returns_nested_path_body() {
        let tmp = tempfile::tempdir().unwrap();
        write_md(tmp.path(), "ag1/agents/team/scribe.md", "nested body");
        let instructions = Instructions::new(tmp.path());
        assert_eq!(
            instructions.read("ag1", "agents/team/scribe.md").unwrap(),
            "nested body"
        );
    }

    #[test]
    fn slice_lines_offset_and_limit_are_one_based_line_numbers() {
        let slice = slice_lines("l1\nl2\nl3\nl4\nl5\n", Some(2), Some(2));
        assert_eq!(slice, "l2\nl3");
    }

    #[test]
    fn read_rejects_parent_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("ag1")).unwrap();
        std::fs::write(tmp.path().join("outside.md"), "leaked").unwrap();
        let instructions = Instructions::new(tmp.path());
        let err = instructions.read("ag1", "../outside.md").unwrap_err();
        assert!(
            matches!(
                err,
                InstructionsError::PathEscape | InstructionsError::InvalidName(_)
            ),
            "a traversal path must be rejected as an escape, got {err:?}"
        );
    }

    #[test]
    fn read_rejects_symlink_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside.md");
        std::fs::write(&outside, "leaked").unwrap();
        let agents_dir = tmp.path().join("ag1/agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, agents_dir.join("evil.md")).unwrap();
        let instructions = Instructions::new(tmp.path());
        let err = instructions.read("ag1", "agents/evil.md").unwrap_err();
        assert!(
            matches!(err, InstructionsError::PathEscape),
            "a symlink escaping the root must be rejected, got {err:?}"
        );
    }

    #[test]
    fn list_tree_returns_flat_sorted_nested_paths() {
        let tmp = tempfile::tempdir().unwrap();
        write_md(tmp.path(), "ag1/AGENTS.md", "root");
        write_md(tmp.path(), "ag1/agents/team/scribe.md", "s");
        write_md(tmp.path(), "ag1/skills/foo/SKILL.md", "k");
        let instructions = Instructions::new(tmp.path());
        let paths = instructions.list_tree("ag1", 100);
        assert_eq!(
            paths,
            vec![
                "AGENTS.md".to_string(),
                "agents/team/scribe.md".to_string(),
                "skills/foo/SKILL.md".to_string(),
            ],
            "flat, sorted, literal relative paths of the whole tree"
        );
    }

    #[test]
    fn list_tree_leaves_out_paths_read_refuses() {
        let tmp = tempfile::tempdir().unwrap();
        write_md(tmp.path(), "ag1/AGENTS.md", "root");
        write_md(tmp.path(), "ag1/.notes/a.md", "hidden dir");
        write_md(tmp.path(), "ag1/dir/.env", "hidden file");
        write_md(tmp.path(), "ag1/dir/ok.md", "ok");
        let instructions = Instructions::new(tmp.path());
        let paths = instructions.list_tree("ag1", 100);
        assert_eq!(
            paths,
            vec!["AGENTS.md".to_string(), "dir/ok.md".to_string()],
            "dotfiles and dot-named directories are not listed"
        );
        for path in &paths {
            assert!(
                instructions.read("ag1", path).is_ok(),
                "every listed path reads: {path}"
            );
        }
    }

    #[test]
    fn list_tree_respects_cap() {
        let tmp = tempfile::tempdir().unwrap();
        write_md(tmp.path(), "ag1/a.md", "a");
        write_md(tmp.path(), "ag1/b.md", "b");
        write_md(tmp.path(), "ag1/c.md", "c");
        write_md(tmp.path(), "ag1/d.md", "d");
        let instructions = Instructions::new(tmp.path());
        assert_eq!(
            instructions.list_tree("ag1", 2).len(),
            2,
            "list_tree returns exactly the cap when more files exist"
        );
    }

    #[test]
    fn strip_frontmatter_strips_a_64_kib_frontmatter() {
        let mut input = String::from("---\ndescription: big\n");
        while input.len() < 64 * 1024 {
            input.push_str("# pad pad pad pad pad pad pad pad\n");
        }
        input.push_str("---\nbody line\n");
        assert_eq!(strip_frontmatter(&input), "body line\n");
    }

    #[test]
    fn strip_frontmatter_without_a_closer_returns_the_input_unchanged() {
        let input = "---\ntitle: x\nbody";
        assert_eq!(strip_frontmatter(input), input);
    }

    #[test]
    fn strip_frontmatter_with_a_bad_opener_returns_the_input_unchanged() {
        for input in [
            "--- \nk: v\n---\nbody",
            "----\nk: v\n---\nbody",
            "---x\nk: v\n---\nbody",
        ] {
            assert_eq!(strip_frontmatter(input), input, "{input:?}");
        }
    }

    #[test]
    fn strip_frontmatter_accepts_a_bom_before_the_opener_and_drops_it() {
        let body = strip_frontmatter("\u{FEFF}---\nk: v\n---\nbody");
        assert_eq!(body, "body");
        assert!(!body.starts_with('\u{FEFF}'));
    }

    #[test]
    fn strip_frontmatter_strips_a_crlf_frontmatter() {
        assert_eq!(strip_frontmatter("---\r\nk: v\r\n---\r\nbody"), "body");
    }

    #[test]
    fn strip_frontmatter_with_a_closer_ending_the_file_returns_an_empty_body() {
        assert_eq!(strip_frontmatter("---\nk: v\n---"), "");
    }

    #[test]
    fn page_is_one_based_offset_and_limit() {
        let entries = vec!["a", "b", "c"];
        assert_eq!(page(entries.clone(), None, None), ["a", "b", "c"]);
        assert_eq!(page(entries.clone(), Some(2), None), ["b", "c"]);
        assert_eq!(page(entries.clone(), None, Some(1)), ["a"]);
        assert_eq!(
            page(entries.clone(), Some(0), None),
            page(entries, Some(1), None)
        );
    }
}
