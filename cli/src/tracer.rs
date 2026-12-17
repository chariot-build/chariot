use std::{
    collections::HashMap,
    io::{Write, sink},
    sync::{Arc, Mutex},
};

use chariot_core::{
    graph::{TaskId, TaskKind},
    tracer::{PackageStep, SourceStep, TaskStatus, Tracer},
};

use crate::reporter::{Activity, ActivityId, LogRef, Outcome, Reporter};

pub struct TaskTracer {
    reporter: Arc<Reporter>,
    activities: Mutex<HashMap<TaskId, ActivityId>>,
}

impl TaskTracer {
    pub fn new(reporter: Arc<Reporter>) -> Self {
        Self {
            reporter,
            activities: Mutex::new(HashMap::new()),
        }
    }

    fn activity(&self, id: TaskId) -> Option<ActivityId> {
        self.activities.lock().unwrap().get(&id).copied()
    }

    fn step(&self, id: TaskId, step: &str) -> Box<dyn Write> {
        match self.activity(id) {
            Some(activity) => self.reporter.step(activity, step),
            None => Box::new(sink()),
        }
    }
}

impl Tracer for TaskTracer {
    fn register_task(&self, id: TaskId, kind: &TaskKind) {
        let log = LogRef::task(kind);

        let name = match kind {
            TaskKind::Package { package, .. } => &package.name,
            TaskKind::Source { source } => &source.name,
        };

        let activity = self.reporter.register(Activity {
            label: format!("{} {}", log.kind.label(), name),
            log: Some(log),
        });

        self.activities.lock().unwrap().insert(id, activity);
    }

    fn task_status(&self, id: TaskId, status: TaskStatus) {
        let Some(activity) = self.activity(id) else { return };

        let outcome = match status {
            TaskStatus::Started => {
                self.reporter.start(activity);
                return;
            }
            TaskStatus::CacheHit => Outcome::CacheHit,
            TaskStatus::Finished => Outcome::Finished,
            TaskStatus::Skipped => Outcome::Skipped,
            TaskStatus::Failed { message } => Outcome::Failed { message },
        };

        self.reporter.finish(activity, outcome);
    }

    fn pkgset(&self, id: TaskId, hash: u128) -> Box<dyn Write> {
        match self.activity(id) {
            Some(activity) => self.reporter.pkgset(activity, hash),
            None => Box::new(sink()),
        }
    }

    fn depset(&self, id: TaskId, key: u128) -> Box<dyn Write> {
        match self.activity(id) {
            Some(activity) => self.reporter.depset(activity, key),
            None => Box::new(sink()),
        }
    }

    fn package_step(&self, id: TaskId, step: PackageStep) -> Box<dyn Write> {
        self.step(
            id,
            match step {
                PackageStep::Configure => "configure",
                PackageStep::Build => "build",
                PackageStep::Install => "install",
                PackageStep::Package => "package",
            },
        )
    }

    fn source_step(&self, id: TaskId, step: SourceStep) -> Box<dyn Write> {
        self.step(
            id,
            match step {
                SourceStep::FetchBase => "fetch",
                SourceStep::Patch => "patch",
                SourceStep::Prepare => "prepare",
            },
        )
    }
}
