//! Record the compute boundary in ordered experiments. Playback never opens a worker socket.
use crate::compute::{Execution, TaskRequest};
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    signature: String,
    outcome: Result<Execution, String>,
}

pub type Entries = BTreeMap<u64, Entry>;

#[derive(Debug)]
struct Session {
    entries: Entries,
    replay: bool,
    remaining: usize,
    failure: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TaskJournal(Option<Arc<Mutex<Session>>>);

impl TaskJournal {
    pub fn new(replay: Option<Entries>, budget: usize) -> Self {
        Self(Some(Arc::new(Mutex::new(Session {
            replay: replay.is_some(),
            entries: replay.unwrap_or_default(),
            remaining: budget,
            failure: None,
        }))))
    }

    pub fn invoke(
        &self,
        request: &TaskRequest,
        endpoints: &[String],
        execute: impl FnOnce() -> Result<Execution, String>,
    ) -> Result<Execution, String> {
        let Some(session) = &self.0 else {
            return execute();
        };
        let mut hash = Sha256::new();
        // Wall time remaining can differ between attempts. The logical deadline is
        // checked independently by the controller before applying the terminal result.
        serde_json::to_writer(
            &mut hash,
            &(
                &request.owner,
                request.generation,
                request.seed,
                request.input_version,
                request.state_version,
                request.model_version,
                &request.operation,
                &request.code_version,
                endpoints,
                &request.a,
                &request.b,
            ),
        )
        .map_err(|e| e.to_string())?;
        let signature = format!("{:x}", hash.finalize());
        {
            let mut s = session.lock().unwrap();
            if s.replay {
                if let Some(e) = s.entries.remove(&request.task_id) {
                    if e.signature == signature {
                        return e.outcome;
                    }
                }
                let error = format!("missing or incompatible journal task {}", request.task_id);
                s.failure = Some(error.clone());
                return Err(error);
            }
        }
        let outcome = execute();
        let bytes = 256
            + match &outcome {
                Ok(ex) => ex.output.bytes() + ex.worker_id.len(),
                Err(error) => error.len(),
            };
        let mut s = session.lock().unwrap();
        if bytes > s.remaining || s.entries.contains_key(&request.task_id) {
            let error = "incomplete journal: capacity or duplicate task".to_string();
            s.failure = Some(error.clone());
            return Err(error);
        }
        s.remaining -= bytes;
        s.entries.insert(
            request.task_id,
            Entry {
                signature,
                outcome: outcome.clone(),
            },
        );
        outcome
    }

    pub fn finish(&self) -> Result<Entries> {
        let Some(session) = &self.0 else {
            return Ok(Entries::new());
        };
        let mut s = session.lock().unwrap();
        if let Some(error) = &s.failure {
            bail!("{error}");
        }
        ensure!(
            !s.replay || s.entries.is_empty(),
            "unused journal task outcomes"
        );
        Ok(std::mem::take(&mut s.entries))
    }
}
