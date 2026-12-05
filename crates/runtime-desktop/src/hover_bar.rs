use std::{
   ffi::c_void,
   sync::OnceLock,
};

use phoenix_hook::image::Image;
use phoenix_runtime::Surface;
use phoenix_sigs::locate::hover_bar::HoverBar;

type BuildFn =
   unsafe extern "C" fn(props: *mut u8, cx: *mut c_void, flag: usize, a3: usize) -> *mut c_void;

const REGISTER_ARGS: usize = 4;
const QUICK_REACTIONS: &str = "quick-reactions";

static ORIGINAL: OnceLock<BuildFn> = OnceLock::new();
static BAR: OnceLock<HoverBar> = OnceLock::new();

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let bar = match crate::located::HOVER_BAR.get(ix) {
      Ok(bar) => bar,
      Err(err) => {
         log::warn!("hover bar: {err}, skipping");
         return;
      },
   };
   if bar.args.is_some_and(|args| args > REGISTER_ARGS) {
      log::warn!("hover bar: {bar:x?} takes stack arguments, skipping");
      return;
   }
   // SAFETY: runs from `prepare` before Discord's threads; the detour takes
   // and forwards every register argument of the builder, which reads none
   // off the stack.
   let Some(original) = (unsafe {
      crate::hook::<BuildFn>(
         image,
         bar.builder,
         detour as *const () as usize,
         "hover bar",
      )
   }) else {
      return;
   };
   let _ = ORIGINAL.set(original);
   log::info!("hover bar: hooked {bar:x?}");
   let _ = BAR.set(bar);
}

unsafe extern "C" fn detour(props: *mut u8, cx: *mut c_void, a2: usize, a3: usize) -> *mut c_void {
   let Some(original) = ORIGINAL.get() else {
      return std::ptr::null_mut();
   };
   if let Some(bar) = BAR.get()
      && !props.is_null()
      && crate::context_menu::trimming()
   {
      let _ = std::panic::catch_unwind(|| hide(bar, props));
   }
   // SAFETY: forwards the builder's own arguments.
   unsafe { original(props, cx, a2, a3) }
}

fn hide(bar: &HoverBar, props: *mut u8) {
   let message = crate::accessories::current_rendering_message_id();
   if message == 0 {
      return;
   }
   let kept = crate::context_menu::kept_rows(Surface::HoverBar, message, 0);
   if kept.keeps_all() {
      return;
   }
   let hides = bar
      .buttons
      .iter()
      .map(|button| (button.id.as_str(), button.flag, button.hide))
      .chain([(QUICK_REACTIONS, bar.quick_reactions, 0)]);
   for (id, flag, hide) in hides {
      if !kept.keeps(id) {
         // SAFETY: `props` is the live props copy the builder is about to
         // read, and `flag` one of its show bytes, which `hide` turns off.
         unsafe { props.add(flag).write(hide) };
      }
   }
}
