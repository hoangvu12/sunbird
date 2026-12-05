//! The switches plugins of either engine hold on. Each stays on while any
//! plugin holds it.

use std::sync::{
   Mutex,
   PoisonError,
   atomic::{
      AtomicU64,
      Ordering,
   },
};

#[cfg(target_os = "linux")] use crate::wheel;
use crate::{
   avatar_viewer,
   call_buttons,
   call_idle::{
      self,
      Timer,
   },
   composer,
   counts::{
      self,
      Count,
   },
   forward,
   reactions,
   relative_time,
   roles,
   sidebar,
   spotify::{
      self,
      Tweak,
   },
   stream,
   trust,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Hold {
   HiddenCount(Count),
   CallIdleOff(Timer),
   AvatarViewer,
   FavoriteMedia,
   StreamQuality,
   CollapsedChannels,
   ExpandRoles,
   StayAfterForward,
   QuickReactions(u8),
   HiddenGift,
   HiddenCalls,
   Spotify(Tweak),
   WheelLineHeight,
   RoundDown,
   TrustLinks,
   TrustFiles,
}

struct Held {
   id:    u64,
   owner: String,
   hold:  Hold,
}

static HELD: Mutex<Vec<Held>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(1);

/// Takes `hold` for plugin `owner`, or `None` where this build lacks it.
pub fn take(owner: &str, hold: Hold) -> Option<u64> {
   let taken = match hold {
      Hold::CollapsedChannels => sidebar::collapse(true),
      Hold::ExpandRoles => roles::acquire(),
      Hold::StayAfterForward => forward::acquire(),
      #[cfg(target_os = "linux")]
      Hold::WheelLineHeight => wheel::acquire(),
      #[cfg(not(target_os = "linux"))]
      Hold::WheelLineHeight => false,
      Hold::QuickReactions(_) => reactions::ready(),
      Hold::HiddenGift => composer::hide_gift(true),
      Hold::Spotify(tweak) => spotify::acquire(tweak),
      Hold::AvatarViewer => avatar_viewer::ready(),
      #[cfg(x86_desktop)]
      Hold::FavoriteMedia => crate::favorite_media::ready(),
      #[cfg(not(x86_desktop))]
      Hold::FavoriteMedia => false,
      Hold::StreamQuality => stream::ready(),
      Hold::HiddenCalls => call_buttons::ready(),
      Hold::RoundDown => relative_time::ready(),
      Hold::TrustLinks => trust::links_ready(),
      Hold::TrustFiles => trust::files_ready(),
      Hold::HiddenCount(_) | Hold::CallIdleOff(_) => true,
   };
   if !taken {
      return None;
   }
   let id = NEXT.fetch_add(1, Ordering::Relaxed);
   let mut holds = HELD.lock().unwrap_or_else(PoisonError::into_inner);
   // The newest hold wins, so its count is the one to show.
   if let Hold::QuickReactions(count) = hold
      && !reactions::set(Some(count))
   {
      return None;
   }
   holds.push(Held {
      id,
      owner: owner.to_owned(),
      hold,
   });
   apply(&holds);
   drop(holds);
   Some(id)
}

/// Drops the hold [`take`] returned `id` for.
pub fn release(id: u64) {
   drop_where(|held| held.id == id);
}

/// Drops every hold plugin `owner` took.
pub fn forget(owner: &str) {
   drop_where(|held| held.owner == owner);
}

fn drop_where(gone: impl Fn(&Held) -> bool) {
   let mut holds = HELD.lock().unwrap_or_else(PoisonError::into_inner);
   let mut reactions_gone = false;
   holds.retain(|entry| {
      if !gone(entry) {
         return true;
      }
      match entry.hold {
         Hold::CollapsedChannels => {
            sidebar::collapse(false);
         },
         Hold::StayAfterForward => forward::release(),
         Hold::ExpandRoles => roles::release(),
         #[cfg(target_os = "linux")]
         Hold::WheelLineHeight => wheel::release(),
         #[cfg(not(target_os = "linux"))]
         Hold::WheelLineHeight => {},
         Hold::HiddenGift => {
            composer::hide_gift(false);
         },
         Hold::Spotify(tweak) => spotify::release(tweak),
         Hold::QuickReactions(_) => reactions_gone = true,
         Hold::AvatarViewer
         | Hold::FavoriteMedia
         | Hold::StreamQuality
         | Hold::HiddenCalls
         | Hold::RoundDown
         | Hold::TrustLinks
         | Hold::TrustFiles
         | Hold::HiddenCount(_)
         | Hold::CallIdleOff(_) => {},
      }
      false
   });
   if reactions_gone {
      reactions::set(quick_reactions(&holds));
   }
   apply(&holds);
   drop(holds);
}

fn quick_reactions(held: &[Held]) -> Option<u8> {
   held.iter().rev().find_map(|entry| {
      if let Hold::QuickReactions(count) = entry.hold { Some(count) } else { None }
   })
}

/// Sets the switches that take the whole set of holds at once.
fn apply(held: &[Held]) {
   counts::hide(held.iter().filter_map(|entry| {
      if let Hold::HiddenCount(count) = entry.hold { Some(count) } else { None }
   }));
   call_idle::turn_off(held.iter().filter_map(|entry| {
      if let Hold::CallIdleOff(timer) = entry.hold { Some(timer) } else { None }
   }));
   avatar_viewer::unlock(held.iter().any(|entry| entry.hold == Hold::AvatarViewer));
   #[cfg(x86_desktop)]
   crate::favorite_media::enable(held.iter().any(|entry| entry.hold == Hold::FavoriteMedia));
   stream::unlock(held.iter().any(|entry| entry.hold == Hold::StreamQuality));
   call_buttons::hide(held.iter().any(|entry| entry.hold == Hold::HiddenCalls));
   relative_time::floor(held.iter().any(|entry| entry.hold == Hold::RoundDown));
   trust::trust(
      held.iter().any(|entry| entry.hold == Hold::TrustLinks),
      held.iter().any(|entry| entry.hold == Hold::TrustFiles),
   );
}
