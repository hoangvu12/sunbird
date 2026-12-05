use std::sync::OnceLock;

use phoenix_hook::image::Image;
use phoenix_sigs::locate::channel_menu::DmInput;

use crate::context_menu::{
   self,
   RawMenuVec,
};

type ChannelFn = unsafe extern "C" fn(
   out: *mut RawMenuVec,
   channel_id: u64,
   a2: usize,
   a3: usize,
) -> *mut RawMenuVec;
type UserFn = unsafe extern "C" fn(
   out: *mut RawMenuVec,
   user_id: u64,
   a2: usize,
   a3: usize,
   input: *const u8,
   s1: usize,
   s2: usize,
) -> *mut RawMenuVec;

const CHANNEL_ARGS: usize = 4;
const USER_ARGS: usize = 7;
const USER_INPUT_ARG: usize = 4;

static GUILD: OnceLock<ChannelFn> = OnceLock::new();
static GROUP_DM: OnceLock<ChannelFn> = OnceLock::new();
static USER: OnceLock<UserFn> = OnceLock::new();
static INPUT: OnceLock<DmInput> = OnceLock::new();

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let menus = match crate::located::CHANNEL_MENUS.get(ix) {
      Ok(menus) => menus,
      Err(err) => {
         log::warn!("channel menus: {err}, skipping");
         return;
      },
   };
   if menus.guild.args > CHANNEL_ARGS
      || menus.group_dm.args > CHANNEL_ARGS
      || menus.dm.args != USER_ARGS
      || menus.dm_input.arg != USER_INPUT_ARG
   {
      log::warn!("channel menus: {menus:x?} take other arguments than the detours, skipping");
      return;
   }
   let _ = INPUT.set(menus.dm_input);
   // SAFETY: runs from `prepare` before Discord's threads; each detour takes
   // its builder's arguments, as checked above.
   unsafe {
      hook(
         image,
         &GUILD,
         menus.guild.addr,
         guild_detour as *const () as usize,
      );
      hook(
         image,
         &GROUP_DM,
         menus.group_dm.addr,
         group_dm_detour as *const () as usize,
      );
      hook(
         image,
         &USER,
         menus.dm.addr,
         user_detour as *const () as usize,
      );
   }
   log::info!("channel menus: hooked {menus:x?}");
}

pub fn hooked() -> bool {
   GUILD.get().is_some()
      && GROUP_DM.get().is_some()
      && USER.get().is_some()
      && context_menu::message_menu_found()
}

/// # Safety
///
/// As [`crate::hook`], with `F` the builder at `target`.
unsafe fn hook<F: Copy>(image: &Image<'static>, slot: &OnceLock<F>, target: usize, detour: usize) {
   // SAFETY: forwarded from the caller.
   if let Some(original) = unsafe { crate::hook::<F>(image, target, detour, "channel menus") } {
      let _ = slot.set(original);
   }
}

const AFTER_MARK_AS_READ: usize = 1;

unsafe extern "C" fn guild_detour(
   out: *mut RawMenuVec,
   channel: u64,
   a2: usize,
   a3: usize,
) -> *mut RawMenuVec {
   let Some(original) = GUILD.get() else {
      return out;
   };
   // SAFETY: forwards the builder's own arguments.
   let built = unsafe { original(out, channel, a2, a3) };
   with_rows(out, channel, |_| Some(AFTER_MARK_AS_READ));
   built
}

unsafe extern "C" fn group_dm_detour(
   out: *mut RawMenuVec,
   channel: u64,
   a2: usize,
   a3: usize,
) -> *mut RawMenuVec {
   let Some(original) = GROUP_DM.get() else {
      return out;
   };
   // SAFETY: forwards the builder's own arguments.
   let built = unsafe { original(out, channel, a2, a3) };
   with_rows(out, channel, |_| Some(AFTER_MARK_AS_READ));
   built
}

unsafe extern "C" fn user_detour(
   out: *mut RawMenuVec,
   user: u64,
   a2: usize,
   a3: usize,
   input: *const u8,
   s1: usize,
   s2: usize,
) -> *mut RawMenuVec {
   let Some(original) = USER.get() else {
      return out;
   };
   let channel = match (INPUT.get(), input.is_null()) {
      (Some(at), false) => {
         // SAFETY: `input` is the caller's live menu input, whose
         // `Option<ChannelId>` the locator decoded at these offsets.
         unsafe {
            (input.add(at.channel).cast::<u64>().read_unaligned() == 1)
               .then(|| input.add(at.channel_id).cast::<u64>().read_unaligned())
         }
      },
      _ => None,
   };
   // SAFETY: forwards the builder's own arguments.
   let built = unsafe { original(out, user, a2, a3, input, s1, s2) };
   if let Some(channel) = channel {
      with_rows(out, channel, |vec| {
         Some(context_menu::row_index(vec, "mark-channel-read")? + 1)
      });
   }
   built
}

fn with_rows(
   out: *mut RawMenuVec,
   channel: u64,
   at: impl FnOnce(*mut RawMenuVec) -> Option<usize>,
) {
   if out.is_null() || channel == 0 || !context_menu::has_channel_rows() {
      return;
   }
   let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      if let Some(at) = at(out) {
         context_menu::insert_channel_rows(out, at, channel);
      }
   }));
}
