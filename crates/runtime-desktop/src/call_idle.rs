//! Voice calls Discord ends on its own, kept while
//! `phoenix.tweaks.disableCallIdle` is held, as Vencord's `DisableCallIdle`
//! stops the idle timeouts.
//!
//! [`phoenix_sigs::desktop::call_idle`] finds the task that hangs up a DM call
//! after three minutes alone. It asks the `2026-10-camp-in-dm` experiment
//! whether to keep the call, and the island on that call answers bucket 1,
//! "keep", while the tweak is on. The timer still runs and ends without
//! hanging up. [`phoenix_sigs::desktop::afk_timeout`] finds the moves to a
//! server's AFK channel and the AFK disconnects, whose calls [`afk_move`] and
//! [`afk_disconnect`] skip.

use std::sync::{
   OnceLock,
   atomic::{
      AtomicBool,
      Ordering,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::desktop;

/// The AFK actions borrow the store and take ids in registers only, and return
/// nothing.
type ActionFn = unsafe extern "C" fn(usize, usize, usize, usize);

static KEEP: AtomicBool = AtomicBool::new(false);
/// Discord's AFK move and disconnect, set before their calls are pointed here.
static AFK: OnceLock<(ActionFn, ActionFn)> = OnceLock::new();
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// The bucket call's island: `Some(1)` in `al` and `rdx` while [`KEEP`] holds,
/// else on to the experiment lookup with `rax` the only register changed.
fn keep_island() -> Vec<u8> {
   let flag = std::ptr::from_ref(&KEEP) as u64;
   let mut code = vec![0x48, 0xB8]; // mov rax, &KEEP
   code.extend(flag.to_le_bytes());
   code.extend([
      0x80, 0x38, 0x00, // cmp byte ptr [rax], 0
      0x74, 0x0B, // je past the return
      0xB8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
      0xBA, 0x01, 0x00, 0x00, 0x00, // mov edx, 1
      0xC3, // ret
   ]);
   code
}

/// Hooks the calls from [`crate::prepare`], before Discord's threads run.
pub fn install(image: &Image<'static>) {
   if !crate::switches::skip(crate::switches::Group::CallIdle, "call idle") {
      install_call_idle(image);
   }
   if !crate::switches::skip(crate::switches::Group::Afk, "afk timeout") {
      install_afk(image);
   }
}

fn install_call_idle(image: &Image<'static>) {
   match desktop::call_idle(image) {
      Ok(found) => {
         // SAFETY: runs before Discord's threads. The island only touches
         // `rax`, which the lookup does not read, and answers in the registers
         // its caller reads.
         match unsafe { image.hook_call(found.site, &keep_island(), found.bucket) } {
            Ok(_) => {
               INSTALLED.store(true, Ordering::Release);
               log::info!("call idle: hooked {:#x}", found.site);
            },
            Err(err) => log::warn!("call idle: {err}, DM calls still end when idle"),
         }
      },
      Err(err) => log::warn!("call idle: {err}, DM calls still end when idle"),
   }
}

fn install_afk(image: &Image<'static>) {
   let found = match desktop::afk_timeout(image) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("afk timeout: {err}, idle users still move to the AFK channel");
         return;
      },
   };
   // SAFETY: the locator decoded both as these calls' targets, and they take
   // at most the four register arguments forwarded.
   let originals = unsafe {
      (
         std::mem::transmute::<usize, ActionFn>(found.move_to),
         std::mem::transmute::<usize, ActionFn>(found.disconnect),
      )
   };
   let _ = AFK.set(originals);
   for (site, detour) in [
      (found.move_site, afk_move as *const () as usize),
      (found.disconnect_site, afk_disconnect as *const () as usize),
   ] {
      // SAFETY: runs before Discord's threads, and each detour forwards its
      // call's register arguments while the tweak is off.
      if let Err(err) = unsafe { image.hook_call(site, &[], detour) } {
         log::warn!("afk timeout: {err}, idle users still move to the AFK channel");
         return;
      }
   }
   INSTALLED.store(true, Ordering::Release);
   log::info!(
      "afk timeout: hooked {:#x} and {:#x}",
      found.move_site,
      found.disconnect_site
   );
}

/// Whether either timeout was hooked, so the tweak can be offered.
pub fn available() -> bool {
   INSTALLED.load(Ordering::Acquire)
}

/// While `on`, idle DM calls and idle server voice users stay where they are.
pub fn keep(on: bool) {
   KEEP.store(on, Ordering::Release);
}

extern "C" fn afk_move(a: usize, b: usize, c: usize, d: usize) {
   if let (false, Some(&(original, _))) = (KEEP.load(Ordering::Acquire), AFK.get()) {
      // SAFETY: the timer task's own call, forwarded unchanged.
      unsafe { original(a, b, c, d) };
   }
}

extern "C" fn afk_disconnect(a: usize, b: usize, c: usize, d: usize) {
   if let (false, Some(&(_, original))) = (KEEP.load(Ordering::Acquire), AFK.get()) {
      // SAFETY: the timer task's own call, forwarded unchanged.
      unsafe { original(a, b, c, d) };
   }
}
