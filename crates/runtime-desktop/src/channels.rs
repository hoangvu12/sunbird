//! Plugin decorations before channel names in the channel list
//! (`phoenix.ui.addChannelDecoration`).
//!
//! The channel row hands the name to mana-html's `ListItem` label setter,
//! found by [`channel::channel_row`]. That call is pointed at a detour that
//! runs the setter, then wraps the label it stored in a row with the
//! decorations in front. arm64 hooks the setter's entry instead and finds the
//! row's frame from the name it is handed.

use std::{
   ffi::c_void,
   sync::{
      OnceLock,
      atomic::{
         AtomicBool,
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
      mpsc,
   },
   time::Duration,
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::channel;

use crate::{
   gpui,
   members::{
      CHANNELS,
      MIN_SNOWFLAKE,
      Target,
   },
};

/// The label setter, `(sret, item, &name) -> ListItem`.
type LabelFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void;

static ORIG_LABEL: OnceLock<LabelFn> = OnceLock::new();
static CHANNEL_SLOT: AtomicUsize = AtomicUsize::new(0);
static LABEL_SLOT: AtomicUsize = AtomicUsize::new(0);
/// The row's `window` and `app` frame slots, for animating typing dots.
static ARGS: OnceLock<channel::RenderArgs> = OnceLock::new();

/// Space between the decorations and the name.
const GAP: f32 = 4.0;

/// Bumped as a channel row renders. The rows are drawn by the channel list's
/// one view, so a render means every visible row is redrawing.
static RENDERS: AtomicU64 = AtomicU64::new(0);

/// Redraws for a changed channel decoration unless the channel list is drawing
/// frames anyway. A forced frame lands between GPUI's own and cuts a scroll,
/// while a scrolling list renders its rows each frame and picks the change up.
/// Requests made while one waits share it.
pub fn redraw_soon() {
   /// Two frames at 60 Hz. Renders in both halves of the wait mean a whole
   /// frame started after the change.
   const FRAME: Duration = Duration::from_millis(34);
   static PENDING: AtomicBool = AtomicBool::new(false);
   static WORKER: OnceLock<mpsc::Sender<()>> = OnceLock::new();
   if PENDING.swap(true, Ordering::AcqRel) {
      return;
   }
   let worker = WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<()>();
      let _ = std::thread::Builder::new()
         .name("sunbird-channel-redraw".to_owned())
         .spawn(move || {
            while rx.recv().is_ok() {
               PENDING.store(false, Ordering::Release);
               let start = RENDERS.load(Ordering::Relaxed);
               std::thread::sleep(FRAME);
               let mid = RENDERS.load(Ordering::Relaxed);
               std::thread::sleep(FRAME);
               if mid == start || RENDERS.load(Ordering::Relaxed) == mid {
                  crate::accessories::invalidate_discord_windows();
               }
            }
         });
      tx
   });
   if worker.send(()).is_err() {
      PENDING.store(false, Ordering::Release);
      crate::accessories::invalidate_discord_windows();
   }
}

/// Locates the channel row and hooks its label call, from `DllMain`.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !gpui::supports_accessories() {
      log::warn!("desktop channels: GPUI text/push primitives unavailable, skipping");
      return;
   }
   // Without it, decorations show their text instead of icons.
   gpui::locate_svg(ix);
   let row = match crate::located::get("channel::channel_row", || channel::channel_row(ix)) {
      Ok(row) => row,
      Err(err) => {
         log::warn!("desktop channels: {err}, skipping");
         return;
      },
   };
   CHANNEL_SLOT.store(row.channel, Ordering::Release);
   LABEL_SLOT.store(row.label, Ordering::Release);
   if let Some(args) = row.args {
      let _ = ARGS.set(args);
   } else {
      log::warn!("desktop channels: no window in the row, animated icons stay still");
   }
   if !crate::X86_CODE {
      #[cfg(arm64_desktop)]
      arm64::hook(image, &row);
      return;
   }
   let Some(target) = image
      .read(row.site, 6)
      .and_then(|code| phoenix_hook::x86::call_target(image, code, row.site))
      .map(|(_, callee)| callee)
   else {
      log::warn!("desktop channels: no call at {:#x}, skipping", row.site);
      return;
   };
   // SAFETY: `target` is the call's own label setter, stored before the call
   // can reach the detour.
   let _ = ORIG_LABEL.set(unsafe { std::mem::transmute::<usize, LabelFn>(target) });
   let frame = row.frame.island(phoenix_hook::x86::Abi::of(image).arg(3));
   // SAFETY: runs from `prepare` before Discord's threads; the island only
   // sets the fourth argument register, which the three-argument setter does
   // not read.
   match unsafe { image.hook_call(row.site, &frame, label_detour as *const () as usize) } {
      Ok(_) => log::info!("desktop channels: hooked the channel name @ {:#x}", row.site),
      Err(err) => log::warn!("desktop channels: channel name hook failed: {err}"),
   }
}

unsafe extern "C" fn label_detour(
   out: *mut c_void,
   item: *mut c_void,
   name: *mut c_void,
   frame: *const u8,
) -> *mut c_void {
   let Some(orig) = ORIG_LABEL.get().copied() else {
      return out;
   };
   // SAFETY: forwards the setter's own arguments.
   let item = unsafe { orig(out, item, name) };
   // SAFETY: `frame` is what the island handed over from the row's call.
   unsafe { decorate(item, frame) };
   item
}

/// Wraps the label of the `item` the setter returned with the decorations of
/// the channel whose row renders from `frame`.
///
/// # Safety
///
/// `frame` is null or what the row's decoded slots are addressed from, during
/// the row's label call.
unsafe fn decorate(item: *mut c_void, frame: *const u8) {
   RENDERS.fetch_add(1, Ordering::Relaxed);
   if !CHANNELS.active() || item.is_null() || frame.is_null() {
      return;
   }
   // SAFETY: the decoded slot holding the channel id is addressed from
   // `frame`.
   let channel_id = unsafe {
      frame
         .add(CHANNEL_SLOT.load(Ordering::Relaxed))
         .cast::<u64>()
         .read_unaligned()
   };
   if channel_id < MIN_SNOWFLAKE {
      return;
   }
   if let Some((start, end)) = pieces_for(channel_id) {
      // SAFETY: the setter just stored the label's `AnyElement` at the
      // decoded slot of the item it returned.
      #[expect(clippy::cast_ptr_alignment, reason = "the label is a word-aligned field of the item")]
      let slot = unsafe {
         item
            .cast::<u8>()
            .add(LABEL_SLOT.load(Ordering::Relaxed))
            .cast::<gpui::RawAnyElement>()
      };
      let _ = std::panic::catch_unwind(|| gpui::decorate_label(slot, &start, &end, GAP));
      if gpui::take_animation_drawn()
         && let Some(args) = ARGS.get()
      {
         // SAFETY: the row render's decoded slots off `frame` hold the
         // `&mut Window` and `&mut App` it renders with, on this thread.
         unsafe {
            let window = frame.add(args.window).cast::<*mut c_void>().read_unaligned();
            let app = frame.add(args.app).cast::<*mut c_void>().read_unaligned();
            crate::modal::request_animation_frame(window, app);
         }
      }
   }
}

/// What the channel decorations drew for `channel_id`, before the name and at
/// the row's end, queueing them when unknown.
fn pieces_for(channel_id: u64) -> Option<(Vec<gpui::Piece>, Vec<gpui::Piece>)> {
   let items = CHANNELS.lookup(Target::of(channel_id))?;
   let (mut start, mut end) = (Vec::new(), Vec::new());
   for item in items
      .iter()
      .filter(|item| !item.text.is_empty() || !item.icons.is_empty())
   {
      if item.end { &mut end } else { &mut start }.push(item.piece());
   }
   (!start.is_empty() || !end.is_empty()).then_some((start, end))
}

#[cfg(arm64_desktop)]
mod arm64 {
   use std::{
      ffi::c_void,
      sync::{
         OnceLock,
         atomic::{
            AtomicUsize,
            Ordering,
         },
      },
   };

   use phoenix_hook::image::Image;
   use phoenix_sigs::locate::channel::ChannelRow;

   use crate::channels::{
      LabelFn,
      decorate,
   };

   static ORIG_SETTER: OnceLock<LabelFn> = OnceLock::new();
   static ROW_RETURN: AtomicUsize = AtomicUsize::new(0);
   static NAME_SLOT: AtomicUsize = AtomicUsize::new(0);

   /// Hooks the label setter's entry, acting only on the row's call.
   pub fn hook(image: &Image<'static>, row: &ChannelRow) {
      ROW_RETURN.store(row.site + 4, Ordering::Release);
      NAME_SLOT.store(row.name, Ordering::Release);
      let detour = setter_detour as *const () as usize;
      // SAFETY: called from `prepare` before Discord threads run;
      // `setter_detour` takes the setter's x86-style sret arguments and the
      // return address.
      match unsafe { image.hook_sret_entry(row.setter, detour, Some(3)) } {
         Ok(orig) => {
            // SAFETY: `orig` runs the setter through an sret thunk with
            // `LabelFn`'s ABI.
            let _ = ORIG_SETTER.set(unsafe { std::mem::transmute::<usize, LabelFn>(orig) });
            log::info!(
               "desktop channels: hooked the label setter {:#x} for the call @ {:#x}",
               row.setter,
               row.site
            );
         },
         Err(err) => log::warn!("desktop channels: label setter hook failed: {err}"),
      }
   }

   unsafe extern "C" fn setter_detour(
      out: *mut c_void,
      item: *mut c_void,
      name: *mut c_void,
      ret: usize,
   ) -> *mut c_void {
      let Some(orig) = ORIG_SETTER.get().copied() else {
         return out;
      };
      // SAFETY: forwards the setter's own arguments.
      let item = unsafe { orig(out, item, name) };
      if ret == ROW_RETURN.load(Ordering::Relaxed) {
         let frame = name
            .cast::<u8>()
            .cast_const()
            .wrapping_sub(NAME_SLOT.load(Ordering::Relaxed));
         // SAFETY: the row hands the setter a slot of its own frame, so
         // `frame` is the row's stack pointer at its label call.
         unsafe { decorate(item, frame) };
      }
      item
   }
}
