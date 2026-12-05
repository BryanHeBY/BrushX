//! Job management for shell instances.

use std::{collections::VecDeque, io::Write, ops::ControlFlow};

use futures::{StreamExt as _, stream::FuturesUnordered};

use crate::{
    ExecutionControlFlow, ExecutionExitCode, ExecutionParameters, ExecutionResult, error,
    extensions,
    jobs::{Job, JobState, WaitFor, WaitOutcome},
    sys,
    traps::TrapSignal,
};

#[derive(Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(super) struct WaitState {
    last_asynchronous: Option<u64>,
    #[cfg_attr(feature = "serde", serde(skip))]
    completed: VecDeque<ChildStatus>,
    #[cfg_attr(feature = "serde", serde(skip))]
    substitutions: Vec<Job>,
}

struct ChildStatus {
    id: u64,
    job_number: Option<usize>,
    status: ExecutionExitCode,
    available_for_next: bool,
}

impl WaitState {
    pub(super) fn for_subshell(&self) -> Self {
        Self {
            last_asynchronous: self.last_asynchronous,
            ..Self::default()
        }
    }

    fn remember(&mut self, job: &Job, preserve_job_number: bool) {
        if let Some(status) = job.final_status() {
            for &(pid, status) in job.other_process_statuses() {
                self.remember_status(ChildStatus {
                    id: pid,
                    job_number: None,
                    status,
                    available_for_next: false,
                });
            }
            self.remember_status(ChildStatus {
                id: job.wait_id(),
                job_number: (preserve_job_number && job.id != 0).then_some(job.id),
                status,
                available_for_next: preserve_job_number && job.eligible_for_wait_next(),
            });
        }
    }

    fn remember_status(&mut self, status: ChildStatus) {
        const CHILD_STATUS_LIMIT: usize = 4096;
        if self.completed.len() == CHILD_STATUS_LIMIT {
            self.completed.pop_front();
        }
        self.completed.push_back(status);
    }
}

impl<SE: extensions::ShellExtensions> crate::Shell<SE> {
    pub(crate) const fn root_process_id(&self) -> u32 {
        self.root_process_id
    }

    /// The identifier most recently assigned to an asynchronous command in this shell.
    pub const fn last_asynchronous_id(&self) -> Option<u64> {
        self.wait_state.last_asynchronous
    }

    pub(crate) fn forget_external_redirection_wait(&mut self, id: u64, previous: Option<u64>) {
        if self.wait_state.last_asynchronous == Some(id) {
            self.wait_state.last_asynchronous = previous;
        }
    }

    /// Records a job resumed by `bg` as the most recent asynchronous job.
    pub fn note_backgrounded_job(&mut self, number: usize) {
        if let Some(job) = self.jobs.jobs.iter().find(|job| job.id == number) {
            self.wait_state.last_asynchronous = Some(job.wait_id());
            self.jobs.refresh_annotations();
        }
    }

    pub(crate) fn add_background_job(&mut self, job: Job) -> &Job {
        let job = self.jobs.add_as_current(job);
        self.wait_state.last_asynchronous = Some(job.wait_id());
        job
    }

    pub(crate) fn add_process_substitution(&mut self, mut job: Job) -> Result<(), error::Error> {
        job.assign_wait_id();
        self.wait_state.last_asynchronous = Some(job.wait_id());
        self.wait_state.substitutions.push(job);
        self.reap_process_substitutions()
    }

    /// Resolves the job specification used by the wait builtin to a child identifier.
    pub fn wait_job_id(&mut self, spec: &str) -> Option<u64> {
        if let Some(job) = self.jobs.resolve_job_spec(spec) {
            return Some(job.wait_id());
        }
        let number = spec.strip_prefix('%')?.parse::<usize>().ok()?;
        self.wait_state
            .completed
            .iter()
            .rev()
            .find_map(|child| (child.job_number == Some(number)).then_some(child.id))
    }

    /// Checks whether an identifier names a child whose status is available to this shell.
    pub fn knows_wait_id(&self, id: u64) -> bool {
        self.jobs
            .jobs
            .iter()
            .chain(&self.wait_state.substitutions)
            .any(|job| job.has_wait_id(id))
            || self.wait_state.completed.iter().any(|child| child.id == id)
    }

    /// Waits for shell children, returning early for an interactive interrupt or a trapped signal.
    pub async fn wait_for_jobs(
        &mut self,
        target: WaitFor<'_>,
        force: bool,
        params: &ExecutionParameters,
    ) -> Result<WaitOutcome, error::Error> {
        let handlers: Vec<_> = self
            .traps
            .iter_handlers()
            .filter_map(|(sig, handler)| {
                let TrapSignal::Signal(_) = sig else {
                    return None;
                };
                Some((i32::try_from(sig).ok()?, handler.command.is_empty()))
            })
            .collect();
        let frontend = self
            .traps
            .foreground_hangup_checker()
            .and_then(|(signal, check)| Some((i32::try_from(signal).ok()?, check)));
        // The interactive frontend owns SIGHUP for both terminal closure and
        // traps. A scoped native handler here would hide it from the frontend.
        let signals: Vec<_> = handlers
            .iter()
            .map(|&(signal, _)| signal)
            .filter(|signal| frontend.is_none_or(|(hup, _)| *signal != hup))
            .collect();
        let terminate = force || !self.options.enable_job_control;
        let last_id = self.wait_state.last_asynchronous;
        let waited_id = match target {
            WaitFor::One(id) => Some(id),
            _ => None,
        };
        // Restore the wait's signal registrations before running any traps.
        let outcome = {
            let mut interruption = sys::signal::WaitSignals::new(
                !self.is_subshell() && !params.host_owns_terminal(),
                &signals,
            )?;
            wait_or_signal(
                wait_for_children(
                    &mut self.jobs.jobs,
                    &mut self.wait_state,
                    target,
                    terminate,
                    last_id,
                ),
                &mut interruption,
                &handlers,
                frontend,
            )
            .await?
        };
        match outcome {
            ControlFlow::Continue(status) => {
                // A child can finish in the same poll that sees a signal. Consume
                // its wait status only if the wait actually returned that result.
                self.consume_wait_status(target, &status);
                let completed = self.sweep_waited_jobs();
                if !terminate
                    && let Some(id) = waited_id
                    && let Some(job) =
                        self.jobs.jobs.iter().find(|job| {
                            job.has_wait_id(id) && matches!(job.state, JobState::Stopped)
                        })
                {
                    writeln!(
                        params.stderr(self),
                        "wait: warning: wait_for_job: job {} is stopped",
                        job.id
                    )?;
                }
                if let Ok(signal) = TrapSignal::try_from("CHLD")
                    && self.traps.handles(signal)
                {
                    for _ in 0..completed {
                        let result = self.invoke_trap_handler(signal, params).await?;
                        if !result.is_normal_flow() {
                            return Ok(WaitOutcome::Interrupted(result));
                        }
                    }
                }
                Ok(status)
            }
            ControlFlow::Break(signal) => self.interrupt_wait(signal, params).await,
        }
    }

    fn consume_wait_status(&mut self, target: WaitFor<'_>, outcome: &WaitOutcome) {
        let WaitOutcome::Returned(selected, _) = *outcome else {
            return;
        };
        let all = matches!(target, WaitFor::All);
        for job in self
            .jobs
            .jobs
            .iter_mut()
            .chain(&mut self.wait_state.substitutions)
        {
            if all || selected == Some(job.wait_id()) {
                job.mark_waited();
            }
        }
        for child in &mut self.wait_state.completed {
            if all || selected == Some(child.id) {
                child.available_for_next = false;
            }
        }
    }

    async fn interrupt_wait(
        &mut self,
        signal: i32,
        params: &ExecutionParameters,
    ) -> Result<WaitOutcome, error::Error> {
        let mut status = ExecutionResult::from_stop_signal(signal);
        self.set_last_exit_status(status.exit_code.into());
        if let Ok(signal) = TrapSignal::try_from(signal)
            && self.traps.handles(signal)
        {
            let pipeline = std::mem::replace(
                self.last_pipeline_statuses_mut(),
                vec![status.exit_code.into()],
            );
            let trap = self.invoke_trap_handler(signal, params).await;
            *self.last_pipeline_statuses_mut() = pipeline;
            let trap = trap?;
            if !trap.is_normal_flow() {
                status = trap;
            }
        } else if self.options.interactive {
            return Err(error::ErrorKind::Interrupted.into());
        } else {
            status.next_control_flow = ExecutionControlFlow::ExitShell;
        }
        Ok(WaitOutcome::Interrupted(status))
    }

    fn sweep_waited_jobs(&mut self) -> usize {
        let jobs = self.jobs.take_waited_jobs();
        let mut completed = jobs.len();
        for job in jobs {
            self.wait_state.remember(&job, true);
        }
        let mut i = 0;
        while i < self.wait_state.substitutions.len() {
            let job = &self.wait_state.substitutions[i];
            if !job.eligible_for_wait_next() && matches!(job.state, JobState::Done) {
                let job = self.wait_state.substitutions.remove(i);
                self.wait_state.remember(&job, false);
                completed += 1;
            } else {
                i += 1;
            }
        }
        completed
    }

    fn reap_process_substitutions(&mut self) -> Result<(), error::Error> {
        let mut i = 0;
        while i < self.wait_state.substitutions.len() {
            let job = &mut self.wait_state.substitutions[i];
            if Some(job.wait_id()) != self.wait_state.last_asynchronous
                && job.poll_done()?.is_some()
            {
                let job = self.wait_state.substitutions.remove(i);
                self.wait_state.remember(&job, false);
            } else {
                i += 1;
            }
        }
        Ok(())
    }

    /// Checks for completed jobs in the shell, reporting any changes found.
    pub fn check_for_completed_jobs(&mut self) -> Result<(), error::Error> {
        self.reap_process_substitutions()?;
        // fg already waited for these jobs and returned their result. Cache their
        // statuses, but only announce jobs the shell completed in the background.
        self.sweep_waited_jobs();
        let results = self.jobs.poll()?;

        if self.options.interactive {
            for child in &mut self.wait_state.completed {
                child.job_number = None;
            }
        }
        for (job, _result) in results {
            self.wait_state.remember(&job, !self.options.interactive);
            if self.options.interactive && self.options.enable_job_control {
                writeln!(self.stderr(), "{job}")?;
            }
        }

        Ok(())
    }
}

async fn wait_or_signal(
    wait: impl Future<Output = Result<WaitOutcome, error::Error>>,
    signals: &mut sys::signal::WaitSignals,
    handlers: &[(i32, bool)],
    frontend: Option<(i32, fn() -> bool)>,
) -> Result<ControlFlow<i32, WaitOutcome>, error::Error> {
    let frontend = frontend.filter(|(signal, _)| !handlers.contains(&(*signal, true)));
    let check_frontend = || frontend.and_then(|(signal, check)| check().then_some(signal));
    let frontend_signal = async {
        if frontend.is_some() {
            loop {
                if let Some(signal) = check_frontend() {
                    return signal;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        std::future::pending::<i32>().await
    };
    tokio::pin!(frontend_signal);
    tokio::pin!(wait);
    loop {
        tokio::select! {
            biased;
            signal = &mut frontend_signal => return Ok(ControlFlow::Break(signal)),
            signal = signals.recv() => {
                if !handlers.contains(&(signal, true)) {
                    return Ok(ControlFlow::Break(signal));
                }
            },
            result = &mut wait => {
                if let Some(signal) = check_frontend().or_else(|| signals.pending_trap())
                    && !handlers.contains(&(signal, true))
                {
                    return Ok(ControlFlow::Break(signal));
                }
                return Ok(ControlFlow::Continue(result?));
            },
        }
    }
}

async fn wait_for_children(
    jobs: &mut [Job],
    state: &mut WaitState,
    target: WaitFor<'_>,
    terminate: bool,
    last_id: Option<u64>,
) -> Result<WaitOutcome, error::Error> {
    match target {
        WaitFor::All => {
            for job in jobs
                .iter_mut()
                .filter(|job| !matches!(job.state, JobState::Stopped))
                .chain(
                    state
                        .substitutions
                        .iter_mut()
                        .filter(|job| Some(job.wait_id()) == last_id),
                )
            {
                job.wait_for_builtin(terminate).await?;
            }
            Ok(WaitOutcome::Returned(None, ExecutionExitCode::Success))
        }
        WaitFor::One(id) => {
            if let Some(job) = jobs
                .iter_mut()
                .chain(&mut state.substitutions)
                .find(|job| job.has_wait_id(id))
            {
                let status = job.wait_for_process(id, terminate).await?;
                Ok(WaitOutcome::Returned(Some(id), status))
            } else if let Some(child) = state.completed.iter().rev().find(|child| child.id == id) {
                Ok(WaitOutcome::Returned(Some(id), child.status))
            } else {
                Ok(WaitOutcome::Missing)
            }
        }
        WaitFor::Next(ids) => {
            if let Some(child) = state.completed.iter().find(|child| {
                child.available_for_next && (ids.is_empty() || ids.contains(&child.id))
            }) {
                return Ok(WaitOutcome::Returned(Some(child.id), child.status));
            }
            let mut waits: FuturesUnordered<_> = jobs
                .iter_mut()
                .chain(&mut state.substitutions)
                .filter(|job| {
                    job.eligible_for_wait_next()
                        && (ids.is_empty() || ids.iter().any(|&id| job.has_wait_id(id)))
                })
                .map(|job| job.wait_for_builtin(true))
                .collect();
            match waits.next().await.transpose()? {
                Some((id, status)) => Ok(WaitOutcome::Returned(Some(id), status)),
                None => Ok(WaitOutcome::Missing),
            }
        }
    }
}
