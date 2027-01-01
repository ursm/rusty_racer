// The Ruby half. A Magnus extension running V8 IN-THREAD: each Isolate runs on
// the Ruby thread that created it (Core::run opens a scope and calls
// service_request inline, releasing the GVL around the JS), with no dedicated V8
// thread and no request channel — the thread-hop cost that model paid per op is
// gone (see the inthread-perf migration). An op's reply is service_request's
// return value, not a channel message.
//
// THREAD-BINDING is the load-bearing constraint. rusty_v8 v150 makes
// OwnedIsolate !Send and binds no v8::Locker, and V8's enter/exit + HandleScope
// are native-thread-bound — yet Magnus wrappers must be Send (Ruby objects
// migrate threads) and Ruby 4.0's M:N scheduler moves a Ruby thread across
// native threads. The binding reconciles these:
//   - The isolate is bound to its owner RUBY thread (rb_thread_current; a native
//     ThreadId is unstable under M:N). Every op asserts owner == current and
//     raises otherwise — a foreign-thread use can't concurrently touch a
//     !Locker isolate.
//   - ALL V8 access for one op (enter -> scope -> JS -> scope-drop -> exit) runs
//     inside ONE without_gvl, hence on one native thread with no GVL boundary
//     mid-op (the OwnedIsolate is entered per top-level op and exited between
//     ops, so several isolates coexist on one thread in any dispose order).
//   - The OwnedIsolate lives boxed in a global registry (ISOLATES); Core keeps a
//     stable raw ptr into it. !Send is contained behind the owner-thread assert.
//
// Host callbacks and module resolvers run INLINE: with_gvl reacquires the GVL to
// run the Ruby proc, then returns into JS; a nested op the proc issues just
// recurses into Core::run (depth > 0, callback_scope!) — re-entrancy is the Rust
// call stack, not a channel round-trip. A Ruby exception is a magnus Err value
// (no longjmp through V8 frames), re-thrown JS-side; an instantiate resolver's
// exception is re-raised with its original class. The watchdog (a per-isolate
// thread firing TerminateExecution via the Send IsolateHandle) stays; the
// OUTERMOST op cancels a stale terminate so it can't poison the next op, while a
// nested op's cancel never erases a termination aimed at the suspended outer JS.
//
// Attached procs and the dynamic-import handler are kept alive by the ISOLATE'S
// OWN ROOTS ARRAY (Core.roots), which every wrapper marks — never by a GC root.
// A root would be a leak: a host fn closes over its embedder's world, and that
// world reaches back to this isolate's wrappers, so rooting the proc roots the
// whole cycle and mark-and-sweep can never break it (the wrapper's free would
// then never run, and the procs would never be released — one un-disposable
// isolate per embedder session). Marked from the wrappers instead, the cycle is
// ordinary Ruby garbage. `mark` PINS each entry (GC.compact must not move them:
// the copies living in Rust are invisible to the compactor and would go stale),
// which an RArray's own movable marking would not do.
//
// Two things stay OUTSIDE that array, deliberately:
//   - the owner Thread (_owner_root) keeps its rb_gc_register_address, because the
//     guarantee it buys has to outlive the last wrapper: Core::drop compares the
//     raw owner VALUE when no wrapper is left to mark anything, and a freed Thread
//     slot reused by a live thread would be a false owner match (see RootedThread).
//     It is not the cycle above — a Thread reaches back to an isolate only if the
//     embedder parks its world in that thread's thread-local storage.
//   - an isolate whose last wrapper is collected on a thread OTHER than its owner
//     still cannot be disposed (V8 forbids it) and is counted leaked, as it always
//     was — see Core::drop. Collection now happens where it never used to, so that
//     counter reports cases it used to miss entirely; disposing explicitly on the
//     owner thread is still the only way to free a foreign-owned isolate promptly.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, Weak};

use magnus::block::Proc;
use magnus::value::{BoxValue, Opaque, ReprValue};
use magnus::{
    DataTypeFunctions, Error, Exception, ExceptionClass, RArray, RHash, Ruby, TryConvert,
    TypedData, Value, function, gc, method, prelude::*,
};

mod marshal;
use marshal::{JsVal, js_to_jsval, jsval_to_js, jsval_to_ruby, ruby_to_jsval};
mod ops;
use ops::{
    Compiled, Completion, Request, Settle, SyntheticExport, VmReply, run_source, service_request,
};
mod stack;
use stack::{STACK_DEBUG, StackScope, current_real_isolate, discover_scan_start_field};
mod watchdog;
use watchdog::{
    WATCHDOG_DEBUG, WatchdogShared, arm_watchdog, disarm_watchdog, run_js_bracketed, watchdog_loop,
};

// A Ruby Proc rooted for as long as the Core holds it. BoxValue registers a
// stable heap address with rb_gc_register_address, which both MARKS the proc
// and PINS it (GC.compact must not move it: the copies living in Rust are
// invisible to the compactor and would go stale).
//
// Only for a proc the isolate holds TRANSIENTLY — today just the resolve block
// of Module#instantiate or DynamicImport#resolve, parked in the slot for the
// length of one InstantiateModule / SettleImport op and restored after it. Anything held for the isolate's LIFE goes in the roots
// array instead (see the module header): a lasting root is a lasting leak.
//
// SAFETY of the manual Send: the !Send contents (and BoxValue's drop, which
// calls rb_gc_unregister_address) only run under the GVL. Two conventions
// keep that true — breaking either is silent UB, so don't:
//   - Arc<Core> lives ONLY in the six TypedData wrappers (Isolate, Context,
//     Module, Script, Function, DynamicImport). Never clone it into the V8/watchdog threads, or the
//     last drop could run off a Ruby thread.
//   - the wrappers must not set free_immediately: their dfree (and so Core's
//     drop) has to run outside the GC sweep, where Ruby APIs are forbidden.
struct RootedProc(BoxValue<Proc>);
unsafe impl Send for RootedProc {}

impl RootedProc {
    fn get(&self) -> Proc {
        *self.0
    }
}

// The owner Ruby thread, GC-ROOTED for the isolate's life. The owner check
// compares raw Thread VALUEs (Core.owner, a usize); a Thread object is itself
// GC-managed, so without this its slot could be freed after the thread dies and
// REUSED by a new thread — a false owner match that would silently drive a
// !Locker isolate from the wrong native thread. Rooting pins the VALUE so its
// address can't alias another thread while any wrapper is alive. Send/Sync for
// the same reason as RootedProc (only the owner thread ever touches Ruby state).
struct RootedThread(#[allow(dead_code)] BoxValue<Value>);
unsafe impl Send for RootedThread {}
unsafe impl Sync for RootedThread {}

// The stable raw pointer to a Core's in-thread V8 isolate, stashed in Core so
// the runner can open a scope (and the watchdog can be addressed) without
// borrowing the OwnedIsolate out of the ISOLATES registry. Send + Sync for the
// same reason as RootedProc: the pointer is only ever DEREFERENCED on the
// owner thread (every op asserts owner == current), so moving the wrapping
// Core across Ruby threads (GC) never touches V8 off-thread.
struct IsoPtr(*mut v8::Isolate);
unsafe impl Send for IsoPtr {}
unsafe impl Sync for IsoPtr {}

// Reach the IsolateState parked in a scope's (or isolate's) embedder slot — a
// macro, not a fn, so it works on any scope type AND on a bare `&mut Isolate`,
// all of which expose get_slot_mut (a generic fn can't express that over the
// PinScope alias). Borrows the receiver mutably, so use it in SHORT bursts,
// never held across a JS run (a re-entrant host callback must be able to borrow
// it again). Panics if absent — every isolate the binding makes installs one.
// (Defined up here because host_fn_callback, earlier in the file than the
// IsolateState struct, uses it; macro_rules! is textually ordered.)
macro_rules! istate {
    ($scope:expr) => {
        $scope
            .get_slot_mut::<IsolateState>()
            .expect("IsolateState missing from isolate slot")
    };
}
pub(crate) use istate;

// One attach()'d host fn: the realm it was attached into — so resetting or
// disposing that realm can release it — whether it is still attached, which
// occupant of the slot it is (`HostFnKey`), and the name it was attached under,
// kept only so a diagnostic can say which host function is involved (one String
// per attach, never per call). The PROC itself lives in the roots array at
// `proc_root_index(index)`, where the GC can see it without taking this lock.
struct ProcSlot {
    context_id: i32,
    live: bool,
    generation: u32,
    name: String,
}

// What a host function's V8 External carries: its slot, and the slot's generation
// when it was attached. A slot is reused once its realm is released, but a function
// of that realm can outlive the release — the embedder may still hold its document
// — so a call has to prove it is the slot's CURRENT occupant, or it would run
// whichever proc the slot was handed to next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HostFnKey {
    index: u32,
    generation: u32,
}

impl HostFnKey {
    // (…both halves in one pointer-sized word: V8 builds for 64-bit targets alone.
    // The word is stored as is only while V8's sandbox is off — the v8 crate's
    // opt-in `v8_enable_sandbox`, which this crate leaves off; a sandboxed External
    // goes through a pointer table that keeps tags in the high bits.)
    pub(crate) fn to_external(self) -> *mut c_void {
        const { assert!(usize::BITS >= 64) };
        (((self.generation as u64) << 32) | self.index as u64) as usize as *mut c_void
    }

    fn from_external(value: *mut c_void) -> Self {
        let value = value as usize as u64;
        Self {
            index: value as u32,
            generation: (value >> 32) as u32,
        }
    }

    fn index(self) -> usize {
        self.index as usize
    }
}

// The isolate's host-fn registry, indexed by HostFnKey::index. `free` lists slots
// emptied by release_context_procs so a later attach reuses them instead of
// growing `slots` forever — a long-lived process that re-navigates iframe
// realms would otherwise leak one slot per attach. A reused slot's generation
// moves on, so a function of the released realm that is still reachable calls
// a key the table no longer answers (`current`) instead of the new occupant.
#[derive(Default)]
struct ProcTable {
    slots: Vec<ProcSlot>,
    free: Vec<usize>,
}

impl ProcTable {
    // Take a free slot if one exists, its generation the next, else grow.
    fn alloc(&mut self, context_id: i32, name: String) -> HostFnKey {
        let (index, generation) = match self.free.pop() {
            Some(index) => (index, self.slots[index].generation.wrapping_add(1)),
            None => {
                self.slots.push(ProcSlot {
                    context_id,
                    live: false,
                    generation: 0,
                    name: String::new(),
                });
                (self.slots.len() - 1, 0)
            }
        };
        self.slots[index] = ProcSlot {
            context_id,
            live: true,
            generation,
            name,
        };
        HostFnKey {
            index: index as u32,
            generation,
        }
    }

    // Whether `key` is its slot's live occupant.
    fn current(&self, key: HostFnKey) -> bool {
        self.slots
            .get(key.index())
            .is_some_and(|slot| slot.live && slot.generation == key.generation)
    }

    // Release every live proc attached into |context_id| (its realm is gone),
    // returning their ids so the caller can clear their roots-array entries (a Ruby
    // write, which this table never does: it is locked on paths a GC must not have to
    // wait behind) and only THEN put them on the free list. Idempotent: an
    // already-released slot is skipped, so it can't be double-freed.
    fn release(&mut self, context_id: i32) -> Vec<usize> {
        let mut released = Vec::new();
        for (id, slot) in self.slots.iter_mut().enumerate() {
            if slot.context_id == context_id && slot.live {
                slot.live = false;
                released.push(id);
            }
        }
        released
    }
}

// The isolate's ROOTS ARRAY: every Ruby object the isolate must keep alive for as
// long as a wrapper of it is reachable, in one place the GC can be shown without
// taking any Rust lock (a mark that had to lock `procs` could deadlock against
// the thread whose allocation triggered the GC while holding it). Slot 0 is the
// dynamic-import handler; the attached host fns follow, one per proc slot.
const ROOT_IMPORT_HANDLER: isize = 0;
const ROOT_FIRST_PROC: isize = 1;
fn proc_root_index(index: usize) -> isize {
    ROOT_FIRST_PROC + index as isize
}

// Import attributes as a frozen Ruby Hash (String => String), in source order —
// none, the one frozen empty Hash (NO_ATTRIBUTES): what almost every request
// has, handed to a resolve block per import edge, made once.
fn attributes_hash(ruby: &Ruby, attributes: &[(String, String)]) -> Result<RHash, Error> {
    if attributes.is_empty() {
        return Ok(ruby.get_inner(&NO_ATTRIBUTES));
    }
    let hash = ruby.hash_new();
    for (key, value) in attributes {
        hash.aset(key.as_str(), value.as_str())?;
    }
    hash.freeze();
    Ok(hash)
}
static NO_ATTRIBUTES: magnus::value::Lazy<RHash> = magnus::value::Lazy::new(|ruby| {
    let hash = ruby.hash_new();
    hash.freeze();
    hash
});

// Look up a RustyRacer::<name> exception class at raise time. The classes are
// defined in lib/rusty_racer.rb (loaded after this extension), so they exist
// by the time any eval can raise. Falls back to Ruby's RuntimeError.
fn err_class(ruby: &Ruby, name: &str) -> ExceptionClass {
    ruby.class_object()
        .const_get::<_, magnus::RModule>("RustyRacer")
        .and_then(|m| m.const_get::<_, ExceptionClass>(name))
        .unwrap_or_else(|_| ruby.exception_runtime_error())
}

#[derive(Debug)]
enum VmError {
    // compile-time failure -> RustyRacer::ParseError; the SyntaxError V8 made of
    // it kept as for a JsError (`keep_thrown`)
    Parse(String, Option<u64>),
    Runtime(String), // internal failure (no JS stack) -> RustyRacer::RuntimeError
    // A thrown JS exception: its message plus the JS stack frames, which become
    // the Ruby exception's backtrace -> RustyRacer::RuntimeError — and the value
    // thrown, kept (`keep_thrown`), so a host fn the error propagates out of
    // throws it on.
    JsError {
        message: String,
        backtrace: Vec<String>,
        thrown: Option<u64>,
    },
    Terminated,  // watchdog/stop -> RustyRacer::ScriptTerminatedError
    OutOfMemory, // memory_limit hit -> RustyRacer::V8OutOfMemoryError
    // A handle whose realm was reset or disposed under it -> RustyRacer::DisposedError
    Disposed(String),
}

// V8's near-heap-limit callback (registered on EVERY isolate). V8 calls this,
// synchronously on the owner thread, when a GC still leaves the heap about to
// exceed the current ceiling — i.e. the script is running away on memory. That
// ceiling is the configured memory_limit when one was set, otherwise V8's own
// platform-derived default (the default-protection path), so a runaway raises a
// catchable error either way instead of aborting the process. `data` is the
// isolate ptr we registered (Core.iso_ptr). We flag the isolate and terminate the
// running JS so it unwinds with that catchable error. The return value becomes
// V8's new ceiling: hand it a DOUBLED limit so the unwind itself (and any pending
// finalizers) has room to allocate without tripping a hard OOM abort mid-unwind.
// Core::run, once the op has unwound, forces a GC to reclaim and resets the
// ceiling — see the OOM recovery there. The bump is a no-op-after-the-fact:
// doubling here, GC + reset after, so the limit keeps protecting later ops.
unsafe extern "C" fn near_heap_limit_cb(
    data: *mut c_void,
    current_heap_limit: usize,
    initial: usize,
) -> usize {
    let isolate = unsafe { &mut *(data as *mut v8::Isolate) };
    // get_slot_mut (not istate!): this runs as an extern "C" callback from V8's
    // C++ allocator, where a panic would unwind across the FFI boundary. The slot
    // is always present once an op can run (set in Isolate::new before any JS), but
    // skip flagging rather than .expect()-panic in the impossible absent case.
    // The closure releases the &mut borrow before terminate_execution (&self).
    // Also record V8's `initial` ceiling so recovery can restore it when no
    // explicit memory_limit was set (see oom_initial_limit).
    let flagged = isolate
        .get_slot_mut::<IsolateState>()
        .map(|s| {
            s.oom_fired = true;
            s.oom_initial_limit = initial;
        })
        .is_some();
    if flagged {
        isolate.terminate_execution();
    }
    current_heap_limit.saturating_mul(2)
}

// After an OOM the running op's outcome is a bare Terminated (the terminate the
// callback fired). Swap it for OutOfMemory so it surfaces as V8OutOfMemoryError,
// preserving the reply's variant (the caller dispatches on it). Only the error
// arm changes; a Terminated from a real timeout/stop never reaches here because
// this runs only when oom_fired was set.
fn relabel_oom(reply: VmReply) -> VmReply {
    fn fix<T>(r: Result<T, VmError>) -> Result<T, VmError> {
        match r {
            Err(VmError::Terminated) => Err(VmError::OutOfMemory),
            other => other,
        }
    }
    match reply {
        VmReply::Done(r) => VmReply::Done(fix(r)),
        VmReply::ModuleCompiled(r) => VmReply::ModuleCompiled(fix(r)),
        VmReply::ScriptCompiled(r) => VmReply::ScriptCompiled(fix(r)),
        VmReply::CodeCache(r) => VmReply::CodeCache(fix(r)),
        // Carries no Result and can't OOM (no JS allocation) — pass through.
        VmReply::Heap(s) => VmReply::Heap(s),
    }
}

// ---------------------------------------------------------------------------
// GVL plumbing — the unsafe boundary of the gem (two trampolines).
// ---------------------------------------------------------------------------
// Run |f| with the GVL released, and hold what Ruby raises meanwhile.
//
// Ruby checks the thread's interrupts (Thread#kill, Thread#raise, a Timeout, a trap
// handler that raises) both as it gives the GVL up, before |f|, and as it takes it
// back, and raises them by longjmp: past every frame of ours up to the method call,
// their destructors skipped. rb_protect catches that here, where nothing is lost by
// it, and the interrupt comes back as an Err for the caller to return once its own
// state is in order, beside what |f| returned: None if it was never run.
//
// The caller must not drop that Err: a kill it swallowed is one CRuby never repeats.
// Nor may it run Ruby code before returning it, which could clear the `$!` a held
// jump goes on with.
fn without_gvl<F, R>(f: F) -> (Option<R>, Result<(), Error>)
where
    F: FnOnce() -> R,
{
    struct Job<F, R> {
        f: Option<F>,
        r: Option<R>,
    }
    unsafe extern "C" fn run<F: FnOnce() -> R, R>(data: *mut c_void) -> *mut c_void {
        let job = unsafe { &mut *(data as *mut Job<F, R>) };
        job.r = Some((job.f.take().unwrap())());
        null_mut()
    }
    let mut job = Job::<F, R> {
        f: Some(f),
        r: None,
    };
    let data = &mut job as *mut _ as *mut c_void;
    let interrupted = magnus::rb_sys::protect(|| {
        unsafe {
            rb_sys::rb_thread_call_without_gvl(
                Some(run::<F, R>),
                data,
                None, // not interruptible by Thread#kill while |f| runs
                null_mut(),
            );
        }
        rb_sys::Qnil.into()
    });
    (job.r, interrupted.map(|_| ()))
}

// What handed control to Ruby. Carried through with_gvl for one reason: when
// the op nesting breaks, the diagnostic can point at the caller's own code
// instead of saying "a host function". Rendered only on that path, so an
// ordinary callback pays for a pointer and nothing else.
enum RubyCall<'a> {
    // An attach()'d host function, by its key — the name it was attached
    // under lives in the isolate's proc table.
    HostFn(HostFnKey),
    // A module resolver (a static instantiate block, a dynamic auto-link, or
    // import()), named by the specifier it was handed.
    Resolver(&'a str),
}

impl RubyCall<'_> {
    fn describe(&self, core: &Core) -> String {
        match self {
            // try_lock, not lock: nothing holds this across a callback (`call_proc`
            // holds it for one comparison, before the proc runs), but blocking here
            // would turn a diagnostic into a hang. A slot handed on since names
            // nobody: its name is another function's.
            Self::HostFn(id) => match core.procs.try_lock().ok().and_then(|procs| {
                procs
                    .slots
                    .get(id.index())
                    .filter(|slot| slot.generation == id.generation)
                    .map(|slot| slot.name.clone())
            }) {
                Some(name) => format!("The host function `{name}`"),
                None => "A host function".to_string(),
            },
            Self::Resolver(spec) => format!("The module resolver, resolving `{spec}`,"),
        }
    }
}

// The inverse trampoline: REACQUIRE the GVL to run |f| (a Ruby callback), then
// release it again. Called from inside a V8 host callback / module resolver,
// which runs GVL-released under the in-thread runner's `without_gvl`; the proc
// it invokes needs the GVL held. Nested without_gvl/with_gvl (an op issued by
// the proc re-enters the runner, releasing the GVL again) is sound. |f| must
// NOT let a Ruby exception escape as a longjmp — the callers convert proc
// errors to a Result value and throw on the JS side instead.
//
// This is also the only place where control can leave an operation WITHOUT it
// finishing: the Ruby we hand it to may switch Fibers, and a yield out of a
// callback strands this op mid-flight while the resumer goes on to use the
// isolate again. Everything V8 keeps per isolate nests strictly — the frame
// chain, the handle scopes, the stack description — so `core.depth` (the ops in
// flight on this isolate) coming back unchanged is exactly the condition that
// they still do: every op started while Ruby held control has also finished.
// Two atomic loads per callback, and a mismatch is fatal — see
// fatal_nesting_broken. Both loads and the check live INSIDE the trampoline, so
// they run with the GVL held and on the stranded op's own stack, which is what
// lets the diagnostic there read a Ruby backtrace without taking the GVL again.
fn with_gvl<F, R>(core: &Core, call: RubyCall<'_>, f: F) -> R
where
    F: FnOnce() -> R,
{
    struct Job<'a, F, R> {
        core: &'a Core,
        call: RubyCall<'a>,
        f: Option<F>,
        r: Option<R>,
    }
    unsafe extern "C" fn run<F: FnOnce() -> R, R>(data: *mut c_void) -> *mut c_void {
        let job = unsafe { &mut *(data as *mut Job<F, R>) };
        let entry_depth = job.core.depth.load(Ordering::SeqCst);
        job.r = Some((job.f.take().unwrap())());
        let exit_depth = job.core.depth.load(Ordering::SeqCst);
        if exit_depth != entry_depth {
            fatal_nesting_broken(job.core, &job.call, entry_depth, exit_depth);
        }
        null_mut()
    }
    let mut job = Job::<F, R> {
        core,
        call,
        f: Some(f),
        r: None,
    };
    unsafe {
        rb_sys::rb_thread_call_with_gvl(Some(run::<F, R>), &mut job as *mut _ as *mut c_void);
    }
    job.r.unwrap()
}

// Ruby handed control back to a callback whose operation is no longer the
// innermost one on its isolate: the Ruby code switched Fibers, and an operation
// that started later is still running. The two would now have to unwind in the
// order they were STARTED rather than the reverse, and V8 has no room for that —
// finishing this one pops its HandleScope out from under the other's live
// handles, restores a frame chain that still has the other's frames linked into
// it, and (at depth 0) exits an isolate the other is still running in.
//
// None of the gentler endings exist. Reporting it as a Ruby exception IS that
// unwind, so raising is the corruption, not a report of it. Waiting for the
// other operation deadlocks: it is blocked on the Fiber this one is standing in.
// And refusing the second operation before it started was never possible either
// — "a Fiber resumed from inside a callback" (supported, and common: every
// Enumerator is a Fiber) and "a Fiber that yielded out of one" leave Ruby in the
// same observable state, and CRuby exposes no way to tell a resuming Fiber from
// a suspended one. The difference only shows up here, when control comes back.
//
// So the process stops, while the state is still intact and the cause can still
// be named, rather than letting V8 abort later on `Check failed:
// IsOnCentralStack()` — or worse, running JavaScript on freed handles. rb_raise
// and rb_fatal would longjmp through V8's C++ frames, so this doesn't go through
// Ruby's error path at all.
fn fatal_nesting_broken(core: &Core, call: &RubyCall<'_>, entry_depth: u32, exit_depth: u32) -> ! {
    eprintln!(
        "\n[rusty_racer] fatal: operations on this isolate stopped nesting.\n\
         \n\
         {who} handed control to Ruby.\n\
         By the time it came back, the operations in flight on this isolate had\n\
         changed (now {exit_depth}, was {entry_depth}) — so they no longer nest. The Ruby code\n\
         switched Fibers and left this one stranded while the isolate was used\n\
         again: `Fiber.yield` or `Fiber#transfer` out of the callback, or an\n\
         `Enumerator::Yielder#<<` from inside it — anything that suspends the\n\
         callback rather than returning from it.\n\
         \n\
         V8 requires the operations on one isolate to unwind in the reverse of the\n\
         order they started, and that is now impossible: finishing this one would\n\
         pop its handles out from under the other's. Raising a Ruby exception here\n\
         would BE that unwind, and waiting is a deadlock — the other operation is\n\
         blocked on the Fiber this one is standing in. Stopping now, while the\n\
         state is still intact, is what is left.\n\
         \n\
         Resuming a Fiber from inside a callback IS supported, including calling\n\
         back into the isolate from it. What isn't is yielding OUT of the callback\n\
         and using the isolate before the Fiber is resumed again — let the Fiber\n\
         run to completion inside the callback, or finish the operation first.\n\
         \n\
         See https://github.com/ursm/rusty_racer#fibers\n",
        who = call.describe(core),
    );
    print_stranded_backtrace();
    // Put SIGABRT back to the default. Ruby installs a handler for it that prints
    // a [BUG] report — a Ruby-level backtrace, the loaded features, the whole
    // memory map — which buries the explanation above under a page of noise that
    // also reads as "Ruby crashed", which this is not. The process then dies of
    // SIGABRT (exit 134); whether that leaves a core is the operator's ulimit to
    // decide, not ours to override.
    unsafe { libc::signal(libc::SIGABRT, libc::SIG_DFL) };
    std::process::abort()
}

// The Ruby frames of the operation whose callback just came back — the one named
// in the message above, which is usually the stranded one (it regains control
// first) but is the resumer's if that one got here first. We hold the GVL and are
// standing on that operation's own stack, so `caller` here is its eval/call. The
// proc itself has already RETURNED — that return is what got us here — so the
// yield's own line is not among these frames; naming the callback is what stands
// in for it. rb_backtrace() would do this in one call, but prints
// outermost-first, backwards from every backtrace a Ruby reader has seen.
fn print_stranded_backtrace() {
    use magnus::rb_sys::FromRawValue;
    let Ok(raw) = magnus::rb_sys::protect(|| unsafe { rb_sys::rb_make_backtrace() }) else {
        return;
    };
    let frames = magnus::RArray::from_value(unsafe { magnus::Value::from_raw(raw) })
        .and_then(|a| a.to_vec::<String>().ok())
        .unwrap_or_default();
    // Drop the binding's own frames (`_eval` and the `eval` wrapping it, both at
    // the same line of rusty_racer.rb) so the first line is the caller's. Keep
    // everything if that would leave nothing to print.
    let own = |f: &String| f.contains("/rusty_racer.rb:");
    let user: Vec<&String> = frames.iter().filter(|f| !own(f)).collect();
    let shown: Vec<&String> = if user.is_empty() {
        frames.iter().collect()
    } else {
        user
    };
    if shown.is_empty() {
        return;
    }
    eprintln!("That operation is here:");
    for (i, frame) in shown.iter().enumerate() {
        eprintln!("{}{frame}", if i == 0 { "\t" } else { "\tfrom " });
    }
}

// Identity of the calling RUBY thread (its Thread VALUE, stable for the thread's
// life) — used to bind an isolate to its owner thread. Unlike a native ThreadId,
// this survives Ruby's M:N scheduler moving the thread between native threads.
// MUST be called with the GVL held.
fn current_ruby_thread() -> usize {
    unsafe { rb_sys::rb_thread_current() as usize }
}

// Reduce a magnus Error to a single Exception INSTANCE so it can be GC-rooted and
// re-raised later WITH ITS ORIGINAL CLASS. A Ruby proc's raise is already an
// instance; an Error::new(class, msg) from our own code becomes an instance of
// that class carrying the message. Must be called with the GVL held.
fn error_to_exception(e: &Error) -> Option<Exception> {
    let v = e.value()?;
    // ExceptionClass FIRST. Error::new(class, msg) stores the CLASS, and
    // Exception::try_convert would happily accept it — it falls back to calling
    // #exception on the value, which hands back a fresh instance carrying only
    // the class name, silently dropping our message.
    if let Ok(class) = ExceptionClass::try_convert(v) {
        // magnus renders such an Error as "Class: message"; the instance carries
        // the class already, so strip it rather than say it twice.
        let text = e.to_string();
        let message = text
            .strip_prefix(&format!("{class}: "))
            .unwrap_or(&text)
            .to_owned();
        return class.new_instance((message,)).ok();
    }
    Exception::try_convert(v).ok()
}

// JS called a host function. We are on the owner thread with the GVL RELEASED
// (the runner's without_gvl). Reacquire the GVL via with_gvl, run the Ruby proc
// inline, and set the JS return — no channel, no other thread. A VM op the proc
// issues just re-enters Core::run (at depth > 0), so re-entrancy is the plain
// Rust call stack. A Ruby exception is returned as Err(String) (never a longjmp
// through V8 frames) and re-thrown on the JS side.
fn host_fn_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let host_fn = match v8::Local::<v8::External>::try_from(args.data()) {
        Ok(e) => HostFnKey::from_external(e.value()),
        Err(_) => return,
    };
    let mut js_args = Vec::with_capacity(args.length() as usize);
    {
        // Marshalling an argument RUNS JS — accessors, Proxy traps — and a throw
        // there has to fail the host call, not hand the Ruby proc a value that
        // was never read. Without a TryCatch of our own the exception simply
        // rides along until something happens to clear it, so whether the caller
        // ever saw it came down to whether the proc re-entered V8.
        v8::tc_scope!(let tc, scope);
        for i in 0..args.length() {
            js_args.push(js_to_jsval(tc, args.get(i)));
        }
        if tc.has_caught() {
            tc.rethrow();
            return;
        }
    }
    // Reach the owning Core through the slot back-pointer (the callback holds
    // only a scope). Null only before wiring, which is before any JS can run.
    let core_ptr = istate!(scope).core_ptr;
    if core_ptr.is_null() {
        throw_js_error(scope, "host function has no owner");
        return;
    }
    let core = unsafe { &*core_ptr };
    let result: Result<JsVal, HostFnFailure> = with_gvl(core, RubyCall::HostFn(host_fn), || {
        let ruby = Ruby::get().unwrap();
        // rb_protect so a Ruby exception raised during arg/return marshalling
        // (ary_new_capa / jsval_to_ruby / ruby_to_jsval can raise on OOM etc.)
        // is CAUGHT here instead of longjmp-ing through V8's C++ frames. The
        // proc's own raise is already a magnus Err; this covers the rest.
        use magnus::rb_sys::AsRawValue;
        let mut out: Option<Result<JsVal, HostFnFailure>> = None;
        match magnus::rb_sys::protect(|| {
            out = Some(core.call_proc(&ruby, host_fn, &js_args));
            ruby.qnil().as_raw()
        }) {
            Ok(_) => {
                out.unwrap_or_else(|| Err("host function did not complete".to_string().into()))
            }
            Err(e) => Err(format!("{e}").into()),
        }
    });
    match result {
        Ok(val) => {
            let v = jsval_to_js(scope, val);
            rv.set(v);
        }
        // The proc raised (or marshalling failed): surface as a JS exception —
        // the value JS threw, where the error is one a JS throw became.
        Err(failure) => match failure.thrown.and_then(|serial| take_thrown(scope, serial)) {
            Some(thrown) => {
                scope.throw_exception(thrown);
            }
            None => throw_js_error(scope, &failure.message),
        },
    }
}

// How a host fn failed: the Ruby error's text, and the serial of the JS value
// it carries when a JS throw is what it became (`keep_thrown`).
struct HostFnFailure {
    message: String,
    thrown: Option<u64>,
}

impl From<String> for HostFnFailure {
    fn from(message: String) -> Self {
        HostFnFailure {
            message,
            thrown: None,
        }
    }
}

fn throw_js_error(scope: &mut v8::PinScope<'_, '_>, message: &str) {
    if let Some(msg) = v8::String::new(scope, message) {
        let exception = v8::Exception::error(scope, msg);
        scope.throw_exception(exception);
    }
}

// Reject |resolver| with a fresh Error(|message|) — the resolver-promise twin
// of throw_js_error, shared by the dynamic-import paths.
fn reject_with_error(
    scope: &mut v8::PinScope<'_, '_>,
    resolver: v8::Local<v8::PromiseResolver>,
    message: &str,
) {
    if let Some(s) = v8::String::new(scope, message) {
        let e = v8::Exception::error(scope, s);
        resolver.reject(scope, e);
    }
}

// A ScriptOrigin naming the script |filename|, so stack traces and parse-error
// locations report a meaningful resource name instead of being anonymous.
// |host_defined| its host-defined options (`host_defined_options`).
fn script_origin<'s>(
    scope: &v8::PinScope<'s, '_>,
    filename: &str,
    host_defined: Option<v8::Local<'s, v8::Data>>,
) -> v8::ScriptOrigin<'s> {
    let name = v8::String::new(scope, filename).unwrap_or_else(|| v8::String::empty(scope));
    v8::ScriptOrigin::new(
        scope,
        name.into(),
        0,
        0,
        false,
        -1,
        None,
        false,
        false,
        /*is_module*/ false,
        host_defined,
    )
}

// Turn V8's Error.stack text into Ruby-backtrace lines. The first line is the
// "ErrorType: message" header (dropped); each "  at NAME (LOC)" frame becomes
// "LOC:in 'NAME'", and a bare "  at LOC" frame becomes "LOC".
fn parse_js_stack(stack: &str) -> Vec<String> {
    stack
        .lines()
        .filter_map(|line| {
            // Only "at ..." lines are frames; this also skips the header, which
            // is the "ErrorType: message" line(s) — and the message may itself
            // span multiple lines, so a blind skip(1) would leak it as a frame.
            let frame = line.trim().strip_prefix("at ")?;
            if frame.is_empty() {
                return None;
            }
            // "NAME (LOC)" -> "LOC:in 'NAME'". Split on the FIRST " (" so a LOC
            // path that itself contains parentheses stays intact.
            if frame.ends_with(')')
                && let Some(open) = frame.find(" (")
            {
                let name = &frame[..open];
                let loc = &frame[open + 2..frame.len() - 1];
                return Some(format!("{loc}:in '{name}'"));
            }
            Some(frame.to_string())
        })
        .collect()
}

// Capture a thrown exception as a JsError: its message + JS stack frames. The
// |exception| and |fallback_stack| Locals are read by the caller (where the
// scope is still a TryCatch); here we only need plain scope access, so this
// takes a PinScope. Prefers the Error's own .stack, then the TryCatch trace.
fn capture_js_error(
    scope: &mut v8::PinScope<'_, '_>,
    exception: Option<v8::Local<v8::Value>>,
    fallback_stack: Option<v8::Local<v8::Value>>,
) -> VmError {
    let message = exception
        .map(|e| e.to_rust_string_lossy(scope))
        .unwrap_or_else(|| "unexpected failure".to_string());
    let mut stack_str = None;
    if let Some(e) = exception
        && let Some(obj) = e.to_object(scope)
        && let Some(key) = v8::String::new(scope, "stack")
        && let Some(s) = obj.get(scope, key.into())
        && s.is_string()
    {
        stack_str = Some(s.to_rust_string_lossy(scope));
    }
    if stack_str.is_none()
        && let Some(s) = fallback_stack
    {
        stack_str = Some(s.to_rust_string_lossy(scope));
    }
    let backtrace = stack_str
        .map(|s| parse_js_stack(s.as_str()))
        .unwrap_or_default();
    let thrown = keep_thrown(scope, exception);
    VmError::JsError {
        message,
        backtrace,
        thrown,
    }
}

// A value JS failed with that no TryCatch caught — an errored module's
// exception, a rejected promise's reason — as a JsError: its text, no stack
// frames, and the value kept as a thrown one is.
fn rejected_with(scope: &mut v8::PinScope<'_, '_>, value: v8::Local<v8::Value>) -> VmError {
    VmError::JsError {
        message: value.to_rust_string_lossy(scope),
        backtrace: vec![],
        thrown: keep_thrown(scope, Some(value)),
    }
}

// A compile failure as a ParseError: V8's message, the location it recorded
// (always the file, the line when it has one), and the SyntaxError kept as a
// thrown value is.
fn parse_error(
    scope: &mut v8::PinScope<'_, '_>,
    exception: Option<v8::Local<v8::Value>>,
    message: Option<v8::Local<v8::Message>>,
    filename: &str,
    fallback: &str,
) -> VmError {
    let msg = exception
        .map(|e| e.to_rust_string_lossy(scope))
        .unwrap_or_else(|| fallback.to_string());
    let res = message
        .and_then(|m| m.get_script_resource_name(scope))
        .filter(|v| v.is_string())
        .map(|v| v.to_rust_string_lossy(scope))
        .unwrap_or_else(|| filename.to_string());
    let loc = match message.and_then(|m| m.get_line_number(scope)) {
        Some(line) => format!(" at {res}:{line}"),
        None => format!(" at {res}"),
    };
    VmError::Parse(format!("{msg}{loc}"), keep_thrown(scope, exception))
}

// Keep the value JS threw, so a host fn that lets the Ruby error it became
// propagate throws THAT value on — its identity, class and stack — rather than a
// fresh Error made of its text: a script a host fn ran for JS fails in JS as the
// script did. One slot per isolate, since only the latest thrown value can still
// be on its way back out, and only until the outermost op returns (`Core::run`),
// since only a host fn inside it can still ask — kept longer, it would pin the
// value, and its realm, for as long as nothing else threw. The serial (carried
// by the Ruby exception, see `carrying_thrown`) tells it from a stale one, and is
// drawn process-wide, so an error another isolate's op raised never matches this
// one's slot: its value cannot cross isolates. None on an isolate with no state
// (the snapshot creator's), where no host fn can ask.
fn keep_thrown(
    scope: &mut v8::PinScope<'_, '_>,
    exception: Option<v8::Local<v8::Value>>,
) -> Option<u64> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let exception = exception?;
    let kept = v8::Global::new(scope, exception);
    let state = scope.get_slot_mut::<IsolateState>()?;
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed) + 1;
    state.thrown = Some((serial, kept));
    Some(serial)
}

// The Ruby exception's kept thrown value (`keep_thrown`), when it still is the
// latest: taken, as it is thrown once.
fn take_thrown<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    serial: u64,
) -> Option<v8::Local<'s, v8::Value>> {
    let state = scope.get_slot_mut::<IsolateState>()?;
    let (kept_serial, _) = state.thrown.as_ref()?;
    if *kept_serial != serial {
        return None;
    }
    let (_, kept) = state.thrown.take()?;
    Some(v8::Local::new(scope, kept))
}

// ---------------------------------------------------------------------------
// ES modules: V8's raw compile/instantiate/evaluate steps, with the embedder
// owning the url->Module registry and the resolve policy (ModuleReg is only the
// binding's id and url bookkeeping).
// ---------------------------------------------------------------------------
fn module_origin<'s>(
    scope: &v8::PinScope<'s, '_>,
    url: &str,
    host_defined: Option<v8::Local<'s, v8::Data>>,
) -> v8::ScriptOrigin<'s> {
    let name = v8::String::new(scope, url).unwrap();
    v8::ScriptOrigin::new(
        scope,
        name.into(),
        0,
        0,
        false,
        -1,
        None,
        false,
        false,
        /*is_module*/ true,
        host_defined,
    )
}

// File a module V8 made (compiled, or synthetic) under a new id of the realm
// |context_id|'s — what a Module wrapper addresses — and index its |origin| by
// its identity (ModuleReg.urls).
pub(crate) fn register_module(
    scope: &mut v8::PinScope<'_, '_>,
    module: v8::Local<v8::Module>,
    context_id: i32,
    origin: ModuleOrigin,
) -> i32 {
    let hash = module.get_identity_hash().get();
    let g = v8::Global::new(scope, module);
    let weak = v8::Weak::new(scope, module);
    let m = &mut istate!(scope).modules;
    let id = m.next_id;
    m.next_id += 1;
    m.by_id.insert(id, (g, context_id));
    m.add_url(hash, weak, origin);
    id
}

// Registry for the thin compile_module/instantiate API.
#[derive(Default)]
struct ModuleReg {
    // id -> (module, owning context id): what a Module wrapper's ops address.
    // The context id is needed because a module is bound to the v8::Context it
    // was compiled in. Strong, and gone once the wrapper is disposed or collected
    // (Core.released).
    by_id: HashMap<i32, (v8::Global<v8::Module>, i32)>,
    // identity hash -> (module, what it was compiled with): a Local<Module> V8
    // hands a callback (import.meta, a referrer being linked) back to the url
    // it was compiled with, and the host-defined value it was given. WEAK, so a
    // module V8 still keeps — a dependency linked into a live graph, a function
    // of a disposed realm's module another realm holds — answers whether its
    // wrapper (or its realm) is still around or not, and one V8 collected is
    // pruned instead of pinned (`add_url`).
    urls: HashMap<i32, Vec<(v8::Weak<v8::Module>, ModuleOrigin)>>,
    // `add_url`'s amortization: entries added since the last prune, and the
    // entries that prune left.
    added_since_prune: usize,
    kept_at_prune: usize,
    next_id: i32,
}

impl ModuleReg {
    // Index |module|'s url, first pruning the entries of collected modules once
    // as many have been added since the last prune as it left — a scan
    // amortized O(1) per compile, keeping the index within about twice the
    // modules alive.
    fn add_url(&mut self, hash: i32, module: v8::Weak<v8::Module>, origin: ModuleOrigin) {
        if self.added_since_prune > self.kept_at_prune {
            self.urls.retain(|_, bucket| {
                bucket.retain(|(module, _)| !module.is_empty());
                !bucket.is_empty()
            });
            self.kept_at_prune = self.urls.values().map(Vec::len).sum();
            self.added_since_prune = 0;
        }
        self.added_since_prune += 1;
        self.urls.entry(hash).or_default().push((module, origin));
    }
}

// What a module was compiled with, as a callback about it hands it on: its url
// (the filename), and the host-defined value (`host_defined:`) its ScriptOrigin
// carries, a primitive — V8 itself hands that to the dynamic-import hook of an
// import() the module makes, but to no hook about the module itself.
#[derive(Clone)]
pub(crate) struct ModuleOrigin {
    pub(crate) url: String,
    pub(crate) host_defined: Option<v8::Global<v8::Value>>,
}

// Classic compiled scripts: id -> (unbound script, owning context id). An
// UnboundScript is context-independent, but we run it in the context it was
// compiled in (and reset/dispose of that context drops it).
#[derive(Default)]
struct ScriptReg {
    by_id: HashMap<i32, (v8::Global<v8::UnboundScript>, i32)>,
    next_id: i32,
}

// Context#function's handles: id -> the function its path resolved to, the
// holder it was read off (its `this`), and the realm it was resolved in. The
// Globals live HERE, not in the Ruby wrapper, so a reset or disposed realm drops
// them (drop_context_artifacts) whatever wrappers Ruby still holds — a handle
// must not keep its realm's v8::Context alive — and so they are only ever
// dropped on the owner thread with the isolate entered, which a wrapper's GC
// free can't promise. A wrapper that is disposed or collected queues its id on
// Core.released instead, and the next outermost request boundary removes it
// here. Ids are never reused, so a stale id can only miss.
//
// A path may lead into ANOTHER realm (`frames[0].fn`): the entry belongs to the
// realm it was resolved in, so it holds that other realm's function until this
// one is reset or the handle is released — as any reference this realm keeps
// to it would.
// The import() promises waiting for their host (DynamicImport): id -> the
// promise's resolver and the realm the import() fired in, whose module it is
// to settle with. An entry leaves as its import is settled, as its realm is
// reset or disposed (no script of it is left to see the promise), or as its
// DynamicImport wrapper is let go of unsettled (nothing can settle it any more:
// the promise stays pending, as a fetch no one answers does). Ids are never
// reused, so a stale id can only miss.
#[derive(Default)]
struct ImportReg {
    by_id: HashMap<u64, (v8::Global<v8::PromiseResolver>, i32)>,
    next_id: u64,
}

// A synthetic module's default export, until its evaluation steps set it
// (synthetic_evaluation_steps): by the module's identity hash, the module
// (weak: one never evaluated, then collected, is pruned) and the value, and the
// realm both belong to.
type KeptExport = (v8::Weak<v8::Module>, v8::Global<v8::Value>, i32);
#[derive(Default)]
pub(crate) struct SyntheticExports {
    pub(crate) by_hash: HashMap<i32, Vec<KeptExport>>,
    // `add`'s amortization, as ModuleReg::add_url's: entries added since the last
    // prune, and the entries that prune left.
    added_since_prune: usize,
    kept_at_prune: usize,
}

impl SyntheticExports {
    // Keep |value| for |module| of realm |cid|, first letting go of the values of
    // modules collected unevaluated once as many were added since the last prune
    // as it left.
    pub(crate) fn add(
        &mut self,
        hash: i32,
        module: v8::Weak<v8::Module>,
        value: v8::Global<v8::Value>,
        cid: i32,
    ) {
        if self.added_since_prune > self.kept_at_prune {
            self.by_hash.retain(|_, exports| {
                exports.retain(|(module, _, _)| !module.is_empty());
                !exports.is_empty()
            });
            self.kept_at_prune = self.by_hash.values().map(Vec::len).sum();
            self.added_since_prune = 0;
        }
        self.added_since_prune += 1;
        self.by_hash
            .entry(hash)
            .or_default()
            .push((module, value, cid));
    }
}

#[derive(Default)]
struct FunctionReg {
    by_id: HashMap<u64, FunctionEntry>,
    next_id: u64,
}

struct FunctionEntry {
    function: v8::Global<v8::Function>,
    receiver: v8::Global<v8::Value>,
    context_id: i32,
}

// A handle whose Ruby wrapper let go of it, queued on Core.released.
enum Released {
    Function(u64),
    Module(i32),
    Script(i32),
    Import(u64),
}

// The V8 thread's realm registry: the main context (id 0, swappable by reset),
// the extra realms from create_context, and the host-namespace name to
// re-install on fresh realms. Thread-local (like MODULES/SCRIPTS) so
// service_request can run from BOTH the main request loop and the nested wait
// loops (host callbacks / module resolvers), which only have a scope in hand.
#[derive(Default)]
struct V8State {
    main_context: Option<v8::Global<v8::Context>>,
    contexts: HashMap<i32, v8::Global<v8::Context>>,
    // Each realm gets its OWN v8::MicrotaskQueue (created in new_realm, owned
    // here, keyed like the contexts: main_queue for id 0, queues for the rest).
    // Why per-realm rather than the isolate-wide default: reset/dispose can then
    // DISCARD a torn-down realm's pending microtasks by simply dropping its queue
    // — without that, a queued promise reaction (it captures its creation realm)
    // sits in the shared queue forever and pins the old v8::Context, so a warm
    // isolate that Context#resets per visit leaks one whole realm per reset (V8
    // counts it as a live native context; even a full GC can't reclaim it). The
    // queue must outlive its context: dropping the UniqueRef DESTRUCTs the queue,
    // which removes it from V8's per-isolate ring (so V8 won't scan it) and frees
    // its microtasks. reset/dispose don't drop it directly — they move the old
    // (context, queue) into `retiring` so flush_retiring can repoint then free it
    // safely (see those fields).
    main_queue: Option<v8::UniqueRef<v8::MicrotaskQueue>>,
    queues: HashMap<i32, v8::UniqueRef<v8::MicrotaskQueue>>,
    // A long-lived, never-drained queue a retired realm's context is repointed to
    // before its own queue is freed. V8 enqueues a promise reaction into the
    // HANDLER's context's queue, and rusty's realms are mutually accessible (one
    // shared security token + NS.contextGlobal), so a LIVE realm can still hold —
    // and later resolve — a promise whose handler lives in a realm we tore down;
    // if that realm's queue were already freed the enqueue would be a
    // use-after-free. Repointing to the graveyard makes any such late enqueue land
    // in valid memory (the microtask simply never runs). Created once per isolate,
    // dropped only at isolate teardown.
    //
    // TRADEOFF: the graveyard is never drained, so a microtask landed there lives
    // until isolate teardown — a small, bounded-per-occurrence leak on the narrow
    // "resolve a promise into an already-disposed realm" path. Vastly smaller than
    // the whole-realm-per-reset leak this design fixes, and empty in normal use
    // (you don't resolve a disposed realm's promises), so it is an accepted cost of
    // keeping that late enqueue memory-safe.
    graveyard_queue: Option<v8::UniqueRef<v8::MicrotaskQueue>>,
    // Realms retired by reset/dispose, awaiting teardown. We can't free a realm's
    // queue at reset/dispose time: (1) Context::SetMicrotaskQueue (the graveyard
    // repoint) requires NO context entered, which fails for a NESTED reset (an
    // outer eval's context is on the stack); (2) freeing before repointing risks
    // the cross-realm use-after-free above. So we stash (old context, old queue)
    // here — both stay alive, so no dangling pointer and no unbounded leak — and
    // flush_retiring drains this list at the end of the outermost request, when
    // no context is entered: it repoints each context to the graveyard, then drops
    // the queues (discarding their pending microtasks — the actual leak fix).
    retiring: Vec<(v8::Global<v8::Context>, v8::UniqueRef<v8::MicrotaskQueue>)>,
    next_context_id: i32,
    host_namespace: Option<String>,
    // The private key every realm's global holds its host object under
    // (host_object_key), once something has asked for one.
    host_key: Option<v8::Global<v8::Private>>,
    // One security token shared by every realm of this isolate: the
    // embedder's frames are same-origin, so cross-context access (e.g.
    // NS.contextGlobal) must pass V8's access checks, which compare the
    // contexts' tokens by identity.
    security_token: Option<v8::Global<v8::Value>>,
    // The isolate-wide JS recorder registered via NS.setPromiseRejectHandler,
    // tagged with the context id it was created in (cleared when that context
    // dies — the function would be unusable). The V8 promise-reject callback
    // forwards (event, contextId, promise, reason) to it; the embedder builds
    // HTML's unhandled-rejection bookkeeping on top.
    promise_reject_handler: Option<(i32, v8::Global<v8::Function>)>,
}

// (STATE/MODULES/SCRIPTS/ACTIVE_REALMS/INSTANTIATING/WATCHDOG_FIRED/
// AUTO_MICROTASKS/DRAINING moved into IsolateState in the isolate slot, reached
// via istate!(scope). Their invariants are documented on IsolateState's fields.)

// ---------------------------------------------------------------------------
// In-thread execution (replaces the dedicated-V8-thread + channel model)
// ---------------------------------------------------------------------------
//
// Everything the old design kept in per-V8-thread thread_locals (above) now
// lives in ONE struct stored in the isolate's embedder slot
// (isolate.set_slot/get_slot). Any function holding a scope reaches it via
// `istate(scope)`, so it's automatically per-isolate with no thread-local
// keying. Accessed in SHORT bursts (never held across a JS run) so a re-entrant
// host callback can borrow it again — same discipline the old thread_locals had.
struct IsolateState {
    realms: V8State,
    modules: ModuleReg,
    scripts: ScriptReg,
    functions: FunctionReg,
    imports: ImportReg,
    synthetic: SyntheticExports,
    active_realms: Vec<i32>,
    instantiating: bool,
    // Set while a dynamic import's module is linked (finish_dynamic_import), so
    // resolve_imported turns a raising block into the import's rejection rather
    // than stashing it for a Ruby frame to re-raise.
    settling_import: bool,
    watchdog_fired: bool,
    auto_microtasks: bool,
    draining: bool,
    // Back-pointer to the owning Core, so a V8 callback (host fn / module
    // resolver) — which holds only a scope — can reach Core.procs and
    // Core.dynamic_import_handler. Set once, after the Arc<Core> is built;
    // valid for the whole isolate life (Core outlives the slot — the slot is
    // dropped during isolate disposal, which a live wrapper triggers). Null
    // only in the brief window before it is wired up.
    core_ptr: *const Core,
    // Module#instantiate's resolve BLOCK, parked here for the duration of an
    // InstantiateModule op so resolve_imported (a V8 callback) can find it
    // (the old design passed it to pump). GC-rooted; cleared after the op.
    // ..._err carries the resolver's own raised exception (GC-rooted) so the
    // instantiate request can re-raise it WITH ITS ORIGINAL CLASS, instead of a
    // generic "failed to link" (preserving the old pump behaviour).
    instantiate_resolve: Option<RootedProc>,
    instantiate_resolve_err: Option<BoxValue<Exception>>,
    watchdog: Arc<WatchdogShared>,
    // Set by near_heap_limit_cb when the heap ceiling is hit: it terminates the
    // running JS, and Core::run reads this after the op to relabel the terminate as
    // OutOfMemory and recover the heap (GC + reset the ceiling).
    // Plain bool (no atomic): the callback fires synchronously on the owner thread,
    // never concurrently with the bracket that reads it.
    oom_fired: bool,
    // V8's original heap ceiling, captured from the callback's `initial` argument
    // when it fires. Recovery resets the ceiling to memory_limit when one was set,
    // but with no explicit limit (the default-protection path) the ceiling IS V8's
    // platform-derived default, whose value we don't otherwise know — so we restore
    // to this captured initial instead. 0 until the callback has fired at least once.
    oom_initial_limit: usize,
    // The JS stack captured at a watchdog timeout: when a deadline fires, the
    // watchdog requests an interrupt that runs on THIS thread with JS still live
    // (see timeout_interrupt) and snapshots the stack here BEFORE terminating, so
    // the ScriptTerminatedError can name what was running. Taken (cleared) when the
    // terminated op's error is built; None for any non-timeout outcome.
    timeout_backtrace: Option<Vec<String>>,
    // The latest value JS threw out of an op, with its serial (`keep_thrown`).
    thrown: Option<(u64, v8::Global<v8::Value>)>,
}

impl IsolateState {
    fn new(host_namespace: Option<String>, auto_microtasks: bool) -> Self {
        IsolateState {
            realms: V8State {
                host_namespace,
                next_context_id: 1,
                ..V8State::default()
            },
            modules: ModuleReg::default(),
            scripts: ScriptReg::default(),
            functions: FunctionReg::default(),
            imports: ImportReg::default(),
            synthetic: SyntheticExports::default(),
            active_realms: Vec::new(),
            instantiating: false,
            settling_import: false,
            watchdog_fired: false,
            auto_microtasks,
            draining: false,
            core_ptr: std::ptr::null(),
            instantiate_resolve: None,
            instantiate_resolve_err: None,
            watchdog: WatchdogShared::new(),
            oom_fired: false,
            oom_initial_limit: 0,
            timeout_backtrace: None,
            thrown: None,
        }
    }
}

// The live OwnedIsolates, keyed by id. A GLOBAL (not a thread_local): Ruby's M:N
// scheduler moves a Ruby thread across native threads, so a native-thread-local
// registry would "lose" an isolate when its owner migrated. The registry is only
// touched at create (insert) and dispose (remove) — never per op (the runner
// uses Core.iso_ptr) — so the global Mutex is uncontended on the hot path.
//
// OwnedIsolate is !Send, so it rides in a RegisteredIsolate: sound because the V8
// isolate is only ever ENTERED/used on its owner Ruby thread (asserted per op);
// the registry merely owns the box for its lifetime and moves only the pointer.
// BOXED so the OwnedIsolate has a STABLE address — Core stashes a raw *mut
// Isolate pointing INTO it (at the cxx_isolate NonNull), which a move would
// dangle. As a `static` the map is never dropped at process exit, so a leaked
// (never-disposed) isolate just leaks instead of aborting V8's drop assert.
// Held purely for ownership — the box's Drop disposes V8, and it is reached at
// runtime through Core.iso_ptr, never by reading this field — in the order the
// fields drop in: the snapshot V8 was booted from, which it reads again for each
// new context, goes after the isolate (never, for a leaked one).
struct RegisteredIsolate {
    _isolate: Box<v8::OwnedIsolate>,
    _snapshot: Option<SnapshotBlob>,
}
unsafe impl Send for RegisteredIsolate {}

static ISOLATES: std::sync::OnceLock<Mutex<HashMap<u32, RegisteredIsolate>>> =
    std::sync::OnceLock::new();

fn isolates() -> &'static Mutex<HashMap<u32, RegisteredIsolate>> {
    ISOLATES.get_or_init(|| Mutex::new(HashMap::new()))
}

static NEXT_ISOLATE_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

// Count of isolates that could not be disposed because their last wrapper was
// GC-dropped off the owner thread (see Drop for Core) — they leak the OwnedIsolate
// (and its watchdog thread) until process exit. Exposed as
// RustyRacer.leaked_isolate_count so a workload that churns owner threads can
// observe the leak instead of seeing only mystery RSS growth. The cure is to
// dispose isolates explicitly on their owner thread before that thread exits.
static LEAKED_ISOLATES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

// ── zero-copy ArrayBuffer transfer registry ────────────────────────────────
//
// A SharedRef<BackingStore> parked here so a buffer can cross from one isolate to
// another with NO byte copy. A backing store is V8's own heap-external,
// atomic-refcounted allocation, designed to be co-owned by live ArrayBuffers "even
// across isolates" (rusty_v8 ArrayBuffer docs). The embedder (capybara-simulated's
// cross-isolate postMessage transport) exports a buffer from the source realm,
// ships the returned integer token through its normal message plumbing, and
// rebuilds a buffer over the SAME memory in the destination realm — replacing the
// prior copy-out/copy-in of the bytes. Two flavours share this registry:
//   - TRANSFER (NS.transferOut/transferIn): an ArrayBuffer; the source is detached
//     (moved). The recipient gets an ArrayBuffer.
//   - SHARE (NS.shareOut/shareIn): a SharedArrayBuffer; the source stays live and
//     both realms see each other's writes (Atomics work across them). The
//     recipient gets a SharedArrayBuffer.
// `shared` records which, so the matching import rebuilds the right type and a
// crossed import (transferIn of a share token, or vice versa) is refused.
//
// SharedRef<BackingStore> is NOT auto-Send (BackingStore is Send but not Sync, so
// SharedPtrBase's `T: Sync` Send-bound is unmet). It rides in this struct with a
// manual Send for the same reason as RegisteredIsolate/IsoPtr: the registry only
// ever MOVES the handle between owner threads (insert on the exporter's thread,
// remove on the importer's) under the Mutex, never sharing &handle concurrently —
// and shared_ptr's refcount is atomic, so dropping it on either thread is sound. No
// Sync impl: the handle is never aliased across threads.
struct SendBackingStore {
    store: v8::SharedRef<v8::BackingStore>,
    shared: bool,
}
unsafe impl Send for SendBackingStore {}

// Exported-but-not-yet-imported backing stores, keyed by token. A GLOBAL (not
// per-isolate): the whole point is to bridge two isolates, and tokens are unique
// process-wide. An exported buffer that is never imported (a dropped message)
// pins its memory here until NS.transferDrop releases it — RustyRacer
// .pending_transfer_count makes that observable.
static TRANSFER_REGISTRY: std::sync::OnceLock<Mutex<HashMap<u64, SendBackingStore>>> =
    std::sync::OnceLock::new();

fn transfer_registry() -> &'static Mutex<HashMap<u64, SendBackingStore>> {
    TRANSFER_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

// Monotonic token source. Starts at 1 so 0 is free as the JS-side "not
// transferable — fall back to a copy" sentinel. A token is f64-exact for ~2^53
// transfers, which a process will never reach.
static NEXT_TRANSFER_TOKEN: AtomicU64 = AtomicU64::new(1);

// Drain EVERY realm's microtask queue once. Each realm has its own queue (see
// V8State::queues), so a single scope.perform_microtask_checkpoint() — which only
// touches the isolate's default queue — would run NOTHING (every realm's promises
// land in the realm's own queue). This restores the old isolate-wide "drain
// everything" semantics: a microtask queued in ANY realm runs, regardless of
// which realm the checkpoint was requested from. V8 drains each queue until empty
// and enters each microtask's own realm, so same-realm cascades fully resolve in
// one pass; a cross-realm cascade (a microtask in realm A enqueueing into realm B
// that was already drained this pass) resolves on the next checkpoint — callers
// that need full quiescence loop (csim does).
fn drain_all_realms(scope: &mut v8::PinScope<'_, '_>) {
    // Snapshot the queue pointers, then drain without holding the IsolateState
    // borrow (a microtask re-enters host fns that borrow it). The queue OBJECTS
    // are address-stable (owned via UniqueRef, heap-allocated by V8), so the
    // snapshot survives a queues-HashMap realloc (e.g. a microtask creating a
    // realm); and reset/dispose — the only things that free a queue — are refused
    // while draining (checkpoint_draining set the flag), so no pointer dangles.
    let queues: Vec<*const v8::MicrotaskQueue> = {
        let st = istate!(scope);
        st.realms
            .main_queue
            .iter()
            .chain(st.realms.queues.values())
            .map(|q| &**q as *const v8::MicrotaskQueue)
            .collect()
    };
    for q in queues {
        unsafe { (*q).perform_checkpoint(scope) };
    }
}

// Run a microtask checkpoint with DRAINING set (nesting-safe via save/restore),
// so a nested Reset/DisposeContext issued by a drained microtask is refused —
// which also keeps drain_all_realms's queue snapshot from dangling.
fn checkpoint_draining(scope: &mut v8::PinScope<'_, '_>) {
    let prev = istate!(scope).draining;
    istate!(scope).draining = true;
    drain_all_realms(scope);
    istate!(scope).draining = prev;
}

// The kAuto end-of-script microtask drain, done by the binding: only at the
// OUTERMOST request (nested ops run at V8 call depth > 0 and must not drain),
// only in :auto mode. Called inside the request's watchdog bracket and in the
// request's ContextScope, so a runaway continuation is time-capped and
// terminable.
// The kAuto end-of-script microtask drain (only at the outermost request, only
// in :auto mode). Skipped if JS is already terminating (a checkpoint under an
// active termination is pointless). A runaway drained continuation is caught by
// the watchdog, whose firing the caller maps to Terminated — see the |ran_js|
// override in each JS-running arm.
fn auto_drain(scope: &mut v8::PinScope<'_, '_>, outermost: bool) {
    let auto = istate!(scope).auto_microtasks;
    if outermost && auto && !scope.is_execution_terminating() {
        checkpoint_draining(scope);
    }
}

// Drop every module, script and function handle of `context_id` (its
// v8::Context is going away — on reset or dispose — so those handles are now
// dead, and a function's Globals would otherwise keep that context alive).
fn drop_context_artifacts(state: &mut IsolateState, context_id: i32) {
    let m = &mut state.modules;
    // (Not its url index: weak, it pins nothing, and a module of this realm that
    // another realm still reaches keeps its import.meta.url.)
    m.by_id.retain(|_, (_, cid)| *cid != context_id);
    state.scripts.by_id.retain(|_, (_, cid)| *cid != context_id);
    state
        .functions
        .by_id
        .retain(|_, entry| entry.context_id != context_id);
    // Its import() promises are no script's to see any more.
    state.imports.by_id.retain(|_, (_, cid)| *cid != context_id);
    state.synthetic.by_hash.retain(|_, exports| {
        exports.retain(|(_, _, cid)| *cid != context_id);
        !exports.is_empty()
    });
    // A promise-reject recorder created in this context is unusable now.
    if state
        .realms
        .promise_reject_handler
        .as_ref()
        .is_some_and(|(cid, _)| *cid == context_id)
    {
        state.realms.promise_reject_handler = None;
    }
}

// A script's (unbound handle, owning context id), for running it in that context.
fn script_handle(
    state: &IsolateState,
    script_id: i32,
) -> Option<(v8::Global<v8::UnboundScript>, i32)> {
    state
        .scripts
        .by_id
        .get(&script_id)
        .map(|(g, cid)| (g.clone(), *cid))
}

// What a compiled module was compiled with (its url — the filename — and its
// host-defined value), by identity in the weak url index (ModuleReg.urls) — for
// as long as V8 keeps the module. Used to give a referrer its url for the
// resolve round-trip and to fill import.meta.
fn origin_of_module(
    scope: &mut v8::PinScope<'_, '_>,
    module: v8::Local<v8::Module>,
) -> Option<ModuleOrigin> {
    let hash = module.get_identity_hash().get();
    // A shared borrow of the slot beside the shared one to_local takes.
    scope
        .get_slot::<IsolateState>()?
        .modules
        .urls
        .get(&hash)?
        .iter()
        .find(|(weak, _)| weak.to_local(scope) == Some(module))
        .map(|(_, origin)| origin.clone())
}

fn module_url(scope: &mut v8::PinScope<'_, '_>, module: v8::Local<v8::Module>) -> Option<String> {
    origin_of_module(scope, module).map(|origin| origin.url)
}

// The host-defined options a ScriptOrigin carries for `host_defined:` — a
// PrimitiveArray holding the value alone — or None for none. A value that is
// no primitive is refused before it gets here (`host_defined_arg`).
pub(crate) fn host_defined_options<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: Option<&JsVal>,
) -> Option<v8::Local<'s, v8::Data>> {
    let value = marshal::jsval_to_js(scope, value?.clone());
    let primitive = v8::Local::<v8::Primitive>::try_from(value).ok()?;
    let options = v8::PrimitiveArray::new(scope, 1);
    options.set(scope, 0, primitive);
    Some(options.into())
}

// …and back: the value the host-defined options V8 hands a hook hold — their
// first element, as any embedder that sets a PrimitiveArray of its own
// (rather than through `host_defined:`) puts it there — or None.
fn host_defined_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    options: v8::Local<'s, v8::Data>,
) -> Option<v8::Local<'s, v8::Value>> {
    let options = v8::Local::<v8::FixedArray>::try_from(options).ok()?;
    let first = options.get(scope, 0)?;
    v8::Local::<v8::Value>::try_from(first).ok()
}

// The import attributes V8 hands a hook, as (key, value) pairs: `stride` 3 for
// a module request's (key, value, source offset), 2 for a dynamic import's.
fn import_attributes_of(
    scope: &mut v8::PinScope<'_, '_>,
    attributes: v8::Local<v8::FixedArray>,
    stride: usize,
) -> Vec<(String, String)> {
    let mut pairs = Vec::with_capacity(attributes.length() / stride);
    for at in (0..attributes.length()).step_by(stride) {
        let text = |scope: &mut v8::PinScope<'_, '_>, i: usize| {
            attributes
                .get(scope, i)
                .and_then(|d| v8::Local::<v8::Value>::try_from(d).ok())
                .map(|v| v.to_rust_string_lossy(scope))
        };
        if let (Some(key), Some(value)) = (text(scope, at), text(scope, at + 1)) {
            pairs.push((key, value));
        }
    }
    pairs
}

// V8 calls this the first time a module reads import.meta. Fills in
// import.meta.url with the module's compile-time url (filename), then hands the
// object to its realm's import-meta handler (NS.setImportMetaHandler), if it has
// one, as `handler(meta, url, hostDefined)` — HTML's
// HostGetImportMetaProperties, whose `resolve` only the host can make. What the
// handler throws is dropped: there is no script of the page's to throw it at.
unsafe extern "C" fn import_meta_cb(
    context: v8::Local<v8::Context>,
    module: v8::Local<v8::Module>,
    meta: v8::Local<v8::Object>,
) {
    v8::callback_scope!(unsafe scope, context);
    let Some(origin) = origin_of_module(scope, module) else {
        return;
    };
    let Some(url) = v8::String::new(scope, &origin.url) else {
        return;
    };
    if let Some(key) = v8::String::new(scope, "url") {
        meta.create_data_property(scope, key.into(), url.into());
    }
    let global = context.global(scope);
    let key = import_meta_key(scope);
    let Some(handler) = global
        .get_private(scope, key)
        .and_then(|h| v8::Local::<v8::Function>::try_from(h).ok())
    else {
        return;
    };
    let host_defined: v8::Local<v8::Value> = match origin.host_defined {
        Some(value) => v8::Local::new(scope, value),
        None => v8::undefined(scope).into(),
    };
    v8::tc_scope!(let tc, scope);
    let receiver = v8::undefined(tc).into();
    handler.call(tc, receiver, &[meta.into(), url.into(), host_defined]);
}

// V8 calls this per import edge during InstantiateModule (and while a dynamic
// import is settled with a module to link — DynamicImport#resolve). Maps the
// referrer to its url and calls the Ruby resolve block parked in the slot for
// the op INLINE (reacquiring the GVL), with the request's import attributes.
fn resolve_imported<'s>(
    context: v8::Local<'s, v8::Context>,
    specifier: v8::Local<'s, v8::String>,
    import_attributes: v8::Local<'s, v8::FixedArray>,
    referrer: v8::Local<'s, v8::Module>,
) -> Option<v8::Local<'s, v8::Module>> {
    v8::callback_scope!(unsafe scope, context);
    let spec = specifier.to_rust_string_lossy(scope);
    let ref_url = module_url(scope, referrer)?;
    // The realm being linked (this callback's own context), for the
    // foreign-context check below; for a real module context it is always Some.
    let here = id_of_context(scope, context);
    let core_ptr = istate!(scope).core_ptr;
    if core_ptr.is_null() {
        return None;
    }
    let core = unsafe { &*core_ptr };
    let attributes = import_attributes_of(scope, import_attributes, 3);
    let resolve = istate!(scope).instantiate_resolve.as_ref().map(|r| r.get());
    // Linking for a dynamic import (DynamicImport#resolve) has no Ruby frame to
    // re-raise a raising block into — the failure becomes the import()'s
    // rejection — so the block's own message travels out as the JS error.
    let settling = istate!(scope).settling_import;
    let mut failure = None;
    let dep_id = match resolve {
        Some(resolve) if settling => match with_gvl(core, RubyCall::Resolver(&spec), || {
            // Rendering the message reads the Ruby exception, so it stays
            // inside with_gvl.
            resolve_module_via_ruby(core, resolve, &spec, &ref_url, &attributes)
                .map_err(|e| e.to_string())
        }) {
            Ok(id) => id,
            Err(why) => {
                failure = Some(why);
                None
            }
        },
        // The error conversion happens INSIDE with_gvl: error_to_exception
        // calls into Ruby (so it can allocate, so it can GC) and BoxValue::new
        // registers a GC root — neither is safe with the GVL released.
        Some(resolve) => match with_gvl(core, RubyCall::Resolver(&spec), || {
            resolve_module_via_ruby(core, resolve, &spec, &ref_url, &attributes)
                .map_err(|e| error_to_exception(&e).map(BoxValue::new))
        }) {
            Ok(id) => id,
            // Stash the resolver's own raised exception (GC-rooted) so the
            // InstantiateModule op can re-raise it with its original class
            // instead of a generic "failed to link".
            Err(exc) => {
                istate!(scope).instantiate_resolve_err = exc;
                None
            }
        },
        // No block: a module handed to DynamicImport#resolve unlinked, with
        // nothing to link its imports by.
        None => None,
    };
    // From here on, every exit that isn't a module throws first. V8 has no
    // channel for "why" — it just sees an empty return, installs no error of its
    // own and resets the graph — so without a thrown exception the failure
    // reaches Ruby as a bare "unexpected failure" naming neither the import nor
    // where it came from, which is the single most common module wiring mistake.
    // (The two bails above stay silent: both are broken internal state, not
    // anything the caller did.) The one path that must also stay silent is a
    // block that raised for Module#instantiate — its own Ruby exception is
    // already stashed for instantiate_module to re-raise, and ours would mask it.
    let raised = istate!(scope).instantiate_resolve_err.is_some();
    let fail = |scope: &mut v8::PinScope<'_, '_>, message: String| {
        if !raised {
            throw_js_error(scope, &message);
        }
        None
    };
    let import = format!("{spec:?} imported from {ref_url}");
    let Some(dep_id) = dep_id else {
        return match failure {
            Some(why) => fail(scope, format!("{why} (resolving {import})")),
            None => fail(
                scope,
                format!("failed to resolve module specifier {import}"),
            ),
        };
    };
    // The dep must live in the context actually being linked; a foreign-context
    // module would V8-CHECK-abort.
    let found = istate!(scope)
        .modules
        .by_id
        .get(&dep_id)
        .map(|(g, cid)| (g.clone(), *cid));
    let g = match (here, found) {
        (Some(here), Some((g, cid))) if cid == here => g,
        (Some(_), Some(_)) => {
            return fail(
                scope,
                format!("resolver returned a module from another realm for {import}"),
            );
        }
        // The realm being linked is gone. Not reachable while a module is
        // linking (see |here| above), but reporting it as a realm mismatch
        // would name the wrong cause.
        (None, _) => return fail(scope, format!("the realm being linked is gone ({import})")),
        // Only reachable if the module went away between the resolver handing it
        // over and this lookup; to the caller that reads the same as never
        // having resolved it.
        (_, None) => {
            return fail(
                scope,
                format!("failed to resolve module specifier {import}"),
            );
        }
    };
    Some(v8::Local::new(scope, &g))
}

// V8 calls this for a JS `import(specifier, options)`. Returns a promise the
// HOST settles — now or on a later task — through the RustyRacer::DynamicImport
// handed to the Isolate's dynamic_import_handler (called INLINE, reacquiring the
// GVL): with a module (DynamicImport#resolve), which per V8's host contract is
// linked and evaluated here (finish_dynamic_import), or with a rejection value.
// The promise waits in ImportReg until then; a handler that raises rejects it
// with its message, unless it settled it first.
fn dynamic_import_cb<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    host_defined_options: v8::Local<'s, v8::Data>,
    resource_name: v8::Local<'s, v8::Value>,
    specifier: v8::Local<'s, v8::String>,
    import_attributes: v8::Local<'s, v8::FixedArray>,
) -> Option<v8::Local<'s, v8::Promise>> {
    let resolver = v8::PromiseResolver::new(scope)?;
    let promise = resolver.get_promise(scope);
    let core_ptr = istate!(scope).core_ptr;
    let core = (!core_ptr.is_null()).then(|| unsafe { &*core_ptr });
    let Some((core, handler)) = core.and_then(|core| Some((core, core.dynamic_import_handler()?)))
    else {
        reject_with_error(
            scope,
            resolver,
            "import() is not supported: no dynamic_import_handler",
        );
        return Some(promise);
    };
    let specifier = specifier.to_rust_string_lossy(scope);
    // The script import() was called from, by the name it was compiled under
    // (none: e.g. a function made by `new Function` of no script's).
    let referrer = resource_name
        .is_string()
        .then(|| resource_name.to_rust_string_lossy(scope));
    let attributes = import_attributes_of(scope, import_attributes, 2);
    let host_defined = host_defined_value(scope, host_defined_options)
        .map(|value| marshal::js_to_jsval(scope, value));
    // The realm import() fired in — whose module the promise is to settle with,
    // and whose Context the handler is handed. Under kAuto a microtask queued by
    // realm B can run import() during the drain at the end of realm A's request,
    // so the running realm is the truth, not the request's.
    // (…a function of a realm reset or disposed since — another realm holds it — imports nothing: no realm is its)
    let current = scope.get_current_context();
    let Some(context_id) = id_of_context(scope, current) else {
        reject_with_error(scope, resolver, "import() of a realm that is gone");
        return Some(promise);
    };
    let kept = v8::Global::new(scope, resolver);
    let id = {
        let imports = &mut istate!(scope).imports;
        imports.next_id += 1;
        imports.by_id.insert(imports.next_id, (kept, context_id));
        imports.next_id
    };
    let raised = with_gvl(core, RubyCall::Resolver(&specifier), || {
        let Some(core) = core.me.upgrade() else {
            return Some("the isolate is gone".to_owned());
        };
        let import = DynamicImport {
            core,
            id,
            context_id,
            specifier: specifier.clone(),
            referrer,
            attributes,
            host_defined,
            settled: AtomicBool::new(false),
        };
        handler
            .call::<_, Value>((import,))
            .err()
            .map(|e| e.to_string())
    });
    if let Some(why) = raised {
        let pending = istate!(scope).imports.by_id.remove(&id);
        if let Some((resolver, _)) = pending {
            let resolver = v8::Local::new(scope, resolver);
            reject_with_error(scope, resolver, &why);
        }
    }
    Some(promise)
}

// V8 calls this as a synthetic module (op_create_synthetic_module) evaluates:
// its `default` export set to the value kept for it, which it then lets go of.
// Returns a fulfilled promise, as a module's evaluation does.
fn synthetic_evaluation_steps<'s>(
    context: v8::Local<'s, v8::Context>,
    module: v8::Local<'s, v8::Module>,
) -> Option<v8::Local<'s, v8::Value>> {
    v8::callback_scope!(unsafe scope, context);
    let hash = module.get_identity_hash().get();
    // (…V8 told of every failure by an exception: an empty return with none pending is a CHECK)
    let at = scope.get_slot::<IsolateState>().and_then(|state| {
        state
            .synthetic
            .by_hash
            .get(&hash)?
            .iter()
            .position(|(weak, _, _)| weak.to_local(scope) == Some(module))
    });
    let kept = at.and_then(|at| {
        let by_hash = &mut istate!(scope).synthetic.by_hash;
        let exports = by_hash.get_mut(&hash)?;
        let (_, value, _) = exports.remove(at);
        if exports.is_empty() {
            by_hash.remove(&hash);
        }
        Some(value)
    });
    let Some(value) = kept else {
        throw_js_error(scope, "the synthetic module's value is gone with its realm");
        return None;
    };
    let value = v8::Local::new(scope, value);
    let Some(name) = v8::String::new(scope, "default") else {
        throw_js_error(scope, "out of memory");
        return None;
    };
    module.set_synthetic_module_export(scope, name, value)?;
    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        throw_js_error(scope, "out of memory");
        return None;
    };
    let undefined = v8::undefined(scope).into();
    resolver.resolve(scope, undefined);
    Some(resolver.get_promise(scope).into())
}

// The on-fulfilled handler for finish_dynamic_import's native then: ignores
// the evaluation promise's fulfilment value and returns the module namespace
// captured as the function's data, so the import() promise fulfils with the
// namespace once evaluation (incl. top-level await) completes.
fn dyn_import_namespace_cb(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    rv.set(args.data());
}

// Complete a dynamic import with the module the host settled it with. V8's
// HostImportModuleDynamicallyCallback contract makes load -> link -> evaluate
// the HOST's responsibility, so a merely compiled module is linked (by the
// block DynamicImport#resolve parked) and evaluated right here.
// The import() promise is settled FROM the evaluation promise, which handles
// sync completion, a thrown error, and top-level await uniformly — and since
// V8's Module::Evaluate is idempotent (an Evaluated module returns its
// existing top-level promise), a module evaluated already costs nothing extra.
pub(crate) fn finish_dynamic_import(
    scope: &mut v8::PinScope<'_, '_>,
    module: v8::Local<v8::Module>,
    resolver: v8::Local<v8::PromiseResolver>,
) {
    v8::tc_scope!(let tc, scope);
    if module.get_status() == v8::ModuleStatus::Uninstantiated {
        // Same no-re-entrancy rule as Request::InstantiateModule: linking
        // while another link is on the stack walks V8's half-built graph.
        if istate!(tc).instantiating {
            reject_with_error(
                tc,
                resolver,
                "cannot link a dynamic import while another module is instantiating",
            );
            return;
        }
        // (…a block that raises failing the import: resolve_imported's `settling_import` — set for the link alone, not
        // for the evaluation after it, whose own Module#instantiate re-raises as it always does)
        istate!(tc).instantiating = true;
        istate!(tc).settling_import = true;
        let linked = module.instantiate_module(tc, resolve_imported);
        istate!(tc).settling_import = false;
        istate!(tc).instantiating = false;
        if linked != Some(true) {
            // A watchdog/terminate that landed during linking must escalate to
            // the outer request (this nested frame must not absorb it), so
            // leave the promise pending and return with the flag still set.
            if tc.has_terminated() {
                return;
            }
            match tc.exception() {
                Some(exc) => {
                    resolver.reject(tc, exc);
                }
                None => {
                    reject_with_error(tc, resolver, "failed to link dynamically imported module")
                }
            }
            return;
        }
    }
    match module.get_status() {
        // A module that threw during evaluation rejects with its own
        // exception, not a stale namespace.
        v8::ModuleStatus::Errored => {
            let exc = module.get_exception();
            resolver.reject(tc, exc);
        }
        v8::ModuleStatus::Instantiated | v8::ModuleStatus::Evaluated => {
            match module.evaluate(tc) {
                Some(value) => {
                    let Ok(eval_promise) = v8::Local::<v8::Promise>::try_from(value) else {
                        reject_with_error(
                            tc,
                            resolver,
                            "module evaluation did not yield a promise",
                        );
                        return;
                    };
                    // Settle the import() promise from the evaluation promise
                    // via the NATIVE Promise::then (a V8 builtin, immune to a
                    // user-patched Promise.prototype.then): on fulfilment hand
                    // back the namespace, on rejection adopt the same reason.
                    let ns = module.get_module_namespace();
                    let fulfill = v8::Function::builder(dyn_import_namespace_cb)
                        .data(ns)
                        .build(tc);
                    match fulfill.and_then(|f| eval_promise.then(tc, f)) {
                        Some(chained) => {
                            resolver.resolve(tc, chained.into());
                        }
                        // Termination during then escalates; otherwise fail.
                        None if tc.has_terminated() => {}
                        None => reject_with_error(tc, resolver, "failed to settle dynamic import"),
                    }
                }
                // Termination escalates to the outer request (leave pending).
                None if tc.has_terminated() => {}
                None => match tc.exception() {
                    Some(exc) => {
                        resolver.reject(tc, exc);
                    }
                    None => reject_with_error(
                        tc,
                        resolver,
                        "dynamically imported module failed to evaluate",
                    ),
                },
            }
        }
        // Mid-link/mid-evaluation on this very stack (a cycle back into an
        // in-flight module): refuse cleanly rather than corrupt the walk.
        _ => reject_with_error(
            tc,
            resolver,
            "dynamically imported module is busy (instantiating/evaluating)",
        ),
    }
}

// The id of |context| among this isolate's LIVE realms, or None when it isn't
// one (e.g. a context that was reset or disposed away). Scans the realm table:
// realm counts are small (a handful of frames) and this only runs off the hot
// path (promise rejection, dynamic import, contextOf), so the scan is cheap.
//
// We deliberately do NOT stamp the id into the context's embedder data. Using a
// context slot makes V8 attach a ContextAnnex carrying a guaranteed-finalizer
// weak handle to every realm, and that finalizer has crashed the process at
// isolate teardown (a first-pass weak callback re-fired during disposal,
// panicking on an already-taken handle). Keeping realms free of context slots
// keeps teardown clear of that hazard.
fn id_of_context(scope: &mut v8::PinScope<'_, '_>, context: v8::Local<v8::Context>) -> Option<i32> {
    // The main realm (id 0) is overwhelmingly the common case — check it first,
    // without cloning the whole table.
    let main = istate!(scope).realms.main_context.clone();
    if main.is_some_and(|g| v8::Local::new(scope, &g) == context) {
        return Some(0);
    }
    // Extra realms: snapshot the (cloned) Globals so no IsolateState borrow is
    // held while we mint Locals from `scope`.
    let extras: Vec<(i32, v8::Global<v8::Context>)> = istate!(scope)
        .realms
        .contexts
        .iter()
        .map(|(id, g)| (*id, g.clone()))
        .collect();
    extras
        .into_iter()
        .find_map(|(id, g)| (v8::Local::new(scope, &g) == context).then_some(id))
}

// Pick the Global context for a realm id: 0 = main, N = an extra realm (None
// if it was disposed or never existed). Clones the Global (cheap, refcounted)
// so no STATE borrow is held while the caller runs JS.
fn context_for(state: &IsolateState, context_id: i32) -> Option<v8::Global<v8::Context>> {
    if context_id == 0 {
        state.realms.main_context.clone()
    } else {
        state.realms.contexts.get(&context_id).cloned()
    }
}

// A module's (handle, owning context id), for running its ops in the right
// v8::Context.
fn module_handle(state: &IsolateState, module_id: i32) -> Option<(v8::Global<v8::Module>, i32)> {
    state
        .modules
        .by_id
        .get(&module_id)
        .map(|(g, cid)| (g.clone(), *cid))
}

// ---------------------------------------------------------------------------
// Ruby side
// ---------------------------------------------------------------------------
struct Shared {
    handle: v8::IsolateHandle,
    disposed: bool,
}

// The in-thread V8 isolate's control block. The isolate runs ON the Ruby thread
// that created it (its `owner`): there is no dedicated V8 thread and no request
// channel — `Core::run` opens a scope on the isolate (via `iso_ptr`) and runs
// the op inline, releasing the GVL around the JS. A Context and all the Realms
// it spawns share ONE Core via Arc, so any of them can issue ops and they all
// see the same attached procs and dispose state. The isolate is THREAD-BOUND:
// every op asserts owner == current thread and raises otherwise (a foreign-thread
// use would SEGV deep in V8 — rusty_v8 exposes no v8::Locker).
struct Core {
    // Weak self-handle so a &Core method can mint an Arc<Core> again (built via
    // Arc::new_cyclic). Needed to hand a fresh Context wrapper to the dynamic
    // import resolver — Context owns an Arc<Core> and &self can't recover it.
    me: Weak<Core>,
    shared: Mutex<Shared>,
    // The id this isolate is keyed under in the owner thread's ISOLATES registry,
    // and the owning RUBY thread (its Thread VALUE — see current_ruby_thread).
    // Every op checks `owner == current_ruby_thread()`. `_owner_root` GC-roots
    // that Thread VALUE so its address can't be reused by a later thread (a false
    // owner match — see RootedThread).
    iso_id: u32,
    owner: usize,
    _owner_root: RootedThread,
    // Stable raw ptr to the OwnedIsolate's V8 isolate (it lives in ISOLATES). The
    // runner opens its scope from this without borrowing ISOLATES across the run,
    // so a re-entrant op can't double-borrow the registry. Dereferenced only on
    // the owner thread.
    iso_ptr: IsoPtr,
    // Address of V8's conservative-GC-scan stack_start field (see
    // discover_scan_start_field), or 0 if discovery failed. StackScope writes the
    // fiber region top here per fiber op so a GC scan stays mapped.
    scan_start_field: usize,
    // The stack limit currently installed in V8 for this isolate. StackScope
    // keeps it here because V8 exposes no getter and a nested op running on
    // another stack has to put the enclosing op's limit back. 0 before the first
    // op. Owner-thread only, like the isolate itself; AtomicUsize for shared
    // &Core access.
    installed_stack_limit: std::sync::atomic::AtomicUsize,
    // Re-entry depth for THIS isolate, readable without a scope (the runner needs
    // it to choose the scope kind before any scope exists): 0 = top-level op
    // (open a fresh HandleScope from iso_ptr); >0 = a host callback is on the V8
    // stack (bootstrap via callback_scope! onto the ambient scope). Bumped around
    // each `run`.
    depth: std::sync::atomic::AtomicU32,
    // The ops that hold the isolate from being disposed: those of `depth`, and one
    // that is about to begin or just over, as the GVL changes hands and a trap handler
    // may run. The handler's own ops find the isolate idle, and `depth` 0.
    held: std::sync::atomic::AtomicU32,
    // Everything this isolate keeps alive on the Ruby side — the attached host fns
    // and the dynamic-import handler — in one Array the wrappers MARK (and pin).
    // See the module header for why these must not be GC roots; ROOT_* for the
    // layout. Read on the V8 side without the GVL (the import hooks), which is
    // sound because the entries are pinned and nothing here allocates or raises.
    roots: Opaque<RArray>,
    // A HostFnKey indexes ProcTable.slots — bookkeeping only (the proc itself is in
    // `roots`). Mutex (uncontended — single owner thread) so host_fn_callback can
    // reach it through Core (via the slot's core_ptr) while a &Core method also
    // holds it. reset/dispose releases the slots and recycles them.
    procs: Mutex<ProcTable>,
    // The handles (Function, Module, Script) whose Ruby wrappers were disposed or
    // collected, for the next outermost request boundary to remove from their
    // registries (`forget_released_handles`). A wrapper's free may run on any
    // Ruby thread, outside any op, so all it can do is queue its id here.
    released: Mutex<Vec<Released>>,
    // Set with each push there, so the request boundary looks at the lock only
    // when there is something under it.
    handles_released: AtomicBool,
    // The extra realms disposed so far (ids are never reused), so any Context
    // wrapper of one — not only the one dispose was called on, a
    // DynamicImport#context's too — reads as disposed.
    disposed_realms: Mutex<std::collections::HashSet<i32>>,
    // Default per-eval/call timeout (ms); 0 = none. eval(timeout_ms:)'s explicit
    // value overrides it. Guards against an in-V8 infinite loop without a watchdog.
    default_timeout_ms: u64,
    // Per-isolate heap ceiling (bytes); 0 = V8's default ceiling. When set, the
    // isolate is created with this as V8's max heap; near_heap_limit_cb is registered
    // either way (against this ceiling when set, V8's default otherwise), so a runaway
    // is always catchable rather than a process abort. Core::run's OOM recovery resets
    // the ceiling after each OOM (to this when set, else V8's captured default — see
    // oom_initial_limit). Space-axis twin of default_timeout_ms.
    memory_limit: usize,
    // The watchdog (armed per timed op, fires TerminateExecution via the handle)
    // and its thread's join handle, held here so dispose/Drop — which run on the
    // owner thread with no scope — can stop and join it before the isolate drops.
    watchdog: Arc<WatchdogShared>,
    watchdog_join: Mutex<Option<std::thread::JoinHandle<()>>>,
}

// The V8 isolate (one per Isolate): lifecycle + the isolate-level ops
// (terminate, microtask checkpoint, dynamic import). eval/call/etc. live on
// Context, which an Isolate hands out (a v8::Context).
#[derive(TypedData)]
#[magnus(class = "RustyRacer::Isolate", mark)]
struct Isolate {
    core: Arc<Core>,
}

// A v8::Context (a realm): the default one (id 0, via Isolate#context) or an
// extra one (id >= 1, via Isolate#create_context). eval/call/attach/
// compile_module run here. Its own `disposed` is per-context; the Core's is
// isolate-level.
#[derive(TypedData)]
#[magnus(class = "RustyRacer::Context", mark)]
struct Context {
    core: Arc<Core>,
    id: i32,
    disposed: AtomicBool,
}

// A V8 startup blob. Built by running code in a throwaway isolate; consumed by
// Context.new(snapshot:). warmup! re-snapshots with extra code to pre-compile.
#[magnus::wrap(class = "RustyRacer::Snapshot")]
struct Snapshot {
    blob: RefCell<SnapshotBlob>,
}

// A startup blob's bytes, one copy for the Snapshot and every isolate booted from
// it: V8 reads them in place for as long as the isolate lives, and never writes.
// warmup! gives its Snapshot another blob and leaves this one to its isolates.
#[derive(Clone)]
struct SnapshotBlob(Arc<Vec<u8>>);

impl SnapshotBlob {
    fn new(bytes: Vec<u8>) -> Self {
        Self(Arc::new(bytes))
    }

    // The bytes as V8 takes them, borrowed.
    //
    // SAFETY: the 'static is a promise of the caller's — to hold a clone of this
    // blob until the StartupData, and any isolate made from it, are gone.
    unsafe fn startup_data(&self) -> v8::StartupData {
        let bytes: &'static [u8] =
            unsafe { std::slice::from_raw_parts(self.0.as_ptr(), self.0.len()) };
        v8::StartupData::from(bytes)
    }
}

// Context#compile_module result: a handle to a V8 module (by id).
#[derive(TypedData)]
#[magnus(class = "RustyRacer::Module", mark)]
struct JsModule {
    core: Arc<Core>,
    module_id: i32,
    disposed: AtomicBool,
    // Bytecode cache produced at compile (produce_cache:), and whether a
    // supplied cache was rejected — exposed as #cached_data / #cache_rejected?.
    cached_data: Option<Vec<u8>>,
    cache_rejected: bool,
}

// Context#compile result: a handle to a classic compiled script (by id).
#[derive(TypedData)]
#[magnus(class = "RustyRacer::Script", mark)]
struct Script {
    core: Arc<Core>,
    script_id: i32,
    disposed: AtomicBool,
    cached_data: Option<Vec<u8>>,
    cache_rejected: bool,
}

// Context#function result: a JS function resolved once, with its `this`, kept in
// FunctionReg by id — the realm it belongs to rides along so a call enters it
// without a lookup.
#[derive(TypedData)]
#[magnus(class = "RustyRacer::Function", mark)]
struct JsFunction {
    core: Arc<Core>,
    context_id: i32,
    function_id: u64,
    disposed: AtomicBool,
}

// An import() waiting for its host (dynamic_import_cb), handed to the
// Isolate's dynamic_import_handler: what was asked — the specifier, the import
// attributes, the referring script's name and host-defined value — and in
// which realm, until #resolve / #reject / #reject_with settles it (ImportReg
// keeps the promise). Let go of unsettled, the promise is let go of too.
#[derive(TypedData)]
#[magnus(class = "RustyRacer::DynamicImport", mark)]
struct DynamicImport {
    core: Arc<Core>,
    id: u64,
    context_id: i32,
    specifier: String,
    referrer: Option<String>,
    attributes: Vec<(String, String)>,
    host_defined: Option<JsVal>,
    settled: AtomicBool,
}

// The six wrappers that hold an Arc<Core> all mark the isolate's roots, because any
// one of them may be the last one reachable: Ruby code is free to keep only the
// Context a `Isolate#context` handed it, or only a Module, and the host fns must
// stay callable through it. Marking the same array five times costs nothing (the GC
// stops at an already-marked object); missing it once would free a live proc.
macro_rules! marks_core_roots {
    ($t:ty) => {
        impl DataTypeFunctions for $t {
            fn mark(&self, marker: &gc::Marker) {
                self.core.mark_roots(marker);
            }
        }
    };
}
marks_core_roots!(Isolate);
marks_core_roots!(Context);
marks_core_roots!(JsModule);
marks_core_roots!(Script);
marks_core_roots!(JsFunction);
marks_core_roots!(DynamicImport);

// Set true once V8 is initialized; Platform.set_flags! refuses after that
// (flags must be set before V8::initialize), like mini_racer's
// PlatformAlreadyInitialized.
static V8_INITED: AtomicBool = AtomicBool::new(false);

// The shared default platform, kept so ops can pump its foreground task queue (see
// `platform()` / op_pump_message_loop). V8 posts FinalizationRegistry cleanup — and other
// deferred foreground work — as platform tasks that only run when the embedder pumps the
// message loop; without a handle to the platform we could never drive them. The platform is
// process-global and thread-safe by V8's own contract (it is shared across every isolate on
// every owner thread), which is what makes the SharedRef sound to park in a `static`.
struct SharedPlatform(v8::SharedRef<v8::Platform>);
// SAFETY: v8's default platform is explicitly designed to be shared across isolates and their
// owner threads; PumpMessageLoop is called per-isolate on that isolate's owner thread. The
// SharedRef is a refcounted handle to that one shared object.
unsafe impl Send for SharedPlatform {}
unsafe impl Sync for SharedPlatform {}
static PLATFORM: std::sync::OnceLock<SharedPlatform> = std::sync::OnceLock::new();

// The shared platform, once V8 is initialized. `None` before init (no op can run then anyway).
pub(crate) fn platform() -> Option<&'static v8::SharedRef<v8::Platform>> {
    PLATFORM.get().map(|p| &p.0)
}

fn init_v8() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        STACK_DEBUG.store(
            std::env::var_os("RUSTY_RACER_STACK_DEBUG").is_some(),
            Ordering::Relaxed,
        );
        WATCHDOG_DEBUG.store(
            std::env::var_os("RUSTY_RACER_WATCHDOG_DEBUG").is_some(),
            Ordering::Relaxed,
        );
        // UNPROTECTED: the default platform puts V8's code and dispatch tables under a
        // memory protection key (where the CPU has them), which is only for threads
        // descended from the one that initialized V8. Isolates are built on any Ruby
        // thread, whichever came first; and under M:N (RUBY_MN_THREADS) a thread may
        // go on, wherever it gave the GVL up, on a native thread V8 has never run on,
        // where the first access is a SEGV. What is given up is a hardening against a
        // script that has corrupted V8's heap already.
        let platform = v8::new_unprotected_default_platform(0, false).make_shared();
        // Keep a handle before handing ownership to V8, so ops can pump the foreground task
        // queue (FinalizationRegistry cleanup etc.). make_shared yields a refcounted SharedRef;
        // clone one into the static and give the other to V8.
        let _ = PLATFORM.set(SharedPlatform(platform.clone()));
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
        V8_INITED.store(true, Ordering::SeqCst);
    });
}

// RustyRacer.cached_data_version_tag -> Integer (V8's CachedData version tag).
fn cached_data_version_tag() -> u32 {
    v8::script_compiler::cached_data_version_tag()
}

// RustyRacer::Platform.set_flags!(*flags, **kwargs): symbol/string -> --flag,
// hash entry -> --key=value. Must run before the first Isolate.new.
fn platform_set_flags(args: &[Value]) -> Result<(), Error> {
    let ruby = Ruby::get().unwrap();
    if V8_INITED.load(Ordering::SeqCst) {
        return Err(Error::new(
            err_class(&ruby, "PlatformAlreadyInitialized"),
            "the V8 platform is already initialized; set flags before the first Isolate.new",
        ));
    }
    let mut flags = String::new();
    for a in args {
        if let Ok(h) = RHash::try_convert(*a) {
            h.foreach(|k: Value, v: Value| {
                let ks = k.funcall::<_, _, String>("to_s", ())?;
                // A nil value means a bare boolean flag (--key), not --key=.
                if v.is_nil() {
                    flags.push_str(&format!(" --{ks}"));
                } else {
                    let vs = v.funcall::<_, _, String>("to_s", ())?;
                    flags.push_str(&format!(" --{ks}={vs}"));
                }
                Ok(magnus::r_hash::ForEach::Continue)
            })?;
        } else {
            let s = a.funcall::<_, _, String>("to_s", ())?;
            flags.push_str(&format!(" --{s}"));
        }
    }
    v8::V8::set_flags_from_string(flags.trim());
    Ok(())
}

// A globalThis.<host_namespace> member: drain the microtask queue inline.
// Self-contained native callback (no Ruby roundtrip).
fn drain_microtasks(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    // Drain every realm's queue (isolate-wide semantics), under the draining
    // guard so a microtask can't reset/dispose a realm mid-drain.
    checkpoint_draining(scope);
}

// NS.contextGlobal(id) -> the globalThis of context |id|. Cross-context
// access within the isolate is plain V8 (no security tokens configured), so
// this is the embedder's `iframe.contentWindow`: the frame realm's global,
// reachable from the parent realm. Throws on an unknown/disposed id.
fn context_global(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(id) = args.get(0).int32_value(scope) else {
        throw_js_error(scope, "contextGlobal expects a context id");
        return;
    };
    let realm = context_for(istate!(scope), id);
    match realm {
        Some(g) => {
            let context = v8::Local::new(scope, &g);
            rv.set(context.global(scope).into());
        }
        None => throw_js_error(scope, &format!("unknown context {id}")),
    }
}

// NS.hostObjectOf(id) -> the host object of context |id| (host_object), made
// there if it has none yet — for one realm's bindings to reach another's, as
// contextGlobal reaches its global. Only on a namespace that is itself on the
// host object (`host_namespace: '@…'`): a namespace on the global would hand
// every realm's host object to any script. Throws on an unknown/disposed id.
fn host_object_of(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(id) = args.get(0).int32_value(scope) else {
        throw_js_error(scope, "hostObjectOf expects a context id");
        return;
    };
    match context_for(istate!(scope), id) {
        Some(g) => {
            let context = v8::Local::new(scope, &g);
            let scope = &mut v8::ContextScope::new(scope, context);
            rv.set(host_object(scope).into());
        }
        None => throw_js_error(scope, &format!("unknown context {id}")),
    }
}

// NS.contextOf(value) -> the id of the context |value| was created in, or
// undefined for primitives and for objects whose context is no longer a live
// realm (e.g. it was reset away). Lets the embedder attribute a function or
// object to its frame.
fn context_of(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Ok(obj) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
        return; // primitive -> undefined
    };
    let Some(context) = obj.get_creation_context(scope) else {
        return;
    };
    if let Some(id) = id_of_context(scope, context) {
        rv.set(v8::Integer::new(scope, id).into());
    }
}

// NS.setPromiseRejectHandler(fn | null): register (or clear) the isolate-wide
// recorder that promise_reject_cb forwards V8's reject notifications to.
fn set_promise_reject_handler(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    match v8::Local::<v8::Function>::try_from(args.get(0)) {
        Ok(f) => {
            let cid = f
                .get_creation_context(scope)
                .and_then(|cx| id_of_context(scope, cx))
                .unwrap_or(0);
            let g = v8::Global::new(scope, f);
            istate!(scope).realms.promise_reject_handler = Some((cid, g));
        }
        Err(_) => {
            istate!(scope).realms.promise_reject_handler = None;
        }
    }
}

// NS.setImportMetaHandler(fn | null): register (or clear) the realm's handler
// import_meta_cb hands each of its modules' import.meta to, as it is first
// read — the realm whose namespace is called, whose global keeps it under a
// private key (import_meta_key), so it goes with the realm, a reset's included,
// and a realm init hook may set it before the realm is filed.
fn set_import_meta_handler(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let global = scope.get_current_context().global(scope);
    let key = import_meta_key(scope);
    match v8::Local::<v8::Function>::try_from(args.get(0)) {
        Ok(f) => global.set_private(scope, key, f.into()),
        Err(_) => global.delete_private(scope, key),
    };
}

// The private key a realm's global keeps its import-meta handler under.
fn import_meta_key<'s>(scope: &mut v8::PinScope<'s, '_>) -> v8::Local<'s, v8::Private> {
    let name = v8::String::new(scope, "rusty_racer:import_meta_handler").expect("a short string");
    v8::Private::for_api(scope, Some(name))
}

// NS.transferOut(arrayBufferOrView) -> a positive integer token, or 0 when the
// argument can't be zero-copy transferred so the caller falls back to a copy.
// Grabs the buffer's backing store, DETACHES the source (transfer semantics: its
// byteLength -> 0, like a structured-clone transfer list), and parks the store
// under the returned token. The bytes are untouched — only the source realm
// loses access. A view transfers its whole underlying ArrayBuffer.
//
// Returns 0 (copy fallback) for: a non-buffer argument; a non-detachable buffer
// (WebAssembly/asm.js memory); and a SharedArrayBuffer or SAB-backed view — a SAB
// is *shared*, not transferred (detaching it would be a category error), so it
// belongs to NS.shareOut, not here.
fn transfer_out(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let value = args.get(0);
    let ab = if value.is_array_buffer() {
        v8::Local::<v8::ArrayBuffer>::try_from(value).ok()
    } else if value.is_array_buffer_view() {
        v8::Local::<v8::ArrayBufferView>::try_from(value)
            .ok()
            .and_then(|view| view.buffer(scope))
    } else {
        None
    };
    // Only transfer what we can neuter: zero-copy sharing a buffer the source
    // realm keeps live would alias mutable memory across isolates. Caller copies.
    let Some(ab) = ab.filter(|ab| ab.is_detachable()) else {
        rv.set(v8::Number::new(scope, 0.0).into());
        return;
    };
    // Grab the store BEFORE detaching — detach severs the buffer from it; the
    // SharedRef then keeps the memory alive on its own via the atomic refcount.
    let store = ab.get_backing_store();
    // is_detachable() does NOT guarantee detach succeeds: a buffer carrying an
    // [[ArrayBufferDetachKey]] returns None here and stays live. Register only
    // once the source is genuinely neutered, else both realms would alias one
    // backing store. (rusty_racer sets no detach keys today, so this is belt-and-
    // braces against the safety invariant ever silently breaking.)
    if ab.detach(None) != Some(true) {
        rv.set(v8::Number::new(scope, 0.0).into());
        return;
    }
    let token = NEXT_TRANSFER_TOKEN.fetch_add(1, Ordering::Relaxed);
    transfer_registry().lock().unwrap().insert(
        token,
        SendBackingStore {
            store,
            shared: false,
        },
    );
    rv.set(v8::Number::new(scope, token as f64).into());
}

// NS.shareOut(sharedArrayBuffer) -> a positive integer token, or 0 for a
// non-SharedArrayBuffer argument (so the caller falls back to a copy). Unlike
// transferOut this does NOT detach: a SAB is *shared*, so the source realm keeps
// its live SAB and the recipient's shareIn'd SAB sees the same memory (Atomics
// work across them). Takes a bare SAB; for a SAB-backed view the caller passes
// view.buffer.
fn share_out(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Ok(sab) = v8::Local::<v8::SharedArrayBuffer>::try_from(args.get(0)) else {
        rv.set(v8::Number::new(scope, 0.0).into());
        return;
    };
    let store = sab.get_backing_store();
    let token = NEXT_TRANSFER_TOKEN.fetch_add(1, Ordering::Relaxed);
    transfer_registry().lock().unwrap().insert(
        token,
        SendBackingStore {
            store,
            shared: true,
        },
    );
    rv.set(v8::Number::new(scope, token as f64).into());
}

// Parse a transfer-token argument: a finite, integral JS number >= 1 (0 is the
// "not transferable" sentinel the *Out fns never issue, and tokens are f64-exact
// only up to 2^53). Rejects NaN / Infinity / fractional / negative / out-of-range
// values — which a bare `as u64` would truncate or saturate into a COLLISION with
// a live token, stealing an unrelated transfer — so a malformed token instead
// reads as "unknown" (transferIn -> undefined, transferDrop -> no-op). Must run
// before locking the registry: number_value can invoke a user valueOf/
// Symbol.toPrimitive, i.e. re-enter these callbacks.
fn transfer_token(scope: &mut v8::PinScope<'_, '_>, value: v8::Local<v8::Value>) -> Option<u64> {
    let n = value.number_value(scope)?;
    (n.is_finite() && n.fract() == 0.0 && (1.0..=9_007_199_254_740_992.0).contains(&n))
        .then_some(n as u64)
}

// Consume a token whose kind matches |want_shared| (a transfer token for
// transferIn, a share token for shareIn). Peeks the kind under the lock and only
// removes on a match, so a crossed import (transferIn of a share token, or vice
// versa) leaves the entry intact and reads as undefined instead of rebuilding the
// wrong buffer type over the memory.
fn take_store(token: u64, want_shared: bool) -> Option<v8::SharedRef<v8::BackingStore>> {
    let mut reg = transfer_registry().lock().unwrap();
    match reg.get(&token) {
        Some(e) if e.shared == want_shared => reg.remove(&token).map(|e| e.store),
        _ => None,
    }
}

// NS.transferIn(token) -> a fresh ArrayBuffer over the transferred backing store
// (no byte copy), or undefined for an unknown/crossed token (already imported, the
// message was dropped, or it was a share token). Consumes the token: the new
// buffer co-owns the store, so the registry's reference is released.
fn transfer_in(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(token) = transfer_token(scope, args.get(0)) else {
        return;
    };
    if let Some(store) = take_store(token, false) {
        rv.set(v8::ArrayBuffer::with_backing_store(scope, &store).into());
    }
}

// NS.shareIn(token) -> a fresh SharedArrayBuffer over the shared backing store
// (same memory as the source's SAB), or undefined for an unknown/crossed token.
fn share_in(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(token) = transfer_token(scope, args.get(0)) else {
        return;
    };
    if let Some(store) = take_store(token, true) {
        rv.set(v8::SharedArrayBuffer::with_backing_store(scope, &store).into());
    }
}

// NS.transferDrop(token): release a parked backing store (transfer OR share)
// WITHOUT importing it — for when the embedder discards a message whose buffer was
// exported. A no-op for an unknown token. Without this, an exported-but-never-
// imported buffer would pin its memory until process exit.
fn transfer_drop(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    if let Some(token) = transfer_token(scope, args.get(0)) {
        transfer_registry().lock().unwrap().remove(&token);
    }
}

// V8 calls this synchronously on promise rejections with no handler (and the
// later revocations when a handler IS added). Forwards
// (event, contextId, promise, reason) to the registered JS recorder — the
// contextId being the PROMISE's creation context, which is how the embedder
// attributes an unhandledrejection event to the right frame. Events mirror
// v8::PromiseRejectEvent: 0 = rejected with no handler, 1 = handler added
// after reject, 2 = reject after resolved, 3 = resolve after resolved.
unsafe extern "C" fn promise_reject_cb(message: v8::PromiseRejectMessage) {
    v8::callback_scope!(unsafe scope, &message);
    let handler = istate!(scope)
        .realms
        .promise_reject_handler
        .as_ref()
        .map(|(_, g)| g.clone());
    let Some(handler) = handler else { return };
    let promise = message.get_promise();
    let event = match message.get_event() {
        v8::PromiseRejectEvent::PromiseRejectWithNoHandler => 0,
        v8::PromiseRejectEvent::PromiseHandlerAddedAfterReject => 1,
        v8::PromiseRejectEvent::PromiseRejectAfterResolved => 2,
        v8::PromiseRejectEvent::PromiseResolveAfterResolved => 3,
    };
    let context_id = promise
        .get_creation_context(scope)
        .and_then(|cx| id_of_context(scope, cx));
    let handler = v8::Local::new(scope, &handler);
    // Run the recorder in ITS OWN context (it may differ from the rejecting
    // promise's).
    let Some(handler_context) = handler.get_creation_context(scope) else {
        return;
    };
    let scope = &mut v8::ContextScope::new(scope, handler_context);
    let event_arg: v8::Local<v8::Value> = v8::Integer::new(scope, event).into();
    let context_arg: v8::Local<v8::Value> = match context_id {
        Some(id) => v8::Integer::new(scope, id).into(),
        None => v8::undefined(scope).into(),
    };
    let reason: v8::Local<v8::Value> = message
        .get_value()
        .unwrap_or_else(|| v8::undefined(scope).into());
    let recv: v8::Local<v8::Value> = v8::undefined(scope).into();
    // The recorder must never break the script that happened to reject a
    // promise — swallow anything it THROWS. But a TerminateExecution (watchdog
    // timeout or Isolate#terminate, aimed at the surrounding script) is not an
    // ordinary throw: the TryCatch absorbs it too, so re-assert it after the
    // call, or the terminated outer script would resume unbounded.
    let terminated = {
        v8::tc_scope!(let tc, scope);
        let _ = handler.call(tc, recv, &[event_arg, context_arg, promise.into(), reason]);
        tc.has_terminated()
    };
    if terminated {
        scope.terminate_execution();
    }
}

// Build a fresh v8::Context and install the host namespace (from STATE) into
// it — the single definition of "a realm of this isolate", shared by boot,
// reset and create_context so realms can't drift apart. Returns the context
// Global AND its dedicated microtask queue; the caller owns the queue in
// V8State alongside the context (see V8State::queues for why per-realm).
// An embedder-supplied hook run in every realm just after the host namespace is
// installed, with the fresh realm's scope and context. Set once (OnceLock) by an
// embedder that links rusty_racer as a library; None for standalone gem use. A
// plain fn pointer so it stays Send + Sync with no allocation. It runs WITHOUT the
// GVL for every realm, an isolate's first included, and on several threads at once
// where they build isolates: it must touch nothing of Ruby's.
pub type RealmInitHook = fn(&mut v8::PinScope<'_, '_, ()>, &v8::Global<v8::Context>, i32);
static REALM_INIT_HOOK: std::sync::OnceLock<RealmInitHook> = std::sync::OnceLock::new();

// Register the per-realm init hook. Idempotent-ish: the first call wins (later
// calls are ignored), which suits a single embedder wiring it once at boot.
pub fn set_realm_init_hook(hook: RealmInitHook) {
    let _ = REALM_INIT_HOOK.set(hook);
}

// The HOST OBJECT of the realm |scope| has entered: an object of the realm's,
// with no prototype, that no property of any global holds — the realm's global
// keeps it under a private key, which no script can name — so the host and the
// realm's own bindings share it and a page's script neither reads, calls nor
// replaces what it holds. A path that begins `@` starts from it rather than from
// the global: `attach('@x.y', proc)` puts a host function there,
// `Context#function('@x.y')` / `#call('@x.y')` find one there, `host_namespace:
// '@NS'` installs the namespace there, `evaluate(report: '@r')` reports to one
// there; and `RustyRacer::HOST_OBJECT`, as an argument crossing into JS, is this
// object — how the bindings are handed it, where an embedder's realm init hook
// (which calls this) does not hand it over itself. Made as it is first asked
// for, so a realm that never uses it carries none.
//
// The private key lives with the global, so the object goes with its realm: a
// reset or a disposal needs nothing of it, and no context slot is used (see
// id_of_context for why realms keep none).
pub fn host_object<'s>(scope: &mut v8::PinScope<'s, '_>) -> v8::Local<'s, v8::Object> {
    if let Some(object) = existing_host_object(scope) {
        return object;
    }
    let object = null_prototype_object(scope);
    let global = scope.get_current_context().global(scope);
    let key = host_object_key(scope);
    global.set_private(scope, key, object.into());
    object
}

// The current realm's host object if it has made one yet, without making it.
pub(crate) fn existing_host_object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
) -> Option<v8::Local<'s, v8::Object>> {
    let global = scope.get_current_context().global(scope);
    let key = host_object_key(scope);
    v8::Local::<v8::Object>::try_from(global.get_private(scope, key)?).ok()
}

// The private key a global holds its host object under: an API private, so it
// is one key per isolate whoever asks — the binding's own isolates keep it
// (V8State::host_key) rather than looking it up by name at every use.
fn host_object_key<'s>(scope: &mut v8::PinScope<'s, '_>) -> v8::Local<'s, v8::Private> {
    let kept = scope
        .get_slot::<IsolateState>()
        .and_then(|state| state.realms.host_key.clone());
    if let Some(key) = kept {
        return v8::Local::new(scope, &key);
    }
    let name = v8::String::new(scope, "rusty_racer:host_object").expect("a short string");
    let key = v8::Private::for_api(scope, Some(name));
    let kept = v8::Global::new(scope, key);
    if let Some(state) = scope.get_slot_mut::<IsolateState>() {
        state.realms.host_key = Some(kept);
    }
    key
}

// An object of the current realm with no prototype: a read of a name it lacks
// ends there, never in an Object.prototype a page may have put a getter on.
fn null_prototype_object<'s>(scope: &mut v8::PinScope<'s, '_>) -> v8::Local<'s, v8::Object> {
    let null = v8::null(scope).into();
    v8::Object::with_prototype_and_properties(scope, null, &[], &[])
}

// Where a path starts, and the rest of it: `@a.b` is the host object's `a.b`, any
// other path the global's.
pub(crate) fn path_root<'s, 'p>(
    scope: &mut v8::PinScope<'s, '_>,
    path: &'p str,
) -> (v8::Local<'s, v8::Object>, &'p str, bool) {
    match path.strip_prefix('@') {
        Some(rest) => (host_object(scope), rest, true),
        None => (scope.get_current_context().global(scope), path, false),
    }
}

// One segment of a path read off |holder|: an ordinary [[Get]] on the global's
// side; on the host object's (|hidden|), its OWN property alone — undefined
// where it has none, so no prototype of an object along the way (Object's, a
// function's) is ever consulted, and a getter a page put there neither sees
// the walk nor hands it an object of the page's. None when the read threw.
pub(crate) fn path_segment<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    holder: v8::Local<v8::Object>,
    key: v8::Local<v8::String>,
    hidden: bool,
) -> Option<v8::Local<'s, v8::Value>> {
    if hidden && !holder.has_own_property(scope, key.into())? {
        return Some(v8::undefined(scope).into());
    }
    holder.get(scope, key.into())
}

fn new_realm(
    scope: &mut v8::PinScope<'_, '_, ()>,
    context_id: i32,
) -> (v8::Global<v8::Context>, v8::UniqueRef<v8::MicrotaskQueue>) {
    // Explicit policy like the isolate's: rusty drives every drain by hand
    // (auto_drain / NS.drainMicrotasks), so V8 must never auto-run this queue.
    let mut queue = v8::MicrotaskQueue::new(scope, v8::MicrotasksPolicy::Explicit);
    let fresh = {
        let context = v8::Context::new(
            scope,
            v8::ContextOptions {
                microtask_queue: Some(&mut *queue as *mut _),
                ..Default::default()
            },
        );
        v8::Global::new(scope, context)
    };
    // DESIGN DECISION: every realm of an isolate shares ONE security token, so
    // they are all mutually same-origin — the model is "a group of same-origin
    // frames sharing one heap", and NS.contextGlobal gives full cross-realm
    // access exactly as same-origin `iframe.contentWindow` does. (By default V8
    // gives each context a distinct token, which would make every cross-realm
    // access fail its check.)
    //
    // This is the right model for an embedder that treats all frames as one
    // trust domain. It is NOT a security boundary between realms: same-isolate
    // V8 contexts never are, and here it is deliberately wide open.
    //
    // To distinguish origins (real cross-origin iframes), this is the extension
    // point: give each realm a token derived from its origin (e.g. a per-origin
    // String) instead of the shared one, so cross-origin access fails the check.
    // Note: V8's token only does same-origin(full) vs cross-origin(deny). HTML's
    // cross-origin allowlist (location/postMessage/...) needs AccessCheckCallback,
    // which rusty_v8 v150 does not expose — that would need new FFI.
    {
        let context = v8::Local::new(scope, &fresh);
        let token = istate!(scope).realms.security_token.clone();
        let token: v8::Local<v8::Value> = match token {
            Some(t) => v8::Local::new(scope, &t),
            None => {
                let t: v8::Local<v8::Value> = v8::String::new(scope, "rusty_racer")
                    .map(|s| s.into())
                    .unwrap_or_else(|| v8::undefined(scope).into());
                let g = v8::Global::new(scope, t);
                istate!(scope).realms.security_token = Some(g);
                t
            }
        };
        context.set_security_token(token);
    }
    let host_namespace = istate!(scope).realms.host_namespace.clone();
    if let Some(name) = host_namespace {
        install_host_namespace(scope, &fresh, &name);
    }
    // Generic, DOM-agnostic extension seam: an embedder that links rusty_racer as a
    // library can register one hook (set_realm_init_hook) to run native setup in
    // every realm — including frame realms the engine creates internally. This is
    // how capybara-simulated installs its native DOM without rusty_racer knowing
    // anything about a DOM. Extension state lives in the embedder's OWN typed
    // isolate slot (rusty_v8 slots are keyed by TypeId), never in IsolateState.
    if let Some(hook) = REALM_INIT_HOOK.get() {
        hook(scope, &fresh, context_id);
    }
    (fresh, queue)
}

// Tear down every realm parked in `retiring` (by reset/dispose): repoint each old
// context at the graveyard queue, then free the old queues (discarding their
// pending microtasks — the leak fix). MUST run with NO context entered, because
// Context::SetMicrotaskQueue requires it — so the only caller is the OUTERMOST
// service_request, after its op (and all nested ones) have unwound their
// ContextScopes. A no-op when nothing is retired.
fn flush_retiring(scope: &mut v8::PinScope<'_, '_, ()>) {
    if istate!(scope).realms.retiring.is_empty() {
        return;
    }
    let graveyard: *const v8::MicrotaskQueue = match istate!(scope).realms.graveyard_queue.as_ref()
    {
        Some(q) => &**q as *const _,
        // The graveyard is created at boot and never cleared, so with entries
        // waiting this is unreachable; assert so a future refactor that defers its
        // creation fails loudly instead of silently stranding `retiring` (which
        // would quietly resurrect the whole-realm leak). Bail without taking the
        // list, so nothing is lost if it somehow happens in release.
        None => {
            debug_assert!(false, "graveyard queue missing while realms are retiring");
            return;
        }
    };
    let retiring = std::mem::take(&mut istate!(scope).realms.retiring);
    for (ctx, _queue) in &retiring {
        let local = v8::Local::new(scope, ctx);
        // SAFETY: the graveyard queue is owned by V8State for the isolate's whole
        // life, so the pointer is valid for this set_microtask_queue call. Repoint
        // BEFORE the queues drop below, so a cross-realm reference that keeps `ctx`
        // alive can't be left holding a freed queue.
        local.set_microtask_queue(unsafe { &*graveyard });
    }
    // Dropping `retiring` here frees each old queue (and its now-discarded pending
    // microtasks) and each old context Global. Every context was just repointed to
    // the graveyard, so no live context holds a freed queue pointer.
    drop(retiring);
}

// Inject globalThis.<name> = { drainMicrotasks, ... } into a context — or, for
// an `@name`, put it on the realm's host object instead, with no prototype, where
// only the host and the realm's bindings reach it, and with one member more
// there: hostObjectOf(id), another realm's host object. Re-run on reset_realm so the
// fresh realm keeps the namespace. Takes a scope (not the isolate) so
// service_request can call it from nested servicing too.
fn install_host_namespace(
    scope: &mut v8::PinScope<'_, '_, ()>,
    ctx: &v8::Global<v8::Context>,
    name: &str,
) {
    v8::scope!(let scope, &mut *scope);
    let context = v8::Local::new(scope, ctx);
    let scope = &mut v8::ContextScope::new(scope, context);
    let (holder, name, hidden) = path_root(scope, name);
    let ns = if hidden {
        null_prototype_object(scope)
    } else {
        v8::Object::new(scope)
    };
    let members: [(&str, Option<v8::Local<v8::Function>>); 10] = [
        (
            "drainMicrotasks",
            v8::Function::new(scope, drain_microtasks),
        ),
        ("contextGlobal", v8::Function::new(scope, context_global)),
        ("contextOf", v8::Function::new(scope, context_of)),
        (
            "setPromiseRejectHandler",
            v8::Function::new(scope, set_promise_reject_handler),
        ),
        (
            "setImportMetaHandler",
            v8::Function::new(scope, set_import_meta_handler),
        ),
        ("transferOut", v8::Function::new(scope, transfer_out)),
        ("transferIn", v8::Function::new(scope, transfer_in)),
        ("shareOut", v8::Function::new(scope, share_out)),
        ("shareIn", v8::Function::new(scope, share_in)),
        ("transferDrop", v8::Function::new(scope, transfer_drop)),
    ];
    let hidden_members: &[(&str, Option<v8::Local<v8::Function>>)] = if hidden {
        &[("hostObjectOf", v8::Function::new(scope, host_object_of))]
    } else {
        &[]
    };
    for (member, function) in members.into_iter().chain(hidden_members.iter().copied()) {
        if let (Some(f), Some(k)) = (function, v8::String::new(scope, member)) {
            ns.create_data_property(scope, k.into(), f.into());
        }
    }
    if let Some(key) = v8::String::new(scope, name) {
        holder.create_data_property(scope, key.into(), ns.into());
    }
}

// Set |function| at the dotted property path |name| on the global, creating
// intermediate plain objects as needed — so attach("MiniRacer.foo", ...) lands
// under the namespace whether or not globalThis.MiniRacer already exists, while
// a bare "foo" still attaches on the global. An `@` path lands on the realm's
// host object instead: walked through own properties alone (path_segment), its
// missing intermediates made with no prototype, and every property DEFINED
// there — nothing a page's script left on a prototype runs or is written to.
fn attach_at_path(
    scope: &mut v8::PinScope<'_, '_>,
    name: &str,
    function: v8::Local<v8::Function>,
) -> Result<JsVal, VmError> {
    let (mut holder, path, hidden) = path_root(scope, name);
    let mut parts: Vec<&str> = path.split('.').collect();
    let leaf = parts
        .pop()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| VmError::Runtime(format!("invalid attach name `{name}`")))?;
    // Make a property of |holder|: defined on the host object's side, assigned on
    // the global's (as attach always has, so an accessor there still sees it).
    let put = |scope: &mut v8::PinScope<'_, '_>,
               holder: v8::Local<v8::Object>,
               key: v8::Local<v8::String>,
               value: v8::Local<v8::Value>| {
        if hidden {
            holder.create_data_property(scope, key.into(), value)
        } else {
            holder.set(scope, key.into(), value)
        }
    };
    for part in parts {
        if part.is_empty() {
            return Err(VmError::Runtime(format!("invalid attach name `{name}`")));
        }
        let key = v8::String::new(scope, part)
            .ok_or_else(|| VmError::Runtime("name too large".into()))?;
        holder = match path_segment(scope, holder, key, hidden) {
            Some(v) if v.is_object() => v8::Local::<v8::Object>::try_from(v).unwrap(),
            // Don't clobber an existing non-object (e.g. a primitive global that
            // collides with the namespace name) — fail loudly instead.
            Some(v) if !v.is_undefined() && !v.is_null() => {
                return Err(VmError::Runtime(format!(
                    "`{name}`: `{part}` exists and is not an object"
                )));
            }
            _ => {
                let obj = if hidden {
                    null_prototype_object(scope)
                } else {
                    v8::Object::new(scope)
                };
                if put(scope, holder, key, obj.into()) != Some(true) {
                    return Err(VmError::Runtime(format!(
                        "`{name}`: cannot create `{part}`"
                    )));
                }
                obj
            }
        };
    }
    let key =
        v8::String::new(scope, leaf).ok_or_else(|| VmError::Runtime("name too large".into()))?;
    if put(scope, holder, key, function.into()) != Some(true) {
        return Err(VmError::Runtime(format!(
            "`{name}`: target is not writable/extensible"
        )));
    }
    Ok(JsVal::Undefined)
}

// Build a startup blob by running |code| in a throwaway isolate and snapshotting
// a default context. Runs entirely on the calling (Ruby) thread: the
// OwnedIsolate is a local, never stored in a Send wrapper, so the !Send dedicated
// -thread rule doesn't apply. |base| warms an existing blob further.
//
// |warmup| selects V8's WarmUpSnapshotDataBlob contract: |code| runs in a
// THROWAWAY context — the point is filling the isolate's compilation cache —
// and a FRESH context becomes the blob's default, so no heap state from the
// warmup run is baked in (only the compiled code survives, via
// FunctionCodeHandling::Keep). Without |warmup|, the context |code| ran in IS
// the default: Snapshot.new deliberately bakes its globals.
//
// NB: unlike Eval there is no watchdog here and the GVL is held throughout, so
// |code| must be trusted setup — an infinite loop would freeze the whole Ruby
// VM. Snapshot/warmup code is author-controlled, so that's an accepted tradeoff.
fn build_snapshot(
    code: &str,
    base: Option<&SnapshotBlob>,
    warmup: bool,
) -> Result<SnapshotBlob, String> {
    init_v8();
    let mut creator = match base {
        Some(blob) => v8::Isolate::snapshot_creator_from_existing_snapshot(
            // SAFETY: the creator is consumed below, within |base|'s borrow.
            unsafe { blob.startup_data() },
            None,
            None,
        ),
        None => v8::Isolate::snapshot_creator(None, None),
    };
    let mut err: Option<String> = None;
    {
        v8::scope!(let scope, &mut creator);
        let context = v8::Context::new(scope, Default::default());
        {
            let cscope = &mut v8::ContextScope::new(scope, context);
            if !code.is_empty()
                && let Err(e) = run_source(
                    cscope,
                    code,
                    if warmup { "<warmup>" } else { "<snapshot>" },
                    // Snapshot/warmup code runs for its EFFECT (the heap it
                    // leaves behind); nothing reads its completion value, so
                    // don't marshal it — a bundle ending in an expression must
                    // not fail the snapshot over a value no one wants.
                    Completion::Void,
                )
            {
                err = Some(match e {
                    VmError::Parse(m, _) | VmError::Runtime(m) | VmError::Disposed(m) => m,
                    VmError::JsError { message, .. } => message,
                    VmError::Terminated => "snapshot code was terminated".to_string(),
                    // Unreachable: the snapshot-creator is a separate isolate
                    // that never registers near_heap_limit_cb.
                    VmError::OutOfMemory => "snapshot code ran out of memory".to_string(),
                });
            }
        }
        // Mark the context to deserialize on boot (after the ContextScope is
        // dropped, like denoland/rusty_v8's snapshot path): the one |code|
        // mutated for a plain snapshot, a fresh one for a warmup.
        if warmup {
            let fresh = v8::Context::new(scope, Default::default());
            scope.set_default_context(fresh);
        } else {
            scope.set_default_context(context);
        }
    }
    // create_blob MUST run before the creator is dropped (rusty_v8 panics
    // otherwise), even when the user code failed — so consume it first, then
    // surface the error.
    let blob = creator.create_blob(v8::FunctionCodeHandling::Keep);
    if let Some(e) = err {
        return Err(e);
    }
    blob.map(|d| SnapshotBlob::new(d.to_vec()))
        .ok_or_else(|| "snapshot creation failed".to_string())
}

// An isolate as `build` leaves it: booted, exited, and not yet any Core's.
struct BuiltIsolate {
    isolate: RegisteredIsolate,
    iso_ptr: IsoPtr,
    handle: v8::IsolateHandle,
    watchdog: Arc<WatchdogShared>,
    watchdog_join: std::thread::JoinHandle<()>,
    scan_start_field: usize,
}

impl BuiltIsolate {
    // Create the isolate, boot its main realm and exit it again. Runs WITHOUT the GVL
    // (see Isolate::new), so nothing here, the embedder's realm hook included, may
    // touch Ruby — and on one native thread from V8's enter to its exit. The isolate
    // goes on top of whatever this thread has entered (Isolate.new inside another
    // isolate's host callback) and comes off it again.
    fn build(
        host_namespace: Option<String>,
        snapshot: Option<SnapshotBlob>,
        memory_limit: usize,
        explicit_microtasks: bool,
    ) -> Self {
        // A snapshot blob bakes globalThis state in: the first Context::new (in
        // new_realm below) deserializes that default context for free.
        let mut create_params = match &snapshot {
            // SAFETY: |snapshot| outlives the isolate — here as the parameter, dropped
            // after every local; then beside it in its RegisteredIsolate.
            Some(blob) => v8::CreateParams::default().snapshot_blob(unsafe { blob.startup_data() }),
            None => Default::default(),
        };
        // Cap V8's heap at the configured limit so its near-heap-limit callback
        // fires as the script approaches it (initial 0 = V8's default initial heap).
        // With no explicit limit the callback is still registered below, against
        // V8's own default ceiling, so a runaway raises instead of aborting.
        if memory_limit > 0 {
            create_params = create_params.heap_limits(0, memory_limit);
        }
        let mut isolate = v8::Isolate::new(create_params);
        // Always Explicit at the V8 level; the binding performs the kAuto
        // end-of-script drain itself (auto_drain) so it stays inside the
        // request's watchdog bracket and honours TerminateExecution. The
        // :auto/:explicit distinction lives in auto_microtasks (read by
        // auto_drain).
        isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
        // JS import() routes here; rejects unless a dynamic_import_handler is set.
        isolate.set_host_import_module_dynamically_callback(dynamic_import_cb);
        // Fills import.meta.url (the module's compile-time filename) on first access.
        isolate.set_host_initialize_import_meta_object_callback(import_meta_cb);
        // Unhandled-rejection notifications route to the JS recorder, if one was
        // registered via NS.setPromiseRejectHandler (no-op otherwise).
        isolate.set_promise_reject_callback(promise_reject_cb);
        // Per-isolate state lives in the isolate's embedder slot (reached anywhere
        // via istate!(scope)). Seed it; keep a clone of the watchdog Arc so
        // dispose/Drop (which have no scope) can stop + join the thread.
        let state = IsolateState::new(host_namespace, !explicit_microtasks);
        let watchdog = Arc::clone(&state.watchdog);
        isolate.set_slot(state);
        // Boot the main realm (id 0) into the slot. new_realm reads the host
        // namespace from the slot (seeded above).
        {
            v8::scope!(let scope, &mut isolate);
            let (main_context, main_queue) = new_realm(scope, 0);
            istate!(scope).realms.main_context = Some(main_context);
            istate!(scope).realms.main_queue = Some(main_queue);
            // The shared graveyard for retired realms' contexts (see V8State).
            let graveyard = v8::MicrotaskQueue::new(scope, v8::MicrotasksPolicy::Explicit);
            istate!(scope).realms.graveyard_queue = Some(graveyard);
        }
        // Box the OwnedIsolate so it has a STABLE address, then capture a raw ptr
        // INTO the box (a `&mut Isolate` is `&mut NonNull<RealIsolate>`, pointing
        // at the cxx_isolate field — so it must not move). Moving the Box into the
        // registry moves only the 8-byte pointer; the boxed OwnedIsolate stays put.
        let mut boxed = Box::new(isolate);
        let iso_ptr = IsoPtr(&mut **boxed as *mut v8::Isolate);
        // Arm the heap-limit callback now that iso_ptr is stable: the callback's
        // data IS this ptr (it reads the slot's oom_fired and terminates through
        // it), and Core::run resets the ceiling through the same ptr on recovery.
        // Registered unconditionally — with memory_limit it guards that ceiling,
        // without one it guards V8's default ceiling (catchable, not a process abort).
        boxed.add_near_heap_limit_callback(near_heap_limit_cb, iso_ptr.0 as *mut c_void);
        // Wire the watchdog's interrupt target now that iso_ptr is stable: on a
        // timeout the loop requests an interrupt against this ptr to capture the JS
        // stack on the isolate thread before terminating (see timeout_interrupt).
        watchdog.set_iso_ptr(iso_ptr.0 as *mut c_void);
        let handle = boxed.thread_safe_handle();
        // Started once nothing but the spawn itself is left to panic: an unwind
        // drops the isolate, but would leave the thread waiting for good.
        let watchdog_join = {
            let shared = Arc::clone(&watchdog);
            let handle = handle.clone();
            std::thread::spawn(move || watchdog_loop(shared, handle))
        };
        // Discover V8's conservative-GC-scan stack_start field once now, while the
        // isolate is still ENTERED (so Heap/Stack are reachable and Enter has set
        // the field to the native top, which the discovery verifies against). 0 if
        // it can't be confirmed — the fiber scan-start override then stays off.
        let real_isolate = unsafe { *(iso_ptr.0 as *const *mut c_void) };
        let scan_start_field = discover_scan_start_field(real_isolate);
        // v8::Isolate::new ENTERED the isolate (and the boot above needed it).
        // EXIT it now: with several isolates created/disposed on one thread in
        // any order, keeping each entered for life would break V8's LIFO
        // enter/exit stack (an out-of-order drop aborts). Instead each op enters
        // around its run (Core::run) and teardown re-enters just before drop.
        unsafe { (*iso_ptr.0).exit() };
        BuiltIsolate {
            isolate: RegisteredIsolate {
                _isolate: boxed,
                _snapshot: snapshot,
            },
            iso_ptr,
            handle,
            watchdog,
            watchdog_join,
            scan_start_field,
        }
    }
}

impl Isolate {
    // Build the isolate ON THIS (the calling Ruby) thread — no dedicated V8
    // thread. The OwnedIsolate moves into the ISOLATES registry; Core keeps its id
    // + a stable raw ptr so `run` can open scopes on it. The isolate is
    // thread-bound from here on (every op asserts the owner thread).
    fn new(
        ruby: &Ruby,
        host_namespace: Option<String>,
        snapshot: Option<magnus::typed_data::Obj<Snapshot>>,
        timeout_ms: u64,
        memory_limit: usize,
        explicit_microtasks: bool,
    ) -> Result<magnus::typed_data::Obj<Self>, Error> {
        init_v8();
        // Of Ruby's nothing goes into the build but copies: the blob is a shared
        // hold on bytes of Rust's own, whatever becomes of the Snapshot meanwhile.
        let snapshot = snapshot.map(|s| s.blob.borrow().clone());
        // The build runs with the GVL RELEASED, as an op does (Core::run): booting
        // from a large snapshot takes milliseconds, which are other Ruby threads'.
        // A panic is caught before it can unwind through the extern "C" trampoline.
        let (built, interrupted) = without_gvl(|| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                BuiltIsolate::build(host_namespace, snapshot, memory_limit, explicit_microtasks)
            }))
            .ok()
        });
        let Some(built) = built.flatten() else {
            interrupted?;
            return Err(Error::new(
                err_class(ruby, "InternalError"),
                "internal error: building the isolate panicked",
            ));
        };
        let BuiltIsolate {
            isolate,
            iso_ptr,
            handle,
            watchdog,
            watchdog_join,
            scan_start_field,
        } = built;
        let iso_id = NEXT_ISOLATE_ID.fetch_add(1, Ordering::SeqCst);
        isolates().lock().unwrap().insert(iso_id, isolate);
        // Root the owner Thread VALUE so its address can't be reused while this
        // isolate lives (see RootedThread); the raw VALUE backs the fast per-op
        // owner check.
        use magnus::rb_sys::{AsRawValue, FromRawValue};
        let owner_thread = unsafe { Value::from_raw(rb_sys::rb_thread_current()) };
        // The roots array (see ROOT_IMPORT_HANDLER): created empty, grown by the
        // first attach. Nothing roots it — the wrappers mark it, so it lives
        // exactly as long as this isolate is reachable from Ruby.
        let roots = ruby.ary_new();
        let core = Arc::new_cyclic(|me| Core {
            me: me.clone(),
            shared: Mutex::new(Shared {
                handle,
                disposed: false,
            }),
            iso_id,
            owner: owner_thread.as_raw() as usize,
            _owner_root: RootedThread(BoxValue::new(owner_thread)),
            iso_ptr,
            scan_start_field,
            installed_stack_limit: std::sync::atomic::AtomicUsize::new(0),
            depth: std::sync::atomic::AtomicU32::new(0),
            held: std::sync::atomic::AtomicU32::new(0),
            roots: Opaque::from(roots),
            procs: Mutex::new(ProcTable::default()),
            released: Mutex::new(Vec::new()),
            handles_released: AtomicBool::new(false),
            disposed_realms: Mutex::new(std::collections::HashSet::new()),
            default_timeout_ms: timeout_ms,
            memory_limit,
            watchdog,
            watchdog_join: Mutex::new(Some(watchdog_join)),
        });
        // Wire the slot's back-pointer now that the Arc exists, so a V8 callback
        // (host fn / module resolver), which holds only a scope, can reach Core.
        // Pure slot access — no V8 handles — so reach it through the raw ptr.
        istate!(unsafe { &mut *core.iso_ptr.0 }).core_ptr = Arc::as_ptr(&core);
        // An interrupt that came during the build is raised now that the isolate has a
        // Core, whose drop disposes it.
        interrupted?;
        // Wrap HERE rather than returning `Self` for magnus to wrap after this frame is
        // gone: wrapping allocates, and until the wrapper exists the roots array is
        // referenced only from the Arc<Core>'s malloc'd block, which Ruby does not scan.
        // `black_box` keeps the local VALUE live across that allocation — where the
        // conservative stack scan does reach it.
        let wrapped = ruby.obj_wrap(Isolate { core });
        std::hint::black_box(roots);
        Ok(wrapped)
    }
}

impl Core {
    // Run ONE op in-thread on the owner isolate and return its terminal reply.
    // Opens a scope on the isolate — a fresh HandleScope at the top level, or,
    // when re-entered from inside a host callback (depth > 0), a CallbackScope
    // onto the ambient one — and runs `service_request` with the GVL RELEASED,
    // so other Ruby threads proceed and a host callback can reacquire the GVL
    // (with_gvl) to run its proc. The reply is service_request's return value
    // (no channel). Asserts the owner thread (a foreign-thread use would SEGV).
    // Refuse an op that must not touch the isolate: from a foreign Ruby thread
    // (M:N moves a Ruby thread across native threads, so we bind by the RUBY
    // thread, not a native ThreadId — a different Ruby thread means concurrent
    // use of a !Locker isolate) or after disposal. Callers that reach the
    // isolate (slot or scope) MUST pass this first.
    fn ensure_owner_and_live(&self, ruby: &Ruby) -> Result<(), Error> {
        if current_ruby_thread() != self.owner {
            return Err(Error::new(
                err_class(ruby, "WrongThreadError"),
                "isolate used from a thread other than the one that created it \
                 (an isolate is thread-confined; only #terminate is thread-safe)",
            ));
        }
        if self.shared.lock().unwrap().disposed {
            return Err(Error::new(
                err_class(ruby, "DisposedError"),
                "disposed context",
            ));
        }
        Ok(())
    }

    fn run(&self, ruby: &Ruby, request: Request) -> Result<VmReply, Error> {
        let (reply, interrupted) = self.run_held(ruby, request)?;
        interrupted?;
        Ok(reply.expect("an operation nothing interrupted has a reply"))
    }

    // `run` for a caller with something of its own to settle before an interrupt goes
    // on: that beside the reply, which is None only where the interrupt came before
    // the op began (see without_gvl). The outer Err is an op refused, or panicked.
    #[allow(clippy::type_complexity)]
    fn run_held(
        &self,
        ruby: &Ruby,
        request: Request,
    ) -> Result<(Option<VmReply>, Result<(), Error>), Error> {
        self.ensure_owner_and_live(ruby)?;
        let iso = self.iso_ptr.0;
        // Until the GVL is back: a trap handler may run as it is given up and as it is
        // taken back, and its Isolate#dispose has to be refused — before the op it would
        // free the isolate about to be entered, after it the slot our callers have yet
        // to read (peek_timeout_backtrace, swap_instantiate).
        self.held.fetch_add(1, Ordering::SeqCst);
        // EVERYTHING that touches V8 — enter, the scope, the JS run, the scope
        // drop, exit — happens inside ONE without_gvl, hence on ONE native thread
        // with no GVL boundary in between: M:N could otherwise migrate us to a
        // different native thread on GVL re-acquire, and V8's enter/exit and
        // HandleScope are native-thread-bound. Between ops the isolate is exited,
        // so the next op (possibly on another native thread) just re-enters.
        //
        // service_request runs under catch_unwind: a Rust panic (a bug — a bad
        // unwrap, an OOM in marshalling) would otherwise unwind through the
        // without_gvl extern "C" trampoline and ABORT the whole Ruby VM. Catching
        // it here keeps enter/exit + depth balanced (None below) and lets run()
        // poison the isolate and raise instead of crashing the process.
        use std::panic::AssertUnwindSafe;
        let (reply, interrupted) = without_gvl(|| {
            let depth = self.depth.fetch_add(1, Ordering::SeqCst);
            // Drop any prior timeout's captured stack at the START of an OUTERMOST op,
            // so it can't leak onto this op's error. Cleared only at depth 0 (not for
            // nested ops) on purpose: a nested timeout's terminate is isolate-global
            // and tears down the whole op stack, so EVERY frame's error (nested and the
            // escalated outer one) should surface the same culprit — reply_value peeks
            // (clones) rather than takes, leaving it readable for the outer frame until
            // the next outermost op clears it here.
            if depth == 0 {
                istate!(unsafe { &mut *iso }).timeout_backtrace = None;
            }
            // iso_ptr is *mut v8::Isolate = *mut NonNull<RealIsolate>; the raw
            // v8::Isolate* the C++ entry points want is that NonNull's value.
            let real_isolate = unsafe { *(iso as *const *mut c_void) };
            // Whether this op has to ENTER the isolate itself. At depth 0 always:
            // between ops the isolate is exited, so each op enters around its run.
            //
            // A re-entrant op (a host callback or module resolver, having
            // reacquired the GVL to run a proc that issued this op, is on the V8
            // stack) USUALLY does not: the JS on the stack belongs to THIS
            // isolate, which is therefore already entered on THIS native thread,
            // and we bootstrap onto the ambient HandleScope instead.
            //
            // But an embedder driving MANY isolates (e.g. capybara-simulated's
            // windows) can interleave them: a host callback on isolate A runs
            // Ruby that evals isolate B, whose own callback re-enters A. Now A is
            // on the V8 stack (depth > 0) yet B — not A — is the isolate
            // CURRENTLY entered on this thread, so bootstrapping a scope on A and
            // opening a ContextScope would trip V8's "scope and Context do not
            // belong to the same Isolate" panic (it checks the scope's isolate
            // against Isolate::GetCurrent()). Detect that case and properly enter
            // A on top of B, restoring B on exit.
            let entered = depth == 0 || real_isolate != current_real_isolate();
            // Snapshot the ENCLOSING op's conservative-GC-scan start BEFORE
            // entering: Isolate::Enter re-points it at the native top, so reading
            // it afterwards would hand StackScope the clobbered value to
            // "restore" — stranding an enclosing FIBER op with a start on the
            // native stack, whose next GC walks off the fiber's mapped top and
            // SEGVs. None at depth 0, where the value in the field belongs to the
            // previous, already-finished op and so is nothing to preserve.
            let scan_start_field = self.scan_start_field;
            let enclosing_scan_start = if depth > 0 && scan_start_field != 0 {
                Some(unsafe { *(scan_start_field as *const usize) })
            } else {
                None
            };
            if entered {
                unsafe { (*iso).enter() };
            }
            // In-thread: V8 runs on whatever stack the Ruby caller is on — this
            // native thread's, or a Ruby Fiber's if a host callback resumed one.
            // Describe that stack to the isolate for the duration of the op, and
            // put the enclosing op's description back afterwards. Both the
            // create-time limit (fixed at a shallow, possibly other-thread frame)
            // and an enclosing op's are stale here, and a stale limit doesn't
            // merely false-overflow — it makes the resulting throw FATAL. See
            // StackScope.
            //
            // stack_top_marker is a live address ABOVE every V8 frame of this op
            // (the scope and service_request below run in deeper frames); on a
            // fiber it becomes V8's conservative-GC-scan start so the scan stays
            // within the live, mapped stack.
            let stack_top_marker = 0u8;
            // Word-align (down): V8 CHECKs the scan start is pointer-aligned.
            // Down stays above all V8 frames (they're a full frame below).
            let stack_top = (&stack_top_marker as *const u8 as usize) & !(size_of::<usize>() - 1);
            let stack = StackScope::enter(
                real_isolate,
                scan_start_field,
                enclosing_scan_start,
                &self.installed_stack_limit,
                stack_top,
            );
            let reply = if depth == 0 {
                let mut reply = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    v8::scope!(let scope, unsafe { &mut *iso });
                    service_request(scope, request, true)
                }))
                .ok();
                // OOM recovery. The near-heap-limit callback bumped the ceiling and
                // terminated the op so it could unwind; the scope is closed and JS has
                // stopped now. Reclaim the runaway allocation (a forced GC) and reset
                // the ceiling so the limit keeps protecting later ops, then relabel the
                // terminate as OutOfMemory. watchdog_fired stays false for an OOM, so
                // the request's end-sweep left the terminate flag set — cancel it here.
                if std::mem::take(&mut istate!(unsafe { &mut *iso }).oom_fired) {
                    let iso_ref = unsafe { &mut *iso };
                    // The ceiling to restore: the configured memory_limit when one was
                    // set, otherwise V8's default ceiling, which the callback captured
                    // in oom_initial_limit (we don't otherwise know its value).
                    let restore_to = if self.memory_limit > 0 {
                        self.memory_limit
                    } else {
                        istate!(iso_ref).oom_initial_limit
                    };
                    // Reclaim the runaway allocation, then reset the ceiling from the
                    // doubled bump back to restore_to (V8 clamps it no lower than the
                    // live heap — a genuinely-retained set above the limit necessarily
                    // loosens it, inherent to recovering the isolate rather than
                    // discarding it), and re-arm the callback for the next op.
                    iso_ref.low_memory_notification();
                    iso_ref.remove_near_heap_limit_callback(near_heap_limit_cb, restore_to);
                    iso_ref.add_near_heap_limit_callback(near_heap_limit_cb, iso as *mut c_void);
                    // Clear the terminate the OOM set (the request end-sweep skips it —
                    // that only sweeps watchdog_fired). Do this AFTER the GC: the forced
                    // GC above runs with the callback still armed, so a still-huge live
                    // set can re-fire it mid-GC, re-setting both terminate and oom_fired;
                    // clearing both here keeps either from leaking into the next op.
                    iso_ref.cancel_terminate_execution();
                    istate!(iso_ref).oom_fired = false;
                    reply = reply.map(relabel_oom);
                }
                // Drop the stack description BEFORE popping the isolate — exit()
                // can leave a different one current. At depth 0 the drop restores
                // nothing (no enclosing op), so this just releases the scope.
                drop(stack);
                unsafe { (*iso).exit() };
                reply
            } else {
                // Re-entrant. `entered` is true only when a FOREIGN isolate was
                // on top (see above): that one had no ambient scope of ours under
                // its entry, so it opens a fresh HandleScope exactly as the
                // depth-0 path does. Same-isolate reentry bootstraps onto the
                // ambient one instead.
                let reply = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    if entered {
                        v8::scope!(let scope, unsafe { &mut *iso });
                        service_request(scope, request, false)
                    } else {
                        v8::callback_scope!(unsafe scope, unsafe { &mut *iso });
                        service_request(scope, request, false)
                    }
                }))
                .ok();
                // Pop A back off (restoring B as current). Safe even after a
                // panic unwind: the scope's Drop ran but left A entered, and
                // exit() asserts A == GetCurrent(), which holds here.
                drop(stack);
                if entered {
                    unsafe { (*iso).exit() };
                }
                reply
            };
            // Poison a panicked isolate: None means the op left V8 possibly
            // inconsistent, so no later op may touch it, whatever the caller gets to
            // hear — an interrupt goes first. (The lock is safe with the GVL released,
            // since every other holder takes it briefly and none waits on an op.)
            if reply.is_none() {
                self.shared.lock().unwrap().disposed = true;
            } else if depth == 0 {
                // No host fn is left to throw a kept value on (`keep_thrown`).
                istate!(unsafe { &mut *iso }).thrown = None;
            }
            self.depth.fetch_sub(1, Ordering::SeqCst);
            reply
        });
        // Whatever came of the op: a missed decrement is permanent and silent, the
        // isolate refusing to be disposed for the rest of its life.
        self.held.fetch_sub(1, Ordering::SeqCst);
        match reply {
            // The op panicked; the isolate was poisoned inside the closure above (every
            // later op refuses) rather than risk using it.
            Some(None) => {
                interrupted?;
                Err(Error::new(
                    err_class(ruby, "InternalError"),
                    "internal error: operation panicked; the isolate has been disposed",
                ))
            }
            reply => Ok((reply.flatten(), interrupted)),
        }
    }

    // Map a terminal reply to a Ruby value (the common eval/call/run shape).
    // &self so a Terminated outcome can pick up the JS stack the watchdog snapshot
    // captured (see timeout_interrupt / take_timeout_backtrace).
    fn reply_value(&self, ruby: &Ruby, reply: VmReply) -> Result<Value, Error> {
        match reply {
            VmReply::Done(Ok(val)) => jsval_to_ruby(ruby, &val),
            // Clone (don't take): a nested timeout's terminate unwinds the whole op
            // stack, so the escalated outer frame's error should name the same
            // culprit too. The capture is dropped at the next outermost op's start
            // (run), which keeps it from leaking onto an unrelated later op.
            VmReply::Done(Err(VmError::Terminated)) => {
                Err(terminated_error(ruby, self.peek_timeout_backtrace()))
            }
            VmReply::Done(Err(e)) => Err(vm_err(ruby, e)),
            _ => Err(Error::new(
                err_class(ruby, "InternalError"),
                "internal: unexpected reply kind",
            )),
        }
    }

    // Clone the JS stack the watchdog's interrupt captured at the last timeout.
    // Owner thread, isolate live — called right after run() returns, the same
    // access pattern as swap_instantiate. Does NOT clear it (run() clears at the
    // next outermost op) so a nested timeout's outer frame can read it too.
    fn peek_timeout_backtrace(&self) -> Option<Vec<String>> {
        istate!(unsafe { &mut *self.iso_ptr.0 })
            .timeout_backtrace
            .clone()
    }

    // ── the roots array (see the module header + ROOT_IMPORT_HANDLER) ──────
    // Keep `val` alive for as long as this isolate is reachable from Ruby. On a
    // Ruby thread with the GVL: storing can grow the Array, which allocates.
    fn root_store<T: magnus::IntoValue>(
        &self,
        ruby: &Ruby,
        index: isize,
        val: T,
    ) -> Result<(), Error> {
        ruby.get_inner(self.roots).store(index, val)
    }

    // One entry, or None where nothing is stored (an unset resolver, a released
    // host fn). Reads the Array WITHOUT the GVL — V8 calls the import hooks with it
    // released — so it must not run one line of Ruby: `rb_ary_entry` plus
    // `Proc::from_value` (rb_obj_is_proc) and nothing else. NOT `RArray::entry`,
    // whose TryConvert would answer a nil slot by CALLING `nil.to_proc`, raising
    // NoMethodError and rescuing it — Ruby code, an allocation and a longjmp, with
    // no GVL held (measured: it corrupts the VM — "[BUG] unexpected situation" then
    // a SEGV — under any concurrent Ruby thread). The entries are pinned by
    // `mark_roots`, so the VALUE stays put until the caller has it under the GVL.
    fn root_proc(&self, index: isize) -> Option<Proc> {
        let roots = unsafe { Ruby::get_unchecked() }.get_inner(self.roots);
        Proc::from_value(roots.entry::<Value>(index).ok()?)
    }

    // Show the GC everything this isolate holds. Called from EVERY wrapper's mark
    // (Isolate, Context, Module, Script, Function all keep an Arc<Core>, and any one of them
    // may be the last reachable): a wrapper that forgot to would leave a live
    // isolate's host fns unmarked. `mark` PINS — an Array marks its own elements
    // MOVABLE, and the copies Rust takes out of it (call_proc, root_proc) would go
    // stale if the compactor moved one. Takes no Rust lock, by construction.
    fn mark_roots(&self, marker: &gc::Marker) {
        let roots = unsafe { Ruby::get_unchecked() }.get_inner(self.roots);
        marker.mark(roots);
        // Entry by entry, exactly — not `mark_slice`, whose rb_gc_mark_locations is
        // CONSERVATIVE (it tests each word for heap-likeness) and measured no faster
        // here. The walk is O(entries) per wrapper per GC, MINOR GCs included (these
        // wrappers are not wb_protected, so they are marked every time): measured
        // 2026-09-13 with 600 procs, ~0.1 ms per GC at the 18 wrappers a real embedder
        // session holds (capybara-simulated: 1 Isolate + 17 Contexts), ~3 ms at 500. If
        // that ever bites, the fix is for the derived wrappers to mark the ISOLATE'S
        // Ruby object and let its own mark walk the array once — which needs Core to
        // hold that object (an Opaque<Value> nothing stores today), not just a rewrite
        // of this loop.
        for i in 0..roots.len() {
            if let Ok(v) = roots.entry::<Value>(i as isize) {
                marker.mark(v);
            }
        }
    }

    fn call_proc(
        &self,
        ruby: &Ruby,
        host_fn: HostFnKey,
        args: &[JsVal],
    ) -> Result<JsVal, HostFnFailure> {
        // A function of a released realm is refused here, before its slot's roots
        // entry is read: that entry may by now hold another realm's proc. (The lock
        // is uncontended and held for the comparison alone — nothing here allocates,
        // so no GC can need it meanwhile.)
        if !self.procs.lock().unwrap().current(host_fn) {
            return Err("unknown host function".to_string().into());
        }
        // `root_proc` and not `RArray::entry`, for the reason given there: a nil
        // slot must answer None, never dispatch `to_proc` and raise.
        let proc = self
            .root_proc(proc_root_index(host_fn.index()))
            .ok_or_else(|| "unknown host function".to_string())?;
        // Marshal into a Ruby Array, NOT a Vec<Value>: bare Values in a heap Vec
        // are hidden from Ruby's GC mark phase (magnus's own RArray::to_vec doc
        // spells this out). With several args, once arg N is parked in the Vec
        // while arg N+1's marshalling allocates — jsval_to_ruby builds Strings/
        // Arrays/Hashes — a GC there sweeps the still-referenced arg N, and the
        // proc then runs with a dangling VALUE that corrupts the heap and crashes
        // later (seen as a rare host-callback SEGV with an all-libruby C trace).
        // An RArray held as a live local keeps every element marked throughout.
        let ruby_args = ruby.ary_new_capa(args.len());
        for v in args {
            ruby_args
                .push(jsval_to_ruby(ruby, v).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        }
        // SAFETY: ruby_args is a live local (so GC keeps it and its elements) and
        // is not mutated while the slice is borrowed — as_slice's contract. A VM
        // op the proc issues re-enters Core::run (depth > 0) directly — no nested
        // frame bookkeeping is needed any more (the call stack IS the nesting).
        let result: Result<Value, Error> = proc.call(unsafe { ruby_args.as_slice() });
        let value = result.map_err(|e| HostFnFailure {
            message: e.to_string(),
            thrown: thrown_serial_of(&e),
        })?;
        ruby_to_jsval(value).map_err(|e| e.to_string().into())
    }

    // Context#call (and call_void). Resolves a dotted function path
    // on globalThis and invokes it via v8::Function::call. |void| skips
    // marshalling the return for fire-and-forget calls.
    fn call(
        &self,
        ruby: &Ruby,
        context_id: i32,
        args: &[Value],
        void: bool,
    ) -> Result<Value, Error> {
        let Some((name, call_args)) = args.split_first() else {
            return Err(Error::new(
                ruby.exception_arg_error(),
                "call requires a function name",
            ));
        };
        let reply = self.run(
            ruby,
            Request::Call {
                context_id,
                name: String::try_convert(*name)?,
                args: js_args(call_args)?,
                void,
                timeout_ms: self.default_timeout_ms,
            },
        )?;
        self.reply_value(ruby, reply)
    }

    // Context#function: resolve |path| in the realm once; the handle's id.
    fn resolve_function(&self, ruby: &Ruby, context_id: i32, path: String) -> Result<u64, Error> {
        let reply = self.run(
            ruby,
            Request::ResolveFunction {
                context_id,
                path,
                timeout_ms: self.default_timeout_ms,
            },
        )?;
        u64::try_convert(self.reply_value(ruby, reply)?)
    }

    // Function#call (and call_void): Context#call's invocation, of a resolved handle.
    fn call_function(
        &self,
        ruby: &Ruby,
        context_id: i32,
        function_id: u64,
        args: &[Value],
        void: bool,
    ) -> Result<Value, Error> {
        let reply = self.run(
            ruby,
            Request::CallFunction {
                context_id,
                function_id,
                args: js_args(args)?,
                void,
                timeout_ms: self.default_timeout_ms,
            },
        )?;
        self.reply_value(ruby, reply)
    }

    // A wrapper let go of its handle (see `released`). Takes only this lock,
    // briefly, and allocates no Ruby object — it runs from a GC free.
    fn release(&self, handle: Released) {
        self.released.lock().unwrap().push(handle);
        self.handles_released.store(true, Ordering::Relaxed);
    }

    fn drain_microtasks(&self, ruby: &Ruby) -> Result<Value, Error> {
        let reply = self.run(
            ruby,
            Request::DrainMicrotasks {
                timeout_ms: self.default_timeout_ms,
            },
        )?;
        self.reply_value(ruby, reply)
    }

    // Isolate#heap_statistics -> a Symbol-keyed Hash of v8::HeapStatistics
    // (bytes; the two *_contexts entries are counts). See Request::HeapStatistics.
    fn heap_statistics(&self, ruby: &Ruby) -> Result<Value, Error> {
        let reply = self.run(ruby, Request::HeapStatistics)?;
        let VmReply::Heap(s) = reply else {
            return Err(Error::new(
                err_class(ruby, "InternalError"),
                "internal: unexpected heap reply",
            ));
        };
        let h = ruby.hash_new();
        h.aset(ruby.to_symbol("used_heap_size"), s.used_heap_size)?;
        h.aset(ruby.to_symbol("total_heap_size"), s.total_heap_size)?;
        h.aset(ruby.to_symbol("heap_size_limit"), s.heap_size_limit)?;
        h.aset(ruby.to_symbol("malloced_memory"), s.malloced_memory)?;
        h.aset(
            ruby.to_symbol("peak_malloced_memory"),
            s.peak_malloced_memory,
        )?;
        h.aset(ruby.to_symbol("external_memory"), s.external_memory)?;
        h.aset(
            ruby.to_symbol("number_of_native_contexts"),
            s.number_of_native_contexts,
        )?;
        h.aset(
            ruby.to_symbol("number_of_detached_contexts"),
            s.number_of_detached_contexts,
        )?;
        Ok(h.as_value())
    }

    // Isolate#low_memory_notification: ask V8 to run a full GC now.
    fn low_memory_notification(&self, ruby: &Ruby) -> Result<(), Error> {
        let reply = self.run(ruby, Request::LowMemoryNotification)?;
        self.reply_value(ruby, reply)?;
        Ok(())
    }

    // Isolate#pump_message_loop: run every pending foreground platform task, without blocking.
    // These are the deferred tasks V8 posts to the platform's task runner rather than running
    // inline — most importantly FinalizationRegistry cleanup callbacks (posted after a GC finds a
    // registered target dead) and WeakRef clearing. A pure microtask checkpoint does NOT drive
    // them; only pumping the message loop does. Returns nothing; safe to call any time (a no-op
    // when the queue is empty).
    fn pump_message_loop(&self, ruby: &Ruby) -> Result<(), Error> {
        let reply = self.run(
            ruby,
            Request::PumpMessageLoop {
                timeout_ms: self.default_timeout_ms,
            },
        )?;
        self.reply_value(ruby, reply)?;
        Ok(())
    }

    fn eval_t(
        &self,
        ruby: &Ruby,
        context_id: i32,
        source: String,
        filename: String,
        timeout_ms: u64,
        completion: Completion,
    ) -> Result<Value, Error> {
        let reply = self.run(
            ruby,
            Request::Eval {
                context_id,
                source,
                filename,
                timeout_ms,
                completion,
            },
        )?;
        self.reply_value(ruby, reply)
    }

    fn attach(
        &self,
        ruby: &Ruby,
        context_id: i32,
        name: String,
        proc: Proc,
    ) -> Result<Value, Error> {
        // BEFORE the roots write, not just inside `run` below: storing can REALLOC the
        // array's element storage, which the import hooks read with the GVL released —
        // and a refused attach must not consume a slot or leave its proc rooted either.
        self.ensure_owner_and_live(ruby)?;
        let host_fn = self.procs.lock().unwrap().alloc(context_id, name.clone());
        self.root_store(ruby, proc_root_index(host_fn.index()), proc)?;
        let reply = self.run(
            ruby,
            Request::Attach {
                context_id,
                name,
                host_fn,
                timeout_ms: self.default_timeout_ms,
            },
        )?;
        self.reply_value(ruby, reply)
    }

    // attach_many: install several host fns in ONE round-trip to the V8 thread
    // (a fresh realm needs ~dozens; one rendezvous instead of one per fn). Slots
    // are allocated up front so each carries a stable key; entries are
    // applied IN ORDER and a build/attach failure aborts the batch with that
    // (name-tagged) error WITHOUT rolling back earlier entries (see the
    // AttachMany arm). On that error path the unused slots are reclaimed at the
    // next reset/dispose of the realm, like single attach.
    fn attach_many(
        &self,
        ruby: &Ruby,
        context_id: i32,
        entries: Vec<(String, Proc)>,
    ) -> Result<Value, Error> {
        if entries.is_empty() {
            return Ok(ruby.qnil().as_value()); // nothing to install, skip the round-trip
        }
        self.ensure_owner_and_live(ruby)?; // before the roots writes — see `attach`
        let allocated: Vec<(String, HostFnKey, Proc)> = {
            let mut procs = self.procs.lock().unwrap();
            entries
                .into_iter()
                .map(|(name, proc)| (name.clone(), procs.alloc(context_id, name), proc))
                .collect()
        };
        // Stored OUTSIDE the table's lock: storing into the array can allocate (the
        // Array grows), and an allocation may GC — which marks through this isolate's
        // wrappers, a path that must never wait on `procs`. The Procs parked in the
        // Vec meanwhile are invisible to the GC (see call_proc's note), but the caller's
        // `table: RHash` argument is live in its own frame and marks every one of them.
        let mut named_keys: Vec<(String, HostFnKey)> = Vec::with_capacity(allocated.len());
        for (name, key, proc) in allocated {
            self.root_store(ruby, proc_root_index(key.index()), proc)?;
            named_keys.push((name, key));
        }
        let reply = self.run(
            ruby,
            Request::AttachMany {
                context_id,
                entries: named_keys,
                timeout_ms: self.default_timeout_ms,
            },
        )?;
        self.reply_value(ruby, reply)
    }

    // Drop the procs attached into |context_id| out of the roots array — its
    // realm is gone (reset or disposed), and holding them would keep the embedder's
    // world alive for the rest of the isolate's life. A V8 function of that realm
    // may still be reachable (the embedder can hold the old global), but its key
    // stops answering (`ProcTable::current`), so it never calls a proc again.
    // Runs on a Ruby thread: it writes nil into the Array. The slots stay: the
    // keys of other realms are indices into the same Vec.
    fn release_context_procs(&self, ruby: &Ruby, context_id: i32) {
        // Nil the entries BEFORE the ids go back on the free list, so no attach can
        // ever be handed an id whose old proc is still in the array.
        let released = self.procs.lock().unwrap().release(context_id);
        for &id in &released {
            let _ = self.root_store(ruby, proc_root_index(id), ruby.qnil());
        }
        self.procs.lock().unwrap().free.extend(released);
    }

    fn reset(&self, ruby: &Ruby, context_id: i32) -> Result<Value, Error> {
        let reply = self.run(ruby, Request::Reset { context_id })?;
        let out = self.reply_value(ruby, reply)?;
        // Only on success — a refused reset (unknown/suspended realm) keeps
        // its attached fns callable.
        self.release_context_procs(ruby, context_id);
        Ok(out)
    }

    // Build a new context; returns its id (replied as an Int).
    fn create_context(&self, ruby: &Ruby) -> Result<i32, Error> {
        let reply = self.run(ruby, Request::CreateContext)?;
        let id = self.reply_value(ruby, reply)?;
        i32::try_convert(id)
    }

    // Best-effort: a refusal (the isolate was disposed first, and the context went with
    // it) is success. Whether the realm has been seen to, which it hasn't where an
    // interrupt came before the op began — and that interrupt, no failure of dispose's.
    fn dispose_context(&self, ruby: &Ruby, context_id: i32) -> (bool, Result<(), Error>) {
        let Ok((reply, interrupted)) = self.run_held(ruby, Request::DisposeContext { context_id })
        else {
            return (true, Ok(()));
        };
        if let Some(VmReply::Done(Ok(_))) = reply {
            self.release_context_procs(ruby, context_id);
            self.disposed_realms.lock().unwrap().insert(context_id);
        }
        (reply.is_some(), interrupted)
    }

    // Thin ESM primitives. compile_module returns the new module's id.
    #[allow(clippy::too_many_arguments)]
    fn compile_module(
        &self,
        ruby: &Ruby,
        context_id: i32,
        source: String,
        filename: String,
        cached_data: Option<Vec<u8>>,
        produce_cache: bool,
        eager: bool,
        host_defined: Option<JsVal>,
    ) -> Result<Compiled, Error> {
        let reply = self.run(
            ruby,
            Request::CompileModule {
                context_id,
                source,
                filename,
                cached_data,
                produce_cache,
                eager,
                host_defined,
            },
        )?;
        match reply {
            VmReply::ModuleCompiled(Ok(cm)) => Ok(cm),
            VmReply::ModuleCompiled(Err(e)) => Err(vm_err(ruby, e)),
            _ => Err(Error::new(
                err_class(ruby, "InternalError"),
                "internal: unexpected compile reply",
            )),
        }
    }

    // Atomically swap the slot's parked instantiate resolve block + stashed
    // resolver error, returning the previous pair. instantiate_module SAVES the
    // outer pair and RESTORES it afterwards, so a re-entrant instantiate (issued
    // from inside a resolve block) can't clobber the outer op's parked resolver.
    // Pure slot access (no V8 handles), reached through the raw isolate ptr — so
    // the caller MUST have passed ensure_owner_and_live first (iso_ptr would
    // otherwise dangle after dispose).
    #[allow(clippy::type_complexity)]
    fn swap_instantiate(
        &self,
        resolve: Option<RootedProc>,
        err: Option<BoxValue<Exception>>,
    ) -> (Option<RootedProc>, Option<BoxValue<Exception>>) {
        let st = istate!(unsafe { &mut *self.iso_ptr.0 });
        (
            std::mem::replace(&mut st.instantiate_resolve, resolve),
            std::mem::replace(&mut st.instantiate_resolve_err, err),
        )
    }

    // instantiate parks the resolve block in the slot so resolve_imported can ask
    // it per import edge (it may compile a dependency lazily — a re-entrant op
    // that just recurses into run). A resolver that RAISED is re-raised here with
    // its original class.
    fn instantiate_module(
        &self,
        ruby: &Ruby,
        module_id: i32,
        resolve: Proc,
    ) -> Result<Value, Error> {
        // Guard BEFORE touching the slot via iso_ptr: a foreign-thread or
        // post-dispose call must be refused, not deref a freed/foreign isolate.
        self.ensure_owner_and_live(ruby)?;
        // Park ours, saving the outer op's pair to restore after (re-entrant
        // instantiate safety).
        let (saved_resolve, saved_err) =
            self.swap_instantiate(Some(RootedProc(BoxValue::new(resolve))), None);
        let reply = self.run(ruby, Request::InstantiateModule { module_id });
        // Reclaim THIS op's resolver error and restore the outer op's pair.
        let (_, resolver_err) = self.swap_instantiate(saved_resolve, saved_err);
        let reply = reply?; // (an interrupt before the resolver's error)
        if let Some(exc) = resolver_err {
            return Err(Error::from(*exc));
        }
        self.reply_value(ruby, reply)
    }

    fn evaluate_module(
        &self,
        ruby: &Ruby,
        module_id: i32,
        report: Option<String>,
    ) -> Result<Value, Error> {
        let reply = self.run(
            ruby,
            Request::EvaluateModule {
                module_id,
                timeout_ms: self.default_timeout_ms,
                report,
            },
        )?;
        self.reply_value(ruby, reply)
    }

    fn module_namespace(&self, ruby: &Ruby, module_id: i32) -> Result<Value, Error> {
        let reply = self.run(ruby, Request::ModuleNamespace { module_id })?;
        self.reply_value(ruby, reply)
    }

    fn module_status(&self, ruby: &Ruby, module_id: i32) -> Result<Value, Error> {
        let reply = self.run(ruby, Request::ModuleStatus { module_id })?;
        self.reply_value(ruby, reply)
    }

    fn module_graph_async(&self, ruby: &Ruby, module_id: i32) -> Result<Value, Error> {
        let reply = self.run(ruby, Request::ModuleGraphAsync { module_id })?;
        self.reply_value(ruby, reply)
    }

    // [[specifier, attributes], …], each request's attributes a Hash (attributes_hash).
    fn module_script_id(&self, ruby: &Ruby, module_id: i32) -> Result<Value, Error> {
        let reply = self.run(ruby, Request::ModuleScriptId { module_id })?;
        self.reply_value(ruby, reply)
    }

    fn module_requests(&self, ruby: &Ruby, module_id: i32) -> Result<Value, Error> {
        let JsVal::Array { items, .. } =
            (match self.run(ruby, Request::ModuleRequests { module_id })? {
                VmReply::Done(Ok(value)) => value,
                VmReply::Done(Err(e)) => return Err(vm_err(ruby, e)),
                _ => {
                    return Err(Error::new(
                        err_class(ruby, "InternalError"),
                        "internal: unexpected requests reply",
                    ));
                }
            })
        else {
            return Err(Error::new(
                err_class(ruby, "InternalError"),
                "internal: unexpected requests reply",
            ));
        };
        let requests = ruby.ary_new_capa(items.len());
        for item in items {
            let JsVal::Array { items: pair, .. } = item else {
                continue;
            };
            let (Some(JsVal::Str(specifier)), Some(JsVal::Obj { entries, .. })) =
                (pair.first(), pair.get(1))
            else {
                continue;
            };
            let attributes: Vec<(String, String)> = entries
                .iter()
                .filter_map(|(key, value)| match value {
                    JsVal::Str(value) => Some((key.clone(), value.clone())),
                    _ => None,
                })
                .collect();
            requests.push(ruby.ary_new_from_values(&[
                ruby.str_new(specifier).as_value(),
                attributes_hash(ruby, &attributes)?.as_value(),
            ]))?;
        }
        Ok(requests.as_value())
    }

    // A synthetic module of the realm's (Request::CreateSyntheticModule): its id.
    fn synthetic_module(
        &self,
        ruby: &Ruby,
        context_id: i32,
        filename: String,
        export: SyntheticExport,
    ) -> Result<i32, Error> {
        let reply = self.run(
            ruby,
            Request::CreateSyntheticModule {
                context_id,
                filename,
                export,
                timeout_ms: self.default_timeout_ms,
            },
        )?;
        match reply {
            VmReply::Done(Ok(JsVal::Int(id))) => Ok(id as i32),
            VmReply::Done(Err(e)) => Err(vm_err(ruby, e)),
            _ => Err(Error::new(
                err_class(ruby, "InternalError"),
                "internal: unexpected synthetic module reply",
            )),
        }
    }

    // Settle the waiting import() |import_id| (Request::SettleImport): whether it
    // was still waiting. A module is linked by |resolve| (parked as
    // instantiate_module parks its block, the outer op's put back after).
    // Whether the op ran — the registry let go of the import then, whatever came of it
    // (a terminated evaluation, say) — and its answer.
    fn settle_import(
        &self,
        ruby: &Ruby,
        import_id: u64,
        settle: Settle,
        resolve: Option<Proc>,
    ) -> Result<(bool, Result<bool, Error>), Error> {
        self.ensure_owner_and_live(ruby)?;
        let parked = resolve.map(|p| RootedProc(BoxValue::new(p)));
        let (saved_resolve, saved_err) = self.swap_instantiate(parked, None);
        let ran = self.run_held(
            ruby,
            Request::SettleImport {
                import_id,
                settle,
                timeout_ms: self.default_timeout_ms,
            },
        );
        self.swap_instantiate(saved_resolve, saved_err);
        let (reply, interrupted) = match ran {
            Ok(ran) => ran,
            Err(e) => return Ok((true, Err(e))),
        };
        let began = reply.is_some();
        let answer = interrupted.and_then(|()| match reply {
            Some(VmReply::Done(Ok(JsVal::Bool(settled)))) => Ok(settled),
            Some(VmReply::Done(Err(e))) => Err(vm_err(ruby, e)),
            _ => Err(Error::new(
                err_class(ruby, "InternalError"),
                "internal: unexpected import reply",
            )),
        });
        Ok((began, answer))
    }

    // Classic script: compile, run, dispose.
    #[allow(clippy::too_many_arguments)]
    fn compile_script(
        &self,
        ruby: &Ruby,
        context_id: i32,
        source: String,
        filename: String,
        cached_data: Option<Vec<u8>>,
        produce_cache: bool,
        eager: bool,
        host_defined: Option<JsVal>,
    ) -> Result<Compiled, Error> {
        let reply = self.run(
            ruby,
            Request::CompileScript {
                context_id,
                source,
                filename,
                cached_data,
                produce_cache,
                eager,
                host_defined,
            },
        )?;
        match reply {
            VmReply::ScriptCompiled(Ok(cs)) => Ok(cs),
            VmReply::ScriptCompiled(Err(e)) => Err(vm_err(ruby, e)),
            _ => Err(Error::new(
                err_class(ruby, "InternalError"),
                "internal: unexpected compile reply",
            )),
        }
    }

    fn run_script(&self, ruby: &Ruby, script_id: i32, void: bool) -> Result<Value, Error> {
        let reply = self.run(
            ruby,
            Request::RunScript {
                script_id,
                timeout_ms: self.default_timeout_ms,
                void,
            },
        )?;
        self.reply_value(ruby, reply)
    }

    // Serialize a fresh bytecode cache from a compiled handle's current state
    // (Script#/Module#create_code_cache). None = V8 couldn't produce one (or the
    // realm is gone).
    fn script_code_cache(&self, ruby: &Ruby, script_id: i32) -> Result<Option<Vec<u8>>, Error> {
        let reply = self.run(ruby, Request::ScriptCodeCache { script_id })?;
        code_cache_from_reply(ruby, reply)
    }

    fn unbound_script_id(&self, ruby: &Ruby, script_id: i32) -> Result<Value, Error> {
        let reply = self.run(ruby, Request::UnboundScriptId { script_id })?;
        self.reply_value(ruby, reply)
    }

    fn module_code_cache(&self, ruby: &Ruby, module_id: i32) -> Result<Option<Vec<u8>>, Error> {
        let reply = self.run(ruby, Request::ModuleCodeCache { module_id })?;
        code_cache_from_reply(ruby, reply)
    }

    // Owner-thread only, like every other writer of the roots array (`attach`,
    // `attach_many`, `dispose`): the store can REALLOC the array's element storage, and
    // the import hooks read that storage with the GVL released.
    // (…nil clearing it: an import() rejected then)
    fn set_dynamic_import_handler(&self, ruby: &Ruby, proc: Option<Proc>) -> Result<(), Error> {
        self.ensure_owner_and_live(ruby)?;
        self.root_store(ruby, ROOT_IMPORT_HANDLER, proc)
    }

    // The handler, or None if none was set. Read on the V8 side without the GVL —
    // see root_proc.
    fn dynamic_import_handler(&self) -> Option<Proc> {
        self.root_proc(ROOT_IMPORT_HANDLER)
    }

    // Terminate whatever is running. IsolateHandle is Send + refcounted —
    // safe at ANY time, even racing disposal (audit #63 without a stop_mtx).
    fn terminate(&self) {
        let shared = self.shared.lock().unwrap();
        shared.handle.terminate_execution();
    }

    fn is_disposed(&self) -> bool {
        self.shared.lock().unwrap().disposed
    }

    // Owner-thread isolate teardown: stop + join the watchdog FIRST (so no late
    // TerminateExecution can land on the isolate while we clear and drop it),
    // then enter the isolate, release GC roots + the slot's Globals (every
    // v8::Global must die before the isolate, and dropping one needs the isolate
    // entered), then drop the OwnedIsolate (which disposes V8). Caller has set
    // `disposed`.
    fn teardown(&self) {
        // Stop + join the watchdog before we touch the isolate, so its handle
        // can't fire a terminate into an isolate we're mid-disposing.
        self.watchdog.request_shutdown();
        if let Some(join) = self.watchdog_join.lock().unwrap().take() {
            let _ = join.join();
        }
        // ENTER the isolate so it is the current one: dropping v8::Globals needs
        // it entered, and OwnedIsolate's Drop asserts `self == GetCurrent()`
        // (then exits). Between ops the isolate is exited, so we must enter here.
        unsafe { (*self.iso_ptr.0).enter() };
        // Only the Rust-side bookkeeping. Clearing the roots ARRAY here would be
        // pointless work: teardown also runs from Core::drop, and by then the array
        // is garbage itself — the last wrapper marking it is exactly what went away.
        // `dispose` clears it explicitly instead, for the isolate the caller disposes
        // but keeps a handle to.
        {
            let mut procs = self.procs.lock().unwrap();
            procs.slots.clear();
            procs.free.clear();
        }
        {
            let st = istate!(unsafe { &mut *self.iso_ptr.0 });
            st.realms = V8State::default();
            st.modules = ModuleReg::default();
            st.scripts = ScriptReg::default();
            st.functions = FunctionReg::default();
            st.instantiate_resolve = None;
        }
        // Unregister the near-heap-limit callback before disposal: dropping the box
        // runs V8's teardown GC, which could otherwise re-invoke near_heap_limit_cb
        // (touching the just-reset slot of an isolate being destroyed). The watchdog
        // is already stopped above; this closes the matching space-axis hole.
        // Registered unconditionally (default protection), so always remove it.
        unsafe { &mut *self.iso_ptr.0 }.remove_near_heap_limit_callback(near_heap_limit_cb, 0);
        // Remove (and drop) the OwnedIsolate — V8 disposal runs here — AFTER the
        // watchdog joined and the Globals were cleared, while the isolate is
        // entered (above). Drop outside the lock so V8 teardown can't deadlock on
        // the registry.
        let removed = isolates().lock().unwrap().remove(&self.iso_id);
        drop(removed);
    }

    fn dispose(&self, ruby: &Ruby) -> Result<(), Error> {
        if current_ruby_thread() != self.owner {
            return Err(Error::new(
                err_class(ruby, "WrongThreadError"),
                "dispose must run on the isolate's owner thread",
            ));
        }
        {
            let mut shared = self.shared.lock().unwrap();
            if shared.disposed {
                return Ok(());
            }
            // A dispose racing a live op on this isolate (held > 0: from a host
            // callback, or a trap handler) would tear the isolate down mid-run
            // and SEGV — refuse it, leaving the isolate usable.
            if self.held.load(Ordering::SeqCst) != 0 {
                return Err(Error::new(
                    err_class(ruby, "Error"),
                    "RustyRacer: cannot dispose an isolate with an operation still in \
                     flight — from inside a host callback, or from anywhere at all if a \
                     host callback yielded out of a Fiber that has not been resumed \
                     (see https://github.com/ursm/rusty_racer#fibers)",
                ));
            }
            shared.disposed = true;
        }
        self.teardown();
        // Release the host fns NOW rather than when the wrappers are collected: a
        // disposed isolate can never call one again, and each closes over as much
        // of the embedder's world as it happens to capture.
        let _ = ruby.get_inner(self.roots).clear();
        Ok(())
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        // Explicit dispose already tore the isolate down — nothing to do.
        if self.shared.lock().unwrap().disposed {
            return;
        }
        if current_ruby_thread() != self.owner {
            // Foreign-thread GC drop: a thread-bound isolate CANNOT be disposed
            // off its owner thread (that would SEGV) and Drop CANNOT raise — so
            // LEAK the OwnedIsolate (it stays in the owner thread's ISOLATES until
            // the process exits) and only signal the watchdog to stop. Disposing
            // explicitly on the owner thread before the last wrapper drops avoids
            // this leak; the counter makes it observable (RustyRacer.leaked_isolate_count).
            LEAKED_ISOLATES.fetch_add(1, Ordering::Relaxed);
            self.watchdog.request_shutdown();
            return;
        }
        // An op still in flight means a host callback yielded out of a Fiber that
        // was then never resumed — Ruby frees an unresumed Fiber's stack without
        // unwinding it, so the op's frames simply vanish and its wrapper with
        // them. The isolate is still ENTERED by those frames, and disposing an
        // entered isolate is a V8 fatal ("Disposing the isolate that is entered by
        // a thread"), which is the unexplained abort this binding exists to avoid.
        // Leak it instead: the process is on its way out anyway, and a leak that
        // says why beats a fatal that doesn't. This is the quiet twin of
        // fatal_nesting_broken — same cause, but nothing ever came back to detect
        // it, so it surfaces here at teardown.
        if self.held.load(Ordering::SeqCst) != 0 {
            eprintln!(
                "\n[rusty_racer] warning: an isolate is being discarded with an \
                 operation still in flight,\n\
                 so it cannot be disposed and is leaked.\n\
                 The usual cause is a host function that yielded out of a Fiber \
                 which was never resumed;\n\
                 `Fiber#kill` recovers one if you still hold it. See\n\
                 https://github.com/ursm/rusty_racer#fibers\n"
            );
            LEAKED_ISOLATES.fetch_add(1, Ordering::Relaxed);
            self.watchdog.request_shutdown();
            return;
        }
        // Last wrapper dropped on the owner thread with nothing in flight: full
        // teardown. Drop can't raise, so just tear down.
        self.shared.lock().unwrap().disposed = true;
        self.teardown();
    }
}

// RustyRacer.live_isolate_count -> Integer: isolates currently in the registry
// (created, not yet disposed). RustyRacer.leaked_isolate_count -> Integer:
// isolates that could not be disposed — because their last wrapper was dropped
// off the owner thread, or because an operation was still in flight (see Drop
// for both) — a workload that churns owner threads should keep this at 0 by
// disposing on the owner thread.
fn live_isolate_count() -> usize {
    isolates().lock().unwrap().len()
}

fn leaked_isolate_count() -> usize {
    LEAKED_ISOLATES.load(Ordering::Relaxed)
}

// RustyRacer.pending_transfer_count -> Integer: backing stores exported via
// NS.transferOut but not yet imported (NS.transferIn) or released
// (NS.transferDrop). PROCESS-WIDE (the registry bridges isolates, so the count
// aggregates every isolate's outstanding transfers — compare deltas, not the
// absolute value, when isolates run concurrently). A transport that always pairs
// an export with one of those keeps its own contribution at 0; a rising count
// means dropped messages are leaking transferred memory.
fn pending_transfer_count() -> usize {
    transfer_registry().lock().unwrap().len()
}

// A call's Ruby arguments, marshalled for JS.
fn js_args(args: &[Value]) -> Result<Vec<JsVal>, Error> {
    args.iter().map(|v| ruby_to_jsval(*v)).collect()
}

// Thin magnus-method wrappers.
// Isolate = the VM and its isolate-level operations; it hands out Contexts.
impl Isolate {
    // The default context (id 0), which lives for the isolate's lifetime.
    fn context(rb_self: &Self) -> Context {
        Context {
            core: rb_self.core.clone(),
            id: 0,
            disposed: AtomicBool::new(false),
        }
    }
    // A fresh v8::Context (id >= 1) — a realm sharing this isolate's heap.
    fn create_context(ruby: &Ruby, rb_self: &Self) -> Result<Context, Error> {
        let id = rb_self.core.create_context(ruby)?;
        Ok(Context {
            core: rb_self.core.clone(),
            id,
            disposed: AtomicBool::new(false),
        })
    }
    // Terminate whatever JS is running (safe from any thread; idle = no-op).
    fn terminate(&self) {
        self.core.terminate();
    }
    fn perform_microtask_checkpoint(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.core.drain_microtasks(ruby)
    }
    // Isolate#heap_statistics -> Hash. A diagnostic window into the V8 heap;
    // watch number_of_native_contexts / number_of_detached_contexts to spot a
    // realm leak across Context#reset.
    fn heap_statistics(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.core.heap_statistics(ruby)
    }
    // Isolate#low_memory_notification: full GC now. Reclaims dead realms between
    // visits, and distinguishes reclaimable garbage from a genuine leak.
    fn low_memory_notification(ruby: &Ruby, rb_self: &Self) -> Result<(), Error> {
        rb_self.core.low_memory_notification(ruby)
    }
    // Isolate#pump_message_loop: run pending foreground platform tasks (FinalizationRegistry
    // cleanup callbacks and WeakRef clearing among them), without blocking. Pair it with a GC
    // (low_memory_notification) or call it periodically so weak-collection callbacks actually fire.
    fn pump_message_loop(ruby: &Ruby, rb_self: &Self) -> Result<(), Error> {
        rb_self.core.pump_message_loop(ruby)
    }
    // dynamic_import_handler = ->(import) { ... } for import(): handed each one's
    // RustyRacer::DynamicImport.
    fn set_dynamic_import_handler(
        ruby: &Ruby,
        rb_self: &Self,
        proc: Option<Proc>,
    ) -> Result<(), Error> {
        rb_self.core.set_dynamic_import_handler(ruby, proc)
    }
    fn dispose(ruby: &Ruby, rb_self: &Self) -> Result<(), Error> {
        rb_self.core.dispose(ruby)
    }
    fn disposed(&self) -> bool {
        self.core.is_disposed()
    }
}

// Context = a v8::Context (realm): eval/call/attach/compile_module run here.
impl Context {
    // Stable id within the isolate (0 = the default context). Lets an embedder
    // track which realm a Context is.
    fn id(&self) -> i32 {
        self.id
    }
    fn check_live(&self, ruby: &Ruby) -> Result<(), Error> {
        // id 0's lifetime is the isolate's; extras also track their own dispose.
        if self.disposed() {
            return Err(Error::new(
                err_class(ruby, "DisposedError"),
                "disposed context",
            ));
        }
        Ok(())
    }
    // timeout_ms 0 = use the isolate's default; an explicit value overrides it.
    // |completion| 0 marshals the completion value, 1 discards it, 2 keeps a primitive alone (`Completion`).
    fn eval(
        ruby: &Ruby,
        rb_self: &Self,
        source: String,
        timeout_ms: u64,
        filename: String,
        completion: u8,
    ) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        let timeout = if timeout_ms == 0 {
            rb_self.core.default_timeout_ms
        } else {
            timeout_ms
        };
        let completion = match completion {
            1 => Completion::Void,
            2 => Completion::Primitive,
            _ => Completion::Value,
        };
        rb_self
            .core
            .eval_t(ruby, rb_self.id, source, filename, timeout, completion)
    }
    fn call(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self.core.call(ruby, rb_self.id, args, false)
    }
    fn call_void(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self.core.call(ruby, rb_self.id, args, true)
    }
    // function(path) -> Function: what `call(path, ...)` would call, resolved
    // now, once — its holder kept as its `this` — so each call skips the path walk.
    fn function(ruby: &Ruby, rb_self: &Self, path: String) -> Result<JsFunction, Error> {
        rb_self.check_live(ruby)?;
        let function_id = rb_self.core.resolve_function(ruby, rb_self.id, path)?;
        Ok(JsFunction {
            core: rb_self.core.clone(),
            context_id: rb_self.id,
            function_id,
            disposed: AtomicBool::new(false),
        })
    }
    fn attach(ruby: &Ruby, rb_self: &Self, name: String, proc: Proc) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self.core.attach(ruby, rb_self.id, name, proc)
    }
    // attach_many({ "name" => proc, ... }): install every host fn in one
    // round-trip to the V8 thread (vs one per attach). Applied in the hash's
    // insertion order; if one name fails, the names before it stay attached (not
    // transactional). Keys must be Strings and values Procs.
    fn attach_many(ruby: &Ruby, rb_self: &Self, table: RHash) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        let mut entries: Vec<(String, Proc)> = Vec::new();
        table.foreach(|name: String, proc: Proc| {
            entries.push((name, proc));
            Ok(magnus::r_hash::ForEach::Continue)
        })?;
        rb_self.core.attach_many(ruby, rb_self.id, entries)
    }
    // Swap this context's globals for a fresh realm (csim's per-visit reset).
    fn reset(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self.core.reset(ruby, rb_self.id)
    }
    #[allow(clippy::too_many_arguments)]
    fn compile_module(
        ruby: &Ruby,
        rb_self: &Self,
        source: String,
        filename: String,
        cached_data: Option<magnus::RString>,
        produce_cache: bool,
        eager: bool,
        host_defined: Value,
    ) -> Result<JsModule, Error> {
        rb_self.check_live(ruby)?;
        let cache_in = binary_bytes(ruby, cached_data)?;
        let host_defined = host_defined_arg(ruby, host_defined)?;
        let cm = rb_self.core.compile_module(
            ruby,
            rb_self.id,
            source,
            filename,
            cache_in,
            produce_cache,
            eager,
            host_defined,
        )?;
        Ok(rb_self.module(cm.id, cm.cached_data, cm.cache_rejected))
    }
    fn module(
        &self,
        module_id: i32,
        cached_data: Option<Vec<u8>>,
        cache_rejected: bool,
    ) -> JsModule {
        JsModule {
            core: self.core.clone(),
            module_id,
            disposed: AtomicBool::new(false),
            cached_data,
            cache_rejected,
        }
    }
    // _synthetic_module(filename, kind, payload, args): a module exporting
    // `default` alone — kind 0: payload marshalled; 1: payload a JSON text,
    // %JSON.parse%d; 2: payload a function path, called with args.
    fn synthetic_module(
        ruby: &Ruby,
        rb_self: &Self,
        filename: String,
        kind: u8,
        payload: Value,
        args: RArray,
    ) -> Result<JsModule, Error> {
        rb_self.check_live(ruby)?;
        let export = match kind {
            0 => SyntheticExport::Value(ruby_to_jsval(payload)?),
            1 => SyntheticExport::Json(String::try_convert(payload)?),
            _ => SyntheticExport::Call {
                path: String::try_convert(payload)?,
                args: {
                    let args: Vec<Value> = (0..args.len())
                        .map(|i| args.entry::<Value>(i as isize))
                        .collect::<Result<_, _>>()?;
                    js_args(&args)?
                },
            },
        };
        let id = rb_self
            .core
            .synthetic_module(ruby, rb_self.id, filename, export)?;
        Ok(rb_self.module(id, None, false))
    }
    // compile(source, filename:, cached_data:, produce_cache:, eager:) -> Script:
    // a classic <script>. Same cache semantics as compile_module.
    #[allow(clippy::too_many_arguments)]
    fn compile(
        ruby: &Ruby,
        rb_self: &Self,
        source: String,
        filename: String,
        cached_data: Option<magnus::RString>,
        produce_cache: bool,
        eager: bool,
        host_defined: Value,
    ) -> Result<Script, Error> {
        rb_self.check_live(ruby)?;
        let cache_in = binary_bytes(ruby, cached_data)?;
        let host_defined = host_defined_arg(ruby, host_defined)?;
        let cs = rb_self.core.compile_script(
            ruby,
            rb_self.id,
            source,
            filename,
            cache_in,
            produce_cache,
            eager,
            host_defined,
        )?;
        Ok(Script {
            core: rb_self.core.clone(),
            script_id: cs.id,
            disposed: AtomicBool::new(false),
            cached_data: cs.cached_data,
            cache_rejected: cs.cache_rejected,
        })
    }
    fn dispose(ruby: &Ruby, rb_self: &Self) -> Result<(), Error> {
        // The default context (id 0) lives with the isolate — dispose the
        // Isolate to tear it down; disposing the handle is a no-op.
        if rb_self.id == 0 || rb_self.disposed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let (disposed, interrupted) = rb_self.core.dispose_context(ruby, rb_self.id);
        rb_self.disposed.store(disposed, Ordering::SeqCst);
        interrupted
    }
    fn disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
            || self.core.is_disposed()
            || self.core.disposed_realms.lock().unwrap().contains(&self.id)
    }
}

impl Snapshot {
    // Snapshot.new(code = "") — run code into a fresh blob.
    fn new(args: &[Value]) -> Result<Snapshot, Error> {
        let ruby = Ruby::get().unwrap();
        let code = match args.first() {
            Some(v) if !v.is_nil() => String::try_convert(*v)?,
            _ => String::new(),
        };
        let blob = build_snapshot(&code, None, false)
            .map_err(|m| Error::new(err_class(&ruby, "SnapshotError"), m))?;
        Ok(Snapshot {
            blob: RefCell::new(blob),
        })
    }

    // Snapshot.load(blob) — rewrap raw bytes. Runs V8's own StartupData::is_valid
    // up front so the COMMON bad blob — garbage, empty, or (most realistically)
    // one built for a different V8 version after a gem/V8 upgrade — raises a
    // rescuable SnapshotError here instead of tripping a FATAL CHECK that aborts
    // the whole process at the first Isolate.new(snapshot:). NB: is_valid checks
    // the version/structure, not a full checksum (V8 exposes no checksum verify),
    // so a blob truncated AFTER an intact header can still slip through — pair
    // this with a content hash (e.g. a SHA sidecar) if full integrity matters.
    fn load(ruby: &Ruby, blob: magnus::RString) -> Result<Snapshot, Error> {
        // Safe: the slice is copied into an owned Vec before any Ruby code
        // (which could move/free the string) can run.
        let bytes = unsafe { blob.as_slice() }.to_vec();
        init_v8(); // is_valid() needs V8 initialized; idempotent.
        let blob = SnapshotBlob::new(bytes);
        // SAFETY: dropped within this statement.
        if blob.0.is_empty() || !unsafe { blob.startup_data() }.is_valid() {
            return Err(Error::new(
                err_class(ruby, "SnapshotError"),
                "invalid V8 snapshot blob (corrupt, truncated, or built for a different V8 version)",
            ));
        }
        Ok(Snapshot {
            blob: RefCell::new(blob),
        })
    }

    // warmup!(code) — re-snapshot the existing blob with |code| run in a
    // throwaway context, so its functions get pre-compiled into the blob's
    // code cache WITHOUT baking the run's heap state (V8's
    // WarmUpSnapshotDataBlob contract). Spike: returns nil (csim returns self).
    fn warmup(ruby: &Ruby, rb_self: &Self, code: String) -> Result<(), Error> {
        let base = rb_self.blob.borrow().clone();
        let blob = build_snapshot(&code, Some(&base), true)
            .map_err(|m| Error::new(err_class(ruby, "SnapshotError"), m))?;
        *rb_self.blob.borrow_mut() = blob;
        Ok(())
    }

    fn dump(ruby: &Ruby, rb_self: &Self) -> Value {
        ruby.str_from_slice(&rb_self.blob.borrow().0).as_value()
    }

    fn size(&self) -> usize {
        self.blob.borrow().0.len()
    }
}

impl JsModule {
    fn check_live(&self, ruby: &Ruby) -> Result<(), Error> {
        // Also refuse once the ISOLATE is disposed: the module's own flag stays
        // false, but the isolate (and the slot instantiate touches via iso_ptr
        // before run's guard) is gone — without this, instantiate after
        // iso.dispose is a use-after-free.
        if self.disposed.load(Ordering::SeqCst) || self.core.is_disposed() {
            return Err(Error::new(
                err_class(ruby, "DisposedError"),
                "disposed module",
            ));
        }
        Ok(())
    }
    // _instantiate(resolver): resolver is the Ruby block (passed as a Proc by
    // the lib wrapper). resolver.(specifier, referrer_url) must return a Module.
    fn instantiate(ruby: &Ruby, rb_self: &Self, resolver: Proc) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self
            .core
            .instantiate_module(ruby, rb_self.module_id, resolver)
    }
    // |report|: nil, or the name of the context global that reports the evaluation's rejection (`Request::EvaluateModule`).
    fn evaluate(ruby: &Ruby, rb_self: &Self, report: Option<String>) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self
            .core
            .evaluate_module(ruby, rb_self.module_id, report)
    }
    fn namespace(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self.core.module_namespace(ruby, rb_self.module_id)
    }
    // The V8 module status name ("uninstantiated", ...); the lib wrapper
    // exposes it as Module#status, a Symbol.
    fn status(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self.core.module_status(ruby, rb_self.module_id)
    }
    // True when top-level await appears anywhere in the module's LINKED import
    // graph (v8::Module::IsGraphAsync) — a dependency's await counts, which is
    // why no check on the source text alone can stand in for this. FALSE is the
    // load-bearing answer: V8 guarantees the evaluation promise is settled, so
    // #evaluate returning means the whole graph ran. True and it may have
    // returned with the body still suspended, while #status reads :evaluated
    // regardless (V8 folds its internal kEvaluatingAsync into kEvaluated).
    // Raises RustyRacer::RuntimeError unless the module is instantiated: before
    // linking there is no graph to walk.
    fn graph_async(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self.core.module_graph_async(ruby, rb_self.module_id)
    }
    // The module's script id (V8 Module::ScriptId) — what StackFrame#script_id /
    // an embedder's stack walk names its code by — or nil: a synthetic module, an
    // errored one. Modules V8's compilation cache shares (the same source and
    // filename) share it.
    fn script_id(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self.core.module_script_id(ruby, rb_self.module_id)
    }
    // [[specifier, attributes], …]: the module's requests (V8 GetModuleRequests),
    // each with its import attributes as a Hash, in source order — what linking
    // it will ask its resolve block for. A synthetic module has none.
    fn requests(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self.core.module_requests(ruby, rb_self.module_id)
    }
    // The bytecode cache produced at compile (produce_cache: true), as a binary
    // String, or nil. Persist it cross-process and pass back via cached_data:.
    fn cached_data(ruby: &Ruby, rb_self: &Self) -> Value {
        code_cache_value(ruby, rb_self.cached_data.as_ref())
    }
    // True if a cached_data: supplied at compile was stale/incompatible and V8
    // recompiled from source instead.
    fn cache_rejected(&self) -> bool {
        self.cache_rejected
    }
    // Serialize a bytecode cache from the module's CURRENT compile state, as a
    // binary String (or nil if V8 can't). Called AFTER #evaluate it captures the
    // inner functions V8 compiled while running — the warm-cache the compile-time
    // produce_cache: can't include (see Script#create_code_cache).
    fn create_code_cache(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        let bytes = rb_self.core.module_code_cache(ruby, rb_self.module_id)?;
        Ok(code_cache_value(ruby, bytes.as_ref()))
    }
    // Let go of the module now rather than when this wrapper is collected (see
    // JsFunction::dispose). Its url still answers while V8 keeps the module.
    fn dispose(&self) {
        if !self.disposed.swap(true, Ordering::SeqCst) {
            self.core.release(Released::Module(self.module_id));
        }
    }
    fn disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }
}

impl Script {
    fn check_live(&self, ruby: &Ruby) -> Result<(), Error> {
        // Also refuse once the isolate is disposed (see JsModule::check_live).
        if self.disposed.load(Ordering::SeqCst) || self.core.is_disposed() {
            return Err(Error::new(
                err_class(ruby, "DisposedError"),
                "disposed script",
            ));
        }
        Ok(())
    }
    // Run the (already-compiled) script and return its completion value. A
    // thrown exception is a RuntimeError; a timeout/stop a ScriptTerminatedError.
    fn run(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self.core.run_script(ruby, rb_self.script_id, false)
    }
    // Run it for its effect only, discarding the completion value (see
    // Context#eval_void) — what a <script> tag does.
    fn run_void(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self.core.run_script(ruby, rb_self.script_id, true)
    }
    // The script's V8 script id (UnboundScript::GetId), as Module#script_id: what
    // a stack frame of its code names it by. Scripts V8's compilation cache
    // shares (the same source and origin) share it.
    fn script_id(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self.core.unbound_script_id(ruby, rb_self.script_id)
    }
    fn cached_data(ruby: &Ruby, rb_self: &Self) -> Value {
        code_cache_value(ruby, rb_self.cached_data.as_ref())
    }
    fn cache_rejected(&self) -> bool {
        self.cache_rejected
    }
    // Serialize a bytecode cache from the script's CURRENT compile state, as a
    // binary String (or nil if V8 can't). Unlike compile(produce_cache: true) —
    // which caches only the top level, since V8 compiles inner functions lazily —
    // calling this AFTER #run captures the inner functions that actually ran, the
    // same warm-cache a browser keeps. Persist it and feed it back via cached_data:.
    fn create_code_cache(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        let bytes = rb_self.core.script_code_cache(ruby, rb_self.script_id)?;
        Ok(code_cache_value(ruby, bytes.as_ref()))
    }
    // Let go of the script now rather than when this wrapper is collected (see
    // JsFunction::dispose).
    fn dispose(&self) {
        if !self.disposed.swap(true, Ordering::SeqCst) {
            self.core.release(Released::Script(self.script_id));
        }
    }
    fn disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }
}

impl JsFunction {
    fn check_live(&self, ruby: &Ruby) -> Result<(), Error> {
        // Its realm's reset or dispose is found by the call itself (the handle is
        // gone from FunctionReg): that is not something this wrapper can see.
        if self.disposed.load(Ordering::SeqCst) || self.core.is_disposed() {
            return Err(Error::new(
                err_class(ruby, "DisposedError"),
                "disposed function",
            ));
        }
        Ok(())
    }
    fn call(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self
            .core
            .call_function(ruby, rb_self.context_id, rb_self.function_id, args, false)
    }
    fn call_void(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Value, Error> {
        rb_self.check_live(ruby)?;
        rb_self
            .core
            .call_function(ruby, rb_self.context_id, rb_self.function_id, args, true)
    }
    // Let go of the function now rather than when this wrapper is collected. Any
    // thread, any time: the Globals go at the end of the isolate's next op.
    fn dispose(&self) {
        if !self.disposed.swap(true, Ordering::SeqCst) {
            self.core.release(Released::Function(self.function_id));
        }
    }
    fn disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst) || self.core.is_disposed()
    }
}

impl Drop for JsFunction {
    fn drop(&mut self) {
        self.dispose();
    }
}

impl Drop for JsModule {
    fn drop(&mut self) {
        self.dispose();
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        self.dispose();
    }
}

// A bytecode cache as a binary (ASCII-8BIT) Ruby String, or nil when there's
// none — the shared return shape of #cached_data and #create_code_cache.
fn code_cache_value(ruby: &Ruby, bytes: Option<&Vec<u8>>) -> Value {
    match bytes {
        Some(b) => ruby.str_from_slice(b).as_value(),
        None => ruby.qnil().as_value(),
    }
}

// Map a ScriptCodeCache/ModuleCodeCache reply to its serialized bytes.
fn code_cache_from_reply(ruby: &Ruby, reply: VmReply) -> Result<Option<Vec<u8>>, Error> {
    match reply {
        VmReply::CodeCache(Ok(bytes)) => Ok(bytes),
        VmReply::CodeCache(Err(e)) => Err(vm_err(ruby, e)),
        _ => Err(Error::new(
            err_class(ruby, "InternalError"),
            "internal: unexpected code-cache reply",
        )),
    }
}

// Read a Ruby cached_data arg as raw bytes, refusing a non-binary string so a
// cache file read without 'rb' (silently transcoded) fails loudly rather than
// being consumed as garbage and rejected with no signal.
fn binary_bytes(
    ruby: &Ruby,
    cached_data: Option<magnus::RString>,
) -> Result<Option<Vec<u8>>, Error> {
    match cached_data {
        None => Ok(None),
        Some(s) => {
            let enc: String = s
                .funcall::<_, _, Value>("encoding", ())?
                .funcall("to_s", ())?;
            if enc != "ASCII-8BIT" {
                let cls = ruby
                    .class_object()
                    .const_get::<_, ExceptionClass>("EncodingError")?;
                return Err(Error::new(
                    cls,
                    format!("cached_data must be ASCII-8BIT (binary), got {enc}"),
                ));
            }
            Ok(Some(unsafe { s.as_slice() }.to_vec()))
        }
    }
}

fn vm_err(ruby: &Ruby, e: VmError) -> Error {
    match e {
        VmError::Parse(m, thrown) => {
            carrying_thrown(Error::new(err_class(ruby, "ParseError"), m), thrown)
        }
        VmError::Runtime(m) => Error::new(err_class(ruby, "RuntimeError"), m),
        VmError::JsError {
            message,
            backtrace,
            thrown,
        } => carrying_thrown(js_runtime_error(ruby, message, backtrace), thrown),
        VmError::Terminated => Error::new(
            err_class(ruby, "ScriptTerminatedError"),
            "JavaScript was terminated (timeout or stop)",
        ),
        VmError::OutOfMemory => Error::new(
            err_class(ruby, "V8OutOfMemoryError"),
            "JavaScript exceeded the isolate memory_limit",
        ),
        VmError::Disposed(m) => Error::new(err_class(ruby, "DisposedError"), m),
    }
}

// Build a RustyRacer::ScriptTerminatedError, attaching the JS stack the watchdog
// snapshotted at the timeout (top frame first) as both #js_backtrace and — when
// non-empty — the exception's Ruby backtrace, plus the top frame in the message
// so even plain logging names what was running. js_backtrace is None for a stop
// that isn't a watchdog timeout (e.g. Isolate#terminate), where no stack was
// captured; then #js_backtrace is [] and the Ruby backtrace is left intact.
fn terminated_error(ruby: &Ruby, js_backtrace: Option<Vec<String>>) -> Error {
    let class = err_class(ruby, "ScriptTerminatedError");
    let frames = js_backtrace.unwrap_or_default();
    let message = match frames.first() {
        Some(top) => format!("JavaScript was terminated (timeout or stop); running: {top}"),
        None => "JavaScript was terminated (timeout or stop)".to_string(),
    };
    let exc: Value = match class.funcall("new", (message.as_str(),)) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // Always expose #js_backtrace (even []) so the accessor is never nil.
    let _ = exc.funcall::<_, _, Value>("instance_variable_set", ("@js_backtrace", frames.clone()));
    // Only override the Ruby backtrace when we actually have JS frames — for a
    // bare stop, keep Ruby's own backtrace (the eval call site) instead of [].
    if !frames.is_empty() {
        let _ = exc.funcall::<_, _, Value>("set_backtrace", (frames,));
    }
    match magnus::Exception::from_value(exc) {
        Some(e) => Error::from(e),
        None => Error::new(class, message),
    }
}

// The ivar a Ruby exception carries its thrown value's serial in (`keep_thrown`),
// beside the message it was raised with.
const THROWN_IVAR: &str = "@__rusty_racer_thrown";

// |error| as an instance carrying |thrown|'s serial, for a host fn it propagates
// out of to throw the kept value on (`take_thrown`).
fn carrying_thrown(error: Error, thrown: Option<u64>) -> Error {
    let Some(serial) = thrown else {
        return error;
    };
    match error_to_exception(&error) {
        Some(exc) => {
            let Ok(message) = exc.funcall::<_, _, Value>("message", ()) else {
                return Error::from(exc);
            };
            let _ = exc
                .funcall::<_, _, Value>("instance_variable_set", (THROWN_IVAR, (serial, message)));
            Error::from(exc)
        }
        None => error,
    }
}

// The serial of the thrown value a host fn's raised |error| carries, if any — not
// when Ruby re-raised it with a message of its own (`raise e, 'other'` copies
// the ivar): that error says something the value does not.
fn thrown_serial_of(error: &Error) -> Option<u64> {
    let exc = error_to_exception(error)?;
    let (serial, message): (u64, Value) = exc
        .funcall::<_, _, Option<(u64, Value)>>("instance_variable_get", (THROWN_IVAR,))
        .ok()
        .flatten()?;
    let now: Value = exc.funcall("message", ()).ok()?;
    now.eql(message).ok()?.then_some(serial)
}

// Build a RustyRacer::RuntimeError carrying the JS stack as its Ruby backtrace.
// Constructs the exception instance so we can set_backtrace before raising;
// falls back to a plain Error if any of that fails.
fn js_runtime_error(ruby: &Ruby, message: String, backtrace: Vec<String>) -> Error {
    let class = err_class(ruby, "RuntimeError");
    let exc: Value = match class.funcall("new", (message.as_str(),)) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // Always set it (even to []) so an empty/absent JS stack doesn't let Ruby
    // backfill the backtrace with host-side (magnus) frames.
    let _ = exc.funcall::<_, _, Value>("set_backtrace", (backtrace,));
    match magnus::Exception::from_value(exc) {
        Some(e) => Error::from(e),
        None => Error::new(class, message),
    }
}

// A `host_defined:` argument: nil for none, else a primitive — an Integer, a
// Float, a String, true or false — that a ScriptOrigin can carry.
fn host_defined_arg(ruby: &Ruby, value: Value) -> Result<Option<JsVal>, Error> {
    if value.is_nil() {
        return Ok(None);
    }
    // (…a Symbol marshals as a String would, but names nothing a script was given: refused, as any other value is)
    if magnus::Symbol::from_value(value).is_some()
        || magnus::value::StaticSymbol::from_value(value).is_some()
    {
        return Err(Error::new(
            ruby.exception_arg_error(),
            "host_defined: must be nil, an Integer, a Float, a String, true or false",
        ));
    }
    match ruby_to_jsval(value)? {
        v @ (JsVal::Bool(_)
        | JsVal::Int(_)
        | JsVal::Num(_)
        | JsVal::Str(_)
        | JsVal::BigInt { .. }) => Ok(Some(v)),
        _ => Err(Error::new(
            ruby.exception_arg_error(),
            "host_defined: must be nil, an Integer, a Float, a String, true or false",
        )),
    }
}

// A resolve block returns a RustyRacer::Module (or nil for a genuinely-
// unresolved import); pull its module_id so the V8 side can look up the V8
// module. Verifies the module belongs to THIS isolate (core identity), since
// module ids are per-isolate and a foreign id would alias a local one. A
// raised block propagates as Err (not silently swallowed into "not found").
// The block is handed (specifier, referrer_url, attributes) — a lambda of two
// parameters the first two alone, as it always was.
fn resolve_module_via_ruby(
    core: &Core,
    resolve: Proc,
    specifier: &str,
    referrer_url: &str,
    attributes: &[(String, String)],
) -> Result<Option<i32>, Error> {
    let ruby = Ruby::get().unwrap();
    let ret: Value = if !takes_three(resolve)? {
        resolve.call((specifier, referrer_url))?
    } else {
        resolve.call((specifier, referrer_url, attributes_hash(&ruby, attributes)?))?
    };
    module_id_of(&ruby, core, ret)
}

// Whether a resolve block takes a third argument: any proc does (it drops what it
// has no parameter for); a lambda one with a rest parameter, or three in all.
fn takes_three(resolve: Proc) -> Result<bool, Error> {
    if !resolve.is_lambda() {
        return Ok(true);
    }
    let arity = resolve.arity();
    if arity >= 0 {
        return Ok(arity >= 3);
    }
    let parameters: RArray = resolve.funcall("parameters", ())?;
    let mut count = 0;
    for parameter in parameters.into_iter() {
        let kind: magnus::Symbol = RArray::try_convert(parameter)?.entry(0)?;
        match kind.name()?.as_ref() {
            "rest" => return Ok(true),
            "req" | "opt" => count += 1,
            _ => {}
        }
    }
    Ok(count >= 3)
}

// The id of the RustyRacer::Module |value| — None for nil, or a disposed one —
// of the isolate |core|.
fn module_id_of(ruby: &Ruby, core: &Core, value: Value) -> Result<Option<i32>, Error> {
    if value.is_nil() {
        return Ok(None); // legitimately unresolved
    }
    let obj = magnus::typed_data::Obj::<JsModule>::try_convert(value).map_err(|_| {
        Error::new(
            ruby.exception_type_error(),
            "module resolver must return a RustyRacer::Module or nil",
        )
    })?;
    if !std::ptr::eq(Arc::as_ptr(&obj.core), core as *const Core) {
        return Err(Error::new(
            err_class(ruby, "Error"),
            "module resolver returned a Module of another isolate",
        ));
    }
    if obj.disposed.load(Ordering::SeqCst) {
        return Ok(None);
    }
    Ok(Some(obj.module_id))
}

impl DynamicImport {
    fn specifier(&self) -> String {
        self.specifier.clone()
    }
    // The name of the script import() was called from (its filename), or nil.
    fn referrer(&self) -> Option<String> {
        self.referrer.clone()
    }
    // {key => value} of its `with` options' import attributes.
    fn attributes(ruby: &Ruby, rb_self: &Self) -> Result<RHash, Error> {
        attributes_hash(ruby, &rb_self.attributes)
    }
    // The `host_defined:` value of the script import() was called from, or nil.
    fn host_defined(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        match &rb_self.host_defined {
            Some(value) => marshal::jsval_to_ruby(ruby, value),
            None => Ok(ruby.qnil().as_value()),
        }
    }
    // The realm import() was called in: a module it is resolved with is of it.
    fn context(&self) -> Context {
        Context {
            core: self.core.clone(),
            id: self.context_id,
            disposed: AtomicBool::new(false),
        }
    }
    fn is_settled(&self) -> bool {
        self.settled.load(Ordering::SeqCst)
    }
    fn settle(&self, ruby: &Ruby, settle: Settle, resolve: Option<Proc>) -> Result<bool, Error> {
        if self.settled.load(Ordering::SeqCst) || self.core.is_disposed() {
            return Ok(false);
        }
        let (ran, settled) = self.core.settle_import(ruby, self.id, settle, resolve)?;
        if ran {
            self.settled.store(true, Ordering::SeqCst);
        }
        settled
    }
    // _resolve(module, block): settle it with |module| — linked by |block| where
    // it is not yet (as Module#instantiate's), and evaluated — the promise then
    // fulfilled with its namespace, or rejected with what failed.
    fn resolve(
        ruby: &Ruby,
        rb_self: &Self,
        module: Value,
        block: Option<Proc>,
    ) -> Result<bool, Error> {
        let Some(module_id) = module_id_of(ruby, &rb_self.core, module)? else {
            return Err(Error::new(
                ruby.exception_arg_error(),
                "resolve needs a RustyRacer::Module that is not disposed",
            ));
        };
        rb_self.settle(ruby, Settle::Module(module_id), block)
    }
    // reject(value): rejected with |value|, marshalled into its realm.
    fn reject(ruby: &Ruby, rb_self: &Self, value: Value) -> Result<bool, Error> {
        let value = ruby_to_jsval(value)?;
        rb_self.settle(ruby, Settle::Reject(value), None)
    }
    // reject_with(path, *args): rejected with what the function at |path| (as
    // Context#call names one, in its realm) returns — or throws.
    fn reject_with(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<bool, Error> {
        let Some((path, args)) = args.split_first() else {
            return Err(Error::new(
                ruby.exception_arg_error(),
                "reject_with needs a function path",
            ));
        };
        let path = String::try_convert(*path)?;
        let args = js_args(args)?;
        rb_self.settle(ruby, Settle::RejectWith { path, args }, None)
    }
}

impl Drop for DynamicImport {
    fn drop(&mut self) {
        if !self.settled.swap(true, Ordering::SeqCst) {
            self.core.release(Released::Import(self.id));
        }
    }
}

#[magnus::init]
fn init(ruby: &Ruby) -> Result<(), Error> {
    install_classes(ruby)
}

// Define the RustyRacer::* Ruby classes/modules. Split out of the magnus init so
// an embedder that links rusty_racer as a LIBRARY (rather than loading its gem
// .so) can build its own cdylib and call this from its own `#[magnus::init]` —
// e.g. capybara-simulated, which links rusty_racer + a native DOM into one
// extension. Standalone gem use goes through `init` above; both define the exact
// same surface.
pub fn install_classes(ruby: &Ruby) -> Result<(), Error> {
    let module = ruby.define_module("RustyRacer")?;
    // The argument that crosses into JS as the realm's host object (host_object).
    module.const_set("HOST_OBJECT", ruby.get_inner(&marshal::HOST_OBJECT))?;

    // The isolate (VM) + its isolate-level ops; hands out Contexts.
    let isolate = module.define_class("Isolate", ruby.class_object())?;
    // keyword-arg wrapper Isolate.new(snapshot:, ...) lives in lib/rusty_racer.rb
    isolate.define_singleton_method("_new", function!(Isolate::new, 5))?;
    isolate.define_method("context", method!(Isolate::context, 0))?;
    isolate.define_method("create_context", method!(Isolate::create_context, 0))?;
    isolate.define_method("terminate", method!(Isolate::terminate, 0))?;
    isolate.define_method(
        "perform_microtask_checkpoint",
        method!(Isolate::perform_microtask_checkpoint, 0),
    )?;
    // lib keeps the proc in an ivar (GC liveness) and calls this primitive.
    isolate.define_method(
        "_set_dynamic_import_handler",
        method!(Isolate::set_dynamic_import_handler, 1),
    )?;
    isolate.define_method("heap_statistics", method!(Isolate::heap_statistics, 0))?;
    isolate.define_method(
        "low_memory_notification",
        method!(Isolate::low_memory_notification, 0),
    )?;
    isolate.define_method("pump_message_loop", method!(Isolate::pump_message_loop, 0))?;
    isolate.define_method("dispose", method!(Isolate::dispose, 0))?;
    isolate.define_method("disposed?", method!(Isolate::disposed, 0))?;

    // A v8::Context (realm): eval/call/attach/compile_module.
    let context = module.define_class("Context", ruby.class_object())?;
    // Backs both keyword-arg wrappers in lib: Context#eval(source, timeout_ms:,
    // filename:), #eval_void and #eval_primitive, which differ only in the 4th arg (what they keep of the completion value).
    context.define_method("_eval", method!(Context::eval, 4))?;
    context.define_method("call", method!(Context::call, -1))?;
    context.define_method("call_void", method!(Context::call_void, -1))?;
    context.define_method("function", method!(Context::function, 1))?;
    context.define_method("attach", method!(Context::attach, 2))?;
    context.define_method("attach_many", method!(Context::attach_many, 1))?;
    context.define_method("reset", method!(Context::reset, 0))?;
    context.define_method("id", method!(Context::id, 0))?;
    // keyword-arg wrappers Context#compile_module / #compile (source, ...) in lib.
    context.define_method("_compile_module", method!(Context::compile_module, 6))?;
    context.define_method("_compile", method!(Context::compile, 6))?;
    context.define_method("_synthetic_module", method!(Context::synthetic_module, 4))?;
    context.define_method("dispose", method!(Context::dispose, 0))?;
    context.define_method("disposed?", method!(Context::disposed, 0))?;

    // Classic compiled script: Context#compile -> #run / #cached_data.
    let script = module.define_class("Script", ruby.class_object())?;
    script.define_method("run", method!(Script::run, 0))?;
    script.define_method("run_void", method!(Script::run_void, 0))?;
    script.define_method("script_id", method!(Script::script_id, 0))?;
    script.define_method("cached_data", method!(Script::cached_data, 0))?;
    script.define_method("cache_rejected?", method!(Script::cache_rejected, 0))?;
    script.define_method("create_code_cache", method!(Script::create_code_cache, 0))?;
    script.define_method("dispose", method!(Script::dispose, 0))?;
    script.define_method("disposed?", method!(Script::disposed, 0))?;

    // A resolved function: Context#function -> #call / #call_void.
    let import = module.define_class("DynamicImport", ruby.class_object())?;
    import.define_method("specifier", method!(DynamicImport::specifier, 0))?;
    import.define_method("referrer", method!(DynamicImport::referrer, 0))?;
    import.define_method("attributes", method!(DynamicImport::attributes, 0))?;
    import.define_method("host_defined", method!(DynamicImport::host_defined, 0))?;
    import.define_method("context", method!(DynamicImport::context, 0))?;
    import.define_method("settled?", method!(DynamicImport::is_settled, 0))?;
    import.define_method("_resolve", method!(DynamicImport::resolve, 2))?;
    import.define_method("reject", method!(DynamicImport::reject, 1))?;
    import.define_method("reject_with", method!(DynamicImport::reject_with, -1))?;
    let function = module.define_class("Function", ruby.class_object())?;
    function.define_method("call", method!(JsFunction::call, -1))?;
    function.define_method("call_void", method!(JsFunction::call_void, -1))?;
    function.define_method("dispose", method!(JsFunction::dispose, 0))?;
    function.define_method("disposed?", method!(JsFunction::disposed, 0))?;

    // V8 startup blob: Snapshot.new(code) -> Isolate.new(snapshot:).
    let snapshot = module.define_class("Snapshot", ruby.class_object())?;
    snapshot.define_singleton_method("new", function!(Snapshot::new, -1))?;
    snapshot.define_singleton_method("load", function!(Snapshot::load, 1))?;
    snapshot.define_method("warmup!", method!(Snapshot::warmup, 1))?;
    snapshot.define_method("dump", method!(Snapshot::dump, 0))?;
    snapshot.define_method("size", method!(Snapshot::size, 0))?;

    // Thin ES-module handle: Context#compile_module -> instantiate/evaluate.
    let jsmodule = module.define_class("Module", ruby.class_object())?;
    jsmodule.define_method("_instantiate", method!(JsModule::instantiate, 1))?;
    jsmodule.define_method("_evaluate", method!(JsModule::evaluate, 1))?;
    jsmodule.define_method("namespace", method!(JsModule::namespace, 0))?;
    jsmodule.define_method("_status", method!(JsModule::status, 0))?;
    jsmodule.define_method("graph_async?", method!(JsModule::graph_async, 0))?;
    jsmodule.define_method("requests", method!(JsModule::requests, 0))?;
    jsmodule.define_method("script_id", method!(JsModule::script_id, 0))?;
    jsmodule.define_method("cached_data", method!(JsModule::cached_data, 0))?;
    jsmodule.define_method("cache_rejected?", method!(JsModule::cache_rejected, 0))?;
    jsmodule.define_method("create_code_cache", method!(JsModule::create_code_cache, 0))?;
    jsmodule.define_method("dispose", method!(JsModule::dispose, 0))?;
    jsmodule.define_method("disposed?", method!(JsModule::disposed, 0))?;

    // A JS Map marshals to this Hash subclass (not a plain Hash) so the reverse
    // direction can tell it apart from a JS Object — also a Hash — and rebuild a
    // JS Map instead of a plain object. It behaves exactly like a Hash (so
    // `assert_kind_of Hash` / `h[k]` still work); users may also construct one to
    // hand a JS Map to JS. See marshal.rs.
    module.define_class(
        "JSMap",
        ruby.class_object().const_get::<_, magnus::RClass>("Hash")?,
    )?;

    let platform = module.define_module("Platform")?;
    platform.define_singleton_method("set_flags!", function!(platform_set_flags, -1))?;

    // Version tag for keying cross-process bytecode caches; changes when the V8
    // version/flags change so a stale cache can be discarded (avoids SEGV).
    module.define_singleton_method(
        "cached_data_version_tag",
        function!(cached_data_version_tag, 0),
    )?;
    // Observability for the thread-confined lifecycle (see Drop for Core).
    module.define_singleton_method("live_isolate_count", function!(live_isolate_count, 0))?;
    module.define_singleton_method("leaked_isolate_count", function!(leaked_isolate_count, 0))?;
    module.define_singleton_method(
        "pending_transfer_count",
        function!(pending_transfer_count, 0),
    )?;
    Ok(())
}
