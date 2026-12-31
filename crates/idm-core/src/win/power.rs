//! Keeping the machine up while there is something to do, and what to do
//! once there is not: sleep, hibernate, or shut down.
//!
//! The first half is [`StayAwake`], with [`WakeTimer`] for a machine that is
//! asleep already. The rest is about the second.
//!
//! This is the most destructive thing the application can do, so the rules are
//! deliberately strict and are enforced here rather than left to callers:
//!
//! * **Never the default.** [`PostAction::Nothing`] unless explicitly chosen.
//! * **Only on success.** A failed or cancelled download aborts the action.
//!   Shutting the machine down on a failure would hide the failure and lose
//!   the chance to retry while the user was still there.
//! * **Always a countdown.** The action is armed, not taken, and anything can
//!   cancel it while it counts down. A user who wandered back to the machine
//!   gets a chance to stop it.
//! * **Cancellation is permanent.** Once cancelled, the armed action does not
//!   rearm itself from the same trigger.
//!
//! The system call sits behind [`PowerBackend`] so every rule above is
//! testable without putting the machine to sleep.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// What to do when the queue drains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PostAction {
    #[default]
    Nothing,
    /// Close the application, leaving the machine running.
    ExitApp,
    Sleep,
    Hibernate,
    Shutdown,
}

impl PostAction {
    /// Whether this action takes the machine away from the user.
    pub fn is_disruptive(self) -> bool {
        matches!(self, Self::Sleep | Self::Hibernate | Self::Shutdown)
    }

    pub fn describe(self) -> &'static str {
        match self {
            Self::Nothing => "stay running",
            Self::ExitApp => "close DivinePulse",
            Self::Sleep => "put this computer to sleep",
            Self::Hibernate => "hibernate this computer",
            Self::Shutdown => "shut this computer down",
        }
    }
}

/// Default grace period. Long enough to notice and stop, short enough to be
/// useful when leaving a machine downloading overnight.
pub const DEFAULT_COUNTDOWN: Duration = Duration::from_secs(60);

/// The minimum countdown that may be configured.
///
/// A zero-second countdown would make the action effectively uncancellable,
/// which defeats the point of arming rather than acting.
pub const MIN_COUNTDOWN: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionOutcome {
    /// Nothing was configured.
    NotRequested,
    /// Something failed, so the action was deliberately skipped.
    SkippedOnFailure,
    /// Cancelled during the countdown.
    Cancelled,
    Performed(PostAction),
}

#[derive(Debug, thiserror::Error)]
pub enum PowerError {
    #[error("the system refused the request: {0}")]
    Refused(String),
    #[error("this build cannot control system power state")]
    Unsupported,
}

/// The system call, behind a trait so the policy above can be tested without
/// actually suspending the machine.
pub trait PowerBackend: Send + Sync {
    fn shutdown(&self) -> Result<(), PowerError>;
    /// `hibernate` false means sleep.
    fn suspend(&self, hibernate: bool) -> Result<(), PowerError>;
}

/// Arms a post-download action and counts it down.
///
/// Cancellation is a flag rather than a channel so that any part of the
/// application — a tray menu, a keypress, a newly queued download — can stop
/// it without holding a handle.
pub struct ArmedAction {
    action: PostAction,
    countdown: Duration,
    cancelled: Arc<AtomicBool>,
}

impl ArmedAction {
    pub fn new(action: PostAction, countdown: Duration) -> Self {
        Self {
            action,
            // Clamp rather than reject: a caller asking for an impossible
            // grace period should still get a cancellable one.
            countdown: countdown.max(MIN_COUNTDOWN),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn action(&self) -> PostAction {
        self.action
    }

    pub fn countdown(&self) -> Duration {
        self.countdown
    }

    /// A handle that can cancel this action from anywhere.
    pub fn canceller(&self) -> Canceller {
        Canceller { cancelled: Arc::clone(&self.cancelled) }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Counts down and then performs the action.
    ///
    /// `all_succeeded` gates everything: a queue that ended with a failure
    /// never triggers a disruptive action, whatever was configured.
    /// `on_tick` reports remaining whole seconds so a UI can show them.
    pub async fn run<B, F>(
        self,
        backend: &B,
        all_succeeded: bool,
        mut on_tick: F,
    ) -> Result<ActionOutcome, PowerError>
    where
        B: PowerBackend + ?Sized,
        F: FnMut(Duration),
    {
        if self.action == PostAction::Nothing {
            return Ok(ActionOutcome::NotRequested);
        }
        if !all_succeeded {
            tracing::info!(
                action = ?self.action,
                "skipping the post-download action because something failed"
            );
            return Ok(ActionOutcome::SkippedOnFailure);
        }

        let step = Duration::from_millis(250);
        let mut remaining = self.countdown;
        while !remaining.is_zero() {
            if self.is_cancelled() {
                return Ok(ActionOutcome::Cancelled);
            }
            on_tick(remaining);
            let sleep_for = step.min(remaining);
            tokio::time::sleep(sleep_for).await;
            remaining = remaining.saturating_sub(sleep_for);
        }
        // Checked once more after the countdown, so a cancellation in the
        // final moment still wins.
        if self.is_cancelled() {
            return Ok(ActionOutcome::Cancelled);
        }

        match self.action {
            PostAction::Nothing => Ok(ActionOutcome::NotRequested),
            // The caller owns process lifetime; this is only the decision.
            PostAction::ExitApp => Ok(ActionOutcome::Performed(PostAction::ExitApp)),
            PostAction::Sleep => {
                backend.suspend(false)?;
                Ok(ActionOutcome::Performed(PostAction::Sleep))
            }
            PostAction::Hibernate => {
                backend.suspend(true)?;
                Ok(ActionOutcome::Performed(PostAction::Hibernate))
            }
            PostAction::Shutdown => {
                backend.shutdown()?;
                Ok(ActionOutcome::Performed(PostAction::Shutdown))
            }
        }
    }
}

/// Cancels an armed action from anywhere in the application.
#[derive(Debug, Clone)]
pub struct Canceller {
    cancelled: Arc<AtomicBool>,
}

impl Canceller {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// The real thing.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemPower;

impl PowerBackend for SystemPower {
    fn shutdown(&self) -> Result<(), PowerError> {
        platform::shutdown()
    }

    fn suspend(&self, hibernate: bool) -> Result<(), PowerError> {
        platform::suspend(hibernate)
    }
}

/// Asks Windows not to go to sleep for want of anybody at the keyboard.
///
/// Windows counts keys and mouse movement, not bytes, so a machine left to
/// download overnight was asleep in half an hour with the download stopped.
/// Only that timer is held off. The screen still goes dark, and closing the
/// lid or choosing Sleep still does what it says.
///
/// A named request rather than `SetThreadExecutionState`, which belongs to
/// the thread that called it, and tasks here move between threads. It also
/// gives `powercfg /requests` a reason to show whoever goes looking. Windows
/// takes it back by itself if this process ends without doing so.
#[derive(Debug, Default)]
pub struct StayAwake {
    /// Made on first use. An app that never downloads never asks.
    request: Option<platform::Request>,
    held: bool,
}

impl StayAwake {
    /// Holds sleep off, or stops doing so. Saying the same again is free.
    pub fn set(&mut self, wanted: bool) -> Result<(), PowerError> {
        if wanted == self.held {
            return Ok(());
        }
        if self.request.is_none() {
            self.request = Some(platform::Request::new()?);
        }
        if let Some(request) = &self.request {
            request.set(wanted)?;
        }
        self.held = wanted;
        Ok(())
    }

    pub fn is_held(&self) -> bool {
        self.held
    }
}

/// Has Windows wake the machine up at a given moment.
///
/// For downloads held back until a certain hour. By then a machine left alone
/// is asleep, and nothing in this program runs on a machine that is asleep.
///
/// Whether it works is the power plan's to say: see [`wake_allowed`].
#[derive(Debug, Default)]
pub struct WakeTimer {
    /// Made on first use, as for [`StayAwake`].
    timer: Option<platform::Timer>,
    at: Option<SystemTime>,
}

impl WakeTimer {
    /// Wakes the machine at `at` and at no other time, or not at all.
    ///
    /// Asked every few seconds with the moment worked out afresh, which comes
    /// out a second either way of the last. That is the same answer, and is
    /// not passed on.
    pub fn set(&mut self, at: Option<SystemTime>) -> Result<(), PowerError> {
        let same = match (self.at, at) {
            (None, None) => true,
            (Some(was), Some(now)) => {
                let apart = now.duration_since(was).or_else(|_| was.duration_since(now));
                apart.is_ok_and(|apart| apart < Duration::from_secs(5))
            }
            _ => false,
        };
        if same {
            return Ok(());
        }
        if self.timer.is_none() {
            self.timer = Some(platform::Timer::new()?);
        }
        if let Some(timer) = &self.timer {
            timer.set(at)?;
        }
        self.at = at;
        Ok(())
    }
}

/// Whether Windows lets a program wake this machine: plugged in, and on
/// battery. `None` when it will not say.
///
/// "Allow wake timers", in the power plan. As it comes, on for a machine that
/// is plugged in and off for one on battery, which is what somebody carrying a
/// laptop in a bag would want.
pub fn wake_allowed() -> Option<(bool, bool)> {
    platform::wake_allowed()
}

#[cfg(windows)]
mod platform {
    use super::PowerError;

    use std::time::SystemTime;

    use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LUID, LocalFree};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Power::{
        PowerClearRequest, PowerCreateRequest, PowerGetActiveScheme, PowerReadACValueIndex,
        PowerReadDCValueIndex, PowerRequestSystemRequired, PowerSetRequest, SetSuspendState,
    };
    use windows::Win32::System::Shutdown::{
        EWX_POWEROFF, EWX_SHUTDOWN, ExitWindowsEx, SHTDN_REASON_FLAG_PLANNED,
        SHTDN_REASON_MAJOR_APPLICATION, SHTDN_REASON_MINOR_MAINTENANCE,
    };
    use windows::Win32::System::SystemServices::{
        GUID_ALLOW_RTC_WAKE, GUID_SLEEP_SUBGROUP, POWER_REQUEST_CONTEXT_VERSION,
    };
    use windows::Win32::System::Threading::{
        CancelWaitableTimer, CreateWaitableTimerExW, GetCurrentProcess, OpenProcessToken,
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0, SetWaitableTimer,
        TIMER_ALL_ACCESS,
    };
    use windows::core::{GUID, PCWSTR, PWSTR, w};

    /// One power request, let go of when dropped.
    #[derive(Debug)]
    pub(super) struct Request(HANDLE);

    // SAFETY: a power request is a kernel object named by its handle. Any
    // thread may use it, and only `drop` closes it.
    unsafe impl Send for Request {}
    // SAFETY: as above; the kernel does its own locking.
    unsafe impl Sync for Request {}

    impl Request {
        pub(super) fn new() -> Result<Self, PowerError> {
            let context = REASON_CONTEXT {
                Version: POWER_REQUEST_CONTEXT_VERSION,
                Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                Reason: REASON_CONTEXT_0 {
                    // Never written to, whatever the type says: Windows
                    // copies the words out.
                    SimpleReasonString: PWSTR(w!("DivinePulse is downloading").as_ptr().cast_mut()),
                },
            };
            // SAFETY: `context` is fully formed, and its string is static and
            // NUL-terminated.
            unsafe { PowerCreateRequest(&raw const context) }
                .map(Self)
                .map_err(|error| PowerError::Refused(format!("PowerCreateRequest: {error}")))
        }

        pub(super) fn set(&self, wanted: bool) -> Result<(), PowerError> {
            // SAFETY: the handle is live for as long as `self` is.
            unsafe {
                if wanted {
                    PowerSetRequest(self.0, PowerRequestSystemRequired)
                } else {
                    PowerClearRequest(self.0, PowerRequestSystemRequired)
                }
            }
            .map_err(|error| PowerError::Refused(format!("PowerSetRequest: {error}")))
        }
    }

    impl Drop for Request {
        fn drop(&mut self) {
            // SAFETY: the handle came from PowerCreateRequest and is not used
            // again. Closing it takes back anything still being asked for.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    /// One waitable timer, let go of when dropped.
    #[derive(Debug)]
    pub(super) struct Timer(pub(super) HANDLE);

    // SAFETY: as for `Request`.
    unsafe impl Send for Timer {}
    // SAFETY: as for `Request`.
    unsafe impl Sync for Timer {}

    impl Timer {
        pub(super) fn new() -> Result<Self, PowerError> {
            // SAFETY: no attributes and no name, both of which may be null.
            unsafe { CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0) }
                .map(Self)
                .map_err(|error| PowerError::Refused(format!("CreateWaitableTimerEx: {error}")))
        }

        pub(super) fn set(&self, at: Option<SystemTime>) -> Result<(), PowerError> {
            let Some(at) = at else {
                // SAFETY: the handle is live for as long as `self` is.
                return unsafe { CancelWaitableTimer(self.0) }
                    .map_err(|error| PowerError::Refused(format!("CancelWaitableTimer: {error}")));
            };
            let due = file_time(at);
            // By the clock, and never so many seconds from now: Windows stops
            // counting those while the machine is asleep, which is the only
            // time this timer is for.
            // SAFETY: the handle is live, and `due` outlives the call.
            unsafe { SetWaitableTimer(self.0, &raw const due, 0, None, None, true) }
                .map_err(|error| PowerError::Refused(format!("SetWaitableTimer: {error}")))
        }
    }

    impl Drop for Timer {
        fn drop(&mut self) {
            // SAFETY: the handle came from CreateWaitableTimerEx and is not
            // used again. Closing it calls the timer off.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    /// Tenths of a microsecond since 1601, which is how Windows counts.
    fn file_time(at: SystemTime) -> i64 {
        const FROM_1601_TO_1970: u64 = 11_644_473_600;
        let since = at.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        ((since.as_secs() + FROM_1601_TO_1970) * 10_000_000) as i64
            + i64::from(since.subsec_nanos() / 100)
    }

    pub(super) fn wake_allowed() -> Option<(bool, bool)> {
        let mut scheme: *mut GUID = std::ptr::null_mut();
        // SAFETY: a valid out-pointer; what it is given is freed below.
        if unsafe { PowerGetActiveScheme(None, &raw mut scheme) }.is_err() || scheme.is_null() {
            return None;
        }
        let (mut plugged_in, mut on_battery) = (0, 0);
        let (group, setting) = (GUID_SLEEP_SUBGROUP, GUID_ALLOW_RTC_WAKE);
        // SAFETY: every pointer is to something live for the whole call, and
        // `scheme` came from PowerGetActiveScheme, whose memory is ours to
        // free once and is not used after.
        let read = unsafe {
            let ac = PowerReadACValueIndex(
                None,
                Some(scheme),
                Some(&raw const group),
                Some(&raw const setting),
                &raw mut plugged_in,
            );
            let dc = PowerReadDCValueIndex(
                None,
                Some(scheme),
                Some(&raw const group),
                Some(&raw const setting),
                &raw mut on_battery,
            );
            let _ = LocalFree(Some(HLOCAL(scheme.cast())));
            ac.is_ok() && dc == 0
        };
        // One is yes. Two is "important ones only", which means Windows' own.
        read.then_some((plugged_in == 1, on_battery == 1))
    }

    /// Shutting the machine down requires `SeShutdownPrivilege`, which a
    /// process holds but does not have enabled by default.
    fn enable_shutdown_privilege() -> Result<(), PowerError> {
        let mut token = HANDLE::default();
        // SAFETY: GetCurrentProcess returns a pseudo-handle needing no close;
        // `token` is a valid out-pointer.
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &raw mut token,
            )
        }
        .map_err(|error| PowerError::Refused(format!("OpenProcessToken: {error}")))?;

        let mut luid = LUID::default();
        // SAFETY: a static NUL-terminated wide string and a valid out-pointer.
        let looked_up = unsafe {
            LookupPrivilegeValueW(PCWSTR::null(), w!("SeShutdownPrivilege"), &raw mut luid)
        };
        let result = looked_up.and_then(|()| {
            let privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
            };
            // SAFETY: `token` is live and `privileges` is correctly formed.
            unsafe {
                AdjustTokenPrivileges(token, false, Some(&raw const privileges), 0, None, None)
            }
        });
        // SAFETY: `token` came from OpenProcessToken and is not used again.
        let _ = unsafe { CloseHandle(token) };
        result.map_err(|error| PowerError::Refused(format!("AdjustTokenPrivileges: {error}")))
    }

    pub(super) fn shutdown() -> Result<(), PowerError> {
        enable_shutdown_privilege()?;
        // Flagged as planned and application-initiated, so it is recorded
        // correctly in the event log rather than looking like a crash.
        // SAFETY: both arguments are plain flag values.
        unsafe {
            ExitWindowsEx(
                EWX_SHUTDOWN | EWX_POWEROFF,
                SHTDN_REASON_MAJOR_APPLICATION
                    | SHTDN_REASON_MINOR_MAINTENANCE
                    | SHTDN_REASON_FLAG_PLANNED,
            )
        }
        .map_err(|error| PowerError::Refused(format!("ExitWindowsEx: {error}")))
    }

    pub(super) fn suspend(hibernate: bool) -> Result<(), PowerError> {
        // `force` is false so applications get a chance to object, and
        // wake events are left enabled.
        // SAFETY: plain boolean arguments.
        let ok = unsafe { SetSuspendState(hibernate, false, false) };
        if ok { Ok(()) } else { Err(PowerError::Refused("SetSuspendState returned false".into())) }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::PowerError;

    use std::time::SystemTime;

    #[derive(Debug)]
    pub(super) struct Timer;

    impl Timer {
        pub(super) fn new() -> Result<Self, PowerError> {
            Err(PowerError::Unsupported)
        }

        pub(super) fn set(&self, _at: Option<SystemTime>) -> Result<(), PowerError> {
            Err(PowerError::Unsupported)
        }
    }

    pub(super) fn wake_allowed() -> Option<(bool, bool)> {
        None
    }

    #[derive(Debug)]
    pub(super) struct Request;

    impl Request {
        pub(super) fn new() -> Result<Self, PowerError> {
            Err(PowerError::Unsupported)
        }

        pub(super) fn set(&self, _wanted: bool) -> Result<(), PowerError> {
            Err(PowerError::Unsupported)
        }
    }

    pub(super) fn shutdown() -> Result<(), PowerError> {
        Err(PowerError::Unsupported)
    }

    pub(super) fn suspend(_hibernate: bool) -> Result<(), PowerError> {
        Err(PowerError::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Records what it was asked to do instead of doing it.
    #[derive(Default)]
    struct FakePower {
        calls: Mutex<Vec<String>>,
    }

    impl FakePower {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl PowerBackend for FakePower {
        fn shutdown(&self) -> Result<(), PowerError> {
            self.calls.lock().unwrap().push("shutdown".into());
            Ok(())
        }

        fn suspend(&self, hibernate: bool) -> Result<(), PowerError> {
            self.calls.lock().unwrap().push(if hibernate {
                "hibernate".into()
            } else {
                "sleep".into()
            });
            Ok(())
        }
    }

    /// A countdown short enough for a test but still clamped to the minimum.
    fn armed(action: PostAction) -> ArmedAction {
        ArmedAction::new(action, Duration::from_millis(1))
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_happens_unless_an_action_was_chosen() {
        let power = FakePower::default();
        let outcome = armed(PostAction::Nothing).run(&power, true, |_| {}).await.unwrap();
        assert_eq!(outcome, ActionOutcome::NotRequested);
        assert!(power.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_download_never_shuts_the_machine_down() {
        // The important one. Shutting down on failure hides the failure and
        // takes away the chance to retry while the user is still there.
        let power = FakePower::default();
        let outcome = armed(PostAction::Shutdown).run(&power, false, |_| {}).await.unwrap();
        assert_eq!(outcome, ActionOutcome::SkippedOnFailure);
        assert!(power.calls().is_empty(), "nothing should have been attempted");
    }

    #[tokio::test(start_paused = true)]
    async fn a_successful_queue_performs_the_action() {
        let power = FakePower::default();
        let outcome = armed(PostAction::Shutdown).run(&power, true, |_| {}).await.unwrap();
        assert_eq!(outcome, ActionOutcome::Performed(PostAction::Shutdown));
        assert_eq!(power.calls(), vec!["shutdown"]);
    }

    #[tokio::test(start_paused = true)]
    async fn sleep_and_hibernate_are_distinct() {
        let power = FakePower::default();
        armed(PostAction::Sleep).run(&power, true, |_| {}).await.unwrap();
        armed(PostAction::Hibernate).run(&power, true, |_| {}).await.unwrap();
        assert_eq!(power.calls(), vec!["sleep", "hibernate"]);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_during_the_countdown_stops_it() {
        let power = FakePower::default();
        let action = ArmedAction::new(PostAction::Shutdown, Duration::from_secs(60));
        let canceller = action.canceller();

        // Cancel the moment the first tick is reported.
        let outcome = action.run(&power, true, |_| canceller.cancel()).await.unwrap();

        assert_eq!(outcome, ActionOutcome::Cancelled);
        assert!(power.calls().is_empty(), "a cancelled action must not run");
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_before_the_countdown_starts_also_works() {
        let power = FakePower::default();
        let action = ArmedAction::new(PostAction::Shutdown, Duration::from_secs(60));
        action.canceller().cancel();
        let outcome = action.run(&power, true, |_| {}).await.unwrap();
        assert_eq!(outcome, ActionOutcome::Cancelled);
        assert!(power.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_countdown_is_reported_so_a_ui_can_show_it() {
        let power = FakePower::default();
        let ticks = std::sync::Mutex::new(Vec::new());
        ArmedAction::new(PostAction::Sleep, Duration::from_secs(10))
            .run(&power, true, |remaining| ticks.lock().unwrap().push(remaining))
            .await
            .unwrap();

        let ticks = ticks.into_inner().unwrap();
        assert!(ticks.len() > 1, "should report progress, got {ticks:?}");
        // Counts down, never up.
        for pair in ticks.windows(2) {
            assert!(pair[0] >= pair[1], "countdown went backwards: {pair:?}");
        }
    }

    #[test]
    fn a_countdown_shorter_than_the_minimum_is_clamped() {
        // A zero-second countdown would be uncancellable, which defeats the
        // point of arming rather than acting.
        let action = ArmedAction::new(PostAction::Shutdown, Duration::ZERO);
        assert_eq!(action.countdown(), MIN_COUNTDOWN);
        assert!(!action.is_cancelled());
    }

    #[test]
    fn disruptive_actions_are_identified() {
        assert!(PostAction::Shutdown.is_disruptive());
        assert!(PostAction::Sleep.is_disruptive());
        assert!(PostAction::Hibernate.is_disruptive());
        // These leave the machine usable.
        assert!(!PostAction::Nothing.is_disruptive());
        assert!(!PostAction::ExitApp.is_disruptive());
    }

    #[test]
    #[cfg(windows)]
    fn sleep_can_be_held_off_and_let_go_of_as_often_as_wanted() {
        // Against Windows itself, which refuses to clear what was not set:
        // that is what would show the two getting out of step.
        let mut awake = StayAwake::default();
        awake.set(false).unwrap();
        assert!(awake.request.is_none(), "nothing was asked of Windows for that");
        for _ in 0..3 {
            awake.set(true).unwrap();
            awake.set(true).unwrap();
            assert!(awake.is_held());
            awake.set(false).unwrap();
            assert!(!awake.is_held());
        }
    }

    #[test]
    #[cfg(windows)]
    fn a_wake_timer_goes_off_when_it_was_set_for_and_not_once_called_off() {
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::WaitForSingleObject;

        let gone_off = |wake: &WakeTimer, ms| {
            // SAFETY: the handle is live for as long as `wake` is.
            let waited = unsafe { WaitForSingleObject(wake.timer.as_ref().unwrap().0, ms) };
            waited == WAIT_OBJECT_0
        };
        let mut wake = WakeTimer::default();
        wake.set(None).unwrap();
        assert!(wake.timer.is_none(), "nothing was asked of Windows for that");

        // Read by the clock on the wall, so a mistake in turning that into
        // Windows' own count shows here as a timer that is centuries out.
        wake.set(Some(SystemTime::now() + Duration::from_secs(60))).unwrap();
        assert!(!gone_off(&wake, 100));
        wake.set(Some(SystemTime::now() + Duration::from_millis(500))).unwrap();
        assert!(gone_off(&wake, 5000));

        wake.set(Some(SystemTime::now() + Duration::from_secs(60))).unwrap();
        wake.set(None).unwrap();
        assert!(!gone_off(&wake, 100));
    }

    #[test]
    #[cfg(windows)]
    fn the_power_plan_says_whether_it_can_be_woken() {
        assert!(wake_allowed().is_some());
    }

    #[test]
    fn the_default_is_to_do_nothing() {
        assert_eq!(PostAction::default(), PostAction::Nothing);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusing_backend_surfaces_the_error() {
        struct Refusing;
        impl PowerBackend for Refusing {
            fn shutdown(&self) -> Result<(), PowerError> {
                Err(PowerError::Refused("no privilege".into()))
            }
            fn suspend(&self, _: bool) -> Result<(), PowerError> {
                Err(PowerError::Refused("no privilege".into()))
            }
        }
        let outcome = armed(PostAction::Shutdown).run(&Refusing, true, |_| {}).await;
        assert!(outcome.is_err(), "a refusal should be reported, not swallowed");
    }
}
