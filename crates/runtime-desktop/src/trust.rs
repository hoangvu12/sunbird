use std::sync::{
   OnceLock,
   atomic::{
      AtomicBool,
      Ordering,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::Found;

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

/// Hooks both checks from [`crate::prepare`], before Discord's threads run.
/// Either half stays off on its own when it does not decode.
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if let Some(original) = hook::<TrustedFn>(
      image,
      "trusted domain check",
      crate::located::TRUSTED_DOMAIN.get(ix),
      trusted_domain as *const () as usize,
   ) {
      let _ = TRUSTED.set(original);
   }
   if let Some(original) = hook::<DownloadFn>(
      image,
      "suspicious download check",
      crate::located::SUSPICIOUS_DOWNLOAD.get(ix),
      suspicious_download as *const () as usize,
   ) {
      let _ = DOWNLOAD.set(original);
   }
}

fn hook<F: Copy>(
   image: &Image<'static>,
   what: &str,
   found: Found<usize>,
   detour: usize,
) -> Option<F> {
   let func = found
      .inspect_err(|err| log::warn!("{what}: {err}, alwaysTrust leaves its warning on"))
      .ok()?;
   // SAFETY: runs before Discord's threads, and the detour has the check's
   // register-only ABI, which the locator checked.
   unsafe { crate::hook::<F>(image, func, detour, what) }
}

/// Whether the link half is hooked.
pub fn links_ready() -> bool {
   TRUSTED.get().is_some()
}

/// Whether the download half is hooked.
pub fn files_ready() -> bool {
   DOWNLOAD.get().is_some()
}

/// Skips each warning while its half is on.
pub fn trust(links: bool, files: bool) {
   LINKS.store(links, Ordering::Release);
   FILES.store(files, Ordering::Release);
}

extern "C" fn trusted_domain(ctx: usize, host: usize, len: usize) -> u8 {
   if LINKS.load(Ordering::Acquire) {
      return 1;
   }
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
