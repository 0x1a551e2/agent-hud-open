//! A conversation's metadata, the blob its database keeps: the conversation
//! it was started from, its role, agent name, folder and creation time.
use crate::{legacy_database, Log};
use agent_hud_agents::antigravity::proto as antigravity_proto;
use agent_hud_agents::transcript::{metering::MarkKind, sql_tables};
use rusqlite::Connection;
use serde_json::json;
use std::path::{Path, PathBuf};

pub(super) fn trajectory_metadata(client: &Connection) -> antigravity_proto::TrajectoryMetadata {
    let Ok(tables) = sql_tables(client) else {
        return Default::default();
    };
    if !tables.contains("trajectory_metadata_blob") {
        return Default::default();
    }
    client
        .query_row(
            "SELECT data FROM trajectory_metadata_blob LIMIT 1",
            [],
            |row| match row.get_ref(0)? {
                rusqlite::types::ValueRef::Blob(b) if b.len() <= 1024 * 1024 => {
                    Ok(antigravity_proto::metadata(b).unwrap_or_default())
                }
                _ => Ok(Default::default()),
            },
        )
        .unwrap_or_default()
}

/// Resolves the parent conversation id from Antigravity's trajectory metadata:
/// explicit parent (field 5), workflow caller (field 12.1.1), or a distinct
/// root conversation (field 6).
pub(super) fn parent_id<'a>(
    meta: &'a antigravity_proto::TrajectoryMetadata,
    self_id: &str,
) -> Option<&'a str> {
    meta.parent_id
        .as_deref()
        .filter(|id| !id.is_empty() && *id != self_id)
        .or_else(|| {
            meta.workflow_parent_id
                .as_deref()
                .filter(|id| !id.is_empty() && *id != self_id)
        })
        .or_else(|| {
            meta.root_id
                .as_deref()
                .filter(|id| !id.is_empty() && *id != self_id)
        })
}

/// Whether the trajectory metadata identifies a subagent (by parent/workflow
/// provenance or a non-empty subagent name/role).
pub(super) fn is_subagent(meta: &antigravity_proto::TrajectoryMetadata, self_id: &str) -> bool {
    parent_id(meta, self_id).is_some()
        || meta.agent_name.as_deref().is_some_and(|n| !n.is_empty())
        || meta.role.as_deref().is_some_and(|r| !r.is_empty())
}

pub(super) fn subagent_caption(meta: &antigravity_proto::TrajectoryMetadata) -> Option<String> {
    meta.role
        .clone()
        .or_else(|| meta.workflow_label.clone())
        .or_else(|| {
            meta.agent_name
                .as_deref()
                .filter(|n| !n.is_empty())
                .map(|n| format!("Subagent · {n}"))
        })
}

fn sibling_db(path: &Path, raw_id: &str) -> Option<PathBuf> {
    let brain = path
        .ancestors()
        .find(|dir| dir.file_name().and_then(|n| n.to_str()) == Some("brain"))?;
    let db = brain.parent()?.join("conversations").join(format!("{raw_id}.db"));
    db.is_file().then_some(db)
}

/// Populates subagent provenance on an Antigravity `transcript.jsonl` log from
/// its sibling `conversations/<id>.db` so newly created or reset transcripts do
/// not appear as independent top-level conversations while waiting for the
/// three-stage database reader.
pub(crate) fn enrich_transcript(path: &Path, log: &mut Log) {
    if log.source != "antigravity"
        || log.live.parent_id.is_some()
        || log.source_state["metaChecked"] == true
    {
        return;
    }
    let Some(raw) = log.id.strip_prefix("antigravity:") else {
        return;
    };
    let Some(db_path) = sibling_db(path, raw) else {
        return;
    };
    let Ok(reader) = legacy_database::ReadOnlyDatabase::open(&db_path) else {
        return;
    };
    let meta = trajectory_metadata(&reader.connection);
    let raw_parent = parent_id(&meta, raw);
    if is_subagent(&meta, raw) {
        if let Some(parent) = raw_parent {
            log.live.parent_id = Some(format!("antigravity:{parent}"));
        }
        log.live.is_subagent = true;
        log.prompts = Default::default();
        log.meter_marks.retain(|mark| mark.kind != MarkKind::Prompt);
        if log.cwd.is_none() {
            log.cwd = meta.cwd.clone();
        }
        if let Some(caption) = subagent_caption(&meta) {
            log.naming.name(0, Some(&caption));
        }
        log.source_state["metaChecked"] = json!(true);
    } else if meta.root_id.is_some() || meta.created_at.is_some() || meta.cwd.is_some() {
        log.source_state["metaChecked"] = json!(true);
    }
}
