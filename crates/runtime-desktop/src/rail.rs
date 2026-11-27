//! Plugin buttons in the server rail, under Home
//! (`phoenix.ui.addServerRailButton`).
//!
//! [`desktop::server_rail`] finds the rail's item renderer and a call only its
//! Home case makes. A detour on that call notes that Home is rendering, and the
//! renderer's entry detour then wraps the element it returned in a column with
//! the plugin buttons under it. Each button is a `Div` taking presses through
//! the mouse-down listener Discord's overlay backdrop closes with
//! ([`desktop::press_listener`]), which [`listen`] also lends the header and
//! composer buttons.
//!
//! Limitation: the rail is mana's `VirtualList`, which keeps the height it
//! measured for Home's row. Buttons registered before the rail first draws
//! show; buttons added later grow Home's element but not its row, so they are
//! clipped under the first server, and removed ones leave their space, until
//! Discord restarts. Invalidating the row ([`desktop::rail_list`]) from this
//! renderer is not an option: the renderer runs while the list lays its rows
//! out, and doing it there left Home's row shorter than Home with every
//! button hidden.

use std::{
   cell::Cell,
   ffi::c_void,
   ptr,
   sync::{
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::desktop;

use crate::gpui::{
   self,
   RawAnyElement,
   RawDiv,
   RcFnVtbl,
   W_FULL,
   gpui_px,
};

/// The rail's item renderer, `(sret, rail, index, ..) -> AnyElement`, with
/// every stack slot forwarded whether it reads it or not.
type RenderItemFn = unsafe extern "C" fn(
   *mut RawAnyElement,
   *mut c_void,
   usize,
   usize,
   u64,
   u64,
   u64,
   u64,
   u64,
   u64,
) -> *mut RawAnyElement;

/// The call Home's case makes, forwarded the same way.
type HomeCallFn =
   unsafe extern "C" fn(usize, usize, usize, usize, u64, u64, u64, u64, u64, u64) -> usize;

type ListenerPushFn = unsafe extern "C" fn(*mut c_void, *mut u8, *const RcFnVtbl);
type IsHoveredFn = unsafe extern "C" fn(*const c_void, *const c_void) -> bool;

struct PressSymbols {
   push:                 ListenerPushFn,
   is_hovered:           IsHoveredFn,
   interactivity:        usize,
   mouse_down_listeners: usize,
   propagate_event:      usize,
}

// SAFETY: function pointers into `Discord.exe` and plain offsets.
unsafe impl Send for PressSymbols {}
unsafe impl Sync for PressSymbols {}

/// A button as the rail draws it.
#[derive(Clone, Debug)]
pub struct RailButton {
   pub id:       u64,
   pub priority: i32,
   /// An asset path from [`crate::icons::register`].
   pub icon:     Option<&'static str>,
   pub tint:     Option<u32>,
   pub tooltip:  String,
   pub badge:    Option<String>,
   /// Draws the button as this text across the rail instead of a tile, as
   /// Vencord's server list text buttons look.
   pub label:    Option<String>,
}

static ORIG_ITEM: OnceLock<RenderItemFn> = OnceLock::new();
static ORIG_HOME: OnceLock<HomeCallFn> = OnceLock::new();
static PRESS: OnceLock<PressSymbols> = OnceLock::new();
static BUTTONS: RwLock<Vec<RailButton>> = RwLock::new(Vec::new());
/// Whether any button is registered, so the renderer skips the lock without.
static ACTIVE: AtomicBool = AtomicBool::new(false);

thread_local! {
   static HOME_RENDERED: Cell<bool> = const { Cell::new(false) };
}

/// Guild icons are 48 px squares in the 72 px rail.
const SLOT_PX: f32 = 48.0;
const ICON_PX: f32 = 24.0;
const SLOT_RADIUS: f32 = 16.0;
/// Discord's dark rail item background and icon color.
const SLOT_BG: u32 = 0xFF31_3338;
const ICON_COLOR: u32 = 0xFFDB_DEE1;
/// Discord's default interactive icon color, which Vencord's text buttons use.
const LABEL_COLOR: u32 = 0xFF94_9BA4;
const BADGE_BG: u32 = 0xFFF2_3F43;
const BADGE_TEXT: u32 = 0xFFFF_FFFF;
const ALIGN_CENTER: u8 = 4;
const JUSTIFY_CENTER: u8 = 4;
const POSITION_ABSOLUTE: u8 = 1;
const PHASE_BUBBLE: u8 = 0;

/// Hooks the rail from `DllMain`, after [`crate::members::install`] resolved
/// the SVG builders.
pub fn install(image: &Image<'static>) {
   if !gpui::supports_accessories() {
      log::warn!("desktop rail: GPUI text/push primitives unavailable, skipping");
      return;
   }
   if let Err(err) = install_press(image) {
      log::warn!("desktop rail: {err}, skipping");
      return;
   }
   let rail = match desktop::server_rail(image) {
      Ok(rail) => rail,
      Err(err) => {
         log::warn!("desktop rail: {err}, skipping");
         return;
      },
   };

   let Some(target) = image
      .read(rail.home, 6)
      .or_else(|| image.read(rail.home, 5))
      .and_then(|code| phoenix_hook::x86::call_target(image, code, rail.home))
      .map(|(_, callee)| callee)
   else {
      return;
   };
   // SAFETY: the call's own target, stored before the call can reach the
   // detour, which forwards every argument it may take.
   let _ = ORIG_HOME.set(unsafe { std::mem::transmute::<usize, HomeCallFn>(target) });
   // SAFETY: runs from `prepare` before Discord threads execute; the island
   // only jumps, leaving the arguments as the call set them.
   if let Err(err) = unsafe { image.hook_call(rail.home, &[], home_detour as *const () as usize) } {
      log::warn!("desktop rail: home call hook failed: {err}");
      return;
   }

   let pro = desktop::Prologues::of(phoenix_hook::x86::Abi::of(image)).row;
   // SAFETY: as above; `item_detour` takes the renderer's arguments.
   let trampoline = match unsafe {
      image.hook_entry(
         rail.func,
         pro.pattern,
         pro.len,
         item_detour as *const () as usize,
      )
   } {
      Ok(trampoline) => trampoline,
      Err(err) => {
         log::warn!("desktop rail: item renderer hook failed: {err}");
         return;
      },
   };
   // SAFETY: the trampoline replays the prologue and jumps past it.
   let _ = ORIG_ITEM.set(unsafe { std::mem::transmute::<usize, RenderItemFn>(trampoline) });
   log::info!(
      "desktop rail: hooked the rail items @ {:#x} (home call {:#x})",
      rail.func,
      rail.home
   );
}

/// Resolves the press listener [`listen`] pushes, once.
///
/// The locator checks `Workspace::render_overlays`'s prologue, which
/// [`crate::modal`] hooks, so after that hook only [`share_press`] can fill it.
pub fn install_press(image: &Image<'_>) -> Result<(), String> {
   if PRESS.get().is_some() {
      return Ok(());
   }
   let layout = gpui::layout().ok_or("no GPUI layout")?;
   let press = desktop::press_listener(image, &layout.div)?;
   share_press(&press);
   Ok(())
}

/// Takes the listener [`desktop::modal`] decoded before its hook.
pub fn share_press(press: &desktop::Dismiss) {
   let Some(layout) = gpui::layout() else {
      return;
   };
   // SAFETY: shape-checked by `sigs`: Discord's own listener push and
   // `Hitbox::is_hovered`.
   let _ = PRESS.set(unsafe {
      PressSymbols {
         push:                 std::mem::transmute::<usize, ListenerPushFn>(press.listener_push),
         is_hovered:           std::mem::transmute::<usize, IsHoveredFn>(press.hitbox_is_hovered),
         interactivity:        layout.div.interactivity,
         mouse_down_listeners: press.mouse_down_listeners,
         propagate_event:      press.propagate_event,
      }
   });
}

/// Whether [`listen`] can make elements take presses.
pub fn press_ready() -> bool {
   PRESS.get().is_some()
}

/// Adds or replaces the button with `button.id`.
pub fn upsert(button: RailButton) {
   let mut list = BUTTONS.write().unwrap_or_else(PoisonError::into_inner);
   list.retain(|existing| existing.id != button.id);
   list.push(button);
   list.sort_by_key(|b| (b.priority, b.id));
   ACTIVE.store(true, Ordering::Release);
   drop(list);
   crate::accessories::invalidate_discord_windows();
}

/// Changes the button with `id` in place.
pub fn patch(id: u64, change: impl FnOnce(&mut RailButton)) {
   let mut list = BUTTONS.write().unwrap_or_else(PoisonError::into_inner);
   if let Some(button) = list.iter_mut().find(|b| b.id == id) {
      change(button);
   }
   drop(list);
   crate::accessories::invalidate_discord_windows();
}

pub fn remove(ids: &[u64]) {
   if ids.is_empty() {
      return;
   }
   let mut list = BUTTONS.write().unwrap_or_else(PoisonError::into_inner);
   list.retain(|b| !ids.contains(&b.id));
   ACTIVE.store(!list.is_empty(), Ordering::Release);
   drop(list);
   crate::accessories::invalidate_discord_windows();
}

unsafe extern "C" fn home_detour(
   a0: usize,
   a1: usize,
   a2: usize,
   a3: usize,
   s0: u64,
   s1: u64,
   s2: u64,
   s3: u64,
   s4: u64,
   s5: u64,
) -> usize {
   HOME_RENDERED.with(|seen| seen.set(true));
   let Some(orig) = ORIG_HOME.get() else {
      return a0;
   };
   // SAFETY: forwards the call's own arguments.
   unsafe { orig(a0, a1, a2, a3, s0, s1, s2, s3, s4, s5) }
}

unsafe extern "C" fn item_detour(
   sret: *mut RawAnyElement,
   rail: *mut c_void,
   index: usize,
   a3: usize,
   s0: u64,
   s1: u64,
   s2: u64,
   s3: u64,
   s4: u64,
   s5: u64,
) -> *mut RawAnyElement {
   let Some(orig) = ORIG_ITEM.get() else {
      return sret;
   };
   let outer = HOME_RENDERED.with(|seen| seen.replace(false));
   // SAFETY: forwards the renderer's own arguments.
   let out = unsafe { orig(sret, rail, index, a3, s0, s1, s2, s3, s4, s5) };
   let home = HOME_RENDERED.with(|seen| seen.replace(outer));
   if home && !out.is_null() && ACTIVE.load(Ordering::Acquire) {
      let _ = std::panic::catch_unwind(|| add_buttons(out));
   }
   out
}

/// Replaces Home's element in `sret` with a column of it and the buttons.
fn add_buttons(sret: *mut RawAnyElement) {
   let buttons = BUTTONS
      .read()
      .map_or_else(|_| Vec::new(), |list| list.clone());
   if buttons.is_empty() {
      return;
   }
   let Some(mut column) = gpui::v_stack(8.0) else {
      return;
   };
   gpui::style_div(&mut column, |s| s.length(s.at.size[0], W_FULL));
   // SAFETY: takes Home's element out of `sret`, which gets the column or the
   // element back below.
   let mut home = unsafe { ptr::read(sret) };
   if !gpui::push_any(&mut column, &mut home) {
      // SAFETY: the element is still ours to put back.
      unsafe { ptr::write(sret, home) };
      return;
   }
   for button in &buttons {
      if let Some(row) = button_row(button) {
         column = gpui::push_div(column, row);
      }
   }
   gpui::write_any(column, sret);
}

/// A full-width row centering the button's 48 px slot, as the rail centers
/// its guild icons.
fn button_row(button: &RailButton) -> Option<RawDiv> {
   if let Some(label) = &button.label {
      return label_row(button, label);
   }
   let mut row = gpui::h_row(0.0, false)?;
   gpui::style_div(&mut row, |s| {
      s.length(s.at.size[0], W_FULL);
      s.set(s.at.justify_content, JUSTIFY_CENTER);
   });
   let mut slot = gpui::h_row(0.0, false)?;
   gpui::style_div(&mut slot, |s| {
      s.lengths(&s.at.size, gpui_px(SLOT_PX));
      s.lengths(&s.at.corner_radii, gpui_px(SLOT_RADIUS));
      s.set(s.at.align_items, ALIGN_CENTER);
      s.set(s.at.justify_content, JUSTIFY_CENTER);
      s.float(s.at.flex_shrink, 0.0);
      s.solid_background(gpui::argb_to_hsla(SLOT_BG));
   });
   let color = gpui::argb_to_hsla(button.tint.unwrap_or(ICON_COLOR));
   let icon = button
      .icon
      .and_then(|path| gpui::svg_element(path, ICON_PX, color));
   if let Some(mut icon) = icon {
      gpui::push_any(&mut slot, &mut icon);
   } else if let Some(text) = gpui::text_div(&acronym(&button.tooltip), color, 14.0) {
      slot = gpui::push_div(slot, text);
   }
   if let Some(badge) = button.badge.as_deref().and_then(badge_pill) {
      slot = gpui::push_div(slot, badge);
   }
   if !listen(&mut slot, button.id, rail_pressed) {
      return None;
   }
   Some(gpui::push_div(row, slot))
}

/// Muted text centered across the rail, the whole row taking presses.
fn label_row(button: &RailButton, label: &str) -> Option<RawDiv> {
   let mut row = gpui::h_row(0.0, false)?;
   gpui::style_div(&mut row, |s| {
      s.length(s.at.size[0], W_FULL);
      s.length(s.at.padding[0], gpui_px(2.0));
      s.length(s.at.padding[2], gpui_px(2.0));
      s.set(s.at.align_items, ALIGN_CENTER);
      s.set(s.at.justify_content, JUSTIFY_CENTER);
   });
   let color = gpui::argb_to_hsla(button.tint.unwrap_or(LABEL_COLOR));
   let text = gpui::text_div(label, color, 14.0)?;
   row = gpui::push_div(row, text);
   listen(&mut row, button.id, rail_pressed).then_some(row)
}

/// A red count pill at the slot's bottom-right corner, as Discord marks
/// mentions on guild icons. It overhangs the slot to the right, into the
/// rail's margin, but not below it: the list measures the rows by their
/// boxes, so an overhang under the last button would fall outside Home's row.
fn badge_pill(text: &str) -> Option<RawDiv> {
   let mut pill = gpui::text_div(text, gpui::argb_to_hsla(BADGE_TEXT), 11.0)?;
   gpui::style_div(&mut pill, |s| {
      s.set(s.at.position, POSITION_ABSOLUTE);
      s.length(s.at.inset[1], gpui_px(-4.0));
      s.length(s.at.inset[2], gpui_px(0.0));
      s.length(s.at.min_size[0], gpui_px(16.0));
      s.lengths(&s.at.corner_radii, gpui_px(8.0));
      s.length(s.at.padding[1], gpui_px(4.0));
      s.length(s.at.padding[3], gpui_px(4.0));
      s.set(s.at.justify_content, JUSTIFY_CENTER);
      s.solid_background(gpui::argb_to_hsla(BADGE_BG));
   });
   Some(pill)
}

/// What the slot shows without an icon: the tooltip's initials, as Discord
/// labels guilds without one.
pub fn acronym(tooltip: &str) -> String {
   let initials = tooltip
      .split_whitespace()
      .filter_map(|word| word.chars().next())
      .take(3)
      .collect::<String>();
   if initials.is_empty() {
      "?".to_owned()
   } else {
      initials
   }
}

static PRESS_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: noop_drop as *const c_void,
   size:          size_of::<Listener>(),
   align:         align_of::<Listener>(),
   call_once:     rail_press as *const c_void,
   call_mut:      rail_press as *const c_void,
   call:          rail_press as *const c_void,
   extra:         ptr::null(),
};

const unsafe extern "C" fn noop_drop(_data: *mut u8) {}

fn rail_pressed(id: u64) {
   let _ = std::thread::Builder::new()
      .name("sunbird-rail".to_owned())
      .spawn(move || crate::js::ui::press_rail_button(id));
}

/// What a listener keeps: the id it hands `pressed`, which runs on Discord's
/// UI thread and must not wait on plugins.
#[repr(C)]
struct Listener {
   id:      u64,
   pressed: fn(u64),
}

/// Pushes a listener into `div`'s mouse-down listeners that calls `pressed`
/// with `id` on a press, which also gives `div` a hitbox. The data is
/// Discord's to free with the listener.
pub fn listen(div: &mut RawDiv, id: u64, pressed: fn(u64)) -> bool {
   let Some(sym) = PRESS.get() else {
      return false;
   };
   // SAFETY: `RawDiv` holds its `Box<Interactivity>` at `interactivity`,
   // decoded by `sigs`.
   let interactivity = unsafe {
      div.as_mut_ptr()
         .add(sym.interactivity)
         .cast::<*mut u8>()
         .read_unaligned()
   };
   if interactivity.is_null() {
      return false;
   }
   let Some(data) = gpui::discord_alloc_aligned(align_of::<Listener>(), size_of::<Listener>())
   else {
      return false;
   };
   // SAFETY: `data` holds a `Listener`, aligned for it; `push` is Discord's own
   // `Vec<Box<dyn ..>>::push`, which takes the box.
   unsafe {
      data
         .cast::<Listener>()
         .write_unaligned(Listener { id, pressed });
      (sym.push)(
         interactivity.add(sym.mouse_down_listeners).cast::<c_void>(),
         data,
         &raw const PRESS_VTBL,
      );
   }
   true
}

/// Rust ABI like the `Fn::call` slot it fills: on Linux `extern "C"` would
/// assume the caller widened `phase`, which Rust callers do not.
unsafe fn rail_press(
   data: *const Listener,
   _event: *const c_void,
   phase: u8,
   hitbox: *const c_void,
   window: *const c_void,
   app: *mut u8,
) {
   let _ = std::panic::catch_unwind(|| {
      if phase != PHASE_BUBBLE || data.is_null() || app.is_null() {
         return;
      }
      let Some(sym) = PRESS.get() else {
         return;
      };
      // SAFETY: GPUI passes the live `&Hitbox` and `&Window`.
      if !unsafe { (sym.is_hovered)(hitbox, window) } {
         return;
      }
      // SAFETY: `propagate_event` is a `bool` in `App`, located by `sigs`, and
      // `data` the `Listener` `listen` stored.
      let listener = unsafe {
         app.add(sym.propagate_event).write(0);
         data.read_unaligned()
      };
      (listener.pressed)(listener.id);
   });
}

#[cfg(test)]
mod tests {
   use super::acronym;

   #[test]
   fn initials() {
      assert_eq!(acronym("Read All"), "RA");
      assert_eq!(acronym("  one two three four "), "ott");
      assert_eq!(acronym(""), "?");
   }
}
