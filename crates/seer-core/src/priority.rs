//! Running long work so that it gives way to everything else on the
//! computer: a re-encode uses every core for hours, and the person is
//! still using the machine.
//!
//! macOS gives a thread's priority to no thread it starts, and FFmpeg and
//! its encoders start their own, mostly without names. So the work runs on
//! a thread of its own ([`run_low`]), which is lowered, and each step that
//! starts threads (opening a decoder or an encoder, resizing the first
//! frame) is run through [`starting`], which lowers the threads that
//! appeared in the process while the step ran. A thread some other part
//! of the process happened to start in those few milliseconds is lowered
//! with them; it still runs, only after its neighbours.
//!
//! Elsewhere both do nothing but run the work.

/// Runs `work` on a thread of its own at low priority and returns what it
/// returned. The thread ends with the work, so nothing is left lowered.
pub fn run_low<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        let spawned = std::thread::Builder::new()
            .name("seer:encode".into())
            .spawn_scoped(scope, || {
                imp::lower_self();
                work()
            });
        match spawned.map(|thread| thread.join()) {
            Ok(Ok(value)) => value,
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            // The thread was never started, so the work was never moved:
            // unreachable in practice, and there is no work left to run.
            Err(error) => panic!("could not start a thread: {error}"),
        }
    })
}

/// Runs `step`, which starts threads, and returns what it returned. When
/// the calling thread is a lowered one, the threads started meanwhile are
/// lowered too; otherwise nothing is changed.
pub fn starting<T>(step: impl FnOnce() -> T) -> T {
    if !imp::is_low() {
        return step();
    }
    let before = imp::threads();
    let value = step();
    imp::lower_new(&before);
    value
}

#[cfg(target_os = "macos")]
mod imp {
    use std::collections::HashSet;

    /// Where a lowered thread runs among the scheduler's priorities: the
    /// level of the system's own "utility" work, below every thread left
    /// at the default (31), above background work that is held to the
    /// efficiency cores.
    const LOW: libc::c_int = 20;

    unsafe extern "C" {
        static mach_task_self_: libc::mach_port_t;
        fn task_threads(
            task: libc::mach_port_t,
            threads: *mut *mut libc::mach_port_t,
            count: *mut u32,
        ) -> libc::c_int;
        fn mach_port_deallocate(task: libc::mach_port_t, name: libc::mach_port_t) -> libc::c_int;
        fn vm_deallocate(task: libc::mach_port_t, address: usize, size: usize) -> libc::c_int;
    }

    pub fn priority(thread: libc::pthread_t) -> Option<libc::c_int> {
        // SAFETY: reads the scheduling parameters of a thread of this
        // process; a thread that has ended is refused without harm.
        unsafe {
            let mut policy = 0;
            let mut param: libc::sched_param = std::mem::zeroed();
            (libc::pthread_getschedparam(thread, &mut policy, &mut param) == 0)
                .then_some(param.sched_priority)
        }
    }

    fn lower(thread: libc::pthread_t) {
        // SAFETY: as in `priority`; only the priority is written.
        unsafe {
            let mut policy = 0;
            let mut param: libc::sched_param = std::mem::zeroed();
            if libc::pthread_getschedparam(thread, &mut policy, &mut param) == 0
                && param.sched_priority > LOW
            {
                param.sched_priority = LOW;
                libc::pthread_setschedparam(thread, policy, &param);
            }
        }
    }

    fn this() -> libc::pthread_t {
        // SAFETY: always valid for the calling thread.
        unsafe { libc::pthread_self() }
    }

    pub fn lower_self() {
        lower(this());
    }

    pub fn is_low() -> bool {
        priority(this()).is_some_and(|priority| priority <= LOW)
    }

    /// Every thread of this process, with the number the system knows it
    /// by, which no later thread is given.
    fn each_thread(mut visit: impl FnMut(u64, libc::pthread_t)) {
        // SAFETY: `task_threads` hands back an array of thread ports that
        // is ours to free, each port a reference that is ours to drop. A
        // thread that ends meanwhile leaves a dead port, which the calls
        // below refuse without harm.
        unsafe {
            let task = mach_task_self_;
            let mut ports: *mut libc::mach_port_t = std::ptr::null_mut();
            let mut count = 0u32;
            if task_threads(task, &mut ports, &mut count) != 0 || ports.is_null() {
                return;
            }
            for &port in std::slice::from_raw_parts(ports, count as usize) {
                let thread = libc::pthread_from_mach_thread_np(port);
                let mut id = 0u64;
                if thread != 0 && libc::pthread_threadid_np(thread, &mut id) == 0 {
                    visit(id, thread);
                }
                mach_port_deallocate(task, port);
            }
            vm_deallocate(
                task,
                ports as usize,
                count as usize * std::mem::size_of::<libc::mach_port_t>(),
            );
        }
    }

    pub fn threads() -> HashSet<u64> {
        let mut ids = HashSet::new();
        each_thread(|id, _| {
            ids.insert(id);
        });
        ids
    }

    /// Lowers every thread that is not among `before`.
    pub fn lower_new(before: &HashSet<u64>) {
        each_thread(|id, thread| {
            if !before.contains(&id) {
                lower(thread);
            }
        });
    }

    #[cfg(test)]
    pub fn priority_of_self() -> libc::c_int {
        priority(this()).unwrap_or(0)
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub fn lower_self() {}

    pub fn is_low() -> bool {
        false
    }

    pub fn threads() {}

    pub fn lower_new(_: &()) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_runs_and_its_value_comes_back() {
        assert_eq!(run_low(|| 6 * 7), 42);
        assert_eq!(starting(|| 6 * 7), 42);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_work_is_lowered_and_the_caller_is_not() {
        let before = imp::priority_of_self();
        let during = run_low(imp::priority_of_self);
        assert!(during < before, "{during} is not below {before}");
        assert_eq!(imp::priority_of_self(), before);
    }

    /// Starts a thread that reports its priority once told to.
    #[cfg(target_os = "macos")]
    fn worker() -> (
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<libc::c_int>,
    ) {
        let (ready, wait) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            ready.send(()).ok();
            held.recv().ok();
            imp::priority_of_self()
        });
        wait.recv().unwrap();
        (release, thread)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn threads_the_lowered_work_starts_are_lowered() {
        let normal = imp::priority_of_self();
        // One that was there before is left alone.
        let (release_old, old) = worker();
        let (release_new, new) = run_low(|| starting(worker));
        release_old.send(()).unwrap();
        release_new.send(()).unwrap();
        assert_eq!(old.join().unwrap(), normal);
        assert!(new.join().unwrap() < normal);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn nothing_is_lowered_for_work_at_normal_priority() {
        let (release, thread) = starting(worker);
        release.send(()).unwrap();
        assert_eq!(thread.join().unwrap(), imp::priority_of_self());
    }
}
