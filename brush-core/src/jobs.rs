//! Job management

use std::borrow::Cow;
use std::fmt::Display;

use futures::FutureExt;

use crate::error;
use crate::processes;
use crate::results::{ExecutionResult, ExecutionSpawnResult};
use crate::sys;
use crate::tasks;
use crate::trace_categories;
use crate::traps;

pub(crate) type JobResult = (Job, Result<ExecutionResult, error::Error>);

/// Stable identity for a job observed by a host, independent of `%job` numbering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ObservedJobId(u64);

impl ObservedJobId {
    /// Returns the process-local job identity.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Lifecycle changes observed by the shell while running or polling a job.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum ObservedJobState {
    /// The job started.
    Started,
    /// The shell assigned a `%job` number.
    Registered,
    /// A stop returned control to Brush.
    Stopped(i32),
    /// Brush continued the job.
    Continued,
    /// Final status of the job or pipeline.
    Exited(u8),
    /// Waiting for the job failed.
    Failed,
}

/// An observed job transition linked to the originating execution.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ObservedJobEvent {
    /// Stable job identity.
    pub job: ObservedJobId,
    /// Host command key, when provided on the execution parameters.
    pub execution: Option<processes::ExecutionId>,
    /// Brush job number, if registered in the job table.
    pub shell_job: Option<usize>,
    /// Transition as observed by Brush.
    pub state: ObservedJobState,
}

type JobObserver = std::sync::Arc<dyn Fn(ObservedJobEvent) + Send + Sync>;

struct JobObservation {
    id: ObservedJobId,
    execution: Option<processes::ExecutionId>,
    publish: JobObserver,
}

/// Manages the jobs that are currently managed by the shell.
#[derive(Default)]
pub struct JobManager {
    /// The jobs that are currently managed by the shell.
    pub jobs: Vec<Job>,
}

/// Represents a task that is part of a job.
pub enum JobTask {
    /// An external process.
    External(processes::ChildProcess),
    /// An internal asynchronous task.
    Internal(tasks::TaskHandle<Result<ExecutionResult, error::Error>>),
}

/// Represents the result of waiting on a job task.
pub enum JobTaskWaitResult {
    /// The task has completed.
    Completed(ExecutionResult),
    /// The task was stopped.
    Stopped,
}

impl JobTask {
    /// Returns whether the task is an external process.
    pub const fn is_external(&self) -> bool {
        matches!(self, Self::External(_))
    }

    /// Waits for the task to complete. Returns the result of the wait.
    pub async fn wait(&mut self) -> Result<JobTaskWaitResult, error::Error> {
        Ok(match self.wait_observed(None).await? {
            StageWait::Completed(result) => JobTaskWaitResult::Completed(result),
            StageWait::Stopped(_) => JobTaskWaitResult::Stopped,
        })
    }

    async fn wait_observed(
        &mut self,
        params: Option<&crate::ExecutionParameters>,
    ) -> Result<StageWait, error::Error> {
        match self {
            Self::External(process) => match process.wait_with_signal().await? {
                processes::ChildWait::Completed(result, signal) => {
                    if let Some(params) = params {
                        params.note_signal(signal);
                    }
                    Ok(StageWait::Completed(result))
                }
                processes::ChildWait::Stopped(signal) => Ok(StageWait::Stopped(signal)),
            },
            Self::Internal(handle) => Ok(StageWait::Completed(handle.await??)),
        }
    }

    /// Polls the task for completion. Returns `Some(result)` if the task has completed,
    /// or `None` if it is still running. The result is the execution result of the task.
    /// Behaves in a best-effort manner; if an internal error occurs during polling,
    /// it will return `None`.
    fn poll(&mut self) -> Option<Result<ExecutionResult, error::Error>> {
        match self {
            Self::External(process) => process.poll(),
            Self::Internal(handle) => {
                let checkable_handle = handle;
                checkable_handle.now_or_never().and_then(|r| r.ok())
            }
        }
    }

    async fn wait_for_exit(&mut self) -> Result<ExecutionResult, error::Error> {
        match self {
            Self::External(process) => Ok(process.wait_for_exit().await?.0),
            Self::Internal(handle) => Ok(handle.await??),
        }
    }
}

enum StageWait {
    Completed(ExecutionResult),
    Stopped(i32),
}

enum JobStage {
    Pending {
        task: JobTask,
        stopped_by: Option<i32>,
    },
    Completed(Result<ExecutionResult, error::Error>),
}

impl JobStage {
    const fn pending(task: JobTask) -> Self {
        Self::Pending {
            task,
            stopped_by: None,
        }
    }

    const fn task(&self) -> Option<&JobTask> {
        match self {
            Self::Pending { task, .. } => Some(task),
            Self::Completed(_) => None,
        }
    }
}

impl JobManager {
    /// Returns a new job manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a job to the job manager and marks it as the current job;
    /// returns an immutable reference to the job.
    ///
    /// # Arguments
    ///
    /// * `job` - The job to add.
    #[allow(
        clippy::missing_panics_doc,
        reason = "push() guarantees the vector length is >= 1"
    )]
    pub fn add_as_current(&mut self, mut job: Job) -> &Job {
        for j in &mut self.jobs {
            if matches!(j.annotation, JobAnnotation::Current) {
                j.annotation = JobAnnotation::Previous;
                break;
            }
        }

        let id = self.jobs.len() + 1;
        job.id = id;
        job.annotation = JobAnnotation::Current;
        job.publish(ObservedJobState::Registered);
        self.jobs.push(job);

        #[allow(clippy::unwrap_used, reason = "we just pushed an element")]
        self.jobs.last().unwrap()
    }

    /// Returns the current job, if there is one.
    pub fn current_job(&self) -> Option<&Job> {
        self.jobs
            .iter()
            .find(|j| matches!(j.annotation, JobAnnotation::Current))
    }

    /// Returns a mutable reference to the current job, if there is one.
    pub fn current_job_mut(&mut self) -> Option<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|j| matches!(j.annotation, JobAnnotation::Current))
    }

    /// Returns the previous job, if there is one.
    pub fn prev_job(&self) -> Option<&Job> {
        self.jobs
            .iter()
            .find(|j| matches!(j.annotation, JobAnnotation::Previous))
    }

    /// Returns a mutable reference to the previous job, if there is one.
    pub fn prev_job_mut(&mut self) -> Option<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|j| matches!(j.annotation, JobAnnotation::Previous))
    }

    /// Tries to resolve the given job specification to a job.
    ///
    /// # Arguments
    ///
    /// * `job_spec` - The job specification to resolve.
    pub fn resolve_job_spec(&mut self, job_spec: &str) -> Option<&mut Job> {
        let remainder = job_spec.strip_prefix('%')?;

        match remainder {
            "%" | "+" => self.current_job_mut(),
            "-" => self.prev_job_mut(),
            s if s.chars().all(char::is_numeric) => {
                let id = s.parse::<usize>().ok()?;
                self.jobs.iter_mut().find(|j| j.id == id)
            }
            _ => {
                tracing::warn!(target: trace_categories::UNIMPLEMENTED, "unimplemented: job spec naming command: '{job_spec}'");
                None
            }
        }
    }

    /// Waits for all managed jobs to complete.
    pub async fn wait_all(&mut self) -> Result<Vec<Job>, error::Error> {
        for job in &mut self.jobs {
            // The caller wants the jobs, not their statuses: `wait` with no operands returns 0
            // whatever they were.
            let _ = job.wait().await?;
        }

        Ok(self.sweep_completed_jobs())
    }

    /// Waits for all managed jobs to exit, ignoring stop notifications.
    pub async fn wait_all_terminated(&mut self) -> Result<Vec<Job>, error::Error> {
        for job in &mut self.jobs {
            let _ = job.wait_terminated().await?;
        }
        Ok(self.sweep_completed_jobs())
    }

    /// Polls all managed jobs for completion.
    pub fn poll(&mut self) -> Result<Vec<JobResult>, error::Error> {
        let mut results = Vec::with_capacity(self.jobs.len());

        let mut i = 0;
        while i != self.jobs.len() {
            if let Some(result) = self.jobs[i].poll_done()? {
                let job = self.jobs.remove(i);
                results.push((job, result));
            } else if matches!(self.jobs[i].state, JobState::Done) {
                // TODO(jobs): This is a workaround to remove jobs that are done but for which we
                // don't know what happened.
                results.push((self.jobs.remove(i), Ok(ExecutionResult::success())));
            } else {
                i += 1;
            }
        }

        Ok(results)
    }

    fn sweep_completed_jobs(&mut self) -> Vec<Job> {
        let mut completed_jobs = vec![];

        let mut i = 0;
        while i != self.jobs.len() {
            if matches!(self.jobs[i].state, JobState::Done) {
                completed_jobs.push(self.jobs.remove(i));
            } else {
                i += 1;
            }
        }

        completed_jobs
    }
}

/// Represents the current execution state of a job.
#[derive(Clone)]
pub enum JobState {
    /// Unknown state.
    Unknown,
    /// The job is running.
    Running,
    /// The job is stopped.
    Stopped,
    /// The job has completed.
    Done,
}

impl Display for JobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => write!(f, "Unknown"),
            Self::Running => write!(f, "Running"),
            Self::Stopped => write!(f, "Stopped"),
            Self::Done => write!(f, "Done"),
        }
    }
}

/// Represents an annotation for a job.
#[derive(Clone)]
pub enum JobAnnotation {
    /// No annotation.
    None,
    /// The job is the current job.
    Current,
    /// The job is the previous job.
    Previous,
}

impl Display for JobAnnotation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(f, ""),
            Self::Current => write!(f, "+"),
            Self::Previous => write!(f, "-"),
        }
    }
}

/// Encapsulates a set of processes managed by the shell as a single unit.
pub struct Job {
    observation: Option<JobObservation>,
    /// The tasks that make up the job.
    stages: Vec<JobStage>,

    /// The pipeline's pipefail policy when it was launched.
    pipefail: bool,

    /// The annotation of the job (e.g., current, previous).
    annotation: JobAnnotation,

    /// The shell-internal ID of the job.
    pub id: usize,

    /// The command line of the job.
    pub command_line: String,

    /// The current operational state of the job.
    pub state: JobState,
}

impl Display for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{}]{:3}{}\t{}",
            self.id, self.annotation, self.state, self.command_line
        )
    }
}

impl Job {
    /// Returns a new job object.
    ///
    /// # Arguments
    ///
    /// * `children` - The job's known child processes.
    /// * `command_line` - The command line of the job.
    /// * `state` - The current operational state of the job.
    pub(crate) fn new<I>(tasks: I, command_line: String, state: JobState) -> Self
    where
        I: IntoIterator<Item = JobTask>,
    {
        Self {
            observation: None,
            id: 0,
            stages: tasks.into_iter().map(JobStage::pending).collect(),
            pipefail: false,
            annotation: JobAnnotation::None,
            command_line,
            state,
        }
    }

    pub(crate) fn from_pipeline(
        pipeline: impl IntoIterator<Item = ExecutionSpawnResult>,
        pipefail: bool,
    ) -> Self {
        let mut job = Self::new([], String::new(), JobState::Running);
        job.stages = pipeline
            .into_iter()
            .map(|stage| match stage {
                ExecutionSpawnResult::Completed(result) => JobStage::Completed(Ok(result)),
                ExecutionSpawnResult::StartedProcess(child) => {
                    JobStage::pending(JobTask::External(child))
                }
                ExecutionSpawnResult::StartedTask(task) => {
                    JobStage::pending(JobTask::Internal(task))
                }
            })
            .collect();
        job.pipefail = pipefail;
        job
    }

    pub(crate) fn observe(
        &mut self,
        execution: Option<processes::ExecutionId>,
        publish: JobObserver,
    ) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_JOB: AtomicU64 = AtomicU64::new(1);
        self.observation = Some(JobObservation {
            id: ObservedJobId(NEXT_JOB.fetch_add(1, Ordering::Relaxed)),
            execution,
            publish,
        });
        self.publish(ObservedJobState::Started);
    }

    fn publish(&self, state: ObservedJobState) {
        if let Some(observation) = &self.observation {
            (observation.publish)(ObservedJobEvent {
                job: observation.id,
                execution: observation.execution,
                shell_job: (self.id != 0).then_some(self.id),
                state,
            });
        }
    }

    /// Returns a pid-style string for the job.
    pub fn to_pid_style_string(&self) -> String {
        let display_pid = self
            .representative_pid()
            .map_or(Cow::Borrowed("<pid unknown>"), |pid| {
                Cow::Owned(pid.to_string())
            });
        std::format!("[{}]{}\t{}", self.id, self.annotation, display_pid)
    }

    /// Returns the annotation of the job.
    pub fn annotation(&self) -> JobAnnotation {
        self.annotation.clone()
    }

    /// Returns the command name of the job.
    pub fn command_name(&self) -> &str {
        self.command_line
            .split_ascii_whitespace()
            .next()
            .unwrap_or_default()
    }

    /// Returns whether the job is the current job.
    pub const fn is_current(&self) -> bool {
        matches!(self.annotation, JobAnnotation::Current)
    }

    /// Returns whether the job is the previous job.
    pub const fn is_prev(&self) -> bool {
        matches!(self.annotation, JobAnnotation::Previous)
    }

    /// Polls whether the job has completed.
    pub fn poll_done(
        &mut self,
    ) -> Result<Option<Result<ExecutionResult, error::Error>>, error::Error> {
        let mut running = false;
        for stage in &mut self.stages {
            if let JobStage::Pending { task, .. } = stage {
                if let Some(result) = task.poll() {
                    *stage = JobStage::Completed(result);
                } else {
                    running = true;
                }
            }
        }
        if running {
            return Ok(None);
        }

        self.state = JobState::Done;
        Ok((!self.stages.is_empty()).then(|| self.take_result(None)))
    }

    /// Waits for the job to complete.
    pub async fn wait(&mut self) -> Result<ExecutionResult, error::Error> {
        self.wait_observed(None).await
    }

    /// Waits for every stage's final exit, including stages that are stopped.
    pub async fn wait_terminated(&mut self) -> Result<ExecutionResult, error::Error> {
        self.wait_stages_until_exit().await?;
        self.take_result(None)
    }

    pub(crate) async fn wait_stages_until_exit(&mut self) -> Result<(), error::Error> {
        for stage in &mut self.stages {
            if let JobStage::Pending { task, .. } = stage {
                match task.wait_for_exit().await {
                    Ok(result) => *stage = JobStage::Completed(Ok(result)),
                    Err(error) => {
                        self.publish(ObservedJobState::Failed);
                        return Err(error);
                    }
                }
            }
        }
        self.state = JobState::Done;
        Ok(())
    }

    /// Waits on a foreground job and reports stops and process signals when
    /// observation was requested on the execution parameters.
    pub async fn wait_foreground(
        &mut self,
        params: &crate::ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        self.wait_observed(Some(params)).await
    }

    async fn wait_observed(
        &mut self,
        params: Option<&crate::ExecutionParameters>,
    ) -> Result<ExecutionResult, error::Error> {
        if let Some(signal) = self.wait_stages(params).await? {
            if let Some(params) = params {
                params.note_stopped_job(self.id);
            }
            Ok(ExecutionResult::from_stop_signal(signal))
        } else {
            self.take_result(None)
        }
    }

    pub(crate) fn has_pending_stages(&self) -> bool {
        self.stages.iter().any(|stage| stage.task().is_some())
    }

    pub(crate) async fn wait_stages(
        &mut self,
        params: Option<&crate::ExecutionParameters>,
    ) -> Result<Option<i32>, error::Error> {
        let mut stopped = None;
        // Wait for every stage to settle. Keep both the stopped children and
        // completed stages in pipeline order for the next fg.
        for stage in &mut self.stages {
            if let JobStage::Pending { task, stopped_by } = stage {
                if stopped_by.is_none() {
                    let waited = match task.wait_observed(params).await {
                        Ok(waited) => waited,
                        Err(error) => {
                            self.publish(ObservedJobState::Failed);
                            return Err(error);
                        }
                    };
                    match waited {
                        StageWait::Completed(result) => {
                            *stage = JobStage::Completed(Ok(result));
                            continue;
                        }
                        StageWait::Stopped(signal) => *stopped_by = Some(signal),
                    }
                }
                stopped = stopped.or(*stopped_by);
            }
        }
        self.state = if let Some(signal) = stopped {
            if !matches!(self.state, JobState::Stopped) {
                self.publish(ObservedJobState::Stopped(signal));
            }
            JobState::Stopped
        } else {
            JobState::Done
        };
        Ok(stopped)
    }

    pub(crate) fn take_result(
        &mut self,
        mut statuses: Option<&mut Vec<u8>>,
    ) -> Result<ExecutionResult, error::Error> {
        if let Some(statuses) = statuses.as_mut() {
            statuses.clear();
        }
        let mut result = ExecutionResult::success();
        let mut last_failure = None;
        for stage in self.stages.drain(..) {
            if let JobStage::Completed(completed) = stage {
                let completed = completed?;
                if let Some(statuses) = statuses.as_mut() {
                    statuses.push(completed.exit_code.into());
                }
                if !completed.is_success() {
                    last_failure = Some(completed.exit_code);
                }
                result = completed;
            }
        }
        if self.pipefail
            && let Some(failure) = last_failure
        {
            result.exit_code = failure;
        }
        self.publish(ObservedJobState::Exited(result.exit_code.into()));
        Ok(result)
    }

    /// Moves the job to execute in the background.
    pub fn move_to_background(&mut self) -> Result<(), error::Error> {
        if let Some(managed) = self.managed_control() {
            managed.set_foreground(false)?;
        }
        self.continue_job()
    }

    /// Moves the job to execute in the foreground.
    pub fn move_to_foreground(&mut self) -> Result<(), error::Error> {
        self.move_to_foreground_with_host(false)
    }

    /// Continues a foreground job with the requested physical terminal policy.
    pub fn move_to_foreground_with_host(
        &mut self,
        host_owns_terminal: bool,
    ) -> Result<(), error::Error> {
        // The job gets the terminal before it's continued, so that it doesn't find itself in the
        // background and stop again on reading from the terminal. (Without a terminal, as in a
        // script that enables job control, there's none to give it, and it's continued anyway.)
        if let Some(managed) = self.managed_control() {
            managed.set_foreground(true)?;
        } else if !host_owns_terminal
            && let Some(pgid) = self.own_process_group()
            && let Err(err) = sys::terminal::move_to_foreground(pgid)
        {
            tracing::debug!(target: trace_categories::JOBS, "not giving job {} the terminal: {err}", self.id);
        }

        self.continue_job()
    }

    /// Continues the job, and records it running.
    fn continue_job(&mut self) -> Result<(), error::Error> {
        if matches!(self.state, JobState::Stopped) {
            self.continue_processes()?;
            self.mark_running();
        } else {
            // As bash does for `fg`, continue it anyway: it may have been stopped without the
            // shell noticing yet (e.g., by reading from the terminal in the background).
            let _ = self.continue_processes();
        }

        Ok(())
    }

    fn mark_running(&mut self) {
        let was_stopped = matches!(self.state, JobState::Stopped);
        for stage in &mut self.stages {
            if let JobStage::Pending { stopped_by, .. } = stage {
                *stopped_by = None;
            }
        }
        self.state = JobState::Running;
        if was_stopped {
            self.publish(ObservedJobState::Continued);
        }
    }

    /// Continues the job's stopped processes: all of its process group, if it has one.
    fn continue_processes(&self) -> Result<(), error::Error> {
        if let Some(managed) = self.managed_control() {
            managed.resume().map_err(Into::into)
        } else if let Some(pgid) = self.own_process_group() {
            sys::signal::continue_process_group(pgid)
        } else if let Some(pid) = self.representative_pid() {
            sys::signal::continue_process(pid)
        } else {
            Err(error::ErrorKind::FailedToSendSignal.into())
        }
    }

    /// Checks whether the job can be signaled.
    pub fn check_signalable(&self) -> Result<(), error::Error> {
        if let Some(managed) = self.managed_control() {
            managed.check_signalable().map_err(Into::into)
        } else if let Some(pgid) = self.own_process_group() {
            sys::signal::check_process_group_signalable(pgid)
        } else if let Some(pid) = self.representative_pid() {
            sys::signal::check_signalable(pid)
        } else {
            Err(error::ErrorKind::FailedToSendSignal.into())
        }
    }

    /// Kills the job: sends the signal to all of its process group, if it has one. A job sent
    /// SIGTERM or SIGHUP is also continued, so that it acts on it if it's stopped.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal to send to the job.
    pub fn kill(&mut self, signal: traps::TrapSignal) -> Result<(), error::Error> {
        if let Some(managed) = self.managed_control() {
            managed.signal(signal)?;
        } else if let Some(pgid) = self.own_process_group() {
            sys::signal::kill_process_group(pgid, signal)?;
        } else if let Some(pid) = self.representative_pid() {
            sys::signal::kill_process(pid, signal)?;
        } else {
            return Err(error::ErrorKind::FailedToSendSignal.into());
        }

        // As bash does, continue a stopped job sent SIGTERM or SIGHUP, so that it acts on it;
        // and one not known to be stopped, which may have stopped without the shell's noticing.
        if sys::signal::kills_stopped(signal) && matches!(self.state, JobState::Stopped) {
            // SIGKILL releases the kernel stop. Await the resulting exits
            // even if the child has yet to become waitable.
            self.mark_running();
        } else if sys::signal::continue_stopped_on(signal) {
            self.continue_job()?;
        }

        Ok(())
    }

    /// Tries to retrieve a "representative" pid for the job.
    pub fn representative_pid(&self) -> Option<sys::process::ProcessId> {
        for task in self.stages.iter().filter_map(JobStage::task) {
            match task {
                JobTask::External(p) => {
                    if let Some(pid) = p.pid() {
                        return Some(pid);
                    }
                }
                JobTask::Internal(_) => (),
            }
        }
        None
    }

    /// Tries to retrieve the process group ID (PGID) of the job: that of its own process group,
    /// if it has one, or else its representative pid.
    pub fn process_group_id(&self) -> Option<sys::process::ProcessId> {
        self.own_process_group()
            .or_else(|| self.representative_pid())
    }

    /// Returns the job's own process group, if it has one: under job control, its processes
    /// run in a group of their own, which needn't be led by the first of them.
    fn own_process_group(&self) -> Option<sys::process::ProcessId> {
        self.stages
            .iter()
            .filter_map(JobStage::task)
            .find_map(|task| match task {
                JobTask::External(child) => child.pgid(),
                JobTask::Internal(_) => None,
            })
    }

    /// Returns the supervisor's control handle, if this job uses a managed terminal.
    pub fn managed_control(&self) -> Option<std::sync::Arc<dyn processes::ManagedJobControl>> {
        self.stages
            .iter()
            .filter_map(JobStage::task)
            .find_map(|task| match task {
                JobTask::External(child) => child.managed_job().cloned(),
                JobTask::Internal(_) => None,
            })
    }
}

#[cfg(test)]
mod managed_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Controller(Mutex<Vec<String>>);

    impl processes::ManagedJobControl for Controller {
        fn set_foreground(&self, foreground: bool) -> std::io::Result<()> {
            self.0
                .lock()
                .map_err(|_| std::io::Error::other("test controller mutex poisoned"))?
                .push(format!("foreground={foreground}"));
            Ok(())
        }

        fn resume(&self) -> std::io::Result<()> {
            self.0
                .lock()
                .map_err(|_| std::io::Error::other("test controller mutex poisoned"))?
                .push("continue".to_owned());
            Ok(())
        }

        fn signal(&self, signal: traps::TrapSignal) -> std::io::Result<()> {
            self.0
                .lock()
                .map_err(|_| std::io::Error::other("test controller mutex poisoned"))?
                .push(signal.to_string());
            Ok(())
        }
    }

    #[tokio::test]
    #[allow(clippy::panic_in_result_fn, reason = "test assertions")]
    async fn wait_for_termination_ignores_a_stop() -> Result<(), Box<dyn std::error::Error>> {
        let (stop, stops) = tokio::sync::mpsc::unbounded_channel();
        let (exit, exited) = tokio::sync::oneshot::channel();
        let child = processes::ChildProcess::from_managed(
            async move {
                let result = exited.await.map_err(std::io::Error::other)?;
                Ok((ExecutionResult::new(result), None))
            },
            stops,
            Arc::new(Controller::default()),
            None,
            None,
        );
        let mut job = Job::new([JobTask::External(child)], String::new(), JobState::Running);
        stop.send(20)?;
        assert_eq!(u8::from(job.wait().await?.exit_code), 148);
        let waiting = job.wait_terminated();
        tokio::pin!(waiting);
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        exit.send(9)
            .map_err(|_| std::io::Error::other("test process exited early"))?;
        assert_eq!(u8::from(waiting.await?.exit_code), 9);
        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::panic_in_result_fn, reason = "test assertions")]
    async fn managed_job_stops_then_resumes_and_returns_its_real_status()
    -> Result<(), Box<dyn std::error::Error>> {
        let (stop, stops) = tokio::sync::mpsc::unbounded_channel();
        let (exit, exited) = tokio::sync::oneshot::channel();
        let control = Arc::new(Controller::default());
        let child = processes::ChildProcess::from_managed(
            async move {
                Ok((
                    ExecutionResult::new(exited.await.map_err(std::io::Error::other)?),
                    None,
                ))
            },
            stops,
            control.clone(),
            None,
            None,
        );
        let mut job = Job::new(
            [JobTask::External(child)],
            "hosted".to_owned(),
            JobState::Running,
        );
        stop.send(20)?;
        assert_eq!(u8::from(job.wait().await?.exit_code), 148);
        assert!(matches!(job.state, JobState::Stopped));
        job.move_to_foreground_with_host(true)?;
        let calls = control
            .0
            .lock()
            .map_err(|_| std::io::Error::other("test controller mutex poisoned"))?
            .clone();
        assert_eq!(calls, ["foreground=true", "continue"]);
        exit.send(17)
            .map_err(|_| std::io::Error::other("test process exited early"))?;
        assert_eq!(u8::from(job.wait().await?.exit_code), 17);
        Ok(())
    }
}
