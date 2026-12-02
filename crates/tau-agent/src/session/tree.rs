//! Walking the session tree.

use std::collections::{HashMap, HashSet};

use crate::session::entry::SessionEntry;

/// The entries do not form a tree that can be walked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionTreeError {
    #[error("duplicate session entry id: {0}")]
    DuplicateId(String),
    #[error("missing session entry: {0}")]
    Missing(String),
    #[error("cycle detected at session entry: {0}")]
    Cycle(String),
}

/// Entries by id. Duplicate ids are an error.
pub fn index_by_id(entries: &[SessionEntry]) -> Result<HashMap<&str, &SessionEntry>, SessionTreeError> {
    let mut index = HashMap::with_capacity(entries.len());
    for entry in entries {
        if index.insert(entry.id.as_str(), entry).is_some() {
            return Err(SessionTreeError::DuplicateId(entry.id.clone()));
        }
    }
    Ok(index)
}

/// The path from the root to `leaf_id`, root first.
pub fn path_to_entry<'a>(entries: &'a [SessionEntry], leaf_id: &str) -> Result<Vec<&'a SessionEntry>, SessionTreeError> {
    let index = index_by_id(entries)?;
    let mut path = Vec::new();
    let mut seen = HashSet::new();
    let mut current = Some(leaf_id);
    while let Some(id) = current {
        if !seen.insert(id) {
            return Err(SessionTreeError::Cycle(id.to_owned()));
        }
        let entry = *index.get(id).ok_or_else(|| SessionTreeError::Missing(id.to_owned()))?;
        path.push(entry);
        current = entry.parent_id.as_deref();
    }
    path.reverse();
    Ok(path)
}

/// Make entries whose parent is not in the file into roots, so a damaged file still loads.
/// Returns how many entries were detached.
pub fn detach_missing_parents(entries: &mut [SessionEntry]) -> usize {
    let ids: HashSet<String> = entries.iter().map(|entry| entry.id.clone()).collect();
    let mut detached = 0;
    for entry in entries.iter_mut() {
        if entry.parent_id.as_ref().is_some_and(|parent| !ids.contains(parent)) {
            entry.parent_id = None;
            detached += 1;
        }
    }
    detached
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::entry::EntryKind;

    fn entry(id: &str, parent: Option<&str>) -> SessionEntry {
        SessionEntry {
            id: id.into(),
            parent_id: parent.map(str::to_owned),
            timestamp: 0,
            kind: EntryKind::SessionInfo { name: None, cwd: None, created_at: None },
        }
    }

    #[test]
    fn paths_follow_parents_from_root_to_leaf() {
        let entries = vec![entry("a", None), entry("b", Some("a")), entry("c", Some("a")), entry("d", Some("c"))];
        let path: Vec<&str> = path_to_entry(&entries, "d").unwrap().iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(path, ["a", "c", "d"]);
        assert_eq!(path_to_entry(&entries, "zz"), Err(SessionTreeError::Missing("zz".into())));
    }

    #[test]
    fn damaged_trees_are_reported_or_detached() {
        let cycle = vec![entry("a", Some("b")), entry("b", Some("a"))];
        assert_eq!(path_to_entry(&cycle, "a"), Err(SessionTreeError::Cycle("a".into())));
        let duplicate = vec![entry("a", None), entry("a", None)];
        assert_eq!(path_to_entry(&duplicate, "a"), Err(SessionTreeError::DuplicateId("a".into())));
        let mut orphan = vec![entry("b", Some("gone")), entry("c", Some("b"))];
        assert_eq!(detach_missing_parents(&mut orphan), 1);
        assert_eq!(path_to_entry(&orphan, "c").unwrap().len(), 2);
    }
}
