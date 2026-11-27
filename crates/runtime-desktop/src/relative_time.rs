//! Relative labels ("3 hours ago", "in 2 days", `<t:..:R>`) rounded down
//! while `phoenix.tweaks.dontRoundTimestamps` is held, as Vencord's
//! `DontRoundMyTimestamps` sets moment's `relativeTimeRounding(Math.floor)`.
//!
//! [`phoenix_sigs::desktop::relative_time`] finds the moment.js port. Its six
//! calls to `round` go through [`unit`], which floors instead. The function
//! scheduling the next redraw computes `(round(seconds / unit) + 0.5) * unit`,
//! the midpoint where rounding changes the label; floored labels change at
//! `(floor(seconds / unit) + 1) * unit`, so its `round` returns
//! `floor + 0.5` through [`next_round`]. It hands an uncounted label ("an
//! hour") `1.5 * unit`; [`next_bucket`] marks those counted, so they redraw at
//! the next whole unit too. "A few seconds" keeps its 44.5 s, which the
//! scheduler rounds up to the 45 s where floored seconds change as well.

use std::sync::{
   OnceLock,
   atomic::{
      AtomicBool,
      Ordering,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::desktop;

type RoundFn = unsafe extern "C" fn(f64) -> f64;
type BucketFn = unsafe extern "C" fn(*mut Bucket, f64, bool) -> *mut Bucket;

/// The bucketing's result.
#[repr(C)]
struct Bucket {
   /// Seconds through years, 0 to 5.
   unit:    u64,
   /// 1 when the label shows a count, `{n} hours`, 0 for `an hour`.
   counted: u64,
   value:   f64,
}

static FLOOR: AtomicBool = AtomicBool::new(false);
/// Discord's `round` and bucketing, set before any call is pointed here.
static ORIGINAL: OnceLock<(RoundFn, BucketFn)> = OnceLock::new();
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Hooks the calls from [`crate::prepare`], before Discord's threads run.
pub fn install(image: &Image<'static>) {
   let found = match desktop::relative_time(image) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("relative time: {err}, timestamps keep rounding to nearest");
         return;
      },
   };
   // SAFETY: the locator decoded `round` and the bucketing as these calls'
   // targets, whose ABI these types spell.
   let original = unsafe {
      (
         std::mem::transmute::<usize, RoundFn>(found.round),
         std::mem::transmute::<usize, BucketFn>(found.bucket),
      )
   };
   let _ = ORIGINAL.set(original);
   let hooks = found
      .rounds
      .iter()
      .map(|&site| (site, unit as *const () as usize))
      .chain([
         (found.next_round, next_round as *const () as usize),
         (found.next_bucket, next_bucket as *const () as usize),
      ]);
   for (site, detour) in hooks {
      // SAFETY: runs before Discord's threads, and each detour has its
      // call's ABI and calls the original while the tweak is off.
      if let Err(err) = unsafe { image.hook_call(site, &[], detour) } {
         log::warn!("relative time: {err}, timestamps keep rounding to nearest");
         return;
      }
   }
   INSTALLED.store(true, Ordering::Release);
   log::info!(
      "relative time: hooked {:#x} and {:#x}",
      found.bucket,
      found.next_change
   );
}

/// Whether every call was hooked, so the tweak can be offered.
pub fn available() -> bool {
   INSTALLED.load(Ordering::Acquire)
}

/// While `on`, relative labels round down.
pub fn floor(on: bool) {
   FLOOR.store(on, Ordering::Release);
}

fn original_round(value: f64) -> f64 {
   match ORIGINAL.get() {
      // SAFETY: Discord's `round`, a pure function of one `f64`.
      Some(&(round, _)) => unsafe { round(value) },
      None => value.round(),
   }
}

/// The bucketing's `round` of the duration in one unit.
extern "C" fn unit(value: f64) -> f64 {
   if FLOOR.load(Ordering::Acquire) {
      value.floor()
   } else {
      original_round(value)
   }
}

/// The scheduler's `round(seconds / unit)`, before it adds 0.5.
extern "C" fn next_round(value: f64) -> f64 {
   if FLOOR.load(Ordering::Acquire) {
      value.floor() + 0.5
   } else {
      original_round(value)
   }
}

/// The scheduler's call of the bucketing, which reads only `unit` and
/// `counted` back.
extern "C" fn next_bucket(out: *mut Bucket, seconds: f64, precise: bool) -> *mut Bucket {
   let Some(&(_, bucket)) = ORIGINAL.get() else {
      return out;
   };
   // SAFETY: the scheduler's own call, forwarded unchanged.
   let out = unsafe { bucket(out, seconds, precise) };
   if FLOOR.load(Ordering::Acquire) && !out.is_null() {
      // SAFETY: the bucketing returns its `sret`, which it just wrote.
      let result = unsafe { &mut *out };
      if result.unit != 0 && result.counted == 0 {
         result.counted = 1;
      }
   }
   out
}
