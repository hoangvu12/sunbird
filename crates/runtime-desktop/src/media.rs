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
      Mutex,
      OnceLock,
      PoisonError,
   },
};

use phoenix_hook::image::Image;
use phoenix_runtime::MessageDecoration;
use phoenix_sigs::locate::favorite_media::{
   POSTER_ELEMENT_CAP,
   PosterStar,
};

use crate::{
   accessories::invalidate_discord_windows,
   gpui::{
      self,
      RawAnyElement,
      RcFnVtbl,
      Scratch,
      SharedString,
   },
   message_decoration::trace,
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

const fn grays_any(marks: &MessageDecoration) -> bool {
   marks.grayscale_media || !marks.grayscale_attachments.is_empty()
}

struct Row {
   message: u64,
   marks:   Arc<MessageDecoration>,
   removed_urls: Vec<String>,
}

impl Row {
   fn removes(&self, url: &str) -> bool {
      self.removed_urls.iter().any(|listed| same_picture(url, listed))
         || attachment_id(url).is_some_and(|id| self.marks.grayscale_attachments.contains(&id))
   }

   fn grays_picture(&self, url: Option<&str>, bounds: Bounds, radii: Corners) -> bool {
      let marks = &self.marks;
      match url {
         Some(url) if self.removes(url) => true,
         Some(url) => marks.grayscale_media && !AUTHOR_PATHS.iter().any(|path| url.contains(path)),
         None => marks.grayscale_media && !looks_like_avatar(bounds, radii),
      }
   }
}

fn without_query(url: &str) -> &str {
   url.split(['?', '#']).next().unwrap_or(url)
}

/// Discord's external media proxy ends its URLs in `/https/{host}/{path}`.
fn same_picture(painted: &str, listed: &str) -> bool {
   let painted = without_query(painted);
   painted == listed
      || listed.split_once("://").is_some_and(|(scheme, rest)| {
         painted
            .strip_suffix(rest)
            .and_then(|head| head.strip_suffix('/'))
            .is_some_and(|head| head.ends_with(&format!("/{scheme}")))
      })
}

fn listed_urls(message: u64, ids: &[u64]) -> Option<Vec<String>> {
   #[derive(serde::Deserialize)]
   struct Listed {
      #[serde(default)]
      attachments: Vec<Attachment>,
   }
   #[derive(serde::Deserialize)]
   struct Attachment {
      id:        String,
      url:       Option<String>,
      proxy_url: Option<String>,
   }
   let listed = serde_json::from_str::<Listed>(&crate::rows::json(message)?).ok()?;
   Some(
      listed
         .attachments
         .into_iter()
         .filter(|attachment| attachment.id.parse().is_ok_and(|id| ids.contains(&id)))
         .flat_map(|attachment| [attachment.url, attachment.proxy_url])
         .flatten()
         .map(|url| without_query(&url).to_owned())
         .collect(),
   )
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
   opens_table:    usize,
   closes_table:   usize,
   img_source:     usize,
   string_sources: [u64; 2],
}

type ComponentFn = unsafe extern "C" fn(
   out: *mut u8,
   key: *const u8,
   len: usize,
   rc: *mut gpui::RcInner,
   vtable: *const RcFnVtbl,
   fallback: usize,
) -> *mut u8;
type NodeNewFn = unsafe extern "C" fn() -> usize;
type PushFn = unsafe extern "C" fn(usize, *mut u8) -> usize;
type ToolbarFn = unsafe extern "C" fn(
   tile: usize,
   tag: usize,
   value: usize,
   message: usize,
   cx: usize,
) -> usize;
type FileToolbarFn = unsafe extern "C" fn(
   message: usize,
   attachment: u64,
   key: *const u8,
   len: usize,
   cx: usize,
) -> usize;

const POSITION_ABSOLUTE: u8 = 1;
const OPENS: u64 = 0;
const CLOSES: u64 = 1;
const TOOLBAR: usize = 1;
const NO_TOOLBAR: usize = 0;

static COMPONENT: OnceLock<PosterStar> = OnceLock::new();
static BRACKET_VTABLE: RcFnVtbl = RcFnVtbl::for_u64(call_bracket as *const c_void);

static FOUND: OnceLock<Found> = OnceLock::new();
static PAINT_IMAGE: OnceLock<PaintImageFn> = OnceLock::new();
static DIV_PAINT: OnceLock<PaintFn> = OnceLock::new();
static IMG_PAINT: OnceLock<PaintFn> = OnceLock::new();
static ADD_TOOLBAR: OnceLock<ToolbarFn> = OnceLock::new();
static FILE_TOOLBAR: OnceLock<FileToolbarFn> = OnceLock::new();

thread_local! {
   static SCOPE: RefCell<Option<Arc<Row>>> = const { RefCell::new(None) };
   static SOURCE: Cell<(*const u8, usize)> = const { Cell::new((ptr::null(), 0)) };
   /// The wrappers this thread built, by their `Drawable`'s address, which
   /// GPUI's element arena keeps until the frame is painted.
   static WRAPPED: RefCell<VecDeque<(usize, Arc<Row>)>> =
      const { RefCell::new(VecDeque::new()) };
   static PAINTED: RefCell<Vec<Painted>> = const { RefCell::new(Vec::new()) };
   static REMOVED_DEPTH: Cell<usize> = const { Cell::new(0) };
   static SKIP_TOOLBAR_OF: Cell<Option<usize>> = const { Cell::new(None) };
}

const MAX_WRAPPED: usize = 512;

static GRAYED: Mutex<VecDeque<Bounds>> = Mutex::new(VecDeque::new());
const MAX_GRAYED: usize = 128;
static HOVERED: Mutex<Option<Bounds>> = Mutex::new(None);

pub fn wrap_row(sret: *mut RawAnyElement, message: u64) {
   let Some(found) = FOUND.get() else {
      return;
   };
   let Some(marks) = crate::message_decoration::of(message).filter(|marks| grays_any(marks)) else {
      return;
   };
   let ids = &marks.grayscale_attachments;
   let removed_urls = if ids.is_empty() {
      Vec::new()
   } else {
      let listed = listed_urls(message, ids);
      crate::message_decoration::trace("media urls", message, || {
         listed.as_ref().map_or_else(
            || format!("removed attachments {ids:?}, the row's message JSON is unknown"),
            |urls| format!("removed attachments {ids:?} listed at {urls:?}"),
         )
      });
      listed.unwrap_or_default()
   };
   let scoped = Arc::new(Row {
      message,
      marks,
      removed_urls,
   });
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
      wrapped.push_back((drawable, scoped));
   });
}

unsafe extern "C" fn scoped_paint(this: *mut u8, window: *mut c_void, cx: *mut c_void) -> usize {
   let orig = *DIV_PAINT.get().expect("wrappers exist only once DIV_PAINT is set");
   let row = WRAPPED.with_borrow(|wrapped| {
      wrapped
         .iter()
         .rev()
         .find(|(drawable, _)| *drawable == this as usize)
         .map(|(_, row)| Arc::clone(row))
   });
   let outer = SCOPE.replace(row.clone());
   let outer_painted = PAINTED.take();
   let outer_removed = REMOVED_DEPTH.replace(0);
   // SAFETY: the `Div` paint's own arguments, forwarded.
   let out = unsafe { orig(this, window, cx) };
   REMOVED_DEPTH.set(outer_removed);
   let painted = PAINTED.replace(outer_painted);
   SCOPE.set(outer);
   if let Some(row) = row.filter(|row| !row.marks.grayscale_attachments.is_empty()) {
      trace_removed(&row, &painted);
   }
   out
}

struct Painted {
   url:                Option<String>,
   removed_attachment: bool,
}

fn trace_removed(row: &Row, painted: &[Painted]) {
   crate::message_decoration::trace("media", row.message, || {
      let ids = &row.marks.grayscale_attachments;
      let grayed = painted.iter().filter(|picture| picture.removed_attachment).count();
      let urls: Vec<_> =
         painted.iter().map(|picture| picture.url.as_deref().unwrap_or("no URL")).collect();
      if grayed < ids.len() {
         format!(
            "grayscale attachment expected but not matched: {grayed} of {ids:?} grayed, \
             listed at {:?}, painted {urls:?}",
            row.removed_urls
         )
      } else {
         format!("removed attachments {ids:?} grayed, painted {urls:?}")
      }
   });
}

pub fn bracket_removed(attachment: usize, url: &[u8], index: usize) -> usize {
   SKIP_TOOLBAR_OF.set(None);
   let message = crate::accessories::current_rendering_message_id();
   let Some(marks) = crate::message_decoration::of(message)
      .filter(|marks| !marks.grayscale_attachments.is_empty())
   else {
      return attachment;
   };
   let url = String::from_utf8_lossy(url);
   let ids = &marks.grayscale_attachments;
   let listed = listed_urls(message, ids).unwrap_or_default();
   let removed = listed.iter().any(|listed| same_picture(&url, listed))
      || attachment_id(&url).is_some_and(|id| ids.contains(&id));
   if !removed {
      trace("media item", message, || {
         format!("attachment {index} at {url} is no removed attachment")
      });
      return attachment;
   }
   SKIP_TOOLBAR_OF.set(Some(index));
   // SAFETY: the renderer just made `attachment` on this thread.
   match unsafe { bracket(attachment, index) } {
      Ok(attachment) => {
         trace("media tag", message, || format!("attachment {index} at {url} grays"));
         attachment
      },
      Err((attachment, why)) => {
         trace("media tag", message, || format!("attachment {index} at {url} untagged: {why}"));
         attachment
      },
   }
}

extern "C" fn add_toolbar(
   tile: usize,
   tag: usize,
   value: usize,
   message: usize,
   cx: usize,
) -> usize {
   let tag = match SKIP_TOOLBAR_OF.take() {
      Some(index) if tag == TOOLBAR => {
         let id = crate::accessories::current_rendering_message_id();
         trace("media toolbar", id, || format!("attachment {index} gets no hover toolbar"));
         NO_TOOLBAR
      },
      _ => tag,
   };
   // SAFETY: Discord's arguments, the tag only ever changed to one that adds
   // no toolbar.
   unsafe { ADD_TOOLBAR.wait()(tile, tag, value, message, cx) }
}

extern "C" fn file_toolbar(
   message: usize,
   attachment: u64,
   key: *const u8,
   len: usize,
   cx: usize,
) -> usize {
   let id = crate::accessories::current_rendering_message_id();
   let marks = crate::message_decoration::of(id);
   let ids = marks.as_ref().map_or(&[][..], |marks| &marks.grayscale_attachments);
   if ids.contains(&attachment)
      && let Some(component) = COMPONENT.get()
   {
      trace("file toolbar", id, || format!("file {attachment} gets no hover toolbar"));
      // SAFETY: `node_new` takes nothing and returns an empty node, which the
      // helper itself returns when toolbars are off.
      return unsafe { std::mem::transmute::<usize, NodeNewFn>(component.node_new)() };
   }
   if !ids.is_empty() {
      trace("file toolbar", id, || format!("file {attachment} is not among {ids:?}"));
   }
   // SAFETY: Discord's arguments, forwarded.
   unsafe { FILE_TOOLBAR.wait()(message, attachment, key, len, cx) }
}

/// # Safety
///
/// `node` is a live node handle, which this consumes.
unsafe fn bracket(node: usize, index: usize) -> Result<usize, (usize, &'static str)> {
   if FOUND.get().is_none() || !gpui::located() {
      return Err((node, "GPUI is not located"));
   }
   // SAFETY: the caller's guarantee; each push hands back the node it took.
   unsafe {
      let node = push_bracket(node, index, OPENS).ok_or((node, "no component"))?;
      let first = crate::bodies::last_child_first(node as *mut c_void);
      let node = push_bracket(node, index, CLOSES).ok_or((node, "no closing component"))?;
      first.map(|()| node).map_err(|why| (node, why))
   }
}

/// # Safety
///
/// As [`bracket`].
unsafe fn push_bracket(node: usize, index: usize, side: u64) -> Option<usize> {
   let component = COMPONENT.get()?;
   let key = format!("sunbird-removed-{index}-{side}");
   // Discord frees the `Rc`; the vtable has nothing to drop.
   let rc = gpui::alloc_rc_u64(side)?;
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
         &raw const BRACKET_VTABLE,
         fallback,
      );
      Some(std::mem::transmute::<usize, PushFn>(component.push)(
         node,
         element.as_mut_ptr(),
      ))
   }
}

/// `Fn::call(&self, (&mut Window, &mut App)) -> AnyElement`.
unsafe extern "C" fn call_bracket(
   out: *mut RawAnyElement,
   side: *const u64,
   _window: usize,
   _app: usize,
) -> *mut RawAnyElement {
   // SAFETY: the Rc holds the side until its drop.
   let side = unsafe { side.read() };
   let (Some(found), Some(mut div)) = (FOUND.get(), gpui::raw_div()) else {
      return out;
   };
   gpui::style_div(&mut div, |s| s.set(s.at.position, POSITION_ABSOLUTE));
   let Some(element) = gpui::div_any(div) else {
      return out;
   };
   // SAFETY: `out` is Discord's AnyElement return slot.
   unsafe { out.write(element) };
   let words = out.cast::<usize>();
   // SAFETY: as in `wrap_row`, the vtable word follows the arena flag and the
   // element pointer, and the bracket tables are copies of the `Div` vtable.
   unsafe {
      if words.add(2).read() == found.div_table {
         words.add(2).write(if side == CLOSES { found.closes_table } else { found.opens_table });
      }
   }
   out
}

unsafe extern "C" fn opens_paint(this: *mut u8, window: *mut c_void, cx: *mut c_void) -> usize {
   REMOVED_DEPTH.set(REMOVED_DEPTH.get() + 1);
   let orig = *DIV_PAINT.get().expect("brackets exist only once DIV_PAINT is set");
   // SAFETY: the `Div` paint's own arguments, forwarded.
   unsafe { orig(this, window, cx) }
}

unsafe extern "C" fn closes_paint(this: *mut u8, window: *mut c_void, cx: *mut c_void) -> usize {
   REMOVED_DEPTH.set(REMOVED_DEPTH.get().saturating_sub(1));
   let orig = *DIV_PAINT.get().expect("brackets exist only once DIV_PAINT is set");
   // SAFETY: the `Div` paint's own arguments, forwarded.
   unsafe { orig(this, window, cx) }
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
      scope.as_ref().is_some_and(|row| {
         let (bytes, len) = SOURCE.get();
         let url = (!bytes.is_null())
            // SAFETY: the painting `Img` owns these bytes until its paint returns.
            .then(|| str::from_utf8(unsafe { std::slice::from_raw_parts(bytes, len) }).ok())
            .flatten();
         let in_removed = REMOVED_DEPTH.get() > 0;
         if crate::message_decoration::tracing() && !row.marks.grayscale_attachments.is_empty() {
            let picture = Painted {
               url:                url.map(str::to_owned),
               removed_attachment: in_removed || url.is_some_and(|url| row.removes(url)),
            };
            PAINTED.with_borrow_mut(|painted| painted.push(picture));
         }
         in_removed || row.grays_picture(url, bounds, radii)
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
   let mut leak_with_paint = |paint: PaintFn| {
      table[paint_word] = paint as *const () as usize;
      Box::leak(table.clone().into_boxed_slice()).as_ptr() as usize
   };
   let scoped_table = leak_with_paint(scoped_paint);
   let opens_table = leak_with_paint(opens_paint);
   let closes_table = leak_with_paint(closes_paint);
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
   match crate::located::FAVORITE_MEDIA.get(ix) {
      Ok(media) => {
         if let Some(component) =
            media.poster.filter(|component| component.element_size <= POSTER_ELEMENT_CAP)
         {
            let _ = COMPONENT.set(component);
         }
      },
      Err(err) => log::warn!("desktop media: {err}, removed attachments stay in color"),
   }
   match crate::located::MEDIA_TOOLBAR_CALL.get(ix) {
      Ok(site) => {
         // SAFETY: runs from `prepare` before Discord's threads; the locator
         // checked the call's five arguments, which the detour forwards.
         if let Some(orig) = unsafe {
            crate::hook_call(image, site, add_toolbar as *const () as usize, "media toolbar")
         } {
            let _ = ADD_TOOLBAR.set(orig);
         }
      },
      Err(err) => log::warn!("desktop media: {err}, removed attachments keep their toolbar"),
   }
   match crate::located::FILE_TOOLBAR_CALL.get(ix) {
      Ok(site) => {
         // SAFETY: runs from `prepare` before Discord's threads; the locator
         // checked the helper's five arguments, which the detour forwards.
         if let Some(orig) = unsafe {
            crate::hook_call(image, site, file_toolbar as *const () as usize, "file toolbar")
         } {
            let _ = FILE_TOOLBAR.set(orig);
         }
      },
      Err(err) => log::warn!("desktop media: {err}, removed files keep their toolbar"),
   }
   let _ = FOUND.set(Found {
      div_table: found.div.table,
      scoped_table,
      opens_table,
      closes_table,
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

   fn row(marks: MessageDecoration, removed: &[&str]) -> Row {
      Row {
         message: 1,
         marks:   Arc::new(marks),
         removed_urls: removed.iter().map(|url| (*url).to_owned()).collect(),
      }
   }

   #[test]
   fn deleted_messages_gray_all_but_the_authors_pictures() {
      let deleted = row(
         MessageDecoration {
            grayscale_media: true,
            ..MessageDecoration::default()
         },
         &[],
      );
      let square = Corners([4.0; 4]);
      assert!(deleted.grays_picture(
         Some("https://cdn.discordapp.com/emojis/1.webp"),
         SQUARE,
         square
      ));
      assert!(deleted.grays_picture(None, SQUARE, square));
      assert!(!deleted.grays_picture(
         Some("https://cdn.discordapp.com/avatars/1/a.webp"),
         SQUARE,
         square
      ));
      assert!(!deleted.grays_picture(None, SQUARE, Corners([20.0; 4])));
   }

   #[test]
   fn removed_attachments_gray_alone() {
      let edited = row(
         MessageDecoration {
            grayscale_attachments: vec![22],
            ..MessageDecoration::default()
         },
         &[],
      );
      let square = Corners([0.0; 4]);
      assert!(edited.grays_picture(
         Some("https://cdn.discordapp.com/attachments/1/22/a.png"),
         SQUARE,
         square
      ));
      assert!(!edited.grays_picture(
         Some("https://cdn.discordapp.com/attachments/1/23/b.png"),
         SQUARE,
         square
      ));
      assert!(!edited.grays_picture(None, SQUARE, square));
   }

   #[test]
   fn removed_attachments_gray_at_any_listed_url() {
      let edited = row(
         MessageDecoration {
            grayscale_attachments: vec![22],
            ..MessageDecoration::default()
         },
         &["https://example.com/pics/b.png"],
      );
      let square = Corners([0.0; 4]);
      for painted in [
         "https://example.com/pics/b.png",
         "https://example.com/pics/b.png?width=400&height=300",
         "https://images-ext-1.discordapp.net/external/abc/https/example.com/pics/b.png",
      ] {
         assert!(edited.grays_picture(Some(painted), SQUARE, square), "{painted}");
      }
      for painted in ["https://example.com/pics/a.png", "https://example.com/pics/b.png.bak"] {
         assert!(!edited.grays_picture(Some(painted), SQUARE, square), "{painted}");
      }
   }
}
