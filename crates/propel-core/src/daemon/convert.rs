//! The daemon's request parsing and response views that don't need a VM: the recipe and lock a
//! `POST /v1/snapshots` carries, and snapshots as the API serves them.

use crate::eligibility::HostFacts;
use crate::lock::Lock;
use crate::manifest::Manifest;
use crate::recipe::Recipe;
use crate::snapshots;
use crate::store::Store;
use crate::{PropelError, Result};
use jiff::Timestamp;
use propel_proto::api::Snapshot;
use serde_json::{Map, Value, json};

/// The recipe of a build request: a `propel.toml` text, or the recipe as JSON (what the CLI
/// sends, shorthand already expanded). Checked for a build (the EULA included).
pub fn recipe(v: &Value, origin: Option<&str>) -> Result<Recipe> {
    let r = match v {
        Value::String(text) => Recipe::from_toml(text, origin)?,
        Value::Object(_) => serde_json::from_value(v.clone())
            .map_err(|e| PropelError::recipe_invalid(origin, format!("recipe: {e}")))?,
        _ => {
            return Err(PropelError::recipe_invalid(
                origin,
                "recipe: expected a propel.toml text or a recipe object",
            ));
        }
    };
    r.validate_for_build(origin)?;
    Ok(r)
}

/// The client's `propel.lock`: its TOML text, or the lock as JSON.
pub fn lock(v: Option<&Value>) -> Result<Option<Lock>> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Lock::from_toml(text, Some(crate::lock::LOCK_FILE)).map(Some),
        Some(v @ Value::Object(_)) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| PropelError::InvalidArgument(format!("lock: {e}"))),
        Some(_) => Err(PropelError::InvalidArgument(
            "lock: expected a propel.lock text or a lock object".into(),
        )),
    }
}

/// The manifest as a JSON object (the API's flattened `Snapshot` body).
fn object(m: &Manifest) -> Map<String, Value> {
    match serde_json::to_value(m) {
        Ok(Value::Object(o)) => o,
        _ => Map::new(),
    }
}

/// Snapshot `m` as the API serves it: the manifest, its eligibility on `host`, where its hot
/// tier is, the bytes it occupies and when it was last restored.
pub fn snapshot(store: &Store, m: &Manifest, host: &HostFacts, now: Timestamp) -> Snapshot {
    let el = snapshots::eligibility(store, m, Some(host), now);
    let mut s = Snapshot::new(object(m), el.is_eligible(), el.reasons);
    s.hot_state = Some(snapshots::hot_state(m).as_str().to_owned());
    s.bytes = Some(snapshots::snapshot_bytes(store, m));
    s.last_restored_at = snapshots::last_restored(store, &m.id).map(|t| t.to_string());
    s
}

/// A snapshot directory without a usable manifest, as `GET /v1/snapshots` lists it.
pub fn broken(id: &str, error: &PropelError) -> Snapshot {
    let Value::Object(o) = json!({
        "id": id,
        "state": "broken",
        "error": snapshots::unusable_detail(error),
    }) else {
        unreachable!("a json! object")
    };
    Snapshot::new(o, false, Vec::new())
}

/// Every snapshot in the store, oldest first, broken ones included; Propel's own `bases` only if asked for.
pub fn list(store: &Store, host: &HostFacts, now: Timestamp, bases: bool) -> Result<Vec<Snapshot>> {
    let is_listed = |e: &snapshots::Entry| bases || !e.manifest.as_ref().is_ok_and(crate::layers::is_base);
    Ok(snapshots::list(store)?
        .into_iter()
        .filter(is_listed)
        .map(|e| match &e.manifest {
            Ok(m) => snapshot(store, m, host, now),
            Err((_, err)) => broken(&e.id, err),
        })
        .collect())
}

#[cfg(test)]
mod tests;
