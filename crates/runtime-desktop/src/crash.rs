//! Crash breadcrumbs for Windows Desktop Phoenix, under `<home>`
//! (`%LOCALAPPDATA%\DiscordPhoenix\sunbird`):
//!
//! - `crash.log`: one line per fatal exception from a vectored handler, per
//!   panic in this library from the panic hook, and per `ExitProcess` from
//!   `DllMain`, plus a `#` line per session. Addresses read `D+rva` inside
//!   `Discord.exe` and `P+rva` inside this library.
//! - `sunbird.log`: every Sunbird log line as the console ring keeps it
//!   (scrubbed of secret settings), rotated to `sunbird.log.1` at 2 MiB.
//!
//! Deaths of Discord with this library left no Windows Error Reporting event
//! and no dump, which fits Discord's in-process crash reporter taking the
//! exception in its unhandled exception filter and terminating. A vectored
//! handler runs before that filter, and never handles an exception itself.
//! `__fastfail` (a Rust abort, in Discord or here) skips every handler: only
//! the panic hook sees ours, so a death with neither a line nor an `exit` line
//! points at a fast fail or `TerminateProcess`.

use std::{
   cell::UnsafeCell,
   ffi::c_void,
   fmt::Write as _,
   fs::{
      File,
      OpenOptions,
   },
   io::Write as _,
   path::{
      Path,
      PathBuf,
   },
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicU32,
         AtomicUsize,
         Ordering,
      },
   },
};

const CRASH_LOG: &str = "crash.log";
const SUNBIRD_LOG: &str = "sunbird.log";
const SUNBIRD_LOG_OLD: &str = "sunbird.log.1";
const LOG_CAP: u64 = 2 * 1024 * 1024;
/// `crash.log` is cut back to nothing past this when a session opens it.
const CRASH_CAP: u64 = 1024 * 1024;

/// Access violations and C++ exceptions (which a Rust panic in Discord raises
/// when it unwinds) are often first-chance ones Discord, Windows or a driver
/// handles itself, usually from the same place each time. Each place (the
/// faulting address, or the thrown type) gets [`PER_PLACE`] lines, up to
/// [`MAX_FIRST_CHANCE`] lines a run, so a crash from a new place is still
/// written after hours of handled ones.
const PER_PLACE: u32 = 2;
const MAX_FIRST_CHANCE: u32 = 200;
const PLACES: usize = 128;
const MAX_FATAL: u32 = 20;
const MAX_PANICS: u32 = 50;

const FRAMES: usize = 24;
/// Frames a panic line names.
const CAPTURE: u32 = 32;
/// How far above the fault's `rsp` the scan for return addresses reads.
const SCAN_BYTES: usize = 64 * 1024;
const SCAN_KEEP: usize = 16;

const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
const ACCESS_VIOLATION: u32 = 0xC000_0005;
const IN_PAGE_ERROR: u32 = 0xC000_0006;
const CPP_EXCEPTION: u32 = 0xE06D_7363;
const FATAL: [u32; 12] = [
   0x8000_0003, // breakpoint
   0xC000_001D, // illegal instruction (`ud2`, Rust's `intrinsics::abort`)
   0xC000_0025, // noncontinuable
   0xC000_008C, // array bounds exceeded
   0xC000_0094, // integer divide by zero
   0xC000_0095, // integer overflow
   0xC000_0096, // privileged instruction
   0xC000_00FD, // stack overflow
   0xC000_0374, // heap corruption
   0xC000_0409, // stack buffer overrun / fast fail, when raised
   0xC000_0420, // assertion failure
   0xC000_0602, // fail fast, when raised
];

const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 4;
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 2;

/// `CONTEXT` offsets on x86-64.
const CONTEXT_SIZE: usize = 0x4D0;
const CONTEXT_RSP: usize = 0x98;
const CONTEXT_RIP: usize = 0xF8;

#[repr(C)]
struct ExceptionRecord {
   code:    u32,
   flags:   u32,
   record:  *mut Self,
   address: *mut c_void,
   params:  u32,
   info:    [usize; 15],
}

#[repr(C)]
struct ExceptionPointers {
   record:  *mut ExceptionRecord,
   context: *mut Context,
}

#[repr(C, align(16))]
struct Context([u8; CONTEXT_SIZE]);

impl Context {
   fn get(&self, at: usize) -> usize {
      let mut word = [0; size_of::<usize>()];
      word.copy_from_slice(&self.0[at..at + size_of::<usize>()]);
      usize::from_le_bytes(word)
   }

   fn set(&mut self, at: usize, value: usize) {
      self.0[at..at + size_of::<usize>()].copy_from_slice(&value.to_le_bytes());
   }
}

#[repr(C)]
struct SystemTime {
   year:         u16,
   month:        u16,
   day_of_week:  u16,
   day:          u16,
   hour:         u16,
   minute:       u16,
   second:       u16,
   milliseconds: u16,
}

type Handler = unsafe extern "system" fn(*mut ExceptionPointers) -> i32;

#[link(name = "kernel32")]
unsafe extern "system" {
   fn AddVectoredExceptionHandler(first: u32, handler: Handler) -> *mut c_void;
   fn GetCurrentThreadId() -> u32;
   fn GetCurrentProcessId() -> u32;
   fn GetLocalTime(out: *mut SystemTime);
   fn GetModuleHandleW(name: *const u16) -> *mut c_void;
   fn GetModuleHandleExW(flags: u32, name: *const u16, module: *mut *mut c_void) -> i32;
   fn RtlCaptureStackBackTrace(
      skip: u32,
      count: u32,
      frames: *mut *mut c_void,
      hash: *mut u32,
   ) -> u16;
   fn RtlLookupFunctionEntry(pc: usize, base: *mut usize, history: *mut c_void) -> *mut c_void;
   fn RtlVirtualUnwind(
      kind: u32,
      base: usize,
      pc: usize,
      entry: *mut c_void,
      context: *mut Context,
      handler_data: *mut *mut c_void,
      establisher: *mut usize,
      pointers: *mut c_void,
   ) -> *mut c_void;
}

/// An image's extent and its executable sections.
#[derive(Clone, Copy)]
struct Module {
   tag:   &'static str,
   base:  usize,
   end:   usize,
   code:  [(usize, usize); 4],
   codes: usize,
}

impl Module {
   /// Reads the headers of the image mapped at `base`.
   ///
   /// # Safety
   ///
   /// `base` is a loaded module's handle.
   unsafe fn at(tag: &'static str, base: *mut c_void) -> Option<Self> {
      if base.is_null() {
         return None;
      }
      let base = base as usize;
      // SAFETY: a loaded image maps its DOS, NT and section headers, which
      // these offsets read as the PE32+ format lays them out.
      unsafe {
         let read16 = |at: usize| ((base + at) as *const u16).read_unaligned();
         let read32 = |at: usize| ((base + at) as *const u32).read_unaligned();
         let nt = read32(0x3C) as usize;
         if read32(nt) != 0x4550 {
            return None;
         }
         let sections = usize::from(read16(nt + 6));
         let optional = usize::from(read16(nt + 20));
         let size = read32(nt + 24 + 56) as usize;
         let mut module = Self {
            tag,
            base,
            end: base + size,
            code: [(0, 0); 4],
            codes: 0,
         };
         for index in 0..sections {
            let header = nt + 24 + optional + index * 40;
            if read32(header + 36) & IMAGE_SCN_MEM_EXECUTE == 0 || module.codes == module.code.len()
            {
               continue;
            }
            let start = base + read32(header + 12) as usize;
            module.code[module.codes] = (start, start + read32(header + 8) as usize);
            module.codes += 1;
         }
         Some(module)
      }
   }

   const fn contains(&self, addr: usize) -> bool {
      addr >= self.base && addr < self.end
   }

   fn in_code(&self, addr: usize) -> bool {
      self.code[..self.codes]
         .iter()
         .any(|&(start, end)| addr >= start && addr < end)
   }

   /// Whether `addr`, inside code, follows a `call`: `E8 rel32`, or `FF /2`
   /// through a register, `[reg]`, `[reg+disp8]`, `[rip+disp32]` or
   /// `[reg+disp32]`, with or without a SIB byte.
   fn after_call(&self, addr: usize) -> bool {
      let Some(at) = addr.checked_sub(7).filter(|&at| self.in_code(at)) else {
         return false;
      };
      // SAFETY: `at..addr` lies inside one of this image's mapped executable
      // sections (`in_code` holds for both ends).
      let bytes = unsafe { std::slice::from_raw_parts(at as *const u8, 7) };
      let call_rm = |modrm: u8, mode: u8| modrm & 0x38 == 0x10 && modrm >> 6 == mode;
      let rm = |modrm: u8| modrm & 7;
      bytes[2] == 0xE8
         || (bytes[5] == 0xFF
            && (call_rm(bytes[6], 3) || (call_rm(bytes[6], 0) && !matches!(rm(bytes[6]), 4 | 5))))
         || (bytes[4] == 0xFF
            && (call_rm(bytes[5], 1) || (call_rm(bytes[5], 0) && rm(bytes[5]) == 4)))
         || (bytes[3] == 0xFF && call_rm(bytes[4], 1) && rm(bytes[4]) == 4)
         || (bytes[1] == 0xFF
            && (call_rm(bytes[2], 2) || (call_rm(bytes[2], 0) && rm(bytes[2]) == 5)))
         || (bytes[0] == 0xFF && call_rm(bytes[1], 2) && rm(bytes[1]) == 4)
   }
}

/// A fixed buffer lines are formatted into without allocating; it drops what
/// doesn't fit.
struct Line {
   bytes: [u8; 4096],
   len:   usize,
}

impl std::fmt::Write for Line {
   fn write_str(&mut self, text: &str) -> std::fmt::Result {
      let room = self.bytes.len() - 2 - self.len;
      let take = text.len().min(room);
      self.bytes[self.len..self.len + take].copy_from_slice(&text.as_bytes()[..take]);
      self.len += take;
      Ok(())
   }
}

impl Line {
   fn finish(&mut self) -> &[u8] {
      self.bytes[self.len..self.len + 2].copy_from_slice(b"\r\n");
      &self.bytes[..self.len + 2]
   }
}

/// The handler's line and the context it unwinds, owned by whoever set
/// [`BUSY`].
struct Scratch {
   line:    UnsafeCell<Line>,
   context: UnsafeCell<Context>,
}

// SAFETY: only the thread that swapped `BUSY` from false to true touches it,
// until it stores false again.
unsafe impl Sync for Scratch {}

static SCRATCH: Scratch = Scratch {
   line:    UnsafeCell::new(Line {
      bytes: [0; 4096],
      len:   0,
   }),
   context: UnsafeCell::new(Context([0; CONTEXT_SIZE])),
};
static BUSY: AtomicBool = AtomicBool::new(false);

static CRASH: OnceLock<File> = OnceLock::new();
static MODULES: OnceLock<[Option<Module>; 2]> = OnceLock::new();
static FIRST_CHANCE_LINES: AtomicU32 = AtomicU32::new(0);
static FATAL_LINES: AtomicU32 = AtomicU32::new(0);
static PANIC_LINES: AtomicU32 = AtomicU32::new(0);
/// Places seen, 0 for a free slot, and how many lines each has had.
static SEEN: [(AtomicUsize, AtomicU32); PLACES] =
   [const { (AtomicUsize::new(0), AtomicU32::new(0)) }; PLACES];

struct Mirror {
   dir:  PathBuf,
   file: File,
   size: u64,
}

static MIRROR: Mutex<Option<Mirror>> = Mutex::new(None);

/// Opens both logs under `home` and installs the handler and the panic hook.
/// Runs once, from `DllMain`, before the logger is set.
pub fn install(home: &Path) {
   static ONCE: AtomicBool = AtomicBool::new(false);
   if ONCE.swap(true, Ordering::AcqRel) {
      return;
   }
   if std::fs::create_dir_all(home).is_err() {
      return;
   }
   // SAFETY: a null name asks for the process's executable; the address flag
   // asks for the module holding this function, without a reference.
   let modules = unsafe {
      let mut ours = std::ptr::null_mut();
      GetModuleHandleExW(
         GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
         (install as *const ()).cast::<u16>(),
         &raw mut ours,
      );
      [
         Module::at("D", GetModuleHandleW(std::ptr::null())),
         Module::at("P", ours),
      ]
   };
   let _ = MODULES.set(modules);

   let crash = home.join(CRASH_LOG);
   if std::fs::metadata(&crash).is_ok_and(|meta| meta.len() > CRASH_CAP) {
      let _ = std::fs::remove_file(&crash);
   }
   if let Ok(file) = OpenOptions::new().append(true).create(true).open(&crash) {
      let _ = CRASH.set(file);
      session_line(&modules);
   }
   open_mirror(home.to_path_buf());

   // SAFETY: `on_exception` has the handler's ABI and lives as long as the
   // process; 0 puts it after Discord's own vectored handlers.
   unsafe { AddVectoredExceptionHandler(0, on_exception) };
   let previous = std::panic::take_hook();
   std::panic::set_hook(Box::new(move |info| {
      on_panic(info);
      previous(info);
   }));
}

fn session_line(modules: &[Option<Module>; 2]) {
   let mut line = String::new();
   let _ = write!(
      line,
      "# {} session pid={} sunbird {} (D = Discord.exe",
      now(),
      // SAFETY: no preconditions.
      unsafe { GetCurrentProcessId() },
      env!("CARGO_PKG_VERSION"),
   );
   for module in modules.iter().flatten() {
      let _ = write!(line, ", {}@{:#x}", module.tag, module.base);
   }
   line.push_str(", P = phoenix.dll)\r\n");
   append_crash(line.as_bytes());
}

fn append_crash(bytes: &[u8]) {
   if let Some(mut file) = CRASH.get() {
      let _ = file.write_all(bytes);
   }
}

/// `2026-11-27 17:11:58.607`, written without allocating.
struct Now(SystemTime);

fn now() -> Now {
   let mut time = SystemTime {
      year:         0,
      month:        0,
      day_of_week:  0,
      day:          0,
      hour:         0,
      minute:       0,
      second:       0,
      milliseconds: 0,
   };
   // SAFETY: fills the struct it is handed.
   unsafe { GetLocalTime(&raw mut time) };
   Now(time)
}

impl std::fmt::Display for Now {
   fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      let t = &self.0;
      write!(
         f,
         "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
         t.year, t.month, t.day, t.hour, t.minute, t.second, t.milliseconds
      )
   }
}

/// `addr` as `D+0x..` or `P+0x..`, else absolute.
struct Place(usize);

impl std::fmt::Display for Place {
   fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      let module = MODULES.get().and_then(|modules| {
         modules
            .iter()
            .flatten()
            .find(|module| module.contains(self.0))
      });
      match module {
         Some(module) => write!(f, "{}+{:#x}", module.tag, self.0 - module.base),
         None => write!(f, "{:#x}", self.0),
      }
   }
}

fn in_our_code(addr: usize) -> bool {
   MODULES.get().is_some_and(|modules| {
      modules
         .iter()
         .flatten()
         .any(|module| module.in_code(addr) && module.after_call(addr))
   })
}

/// This thread's committed stack, `[limit, base)`.
fn stack_bounds() -> (usize, usize) {
   let (base, limit): (usize, usize);
   // SAFETY: on x86-64 Windows `gs` addresses this thread's TEB, which starts
   // with the `NT_TIB` fields `ExceptionList`, `StackBase` and `StackLimit`.
   unsafe {
      std::arch::asm!(
         "mov {base}, gs:[0x08]",
         "mov {limit}, gs:[0x10]",
         base = out(reg) base,
         limit = out(reg) limit,
         options(nostack, readonly, preserves_flags),
      );
   }
   (limit, base)
}

/// Whether `record` gets a line.
fn wanted(record: &ExceptionRecord) -> bool {
   match record.code {
      ACCESS_VIOLATION | IN_PAGE_ERROR => first_chance(record.address as usize),
      // The `ThrowInfo` names the thrown type.
      CPP_EXCEPTION => {
         first_chance(if record.params >= 3 {
            record.info[2]
         } else {
            0
         })
      },
      code if FATAL.contains(&code) => FATAL_LINES.fetch_add(1, Ordering::Relaxed) < MAX_FATAL,
      _ => false,
   }
}

fn first_chance(place: usize) -> bool {
   if FIRST_CHANCE_LINES.load(Ordering::Relaxed) >= MAX_FIRST_CHANCE {
      return false;
   }
   let place = place.max(1);
   let count = SEEN.iter().find_map(|(slot, count)| {
      match slot.compare_exchange(0, place, Ordering::AcqRel, Ordering::Acquire) {
         Ok(_) => Some(count),
         Err(held) => (held == place).then_some(count),
      }
   });
   // With every slot taken, places past them share the run's cap alone.
   let fresh = count.is_none_or(|count| count.fetch_add(1, Ordering::Relaxed) < PER_PLACE);
   fresh && FIRST_CHANCE_LINES.fetch_add(1, Ordering::Relaxed) < MAX_FIRST_CHANCE
}

/// Appends a line for the fatal exceptions, and passes every exception on.
unsafe extern "system" fn on_exception(pointers: *mut ExceptionPointers) -> i32 {
   // SAFETY: Windows hands the handler the live exception's record and
   // context; both are checked for null.
   let (record, context) = unsafe {
      match pointers.as_ref() {
         Some(pointers) => (pointers.record.as_ref(), pointers.context.as_ref()),
         None => return EXCEPTION_CONTINUE_SEARCH,
      }
   };
   let (Some(record), Some(context)) = (record, context) else {
      return EXCEPTION_CONTINUE_SEARCH;
   };
   if CRASH.get().is_none() || !wanted(record) {
      return EXCEPTION_CONTINUE_SEARCH;
   }
   // Another thread is writing, or this one faulted inside the handler.
   if BUSY.swap(true, Ordering::Acquire) {
      return EXCEPTION_CONTINUE_SEARCH;
   }
   // SAFETY: `BUSY` gives this thread the scratch until it is released.
   let (line, copy) = unsafe { (&mut *SCRATCH.line.get(), &mut *SCRATCH.context.get()) };
   line.len = 0;
   write_exception(line, record, context, copy);
   append_crash(line.finish());
   BUSY.store(false, Ordering::Release);
   EXCEPTION_CONTINUE_SEARCH
}

fn write_exception(
   line: &mut Line,
   record: &ExceptionRecord,
   context: &Context,
   copy: &mut Context,
) {
   let _ = write!(
      line,
      "{} tid={} code={:#010x} flags={:#x} at={}",
      now(),
      // SAFETY: no preconditions.
      unsafe { GetCurrentThreadId() },
      record.code,
      record.flags,
      Place(record.address as usize),
   );
   if record.code == CPP_EXCEPTION && record.params >= 4 {
      let _ = write!(line, " throw={}", Place(record.info[2]));
   }
   let params = (record.params as usize).min(record.info.len());
   if matches!(record.code, ACCESS_VIOLATION | IN_PAGE_ERROR) && params >= 2 {
      let kind = match record.info[0] {
         0 => "read",
         1 => "write",
         8 => "exec",
         _ => "?",
      };
      let _ = write!(line, " av={kind}@{:#x}", record.info[1]);
      if record.code == IN_PAGE_ERROR && params >= 3 {
         let _ = write!(line, " status={:#x}", record.info[2]);
      }
   }
   let rsp = context.get(CONTEXT_RSP);
   let _ = write!(line, " rsp={rsp:#x} unwind=[");
   copy.0.copy_from_slice(&context.0);
   unwind(line, copy);
   line.write_str("] scan=[").ok();
   scan(line, rsp);
   line.write_str("]").ok();
}

/// Writes the faulting frame and its callers, walked with the images'
/// unwind data from a copy of the fault's context.
fn unwind(line: &mut Line, context: &mut Context) {
   let (limit, base) = stack_bounds();
   for frame in 0..FRAMES {
      let pc = context.get(CONTEXT_RIP);
      let rsp = context.get(CONTEXT_RSP);
      if pc == 0 || rsp < limit || rsp >= base {
         break;
      }
      let _ = write!(line, "{}{}", if frame == 0 { "" } else { "," }, Place(pc));
      let mut image = 0;
      // SAFETY: looks `pc` up in the loaded images' function tables.
      let entry = unsafe { RtlLookupFunctionEntry(pc, &raw mut image, std::ptr::null_mut()) };
      if entry.is_null() {
         // A leaf, or code without unwind data (a hook island): its return
         // address is on top.
         if rsp + 8 > base {
            break;
         }
         // SAFETY: `rsp..rsp + 8` lies inside this thread's committed stack.
         let ret = unsafe { (rsp as *const usize).read() };
         context.set(CONTEXT_RIP, ret);
         context.set(CONTEXT_RSP, rsp + 8);
      } else {
         let mut data = std::ptr::null_mut();
         let mut establisher = 0;
         // SAFETY: `entry` is `pc`'s function entry in `image`, and `context`
         // a full x86-64 context; no handler is asked for
         // (`UNW_FLAG_NHANDLER`).
         unsafe {
            RtlVirtualUnwind(
               0,
               image,
               pc,
               entry,
               context,
               &raw mut data,
               &raw mut establisher,
               std::ptr::null_mut(),
            );
         }
      }
      if context.get(CONTEXT_RSP) <= rsp {
         break;
      }
   }
}

/// Writes the words above `rsp` that look like return addresses into
/// `Discord.exe` or this library, which still names callers when the unwind
/// stops early (a wild jump, a corrupt frame).
fn scan(line: &mut Line, rsp: usize) {
   let (limit, base) = stack_bounds();
   if rsp < limit || rsp >= base {
      return;
   }
   let end = base.min(rsp.saturating_add(SCAN_BYTES));
   let mut kept = 0;
   let mut at = rsp & !7;
   while at + 8 <= end && kept < SCAN_KEEP {
      // SAFETY: `at..at + 8` lies inside this thread's committed stack.
      let word = unsafe { (at as *const usize).read() };
      if in_our_code(word) {
         let _ = write!(line, "{}{}", if kept == 0 { "" } else { "," }, Place(word));
         kept += 1;
      }
      at += 8;
   }
}

fn on_panic(info: &std::panic::PanicHookInfo<'_>) {
   if CRASH.get().is_none() || PANIC_LINES.fetch_add(1, Ordering::Relaxed) >= MAX_PANICS {
      return;
   }
   let message = info
      .payload()
      .downcast_ref::<&str>()
      .copied()
      .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
      .unwrap_or("(no message)");
   let message = message
      .chars()
      .take(300)
      .collect::<String>()
      .replace(['\r', '\n'], " ");
   // Never blocks on the secrets' lock: a panic while it is held drops the
   // message rather than hang.
   let message = phoenix_runtime::console::try_scrub(&message)
      .unwrap_or_else(|| "(message withheld)".to_owned());
   let mut line = String::new();
   let _ = write!(
      line,
      "{} tid={} panic thread={} at={} msg={message} stack=[",
      now(),
      // SAFETY: no preconditions.
      unsafe { GetCurrentThreadId() },
      std::thread::current().name().unwrap_or("?"),
      info.location().map_or_else(
         || "?".to_owned(),
         |at| format!("{}:{}", at.file(), at.line())
      ),
   );
   let mut frames = [std::ptr::null_mut(); CAPTURE as usize];
   // SAFETY: fills at most `CAPTURE` entries.
   let taken =
      unsafe { RtlCaptureStackBackTrace(1, CAPTURE, frames.as_mut_ptr(), std::ptr::null_mut()) };
   for (index, frame) in frames.iter().take(usize::from(taken)).enumerate() {
      let _ = write!(
         line,
         "{}{}",
         if index == 0 { "" } else { "," },
         Place(*frame as usize)
      );
   }
   line.push_str("]\r\n");
   append_crash(line.as_bytes());
}

/// Notes that Discord is leaving through `ExitProcess` (`terminating`) or
/// unloading this library, from `DllMain`. Holds no lock and allocates
/// nothing, since threads killed on the way out may hold the heap's.
pub fn on_detach(terminating: bool) {
   if CRASH.get().is_none() || BUSY.swap(true, Ordering::Acquire) {
      return;
   }
   // SAFETY: `BUSY` gives this thread the scratch until it is released.
   let line = unsafe { &mut *SCRATCH.line.get() };
   line.len = 0;
   let _ = write!(
      line,
      "{} tid={} exit: {}",
      now(),
      // SAFETY: no preconditions.
      unsafe { GetCurrentThreadId() },
      if terminating {
         "process detach (ExitProcess, not a crash or TerminateProcess)"
      } else {
         "library unloaded"
      },
   );
   append_crash(line.finish());
   BUSY.store(false, Ordering::Release);
}

fn open_mirror(dir: PathBuf) {
   let path = dir.join(SUNBIRD_LOG);
   let Ok(file) = OpenOptions::new().append(true).create(true).open(&path) else {
      return;
   };
   let size = file.metadata().map_or(0, |meta| meta.len());
   let mut mirror = Mirror { dir, file, size };
   // SAFETY: no preconditions.
   let pid = unsafe { GetCurrentProcessId() };
   mirror.append(format!("---- {} session pid={pid}\r\n", now()).as_bytes());
   *MIRROR.lock().unwrap_or_else(PoisonError::into_inner) = Some(mirror);
}

impl Mirror {
   /// Appends one whole line, rotating first when it would pass the cap.
   fn append(&mut self, line: &[u8]) {
      let len = u64::try_from(line.len()).unwrap_or(u64::MAX);
      if self.size.saturating_add(len) > LOG_CAP {
         self.rotate();
      }
      if self.file.write_all(line).is_ok() {
         self.size = self.size.saturating_add(len);
      }
   }

   /// Moves the full log to `sunbird.log.1` and starts an empty one.
   fn rotate(&mut self) {
      let path = self.dir.join(SUNBIRD_LOG);
      let _ = std::fs::rename(&path, self.dir.join(SUNBIRD_LOG_OLD));
      if let Ok(file) = OpenOptions::new()
         .write(true)
         .truncate(true)
         .create(true)
         .open(&path)
      {
         self.file = file;
         self.size = 0;
      }
   }
}

/// Appends one Sunbird log line, as the console ring keeps it (already
/// scrubbed of secret settings), to `sunbird.log`.
pub fn mirror(level: log::Level, target: &str, text: &str) {
   let line = format!("{} {level:<5} {target}: {text}\r\n", now());
   if let Some(mirror) = MIRROR
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_mut()
   {
      mirror.append(line.as_bytes());
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[link(name = "kernel32")]
   unsafe extern "system" {
      fn RtlCaptureContext(context: *mut Context);
   }

   #[test]
   fn lines_name_the_fault_and_its_callers() {
      let home = std::env::temp_dir().join(format!("sunbird-crash-test-{}", std::process::id()));
      install(&home);
      let mut context = Context([0; CONTEXT_SIZE]);
      // SAFETY: fills a full x86-64 context, which `Context` is sized and
      // aligned for.
      unsafe { RtlCaptureContext(&raw mut context) };
      let record = ExceptionRecord {
         code:    ACCESS_VIOLATION,
         flags:   0,
         record:  std::ptr::null_mut(),
         address: context.get(CONTEXT_RIP) as *mut c_void,
         params:  2,
         info:    [0, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
      };
      let mut line = Line {
         bytes: [0; 4096],
         len:   0,
      };
      let mut copy = Context([0; CONTEXT_SIZE]);
      write_exception(&mut line, &record, &context, &mut copy);
      let text = String::from_utf8_lossy(line.finish()).into_owned();
      assert!(text.contains("code=0xc0000005"), "{text}");
      assert!(text.contains("av=read@0x10"), "{text}");
      // The test binary is the process's executable, `D`.
      assert!(text.contains("at=D+0x"), "{text}");
      assert!(text.contains("unwind=[D+0x"), "{text}");
      assert!(text.contains("scan=[D+0x"), "{text}");
      assert!(wanted(&record));
      assert!(wanted(&record));
      assert!(!wanted(&record), "a place gets {PER_PLACE} lines");
      let _ = std::fs::remove_dir_all(&home);
   }
}
