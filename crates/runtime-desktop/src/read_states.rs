//! `phoenix.readStates`: Discord's own Mark As Read for many servers at once,
//! the call a server folder's menu makes, so the client acks at its own pace
//! and updates its read states.
//!
//! Discord makes the call from a click handler on GPUI's main thread with a
//! `Context`. Plugins ask from their own thread, so requests wait for the next
//! `Workspace::render_overlays`, which has both, and a forced redraw brings
//! that frame. The call itself only reads the account registry and spawns the
//! acking on the app's executor, so it runs inside the render.

use std::{
   ffi::c_void,
   sync::{
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicU64,
         Ordering,
      },
      mpsc,
   },
   time::Duration,
};

use phoenix_hook::image::Image;
use phoenix_runtime::js::background::{
   Settlement,
   in_background,
};
use phoenix_sigs::desktop;
use rquickjs::{
   Ctx,
   Exception,
   Function,
   Object,
};

use crate::{
   discord::RawVec,
   modal,
};

/// The window's account, which Discord returns in RAX:RDX. Rust ABI, as
/// `discord.rs` declares its pointer pairs.
#[repr(C)]
#[derive(Clone, Copy)]
struct Account {
   a: usize,
   b: usize,
}

type AccountFn = unsafe fn(*mut c_void) -> Account;
type MarkFn = unsafe extern "C" fn(*mut RawVec, u8, usize, usize, *mut c_void);
/// `alloc_or_oom(align, size)`, only ever asked for `u64` alignment here.
type AllocFn = unsafe extern "C" fn(usize, usize) -> *mut u64;

struct Symbols {
   account: AccountFn,
   mark:    MarkFn,
   alloc:   AllocFn,
}

/// Servers waiting for the next render, and who to tell once marked.
struct Request {
   id:     u64,
   guilds: Vec<u64>,
   done:   mpsc::Sender<()>,
}

static SYMBOLS: OnceLock<Symbols> = OnceLock::new();
static PENDING: Mutex<Vec<Request>> = Mutex::new(Vec::new());
static ANY_PENDING: AtomicBool = AtomicBool::new(false);
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// How long a request waits for a frame. A minimized or hidden Discord draws
/// none, and the plugin falls back to the API then.
const FRAME_WAIT: Duration = Duration::from_secs(5);
const ALIGN: usize = align_of::<u64>();

/// Decodes Mark As Read from the guild menu builder, which
/// [`crate::context_menu`] then hooks, so this runs before it.
pub fn locate(image: &Image<'_>) -> phoenix_sigs::Found<desktop::MarkGuildsRead> {
   desktop::mark_guilds_read(image)
}

pub fn install(located: phoenix_sigs::Found<desktop::MarkGuildsRead>) {
   if !modal::overlay_hooked() {
      log::warn!("read states: Workspace::render_overlays isn't hooked, markGuildsRead stays off");
      return;
   }
   let found = match located {
      Ok(found) => found,
      Err(err) => {
         log::warn!("read states: {err}, markGuildsRead stays off");
         return;
      },
   };
   // SAFETY: each address is decoded and shape-checked by `sigs` against this
   // `Discord.exe`, with the argument order its own callers use.
   let symbols = unsafe {
      Symbols {
         account: std::mem::transmute::<usize, AccountFn>(found.account),
         mark:    std::mem::transmute::<usize, MarkFn>(found.mark),
         alloc:   std::mem::transmute::<usize, AllocFn>(found.alloc),
      }
   };
   let _ = SYMBOLS.set(symbols);
   log::info!("read states: Mark As Read at {found:x?}");
}

pub fn available() -> bool {
   SYMBOLS.get().is_some()
}

/// Marks `guilds` read through Discord's own path and waits until the call
/// was made. Blocks, so callers run it off the engine's thread.
pub fn mark_guilds_read(guilds: Vec<u64>) -> Result<(), String> {
   if !available() {
      return Err("Mark As Read wasn't found in this Discord build".to_owned());
   }
   if guilds.is_empty() {
      return Ok(());
   }
   let (done, wait) = mpsc::channel();
   let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
   PENDING
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .push(Request { id, guilds, done });
   ANY_PENDING.store(true, Ordering::Release);
   modal::force_redraw();
   if wait.recv_timeout(FRAME_WAIT).is_ok() {
      return Ok(());
   }
   // A frame that came after the timeout may still take it, so only a request
   // still queued is withdrawn.
   PENDING
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .retain(|request| request.id != id);
   match wait.try_recv() {
      Ok(()) => Ok(()),
      Err(_) => Err("Discord drew no frame to mark the servers read in".to_owned()),
   }
}

/// Runs queued requests from `Workspace::render_overlays` with its `cx`.
pub fn on_workspace_render(cx: *mut c_void) {
   if cx.is_null() || !ANY_PENDING.swap(false, Ordering::AcqRel) {
      return;
   }
   let Some(sym) = SYMBOLS.get() else {
      return;
   };
   let requests = std::mem::take(&mut *PENDING.lock().unwrap_or_else(PoisonError::into_inner));
   for request in requests {
      // SAFETY: `cx` is the render's live `Context<Workspace>`, whose first
      // word is `&mut App`; the account helper reads only that and the entity
      // key after it, as Discord's own Mark As Read handler passes it.
      unsafe { mark(sym, cx, &request.guilds) };
      let _ = request.done.send(());
   }
}

/// # Safety
///
/// On GPUI's main thread, with `cx` a live `Context` as `render_overlays`
/// gets it.
unsafe fn mark(sym: &Symbols, cx: *mut c_void, guilds: &[u64]) {
   let Some(size) = guilds.len().checked_mul(size_of::<u64>()) else {
      return;
   };
   // SAFETY: the caller's `cx`; Discord's handler hands the helper the same.
   let account = unsafe { (sym.account)(cx) };
   // SAFETY: `[cx]` is `&mut App`, as `modal.rs` reads it too.
   let app = unsafe { *cx.cast::<*mut c_void>() };
   // SAFETY: Discord's `alloc_or_oom(align, size)`, which aborts rather than
   // return null; `mark` frees the buffer with the matching dealloc.
   let ids = unsafe { (sym.alloc)(ALIGN, size) };
   // SAFETY: `ids` holds `guilds.len()` ids and doesn't overlap `guilds`.
   unsafe { std::ptr::copy_nonoverlapping(guilds.as_ptr(), ids, guilds.len()) };
   // Capacity equal to length, so either field order frees `size` bytes.
   let mut vec = RawVec {
      cap: guilds.len(),
      ptr: ids.cast(),
      len: guilds.len(),
   };
   // SAFETY: the arguments Discord's single server mark passes, with `vec`
   // moved in; `false` as both of Discord's callers pass it.
   unsafe { (sym.mark)(&raw mut vec, 0, account.a, account.b, app) };
}

/// Sets `phoenix.readStates` on `api` when the mark was found.
pub fn api<'js>(ctx: &Ctx<'js>, api: &Object<'js>) -> rquickjs::Result<()> {
   if !available() {
      return Ok(());
   }
   let read_states = Object::new(ctx.clone())?;
   read_states.set(
      "markGuildsRead",
      Function::new(ctx.clone(), |ctx: Ctx<'js>, ids: Vec<String>| {
         let guilds = ids
            .iter()
            .map(|id| id.parse::<u64>().ok().filter(|&id| id != 0))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Exception::throw_type(&ctx, "guild ids must be snowflake strings"))?;
         in_background(&ctx, move || Settlement::Unit(mark_guilds_read(guilds)))
      })?,
   )?;
   api.set("readStates", read_states)
}
