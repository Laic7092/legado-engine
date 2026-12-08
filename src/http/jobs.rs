use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use serde::Serialize;
use serde_json::Value;

use super::error::ApiError;
use super::sources::now;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobError {
    pub code: String,
    pub message: String,
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub call_id: String,
    pub kind: String,
    pub status: JobStatus,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub request: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JobError>,
    #[serde(skip)]
    pub path: Option<PathBuf>,
}

struct Inner {
    jobs: HashMap<String, Job>,
    order: VecDeque<String>,
}

pub struct JobStore {
    inner: Mutex<Inner>,
    max: usize,
}

impl JobStore {
    pub fn new(max: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                jobs: HashMap::new(),
                order: VecDeque::new(),
            }),
            max: max.max(8),
        }
    }

    pub fn create(&self, kind: &str, request: Value, call_id: String) -> Job {
        let job = Job {
            id: uuid::Uuid::new_v4().simple().to_string(),
            call_id,
            kind: kind.to_string(),
            status: JobStatus::Queued,
            created_at: now(),
            started_at: None,
            finished_at: None,
            request,
            result: None,
            error: None,
            path: None,
        };
        let mut inner = self.lock();
        inner.order.push_back(job.id.clone());
        inner.jobs.insert(job.id.clone(), job.clone());
        trim(&mut inner, self.max);
        job
    }

    pub fn mark_running(&self, id: &str) {
        if let Some(job) = self.lock().jobs.get_mut(id) {
            job.status = JobStatus::Running;
            job.started_at = Some(now());
        }
    }

    pub fn set_path(&self, id: &str, path: PathBuf) {
        if let Some(job) = self.lock().jobs.get_mut(id) {
            job.path = Some(path);
        }
    }

    pub fn finish(&self, id: &str, outcome: Result<Value, ApiError>) {
        let mut inner = self.lock();
        let Some(job) = inner.jobs.get_mut(id) else {
            return;
        };
        job.finished_at = Some(now());
        match outcome {
            Ok(result) => {
                job.status = JobStatus::Succeeded;
                job.result = Some(result);
            }
            Err(error) => {
                let cancelled = error.is_cancelled();
                job.status = if cancelled {
                    JobStatus::Cancelled
                } else {
                    JobStatus::Failed
                };
                job.error = Some(JobError {
                    code: error.code.to_string(),
                    message: error.message,
                    cancelled,
                });
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<Job> {
        self.lock().jobs.get(id).cloned()
    }

    pub fn len(&self) -> usize {
        self.lock().jobs.len()
    }

    pub fn list(&self, limit: usize) -> Vec<Job> {
        let inner = self.lock();
        inner
            .order
            .iter()
            .rev()
            .filter_map(|id| inner.jobs.get(id).cloned())
            .take(limit.max(1))
            .collect()
    }

    pub fn path(&self, id: &str) -> Option<PathBuf> {
        self.lock().jobs.get(id).and_then(|job| job.path.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }
}

fn trim(inner: &mut Inner, max: usize) {
    while inner.jobs.len() > max {
        let Some(position) = inner.order.iter().position(|id| {
            inner
                .jobs
                .get(id)
                .is_some_and(|job| job.status.is_finished())
        }) else {
            break;
        };
        if let Some(id) = inner.order.remove(position) {
            inner.jobs.remove(&id);
        }
    }
}
