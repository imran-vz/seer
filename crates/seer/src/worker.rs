//! The re-encode worker process: Seer's own executable, started with
//! [`FLAG`], works through the re-encode queue with no window, so a
//! re-encode goes on after the app quits (`seer_core::worker`). Being the
//! app's own executable, it has the app's access to files and disks.
//!
//! In the app bundle it is also a launch agent, registered with the system
//! the first time a re-encode starts (`agent`). The system then starts it
//! at login, whenever a disk is mounted, and again if it crashed, and it
//! carries on with a run that was cut short; the app starts it through
//! the system too. Without the agent (`cargo run`, an ad-hoc signed bundle,
//! or the person turned Seer off in Login Items) the app starts it as a
//! process of its own.
//!
//! [`start`] begins one. Where the queue, the working folder and the
//! worker lock are is said here, for both.

use crate::platform;
use seer_core::queue::{self, Queue, Workplace};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// The argument that makes Seer's executable the worker.
pub const FLAG: &str = "--reencode-worker";

/// How long the app waits for the system to start the worker before it
/// starts one itself. The system starts a job no sooner than 10 seconds
/// after it last began, so this is longer.
const KICK_WAIT: Duration = Duration::from_secs(15);

/// The re-encode queue's database.
pub fn queue_file() -> Option<PathBuf> {
    crate::state::data_file("queue.sqlite")
}

/// The lock a running worker holds.
pub fn lock_file() -> PathBuf {
    crate::state::data_file("worker.lock").unwrap_or_default()
}

/// The rewrite turn: held by the app while it rewrites files in place,
/// and by the worker for each run, so that the two never rewrite at once.
pub fn turn_file() -> PathBuf {
    crate::state::data_file("rewrite.lock").unwrap_or_default()
}

/// Where re-encodes write their new files.
pub fn workplace() -> Workplace {
    Workplace {
        folder: crate::state::data_file("Re-encoding").unwrap_or_default(),
        reserve: queue::RESERVE,
    }
}

/// Asks for a worker to work through whatever the queue holds, and starts
/// one: through the system when Seer's launch agent can be used, and as a
/// process of its own otherwise. A worker already running takes up the
/// ask when its run ends. Blocks until a worker has the ask, up to
/// [`KICK_WAIT`]. Gives the ask's number.
pub fn start(queue: &Queue) -> std::io::Result<i64> {
    let ask = queue.ask_for_worker().map_err(std::io::Error::other)?;
    if let Some(agent) = agent::ready(true) {
        // Taken up, or a worker is in a run and takes it up after. The
        // lock alone may be held by Seer itself, putting the queue right.
        let had = || {
            let going = || {
                queue
                    .latest_run()
                    .ok()
                    .flatten()
                    .is_some_and(|run| run.ended.is_none())
            };
            queue.taken(ask).unwrap_or(false)
                || (seer_core::worker::running(&lock_file()) && going())
        };
        let began = Instant::now();
        let mut kick: Option<std::process::Child> = None;
        while began.elapsed() < KICK_WAIT && !had() {
            // Asked again whenever the last asking is answered: a worker
            // that is ending lets an ask go by.
            let answered = match &mut kick {
                Some(child) => child.try_wait().ok().flatten().is_some(),
                None => true,
            };
            if answered {
                match agent.kick() {
                    Ok(child) => kick = Some(child),
                    Err(e) => {
                        log::warn!("re-encode worker: {e}");
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if let Some(mut child) = kick {
            child.kill().ok();
            child.wait().ok();
        }
        if had() {
            return Ok(ask);
        }
        log::warn!("re-encode worker: the system didn't start it; starting it directly");
    }
    let exe = std::env::current_exe()?;
    let pid = seer_core::worker::spawn(&exe, &[FLAG])?;
    log::info!("re-encode worker {pid} started");
    Ok(ask)
}

/// Registers again the launch agent an earlier build of Seer registered,
/// which the system no longer starts, once no worker is running. Does
/// nothing once that has been seen to.
pub fn refresh_agent() {
    agent::refresh();
}

/// The worker process: works through the queue for as long as it was
/// asked to, or has a run cut short to carry on with, then ends. Gives the
/// process's exit status: 0 unless it crashed, so that the system starts
/// it again only then.
pub fn main() -> i32 {
    let signalled = seer_core::worker::stop_on_signals();
    agent::started_by_system();
    let Some(file) = queue_file() else {
        log::error!("re-encode worker: there is no place for the queue");
        return 0;
    };
    let queue = match Queue::open(&file) {
        Ok(queue) => queue,
        Err(e) => {
            log::error!("re-encode worker: {e:#}");
            return 0;
        }
    };
    // The Mac stays awake while there is work in hand.
    let mut awake = None;
    let served = seer_core::worker::serve(
        &queue,
        &workplace(),
        &lock_file(),
        &turn_file(),
        signalled,
        seer_core::worker::EVERY,
        || {
            crate::logging::started("Re-encode worker");
            awake = Some(platform::keep_awake("Re-encoding videos"));
        },
    );
    drop(awake);
    if let Err(e) = served {
        log::error!("re-encode worker: {e:#}");
    }
    0
}

/// Seer's launch agent: `Contents/Library/LaunchAgents/<label>.plist` in
/// the app bundle, which runs the bundle's executable as the worker.
#[cfg(target_os = "macos")]
mod agent {
    use objc2_foundation::NSString;
    use objc2_service_management::{SMAppService, SMAppServiceStatus};
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// Held while the agent is looked at and registered, so that two
    /// threads don't register it over each other: how many times this
    /// session it has been registered, and when last.
    static REGISTERING: Mutex<(u32, Option<Instant>)> = Mutex::new((0, None));

    /// How long after a registration the system didn't start it is tried
    /// again, and how many times a session.
    const RETRY_EVERY: Duration = Duration::from_secs(120);
    const TRIES: u32 = 3;

    /// Whether Seer is signed by a team (an Apple Development or Developer
    /// ID certificate). The system holds a launch agent to the signature of
    /// the app that registered it: by team and identifier when there is a
    /// team, and otherwise (an ad-hoc signature) by that one build's hash.
    /// Once an ad-hoc build is replaced, the system kills the agent each
    /// time it starts it ("Launch Constraint Violation") and, as the agent
    /// is started again after a crash, every 10 seconds, each time with a
    /// crash report, until Seer registers it again; and registering again
    /// doesn't always take. So only a team-signed Seer uses the agent.
    fn team_signed() -> bool {
        use security_framework::os::macos::code_signing::{Flags, SecCode, SecRequirement};
        static SIGNED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *SIGNED.get_or_init(|| {
            let requirement = "anchor apple generic and certificate leaf[subject.OU] exists";
            let signed = requirement
                .parse::<SecRequirement>()
                .and_then(|requirement| {
                    SecCode::for_self(Flags::NONE)?.check_validity(Flags::NONE, &requirement)
                })
                .is_ok();
            if !signed {
                log::info!("re-encode worker: Seer isn't team-signed; not using the launch agent");
            }
            signed
        })
    }

    /// Whether the agent has been seen to be as this build needs (or there
    /// is none to see to) since Seer started.
    static SETTLED: AtomicBool = AtomicBool::new(false);

    /// [`ready`] without registering an agent that isn't, until it has
    /// been seen to.
    pub fn refresh() {
        if !SETTLED.load(Ordering::Relaxed) {
            ready(false);
        }
    }

    pub struct Agent {
        label: String,
    }

    impl Agent {
        /// Asks the system to start the worker if it isn't running: as
        /// soon as it may, which is up to 10 seconds after it last began.
        /// The asking ends once it has.
        pub fn kick(&self) -> std::io::Result<Child> {
            // SAFETY: `getuid` has no preconditions.
            let user = unsafe { libc::getuid() };
            Command::new("/bin/launchctl")
                .args(["kickstart", &format!("gui/{user}/{}", self.label)])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        }
    }

    /// How long the app waits for the system to let go of the agent it has
    /// just unregistered.
    const UNLOAD_WAIT: Duration = Duration::from_secs(5);

    /// Whether the system has the agent `label` as a job.
    fn loaded(label: &str) -> bool {
        // SAFETY: `getuid` has no preconditions.
        let user = unsafe { libc::getuid() };
        Command::new("/bin/launchctl")
            .args(["print", &format!("gui/{user}/{label}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// The agent's property list in the running app's bundle, if it runs
    /// from one that has it.
    fn plist() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
        // …/Seer.app/Contents/MacOS/seer
        let contents = exe.parent()?.parent()?;
        std::fs::read_dir(contents.join("Library/LaunchAgents"))
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.to_string_lossy().ends_with(".worker.plist"))
    }

    /// What says which build of Seer registered the agent: the executable's
    /// path, size and modification time. Another build has a signature the
    /// system's registration no longer matches, and the system won't start
    /// it.
    fn build() -> Option<String> {
        let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
        let meta = std::fs::metadata(&exe).ok()?;
        let modified = meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        Some(format!(
            "{} {} {}",
            exe.display(),
            meta.len(),
            modified.as_nanos()
        ))
    }

    /// Where the build the system last started as the agent is written
    /// down.
    fn registered_file() -> Option<PathBuf> {
        crate::state::data_file("worker-agent")
    }

    /// How long the app waits for the system to start the agent it has
    /// just registered.
    const CONFIRM_WAIT: Duration = Duration::from_secs(3);

    /// Notes, as a worker, that the system started this build as the
    /// agent: so it will again.
    pub fn started_by_system() {
        let by_system =
            std::env::var("XPC_SERVICE_NAME").is_ok_and(|name| name.ends_with(".worker"));
        if let (true, Some(build), Some(file)) = (by_system, build(), registered_file()) {
            std::fs::write(file, build).ok();
        }
    }

    /// Whether the system has started this build as the agent.
    fn confirmed(build: &str) -> bool {
        registered_file()
            .and_then(|file| std::fs::read_to_string(file).ok())
            .is_some_and(|by| by == build)
    }

    /// The agent, when the system will start it: it has started this build
    /// of Seer as the agent, and Seer is allowed to run in the background.
    /// One not yet registered is registered when `register` is set. One
    /// the system hasn't started as this build (registered by another
    /// build, or not started when registered) is registered again, every
    /// [`RETRY_EVERY`] at most and [`TRIES`] times a session, and not
    /// while a worker is running (that would stop it); [`refresh`] sees to
    /// it meanwhile. Registering is
    /// confirmed by the system starting the agent, which it does at once;
    /// one it doesn't start is taken away again, so that the system doesn't
    /// go on trying to. A Seer that isn't [`team_signed`] has none, and
    /// takes away one an earlier build registered. Blocks meanwhile.
    pub fn ready(register: bool) -> Option<Agent> {
        let mut tries = REGISTERING.lock().unwrap_or_else(|e| e.into_inner());
        let Some(plist) = plist() else {
            SETTLED.store(true, Ordering::Relaxed);
            return None;
        };
        let name = plist.file_name()?.to_string_lossy().into_owned();
        let label = name.strip_suffix(".plist")?.to_owned();
        let build = build()?;
        // SAFETY: SMAppService may be used from any thread.
        let service =
            unsafe { SMAppService::agentServiceWithPlistName(&NSString::from_str(&name)) };
        let status = unsafe { service.status() };
        if !team_signed() {
            if status == SMAppServiceStatus::NotRegistered {
                SETTLED.store(true, Ordering::Relaxed);
                return None;
            }
            // Taken away once no worker is running: that would stop it.
            let Ok(Some(_lock)) = seer_core::worker::Lock::take(&crate::worker::lock_file()) else {
                return None;
            };
            SETTLED.store(true, Ordering::Relaxed);
            log::info!(
                "re-encode worker: taking away the launch agent an earlier build registered"
            );
            if let Err(e) = unsafe { service.unregisterAndReturnError() } {
                log::warn!("re-encode worker: unregistering the launch agent: {e}");
            }
            return None;
        }
        // Held while it is registered again: that stops the agent's
        // worker, so none may begin a run meanwhile.
        let mut _lock = None;
        // Each registration the system doesn't start costs a crash report,
        // so there are a few a session, well apart.
        let spent = tries.0 >= TRIES;
        let waited = tries.1.is_none_or(|at| at.elapsed() >= RETRY_EVERY);
        match status {
            SMAppServiceStatus::Enabled if confirmed(&build) => {
                SETTLED.store(true, Ordering::Relaxed);
                return Some(Agent { label });
            }
            SMAppServiceStatus::RequiresApproval => {
                SETTLED.store(true, Ordering::Relaxed);
                log::info!("re-encode worker: Seer is off in Login Items; not using the agent");
                return None;
            }
            _ if spent => {
                SETTLED.store(true, Ordering::Relaxed);
                return None;
            }
            _ if !waited => return None,
            SMAppServiceStatus::Enabled => {
                match seer_core::worker::Lock::take(&crate::worker::lock_file()) {
                    Ok(Some(lock)) => _lock = Some(lock),
                    // A worker is running: seen to once it has ended.
                    _ => return None,
                }
                log::info!("re-encode worker: registering the launch agent for this build");
                if let Err(e) = unsafe { service.unregisterAndReturnError() } {
                    log::warn!("re-encode worker: unregistering the launch agent: {e}");
                }
                // Registered again while the system still has the old job,
                // the agent stays held to the build before.
                let began = Instant::now();
                while loaded(&label) && began.elapsed() < UNLOAD_WAIT {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            _ if !register => {
                SETTLED.store(true, Ordering::Relaxed);
                return None;
            }
            _ => {}
        }
        *tries = (tries.0 + 1, Some(Instant::now()));
        if let Err(e) = unsafe { service.registerAndReturnError() } {
            log::warn!("re-encode worker: registering the launch agent: {e}");
            return None;
        }
        if unsafe { service.status() } != SMAppServiceStatus::Enabled {
            SETTLED.store(true, Ordering::Relaxed);
            log::info!("re-encode worker: launch agent {label} registered, not allowed to run");
            return None;
        }
        let began = Instant::now();
        while began.elapsed() < CONFIRM_WAIT {
            if confirmed(&build) {
                SETTLED.store(true, Ordering::Relaxed);
                log::info!("re-encode worker: launch agent {label} registered");
                return Some(Agent { label });
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        log::warn!(
            "re-encode worker: the system didn't start launch agent {label}; Seer starts the worker itself for now"
        );
        // Left registered, it would be started again and again; unless the
        // system started it after all and it is running, which unregistering
        // would stop.
        let idle = _lock.is_some()
            || seer_core::worker::Lock::take(&crate::worker::lock_file())
                .is_ok_and(|l| l.is_some());
        if idle && let Err(e) = unsafe { service.unregisterAndReturnError() } {
            log::warn!("re-encode worker: unregistering the launch agent: {e}");
        }
        None
    }
}

#[cfg(not(target_os = "macos"))]
mod agent {
    pub struct Agent;

    impl Agent {
        pub fn kick(&self) -> std::io::Result<std::process::Child> {
            Err(std::io::ErrorKind::Unsupported.into())
        }
    }

    pub fn ready(_register: bool) -> Option<Agent> {
        None
    }

    pub fn refresh() {}

    pub fn started_by_system() {}
}
