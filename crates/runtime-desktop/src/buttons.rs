//! Plugin buttons in the chat header's toolbar (`phoenix.ui.addHeaderButton`),
//! the composer (`phoenix.ui.addComposerButton`) and the user panel
//! (`phoenix.ui.addUserPanelButton`) on Desktop Phoenix.
//!
//! Both rows are `Div`s built through one `when` wrapper per button, found by
//! [`desktop::header_toolbar`] and [`desktop::composer_buttons`]. The call of
//! the member list button's wrapper and of the sticker button's wrapper are
//! pointed at detours that add the plugin buttons to the row they return.
//!
//! A button with an icon Discord can draw is that icon in the size and color
//! of Discord's own toolbar and composer icons, in its tint when it has one,
//! taking presses through [`rail::listen`]. Without one it is a Mana button
//! with its label, a tinted one, a toggle that is on, drawing as primary.
//!
//! The user panel's mute and deafen buttons come back from one call as two
//! `AnyElement`s, found by [`desktop::user_panel`]; its detour swaps the mute
//! button for a row of the plugin buttons followed by the mute button.
//!
//! The header render keeps its `Option<ChannelId>` in its frame, which the
//! header call's island stores for the detour; the composer's and the panel's
//! buttons get the channel the header last drew.

use std::{
   ffi::c_void,
   ptr,
   sync::{
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
      mpsc,
   },
};

use phoenix_hook::{
   image::Image,
   x86::Abi,
};
use phoenix_sigs::desktop::{
   self,
   Frame,
   layout,
};

use crate::{
   accessories::invalidate_discord_windows,
   gpui::{
      self,
      BtnSize,
      BtnVariant,
      RawAnyElement,
      RawDiv,
      RcFnVtbl,
   },
   members::MIN_SNOWFLAKE,
   rail,
};

/// `row.when(cond, |row| row.child(button))`, `(sret, row, cond, &env)`.
type WrapperFn = unsafe extern "C" fn(*mut c_void, *mut c_void, u8, *const c_void) -> *mut c_void;
/// The user panel's `(sret, ..) -> [AnyElement; 2]`, with as many integer
/// arguments as the detour forwards. Win64 callees ignore extra ones.
type PairFn = unsafe extern "C" fn(
   *mut RawAnyElement,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
   usize,
) -> *mut RawAnyElement;
/// The integer arguments [`PairFn`] forwards, the return pointer included.
const PAIR_ARGS: usize = 8;

/// The row a button joins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bar {
   Header,
   Composer,
   Panel,
}

/// What the detours draw for one registered button.
#[derive(Clone, Debug)]
pub struct Drawn {
   pub id:    u64,
   pub bar:   Bar,
   pub label: String,
   /// An asset path from [`crate::icons::resolve`].
   pub icon:  Option<&'static str>,
   /// The icon's ARGB color, which plugins also set for a toggle that is on.
   pub tint:  Option<u32>,
}

/// Discord's toolbar and composer icons: 24 px in a 32 px hit area.
const ICON_PX: f32 = 24.0;
const SLOT_PX: f32 = 32.0;
/// The user panel's microphone and headphones: 20 px in a 32 px hit area.
const PANEL_ICON_PX: f32 = 20.0;
/// Discord's dark theme interactive icon color.
const ICON_COLOR: u32 = 0xFFB5_BAC1;
const ALIGN_CENTER: u8 = 4;
const JUSTIFY_CENTER: u8 = 4;

static BUTTONS: RwLock<Vec<Drawn>> = RwLock::new(Vec::new());
static ORIG_HEADER: OnceLock<WrapperFn> = OnceLock::new();
static ORIG_COMPOSER: OnceLock<WrapperFn> = OnceLock::new();
static ORIG_PANEL: OnceLock<PairFn> = OnceLock::new();
/// The `Div` size both rows move, checked against the decoded layout.
static DIV_SIZE: AtomicUsize = AtomicUsize::new(0);
/// The header render's frame, stored by the header call's island.
static HEADER_FRAME: AtomicUsize = AtomicUsize::new(0);
static CHANNEL_SLOT: AtomicUsize = AtomicUsize::new(0);
/// The channel the chat header last drew, `0` for none.
static CHANNEL: AtomicU64 = AtomicU64::new(0);
static PRESSES: OnceLock<mpsc::Sender<u64>> = OnceLock::new();

static BUTTON_VTBL: RcFnVtbl = RcFnVtbl {
   drop_in_place: ptr::null(),
   size:          size_of::<u64>(),
   align:         align_of::<u64>(),
   call_once:     button_press as *const c_void,
   call_mut:      button_press as *const c_void,
   call:          button_press as *const c_void,
   extra:         ptr::null(),
};

/// Replaces what the detours draw and redraws Discord.
pub fn sync(mut buttons: Vec<Drawn>) {
   for button in &mut buttons {
      if button.label.is_empty() {
         "Plugin".clone_into(&mut button.label);
      }
   }
   *BUTTONS.write().unwrap_or_else(PoisonError::into_inner) = buttons;
   invalidate_discord_windows();
}

/// The channel the chat header last drew.
pub fn current_channel() -> Option<u64> {
   Some(CHANNEL.load(Ordering::Relaxed)).filter(|&id| id >= MIN_SNOWFLAKE)
}

/// Hooks both rows, from `DllMain` after [`gpui::locate`].
pub fn install(image: &Image<'static>) {
   let Some(div) = gpui::layout().map(|layout| layout.div.size) else {
      log::warn!("desktop buttons: no GPUI builders, skipping");
      return;
   };
   if div > layout::DIV_CAP {
      log::warn!("desktop buttons: Div is {div:#x} bytes, skipping");
      return;
   }
   DIV_SIZE.store(div, Ordering::Release);
   if let Err(err) = rail::install_press(image) {
      log::warn!("desktop buttons: {err}, buttons draw their labels");
   }
   match desktop::header_toolbar(image) {
      Ok(found) if found.row.div_size == div => install_header(image, &found),
      Ok(found) => {
         log::warn!(
            "desktop buttons: header moves {:#x} bytes",
            found.row.div_size
         );
      },
      Err(err) => log::warn!("desktop buttons: {err}, skipping the header"),
   }
   match desktop::composer_buttons(image) {
      Ok(row) if row.div_size == div => {
         hook(
            image,
            &row,
            &[],
            composer_detour as *const () as usize,
            &ORIG_COMPOSER,
            "composer",
         );
      },
      Ok(row) => log::warn!("desktop buttons: composer moves {:#x} bytes", row.div_size),
      Err(err) => log::warn!("desktop buttons: {err}, skipping the composer"),
   }
   if crate::switches::skip(crate::switches::Group::Panel, "user panel buttons") {
      return;
   }
   match desktop::user_panel(image) {
      Ok(found) if found.args <= PAIR_ARGS => install_panel(image, &found),
      Ok(found) => log::warn!("desktop buttons: user panel pair takes {} args", found.args),
      Err(err) => log::warn!("desktop buttons: {err}, skipping the user panel"),
   }
}

fn install_panel(image: &Image<'static>, found: &desktop::UserPanel) {
   // SAFETY: the pair builder, `(sret, ..) -> [AnyElement; 2]` with at most
   // `PAIR_ARGS` integer arguments, stored before any call can reach the
   // detour.
   let _ = ORIG_PANEL.set(unsafe { std::mem::transmute::<usize, PairFn>(found.pair) });
   // SAFETY: runs from `prepare` before Discord threads execute; the detour
   // forwards every argument the call passes.
   match unsafe { image.hook_call(found.site, &[], panel_detour as *const () as usize) } {
      Ok(target) if target == found.pair => {
         log::info!("desktop buttons: hooked the user panel @ {:#x}", found.site);
      },
      Ok(target) => {
         log::warn!(
            "desktop buttons: user panel {:#x} called {target:#x}",
            found.site
         );
      },
      Err(err) => log::warn!("desktop buttons: user panel hook failed: {err}"),
   }
}

fn install_header(image: &Image<'static>, found: &desktop::HeaderToolbar) {
   CHANNEL_SLOT.store(found.channel_slot, Ordering::Release);
   let island = store_frame(Frame::of(Abi::of(image)), HEADER_FRAME.as_ptr() as usize);
   hook(
      image,
      &found.row,
      &island,
      header_detour as *const () as usize,
      &ORIG_HEADER,
      "header",
   );
}

/// Island code storing `frame` at `to`: `mov rax, to; mov [rax], frame`, the
/// stack through `r11`. Neither is an argument register, and the wrapper's
/// result overwrites `rax`.
fn store_frame(frame: Frame, to: usize) -> Vec<u8> {
   let mut code = vec![0x48, 0xB8];
   code.extend(to.to_le_bytes());
   match frame {
      Frame::Reg(register) => {
         let number = u8::try_from(register.number()).unwrap_or(0);
         code.extend([0x48 | (number >> 3 & 1) << 2, 0x89, (number & 7) << 3]);
      },
      Frame::Stack => code.extend([0x4C, 0x8D, 0x5C, 0x24, 0x08, 0x4C, 0x89, 0x18]),
   }
   code
}

fn hook(
   image: &Image<'static>,
   row: &desktop::ButtonRow,
   island: &[u8],
   detour: usize,
   orig: &OnceLock<WrapperFn>,
   what: &str,
) {
   // SAFETY: the wrapper, `(sret, row, cond, &env) -> Div`, stored before any
   // call can reach the detour.
   let _ = orig.set(unsafe { std::mem::transmute::<usize, WrapperFn>(row.wrapper) });
   // SAFETY: runs from `prepare` before Discord threads execute; the island
   // only touches `rax` and `r11`, which the wrapper does not read.
   match unsafe { image.hook_call(row.site, island, detour) } {
      Ok(target) if target == row.wrapper => {
         log::info!("desktop buttons: hooked the {what} row @ {:#x}", row.site);
      },
      Ok(target) => {
         log::warn!(
            "desktop buttons: {what} row {:#x} called {target:#x}",
            row.site
         );
      },
      Err(err) => log::warn!("desktop buttons: {what} row hook failed: {err}"),
   }
}

unsafe extern "C" fn header_detour(
   sret: *mut c_void,
   row: *mut c_void,
   cond: u8,
   env: *const c_void,
) -> *mut c_void {
   let Some(orig) = ORIG_HEADER.get().copied() else {
      return sret;
   };
   // SAFETY: forwards the wrapper's own arguments.
   let out = unsafe { orig(sret, row, cond, env) };
   let frame = HEADER_FRAME.load(Ordering::Relaxed);
   if frame != 0 {
      let slot = CHANNEL_SLOT.load(Ordering::Relaxed);
      // SAFETY: the island stored the live header render's frame, which keeps
      // its `Option<ChannelId>` argument at `slot`: the tag, then the id.
      let channel = unsafe {
         let at = (frame as *const u8).add(slot);
         if at.cast::<u32>().read_unaligned() == 1 {
            at.add(8).cast::<u64>().read_unaligned()
         } else {
            0
         }
      };
      CHANNEL.store(channel, Ordering::Relaxed);
   }
   let _ = std::panic::catch_unwind(|| append(Bar::Header, out));
   out
}

unsafe extern "C" fn composer_detour(
   sret: *mut c_void,
   row: *mut c_void,
   cond: u8,
   env: *const c_void,
) -> *mut c_void {
   let Some(orig) = ORIG_COMPOSER.get().copied() else {
      return sret;
   };
   // SAFETY: forwards the wrapper's own arguments.
   let out = unsafe { orig(sret, row, cond, env) };
   let _ = std::panic::catch_unwind(|| append(Bar::Composer, out));
   out
}

unsafe extern "C" fn panel_detour(
   sret: *mut RawAnyElement,
   a1: usize,
   a2: usize,
   a3: usize,
   a4: usize,
   a5: usize,
   a6: usize,
   a7: usize,
) -> *mut RawAnyElement {
   let Some(orig) = ORIG_PANEL.get().copied() else {
      return sret;
   };
   // SAFETY: forwards the call's own arguments; past the ones it passes, the
   // stacked words are the caller's frame, which the builder never reads.
   let out = unsafe { orig(sret, a1, a2, a3, a4, a5, a6, a7) };
   let _ = std::panic::catch_unwind(|| prepend_panel(out));
   out
}

/// Replaces the pair's mute button with a row of the plugin buttons and it.
fn prepend_panel(pair: *mut RawAnyElement) {
   let buttons = registered(Bar::Panel);
   if pair.is_null() || buttons.is_empty() || !gpui::supports_push_any() {
      return;
   }
   let Some(mut row) = gpui::h_row(0.0, false) else {
      return;
   };
   gpui::style_div(&mut row, |s| s.float(s.at.flex_shrink, 0.0));
   row = push_buttons(row, buttons);
   // SAFETY: `pair` holds the two `AnyElement`s the builder just returned;
   // the mute button moves into `row`, and `row` takes its place below.
   let mut mute = unsafe { pair.read() };
   if gpui::push_any(&mut row, &mut mute) {
      gpui::write_any(row, pair);
   }
}

/// The buttons registered for `bar`, highest priority first.
fn registered(bar: Bar) -> Vec<Drawn> {
   BUTTONS
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .iter()
      .filter(|button| button.bar == bar)
      .cloned()
      .collect()
}

/// Adds the buttons registered for `bar` to the row the wrapper returned.
fn append(bar: Bar, div: *mut c_void) {
   let size = DIV_SIZE.load(Ordering::Relaxed);
   if div.is_null() || size == 0 || size > layout::DIV_CAP {
      return;
   }
   let buttons = registered(bar);
   if buttons.is_empty() {
      return;
   }
   let mut row = RawDiv::zeroed();
   // SAFETY: `div` is the `Div` of `size` bytes the wrapper just wrote, moved
   // out here and back below.
   unsafe { ptr::copy_nonoverlapping(div.cast::<u8>(), row.as_mut_ptr(), size) };
   row = push_buttons(row, buttons);
   // SAFETY: writes the row back where the wrapper returned it.
   unsafe { ptr::copy_nonoverlapping(row.as_mut_ptr(), div.cast::<u8>(), size) };
}

/// `row` with `buttons` added.
fn push_buttons(mut row: RawDiv, buttons: Vec<Drawn>) -> RawDiv {
   for button in buttons {
      if let Some(slot) = icon_slot(&button) {
         row = gpui::push_div(row, slot);
         continue;
      }
      let variant = if button.tint.is_some() {
         BtnVariant::Primary
      } else {
         BtnVariant::Secondary
      };
      let id = format!("sunbird-button-{}", button.id);
      // The panel shares its row with the account name, which a full label
      // pushes out of view.
      let label = if button.bar == Bar::Panel {
         rail::acronym(&button.label)
      } else {
         button.label
      };
      if let Some(raw) = gpui::build_raw_button(
         &id,
         &label,
         variant,
         BtnSize::Small,
         &raw const BUTTON_VTBL,
         button.id,
      ) {
         row = gpui::push_raw_button(row, raw);
      }
   }
   row
}

/// The button's icon centered in a hit area taking presses, or nothing when
/// it has no icon or presses cannot be taken.
fn icon_slot(button: &Drawn) -> Option<RawDiv> {
   let path = button.icon?;
   if !rail::press_ready() {
      return None;
   }
   let color = gpui::argb_to_hsla(button.tint.unwrap_or(ICON_COLOR));
   let px = if button.bar == Bar::Panel {
      PANEL_ICON_PX
   } else {
      ICON_PX
   };
   let mut icon = gpui::svg_element(path, px, color)?;
   let mut slot = gpui::h_row(0.0, false)?;
   gpui::style_div(&mut slot, |s| {
      s.lengths(&s.at.size, gpui::gpui_px(SLOT_PX));
      s.set(s.at.align_items, ALIGN_CENTER);
      s.set(s.at.justify_content, JUSTIFY_CENTER);
      s.float(s.at.flex_shrink, 0.0);
   });
   if !gpui::push_any(&mut slot, &mut icon) || !rail::listen(&mut slot, button.id, pressed) {
      return None;
   }
   Some(slot)
}

fn pressed(id: u64) {
   let _ = presses().send(id);
}

/// Mana `Button::on_click`'s `Fn::call(&self, event, window, app)`.
unsafe extern "C" fn button_press(
   self_ptr: *const u64,
   _event: *const c_void,
   _window: *mut c_void,
   _app: *mut c_void,
) {
   if self_ptr.is_null() {
      return;
   }
   // SAFETY: `self_ptr` points at the button id inside our `Rc<dyn Fn>`.
   pressed(unsafe { self_ptr.read() });
}

/// Runs presses off Discord's UI thread, which must not wait on plugins.
fn presses() -> &'static mpsc::Sender<u64> {
   PRESSES.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<u64>();
      let _ = std::thread::Builder::new()
         .name("sunbird-buttons".to_owned())
         .spawn(move || {
            while let Ok(id) = rx.recv() {
               if let Some(engine) = phoenix_runtime::engine() {
                  crate::js::ui::press_button(&engine, id, current_channel());
               }
            }
         });
      tx
   })
}

#[cfg(test)]
mod tests {
   use phoenix_hook::x86::Register;

   use super::*;

   #[test]
   fn islands_store_the_frame() {
      let text = |frame: Frame| {
         let code = store_frame(frame, 0x1122_3344_5566_7788);
         phoenix_hook::x86::disasm(&code, 0, usize::MAX)
            .into_iter()
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("; ")
      };
      assert_eq!(
         text(Frame::Reg(Register::RBP)),
         "mov rax,1122334455667788h; mov [rax],rbp"
      );
      assert_eq!(
         text(Frame::Stack),
         "mov rax,1122334455667788h; lea r11,[rsp+8]; mov [rax],r11"
      );
   }
}
