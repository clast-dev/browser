use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use clast_browser_sdk::{Client, SecretValue, Tab, WorkflowStep};
use serde_json::Value;

use crate::{Failure, terminal};

pub(crate) struct Input {
    steps: Vec<WorkflowStep>,
    secrets: BTreeMap<String, SecretValue>,
}

impl Input {
    pub(crate) async fn read(file: Option<&Path>) -> Result<Self, Failure> {
        let input = match file.filter(|path| *path != Path::new("-")) {
            Some(path) => tokio::fs::read(path).await,
            None => {
                let mut input = Vec::new();
                std::io::stdin().read_to_end(&mut input).map(|_| input)
            }
        }
        .map_err(|e| Failure::Workflow(format!("reading workflow: {e}")))?;
        let value = serde_json::from_slice(&input).map_err(|e| {
            Failure::Workflow(format!(
                "invalid workflow JSON at line {}, column {}",
                e.line(),
                e.column()
            ))
        })?;
        Self::parse(value)
    }

    fn parse(value: Value) -> Result<Self, Failure> {
        let invalid = || {
            Failure::Workflow(
                "invalid workflow: expected a step array or an object with steps and optional string-valued secrets"
                    .into(),
            )
        };
        let (steps, secrets) = match value {
            Value::Object(mut object) => {
                let steps = object.remove("steps").ok_or_else(invalid)?;
                let secrets = object.remove("secrets");
                if !object.is_empty() {
                    return Err(invalid());
                }
                (steps, secrets)
            }
            steps => (steps, None),
        };
        // A decoder error can quote rejected JSON values, including secrets.
        let steps = serde_json::from_value(steps)
            .map_err(|_| Failure::Workflow("invalid workflow steps".into()))?;
        let secrets = secrets
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| invalid())?
            .unwrap_or_default();
        Ok(Self { steps, secrets })
    }

    pub(crate) async fn run(self, client: &mut Client, tab: &Tab) -> Result<(), Failure> {
        let report = client
            .automation()
            .workflow_with_secrets(tab, self.steps, self.secrets)
            .await?;
        terminal::print_json(&serde_json::to_string(&report).expect("workflow report serializes"));
        if let Some(failed) = report.failed {
            return Err(Failure::Workflow(format!(
                "workflow step {} failed",
                failed.step
            )));
        }
        Ok(())
    }
}
