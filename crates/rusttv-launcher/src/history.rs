//! The launcher's side of the history (HISTORY.md): one thread owns the
//! [`TvHistory`]; the UI and the door send it jobs.
//!
//! The UI never waits on it on the key path (only for the Settings page's
//! data and for an approved change); the door's binder threads wait for
//! their answer. Packing runs here at background priority while the
//! launcher is off screen, and stops when it comes back (HISTORY.md § 9).

use rusttv_history::stage::{Moment, Slot};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use rusttv_history::door::{ApprovedChange, CommitKind, CommitResult};
use rusttv_history::tv::{ApplyOutcome, Refused, TvClock, TvDevice, TvHistory};
use rusttv_history::{Author, EntryId, HistoryError, HistoryId, SETTING_KEYS, State, diff};

use crate::settings::{Draft, EntryView, Overview};

/// Entries the Settings page lists.
const PAGE_ENTRIES: usize = 200;

/// What the history thread needs from the platform.
pub(crate) trait HistoryPlatform: Send {
    /// The launcher's files directory.
    fn root(&self) -> PathBuf;
    /// The device and the clock, borrowed together.
    fn parts(&mut self) -> (&mut dyn TvDevice, &dyn TvClock);
    /// A new random history id.
    fn new_id(&self) -> HistoryId;
    /// Whether this build is debuggable or profileable (approvals off).
    fn test_build(&self) -> bool;
    /// Lowers this thread's CPU priority (packing must not slow Home).
    fn lower_priority(&self) {}
}

type Reply<T> = Sender<T>;

/// What History's tile shows (PANELS.md § 4, "History's faces"): the newest
/// entry's time and how many approvals wait for the computer. The history
/// thread keeps it after the work that changes it, so Home reads it
/// without any history I/O (HISTORY.md § 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Summary {
    /// When the newest entry was made (TV clock, Unix seconds); `None`
    /// while the history is empty.
    pub last_unix: Option<i64>,
    /// Approvals waiting for the computer (HISTORY.md § 6.3).
    pub pending: usize,
}

/// Work for the history thread.
enum Job {
    LauncherEdited,
    Pack,
    Overview(Reply<Overview>),
    RestoreDraft(EntryId, Reply<Result<Draft, String>>),
    Apply(Draft, Reply<Result<ApplyOutcome, Refused>>),
    WrongCode(Reply<u64>),
    CorrectCode,
    Now(Reply<Moment>),
    #[cfg_attr(
        not(target_os = "android"),
        expect(dead_code, reason = "the door is the Android provider")
    )]
    Export(Option<String>, Reply<Result<Vec<u8>, Refused>>),
    #[cfg_attr(
        not(target_os = "android"),
        expect(dead_code, reason = "the door is the Android provider")
    )]
    Pending(Reply<Result<String, Refused>>),
    #[cfg_attr(
        not(target_os = "android"),
        expect(dead_code, reason = "the door is the Android provider")
    )]
    Commit(CommitKind, Vec<u8>, Reply<CommitResult>),
}

/// The handle to the history thread.
#[derive(Debug, Clone)]
pub(crate) struct History {
    jobs: Sender<Job>,
    /// Set while a TV change's journal exists: the UI doesn't write the
    /// order file then (HISTORY.md § 4.1 step 7).
    busy: Arc<AtomicBool>,
    /// Stops a running pack when the launcher comes back.
    interrupt: Arc<AtomicBool>,
    /// Set when recovery or a change rewrote the launcher's state: the UI
    /// reloads it.
    launcher_changed: Arc<AtomicBool>,
    /// History's tile data, once the thread has read it ([`Summary`]).
    summary: Arc<Mutex<Option<Summary>>>,
    /// The launcher's files directory (the staging slot is under it).
    root: PathBuf,
}

static GLOBAL: OnceLock<History> = OnceLock::new();

impl History {
    /// The process's history thread, started on first use with the
    /// platform `make` builds (the activity or the door, whichever is first).
    pub fn global(make: impl FnOnce() -> Box<dyn HistoryPlatform>) -> &'static Self {
        GLOBAL.get_or_init(|| Self::start(make()))
    }

    /// The process's history thread, if something started it.
    pub fn get() -> Option<&'static Self> {
        GLOBAL.get()
    }

    /// Starts a history thread (the process's own goes through [`Self::global`]).
    pub fn start(platform: Box<dyn HistoryPlatform>) -> Self {
        let root = platform.root();
        // Once per process, before any check can start (they need this
        // handle): a review lives only in memory, and a crash marker means
        // the launcher died checking that package (SECURITY.md "Packages:
        // staging and install" rule 5).
        Slot::new(root.join("staging")).after_start();
        let (jobs, receiver) = mpsc::channel();
        let history = Self {
            jobs,
            busy: Arc::default(),
            interrupt: Arc::default(),
            launcher_changed: Arc::default(),
            summary: Arc::default(),
            root,
        };
        let shared = history.clone();
        let spawned = thread::Builder::new()
            .name("rusttv-history".to_owned())
            .spawn(move || work(platform, &receiver, &shared));
        if let Err(error) = spawned {
            log::warn!("history is off: starting its thread failed: {error}");
        }
        history
    }

    fn send(&self, job: Job) {
        // Fails only when the thread is gone; history is then off.
        let _ = self.jobs.send(job);
    }

    fn ask<T>(&self, job: impl FnOnce(Reply<T>) -> Job) -> Option<T> {
        let (reply, answer) = mpsc::channel();
        self.send(job(reply));
        answer.recv().ok()
    }

    /// The person moved, hid or showed an app: record it.
    pub fn launcher_edited(&self) {
        self.send(Job::LauncherEdited);
    }

    /// Packs if it is time (ui.rs calls this a few seconds after a pause).
    pub fn pack(&self) {
        self.interrupt.store(false, Ordering::SeqCst);
        self.send(Job::Pack);
    }

    /// The launcher is back on screen: stop packing.
    pub fn resumed(&self) {
        self.interrupt.store(true, Ordering::SeqCst);
    }

    /// The TV's boot and uptime now, from the history thread's clock.
    pub fn now(&self) -> Option<Moment> {
        self.ask(Job::Now)
    }

    /// The launcher's files directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether a TV change is in progress.
    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    /// Whether the launcher's state was rewritten since the last call.
    pub fn take_launcher_changed(&self) -> bool {
        self.launcher_changed.swap(false, Ordering::SeqCst)
    }

    /// History's tile data, if the thread has read it since it started
    /// (after the first Settings page or change): a lock and a copy, no
    /// history I/O, so Home may call it on resume and focus changes.
    pub fn summary(&self) -> Option<Summary> {
        match self.summary.lock() {
            Ok(summary) => *summary,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    fn set_summary(&self, summary: Summary) {
        match self.summary.lock() {
            Ok(mut slot) => *slot = Some(summary),
            Err(poisoned) => *poisoned.into_inner() = Some(summary),
        }
    }

    /// The Settings page's data.
    pub fn overview(&self) -> Overview {
        self.ask(Job::Overview).unwrap_or_else(|| Overview {
            error: Some("history is off".to_owned()),
            ..Overview::default()
        })
    }

    /// The changes from now back to an entry's state.
    pub fn restore_draft(&self, id: EntryId) -> Result<Draft, String> {
        self.ask(|reply| Job::RestoreDraft(id, reply))
            .unwrap_or_else(|| Err("history is off".to_owned()))
    }

    /// Applies an approved draft.
    pub fn apply(&self, draft: Draft) -> Result<ApplyOutcome, Refused> {
        self.ask(|reply| Job::Apply(draft, reply))
            .unwrap_or_else(|| Err(off()))
    }

    /// A wrong code; returns how long approvals are locked now.
    pub fn wrong_code(&self) -> u64 {
        self.ask(Job::WrongCode).unwrap_or(0)
    }

    /// A correct code.
    pub fn correct_code(&self) {
        self.send(Job::CorrectCode);
    }

    #[cfg_attr(
        not(target_os = "android"),
        expect(dead_code, reason = "the door is the Android provider")
    )]
    /// The door's `export` read.
    pub fn export(&self, since: Option<String>) -> Result<Vec<u8>, Refused> {
        self.ask(|reply| Job::Export(since, reply))
            .unwrap_or_else(|| Err(off()))
    }

    #[cfg_attr(
        not(target_os = "android"),
        expect(dead_code, reason = "the door is the Android provider")
    )]
    /// The door's `pending` read.
    pub fn pending(&self) -> Result<String, Refused> {
        self.ask(Job::Pending).unwrap_or_else(|| Err(off()))
    }

    #[cfg_attr(
        not(target_os = "android"),
        expect(dead_code, reason = "the door is the Android provider")
    )]
    /// The door's `commit` call.
    pub fn commit(&self, kind: CommitKind, bytes: Vec<u8>) -> CommitResult {
        self.ask(|reply| Job::Commit(kind, bytes, reply))
            .unwrap_or(CommitResult {
                error: Some("HISTORY_STORAGE".to_owned()),
                head: None,
            })
    }
}

fn off() -> Refused {
    Refused {
        code: "HISTORY_STORAGE",
        message: "history is off".to_owned(),
    }
}

fn work(mut platform: Box<dyn HistoryPlatform>, jobs: &Receiver<Job>, shared: &History) {
    platform.lower_priority();
    let mut tv: Option<TvHistory> = None;
    for job in jobs {
        if tv.is_none() {
            let root = platform.root();
            let id = platform.new_id();
            let (device, clock) = platform.parts();
            // Recovery runs here, whatever started the process.
            match TvHistory::open(&root, device, clock, &|| id.clone()) {
                Ok(opened) => {
                    tv = Some(opened);
                    shared.launcher_changed.store(true, Ordering::SeqCst);
                }
                Err(error) => {
                    // No app names in the log (HISTORY.md § 1, privacy).
                    log::warn!("opening the history failed: {error}");
                    reply_failed(job, &error.to_string());
                    continue;
                }
            }
        }
        if let Some(history) = tv.as_mut() {
            run(history, job, platform.as_mut(), shared);
            shared
                .busy
                .store(history.busy().unwrap_or(true), Ordering::SeqCst);
        }
    }
}

fn run(history: &mut TvHistory, job: Job, platform: &mut dyn HistoryPlatform, shared: &History) {
    let staging = platform.root().join("staging");
    let id = platform.new_id();
    let new_id = || id.clone();
    let test_build = platform.test_build();
    let (device, clock) = platform.parts();
    // Jobs that may add an entry or change the approvals refresh History's
    // tile data before they answer, so the UI reads the new one with the
    // answer; the Settings page's data carries it already.
    match job {
        Job::LauncherEdited => {
            if let Err(error) = history.record_launcher_edit(device, clock, &new_id) {
                log::warn!("history: {error}");
            }
            refresh_summary(history, clock, shared);
        }
        Job::Pack => {
            if let Err(error) = history.pack(&shared.interrupt) {
                log::info!("history: packing stopped: {error}");
            }
            // While the launcher is away: History's tile then has its data
            // on the next resume, approvals left from before a restart
            // included, with no history I/O on Home's paths.
            refresh_summary(history, clock, shared);
        }
        Job::Overview(reply) => {
            let mut overview = overview(history, device, clock, test_build);
            let now = Moment {
                boot: clock.boot_count(),
                ms: clock.elapsed_ms(),
            };
            let slot = Slot::new(staging);
            overview.staged = slot.waiting(now);
            overview.quarantined = slot.quarantined();
            overview.themes = installed_themes(&platform.root());
            if overview.error.is_none() {
                shared.set_summary(Summary {
                    last_unix: overview.entries.first().map(|entry| entry.time_unix),
                    pending: overview.pending.len(),
                });
            }
            let _ = reply.send(overview);
        }
        Job::RestoreDraft(id, reply) => {
            let _ =
                reply.send(restore_draft(history, device, &id).map_err(|error| error.to_string()));
        }
        Job::Apply(draft, reply) => {
            let outcome = if test_build {
                Err(Refused {
                    code: "TEST_BUILD",
                    message: "approvals are off in test builds".to_owned(),
                })
            } else if let Some(theme) = &draft.theme {
                history.install(&theme.install, device, clock, &new_id)
            } else {
                history.apply(
                    &draft.changes,
                    draft.launcher.as_ref(),
                    device,
                    clock,
                    &new_id,
                )
            };
            if draft.launcher.is_some() {
                shared.launcher_changed.store(true, Ordering::SeqCst);
            }
            refresh_summary(history, clock, shared);
            let _ = reply.send(outcome);
        }
        Job::WrongCode(reply) => {
            let _ = reply.send(history.wrong_code(clock).unwrap_or(0));
        }
        Job::Now(reply) => {
            let _ = reply.send(Moment {
                boot: clock.boot_count(),
                ms: clock.elapsed_ms(),
            });
        }
        Job::CorrectCode => {
            if let Err(error) = history.correct_code() {
                log::warn!("history: {error}");
            }
        }
        Job::Export(since, reply) => {
            let _ = reply.send(history.export(since.as_deref()));
        }
        Job::Pending(reply) => {
            let list = history
                .pending(clock)
                .and_then(|list| list.to_toml())
                .map_err(Refused::from);
            // Approvals that ran out drop out of the count.
            refresh_summary(history, clock, shared);
            let _ = reply.send(list);
        }
        Job::Commit(kind, bytes, reply) => {
            let result = history.commit(kind, &bytes, device, clock, &new_id);
            refresh_summary(history, clock, shared);
            let _ = reply.send(result);
        }
    }
}

/// Reads History's tile data again: the newest entry's time and the
/// approvals waiting. A failure keeps the last one.
fn refresh_summary(history: &TvHistory, clock: &dyn TvClock, shared: &History) {
    let read = || -> Result<Summary, HistoryError> {
        Ok(Summary {
            last_unix: history.store().log(1)?.first().map(|entry| entry.time_unix),
            pending: history.pending(clock)?.approval.len(),
        })
    };
    match read() {
        Ok(summary) => shared.set_summary(summary),
        Err(error) => log::warn!("history: {error}"),
    }
}

fn reply_failed(job: Job, message: &str) {
    let refused = || Refused {
        code: "HISTORY_STORAGE",
        message: message.to_owned(),
    };
    match job {
        Job::Overview(reply) => {
            let _ = reply.send(Overview {
                error: Some(message.to_owned()),
                ..Overview::default()
            });
        }
        Job::RestoreDraft(_, reply) => {
            let _ = reply.send(Err(message.to_owned()));
        }
        Job::Apply(_, reply) => {
            let _ = reply.send(Err(refused()));
        }
        Job::WrongCode(reply) => {
            let _ = reply.send(0);
        }
        // Without a history there is no slot to check either.
        Job::Now(reply) => {
            let _ = reply.send(Moment { boot: 0, ms: 0 });
        }
        Job::Export(_, reply) => {
            let _ = reply.send(Err(refused()));
        }
        Job::Pending(reply) => {
            let _ = reply.send(Err(refused()));
        }
        Job::Commit(_, _, reply) => {
            let _ = reply.send(CommitResult {
                error: Some("HISTORY_STORAGE".to_owned()),
                head: None,
            });
        }
        Job::LauncherEdited | Job::Pack | Job::CorrectCode => {}
    }
}

fn overview(
    history: &TvHistory,
    device: &dyn TvDevice,
    clock: &dyn TvClock,
    test_build: bool,
) -> Overview {
    let read = || -> Result<Overview, HistoryError> {
        let mut settings = std::collections::BTreeMap::new();
        for key in SETTING_KEYS {
            if let Some(value) = device.setting(key)? {
                settings.insert(key.to_owned(), value);
            }
        }
        Ok(Overview {
            settings,
            launcher: device.launcher()?,
            can_write_settings: device.can_write_settings(),
            entries: entry_views(history)?,
            pending: history.pending(clock)?.approval,
            locked_ms: history.locked_ms(clock)?,
            test_build,
            error: None,
            staged: None,
            quarantined: false,
            themes: Vec::new(),
        })
    };
    read().unwrap_or_else(|error| Overview {
        error: Some(error.to_string()),
        test_build,
        ..Overview::default()
    })
}

/// The newest entries with what each changed, ready for the page.
fn entry_views(history: &TvHistory) -> Result<Vec<EntryView>, HistoryError> {
    let store = history.store();
    let entries = store.log(PAGE_ENTRIES)?;
    let newest_import = entries
        .iter()
        .position(|entry| entry.meta.author == Author::Import);
    let mut views = Vec::with_capacity(entries.len());
    let mut state = None;
    for (index, entry) in entries.iter().enumerate() {
        let current = match state.take() {
            Some(state) => state,
            None => store.state(&entry.id)?,
        };
        let parent = match &entry.parent {
            Some(parent) => store.state(parent)?,
            None => State::new(),
        };
        views.push(EntryView {
            id: entry.id.clone(),
            time_unix: entry.time_unix,
            author: entry.meta.author,
            imported: newest_import.is_some_and(|import| index > import),
            first: entry.parent.is_none(),
            // The first entry is the starting state, not a change.
            changes: if entry.parent.is_none() {
                Vec::new()
            } else {
                diff(&parent, &current)
            },
        });
        state = Some(parent);
    }
    Ok(views)
}

/// The changes from the device now to an entry's state (HISTORY.md § 4.6):
/// settings and the launcher's state as they are now, packages as the
/// computer last saw them; device facts are never restored.
fn restore_draft(
    history: &TvHistory,
    device: &dyn TvDevice,
    id: &EntryId,
) -> Result<Draft, HistoryError> {
    let store = history.store();
    let target = store.state(id)?;
    let head = store.head_state()?.unwrap_or_else(State::new);
    let mut draft = Draft::default();
    for key in SETTING_KEYS {
        let now = device.setting(key)?;
        let want = target.settings.global.get(key).cloned();
        let number = |value: &Option<String>| value.as_deref().unwrap_or("1").parse::<f64>().ok();
        if number(&now) != number(&want) {
            draft.changes.push(ApprovedChange::Setting {
                key: key.to_owned(),
                old: now,
                new: want,
            });
        }
    }
    for (name, want) in &target.packages {
        let seen = head.packages.get(name).copied();
        if seen != Some(*want) {
            draft.changes.push(ApprovedChange::Package {
                name: name.clone(),
                old: seen,
                new: *want,
            });
        }
    }
    let launcher = device.launcher()?;
    // Phones can only be removed: a phone paired since stays out of the
    // restored state, one removed since can't come back (no keys).
    let mut target = target;
    target
        .launcher
        .phones
        .retain(|id, _| launcher.phones.contains_key(id));
    if launcher != target.launcher {
        draft.launcher = Some(target.launcher);
    }
    Ok(draft)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::time::Instant;

    use rusttv_history::Launcher;

    use super::*;

    #[derive(Debug, Default)]
    struct Device {
        launcher: Launcher,
        settings: BTreeMap<String, String>,
        /// Without the grant: a setting's change waits for the computer.
        no_grant: bool,
    }

    impl TvDevice for Device {
        fn launcher(&self) -> Result<Launcher, HistoryError> {
            Ok(self.launcher.clone())
        }
        fn write_launcher(&mut self, launcher: &Launcher) -> Result<(), HistoryError> {
            self.launcher = launcher.clone();
            Ok(())
        }
        fn setting(&self, key: &str) -> Result<Option<String>, HistoryError> {
            Ok(self.settings.get(key).cloned())
        }
        fn can_write_settings(&self) -> bool {
            !self.no_grant
        }
        fn put_setting(&mut self, key: &str, value: &str) -> Result<(), HistoryError> {
            self.settings.insert(key.to_owned(), value.to_owned());
            Ok(())
        }
    }

    struct Clock(Instant);

    impl TvClock for Clock {
        fn elapsed_ms(&self) -> u64 {
            u64::try_from(self.0.elapsed().as_millis()).unwrap_or(u64::MAX)
        }
        fn boot_count(&self) -> u64 {
            1
        }
        fn now_unix(&self) -> i64 {
            1_790_000_000
        }
    }

    struct Platform {
        root: PathBuf,
        device: Device,
        clock: Clock,
        test_build: bool,
    }

    impl HistoryPlatform for Platform {
        fn root(&self) -> PathBuf {
            self.root.clone()
        }
        fn parts(&mut self) -> (&mut dyn TvDevice, &dyn TvClock) {
            (&mut self.device, &self.clock)
        }
        fn new_id(&self) -> HistoryId {
            HistoryId::parse("0f8b6a2c-5d1e-4c3b-9a7f-1e2d3c4b5a69").unwrap()
        }
        fn test_build(&self) -> bool {
            self.test_build
        }
    }

    fn start(test_build: bool) -> (History, PathBuf) {
        start_with(test_build, Device::default())
    }

    fn start_with(test_build: bool, device: Device) -> (History, PathBuf) {
        static NEXT: Mutex<u32> = Mutex::new(0);
        let mut next = NEXT.lock().unwrap();
        *next += 1;
        let root = std::env::temp_dir().join(format!(
            "rusttv-launcher-history-{}-{next}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let platform = Platform {
            root: root.clone(),
            device,
            clock: Clock(Instant::now()),
            test_build,
        };
        (History::start(Box::new(platform)), root)
    }

    /// History's tile data: nothing until the thread has read the history
    /// (never at start), then the newest entry's time and the approvals
    /// waiting, after a change, an approval and the Settings page's read.
    #[test]
    fn the_summary_follows_entries_and_approvals() {
        let (history, root) = start_with(
            false,
            Device {
                no_grant: true,
                ..Device::default()
            },
        );
        assert_eq!(history.summary(), None);
        history.launcher_edited();
        // A job with an answer runs after it: the summary is set by then.
        history.wrong_code();
        assert_eq!(
            history.summary(),
            Some(Summary {
                last_unix: Some(1_790_000_000),
                pending: 0
            })
        );
        let draft = Draft {
            changes: vec![ApprovedChange::Setting {
                key: "animator_duration_scale".into(),
                old: None,
                new: Some("0.5".into()),
            }],
            launcher: None,
            theme: None,
        };
        assert!(matches!(
            history.apply(draft),
            Ok(ApplyOutcome::Applied { pending }) if !pending.is_empty()
        ));
        assert_eq!(history.summary().map(|summary| summary.pending), Some(1));
        let overview = history.overview();
        assert_eq!(overview.pending.len(), 1);
        assert_eq!(
            history.summary(),
            Some(Summary {
                last_unix: overview.entries.first().map(|entry| entry.time_unix),
                pending: 1
            })
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A thread that panicked holding the summary's lock doesn't take it
    /// away: Home still reads and the thread still writes it.
    #[test]
    fn a_poisoned_summary_still_reads_and_writes() {
        let (history, root) = start(false);
        let summary = Summary {
            last_unix: Some(1),
            pending: 2,
        };
        history.set_summary(summary);
        let shared = history.clone();
        let _ = std::thread::spawn(move || {
            let _guard = shared.summary.lock();
            panic!("poisons the lock");
        })
        .join();
        assert!(history.summary.is_poisoned());
        assert_eq!(history.summary(), Some(summary));
        history.set_summary(Summary::default());
        assert_eq!(history.summary(), Some(Summary::default()));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn records_lists_and_restores_through_the_thread() {
        let (history, root) = start(false);
        history.launcher_edited();
        let draft = Draft {
            changes: vec![ApprovedChange::Setting {
                key: "animator_duration_scale".into(),
                old: None,
                new: Some("0.5".into()),
            }],
            launcher: None,
            theme: None,
        };
        assert!(matches!(
            history.apply(draft),
            Ok(ApplyOutcome::Applied { .. })
        ));
        let overview = history.overview();
        assert_eq!(overview.error, None);
        assert_eq!(overview.entries.len(), 2);
        assert_eq!(overview.settings["animator_duration_scale"], "0.5");
        let first = overview.entries[1].id.clone();
        let back = history.restore_draft(first).unwrap();
        assert_eq!(back.changes.len(), 1);
        assert!(!history.busy());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn test_builds_cannot_approve() {
        let (history, root) = start(true);
        let draft = Draft {
            changes: Vec::new(),
            launcher: Some(Launcher::default()),
            theme: None,
        };
        assert_eq!(history.apply(draft).unwrap_err().code, "TEST_BUILD");
        assert!(history.overview().test_build);
        let _ = std::fs::remove_dir_all(root);
    }
}

/// The history on a computer (the desktop dev mode): the real order file,
/// settings kept in memory, a monotonic clock.
#[cfg(not(target_os = "android"))]
pub(crate) mod desktop {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    use rusttv_history::tv::{TvClock, TvDevice};
    use rusttv_history::{HistoryError, HistoryId, Launcher};

    use super::HistoryPlatform;
    use crate::order_file;

    struct Device {
        dir: PathBuf,
        settings: BTreeMap<String, String>,
        /// Whether the launcher may write settings itself.
        grant: bool,
    }

    impl TvDevice for Device {
        fn launcher(&self) -> Result<Launcher, HistoryError> {
            Ok(order_file::launcher_state(&self.dir))
        }
        fn write_launcher(&mut self, launcher: &Launcher) -> Result<(), HistoryError> {
            order_file::write_launcher_state(&self.dir, launcher)
                .map_err(|error| HistoryError::Storage(error.to_string()))
        }
        fn setting(&self, key: &str) -> Result<Option<String>, HistoryError> {
            Ok(self.settings.get(key).cloned())
        }
        fn can_write_settings(&self) -> bool {
            self.grant
        }
        fn put_setting(&mut self, key: &str, value: &str) -> Result<(), HistoryError> {
            self.settings.insert(key.to_owned(), value.to_owned());
            Ok(())
        }
    }

    struct Clock(Instant);

    impl TvClock for Clock {
        fn elapsed_ms(&self) -> u64 {
            u64::try_from(self.0.elapsed().as_millis()).unwrap_or(u64::MAX)
        }
        fn boot_count(&self) -> u64 {
            1
        }
        fn now_unix(&self) -> i64 {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| {
                    i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
                })
        }
    }

    struct Platform {
        device: Device,
        clock: Clock,
    }

    impl HistoryPlatform for Platform {
        fn root(&self) -> PathBuf {
            self.device.dir.clone()
        }
        fn parts(&mut self) -> (&mut dyn TvDevice, &dyn TvClock) {
            (&mut self.device, &self.clock)
        }
        fn new_id(&self) -> HistoryId {
            use std::hash::{BuildHasher, Hasher};
            // Dev mode only: the hasher's random keys are enough here.
            let mut bytes = [0; 16];
            for (index, chunk) in bytes.chunks_mut(8).enumerate() {
                let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
                hasher.write_usize(index);
                chunk.copy_from_slice(&hasher.finish().to_le_bytes());
            }
            HistoryId::from_random(bytes)
        }
        fn test_build(&self) -> bool {
            false
        }
    }

    /// Starts the process's history thread over `dir` (where the order file
    /// is); without `grant` a settings change waits for the computer.
    pub(crate) fn start(dir: PathBuf, grant: bool) {
        super::History::global(|| {
            Box::new(Platform {
                device: Device {
                    dir,
                    settings: BTreeMap::new(),
                    grant,
                },
                clock: Clock(Instant::now()),
            })
        });
    }
}

#[cfg(test)]
mod containment {
    /// Rust reaches system settings only through `SecureSettings` (the one
    /// JNI call by index in android/history.rs); no other code names the
    /// settings provider or its classes (HISTORY.md § 7).
    #[test]
    fn no_rust_code_writes_system_settings() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let this_file = src.join("history.rs");
        let mut files = vec![src];
        let mut offenders = Vec::new();
        while let Some(path) = files.pop() {
            if path.is_dir() {
                files.extend(
                    std::fs::read_dir(&path)
                        .unwrap()
                        .map(|entry| entry.unwrap().path()),
                );
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for needle in [
                "android/provider/Settings",
                "content://settings",
                "putString",
                "Settings$",
            ] {
                // This test names them itself.
                if text.contains(needle) && path != this_file {
                    offenders.push(format!("{}: {needle}", path.display()));
                }
            }
        }
        assert!(offenders.is_empty(), "{offenders:?}");
    }
}

fn installed_themes(root: &Path) -> Vec<crate::settings::InstalledTheme> {
    let store = rusttv_history::packages::Store::new(root);
    let Ok(index) = store.index() else {
        return Vec::new();
    };
    let pkg_dir = root.join("packages");
    let mut themes: Vec<crate::settings::InstalledTheme> = index
        .installed
        .into_iter()
        .map(|pkg| {
            let zip_path = pkg_dir.join(format!("{}.zip", pkg.sha256));
            let (name, is_code) =
                read_theme_meta(&zip_path).unwrap_or_else(|| (pkg.id.clone(), false));
            crate::settings::InstalledTheme {
                id: pkg.id,
                version: pkg.version,
                name,
                is_code,
            }
        })
        .collect();
    themes.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.id.cmp(&b.id))
    });
    themes
}

fn read_theme_meta(zip_path: &Path) -> Option<(String, bool)> {
    let bytes = std::fs::read(zip_path).ok()?;
    let launcher = rusttv_panels::Version::parse(env!("CARGO_PKG_VERSION")).ok()?;
    let caps = rusttv_panels::Capabilities::new(launcher, Vec::<String>::new());
    let contents = rusttv_panels::read_package(&bytes, &caps).ok()?;
    let meta = &contents.package.meta;
    let is_code = meta.runtime == rusttv_panels::Runtime::Code;
    let name = meta
        .name
        .get(&meta.default_language)
        .map(|name| name.as_str().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| meta.id.as_str().to_owned());
    Some((name, is_code))
}
