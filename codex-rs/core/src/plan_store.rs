use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::UpdatePlanArgs;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanDocument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    #[serde(alias = "plan")]
    pub steps: Vec<PlanItemArg>,
    pub updated_at: String,
}

impl PlanDocument {
    pub fn from_args(args: &UpdatePlanArgs) -> Self {
        Self {
            explanation: args.explanation.clone(),
            steps: args.plan.clone(),
            updated_at: Utc::now().to_rfc3339(),
        }
    }

    pub fn into_update_plan_args(self) -> UpdatePlanArgs {
        UpdatePlanArgs {
            explanation: self.explanation,
            plan: self.steps,
        }
    }
}

pub fn plan_file_path(codex_home: &Path, thread_id: ThreadId) -> PathBuf {
    codex_home.join("plans").join(format!("{thread_id}.json"))
}

pub fn save_plan(
    codex_home: &Path,
    thread_id: ThreadId,
    args: &UpdatePlanArgs,
) -> std::io::Result<()> {
    let path = plan_file_path(codex_home, thread_id);
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("plan file path missing parent directory"))?;
    std::fs::create_dir_all(parent)?;

    let doc = PlanDocument::from_args(args);
    let bytes = serde_json::to_vec_pretty(&doc).map_err(std::io::Error::other)?;

    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(&bytes)?;
    tmp.flush()?;
    tmp.persist(&path).map_err(|err| err.error)?;
    Ok(())
}

pub fn load_plan(codex_home: &Path, thread_id: ThreadId) -> std::io::Result<Option<PlanDocument>> {
    let path = plan_file_path(codex_home, thread_id);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let doc = serde_json::from_slice::<PlanDocument>(&bytes)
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
    use codex_protocol::plan_tool::StepStatus;
    use pretty_assertions::assert_eq;

    fn plan_args(step: &str) -> UpdatePlanArgs {
        UpdatePlanArgs {
            explanation: None,
            plan: vec![PlanItemArg {
                step: step.to_string(),
                status: StepStatus::InProgress,
            }],
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_failed_save_leaves_the_stored_plan_untouched() {
        // The handler reports a failed save to the model instead of a new plan;
        // that is only honest if the plan on disk is still the old one.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let thread_id = ThreadId::new();
        save_plan(dir.path(), thread_id, &plan_args("Plan A")).expect("save plan A");

        let plans_dir = dir.path().join("plans");
        std::fs::set_permissions(&plans_dir, std::fs::Permissions::from_mode(0o555))
            .expect("make plans read-only");
        let failed = save_plan(dir.path(), thread_id, &plan_args("Plan B"));
        std::fs::set_permissions(&plans_dir, std::fs::Permissions::from_mode(0o755))
            .expect("restore plans directory");

        // A privileged process (root, or an ACL that ignores the mode bits)
        // can write anyway; then this fixture cannot exercise the failure.
        if failed.is_ok() {
            return;
        }
        let stored = load_plan(dir.path(), thread_id)
            .expect("load")
            .expect("plan A is still stored");
        assert_eq!(stored.steps[0].step, "Plan A");
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let thread_id = ThreadId::new();
        assert_eq!(
            load_plan(dir.path(), thread_id)
                .expect("load missing")
                .is_none(),
            true
        );

        let args = UpdatePlanArgs {
            explanation: Some("Initial plan".to_string()),
            plan: vec![
                PlanItemArg {
                    step: "Write tests".to_string(),
                    status: StepStatus::InProgress,
                },
                PlanItemArg {
                    step: "Implement store".to_string(),
                    status: StepStatus::Pending,
                },
            ],
        };
        save_plan(dir.path(), thread_id, &args).expect("save plan");

        let loaded = load_plan(dir.path(), thread_id)
            .expect("load saved")
            .expect("plan should exist");
        assert_eq!(loaded.explanation.as_deref(), Some("Initial plan"));
        assert_eq!(
            serde_json::to_value(&loaded.steps).expect("serialize steps"),
            serde_json::to_value(&args.plan).expect("serialize steps")
        );
        assert!(!loaded.updated_at.is_empty());
        assert!(
            serde_json::to_value(loaded.into_update_plan_args()).expect("serialize args")
                == serde_json::to_value(&args).expect("serialize args")
        );
    }
}
