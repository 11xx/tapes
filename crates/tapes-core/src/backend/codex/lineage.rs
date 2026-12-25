use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::backend::timestamp;
use crate::lineage::SourceRef;
use agent_tapes_discovery::StoreCatalog;

/// Recordings whose headers the lineage read will open while looking for
/// children. Well above any store seen in practice, so it bounds a
/// pathological one without hiding a real child.
pub(super) const MAX_LINEAGE_PROBES: usize = 5_000;
/// The function call Codex records when a session spawns another agent.
const SPAWN_AGENT: &str = "spawn_agent";
/// The status an agent report carries once that agent has finished.
const AGENT_COMPLETED: &str = "completed";

/// One agent a parent drove, as its own records name it. The key is the agent
/// path, which is what a child's header and the parent's outputs share.
#[derive(Default)]
pub(super) struct SpawnedAgent {
    pub(super) task_name: Option<String>,
    pub(super) nickname: Option<String>,
    pub(super) model: Option<String>,
    pub(super) spawned_at: Option<chrono::DateTime<chrono::Utc>>,
    pub(super) completed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub(super) disposition: Option<String>,
    pub(super) session_id: Option<String>,
    pub(super) source: Vec<SourceRef>,
}

/// A child recording found by its header.
#[derive(Clone, Debug)]
pub(super) struct ChildHeader {
    pub(super) thread_id: String,
    pub(super) agent_path: String,
    pub(super) nickname: Option<String>,
    pub(super) path: PathBuf,
}

/// The agents a rollout's own records say it drove. A `spawn_agent` call
/// carries the request and its output names the path the agent runs under;
/// every call that reports on agents answers with their statuses under those
/// same paths, so an agent whose spawn is behind the read bound is still
/// named by the report that mentions it.
#[derive(Default)]
pub(super) struct SpawnedAgents {
    pub(super) agents: HashMap<String, SpawnedAgent>,
    /// Spawn calls whose output has not been read yet.
    spawns: HashMap<String, SpawnedAgent>,
}

impl SpawnedAgents {
    pub(super) fn observe(&mut self, value: &Value) {
        if value["type"] != "response_item" {
            return;
        }
        let payload = &value["payload"];
        let ts = timestamp(&value["timestamp"]);
        let call_id = payload["call_id"].as_str().unwrap_or_default().to_owned();
        match payload["type"].as_str() {
            Some("function_call") if payload["name"] == SPAWN_AGENT => {
                let arguments = payload_json(&payload["arguments"]);
                self.spawns.insert(
                    call_id.clone(),
                    SpawnedAgent {
                        task_name: arguments["task_name"].as_str().map(str::to_owned),
                        model: arguments["model"].as_str().map(str::to_owned),
                        spawned_at: ts,
                        source: vec![SourceRef::Record { native_id: call_id }],
                        ..SpawnedAgent::default()
                    },
                );
            }
            Some("function_call_output") => {
                let output = payload_json(&payload["output"]);
                if let Some(spawn) = self.spawns.remove(&call_id) {
                    let Some(path) = output["task_name"].as_str() else {
                        return;
                    };
                    let agent = self.agents.entry(path.to_owned()).or_default();
                    agent.task_name = spawn.task_name;
                    agent.model = spawn.model;
                    agent.spawned_at = spawn.spawned_at;
                    agent.source.extend(spawn.source);
                    agent.source.push(SourceRef::Record {
                        native_id: call_id.clone(),
                    });
                }
                for reported in output["agents"].as_array().into_iter().flatten() {
                    let Some(name) = reported["agent_name"].as_str() else {
                        continue;
                    };
                    let Some(status) = reported["agent_status"].as_str() else {
                        continue;
                    };
                    let agent = self.agents.entry(name.to_owned()).or_default();
                    agent.disposition = Some(status.to_owned());
                    if status == AGENT_COMPLETED && agent.completed_at.is_none() {
                        agent.completed_at = ts;
                    }
                    agent.source.push(SourceRef::Record {
                        native_id: call_id.clone(),
                    });
                }
            }
            _ => {}
        }
    }
}

/// A Codex payload field that carries JSON as text, or as the value itself.
pub(super) fn payload_json(value: &Value) -> Value {
    match value {
        Value::String(text) => serde_json::from_str(text).unwrap_or(Value::Null),
        other => other.clone(),
    }
}

/// The child index of a backend's store walk, shared by the backend and its
/// clones. It is built once per walk, from the headers discovery read: a
/// lineage read joins against the walk the catalog holds, and a walk taken
/// again, after a named lookup missed, replaces the index with one built
/// from it.
#[derive(Clone, Debug, Default)]
pub(super) struct LineageIndex(Arc<Mutex<Option<Arc<ChildIndex>>>>);

impl LineageIndex {
    /// The index of the walk the catalog holds now, built by `build` when
    /// the held one is of another walk. `build` names the walk its
    /// candidates came from, so an index is never labelled with a walk
    /// taken while it was being built.
    pub(super) fn current(
        &self,
        catalog: &StoreCatalog,
        build: impl FnOnce() -> (ChildIndex, Option<usize>),
    ) -> Arc<ChildIndex> {
        let mut held = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(index) = held
            .as_ref()
            .filter(|index| index.generation.is_some() && index.generation == catalog.generation())
        {
            return Arc::clone(index);
        }
        let (mut index, generation) = build();
        index.generation = generation;
        let index = Arc::new(index);
        *held = Some(Arc::clone(&index));
        index
    }
}

/// The child headers among the candidate recordings a lineage read
/// inspects, and the notes on what the candidate listing could not cover.
#[derive(Debug)]
pub(super) struct ChildIndex {
    /// The catalog walk the candidates came from.
    generation: Option<usize>,
    pub(super) notes: Vec<String>,
    /// Each inspected candidate whose header names a parent, with that
    /// parent, in candidate order.
    pub(super) children: Vec<(String, ChildHeader)>,
    /// The probe bound, when the store held more candidates than were read.
    bound: Option<usize>,
    /// The native ids of the candidates discovery identified.
    pub(super) ids: HashSet<String>,
}

impl ChildIndex {
    /// The index of up to `probe_limit` newest candidates of a discovery page,
    /// from the header fields discovery read. A header discovery could not
    /// read is a failure of the page, which keeps its source and I/O cause as
    /// a coverage note.
    pub(super) fn from_page(
        page: agent_tapes_discovery::CandidatePage,
        probe_limit: usize,
    ) -> Self {
        let mut hit_enumeration_limit = false;
        let mut notes = Vec::new();
        for failure in page.failures {
            if matches!(
                failure,
                agent_tapes_discovery::DiscoveryError::BoundExhausted {
                    bound: "candidate enumeration limit",
                    ..
                }
            ) {
                hit_enumeration_limit = true;
            } else {
                notes.push(format!("Codex lineage candidate: {failure}"));
            }
        }
        notes.extend(
            page.unreadable_ids
                .into_iter()
                .map(|id| format!("Codex lineage candidate {id} could not be identified")),
        );
        let files = page
            .records
            .iter()
            .filter(|native| native.locator().is_some())
            .collect::<Vec<_>>();
        let inspected = files.len().min(probe_limit);
        let bound = if hit_enumeration_limit {
            Some(page.scanned.min(probe_limit))
        } else if files.len() > inspected {
            Some(inspected)
        } else {
            None
        };
        if !page.complete && notes.is_empty() && bound.is_none() {
            notes.push("Codex lineage candidate coverage is incomplete".to_owned());
        }
        let children = files
            .iter()
            .take(inspected)
            .filter_map(|native| {
                let header = native.metadata()?;
                Some((
                    header["parent_thread_id"].as_str()?.to_owned(),
                    ChildHeader {
                        thread_id: native.id().to_owned(),
                        agent_path: header["agent_path"].as_str()?.to_owned(),
                        nickname: header["agent_nickname"].as_str().map(str::to_owned),
                        path: native.locator()?.to_path_buf(),
                    },
                ))
            })
            .collect();
        Self {
            generation: None,
            notes,
            children,
            bound,
            ids: page
                .records
                .iter()
                .map(|native| native.id().to_owned())
                .collect(),
        }
    }

    /// The recordings other than `own` whose headers name `id` as their
    /// parent, and the probe bound.
    pub(super) fn children(&self, own: &Path, id: &str) -> (Vec<ChildHeader>, Option<usize>) {
        let children = self
            .children
            .iter()
            .filter(|(parent, child)| parent == id && child.path != own)
            .map(|(_, child)| child.clone())
            .collect();
        (children, self.bound)
    }
}

/// The namespace an agent path sits in, where the harness organizes children
/// under one.
pub(super) fn agent_group(path: &str) -> Option<String> {
    let (group, name) = path.rsplit_once('/')?;
    (!name.is_empty()).then(|| {
        if group.is_empty() {
            "/".to_owned()
        } else {
            group.to_owned()
        }
    })
}
