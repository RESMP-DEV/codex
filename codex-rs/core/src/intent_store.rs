use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use chrono::Utc;
use codex_protocol::ThreadId;
use serde::Deserialize;
use serde::Serialize;

/// Maximum total byte size of ask text in one thread's intent document.
pub const MAX_INTENT_ANCHOR_BYTES: usize = 2_048;

/// One operator ask, normalized and bounded to the anchor's byte cap. The
/// block renders a head and tail window of a long one.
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
    pub updated_at: String,
}

pub fn intent_file_path(codex_home: &Path, thread_id: ThreadId) -> PathBuf {
    codex_home.join("intents").join(format!("{thread_id}.json"))
}

/// Atomically replaces the thread's intent document.
pub fn save_intent(
    codex_home: &Path,
    thread_id: ThreadId,
    asks: &[IntentAsk],
) -> std::io::Result<()> {
    let path = intent_file_path(codex_home, thread_id);
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("intent file path missing parent directory"))?;
    std::fs::create_dir_all(parent)?;

    let doc = IntentDocument {
        asks: asks.to_vec(),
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
        save_intent(dir.path(), thread_id, &asks).expect("save intent");

        let loaded = load_intent(dir.path(), thread_id)
            .expect("load saved")
            .expect("intent should exist");
        assert_eq!(loaded.asks, asks);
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

        save_intent(dir.path(), thread_id, &[]).expect("save over the corrupt file");
        assert_eq!(
            load_intent(dir.path(), thread_id)
                .expect("load")
                .expect("document")
                .asks,
            Vec::<IntentAsk>::new()
        );
    }
}
