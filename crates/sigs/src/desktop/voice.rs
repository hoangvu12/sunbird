//! Where Desktop Phoenix leaves voice on its own: the DM call it hangs up after
//! three minutes alone, and the server voice channel it moves an idle user out
//! of.
//!
//! `discord-desktop-voice`'s `CallIdleManager` sleeps 180 s whenever the user
//! is left alone in a DM or group call, and its task then asks the experiment
//! `2026-10-camp-in-dm` for its `CallIdleManager` bucket: bucket 1 keeps the
//! call, anything else disconnects with the reason `call_idle_disconnect`.
//! `(ctx, name, len, 0, key, len) -> (bool, u64)` returns `Some(bucket)` in
//! `al` and `rdx`.
//!
//! `libdiscord/crates/ops-voice/src/guild_afk_timeout.rs` runs the guild's AFK
//! timeout. When it fires, one function moves the user to the guild's AFK
//! channel (traced as `afk move`) and another disconnects them (`afk
//! disconnect`). Both take ids and borrow the store, return nothing, and have
//! one caller each, the timer's task.

use phoenix_hook::{
   image::Image,
   x86::Line,
};

use super::{
   call_index,
   callee,
   function_code,
   hookable,
   loader_of,
};
use crate::{
   Found,
   one,
};

const DISCONNECT_REASON: &[u8] = b"call_idle_disconnect";
const EXPERIMENT_KEY: &[u8] = b"CallIdleManager";
const AFK_MOVE: &[u8] = b"afk move";
const AFK_DISCONNECT: &[u8] = b"afk disconnect";
/// Lines between the bucket call and the reads of its answer.
const ANSWER_REACH: usize = 6;

/// `CallIdleManager`'s timer task and its call asking for the bucket.
#[derive(Clone, Copy, Debug)]
pub struct CallIdle {
   pub task:   usize,
   /// The bucket call, `call rel32` or through a slot.
   pub site:   usize,
   /// What it calls.
   pub bucket: usize,
}

/// The AFK timeout's two actions and their one call each.
#[derive(Clone, Copy, Debug)]
pub struct AfkTimeout {
   /// `(&store, channel)`, moving to the AFK channel.
   pub move_to:         usize,
   pub move_site:       usize,
   /// `(&store, channel, bool, channel)`, disconnecting.
   pub disconnect:      usize,
   pub disconnect_site: usize,
}

fn decode(image: &Image<'_>, func: usize, name: &str) -> Found<Vec<Line>> {
   let code = function_code(image, func, name)?;
   Ok(phoenix_hook::x86::disasm(code, func, usize::MAX))
}

/// The one function loading `call_idle_disconnect`, and its first call after
/// it loads `CallIdleManager`, whose answer it reads as `test al, 1` and
/// `cmp rdx, 1`.
pub fn call_idle(image: &Image<'_>) -> Found<CallIdle> {
   let task = loader_of(image, "idle call task", DISCONNECT_REASON)?;
   let keys = image.find_bytes(EXPERIMENT_KEY);
   let lines = decode(image, task, "the idle call task")?;
   let key = lines
      .iter()
      .position(|line| {
         line.text.starts_with("lea ") && line.target.is_some_and(|at| keys.contains(&at))
      })
      .ok_or("the idle call task loads no CallIdleManager")?;
   let (index, line) = lines
      .iter()
      .enumerate()
      .skip(key)
      .find(|(_, line)| line.text.starts_with("call "))
      .ok_or("the idle call task calls nothing after CallIdleManager")?;
   let bucket = callee(image, line).ok_or("the bucket call does not decode")?;
   if !hookable(image, line) {
      return Err(format!(
         "the bucket call at {:#x} cannot be hooked",
         line.addr
      ));
   }
   let answer = &lines[index + 1..(index + 1 + ANSWER_REACH).min(lines.len())];
   let reads = |text: &str| answer.iter().any(|line| line.text == text);
   if !reads("test al,1") || !reads("cmp rdx,1") {
      return Err(format!(
         "the bucket call at {:#x} is not read as Option<u64>",
         line.addr
      ));
   }
   Ok(CallIdle {
      task,
      site: line.addr,
      bucket,
   })
}

/// The functions tracing `afk move` and `afk disconnect`, which both first
/// read the user's voice state through the same call, and are called once
/// each.
pub fn afk_timeout(image: &Image<'_>) -> Found<AfkTimeout> {
   let move_to = loader_of(image, "afk move", AFK_MOVE)?;
   let disconnect = loader_of(image, "afk disconnect", AFK_DISCONNECT)?;
   let first_call = |func: usize, name: &str| -> Found<usize> {
      decode(image, func, name)?
         .iter()
         .find_map(|line| callee(image, line))
         .ok_or_else(|| format!("{name} calls nothing"))
   };
   if first_call(move_to, "afk move")? != first_call(disconnect, "afk disconnect")? {
      return Err("afk move and afk disconnect read the voice state differently".to_owned());
   }
   // The index holds every `E8` that decodes into code, so a site counts only
   // where its caller decodes to a call there.
   let site = |func: usize, name: &str| -> Found<usize> {
      let sites = call_index(image)
         .sites(func)
         .filter(|&site| {
            image
               .function_bounds(site)
               .and_then(|(caller, _)| decode(image, caller, name).ok())
               .is_some_and(|lines| {
                  lines.iter().any(|line| {
                     line.addr == site && hookable(image, line) && callee(image, line) == Some(func)
                  })
               })
         })
         .collect::<Vec<_>>();
      one(&format!("{name} call"), &sites)
   };
   Ok(AfkTimeout {
      move_to,
      move_site: site(move_to, "afk move")?,
      disconnect,
      disconnect_site: site(disconnect, "afk disconnect")?,
   })
}
