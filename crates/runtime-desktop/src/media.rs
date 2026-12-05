//! Every raster picture ends in GPUI's `Window::paint_image`, whose last
//! argument asks the shader for grayscale. Emoji in text and custom painters
//! have no `Img`, so their pictures have no URL.

use std::{
   cell::{
      Cell,
      RefCell,
   },
   collections::VecDeque,
   ffi::c_void,
   ptr,
   sync::{
      Arc,
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      RwLock,
      mpsc,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::{
   Decoration,
   MessageDecoration,
};

use crate::{
   accessories::invalidate_discord_windows,
   cache::{
      BoundedCache,
      batch,
   },
   gpui::{
      self,
      RawAnyElement,
      SharedString,
   },
};

/// `Window::paint_image(&mut self, bounds, clip, radii, data: Arc<RenderImage>,
/// frame, grayscale) -> Result<()>`, the result an error pointer or null.
type PaintImageFn = unsafe extern "C" fn(
   window: *mut c_void,
   bounds: *const Bounds,
   clip: *const Bounds,
   radii: *const Corners,
   data: usize,
   frame: usize,
   grayscale: usize,
) -> usize;

/// `ElementObject::paint(&mut self, window: &mut Window, cx: &mut App)` on a
/// `Drawable`.
type PaintFn = unsafe extern "C" fn(this: *mut u8, window: *mut c_void, cx: *mut c_void) -> usize;

/// GPUI's `Bounds<Pixels>`: origin, then size.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct Bounds {
   x:      f32,
   y:      f32,
   width:  f32,
   height: f32,
}

impl Bounds {
   fn intersect(self, other: Self) -> Self {
      let x = self.x.max(other.x);
      let y = self.y.max(other.y);
      Self {
         x,
         y,
         width: ((self.x + self.width).min(other.x + other.width) - x).max(0.0),
         height: ((self.y + self.height).min(other.y + other.height) - y).max(0.0),
      }
   }

   fn contains(self, (x, y): (f32, f32)) -> bool {
      (self.x..self.x + self.width).contains(&x) && (self.y..self.y + self.height).contains(&y)
   }
}

/// GPUI's `Corners<Pixels>`, the four radii.
#[repr(C)]
#[derive(Clone, Copy)]
struct Corners([f32; 4]);

#[derive(Debug, PartialEq, Eq)]
struct Marks {
   media:       bool,
   attachments: Box<[u64]>,
}

impl Marks {
   fn of(decoration: MessageDecoration) -> Option<Self> {
      (decoration.grayscale_media || !decoration.grayscale_attachments.is_empty()).then(|| {
         Self {
            media:       decoration.grayscale_media,
            attachments: decoration.grayscale_attachments.into_boxed_slice(),
         }
      })
   }

   fn grays(&self, url: Option<&str>, bounds: Bounds, radii: Corners) -> bool {
      match url {
         Some(url) if attachment_id(url).is_some_and(|id| self.attachments.contains(&id)) => true,
         Some(url) => self.media && !AUTHOR_PATHS.iter().any(|path| url.contains(path)),
         None => self.media && !looks_like_avatar(bounds, radii),
      }
   }
}

const AUTHOR_PATHS: &[&str] = &[
   "/avatars/",
   "/avatar-decoration-presets/",
   "/role-icons/",
   "/clan-badges/",
   "/guild-tag-badges/",
   "/badge-icons/",
];

/// The attachment id in a CDN or media proxy URL,
/// `/attachments/{channel}/{attachment}/{file name}`.
fn attachment_id(url: &str) -> Option<u64> {
   let (_, path) = url.split_once("/attachments/")?;
   path.split('/').nth(1)?.parse().ok()
}

fn looks_like_avatar(bounds: Bounds, Corners(radii): Corners) -> bool {
   let side = bounds.width.min(bounds.height);
   side > 0.0 && radii.iter().all(|&radius| radius >= side * 0.45)
}

struct Found {
   div_table:      usize,
   scoped_table:   usize,
   img_source:     usize,
   string_sources: [u64; 2],
}

static FOUND: OnceLock<Found> = OnceLock::new();
static PAINT_IMAGE: OnceLock<PaintImageFn> = OnceLock::new();
static DIV_PAINT: OnceLock<PaintFn> = OnceLock::new();
static IMG_PAINT: OnceLock<PaintFn> = OnceLock::new();

thread_local! {
   static SCOPE: RefCell<Option<Arc<Marks>>> = const { RefCell::new(None) };
   static SOURCE: Cell<(*const u8, usize)> = const { Cell::new((ptr::null(), 0)) };
   /// The wrappers this thread built, by their `Drawable`'s address, which
   /// GPUI's element arena keeps until the frame is painted.
   static WRAPPED: RefCell<VecDeque<(usize, Arc<Marks>)>> = const { RefCell::new(VecDeque::new()) };
}

const MAX_WRAPPED: usize = 512;

static GRAYED: Mutex<VecDeque<Bounds>> = Mutex::new(VecDeque::new());
const MAX_GRAYED: usize = 128;
static HOVERED: Mutex<Option<Bounds>> = Mutex::new(None);

#[derive(Clone, PartialEq, Eq)]
enum Entry {
   Pending,
   Refreshing(Option<Arc<Marks>>),
   Ready(Option<Arc<Marks>>),
}

static CACHE: LazyLock<RwLock<BoundedCache<Entry>>> =
   LazyLock::new(|| RwLock::new(BoundedCache::new(MAX_CACHE_ENTRIES)));
const MAX_CACHE_ENTRIES: usize = 8192;
static WORKER: OnceLock<mpsc::Sender<u64>> = OnceLock::new();

fn active() -> bool {
   phoenix_runtime::wasm_decorates(Decoration::Message)
}

pub fn redecorate(message: Option<u64>) {
   let Ok(mut cache) = CACHE.write() else {
      return;
   };
   let Some(id) = message else {
      cache.clear();
      drop(cache);
      invalidate_discord_windows();
      return;
   };
   let drawn = match cache.get(id) {
      Some(Entry::Ready(marks) | Entry::Refreshing(marks)) => marks.clone(),
      Some(Entry::Pending) | None => return,
   };
   cache.insert(id, Entry::Refreshing(drawn));
   drop(cache);
   if active() {
      let _ = worker().send(id);
   }
}

fn marks(message: u64) -> Option<Arc<Marks>> {
   match CACHE.read().ok()?.get(message) {
      Some(Entry::Ready(marks) | Entry::Refreshing(marks)) => return marks.clone(),
      Some(Entry::Pending) => return None,
      None => {},
   }
   let mut cache = CACHE.write().ok()?;
   if !cache.contains_key(message) {
      cache.insert(message, Entry::Pending);
      drop(cache);
      let _ = worker().send(message);
   }
   None
}

fn worker() -> &'static mpsc::Sender<u64> {
   WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<u64>();
      let _ = std::thread::Builder::new()
         .name("sunbird-media".to_owned())
         .spawn(move || {
            while let Ok(first) = rx.recv() {
               let mut changed = false;
               for id in batch(first, &rx) {
                  let Some((revision, drawn)) = CACHE.read().ok().and_then(|cache| {
                     let drawn = match cache.get(id)? {
                        Entry::Pending => None,
                        Entry::Refreshing(marks) => marks.clone(),
                        Entry::Ready(_) => return None,
                     };
                     Some((cache.revision(id)?, drawn))
                  }) else {
                     continue;
                  };
                  let marks = Marks::of(phoenix_runtime::wasm_decorate_message(id)).map(Arc::new);
                  let differs = marks != drawn;
                  let published = CACHE
                     .write()
                     .is_ok_and(|mut cache| cache.replace_at(id, revision, Entry::Ready(marks)).is_some());
                  changed |= published && differs;
               }
               if changed {
                  invalidate_discord_windows();
               }
            }
         });
      tx
   })
}

pub fn wrap_row(sret: *mut RawAnyElement, message: u64) {
   let Some(found) = FOUND.get() else {
      return;
   };
   if message == 0 || !active() {
      return;
   }
   let Some(marks) = marks(message) else {
      return;
   };
   let Some(mut div) = gpui::v_stack(0.0) else {
      return;
   };
   // SAFETY: `sret` holds the rendered row, and gets it back or the wrapper.
   let mut row = unsafe { ptr::read(sret) };
   if !gpui::push_any(&mut div, &mut row) {
      // SAFETY: the row was not moved into the div.
      unsafe { ptr::write(sret, row) };
      return;
   }
   gpui::write_any(div, sret);
   let words = sret.cast::<usize>();
   // SAFETY: `Div::into_any_element` wrote the `AnyElement`: its arena flag,
   // then the `dyn ElementObject` pointer's data and vtable words.
   let (drawable, vtable) = unsafe { (words.add(1).read(), words.add(2).read()) };
   if vtable != found.div_table {
      return;
   }
   // SAFETY: the copy holds the `Div` vtable's own words but `paint`, whose
   // stand-in forwards to the original.
   unsafe { words.add(2).write(found.scoped_table) };
   WRAPPED.with_borrow_mut(|wrapped| {
      if wrapped.len() >= MAX_WRAPPED {
         wrapped.pop_front();
      }
      wrapped.push_back((drawable, marks));
   });
}

unsafe extern "C" fn scoped_paint(this: *mut u8, window: *mut c_void, cx: *mut c_void) -> usize {
   let orig = *DIV_PAINT.get().expect("wrappers exist only once DIV_PAINT is set");
   let marks = WRAPPED.with_borrow(|wrapped| {
      wrapped
         .iter()
         .rev()
         .find(|(drawable, _)| *drawable == this as usize)
         .map(|(_, marks)| Arc::clone(marks))
   });
   let outer = SCOPE.replace(marks);
   // SAFETY: the `Div` paint's own arguments, forwarded.
   let out = unsafe { orig(this, window, cx) };
   SCOPE.set(outer);
   out
}

unsafe extern "C" fn img_paint(this: *mut u8, window: *mut c_void, cx: *mut c_void) -> usize {
   let orig = *IMG_PAINT.get().expect("the slot holds this only once IMG_PAINT is set");
   if SCOPE.with_borrow(Option::is_none) {
      // SAFETY: the `Img` paint's own arguments, forwarded.
      return unsafe { orig(this, window, cx) };
   }
   // SAFETY: `this` is the live `Drawable<Img>` painting.
   let source = FOUND.get().map_or((ptr::null(), 0), |found| unsafe { source_of(this, found) });
   let outer = SOURCE.replace(source);
   // SAFETY: the `Img` paint's own arguments, forwarded.
   let out = unsafe { orig(this, window, cx) };
   SOURCE.set(outer);
   out
}

/// # Safety
///
/// `drawable` is a live `Drawable<Img>`.
unsafe fn source_of(drawable: *const u8, found: &Found) -> (*const u8, usize) {
   // SAFETY: the `ImageSource` sits at `img_source`, its tag first and, for
   // the string variants, a `SharedString` after it.
   unsafe {
      let source = drawable.add(found.img_source);
      if !found.string_sources.contains(&source.cast::<u64>().read_unaligned()) {
         return (ptr::null(), 0);
      }
      let string = source.add(8);
      let bytes = string.add(8).cast::<*const u8>().read_unaligned();
      let len = string.add(16).cast::<usize>().read_unaligned();
      match string.read() {
         SharedString::STATIC => (bytes, len),
         SharedString::ARC => (bytes.add(16), len),
         inline @ 0..SharedString::STATIC => (string.add(1), inline.into()),
         _ => (ptr::null(), 0),
      }
   }
}

unsafe extern "C" fn paint_image_detour(
   window: *mut c_void,
   bounds: *const Bounds,
   clip: *const Bounds,
   radii: *const Corners,
   data: usize,
   frame: usize,
   grayscale: usize,
) -> usize {
   let orig = *PAINT_IMAGE.get().expect("the detour runs only once PAINT_IMAGE is set");
   // SAFETY: `paint_image`'s own references, live for the call.
   let gray = grayscale.to_le_bytes()[0] == 0 && unsafe { grays(bounds, clip, radii) };
   // SAFETY: `paint_image`'s own arguments, forwarded, `grayscale` set when
   // the row's marks gray this picture.
   unsafe { orig(window, bounds, clip, radii, data, frame, if gray { 1 } else { grayscale }) }
}

/// # Safety
///
/// The pointers are `paint_image`'s live arguments.
unsafe fn grays(bounds: *const Bounds, clip: *const Bounds, radii: *const Corners) -> bool {
   if bounds.is_null() || clip.is_null() || radii.is_null() {
      return false;
   }
   // SAFETY: `paint_image` reads all three.
   let (bounds, clip, radii) = unsafe { (*bounds, *clip, *radii) };
   let marked = SCOPE.with_borrow(|scope| {
      scope.as_ref().is_some_and(|marks| {
         let (bytes, len) = SOURCE.get();
         let url = (!bytes.is_null())
            // SAFETY: the painting `Img` owns these bytes until its paint returns.
            .then(|| str::from_utf8(unsafe { std::slice::from_raw_parts(bytes, len) }).ok())
            .flatten();
         marks.grays(url, bounds, radii)
      })
   });
   if !marked {
      return false;
   }
   let shown = bounds.intersect(clip);
   note_grayed(shown);
   !pointer().is_some_and(|at| shown.contains(at))
}

fn note_grayed(shown: Bounds) {
   let mut grayed = GRAYED.lock().unwrap_or_else(PoisonError::into_inner);
   if grayed.contains(&shown) {
      return;
   }
   if grayed.len() >= MAX_GRAYED {
      grayed.pop_front();
   }
   grayed.push_back(shown);
}

#[cfg(windows)]
fn pointer() -> Option<(f32, f32)> {
   phoenix_ui_desktop::pointer()
}

#[cfg(not(windows))]
const fn pointer() -> Option<(f32, f32)> {
   None
}

/// Redraws when the pointer enters or leaves a grayed picture, which Discord
/// itself may not repaint for.
fn pointer_moved() {
   let at = pointer();
   let under = at.and_then(|at| {
      GRAYED
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .iter()
         .rev()
         .find(|shown| shown.contains(at))
         .copied()
   });
   let mut hovered = HOVERED.lock().unwrap_or_else(PoisonError::into_inner);
   if *hovered != under {
      *hovered = under;
      drop(hovered);
      invalidate_discord_windows();
   }
}

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::MEDIA_PAINT.get(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("desktop media: {err}, pictures stay in color");
         return;
      },
   };
   let Some(mut table) = (0..found.div.len / 8)
      .map(|word| image.read_usize(found.div.table + word * 8))
      .collect::<Option<Vec<_>>>()
   else {
      log::warn!("desktop media: the Div vtable is unreadable, pictures stay in color");
      return;
   };
   let paint_word = found.div.paint / 8;
   // SAFETY: the vtable's `paint` slot holds `Div`'s paint, whose ABI is
   // `PaintFn`.
   let div_paint = unsafe { std::mem::transmute::<usize, PaintFn>(table[paint_word]) };
   table[paint_word] = scoped_paint as *const () as usize;
   let scoped_table = Box::leak(table.into_boxed_slice()).as_ptr() as usize;
   let _ = DIV_PAINT.set(div_paint);

   // SAFETY: runs from `prepare` before Discord's threads; the detour takes
   // and forwards `paint_image`'s seven arguments and its result.
   let Some(orig) = (unsafe {
      crate::hook::<PaintImageFn>(
         image,
         found.paint_image,
         paint_image_detour as *const () as usize,
         "desktop media: paint_image hook failed",
      )
   }) else {
      return;
   };
   let _ = PAINT_IMAGE.set(orig);

   let slot = found.img.table + found.img.paint;
   // SAFETY: an aligned word of `Img`'s vtable in the image, swapped from
   // `prepare` before Discord's threads; the stand-in has `paint`'s ABI.
   match unsafe { image.swap_words(&[(slot, img_paint as *const () as usize)]) } {
      Ok(old) => {
         if let Some(&old) = old.first() {
            // SAFETY: the slot held `Img`'s paint, whose ABI is `PaintFn`.
            let _ = IMG_PAINT.set(unsafe { std::mem::transmute::<usize, PaintFn>(old) });
         }
      },
      Err(err) => {
         log::warn!("desktop media: Img paint swap failed ({err}), attachments stay in color");
      },
   }
   let _ = FOUND.set(Found {
      div_table: found.div.table,
      scoped_table,
      img_source: found.img_source,
      string_sources: found.string_sources,
   });
   #[cfg(windows)]
   phoenix_ui_desktop::set_pointer_handler(pointer_moved);
   log::info!(
      "desktop media: hooked paint_image @ {:#x}, Img paint @ {slot:#x}",
      found.paint_image
   );
}

#[cfg(test)]
mod tests {
   use super::*;

   const SQUARE: Bounds = Bounds {
      x:      0.0,
      y:      0.0,
      width:  40.0,
      height: 40.0,
   };

   #[test]
   fn attachment_ids_come_from_cdn_and_proxy_urls() {
      assert_eq!(
         attachment_id("https://cdn.discordapp.com/attachments/1/22/a.png?ex=1"),
         Some(22)
      );
      assert_eq!(
         attachment_id("https://media.discordapp.net/attachments/1/33/b.png?width=10"),
         Some(33)
      );
      assert_eq!(attachment_id("https://cdn.discordapp.com/emojis/44.webp"), None);
   }

   #[test]
   fn deleted_messages_gray_all_but_the_authors_pictures() {
      let deleted = Marks {
         media:       true,
         attachments: Box::new([]),
      };
      let square = Corners([4.0; 4]);
      assert!(deleted.grays(Some("https://cdn.discordapp.com/emojis/1.webp"), SQUARE, square));
      assert!(deleted.grays(None, SQUARE, square));
      assert!(!deleted.grays(Some("https://cdn.discordapp.com/avatars/1/a.webp"), SQUARE, square));
      assert!(!deleted.grays(None, SQUARE, Corners([20.0; 4])));
   }

   #[test]
   fn removed_attachments_gray_alone() {
      let edited = Marks {
         media:       false,
         attachments: Box::new([22]),
      };
      let square = Corners([0.0; 4]);
      assert!(edited.grays(Some("https://cdn.discordapp.com/attachments/1/22/a.png"), SQUARE, square));
      assert!(!edited.grays(Some("https://cdn.discordapp.com/attachments/1/23/b.png"), SQUARE, square));
      assert!(!edited.grays(None, SQUARE, square));
   }
}
