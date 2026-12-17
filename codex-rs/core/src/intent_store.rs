use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use chrono::Utc;
use codex_protocol::ThreadId;
use serde::Deserialize;
use serde::Serialize;

/// Maximum total byte size of ask text in one thread's intent document.
///
/// The anchor is re-injected on every turn next to the uncompacted history, so
/// its budget has to pay for a repeat of context that is already there. The
/// earlier budget of 80 KB (`COMPACT_USER_MESSAGE_MAX_TOKENS * 4`) repeated
/// far too much of the thread on every turn.
///
/// It also assumed four bytes per token, which underestimates CJK and other
/// multi-byte text: those run at one to two bytes per token, so a
/// byte-only cap lets far more real tokens through than it appears to.
///
/// 32 KB with [`MAX_INTENT_ANCHOR_TOKENS`] estimated tokens is a conservative
/// repeat budget that still fits typical threads without pressuring
/// compaction: the operator text of thread 01a274ce was about 18.7 KB and the
/// 501-message test thread is about 19 KB, both comfortably inside it.
pub const MAX_INTENT_ANCHOR_BYTES: usize = 32_000;

/// Maximum estimated token size of the ask text in one thread's intent
/// document.
///
/// The estimate counts ASCII bytes at four bytes per token and every
/// non-ASCII character as one token, so CJK and other multi-byte text is
/// never underestimated.
pub const MAX_INTENT_ANCHOR_TOKENS: usize = 8_000;

/// One operator ask, normalized and bounded to the anchor's byte cap. The
/// block renders it verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntentAsk {
    pub text: String,
}

/// The thread's outstanding operator asks, oldest first. The first entry is
/// the thread's root objective.
///
/// This file is the authoritative record of the asks. A summary compaction
/// keeps only a budgeted subset of user messages, so an anchor rebuilt from
/// history alone loses the root ask in a long thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntentDocument {
    pub asks: Vec<IntentAsk>,
    /// Ask text the operator has explicitly retired, such as "not your task"
    /// or "drop it". A retired ask must not come back after a summary
    /// compaction drops the message that retired it.
    #[serde(default)]
    pub retired: Vec<String>,
    /// Standing-constraint keys the operator has explicitly retired. Kept
    /// beside the asks so a retired constraint cannot come back from a carried
    /// block after the message that retired it is compacted away.
    #[serde(default)]
    pub retired_constraints: Vec<String>,
    pub updated_at: String,
}

/// Bounds the persisted retirement sets so a long-running thread cannot grow
/// the intent document without limit. The most recent entries are kept.
const MAX_RETIRED_BYTES: usize = 8_000;

fn bound_retired(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values.dedup();
    let mut total = 0_usize;
    let mut kept = Vec::new();
    for value in values.into_iter().rev() {
        let size = value.len() + 1;
        if total.saturating_add(size) > MAX_RETIRED_BYTES {
            break;
        }
        total += size;
        kept.push(value);
    }
    kept.reverse();
    kept
}

pub fn intent_file_path(codex_home: &Path, thread_id: ThreadId) -> PathBuf {
    codex_home.join("intents").join(format!("{thread_id}.json"))
}

/// Atomically replaces the thread's intent document.
///
/// `retired` is persisted beside the live asks so a later correction survives
/// a summary compaction that drops the message carrying it. The list is
/// normalized to a sorted, deduplicated vector so the file is stable.
pub fn save_intent(
    codex_home: &Path,
    thread_id: ThreadId,
    asks: &[IntentAsk],
    retired: &[String],
    retired_constraints: &[String],
) -> std::io::Result<()> {
    let path = intent_file_path(codex_home, thread_id);
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("intent file path missing parent directory"))?;
    std::fs::create_dir_all(parent)?;

    let retired = bound_retired(retired.to_vec());
    let retired_constraints = bound_retired(retired_constraints.to_vec());

    let doc = IntentDocument {
        asks: asks.to_vec(),
        retired,
        retired_constraints,
        updated_at: Utc::now().to_rfc3339(),
    };
    let bytes = serde_json::to_vec_pretty(&doc).map_err(std::io::Error::other)?;

    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(&bytes)?;
    tmp.flush()?;
    tmp.persist(&path).map_err(|err| err.error)?;
    Ok(())
}

/// Reads the thread's intent document. A missing file is `None`; a file that
/// does not parse is an `InvalidData` error, which callers treat as an empty
/// document and overwrite on the next save.
pub fn load_intent(
    codex_home: &Path,
    thread_id: ThreadId,
) -> std::io::Result<Option<IntentDocument>> {
    let path = intent_file_path(codex_home, thread_id);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let doc = serde_json::from_slice::<IntentDocument>(&bytes)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            Ok(Some(doc))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let thread_id = ThreadId::new();
        assert_eq!(
            load_intent(dir.path(), thread_id)
                .expect("load missing")
                .is_none(),
            true
        );

        let asks = vec![
            IntentAsk {
                text: "Write tests for intent store".to_string(),
            },
            IntentAsk {
                text: "Wire intent context".to_string(),
            },
        ];
        save_intent(
            dir.path(),
            thread_id,
            &asks,
            &["Retired ask".to_string(), "Retired ask".to_string()],
            &["Retired constraint".to_string()],
        )
        .expect("save intent");

        let loaded = load_intent(dir.path(), thread_id)
            .expect("load saved")
            .expect("intent should exist");
        assert_eq!(loaded.asks, asks);
        assert_eq!(loaded.retired, vec!["Retired ask".to_string()]);
        assert_eq!(
            loaded.retired_constraints,
            vec!["Retired constraint".to_string()]
        );
        assert!(!loaded.updated_at.is_empty());
    }

    #[test]
    fn a_corrupt_file_is_reported_and_replaced_by_the_next_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let thread_id = ThreadId::new();
        let path = intent_file_path(dir.path(), thread_id);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, b"{\"asks\": [{\"text\": \"Fix the").expect("write corrupt");

        let error = load_intent(dir.path(), thread_id)
            .expect_err("a corrupt file is an error, not an empty document");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);

        save_intent(dir.path(), thread_id, &[], &[], &[]).expect("save over the corrupt file");
        assert_eq!(
            load_intent(dir.path(), thread_id)
                .expect("load")
                .expect("document")
                .asks,
            Vec::<IntentAsk>::new()
        );
        assert_eq!(
            load_intent(dir.path(), thread_id)
                .expect("load")
                .expect("document")
                .retired,
            Vec::<String>::new()
        );
        assert_eq!(
            load_intent(dir.path(), thread_id)
                .expect("load")
                .expect("document")
                .retired_constraints,
            Vec::<String>::new()
        );
    }
}
