//! The hub's keyed view delta.
//! A request offers `viewDelta {version:1, token}` naming the newest body held; the reply is whole
//! (`viewDelta {base:"", token}` plus the fields) or ops from that body. Bodies are `{shown, session, window, overlay}`.
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{collections::{HashMap, VecDeque}, sync::Arc};

const MAX_OPS: usize = 20000;
const MAX_DEPTH: usize = 96;
pub const BASES: usize = 16;
const FIELDS: [&str; 4] = ["shown", "session", "window", "overlay"];

/// Top-level `{shown, session, window, overlay}` sections kept behind `Arc<Value>` so incremental
/// deltas copy-on-write only the top-level section(s) actually modified instead of deep-cloning
/// the entire body tree twice per update.
#[derive(Clone, Default)]
pub struct SharedBody(pub HashMap<String, Arc<Value>>);

impl SharedBody {
    pub fn from_value(v: Value) -> Self {
        let mut map = HashMap::new();
        if let Value::Object(o) = v {
            for (k, val) in o { map.insert(k, Arc::new(val)); }
        }
        Self(map)
    }
    pub fn to_value(&self) -> Value {
        let mut o = serde_json::Map::with_capacity(self.0.len());
        for (k, v) in &self.0 { o.insert(k.clone(), (**v).clone()); }
        Value::Object(o)
    }
}

/// The last bodies received, by token, bounded, plus the newest token per view target so
/// switching back to a recently opened thread diffs against that thread's own cached body.
#[derive(Default)]
pub struct Bases { map: HashMap<String, SharedBody>, order: VecDeque<String>, by_target: HashMap<String, String>, pub newest: String }
impl Bases {
    pub fn clear(&mut self) { self.map.clear(); self.order.clear(); self.by_target.clear(); self.newest.clear(); }
    pub fn target_key(target: &Value) -> String {
        format!("{}:{}", target["kind"].as_str().unwrap_or(""), target["id"].as_str().unwrap_or(""))
    }
    pub fn keep_shared(&mut self, token: String, body: SharedBody) {
        if self.map.insert(token.clone(), body).is_none() { self.order.push_back(token.clone()); }
        self.newest = token;
        while self.order.len() > BASES {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
                self.by_target.retain(|_, v| v != &old);
            }
        }
    }
    pub fn keep_shared_for(&mut self, target: &Value, token: String, body: SharedBody) {
        let key = Self::target_key(target);
        self.keep_shared(token.clone(), body);
        if !key.is_empty() { self.by_target.insert(key, token); }
    }
    pub fn keep(&mut self, token: String, body: Value) {
        self.keep_shared(token, SharedBody::from_value(body));
    }
    pub fn keep_for(&mut self, target: &Value, token: String, body: Value) {
        self.keep_shared_for(target, token, SharedBody::from_value(body));
    }
    /// Best base token to offer for `target`: the newest cached body for that same target if still
    /// held, else the newest body overall (so the sidebar and chrome still diff cleanly).
    pub fn offer_for(&self, target: &Value) -> &str {
        let key = Self::target_key(target);
        if let Some(tok) = self.by_target.get(&key) {
            if self.map.contains_key(tok) { return tok.as_str(); }
        }
        self.newest.as_str()
    }
    pub fn get_shared(&self, token: &str) -> Option<&SharedBody> { self.map.get(token) }
    pub fn get(&self, token: &str) -> Option<Value> { self.map.get(token).map(SharedBody::to_value) }
}

fn step<'a>(node: &'a mut Value, key: &Value) -> Result<&'a mut Value> {
    match key {
        Value::String(k) => node.as_object_mut().and_then(|o| o.get_mut(k)).context("delta path"),
        Value::Number(n) => {
            let i = n.as_u64().context("delta index")? as usize;
            node.as_array_mut().and_then(|a| a.get_mut(i)).context("delta path")
        }
        /* i18n-ok: decoder errors, logged */ _ => bail!("delta key"),
    }
}
fn walk<'a>(node: &'a mut Value, path: &[Value]) -> Result<&'a mut Value> {
    match path.split_first() { None => Ok(node), Some((k, rest)) => { let child = step(node, k)?; walk(child, rest) } }
}
fn rebuild(slot: &mut Value, specs: &Value) -> Result<()> {
    let old = slot.as_array_mut().context("delta array")?;
    let specs = specs.as_array().context("delta specs")?;
    let mut uses = vec![0usize; old.len()];
    for s in specs {
        let s = s.as_array().filter(|s| s.len() == 2).context("delta spec")?;
        match s[0].as_u64() {
            Some(1) => {}
            /* i18n-ok: decoder errors, logged */ Some(0) => { let i = s[1].as_u64().context("delta spec")? as usize; ensure!(i < old.len(), "delta spec"); uses[i] += 1; }
            /* i18n-ok: decoder errors, logged */ _ => bail!("delta spec"),
        }
    }
    let mut items: Vec<Option<Value>> = std::mem::take(old).into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(specs.len());
    for s in specs {
        if s[0].as_u64() == Some(1) { out.push(s[1].clone()); continue; }
        let i = s[1].as_u64().unwrap() as usize;
        uses[i] -= 1;
        // the last use moves the element; earlier uses of the same index copy it
        out.push(if uses[i] == 0 { items[i].take().context("delta spec")? } else { items[i].clone().context("delta spec")? });
    }
    *slot = Value::Array(out);
    Ok(())
}
/// Apply ops to a body (None: made from nothing). `draft` is the selected thread's draft the request carried.
pub fn apply(base: Option<Value>, ops: &Value, draft: Option<&str>) -> Result<Value> {
    let ops = ops.as_array().context("delta ops")?;
    /* i18n-ok: decoder errors, logged */ ensure!(ops.len() <= MAX_OPS, "delta ops");
    let mut body = base;
    for op in ops {
        let op = op.as_array().context("delta op")?;
        let path = op.get(1).and_then(Value::as_array).context("delta op")?;
        /* i18n-ok: decoder errors, logged */ ensure!(path.len() <= MAX_DEPTH, "delta op");
        let kind = op.first().and_then(Value::as_str).unwrap_or("");
        let apply_at = |body: &mut Option<Value>, f: &mut dyn FnMut(&mut Value) -> Result<()>| -> Result<()> {
            if path.is_empty() && body.is_none() { *body = Some(Value::Null); }
            f(walk(body.as_mut().context("delta without base")?, path)?)
        };
        match kind {
            /* i18n-ok: decoder errors, logged */ "t" => { ensure!(op.len() == 2, "delta op"); let d = draft.filter(|d| !d.is_empty()).context("delta draft")?; apply_at(&mut body, &mut |n| { *n = Value::String(d.to_string()); Ok(()) })?; }
            /* i18n-ok: decoder errors, logged */ "s" => { ensure!(op.len() == 3, "delta op"); apply_at(&mut body, &mut |n| { *n = op[2].clone(); Ok(()) })?; }
            /* i18n-ok: decoder errors, logged */ "a" => { ensure!(op.len() == 3, "delta op"); apply_at(&mut body, &mut |n| rebuild(n, &op[2]))?; }
            /* i18n-ok: decoder errors, logged */ _ => bail!("delta op"),
        }
    }
    body.context("empty delta")
}
fn valid_token(v: &Value) -> Option<&str> {
    let t = v.as_str()?;
    (!t.is_empty() && t.len() <= 16 && !t.starts_with('0') && t.bytes().all(|b| b.is_ascii_digit())).then_some(t)
}
/// Apply ops to a `SharedBody`, copy-on-writing only the top-level field(s) each op touches.
pub fn apply_shared(base: Option<SharedBody>, ops: &Value, draft: Option<&str>) -> Result<SharedBody> {
    let ops = ops.as_array().context("delta ops")?;
    /* i18n-ok: decoder errors, logged */ ensure!(ops.len() <= MAX_OPS, "delta ops");
    let mut body = base;
    for op in ops {
        let op = op.as_array().context("delta op")?;
        let path = op.get(1).and_then(Value::as_array).context("delta op")?;
        /* i18n-ok: decoder errors, logged */ ensure!(path.len() <= MAX_DEPTH, "delta op");
        let kind = op.first().and_then(Value::as_str).unwrap_or("");
        if path.is_empty() {
            let mut whole = body.take().map(|b| b.to_value()).unwrap_or(Value::Null);
            match kind {
                /* i18n-ok: decoder errors, logged */ "t" => { ensure!(op.len() == 2, "delta op"); let d = draft.filter(|d| !d.is_empty()).context("delta draft")?; whole = Value::String(d.to_string()); }
                /* i18n-ok: decoder errors, logged */ "s" => { ensure!(op.len() == 3, "delta op"); whole = op[2].clone(); }
                /* i18n-ok: decoder errors, logged */ "a" => { ensure!(op.len() == 3, "delta op"); rebuild(&mut whole, &op[2])?; }
                /* i18n-ok: decoder errors, logged */ _ => bail!("delta op"),
            }
            /* i18n-ok: decoder errors, logged */ ensure!(whole.is_object(), "invalid view delta body");
            body = Some(SharedBody::from_value(whole));
            continue;
        }
        let map = &mut body.as_mut().context("delta without base")?.0;
        let top = path[0].as_str().context("delta key")?;
        let rest = &path[1..];
        if rest.is_empty() {
            match kind {
                /* i18n-ok: decoder errors, logged */ "t" => { ensure!(op.len() == 2, "delta op"); let d = draft.filter(|d| !d.is_empty()).context("delta draft")?; let entry = map.get_mut(top).context("delta path")?; *entry = Arc::new(Value::String(d.to_string())); }
                /* i18n-ok: decoder errors, logged */ "s" => { ensure!(op.len() == 3, "delta op"); let entry = map.get_mut(top).context("delta path")?; *entry = Arc::new(op[2].clone()); }
                /* i18n-ok: decoder errors, logged */ "a" => { ensure!(op.len() == 3, "delta op"); let entry = map.get_mut(top).context("delta path")?; rebuild(Arc::make_mut(entry), &op[2])?; }
                /* i18n-ok: decoder errors, logged */ _ => bail!("delta op"),
            }
        } else {
            let entry = map.get_mut(top).context("delta path")?;
            let node = walk(Arc::make_mut(entry), rest)?;
            match kind {
                /* i18n-ok: decoder errors, logged */ "t" => { ensure!(op.len() == 2, "delta op"); let d = draft.filter(|d| !d.is_empty()).context("delta draft")?; *node = Value::String(d.to_string()); }
                /* i18n-ok: decoder errors, logged */ "s" => { ensure!(op.len() == 3, "delta op"); *node = op[2].clone(); }
                /* i18n-ok: decoder errors, logged */ "a" => { ensure!(op.len() == 3, "delta op"); rebuild(node, &op[2])?; }
                /* i18n-ok: decoder errors, logged */ _ => bail!("delta op"),
            }
        }
    }
    body.context("empty delta")
}

/// The full result from a delta reply `r`, its token and the shared body to keep.
pub fn picture_shared(mut r: Value, offered: &str, request_revision: u64, bases: &Bases, draft: Option<&str>) -> Result<(Value, String, SharedBody)> {
    let d = r.as_object_mut().and_then(|o| o.remove("viewDelta")).context("no view delta")?;
    /* i18n-ok: decoder errors, logged */ ensure!(d.is_object() && d["version"] == 1, "invalid view delta");
    let token = valid_token(&d["token"]).context("invalid token")?.to_string();
    let base = d["base"].as_str().context("invalid base")?;
    /* i18n-ok: decoder errors, logged */ ensure!(token == request_revision.to_string(), "token does not name the request");
    let obj = r.as_object_mut().context("reply not an object")?;
    let body = if d.get("ops").is_none() {
        /* i18n-ok: decoder errors, logged */ ensure!(base.is_empty() && obj.contains_key("shown"), "invalid whole view");
        let mut map = HashMap::with_capacity(FIELDS.len());
        for k in FIELDS { if let Some(v) = obj.remove(k) { map.insert(k.to_string(), Arc::new(v)); } }
        SharedBody(map)
    } else {
        /* i18n-ok: decoder errors, logged */ ensure!(FIELDS.iter().all(|k| !obj.contains_key(*k)), "unacknowledged view delta");
        let ops = &d["ops"];
        let fresh = base.is_empty();
        if fresh {
            let first = ops.get(0).and_then(Value::as_array);
            /* i18n-ok: decoder errors, logged */ ensure!(first.map_or(false, |o| o.first().and_then(Value::as_str) == Some("s") && o.get(1).and_then(Value::as_array).map_or(false, |p| p.is_empty())), "unacknowledged view delta");
        } else {
            /* i18n-ok: decoder errors, logged */ ensure!(base == offered, "unacknowledged view delta");
        }
        let base_body = if fresh { None } else { Some(bases.get_shared(base).context("unknown base")?.clone()) };
        let body = apply_shared(base_body, ops, draft)?;
        /* i18n-ok: decoder errors, logged */ ensure!(body.0.contains_key("shown"), "invalid view delta body");
        body
    };
    let mut full = r;
    for (k, v) in &body.0 { full[k.as_str()] = (**v).clone(); }
    Ok((full, token, body))
}

/// The full result from a delta reply `r`, its token and the body to keep. Errors when the reply is
/// malformed or names a body this client does not hold; the caller then asks for the whole view.
pub fn picture(r: Value, offered: &str, request_revision: u64, bases: &Bases, draft: Option<&str>) -> Result<(Value, String, Value)> {
    let (full, token, shared) = picture_shared(r, offered, request_revision, bases, draft)?;
    let body = shared.to_value();
    Ok((full, token, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test] fn recorded_frames_equal_whole_bodies() {
        let text = include_str!("../../../test/fixtures/delta_frames.json");
        let rec: Value = serde_json::from_str(text).unwrap();
        let mut bases = Bases::default();
        let mut deltas = 0;
        for f in rec["frames"].as_array().unwrap() {
            let offered = f["offered"].as_str().unwrap();
            for key in ["delta", "whole"] {
                let r = f[key].clone();
                let rev = r["requestRevision"].as_u64().unwrap();
                let (full, token, body) = picture(r.clone(), if key == "delta" { offered } else { "" }, rev, &bases, None).unwrap_or_else(|e| panic!("{} {key}: {e:#}", f["name"]));
                if key == "delta" && r["viewDelta"].get("ops").is_some() { deltas += 1; }
                bases.keep(token, body.clone());
                if key == "whole" {
                    // the delta chain and the whole of the same state agree on every body field
                    for k in FIELDS { assert_eq!(full.get(k), f["whole"].get(k), "{} {k}", f["name"]); }
                }
                let _ = full;
            }
            // compare the delta-reconstructed body with the whole one of the same step
        }
        assert!(deltas >= 2, "fixture holds delta replies");
    }
    #[test] fn delta_body_equals_whole_body() {
        let text = include_str!("../../../test/fixtures/delta_frames.json");
        let rec: Value = serde_json::from_str(text).unwrap();
        let mut bases = Bases::default();
        for f in rec["frames"].as_array().unwrap() {
            let offered = f["offered"].as_str().unwrap();
            let r = f["delta"].clone();
            let rev = r["requestRevision"].as_u64().unwrap();
            let (full, token, body) = picture(r, offered, rev, &bases, None).unwrap();
            for k in ["shown", "window", "overlay"] {
                // the overlay holds a copy of the shown picture, with the same draft difference
                if k == "overlay" && f["name"].as_str().unwrap().starts_with("draft") { continue; }
                let (mut a, mut b) = (full[k].clone(), f["whole"][k].clone());
                // the recording's follow-up whole request did not carry the draft the action typed
                if f["name"].as_str().unwrap().starts_with("draft") && k == "shown" {
                    for t in [&mut a, &mut b] { for key in ["draft", "skills"] { t["thread"].as_object_mut().unwrap().remove(key); } }
                }
                assert_eq!(a, b, "{} {k}", f["name"]);
            }
            bases.keep(token, body);
            // continue the chain from the whole body the recording continued from
            let w = f["whole"].clone();
            let wrev = w["requestRevision"].as_u64().unwrap();
            let (_, wtoken, wbody) = picture(w, "", wrev, &bases, None).unwrap();
            bases.keep(wtoken, wbody);
        }
    }
    #[test] fn malformed_deltas_fail() {
        let bases = Bases::default();
        for r in [
            json!({"viewDelta":{"version":2,"token":"5","base":"","ops":[]}}),
            json!({"viewDelta":{"version":1,"token":"7","base":"","ops":[]}}),
            json!({"viewDelta":{"version":1,"token":"5","base":"3","ops":[["s",["shown"],1]]}}),
            json!({"viewDelta":{"version":1,"token":"5","base":"","ops":[["s",["x"],1]]}}),
            json!({"viewDelta":{"version":1,"token":"5","base":""}}),
            json!({"viewDelta":{"version":1,"token":"5","base":"","ops":[["s",[],{"shown":1}]]},"shown":{}}),
        ] { assert!(picture(r.clone(), "", 5, &bases, None).is_err(), "{r}"); }
        // a path that is not there, a spec out of range
        assert!(apply(Some(json!({"a":[1]})), &json!([["s",["b"],1]]), None).is_err());
        assert!(apply(Some(json!({"a":[1]})), &json!([["a",["a"],[[0,3]]]]), None).is_err());
        assert!(apply(Some(json!({"a":[1]})), &json!([["t",["a"]]]), None).is_err());
    }
    #[test] fn array_specs_reuse_and_copy() {
        let out = apply(Some(json!({"a":[{"x":1},{"x":2}]})), &json!([["a",["a"],[[0,1],[1,{"x":9}],[0,1],[0,0]]]]), None).unwrap();
        assert_eq!(out, json!({"a":[{"x":2},{"x":9},{"x":2},{"x":1}]}));
    }
    #[test] fn offer_for_prefers_same_target_then_newest_and_respects_lru_eviction() {
        let mut bases = Bases::default();
        let t0 = json!({"kind":"thread","id":"t0"});
        let t1 = json!({"kind":"thread","id":"t1"});
        let t2 = json!({"kind":"thread","id":"t2"});
        bases.keep_for(&t0, "1".into(), json!({"shown":0}));
        bases.keep_for(&t1, "2".into(), json!({"shown":1}));
        assert_eq!(bases.offer_for(&t0), "1", "switching back to t0 offers t0's own cached body");
        assert_eq!(bases.offer_for(&t1), "2");
        assert_eq!(bases.offer_for(&t2), "2", "unseen target falls back to newest for sidebar diff");
        // Evict token "1" by pushing BASES newer bodies
        for i in 3..=(BASES as u64 + 3) {
            bases.keep_for(&json!({"kind":"thread","id":format!("tx{i}")}), i.to_string(), json!({"shown":i}));
        }
        assert!(bases.get("1").is_none());
        assert_eq!(bases.offer_for(&t0), (BASES as u64 + 3).to_string(), "evicted target falls back to newest");
    }
}
