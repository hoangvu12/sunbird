//! `phoenix.tweaks.alwaysTrust`: answers the two checks Discord's link
//! classifier runs on a clicked link, so websites open without "Leaving
//! Discord" and downloads without "Potential Dangerous Download". Links to
//! apps (non-HTTP schemes) and known abusive domains keep their warnings.

use std::sync::{
   OnceLock,
   atomic::{
      AtomicBool,
      Ordering,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::desktop::{
   self,
   Check,
};
use serde::Deserialize;

/// `is_trusted_domain(ctx, host ptr, host len) -> bool`.
type TrustedFn = unsafe extern "C" fn(usize, usize, usize) -> u8;
/// `suspicious_download(sret: &mut Option<FileName>, url ptr, url len)`.
type DownloadFn = unsafe extern "C" fn(*mut u64, usize, usize) -> *mut u64;

/// The niche the download check's caller reads as `None`.
const NONE: u64 = u64::MAX;

static LINKS: AtomicBool = AtomicBool::new(false);
static FILES: AtomicBool = AtomicBool::new(false);
static TRUSTED: OnceLock<TrustedFn> = OnceLock::new();
static DOWNLOAD: OnceLock<DownloadFn> = OnceLock::new();

/// One `enable` call's options. A missing field counts as on.
#[derive(Deserialize, Default)]
struct Options {
   links: Option<bool>,
   files: Option<bool>,
}

/// Hooks both checks from [`crate::prepare`], before Discord's threads run.
/// Either half stays off on its own when it does not decode.
pub fn install(image: &Image<'static>) {
   if let Some(trampoline) = hook(
      image,
      "trusted domain check",
      desktop::trusted_domain(image),
      trusted_domain as *const () as usize,
   ) {
      // SAFETY: the trampoline replays the displaced entry and continues in
      // the check, which has this ABI.
      let _ = TRUSTED.set(unsafe { std::mem::transmute::<usize, TrustedFn>(trampoline) });
   }
   if let Some(trampoline) = hook(
      image,
      "suspicious download check",
      desktop::suspicious_download(image),
      suspicious_download as *const () as usize,
   ) {
      // SAFETY: as above.
      let _ = DOWNLOAD.set(unsafe { std::mem::transmute::<usize, DownloadFn>(trampoline) });
   }
}

fn hook(
   image: &Image<'static>,
   what: &str,
   found: Result<Check, String>,
   detour: usize,
) -> Option<usize> {
   let found = found
      .inspect_err(|err| log::warn!("{what}: {err}, alwaysTrust leaves its warning on"))
      .ok()?;
   // SAFETY: runs before Discord's threads, and the detour has the check's ABI.
   let hooked = unsafe {
      image.hook_entry(
         found.func,
         found.prologue.pattern,
         found.prologue.len,
         detour,
      )
   };
   match hooked {
      Ok(trampoline) => {
         log::info!("{what}: hooked @ {:#x}", found.func);
         Some(trampoline)
      },
      Err(err) => {
         log::warn!("{what}: {err}");
         None
      },
   }
}

/// Whether either check is hooked, so `phoenix.tweaks.alwaysTrust` exists.
pub fn available() -> bool {
   TRUSTED.get().is_some() || DOWNLOAD.get().is_some()
}

/// Turns each half on while any live `enable` call asks for it.
pub fn apply(live: &[serde_json::Value]) {
   let options = live
      .iter()
      .map(|value| Options::deserialize(value).unwrap_or_default())
      .collect::<Vec<_>>();
   let links = options.iter().any(|o| o.links.unwrap_or(true));
   let files = options.iter().any(|o| o.files.unwrap_or(true));
   if links && TRUSTED.get().is_none() {
      log::warn!("alwaysTrust: the trusted domain check was not found, links keep warning");
   }
   if files && DOWNLOAD.get().is_none() {
      log::warn!("alwaysTrust: the suspicious download check was not found, files keep warning");
   }
   LINKS.store(links, Ordering::Release);
   FILES.store(files, Ordering::Release);
}

extern "C" fn trusted_domain(ctx: usize, host: usize, len: usize) -> u8 {
   if LINKS.load(Ordering::Acquire) {
      return 1;
   }
   // The jump is written just before `TRUSTED` is set, all before Discord runs.
   let original = TRUSTED.wait();
   // SAFETY: the trampoline runs the original check with Discord's arguments.
   unsafe { original(ctx, host, len) }
}

extern "C" fn suspicious_download(sret: *mut u64, url: usize, len: usize) -> *mut u64 {
   if FILES.load(Ordering::Acquire) {
      // SAFETY: the caller hands a slot for the result, and the check itself
      // answers a URL it cannot parse with only this word.
      unsafe { sret.write(NONE) };
      return sret;
   }
   let original = DOWNLOAD.wait();
   // SAFETY: as in `trusted_domain`.
   unsafe { original(sret, url, len) }
}
