//! The compile worker: a thread that owns a Cranelift module and turns regions into finished
//! functions, so that the emulation thread never generates code (see `docs/jit.md`, *Asynchronous
//! compilation*).
//!
//! A job carries a [`Region`] (plain data: the steps and keys read from guest memory on the
//! emulation thread) and gets back the function's address, its profile counters and the region
//! itself. The module lives on the worker thread only, so it never has to be `Send`. Code is
//! never called from the worker. The emulation thread installs a result after checking that the
//! guest bytes it was compiled from are still there (see `Jit::accept`).

use std::cell::Cell;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cranelift_jit::JITModule;
use cranelift_module::{FuncId, Module};

use crate::code_cache::{Record, SavedEntry, WriterMsg};
use crate::codegen;
use crate::region::Region;
use crate::saved::{self, SavedCode};

/// A finished function, as the worker hands it back.
pub(crate) struct Built {
    /// Address of the function (a `runtime::BlockFn`). Valid while the module that defined it lives.
    pub func: usize,
    /// Profile counters (empty unless profiling).
    pub counters: Box<[Cell<u64>]>,
    /// Kind of each counter.
    pub kinds: Vec<u8>,
    /// Nanoseconds spent generating and finalizing the code.
    pub nanos: u64,
}

/// Generate, define and finalize one function in `module`. The synchronous path and the worker
/// both compile through this, so their code is the same. `block_timing` is the cache's timing mode
/// (see `Jit::set_block_timing`). With `keep`, the code is also returned as saved code (see
/// [`saved::to_saved`]); `None` when it has a relocation the saved form cannot hold.
#[allow(
    clippy::too_many_arguments,
    reason = "the region, the chain threshold, the timing, the counters and the keep flag"
)]
pub(crate) fn build(
    module: &mut JITModule,
    helper: FuncId,
    name: &str,
    region: &Region,
    hot: Option<u64>,
    profile: bool,
    block_timing: bool,
    keep: bool,
) -> Result<(Built, Option<SavedCode>), String> {
    let started = Instant::now();
    let code = codegen::compile_region_code(module, helper, name, region, hot, profile, block_timing)?;
    let saved = if keep { saved::to_saved(&code, helper) } else { None };
    module.define_function_bytes(code.func, code.alignment, &code.bytes, &code.relocs).map_err(|e| e.to_string())?;
    module.finalize_definitions().map_err(|e| e.to_string())?;
    let func = module.get_finalized_function(code.func) as usize;
    let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    Ok((Built { func, counters: code.counters, kinds: code.kinds, nanos }, saved))
}

/// A request for the worker.
pub(crate) struct Job {
    /// Request id, unique over the life of the cache (see `Jit::pending`).
    pub id: u64,
    /// The block to compile (one unit).
    pub region: Region,
    /// Where the code comes from.
    pub source: Source,
}

/// Where a job's code comes from.
pub(crate) enum Source {
    /// Compile the region. With `save`, the code is also sent to the code cache's writer.
    Compile {
        /// Chain-attempt threshold before hot blocks leave for region promotion (`None` disables).
        hot: Option<u64>,
        /// Whether to add profile counters.
        profile: bool,
        /// The timing mode to generate code for (see `Jit::set_block_timing`).
        block_timing: bool,
        /// The code cache's sink, when the compiled code is to be saved.
        save: Option<SyncSender<WriterMsg>>,
    },
    /// Define the code saved in the cache, without compiling it.
    Saved(SavedEntry),
}

/// A finished request: the region comes back with the result.
pub(crate) struct Done {
    /// The request id.
    pub id: u64,
    /// The region that was compiled.
    pub region: Region,
    /// The code, or why it could not be made.
    pub result: Result<Built, String>,
    /// The code came from the code cache.
    pub from_cache: bool,
    /// The compiled code was handed to the cache's writer.
    pub saved: bool,
    /// The compiled code could not be handed to the writer: its queue was full.
    pub dropped: bool,
}

enum Msg {
    Job(Job),
    /// The cache was flushed: start a new module (dropping the old code).
    Reset,
}

/// Handle to the compile threads. Each thread owns its own module; jobs are dealt to them in turn.
/// Dropping the handle stops the threads after the jobs in progress.
pub(crate) struct Worker {
    jobs: Vec<Sender<Msg>>,
    rx: Receiver<Done>,
    cancel: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
    next: usize,
    /// How many of the threads take new requests (the first `active`).
    active: usize,
}

impl Worker {
    /// Start `threads` compile threads, each with its own module. Fails if Cranelift cannot target
    /// this host.
    pub(crate) fn spawn(threads: usize) -> Result<Self, String> {
        // Check on this thread that a module can be made, so the error reaches the caller.
        let probe = codegen::new_module()?;
        drop(probe);
        let (done_tx, rx) = channel::<Done>();
        let cancel = Arc::new(AtomicBool::new(false));
        // Built up in place, so a thread that cannot be started drops the handle, and the threads
        // already started are stopped and joined rather than left running.
        let mut worker = Self { jobs: Vec::new(), rx, cancel, handles: Vec::new(), next: 0, active: 1 };
        for i in 0..threads.max(1) {
            let (tx, job_rx) = channel::<Msg>();
            let done = done_tx.clone();
            let stop = Arc::clone(&worker.cancel);
            let handle = std::thread::Builder::new()
                .name(format!("sh4-jit-compile-{i}"))
                .spawn(move || {
                    background_qos();
                    serve(&job_rx, &done, &stop);
                })
                .map_err(|e| e.to_string())?;
            worker.jobs.push(tx);
            worker.handles.push(handle);
        }
        worker.active = worker.jobs.len();
        Ok(worker)
    }

    /// Deal new requests to the first `n` threads (at least one, at most all). The others keep
    /// running and keep the code they compiled: their modules own it, so they are not dropped.
    pub(crate) fn set_active(&mut self, n: usize) {
        if self.jobs.is_empty() {
            return;
        }
        self.active = n.clamp(1, self.jobs.len());
    }

    /// Queue a request on the next active thread.
    pub(crate) fn submit(&mut self, job: Job) {
        if self.jobs.is_empty() {
            return;
        }
        let i = self.next % self.active;
        self.next = self.next.wrapping_add(1);
        let _ = self.jobs[i].send(Msg::Job(job));
    }

    /// Start a new module on every thread (after a flush), including the idle ones.
    pub(crate) fn reset(&self) {
        for tx in &self.jobs {
            let _ = tx.send(Msg::Reset);
        }
    }

    /// The next finished request, if one is ready. Never blocks.
    pub(crate) fn try_recv(&self) -> Option<Done> {
        self.rx.try_recv().ok()
    }

    /// Block until the next finished request arrives.
    pub(crate) fn recv_blocking(&self) -> Option<Done> {
        self.rx.recv().ok()
    }

    /// Wait up to `d` for the next finished request.
    pub(crate) fn recv_timeout(&self, d: Duration) -> Option<Done> {
        self.rx.recv_timeout(d).ok()
    }
}

impl Drop for Worker {
    /// Stops the threads: jobs still queued are dropped, the ones in progress finish, then the
    /// threads join.
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.jobs.clear();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

/// A thread's body: serve jobs until the handle is dropped.
///
/// Ready messages are drained into three local priority lanes so cache installs (`Saved`) and
/// single-block compiles (currently running interpreted on the emulation thread) always run ahead
/// of speculative multi-block region promotions. `Msg::Reset` replaces the module immediately;
/// pre-reset jobs still return `Done` so `Jit::in_flight` stays exact and `Jit::accept` discards
/// their stale request ids.
fn serve(jobs: &Receiver<Msg>, done: &Sender<Done>, stop: &AtomicBool) {
    let mut module = codegen::new_module().ok();
    let mut seq = 0u64;
    let mut saved_q: VecDeque<Job> = VecDeque::new();
    let mut block_q: VecDeque<Job> = VecDeque::new();
    let mut region_q: VecDeque<Job> = VecDeque::new();
    let mut disconnected = false;
    let push_msg = |msg: Msg,
                    module: &mut Option<(JITModule, FuncId)>,
                    saved_q: &mut VecDeque<Job>,
                    block_q: &mut VecDeque<Job>,
                    region_q: &mut VecDeque<Job>| {
        match msg {
            Msg::Reset => {
                *module = codegen::new_module().ok();
            }
            Msg::Job(job) => {
                if matches!(job.source, Source::Saved(_)) {
                    saved_q.push_back(job);
                } else if job.region.units.len() > 1 {
                    region_q.push_back(job);
                } else {
                    block_q.push_back(job);
                }
            }
        }
    };
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if saved_q.is_empty() && block_q.is_empty() && region_q.is_empty() {
            if disconnected {
                break;
            }
            match jobs.recv() {
                Ok(msg) => push_msg(msg, &mut module, &mut saved_q, &mut block_q, &mut region_q),
                Err(_) => break,
            }
        }
        loop {
            match jobs.try_recv() {
                Ok(msg) => push_msg(msg, &mut module, &mut saved_q, &mut block_q, &mut region_q),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        let Some(job) = saved_q.pop_front().or_else(|| block_q.pop_front()).or_else(|| region_q.pop_front()) else {
            continue;
        };
        let Job { id, region, source } = job;
        let from_cache = matches!(source, Source::Saved(_));
        let (result, saved, dropped) = match module.as_mut() {
            Some((m, helper)) => {
                seq += 1;
                let name = format!("sh4_async_{seq}");
                let helper = *helper;
                // A panic in code generation must not take the thread down: the request
                // fails and its block stays interpreted.
                match catch_unwind(AssertUnwindSafe(|| make(m, helper, &name, &region, source))) {
                    Ok(made) => made,
                    Err(_) => (Err("code generation panicked".to_string()), false, false),
                }
            }
            None => (Err("no code generator on the compile thread".to_string()), false, false),
        };
        if done.send(Done { id, region, result, from_cache, saved, dropped }).is_err() {
            break;
        }
    }
}

/// Make the function of one job in `m`: defined from the cache's saved code, or compiled from the
/// region (and handed to the cache's writer when it is to be saved). Returns the result, whether the
/// code was saved, and whether it was dropped because the writer's queue was full.
fn make(
    m: &mut JITModule,
    helper: FuncId,
    name: &str,
    region: &Region,
    source: Source,
) -> (Result<Built, String>, bool, bool) {
    match source {
        Source::Saved(entry) => (define_saved_entry(m, helper, name, &entry), false, false),
        Source::Compile { hot, profile, block_timing, save: None } => {
            (build(m, helper, name, region, hot, profile, block_timing, false).map(|(built, _)| built), false, false)
        }
        Source::Compile { hot, profile, block_timing, save: Some(tx) } => {
            match build(m, helper, name, region, hot, profile, block_timing, true) {
                Ok((built, Some(code))) => {
                    let unit = &region.units[0];
                    let rec = WriterMsg::Record(Record { pc: unit.pc, key: unit.key, steps: unit.steps.clone(), code });
                    match tx.try_send(rec) {
                        Ok(()) => (Ok(built), true, false),
                        Err(TrySendError::Full(_)) => (Ok(built), false, true),
                        Err(TrySendError::Disconnected(_)) => (Ok(built), false, false),
                    }
                }
                Ok((built, None)) => (Ok(built), false, false),
                Err(e) => (Err(e), false, false),
            }
        }
    }
}

/// Define and finalize the saved code of `entry` as `name` in `m`. A malformed entry is an error.
fn define_saved_entry(m: &mut JITModule, helper: FuncId, name: &str, entry: &SavedEntry) -> Result<Built, String> {
    let started = Instant::now();
    let code = entry.code().ok_or_else(|| "malformed code cache entry".to_string())?;
    let func = saved::define_saved(m, helper, name, &code)?;
    m.finalize_definitions().map_err(|e| e.to_string())?;
    let func = m.get_finalized_function(func) as usize;
    let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    Ok(Built { func, counters: Box::new([]), kinds: Vec::new(), nanos })
}

/// Put the calling compile thread in a background scheduling class (`QOS_CLASS_UTILITY` on macOS,
/// `THREAD_PRIORITY_BELOW_NORMAL` on Windows), so compiling never competes with the host's audio
/// threads or the emulation thread. A pending block simply runs in the interpreter a little
/// longer. No effect elsewhere.
#[cfg(target_os = "macos")]
pub(crate) fn background_qos() {
    /// `QOS_CLASS_UTILITY` from `<sys/qos.h>`.
    const UTILITY: u32 = 0x11;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    // SAFETY: takes a QoS class constant and a priority offset; it only changes the calling
    // thread's scheduling class and reads no memory of ours.
    let _ = unsafe { pthread_set_qos_class_self_np(UTILITY, 0) };
}

#[cfg(windows)]
pub(crate) fn background_qos() {
    /// `THREAD_PRIORITY_BELOW_NORMAL`.
    const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
    unsafe extern "system" {
        fn GetCurrentThread() -> isize;
        fn SetThreadPriority(h_thread: isize, n_priority: i32) -> i32;
    }
    // SAFETY: `GetCurrentThread` returns a valid pseudo-handle for the calling thread, and
    // `SetThreadPriority` only lowers the calling thread's scheduling priority.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
}

#[cfg(not(any(target_os = "macos", windows)))]
pub(crate) fn background_qos() {}

#[cfg(test)]
mod tests {
    use super::Worker;

    #[test]
    fn set_active_clamps_to_the_thread_count() {
        let mut worker = Worker::spawn(3).expect("a compile thread");
        worker.set_active(0);
        assert_eq!(worker.active, 1);
        worker.set_active(9);
        assert_eq!(worker.active, 3);
        worker.set_active(2);
        assert_eq!(worker.active, 2);
    }
}
