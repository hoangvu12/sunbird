use std::{
   ffi::c_void,
   sync::OnceLock,
};

use phoenix_hook::image::Image;
use phoenix_sigs::locate::{
   favorite_media::{
      POSTER_ELEMENT_CAP,
      PosterStar,
   },
   message,
};

use crate::{
   double_click,
   gpui::{
      self,
      RawAnyElement,
      RcFnVtbl,
      Scratch,
   },
   message_decoration::trace,
   modal,
};

type LabelFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void) -> usize;
type NodeNewFn = unsafe extern "C" fn() -> usize;
type ComponentFn = unsafe extern "C" fn(
   *mut u8,
   *const u8,
   usize,
   *mut gpui::RcInner,
   *const RcFnVtbl,
   usize,
) -> *mut u8;
type PushFn = unsafe extern "C" fn(usize, *mut u8) -> usize;

const POSITION_ABSOLUTE: u8 = 1;

static LABEL: OnceLock<LabelFn> = OnceLock::new();
static COMPONENT: OnceLock<PosterStar> = OnceLock::new();

static LAYER_VTABLE: RcFnVtbl = RcFnVtbl::for_u64(call_layer as *const c_void);
static PRESS_VTABLE: RcFnVtbl = RcFnVtbl::zst(press as *const c_void);

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>, edited_label: usize) {
   let component = match crate::located::FAVORITE_MEDIA.get(ix) {
      Ok(found) => found.poster,
      Err(err) => {
         log::warn!("desktop history label: {err}, the label stays plain");
         return;
      },
   };
   let Some(component) = component.filter(|found| found.element_size <= POSTER_ELEMENT_CAP)
   else {
      log::warn!("desktop history label: no node component, the label stays plain");
      return;
   };
   let sites = match crate::located::get("message::edited_label_calls", || {
      message::edited_label_calls(ix, edited_label)
   }) {
      Ok(sites) => sites,
      Err(err) => {
         log::warn!("desktop history label: {err}, the label stays plain");
         return;
      },
   };
   let _ = COMPONENT.set(component);
   for site in sites {
      // SAFETY: runs from `prepare` before Discord's threads; the site calls
      // the label builder, which the locator checked reads no stack argument,
      // and the detour forwards its three.
      let label = unsafe {
         crate::hook_call::<LabelFn>(
            image,
            site,
            label_detour as *const () as usize,
            "desktop history label",
         )
      };
      if let Some(label) = label {
         let _ = LABEL.set(label);
         log::info!("desktop history label: pressable when made @ {site:#x}");
      }
   }
}

unsafe extern "C" fn label_detour(
   tooltip: *mut c_void,
   label: *mut c_void,
   context: *const c_void,
) -> usize {
   let Some(original) = LABEL.get() else {
      return 0;
   };
   // SAFETY: the call's own arguments, forwarded.
   let node = unsafe { original(tooltip, label, context) };
   let Some(message) = crate::bodies::drawing_versions_of() else {
      return node;
   };
   if node == 0 || !gpui::located() {
      return node;
   }
   // SAFETY: Discord just made `node` on its render thread.
   let pressable = unsafe { with_layer(node, message) };
   trace("history label", message, || format!("pressable {}", pressable.is_some()));
   pressable.unwrap_or(node)
}

/// # Safety
///
/// `node` is a live node handle, which this consumes.
unsafe fn with_layer(node: usize, message: u64) -> Option<usize> {
   let component = COMPONENT.get()?;
   let key = format!("sunbird-history-{message}");
   // Discord frees the `Rc`; the vtable has nothing to drop.
   let rc = gpui::alloc_rc_u64(message)?;
   let mut element = Scratch::<POSTER_ELEMENT_CAP>::zeroed();
   // SAFETY: the locator checked these; the component takes the Rc and the
   // fallback node, and the push moves the `element_size`-byte component
   // into `node`.
   unsafe {
      let fallback = std::mem::transmute::<usize, NodeNewFn>(component.node_new)();
      std::mem::transmute::<usize, ComponentFn>(component.component)(
         element.as_mut_ptr(),
         key.as_ptr(),
         key.len(),
         rc,
         &raw const LAYER_VTABLE,
         fallback,
      );
      Some(std::mem::transmute::<usize, PushFn>(component.push)(
         node,
         element.as_mut_ptr(),
      ))
   }
}

/// `Fn::call(&self, (&mut Window, &mut App)) -> AnyElement`.
unsafe extern "C" fn call_layer(
   out: *mut RawAnyElement,
   message: *const u64,
   _window: usize,
   _app: usize,
) -> *mut RawAnyElement {
   // SAFETY: the Rc holds the message id until its drop.
   let message = unsafe { message.read() };
   let layer = gpui::raw_div().and_then(|mut layer| {
      gpui::style_div(&mut layer, |s| {
         s.set(s.at.position, POSITION_ABSOLUTE);
         s.lengths(&s.at.inset, gpui::gpui_px(0.0));
      });
      if modal::listen_mouse_down(&mut layer, message as *mut u8, &PRESS_VTABLE) {
         gpui::pointing(&mut layer);
      }
      gpui::div_any(layer)
   });
   if let Some(layer) = layer {
      // SAFETY: `out` is Discord's AnyElement return slot.
      unsafe { out.write(layer) };
   }
   out
}

/// Rust ABI like the `Fn::call` slot it fills, see `double_click::row_press`.
unsafe fn press(
   data: *const u8,
   event: *mut u8,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   _app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase != modal::PHASE_CAPTURE || !modal::hovered(hitbox, window) {
         return;
      }
      // SAFETY: GPUI passes the live `MouseDownEvent`.
      let (count, button) = unsafe {
         (
            event.add(double_click::CLICK_COUNT).cast::<u64>().read_unaligned(),
            event.add(double_click::BUTTON).read(),
         )
      };
      if count != 1 || button != double_click::LEFT {
         return;
      }
      let message = data as u64;
      trace("history press", message, || "running the plugin's press".to_owned());
      let _ = std::thread::Builder::new()
         .name("sunbird-history".to_owned())
         .spawn(move || phoenix_runtime::wasm_history_pressed(message));
   });
}
