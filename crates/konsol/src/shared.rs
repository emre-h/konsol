//! Files that several running Konsols write.
//!
//! Each remembers what it last wrote. When it writes again, only its own
//! changes since then are applied to what the file has now, so nobody undoes
//! the changes of another one.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

/// Nobody holds the lock longer than for writing one file.
const LOCK_WAIT: Duration = Duration::from_secs(1);

/// Holds an exclusive lock as long as it lives.
#[derive(Debug)]
pub(crate) struct FileLock(#[allow(dead_code)] File);

impl FileLock {
    fn open(path: &Path) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).write(true);
        options.open(path)
    }

    /// `None` if another process has it.
    pub fn try_new(path: &Path) -> io::Result<Option<Self>> {
        let file = Self::open(path)?;
        #[cfg(unix)]
        {
            use rustix::fs::{FlockOperation, flock};
            match flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {}
                Err(err) if err == rustix::io::Errno::WOULDBLOCK => return Ok(None),
                Err(err) => return Err(err.into()),
            }
        }
        Ok(Some(Self(file)))
    }

    /// Wait for the lock; without one where files cannot be locked.
    fn wait(path: &Path) -> Option<Self> {
        let start = Instant::now();
        loop {
            match Self::try_new(path) {
                Ok(Some(lock)) => return Some(lock),
                Ok(None) if start.elapsed() < LOCK_WAIT => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(None) => {
                    tracing::warn!("{} stays locked", path.display());
                    return None;
                }
                Err(err) => {
                    tracing::warn!("cannot lock {}: {err}", path.display());
                    return None;
                }
            }
        }
    }
}

/// What this Konsol last wrote or read, by file.
#[derive(Debug, Clone, Default)]
pub(crate) struct Shared(Arc<Mutex<HashMap<PathBuf, Value>>>);

impl Shared {
    fn known(&self) -> MutexGuard<'_, HashMap<PathBuf, Value>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `value` is what this Konsol works with from now on.
    pub fn note(&self, path: &Path, value: Value) {
        self.known().insert(path.to_path_buf(), value);
    }

    pub fn forget(&self, path: &Path) {
        self.known().remove(path);
    }

    pub fn last(&self, path: &Path) -> Option<Value> {
        self.known().get(path).cloned()
    }

    /// Run `work` while no other Konsol writes in the folder of `path`.
    pub fn locked<T>(path: &Path, work: impl FnOnce() -> T) -> T {
        let dir = path.parent().unwrap_or(Path::new("."));
        let _ = fs::create_dir_all(dir);
        let _lock = FileLock::wait(&dir.join(".konsol.lock"));
        work()
    }

    /// Apply the changes since the last call. `read` gives the content of the
    /// file, if it has any, and `write` gets the new one.
    pub fn commit<E>(
        &self,
        path: &Path,
        ours: Value,
        read: impl FnOnce() -> Option<Value>,
        write: impl FnOnce(&Value) -> Result<(), E>,
    ) -> Result<(), E> {
        let base = self.last(path);
        if base.as_ref() == Some(&ours) {
            // Also when another Konsol deleted it.
            return Ok(());
        }
        Self::locked(path, || match read() {
            Some(theirs) => {
                let base = base.unwrap_or(Value::Null);
                let merged = merge(&base, &ours, &theirs);
                if merged == theirs {
                    Ok(())
                } else {
                    write(&merged)
                }
            }
            None => write(&ours),
        })?;
        self.note(path, ours);
        Ok(())
    }
}

/// What tells the records of a list apart; `None` if it is no list of records.
fn keys(list: &[Value]) -> Option<Vec<(String, usize)>> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    list.iter()
        .map(|item| {
            let id = match item.get("id") {
                Some(Value::String(id)) => id.clone(),
                // Entries of the activity log never change.
                None if item.get("at").is_some() => item.to_string(),
                _ => return None,
            };
            let n = seen.entry(id.clone()).or_default();
            *n += 1;
            Some((id, *n))
        })
        .collect()
}

/// `theirs` with everything that changed from `base` to `ours`.
fn merge(base: &Value, ours: &Value, theirs: &Value) -> Value {
    if ours == base || ours == theirs {
        return theirs.clone();
    }
    if theirs == base {
        return ours.clone();
    }
    match (ours, theirs) {
        (Value::Object(ours), Value::Object(theirs)) => {
            let empty = Map::new();
            let base = base.as_object().unwrap_or(&empty);
            merge_maps(base, ours, theirs)
        }
        (Value::Array(ours_list), Value::Array(theirs_list)) => {
            let base = base.as_array().map_or(&[][..], Vec::as_slice);
            merge_lists(base, ours_list, theirs_list).unwrap_or_else(|| ours.clone())
        }
        _ => ours.clone(),
    }
}

fn merge_maps(
    base: &Map<String, Value>,
    ours: &Map<String, Value>,
    theirs: &Map<String, Value>,
) -> Value {
    let mut out = Map::new();
    for (key, their) in theirs {
        match (ours.get(key), base.get(key)) {
            (Some(our), was) => {
                let was = was.unwrap_or(&Value::Null);
                out.insert(key.clone(), merge(was, our, their));
            }
            // Deleted here.
            (None, Some(_)) => {}
            (None, None) => {
                out.insert(key.clone(), their.clone());
            }
        }
    }
    for (key, our) in ours {
        // Missing there but known before: deleted there, unless changed here.
        if !theirs.contains_key(key) && base.get(key) != Some(our) {
            out.insert(key.clone(), our.clone());
        }
    }
    Value::Object(out)
}

fn merge_lists(base: &[Value], ours: &[Value], theirs: &[Value]) -> Option<Value> {
    let (base_keys, our_keys, their_keys) = (keys(base)?, keys(ours)?, keys(theirs)?);
    let was: HashMap<_, _> = base_keys.iter().zip(base).collect();
    let our: HashMap<_, _> = our_keys.iter().zip(ours).collect();
    let their: HashMap<_, _> = their_keys.iter().zip(theirs).collect();
    // Follow the order of the one who changed it.
    let order: Vec<_> = if our_keys == base_keys {
        their_keys.iter().chain(&our_keys).collect()
    } else {
        our_keys.iter().chain(&their_keys).collect()
    };
    let mut done = HashSet::new();
    let mut out = Vec::new();
    for key in order.into_iter().filter(|key| done.insert(*key)) {
        let item = match (our.get(key), their.get(key), was.get(key)) {
            (Some(our), Some(their), was) => {
                Some(merge(was.map_or(&Value::Null, |w| w), our, their))
            }
            (Some(our), None, was) => (was != Some(our)).then(|| (*our).clone()),
            (None, Some(their), was) => was.is_none().then(|| (*their).clone()),
            (None, None, _) => None,
        };
        out.extend(item);
    }
    Some(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn both_sides_keep_their_changes() {
        let base = json!({
            "theme": "blue", "port": 1, "args": ["a"],
            "list": [{"id": "1", "x": 1, "y": 1}, {"id": "2"}, {"id": "3"}],
        });
        let ours = json!({
            "theme": "red", "port": 1, "args": ["a"],
            "list": [{"id": "1", "x": 2, "y": 1}, {"id": "3"}, {"id": "4"}],
        });
        let theirs = json!({
            "theme": "blue", "port": 2, "args": ["b", "b"], "new": true,
            "list": [{"id": "5"}, {"id": "1", "x": 1, "y": 3}, {"id": "2"}],
        });
        assert_eq!(
            merge(&base, &ours, &theirs),
            json!({
                "theme": "red", "port": 2, "args": ["b", "b"], "new": true,
                "list": [{"id": "1", "x": 2, "y": 3}, {"id": "4"}, {"id": "5"}],
            })
        );
        assert_eq!(merge(&base, &base, &theirs), theirs);
        assert_eq!(merge(&base, &ours, &base), ours);
        // Nothing known yet: keep what both have.
        assert_eq!(
            merge(&Value::Null, &json!([{"id": "a"}]), &json!([{"id": "b"}])),
            json!([{"id": "a"}, {"id": "b"}])
        );
        // The same id twice, as older versions could write it.
        let twice = json!([{"id": "a", "n": 1}, {"id": "a", "n": 2}]);
        let more = json!([{"id": "a", "n": 1}, {"id": "a", "n": 2}, {"id": "b"}]);
        assert_eq!(merge(&json!([]), &more, &twice), more);
    }
}
