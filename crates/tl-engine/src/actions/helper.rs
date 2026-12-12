//! "Retry as administrator": a request with `privileged = true` runs through the helper instead
//! of tl-ops (PROC-058, PROC-076, ADR-005, ADR-006, E29-014). There is no automatic retry and no
//! automatic escalation: only `run_body` calls this, and only for a privileged request.
//!
//! Also the `PrivilegedOps` impl for `HelperHandle`, which `actions/{socket,recovery,dump}.rs`
//! call through `ActionCtx.helper` (R-147).
//!
//! Privacy: the log records kind, target pid and result only (ADR-015).

use std::future::Future;
use std::os::fd::OwnedFd;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use asupersync::Cx;
use futures_lite::FutureExt;
use rustix::io::Errno;
use tl_model::actions::{
    ActionError, ActionKind, ActionRequest, ActionState, ActionTarget, CgroupRef, DumpMode,
    RejectReason, Signal,
};
use tl_model::health::HelperState;
use tl_model::helper_proto::{
    HelperCgroup, HelperError, HelperReply, HelperReplyBody, HelperRequest, HelperTarget,
};
use tl_model::ids::ProcessKey;

use super::{
    ActionCtx, Emitter, HelperCallError, PROMPT_DEADLINE, PrivilegedOps, Progress, QUICK_DEADLINE,
    dump, emit, event, internal_error, kind_name, summarize, target_pid, with_deadline,
};
use crate::helper::HelperHandle;

/// The `OutcomeUnknown` text when the helper does not answer in time.
const NO_ANSWER: &str = "no answer from the administrator helper";
/// The `Internal` text when the helper process ended or broke the protocol.
const HELPER_STOPPED: &str = "administrator helper stopped";
/// The `Internal` text when the helper refused the request.
const HELPER_REFUSED: &str = "refused by the administrator helper";
/// The `Internal` text for a reply that is not `Ok` or `Err`.
const UNEXPECTED_REPLY: &str = "unexpected reply from the administrator helper";
/// The `OutcomeUnknown` text for ESRCH after the change.
const EXITED_DURING: &str = "process exited during the change";
/// The `OutcomeUnknown` text for EINPROGRESS from a freeze.
const FREEZE_IN_PROGRESS: &str = "freeze still in progress";

impl PrivilegedOps for HelperHandle {
    fn call(
        &self,
        cx: &Cx,
        req: HelperRequest,
        fd: Option<OwnedFd>,
        deadline: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<HelperReply>, HelperCallError>> + Send + '_>> {
        let cx = cx.clone();
        Box::pin(async move { HelperHandle::call(self, &cx, req, fd, deadline).await })
    }

    fn state(&self) -> HelperState {
        HelperHandle::state(self)
    }
}

/// What one target sends. `Dump` goes through `dump::run_target`, which opens the file and
/// passes its descriptor to the helper (R-145).
enum Route {
    Call(HelperRequest),
    Dump(DumpArgs),
}

/// The arguments `dump::run_target` needs besides the context.
struct DumpArgs {
    mode: DumpMode,
    name: Arc<str>,
    key: ProcessKey,
}

/// Runs an admitted privileged request: one final state per target in ADR-005 order, and
/// returns the summary for `run_body` to emit. `None` when the task was cancelled; nothing more
/// is emitted then.
///
/// A kind or target type the helper does not take refuses the whole request with one
/// `Rejected(Unsupported)` and calls nothing. So does a helper that is not installed.
pub(super) async fn run_privileged(
    cx: &Cx,
    actx: &ActionCtx,
    events: &Emitter<'_>,
    req: &ActionRequest,
    per_target: &[Option<RejectReason>],
    helper_arc: &Arc<dyn PrivilegedOps>,
) -> Option<ActionState> {
    let helper: &dyn PrivilegedOps = helper_arc.as_ref();
    if helper.state() == HelperState::Missing {
        return Some(ActionState::Rejected(RejectReason::Unsupported));
    }
    let routes = match plan(&req.kind, &req.targets) {
        Some(routes) => routes,
        None => return Some(ActionState::Rejected(RejectReason::Unsupported)),
    };
    let admitted = |i: usize| per_target.get(i).copied().flatten().is_none();
    let mut run = Run {
        helper,
        fatal: None,
    };
    let mut states: Vec<ActionState> = per_target_states(per_target, req.targets.len());

    if matches!(req.kind, ActionKind::KillTree) {
        // ADR-006: SIGSTOP every target, then SIGKILL every target that stopped. A target that
        // may be stopped and was not killed gets SIGCONT on every way out (tasklens-nv7ao):
        // explicitly when the task returns, and from the guard's drop when the future is
        // dropped mid-call (a panic, or a runtime that drops the task).
        let mut guard = ResumeGuard {
            cx: cx.clone(),
            helper: Arc::clone(helper_arc),
            targets: req.targets.to_vec(),
            stopped: vec![false; req.targets.len()],
            armed: true,
        };
        for (i, target) in req.targets.iter().enumerate() {
            if !admitted(i) {
                continue;
            }
            if cx.is_cancel_requested() {
                guard.resume().await;
                return None;
            }
            // The stop may land even if this call never returns.
            guard.stopped[i] = true;
            states[i] = run.signal(cx, target, Signal::Stop).await;
            // A timed-out stop may still have landed.
            guard.stopped[i] = matches!(
                states[i],
                ActionState::Succeeded | ActionState::OutcomeUnknown(_)
            );
        }
        for (i, target) in req.targets.iter().enumerate() {
            if !admitted(i) || states[i] != ActionState::Succeeded {
                continue;
            }
            if cx.is_cancel_requested() {
                guard.resume().await;
                return None;
            }
            states[i] = run.signal(cx, target, Signal::Kill).await;
            if states[i] == ActionState::Succeeded {
                guard.stopped[i] = false;
            }
        }
        guard.resume().await;
        for (i, target) in req.targets.iter().enumerate() {
            log(&req.kind, target, &states[i]);
            emit(events, cx, event(req.id, Some(i), states[i].clone())).await;
        }
        return Some(summarize(&states));
    }

    for (i, (target, route)) in req.targets.iter().zip(routes).enumerate() {
        if cx.is_cancel_requested() {
            return None;
        }
        if admitted(i) {
            states[i] = match route {
                Route::Call(call) => run.call(cx, call).await,
                Route::Dump(d) => {
                    let progress = Progress::new(events, req.id, i);
                    let dump = dump::run_target(cx, actx, d.mode, &d.name, d.key, true, &progress);
                    AssertUnwindSafe(dump)
                        .catch_unwind()
                        .await
                        .unwrap_or_else(|_| internal_error())
                }
            };
        }
        log(&req.kind, target, &states[i]);
        emit(events, cx, event(req.id, Some(i), states[i].clone())).await;
    }
    Some(summarize(&states))
}

/// The targets a privileged KillTree may have stopped and not killed (tasklens-nv7ao).
/// `resume` sends their SIGCONT and disarms the guard. A guard dropped while armed (the action
/// future was dropped mid-call) spawns that resume as its own task, since a drop cannot await.
struct ResumeGuard {
    cx: Cx,
    helper: Arc<dyn PrivilegedOps>,
    targets: Vec<ActionTarget>,
    stopped: Vec<bool>,
    armed: bool,
}

impl ResumeGuard {
    async fn resume(&mut self) {
        resume(&self.cx, self.helper.as_ref(), &self.targets, &self.stopped).await;
        self.armed = false;
    }
}

impl Drop for ResumeGuard {
    fn drop(&mut self) {
        if !self.armed || !self.stopped.contains(&true) {
            return;
        }
        let helper = Arc::clone(&self.helper);
        let targets = std::mem::take(&mut self.targets);
        let stopped = std::mem::take(&mut self.stopped);
        let spawned = self.cx.spawn(move |cx| async move {
            resume(&cx, helper.as_ref(), &targets, &stopped).await;
        });
        if spawned.is_err() {
            tracing::warn!(target: "tasklens::action", kind = "KillTree", "could not start the resume of stopped processes");
        }
    }
}

/// The most time one resume pass may take, whatever the target count.
const RESUME_CAP: Duration = Duration::from_secs(30);

/// SIGCONT through the helper for each target with `stopped` set, so a KillTree that ends early
/// or fails a kill leaves no process stopped (tasklens-nv7ao). It runs with cancellation masked,
/// so a cancelled action still resumes what it stopped. Each call gets its own `QUICK_DEADLINE`,
/// so one slow target does not use up the time of the others, and the pass stops at
/// `RESUME_CAP`. It never prompts: while the helper is not unlocked, the targets left stay
/// stopped (logged). Results are logged only.
async fn resume(cx: &Cx, helper: &dyn PrivilegedOps, targets: &[ActionTarget], stopped: &[bool]) {
    if !stopped.contains(&true) {
        return;
    }
    let pass = async {
        for (target, _) in targets.iter().zip(stopped).filter(|(_, s)| **s) {
            if helper.state() != HelperState::Unlocked {
                tracing::warn!(target: "tasklens::action", kind = "KillTree", "administrator helper gone, stopped processes not resumed");
                return;
            }
            let Some(t) = helper_target(target) else {
                continue;
            };
            let req = HelperRequest::Signal {
                target: t,
                signal: Signal::Cont,
            };
            let call = helper.call(cx, req, None, QUICK_DEADLINE);
            let ok = matches!(
                with_deadline(cx, Some(QUICK_DEADLINE), call).await,
                Ok(Ok(ref r)) if matches!(r.last().map(|r| &r.body), Some(HelperReplyBody::Ok))
            );
            if !ok {
                tracing::warn!(target: "tasklens::action", kind = "KillTree", pid = target_pid(target), "resume after an unfinished kill failed");
            }
        }
    };
    let mut pass = std::pin::pin!(with_deadline(cx, Some(RESUME_CAP), pass));
    let done = std::future::poll_fn(|task| cx.masked(|| pass.as_mut().poll(task))).await;
    if done.is_err() {
        tracing::warn!(target: "tasklens::action", kind = "KillTree", "resume after an unfinished kill timed out");
    }
}

/// `Rejected(reason)` for a target admission refused, `Succeeded` as a placeholder otherwise.
fn per_target_states(per_target: &[Option<RejectReason>], len: usize) -> Vec<ActionState> {
    (0..len)
        .map(|i| match per_target.get(i).copied().flatten() {
            Some(reason) => ActionState::Rejected(reason),
            None => ActionState::Succeeded,
        })
        .collect()
}

/// The helper call for each target, or `None` when any `(kind, target)` pair has no helper
/// request. `KillTree` gets placeholder routes: it sends its signals itself.
fn plan(kind: &ActionKind, targets: &[ActionTarget]) -> Option<Vec<Route>> {
    targets.iter().map(|t| route(kind, t)).collect()
}

fn route(kind: &ActionKind, target: &ActionTarget) -> Option<Route> {
    use ActionKind as K;
    use ActionTarget as T;
    let signal = |signal: Signal| {
        helper_target(target).map(|target| Route::Call(HelperRequest::Signal { target, signal }))
    };
    let call = Route::Call;
    match (kind, target) {
        (K::Signal(s), T::Process(_) | T::Thread { .. }) => signal(*s),
        (K::KillTree, T::Process(_)) => signal(Signal::Kill),
        (K::Suspend, T::Process(_)) => signal(Signal::Stop),
        (K::Resume, T::Process(_)) => signal(Signal::Cont),
        (K::SetNice(nice), T::Process(_) | T::Thread { .. }) => {
            Some(call(HelperRequest::SetNice {
                target: helper_target(target)?,
                nice: *nice,
            }))
        }
        (K::SetSched { policy, rt_prio }, T::Process(_) | T::Thread { .. }) => {
            Some(call(HelperRequest::SetSched {
                target: helper_target(target)?,
                policy: *policy,
                rt_prio: *rt_prio,
            }))
        }
        (K::SetAffinity(set), T::Process(_) | T::Thread { .. }) => {
            Some(call(HelperRequest::SetAffinity {
                target: helper_target(target)?,
                set: *set,
            }))
        }
        (K::SetIoPriority(prio), T::Process(key)) => Some(call(HelperRequest::SetIoPriority {
            key: *key,
            prio: *prio,
        })),
        (K::FreezeGroup, T::Cgroup(cg)) => Some(call(HelperRequest::FreezeGroup(cgroup(cg)))),
        (K::ThawGroup, T::Cgroup(cg)) => Some(call(HelperRequest::ThawGroup(cgroup(cg)))),
        (K::KillGroup, T::Cgroup(cg)) => Some(call(HelperRequest::KillGroup(cgroup(cg)))),
        (K::Dump { mode, name }, T::Process(key)) => Some(Route::Dump(DumpArgs {
            mode: *mode,
            name: Arc::clone(name),
            key: *key,
        })),
        _ => None,
    }
}

fn helper_target(target: &ActionTarget) -> Option<HelperTarget> {
    match target {
        ActionTarget::Process(key) => Some(HelperTarget::Process(*key)),
        ActionTarget::Thread { process, tid } => Some(HelperTarget::Thread {
            process: *process,
            tid: *tid,
        }),
        _ => None,
    }
}

fn cgroup(cg: &CgroupRef) -> HelperCgroup {
    HelperCgroup {
        rel_path: cg.rel_path.to_string(),
        cgroup_id: cg.cgroup_id,
    }
}

/// The calls of one request. A dismissed or refused prompt, a failed start or a missing helper
/// ends every later target with the same state and sends nothing more (R-148 item 3).
struct Run<'a> {
    helper: &'a dyn PrivilegedOps,
    fatal: Option<ActionState>,
}

impl Run<'_> {
    async fn signal(&mut self, cx: &Cx, target: &ActionTarget, signal: Signal) -> ActionState {
        match helper_target(target) {
            Some(target) => {
                self.call(cx, HelperRequest::Signal { target, signal })
                    .await
            }
            None => ActionState::Rejected(RejectReason::Unsupported),
        }
    }

    /// One call with the 2 s deadline (ADR-006). A locked helper first starts its session and
    /// shows the polkit prompt, so that call also gets `PROMPT_DEADLINE`.
    async fn call(&mut self, cx: &Cx, req: HelperRequest) -> ActionState {
        if let Some(state) = &self.fatal {
            return state.clone();
        }
        let deadline = match self.helper.state() {
            HelperState::Locked => QUICK_DEADLINE + PROMPT_DEADLINE,
            _ => QUICK_DEADLINE,
        };
        let call = self.helper.call(cx, req, None, QUICK_DEADLINE);
        let result = AssertUnwindSafe(with_deadline(cx, Some(deadline), call))
            .catch_unwind()
            .await;
        match result {
            Err(_) => internal_error(),
            Ok(Err(_)) => ActionState::OutcomeUnknown(Arc::from(NO_ANSWER)),
            Ok(Ok(Ok(replies))) => match replies.last().map(|r| &r.body) {
                Some(HelperReplyBody::Ok) => ActionState::Succeeded,
                Some(HelperReplyBody::Err(e)) => map_helper_error(*e),
                _ => internal_text(UNEXPECTED_REPLY),
            },
            Ok(Ok(Err(e))) => {
                let state = map_call_error(&e);
                if matches!(
                    e,
                    HelperCallError::Missing
                        | HelperCallError::Cancelled
                        | HelperCallError::NotAuthorized
                        | HelperCallError::StartFailed(_)
                ) {
                    self.fatal = Some(state.clone());
                }
                state
            }
        }
    }
}

/// The E29-014 mapping of a helper error.
fn map_helper_error(e: HelperError) -> ActionState {
    match e {
        HelperError::IdentityChanged => ActionState::Rejected(RejectReason::IdentityChanged),
        HelperError::PermissionDenied => ActionState::Failed(ActionError::PermissionDenied),
        HelperError::NoSuchProcess => ActionState::Failed(ActionError::NoSuchProcess),
        HelperError::Partial { done, total } => {
            ActionState::Failed(ActionError::Partial { done, total })
        }
        HelperError::Os(n) if n == Errno::SRCH.raw_os_error() => {
            ActionState::OutcomeUnknown(Arc::from(EXITED_DURING))
        }
        HelperError::Os(n) if n == Errno::INPROGRESS.raw_os_error() => {
            ActionState::OutcomeUnknown(Arc::from(FREEZE_IN_PROGRESS))
        }
        HelperError::Os(n) => ActionState::Failed(ActionError::Os(n)),
        HelperError::NotAllowed | HelperError::TooLarge => internal_text(HELPER_REFUSED),
    }
}

/// The E29-014 mapping of a failed helper call (R-148 item 3).
fn map_call_error(e: &HelperCallError) -> ActionState {
    match e {
        HelperCallError::Missing => ActionState::Rejected(RejectReason::Unsupported),
        HelperCallError::Cancelled => ActionState::Failed(ActionError::AuthCancelled),
        HelperCallError::NotAuthorized => ActionState::Failed(ActionError::NotAuthorized),
        HelperCallError::StartFailed(reason) => {
            ActionState::Failed(ActionError::Internal(Arc::clone(reason)))
        }
        HelperCallError::Timeout => ActionState::OutcomeUnknown(Arc::from(NO_ANSWER)),
        HelperCallError::Exited | HelperCallError::Protocol(_) => internal_text(HELPER_STOPPED),
    }
}

fn internal_text(text: &str) -> ActionState {
    ActionState::Failed(ActionError::Internal(Arc::from(text)))
}

fn log(kind: &ActionKind, target: &ActionTarget, state: &ActionState) {
    tracing::info!(
        target: "tasklens::action",
        kind = kind_name(kind),
        pid = target_pid(target),
        privileged = true,
        result = ?state,
    );
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    use asupersync::channel::mpsc;
    use asupersync::types::Budget;
    use asupersync::{LabConfig, LabRuntime};
    use smallvec::SmallVec;
    use tl_model::actions::ActionId;
    use tl_model::time::BootId;

    use super::*;
    use crate::actions::{ActionOps, EndLock};
    use crate::config::{EngineConfig, EngineMode};
    use crate::dbus::ManagerConnSlot;

    const BOOT: BootId = BootId(1);

    struct NoOps;
    impl ActionOps for NoOps {}

    /// A helper that answers every signal `Ok`, except `fail` (pid, signal) pairs, which get
    /// `PermissionDenied`, and `hang` pairs, which never answer. `cancel_after` requests
    /// cancellation after that many calls.
    #[derive(Default)]
    struct FakeHelper {
        fail: Vec<(u32, Signal)>,
        hang: Vec<(u32, Signal)>,
        cancel_after: Option<usize>,
        calls: Mutex<Vec<(u32, Signal)>>,
    }

    impl PrivilegedOps for FakeHelper {
        fn call(
            &self,
            cx: &Cx,
            req: HelperRequest,
            _fd: Option<OwnedFd>,
            _deadline: Duration,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<HelperReply>, HelperCallError>> + Send + '_>>
        {
            let HelperRequest::Signal {
                target: HelperTarget::Process(key),
                signal,
            } = req
            else {
                panic!("unexpected request {req:?}");
            };
            let mut calls = self.calls.lock().unwrap();
            calls.push((key.pid, signal));
            if self.cancel_after == Some(calls.len()) {
                cx.set_cancel_requested(true);
            }
            if self.hang.contains(&(key.pid, signal)) {
                return Box::pin(std::future::pending());
            }
            let body = if self.fail.contains(&(key.pid, signal)) {
                HelperReplyBody::Err(HelperError::PermissionDenied)
            } else {
                HelperReplyBody::Ok
            };
            let reply = vec![HelperReply {
                seq: 1,
                last: true,
                body,
            }];
            Box::pin(async move { Ok(reply) })
        }

        fn state(&self) -> HelperState {
            HelperState::Unlocked
        }
    }

    fn key(pid: u32) -> ProcessKey {
        ProcessKey {
            start_ticks: 100 + u64::from(pid),
            boot_id: BOOT,
            pid,
        }
    }

    /// Runs a privileged KillTree on PIDs 1, 2, 3 and returns its result and the helper's calls.
    fn kill_tree(helper: FakeHelper) -> (Option<ActionState>, Vec<(u32, Signal)>) {
        kill_tree_within(helper, None)
    }

    /// `kill_tree`, with the action future dropped after `drop_after` when set. Virtual time
    /// runs on for 10 s in 1 s steps.
    fn kill_tree_within(
        helper: FakeHelper,
        drop_after: Option<Duration>,
    ) -> (Option<ActionState>, Vec<(u32, Signal)>) {
        let helper = Arc::new(helper);
        let (events_tx, _events) = async_channel::bounded(256);
        let (msgs, _msgs_rx) = mpsc::channel(16);
        let actx = Arc::new(ActionCtx {
            events: events_tx.clone(),
            msgs,
            ops: Arc::new(NoOps),
            boot_id: BOOT,
            uid: 1000,
            config: Arc::new(EngineConfig::new(
                EngineMode::Full,
                PathBuf::from("/nonexistent"),
            )),
            systemd_system: ManagerConnSlot::new(),
            systemd_user: ManagerConnSlot::new(),
            openers: None,
            helper: None,
            destroy_support_sent: AtomicBool::new(false),
            unit_bus_override: None,
            startup_paths: crate::actions::startup::StartupPaths::from_env(),
        });
        let req = ActionRequest {
            id: ActionId(1),
            kind: ActionKind::KillTree,
            targets: SmallVec::from_vec((1..=3).map(|p| ActionTarget::Process(key(p))).collect()),
            privileged: true,
        };
        let out = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&out);
        let task_helper: Arc<dyn PrivilegedOps> = Arc::clone(&helper) as Arc<dyn PrivilegedOps>;
        let mut lab = LabRuntime::new(LabConfig::new(7).max_steps(100_000));
        let root = lab.state.create_root_region(Budget::INFINITE);
        let (task, _handle) = lab
            .state
            .create_task(root, Budget::INFINITE, async move {
                let cx = Cx::current().expect("task has a Cx");
                let ended = EndLock::default();
                let events = Emitter {
                    events: &events_tx,
                    ended: &ended,
                };
                let per_target = [None, None, None];
                let run = run_privileged(&cx, &actx, &events, &req, &per_target, &task_helper);
                let state = match drop_after {
                    // An elapsed wait drops `run` mid-call.
                    Some(d) => crate::time_util::timeout(&cx, d, run).await.unwrap_or(None),
                    None => run.await,
                };
                *sink.lock().unwrap() = Some(state);
            })
            .expect("task is created");
        lab.scheduler.lock().schedule(task, 0);
        lab.run_until_idle();
        for _ in 0..10 {
            lab.advance_time(Duration::from_secs(1).as_nanos() as u64);
            lab.step_for_test();
            lab.run_until_idle();
        }
        let state = out.lock().unwrap().take().expect("task finished");
        let calls = helper.calls.lock().unwrap().clone();
        (state, calls)
    }

    use Signal::{Cont, Kill, Stop};

    #[test]
    fn kill_tree_all_killed_sends_no_cont() {
        let (state, calls) = kill_tree(FakeHelper {
            fail: vec![],
            ..FakeHelper::default()
        });
        assert_eq!(state, Some(ActionState::Succeeded));
        assert_eq!(
            calls,
            [
                (1, Stop),
                (2, Stop),
                (3, Stop),
                (1, Kill),
                (2, Kill),
                (3, Kill)
            ]
        );
    }

    /// tasklens-nv7ao: a failed SIGKILL resumes that target instead of leaving it stopped.
    #[test]
    fn kill_tree_failed_kill_resumes_target() {
        let (state, calls) = kill_tree(FakeHelper {
            fail: vec![(2, Kill)],
            ..FakeHelper::default()
        });
        assert!(matches!(state, Some(ActionState::Failed(_))), "{state:?}");
        assert_eq!(
            calls,
            [
                (1, Stop),
                (2, Stop),
                (3, Stop),
                (1, Kill),
                (2, Kill),
                (3, Kill),
                (2, Cont)
            ]
        );
    }

    /// tasklens-nv7ao: a cancel between the stops resumes every target already stopped.
    #[test]
    fn kill_tree_cancel_after_stop_resumes_stopped() {
        let (state, calls) = kill_tree(FakeHelper {
            fail: vec![],
            cancel_after: Some(2),
            ..FakeHelper::default()
        });
        assert_eq!(state, None);
        assert_eq!(calls, [(1, Stop), (2, Stop), (1, Cont), (2, Cont)]);
    }

    /// tasklens-nv7ao: a cancel during the kills resumes only the targets not yet killed.
    #[test]
    fn kill_tree_cancel_during_kill_resumes_the_rest() {
        let (state, calls) = kill_tree(FakeHelper {
            fail: vec![],
            cancel_after: Some(4),
            ..FakeHelper::default()
        });
        assert_eq!(state, None);
        assert_eq!(
            calls,
            [
                (1, Stop),
                (2, Stop),
                (3, Stop),
                (1, Kill),
                (2, Cont),
                (3, Cont)
            ]
        );
    }

    /// tasklens-nv7ao (review item 1): an action future dropped while its second SIGSTOP waits
    /// still resumes both targets, from the guard's drop. Target 2's stop may have landed.
    #[test]
    fn kill_tree_dropped_mid_call_resumes_stopped() {
        let (state, calls) = kill_tree_within(
            FakeHelper {
                hang: vec![(2, Stop)],
                ..FakeHelper::default()
            },
            Some(Duration::from_secs(1)),
        );
        assert_eq!(state, None);
        assert_eq!(calls, [(1, Stop), (2, Stop), (1, Cont), (2, Cont)]);
    }

    /// tasklens-nv7ao (review item 2): a resume that never answers uses only its own deadline,
    /// so the next target is still resumed.
    #[test]
    fn kill_tree_slow_resume_does_not_skip_the_rest() {
        let (state, calls) = kill_tree(FakeHelper {
            fail: vec![(1, Kill), (2, Kill)],
            hang: vec![(1, Cont)],
            ..FakeHelper::default()
        });
        assert!(matches!(state, Some(ActionState::Failed(_))), "{state:?}");
        assert_eq!(calls[6..], [(1, Cont), (2, Cont)]);
    }
}
