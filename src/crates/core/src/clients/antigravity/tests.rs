use super::marks::TAIL;
use super::*;
use crate::{AgentHudCore, SourceRoot};
use serde_json::json;
use std::{fs, ops::Range};

fn varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// A protobuf varint field.
fn number(field: u64, value: u64) -> Vec<u8> {
    let mut out = vec![];
    varint(field << 3, &mut out);
    varint(value, &mut out);
    out
}

/// A protobuf length-delimited field.
fn bytes(field: u64, value: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    varint(field << 3 | 2, &mut out);
    varint(value.len() as u64, &mut out);
    out.extend_from_slice(value);
    out
}

/// A model call as `gen_metadata` keeps it: 10 tokens in, 1 out, its reply
/// id and its time.
fn call(idx: i64) -> Vec<u8> {
    let usage = [
        number(2, 10),
        number(3, 1),
        bytes(11, format!("r{idx}").as_bytes()),
    ]
    .concat();
    let time = bytes(4, &number(1, 1_792_470_000 + idx as u64));
    bytes(
        1,
        &[
            bytes(4, &usage),
            bytes(9, &time),
            bytes(19, b"gemini-3-pro"),
        ]
        .concat(),
    )
}

/// Model calls and a step for each, in a conversation database.
fn add(db: &Connection, calls: Range<i64>) {
    for idx in calls {
        db.execute(
            "INSERT INTO gen_metadata VALUES(?1,?2)",
            params![idx, call(idx)],
        )
        .unwrap();
        db.execute("INSERT INTO steps(metadata) VALUES(x'')", [])
            .unwrap();
    }
}

fn conversation(path: &Path, calls: Range<i64>) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY,data BLOB);
         CREATE TABLE steps(id INTEGER PRIMARY KEY,metadata BLOB);",
    )
    .unwrap();
    add(&db, calls);
    db
}

/// Every page of a read from `cursor`: its records' keys, and the watermark
/// it leaves once finished.
fn read_through(
    client: &Connection,
    ledger: &Connection,
    path: &Path,
    mut cursor: Value,
) -> (Vec<String>, Value) {
    let mut keys = vec![];
    for _ in 0..100 {
        let page = read(client, ledger, path, "g1", &cursor).unwrap();
        keys.extend(page.records.into_iter().map(|record| record.key));
        match page.cursor {
            Some(next) => cursor = next,
            None => {
                return (
                    keys,
                    page.watermark.expect("a finished read leaves a watermark"),
                )
            }
        }
    }
    panic!("the read did not finish");
}

#[test]
fn a_finished_conversation_is_read_again_from_its_tail_not_its_start() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("c1.db");
    let client = conversation(&path, 1..1201);
    let ledger = Connection::open_in_memory().unwrap();
    crate::database::schema(&ledger).unwrap();
    let (keys, watermark) = read_through(&client, &ledger, &path, Value::Null);
    assert_eq!(keys.len(), 1200);
    // Unchanged, a read from the watermark takes up only the last calls, and
    // leaves the same watermark rather than one further back.
    let (again, same) = read_through(&client, &ledger, &path, watermark.clone());
    assert_eq!(again.len(), TAIL as usize);
    assert_eq!(same, watermark);
    // New calls are read once, with the tail before them.
    add(&client, 1201..1206);
    let (grown, next) = read_through(&client, &ledger, &path, watermark);
    assert_eq!(grown.len(), TAIL as usize + 5);
    assert!(grown.contains(&"antigravity:c1:r1205".to_owned()));
    assert_eq!(next["turnsLast"], 1205);
    assert_eq!(next["stepsLast"], 1205);
}

#[test]
fn a_read_writes_the_ledger_once_a_page_and_nothing_for_rows_it_knows() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("c1.db");
    let client = conversation(&path, 1..1201);
    let ledger_path = temp.path().join("ledger.sqlite");
    let ledger = Connection::open(&ledger_path).unwrap();
    ledger
        .query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
        .unwrap();
    crate::database::schema(&ledger).unwrap();
    // The log is emptied here and never again, so its length is all the
    // read wrote.
    ledger
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    ledger
        .query_row("PRAGMA wal_autocheckpoint=0", [], |_| Ok(()))
        .unwrap();
    let (_, watermark) = read_through(&client, &ledger, &path, Value::Null);
    // A commit for each of the 1,200 calls writes the log well past 4 MB;
    // a commit a page of them writes under half of that.
    let log = fs::metadata(temp.path().join("ledger.sqlite-wal"))
        .unwrap()
        .len();
    assert!(
        log < 3 * 1024 * 1024,
        "the ledger's log grew to {log} bytes"
    );
    // The tail read again unchanged writes no row.
    let before = ledger.total_changes();
    read_through(&client, &ledger, &path, watermark);
    assert_eq!(ledger.total_changes(), before);
}

#[test]
fn a_conversation_written_during_its_read_goes_on_from_the_tail() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("antigravity");
    fs::create_dir_all(root.join("conversations")).unwrap();
    let client = conversation(&root.join("conversations/c1.db"), 1..1201);
    let mut core = AgentHudCore::new(
        vec![SourceRoot {
            path: root.clone(),
            provider: "antigravity",
        }],
        temp.path().join("hud"),
    );
    // A whole read takes three pages of each of its three stages; the client
    // writes a call while the first stage is read.
    let mut passes = 0;
    let mut snapshot = Value::Null;
    while passes == 0 || !core.reads.pending.is_empty() {
        assert!(passes < 30, "the read did not finish");
        if passes == 2 {
            add(&client, 1201..1202);
        }
        snapshot = core.request("snapshot", json!({})).unwrap();
        passes += 1;
    }
    // The nine pages, then the tail's three, not a second whole read.
    assert_eq!(passes, 12);
    assert_eq!(snapshot["totals"]["total"], 1201 * 11);
}

#[test]
fn annotation_titles_decode_escaped_utf8_and_skip_other_title_words() {
    let temp = tempfile::tempdir().unwrap();
    let conversations = temp.path().join("conversations");
    fs::create_dir_all(temp.path().join("annotations")).unwrap();
    fs::create_dir_all(&conversations).unwrap();
    fs::write(
        temp.path().join("annotations/c1.pbtxt"),
        "subtitle_hint { }\ntitle \"x\"\ntitle: \"\\344\\275\\240\\345\\245\\275 \\xe4\\xb8\\x96\\u754c\"\n",
    )
    .unwrap();
    assert_eq!(
        title(&conversations.join("c1.db")).as_deref(),
        Some("你好 世界")
    );
}

fn attach_metadata(db: &Connection, blob: &[u8]) {
    db.execute_batch("CREATE TABLE trajectory_metadata_blob(data BLOB);").unwrap();
    db.execute("INSERT INTO trajectory_metadata_blob VALUES(?1)", [blob]).unwrap();
}

fn workflow_meta(created_sec: u64, root_id: &str, caller_id: &str, label: &str) -> Vec<u8> {
    let inner = [bytes(1, caller_id.as_bytes()), bytes(4, label.as_bytes())].concat();
    [
        bytes(2, &number(1, created_sec)),
        bytes(4, &bytes(1, b"cluster_worker")),
        bytes(6, root_id.as_bytes()),
        bytes(12, &bytes(1, &inner)),
    ]
    .concat()
}

#[test]
fn workflow_subagent_metadata_links_parent_and_human_root_stays_top_level() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("antigravity");
    fs::create_dir_all(root.join("conversations")).unwrap();
    let now_sec = (chrono::Utc::now().timestamp() - 60) as u64;

    let parent_db = conversation(&root.join("conversations/root-1.db"), 1..2);
    let human_meta = [bytes(2, &number(1, now_sec)), bytes(6, b"root-1")].concat();
    attach_metadata(&parent_db, &human_meta);

    let child_db = conversation(&root.join("conversations/wf-1.db"), 1..2);
    let meta = workflow_meta(now_sec + 5, "root-1", "root-1", "cluster_01-worker");
    attach_metadata(&child_db, &meta);

    let mut core = AgentHudCore::new(
        vec![SourceRoot {
            path: root,
            provider: "antigravity",
        }],
        temp.path().join("hud"),
    );
    for _ in 0..20 {
        core.request("snapshot", json!({})).unwrap();
        if core.reads.pending.is_empty() {
            break;
        }
    }
    assert!(core.reads.pending.is_empty());

    let roots = core.request("sessions", json!({"scope": "all"})).unwrap();
    let root_ids = roots["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(root_ids, vec!["antigravity:root-1"]);

    let children = core
        .request("sessions", json!({"scope": "all", "parentId": "antigravity:root-1"}))
        .unwrap();
    let items = children["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "antigravity:wf-1");
    assert_eq!(items[0]["title"], "cluster_01-worker");
    assert_eq!(items[0]["parentId"], "antigravity:root-1");
}

#[test]
fn transcript_reads_sibling_metadata_before_database_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("antigravity");
    fs::create_dir_all(root.join("conversations")).unwrap();
    let now = chrono::Utc::now();
    let now_sec = (now.timestamp() - 60) as u64;

    let child_db = conversation(&root.join("conversations/wf-2.db"), 1..2);
    let meta = workflow_meta(now_sec, "root-2", "root-2", "wf-worker");
    attach_metadata(&child_db, &meta);

    let logs_dir = root.join("brain/wf-2/.system_generated/logs");
    fs::create_dir_all(&logs_dir).unwrap();
    let at = now.to_rfc3339();
    let u = json!({"step_index":0,"type":"USER_INPUT","created_at":at,"content":"Worker"});
    let p = json!({"step_index":1,"type":"PLANNER_RESPONSE","created_at":at,"status":"DONE"});
    fs::write(logs_dir.join("transcript.jsonl"), format!("{u}\n{p}\n")).unwrap();

    let mut core = AgentHudCore::new(
        vec![SourceRoot {
            path: root,
            provider: "antigravity",
        }],
        temp.path().join("hud"),
    );
    // One pass reads transcript.jsonl immediately while wf-2.db is still at stage 0.
    core.request("snapshot", json!({})).unwrap();

    let roots = core.request("sessions", json!({"scope": "all"})).unwrap();
    assert!(roots["items"].as_array().unwrap().is_empty());

    let all = core
        .request("sessions", json!({"scope": "all", "rootsOnly": false}))
        .unwrap();
    let items = all["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "antigravity:wf-2");
    assert_eq!(items[0]["parentId"], "antigravity:root-2");
    assert_eq!(items[0]["title"], "wf-worker");
}
