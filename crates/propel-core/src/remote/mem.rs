//! [`MemStore`]: an in-memory [`ObjectStore`] whose faults tests script — an outage, the next
//! requests failing, a key's ranges served corrupt, a request's delay — and whose request log
//! they read back. The fake daemon backend keeps its remote store in one.

use super::{ObjectInfo, ObjectStore, RangeGet, StoreError};
use crate::digest::Sha256Hex;
use jiff::Timestamp;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// One request [`MemStore`] saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Logged {
    pub method: &'static str,
    pub key: String,
    /// `(off, len)` of a Range GET.
    pub range: Option<(u64, u64)>,
}

#[derive(Debug, Default)]
struct State {
    objects: BTreeMap<String, (Vec<u8>, Timestamp)>,
    log: Vec<Logged>,
    /// Every request fails (a transport error) while set.
    outage: bool,
    /// The next this many requests fail.
    fail_next: u32,
    /// GETs of the keys that end so fail with that, this many times yet.
    fail_gets: Option<(String, StoreError, u32)>,
    /// Range GETs of keys with these prefixes come back with a flipped byte.
    corrupt: Vec<String>,
    /// Range GETs take this long first.
    delay: Duration,
    /// PUTs take this long before they read their body.
    put_delay: Duration,
    /// PUTs fail with this status while set.
    refuse_puts: Option<u16>,
    /// DELETEs fail with this status while set.
    refuse_deletes: Option<u16>,
}

/// An in-memory object store with scripted faults.
#[derive(Debug, Default)]
pub struct MemStore {
    st: Mutex<State>,
}

impl MemStore {
    pub fn new() -> MemStore {
        MemStore::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Every request fails until `false`.
    pub fn set_outage(&self, on: bool) {
        self.lock().outage = on;
    }

    /// The next `n` requests fail.
    pub fn fail_next(&self, n: u32) {
        self.lock().fail_next = n;
    }

    /// The next `n` GETs of whole objects whose keys end in `end` fail `with` that.
    pub fn fail_gets(&self, end: &str, with: StoreError, n: u32) {
        self.lock().fail_gets = Some((end.to_owned(), with, n));
    }

    /// Range GETs of keys starting with `prefix` are served with a byte flipped.
    pub fn corrupt(&self, prefix: &str) {
        self.lock().corrupt.push(prefix.to_owned());
    }

    /// Range GETs wait `d` before they answer.
    pub fn set_delay(&self, d: Duration) {
        self.lock().delay = d;
    }

    /// PUTs wait `d` before they read their body (a slow upload).
    pub fn set_put_delay(&self, d: Duration) {
        self.lock().put_delay = d;
    }

    /// PUTs answer `status` (`None`: they succeed again).
    pub fn refuse_puts(&self, status: Option<u16>) {
        self.lock().refuse_puts = status;
    }

    /// DELETEs answer `status` (`None`: they succeed again).
    pub fn refuse_deletes(&self, status: Option<u16>) {
        self.lock().refuse_deletes = status;
    }

    /// The objects' keys.
    pub fn keys(&self) -> Vec<String> {
        self.lock().objects.keys().cloned().collect()
    }

    /// An object's bytes.
    pub fn object(&self, key: &str) -> Option<Vec<u8>> {
        self.lock().objects.get(key).map(|(b, _)| b.clone())
    }

    /// Stores `body` as `key` directly (no fault, no log), modified at `at`.
    pub fn insert(&self, key: &str, body: &[u8], at: Timestamp) {
        self.lock().objects.insert(key.to_owned(), (body.to_vec(), at));
    }

    /// Changes `key`'s bytes in place (a store-side corruption).
    pub fn tamper(&self, key: &str, f: impl FnOnce(&mut Vec<u8>)) {
        if let Some((b, _)) = self.lock().objects.get_mut(key) {
            f(b);
        }
    }

    /// The requests so far.
    pub fn log(&self) -> Vec<Logged> {
        self.lock().log.clone()
    }

    pub fn clear_log(&self) {
        self.lock().log.clear();
    }

    /// Logs a request and applies the scripted failures to it.
    fn begin(
        &self,
        method: &'static str,
        key: &str,
        range: Option<(u64, u64)>,
    ) -> Result<MutexGuard<'_, State>, StoreError> {
        let mut st = self.lock();
        st.log.push(Logged {
            method,
            key: key.to_owned(),
            range,
        });
        let fail = st.outage || st.fail_next > 0;
        st.fail_next = st.fail_next.saturating_sub(1);
        if fail {
            return Err(StoreError::Transport {
                key: key.to_owned(),
                message: "connection refused (scripted)".into(),
            });
        }
        Ok(st)
    }
}

impl RangeGet for MemStore {
    fn get_range(&self, key: &str, off: u64, len: u64) -> Result<Vec<u8>, StoreError> {
        let delay = {
            let st = self.begin("GET", key, Some((off, len)))?;
            st.delay
        };
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let st = self.lock();
        let (b, _) = st
            .objects
            .get(key)
            .ok_or_else(|| StoreError::NotFound(key.to_owned()))?;
        let end = off
            .checked_add(len)
            .filter(|&e| e <= b.len() as u64)
            .ok_or_else(|| StoreError::Status {
                key: key.to_owned(),
                status: 416,
                body: "InvalidRange".into(),
            })?;
        let mut out = b[off as usize..end as usize].to_vec();
        if st.corrupt.iter().any(|p| key.starts_with(p.as_str()))
            && let Some(x) = out.first_mut()
        {
            *x ^= 0xFF;
        }
        Ok(out)
    }
}

impl ObjectStore for MemStore {
    fn get(&self, key: &str) -> Result<Vec<u8>, StoreError> {
        let mut st = self.begin("GET", key, None)?;
        if let Some((end, with, n)) = &mut st.fail_gets
            && *n > 0
            && key.ends_with(end.as_str())
        {
            *n -= 1;
            return Err(with.clone());
        }
        st.objects
            .get(key)
            .map(|(b, _)| b.clone())
            .ok_or_else(|| StoreError::NotFound(key.to_owned()))
    }

    fn get_to(&self, key: &str, dst: &mut dyn Write) -> Result<u64, StoreError> {
        let b = self.get(key)?;
        dst.write_all(&b).map_err(|e| StoreError::Transport {
            key: key.to_owned(),
            message: e.to_string(),
        })?;
        Ok(b.len() as u64)
    }

    fn put(&self, key: &str, body: &mut dyn Read, len: u64, sha256: &Sha256Hex) -> Result<(), StoreError> {
        let wait = self.lock().put_delay;
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        let mut st = self.begin("PUT", key, None)?;
        if let Some(status) = st.refuse_puts {
            return Err(StoreError::Status {
                key: key.to_owned(),
                status,
                body: "AccessDenied".into(),
            });
        }
        let mut b = Vec::new();
        body.take(len)
            .read_to_end(&mut b)
            .map_err(|e| StoreError::Transport {
                key: key.to_owned(),
                message: e.to_string(),
            })?;
        if b.len() as u64 != len || Sha256Hex::of(&b) != *sha256 {
            return Err(StoreError::Status {
                key: key.to_owned(),
                status: 400,
                body: "XAmzContentSHA256Mismatch".into(),
            });
        }
        st.objects.insert(key.to_owned(), (b, Timestamp::now()));
        Ok(())
    }

    fn head(&self, key: &str) -> Result<Option<u64>, StoreError> {
        let st = self.begin("HEAD", key, None)?;
        Ok(st.objects.get(key).map(|(b, _)| b.len() as u64))
    }

    fn delete(&self, key: &str) -> Result<(), StoreError> {
        let mut st = self.begin("DELETE", key, None)?;
        if let Some(status) = st.refuse_deletes {
            return Err(StoreError::Status {
                key: key.to_owned(),
                status,
                body: "AccessDenied (scripted)".into(),
            });
        }
        st.objects.remove(key);
        Ok(())
    }

    fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StoreError> {
        let st = self.begin("LIST", prefix, None)?;
        Ok(st
            .objects
            .range(prefix.to_owned()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, (b, t))| ObjectInfo {
                key: k.clone(),
                size: b.len() as u64,
                last_modified: Some(*t),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::put_bytes;

    #[test]
    fn serves_objects_ranges_and_listings() {
        let s = MemStore::new();
        put_bytes(&s, "p/a", b"hello world").unwrap();
        put_bytes(&s, "p/b", b"x").unwrap();
        put_bytes(&s, "q/c", b"y").unwrap();
        assert_eq!(s.get("p/a").unwrap(), b"hello world");
        assert_eq!(s.get_range("p/a", 6, 5).unwrap(), b"world");
        assert_eq!(s.head("p/a").unwrap(), Some(11));
        assert_eq!(s.head("nope").unwrap(), None);
        let l: Vec<String> = s.list("p/").unwrap().into_iter().map(|o| o.key).collect();
        assert_eq!(l, ["p/a", "p/b"]);
        let mut out = Vec::new();
        assert_eq!(s.get_to("p/b", &mut out).unwrap(), 1);
        s.delete("p/b").unwrap();
        s.delete("p/b").unwrap();
        assert_eq!(s.keys(), ["p/a", "q/c"]);
        assert!(matches!(s.get("p/b"), Err(StoreError::NotFound(_))));
        assert!(matches!(s.get_range("p/b", 0, 1), Err(StoreError::NotFound(_))));
        let e = s.get_range("p/a", 10, 5).unwrap_err();
        assert!(matches!(e, StoreError::Status { status: 416, .. }) && !e.retryable());
        assert_eq!(
            s.log()[0],
            Logged {
                method: "PUT",
                key: "p/a".into(),
                range: None
            }
        );
        s.clear_log();
        assert!(s.log().is_empty());
    }

    #[test]
    fn scripted_faults_apply() {
        let s = MemStore::new();
        s.insert("k", b"abc", Timestamp::UNIX_EPOCH);
        s.fail_next(2);
        assert!(s.get("k").unwrap_err().retryable());
        assert!(s.head("k").is_err());
        assert_eq!(s.get("k").unwrap(), b"abc");
        let missing = StoreError::NotFound("k".into());
        s.fail_gets("k", missing.clone(), 1);
        s.insert("other", b"o", Timestamp::UNIX_EPOCH);
        assert_eq!(s.get("other").unwrap(), b"o");
        assert_eq!(s.get("k").unwrap_err(), missing);
        assert_eq!(s.get("k").unwrap(), b"abc");
        s.set_outage(true);
        assert!(s.list("").is_err());
        s.set_outage(false);
        s.corrupt("k");
        assert_eq!(s.get_range("k", 0, 3).unwrap(), [b'a' ^ 0xFF, b'b', b'c']);
        s.set_delay(Duration::from_millis(5));
        let t = std::time::Instant::now();
        s.get_range("k", 1, 1).unwrap();
        assert!(t.elapsed() >= Duration::from_millis(5));
        s.refuse_puts(Some(403));
        assert!(matches!(
            put_bytes(&s, "z", b"1"),
            Err(StoreError::Status { status: 403, .. })
        ));
        s.refuse_puts(None);
        // A body that isn't what its sha256 says is refused, as S3 refuses it.
        let e = s.put("z", &mut &b"12"[..], 2, &Sha256Hex::of(b"13")).unwrap_err();
        assert!(matches!(e, StoreError::Status { status: 400, .. }));
        s.tamper("k", |b| b[1] = b'X');
        assert_eq!(s.object("k").unwrap(), b"aXc");
        assert_eq!(s.list("k").unwrap()[0].last_modified, Some(Timestamp::UNIX_EPOCH));
    }
}
