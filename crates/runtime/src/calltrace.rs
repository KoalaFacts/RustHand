//! A lossless record of what the model was sent and what came back, cheap enough to keep for every call.
//!
//! The trace lives outside every directory the model reads or edits ([`trace_dir`]): it holds the context the model
//! removed, so the model must not be able to look it up there. Two files, in upstream's format:
//!
//! - `blobs.jsonl`: every distinct JSON value once, keyed by the sha256 of its JSON: `{"h": ..., "v": ...}`
//! - `requests.jsonl`: per attempt to call the model, a request line and then its outcome:
//!   `{"n": 7, "kind": "request", "ts": ..., "turn": 5, "frame": h, "key": "input", "keep": 41, "add": [h, ...],
//!   "items": 43, "sha": ..., "bytes": ...}` and `{"n": 7, "kind": "response", "ts": ..., "ok": true, ...}`; per
//!   context edit, the hashes it removed, added (what the model wrote) and the list after it; and notes about a
//!   request, such as a streamed reasoning summary. A Claude request line may also carry `cache_points`: the items
//!   sent with a prompt-cache breakpoint on their last block. The items are stored unmarked, so a breakpoint that
//!   moves from call to call does not make an unchanged item look edited; [`Reader::body`] puts them back.
//!
//! A request is its frame (everything but the item list: model, instructions, tools, settings) with the item list put
//! back under `key`; the list is the first `keep` items of the previous request's list followed by `add`. Retries and
//! the usual append-only growth therefore cost a few hashes per call, and the transcript's items are stored once
//! however often they are sent. `sha` is the sha256 of the bytes sent over HTTP, so a rebuilt request can be checked.
//!
//! Nothing here is shown to the model; the record only grows (resumed sessions continue it).

use crate::pyjson::{dumps, dumps_compact, loads, round_to};
use crate::util::{now, sha};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// Where the item list sits in a stored frame.
const HOLE: &str = "<items>";

/// Where the trace of a run rooted at `root` goes: beside it, never inside. A session in the data directory
/// (`sessions/<id>`) uses `trace/<id>` there; anything else a hidden sibling, `.<name>.trace`.
pub fn trace_dir(root: &Path) -> PathBuf {
    let name = root.file_name().unwrap_or_default();
    let parent = root.parent().unwrap_or(Path::new(""));
    if parent.file_name().is_some_and(|n| n == "sessions") {
        return parent.parent().unwrap_or(Path::new("")).join("trace").join(name);
    }
    let mut hidden = std::ffi::OsString::from(".");
    hidden.push(name);
    hidden.push(".trace");
    parent.join(hidden)
}

/// `items` with a prompt-cache breakpoint on the last content block of each item in `points`.
pub fn mark_cache_points(items: &[Value], points: &[usize]) -> Vec<Value> {
    let mut out = items.to_vec();
    for &i in points {
        let last = out.get_mut(i).and_then(|item| item["content"].as_array_mut()?.last_mut()?.as_object_mut());
        if let Some(block) = last {
            block.insert("cache_control".into(), json!({"type": "ephemeral"}));
        }
    }
    out
}

fn stamp() -> Value {
    round_to(now(), 3).into()
}

pub struct Trace {
    pub dir: PathBuf,
    seen: HashSet<String>,
    /// The last request's number and item hashes.
    n: u64,
    last: Vec<String>,
}

impl Trace {
    pub fn open(dir: &Path) -> io::Result<Trace> {
        std::fs::create_dir_all(dir)?;
        let mut trace = Trace { dir: dir.to_path_buf(), seen: HashSet::new(), n: 0, last: Vec::new() };
        for line in raw_lines(&trace.blobs())? {
            if let Some(h) = line.strip_prefix(br#"{"h":""#).and_then(|rest| rest.get(..64)) {
                trace.seen.insert(String::from_utf8_lossy(h).into_owned());
            }
        }
        for rec in records(&trace.requests())? {
            if rec["kind"] == "request" {
                trace.n = rec["n"].as_u64().unwrap_or(trace.n);
                trace.last = next_list(&trace.last, &rec);
            }
        }
        Ok(trace)
    }

    fn blobs(&self) -> PathBuf {
        self.dir.join("blobs.jsonl")
    }

    fn requests(&self) -> PathBuf {
        self.dir.join("requests.jsonl")
    }

    /// Store a value once; returns its hash.
    pub fn put(&mut self, value: &Value) -> io::Result<String> {
        let text = dumps_compact(value);
        let h = sha(text.as_bytes());
        if !self.seen.contains(&h) {
            append(&self.blobs(), &format!("{{\"h\":\"{h}\",\"v\":{text}}}\n"))?;
            self.seen.insert(h.clone());
        }
        Ok(h)
    }

    fn put_all(&mut self, values: &[Value]) -> io::Result<Vec<String>> {
        values.iter().map(|v| self.put(v)).collect()
    }

    /// Record a request about to be sent (its items unmarked, `cache_points` beside them); returns its number for
    /// [`Trace::response`].
    pub fn request(&mut self, body: &Value, key: &str, turn: i64, cache_points: &[usize]) -> io::Result<u64> {
        let items: &[Value] = body[key].as_array().map_or(&[], Vec::as_slice);
        let hashes = self.put_all(items)?;
        let keep = hashes.iter().zip(&self.last).take_while(|(a, b)| a == b).count();
        let raw = if cache_points.is_empty() {
            dumps(body)
        } else {
            let mut sent = body.clone();
            sent[key] = mark_cache_points(items, cache_points).into();
            dumps(&sent)
        };
        let frame: Map<String, Value> = body
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), if k == key { HOLE.into() } else { v.clone() }))
            .collect();
        self.n += 1;
        let mut rec = json!({"n": self.n, "kind": "request", "ts": stamp(), "turn": turn,
            "frame": self.put(&frame.into())?, "key": key, "keep": keep, "add": hashes[keep..],
            "items": hashes.len(), "sha": sha(raw.as_bytes()), "bytes": raw.len()});
        if !cache_points.is_empty() {
            rec["cache_points"] = cache_points.into();
        }
        self.write(&rec)?;
        self.last = hashes;
        Ok(self.n)
    }

    /// Record how request `n` ended. `fields` is a JSON object; an `output` list in it is stored by its items.
    pub fn response(&mut self, n: u64, ok: bool, mut fields: Value) -> io::Result<()> {
        if let Some(output) = fields["output"].as_array().cloned() {
            fields["output"] = self.put_all(&output)?.into();
        }
        self.write(&with_fields(json!({"n": n, "kind": "response", "ts": stamp(), "ok": ok}), fields))
    }

    /// Something else about request `n`, e.g. a streamed reasoning summary ("summary", `{"text": ...}`).
    pub fn note(&mut self, n: Option<u64>, kind: &str, fields: Value) -> io::Result<()> {
        self.write(&with_fields(json!({"n": n, "kind": kind, "ts": stamp()}), fields))
    }

    /// A context edit: the items before it (`old`, without this turn's tail) and after it (`new`).
    pub fn edit(&mut self, turn: i64, when: &str, old: &[Value], new: &[Value]) -> io::Result<()> {
        let (before, after) = (self.put_all(old)?, self.put_all(new)?);
        let missing_in = |from: &[String], other: &[String]| -> Vec<String> {
            let other: HashSet<&String> = other.iter().collect();
            from.iter().filter(|h| !other.contains(h)).cloned().collect()
        };
        self.write(&json!({"kind": "edit", "ts": stamp(), "turn": turn, "when": when,
            "removed": missing_in(&before, &after), "added": missing_in(&after, &before), "after": after}))
    }

    fn write(&self, rec: &Value) -> io::Result<()> {
        append(&self.requests(), &(dumps_compact(rec) + "\n"))
    }
}

fn with_fields(mut rec: Value, fields: Value) -> Value {
    if let (Some(rec), Value::Object(fields)) = (rec.as_object_mut(), fields) {
        rec.extend(fields);
    }
    rec
}

/// Append in one write, so that lines of two writers cannot mix.
fn append(path: &Path, text: &str) -> io::Result<()> {
    OpenOptions::new().create(true).append(true).open(path)?.write_all(text.as_bytes())
}

// ---- reading ----------------------------------------------------------------------------------------------------- //
fn raw_lines(path: &Path) -> io::Result<impl Iterator<Item = Vec<u8>>> {
    let file = match File::open(path) {
        Ok(f) => Some(f),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    Ok(file.into_iter().flat_map(|f| BufReader::new(f).split(b'\n').map_while(Result::ok)))
}

/// The records of a file; a line cut by a crash mid-write is left out.
fn records(path: &Path) -> io::Result<impl Iterator<Item = Value>> {
    Ok(raw_lines(path)?.filter_map(|line| loads(std::str::from_utf8(&line).ok()?).ok()))
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect()
}

/// A request's item hashes, from the previous request's.
fn next_list(last: &[String], rec: &Value) -> Vec<String> {
    let keep = rec["keep"].as_u64().unwrap_or(0) as usize;
    let mut list = last[..keep.min(last.len())].to_vec();
    list.extend(strings(&rec["add"]));
    list
}

/// Rebuilds what a run's model calls sent and received, and what its context edits did, from its trace dir.
pub struct Reader {
    pub blobs: HashMap<String, Value>,
    /// Request lines by number, each with its whole item list under `list`.
    pub requests: BTreeMap<u64, Value>,
    pub responses: BTreeMap<u64, Vec<Value>>,
    pub edits: Vec<Value>,
    /// E.g. reasoning summaries.
    pub notes: Vec<Value>,
}

impl Reader {
    pub fn open(dir: &Path) -> io::Result<Reader> {
        let mut reader = Reader {
            blobs: HashMap::new(),
            requests: BTreeMap::new(),
            responses: BTreeMap::new(),
            edits: Vec::new(),
            notes: Vec::new(),
        };
        for mut rec in records(&dir.join("blobs.jsonl"))? {
            if let Some(h) = rec["h"].as_str().map(String::from) {
                reader.blobs.insert(h, rec["v"].take());
            }
        }
        let mut last = Vec::new();
        for mut rec in records(&dir.join("requests.jsonl"))? {
            let n = rec["n"].as_u64().unwrap_or(0);
            match rec["kind"].as_str() {
                Some("request") => {
                    last = next_list(&last, &rec);
                    rec["list"] = last.clone().into();
                    reader.requests.insert(n, rec);
                }
                Some("edit") => reader.edits.push(rec),
                Some("response") => reader.responses.entry(n).or_default().push(rec),
                _ => reader.notes.push(rec),
            }
        }
        Ok(reader)
    }

    fn values(&self, hashes: &Value) -> Option<Vec<Value>> {
        strings(hashes).iter().map(|h| self.blobs.get(h).cloned()).collect()
    }

    /// Request `n` exactly as it was sent; `None` when it, or a part of it, is not in the trace.
    pub fn body(&self, n: u64) -> Option<Value> {
        let rec = self.requests.get(&n)?;
        let mut frame = self.blobs.get(rec["frame"].as_str()?)?.clone();
        let points: Vec<usize> =
            rec["cache_points"].as_array().into_iter().flatten().filter_map(|p| Some(p.as_u64()? as usize)).collect();
        frame[rec["key"].as_str()?] = mark_cache_points(&self.values(&rec["list"])?, &points).into();
        Some(frame)
    }

    /// Whether the rebuilt request has the hash of the bytes that were sent.
    pub fn check(&self, n: u64) -> bool {
        self.body(n).is_some_and(|body| self.requests[&n]["sha"] == sha(dumps(&body).as_bytes()).as_str())
    }

    /// What request `n` answered, when it succeeded.
    pub fn output(&self, n: u64) -> Option<Vec<Value>> {
        let ok = self.responses.get(&n)?.iter().find(|r| r["ok"] == true && r["output"].is_array())?;
        self.values(&ok["output"])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(text: &str) -> Value {
        json!({"role": "user", "content": [{"type": "text", "text": text}]})
    }

    fn body(items: &[Value]) -> Value {
        json!({"model": "m", "messages": items, "stream": true})
    }

    #[test]
    fn traces_live_beside_the_session() {
        assert_eq!(trace_dir(Path::new("/home/sessions/abc")), Path::new("/home/trace/abc"));
        assert_eq!(trace_dir(Path::new("/work/run")), Path::new("/work/.run.trace"));
    }

    #[test]
    fn requests_are_rebuilt_exactly_failures_kept_and_edits_name_what_they_cut() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, c) = (item("a"), item("很长\u{1}"), item("c"));
        let first = body(&[a.clone(), b.clone()]);
        {
            let mut t = Trace::open(dir.path()).unwrap();
            assert_eq!(t.request(&first, "messages", 1, &[]).unwrap(), 1);
            t.response(1, false, json!({"status": 503, "error": "overloaded"})).unwrap();
            assert_eq!(t.request(&first, "messages", 1, &[]).unwrap(), 2);
            t.response(2, true, json!({"output": [c.clone()], "usage": {"input_tokens": 3}})).unwrap();
            t.note(Some(2), "summary", json!({"text": "thinking"})).unwrap();
            t.edit(1, "mid-turn", &[a.clone(), b.clone()], std::slice::from_ref(&a)).unwrap();
        }
        // a line cut by a crash, then a process that resumes the session
        append(&dir.path().join("requests.jsonl"), "{\"n\": 3, \"kind\n").unwrap();
        let mut t = Trace::open(dir.path()).unwrap();
        let third = body(&[a.clone(), c.clone()]);
        assert_eq!(t.request(&third, "messages", 2, &[0]).unwrap(), 3);

        let r = Reader::open(dir.path()).unwrap();
        assert_eq!(r.requests.keys().copied().collect::<Vec<_>>(), [1, 2, 3]);
        assert!([1, 2, 3].iter().all(|n| r.check(*n)));
        assert_eq!(r.body(2).unwrap(), first);
        assert_eq!((&r.requests[&2]["keep"], &r.requests[&2]["add"]), (&json!(2), &json!([]))); // the retry
        assert_eq!((&r.requests[&3]["keep"], &r.requests[&3]["items"]), (&json!(1), &json!(2)));
        let sent = r.body(3).unwrap();
        assert_eq!(sent["messages"][0]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(sent["messages"][1], c);
        assert_eq!((&r.responses[&1][0]["status"], r.output(1)), (&json!(503), None));
        assert_eq!(r.output(2).unwrap(), std::slice::from_ref(&c));
        assert_eq!(r.notes[0]["text"], "thinking");
        let edit = &r.edits[0];
        assert_eq!(edit["added"], json!([]));
        assert_eq!(r.blobs[edit["removed"][0].as_str().unwrap()], b); // what was cut is kept
        assert_eq!(edit["after"], json!([r.requests[&1]["list"][0]]));
        // every value is stored once
        let blobs = std::fs::read_to_string(dir.path().join("blobs.jsonl")).unwrap();
        assert_eq!(blobs.lines().count(), r.blobs.len());
    }

    /// The same calls made with upstream's Python module give these hashes and this blob file.
    #[test]
    fn hashes_are_upstreams() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = Trace::open(dir.path()).unwrap();
        t.request(&json!({"model": "m", "input": [{"a": 1.0, "b": "é"}], "store": false}), "input", 1, &[]).unwrap();
        let r = Reader::open(dir.path()).unwrap();
        assert_eq!(r.requests[&1]["sha"], "b91c3a139c3aeff0b19934ad09bca9717be868a801a6bb3258b5262dbb70c966");
        assert_eq!(
            sha(&std::fs::read(dir.path().join("blobs.jsonl")).unwrap()),
            "d01868a9ec11f7a77767d33f47c58af3e9536e592d32e4e48166b2378c0b17c1"
        );
    }
}
