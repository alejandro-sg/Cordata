//! A bounded, least-recently-used cache of maps, one per project (B10: the old cache never evicted, so a long-lived
//! host that visited many projects kept every map).

use std::path::{Path, PathBuf};

/// How many projects' maps a process keeps warm.
pub const MAX_PROJECTS: usize = 8;

/// Values by project root, most recently used last.
#[derive(Debug)]
pub struct Lru<V> {
    capacity: usize,
    entries: Vec<(PathBuf, V)>,
}

impl<V> Lru<V> {
    pub fn new(capacity: usize) -> Self {
        Self { capacity: capacity.max(1), entries: Vec::new() }
    }

    /// The value for `key`, made with `make` if absent; it becomes the most recent, and the least recent is evicted
    /// past capacity.
    pub fn get_or_insert_with(&mut self, key: &Path, make: impl FnOnce() -> V) -> &mut V {
        if let Some(at) = self.entries.iter().position(|(k, _)| k == key) {
            let entry = self.entries.remove(at);
            self.entries.push(entry);
        } else {
            if self.entries.len() >= self.capacity {
                self.entries.remove(0);
            }
            self.entries.push((key.to_path_buf(), make()));
        }
        &mut self.entries.last_mut().expect("just pushed").1
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, key: &Path) -> bool {
        self.entries.iter().any(|(k, _)| k == key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_least_recently_used_project_is_evicted() {
        let mut lru = Lru::new(2);
        *lru.get_or_insert_with(Path::new("/a"), || 1) += 0;
        lru.get_or_insert_with(Path::new("/b"), || 2);
        lru.get_or_insert_with(Path::new("/a"), || 99); // touch /a: /b is now the oldest
        lru.get_or_insert_with(Path::new("/c"), || 3);
        assert_eq!(lru.len(), 2);
        assert!(lru.contains(Path::new("/a")) && lru.contains(Path::new("/c")) && !lru.contains(Path::new("/b")));
        assert_eq!(*lru.get_or_insert_with(Path::new("/a"), || 0), 1, "kept, not rebuilt");
    }
}
